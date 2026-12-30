//! Contract-v0.4.14 additive contract: in-chat generic components, first two
//! card kinds: the gallery (画廊) and the option board (选项板)
//! (roadmap "之后 3：对话里的通用组件").
//!
//! Add-only. No existing type, field, variant, route or error changes, so
//! existing host code still compiles in the contract pull request.
//!
//! # Old clients
//!
//! A client pinned to contract-v0.4.13 or older decodes [`crate::Event`],
//! which is internally tagged on `type` and has no catch-all variant. A new
//! event `type` therefore fails to decode. `GET /api/groups/{id}/events` is
//! decoded per item and the group SSE stream per frame, so an unknown type is
//! dropped there and the old client shows nothing. The thread endpoint
//! `GET /api/groups/{id}/threads/{rootMessageId}` is decoded as a whole
//! [`crate::v045::ThreadEvents`] (`events: Vec<Event>`), so one unknown type
//! fails the whole thread page. v0.4.13 solved this for `delegation` by
//! keeping that event out of thread responses; a card that must be readable
//! inside a thread cannot do that.
//!
//! So a v0.4.14 card is NOT a new event type. It is an ordinary `delivery`
//! event, which is how a bro's replies already appear. Its `summary` is a
//! required, non-empty `fallbackText`, its top-level `botId` and `botName`
//! attribute it to the bro, and one additive optional field, `component`,
//! holds the structured card. Old clients decode it as `Event::Delivery`,
//! ignore the unknown `component` field, and render `summary` as plain text
//! attributed to `botName` on every endpoint, thread pages included. New
//! clients read `component` with [`component_of`] and render
//! the card instead of `summary`. See `docs/api.md`, "v0.4.14 additions".

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::clean_answered_by;
use crate::v045::ImageAttachment;

/// The additive field on a `delivery` event that carries a v0.4.14 card.
pub const COMPONENT_FIELD: &str = "component";

/// The `component.kind` of a gallery card.
pub const COMPONENT_KIND_GALLERY: &str = "gallery";
/// The `component.kind` of an option board card.
pub const COMPONENT_KIND_OPTION_BOARD: &str = "option_board";

/// Longest `fallbackText`, in Unicode scalar values. It is also the delivery `summary`.
pub const COMPONENT_FALLBACK_TEXT_MAX: usize = 4000;

/// Fewest images on a gallery card.
pub const GALLERY_ITEMS_MIN: usize = 1;
/// Most images on a gallery card. Same number as
/// [`crate::v045::IMAGE_ATTACHMENTS_PER_MESSAGE_MAX`].
pub const GALLERY_ITEMS_MAX: usize = 9;
/// Longest gallery `title`, in Unicode scalar values.
pub const GALLERY_TITLE_MAX: usize = 80;
/// Longest item `alt`, in Unicode scalar values. Same number as
/// [`crate::v045::IMAGE_ATTACHMENT_ALT_MAX`].
pub const GALLERY_ALT_MAX: usize = 200;
/// Longest item `caption`, in Unicode scalar values.
pub const GALLERY_CAPTION_MAX: usize = 200;

/// Longest option board `question`, in Unicode scalar values.
pub const OPTION_BOARD_QUESTION_MAX: usize = 200;
/// Fewest options on an option board.
pub const OPTION_BOARD_OPTIONS_MIN: usize = 2;
/// Most options on an option board. The existing choice card allows 2 to 4.
pub const OPTION_BOARD_OPTIONS_MAX: usize = 10;
/// Longest option `id`, in Unicode scalar values.
pub const OPTION_BOARD_OPTION_ID_MAX: usize = 64;
/// Shortest option `label`, in Unicode scalar values.
pub const OPTION_BOARD_OPTION_LABEL_MIN: usize = 1;
/// Longest option `label`, in Unicode scalar values.
pub const OPTION_BOARD_OPTION_LABEL_MAX: usize = 80;
/// Longest option `description`, in Unicode scalar values.
pub const OPTION_BOARD_OPTION_DESCRIPTION_MAX: usize = 200;

/// Value of `followUpSkipped`: the bro that posted the board is paused.
pub const FOLLOW_UP_SKIPPED_BRO_PAUSED: &str = "bro_paused";

/// Prefix of a gallery directive line in a bro's own final output.
pub const GALLERY_LINE_PREFIX: &str = "robroz-gallery:";
/// Prefix of an option board directive line in a bro's own final output.
pub const OPTION_BOARD_LINE_PREFIX: &str = "robroz-option-board:";

/// One image on a gallery card: an [`ImageAttachment`] uploaded to the same
/// group, plus the card's required `alt` and an optional `caption`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GalleryItem {
    /// The attachment. `url` is the host-relative authenticated path
    /// `/api/groups/{groupId}/attachments/images/{id}`.
    pub image: ImageAttachment,
    /// Required, non-empty. Shown when the image cannot be loaded, and read
    /// by screen readers.
    pub alt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
}

/// One option on an option board. `id` is what comes back in `answer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OptionBoardOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// The structured card in the `component` field of a `delivery` event.
///
/// Internally tagged on `kind`. A kind this client does not know decodes as
/// [`Component::Unknown`]; the client then renders `summary` as plain text.
/// The host never emits `Unknown`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum Component {
    #[serde(rename = "gallery")]
    Gallery {
        /// Required, non-empty, equal to the event's `summary`.
        fallback_text: String,
        bot_id: String,
        bot_name: String,
        /// The task whose bro posted the card, when a task posted it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        items: Vec<GalleryItem>,
    },
    #[serde(rename = "option_board")]
    OptionBoard {
        /// Required, non-empty, equal to the event's `summary`. After an answer
        /// the host rewrites both to include the chosen labels.
        fallback_text: String,
        bot_id: String,
        bot_name: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        task_id: Option<String>,
        question: String,
        options: Vec<OptionBoardOption>,
        /// `false`: exactly one option. `true`: one or more.
        #[serde(default)]
        multi: bool,
        /// Chosen option ids, in the order the answer sent them. `null`
        /// until answered.
        #[serde(default)]
        answer: Option<Vec<String>>,
        /// RFC 3339. `null` until answered.
        #[serde(default)]
        answered_at: Option<String>,
        /// The `answeredBy` sent with the answer, else `null`.
        #[serde(default)]
        answered_by: Option<String>,
        /// The user who answered. Absent until answered.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answered_by_user_id: Option<String>,
    },
    /// A component kind this client does not recognise. Render `summary`.
    #[serde(other)]
    Unknown,
}

impl Component {
    /// The `fallbackText`, or `None` for [`Component::Unknown`].
    pub fn fallback_text(&self) -> Option<&str> {
        match self {
            Self::Gallery { fallback_text, .. } | Self::OptionBoard { fallback_text, .. } => {
                Some(fallback_text)
            }
            Self::Unknown => None,
        }
    }

    /// The bro that posted the card, or `None` for [`Component::Unknown`].
    pub fn bot_id(&self) -> Option<&str> {
        match self {
            Self::Gallery { bot_id, .. } | Self::OptionBoard { bot_id, .. } => Some(bot_id),
            Self::Unknown => None,
        }
    }
}

/// What a v0.4.14 client found in the `component` field of one event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComponentRead {
    /// No `component` field: an ordinary event.
    Absent,
    /// A gallery or option board that passed [`component_matches_summary`].
    Card(Box<Component>),
    /// A `component` this client cannot use: an unknown `kind`, malformed
    /// JSON, an event that is not a delivery, an empty `fallbackText`, or a
    /// `fallbackText` that differs from `summary`. Render the event as the
    /// old client does (plain `summary` for a delivery).
    Unusable,
}

/// Reads the `component` of one raw event (one item of `events`, one SSE
/// frame, or one item of a thread response). Never fails: anything it cannot
/// use is [`ComponentRead::Unusable`], so the client falls back to text.
pub fn component_of(raw_event: &Value) -> ComponentRead {
    let Some(component) = raw_event.get(COMPONENT_FIELD) else {
        return ComponentRead::Absent;
    };
    if raw_event.get("type").and_then(Value::as_str) != Some("delivery") {
        return ComponentRead::Unusable;
    }
    let Ok(card) = serde_json::from_value::<Component>(component.clone()) else {
        return ComponentRead::Unusable;
    };
    let summary = raw_event
        .get("summary")
        .and_then(Value::as_str)
        .unwrap_or("");
    if card == Component::Unknown || !component_matches_summary(&card, summary) {
        return ComponentRead::Unusable;
    }
    ComponentRead::Card(Box::new(card))
}

/// The host invariant: `fallbackText` is non-empty after trimming and equal
/// to the delivery `summary`.
pub fn component_matches_summary(card: &Component, summary: &str) -> bool {
    match card.fallback_text() {
        Some(text) => !text.trim().is_empty() && text == summary,
        None => false,
    }
}

/// A v0.4.14 card event as the host serializes it: the `delivery` event plus
/// additive fields. Serializing an [`crate::Event::Delivery`] cannot add
/// those fields without changing that variant, so the host builds this
/// instead. Old clients decode the same JSON as [`crate::Event::Delivery`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ComponentDelivery {
    /// Always `"delivery"`.
    #[serde(rename = "type")]
    pub event_type: String,
    pub id: String,
    /// Equal to `component.fallbackText`.
    pub summary: String,
    /// Always empty on these cards: the text is in `summary`, and the card
    /// has no separate result file.
    pub path: String,
    /// Always false.
    pub briefing: bool,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// The bro that posted the card.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_id: Option<String>,
    /// That bro's display name, shown by old clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bot_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_root_id: Option<String>,
    /// Present on every v0.4.14 component card the host sends.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub component: Option<Component>,
    /// Why the host did not start the follow-up after an answer.
    /// [`FOLLOW_UP_SKIPPED_BRO_PAUSED`] is `"bro_paused"`. A string, so
    /// clients accept future reasons. Omitted when no follow-up was skipped.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub follow_up_skipped: Option<String>,
}

impl ComponentDelivery {
    /// Builds the event for a card. `summary` is the card's `fallbackText`;
    /// `taskId`, `botId` and `botName` are copied from the card.
    pub fn new(
        id: impl Into<String>,
        created_at: impl Into<String>,
        thread_root_id: Option<String>,
        component: Component,
    ) -> Self {
        let (summary, task_id, bot_id, bot_name) = match &component {
            Component::Gallery {
                fallback_text,
                task_id,
                bot_id,
                bot_name,
                ..
            }
            | Component::OptionBoard {
                fallback_text,
                task_id,
                bot_id,
                bot_name,
                ..
            } => (
                fallback_text.clone(),
                task_id.clone(),
                Some(bot_id.clone()),
                Some(bot_name.clone()),
            ),
            Component::Unknown => (String::new(), None, None, None),
        };
        Self {
            event_type: "delivery".to_string(),
            id: id.into(),
            summary,
            path: String::new(),
            briefing: false,
            created_at: created_at.into(),
            task_id,
            bot_id,
            bot_name,
            thread_root_id,
            component: Some(component),
            follow_up_skipped: None,
        }
    }
}

/// One image in a [`CreateGallery`] body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateGalleryItem {
    /// Id of an image uploaded to the same group with
    /// `POST /api/groups/{id}/attachments/images`.
    pub image_id: String,
    pub alt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
}

/// `POST /api/groups/{id}/galleries` body, and the JSON after
/// `robroz-gallery:` in a directive line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateGallery {
    pub bot_id: String,
    /// Required and non-empty. Becomes the delivery `summary`.
    pub fallback_text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub items: Vec<CreateGalleryItem>,
    /// Post the card as a reply in this thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_root_id: Option<String>,
}

/// `POST /api/groups/{id}/option-boards` body, and the JSON after
/// `robroz-option-board:` in a directive line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateOptionBoard {
    pub bot_id: String,
    /// Required and non-empty. Becomes the delivery `summary`.
    pub fallback_text: String,
    pub question: String,
    pub options: Vec<OptionBoardOption>,
    #[serde(default)]
    pub multi: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread_root_id: Option<String>,
}

/// `POST /api/option-boards/{id}/answer` body. Option `id`s, always an
/// array, like [`crate::AnswerChoice`]: single-select sends exactly one;
/// multi-select sends one or more, no repeats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct AnswerOptionBoard {
    pub answer: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_by: Option<String>,
    /// Whether the answer starts a follow-up turn of the bro that posted the
    /// board. Omitted means true; `false` records the answer only.
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_follow_up"
    )]
    pub follow_up: Option<bool>,
}

/// `followUp` may be omitted, but when present it must be a boolean.
fn deserialize_follow_up<'de, D>(deserializer: D) -> Result<Option<bool>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    bool::deserialize(deserializer).map(Some)
}

impl AnswerOptionBoard {
    /// True unless the request sent `followUp: false`.
    pub fn wants_follow_up(&self) -> bool {
        self.follow_up.unwrap_or(true)
    }

    /// The `followUpSkipped` value of the answered event. A request with
    /// `followUp: false` never asked for a follow-up, so nothing is marked
    /// skipped. Otherwise a paused bro skips it.
    pub fn follow_up_skipped(&self, bro_paused: bool) -> Option<&'static str> {
        if self.wants_follow_up() && bro_paused {
            Some(FOLLOW_UP_SKIPPED_BRO_PAUSED)
        } else {
            None
        }
    }
}

/// A rejected card request or answer. The endpoint returns [`Self::status`]
/// with code [`Self::code`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ComponentError {
    /// 400 `fallback_text_required`
    FallbackTextRequired,
    /// 400 `fallback_text_too_long`
    FallbackTextTooLong,
    /// 400 `gallery_items_count`
    GalleryItemsCount,
    /// 400 `gallery_alt_required`
    GalleryAltRequired,
    /// 400 `gallery_alt_too_long`
    GalleryAltTooLong,
    /// 400 `gallery_caption_too_long`
    GalleryCaptionTooLong,
    /// 400 `gallery_title_too_long`
    GalleryTitleTooLong,
    /// 400 `gallery_image_duplicate`
    GalleryImageDuplicate,
    /// 400 `option_board_question_required`
    OptionBoardQuestionRequired,
    /// 400 `option_board_question_too_long`
    OptionBoardQuestionTooLong,
    /// 400 `option_board_options_count`
    OptionBoardOptionsCount,
    /// 400 `option_board_option_invalid`
    OptionBoardOptionInvalid,
    /// 400 `option_board_label_invalid`
    OptionBoardLabelInvalid,
    /// 400 `option_board_option_duplicate`
    OptionBoardOptionDuplicate,
    /// 400 `option_board_answer_invalid`
    OptionBoardAnswerInvalid,
    /// 400 `choice_no_such_option`, the existing code of the choice card for
    /// an option id that is not on the card.
    UnknownOption,
    /// 400 `bad_request` (`answeredBy` not one line of at most 40 chars)
    AnsweredByInvalid,
}

impl ComponentError {
    pub fn status(self) -> u16 {
        400
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::FallbackTextRequired => "fallback_text_required",
            Self::FallbackTextTooLong => "fallback_text_too_long",
            Self::GalleryItemsCount => "gallery_items_count",
            Self::GalleryAltRequired => "gallery_alt_required",
            Self::GalleryAltTooLong => "gallery_alt_too_long",
            Self::GalleryCaptionTooLong => "gallery_caption_too_long",
            Self::GalleryTitleTooLong => "gallery_title_too_long",
            Self::GalleryImageDuplicate => "gallery_image_duplicate",
            Self::OptionBoardQuestionRequired => "option_board_question_required",
            Self::OptionBoardQuestionTooLong => "option_board_question_too_long",
            Self::OptionBoardOptionsCount => "option_board_options_count",
            Self::OptionBoardOptionInvalid => "option_board_option_invalid",
            Self::OptionBoardLabelInvalid => "option_board_label_invalid",
            Self::OptionBoardOptionDuplicate => "option_board_option_duplicate",
            Self::OptionBoardAnswerInvalid => "option_board_answer_invalid",
            Self::UnknownOption => "choice_no_such_option",
            Self::AnsweredByInvalid => "bad_request",
        }
    }
}

fn chars(s: &str) -> usize {
    s.chars().count()
}

/// Checks `fallbackText`: non-empty after trimming, at most
/// [`COMPONENT_FALLBACK_TEXT_MAX`] characters.
pub fn validate_fallback_text(text: &str) -> Result<(), ComponentError> {
    if text.trim().is_empty() {
        return Err(ComponentError::FallbackTextRequired);
    }
    if chars(text) > COMPONENT_FALLBACK_TEXT_MAX {
        return Err(ComponentError::FallbackTextTooLong);
    }
    Ok(())
}

/// Checks a gallery body, in this order: `fallbackText`, item count, then
/// each item in order (`alt` non-empty, `alt` length, `caption` length,
/// duplicate `imageId`), then `title`. Whether each `imageId` exists in
/// the group is checked by the host afterwards (404
/// `image_attachment_not_found`). `botId` membership is checked by the
/// host before the body (400 `bot_not_in_group`).
pub fn validate_gallery(body: &CreateGallery) -> Result<(), ComponentError> {
    validate_fallback_text(&body.fallback_text)?;
    if body.items.len() < GALLERY_ITEMS_MIN || body.items.len() > GALLERY_ITEMS_MAX {
        return Err(ComponentError::GalleryItemsCount);
    }
    let mut seen: Vec<&str> = Vec::new();
    for item in &body.items {
        if item.alt.trim().is_empty() {
            return Err(ComponentError::GalleryAltRequired);
        }
        if chars(&item.alt) > GALLERY_ALT_MAX {
            return Err(ComponentError::GalleryAltTooLong);
        }
        if item
            .caption
            .as_deref()
            .is_some_and(|c| chars(c) > GALLERY_CAPTION_MAX)
        {
            return Err(ComponentError::GalleryCaptionTooLong);
        }
        let id = item.image_id.trim();
        if seen.contains(&id) {
            return Err(ComponentError::GalleryImageDuplicate);
        }
        seen.push(id);
    }
    if body
        .title
        .as_deref()
        .is_some_and(|t| chars(t) > GALLERY_TITLE_MAX)
    {
        return Err(ComponentError::GalleryTitleTooLong);
    }
    Ok(())
}

/// Checks an option board body, in this order: `fallbackText`, `question`
/// (non-empty after trim, length), option count, then each option in order
/// (`id` non-empty after trim and length, `label` non-empty after trim and
/// 1 to 80 characters, `description` length, duplicate `id`).
pub fn validate_option_board(body: &CreateOptionBoard) -> Result<(), ComponentError> {
    validate_fallback_text(&body.fallback_text)?;
    if body.question.trim().is_empty() {
        return Err(ComponentError::OptionBoardQuestionRequired);
    }
    if chars(&body.question) > OPTION_BOARD_QUESTION_MAX {
        return Err(ComponentError::OptionBoardQuestionTooLong);
    }
    if body.options.len() < OPTION_BOARD_OPTIONS_MIN
        || body.options.len() > OPTION_BOARD_OPTIONS_MAX
    {
        return Err(ComponentError::OptionBoardOptionsCount);
    }
    let mut seen: Vec<&str> = Vec::new();
    for option in &body.options {
        let id = option.id.trim();
        if id.is_empty() || chars(id) > OPTION_BOARD_OPTION_ID_MAX {
            return Err(ComponentError::OptionBoardOptionInvalid);
        }
        let label_len = chars(&option.label);
        if option.label.trim().is_empty()
            || !(OPTION_BOARD_OPTION_LABEL_MIN..=OPTION_BOARD_OPTION_LABEL_MAX).contains(&label_len)
        {
            return Err(ComponentError::OptionBoardLabelInvalid);
        }
        if option
            .description
            .as_deref()
            .is_some_and(|d| chars(d) > OPTION_BOARD_OPTION_DESCRIPTION_MAX)
        {
            return Err(ComponentError::OptionBoardOptionInvalid);
        }
        if seen.contains(&id) {
            return Err(ComponentError::OptionBoardOptionDuplicate);
        }
        seen.push(id);
    }
    Ok(())
}

/// Checks an answer against the board. Returns the chosen ids, trimmed, in
/// request order. Single-select needs exactly one id; multi-select one or
/// more. Then no repeats, then every id must be an option, then
/// `answeredBy` must pass [`clean_answered_by`].
pub fn validate_option_board_answer(
    options: &[OptionBoardOption],
    multi: bool,
    body: &AnswerOptionBoard,
) -> Result<(Vec<String>, Option<String>), ComponentError> {
    let picks: Vec<String> = body.answer.iter().map(|s| s.trim().to_string()).collect();
    if (!multi && picks.len() != 1) || (multi && picks.is_empty()) {
        return Err(ComponentError::OptionBoardAnswerInvalid);
    }
    let mut seen: Vec<&str> = Vec::new();
    for p in &picks {
        if seen.contains(&p.as_str()) {
            return Err(ComponentError::OptionBoardAnswerInvalid);
        }
        seen.push(p);
    }
    if picks
        .iter()
        .any(|p| !options.iter().any(|o| o.id.trim() == p))
    {
        return Err(ComponentError::UnknownOption);
    }
    let by = clean_answered_by(body.answered_by.as_deref())
        .map_err(|_| ComponentError::AnsweredByInvalid)?;
    Ok((picks, by))
}

/// The `fallbackText` and delivery `summary` of an answered option board: the original
/// `fallbackText`, a newline, then `已选：` and the chosen labels joined by
/// `、`, in answer order. Old clients see the answer as plain text.
pub fn option_board_answered_fallback(original: &str, chosen_labels: &[&str]) -> String {
    format!("{original}\n已选：{}", chosen_labels.join("、"))
}

/// A card directive read from a bro's own final output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ComponentDirective {
    Gallery(CreateGallery),
    OptionBoard(CreateOptionBoard),
}

/// Log reason: the directive line is quoted, fenced or indented code.
pub const COMPONENT_LINE_QUOTED: &str = "component_line_quoted";
/// Log reason: the directive line also appeared in external content of the
/// same task.
pub const COMPONENT_LINE_FROM_TOOL_OUTPUT: &str = "component_line_from_tool_output";

fn quoted_component_line(trimmed: &str) -> bool {
    let mut rest = trimmed;
    while let Some(r) = rest.strip_prefix('>') {
        rest = r.trim_start();
    }
    trimmed.starts_with('>')
        && (rest.starts_with(GALLERY_LINE_PREFIX) || rest.starts_with(OPTION_BOARD_LINE_PREFIX))
}

/// Reads card directives from a bro's own final output, with the same line
/// rules as [`crate::parse_delegation_directives_with_sources`]: only the
/// final delivered reply; fenced, block-quoted and indented lines are
/// ignored; a line that appeared verbatim (trimmed) in external content of
/// the same task is ignored. Results are in order of appearance: `Ok` is a
/// directive whose body still needs [`validate_gallery`] or
/// [`validate_option_board`]; `Err` is the log reason of an ignored line.
/// An ignored line stays ordinary text in the reply.
///
/// See `docs/api.md`, "v0.4.14 additions".
pub fn parse_component_directives_with_sources<'a>(
    final_output: &str,
    external: impl IntoIterator<Item = &'a str>,
) -> Vec<Result<ComponentDirective, &'static str>> {
    let external: Vec<&str> = external.into_iter().collect();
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
        if quoted_component_line(trimmed) {
            out.push(Err(COMPONENT_LINE_QUOTED));
            continue;
        }
        let parsed = if let Some(rest) = trimmed.strip_prefix(GALLERY_LINE_PREFIX) {
            serde_json::from_str::<CreateGallery>(rest.trim())
                .map(ComponentDirective::Gallery)
                .map_err(|_| "bad_request")
        } else if let Some(rest) = trimmed.strip_prefix(OPTION_BOARD_LINE_PREFIX) {
            serde_json::from_str::<CreateOptionBoard>(rest.trim())
                .map(ComponentDirective::OptionBoard)
                .map_err(|_| "bad_request")
        } else {
            continue;
        };
        if fence.is_some() || indent >= 4 || line.starts_with('\t') {
            out.push(Err(COMPONENT_LINE_QUOTED));
            continue;
        }
        let copied = {
            let t = line.trim();
            !t.is_empty() && external.iter().any(|c| c.contains(t))
        };
        out.push(if copied {
            Err(COMPONENT_LINE_FROM_TOOL_OUTPUT)
        } else {
            parsed
        });
    }
    out
}

/// One host log line for an ignored card directive: task id and reason code
/// only, never the directive or the reply.
pub fn ignored_component_log(task_id: &str, reason: &'static str) -> String {
    format!("component directive ignored: taskId={task_id} reason={reason}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v045::ThreadEvents;
    use crate::Event;
    use serde_json::json;

    const T: &str = "2026-12-30T00:00:00.000Z";

    fn image(id: &str) -> Value {
        json!({
            "id": id,
            "url": format!("/api/groups/g1/attachments/images/{id}"),
            "mime": "image/png",
            "sizeBytes": 1234,
            "sha256": "00"
        })
    }

    fn gallery() -> Component {
        Component::Gallery {
            fallback_text: "草图\n- 首页\n- 详情页".into(),
            bot_id: "bot-a".into(),
            bot_name: "A".into(),
            task_id: Some("t1".into()),
            title: Some("草图".into()),
            items: vec![
                GalleryItem {
                    image: serde_json::from_value(image("img1")).unwrap(),
                    alt: "首页".into(),
                    caption: Some("首页草图".into()),
                },
                GalleryItem {
                    image: serde_json::from_value(image("img2")).unwrap(),
                    alt: "详情页".into(),
                    caption: None,
                },
            ],
        }
    }

    fn option_board(answered: bool) -> Component {
        let original = "选哪个方案？\n1. 方案甲\n2. 方案乙";
        Component::OptionBoard {
            fallback_text: if answered {
                option_board_answered_fallback(original, &["方案乙"])
            } else {
                original.into()
            },
            bot_id: "bot-a".into(),
            bot_name: "A".into(),
            task_id: None,
            question: "选哪个方案？".into(),
            options: vec![
                OptionBoardOption {
                    id: "a".into(),
                    label: "方案甲".into(),
                    description: Some("改动小".into()),
                },
                OptionBoardOption {
                    id: "b".into(),
                    label: "方案乙".into(),
                    description: None,
                },
            ],
            multi: false,
            answer: answered.then(|| vec!["b".to_string()]),
            answered_at: answered.then(|| T.to_string()),
            answered_by: None,
            answered_by_user_id: answered.then(|| "u1".to_string()),
        }
    }

    fn card_json(id: &str, card: Component) -> Value {
        serde_json::to_value(ComponentDelivery::new(id, T, None, card)).unwrap()
    }

    fn message_json(id: &str) -> Value {
        json!({"type":"message","id":id,"kind":"text","body":"hi","createdAt":T})
    }

    /// Models the old client's per-item parsing of `GET /api/groups/{id}/events`
    /// (`RawEvents { events: Vec<Value> }`, then one `Event` decode per item,
    /// failures skipped), as in the v0.4.13 tests.
    fn old_client_list(body: &str) -> Vec<Event> {
        let raw: Vec<Value> = serde_json::from_str::<Value>(body).unwrap()["events"]
            .as_array()
            .unwrap()
            .clone();
        raw.into_iter()
            .filter_map(|v| serde_json::from_value::<Event>(v).ok())
            .collect()
    }

    fn body_of(event: &Event) -> &str {
        match event {
            Event::Delivery {
                summary,
                bot_id,
                bot_name,
                ..
            } => {
                assert_eq!(bot_id.as_deref(), Some("bot-a"));
                assert_eq!(bot_name.as_deref(), Some("A"));
                summary
            }
            other => panic!("expected a delivery, got {other:?}"),
        }
    }

    #[test]
    fn gallery_component_round_trips() {
        let v = card_json("m-g", gallery());
        assert_eq!(v["type"], "delivery");
        assert_eq!(v["path"], "");
        assert_eq!(v["briefing"], false);
        assert_eq!(v["taskId"], "t1");
        assert_eq!(v["botId"], "bot-a");
        assert_eq!(v["botName"], "A");
        assert!(v.get("followUpSkipped").is_none());
        assert_eq!(v["summary"], v["component"]["fallbackText"]);
        assert_eq!(v["component"]["kind"], "gallery");
        assert_eq!(v["component"]["items"][0]["image"]["id"], "img1");
        assert!(v["component"]["items"][1].get("caption").is_none());
        let back: ComponentDelivery = serde_json::from_value(v.clone()).unwrap();
        assert_eq!(back.component, Some(gallery()));
        assert_eq!(serde_json::to_value(&back).unwrap(), v);
    }

    #[test]
    fn option_board_component_round_trips_before_and_after_answer() {
        for answered in [false, true] {
            let v = card_json("m-o", option_board(answered));
            assert_eq!(v["component"]["kind"], "option_board");
            assert_eq!(v["summary"], v["component"]["fallbackText"]);
            assert!(
                v["component"].get("answer").is_some(),
                "answer is always present"
            );
            if answered {
                assert_eq!(v["component"]["answer"], json!(["b"]));
                assert!(v["summary"].as_str().unwrap().ends_with("\n已选：方案乙"));
            } else {
                assert_eq!(v["component"]["answer"], Value::Null);
                assert_eq!(v["component"]["answeredAt"], Value::Null);
                assert!(v["component"].get("answeredByUserId").is_none());
            }
            let back: ComponentDelivery = serde_json::from_value(v.clone()).unwrap();
            assert_eq!(back.component, Some(option_board(answered)));
            assert_eq!(serde_json::to_value(&back).unwrap(), v);
        }
    }

    #[test]
    fn old_client_renders_gallery_and_option_board_as_plain_text_in_list_and_stream() {
        let g = card_json("m-g", gallery());
        let o = card_json("m-o", option_board(true));
        let body = json!({"events": [message_json("m1"), g, o]});
        let kept = old_client_list(&body.to_string());
        assert_eq!(kept.len(), 3, "no card is dropped");
        assert_eq!(body_of(&kept[1]), "草图\n- 首页\n- 详情页");
        assert_eq!(
            body_of(&kept[2]),
            "选哪个方案？\n1. 方案甲\n2. 方案乙\n已选：方案乙"
        );

        // SSE: one frame per event, `decode::<Event>()`; card frames decode.
        let frames = [g.to_string(), o.to_string()];
        let streamed: Vec<Event> = frames
            .iter()
            .map(|f| serde_json::from_str::<Event>(f).expect("old client decodes the frame"))
            .collect();
        assert_eq!(streamed.len(), 2);
        assert_eq!(body_of(&streamed[0]), "草图\n- 首页\n- 详情页");
        assert_eq!(
            body_of(&streamed[1]),
            "选哪个方案？\n1. 方案甲\n2. 方案乙\n已选：方案乙"
        );
    }

    #[test]
    fn old_client_thread_page_keeps_gallery_and_option_board_as_plain_text() {
        let thread = json!({
            "groupId": "g1",
            "rootMessage": {"id":"m1","kind":"text","body":"hi","createdAt":T},
            "events": [
                message_json("m2"),
                card_json("m-g", gallery()),
                card_json("m-o", option_board(false))
            ],
            "replyCount": 3
        });
        let page: ThreadEvents =
            serde_json::from_value(thread).expect("whole-page decode succeeds");
        assert_eq!(page.events.len(), 3);
        assert_eq!(body_of(&page.events[1]), "草图\n- 首页\n- 详情页");
        assert_eq!(
            body_of(&page.events[2]),
            "选哪个方案？\n1. 方案甲\n2. 方案乙"
        );

        // Contrast: a new event type in the same place breaks the page.
        let unknown = json!({
            "groupId": "g1",
            "rootMessage": {"id":"m1","kind":"text","body":"hi","createdAt":T},
            "events": [{"type":"gallery","id":"m-g","body":"x","createdAt":T}],
            "replyCount": 1
        });
        assert!(serde_json::from_value::<ThreadEvents>(unknown).is_err());
    }

    #[test]
    fn new_client_reads_cards_and_falls_back_to_text_when_unusable() {
        assert_eq!(component_of(&message_json("m1")), ComponentRead::Absent);
        assert_eq!(
            component_of(&card_json("m-g", gallery())),
            ComponentRead::Card(Box::new(gallery()))
        );
        assert_eq!(
            component_of(&card_json("m-o", option_board(true))),
            ComponentRead::Card(Box::new(option_board(true)))
        );

        // A future component kind: unknown, render summary.
        let mut future = card_json("m-f", gallery());
        future["component"]["kind"] = json!("timeline");
        assert_eq!(component_of(&future), ComponentRead::Unusable);
        let old: Event = serde_json::from_value(future).unwrap();
        assert_eq!(body_of(&old), "草图\n- 首页\n- 详情页");

        // Malformed component.
        let mut bad = card_json("m-b", gallery());
        bad["component"] = json!("nope");
        assert_eq!(component_of(&bad), ComponentRead::Unusable);

        // fallbackText differs from summary, or is empty.
        let mut differs = card_json("m-d", gallery());
        differs["summary"] = json!("other");
        assert_eq!(component_of(&differs), ComponentRead::Unusable);
        let mut empty = card_json("m-e", gallery());
        empty["summary"] = json!("  ");
        empty["component"]["fallbackText"] = json!("  ");
        assert_eq!(component_of(&empty), ComponentRead::Unusable);

        // component on an event that is not a delivery.
        let mut img = card_json("m-i", gallery());
        img["type"] = json!("message");
        assert_eq!(component_of(&img), ComponentRead::Unusable);
    }

    fn gitem(id: &str, alt: &str) -> CreateGalleryItem {
        CreateGalleryItem {
            image_id: id.into(),
            alt: alt.into(),
            caption: None,
        }
    }

    fn gallery_body() -> CreateGallery {
        CreateGallery {
            bot_id: "bot-a".into(),
            fallback_text: "草图".into(),
            title: None,
            items: vec![gitem("img1", "首页")],
            thread_root_id: None,
        }
    }

    #[test]
    fn gallery_limits_and_error_codes() {
        assert_eq!(validate_gallery(&gallery_body()), Ok(()));
        let code = |b: &CreateGallery| validate_gallery(b).unwrap_err().code();

        let mut b = gallery_body();
        b.fallback_text = "  \n".into();
        assert_eq!(code(&b), "fallback_text_required");
        b.fallback_text = "字".repeat(COMPONENT_FALLBACK_TEXT_MAX + 1);
        assert_eq!(code(&b), "fallback_text_too_long");

        let mut b = gallery_body();
        b.items.clear();
        assert_eq!(code(&b), "gallery_items_count");
        b.items = (0..=GALLERY_ITEMS_MAX)
            .map(|i| gitem(&format!("img{i}"), "a"))
            .collect();
        assert_eq!(code(&b), "gallery_items_count");
        b.items.pop();
        assert_eq!(validate_gallery(&b), Ok(()));

        let mut b = gallery_body();
        b.items[0].alt = " ".into();
        assert_eq!(code(&b), "gallery_alt_required");
        b.items[0].alt = "a".repeat(GALLERY_ALT_MAX + 1);
        assert_eq!(code(&b), "gallery_alt_too_long");

        let mut b = gallery_body();
        b.items[0].caption = Some("c".repeat(GALLERY_CAPTION_MAX + 1));
        assert_eq!(code(&b), "gallery_caption_too_long");

        let mut b = gallery_body();
        b.items.push(gitem("img1", "again"));
        assert_eq!(code(&b), "gallery_image_duplicate");

        let mut b = gallery_body();
        b.title = Some("t".repeat(GALLERY_TITLE_MAX + 1));
        assert_eq!(code(&b), "gallery_title_too_long");

        assert_eq!(ComponentError::GalleryAltRequired.status(), 400);
    }

    fn opt(id: &str, label: &str) -> OptionBoardOption {
        OptionBoardOption {
            id: id.into(),
            label: label.into(),
            description: None,
        }
    }

    fn board_body() -> CreateOptionBoard {
        CreateOptionBoard {
            bot_id: "bot-a".into(),
            fallback_text: "选哪个？".into(),
            question: "选哪个？".into(),
            options: vec![opt("a", "甲"), opt("b", "乙")],
            multi: false,
            thread_root_id: None,
        }
    }

    #[test]
    fn option_board_limits_and_error_codes() {
        assert_eq!(validate_option_board(&board_body()), Ok(()));
        let code = |b: &CreateOptionBoard| validate_option_board(b).unwrap_err().code();

        let mut b = board_body();
        b.fallback_text = "".into();
        assert_eq!(code(&b), "fallback_text_required");

        let mut b = board_body();
        b.question = " ".into();
        assert_eq!(code(&b), "option_board_question_required");
        b.question = "q".repeat(OPTION_BOARD_QUESTION_MAX + 1);
        assert_eq!(code(&b), "option_board_question_too_long");

        let mut b = board_body();
        b.options.truncate(1);
        assert_eq!(code(&b), "option_board_options_count");
        b.options = (0..=OPTION_BOARD_OPTIONS_MAX)
            .map(|i| opt(&format!("o{i}"), "x"))
            .collect();
        assert_eq!(code(&b), "option_board_options_count");
        b.options.pop();
        assert_eq!(validate_option_board(&b), Ok(()), "more than 4 is allowed");

        let mut b = board_body();
        b.options[1].label = "".into();
        assert_eq!(code(&b), "option_board_label_invalid");
        b.options[1].label = "l".repeat(OPTION_BOARD_OPTION_LABEL_MAX + 1);
        assert_eq!(code(&b), "option_board_label_invalid");
        b.options[1].label = "乙".into();
        b.options[1].description = Some("d".repeat(OPTION_BOARD_OPTION_DESCRIPTION_MAX + 1));
        assert_eq!(code(&b), "option_board_option_invalid");

        let mut b = board_body();
        b.options[1].id = " a ".into();
        assert_eq!(code(&b), "option_board_option_duplicate");
    }

    #[test]
    fn option_board_answer_validation() {
        let options = vec![opt("a", "甲"), opt("b", "乙"), opt("c", "丙")];
        let ans = |ids: &[&str]| AnswerOptionBoard {
            answer: ids.iter().map(|s| s.to_string()).collect(),
            answered_by: None,
            follow_up: None,
        };
        assert_eq!(
            validate_option_board_answer(&options, false, &ans(&["b"])),
            Ok((vec!["b".to_string()], None))
        );
        let err = |multi, ids: &[&str]| {
            validate_option_board_answer(&options, multi, &ans(ids))
                .unwrap_err()
                .code()
        };
        assert_eq!(err(false, &[]), "option_board_answer_invalid");
        assert_eq!(err(false, &["a", "b"]), "option_board_answer_invalid");
        assert_eq!(err(true, &[]), "option_board_answer_invalid");
        assert_eq!(err(true, &["a", "a"]), "option_board_answer_invalid");
        assert_eq!(err(true, &["c", "zz"]), "choice_no_such_option");
        assert_eq!(
            validate_option_board_answer(&options, true, &ans(&["c", "a"]))
                .unwrap()
                .0,
            vec!["c".to_string(), "a".to_string()],
            "request order is kept"
        );
        let mut long = ans(&["a"]);
        long.answered_by = Some("x".repeat(41));
        assert_eq!(
            validate_option_board_answer(&options, false, &long)
                .unwrap_err()
                .code(),
            "bad_request"
        );
        assert_eq!(
            option_board_answered_fallback("原文", &["甲", "丙"]),
            "原文\n已选：甲、丙"
        );
    }

    #[test]
    fn create_bodies_reject_unknown_fields_and_require_fallback_text() {
        let ok: CreateGallery = serde_json::from_value(json!({
            "botId":"bot-a","fallbackText":"草图",
            "items":[{"imageId":"img1","alt":"首页"}]
        }))
        .unwrap();
        assert_eq!(validate_gallery(&ok), Ok(()));
        assert!(serde_json::from_value::<CreateGallery>(json!({
            "botId":"bot-a","fallbackText":"x","items":[],"extra":1
        }))
        .is_err());
        assert!(serde_json::from_value::<CreateOptionBoard>(json!({
            "botId":"bot-a","question":"q","options":[]
        }))
        .is_err());
    }

    #[test]
    fn component_directives_follow_the_delegation_line_rules() {
        let g = r#"robroz-gallery:{"botId":"bot-a","fallbackText":"草图","items":[{"imageId":"img1","alt":"首页"}]}"#;
        let o = r#"robroz-option-board:{"botId":"bot-a","fallbackText":"选","question":"选？","options":[{"id":"a","label":"甲"},{"id":"b","label":"乙"}]}"#;
        let reply =
            format!("看这里\n{g}\n```\n{g}\n```\n> {o}\n    {o}\n{o}\nrobroz-option-board:{{bad");
        let none: [&str; 0] = [];
        let got = parse_component_directives_with_sources(&reply, none);
        assert_eq!(got.len(), 6);
        assert!(matches!(&got[0], Ok(ComponentDirective::Gallery(_))));
        assert_eq!(got[1], Err(COMPONENT_LINE_QUOTED));
        assert_eq!(got[2], Err(COMPONENT_LINE_QUOTED));
        assert_eq!(got[3], Err(COMPONENT_LINE_QUOTED));
        assert!(matches!(&got[4], Ok(ComponentDirective::OptionBoard(_))));
        assert_eq!(got[5], Err("bad_request"));

        let copied =
            parse_component_directives_with_sources(&reply, [format!("tool said {g}").as_str()]);
        assert_eq!(copied[0], Err(COMPONENT_LINE_FROM_TOOL_OUTPUT));
        assert!(matches!(&copied[4], Ok(ComponentDirective::OptionBoard(_))));

        assert_eq!(
            ignored_component_log("t1", COMPONENT_LINE_QUOTED),
            "component directive ignored: taskId=t1 reason=component_line_quoted"
        );
    }

    /// Independent check of the v0.4.13 wire format: a raw delivery event
    /// carries a card without relying on any new envelope type.
    #[test]
    fn old_client_decodes_delivery_cards_with_bot_name_on_list_stream_and_thread() {
        let cards: Vec<Value> = [gallery(), option_board(false), option_board(true)]
            .into_iter()
            .enumerate()
            .map(|(i, card)| {
                json!({
                    "type": "delivery",
                    "id": format!("card-{i}"),
                    "summary": card.fallback_text().unwrap(),
                    "path": "",
                    "briefing": false,
                    "createdAt": T,
                    "taskId": "t1",
                    "botId": "bot-a",
                    "botName": "A",
                    "component": card
                })
            })
            .collect();
        let check = |event: &Event, card: &Value| match event {
            Event::Delivery {
                id,
                summary,
                bot_id,
                bot_name,
                briefing,
                failure,
                ..
            } => {
                assert_eq!(Some(id.as_str()), card["id"].as_str());
                assert_eq!(
                    Some(summary.as_str()),
                    card["component"]["fallbackText"].as_str()
                );
                assert!(!summary.trim().is_empty());
                assert_eq!(bot_id.as_deref(), Some("bot-a"));
                assert_eq!(bot_name.as_deref(), Some("A"));
                assert!(!briefing);
                assert!(failure.is_none());
            }
            other => panic!("expected a delivery, got {other:?}"),
        };

        let mut events = vec![message_json("m1")];
        events.extend(cards.iter().cloned());
        let list = old_client_list(&json!({"events": events}).to_string());
        assert_eq!(list.len(), 4);
        for (event, card) in list[1..].iter().zip(&cards) {
            check(event, card);
        }

        for card in &cards {
            let data = format!("event: delivery\ndata: {card}\n\n");
            let payload = data
                .lines()
                .find_map(|line| line.strip_prefix("data: "))
                .unwrap();
            let event: Event = serde_json::from_str(payload).expect("SSE frame decodes");
            check(&event, card);
        }

        let page: ThreadEvents = serde_json::from_value(json!({
            "groupId": "g1",
            "rootMessage": {"id":"m1","kind":"text","body":"hi","createdAt":T},
            "events": events,
            "replyCount": 4
        }))
        .expect("whole thread page decodes");
        assert_eq!(page.events.len(), 4);
        for (event, card) in page.events[1..].iter().zip(&cards) {
            check(event, card);
        }
    }

    #[test]
    fn option_board_label_must_be_one_to_eighty_characters() {
        for bad in [
            String::new(),
            "   ".to_string(),
            "\n\t".to_string(),
            "字".repeat(81),
            "a".repeat(81),
        ] {
            let mut b = board_body();
            b.options[0].label = bad;
            let err = validate_option_board(&b).unwrap_err();
            assert_eq!(err.status(), 400);
            assert_eq!(err.code(), "option_board_label_invalid");
        }
        for good in [
            "甲".to_string(),
            "a".to_string(),
            "字".repeat(80),
            "a".repeat(80),
        ] {
            let mut b = board_body();
            b.options[0].label = good;
            assert_eq!(validate_option_board(&b), Ok(()));
        }
    }

    #[test]
    fn option_board_answer_follow_up_request_serde() {
        let default: AnswerOptionBoard = serde_json::from_value(json!({"answer":["a"]})).unwrap();
        assert_eq!(default.follow_up, None);
        assert!(default.wants_follow_up());
        assert_eq!(
            serde_json::to_value(&default).unwrap(),
            json!({"answer":["a"]})
        );

        for value in [true, false] {
            let wire = json!({"answer":["a"], "followUp": value});
            let req: AnswerOptionBoard = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(req.follow_up, Some(value));
            assert_eq!(req.wants_follow_up(), value);
            assert_eq!(serde_json::to_value(&req).unwrap(), wire);
        }

        for bad in [Value::Null, json!("false"), json!(0)] {
            assert!(serde_json::from_value::<AnswerOptionBoard>(
                json!({"answer":["a"], "followUp": bad})
            )
            .is_err());
        }
    }

    #[test]
    fn option_board_follow_up_skipped_event_serde() {
        let request = |v: Value| -> AnswerOptionBoard { serde_json::from_value(v).unwrap() };
        let default = request(json!({"answer":["b"]}));
        let disabled = request(json!({"answer":["b"], "followUp": false}));
        assert_eq!(default.follow_up_skipped(false), None);
        assert_eq!(default.follow_up_skipped(true), Some("bro_paused"));
        assert_eq!(disabled.follow_up_skipped(false), None);
        assert_eq!(disabled.follow_up_skipped(true), None);

        let mut event = ComponentDelivery::new("m-o", T, Some("m1".into()), option_board(true));
        let normal = serde_json::to_value(&event).unwrap();
        assert!(normal.get("followUpSkipped").is_none());
        assert_eq!(
            serde_json::from_value::<ComponentDelivery>(normal.clone()).unwrap(),
            event
        );

        event.follow_up_skipped = default.follow_up_skipped(true).map(str::to_string);
        let skipped = serde_json::to_value(&event).unwrap();
        assert_eq!(skipped["followUpSkipped"], "bro_paused");
        assert_eq!(skipped["component"]["answer"], json!(["b"]));
        assert_eq!(
            serde_json::from_value::<ComponentDelivery>(skipped.clone()).unwrap(),
            event
        );
        let old: Event = serde_json::from_value(skipped.clone()).unwrap();
        assert_eq!(old, serde_json::from_value::<Event>(normal).unwrap());
        assert!(body_of(&old).ends_with("\n已选：方案乙"));

        let mut without = event.clone();
        without.component = None;
        let v = serde_json::to_value(&without).unwrap();
        assert!(v.get("component").is_none());
        assert_eq!(
            serde_json::from_value::<ComponentDelivery>(v).unwrap(),
            without
        );
    }

    /// The contract has no upsert helper. This models the documented rule:
    /// a changed card reappears with the same id, and the client replaces it
    /// in place by id (docs/api.md, GET /api/groups/{id}/events and SSE).
    fn old_client_upsert(shown: &mut Vec<Event>, incoming: Vec<Event>) {
        fn id(e: &Event) -> &str {
            match e {
                Event::Message { id, .. } | Event::Delivery { id, .. } => id,
                other => panic!("unexpected event {other:?}"),
            }
        }
        for event in incoming {
            match shown.iter().position(|old| id(old) == id(&event)) {
                Some(i) => shown[i] = event,
                None => shown.push(event),
            }
        }
    }

    #[test]
    fn old_client_replaces_answered_card_in_place_on_list_and_stream() {
        let before = card_json("m-o", option_board(false));
        let after = card_json("m-o", option_board(true));
        assert_eq!(before["id"], after["id"]);
        assert_eq!(before["createdAt"], after["createdAt"]);
        assert_eq!(before["type"], after["type"]);
        assert_ne!(before["summary"], after["summary"]);

        let initial = json!({"events": [message_json("m1"), before, message_json("m2")]});
        let full = json!({"events": [message_json("m1"), after, message_json("m2")]});
        let incremental = json!({"events": [after]});

        let assert_updated = |shown: &[Event]| {
            assert_eq!(shown.len(), 3, "the update adds no duplicate card");
            let v: Vec<Value> = shown
                .iter()
                .map(|e| serde_json::to_value(e).unwrap())
                .collect();
            let ids: Vec<&str> = v.iter().map(|e| e["id"].as_str().unwrap()).collect();
            assert_eq!(ids, ["m1", "m-o", "m2"]);
            assert_eq!(
                body_of(&shown[1]),
                "选哪个方案？\n1. 方案甲\n2. 方案乙\n已选：方案乙"
            );
            assert_eq!(v[0], message_json("m1"));
            assert_eq!(v[2], message_json("m2"));
        };

        // List: incremental ?since= response, then a repeated full list.
        let mut list = old_client_list(&initial.to_string());
        old_client_upsert(&mut list, old_client_list(&incremental.to_string()));
        assert_updated(&list);
        old_client_upsert(&mut list, old_client_list(&full.to_string()));
        assert_updated(&list);

        // SSE: the update frame, repeated as after a reconnect.
        let mut stream = old_client_list(&initial.to_string());
        for _ in 0..2 {
            let frame: Event = serde_json::from_str(&after.to_string()).unwrap();
            old_client_upsert(&mut stream, vec![frame]);
        }
        assert_updated(&stream);
    }

    #[test]
    fn component_directives_copied_from_any_external_source_are_ignored() {
        let g = r#"robroz-gallery:{"botId":"bot-a","fallbackText":"草图","items":[{"imageId":"img1","alt":"首页"}]}"#;
        let o = r#"robroz-option-board:{"botId":"bot-a","fallbackText":"选","question":"选？","options":[{"id":"a","label":"甲"},{"id":"b","label":"乙"}]}"#;
        for source in ["tool output", "web page", "fetched file", "MCP result"] {
            let external = format!("{source}\n{g}\n{o}");
            let reply = format!("  {g}  \n{o}");
            let got = parse_component_directives_with_sources(&reply, [external.as_str()]);
            assert_eq!(
                got,
                vec![
                    Err(COMPONENT_LINE_FROM_TOOL_OUTPUT),
                    Err(COMPONENT_LINE_FROM_TOOL_OUTPUT)
                ],
                "{source}"
            );
            let log = ignored_component_log("t1", got[0].clone().unwrap_err());
            assert_eq!(
                log,
                "component directive ignored: taskId=t1 reason=component_line_from_tool_output"
            );
            assert!(!log.contains("草图") && !log.contains("robroz-"));
        }
    }
}
