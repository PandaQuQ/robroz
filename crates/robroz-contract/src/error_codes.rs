//! Stable machine `code` for every host error body. The host text in `error`
//! (and `message`) is for logs only: a client renders its own copy from
//! `code` (and `reason` on the approval 403) through its i18n.
//!
//! [`code_for_message`] maps each fixed host error text to its code. An error
//! text with runtime content (a validator message that embeds a value, an
//! upstream error) has no entry: [`fallback_code`] gives the code for its
//! HTTP status instead, so a 4xx/5xx body always has a `code`.
//!
//! Codes are the lower-case name of the `host_text` constant, for example
//! `group_not_found` for [`host_text::GROUP_NOT_FOUND`]. Existing codes never
//! change meaning; new ones may be added.

use crate::host_text;

/// Fixed host error text and its `code`.
pub const ERROR_CODES: &[(&str, &str)] = &[
    (host_text::GROUP_NOT_FOUND, "group_not_found"),
    (host_text::BOT_NOT_IN_GROUP, "bot_not_in_group"),
    (host_text::NEED_TEXT, "need_text"),
    (host_text::NEED_NAME, "need_name"),
    (host_text::NEED_TITLE, "need_title"),
    (host_text::NEED_INSTRUCTION, "need_instruction"),
    (host_text::NEED_URL, "need_url"),
    (host_text::NEED_MODEL_NAME, "need_model_name"),
    (host_text::NEED_COMMAND, "need_command"),
    (host_text::NEED_SECRET_NAME, "need_secret_name"),
    (host_text::NEED_SECRET_VALUE, "need_secret_value"),
    (host_text::NEED_RULE, "need_rule"),
    (host_text::NEED_ACTION, "need_action"),
    (host_text::NEED_SEARXNG_URL, "need_searxng_url"),
    (host_text::BAD_REQUEST_FORMAT, "bad_request_format"),
    (host_text::BODY_NOT_JSON, "body_not_json"),
    (host_text::BODY_INVALID, "body_invalid"),
    (host_text::NOTHING_TO_CHANGE, "nothing_to_change"),
    (host_text::DATABASE_ERROR, "database_error"),
    (host_text::ALREADY_ANSWERED, "already_answered"),
    (host_text::SINCE_INVALID, "since_invalid"),
    (host_text::READ_AT_INVALID, "read_at_invalid"),
    (host_text::URL_NEEDS_HTTP, "url_needs_http"),
    (host_text::KEY_EMPTY, "key_empty"),
    (host_text::KEY_HAS_WHITESPACE, "key_has_whitespace"),
    (host_text::ARGS_INVALID, "args_invalid"),
    (host_text::MCP_URL_HAS_SECRET, "mcp_url_has_secret"),
    (host_text::MCP_ARGS_HAVE_SECRET, "mcp_args_have_secret"),
    (host_text::BAD_SCOPE, "bad_scope"),
    (host_text::BAD_STATUS, "bad_status"),
    (host_text::BAD_MEMORY_KIND, "bad_memory_kind"),
    (host_text::BAD_MESSAGE_KIND, "bad_message_kind"),
    (host_text::BAD_SLUG, "bad_slug"),
    (host_text::BAD_CRON, "bad_cron"),
    (host_text::BAD_TRANSPORT, "bad_transport"),
    (host_text::BAD_SEARCH_PROVIDER, "bad_search_provider"),
    (host_text::TOKEN_REJECTED, "token_rejected"),
    (host_text::NAME_TOO_LONG, "name_too_long"),
    (host_text::INVALID_AVATAR, "invalid_avatar"),
    (host_text::NAME_MAX_80, "name_max_80"),
    (host_text::NAME_ONE_LINE, "name_one_line"),
    (host_text::NAME_TAKEN, "name_taken"),
    (host_text::TITLE_TOO_LONG, "title_too_long"),
    (host_text::INSTRUCTION_TOO_LONG, "instruction_too_long"),
    (host_text::MEMORY_TOO_LONG, "memory_too_long"),
    (host_text::PROFILE_MEMORY_FULL, "profile_memory_full"),
    (host_text::PROFILE_SCOPE_KIND, "profile_scope_kind"),
    (host_text::SUMMARY_ONE_LINE, "summary_one_line"),
    (host_text::RULE_ONE_LINE, "rule_one_line"),
    (host_text::COMMAND_INVALID, "command_invalid"),
    (host_text::SECRET_NAME_MAX, "secret_name_max"),
    (host_text::SECRET_NAME_WHITESPACE, "secret_name_whitespace"),
    (host_text::SLUG_TAKEN, "slug_taken"),
    (host_text::SKILL_SCRIPT_NOT_FOUND, "skill_script_not_found"),
    (host_text::BAD_SKILL_SCRIPT_NAME, "bad_skill_script_name"),
    (
        host_text::BAD_SKILL_SCRIPT_RUNTIME,
        "bad_skill_script_runtime",
    ),
    (host_text::SKILL_SCRIPT_TOO_LARGE, "skill_script_too_large"),
    (host_text::SKILL_SCRIPTS_LIMIT, "skill_scripts_limit"),
    (host_text::THREAD_NOT_FOUND, "thread_not_found"),
    (host_text::BAD_THREAD_ROOT, "bad_thread_root"),
    (host_text::TOO_MANY_IMAGES, "too_many_images"),
    (host_text::IMAGE_TOO_LARGE, "image_too_large"),
    (host_text::UNSUPPORTED_IMAGE_TYPE, "unsupported_image_type"),
    (
        host_text::IMAGE_ATTACHMENT_NOT_FOUND,
        "image_attachment_not_found",
    ),
    (
        host_text::SECRET_REQUEST_NOT_FOUND,
        "secret_request_not_found",
    ),
    (
        host_text::SECRET_REQUEST_ALREADY_ANSWERED,
        "secret_request_already_answered",
    ),
    (host_text::SECRET_VALUE_REQUIRED, "secret_value_required"),
    (host_text::MCP_PROPOSAL_NOT_FOUND, "mcp_proposal_not_found"),
    (
        host_text::MCP_PROPOSAL_ALREADY_ANSWERED,
        "mcp_proposal_already_answered",
    ),
    (host_text::UNSUPPORTED_AUDIO_TYPE, "unsupported_audio_type"),
    (host_text::AUDIO_TOO_LARGE, "audio_too_large"),
    (host_text::AUDIO_TOO_LONG, "audio_too_long"),
    (
        host_text::TRANSCRIPTION_UNAVAILABLE,
        "transcription_unavailable",
    ),
    (
        host_text::SCHEDULE_RUN_IN_PROGRESS,
        "schedule_run_in_progress",
    ),
    (host_text::TASK_NOT_RERUNNABLE, "task_not_rerunnable"),
    (
        host_text::ROUTINE_PROPOSAL_NOT_FOUND,
        "routine_proposal_not_found",
    ),
    (
        host_text::ROUTINE_PROPOSAL_ALREADY_ANSWERED,
        "routine_proposal_already_answered",
    ),
    (host_text::ROUTINE_PROPOSAL_STALE, "routine_proposal_stale"),
    (host_text::TRIGGER_NOT_FOUND, "trigger_not_found"),
    (host_text::TRIGGER_DISABLED, "trigger_disabled"),
    (host_text::QUIET_HOURS_INVALID, "quiet_hours_invalid"),
    (host_text::WEBHOOK_BAD_SIGNATURE, "webhook_bad_signature"),
    (
        host_text::WEBHOOK_TIMESTAMP_OUTSIDE_WINDOW,
        "webhook_timestamp_outside_window",
    ),
    (host_text::WEBHOOK_REPLAY, "webhook_replay"),
    (host_text::WEBHOOK_BODY_TOO_LARGE, "webhook_body_too_large"),
    (host_text::GROUP_WORKDIR_INVALID, "group_workdir_invalid"),
    (host_text::DRAFT_NOT_FOUND, "draft_not_found"),
    (host_text::DRAFT_STALE, "draft_stale"),
    (
        host_text::DRAFT_ALREADY_FINALIZED,
        "draft_already_finalized",
    ),
    (host_text::NOT_ADMIN, "not_admin"),
    (host_text::USER_NOT_FOUND, "user_not_found"),
    (host_text::TOKEN_NOT_FOUND, "token_not_found"),
    (host_text::USER_NAME_TAKEN, "user_name_taken"),
    (host_text::NOT_TOKEN_OWNER, "not_token_owner"),
    (host_text::TOKEN_LIMIT_REACHED, "token_limit_reached"),
    (host_text::BRO_NOT_FOUND, "bro_not_found"),
    (host_text::BRO_HAS_ACTIVE_TASKS, "bro_has_active_tasks"),
    (
        host_text::BRO_DESCRIPTION_TOO_LONG,
        "bro_description_too_long",
    ),
    (host_text::BRO_PAUSED, "bro_paused"),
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
    (host_text::FALLBACK_TEXT_REQUIRED, "fallback_text_required"),
    (host_text::FALLBACK_TEXT_TOO_LONG, "fallback_text_too_long"),
    (host_text::GALLERY_ITEMS_COUNT, "gallery_items_count"),
    (host_text::GALLERY_ALT_REQUIRED, "gallery_alt_required"),
    (host_text::GALLERY_ALT_TOO_LONG, "gallery_alt_too_long"),
    (
        host_text::GALLERY_CAPTION_TOO_LONG,
        "gallery_caption_too_long",
    ),
    (host_text::GALLERY_TITLE_TOO_LONG, "gallery_title_too_long"),
    (
        host_text::GALLERY_IMAGE_DUPLICATE,
        "gallery_image_duplicate",
    ),
    (
        host_text::OPTION_BOARD_QUESTION_REQUIRED,
        "option_board_question_required",
    ),
    (
        host_text::OPTION_BOARD_QUESTION_TOO_LONG,
        "option_board_question_too_long",
    ),
    (
        host_text::OPTION_BOARD_OPTIONS_COUNT,
        "option_board_options_count",
    ),
    (
        host_text::OPTION_BOARD_OPTION_INVALID,
        "option_board_option_invalid",
    ),
    (
        host_text::OPTION_BOARD_LABEL_INVALID,
        "option_board_label_invalid",
    ),
    (
        host_text::OPTION_BOARD_OPTION_DUPLICATE,
        "option_board_option_duplicate",
    ),
    (host_text::OPTION_BOARD_NOT_FOUND, "option_board_not_found"),
    (
        host_text::OPTION_BOARD_ALREADY_ANSWERED,
        "option_board_already_answered",
    ),
    (
        host_text::OPTION_BOARD_ANSWER_INVALID,
        "option_board_answer_invalid",
    ),
    (host_text::PUSH_ENDPOINT_TOO_LONG, "push_endpoint_too_long"),
    (host_text::PUSH_ENDPOINT_INVALID, "push_endpoint_invalid"),
    (
        host_text::PUSH_ENDPOINT_FORBIDDEN,
        "push_endpoint_forbidden",
    ),
    (host_text::PUSH_KEYS_INVALID, "push_keys_invalid"),
    (
        host_text::PUSH_EXPIRATION_INVALID,
        "push_expiration_invalid",
    ),
    (
        host_text::PUSH_SUBSCRIPTION_NOT_FOUND,
        "push_subscription_not_found",
    ),
    (
        host_text::PUSH_SUBSCRIPTION_CONFLICT,
        "push_subscription_conflict",
    ),
    (
        host_text::PUSH_SUBSCRIPTION_LIMIT_REACHED,
        "push_subscription_limit_reached",
    ),
    (
        host_text::PUSH_USER_RECORD_MISSING,
        "push_user_record_missing",
    ),
    (host_text::BRO_ID_RESERVED, "bro_id_reserved"),
    (host_text::UNKNOWN_BRO, "unknown_bro"),
    (host_text::TASK_NOT_FOUND, "task_not_found"),
    (host_text::APPROVAL_NOT_FOUND, "approval_not_found"),
    (host_text::APPROVAL_VANISHED, "approval_vanished"),
    (host_text::CONFIRM_CARD_NOT_FOUND, "confirm_card_not_found"),
    (host_text::CHOICE_CARD_NOT_FOUND, "choice_card_not_found"),
    (host_text::MEMORY_NOT_FOUND, "memory_not_found"),
    (host_text::SKILL_NOT_FOUND, "skill_not_found"),
    (host_text::RULE_NOT_FOUND, "rule_not_found"),
    (host_text::ROUTINE_NOT_FOUND, "routine_not_found"),
    (host_text::MCP_SERVER_NOT_FOUND, "mcp_server_not_found"),
    (
        host_text::MCP_NOT_ENABLED_IN_GROUP,
        "mcp_not_enabled_in_group",
    ),
    (host_text::MCP_STDIO_ONLY_APPROVE, "mcp_stdio_only_approve"),
    (host_text::DM_ONE_BRO, "dm_one_bro"),
    (host_text::NOT_GROUP_CREATOR, "not_group_creator"),
    (host_text::NOT_GROUP_MEMBER, "not_group_member"),
    (host_text::GROUP_IS_DM, "group_is_dm"),
    (host_text::ACTION_NOT_SUPPORTED, "action_not_supported"),
    (host_text::ACTION_HOST_ONLY, "action_host_only"),
    (
        host_text::APPROVE_CONTINUE_MARKER_FAILED,
        "approve_continue_marker_failed",
    ),
    (
        host_text::APPROVE_TAKEOVER_MARKER_FAILED,
        "approve_takeover_marker_failed",
    ),
    (host_text::RESUME_NO_INTENT, "resume_no_intent"),
    (host_text::RESUME_MARKER_FAILED, "resume_marker_failed"),
    (host_text::RESUME_NEEDS_APPROVAL, "resume_needs_approval"),
    (host_text::CANT_RESUME, "cant_resume"),
    (host_text::CHOICE_OPTION_COUNT, "choice_option_count"),
    (host_text::CHOICE_ONE_RECOMMENDED, "choice_one_recommended"),
    (host_text::CHOICE_OPTION_EMPTY, "choice_option_empty"),
    (host_text::CHOICE_DUPLICATE, "choice_duplicate"),
    (
        host_text::CHOICE_PICK_AT_LEAST_ONE,
        "choice_pick_at_least_one",
    ),
    (host_text::CHOICE_PICK_ONLY_ONE, "choice_pick_only_one"),
    (host_text::CHOICE_NO_SUCH_OPTION, "choice_no_such_option"),
    (host_text::CHOICE_ALREADY_PICKED, "choice_already_picked"),
    (crate::NOT_BRO_OWNER, "not_bro_owner"),
    (crate::MCP_COMMAND_NOT_APPROVED, "command_not_approved"),
];

/// 503 from `GET /api/groups/{id}/stream` when `ROBROZ_SSE_MAX_STREAMS`
/// streams are already open across all groups (PR-C2; in the contract since
/// contract-v0.3.1). The response has `Retry-After` in seconds; wait that
/// long and reconnect with `Last-Event-ID`. `error` is English host text for
/// logs only.
pub const TOO_MANY_STREAMS: &str = "too_many_streams";

/// v0.3 codes (#227 to #231). They sit beside [`TOO_MANY_STREAMS`], not in
/// [`ERROR_CODES`]: the host sends them with English `error` text for logs
/// only, and the client renders its own copy from `code`. The existing codes
/// `group_not_found`, `bot_not_in_group`, `task_not_found`, `bad_slug` and
/// `slug_taken` are reused where they fit.
pub mod v03 {
    /// 404: no queued message with that id in this host (#227).
    pub const QUEUE_ITEM_NOT_FOUND: &str = "queue_item_not_found";
    /// 409: the message is no longer `queued` (already sent or removed) (#227).
    pub const QUEUE_ITEM_NOT_QUEUED: &str = "queue_item_not_queued";
    /// 409: `Say.appendToTaskId` names a task that is `done`, is not visible
    /// in this conversation, or is not found (#227).
    pub const APPEND_TARGET_CLOSED: &str = "append_target_closed";
    /// 404: no hand-off with that id in this group (#228).
    pub const HANDOFF_NOT_FOUND: &str = "handoff_not_found";
    /// 409: `compact` while the bro has a `queued` or `running` task here (#229).
    pub const BRO_BUSY: &str = "bro_busy";
    /// 400: `from` / `to` is not a `YYYY-MM-DD` date, `from` is after `to`, or
    /// the range is over `USAGE_RANGE_MAX_DAYS` (#230).
    pub const BAD_USAGE_RANGE: &str = "bad_usage_range";
    /// 400: `groupBy` is empty, has an unknown name or repeats one (#230).
    pub const BAD_USAGE_GROUP_BY: &str = "bad_usage_group_by";
    /// 400: `seqs` is empty or names a step the task does not have (#231).
    pub const BAD_STEP_SELECTION: &str = "bad_step_selection";
    /// 409: the task has no recorded steps to save (#231).
    pub const NO_RECORDED_STEPS: &str = "no_recorded_steps";

    /// Every v0.3 code.
    pub const ALL: [&str; 9] = [
        QUEUE_ITEM_NOT_FOUND,
        QUEUE_ITEM_NOT_QUEUED,
        APPEND_TARGET_CLOSED,
        HANDOFF_NOT_FOUND,
        BRO_BUSY,
        BAD_USAGE_RANGE,
        BAD_USAGE_GROUP_BY,
        BAD_STEP_SELECTION,
        NO_RECORDED_STEPS,
    ];
}

/// The code for a fixed host error text, if it has one.
pub fn code_for_message(message: &str) -> Option<&'static str> {
    ERROR_CODES
        .iter()
        .find(|(text, _)| *text == message)
        .map(|(_, code)| *code)
}

/// The code for an error with no entry in [`ERROR_CODES`], by HTTP status.
pub fn fallback_code(status: u16) -> &'static str {
    match status {
        400 => "bad_request",
        401 => "unauthorized",
        403 => "forbidden",
        404 => "not_found",
        409 => "conflict",
        413 => "payload_too_large",
        422 => "unprocessable",
        502 => "bad_gateway",
        s if s >= 500 => "internal_error",
        _ => "bad_request",
    }
}

/// Codes for a request the host rejects before any handler runs: a body
/// that is not JSON or does not fit the endpoint, a wrong `Content-Type`, or
/// a path or query that does not parse (#179). The HTTP status is axum's:
/// 400 for syntax, path and query, 415 for the content type, 413 for a body
/// over the limit, 422 for a body that is JSON but has the wrong shape.
pub mod rejection {
    /// 400: the body is not valid JSON (syntax error or cut short).
    pub const INVALID_JSON: &str = "invalid_json";
    /// 422: a required field is missing.
    pub const MISSING_FIELD: &str = "missing_field";
    /// 422: a field holds a value that is not one of the allowed names.
    pub const INVALID_ENUM: &str = "invalid_enum";
    /// 422: a field the endpoint does not accept.
    pub const UNKNOWN_FIELD: &str = "unknown_field";
    /// 422: a field has the wrong type or an invalid value.
    pub const INVALID_FIELD: &str = "invalid_field";
    /// 415: the request is not `Content-Type: application/json`.
    pub const UNSUPPORTED_MEDIA_TYPE: &str = "unsupported_media_type";
    /// 413: the body is over the size limit.
    pub const BODY_TOO_LARGE: &str = "body_too_large";
    /// 400: the body could not be read.
    pub const INVALID_BODY: &str = "invalid_body";
    /// 400: a path segment does not parse (for example a bad id).
    pub const INVALID_PATH: &str = "invalid_path";
    /// 400: the query string does not parse.
    pub const INVALID_QUERY: &str = "invalid_query";

    /// Every rejection code.
    pub const ALL: [&str; 10] = [
        INVALID_JSON,
        MISSING_FIELD,
        INVALID_ENUM,
        UNKNOWN_FIELD,
        INVALID_FIELD,
        UNSUPPORTED_MEDIA_TYPE,
        BODY_TOO_LARGE,
        INVALID_BODY,
        INVALID_PATH,
        INVALID_QUERY,
    ];
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn every_code_is_snake_case_and_unique() {
        let mut texts = HashSet::new();
        let mut codes = HashSet::new();
        for (text, code) in ERROR_CODES {
            assert!(
                !code.is_empty()
                    && code
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{code}"
            );
            assert!(texts.insert(*text), "two codes for one text: {text}");
            assert!(codes.insert(*code), "two texts for one code: {code}");
        }
    }

    #[test]
    fn rejection_codes_are_snake_case_unique_and_not_host_text_codes() {
        let mut seen = HashSet::new();
        for code in rejection::ALL {
            assert!(
                code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "{code}"
            );
            assert!(seen.insert(code), "{code}");
            assert!(
                ERROR_CODES.iter().all(|(_, c)| *c != code),
                "{code} clashes with a host text code"
            );
        }
    }

    #[test]
    fn v03_codes_are_snake_case_unique_and_do_not_clash() {
        let mut seen = HashSet::new();
        for code in v03::ALL {
            assert!(
                code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "{code}"
            );
            assert!(seen.insert(code), "{code}");
            assert!(ERROR_CODES.iter().all(|(_, c)| *c != code), "{code}");
            assert!(!rejection::ALL.contains(&code), "{code}");
            assert_ne!(code, TOO_MANY_STREAMS);
        }
    }

    #[test]
    fn too_many_streams_is_its_own_code() {
        assert_eq!(TOO_MANY_STREAMS, "too_many_streams");
        assert!(ERROR_CODES.iter().all(|(_, c)| *c != TOO_MANY_STREAMS));
        assert!(!rejection::ALL.contains(&TOO_MANY_STREAMS));
        assert_ne!(fallback_code(503), TOO_MANY_STREAMS);
    }

    #[test]
    fn a_fixed_text_maps_to_its_code() {
        assert_eq!(
            code_for_message(host_text::GROUP_NOT_FOUND),
            Some("group_not_found")
        );
        assert_eq!(
            code_for_message(host_text::TOKEN_REJECTED),
            Some("token_rejected")
        );
        assert_eq!(
            code_for_message(crate::NOT_BRO_OWNER),
            Some("not_bro_owner")
        );
        assert_eq!(code_for_message("something dynamic: 42"), None);
    }

    #[test]
    fn every_fallback_code_is_snake_case() {
        for status in [400u16, 401, 403, 404, 409, 413, 422, 500, 502, 503, 418] {
            let code = fallback_code(status);
            assert!(
                code.bytes().all(|b| b.is_ascii_lowercase() || b == b'_'),
                "{code}"
            );
        }
        assert_eq!(fallback_code(404), "not_found");
        assert_eq!(fallback_code(500), "internal_error");
    }

    #[test]
    fn a_code_is_the_lower_case_name_of_its_host_text_constant() {
        for (text, code) in ERROR_CODES {
            if let Some((name, _)) = host_text::HOST_UI_STRINGS.iter().find(|(_, t)| t == text) {
                assert_eq!(name.to_lowercase(), *code, "{text}");
            }
        }
        for name in [
            "GROUP_NOT_FOUND",
            "NEED_TEXT",
            "DATABASE_ERROR",
            "CANT_RESUME",
        ] {
            let (_, text) = host_text::HOST_UI_STRINGS
                .iter()
                .find(|(n, _)| *n == name)
                .unwrap_or_else(|| panic!("{name} not in HOST_UI_STRINGS"));
            assert!(code_for_message(text).is_some(), "{name}");
        }
    }
}
