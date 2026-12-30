//! Injectable DNS resolution and HTTPS push transport with IP pinning.
//!
//! Before every send and retry, the host resolves the endpoint host name via
//! [`PushResolver`], checks every returned IP with
//! [`robroz_contract::push_resolved_addresses_allowed`], and passes ONLY those
//! vetted addresses to [`ureq::Agent::with_parts`] via `PinnedResolver`.
//! Proxies and redirects are disabled.

use std::fmt;
use std::net::{IpAddr, SocketAddr, ToSocketAddrs};
use std::time::Duration;

use ureq::config::Config;
use ureq::unversioned::resolver::{ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::DefaultConnector;
use ureq::unversioned::transport::NextTimeout;

/// Resolves a push service DNS host name to IP addresses.
pub trait PushResolver: Send + Sync {
    fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, String>;
}

/// Production DNS resolver using the OS resolver.
#[derive(Debug, Default)]
pub struct SystemPushResolver;

impl PushResolver for SystemPushResolver {
    fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, String> {
        let addrs = (host, 443)
            .to_socket_addrs()
            .map_err(|e| format!("dns lookup failed: {e}"))?;
        Ok(addrs.map(|sa| sa.ip()).collect())
    }
}

/// A single encrypted Web Push HTTP request ready to send.
#[derive(Debug, Clone)]
pub struct PushHttpRequest {
    pub endpoint: String,
    pub resolved_addrs: Vec<IpAddr>,
    pub body: Vec<u8>,
    pub authorization: String,
    pub ttl: u32,
    pub urgency: String,
    pub topic: String,
    pub content_encoding: String,
}

/// HTTP response from the push service.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PushHttpResponse {
    pub status: u16,
    pub retry_after_secs: Option<u64>,
}

/// Sends an encrypted Web Push request to the push service.
pub trait PushTransport: Send + Sync {
    fn send(&self, req: PushHttpRequest) -> Result<PushHttpResponse, String>;
}

/// Resolver that returns ONLY the pre-vetted IP addresses for this send,
/// pinning the connection and blocking DNS rebinding between check and connect.
struct PinnedResolver {
    addrs: Vec<IpAddr>,
}

impl fmt::Debug for PinnedResolver {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PinnedResolver")
            .field("count", &self.addrs.len())
            .finish()
    }
}

impl Resolver for PinnedResolver {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        _config: &Config,
        _timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        let port = uri.port_u16().unwrap_or(443);
        let mut out = self.empty();
        for ip in &self.addrs {
            if out.len() >= 16 {
                break;
            }
            out.push(SocketAddr::new(*ip, port));
        }
        if out.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(out)
    }
}

/// Production HTTPS push transport backed by `ureq` 3.
#[derive(Debug, Default)]
pub struct UreqPushTransport;

impl PushTransport for UreqPushTransport {
    fn send(&self, req: PushHttpRequest) -> Result<PushHttpResponse, String> {
        let config = Config::builder()
            .proxy(None)
            .max_redirects(0)
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(15)))
            .build();
        let resolver = PinnedResolver {
            addrs: req.resolved_addrs,
        };
        let agent = ureq::Agent::with_parts(config, DefaultConnector::default(), resolver);
        let response = agent
            .post(&req.endpoint)
            .header("Content-Type", "application/octet-stream")
            .header("Content-Encoding", &req.content_encoding)
            .header("Authorization", &req.authorization)
            .header("TTL", &req.ttl.to_string())
            .header("Urgency", &req.urgency)
            .header("Topic", &req.topic)
            .send(&req.body[..])
            .map_err(|e| format!("push http error: {e}"))?;

        let status = response.status().as_u16();
        let retry_after_secs = response
            .headers()
            .get("retry-after")
            .and_then(|v| v.to_str().ok())
            .and_then(|s| s.trim().parse::<u64>().ok())
            .map(|s| s.clamp(1, 3600));
        Ok(PushHttpResponse {
            status,
            retry_after_secs,
        })
    }
}
