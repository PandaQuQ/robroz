//! End-to-end tests for `#229`:
//! - `GET  /api/groups/{id}/bros/{botId}/context`
//! - `POST /api/groups/{id}/bros/{botId}/compact`

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use tower::ServiceExt;

async fn call(app: &Router, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
    let mut req = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let resp = app.clone().oneshot(req.body(body).unwrap()).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, value)
}

fn new_host(name: &str) -> robroz_host::Host {
    let dir = std::env::temp_dir().join(format!(
        "robroz-ctx-{name}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    robroz_host::Host::open(
        &dir.join("robroz.db"),
        dir.join("groups"),
        "robroz-runner:local",
    )
    .unwrap()
    .with_control_root(dir.join("control"))
}

async fn setup_group_with_bro(app: &Router) -> (String, String) {
    let (s, bro) = call(app, "POST", "/api/bros", Some(json!({ "name": "ada" }))).await;
    assert_eq!(s, StatusCode::CREATED, "{bro}");
    let bot_id = bro["id"].as_str().unwrap().to_string();

    let (s, group) = call(app, "POST", "/api/groups", Some(json!({ "name": "ops" }))).await;
    assert_eq!(s, StatusCode::CREATED, "{group}");
    let group_id = group["id"].as_str().unwrap().to_string();

    let (s, m) = call(
        app,
        "POST",
        &format!("/api/groups/{group_id}/members"),
        Some(json!({ "botId": bot_id, "name": "ada" })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{m}");
    (group_id, bot_id)
}

#[tokio::test]
async fn context_and_compact_not_found_errors() {
    let host = new_host("404");
    let app = host.router();
    let (group_id, _) = setup_group_with_bro(&app).await;

    let (s, body) = call(
        &app,
        "GET",
        "/api/groups/missing-g/bros/missing-b/context",
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "group_not_found");

    let (s, body) = call(
        &app,
        "GET",
        &format!("/api/groups/{group_id}/bros/not-a-member/context"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "bot_not_in_group");

    let (s, body) = call(
        &app,
        "POST",
        &format!("/api/groups/{group_id}/bros/not-a-member/compact"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "bot_not_in_group");
}

#[tokio::test]
async fn context_lists_slices_without_leaking_content_and_compact_shrinks_history() {
    let host = new_host("happy");
    let app = host.router();
    let (group_id, bot_id) = setup_group_with_bro(&app).await;

    // Seed a memory and an enabled skill for this bro.
    let secret_memory_text = "SECRET_MEMORY_PHRASE_SHOULD_NOT_APPEAR";
    let (s, m) = call(
        &app,
        "POST",
        "/api/memories",
        Some(json!({
            "kind": "project",
            "scope": format!("bot:{bot_id}"),
            "text": secret_memory_text
        })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{m}");

    let secret_skill_text = "SECRET_SKILL_INSTRUCTION_SHOULD_NOT_APPEAR";
    let (s, sk) = call(
        &app,
        "POST",
        "/api/skills",
        Some(json!({
            "slug": "deploy-check",
            "title": "Deploy Check",
            "scope": format!("bot:{bot_id}"),
            "instruction": secret_skill_text
        })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{sk}");

    let (s, en) = call(
        &app,
        "PUT",
        &format!("/api/groups/{group_id}/skills/deploy-check"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::NO_CONTENT, "{en}");

    // Empty history -> compact returns skipped: "empty".
    let (s, res) = call(
        &app,
        "POST",
        &format!("/api/groups/{group_id}/bros/{bot_id}/compact"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{res}");
    assert_eq!(res["compacted"], false);
    assert_eq!(res["skipped"], "empty");
    assert_eq!(res["tokensBefore"], res["tokensAfter"]);
    assert!(res.get("compactedAt").is_none());

    // Add substantial group message history.
    for i in 0..12 {
        let body = format!(
            "Turn #{i}: reviewing deployment pipeline, container limits, retry policy, and error handling details for release v0.3 so the history grows large enough to compact."
        );
        let (s, msg) = call(
            &app,
            "POST",
            &format!("/api/groups/{group_id}/messages"),
            Some(json!({ "kind": "text", "body": body })),
        )
        .await;
        assert_eq!(s, StatusCode::CREATED, "{msg}");
    }

    // Inspect /context before compact.
    let (s, report_before) = call(
        &app,
        "GET",
        &format!("/api/groups/{group_id}/bros/{bot_id}/context"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{report_before}");
    let report_str = report_before.to_string();
    assert!(!report_str.contains(secret_memory_text));
    assert!(!report_str.contains(secret_skill_text));
    assert_eq!(report_before["estimated"], true);

    let parts = report_before["parts"].as_array().unwrap();
    let sum: u64 = parts.iter().map(|p| p["tokens"].as_u64().unwrap()).sum();
    assert_eq!(report_before["usedTokens"].as_u64().unwrap(), sum);
    assert!(parts.iter().any(|p| p["kind"] == "system"));
    assert!(parts.iter().any(|p| p["kind"] == "memory"));
    assert!(parts
        .iter()
        .any(|p| p["kind"] == "skill" && p["label"] == "deploy-check"));
    assert!(parts.iter().any(|p| p["kind"] == "history"));
    assert!(!parts.iter().any(|p| p["kind"] == "summary"));

    // Count events before compact so we verify compact creates no message/task/card.
    let (s, events_before) =
        call(&app, "GET", &format!("/api/groups/{group_id}/events"), None).await;
    assert_eq!(s, StatusCode::OK);
    let event_count_before = events_before["events"].as_array().unwrap().len();

    // Compact now.
    let (s, compact) = call(
        &app,
        "POST",
        &format!("/api/groups/{group_id}/bros/{bot_id}/compact"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{compact}");
    assert_eq!(compact["compacted"], true);
    assert!(compact["tokensAfter"].as_u64().unwrap() < compact["tokensBefore"].as_u64().unwrap());
    assert!(compact.get("skipped").is_none());
    assert!(compact["compactedAt"].as_str().is_some());

    // No new events created by compact.
    let (s, events_after) =
        call(&app, "GET", &format!("/api/groups/{group_id}/events"), None).await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        events_after["events"].as_array().unwrap().len(),
        event_count_before
    );

    // Inspect /context after compact: summary replaces history, usedTokens matches tokensAfter.
    let (s, report_after) = call(
        &app,
        "GET",
        &format!("/api/groups/{group_id}/bros/{bot_id}/context"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{report_after}");
    assert_eq!(report_after["usedTokens"], compact["tokensAfter"]);
    let parts_after = report_after["parts"].as_array().unwrap();
    assert!(parts_after.iter().any(|p| p["kind"] == "summary"));
    assert!(!parts_after.iter().any(|p| p["kind"] == "history"));

    // Immediate second compact -> skipped: "already_compact".
    let (s, compact2) = call(
        &app,
        "POST",
        &format!("/api/groups/{group_id}/bros/{bot_id}/compact"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{compact2}");
    assert_eq!(compact2["compacted"], false);
    assert_eq!(compact2["skipped"], "already_compact");
}

#[tokio::test]
async fn compact_returns_409_bro_busy_when_bro_has_queued_task() {
    let host = new_host("busy");
    let app = host.router();
    let (group_id, bot_id) = setup_group_with_bro(&app).await;

    // Create a queued task assigned to this bro in the group.
    let (s, task) = call(
        &app,
        "POST",
        &format!("/api/groups/{group_id}/tasks"),
        Some(json!({ "assigneeBotId": bot_id, "prompt": "do something" })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{task}");

    let (s, body) = call(
        &app,
        "POST",
        &format!("/api/groups/{group_id}/bros/{bot_id}/compact"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::CONFLICT, "{body}");
    assert_eq!(body["code"], "bro_busy");
}
