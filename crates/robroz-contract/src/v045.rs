//! Additive v0.4.5 contract types (Wave 2):
//! - P1-1: Group topic threads (`ThreadSummary`, `GroupThreads`, `ThreadEvents`, plus optional
//!   `thread_root_id` / `thread_reply_count` / `thread_last_reply_at` on `Say`, `Message`, `Event::Message`).
//! - P1-2: Grouped image attachments (`ImageAttachment`, upload & limits constants, plus optional
//!   `image_ids` on `Say` and `images` on `Message` / `Event::Message`).

use serde::{Deserialize, Serialize};

use crate::{Event, Message};

// ---------- P1-1: Group topic threads ----------

/// Default page size for `GET /api/groups/{id}/threads/{rootMessageId}`.
pub const THREAD_EVENTS_DEFAULT_LIMIT: usize = 50;
/// Maximum page size for `GET /api/groups/{id}/threads/{rootMessageId}`.
pub const THREAD_EVENTS_MAX_LIMIT: usize = 200;

/// Summary metadata for one active topic thread in a group.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadSummary {
    pub root_message_id: String,
    pub reply_count: u32,
    pub last_reply_at: String,
    /// Number of distinct authors (people + bros) who participated in the thread.
    pub participant_count: u32,
}

/// `GET /api/groups/{id}/threads` response body, newest `lastReplyAt` first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GroupThreads {
    pub group_id: String,
    pub threads: Vec<ThreadSummary>,
}

/// `GET /api/groups/{id}/threads/{rootMessageId}` response body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ThreadEvents {
    pub group_id: String,
    pub root_message: Message,
    /// Thread reply events (messages, task status cards, deliveries, approvals) in chronological order.
    pub events: Vec<Event>,
    pub reply_count: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

// ---------- P1-2: Grouped image attachments ----------

/// Maximum number of images grouped into a single message bubble.
pub const IMAGE_ATTACHMENTS_PER_MESSAGE_MAX: usize = 9;
/// Maximum raw byte size of a single uploaded image (10 MiB).
pub const IMAGE_ATTACHMENT_MAX_BYTES: usize = 10 * 1024 * 1024;
/// Maximum character length of optional image alt text.
pub const IMAGE_ATTACHMENT_ALT_MAX: usize = 200;
/// Allowed MIME types for grouped image attachments.
pub const IMAGE_ATTACHMENT_ALLOWED_MIMES: &[&str] =
    &["image/png", "image/jpeg", "image/webp", "image/gif"];

/// Returns `true` when `mime` (case-insensitive, ignoring optional `; params`) is allowed.
pub fn is_allowed_image_mime(mime: &str) -> bool {
    let base = mime.split(';').next().unwrap_or("").trim();
    IMAGE_ATTACHMENT_ALLOWED_MIMES
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(base))
}

/// Metadata for one image attached to a message (also returned by `POST /api/groups/{id}/attachments/images`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImageAttachment {
    pub id: String,
    /// Host-relative authenticated download path: `/api/groups/{groupId}/attachments/images/{id}`.
    pub url: String,
    pub mime: String,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub alt: Option<String>,
    /// Lowercase hex SHA-256 of the raw image bytes.
    pub sha256: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{MessageKind, Say};

    #[test]
    fn allowed_image_mime_validation() {
        for ok in [
            "image/png",
            "IMAGE/JPEG",
            "image/webp; charset=binary",
            "image/gif",
        ] {
            assert!(is_allowed_image_mime(ok), "{ok}");
        }
        for bad in [
            "",
            "image/svg+xml",
            "application/pdf",
            "text/html",
            "image/bmp",
        ] {
            assert!(!is_allowed_image_mime(bad), "{bad}");
        }
    }

    #[test]
    fn say_without_thread_or_images_keeps_old_wire_json() {
        let say = Say {
            body: "hello".into(),
            append_to_task_id: None,
            thread_root_id: None,
            image_ids: None,
        };
        let raw = serde_json::to_string(&say).unwrap();
        assert_eq!(raw, r#"{"body":"hello"}"#);

        let decoded: Say = serde_json::from_str(
            r#"{"body":"reply","threadRootId":"m1","imageIds":["img1","img2"]}"#,
        )
        .unwrap();
        assert_eq!(decoded.thread_root_id.as_deref(), Some("m1"));
        assert_eq!(
            decoded.image_ids.as_deref(),
            Some(&["img1".to_string(), "img2".to_string()][..])
        );
    }

    #[test]
    fn message_with_thread_and_grouped_images_round_trips() {
        let img = ImageAttachment {
            id: "img_1".into(),
            url: "/api/groups/g1/attachments/images/img_1".into(),
            mime: "image/png".into(),
            size_bytes: 2048,
            width: Some(1280),
            height: Some(720),
            alt: Some("Dashboard screenshot".into()),
            sha256: "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855".into(),
        };
        let msg = Message {
            id: "m2".into(),
            kind: MessageKind::Text,
            body: "See screenshots".into(),
            created_at: "2026-12-24T20:20:00Z".into(),
            author_user_id: Some("u1".into()),
            author_name: Some("Alice".into()),
            thread_root_id: Some("m1".into()),
            thread_reply_count: None,
            thread_last_reply_at: None,
            images: Some(vec![img]),
        };
        let raw = serde_json::to_string(&msg).unwrap();
        assert!(raw.contains("\"threadRootId\":\"m1\""));
        assert!(raw.contains("\"sizeBytes\":2048"));
        assert!(!raw.contains("threadReplyCount"));
        let decoded: Message = serde_json::from_str(&raw).unwrap();
        assert_eq!(decoded, msg);
    }

    #[test]
    fn thread_events_round_trip() {
        let root = Message {
            id: "m1".into(),
            kind: MessageKind::Text,
            body: "Topic root".into(),
            created_at: "2026-12-24T20:00:00Z".into(),
            author_user_id: Some("u1".into()),
            author_name: Some("Alice".into()),
            thread_root_id: None,
            thread_reply_count: Some(2),
            thread_last_reply_at: Some("2026-12-24T20:10:00Z".into()),
            images: None,
        };
        let te = ThreadEvents {
            group_id: "g1".into(),
            root_message: root,
            events: vec![],
            reply_count: 2,
            next_cursor: None,
        };
        let raw = serde_json::to_string(&te).unwrap();
        assert!(!raw.contains("nextCursor"));
        let decoded: ThreadEvents = serde_json::from_str(&raw).unwrap();
        assert_eq!(decoded, te);
    }
}
