//! Additive v0.4.4 contract types:
//! - P0-1: Per-conversation memory scope (`conv:<groupId>`).
//! - P0-2: Skill scripts (`SkillScriptMeta`, `SkillScript`, `UpsertSkillScript`, `SkillScripts`).
//! - P0-3: Cross-session task list & deep links (`CrossSessionTask`, `CrossSessionTasks`, `robroz://task/{id}`).
//! - P1-3: Group leader & protocol read-receipt status (`SetGroupLeader`, `ParticipantStatusEntry`, `GroupProtocolStatus`).

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;

use crate::TaskState;

// ---------- P0-2: Skill scripts ----------

/// Maximum UTF-8 byte length of a single skill script file (64 KiB).
pub const SKILL_SCRIPT_MAX_BYTES: usize = 64 * 1024;
/// Maximum number of scripts attached to one skill.
pub const SKILL_SCRIPTS_PER_SKILL_MAX: usize = 16;
/// Maximum length of a skill script filename.
pub const SKILL_SCRIPT_NAME_MAX: usize = 64;

/// Allowed script filename: 1..=64 ASCII `[a-zA-Z0-9._-]`, no path separators,
/// no leading dot, and no `..` traversal sequence.
pub fn validate_skill_script_name(name: &str) -> bool {
    if name.is_empty() || name.len() > SKILL_SCRIPT_NAME_MAX {
        return false;
    }
    if name.starts_with('.') || name.contains("..") {
        return false;
    }
    name.bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Script runtime identifier. Unknown runtimes round-trip via `Other` so older
/// clients never fail to decode future runtimes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SkillScriptRuntime {
    Sh,
    Python,
    Node,
    Other(String),
}

impl SkillScriptRuntime {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "sh" => Some(Self::Sh),
            "python" => Some(Self::Python),
            "node" => Some(Self::Node),
            _ => None,
        }
    }

    pub fn from_wire(raw: &str) -> Self {
        match Self::parse(raw) {
            Some(rt) if rt.to_string() == raw => rt,
            _ => Self::Other(raw.to_string()),
        }
    }
}

impl fmt::Display for SkillScriptRuntime {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sh => f.write_str("sh"),
            Self::Python => f.write_str("python"),
            Self::Node => f.write_str("node"),
            Self::Other(raw) => f.write_str(raw),
        }
    }
}

impl Serialize for SkillScriptRuntime {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for SkillScriptRuntime {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        Ok(Self::from_wire(&raw))
    }
}

/// Summary metadata for one script attached to a skill.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillScriptMeta {
    pub name: String,
    pub runtime: SkillScriptRuntime,
    /// Lowercase hex SHA-256 of the script content.
    pub sha256: String,
    pub size_bytes: u64,
    pub updated_at: String,
}

/// Full script payload returned by `GET /api/skills/{id}/scripts/{name}` and
/// `PUT /api/skills/{id}/scripts/{name}`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillScript {
    #[serde(flatten)]
    pub meta: SkillScriptMeta,
    pub content: String,
}

/// `PUT /api/skills/{id}/scripts/{name}` request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpsertSkillScript {
    pub runtime: SkillScriptRuntime,
    pub content: String,
}

/// `GET /api/skills/{id}/scripts` response body, ordered by `name` ascending.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SkillScripts {
    pub scripts: Vec<SkillScriptMeta>,
}

// ---------- P0-3: Cross-session task list & deep links ----------

/// URI scheme prefix for deep-linking directly to a task across sessions.
pub const TASK_DEEP_LINK_PREFIX: &str = "robroz://task/";
/// Default page size for `GET /api/tasks`.
pub const CROSS_SESSION_TASKS_DEFAULT_LIMIT: usize = 50;
/// Maximum page size for `GET /api/tasks`.
pub const CROSS_SESSION_TASKS_MAX_LIMIT: usize = 200;

/// Build the canonical deep link for a task id.
pub fn task_deep_link(task_id: &str) -> String {
    format!("{TASK_DEEP_LINK_PREFIX}{task_id}")
}

/// Extract the task id from a `robroz://task/{taskId}` deep link.
pub fn parse_task_deep_link(uri: &str) -> Option<&str> {
    let id = uri.trim().strip_prefix(TASK_DEEP_LINK_PREFIX)?;
    if id.is_empty()
        || id
            .chars()
            .any(|c| c.is_whitespace() || c == '/' || c == '?' || c == '#')
    {
        return None;
    }
    Some(id)
}

/// One row in `GET /api/tasks` across all conversations the caller can access.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossSessionTask {
    pub id: String,
    pub group_id: String,
    pub group_name: String,
    pub is_dm: bool,
    pub assignee_bot_id: String,
    pub assignee_bot_name: String,
    pub prompt: String,
    pub state: TaskState,
    pub created_at: String,
    pub updated_at: String,
    pub deep_link: String,
    /// contract-v0.4.12: why a task was cancelled.
    /// [`crate::TASK_CANCELED_BRO_DELETED`] (`"bro_deleted"`) means the task's bro
    /// was deleted; see [`crate::TaskCancellation`]. A string, so clients accept
    /// future reasons. Absent from an older host and omitted when `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canceled_reason: Option<String>,
}

/// `GET /api/tasks` response body, newest `updatedAt` first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CrossSessionTasks {
    pub tasks: Vec<CrossSessionTask>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

// ---------- P1-3: Group leader & protocol status ----------

/// `PATCH /api/groups/{id}/leader` request body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SetGroupLeader {
    /// Target member bro id, or `null` to clear the group leader.
    pub leader_bot_id: Option<String>,
}

/// One participant's read-receipt watermark in `GET /api/groups/{id}/protocol-status`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParticipantStatusEntry {
    pub role: String,
    /// Host participant state: `"active"`, `"running"`, `"blocked"`, `"idle"`, `"dormant"` (default), or a future state.
    pub state: String,
    pub read_seq: u64,
    pub head_seq: u64,
    pub unread_count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_turn_seq: Option<u64>,
}

/// `GET /api/groups/{id}/protocol-status` and `PATCH /api/groups/{id}/leader` response body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupProtocolStatus {
    pub group_id: String,
    pub leader_bot_id: Option<String>,
    pub head_seq: u64,
    pub participants: Vec<ParticipantStatusEntry>,
    /// Compact 1-line status string (`role:state(read/head)`), useful for tooltips or debug strips.
    pub compact: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MemoryScope, MemorySource, MemoryStatus, Skill};

    #[test]
    fn memory_scope_conversation_parses_and_round_trips() {
        assert_eq!(
            MemoryScope::parse("conv:g123"),
            Some(MemoryScope::Conversation("g123".into()))
        );
        assert_eq!(
            MemoryScope::for_conversation("g123").to_string(),
            "conv:g123"
        );
        assert_eq!(
            MemoryScope::from_wire("conv:g123"),
            MemoryScope::Conversation("g123".into())
        );
        for bad in ["conv:", "conv: ", "conv:g 1", "conv:\tg1"] {
            assert_eq!(MemoryScope::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn skill_script_name_validation() {
        for ok in ["run.sh", "fetch_data.py", "build-v2.mjs", "script1"] {
            assert!(validate_skill_script_name(ok), "{ok}");
        }
        for bad in [
            "", ".hidden", "../a.sh", "a/b.sh", "a\\b.sh", "a b.sh", "a..b",
        ] {
            assert!(!validate_skill_script_name(bad), "{bad}");
        }
        assert!(!validate_skill_script_name(
            &"a".repeat(SKILL_SCRIPT_NAME_MAX + 1)
        ));
    }

    #[test]
    fn skill_without_scripts_omits_field_and_with_scripts_round_trips() {
        let mut skill = Skill {
            id: "sk1".into(),
            scope: "bot:b1".into(),
            slug: "deploy".into(),
            title: "Deploy".into(),
            instruction: "Run deploy".into(),
            source: MemorySource::User,
            status: MemoryStatus::Kept,
            created_at: "2026-12-24T19:00:00Z".into(),
            updated_at: "2026-12-24T19:00:00Z".into(),
            confirm_id: None,
            source_task_id: None,
            steps: None,
            scripts: None,
        };
        let raw = serde_json::to_string(&skill).unwrap();
        assert!(
            !raw.contains("scripts"),
            "absent scripts must not serialize: {raw}"
        );

        skill.scripts = Some(vec![SkillScriptMeta {
            name: "check.sh".into(),
            runtime: SkillScriptRuntime::Sh,
            sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
            size_bytes: 128,
            updated_at: "2026-12-24T19:05:00Z".into(),
        }]);
        let raw2 = serde_json::to_string(&skill).unwrap();
        assert!(raw2.contains("\"sizeBytes\":128"));
        let decoded: Skill = serde_json::from_str(&raw2).unwrap();
        assert_eq!(decoded, skill);
    }

    #[test]
    fn task_deep_link_build_and_parse() {
        let link = task_deep_link("task_01abc");
        assert_eq!(link, "robroz://task/task_01abc");
        assert_eq!(parse_task_deep_link(&link), Some("task_01abc"));
        for bad in [
            "robroz://task/",
            "robroz://task/a/b",
            "https://example.com",
            "robroz://task/a?x=1",
        ] {
            assert_eq!(parse_task_deep_link(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn group_protocol_status_wire_shape_matches_host() {
        let json = r#"{
            "groupId": "g1",
            "leaderBotId": "bot_pm",
            "headSeq": 12,
            "participants": [
                {"role": "bot_pm", "state": "idle", "readSeq": 12, "headSeq": 12, "unreadCount": 0, "lastTurnSeq": 12},
                {"role": "bot_fe", "state": "waiting", "readSeq": 9, "headSeq": 12, "unreadCount": 3}
            ],
            "compact": "bot_pm:idle(12/12) bot_fe:waiting(9/12)"
        }"#;
        let parsed: GroupProtocolStatus = serde_json::from_str(json).unwrap();
        assert_eq!(parsed.leader_bot_id.as_deref(), Some("bot_pm"));
        assert_eq!(parsed.participants.len(), 2);
        assert_eq!(parsed.participants[1].unread_count, 3);
        assert_eq!(parsed.participants[1].last_turn_seq, None);
    }
}
