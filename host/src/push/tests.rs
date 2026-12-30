//! All 14 required host tests for Web Push (contract-v0.4.15).
//! Tests never touch the network: DNS and HTTP are injected via fakes.

use std::collections::{HashMap, VecDeque};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use chrono::{Duration, TimeZone, Utc};
use http_body_util::BodyExt;
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::SecretKey;
use robroz_contract::{
    PushKind, PushPayload, PushSubscriptionInfo, PushSubscriptions, VapidPublicKey,
    PUSH_SUBSCRIPTIONS_PER_USER_MAX,
};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::auth::ApiToken;
use crate::push::crypto::decrypt_aes128gcm;
use crate::push::transport::{PushHttpRequest, PushHttpResponse, PushResolver, PushTransport};
use crate::push::vapid::{generate_p256_secret_key, vapid_key_path, verify_vapid_jwt};
use crate::{CurrentUser, Host};

const ADMIN_TOKEN: &str = "admin-secret-token-0123456789";
const ADMIN_TOKEN_2: &str = "admin-secret-token-9876543210";
const PUBLIC_IP: IpAddr = IpAddr::V4(Ipv4Addr::new(93, 184, 216, 34));

struct FakeResolver {
    answers: Mutex<HashMap<String, Result<Vec<IpAddr>, String>>>,
    default_answer: Mutex<Result<Vec<IpAddr>, String>>,
    calls: Mutex<Vec<String>>,
}

impl FakeResolver {
    fn public() -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(HashMap::new()),
            default_answer: Mutex::new(Ok(vec![PUBLIC_IP])),
            calls: Mutex::new(Vec::new()),
        })
    }

    fn set(&self, host: &str, res: Result<Vec<IpAddr>, String>) {
        self.answers.lock().unwrap().insert(host.to_string(), res);
    }

    fn call_count(&self) -> usize {
        self.calls.lock().unwrap().len()
    }
}

impl PushResolver for FakeResolver {
    fn resolve(&self, host: &str) -> Result<Vec<IpAddr>, String> {
        self.calls.lock().unwrap().push(host.to_string());
        if let Some(res) = self.answers.lock().unwrap().get(host) {
            return res.clone();
        }
        self.default_answer.lock().unwrap().clone()
    }
}

struct FakeTransport {
    sent: Mutex<Vec<PushHttpRequest>>,
    responses: Mutex<VecDeque<Result<PushHttpResponse, String>>>,
    default_status: Mutex<u16>,
}

impl FakeTransport {
    fn ok() -> Arc<Self> {
        Arc::new(Self {
            sent: Mutex::new(Vec::new()),
            responses: Mutex::new(VecDeque::new()),
            default_status: Mutex::new(201),
        })
    }

    fn push_response(&self, resp: Result<PushHttpResponse, String>) {
        self.responses.lock().unwrap().push_back(resp);
    }

    fn take_sent(&self) -> Vec<PushHttpRequest> {
        std::mem::take(&mut *self.sent.lock().unwrap())
    }

    fn sent_count(&self) -> usize {
        self.sent.lock().unwrap().len()
    }
}

impl PushTransport for FakeTransport {
    fn send(&self, req: PushHttpRequest) -> Result<PushHttpResponse, String> {
        self.sent.lock().unwrap().push(req);
        if let Some(next) = self.responses.lock().unwrap().pop_front() {
            return next;
        }
        Ok(PushHttpResponse {
            status: *self.default_status.lock().unwrap(),
            retry_after_secs: None,
        })
    }
}

struct TestSubKeys {
    ua_secret: SecretKey,
    p256dh: String,
    auth_raw: [u8; 16],
    auth_b64: String,
}

impl TestSubKeys {
    fn generate() -> Self {
        let ua_secret = generate_p256_secret_key().unwrap();
        let point = ua_secret.public_key().to_sec1_point(false);
        let p256dh = URL_SAFE_NO_PAD.encode(point.as_bytes());
        let auth_raw = [0x42u8; 16];
        let auth_b64 = URL_SAFE_NO_PAD.encode(auth_raw);
        Self {
            ua_secret,
            p256dh,
            auth_raw,
            auth_b64,
        }
    }

    fn body(&self, endpoint: &str) -> Value {
        json!({
            "endpoint": endpoint,
            "expirationTime": null,
            "keys": {
                "p256dh": self.p256dh,
                "auth": self.auth_b64,
            }
        })
    }
}

fn temp_dir(name: &str) -> std::path::PathBuf {
    let dir =
        std::env::temp_dir().join(format!("robroz-push-test-{name}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn open_test_host(
    dir: &std::path::Path,
    token: Option<&str>,
    resolver: Arc<FakeResolver>,
    transport: Arc<FakeTransport>,
) -> Host {
    let db_path = dir.join("robroz.db");
    let mut host = Host::open(&db_path, dir.join("volumes"), "robroz-runner:test")
        .unwrap()
        .with_push_resolver(resolver)
        .with_push_transport(transport);
    if let Some(t) = token {
        host = host.with_token(ApiToken::parse(t).unwrap());
    }
    host
}

async fn send_req(
    app: &Router,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(tok) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {tok}"));
    }
    let req = match body {
        Some(v) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&v).unwrap()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, headers, json)
}

async fn send_as_user(
    app: &Router,
    method: Method,
    uri: &str,
    user_id: &str,
    body: Option<Value>,
) -> (StatusCode, axum::http::HeaderMap, Value) {
    let builder = Request::builder().method(method).uri(uri);
    let mut req = match body {
        Some(v) => builder
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(serde_json::to_vec(&v).unwrap()))
            .unwrap(),
        None => builder.body(Body::empty()).unwrap(),
    };
    req.extensions_mut()
        .insert(CurrentUser(user_id.to_string()));
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let json = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()))
    };
    (status, headers, json)
}

async fn create_user_and_token(app: &Router, name: &str, role: &str) -> (String, String, String) {
    let (s, _, body) = send_req(
        app,
        Method::POST,
        "/api/users",
        Some(ADMIN_TOKEN),
        Some(json!({"name": name, "role": role})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create user failed: {body}");
    let uid = body["id"].as_str().unwrap().to_string();
    let (tid, tok) = create_extra_token(app, &uid, "default").await;
    (uid, tid, tok)
}

async fn create_extra_token(app: &Router, user_id: &str, label: &str) -> (String, String) {
    let (s, _, body) = send_req(
        app,
        Method::POST,
        &format!("/api/users/{user_id}/tokens"),
        Some(ADMIN_TOKEN),
        Some(json!({"label": label})),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "create token failed: {body}");
    (
        body["id"].as_str().unwrap().to_string(),
        body["token"].as_str().unwrap().to_string(),
    )
}

fn db_open(dir: &std::path::Path) -> Connection {
    Connection::open(dir.join("robroz.db")).unwrap()
}

// ---------------------------------------------------------------------------
// Required Test 1: 401 token_rejected + 403 push_user_record_missing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn required_push_1_auth_and_missing_user_record() {
    let dir = temp_dir("req1");
    let resolver = FakeResolver::public();
    let transport = FakeTransport::ok();
    let host = open_test_host(&dir, Some(ADMIN_TOKEN), resolver.clone(), transport.clone());
    let app = host.router();
    let keys = TestSubKeys::generate();

    // All 4 endpoints return 401 token_rejected without auth.
    for (method, uri, body) in [
        (Method::GET, "/api/push/vapid-public-key", None),
        (Method::GET, "/api/me/push-subscriptions", None),
        (
            Method::POST,
            "/api/me/push-subscriptions",
            Some(keys.body("https://fcm.googleapis.com/fcm/send/sub1")),
        ),
        (Method::DELETE, "/api/me/push-subscriptions/some-id", None),
    ] {
        let (status, _, j) = send_req(&app, method.clone(), uri, None, body.clone()).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
        assert_eq!(j["code"], "token_rejected");

        let (status, _, j) = send_req(&app, method, uri, Some("wrong-token"), body).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED);
        assert_eq!(j["code"], "token_rejected");
    }

    // Authenticated caller without a user record gets 403 push_user_record_missing.
    let open_host = open_test_host(&dir, None, resolver, transport);
    let open_app = open_host.router();
    for (method, uri, body) in [
        (Method::GET, "/api/push/vapid-public-key", None),
        (Method::GET, "/api/me/push-subscriptions", None),
        (
            Method::POST,
            "/api/me/push-subscriptions",
            Some(keys.body("https://fcm.googleapis.com/fcm/send/sub1")),
        ),
        (
            Method::DELETE,
            "/api/me/push-subscriptions/nonexistent",
            None,
        ),
    ] {
        let (status, _, j) = send_as_user(&open_app, method.clone(), uri, "ghost-user", body).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}: {j}");
        assert_eq!(j["code"], "push_user_record_missing");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Required Test 2: VAPID stability, 0600 key mode, secret redaction & CSV check
// ---------------------------------------------------------------------------

#[tokio::test]
async fn required_push_2_vapid_stability_mode_0600_and_secret_redaction() {
    let dir = temp_dir("req2");
    let resolver = FakeResolver::public();
    let transport = FakeTransport::ok();

    let host1 = open_test_host(&dir, Some(ADMIN_TOKEN), resolver.clone(), transport.clone());
    let app1 = host1.router();
    let (s1, h1, j1) = send_req(
        &app1,
        Method::GET,
        "/api/push/vapid-public-key",
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    assert_eq!(s1, StatusCode::OK);
    assert_eq!(
        h1.get(header::CACHE_CONTROL).and_then(|v| v.to_str().ok()),
        Some("no-store")
    );
    let pk1: VapidPublicKey = serde_json::from_value(j1.clone()).unwrap();
    assert_eq!(pk1.public_key.len(), 87);

    // File exists and has mode 0600 on Unix.
    let key_path = vapid_key_path(&dir.join("robroz.db")).unwrap();
    assert!(key_path.exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "vapid-private.key must be mode 0600");
    }

    // Reopen host (simulated restart): VAPID public key is identical.
    let host2 = open_test_host(&dir, Some(ADMIN_TOKEN), resolver, transport);
    let app2 = host2.router();
    let (s2, _, j2) = send_req(
        &app2,
        Method::GET,
        "/api/push/vapid-public-key",
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    assert_eq!(s2, StatusCode::OK);
    let pk2: VapidPublicKey = serde_json::from_value(j2).unwrap();
    assert_eq!(pk1.public_key, pk2.public_key);

    // Register a subscription and ensure neither private key, full endpoint, nor keys leak anywhere.
    let secret_b64 = host2.push.vapid.raw_secret_b64_for_test();
    assert!(!format!("{:?}", host2.push.vapid).contains(&secret_b64));
    assert!(!format!("{}", host2.push.vapid).contains(&secret_b64));

    let keys = TestSubKeys::generate();
    let endpoint = "https://updates.push.services.mozilla.com/wpush/v2/secret-endpoint-token-xyz";
    let (sc, _, jc) = send_req(
        &app2,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        Some(keys.body(endpoint)),
    )
    .await;
    assert_eq!(sc, StatusCode::CREATED);
    let (_, _, jlist) = send_req(
        &app2,
        Method::GET,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    let (s_csv, _, j_csv) = send_req(
        &app2,
        Method::GET,
        "/api/usage/csv?from=2026-12-01&to=2026-12-30",
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    assert_eq!(s_csv, StatusCode::OK);

    for blob in [
        j1.to_string(),
        jc.to_string(),
        jlist.to_string(),
        j_csv.to_string(),
    ] {
        assert!(!blob.contains(&secret_b64), "private key leaked");
        assert!(
            !blob.contains("secret-endpoint-token-xyz"),
            "endpoint leaked"
        );
        assert!(!blob.contains(&keys.p256dh), "p256dh leaked");
        assert!(!blob.contains(&keys.auth_b64), "auth leaked");
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Required Test 3: Idempotency, 10-subscription cap, and concurrency
// ---------------------------------------------------------------------------

#[tokio::test]
async fn required_push_3_subscription_idempotency_cap_and_concurrency() {
    let dir = temp_dir("req3");
    let resolver = FakeResolver::public();
    let transport = FakeTransport::ok();
    let host = open_test_host(&dir, Some(ADMIN_TOKEN), resolver, transport);
    let app = host.router();
    let (_, _, alice_tok) = create_user_and_token(&app, "Alice", "member").await;

    let keys1 = TestSubKeys::generate();
    let ep0 = "https://fcm.googleapis.com/fcm/send/ep-0";
    let (s1, _, j1) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(&alice_tok),
        Some(keys1.body(ep0)),
    )
    .await;
    assert_eq!(s1, StatusCode::CREATED);
    let info1: PushSubscriptionInfo = serde_json::from_value(j1).unwrap();
    assert_eq!(info1.endpoint_host, "***.googleapis.com");
    assert!(info1.last_success_at.is_none());

    // Repeat same endpoint with new keys -> 200, same id and createdAt.
    let keys2 = TestSubKeys::generate();
    let (s2, _, j2) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(&alice_tok),
        Some(keys2.body(ep0)),
    )
    .await;
    assert_eq!(s2, StatusCode::OK);
    let info2: PushSubscriptionInfo = serde_json::from_value(j2).unwrap();
    assert_eq!(info1.id, info2.id);
    assert_eq!(info1.created_at, info2.created_at);

    // Fill up to 10 subscriptions.
    for i in 1..PUSH_SUBSCRIPTIONS_PER_USER_MAX {
        let ep = format!("https://fcm.googleapis.com/fcm/send/ep-{i}");
        let (s, _, _) = send_req(
            &app,
            Method::POST,
            "/api/me/push-subscriptions",
            Some(&alice_tok),
            Some(keys1.body(&ep)),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED);
    }

    // 11th new endpoint -> 409 push_subscription_limit_reached.
    let (s11, _, j11) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(&alice_tok),
        Some(keys1.body("https://fcm.googleapis.com/fcm/send/ep-overflow")),
    )
    .await;
    assert_eq!(s11, StatusCode::CONFLICT);
    assert_eq!(j11["code"], "push_subscription_limit_reached");

    // Updating existing endpoint at cap still returns 200.
    let (supd, _, _) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(&alice_tok),
        Some(keys2.body(ep0)),
    )
    .await;
    assert_eq!(supd, StatusCode::OK);

    // Concurrent registrations for bob cannot exceed 10.
    let (_, _, bob_tok) = create_user_and_token(&app, "Bob", "member").await;
    let futs: Vec<_> = (0..20)
        .map(|i| {
            let app_c = app.clone();
            let tok_c = bob_tok.clone();
            let body = keys1.body(&format!("https://fcm.googleapis.com/fcm/send/bob-{i}"));
            async move {
                send_req(
                    &app_c,
                    Method::POST,
                    "/api/me/push-subscriptions",
                    Some(&tok_c),
                    Some(body),
                )
                .await
            }
        })
        .collect();
    let results = futures_util::future::join_all(futs).await;
    let created = results
        .iter()
        .filter(|(s, _, _)| *s == StatusCode::CREATED)
        .count();
    let conflicts = results
        .iter()
        .filter(|(s, _, j)| {
            *s == StatusCode::CONFLICT && j["code"] == "push_subscription_limit_reached"
        })
        .count();
    assert_eq!(created, PUSH_SUBSCRIPTIONS_PER_USER_MAX);
    assert_eq!(conflicts, 10);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Required Test 4: Ownership isolation, admin no-exception, and 409 conflict
// ---------------------------------------------------------------------------

#[tokio::test]
async fn required_push_4_ownership_isolation_and_conflict() {
    let dir = temp_dir("req4");
    let resolver = FakeResolver::public();
    let transport = FakeTransport::ok();
    let host = open_test_host(&dir, Some(ADMIN_TOKEN), resolver, transport);
    let app = host.router();
    let (_, _, alice_tok) = create_user_and_token(&app, "Alice", "member").await;
    let (bob_id, _, bob_tok) = create_user_and_token(&app, "Bob", "member").await;

    let keys_a = TestSubKeys::generate();
    let keys_b = TestSubKeys::generate();
    let ep_b = "https://fcm.googleapis.com/fcm/send/bobs-endpoint";

    let (s, _, jb) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(&bob_tok),
        Some(keys_b.body(ep_b)),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let bob_sub_id = jb["id"].as_str().unwrap().to_string();

    // Alice cannot list Bob's subscription; admin cannot list Bob's subscription.
    for tok in [alice_tok.as_str(), ADMIN_TOKEN] {
        let (sl, _, jl) = send_req(
            &app,
            Method::GET,
            "/api/me/push-subscriptions",
            Some(tok),
            None,
        )
        .await;
        assert_eq!(sl, StatusCode::OK);
        let list: PushSubscriptions = serde_json::from_value(jl).unwrap();
        assert!(list.subscriptions.is_empty());
    }

    // Alice and admin cannot delete Bob's subscription -> 404 push_subscription_not_found.
    for tok in [alice_tok.as_str(), ADMIN_TOKEN] {
        let (sd, _, jd) = send_req(
            &app,
            Method::DELETE,
            &format!("/api/me/push-subscriptions/{bob_sub_id}"),
            Some(tok),
            None,
        )
        .await;
        assert_eq!(sd, StatusCode::NOT_FOUND);
        assert_eq!(jd["code"], "push_subscription_not_found");
    }

    // Alice registering Bob's endpoint -> 409 push_subscription_conflict; owner/id/keys unchanged.
    let (sc, _, jc) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(&alice_tok),
        Some(keys_a.body(ep_b)),
    )
    .await;
    assert_eq!(sc, StatusCode::CONFLICT);
    assert_eq!(jc["code"], "push_subscription_conflict");

    // Verify Bob still owns it with original keys.
    {
        let conn = db_open(&dir);
        let (owner, id, p256dh): (String, String, String) = conn
            .query_row(
                "SELECT user_id, id, p256dh FROM push_subscriptions WHERE endpoint = ?1",
                [ep_b],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(owner, bob_id);
        assert_eq!(id, bob_sub_id);
        assert_eq!(p256dh, keys_b.p256dh);
    }

    // Bob deletes his own id -> 204; repeating -> 204; nonexistent id -> 204.
    for uri in [
        format!("/api/me/push-subscriptions/{bob_sub_id}"),
        format!("/api/me/push-subscriptions/{bob_sub_id}"),
        "/api/me/push-subscriptions/does-not-exist".to_string(),
    ] {
        let (sd, _, _) = send_req(&app, Method::DELETE, &uri, Some(&bob_tok), None).await;
        assert_eq!(sd, StatusCode::NO_CONTENT);
    }

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Required Test 5: Token binding, revoke/expiry removal, and local-admin persistence
// ---------------------------------------------------------------------------

#[tokio::test]
async fn required_push_5_token_binding_revoke_expiry_and_local_admin() {
    let dir = temp_dir("req5");
    let resolver = FakeResolver::public();
    let transport = FakeTransport::ok();
    let host = open_test_host(&dir, Some(ADMIN_TOKEN), resolver.clone(), transport.clone());
    let app = host.router();
    let (alice_id, tok1_id, tok1) = create_user_and_token(&app, "Alice", "member").await;
    let (_tok2_id, tok2) = create_extra_token(&app, &alice_id, "second").await;
    let (tok3_id, tok3) = create_extra_token(&app, &alice_id, "expiring").await;

    let keys = TestSubKeys::generate();
    let ep1 = "https://fcm.googleapis.com/fcm/send/a-tok1";
    let ep2 = "https://fcm.googleapis.com/fcm/send/a-tok2";
    let ep3 = "https://fcm.googleapis.com/fcm/send/a-tok3";
    let ep_admin = "https://fcm.googleapis.com/fcm/send/local-admin-sub";

    for (tok, ep) in [(&tok1, ep1), (&tok2, ep2), (&tok3, ep3)] {
        let (s, _, _) = send_req(
            &app,
            Method::POST,
            "/api/me/push-subscriptions",
            Some(tok),
            Some(keys.body(ep)),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED);
    }
    let (sa, _, ja) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        Some(keys.body(ep_admin)),
    )
    .await;
    assert_eq!(sa, StatusCode::CREATED);
    let admin_sub_id = ja["id"].as_str().unwrap().to_string();

    // Revoke tok1 -> sub1 removed, sub2 & sub3 remain.
    let (sr, _, _) = send_req(
        &app,
        Method::DELETE,
        &format!("/api/tokens/{tok1_id}"),
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    assert_eq!(sr, StatusCode::NO_CONTENT);

    // Expire tok3 in DB.
    {
        let conn = db_open(&dir);
        conn.execute(
            "UPDATE user_tokens SET expires_at = '2020-01-01T00:00:00.000Z' WHERE id = ?1",
            [&tok3_id],
        )
        .unwrap();
        // Create a group & delivery for alice.
        conn.execute(
            "INSERT INTO groups (id, tenant_id, name, created_at, created_by) VALUES ('g1', 'default', 'Team', '2026-12-30T00:00:00.000Z', ?1)",
            [&alice_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at) VALUES ('d1', 'g1', 't1', 'hello', '', 0, '2026-12-30T00:00:00.000Z')",
            [],
        )
        .unwrap();
    }

    host.push_once(Utc::now()).unwrap();
    let sent = transport.take_sent();
    assert_eq!(sent.len(), 1);
    assert_eq!(
        sent[0].endpoint, ep2,
        "only active tok2 subscription should receive push"
    );

    // Restart host with a DIFFERENT env admin token: local-admin sub persists.
    let host2 = open_test_host(&dir, Some(ADMIN_TOKEN_2), resolver, transport);
    let app2 = host2.router();
    let (sl, _, jl) = send_req(
        &app2,
        Method::GET,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN_2),
        None,
    )
    .await;
    assert_eq!(sl, StatusCode::OK);
    let list: PushSubscriptions = serde_json::from_value(jl).unwrap();
    assert_eq!(list.subscriptions.len(), 1);
    assert_eq!(list.subscriptions[0].id, admin_sub_id);

    // Removed manually via DELETE.
    let (sd, _, _) = send_req(
        &app2,
        Method::DELETE,
        &format!("/api/me/push-subscriptions/{admin_sub_id}"),
        Some(ADMIN_TOKEN_2),
        None,
    )
    .await;
    assert_eq!(sd, StatusCode::NO_CONTENT);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Required Test 6: Endpoint & key validation, private DNS rejection, no redirects
// ---------------------------------------------------------------------------

#[tokio::test]
async fn required_push_6_endpoint_and_key_validation() {
    let dir = temp_dir("req6");
    let resolver = FakeResolver::public();
    let transport = FakeTransport::ok();
    let host = open_test_host(&dir, Some(ADMIN_TOKEN), resolver.clone(), transport.clone());
    let app = host.router();
    let keys = TestSubKeys::generate();

    // Oversized endpoint -> push_endpoint_too_long
    let long_ep = format!("https://fcm.googleapis.com/{}", "a".repeat(2050));
    let (s, _, j) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        Some(keys.body(&long_ep)),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(j["code"], "push_endpoint_too_long");

    // Invalid endpoints -> push_endpoint_invalid
    for bad_ep in [
        "http://fcm.googleapis.com/send/1",
        "https://fcm.googleapis.com:8443/send/1",
        "https://user:pass@fcm.googleapis.com/send/1",
        "https://fcm.googleapis.com/send/1#frag",
    ] {
        let (s, _, j) = send_req(
            &app,
            Method::POST,
            "/api/me/push-subscriptions",
            Some(ADMIN_TOKEN),
            Some(keys.body(bad_ep)),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{bad_ep}");
        assert_eq!(j["code"], "push_endpoint_invalid", "{bad_ep}");
    }

    // Forbidden endpoints (IP literals, localhost, private suffixes) -> push_endpoint_forbidden
    for forb in [
        "https://127.0.0.1/send",
        "https://[::1]/send",
        "https://2130706433/send",
        "https://localhost/send",
        "https://push.local/send",
        "https://push.internal/send",
        "https://push.example/send",
    ] {
        let (s, _, j) = send_req(
            &app,
            Method::POST,
            "/api/me/push-subscriptions",
            Some(ADMIN_TOKEN),
            Some(keys.body(forb)),
        )
        .await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{forb}");
        assert_eq!(j["code"], "push_endpoint_forbidden", "{forb}");
    }

    // Off-curve P-256 point (65 bytes starting with 0x04, all zeros for x,y -> not on curve!)
    let mut off_curve = [0u8; 65];
    off_curve[0] = 0x04;
    let off_curve_b64 = URL_SAFE_NO_PAD.encode(off_curve);
    let (s, _, j) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        Some(json!({
            "endpoint": "https://fcm.googleapis.com/fcm/send/offcurve",
            "keys": {"p256dh": off_curve_b64, "auth": keys.auth_b64}
        })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(j["code"], "push_keys_invalid");

    // Past expiration -> push_expiration_invalid
    let (s, _, j) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        Some(json!({
            "endpoint": "https://fcm.googleapis.com/fcm/send/expired",
            "expirationTime": 1000,
            "keys": {"p256dh": keys.p256dh, "auth": keys.auth_b64}
        })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(j["code"], "push_expiration_invalid");

    // Unknown field -> 400 bad_request
    let (s, _, j) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        Some(json!({
            "endpoint": "https://fcm.googleapis.com/fcm/send/u",
            "userId": "bob",
            "keys": {"p256dh": keys.p256dh, "auth": keys.auth_b64}
        })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(j["code"], "bad_request");

    // Public DNS name resolving to private IP -> 400 push_endpoint_forbidden and never contacted.
    resolver.set(
        "sneaky.push.com",
        Ok(vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))]),
    );
    let (s, _, j) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        Some(keys.body("https://sneaky.push.com/send/1")),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(j["code"], "push_endpoint_forbidden");
    assert_eq!(transport.sent_count(), 0);

    // Redirect (302) is NOT followed: message dropped, subscription kept.
    let ep_redir = "https://fcm.googleapis.com/fcm/send/redir";
    let (s, _, _) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        Some(keys.body(ep_redir)),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    transport.push_response(Ok(PushHttpResponse {
        status: 302,
        retry_after_secs: None,
    }));
    {
        let conn = db_open(&dir);
        conn.execute(
            "INSERT INTO groups (id, tenant_id, name, created_at, created_by) VALUES ('g1', 'default', 'Team', '2026-12-30T00:00:00.000Z', 'local-admin')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at) VALUES ('d1', 'g1', 't1', 'hi', '', 0, '2026-12-30T00:00:00.000Z')",
            [],
        )
        .unwrap();
    }
    host.push_once(Utc::now()).unwrap();
    assert_eq!(transport.take_sent().len(), 1);
    // Subscription still exists.
    let (_, _, jl) = send_req(
        &app,
        Method::GET,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    let list: PushSubscriptions = serde_json::from_value(jl).unwrap();
    assert_eq!(list.subscriptions.len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Required Test 7: Validation order (401 -> 403 -> 400 -> 409; DELETE 401 -> 404 -> 403)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn required_push_7_validation_order() {
    let dir = temp_dir("req7");
    let resolver = FakeResolver::public();
    let transport = FakeTransport::ok();
    let host = open_test_host(&dir, Some(ADMIN_TOKEN), resolver.clone(), transport.clone());
    let app = host.router();
    let keys = TestSubKeys::generate();

    // 401 before 400 on malformed body.
    let (s, _, j) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        None,
        Some(json!({"bad": true})),
    )
    .await;
    assert_eq!(s, StatusCode::UNAUTHORIZED);
    assert_eq!(j["code"], "token_rejected");

    // Register a subscription as local-admin.
    let ep = "https://fcm.googleapis.com/fcm/send/order-test";
    let (s, _, jsub) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        Some(keys.body(ep)),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);
    let admin_sub_id = jsub["id"].as_str().unwrap().to_string();

    // 403 push_user_record_missing BEFORE body errors on POST.
    let open_host = open_test_host(&dir, None, resolver, transport);
    let open_app = open_host.router();
    let (s, _, j) = send_as_user(
        &open_app,
        Method::POST,
        "/api/me/push-subscriptions",
        "ghost",
        Some(json!({"bad": true})),
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(j["code"], "push_user_record_missing");

    // 400 (bad keys) BEFORE 409 (conflict on another user's endpoint).
    let (_, _, alice_tok) = create_user_and_token(&app, "Alice", "member").await;
    let (s, _, j) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(&alice_tok),
        Some(json!({
            "endpoint": ep,
            "keys": {"p256dh": "not-valid", "auth": "not-valid"}
        })),
    )
    .await;
    assert_eq!(s, StatusCode::BAD_REQUEST);
    assert_eq!(j["code"], "push_keys_invalid");

    // DELETE of another user's id follows 401 -> 404 -> 403:
    // ghost user deleting admin_sub_id gets 404 (not 403!), while deleting unknown id gets 403.
    let (s, _, j) = send_as_user(
        &open_app,
        Method::DELETE,
        &format!("/api/me/push-subscriptions/{admin_sub_id}"),
        "ghost",
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(j["code"], "push_subscription_not_found");

    let (s, _, j) = send_as_user(
        &open_app,
        Method::DELETE,
        "/api/me/push-subscriptions/unknown-id",
        "ghost",
        None,
    )
    .await;
    assert_eq!(s, StatusCode::FORBIDDEN);
    assert_eq!(j["code"], "push_user_record_missing");

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Required Test 8: Triggers, recipients, admin delivery exclusion, lost access
// ---------------------------------------------------------------------------

#[tokio::test]
async fn required_push_8_triggers_recipients_and_exclusions() {
    let dir = temp_dir("req8");
    let resolver = FakeResolver::public();
    let transport = FakeTransport::ok();
    let host = open_test_host(&dir, Some(ADMIN_TOKEN), resolver, transport.clone());
    let app = host.router();

    let (alice_id, _, alice_tok) = create_user_and_token(&app, "Alice", "member").await;
    let (bob_id, _, bob_tok) = create_user_and_token(&app, "Bob", "member").await;
    let (_charlie_id, _, charlie_tok) = create_user_and_token(&app, "Charlie", "admin").await;

    let keys_a = TestSubKeys::generate();
    let keys_b = TestSubKeys::generate();
    let keys_c = TestSubKeys::generate();

    let ep_a = "https://fcm.googleapis.com/fcm/send/alice-r8";
    let ep_b = "https://fcm.googleapis.com/fcm/send/bob-r8";
    let ep_c = "https://fcm.googleapis.com/fcm/send/charlie-r8";

    for (tok, ep, k) in [
        (&alice_tok, ep_a, &keys_a),
        (&bob_tok, ep_b, &keys_b),
        (&charlie_tok, ep_c, &keys_c),
    ] {
        let (s, _, _) = send_req(
            &app,
            Method::POST,
            "/api/me/push-subscriptions",
            Some(tok),
            Some(k.body(ep)),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED);
    }

    let now = Utc.with_ymd_and_hms(2026, 12, 30, 10, 0, 0).unwrap();
    let now_s = "2026-12-30T10:00:00.000Z";
    {
        let conn = db_open(&dir);
        // Group g1 created by alice; contains bob's bro (bot-bob) and alice's bro (bot-alice).
        // Charlie is an admin who neither created g1 nor owns a bro in g1!
        conn.execute(
            "INSERT INTO groups (id, tenant_id, name, created_at, created_by) VALUES ('g1', 'default', 'Project', ?1, ?2)",
            params![now_s, alice_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO bots (id, tenant_id, name, owner_user_id) VALUES ('bot-alice', 'default', 'ABro', ?1)",
            [&alice_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO bots (id, tenant_id, name, owner_user_id) VALUES ('bot-bob', 'default', 'BBro', ?1)",
            [&bob_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memberships (group_id, bot_id) VALUES ('g1', 'bot-alice')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memberships (group_id, bot_id) VALUES ('g1', 'bot-bob')",
            [],
        )
        .unwrap();

        // 1. Normal approval for bot-bob -> approval_needed to bob ONLY.
        conn.execute(
            "INSERT INTO approvals (id, group_id, bot_id, action, summary, created_at) VALUES ('ap1', 'g1', 'bot-bob', 'send', 'secret body', ?1)",
            [now_s],
        )
        .unwrap();
        // 2. Delegated task approval for bot-bob -> delegation_approval to bob ONLY.
        conn.execute(
            "INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at, delegated_by_bot_id)
             VALUES ('t-del', 'g1', 'bot-bob', 'p', 'running', ?1, ?1, 'bot-alice')",
            [now_s],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO approvals (id, group_id, bot_id, action, summary, created_at, task_id) VALUES ('ap-del', 'g1', 'bot-bob', 'send', 'secret', ?1, 't-del')",
            [now_s],
        )
        .unwrap();
        // 3. Option board by bot-alice -> option_board to alice ONLY.
        conn.execute(
            "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at) VALUES ('ob1', 'g1', '', 'q', '', 0, ?1)",
            [now_s],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO component_cards (id, group_id, kind, bot_id, bot_name, original_fallback, component, created_at)
             VALUES ('ob1', 'g1', 'option_board', 'bot-alice', 'ABro', 'q', '{}', ?1)",
            [now_s],
        )
        .unwrap();
        // 4. Delivery -> alice (creator+owner) and bob (bro owner), NOT charlie (unrelated admin)!
        conn.execute(
            "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at) VALUES ('d1', 'g1', '', 'reply', '', 0, ?1)",
            [now_s],
        )
        .unwrap();
        // 5. Exclusions: human message, hidden turn delivery, auto-review pending approval, settings approval (no group).
        conn.execute(
            "INSERT INTO messages (id, group_id, kind, body, created_at) VALUES ('m1', 'g1', 'text', 'human hi', ?1)",
            [now_s],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at, turn_hidden)
             VALUES ('t-hid', 'g1', 'bot-alice', 'p', 'done', ?1, ?1, 1)",
            [now_s],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at) VALUES ('d-hid', 'g1', 't-hid', 'hidden', '', 0, ?1)",
            [now_s],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO approvals (id, group_id, bot_id, action, summary, created_at, review_state) VALUES ('ap-rev', 'g1', 'bot-bob', 'send', 's', ?1, 'pending')",
            [now_s],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO approvals (id, group_id, bot_id, action, summary, created_at) VALUES ('ap-set', 'settings', 'settings', 'rule_add', 's', ?1)",
            [now_s],
        )
        .unwrap();
    }

    host.push_once(now).unwrap();
    let sent = transport.take_sent();

    let mut decoded: Vec<(String, PushKind, Option<String>)> = Vec::new();
    for req in &sent {
        let k = if req.endpoint == ep_a {
            &keys_a
        } else if req.endpoint == ep_b {
            &keys_b
        } else {
            &keys_c
        };
        let pt = decrypt_aes128gcm(&k.ua_secret, &k.auth_raw, &req.body).unwrap();
        let payload: PushPayload = serde_json::from_slice(&pt).unwrap();
        decoded.push((req.endpoint.clone(), payload.kind, payload.event_id));
    }

    assert!(decoded.contains(&(ep_b.into(), PushKind::ApprovalNeeded, Some("ap1".into()))));
    assert!(decoded.contains(&(
        ep_b.into(),
        PushKind::DelegationApproval,
        Some("ap-del".into())
    )));
    assert!(decoded.contains(&(ep_a.into(), PushKind::OptionBoard, Some("ob1".into()))));
    assert!(decoded.contains(&(ep_a.into(), PushKind::Delivery, Some("d1".into()))));
    assert!(decoded.contains(&(ep_b.into(), PushKind::Delivery, Some("d1".into()))));
    // Charlie (unrelated admin) gets NOTHING!
    assert!(!decoded.iter().any(|(ep, _, _)| ep == ep_c));
    assert_eq!(decoded.len(), 5, "unexpected extra pushes: {decoded:?}");

    // Answering ap1 and re-running push_once sends nothing new.
    {
        let conn = db_open(&dir);
        conn.execute(
            "UPDATE approvals SET decision = 'approved' WHERE id = 'ap1'",
            [],
        )
        .unwrap();
    }
    host.push_once(now + Duration::seconds(60)).unwrap();
    assert_eq!(transport.take_sent().len(), 0);

    // Bob loses access (his bro is removed from g1); a new delivery does NOT reach Bob.
    {
        let conn = db_open(&dir);
        conn.execute(
            "DELETE FROM memberships WHERE group_id = 'g1' AND bot_id = 'bot-bob'",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at) VALUES ('d2', 'g1', '', 'after removal', '', 0, '2026-12-30T10:02:00.000Z')",
            [],
        )
        .unwrap();
    }
    host.push_once(now + Duration::seconds(120)).unwrap();
    let sent2 = transport.take_sent();
    assert_eq!(sent2.len(), 1);
    assert_eq!(sent2[0].endpoint, ep_a);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Required Test 9: RFC 8291 decrypt, VAPID JWT verification, no plaintext leak, fail-closed
// ---------------------------------------------------------------------------

#[tokio::test]
async fn required_push_9_encryption_and_vapid_jwt_verification() {
    let dir = temp_dir("req9");
    let resolver = FakeResolver::public();
    let transport = FakeTransport::ok();
    let host = open_test_host(&dir, Some(ADMIN_TOKEN), resolver, transport.clone());
    let app = host.router();

    let (_, _, jpk) = send_req(
        &app,
        Method::GET,
        "/api/push/vapid-public-key",
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    let vapid_pk = jpk["publicKey"].as_str().unwrap().to_string();

    let keys = TestSubKeys::generate();
    let ep = "https://fcm.googleapis.com/fcm/send/crypto-check";
    let (s, _, _) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        Some(keys.body(ep)),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);

    let secret_group_name = "UltraSecretProjectName99";
    let secret_summary = "TOP_SECRET_MESSAGE_BODY_42";
    {
        let conn = db_open(&dir);
        conn.execute(
            "INSERT INTO groups (id, tenant_id, name, created_at, created_by) VALUES ('g-sec', 'default', ?1, '2026-12-30T10:00:00.000Z', 'local-admin')",
            [secret_group_name],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at) VALUES ('d-sec', 'g-sec', '', ?1, '', 0, '2026-12-30T10:00:00.000Z')",
            [secret_summary],
        )
        .unwrap();
    }

    host.push_once(Utc::now()).unwrap();
    let sent = transport.take_sent();
    assert_eq!(sent.len(), 1);
    let req = &sent[0];
    assert_eq!(req.content_encoding, "aes128gcm");

    // Verify VAPID JWT signature and claims.
    let auth_hdr = req.authorization.strip_prefix("vapid t=").unwrap();
    let (jwt, k_part) = auth_hdr.split_once(", k=").unwrap();
    assert_eq!(k_part, vapid_pk);
    let claims = verify_vapid_jwt(jwt, &vapid_pk).unwrap();
    assert_eq!(claims["aud"], "https://fcm.googleapis.com");
    assert!(claims["exp"].as_u64().unwrap() > 0);
    assert!(claims["sub"].as_str().unwrap().starts_with("mailto:"));

    // Neither raw body nor any header contains groupName or any plaintext field.
    let raw_body_str = String::from_utf8_lossy(&req.body);
    assert!(!raw_body_str.contains(secret_group_name));
    assert!(!raw_body_str.contains(secret_summary));
    assert!(!raw_body_str.contains("g-sec"));
    assert!(!req.topic.contains("g-sec"));
    assert!(!req.authorization.contains(secret_group_name));

    // Decrypt RFC 8291 body and check exact payload schema.
    let plaintext = decrypt_aes128gcm(&keys.ua_secret, &keys.auth_raw, &req.body).unwrap();
    let val: Value = serde_json::from_slice(&plaintext).unwrap();
    let obj = val.as_object().unwrap();
    assert_eq!(
        obj.len(),
        6,
        "payload must have only the 6 specified fields: {val}"
    );
    assert_eq!(val["v"], 1);
    assert_eq!(val["kind"], "delivery");
    assert_eq!(val["title"], "有新的回复");
    assert_eq!(val["groupName"], secret_group_name);
    assert_eq!(val["groupId"], "g-sec");
    assert_eq!(val["eventId"], "d-sec");
    assert!(!val.to_string().contains(secret_summary));

    // If encryption fails (corrupted stored p256dh), NOTHING is sent.
    {
        let conn = db_open(&dir);
        conn.execute("UPDATE push_subscriptions SET p256dh = 'corrupted'", [])
            .unwrap();
        conn.execute(
            "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at) VALUES ('d-fail', 'g-sec', '', 'x', '', 0, '2026-12-30T10:05:00.000Z')",
            [],
        )
        .unwrap();
    }
    host.push_once(Utc::now() + Duration::seconds(60)).unwrap();
    assert_eq!(transport.take_sent().len(), 0);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Required Test 10: Push service responses (2xx, 404/410 incl. retry & admin, 429/5xx retries, headers)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn required_push_10_push_service_responses_retries_and_headers() {
    let dir = temp_dir("req10");
    let resolver = FakeResolver::public();
    let transport = FakeTransport::ok();
    let host = open_test_host(&dir, Some(ADMIN_TOKEN), resolver, transport.clone());
    let app = host.router();
    let keys = TestSubKeys::generate();

    // Register 2 subscriptions as local-admin (env admin token).
    let ep_ok = "https://fcm.googleapis.com/fcm/send/ok-sub";
    let ep_gone = "https://fcm.googleapis.com/fcm/send/gone-sub";
    let (s1, _, j1) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        Some(keys.body(ep_ok)),
    )
    .await;
    assert_eq!(s1, StatusCode::CREATED);
    let sub_ok_id = j1["id"].as_str().unwrap().to_string();

    let (s2, _, _) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        Some(keys.body(ep_gone)),
    )
    .await;
    assert_eq!(s2, StatusCode::CREATED);

    let t0 = Utc.with_ymd_and_hms(2026, 12, 30, 12, 0, 0).unwrap();
    {
        let conn = db_open(&dir);
        conn.execute(
            "INSERT INTO groups (id, tenant_id, name, created_at, created_by) VALUES ('g1', 'default', 'G', '2026-12-30T12:00:00.000Z', 'local-admin')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO bots (id, tenant_id, name, owner_user_id) VALUES ('b1', 'default', 'B', 'local-admin')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO memberships (group_id, bot_id) VALUES ('g1', 'b1')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO approvals (id, group_id, bot_id, action, summary, created_at) VALUES ('a1', 'g1', 'b1', 'send', 's', '2026-12-30T12:00:00.000Z')",
            [],
        ).unwrap();
    }

    // 1st sub gets 201, 2nd sub gets 503 then 410 on retry -> 2nd sub auto-deleted!
    transport.push_response(Ok(PushHttpResponse {
        status: 201,
        retry_after_secs: None,
    }));
    transport.push_response(Ok(PushHttpResponse {
        status: 503,
        retry_after_secs: Some(10),
    }));
    host.push_once(t0).unwrap();
    let sent1 = transport.take_sent();
    assert_eq!(sent1.len(), 2);
    // Check approval headers: TTL=3600, Urgency=high
    assert_eq!(sent1[0].ttl, 3600);
    assert_eq!(sent1[0].urgency, "high");

    // 201 set lastSuccessAt on sub_ok_id.
    let (_, _, jl) = send_req(
        &app,
        Method::GET,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    let list: PushSubscriptions = serde_json::from_value(jl).unwrap();
    let ok_info = list
        .subscriptions
        .iter()
        .find(|s| s.id == sub_ok_id)
        .unwrap();
    assert!(ok_info.last_success_at.is_some());

    // Retry for ep_gone at t0 + 11s returns 410 -> auto-deletes local-admin subscription!
    transport.push_response(Ok(PushHttpResponse {
        status: 410,
        retry_after_secs: None,
    }));
    host.push_once(t0 + Duration::seconds(11)).unwrap();
    assert_eq!(transport.take_sent().len(), 1);
    let (_, _, jl2) = send_req(
        &app,
        Method::GET,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    let list2: PushSubscriptions = serde_json::from_value(jl2).unwrap();
    assert_eq!(
        list2.subscriptions.len(),
        1,
        "410 on retry must delete local-admin subscription"
    );
    assert_eq!(list2.subscriptions[0].id, sub_ok_id);

    // 429 retries at most twice (3 total attempts) and checks delivery TTL=900 / Urgency=normal.
    {
        let conn = db_open(&dir);
        conn.execute(
            "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at) VALUES ('d1', 'g1', '', 's', '', 0, '2026-12-30T12:02:00.000Z')",
            [],
        ).unwrap();
    }
    for _ in 0..3 {
        transport.push_response(Ok(PushHttpResponse {
            status: 429,
            retry_after_secs: Some(5),
        }));
    }
    let t1 = t0 + Duration::seconds(120);
    host.push_once(t1).unwrap(); // attempt 1
    let s_d1 = transport.take_sent();
    assert_eq!(s_d1.len(), 1);
    assert_eq!(s_d1[0].ttl, 900);
    assert_eq!(s_d1[0].urgency, "normal");

    host.push_once(t1 + Duration::seconds(6)).unwrap(); // retry 1
    assert_eq!(transport.take_sent().len(), 1);
    host.push_once(t1 + Duration::seconds(12)).unwrap(); // retry 2
    assert_eq!(transport.take_sent().len(), 1);
    host.push_once(t1 + Duration::seconds(30)).unwrap(); // exhausted -> 0
    assert_eq!(transport.take_sent().len(), 0);

    // Subscription kept after 429 exhaustion.
    let (_, _, jl3) = send_req(
        &app,
        Method::GET,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    let list3: PushSubscriptions = serde_json::from_value(jl3).unwrap();
    assert_eq!(list3.subscriptions.len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Required Test 11: Coalescing (30s), answered-card drop, and 30/min rate limit (approvals exempt)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn required_push_11_coalescing_and_rate_limit() {
    let dir = temp_dir("req11");
    let resolver = FakeResolver::public();
    let transport = FakeTransport::ok();
    let host = open_test_host(&dir, Some(ADMIN_TOKEN), resolver, transport.clone());
    let app = host.router();
    let keys = TestSubKeys::generate();

    let (s, _, _) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        Some(keys.body("https://fcm.googleapis.com/fcm/send/coal")),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED);

    let t0 = Utc.with_ymd_and_hms(2026, 12, 30, 14, 0, 0).unwrap();
    {
        let conn = db_open(&dir);
        conn.execute(
            "INSERT INTO groups (id, tenant_id, name, created_at, created_by) VALUES ('g1', 'default', 'G1', '2026-12-30T14:00:00.000Z', 'local-admin')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO bots (id, tenant_id, name, owner_user_id) VALUES ('b1', 'default', 'B1', 'local-admin')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO memberships (group_id, bot_id) VALUES ('g1', 'b1')",
            [],
        )
        .unwrap();
        // First delivery at t0.
        conn.execute(
            "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at) VALUES ('d1', 'g1', '', '1', '', 0, '2026-12-30T14:00:00.000Z')",
            [],
        ).unwrap();
    }
    host.push_once(t0).unwrap();
    let first = transport.take_sent();
    assert_eq!(first.len(), 1);

    // 3 more deliveries within 30s -> coalesced into ONE final send at t0+30s with eventId d4.
    {
        let conn = db_open(&dir);
        for id in ["d2", "d3", "d4"] {
            conn.execute(
                "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at) VALUES (?1, 'g1', '', 'x', '', 0, '2026-12-30T14:00:05.000Z')",
                [id],
            ).unwrap();
        }
    }
    host.push_once(t0 + Duration::seconds(10)).unwrap();
    assert_eq!(
        transport.take_sent().len(),
        0,
        "must wait for 30s coalescing window"
    );
    host.push_once(t0 + Duration::seconds(31)).unwrap();
    let second = transport.take_sent();
    assert_eq!(second.len(), 1);
    let pt = decrypt_aes128gcm(&keys.ua_secret, &keys.auth_raw, &second[0].body).unwrap();
    let payload: PushPayload = serde_json::from_slice(&pt).unwrap();
    assert_eq!(payload.event_id.as_deref(), Some("d4"));

    // Pending notification for an already answered approval is dropped.
    {
        let conn = db_open(&dir);
        conn.execute(
            "INSERT INTO approvals (id, group_id, bot_id, action, summary, created_at) VALUES ('ap-a', 'g1', 'b1', 'send', 's', '2026-12-30T14:01:00.000Z')",
            [],
        ).unwrap();
    }
    let t1 = t0 + Duration::seconds(60);
    host.push_once(t1).unwrap();
    assert_eq!(transport.take_sent().len(), 1); // ap-a sent immediately

    {
        let conn = db_open(&dir);
        conn.execute(
            "INSERT INTO approvals (id, group_id, bot_id, action, summary, created_at) VALUES ('ap-b', 'g1', 'b1', 'send', 's', '2026-12-30T14:01:05.000Z')",
            [],
        ).unwrap();
    }
    host.push_once(t1 + Duration::seconds(5)).unwrap(); // queued for t1+30s
    assert_eq!(transport.take_sent().len(), 0);
    {
        let conn = db_open(&dir);
        conn.execute(
            "UPDATE approvals SET decision = 'approved' WHERE id = 'ap-b'",
            [],
        )
        .unwrap();
    }
    host.push_once(t1 + Duration::seconds(35)).unwrap(); // already answered -> dropped!
    assert_eq!(transport.take_sent().len(), 0);

    // Rate limit: 35 distinct groups send deliveries in the same minute -> capped at 30!
    // Meanwhile approval_needed and delegation_approval beyond 30 are STILL sent and do not count.
    let t2 = t0 + Duration::seconds(300);
    {
        let conn = db_open(&dir);
        for i in 0..35 {
            let gid = format!("rl-g-{i}");
            let did = format!("rl-d-{i}");
            conn.execute(
                "INSERT INTO groups (id, tenant_id, name, created_at, created_by) VALUES (?1, 'default', ?1, '2026-12-30T14:05:00.000Z', 'local-admin')",
                [&gid],
            ).unwrap();
            conn.execute(
                "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at) VALUES (?1, ?2, '', 's', '', 0, '2026-12-30T14:05:00.000Z')",
                params![did, gid],
            ).unwrap();
        }
        // Also create an approval and a delegation approval after the 35 deliveries!
        conn.execute(
            "INSERT INTO approvals (id, group_id, bot_id, action, summary, created_at) VALUES ('rl-ap', 'rl-g-0', 'b1', 'send', 's', '2026-12-30T14:05:01.000Z')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at, delegated_by_bot_id)
             VALUES ('rl-tdel', 'rl-g-1', 'b1', 'p', 'running', '2026-12-30T14:05:01.000Z', '2026-12-30T14:05:01.000Z', 'b1')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO approvals (id, group_id, bot_id, action, summary, created_at, task_id) VALUES ('rl-delap', 'rl-g-1', 'b1', 'send', 's', '2026-12-30T14:05:01.000Z', 'rl-tdel')",
            [],
        ).unwrap();
    }
    host.push_once(t2).unwrap();
    let rl_sent = transport.take_sent();
    let mut delivery_count = 0;
    let mut approval_count = 0;
    let mut del_approval_count = 0;
    for req in &rl_sent {
        let pt = decrypt_aes128gcm(&keys.ua_secret, &keys.auth_raw, &req.body).unwrap();
        let p: PushPayload = serde_json::from_slice(&pt).unwrap();
        match p.kind {
            PushKind::Delivery => delivery_count += 1,
            PushKind::ApprovalNeeded => approval_count += 1,
            PushKind::DelegationApproval => del_approval_count += 1,
            PushKind::OptionBoard => {}
        }
    }
    assert_eq!(delivery_count, 30, "non-exempt deliveries capped at 30/min");
    assert_eq!(approval_count, 1, "approval_needed exempt from 30/min cap");
    assert_eq!(
        del_approval_count, 1,
        "delegation_approval exempt from 30/min cap"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Required Test 12: Live SSE suppression (delivery-only, per-token + per-group)
// ---------------------------------------------------------------------------

#[tokio::test]
async fn required_push_12_live_sse_suppression() {
    let dir = temp_dir("req12");
    let resolver = FakeResolver::public();
    let transport = FakeTransport::ok();
    let host = open_test_host(&dir, Some(ADMIN_TOKEN), resolver, transport.clone());
    let app = host.router();

    let (alice_id, tok1_id, tok1) = create_user_and_token(&app, "Alice", "member").await;
    let (_tok2_id, tok2) = create_extra_token(&app, &alice_id, "phone").await;

    let keys = TestSubKeys::generate();
    let ep1 = "https://fcm.googleapis.com/fcm/send/desktop-tok1";
    let ep2 = "https://fcm.googleapis.com/fcm/send/phone-tok2";
    for (tok, ep) in [(&tok1, ep1), (&tok2, ep2)] {
        let (s, _, _) = send_req(
            &app,
            Method::POST,
            "/api/me/push-subscriptions",
            Some(tok),
            Some(keys.body(ep)),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED);
    }

    let t0 = Utc.with_ymd_and_hms(2026, 12, 30, 15, 0, 0).unwrap();
    {
        let conn = db_open(&dir);
        conn.execute(
            "INSERT INTO groups (id, tenant_id, name, created_at, created_by) VALUES ('g1', 'default', 'G1', '2026-12-30T15:00:00.000Z', ?1)",
            [&alice_id],
        ).unwrap();
        conn.execute(
            "INSERT INTO groups (id, tenant_id, name, created_at, created_by) VALUES ('g2', 'default', 'G2', '2026-12-30T15:00:00.000Z', ?1)",
            [&alice_id],
        ).unwrap();
        conn.execute(
            "INSERT INTO bots (id, tenant_id, name, owner_user_id) VALUES ('b1', 'default', 'B1', ?1)",
            [&alice_id],
        ).unwrap();
        conn.execute(
            "INSERT INTO memberships (group_id, bot_id) VALUES ('g1', 'b1')",
            [],
        )
        .unwrap();
    }

    // Open a real SSE stream for g1 using tok1!
    let sse_req = Request::builder()
        .method(Method::GET)
        .uri("/api/groups/g1/stream")
        .header(header::AUTHORIZATION, format!("Bearer {tok1}"))
        .body(Body::empty())
        .unwrap();
    let sse_resp = app.clone().oneshot(sse_req).await.unwrap();
    assert_eq!(sse_resp.status(), StatusCode::OK);
    assert!(host.push.live_sse.is_live(&tok1_id, "g1"));

    {
        let conn = db_open(&dir);
        // Delivery in g1 -> suppressed for ep1 (tok1), pushed to ep2 (tok2)!
        conn.execute(
            "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at) VALUES ('d-g1', 'g1', '', 's', '', 0, '2026-12-30T15:00:00.000Z')",
            [],
        ).unwrap();
        // Delivery in g2 -> pushed to BOTH ep1 and ep2!
        conn.execute(
            "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at) VALUES ('d-g2', 'g2', '', 's', '', 0, '2026-12-30T15:00:00.000Z')",
            [],
        ).unwrap();
        // Approval and option board in g1 -> pushed to BOTH ep1 and ep2!
        conn.execute(
            "INSERT INTO approvals (id, group_id, bot_id, action, summary, created_at) VALUES ('ap-g1', 'g1', 'b1', 'send', 's', '2026-12-30T15:00:00.000Z')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at) VALUES ('ob-g1', 'g1', '', 'q', '', 0, '2026-12-30T15:00:00.000Z')",
            [],
        ).unwrap();
        conn.execute(
            "INSERT INTO component_cards (id, group_id, kind, bot_id, bot_name, original_fallback, component, created_at)
             VALUES ('ob-g1', 'g1', 'option_board', 'b1', 'B1', 'q', '{}', '2026-12-30T15:00:00.000Z')",
            [],
        ).unwrap();
    }

    host.push_once(t0).unwrap();
    let sent = transport.take_sent();
    let decoded: Vec<(String, String, PushKind)> = sent
        .iter()
        .map(|r| {
            let pt = decrypt_aes128gcm(&keys.ua_secret, &keys.auth_raw, &r.body).unwrap();
            let p: PushPayload = serde_json::from_slice(&pt).unwrap();
            (r.endpoint.clone(), p.group_id, p.kind)
        })
        .collect();

    // ep1 did NOT get delivery for g1, DID get delivery for g2, approval for g1, option_board for g1.
    assert!(!decoded.contains(&(ep1.into(), "g1".into(), PushKind::Delivery)));
    assert!(decoded.contains(&(ep2.into(), "g1".into(), PushKind::Delivery)));
    assert!(decoded.contains(&(ep1.into(), "g2".into(), PushKind::Delivery)));
    assert!(decoded.contains(&(ep2.into(), "g2".into(), PushKind::Delivery)));
    assert!(decoded.contains(&(ep1.into(), "g1".into(), PushKind::ApprovalNeeded)));
    assert!(decoded.contains(&(ep2.into(), "g1".into(), PushKind::ApprovalNeeded)));
    assert!(decoded.contains(&(ep1.into(), "g1".into(), PushKind::OptionBoard)));
    assert!(decoded.contains(&(ep2.into(), "g1".into(), PushKind::OptionBoard)));

    // Dropping the SSE response releases the RAII LiveSseGuard.
    drop(sse_resp);
    assert!(!host.push.live_sse.is_live(&tok1_id, "g1"));

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Required Test 13: Existing /events, SSE, threads unchanged + no CORS headers
// ---------------------------------------------------------------------------

#[tokio::test]
async fn required_push_13_existing_routes_unchanged_and_no_cors() {
    let dir = temp_dir("req13");
    let resolver = FakeResolver::public();
    let transport = FakeTransport::ok();
    let host = open_test_host(&dir, Some(ADMIN_TOKEN), resolver, transport);
    let app = host.router();
    let keys = TestSubKeys::generate();

    // All 4 push endpoints return NO Access-Control-Allow-* CORS headers.
    let (_, h1, _) = send_req(
        &app,
        Method::GET,
        "/api/push/vapid-public-key",
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    let (_, h2, jsub) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        Some(keys.body("https://fcm.googleapis.com/fcm/send/cors-check")),
    )
    .await;
    let sub_id = jsub["id"].as_str().unwrap().to_string();
    let (_, h3, _) = send_req(
        &app,
        Method::GET,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    let (_, h4, _) = send_req(
        &app,
        Method::DELETE,
        &format!("/api/me/push-subscriptions/{sub_id}"),
        Some(ADMIN_TOKEN),
        None,
    )
    .await;

    for headers in [h1, h2, h3, h4] {
        for (name, _) in &headers {
            assert!(
                !name
                    .as_str()
                    .to_ascii_lowercase()
                    .starts_with("access-control-"),
                "unexpected CORS header: {name}"
            );
        }
    }

    // Existing group /events and thread responses parse as unchanged contract types.
    let (sg, _, jg) = send_req(
        &app,
        Method::POST,
        "/api/groups",
        Some(ADMIN_TOKEN),
        Some(json!({"name": "Compat"})),
    )
    .await;
    assert_eq!(sg, StatusCode::CREATED);
    let gid = jg["id"].as_str().unwrap().to_string();

    let (sm, _, jm) = send_req(
        &app,
        Method::POST,
        &format!("/api/groups/{gid}/messages"),
        Some(ADMIN_TOKEN),
        Some(json!({"kind": "text", "body": "hello"})),
    )
    .await;
    assert_eq!(sm, StatusCode::CREATED);
    let mid = jm["id"].as_str().unwrap().to_string();

    let (se, _, je) = send_req(
        &app,
        Method::GET,
        &format!("/api/groups/{gid}/events"),
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    assert_eq!(se, StatusCode::OK);
    let events: robroz_contract::Events = serde_json::from_value(je).unwrap();
    assert_eq!(events.events.len(), 1);

    let (st, _, jt) = send_req(
        &app,
        Method::GET,
        &format!("/api/groups/{gid}/threads/{mid}"),
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let _thread: robroz_contract::v045::ThreadEvents = serde_json::from_value(jt).unwrap();

    let _ = std::fs::remove_dir_all(&dir);
}

// ---------------------------------------------------------------------------
// Required Test 14: DNS rebinding across every blocked class & between retries
// ---------------------------------------------------------------------------

#[tokio::test]
async fn required_push_14_dns_rebinding_all_blocked_classes() {
    let dir = temp_dir("req14");
    let resolver = FakeResolver::public();
    let transport = FakeTransport::ok();
    let host = open_test_host(&dir, Some(ADMIN_TOKEN), resolver.clone(), transport.clone());
    let app = host.router();
    let keys = TestSubKeys::generate();

    // Registration with blocked DNS answer returns 400 push_endpoint_forbidden.
    resolver.set(
        "blocked-reg.push.com",
        Ok(vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))]),
    );
    let (sb, _, jb) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        Some(keys.body("https://blocked-reg.push.com/send")),
    )
    .await;
    assert_eq!(sb, StatusCode::BAD_REQUEST);
    assert_eq!(jb["code"], "push_endpoint_forbidden");

    // Register endpoint resolving to public IP.
    let rebind_host = "rebind.push.com";
    resolver.set(rebind_host, Ok(vec![PUBLIC_IP]));
    let (sr, _, _) = send_req(
        &app,
        Method::POST,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        Some(keys.body("https://rebind.push.com/send/1")),
    )
    .await;
    assert_eq!(sr, StatusCode::CREATED);

    {
        let conn = db_open(&dir);
        conn.execute(
            "INSERT INTO groups (id, tenant_id, name, created_at, created_by) VALUES ('g1', 'default', 'G', '2026-12-30T16:00:00.000Z', 'local-admin')",
            [],
        ).unwrap();
    }

    let blocked_sets: Vec<(&str, Vec<IpAddr>)> = vec![
        (
            "ipv4_private_10",
            vec![IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))],
        ),
        (
            "ipv4_private_172",
            vec![IpAddr::V4(Ipv4Addr::new(172, 16, 0, 1))],
        ),
        (
            "ipv4_private_192",
            vec![IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))],
        ),
        (
            "ipv4_loopback",
            vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))],
        ),
        (
            "ipv4_link_local",
            vec![IpAddr::V4(Ipv4Addr::new(169, 254, 169, 254))],
        ),
        (
            "ipv6_ula",
            vec![IpAddr::V6("fc00::1".parse::<Ipv6Addr>().unwrap())],
        ),
        (
            "ipv6_link_local",
            vec![IpAddr::V6("fe80::1".parse::<Ipv6Addr>().unwrap())],
        ),
        ("ipv6_loopback", vec![IpAddr::V6(Ipv6Addr::LOCALHOST)]),
        (
            "ipv6_multicast",
            vec![IpAddr::V6("ff02::1".parse::<Ipv6Addr>().unwrap())],
        ),
        ("ipv6_unspecified", vec![IpAddr::V6(Ipv6Addr::UNSPECIFIED)]),
        (
            "ipv4_mapped",
            vec![IpAddr::V6(
                "::ffff:93.184.216.34".parse::<Ipv6Addr>().unwrap(),
            )],
        ),
        (
            "mixed_public_private",
            vec![PUBLIC_IP, IpAddr::V4(Ipv4Addr::new(10, 0, 0, 1))],
        ),
        ("empty_dns", vec![]),
    ];

    let mut ts = Utc.with_ymd_and_hms(2026, 12, 30, 16, 0, 0).unwrap();
    for (idx, (label, addrs)) in blocked_sets.into_iter().enumerate() {
        resolver.set(rebind_host, Ok(addrs));
        let before_calls = resolver.call_count();
        {
            let conn = db_open(&dir);
            conn.execute(
                "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at) VALUES (?1, 'g1', '', 's', '', 0, '2026-12-30T16:00:00.000Z')",
                [format!("d-reb-{idx}")],
            ).unwrap();
        }
        host.push_once(ts).unwrap();
        assert!(
            resolver.call_count() > before_calls,
            "{label}: must re-resolve DNS"
        );
        assert_eq!(transport.take_sent().len(), 0, "{label}: must send nothing");
        ts += Duration::seconds(60);
    }

    // Subscription is still kept after all blocked sends.
    let (_, _, jl) = send_req(
        &app,
        Method::GET,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    let list: PushSubscriptions = serde_json::from_value(jl).unwrap();
    assert_eq!(list.subscriptions.len(), 1);

    // DNS change BETWEEN first attempt (503) and retry (rebound to 127.0.0.1) is also detected!
    resolver.set(rebind_host, Ok(vec![PUBLIC_IP]));
    transport.push_response(Ok(PushHttpResponse {
        status: 503,
        retry_after_secs: Some(5),
    }));
    {
        let conn = db_open(&dir);
        conn.execute(
            "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at) VALUES ('d-retry-reb', 'g1', '', 's', '', 0, '2026-12-30T16:30:00.000Z')",
            [],
        ).unwrap();
    }
    host.push_once(ts).unwrap();
    assert_eq!(
        transport.take_sent().len(),
        1,
        "first attempt with public IP runs"
    );

    // Rebind DNS to loopback before the retry!
    resolver.set(
        rebind_host,
        Ok(vec![IpAddr::V4(Ipv4Addr::new(127, 0, 0, 1))]),
    );
    let calls_before_retry = resolver.call_count();
    host.push_once(ts + Duration::seconds(10)).unwrap();
    assert!(
        resolver.call_count() > calls_before_retry,
        "retry must re-resolve DNS"
    );
    assert_eq!(
        transport.take_sent().len(),
        0,
        "rebound retry must send nothing"
    );

    // Subscription still kept.
    let (_, _, jl2) = send_req(
        &app,
        Method::GET,
        "/api/me/push-subscriptions",
        Some(ADMIN_TOKEN),
        None,
    )
    .await;
    let list2: PushSubscriptions = serde_json::from_value(jl2).unwrap();
    assert_eq!(list2.subscriptions.len(), 1);

    let _ = std::fs::remove_dir_all(&dir);
}
