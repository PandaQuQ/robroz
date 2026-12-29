//! Wave 4 P3-1: Editable routine proposal cards (`contract-v0.4.7`).
//!
//! - User edits stay on the same card id and increment `revision`.
//! - When a pending or unsuperseded expired proposal is re-proposed by the same
//!   bro in the same group, the old card becomes `superseded` with
//!   `supersededByCardId` and the new card has `supersedesCardId` and
//!   `revision = old.revision + 1`.
//! - Responding to a `superseded` or `expired` card, or with a stale
//!   `revision`, returns `409 routine_proposal_stale`.
//! - Only the proposing bro's owner may edit, accept, or dismiss
//!   (`403 not_bro_owner`).

use axum::body::Bytes;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use chrono::{Duration, SecondsFormat, Utc};
use robroz_contract::{
    host_text, AcceptRoutineProposalBody, AcceptRoutineProposalResponse, CreateRoutineProposal,
    EditRoutineProposalBody, RoutineProposalCard, RoutineProposalDraft, RoutineProposalStatus,
    RoutineProposals, Schedule, ScheduleEntry,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;

use crate::extract::{Json, Path as AxumPath};
use crate::users::CurrentUser;
use crate::{
    bros, db_error, error_response, groups, lock_db, new_id, now_rfc3339, schedule, users,
    AppState, TENANT_ID,
};

pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS routine_proposals (
            id TEXT PRIMARY KEY,
            group_id TEXT NOT NULL,
            bot_id TEXT NOT NULL,
            assignee_bot_id TEXT NOT NULL,
            cron TEXT NOT NULL,
            prompt TEXT NOT NULL,
            status TEXT NOT NULL,
            revision INTEGER NOT NULL DEFAULT 1,
            supersedes_card_id TEXT,
            superseded_by_card_id TEXT,
            schedule_id TEXT,
            created_at TEXT NOT NULL,
            answered_at TEXT,
            expires_at TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_routine_proposals_group_status
            ON routine_proposals (group_id, status);",
    )
}

#[derive(Debug, Deserialize)]
pub(crate) struct ListQuery {
    #[serde(default)]
    status: Option<String>,
}

fn status_to_str(status: RoutineProposalStatus) -> &'static str {
    match status {
        RoutineProposalStatus::Pending => "pending",
        RoutineProposalStatus::Accepted => "accepted",
        RoutineProposalStatus::Dismissed => "dismissed",
        RoutineProposalStatus::Superseded => "superseded",
        RoutineProposalStatus::Expired => "expired",
    }
}

fn status_from_str(s: &str) -> RoutineProposalStatus {
    match s {
        "accepted" => RoutineProposalStatus::Accepted,
        "dismissed" => RoutineProposalStatus::Dismissed,
        "superseded" => RoutineProposalStatus::Superseded,
        "expired" => RoutineProposalStatus::Expired,
        _ => RoutineProposalStatus::Pending,
    }
}

fn load_bot_name(conn: &Connection, bot_id: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT name FROM bots WHERE id = ?1", [bot_id], |r| {
        r.get(0)
    })
    .optional()
}

fn expire_stale_for_group(conn: &Connection, group_id: &str, now: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE routine_proposals
         SET status = 'expired'
         WHERE group_id = ?1 AND status = 'pending' AND expires_at IS NOT NULL AND expires_at <= ?2",
        params![group_id, now],
    )?;
    Ok(())
}

fn expire_if_past(conn: &Connection, id: &str, now: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE routine_proposals
         SET status = 'expired'
         WHERE id = ?1 AND status = 'pending' AND expires_at IS NOT NULL AND expires_at <= ?2",
        params![id, now],
    )?;
    Ok(())
}

struct RawProposalRow {
    id: String,
    group_id: String,
    bot_id: String,
    assignee_bot_id: String,
    cron: String,
    prompt: String,
    status: String,
    revision: i64,
    supersedes_card_id: Option<String>,
    superseded_by_card_id: Option<String>,
    schedule_id: Option<String>,
    created_at: String,
    answered_at: Option<String>,
    expires_at: Option<String>,
}

fn row_from_sql(r: &rusqlite::Row<'_>) -> rusqlite::Result<RawProposalRow> {
    Ok(RawProposalRow {
        id: r.get(0)?,
        group_id: r.get(1)?,
        bot_id: r.get(2)?,
        assignee_bot_id: r.get(3)?,
        cron: r.get(4)?,
        prompt: r.get(5)?,
        status: r.get(6)?,
        revision: r.get(7)?,
        supersedes_card_id: r.get(8)?,
        superseded_by_card_id: r.get(9)?,
        schedule_id: r.get(10)?,
        created_at: r.get(11)?,
        answered_at: r.get(12)?,
        expires_at: r.get(13)?,
    })
}

fn build_card(conn: &Connection, row: RawProposalRow) -> rusqlite::Result<RoutineProposalCard> {
    let bot_name = load_bot_name(conn, &row.bot_id)?.unwrap_or_else(|| row.bot_id.clone());
    let (owner_user_id, owner_name) = users::owner_of(conn, &row.bot_id)?;
    Ok(RoutineProposalCard {
        id: row.id,
        group_id: row.group_id,
        bot_id: row.bot_id,
        bot_name,
        draft: RoutineProposalDraft {
            assignee_bot_id: row.assignee_bot_id,
            cron: row.cron,
            prompt: row.prompt,
        },
        status: status_from_str(&row.status),
        revision: row.revision.max(1) as u32,
        supersedes_card_id: row.supersedes_card_id,
        superseded_by_card_id: row.superseded_by_card_id,
        schedule_id: row.schedule_id,
        owner_user_id,
        owner_name,
        created_at: row.created_at,
        answered_at: row.answered_at,
        expires_at: row.expires_at,
    })
}

const SELECT_COLS: &str = "id, group_id, bot_id, assignee_bot_id, cron, prompt, status, revision,
                           supersedes_card_id, superseded_by_card_id, schedule_id, created_at,
                           answered_at, expires_at";

fn load_card_by_id(conn: &Connection, id: &str) -> rusqlite::Result<Option<RoutineProposalCard>> {
    let raw = conn
        .query_row(
            &format!("SELECT {SELECT_COLS} FROM routine_proposals WHERE id = ?1"),
            [id],
            row_from_sql,
        )
        .optional()?;
    match raw {
        Some(row) => build_card(conn, row).map(Some),
        None => Ok(None),
    }
}

fn validate_draft(
    conn: &Connection,
    group_id: &str,
    assignee_bot_id: &str,
    cron_text: &str,
    prompt: &str,
) -> rusqlite::Result<Result<chrono::DateTime<Utc>, (StatusCode, &'static str)>> {
    let member: i64 = conn.query_row(
        "SELECT COUNT(*) FROM memberships WHERE group_id = ?1 AND bot_id = ?2",
        params![group_id, assignee_bot_id],
        |r| r.get(0),
    )?;
    if member == 0 {
        return Ok(Err((StatusCode::BAD_REQUEST, host_text::BOT_NOT_IN_GROUP)));
    }
    if prompt.is_empty() {
        return Ok(Err((StatusCode::BAD_REQUEST, host_text::NEED_TEXT)));
    }
    let Some(next) =
        schedule::parse_cron(cron_text).and_then(|cron| schedule::next_after(&cron, Utc::now()))
    else {
        return Ok(Err((StatusCode::BAD_REQUEST, host_text::BAD_CRON)));
    };
    Ok(Ok(next))
}

/// `POST /api/groups/{id}/routine-proposals`
pub(crate) async fn create(
    State(state): State<AppState>,
    AxumPath(group_id): AxumPath<String>,
    Extension(user): Extension<CurrentUser>,
    Json(body): Json<CreateRoutineProposal>,
) -> Response {
    let bot_id = body.bot_id.trim().to_string();
    let assignee_bot_id = body.assignee_bot_id.trim().to_string();
    let cron = body.cron.trim().to_string();
    let prompt = body.prompt.trim().to_string();

    let conn = lock_db(&state);
    match groups::user_can_see_group(&conn, &group_id, &user) {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, host_text::GROUP_NOT_FOUND),
        Ok(Some(false)) => {
            return error_response(StatusCode::FORBIDDEN, host_text::NOT_GROUP_MEMBER)
        }
        Ok(Some(true)) => {}
        Err(err) => return db_error(err),
    }

    match load_bot_name(&conn, &bot_id) {
        Ok(Some(_)) => {}
        Ok(None) => return error_response(StatusCode::NOT_FOUND, host_text::BRO_NOT_FOUND),
        Err(err) => return db_error(err),
    }

    match validate_draft(&conn, &group_id, &assignee_bot_id, &cron, &prompt) {
        Ok(Ok(_)) => {}
        Ok(Err((status, msg))) => return error_response(status, msg),
        Err(err) => return db_error(err),
    }

    let now = now_rfc3339();
    if let Err(err) = expire_stale_for_group(&conn, &group_id, &now) {
        return db_error(err);
    }

    let expires_at = body.expires_in_secs.filter(|&s| s > 0).map(|secs| {
        let clamped = secs.min(30 * 86_400) as i64;
        (Utc::now() + Duration::seconds(clamped)).to_rfc3339_opts(SecondsFormat::Millis, true)
    });

    let id = new_id();
    let tx_res: rusqlite::Result<()> = (|| {
        let tx = conn.unchecked_transaction()?;
        // Re-issue: if the same bro has a pending or unsuperseded expired proposal
        // in this group, supersede it and bump revision.
        let prior: Option<(String, i64)> = tx
            .query_row(
                "SELECT id, revision FROM routine_proposals
                 WHERE group_id = ?1 AND bot_id = ?2
                   AND status IN ('pending', 'expired')
                   AND superseded_by_card_id IS NULL
                 ORDER BY created_at DESC, id DESC
                 LIMIT 1",
                params![group_id, bot_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        let (supersedes_card_id, revision) = match prior {
            Some((old_id, old_rev)) => {
                tx.execute(
                    "UPDATE routine_proposals
                     SET status = 'superseded', superseded_by_card_id = ?1
                     WHERE id = ?2",
                    params![id, old_id],
                )?;
                (Some(old_id), old_rev.max(1) + 1)
            }
            None => (None, 1),
        };

        tx.execute(
            "INSERT INTO routine_proposals
                (id, group_id, bot_id, assignee_bot_id, cron, prompt, status, revision,
                 supersedes_card_id, superseded_by_card_id, schedule_id, created_at, answered_at, expires_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, NULL, NULL, ?10, NULL, ?11)",
            params![
                id,
                group_id,
                bot_id,
                assignee_bot_id,
                cron,
                prompt,
                status_to_str(RoutineProposalStatus::Pending),
                revision,
                supersedes_card_id,
                now,
                expires_at,
            ],
        )?;
        tx.commit()?;
        Ok(())
    })();

    if let Err(err) = tx_res {
        return db_error(err);
    }

    match load_card_by_id(&conn, &id) {
        Ok(Some(card)) => (StatusCode::CREATED, Json(card)).into_response(),
        Ok(None) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            host_text::ROUTINE_PROPOSAL_NOT_FOUND,
        ),
        Err(err) => db_error(err),
    }
}

/// `GET /api/groups/{id}/routine-proposals?status=pending|all`
pub(crate) async fn list(
    State(state): State<AppState>,
    AxumPath(group_id): AxumPath<String>,
    Extension(user): Extension<CurrentUser>,
    Query(query): Query<ListQuery>,
) -> Response {
    let show_all = query
        .status
        .as_deref()
        .is_some_and(|s| s.eq_ignore_ascii_case("all"));

    let conn = lock_db(&state);
    match groups::user_can_see_group(&conn, &group_id, &user) {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, host_text::GROUP_NOT_FOUND),
        Ok(Some(false)) => {
            return error_response(StatusCode::FORBIDDEN, host_text::NOT_GROUP_MEMBER)
        }
        Ok(Some(true)) => {}
        Err(err) => return db_error(err),
    }

    let now = now_rfc3339();
    if let Err(err) = expire_stale_for_group(&conn, &group_id, &now) {
        return db_error(err);
    }

    let sql = if show_all {
        format!(
            "SELECT {SELECT_COLS} FROM routine_proposals
             WHERE group_id = ?1
             ORDER BY created_at DESC, id DESC"
        )
    } else {
        format!(
            "SELECT {SELECT_COLS} FROM routine_proposals
             WHERE group_id = ?1 AND status = 'pending'
             ORDER BY created_at DESC, id DESC"
        )
    };

    let raw_rows: rusqlite::Result<Vec<RawProposalRow>> = (|| {
        let mut stmt = conn.prepare(&sql)?;
        let iter = stmt.query_map([&group_id], row_from_sql)?;
        iter.collect()
    })();

    let raw_rows = match raw_rows {
        Ok(r) => r,
        Err(err) => return db_error(err),
    };

    let mut proposals = Vec::with_capacity(raw_rows.len());
    for row in raw_rows {
        match build_card(&conn, row) {
            Ok(card) => proposals.push(card),
            Err(err) => return db_error(err),
        }
    }

    (StatusCode::OK, Json(RoutineProposals { proposals })).into_response()
}

#[allow(clippy::result_large_err)]
fn check_owner_and_state(
    conn: &Connection,
    id: &str,
    user: &CurrentUser,
    expected_revision: Option<u32>,
) -> Result<RoutineProposalCard, Response> {
    let now = now_rfc3339();
    if let Err(err) = expire_if_past(conn, id, &now) {
        return Err(db_error(err));
    }

    let card = match load_card_by_id(conn, id) {
        Ok(Some(c)) => c,
        Ok(None) => {
            return Err(error_response(
                StatusCode::NOT_FOUND,
                host_text::ROUTINE_PROPOSAL_NOT_FOUND,
            ));
        }
        Err(err) => return Err(db_error(err)),
    };

    match bros::owned_by(conn, &card.bot_id, user) {
        Ok(Some(true)) => {}
        Ok(_) => {
            let owner = users::owner_of(conn, &card.bot_id).unwrap_or((None, None));
            return Err(bros::not_owner(owner));
        }
        Err(err) => return Err(db_error(err)),
    }

    match card.status {
        RoutineProposalStatus::Superseded | RoutineProposalStatus::Expired => {
            return Err(error_response(
                StatusCode::CONFLICT,
                host_text::ROUTINE_PROPOSAL_STALE,
            ));
        }
        RoutineProposalStatus::Accepted | RoutineProposalStatus::Dismissed => {
            return Err(error_response(
                StatusCode::CONFLICT,
                host_text::ROUTINE_PROPOSAL_ALREADY_ANSWERED,
            ));
        }
        RoutineProposalStatus::Pending => {}
    }

    if let Some(rev) = expected_revision {
        if rev != card.revision {
            return Err(error_response(
                StatusCode::CONFLICT,
                host_text::ROUTINE_PROPOSAL_STALE,
            ));
        }
    }

    Ok(card)
}

/// `PATCH /api/routine-proposals/{id}`
pub(crate) async fn edit(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(user): Extension<CurrentUser>,
    Json(body): Json<EditRoutineProposalBody>,
) -> Response {
    if body.assignee_bot_id.is_none() && body.cron.is_none() && body.prompt.is_none() {
        return error_response(StatusCode::BAD_REQUEST, host_text::NOTHING_TO_CHANGE);
    }

    let conn = lock_db(&state);
    let card = match check_owner_and_state(&conn, &id, &user, body.revision) {
        Ok(c) => c,
        Err(resp) => return resp,
    };

    let new_assignee = body
        .assignee_bot_id
        .as_deref()
        .map(str::trim)
        .unwrap_or(&card.draft.assignee_bot_id)
        .to_string();
    let new_cron = body
        .cron
        .as_deref()
        .map(str::trim)
        .unwrap_or(&card.draft.cron)
        .to_string();
    let new_prompt = body
        .prompt
        .as_deref()
        .map(str::trim)
        .unwrap_or(&card.draft.prompt)
        .to_string();

    match validate_draft(&conn, &card.group_id, &new_assignee, &new_cron, &new_prompt) {
        Ok(Ok(_)) => {}
        Ok(Err((status, msg))) => return error_response(status, msg),
        Err(err) => return db_error(err),
    }

    let next_revision = (card.revision + 1) as i64;
    if let Err(err) = conn.execute(
        "UPDATE routine_proposals
         SET assignee_bot_id = ?1, cron = ?2, prompt = ?3, revision = ?4
         WHERE id = ?5 AND status = 'pending'",
        params![new_assignee, new_cron, new_prompt, next_revision, id],
    ) {
        return db_error(err);
    }

    match load_card_by_id(&conn, &id) {
        Ok(Some(updated)) => (StatusCode::OK, Json(updated)).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, host_text::ROUTINE_PROPOSAL_NOT_FOUND),
        Err(err) => db_error(err),
    }
}

/// `POST /api/routine-proposals/{id}/accept`
pub(crate) async fn accept(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(user): Extension<CurrentUser>,
    raw_body: Bytes,
) -> Response {
    let body: AcceptRoutineProposalBody = if raw_body.is_empty() {
        AcceptRoutineProposalBody::default()
    } else {
        match serde_json::from_slice(&raw_body) {
            Ok(b) => b,
            Err(_) => {
                return error_response(
                    StatusCode::UNPROCESSABLE_ENTITY,
                    host_text::BAD_REQUEST_FORMAT,
                );
            }
        }
    };

    let conn = lock_db(&state);
    let card = match check_owner_and_state(&conn, &id, &user, body.revision) {
        Ok(c) => c,
        Err(resp) => return resp,
    };

    let next = match validate_draft(
        &conn,
        &card.group_id,
        &card.draft.assignee_bot_id,
        &card.draft.cron,
        &card.draft.prompt,
    ) {
        Ok(Ok(next)) => next,
        Ok(Err((status, msg))) => return error_response(status, msg),
        Err(err) => return db_error(err),
    };

    let schedule_id = new_id();
    let now = now_rfc3339();
    let next_run_at = schedule::stamp(next);

    let tx_res: rusqlite::Result<()> = (|| {
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO schedules (id, tenant_id, group_id, assignee_bot_id, cron, prompt,
                                    next_run_at, last_task_id, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8)",
            params![
                schedule_id,
                TENANT_ID,
                card.group_id,
                card.draft.assignee_bot_id,
                card.draft.cron,
                card.draft.prompt,
                next_run_at,
                now,
            ],
        )?;
        tx.execute(
            "UPDATE routine_proposals
             SET status = 'accepted', schedule_id = ?1, answered_at = ?2
             WHERE id = ?3 AND status = 'pending'",
            params![schedule_id, now, id],
        )?;
        tx.commit()?;
        Ok(())
    })();

    if let Err(err) = tx_res {
        return db_error(err);
    }

    let proposal = match load_card_by_id(&conn, &id) {
        Ok(Some(p)) => p,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, host_text::ROUTINE_PROPOSAL_NOT_FOUND)
        }
        Err(err) => return db_error(err),
    };

    let schedule_entry = ScheduleEntry {
        schedule: Schedule {
            id: schedule_id,
            group_id: card.group_id,
            assignee_bot_id: card.draft.assignee_bot_id,
            cron: card.draft.cron,
            prompt: card.draft.prompt,
            next_run_at,
            last_task_id: None,
        },
        paused: false,
    };

    (
        StatusCode::OK,
        Json(AcceptRoutineProposalResponse {
            proposal,
            schedule: schedule_entry,
        }),
    )
        .into_response()
}

/// `POST /api/routine-proposals/{id}/dismiss`
pub(crate) async fn dismiss(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    let conn = lock_db(&state);
    if let Err(resp) = check_owner_and_state(&conn, &id, &user, None) {
        return resp;
    }

    let now = now_rfc3339();
    if let Err(err) = conn.execute(
        "UPDATE routine_proposals
         SET status = 'dismissed', answered_at = ?1
         WHERE id = ?2 AND status = 'pending'",
        params![now, id],
    ) {
        return db_error(err);
    }

    match load_card_by_id(&conn, &id) {
        Ok(Some(updated)) => (StatusCode::OK, Json(updated)).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, host_text::ROUTINE_PROPOSAL_NOT_FOUND),
        Err(err) => db_error(err),
    }
}
