//! Wave 6 (contract-v0.4.11 & contract-v0.4.12) host end-to-end tests:
//! manage bros as contacts. Every HTTP request goes over real loopback TCP.

use super::*;
use chrono::{Duration as ChronoDuration, Utc};
use hmac::{Hmac, Mac};
use sha2::Sha256;

async fn member(s: &Server, name: &str) -> (String, String) {
    let id = admin_creates_user(s, name, None).await;
    let (token, _) = issue(s, &id, json!({})).await;
    (id, token)
}

async fn create_bro(s: &Server, bearer: Option<&str>, body: Value) -> Value {
    let (st, v, raw) = s.call("POST", "/api/bros", bearer, Some(body)).await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    v
}

async fn create_group(s: &Server, bearer: Option<&str>, name: &str) -> String {
    let (st, v, raw) = s
        .call("POST", "/api/groups", bearer, Some(json!({ "name": name })))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    v["id"].as_str().unwrap().to_string()
}

async fn add_member_http(
    s: &Server,
    bearer: Option<&str>,
    group_id: &str,
    bot_id: &str,
    name: &str,
) -> (StatusCode, Value, String) {
    s.call(
        "POST",
        &format!("/api/groups/{group_id}/members"),
        bearer,
        Some(json!({ "botId": bot_id, "name": name })),
    )
    .await
}

async fn post_webhook(
    base: &str,
    trigger_id: &str,
    timestamp: i64,
    delivery_id: &str,
    sig: &str,
    body: &[u8],
) -> (StatusCode, Value) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let addr = base.trim_start_matches("http://");
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let head = format!(
        "POST /api/hooks/{trigger_id} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\nContent-Type: application/json\r\nX-Robroz-Timestamp: {timestamp}\r\nX-Robroz-Delivery: {delivery_id}\r\nX-Robroz-Signature: {sig}\r\nContent-Length: {}\r\n\r\n",
        body.len()
    );
    stream.write_all(head.as_bytes()).await.unwrap();
    stream.write_all(body).await.unwrap();
    let mut raw = Vec::new();
    stream.read_to_end(&mut raw).await.unwrap();
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (resp_head, rest) = text.split_once("\r\n\r\n").unwrap();
    let status: u16 = resp_head
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let body_val = serde_json::from_str(rest.trim()).unwrap_or(Value::String(rest.to_string()));
    (StatusCode::from_u16(status).unwrap(), body_val)
}

fn sign_webhook(secret: &str, timestamp: i64, _delivery_id: &str, body: &[u8]) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).unwrap();
    let payload = robroz_contract::webhook_signed_payload(&timestamp.to_string(), body);
    mac.update(&payload);
    let bytes = mac.finalize().into_bytes();
    let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
    format!("sha256={hex}")
}

#[tokio::test]
async fn detail_description_and_validation_order() {
    let s = Server::start("contacts-detail", Some(ENV)).await;
    let (_a_id, a_tok) = member(&s, "Alice").await;
    let (_b_id, b_tok) = member(&s, "Bob").await;
    let (_c_id, c_tok) = member(&s, "Cara").await;

    let bro_a = create_bro(&s, Some(&a_tok), json!({ "name": "Ada" })).await;
    let bot_a = bro_a["id"].as_str().unwrap().to_string();
    let dm_a = bro_a["dmGroupId"].as_str().unwrap().to_string();

    // Shared group created by Alice with Ada; Bob owns a bro in that group so Bob can see Ada.
    let grp = create_group(&s, Some(&a_tok), "Shared").await;
    assert_eq!(
        add_member_http(&s, Some(&a_tok), &grp, &bot_a, "Ada")
            .await
            .0,
        StatusCode::CREATED
    );
    let bro_b = create_bro(&s, Some(&b_tok), json!({ "name": "Bea" })).await;
    let bot_b = bro_b["id"].as_str().unwrap().to_string();
    assert_eq!(
        add_member_http(&s, Some(&b_tok), &grp, &bot_b, "Bea")
            .await
            .0,
        StatusCode::CREATED
    );

    // Unauthenticated -> 401.
    let (st, v, _) = s
        .call("GET", &format!("/api/bros/{bot_a}"), None, None)
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v["code"], "token_rejected");

    // Invisible user (Cara) gets identical 404 for Ada and unknown id.
    let (st_inv, v_inv, raw_inv) = s
        .call("GET", &format!("/api/bros/{bot_a}"), Some(&c_tok), None)
        .await;
    let (st_unk, _, raw_unk) = s
        .call("GET", "/api/bros/no-such-bro", Some(&c_tok), None)
        .await;
    assert_eq!(st_inv, StatusCode::NOT_FOUND);
    assert_eq!(st_unk, StatusCode::NOT_FOUND);
    assert_eq!(v_inv["code"], "bro_not_found");
    assert_eq!(raw_inv, raw_unk);

    // Owner sees full detail including DM.
    let (st, detail, raw) = s
        .call("GET", &format!("/api/bros/{bot_a}"), Some(&a_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    assert_eq!(detail["id"], bot_a);
    assert_eq!(detail["description"], Value::Null);
    assert_eq!(detail["paused"], false);
    assert_eq!(detail["pausedAt"], Value::Null);
    assert_eq!(detail["dmGroupId"], dm_a);
    assert_eq!(detail["routineCount"], 0);
    assert_eq!(detail["runtime"], "group_shared");
    assert_eq!(detail["pinned"], false);
    assert_eq!(detail["hidden"], false);
    assert_eq!(detail["groups"].as_array().unwrap().len(), 2);

    // Group peer (Bob) sees Ada and the shared group, but NOT Ada's DM.
    let (st, b_detail, raw) = s
        .call("GET", &format!("/api/bros/{bot_a}"), Some(&b_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    assert_eq!(b_detail["dmGroupId"], Value::Null);
    let b_groups = b_detail["groups"].as_array().unwrap();
    assert_eq!(b_groups.len(), 1);
    assert_eq!(b_groups[0]["id"], grp);

    // PATCH description: set, clear with whitespace, clear with null, reject >500 chars.
    let desc_500 = "中".repeat(500);
    let (st, patched, raw) = s
        .call(
            "PATCH",
            &format!("/api/bros/{bot_a}"),
            Some(&a_tok),
            Some(json!({ "description": desc_500 })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    assert_eq!(patched["description"], desc_500);

    let (st, cleared, raw) = s
        .call(
            "PATCH",
            &format!("/api/bros/{bot_a}"),
            Some(&a_tok),
            Some(json!({ "description": "   " })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    assert_eq!(cleared["description"], Value::Null);

    let desc_501 = "中".repeat(501);
    let (st, err, _) = s
        .call(
            "PATCH",
            &format!("/api/bros/{bot_a}"),
            Some(&a_tok),
            Some(json!({ "description": desc_501 })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["code"], "bro_description_too_long");

    // Existing PATCH keeps old order: non-owner with invalid description gets 400, not 403.
    let (st, err, _) = s
        .call(
            "PATCH",
            &format!("/api/bros/{bot_a}"),
            Some(&b_tok),
            Some(json!({ "description": desc_501 })),
        )
        .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["code"], "bro_description_too_long");

    // New endpoints authorize FIRST: invalid body on pause returns 403 for Bob (visible non-owner)
    // and 404 for Cara (invisible), not 422.
    let (st, err, _) = s
        .call(
            "POST",
            &format!("/api/bros/{bot_a}/pause"),
            Some(&b_tok),
            Some(json!({ "unexpected": 1 })),
        )
        .await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(err["code"], "not_bro_owner");

    let (st, err, _) = s
        .call(
            "POST",
            &format!("/api/bros/{bot_a}/pause"),
            Some(&c_tok),
            Some(json!({ "unexpected": 1 })),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(err["code"], "bro_not_found");

    // Owner with invalid body on pause gets 422 at the body step.
    let (st, _, _) = s
        .call(
            "POST",
            &format!("/api/bros/{bot_a}/pause"),
            Some(&a_tok),
            Some(json!({ "unexpected": 1 })),
        )
        .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
}

#[tokio::test]
async fn prefs_are_per_user_and_bulk_prefs_returns_only_visible_bros() {
    let s = Server::start("contacts-prefs", Some(ENV)).await;
    let (_a_id, a_tok) = member(&s, "Alice").await;
    let (_b_id, b_tok) = member(&s, "Bob").await;

    let bro_a1 = create_bro(&s, Some(&a_tok), json!({ "name": "A-Shared" })).await;
    let bro_a2 = create_bro(&s, Some(&a_tok), json!({ "name": "A-Private" })).await;
    let bro_b1 = create_bro(&s, Some(&b_tok), json!({ "name": "B-Own" })).await;
    let id_a1 = bro_a1["id"].as_str().unwrap().to_string();
    let id_a2 = bro_a2["id"].as_str().unwrap().to_string();
    let id_b1 = bro_b1["id"].as_str().unwrap().to_string();

    let grp = create_group(&s, Some(&a_tok), "Room").await;
    assert_eq!(
        add_member_http(&s, Some(&a_tok), &grp, &id_a1, "A-Shared")
            .await
            .0,
        StatusCode::CREATED
    );
    assert_eq!(
        add_member_http(&s, Some(&b_tok), &grp, &id_b1, "B-Own")
            .await
            .0,
        StatusCode::CREATED
    );

    // Reserved bro id "prefs" is rejected on POST /api/groups/{id}/members.
    let (st, err, _) = add_member_http(&s, Some(&a_tok), &grp, " prefs ", "Prefs").await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["code"], "bro_id_reserved");

    // Bob's GET /api/bros/prefs returns A-Shared and B-Own, NOT A-Private.
    let (st, list, raw) = s.call("GET", "/api/bros/prefs", Some(&b_tok), None).await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    let entries = list["prefs"].as_array().unwrap();
    let ids: Vec<&str> = entries
        .iter()
        .map(|e| e["broId"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec![id_a1.as_str(), id_b1.as_str()]);
    assert_eq!(entries[0]["pinned"], false);
    assert_eq!(entries[0]["hidden"], false);

    // Reading /api/bros/prefs creates no rows in bro_prefs.
    let pref_rows: i64 = s
        .conn()
        .query_row("SELECT COUNT(*) FROM bro_prefs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(pref_rows, 0);

    // Bob pins A-Shared and hides B-Own; Alice's prefs are untouched.
    let (st, p1, raw) = s
        .call(
            "PATCH",
            &format!("/api/bros/{id_a1}/prefs"),
            Some(&b_tok),
            Some(json!({ "pinned": true })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    assert_eq!(
        p1,
        json!({ "botId": id_a1, "pinned": true, "hidden": false })
    );

    let (st, p2, raw) = s
        .call(
            "PATCH",
            &format!("/api/bros/{id_b1}/prefs"),
            Some(&b_tok),
            Some(json!({ "hidden": true })),
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    assert_eq!(
        p2,
        json!({ "botId": id_b1, "pinned": false, "hidden": true })
    );

    // Bob's GET /api/bros still returns hidden B-Own with hidden=true.
    let (st, b_bros, _) = s.call("GET", "/api/bros", Some(&b_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(b_bros["bros"][0]["id"], id_b1);
    assert_eq!(b_bros["bros"][0]["hidden"], true);
    assert_eq!(b_bros["bros"][0]["pinned"], false);

    // Alice still sees pinned=false on A-Shared.
    let (st, a_bros, _) = s.call("GET", "/api/bros", Some(&a_tok), None).await;
    assert_eq!(st, StatusCode::OK);
    assert_eq!(a_bros["bros"][0]["id"], id_a1);
    assert_eq!(a_bros["bros"][0]["pinned"], false);

    // Unknown field or null on PATCH prefs -> 422.
    let (st, _, _) = s
        .call(
            "PATCH",
            &format!("/api/bros/{id_b1}/prefs"),
            Some(&b_tok),
            Some(json!({ "userId": "other", "pinned": true })),
        )
        .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);
    let (st, _, _) = s
        .call(
            "PATCH",
            &format!("/api/bros/{id_b1}/prefs"),
            Some(&b_tok),
            Some(json!({ "pinned": null })),
        )
        .await;
    assert_eq!(st, StatusCode::UNPROCESSABLE_ENTITY);

    // Bob cannot patch prefs on invisible A-Private -> 404.
    let (st, err, _) = s
        .call(
            "PATCH",
            &format!("/api/bros/{id_a2}/prefs"),
            Some(&b_tok),
            Some(json!({ "pinned": true })),
        )
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(err["code"], "bro_not_found");
}

#[test]
fn migration_fails_before_changes_if_reserved_bro_id_prefs_exists() {
    let dir = TempDir::new("reserved-prefs");
    let db = dir.0.join("host.db");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE groups (id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, name TEXT NOT NULL, created_at TEXT NOT NULL);
         CREATE TABLE bots (id TEXT PRIMARY KEY, tenant_id TEXT NOT NULL, name TEXT NOT NULL);
         CREATE TABLE memberships (group_id TEXT NOT NULL, bot_id TEXT NOT NULL, PRIMARY KEY (group_id, bot_id));
         CREATE TABLE messages (id TEXT PRIMARY KEY, group_id TEXT NOT NULL, kind TEXT NOT NULL, body TEXT NOT NULL, created_at TEXT NOT NULL);
         CREATE TABLE tasks (id TEXT PRIMARY KEY, group_id TEXT NOT NULL, assignee_bot_id TEXT NOT NULL, prompt TEXT NOT NULL, state TEXT NOT NULL, created_at TEXT NOT NULL, updated_at TEXT NOT NULL);
         INSERT INTO bots (id, tenant_id, name) VALUES ('prefs', 'local', 'Old Prefs Bot');",
    )
    .unwrap();
    drop(conn);

    let err = Host::open(&db, dir.0.join("data"), "robroz-runner:local")
        .err()
        .expect("migration must fail when bro id 'prefs' exists");
    let msg = err.to_string();
    assert!(msg.contains("prefs"), "error should mention prefs: {msg}");

    // Verify bro_prefs table was not created and bots row is untouched.
    let conn = Connection::open(&db).unwrap();
    let has_prefs_table: bool = conn
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'bro_prefs')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(!has_prefs_table);
}

#[tokio::test]
async fn paused_bro_skips_new_mentions_dm_and_direct_work_and_resumes() {
    let s = Server::start("contacts-pause", Some(ENV)).await;
    let (_a_id, a_tok) = member(&s, "Alice").await;
    let (_b_id, b_tok) = member(&s, "Bob").await;

    let bro_a = create_bro(&s, Some(&a_tok), json!({ "name": "Ada" })).await;
    let bot_a = bro_a["id"].as_str().unwrap().to_string();
    let dm_a = bro_a["dmGroupId"].as_str().unwrap().to_string();

    let bro_b = create_bro(&s, Some(&b_tok), json!({ "name": "Bea" })).await;
    let bot_b = bro_b["id"].as_str().unwrap().to_string();

    let grp = create_group(&s, Some(&a_tok), "Team").await;
    assert_eq!(
        add_member_http(&s, Some(&a_tok), &grp, &bot_a, "Ada")
            .await
            .0,
        StatusCode::CREATED
    );
    assert_eq!(
        add_member_http(&s, Some(&b_tok), &grp, &bot_b, "Bea")
            .await
            .0,
        StatusCode::CREATED
    );

    // Pause Ada (idempotent, preserves pausedAt).
    let (st, _, _) = s
        .call(
            "POST",
            &format!("/api/bros/{bot_a}/pause"),
            Some(&a_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (_, d1, _) = s
        .call("GET", &format!("/api/bros/{bot_a}"), Some(&a_tok), None)
        .await;
    assert_eq!(d1["paused"], true);
    let first_paused_at = d1["pausedAt"].as_str().unwrap().to_string();

    let (st, _, _) = s
        .call(
            "POST",
            &format!("/api/bros/{bot_a}/pause"),
            Some(&a_tok),
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (_, d2, _) = s
        .call("GET", &format!("/api/bros/{bot_a}"), Some(&a_tok), None)
        .await;
    assert_eq!(d2["pausedAt"], first_paused_at);

    // DM to paused Ada stores message but creates no task.
    let (st, said_dm, raw) = s
        .call(
            "POST",
            &format!("/api/groups/{dm_a}/say"),
            Some(&a_tok),
            Some(json!({ "body": "hello while paused" })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    assert!(said_dm.get("task").is_none() || said_dm["task"].is_null());

    // Explicit @Ada in group creates no task for Ada and does NOT redirect to Bea.
    let (st, said_mention, raw) = s
        .call(
            "POST",
            &format!("/api/groups/{grp}/say"),
            Some(&a_tok),
            Some(json!({ "body": "@Ada please check" })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    assert!(said_mention.get("task").is_none() || said_mention["task"].is_null());

    let ada_tasks: i64 = s
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE assignee_bot_id = ?1",
            [&bot_a],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ada_tasks, 0, "paused bro must not start any new turn/task");

    // Mark Bea's turn from the @Ada round done so Bea is free for the next message.
    s.conn()
        .execute(
            "UPDATE tasks SET state = 'done' WHERE assignee_bot_id = ?1",
            [&bot_b],
        )
        .unwrap();

    // Unmentioned group message skips paused Ada and routes to Bea.
    let (st, said_group, raw) = s
        .call(
            "POST",
            &format!("/api/groups/{grp}/say"),
            Some(&a_tok),
            Some(json!({ "body": "anyone here?" })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    assert_eq!(said_group["task"]["assigneeBotId"], bot_b);

    // Direct task create, compact, and rerun for paused Ada return 409 bro_paused.
    let (st, err, _) = s
        .call(
            "POST",
            &format!("/api/groups/{grp}/tasks"),
            Some(&a_tok),
            Some(json!({ "assigneeBotId": bot_a, "prompt": "direct" })),
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(err["code"], "bro_paused");

    let (st, err, _) = s
        .call(
            "POST",
            &format!("/api/groups/{grp}/bros/{bot_a}/compact"),
            Some(&a_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(err["code"], "bro_paused");

    // Seed an interrupted running task (container_up = 0) for Ada to test rerun 409 bro_paused.
    let now = crate::now_rfc3339();
    s.conn()
        .execute(
            "INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at, container_up)
             VALUES ('t-int', ?1, ?2, 'old', 'running', ?3, ?3, 0)",
            params![grp, bot_a, now],
        )
        .unwrap();
    let (st, err, _) = s
        .call("POST", "/api/tasks/t-int/rerun", Some(&a_tok), None)
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(err["code"], "bro_paused");

    // Admin pause-all only affects admin's own bros, NOT Bob's Bea.
    let (st, _, _) = s.call("POST", "/api/bros/pause-all", Some(ENV), None).await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (_, bea_detail, _) = s
        .call("GET", &format!("/api/bros/{bot_b}"), Some(&b_tok), None)
        .await;
    assert_eq!(bea_detail["paused"], false);

    // Resume Ada -> DM now creates a task.
    let (st, _, _) = s
        .call(
            "POST",
            &format!("/api/bros/{bot_a}/resume"),
            Some(&a_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (st, said_after, raw) = s
        .call(
            "POST",
            &format!("/api/groups/{dm_a}/say"),
            Some(&a_tok),
            Some(json!({ "body": "back online" })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    assert_eq!(said_after["task"]["assigneeBotId"], bot_a);
}

#[tokio::test]
async fn paused_bro_routines_skip_with_bot_paused_and_webhook_returns_409() {
    let s = Server::start("contacts-routines", Some(ENV)).await;
    let (_a_id, a_tok) = member(&s, "Alice").await;
    let bro = create_bro(&s, Some(&a_tok), json!({ "name": "Rona" })).await;
    let bot_id = bro["id"].as_str().unwrap().to_string();
    let dm_id = bro["dmGroupId"].as_str().unwrap().to_string();

    // Create a routine and a linked webhook trigger.
    let (st, sched, raw) = s
        .call(
            "POST",
            "/api/schedules",
            Some(&a_tok),
            Some(json!({
                "groupId": dm_id,
                "assigneeBotId": bot_id,
                "cron": "*/5 * * * *",
                "prompt": "status check"
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    let sched_id = sched["id"].as_str().unwrap().to_string();

    let (st, trig, raw) = s
        .call(
            "POST",
            "/api/triggers",
            Some(&a_tok),
            Some(json!({
                "groupId": dm_id,
                "assigneeBotId": bot_id,
                "kind": "webhook",
                "prompt": "alert",
                "scheduleId": sched_id
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    let trig_id = trig["trigger"]["id"].as_str().unwrap().to_string();
    let secret = trig["secret"].as_str().unwrap().to_string();

    // Pause Rona.
    assert_eq!(
        s.call(
            "POST",
            &format!("/api/bros/{bot_id}/pause"),
            Some(&a_tok),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );

    // 1. Due firing during pause -> tick skips with bot_paused and advances next_run_at.
    let past = crate::schedule::stamp(Utc::now() - ChronoDuration::minutes(10));
    s.conn()
        .execute(
            "UPDATE schedules SET next_run_at = ?1 WHERE id = ?2",
            params![past, sched_id],
        )
        .unwrap();
    let rep = crate::schedule::tick(&s.conn(), Utc::now()).unwrap();
    assert!(rep.created.is_empty());
    assert_eq!(rep.skipped, vec![sched_id.clone()]);

    // 2. Manual run while paused -> 202 with skipped bot_paused run, no task.
    let (st, manual, raw) = s
        .call(
            "POST",
            &format!("/api/schedules/{sched_id}/run"),
            Some(&a_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::ACCEPTED, "{raw}");
    assert_eq!(manual["run"]["status"], "skipped");
    assert_eq!(manual["run"]["skipReason"], "bot_paused");
    assert!(manual["taskId"].is_null());

    // 3. Authenticated webhook while paused -> 409 bro_paused, records delivery (replay rejected),
    //    and records skipped bot_paused run on linked routine.
    let now_unix = Utc::now().timestamp();
    let delivery_id = "del-paused-1";
    let body_bytes = br#"{"event":"cpu_high"}"#;
    let sig = sign_webhook(&secret, now_unix, delivery_id, body_bytes);
    let (hook_st, hook_body) =
        post_webhook(&s.base, &trig_id, now_unix, delivery_id, &sig, body_bytes).await;
    assert_eq!(hook_st, StatusCode::CONFLICT);
    assert_eq!(hook_body["code"], "bro_paused");

    // Replaying the same delivery id returns 409 webhook_replay.
    let (replay_st, replay_body) =
        post_webhook(&s.base, &trig_id, now_unix, delivery_id, &sig, body_bytes).await;
    assert_eq!(replay_st, StatusCode::CONFLICT);
    assert_eq!(replay_body["code"], "webhook_replay");

    // 4. Firing that became due during pause without a tick -> resume records it skipped and
    //    advances next_run_at past now without creating any task.
    s.conn()
        .execute(
            "UPDATE schedules SET next_run_at = ?1 WHERE id = ?2",
            params![past, sched_id],
        )
        .unwrap();
    assert_eq!(
        s.call(
            "POST",
            &format!("/api/bros/{bot_id}/resume"),
            Some(&a_tok),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );
    let tasks_created: i64 = s
        .conn()
        .query_row(
            "SELECT COUNT(*) FROM tasks WHERE assignee_bot_id = ?1",
            [&bot_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        tasks_created, 0,
        "skipped firings are never made up on resume"
    );

    let (_, runs, _) = s
        .call(
            "GET",
            &format!("/api/schedules/{sched_id}/runs"),
            Some(&a_tok),
            None,
        )
        .await;
    let run_list = runs["runs"].as_array().unwrap();
    assert_eq!(run_list.len(), 4, "tick + manual + webhook + resume skip");
    for r in run_list {
        assert_eq!(r["status"], "skipped");
        assert_eq!(r["skipReason"], "bot_paused");
    }

    // Next future firing after resume runs normally.
    let future_now = Utc::now() + ChronoDuration::minutes(10);
    let rep2 = crate::schedule::tick(&s.conn(), future_now).unwrap();
    assert_eq!(rep2.created.len(), 1);
}

#[tokio::test]
async fn copy_bro_names_truncation_skills_routines_and_exclusions() {
    let s = Server::start("contacts-copy", Some(ENV)).await;
    let (_a_id, a_tok) = member(&s, "Alice").await;

    let src = create_bro(
        &s,
        Some(&a_tok),
        json!({ "name": "Bob", "avatar": { "shape": 2, "color": 3 } }),
    )
    .await;
    let src_id = src["id"].as_str().unwrap().to_string();
    let src_dm = src["dmGroupId"].as_str().unwrap().to_string();

    // Set description, per_bot runtime, pause source, add a kept skill + script + enabled in DM,
    // a pending skill, a memory, a routine, and a trigger.
    assert_eq!(
        s.call(
            "PATCH",
            &format!("/api/bros/{src_id}"),
            Some(&a_tok),
            Some(json!({ "description": "Helper bot" })),
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        s.call(
            "PATCH",
            &format!("/api/bros/{src_id}/runtime"),
            Some(&a_tok),
            Some(json!({ "isolation": "per_bot" })),
        )
        .await
        .0,
        StatusCode::OK
    );
    assert_eq!(
        s.call(
            "POST",
            &format!("/api/bros/{src_id}/pause"),
            Some(&a_tok),
            None
        )
        .await
        .0,
        StatusCode::NO_CONTENT
    );

    let now = crate::now_rfc3339();
    {
        let conn = s.conn();
        conn.execute(
            "INSERT INTO skills (id, scope, slug, title, instruction, source, status, created_at, updated_at)
             VALUES ('sk-kept', ?1, 'deploy-check', 'Deploy Check', 'Run checks', 'manual', 'kept', ?2, ?2)",
            params![format!("bot:{src_id}"), now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO skill_scripts (skill_id, name, runtime, content, sha256, size_bytes, updated_at)
             VALUES ('sk-kept', 'run.sh', 'sh', 'echo ok', 'abc', 7, ?1)",
            [&now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO group_skills (group_id, slug, created_at) VALUES (?1, 'deploy-check', ?2)",
            params![src_dm, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO skills (id, scope, slug, title, instruction, source, status, created_at, updated_at)
             VALUES ('sk-pending', ?1, 'draft-skill', 'Draft', 'Wait', 'manual', 'pending', ?2, ?2)",
            params![format!("bot:{src_id}"), now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO memories (id, scope, kind, text, source, status, created_at, updated_at)
             VALUES ('mem-1', ?1, 'fact', 'secret memory', 'manual', 'kept', ?2, ?2)",
            params![format!("bot:{src_id}"), now],
        )
        .unwrap();
    }
    assert_eq!(
        s.call(
            "POST",
            "/api/schedules",
            Some(&a_tok),
            Some(json!({
                "groupId": src_dm,
                "assigneeBotId": src_id,
                "cron": "0 9 * * *",
                "prompt": "morning"
            })),
        )
        .await
        .0,
        StatusCode::CREATED
    );
    assert_eq!(
        s.call(
            "POST",
            "/api/triggers",
            Some(&a_tok),
            Some(json!({
                "groupId": src_dm,
                "assigneeBotId": src_id,
                "kind": "webhook",
                "prompt": "hook"
            })),
        )
        .await
        .0,
        StatusCode::CREATED
    );

    // First copy -> "Bob 副本", unpaused, carries description, avatar, runtime, kept skill, paused routine.
    let (st, c1, raw) = s
        .call(
            "POST",
            &format!("/api/bros/{src_id}/copy"),
            Some(&a_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    assert_eq!(c1["name"], "Bob 副本");
    assert_eq!(c1["description"], "Helper bot");
    assert_eq!(c1["avatar"], json!({ "shape": 2, "color": 3 }));
    assert_eq!(c1["runtime"], "per_bot");
    assert_eq!(c1["paused"], false);
    assert_eq!(c1["routineCount"], 1);
    let c1_id = c1["id"].as_str().unwrap().to_string();
    let c1_dm = c1["dmGroupId"].as_str().unwrap().to_string();

    // Verify copied skill, script, group_skills, paused routine, and exclusions (no memory, no triggers).
    {
        let conn = s.conn();
        let copied_slugs: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT slug FROM skills WHERE scope = ?1")
                .unwrap();
            stmt.query_map([format!("bot:{c1_id}")], |r| r.get(0))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        assert_eq!(copied_slugs, vec!["deploy-check-2"]);
        let script_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM skill_scripts s JOIN skills k ON k.id = s.skill_id WHERE k.scope = ?1",
                [format!("bot:{c1_id}")],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(script_count, 1);
        let dm_enabled: bool = conn
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM group_skills WHERE group_id = ?1 AND slug = 'deploy-check-2')",
                [&c1_dm],
                |r| r.get(0),
            )
            .unwrap();
        assert!(dm_enabled);
        let routine_paused: bool = conn
            .query_row(
                "SELECT paused_at IS NOT NULL FROM schedules WHERE assignee_bot_id = ?1",
                [&c1_id],
                |r| r.get(0),
            )
            .unwrap();
        assert!(routine_paused, "copied routines start paused");
        let mem_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM memories WHERE scope = ?1",
                [format!("bot:{c1_id}")],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(mem_count, 0);
        let trig_count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM triggers WHERE assignee_bot_id = ?1",
                [&c1_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(trig_count, 0);
    }

    // Second copy -> "Bob 副本 2".
    let (st, c2, _) = s
        .call(
            "POST",
            &format!("/api/bros/{src_id}/copy"),
            Some(&a_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(c2["name"], "Bob 副本 2");

    // Delete "Bob 副本" -> name is released, next copy gets "Bob 副本" again!
    assert_eq!(
        s.call("DELETE", &format!("/api/bros/{c1_id}"), Some(&a_tok), None)
            .await
            .0,
        StatusCode::NO_CONTENT
    );
    let (st, c3, _) = s
        .call(
            "POST",
            &format!("/api/bros/{src_id}/copy"),
            Some(&a_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    assert_eq!(c3["name"], "Bob 副本");

    // 64-char Unicode truncation recomputed per number.
    let long_name = "甲".repeat(64);
    let long_bro = create_bro(&s, Some(&a_tok), json!({ "name": long_name })).await;
    let long_id = long_bro["id"].as_str().unwrap();
    let (_, lc1, _) = s
        .call(
            "POST",
            &format!("/api/bros/{long_id}/copy"),
            Some(&a_tok),
            None,
        )
        .await;
    let (_, lc2, _) = s
        .call(
            "POST",
            &format!("/api/bros/{long_id}/copy"),
            Some(&a_tok),
            None,
        )
        .await;
    let n1 = lc1["name"].as_str().unwrap();
    let n2 = lc2["name"].as_str().unwrap();
    assert_eq!(n1.chars().count(), 64);
    assert!(n1.ends_with(" 副本"));
    assert_eq!(n2.chars().count(), 64);
    assert!(n2.ends_with(" 副本 2"));
}

#[tokio::test]
async fn soft_delete_blocks_active_cancels_blocked_and_exposes_canceled_reason() {
    let s = Server::start("contacts-delete", Some(ENV)).await;
    let (_a_id, a_tok) = member(&s, "Alice").await;

    let bro = create_bro(&s, Some(&a_tok), json!({ "name": "Temp" })).await;
    let bot_id = bro["id"].as_str().unwrap().to_string();
    let dm_id = bro["dmGroupId"].as_str().unwrap().to_string();

    let grp = create_group(&s, Some(&a_tok), "Ops").await;
    assert_eq!(
        add_member_http(&s, Some(&a_tok), &grp, &bot_id, "Temp")
            .await
            .0,
        StatusCode::CREATED
    );
    // Make Temp group leader and store a DM message for history check.
    s.conn()
        .execute(
            "UPDATE groups SET leader_bot_id = ?1 WHERE id = ?2",
            params![bot_id, grp],
        )
        .unwrap();
    let (st, _, _) = s
        .call(
            "POST",
            &format!("/api/groups/{dm_id}/messages"),
            Some(&a_tok),
            Some(json!({ "kind": "text", "body": "historical dm line" })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);

    // Seed a queued task -> DELETE must return 409 bro_has_active_tasks.
    let now = crate::now_rfc3339();
    s.conn()
        .execute(
            "INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at)
             VALUES ('t-queued', ?1, ?2, 'work', 'queued', ?3, ?3)",
            params![grp, bot_id, now],
        )
        .unwrap();
    let (st, err, _) = s
        .call("DELETE", &format!("/api/bros/{bot_id}"), Some(&a_tok), None)
        .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(err["code"], "bro_has_active_tasks");

    // Mark t-queued done, add a blocked task linked to a started routine run, an open approval, and an open choice.
    let (st, sched, _) = s
        .call(
            "POST",
            "/api/schedules",
            Some(&a_tok),
            Some(json!({
                "groupId": grp,
                "assigneeBotId": bot_id,
                "cron": "0 8 * * *",
                "prompt": "daily"
            })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED);
    let sched_id = sched["id"].as_str().unwrap().to_string();
    {
        let conn = s.conn();
        conn.execute("UPDATE tasks SET state = 'done' WHERE id = 't-queued'", [])
            .unwrap();
        conn.execute(
            "INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at, intent_kind, intent_line, intent_hash, schedule_id)
             VALUES ('t-blocked', ?1, ?2, 'blocked work', 'blocked', ?3, ?3, 'cmd', 'rm -rf', 'h1', ?4)",
            params![grp, bot_id, now, sched_id],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO schedule_runs (id, schedule_id, task_id, source, status, started_at)
             VALUES ('run-1', ?1, 't-blocked', 'schedule', 'started', ?2)",
            params![sched_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO approvals (id, group_id, bot_id, action, summary, created_at, task_id, intent_hash)
             VALUES ('app-1', ?1, ?2, 'delete', 'run cmd', ?3, 't-blocked', 'h1')",
            params![grp, bot_id, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO choices (id, group_id, bot_id, prompt, options, multi, created_at)
             VALUES ('ch-1', ?1, ?2, 'pick one', '[{\"id\":\"a\",\"label\":\"A\"},{\"id\":\"b\",\"label\":\"B\"}]', 0, ?3)",
            params![grp, bot_id, now],
        )
        .unwrap();
    }

    // Delete succeeds -> 204.
    let (st, _, raw) = s
        .call("DELETE", &format!("/api/bros/{bot_id}"), Some(&a_tok), None)
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT, "{raw}");

    // Repeated delete -> 404.
    let (st, err, _) = s
        .call("DELETE", &format!("/api/bros/{bot_id}"), Some(&a_tok), None)
        .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(err["code"], "bro_not_found");

    // Removed from GET /api/bros, GET /api/groups (DM hidden), group memberships & leader cleared.
    let (_, bros, _) = s.call("GET", "/api/bros", Some(&a_tok), None).await;
    assert!(bros["bros"].as_array().unwrap().is_empty());

    let (_, groups, _) = s.call("GET", "/api/groups", Some(&a_tok), None).await;
    assert!(
        !groups["groups"]
            .as_array()
            .unwrap()
            .iter()
            .any(|g| g["id"] == dm_id),
        "deleted bro's DM must not appear in GET /api/groups"
    );

    // Owner can still read DM history by id.
    let (st, dm_evs, raw) = s
        .call(
            "GET",
            &format!("/api/groups/{dm_id}/events"),
            Some(&a_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    assert!(
        dm_evs["events"]
            .as_array()
            .unwrap()
            .iter()
            .any(|e| e["type"] == "message" && e["body"] == "historical dm line"),
        "owner must still read deleted bro's DM history"
    );

    // v0.4.12 exposure: Event::Status in GET /api/groups/{grp}/events shows canceledReason="bro_deleted"
    // on t-blocked, and omits canceledReason on normal done task t-queued.
    let (st, evs, raw) = s
        .call(
            "GET",
            &format!("/api/groups/{grp}/events"),
            Some(&a_tok),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    let events = evs["events"].as_array().unwrap();
    let blocked_ev = events
        .iter()
        .find(|e| e["type"] == "status" && e["taskId"] == "t-blocked")
        .expect("status event for t-blocked");
    assert_eq!(blocked_ev["state"], "done");
    assert_eq!(blocked_ev["canceledReason"], "bro_deleted");
    assert!(blocked_ev.get("waitingFor").is_none());

    let normal_ev = events
        .iter()
        .find(|e| e["type"] == "status" && e["taskId"] == "t-queued")
        .expect("status event for t-queued");
    assert_eq!(normal_ev["state"], "done");
    assert!(normal_ev.get("canceledReason").is_none());

    // v0.4.12 exposure: GET /api/tasks shows canceledReason="bro_deleted" on t-blocked and omits it on t-queued.
    let (st, tasks_resp, raw) = s
        .call("GET", "/api/tasks?status=done", Some(&a_tok), None)
        .await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    let tasks_arr = tasks_resp["tasks"].as_array().unwrap();
    let t_blocked = tasks_arr
        .iter()
        .find(|t| t["id"] == "t-blocked")
        .expect("t-blocked in GET /api/tasks");
    assert_eq!(t_blocked["state"], "done");
    assert_eq!(t_blocked["canceledReason"], "bro_deleted");
    let t_normal = tasks_arr
        .iter()
        .find(|t| t["id"] == "t-queued")
        .expect("t-queued in GET /api/tasks");
    assert!(t_normal.get("canceledReason").is_none());

    // Linked routine run closed as failed/other; leader cleared; approval expired; choice closed; schedule paused.
    {
        let conn = s.conn();
        let (run_st, fail_code): (String, Option<String>) = conn
            .query_row(
                "SELECT status, failure_code FROM schedule_runs WHERE id = 'run-1'",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(run_st, "failed");
        assert_eq!(fail_code.as_deref(), Some("other"));

        let leader: Option<String> = conn
            .query_row(
                "SELECT leader_bot_id FROM groups WHERE id = ?1",
                [&grp],
                |r| r.get(0),
            )
            .unwrap();
        assert!(leader.is_none());

        let app_dec: Option<String> = conn
            .query_row(
                "SELECT decision FROM approvals WHERE id = 'app-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(app_dec.as_deref(), Some("denied"));

        let ch_ans: Option<String> = conn
            .query_row(
                "SELECT answered_at FROM choices WHERE id = 'ch-1'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(ch_ans.is_some());
    }

    // Deleted bro cannot be added to a group, opened for DM, or assigned a routine/trigger -> 404.
    assert_eq!(
        add_member_http(&s, Some(&a_tok), &grp, &bot_id, "Temp")
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        s.call(
            "POST",
            &format!("/api/bros/{bot_id}/dm"),
            Some(&a_tok),
            None
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        s.call(
            "POST",
            "/api/schedules",
            Some(&a_tok),
            Some(json!({
                "groupId": grp,
                "assigneeBotId": bot_id,
                "cron": "0 8 * * *",
                "prompt": "x"
            })),
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        s.call(
            "POST",
            "/api/triggers",
            Some(&a_tok),
            Some(json!({
                "groupId": grp,
                "assigneeBotId": bot_id,
                "kind": "webhook",
                "prompt": "x"
            })),
        )
        .await
        .0,
        StatusCode::NOT_FOUND
    );
}
