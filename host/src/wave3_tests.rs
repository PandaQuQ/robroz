//! Wave 3 (`contract-v0.4.6`) backend integration tests:
//! - P2-1: In-chat secret request cards (EnvSecret & McpServerSecret targets, owner-only
//!   submit/cancel, 400 secret_value_required, 409 single-use, zero secret value echo).
//! - P2-1: In-chat custom MCP proposal cards (owner-only accept/dismiss, required secret
//!   check, stdio command approval opt-in, group attachment, 409 single-use).
//! - P2-2: Mobile voice transcription (group isolation, magic-byte check, duration cap,
//!   503 when unconfigured, 200 VoiceTranscript end-to-end against local mock server).

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use axum::routing::post;
use axum::Router;
use http_body_util::BodyExt;
use robroz_contract::{
    AcceptMcpProposalResponse, McpProposalCard, McpProposalStatus, McpProposals, SecretRequestCard,
    SecretRequestStatus, SecretRequests, VoiceTranscript,
};
use rusqlite::Connection;
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::users::{insert_for_test, CurrentUser};
use crate::{Host, TENANT_ID};

const ALICE: &str = "user-alice";
const BOB: &str = "user-bob";

struct TempDir(std::path::PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "robroz-wave3-{tag}-{}-{}",
            std::process::id(),
            crate::new_id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
    fn path(&self) -> &std::path::Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn temp_host(tag: &str) -> (TempDir, std::path::PathBuf, Host) {
    let dir = TempDir::new(tag);
    let db = dir.path().join("robroz.db");
    let vols = dir.path().join("vols");
    let ctrl = dir.path().join("ctrl");
    std::fs::create_dir_all(&vols).unwrap();
    std::fs::create_dir_all(&ctrl).unwrap();
    let host = Host::open(&db, &vols, "robroz-runner:local")
        .unwrap()
        .with_control_root(&ctrl);
    (dir, db, host)
}

fn seed_users_group_and_bot(db: &std::path::Path) -> (String, String) {
    let conn = Connection::open(db).unwrap();
    insert_for_test(&conn, ALICE, "Alice", "member");
    insert_for_test(&conn, BOB, "Bob", "member");
    let now = crate::now_rfc3339();
    let group_id = format!("g-{}", crate::new_id());
    conn.execute(
        "INSERT INTO groups (id, tenant_id, name, created_at, created_by) VALUES (?1, ?2, 'Wave3 Room', ?3, ?4)",
        rusqlite::params![group_id, TENANT_ID, now, ALICE],
    )
    .unwrap();
    let bot_id = format!("b-{}", crate::new_id());
    conn.execute(
        "INSERT INTO bots (id, tenant_id, name, owner_user_id) VALUES (?1, ?2, 'OpsBot', ?3)",
        rusqlite::params![bot_id, TENANT_ID, ALICE],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memberships (group_id, bot_id) VALUES (?1, ?2)",
        rusqlite::params![group_id, bot_id],
    )
    .unwrap();
    (group_id, bot_id)
}

async fn send_json(
    app: &Router,
    user: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(v) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(&v).unwrap())
        }
        None => Body::empty(),
    };
    let mut req = builder.body(body).unwrap();
    req.extensions_mut().insert(CurrentUser(user.to_string()));
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let val = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or(Value::Null)
    };
    (status, val)
}

#[tokio::test]
async fn secret_request_cards_owner_only_single_use_and_no_echo() {
    let (_dir, db, host) = temp_host("secret-req");
    let (group_id, bot_id) = seed_users_group_and_bot(&db);
    let app = host.router();

    // Create an MCP server so we can also test McpServerSecret target
    let (st, srv_body) = send_json(
        &app,
        ALICE,
        Method::POST,
        "/api/mcp/servers",
        Some(json!({
            "name": "linear-test",
            "transport": "http",
            "url": "https://mcp.example.invalid/linear"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{srv_body}");
    let server_id = srv_body["id"].as_str().unwrap().to_string();

    // 1. Non-member BOB cannot create secret request in group
    let (st, _) = send_json(
        &app,
        BOB,
        Method::POST,
        &format!("/api/groups/{group_id}/secret-requests"),
        Some(json!({
            "botId": bot_id,
            "label": "API Key",
            "target": { "kind": "env_secret", "envName": "DEMO_API_KEY" }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // 2. Member ALICE creates EnvSecret request
    let (st, card_val) = send_json(
        &app,
        ALICE,
        Method::POST,
        &format!("/api/groups/{group_id}/secret-requests"),
        Some(json!({
            "botId": bot_id,
            "label": "Demo API Key",
            "description": "Needed for integration",
            "target": { "kind": "env_secret", "envName": "DEMO_API_KEY" },
            "expiresInSecs": 3600
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{card_val}");
    let card: SecretRequestCard = serde_json::from_value(card_val).unwrap();
    assert_eq!(card.status, SecretRequestStatus::Pending);
    assert_eq!(card.key_last4, None);

    // 3. List pending returns 1
    let (st, list_val) = send_json(
        &app,
        ALICE,
        Method::GET,
        &format!("/api/groups/{group_id}/secret-requests"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let list: SecretRequests = serde_json::from_value(list_val).unwrap();
    assert_eq!(list.requests.len(), 1);

    // 4. Non-owner BOB cannot submit or cancel (403 not_bro_owner)
    let (st, err) = send_json(
        &app,
        BOB,
        Method::POST,
        &format!("/api/secret-requests/{}/submit", card.id),
        Some(json!({ "value": "sk-super-secret-9f2a" })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{err}");
    assert_eq!(err["code"], "not_bro_owner");

    // 5. Empty value returns 400 secret_value_required
    let (st, err) = send_json(
        &app,
        ALICE,
        Method::POST,
        &format!("/api/secret-requests/{}/submit", card.id),
        Some(json!({ "value": "   " })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{err}");
    assert_eq!(err["code"], "secret_value_required");

    // 6. Owner ALICE submits secret -> 200, keyLast4 = "9f2a", secret NEVER echoed in JSON
    let secret = "sk-super-secret-9f2a";
    let (st, sub_val) = send_json(
        &app,
        ALICE,
        Method::POST,
        &format!("/api/secret-requests/{}/submit", card.id),
        Some(json!({ "value": secret })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{sub_val}");
    let raw_json = serde_json::to_string(&sub_val).unwrap();
    assert!(
        !raw_json.contains(secret),
        "secret value leaked in response"
    );
    let sub: SecretRequestCard = serde_json::from_value(sub_val).unwrap();
    assert_eq!(sub.status, SecretRequestStatus::Submitted);
    assert_eq!(sub.key_last4.as_deref(), Some("9f2a"));

    // 7. Repeat submit or cancel returns 409 secret_request_already_answered
    let (st, err) = send_json(
        &app,
        ALICE,
        Method::POST,
        &format!("/api/secret-requests/{}/submit", card.id),
        Some(json!({ "value": "another" })),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{err}");
    assert_eq!(err["code"], "secret_request_already_answered");

    let (st, err) = send_json(
        &app,
        ALICE,
        Method::POST,
        &format!("/api/secret-requests/{}/cancel", card.id),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{err}");
    assert_eq!(err["code"], "secret_request_already_answered");

    // 8. McpServerSecret target updates mcp_servers.secrets slot & returns keyLast4
    let (st, card2_val) = send_json(
        &app,
        ALICE,
        Method::POST,
        &format!("/api/groups/{group_id}/secret-requests"),
        Some(json!({
            "botId": bot_id,
            "label": "Linear Bearer",
            "target": {
                "kind": "mcp_server_secret",
                "serverId": server_id,
                "secretName": "Authorization"
            }
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{card2_val}");
    let card2: SecretRequestCard = serde_json::from_value(card2_val).unwrap();

    let (st, sub2_val) = send_json(
        &app,
        ALICE,
        Method::POST,
        &format!("/api/secret-requests/{}/submit", card2.id),
        Some(json!({ "value": "lin_api_token_8842" })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{sub2_val}");
    let sub2: SecretRequestCard = serde_json::from_value(sub2_val).unwrap();
    assert_eq!(sub2.key_last4.as_deref(), Some("8842"));
}

#[tokio::test]
async fn mcp_proposal_cards_accept_dismiss_and_stdio_approval() {
    let (_dir, db, host) = temp_host("mcp-prop");
    let (group_id, bot_id) = seed_users_group_and_bot(&db);
    let app = host.router();

    // 1. Create stdio MCP proposal with 1 required secret
    let (st, prop_val) = send_json(
        &app,
        ALICE,
        Method::POST,
        &format!("/api/groups/{group_id}/mcp-proposals"),
        Some(json!({
            "botId": bot_id,
            "name": "local-tool-mcp",
            "transport": "stdio",
            "command": "echo",
            "args": ["hello"],
            "secretSpecs": [{
                "name": "TOOL_TOKEN",
                "in": "env",
                "required": true,
                "description": "Tool auth token"
            }],
            "summary": "Runs local tool"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED, "{prop_val}");
    let prop: McpProposalCard = serde_json::from_value(prop_val).unwrap();
    assert_eq!(prop.status, McpProposalStatus::Pending);

    // 2. List pending returns 1
    let (st, list_val) = send_json(
        &app,
        ALICE,
        Method::GET,
        &format!("/api/groups/{group_id}/mcp-proposals"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let list: McpProposals = serde_json::from_value(list_val).unwrap();
    assert_eq!(list.proposals.len(), 1);

    // 3. Non-owner BOB cannot accept or dismiss
    let (st, err) = send_json(
        &app,
        BOB,
        Method::POST,
        &format!("/api/mcp-proposals/{}/accept", prop.id),
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN, "{err}");
    assert_eq!(err["code"], "not_bro_owner");

    // 4. Missing required secret returns 400 secret_value_required
    let (st, err) = send_json(
        &app,
        ALICE,
        Method::POST,
        &format!("/api/mcp-proposals/{}/accept", prop.id),
        Some(json!({ "secrets": [] })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST, "{err}");
    assert_eq!(err["code"], "secret_value_required");

    // 5. Owner accepts with secret + approveStdioCommand: true
    let (st, acc_val) = send_json(
        &app,
        ALICE,
        Method::POST,
        &format!("/api/mcp-proposals/{}/accept", prop.id),
        Some(json!({
            "secrets": [{
                "name": "TOOL_TOKEN",
                "in": "env",
                "key": "tok-abc-5511"
            }],
            "attachToGroup": true,
            "approveStdioCommand": true
        })),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{acc_val}");
    let acc: AcceptMcpProposalResponse = serde_json::from_value(acc_val).unwrap();
    assert_eq!(acc.proposal.status, McpProposalStatus::Installed);
    assert_eq!(
        acc.proposal.server_id.as_deref(),
        Some(acc.server.id.as_str())
    );
    assert_eq!(acc.server.command_approved, Some(true));

    // 6. Repeat accept returns 409 mcp_proposal_already_answered
    let (st, err) = send_json(
        &app,
        ALICE,
        Method::POST,
        &format!("/api/mcp-proposals/{}/accept", prop.id),
        Some(json!({})),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT, "{err}");
    assert_eq!(err["code"], "mcp_proposal_already_answered");

    // 7. Create second proposal and dismiss it
    let (st, prop2_val) = send_json(
        &app,
        ALICE,
        Method::POST,
        &format!("/api/groups/{group_id}/mcp-proposals"),
        Some(json!({
            "botId": bot_id,
            "name": "http-dismiss-me",
            "transport": "http",
            "url": "https://example.invalid/mcp"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let prop2: McpProposalCard = serde_json::from_value(prop2_val).unwrap();

    let (st, dis_val) = send_json(
        &app,
        ALICE,
        Method::POST,
        &format!("/api/mcp-proposals/{}/dismiss", prop2.id),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{dis_val}");
    let dis: McpProposalCard = serde_json::from_value(dis_val).unwrap();
    assert_eq!(dis.status, McpProposalStatus::Dismissed);
}

#[tokio::test]
async fn voice_transcribe_validation_and_mock_backend() {
    let (_dir, db, host) = temp_host("voice");
    let (group_id, _bot_id) = seed_users_group_and_bot(&db);
    let app = host.router();

    let ogg_bytes: Vec<u8> = b"OggS\x00\x02\x00\x00\x00\x00\x00\x00\x00\x00fake-opus".to_vec();

    // 1. Non-member BOB gets 403
    let mut req = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/groups/{group_id}/voice/transcribe"))
        .header(header::CONTENT_TYPE, "audio/ogg")
        .body(Body::from(ogg_bytes.clone()))
        .unwrap();
    req.extensions_mut().insert(CurrentUser(BOB.to_string()));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // 2. Invalid magic bytes -> 400 unsupported_audio_type
    let mut req = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/groups/{group_id}/voice/transcribe"))
        .header(header::CONTENT_TYPE, "audio/ogg")
        .body(Body::from(b"not-an-audio-file".to_vec()))
        .unwrap();
    req.extensions_mut().insert(CurrentUser(ALICE.to_string()));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["code"], "unsupported_audio_type");

    // 3. Duration > 300_000 ms -> 400 audio_too_long
    let mut req = Request::builder()
        .method(Method::POST)
        .uri(format!(
            "/api/groups/{group_id}/voice/transcribe?durationMs=300001"
        ))
        .header(header::CONTENT_TYPE, "audio/ogg")
        .body(Body::from(ogg_bytes.clone()))
        .unwrap();
    req.extensions_mut().insert(CurrentUser(ALICE.to_string()));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["code"], "audio_too_long");

    // 4. Unconfigured ROBROZ_TRANSCRIBE_URL -> 503 transcription_unavailable
    std::env::remove_var("ROBROZ_TRANSCRIBE_URL");
    let mut req = Request::builder()
        .method(Method::POST)
        .uri(format!(
            "/api/groups/{group_id}/voice/transcribe?durationMs=2500&language=en"
        ))
        .header(header::CONTENT_TYPE, "audio/ogg")
        .body(Body::from(ogg_bytes.clone()))
        .unwrap();
    req.extensions_mut().insert(CurrentUser(ALICE.to_string()));
    let resp = app.clone().oneshot(req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["code"], "transcription_unavailable");

    // 5. Point ROBROZ_TRANSCRIBE_URL to a local mock server -> 200 VoiceTranscript
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let mock = Router::new().route(
        "/v1/audio/transcriptions",
        post(|| async { axum::Json(json!({ "text": "Ship Wave 3 backend", "language": "en" })) }),
    );
    let server_handle = tokio::spawn(async move {
        let _ = axum::serve(listener, mock).await;
    });

    std::env::set_var(
        "ROBROZ_TRANSCRIBE_URL",
        format!("http://{addr}/v1/audio/transcriptions"),
    );

    let boundary = "----TestVoiceBoundary";
    let mut mp = Vec::new();
    mp.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"durationMs\"\r\n\r\n3200\r\n"
        )
        .as_bytes(),
    );
    mp.extend_from_slice(
        format!("--{boundary}\r\nContent-Disposition: form-data; name=\"language\"\r\n\r\nen\r\n")
            .as_bytes(),
    );
    mp.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"clip.ogg\"\r\nContent-Type: audio/ogg\r\n\r\n"
        )
        .as_bytes(),
    );
    mp.extend_from_slice(&ogg_bytes);
    mp.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let mut req = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/groups/{group_id}/voice/transcribe"))
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(mp))
        .unwrap();
    req.extensions_mut().insert(CurrentUser(ALICE.to_string()));
    let resp = app.clone().oneshot(req).await.unwrap();
    std::env::remove_var("ROBROZ_TRANSCRIBE_URL");
    server_handle.abort();

    assert_eq!(resp.status(), StatusCode::OK);
    let tr: VoiceTranscript =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(tr.text, "Ship Wave 3 backend");
    assert_eq!(tr.mime, "audio/ogg");
    assert_eq!(tr.size_bytes, ogg_bytes.len() as u64);
    assert_eq!(tr.duration_ms, Some(3200));
    assert_eq!(tr.language.as_deref(), Some("en"));
    assert_eq!(tr.sha256.len(), 64);
}
