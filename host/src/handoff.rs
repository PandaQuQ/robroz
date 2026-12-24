//! Hand-offs (#228): a chip in the group when one bro passes work to another.
//!
//! The host opens a hand-off in exactly one place today: a bro's delivered,
//! non-silent reply on a group turn that starts with a leading `@name` of
//! another member ([`crate::turns::open_bro_round`]). That named bro's turn
//! in the follow-on round is the hand-off (`via: "bro"`). The per-bro Router
//! ([`crate::router`]) splits work into Worker steps inside one bro and never
//! passes it to another bro, so the host never writes `via: "router"`.
//!
//! Storage: one row in `handoffs` per hand-off, keyed by the turn it rides
//! on, and its transcript lines in `handoff_entries`. The row gets its
//! `task_id` when the named bro's turn starts ([`attach_task`]); the card id
//! is `handoff:{taskId}`. Until then, and while that turn task is still
//! hidden (a turn that has not spoken yet, or that stayed silent), there is
//! no card and the transcript route answers 404 `handoff_not_found`.
//!
//! The transcript holds only lines the host writes, never the model's full
//! context: the sender's reply as the `instruction`, the receiving bro's own
//! `robroz-progress:` lines as `progress` ([`record_progress`]), and each
//! failure-free delivery of the receiving task as `reply` ([`record_reply`]).
//! Every body loses its `robroz-` lines, like a quoted reply, and is cut at
//! [`HANDOFF_ENTRY_BODY_MAX`] characters.
//!
//! The card's `state` is the receiving task's state (the four task states,
//! nothing new). A change to the task or a new transcript line pushes the
//! card again through the event log triggers. Hand-offs never count as
//! unread.

use robroz_contract::v03::HANDOFF_ENTRY_BODY_MAX;
use robroz_contract::{Event, HandoffEntry, HandoffRole, HandoffTranscript, HandoffVia};
use rusqlite::{params, Connection, OptionalExtension};

use crate::TimedEvent;

/// Longest `brief` on the chip, in characters, "…" included.
pub(crate) const BRIEF_MAX: usize = 120;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS handoffs (
    id TEXT PRIMARY KEY,
    group_id TEXT NOT NULL,
    task_id TEXT UNIQUE,
    via TEXT NOT NULL,
    from_bot_id TEXT,
    from_bot_name TEXT,
    to_bot_id TEXT NOT NULL,
    to_bot_name TEXT NOT NULL,
    parent_task_id TEXT,
    brief TEXT,
    entry_count INTEGER NOT NULL DEFAULT 0,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS handoffs_group ON handoffs (group_id);
CREATE TABLE IF NOT EXISTS handoff_entries (
    handoff_id TEXT NOT NULL,
    group_id TEXT NOT NULL,
    seq INTEGER NOT NULL,
    role TEXT NOT NULL,
    bot_id TEXT,
    bot_name TEXT,
    body TEXT NOT NULL,
    created_at TEXT NOT NULL,
    PRIMARY KEY (handoff_id, seq)
);
CREATE INDEX IF NOT EXISTS handoff_entries_group ON handoff_entries (group_id);
";

/// The card id of the hand-off whose receiving task is `task_id`.
pub(crate) fn card_id(task_id: &str) -> String {
    format!("handoff:{task_id}")
}

fn via_text(via: HandoffVia) -> &'static str {
    match via {
        HandoffVia::Router => "router",
        HandoffVia::Bro => "bro",
        HandoffVia::Unknown => unreachable!("the host never writes an unknown via"),
    }
}

fn role_text(role: HandoffRole) -> &'static str {
    match role {
        HandoffRole::Instruction => "instruction",
        HandoffRole::Progress => "progress",
        HandoffRole::Reply => "reply",
        HandoffRole::Unknown => unreachable!("the host never writes an unknown role"),
    }
}

fn bad_text(column: usize, what: &str, value: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        column,
        rusqlite::types::Type::Text,
        format!("unknown hand-off {what} {value}").into(),
    )
}

fn parse_via(column: usize, value: String) -> rusqlite::Result<HandoffVia> {
    match value.as_str() {
        "router" => Ok(HandoffVia::Router),
        "bro" => Ok(HandoffVia::Bro),
        other => Err(bad_text(column, "via", other)),
    }
}

fn parse_role(column: usize, value: String) -> rusqlite::Result<HandoffRole> {
    match value.as_str() {
        "instruction" => Ok(HandoffRole::Instruction),
        "progress" => Ok(HandoffRole::Progress),
        "reply" => Ok(HandoffRole::Reply),
        other => Err(bad_text(column, "role", other)),
    }
}

/// A transcript body: `robroz-` lines dropped (as in a quoted reply),
/// trimmed, at most [`HANDOFF_ENTRY_BODY_MAX`] characters with "…" when cut.
/// `None` when nothing is left.
pub(crate) fn entry_body(text: &str) -> Option<String> {
    let text = crate::turns::quote(text);
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    if text.chars().count() <= HANDOFF_ENTRY_BODY_MAX {
        return Some(text.to_string());
    }
    Some(crate::text::clip(text, HANDOFF_ENTRY_BODY_MAX - 1))
}

/// The chip's one line: the first line of `text` that is left after dropping
/// `robroz-` lines, with whitespace runs collapsed, at most [`BRIEF_MAX`]
/// characters with "…" when cut. `None` when nothing is left.
pub(crate) fn brief(text: &str) -> Option<String> {
    let quoted = crate::turns::quote(text);
    let line = quoted
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .find(|l| !l.is_empty())?;
    if line.chars().count() <= BRIEF_MAX {
        return Some(line);
    }
    Some(crate::text::clip(&line, BRIEF_MAX - 1))
}

/// A hand-off the host is about to open.
pub(crate) struct NewHandoff<'a> {
    /// The turn the receiving bro takes for it; also the row's key.
    pub turn_id: &'a str,
    pub group_id: &'a str,
    pub via: HandoffVia,
    /// `(id, name)` of the sending bro; `None` for the Router.
    pub from: Option<(&'a str, &'a str)>,
    /// `(id, name)` of the receiving bro.
    pub to: (&'a str, &'a str),
    /// The task that was running when the work was passed on.
    pub parent_task_id: Option<&'a str>,
    /// The chip's line (already cut with [`brief`]).
    pub brief: Option<&'a str>,
    /// What the sender asked; becomes the first transcript line.
    pub instruction: &'a str,
    pub at: &'a str,
}

/// Run `f` inside a savepoint, so a hand-off and its line are written
/// together whether or not the caller already holds a transaction.
fn atomically<T>(
    conn: &Connection,
    f: impl FnOnce(&Connection) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    conn.execute_batch("SAVEPOINT handoff")?;
    match f(conn) {
        Ok(value) => {
            conn.execute_batch("RELEASE handoff")?;
            Ok(value)
        }
        Err(err) => {
            let _ = conn.execute_batch("ROLLBACK TO handoff; RELEASE handoff");
            Err(err)
        }
    }
}

/// Store a hand-off and its `instruction` line. It has no card until its
/// turn starts ([`attach_task`]).
pub(crate) fn open(conn: &Connection, new: &NewHandoff<'_>) -> rusqlite::Result<()> {
    atomically(conn, |conn| {
        conn.execute(
            "INSERT INTO handoffs (id, group_id, via, from_bot_id, from_bot_name, to_bot_id,
                                   to_bot_name, parent_task_id, brief, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
            params![
                new.turn_id,
                new.group_id,
                via_text(new.via),
                new.from.map(|(id, _)| id),
                new.from.map(|(_, name)| name),
                new.to.0,
                new.to.1,
                new.parent_task_id,
                new.brief,
                new.at
            ],
        )?;
        if let Some(body) = entry_body(new.instruction) {
            append(
                conn,
                new.turn_id,
                HandoffRole::Instruction,
                new.from,
                &body,
                new.at,
            )?;
        }
        Ok(())
    })
}

/// Add one line to hand-off `handoff_id` and bump its card.
fn append(
    conn: &Connection,
    handoff_id: &str,
    role: HandoffRole,
    bot: Option<(&str, &str)>,
    body: &str,
    at: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO handoff_entries (handoff_id, group_id, seq, role, bot_id, bot_name, body, created_at)
         SELECT id, group_id, entry_count + 1, ?2, ?3, ?4, ?5, ?6 FROM handoffs WHERE id = ?1",
        params![
            handoff_id,
            role_text(role),
            bot.map(|(id, _)| id),
            bot.map(|(_, name)| name),
            body,
            at
        ],
    )?;
    conn.execute(
        "UPDATE handoffs SET entry_count = entry_count + 1, updated_at = MAX(updated_at, ?2)
         WHERE id = ?1",
        params![handoff_id, at],
    )?;
    Ok(())
}

/// The turn `turn_id` started as task `task_id`: if it is a hand-off, that
/// task is now the one the card follows.
pub(crate) fn attach_task(
    conn: &Connection,
    turn_id: &str,
    task_id: &str,
    at: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE handoffs SET task_id = ?2, updated_at = MAX(updated_at, ?3)
         WHERE id = ?1 AND task_id IS NULL",
        params![turn_id, task_id, at],
    )?;
    Ok(())
}

/// A line from the receiving bro of the hand-off that runs as `task_id`.
/// Returns `false` when the task is no hand-off or nothing is left of `text`.
fn record_for_task(
    conn: &Connection,
    task_id: &str,
    role: HandoffRole,
    text: &str,
    at: &str,
) -> rusqlite::Result<bool> {
    let Some(body) = entry_body(text) else {
        return Ok(false);
    };
    let row: Option<(String, String, String)> = conn
        .query_row(
            "SELECT id, to_bot_id, to_bot_name FROM handoffs WHERE task_id = ?1",
            [task_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((id, bot_id, bot_name)) = row else {
        return Ok(false);
    };
    atomically(conn, |conn| {
        append(
            conn,
            &id,
            role,
            Some((bot_id.as_str(), bot_name.as_str())),
            &body,
            at,
        )
    })?;
    Ok(true)
}

/// The receiving bro's own progress line (a `robroz-progress:` line) made it
/// onto the card of `task_id`.
pub(crate) fn record_progress(
    conn: &Connection,
    task_id: &str,
    text: &str,
    at: &str,
) -> rusqlite::Result<bool> {
    record_for_task(conn, task_id, HandoffRole::Progress, text, at)
}

/// `task_id` delivered `reply` at `delivered_at`. Only a failure-free,
/// non-silent delivery is a `reply` line.
pub(crate) fn record_reply(
    conn: &Connection,
    task_id: &str,
    reply: &str,
    delivered_at: &str,
) -> rusqlite::Result<bool> {
    if crate::turns::is_silent(reply) {
        return Ok(false);
    }
    let clean: bool = conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM deliveries WHERE task_id = ?1 AND created_at = ?2
                       AND failure IS NULL AND needs_setup IS NULL)",
        params![task_id, delivered_at],
        |r| r.get(0),
    )?;
    if !clean {
        return Ok(false);
    }
    record_for_task(conn, task_id, HandoffRole::Reply, reply, delivered_at)
}

const CARD_SELECT: &str = "
    SELECT h.task_id, h.via, h.from_bot_id, COALESCE(fb.name, h.from_bot_name), h.to_bot_id,
           COALESCE(tb.name, h.to_bot_name), h.parent_task_id, h.brief, t.state, h.entry_count,
           h.created_at, MAX(h.updated_at, t.updated_at)
    FROM handoffs h
    JOIN tasks t ON t.id = h.task_id
    LEFT JOIN bots fb ON fb.id = h.from_bot_id
    LEFT JOIN bots tb ON tb.id = h.to_bot_id
    WHERE t.turn_hidden = 0";

fn row_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<TimedEvent> {
    let task_id: String = row.get(0)?;
    let created_at: String = row.get(10)?;
    let updated_at: String = row.get(11)?;
    let entry_count: i64 = row.get(9)?;
    let id = card_id(&task_id);
    Ok(TimedEvent {
        created_at: created_at.clone(),
        changed_at: updated_at.clone(),
        id: id.clone(),
        event: Event::Handoff {
            id,
            via: parse_via(1, row.get(1)?)?,
            from_bot_id: row.get(2)?,
            from_bot_name: row.get(3)?,
            to_bot_id: row.get(4)?,
            to_bot_name: row.get(5)?,
            task_id,
            parent_task_id: row.get(6)?,
            brief: row.get(7)?,
            state: crate::parse_state(row.get(8)?)?,
            entry_count: u32::try_from(entry_count).unwrap_or(u32::MAX),
            created_at,
            updated_at,
        },
    })
}

/// Every hand-off card of `group_id` that has a visible receiving task.
pub(crate) fn timed_events(conn: &Connection, group_id: &str) -> rusqlite::Result<Vec<TimedEvent>> {
    let mut stmt = conn.prepare(&format!("{CARD_SELECT} AND h.group_id = ?1"))?;
    let rows = stmt.query_map([group_id], row_event)?;
    rows.collect()
}

/// Why [`transcript`] has nothing to show.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NoTranscript {
    /// 404 `group_not_found`.
    Group,
    /// 404 `handoff_not_found`: no such card in this group, or its receiving
    /// task is still hidden.
    Handoff,
}

/// `GET /api/groups/{id}/handoffs/{handoffId}/transcript`: the lines of a
/// hand-off whose card the group shows, only those after `since` if given.
pub(crate) fn transcript(
    conn: &Connection,
    group_id: &str,
    handoff_id: &str,
    since: Option<u32>,
) -> rusqlite::Result<Result<HandoffTranscript, NoTranscript>> {
    if !crate::group_exists(conn, group_id)? {
        return Ok(Err(NoTranscript::Group));
    }
    let Some(task_id) = handoff_id.strip_prefix("handoff:") else {
        return Ok(Err(NoTranscript::Handoff));
    };
    let row: Option<String> = conn
        .query_row(
            "SELECT h.id FROM handoffs h JOIN tasks t ON t.id = h.task_id
             WHERE h.task_id = ?1 AND h.group_id = ?2 AND t.turn_hidden = 0",
            params![task_id, group_id],
            |r| r.get(0),
        )
        .optional()?;
    let Some(row_id) = row else {
        return Ok(Err(NoTranscript::Handoff));
    };
    let mut stmt = conn.prepare(
        "SELECT seq, role, bot_id, bot_name, body, created_at FROM handoff_entries
         WHERE handoff_id = ?1 AND seq > ?2 ORDER BY seq",
    )?;
    let rows = stmt.query_map(params![row_id, since.unwrap_or(0)], |r| {
        let seq: i64 = r.get(0)?;
        Ok(HandoffEntry {
            seq: u32::try_from(seq).unwrap_or(u32::MAX),
            role: parse_role(1, r.get(1)?)?,
            bot_id: r.get(2)?,
            bot_name: r.get(3)?,
            body: r.get(4)?,
            created_at: r.get(5)?,
        })
    })?;
    Ok(Ok(HandoffTranscript {
        handoff_id: handoff_id.to_string(),
        entries: rows.collect::<rusqlite::Result<_>>()?,
    }))
}

/// `since` on the transcript route: absent or empty means from the start;
/// otherwise a whole number of 0 or more.
pub(crate) fn parse_since(raw: Option<&str>) -> Result<Option<u32>, ()> {
    match raw.map(str::trim).filter(|v| !v.is_empty()) {
        None => Ok(None),
        Some(v) => v.parse::<u32>().map(Some).map_err(|_| ()),
    }
}

/// The transcript route. 200 [`HandoffTranscript`], 400 `bad_request` for a
/// `since` that is not a whole number, 404 `group_not_found`, 404
/// `handoff_not_found`.
pub(crate) async fn transcript_route(
    axum::extract::State(state): axum::extract::State<crate::AppState>,
    crate::extract::Path((group_id, handoff_id)): crate::extract::Path<(String, String)>,
    crate::extract::Query(query): crate::extract::Query<std::collections::HashMap<String, String>>,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use robroz_contract::error_codes::v03;
    let refuse = |status: StatusCode, error: &str, code: &str| {
        (
            status,
            axum::Json(serde_json::json!({ "error": error, "code": code })),
        )
            .into_response()
    };
    let Ok(since) = parse_since(query.get("since").map(String::as_str)) else {
        return refuse(
            StatusCode::BAD_REQUEST,
            "since must be a whole number of 0 or more",
            robroz_contract::error_codes::fallback_code(400),
        );
    };
    let conn = crate::lock_db(&state);
    let result = transcript(&conn, &group_id, &handoff_id, since);
    drop(conn);
    match result {
        Ok(Ok(body)) => (StatusCode::OK, axum::Json(body)).into_response(),
        Ok(Err(NoTranscript::Group)) => crate::error_response(
            StatusCode::NOT_FOUND,
            robroz_contract::host_text::GROUP_NOT_FOUND,
        ),
        Ok(Err(NoTranscript::Handoff)) => refuse(
            StatusCode::NOT_FOUND,
            "no hand-off with that id in this group",
            v03::HANDOFF_NOT_FOUND,
        ),
        Err(err) => crate::db_error(err),
    }
}

#[cfg(test)]
mod tests;
