//! Contract-v0.4.13: bro-to-bro task delegation in a group.
//!
//! - `POST /api/tasks/{id}/delegations`
//! - `GET  /api/tasks/{id}/delegations`
//! - `PATCH /api/bros/{id}/delegation-settings`
//! - Directive parsing on a bro's own final reply (after `continue_after_done`
//!   confirms the task stayed `done`) with untruncated per-task external tool
//!   output filtering.
//! - `DelegationEvent` projection for `GET /api/groups/{id}/events` and group
//!   SSE streams (never for thread responses).

use std::collections::HashSet;

use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use robroz_contract::v0413::{
    check_delegation, delegation_brief, ignored_delegation_log,
    parse_delegation_directives_with_sources, validate_delegation_body, BroDelegationSettings,
    Delegation, DelegationBodyError, DelegationCheck, DelegationEvent, DelegationRefusal,
    Delegations, PatchBroDelegationSettings, DELEGATE_AMBIGUOUS_NAME,
};
use robroz_contract::{host_text, TaskState};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::extract::{Json, Path as AxumPath};
use crate::users::CurrentUser;
use crate::{
    bros, db_error, error_response, groups, lock_db, new_id, now_rfc3339, users, AppState, Cards,
};

const MAX_DELEGATION_SETTINGS_BODY: usize = 64 * 1024;
const MAX_CREATE_DELEGATION_BODY: usize = 256 * 1024;

/// Additive schema migration (runs before `event_log::migrate`).
pub(crate) fn migrate_schema(conn: &Connection) -> rusqlite::Result<()> {
    let _ = conn.execute(
        "ALTER TABLE bots ADD COLUMN accept_delegations_from_others INTEGER NOT NULL DEFAULT 0",
        [],
    );
    let _ = conn.execute("ALTER TABLE tasks ADD COLUMN parent_task_id TEXT", []);
    let _ = conn.execute("ALTER TABLE tasks ADD COLUMN delegated_by_bot_id TEXT", []);
    let _ = conn.execute(
        "ALTER TABLE tasks ADD COLUMN delegation_depth INTEGER NOT NULL DEFAULT 0",
        [],
    );
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS delegations (
            id TEXT PRIMARY KEY,
            group_id TEXT NOT NULL,
            parent_task_id TEXT NOT NULL,
            from_bot_id TEXT NOT NULL,
            to_bot_id TEXT NOT NULL,
            task_id TEXT NOT NULL UNIQUE,
            brief TEXT NOT NULL,
            depth INTEGER NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS delegations_parent ON delegations (parent_task_id, created_at);
        CREATE INDEX IF NOT EXISTS delegations_group ON delegations (group_id, updated_at);
        CREATE INDEX IF NOT EXISTS delegations_task ON delegations (task_id);
        CREATE TABLE IF NOT EXISTS task_tool_outputs (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            task_id TEXT NOT NULL,
            content TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS task_tool_outputs_task ON task_tool_outputs (task_id);",
    )
}

/// Event-log triggers for `delegations` (runs AFTER `event_log::migrate` so
/// `group_changes` exists).
pub(crate) fn migrate_triggers(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TRIGGER IF NOT EXISTS event_log_delegations_ins
        AFTER INSERT ON delegations
        BEGIN
            INSERT INTO group_changes (group_id, card_id, at)
            VALUES (NEW.group_id, NEW.id, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'));
        END;
        CREATE TRIGGER IF NOT EXISTS event_log_delegations_upd
        AFTER UPDATE ON delegations
        BEGIN
            INSERT INTO group_changes (group_id, card_id, at)
            VALUES (NEW.group_id, NEW.id, strftime('%Y-%m-%dT%H:%M:%fZ', 'now'));
        END;
        CREATE TRIGGER IF NOT EXISTS event_log_tasks_delegation_upd
        AFTER UPDATE ON tasks
        WHEN EXISTS (SELECT 1 FROM delegations WHERE task_id = NEW.id)
        BEGIN
            UPDATE delegations
            SET updated_at = NEW.updated_at
            WHERE task_id = NEW.id AND updated_at != NEW.updated_at;
            INSERT INTO group_changes (group_id, card_id, at)
            SELECT d.group_id, d.id, strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
            FROM delegations d
            WHERE d.task_id = NEW.id;
        END;",
    )
}

/// Whether `bot_id` accepts delegations from bros owned by other users.
pub(crate) fn accepts_delegations_from_others(
    conn: &Connection,
    bot_id: &str,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COALESCE(accept_delegations_from_others, 0) != 0 FROM bots WHERE id = ?1",
        [bot_id],
        |r| r.get(0),
    )
    .optional()
    .map(|v| v.unwrap_or(false))
}

/// Persists raw, untruncated tool/web/file/MCP outputs received during `task_id`.
pub(crate) fn record_tool_outputs(
    conn: &Connection,
    task_id: &str,
    outputs: &[String],
) -> rusqlite::Result<()> {
    if outputs.is_empty() {
        return Ok(());
    }
    let tx = conn.unchecked_transaction()?;
    {
        let mut stmt =
            tx.prepare("INSERT INTO task_tool_outputs (task_id, content) VALUES (?1, ?2)")?;
        for content in outputs {
            stmt.execute(params![task_id, content])?;
        }
    }
    tx.commit()
}

/// Loads all raw external outputs received during `task_id`.
pub(crate) fn load_tool_outputs(conn: &Connection, task_id: &str) -> rusqlite::Result<Vec<String>> {
    let mut stmt =
        conn.prepare("SELECT content FROM task_tool_outputs WHERE task_id = ?1 ORDER BY id ASC")?;
    let rows = stmt.query_map([task_id], |r| r.get(0))?;
    rows.collect()
}

fn coded_error(status: StatusCode, code: &str) -> Response {
    (status, Json(json!({ "error": code, "code": code }))).into_response()
}

fn parse_task_state(s: &str) -> TaskState {
    match s {
        "queued" => TaskState::Queued,
        "running" => TaskState::Running,
        "blocked" => TaskState::Blocked,
        "done" => TaskState::Done,
        _ => TaskState::Queued,
    }
}

fn prompt_brief(prompt: &str) -> String {
    let first_line = prompt
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    delegation_brief(first_line)
}

/// `PATCH /api/bros/{id}/delegation-settings`
///
/// Order: 401 -> 404 `bro_not_found` -> 403 `not_bro_owner` -> 400 `bad_request`.
pub(crate) async fn patch_delegation_settings(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(bot_id): AxumPath<String>,
    req: Request,
) -> Response {
    {
        let conn = lock_db(&state);
        match bros::check_access(&conn, &bot_id, &user, true) {
            Ok(Ok(())) => {}
            Ok(Err(resp)) => return resp,
            Err(err) => return db_error(err),
        }
    }

    let bytes = match to_bytes(req.into_body(), MAX_DELEGATION_SETTINGS_BODY).await {
        Ok(b) => b,
        Err(_) => return coded_error(StatusCode::BAD_REQUEST, "bad_request"),
    };
    let patch: PatchBroDelegationSettings = match serde_json::from_slice(&bytes) {
        Ok(p) => p,
        Err(_) => return coded_error(StatusCode::BAD_REQUEST, "bad_request"),
    };

    let conn = lock_db(&state);
    match bros::check_access(&conn, &bot_id, &user, true) {
        Ok(Ok(())) => {}
        Ok(Err(resp)) => return resp,
        Err(err) => return db_error(err),
    }
    if let Err(err) = conn.execute(
        "UPDATE bots SET accept_delegations_from_others = ?1 WHERE id = ?2 AND deleted_at IS NULL",
        params![i64::from(patch.accept_delegations_from_others), bot_id],
    ) {
        return db_error(err);
    }

    (
        StatusCode::OK,
        Json(BroDelegationSettings {
            bot_id,
            accept_delegations_from_others: patch.accept_delegations_from_others,
        }),
    )
        .into_response()
}

struct ParentTaskInfo {
    group_id: String,
    assignee_bot_id: String,
    delegation_depth: u32,
    thread_root_id: Option<String>,
}

fn load_parent_task(conn: &Connection, task_id: &str) -> rusqlite::Result<Option<ParentTaskInfo>> {
    conn.query_row(
        "SELECT group_id, assignee_bot_id, COALESCE(delegation_depth, 0), thread_root_id
         FROM tasks WHERE id = ?1",
        [task_id],
        |r| {
            let depth_i64: i64 = r.get(2)?;
            Ok(ParentTaskInfo {
                group_id: r.get(0)?,
                assignee_bot_id: r.get(1)?,
                delegation_depth: u32::try_from(depth_i64).unwrap_or(0),
                thread_root_id: r.get(3)?,
            })
        },
    )
    .optional()
}

fn bot_owner_id(conn: &Connection, bot_id: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT COALESCE(owner_user_id, 'local-admin') FROM bots WHERE id = ?1",
        [bot_id],
        |r| r.get(0),
    )
    .optional()
}

fn is_target_in_group(conn: &Connection, group_id: &str, bot_id: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(
            SELECT 1
            FROM bots b
            JOIN memberships m ON m.bot_id = b.id
            WHERE b.id = ?1 AND b.deleted_at IS NULL AND m.group_id = ?2
        )",
        params![bot_id, group_id],
        |r| r.get(0),
    )
}

fn chain_bot_ids(conn: &Connection, start_task_id: &str) -> rusqlite::Result<HashSet<String>> {
    let mut bots = HashSet::new();
    let mut cur = Some(start_task_id.to_string());
    let mut hops = 0usize;
    while let Some(tid) = cur {
        if hops >= 32 {
            break;
        }
        hops += 1;
        let row: Option<(String, Option<String>, Option<String>)> = conn
            .query_row(
                "SELECT assignee_bot_id, delegated_by_bot_id, parent_task_id
                 FROM tasks WHERE id = ?1",
                [&tid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let Some((assignee, delegated_by, parent)) = row else {
            break;
        };
        bots.insert(assignee);
        if let Some(by) = delegated_by {
            bots.insert(by);
        }
        cur = parent;
    }
    Ok(bots)
}

fn count_open_delegations(conn: &Connection, parent_task_id: &str) -> rusqlite::Result<usize> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*)
         FROM delegations d
         JOIN tasks t ON t.id = d.task_id
         WHERE d.parent_task_id = ?1 AND t.state != 'done'",
        [parent_task_id],
        |r| r.get(0),
    )?;
    Ok(usize::try_from(n).unwrap_or(0))
}

enum CreateOutcome {
    Created(Delegation),
    Refused(DelegationRefusal),
    ParentMissing,
}

fn create_delegation_checked(
    conn: &Connection,
    parent_task_id: &str,
    to_bot_id: &str,
    prompt: &str,
    now: &str,
) -> rusqlite::Result<CreateOutcome> {
    let Some(parent) = load_parent_task(conn, parent_task_id)? else {
        return Ok(CreateOutcome::ParentMissing);
    };

    let target_in_group = is_target_in_group(conn, &parent.group_id, to_bot_id)?;
    let from_owner = bot_owner_id(conn, &parent.assignee_bot_id)?;
    let to_owner = bot_owner_id(conn, to_bot_id)?;
    let same_owner = matches!((&from_owner, &to_owner), (Some(a), Some(b)) if a == b);
    let target_accepts_others = accepts_delegations_from_others(conn, to_bot_id)?;
    let source_paused = bros::is_paused(conn, &parent.assignee_bot_id)?;
    let target_paused = bros::is_paused(conn, to_bot_id)?;
    let chain = chain_bot_ids(conn, parent_task_id)?;
    let target_on_chain = chain.contains(to_bot_id);
    let parent_open_delegations = count_open_delegations(conn, parent_task_id)?;

    let check = DelegationCheck {
        source_paused,
        target_in_group,
        same_owner,
        target_accepts_others,
        target_paused,
        target_on_chain,
        parent_depth: parent.delegation_depth,
        parent_open_delegations,
    };
    if let Some(refusal) = check_delegation(&check) {
        return Ok(CreateOutcome::Refused(refusal));
    }

    let child_task_id = new_id();
    let delegation_id = format!("delegation:{child_task_id}");
    let brief = prompt_brief(prompt);
    let depth = parent.delegation_depth + 1;
    // Resolved ambiguity: copy parent's thread_root_id only when B is in the
    // same group as the parent task; otherwise None.
    let child_thread_root = if target_in_group {
        parent.thread_root_id.as_deref()
    } else {
        None
    };

    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO tasks (
            id, group_id, assignee_bot_id, prompt, state, created_at, updated_at,
            thread_root_id, parent_task_id, delegated_by_bot_id, delegation_depth
        ) VALUES (?1, ?2, ?3, ?4, 'queued', ?5, ?5, ?6, ?7, ?8, ?9)",
        params![
            child_task_id,
            parent.group_id,
            to_bot_id,
            prompt,
            now,
            child_thread_root,
            parent_task_id,
            parent.assignee_bot_id,
            i64::from(depth),
        ],
    )?;
    tx.execute(
        "INSERT INTO delegations (
            id, group_id, parent_task_id, from_bot_id, to_bot_id, task_id,
            brief, depth, created_at, updated_at
        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?9)",
        params![
            delegation_id,
            parent.group_id,
            parent_task_id,
            parent.assignee_bot_id,
            to_bot_id,
            child_task_id,
            brief,
            i64::from(depth),
            now,
        ],
    )?;
    tx.commit()?;

    Ok(CreateOutcome::Created(Delegation {
        id: delegation_id,
        parent_task_id: parent_task_id.to_string(),
        from_bot_id: parent.assignee_bot_id,
        to_bot_id: to_bot_id.to_string(),
        task_id: child_task_id,
        state: TaskState::Queued,
        brief,
        depth,
        created_at: now.to_string(),
        updated_at: now.to_string(),
    }))
}

/// `POST /api/tasks/{id}/delegations`
///
/// Order: 401 -> 404 `task_not_found` -> 403 `not_bro_owner` -> 400 body ->
/// target checks (`check_delegation`).
pub(crate) async fn create_delegation(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(task_id): AxumPath<String>,
    req: Request,
) -> Response {
    {
        let conn = lock_db(&state);
        let parent = match load_parent_task(&conn, &task_id) {
            Ok(Some(p)) => p,
            Ok(None) => return error_response(StatusCode::NOT_FOUND, host_text::TASK_NOT_FOUND),
            Err(err) => return db_error(err),
        };
        match groups::user_can_see_group(&conn, &parent.group_id, &user) {
            Ok(Some(true)) => {}
            Ok(_) => return error_response(StatusCode::NOT_FOUND, host_text::TASK_NOT_FOUND),
            Err(err) => return db_error(err),
        }
        let owner_id = match bot_owner_id(&conn, &parent.assignee_bot_id) {
            Ok(o) => o,
            Err(err) => return db_error(err),
        };
        if owner_id.as_deref() != Some(user.0.as_str()) {
            return match users::owner_of(&conn, &parent.assignee_bot_id) {
                Ok(owner) => bros::not_owner(owner),
                Err(err) => db_error(err),
            };
        }
    }

    let bytes = match to_bytes(req.into_body(), MAX_CREATE_DELEGATION_BODY).await {
        Ok(b) => b,
        Err(_) => return coded_error(StatusCode::BAD_REQUEST, "bad_request"),
    };
    let val: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => return coded_error(StatusCode::BAD_REQUEST, "bad_request"),
    };
    let body = match validate_delegation_body(&val) {
        Ok(b) => b,
        Err(DelegationBodyError::BadTarget | DelegationBodyError::EmptyPrompt) => {
            return coded_error(StatusCode::BAD_REQUEST, "bad_request");
        }
        Err(DelegationBodyError::PromptTooLong) => {
            return coded_error(StatusCode::BAD_REQUEST, "delegation_prompt_too_long");
        }
    };

    let conn = lock_db(&state);
    let now = now_rfc3339();
    match create_delegation_checked(&conn, &task_id, &body.to_bot_id, &body.prompt, &now) {
        Ok(CreateOutcome::Created(d)) => (StatusCode::CREATED, Json(d)).into_response(),
        Ok(CreateOutcome::Refused(refusal)) => {
            let status = StatusCode::from_u16(refusal.status()).unwrap_or(StatusCode::CONFLICT);
            coded_error(status, refusal.code())
        }
        Ok(CreateOutcome::ParentMissing) => {
            error_response(StatusCode::NOT_FOUND, host_text::TASK_NOT_FOUND)
        }
        Err(err) => db_error(err),
    }
}

/// `GET /api/tasks/{id}/delegations`
///
/// Order: 401 -> 404 `task_not_found` -> 200 `Delegations`.
pub(crate) async fn list_delegations(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(task_id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    let parent = match load_parent_task(&conn, &task_id) {
        Ok(Some(p)) => p,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, host_text::TASK_NOT_FOUND),
        Err(err) => return db_error(err),
    };
    match groups::user_can_see_group(&conn, &parent.group_id, &user) {
        Ok(Some(true)) => {}
        Ok(_) => return error_response(StatusCode::NOT_FOUND, host_text::TASK_NOT_FOUND),
        Err(err) => return db_error(err),
    }

    let result = (|| -> rusqlite::Result<Vec<Delegation>> {
        let mut stmt = conn.prepare(
            "SELECT d.id, d.parent_task_id, d.from_bot_id, d.to_bot_id, d.task_id,
                    t.state, d.brief, d.depth, d.created_at, d.updated_at
             FROM delegations d
             JOIN tasks t ON t.id = d.task_id
             WHERE d.parent_task_id = ?1
             ORDER BY d.created_at ASC, d.rowid ASC",
        )?;
        let rows = stmt.query_map([&task_id], |r| {
            let state_str: String = r.get(5)?;
            let depth_i64: i64 = r.get(7)?;
            Ok(Delegation {
                id: r.get(0)?,
                parent_task_id: r.get(1)?,
                from_bot_id: r.get(2)?,
                to_bot_id: r.get(3)?,
                task_id: r.get(4)?,
                state: parse_task_state(&state_str),
                brief: r.get(6)?,
                depth: u32::try_from(depth_i64).unwrap_or(1),
                created_at: r.get(8)?,
                updated_at: r.get(9)?,
            })
        })?;
        rows.collect()
    })();

    match result {
        Ok(delegations) => (StatusCode::OK, Json(Delegations { delegations })).into_response(),
        Err(err) => db_error(err),
    }
}

enum TargetResolve {
    Found(String),
    NotFound,
    Ambiguous,
}

fn resolve_directive_target(
    conn: &Connection,
    group_id: &str,
    to: &str,
) -> rusqlite::Result<TargetResolve> {
    // Id match wins.
    let by_id: Option<String> = conn
        .query_row(
            "SELECT b.id
             FROM bots b
             JOIN memberships m ON m.bot_id = b.id
             WHERE m.group_id = ?1 AND b.id = ?2 AND b.deleted_at IS NULL",
            params![group_id, to],
            |r| r.get(0),
        )
        .optional()?;
    if let Some(id) = by_id {
        return Ok(TargetResolve::Found(id));
    }

    // Otherwise exact name match among current non-deleted members.
    let mut stmt = conn.prepare(
        "SELECT b.id
         FROM bots b
         JOIN memberships m ON m.bot_id = b.id
         WHERE m.group_id = ?1 AND b.name = ?2 AND b.deleted_at IS NULL",
    )?;
    let matches: Vec<String> = stmt
        .query_map(params![group_id, to], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    match matches.as_slice() {
        [] => Ok(TargetResolve::NotFound),
        [one] => Ok(TargetResolve::Found(one.clone())),
        _ => Ok(TargetResolve::Ambiguous),
    }
}

fn emit_ignored_log(logs: &mut Vec<String>, task_id: &str, reason: &'static str) {
    let line = ignored_delegation_log(task_id, reason);
    eprintln!("{line}");
    logs.push(line);
}

/// Processes `robroz-delegate:` directives in A's final delivered reply.
///
/// Must be called ONLY when A's task stayed `done` after
/// `follow_ups::continue_after_done`, has no failure, and is not silent.
/// Returns the ignored-directive log lines emitted (each also written to stderr).
pub(crate) fn process_directives(
    conn: &Connection,
    task_id: &str,
    final_output: &str,
    now: &str,
) -> rusqlite::Result<Vec<String>> {
    let mut logs = Vec::new();
    let has_failure: bool = conn
        .query_row(
            "SELECT failure IS NOT NULL FROM tasks WHERE id = ?1",
            [task_id],
            |r| r.get(0),
        )
        .optional()?
        .unwrap_or(true);
    if has_failure {
        return Ok(logs);
    }
    let Some(parent) = load_parent_task(conn, task_id)? else {
        return Ok(logs);
    };
    let external = load_tool_outputs(conn, task_id)?;
    let parsed =
        parse_delegation_directives_with_sources(final_output, external.iter().map(String::as_str));
    for item in parsed {
        let directive = match item {
            Ok(d) => d,
            Err(reason) => {
                emit_ignored_log(&mut logs, task_id, reason);
                continue;
            }
        };
        let to_bot_id = match resolve_directive_target(conn, &parent.group_id, &directive.to)? {
            TargetResolve::Found(id) => id,
            TargetResolve::NotFound => {
                emit_ignored_log(&mut logs, task_id, "bro_not_found");
                continue;
            }
            TargetResolve::Ambiguous => {
                emit_ignored_log(&mut logs, task_id, DELEGATE_AMBIGUOUS_NAME);
                continue;
            }
        };
        match create_delegation_checked(conn, task_id, &to_bot_id, &directive.prompt, now)? {
            CreateOutcome::Created(_) => {}
            CreateOutcome::Refused(refusal) => {
                emit_ignored_log(&mut logs, task_id, refusal.code());
            }
            CreateOutcome::ParentMissing => break,
        }
    }
    Ok(logs)
}

/// If `child_task_id` is a delegation child task, append its final reply to its
/// parent task as a follow-up when the parent is `queued`, `running`, or
/// `blocked`. If the parent is already `done`, do nothing.
pub(crate) fn deliver_result_to_parent(
    conn: &Connection,
    child_task_id: &str,
    final_output: &str,
    now: &str,
) -> rusqlite::Result<()> {
    let row: Option<(String, String)> = conn
        .query_row(
            "SELECT d.parent_task_id, t.state
             FROM delegations d
             JOIN tasks t ON t.id = d.parent_task_id
             WHERE d.task_id = ?1",
            [child_task_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((parent_task_id, parent_state)) = row else {
        return Ok(());
    };
    if !matches!(parent_state.as_str(), "queued" | "running" | "blocked") {
        return Ok(());
    }
    let body = crate::turns::quote(final_output);
    if body.is_empty() {
        return Ok(());
    }
    crate::follow_ups::attach(
        conn,
        &parent_task_id,
        &format!("delegation:{child_task_id}"),
        &body,
        now,
    )
}

/// Builds `DelegationEvent` JSON items for `GET /api/groups/{id}/events` and
/// group SSE streams. Never called by `group_cards_with_threads` or thread
/// endpoints.
pub(crate) fn group_delegation_events(
    conn: &Connection,
    group_id: &str,
    which: Cards<'_>,
) -> rusqlite::Result<Vec<(String, String, Value)>> {
    if let Cards::Only(ids) = which {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
    }
    let (sql, since_param): (&str, Option<&str>) = match which {
        Cards::Since(since) => (
            "SELECT d.id, d.parent_task_id, d.from_bot_id, d.to_bot_id, d.task_id,
                    t.state, d.brief, d.updated_at
             FROM delegations d
             JOIN tasks t ON t.id = d.task_id
             WHERE d.group_id = ?1 AND d.updated_at > ?2
             ORDER BY d.updated_at ASC, d.id ASC",
            Some(since),
        ),
        Cards::All | Cards::Only(_) => (
            "SELECT d.id, d.parent_task_id, d.from_bot_id, d.to_bot_id, d.task_id,
                    t.state, d.brief, d.updated_at
             FROM delegations d
             JOIN tasks t ON t.id = d.task_id
             WHERE d.group_id = ?1
             ORDER BY d.updated_at ASC, d.id ASC",
            None,
        ),
    };
    let mut stmt = conn.prepare(sql)?;
    let map_row = |r: &rusqlite::Row<'_>| -> rusqlite::Result<(String, String, Value)> {
        let id: String = r.get(0)?;
        let parent_task_id: String = r.get(1)?;
        let from_bot_id: String = r.get(2)?;
        let to_bot_id: String = r.get(3)?;
        let task_id: String = r.get(4)?;
        let state_str: String = r.get(5)?;
        let brief: String = r.get(6)?;
        let updated_at: String = r.get(7)?;
        let ev = DelegationEvent::Delegation {
            id: id.clone(),
            parent_task_id,
            from_bot_id,
            to_bot_id,
            task_id,
            state: parse_task_state(&state_str),
            brief,
        };
        let value = serde_json::to_value(&ev).expect("delegation event serialises");
        Ok((updated_at, id, value))
    };
    let rows: Vec<(String, String, Value)> = match since_param {
        Some(since) => stmt
            .query_map(params![group_id, since], map_row)?
            .collect::<rusqlite::Result<_>>()?,
        None => stmt
            .query_map([group_id], map_row)?
            .collect::<rusqlite::Result<_>>()?,
    };
    match which {
        Cards::Only(ids) => Ok(rows
            .into_iter()
            .filter(|(_, id, _)| ids.contains(id))
            .collect()),
        Cards::All | Cards::Since(_) => Ok(rows),
    }
}
