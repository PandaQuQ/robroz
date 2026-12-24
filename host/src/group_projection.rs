//! Additive SQLite persistence for group leader routing, three-tier history
//! projection cursors, milestone digests, and shared participant read-receipt
//! status (`protoworkol` v0.2 host storage layer).
//!
//! Pure `rusqlite` with zero dependency on private `protoworkol` so public
//! zero-key builds of `robroz-host` remain 100% self-contained.

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

/// Additive SQLite schema for canonical group logs, per-role projection cursors
/// (read-receipt watermarks + participant state), and milestone room digests.
pub const SCHEMA: &str = r#"
CREATE TABLE IF NOT EXISTS group_canonical_log (
    group_id       TEXT NOT NULL,
    seq            INTEGER NOT NULL,
    sender         TEXT NOT NULL,
    timestamp_utc  TEXT NOT NULL,
    summary_text   TEXT NOT NULL,
    slot_refs_json TEXT NOT NULL DEFAULT '[]',
    is_milestone   INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (group_id, seq)
);

CREATE TABLE IF NOT EXISTS group_role_cursors (
    group_id          TEXT NOT NULL,
    role              TEXT NOT NULL,
    last_seen_seq     INTEGER NOT NULL DEFAULT 0,
    last_digest_hash  TEXT NOT NULL DEFAULT '',
    participant_state TEXT NOT NULL DEFAULT 'dormant',
    last_turn_seq     INTEGER,
    updated_at        TEXT NOT NULL,
    PRIMARY KEY (group_id, role)
);

CREATE TABLE IF NOT EXISTS group_room_digests (
    group_id            TEXT PRIMARY KEY,
    digest_hash         TEXT NOT NULL,
    covered_through_seq INTEGER NOT NULL DEFAULT 0,
    content             TEXT NOT NULL,
    updated_at          TEXT NOT NULL
);
"#;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CanonicalLogRow {
    pub group_id: String,
    pub seq: u64,
    pub sender: String,
    pub timestamp_utc: String,
    pub summary_text: String,
    pub slot_refs_json: String,
    pub is_milestone: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoleCursorRow {
    pub group_id: String,
    pub role: String,
    pub last_seen_seq: u64,
    pub last_digest_hash: String,
    pub participant_state: String,
    pub last_turn_seq: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoomDigestRow {
    pub group_id: String,
    pub digest_hash: String,
    pub covered_through_seq: u64,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParticipantStatusRow {
    pub role: String,
    pub state: String,
    pub read_seq: u64,
    pub head_seq: u64,
    pub unread_count: u64,
    pub last_turn_seq: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupProtocolStatusView {
    pub group_id: String,
    pub leader_bot_id: Option<String>,
    pub head_seq: u64,
    pub participants: Vec<ParticipantStatusRow>,
    pub compact: String,
}

pub struct GroupProjectionStore;

impl GroupProjectionStore {
    pub fn get_leader_bot_id(
        conn: &Connection,
        group_id: &str,
    ) -> rusqlite::Result<Option<String>> {
        conn.query_row(
            "SELECT leader_bot_id FROM groups WHERE id = ?1",
            [group_id],
            |r| r.get::<_, Option<String>>(0),
        )
        .optional()
        .map(|opt| opt.flatten())
    }

    pub fn set_leader_bot_id(
        conn: &Connection,
        group_id: &str,
        leader_bot_id: Option<&str>,
    ) -> rusqlite::Result<usize> {
        conn.execute(
            "UPDATE groups SET leader_bot_id = ?2 WHERE id = ?1",
            params![group_id, leader_bot_id],
        )
    }

    pub fn list_group_member_bot_ids(
        conn: &Connection,
        group_id: &str,
    ) -> rusqlite::Result<Vec<String>> {
        let mut stmt =
            conn.prepare("SELECT bot_id FROM memberships WHERE group_id = ?1 ORDER BY rowid ASC")?;
        let rows = stmt
            .query_map([group_id], |r| r.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn head_seq(conn: &Connection, group_id: &str) -> rusqlite::Result<u64> {
        let max_seq: Option<i64> = conn.query_row(
            "SELECT MAX(seq) FROM group_canonical_log WHERE group_id = ?1",
            [group_id],
            |r| r.get(0),
        )?;
        Ok(max_seq.unwrap_or(0).max(0) as u64)
    }

    pub fn append_canonical_log(
        conn: &Connection,
        entry: &CanonicalLogRow,
        now_rfc3339: &str,
    ) -> rusqlite::Result<u64> {
        let seq = if entry.seq > 0 {
            entry.seq
        } else {
            Self::head_seq(conn, &entry.group_id)? + 1
        };
        conn.execute(
            "INSERT INTO group_canonical_log (
                group_id, seq, sender, timestamp_utc, summary_text, slot_refs_json, is_milestone
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                entry.group_id,
                seq as i64,
                entry.sender,
                entry.timestamp_utc,
                entry.summary_text,
                entry.slot_refs_json,
                if entry.is_milestone { 1i64 } else { 0i64 },
            ],
        )?;
        conn.execute(
            "INSERT INTO group_role_cursors (
                group_id, role, last_seen_seq, last_digest_hash, participant_state, last_turn_seq, updated_at
             ) VALUES (?1, ?2, 0, '', 'dormant', ?3, ?4)
             ON CONFLICT(group_id, role) DO UPDATE SET
                last_turn_seq = excluded.last_turn_seq,
                updated_at = excluded.updated_at",
            params![entry.group_id, entry.sender, seq as i64, now_rfc3339],
        )?;
        Ok(seq)
    }

    pub fn list_canonical_log_since(
        conn: &Connection,
        group_id: &str,
        after_seq: u64,
    ) -> rusqlite::Result<Vec<CanonicalLogRow>> {
        let mut stmt = conn.prepare(
            "SELECT group_id, seq, sender, timestamp_utc, summary_text, slot_refs_json, is_milestone
             FROM group_canonical_log
             WHERE group_id = ?1 AND seq > ?2
             ORDER BY seq ASC",
        )?;
        let rows = stmt
            .query_map(params![group_id, after_seq as i64], |r| {
                Ok(CanonicalLogRow {
                    group_id: r.get(0)?,
                    seq: r.get::<_, i64>(1)?.max(0) as u64,
                    sender: r.get(2)?,
                    timestamp_utc: r.get(3)?,
                    summary_text: r.get(4)?,
                    slot_refs_json: r.get(5)?,
                    is_milestone: r.get::<_, i64>(6)? != 0,
                })
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(rows)
    }

    pub fn load_role_cursor(
        conn: &Connection,
        group_id: &str,
        role: &str,
    ) -> rusqlite::Result<RoleCursorRow> {
        let row = conn
            .query_row(
                "SELECT group_id, role, last_seen_seq, last_digest_hash, participant_state, last_turn_seq
                 FROM group_role_cursors
                 WHERE group_id = ?1 AND role = ?2",
                params![group_id, role],
                |r| {
                    Ok(RoleCursorRow {
                        group_id: r.get(0)?,
                        role: r.get(1)?,
                        last_seen_seq: r.get::<_, i64>(2)?.max(0) as u64,
                        last_digest_hash: r.get(3)?,
                        participant_state: r.get(4)?,
                        last_turn_seq: r.get::<_, Option<i64>>(5)?.map(|v| v.max(0) as u64),
                    })
                },
            )
            .optional()?;
        Ok(row.unwrap_or_else(|| RoleCursorRow {
            group_id: group_id.to_string(),
            role: role.to_string(),
            last_seen_seq: 0,
            last_digest_hash: String::new(),
            participant_state: "dormant".to_string(),
            last_turn_seq: None,
        }))
    }

    pub fn save_role_cursor(
        conn: &Connection,
        group_id: &str,
        role: &str,
        last_seen_seq: u64,
        last_digest_hash: &str,
        now_rfc3339: &str,
    ) -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO group_role_cursors (
                group_id, role, last_seen_seq, last_digest_hash, participant_state, last_turn_seq, updated_at
             ) VALUES (?1, ?2, ?3, ?4, 'idle', NULL, ?5)
             ON CONFLICT(group_id, role) DO UPDATE SET
                last_seen_seq = excluded.last_seen_seq,
                last_digest_hash = excluded.last_digest_hash,
                updated_at = excluded.updated_at",
            params![group_id, role, last_seen_seq as i64, last_digest_hash, now_rfc3339],
        )?;
        Ok(())
    }

    pub fn set_participant_state(
        conn: &Connection,
        group_id: &str,
        role: &str,
        state: &str,
        now_rfc3339: &str,
    ) -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO group_role_cursors (
                group_id, role, last_seen_seq, last_digest_hash, participant_state, last_turn_seq, updated_at
             ) VALUES (?1, ?2, 0, '', ?3, NULL, ?4)
             ON CONFLICT(group_id, role) DO UPDATE SET
                participant_state = excluded.participant_state,
                updated_at = excluded.updated_at",
            params![group_id, role, state, now_rfc3339],
        )?;
        Ok(())
    }

    pub fn load_room_digest(
        conn: &Connection,
        group_id: &str,
    ) -> rusqlite::Result<Option<RoomDigestRow>> {
        conn.query_row(
            "SELECT group_id, digest_hash, covered_through_seq, content
             FROM group_room_digests WHERE group_id = ?1",
            [group_id],
            |r| {
                Ok(RoomDigestRow {
                    group_id: r.get(0)?,
                    digest_hash: r.get(1)?,
                    covered_through_seq: r.get::<_, i64>(2)?.max(0) as u64,
                    content: r.get(3)?,
                })
            },
        )
        .optional()
    }

    pub fn save_room_digest(
        conn: &Connection,
        digest: &RoomDigestRow,
        now_rfc3339: &str,
    ) -> rusqlite::Result<()> {
        conn.execute(
            "INSERT INTO group_room_digests (
                group_id, digest_hash, covered_through_seq, content, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(group_id) DO UPDATE SET
                digest_hash = excluded.digest_hash,
                covered_through_seq = excluded.covered_through_seq,
                content = excluded.content,
                updated_at = excluded.updated_at",
            params![
                digest.group_id,
                digest.digest_hash,
                digest.covered_through_seq as i64,
                digest.content,
                now_rfc3339,
            ],
        )?;
        Ok(())
    }

    pub fn load_protocol_status_view(
        conn: &Connection,
        group_id: &str,
    ) -> rusqlite::Result<GroupProtocolStatusView> {
        let leader_bot_id = Self::get_leader_bot_id(conn, group_id)?;
        let members = Self::list_group_member_bot_ids(conn, group_id)?;
        let head_seq = Self::head_seq(conn, group_id)?;

        let mut participants = Vec::with_capacity(members.len());
        for role in members {
            let cursor = Self::load_role_cursor(conn, group_id, &role)?;
            participants.push(ParticipantStatusRow {
                role,
                state: cursor.participant_state,
                read_seq: cursor.last_seen_seq,
                head_seq,
                unread_count: head_seq.saturating_sub(cursor.last_seen_seq),
                last_turn_seq: cursor.last_turn_seq,
            });
        }
        let compact = participants
            .iter()
            .map(|p| format!("{}:{}({}/{})", p.role, p.state, p.read_seq, p.head_seq))
            .collect::<Vec<_>>()
            .join(" ");

        Ok(GroupProtocolStatusView {
            group_id: group_id.to_string(),
            leader_bot_id,
            head_seq,
            participants,
            compact,
        })
    }
}

#[cfg(test)]
mod tests;
