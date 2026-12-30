//! Wave 6 item 1 (contract-v0.4.9) host tests: users and per-user tokens.
//!
//! Covers every host test listed in the "Required tests" section of the
//! contract PR, over real HTTP (a TCP listener on loopback), with the env
//! token set unless a test says otherwise.

use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use http_body_util::BodyExt;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use tower::ServiceExt;

use crate::auth::ApiToken;
use crate::users::CurrentUser;
use crate::{Host, TENANT_ID};

/// Test-only fake env token.
const ENV: &str = "wave6-test-env-token-0001";

struct TempDir(std::path::PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "robroz-wave6-{tag}-{}-{}",
            std::process::id(),
            crate::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn open_host(dir: &TempDir, db: &std::path::Path, token: Option<&str>) -> Host {
    let vols = dir.0.join("vols");
    let ctrl = dir.0.join("ctrl");
    std::fs::create_dir_all(&vols).unwrap();
    std::fs::create_dir_all(&ctrl).unwrap();
    Host::open(db, &vols, "robroz-runner:local")
        .unwrap()
        .with_control_root(&ctrl)
        .with_token(token.map(|t| ApiToken::parse(t).unwrap().unwrap()))
}

/// A host served over TCP on loopback.
struct Server {
    _dir: TempDir,
    db: std::path::PathBuf,
    base: String,
}

mod reqwest_lite {
    //! Minimal HTTP/1.1 client over tokio TCP, so tests exercise the real listener.
    use serde_json::Value;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    pub struct Client;

    pub struct Resp {
        pub status: u16,
        pub body: String,
    }

    impl Client {
        pub async fn send(
            base: &str,
            method: &str,
            path: &str,
            bearer: Option<&str>,
            body: Option<&Value>,
        ) -> Resp {
            let addr = base.trim_start_matches("http://");
            let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
            let payload = body
                .map(|b| serde_json::to_string(b).unwrap())
                .unwrap_or_default();
            let mut req =
                format!("{method} {path} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n");
            if let Some(b) = bearer {
                req.push_str(&format!("Authorization: Bearer {b}\r\n"));
            }
            if body.is_some() {
                req.push_str("Content-Type: application/json\r\n");
            }
            req.push_str(&format!(
                "Content-Length: {}\r\n\r\n{payload}",
                payload.len()
            ));
            stream.write_all(req.as_bytes()).await.unwrap();
            let mut raw = Vec::new();
            stream.read_to_end(&mut raw).await.unwrap();
            let text = String::from_utf8_lossy(&raw).into_owned();
            let (head, rest) = text.split_once("\r\n\r\n").unwrap();
            let status: u16 = head.split_whitespace().nth(1).unwrap().parse().unwrap();
            let body = if head
                .to_ascii_lowercase()
                .contains("transfer-encoding: chunked")
            {
                Self::dechunk(rest)
            } else {
                rest.to_string()
            };
            Resp { status, body }
        }

        fn dechunk(mut s: &str) -> String {
            let mut out = String::new();
            while let Some((size, rest)) = s.split_once("\r\n") {
                let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
                if n == 0 {
                    break;
                }
                out.push_str(&rest[..n]);
                s = &rest[n + 2..];
            }
            out
        }
    }
}

impl Server {
    async fn start(tag: &str, token: Option<&str>) -> Self {
        let dir = TempDir::new(tag);
        let db = dir.0.join("robroz.db");
        let host = open_host(&dir, &db, token);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = host.router();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        Self {
            _dir: dir,
            db,
            base: format!("http://{addr}"),
        }
    }

    async fn call(
        &self,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<Value>,
    ) -> (StatusCode, Value, String) {
        let r = reqwest_lite::Client::send(&self.base, method, path, bearer, body.as_ref()).await;
        let v = if r.body.is_empty() {
            Value::Null
        } else {
            serde_json::from_str(&r.body).unwrap_or(Value::String(r.body.clone()))
        };
        (StatusCode::from_u16(r.status).unwrap(), v, r.body)
    }

    fn conn(&self) -> Connection {
        Connection::open(&self.db).unwrap()
    }
}

async fn admin_creates_user(s: &Server, name: &str, role: Option<&str>) -> String {
    let mut body = json!({ "name": name });
    if let Some(r) = role {
        body["role"] = json!(r);
    }
    let (st, v, raw) = s.call("POST", "/api/users", Some(ENV), Some(body)).await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    v["id"].as_str().unwrap().to_string()
}

async fn issue(s: &Server, user_id: &str, body: Value) -> (String, String) {
    let (st, v, raw) = s
        .call(
            "POST",
            &format!("/api/users/{user_id}/tokens"),
            Some(ENV),
            Some(body),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    (
        v["token"].as_str().unwrap().to_string(),
        v["id"].as_str().unwrap().to_string(),
    )
}

fn sha256_hex(s: &str) -> String {
    Sha256::digest(s.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

// ---------------------------------------------------------------------------
// Users
// ---------------------------------------------------------------------------

#[tokio::test]
async fn admin_creates_and_lists_users() {
    let s = Server::start("users", Some(ENV)).await;
    let (st, v, _) = s
        .call(
            "POST",
            "/api/users",
            Some(ENV),
            Some(json!({"name": "  Bee  "})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(v["name"], "Bee");
    assert_eq!(v["role"], "member");
    assert!(v["createdAt"].as_str().unwrap().ends_with('Z'));

    let (st, v, _) = s
        .call(
            "POST",
            "/api/users",
            Some(ENV),
            Some(json!({"name": "Ops", "role": "admin"})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(v["role"], "admin");

    let (st, v, _) = s.call("GET", "/api/users", Some(ENV), None).await;
    assert_eq!(st, StatusCode::OK);
    let users = v["users"].as_array().unwrap();
    assert_eq!(users[0]["id"], "local-admin");
    let names: Vec<&str> = users.iter().map(|u| u["name"].as_str().unwrap()).collect();
    assert!(names.contains(&"Bee") && names.contains(&"Ops"));
}

#[tokio::test]
async fn duplicate_user_name_is_409_and_validation_order_holds() {
    let s = Server::start("dup", Some(ENV)).await;
    admin_creates_user(&s, "Bee", None).await;
    let count = |s: &Server| -> i64 {
        s.conn()
            .query_row("SELECT COUNT(*) FROM users WHERE name = 'Bee'", [], |r| {
                r.get(0)
            })
            .unwrap()
    };

    let (st, v, _) = s
        .call(
            "POST",
            "/api/users",
            Some(ENV),
            Some(json!({"name": "  Bee "})),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["code"], "user_name_taken");
    assert_eq!(count(&s), 1);

    // Case-sensitive: a different case is a different name.
    let (st, _, _) = s
        .call(
            "POST",
            "/api/users",
            Some(ENV),
            Some(json!({"name": "bee"})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    // 401 before anything else.
    let (st, v, _) = s
        .call("POST", "/api/users", None, Some(json!({"name": "Bee"})))
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v["code"], "token_rejected");

    // 403 before 400 and 409.
    let b = admin_creates_user(&s, "Member B", None).await;
    let (bt, _) = issue(&s, &b, json!({})).await;
    let (st, v, _) = s
        .call(
            "POST",
            "/api/users",
            Some(&bt),
            Some(json!({"name": "Bee"})),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["code"], "not_admin");
    let (st, v, _) = s
        .call("POST", "/api/users", Some(&bt), Some(json!({"name": ""})))
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["code"], "not_admin");
    let (st, v, _) = s.call("GET", "/api/users", Some(&bt), None).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["code"], "not_admin");

    // 400 before 409.
    let (st, v, _) = s
        .call(
            "POST",
            "/api/users",
            Some(ENV),
            Some(json!({"name": "   "})),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["code"], "need_text");
    let long = "x".repeat(81);
    let (st, v, _) = s
        .call("POST", "/api/users", Some(ENV), Some(json!({"name": long})))
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["code"], "name_too_long");
    let (st, _, raw) = s
        .call(
            "POST",
            "/api/users",
            Some(ENV),
            Some(json!({"name": "Bee", "role": "root"})),
        )
        .await;
    assert!(
        st.is_client_error() && st != StatusCode::CONFLICT,
        "{st} {raw}"
    );

    // Bootstrap admin name is taken too.
    let (st, v, _) = s
        .call(
            "POST",
            "/api/users",
            Some(ENV),
            Some(json!({"name": "admin"})),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["code"], "user_name_taken");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_duplicate_user_creates_exactly_one() {
    let s = Arc::new(Server::start("dup-conc", Some(ENV)).await);
    let mut tasks = Vec::new();
    for _ in 0..8 {
        let s = s.clone();
        tasks.push(tokio::spawn(async move {
            s.call(
                "POST",
                "/api/users",
                Some(ENV),
                Some(json!({"name": "Race"})),
            )
            .await
            .0
        }));
    }
    let mut created = 0;
    let mut conflict = 0;
    for t in tasks {
        match t.await.unwrap() {
            StatusCode::CREATED => created += 1,
            StatusCode::CONFLICT => conflict += 1,
            other => panic!("unexpected {other}"),
        }
    }
    assert_eq!(created, 1);
    assert_eq!(conflict, 7);
    let n: i64 = s
        .conn()
        .query_row("SELECT COUNT(*) FROM users WHERE name = 'Race'", [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(n, 1);
}

// ---------------------------------------------------------------------------
// Tokens
// ---------------------------------------------------------------------------

#[tokio::test]
async fn plaintext_returned_once_only_hash_stored_list_shows_last4_only() {
    let s = Server::start("once", Some(ENV)).await;
    let b = admin_creates_user(&s, "Bee", None).await;
    let (st, v, raw) = s
        .call(
            "POST",
            &format!("/api/users/{b}/tokens"),
            Some(ENV),
            Some(json!({"label": " laptop "})),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    let token = v["token"].as_str().unwrap().to_string();
    assert!(token.starts_with("rbzu_"));
    // rbzu_ + base64url of 32 bytes = 5 + 43 chars.
    assert_eq!(token.len(), 48);
    assert_eq!(v["label"], "laptop");
    assert_eq!(v["userId"], b.as_str());
    assert_eq!(v["last4"], &token[token.len() - 4..]);
    assert!(v["lastUsedAt"].is_null() && v["revokedAt"].is_null() && v["expiresAt"].is_null());

    // Stored row: hash only.
    let (hash, l4): (String, String) = s
        .conn()
        .query_row(
            "SELECT token_hash, last4 FROM user_tokens WHERE id = ?1",
            [v["id"].as_str().unwrap()],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!(hash, sha256_hex(&token));
    assert_ne!(hash, token);
    assert_eq!(l4, &token[token.len() - 4..]);
    for suffix in ["", "-wal"] {
        let path = format!("{}{suffix}", s.db.display());
        if let Ok(bytes) = std::fs::read(&path) {
            let text = String::from_utf8_lossy(&bytes);
            assert!(!text.contains(&token), "plaintext token stored in {path}");
        }
    }

    // Use it, then list: no plaintext, no hash, exact key set.
    let (st, me, _) = s.call("GET", "/api/me", Some(&token), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(me["id"], b.as_str());
    let (st, list, raw) = s
        .call("GET", &format!("/api/users/{b}/tokens"), Some(ENV), None)
        .await;
    assert_eq!(st, StatusCode::OK);
    assert!(!raw.contains(&token));
    assert!(!raw.contains(&hash));
    let item = list["tokens"][0].as_object().unwrap();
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
    assert_eq!(item["last4"], &token[token.len() - 4..]);
    assert!(item["lastUsedAt"].is_string(), "lastUsedAt updated on use");

    // The comparison path uses subtle::ct_eq (source check).
    let src = include_str!("user_tokens.rs");
    assert!(src.contains("ct_eq"));
}

#[tokio::test]
async fn tokens_are_revocable_individually_and_immediately() {
    let s = Server::start("revoke", Some(ENV)).await;
    let b = admin_creates_user(&s, "Bee", None).await;
    let (t1, id1) = issue(&s, &b, json!({})).await;
    let (t2, _) = issue(&s, &b, json!({})).await;
    assert_ne!(t1, t2);
    assert_eq!(
        s.call("GET", "/api/me", Some(&t1), None).await.0,
        StatusCode::OK
    );

    let (st, _, _) = s
        .call("DELETE", &format!("/api/tokens/{id1}"), Some(ENV), None)
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (st, v, _) = s.call("GET", "/api/me", Some(&t1), None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v["code"], "token_rejected");
    assert_eq!(
        s.call("GET", "/api/me", Some(&t2), None).await.0,
        StatusCode::OK
    );

    // Repeat revoke is 204; unknown is 404.
    let (st, _, _) = s
        .call("DELETE", &format!("/api/tokens/{id1}"), Some(ENV), None)
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (st, v, _) = s.call("DELETE", "/api/tokens/nope", Some(ENV), None).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(v["code"], "token_not_found");

    // Revoked tokens stay listed with revokedAt.
    let (_, list, _) = s
        .call("GET", &format!("/api/users/{b}/tokens"), Some(ENV), None)
        .await;
    let revoked = list["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["id"] == id1.as_str())
        .unwrap();
    assert!(revoked["revokedAt"].is_string());
}

#[tokio::test]
async fn unauthenticated_is_401_and_member_is_403_on_admin_endpoints() {
    let s = Server::start("authz", Some(ENV)).await;
    let b = admin_creates_user(&s, "Bee", None).await;
    let (bt, _) = issue(&s, &b, json!({})).await;
    let c = admin_creates_user(&s, "Cee", None).await;
    let (_, cid) = issue(&s, &c, json!({})).await;

    for (m, p) in [
        ("GET", "/api/users".to_string()),
        ("POST", "/api/users".to_string()),
        ("GET", format!("/api/users/{b}/tokens")),
        ("POST", format!("/api/users/{b}/tokens")),
        ("DELETE", format!("/api/tokens/{cid}")),
    ] {
        for bearer in [None, Some("wrong-token-0123456789")] {
            let (st, v, _) = s.call(m, &p, bearer, Some(json!({"name": "Zed"}))).await;
            assert_eq!(st, StatusCode::UNAUTHORIZED, "{m} {p}");
            assert_eq!(v["code"], "token_rejected", "{m} {p}");
        }
        let (st, v, _) = s.call(m, &p, Some(&bt), Some(json!({"name": "Zed"}))).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{m} {p}");
        // Since contract-v0.4.10, revoking another user's token is not_token_owner.
        let expected = if m == "DELETE" {
            "not_token_owner"
        } else {
            "not_admin"
        };
        assert_eq!(v["code"], expected, "{m} {p}");
    }

    // Unknown user: 404 for admin, but 403 first for a member.
    let (st, v, _) = s
        .call(
            "POST",
            "/api/users/nobody/tokens",
            Some(ENV),
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(v["code"], "user_not_found");
    let (st, v, _) = s
        .call("GET", "/api/users/nobody/tokens", Some(ENV), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(v["code"], "user_not_found");
    let (st, v, _) = s
        .call(
            "POST",
            "/api/users/nobody/tokens",
            Some(&bt),
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["code"], "not_admin");

    // Unknown token: member gets 403 before 404.
    let (st, v, _) = s.call("DELETE", "/api/tokens/nope", Some(&bt), None).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["code"], "not_token_owner");

    // 404 before 400 on token creation.
    let (st, v, _) = s
        .call(
            "POST",
            "/api/users/nobody/tokens",
            Some(ENV),
            Some(json!({"expiresAt": "not a time"})),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(v["code"], "user_not_found");

    // Bad label / expiresAt: 400.
    let (st, _, _) = s
        .call(
            "POST",
            &format!("/api/users/{b}/tokens"),
            Some(ENV),
            Some(json!({"expiresAt": "2000-01-01T00:00:00Z"})),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    let (st, _, _) = s
        .call(
            "POST",
            &format!("/api/users/{b}/tokens"),
            Some(ENV),
            Some(json!({"label": "x".repeat(81)})),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn expired_token_is_401_and_future_expiry_works() {
    let s = Server::start("expiry", Some(ENV)).await;
    let b = admin_creates_user(&s, "Bee", None).await;
    let (t, id) = issue(&s, &b, json!({"expiresAt": "2099-01-01T00:00:00Z"})).await;
    assert_eq!(
        s.call("GET", "/api/me", Some(&t), None).await.0,
        StatusCode::OK
    );
    s.conn()
        .execute(
            "UPDATE user_tokens SET expires_at = '2000-01-01T00:00:00.000Z' WHERE id = ?1",
            [&id],
        )
        .unwrap();
    let (st, v, _) = s.call("GET", "/api/me", Some(&t), None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v["code"], "token_rejected");
}

// ---------------------------------------------------------------------------
// End to end as a second user
// ---------------------------------------------------------------------------

#[tokio::test]
async fn second_user_gets_not_group_creator_end_to_end() {
    let s = Server::start("e2e", Some(ENV)).await;
    // Admin creates a group.
    let (st, g, raw) = s
        .call(
            "POST",
            "/api/groups",
            Some(ENV),
            Some(json!({"name": "Room"})),
        )
        .await;
    assert!(st.is_success(), "{st} {raw}");
    let gid = g["id"].as_str().unwrap().to_string();

    // Admin creates user B and issues B a token.
    let b = admin_creates_user(&s, "Bee", None).await;
    let (bt, bid) = issue(&s, &b, json!({})).await;

    // B owns a bro in the group, so B has a part in it but is not its creator.
    let conn = s.conn();
    let bot = format!("b-{}", crate::new_id());
    conn.execute(
        "INSERT INTO bots (id, tenant_id, name, owner_user_id) VALUES (?1, ?2, 'BeeBot', ?3)",
        params![bot, TENANT_ID, b],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memberships (group_id, bot_id) VALUES (?1, ?2)",
        params![gid, bot],
    )
    .unwrap();
    drop(conn);

    let (st, me, _) = s.call("GET", "/api/me", Some(&bt), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(me["id"], b.as_str());
    assert_eq!(me["role"], "member");

    let (st, _, _) = s
        .call(
            "GET",
            &format!("/api/groups/{gid}/settings"),
            Some(&bt),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    let (st, v, raw) = s
        .call(
            "PATCH",
            &format!("/api/groups/{gid}/settings"),
            Some(&bt),
            Some(json!({"replyPolicy": "mention_only"})),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{raw}");
    assert_eq!(v["code"], "not_group_creator");

    // The admin env token can still change it.
    let (st, _, _) = s
        .call(
            "PATCH",
            &format!("/api/groups/{gid}/settings"),
            Some(ENV),
            Some(json!({"replyPolicy": "mention_only"})),
        )
        .await;
    assert_eq!(st, StatusCode::OK);

    // Outsider C: not a member.
    let c = admin_creates_user(&s, "Cee", None).await;
    let (ct, _) = issue(&s, &c, json!({})).await;
    let (st, v, _) = s
        .call(
            "GET",
            &format!("/api/groups/{gid}/settings"),
            Some(&ct),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["code"], "not_group_member");

    // Revoke B's token: next request is 401 immediately.
    let (st, _, _) = s
        .call("DELETE", &format!("/api/tokens/{bid}"), Some(ENV), None)
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (st, v, _) = s.call("GET", "/api/me", Some(&bt), None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v["code"], "token_rejected");
}

#[tokio::test]
async fn second_user_gets_not_bro_owner_end_to_end() {
    let s = Server::start("bro", Some(ENV)).await;
    let b = admin_creates_user(&s, "Bee", None).await;
    let (bt, _) = issue(&s, &b, json!({})).await;
    // A bro owned by the admin.
    let (st, bro, raw) = s
        .call(
            "POST",
            "/api/bros",
            Some(ENV),
            Some(json!({"name": "AdminBot"})),
        )
        .await;
    assert!(st.is_success(), "{st} {raw}");
    let bro_id = bro["id"].as_str().unwrap().to_string();
    let (st, v, raw) = s
        .call(
            "PATCH",
            &format!("/api/bros/{bro_id}"),
            Some(&bt),
            Some(json!({"name": "Renamed"})),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{raw}");
    assert_eq!(v["code"], "not_bro_owner");

    // B can create its own bro and rename it.
    let (st, mine, raw) = s
        .call(
            "POST",
            "/api/bros",
            Some(&bt),
            Some(json!({"name": "BeeBot"})),
        )
        .await;
    assert!(st.is_success(), "{st} {raw}");
    assert_eq!(mine["ownerUserId"], b.as_str());
}

// ---------------------------------------------------------------------------
// Existing behaviour unchanged
// ---------------------------------------------------------------------------

#[tokio::test]
async fn env_token_behaviour_unchanged() {
    let s = Server::start("env", Some(ENV)).await;
    let (st, me, _) = s.call("GET", "/api/me", Some(ENV), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(me["id"], "local-admin");
    let b = admin_creates_user(&s, "Bee", None).await;
    let _ = issue(&s, &b, json!({})).await;
    let (st, me, _) = s.call("GET", "/api/me", Some(ENV), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(me["id"], "local-admin");
    let (st, v, _) = s
        .call("GET", "/api/me", Some("wrong-token-0123456789"), None)
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v["code"], "token_rejected");
    let (st, v, _) = s.call("GET", "/api/me", None, None).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v["code"], "token_rejected");
}

#[tokio::test]
async fn open_loopback_ignores_per_user_tokens() {
    // Issue a token on a host with the env token set, sharing the database.
    let dir = TempDir::new("open");
    let db = dir.0.join("robroz.db");
    let with_env = open_host(&dir, &db, Some(ENV));
    let app = with_env.router();
    let req = Request::builder()
        .method(Method::POST)
        .uri("/api/users")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {ENV}"))
        .body(Body::from(r#"{"name":"Bee"}"#))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let v: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let b = v["id"].as_str().unwrap().to_string();
    let req = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/users/{b}/tokens"))
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {ENV}"))
        .body(Body::from("{}"))
        .unwrap();
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let v: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    let bt = v["token"].as_str().unwrap().to_string();
    drop(app);
    drop(with_env);

    // Reopen the same database without an env token: open loopback.
    let open = open_host(&dir, &db, None).router();
    for bearer in [None, Some(bt.as_str()), Some("garbage")] {
        let mut builder = Request::builder().method(Method::GET).uri("/api/me");
        if let Some(t) = bearer {
            builder = builder.header(header::AUTHORIZATION, format!("Bearer {t}"));
        }
        let resp = open
            .clone()
            .oneshot(builder.body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let v: Value =
            serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(v["id"], "local-admin", "bearer {bearer:?}");
    }
    // A request extension set in-process still wins, as before.
    let mut req = Request::builder()
        .uri("/api/me")
        .body(Body::empty())
        .unwrap();
    req.extensions_mut().insert(CurrentUser(b.clone()));
    let resp = open.clone().oneshot(req).await.unwrap();
    let v: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(v["id"], b.as_str());
    drop(open);

    // With the env token set again, the same per-user token is B.
    let again = open_host(&dir, &db, Some(ENV)).router();
    let req = Request::builder()
        .uri("/api/me")
        .header(header::AUTHORIZATION, format!("Bearer {bt}"))
        .body(Body::empty())
        .unwrap();
    let resp = again.oneshot(req).await.unwrap();
    let v: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(v["id"], b.as_str());
}

#[test]
fn base64url_matches_known_vectors() {
    use crate::user_tokens::base64url_nopad as enc;
    assert_eq!(enc(b""), "");
    assert_eq!(enc(b"f"), "Zg");
    assert_eq!(enc(b"fo"), "Zm8");
    assert_eq!(enc(b"foo"), "Zm9v");
    assert_eq!(enc(&[0xfb, 0xff]), "-_8");
}

// ---------------------------------------------------------------------------
// Unique user names
// ---------------------------------------------------------------------------

fn has_user_name_index(conn: &Connection) -> bool {
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_index_list('users')
             WHERE name = 'idx_users_name_unique' AND [unique] = 1",
            [],
            |r| r.get(0),
        )
        .unwrap();
    n == 1
}

#[test]
fn unique_user_name_migration_succeeds_on_clean_db() {
    let dir = TempDir::new("idx-clean");
    let db = dir.0.join("robroz.db");
    drop(open_host(&dir, &db, Some(ENV)));
    let conn = Connection::open(&db).unwrap();
    // A database from before the index existed.
    conn.execute_batch("DROP INDEX idx_users_name_unique;")
        .unwrap();
    crate::users::insert_for_test(&conn, "u-1", "Bee", "member");
    crate::users::insert_for_test(&conn, "u-2", "bee", "member");
    assert!(!has_user_name_index(&conn));
    drop(conn);

    drop(open_host(&dir, &db, Some(ENV)));
    let conn = Connection::open(&db).unwrap();
    assert!(has_user_name_index(&conn));
    let cols: Vec<String> = conn
        .prepare("SELECT name FROM pragma_index_info('idx_users_name_unique')")
        .unwrap()
        .query_map([], |r| r.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(cols, ["name"]);
    // Idempotent.
    crate::user_tokens::migrate(&conn).unwrap();
    assert!(has_user_name_index(&conn));
}

#[test]
fn unique_user_name_migration_fails_on_existing_duplicates() {
    let dir = TempDir::new("idx-dup");
    let db = dir.0.join("robroz.db");
    drop(open_host(&dir, &db, Some(ENV)));
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch("DROP INDEX idx_users_name_unique;")
        .unwrap();
    crate::users::insert_for_test(&conn, "u-dup-1", "Private Name", "member");
    crate::users::insert_for_test(&conn, "u-dup-2", "Private Name", "member");
    crate::users::insert_for_test(&conn, "u-ok", "Other", "member");
    drop(conn);

    let err = match Host::open(&db, dir.0.join("vols"), "robroz-runner:local") {
        Ok(_) => panic!("opening a database with duplicate user names must fail"),
        Err(err) => err.to_string(),
    };
    assert!(
        err.contains("2 existing users have duplicate names"),
        "{err}"
    );
    assert!(err.contains("u-dup-1") && err.contains("u-dup-2"), "{err}");
    assert!(!err.contains("u-ok"), "{err}");
    assert!(!err.contains("Private Name"), "{err}");

    let conn = Connection::open(&db).unwrap();
    assert!(!has_user_name_index(&conn));
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM users WHERE id IN ('u-dup-1', 'u-dup-2')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 2);

    // Once the duplicate is resolved, the migration succeeds.
    conn.execute("UPDATE users SET name = 'Renamed' WHERE id = 'u-dup-2'", [])
        .unwrap();
    drop(conn);
    drop(open_host(&dir, &db, Some(ENV)));
    assert!(has_user_name_index(&Connection::open(&db).unwrap()));
}

#[tokio::test]
async fn unique_user_name_constraint_on_insert_maps_to_409() {
    // Bypasses the pre-insert check, as a concurrent insert would.
    let conn = Connection::open_in_memory().unwrap();
    crate::init_schema(&conn).unwrap();
    crate::user_tokens::insert_user_for_test(&conn, "u-1", "Bee")
        .map_err(|r| r.status())
        .unwrap();
    crate::user_tokens::insert_user_for_test(&conn, "u-2", "bee")
        .map_err(|r| r.status())
        .unwrap();

    let resp = crate::user_tokens::insert_user_for_test(&conn, "u-3", "Bee").unwrap_err();
    assert_eq!(resp.status(), StatusCode::CONFLICT);
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let v: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(v["error"], robroz_contract::host_text::USER_NAME_TAKEN);
    assert_eq!(
        robroz_contract::error_codes::code_for_message(v["error"].as_str().unwrap()),
        Some("user_name_taken")
    );

    // A primary-key conflict is not a duplicate name.
    let resp = crate::user_tokens::insert_user_for_test(&conn, "u-1", "Different").unwrap_err();
    assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    let n: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM users WHERE id IN ('u-1', 'u-2', 'u-3')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(n, 2);
}

#[tokio::test]
async fn unique_user_name_collision_through_http_is_409() {
    let s = Server::start("idx-http", Some(ENV)).await;
    // Make the first insert look like a race: the database inserts a user
    // with the same name before the new row is written. Recursive inserts are
    // prevented by the trigger's WHEN clause.
    s.conn()
        .execute_batch(
            "CREATE TRIGGER test_race_user BEFORE INSERT ON users
             WHEN NEW.id <> 'race-existing'
               AND NOT EXISTS (SELECT 1 FROM users WHERE id = 'race-existing')
             BEGIN
                 INSERT INTO users (id, name, role, created_at)
                 VALUES ('race-existing', NEW.name, 'member', NEW.created_at);
             END;",
        )
        .unwrap();
    let (st, v, raw) = s
        .call(
            "POST",
            "/api/users",
            Some(ENV),
            Some(json!({"name": " Race "})),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT, "{raw}");
    assert_eq!(v["code"], "user_name_taken");
}

#[path = "wave6_self_tests.rs"]
mod self_tests;

#[path = "wave6_bro_contacts_tests.rs"]
mod bro_contacts;
#[path = "wave6_component_tests.rs"]
mod components_cards;
#[path = "wave6_delegation_tests.rs"]
mod delegation;
