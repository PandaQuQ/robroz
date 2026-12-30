//! Context inspection and on-demand compaction for a bro in a group (#229).
//!
//! `GET  /api/groups/{id}/bros/{botId}/context` returns a [`ContextReport`]
//! with per-slice token counts (names and sizes only, never message or memory
//! contents).
//!
//! `POST /api/groups/{id}/bros/{botId}/compact` folds the bro's uncompacted
//! group history into a single persisted summary in `bro_context_compactions`
//! so future turns carry the shorter summary instead of full older turns.
//! Returns `409 Conflict` with `code: "bro_busy"` if the bro currently has a
//! `queued` or `running` task in that group.

use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Json;
use robroz_contract::{
    error_codes, host_text, CodedError, CompactResult, CompactSkipped, ContextPart,
    ContextPartKind, ContextReport,
};
use rusqlite::{params, Connection, OptionalExtension};

use crate::{db_error, error_response, group_exists, lock_db, now_rfc3339, AppState};

pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS bro_context_compactions (
    group_id TEXT NOT NULL,
    bot_id TEXT NOT NULL,
    summary TEXT NOT NULL,
    covered_through_created_at TEXT NOT NULL,
    covered_through_id TEXT NOT NULL,
    compacted_at TEXT NOT NULL,
    PRIMARY KEY (group_id, bot_id)
);
";

const BRO_BUSY_MESSAGE: &str = "这个 Bot 正在处理任务，请等它完成后再压缩上下文";

/// Maximum character budget for a compacted summary so long histories shrink
/// reliably while keeping recent facts legible.
const MAX_SUMMARY_CHARS: usize = 600;
const MAX_SUMMARY_ITEMS: usize = 8;
const MAX_ITEM_SNIPPET_CHARS: usize = 80;

#[derive(Debug, Clone)]
struct StoredCompaction {
    summary: String,
    covered_through_created_at: String,
    covered_through_id: String,
}

#[derive(Debug, Clone)]
struct HistoryItem {
    id: String,
    created_at: String,
    text: String,
}

/// Deterministic, UTF-8/CJK-aware token estimate (used with `estimated: true`).
///
/// ASCII text averages ~4 bytes per BPE token; non-ASCII characters (CJK,
/// emoji, accented scripts) average ~1 token per scalar value.
pub(crate) fn estimate_tokens(text: &str) -> u64 {
    if text.is_empty() {
        return 0;
    }
    let mut ascii_bytes: u64 = 0;
    let mut non_ascii_chars: u64 = 0;
    for ch in text.chars() {
        if ch.is_ascii() {
            ascii_bytes += 1;
        } else {
            non_ascii_chars += 1;
        }
    }
    let est = ascii_bytes.div_ceil(4) + non_ascii_chars;
    est.max(1)
}

/// Best-effort context window size for well-known model prefixes.
/// Returns `None` when the configured model is unset or unrecognized.
pub(crate) fn model_window_tokens(model: &str) -> Option<u64> {
    let m = model.trim().to_ascii_lowercase();
    if m.is_empty() {
        return None;
    }
    if m.starts_with("claude-") {
        Some(200_000)
    } else if m.starts_with("gemini-1.5") || m.starts_with("gemini-2") || m.starts_with("gemini-3")
    {
        Some(1_000_000)
    } else if m.starts_with("grok-") {
        Some(131_072)
    } else if m.starts_with("gpt-4o")
        || m.starts_with("gpt-4-turbo")
        || m.starts_with("gpt-4.1")
        || m.starts_with("gpt-5")
        || m.starts_with("o1")
        || m.starts_with("o3")
        || m.starts_with("o4")
        || m.starts_with("deepseek-")
    {
        Some(128_000)
    } else {
        None
    }
}

fn bot_in_group(conn: &Connection, group_id: &str, bot_id: &str) -> rusqlite::Result<bool> {
    let n: i64 = conn.query_row(
        "SELECT COUNT(*) FROM memberships WHERE group_id = ?1 AND bot_id = ?2",
        params![group_id, bot_id],
        |row| row.get(0),
    )?;
    Ok(n > 0)
}

fn bro_is_busy(conn: &Connection, group_id: &str, bot_id: &str) -> rusqlite::Result<bool> {
    let busy: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM tasks
             WHERE group_id = ?1 AND assignee_bot_id = ?2 AND state IN ('queued', 'running')
             LIMIT 1",
            params![group_id, bot_id],
            |row| row.get(0),
        )
        .optional()?;
    Ok(busy.is_some())
}

fn load_compaction(
    conn: &Connection,
    group_id: &str,
    bot_id: &str,
) -> rusqlite::Result<Option<StoredCompaction>> {
    conn.query_row(
        "SELECT summary, covered_through_created_at, covered_through_id
         FROM bro_context_compactions
         WHERE group_id = ?1 AND bot_id = ?2",
        params![group_id, bot_id],
        |row| {
            Ok(StoredCompaction {
                summary: row.get(0)?,
                covered_through_created_at: row.get(1)?,
                covered_through_id: row.get(2)?,
            })
        },
    )
    .optional()
}

/// Optional prompt section injected into `system_extra` when a bro has a
/// compacted summary in this group.
pub(crate) fn summary_prompt_section(
    conn: &Connection,
    group_id: &str,
    bot_id: &str,
) -> rusqlite::Result<Option<String>> {
    let Some(compaction) = load_compaction(conn, group_id, bot_id)? else {
        return Ok(None);
    };
    let trimmed = compaction.summary.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    Ok(Some(format!(
        "Earlier conversation summary (compacted):\n{trimmed}"
    )))
}

/// Load uncompacted history items (group messages and this bro's deliveries)
/// strictly after the compaction watermark, ordered chronologically.
fn load_uncompacted_history(
    conn: &Connection,
    group_id: &str,
    bot_id: &str,
    compaction: Option<&StoredCompaction>,
) -> rusqlite::Result<Vec<HistoryItem>> {
    let mut items = Vec::new();
    let (wm_time, wm_id) = match compaction {
        Some(c) => (
            Some(c.covered_through_created_at.as_str()),
            Some(c.covered_through_id.as_str()),
        ),
        None => (None, None),
    };

    let mut msg_stmt = conn.prepare(
        "SELECT id, created_at, body
         FROM messages
         WHERE group_id = ?1
           AND (?2 IS NULL OR (created_at > ?2 OR (created_at = ?2 AND id > ?3)))
         ORDER BY created_at ASC, id ASC",
    )?;
    let msg_rows = msg_stmt.query_map(params![group_id, wm_time, wm_id], |row| {
        Ok(HistoryItem {
            id: row.get(0)?,
            created_at: row.get(1)?,
            text: row.get(2)?,
        })
    })?;
    for row in msg_rows {
        let item = row?;
        if !item.text.trim().is_empty() {
            items.push(item);
        }
    }

    let mut del_stmt = conn.prepare(
        "SELECT d.id, d.created_at, d.summary
         FROM deliveries d
         INNER JOIN tasks t ON t.id = d.task_id
         WHERE d.group_id = ?1 AND t.assignee_bot_id = ?2
           AND (?3 IS NULL OR (d.created_at > ?3 OR (d.created_at = ?3 AND d.id > ?4)))
         ORDER BY d.created_at ASC, d.id ASC",
    )?;
    let del_rows = del_stmt.query_map(params![group_id, bot_id, wm_time, wm_id], |row| {
        Ok(HistoryItem {
            id: row.get(0)?,
            created_at: row.get(1)?,
            text: row.get(2)?,
        })
    })?;
    for row in del_rows {
        let item = row?;
        if !item.text.trim().is_empty() {
            items.push(item);
        }
    }

    items.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
    Ok(items)
}

struct ContextSnapshot {
    parts: Vec<ContextPart>,
    used_tokens: u64,
    window_tokens: Option<u64>,
    compaction: Option<StoredCompaction>,
    history: Vec<HistoryItem>,
    summary_tokens: u64,
    history_tokens: u64,
}

fn build_snapshot(
    conn: &Connection,
    group_id: &str,
    bot_id: &str,
) -> rusqlite::Result<ContextSnapshot> {
    let mut parts = Vec::new();

    // 1. Base system prompt.
    let system_tokens = estimate_tokens(robroz_model::SYSTEM_PROMPT);
    if system_tokens > 0 {
        parts.push(ContextPart {
            kind: ContextPartKind::System,
            label: None,
            tokens: system_tokens,
        });
    }

    // 2. Kept memories for this bro + this conversation (aggregate size only, never content).
    let mut memories = crate::memories::conversation_kept(conn, group_id)?;
    memories.extend(crate::memories::kept_for(conn, bot_id)?);
    let memory_tokens: u64 = memories.iter().map(|m| estimate_tokens(&m.text)).sum();
    if memory_tokens > 0 {
        parts.push(ContextPart {
            kind: ContextPartKind::Memory,
            label: None,
            tokens: memory_tokens,
        });
    }

    // 3. Enabled skills for this bro in this group (slug label + size only).
    let skills = crate::skills::kept_for(conn, bot_id, group_id)?;
    for skill in &skills {
        let tokens = estimate_tokens(&skill.title) + estimate_tokens(&skill.instruction);
        if tokens > 0 {
            parts.push(ContextPart {
                kind: ContextPartKind::Skill,
                label: Some(skill.slug.clone()),
                tokens,
            });
        }
    }

    // 4. Compacted summary, if any.
    let compaction = load_compaction(conn, group_id, bot_id)?;
    let summary_tokens = compaction
        .as_ref()
        .map(|c| estimate_tokens(&c.summary))
        .unwrap_or(0);
    if summary_tokens > 0 {
        parts.push(ContextPart {
            kind: ContextPartKind::Summary,
            label: None,
            tokens: summary_tokens,
        });
    }

    // 5. Uncompacted history after the compaction watermark.
    let history = load_uncompacted_history(conn, group_id, bot_id, compaction.as_ref())?;
    let history_tokens: u64 = history.iter().map(|h| estimate_tokens(&h.text)).sum();
    if history_tokens > 0 {
        parts.push(ContextPart {
            kind: ContextPartKind::History,
            label: None,
            tokens: history_tokens,
        });
    }

    let used_tokens = parts.iter().map(|p| p.tokens).sum();
    let window_tokens = crate::model_settings::effective_config(conn)
        .ok()
        .and_then(|cfg| cfg.model)
        .and_then(|m| model_window_tokens(&m));

    Ok(ContextSnapshot {
        parts,
        used_tokens,
        window_tokens,
        compaction,
        history,
        summary_tokens,
        history_tokens,
    })
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let single_line: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let mut chars = single_line.chars();
    let collected: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{collected}…")
    } else {
        collected
    }
}

/// Deterministically fold an optional previous summary plus uncompacted
/// history items into a compact bullet summary bounded by `MAX_SUMMARY_CHARS`.
fn fold_summary(existing: Option<&str>, history: &[HistoryItem]) -> String {
    let mut lines: Vec<String> = Vec::new();
    if let Some(prev) = existing {
        for line in prev.lines() {
            let trimmed = line.trim();
            if !trimmed.is_empty() {
                lines.push(trimmed.to_string());
            }
        }
    }
    for item in history {
        let snippet = truncate_chars(&item.text, MAX_ITEM_SNIPPET_CHARS);
        if !snippet.is_empty() {
            lines.push(format!("- {snippet}"));
        }
    }
    if lines.len() > MAX_SUMMARY_ITEMS {
        let start = lines.len() - MAX_SUMMARY_ITEMS;
        lines = lines.split_off(start);
    }
    let joined = lines.join("\n");
    if joined.chars().count() <= MAX_SUMMARY_CHARS {
        joined
    } else {
        let mut out: String = joined
            .chars()
            .take(MAX_SUMMARY_CHARS.saturating_sub(1))
            .collect();
        out.push('…');
        out
    }
}

/// `GET /api/groups/{id}/bros/{botId}/context`
pub(crate) async fn get_context(
    State(state): State<AppState>,
    Path((group_id, bot_id)): Path<(String, String)>,
) -> Response {
    let conn = lock_db(&state);
    match group_exists(&conn, &group_id) {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::NOT_FOUND, host_text::GROUP_NOT_FOUND),
        Err(err) => return db_error(err),
    }
    match bot_in_group(&conn, &group_id, &bot_id) {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::NOT_FOUND, host_text::BOT_NOT_IN_GROUP),
        Err(err) => return db_error(err),
    }
    let snapshot = match build_snapshot(&conn, &group_id, &bot_id) {
        Ok(s) => s,
        Err(err) => return db_error(err),
    };
    Json(ContextReport {
        group_id,
        bot_id,
        used_tokens: snapshot.used_tokens,
        window_tokens: snapshot.window_tokens,
        estimated: true,
        parts: snapshot.parts,
        updated_at: now_rfc3339(),
    })
    .into_response()
}

/// `POST /api/groups/{id}/bros/{botId}/compact`
pub(crate) async fn compact_context(
    State(state): State<AppState>,
    Path((group_id, bot_id)): Path<(String, String)>,
) -> Response {
    let conn = lock_db(&state);
    match group_exists(&conn, &group_id) {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::NOT_FOUND, host_text::GROUP_NOT_FOUND),
        Err(err) => return db_error(err),
    }
    match bot_in_group(&conn, &group_id, &bot_id) {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::NOT_FOUND, host_text::BOT_NOT_IN_GROUP),
        Err(err) => return db_error(err),
    }
    match crate::bros::is_paused(&conn, &bot_id) {
        Ok(false) => {}
        Ok(true) => return error_response(StatusCode::CONFLICT, host_text::BRO_PAUSED),
        Err(err) => return db_error(err),
    }
    match bro_is_busy(&conn, &group_id, &bot_id) {
        Ok(false) => {}
        Ok(true) => {
            return (
                StatusCode::CONFLICT,
                Json(CodedError {
                    error: BRO_BUSY_MESSAGE.to_string(),
                    code: error_codes::v03::BRO_BUSY.to_string(),
                }),
            )
                .into_response();
        }
        Err(err) => return db_error(err),
    }

    let snapshot = match build_snapshot(&conn, &group_id, &bot_id) {
        Ok(s) => s,
        Err(err) => return db_error(err),
    };
    let tokens_before = snapshot.used_tokens;

    if snapshot.history.is_empty() && snapshot.compaction.is_none() {
        return Json(CompactResult {
            group_id,
            bot_id,
            compacted: false,
            tokens_before,
            tokens_after: tokens_before,
            estimated: true,
            skipped: Some(CompactSkipped::Empty),
            compacted_at: None,
        })
        .into_response();
    }

    if snapshot.history.is_empty() {
        return Json(CompactResult {
            group_id,
            bot_id,
            compacted: false,
            tokens_before,
            tokens_after: tokens_before,
            estimated: true,
            skipped: Some(CompactSkipped::AlreadyCompact),
            compacted_at: None,
        })
        .into_response();
    }

    let new_summary = fold_summary(
        snapshot.compaction.as_ref().map(|c| c.summary.as_str()),
        &snapshot.history,
    );
    let new_summary_tokens = estimate_tokens(&new_summary);
    let base_tokens = tokens_before
        .saturating_sub(snapshot.summary_tokens)
        .saturating_sub(snapshot.history_tokens);
    let tokens_after = base_tokens + new_summary_tokens;

    if tokens_after >= tokens_before {
        return Json(CompactResult {
            group_id,
            bot_id,
            compacted: false,
            tokens_before,
            tokens_after: tokens_before,
            estimated: true,
            skipped: Some(CompactSkipped::AlreadyCompact),
            compacted_at: None,
        })
        .into_response();
    }

    let last = snapshot
        .history
        .last()
        .expect("history checked non-empty above");
    let compacted_at = now_rfc3339();
    if let Err(err) = conn.execute(
        "INSERT INTO bro_context_compactions (
             group_id, bot_id, summary, covered_through_created_at, covered_through_id, compacted_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
         ON CONFLICT(group_id, bot_id) DO UPDATE SET
             summary = excluded.summary,
             covered_through_created_at = excluded.covered_through_created_at,
             covered_through_id = excluded.covered_through_id,
             compacted_at = excluded.compacted_at",
        params![
            group_id,
            bot_id,
            new_summary,
            last.created_at,
            last.id,
            compacted_at
        ],
    ) {
        return db_error(err);
    }

    Json(CompactResult {
        group_id,
        bot_id,
        compacted: true,
        tokens_before,
        tokens_after,
        estimated: true,
        skipped: None,
        compacted_at: Some(compacted_at),
    })
    .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn estimate_tokens_handles_ascii_cjk_and_empty() {
        assert_eq!(estimate_tokens(""), 0);
        assert_eq!(estimate_tokens("hi"), 1);
        assert_eq!(estimate_tokens("12345678"), 2);
        assert_eq!(estimate_tokens("你好世界"), 4);
    }

    #[test]
    fn model_window_tokens_maps_known_models() {
        assert_eq!(model_window_tokens("claude-sonnet-4-6"), Some(200_000));
        assert_eq!(model_window_tokens("gpt-4o"), Some(128_000));
        assert_eq!(model_window_tokens("grok-4"), Some(131_072));
        assert_eq!(model_window_tokens("gemini-2.5-pro"), Some(1_000_000));
        assert_eq!(model_window_tokens("custom-local-model"), None);
    }

    #[test]
    fn fold_summary_respects_budget() {
        let items: Vec<HistoryItem> = (0..20)
            .map(|i| HistoryItem {
                id: format!("m-{i:02}"),
                created_at: format!("2026-12-24T10:00:{i:02}Z"),
                text: format!(
                    "Detailed message #{i} with lots of context about deployment, testing, and API contracts for release v0.3."
                ),
            })
            .collect();
        let summary = fold_summary(None, &items);
        assert!(summary.chars().count() <= MAX_SUMMARY_CHARS);
        let raw_tokens: u64 = items.iter().map(|h| estimate_tokens(&h.text)).sum();
        assert!(estimate_tokens(&summary) < raw_tokens);
    }
}
