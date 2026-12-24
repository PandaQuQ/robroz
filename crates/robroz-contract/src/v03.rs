//! v0.3 contract additions, issues #226 to #231.
//!
//! Everything here is additive: no existing field, enum value, route or
//! status changes, and the four task states stay `queued` / `running` /
//! `blocked` / `done`. This module only fixes the wire shapes. Each one
//! lands in the host in its own implementation PR, in the order of the
//! issues; a client must not rely on one until that PR has merged.
//!
//! Enums a client reads from the host carry `#[serde(other)] Unknown`, so a
//! value added later does not fail the whole event. The host must never
//! write `Unknown`.

use serde::{Deserialize, Serialize};

use crate::{ApprovalDecision, Skill, APPROVAL_EXPIRED_REASON, SKILL_INSTRUCTION_MAX};

// ---------------------------------------------------------------------------
// #223 structured approval summary kind + subject
// ---------------------------------------------------------------------------

/// `summaryKind` on an `approval` event (#223): stable code describing the
/// card's `summary` so clients can localise the card without matching Chinese
/// prefixes. `summary` stays as before for older clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalSummaryKind {
    /// Task external-write gate (`gate_task`); `subject` is the first plain line
    /// of the prompt (absent when there is no ordinary line).
    ExternalWrite,
    /// MCP tool call gate (`gate_mcp_task`); `subject` is `<server>.<tool>`.
    McpCall,
    /// Settings auto-review allow-rule addition; `subject` is the rule text.
    RuleAdd,
    /// Settings auto-review allow-rule deletion; `subject` is the rule text.
    RuleDelete,
    /// Bro-written summary (`POST /api/approvals`); `subject` is the summary.
    Custom,
    /// A kind this client does not recognise; fall back to `summary`.
    /// The host must never emit this variant.
    #[serde(other)]
    Unknown,
}

impl ApprovalSummaryKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::ExternalWrite => "external_write",
            Self::McpCall => "mcp_call",
            Self::RuleAdd => "rule_add",
            Self::RuleDelete => "rule_delete",
            Self::Custom => "custom",
            Self::Unknown => "unknown",
        }
    }

    pub fn parse(text: &str) -> Option<Self> {
        match text {
            "external_write" => Some(Self::ExternalWrite),
            "mcp_call" => Some(Self::McpCall),
            "rule_add" => Some(Self::RuleAdd),
            "rule_delete" => Some(Self::RuleDelete),
            "custom" => Some(Self::Custom),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// #226 expired approval cards
// ---------------------------------------------------------------------------

/// `status` on an `approval` event: the card's state in one word.
///
/// `expired` cards keep `decision: "denied"` and
/// `reason: `[`APPROVAL_EXPIRED_REASON`], so a client that does not know
/// `status` shows the same card as before.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalStatus {
    /// Unanswered and not expired.
    Pending,
    Approved,
    Denied,
    /// Closed by the host without an answer, see [`ApprovalExpireCause`].
    Expired,
    /// A status this client does not recognise. Show a neutral card. The
    /// host must never emit this variant.
    #[serde(other)]
    Unknown,
}

impl ApprovalStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Expired => "expired",
            Self::Unknown => "unknown",
        }
    }

    /// The status of a card from the fields every host has always written,
    /// for a card with no `status` (an older host). A denial whose `reason`
    /// is [`APPROVAL_EXPIRED_REASON`] is `expired`.
    pub fn derive(decision: Option<ApprovalDecision>, reason: Option<&str>) -> Self {
        match decision {
            None => Self::Pending,
            Some(ApprovalDecision::Approved) => Self::Approved,
            Some(ApprovalDecision::Denied) if reason == Some(APPROVAL_EXPIRED_REASON) => {
                Self::Expired
            }
            Some(ApprovalDecision::Denied) => Self::Denied,
        }
    }
}

/// `expireCause` on an expired `approval` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalExpireCause {
    /// `expiresAt` passed with no answer (the only cause before v0.3).
    Timeout,
    /// The conversation moved on: nothing is waiting on the card any more
    /// (the task it gated ended, or the group went on without it). A card
    /// that a routine or an open group conversation still waits on is never
    /// closed this way.
    Superseded,
    #[serde(other)]
    Unknown,
}

// ---------------------------------------------------------------------------
// #227 queued messages
// ---------------------------------------------------------------------------

/// `state` on a `queue` event. Not a task state: the four task states are
/// unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum QueuedMessageState {
    /// Waiting for the bro to be free.
    Queued,
    /// Handed to the bro: it started a task or joined an open one.
    Dequeued,
    /// Withdrawn by the sender, or its bro left the group, before it went.
    /// Both cases use this state; there is no separate one.
    Removed,
    #[serde(other)]
    Unknown,
}

// ---------------------------------------------------------------------------
// #228 hand-offs
// ---------------------------------------------------------------------------

/// Who passed the work on, on a `handoff` event.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HandoffVia {
    /// The Router (see `docs/design/multi-agent.md`). No `fromBotId`.
    Router,
    /// One bro asked another, with `@name` in its reply.
    Bro,
    #[serde(other)]
    Unknown,
}

/// What a [`HandoffEntry`] is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum HandoffRole {
    /// What the sender asked the receiving bro to do.
    Instruction,
    /// A progress line from the receiving bro.
    Progress,
    /// The receiving bro's reply.
    Reply,
    #[serde(other)]
    Unknown,
}

/// Longest [`HandoffEntry::body`], in characters. The host cuts longer text.
pub const HANDOFF_ENTRY_BODY_MAX: usize = 4000;

/// One line of a hand-off conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoffEntry {
    /// 1-based, increasing, with no gaps inside one hand-off.
    pub seq: u32,
    pub role: HandoffRole,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_name: Option<String>,
    pub body: String,
    pub created_at: String,
}

/// `GET /api/groups/{id}/handoffs/{handoffId}/transcript?since={seq}`.
/// `since` is optional and returns only entries with a larger `seq`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HandoffTranscript {
    pub handoff_id: String,
    pub entries: Vec<HandoffEntry>,
}

// ---------------------------------------------------------------------------
// #229 /compact and /context
// ---------------------------------------------------------------------------

/// A line the client treats as a command instead of sending it. The host's
/// `POST /api/groups/{id}/say` is unchanged: a body of `/compact` sent there is
/// still an ordinary message, so the client must not send it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashCommand {
    Compact,
    Context,
}

impl SlashCommand {
    /// `Some` only for exactly `/compact` or `/context` after trimming,
    /// lower case, with no argument.
    pub fn parse(line: &str) -> Option<Self> {
        match line.trim() {
            "/compact" => Some(Self::Compact),
            "/context" => Some(Self::Context),
            _ => None,
        }
    }
}

/// Why a compact did nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactSkipped {
    /// The bro has no conversation history here.
    Empty,
    /// Compacting would not make the context smaller.
    AlreadyCompact,
    #[serde(other)]
    Unknown,
}

/// `POST /api/groups/{id}/bros/{botId}/compact` reply. No message, task or
/// card is created.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompactResult {
    pub group_id: String,
    pub bot_id: String,
    pub compacted: bool,
    pub tokens_before: u64,
    pub tokens_after: u64,
    /// True when the counts are the host's own estimate, not a model count.
    pub estimated: bool,
    /// Why nothing changed. Present only when `compacted` is false.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<CompactSkipped>,
    /// RFC 3339. Present only when `compacted` is true.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compacted_at: Option<String>,
}

/// What a [`ContextPart`] holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextPartKind {
    System,
    Memory,
    Skill,
    History,
    /// What an earlier compact left in place of the history.
    Summary,
    ToolResult,
    #[serde(other)]
    Unknown,
}

/// One slice of a bro's context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextPart {
    pub kind: ContextPartKind,
    /// A name for the slice, for example a skill slug. Never the content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub tokens: u64,
}

/// `GET /api/groups/{id}/bros/{botId}/context` reply. It lists sizes and
/// names only, never the text, so it is safe to show to anyone who can read
/// the group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ContextReport {
    pub group_id: String,
    pub bot_id: String,
    pub used_tokens: u64,
    /// The model's context size when the host knows it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub window_tokens: Option<u64>,
    pub estimated: bool,
    pub parts: Vec<ContextPart>,
    pub updated_at: String,
}

// ---------------------------------------------------------------------------
// #230 token usage
// ---------------------------------------------------------------------------

/// Size of the time bucket in a [`UsageReport`]. UTC; a week starts on Monday.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageBucket {
    Day,
    Week,
    Month,
}

/// What a [`UsageReport`] splits each bucket by.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum UsageGroupBy {
    Bro,
    Model,
}

impl UsageGroupBy {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Bro => "bro",
            Self::Model => "model",
        }
    }

    /// The `groupBy` query value: `bro`, `model`, or both as a comma list.
    /// `None` for an empty list, an unknown name (including `user`) or a
    /// repeated name.
    pub fn parse_list(raw: &str) -> Option<Vec<Self>> {
        let mut out: Vec<Self> = Vec::new();
        for part in raw.split(',') {
            let one = [Self::Bro, Self::Model]
                .into_iter()
                .find(|g| g.as_str() == part.trim())?;
            if out.contains(&one) {
                return None;
            }
            out.push(one);
        }
        Some(out)
    }
}

/// Query of `GET /api/usage` and `GET /api/usage/csv`.
///
/// There is no user filter: every caller, an admin included, gets only
/// their own usage (multi-user isolation), so a `userId` parameter does not
/// exist.
///
/// `from` and `to` are UTC dates (`YYYY-MM-DD`), both inclusive, at most
/// [`USAGE_RANGE_MAX_DAYS`] apart. `bucket` defaults to `day`, `groupBy`
/// to none (one row per bucket).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageQuery {
    pub from: String,
    pub to: String,
    #[serde(default)]
    pub bucket: Option<UsageBucket>,
    /// Comma list, see [`UsageGroupBy::parse_list`].
    #[serde(default)]
    pub group_by: Option<String>,
    #[serde(default)]
    pub bot_id: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
}

/// Longest `from`..`to` range, in days.
pub const USAGE_RANGE_MAX_DAYS: u32 = 366;

/// One row: a bucket, split by the requested dimensions. A dimension that
/// was not requested is absent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageRow {
    /// First day of the bucket, `YYYY-MM-DD`, UTC.
    pub period_start: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    /// Model calls in this row.
    pub calls: u64,
    /// True when at least one call had no count from the model and the
    /// host estimated it.
    pub estimated: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageTotals {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub total_tokens: u64,
    pub calls: u64,
}

/// `GET /api/usage` reply. Rows are ordered by `periodStart`, then by the
/// dimensions in `groupBy` order. It holds only the caller's own usage.
/// A bro that no longer exists keeps its id and last known name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UsageReport {
    pub from: String,
    pub to: String,
    pub bucket: UsageBucket,
    pub group_by: Vec<UsageGroupBy>,
    pub rows: Vec<UsageRow>,
    pub totals: UsageTotals,
}

/// First line of every usage CSV. The columns are fixed whatever `groupBy`
/// is; a dimension that was not requested is an empty cell.
pub const USAGE_CSV_HEADER: &str = "period_start,bot_id,bot_name,model,\
input_tokens,output_tokens,total_tokens,calls,estimated";

fn csv_cell(out: &mut String, raw: &str) {
    // A cell that starts like a formula is prefixed so a spreadsheet shows
    // it as text instead of running it.
    let guarded = matches!(
        raw.chars().next(),
        Some('=' | '+' | '-' | '@' | '\t' | '\r')
    );
    let needs_quotes = guarded || raw.contains([',', '"', '\n', '\r']);
    if !needs_quotes {
        out.push_str(raw);
        return;
    }
    out.push('"');
    if guarded {
        out.push('\'');
    }
    out.push_str(&raw.replace('"', "\"\""));
    out.push('"');
}

impl UsageReport {
    /// The body of `GET /api/usage/csv`: [`USAGE_CSV_HEADER`], then one line
    /// per row, `\n` line ends, RFC 4180 quoting.
    pub fn to_csv(&self) -> String {
        let mut out = String::from(USAGE_CSV_HEADER);
        out.push('\n');
        for row in &self.rows {
            csv_cell(&mut out, &row.period_start);
            for text in [&row.bot_id, &row.bot_name, &row.model] {
                out.push(',');
                csv_cell(&mut out, text.as_deref().unwrap_or(""));
            }
            out.push_str(&format!(
                ",{},{},{},{},{}\n",
                row.input_tokens, row.output_tokens, row.total_tokens, row.calls, row.estimated
            ));
        }
        out
    }
}

// ---------------------------------------------------------------------------
// #231 skills from recorded steps
// ---------------------------------------------------------------------------

/// What a [`RecordedStep`] did.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RecordedStepKind {
    /// A tool call, for example an MCP tool (`tool` is `server/tool`).
    Tool,
    /// A command that changed something. Read-only commands are not recorded.
    Command,
    /// A file written in the group folder.
    FileWrite,
    /// A page opened.
    PageOpen,
    #[serde(other)]
    Unknown,
}

/// At most this many steps are kept for one task; later ones are dropped and
/// [`TaskSteps::truncated`] is true.
pub const RECORDED_STEPS_PER_TASK_MAX: usize = 200;
/// Longest [`RecordedStep::title`], in characters.
pub const STEP_TITLE_MAX: usize = 120;
/// Longest [`RecordedStep::detail`], in characters.
pub const STEP_DETAIL_MAX: usize = 500;

/// One thing the bro really did while running a task.
///
/// `title` and `detail` never hold a secret: the host drops environment
/// values, tokens and header values before it stores a step, and keeps only
/// the command line, the path or the address.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RecordedStep {
    /// 1-based, increasing, with no gaps inside one task.
    pub seq: u32,
    pub kind: RecordedStepKind,
    pub title: String,
    /// The command line, the path or the address.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// `server/tool` for an MCP call.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// False when the step failed.
    pub ok: bool,
    pub at: String,
}

/// `GET /api/tasks/{id}/steps` reply.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSteps {
    pub task_id: String,
    pub bot_id: String,
    pub steps: Vec<RecordedStep>,
    pub truncated: bool,
}

/// `POST /api/tasks/{id}/skill` body. The reply is 201 [`Skill`], `kept` at
/// once like `POST /api/skills`, with `sourceTaskId` and `steps` set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SaveSkillFromSteps {
    pub slug: String,
    pub title: String,
    /// Same as `CreateSkill.scope`; defaults to the bro that ran the task.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    /// Which steps to keep, by `seq`. Absent means every successful step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seqs: Option<Vec<u32>>,
    /// A line the person adds in front of the steps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

impl Skill {
    /// The `instruction` for a skill saved from steps: the optional note,
    /// then one numbered line per step. Cut at a line end so it fits
    /// [`SKILL_INSTRUCTION_MAX`]. The skill stays plain text for the model.
    pub fn instruction_from_steps(note: Option<&str>, steps: &[RecordedStep]) -> String {
        let mut out = String::new();
        if let Some(note) = note.map(str::trim).filter(|n| !n.is_empty()) {
            out.push_str(note);
            out.push('\n');
        }
        for (i, step) in steps.iter().enumerate() {
            let line = match step.detail.as_deref().filter(|d| !d.is_empty()) {
                Some(detail) => format!("{}. {}: {}\n", i + 1, step.title, detail),
                None => format!("{}. {}\n", i + 1, step.title),
            };
            if out.chars().count() + line.chars().count() > SKILL_INSTRUCTION_MAX {
                break;
            }
            out.push_str(&line);
        }
        out.trim_end().chars().take(SKILL_INSTRUCTION_MAX).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Event, MemorySource, MemoryStatus, Said, TaskState};
    use serde_json::json;

    fn event(value: serde_json::Value) -> Event {
        serde_json::from_value(value).unwrap()
    }

    fn round_trip(value: serde_json::Value) -> Event {
        let parsed = event(value.clone());
        assert_eq!(serde_json::to_value(&parsed).unwrap(), value);
        parsed
    }

    // ---- #226

    /// A v0.2 expired card, exactly as a v0.2 host writes it.
    fn old_expired_card() -> serde_json::Value {
        json!({
            "type": "approval", "id": "a1", "botId": "b", "botName": "B",
            "action": "send", "summary": "发邮件", "path": null,
            "decision": "denied", "createdAt": "2026-11-20T08:30:00.000Z",
            "answeredAt": "2026-11-21T08:30:00.000Z", "answeredBy": null,
            "reason": APPROVAL_EXPIRED_REASON, "reasonCode": "expired",
            "expiresAt": "2026-11-21T08:30:00.000Z"
        })
    }

    #[test]
    fn old_expired_approval_parses_and_stays_unchanged() {
        let card = round_trip(old_expired_card());
        let Event::Approval {
            status,
            expired_at,
            expire_cause,
            decision,
            reason,
            ..
        } = card
        else {
            panic!("not an approval")
        };
        assert_eq!((status, expired_at, expire_cause), (None, None, None));
        assert_eq!(
            ApprovalStatus::derive(decision, reason.as_deref()),
            ApprovalStatus::Expired
        );
    }

    #[test]
    fn new_expired_approval_keeps_the_old_fields_and_adds_three() {
        let mut card = old_expired_card();
        card["status"] = json!("expired");
        card["expiredAt"] = json!("2026-11-20T09:00:00.000Z");
        card["expireCause"] = json!("superseded");
        let Event::Approval {
            status,
            expire_cause,
            decision,
            reason,
            ..
        } = round_trip(card)
        else {
            panic!("not an approval")
        };
        assert_eq!(status, Some(ApprovalStatus::Expired));
        assert_eq!(expire_cause, Some(ApprovalExpireCause::Superseded));
        assert_eq!(decision, Some(ApprovalDecision::Denied));
        assert_eq!(reason.as_deref(), Some(APPROVAL_EXPIRED_REASON));
    }

    #[test]
    fn approval_status_derives_from_old_fields() {
        use ApprovalDecision::{Approved, Denied};
        assert_eq!(ApprovalStatus::derive(None, None), ApprovalStatus::Pending);
        assert_eq!(
            ApprovalStatus::derive(Some(Approved), Some("符合放行规则")),
            ApprovalStatus::Approved
        );
        assert_eq!(
            ApprovalStatus::derive(Some(Denied), None),
            ApprovalStatus::Denied
        );
        assert_eq!(
            ApprovalStatus::derive(Some(Denied), Some(APPROVAL_EXPIRED_REASON)),
            ApprovalStatus::Expired
        );
    }

    #[test]
    fn approval_status_and_cause_wire_names() {
        for (value, name) in [
            (ApprovalStatus::Pending, "pending"),
            (ApprovalStatus::Approved, "approved"),
            (ApprovalStatus::Denied, "denied"),
            (ApprovalStatus::Expired, "expired"),
        ] {
            assert_eq!(serde_json::to_value(value).unwrap(), json!(name));
            assert_eq!(value.as_str(), name);
        }
        assert_eq!(
            serde_json::to_value(ApprovalExpireCause::Timeout).unwrap(),
            json!("timeout")
        );
        let later: ApprovalStatus = serde_json::from_value(json!("withdrawn")).unwrap();
        assert_eq!(later, ApprovalStatus::Unknown);
        let later: ApprovalExpireCause = serde_json::from_value(json!("group_gone")).unwrap();
        assert_eq!(later, ApprovalExpireCause::Unknown);
    }

    // ---- #227

    #[test]
    fn queue_event_round_trips() {
        let queued = round_trip(json!({
            "type": "queue", "id": "queue:m7", "botId": "bot-ada", "botName": "Ada",
            "messageId": "m7", "state": "queued", "position": 2,
            "createdAt": "2026-12-07T10:00:00.000Z", "updatedAt": "2026-12-07T10:00:00.000Z"
        }));
        assert!(matches!(
            queued,
            Event::Queue {
                state: QueuedMessageState::Queued,
                position: Some(2),
                task_id: None,
                resolved_at: None,
                ..
            }
        ));
        round_trip(json!({
            "type": "queue", "id": "queue:m7", "botId": "bot-ada", "botName": "Ada",
            "messageId": "m7", "state": "dequeued", "taskId": "t9",
            "createdAt": "2026-12-07T10:00:00.000Z", "updatedAt": "2026-12-07T10:05:00.000Z",
            "resolvedAt": "2026-12-07T10:05:00.000Z"
        }));
        round_trip(json!({
            "type": "queue", "id": "queue:m8", "botId": "bot-ada", "botName": "Ada",
            "messageId": "m8", "state": "removed",
            "createdAt": "2026-12-07T10:00:00.000Z", "updatedAt": "2026-12-07T10:01:00.000Z",
            "resolvedAt": "2026-12-07T10:01:00.000Z"
        }));
    }

    #[test]
    fn said_without_queue_id_is_unchanged() {
        let old = json!({
            "message": {"id": "m1", "kind": "text", "body": "hi", "createdAt": "2026-12-07T10:00:00.000Z"},
            "task": null
        });
        let said: Said = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(said.queue_id, None);
        assert_eq!(serde_json::to_value(&said).unwrap(), old);
        let queued: Said = serde_json::from_value(json!({
            "message": {"id": "m1", "kind": "text", "body": "hi", "createdAt": "2026-12-07T10:00:00.000Z"},
            "task": null, "queueId": "queue:m1"
        }))
        .unwrap();
        assert_eq!(queued.queue_id.as_deref(), Some("queue:m1"));
    }

    // ---- #228

    #[test]
    fn handoff_event_round_trips() {
        let routed = round_trip(json!({
            "type": "handoff", "id": "handoff:t2", "via": "router",
            "toBotId": "bot-bo", "toBotName": "Bo", "taskId": "t2",
            "state": "running", "entryCount": 3,
            "createdAt": "2026-12-07T10:00:00.000Z", "updatedAt": "2026-12-07T10:02:00.000Z"
        }));
        assert!(matches!(
            routed,
            Event::Handoff {
                via: HandoffVia::Router,
                from_bot_id: None,
                state: TaskState::Running,
                ..
            }
        ));
        round_trip(json!({
            "type": "handoff", "id": "handoff:t3", "via": "bro",
            "fromBotId": "bot-ada", "fromBotName": "Ada",
            "toBotId": "bot-bo", "toBotName": "Bo", "taskId": "t3",
            "parentTaskId": "t1", "brief": "check the deploy logs",
            "state": "done", "entryCount": 5,
            "createdAt": "2026-12-07T10:00:00.000Z", "updatedAt": "2026-12-07T10:09:00.000Z"
        }));
    }

    #[test]
    fn handoff_state_is_only_a_task_state() {
        let bad = json!({
            "type": "handoff", "id": "handoff:t2", "via": "router",
            "toBotId": "b", "toBotName": "B", "taskId": "t2",
            "state": "expired", "entryCount": 0,
            "createdAt": "x", "updatedAt": "x"
        });
        assert!(serde_json::from_value::<Event>(bad).is_err());
    }

    #[test]
    fn handoff_transcript_round_trips() {
        let value = json!({
            "handoffId": "handoff:t3",
            "entries": [
                {"seq": 1, "role": "instruction", "botId": "bot-ada", "botName": "Ada",
                 "body": "check the logs", "createdAt": "2026-12-07T10:00:00.000Z"},
                {"seq": 2, "role": "reply", "body": "all clear", "createdAt": "2026-12-07T10:01:00.000Z"}
            ]
        });
        let parsed: HandoffTranscript = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(parsed.entries[1].bot_id, None);
        assert_eq!(serde_json::to_value(&parsed).unwrap(), value);
        let later: HandoffRole = serde_json::from_value(json!("thought")).unwrap();
        assert_eq!(later, HandoffRole::Unknown);
    }

    // ---- #229

    #[test]
    fn slash_commands_are_exact() {
        assert_eq!(SlashCommand::parse("/compact"), Some(SlashCommand::Compact));
        assert_eq!(
            SlashCommand::parse("  /context \n"),
            Some(SlashCommand::Context)
        );
        for not in [
            "/Compact",
            "/compact now",
            "compact",
            "@ada /compact",
            "//context",
            "",
        ] {
            assert_eq!(SlashCommand::parse(not), None, "{not:?}");
        }
    }

    #[test]
    fn compact_and_context_replies_round_trip() {
        let done = json!({
            "groupId": "g1", "botId": "bot-ada", "compacted": true,
            "tokensBefore": 52000, "tokensAfter": 6100, "estimated": true,
            "compactedAt": "2026-12-07T10:00:00.000Z"
        });
        let parsed: CompactResult = serde_json::from_value(done.clone()).unwrap();
        assert_eq!(serde_json::to_value(&parsed).unwrap(), done);
        let skipped = json!({
            "groupId": "g1", "botId": "bot-ada", "compacted": false,
            "tokensBefore": 300, "tokensAfter": 300, "estimated": true,
            "skipped": "already_compact"
        });
        let parsed: CompactResult = serde_json::from_value(skipped.clone()).unwrap();
        assert_eq!(parsed.skipped, Some(CompactSkipped::AlreadyCompact));
        assert_eq!(serde_json::to_value(&parsed).unwrap(), skipped);

        let report = json!({
            "groupId": "g1", "botId": "bot-ada", "usedTokens": 9100,
            "windowTokens": 128000, "estimated": false,
            "parts": [
                {"kind": "system", "tokens": 900},
                {"kind": "skill", "label": "deploy-check", "tokens": 400},
                {"kind": "history", "tokens": 7800}
            ],
            "updatedAt": "2026-12-07T10:00:00.000Z"
        });
        let parsed: ContextReport = serde_json::from_value(report.clone()).unwrap();
        assert_eq!(parsed.parts[1].kind, ContextPartKind::Skill);
        assert_eq!(serde_json::to_value(&parsed).unwrap(), report);
        let later: ContextPartKind = serde_json::from_value(json!("image")).unwrap();
        assert_eq!(later, ContextPartKind::Unknown);
    }

    // ---- #230

    fn sample_report() -> UsageReport {
        UsageReport {
            from: "2026-12-01".into(),
            to: "2026-12-07".into(),
            bucket: UsageBucket::Day,
            group_by: vec![UsageGroupBy::Bro, UsageGroupBy::Model],
            rows: vec![UsageRow {
                period_start: "2026-12-01".into(),
                bot_id: Some("bot-ada".into()),
                bot_name: Some("Ada".into()),
                model: Some("gpt-x".into()),
                input_tokens: 1200,
                output_tokens: 300,
                total_tokens: 1500,
                calls: 4,
                estimated: false,
            }],
            totals: UsageTotals {
                input_tokens: 1200,
                output_tokens: 300,
                total_tokens: 1500,
                calls: 4,
            },
        }
    }

    #[test]
    fn usage_report_round_trips() {
        let value = json!({
            "from": "2026-12-01", "to": "2026-12-07", "bucket": "day",
            "groupBy": ["bro", "model"],
            "rows": [{
                "periodStart": "2026-12-01", "botId": "bot-ada", "botName": "Ada",
                "model": "gpt-x", "inputTokens": 1200, "outputTokens": 300,
                "totalTokens": 1500, "calls": 4, "estimated": false
            }],
            "totals": {"inputTokens": 1200, "outputTokens": 300, "totalTokens": 1500, "calls": 4}
        });
        let parsed: UsageReport = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(parsed, sample_report());
        assert_eq!(serde_json::to_value(&parsed).unwrap(), value);
    }

    #[test]
    fn usage_query_defaults_and_group_by_list() {
        let q: UsageQuery =
            serde_json::from_value(json!({"from": "2026-12-01", "to": "2026-12-07"})).unwrap();
        assert_eq!(q.bucket, None);
        assert_eq!(q.group_by, None);
        let q: UsageQuery = serde_json::from_value(
            json!({"from": "a", "to": "b", "bucket": "week", "groupBy": "bro,model"}),
        )
        .unwrap();
        // There is no user filter: a `userId` key is an unknown field and is ignored.
        let ignored: UsageQuery =
            serde_json::from_value(json!({"from": "a", "to": "b", "userId": "someone-else"}))
                .unwrap();
        assert_eq!(
            serde_json::to_value(&ignored).unwrap(),
            json!({"from": "a", "to": "b", "bucket": null, "groupBy": null, "botId": null, "model": null})
        );
        assert_eq!(q.bucket, Some(UsageBucket::Week));
        assert_eq!(
            UsageGroupBy::parse_list("bro, model"),
            Some(vec![UsageGroupBy::Bro, UsageGroupBy::Model])
        );
        for bad in ["", "bro,bro", "bro,", "team", "user", "bro,user"] {
            assert_eq!(UsageGroupBy::parse_list(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn usage_csv_has_fixed_columns_and_safe_cells() {
        let mut report = sample_report();
        let csv = report.to_csv();
        let mut lines = csv.lines();
        assert_eq!(lines.next(), Some(USAGE_CSV_HEADER));
        assert_eq!(
            lines.next(),
            Some("2026-12-01,bot-ada,Ada,gpt-x,1200,300,1500,4,false")
        );
        assert_eq!(lines.next(), None);
        assert_eq!(USAGE_CSV_HEADER.split(',').count(), 9);

        report.rows[0].bot_name = Some("=HYPERLINK(\"x\")".into());
        report.rows[0].model = Some("Lee, \"Sam\"".into());
        let line = report.to_csv().lines().nth(1).unwrap().to_string();
        assert!(line.contains(",\"'=HYPERLINK(\"\"x\"\")\","), "{line}");
        assert!(line.contains(",\"Lee, \"\"Sam\"\"\","), "{line}");
        assert_eq!(
            UsageReport {
                rows: vec![],
                ..report
            }
            .to_csv()
            .lines()
            .count(),
            1
        );
    }

    // ---- #231

    fn steps() -> Vec<RecordedStep> {
        vec![
            RecordedStep {
                seq: 1,
                kind: RecordedStepKind::PageOpen,
                title: "Open the dashboard".into(),
                detail: Some("https://example.com/dash".into()),
                tool: None,
                ok: true,
                at: "2026-12-07T10:00:00.000Z".into(),
            },
            RecordedStep {
                seq: 2,
                kind: RecordedStepKind::Tool,
                title: "Export the report".into(),
                detail: None,
                tool: Some("reports/export".into()),
                ok: true,
                at: "2026-12-07T10:00:05.000Z".into(),
            },
        ]
    }

    #[test]
    fn recorded_steps_round_trip() {
        let value = json!({
            "taskId": "t1", "botId": "bot-ada", "truncated": false,
            "steps": [
                {"seq": 1, "kind": "page_open", "title": "Open the dashboard",
                 "detail": "https://example.com/dash", "ok": true, "at": "2026-12-07T10:00:00.000Z"},
                {"seq": 2, "kind": "tool", "title": "Export the report",
                 "tool": "reports/export", "ok": true, "at": "2026-12-07T10:00:05.000Z"}
            ]
        });
        let parsed: TaskSteps = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(parsed.steps, steps());
        assert_eq!(serde_json::to_value(&parsed).unwrap(), value);
        let later: RecordedStepKind = serde_json::from_value(json!("click")).unwrap();
        assert_eq!(later, RecordedStepKind::Unknown);
    }

    #[test]
    fn save_skill_request_has_optional_selection() {
        let minimal: SaveSkillFromSteps =
            serde_json::from_value(json!({"slug": "deploy-check", "title": "Deploy check"}))
                .unwrap();
        assert_eq!(
            (minimal.scope, minimal.seqs, minimal.note),
            (None, None, None)
        );
        let picked: SaveSkillFromSteps = serde_json::from_value(
            json!({"slug": "s", "title": "T", "seqs": [1, 3], "note": "Run weekly"}),
        )
        .unwrap();
        assert_eq!(picked.seqs, Some(vec![1, 3]));
    }

    #[test]
    fn old_skill_json_parses_and_stays_unchanged() {
        let old = json!({
            "id": "s1", "scope": "user", "slug": "x", "title": "X", "instruction": "do x",
            "source": "user", "status": "kept",
            "createdAt": "2026-11-20T08:30:00.000Z", "updatedAt": "2026-11-20T08:30:00.000Z"
        });
        let skill: Skill = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(
            (skill.source_task_id.clone(), skill.steps.clone()),
            (None, None)
        );
        assert_eq!(serde_json::to_value(&skill).unwrap(), old);
        assert_eq!(skill.source, MemorySource::User);
        assert_eq!(skill.status, MemoryStatus::Kept);

        let mut saved = old;
        saved["sourceTaskId"] = json!("t1");
        saved["steps"] = serde_json::to_value(steps()).unwrap();
        let skill: Skill = serde_json::from_value(saved.clone()).unwrap();
        assert_eq!(skill.steps, Some(steps()));
        assert_eq!(serde_json::to_value(&skill).unwrap(), saved);
    }

    #[test]
    fn old_memory_json_parses_and_stays_unchanged() {
        let old = json!({
            "id": "m1", "scope": "bot:ada", "kind": "habit", "text": "周报用中文",
            "source": "bot", "status": "kept",
            "createdAt": "2026-11-20T08:30:00.000Z", "updatedAt": "2026-11-20T08:30:00.000Z"
        });
        let memory: crate::Memory = serde_json::from_value(old.clone()).unwrap();
        assert_eq!(memory.source_task_id, None);
        assert_eq!(
            serde_json::to_value(&memory).unwrap(),
            old,
            "None is not serialized"
        );

        let mut proposed = old;
        proposed["sourceTaskId"] = json!("t1");
        let memory: crate::Memory = serde_json::from_value(proposed.clone()).unwrap();
        assert_eq!(memory.source_task_id.as_deref(), Some("t1"));
        assert_eq!(serde_json::to_value(&memory).unwrap(), proposed);
    }

    #[test]
    fn unknown_memory_scope_parses_and_round_trips() {
        use crate::MemoryScope;
        // A scope from a later host (or a typo) is kept as it came, never an
        // error, and written back unchanged.
        for raw in ["group:g1", "team", "Shared", " user ", "bot:", ""] {
            let scope: MemoryScope = serde_json::from_value(json!(raw)).unwrap();
            assert_eq!(scope, MemoryScope::Other(raw.to_string()), "{raw:?}");
            assert_eq!(serde_json::to_value(&scope).unwrap(), json!(raw));
            assert_eq!(MemoryScope::from_wire(raw).to_string(), raw);
        }
        for (raw, known) in [
            ("user", MemoryScope::User),
            ("shared", MemoryScope::Shared),
            ("bot:ada", MemoryScope::for_bot("ada")),
        ] {
            let scope: MemoryScope = serde_json::from_value(json!(raw)).unwrap();
            assert_eq!(scope, known);
            assert_eq!(serde_json::to_value(&scope).unwrap(), json!(raw));
        }

        // A whole memory with an unknown scope parses and re-serialises
        // unchanged; its scope reads as Other.
        for raw in ["group:g1", "shared"] {
            let wire = json!({
                "id": "m1", "scope": raw, "kind": "habit", "text": "周报用中文",
                "source": "user", "status": "kept",
                "createdAt": "2026-12-12T08:30:00.000Z", "updatedAt": "2026-12-12T08:30:00.000Z"
            });
            let memory: crate::Memory = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(memory.scope_kind().to_string(), raw);
            assert_eq!(serde_json::to_value(&memory).unwrap(), wire);
            let list: crate::Memories =
                serde_json::from_value(json!({ "memories": [wire.clone()] })).unwrap();
            assert_eq!(
                serde_json::to_value(&list).unwrap(),
                json!({ "memories": [wire] })
            );
        }
        assert_eq!(
            MemoryScope::from_wire("group:g1"),
            MemoryScope::Other("group:g1".into())
        );
        assert_eq!(MemoryScope::parse("group:g1"), None, "writes stay strict");
    }

    #[test]
    fn instruction_from_steps_is_numbered_and_bounded() {
        let text = Skill::instruction_from_steps(Some(" Run weekly "), &steps());
        assert_eq!(
            text,
            "Run weekly\n1. Open the dashboard: https://example.com/dash\n2. Export the report"
        );
        assert_eq!(Skill::instruction_from_steps(None, &[]), "");

        let long: Vec<RecordedStep> = (1..=400)
            .map(|seq| RecordedStep {
                seq,
                kind: RecordedStepKind::Command,
                title: "x".repeat(100),
                detail: None,
                tool: None,
                ok: true,
                at: "t".into(),
            })
            .collect();
        let text = Skill::instruction_from_steps(None, &long);
        assert!(text.chars().count() <= SKILL_INSTRUCTION_MAX);
        assert!(
            text.lines().all(|l| l.ends_with(&"x".repeat(100))),
            "cut at a line end"
        );
        let huge = "n".repeat(SKILL_INSTRUCTION_MAX + 50);
        assert_eq!(
            Skill::instruction_from_steps(Some(&huge), &steps())
                .chars()
                .count(),
            SKILL_INSTRUCTION_MAX
        );
    }

    // ---- frozen things stay frozen

    #[test]
    fn task_states_are_still_the_four() {
        for (state, name) in [
            (TaskState::Queued, "queued"),
            (TaskState::Running, "running"),
            (TaskState::Blocked, "blocked"),
            (TaskState::Done, "done"),
        ] {
            assert_eq!(serde_json::to_value(state).unwrap(), json!(name));
        }
        assert_eq!(TaskState::parse("expired"), None);
        assert_eq!(TaskState::parse("queue"), None);
    }

    #[test]
    fn say_append_marker_is_optional() {
        use crate::Say;
        let old: Say = serde_json::from_value(json!({"body": "hello"})).unwrap();
        assert_eq!(old.append_to_task_id, None);
        assert_eq!(
            serde_json::to_value(&old).unwrap(),
            json!({"body": "hello"}),
            "old body stays unchanged"
        );
        let append: Say =
            serde_json::from_value(json!({"body": "and check the logs", "appendToTaskId": "t1"}))
                .unwrap();
        assert_eq!(append.append_to_task_id.as_deref(), Some("t1"));
    }

    #[test]
    fn approval_summary_kind_round_trips_and_tolerates_unknown() {
        for (kind, wire) in [
            (ApprovalSummaryKind::ExternalWrite, "external_write"),
            (ApprovalSummaryKind::McpCall, "mcp_call"),
            (ApprovalSummaryKind::RuleAdd, "rule_add"),
            (ApprovalSummaryKind::RuleDelete, "rule_delete"),
            (ApprovalSummaryKind::Custom, "custom"),
        ] {
            let json = serde_json::to_string(&kind).unwrap();
            assert_eq!(json, format!("\"{wire}\""));
            let back: ApprovalSummaryKind = serde_json::from_str(&json).unwrap();
            assert_eq!(back, kind);
            assert_eq!(ApprovalSummaryKind::parse(wire), Some(kind));
            assert_eq!(kind.as_str(), wire);
        }
        let unknown: ApprovalSummaryKind = serde_json::from_str("\"future_kind\"").unwrap();
        assert_eq!(unknown, ApprovalSummaryKind::Unknown);
        assert_eq!(ApprovalSummaryKind::parse("future_kind"), None);
    }
}
