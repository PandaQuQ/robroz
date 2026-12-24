//! End-to-end tests for `#230`:
//! - `GET /api/usage`
//! - `GET /api/usage/csv`
//! - Strict per-user isolation (even admin sees only their own usage).

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use robroz_contract::v03::USAGE_CSV_HEADER;
use robroz_host::usage::{record, RecordUsage};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::path::PathBuf;
use tower::ServiceExt;

async fn call_raw(
    app: &Router,
    method: &str,
    uri: &str,
    as_user: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
    let mut req = Request::builder().method(method).uri(uri);
    let body = match body {
        Some(b) => {
            req = req.header("content-type", "application/json");
            Body::from(b.to_string())
        }
        None => Body::empty(),
    };
    let mut built = req.body(body).unwrap();
    if let Some(uid) = as_user {
        built
            .extensions_mut()
            .insert(robroz_host::CurrentUser(uid.to_string()));
    }
    let resp = app.clone().oneshot(built).await.unwrap();
    let status = resp.status();
    let headers = resp.headers().clone();
    let bytes = resp
        .into_body()
        .collect()
        .await
        .unwrap()
        .to_bytes()
        .to_vec();
    (status, headers, bytes)
}

async fn call_json(
    app: &Router,
    method: &str,
    uri: &str,
    token: Option<&str>,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let (status, _, bytes) = call_raw(app, method, uri, token, body).await;
    let value = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap()
    };
    (status, value)
}

fn new_host(name: &str) -> (robroz_host::Host, PathBuf) {
    let dir = std::env::temp_dir().join(format!(
        "robroz-usage-{name}-{}-{}",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let db_path = dir.join("robroz.db");
    let host = robroz_host::Host::open(&db_path, dir.join("groups"), "robroz-runner:local")
        .unwrap()
        .with_control_root(dir.join("control"));
    (host, db_path)
}

#[tokio::test]
async fn usage_validation_errors() {
    let (host, _) = new_host("validation");
    let app = host.router();

    for uri in [
        "/api/usage?from=bad&to=2026-12-24",
        "/api/usage?from=2026-12-25&to=2026-12-24",
        "/api/usage?from=2025-01-01&to=2026-12-24",
        "/api/usage?from=2026-12-01&to=2026-12-24&bucket=year",
    ] {
        let (s, body) = call_json(&app, "GET", uri, None, None).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{uri} -> {body}");
        assert_eq!(body["code"], "bad_usage_range", "{uri} -> {body}");
    }

    for uri in [
        "/api/usage?from=2026-12-01&to=2026-12-24&groupBy=",
        "/api/usage?from=2026-12-01&to=2026-12-24&groupBy=user",
        "/api/usage?from=2026-12-01&to=2026-12-24&groupBy=bro,bro",
        "/api/usage/csv?from=2026-12-01&to=2026-12-24&groupBy=user",
    ] {
        let (s, body) = call_json(&app, "GET", uri, None, None).await;
        assert_eq!(s, StatusCode::BAD_REQUEST, "{uri} -> {body}");
        assert_eq!(body["code"], "bad_usage_group_by", "{uri} -> {body}");
    }
}

#[tokio::test]
async fn usage_aggregation_buckets_filters_and_csv_export() {
    let (host, db_path) = new_host("agg");
    let app = host.router();

    // Create a live bro so we test both live and deleted bro name resolution.
    let (s, bro) = call_json(
        &app,
        "POST",
        "/api/bros",
        None,
        Some(json!({ "name": "ada" })),
    )
    .await;
    assert_eq!(s, StatusCode::CREATED, "{bro}");
    let live_bot_id = bro["id"].as_str().unwrap().to_string();

    // Seed usage rows for local-admin (default unauthenticated user in dev mode).
    {
        let conn = Connection::open(&db_path).unwrap();
        record(
            &conn,
            &RecordUsage {
                user_id: "local-admin",
                bot_id: &live_bot_id,
                bot_name: "ada-old",
                model: "gpt-4o",
                input_tokens: 100,
                output_tokens: 50,
                estimated: false,
                created_at: Some("2026-12-23T10:00:00Z"), // Wed
            },
        )
        .unwrap();
        record(
            &conn,
            &RecordUsage {
                user_id: "local-admin",
                bot_id: &live_bot_id,
                bot_name: "ada-old",
                model: "gpt-4o",
                input_tokens: 200,
                output_tokens: 100,
                estimated: true,
                created_at: Some("2026-12-24T12:00:00Z"), // Thu (same week, Mon=2026-12-21)
            },
        )
        .unwrap();
        // Deleted bro with formula-like name to test CSV injection guard + deleted fallback.
        record(
            &conn,
            &RecordUsage {
                user_id: "local-admin",
                bot_id: "deleted-bot",
                bot_name: "=SUM(A1:A2)",
                model: "claude-sonnet-4-6",
                input_tokens: 300,
                output_tokens: 150,
                estimated: false,
                created_at: Some("2026-12-24T14:00:00Z"),
            },
        )
        .unwrap();
    }

    // Empty range -> 200 with empty rows.
    let (s, empty) = call_json(
        &app,
        "GET",
        "/api/usage?from=2026-11-01&to=2026-11-30",
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(empty["rows"].as_array().unwrap().len(), 0);
    assert_eq!(empty["totals"]["calls"], 0);

    // Week bucket with groupBy=bro,model.
    let (s, rep) = call_json(
        &app,
        "GET",
        "/api/usage?from=2026-12-01&to=2026-12-31&bucket=week&groupBy=bro,model",
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{rep}");
    assert_eq!(rep["bucket"], "week");
    let rows = rep["rows"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rep["totals"]["inputTokens"], 600);
    assert_eq!(rep["totals"]["outputTokens"], 300);
    assert_eq!(rep["totals"]["totalTokens"], 900);
    assert_eq!(rep["totals"]["calls"], 3);

    // Live bro row has resolved latest name "ada" and estimated=true (OR across calls).
    let live_row = rows.iter().find(|r| r["botId"] == live_bot_id).unwrap();
    assert_eq!(live_row["periodStart"], "2026-12-21");
    assert_eq!(live_row["botName"], "ada");
    assert_eq!(live_row["calls"], 2);
    assert_eq!(live_row["estimated"], true);

    // Deleted bro keeps stored name.
    let del_row = rows.iter().find(|r| r["botId"] == "deleted-bot").unwrap();
    assert_eq!(del_row["botName"], "=SUM(A1:A2)");
    assert_eq!(del_row["estimated"], false);

    // CSV export checks headers, filename, and formula-injection guard.
    let (s, headers, bytes) = call_raw(
        &app,
        "GET",
        "/api/usage/csv?from=2026-12-01&to=2026-12-31&bucket=week&groupBy=bro,model",
        None,
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_TYPE).unwrap(),
        "text/csv; charset=utf-8"
    );
    assert_eq!(
        headers.get(header::CONTENT_DISPOSITION).unwrap(),
        "attachment; filename=\"robroz-usage-2026-12-01-2026-12-31.csv\""
    );
    let csv = String::from_utf8(bytes).unwrap();
    let lines: Vec<&str> = csv.lines().collect();
    assert_eq!(lines[0], USAGE_CSV_HEADER);
    assert_eq!(lines.len(), 3);
    assert!(
        csv.contains("\"'=SUM(A1:A2)\""),
        "expected formula guard in CSV: {csv}"
    );
}

#[tokio::test]
async fn usage_is_strictly_isolated_per_user_even_for_admin() {
    let (host, db_path) = new_host("isolation");
    let app = host.router();
    let alice_id = "user-alice";

    // Seed member user + one usage row for admin and one for alice.
    {
        let conn = Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO users (id, name, role, created_at) VALUES (?1, 'alice', 'member', '2026-12-24T00:00:00Z')",
            [alice_id],
        )
        .unwrap();
        record(
            &conn,
            &RecordUsage {
                user_id: "local-admin",
                bot_id: "b-admin",
                bot_name: "admin-bot",
                model: "gpt-4o",
                input_tokens: 111,
                output_tokens: 22,
                estimated: false,
                created_at: Some("2026-12-24T09:00:00Z"),
            },
        )
        .unwrap();
        record(
            &conn,
            &RecordUsage {
                user_id: alice_id,
                bot_id: "b-alice",
                bot_name: "alice-bot",
                model: "claude-sonnet-4-6",
                input_tokens: 500,
                output_tokens: 250,
                estimated: false,
                created_at: Some("2026-12-24T10:00:00Z"),
            },
        )
        .unwrap();
    }

    // Admin queries (even trying to pass ?userId=user-alice) -> sees ONLY admin's row.
    let (s, admin_rep) = call_json(
        &app,
        "GET",
        &format!("/api/usage?from=2026-12-24&to=2026-12-24&groupBy=bro&userId={alice_id}"),
        Some("local-admin"),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{admin_rep}");
    assert_eq!(admin_rep["rows"].as_array().unwrap().len(), 1);
    assert_eq!(admin_rep["rows"][0]["botId"], "b-admin");
    assert_eq!(admin_rep["totals"]["totalTokens"], 133);

    // Alice queries JSON -> sees ONLY alice's row.
    let (s, alice_rep) = call_json(
        &app,
        "GET",
        "/api/usage?from=2026-12-24&to=2026-12-24&groupBy=bro",
        Some(alice_id),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK, "{alice_rep}");
    assert_eq!(alice_rep["rows"].as_array().unwrap().len(), 1);
    assert_eq!(alice_rep["rows"][0]["botId"], "b-alice");
    assert_eq!(alice_rep["totals"]["totalTokens"], 750);

    // Alice queries CSV -> contains alice-bot, NEVER admin-bot.
    let (s, _, bytes) = call_raw(
        &app,
        "GET",
        "/api/usage/csv?from=2026-12-24&to=2026-12-24&groupBy=bro",
        Some(alice_id),
        None,
    )
    .await;
    assert_eq!(s, StatusCode::OK);
    let csv = String::from_utf8(bytes).unwrap();
    assert!(csv.contains("alice-bot"));
    assert!(!csv.contains("admin-bot"));
}
