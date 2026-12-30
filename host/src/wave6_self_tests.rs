//! Wave 6 (contract-v0.4.10) host tests: users manage their own tokens.
//! Every request goes over real HTTP to a TCP listener on loopback.

use super::*;

async fn mine(s: &Server, bearer: Option<&str>, body: Value) -> (String, String, Value) {
    let (st, v, raw) = s.call("POST", "/api/me/tokens", bearer, Some(body)).await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    (
        v["token"].as_str().unwrap().to_string(),
        v["id"].as_str().unwrap().to_string(),
        v,
    )
}

async fn del(s: &Server, id: &str, bearer: Option<&str>) -> (StatusCode, Value, String) {
    s.call("DELETE", &format!("/api/tokens/{id}"), bearer, None)
        .await
}

async fn member(s: &Server, name: &str) -> (String, String, String) {
    let id = admin_creates_user(s, name, None).await;
    let (token, tid) = issue(s, &id, json!({})).await;
    (id, token, tid)
}

fn count(s: &Server) -> i64 {
    s.conn()
        .query_row("SELECT COUNT(*) FROM user_tokens", [], |r| r.get(0))
        .unwrap()
}

fn active(s: &Server, user: &str) -> i64 {
    s.conn()
        .query_row(
            "SELECT COUNT(*) FROM user_tokens WHERE user_id = ?1 AND revoked_at IS NULL
             AND (expires_at IS NULL OR expires_at > ?2)",
            params![user, crate::now_rfc3339()],
            |r| r.get(0),
        )
        .unwrap()
}

async fn assert_works(s: &Server, token: &str, user: &str) {
    let (st, v, raw) = s.call("GET", "/api/me", Some(token), None).await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    assert_eq!(v["id"], user);
}

async fn assert_rejected(s: &Server, token: &str) {
    let (st, v, raw) = s.call("GET", "/api/me", Some(token), None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED, "{raw}");
    assert_eq!(v["code"], "token_rejected");
}

fn expire(s: &Server, id: &str) {
    s.conn()
        .execute(
            "UPDATE user_tokens SET expires_at = '2000-01-01T00:00:00.000Z' WHERE id = ?1",
            [id],
        )
        .unwrap();
}

async fn assert_limit(s: &Server, bearer: Option<&str>) {
    let before = count(s);
    let (st, v, raw) = s
        .call("POST", "/api/me/tokens", bearer, Some(json!({})))
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{raw}");
    assert_eq!(v["code"], "token_limit_reached");
    assert!(v.get("token").is_none());
    assert_eq!(
        count(s),
        before,
        "a rejected request must not create a token"
    );
}

/// Serves the same database from a second listener.
async fn second_server(s: &Server, token: Option<&str>) -> Server {
    let dir = TempDir::new("second");
    let host = open_host(&dir, &s.db, token);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let app = host.router();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    Server {
        _dir: dir,
        db: s.db.clone(),
        base: format!("http://{addr}"),
    }
}

#[tokio::test]
async fn user_a_revoking_other_users_token_and_unknown_id_get_identical_403() {
    let s = Server::start("self-foreign", Some(ENV)).await;
    let (a, at, _) = member(&s, "User A").await;
    let (b, bt, bid) = member(&s, "User B").await;
    let (foreign_st, foreign_v, foreign_raw) = del(&s, &bid, Some(&at)).await;
    let (unknown_st, _, unknown_raw) = del(&s, "does-not-exist", Some(&at)).await;
    assert_eq!(foreign_st, StatusCode::FORBIDDEN);
    assert_eq!(unknown_st, foreign_st);
    assert_eq!(foreign_v["code"], "not_token_owner");
    assert_eq!(foreign_raw.as_bytes(), unknown_raw.as_bytes());
    assert_works(&s, &bt, &b).await;

    // Another user's already revoked token gives the same response.
    let (_, revoked) = issue(&s, &b, json!({})).await;
    assert_eq!(del(&s, &revoked, Some(ENV)).await.0, StatusCode::NO_CONTENT);
    let (st, _, raw) = del(&s, &revoked, Some(&at)).await;
    assert_eq!(st, foreign_st);
    assert_eq!(raw.as_bytes(), foreign_raw.as_bytes());

    // The admin endpoints stay admin only, for other users and for oneself.
    for target in [&b, &a] {
        let path = format!("/api/users/{target}/tokens");
        for (m, body) in [("GET", None), ("POST", Some(json!({})))] {
            let (st, v, raw) = s.call(m, &path, Some(&at), body).await;
            assert_eq!(st, StatusCode::FORBIDDEN, "{m} {path}: {raw}");
            assert_eq!(v["code"], "not_admin");
        }
    }
}

#[tokio::test]
async fn self_tokens_create_and_list_only_callers_tokens() {
    let s = Server::start("self-list", Some(ENV)).await;
    let (b, bt, b_admin) = member(&s, "User B").await;
    let (c, ct, c_admin) = member(&s, "User C").await;

    let (b_new, b1, v) = mine(
        &s,
        Some(&bt),
        json!({"label": " phone ", "expiresAt": "2099-01-01T00:00:00Z"}),
    )
    .await;
    assert_eq!(v["userId"], b.as_str());
    assert_eq!(v["label"], "phone");
    assert_eq!(v["expiresAt"], "2099-01-01T00:00:00.000Z");
    assert_works(&s, &b_new, &b).await;

    let (c_new, c1, v) = mine(&s, Some(&ct), json!({})).await;
    assert_eq!(v["userId"], c.as_str());
    assert_works(&s, &c_new, &c).await;

    // An empty body is the same as an empty object.
    let (st, v, raw) = s.call("POST", "/api/me/tokens", Some(&bt), None).await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    let b2 = v["id"].as_str().unwrap().to_string();
    assert_eq!(v["userId"], b.as_str());

    let (st, list, raw) = s
        .call(
            "GET",
            &format!("/api/me/tokens?userId={c}"),
            Some(&bt),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    let tokens = list["tokens"].as_array().unwrap();
    let ids: Vec<&str> = tokens.iter().map(|t| t["id"].as_str().unwrap()).collect();
    assert_eq!(ids, [b2.as_str(), b1.as_str(), b_admin.as_str()]);
    assert!(tokens.iter().all(|t| t["userId"] == b.as_str()));

    let (_, list, _) = s.call("GET", "/api/me/tokens", Some(&ct), None).await;
    let ids: Vec<&str> = list["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [c1.as_str(), c_admin.as_str()]);

    // The admin's self-service list contains only the admin's own tokens.
    let (st, list, _) = s.call("GET", "/api/me/tokens", Some(ENV), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(list["tokens"], json!([]));

    let (_, admin_list, _) = s
        .call("GET", &format!("/api/users/{b}/tokens"), Some(ENV), None)
        .await;
    let (_, my_list, _) = s.call("GET", "/api/me/tokens", Some(&bt), None).await;
    // Each authenticated request updates lastUsedAt, so compare the rest.
    let strip = |mut v: Value| {
        for t in v["tokens"].as_array_mut().unwrap() {
            t.as_object_mut().unwrap().remove("lastUsedAt");
        }
        v
    };
    assert_eq!(strip(admin_list), strip(my_list));
}

#[tokio::test]
async fn create_my_token_rejects_unknown_fields_and_invalid_values() {
    let s = Server::start("self-body", Some(ENV)).await;
    let (b, bt, _) = member(&s, "User B").await;
    let c = admin_creates_user(&s, "User C", None).await;
    let before = count(&s);

    for body in [
        json!({"userId": c}),
        json!({"user_id": c}),
        json!({"role": "admin"}),
        json!({"label": "x", "extra": true}),
    ] {
        let (st, v, raw) = s
            .call("POST", "/api/me/tokens", Some(&bt), Some(body))
            .await;
        assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY, "{raw}");
        assert_eq!(v["code"], "unknown_field");
    }
    for body in [
        json!({"label": "x".repeat(81)}),
        json!({"expiresAt": "not a time"}),
        json!({"expiresAt": "2000-01-01T00:00:00Z"}),
    ] {
        let (st, v, raw) = s
            .call("POST", "/api/me/tokens", Some(&bt), Some(body))
            .await;
        assert_eq!(st, StatusCode::BAD_REQUEST, "{raw}");
        assert_eq!(v["code"], "bad_request");
    }
    let (st, v, _) = s
        .call(
            "POST",
            "/api/me/tokens",
            Some(&bt),
            Some(json!({"label": 5})),
        )
        .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(v["code"], "invalid_field");
    assert_eq!(count(&s), before);

    // A query parameter never selects another user.
    let (st, v, _) = s
        .call(
            "POST",
            &format!("/api/me/tokens?userId={c}"),
            Some(&bt),
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(v["userId"], b.as_str());
}

#[tokio::test]
async fn twenty_first_active_self_token_returns_409_token_limit_reached() {
    let s = Server::start("self-cap", Some(ENV)).await;
    let (a, at, _) = member(&s, "User A").await;
    for _ in 1..20 {
        mine(&s, Some(&at), json!({})).await;
    }
    assert_eq!(active(&s, &a), 20);
    assert_limit(&s, Some(&at)).await;

    // Mixed: some tokens were issued by an admin.
    let (b, bt, _) = member(&s, "User B").await;
    for _ in 0..7 {
        issue(&s, &b, json!({})).await;
    }
    for _ in 8..20 {
        mine(&s, Some(&bt), json!({})).await;
    }
    assert_eq!(active(&s, &b), 20);
    assert_limit(&s, Some(&bt)).await;

    // Invalid bodies are rejected before the cap is checked.
    let before = count(&s);
    let (st, v, _) = s
        .call(
            "POST",
            "/api/me/tokens",
            Some(&bt),
            Some(json!({"expiresAt": "bad"})),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["code"], "bad_request");
    let (st, v, _) = s
        .call(
            "POST",
            "/api/me/tokens",
            Some(&bt),
            Some(json!({"userId": a})),
        )
        .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    assert_eq!(v["code"], "unknown_field");
    assert_eq!(count(&s), before);

    // All 20 issued by an admin also reach the cap.
    let d = admin_creates_user(&s, "User D", None).await;
    let (dt, _) = issue(&s, &d, json!({})).await;
    for _ in 1..20 {
        issue(&s, &d, json!({})).await;
    }
    assert_limit(&s, Some(&dt)).await;

    // The admin issuance endpoint is exempt, even beyond the cap.
    issue(&s, &b, json!({})).await;
    issue(&s, &b, json!({})).await;
    assert_eq!(active(&s, &b), 22);
    assert_limit(&s, Some(&bt)).await;

    // The cap also applies to admins using the self-service endpoint.
    for _ in 0..20 {
        mine(&s, Some(ENV), json!({})).await;
    }
    assert_limit(&s, Some(ENV)).await;
    let ops = admin_creates_user(&s, "Ops", Some("admin")).await;
    let (ot, _) = issue(&s, &ops, json!({})).await;
    for _ in 1..20 {
        mine(&s, Some(&ot), json!({})).await;
    }
    assert_limit(&s, Some(&ot)).await;
    let (st, _, _) = s
        .call(
            "POST",
            &format!("/api/users/{ops}/tokens"),
            Some(&ot),
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    // Another user has an independent allowance.
    let (_, ct, _) = member(&s, "User C").await;
    mine(&s, Some(&ct), json!({})).await;
}

#[tokio::test]
async fn revoking_or_expiring_a_token_frees_a_self_token_slot() {
    let s = Server::start("self-free", Some(ENV)).await;
    let (b, bt, _) = member(&s, "User B").await;
    let (_, admin_issued) = issue(&s, &b, json!({})).await;
    let mut last = String::new();
    for _ in 2..20 {
        last = mine(&s, Some(&bt), json!({})).await.1;
    }
    assert_limit(&s, Some(&bt)).await;

    // Revoking an admin-issued token frees one slot.
    assert_eq!(
        del(&s, &admin_issued, Some(&bt)).await.0,
        StatusCode::NO_CONTENT
    );
    mine(&s, Some(&bt), json!({})).await;
    assert_limit(&s, Some(&bt)).await;

    // Expiry frees one slot.
    expire(&s, &last);
    mine(&s, Some(&bt), json!({})).await;
    assert_eq!(active(&s, &b), 20);
    assert_limit(&s, Some(&bt)).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_self_token_requests_never_exceed_twenty() {
    let s = Arc::new(Server::start("self-conc", Some(ENV)).await);
    let (b, bt, _) = member(&s, "User B").await;
    for _ in 1..15 {
        issue(&s, &b, json!({})).await;
    }
    assert_eq!(active(&s, &b), 15);
    let barrier = Arc::new(tokio::sync::Barrier::new(12));
    let mut tasks = Vec::new();
    for _ in 0..12 {
        let s = s.clone();
        let bt = bt.clone();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            let (st, v, _) = s
                .call("POST", "/api/me/tokens", Some(&bt), Some(json!({})))
                .await;
            (st, v)
        }));
    }
    let (mut created, mut limited) = (0, 0);
    for t in tasks {
        let (st, v) = t.await.unwrap();
        match st {
            StatusCode::CREATED => created += 1,
            StatusCode::CONFLICT => {
                assert_eq!(v["code"], "token_limit_reached");
                limited += 1;
            }
            other => panic!("unexpected {other}: {v}"),
        }
    }
    assert_eq!((created, limited), (5, 7));
    assert_eq!(active(&s, &b), 20);
}

#[tokio::test]
async fn revoking_current_token_returns_204_and_next_request_is_401() {
    let s = Server::start("self-revoke", Some(ENV)).await;
    let (b, other, admin_issued) = member(&s, "User B").await;
    let (current, current_id, _) = mine(&s, Some(&other), json!({})).await;
    assert_works(&s, &current, &b).await;

    let (st, _, raw) = del(&s, &current_id, Some(&current)).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    assert!(raw.is_empty());
    assert_rejected(&s, &current).await;
    assert_works(&s, &other, &b).await;

    // Repeated revocation keeps the original revocation time.
    let first: String = s
        .conn()
        .query_row(
            "SELECT revoked_at FROM user_tokens WHERE id = ?1",
            [&current_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        del(&s, &current_id, Some(&other)).await.0,
        StatusCode::NO_CONTENT
    );
    let (_, list, _) = s.call("GET", "/api/me/tokens", Some(&other), None).await;
    let item = list["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == current_id.as_str())
        .unwrap();
    assert_eq!(item["revokedAt"], first.as_str());

    // The owner may also revoke their last token, issued by an admin.
    assert_eq!(
        del(&s, &admin_issued, Some(&other)).await.0,
        StatusCode::NO_CONTENT
    );
    assert_rejected(&s, &other).await;
    assert_eq!(active(&s, &b), 0);
}

#[tokio::test]
async fn admins_still_revoke_any_token_and_get_404_for_unknown_ids() {
    let s = Server::start("self-admin", Some(ENV)).await;
    let (b, bt, _) = member(&s, "User B").await;
    let ops = admin_creates_user(&s, "Ops", Some("admin")).await;
    let (ot, _) = issue(&s, &ops, json!({})).await;

    for admin in [ENV, ot.as_str()] {
        let (t, id, _) = mine(&s, Some(&bt), json!({})).await;
        assert_eq!(del(&s, &id, Some(admin)).await.0, StatusCode::NO_CONTENT);
        assert_rejected(&s, &t).await;
        assert_eq!(del(&s, &id, Some(admin)).await.0, StatusCode::NO_CONTENT);
        let (st, v, _) = del(&s, "does-not-exist", Some(admin)).await;
        assert_eq!(st, StatusCode::NOT_FOUND);
        assert_eq!(v["code"], "token_not_found");
    }
    assert_works(&s, &bt, &b).await;
    assert_works(&s, ENV, "local-admin").await;

    // A per-user admin sees only its own tokens on the self-service endpoint.
    let (t, _, v) = mine(&s, Some(&ot), json!({})).await;
    assert_eq!(v["userId"], ops.as_str());
    assert_works(&s, &t, &ops).await;
    let (_, list, _) = s.call("GET", "/api/me/tokens", Some(&ot), None).await;
    assert_eq!(list["tokens"].as_array().unwrap().len(), 2);
    assert!(list["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .all(|t| t["userId"] == ops.as_str()));

    // A per-user token of the bootstrap admin follows that user's current role.
    let (root_user_token, _) = issue(&s, "local-admin", json!({})).await;
    let (_, bid, _) = mine(&s, Some(&bt), json!({})).await;
    s.conn()
        .execute(
            "UPDATE users SET role = 'member' WHERE id = 'local-admin'",
            [],
        )
        .unwrap();
    let (st, v, _) = del(&s, &bid, Some(&root_user_token)).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["code"], "not_token_owner");
    // The env token remains an admin.
    assert_eq!(del(&s, &bid, Some(ENV)).await.0, StatusCode::NO_CONTENT);
}

#[tokio::test]
async fn self_token_is_stored_as_sha256_and_listed_with_last4_only() {
    let s = Server::start("self-store", Some(ENV)).await;
    let (_, bt, _) = member(&s, "User B").await;
    let (token, id, v) = mine(&s, Some(&bt), json!({"label": "script"})).await;
    assert!(token.starts_with("rbzu_"));
    assert_eq!(token.len(), 48);
    let expected_last4 = &token[token.len() - 4..];
    assert_eq!(v["last4"], expected_last4);

    let hash = sha256_hex(&token);
    let stored: String = s
        .conn()
        .query_row(
            "SELECT token_hash FROM user_tokens WHERE id = ?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(stored, hash);

    let (st, list, raw) = s.call("GET", "/api/me/tokens", Some(&token), None).await;
    assert_eq!(st, StatusCode::OK);
    assert!(!raw.contains(&token));
    assert!(!raw.contains(&hash));
    assert!(!raw.contains(&token[5..token.len() - 4]));
    let item = list["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id.as_str())
        .unwrap()
        .as_object()
        .unwrap();
    let mut keys: Vec<&str> = item.keys().map(String::as_str).collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        [
            "createdAt",
            "expiresAt",
            "id",
            "label",
            "last4",
            "lastUsedAt",
            "revokedAt",
            "userId"
        ]
    );
    assert_eq!(item["last4"], expected_last4);

    for suffix in ["", "-wal", "-journal"] {
        let path = format!("{}{suffix}", s.db.display());
        if let Ok(bytes) = std::fs::read(&path) {
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains(&token), "plaintext token stored in {path}");
        }
    }
    let src = include_str!("user_tokens.rs");
    let auth = src
        .split("pub(crate) fn authenticate")
        .nth(1)
        .unwrap()
        .split("// Helpers")
        .next()
        .unwrap();
    assert!(auth.contains("ct_eq"));
}

#[tokio::test]
async fn self_token_plaintext_does_not_appear_in_logs() {
    const CHILD: &str = "ROBROZ_SELF_TOKEN_LOG_TEST_FILE";
    if let Some(file) = std::env::var_os(CHILD) {
        let s = Server::start("self-log-child", Some(ENV)).await;
        let (_, bt, _) = member(&s, "User B").await;
        let (token, id, _) = mine(&s, Some(&bt), json!({"label": "logged"})).await;
        let (_, other_id, _) = mine(&s, Some(&token), json!({})).await;
        s.call("GET", "/api/me/tokens", Some(&token), None).await;
        s.call("GET", "/api/me", Some(&token), None).await;
        del(&s, "does-not-exist", Some(&token)).await;
        del(&s, &id, Some(&token)).await;
        s.call("GET", "/api/me", Some(&token), None).await;
        let second: String = s
            .conn()
            .query_row(
                "SELECT token_hash FROM user_tokens WHERE id = ?1",
                [&other_id],
                |r| r.get(0),
            )
            .unwrap();
        eprintln!("self-token log capture marker");
        std::fs::write(
            file,
            serde_json::to_vec(&json!([token, second, bt])).unwrap(),
        )
        .unwrap();
        return;
    }

    let dir = TempDir::new("self-log");
    let file = dir.0.join("secrets.json");
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "wave6_tests::self_tests::self_token_plaintext_does_not_appear_in_logs",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(CHILD, &file)
        .output()
        .unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        out.status.success(),
        "child test failed:\n{stdout}\n{stderr}"
    );
    assert!(stderr.contains("self-token log capture marker"));
    let secrets: Vec<String> = serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
    for secret in secrets {
        assert!(
            !stdout.contains(&secret),
            "token material written to stdout"
        );
        assert!(
            !stderr.contains(&secret),
            "token material written to stderr"
        );
    }
}

#[tokio::test]
async fn unauthenticated_self_token_requests_are_401_before_other_errors() {
    for kind in ["missing", "invalid", "revoked", "expired"] {
        // A fresh server per case keeps failed attempts under the rate limit.
        let s = Server::start("self-401", Some(ENV)).await;
        let b = admin_creates_user(&s, "User B", None).await;
        let c = admin_creates_user(&s, "User C", None).await;
        let (_, cid) = issue(&s, &c, json!({})).await;
        let (bt, bid) = issue(&s, &b, json!({})).await;
        for _ in 1..20 {
            issue(&s, &b, json!({})).await;
        }
        let bearer: Option<String> = match kind {
            "missing" => None,
            "invalid" => Some("rbzu_invalid-token".to_string()),
            "revoked" => {
                assert_eq!(del(&s, &bid, Some(ENV)).await.0, StatusCode::NO_CONTENT);
                Some(bt)
            }
            "expired" => {
                expire(&s, &bid);
                Some(bt)
            }
            _ => unreachable!(),
        };
        let before = count(&s);
        for (m, p, body) in [
            ("GET", "/api/me/tokens".to_string(), None),
            (
                "POST",
                "/api/me/tokens".to_string(),
                Some(json!({"expiresAt": "bad"})),
            ),
            ("POST", "/api/me/tokens".to_string(), Some(json!({}))),
            ("DELETE", format!("/api/tokens/{cid}"), None),
            ("DELETE", format!("/api/tokens/{bid}"), None),
            ("DELETE", "/api/tokens/does-not-exist".to_string(), None),
        ] {
            let (st, v, raw) = s.call(m, &p, bearer.as_deref(), body).await;
            assert_eq!(st, StatusCode::UNAUTHORIZED, "{kind}: {m} {p}: {raw}");
            assert_eq!(v["code"], "token_rejected", "{kind}: {m} {p}");
        }
        assert_eq!(count(&s), before);
        assert_eq!(active(&s, &c), 1);
    }
}

#[tokio::test]
async fn env_admin_self_tokens_map_to_bootstrap_admin_or_403_if_missing() {
    let s = Server::start("self-env", Some(ENV)).await;
    let (_, bt, _) = member(&s, "User B").await;
    mine(&s, Some(&bt), json!({})).await;
    check_bootstrap(&s, Some(ENV)).await;
}

#[tokio::test]
async fn open_loopback_self_tokens_map_to_bootstrap_admin_or_403_if_missing() {
    let s = Server::start("self-open", Some(ENV)).await;
    let (_, bt, _) = member(&s, "User B").await;
    mine(&s, Some(&bt), json!({})).await;
    let open = second_server(&s, None).await;
    for bearer in [None, Some(bt.as_str())] {
        let (st, me, _) = open.call("GET", "/api/me", bearer, None).await;
        assert_eq!(st, StatusCode::OK);
        assert_eq!(me["id"], "local-admin");
    }
    // A per-user token on open loopback is not honoured as that user.
    let (_, _, v) = mine(&open, Some(&bt), json!({})).await;
    assert_eq!(v["userId"], "local-admin");
    check_bootstrap(&open, Some(&bt)).await;
    let (st, _, _) = open.call("GET", "/api/me/tokens", None, None).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
}

async fn check_bootstrap(s: &Server, bearer: Option<&str>) {
    let (_, id, v) = mine(s, bearer, json!({"label": "root"})).await;
    assert_eq!(v["userId"], "local-admin");
    let (_, mine_id, _) = mine(s, bearer, json!({})).await;

    let (st, list, raw) = s.call("GET", "/api/me/tokens", bearer, None).await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    let listed = list["tokens"].as_array().unwrap();
    assert!(listed.iter().any(|t| t["id"] == id.as_str()));
    assert!(listed.iter().all(|t| t["userId"] == "local-admin"));

    assert_eq!(del(s, &mine_id, bearer).await.0, StatusCode::NO_CONTENT);

    // Take a member's token to revoke after the bootstrap record is gone.
    let (_, member_list, _) = s.call("GET", "/api/users", bearer, None).await;
    let member_id = member_list["users"]
        .as_array()
        .unwrap()
        .iter()
        .find(|u| u["name"] == "User B")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string();
    let member_tid: String = s
        .conn()
        .query_row(
            "SELECT id FROM user_tokens WHERE user_id = ?1 LIMIT 1",
            [&member_id],
            |r| r.get(0),
        )
        .unwrap();

    let conn = s.conn();
    conn.execute_batch("PRAGMA foreign_keys = OFF;").unwrap();
    conn.execute("DELETE FROM users WHERE id = 'local-admin'", [])
        .unwrap();

    let before = count(s);
    let (st, v, raw) = s.call("GET", "/api/me/tokens", bearer, None).await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{raw}");
    assert_eq!(v["code"], "not_token_owner");
    for body in [
        json!({}),
        json!({"expiresAt": "bad"}),
        json!({"userId": member_id}),
    ] {
        let (st, v, raw) = s.call("POST", "/api/me/tokens", bearer, Some(body)).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{raw}");
        assert_eq!(v["code"], "not_token_owner");
    }
    assert_eq!(count(s), before);

    // Revocation by the env admin or open loopback needs no user record.
    for tid in [&id, &member_tid] {
        let (st, _, raw) = del(s, tid, bearer).await;
        assert_eq!(st, StatusCode::NO_CONTENT, "{raw}");
        let revoked: Option<String> = conn
            .query_row(
                "SELECT revoked_at FROM user_tokens WHERE id = ?1",
                [tid],
                |r| r.get(0),
            )
            .unwrap();
        assert!(revoked.is_some());
    }
    let (st, v, _) = del(s, "does-not-exist", bearer).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(v["code"], "token_not_found");
}
