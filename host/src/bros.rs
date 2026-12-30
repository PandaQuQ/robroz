//! Bros and private chats.
//!
//! A bro is a `bots` row. A private chat (DM) is an ordinary group whose only
//! member is that bro, marked by `groups.dm_bot_id`, so messages, tasks,
//! events, the stream and unread all work on it unchanged. No new concept.
//!
//! - `POST   /api/bros`             `{name?, avatar?}` → new bro + its DM. Default `bro`, `bro 2`…
//! - `GET    /api/bros`             the caller's non-deleted bros with their DM and caller prefs
//! - `GET    /api/bros/prefs`       caller prefs for every visible non-deleted bro
//! - `GET    /api/bros/{id}`        detail for a visible bro
//! - `PATCH  /api/bros/{id}`        `{name?, avatar?, description?}`: owner only (403)
//! - `PATCH  /api/bros/{id}/prefs`  `{pinned?, hidden?}`: caller's own prefs for a visible bro
//! - `POST   /api/bros/{id}/dm`     get or create the owner's DM. Owner only (403).
//! - `POST   /api/bros/{id}/pause`  pause bro (owner only, idempotent 204)
//! - `POST   /api/bros/{id}/resume` resume bro (owner only, idempotent 204)
//! - `POST   /api/bros/pause-all`   pause all caller's own bros (204)
//! - `POST   /api/bros/resume-all`  resume all caller's own bros (204)
//! - `POST   /api/bros/{id}/copy`   copy bro (owner only, 201 BroDetail)
//! - `DELETE /api/bros/{id}`        soft-delete bro (owner only, 409 if active tasks, 204)

use std::collections::{HashMap, HashSet};

use axum::body::{to_bytes, Body};
use axum::extract::{FromRequest, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use chrono::{DateTime, Utc};
use robroz_contract::{
    bro_in_bulk_pause, copied_bro_name, copied_skill_slug, decide_bro_access, next_bro_name,
    normalize_bro_description, ApprovalExpireCause, ApprovalReasonCode, Bro, BroAccess,
    BroAccessDecision, BroAvatar, BroDetail, BroGroup, BroList, BroListItem, BroPrefs,
    BroPrefsEntry, BroPrefsList, CreateBro, NotBroOwner, PatchBroPrefs, PatchBroProfile,
    ScheduleRunSource, ScheduleRunStatus, APPROVAL_EXPIRED_REASON, BOOTSTRAP_ADMIN_ID,
    BRO_NAME_MAX, BRO_RESERVED_ID_PREFS, FORBIDDEN_NOT_BRO_OWNER, NOT_BRO_OWNER,
    SCHEDULE_RUN_SKIP_BOT_PAUSED, TASK_CANCELED_BRO_DELETED,
};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Deserialize;

use crate::extract::{Json, Path as AxumPath};
use crate::users::{CurrentUser, OWNER_SQL};
use crate::{db_error, error_response, lock_db, new_id, now_rfc3339, AppState, TENANT_ID};

/// Maximum body size accepted for empty-or-object contact endpoints.
const MAX_CONTACT_BODY: usize = 64 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct EmptyObject {}

/// Fresh databases get the columns from here too; duplicate-column errors
/// are ignored. Runs after [`crate::users::migrate`]. Additive: existing
/// bros and DMs are backfilled to the bootstrap admin, and the DM index
/// moves from `dm_bot_id` alone to `(dm_user_id, dm_bot_id)`.
///
/// If an existing database already contains a bro with the reserved id
/// `prefs`, migration fails before modifying any data.
pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let has_reserved: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM bots WHERE id = ?1)",
        [BRO_RESERVED_ID_PREFS],
        |r| r.get(0),
    )?;
    if has_reserved {
        let message = format!(
            "cannot migrate bro contacts: reserved bro id '{BRO_RESERVED_ID_PREFS}' already exists in bots table; rename or remove it before restarting the host"
        );
        eprintln!("robroz-host: migration failed: {message}");
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT),
            Some(message),
        ));
    }

    let _ = conn.execute("ALTER TABLE groups ADD COLUMN dm_bot_id TEXT", []);
    let _ = conn.execute("ALTER TABLE groups ADD COLUMN dm_user_id TEXT", []);
    let _ = conn.execute("ALTER TABLE bots ADD COLUMN owner_user_id TEXT", []);
    // Optional avatar (indices into the client's shape set and palette).
    // Both NULL means unset; there is no backfill.
    let _ = conn.execute("ALTER TABLE bots ADD COLUMN avatar_shape INTEGER", []);
    let _ = conn.execute("ALTER TABLE bots ADD COLUMN avatar_color INTEGER", []);
    // v0.4.11: contact management columns.
    let _ = conn.execute("ALTER TABLE bots ADD COLUMN description TEXT", []);
    let _ = conn.execute("ALTER TABLE bots ADD COLUMN paused_at TEXT", []);
    let _ = conn.execute("ALTER TABLE bots ADD COLUMN deleted_at TEXT", []);
    let _ = conn.execute("ALTER TABLE tasks ADD COLUMN canceled_reason TEXT", []);
    // Every v0.1 message was typed by the one person: the bootstrap admin.
    let _ = conn.execute("ALTER TABLE messages ADD COLUMN author_user_id TEXT", []);
    conn.execute(
        "UPDATE messages SET author_user_id = ?1 WHERE author_user_id IS NULL",
        [BOOTSTRAP_ADMIN_ID],
    )?;
    conn.execute(
        "UPDATE bots SET owner_user_id = ?1 WHERE owner_user_id IS NULL",
        [BOOTSTRAP_ADMIN_ID],
    )?;
    conn.execute(
        &format!(
            "UPDATE groups SET dm_user_id = (SELECT {OWNER_SQL} FROM bots b WHERE b.id = groups.dm_bot_id)
             WHERE dm_bot_id IS NOT NULL AND dm_user_id IS NULL"
        ),
        [],
    )?;
    conn.execute(
        "UPDATE groups SET dm_user_id = ?1 WHERE dm_bot_id IS NOT NULL AND dm_user_id IS NULL",
        [BOOTSTRAP_ADMIN_ID],
    )?;
    conn.execute_batch(
        "DROP INDEX IF EXISTS groups_dm_bot;
         CREATE UNIQUE INDEX IF NOT EXISTS groups_dm_user_bot ON groups(dm_user_id, dm_bot_id)
           WHERE dm_bot_id IS NOT NULL;
         CREATE TABLE IF NOT EXISTS bro_prefs (
             user_id TEXT NOT NULL,
             bot_id TEXT NOT NULL,
             pinned INTEGER NOT NULL DEFAULT 0,
             hidden INTEGER NOT NULL DEFAULT 0,
             updated_at TEXT NOT NULL,
             PRIMARY KEY (user_id, bot_id)
         );",
    )
}

/// `Some(bot)` when `group_id` is a DM.
pub(crate) fn dm_bot(conn: &Connection, group_id: &str) -> rusqlite::Result<Option<String>> {
    Ok(conn
        .query_row(
            "SELECT dm_bot_id FROM groups WHERE id = ?1",
            [group_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()?
        .flatten())
}

/// Whether `bot_id` exists and is currently paused.
pub(crate) fn is_paused(conn: &Connection, bot_id: &str) -> rusqlite::Result<bool> {
    Ok(conn
        .query_row(
            "SELECT paused_at IS NOT NULL FROM bots WHERE id = ?1",
            [bot_id],
            |r| r.get::<_, bool>(0),
        )
        .optional()?
        .unwrap_or(false))
}

/// Whether `bot_id` exists and has been soft-deleted.
pub(crate) fn is_deleted(conn: &Connection, bot_id: &str) -> rusqlite::Result<bool> {
    Ok(conn
        .query_row(
            "SELECT deleted_at IS NOT NULL FROM bots WHERE id = ?1",
            [bot_id],
            |r| r.get::<_, bool>(0),
        )
        .optional()?
        .unwrap_or(false))
}

/// Whether `bot_id` is paused or soft-deleted (cannot accept new work).
pub(crate) fn is_paused_or_deleted(conn: &Connection, bot_id: &str) -> rusqlite::Result<bool> {
    Ok(conn
        .query_row(
            "SELECT paused_at IS NOT NULL OR deleted_at IS NOT NULL FROM bots WHERE id = ?1",
            [bot_id],
            |r| r.get::<_, bool>(0),
        )
        .optional()?
        .unwrap_or(false))
}

/// The owner's DM with `bot_id`, created if the bro has none yet (bots added
/// straight into a group by `botId` have no DM). `None` if the bot is unknown
/// or soft-deleted.
pub(crate) fn owner_dm_for(conn: &Connection, bot_id: &str) -> rusqlite::Result<Option<String>> {
    let Some(name) = conn
        .query_row(
            "SELECT name FROM bots WHERE id = ?1 AND deleted_at IS NULL",
            [bot_id],
            |r| r.get::<_, String>(0),
        )
        .optional()?
    else {
        return Ok(None);
    };
    ensure_dm(conn, bot_id, &name)?;
    owner_dm(conn, bot_id)
}

/// The DM between `bot_id` and its owner, if there is one. Never creates.
fn owner_dm(conn: &Connection, bot_id: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        &format!(
            "SELECT g.id FROM groups g JOIN bots b ON b.id = g.dm_bot_id
             WHERE g.dm_bot_id = ?1 AND g.dm_user_id = {OWNER_SQL}"
        ),
        [bot_id],
        |r| r.get(0),
    )
    .optional()
}

/// 403 for a caller who is not the bro's owner. `owner` is
/// `(ownerUserId, ownerName)` so the client can say who to ask.
pub(crate) fn not_owner(owner: (Option<String>, Option<String>)) -> Response {
    let (owner_user_id, owner_name) = owner;
    (
        StatusCode::FORBIDDEN,
        Json(NotBroOwner {
            error: NOT_BRO_OWNER.to_string(),
            code: FORBIDDEN_NOT_BRO_OWNER.to_string(),
            owner_user_id,
            owner_name,
        }),
    )
        .into_response()
}

/// `Ok(None)` if the bro is unknown or soft-deleted, `Ok(Some(true))` if
/// `user` owns it.
pub(crate) fn owned_by(
    conn: &Connection,
    bot_id: &str,
    user: &CurrentUser,
) -> rusqlite::Result<Option<bool>> {
    let row: Option<(String, bool)> = conn
        .query_row(
            &format!("SELECT {OWNER_SQL}, b.deleted_at IS NOT NULL FROM bots b WHERE b.id = ?1"),
            [bot_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    Ok(match row {
        None | Some((_, true)) => None,
        Some((owner, false)) => Some(owner == user.0),
    })
}

/// Computes [`BroAccess`] for `user` and `bot_id`.
pub(crate) fn access_for(
    conn: &Connection,
    bot_id: &str,
    user: &CurrentUser,
) -> rusqlite::Result<BroAccess> {
    let row: Option<(String, bool)> = conn
        .query_row(
            &format!("SELECT {OWNER_SQL}, b.deleted_at IS NOT NULL FROM bots b WHERE b.id = ?1"),
            [bot_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((owner, deleted)) = row else {
        return Ok(BroAccess::default());
    };
    let is_owner = owner == user.0;
    let is_admin = crate::users::is_admin(conn, &user.0)?;
    let shares_group = if deleted || is_owner || is_admin {
        false
    } else {
        conn.query_row(
            "SELECT EXISTS(
                SELECT 1
                FROM memberships m
                JOIN groups g ON g.id = m.group_id
                WHERE m.bot_id = ?1
                  AND g.dm_bot_id IS NULL
                  AND (
                    g.created_by = ?2
                    OR EXISTS(
                      SELECT 1
                      FROM memberships m2
                      JOIN bots b2 ON b2.id = m2.bot_id
                      WHERE m2.group_id = g.id
                        AND b2.deleted_at IS NULL
                        AND COALESCE(b2.owner_user_id, 'local-admin') = ?2
                    )
                  )
            )",
            params![bot_id, user.0],
            |r| r.get(0),
        )?
    };
    Ok(BroAccess {
        exists: true,
        deleted,
        is_owner,
        is_admin,
        shares_group,
    })
}

/// Checks visibility (404) and, if `owner_only`, ownership (403).
pub(crate) fn check_access(
    conn: &Connection,
    bot_id: &str,
    user: &CurrentUser,
    owner_only: bool,
) -> rusqlite::Result<Result<(), Response>> {
    let access = access_for(conn, bot_id, user)?;
    match decide_bro_access(access, owner_only) {
        BroAccessDecision::Allow => Ok(Ok(())),
        BroAccessDecision::NotFound => Ok(Err(error_response(
            StatusCode::NOT_FOUND,
            robroz_contract::host_text::BRO_NOT_FOUND,
        ))),
        BroAccessDecision::NotOwner => {
            let owner = crate::users::owner_of(conn, bot_id)?;
            Ok(Err(not_owner(owner)))
        }
    }
}

/// Accepts an empty body or `{}`; rejects any other body at the body step.
#[allow(clippy::result_large_err)]
async fn parse_empty_body(req: Request, state: &AppState) -> Result<(), Response> {
    let (parts, body) = req.into_parts();
    let bytes = to_bytes(body, MAX_CONTACT_BODY)
        .await
        .map_err(|_| error_response(StatusCode::BAD_REQUEST, "bad request"))?;
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(());
    }
    let reconstructed = Request::from_parts(parts, Body::from(bytes));
    let _ = Json::<EmptyObject>::from_request(reconstructed, state).await?;
    Ok(())
}

/// Parses `PatchBroPrefs`: empty body is treated as `{}`; otherwise uses the
/// standard coded JSON extractor.
#[allow(clippy::result_large_err)]
async fn parse_prefs_body(req: Request, state: &AppState) -> Result<PatchBroPrefs, Response> {
    let (parts, body) = req.into_parts();
    let bytes = to_bytes(body, MAX_CONTACT_BODY)
        .await
        .map_err(|_| error_response(StatusCode::BAD_REQUEST, "bad request"))?;
    if bytes.iter().all(|b| b.is_ascii_whitespace()) {
        return Ok(PatchBroPrefs::default());
    }
    let reconstructed = Request::from_parts(parts, Body::from(bytes));
    let Json(patch) = Json::<PatchBroPrefs>::from_request(reconstructed, state).await?;
    Ok(patch)
}

fn clean_name(raw: &str) -> Result<String, &'static str> {
    let name = raw.trim();
    if name.is_empty() {
        return Err(robroz_contract::host_text::NEED_NAME);
    }
    if name.chars().count() > BRO_NAME_MAX {
        return Err(robroz_contract::host_text::NAME_TOO_LONG);
    }
    Ok(name.to_string())
}

/// 400 `invalid_avatar` unless both indices are in range.
fn check_avatar(avatar: Option<&BroAvatar>) -> Result<(), &'static str> {
    match avatar {
        Some(a) if !a.is_valid() => Err(robroz_contract::host_text::INVALID_AVATAR),
        _ => Ok(()),
    }
}

/// `SELECT` for a [`Bro`]: id, name, the owner's DM, owner, avatar.
fn bro_select() -> String {
    format!(
        "SELECT b.id, b.name, g.id, {OWNER_SQL}, b.avatar_shape, b.avatar_color FROM bots b
         LEFT JOIN groups g ON g.dm_bot_id = b.id AND g.dm_user_id = {OWNER_SQL}"
    )
}

fn bro_from_row(r: &rusqlite::Row<'_>) -> rusqlite::Result<Bro> {
    Ok(Bro {
        id: r.get(0)?,
        name: r.get(1)?,
        dm_group_id: r.get(2)?,
        owner_user_id: r.get(3)?,
        avatar: avatar_from(r.get(4)?, r.get(5)?),
    })
}

/// A stored avatar, or `None` when unset or out of range (never sent).
fn avatar_from(shape: Option<i64>, color: Option<i64>) -> Option<BroAvatar> {
    let avatar = BroAvatar {
        shape: u8::try_from(shape?).ok()?,
        color: u8::try_from(color?).ok()?,
    };
    avatar.is_valid().then_some(avatar)
}

fn load(conn: &Connection, id: &str) -> rusqlite::Result<Option<Bro>> {
    conn.query_row(
        &format!("{} WHERE b.id = ?1 AND b.deleted_at IS NULL", bro_select()),
        [id],
        bro_from_row,
    )
    .optional()
}

fn load_prefs(conn: &Connection, user_id: &str, bot_id: &str) -> rusqlite::Result<(bool, bool)> {
    Ok(conn
        .query_row(
            "SELECT pinned, hidden FROM bro_prefs WHERE user_id = ?1 AND bot_id = ?2",
            params![user_id, bot_id],
            |r| Ok((r.get::<_, i64>(0)? != 0, r.get::<_, i64>(1)? != 0)),
        )
        .optional()?
        .unwrap_or((false, false)))
}

fn caller_can_see_group(
    conn: &Connection,
    group_id: &str,
    is_dm: bool,
    created_by: Option<&str>,
    dm_user_id: Option<&str>,
    user: &CurrentUser,
    is_admin: bool,
) -> rusqlite::Result<bool> {
    if is_admin {
        return Ok(true);
    }
    if is_dm {
        return Ok(dm_user_id == Some(user.0.as_str()));
    }
    if created_by == Some(user.0.as_str()) {
        return Ok(true);
    }
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1 FROM memberships m JOIN bots b ON b.id = m.bot_id
            WHERE m.group_id = ?1 AND b.deleted_at IS NULL
              AND COALESCE(b.owner_user_id, 'local-admin') = ?2
        )",
        params![group_id, user.0],
        |r| r.get(0),
    )
}

fn load_detail(
    conn: &Connection,
    bot_id: &str,
    user: &CurrentUser,
) -> rusqlite::Result<Option<BroDetail>> {
    let row: Option<(Bro, Option<String>, Option<String>)> = conn
        .query_row(
            &format!(
                "SELECT b.id, b.name, g.id, {OWNER_SQL}, b.avatar_shape, b.avatar_color,
                        b.description, b.paused_at
                 FROM bots b
                 LEFT JOIN groups g ON g.dm_bot_id = b.id AND g.dm_user_id = {OWNER_SQL}
                 WHERE b.id = ?1 AND b.deleted_at IS NULL"
            ),
            [bot_id],
            |r| Ok((bro_from_row(r)?, r.get(6)?, r.get(7)?)),
        )
        .optional()?;
    let Some((mut bro, description, paused_at)) = row else {
        return Ok(None);
    };
    let is_admin = crate::users::is_admin(conn, &user.0)?;
    let can_see_dm = is_admin || bro.owner_user_id.as_deref() == Some(user.0.as_str());
    if !can_see_dm {
        bro.dm_group_id = None;
    }

    let mut stmt = conn.prepare(
        "SELECT g.id, g.name, g.dm_bot_id IS NOT NULL, g.created_by, g.dm_user_id
         FROM memberships m
         JOIN groups g ON g.id = m.group_id
         WHERE m.bot_id = ?1
         ORDER BY g.created_at, g.rowid",
    )?;
    let raw_groups = stmt
        .query_map([bot_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, bool>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    let mut groups = Vec::with_capacity(raw_groups.len());
    for (gid, gname, dm, created_by, dm_user_id) in raw_groups {
        if caller_can_see_group(
            conn,
            &gid,
            dm,
            created_by.as_deref(),
            dm_user_id.as_deref(),
            user,
            is_admin,
        )? {
            groups.push(BroGroup {
                id: gid,
                name: gname,
                dm,
            });
        }
    }

    let routine_count: i64 = conn.query_row(
        "SELECT COUNT(*) FROM schedules WHERE assignee_bot_id = ?1",
        [bot_id],
        |r| r.get(0),
    )?;
    let runtime = crate::bro_runtime::isolation_for_bot(conn, bot_id)?;
    let (pinned, hidden) = load_prefs(conn, &user.0, bot_id)?;

    Ok(Some(BroDetail {
        bro,
        description,
        paused: paused_at.is_some(),
        paused_at,
        groups,
        routine_count: routine_count.max(0) as u64,
        runtime,
        pinned,
        hidden,
    }))
}

/// Creates the DM between `bot_id` and its owner if it does not exist yet.
fn ensure_dm(conn: &Connection, bot_id: &str, name: &str) -> rusqlite::Result<bool> {
    if owner_dm(conn, bot_id)?.is_some() {
        return Ok(false);
    }
    let owner =
        crate::users::bot_owner(conn, bot_id)?.unwrap_or_else(|| BOOTSTRAP_ADMIN_ID.to_string());
    let group_id = new_id();
    conn.execute(
        "INSERT INTO groups (id, tenant_id, name, created_at, dm_bot_id, dm_user_id) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        params![group_id, TENANT_ID, name, now_rfc3339(), bot_id, owner],
    )?;
    conn.execute(
        "INSERT INTO memberships (group_id, bot_id) VALUES (?1, ?2)",
        params![group_id, bot_id],
    )?;
    Ok(true)
}

pub(crate) async fn create_bro(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    body: Option<Json<CreateBro>>,
) -> Response {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    if let Err(msg) = check_avatar(body.avatar.as_ref()) {
        return error_response(StatusCode::BAD_REQUEST, msg);
    }
    let avatar = body.avatar;
    let requested = match body.name.as_deref().map(clean_name) {
        None => None,
        Some(Ok(name)) => Some(name),
        Some(Err(msg)) => return error_response(StatusCode::BAD_REQUEST, msg),
    };
    let conn = lock_db(&state);
    let result = (|| {
        let tx = conn.unchecked_transaction()?;
        let name = match requested {
            Some(name) => name,
            None => {
                let mut stmt = tx
                    .prepare("SELECT name FROM bots WHERE tenant_id = ?1 AND deleted_at IS NULL")?;
                let taken = stmt
                    .query_map([TENANT_ID], |r| r.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                next_bro_name(taken.iter().map(String::as_str))
            }
        };
        let id = new_id();
        tx.execute(
            "INSERT INTO bots (id, tenant_id, name, owner_user_id, avatar_shape, avatar_color)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                id,
                TENANT_ID,
                name,
                user.0,
                avatar.map(|a| a.shape),
                avatar.map(|a| a.color)
            ],
        )?;
        ensure_dm(&tx, &id, &name)?;
        let bro = load(&tx, &id)?.expect("just inserted");
        tx.commit()?;
        Ok::<_, rusqlite::Error>(bro)
    })();
    drop(conn);
    match result {
        Ok(bro) => (StatusCode::CREATED, Json(bro)).into_response(),
        Err(err) => db_error(err),
    }
}

pub(crate) async fn list_bros(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    let conn = lock_db(&state);
    let result = (|| {
        let mut stmt = conn.prepare(&format!(
            "SELECT b.id, b.name, g.id, {OWNER_SQL}, b.avatar_shape, b.avatar_color,
                    COALESCE(p.pinned, 0), COALESCE(p.hidden, 0)
             FROM bots b
             LEFT JOIN groups g ON g.dm_bot_id = b.id AND g.dm_user_id = {OWNER_SQL}
             LEFT JOIN bro_prefs p ON p.bot_id = b.id AND p.user_id = ?2
             WHERE b.tenant_id = ?1 AND {OWNER_SQL} = ?2 AND b.deleted_at IS NULL
             ORDER BY b.rowid"
        ))?;
        let bros = stmt
            .query_map(params![TENANT_ID, user.0], |r| {
                Ok(BroListItem {
                    bro: bro_from_row(r)?,
                    pinned: r.get::<_, i64>(6)? != 0,
                    hidden: r.get::<_, i64>(7)? != 0,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok::<_, rusqlite::Error>(BroList { bros })
    })();
    drop(conn);
    match result {
        Ok(body) => (StatusCode::OK, Json(body)).into_response(),
        Err(err) => db_error(err),
    }
}

/// `GET /api/bros/{id}`
pub(crate) async fn get_bro(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    let result = (|| {
        if let Err(resp) = check_access(&conn, &id, &user, false)? {
            return Ok(Err(resp));
        }
        match load_detail(&conn, &id, &user)? {
            Some(detail) => Ok(Ok(detail)),
            None => Ok(Err(error_response(
                StatusCode::NOT_FOUND,
                robroz_contract::host_text::BRO_NOT_FOUND,
            ))),
        }
    })();
    drop(conn);
    match result {
        Ok(Ok(detail)) => (StatusCode::OK, Json(detail)).into_response(),
        Ok(Err(resp)) => resp,
        Err(err) => db_error(err),
    }
}

/// `GET /api/bros/prefs`
pub(crate) async fn list_prefs(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    let conn = lock_db(&state);
    let result = (|| {
        let mut prefs_stmt =
            conn.prepare("SELECT bot_id, pinned, hidden FROM bro_prefs WHERE user_id = ?1")?;
        let stored: HashMap<String, (bool, bool)> = prefs_stmt
            .query_map([&user.0], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    (r.get::<_, i64>(1)? != 0, r.get::<_, i64>(2)? != 0),
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;

        let mut stmt = conn.prepare(
            "SELECT id FROM bots WHERE tenant_id = ?1 AND deleted_at IS NULL ORDER BY rowid",
        )?;
        let ids: Vec<String> = stmt
            .query_map([TENANT_ID], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;

        let mut prefs = Vec::new();
        for bot_id in ids {
            let access = access_for(&conn, &bot_id, &user)?;
            if let Some(entry) =
                BroPrefsEntry::for_caller(&bot_id, access, stored.get(&bot_id).copied())
            {
                prefs.push(entry);
            }
        }
        Ok::<_, rusqlite::Error>(BroPrefsList { prefs })
    })();
    drop(conn);
    match result {
        Ok(list) => (StatusCode::OK, Json(list)).into_response(),
        Err(err) => db_error(err),
    }
}

/// `PATCH /api/bros/{id}/prefs`
pub(crate) async fn patch_prefs(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(id): AxumPath<String>,
    req: Request,
) -> Response {
    // 401 -> 404 before body validation.
    {
        let conn = lock_db(&state);
        match check_access(&conn, &id, &user, false) {
            Ok(Ok(())) => {}
            Ok(Err(resp)) => return resp,
            Err(err) => return db_error(err),
        }
    }

    let patch = match parse_prefs_body(req, &state).await {
        Ok(patch) => patch,
        Err(resp) => return resp,
    };

    let conn = lock_db(&state);
    let result = (|| {
        let tx = conn.unchecked_transaction()?;
        if let Err(resp) = check_access(&tx, &id, &user, false)? {
            return Ok(Err(resp));
        }
        let (pinned, hidden) = load_prefs(&tx, &user.0, &id)?;
        let current = BroPrefs {
            bot_id: id.clone(),
            pinned,
            hidden,
        };
        let next = current.apply(patch);
        if patch.pinned.is_some() || patch.hidden.is_some() {
            let now = now_rfc3339();
            tx.execute(
                "INSERT INTO bro_prefs (user_id, bot_id, pinned, hidden, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)
                 ON CONFLICT(user_id, bot_id) DO UPDATE SET
                     pinned = excluded.pinned,
                     hidden = excluded.hidden,
                     updated_at = excluded.updated_at",
                params![user.0, id, next.pinned as i64, next.hidden as i64, now],
            )?;
        }
        tx.commit()?;
        Ok::<_, rusqlite::Error>(Ok(next))
    })();
    drop(conn);
    match result {
        Ok(Ok(prefs)) => (StatusCode::OK, Json(prefs)).into_response(),
        Ok(Err(resp)) => resp,
        Err(err) => db_error(err),
    }
}

/// `PATCH /api/bros/{id}`: keeps its previous validation order
/// (401 -> 400/422 name, avatar, description -> 404 -> 403 -> 200 BroDetail).
pub(crate) async fn rename_bro(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(id): AxumPath<String>,
    Json(body): Json<PatchBroProfile>,
) -> Response {
    let name = match body.name.as_deref().map(clean_name).transpose() {
        Ok(name) => name,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, msg),
    };
    if let Err(msg) = check_avatar(body.avatar.flatten().as_ref()) {
        return error_response(StatusCode::BAD_REQUEST, msg);
    }
    let description = match normalize_bro_description(body.description) {
        Ok(desc) => desc,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, msg),
    };
    let conn = lock_db(&state);
    let result = (|| {
        let tx = conn.unchecked_transaction()?;
        match owned_by(&tx, &id, &user)? {
            None => return Ok(None),
            Some(false) => return Ok(Some(Err(crate::users::owner_of(&tx, &id)?))),
            Some(true) => {}
        }
        if let Some(name) = &name {
            tx.execute("UPDATE bots SET name = ?2 WHERE id = ?1", params![id, name])?;
            tx.execute(
                "UPDATE groups SET name = ?2 WHERE dm_bot_id = ?1",
                params![id, name],
            )?;
        }
        if let Some(avatar) = body.avatar {
            tx.execute(
                "UPDATE bots SET avatar_shape = ?2, avatar_color = ?3 WHERE id = ?1",
                params![id, avatar.map(|a| a.shape), avatar.map(|a| a.color)],
            )?;
        }
        if let Some(desc) = description {
            tx.execute(
                "UPDATE bots SET description = ?2 WHERE id = ?1",
                params![id, desc],
            )?;
        }
        let detail = load_detail(&tx, &id, &user)?.expect("exists");
        tx.commit()?;
        Ok::<_, rusqlite::Error>(Some(Ok(detail)))
    })();
    drop(conn);
    match result {
        Ok(None) => error_response(
            StatusCode::NOT_FOUND,
            robroz_contract::host_text::BRO_NOT_FOUND,
        ),
        Ok(Some(Err(owner))) => not_owner(owner),
        Ok(Some(Ok(detail))) => (StatusCode::OK, Json(detail)).into_response(),
        Err(err) => db_error(err),
    }
}

pub(crate) async fn open_dm(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    let result = (|| {
        let tx = conn.unchecked_transaction()?;
        let Some(bro) = load(&tx, &id)? else {
            return Ok(None);
        };
        if bro.owner_user_id.as_deref() != Some(user.0.as_str()) {
            return Ok(Some(Err(crate::users::owner_of(&tx, &id)?)));
        }
        let created = ensure_dm(&tx, &bro.id, &bro.name)?;
        let bro = load(&tx, &id)?.expect("exists");
        tx.commit()?;
        Ok::<_, rusqlite::Error>(Some(Ok((created, bro))))
    })();
    drop(conn);
    match result {
        Ok(None) => error_response(
            StatusCode::NOT_FOUND,
            robroz_contract::host_text::BRO_NOT_FOUND,
        ),
        Ok(Some(Err(owner))) => not_owner(owner),
        Ok(Some(Ok((created, bro)))) => (
            if created {
                StatusCode::CREATED
            } else {
                StatusCode::OK
            },
            Json(bro),
        )
            .into_response(),
        Err(err) => db_error(err),
    }
}

fn pause_bro_in_tx(tx: &Connection, bot_id: &str, now: &str) -> rusqlite::Result<()> {
    tx.execute(
        "UPDATE bots SET paused_at = COALESCE(paused_at, ?1) WHERE id = ?2 AND deleted_at IS NULL",
        params![now, bot_id],
    )?;
    // Pending turns and queued messages that have not yet started a task are
    // skipped / removed and never replayed on resume.
    tx.execute(
        "UPDATE turns SET skipped = 1 WHERE bot_id = ?1 AND task_id IS NULL AND skipped = 0",
        [bot_id],
    )?;
    tx.execute(
        "UPDATE queued_messages SET state = 'removed', updated_at = ?2, resolved_at = ?2
         WHERE bot_id = ?1 AND state = 'queued'",
        params![bot_id, now],
    )?;
    Ok(())
}

fn resume_bro_in_tx(tx: &Connection, bot_id: &str, now_utc: DateTime<Utc>) -> rusqlite::Result<()> {
    let was_paused: bool = tx
        .query_row(
            "SELECT paused_at IS NOT NULL FROM bots WHERE id = ?1 AND deleted_at IS NULL",
            [bot_id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(false);
    if !was_paused {
        return Ok(());
    }

    // Any active routine firing that became due while paused and was not yet
    // recorded by the scheduler is recorded as skipped with `bot_paused` and
    // advanced past `now_utc` so it is never made up after resume.
    let due_schedules: Vec<(String, String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT id, cron, next_run_at FROM schedules
             WHERE assignee_bot_id = ?1 AND paused_at IS NULL",
        )?;
        let rows = stmt.query_map([bot_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let now_str = crate::schedule::stamp(now_utc);
    for (schedule_id, cron_str, next_run_str) in due_schedules {
        let Ok(next_run_at) = DateTime::parse_from_rfc3339(&next_run_str) else {
            continue;
        };
        if next_run_at.with_timezone(&Utc) > now_utc {
            continue;
        }
        let Some(cron) = crate::schedule::parse_cron(&cron_str) else {
            continue;
        };
        let Some(following) = crate::schedule::next_after(&cron, now_utc) else {
            continue;
        };
        tx.execute(
            "UPDATE schedules SET next_run_at = ?1 WHERE id = ?2",
            params![crate::schedule::stamp(following), schedule_id],
        )?;
        crate::routines::record_run(
            tx,
            &schedule_id,
            None,
            ScheduleRunSource::Schedule,
            ScheduleRunStatus::Skipped,
            &now_str,
            Some(&now_str),
            None,
            Some(SCHEDULE_RUN_SKIP_BOT_PAUSED),
            None,
        )?;
    }

    tx.execute(
        "UPDATE bots SET paused_at = NULL WHERE id = ?1 AND deleted_at IS NULL",
        [bot_id],
    )?;
    Ok(())
}

/// `POST /api/bros/{id}/pause`
pub(crate) async fn pause_bro(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(id): AxumPath<String>,
    req: Request,
) -> Response {
    {
        let conn = lock_db(&state);
        match check_access(&conn, &id, &user, true) {
            Ok(Ok(())) => {}
            Ok(Err(resp)) => return resp,
            Err(err) => return db_error(err),
        }
    }
    if let Err(resp) = parse_empty_body(req, &state).await {
        return resp;
    }

    let conn = lock_db(&state);
    let result = (|| {
        let tx = conn.unchecked_transaction()?;
        if let Err(resp) = check_access(&tx, &id, &user, true)? {
            return Ok(Err(resp));
        }
        pause_bro_in_tx(&tx, &id, &now_rfc3339())?;
        tx.commit()?;
        Ok::<_, rusqlite::Error>(Ok(()))
    })();
    drop(conn);
    match result {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(resp)) => resp,
        Err(err) => db_error(err),
    }
}

/// `POST /api/bros/{id}/resume`
pub(crate) async fn resume_bro(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(id): AxumPath<String>,
    req: Request,
) -> Response {
    {
        let conn = lock_db(&state);
        match check_access(&conn, &id, &user, true) {
            Ok(Ok(())) => {}
            Ok(Err(resp)) => return resp,
            Err(err) => return db_error(err),
        }
    }
    if let Err(resp) = parse_empty_body(req, &state).await {
        return resp;
    }

    let conn = lock_db(&state);
    let result = (|| {
        let tx = conn.unchecked_transaction()?;
        if let Err(resp) = check_access(&tx, &id, &user, true)? {
            return Ok(Err(resp));
        }
        resume_bro_in_tx(&tx, &id, Utc::now())?;
        tx.commit()?;
        Ok::<_, rusqlite::Error>(Ok(()))
    })();
    drop(conn);
    match result {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(resp)) => resp,
        Err(err) => db_error(err),
    }
}

/// `POST /api/bros/pause-all`
pub(crate) async fn pause_all(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    req: Request,
) -> Response {
    if let Err(resp) = parse_empty_body(req, &state).await {
        return resp;
    }
    let conn = lock_db(&state);
    let result = (|| {
        let tx = conn.unchecked_transaction()?;
        let bros: Vec<(String, String, bool)> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT b.id, {OWNER_SQL}, b.deleted_at IS NOT NULL FROM bots b WHERE b.tenant_id = ?1"
            ))?;
            let rows = stmt.query_map([TENANT_ID], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let now = now_rfc3339();
        for (bot_id, owner_id, deleted) in bros {
            if bro_in_bulk_pause(&user.0, &owner_id, deleted) {
                pause_bro_in_tx(&tx, &bot_id, &now)?;
            }
        }
        tx.commit()?;
        Ok::<_, rusqlite::Error>(())
    })();
    drop(conn);
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => db_error(err),
    }
}

/// `POST /api/bros/resume-all`
pub(crate) async fn resume_all(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    req: Request,
) -> Response {
    if let Err(resp) = parse_empty_body(req, &state).await {
        return resp;
    }
    let conn = lock_db(&state);
    let result = (|| {
        let tx = conn.unchecked_transaction()?;
        let bros: Vec<(String, String, bool)> = {
            let mut stmt = tx.prepare(&format!(
                "SELECT b.id, {OWNER_SQL}, b.deleted_at IS NOT NULL FROM bots b WHERE b.tenant_id = ?1"
            ))?;
            let rows = stmt.query_map([TENANT_ID], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let now_utc = Utc::now();
        for (bot_id, owner_id, deleted) in bros {
            if bro_in_bulk_pause(&user.0, &owner_id, deleted) {
                resume_bro_in_tx(&tx, &bot_id, now_utc)?;
            }
        }
        tx.commit()?;
        Ok::<_, rusqlite::Error>(())
    })();
    drop(conn);
    match result {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => db_error(err),
    }
}

/// `POST /api/bros/{id}/copy`
pub(crate) async fn copy_bro(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(src_id): AxumPath<String>,
    req: Request,
) -> Response {
    {
        let conn = lock_db(&state);
        match check_access(&conn, &src_id, &user, true) {
            Ok(Ok(())) => {}
            Ok(Err(resp)) => return resp,
            Err(err) => return db_error(err),
        }
    }
    if let Err(resp) = parse_empty_body(req, &state).await {
        return resp;
    }

    let conn = lock_db(&state);
    let result = (|| {
        let tx = conn.unchecked_transaction()?;
        if let Err(resp) = check_access(&tx, &src_id, &user, true)? {
            return Ok(Err(resp));
        }

        let (src_name, src_desc, src_shape, src_color): (
            String,
            Option<String>,
            Option<i64>,
            Option<i64>,
        ) = tx.query_row(
            "SELECT name, description, avatar_shape, avatar_color FROM bots
             WHERE id = ?1 AND deleted_at IS NULL",
            [&src_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )?;

        let taken: Vec<String> = {
            let mut stmt =
                tx.prepare("SELECT name FROM bots WHERE tenant_id = ?1 AND deleted_at IS NULL")?;
            let rows = stmt.query_map([TENANT_ID], |r| r.get(0))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let copy_name = copied_bro_name(&src_name, taken.iter().map(String::as_str));
        let copy_id = new_id();
        let now = now_rfc3339();

        tx.execute(
            "INSERT INTO bots (id, tenant_id, name, owner_user_id, avatar_shape, avatar_color, description)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                copy_id,
                TENANT_ID,
                copy_name,
                user.0,
                src_shape,
                src_color,
                src_desc,
            ],
        )?;
        ensure_dm(&tx, &copy_id, &copy_name)?;
        let copy_dm_id = owner_dm(&tx, &copy_id)?.expect("DM just created");

        // Copy runtime isolation setting if configured.
        let src_runtime: Option<String> = tx
            .query_row(
                "SELECT isolation FROM bro_runtimes WHERE bot_id = ?1",
                [&src_id],
                |r| r.get(0),
            )
            .optional()?;
        if let Some(isolation) = src_runtime {
            tx.execute(
                "INSERT INTO bro_runtimes (bot_id, isolation, updated_at) VALUES (?1, ?2, ?3)",
                params![copy_id, isolation, now],
            )?;
        }

        // Copy kept, non-forgotten skills scoped to `bot:<src_id>`.
        let src_scope = format!("bot:{src_id}");
        let dst_scope = format!("bot:{copy_id}");
        let src_skills: Vec<(String, String, String, String, String, Option<String>)> = {
            let mut stmt = tx.prepare(
                "SELECT id, slug, title, instruction, source, steps_json
                 FROM skills
                 WHERE scope = ?1 AND status = 'kept' AND forgotten_at IS NULL
                 ORDER BY created_at, rowid",
            )?;
            let rows = stmt.query_map([&src_scope], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        if !src_skills.is_empty() {
            let mut live_slugs: HashSet<String> = {
                let mut stmt = tx.prepare("SELECT slug FROM skills WHERE forgotten_at IS NULL")?;
                let rows = stmt.query_map([], |r| r.get(0))?;
                rows.collect::<rusqlite::Result<_>>()?
            };
            for (old_skill_id, old_slug, title, instruction, source, steps_json) in src_skills {
                let new_slug = copied_skill_slug(&old_slug, live_slugs.iter().map(String::as_str));
                live_slugs.insert(new_slug.clone());
                let new_skill_id = new_id();
                tx.execute(
                    "INSERT INTO skills (id, scope, slug, title, instruction, source, status,
                                         created_at, updated_at, forgotten_at, source_task_id, steps_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'kept', ?7, ?7, NULL, NULL, ?8)",
                    params![
                        new_skill_id,
                        dst_scope,
                        new_slug,
                        title,
                        instruction,
                        source,
                        now,
                        steps_json,
                    ],
                )?;
                // Copy scripts attached to this skill.
                let scripts: Vec<(String, String, String, String, i64)> = {
                    let mut stmt = tx.prepare(
                        "SELECT name, runtime, content, sha256, size_bytes
                         FROM skill_scripts WHERE skill_id = ?1",
                    )?;
                    let rows = stmt.query_map([&old_skill_id], |r| {
                        Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
                    })?;
                    rows.collect::<rusqlite::Result<_>>()?
                };
                for (sname, runtime, content, sha256, size_bytes) in scripts {
                    tx.execute(
                        "INSERT INTO skill_scripts (skill_id, name, runtime, content, sha256, size_bytes, updated_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                        params![new_skill_id, sname, runtime, content, sha256, size_bytes, now],
                    )?;
                }
                // Enable in the new bro's DM only if the original was enabled in at least one group.
                let enabled_anywhere: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM group_skills WHERE slug = ?1)",
                    [&old_slug],
                    |r| r.get(0),
                )?;
                if enabled_anywhere {
                    tx.execute(
                        "INSERT INTO group_skills (group_id, slug, created_at) VALUES (?1, ?2, ?3)",
                        params![copy_dm_id, new_slug, now],
                    )?;
                }
            }
        }

        // Copy routines into the new bro's DM, always paused, without run history or lastTaskId.
        let src_schedules: Vec<(String, String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT cron, prompt, next_run_at FROM schedules
                 WHERE assignee_bot_id = ?1 ORDER BY created_at, rowid",
            )?;
            let rows = stmt.query_map([&src_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        for (cron, prompt, next_run_at) in src_schedules {
            tx.execute(
                "INSERT INTO schedules (id, tenant_id, group_id, assignee_bot_id, cron, prompt,
                                        next_run_at, last_task_id, created_at, paused_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, ?8, ?8)",
                params![
                    new_id(),
                    TENANT_ID,
                    copy_dm_id,
                    copy_id,
                    cron,
                    prompt,
                    next_run_at,
                    now
                ],
            )?;
        }

        let detail = load_detail(&tx, &copy_id, &user)?.expect("just inserted");
        tx.commit()?;
        Ok::<_, rusqlite::Error>(Ok(detail))
    })();
    drop(conn);
    match result {
        Ok(Ok(detail)) => (StatusCode::CREATED, Json(detail)).into_response(),
        Ok(Err(resp)) => resp,
        Err(err) => db_error(err),
    }
}

/// `DELETE /api/bros/{id}`: soft delete.
pub(crate) async fn delete_bro(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(id): AxumPath<String>,
    req: Request,
) -> Response {
    {
        let conn = lock_db(&state);
        match check_access(&conn, &id, &user, true) {
            Ok(Ok(())) => {}
            Ok(Err(resp)) => return resp,
            Err(err) => return db_error(err),
        }
    }
    if let Err(resp) = parse_empty_body(req, &state).await {
        return resp;
    }

    let conn = lock_db(&state);
    let result = (|| {
        let tx = conn.unchecked_transaction()?;
        if let Err(resp) = check_access(&tx, &id, &user, true)? {
            return Ok(Err(resp));
        }

        let has_active: bool = tx.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM tasks
                WHERE assignee_bot_id = ?1 AND state IN ('queued', 'running')
            )",
            [&id],
            |r| r.get(0),
        )?;
        if has_active {
            return Ok(Err(error_response(
                StatusCode::CONFLICT,
                robroz_contract::host_text::BRO_HAS_ACTIVE_TASKS,
            )));
        }

        let now = now_rfc3339();
        tx.execute(
            "UPDATE bots SET deleted_at = ?1 WHERE id = ?2",
            params![now, id],
        )?;
        tx.execute("DELETE FROM memberships WHERE bot_id = ?1", [&id])?;
        tx.execute(
            "UPDATE groups SET leader_bot_id = NULL WHERE leader_bot_id = ?1",
            [&id],
        )?;

        // Blocked tasks become `done` with `canceled_reason = "bro_deleted"`.
        // Linked routine runs still in `started` close as `failed` / `other`.
        tx.execute(
            "UPDATE schedule_runs
             SET status = 'failed', finished_at = ?1, failure_code = 'other'
             WHERE status = 'started'
               AND task_id IN (
                   SELECT id FROM tasks WHERE assignee_bot_id = ?2 AND state = 'blocked'
               )",
            params![now, id],
        )?;
        tx.execute(
            "UPDATE tasks
             SET state = 'done',
                 canceled_reason = ?1,
                 updated_at = ?2,
                 intent_kind = NULL,
                 intent_line = NULL,
                 intent_hash = NULL,
                 container_up = 0
             WHERE assignee_bot_id = ?3 AND state = 'blocked'",
            params![TASK_CANCELED_BRO_DELETED, now, id],
        )?;

        // Pending turns and queued messages are skipped / removed.
        tx.execute(
            "UPDATE turns SET skipped = 1 WHERE bot_id = ?1 AND task_id IS NULL AND skipped = 0",
            [&id],
        )?;
        tx.execute(
            "UPDATE queued_messages SET state = 'removed', updated_at = ?2, resolved_at = ?2
             WHERE bot_id = ?1 AND state = 'queued'",
            params![id, now],
        )?;

        // Pause routines, disable triggers, expire open approval & choice cards.
        tx.execute(
            "UPDATE schedules SET paused_at = COALESCE(paused_at, ?1) WHERE assignee_bot_id = ?2",
            params![now, id],
        )?;
        tx.execute(
            "UPDATE triggers SET enabled = 0 WHERE assignee_bot_id = ?1",
            [&id],
        )?;
        tx.execute(
            "UPDATE approvals
             SET decision = 'denied',
                 answered_at = ?1,
                 reason = ?2,
                 reason_code = ?3,
                 expire_cause = ?4
             WHERE bot_id = ?5 AND decision IS NULL",
            params![
                now,
                APPROVAL_EXPIRED_REASON,
                ApprovalReasonCode::Expired.as_str(),
                crate::review::expiry::cause_text(ApprovalExpireCause::Superseded),
                id,
            ],
        )?;
        tx.execute(
            "UPDATE choices SET choice = '[]', answered_at = ?1 WHERE bot_id = ?2 AND choice IS NULL",
            params![now, id],
        )?;

        tx.commit()?;
        Ok::<_, rusqlite::Error>(Ok(()))
    })();
    drop(conn);
    match result {
        Ok(Ok(())) => StatusCode::NO_CONTENT.into_response(),
        Ok(Err(resp)) => resp,
        Err(err) => db_error(err),
    }
}
