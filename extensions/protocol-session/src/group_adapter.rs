//! `protoworkol` v0.2 `GroupHostAdapter` implementation backed by `robroz-host`'s
//! additive SQLite group projection tables (`groups.leader_bot_id`,
//! `group_canonical_log`, `group_role_cursors`, `group_room_digests`).

use std::sync::{Arc, Mutex};

use chrono::Utc;
use protoworkol::{
    CanonicalLogEntry, GroupConfig, GroupHostAdapter, GroupRouter, HistoryProjection,
    IncomingGroupMessage, ParticipantState, ParticipantStatus, ProjectedContext, ProjectionBudget,
    Role, RoleCursor, RoomDigest, RoomStatusSnapshot, RouteDecision, SlotRef,
    UnmentionedAgentPolicy,
};
use robroz_host::group_projection::{CanonicalLogRow, GroupProjectionStore, RoomDigestRow};
use rusqlite::Connection;

#[derive(Debug)]
pub enum GroupAdapterError {
    Db(rusqlite::Error),
    Json(serde_json::Error),
}

impl std::fmt::Display for GroupAdapterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Db(e) => write!(f, "sqlite error: {e}"),
            Self::Json(e) => write!(f, "json error: {e}"),
        }
    }
}

impl std::error::Error for GroupAdapterError {}

impl From<rusqlite::Error> for GroupAdapterError {
    fn from(e: rusqlite::Error) -> Self {
        Self::Db(e)
    }
}

impl From<serde_json::Error> for GroupAdapterError {
    fn from(e: serde_json::Error) -> Self {
        Self::Json(e)
    }
}

fn parse_participant_state(raw: &str) -> ParticipantState {
    match raw {
        "idle" => ParticipantState::Idle,
        "active" => ParticipantState::Active,
        "blocked" => ParticipantState::Blocked,
        _ => ParticipantState::Dormant,
    }
}

/// SQLite-backed implementation of [`protoworkol::GroupHostAdapter`].
pub struct SqliteGroupHostAdapter {
    conn: Arc<Mutex<Connection>>,
    unmentioned_agent_policy: UnmentionedAgentPolicy,
}

impl SqliteGroupHostAdapter {
    pub fn new(
        conn: Arc<Mutex<Connection>>,
        unmentioned_agent_policy: UnmentionedAgentPolicy,
    ) -> Self {
        Self {
            conn,
            unmentioned_agent_policy,
        }
    }

    pub fn save_room_digest(
        &mut self,
        group_id: &str,
        digest: &RoomDigest,
    ) -> Result<(), GroupAdapterError> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        GroupProjectionStore::save_room_digest(
            &conn,
            &RoomDigestRow {
                group_id: group_id.to_string(),
                digest_hash: digest.digest_hash.clone(),
                covered_through_seq: digest.covered_through_seq,
                content: digest.content.clone(),
            },
            &now,
        )?;
        Ok(())
    }
}

impl GroupHostAdapter for SqliteGroupHostAdapter {
    type Error = GroupAdapterError;

    fn load_group_config(&self, group_id: &str) -> Result<GroupConfig, Self::Error> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let leader = GroupProjectionStore::get_leader_bot_id(&conn, group_id)?.map(Role::new);
        let members = GroupProjectionStore::list_group_member_bot_ids(&conn, group_id)?
            .into_iter()
            .map(Role::new)
            .collect();
        Ok(GroupConfig {
            group_id: group_id.to_string(),
            leader,
            members,
            unmentioned_agent_policy: self.unmentioned_agent_policy,
        })
    }

    fn append_group_log(
        &mut self,
        group_id: &str,
        entry: &CanonicalLogEntry,
    ) -> Result<u64, Self::Error> {
        let now = Utc::now().to_rfc3339();
        let slot_refs_json = serde_json::to_string(&entry.slot_refs)?;
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let seq = GroupProjectionStore::append_canonical_log(
            &conn,
            &CanonicalLogRow {
                group_id: group_id.to_string(),
                seq: entry.seq,
                sender: entry.sender.0.clone(),
                timestamp_utc: entry.timestamp_utc.clone(),
                summary_text: entry.summary_text.clone(),
                slot_refs_json,
                is_milestone: entry.is_milestone,
            },
            &now,
        )?;
        Ok(seq)
    }

    fn load_role_cursor(&self, group_id: &str, role: &Role) -> Result<RoleCursor, Self::Error> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let row = GroupProjectionStore::load_role_cursor(&conn, group_id, &role.0)?;
        Ok(RoleCursor {
            group_id: row.group_id,
            role: Role::new(row.role),
            last_seen_seq: row.last_seen_seq,
            last_digest_hash: row.last_digest_hash,
        })
    }

    fn save_role_cursor(&mut self, cursor: &RoleCursor) -> Result<(), Self::Error> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        GroupProjectionStore::save_role_cursor(
            &conn,
            &cursor.group_id,
            &cursor.role.0,
            cursor.last_seen_seq,
            &cursor.last_digest_hash,
            &now,
        )?;
        Ok(())
    }

    fn load_room_digest(&self, group_id: &str) -> Result<Option<RoomDigest>, Self::Error> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        Ok(
            GroupProjectionStore::load_room_digest(&conn, group_id)?.map(|d| RoomDigest {
                digest_hash: d.digest_hash,
                covered_through_seq: d.covered_through_seq,
                content: d.content,
            }),
        )
    }

    fn list_group_log_since(
        &self,
        group_id: &str,
        after_seq: u64,
    ) -> Result<Vec<CanonicalLogEntry>, Self::Error> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let rows = GroupProjectionStore::list_canonical_log_since(&conn, group_id, after_seq)?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let slot_refs: Vec<SlotRef> = serde_json::from_str(&row.slot_refs_json)?;
            out.push(CanonicalLogEntry {
                seq: row.seq,
                sender: Role::new(row.sender),
                timestamp_utc: row.timestamp_utc,
                summary_text: row.summary_text,
                slot_refs,
                is_milestone: row.is_milestone,
            });
        }
        Ok(out)
    }

    fn load_room_status(&self, group_id: &str) -> Result<RoomStatusSnapshot, Self::Error> {
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        let view = GroupProjectionStore::load_protocol_status_view(&conn, group_id)?;
        let participants = view
            .participants
            .into_iter()
            .map(|p| {
                ParticipantStatus::new(
                    Role::new(p.role),
                    parse_participant_state(&p.state),
                    p.read_seq,
                    p.head_seq,
                    p.last_turn_seq,
                )
            })
            .collect();
        Ok(RoomStatusSnapshot {
            head_seq: view.head_seq,
            participants,
        })
    }

    fn set_participant_state(
        &mut self,
        group_id: &str,
        role: &Role,
        state: ParticipantState,
    ) -> Result<(), Self::Error> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("sqlite mutex poisoned");
        GroupProjectionStore::set_participant_state(
            &conn,
            group_id,
            &role.0,
            state.as_str(),
            &now,
        )?;
        Ok(())
    }
}

/// High-level runtime coordinating leader-default zero-activation routing,
/// three-tier projection, and read-receipt watermark commits.
pub struct GroupRoutingRuntime {
    adapter: SqliteGroupHostAdapter,
}

impl GroupRoutingRuntime {
    pub fn new(
        conn: Arc<Mutex<Connection>>,
        unmentioned_agent_policy: UnmentionedAgentPolicy,
    ) -> Self {
        Self {
            adapter: SqliteGroupHostAdapter::new(conn, unmentioned_agent_policy),
        }
    }

    pub fn adapter_mut(&mut self) -> &mut SqliteGroupHostAdapter {
        &mut self.adapter
    }

    /// Append the canonical message and compute deterministic activation targets.
    /// Non-target members remain `Dormant` with unchanged `read_seq` and zero monitor allocations.
    pub fn ingest_and_route(
        &mut self,
        group_id: &str,
        mut msg: IncomingGroupMessage,
        entry: &CanonicalLogEntry,
    ) -> Result<(u64, RouteDecision), GroupAdapterError> {
        let seq = self.adapter.append_group_log(group_id, entry)?;
        msg.seq = seq;
        let cfg = self.adapter.load_group_config(group_id)?;
        let decision = GroupRouter::route(&cfg, &msg);
        Ok((seq, decision))
    }

    /// Build a three-tier bounded [`ProjectedContext`] (including the shared
    /// [`RoomStatusSnapshot`]) for a woken role and mark that role `Active`.
    pub fn project_for_role(
        &mut self,
        group_id: &str,
        role: &Role,
        protocol_header: &str,
        budget: &ProjectionBudget,
    ) -> Result<ProjectedContext, GroupAdapterError> {
        self.adapter
            .set_participant_state(group_id, role, ParticipantState::Active)?;
        let digest = self.adapter.load_room_digest(group_id)?;
        let status = self.adapter.load_room_status(group_id)?;
        let cursor = self.adapter.load_role_cursor(group_id, role)?;
        let entries = self
            .adapter
            .list_group_log_since(group_id, cursor.last_seen_seq)?;
        Ok(HistoryProjection::build(
            protocol_header,
            digest.as_ref(),
            status,
            &cursor,
            &entries,
            budget,
        ))
    }

    /// Advance `read_seq` and transition the role to `Idle` once its projected
    /// turn completes.
    pub fn commit_role_turn(
        &mut self,
        group_id: &str,
        role: &Role,
        next_last_seen_seq: u64,
        digest_hash: &str,
    ) -> Result<(), GroupAdapterError> {
        self.adapter.save_role_cursor(&RoleCursor {
            group_id: group_id.to_string(),
            role: role.clone(),
            last_seen_seq: next_last_seen_seq,
            last_digest_hash: digest_hash.to_string(),
        })?;
        self.adapter
            .set_participant_state(group_id, role, ParticipantState::Idle)?;
        Ok(())
    }
}
