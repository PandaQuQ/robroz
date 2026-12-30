//! Contract-v0.4.14: in-chat component cards (gallery and option board).
//!
//! A card is an ordinary `delivery` row plus one `component_cards` row. The
//! delivery keeps unread counting, thread hiding and the event-log triggers
//! exactly as for other deliveries; the JSON responses are decorated with the
//! additive `component`, `threadRootId` and `followUpSkipped` fields after
//! the cards are built.
//!
//! - `POST /api/groups/{id}/galleries`
//! - `POST /api/groups/{id}/option-boards`
//! - `POST /api/option-boards/{id}/answer`
//! - `robroz-gallery:` / `robroz-option-board:` directives in a bro's final reply.

use std::collections::HashSet;

use axum::body::to_bytes;
use axum::extract::{Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use robroz_contract::v0414::{
    ignored_component_log, option_board_answered_fallback, parse_component_directives_with_sources,
    validate_gallery, validate_option_board, validate_option_board_answer, AnswerOptionBoard,
    Component, ComponentDelivery, ComponentDirective, CreateGallery, CreateOptionBoard,
    GalleryItem,
};
use robroz_contract::v045::ImageAttachment;
use robroz_contract::{host_text, Event};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Value};

use crate::extract::Path as AxumPath;
use crate::users::CurrentUser;
use crate::{
    bros, db_error, error_response, groups, lock_db, new_id, now_rfc3339, threads, users, AppState,
    Cards, TimedEvent,
};

const MAX_CARD_BODY: usize = 256 * 1024;

pub(crate) fn migrate_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS component_cards (
            id TEXT PRIMARY KEY,
            group_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            bot_id TEXT NOT NULL,
            bot_name TEXT NOT NULL,
            task_id TEXT,
            thread_root_id TEXT,
            original_fallback TEXT NOT NULL,
            component TEXT NOT NULL,
            created_at TEXT NOT NULL,
            answered_at TEXT,
            follow_up_skipped TEXT,
            follow_up_task_id TEXT
        );
        CREATE INDEX IF NOT EXISTS component_cards_group ON component_cards (group_id);
        CREATE INDEX IF NOT EXISTS component_cards_thread ON component_cards (group_id, thread_root_id);",
    )?;
    let _ = conn.execute(
        "ALTER TABLE queued_messages ADD COLUMN thread_root_id TEXT",
        [],
    );
    Ok(())
}

fn coded(status: StatusCode, code: &str, error: &str) -> Response {
    (
        status,
        crate::extract::Json(json!({ "error": error, "code": code })),
    )
        .into_response()
}

fn bad(code: &str) -> Response {
    coded(StatusCode::BAD_REQUEST, code, code)
}

/// Group access for the creation endpoints: 404 unknown or unreadable, then
/// 403 `not_group_member` when the caller has no part in the group.
fn group_access(
    conn: &Connection,
    group_id: &str,
    user: &CurrentUser,
) -> rusqlite::Result<Result<(), Response>> {
    match groups::user_can_see_group(conn, group_id, user)? {
        None => Ok(Err(error_response(
            StatusCode::NOT_FOUND,
            host_text::GROUP_NOT_FOUND,
        ))),
        Some(false) => Ok(Err(error_response(
            StatusCode::FORBIDDEN,
            host_text::NOT_GROUP_MEMBER,
        ))),
        Some(true) => Ok(Ok(())),
    }
}

fn bot_in_group(conn: &Connection, group_id: &str, bot_id: &str) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM memberships m JOIN bots b ON b.id = m.bot_id
                       WHERE m.group_id = ?1 AND m.bot_id = ?2 AND b.deleted_at IS NULL)
             OR EXISTS(SELECT 1 FROM groups g JOIN bots b ON b.id = g.dm_bot_id
                       WHERE g.id = ?1 AND g.dm_bot_id = ?2 AND b.deleted_at IS NULL)",
        params![group_id, bot_id],
        |r| r.get(0),
    )
}

fn bot_name(conn: &Connection, bot_id: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row("SELECT name FROM bots WHERE id = ?1", [bot_id], |r| {
        r.get(0)
    })
    .optional()
}

fn load_image(
    conn: &Connection,
    group_id: &str,
    image_id: &str,
) -> rusqlite::Result<Option<ImageAttachment>> {
    conn.query_row(
        "SELECT id, mime, size_bytes, width, height, alt, sha256
         FROM image_attachments WHERE id = ?1 AND group_id = ?2",
        params![image_id, group_id],
        |r| {
            let id: String = r.get(0)?;
            let size: i64 = r.get(2)?;
            let width: Option<i64> = r.get(3)?;
            let height: Option<i64> = r.get(4)?;
            Ok(ImageAttachment {
                url: format!("/api/groups/{group_id}/attachments/images/{id}"),
                id,
                mime: r.get(1)?,
                size_bytes: size.max(0) as u64,
                width: width.and_then(|v| u32::try_from(v).ok()),
                height: height.and_then(|v| u32::try_from(v).ok()),
                alt: r.get(5)?,
                sha256: r.get(6)?,
            })
        },
    )
    .optional()
}

/// Why a card could not be posted (after body validation).
enum PostRefusal {
    BotNotInGroup,
    ImageNotFound,
    ThreadNotFound,
    BadThreadRoot,
}

impl PostRefusal {
    fn response(&self) -> Response {
        match self {
            Self::BotNotInGroup => coded(
                StatusCode::BAD_REQUEST,
                "bot_not_in_group",
                host_text::BOT_NOT_IN_GROUP,
            ),
            Self::ImageNotFound => {
                error_response(StatusCode::NOT_FOUND, host_text::IMAGE_ATTACHMENT_NOT_FOUND)
            }
            Self::ThreadNotFound => coded(
                StatusCode::NOT_FOUND,
                "thread_not_found",
                "thread_not_found",
            ),
            Self::BadThreadRoot => coded(
                StatusCode::BAD_REQUEST,
                "bad_thread_root",
                "bad_thread_root",
            ),
        }
    }

    fn code(&self) -> &'static str {
        match self {
            Self::BotNotInGroup => "bot_not_in_group",
            Self::ImageNotFound => "image_attachment_not_found",
            Self::ThreadNotFound => "thread_not_found",
            Self::BadThreadRoot => "bad_thread_root",
        }
    }
}

fn check_thread(
    conn: &Connection,
    group_id: &str,
    root: Option<&str>,
) -> rusqlite::Result<Result<Option<String>, PostRefusal>> {
    match root {
        None => Ok(Ok(None)),
        Some(root) => Ok(match threads::validate_thread_root(conn, group_id, root)? {
            Ok(valid) => Ok(Some(valid)),
            Err(threads::ThreadRootError::NotFound) => Err(PostRefusal::ThreadNotFound),
            Err(threads::ThreadRootError::NestedReply) => Err(PostRefusal::BadThreadRoot),
        }),
    }
}

/// Builds a gallery card. `thread` is the resolved thread root.
fn gallery_component(
    conn: &Connection,
    group_id: &str,
    body: &CreateGallery,
    task_id: Option<&str>,
) -> rusqlite::Result<Result<(Component, String), PostRefusal>> {
    if !bot_in_group(conn, group_id, body.bot_id.trim())? {
        return Ok(Err(PostRefusal::BotNotInGroup));
    }
    let _ = validate_gallery(body);
    let mut items = Vec::new();
    for item in &body.items {
        let Some(image) = load_image(conn, group_id, item.image_id.trim())? else {
            return Ok(Err(PostRefusal::ImageNotFound));
        };
        items.push(GalleryItem {
            image,
            alt: item.alt.clone(),
            caption: item.caption.clone(),
        });
    }
    let name = bot_name(conn, body.bot_id.trim())?.unwrap_or_default();
    Ok(Ok((
        Component::Gallery {
            fallback_text: body.fallback_text.clone(),
            bot_id: body.bot_id.trim().to_string(),
            bot_name: name.clone(),
            task_id: task_id.map(str::to_string),
            title: body.title.clone(),
            items,
        },
        name,
    )))
}

fn option_board_component(
    conn: &Connection,
    group_id: &str,
    body: &CreateOptionBoard,
    task_id: Option<&str>,
) -> rusqlite::Result<Result<(Component, String), PostRefusal>> {
    if !bot_in_group(conn, group_id, body.bot_id.trim())? {
        return Ok(Err(PostRefusal::BotNotInGroup));
    }
    let name = bot_name(conn, body.bot_id.trim())?.unwrap_or_default();
    Ok(Ok((
        Component::OptionBoard {
            fallback_text: body.fallback_text.clone(),
            bot_id: body.bot_id.trim().to_string(),
            bot_name: name.clone(),
            task_id: task_id.map(str::to_string),
            question: body.question.clone(),
            options: body.options.clone(),
            multi: body.multi,
            answer: None,
            answered_at: None,
            answered_by: None,
            answered_by_user_id: None,
        },
        name,
    )))
}

/// Inserts the delivery row and the card row. Returns the card id.
#[allow(clippy::too_many_arguments)]
fn insert_card(
    conn: &Connection,
    group_id: &str,
    component: &Component,
    bot_name: &str,
    task_id: Option<&str>,
    thread_root_id: Option<&str>,
    now: &str,
) -> rusqlite::Result<String> {
    let id = new_id();
    let fallback = component.fallback_text().unwrap_or("").to_string();
    let bot_id = component.bot_id().unwrap_or("").to_string();
    let kind = match component {
        Component::Gallery { .. } => "gallery",
        _ => "option_board",
    };
    let tx = conn.unchecked_transaction()?;
    tx.execute(
        "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at)
         VALUES (?1, ?2, ?3, ?4, '', 0, ?5)",
        params![id, group_id, task_id.unwrap_or(""), fallback, now],
    )?;
    tx.execute(
        "INSERT INTO component_cards (id, group_id, kind, bot_id, bot_name, task_id, thread_root_id,
                                      original_fallback, component, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
        params![
            id,
            group_id,
            kind,
            bot_id,
            bot_name,
            task_id,
            thread_root_id,
            fallback,
            serde_json::to_string(component).expect("component serialises"),
            now
        ],
    )?;
    tx.commit()?;
    Ok(id)
}

struct CardRow {
    id: String,
    group_id: String,
    bot_id: String,
    bot_name: String,
    task_id: Option<String>,
    thread_root_id: Option<String>,
    original_fallback: String,
    component: Component,
    created_at: String,
    answered_at: Option<String>,
    follow_up_skipped: Option<String>,
}

fn row_to_card(r: &rusqlite::Row<'_>) -> rusqlite::Result<CardRow> {
    let raw: String = r.get(7)?;
    let component = serde_json::from_str(&raw).map_err(|e| {
        rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(e))
    })?;
    Ok(CardRow {
        id: r.get(0)?,
        group_id: r.get(1)?,
        bot_id: r.get(2)?,
        bot_name: r.get(3)?,
        task_id: r.get(4)?,
        thread_root_id: r.get(5)?,
        original_fallback: r.get(6)?,
        component,
        created_at: r.get(8)?,
        answered_at: r.get(9)?,
        follow_up_skipped: r.get(10)?,
    })
}

const CARD_SELECT: &str = "SELECT id, group_id, bot_id, bot_name, task_id, thread_root_id,
        original_fallback, component, created_at, answered_at, follow_up_skipped
 FROM component_cards";

fn load_card(conn: &Connection, id: &str) -> rusqlite::Result<Option<CardRow>> {
    conn.query_row(&format!("{CARD_SELECT} WHERE id = ?1"), [id], row_to_card)
        .optional()
}

fn card_event(card: &CardRow) -> Value {
    let mut ev = ComponentDelivery::new(
        card.id.clone(),
        card.created_at.clone(),
        card.thread_root_id.clone(),
        card.component.clone(),
    );
    ev.follow_up_skipped = card.follow_up_skipped.clone();
    // Keep the stored attribution even if the component lacks it.
    if ev.bot_id.is_none() {
        ev.bot_id = Some(card.bot_id.clone());
    }
    if ev.bot_name.is_none() {
        ev.bot_name = Some(card.bot_name.clone());
    }
    serde_json::to_value(&ev).expect("card serialises")
}

async fn read_body(req: Request) -> Result<Vec<u8>, Box<Response>> {
    to_bytes(req.into_body(), MAX_CARD_BODY)
        .await
        .map(|b| b.to_vec())
        .map_err(|_| Box::new(bad("bad_request")))
}

enum Kind {
    Gallery,
    OptionBoard,
}

async fn create_card(
    state: AppState,
    user: CurrentUser,
    group_id: String,
    req: Request,
    kind: Kind,
) -> Response {
    {
        let conn = lock_db(&state);
        match group_access(&conn, &group_id, &user) {
            Ok(Ok(())) => {}
            Ok(Err(r)) => return r,
            Err(e) => return db_error(e),
        }
    }
    let bytes = match read_body(req).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let value: Value = match serde_json::from_slice(&bytes) {
        Ok(v) => v,
        Err(_) => return bad("bad_request"),
    };
    let conn = lock_db(&state);
    let now = now_rfc3339();
    let (component, name, thread_req) = match kind {
        Kind::Gallery => {
            let Ok(body) = serde_json::from_value::<CreateGallery>(value) else {
                return bad("bad_request");
            };
            if !matches!(bot_in_group(&conn, &group_id, body.bot_id.trim()), Ok(true)) {
                return PostRefusal::BotNotInGroup.response();
            }
            if let Err(e) = validate_gallery(&body) {
                return bad(e.code());
            }
            match gallery_component(&conn, &group_id, &body, None) {
                Ok(Ok(c)) => (c.0, c.1, body.thread_root_id.clone()),
                Ok(Err(r)) => return r.response(),
                Err(e) => return db_error(e),
            }
        }
        Kind::OptionBoard => {
            let Ok(body) = serde_json::from_value::<CreateOptionBoard>(value) else {
                return bad("bad_request");
            };
            match bot_in_group(&conn, &group_id, body.bot_id.trim()) {
                Ok(true) => {}
                Ok(false) => return PostRefusal::BotNotInGroup.response(),
                Err(e) => return db_error(e),
            }
            if let Err(e) = validate_option_board(&body) {
                return bad(e.code());
            }
            match option_board_component(&conn, &group_id, &body, None) {
                Ok(Ok(c)) => (c.0, c.1, body.thread_root_id.clone()),
                Ok(Err(r)) => return r.response(),
                Err(e) => return db_error(e),
            }
        }
    };
    let thread = match check_thread(&conn, &group_id, thread_req.as_deref()) {
        Ok(Ok(t)) => t,
        Ok(Err(r)) => return r.response(),
        Err(e) => return db_error(e),
    };
    let id = match insert_card(
        &conn,
        &group_id,
        &component,
        &name,
        None,
        thread.as_deref(),
        &now,
    ) {
        Ok(id) => id,
        Err(e) => return db_error(e),
    };
    match load_card(&conn, &id) {
        Ok(Some(card)) => {
            (StatusCode::CREATED, crate::extract::Json(card_event(&card))).into_response()
        }
        Ok(None) => error_response(StatusCode::INTERNAL_SERVER_ERROR, "card missing"),
        Err(e) => db_error(e),
    }
}

pub(crate) async fn create_gallery(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(group_id): AxumPath<String>,
    req: Request,
) -> Response {
    create_card(state, user, group_id, req, Kind::Gallery).await
}

pub(crate) async fn create_option_board(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(group_id): AxumPath<String>,
    req: Request,
) -> Response {
    create_card(state, user, group_id, req, Kind::OptionBoard).await
}

fn not_found_board() -> Response {
    coded(
        StatusCode::NOT_FOUND,
        "option_board_not_found",
        "option_board_not_found",
    )
}

/// Starts (or queues) one follow-up task for the posting bro.
fn start_follow_up(
    conn: &Connection,
    card: &CardRow,
    question: &str,
    chosen: &[(String, String)],
    now: &str,
) -> rusqlite::Result<String> {
    let picks = chosen
        .iter()
        .map(|(id, label)| format!("{id}（{label}）"))
        .collect::<Vec<_>>()
        .join("、");
    let prompt = format!("选项板已回答。问题：{question}\n已选：{picks}");
    let in_group: bool = conn.query_row(
        "SELECT dm_bot_id IS NULL FROM groups WHERE id = ?1",
        [&card.group_id],
        |r| r.get(0),
    )?;
    if crate::queue::must_wait(conn, &card.group_id, &card.bot_id)? {
        let message_id = format!("option-board-follow-up:{}", new_id());
        crate::queue::enqueue(
            conn,
            &crate::queue::Line {
                message_id: &message_id,
                group_id: &card.group_id,
                bot_id: &card.bot_id,
                prompt: &prompt,
                body: &prompt,
                in_group,
                single: true,
            },
            now,
        )?;
        conn.execute(
            "UPDATE queued_messages SET thread_root_id = ?2 WHERE message_id = ?1",
            params![message_id, card.thread_root_id],
        )?;
        return Ok(message_id);
    }
    let task_id = new_id();
    conn.execute(
        "INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at, thread_root_id)
         VALUES (?1, ?2, ?3, ?4, 'queued', ?5, ?5, ?6)",
        params![
            task_id,
            card.group_id,
            card.bot_id,
            prompt,
            now,
            card.thread_root_id
        ],
    )?;
    if in_group {
        crate::turns::open_single_round(
            conn,
            &card.group_id,
            &format!("option-board:{}", card.id),
            &prompt,
            (&card.bot_id, &task_id),
            crate::turns::PERSON_DEPTH,
            now,
        )?;
    }
    Ok(task_id)
}

/// `POST /api/option-boards/{id}/answer`
/// Order: 401 -> 404 `option_board_not_found` -> 403 `not_bro_owner` -> 400 -> 409.
pub(crate) async fn answer_option_board(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(board_id): AxumPath<String>,
    req: Request,
) -> Response {
    let card = {
        let conn = lock_db(&state);
        let card = match load_card(&conn, &board_id) {
            Ok(Some(c)) if matches!(c.component, Component::OptionBoard { .. }) => c,
            Ok(_) => return not_found_board(),
            Err(e) => return db_error(e),
        };
        match groups::user_can_see_group(&conn, &card.group_id, &user) {
            Ok(Some(true)) => {}
            Ok(_) => return not_found_board(),
            Err(e) => return db_error(e),
        }
        let owner = match users::owner_of(&conn, &card.bot_id) {
            Ok(o) => o,
            Err(e) => return db_error(e),
        };
        if owner.0.as_deref() != Some(user.0.as_str()) {
            return bros::not_owner(owner);
        }
        card
    };

    let bytes = match read_body(req).await {
        Ok(b) => b,
        Err(r) => return *r,
    };
    let body: AnswerOptionBoard = match serde_json::from_slice(&bytes) {
        Ok(b) => b,
        Err(_) => return bad("bad_request"),
    };
    let Component::OptionBoard {
        options,
        multi,
        question,
        ..
    } = &card.component
    else {
        return not_found_board();
    };
    let (picks, answered_by) = match validate_option_board_answer(options, *multi, &body) {
        Ok(v) => v,
        Err(e) => return bad(e.code()),
    };

    let mut conn = lock_db(&state);
    let tx = match conn.transaction() {
        Ok(t) => t,
        Err(e) => return db_error(e),
    };
    // Re-read under the write transaction so concurrent answers see the first.
    let fresh = match load_card(&tx, &board_id) {
        Ok(Some(c)) => c,
        Ok(None) => return not_found_board(),
        Err(e) => return db_error(e),
    };
    if fresh.answered_at.is_some() {
        return coded(
            StatusCode::CONFLICT,
            "option_board_already_answered",
            "option_board_already_answered",
        );
    }
    let now = now_rfc3339();
    let paused = match bros::is_paused(&tx, &fresh.bot_id) {
        Ok(p) => p,
        Err(e) => return db_error(e),
    };
    let skipped = body.follow_up_skipped(paused);
    let labels: Vec<String> = picks
        .iter()
        .map(|p| {
            options
                .iter()
                .find(|o| o.id.trim() == p)
                .map(|o| o.label.clone())
                .unwrap_or_default()
        })
        .collect();
    let label_refs: Vec<&str> = labels.iter().map(String::as_str).collect();
    let fallback = option_board_answered_fallback(&fresh.original_fallback, &label_refs);
    let mut component = fresh.component.clone();
    if let Component::OptionBoard {
        fallback_text,
        answer,
        answered_at,
        answered_by: by,
        answered_by_user_id,
        ..
    } = &mut component
    {
        *fallback_text = fallback.clone();
        *answer = Some(picks.clone());
        *answered_at = Some(now.clone());
        *by = answered_by.clone();
        *answered_by_user_id = Some(user.0.clone());
    }
    let follow_up_id = if body.wants_follow_up() && !paused {
        let chosen: Vec<(String, String)> =
            picks.iter().cloned().zip(labels.iter().cloned()).collect();
        match start_follow_up(&tx, &fresh, question, &chosen, &now) {
            Ok(id) => Some(id),
            Err(e) => return db_error(e),
        }
    } else {
        None
    };
    let written = tx
        .execute(
            "UPDATE component_cards SET component = ?2, answered_at = ?3, follow_up_skipped = ?4,
                                        follow_up_task_id = ?5
             WHERE id = ?1 AND answered_at IS NULL",
            params![
                board_id,
                serde_json::to_string(&component).expect("component serialises"),
                now,
                skipped,
                follow_up_id
            ],
        )
        .and_then(|n| {
            tx.execute(
                "UPDATE deliveries SET summary = ?2 WHERE id = ?1",
                params![board_id, fallback],
            )?;
            Ok(n)
        });
    match written {
        Ok(0) => {
            return coded(
                StatusCode::CONFLICT,
                "option_board_already_answered",
                "option_board_already_answered",
            )
        }
        Ok(_) => {}
        Err(e) => return db_error(e),
    }
    if let Err(e) = tx.commit() {
        return db_error(e);
    }
    match load_card(&conn, &board_id) {
        Ok(Some(card)) => (StatusCode::OK, crate::extract::Json(card_event(&card))).into_response(),
        Ok(None) => not_found_board(),
        Err(e) => db_error(e),
    }
}

fn load_group_cards(conn: &Connection, group_id: &str) -> rusqlite::Result<Vec<CardRow>> {
    let mut stmt = conn.prepare(&format!("{CARD_SELECT} WHERE group_id = ?1"))?;
    let rows = stmt.query_map([group_id], row_to_card)?;
    rows.collect()
}

/// Adds the additive card fields to delivery events in `values`, hides
/// thread cards from the main list when thread replies are excluded, and
/// adds answered boards whose `answeredAt` is after `since` while their
/// `createdAt` is not.
pub(crate) fn decorate_group_events(
    conn: &Connection,
    group_id: &str,
    which: Cards<'_>,
    include_thread_replies: bool,
    values: &mut Vec<Value>,
) -> rusqlite::Result<()> {
    let cards = load_group_cards(conn, group_id)?;
    if cards.is_empty() {
        return Ok(());
    }
    if !include_thread_replies {
        let hidden: HashSet<&str> = cards
            .iter()
            .filter(|c| c.thread_root_id.is_some())
            .map(|c| c.id.as_str())
            .collect();
        values.retain(|v| {
            !(v["type"] == "delivery" && v["id"].as_str().is_some_and(|id| hidden.contains(id)))
        });
    }
    let present: HashSet<String> = values
        .iter()
        .filter_map(|v| v["id"].as_str().map(str::to_string))
        .collect();
    for card in &cards {
        let wanted = match which {
            Cards::All => false,
            Cards::Since(since) => {
                card.answered_at.as_deref().is_some_and(|a| a > since)
                    && !present.contains(&card.id)
                    && (include_thread_replies || card.thread_root_id.is_none())
            }
            Cards::Only(_) => false,
        };
        if wanted {
            values.push(card_event(card));
        }
    }
    for v in values.iter_mut() {
        if v["type"] != "delivery" {
            continue;
        }
        let Some(id) = v["id"].as_str() else { continue };
        if let Some(card) = cards.iter().find(|c| c.id == id) {
            apply_card(v, card);
        }
    }
    Ok(())
}

fn apply_card(v: &mut Value, card: &CardRow) {
    let ev = card_event(card);
    let Some(obj) = v.as_object_mut() else { return };
    for key in [
        "component",
        "threadRootId",
        "followUpSkipped",
        "botId",
        "botName",
        "summary",
    ] {
        if let Some(val) = ev.get(key) {
            obj.insert(key.to_string(), val.clone());
        }
    }
    obj.insert("path".into(), Value::String(String::new()));
    if card.task_id.is_none() {
        obj.remove("taskId");
    }
}

/// Thread page: add endpoint-posted cards of this thread that have no task,
/// then decorate every card event.
pub(crate) fn decorate_thread_events(
    conn: &Connection,
    group_id: &str,
    root: &str,
    timed: &mut Vec<TimedEvent>,
) -> rusqlite::Result<Vec<(String, Value)>> {
    let cards = load_group_cards(conn, group_id)?;
    let mut out = Vec::new();
    for card in cards
        .iter()
        .filter(|c| c.thread_root_id.as_deref() == Some(root))
    {
        if timed.iter().any(|t| t.id == card.id) {
            continue;
        }
        timed.push(TimedEvent {
            created_at: card.created_at.clone(),
            changed_at: card.created_at.clone(),
            id: card.id.clone(),
            event: Event::Delivery {
                id: card.id.clone(),
                summary: card.component.fallback_text().unwrap_or("").to_string(),
                path: String::new(),
                briefing: false,
                created_at: card.created_at.clone(),
                failure: None,
                needs_setup: None,
                task_id: card.task_id.clone(),
                bot_id: Some(card.bot_id.clone()),
                bot_name: Some(card.bot_name.clone()),
                badge: None,
                failure_code: None,
                failure_detail: None,
            },
        });
    }
    for card in &cards {
        out.push((card.id.clone(), card_event(card)));
    }
    Ok(out)
}

pub(crate) fn apply_thread_cards(values: &mut [Value], cards: &[(String, Value)]) {
    for v in values.iter_mut() {
        if v["type"] != "delivery" {
            continue;
        }
        let Some(id) = v["id"].as_str().map(str::to_string) else {
            continue;
        };
        if let Some((_, ev)) = cards.iter().find(|(cid, _)| *cid == id) {
            let Some(obj) = v.as_object_mut() else {
                continue;
            };
            for key in [
                "component",
                "threadRootId",
                "followUpSkipped",
                "botId",
                "botName",
                "summary",
            ] {
                if let Some(val) = ev.get(key) {
                    obj.insert(key.to_string(), val.clone());
                }
            }
            if ev.get("taskId").is_none() {
                obj.remove("taskId");
            }
        }
    }
}

#[cfg(test)]
static CAPTURED_IGNORED_LOGS: std::sync::Mutex<Vec<(String, String)>> =
    std::sync::Mutex::new(Vec::new());

/// Takes the ignored-directive log lines emitted for one task during tests.
#[cfg(test)]
pub(crate) fn take_ignored_logs(task_id: &str) -> Vec<String> {
    let mut captured = CAPTURED_IGNORED_LOGS.lock().unwrap();
    let mut taken = Vec::new();
    captured.retain(|(id, line)| {
        if id == task_id {
            taken.push(line.clone());
            false
        } else {
            true
        }
    });
    taken
}

fn log_ignored(logs: &mut Vec<String>, task_id: &str, reason: &'static str) {
    let line = ignored_component_log(task_id, reason);
    eprintln!("{line}");
    #[cfg(test)]
    CAPTURED_IGNORED_LOGS
        .lock()
        .unwrap()
        .push((task_id.to_string(), line.clone()));
    logs.push(line);
}

/// Returns the indexes of lines that start (after indentation) a card directive,
/// in order, matching the parser's scan, so passed lines can be stripped.
fn directive_line_indexes(text: &str) -> Vec<usize> {
    let mut out = Vec::new();
    for (i, line) in text.lines().enumerate() {
        let trimmed = line.trim_start();
        let mut rest = trimmed;
        while let Some(r) = rest.strip_prefix('>') {
            rest = r.trim_start();
        }
        let quoted = trimmed.starts_with('>')
            && (rest.starts_with("robroz-gallery:") || rest.starts_with("robroz-option-board:"));
        if quoted
            || trimmed.starts_with("robroz-gallery:")
            || trimmed.starts_with("robroz-option-board:")
        {
            out.push(i);
        }
    }
    out
}

/// Posts cards for directive lines in the final delivered reply and strips
/// the lines that passed. Returns the reply with passed lines removed.
pub(crate) fn process_directives(
    conn: &Connection,
    task_id: &str,
    final_output: &str,
    now: &str,
) -> rusqlite::Result<String> {
    let task: Option<(String, String, Option<String>, bool)> = conn
        .query_row(
            "SELECT group_id, assignee_bot_id, thread_root_id, failure IS NOT NULL FROM tasks WHERE id = ?1",
            [task_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()?;
    let Some((group_id, bot_id, thread_root_id, failed)) = task else {
        return Ok(final_output.to_string());
    };
    if failed {
        return Ok(final_output.to_string());
    }
    let external = crate::delegations::load_tool_outputs(conn, task_id)?;
    let parsed =
        parse_component_directives_with_sources(final_output, external.iter().map(String::as_str));
    if parsed.is_empty() {
        return Ok(final_output.to_string());
    }
    let indexes = directive_line_indexes(final_output);
    let mut logs = Vec::new();
    let mut strip: HashSet<usize> = HashSet::new();
    for (n, item) in parsed.into_iter().enumerate() {
        let line_index = indexes.get(n).copied();
        let directive = match item {
            Ok(d) => d,
            Err(reason) => {
                log_ignored(&mut logs, task_id, reason);
                continue;
            }
        };
        let (built, refusal) = match &directive {
            ComponentDirective::Gallery(body) => {
                if body.bot_id.trim() != bot_id {
                    log_ignored(&mut logs, task_id, "not_bro_owner");
                    continue;
                }
                if let Err(e) = validate_gallery(body) {
                    log_ignored(&mut logs, task_id, e.code());
                    continue;
                }
                match gallery_component(conn, &group_id, body, Some(task_id))? {
                    Ok(c) => (c, None),
                    Err(r) => ((Component::Unknown, String::new()), Some(r)),
                }
            }
            ComponentDirective::OptionBoard(body) => {
                if body.bot_id.trim() != bot_id {
                    log_ignored(&mut logs, task_id, "not_bro_owner");
                    continue;
                }
                if let Err(e) = validate_option_board(body) {
                    log_ignored(&mut logs, task_id, e.code());
                    continue;
                }
                match option_board_component(conn, &group_id, body, Some(task_id))? {
                    Ok(c) => (c, None),
                    Err(r) => ((Component::Unknown, String::new()), Some(r)),
                }
            }
        };
        if let Some(r) = refusal {
            log_ignored(&mut logs, task_id, r.code());
            continue;
        }
        insert_card(
            conn,
            &group_id,
            &built.0,
            &built.1,
            Some(task_id),
            thread_root_id.as_deref(),
            now,
        )?;
        if let Some(i) = line_index {
            strip.insert(i);
        }
    }
    if strip.is_empty() {
        return Ok(final_output.to_string());
    }
    let kept: Vec<&str> = final_output
        .lines()
        .enumerate()
        .filter(|(i, _)| !strip.contains(i))
        .map(|(_, l)| l)
        .collect();
    Ok(kept.join("\n"))
}

/// Card JSON of a group, for decorating thread responses.
pub(crate) fn thread_card_json(
    conn: &Connection,
    group_id: &str,
) -> rusqlite::Result<Vec<(String, Value)>> {
    Ok(load_group_cards(conn, group_id)?
        .iter()
        .map(|c| (c.id.clone(), card_event(c)))
        .collect())
}
