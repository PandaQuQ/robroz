//! `POST /api/groups/{id}/say`: one call for what the person typed.
//! Stores a text message, then queues a task when someone should act:
//! in a DM, its bro; in a group, the member named by a leading `@名字`, and
//! then every member gets one turn in order (see [`crate::turns`]). A group
//! message that names nobody goes to one picked bro instead
//! ([`crate::responder`]). When that bro is busy there (a `queued` or
//! `running` task), the message waits in its queue ([`crate::queue`]) and
//! starts its task when the bro is free. Only `Say.appendToTaskId` (the
//! person pressed "append" on a task card) makes it join that open task
//! instead (see [`crate::follow_ups`]).
//! `/messages` and `/tasks` stay as they are.

use crate::extract::Json;
use crate::extract::Path as AxumPath;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use robroz_contract::{route_mention, Message, MessageKind, Said, Say, Task, TaskState};
use rusqlite::{params, Connection, OptionalExtension};

use crate::responder::{self, Decision, Plan};
use crate::{bros, db_error, error_response, group_exists, lock_db, new_id, now_rfc3339, AppState};

/// The members of a group, in join order: `(bot id, name)`.
fn members(conn: &Connection, group_id: &str) -> rusqlite::Result<Vec<(String, String)>> {
    let mut stmt = conn.prepare(
        "SELECT b.id, b.name FROM memberships m JOIN bots b ON b.id = m.bot_id
         WHERE m.group_id = ?1 ORDER BY m.rowid",
    )?;
    let rows = stmt.query_map([group_id], |r| Ok((r.get(0)?, r.get(1)?)))?;
    rows.collect()
}

/// `(who acts and on what prompt, in a group, picked by the single responder)`.
type Assigned = (Option<(String, String)>, bool, bool);

/// Who should act on `body` in `group_id`, and on what prompt, whether
/// this is a group (where every member then gets a turn, see
/// [`crate::turns`]), and whether the bro was picked by [`crate::responder`]
/// (`single`: then it is the only turn). `picked` only applies when `body`
/// names nobody; a bro that has left the group since is skipped.
fn assignee(
    conn: &Connection,
    group_id: &str,
    body: &str,
    picked: Option<&Decision>,
) -> rusqlite::Result<Assigned> {
    if let Some(bot) = bros::dm_bot(conn, group_id)? {
        if bros::is_paused_or_deleted(conn, &bot)? {
            return Ok((None, false, false));
        }
        return Ok((Some((bot, body.to_string())), false, false));
    }
    let members = members(conn, group_id)?;
    let routed = route_mention(
        body,
        members
            .iter()
            .map(|(id, name)| (id.as_str(), name.as_str())),
    );
    if let Some((ref bot, _)) = routed {
        // Explicit @mention of a paused or deleted bro is not redirected to another bro.
        if bros::is_paused_or_deleted(conn, bot)? {
            return Ok((None, true, false));
        }
        return Ok((routed, true, false));
    }
    if let Some(decision) = picked {
        if members.iter().any(|(id, _)| *id == decision.bot_id)
            && !bros::is_paused_or_deleted(conn, &decision.bot_id)?
        {
            return Ok((
                Some((decision.bot_id.clone(), body.to_string())),
                true,
                true,
            ));
        }
    }
    Ok((None, true, false))
}

/// Pick the answering bro for a group message that names nobody, before the
/// message is stored. The model call (if any) runs off the database lock.
async fn pick_responder(
    state: &AppState,
    group_id: &str,
    text: &str,
) -> rusqlite::Result<Option<Decision>> {
    let (plan, selector) = {
        let conn = lock_db(state);
        let named = route_mention(
            text,
            members(&conn, group_id)?
                .iter()
                .map(|(id, name)| (id.as_str(), name.as_str())),
        )
        .is_some();
        let plan = responder::plan(&conn, state.single_responder, group_id, named)?;
        let selector = match plan {
            Plan::Ask(_) => {
                responder::selector_for(&conn, state.selector.as_ref(), state.model.as_ref())
            }
            _ => None,
        };
        (plan, selector)
    };
    let decision = match plan {
        Plan::Off => return Ok(None),
        Plan::Decided(decision) => decision,
        Plan::Ask(ctx) => {
            let owned = text.to_string();
            let spare = ctx.clone();
            tokio::task::spawn_blocking(move || {
                responder::choose(&ctx, &owned, selector.as_ref(), responder::SELECT_TIMEOUT)
            })
            .await
            .unwrap_or_else(|_| responder::choose(&spare, text, None, responder::SELECT_TIMEOUT))
        }
    };
    decision.log(group_id);
    Ok(Some(decision))
}

pub(crate) async fn say(
    State(state): State<AppState>,
    axum::Extension(user): axum::Extension<crate::users::CurrentUser>,
    AxumPath(group_id): AxumPath<String>,
    Json(input): Json<Say>,
) -> Response {
    let text = input.body.trim().to_string();
    let image_ids = input.image_ids.unwrap_or_default();
    if image_ids.len() > robroz_contract::IMAGE_ATTACHMENTS_PER_MESSAGE_MAX {
        return error_response(
            StatusCode::BAD_REQUEST,
            robroz_contract::host_text::TOO_MANY_IMAGES,
        );
    }
    if text.is_empty() && image_ids.is_empty() {
        return error_response(
            StatusCode::BAD_REQUEST,
            robroz_contract::host_text::NEED_TEXT,
        );
    }
    let requested_thread_root = input.thread_root_id.clone();
    // Pressing "append" names the task, so no bro needs picking.
    let picked = match input.append_to_task_id {
        Some(_) => None,
        None => match pick_responder(&state, &group_id, &text).await {
            Ok(picked) => picked,
            Err(err) => return db_error(err),
        },
    };
    let mut conn = lock_db(&state);
    let result = (|| {
        let tx = conn.transaction()?;
        if !group_exists(&tx, &group_id)? {
            return Ok(Outcome::NoGroup);
        }
        let thread_root_id = match requested_thread_root.as_deref() {
            Some(root_id) => match crate::threads::validate_thread_root(&tx, &group_id, root_id)? {
                Ok(valid) => Some(valid),
                Err(crate::threads::ThreadRootError::NotFound) => return Ok(Outcome::NoThread),
                Err(crate::threads::ThreadRootError::NestedReply) => {
                    return Ok(Outcome::BadThreadRoot);
                }
            },
            None => None,
        };
        let attachments = if image_ids.is_empty() {
            Vec::new()
        } else {
            match crate::images::validate_and_load_for_say(&tx, &group_id, &image_ids)? {
                Ok(list) => list,
                Err(crate::images::ImageSayError::TooManyImages) => {
                    return Ok(Outcome::TooManyImages);
                }
                Err(crate::images::ImageSayError::NotFound) => {
                    return Ok(Outcome::ImageNotFound);
                }
            }
        };
        let now = now_rfc3339();
        let (routed, in_group, single) = assignee(&tx, &group_id, &text, picked.as_ref())?;
        // "Append": the named task must be open and here. An `@名字` does
        // not change the bro. Checked before anything is stored.
        let append = match input.append_to_task_id.as_deref() {
            Some(task_id) => match append_target(&tx, &group_id, task_id)? {
                Some(target) => Some(target),
                None => return Ok(Outcome::AppendClosed),
            },
            None => None,
        };
        let message = Message {
            id: new_id(),
            kind: MessageKind::Text,
            body: text.clone(),
            created_at: now.clone(),
            author_user_id: Some(user.0.clone()),
            author_name: crate::users::load(&tx, &user.0)?.map(|(name, _)| name),
            thread_root_id: thread_root_id.clone(),
            thread_reply_count: None,
            thread_last_reply_at: None,
            images: (!attachments.is_empty()).then_some(attachments.clone()),
        };
        tx.execute(
            "INSERT INTO messages (id, group_id, kind, body, created_at, author_user_id, thread_root_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                message.id,
                group_id,
                message.kind.as_str(),
                message.body,
                now,
                user.0,
                thread_root_id
            ],
        )?;
        if !attachments.is_empty() {
            crate::images::attach_to_message(&tx, &message.id, &attachments)?;
        }
        let mut appended_to_task_id = None;
        let mut queue_id = None;
        // Whether the round names its first bro with `@名字` (all members
        // follow) or is the single responder's (that bro only).
        let mut mention_round = !single;
        let task = match (append, routed) {
            (Some(target), routed) => {
                if bros::is_paused_or_deleted(&tx, &target.bot_id)? {
                    // Follow-up addressed to a paused/deleted bro is stored without attaching.
                    mention_round = false;
                    None
                } else {
                    // A follow-up to the task the person pressed "append" on.
                    let prompt = match routed {
                        Some((_, prompt)) => prompt,
                        None => {
                            mention_round = false;
                            text.clone()
                        }
                    };
                    crate::follow_ups::attach(&tx, &target.id, &message.id, &prompt, &now)?;
                    appended_to_task_id = Some(target.id.clone());
                    Some(Task {
                        id: target.id,
                        assignee_bot_id: target.bot_id,
                        prompt: target.prompt,
                        state: target.state,
                    })
                }
            }
            (None, None) => None,
            (None, Some((bot, prompt))) if crate::queue::must_wait(&tx, &group_id, &bot)? => {
                // Busy: wait in this bro's queue. The round opens when the
                // line leaves it (see `crate::queue::drain`).
                queue_id = Some(crate::queue::enqueue(
                    &tx,
                    &crate::queue::Line {
                        message_id: &message.id,
                        group_id: &group_id,
                        bot_id: &bot,
                        prompt: &prompt,
                        body: &text,
                        in_group,
                        single,
                    },
                    &now,
                )?);
                None
            }
            (None, Some((bot, prompt))) => {
                let task = Task {
                    id: new_id(),
                    assignee_bot_id: bot,
                    prompt,
                    state: TaskState::Queued,
                };
                tx.execute(
                    "INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at, thread_root_id)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7)",
                    params![task.id, group_id, task.assignee_bot_id, task.prompt, task.state.as_str(), now, thread_root_id],
                )?;
                Some(task)
            }
        };
        let mention_only_silent = in_group
            && task.is_none()
            && queue_id.is_none()
            && crate::group_settings::reply_policy(&tx, &group_id)?
                == robroz_contract::ReplyPolicy::MentionOnly;
        if in_group && queue_id.is_none() && !mention_only_silent {
            let mentioned = task
                .as_ref()
                .map(|t| (t.assignee_bot_id.as_str(), t.id.as_str()));
            match mentioned {
                Some(started) if !mention_round => crate::turns::open_single_round(
                    &tx,
                    &group_id,
                    &message.id,
                    &text,
                    started,
                    crate::turns::PERSON_DEPTH,
                    &now,
                )?,
                _ => crate::turns::open_round(
                    &tx,
                    &group_id,
                    &message.id,
                    &text,
                    mentioned,
                    crate::turns::PERSON_DEPTH,
                    &now,
                )?,
            }
        }
        tx.commit()?;
        Ok(Outcome::Said(Box::new(Said {
            message,
            task,
            appended_to_task_id,
            queue_id,
        })))
    })();
    drop(conn);
    match result {
        Ok(Outcome::NoGroup) => error_response(
            StatusCode::NOT_FOUND,
            robroz_contract::host_text::GROUP_NOT_FOUND,
        ),
        Ok(Outcome::NoThread) => error_response(
            StatusCode::NOT_FOUND,
            robroz_contract::host_text::THREAD_NOT_FOUND,
        ),
        Ok(Outcome::BadThreadRoot) => error_response(
            StatusCode::BAD_REQUEST,
            robroz_contract::host_text::BAD_THREAD_ROOT,
        ),
        Ok(Outcome::TooManyImages) => error_response(
            StatusCode::BAD_REQUEST,
            robroz_contract::host_text::TOO_MANY_IMAGES,
        ),
        Ok(Outcome::ImageNotFound) => error_response(
            StatusCode::NOT_FOUND,
            robroz_contract::host_text::IMAGE_ATTACHMENT_NOT_FOUND,
        ),
        Ok(Outcome::AppendClosed) => (
            StatusCode::CONFLICT,
            axum::Json(serde_json::json!({
                "error": "the task to append to is done or is not this bro's task here",
                "code": robroz_contract::error_codes::v03::APPEND_TARGET_CLOSED,
            })),
        )
            .into_response(),
        Ok(Outcome::Said(said)) => (StatusCode::CREATED, Json(said)).into_response(),
        Err(err) => db_error(err),
    }
}

enum Outcome {
    NoGroup,
    NoThread,
    BadThreadRoot,
    TooManyImages,
    ImageNotFound,
    AppendClosed,
    Said(Box<Said>),
}

/// The open task a line with `appendToTaskId` joins.
struct AppendTarget {
    id: String,
    bot_id: String,
    prompt: String,
    state: TaskState,
}

/// `task_id` when a line may join it: a visible task of this group that is
/// not `done`. An `@名字` in the line is ignored for bro selection: the
/// task's bro always wins, even when the name is a different bro.
/// `None` means 409 `append_target_closed`.
fn append_target(
    conn: &Connection,
    group_id: &str,
    task_id: &str,
) -> rusqlite::Result<Option<AppendTarget>> {
    let row: Option<(String, String, String)> = conn
        .query_row(
            "SELECT assignee_bot_id, prompt, state FROM tasks
             WHERE id = ?1 AND group_id = ?2 AND turn_hidden = 0",
            params![task_id, group_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((bot_id, prompt, state)) = row else {
        return Ok(None);
    };
    let Some(state) = TaskState::parse(&state).filter(|s| *s != TaskState::Done) else {
        return Ok(None);
    };
    Ok(Some(AppendTarget {
        id: task_id.to_string(),
        bot_id,
        prompt,
        state,
    }))
}
