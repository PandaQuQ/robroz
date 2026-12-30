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
/// Most non-exempt push messages (`delivery`, `option_board`) sent to one user in one minute.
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

/// Classification of a resolved push-service address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushAddressClass {
    /// Allowed destination.
    Public,
    /// 0.0.0.0/8 or ::/128.
    Unspecified,
    /// RFC 1918 private IPv4.
    Private,
    /// 100.64.0.0/10 shared address space.
    Shared,
    Loopback,
    LinkLocal,
    /// IPv6 fc00::/7.
    UniqueLocal,
    Multicast,
    /// Any IPv4-mapped IPv6 address, ::ffff:0:0/96.
    Ipv4Mapped,
    /// Other special-purpose, documentation, reserved or translation ranges.
    Reserved,
}

/// Blocked IPv4 ranges as (network, prefix length, class).
pub const PUSH_BLOCKED_IPV4: [(std::net::Ipv4Addr, u8, PushAddressClass); 15] = {
    use std::net::Ipv4Addr as A;
    use PushAddressClass as C;
    [
        (A::new(0, 0, 0, 0), 8, C::Unspecified),
        (A::new(10, 0, 0, 0), 8, C::Private),
        (A::new(100, 64, 0, 0), 10, C::Shared),
        (A::new(127, 0, 0, 0), 8, C::Loopback),
        (A::new(169, 254, 0, 0), 16, C::LinkLocal),
        (A::new(172, 16, 0, 0), 12, C::Private),
        (A::new(192, 0, 0, 0), 24, C::Reserved),
        (A::new(192, 0, 2, 0), 24, C::Reserved),
        (A::new(192, 88, 99, 0), 24, C::Reserved),
        (A::new(192, 168, 0, 0), 16, C::Private),
        (A::new(198, 18, 0, 0), 15, C::Reserved),
        (A::new(198, 51, 100, 0), 24, C::Reserved),
        (A::new(203, 0, 113, 0), 24, C::Reserved),
        (A::new(224, 0, 0, 0), 4, C::Multicast),
        (A::new(240, 0, 0, 0), 4, C::Reserved),
    ]
};

/// Blocked IPv6 ranges as (network, prefix length, class), checked in order.
/// Any IPv6 address outside 2000::/3 that matches none of these is also
/// blocked as [`PushAddressClass::Reserved`].
pub const PUSH_BLOCKED_IPV6: [(std::net::Ipv6Addr, u8, PushAddressClass); 16] = {
    use std::net::Ipv6Addr as A;
    use PushAddressClass as C;
    [
        (A::new(0, 0, 0, 0, 0, 0, 0, 0), 128, C::Unspecified),
        (A::new(0, 0, 0, 0, 0, 0, 0, 1), 128, C::Loopback),
        (A::new(0, 0, 0, 0, 0, 0xffff, 0, 0), 96, C::Ipv4Mapped),
        (A::new(0, 0, 0, 0, 0, 0, 0, 0), 96, C::Reserved),
        (A::new(0, 0, 0, 0, 0xffff, 0, 0, 0), 96, C::Reserved),
        (A::new(0x64, 0xff9b, 0, 0, 0, 0, 0, 0), 96, C::Reserved),
        (A::new(0x64, 0xff9b, 1, 0, 0, 0, 0, 0), 48, C::Reserved),
        (A::new(0x100, 0, 0, 0, 0, 0, 0, 0), 64, C::Reserved),
        (A::new(0x2001, 0, 0, 0, 0, 0, 0, 0), 23, C::Reserved),
        (A::new(0x2001, 0xdb8, 0, 0, 0, 0, 0, 0), 32, C::Reserved),
        (A::new(0x2002, 0, 0, 0, 0, 0, 0, 0), 16, C::Reserved),
        (A::new(0x3fff, 0, 0, 0, 0, 0, 0, 0), 20, C::Reserved),
        (A::new(0x5f00, 0, 0, 0, 0, 0, 0, 0), 16, C::Reserved),
        (A::new(0xfc00, 0, 0, 0, 0, 0, 0, 0), 7, C::UniqueLocal),
        (A::new(0xfe80, 0, 0, 0, 0, 0, 0, 0), 10, C::LinkLocal),
        (A::new(0xff00, 0, 0, 0, 0, 0, 0, 0), 8, C::Multicast),
    ]
};

/// Classifies an IP address with the standard library only.
pub fn classify_push_address(addr: std::net::IpAddr) -> PushAddressClass {
    match addr {
        std::net::IpAddr::V4(v4) => {
            let v = u32::from(v4);
            for (net, len, class) in PUSH_BLOCKED_IPV4 {
                let mask = u32::MAX << (32 - u32::from(len));
                if v & mask == u32::from(net) & mask {
                    return class;
                }
            }
            PushAddressClass::Public
        }
        std::net::IpAddr::V6(v6) => {
            let v = u128::from(v6);
            for (net, len, class) in PUSH_BLOCKED_IPV6 {
                let mask = u128::MAX << (128 - u32::from(len));
                if v & mask == u128::from(net) & mask {
                    return class;
                }
            }
            // Only global unicast 2000::/3 may be used. This also blocks the
            // deprecated site-local range fec0::/10.
            if v >> 125 == 0b001 {
                PushAddressClass::Public
            } else {
                PushAddressClass::Reserved
            }
        }
    }
}

/// True only when DNS returned at least one address and every address is
/// public. The host calls this at registration and before every send and
/// retry, and connects only to one of these checked addresses.
pub fn push_resolved_addresses_allowed(addrs: &[std::net::IpAddr]) -> bool {
    !addrs.is_empty()
        && addrs
            .iter()
            .all(|a| classify_push_address(*a) == PushAddressClass::Public)
}

impl PushKind {
    /// Approval notifications are coalesced but never dropped by the
    /// per-user per-minute cap, and do not count toward it.
    pub fn exempt_from_rate_limit(self) -> bool {
        matches!(self, Self::ApprovalNeeded | Self::DelegationApproval)
    }
}

/// Whether the per-user per-minute cap allows sending this message.
/// `sent_in_last_minute` counts only non-exempt messages.
pub fn push_rate_limit_allows(kind: PushKind, sent_in_last_minute: usize) -> bool {
    kind.exempt_from_rate_limit() || sent_in_last_minute < PUSH_USER_RATE_PER_MINUTE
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

    #[test]
    fn push_address_classification_covers_blocked_ranges_and_boundaries() {
        use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
        use PushAddressClass as C;

        for (net, len, class) in PUSH_BLOCKED_IPV4 {
            let first = u32::from(net);
            let last = first | (u32::MAX >> u32::from(len));
            for value in [first, last] {
                let ip = IpAddr::V4(Ipv4Addr::from(value));
                assert_eq!(classify_push_address(ip), class, "{ip} ({net}/{len})");
            }
        }
        for (net, len, class) in PUSH_BLOCKED_IPV6 {
            let first = u128::from(net);
            let last = if len == 128 {
                first
            } else {
                first | (u128::MAX >> u32::from(len))
            };
            for value in [first, last] {
                // :: and ::1 lie inside ::/96 and have their own classes.
                if len == 96 && first == 0 && value <= 1 {
                    continue;
                }
                let ip = IpAddr::V6(Ipv6Addr::from(value));
                assert_eq!(classify_push_address(ip), class, "{ip} ({net}/{len})");
            }
        }

        for (ip, class) in [
            ("0.0.0.0", C::Unspecified),
            ("10.1.2.3", C::Private),
            ("172.16.0.1", C::Private),
            ("192.168.1.1", C::Private),
            ("127.0.0.1", C::Loopback),
            ("169.254.169.254", C::LinkLocal),
            ("224.0.0.1", C::Multicast),
            ("255.255.255.255", C::Reserved),
            ("::", C::Unspecified),
            ("::1", C::Loopback),
            ("fc00::1", C::UniqueLocal),
            ("fd12:3456::1", C::UniqueLocal),
            ("fe80::1", C::LinkLocal),
            ("fec0::1", C::Reserved),
            ("ff02::1", C::Multicast),
            ("::ffff:127.0.0.1", C::Ipv4Mapped),
            ("::ffff:10.0.0.1", C::Ipv4Mapped),
            ("::ffff:169.254.169.254", C::Ipv4Mapped),
            ("::ffff:0.0.0.0", C::Ipv4Mapped),
            ("::ffff:224.0.0.1", C::Ipv4Mapped),
            ("::ffff:8.8.8.8", C::Ipv4Mapped),
        ] {
            assert_eq!(classify_push_address(ip.parse().unwrap()), class, "{ip}");
        }

        for ip in [
            "1.0.0.0",
            "8.8.8.8",
            "9.255.255.255",
            "11.0.0.0",
            "100.63.255.255",
            "100.128.0.0",
            "126.255.255.255",
            "128.0.0.0",
            "169.253.255.255",
            "169.255.0.0",
            "172.15.255.255",
            "172.32.0.0",
            "192.167.255.255",
            "192.169.0.0",
            "223.255.255.255",
            "2001:4860:4860::8888",
            "2606:4700:4700::1111",
            "2a00:1450::1",
        ] {
            assert_eq!(
                classify_push_address(ip.parse().unwrap()),
                C::Public,
                "{ip}"
            );
        }
    }

    #[test]
    fn push_resolved_addresses_require_every_answer_to_be_public() {
        let ips = |list: &[&str]| -> Vec<std::net::IpAddr> {
            list.iter().map(|s| s.parse().unwrap()).collect()
        };
        assert!(push_resolved_addresses_allowed(&ips(&[
            "8.8.8.8",
            "2606:4700:4700::1111"
        ])));
        assert!(!push_resolved_addresses_allowed(&[]));
        for bad in [
            "127.0.0.1",
            "10.0.0.1",
            "169.254.1.1",
            "fd00::1",
            "fe80::1",
            "::1",
            "::ffff:8.8.8.8",
        ] {
            assert!(
                !push_resolved_addresses_allowed(&ips(&["8.8.8.8", bad])),
                "{bad}"
            );
        }
    }

    #[test]
    fn push_approval_kinds_are_exempt_from_the_per_minute_cap() {
        for kind in [PushKind::Delivery, PushKind::OptionBoard] {
            assert!(!kind.exempt_from_rate_limit());
            assert!(push_rate_limit_allows(kind, PUSH_USER_RATE_PER_MINUTE - 1));
            assert!(!push_rate_limit_allows(kind, PUSH_USER_RATE_PER_MINUTE));
        }
        for kind in [PushKind::ApprovalNeeded, PushKind::DelegationApproval] {
            assert!(kind.exempt_from_rate_limit());
            for sent in [0, PUSH_USER_RATE_PER_MINUTE, usize::MAX] {
                assert!(push_rate_limit_allows(kind, sent));
            }
        }
    }
}
