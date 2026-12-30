//! Listener guard, API token, and failed-token rate limiting (#234).
//!
//! - Default listener is loopback (`127.0.0.1:8790`); local use needs no token.
//! - Binding anything that is not loopback refuses to start unless a token is set.
//! - The token comes only from `ROBROZ_TOKEN` or a file named by
//!   `ROBROZ_TOKEN_FILE`. It is never printed: [`ApiToken`]'s `Debug` is redacted
//!   and no error message includes it.
//! - When a token is set, every `/api` request needs `Authorization: Bearer <token>`,
//!   on loopback too.
//! - Failed token attempts are counted per IPv4 address or per IPv6 `/64` prefix
//!   (IPv4-mapped IPv6 `::ffff:a.b.c.d` normalizes to its IPv4 address). Over the
//!   limit, the host returns `429 Too Many Requests` with a `Retry-After` header.
//! - Client IP comes from the TCP connection's peer address by default.
//!   `X-Forwarded-For` is read only when `ROBROZ_TRUSTED_PROXIES` explicitly
//!   matches the peer address.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::extract::Json;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::Router;
use rusqlite::Connection;

/// Shortest token accepted, so a non-loopback host is not guarded by `123`.
pub const TOKEN_MIN_LEN: usize = 16;

/// Default maximum failed bearer token attempts per bucket within [`DEFAULT_RATE_LIMIT_WINDOW`].
pub const DEFAULT_RATE_LIMIT_MAX_FAILURES: usize = 20;

/// Default sliding window for failed bearer token attempts.
pub const DEFAULT_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(60);

/// Hard cap on tracked client buckets so an IP-spray cannot grow memory without bound.
const MAX_TRACKED_BUCKETS: usize = 4096;

/// Chinese error body returned with `429 Too Many Requests`.
const TOO_MANY_ATTEMPTS: &str = "令牌尝试次数过多，请稍后再试";

#[derive(Clone, PartialEq, Eq)]
pub struct ApiToken(String);

impl std::fmt::Debug for ApiToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("ApiToken(***)")
    }
}

impl ApiToken {
    /// Trims surrounding whitespace (token files end with a newline). Empty means unset.
    pub fn parse(raw: &str) -> Result<Option<Self>, String> {
        let token = raw.trim();
        if token.is_empty() {
            return Ok(None);
        }
        if token.chars().count() < TOKEN_MIN_LEN {
            return Err(format!("令牌太短，至少 {TOKEN_MIN_LEN} 个字符"));
        }
        if token.chars().any(char::is_whitespace) {
            return Err("令牌里不能有空白字符".into());
        }
        Ok(Some(Self(token.to_string())))
    }

    /// Constant-time compare, so response timing does not leak the token.
    fn matches(&self, given: &str) -> bool {
        let (a, b) = (self.0.as_bytes(), given.as_bytes());
        if a.len() != b.len() {
            return false;
        }
        a.iter().zip(b).fold(0u8, |acc, (x, y)| acc | (x ^ y)) == 0
    }
}

/// `ROBROZ_TOKEN` wins; otherwise read `ROBROZ_TOKEN_FILE`. Setting both is an error.
pub fn token_from(
    env_token: Option<String>,
    token_file: Option<String>,
) -> Result<Option<ApiToken>, String> {
    match (
        env_token.filter(|v| !v.trim().is_empty()),
        token_file.filter(|v| !v.trim().is_empty()),
    ) {
        (Some(_), Some(_)) => Err("ROBROZ_TOKEN 和 ROBROZ_TOKEN_FILE 只能设一个".into()),
        (Some(raw), None) => ApiToken::parse(&raw).map_err(|e| format!("ROBROZ_TOKEN: {e}")),
        (None, Some(path)) => {
            let raw = std::fs::read_to_string(&path)
                .map_err(|e| format!("读不了 ROBROZ_TOKEN_FILE {path}: {e}"))?;
            ApiToken::parse(&raw).map_err(|e| format!("ROBROZ_TOKEN_FILE: {e}"))
        }
        (None, None) => Ok(None),
    }
}

pub fn token_from_env() -> Result<Option<ApiToken>, String> {
    token_from(
        std::env::var("ROBROZ_TOKEN").ok(),
        std::env::var("ROBROZ_TOKEN_FILE").ok(),
    )
}

/// Startup guard: a non-loopback listener without a token is refused.
pub fn check_listener(addr: SocketAddr, token: Option<&ApiToken>) -> Result<(), String> {
    if addr.ip().is_loopback() || token.is_some() {
        Ok(())
    } else {
        Err(format!(
            "拒绝启动：{addr} 不是本机回环地址，必须先设置 ROBROZ_TOKEN 或 ROBROZ_TOKEN_FILE"
        ))
    }
}

/// Rate-limit bucket key: exact IPv4 address or IPv6 `/64` prefix.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum IpBucket {
    V4(Ipv4Addr),
    V6Prefix(u64),
}

impl IpBucket {
    /// Normalize an IP into its rate-limit bucket:
    /// - IPv4 -> exact address
    /// - IPv4-mapped IPv6 (`::ffff:a.b.c.d`) -> corresponding IPv4 address
    /// - IPv6 -> top 64 bits (`/64` prefix)
    pub fn from_ip(ip: IpAddr) -> Self {
        match ip {
            IpAddr::V4(v4) => Self::V4(v4),
            IpAddr::V6(v6) => {
                if let Some(v4) = v6.to_ipv4_mapped() {
                    Self::V4(v4)
                } else {
                    Self::V6Prefix((u128::from(v6) >> 64) as u64)
                }
            }
        }
    }
}

/// One IPv4 or IPv6 CIDR network entry in [`TrustedProxies`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum IpNet {
    V4 { network: u32, mask: u32 },
    V6 { network: u128, mask: u128 },
}

impl IpNet {
    fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        let (addr_str, prefix_opt) = match trimmed.split_once('/') {
            Some((a, p)) => (a.trim(), Some(p.trim())),
            None => (trimmed, None),
        };
        let ip: IpAddr = addr_str
            .parse()
            .map_err(|_| format!("ROBROZ_TRUSTED_PROXIES 包含非法 IP/CIDR: {trimmed}"))?;
        match ip {
            IpAddr::V4(v4) => {
                let prefix: u32 = match prefix_opt {
                    Some(p) => p
                        .parse()
                        .map_err(|_| format!("ROBROZ_TRUSTED_PROXIES 前缀非法: {trimmed}"))?,
                    None => 32,
                };
                if prefix > 32 {
                    return Err(format!(
                        "ROBROZ_TRUSTED_PROXIES IPv4 前缀超出 32: {trimmed}"
                    ));
                }
                let mask = if prefix == 0 {
                    0
                } else {
                    u32::MAX << (32 - prefix)
                };
                Ok(Self::V4 {
                    network: u32::from(v4) & mask,
                    mask,
                })
            }
            IpAddr::V6(v6) => {
                let prefix: u32 = match prefix_opt {
                    Some(p) => p
                        .parse()
                        .map_err(|_| format!("ROBROZ_TRUSTED_PROXIES 前缀非法: {trimmed}"))?,
                    None => 128,
                };
                if prefix > 128 {
                    return Err(format!(
                        "ROBROZ_TRUSTED_PROXIES IPv6 前缀超出 128: {trimmed}"
                    ));
                }
                let mask = if prefix == 0 {
                    0
                } else {
                    u128::MAX << (128 - prefix)
                };
                Ok(Self::V6 {
                    network: u128::from(v6) & mask,
                    mask,
                })
            }
        }
    }

    fn contains(&self, ip: IpAddr) -> bool {
        match (*self, ip) {
            (Self::V4 { network, mask }, IpAddr::V4(v4)) => (u32::from(v4) & mask) == network,
            (Self::V4 { network, mask }, IpAddr::V6(v6)) => v6
                .to_ipv4_mapped()
                .is_some_and(|v4| (u32::from(v4) & mask) == network),
            (Self::V6 { network, mask }, IpAddr::V6(v6)) => (u128::from(v6) & mask) == network,
            (Self::V6 { .. }, IpAddr::V4(_)) => false,
        }
    }
}

/// Explicitly configured reverse-proxy addresses/CIDRs allowed to supply `X-Forwarded-For`.
/// Empty by default: `X-Forwarded-For` is ignored unless the peer IP matches an entry here.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrustedProxies {
    nets: Vec<IpNet>,
}

impl TrustedProxies {
    /// Parse a comma-separated list of IPv4/IPv6 addresses or CIDRs. Empty means trust none.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let mut nets = Vec::new();
        for part in raw.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            nets.push(IpNet::parse(trimmed)?);
        }
        Ok(Self { nets })
    }

    pub fn from_env() -> Result<Self, String> {
        match std::env::var("ROBROZ_TRUSTED_PROXIES") {
            Ok(raw) => Self::parse(&raw),
            Err(_) => Ok(Self::default()),
        }
    }

    pub fn is_trusted(&self, ip: IpAddr) -> bool {
        self.nets.iter().any(|net| net.contains(ip))
    }
}

/// Resolve the client IP for rate limiting:
/// - Always uses `peer_ip` when `trusted_proxies` does not match `peer_ip`.
/// - When `peer_ip` is trusted, walks `X-Forwarded-For` from right to left,
///   skipping trusted proxy hops, and returns the first untrusted IP.
pub fn resolve_client_ip(
    peer_ip: IpAddr,
    xff_header: Option<&str>,
    trusted_proxies: &TrustedProxies,
) -> IpAddr {
    if !trusted_proxies.is_trusted(peer_ip) {
        return peer_ip;
    }
    let Some(xff) = xff_header else {
        return peer_ip;
    };
    let mut last_valid = peer_ip;
    for part in xff.rsplit(',') {
        let Ok(candidate) = part.trim().parse::<IpAddr>() else {
            // Stop walking on malformed hop so a spoofed prefix cannot override.
            break;
        };
        last_valid = candidate;
        if !trusted_proxies.is_trusted(candidate) {
            return candidate;
        }
    }
    last_valid
}

/// Sliding-window failed-token rate limiter keyed by [`IpBucket`].
#[derive(Clone)]
pub struct AuthRateLimiter {
    max_failures: usize,
    window: Duration,
    buckets: Arc<Mutex<HashMap<IpBucket, VecDeque<Instant>>>>,
}

impl Default for AuthRateLimiter {
    fn default() -> Self {
        Self::new(DEFAULT_RATE_LIMIT_MAX_FAILURES, DEFAULT_RATE_LIMIT_WINDOW)
    }
}

impl AuthRateLimiter {
    pub fn new(max_failures: usize, window: Duration) -> Self {
        Self {
            max_failures: max_failures.max(1),
            window: window.max(Duration::from_secs(1)),
            buckets: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// Returns `Some(retry_after_secs)` if `bucket` has already reached `max_failures`
    /// within the active sliding window.
    pub fn check_limited(&self, bucket: IpBucket, now: Instant) -> Option<u64> {
        let mut map = self
            .buckets
            .lock()
            .expect("auth rate limiter lock poisoned");
        let entries = map.get_mut(&bucket)?;
        prune_expired(entries, now, self.window);
        if entries.is_empty() {
            map.remove(&bucket);
            return None;
        }
        if entries.len() >= self.max_failures {
            Some(retry_after_secs(entries.front().copied(), now, self.window))
        } else {
            None
        }
    }

    /// Record one failed bearer-token attempt. Returns `Some(retry_after_secs)` if this
    /// failure pushes `bucket` over `max_failures`, or `None` if it is still within limit.
    pub fn record_failure(&self, bucket: IpBucket, now: Instant) -> Option<u64> {
        let mut map = self
            .buckets
            .lock()
            .expect("auth rate limiter lock poisoned");
        if !map.contains_key(&bucket) && map.len() >= MAX_TRACKED_BUCKETS {
            // First drop fully expired buckets; if still full, drop the stalest bucket.
            map.retain(|_, q| {
                prune_expired(q, now, self.window);
                !q.is_empty()
            });
            if map.len() >= MAX_TRACKED_BUCKETS {
                if let Some(oldest_key) = map
                    .iter()
                    .min_by_key(|(_, q)| q.back().copied())
                    .map(|(k, _)| *k)
                {
                    map.remove(&oldest_key);
                }
            }
        }
        let entries = map.entry(bucket).or_default();
        prune_expired(entries, now, self.window);
        entries.push_back(now);
        if entries.len() > self.max_failures {
            Some(retry_after_secs(entries.front().copied(), now, self.window))
        } else {
            None
        }
    }
}

fn prune_expired(entries: &mut VecDeque<Instant>, now: Instant, window: Duration) {
    while let Some(&front) = entries.front() {
        if now.saturating_duration_since(front) >= window {
            entries.pop_front();
        } else {
            break;
        }
    }
}

fn retry_after_secs(oldest: Option<Instant>, now: Instant, window: Duration) -> u64 {
    let remaining = oldest
        .and_then(|t| window.checked_sub(now.saturating_duration_since(t)))
        .unwrap_or(Duration::from_secs(1));
    // Round up to at least 1 second so the client waits past the window boundary.
    let secs = remaining.as_secs() + u64::from(remaining.subsec_nanos() > 0);
    secs.max(1)
}

#[derive(Clone)]
struct AuthMiddlewareState {
    token: ApiToken,
    limiter: AuthRateLimiter,
    trusted_proxies: TrustedProxies,
    /// Database holding per-user tokens (contract-v0.4.9). None accepts only the env token.
    db: Option<Arc<Mutex<Connection>>>,
}

/// Wraps `router` so every request carries the bearer token. `None` leaves it open.
pub fn require_token(router: Router, token: Option<ApiToken>) -> Router {
    require_token_with_config(
        router,
        token,
        AuthRateLimiter::default(),
        TrustedProxies::default(),
    )
}

/// Like [`require_token`], with explicit rate-limiter and trusted-proxy settings.
pub fn require_token_with_config(
    router: Router,
    token: Option<ApiToken>,
    limiter: AuthRateLimiter,
    trusted_proxies: TrustedProxies,
) -> Router {
    require_token_with_user_tokens(router, token, limiter, trusted_proxies, None)
}

/// Like [require_token_with_config], also accepting per-user tokens stored in the database
/// (contract-v0.4.9). Per-user tokens are only checked when an env token is set:
/// with None the router stays open, exactly as before.
pub fn require_token_with_user_tokens(
    router: Router,
    token: Option<ApiToken>,
    limiter: AuthRateLimiter,
    trusted_proxies: TrustedProxies,
    db: Option<Arc<Mutex<Connection>>>,
) -> Router {
    match token {
        None => router,
        Some(token) => {
            let state = AuthMiddlewareState {
                token,
                limiter,
                trusted_proxies,
                db,
            };
            router.layer(middleware::from_fn_with_state(state, check_bearer))
        }
    }
}

fn too_many_requests_response(retry_after: u64) -> Response {
    let header_val = HeaderValue::from_str(&retry_after.to_string())
        .unwrap_or_else(|_| HeaderValue::from_static("60"));
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, header_val)],
        Json(serde_json::json!({ "error": TOO_MANY_ATTEMPTS, "code": "too_many_requests" })),
    )
        .into_response()
}

async fn check_bearer(
    State(state): State<AuthMiddlewareState>,
    request: Request,
    next: Next,
) -> Response {
    let peer_ip = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0.ip())
        .unwrap_or(IpAddr::V4(Ipv4Addr::LOCALHOST));
    let xff = request
        .headers()
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok());
    let client_ip = resolve_client_ip(peer_ip, xff, &state.trusted_proxies);
    let bucket = IpBucket::from_ip(client_ip);
    let now = Instant::now();

    if let Some(retry_after) = state.limiter.check_limited(bucket, now) {
        return too_many_requests_response(retry_after);
    }

    let given = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "));
    if given.is_some_and(|g| state.token.matches(g)) {
        let mut request = request;
        request.extensions_mut().insert(crate::users::RootAdminAuth);
        request
            .extensions_mut()
            .insert(crate::users::CurrentTokenId::local_admin());
        return next.run(request).await;
    }
    // Per-user token: acts as the user it is bound to. Revoked, expired or
    // unknown tokens fall through to the same 401 as a wrong token.
    if let (Some(g), Some(db)) = (given, state.db.as_ref()) {
        if let Some((user_id, token_id)) = crate::user_tokens::authenticate(db, g) {
            let mut request = request;
            request
                .extensions_mut()
                .insert(crate::users::CurrentUser(user_id));
            request
                .extensions_mut()
                .insert(crate::users::CurrentTokenId(token_id));
            return next.run(request).await;
        }
    }

    if let Some(retry_after) = state.limiter.record_failure(bucket, now) {
        return too_many_requests_response(retry_after);
    }

    (
        StatusCode::UNAUTHORIZED,
        [(header::WWW_AUTHENTICATE, "Bearer")],
        Json(serde_json::json!({ "error": robroz_contract::host_text::TOKEN_REJECTED })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::routing::get;
    use tower::ServiceExt;

    const GOOD: &str = "0123456789abcdef-good";

    fn addr(s: &str) -> SocketAddr {
        s.parse().unwrap()
    }

    #[test]
    fn loopback_starts_without_token() {
        assert!(check_listener(addr("127.0.0.1:8790"), None).is_ok());
        assert!(check_listener(addr("[::1]:8790"), None).is_ok());
    }

    #[test]
    fn non_loopback_refuses_without_token() {
        let err = check_listener(addr("0.0.0.0:8790"), None).unwrap_err();
        assert!(err.contains("ROBROZ_TOKEN"));
        let token = ApiToken::parse(GOOD).unwrap();
        assert!(check_listener(addr("0.0.0.0:8790"), token.as_ref()).is_ok());
        assert!(check_listener(addr("[::]:8790"), token.as_ref()).is_ok());
    }

    #[test]
    fn token_parsing() {
        assert!(ApiToken::parse("").unwrap().is_none());
        assert!(ApiToken::parse("   \n").unwrap().is_none());
        assert!(ApiToken::parse("short").is_err());
        assert!(ApiToken::parse("0123456789 abcdef").is_err());
        let tok = ApiToken::parse(&format!("  {GOOD}\n")).unwrap().unwrap();
        assert!(tok.matches(GOOD));
        assert!(!tok.matches("0123456789abcdef-bad!"));
    }

    #[test]
    fn token_never_shows_up_in_debug_or_errors() {
        let tok = ApiToken::parse(GOOD).unwrap().unwrap();
        assert!(!format!("{tok:?}").contains(GOOD));
        let err = ApiToken::parse("too-short-sec").unwrap_err();
        assert!(!err.contains("too-short-sec"));
    }

    #[test]
    fn token_sources() {
        let err = token_from(Some(GOOD.into()), Some("/tmp/x".into())).unwrap_err();
        assert!(err.contains("只能设一个"));
        let tok = token_from(Some(GOOD.into()), None).unwrap().unwrap();
        assert!(tok.matches(GOOD));
        let file = std::env::temp_dir().join(format!("robroz-auth-test-{}", std::process::id()));
        std::fs::write(&file, format!("{GOOD}\n")).unwrap();
        let tok = token_from(None, Some(file.to_string_lossy().into()))
            .unwrap()
            .unwrap();
        let _ = std::fs::remove_file(&file);
        assert!(tok.matches(GOOD));
    }

    #[test]
    fn compare_is_exact() {
        let tok = ApiToken::parse(GOOD).unwrap().unwrap();
        assert!(tok.matches(GOOD));
        assert!(!tok.matches(&GOOD[..GOOD.len() - 1]));
        assert!(!tok.matches(&format!("{GOOD}x")));
    }

    #[test]
    fn ipv6_buckets_by_slash_64_and_ipv4_mapped_normalizes_to_v4() {
        let a = IpBucket::from_ip("2001:db8:abcd:1::1".parse().unwrap());
        let b = IpBucket::from_ip("2001:db8:abcd:1::ffff:9999".parse().unwrap());
        let c = IpBucket::from_ip("2001:db8:abcd:2::1".parse().unwrap());
        assert_eq!(a, b);
        assert_ne!(a, c);

        let v4 = IpBucket::from_ip("203.0.113.5".parse().unwrap());
        let mapped = IpBucket::from_ip("::ffff:203.0.113.5".parse().unwrap());
        assert_eq!(v4, mapped);
    }

    #[test]
    fn xff_is_ignored_without_trusted_proxies_and_honored_only_from_trusted_peer() {
        let peer: IpAddr = "10.0.0.5".parse().unwrap();
        let none = TrustedProxies::default();
        assert_eq!(resolve_client_ip(peer, Some("198.51.100.7"), &none), peer);

        let trusted = TrustedProxies::parse("10.0.0.0/24, 2001:db8:1::/64").unwrap();
        assert_eq!(
            resolve_client_ip(peer, Some("1.1.1.1, 198.51.100.7, 10.0.0.9"), &trusted),
            "198.51.100.7".parse::<IpAddr>().unwrap()
        );
        // Untrusted peer spoofing X-Forwarded-For is ignored.
        let untrusted_peer: IpAddr = "198.51.100.99".parse().unwrap();
        assert_eq!(
            resolve_client_ip(untrusted_peer, Some("203.0.113.1"), &trusted),
            untrusted_peer
        );
        // Invalid CIDR fails startup parsing cleanly.
        assert!(TrustedProxies::parse("10.0.0.1/99").is_err());
        assert!(TrustedProxies::parse("not-an-ip").is_err());
    }

    #[test]
    fn limiter_enforces_window_and_recovers_after_expiry() {
        let limiter = AuthRateLimiter::new(3, Duration::from_secs(30));
        let bucket = IpBucket::from_ip("203.0.113.10".parse().unwrap());
        let t0 = Instant::now();

        assert!(limiter.record_failure(bucket, t0).is_none());
        assert!(limiter
            .record_failure(bucket, t0 + Duration::from_secs(1))
            .is_none());
        assert!(limiter
            .record_failure(bucket, t0 + Duration::from_secs(2))
            .is_none());
        // 3 failures reached -> check_limited now returns Retry-After (~28s).
        let retry = limiter
            .check_limited(bucket, t0 + Duration::from_secs(2))
            .expect("should be limited after 3 failures");
        assert!((28..=30).contains(&retry));

        // After window passes, bucket is unblocked again.
        assert!(limiter
            .check_limited(bucket, t0 + Duration::from_secs(31))
            .is_none());
    }

    fn test_app(limiter: AuthRateLimiter, trusted: TrustedProxies) -> Router {
        let tok = ApiToken::parse(GOOD).unwrap();
        let router = Router::new().route("/api/ping", get(|| async { "ok" }));
        require_token_with_config(router, tok, limiter, trusted)
    }

    async fn send_req(
        app: &Router,
        peer: SocketAddr,
        auth: Option<&str>,
        xff: Option<&str>,
    ) -> Response {
        let mut builder = Request::builder().uri("/api/ping");
        if let Some(a) = auth {
            builder = builder.header(header::AUTHORIZATION, a);
        }
        if let Some(x) = xff {
            builder = builder.header("x-forwarded-for", x);
        }
        let mut req = builder.body(Body::empty()).unwrap();
        req.extensions_mut().insert(ConnectInfo(peer));
        app.clone().oneshot(req).await.unwrap()
    }

    #[tokio::test]
    async fn http_rate_limits_ipv4_and_ipv6_slash_64_with_429_and_retry_after() {
        let app = test_app(
            AuthRateLimiter::new(2, Duration::from_secs(60)),
            TrustedProxies::default(),
        );
        let v4_a = addr("198.51.100.10:40001");
        let v4_b = addr("198.51.100.11:40002");

        // 2 bad attempts -> 401
        assert_eq!(
            send_req(&app, v4_a, Some("Bearer wrong-token-000000"), None)
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send_req(&app, v4_a, Some("Bearer wrong-token-000000"), None)
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        // 3rd attempt -> 429 with numeric Retry-After header
        let limited = send_req(&app, v4_a, Some("Bearer wrong-token-000000"), None).await;
        assert_eq!(limited.status(), StatusCode::TOO_MANY_REQUESTS);
        let retry: u64 = limited
            .headers()
            .get(header::RETRY_AFTER)
            .expect("Retry-After header")
            .to_str()
            .unwrap()
            .parse()
            .unwrap();
        assert!((1..=60).contains(&retry));

        // Different IPv4 still succeeds with valid token.
        assert_eq!(
            send_req(&app, v4_b, Some(&format!("Bearer {GOOD}")), None)
                .await
                .status(),
            StatusCode::OK
        );

        // Two IPv6 hosts in the same /64 share one bucket.
        let v6_1 = addr("[2001:db8:cafe:1::1]:50001");
        let v6_2 = addr("[2001:db8:cafe:1::2]:50002");
        let v6_other = addr("[2001:db8:cafe:2::1]:50003");
        assert_eq!(
            send_req(&app, v6_1, Some("Bearer bad"), None)
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send_req(&app, v6_2, Some("Bearer bad"), None)
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send_req(&app, v6_1, Some("Bearer bad"), None)
                .await
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            send_req(&app, v6_other, Some(&format!("Bearer {GOOD}")), None)
                .await
                .status(),
            StatusCode::OK
        );
    }

    #[tokio::test]
    async fn http_xff_ignored_by_default_and_honored_for_trusted_proxy() {
        // Without trusted proxies, changing X-Forwarded-For cannot bypass the peer limit.
        let app_default = test_app(
            AuthRateLimiter::new(1, Duration::from_secs(60)),
            TrustedProxies::default(),
        );
        let peer = addr("10.0.0.2:12345");
        assert_eq!(
            send_req(&app_default, peer, Some("Bearer bad"), Some("203.0.113.1"))
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send_req(&app_default, peer, Some("Bearer bad"), Some("203.0.113.2"))
                .await
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );

        // With 10.0.0.0/24 trusted, each XFF client gets its own bucket.
        let app_trusted = test_app(
            AuthRateLimiter::new(1, Duration::from_secs(60)),
            TrustedProxies::parse("10.0.0.0/24").unwrap(),
        );
        assert_eq!(
            send_req(&app_trusted, peer, Some("Bearer bad"), Some("203.0.113.1"))
                .await
                .status(),
            StatusCode::UNAUTHORIZED
        );
        assert_eq!(
            send_req(&app_trusted, peer, Some("Bearer bad"), Some("203.0.113.1"))
                .await
                .status(),
            StatusCode::TOO_MANY_REQUESTS
        );
        assert_eq!(
            send_req(
                &app_trusted,
                peer,
                Some(&format!("Bearer {GOOD}")),
                Some("203.0.113.2"),
            )
            .await
            .status(),
            StatusCode::OK
        );
    }
}
