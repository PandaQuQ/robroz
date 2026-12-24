//! Integration tests for `#231`:
//! - `GET /api/tasks/{id}/steps`
//! - `POST /api/tasks/{id}/skill`
//! - Persisting `sourceTaskId` and `steps` on saved skills while keeping manual skills unchanged
//! - Recording tool calls (`web_fetch`, `web_search`, MCP) with secret redaction

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use robroz_contract::v03::{RecordedStepKind, TaskSteps};
use robroz_contract::Skill;
use robroz_host::recorded_steps::{record, NewStep};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::PathBuf;
use tower::ServiceExt;

async fn call_json(
    app: &Router,
    method: &str,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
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
    let bytes = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, value)
}

fn temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "robroz-steps-{label}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

#[tokio::test]
async fn get_steps_and_save_skill_round_trip() {
    let root = temp_dir("roundtrip");
    let db_path = root.join("robroz.db");
    let host =
        robroz_host::Host::open(&db_path, root.join("volumes"), "robroz-runner:test").unwrap();
    let app = host.router();

    let (status, bro) = call_json(&app, "POST", "/api/bros", Some(json!({ "name": "Ada" }))).await;
    assert_eq!(status, StatusCode::CREATED);
    let bot_id = bro["id"].as_str().unwrap().to_string();

    let (status, group) =
        call_json(&app, "POST", "/api/groups", Some(json!({ "name": "Ops" }))).await;
    assert_eq!(status, StatusCode::CREATED);
    let group_id = group["id"].as_str().unwrap().to_string();

    let (status, _) = call_json(
        &app,
        "POST",
        &format!("/api/groups/{group_id}/members"),
        Some(json!({ "botId": bot_id, "name": "Ada" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, task) = call_json(
        &app,
        "POST",
        &format!("/api/groups/{group_id}/tasks"),
        Some(json!({ "assigneeBotId": bot_id, "prompt": "check dashboard" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let task_id = task["id"].as_str().unwrap().to_string();

    // Missing task -> 404 task_not_found
    let (status, err) = call_json(&app, "GET", "/api/tasks/missing/steps", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(err["code"], "task_not_found");

    // Task with no steps -> 200 empty, POST /skill -> 409 no_recorded_steps
    let (status, body) = call_json(&app, "GET", &format!("/api/tasks/{task_id}/steps"), None).await;
    assert_eq!(status, StatusCode::OK);
    let parsed: TaskSteps = serde_json::from_value(body).unwrap();
    assert_eq!(parsed.task_id, task_id);
    assert_eq!(parsed.bot_id, bot_id);
    assert!(parsed.steps.is_empty());
    assert!(!parsed.truncated);

    let (status, err) = call_json(
        &app,
        "POST",
        &format!("/api/tasks/{task_id}/skill"),
        Some(json!({ "slug": "empty-run", "title": "Empty" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(err["code"], "no_recorded_steps");

    // Record 3 steps: page_open (with secret query stripped), failed tool, successful MCP tool.
    {
        let conn = Connection::open(&db_path).unwrap();
        record(
            &conn,
            &task_id,
            &NewStep {
                kind: RecordedStepKind::PageOpen,
                title: "Open dashboard".into(),
                detail: Some("https://alice:pw@example.com/dash?page=2&token=secret123".into()),
                tool: None,
                ok: true,
                at: "2026-12-24T15:00:00.000Z".into(),
            },
        )
        .unwrap();
        record(
            &conn,
            &task_id,
            &NewStep {
                kind: RecordedStepKind::Tool,
                title: "Run flaky check".into(),
                detail: None,
                tool: Some("ops/check".into()),
                ok: false,
                at: "2026-12-24T15:00:02.000Z".into(),
            },
        )
        .unwrap();
        record(
            &conn,
            &task_id,
            &NewStep {
                kind: RecordedStepKind::Tool,
                title: "Export report".into(),
                detail: Some("format=csv API_KEY=topsecret".into()),
                tool: Some("reports/export".into()),
                ok: true,
                at: "2026-12-24T15:00:05.000Z".into(),
            },
        )
        .unwrap();
    }

    let (status, body) = call_json(&app, "GET", &format!("/api/tasks/{task_id}/steps"), None).await;
    assert_eq!(status, StatusCode::OK);
    let parsed: TaskSteps = serde_json::from_value(body).unwrap();
    assert_eq!(parsed.steps.len(), 3);
    assert_eq!(
        parsed.steps[0].detail.as_deref(),
        Some("https://example.com/dash?page=2")
    );
    assert!(!parsed.steps[2]
        .detail
        .as_deref()
        .unwrap()
        .contains("topsecret"));

    // Validation errors on POST /api/tasks/{id}/skill
    let (status, err) = call_json(
        &app,
        "POST",
        &format!("/api/tasks/{task_id}/skill"),
        Some(json!({ "slug": "BAD SLUG!", "title": "Bad" })),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(err["code"], "bad_slug");

    for bad_seqs in [json!([]), json!([99]), json!([1, 1])] {
        let (status, err) = call_json(
            &app,
            "POST",
            &format!("/api/tasks/{task_id}/skill"),
            Some(json!({ "slug": "check-bad", "title": "Bad", "seqs": bad_seqs })),
        )
        .await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(err["code"], "bad_step_selection");
    }

    // Save with default scope (bot:<botId>) and default seqs (all ok=true: seq 1 and 3)
    let (status, body) = call_json(
        &app,
        "POST",
        &format!("/api/tasks/{task_id}/skill"),
        Some(json!({
            "slug": "weekly-report",
            "title": "Weekly report",
            "note": "Run every Friday"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let saved: Skill = serde_json::from_value(body).unwrap();
    assert_eq!(saved.scope, format!("bot:{bot_id}"));
    assert_eq!(saved.source_task_id.as_deref(), Some(task_id.as_str()));
    let saved_steps = saved.steps.as_ref().expect("steps populated");
    assert_eq!(saved_steps.len(), 2);
    assert_eq!(saved_steps[0].seq, 1);
    assert_eq!(saved_steps[1].seq, 3);
    assert!(saved
        .instruction
        .starts_with("Run every Friday\n1. Open dashboard:"));
    assert!(saved.instruction.contains("2. Export report:"));

    // Duplicate slug -> 409 slug_taken
    let (status, err) = call_json(
        &app,
        "POST",
        &format!("/api/tasks/{task_id}/skill"),
        Some(json!({ "slug": "weekly-report", "title": "Duplicate" })),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(err["code"], "slug_taken");

    // Explicit seqs + user scope
    let (status, body) = call_json(
        &app,
        "POST",
        &format!("/api/tasks/{task_id}/skill"),
        Some(json!({
            "slug": "open-only",
            "title": "Open only",
            "scope": "user",
            "seqs": [1]
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let picked: Skill = serde_json::from_value(body).unwrap();
    assert_eq!(picked.scope, "user");
    assert_eq!(picked.steps.as_ref().unwrap().len(), 1);
    assert_eq!(picked.steps.as_ref().unwrap()[0].seq, 1);

    // GET /api/skills returns sourceTaskId & steps for saved skills, omits them for manual skills
    let (status, _) = call_json(
        &app,
        "POST",
        "/api/skills",
        Some(json!({
            "scope": "user",
            "slug": "manual-skill",
            "title": "Manual",
            "instruction": "Just do it"
        })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let (status, list) = call_json(&app, "GET", "/api/skills", None).await;
    assert_eq!(status, StatusCode::OK);
    let skills = list["skills"].as_array().unwrap();
    let manual = skills.iter().find(|s| s["slug"] == "manual-skill").unwrap();
    assert!(manual.get("sourceTaskId").is_none());
    assert!(manual.get("steps").is_none());
    let from_steps = skills
        .iter()
        .find(|s| s["slug"] == "weekly-report")
        .unwrap();
    assert_eq!(from_steps["sourceTaskId"], task_id);
    assert_eq!(from_steps["steps"].as_array().unwrap().len(), 2);

    let _ = std::fs::remove_dir_all(&root);
}
