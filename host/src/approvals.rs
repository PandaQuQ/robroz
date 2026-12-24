//! Approval cards: a bot in the group asks before it deletes, sends or spends.
//! The person approves or denies once, each through its own endpoint.

use std::path::Path;

use crate::extract::Json;
use crate::extract::Path as AxumPath;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use robroz_contract::{
    clean_answered_by, Answer, ApprovalAction, ApprovalDecision, ApprovalExpireCause,
    ApprovalForbidden, ApprovalForbiddenReason, ApprovalReasonCode, ApprovalSummaryKind,
    CreateApproval, Event, ReminderState, APPROVAL_EXPIRED_REASON, APPROVAL_FORBIDDEN,
    APPROVAL_SUMMARY_MAX,
};
use rusqlite::{params, Connection, OptionalExtension};

use crate::users::CurrentUser;
use crate::{
    db_error, error_response, group_exists, lock_db, new_id, now_rfc3339, AppState, TimedEvent,
};

pub(crate) const SCHEMA: &str = "
    CREATE TABLE IF NOT EXISTS approvals (
        id TEXT PRIMARY KEY,
        group_id TEXT NOT NULL,
        bot_id TEXT NOT NULL,
        action TEXT NOT NULL,
        summary TEXT NOT NULL,
        path TEXT,
        decision TEXT,
        created_at TEXT NOT NULL,
        answered_at TEXT
    );
";

/// Approval cards only: confirm cards (`subject_kind` set) live in [`crate::proposals`].
/// Settings-page rule cards have no bro: `botId` / `botName` are the
/// contract's `SETTINGS_APPROVAL_BOT_ID` / `SETTINGS_APPROVAL_BOT_NAME`.
/// Columns 15 and 16 are the bro's owner (v0.2): `NULL` on settings cards.
/// Column 17 is the `reason` code (#180). Column 18 is the expiry cause (#226).
const SELECT: &str = "SELECT a.id, a.bot_id, COALESCE(b.name, CASE WHEN a.bot_id = 'settings' THEN '设置' END), a.action, a.summary, a.path, a.decision, a.created_at, a.answered_at, a.answered_by,
            a.task_id, a.mcp_server, a.mcp_tool, a.reason, a.expires_at, u.id, u.name,
            a.reason_code, a.expire_cause, a.summary_kind, a.subject
     FROM approvals a LEFT JOIN bots b ON b.id = a.bot_id
     LEFT JOIN users u ON b.id IS NOT NULL AND u.id = COALESCE(b.owner_user_id, 'local-admin')
     WHERE (b.id IS NOT NULL OR a.bot_id = 'settings')";
/// Approval cards the owner can see: not a confirm card, and not hidden by
/// auto-review (still being reviewed, or allowed without a card).
const APPROVALS_ONLY: &str =
    "a.subject_kind IS NULL AND (a.review_state IS NULL OR a.review_state = 'blocked')";

fn action_text(action: ApprovalAction) -> &'static str {
    match action {
        ApprovalAction::Delete => "delete",
        ApprovalAction::Send => "send",
        ApprovalAction::Spend => "spend",
        ApprovalAction::Call => "call",
        ApprovalAction::RuleAdd => "rule_add",
        ApprovalAction::RuleDelete => "rule_delete",
        ApprovalAction::Unknown => {
            debug_assert!(false, "host must never emit ApprovalAction::Unknown");
            "unknown"
        }
    }
}

pub(crate) fn decision_text(decision: ApprovalDecision) -> &'static str {
    match decision {
        ApprovalDecision::Approved => "approved",
        ApprovalDecision::Denied => "denied",
    }
}

fn bad_column(column: usize, text: &str) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(
        column,
        rusqlite::types::Type::Text,
        format!("unknown value {text:?}").into(),
    )
}

fn parse_action(text: String) -> rusqlite::Result<ApprovalAction> {
    [
        ApprovalAction::Delete,
        ApprovalAction::Send,
        ApprovalAction::Spend,
        ApprovalAction::Call,
        ApprovalAction::RuleAdd,
        ApprovalAction::RuleDelete,
    ]
    .into_iter()
    .find(|a| action_text(*a) == text)
    .ok_or_else(|| bad_column(3, &text))
}

pub(crate) fn parse_decision(text: String) -> rusqlite::Result<ApprovalDecision> {
    [ApprovalDecision::Approved, ApprovalDecision::Denied]
        .into_iter()
        .find(|d| decision_text(*d) == text)
        .ok_or_else(|| bad_column(6, &text))
}

/// Derive `summaryKind` + `subject` for rows written before #223 added the
/// columns, so existing DB rows also carry structured fields without backfill.
fn derive_legacy_summary(
    action: ApprovalAction,
    summary: &str,
    mcp_server: Option<&str>,
    mcp_tool: Option<&str>,
) -> (Option<ApprovalSummaryKind>, Option<String>) {
    match action {
        ApprovalAction::RuleAdd => (
            Some(ApprovalSummaryKind::RuleAdd),
            Some(summary.to_string()),
        ),
        ApprovalAction::RuleDelete => (
            Some(ApprovalSummaryKind::RuleDelete),
            Some(summary.to_string()),
        ),
        ApprovalAction::Call => {
            let subj = mcp_server
                .zip(mcp_tool)
                .map(|(s, t)| format!("{s}.{t}"))
                .or_else(|| Some(summary.to_string()));
            (Some(ApprovalSummaryKind::McpCall), subj)
        }
        _ => {
            if let Some(rest) = summary.strip_prefix(GATE_PREFIX) {
                let subj =
                    if rest.is_empty() || rest == robroz_contract::host_text::GATE_FALLBACK_LINE {
                        None
                    } else {
                        Some(rest.to_string())
                    };
                (Some(ApprovalSummaryKind::ExternalWrite), subj)
            } else {
                (Some(ApprovalSummaryKind::Custom), Some(summary.to_string()))
            }
        }
    }
}

fn event_from_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<Event> {
    let action = parse_action(row.get(3)?)?;
    let decision: Option<String> = row.get(6)?;
    let decision = decision.map(parse_decision).transpose()?;
    let reason: Option<String> = row.get(13)?;
    let answered_at: Option<String> = row.get(8)?;
    let reason_code = row
        .get::<_, Option<String>>(17)?
        .as_deref()
        .and_then(ApprovalReasonCode::parse);
    let (status, expired_at, expire_cause) = crate::review::expiry::card_status(
        decision,
        reason.as_deref(),
        reason_code,
        answered_at.as_deref(),
        row.get::<_, Option<String>>(18)?.as_deref(),
    );
    let summary: String = row.get(4)?;
    let mcp_server: Option<String> = row.get(11)?;
    let mcp_tool: Option<String> = row.get(12)?;
    let stored_kind = row
        .get::<_, Option<String>>(19)?
        .as_deref()
        .and_then(ApprovalSummaryKind::parse);
    let stored_subject: Option<String> = row.get(20)?;
    let (summary_kind, subject) = match stored_kind {
        Some(kind) => (Some(kind), stored_subject),
        None => derive_legacy_summary(action, &summary, mcp_server.as_deref(), mcp_tool.as_deref()),
    };
    Ok(Event::Approval {
        id: row.get(0)?,
        bot_id: row.get(1)?,
        bot_name: row.get(2)?,
        action,
        summary,
        path: row.get(5)?,
        decision,
        created_at: row.get(7)?,
        answered_at,
        answered_by: row.get(9)?,
        task_id: row.get(10)?,
        mcp_server,
        mcp_tool,
        reason,
        expires_at: row.get(14)?,
        owner_user_id: row.get(15)?,
        owner_name: row.get(16)?,
        reason_code,
        // v0.3 (#226): written on every approval card.
        status: Some(status),
        expired_at,
        expire_cause,
        // v0.3 (#223): structured summary kind + subject; summary stays intact.
        summary_kind,
        subject,
    })
}

fn load(conn: &Connection, id: &str) -> rusqlite::Result<Option<Event>> {
    conn.query_row(
        &format!("{SELECT} AND a.id = ?1 AND {APPROVALS_ONLY}"),
        [id],
        event_from_row,
    )
    .optional()
}

/// Pending (unanswered, non-expired) settings-page rule confirmation cards
/// (`rule_add` / `rule_delete`), oldest first.
pub(crate) fn list_pending_rule_cards(
    conn: &Connection,
    now: &str,
) -> rusqlite::Result<Vec<Event>> {
    let mut stmt = conn.prepare(&format!(
        "{SELECT} AND a.group_id = ?1 AND a.action IN ('rule_add', 'rule_delete')
         AND a.decision IS NULL
         AND (a.expires_at IS NULL OR a.expires_at > ?2)
         AND {APPROVALS_ONLY}
         ORDER BY a.created_at, a.rowid"
    ))?;
    let rows = stmt.query_map(
        params![crate::review::rules::SETTINGS_GROUP, now],
        event_from_row,
    )?;
    rows.collect()
}

/// `GET /api/approvals/{id}`: one approval card the owner can see, in the
/// same shape as in events. Settings-page rule cards are also listed by
/// `GET /api/settings/review-rules/pending`.
pub(crate) async fn get_approval(
    State(state): State<AppState>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    match load_settled_or_open(&conn, &id) {
        Ok(Some(event)) => (StatusCode::OK, Json(event)).into_response(),
        Ok(None) => error_response(
            StatusCode::NOT_FOUND,
            robroz_contract::host_text::APPROVAL_NOT_FOUND,
        ),
        Err(err) => db_error(err),
    }
}

/// A card by id, unless it is still under review. Cards auto-review allowed
/// (never shown) are included, so `GET` reads them and answering them is 409.
pub(crate) fn load_settled_or_open(conn: &Connection, id: &str) -> rusqlite::Result<Option<Event>> {
    let pending = conn
        .query_row(
            "SELECT review_state = 'pending' FROM approvals WHERE id = ?1",
            [id],
            |r| r.get::<_, Option<bool>>(0),
        )
        .optional()?;
    if pending == Some(Some(true)) {
        return Ok(None);
    }
    load_any(conn, id)
}

/// Any approval card, including ones auto-review has hidden.
pub(crate) fn load_any(conn: &Connection, id: &str) -> rusqlite::Result<Option<Event>> {
    conn.query_row(
        &format!("{SELECT} AND a.id = ?1 AND a.subject_kind IS NULL"),
        [id],
        event_from_row,
    )
    .optional()
}

/// Approval events for one group, for the events stream.
pub(crate) fn timed_events(conn: &Connection, group_id: &str) -> rusqlite::Result<Vec<TimedEvent>> {
    let mut stmt = conn.prepare(&format!(
        "{SELECT} AND (a.group_id = ?1 OR a.origin_group_id = ?1) AND {APPROVALS_ONLY}"
    ))?;
    let rows = stmt.query_map([group_id], |row| {
        let id: String = row.get(0)?;
        let created_at: String = row.get(7)?;
        let answered_at: Option<String> = row.get(8)?;
        let changed_at = answered_at.unwrap_or_else(|| created_at.clone());
        Ok(TimedEvent {
            created_at,
            changed_at,
            id,
            event: event_from_row(row)?,
        })
    })?;
    rows.collect()
}

/// Reminder lines in DM `?1` (v0.2): every shown approval card of that
/// DM's bro that sits in a group (not a DM), when the DM is the owner's.
/// Cards of a deleted group stay, named from `group_tombstones`.
/// Shared by [`reminder_events`] and unread ([`crate::unread`]).
pub(crate) const REMINDERS_FROM: &str = "FROM approvals a
     JOIN groups d ON d.id = ?1 AND d.dm_bot_id = a.bot_id
     JOIN bots b ON b.id = a.bot_id
     LEFT JOIN groups g ON g.id = a.group_id
     LEFT JOIN group_tombstones t ON t.id = a.group_id
     JOIN users u ON u.id = COALESCE(b.owner_user_id, 'local-admin')
     WHERE d.dm_user_id = u.id AND a.subject_kind IS NULL
       AND ((g.id IS NOT NULL AND g.dm_bot_id IS NULL) OR (g.id IS NULL AND t.id IS NOT NULL))
       AND (a.review_state IS NULL OR a.review_state = 'blocked')";

/// `id` of the reminder line for approval card `approval_id`.
pub(crate) fn reminder_id(approval_id: &str) -> String {
    format!("reminder:{approval_id}")
}

fn reminder_state(decision: Option<&str>, reason: Option<&str>) -> ReminderState {
    match decision {
        None => ReminderState::Waiting,
        Some("approved") => ReminderState::Approved,
        Some(_) if reason == Some(APPROVAL_EXPIRED_REASON) => ReminderState::Expired,
        Some(_) => ReminderState::Denied,
    }
}

/// `approval_reminder` events for a DM; empty for any other group. A
/// reminder changes when its card does (`answeredAt`), so the DM stream
/// pushes it again with the outcome.
pub(crate) fn reminder_events(
    conn: &Connection,
    group_id: &str,
) -> rusqlite::Result<Vec<TimedEvent>> {
    let mut stmt = conn.prepare(&format!(
        "SELECT a.id, a.group_id, COALESCE(g.name, t.name), a.bot_id, b.name, u.id, u.name, a.decision, a.reason,
                a.created_at, a.answered_at
         {REMINDERS_FROM}"
    ))?;
    let rows = stmt.query_map([group_id], |row| {
        let approval_id: String = row.get(0)?;
        let created_at: String = row.get(9)?;
        let answered_at: Option<String> = row.get(10)?;
        let decision: Option<String> = row.get(7)?;
        let reason: Option<String> = row.get(8)?;
        let id = reminder_id(&approval_id);
        Ok(TimedEvent {
            changed_at: answered_at.clone().unwrap_or_else(|| created_at.clone()),
            created_at: created_at.clone(),
            id: id.clone(),
            event: Event::ApprovalReminder {
                id,
                approval_id,
                group_id: row.get(1)?,
                group_name: row.get(2)?,
                bot_id: row.get(3)?,
                bot_name: row.get(4)?,
                owner_user_id: row.get(5)?,
                owner_name: row.get(6)?,
                state: reminder_state(decision.as_deref(), reason.as_deref()),
                created_at,
                answered_at,
            },
        })
    })?;
    rows.collect()
}

/// Trims summary and path; summary is one non-empty line, path is optional.
pub fn validate(
    summary: &str,
    path: Option<&str>,
) -> Result<(String, Option<String>), &'static str> {
    let summary = summary.trim();
    if summary.is_empty() {
        return Err(robroz_contract::host_text::NEED_ACTION);
    }
    if summary.chars().count() > APPROVAL_SUMMARY_MAX || summary.contains('\n') {
        return Err(robroz_contract::host_text::SUMMARY_ONE_LINE);
    }
    let path = path
        .map(str::trim)
        .filter(|p| !p.is_empty())
        .map(String::from);
    Ok((summary.to_string(), path))
}

/// Where a bro-posted card goes (v0.2): it stays where it was posted. A
/// card in a group also needs the owner's DM with that bro to exist, since
/// that DM shows the card's [`Event::ApprovalReminder`].
fn bro_card_group(conn: &Connection, group_id: &str, bot_id: &str) -> rusqlite::Result<String> {
    if crate::bros::dm_bot(conn, group_id)?.is_none() {
        crate::bros::owner_dm_for(conn, bot_id)?;
    }
    Ok(group_id.to_string())
}

/// What a bro-posted card needs reviewed after the insert, if anything.
struct ToReview {
    id: String,
    action: String,
    rules: Vec<String>,
    reviewer: Option<std::sync::Arc<dyn crate::review::Reviewer>>,
}

/// A bro asks before it deletes, sends or spends. The card goes through
/// auto-review like a task card: with confirmed rules it is reviewed right
/// here (outside the DB lock), allow settles it as `approved` with the
/// reviewer's `reason` and shows no card, block shows it with `reason`.
/// Without rules it is shown at once. Shown cards stay in the group where
/// they were posted; only the bro's owner may answer, and the owner's DM
/// with the bro gets a reminder line.
/// The 201 body is the card as stored after review.
pub(crate) async fn create_approval(
    State(state): State<AppState>,
    AxumPath(group_id): AxumPath<String>,
    Json(body): Json<CreateApproval>,
) -> Response {
    let result = insert_bro_card(&state, &group_id, &body);
    let (id, review) = match result {
        Ok(Ok(v)) => v,
        Ok(Err(response)) => return response,
        Err(err) => return db_error(err),
    };
    if let Some(review) = review {
        let ToReview {
            id: rid,
            action,
            rules,
            reviewer,
        } = review;
        let verdict = match reviewer {
            Some(r) => tokio::task::spawn_blocking(move || {
                crate::review::reviewer::review_with_retry(&*r, &action, &rules)
            })
            .await
            .unwrap_or_else(|_| {
                crate::review::Verdict::Block(crate::review::reviewer::REVIEW_FAILED_REASON.into())
            }),
            None => crate::review::Verdict::Block(crate::review::NO_MODEL_REASON.into()),
        };
        let mut conn = lock_db(&state);
        if let Err(err) = crate::review::apply(
            &mut conn,
            &state.control_root,
            &rid,
            &verdict,
            crate::review::approval_ttl(),
            chrono::Utc::now(),
        ) {
            return db_error(err);
        }
    }
    let conn = lock_db(&state);
    match load_any(&conn, &id) {
        Ok(Some(event)) => (StatusCode::CREATED, Json(event)).into_response(),
        Ok(None) => error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            robroz_contract::host_text::APPROVAL_VANISHED,
        ),
        Err(err) => db_error(err),
    }
}

/// Validate and store a bro-posted card; returns what still needs review.
#[allow(clippy::type_complexity)]
fn insert_bro_card(
    state: &AppState,
    group_id: &str,
    body: &CreateApproval,
) -> rusqlite::Result<Result<(String, Option<ToReview>), Response>> {
    let bot_id = body.bot_id.trim().to_string();
    let conn = lock_db(state);
    {
        if !group_exists(&conn, group_id)? {
            return Ok(Err(error_response(
                StatusCode::NOT_FOUND,
                robroz_contract::host_text::GROUP_NOT_FOUND,
            )));
        }
        let member: i64 = conn.query_row(
            "SELECT COUNT(*) FROM memberships WHERE group_id = ?1 AND bot_id = ?2",
            params![group_id, bot_id],
            |row| row.get(0),
        )?;
        if member == 0 {
            return Ok(Err(error_response(
                StatusCode::BAD_REQUEST,
                robroz_contract::host_text::BOT_NOT_IN_GROUP,
            )));
        }
        if matches!(body.action, ApprovalAction::Unknown) {
            return Ok(Err(error_response(
                StatusCode::BAD_REQUEST,
                robroz_contract::host_text::ACTION_NOT_SUPPORTED,
            )));
        }
        if matches!(
            body.action,
            ApprovalAction::Call | ApprovalAction::RuleAdd | ApprovalAction::RuleDelete
        ) {
            return Ok(Err(error_response(
                StatusCode::BAD_REQUEST,
                robroz_contract::host_text::ACTION_HOST_ONLY,
            )));
        }
        let (summary, path) = match validate(&body.summary, body.path.as_deref()) {
            Ok(clean) => clean,
            Err(message) => return Ok(Err(error_response(StatusCode::BAD_REQUEST, message))),
        };
        let id = new_id();
        let now = now_rfc3339();
        let tx = conn.unchecked_transaction()?;
        let card_group = bro_card_group(&tx, group_id, &bot_id)?;
        let gate = crate::review::open_gate(&tx, &now)?;
        tx.execute(
            "INSERT INTO approvals (id, group_id, bot_id, action, summary, path, decision, created_at, answered_at,
                                    review_state, expires_at, summary_kind, subject)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, NULL, ?8, ?9, ?10, ?11)",
            params![
                id,
                card_group,
                bot_id,
                action_text(body.action),
                summary,
                path,
                now,
                gate.review_state,
                gate.expires_at,
                ApprovalSummaryKind::Custom.as_str(),
                summary,
            ],
        )?;
        tx.commit()?;
        if gate.review_state != crate::review::PENDING {
            return Ok(Ok((id, None)));
        }
        let mut action =
            crate::review::describe(action_text(body.action), &summary, None, None, None);
        if let Some(p) = &path {
            action.push_str(&format!("\nPath: {p}"));
        }
        let review = ToReview {
            action,
            rules: crate::review::rules::texts(&conn)?,
            reviewer: crate::review::reviewer_for(
                &conn,
                state.reviewer.as_ref(),
                state.model.as_ref(),
            ),
            id: id.clone(),
        };
        Ok(Ok((id, Some(review))))
    }
}

/// Blocking kinds that raise an approval card instead of waiting for a
/// takeover. A captcha still needs the person to type, so it is not one.
pub(crate) fn needs_approval(kind: &str) -> bool {
    kind == "external"
}

/// Card text for a task: its first plain line, shortened.
pub(crate) fn gate_summary(prompt: &str) -> String {
    format!("{GATE_PREFIX}{}", gate_line(prompt))
}

const GATE_PREFIX: &str = robroz_contract::host_text::GATE_PREFIX;

/// The task's first plain line, at most 60 characters.
fn gate_line(prompt: &str) -> String {
    own_gate_line(prompt)
        .unwrap_or_else(|| robroz_contract::host_text::GATE_FALLBACK_LINE.to_string())
}

/// [`gate_line`] without the host's fallback: the person's own line, or `None`.
fn own_gate_line(prompt: &str) -> Option<String> {
    prompt
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && robroz_policy::blocking_kind(l).is_none())
        .map(|line| crate::text::clip(line, 60))
}

/// Where a task's approval card goes (v0.2): the task's own group. A task
/// in a group also makes sure the owner's DM with the bro exists, for the
/// reminder line. `None` if the task is unknown.
fn card_group(conn: &Connection, task_id: &str) -> rusqlite::Result<Option<String>> {
    let Some((group_id, bot_id)) = conn
        .query_row(
            "SELECT group_id, assignee_bot_id FROM tasks WHERE id = ?1",
            [task_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    if crate::bros::dm_bot(conn, &group_id)?.is_none() {
        crate::bros::owner_dm_for(conn, &bot_id)?;
    }
    Ok(Some(group_id))
}

/// A blocked task asks before writing outside. The card names the task and
/// the blocking line; answering it resumes or ends that task.
pub(crate) fn gate_task(
    conn: &Connection,
    task_id: &str,
    prompt: &str,
    hash: &str,
    now: &str,
) -> rusqlite::Result<()> {
    let Some(group) = card_group(conn, task_id)? else {
        return Ok(());
    };
    let gate = crate::review::open_gate(conn, now)?;
    let subject = own_gate_line(prompt);
    conn.execute(
        "INSERT INTO approvals (id, group_id, bot_id, action, summary, path, decision, created_at, answered_at, task_id, intent_hash,
                               review_state, expires_at, summary_kind, subject)
         SELECT ?1, ?8, assignee_bot_id, 'send', ?2, NULL, NULL, ?3, NULL, id, ?4, ?6, ?7, ?9, ?10 FROM tasks WHERE id = ?5",
        params![
            new_id(),
            gate_summary(prompt),
            now,
            hash,
            task_id,
            gate.review_state,
            gate.expires_at,
            group,
            ApprovalSummaryKind::ExternalWrite.as_str(),
            subject,
        ],
    )?;
    Ok(())
}

/// An MCP tool call waiting for approval. `action` is `call`; the card
/// carries `mcp_server` and `mcp_tool`.
pub(crate) fn gate_mcp_task(
    conn: &Connection,
    task_id: &str,
    summary: &str,
    hash: &str,
    now: &str,
    server: &str,
    tool: &str,
) -> rusqlite::Result<()> {
    let Some(group) = card_group(conn, task_id)? else {
        return Ok(());
    };
    let gate = crate::review::open_gate(conn, now)?;
    let subject = format!("{server}.{tool}");
    conn.execute(
        "INSERT INTO approvals (id, group_id, bot_id, action, summary, path, decision, created_at, answered_at, task_id, intent_hash, mcp_server, mcp_tool,
                               review_state, expires_at, summary_kind, subject)
         SELECT ?1, ?10, assignee_bot_id, 'call', ?2, NULL, NULL, ?3, NULL, id, ?4, ?5, ?6, ?8, ?9, ?11, ?12 FROM tasks WHERE id = ?7",
        params![
            new_id(),
            summary,
            now,
            hash,
            server,
            tool,
            task_id,
            gate.review_state,
            gate.expires_at,
            group,
            ApprovalSummaryKind::McpCall.as_str(),
            subject,
        ],
    )?;
    Ok(())
}

fn is_mcp_card(event: &Event) -> bool {
    matches!(
        event,
        Event::Approval {
            action: ApprovalAction::Call,
            ..
        }
    )
}

fn gate_of(conn: &Connection, id: &str) -> rusqlite::Result<Option<(String, String)>> {
    Ok(conn
        .query_row(
            "SELECT task_id, intent_hash FROM approvals WHERE id = ?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                ))
            },
        )
        .optional()?
        .and_then(|(task, hash)| task.zip(hash)))
}

/// Apply the answer to the task, only if it is still blocked on that line
/// (a takeover through `/resume` may have moved it on already).
fn settle_task(
    conn: &Connection,
    task_id: &str,
    hash: &str,
    decision: ApprovalDecision,
    failure: Option<&crate::failure::Failure>,
) -> rusqlite::Result<()> {
    // Denied is done without the work: say so, so the card is not a green "done".
    // A task split by the Router ends whole: 「没写出结果」.
    let routed = decision == ApprovalDecision::Denied && crate::router::clear(conn, task_id)?;
    use crate::failure::Failure;
    let (next, failure) = match decision {
        ApprovalDecision::Approved => ("queued", None),
        ApprovalDecision::Denied if routed => ("done", Some(Failure::no_result())),
        ApprovalDecision::Denied if failure.is_some() => ("done", failure.cloned()),
        ApprovalDecision::Denied => {
            let prompt: String =
                conn.query_row("SELECT prompt FROM tasks WHERE id = ?1", [task_id], |r| {
                    r.get(0)
                })?;
            (
                "done",
                Some(Failure::denied_line(
                    &gate_line(&prompt),
                    own_gate_line(&prompt).as_deref(),
                )),
            )
        }
    };
    conn.execute(
        "UPDATE tasks SET state = ?1, container_up = 0, updated_at = ?2, failure = ?5, failure_data = ?6,
                          intent_kind = NULL, intent_line = NULL, intent_hash = NULL
         WHERE id = ?3 AND state = 'blocked' AND intent_hash = ?4",
        params![
            next,
            now_rfc3339(),
            task_id,
            hash,
            failure.as_ref().map(|f| f.text.as_str()),
            failure.as_ref().map(Failure::json)
        ],
    )?;
    Ok(())
}

/// How [`settle`] answers a card. `Default` is a plain answer from the owner.
pub(crate) struct Settlement<'a> {
    pub decision: ApprovalDecision,
    /// The client-reported `answeredBy`. `None` for auto-review and expiry.
    pub by: Option<&'a str>,
    /// Written to the card's `reason` when set.
    pub reason: Option<&'a str>,
    /// Written to the card's `reasonCode` when set.
    pub reason_code: Option<ApprovalReasonCode>,
    /// Written to the card's `expire_cause` when set (expiry only).
    pub expire_cause: Option<ApprovalExpireCause>,
    /// The task's `failure` on deny. `None`: 「你拒绝了：…」.
    pub failure: Option<crate::failure::Failure>,
    /// Only settle a card in this review state (`pending` for auto-review).
    /// `None`: only a card the owner can see.
    pub from_review: Option<&'a str>,
    /// New review state, when set.
    pub to_review: Option<&'a str>,
}

impl Default for Settlement<'_> {
    fn default() -> Self {
        Self {
            decision: ApprovalDecision::Denied,
            by: None,
            reason: None,
            reason_code: None,
            expire_cause: None,
            failure: None,
            from_review: None,
            to_review: None,
        }
    }
}

/// Answer one approval card and move what it gates: the task (marker, then
/// `queued`, or `done` with `failure`), the MCP call, or the rule list.
/// The owner's approve and deny, auto-review's allow, and expiry all go
/// through here. `Err` is `(status, message)` and leaves the card open.
pub(crate) fn settle(
    conn: &mut Connection,
    control_root: &Path,
    id: &str,
    card: &Event,
    how: &Settlement<'_>,
) -> rusqlite::Result<Result<(), (StatusCode, &'static str)>> {
    let decision = how.decision;
    let gate = gate_of(conn, id)?;
    let mcp = is_mcp_card(card);
    // Marker first: if it can't be written nothing changes and the card stays open.
    if let (Some((task_id, hash)), ApprovalDecision::Approved) = (&gate, decision) {
        if mcp {
            if let Err(err) = crate::mcp_tools::mark_approved(&control_root.join(task_id)) {
                eprintln!("approve {id}: mcp pending for {task_id}: {err}");
                return Ok(Err((
                    StatusCode::INTERNAL_SERVER_ERROR,
                    robroz_contract::host_text::APPROVE_CONTINUE_MARKER_FAILED,
                )));
            }
        } else if let Err(err) = robroz_runner::append_takeover(&control_root.join(task_id), hash) {
            eprintln!("approve {id}: takeover for {task_id}: {err}");
            return Ok(Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                robroz_contract::host_text::APPROVE_TAKEOVER_MARKER_FAILED,
            )));
        }
    }
    let now = now_rfc3339();
    let tx = conn.transaction()?;
    let changed = tx.execute(
        "UPDATE approvals SET decision = ?1, answered_at = ?2, answered_by = ?4,
                              reason = COALESCE(?5, reason), review_state = COALESCE(?7, review_state),
                              reason_code = COALESCE(?8, reason_code),
                              expire_cause = COALESCE(?9, expire_cause)
         WHERE id = ?3 AND decision IS NULL
           AND ((?6 IS NULL AND (review_state IS NULL OR review_state = 'blocked')) OR review_state = ?6)",
        params![
            decision_text(decision),
            now,
            id,
            how.by,
            how.reason,
            how.from_review,
            how.to_review,
            how.reason_code.map(ApprovalReasonCode::as_str),
            how.expire_cause.map(crate::review::expiry::cause_text)
        ],
    )?;
    if changed == 0 {
        return Ok(Err((
            StatusCode::CONFLICT,
            robroz_contract::host_text::ALREADY_ANSWERED,
        )));
    }
    if let Some((task_id, hash)) = &gate {
        if mcp {
            match decision {
                ApprovalDecision::Approved => {
                    crate::mcp_tools::queue_approved(&tx, task_id, hash, &now)?;
                }
                ApprovalDecision::Denied if crate::router::clear(&tx, task_id)? => {
                    // A split task ends whole: 「没写出结果」, no 「未执行」 delivery.
                    crate::router::end_denied(&tx, task_id, hash, &now)?;
                    let _ = crate::mcp_tools::remove_pending(&control_root.join(task_id));
                }
                ApprovalDecision::Denied => {
                    use crate::failure::Failure;
                    let failure = match &how.failure {
                        Some(f) => f.clone(),
                        None => match card {
                            Event::Approval {
                                mcp_server: Some(s),
                                mcp_tool: Some(tool),
                                ..
                            } => Failure::denied_tool(s, tool),
                            Event::Approval { summary, .. } => Failure::denied_card(summary),
                            _ => Failure::denied_card(
                                robroz_contract::host_text::DENIED_MCP_FALLBACK,
                            ),
                        },
                    };
                    crate::mcp_tools::finish_denied(&tx, task_id, hash, &failure, &now)?;
                    let _ = crate::mcp_tools::remove_pending(&control_root.join(task_id));
                }
            }
        } else {
            settle_task(&tx, task_id, hash, decision, how.failure.as_ref())?;
        }
    }
    if decision == ApprovalDecision::Approved {
        crate::review::rules::apply_confirmed(&tx, id, &now)?;
    }
    tx.commit()?;
    Ok(Ok(()))
}

/// Who may answer card `id` (v0.2): the bro's owner; on a settings card
/// (no bro) an admin. `Err((ownerUserId, ownerName))` when `user` may not.
/// An unknown card is `Ok` here and 404 later.
/// `(ownerUserId, ownerName)` of a card the caller may not answer.
type NotYours = (Option<String>, Option<String>);

fn may_answer(
    conn: &Connection,
    id: &str,
    user: &CurrentUser,
) -> rusqlite::Result<Result<(), NotYours>> {
    let row = conn
        .query_row(
            "SELECT a.bot_id, b.id, COALESCE(b.owner_user_id, 'local-admin'), u.name
             FROM approvals a LEFT JOIN bots b ON b.id = a.bot_id
             LEFT JOIN users u ON u.id = COALESCE(b.owner_user_id, 'local-admin')
             WHERE a.id = ?1",
            [id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            },
        )
        .optional()?;
    Ok(match row {
        None => Ok(()),
        Some((_, Some(_), owner, name)) if owner != user.0 => Err((Some(owner), name)),
        Some((_, Some(_), _, _)) => Ok(()),
        Some((bot, None, _, _)) if bot == robroz_contract::SETTINGS_APPROVAL_BOT_ID => {
            if crate::users::is_admin(conn, &user.0)? {
                Ok(())
            } else {
                Err((None, None))
            }
        }
        Some(_) => Ok(()),
    })
}

/// 403 [`ApprovalForbidden`] body.
fn forbidden(reason: ApprovalForbiddenReason, owner: (Option<String>, Option<String>)) -> Response {
    let error = match reason {
        ApprovalForbiddenReason::NotOwner => robroz_contract::NOT_BRO_OWNER,
        ApprovalForbiddenReason::Decided => robroz_contract::host_text::ALREADY_ANSWERED,
        ApprovalForbiddenReason::Expired => APPROVAL_EXPIRED_REASON,
    };
    (
        StatusCode::FORBIDDEN,
        Json(ApprovalForbidden {
            error: error.to_string(),
            code: APPROVAL_FORBIDDEN.to_string(),
            reason,
            owner_user_id: owner.0,
            owner_name: owner.1,
        }),
    )
        .into_response()
}

fn owner_of(card: &Event) -> (Option<String>, Option<String>) {
    match card {
        Event::Approval {
            owner_user_id,
            owner_name,
            ..
        } => (owner_user_id.clone(), owner_name.clone()),
        _ => (None, None),
    }
}

/// `decided` or `expired` for a card that already has a decision.
fn settled_reason(card: &Event) -> ApprovalForbiddenReason {
    match card {
        Event::Approval { reason, .. } if reason.as_deref() == Some(APPROVAL_EXPIRED_REASON) => {
            ApprovalForbiddenReason::Expired
        }
        _ => ApprovalForbiddenReason::Decided,
    }
}

fn past(expires_at: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(expires_at)
        .is_ok_and(|at| at.with_timezone(&chrono::Utc) <= chrono::Utc::now())
}

/// One answer per card, and only from the bro's owner. Non-owner, already
/// decided, and expired are 403 [`ApprovalForbidden`] with `reason`
/// `not_owner` / `decided` / `expired`; the first answer stands.
///
/// A card raised by a blocked task also moves that task: approve writes the
/// takeover marker and queues it again, deny ends it as done (no result).
fn decide(
    state: &AppState,
    user: &CurrentUser,
    id: &str,
    decision: ApprovalDecision,
    body: &[u8],
) -> Response {
    let by = match answered_by(body) {
        Ok(by) => by,
        Err((status, message)) => return error_response(status, message),
    };
    let mut conn = lock_db(state);
    let result = (|| {
        if let Err(owner) = may_answer(&conn, id, user)? {
            return Ok(Err(forbidden(ApprovalForbiddenReason::NotOwner, owner)));
        }
        // A confirm card answers the same way but settles what a bro proposed.
        if crate::proposals::is_confirm(&conn, id)? {
            return Ok(
                crate::proposals::answer(&mut conn, id, decision, by.as_deref())?
                    .map_err(|(status, message)| error_response(status, message)),
            );
        }
        let Some(card) = load_settled_or_open(&conn, id)? else {
            return Ok(Err(error_response(
                StatusCode::NOT_FOUND,
                robroz_contract::host_text::APPROVAL_NOT_FOUND,
            )));
        };
        if matches!(
            card,
            Event::Approval {
                decision: Some(_),
                ..
            }
        ) {
            return Ok(Err(forbidden(settled_reason(&card), owner_of(&card))));
        }
        // Past `expiresAt` but not swept yet: expire it now, the same way
        // the review pass does, and refuse the answer.
        if let Event::Approval {
            expires_at: Some(at),
            ..
        } = &card
        {
            if past(at) {
                let _ = settle(
                    &mut conn,
                    &state.control_root,
                    id,
                    &card,
                    &crate::review::expiry::timeout_settlement(),
                )?;
                return Ok(Err(forbidden(
                    ApprovalForbiddenReason::Expired,
                    owner_of(&card),
                )));
            }
        }
        // Its task ended or moved on, but the sweep has not closed it yet:
        // close it now as `superseded` and refuse the answer.
        if crate::review::expiry::is_superseded(&conn, id)? {
            crate::review::expiry::close_superseded(&conn, id, &now_rfc3339())?;
            return Ok(Err(forbidden(
                ApprovalForbiddenReason::Expired,
                owner_of(&card),
            )));
        }
        let settled = settle(
            &mut conn,
            &state.control_root,
            id,
            &card,
            &Settlement {
                decision,
                by: by.as_deref(),
                ..Settlement::default()
            },
        )?;
        if let Err((status, message)) = settled {
            if status == StatusCode::CONFLICT {
                // Lost a race: someone (or expiry) answered first.
                let now = load_any(&conn, id)?.unwrap_or(card);
                return Ok(Err(forbidden(settled_reason(&now), owner_of(&now))));
            }
            return Ok(Err(error_response(status, message)));
        }
        Ok(Ok(load(&conn, id)?.expect("approval exists")))
    })();
    drop(conn);
    match result {
        Ok(Ok(event)) => (StatusCode::OK, Json(event)).into_response(),
        Ok(Err(response)) => response,
        Err(err) => db_error(err),
    }
}

/// The optional `{"answeredBy"}` body. Empty body is the old request.
/// Errors are `(status, message)`.
fn answered_by(body: &[u8]) -> Result<Option<String>, (StatusCode, &'static str)> {
    if body.iter().all(u8::is_ascii_whitespace) {
        return Ok(None);
    }
    let answer: Answer = serde_json::from_slice(body).map_err(|_| {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            robroz_contract::host_text::BAD_REQUEST_FORMAT,
        )
    })?;
    clean_answered_by(answer.answered_by.as_deref()).map_err(|m| (StatusCode::BAD_REQUEST, m))
}

pub(crate) async fn approve(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    decide(&state, &user, &id, ApprovalDecision::Approved, &body)
}

pub(crate) async fn deny(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(id): AxumPath<String>,
    body: Bytes,
) -> Response {
    decide(&state, &user, &id, ApprovalDecision::Denied, &body)
}

#[cfg(test)]
mod tests {
    use super::validate;

    #[test]
    fn summary_is_one_trimmed_line_and_path_is_optional() {
        assert_eq!(
            validate("  删缓存 ", Some(" target/ ")),
            Ok(("删缓存".into(), Some("target/".into())))
        );
        assert_eq!(validate("删缓存", Some("  ")), Ok(("删缓存".into(), None)));
        assert!(validate("   ", None).is_err());
        assert!(validate("两行\n不行", None).is_err());
        assert!(validate(&"长".repeat(201), None).is_err());
        assert!(validate(&"长".repeat(200), None).is_ok());
    }

    /// `SELECT` spells the settings card's bot name in SQL; keep it the contract's.
    #[test]
    fn select_names_settings_cards_with_the_contract_text() {
        assert!(super::SELECT.contains(&format!(
            "a.bot_id = '{}' THEN '{}'",
            robroz_contract::SETTINGS_APPROVAL_BOT_ID,
            robroz_contract::SETTINGS_APPROVAL_BOT_NAME
        )));
    }
}

#[cfg(test)]
mod summary_kind_tests {
    use super::*;

    #[test]
    fn legacy_rows_derive_all_five_summary_kinds() {
        assert_eq!(
            derive_legacy_summary(ApprovalAction::Send, "要对外写入：发送周报", None, None,),
            (
                Some(ApprovalSummaryKind::ExternalWrite),
                Some("发送周报".to_string())
            )
        );
        assert_eq!(
            derive_legacy_summary(
                ApprovalAction::Send,
                &format!(
                    "{GATE_PREFIX}{}",
                    robroz_contract::host_text::GATE_FALLBACK_LINE
                ),
                None,
                None,
            ),
            (Some(ApprovalSummaryKind::ExternalWrite), None)
        );
        assert_eq!(
            derive_legacy_summary(
                ApprovalAction::Call,
                "调用 notes.write",
                Some("notes"),
                Some("write"),
            ),
            (
                Some(ApprovalSummaryKind::McpCall),
                Some("notes.write".to_string())
            )
        );
        assert_eq!(
            derive_legacy_summary(ApprovalAction::RuleAdd, "允许读 docs/", None, None),
            (
                Some(ApprovalSummaryKind::RuleAdd),
                Some("允许读 docs/".to_string())
            )
        );
        assert_eq!(
            derive_legacy_summary(ApprovalAction::RuleDelete, "允许读 docs/", None, None),
            (
                Some(ApprovalSummaryKind::RuleDelete),
                Some("允许读 docs/".to_string())
            )
        );
        assert_eq!(
            derive_legacy_summary(ApprovalAction::Delete, "删除临时缓存", None, None),
            (
                Some(ApprovalSummaryKind::Custom),
                Some("删除临时缓存".to_string())
            )
        );
    }
}
