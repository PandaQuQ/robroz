//! Contract-v0.4.13 additive contract: bro-to-bro task delegation in a group
//! (roadmap "之后 2：群聊里多个 Bot 分工").
//!
//! Existing types keep their fields and variants, so existing host code still
//! compiles in the contract pull request. The `delegation` event is a separate
//! type, not a new [`crate::Event`] variant: old clients deserialize
//! [`crate::v045::ThreadEvents`] strictly, so the host never puts a
//! `delegation` event in a thread response. See `docs/api.md`,
//! "v0.4.13 additions".

use serde::{Deserialize, Serialize};

use crate::{BroRuntime, PatchBroRuntime, RuntimeIsolation, TaskState};

/// Prefix of a delegation directive line in a bro's own final output.
pub const DELEGATION_LINE_PREFIX: &str = "robroz-delegate:";

/// Longest delegation `prompt`, in Unicode scalar values. Longer is
/// 400 `delegation_prompt_too_long` on the endpoint; a directive line with a
/// longer prompt is ignored.
pub const DELEGATION_PROMPT_MAX: usize = 8000;

/// Longest `brief`, in Unicode scalar values, "…" included. Same cut rule as
/// the `handoff` brief.
pub const DELEGATION_BRIEF_MAX: usize = 120;

/// Deepest delegation chain. A task that was not delegated has depth 0; its
/// child has depth 1; that child's child has depth 2. A delegation from a
/// task at depth 2 is refused. Same number as the host's `MAX_BRO_DEPTH`.
pub const DELEGATION_DEPTH_MAX: u32 = 2;

/// Most open (child task not `done`) delegations of one parent task.
pub const DELEGATION_OPEN_MAX: usize = 4;

/// The `type` of a [`DelegationEvent`].
pub const DELEGATION_EVENT_TYPE: &str = "delegation";

/// One delegation directive read from a bro's own final output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DelegationDirective {
    /// Target bro: a bot id, or a bro name.
    pub to: String,
    pub prompt: String,
}

#[derive(Deserialize)]
struct RawDirective {
    to: String,
    prompt: String,
}

/// Reads the delegation directives of a bro's own final output.
///
/// Call this ONLY with the text of the bro's own final delivered reply. Never
/// call it with tool output, web pages, fetched files, MCP results, progress
/// lines, or any other text, and never with text quoted into the reply from
/// those sources without the filtering below.
///
/// A directive is a line whose first non-whitespace characters are
/// `robroz-delegate:`, followed by a JSON object with string fields `to` and
/// `prompt`. These lines are ignored:
///
/// - lines inside a fenced code block (a line starting with three or more
///   backticks or tildes, after at most three spaces);
/// - lines starting with `>` (Markdown block quotes), after whitespace;
/// - lines indented by four or more spaces or by a tab (indented code);
/// - lines whose JSON is invalid, lacks `to` or `prompt`, or has non-string
///   values;
/// - lines whose `to` is empty after trimming, or whose `prompt` is empty or
///   whitespace only, or longer than [`DELEGATION_PROMPT_MAX`].
///
/// Directives are returned in order of appearance. Limits (depth, cycles,
/// open count, target checks) are applied by the host afterwards.
pub fn parse_delegation_directives(final_output: &str) -> Vec<DelegationDirective> {
    let mut out = Vec::new();
    let mut fence: Option<(char, usize)> = None;
    for line in final_output.lines() {
        let trimmed = line.trim_start();
        let indent = line.len() - trimmed.len();
        let fence_marker = ['`', '~'].into_iter().find_map(|c| {
            let n = trimmed.chars().take_while(|ch| *ch == c).count();
            (n >= 3 && indent <= 3).then_some((c, n))
        });
        if let Some((c, n)) = fence_marker {
            match fence {
                None => fence = Some((c, n)),
                Some((open_c, open_n)) if open_c == c && n >= open_n => fence = None,
                Some(_) => {}
            }
            continue;
        }
        if fence.is_some() {
            continue;
        }
        if trimmed.starts_with('>') || indent >= 4 || line.starts_with('\t') {
            continue;
        }
        let Some(rest) = trimmed.strip_prefix(DELEGATION_LINE_PREFIX) else {
            continue;
        };
        let Ok(raw) = serde_json::from_str::<RawDirective>(rest.trim()) else {
            continue;
        };
        let to = raw.to.trim();
        if to.is_empty()
            || raw.prompt.trim().is_empty()
            || raw.prompt.chars().count() > DELEGATION_PROMPT_MAX
        {
            continue;
        }
        out.push(DelegationDirective {
            to: to.to_string(),
            prompt: raw.prompt,
        });
    }
    out
}

/// Cuts a delegation `brief` like the `handoff` brief: whitespace collapsed
/// to single spaces, trimmed, and if longer than [`DELEGATION_BRIEF_MAX`]
/// characters, cut so that the result with "…" is at most
/// [`DELEGATION_BRIEF_MAX`] Unicode scalar values.
pub fn delegation_brief(text: &str) -> String {
    let collapsed = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if collapsed.chars().count() <= DELEGATION_BRIEF_MAX {
        return collapsed;
    }
    let mut cut: String = collapsed.chars().take(DELEGATION_BRIEF_MAX - 1).collect();
    cut.push('…');
    cut
}

/// Why a delegation could not be created. The endpoint maps each to its
/// status and code; a directive line that hits one creates no child task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelegationRefusal {
    /// 404 `bro_not_found`: target unknown, deleted, or not in the same group.
    TargetNotFound,
    /// 403 `delegation_not_accepted`: different owner and the target's
    /// `acceptDelegationsFromOthers` is false.
    NotAccepted,
    /// 409 `bro_paused`: the target is paused.
    TargetPaused,
    /// 409 `delegation_cycle`: the target is already on the chain.
    Cycle,
    /// 409 `delegation_depth_exceeded`: the parent task is already at depth 2.
    DepthExceeded,
    /// 409 `delegation_limit_reached`: the parent already has 4 open delegations.
    LimitReached,
}

impl DelegationRefusal {
    pub fn status(self) -> u16 {
        match self {
            Self::TargetNotFound => 404,
            Self::NotAccepted => 403,
            Self::TargetPaused | Self::Cycle | Self::DepthExceeded | Self::LimitReached => 409,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::TargetNotFound => "bro_not_found",
            Self::NotAccepted => "delegation_not_accepted",
            Self::TargetPaused => "bro_paused",
            Self::Cycle => "delegation_cycle",
            Self::DepthExceeded => "delegation_depth_exceeded",
            Self::LimitReached => "delegation_limit_reached",
        }
    }
}

/// Facts about one requested delegation, after the caller, the parent task
/// and the body have been checked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DelegationCheck {
    /// Target exists, is not deleted, and is a current member of the parent's group.
    pub target_in_group: bool,
    /// Target and the delegating bro have the same owner.
    pub same_owner: bool,
    /// Target's `acceptDelegationsFromOthers`.
    pub target_accepts_others: bool,
    pub target_paused: bool,
    /// Target is the delegating bro or an ancestor on the delegation chain.
    pub target_on_chain: bool,
    /// Delegation depth of the parent task.
    pub parent_depth: u32,
    /// Open delegations of the parent task.
    pub parent_open_delegations: usize,
}

/// Applies the target checks in the contract order: 404 `bro_not_found`,
/// 403 `delegation_not_accepted`, 409 `bro_paused`, 409 `delegation_cycle`,
/// 409 `delegation_depth_exceeded`, 409 `delegation_limit_reached`.
pub fn check_delegation(c: &DelegationCheck) -> Option<DelegationRefusal> {
    if !c.target_in_group {
        return Some(DelegationRefusal::TargetNotFound);
    }
    if !c.same_owner && !c.target_accepts_others {
        return Some(DelegationRefusal::NotAccepted);
    }
    if c.target_paused {
        return Some(DelegationRefusal::TargetPaused);
    }
    if c.target_on_chain {
        return Some(DelegationRefusal::Cycle);
    }
    if c.parent_depth >= DELEGATION_DEPTH_MAX {
        return Some(DelegationRefusal::DepthExceeded);
    }
    if c.parent_open_delegations >= DELEGATION_OPEN_MAX {
        return Some(DelegationRefusal::LimitReached);
    }
    None
}

/// `POST /api/tasks/{id}/delegations` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateDelegation {
    /// Target bro id. Unlike a directive, a name is not accepted here.
    pub to_bot_id: String,
    pub prompt: String,
}

/// Why a [`CreateDelegation`] body is rejected with 400.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DelegationBodyError {
    /// `toBotId` missing, not a string, or empty: 400 `bad_request`.
    BadTarget,
    /// `prompt` missing, not a string, empty or whitespace only: 400 `bad_request`.
    EmptyPrompt,
    /// `prompt` longer than [`DELEGATION_PROMPT_MAX`]: 400 `delegation_prompt_too_long`.
    PromptTooLong,
}

/// Validates a `POST /api/tasks/{id}/delegations` body. The length counts
/// Unicode scalar values of the prompt as sent.
pub fn validate_delegation_body(
    body: &serde_json::Value,
) -> Result<CreateDelegation, DelegationBodyError> {
    let to = body
        .get("toBotId")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(DelegationBodyError::BadTarget)?;
    let prompt = body
        .get("prompt")
        .and_then(|v| v.as_str())
        .ok_or(DelegationBodyError::EmptyPrompt)?;
    if prompt.trim().is_empty() {
        return Err(DelegationBodyError::EmptyPrompt);
    }
    if prompt.chars().count() > DELEGATION_PROMPT_MAX {
        return Err(DelegationBodyError::PromptTooLong);
    }
    Ok(CreateDelegation {
        to_bot_id: to.to_string(),
        prompt: prompt.to_string(),
    })
}

/// One delegation, as returned by `POST /api/tasks/{id}/delegations` (201)
/// and listed by `GET /api/tasks/{id}/delegations`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Delegation {
    /// `delegation:{taskId}`, where `taskId` is B's child task.
    pub id: String,
    /// A's task.
    pub parent_task_id: String,
    /// A, the delegating bro.
    pub from_bot_id: String,
    /// B, the bro that runs the child task.
    pub to_bot_id: String,
    /// B's child task.
    pub task_id: String,
    /// State of B's child task; the four task states, nothing new.
    pub state: TaskState,
    /// First line of the prompt, cut to [`DELEGATION_BRIEF_MAX`].
    pub brief: String,
    /// Depth of B's child task: 1 or 2.
    pub depth: u32,
    pub created_at: String,
    pub updated_at: String,
}

/// `GET /api/tasks/{id}/delegations` response: delegations whose parent is
/// the task, oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delegations {
    pub delegations: Vec<Delegation>,
}

/// The `delegation` event. Emitted only on `GET /api/groups/{id}/events`
/// and the group SSE stream, and never in
/// `GET /api/groups/{id}/threads/{rootMessageId}` or any other response that
/// old clients decode as `Vec<Event>`. Pushed again with the same `id` when
/// `state` changes. Never counts as unread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all_fields = "camelCase")]
pub enum DelegationEvent {
    #[serde(rename = "delegation")]
    Delegation {
        id: String,
        parent_task_id: String,
        from_bot_id: String,
        to_bot_id: String,
        task_id: String,
        state: TaskState,
        brief: String,
    },
}

/// `GET /api/bros/{id}/runtime` response from v0.4.13, and the response of
/// `PATCH /api/bros/{id}/runtime`. Flattens the v0.4.8 [`BroRuntime`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BroRuntimeSettings {
    #[serde(flatten)]
    pub runtime: BroRuntime,
    /// Whether bros of other owners may delegate to this bro. Default false.
    /// Bros of the same owner may always delegate to it.
    #[serde(default)]
    pub accept_delegations_from_others: bool,
}

/// `PATCH /api/bros/{id}/runtime` body from v0.4.13. `isolation` stays
/// optional here only so the owner can change the switch alone; a body with
/// neither field is 400 `bad_request`. A field that is absent is unchanged.
/// Only the owner may call it, admins included: 403 `not_bro_owner`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PatchBroRuntimeSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<RuntimeIsolation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub accept_delegations_from_others: Option<bool>,
}

impl From<PatchBroRuntime> for PatchBroRuntimeSettings {
    fn from(old: PatchBroRuntime) -> Self {
        Self {
            isolation: Some(old.isolation),
            accept_delegations_from_others: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v045::ThreadEvents;
    use crate::Event;
    use serde_json::{json, Value};

    fn delegation_json() -> Value {
        json!({
            "type": "delegation",
            "id": "delegation:t2",
            "parentTaskId": "t1",
            "fromBotId": "bot-a",
            "toBotId": "bot-b",
            "taskId": "t2",
            "state": "running",
            "brief": "整理周报"
        })
    }

    fn message_json(id: &str) -> Value {
        json!({"type":"message","id":id,"kind":"text","body":"hi","createdAt":"2026-12-30T00:00:00.000Z"})
    }

    /// Models the old client's per-item parsing of `GET /api/groups/{id}/events`:
    /// `RawEvents { events: Vec<Value> }` then one `Event` decode per item,
    /// failures skipped (`client/src/source/http.rs`, `decode_events`).
    fn old_client_list(body: &str) -> Vec<Event> {
        let raw: Vec<Value> = serde_json::from_str::<Value>(body).unwrap()["events"]
            .as_array()
            .unwrap()
            .clone();
        raw.into_iter()
            .filter_map(|v| serde_json::from_value::<Event>(v).ok())
            .collect()
    }

    #[test]
    fn old_client_skips_delegation_event_in_per_item_list_and_stream() {
        // The old `Event` has no fallback variant, so a whole-list decode fails…
        let direct: Result<Event, _> = serde_json::from_value(delegation_json());
        assert!(direct.is_err(), "old Event rejects an unknown type");

        // …but the list is decoded per item, so the unknown item is skipped.
        let body = json!({"events": [message_json("m1"), delegation_json(), message_json("m2")]});
        let kept = old_client_list(&body.to_string());
        assert_eq!(kept.len(), 2);
        assert!(kept.iter().all(|e| matches!(e, Event::Message { .. })));

        // SSE: one frame per event, `decode::<Event>().ok()`; unknown frames are dropped.
        let frames = [
            message_json("m1").to_string(),
            delegation_json().to_string(),
        ];
        let streamed: Vec<Event> = frames
            .iter()
            .filter_map(|f| serde_json::from_str::<Event>(f).ok())
            .collect();
        assert_eq!(streamed.len(), 1);
    }

    #[test]
    fn old_client_thread_response_fails_on_a_delegation_event() {
        let thread = |events: Vec<Value>| {
            json!({
                "groupId": "g",
                "rootMessage": {"id":"m1","kind":"text","body":"hi","createdAt":"2026-12-30T00:00:00.000Z"},
                "events": events,
                "replyCount": 0
            })
        };
        let ok: Result<ThreadEvents, _> = serde_json::from_value(thread(vec![message_json("m2")]));
        assert!(ok.is_ok());
        // `ThreadEvents.events` is `Vec<Event>`, decoded as a whole.
        let bad: Result<ThreadEvents, _> =
            serde_json::from_value(thread(vec![message_json("m2"), delegation_json()]));
        assert!(bad.is_err(), "one delegation item breaks the thread page");
    }

    #[test]
    fn delegation_event_round_trips_with_the_specified_fields() {
        let ev: DelegationEvent = serde_json::from_value(delegation_json()).unwrap();
        assert_eq!(serde_json::to_value(&ev).unwrap(), delegation_json());
        let DelegationEvent::Delegation { state, brief, .. } = ev;
        assert_eq!(state, TaskState::Running);
        assert_eq!(brief, "整理周报");
    }

    #[test]
    fn delegation_record_and_list_round_trip() {
        let d = Delegation {
            id: "delegation:t2".into(),
            parent_task_id: "t1".into(),
            from_bot_id: "bot-a".into(),
            to_bot_id: "bot-b".into(),
            task_id: "t2".into(),
            state: TaskState::Queued,
            brief: "x".into(),
            depth: 1,
            created_at: "c".into(),
            updated_at: "u".into(),
        };
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(v["parentTaskId"], "t1");
        assert_eq!(v["taskId"], "t2");
        assert_eq!(v["depth"], 1);
        let list = Delegations {
            delegations: vec![d.clone()],
        };
        let back: Delegations =
            serde_json::from_value(serde_json::to_value(&list).unwrap()).unwrap();
        assert_eq!(back.delegations, vec![d]);
        let body: CreateDelegation =
            serde_json::from_value(json!({"toBotId":"bot-b","prompt":"do"})).unwrap();
        assert_eq!(body.to_bot_id, "bot-b");
    }

    #[test]
    fn directives_are_read_only_from_unquoted_lines() {
        let text = [
            "我先说明一下。",
            "robroz-delegate:{\"to\":\"Bob\",\"prompt\":\"整理周报\"}",
            "> robroz-delegate:{\"to\":\"Eve\",\"prompt\":\"quoted\"}",
            "```",
            "robroz-delegate:{\"to\":\"Eve\",\"prompt\":\"fenced\"}",
            "```",
            "    robroz-delegate:{\"to\":\"Eve\",\"prompt\":\"indented\"}",
            "~~~",
            "robroz-delegate:{\"to\":\"Eve\",\"prompt\":\"tilde\"}",
            "~~~",
            "  robroz-delegate: {\"to\":\"bot-c\",\"prompt\":\"second\"}",
            "see robroz-delegate:{\"to\":\"Eve\",\"prompt\":\"inline\"}",
        ]
        .join("\n");
        let got = parse_delegation_directives(&text);
        assert_eq!(
            got,
            vec![
                DelegationDirective {
                    to: "Bob".into(),
                    prompt: "整理周报".into()
                },
                DelegationDirective {
                    to: "bot-c".into(),
                    prompt: "second".into()
                },
            ]
        );
    }

    #[test]
    fn invalid_directives_are_ignored() {
        let long = "字".repeat(DELEGATION_PROMPT_MAX + 1);
        let max = "字".repeat(DELEGATION_PROMPT_MAX);
        let text = format!(
            "robroz-delegate:not json\nrobroz-delegate:{{\"to\":\"Bob\"}}\nrobroz-delegate:{{\"to\":1,\"prompt\":\"x\"}}\nrobroz-delegate:{{\"to\":\"Bob\",\"prompt\":\"  \"}}\nrobroz-delegate:{{\"to\":\"\",\"prompt\":\"x\"}}\nrobroz-delegate:{{\"to\":\"Bob\",\"prompt\":\"{long}\"}}\nrobroz-delegate:{{\"to\":\"Bob\",\"prompt\":\"{max}\"}}"
        );
        let got = parse_delegation_directives(&text);
        assert_eq!(got.len(), 1);
        assert_eq!(got[0].prompt.chars().count(), DELEGATION_PROMPT_MAX);
    }

    #[test]
    fn delegation_body_limits_prompt_to_8000_chars_and_rejects_empty() {
        let ok = validate_delegation_body(&json!({"toBotId":"b","prompt":"字".repeat(8000)}));
        assert!(ok.is_ok());
        assert_eq!(
            validate_delegation_body(&json!({"toBotId":"b","prompt":"字".repeat(8001)})),
            Err(DelegationBodyError::PromptTooLong)
        );
        for bad in [
            json!({"toBotId":"b"}),
            json!({"toBotId":"b","prompt":""}),
            json!({"toBotId":"b","prompt":" \n"}),
            json!({"toBotId":"b","prompt":3}),
        ] {
            assert_eq!(
                validate_delegation_body(&bad),
                Err(DelegationBodyError::EmptyPrompt),
                "{bad}"
            );
        }
        assert_eq!(
            validate_delegation_body(&json!({"prompt":"x"})),
            Err(DelegationBodyError::BadTarget)
        );
    }

    fn base() -> DelegationCheck {
        DelegationCheck {
            target_in_group: true,
            same_owner: true,
            target_accepts_others: false,
            target_paused: false,
            target_on_chain: false,
            parent_depth: 0,
            parent_open_delegations: 0,
        }
    }

    #[test]
    fn cross_owner_needs_the_target_switch_and_same_owner_does_not() {
        assert_eq!(check_delegation(&base()), None);
        let other_off = DelegationCheck {
            same_owner: false,
            ..base()
        };
        assert_eq!(
            check_delegation(&other_off),
            Some(DelegationRefusal::NotAccepted)
        );
        let other_on = DelegationCheck {
            target_accepts_others: true,
            ..other_off
        };
        assert_eq!(check_delegation(&other_on), None);
        assert_eq!(DelegationRefusal::NotAccepted.status(), 403);
        assert_eq!(
            DelegationRefusal::NotAccepted.code(),
            "delegation_not_accepted"
        );
    }

    #[test]
    fn delegation_refusals_follow_the_contract_order_and_limits() {
        let all_bad = DelegationCheck {
            target_in_group: false,
            same_owner: false,
            target_paused: true,
            target_on_chain: true,
            parent_depth: 2,
            parent_open_delegations: 4,
            ..base()
        };
        assert_eq!(
            check_delegation(&all_bad),
            Some(DelegationRefusal::TargetNotFound)
        );
        let in_group = DelegationCheck {
            target_in_group: true,
            ..all_bad
        };
        assert_eq!(
            check_delegation(&in_group),
            Some(DelegationRefusal::NotAccepted)
        );
        let accepted = DelegationCheck {
            same_owner: true,
            ..in_group
        };
        assert_eq!(
            check_delegation(&accepted),
            Some(DelegationRefusal::TargetPaused)
        );
        let running = DelegationCheck {
            target_paused: false,
            ..accepted
        };
        assert_eq!(check_delegation(&running), Some(DelegationRefusal::Cycle));
        let no_cycle = DelegationCheck {
            target_on_chain: false,
            ..running
        };
        assert_eq!(
            check_delegation(&no_cycle),
            Some(DelegationRefusal::DepthExceeded)
        );
        let shallow = DelegationCheck {
            parent_depth: 1,
            ..no_cycle
        };
        assert_eq!(
            check_delegation(&shallow),
            Some(DelegationRefusal::LimitReached)
        );
        let room = DelegationCheck {
            parent_open_delegations: 3,
            ..shallow
        };
        assert_eq!(check_delegation(&room), None);
        let codes: Vec<(u16, &str)> = [
            DelegationRefusal::TargetNotFound,
            DelegationRefusal::TargetPaused,
            DelegationRefusal::Cycle,
            DelegationRefusal::DepthExceeded,
            DelegationRefusal::LimitReached,
        ]
        .iter()
        .map(|r| (r.status(), r.code()))
        .collect();
        assert_eq!(
            codes,
            vec![
                (404, "bro_not_found"),
                (409, "bro_paused"),
                (409, "delegation_cycle"),
                (409, "delegation_depth_exceeded"),
                (409, "delegation_limit_reached"),
            ]
        );
    }

    #[test]
    fn brief_is_cut_like_the_handoff_brief() {
        assert_eq!(delegation_brief("  a \n b  "), "a b");
        let long = "字 ".repeat(200);
        let brief = delegation_brief(&long);
        assert_eq!(brief.chars().count(), DELEGATION_BRIEF_MAX);
        assert!(brief.ends_with('…'));
    }

    #[test]
    fn runtime_settings_default_to_not_accepting_and_keep_old_bodies() {
        let old: BroRuntimeSettings =
            serde_json::from_value(json!({"botId":"b","isolation":"per_bot"})).unwrap();
        assert!(!old.accept_delegations_from_others);
        assert_eq!(old.runtime.isolation, RuntimeIsolation::PerBot);
        let new = BroRuntimeSettings {
            accept_delegations_from_others: true,
            ..old
        };
        assert_eq!(
            serde_json::to_value(&new).unwrap(),
            json!({"botId":"b","isolation":"per_bot","acceptDelegationsFromOthers":true})
        );
        // An old client reading the new response ignores the new field.
        let back: BroRuntime = serde_json::to_value(&new).unwrap().pipe_parse();
        assert_eq!(back.isolation, RuntimeIsolation::PerBot);

        let old_patch: PatchBroRuntimeSettings =
            serde_json::from_value(json!({"isolation":"group_shared"})).unwrap();
        assert_eq!(old_patch.isolation, Some(RuntimeIsolation::GroupShared));
        assert_eq!(old_patch.accept_delegations_from_others, None);
        let switch_only: PatchBroRuntimeSettings =
            serde_json::from_value(json!({"acceptDelegationsFromOthers":true})).unwrap();
        assert_eq!(switch_only.isolation, None);
        assert_eq!(switch_only.accept_delegations_from_others, Some(true));
        let from_old = PatchBroRuntimeSettings::from(PatchBroRuntime {
            isolation: RuntimeIsolation::PerBot,
        });
        assert_eq!(from_old.isolation, Some(RuntimeIsolation::PerBot));
    }

    trait PipeParse {
        fn pipe_parse(self) -> BroRuntime;
    }
    impl PipeParse for Value {
        fn pipe_parse(self) -> BroRuntime {
            serde_json::from_value(self).unwrap()
        }
    }

    #[test]
    fn delegation_error_codes_are_mapped() {
        use crate::error_codes::code_for_message;
        use crate::host_text;
        for (text, code) in [
            (
                host_text::DELEGATION_NOT_ACCEPTED,
                "delegation_not_accepted",
            ),
            (host_text::DELEGATION_CYCLE, "delegation_cycle"),
            (
                host_text::DELEGATION_LIMIT_REACHED,
                "delegation_limit_reached",
            ),
            (
                host_text::DELEGATION_DEPTH_EXCEEDED,
                "delegation_depth_exceeded",
            ),
            (
                host_text::DELEGATION_PROMPT_TOO_LONG,
                "delegation_prompt_too_long",
            ),
        ] {
            assert_eq!(code_for_message(text), Some(code));
        }
    }
}
