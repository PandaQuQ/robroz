//! Busy-time message queue (#227).
//!
//! A person's `/say` to a bro that is busy here (it has a `queued` or
//! `running` task in this group, a hidden turn included) does not start a
//! task and does not join the open one. It waits in this bro's queue for
//! this group, one row in `queued_messages`, shown as a `queue` card
//! (`queue:{messageId}`). Only `Say.appendToTaskId` (the person pressed
//! "append" on the task card) makes a line a follow-up instead (see
//! [`crate::follow_ups`]).
//!
//! The queue lives in SQLite, so it survives a restart, and every change runs
//! under the one database lock, inside a transaction: `/say`, the remove route
//! and [`drain`] never see a half-written queue. [`drain`] runs at the start
//! of every pump pass: for each `(group, bro)` whose bro is free, it takes the
//! oldest waiting line, creates its task and, in a group, opens the round the
//! line would have opened at `/say` time. A line that arrives while older
//! ones still wait goes behind them even if the bro is free, so the order is
//! always the order the person typed.
//!
//! The four task states are untouched: `queued` / `dequeued` / `removed` is
//! the state of the queue card, not of a task.
use robroz_contract::{Event, QueuedMessageState};
use rusqlite::{params, Connection, OptionalExtension};

use crate::TimedEvent;

pub(crate) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS queued_messages (
    message_id TEXT PRIMARY KEY,
    group_id TEXT NOT NULL,
    bot_id TEXT NOT NULL,
    prompt TEXT NOT NULL,
    body TEXT NOT NULL,
    in_group INTEGER NOT NULL,
    single INTEGER NOT NULL,
    state TEXT NOT NULL DEFAULT 'queued',
    task_id TEXT,
    created_at TEXT NOT NULL,
    updated_at TEXT NOT NULL,
    resolved_at TEXT
);
CREATE INDEX IF NOT EXISTS queued_messages_waiting
    ON queued_messages (group_id, bot_id) WHERE state = 'queued';
CREATE INDEX IF NOT EXISTS queued_messages_group ON queued_messages (group_id);
";

/// `id` of the queue card for message `message_id`.
pub(crate) fn card_id(message_id: &str) -> String {
    format!("queue:{message_id}")
}

/// Whether `bot_id` is working in `group_id`: a `queued` or `running` task,
/// a hidden turn included (the same test as [`crate::turns`] and the
/// contract's `bro_busy`). A `blocked` task waits for a person, not busy.
pub(crate) fn busy(conn: &Connection, group_id: &str, bot_id: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM tasks WHERE group_id = ?1 AND assignee_bot_id = ?2
                       AND state IN ('queued', 'running'))",
        params![group_id, bot_id],
        |r| r.get(0),
    )
}

/// Whether lines for `bot_id` already wait in `group_id`.
fn waiting(conn: &Connection, group_id: &str, bot_id: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM queued_messages WHERE group_id = ?1 AND bot_id = ?2
                       AND state = 'queued')",
        params![group_id, bot_id],
        |r| r.get(0),
    )
}

/// Whether a new line for `bot_id` in `group_id` must wait: the bro is busy,
/// or earlier lines still wait (they go first).
pub(crate) fn must_wait(conn: &Connection, group_id: &str, bot_id: &str) -> rusqlite::Result<bool> {
    Ok(busy(conn, group_id, bot_id)? || waiting(conn, group_id, bot_id)?)
}

/// A line that waits, as `/say` stores it.
pub(crate) struct Line<'a> {
    pub message_id: &'a str,
    pub group_id: &'a str,
    pub bot_id: &'a str,
    /// The task prompt (the line without its `@name`).
    pub prompt: &'a str,
    /// The whole line, for the round it opens.
    pub body: &'a str,
    pub in_group: bool,
    /// Picked by the single responder: its round has only this bro.
    pub single: bool,
}

/// Put `line` at the back of its bro's queue. Returns the card id.
pub(crate) fn enqueue(conn: &Connection, line: &Line<'_>, now: &str) -> rusqlite::Result<String> {
    conn.execute(
        "INSERT INTO queued_messages
             (message_id, group_id, bot_id, prompt, body, in_group, single, created_at, updated_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?8)",
        params![
            line.message_id,
            line.group_id,
            line.bot_id,
            line.prompt,
            line.body,
            line.in_group,
            line.single,
            now
        ],
    )?;
    Ok(card_id(line.message_id))
}

/// Push the cards still waiting behind a line that left `(group, bot)`'s
/// queue again: their `position` changed.
fn touch_waiting(
    conn: &Connection,
    group_id: &str,
    bot_id: &str,
    now: &str,
) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE queued_messages SET updated_at = ?3
         WHERE group_id = ?1 AND bot_id = ?2 AND state = 'queued'",
        params![group_id, bot_id, now],
    )?;
    Ok(())
}

/// Why [`remove`] did nothing.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum NotRemoved {
    /// No such card (404 `queue_item_not_found`).
    NotFound,
    /// Already sent or removed (409 `queue_item_not_queued`).
    NotQueued,
}

/// `POST /api/queue/{id}/remove`: take a waiting line out. `id` is the card
/// id `queue:{messageId}`. The message itself stays in the conversation.
pub(crate) fn remove(
    conn: &Connection,
    id: &str,
    now: &str,
) -> rusqlite::Result<Result<Event, NotRemoved>> {
    let Some(message_id) = id.strip_prefix("queue:") else {
        return Ok(Err(NotRemoved::NotFound));
    };
    let row: Option<(String, String, String)> = conn
        .query_row(
            "SELECT group_id, bot_id, state FROM queued_messages WHERE message_id = ?1",
            [message_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((group_id, bot_id, state)) = row else {
        return Ok(Err(NotRemoved::NotFound));
    };
    if state != "queued" {
        return Ok(Err(NotRemoved::NotQueued));
    }
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "UPDATE queued_messages SET state = 'removed', updated_at = ?2, resolved_at = ?2
         WHERE message_id = ?1 AND state = 'queued'",
        params![message_id, now],
    )?;
    touch_waiting(&tx, &group_id, &bot_id, now)?;
    let event = card(&tx, message_id)?.expect("row exists").event;
    tx.commit()?;
    Ok(Ok(event))
}

const CARD_SELECT: &str =
    "SELECT q.message_id, q.bot_id, COALESCE(b.name, q.bot_id), q.state, q.task_id,
            q.created_at, q.updated_at, q.resolved_at,
            CASE WHEN q.state = 'queued' THEN
                (SELECT COUNT(*) FROM queued_messages o
                 WHERE o.group_id = q.group_id AND o.bot_id = q.bot_id
                   AND o.state = 'queued' AND o.rowid <= q.rowid)
            END
     FROM queued_messages q LEFT JOIN bots b ON b.id = q.bot_id";

fn row_event(row: &rusqlite::Row<'_>) -> rusqlite::Result<TimedEvent> {
    let message_id: String = row.get(0)?;
    let raw: String = row.get(3)?;
    let state = match raw.as_str() {
        "queued" => QueuedMessageState::Queued,
        "dequeued" => QueuedMessageState::Dequeued,
        "removed" => QueuedMessageState::Removed,
        other => {
            return Err(rusqlite::Error::FromSqlConversionFailure(
                3,
                rusqlite::types::Type::Text,
                format!("unknown queue state {other}").into(),
            ))
        }
    };
    let created_at: String = row.get(5)?;
    let updated_at: String = row.get(6)?;
    let position: Option<i64> = row.get(8)?;
    let id = card_id(&message_id);
    Ok(TimedEvent {
        created_at: created_at.clone(),
        changed_at: updated_at.clone(),
        id: id.clone(),
        event: Event::Queue {
            id,
            bot_id: row.get(1)?,
            bot_name: row.get(2)?,
            message_id,
            state,
            position: position.and_then(|p| u32::try_from(p).ok()),
            task_id: row.get(4)?,
            created_at,
            updated_at,
            resolved_at: row.get(7)?,
        },
    })
}

fn card(conn: &Connection, message_id: &str) -> rusqlite::Result<Option<TimedEvent>> {
    conn.query_row(
        &format!("{CARD_SELECT} WHERE q.message_id = ?1"),
        [message_id],
        row_event,
    )
    .optional()
}

/// Every queue card of `group_id`.
pub(crate) fn timed_events(conn: &Connection, group_id: &str) -> rusqlite::Result<Vec<TimedEvent>> {
    let mut stmt = conn.prepare(&format!("{CARD_SELECT} WHERE q.group_id = ?1"))?;
    let rows = stmt.query_map([group_id], row_event)?;
    rows.collect()
}

struct Head {
    message_id: String,
    group_id: String,
    bot_id: String,
    prompt: String,
    body: String,
    in_group: bool,
    single: bool,
}

/// Hand the oldest waiting line of every free bro to it: a new `queued`
/// task, and in a group the round the line opens. A bro that left the group
/// meanwhile gets nothing; its lines are `removed`. Returns the new task ids.
pub(crate) fn drain(conn: &Connection, now: &str) -> rusqlite::Result<Vec<String>> {
    let heads: Vec<Head> = {
        let mut stmt = conn.prepare(
            "SELECT q.message_id, q.group_id, q.bot_id, q.prompt, q.body, q.in_group, q.single
             FROM queued_messages q
             WHERE q.state = 'queued'
               AND NOT EXISTS (SELECT 1 FROM queued_messages e
                               WHERE e.group_id = q.group_id AND e.bot_id = q.bot_id
                                 AND e.state = 'queued' AND e.rowid < q.rowid)
             ORDER BY q.rowid",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Head {
                message_id: r.get(0)?,
                group_id: r.get(1)?,
                bot_id: r.get(2)?,
                prompt: r.get(3)?,
                body: r.get(4)?,
                in_group: r.get(5)?,
                single: r.get(6)?,
            })
        })?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut started = Vec::new();
    for head in heads {
        if busy(conn, &head.group_id, &head.bot_id)? {
            continue;
        }
        let tx = conn.unchecked_transaction()?;
        if !still_here(&tx, &head.group_id, &head.bot_id)? {
            tx.execute(
                "UPDATE queued_messages SET state = 'removed', updated_at = ?3, resolved_at = ?3
                 WHERE group_id = ?1 AND bot_id = ?2 AND state = 'queued'",
                params![head.group_id, head.bot_id, now],
            )?;
            tx.commit()?;
            continue;
        }
        let task_id = crate::new_id();
        tx.execute(
            "INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at, thread_root_id)
             VALUES (?1, ?2, ?3, ?4, 'queued', ?5, ?5, COALESCE((SELECT thread_root_id FROM queued_messages WHERE message_id = ?6), (SELECT thread_root_id FROM messages WHERE id = ?6)))",
            params![task_id, head.group_id, head.bot_id, head.prompt, now, head.message_id],
        )?;
        tx.execute(
            "UPDATE queued_messages SET state = 'dequeued', task_id = ?2, updated_at = ?3,
                                        resolved_at = ?3
             WHERE message_id = ?1 AND state = 'queued'",
            params![head.message_id, task_id, now],
        )?;
        touch_waiting(&tx, &head.group_id, &head.bot_id, now)?;
        if head.in_group {
            let started_turn = (head.bot_id.as_str(), task_id.as_str());
            if head.single {
                crate::turns::open_single_round(
                    &tx,
                    &head.group_id,
                    &head.message_id,
                    &head.body,
                    started_turn,
                    crate::turns::PERSON_DEPTH,
                    now,
                )?;
            } else {
                crate::turns::open_round(
                    &tx,
                    &head.group_id,
                    &head.message_id,
                    &head.body,
                    Some(started_turn),
                    crate::turns::PERSON_DEPTH,
                    now,
                )?;
            }
        }
        tx.commit()?;
        started.push(task_id);
    }
    Ok(started)
}

/// The bro still belongs to the conversation: a member of the group, or the
/// DM's own bro.
fn still_here(conn: &Connection, group_id: &str, bot_id: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM memberships m JOIN bots b ON b.id = m.bot_id
                       WHERE m.group_id = ?1 AND m.bot_id = ?2
                         AND b.paused_at IS NULL AND b.deleted_at IS NULL)
             OR EXISTS(SELECT 1 FROM groups g JOIN bots b ON b.id = g.dm_bot_id
                       WHERE g.id = ?1 AND g.dm_bot_id = ?2
                         AND b.paused_at IS NULL AND b.deleted_at IS NULL)",
        params![group_id, bot_id],
        |r| r.get(0),
    )
}

/// `POST /api/queue/{id}/remove`. 200 with the `queue` card (`removed`),
/// 404 `queue_item_not_found`, 409 `queue_item_not_queued`.
pub(crate) async fn remove_route(
    axum::extract::State(state): axum::extract::State<crate::AppState>,
    crate::extract::Path(id): crate::extract::Path<String>,
) -> axum::response::Response {
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use robroz_contract::error_codes::v03;
    let conn = crate::lock_db(&state);
    let result = remove(&conn, &id, &crate::now_rfc3339());
    drop(conn);
    let refuse = |status: StatusCode, error: &str, code: &str| {
        (
            status,
            axum::Json(serde_json::json!({ "error": error, "code": code })),
        )
            .into_response()
    };
    match result {
        Ok(Ok(event)) => (StatusCode::OK, axum::Json(event)).into_response(),
        Ok(Err(NotRemoved::NotFound)) => refuse(
            StatusCode::NOT_FOUND,
            "no queued message with that id",
            v03::QUEUE_ITEM_NOT_FOUND,
        ),
        Ok(Err(NotRemoved::NotQueued)) => refuse(
            StatusCode::CONFLICT,
            "the message already left the queue",
            v03::QUEUE_ITEM_NOT_QUEUED,
        ),
        Err(err) => crate::db_error(err),
    }
}

#[cfg(test)]
mod tests;
