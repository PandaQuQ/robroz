//! Wave 2 (`contract-v0.4.5`) backend integration tests:
//! - P1-1: Single-level group topic threads (`Say.threadRootId`, main timeline isolation,
//!   `includeThreadReplies=true`, `GET /api/groups/{id}/threads`, `GET /api/groups/{id}/threads/{rootId}`
//!   pagination & access isolation).
//! - P1-2: Grouped image attachments (raw & multipart upload, magic-byte & size validation,
//!   SHA-256 & dimensions, `nosniff` group-isolated download, `Say.imageIds` with empty body,
//!   9-image limit, cross-group rejection, hydration on `Say` / `/events` / `/threads`).

use axum::body::Body;
use axum::http::{header, Method, Request, StatusCode};
use http_body_util::BodyExt;
use robroz_contract::{
    Event, Events, GroupThreads, ImageAttachment, Said, ThreadEvents,
    IMAGE_ATTACHMENTS_PER_MESSAGE_MAX, IMAGE_ATTACHMENT_MAX_BYTES,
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
            "robroz-wave2-{tag}-{}-{}",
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

fn seed_users_and_groups(db: &std::path::Path) -> (String, String, String) {
    let conn = Connection::open(db).unwrap();
    insert_for_test(&conn, ALICE, "Alice", "member");
    insert_for_test(&conn, BOB, "Bob", "member");

    let bot_id = "bot-ada".to_string();
    let group_a = "grp-a".to_string();
    let group_b = "grp-b".to_string();
    let now = crate::now_rfc3339();

    conn.execute(
        "INSERT INTO bots (id, tenant_id, name, owner_user_id)
         VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![bot_id, TENANT_ID, "Ada", ALICE],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO groups (id, tenant_id, name, created_at, created_by)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![group_a, TENANT_ID, "Group A", now, ALICE],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO groups (id, tenant_id, name, created_at, created_by)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![group_b, TENANT_ID, "Group B", now, BOB],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memberships (group_id, bot_id) VALUES (?1, ?2)",
        rusqlite::params![group_a, bot_id],
    )
    .unwrap();
    (bot_id, group_a, group_b)
}

async fn send_json(
    app: &axum::Router,
    method: Method,
    uri: &str,
    user: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    let req_body = if let Some(val) = body {
        builder = builder.header(header::CONTENT_TYPE, "application/json");
        Body::from(val.to_string())
    } else {
        Body::empty()
    };
    let mut req = builder.body(req_body).unwrap();
    req.extensions_mut().insert(CurrentUser(user.to_string()));
    let resp = app.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let val = if bytes.is_empty() {
        Value::Null
    } else {
        serde_json::from_slice(&bytes).unwrap_or_else(|_| {
            panic!(
                "non-json response ({status}): {}",
                String::from_utf8_lossy(&bytes)
            )
        })
    };
    (status, val)
}

fn minimal_png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = Vec::new();
    bytes.extend_from_slice(b"\x89PNG\r\n\x1a\n");
    bytes.extend_from_slice(&13u32.to_be_bytes());
    bytes.extend_from_slice(b"IHDR");
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 2, 0, 0, 0, 0, 0, 0, 0]);
    bytes
}

#[tokio::test]
async fn p1_1_threads_flat_validation_isolation_and_pagination() {
    let (_dir, db, host) = temp_host("p1-1");
    let (_bot_id, group_a, group_b) = seed_users_and_groups(&db);
    let app = host.router();

    // Post a root message in Group A (via /messages so Ada is free to take the thread task).
    let (st, root_json) = send_json(
        &app,
        Method::POST,
        &format!("/api/groups/{group_a}/messages"),
        ALICE,
        Some(json!({ "kind": "text", "body": "Root topic message" })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let root_id = root_json["id"].as_str().unwrap().to_string();

    // Reply in thread (triggers @Ada task scoped to thread).
    let (st, r1_json) = send_json(
        &app,
        Method::POST,
        &format!("/api/groups/{group_a}/say"),
        ALICE,
        Some(json!({ "body": "@Ada first thread reply", "threadRootId": root_id })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let r1: Said = serde_json::from_value(r1_json).unwrap();
    assert_eq!(r1.message.thread_root_id.as_deref(), Some(root_id.as_str()));
    assert!(r1.task.is_some(), "@Ada inside thread spawns thread task");

    // Second reply in the same thread.
    let (st, r2_json) = send_json(
        &app,
        Method::POST,
        &format!("/api/groups/{group_a}/say"),
        ALICE,
        Some(json!({ "body": "second thread reply", "threadRootId": root_id })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let r2: Said = serde_json::from_value(r2_json).unwrap();
    assert_eq!(r2.message.thread_root_id.as_deref(), Some(root_id.as_str()));

    // Nested reply under a reply -> 400 bad_thread_root.
    let (st, err) = send_json(
        &app,
        Method::POST,
        &format!("/api/groups/{group_a}/say"),
        ALICE,
        Some(json!({ "body": "nested", "threadRootId": r1.message.id })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["code"], "bad_thread_root");

    // Cross-group / unknown threadRootId -> 404 thread_not_found.
    let (st, err) = send_json(
        &app,
        Method::POST,
        &format!("/api/groups/{group_b}/say"),
        BOB,
        Some(json!({ "body": "cross", "threadRootId": root_id })),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(err["code"], "thread_not_found");

    // Main timeline default (`includeThreadReplies=false`) hides thread replies AND thread tasks,
    // while hydrating `threadReplyCount` & `threadLastReplyAt` on the root message.
    let (st, ev_json) = send_json(
        &app,
        Method::GET,
        &format!("/api/groups/{group_a}/events"),
        ALICE,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let evs: Events = serde_json::from_value(ev_json).unwrap();
    assert_eq!(evs.events.len(), 1, "only root message on main timeline");
    match &evs.events[0] {
        Event::Message {
            id,
            thread_root_id,
            thread_reply_count,
            thread_last_reply_at,
            ..
        } => {
            assert_eq!(id, &root_id);
            assert!(thread_root_id.is_none());
            assert_eq!(*thread_reply_count, Some(2));
            assert!(thread_last_reply_at.is_some());
        }
        other => panic!("expected root message, got {other:?}"),
    }

    // `?includeThreadReplies=true` includes thread replies and thread task status inline.
    let (st, ev_all_json) = send_json(
        &app,
        Method::GET,
        &format!("/api/groups/{group_a}/events?includeThreadReplies=true"),
        ALICE,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let evs_all: Events = serde_json::from_value(ev_all_json).unwrap();
    assert!(evs_all.events.len() >= 4, "root + 2 replies + thread task");

    // `GET /api/groups/{id}/threads` lists active threads with participantCount (Alice + Ada = 2).
    let (st, threads_json) = send_json(
        &app,
        Method::GET,
        &format!("/api/groups/{group_a}/threads"),
        ALICE,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let gt: GroupThreads = serde_json::from_value(threads_json).unwrap();
    assert_eq!(gt.threads.len(), 1);
    assert_eq!(gt.threads[0].root_message_id, root_id);
    assert_eq!(gt.threads[0].reply_count, 2);
    assert_eq!(gt.threads[0].participant_count, 2);

    // Non-member Bob gets 403 on Group A threads.
    let (st, _) = send_json(
        &app,
        Method::GET,
        &format!("/api/groups/{group_a}/threads"),
        BOB,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // `GET /api/groups/{id}/threads/{rootId}` pagination (`limit=2` -> nextCursor -> page 2).
    let (st, p1_json) = send_json(
        &app,
        Method::GET,
        &format!("/api/groups/{group_a}/threads/{root_id}?limit=2"),
        ALICE,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let p1: ThreadEvents = serde_json::from_value(p1_json).unwrap();
    assert_eq!(p1.root_message.id, root_id);
    assert_eq!(p1.root_message.thread_reply_count, Some(2));
    assert_eq!(p1.reply_count, 2);
    assert_eq!(p1.events.len(), 2);
    let cursor = p1.next_cursor.expect("should have nextCursor for page 2");

    let (st, p2_json) = send_json(
        &app,
        Method::GET,
        &format!("/api/groups/{group_a}/threads/{root_id}?limit=2&cursor={cursor}"),
        ALICE,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let p2: ThreadEvents = serde_json::from_value(p2_json).unwrap();
    assert_eq!(p2.events.len(), 1);
    assert!(p2.next_cursor.is_none());

    // Asking for a reply id as thread root -> 404 thread_not_found.
    let (st, err) = send_json(
        &app,
        Method::GET,
        &format!("/api/groups/{group_a}/threads/{}", r1.message.id),
        ALICE,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(err["code"], "thread_not_found");
}

#[tokio::test]
async fn p1_2_grouped_images_upload_validation_download_and_say_hydration() {
    let (_dir, db, host) = temp_host("p1-2");
    let (_bot_id, group_a, group_b) = seed_users_and_groups(&db);
    let app = host.router();

    let png = minimal_png(640, 480);

    // 1. Reject SVG / spoofed magic bytes -> 400 unsupported_image_type.
    let mut svg_req = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/groups/{group_a}/attachments/images"))
        .header(header::CONTENT_TYPE, "image/svg+xml")
        .body(Body::from("<svg></svg>"))
        .unwrap();
    svg_req.extensions_mut().insert(CurrentUser(ALICE.into()));
    let resp = app.clone().oneshot(svg_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["code"], "unsupported_image_type");

    // Spoofed PNG header with HTML body -> 400 unsupported_image_type.
    let mut spoof_req = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/groups/{group_a}/attachments/images"))
        .header(header::CONTENT_TYPE, "image/png")
        .body(Body::from("<html>not a png</html>"))
        .unwrap();
    spoof_req.extensions_mut().insert(CurrentUser(ALICE.into()));
    let resp = app.clone().oneshot(spoof_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["code"], "unsupported_image_type");

    // 2. Oversize (> 10 MiB) -> 413 image_too_large.
    let mut big = minimal_png(10, 10);
    big.resize(IMAGE_ATTACHMENT_MAX_BYTES + 1, 0);
    let mut big_req = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/groups/{group_a}/attachments/images"))
        .header(header::CONTENT_TYPE, "image/png")
        .body(Body::from(big))
        .unwrap();
    big_req.extensions_mut().insert(CurrentUser(ALICE.into()));
    let resp = app.clone().oneshot(big_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let body: Value =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(body["code"], "image_too_large");

    // 3. Raw PNG upload -> 201 with dimensions & sha256.
    let mut raw_req = Request::builder()
        .method(Method::POST)
        .uri(format!(
            "/api/groups/{group_a}/attachments/images?alt=Chart"
        ))
        .header(header::CONTENT_TYPE, "image/png")
        .body(Body::from(png.clone()))
        .unwrap();
    raw_req.extensions_mut().insert(CurrentUser(ALICE.into()));
    let resp = app.clone().oneshot(raw_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let att1: ImageAttachment =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(att1.mime, "image/png");
    assert_eq!(att1.size_bytes, png.len() as u64);
    assert_eq!(att1.width, Some(640));
    assert_eq!(att1.height, Some(480));
    assert_eq!(att1.alt.as_deref(), Some("Chart"));
    assert_eq!(att1.sha256, robroz_policy::sha256_hex(&png));

    // 4. Multipart upload with `file` + `alt` -> 201.
    let boundary = "----robrozTestBoundary";
    let mut mp = Vec::new();
    mp.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"alt\"\r\n\r\nMultipart alt\r\n"
        )
        .as_bytes(),
    );
    mp.extend_from_slice(
        format!(
            "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"a.png\"\r\nContent-Type: image/png\r\n\r\n"
        )
        .as_bytes(),
    );
    mp.extend_from_slice(&png);
    mp.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let mut mp_req = Request::builder()
        .method(Method::POST)
        .uri(format!("/api/groups/{group_a}/attachments/images"))
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(mp))
        .unwrap();
    mp_req.extensions_mut().insert(CurrentUser(ALICE.into()));
    let resp = app.clone().oneshot(mp_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::CREATED);
    let att2: ImageAttachment =
        serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
    assert_eq!(att2.alt.as_deref(), Some("Multipart alt"));

    // 5. Authenticated download with nosniff + private cache; non-member Bob gets 403.
    let mut dl_req = Request::builder()
        .method(Method::GET)
        .uri(&att1.url)
        .body(Body::empty())
        .unwrap();
    dl_req.extensions_mut().insert(CurrentUser(ALICE.into()));
    let resp = app.clone().oneshot(dl_req).await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(
        resp.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_eq!(
        resp.headers().get(header::X_CONTENT_TYPE_OPTIONS).unwrap(),
        "nosniff"
    );
    assert_eq!(
        resp.headers().get(header::CACHE_CONTROL).unwrap(),
        "private, max-age=86400"
    );
    assert_eq!(resp.into_body().collect().await.unwrap().to_bytes(), png);

    let mut bob_dl = Request::builder()
        .method(Method::GET)
        .uri(&att1.url)
        .body(Body::empty())
        .unwrap();
    bob_dl.extensions_mut().insert(CurrentUser(BOB.into()));
    let resp = app.clone().oneshot(bob_dl).await.unwrap();
    assert_eq!(resp.status(), StatusCode::FORBIDDEN);

    // 6. > 9 images on Say -> 400 too_many_images.
    let too_many: Vec<String> = (0..=IMAGE_ATTACHMENTS_PER_MESSAGE_MAX)
        .map(|_| att1.id.clone())
        .collect();
    let (st, err) = send_json(
        &app,
        Method::POST,
        &format!("/api/groups/{group_a}/say"),
        ALICE,
        Some(json!({ "body": "", "imageIds": too_many })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["code"], "too_many_images");

    // 7. Cross-group image id on Say -> 404 image_attachment_not_found.
    let (st, err) = send_json(
        &app,
        Method::POST,
        &format!("/api/groups/{group_b}/say"),
        BOB,
        Some(json!({ "body": "", "imageIds": [att1.id] })),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(err["code"], "image_attachment_not_found");

    // 8. Grouped send with empty body + 2 images -> 201 and hydrated in `/events`.
    let (st, said_json) = send_json(
        &app,
        Method::POST,
        &format!("/api/groups/{group_a}/say"),
        ALICE,
        Some(json!({ "body": "", "imageIds": [att1.id, att2.id] })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let said: Said = serde_json::from_value(said_json).unwrap();
    assert_eq!(said.message.body, "");
    let imgs = said.message.images.expect("images hydrated on Say");
    assert_eq!(imgs.len(), 2);
    assert_eq!(imgs[0].id, att1.id);
    assert_eq!(imgs[1].id, att2.id);

    let (st, ev_json) = send_json(
        &app,
        Method::GET,
        &format!("/api/groups/{group_a}/events"),
        ALICE,
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let evs: Events = serde_json::from_value(ev_json).unwrap();
    let msg_ev = evs
        .events
        .iter()
        .find(|ev| matches!(ev, Event::Message { id, .. } if id == &said.message.id))
        .expect("message event present in GET /events");
    match msg_ev {
        Event::Message { images, .. } => {
            let list = images.as_ref().expect("images hydrated on GET /events");
            assert_eq!(list.len(), 2);
            assert_eq!(list[0].url, att1.url);
            assert_eq!(list[1].alt.as_deref(), Some("Multipart alt"));
        }
        _ => unreachable!(),
    }
}
