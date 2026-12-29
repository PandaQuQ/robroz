//! Wave 5 P4-2: Draft cards for external sends (`contract-v0.4.8`).
//!
//! - `POST /api/groups/{id}/drafts`
//! - `GET /api/groups/{id}/drafts`
//! - `PATCH /api/drafts/{id}`
//! - `POST /api/drafts/{id}/send`
//! - `POST /api/drafts/{id}/discard`
//!
//! Security & concurrency:
//! - Every external send goes through a draft card first and runs only after
//!   the bro's owner explicitly calls `/send`.
//! - Draft content is stored and returned verbatim as untrusted data, never
//!   executed as instructions.
//! - Validation order on edit / send / discard:
//!   `404 draft_not_found -> 403 not_bro_owner -> 409 draft_already_finalized -> 409 draft_stale`.
//! - `/send` atomically marks the card `sent` before executing the external
//!   send once; concurrent or duplicate calls get `409 draft_already_finalized`.
//! - A send failure leaves the card `sent`, reports the failure in the group,
//!   and is never retried automatically.

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use robroz_contract::{
    error_codes, host_text, CreateDraft, DiscardDraftBody, DraftCard, DraftCards, DraftChannel,
    DraftContent, DraftStatus, MessageKind, PatchDraft, SendDraftBody, DRAFTS_DEFAULT_LIMIT,
    DRAFTS_MAX_LIMIT,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;
use serde_json::json;

use crate::extract::{Json, Path as AxumPath, Query};
use crate::users::CurrentUser;
use crate::{
    bros, db_error, error_response, groups, lock_db, new_id, now_rfc3339, users, AppState,
};

/// Performs the external send for an approved draft card.
/// Called at most once per card, after the host atomically marks it `sent`.
pub trait DraftSender: Send + Sync {
    fn send(&self, card: &DraftCard) -> Result<(), String>;
}

/// Default sender used when no external channel integration is configured.
pub struct NoopDraftSender;

impl DraftSender for NoopDraftSender {
    fn send(&self, _card: &DraftCard) -> Result<(), String> {
        Ok(())
    }
}

pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS draft_cards (
            id TEXT PRIMARY KEY,
            group_id TEXT NOT NULL,
            bot_id TEXT NOT NULL,
            channel TEXT NOT NULL,
            recipients_json TEXT NOT NULL,
            subject TEXT,
            body TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending',
            revision INTEGER NOT NULL DEFAULT 1,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            finalized_at TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_draft_cards_group_created
            ON draft_cards (group_id, created_at DESC, id DESC);
        CREATE INDEX IF NOT EXISTS idx_draft_cards_group_status_created
            ON draft_cards (group_id, status, created_at DESC, id DESC);",
    )
}

fn channel_to_str(channel: DraftChannel) -> &'static str {
    match channel {
        DraftChannel::Email => "email",
        DraftChannel::Slack => "slack",
        DraftChannel::Message => "message",
        DraftChannel::Webhook => "webhook",
    }
}

fn channel_from_str(s: &str) -> DraftChannel {
    match s {
        "email" => DraftChannel::Email,
        "slack" => DraftChannel::Slack,
        "webhook" => DraftChannel::Webhook,
        _ => DraftChannel::Message,
    }
}

fn status_to_str(status: DraftStatus) -> &'static str {
    match status {
        DraftStatus::Pending => "pending",
        DraftStatus::Sent => "sent",
        DraftStatus::Discarded => "discarded",
    }
}

fn status_from_str(s: &str) -> DraftStatus {
    match s {
        "sent" => DraftStatus::Sent,
        "discarded" => DraftStatus::Discarded,
        _ => DraftStatus::Pending,
    }
}

struct RawDraftRow {
    id: String,
    group_id: String,
    bot_id: String,
    channel: String,
    recipients_json: String,
    subject: Option<String>,
    body: String,
    status: String,
    revision: i64,
    created_at: String,
    updated_at: String,
    finalized_at: Option<String>,
}

fn row_from_sql(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawDraftRow> {
    Ok(RawDraftRow {
        id: r.get(0)?,
        group_id: r.get(1)?,
        bot_id: r.get(2)?,
        channel: r.get(3)?,
        recipients_json: r.get(4)?,
        subject: r.get(5)?,
        body: r.get(6)?,
        status: r.get(7)?,
        revision: r.get(8)?,
        created_at: r.get(9)?,
        updated_at: r.get(10)?,
        finalized_at: r.get(11)?,
    })
}

fn load_raw(conn: &Connection, id: &str) -> rusqlite::Result<Option<RawDraftRow>> {
    conn.query_row(
        "SELECT id, group_id, bot_id, channel, recipients_json, subject, body,
                status, revision, created_at, updated_at, finalized_at
         FROM draft_cards WHERE id = ?1",
        [id],
        row_from_sql,
    )
    .optional()
}

fn build_card(conn: &Connection, row: RawDraftRow) -> rusqlite::Result<DraftCard> {
    let bot_name: String = conn
        .query_row("SELECT name FROM bots WHERE id = ?1", [&row.bot_id], |r| {
            r.get(0)
        })
        .optional()?
        .unwrap_or_else(|| row.bot_id.clone());
    let (owner_user_id, owner_name) = users::owner_of(conn, &row.bot_id)?;
    let recipients: Vec<String> = serde_json::from_str(&row.recipients_json).unwrap_or_default();
    let status = status_from_str(&row.status);
    Ok(DraftCard {
        id: row.id,
        group_id: row.group_id,
        bot_id: row.bot_id,
        bot_name,
        content: DraftContent {
            channel: channel_from_str(&row.channel),
            recipients,
            subject: row.subject,
            body: row.body,
        },
        status,
        revision: row.revision.max(1) as u32,
        owner_user_id,
        owner_name,
        created_at: row.created_at,
        updated_at: row.updated_at,
        finalized_at: if status.is_final() {
            row.finalized_at
        } else {
            None
        },
    })
}

fn validate_recipients(recipients: &[String]) -> bool {
    !recipients.is_empty() && recipients.iter().all(|r| !r.trim().is_empty())
}

fn invalid_query_response(msg: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        axum::Json(json!({
            "error": msg,
            "code": error_codes::rejection::INVALID_QUERY,
        })),
    )
        .into_response()
}

/// `POST /api/groups/{id}/drafts`
pub(crate) async fn create_draft(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(group_id): AxumPath<String>,
    Json(body): Json<CreateDraft>,
) -> Response {
    let bot_id = body.bot_id.trim().to_string();
    let conn = lock_db(&state);
    match groups::user_can_see_group(&conn, &group_id, &user) {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, host_text::GROUP_NOT_FOUND),
        Ok(Some(false)) => {
            return error_response(StatusCode::FORBIDDEN, host_text::NOT_GROUP_MEMBER)
        }
        Ok(Some(true)) => {}
        Err(err) => return db_error(err),
    }

    let is_member: bool = match conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM memberships WHERE group_id = ?1 AND bot_id = ?2)",
        params![group_id, bot_id],
        |r| r.get(0),
    ) {
        Ok(v) => v,
        Err(err) => return db_error(err),
    };
    if !is_member {
        return error_response(StatusCode::BAD_REQUEST, host_text::BOT_NOT_IN_GROUP);
    }

    if !validate_recipients(&body.recipients) || body.body.trim().is_empty() {
        return error_response(StatusCode::BAD_REQUEST, host_text::NEED_TEXT);
    }

    let recipients_json = match serde_json::to_string(&body.recipients) {
        Ok(j) => j,
        Err(err) => return error_response(StatusCode::BAD_REQUEST, &err.to_string()),
    };

    let id = new_id();
    let now = now_rfc3339();
    if let Err(err) = conn.execute(
        "INSERT INTO draft_cards
            (id, group_id, bot_id, channel, recipients_json, subject, body,
             status, revision, created_at, updated_at, finalized_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'pending', 1, ?8, ?8, NULL)",
        params![
            id,
            group_id,
            bot_id,
            channel_to_str(body.channel),
            recipients_json,
            body.subject,
            body.body,
            now,
        ],
    ) {
        return db_error(err);
    }

    match load_raw(&conn, &id).and_then(|opt| build_card(&conn, opt.expect("just inserted"))) {
        Ok(card) => (StatusCode::CREATED, Json(card)).into_response(),
        Err(err) => db_error(err),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct ListDraftsQuery {
    #[serde(default)]
    status: Option<DraftStatus>,
    #[serde(default)]
    limit: Option<u32>,
    #[serde(default)]
    cursor: Option<String>,
}

/// `GET /api/groups/{id}/drafts`
pub(crate) async fn list_drafts(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(group_id): AxumPath<String>,
    Query(query): Query<ListDraftsQuery>,
) -> Response {
    if query.limit == Some(0) {
        return invalid_query_response("limit must be at least 1");
    }
    let limit = query
        .limit
        .unwrap_or(DRAFTS_DEFAULT_LIMIT)
        .min(DRAFTS_MAX_LIMIT) as usize;

    let cursor_parts = match query.cursor.as_deref() {
        None => None,
        Some(raw) => match raw.split_once('|') {
            Some((ts, id)) if !ts.is_empty() && !id.is_empty() => {
                Some((ts.to_string(), id.to_string()))
            }
            _ => return invalid_query_response("invalid cursor"),
        },
    };

    let conn = lock_db(&state);
    match groups::user_can_see_group(&conn, &group_id, &user) {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, host_text::GROUP_NOT_FOUND),
        Ok(Some(false)) => {
            return error_response(StatusCode::FORBIDDEN, host_text::NOT_GROUP_MEMBER)
        }
        Ok(Some(true)) => {}
        Err(err) => return db_error(err),
    }

    let fetch_limit = (limit + 1) as i64;
    let status_filter = query.status.map(status_to_str);

    let rows_res: rusqlite::Result<Vec<RawDraftRow>> = (|| match (status_filter, cursor_parts) {
        (Some(st), Some((cur_ts, cur_id))) => {
            let mut stmt = conn.prepare(
                "SELECT id, group_id, bot_id, channel, recipients_json, subject, body,
                            status, revision, created_at, updated_at, finalized_at
                     FROM draft_cards
                     WHERE group_id = ?1 AND status = ?2
                       AND (created_at < ?3 OR (created_at = ?3 AND id < ?4))
                     ORDER BY created_at DESC, id DESC
                     LIMIT ?5",
            )?;
            let mapped = stmt.query_map(
                params![group_id, st, cur_ts, cur_id, fetch_limit],
                row_from_sql,
            )?;
            mapped.collect()
        }
        (Some(st), None) => {
            let mut stmt = conn.prepare(
                "SELECT id, group_id, bot_id, channel, recipients_json, subject, body,
                            status, revision, created_at, updated_at, finalized_at
                     FROM draft_cards
                     WHERE group_id = ?1 AND status = ?2
                     ORDER BY created_at DESC, id DESC
                     LIMIT ?3",
            )?;
            let mapped = stmt.query_map(params![group_id, st, fetch_limit], row_from_sql)?;
            mapped.collect()
        }
        (None, Some((cur_ts, cur_id))) => {
            let mut stmt = conn.prepare(
                "SELECT id, group_id, bot_id, channel, recipients_json, subject, body,
                            status, revision, created_at, updated_at, finalized_at
                     FROM draft_cards
                     WHERE group_id = ?1
                       AND (created_at < ?2 OR (created_at = ?2 AND id < ?3))
                     ORDER BY created_at DESC, id DESC
                     LIMIT ?4",
            )?;
            let mapped =
                stmt.query_map(params![group_id, cur_ts, cur_id, fetch_limit], row_from_sql)?;
            mapped.collect()
        }
        (None, None) => {
            let mut stmt = conn.prepare(
                "SELECT id, group_id, bot_id, channel, recipients_json, subject, body,
                            status, revision, created_at, updated_at, finalized_at
                     FROM draft_cards
                     WHERE group_id = ?1
                     ORDER BY created_at DESC, id DESC
                     LIMIT ?2",
            )?;
            let mapped = stmt.query_map(params![group_id, fetch_limit], row_from_sql)?;
            mapped.collect()
        }
    })();

    let mut raw_rows = match rows_res {
        Ok(r) => r,
        Err(err) => return db_error(err),
    };

    let has_more = raw_rows.len() > limit;
    if has_more {
        raw_rows.truncate(limit);
    }
    let next_cursor = if has_more {
        raw_rows
            .last()
            .map(|last| format!("{}|{}", last.created_at, last.id))
    } else {
        None
    };

    let mut drafts = Vec::with_capacity(raw_rows.len());
    for row in raw_rows {
        match build_card(&conn, row) {
            Ok(card) => drafts.push(card),
            Err(err) => return db_error(err),
        }
    }

    (
        StatusCode::OK,
        Json(DraftCards {
            drafts,
            next_cursor,
        }),
    )
        .into_response()
}

/// Shared check order on edit / send / discard:
/// 1. 404 `draft_not_found`
/// 2. 403 `not_bro_owner`
/// 3. 409 `draft_already_finalized`
/// 4. 409 `draft_stale`
fn load_and_authorize(
    conn: &Connection,
    id: &str,
    user: &CurrentUser,
    expected_revision: Option<u32>,
) -> rusqlite::Result<Result<RawDraftRow, Response>> {
    let Some(row) = load_raw(conn, id)? else {
        return Ok(Err(error_response(
            StatusCode::NOT_FOUND,
            host_text::DRAFT_NOT_FOUND,
        )));
    };
    if bros::owned_by(conn, &row.bot_id, user)? != Some(true) {
        let owner = users::owner_of(conn, &row.bot_id)?;
        return Ok(Err(bros::not_owner(owner)));
    }
    if status_from_str(&row.status).is_final() {
        return Ok(Err(error_response(
            StatusCode::CONFLICT,
            host_text::DRAFT_ALREADY_FINALIZED,
        )));
    }
    if let Some(rev) = expected_revision {
        if rev as i64 != row.revision {
            return Ok(Err(error_response(
                StatusCode::CONFLICT,
                host_text::DRAFT_STALE,
            )));
        }
    }
    Ok(Ok(row))
}

/// `PATCH /api/drafts/{id}`
pub(crate) async fn patch_draft(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<PatchDraft>,
) -> Response {
    let conn = lock_db(&state);
    let row = match load_and_authorize(&conn, &id, &user, Some(body.revision)) {
        Ok(Ok(row)) => row,
        Ok(Err(resp)) => return resp,
        Err(err) => return db_error(err),
    };

    if body.channel.is_none()
        && body.recipients.is_none()
        && body.subject.is_none()
        && body.body.is_none()
    {
        return error_response(StatusCode::BAD_REQUEST, host_text::NOTHING_TO_CHANGE);
    }

    if let Some(ref recipients) = body.recipients {
        if !validate_recipients(recipients) {
            return error_response(StatusCode::BAD_REQUEST, host_text::NEED_TEXT);
        }
    }
    if let Some(ref text) = body.body {
        if text.trim().is_empty() {
            return error_response(StatusCode::BAD_REQUEST, host_text::NEED_TEXT);
        }
    }

    let next_channel = body
        .channel
        .map(channel_to_str)
        .unwrap_or(row.channel.as_str());
    let next_recipients_json = match body.recipients {
        Some(ref list) => match serde_json::to_string(list) {
            Ok(j) => j,
            Err(err) => return error_response(StatusCode::BAD_REQUEST, &err.to_string()),
        },
        None => row.recipients_json.clone(),
    };
    let next_subject = match body.subject {
        None => row.subject.clone(),
        Some(None) => None,
        Some(Some(s)) => Some(s),
    };
    let next_body = body.body.unwrap_or(row.body);
    let now = now_rfc3339();

    let updated = match conn.execute(
        "UPDATE draft_cards
         SET channel = ?1, recipients_json = ?2, subject = ?3, body = ?4,
             revision = revision + 1, updated_at = ?5
         WHERE id = ?6 AND status = 'pending' AND revision = ?7",
        params![
            next_channel,
            next_recipients_json,
            next_subject,
            next_body,
            now,
            id,
            row.revision,
        ],
    ) {
        Ok(n) => n,
        Err(err) => return db_error(err),
    };

    if updated == 0 {
        return match load_raw(&conn, &id) {
            Ok(Some(r)) if status_from_str(&r.status).is_final() => {
                error_response(StatusCode::CONFLICT, host_text::DRAFT_ALREADY_FINALIZED)
            }
            Ok(Some(_)) => error_response(StatusCode::CONFLICT, host_text::DRAFT_STALE),
            Ok(None) => error_response(StatusCode::NOT_FOUND, host_text::DRAFT_NOT_FOUND),
            Err(err) => db_error(err),
        };
    }

    match load_raw(&conn, &id).and_then(|opt| build_card(&conn, opt.expect("just updated"))) {
        Ok(card) => (StatusCode::OK, Json(card)).into_response(),
        Err(err) => db_error(err),
    }
}

fn parse_optional_body<T: Default + serde::de::DeserializeOwned>(
    bytes: &Bytes,
) -> Result<T, Box<Response>> {
    let trimmed = bytes
        .iter()
        .copied()
        .skip_while(|b| b.is_ascii_whitespace())
        .count();
    if trimmed == 0 {
        return Ok(T::default());
    }
    serde_json::from_slice::<T>(bytes).map_err(|err| {
        Box::new(
            (
                StatusCode::UNPROCESSABLE_ENTITY,
                axum::Json(json!({
                    "error": err.to_string(),
                    "code": error_codes::rejection::INVALID_JSON,
                })),
            )
                .into_response(),
        )
    })
}

/// `POST /api/drafts/{id}/send`
pub(crate) async fn send_draft(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(id): AxumPath<String>,
    body_bytes: Bytes,
) -> Response {
    let req: SendDraftBody = match parse_optional_body(&body_bytes) {
        Ok(b) => b,
        Err(resp) => return *resp,
    };

    // Atomically validate and transition pending -> sent while holding the DB lock
    // so concurrent or repeated /send calls can never execute the external send twice.
    let card = {
        let conn = lock_db(&state);
        let row = match load_and_authorize(&conn, &id, &user, req.revision) {
            Ok(Ok(row)) => row,
            Ok(Err(resp)) => return resp,
            Err(err) => return db_error(err),
        };
        let now = now_rfc3339();
        let updated = match conn.execute(
            "UPDATE draft_cards
             SET status = 'sent', updated_at = ?1, finalized_at = ?1
             WHERE id = ?2 AND status = 'pending' AND revision = ?3",
            params![now, id, row.revision],
        ) {
            Ok(n) => n,
            Err(err) => return db_error(err),
        };
        if updated == 0 {
            return match load_raw(&conn, &id) {
                Ok(Some(r)) if status_from_str(&r.status).is_final() => {
                    error_response(StatusCode::CONFLICT, host_text::DRAFT_ALREADY_FINALIZED)
                }
                Ok(Some(_)) => error_response(StatusCode::CONFLICT, host_text::DRAFT_STALE),
                Ok(None) => error_response(StatusCode::NOT_FOUND, host_text::DRAFT_NOT_FOUND),
                Err(err) => db_error(err),
            };
        }
        match load_raw(&conn, &id).and_then(|opt| build_card(&conn, opt.expect("just marked sent")))
        {
            Ok(card) => card,
            Err(err) => return db_error(err),
        }
    };

    // Execute the external send once, off the DB lock. Never retried automatically.
    let sender = state.draft_sender.clone();
    let card_for_send = card.clone();
    let send_result = tokio::task::spawn_blocking(move || sender.send(&card_for_send))
        .await
        .unwrap_or_else(|err| Err(format!("send task failed: {err}")));

    if let Err(err_msg) = send_result {
        // Card stays `sent`; report the failure in the group without retrying.
        let report = format!(
            "External send failed for draft {} ({}): {}",
            card.id,
            channel_to_str(card.content.channel),
            err_msg
        );
        let conn = lock_db(&state);
        let _ = conn.execute(
            "INSERT INTO messages (id, group_id, kind, body, created_at, author_user_id)
             VALUES (?1, ?2, ?3, ?4, ?5, NULL)",
            params![
                new_id(),
                card.group_id,
                MessageKind::Text.as_str(),
                report,
                now_rfc3339(),
            ],
        );
    }

    (StatusCode::OK, Json(card)).into_response()
}

/// `POST /api/drafts/{id}/discard`
pub(crate) async fn discard_draft(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(id): AxumPath<String>,
    body_bytes: Bytes,
) -> Response {
    let req: DiscardDraftBody = match parse_optional_body(&body_bytes) {
        Ok(b) => b,
        Err(resp) => return *resp,
    };

    let conn = lock_db(&state);
    let row = match load_and_authorize(&conn, &id, &user, req.revision) {
        Ok(Ok(row)) => row,
        Ok(Err(resp)) => return resp,
        Err(err) => return db_error(err),
    };

    let now = now_rfc3339();
    let updated = match conn.execute(
        "UPDATE draft_cards
         SET status = 'discarded', updated_at = ?1, finalized_at = ?1
         WHERE id = ?2 AND status = 'pending' AND revision = ?3",
        params![now, id, row.revision],
    ) {
        Ok(n) => n,
        Err(err) => return db_error(err),
    };

    if updated == 0 {
        return match load_raw(&conn, &id) {
            Ok(Some(r)) if status_from_str(&r.status).is_final() => {
                error_response(StatusCode::CONFLICT, host_text::DRAFT_ALREADY_FINALIZED)
            }
            Ok(Some(_)) => error_response(StatusCode::CONFLICT, host_text::DRAFT_STALE),
            Ok(None) => error_response(StatusCode::NOT_FOUND, host_text::DRAFT_NOT_FOUND),
            Err(err) => db_error(err),
        };
    }

    match load_raw(&conn, &id).and_then(|opt| build_card(&conn, opt.expect("just discarded"))) {
        Ok(card) => (StatusCode::OK, Json(card)).into_response(),
        Err(err) => db_error(err),
    }
}
