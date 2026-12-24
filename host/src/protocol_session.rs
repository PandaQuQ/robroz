//! SQLite persistence and read-only HTTP inspection for Multiparty Session
//! Types (`protoworkol`) protocol sessions.
//!
//! Public builds of `robroz-host` compile this module with zero private
//! dependencies or credentials. Authenticated builds that link the standalone
//! `protoworkol` crate (`extensions/protocol-session`) implement
//! `protoworkol::HostAdapter` directly on top of [`ProtocolStore`].

use std::collections::BTreeMap;

use axum::extract::{Extension, Path as AxumPath, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::users::CurrentUser;
use crate::{db_error, lock_db, AppState};

/// Additive SQLite schema for protocol sessions, checkpoints, and typed
/// artifact slots (`docs/design/session-protocols.md` §6.2).
pub const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS protocol_sessions (
    id                  TEXT PRIMARY KEY,
    user_id             TEXT NOT NULL,
    group_id            TEXT NOT NULL,
    protocol_name       TEXT NOT NULL,
    protocol_version    INTEGER NOT NULL DEFAULT 1,
    role_bindings_json  TEXT NOT NULL,
    current_states_json TEXT NOT NULL,
    step_count          INTEGER NOT NULL DEFAULT 0,
    max_steps           INTEGER NOT NULL DEFAULT 64,
    status              TEXT NOT NULL CHECK (status IN ('active', 'interrupted', 'completed', 'violated')),
    interrupt_kind      TEXT CHECK (interrupt_kind IN ('approval', 'choice', 'confirm') OR interrupt_kind IS NULL),
    interrupt_ref_id    TEXT,
    awaiting_event_key  TEXT,
    next_deadline_at    TEXT,
    nudge_count         INTEGER NOT NULL DEFAULT 0,
    last_error          TEXT,
    created_at          TEXT NOT NULL,
    updated_at          TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_protocol_sessions_user_group
    ON protocol_sessions (user_id, group_id, updated_at DESC);

CREATE INDEX IF NOT EXISTS idx_protocol_sessions_deadline
    ON protocol_sessions (status, next_deadline_at)
    WHERE status = 'active' AND next_deadline_at IS NOT NULL;

CREATE INDEX IF NOT EXISTS idx_protocol_sessions_event
    ON protocol_sessions (awaiting_event_key)
    WHERE awaiting_event_key IS NOT NULL;

CREATE TABLE IF NOT EXISTS protocol_checkpoints (
    id          INTEGER PRIMARY KEY AUTOINCREMENT,
    session_id  TEXT NOT NULL REFERENCES protocol_sessions(id) ON DELETE CASCADE,
    seq         INTEGER NOT NULL,
    from_role   TEXT NOT NULL,
    to_role     TEXT NOT NULL,
    label       TEXT NOT NULL,
    states_json TEXT NOT NULL,
    event_id    TEXT,
    created_at  TEXT NOT NULL,
    UNIQUE (session_id, seq)
);

CREATE TABLE IF NOT EXISTS protocol_artifact_slots (
    session_id   TEXT NOT NULL REFERENCES protocol_sessions(id) ON DELETE CASCADE,
    slot_id      TEXT NOT NULL,
    payload_sort TEXT NOT NULL,
    owner_role   TEXT NOT NULL,
    version      INTEGER NOT NULL DEFAULT 1,
    schema_hash  TEXT NOT NULL,
    content_ref  TEXT NOT NULL,
    slice_spec   TEXT,
    updated_at   TEXT NOT NULL,
    PRIMARY KEY (session_id, slot_id)
);
";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolSessionRow {
    pub id: String,
    pub user_id: String,
    pub group_id: String,
    pub protocol_name: String,
    pub protocol_version: u32,
    pub role_bindings_json: String,
    pub current_states_json: String,
    pub step_count: u32,
    pub max_steps: u32,
    pub status: String,
    pub interrupt_kind: Option<String>,
    pub interrupt_ref_id: Option<String>,
    pub awaiting_event_key: Option<String>,
    pub next_deadline_at: Option<String>,
    pub nudge_count: u32,
    pub last_error: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone)]
pub struct NewProtocolSession<'a> {
    pub id: &'a str,
    pub user_id: &'a str,
    pub group_id: &'a str,
    pub protocol_name: &'a str,
    pub protocol_version: u32,
    pub role_bindings_json: &'a str,
    pub current_states_json: &'a str,
    pub max_steps: u32,
    pub awaiting_event_key: Option<&'a str>,
    pub next_deadline_at: Option<&'a str>,
    pub now: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProtocolCheckpointRow {
    pub id: i64,
    pub session_id: String,
    pub seq: u32,
    pub from_role: String,
    pub to_role: String,
    pub label: String,
    pub states_json: String,
    pub event_id: Option<String>,
    pub created_at: String,
}

#[derive(Debug, Clone)]
pub struct NewProtocolCheckpoint<'a> {
    pub seq: u32,
    pub from_role: &'a str,
    pub to_role: &'a str,
    pub label: &'a str,
    pub states_json: &'a str,
    pub event_id: Option<&'a str>,
    pub created_at: &'a str,
}

#[derive(Debug, Clone)]
pub struct SessionStateUpdate<'a> {
    pub current_states_json: &'a str,
    pub step_count: u32,
    pub status: &'a str,
    pub interrupt_kind: Option<&'a str>,
    pub interrupt_ref_id: Option<&'a str>,
    pub awaiting_event_key: Option<&'a str>,
    pub next_deadline_at: Option<&'a str>,
    pub last_error: Option<&'a str>,
    pub updated_at: &'a str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactSlotRow {
    pub session_id: String,
    pub slot_id: String,
    pub payload_sort: String,
    pub owner_role: String,
    pub version: u64,
    pub schema_hash: String,
    pub content_ref: String,
    pub slice_spec: Option<String>,
    pub updated_at: String,
}

/// Stateless SQLite persistence operations for protocol sessions and slots.
pub struct ProtocolStore;

impl ProtocolStore {
    pub fn create_session(conn: &Connection, new: &NewProtocolSession<'_>) -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO protocol_sessions (
                id, user_id, group_id, protocol_name, protocol_version,
                role_bindings_json, current_states_json, step_count, max_steps,
                status, awaiting_event_key, next_deadline_at, nudge_count,
                created_at, updated_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, 0, ?8,
                'active', ?9, ?10, 0,
                ?11, ?11
             )",
            params![
                new.id,
                new.user_id,
                new.group_id,
                new.protocol_name,
                new.protocol_version,
                new.role_bindings_json,
                new.current_states_json,
                new.max_steps,
                new.awaiting_event_key,
                new.next_deadline_at,
                new.now,
            ],
        )?;
        Ok(())
    }

    pub fn get_session(
        conn: &Connection,
        session_id: &str,
    ) -> rusqlite::Result<Option<ProtocolSessionRow>> {
        conn.query_row(
            "SELECT id, user_id, group_id, protocol_name, protocol_version,
                    role_bindings_json, current_states_json, step_count, max_steps,
                    status, interrupt_kind, interrupt_ref_id, awaiting_event_key,
                    next_deadline_at, nudge_count, last_error, created_at, updated_at
             FROM protocol_sessions
             WHERE id = ?1",
            [session_id],
            row_to_session,
        )
        .optional()
    }

    pub fn get_session_for_user(
        conn: &Connection,
        session_id: &str,
        user_id: &str,
    ) -> rusqlite::Result<Option<ProtocolSessionRow>> {
        conn.query_row(
            "SELECT id, user_id, group_id, protocol_name, protocol_version,
                    role_bindings_json, current_states_json, step_count, max_steps,
                    status, interrupt_kind, interrupt_ref_id, awaiting_event_key,
                    next_deadline_at, nudge_count, last_error, created_at, updated_at
             FROM protocol_sessions
             WHERE id = ?1 AND user_id = ?2",
            params![session_id, user_id],
            row_to_session,
        )
        .optional()
    }

    /// Atomically append a checkpoint row and update the parent session state.
    pub fn record_checkpoint(
        conn: &Connection,
        session_id: &str,
        checkpoint: &NewProtocolCheckpoint<'_>,
        update: &SessionStateUpdate<'_>,
    ) -> rusqlite::Result<()> {
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "INSERT INTO protocol_checkpoints (
                session_id, seq, from_role, to_role, label, states_json, event_id, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                session_id,
                checkpoint.seq,
                checkpoint.from_role,
                checkpoint.to_role,
                checkpoint.label,
                checkpoint.states_json,
                checkpoint.event_id,
                checkpoint.created_at,
            ],
        )?;
        tx.execute(
            "UPDATE protocol_sessions
             SET current_states_json = ?2,
                 step_count = ?3,
                 status = ?4,
                 interrupt_kind = ?5,
                 interrupt_ref_id = ?6,
                 awaiting_event_key = ?7,
                 next_deadline_at = ?8,
                 last_error = ?9,
                 updated_at = ?10
             WHERE id = ?1",
            params![
                session_id,
                update.current_states_json,
                update.step_count,
                update.status,
                update.interrupt_kind,
                update.interrupt_ref_id,
                update.awaiting_event_key,
                update.next_deadline_at,
                update.last_error,
                update.updated_at,
            ],
        )?;
        tx.commit()
    }

    /// Update a session's snapshot and watchdog index columns without appending
    /// a transition checkpoint (used by `HostAdapter::save_checkpoint`).
    pub fn update_session_state(
        conn: &Connection,
        session_id: &str,
        update: &SessionStateUpdate<'_>,
    ) -> rusqlite::Result<usize> {
        conn.execute(
            "UPDATE protocol_sessions
             SET current_states_json = ?2,
                 step_count = ?3,
                 status = ?4,
                 interrupt_kind = ?5,
                 interrupt_ref_id = ?6,
                 awaiting_event_key = ?7,
                 next_deadline_at = ?8,
                 last_error = ?9,
                 updated_at = ?10
             WHERE id = ?1",
            params![
                session_id,
                update.current_states_json,
                update.step_count,
                update.status,
                update.interrupt_kind,
                update.interrupt_ref_id,
                update.awaiting_event_key,
                update.next_deadline_at,
                update.last_error,
                update.updated_at,
            ],
        )
    }

    /// Persist a zero-LLM watchdog nudge or escalation update.
    #[allow(clippy::too_many_arguments)]
    pub fn update_watchdog(
        conn: &Connection,
        session_id: &str,
        nudge_count: u32,
        status: &str,
        interrupt_kind: Option<&str>,
        interrupt_ref_id: Option<&str>,
        next_deadline_at: Option<&str>,
        updated_at: &str,
    ) -> rusqlite::Result<usize> {
        conn.execute(
            "UPDATE protocol_sessions
             SET nudge_count = ?2,
                 status = ?3,
                 interrupt_kind = ?4,
                 interrupt_ref_id = ?5,
                 next_deadline_at = ?6,
                 updated_at = ?7
             WHERE id = ?1",
            params![
                session_id,
                nudge_count,
                status,
                interrupt_kind,
                interrupt_ref_id,
                next_deadline_at,
                updated_at,
            ],
        )
    }

    pub fn list_checkpoints(
        conn: &Connection,
        session_id: &str,
    ) -> rusqlite::Result<Vec<ProtocolCheckpointRow>> {
        let mut stmt = conn.prepare(
            "SELECT id, session_id, seq, from_role, to_role, label, states_json, event_id, created_at
             FROM protocol_checkpoints
             WHERE session_id = ?1
             ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map([session_id], |r| {
            Ok(ProtocolCheckpointRow {
                id: r.get(0)?,
                session_id: r.get(1)?,
                seq: r.get(2)?,
                from_role: r.get(3)?,
                to_role: r.get(4)?,
                label: r.get(5)?,
                states_json: r.get(6)?,
                event_id: r.get(7)?,
                created_at: r.get(8)?,
            })
        })?;
        rows.collect()
    }

    /// Zero-LLM watchdog scan using `idx_protocol_sessions_deadline`.
    pub fn list_due_deadlines(
        conn: &Connection,
        now_rfc3339: &str,
    ) -> rusqlite::Result<Vec<ProtocolSessionRow>> {
        let mut stmt = conn.prepare(
            "SELECT id, user_id, group_id, protocol_name, protocol_version,
                    role_bindings_json, current_states_json, step_count, max_steps,
                    status, interrupt_kind, interrupt_ref_id, awaiting_event_key,
                    next_deadline_at, nudge_count, last_error, created_at, updated_at
             FROM protocol_sessions
             WHERE status = 'active'
               AND next_deadline_at IS NOT NULL
               AND next_deadline_at <= ?1
             ORDER BY next_deadline_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([now_rfc3339], row_to_session)?;
        rows.collect()
    }

    /// Zero-LLM event hook lookup using `idx_protocol_sessions_event`.
    pub fn find_by_event_key(
        conn: &Connection,
        event_key: &str,
    ) -> rusqlite::Result<Vec<ProtocolSessionRow>> {
        let mut stmt = conn.prepare(
            "SELECT id, user_id, group_id, protocol_name, protocol_version,
                    role_bindings_json, current_states_json, step_count, max_steps,
                    status, interrupt_kind, interrupt_ref_id, awaiting_event_key,
                    next_deadline_at, nudge_count, last_error, created_at, updated_at
             FROM protocol_sessions
             WHERE awaiting_event_key = ?1
             ORDER BY updated_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([event_key], row_to_session)?;
        rows.collect()
    }

    pub fn upsert_artifact_slot(conn: &Connection, slot: &ArtifactSlotRow) -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO protocol_artifact_slots (
                session_id, slot_id, payload_sort, owner_role, version,
                schema_hash, content_ref, slice_spec, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(session_id, slot_id) DO UPDATE SET
                payload_sort = excluded.payload_sort,
                owner_role = excluded.owner_role,
                version = excluded.version,
                schema_hash = excluded.schema_hash,
                content_ref = excluded.content_ref,
                slice_spec = excluded.slice_spec,
                updated_at = excluded.updated_at",
            params![
                slot.session_id,
                slot.slot_id,
                slot.payload_sort,
                slot.owner_role,
                slot.version as i64,
                slot.schema_hash,
                slot.content_ref,
                slot.slice_spec,
                slot.updated_at,
            ],
        )?;
        Ok(())
    }

    pub fn get_artifact_slot(
        conn: &Connection,
        session_id: &str,
        slot_id: &str,
    ) -> rusqlite::Result<Option<ArtifactSlotRow>> {
        conn.query_row(
            "SELECT session_id, slot_id, payload_sort, owner_role, version,
                    schema_hash, content_ref, slice_spec, updated_at
             FROM protocol_artifact_slots
             WHERE session_id = ?1 AND slot_id = ?2",
            params![session_id, slot_id],
            row_to_slot,
        )
        .optional()
    }

    /// Affine ownership transfer: succeeds only when `owner_role == from_role`.
    /// Returns `Ok(true)` if ownership moved, `Ok(false)` if not found or
    /// owned by another role.
    pub fn transfer_artifact_slot_owner(
        conn: &Connection,
        session_id: &str,
        slot_id: &str,
        from_role: &str,
        to_role: &str,
        updated_at: &str,
    ) -> rusqlite::Result<bool> {
        let changed = conn.execute(
            "UPDATE protocol_artifact_slots
             SET owner_role = ?4, updated_at = ?5
             WHERE session_id = ?1 AND slot_id = ?2 AND owner_role = ?3",
            params![session_id, slot_id, from_role, to_role, updated_at],
        )?;
        Ok(changed == 1)
    }

    pub fn list_artifact_slots(
        conn: &Connection,
        session_id: &str,
    ) -> rusqlite::Result<Vec<ArtifactSlotRow>> {
        let mut stmt = conn.prepare(
            "SELECT session_id, slot_id, payload_sort, owner_role, version,
                    schema_hash, content_ref, slice_spec, updated_at
             FROM protocol_artifact_slots
             WHERE session_id = ?1
             ORDER BY slot_id ASC",
        )?;
        let rows = stmt.query_map([session_id], row_to_slot)?;
        rows.collect()
    }
}

fn row_to_session(r: &rusqlite::Row<'_>) -> rusqlite::Result<ProtocolSessionRow> {
    Ok(ProtocolSessionRow {
        id: r.get(0)?,
        user_id: r.get(1)?,
        group_id: r.get(2)?,
        protocol_name: r.get(3)?,
        protocol_version: r.get(4)?,
        role_bindings_json: r.get(5)?,
        current_states_json: r.get(6)?,
        step_count: r.get(7)?,
        max_steps: r.get(8)?,
        status: r.get(9)?,
        interrupt_kind: r.get(10)?,
        interrupt_ref_id: r.get(11)?,
        awaiting_event_key: r.get(12)?,
        next_deadline_at: r.get(13)?,
        nudge_count: r.get(14)?,
        last_error: r.get(15)?,
        created_at: r.get(16)?,
        updated_at: r.get(17)?,
    })
}

fn row_to_slot(r: &rusqlite::Row<'_>) -> rusqlite::Result<ArtifactSlotRow> {
    let version: i64 = r.get(4)?;
    Ok(ArtifactSlotRow {
        session_id: r.get(0)?,
        slot_id: r.get(1)?,
        payload_sort: r.get(2)?,
        owner_role: r.get(3)?,
        version: version.max(0) as u64,
        schema_hash: r.get(5)?,
        content_ref: r.get(6)?,
        slice_spec: r.get(7)?,
        updated_at: r.get(8)?,
    })
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AwaitingHumanView {
    pub interrupt_kind: String,
    pub interrupt_ref_id: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CheckpointView {
    pub seq: u32,
    pub from_role: String,
    pub to_role: String,
    pub label: String,
    pub created_at: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ArtifactSlotView {
    pub slot_id: String,
    pub payload_sort: String,
    pub owner_role: String,
    pub version: u64,
    pub schema_hash: String,
    pub content_ref: String,
    pub slice_spec: Option<String>,
    pub updated_at: String,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ProtocolSessionView {
    pub session_id: String,
    pub protocol_name: String,
    pub protocol_version: u32,
    pub status: String,
    pub step_count: u32,
    pub max_steps: u32,
    pub role_bindings: BTreeMap<String, String>,
    pub current_states: Value,
    pub awaiting_human: Option<AwaitingHumanView>,
    pub awaiting_event_key: Option<String>,
    pub next_deadline_at: Option<String>,
    pub nudge_count: u32,
    pub last_error: Option<String>,
    pub checkpoints: Vec<CheckpointView>,
    pub artifact_slots: Vec<ArtifactSlotView>,
}

#[derive(Serialize)]
struct SessionNotFoundBody {
    error: &'static str,
    code: &'static str,
}

/// `GET /api/sessions/{id}/protocol` — read-only protocol session view scoped
/// to `CurrentUser`.
pub(crate) async fn get_protocol_session(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    let row = match ProtocolStore::get_session_for_user(&conn, &id, &user.0) {
        Ok(Some(row)) => row,
        Ok(None) => {
            return (
                StatusCode::NOT_FOUND,
                axum::Json(SessionNotFoundBody {
                    error: "protocol session not found",
                    code: "session_not_found",
                }),
            )
                .into_response();
        }
        Err(err) => return db_error(err),
    };
    let checkpoints = match ProtocolStore::list_checkpoints(&conn, &id) {
        Ok(rows) => rows
            .into_iter()
            .map(|c| CheckpointView {
                seq: c.seq,
                from_role: c.from_role,
                to_role: c.to_role,
                label: c.label,
                created_at: c.created_at,
            })
            .collect(),
        Err(err) => return db_error(err),
    };
    let artifact_slots = match ProtocolStore::list_artifact_slots(&conn, &id) {
        Ok(rows) => rows
            .into_iter()
            .map(|s| ArtifactSlotView {
                slot_id: s.slot_id,
                payload_sort: s.payload_sort,
                owner_role: s.owner_role,
                version: s.version,
                schema_hash: s.schema_hash,
                content_ref: s.content_ref,
                slice_spec: s.slice_spec,
                updated_at: s.updated_at,
            })
            .collect(),
        Err(err) => return db_error(err),
    };
    let role_bindings: BTreeMap<String, String> =
        serde_json::from_str(&row.role_bindings_json).unwrap_or_default();
    let current_states: Value =
        serde_json::from_str(&row.current_states_json).unwrap_or(Value::Object(Default::default()));
    let awaiting_human = row.interrupt_kind.map(|kind| AwaitingHumanView {
        interrupt_kind: kind,
        interrupt_ref_id: row.interrupt_ref_id,
    });
    let view = ProtocolSessionView {
        session_id: row.id,
        protocol_name: row.protocol_name,
        protocol_version: row.protocol_version,
        status: row.status,
        step_count: row.step_count,
        max_steps: row.max_steps,
        role_bindings,
        current_states,
        awaiting_human,
        awaiting_event_key: row.awaiting_event_key,
        next_deadline_at: row.next_deadline_at,
        nudge_count: row.nudge_count,
        last_error: row.last_error,
        checkpoints,
        artifact_slots,
    };
    (StatusCode::OK, axum::Json(view)).into_response()
}

#[cfg(test)]
mod tests;
