//! Recorded task steps and saving them as reusable skills (#231).
//!
//! While a task runs, the host records each real action the bro took (tool
//! calls, page opens, mutating commands, file writes) as a [`RecordedStep`],
//! stripping secrets from arguments, URLs, and command lines before storage.
//!
//! - `GET  /api/tasks/{id}/steps`  returns [`TaskSteps`] (404 `task_not_found`)
//! - `POST /api/tasks/{id}/skill`  saves selected steps as a `kept` [`Skill`]
//!   with `sourceTaskId` and `steps` set, and `instruction` formatted by
//!   [`Skill::instruction_from_steps`].

use std::collections::HashSet;

use axum::extract::rejection::JsonRejection;
use axum::extract::{Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use robroz_contract::error_codes;
use robroz_contract::v03::{
    RecordedStep, RecordedStepKind, SaveSkillFromSteps, TaskSteps, RECORDED_STEPS_PER_TASK_MAX,
    STEP_DETAIL_MAX, STEP_TITLE_MAX,
};
use robroz_contract::{MemoryScope, MemorySource, MemoryStatus, Skill};
use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;
use serde_json::{Map, Value};
use url::Url;

use crate::extract::Json;
use crate::{db_error, error_response, lock_db, new_id, now_rfc3339, AppState};

pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS task_steps (
        task_id TEXT NOT NULL,
        seq INTEGER NOT NULL,
        kind TEXT NOT NULL,
        title TEXT NOT NULL,
        detail TEXT,
        tool TEXT,
        ok INTEGER NOT NULL,
        at TEXT NOT NULL,
        PRIMARY KEY (task_id, seq)
    );
    CREATE TABLE IF NOT EXISTS task_step_meta (
        task_id TEXT PRIMARY KEY,
        truncated INTEGER NOT NULL DEFAULT 0
    );
";

/// Unstamped step descriptor returned by a tool before execution finishes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StepDraft {
    pub kind: RecordedStepKind,
    pub title: String,
    pub detail: Option<String>,
    pub tool: Option<String>,
}

/// One completed step ready to persist for a task.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewStep {
    pub kind: RecordedStepKind,
    pub title: String,
    pub detail: Option<String>,
    pub tool: Option<String>,
    pub ok: bool,
    pub at: String,
}

#[derive(Serialize)]
struct CodedError {
    error: String,
    code: String,
}

fn coded_error(status: StatusCode, message: &str, code: &str) -> Response {
    (
        status,
        Json(CodedError {
            error: message.to_string(),
            code: code.to_string(),
        }),
    )
        .into_response()
}

fn kind_as_str(kind: RecordedStepKind) -> Option<&'static str> {
    match kind {
        RecordedStepKind::Tool => Some("tool"),
        RecordedStepKind::Command => Some("command"),
        RecordedStepKind::FileWrite => Some("file_write"),
        RecordedStepKind::PageOpen => Some("page_open"),
        RecordedStepKind::Unknown => None,
    }
}

fn parse_kind(raw: &str) -> RecordedStepKind {
    match raw {
        "tool" => RecordedStepKind::Tool,
        "command" => RecordedStepKind::Command,
        "file_write" => RecordedStepKind::FileWrite,
        "page_open" => RecordedStepKind::PageOpen,
        _ => RecordedStepKind::Unknown,
    }
}

/// Collapse whitespace/newlines and clip to `max` Unicode scalar values.
pub(crate) fn clip_chars(raw: &str, max: usize) -> String {
    let single_line = raw.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.chars().count() <= max {
        return single_line;
    }
    if max == 0 {
        return String::new();
    }
    let keep = max.saturating_sub(1);
    let mut out: String = single_line.chars().take(keep).collect();
    out.push('…');
    out
}

fn is_secret_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "token"
            | "secret"
            | "password"
            | "passwd"
            | "pwd"
            | "api_key"
            | "apikey"
            | "access_key"
            | "secret_key"
            | "private_key"
            | "auth"
            | "authorization"
            | "cookie"
            | "cookies"
            | "header"
            | "headers"
            | "env"
            | "environment"
            | "credential"
            | "credentials"
            | "bearer"
            | "session"
            | "sig"
            | "signature"
            | "access_token"
            | "refresh_token"
    ) || lower.contains("token")
        || lower.contains("secret")
        || lower.contains("password")
        || lower.contains("passwd")
        || lower.contains("apikey")
        || lower.contains("api_key")
        || lower.contains("private_key")
        || lower.contains("credential")
        || lower.contains("authorization")
        || lower.contains("cookie")
}

/// Redact secret query parameters and userinfo from a URL before storing it.
pub(crate) fn sanitize_url(raw: &str) -> String {
    let trimmed = raw.trim();
    let Ok(mut url) = Url::parse(trimmed) else {
        return sanitize_text(trimmed);
    };
    let _ = url.set_username("");
    let _ = url.set_password(None);
    if url.query().is_some() {
        let pairs: Vec<(String, String)> = url
            .query_pairs()
            .filter(|(k, _)| !is_secret_key(k))
            .map(|(k, v)| (k.into_owned(), v.into_owned()))
            .collect();
        if pairs.is_empty() {
            url.set_query(None);
        } else {
            let mut ser = url.query_pairs_mut();
            ser.clear();
            for (k, v) in pairs {
                ser.append_pair(&k, &v);
            }
        }
    }
    clip_chars(url.as_str(), STEP_DETAIL_MAX)
}

fn looks_like_secret_token(word: &str) -> bool {
    let cleaned = word.trim_matches(|c: char| matches!(c, '"' | '\'' | ',' | ';' | ')' | '('));
    const PREFIXES: &[&str] = &[
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "github_pat_",
        "sk-",
        "xoxb-",
        "xoxp-",
        "xoxa-",
        "AIza",
    ];
    PREFIXES
        .iter()
        .any(|p| cleaned.starts_with(p) && cleaned.len() > p.len() + 4)
}

/// Drop environment secret assignments, auth headers, and token literals.
pub(crate) fn sanitize_text(raw: &str) -> String {
    let mut out = Vec::new();
    let words: Vec<&str> = raw.split_whitespace().collect();
    let mut i = 0;
    while i < words.len() {
        let word = words[i];
        let lower = word.to_ascii_lowercase();
        // Drop "Authorization: ..." or "-H Authorization:..."
        if lower == "bearer" || lower == "basic" {
            out.push(word.to_string());
            if i + 1 < words.len() {
                i += 2;
                continue;
            }
        }
        if lower.starts_with("authorization:") || lower.starts_with("x-api-key:") {
            // Skip the header token and its immediate value (including "Bearer <tok>").
            i += 1;
            if i < words.len()
                && matches!(words[i].to_ascii_lowercase().as_str(), "bearer" | "basic")
            {
                i += 2;
            } else if i < words.len() && !words[i].starts_with('-') {
                i += 1;
            }
            continue;
        }
        // Drop KEY=value where KEY looks sensitive (env vars or flags like --token=xxx).
        if let Some((lhs, _rhs)) = word.split_once('=') {
            let key = lhs.trim_start_matches('-');
            if is_secret_key(key) {
                i += 1;
                continue;
            }
        }
        // Drop "--token <val>" / "--api-key <val>" pairs.
        if word.starts_with("--") && is_secret_key(word.trim_start_matches('-')) {
            i += 2;
            continue;
        }
        if looks_like_secret_token(word) {
            i += 1;
            continue;
        }
        out.push(word.to_string());
        i += 1;
    }
    clip_chars(&out.join(" "), STEP_DETAIL_MAX)
}

fn sanitize_json_value(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut clean = Map::new();
            for (k, v) in map {
                if is_secret_key(k) {
                    continue;
                }
                clean.insert(k.clone(), sanitize_json_value(v));
            }
            Value::Object(clean)
        }
        Value::Array(items) => Value::Array(items.iter().map(sanitize_json_value).collect()),
        Value::String(s) => {
            if s.starts_with("http://") || s.starts_with("https://") {
                Value::String(sanitize_url(s))
            } else {
                Value::String(sanitize_text(s))
            }
        }
        other => other.clone(),
    }
}

/// Compact, secret-free JSON summary of tool arguments for [`RecordedStep::detail`].
pub(crate) fn sanitize_args(args: &Value) -> Option<String> {
    let cleaned = sanitize_json_value(args);
    match &cleaned {
        Value::Null => None,
        Value::Object(map) if map.is_empty() => None,
        other => {
            let s = clip_chars(&other.to_string(), STEP_DETAIL_MAX);
            if s.is_empty() {
                None
            } else {
                Some(s)
            }
        }
    }
}

/// Whether a shell command likely mutates state (read-only commands are not recorded).
#[allow(dead_code)]
pub(crate) fn is_mutating_command(command: &str) -> bool {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Redirections write files.
    if trimmed.contains('>') {
        return true;
    }
    let mut parts = trimmed.split_whitespace();
    let Some(first) = parts.next() else {
        return false;
    };
    let bin = first.rsplit('/').next().unwrap_or(first);
    const READ_ONLY: &[&str] = &[
        "ls", "cat", "head", "tail", "pwd", "echo", "printf", "which", "whoami", "id", "env",
        "printenv", "date", "uname", "ps", "df", "du", "free", "stat", "file", "wc", "grep", "rg",
        "find", "fd", "tree", "less", "more", "true", "false",
    ];
    if READ_ONLY.contains(&bin) {
        return false;
    }
    if bin == "git" {
        if let Some(sub) = parts.next() {
            if matches!(sub, "status" | "log" | "diff" | "show" | "rev-parse") {
                return false;
            }
            if sub == "branch"
                && !parts.any(|a| matches!(a, "-d" | "-D" | "-m" | "-M" | "-c" | "-C"))
            {
                return false;
            }
        }
    }
    true
}

/// Persist one recorded step for `task_id`.
///
/// Returns `Ok(true)` when stored, `Ok(false)` when dropped because the task
/// already reached [`RECORDED_STEPS_PER_TASK_MAX`] (in which case
/// `task_step_meta.truncated` is set to 1) or when `step.kind` is `Unknown`.
pub fn record(conn: &Connection, task_id: &str, step: &NewStep) -> rusqlite::Result<bool> {
    let Some(kind) = kind_as_str(step.kind) else {
        return Ok(false);
    };
    let max_seq: u32 = conn.query_row(
        "SELECT COALESCE(MAX(seq), 0) FROM task_steps WHERE task_id = ?1",
        [task_id],
        |row| row.get(0),
    )?;
    if max_seq as usize >= RECORDED_STEPS_PER_TASK_MAX {
        conn.execute(
            "INSERT INTO task_step_meta (task_id, truncated) VALUES (?1, 1)
             ON CONFLICT(task_id) DO UPDATE SET truncated = 1",
            [task_id],
        )?;
        return Ok(false);
    }
    let next_seq = max_seq + 1;
    let title = clip_chars(&step.title, STEP_TITLE_MAX);
    let title = if title.is_empty() {
        kind.to_string()
    } else {
        title
    };
    let detail = step
        .detail
        .as_deref()
        .map(|d| match step.kind {
            RecordedStepKind::PageOpen => sanitize_url(d),
            _ => sanitize_text(d),
        })
        .filter(|d| !d.is_empty());
    let tool = step
        .tool
        .as_deref()
        .map(|t| clip_chars(t, STEP_TITLE_MAX))
        .filter(|t| !t.is_empty());
    conn.execute(
        "INSERT INTO task_steps (task_id, seq, kind, title, detail, tool, ok, at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        params![
            task_id,
            next_seq,
            kind,
            title,
            detail,
            tool,
            i64::from(step.ok),
            step.at,
        ],
    )?;
    Ok(true)
}

/// Load a task's recorded steps, or `None` when the task does not exist.
pub(crate) fn load_for_task(
    conn: &Connection,
    task_id: &str,
) -> rusqlite::Result<Option<TaskSteps>> {
    let bot_id: Option<String> = conn
        .query_row(
            "SELECT assignee_bot_id FROM tasks WHERE id = ?1",
            [task_id],
            |row| row.get(0),
        )
        .optional()?;
    let Some(bot_id) = bot_id else {
        return Ok(None);
    };
    let truncated: bool = conn
        .query_row(
            "SELECT truncated FROM task_step_meta WHERE task_id = ?1",
            [task_id],
            |row| Ok(row.get::<_, i64>(0)? != 0),
        )
        .optional()?
        .unwrap_or(false);
    let mut stmt = conn.prepare(
        "SELECT seq, kind, title, detail, tool, ok, at
         FROM task_steps
         WHERE task_id = ?1
         ORDER BY seq ASC",
    )?;
    let steps = stmt
        .query_map([task_id], |row| {
            let kind_raw: String = row.get(1)?;
            Ok(RecordedStep {
                seq: row.get(0)?,
                kind: parse_kind(&kind_raw),
                title: row.get(2)?,
                detail: row.get(3)?,
                tool: row.get(4)?,
                ok: row.get::<_, i64>(5)? != 0,
                at: row.get(6)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    Ok(Some(TaskSteps {
        task_id: task_id.to_string(),
        bot_id,
        steps,
        truncated,
    }))
}

pub(crate) async fn get_task_steps(
    State(state): State<AppState>,
    AxumPath(task_id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    let result = load_for_task(&conn, &task_id);
    drop(conn);
    match result {
        Ok(Some(body)) => (StatusCode::OK, Json(body)).into_response(),
        Ok(None) => error_response(
            StatusCode::NOT_FOUND,
            robroz_contract::host_text::TASK_NOT_FOUND,
        ),
        Err(err) => db_error(err),
    }
}

fn select_steps(
    all_steps: &[RecordedStep],
    seqs: Option<&[u32]>,
) -> Result<Vec<RecordedStep>, (StatusCode, &'static str, &'static str)> {
    match seqs {
        None => {
            let kept: Vec<RecordedStep> = all_steps.iter().filter(|s| s.ok).cloned().collect();
            if kept.is_empty() {
                return Err((
                    StatusCode::CONFLICT,
                    "任务没有可保存的成功步骤",
                    error_codes::v03::NO_RECORDED_STEPS,
                ));
            }
            Ok(kept)
        }
        Some(picked) => {
            if picked.is_empty() {
                return Err((
                    StatusCode::BAD_REQUEST,
                    "至少选择一步",
                    error_codes::v03::BAD_STEP_SELECTION,
                ));
            }
            if all_steps.is_empty() {
                return Err((
                    StatusCode::CONFLICT,
                    "任务没有可保存的步骤",
                    error_codes::v03::NO_RECORDED_STEPS,
                ));
            }
            let mut seen = HashSet::with_capacity(picked.len());
            for &seq in picked {
                if !seen.insert(seq) || !all_steps.iter().any(|s| s.seq == seq) {
                    return Err((
                        StatusCode::BAD_REQUEST,
                        "步骤序号无效或重复",
                        error_codes::v03::BAD_STEP_SELECTION,
                    ));
                }
            }
            let kept = all_steps
                .iter()
                .filter(|s| seen.contains(&s.seq))
                .cloned()
                .collect();
            Ok(kept)
        }
    }
}

pub(crate) async fn save_task_skill(
    State(state): State<AppState>,
    AxumPath(task_id): AxumPath<String>,
    body: Result<axum::Json<SaveSkillFromSteps>, JsonRejection>,
) -> Response {
    let axum::Json(body) = match body {
        Ok(body) => body,
        Err(_) => {
            return error_response(
                StatusCode::BAD_REQUEST,
                robroz_contract::host_text::BAD_REQUEST_FORMAT,
            );
        }
    };
    let slug = match crate::skills::clean_slug(&body.slug) {
        Ok(slug) => slug,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, msg),
    };
    let title = match crate::skills::clean_title(&body.title) {
        Ok(title) => title,
        Err(msg) => return error_response(StatusCode::BAD_REQUEST, msg),
    };

    let conn = lock_db(&state);
    let result: rusqlite::Result<Result<Skill, Response>> = (|| {
        let Some(task_steps) = load_for_task(&conn, &task_id)? else {
            return Ok(Err(error_response(
                StatusCode::NOT_FOUND,
                robroz_contract::host_text::TASK_NOT_FOUND,
            )));
        };
        let scope = match body.scope.as_deref() {
            Some(raw) => {
                match crate::memories::checked_scope(&conn, raw, crate::memories::ScopeFor::Skill)?
                {
                    Ok(scope) => scope,
                    Err(msg) => return Ok(Err(error_response(StatusCode::BAD_REQUEST, msg))),
                }
            }
            None => MemoryScope::for_bot(&task_steps.bot_id).to_string(),
        };
        let selected = match select_steps(&task_steps.steps, body.seqs.as_deref()) {
            Ok(steps) => steps,
            Err((status, msg, code)) => return Ok(Err(coded_error(status, msg, code))),
        };
        let instruction = Skill::instruction_from_steps(body.note.as_deref(), &selected);
        let steps_json = serde_json::to_string(&selected).expect("steps serialize");
        let id = new_id();
        let now = now_rfc3339();
        match conn.execute(
            "INSERT INTO skills (
                id, scope, slug, title, instruction, source, status,
                created_at, updated_at, source_task_id, steps_json
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8, ?9, ?10)",
            params![
                id,
                scope,
                slug,
                title,
                instruction,
                MemorySource::User.as_str(),
                MemoryStatus::Kept.as_str(),
                now,
                task_id,
                steps_json,
            ],
        ) {
            Ok(_) => {}
            Err(err)
                if matches!(
                    err.sqlite_error_code(),
                    Some(rusqlite::ErrorCode::ConstraintViolation)
                ) =>
            {
                return Ok(Err(error_response(
                    StatusCode::CONFLICT,
                    robroz_contract::host_text::SLUG_TAKEN,
                )));
            }
            Err(err) => return Err(err),
        }
        let skill = crate::skills::load_by_id(&conn, &id)?.expect("just inserted");
        Ok(Ok(skill))
    })();
    drop(conn);
    match result {
        Ok(Ok(skill)) => (StatusCode::CREATED, Json(skill)).into_response(),
        Ok(Err(resp)) => resp,
        Err(err) => db_error(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn sanitize_url_strips_userinfo_and_secret_query_params() {
        let cleaned = sanitize_url(
            "https://alice:hunter2@example.com/api/v1?page=2&api_key=sk_live_123&token=abc&q=rust",
        );
        assert_eq!(cleaned, "https://example.com/api/v1?page=2&q=rust");
    }

    #[test]
    fn sanitize_text_drops_env_secrets_and_tokens() {
        let cleaned = sanitize_text(
            "API_KEY=supersecret curl -H Authorization: Bearer sk-1234567890abcdef https://example.com",
        );
        assert!(!cleaned.contains("supersecret"), "{cleaned}");
        assert!(!cleaned.contains("sk-1234567890abcdef"), "{cleaned}");
        assert!(cleaned.contains("https://example.com"), "{cleaned}");
    }

    #[test]
    fn sanitize_args_drops_secret_keys_recursively() {
        let cleaned = sanitize_args(&json!({
            "repo": "PandaQuQ/robroz",
            "token": "ghp_1234567890abcdef",
            "headers": {"Authorization": "Bearer secret"},
            "nested": {"path": "docs/api.md", "api_key": "nope"}
        }))
        .unwrap();
        assert!(!cleaned.contains("ghp_"), "{cleaned}");
        assert!(!cleaned.contains("secret"), "{cleaned}");
        assert!(!cleaned.contains("nope"), "{cleaned}");
        assert!(cleaned.contains("PandaQuQ/robroz"), "{cleaned}");
        assert!(cleaned.contains("docs/api.md"), "{cleaned}");
    }

    #[test]
    fn read_only_commands_are_not_mutating() {
        assert!(!is_mutating_command("ls -la"));
        assert!(!is_mutating_command("git status"));
        assert!(!is_mutating_command("git branch"));
        assert!(is_mutating_command("git branch -D old"));
        assert!(is_mutating_command("echo hi > out.txt"));
        assert!(is_mutating_command("cargo test"));
    }

    #[test]
    fn record_caps_at_max_and_sets_truncated() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE tasks (id TEXT PRIMARY KEY, assignee_bot_id TEXT NOT NULL);
             INSERT INTO tasks (id, assignee_bot_id) VALUES ('t1', 'bot-1');",
        )
        .unwrap();
        conn.execute_batch(SCHEMA).unwrap();
        for i in 0..RECORDED_STEPS_PER_TASK_MAX {
            let kept = record(
                &conn,
                "t1",
                &NewStep {
                    kind: RecordedStepKind::Tool,
                    title: format!("step {i}"),
                    detail: None,
                    tool: Some("srv/tool".into()),
                    ok: true,
                    at: "2026-12-24T15:00:00.000Z".into(),
                },
            )
            .unwrap();
            assert!(kept);
        }
        let before = load_for_task(&conn, "t1").unwrap().unwrap();
        assert_eq!(before.steps.len(), RECORDED_STEPS_PER_TASK_MAX);
        assert!(!before.truncated);

        let extra = record(
            &conn,
            "t1",
            &NewStep {
                kind: RecordedStepKind::Tool,
                title: "overflow".into(),
                detail: None,
                tool: None,
                ok: true,
                at: "2026-12-24T15:01:00.000Z".into(),
            },
        )
        .unwrap();
        assert!(!extra);
        let after = load_for_task(&conn, "t1").unwrap().unwrap();
        assert_eq!(after.steps.len(), RECORDED_STEPS_PER_TASK_MAX);
        assert!(after.truncated);
    }
}
