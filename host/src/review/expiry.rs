//! Approval card expiry (#226): how an unanswered card closes itself, and the
//! v0.3 `status` / `expiredAt` / `expireCause` fields every card carries.
//!
//! A card expires for one of two causes (see `docs/api.md`, "Expired approval
//! cards"):
//!
//! - `timeout`: its `expiresAt` passed (`ROBROZ_APPROVAL_TTL_SECS` after it
//!   was issued, see [`super::approval_ttl`]). The task it gated ends `done`
//!   with `failure` 「审批已过期」, exactly as before v0.3.
//! - `superseded`: nothing waits on it any more. The task it gated has
//!   already ended (or is gone), a newer approval card with the
//!   same `action` was issued for the same task, or its group was deleted. The task is not touched: it has
//!   already moved on. A card with no task (a bro's own card, an Allow-rule
//!   confirm card) is never superseded, because no state says it is stale.
//!
//! Either way the card keeps what older clients understand: `decision:
//! "denied"`, `reason` [`APPROVAL_EXPIRED_REASON`], `reasonCode` `expired`,
//! no `answeredBy`, and a later answer is 403 `approval_forbidden` with
//! `reason` `expired`. The cause is stored in `approvals.expire_cause`;
//! `expiredAt` is the card's `answeredAt`. Every write goes through the
//! `approvals` table, so the event log triggers push the card, its blocked
//! task and the owner's DM reminder again.

use std::path::Path;

use chrono::{DateTime, Utc};
use robroz_contract::{
    ApprovalDecision, ApprovalExpireCause, ApprovalReasonCode, ApprovalStatus,
    APPROVAL_EXPIRED_REASON,
};
use rusqlite::{params, Connection, OptionalExtension};

use crate::approvals::{load_any, settle, Settlement};

/// Stored form of a cause. `Unknown` is never written.
pub(crate) fn cause_text(cause: ApprovalExpireCause) -> &'static str {
    match cause {
        ApprovalExpireCause::Timeout => "timeout",
        ApprovalExpireCause::Superseded => "superseded",
        ApprovalExpireCause::Unknown => {
            debug_assert!(false, "host must never write ApprovalExpireCause::Unknown");
            "unknown"
        }
    }
}

fn parse_cause(text: &str) -> Option<ApprovalExpireCause> {
    match text {
        "timeout" => Some(ApprovalExpireCause::Timeout),
        "superseded" => Some(ApprovalExpireCause::Superseded),
        _ => None,
    }
}

/// The v0.3 fields of one stored card: `(status, expiredAt, expireCause)`.
/// `expiredAt` and `expireCause` are set exactly when `status` is `expired`.
/// An expired row from before the `expire_cause` column is `timeout`, the
/// only cause there was.
pub(crate) fn card_status(
    decision: Option<ApprovalDecision>,
    reason: Option<&str>,
    reason_code: Option<ApprovalReasonCode>,
    answered_at: Option<&str>,
    expire_cause: Option<&str>,
) -> (ApprovalStatus, Option<String>, Option<ApprovalExpireCause>) {
    let expired = decision == Some(ApprovalDecision::Denied)
        && (reason_code == Some(ApprovalReasonCode::Expired)
            || reason == Some(APPROVAL_EXPIRED_REASON));
    if !expired {
        return (ApprovalStatus::derive(decision, reason), None, None);
    }
    let cause = expire_cause
        .and_then(parse_cause)
        .unwrap_or(ApprovalExpireCause::Timeout);
    (
        ApprovalStatus::Expired,
        answered_at.map(str::to_owned),
        Some(cause),
    )
}

/// Add `approvals.expire_cause`, and mark every card that expired before it
/// existed as `timeout`. Runs after `reason_code` exists.
pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let added = conn
        .execute("ALTER TABLE approvals ADD COLUMN expire_cause TEXT", [])
        .is_ok();
    if added {
        conn.execute(
            "UPDATE approvals SET expire_cause = 'timeout'
             WHERE decision = 'denied' AND expire_cause IS NULL
               AND (reason_code = 'expired' OR reason = ?1)",
            [APPROVAL_EXPIRED_REASON],
        )?;
    }
    Ok(())
}

/// Open, visible task cards that nothing waits on any more: the gated task
/// is gone or `done`, or a newer card with the same `action` was issued
/// for the same task (PM decision, contract "Expired approval cards").
const SUPERSEDED: &str = "a.decision IS NULL AND a.subject_kind IS NULL AND a.task_id IS NOT NULL
       AND (a.review_state IS NULL OR a.review_state = 'blocked')
       AND (NOT EXISTS (SELECT 1 FROM tasks t WHERE t.id = a.task_id AND t.state <> 'done')
            OR EXISTS (SELECT 1 FROM approvals n
                       WHERE n.task_id = a.task_id AND n.action = a.action
                         AND n.subject_kind IS NULL AND n.rowid > a.rowid))";

/// Whether open card `id` is superseded (see [`SUPERSEDED`]).
pub(crate) fn is_superseded(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    Ok(conn
        .query_row(
            &format!("SELECT 1 FROM approvals a WHERE a.id = ?1 AND {SUPERSEDED}"),
            [id],
            |_| Ok(()),
        )
        .optional()?
        .is_some())
}

/// Close one superseded card. Only the card changes: its task has already
/// ended or moved on. `false` when it was answered meanwhile.
pub(crate) fn close_superseded(conn: &Connection, id: &str, now: &str) -> rusqlite::Result<bool> {
    let changed = conn.execute(
        "UPDATE approvals SET decision = 'denied', answered_at = ?2, answered_by = NULL,
                              reason = ?3, reason_code = ?4, expire_cause = ?5
         WHERE id = ?1 AND decision IS NULL",
        params![
            id,
            now,
            APPROVAL_EXPIRED_REASON,
            ApprovalReasonCode::Expired.as_str(),
            cause_text(ApprovalExpireCause::Superseded)
        ],
    )?;
    Ok(changed > 0)
}

/// How a `timeout` expiry settles a card: denied with the expired reason,
/// and a gated task ends with `failure` 「审批已过期」.
pub(crate) fn timeout_settlement() -> Settlement<'static> {
    Settlement {
        decision: ApprovalDecision::Denied,
        reason: Some(APPROVAL_EXPIRED_REASON),
        reason_code: Some(ApprovalReasonCode::Expired),
        expire_cause: Some(ApprovalExpireCause::Timeout),
        failure: Some(crate::failure::Failure::approval_expired()),
        ..Settlement::default()
    }
}

/// The expiry sweep at `now`, run on the review tick. First every open card
/// whose `expiresAt` is at or before `now` expires as `timeout` (its task
/// ends with 「审批已过期」), then every open task card nothing waits on
/// any more expires as `superseded`. Confirm cards (memory, skill) and
/// takeover never expire. Returns the expired card ids, timeouts first.
pub fn expire_due(
    conn: &mut Connection,
    control_root: &Path,
    now: DateTime<Utc>,
) -> rusqlite::Result<Vec<String>> {
    let due: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT id FROM approvals
             WHERE decision IS NULL AND subject_kind IS NULL AND expires_at IS NOT NULL AND expires_at <= ?1
               AND (review_state IS NULL OR review_state = 'blocked')
             ORDER BY expires_at, rowid",
        )?;
        let rows = stmt.query_map([super::rfc3339(now)], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let mut expired = Vec::new();
    for id in due {
        let Some(card) = load_any(conn, &id)? else {
            continue;
        };
        if settle(conn, control_root, &id, &card, &timeout_settlement())?.is_ok() {
            expired.push(id);
        }
    }
    let stale: Vec<String> = {
        let mut stmt = conn.prepare(&format!(
            "SELECT a.id FROM approvals a WHERE {SUPERSEDED} ORDER BY a.rowid"
        ))?;
        let rows = stmt.query_map([], |r| r.get(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    let at = crate::now_rfc3339();
    for id in stale {
        if close_superseded(conn, &id, &at)? {
            expired.push(id);
        }
    }
    Ok(expired)
}

#[cfg(test)]
mod tests {
    use super::*;
    use ApprovalDecision::{Approved, Denied};

    #[test]
    fn status_follows_decision_and_the_expired_reason() {
        let t = Some("2026-12-07T10:00:00.000Z");
        assert_eq!(
            card_status(None, None, None, None, None),
            (ApprovalStatus::Pending, None, None)
        );
        assert_eq!(
            card_status(Some(Approved), Some("符合放行规则"), None, t, None),
            (ApprovalStatus::Approved, None, None)
        );
        assert_eq!(
            card_status(Some(Denied), None, None, t, None),
            (ApprovalStatus::Denied, None, None)
        );
        assert_eq!(
            card_status(
                Some(Denied),
                Some(APPROVAL_EXPIRED_REASON),
                Some(ApprovalReasonCode::Expired),
                t,
                Some("superseded"),
            ),
            (
                ApprovalStatus::Expired,
                t.map(str::to_owned),
                Some(ApprovalExpireCause::Superseded)
            )
        );
    }

    #[test]
    fn an_expired_row_without_a_cause_is_a_timeout() {
        let t = Some("2026-12-07T10:00:00.000Z");
        for (reason, code) in [
            (Some(APPROVAL_EXPIRED_REASON), None),
            (None, Some(ApprovalReasonCode::Expired)),
        ] {
            let (status, at, cause) = card_status(Some(Denied), reason, code, t, None);
            assert_eq!(status, ApprovalStatus::Expired);
            assert_eq!(at.as_deref(), t);
            assert_eq!(cause, Some(ApprovalExpireCause::Timeout));
        }
        let (_, _, cause) = card_status(
            Some(Denied),
            Some(APPROVAL_EXPIRED_REASON),
            None,
            t,
            Some("x"),
        );
        assert_eq!(cause, Some(ApprovalExpireCause::Timeout), "unknown text");
    }

    #[test]
    fn causes_round_trip_in_the_contract_spelling() {
        for cause in [
            ApprovalExpireCause::Timeout,
            ApprovalExpireCause::Superseded,
        ] {
            assert_eq!(parse_cause(cause_text(cause)), Some(cause));
            assert_eq!(
                serde_json::to_value(cause).unwrap(),
                serde_json::Value::from(cause_text(cause))
            );
        }
    }

    #[test]
    fn migrate_marks_old_expired_rows_as_timeout_once() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute_batch(crate::approvals::SCHEMA).unwrap();
        for column in ["reason", "reason_code"] {
            conn.execute(
                &format!("ALTER TABLE approvals ADD COLUMN {column} TEXT"),
                [],
            )
            .unwrap();
        }
        for (id, decision, reason, code) in [
            (
                "a1",
                Some("denied"),
                Some(APPROVAL_EXPIRED_REASON),
                Some("expired"),
            ),
            ("a2", Some("denied"), Some(APPROVAL_EXPIRED_REASON), None),
            ("a3", Some("denied"), None, None),
            ("a4", None, None, None),
        ] {
            conn.execute(
                "INSERT INTO approvals (id, group_id, bot_id, action, summary, decision, created_at, reason, reason_code)
                 VALUES (?1, 'g', 'b', 'send', 's', ?2, 't', ?3, ?4)",
                params![id, decision, reason, code],
            )
            .unwrap();
        }
        migrate(&conn).unwrap();
        migrate(&conn).unwrap();
        let cause = |id: &str| -> Option<String> {
            conn.query_row(
                "SELECT expire_cause FROM approvals WHERE id = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(cause("a1").as_deref(), Some("timeout"));
        assert_eq!(cause("a2").as_deref(), Some("timeout"));
        assert_eq!(cause("a3"), None);
        assert_eq!(cause("a4"), None);
    }
}
