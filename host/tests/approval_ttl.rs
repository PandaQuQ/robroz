//! `ROBROZ_APPROVAL_TTL_SECS` sets how long an approval card stays open.
//! Its own test binary, so setting the variable cannot race the unit tests,
//! which expect the 24-hour default.

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use chrono::{DateTime, Duration, Utc};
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

fn at(card: &Value, field: &str) -> DateTime<Utc> {
    DateTime::parse_from_rfc3339(card[field].as_str().unwrap())
        .unwrap()
        .with_timezone(&Utc)
}

#[tokio::test]
async fn the_ttl_env_var_sets_when_a_card_expires() {
    // The only test in this binary, so nothing else reads the variable.
    std::env::set_var("ROBROZ_APPROVAL_TTL_SECS", "60");
    let dir = std::env::temp_dir().join(format!("robroz-ttl-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let host = robroz_host::Host::open(
        &dir.join("robroz.db"),
        dir.join("groups"),
        "robroz-runner:local",
    )
    .unwrap()
    .with_control_root(dir.join("control"));
    let app = host.router();

    let (status, bro) = call(&app, "POST", "/api/bros", Some(json!({ "name": "ada" }))).await;
    assert_eq!(status, StatusCode::CREATED, "{bro}");
    let bot = bro["id"].as_str().unwrap();
    let (status, group) = call(
        &app,
        "POST",
        "/api/groups",
        Some(json!({ "name": "作战组" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{group}");
    let group = group["id"].as_str().unwrap();
    let (status, body) = call(
        &app,
        "POST",
        &format!("/api/groups/{group}/members"),
        Some(json!({ "botId": bot, "name": "ada" })),
    )
    .await;
    assert!(status.is_success(), "{body}");
    let (status, card) = call(
        &app,
        "POST",
        &format!("/api/groups/{group}/approvals"),
        Some(json!({ "botId": bot, "action": "delete", "summary": "删掉旧的构建产物" })),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "{card}");
    let id = card["id"].as_str().unwrap();
    assert_eq!(
        at(&card, "expiresAt") - at(&card, "createdAt"),
        Duration::seconds(60),
        "{card}"
    );

    host.review_once(at(&card, "createdAt") + Duration::seconds(30))
        .unwrap();
    let (_, open) = call(&app, "GET", &format!("/api/approvals/{id}"), None).await;
    assert_eq!(open["status"], "pending", "{open}");

    host.review_once(at(&card, "createdAt") + Duration::seconds(61))
        .unwrap();
    let (_, card) = call(&app, "GET", &format!("/api/approvals/{id}"), None).await;
    assert_eq!(card["decision"], "denied", "{card}");
    assert_eq!(card["status"], "expired");
    assert_eq!(card["expireCause"], "timeout");
    assert_eq!(card["expiredAt"], card["answeredAt"]);
}
