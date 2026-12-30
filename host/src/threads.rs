//! Wave 2 P1-1: Single-level group topic threads (`contract-v0.4.5`).
//!
//! - `GET /api/groups/{id}/threads`: active threads newest `lastReplyAt` first.
//! - `GET /api/groups/{id}/threads/{rootMessageId}?limit=50[&cursor=...]`:
//!   root message + chronological thread events (reply messages, thread task
//!   status/delivery/approval/choice/proposal/queue/handoff cards) with cursor
//!   pagination.

use std::collections::{HashMap, HashSet};

use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use robroz_contract::{
    host_text, Event, GroupThreads, Message, ThreadEvents, ThreadSummary,
    THREAD_EVENTS_DEFAULT_LIMIT, THREAD_EVENTS_MAX_LIMIT,
};
use rusqlite::{params, Connection, OptionalExtension};

use crate::extract::{Json, Path as AxumPath};
use crate::{
    approvals, choices, db_error, error_response, groups, handoff, images, lock_db, parse_kind,
    proposals, queue, AppState, TimedEvent,
};

pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let _ = conn.execute("ALTER TABLE messages ADD COLUMN thread_root_id TEXT", []);
    let _ = conn.execute("ALTER TABLE tasks ADD COLUMN thread_root_id TEXT", []);
    conn.execute_batch(
        "CREATE INDEX IF NOT EXISTS idx_messages_group_thread
            ON messages (group_id, thread_root_id, created_at);
         CREATE INDEX IF NOT EXISTS idx_tasks_group_thread
            ON tasks (group_id, thread_root_id, created_at);",
    )
}

pub(crate) enum ThreadRootError {
    NotFound,
    NestedReply,
}

/// Validate `Say.threadRootId`: must exist in `group_id` and be a root message
/// (`thread_root_id IS NULL`).
pub(crate) fn validate_thread_root(
    conn: &Connection,
    group_id: &str,
    root_message_id: &str,
) -> rusqlite::Result<Result<String, ThreadRootError>> {
    let id = root_message_id.trim();
    if id.is_empty() {
        return Ok(Err(ThreadRootError::NotFound));
    }
    let row: Option<Option<String>> = conn
        .query_row(
            "SELECT thread_root_id FROM messages WHERE id = ?1 AND group_id = ?2",
            params![id, group_id],
            |r| r.get(0),
        )
        .optional()?;
    match row {
        None => Ok(Err(ThreadRootError::NotFound)),
        Some(Some(_)) => Ok(Err(ThreadRootError::NestedReply)),
        Some(None) => Ok(Ok(id.to_string())),
    }
}

/// Reply count and latest reply RFC 3339 timestamp per root message in `group_id`.
pub(crate) fn load_root_stats(
    conn: &Connection,
    group_id: &str,
) -> rusqlite::Result<HashMap<String, (u32, String)>> {
    let mut stmt = conn.prepare(
        "SELECT thread_root_id, COUNT(*), MAX(created_at)
         FROM messages
         WHERE group_id = ?1 AND thread_root_id IS NOT NULL
         GROUP BY thread_root_id",
    )?;
    let mut out = HashMap::new();
    let rows = stmt.query_map([group_id], |r| {
        let root_id: String = r.get(0)?;
        let count: i64 = r.get(1)?;
        let last_at: String = r.get(2)?;
        Ok((root_id, count.max(0) as u32, last_at))
    })?;
    for row in rows {
        let (root_id, count, last_at) = row?;
        if count > 0 {
            out.insert(root_id, (count, last_at));
        }
    }
    Ok(out)
}

/// All task ids and queued-message card ids in `group_id` that belong to a topic thread.
pub(crate) fn thread_card_ids(
    conn: &Connection,
    group_id: &str,
) -> rusqlite::Result<(HashSet<String>, HashSet<String>)> {
    let mut tasks = HashSet::new();
    {
        let mut stmt = conn
            .prepare("SELECT id FROM tasks WHERE group_id = ?1 AND thread_root_id IS NOT NULL")?;
        let rows = stmt.query_map([group_id], |r| r.get::<_, String>(0))?;
        for r in rows {
            tasks.insert(r?);
        }
    }
    let mut queues = HashSet::new();
    {
        let mut stmt = conn.prepare(
            "SELECT q.message_id FROM queued_messages q
             JOIN messages m ON m.id = q.message_id
             WHERE q.group_id = ?1 AND m.thread_root_id IS NOT NULL",
        )?;
        let rows = stmt.query_map([group_id], |r| r.get::<_, String>(0))?;
        for r in rows {
            queues.insert(r?);
        }
    }
    Ok((tasks, queues))
}

/// Task id associated with an [`Event`] when it belongs to a task lifecycle card.
pub(crate) fn event_task_id(event: &Event) -> Option<&str> {
    match event {
        Event::Status { task_id, .. } => Some(task_id.as_str()),
        Event::Delivery { task_id, .. } => task_id.as_deref(),
        Event::Approval { task_id, .. } => task_id.as_deref(),
        Event::Handoff { task_id, .. } => Some(task_id.as_str()),
        _ => None,
    }
}

/// `GET /api/groups/{id}/threads`
pub(crate) async fn list_threads(
    State(state): State<AppState>,
    axum::Extension(user): axum::Extension<crate::users::CurrentUser>,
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

    let result = build_group_threads(&conn, &group_id);
    drop(conn);
    match result {
        Ok(threads) => (StatusCode::OK, Json(threads)).into_response(),
        Err(err) => db_error(err),
    }
}

fn build_group_threads(conn: &Connection, group_id: &str) -> rusqlite::Result<GroupThreads> {
    let stats = load_root_stats(conn, group_id)?;
    let mut threads = Vec::with_capacity(stats.len());
    for (root_id, (reply_count, last_reply_at)) in stats {
        let mut participants: HashSet<String> = HashSet::new();
        {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT author_user_id
                 FROM messages
                 WHERE group_id = ?1
                   AND (id = ?2 OR thread_root_id = ?2)
                   AND author_user_id IS NOT NULL",
            )?;
            let rows = stmt.query_map(params![group_id, root_id], |r| r.get::<_, String>(0))?;
            for r in rows {
                participants.insert(format!("u:{}", r?));
            }
        }
        {
            let mut stmt = conn.prepare(
                "SELECT DISTINCT assignee_bot_id
                 FROM tasks
                 WHERE group_id = ?1 AND thread_root_id = ?2",
            )?;
            let rows = stmt.query_map(params![group_id, root_id], |r| r.get::<_, String>(0))?;
            for r in rows {
                participants.insert(format!("b:{}", r?));
            }
        }
        threads.push(ThreadSummary {
            root_message_id: root_id,
            reply_count,
            last_reply_at,
            participant_count: participants.len() as u32,
        });
    }
    threads.sort_by(|a, b| {
        b.last_reply_at
            .cmp(&a.last_reply_at)
            .then_with(|| b.root_message_id.cmp(&a.root_message_id))
    });
    Ok(GroupThreads {
        group_id: group_id.to_string(),
        threads,
    })
}

/// `GET /api/groups/{id}/threads/{rootMessageId}?limit=50[&cursor=...]`
pub(crate) async fn get_thread_events(
    State(state): State<AppState>,
    axum::Extension(user): axum::Extension<crate::users::CurrentUser>,
    AxumPath((group_id, root_message_id)): AxumPath<(String, String)>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    let limit = query
        .get("limit")
        .and_then(|s| s.trim().parse::<usize>().ok())
        .map(|n| n.clamp(1, THREAD_EVENTS_MAX_LIMIT))
        .unwrap_or(THREAD_EVENTS_DEFAULT_LIMIT);
    let cursor = query
        .get("cursor")
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .and_then(|s| {
            s.split_once('|')
                .map(|(ts, id)| (ts.to_string(), id.to_string()))
        });

    let conn = lock_db(&state);
    match groups::user_can_see_group(&conn, &group_id, &user) {
        Ok(None) => return error_response(StatusCode::NOT_FOUND, host_text::GROUP_NOT_FOUND),
        Ok(Some(false)) => {
            return error_response(StatusCode::FORBIDDEN, host_text::NOT_GROUP_MEMBER)
        }
        Ok(Some(true)) => {}
        Err(err) => return db_error(err),
    }

    let result = build_thread_events(&conn, &group_id, &root_message_id, limit, cursor.as_ref());
    let decorated = result.and_then(|found| {
        let Some(te) = found else { return Ok(None) };
        let cards = crate::components::thread_card_json(&conn, &group_id)?;
        let mut value = serde_json::to_value(&te).expect("thread events serialise");
        if let Some(events) = value.get_mut("events").and_then(|e| e.as_array_mut()) {
            crate::components::apply_thread_cards(events, &cards);
        }
        Ok(Some(value))
    });
    drop(conn);

    match decorated {
        Ok(None) => error_response(StatusCode::NOT_FOUND, host_text::THREAD_NOT_FOUND),
        Ok(Some(te)) => (StatusCode::OK, Json(te)).into_response(),
        Err(err) => db_error(err),
    }
}

fn build_thread_events(
    conn: &Connection,
    group_id: &str,
    root_message_id: &str,
    limit: usize,
    cursor: Option<&(String, String)>,
) -> rusqlite::Result<Option<ThreadEvents>> {
    struct RootRow {
        id: String,
        kind: String,
        body: String,
        created_at: String,
        author_user_id: Option<String>,
        author_name: Option<String>,
    }
    let root_row = conn
        .query_row(
            "SELECT m.id, m.kind, m.body, m.created_at, m.author_user_id, u.name
             FROM messages m
             LEFT JOIN users u ON u.id = m.author_user_id
             WHERE m.id = ?1 AND m.group_id = ?2 AND m.thread_root_id IS NULL",
            params![root_message_id, group_id],
            |r| {
                Ok(RootRow {
                    id: r.get(0)?,
                    kind: r.get(1)?,
                    body: r.get(2)?,
                    created_at: r.get(3)?,
                    author_user_id: r.get(4)?,
                    author_name: r.get(5)?,
                })
            },
        )
        .optional()?;
    let Some(RootRow {
        id,
        kind,
        body,
        created_at,
        author_user_id,
        author_name,
    }) = root_row
    else {
        return Ok(None);
    };

    let stats = load_root_stats(conn, group_id)?;
    let (reply_count, last_reply_at) = stats
        .get(root_message_id)
        .map(|(c, t)| (*c, Some(t.clone())))
        .unwrap_or((0, None));

    // Collect reply messages.
    let mut timed: Vec<TimedEvent> = Vec::new();
    let mut msg_ids: Vec<String> = vec![id.clone()];
    {
        let mut stmt = conn.prepare(
            "SELECT m.id, m.kind, m.body, m.created_at, m.author_user_id, u.name
             FROM messages m
             LEFT JOIN users u ON u.id = m.author_user_id
             WHERE m.group_id = ?1 AND m.thread_root_id = ?2
             ORDER BY m.created_at ASC, m.id ASC",
        )?;
        let rows = stmt.query_map(params![group_id, root_message_id], |r| {
            let rid: String = r.get(0)?;
            let r_created: String = r.get(3)?;
            Ok(TimedEvent {
                changed_at: r_created.clone(),
                created_at: r_created.clone(),
                id: rid.clone(),
                event: Event::Message {
                    id: rid,
                    kind: parse_kind(r.get(1)?)?,
                    body: r.get(2)?,
                    created_at: r_created,
                    author_user_id: r.get(4)?,
                    author_name: r.get(5)?,
                    thread_root_id: Some(root_message_id.to_string()),
                    thread_reply_count: None,
                    thread_last_reply_at: None,
                    images: None,
                },
            })
        })?;
        for r in rows {
            let ev = r?;
            msg_ids.push(ev.id.clone());
            timed.push(ev);
        }
    }

    // Hydrate images on root + reply messages in one batch query.
    let mut img_map = images::load_for_messages(conn, group_id, &msg_ids)?;
    let root_images = img_map.remove(&id).filter(|v| !v.is_empty());
    let root_message = Message {
        id,
        kind: parse_kind(kind)?,
        body,
        created_at,
        author_user_id,
        author_name,
        thread_root_id: None,
        thread_reply_count: (reply_count > 0).then_some(reply_count),
        thread_last_reply_at: last_reply_at,
        images: root_images,
    };
    for item in &mut timed {
        if let Event::Message { id, images, .. } = &mut item.event {
            *images = img_map.remove(id.as_str()).filter(|v| !v.is_empty());
        }
    }

    // Collect task-scoped cards (status, delivery, approval, handoff) for tasks spawned in this thread.
    let mut task_ids: HashSet<String> = HashSet::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id FROM tasks WHERE group_id = ?1 AND thread_root_id = ?2 AND turn_hidden = 0",
        )?;
        let rows = stmt.query_map(params![group_id, root_message_id], |r| {
            r.get::<_, String>(0)
        })?;
        for r in rows {
            task_ids.insert(r?);
        }
    }
    if !task_ids.is_empty() {
        if let Some(all_events) =
            crate::group_cards_with_threads(conn, group_id, crate::Cards::All, true)?
        {
            for ev in all_events {
                if let Some(tid) = event_task_id(&ev.event) {
                    if task_ids.contains(tid) {
                        timed.push(ev);
                    }
                }
            }
        }
    }
    // Unused imports guard for future thread-scoped choice/proposal/queue wiring.
    let _ = (
        choices::timed_events,
        approvals::timed_events,
        proposals::timed_events,
        queue::timed_events,
        handoff::timed_events,
    );

    crate::components::decorate_thread_events(conn, group_id, root_message_id, &mut timed)?;

    timed.sort_by(|a, b| {
        a.created_at
            .cmp(&b.created_at)
            .then_with(|| a.id.cmp(&b.id))
    });

    if let Some((c_ts, c_id)) = cursor {
        timed.retain(|item| {
            (item.created_at.as_str(), item.id.as_str()) > (c_ts.as_str(), c_id.as_str())
        });
    }

    let has_more = timed.len() > limit;
    if has_more {
        timed.truncate(limit);
    }
    let next_cursor = if has_more {
        timed
            .last()
            .map(|last| format!("{}|{}", last.created_at, last.id))
    } else {
        None
    };

    Ok(Some(ThreadEvents {
        group_id: group_id.to_string(),
        root_message,
        events: timed.into_iter().map(|i| i.event).collect(),
        reply_count,
        next_cursor,
    }))
}
