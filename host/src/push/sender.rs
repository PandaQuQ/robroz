//! Background Web Push event scanner, coalescer, rate limiter, and sender.
//!
//! Runs off the request path via [`push_once`]. Never holds the SQLite lock
//! across DNS resolution or HTTP requests.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{DateTime, SecondsFormat, Utc};
use robroz_contract::{
    push_rate_limit_allows, push_resolved_addresses_allowed, push_response_action,
    push_should_send, validate_push_endpoint, PushKind, PushPayload, PushResponseAction,
    BOOTSTRAP_ADMIN_ID, PUSH_COALESCE_SECS, PUSH_CONTENT_ENCODING, PUSH_PAYLOAD_MAX_BYTES,
    PUSH_RETRIES_MAX,
};
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};

use crate::groups;
use crate::push::crypto::encrypt_aes128gcm;
use crate::push::transport::PushHttpRequest;
use crate::push::PushRuntime;
use crate::users::{self, CurrentUser};

pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS push_subscriptions (
            id TEXT PRIMARY KEY,
            user_id TEXT NOT NULL,
            token_id TEXT NOT NULL,
            endpoint TEXT NOT NULL UNIQUE,
            endpoint_host TEXT NOT NULL,
            p256dh TEXT NOT NULL,
            auth TEXT NOT NULL,
            expiration_time INTEGER,
            created_at TEXT NOT NULL,
            last_success_at TEXT
        );
        CREATE INDEX IF NOT EXISTS push_subscriptions_user
            ON push_subscriptions (user_id);
        CREATE INDEX IF NOT EXISTS push_subscriptions_token
            ON push_subscriptions (token_id);

        CREATE TABLE IF NOT EXISTS push_seen_events (
            event_key TEXT PRIMARY KEY,
            seen_at TEXT NOT NULL
        );

        CREATE TABLE IF NOT EXISTS push_pending (
            id TEXT PRIMARY KEY,
            subscription_id TEXT NOT NULL,
            user_id TEXT NOT NULL,
            group_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            event_id TEXT,
            source_table TEXT NOT NULL,
            source_id TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL,
            not_before_ms INTEGER NOT NULL,
            expires_at_ms INTEGER NOT NULL,
            retries INTEGER NOT NULL DEFAULT 0,
            UNIQUE(subscription_id, group_id, kind)
        );
        CREATE INDEX IF NOT EXISTS push_pending_due
            ON push_pending (not_before_ms);

        CREATE TABLE IF NOT EXISTS push_coalesce_state (
            subscription_id TEXT NOT NULL,
            group_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            last_sent_at_ms INTEGER NOT NULL,
            PRIMARY KEY (subscription_id, group_id, kind)
        );

        CREATE TABLE IF NOT EXISTS push_rate_log (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            user_id TEXT NOT NULL,
            sent_at_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS push_rate_log_user_time
            ON push_rate_log (user_id, sent_at_ms);

        CREATE TABLE IF NOT EXISTS push_meta (
            id INTEGER PRIMARY KEY CHECK (id = 1),
            vapid_fingerprint TEXT NOT NULL
        );",
    )?;
    Ok(())
}

pub(crate) fn kind_to_str(kind: PushKind) -> &'static str {
    match kind {
        PushKind::ApprovalNeeded => "approval_needed",
        PushKind::DelegationApproval => "delegation_approval",
        PushKind::OptionBoard => "option_board",
        PushKind::Delivery => "delivery",
    }
}

pub(crate) fn str_to_kind(s: &str) -> Option<PushKind> {
    match s {
        "approval_needed" => Some(PushKind::ApprovalNeeded),
        "delegation_approval" => Some(PushKind::DelegationApproval),
        "option_board" => Some(PushKind::OptionBoard),
        "delivery" => Some(PushKind::Delivery),
        _ => None,
    }
}

fn fmt_rfc3339(dt: DateTime<Utc>) -> String {
    dt.to_rfc3339_opts(SecondsFormat::Millis, true)
}

fn parse_rfc3339(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|dt| dt.with_timezone(&Utc))
}

/// Deletes a single subscription and all of its pending/coalesce state.
pub(crate) fn delete_subscription_by_id(conn: &Connection, sub_id: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM push_pending WHERE subscription_id = ?1",
        [sub_id],
    )?;
    conn.execute(
        "DELETE FROM push_coalesce_state WHERE subscription_id = ?1",
        [sub_id],
    )?;
    conn.execute("DELETE FROM push_subscriptions WHERE id = ?1", [sub_id])?;
    Ok(())
}

/// Deletes every subscription bound to `token_id` and all of their pending state.
/// Called when a per-user token is revoked or expires.
pub(crate) fn delete_subscriptions_for_token(
    conn: &Connection,
    token_id: &str,
) -> rusqlite::Result<()> {
    if token_id == BOOTSTRAP_ADMIN_ID {
        return Ok(());
    }
    let mut stmt = conn.prepare("SELECT id FROM push_subscriptions WHERE token_id = ?1")?;
    let ids: Vec<String> = stmt
        .query_map([token_id], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in ids {
        delete_subscription_by_id(conn, &id)?;
    }
    Ok(())
}

/// Deletes subscriptions whose `expiration_time` has passed.
pub(crate) fn prune_expired_subscriptions(conn: &Connection, now_ms: i64) -> rusqlite::Result<()> {
    let mut stmt = conn.prepare(
        "SELECT id FROM push_subscriptions WHERE expiration_time IS NOT NULL AND expiration_time <= ?1",
    )?;
    let ids: Vec<String> = stmt
        .query_map([now_ms], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for id in ids {
        delete_subscription_by_id(conn, &id)?;
    }
    Ok(())
}

/// Returns `true` if `token_id` is still valid at `now`.
pub(crate) fn token_is_active(
    conn: &Connection,
    token_id: &str,
    now: DateTime<Utc>,
) -> rusqlite::Result<bool> {
    if token_id == BOOTSTRAP_ADMIN_ID {
        return Ok(true);
    }
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT revoked_at, expires_at FROM user_tokens WHERE id = ?1",
            [token_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((revoked_at, expires_at)) = row else {
        return Ok(false);
    };
    if revoked_at.is_some() {
        return Ok(false);
    }
    if let Some(exp) = expires_at {
        match parse_rfc3339(&exp) {
            Some(t) if t > now => {}
            _ => return Ok(false),
        }
    }
    Ok(true)
}

/// Removes subscriptions bound to any revoked or expired per-user token.
pub(crate) fn prune_revoked_or_expired_token_subscriptions(
    conn: &Connection,
    now: DateTime<Utc>,
) -> rusqlite::Result<()> {
    let mut stmt =
        conn.prepare("SELECT DISTINCT token_id FROM push_subscriptions WHERE token_id != ?1")?;
    let token_ids: Vec<String> = stmt
        .query_map([BOOTSTRAP_ADMIN_ID], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    for tid in token_ids {
        if !token_is_active(conn, &tid, now)? {
            delete_subscriptions_for_token(conn, &tid)?;
        }
    }
    Ok(())
}

/// Recipients for an ordinary `delivery` event in `group_id`:
/// - In a DM, only `dm_user_id`.
/// - Otherwise, the group creator and the owners of its current bros.
///
/// An admin who neither created the group nor owns a bro in it is excluded.
fn delivery_recipients(conn: &Connection, group_id: &str) -> rusqlite::Result<Vec<String>> {
    let row: Option<(Option<String>, Option<String>)> = conn
        .query_row(
            "SELECT created_by, dm_user_id FROM groups WHERE id = ?1",
            [group_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let Some((created_by, dm_user_id)) = row else {
        return Ok(Vec::new());
    };
    if let Some(dm_user) = dm_user_id {
        return Ok(vec![dm_user]);
    }
    let mut recipients = BTreeSet::new();
    if let Some(creator) = created_by {
        recipients.insert(creator);
    }
    let mut stmt = conn.prepare(
        "SELECT DISTINCT COALESCE(b.owner_user_id, 'local-admin')
         FROM memberships m
         JOIN bots b ON b.id = m.bot_id
         WHERE m.group_id = ?1",
    )?;
    let owners = stmt.query_map([group_id], |r| r.get::<_, String>(0))?;
    for owner in owners {
        recipients.insert(owner?);
    }
    Ok(recipients.into_iter().collect())
}

#[allow(clippy::too_many_arguments)]
fn enqueue_for_user(
    conn: &Connection,
    user_id: &str,
    group_id: &str,
    kind: PushKind,
    event_id: &str,
    source_table: &str,
    source_id: &str,
    now_ms: i64,
) -> rusqlite::Result<()> {
    if groups::user_can_see_group(conn, group_id, &CurrentUser(user_id.to_string()))? != Some(true)
    {
        return Ok(());
    }
    let mut stmt = conn.prepare(
        "SELECT id FROM push_subscriptions
         WHERE user_id = ?1 AND (expiration_time IS NULL OR expiration_time > ?2)",
    )?;
    let sub_ids: Vec<String> = stmt
        .query_map(params![user_id, now_ms], |r| r.get(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;

    let kind_str = kind_to_str(kind);
    let expires_at_ms = now_ms.saturating_add(i64::from(kind.ttl_secs()) * 1000);
    let coalesce_ms = i64::from(PUSH_COALESCE_SECS) * 1000;

    for sub_id in sub_ids {
        let last_sent: Option<i64> = conn
            .query_row(
                "SELECT last_sent_at_ms FROM push_coalesce_state
                 WHERE subscription_id = ?1 AND group_id = ?2 AND kind = ?3",
                params![sub_id, group_id, kind_str],
                |r| r.get(0),
            )
            .optional()?;
        let not_before_ms = match last_sent {
            Some(ts) if now_ms < ts.saturating_add(coalesce_ms) => ts.saturating_add(coalesce_ms),
            _ => now_ms,
        };
        let pending_id = crate::new_id();
        conn.execute(
            "INSERT INTO push_pending
                (id, subscription_id, user_id, group_id, kind, event_id,
                 source_table, source_id, created_at_ms, not_before_ms, expires_at_ms, retries)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0)
             ON CONFLICT(subscription_id, group_id, kind) DO UPDATE SET
                event_id = excluded.event_id,
                source_table = excluded.source_table,
                source_id = excluded.source_id,
                created_at_ms = excluded.created_at_ms,
                expires_at_ms = excluded.expires_at_ms,
                retries = 0,
                not_before_ms = MIN(push_pending.not_before_ms, excluded.not_before_ms)",
            params![
                pending_id,
                sub_id,
                user_id,
                group_id,
                kind_str,
                event_id,
                source_table,
                source_id,
                now_ms,
                not_before_ms,
                expires_at_ms,
            ],
        )?;
    }
    Ok(())
}

/// Scans for newly actionable approvals, option boards, and deliveries that
/// have not yet been recorded in `push_seen_events`, and enqueues pending
/// notifications for eligible subscriptions.
pub(crate) fn scan_new_events(conn: &Connection, now: DateTime<Utc>) -> rusqlite::Result<()> {
    let now_str = fmt_rfc3339(now);
    let now_ms = now.timestamp_millis();

    // 1. Approval cards & memory/skill confirm cards (approval_needed / delegation_approval).
    {
        let mut stmt = conn.prepare(
            "SELECT a.id, a.group_id, a.subject_kind, a.expires_at,
                    COALESCE(b.owner_user_id, 'local-admin') AS owner_id,
                    t.delegated_by_bot_id,
                    COALESCE(t.turn_hidden, 0) AS turn_hidden,
                    COALESCE(t.turn_silent, 0) AS turn_silent
             FROM approvals a
             JOIN groups g ON g.id = a.group_id
             JOIN bots b ON b.id = a.bot_id
             LEFT JOIN tasks t ON t.id = a.task_id
             WHERE a.decision IS NULL
               AND (
                 (a.subject_kind IS NULL AND (a.review_state IS NULL OR a.review_state = 'blocked'))
                 OR a.subject_kind IS NOT NULL
               )
               AND NOT EXISTS (
                 SELECT 1 FROM push_seen_events s WHERE s.event_key = 'approval:' || a.id
               )
             ORDER BY a.created_at ASC, a.rowid ASC",
        )?;
        struct ApprovalScanRow {
            id: String,
            group_id: String,
            subject_kind: Option<String>,
            expires_at: Option<String>,
            owner_id: String,
            delegated_by: Option<String>,
            turn_hidden: i64,
            turn_silent: i64,
        }
        let rows: Vec<ApprovalScanRow> = stmt
            .query_map([], |r| {
                Ok(ApprovalScanRow {
                    id: r.get(0)?,
                    group_id: r.get(1)?,
                    subject_kind: r.get(2)?,
                    expires_at: r.get(3)?,
                    owner_id: r.get(4)?,
                    delegated_by: r.get(5)?,
                    turn_hidden: r.get(6)?,
                    turn_silent: r.get(7)?,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        for ApprovalScanRow {
            id,
            group_id,
            subject_kind,
            expires_at,
            owner_id,
            delegated_by,
            turn_hidden,
            turn_silent,
        } in rows
        {
            let key = format!("approval:{id}");
            conn.execute(
                "INSERT OR IGNORE INTO push_seen_events (event_key, seen_at) VALUES (?1, ?2)",
                params![key, now_str],
            )?;
            if turn_hidden != 0 || turn_silent != 0 {
                continue;
            }
            if let Some(exp) = expires_at.as_deref() {
                if parse_rfc3339(exp).is_some_and(|t| t <= now) {
                    continue;
                }
            }
            let kind = if subject_kind.is_none() && delegated_by.is_some() {
                PushKind::DelegationApproval
            } else {
                PushKind::ApprovalNeeded
            };
            enqueue_for_user(
                conn,
                &owner_id,
                &group_id,
                kind,
                &id,
                "approvals",
                &id,
                now_ms,
            )?;
        }
    }

    // 2. Option board cards (option_board).
    {
        let mut stmt = conn.prepare(
            "SELECT cc.id, cc.group_id,
                    COALESCE(b.owner_user_id, 'local-admin') AS owner_id,
                    COALESCE(t.turn_hidden, 0) AS turn_hidden,
                    COALESCE(t.turn_silent, 0) AS turn_silent
             FROM component_cards cc
             JOIN groups g ON g.id = cc.group_id
             JOIN bots b ON b.id = cc.bot_id
             LEFT JOIN tasks t ON t.id = cc.task_id
             WHERE cc.kind = 'option_board'
               AND cc.answered_at IS NULL
               AND NOT EXISTS (
                 SELECT 1 FROM push_seen_events s WHERE s.event_key = 'option_board:' || cc.id
               )
             ORDER BY cc.created_at ASC, cc.rowid ASC",
        )?;
        let rows: Vec<(String, String, String, i64, i64)> = stmt
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        for (id, group_id, owner_id, turn_hidden, turn_silent) in rows {
            let key = format!("option_board:{id}");
            conn.execute(
                "INSERT OR IGNORE INTO push_seen_events (event_key, seen_at) VALUES (?1, ?2)",
                params![key, now_str],
            )?;
            if turn_hidden != 0 || turn_silent != 0 {
                continue;
            }
            enqueue_for_user(
                conn,
                &owner_id,
                &group_id,
                PushKind::OptionBoard,
                &id,
                "component_cards",
                &id,
                now_ms,
            )?;
        }
    }

    // 3. Deliveries, bro replies, and gallery component cards (delivery).
    {
        let mut stmt = conn.prepare(
            "SELECT d.id, d.group_id,
                    COALESCE(t.turn_hidden, 0) AS turn_hidden,
                    COALESCE(t.turn_silent, 0) AS turn_silent
             FROM deliveries d
             JOIN groups g ON g.id = d.group_id
             LEFT JOIN tasks t ON t.id = d.task_id
             LEFT JOIN component_cards cc ON cc.id = d.id
             WHERE (cc.id IS NULL OR cc.kind != 'option_board')
               AND NOT EXISTS (
                 SELECT 1 FROM push_seen_events s WHERE s.event_key = 'delivery:' || d.id
               )
             ORDER BY d.created_at ASC, d.rowid ASC",
        )?;
        let rows: Vec<(String, String, i64, i64)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        for (id, group_id, turn_hidden, turn_silent) in rows {
            let key = format!("delivery:{id}");
            conn.execute(
                "INSERT OR IGNORE INTO push_seen_events (event_key, seen_at) VALUES (?1, ?2)",
                params![key, now_str],
            )?;
            if turn_hidden != 0 || turn_silent != 0 {
                continue;
            }
            let recipients = delivery_recipients(conn, &group_id)?;
            for recipient in recipients {
                enqueue_for_user(
                    conn,
                    &recipient,
                    &group_id,
                    PushKind::Delivery,
                    &id,
                    "deliveries",
                    &id,
                    now_ms,
                )?;
            }
        }
    }

    Ok(())
}

struct PendingRow {
    id: String,
    subscription_id: String,
    user_id: String,
    group_id: String,
    kind: PushKind,
    event_id: Option<String>,
    source_table: String,
    source_id: String,
    expires_at_ms: i64,
    retries: u32,
}

fn source_still_actionable(
    conn: &Connection,
    source_table: &str,
    source_id: &str,
    kind: PushKind,
    now: DateTime<Utc>,
) -> rusqlite::Result<bool> {
    match source_table {
        "approvals" => {
            let row: Option<(Option<String>, Option<String>)> = conn
                .query_row(
                    "SELECT decision, expires_at FROM approvals WHERE id = ?1",
                    [source_id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            let Some((decision, expires_at)) = row else {
                return Ok(false);
            };
            if decision.is_some() {
                return Ok(false);
            }
            if let Some(exp) = expires_at.as_deref() {
                if parse_rfc3339(exp).is_some_and(|t| t <= now) {
                    return Ok(false);
                }
            }
            Ok(true)
        }
        "component_cards" if kind == PushKind::OptionBoard => {
            let answered_at: Option<Option<String>> = conn
                .query_row(
                    "SELECT answered_at FROM component_cards WHERE id = ?1",
                    [source_id],
                    |r| r.get(0),
                )
                .optional()?;
            Ok(matches!(answered_at, Some(None)))
        }
        _ => Ok(true),
    }
}

/// Computes an opaque RFC 8030 `Topic` (32 ASCII base64url chars, no readable id).
fn push_topic(sub_id: &str, group_id: &str, kind: PushKind) -> String {
    let mut hasher = Sha256::new();
    hasher.update(sub_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(group_id.as_bytes());
    hasher.update(b"\0");
    hasher.update(kind_to_str(kind).as_bytes());
    let digest = hasher.finalize();
    URL_SAFE_NO_PAD.encode(&digest[..24])
}

/// One full pass of the push sender: prune expired/revoked subscriptions,
/// scan new events, and deliver all due notifications.
pub(crate) fn push_once(
    db: &Arc<Mutex<Connection>>,
    runtime: &PushRuntime,
    now: DateTime<Utc>,
) -> rusqlite::Result<()> {
    let now_ms = now.timestamp_millis();
    let now_str = fmt_rfc3339(now);
    let now_unix = u64::try_from(now.timestamp().max(0)).unwrap_or(0);

    let pending_ids: Vec<String> = {
        let conn = db.lock().expect("sqlite connection lock poisoned");
        prune_expired_subscriptions(&conn, now_ms)?;
        prune_revoked_or_expired_token_subscriptions(&conn, now)?;
        scan_new_events(&conn, now)?;
        let mut stmt = conn.prepare(
            "SELECT id FROM push_pending WHERE not_before_ms <= ?1 ORDER BY created_at_ms ASC, rowid ASC",
        )?;
        let ids: Vec<String> = stmt
            .query_map([now_ms], |r| r.get(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        ids
    };

    for pending_id in pending_ids {
        // Re-check every precondition under the DB lock before sending.
        let prepared = {
            let conn = db.lock().expect("sqlite connection lock poisoned");
            let row: Option<PendingRow> = conn
                .query_row(
                    "SELECT id, subscription_id, user_id, group_id, kind, event_id,
                            source_table, source_id, expires_at_ms, retries
                     FROM push_pending WHERE id = ?1",
                    [&pending_id],
                    |r| {
                        let kind_s: String = r.get(4)?;
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                            r.get::<_, String>(3)?,
                            kind_s,
                            r.get::<_, Option<String>>(5)?,
                            r.get::<_, String>(6)?,
                            r.get::<_, String>(7)?,
                            r.get::<_, i64>(8)?,
                            r.get::<_, u32>(9)?,
                        ))
                    },
                )
                .optional()?
                .and_then(|t| {
                    str_to_kind(&t.4).map(|kind| PendingRow {
                        id: t.0,
                        subscription_id: t.1,
                        user_id: t.2,
                        group_id: t.3,
                        kind,
                        event_id: t.5,
                        source_table: t.6,
                        source_id: t.7,
                        expires_at_ms: t.8,
                        retries: t.9,
                    })
                });

            let Some(item) = row else {
                continue;
            };

            if item.expires_at_ms <= now_ms {
                conn.execute("DELETE FROM push_pending WHERE id = ?1", [&item.id])?;
                continue;
            }

            // Re-check subscription exists & not expired.
            let sub_row: Option<(String, String, String, String, Option<i64>)> = conn
                .query_row(
                    "SELECT token_id, endpoint, p256dh, auth, expiration_time
                     FROM push_subscriptions WHERE id = ?1",
                    [&item.subscription_id],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                )
                .optional()?;
            let Some((token_id, endpoint, p256dh, auth, expiration_time)) = sub_row else {
                conn.execute("DELETE FROM push_pending WHERE id = ?1", [&item.id])?;
                continue;
            };
            if expiration_time.is_some_and(|exp| exp <= now_ms) {
                delete_subscription_by_id(&conn, &item.subscription_id)?;
                continue;
            }

            // Re-check token binding right before sending.
            if !token_is_active(&conn, &token_id, now)? {
                delete_subscriptions_for_token(&conn, &token_id)?;
                continue;
            }

            // Re-check user exists and still has group access.
            let user_ok = users::load(&conn, &item.user_id)?.is_some()
                && groups::user_can_see_group(
                    &conn,
                    &item.group_id,
                    &CurrentUser(item.user_id.clone()),
                )? == Some(true);
            if !user_ok {
                conn.execute("DELETE FROM push_pending WHERE id = ?1", [&item.id])?;
                continue;
            }

            // Drop coalesced/pending notification if the card was already answered/expired.
            if !source_still_actionable(&conn, &item.source_table, &item.source_id, item.kind, now)?
            {
                conn.execute("DELETE FROM push_pending WHERE id = ?1", [&item.id])?;
                continue;
            }

            // Live SSE suppression: delivery-only, same token + same group.
            let same_token_live = runtime.live_sse.is_live(&token_id, &item.group_id);
            if !push_should_send(item.kind, same_token_live) {
                conn.execute("DELETE FROM push_pending WHERE id = ?1", [&item.id])?;
                continue;
            }

            // Per-user per-minute rate limit (approvals are exempt).
            let window_start = now_ms.saturating_sub(60_000);
            conn.execute(
                "DELETE FROM push_rate_log WHERE sent_at_ms <= ?1",
                [window_start],
            )?;
            let sent_in_last_min: i64 = conn.query_row(
                "SELECT COUNT(*) FROM push_rate_log WHERE user_id = ?1 AND sent_at_ms > ?2",
                params![item.user_id, window_start],
                |r| r.get(0),
            )?;
            let sent_count = usize::try_from(sent_in_last_min.max(0)).unwrap_or(usize::MAX);
            if !push_rate_limit_allows(item.kind, sent_count) {
                conn.execute("DELETE FROM push_pending WHERE id = ?1", [&item.id])?;
                continue;
            }

            let group_name: Option<String> = conn
                .query_row(
                    "SELECT name FROM groups WHERE id = ?1",
                    [&item.group_id],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(group_name) = group_name else {
                conn.execute("DELETE FROM push_pending WHERE id = ?1", [&item.id])?;
                continue;
            };

            let Some(payload) = PushPayload::new(
                item.kind,
                &group_name,
                &item.group_id,
                item.event_id.as_deref(),
            ) else {
                conn.execute("DELETE FROM push_pending WHERE id = ?1", [&item.id])?;
                continue;
            };

            let Ok(payload_bytes) = serde_json::to_vec(&payload) else {
                conn.execute("DELETE FROM push_pending WHERE id = ?1", [&item.id])?;
                continue;
            };
            if payload_bytes.len() > PUSH_PAYLOAD_MAX_BYTES {
                conn.execute("DELETE FROM push_pending WHERE id = ?1", [&item.id])?;
                continue;
            }

            let Ok(host) = validate_push_endpoint(&endpoint) else {
                eprintln!("push: sub={} reason=endpoint_invalid", item.subscription_id);
                conn.execute("DELETE FROM push_pending WHERE id = ?1", [&item.id])?;
                continue;
            };

            // Encryption is mandatory; on failure send nothing.
            let encrypted = match encrypt_aes128gcm(&p256dh, &auth, &payload_bytes) {
                Ok(b) => b,
                Err(_) => {
                    eprintln!("push: sub={} reason=encrypt_failed", item.subscription_id);
                    conn.execute("DELETE FROM push_pending WHERE id = ?1", [&item.id])?;
                    continue;
                }
            };

            let authorization = match runtime.vapid.authorization_header(&endpoint, now_unix) {
                Ok(h) => h,
                Err(_) => {
                    eprintln!(
                        "push: sub={} reason=vapid_sign_failed",
                        item.subscription_id
                    );
                    conn.execute("DELETE FROM push_pending WHERE id = ?1", [&item.id])?;
                    continue;
                }
            };

            let topic = push_topic(&item.subscription_id, &item.group_id, item.kind);
            Some((item, host, endpoint, encrypted, authorization, topic))
        };

        let Some((item, host, endpoint, encrypted, authorization, topic)) = prepared else {
            continue;
        };

        // Re-resolve DNS on EVERY send and retry, off the DB lock.
        let resolved = runtime.resolver.resolve(&host);
        let addrs = match resolved {
            Ok(addrs) if push_resolved_addresses_allowed(&addrs) => addrs,
            _ => {
                eprintln!("push: sub={} reason=dns_blocked", item.subscription_id);
                let conn = db.lock().expect("sqlite connection lock poisoned");
                conn.execute("DELETE FROM push_pending WHERE id = ?1", [&item.id])?;
                continue;
            }
        };

        // Record non-exempt rate-limit usage and coalescing timestamp right before HTTP send.
        {
            let conn = db.lock().expect("sqlite connection lock poisoned");
            if !item.kind.exempt_from_rate_limit() {
                conn.execute(
                    "INSERT INTO push_rate_log (user_id, sent_at_ms) VALUES (?1, ?2)",
                    params![item.user_id, now_ms],
                )?;
            }
            conn.execute(
                "INSERT INTO push_coalesce_state (subscription_id, group_id, kind, last_sent_at_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(subscription_id, group_id, kind) DO UPDATE SET
                   last_sent_at_ms = excluded.last_sent_at_ms",
                params![
                    item.subscription_id,
                    item.group_id,
                    kind_to_str(item.kind),
                    now_ms
                ],
            )?;
        }

        let req = PushHttpRequest {
            endpoint,
            resolved_addrs: addrs,
            body: encrypted,
            authorization,
            ttl: item.kind.ttl_secs(),
            urgency: item.kind.urgency().to_string(),
            topic,
            content_encoding: PUSH_CONTENT_ENCODING.to_string(),
        };

        let result = runtime.transport.send(req);

        let conn = db.lock().expect("sqlite connection lock poisoned");
        match result {
            Ok(resp) => match push_response_action(resp.status) {
                PushResponseAction::Success => {
                    conn.execute(
                        "UPDATE push_subscriptions SET last_success_at = ?1 WHERE id = ?2",
                        params![now_str, item.subscription_id],
                    )?;
                    conn.execute("DELETE FROM push_pending WHERE id = ?1", [&item.id])?;
                }
                PushResponseAction::DeleteSubscription => {
                    eprintln!(
                        "push: sub={} status={} action=deleted",
                        item.subscription_id, resp.status
                    );
                    delete_subscription_by_id(&conn, &item.subscription_id)?;
                }
                PushResponseAction::Retry => {
                    schedule_retry_or_drop(
                        &conn,
                        &item,
                        now_ms,
                        resp.retry_after_secs,
                        Some(resp.status),
                    )?;
                }
                PushResponseAction::Drop => {
                    eprintln!(
                        "push: sub={} status={} action=dropped",
                        item.subscription_id, resp.status
                    );
                    conn.execute("DELETE FROM push_pending WHERE id = ?1", [&item.id])?;
                }
            },
            Err(_) => {
                schedule_retry_or_drop(&conn, &item, now_ms, None, None)?;
            }
        }
    }

    Ok(())
}

fn schedule_retry_or_drop(
    conn: &Connection,
    item: &PendingRow,
    now_ms: i64,
    retry_after_secs: Option<u64>,
    status: Option<u16>,
) -> rusqlite::Result<()> {
    if item.retries < PUSH_RETRIES_MAX {
        let delay_secs = retry_after_secs.unwrap_or(if item.retries == 0 { 5 } else { 15 });
        let next_ms = now_ms.saturating_add(i64::try_from(delay_secs).unwrap_or(15) * 1000);
        if next_ms < item.expires_at_ms {
            let next_retries = item.retries + 1;
            match status {
                Some(s) => eprintln!(
                    "push: sub={} status={} retry={}",
                    item.subscription_id, s, next_retries
                ),
                None => eprintln!(
                    "push: sub={} reason=network_error retry={}",
                    item.subscription_id, next_retries
                ),
            }
            conn.execute(
                "UPDATE push_pending SET retries = ?1, not_before_ms = ?2 WHERE id = ?3",
                params![next_retries, next_ms, item.id],
            )?;
            return Ok(());
        }
    }
    match status {
        Some(s) => eprintln!(
            "push: sub={} status={} action=retries_exhausted",
            item.subscription_id, s
        ),
        None => eprintln!(
            "push: sub={} reason=network_error action=retries_exhausted",
            item.subscription_id
        ),
    }
    conn.execute("DELETE FROM push_pending WHERE id = ?1", [&item.id])?;
    Ok(())
}
