//! Contract-v0.4.15 additive contract: standard Web Push for the same-origin
//! PWA web client. VAPID (RFC 8292), encrypted messages (RFC 8291, aes128gcm).
//!
//! Add-only. Existing types, events, routes and errors are unchanged. This
//! module checks wire shapes only; the contract crate has no cryptographic
//! dependency. See `docs/api.md`, "v0.4.15 additions".

use std::fmt;

use serde::{Deserialize, Serialize};

pub const PUSH_VAPID_PUBLIC_KEY_PATH: &str = "/api/push/vapid-public-key";
pub const PUSH_SUBSCRIPTIONS_PATH: &str = "/api/me/push-subscriptions";
pub const PUSH_SUBSCRIPTION_PATH: &str = "/api/me/push-subscriptions/{id}";

/// Most subscriptions of one user, across all of that user's tokens.
pub const PUSH_SUBSCRIPTIONS_PER_USER_MAX: usize = 10;
/// Longest push endpoint, in bytes.
pub const PUSH_ENDPOINT_MAX: usize = 2048;
/// Decoded VAPID and subscription P-256 public keys: uncompressed SEC 1 point.
pub const PUSH_P256_PUBLIC_KEY_BYTES: usize = 65;
/// Decoded subscription authentication secret.
pub const PUSH_AUTH_SECRET_BYTES: usize = 16;

pub const PUSH_PAYLOAD_VERSION: u8 = 1;
pub const PUSH_CONTENT_ENCODING: &str = "aes128gcm";
pub const PUSH_TITLE_MAX: usize = 40;
pub const PUSH_GROUP_NAME_MAX: usize = 64;
pub const PUSH_ID_MAX: usize = 128;
/// Longest serialized payload before encryption, in bytes.
pub const PUSH_PAYLOAD_MAX_BYTES: usize = 1024;

/// TTL for approvals, delegation approvals and option boards, in seconds.
pub const PUSH_ACTION_TTL_SECS: u32 = 3600;
/// TTL for deliveries and bro replies, in seconds.
pub const PUSH_DELIVERY_TTL_SECS: u32 = 900;
/// Coalescing window per subscription, group and kind, in seconds.
pub const PUSH_COALESCE_SECS: u32 = 30;
/// Most push messages sent to one user in one minute.
pub const PUSH_USER_RATE_PER_MINUTE: usize = 30;
/// Retries after the first attempt, for 429, 5xx and network failures.
pub const PUSH_RETRIES_MAX: u32 = 2;

/// `GET /api/push/vapid-public-key` response. Only the public key.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VapidPublicKey {
    /// Base64url without padding of the 65-byte uncompressed P-256 point.
    pub public_key: String,
}

/// Browser `PushSubscription.toJSON()` body. Used at registration only;
/// never returned.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreatePushSubscription {
    pub endpoint: String,
    pub keys: PushSubscriptionKeys,
    /// Milliseconds since the Unix epoch. The browser sends `null` when the
    /// subscription has no known expiration.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expiration_time: Option<u64>,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PushSubscriptionKeys {
    pub p256dh: String,
    pub auth: String,
}

impl fmt::Debug for CreatePushSubscription {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("CreatePushSubscription { [redacted] }")
    }
}

impl fmt::Debug for PushSubscriptionKeys {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PushSubscriptionKeys { [redacted] }")
    }
}

/// A subscription as returned to its user. No full endpoint and no keys.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PushSubscriptionInfo {
    pub id: String,
    /// RFC 3339.
    pub created_at: String,
    /// RFC 3339 of the last time the push service accepted a message.
    /// Absent until the first success.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_success_at: Option<String>,
    /// Redacted push-service host, see [`push_redacted_endpoint_host`].
    pub endpoint_host: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PushSubscriptions {
    pub subscriptions: Vec<PushSubscriptionInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushError {
    EndpointTooLong,
    EndpointInvalid,
    EndpointForbidden,
    KeysInvalid,
    ExpirationInvalid,
    SubscriptionNotFound,
    SubscriptionConflict,
    SubscriptionLimitReached,
    UserRecordMissing,
}

pub const PUSH_ERRORS: [PushError; 9] = [
    PushError::EndpointTooLong,
    PushError::EndpointInvalid,
    PushError::EndpointForbidden,
    PushError::KeysInvalid,
    PushError::ExpirationInvalid,
    PushError::SubscriptionNotFound,
    PushError::SubscriptionConflict,
    PushError::SubscriptionLimitReached,
    PushError::UserRecordMissing,
];

impl PushError {
    pub fn status(self) -> u16 {
        match self {
            Self::EndpointTooLong
            | Self::EndpointInvalid
            | Self::EndpointForbidden
            | Self::KeysInvalid
            | Self::ExpirationInvalid => 400,
            Self::SubscriptionNotFound => 404,
            Self::SubscriptionConflict | Self::SubscriptionLimitReached => 409,
            Self::UserRecordMissing => 403,
        }
    }

    pub fn code(self) -> &'static str {
        match self {
            Self::EndpointTooLong => "push_endpoint_too_long",
            Self::EndpointInvalid => "push_endpoint_invalid",
            Self::EndpointForbidden => "push_endpoint_forbidden",
            Self::KeysInvalid => "push_keys_invalid",
            Self::ExpirationInvalid => "push_expiration_invalid",
            Self::SubscriptionNotFound => "push_subscription_not_found",
            Self::SubscriptionConflict => "push_subscription_conflict",
            Self::SubscriptionLimitReached => "push_subscription_limit_reached",
            Self::UserRecordMissing => "push_user_record_missing",
        }
    }
}

/// Suffixes of host names that are local, private or reserved.
const FORBIDDEN_HOST_SUFFIXES: [&str; 13] = [
    "localhost",
    "local",
    "localdomain",
    "internal",
    "intranet",
    "lan",
    "home",
    "corp",
    "arpa",
    "test",
    "invalid",
    "example",
    "onion",
];

/// Checks a push endpoint and returns its lowercase DNS host name.
///
/// The endpoint must be an ASCII `https://` URL of at most
/// [`PUSH_ENDPOINT_MAX`] bytes, without user info, a fragment, a backslash or
/// whitespace. Only port 443, explicit or implicit, is allowed. The host must
/// be a DNS name: no IP literal in any notation, no single-label name and no
/// local or reserved suffix. The host must still resolve the name at send
/// time and refuse non-public addresses.
pub fn validate_push_endpoint(endpoint: &str) -> Result<String, PushError> {
    if endpoint.len() > PUSH_ENDPOINT_MAX {
        return Err(PushError::EndpointTooLong);
    }
    if endpoint.is_empty()
        || !endpoint
            .bytes()
            .all(|b| b.is_ascii_graphic() && b != b'\\' && b != b'#')
    {
        return Err(PushError::EndpointInvalid);
    }
    let rest = endpoint
        .strip_prefix("https://")
        .ok_or(PushError::EndpointInvalid)?;
    let end = rest.find(['/', '?']).unwrap_or(rest.len());
    let authority = &rest[..end];
    if authority.is_empty() || authority.contains(['@', '%']) {
        return Err(PushError::EndpointInvalid);
    }
    if authority.starts_with('[') || authority.contains(['[', ']']) {
        return Err(PushError::EndpointForbidden);
    }
    let host = match authority.split_once(':') {
        Some((h, "443")) => h,
        Some(_) => return Err(PushError::EndpointInvalid),
        None => authority,
    };
    if host.is_empty() || host.len() > 253 {
        return Err(PushError::EndpointInvalid);
    }
    let host = host.to_ascii_lowercase();
    let labels: Vec<&str> = host.split('.').collect();
    for label in &labels {
        if label.is_empty()
            || label.len() > 63
            || label.starts_with('-')
            || label.ends_with('-')
            || !label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err(PushError::EndpointInvalid);
        }
    }
    let last = labels[labels.len() - 1];
    // A numeric or hexadecimal last label is an IPv4 address or an alternative
    // notation that URL parsers read as one (2130706433, 0x7f.0.0.1, 127.1).
    let hex_number = last
        .strip_prefix("0x")
        .is_some_and(|h| h.bytes().all(|b| b.is_ascii_hexdigit()));
    if last.bytes().all(|b| b.is_ascii_digit()) || hex_number {
        return Err(PushError::EndpointForbidden);
    }
    if labels.len() < 2 || FORBIDDEN_HOST_SUFFIXES.contains(&last) {
        return Err(PushError::EndpointForbidden);
    }
    Ok(host)
}

/// Decodes base64url. Padding is accepted only if `allow_padding` and correct.
fn decode_base64url(value: &str, allow_padding: bool) -> Option<Vec<u8>> {
    let unpadded = value.trim_end_matches('=');
    let pad = value.len() - unpadded.len();
    if pad > 0 && (!allow_padding || value.len() % 4 != 0 || pad > 2) {
        return None;
    }
    if unpadded.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::new();
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for b in unpadded.bytes() {
        let n = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'-' => 62,
            b'_' => 63,
            _ => return None,
        };
        buf = (buf << 6) | u32::from(n);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buf >> bits) as u8);
            buf &= (1 << bits) - 1;
        }
    }
    if buf != 0 {
        return None;
    }
    Some(out)
}

fn decode_key(value: &str, max_encoded: usize) -> Option<Vec<u8>> {
    if value.is_empty() || value.len() > max_encoded {
        return None;
    }
    decode_base64url(value, true)
}

/// True when `value` is a 65-byte uncompressed P-256 public key in base64url
/// (first byte `0x04`). The host also checks that the point is on the curve.
pub fn is_push_public_key(value: &str) -> bool {
    decode_key(value, 88).is_some_and(|k| k.len() == PUSH_P256_PUBLIC_KEY_BYTES && k[0] == 4)
}

impl CreatePushSubscription {
    /// Checks the body in this order: endpoint, keys, expiration.
    /// `now_ms` is the current time in milliseconds since the Unix epoch.
    pub fn validate(&self, now_ms: u64) -> Result<String, PushError> {
        let host = validate_push_endpoint(&self.endpoint)?;
        if !is_push_public_key(&self.keys.p256dh) {
            return Err(PushError::KeysInvalid);
        }
        let auth_ok =
            decode_key(&self.keys.auth, 24).is_some_and(|k| k.len() == PUSH_AUTH_SECRET_BYTES);
        if !auth_ok {
            return Err(PushError::KeysInvalid);
        }
        if self.expiration_time.is_some_and(|t| t <= now_ms) {
            return Err(PushError::ExpirationInvalid);
        }
        Ok(host)
    }
}

/// Redacted host shown in listings: `***.` followed by the last two DNS
/// labels, without scheme, port, path or query.
pub fn push_redacted_endpoint_host(endpoint: &str) -> Result<String, PushError> {
    let host = validate_push_endpoint(endpoint)?;
    let labels: Vec<&str> = host.split('.').collect();
    Ok(format!(
        "***.{}.{}",
        labels[labels.len() - 2],
        labels[labels.len() - 1]
    ))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PushKind {
    ApprovalNeeded,
    DelegationApproval,
    OptionBoard,
    Delivery,
}

/// The four kinds sent by default to every subscription.
pub const PUSH_DEFAULT_KINDS: [PushKind; 4] = [
    PushKind::ApprovalNeeded,
    PushKind::DelegationApproval,
    PushKind::OptionBoard,
    PushKind::Delivery,
];

impl PushKind {
    /// Fixed title. Never derived from a message, a task or a bro's output.
    pub fn title(self) -> &'static str {
        match self {
            Self::ApprovalNeeded => "需要你审批",
            Self::DelegationApproval => "委派任务需要你审批",
            Self::OptionBoard => "选项板等待你选择",
            Self::Delivery => "有新的回复",
        }
    }

    pub fn ttl_secs(self) -> u32 {
        match self {
            Self::Delivery => PUSH_DELIVERY_TTL_SECS,
            _ => PUSH_ACTION_TTL_SECS,
        }
    }

    /// RFC 8030 `Urgency` header.
    pub fn urgency(self) -> &'static str {
        match self {
            Self::Delivery => "normal",
            _ => "high",
        }
    }
}

/// The decrypted push payload. These are the only fields; there is no body,
/// summary, question, prompt, task id or bro name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct PushPayload {
    pub v: u8,
    pub kind: PushKind,
    pub title: String,
    pub group_name: String,
    pub group_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub event_id: Option<String>,
}

fn valid_push_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= PUSH_ID_MAX
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b':' | b'.'))
}

fn clean_push_text(text: &str, max: usize) -> String {
    let cleaned: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.chars().count() <= max {
        return cleaned.to_string();
    }
    let mut cut: String = cleaned.chars().take(max - 1).collect();
    cut.push('…');
    cut
}

impl PushPayload {
    /// Builds the payload. `None` when `group_id` cannot be sent safely; the
    /// host then sends no push. An invalid `event_id` is omitted.
    pub fn new(
        kind: PushKind,
        group_name: &str,
        group_id: &str,
        event_id: Option<&str>,
    ) -> Option<Self> {
        if !valid_push_id(group_id) {
            return None;
        }
        let mut name = clean_push_text(group_name, PUSH_GROUP_NAME_MAX);
        if name.is_empty() {
            name = "群组".to_string();
        }
        Some(Self {
            v: PUSH_PAYLOAD_VERSION,
            kind,
            title: kind.title().to_string(),
            group_name: name,
            group_id: group_id.to_string(),
            event_id: event_id.filter(|id| valid_push_id(id)).map(str::to_string),
        })
    }
}

/// What the host does with the push service's HTTP response.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushResponseAction {
    /// 2xx: record `lastSuccessAt`.
    Success,
    /// 404 or 410: delete the subscription.
    DeleteSubscription,
    /// 429 or 5xx: retry within the retry and TTL limits.
    Retry,
    /// Any other status, redirects included: drop this message, keep the
    /// subscription, and do not follow a redirect.
    Drop,
}

pub fn push_response_action(status: u16) -> PushResponseAction {
    match status {
        200..=299 => PushResponseAction::Success,
        404 | 410 => PushResponseAction::DeleteSubscription,
        429 | 500..=599 => PushResponseAction::Retry,
        _ => PushResponseAction::Drop,
    }
}

/// Only an ordinary delivery is suppressed, and only when the token bound to
/// this subscription has a live SSE stream for the same group.
pub fn push_should_send(kind: PushKind, same_token_live_stream_for_group: bool) -> bool {
    !(kind == PushKind::Delivery && same_token_live_stream_for_group)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{error_codes, host_text, Event};
    use serde_json::{json, Value};
    use std::collections::HashSet;

    const NOW: u64 = 1_800_000_000_000;

    fn b64(bytes: &[u8]) -> String {
        const A: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
        let mut out = String::new();
        let mut buf = 0u32;
        let mut bits = 0;
        for &b in bytes {
            buf = (buf << 8) | u32::from(b);
            bits += 8;
            while bits >= 6 {
                bits -= 6;
                out.push(A[((buf >> bits) & 63) as usize] as char);
            }
            buf &= (1 << bits) - 1;
        }
        if bits > 0 {
            out.push(A[((buf << (6 - bits)) & 63) as usize] as char);
        }
        out
    }

    fn public_key() -> String {
        let mut k = vec![1u8; 65];
        k[0] = 4;
        b64(&k)
    }

    fn subscription(endpoint: &str) -> CreatePushSubscription {
        CreatePushSubscription {
            endpoint: endpoint.into(),
            keys: PushSubscriptionKeys {
                p256dh: public_key(),
                auth: b64(&[7u8; 16]),
            },
            expiration_time: None,
        }
    }

    #[test]
    fn push_subscription_browser_json_round_trips() {
        let mut wire = json!({
            "endpoint": "https://fcm.googleapis.com/fcm/send/secret-endpoint",
            "expirationTime": null,
            "keys": {"p256dh": public_key(), "auth": b64(&[7u8; 16])}
        });
        let s: CreatePushSubscription = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(
            s,
            subscription("https://fcm.googleapis.com/fcm/send/secret-endpoint")
        );
        assert_eq!(s.validate(NOW).unwrap(), "fcm.googleapis.com");

        wire["expirationTime"] = json!(NOW + 1000);
        let s: CreatePushSubscription = serde_json::from_value(wire.clone()).unwrap();
        assert_eq!(serde_json::to_value(&s).unwrap(), wire);
        assert_eq!(s.validate(NOW).unwrap(), "fcm.googleapis.com");
        assert_eq!(s.validate(NOW + 1000), Err(PushError::ExpirationInvalid));

        let debug = format!("{s:?} {:?}", s.keys);
        assert!(!debug.contains("secret-endpoint"));
        assert!(!debug.contains(&s.keys.auth));
        assert!(!debug.contains(&s.keys.p256dh));

        for field in ["userId", "tokenId", "preferences"] {
            let mut bad = wire.clone();
            bad[field] = json!("x");
            assert!(serde_json::from_value::<CreatePushSubscription>(bad).is_err());
        }
    }

    #[test]
    fn push_responses_expose_only_public_and_redacted_fields() {
        let key = VapidPublicKey {
            public_key: public_key(),
        };
        let v = serde_json::to_value(&key).unwrap();
        assert_eq!(v, json!({"publicKey": public_key()}));
        assert_eq!(serde_json::from_value::<VapidPublicKey>(v).unwrap(), key);

        let mut info = PushSubscriptionInfo {
            id: "sub-1".into(),
            created_at: "2026-12-30T00:00:00.000Z".into(),
            last_success_at: None,
            endpoint_host: push_redacted_endpoint_host(
                "https://updates.push.services.mozilla.com/wpush/v2/secret?x=1",
            )
            .unwrap(),
        };
        assert_eq!(
            serde_json::to_value(&info).unwrap(),
            json!({
                "id": "sub-1",
                "createdAt": "2026-12-30T00:00:00.000Z",
                "endpointHost": "***.mozilla.com"
            })
        );
        info.last_success_at = Some("2026-12-30T00:01:00.000Z".into());
        let list = PushSubscriptions {
            subscriptions: vec![info],
        };
        let v = serde_json::to_value(&list).unwrap();
        assert_eq!(
            v["subscriptions"][0]["lastSuccessAt"],
            "2026-12-30T00:01:00.000Z"
        );
        assert_eq!(
            serde_json::from_value::<PushSubscriptions>(v).unwrap(),
            list
        );
    }

    #[test]
    fn push_payload_has_no_body_or_content_and_round_trips() {
        for kind in PUSH_DEFAULT_KINDS {
            let p = PushPayload::new(kind, "项目组", "g1", Some("e1")).unwrap();
            let v = serde_json::to_value(&p).unwrap();
            let keys: HashSet<&str> = v.as_object().unwrap().keys().map(String::as_str).collect();
            assert_eq!(
                keys,
                HashSet::from(["v", "kind", "title", "groupName", "groupId", "eventId"])
            );
            assert_eq!(v["v"], 1);
            assert_eq!(v["title"], kind.title());
            assert_eq!(serde_json::from_value::<PushPayload>(v.clone()).unwrap(), p);
            for extra in [
                "body", "content", "summary", "message", "taskId", "prompt", "url",
            ] {
                let mut bad = v.clone();
                bad[extra] = json!("secret");
                assert!(
                    serde_json::from_value::<PushPayload>(bad).is_err(),
                    "{extra}"
                );
            }
        }
        let p = PushPayload::new(PushKind::Delivery, "项目组", "g1", None).unwrap();
        let v = serde_json::to_value(&p).unwrap();
        assert!(v.get("eventId").is_none());
        assert_eq!(v["kind"], "delivery");
        assert_eq!(serde_json::from_value::<PushPayload>(v).unwrap(), p);
    }

    #[test]
    fn push_payload_respects_length_limits() {
        for kind in PUSH_DEFAULT_KINDS {
            for name in [
                "字".repeat(500),
                "😀".repeat(500),
                "\"".repeat(500),
                "\\\n\u{0001}".repeat(500),
            ] {
                let p = PushPayload::new(
                    kind,
                    &name,
                    &"g".repeat(PUSH_ID_MAX),
                    Some(&"e".repeat(PUSH_ID_MAX)),
                )
                .unwrap();
                assert_eq!(p.group_name.chars().count(), PUSH_GROUP_NAME_MAX);
                assert!(p.group_name.ends_with('…'));
                assert!(p.title.chars().count() <= PUSH_TITLE_MAX);
                assert!(!p.group_name.chars().any(char::is_control));
                assert!(serde_json::to_vec(&p).unwrap().len() <= PUSH_PAYLOAD_MAX_BYTES);
            }
        }
        assert_eq!(
            PushPayload::new(PushKind::Delivery, " \n ", "g1", None)
                .unwrap()
                .group_name,
            "群组"
        );
        assert!(PushPayload::new(PushKind::Delivery, "g", "", None).is_none());
        assert!(
            PushPayload::new(PushKind::Delivery, "g", &"g".repeat(PUSH_ID_MAX + 1), None).is_none()
        );
        assert!(PushPayload::new(PushKind::Delivery, "g", "../x", None).is_none());
        let p = PushPayload::new(
            PushKind::Delivery,
            "g",
            "g1",
            Some(&"e".repeat(PUSH_ID_MAX + 1)),
        )
        .unwrap();
        assert_eq!(p.event_id, None);
    }

    #[test]
    fn push_endpoint_accepts_public_https_push_services() {
        for (url, host) in [
            (
                "https://fcm.googleapis.com/fcm/send/abc",
                "fcm.googleapis.com",
            ),
            (
                "https://updates.push.services.mozilla.com/wpush/v2/abc",
                "updates.push.services.mozilla.com",
            ),
            ("https://web.push.apple.com/Qabc", "web.push.apple.com"),
            (
                "https://WN2.notify.windows.com:443/w/?token=abc",
                "wn2.notify.windows.com",
            ),
            ("https://push.xn--fsq.com/a", "push.xn--fsq.com"),
        ] {
            assert_eq!(validate_push_endpoint(url).as_deref(), Ok(host), "{url}");
        }
    }

    #[test]
    fn push_endpoint_rejects_malformed_private_and_oversized_urls() {
        let invalid = [
            "",
            "http://fcm.googleapis.com/send",
            "ftp://fcm.googleapis.com/send",
            "//fcm.googleapis.com/send",
            "https:///send",
            "https://user:pass@fcm.googleapis.com/send",
            "https://fcm.googleapis.com@127.0.0.1/send",
            "https://fcm.googleapis.com:8443/send",
            "https://fcm.googleapis.com:/send",
            "https://fcm.googleapis.com/send#frag",
            "https://fcm.googleapis.com./send",
            "https://fcm..googleapis.com/send",
            "https://fcm.googleapis.com\\@127.0.0.1/send",
            " https://fcm.googleapis.com/send",
            "https://fcm.googleapis.com/se nd",
            "https://fcm.googleapis.com/send\n",
            "https://%31%32%37.0.0.1/send",
            "https://::1/send",
        ];
        for url in invalid {
            let e = validate_push_endpoint(url).unwrap_err();
            assert_eq!(
                (e.status(), e.code()),
                (400, "push_endpoint_invalid"),
                "{url}"
            );
        }
        let forbidden = [
            "https://127.0.0.1/send",
            "https://10.0.0.1/send",
            "https://192.168.1.1/send",
            "https://169.254.169.254/latest",
            "https://8.8.8.8/send",
            "https://[::1]/send",
            "https://[::ffff:127.0.0.1]/send",
            "https://2130706433/send",
            "https://127.1/send",
            "https://0x7f.0.0.1/send",
            "https://0x7f000001/send",
            "https://localhost/send",
            "https://LOCALHOST/send",
            "https://a.localhost/send",
            "https://printer.local/send",
            "https://service.internal/send",
            "https://router.home.arpa/send",
            "https://nas.lan/send",
            "https://intranet/send",
            "https://push.test/send",
        ];
        for url in forbidden {
            let e = validate_push_endpoint(url).unwrap_err();
            assert_eq!(
                (e.status(), e.code()),
                (400, "push_endpoint_forbidden"),
                "{url}"
            );
        }
        let prefix = "https://fcm.googleapis.com/";
        let exact = format!("{prefix}{}", "a".repeat(PUSH_ENDPOINT_MAX - prefix.len()));
        assert!(validate_push_endpoint(&exact).is_ok());
        let e = validate_push_endpoint(&(exact + "a")).unwrap_err();
        assert_eq!((e.status(), e.code()), (400, "push_endpoint_too_long"));
    }

    #[test]
    fn push_subscription_rejects_invalid_keys() {
        let good = subscription("https://web.push.apple.com/abc");
        let mut compressed = vec![1u8; 65];
        compressed[0] = 2;
        for bad in [
            String::new(),
            "not valid!".to_string(),
            b64(&compressed),
            b64(&[4u8; 64]),
            b64(&[4u8; 66]),
            public_key() + "==",
        ] {
            let mut s = good.clone();
            s.keys.p256dh = bad;
            if s.keys.p256dh == good.keys.p256dh {
                continue;
            }
            // One padding character is also wrong length here.
            assert_eq!(
                s.validate(NOW),
                Err(PushError::KeysInvalid),
                "{}",
                s.keys.p256dh
            );
        }
        for bad in [
            String::new(),
            b64(&[7u8; 15]),
            b64(&[7u8; 17]),
            "++++++++++++++++++++++".into(),
        ] {
            let mut s = good.clone();
            s.keys.auth = bad;
            assert_eq!(s.validate(NOW), Err(PushError::KeysInvalid));
        }
        let mut padded = good.clone();
        padded.keys.auth.push_str("==");
        assert!(padded.validate(NOW).is_ok());
    }

    #[test]
    fn push_delivery_rules_for_responses_ttl_and_live_streams() {
        assert_eq!(push_response_action(201), PushResponseAction::Success);
        for s in [404, 410] {
            assert_eq!(
                push_response_action(s),
                PushResponseAction::DeleteSubscription
            );
        }
        for s in [429, 500, 503] {
            assert_eq!(push_response_action(s), PushResponseAction::Retry);
        }
        for s in [301, 302, 307, 400, 401, 403, 413] {
            assert_eq!(push_response_action(s), PushResponseAction::Drop);
        }
        assert_eq!(PushKind::ApprovalNeeded.ttl_secs(), 3600);
        assert_eq!(PushKind::ApprovalNeeded.urgency(), "high");
        assert_eq!(PushKind::DelegationApproval.urgency(), "high");
        assert_eq!(PushKind::OptionBoard.ttl_secs(), 3600);
        assert_eq!(PushKind::Delivery.ttl_secs(), 900);
        assert_eq!(PushKind::Delivery.urgency(), "normal");
        assert!(!push_should_send(PushKind::Delivery, true));
        assert!(push_should_send(PushKind::Delivery, false));
        for kind in [
            PushKind::ApprovalNeeded,
            PushKind::DelegationApproval,
            PushKind::OptionBoard,
        ] {
            assert!(push_should_send(kind, true));
        }
    }

    #[test]
    fn push_error_codes_are_unique_and_mapped() {
        let mut codes = HashSet::new();
        let mut texts = HashSet::new();
        for e in PUSH_ERRORS {
            let code = e.code();
            assert!(codes.insert(code));
            let matches: Vec<_> = error_codes::ERROR_CODES
                .iter()
                .filter(|(_, c)| *c == code)
                .collect();
            assert_eq!(matches.len(), 1, "{code}");
            let text = matches[0].0;
            assert!(texts.insert(text), "{code}");
            assert_eq!(error_codes::code_for_message(text), Some(code));
            let name = code.to_uppercase();
            assert_eq!(
                host_text::HOST_UI_STRINGS
                    .iter()
                    .filter(|(n, t)| *n == name && *t == text)
                    .count(),
                1,
                "{code}"
            );
        }
    }

    #[test]
    fn existing_events_keep_their_v0414_wire_format() {
        let old: Vec<Value> = vec![
            json!({"type":"message","id":"m1","kind":"text","body":"hi","createdAt":"2026-12-30T00:00:00.000Z"}),
            json!({"type":"delivery","id":"d1","summary":"done","path":"tasks/t1/result.txt","briefing":false,"createdAt":"2026-12-30T00:00:00.000Z","taskId":"t1","botId":"bot-a","botName":"A"}),
            json!({"type":"approval","id":"a1","botId":"bot-a","botName":"A","action":"send","summary":"s","path":null,"decision":null,"createdAt":"2026-12-30T00:00:00.000Z","answeredAt":null,"answeredBy":null}),
        ];
        let page = json!({"events": old});
        let decoded: crate::Events = serde_json::from_value(page.clone()).unwrap();
        assert_eq!(serde_json::to_value(&decoded).unwrap(), page);

        let card = json!({
            "type":"delivery","id":"c1","summary":"选哪个？","path":"","briefing":false,
            "createdAt":"2026-12-30T00:00:00.000Z","botId":"bot-a","botName":"A",
            "component":{"kind":"option_board","fallbackText":"选哪个？","botId":"bot-a","botName":"A",
                "question":"选哪个？","options":[{"id":"a","label":"甲"},{"id":"b","label":"乙"}],
                "multi":false,"answer":null,"answeredAt":null,"answeredBy":null}
        });
        let decoded: crate::ComponentDelivery = serde_json::from_value(card.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), card);

        let thread = json!({
            "groupId":"g1",
            "rootMessage":{"id":"m1","kind":"text","body":"hi","createdAt":"2026-12-30T00:00:00.000Z"},
            "events": old,
            "replyCount": 3
        });
        let decoded: crate::v045::ThreadEvents = serde_json::from_value(thread).unwrap();
        assert_eq!(decoded.events.len(), 3);
        assert!(matches!(decoded.events[0], Event::Message { .. }));
    }
}
