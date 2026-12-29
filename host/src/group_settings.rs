//! Wave 5 P4-1: Channel / room settings (`contract-v0.4.8`).
//!
//! - `GET /api/groups/{id}/settings`
//! - `PATCH /api/groups/{id}/settings`
//!
//! Shared channel instructions, a relative working directory under the group
//! workspace, and the reply policy (`auto_route` | `leader_first` | `mention_only`).

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use robroz_contract::{
    host_text, validate_relative_workdir, GroupSettings, PatchGroupSettings, ReplyPolicy,
    GROUP_INSTRUCTIONS_MAX_CHARS,
};
use rusqlite::{params, Connection, OptionalExtension};

use crate::extract::{Json, Path as AxumPath};
use crate::users::CurrentUser;
use crate::{db_error, error_response, groups, lock_db, now_rfc3339, AppState};

pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS group_settings (
            group_id TEXT PRIMARY KEY,
            instructions TEXT,
            workdir TEXT,
            reply_policy TEXT NOT NULL DEFAULT 'auto_route',
            updated_at TEXT NOT NULL
        );",
    )
}

fn policy_to_str(policy: ReplyPolicy) -> &'static str {
    match policy {
        ReplyPolicy::AutoRoute => "auto_route",
        ReplyPolicy::LeaderFirst => "leader_first",
        ReplyPolicy::MentionOnly => "mention_only",
    }
}

fn policy_from_str(s: &str) -> ReplyPolicy {
    match s {
        "leader_first" => ReplyPolicy::LeaderFirst,
        "mention_only" => ReplyPolicy::MentionOnly,
        _ => ReplyPolicy::AutoRoute,
    }
}

pub(crate) fn load(conn: &Connection, group_id: &str) -> rusqlite::Result<GroupSettings> {
    let row = conn
        .query_row(
            "SELECT instructions, workdir, reply_policy FROM group_settings WHERE group_id = ?1",
            [group_id],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                ))
            },
        )
        .optional()?;
    Ok(match row {
        Some((instructions, workdir, policy)) => GroupSettings {
            group_id: group_id.to_string(),
            instructions,
            workdir,
            reply_policy: policy_from_str(&policy),
        },
        None => GroupSettings::defaults(group_id),
    })
}

pub(crate) fn reply_policy(conn: &Connection, group_id: &str) -> rusqlite::Result<ReplyPolicy> {
    let policy: Option<String> = conn
        .query_row(
            "SELECT reply_policy FROM group_settings WHERE group_id = ?1",
            [group_id],
            |r| r.get(0),
        )
        .optional()?;
    Ok(policy.as_deref().map(policy_from_str).unwrap_or_default())
}

pub(crate) fn instructions_prompt_section(
    conn: &Connection,
    group_id: &str,
) -> rusqlite::Result<Option<String>> {
    let instructions: Option<String> = conn
        .query_row(
            "SELECT instructions FROM group_settings WHERE group_id = ?1",
            [group_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(instructions
        .filter(|s| !s.trim().is_empty())
        .map(|text| format!("Channel instructions for this group:\n{text}")))
}

pub(crate) fn workdir_for(conn: &Connection, group_id: &str) -> rusqlite::Result<Option<String>> {
    let workdir: Option<String> = conn
        .query_row(
            "SELECT workdir FROM group_settings WHERE group_id = ?1",
            [group_id],
            |r| r.get(0),
        )
        .optional()?
        .flatten();
    Ok(workdir.filter(|w| validate_relative_workdir(w)))
}

/// `GET /api/groups/{id}/settings`
pub(crate) async fn get_settings(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(group_id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    match groups::user_can_see_group(&conn, &group_id, &user) {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, host_text::GROUP_NOT_FOUND),
        Ok(Some(false)) => {
            return error_response(StatusCode::FORBIDDEN, host_text::NOT_GROUP_MEMBER)
        }
        Ok(Some(true)) => {}
        Err(err) => return db_error(err),
    }
    match load(&conn, &group_id) {
        Ok(settings) => (StatusCode::OK, Json(settings)).into_response(),
        Err(err) => db_error(err),
    }
}

/// `PATCH /api/groups/{id}/settings`
pub(crate) async fn patch_settings(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(group_id): AxumPath<String>,
    Json(body): Json<PatchGroupSettings>,
) -> Response {
    let conn = lock_db(&state);
    match groups::user_can_manage_group(&conn, &group_id, &user) {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, host_text::GROUP_NOT_FOUND),
        Ok(Some(Err(msg))) => return error_response(StatusCode::FORBIDDEN, msg),
        Ok(Some(Ok(()))) => {}
        Err(err) => return db_error(err),
    }

    if body.instructions.is_none() && body.workdir.is_none() && body.reply_policy.is_none() {
        return error_response(StatusCode::BAD_REQUEST, host_text::NOTHING_TO_CHANGE);
    }

    let mut current = match load(&conn, &group_id) {
        Ok(s) => s,
        Err(err) => return db_error(err),
    };

    if let Some(opt_instructions) = body.instructions {
        match opt_instructions {
            None => current.instructions = None,
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    current.instructions = None;
                } else if trimmed.chars().count() > GROUP_INSTRUCTIONS_MAX_CHARS {
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        host_text::INSTRUCTION_TOO_LONG,
                    );
                } else {
                    current.instructions = Some(trimmed.to_string());
                }
            }
        }
    }

    if let Some(opt_workdir) = body.workdir {
        match opt_workdir {
            None => current.workdir = None,
            Some(raw) => {
                let trimmed = raw.trim();
                if trimmed.is_empty() {
                    current.workdir = None;
                } else if !validate_relative_workdir(trimmed) {
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        host_text::GROUP_WORKDIR_INVALID,
                    );
                } else {
                    current.workdir = Some(trimmed.to_string());
                }
            }
        }
    }

    if let Some(policy) = body.reply_policy {
        current.reply_policy = policy;
    }

    let now = now_rfc3339();
    if let Err(err) = conn.execute(
        "INSERT INTO group_settings (group_id, instructions, workdir, reply_policy, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT(group_id) DO UPDATE SET
             instructions = excluded.instructions,
             workdir = excluded.workdir,
             reply_policy = excluded.reply_policy,
             updated_at = excluded.updated_at",
        params![
            current.group_id,
            current.instructions,
            current.workdir,
            policy_to_str(current.reply_policy),
            now,
        ],
    ) {
        return db_error(err);
    }

    (StatusCode::OK, Json(current)).into_response()
}
