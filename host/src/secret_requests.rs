//! Wave 3 P2-1: In-chat secret request cards (`contract-v0.4.6`).
//!
//! Security invariants:
//! - Secret values submitted to `POST /api/secret-requests/{id}/submit` are written
//!   directly to the target secret store (`mcp_servers.secrets` or `env_secrets`),
//!   validated for non-emptiness (`400 secret_value_required`), and NEVER echoed back,
//!   logged, or written to chat messages/events.
//! - Only the requesting bro's owner may submit or cancel (`403 not_bro_owner`).
//! - Each card is single-use (`409 secret_request_already_answered`).
//! - Returned `SecretRequestCard` exposes at most `keyLast4` after submission.

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use chrono::{Duration, Utc};
use robroz_contract::{
    host_text, CreateSecretRequest, SecretRequestCard, SecretRequestStatus, SecretRequestTarget,
    SecretRequests, SubmitSecretRequestBody, SECRET_REQUEST_DESCRIPTION_MAX,
    SECRET_REQUEST_LABEL_MAX,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;

use crate::extract::{Json, Path as AxumPath};
use crate::users::CurrentUser;
use crate::{
    bros, db_error, error_response, groups, lock_db, mcp, new_id, now_rfc3339, users, AppState,
};

pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS secret_requests (
            id TEXT PRIMARY KEY,
            group_id TEXT NOT NULL,
            bot_id TEXT NOT NULL,
            label TEXT NOT NULL,
            description TEXT,
            target_json TEXT NOT NULL,
            status TEXT NOT NULL,
            key_last4 TEXT,
            created_at TEXT NOT NULL,
            answered_at TEXT,
            expires_at TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_secret_requests_group_status
            ON secret_requests (group_id, status);
        CREATE TABLE IF NOT EXISTS env_secrets (
            env_name TEXT PRIMARY KEY,
            value TEXT NOT NULL,
            key_last4 TEXT,
            updated_at TEXT NOT NULL,
            updated_by_user_id TEXT
        );",
    )
}

#[derive(Debug, Deserialize)]
pub(crate) struct ListQuery {
    #[serde(default)]
    status: Option<String>,
}

fn status_to_str(status: SecretRequestStatus) -> &'static str {
    match status {
        SecretRequestStatus::Pending => "pending",
        SecretRequestStatus::Submitted => "submitted",
        SecretRequestStatus::Cancelled => "cancelled",
        SecretRequestStatus::Expired => "expired",
    }
}

fn status_from_str(s: &str) -> SecretRequestStatus {
    match s {
        "submitted" => SecretRequestStatus::Submitted,
        "cancelled" => SecretRequestStatus::Cancelled,
        "expired" => SecretRequestStatus::Expired,
        _ => SecretRequestStatus::Pending,
    }
}

fn last4(value: &str) -> Option<String> {
    if value.is_empty() {
        return None;
    }
    let n = value.chars().count();
    Some(value.chars().skip(n.saturating_sub(4)).collect())
}

fn is_expired(expires_at: Option<&str>, now: &str) -> bool {
    expires_at.is_some_and(|exp| exp <= now)
}

fn expire_stale_for_group(conn: &Connection, group_id: &str, now: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE secret_requests
         SET status = 'expired'
         WHERE group_id = ?1 AND status = 'pending' AND expires_at IS NOT NULL AND expires_at <= ?2",
        params![group_id, now],
    )?;
    Ok(())
}

fn load_bot_name(conn: &Connection, bot_id: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT name FROM bots WHERE id = ?1", [bot_id], |r| {
        r.get(0)
    })
    .optional()
}

#[allow(clippy::too_many_arguments)]
fn build_card(
    conn: &Connection,
    id: String,
    group_id: String,
    bot_id: String,
    label: String,
    description: Option<String>,
    target_json: &str,
    status_str: &str,
    key_last4: Option<String>,
    created_at: String,
    answered_at: Option<String>,
    expires_at: Option<String>,
) -> rusqlite::Result<SecretRequestCard> {
    let bot_name = load_bot_name(conn, &bot_id)?.unwrap_or_else(|| bot_id.clone());
    let (owner_user_id, owner_name) = users::owner_of(conn, &bot_id)?;
    let target: SecretRequestTarget =
        serde_json::from_str(target_json).unwrap_or(SecretRequestTarget::EnvSecret {
            env_name: String::new(),
        });
    Ok(SecretRequestCard {
        id,
        group_id,
        bot_id,
        bot_name,
        label,
        description,
        target,
        status: status_from_str(status_str),
        owner_user_id,
        owner_name,
        key_last4,
        created_at,
        answered_at,
        expires_at,
    })
}

fn load_card_by_id(conn: &Connection, id: &str) -> rusqlite::Result<Option<SecretRequestCard>> {
    let raw = conn
        .query_row(
            "SELECT id, group_id, bot_id, label, description, target_json, status,
                    key_last4, created_at, answered_at, expires_at
             FROM secret_requests WHERE id = ?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, Option<String>>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, Option<String>>(9)?,
                    r.get::<_, Option<String>>(10)?,
                ))
            },
        )
        .optional()?;
    match raw {
        Some((
            id,
            group_id,
            bot_id,
            label,
            description,
            target_json,
            status_str,
            key_last4,
            created_at,
            answered_at,
            expires_at,
        )) => Ok(Some(build_card(
            conn,
            id,
            group_id,
            bot_id,
            label,
            description,
            &target_json,
            &status_str,
            key_last4,
            created_at,
            answered_at,
            expires_at,
        )?)),
        None => Ok(None),
    }
}

fn validate_target(target: &SecretRequestTarget) -> Result<(), &'static str> {
    match target {
        SecretRequestTarget::McpServerSecret {
            server_id,
            secret_name,
        } => {
            if server_id.trim().is_empty() || secret_name.trim().is_empty() {
                return Err("target serverId and secretName are required");
            }
            Ok(())
        }
        SecretRequestTarget::EnvSecret { env_name } => {
            let trimmed = env_name.trim();
            if trimmed.is_empty()
                || !trimmed
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_')
            {
                return Err("invalid envName");
            }
            Ok(())
        }
    }
}

/// `POST /api/groups/{id}/secret-requests`
pub(crate) async fn create(
    State(state): State<AppState>,
    AxumPath(group_id): AxumPath<String>,
    Extension(user): Extension<CurrentUser>,
    Json(body): Json<CreateSecretRequest>,
) -> Response {
    let label = body.label.trim().to_string();
    if label.is_empty() || label.chars().count() > SECRET_REQUEST_LABEL_MAX {
        return error_response(StatusCode::BAD_REQUEST, "label is empty or too long");
    }
    let description = body
        .description
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    if description
        .as_ref()
        .is_some_and(|d| d.chars().count() > SECRET_REQUEST_DESCRIPTION_MAX)
    {
        return error_response(StatusCode::BAD_REQUEST, "description is too long");
    }
    if let Err(msg) = validate_target(&body.target) {
        return error_response(StatusCode::BAD_REQUEST, msg);
    }

    let conn = lock_db(&state);
    match groups::user_can_see_group(&conn, &group_id, &user) {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, host_text::GROUP_NOT_FOUND),
        Ok(Some(false)) => {
            return error_response(StatusCode::FORBIDDEN, host_text::NOT_GROUP_MEMBER)
        }
        Ok(Some(true)) => {}
        Err(err) => return db_error(err),
    }
    let bot_id = body.bot_id.trim().to_string();
    match load_bot_name(&conn, &bot_id) {
        Ok(Some(_)) => {}
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "bot not found"),
        Err(err) => return db_error(err),
    }

    let id = new_id();
    let now = now_rfc3339();
    let expires_at = body.expires_in_secs.filter(|&s| s > 0).map(|secs| {
        let clamped = secs.min(30 * 86_400) as i64;
        (Utc::now() + Duration::seconds(clamped)).to_rfc3339()
    });
    let target_json = match serde_json::to_string(&body.target) {
        Ok(j) => j,
        Err(_) => return error_response(StatusCode::BAD_REQUEST, "invalid target"),
    };

    let res = conn.execute(
        "INSERT INTO secret_requests
            (id, group_id, bot_id, label, description, target_json, status, key_last4, created_at, answered_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, NULL, ?9)",
        params![
            id,
            group_id,
            bot_id,
            label,
            description,
            target_json,
            status_to_str(SecretRequestStatus::Pending),
            now,
            expires_at,
        ],
    );
    if let Err(err) = res {
        return db_error(err);
    }

    match load_card_by_id(&conn, &id) {
        Ok(Some(card)) => (StatusCode::CREATED, Json(card)).into_response(),
        Ok(None) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "secret request lost"),
        Err(err) => db_error(err),
    }
}

/// `GET /api/groups/{id}/secret-requests?status=pending|all`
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
        "SELECT id, group_id, bot_id, label, description, target_json, status,
                key_last4, created_at, answered_at, expires_at
         FROM secret_requests
         WHERE group_id = ?1
         ORDER BY created_at DESC, id DESC"
    } else {
        "SELECT id, group_id, bot_id, label, description, target_json, status,
                key_last4, created_at, answered_at, expires_at
         FROM secret_requests
         WHERE group_id = ?1 AND status = 'pending'
         ORDER BY created_at DESC, id DESC"
    };

    let rows: rusqlite::Result<Vec<_>> = (|| {
        let mut stmt = conn.prepare(sql)?;
        let iter = stmt.query_map([&group_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, Option<String>>(4)?,
                r.get::<_, String>(5)?,
                r.get::<_, String>(6)?,
                r.get::<_, Option<String>>(7)?,
                r.get::<_, String>(8)?,
                r.get::<_, Option<String>>(9)?,
                r.get::<_, Option<String>>(10)?,
            ))
        })?;
        iter.collect()
    })();

    let raw_rows = match rows {
        Ok(r) => r,
        Err(err) => return db_error(err),
    };

    let mut requests = Vec::with_capacity(raw_rows.len());
    for (
        id,
        gid,
        bot_id,
        label,
        description,
        target_json,
        status_str,
        key_last4,
        created_at,
        answered_at,
        expires_at,
    ) in raw_rows
    {
        match build_card(
            &conn,
            id,
            gid,
            bot_id,
            label,
            description,
            &target_json,
            &status_str,
            key_last4,
            created_at,
            answered_at,
            expires_at,
        ) {
            Ok(card) => requests.push(card),
            Err(err) => return db_error(err),
        }
    }

    (StatusCode::OK, Json(SecretRequests { requests })).into_response()
}

/// `POST /api/secret-requests/{id}/submit`
pub(crate) async fn submit(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(user): Extension<CurrentUser>,
    Json(body): Json<SubmitSecretRequestBody>,
) -> Response {
    let secret_value = body.value.trim().to_string();
    let mut evict_server: Option<String> = None;

    let response = {
        let conn = lock_db(&state);
        let card = match load_card_by_id(&conn, &id) {
            Ok(Some(c)) => c,
            Ok(None) => {
                return error_response(StatusCode::NOT_FOUND, host_text::SECRET_REQUEST_NOT_FOUND);
            }
            Err(err) => return db_error(err),
        };

        // Owner-only enforcement
        match bros::owned_by(&conn, &card.bot_id, &user) {
            Ok(Some(true)) => {}
            Ok(_) => {
                let owner = users::owner_of(&conn, &card.bot_id).unwrap_or((None, None));
                return bros::not_owner(owner);
            }
            Err(err) => return db_error(err),
        }

        let now = now_rfc3339();
        if card.status != SecretRequestStatus::Pending {
            return error_response(
                StatusCode::CONFLICT,
                host_text::SECRET_REQUEST_ALREADY_ANSWERED,
            );
        }
        if is_expired(card.expires_at.as_deref(), &now) {
            let _ = conn.execute(
                "UPDATE secret_requests SET status = 'expired' WHERE id = ?1",
                [&id],
            );
            return error_response(
                StatusCode::CONFLICT,
                host_text::SECRET_REQUEST_ALREADY_ANSWERED,
            );
        }

        if secret_value.is_empty() {
            return error_response(StatusCode::BAD_REQUEST, host_text::SECRET_VALUE_REQUIRED);
        }

        let stored_last4 = match &card.target {
            SecretRequestTarget::McpServerSecret {
                server_id,
                secret_name,
            } => match mcp::upsert_server_secret(&conn, server_id, secret_name, &secret_value) {
                Ok(Ok(l4)) => {
                    evict_server = Some(server_id.clone());
                    l4
                }
                Ok(Err((st, msg))) => return error_response(st, msg),
                Err(err) => return db_error(err),
            },
            SecretRequestTarget::EnvSecret { env_name } => {
                let l4 = last4(&secret_value);
                let res = conn.execute(
                    "INSERT INTO env_secrets (env_name, value, key_last4, updated_at, updated_by_user_id)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(env_name) DO UPDATE SET
                        value = excluded.value,
                        key_last4 = excluded.key_last4,
                        updated_at = excluded.updated_at,
                        updated_by_user_id = excluded.updated_by_user_id",
                    params![env_name, secret_value, l4, now, user.0],
                );
                if let Err(err) = res {
                    return db_error(err);
                }
                l4
            }
        };

        if let Err(err) = conn.execute(
            "UPDATE secret_requests
             SET status = 'submitted', key_last4 = ?1, answered_at = ?2
             WHERE id = ?3",
            params![stored_last4, now, id],
        ) {
            return db_error(err);
        }

        match load_card_by_id(&conn, &id) {
            Ok(Some(updated)) => (StatusCode::OK, Json(updated)).into_response(),
            Ok(None) => error_response(StatusCode::NOT_FOUND, host_text::SECRET_REQUEST_NOT_FOUND),
            Err(err) => db_error(err),
        }
    };

    if let Some(sid) = evict_server {
        state.mcp.evict(&sid);
    }
    response
}

/// `POST /api/secret-requests/{id}/cancel`
pub(crate) async fn cancel(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    let conn = lock_db(&state);
    let card = match load_card_by_id(&conn, &id) {
        Ok(Some(c)) => c,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, host_text::SECRET_REQUEST_NOT_FOUND);
        }
        Err(err) => return db_error(err),
    };

    match bros::owned_by(&conn, &card.bot_id, &user) {
        Ok(Some(true)) => {}
        Ok(_) => {
            let owner = users::owner_of(&conn, &card.bot_id).unwrap_or((None, None));
            return bros::not_owner(owner);
        }
        Err(err) => return db_error(err),
    }

    let now = now_rfc3339();
    if card.status != SecretRequestStatus::Pending || is_expired(card.expires_at.as_deref(), &now) {
        return error_response(
            StatusCode::CONFLICT,
            host_text::SECRET_REQUEST_ALREADY_ANSWERED,
        );
    }

    if let Err(err) = conn.execute(
        "UPDATE secret_requests SET status = 'cancelled', answered_at = ?1 WHERE id = ?2",
        params![now, id],
    ) {
        return db_error(err);
    }

    match load_card_by_id(&conn, &id) {
        Ok(Some(updated)) => (StatusCode::OK, Json(updated)).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, host_text::SECRET_REQUEST_NOT_FOUND),
        Err(err) => db_error(err),
    }
}
