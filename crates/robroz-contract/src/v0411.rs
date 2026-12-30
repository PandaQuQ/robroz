//! Wave 6 (`contract-v0.4.11`) additive contract: manage bros as contacts.
//!
//! Existing types keep their fields so that existing host code still compiles
//! in the contract pull request. New response types flatten the existing types.

use serde::{Deserialize, Serialize};

use crate::{Bro, BroAvatar, RuntimeIsolation, TaskState};

/// Maximum description length, in Unicode scalar values (characters).
pub const BRO_DESCRIPTION_MAX: usize = 500;

/// Skip reason: the routine's assignee bro was paused when the firing was due.
/// Stored in `crate::ScheduleRun::skip_reason`. The firing is not made up later.
pub const SCHEDULE_RUN_SKIP_BOT_PAUSED: &str = "bot_paused";

/// Name released by a soft-deleted bro: a name check that depends on existing
/// bros looks only at non-deleted ones. Equivalent to a partial unique index
/// with `WHERE deleted_at IS NULL` when uniqueness is enforced.
pub const BRO_ACTIVE_NAME_PREDICATE: &str = "deleted_at IS NULL";

/// Skill: live skill slugs are unique (`skills_slug_live`), so a copied skill
/// gets the first free `<slug>-N`, N ≥ 2, shortened to fit the slug limit.
pub fn copied_skill_slug<'a>(
    slug: &str,
    taken: impl IntoIterator<Item = &'a str> + Clone,
) -> String {
    let taken: std::collections::HashSet<&str> = taken.into_iter().collect();
    for n in 2usize.. {
        let suffix = format!("-{n}");
        let keep = crate::SKILL_SLUG_MAX.saturating_sub(suffix.len());
        let base: String = slug.chars().take(keep).collect();
        let base = base.trim_end_matches('-');
        let candidate = format!("{base}{suffix}");
        if !taken.contains(candidate.as_str()) {
            return candidate;
        }
    }
    unreachable!("an unbounded range has a free suffix")
}

/// One item of `GET /api/bros`: the existing `Bro` plus the caller's preferences.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BroListItem {
    #[serde(flatten)]
    pub bro: Bro,
    /// The caller's own pin. Default false.
    #[serde(default)]
    pub pinned: bool,
    /// The caller's own hidden flag. Default false. The host still returns
    /// hidden bros; clients filter them.
    #[serde(default)]
    pub hidden: bool,
}

/// `GET /api/bros` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BroList {
    pub bros: Vec<BroListItem>,
}

/// A group that contains the bro and that the caller can see.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BroGroup {
    pub id: String,
    pub name: String,
    /// True for the bro's private chat.
    #[serde(default)]
    pub dm: bool,
}

/// `GET /api/bros/{id}` response. Also the response of a successful
/// `PATCH /api/bros/{id}` and `POST /api/bros/{id}/copy`, so the client sees
/// the description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BroDetail {
    #[serde(flatten)]
    pub bro: Bro,
    /// `null` when unset.
    pub description: Option<String>,
    pub paused: bool,
    /// RFC 3339 when paused; `null` otherwise.
    pub paused_at: Option<String>,
    /// Only groups the caller can see, in group creation order.
    pub groups: Vec<BroGroup>,
    /// Number of routines assigned to this bro, including paused routines.
    pub routine_count: u64,
    /// Current runtime isolation; `group_shared` when never configured.
    pub runtime: RuntimeIsolation,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub hidden: bool,
}

fn double_option<'de, D, T>(deserializer: D) -> Result<Option<Option<T>>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: Deserialize<'de>,
{
    Ok(Some(Option::<T>::deserialize(deserializer)?))
}

/// `PATCH /api/bros/{id}` body. Superset of `crate::PatchBro`: old
/// `{"name"}` and `{"avatar"}` bodies decode unchanged, and unknown fields are
/// still ignored as before. The whole patch is applied or nothing is.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PatchBroProfile {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// `None`: unchanged. `Some(None)`: clear. `Some(Some(a))`: set.
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub avatar: Option<Option<BroAvatar>>,
    /// `None`: unchanged. `Some(None)`: clear. `Some(Some(s))`: set.
    #[serde(
        default,
        deserialize_with = "double_option",
        skip_serializing_if = "Option::is_none"
    )]
    pub description: Option<Option<String>>,
}

/// Validates a description patch. `Ok(None)` means unchanged,
/// `Ok(Some(None))` means clear, `Ok(Some(Some(text)))` means set.
/// More than `BRO_DESCRIPTION_MAX` characters is 400 `bro_description_too_long`.
/// The text is stored as sent; an empty or whitespace-only text clears it.
pub fn normalize_bro_description(
    value: Option<Option<String>>,
) -> Result<Option<Option<String>>, &'static str> {
    match value {
        None => Ok(None),
        Some(None) => Ok(Some(None)),
        Some(Some(text)) => {
            if text.chars().count() > BRO_DESCRIPTION_MAX {
                Err(crate::host_text::BRO_DESCRIPTION_TOO_LONG)
            } else if text.trim().is_empty() {
                Ok(Some(None))
            } else {
                Ok(Some(Some(text)))
            }
        }
    }
}

fn non_null_bool<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    bool::deserialize(deserializer).map(Some)
}

/// `PATCH /api/bros/{id}/prefs` body. An absent field is unchanged.
/// `null` and unknown fields are rejected with 422. An empty body or `{}`
/// changes nothing.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PatchBroPrefs {
    #[serde(
        default,
        deserialize_with = "non_null_bool",
        skip_serializing_if = "Option::is_none"
    )]
    pub pinned: Option<bool>,
    #[serde(
        default,
        deserialize_with = "non_null_bool",
        skip_serializing_if = "Option::is_none"
    )]
    pub hidden: Option<bool>,
}

/// `PATCH /api/bros/{id}/prefs` response: the caller's preferences for the bro.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BroPrefs {
    pub bot_id: String,
    pub pinned: bool,
    pub hidden: bool,
}

impl BroPrefs {
    /// Applies a preference patch.
    pub fn apply(&self, patch: PatchBroPrefs) -> Self {
        Self {
            bot_id: self.bot_id.clone(),
            pinned: patch.pinned.unwrap_or(self.pinned),
            hidden: patch.hidden.unwrap_or(self.hidden),
        }
    }
}

/// What the host knows about the caller and the bro.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BroAccess {
    pub exists: bool,
    pub deleted: bool,
    pub is_owner: bool,
    /// Includes the env admin token and open loopback.
    pub is_admin: bool,
    /// The caller has a part in a non-DM group that contains the bro.
    pub shares_group: bool,
}

impl BroAccess {
    pub fn visible(self) -> bool {
        self.exists && !self.deleted && (self.is_owner || self.is_admin || self.shares_group)
    }
}

/// Authorization decision for the bro contact endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BroAccessDecision {
    Allow,
    /// 404 `bro_not_found`, identical for unknown, invisible and deleted bros.
    NotFound,
    /// 403 `not_bro_owner`.
    NotOwner,
}

impl BroAccessDecision {
    /// The error status, or `None` when allowed.
    pub fn error_status(self) -> Option<u16> {
        match self {
            Self::Allow => None,
            Self::NotFound => Some(404),
            Self::NotOwner => Some(403),
        }
    }
}

/// Checks visibility before ownership. Only the owner may perform an
/// owner-only action; an admin is not an exception.
pub fn decide_bro_access(access: BroAccess, owner_only: bool) -> BroAccessDecision {
    if !access.visible() {
        BroAccessDecision::NotFound
    } else if owner_only && !access.is_owner {
        BroAccessDecision::NotOwner
    } else {
        BroAccessDecision::Allow
    }
}

/// Whether a bulk pause or resume affects a bro: only the caller's own
/// non-deleted bros, for every caller, admins included.
pub fn bro_in_bulk_pause(caller_id: &str, owner_id: &str, deleted: bool) -> bool {
    !deleted && caller_id == owner_id
}

/// Whether a new turn or task may be created for a bro.
pub fn bro_accepts_new_work(paused: bool, deleted: bool) -> bool {
    !paused && !deleted
}

/// Skip reason for a due firing of an active routine. Pausing the bro takes
/// precedence over an overlapping previous run.
pub fn bro_schedule_skip_reason(
    bro_paused: bool,
    previous_run_active: bool,
) -> Option<&'static str> {
    if bro_paused {
        Some(SCHEDULE_RUN_SKIP_BOT_PAUSED)
    } else if previous_run_active {
        Some(crate::SCHEDULE_RUN_SKIP_PREVIOUS_RUNNING)
    } else {
        None
    }
}

/// A queued or running task blocks deletion: 409 `bro_has_active_tasks`.
pub fn bro_delete_blocked_by(state: TaskState) -> bool {
    matches!(state, TaskState::Queued | TaskState::Running)
}

/// Names to pass to `crate::next_bro_name`: only non-deleted bros.
/// Each item is (name, deleted).
pub fn active_bro_names<'a>(
    bros: impl IntoIterator<Item = (&'a str, bool)>,
) -> impl Iterator<Item = &'a str> {
    bros.into_iter()
        .filter_map(|(name, deleted)| (!deleted).then_some(name))
}

/// Categories copied by `POST /api/bros/{id}/copy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BroCopyData {
    Profile,
    Avatar,
    Skills,
    RuntimeSetting,
    Routines,
    Conversations,
    Memory,
    Secrets,
    ComputerAccess,
    Triggers,
    WebhookSecrets,
    GroupMemberships,
    UserPreferences,
}

impl BroCopyData {
    pub const ALL: [BroCopyData; 13] = [
        Self::Profile,
        Self::Avatar,
        Self::Skills,
        Self::RuntimeSetting,
        Self::Routines,
        Self::Conversations,
        Self::Memory,
        Self::Secrets,
        Self::ComputerAccess,
        Self::Triggers,
        Self::WebhookSecrets,
        Self::GroupMemberships,
        Self::UserPreferences,
    ];

    pub fn is_copied(self) -> bool {
        matches!(
            self,
            Self::Profile | Self::Avatar | Self::Skills | Self::RuntimeSetting | Self::Routines
        )
    }
}

/// Every copied routine starts paused, whatever the source routine's state.
pub const BRO_COPY_ROUTINE_PAUSED: bool = true;

/// Result of resuming a bro for one of its routines. Only the bro's own pause
/// is lifted; the routine keeps its individual pause state.
pub fn bro_routine_active_after_resume(routine_paused: bool) -> bool {
    !routine_paused
}

/// Reserved bro id: `/api/bros/prefs` is the static preference-list route.
pub const BRO_RESERVED_ID_PREFS: &str = "prefs";

/// Whether a caller-supplied bro id is reserved. Trims the id as
/// `POST /api/groups/{id}/members` does. Routing is case-sensitive.
pub fn is_reserved_bro_id(id: &str) -> bool {
    id.trim() == BRO_RESERVED_ID_PREFS
}

/// `GET /api/bros/prefs` route, which takes precedence over `GET /api/bros/{id}`.
pub const BRO_PREFS_LIST_PATH: &str = "/api/bros/prefs";

/// One item of `GET /api/bros/prefs`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BroPrefsEntry {
    pub bro_id: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub hidden: bool,
}

impl BroPrefsEntry {
    /// The caller's entry for a visible bro; defaults when unset.
    /// Returns `None` for a bro the caller cannot see.
    pub fn for_caller(
        bro_id: &str,
        access: BroAccess,
        stored: Option<(bool, bool)>,
    ) -> Option<Self> {
        if !access.visible() {
            return None;
        }
        let (pinned, hidden) = stored.unwrap_or((false, false));
        Some(Self {
            bro_id: bro_id.to_string(),
            pinned,
            hidden,
        })
    }
}

/// `GET /api/bros/prefs` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BroPrefsList {
    pub prefs: Vec<BroPrefsEntry>,
}

/// Suffix of a copied bro's name.
pub const BRO_COPY_NAME_SUFFIX: &str = " 副本";

/// Name of a copy: `<original> 副本`, then `<original> 副本 2`,
/// `<original> 副本 3`… `taken` contains only names of non-deleted bros.
/// The base is cut by Unicode characters from the end to keep the whole name
/// within `crate::BRO_NAME_MAX` characters. The suffix is never cut.
pub fn copied_bro_name<'a>(original: &str, taken: impl IntoIterator<Item = &'a str>) -> String {
    let taken: std::collections::HashSet<&str> = taken.into_iter().collect();
    for n in 1usize.. {
        let suffix = if n == 1 {
            BRO_COPY_NAME_SUFFIX.to_string()
        } else {
            format!("{BRO_COPY_NAME_SUFFIX} {n}")
        };
        let keep = crate::BRO_NAME_MAX - suffix.chars().count();
        let mut base: String = original.chars().take(keep).collect();
        if original.chars().count() > keep {
            base.truncate(base.trim_end().len());
        }
        let candidate = format!("{base}{suffix}");
        if !taken.contains(candidate.as_str()) {
            return candidate;
        }
    }
    unreachable!("an unbounded range has a free copy name")
}

/// `canceledReason` of a blocked task cancelled because its bro was deleted.
pub const TASK_CANCELED_BRO_DELETED: &str = "bro_deleted";

/// Optional cancellation field added to task status events and to items of
/// `GET /api/tasks`.
///
/// Since contract-v0.4.12, [`crate::Event::Status`] and [`crate::CrossSessionTask`]
/// carry this field directly.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskCancellation {
    /// Present only for a cancelled task. A string, so clients accept future reasons.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub canceled_reason: Option<String>,
}

/// State and cancellation reason of a task when its bro is deleted.
/// A blocked task becomes `done` with `bro_deleted`. Finished tasks are
/// unchanged. Queued and running tasks prevent deletion.
pub fn task_after_bro_delete(state: TaskState) -> (TaskState, Option<&'static str>) {
    match state {
        TaskState::Blocked => (TaskState::Done, Some(TASK_CANCELED_BRO_DELETED)),
        other => (other, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error_codes::{code_for_message, ERROR_CODES};
    use crate::{
        host_text, Bro as BaseBro, Bros, PatchBro, ScheduleRun, ScheduleRunSource,
        ScheduleRunStatus,
    };
    use serde_json::{json, Value};

    fn bro() -> BaseBro {
        serde_json::from_value(json!({
            "id": "b-1", "name": "bro", "dmGroupId": "g-dm", "ownerUserId": "u-1"
        }))
        .unwrap()
    }

    #[test]
    fn detail_flattens_bro_and_adds_profile_fields() {
        let d = BroDetail {
            bro: bro(),
            description: Some("Helps with releases".into()),
            paused: true,
            paused_at: Some("2026-12-30T00:00:00.000Z".into()),
            groups: vec![BroGroup {
                id: "g-1".into(),
                name: "Team".into(),
                dm: false,
            }],
            routine_count: 2,
            runtime: RuntimeIsolation::PerBot,
            pinned: true,
            hidden: false,
        };
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(
            v,
            json!({
                "id": "b-1",
                "name": "bro",
                "dmGroupId": "g-dm",
                "ownerUserId": "u-1",
                "description": "Helps with releases",
                "paused": true,
                "pausedAt": "2026-12-30T00:00:00.000Z",
                "groups": [{"id": "g-1", "name": "Team", "dm": false}],
                "routineCount": 2,
                "runtime": "per_bot",
                "pinned": true,
                "hidden": false
            })
        );
        assert_eq!(serde_json::from_value::<BroDetail>(v.clone()).unwrap(), d);
        // An older client still reads the same object as a Bro.
        assert_eq!(serde_json::from_value::<BaseBro>(v).unwrap(), bro());
    }

    #[test]
    fn detail_and_owner_access_hide_invisible_bros() {
        let base = BroAccess {
            exists: true,
            ..Default::default()
        };
        let owner = BroAccess {
            is_owner: true,
            ..base
        };
        let admin = BroAccess {
            is_admin: true,
            ..base
        };
        let member = BroAccess {
            shares_group: true,
            ..base
        };
        use BroAccessDecision::*;
        for a in [owner, admin, member] {
            assert_eq!(decide_bro_access(a, false), Allow);
        }
        assert_eq!(decide_bro_access(owner, true), Allow);
        for a in [admin, member] {
            assert_eq!(decide_bro_access(a, true), NotOwner);
            assert_eq!(decide_bro_access(a, true).error_status(), Some(403));
        }
        let unknown = BroAccess::default();
        let deleted = BroAccess {
            deleted: true,
            ..owner
        };
        for a in [base, unknown, deleted] {
            for owner_only in [false, true] {
                assert_eq!(decide_bro_access(a, owner_only), NotFound);
                assert_eq!(decide_bro_access(a, owner_only).error_status(), Some(404));
            }
        }
    }

    #[test]
    fn patch_profile_accepts_old_bodies_and_validates_description() {
        for old in [
            json!({}),
            json!({"name": "New"}),
            json!({"avatar": {"shape": 1, "color": 2}}),
            json!({"avatar": null}),
        ] {
            let legacy: PatchBro = serde_json::from_value(old.clone()).unwrap();
            let new: PatchBroProfile = serde_json::from_value(old).unwrap();
            assert_eq!(new.name, legacy.name);
            assert_eq!(new.avatar, legacy.avatar);
            assert_eq!(new.description, None);
        }
        let clear: PatchBroProfile = serde_json::from_value(json!({"description": null})).unwrap();
        assert_eq!(clear.description, Some(None));
        assert_eq!(
            serde_json::to_value(&clear).unwrap(),
            json!({"description": null})
        );

        // 500 characters, counted as characters rather than bytes.
        let max = "字".repeat(BRO_DESCRIPTION_MAX);
        assert_eq!(
            normalize_bro_description(Some(Some(max.clone()))),
            Ok(Some(Some(max.clone())))
        );
        assert_eq!(
            normalize_bro_description(Some(Some(format!("{max}a")))),
            Err(host_text::BRO_DESCRIPTION_TOO_LONG)
        );
        assert_eq!(normalize_bro_description(None), Ok(None));
        assert_eq!(normalize_bro_description(Some(None)), Ok(Some(None)));
        assert_eq!(
            normalize_bro_description(Some(Some("  ".into()))),
            Ok(Some(None))
        );
        assert!(serde_json::from_value::<PatchBroProfile>(json!({"description": 3})).is_err());
    }

    #[test]
    fn list_returns_hidden_bros_with_caller_preferences() {
        let hidden = BroListItem {
            bro: bro(),
            pinned: true,
            hidden: true,
        };
        let list = BroList { bros: vec![hidden] };
        let v = serde_json::to_value(&list).unwrap();
        assert_eq!(v["bros"][0]["pinned"], true);
        assert_eq!(v["bros"][0]["hidden"], true);
        assert_eq!(v["bros"][0]["id"], "b-1");
        // Older clients ignore the new fields.
        let old: Bros = serde_json::from_value(v).unwrap();
        assert_eq!(old.bros, vec![bro()]);
        // Responses from older hosts default to false.
        let item: BroListItem =
            serde_json::from_value(serde_json::to_value(bro()).unwrap()).unwrap();
        assert!(!item.pinned && !item.hidden);
    }

    #[test]
    fn prefs_patch_changes_only_given_fields() {
        let start = BroPrefs {
            bot_id: "b-1".into(),
            pinned: true,
            hidden: false,
        };
        let p: PatchBroPrefs = serde_json::from_value(json!({"hidden": true})).unwrap();
        let end = start.apply(p);
        assert_eq!(
            serde_json::to_value(end).unwrap(),
            json!({"botId": "b-1", "pinned": true, "hidden": true})
        );
        let empty: PatchBroPrefs = serde_json::from_value(json!({})).unwrap();
        assert_eq!(start.apply(empty), start);
        for bad in [
            json!({"pinned": null}),
            json!({"hidden": "yes"}),
            json!({"userId": "u-2", "pinned": true}),
        ] {
            assert!(serde_json::from_value::<PatchBroPrefs>(bad).is_err());
        }
    }

    #[test]
    fn bulk_pause_only_affects_callers_own_bros() {
        assert!(bro_in_bulk_pause("u-1", "u-1", false));
        assert!(!bro_in_bulk_pause("local-admin", "u-1", false));
        assert!(!bro_in_bulk_pause("u-1", "u-1", true));
        assert!(bro_accepts_new_work(false, false));
        assert!(!bro_accepts_new_work(true, false));
        assert!(!bro_accepts_new_work(false, true));
        assert!(bro_routine_active_after_resume(false));
        assert!(!bro_routine_active_after_resume(true));
    }

    #[test]
    fn paused_bro_firing_is_skipped_with_bot_paused() {
        assert_eq!(SCHEDULE_RUN_SKIP_BOT_PAUSED, "bot_paused");
        for previous in [false, true] {
            assert_eq!(
                bro_schedule_skip_reason(true, previous),
                Some(SCHEDULE_RUN_SKIP_BOT_PAUSED)
            );
        }
        assert_eq!(
            bro_schedule_skip_reason(false, true),
            Some(crate::SCHEDULE_RUN_SKIP_PREVIOUS_RUNNING)
        );
        assert_eq!(bro_schedule_skip_reason(false, false), None);
        for other in [
            crate::SCHEDULE_RUN_SKIP_PREVIOUS_RUNNING,
            crate::SCHEDULE_RUN_SKIP_PAUSED,
            crate::SCHEDULE_RUN_SKIP_QUIET_HOURS,
        ] {
            assert_ne!(other, SCHEDULE_RUN_SKIP_BOT_PAUSED);
        }
        let run = ScheduleRun {
            id: "r-1".into(),
            schedule_id: "s-1".into(),
            task_id: None,
            source: ScheduleRunSource::Schedule,
            status: ScheduleRunStatus::Skipped,
            started_at: "2026-12-30T00:00:00.000Z".into(),
            finished_at: Some("2026-12-30T00:00:00.000Z".into()),
            failure_code: None,
            skip_reason: Some(SCHEDULE_RUN_SKIP_BOT_PAUSED.into()),
            trigger_id: None,
        };
        let v: Value = serde_json::to_value(&run).unwrap();
        assert_eq!(v["skipReason"], "bot_paused");
        assert_eq!(v["status"], "skipped");
        assert!(v["taskId"].is_null());
        assert_eq!(serde_json::from_value::<ScheduleRun>(v).unwrap(), run);
        // WebhookSkipReason remains the strict enum of contract-v0.4.10.
        assert_eq!(
            serde_json::to_value(crate::WebhookSkipReason::QuietHours).unwrap(),
            "quiet_hours"
        );
        assert!(serde_json::from_value::<crate::WebhookSkipReason>(json!("bot_paused")).is_err());
    }

    #[test]
    fn copy_includes_only_approved_data_and_pauses_routines() {
        let copied: Vec<_> = BroCopyData::ALL
            .into_iter()
            .filter(|d| d.is_copied())
            .collect();
        assert_eq!(
            copied,
            [
                BroCopyData::Profile,
                BroCopyData::Avatar,
                BroCopyData::Skills,
                BroCopyData::RuntimeSetting,
                BroCopyData::Routines
            ]
        );
        for d in [
            BroCopyData::Conversations,
            BroCopyData::Memory,
            BroCopyData::Secrets,
            BroCopyData::ComputerAccess,
            BroCopyData::Triggers,
            BroCopyData::WebhookSecrets,
            BroCopyData::GroupMemberships,
            BroCopyData::UserPreferences,
        ] {
            assert!(!d.is_copied(), "{d:?}");
        }
        let paused = BRO_COPY_ROUTINE_PAUSED;
        assert!(paused);
    }

    #[test]
    fn copied_skill_gets_a_free_valid_slug() {
        assert_eq!(copied_skill_slug("report", ["report"]), "report-2");
        assert_eq!(
            copied_skill_slug("report", ["report", "report-2"]),
            "report-3"
        );
        let long = format!("{}-{}", "a".repeat(61), "bb");
        let copied = copied_skill_slug(&long, [long.as_str()]);
        assert_eq!(crate::parse_skill_slug(&copied), Some(copied.as_str()));
        assert!(copied.ends_with("-2"));
    }

    #[test]
    fn only_queued_or_running_tasks_block_deletion() {
        assert!(bro_delete_blocked_by(TaskState::Queued));
        assert!(bro_delete_blocked_by(TaskState::Running));
        assert!(!bro_delete_blocked_by(TaskState::Blocked));
        assert!(!bro_delete_blocked_by(TaskState::Done));
    }

    #[test]
    fn soft_deleted_bro_releases_its_name() {
        assert_eq!(BRO_ACTIVE_NAME_PREDICATE, "deleted_at IS NULL");
        let rows = [("bro", true), ("bro 2", false), ("bro 3", true)];
        let names: Vec<_> = active_bro_names(rows).collect();
        assert_eq!(names, ["bro 2"]);
        assert_eq!(crate::next_bro_name(active_bro_names(rows)), "bro");
    }

    #[test]
    fn bro_contact_error_codes_are_mapped() {
        for (text, code, name) in [
            (host_text::BRO_NOT_FOUND, "bro_not_found", "BRO_NOT_FOUND"),
            (
                host_text::BRO_HAS_ACTIVE_TASKS,
                "bro_has_active_tasks",
                "BRO_HAS_ACTIVE_TASKS",
            ),
            (
                host_text::BRO_DESCRIPTION_TOO_LONG,
                "bro_description_too_long",
                "BRO_DESCRIPTION_TOO_LONG",
            ),
            (
                host_text::TOKEN_REJECTED,
                "token_rejected",
                "TOKEN_REJECTED",
            ),
        ] {
            assert_eq!(code_for_message(text), Some(code));
            assert_eq!(ERROR_CODES.iter().filter(|(_, c)| *c == code).count(), 1);
            assert!(host_text::HOST_UI_STRINGS.contains(&(name, text)));
        }
        assert_eq!(crate::FORBIDDEN_NOT_BRO_OWNER, "not_bro_owner");
    }

    #[test]
    fn paused_and_reserved_bro_errors_are_mapped() {
        for (text, code, name) in [
            (host_text::BRO_PAUSED, "bro_paused", "BRO_PAUSED"),
            (
                host_text::BRO_ID_RESERVED,
                "bro_id_reserved",
                "BRO_ID_RESERVED",
            ),
        ] {
            assert_eq!(code_for_message(text), Some(code));
            assert_eq!(ERROR_CODES.iter().filter(|(_, c)| *c == code).count(), 1);
            assert!(host_text::HOST_UI_STRINGS.contains(&(name, text)));
        }
    }

    #[test]
    fn copied_bro_name_uses_original_and_avoids_active_collisions() {
        assert_eq!(copied_bro_name("Bob", ["Bob"]), "Bob 副本");
        assert_eq!(copied_bro_name("Bob", ["Bob", "Bob 副本"]), "Bob 副本 2");
        assert_eq!(
            copied_bro_name("Bob", ["Bob 副本", "Bob 副本 2"]),
            "Bob 副本 3"
        );
        let rows = [("Bob 副本", true), ("Bob 副本 2", false)];
        assert_eq!(copied_bro_name("Bob", active_bro_names(rows)), "Bob 副本");
        assert_eq!(copied_bro_name("Bob 副本", []), "Bob 副本 副本");
    }

    #[test]
    fn copied_bro_name_truncates_base_to_limit() {
        let long = "字".repeat(crate::BRO_NAME_MAX);
        let first = copied_bro_name(&long, []);
        assert_eq!(first, format!("{} 副本", "字".repeat(61)));
        let second = copied_bro_name(&long, [first.as_str()]);
        assert_eq!(second, format!("{} 副本 2", "字".repeat(59)));
        assert!(second.chars().count() <= crate::BRO_NAME_MAX);

        let spaced = format!("{} {}", "a".repeat(60), "b".repeat(3));
        assert_eq!(
            copied_bro_name(&spaced, []),
            format!("{} 副本", "a".repeat(60))
        );

        let mut taken = vec![first];
        for n in 2..=9 {
            taken.push(format!("{} 副本 {n}", "字".repeat(59)));
        }
        assert_eq!(
            copied_bro_name(&long, taken.iter().map(String::as_str)),
            format!("{} 副本 10", "字".repeat(58))
        );
    }

    #[test]
    fn prefs_list_includes_visible_bros_and_reserves_prefs_id() {
        let owner = BroAccess {
            exists: true,
            is_owner: true,
            ..Default::default()
        };
        let shared = BroAccess {
            exists: true,
            shares_group: true,
            ..Default::default()
        };
        let hidden = BroAccess {
            exists: true,
            ..Default::default()
        };
        let deleted = BroAccess {
            deleted: true,
            ..owner
        };
        let prefs = [
            BroPrefsEntry::for_caller("b-1", owner, Some((true, false))),
            BroPrefsEntry::for_caller("b-2", shared, None),
            BroPrefsEntry::for_caller("b-3", hidden, Some((true, true))),
            BroPrefsEntry::for_caller("b-4", deleted, None),
        ]
        .into_iter()
        .flatten()
        .collect();
        let list = BroPrefsList { prefs };
        let v = serde_json::to_value(&list).unwrap();
        assert_eq!(
            v,
            json!({"prefs":[
                {"broId":"b-1","pinned":true,"hidden":false},
                {"broId":"b-2","pinned":false,"hidden":false}
            ]})
        );
        assert_eq!(serde_json::from_value::<BroPrefsList>(v).unwrap(), list);
        let defaults: BroPrefsEntry = serde_json::from_value(json!({"broId":"b-2"})).unwrap();
        assert!(!defaults.pinned && !defaults.hidden);
        assert_eq!(BRO_PREFS_LIST_PATH, "/api/bros/prefs");
        assert!(is_reserved_bro_id("prefs"));
        assert!(is_reserved_bro_id(" prefs "));
        assert!(!is_reserved_bro_id("Prefs"));
        assert!(!is_reserved_bro_id("prefs-2"));
    }

    #[test]
    fn deleting_bro_cancels_blocked_tasks_as_done_with_reason() {
        assert_eq!(
            task_after_bro_delete(TaskState::Blocked),
            (TaskState::Done, Some("bro_deleted"))
        );
        assert_eq!(
            task_after_bro_delete(TaskState::Done),
            (TaskState::Done, None)
        );
        for state in [TaskState::Queued, TaskState::Running] {
            assert!(bro_delete_blocked_by(state));
            assert_eq!(task_after_bro_delete(state), (state, None));
        }
        let c = TaskCancellation {
            canceled_reason: Some(TASK_CANCELED_BRO_DELETED.into()),
        };
        assert_eq!(
            serde_json::to_value(&c).unwrap(),
            json!({"canceledReason":"bro_deleted"})
        );
        assert_eq!(
            serde_json::to_value(TaskCancellation::default()).unwrap(),
            json!({})
        );
        assert_eq!(
            serde_json::from_value::<TaskCancellation>(json!({})).unwrap(),
            TaskCancellation::default()
        );
    }
}
