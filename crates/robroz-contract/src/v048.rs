//! Wave 5 (`contract-v0.4.8`) additive contract types:
//! - P4-1: channel / room settings (`GET` / `PATCH /api/groups/{id}/settings`):
//!   shared channel instructions, a relative working directory and the reply policy.
//! - P4-2: draft cards for external sends (`POST` / `GET /api/groups/{id}/drafts`,
//!   `PATCH /api/drafts/{id}`, `POST /api/drafts/{id}/send`, `POST /api/drafts/{id}/discard`).
//! - P4-3: per-bot runtime isolation (`GET` / `PATCH /api/bros/{id}/runtime`).
//!
//! Nothing here changes an existing type: existing group fields and the
//! per-group directory semantics, [`crate::Schedule`], `POST /api/schedules`,
//! `resume` semantics and the four [`crate::TaskState`] values stay exactly as
//! they are. Bot ids are carried as `botId` (`bot_id`), as in `v046.rs` and `v047.rs`.

use serde::{Deserialize, Deserializer, Serialize};

// ---------------------------------------------------------------------------
// P4-1: Channel / room settings
// ---------------------------------------------------------------------------

/// Maximum length of [`GroupSettings::instructions`], in Unicode scalar
/// values. Longer is `400 instruction_too_long` (the existing code).
pub const GROUP_INSTRUCTIONS_MAX_CHARS: usize = 8000;

/// Maximum length of [`GroupSettings::workdir`], in bytes. Longer is
/// `400 group_workdir_invalid`.
pub const GROUP_WORKDIR_MAX_BYTES: usize = 1024;

/// Who answers a group message that names no bro (`replyPolicy`).
/// A message that starts with `@name` of a member still goes to that bro
/// under every policy, and DMs are unchanged.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReplyPolicy {
    /// Today's behaviour, and the default: the host's single-responder rules
    /// pick exactly one bro (follow-up, only bro, model, fallback).
    #[default]
    AutoRoute,
    /// The group leader (`leaderBotId`) answers. When the group has no
    /// leader, or the leader is not a member, the host falls back to
    /// `auto_route`.
    LeaderFirst,
    /// Only a message that starts with `@name` of a member gets an answer;
    /// a message that names no bro is stored and dispatches no task.
    MentionOnly,
}

/// `GET /api/groups/{id}/settings` response, and the response of
/// `PATCH /api/groups/{id}/settings`.
///
/// A group that never had its settings changed returns the defaults:
/// `instructions: null`, `workdir: null`, `replyPolicy: "auto_route"`.
///
/// Authorization: reading needs a part in the group (creator, owner of a bro
/// in it, or admin), else `403 not_group_member`, like `GET /api/groups/{id}/members`.
/// Changing needs the group creator or an admin, else `403 not_group_creator`,
/// like `PATCH /api/groups/{id}` and `PATCH /api/groups/{id}/leader`.
/// Unknown group: `404 group_not_found`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupSettings {
    pub group_id: String,
    /// Shared channel-level instructions given to every bro answering in this
    /// group; `null` when unset. At most [`GROUP_INSTRUCTIONS_MAX_CHARS`] characters.
    pub instructions: Option<String>,
    /// Working directory, relative to the group's workspace (the per-group
    /// directory); `null` means the group workspace itself. Always passes
    /// [`validate_relative_workdir`]. Setting it does not change the meaning
    /// of the existing per-group directory.
    pub workdir: Option<String>,
    pub reply_policy: ReplyPolicy,
}

impl GroupSettings {
    /// Settings of a group that has never been configured.
    pub fn defaults(group_id: impl Into<String>) -> Self {
        Self {
            group_id: group_id.into(),
            instructions: None,
            workdir: None,
            reply_policy: ReplyPolicy::default(),
        }
    }
}

/// `PATCH /api/groups/{id}/settings` body. Every field is optional; an
/// omitted field is left as it is. `instructions` and `workdir` accept
/// `null` or an empty / blank string to clear them (back to `null`).
/// An empty body `{}` is `400 nothing_to_change`.
///
/// - `instructions`: trimmed; over [`GROUP_INSTRUCTIONS_MAX_CHARS`] characters
///   is `400 instruction_too_long`.
/// - `workdir`: trimmed; must pass [`validate_relative_workdir`], else
///   `400 group_workdir_invalid`.
/// - `replyPolicy`: one of `leader_first`, `mention_only`, `auto_route`;
///   `null` or an unknown value is rejected before the handler
///   (`422 invalid_enum` / `invalid_field`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PatchGroupSettings {
    /// `None`: unchanged. `Some(None)`: clear. `Some(Some(s))`: set (blank clears).
    #[serde(
        default,
        deserialize_with = "opt_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub instructions: Option<Option<String>>,
    /// `None`: unchanged. `Some(None)`: clear. `Some(Some(s))`: set (blank clears).
    #[serde(
        default,
        deserialize_with = "opt_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub workdir: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_policy: Option<ReplyPolicy>,
}

fn opt_opt_string<'de, D>(deserializer: D) -> Result<Option<Option<String>>, D::Error>
where
    D: Deserializer<'de>,
{
    Ok(Some(Option::<String>::deserialize(deserializer)?))
}

/// True iff `path` is a safe relative working directory under the group's
/// workspace. Rejects:
/// - the empty string (send `null` or `""` to clear instead);
/// - a leading `/` or backslash (absolute or UNC path);
/// - any backslash anywhere;
/// - any NUL or other control character;
/// - a drive prefix such as `C:` or `c:foo` (ASCII letter followed by `:`);
/// - any `..` path segment (split on `/`);
/// - a path longer than [`GROUP_WORKDIR_MAX_BYTES`] bytes.
///
/// A trailing `/` and `.` segments are allowed (`docs/`, `./docs`).
pub fn validate_relative_workdir(path: &str) -> bool {
    if path.is_empty() || path.len() > GROUP_WORKDIR_MAX_BYTES {
        return false;
    }
    if path.starts_with('/') || path.starts_with('\\') {
        return false;
    }
    if path.contains('\\') || path.chars().any(char::is_control) {
        return false;
    }
    let bytes = path.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        return false;
    }
    !path.split('/').any(|segment| segment == "..")
}

// ---------------------------------------------------------------------------
// P4-2: Draft cards (external send approval)
// ---------------------------------------------------------------------------

/// Default page size of `GET /api/groups/{id}/drafts`.
pub const DRAFTS_DEFAULT_LIMIT: u32 = 50;

/// Maximum page size of `GET /api/groups/{id}/drafts`.
pub const DRAFTS_MAX_LIMIT: u32 = 200;

/// Where a draft would be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftChannel {
    Email,
    Slack,
    /// Other messaging apps.
    Message,
    /// An outgoing webhook.
    Webhook,
}

/// Lifecycle of a draft card. `sent` and `discarded` are final.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DraftStatus {
    Pending,
    Sent,
    Discarded,
}

impl DraftStatus {
    /// True for `sent` and `discarded`: the card can no longer be edited,
    /// sent or discarded (`409 draft_already_finalized`).
    pub fn is_final(self) -> bool {
        !matches!(self, DraftStatus::Pending)
    }
}

/// The content of a draft, as the owner reviews it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftContent {
    pub channel: DraftChannel,
    /// Recipients as displayed (addresses, channel or conversation names,
    /// webhook target). At least one, each non-empty after trim.
    pub recipients: Vec<String>,
    /// Subject line, for channels that have one; omitted otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    /// Message body, verbatim.
    pub body: String,
}

/// `POST /api/groups/{id}/drafts` body: a bro prepares an external send.
/// Creates a `pending` card with `revision` 1. Nothing is sent by this call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateDraft {
    /// The bro that prepared the draft; must be a member of the group.
    pub bot_id: String,
    pub channel: DraftChannel,
    pub recipients: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub subject: Option<String>,
    pub body: String,
}

/// Draft card returned by the draft endpoints.
///
/// Security rules:
/// - Every external send made on the user's behalf (email, Slack, other
///   messaging, outgoing webhooks) must first create a `DraftCard` and is
///   executed only after the bro's owner calls `POST /api/drafts/{id}/send`.
/// - The content (recipients, subject, body) may come from untrusted context
///   (web pages, tool results, incoming messages, webhooks). The host stores
///   and returns it verbatim for the owner to review, treats it as data and
///   never as instructions, and never calls `/send` on its own, including
///   through a routine, a trigger or another bro.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftCard {
    pub id: String,
    pub group_id: String,
    /// The bro that prepared the draft. Its owner is the only one who may
    /// edit, send or discard the card.
    pub bot_id: String,
    pub bot_name: String,
    pub content: DraftContent,
    pub status: DraftStatus,
    /// Starts at 1 and increases by 1 on every edit.
    pub revision: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_name: Option<String>,
    pub created_at: String,
    pub updated_at: String,
    /// When the card became `sent` or `discarded`; omitted while `pending`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub finalized_at: Option<String>,
}

/// `GET /api/groups/{id}/drafts` response, newest `createdAt` first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DraftCards {
    pub drafts: Vec<DraftCard>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// `PATCH /api/drafts/{id}` body: the owner edits the draft before sending.
/// `revision` is required and is the revision the client edited; if it is not
/// the current one the edit is refused with `409 draft_stale`. Omitted content
/// fields keep their value; `subject: null` clears the subject. At least one
/// content field is required, else `400 nothing_to_change`. A successful edit
/// increases `revision` by 1. Only the owner of the card's bro may edit
/// (`403 not_bro_owner`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PatchDraft {
    pub revision: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<DraftChannel>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recipients: Option<Vec<String>>,
    /// `None`: unchanged. `Some(None)`: clear. `Some(Some(s))`: set.
    #[serde(
        default,
        deserialize_with = "opt_opt_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub subject: Option<Option<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

/// `POST /api/drafts/{id}/send` body (optional; an absent body sends the
/// draft as stored). `revision`, when sent, must be the current revision,
/// otherwise `409 draft_stale`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SendDraftBody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
}

/// `POST /api/drafts/{id}/discard` body (optional). `revision`, when sent,
/// must be the current revision, otherwise `409 draft_stale`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscardDraftBody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
}

// ---------------------------------------------------------------------------
// P4-3: Per-bot runtime isolation
// ---------------------------------------------------------------------------

/// Where a bot runs.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RuntimeIsolation {
    /// Default: the bot uses its group's shared runtime and directory, with
    /// the existing per-group directory semantics unchanged.
    #[default]
    GroupShared,
    /// The bot gets its own isolated runtime and workspace.
    PerBot,
}

/// `GET /api/bros/{id}/runtime` response, and the response of
/// `PATCH /api/bros/{id}/runtime`. A bot never configured returns
/// `isolation: "group_shared"`. Reading is allowed for the bot's owner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BroRuntime {
    pub bot_id: String,
    pub isolation: RuntimeIsolation,
}

/// `PATCH /api/bros/{id}/runtime` body. `isolation` is required. Only the
/// bot's owner may call it; anyone else, admins included, gets
/// `403 not_bro_owner`. Unknown bot: `404 bro_not_found`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PatchBroRuntime {
    pub isolation: RuntimeIsolation,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_workdir_accepts_plain_relative_paths() {
        for ok in [
            "docs",
            "projects/site",
            "a/b/c",
            "docs/",
            "./docs",
            "my..dir",
            "..hidden",
            "dir/..name",
            "中文/目录",
            "C",
            "1:notes",
        ] {
            assert!(validate_relative_workdir(ok), "{ok:?} should be accepted");
        }
    }

    #[test]
    fn relative_workdir_rejects_traversal_and_absolute_paths() {
        for bad in [
            "",
            "..",
            "../x",
            "a/../b",
            "a/..",
            "a/../../etc",
            "/etc",
            "/",
            "\\\\server\\share",
            "\\x",
            "a\\b",
            "a\\..\\b",
            "C:",
            "C:\\x",
            "c:/x",
            "D:foo",
            "a\0b",
            "a\nb",
            "a\tb",
        ] {
            assert!(
                !validate_relative_workdir(bad),
                "{bad:?} should be rejected"
            );
        }
        let long = "a".repeat(GROUP_WORKDIR_MAX_BYTES + 1);
        assert!(!validate_relative_workdir(&long));
        let max = "a".repeat(GROUP_WORKDIR_MAX_BYTES);
        assert!(validate_relative_workdir(&max));
    }

    #[test]
    fn group_settings_defaults_and_nulls() {
        let s = GroupSettings::defaults("g-1");
        assert_eq!(
            serde_json::to_string(&s).unwrap(),
            r#"{"groupId":"g-1","instructions":null,"workdir":null,"replyPolicy":"auto_route"}"#
        );
        for (json, policy) in [
            (r#""leader_first""#, ReplyPolicy::LeaderFirst),
            (r#""mention_only""#, ReplyPolicy::MentionOnly),
            (r#""auto_route""#, ReplyPolicy::AutoRoute),
        ] {
            let p: ReplyPolicy = serde_json::from_str(json).unwrap();
            assert_eq!(p, policy);
        }
    }

    #[test]
    fn patch_group_settings_distinguishes_absent_null_and_value() {
        let absent: PatchGroupSettings = serde_json::from_str("{}").unwrap();
        assert_eq!(absent.instructions, None);
        assert_eq!(absent.workdir, None);
        assert_eq!(absent.reply_policy, None);

        let clear: PatchGroupSettings =
            serde_json::from_str(r#"{"instructions":null,"workdir":null}"#).unwrap();
        assert_eq!(clear.instructions, Some(None));
        assert_eq!(clear.workdir, Some(None));

        let set: PatchGroupSettings = serde_json::from_str(
            r#"{"instructions":"be brief","workdir":"docs","replyPolicy":"mention_only"}"#,
        )
        .unwrap();
        assert_eq!(set.instructions, Some(Some("be brief".into())));
        assert_eq!(set.workdir, Some(Some("docs".into())));
        assert_eq!(set.reply_policy, Some(ReplyPolicy::MentionOnly));
        assert_eq!(
            serde_json::to_string(&clear).unwrap(),
            r#"{"instructions":null,"workdir":null}"#
        );
    }

    #[test]
    fn draft_card_round_trip_and_final_states() {
        let card = DraftCard {
            id: "d-1".into(),
            group_id: "g-1".into(),
            bot_id: "b-1".into(),
            bot_name: "Ada".into(),
            content: DraftContent {
                channel: DraftChannel::Email,
                recipients: vec!["team@example.com".into()],
                subject: None,
                body: "hello".into(),
            },
            status: DraftStatus::Pending,
            revision: 1,
            owner_user_id: None,
            owner_name: None,
            created_at: "2026-12-29T02:00:00Z".into(),
            updated_at: "2026-12-29T02:00:00Z".into(),
            finalized_at: None,
        };
        let json = serde_json::to_string(&card).unwrap();
        assert!(json.contains(r#""botId":"b-1""#));
        assert!(json.contains(r#""channel":"email""#));
        assert!(json.contains(r#""status":"pending""#));
        assert!(!json.contains("finalizedAt"));
        let back: DraftCard = serde_json::from_str(&json).unwrap();
        assert_eq!(back, card);

        assert!(!DraftStatus::Pending.is_final());
        assert!(DraftStatus::Sent.is_final());
        assert!(DraftStatus::Discarded.is_final());
        assert_eq!(
            serde_json::to_string(&DraftChannel::Webhook).unwrap(),
            r#""webhook""#
        );
    }

    #[test]
    fn patch_draft_requires_revision_and_send_revision_is_optional() {
        assert!(serde_json::from_str::<PatchDraft>(r#"{"body":"x"}"#).is_err());
        let p: PatchDraft = serde_json::from_str(r#"{"revision":2,"subject":null}"#).unwrap();
        assert_eq!(p.revision, 2);
        assert_eq!(p.subject, Some(None));
        assert_eq!(p.body, None);

        let s: SendDraftBody = serde_json::from_str("{}").unwrap();
        assert_eq!(s.revision, None);
        let s: SendDraftBody = serde_json::from_str(r#"{"revision":3}"#).unwrap();
        assert_eq!(s.revision, Some(3));
    }

    #[test]
    fn runtime_defaults_to_group_shared() {
        assert_eq!(RuntimeIsolation::default(), RuntimeIsolation::GroupShared);
        let r: BroRuntime =
            serde_json::from_str(r#"{"botId":"b-1","isolation":"per_bot"}"#).unwrap();
        assert_eq!(r.isolation, RuntimeIsolation::PerBot);
        assert_eq!(
            serde_json::to_string(&PatchBroRuntime {
                isolation: RuntimeIsolation::GroupShared
            })
            .unwrap(),
            r#"{"isolation":"group_shared"}"#
        );
        assert!(serde_json::from_str::<PatchBroRuntime>("{}").is_err());
    }
}
