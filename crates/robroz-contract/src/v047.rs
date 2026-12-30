//! Wave 4 (`contract-v0.4.7`) additive contract types:
//! - P3-1: routine run history, run once now, more editable routine fields,
//!   manual rerun of an interrupted task, and editable routine proposal cards.
//! - P3-2: triggers (create / list / enable or disable / delete) and a signed webhook entry that
//!   no-ops during quiet hours.
//!
//! Nothing here changes an existing type: [`crate::Schedule`],
//! [`crate::ScheduleEntry`], [`crate::UpdateSchedule`], the
//! `POST /api/schedules` response, `resume` semantics and the four
//! [`crate::TaskState`] values stay exactly as they are.

use serde::{Deserialize, Serialize};

use crate::{ScheduleEntry, TaskState};

// ---------------------------------------------------------------------------
// P3-1: Routine run history
// ---------------------------------------------------------------------------

/// Default page size of `GET /api/schedules/{id}/runs`.
pub const SCHEDULE_RUNS_DEFAULT_LIMIT: u32 = 50;

/// Maximum page size of `GET /api/schedules/{id}/runs`.
pub const SCHEDULE_RUNS_MAX_LIMIT: u32 = 200;

/// What started a routine run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleRunSource {
    /// The cron tick fired.
    Schedule,
    /// A person called `POST /api/schedules/{id}/run`.
    Manual,
    /// A trigger (for example a webhook) fired.
    Trigger,
}

/// Outcome of one routine run. This is a run-history value, not a task
/// state: the four [`TaskState`] values are unchanged.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ScheduleRunStatus {
    /// The task was created and has not finished.
    Started,
    /// The task finished and wrote a result.
    Succeeded,
    /// The task finished with a failure.
    Failed,
    /// No task was created (previous run still queued or running, routine
    /// paused, or a webhook during quiet hours).
    Skipped,
}

/// Why a run was skipped. Stable snake_case tokens.
pub const SCHEDULE_RUN_SKIP_PREVIOUS_RUNNING: &str = "previous_run_active";
/// Skip reason: the routine was paused when the firing was due.
pub const SCHEDULE_RUN_SKIP_PAUSED: &str = "paused";
/// Skip reason: a webhook arrived during the trigger's quiet hours.
pub const SCHEDULE_RUN_SKIP_QUIET_HOURS: &str = "quiet_hours";

/// One entry of a routine's run history.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleRun {
    pub id: String,
    pub schedule_id: String,
    /// The task this run created; `null` when the run was skipped before a
    /// task existed, or when that task was later deleted.
    pub task_id: Option<String>,
    pub source: ScheduleRunSource,
    pub status: ScheduleRunStatus,
    /// RFC 3339, same format as `createdAt` elsewhere.
    pub started_at: String,
    /// RFC 3339; `null` while the run has not finished.
    pub finished_at: Option<String>,
    /// `failureCode` of the task when `status` is `failed`; otherwise `null`.
    pub failure_code: Option<String>,
    /// Skip reason token when `status` is `skipped`; omitted otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skip_reason: Option<String>,
    /// Trigger that started the run when `source` is `trigger`; omitted otherwise.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trigger_id: Option<String>,
}

/// `GET /api/schedules/{id}/runs` response, newest `startedAt` first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ScheduleRuns {
    pub runs: Vec<ScheduleRun>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

// ---------------------------------------------------------------------------
// P3-1: Run once now
// ---------------------------------------------------------------------------

/// `POST /api/schedules/{id}/run` response (`202`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RunScheduleNowResponse {
    pub run: ScheduleRun,
    /// Same value as `run.taskId`; `null` only if no task was created.
    pub task_id: Option<String>,
}

// ---------------------------------------------------------------------------
// P3-1: More editable routine fields
// ---------------------------------------------------------------------------

/// `PATCH /api/schedules/{id}` body from `contract-v0.4.7`.
///
/// Superset of [`crate::UpdateSchedule`]: every field is optional, and the
/// old body `{"paused": bool}` decodes unchanged. Omitted fields are left
/// as they are. `paused` keeps its existing meaning, including the resume
/// rule (on resume `nextRunAt` moves to the next time after now; missed
/// firings are not made up). An empty body is `400 nothing_to_change`.
/// The response is still `ScheduleEntry`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PatchSchedule {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paused: Option<bool>,
    /// New cron expression; same rules as `POST /api/schedules`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    /// New prompt; non-empty after trim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    /// New assignee; must be a member of the routine's group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee_bot_id: Option<String>,
}

// ---------------------------------------------------------------------------
// P3-1: Manual rerun of an interrupted task
// ---------------------------------------------------------------------------

/// `POST /api/tasks/{id}/rerun` response (`202`). The same task is queued
/// again; no new task id is minted and no task state is added.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RerunTaskResponse {
    pub task_id: String,
    /// `queued` after a successful rerun.
    pub state: TaskState,
    /// How many manual reruns this task has had, including this one.
    pub rerun_count: u32,
}

/// True iff a task may be rerun by `POST /api/tasks/{id}/rerun`: it is
/// `running` and its container is gone (`containerUp == false`, the
/// "没写出结果" card). Every other case is `409 task_not_rerunnable`.
pub fn is_task_rerunnable(state: TaskState, container_up: bool) -> bool {
    state == TaskState::Running && !container_up
}

// ---------------------------------------------------------------------------
// P3-1: Editable routine proposal cards
// ---------------------------------------------------------------------------

/// Lifecycle of a routine proposal card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoutineProposalStatus {
    Pending,
    Accepted,
    Dismissed,
    /// Replaced by a newer card (`supersededByCardId`), because the proposal
    /// expired or its content changed. The old card can no longer be answered.
    Superseded,
    Expired,
}

/// The routine a proposal card proposes. Same fields and rules as
/// [`crate::CreateSchedule`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineProposalDraft {
    pub assignee_bot_id: String,
    pub cron: String,
    pub prompt: String,
}

/// `POST /api/groups/{id}/routine-proposals` body (a bro proposes a routine).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateRoutineProposal {
    pub bot_id: String,
    pub assignee_bot_id: String,
    pub cron: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_secs: Option<u64>,
}

/// Routine proposal card returned by the routine-proposal endpoints.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineProposalCard {
    pub id: String,
    pub group_id: String,
    pub bot_id: String,
    pub bot_name: String,
    pub draft: RoutineProposalDraft,
    pub status: RoutineProposalStatus,
    /// Starts at 1 and increases by 1 on every user edit and every re-issue.
    pub revision: u32,
    /// Set on a re-issued card: the card it replaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub supersedes_card_id: Option<String>,
    /// Set on a superseded card: the newer card that replaced it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by_card_id: Option<String>,
    /// Routine created when the card was accepted.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_name: Option<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

/// `GET /api/groups/{id}/routine-proposals` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RoutineProposals {
    pub proposals: Vec<RoutineProposalCard>,
}

/// `PATCH /api/routine-proposals/{id}` body: the person edits the proposed
/// routine before approving. Omitted fields keep their value; an empty body
/// is `400 nothing_to_change`. `revision` is the revision the client edited;
/// if it is not the current one the card is stale.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EditRoutineProposalBody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assignee_bot_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cron: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
}

/// `POST /api/routine-proposals/{id}/accept` body (owner-only). Optional;
/// an absent body accepts the draft as shown. `revision`, when sent, must be
/// the current revision, otherwise `409 routine_proposal_stale`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcceptRoutineProposalBody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<u32>,
}

/// `POST /api/routine-proposals/{id}/accept` response.
/// `schedule` is the same `ScheduleEntry` shape the routines list returns;
/// `POST /api/schedules` is not involved.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcceptRoutineProposalResponse {
    pub proposal: RoutineProposalCard,
    pub schedule: ScheduleEntry,
}

// ---------------------------------------------------------------------------
// P3-2: Triggers
// ---------------------------------------------------------------------------

/// What fires a trigger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TriggerKind {
    Webhook,
}

/// Daily window, in `timezone`, during which a trigger accepts events but
/// does not start a task or call a model. `start`/`end` are `HH:MM`
/// (24-hour). When `start` is later than `end` the window crosses midnight.
/// `start == end` is rejected (`400 quiet_hours_invalid`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QuietHours {
    pub start: String,
    pub end: String,
    /// IANA time zone name, for example `Europe/London`.
    pub timezone: String,
}

/// Max length of a trigger name.
pub const TRIGGER_NAME_MAX: usize = 80;

/// `POST /api/triggers` body. Only the owner of `assignee_bot_id` may create
/// the trigger; anyone else gets `403 not_bro_owner`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTrigger {
    pub group_id: String,
    pub assignee_bot_id: String,
    pub kind: TriggerKind,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Routine this trigger is aligned with, if any. Must be in the same group.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_hours: Option<QuietHours>,
}

/// A trigger as listed. Never contains the webhook secret.
///
/// `DELETE /api/triggers/{id}` (`204`) is allowed only for the owner of the
/// trigger's `assignee_bot_id`; anyone else gets `403 not_bro_owner`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Trigger {
    pub id: String,
    pub group_id: String,
    pub assignee_bot_id: String,
    pub kind: TriggerKind,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub schedule_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quiet_hours: Option<QuietHours>,
    /// `true` on creation; changed only by `PATCH /api/triggers/{id}`.
    pub enabled: bool,
    /// Path of the webhook entry, `/api/hooks/{id}`; present for `webhook`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub webhook_path: Option<String>,
    /// Last 4 characters of the webhook secret, for display only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_last4: Option<String>,
    pub created_at: String,
    /// Last time the trigger fired (including quiet-hours skips); omitted before the first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_fired_at: Option<String>,
}

/// `POST /api/triggers` response (`201`). `secret` is the webhook signing
/// secret and is returned **only here, once**; it is never returned by list
/// or any later read.
///
/// The webhook secret stored on the host must never be logged or exported;
/// the host reads it only to compute the HMAC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTriggerResponse {
    pub trigger: Trigger,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret: Option<String>,
}

/// `GET /api/triggers` response, creation order (same as the routines list).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Triggers {
    pub triggers: Vec<Trigger>,
}

/// `PATCH /api/triggers/{id}` body: enables or disables a trigger. Only
/// `{"enabled": bool}` is accepted. Only the owner of the trigger's bro may
/// call it; anyone else gets `403 not_bro_owner`. Returns `200`
/// [`Trigger`]; unknown id is `404 trigger_not_found`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PatchTrigger {
    pub enabled: bool,
}

// ---------------------------------------------------------------------------
// P3-2: Webhook entry
// ---------------------------------------------------------------------------

/// Header carrying the Unix time in seconds when the sender signed.
pub const WEBHOOK_TIMESTAMP_HEADER: &str = "X-Robroz-Timestamp";
/// Header carrying `sha256=<lowercase hex HMAC-SHA256>`.
pub const WEBHOOK_SIGNATURE_HEADER: &str = "X-Robroz-Signature";
/// Header carrying the sender's unique delivery id, used for dedupe.
pub const WEBHOOK_DELIVERY_HEADER: &str = "X-Robroz-Delivery";
/// Signature scheme prefix.
pub const WEBHOOK_SIGNATURE_PREFIX: &str = "sha256=";
/// Allowed clock skew, in seconds, between the timestamp and host time.
pub const WEBHOOK_REPLAY_WINDOW_SECS: u64 = 300;
/// Maximum webhook body size (1 MiB).
pub const WEBHOOK_BODY_MAX_BYTES: usize = 1024 * 1024;

/// Bytes the signature covers: `<timestamp>` + `.` + raw request body.
pub fn webhook_signed_payload(timestamp: &str, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(timestamp.len() + 1 + body.len());
    out.extend_from_slice(timestamp.as_bytes());
    out.push(b'.');
    out.extend_from_slice(body);
    out
}

/// Why an accepted webhook did not start a task.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WebhookSkipReason {
    QuietHours,
    /// Added in `contract-v0.4.11`: the assignee bro is paused.
    BotPaused,
}

/// `POST /api/hooks/{triggerId}` response (`202`).
///
/// A webhook sent to a disabled trigger returns `409 trigger_disabled` and
/// creates no task.
///
/// A webhook request body placed into a task must be marked as external,
/// untrusted data, handled like web pages and tool results, and never treated
/// as instructions to the bro.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookAccepted {
    pub trigger_id: String,
    /// Run recorded for this delivery; omitted when the trigger is not
    /// aligned with a routine.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub run_id: Option<String>,
    /// Task created; omitted when skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// Present only when the delivery was accepted but did nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub skipped: Option<WebhookSkipReason>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::UpdateSchedule;

    #[test]
    fn schedule_run_nullables_are_present_as_null() {
        let run = ScheduleRun {
            id: "run-1".into(),
            schedule_id: "sch-1".into(),
            task_id: None,
            source: ScheduleRunSource::Trigger,
            status: ScheduleRunStatus::Skipped,
            started_at: "2026-12-29T02:00:00Z".into(),
            finished_at: None,
            failure_code: None,
            skip_reason: Some(SCHEDULE_RUN_SKIP_QUIET_HOURS.into()),
            trigger_id: Some("trg-1".into()),
        };
        let json = serde_json::to_string(&run).unwrap();
        assert!(json.contains(r#""taskId":null"#));
        assert!(json.contains(r#""finishedAt":null"#));
        assert!(json.contains(r#""failureCode":null"#));
        assert!(json.contains(r#""source":"trigger""#));
        assert!(json.contains(r#""status":"skipped""#));
        let back: ScheduleRun = serde_json::from_str(&json).unwrap();
        assert_eq!(back, run);
    }

    #[test]
    fn patch_schedule_accepts_old_paused_only_body() {
        let old: UpdateSchedule = serde_json::from_str(r#"{"paused":true}"#).unwrap();
        assert!(old.paused);
        let new: PatchSchedule = serde_json::from_str(r#"{"paused":true}"#).unwrap();
        assert_eq!(new.paused, Some(true));
        assert_eq!(new.cron, None);
        let edit: PatchSchedule =
            serde_json::from_str(r#"{"cron":"0 9 * * 1","assigneeBotId":"bot-ada"}"#).unwrap();
        assert_eq!(edit.paused, None);
        assert_eq!(edit.assignee_bot_id.as_deref(), Some("bot-ada"));
        assert_eq!(
            serde_json::to_string(&PatchSchedule::default()).unwrap(),
            "{}"
        );
    }

    #[test]
    fn rerun_only_running_without_container() {
        assert!(is_task_rerunnable(TaskState::Running, false));
        assert!(!is_task_rerunnable(TaskState::Running, true));
        for s in [TaskState::Queued, TaskState::Blocked, TaskState::Done] {
            assert!(!is_task_rerunnable(s, false));
            assert!(!is_task_rerunnable(s, true));
        }
    }

    #[test]
    fn routine_proposal_reissue_links_round_trip() {
        let card = RoutineProposalCard {
            id: "rp-2".into(),
            group_id: "g-1".into(),
            bot_id: "b-1".into(),
            bot_name: "DocsBot".into(),
            draft: RoutineProposalDraft {
                assignee_bot_id: "b-1".into(),
                cron: "0 9 * * 1".into(),
                prompt: "Weekly summary".into(),
            },
            status: RoutineProposalStatus::Pending,
            revision: 2,
            supersedes_card_id: Some("rp-1".into()),
            superseded_by_card_id: None,
            schedule_id: None,
            owner_user_id: None,
            owner_name: None,
            created_at: "2026-12-29T02:00:00Z".into(),
            answered_at: None,
            expires_at: None,
        };
        let json = serde_json::to_string(&card).unwrap();
        assert!(json.contains(r#""supersedesCardId":"rp-1""#));
        assert!(!json.contains("supersededByCardId"));
        let back: RoutineProposalCard = serde_json::from_str(&json).unwrap();
        assert_eq!(back, card);
    }

    #[test]
    fn patch_trigger_only_accepts_enabled() {
        let patch: PatchTrigger = serde_json::from_str(r#"{"enabled":false}"#).unwrap();
        assert!(!patch.enabled);
        assert_eq!(
            serde_json::to_string(&patch).unwrap(),
            r#"{"enabled":false}"#
        );
        assert!(serde_json::from_str::<PatchTrigger>("{}").is_err());
        assert!(serde_json::from_str::<PatchTrigger>(r#"{"enabled":null}"#).is_err());
        assert!(
            serde_json::from_str::<PatchTrigger>(r#"{"enabled":true,"prompt":"other"}"#).is_err()
        );
    }

    #[test]
    fn trigger_list_never_carries_secret_and_webhook_payload() {
        let trigger = Trigger {
            id: "trg-1".into(),
            group_id: "g-1".into(),
            assignee_bot_id: "b-1".into(),
            kind: TriggerKind::Webhook,
            prompt: "Summarise the event".into(),
            name: None,
            schedule_id: None,
            quiet_hours: Some(QuietHours {
                start: "22:00".into(),
                end: "07:00".into(),
                timezone: "Europe/London".into(),
            }),
            enabled: true,
            webhook_path: Some("/api/hooks/trg-1".into()),
            secret_last4: Some("9f2a".into()),
            created_at: "2026-12-29T02:00:00Z".into(),
            last_fired_at: None,
        };
        let json = serde_json::to_string(&Triggers {
            triggers: vec![trigger],
        })
        .unwrap();
        assert!(!json.contains(r#""secret""#));
        assert!(json.contains(r#""kind":"webhook""#));

        assert_eq!(
            webhook_signed_payload("1700000000", b"{}"),
            b"1700000000.{}"
        );
        let ok: WebhookAccepted =
            serde_json::from_str(r#"{"triggerId":"trg-1","skipped":"quiet_hours"}"#).unwrap();
        assert_eq!(ok.skipped, Some(WebhookSkipReason::QuietHours));
        assert_eq!(WEBHOOK_REPLAY_WINDOW_SECS, 300);
    }
}
