//! Memories: what bros remember about the person, their habits and projects.
//!
//! - `GET    /api/memories?kind=&scope=&status=`  not forgotten; no `status` means
//!   `kept` + `pending` (`rejected` only when asked for). Newest `updatedAt` first.
//! - `POST   /api/memories`       `{scope, kind, text}` written by the person: `source=user`, `status=kept`
//! - `PATCH  /api/memories/{id}`  `{text?, kind?, scope?}`; forgotten or unknown → 404
//! - `DELETE /api/memories/{id}`  forget: soft delete (`forgotten_at`). Forgetting again is 204;
//!   an id that never existed is 404.
//!
//! `scope` is `user`, the personal profile library ("about me": basic
//! information about the person, read by every bro, written only by a person,
//! only `kind = profile`, at most [`PROFILE_MEMORY_MAX`] characters), or
//! `bot:<botId>` (one existing bro's own memory); parsing lives in
//! [`MemoryScope::parse`].
//!
//! A bro's proposals arrive as `pending` (`source=bot`) with a `confirm` card
//! (see [`crate::proposals`]); `confirmId` names that card while it is open.
//! Only answering the card moves a memory out of `pending`: `PATCH` never
//! changes `status`. Forgetting a pending memory closes its card as denied.
//!
//! When a task starts and a model is configured, [`prompt_sections`] appends
//! the profile library (`About the user:`) and the bro's own memories
//! (`You remember:`) to the system prompt.

use crate::extract::Json;
use crate::extract::{Path as AxumPath, Query};
use axum::extract::rejection::JsonRejection;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use robroz_contract::{
    ConfirmSubject, CreateMemory, Memories, Memory, MemoryKind, MemoryScope, MemorySource,
    MemoryStatus, UpdateMemory, MEMORY_TEXT_MAX,
};
use rusqlite::{params, Connection, OptionalExtension, ToSql};

use crate::{db_error, error_response, lock_db, new_id, now_rfc3339, AppState, TENANT_ID};

pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS memories (
        id TEXT PRIMARY KEY,
        scope TEXT NOT NULL,
        kind TEXT NOT NULL,
        text TEXT NOT NULL,
        source TEXT NOT NULL,
        status TEXT NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        forgotten_at TEXT,
        source_task_id TEXT
    );
    CREATE INDEX IF NOT EXISTS memories_scope ON memories(scope);
";

/// The last column is the open confirm card of a pending memory, if any.
const SELECT: &str = "SELECT id, scope, kind, text, source, status, created_at, updated_at,
            (SELECT a.id FROM approvals a
             WHERE a.subject_kind = 'memory' AND a.subject_id = memories.id AND a.decision IS NULL
             ORDER BY a.created_at LIMIT 1),
            source_task_id
     FROM memories";

/// Added later: the task a bro proposed this memory in. Old rows stay NULL.
/// Then [`split_profile_library`] moves non-`profile` memories out of the
/// personal profile library, once.
pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let _ = conn.execute("ALTER TABLE memories ADD COLUMN source_task_id TEXT", []);
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS memory_migrations (
            name TEXT PRIMARY KEY,
            applied_at TEXT NOT NULL
        );",
    )?;
    split_profile_library(conn)
}

const SPLIT_PROFILE: &str = "split_user_scope_non_profile_to_bros";

/// One-time move (PM decision): every not-yet-forgotten memory with `scope =
/// user` and a kind other than `profile` is copied to each bro as
/// `bot:<id>`, with the same kind, text, source, status, timestamps and
/// `sourceTaskId` and a new id, and the original is soft-deleted
/// (`forgotten_at`). A pending original's open confirm card is pointed at the
/// copy of the bro that raised it, so it can still be answered; every other
/// bro's copy of a pending memory gets its own copy of that card, in the same
/// group. Recorded in `memory_migrations`, so it runs once. While there is no
/// bro to copy to, nothing changes and it is not recorded: it runs on a later
/// start, once a bro exists.
fn split_profile_library(conn: &Connection) -> rusqlite::Result<()> {
    let done = conn
        .query_row(
            "SELECT 1 FROM memory_migrations WHERE name = ?1",
            [SPLIT_PROFILE],
            |_| Ok(()),
        )
        .optional()?
        .is_some();
    if done {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    let bots: Vec<String> = {
        let mut stmt = tx.prepare("SELECT id FROM bots ORDER BY rowid")?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let originals: Vec<(String, String)> = {
        let mut stmt = tx.prepare(
            "SELECT id, status FROM memories
             WHERE scope = 'user' AND kind <> 'profile' AND forgotten_at IS NULL
             ORDER BY rowid",
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    if bots.is_empty() && !originals.is_empty() {
        return Ok(());
    }
    let now = crate::now_rfc3339();
    for (original, status) in &originals {
        let cards: Vec<(String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT id, bot_id FROM approvals
                 WHERE subject_kind = 'memory' AND subject_id = ?1 AND decision IS NULL
                 ORDER BY created_at, rowid",
            )?;
            let rows = stmt.query_map([original], |r| Ok((r.get(0)?, r.get(1)?)))?;
            rows.collect::<rusqlite::Result<_>>()?
        };
        let card_owner = cards.first().map(|(_, bot)| bot.clone());
        for bot in &bots {
            let copy = crate::new_id();
            tx.execute(
                "INSERT INTO memories (id, scope, kind, text, source, status, created_at, updated_at,
                                       forgotten_at, source_task_id)
                 SELECT ?1, ?2, kind, text, source, status, created_at, updated_at, NULL, source_task_id
                 FROM memories WHERE id = ?3",
                params![copy, MemoryScope::for_bot(bot).to_string(), original],
            )?;
            if status != MemoryStatus::Pending.as_str() {
                continue;
            }
            for (card, _) in &cards {
                if card_owner.as_deref() == Some(bot.as_str()) {
                    tx.execute(
                        "UPDATE approvals SET subject_id = ?2 WHERE id = ?1",
                        params![card, copy],
                    )?;
                } else {
                    tx.execute(
                        "INSERT INTO approvals (id, group_id, bot_id, action, summary, path, decision,
                                                created_at, answered_at, answered_by, task_id, intent_hash,
                                                subject_kind, subject_id)
                         SELECT ?1, group_id, ?2, action, summary, path, decision,
                                created_at, answered_at, answered_by, task_id, intent_hash,
                                subject_kind, ?3
                         FROM approvals WHERE id = ?4",
                        params![crate::new_id(), bot, copy, card],
                    )?;
                }
            }
        }
        tx.execute(
            "UPDATE memories SET forgotten_at = ?2 WHERE id = ?1",
            params![original, now],
        )?;
        // A pending original whose card belongs to no existing bro keeps no
        // open card: nothing is left asking about a forgotten memory.
        crate::proposals::close_for_forgotten(&tx, ConfirmSubject::Memory, original, &now)?;
    }
    tx.execute(
        "INSERT INTO memory_migrations (name, applied_at) VALUES (?1, ?2)",
        params![SPLIT_PROFILE, now],
    )?;
    tx.commit()
}
/// Newest change first; rowid breaks ties within the same millisecond.
const ORDER: &str = "ORDER BY updated_at DESC, rowid DESC";

const BAD_SCOPE: &str = robroz_contract::host_text::BAD_SCOPE;
const BAD_KIND: &str = robroz_contract::host_text::BAD_MEMORY_KIND;
const BAD_STATUS: &str = robroz_contract::host_text::BAD_STATUS;
const UNKNOWN_BOT: &str = robroz_contract::host_text::UNKNOWN_BRO;
const NOT_FOUND: &str = robroz_contract::host_text::MEMORY_NOT_FOUND;

fn bad_column(column: usize, text: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        column,
        rusqlite::types::Type::Text,
        format!("unknown value {text:?}").into(),
    )
}

fn from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Memory> {
    let kind: String = row.get(2)?;
    let source: String = row.get(4)?;
    let status: String = row.get(5)?;
    Ok(Memory {
        id: row.get(0)?,
        scope: row.get(1)?,
        kind: MemoryKind::parse(&kind).ok_or_else(|| bad_column(2, &kind))?,
        text: row.get(3)?,
        source: MemorySource::parse(&source).ok_or_else(|| bad_column(4, &source))?,
        status: MemoryStatus::parse(&status).ok_or_else(|| bad_column(5, &status))?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
        confirm_id: if status == MemoryStatus::Pending.as_str() {
            row.get(8)?
        } else {
            None
        },
        source_task_id: row.get(9)?,
    })
}

/// A live (not forgotten) memory.
fn load(conn: &Connection, id: &str) -> rusqlite::Result<Option<Memory>> {
    conn.query_row(
        &format!("{SELECT} WHERE id = ?1 AND forgotten_at IS NULL"),
        [id],
        from_row,
    )
    .optional()
}

/// Kept, not forgotten memories of one bro (`bot:<id>`), newest `updatedAt`
/// first. The personal profile library (`user`) is loaded separately by
/// [`profile_kept`]. For building the model prompt.
pub(crate) fn kept_for(conn: &Connection, bot_id: &str) -> rusqlite::Result<Vec<Memory>> {
    let mut stmt = conn.prepare(&format!(
        "{SELECT} WHERE scope = ?1 AND status = 'kept' AND forgotten_at IS NULL {ORDER}"
    ))?;
    let own = MemoryScope::for_bot(bot_id).to_string();
    let rows = stmt.query_map([own], from_row)?;
    rows.collect()
}

/// Kept, not forgotten memories of the personal profile library (`scope =
/// user`): basic information about the person, readable by every bro. Newest
/// `updatedAt` first.
pub(crate) fn profile_kept(conn: &Connection) -> rusqlite::Result<Vec<Memory>> {
    let mut stmt = conn.prepare(&format!(
        "{SELECT} WHERE scope = 'user' AND status = 'kept' AND forgotten_at IS NULL {ORDER}"
    ))?;
    let rows = stmt.query_map([], from_row)?;
    rows.collect()
}

/// Max length of a bro's own memory paragraph in the system prompt, in Unicode
/// scalar values. Over this, oldest whole memories are dropped; a line is
/// never cut.
pub(crate) const MEMORY_PROMPT_MAX: usize = 4000;

/// Budget of the personal profile library (`scope = user`), in Unicode scalar
/// values of the stored `text`, counted like `memory_too_long` (characters,
/// not bytes). Writes by a person that would take the kept and pending
/// memories of this scope past it are refused; injection of this scope stops
/// at it (only reachable with rows written before the budget existed).
pub const PROFILE_MEMORY_MAX: usize = 1000;

const MEMORY_PROMPT_HEADER: &str = "You remember:";
const PROFILE_PROMPT_HEADER: &str = "About the user:";

/// One line per memory. Newlines in the text are flattened so the paragraph
/// stays one memory per line.
fn prompt_line(memory: &Memory) -> String {
    let text = memory.text.split_whitespace().collect::<Vec<_>>().join(" ");
    format!("[{}] {}", memory.kind.as_str(), text)
}

/// The paragraph to append to the system prompt, or `None` when there is
/// nothing to add. `memories` must already be newest-first, as [`kept_for`]
/// returns them. Entries that would go past `max_chars` are dropped from the
/// oldest end. The budget counts the whole paragraph, header included.
pub(crate) fn prompt_section(memories: &[Memory]) -> Option<String> {
    prompt_section_with(memories, MEMORY_PROMPT_MAX)
}

pub(crate) fn prompt_section_with(memories: &[Memory], max_chars: usize) -> Option<String> {
    let mut total = MEMORY_PROMPT_HEADER.chars().count();
    section_with(MEMORY_PROMPT_HEADER, memories, |memory| {
        total += 1 + prompt_line(memory).chars().count();
        total <= max_chars
    })
}

/// The personal profile paragraph (`About the user:`), or `None` when there is
/// nothing to add. `memories` must be newest-first, as [`profile_kept`]
/// returns them. The budget is [`PROFILE_MEMORY_MAX`] characters of stored
/// `text`, the same count as the write check, so a library within its budget
/// is always injected in full. With older rows over the budget, the newest
/// whole memories that fit are kept and the oldest are left out.
pub(crate) fn profile_prompt_section(memories: &[Memory]) -> Option<String> {
    let mut total = 0;
    section_with(PROFILE_PROMPT_HEADER, memories, |memory| {
        total += memory.text.chars().count();
        total <= PROFILE_MEMORY_MAX
    })
}

/// Lines newest-first until `fits` says no, under `header`. Stops at the first
/// entry that does not fit, so a line is never cut and a newer entry is never
/// skipped for an older one.
fn section_with(
    header: &str,
    memories: &[Memory],
    mut fits: impl FnMut(&Memory) -> bool,
) -> Option<String> {
    let mut lines = Vec::new();
    for memory in memories {
        if !fits(memory) {
            break;
        }
        lines.push(prompt_line(memory));
    }
    if lines.is_empty() {
        return None;
    }
    Some(format!("{header}\n{}", lines.join("\n")))
}

/// Both memory paragraphs for the bro running a task: the personal profile
/// library first, then the bro's own memories, separated by a blank line.
/// `None` when there is nothing to add.
pub(crate) fn prompt_sections(conn: &Connection, bot_id: &str) -> rusqlite::Result<Option<String>> {
    let parts: Vec<String> = [
        profile_prompt_section(&profile_kept(conn)?),
        prompt_section(&kept_for(conn, bot_id)?),
    ]
    .into_iter()
    .flatten()
    .collect();
    Ok(if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    })
}

const PROFILE_FULL: &str = robroz_contract::host_text::PROFILE_MEMORY_FULL;
const PROFILE_KIND: &str = robroz_contract::host_text::PROFILE_SCOPE_KIND;

/// Characters of `text` of the personal profile library (`scope = user`) that
/// count against [`PROFILE_MEMORY_MAX`]: kept and pending, not forgotten.
/// `except` leaves one memory out, for edits of that memory.
fn profile_chars_without(conn: &Connection, except: Option<&str>) -> rusqlite::Result<usize> {
    let mut stmt = conn.prepare(
        "SELECT text FROM memories
         WHERE scope = 'user' AND status IN ('kept', 'pending') AND forgotten_at IS NULL
           AND id IS NOT ?1",
    )?;
    let rows = stmt.query_map([except], |r| r.get::<_, String>(0))?;
    let mut total = 0;
    for text in rows {
        total += text?.chars().count();
    }
    Ok(total)
}

/// Whether a `PATCH` would push the personal profile library past
/// [`PROFILE_MEMORY_MAX`] and make it larger than it is now. An edit that
/// shrinks the library or leaves its size alone is allowed even when older
/// rows already exceed the budget, so the person can trim it back.
fn profile_edit_overflows(
    conn: &Connection,
    current: &Memory,
    new_scope: &str,
    new_text: &str,
) -> rusqlite::Result<bool> {
    let user = MemoryScope::User.to_string();
    let counted = matches!(current.status, MemoryStatus::Kept | MemoryStatus::Pending);
    let before = if counted && current.scope == user {
        current.text.chars().count()
    } else {
        0
    };
    let after = if counted && new_scope == user {
        new_text.chars().count()
    } else {
        0
    };
    if after <= before {
        return Ok(false);
    }
    Ok(profile_chars_without(conn, Some(&current.id))? + after > PROFILE_MEMORY_MAX)
}

pub(crate) fn clean_text(raw: &str) -> Result<String, &'static str> {
    let text = raw.trim();
    if text.is_empty() {
        return Err(robroz_contract::host_text::NEED_TEXT);
    }
    if text.chars().count() > MEMORY_TEXT_MAX {
        return Err(robroz_contract::host_text::MEMORY_TOO_LONG);
    }
    Ok(text.to_string())
}

/// Whitespace runs as one space, for telling two texts apart.
fn normalized(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Whether a memory with this scope, kind and (normalized) text exists and is
/// not forgotten, whatever its status. Proposals that match are not stored again.
pub(crate) fn has_live_duplicate(
    conn: &Connection,
    scope: &str,
    kind: MemoryKind,
    text: &str,
) -> rusqlite::Result<bool> {
    let mut stmt = conn.prepare(
        "SELECT text FROM memories WHERE scope = ?1 AND kind = ?2 AND forgotten_at IS NULL",
    )?;
    let wanted = normalized(text);
    let mut rows = stmt.query(params![scope, kind.as_str()])?;
    while let Some(row) = rows.next()? {
        if normalized(&row.get::<_, String>(0)?) == wanted {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Parse a scope and make sure a `bot:` scope names a bro that exists.
/// `Ok(Err(msg))` is a 400.
pub(crate) fn checked_scope(
    conn: &Connection,
    raw: &str,
) -> rusqlite::Result<Result<String, &'static str>> {
    let Some(scope) = MemoryScope::parse(raw) else {
        return Ok(Err(BAD_SCOPE));
    };
    if let MemoryScope::Bot(id) = &scope {
        let exists = conn
            .query_row(
                "SELECT 1 FROM bots WHERE id = ?1 AND tenant_id = ?2",
                params![id, TENANT_ID],
                |_| Ok(()),
            )
            .optional()?
            .is_some();
        if !exists {
            return Ok(Err(UNKNOWN_BOT));
        }
    }
    Ok(Ok(scope.to_string()))
}

/// Bad JSON, a missing field or an unknown `kind` are all 400 here.
fn body_error(rejection: JsonRejection) -> Response {
    let message = if rejection.body_text().contains("unknown variant") {
        BAD_KIND
    } else {
        robroz_contract::host_text::BAD_REQUEST_FORMAT
    };
    error_response(StatusCode::BAD_REQUEST, message)
}

/// `?kind=&scope=&status=`; an empty value means no filter, unknown keys are ignored.
type ListQuery = std::collections::HashMap<String, String>;

pub(crate) async fn list_memories(
    State(state): State<AppState>,
    Query(query): Query<ListQuery>,
) -> Response {
    let param = |key: &str| query.get(key).map(String::as_str).filter(|v| !v.is_empty());
    let mut filters = vec!["forgotten_at IS NULL".to_string()];
    let mut values: Vec<String> = Vec::new();
    if let Some(kind) = param("kind") {
        let Some(kind) = MemoryKind::parse(kind) else {
            return error_response(StatusCode::BAD_REQUEST, BAD_KIND);
        };
        values.push(kind.as_str().into());
        filters.push(format!("kind = ?{}", values.len()));
    }
    if let Some(scope) = param("scope") {
        // Format only: a forgotten bro's memories can still be listed.
        let Some(scope) = MemoryScope::parse(scope) else {
            return error_response(StatusCode::BAD_REQUEST, BAD_SCOPE);
        };
        values.push(scope.to_string());
        filters.push(format!("scope = ?{}", values.len()));
    }
    match param("status") {
        Some(status) => {
            let Some(status) = MemoryStatus::parse(status) else {
                return error_response(StatusCode::BAD_REQUEST, BAD_STATUS);
            };
            values.push(status.as_str().into());
            filters.push(format!("status = ?{}", values.len()));
        }
        None => filters.push("status IN ('kept', 'pending')".into()),
    }
    let sql = format!("{SELECT} WHERE {} {ORDER}", filters.join(" AND "));
    let conn = lock_db(&state);
    let result = (|| {
        let mut stmt = conn.prepare(&sql)?;
        let args: Vec<&dyn ToSql> = values.iter().map(|v| v as &dyn ToSql).collect();
        let memories = stmt
            .query_map(args.as_slice(), from_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok::<_, rusqlite::Error>(Memories { memories })
    })();
    drop(conn);
    match result {
        Ok(body) => (StatusCode::OK, Json(body)).into_response(),
        Err(err) => db_error(err),
    }
}

pub(crate) async fn create_memory(
    State(state): State<AppState>,
    body: Result<axum::Json<CreateMemory>, JsonRejection>,
) -> Response {
    let axum::Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return body_error(rejection),
    };
    let text = match clean_text(&body.text) {
        Ok(text) => text,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, msg),
    };
    let conn = lock_db(&state);
    let result = (|| {
        let scope = match checked_scope(&conn, &body.scope)? {
            Ok(scope) => scope,
            Err(msg) => return Ok(Err(msg)),
        };
        if scope == MemoryScope::User.to_string() && body.kind != MemoryKind::Profile {
            return Ok(Err(PROFILE_KIND));
        }
        if scope == MemoryScope::User.to_string()
            && profile_chars_without(&conn, None)? + text.chars().count() > PROFILE_MEMORY_MAX
        {
            return Ok(Err(PROFILE_FULL));
        }
        let id = new_id();
        let now = now_rfc3339();
        conn.execute(
            "INSERT INTO memories (id, scope, kind, text, source, status, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)",
            params![
                id,
                scope,
                body.kind.as_str(),
                text,
                MemorySource::User.as_str(),
                MemoryStatus::Kept.as_str(),
                now
            ],
        )?;
        Ok::<_, rusqlite::Error>(Ok(load(&conn, &id)?.expect("just inserted")))
    })();
    drop(conn);
    match result {
        Ok(Ok(memory)) => (StatusCode::CREATED, Json(memory)).into_response(),
        Ok(Err(msg)) => error_response(StatusCode::BAD_REQUEST, msg),
        Err(err) => db_error(err),
    }
}

pub(crate) async fn update_memory(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
    body: Result<axum::Json<UpdateMemory>, JsonRejection>,
) -> Response {
    let axum::Json(body) = match body {
        Ok(body) => body,
        Err(rejection) => return body_error(rejection),
    };
    if body.text.is_none() && body.kind.is_none() && body.scope.is_none() {
        return error_response(
            StatusCode::BAD_REQUEST,
            robroz_contract::host_text::NOTHING_TO_CHANGE,
        );
    }
    let text = match body.text.as_deref().map(clean_text).transpose() {
        Ok(text) => text,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, msg),
    };
    let conn = lock_db(&state);
    let result = (|| {
        let Some(current) = load(&conn, &id)? else {
            return Ok(Err((StatusCode::NOT_FOUND, NOT_FOUND)));
        };
        let scope = match body.scope.as_deref() {
            None => current.scope.clone(),
            Some(raw) => match checked_scope(&conn, raw)? {
                Ok(scope) => scope,
                Err(msg) => return Ok(Err((StatusCode::BAD_REQUEST, msg))),
            },
        };
        let kind = body.kind.unwrap_or(current.kind);
        let text = text.unwrap_or_else(|| current.text.clone());
        if scope == MemoryScope::User.to_string() && kind != MemoryKind::Profile {
            return Ok(Err((StatusCode::BAD_REQUEST, PROFILE_KIND)));
        }
        if profile_edit_overflows(&conn, &current, &scope, &text)? {
            return Ok(Err((StatusCode::BAD_REQUEST, PROFILE_FULL)));
        }
        conn.execute(
            "UPDATE memories SET scope = ?2, kind = ?3, text = ?4, updated_at = ?5 WHERE id = ?1 AND forgotten_at IS NULL",
            params![id, scope, kind.as_str(), text, now_rfc3339()],
        )?;
        Ok::<_, rusqlite::Error>(Ok(load(&conn, &id)?.expect("still there")))
    })();
    drop(conn);
    match result {
        Ok(Ok(memory)) => (StatusCode::OK, Json(memory)).into_response(),
        Ok(Err((status, msg))) => error_response(status, msg),
        Err(err) => db_error(err),
    }
}

pub(crate) async fn forget_memory(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let mut conn = lock_db(&state);
    let result = (|| {
        let conn = conn.transaction()?;
        // The first forget time stands; forgetting again changes nothing.
        let forgotten_at: Option<Option<String>> = conn
            .query_row(
                "SELECT forgotten_at FROM memories WHERE id = ?1",
                [&id],
                |r| r.get(0),
            )
            .optional()?;
        match forgotten_at {
            None => Ok(false),
            Some(Some(_)) => Ok(true),
            Some(None) => {
                let now = now_rfc3339();
                conn.execute(
                    "UPDATE memories SET forgotten_at = ?2 WHERE id = ?1",
                    params![id, now],
                )?;
                // A pending one may still have a card asking about it: close it.
                crate::proposals::close_for_forgotten(
                    &conn,
                    robroz_contract::ConfirmSubject::Memory,
                    &id,
                    &now,
                )?;
                conn.commit()?;
                Ok::<_, rusqlite::Error>(true)
            }
        }
    })();
    drop(conn);
    match result {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => error_response(StatusCode::NOT_FOUND, NOT_FOUND),
        Err(err) => db_error(err),
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::Router;
    use http_body_util::BodyExt;
    use rusqlite::Connection;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::{
        kept_for, profile_kept, prompt_section, prompt_section_with, prompt_sections, SCHEMA,
    };

    fn temp_path(ext: &str) -> PathBuf {
        std::env::temp_dir().join(format!("robroz-mem-test-{}.{ext}", uuid::Uuid::new_v4()))
    }

    fn app() -> (Router, PathBuf) {
        let db = temp_path("db");
        let volumes = temp_path("volumes");
        let router = crate::Host::open(&db, &volumes, "robroz-runner:local")
            .unwrap()
            .with_control_root(volumes.with_extension("control"))
            .router();
        (router, db)
    }

    async fn send(
        app: &Router,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        let body = match body {
            Some(v) => {
                req = req.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, value)
    }

    async fn new_bro(app: &Router, name: &str) -> String {
        let (status, bro) = send(app, "POST", "/api/bros", Some(json!({ "name": name }))).await;
        assert_eq!(status, StatusCode::CREATED);
        bro["id"].as_str().unwrap().to_string()
    }

    async fn remember(app: &Router, scope: &str, kind: &str, text: &str) -> Value {
        let (status, memory) = send(
            app,
            "POST",
            "/api/memories",
            Some(json!({ "scope": scope, "kind": kind, "text": text })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{memory}");
        memory
    }

    async fn texts(app: &Router, query: &str) -> Vec<String> {
        let (status, body) = send(app, "GET", &format!("/api/memories{query}"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["memories"]
            .as_array()
            .unwrap()
            .iter()
            .map(|m| m["text"].as_str().unwrap().to_string())
            .collect()
    }

    #[tokio::test]
    async fn memories_crud_and_soft_forget() {
        let (app, _) = app();
        let ada = new_bro(&app, "Ada").await;

        let first = remember(&app, "user", "profile", "  我叫 Panda，在伦敦 ").await;
        assert_eq!(first["text"], "我叫 Panda，在伦敦");
        assert_eq!(first["scope"], "user");
        assert_eq!(first["kind"], "profile");
        assert_eq!(first["source"], "user");
        assert_eq!(first["status"], "kept");
        assert_eq!(first["createdAt"], first["updatedAt"]);
        assert!(first.get("forgottenAt").is_none());
        let second = remember(&app, &format!("bot:{ada}"), "habit", "周报用中文").await;
        assert_eq!(second["scope"], format!("bot:{ada}"));

        assert_eq!(
            texts(&app, "").await,
            ["周报用中文", "我叫 Panda，在伦敦"],
            "newest first"
        );

        let id = first["id"].as_str().unwrap();
        let (status, changed) = send(
            &app,
            "PATCH",
            &format!("/api/memories/{id}"),
            Some(json!({ "text": "我叫 Panda", "scope": format!("bot:{ada}") })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{changed}");
        assert_eq!(changed["text"], "我叫 Panda");
        assert_eq!(changed["kind"], "profile");
        assert_eq!(changed["scope"], format!("bot:{ada}"));
        assert_eq!(changed["createdAt"], first["createdAt"]);
        assert!(changed["updatedAt"].as_str().unwrap() >= first["updatedAt"].as_str().unwrap());
        assert_eq!(
            texts(&app, "").await[0],
            "我叫 Panda",
            "edited one moves to the top"
        );

        let (status, moved) = send(
            &app,
            "PATCH",
            &format!("/api/memories/{id}"),
            Some(json!({ "scope": format!("bot:{ada}") })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(moved["scope"], format!("bot:{ada}"));

        let (status, body) = send(&app, "DELETE", &format!("/api/memories/{id}"), None).await;
        assert_eq!((status, body), (StatusCode::NO_CONTENT, Value::Null));
        let (status, _) = send(&app, "DELETE", &format!("/api/memories/{id}"), None).await;
        assert_eq!(
            status,
            StatusCode::NO_CONTENT,
            "forgetting again is a no-op"
        );
        assert_eq!(texts(&app, "").await, ["周报用中文"]);
        for status_filter in ["kept", "pending", "rejected"] {
            assert!(!texts(&app, &format!("?status={status_filter}"))
                .await
                .contains(&"我叫 Panda".to_string()));
        }
        let (status, _) = send(
            &app,
            "PATCH",
            &format!("/api/memories/{id}"),
            Some(json!({ "text": "x" })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND, "forgotten can't be edited");
        let (status, _) = send(
            &app,
            "PATCH",
            "/api/memories/nope",
            Some(json!({ "text": "x" })),
        )
        .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        let (status, _) = send(&app, "DELETE", "/api/memories/nope", None).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn memories_filter_and_rejected_hidden_by_default() {
        let (app, db) = app();
        let ada = new_bro(&app, "Ada").await;
        let bob = new_bro(&app, "Bob").await;
        remember(&app, "user", "profile", "u-profile").await;
        remember(&app, &format!("bot:{ada}"), "project", "ada-project").await;
        remember(&app, &format!("bot:{bob}"), "habit", "bob-habit").await;
        {
            // Bro proposals arrive in PR ②; seed them directly.
            let conn = Connection::open(&db).unwrap();
            for (id, status, at) in [
                ("p1", "pending", "2000-01-01T00:00:00.000Z"),
                ("r1", "rejected", "2000-01-01T00:00:00.000Z"),
            ] {
                conn.execute(
                    "INSERT INTO memories (id, scope, kind, text, source, status, created_at, updated_at)
                     VALUES (?1, 'user', 'habit', ?1, 'bot', ?2, ?3, ?3)",
                    rusqlite::params![id, status, at],
                )
                .unwrap();
            }
        }
        assert_eq!(
            texts(&app, "").await,
            ["bob-habit", "ada-project", "u-profile", "p1"]
        );
        assert_eq!(texts(&app, "?status=rejected").await, ["r1"]);
        assert_eq!(texts(&app, "?status=pending").await, ["p1"]);
        assert_eq!(texts(&app, "?kind=habit").await, ["bob-habit", "p1"]);
        assert_eq!(
            texts(&app, &format!("?scope=bot:{ada}")).await,
            ["ada-project"]
        );
        assert_eq!(
            texts(&app, "?scope=user&kind=habit&status=kept").await,
            Vec::<String>::new()
        );
        assert_eq!(
            texts(&app, "?kind=&scope=&status=").await.len(),
            4,
            "empty params mean no filter"
        );

        for query in [
            "?kind=mood",
            "?scope=group:g1",
            "?scope=bot:",
            "?status=forgotten",
        ] {
            let (status, body) = send(&app, "GET", &format!("/api/memories{query}"), None).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{query}: {body}");
        }
    }

    #[tokio::test]
    async fn memories_validate_scope_kind_and_text() {
        let (app, _) = app();
        let ada = new_bro(&app, "Ada").await;
        let cases = [
            (
                json!({ "scope": "group:g1", "kind": "habit", "text": "x" }),
                "scope 只能是 user 或 bot:<botId>",
                "bad_scope",
            ),
            (
                json!({ "scope": "everyone", "kind": "habit", "text": "x" }),
                "scope 只能是 user 或 bot:<botId>",
                "bad_scope",
            ),
            (
                json!({ "scope": "bot:ghost", "kind": "habit", "text": "x" }),
                "这个 bro 不存在",
                "unknown_bro",
            ),
            (
                json!({ "scope": "user", "kind": "mood", "text": "x" }),
                "kind 只能是 profile、habit 或 project",
                "bad_memory_kind",
            ),
            (
                json!({ "scope": "user", "kind": "habit", "text": "   " }),
                "请填写内容",
                "need_text",
            ),
            (
                json!({ "scope": "user", "kind": "habit", "text": "长".repeat(2001) }),
                "内容太长，最多 2000 个字",
                "memory_too_long",
            ),
            (
                json!({ "scope": "user", "text": "x" }),
                "请求格式不正确",
                "bad_request_format",
            ),
        ];
        for (body, message, code) in cases {
            let (status, error) = send(&app, "POST", "/api/memories", Some(body.clone())).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
            assert_eq!(error, json!({ "error": message, "code": code }), "{body}");
        }
        let bob = new_bro(&app, "Bob").await;
        remember(&app, &format!("bot:{bob}"), "habit", &"长".repeat(2000)).await;

        let memory = remember(&app, &format!("bot:{ada}"), "habit", "x").await;
        let uri = format!("/api/memories/{}", memory["id"].as_str().unwrap());
        for body in [
            json!({}),
            json!({ "scope": "bot:ghost" }),
            json!({ "scope": "group:g1" }),
            json!({ "kind": "mood" }),
            json!({ "text": " " }),
        ] {
            let (status, _) = send(&app, "PATCH", &uri, Some(body.clone())).await;
            assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        }
        let (_, same) = send(&app, "GET", &format!("/api/memories?scope=bot:{ada}"), None).await;
        assert_eq!(
            same["memories"],
            json!([memory]),
            "failed edits change nothing"
        );
    }

    #[tokio::test]
    async fn memories_require_the_api_token() {
        let db = temp_path("db");
        let token = crate::auth::ApiToken::parse("0123456789abcdef-good").unwrap();
        let app = crate::Host::open(&db, temp_path("volumes"), "robroz-runner:local")
            .unwrap()
            .with_token(token)
            .router();
        for (method, uri) in [
            ("GET", "/api/memories"),
            ("POST", "/api/memories"),
            ("PATCH", "/api/memories/x"),
            ("DELETE", "/api/memories/x"),
        ] {
            let (status, _) = send(&app, method, uri, Some(json!({}))).await;
            assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        }
    }

    #[test]
    fn kept_for_gives_each_bro_only_its_own_and_shared_kept() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute_batch(SCHEMA).expect("migration is idempotent");
        conn.execute_batch(crate::approvals::SCHEMA).unwrap();
        conn.execute("ALTER TABLE approvals ADD COLUMN task_id TEXT", [])
            .unwrap();
        crate::proposals::migrate(&conn).unwrap();
        let rows = [
            ("shared", "user", "kept", None, "2026-01-01T00:00:01.000Z"),
            (
                "ada-old",
                "bot:ada",
                "kept",
                None,
                "2026-01-01T00:00:00.000Z",
            ),
            (
                "ada-new",
                "bot:ada",
                "kept",
                None,
                "2026-01-01T00:00:02.000Z",
            ),
            ("bob", "bot:bob", "kept", None, "2026-01-01T00:00:03.000Z"),
            (
                "pending",
                "user",
                "pending",
                None,
                "2026-01-01T00:00:04.000Z",
            ),
            (
                "rejected",
                "bot:ada",
                "rejected",
                None,
                "2026-01-01T00:00:05.000Z",
            ),
            (
                "forgotten",
                "user",
                "kept",
                Some("2026-01-02T00:00:00.000Z"),
                "2026-01-01T00:00:06.000Z",
            ),
        ];
        for (id, scope, status, forgotten, at) in rows {
            conn.execute(
                "INSERT INTO memories (id, scope, kind, text, source, status, created_at, updated_at, forgotten_at)
                 VALUES (?1, ?2, 'habit', ?1, 'user', ?3, ?5, ?5, ?4)",
                rusqlite::params![id, scope, status, forgotten, at],
            )
            .unwrap();
        }
        let ids = |bot: &str| {
            kept_for(&conn, bot)
                .unwrap()
                .into_iter()
                .map(|m| m.id)
                .collect::<Vec<_>>()
        };
        assert_eq!(ids("ada"), ["ada-new", "ada-old"]);
        assert_eq!(ids("bob"), ["bob"]);
        assert!(ids("carol").is_empty());
        assert!(ids("ad").is_empty(), "no prefix matching");
        let profile: Vec<String> = profile_kept(&conn)
            .unwrap()
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(profile, ["shared"], "the profile library is separate");
    }

    fn sample(kind: robroz_contract::MemoryKind, text: &str) -> robroz_contract::Memory {
        use robroz_contract::{Memory, MemorySource, MemoryStatus};
        Memory {
            source_task_id: None,
            id: text.to_string(),
            scope: "user".into(),
            kind,
            text: text.into(),
            source: MemorySource::User,
            status: MemoryStatus::Kept,
            created_at: "2026-01-01T00:00:00.000Z".into(),
            updated_at: "2026-01-01T00:00:00.000Z".into(),
            confirm_id: None,
        }
    }

    #[test]
    fn prompt_section_is_newest_first_and_empty_adds_nothing() {
        use robroz_contract::MemoryKind;
        assert_eq!(prompt_section(&[]), None);
        let section = prompt_section(&[
            sample(MemoryKind::Project, "新项目"),
            sample(MemoryKind::Habit, "周五交周报"),
            sample(MemoryKind::Profile, "叫 Panda"),
        ])
        .unwrap();
        assert_eq!(
            section,
            "You remember:\n[project] 新项目\n[habit] 周五交周报\n[profile] 叫 Panda"
        );
        let wrapped = sample(MemoryKind::Habit, "第一行\n  第二行");
        assert_eq!(
            prompt_section(&[wrapped]).as_deref(),
            Some("You remember:\n[habit] 第一行 第二行")
        );
    }

    #[test]
    fn prompt_section_drops_oldest_whole_entries_at_the_budget() {
        use robroz_contract::MemoryKind;
        let newer = sample(MemoryKind::Habit, "新");
        let older = sample(MemoryKind::Habit, "旧");
        let line_len = "[habit] 新".chars().count();
        let header_len = "You remember:".chars().count();
        let one = header_len + 1 + line_len;
        let two = one + 1 + "[habit] 旧".chars().count();
        assert_eq!(
            prompt_section_with(&[newer.clone(), older.clone()], two).as_deref(),
            Some("You remember:\n[habit] 新\n[habit] 旧")
        );
        assert_eq!(
            prompt_section_with(&[newer.clone(), older.clone()], two - 1).as_deref(),
            Some("You remember:\n[habit] 新")
        );
        assert_eq!(prompt_section_with(&[newer, older], one - 1), None);
        assert!(
            prompt_section(&[sample(MemoryKind::Habit, "短")])
                .unwrap()
                .chars()
                .count()
                <= super::MEMORY_PROMPT_MAX
        );
    }

    #[test]
    fn prompt_section_from_kept_for_skips_other_bros_and_unusable_rows() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        conn.execute_batch(crate::approvals::SCHEMA).unwrap();
        conn.execute("ALTER TABLE approvals ADD COLUMN task_id TEXT", [])
            .unwrap();
        crate::proposals::migrate(&conn).unwrap();
        let rows = [
            ("shared", "user", "kept", None, "2026-01-01T00:00:01.000Z"),
            (
                "ada-old",
                "bot:ada",
                "kept",
                None,
                "2026-01-01T00:00:00.000Z",
            ),
            (
                "ada-new",
                "bot:ada",
                "kept",
                None,
                "2026-01-01T00:00:02.000Z",
            ),
            ("bob", "bot:bob", "kept", None, "2026-01-01T00:00:03.000Z"),
            (
                "pending",
                "user",
                "pending",
                None,
                "2026-01-01T00:00:04.000Z",
            ),
            (
                "rejected",
                "bot:ada",
                "rejected",
                None,
                "2026-01-01T00:00:05.000Z",
            ),
            (
                "forgotten",
                "user",
                "kept",
                Some("2026-01-02T00:00:00.000Z"),
                "2026-01-01T00:00:06.000Z",
            ),
        ];
        for (id, scope, status, forgotten, at) in rows {
            conn.execute(
                "INSERT INTO memories (id, scope, kind, text, source, status, created_at, updated_at, forgotten_at)
                 VALUES (?1, ?2, 'habit', ?1, 'user', ?3, ?5, ?5, ?4)",
                rusqlite::params![id, scope, status, forgotten, at],
            )
            .unwrap();
        }
        let section = prompt_sections(&conn, "ada").unwrap().unwrap();
        assert_eq!(
            section,
            "About the user:\n[habit] shared\n\nYou remember:\n[habit] ada-new\n[habit] ada-old"
        );
        assert!(
            !section.contains("bob")
                && !section.contains("pending")
                && !section.contains("rejected")
                && !section.contains("forgotten")
        );
        assert_eq!(
            prompt_sections(&conn, "carol").unwrap().as_deref(),
            Some("About the user:\n[habit] shared")
        );
    }
}

#[cfg(test)]
mod scope_tests {
    use std::path::PathBuf;

    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use axum::Router;
    use http_body_util::BodyExt;
    use rusqlite::Connection;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use super::{profile_prompt_section, PROFILE_MEMORY_MAX};

    fn temp_path(ext: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "robroz-memscope-test-{}.{ext}",
            uuid::Uuid::new_v4()
        ))
    }

    fn app_on(db: &std::path::Path) -> Router {
        crate::Host::open(db, temp_path("volumes"), "robroz-runner:local")
            .unwrap()
            .router()
    }

    async fn send(
        app: &Router,
        method: &str,
        uri: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        let body = match body {
            Some(v) => {
                req = req.header("content-type", "application/json");
                Body::from(v.to_string())
            }
            None => Body::empty(),
        };
        let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, value)
    }

    async fn new_bro(app: &Router, name: &str) -> String {
        let (status, bro) = send(app, "POST", "/api/bros", Some(json!({ "name": name }))).await;
        assert_eq!(status, StatusCode::CREATED);
        bro["id"].as_str().unwrap().to_string()
    }

    async fn post_memory(app: &Router, scope: &str, kind: &str, text: &str) -> (StatusCode, Value) {
        send(
            app,
            "POST",
            "/api/memories",
            Some(json!({ "scope": scope, "kind": kind, "text": text })),
        )
        .await
    }

    async fn list(app: &Router, query: &str) -> Vec<Value> {
        let (status, body) = send(app, "GET", &format!("/api/memories{query}"), None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["memories"].as_array().unwrap().clone()
    }

    #[tokio::test]
    async fn about_me_takes_only_profile_and_manual_memories_have_no_source_task() {
        let db = temp_path("db");
        let app = app_on(&db);
        let ada = new_bro(&app, "Ada").await;

        let (status, profile) = post_memory(&app, "user", "profile", "我叫 Panda").await;
        assert_eq!(status, StatusCode::CREATED, "{profile}");
        assert!(profile.get("sourceTaskId").is_none(), "written by a person");

        for kind in ["habit", "project"] {
            let (status, error) = post_memory(&app, "user", kind, "x").await;
            assert_eq!(status, StatusCode::BAD_REQUEST);
            assert_eq!(
                error,
                json!({ "error": "关于我只能放 profile", "code": "profile_scope_kind" })
            );
        }
        // A bro's own memory takes every kind.
        for kind in ["profile", "habit", "project"] {
            let (status, _) = post_memory(&app, &format!("bot:{ada}"), kind, kind).await;
            assert_eq!(status, StatusCode::CREATED);
        }

        // PATCH: moving a bro's habit into "about me", or changing an "about
        // me" entry's kind, is refused.
        let habit = list(&app, &format!("?scope=bot:{ada}&kind=habit")).await[0].clone();
        let (status, error) = send(
            &app,
            "PATCH",
            &format!("/api/memories/{}", habit["id"].as_str().unwrap()),
            Some(json!({ "scope": "user" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["code"], "profile_scope_kind");
        let (status, error) = send(
            &app,
            "PATCH",
            &format!("/api/memories/{}", profile["id"].as_str().unwrap()),
            Some(json!({ "kind": "habit" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["code"], "profile_scope_kind");
        // Moving an "about me" entry to a bro and changing its kind is fine.
        let (status, moved) = send(
            &app,
            "PATCH",
            &format!("/api/memories/{}", profile["id"].as_str().unwrap()),
            Some(json!({ "kind": "habit", "scope": format!("bot:{ada}") })),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{moved}");
    }

    #[tokio::test]
    async fn about_me_budget_is_1000_characters_of_text() {
        let db = temp_path("db");
        let app = app_on(&db);
        let ada = new_bro(&app, "Ada").await;

        let (status, first) = post_memory(&app, "user", "profile", &"字".repeat(600)).await;
        assert_eq!(status, StatusCode::CREATED);
        // 600 + 401 > 1000: refused, nothing stored.
        let (status, error) = post_memory(&app, "user", "profile", &"字".repeat(401)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(
            error,
            json!({ "error": "关于我最多 1000 个字", "code": "profile_memory_full" })
        );
        // Exactly 1000 is fine. Characters, not bytes: 1000 Chinese chars are 3000 bytes.
        let (status, _) = post_memory(&app, "user", "profile", &"字".repeat(400)).await;
        assert_eq!(status, StatusCode::CREATED);
        let (status, error) = post_memory(&app, "user", "profile", "一").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["code"], "profile_memory_full");
        assert_eq!(list(&app, "?scope=user").await.len(), 2);

        // A bro's own memories do not count against the profile budget.
        let (status, bro_memory) =
            post_memory(&app, &format!("bot:{ada}"), "habit", &"长".repeat(2000)).await;
        assert_eq!(status, StatusCode::CREATED);

        // PATCH that grows an "about me" entry past the budget is refused.
        let uri = format!("/api/memories/{}", first["id"].as_str().unwrap());
        let (status, error) = send(
            &app,
            "PATCH",
            &uri,
            Some(json!({ "text": "字".repeat(601) })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["code"], "profile_memory_full");
        // PATCH that moves a bro memory into "about me" counts it too.
        let (status, error) = send(
            &app,
            "PATCH",
            &format!("/api/memories/{}", bro_memory["id"].as_str().unwrap()),
            Some(json!({ "scope": "user", "kind": "profile", "text": "短" })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["code"], "profile_memory_full");
        // Shrinking is fine.
        let (status, _) = send(
            &app,
            "PATCH",
            &uri,
            Some(json!({ "text": "字".repeat(10) })),
        )
        .await;
        assert_eq!(status, StatusCode::OK);
    }

    #[tokio::test]
    async fn pending_about_me_rows_count_against_the_budget() {
        let db = temp_path("db");
        let app = app_on(&db);
        {
            let conn = Connection::open(&db).unwrap();
            conn.execute(
                "INSERT INTO memories (id, scope, kind, text, source, status, created_at, updated_at)
                 VALUES ('p', 'user', 'profile', ?1, 'bot', 'pending', '2026-01-01T00:00:00.000Z', '2026-01-01T00:00:00.000Z')",
                ["字".repeat(900)],
            )
            .unwrap();
        }
        let (status, error) = post_memory(&app, "user", "profile", &"字".repeat(101)).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(error["code"], "profile_memory_full");
        let (status, _) = post_memory(&app, "user", "profile", &"字".repeat(100)).await;
        assert_eq!(status, StatusCode::CREATED);
    }

    #[test]
    fn profile_block_counts_stored_text_and_keeps_newest_when_over_budget() {
        use robroz_contract::{Memory, MemoryKind, MemorySource, MemoryStatus};
        let make = |text: String| Memory {
            id: text.clone(),
            scope: "user".into(),
            kind: MemoryKind::Profile,
            text,
            source: MemorySource::User,
            status: MemoryStatus::Kept,
            created_at: "2026-01-01T00:00:00.000Z".into(),
            updated_at: "2026-01-01T00:00:00.000Z".into(),
            confirm_id: None,
            source_task_id: None,
        };
        assert_eq!(profile_prompt_section(&[]), None);
        // Stored text of exactly 1000 characters is injected in full, even
        // though the header and the `[profile]` prefixes make the block longer.
        let full = vec![make("新".repeat(600)), make("旧".repeat(400))];
        let section = profile_prompt_section(&full).unwrap();
        assert_eq!(
            section,
            format!(
                "About the user:\n[profile] {}\n[profile] {}",
                "新".repeat(600),
                "旧".repeat(400)
            )
        );
        assert!(section.chars().count() > PROFILE_MEMORY_MAX);
        // Older rows over the budget: newest whole entries up to 1000.
        let over = vec![
            make("新".repeat(600)),
            make("中".repeat(400)),
            make("旧".to_string()),
        ];
        assert_eq!(
            profile_prompt_section(&over).unwrap(),
            format!(
                "About the user:\n[profile] {}\n[profile] {}",
                "新".repeat(600),
                "中".repeat(400)
            )
        );
    }

    /// Seed an old database: rows as they were before the split.
    fn seed_old_rows(db: &PathBuf, rows: &[(&str, &str, &str, &str)]) {
        let conn = Connection::open(db).unwrap();
        conn.execute("DELETE FROM memory_migrations", []).unwrap();
        for (id, kind, status, source) in rows {
            conn.execute(
                "INSERT INTO memories (id, scope, kind, text, source, status, created_at, updated_at)
                 VALUES (?1, 'user', ?2, ?1, ?4, ?3, '2026-01-01T00:00:00.000Z', '2026-01-02T00:00:00.000Z')",
                rusqlite::params![id, kind, status, source],
            )
            .unwrap();
        }
    }

    fn rows(db: &PathBuf) -> Vec<(String, String, String, String, Option<String>)> {
        let conn = Connection::open(db).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT id, scope, kind, status, forgotten_at FROM memories ORDER BY scope, id",
            )
            .unwrap();
        let rows = stmt
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap();
        rows.collect::<rusqlite::Result<_>>().unwrap()
    }

    #[tokio::test]
    async fn migration_copies_non_profile_about_me_rows_to_each_bro_once() {
        let db = temp_path("db");
        let app = app_on(&db);
        let ada = new_bro(&app, "Ada").await;
        let bob = new_bro(&app, "Bob").await;
        drop(app);
        seed_old_rows(
            &db,
            &[
                ("habit", "habit", "kept", "user"),
                ("project", "project", "rejected", "bot"),
                ("profile", "profile", "kept", "user"),
                ("gone", "habit", "kept", "user"),
            ],
        );
        Connection::open(&db)
            .unwrap()
            .execute(
                "UPDATE memories SET forgotten_at = '2026-01-03T00:00:00.000Z' WHERE id = 'gone'",
                [],
            )
            .unwrap();

        let app = app_on(&db);
        let after = rows(&db);
        let copies_of = |text: &str| -> Vec<(String, String, Option<String>)> {
            let conn = Connection::open(&db).unwrap();
            let mut stmt = conn
                .prepare("SELECT scope, status, forgotten_at FROM memories WHERE text = ?1 AND id <> ?1 ORDER BY scope")
                .unwrap();
            let r = stmt
                .query_map([text], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .unwrap();
            r.collect::<rusqlite::Result<_>>().unwrap()
        };
        let mut expected_scopes = vec![format!("bot:{ada}"), format!("bot:{bob}")];
        expected_scopes.sort();
        let habit = copies_of("habit");
        assert_eq!(
            habit.iter().map(|c| c.0.clone()).collect::<Vec<_>>(),
            expected_scopes
        );
        assert!(habit.iter().all(|c| c.1 == "kept" && c.2.is_none()));
        let project = copies_of("project");
        assert_eq!(project.len(), 2);
        assert!(project.iter().all(|c| c.1 == "rejected"), "status kept");
        let forgotten = |id: &str| {
            after
                .iter()
                .find(|r| r.0 == id)
                .map(|r| r.4.is_some())
                .unwrap()
        };
        assert!(
            forgotten("habit") && forgotten("project"),
            "originals soft-deleted"
        );
        assert!(!forgotten("profile"), "profile stays in about me");
        // Timestamps are kept on the copies.
        let conn = Connection::open(&db).unwrap();
        let stamps: (String, String) = conn
            .query_row(
                "SELECT created_at, updated_at FROM memories WHERE text = 'habit' AND id <> 'habit' LIMIT 1",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            stamps,
            (
                "2026-01-01T00:00:00.000Z".to_string(),
                "2026-01-02T00:00:00.000Z".to_string()
            )
        );
        drop(conn);
        drop(app);

        // Running again copies nothing more.
        let count = rows(&db).len();
        let app = app_on(&db);
        assert_eq!(rows(&db).len(), count);
        // And a new bro created later does not get old copies.
        new_bro(&app, "Cat").await;
        drop(app);
        let _ = app_on(&db);
        assert_eq!(rows(&db).len(), count);
    }

    #[tokio::test]
    async fn migration_waits_for_a_bro_and_moves_pending_cards_to_the_copies() {
        let db = temp_path("db");
        let app = app_on(&db);
        drop(app);
        seed_old_rows(&db, &[("pending-habit", "habit", "pending", "bot")]);
        // No bro yet: nothing moves and the migration is not recorded.
        let app = app_on(&db);
        drop(app);
        let conn = Connection::open(&db).unwrap();
        let recorded: i64 = conn
            .query_row("SELECT COUNT(*) FROM memory_migrations", [], |r| r.get(0))
            .unwrap();
        assert_eq!(recorded, 0);
        let forgotten: Option<String> = conn
            .query_row(
                "SELECT forgotten_at FROM memories WHERE id = 'pending-habit'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(forgotten.is_none());
        drop(conn);

        let app = app_on(&db);
        let ada = new_bro(&app, "Ada").await;
        let bob = new_bro(&app, "Bob").await;
        // A confirm card raised by Ada for the old pending memory.
        let (status, group) = send(
            &app,
            "POST",
            "/api/groups",
            Some(json!({ "name": "g", "botIds": [ada, bob] })),
        )
        .await;
        assert_eq!(status, StatusCode::CREATED, "{group}");
        let group_id = group["id"].as_str().unwrap().to_string();
        Connection::open(&db)
            .unwrap()
            .execute(
                "INSERT INTO approvals (id, group_id, bot_id, action, summary, decision, created_at,
                                        subject_kind, subject_id)
                 VALUES ('card-ada', ?1, ?2, 'confirm', 'pending-habit', NULL, '2026-01-01T00:00:00.000Z',
                         'memory', 'pending-habit')",
                rusqlite::params![group_id, ada],
            )
            .unwrap();
        drop(app);

        let app = app_on(&db);
        let pending = list(&app, "?status=pending").await;
        assert_eq!(pending.len(), 2, "{pending:?}");
        let mut scopes: Vec<String> = pending
            .iter()
            .map(|m| m["scope"].as_str().unwrap().to_string())
            .collect();
        scopes.sort();
        let mut expected = vec![format!("bot:{ada}"), format!("bot:{bob}")];
        expected.sort();
        assert_eq!(scopes, expected);
        for memory in &pending {
            assert!(
                memory["confirmId"].is_string(),
                "each pending copy has an open card: {memory}"
            );
        }
        let ada_copy = pending
            .iter()
            .find(|m| m["scope"] == format!("bot:{ada}"))
            .unwrap();
        assert_eq!(
            ada_copy["confirmId"], "card-ada",
            "Ada's card follows her copy"
        );
    }
}
