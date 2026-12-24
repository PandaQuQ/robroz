//! Wave 1 (`contract-v0.4.4`) backend integration tests:
//! - P0-1: per-conversation memory (`conv:<groupId>`) CRUD, access isolation, and retrieval isolation
//! - P0-2: skill scripts CRUD, validation, 16-script limit, hydration, and SHA-256 read-only materialization
//! - P0-3: cross-session task list (`GET /api/tasks`) filtering, cursor pagination, deepLink, and access isolation

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use http_body_util::BodyExt;
use robroz_contract::{
    CrossSessionTasks, Memories, Memory, SkillScript, SkillScripts, Skills, TaskState,
    SKILL_SCRIPTS_PER_SKILL_MAX, SKILL_SCRIPT_MAX_BYTES,
};
use rusqlite::Connection;
use serde_json::{json, Value};
use tower::ServiceExt;

use crate::users::{insert_for_test, CurrentUser};
use crate::{Host, TENANT_ID};

const ADMIN: &str = "bootstrap-admin";
const ALICE: &str = "user-alice";
const BOB: &str = "user-bob";

struct TempDir(std::path::PathBuf);
impl TempDir {
    fn new(tag: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "robroz-wave1-{tag}-{}-{}",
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

struct TestDb(std::sync::Mutex<Connection>);
impl crate::pump::Db for TestDb {
    fn with<R>(&self, f: impl FnOnce(&Connection) -> R) -> R {
        let conn = self.0.lock().unwrap();
        f(&conn)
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

async fn send(
    app: &axum::Router,
    user: &str,
    method: Method,
    uri: &str,
    body: Option<Value>,
) -> (StatusCode, Value) {
    let mut builder = Request::builder().method(method).uri(uri);
    let payload = match body {
        Some(v) => {
            builder = builder.header("content-type", "application/json");
            Body::from(v.to_string())
        }
        None => Body::empty(),
    };
    let mut req = builder.body(payload).unwrap();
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

fn seed_users_and_groups(db_path: &std::path::Path) -> (String, String, String) {
    let conn = Connection::open(db_path).unwrap();
    insert_for_test(&conn, ALICE, "Alice", "member");
    insert_for_test(&conn, BOB, "Bob", "member");

    // Two groups: g_alice owned by ALICE, g_bob owned by BOB, and a bot ada owned by ALICE.
    let g_alice = "g-alice".to_string();
    let g_bob = "g-bob".to_string();
    let bot_id = "bot-ada".to_string();
    let now = "2026-12-24T10:00:00Z";
    conn.execute(
        "INSERT INTO groups (id, tenant_id, name, created_at, created_by) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![g_alice, TENANT_ID, "Alice Room", now, ALICE],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO groups (id, tenant_id, name, created_at, created_by) VALUES (?1, ?2, ?3, ?4, ?5)",
        rusqlite::params![g_bob, TENANT_ID, "Bob Room", now, BOB],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO bots (id, tenant_id, name, owner_user_id)
         VALUES (?1, ?2, ?3, ?4)",
        rusqlite::params![bot_id, TENANT_ID, "Ada", ALICE],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO memberships (group_id, bot_id) VALUES (?1, ?2)",
        rusqlite::params![g_alice, bot_id],
    )
    .unwrap();
    (g_alice, g_bob, bot_id)
}

// ---- P0-1: Per-conversation memory ----

#[tokio::test]
async fn p0_1_conv_memory_crud_access_and_retrieval_isolation() {
    let (_dir, db_path, host) = temp_host("p01");
    let (g_alice, g_bob, bot_id) = seed_users_and_groups(&db_path);
    let app = host.router();

    // Alice creates a conv memory in her own group.
    let (st, created) = send(
        &app,
        ALICE,
        Method::POST,
        "/api/memories",
        Some(json!({
            "scope": format!("conv:{g_alice}"),
            "kind": "project",
            "text": "Alice room uses PostgreSQL 16"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let m_alice: Memory = serde_json::from_value(created).unwrap();
    assert_eq!(m_alice.scope, format!("conv:{g_alice}"));

    // Bob creates a conv memory in his own group.
    let (st, created_bob) = send(
        &app,
        BOB,
        Method::POST,
        "/api/memories",
        Some(json!({
            "scope": format!("conv:{g_bob}"),
            "kind": "project",
            "text": "Bob secret project uses Erlang"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let m_bob: Memory = serde_json::from_value(created_bob).unwrap();

    // Bob cannot create, list, patch, or delete Alice's conv memory (403).
    let (st, _) = send(
        &app,
        BOB,
        Method::POST,
        "/api/memories",
        Some(json!({
            "scope": format!("conv:{g_alice}"),
            "kind": "project",
            "text": "intruder"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _) = send(
        &app,
        BOB,
        Method::GET,
        &format!("/api/memories?scope=conv:{g_alice}"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _) = send(
        &app,
        BOB,
        Method::PATCH,
        &format!("/api/memories/{}", m_alice.id),
        Some(json!({ "text": "tampered" })),
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    let (st, _) = send(
        &app,
        BOB,
        Method::DELETE,
        &format!("/api/memories/{}", m_alice.id),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::FORBIDDEN);

    // Non-existent group returns 404.
    let (st, _) = send(
        &app,
        ALICE,
        Method::POST,
        "/api/memories",
        Some(json!({
            "scope": "conv:g-does-not-exist",
            "kind": "project",
            "text": "nope"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);

    // Listing all memories as Bob does not leak Alice's conv memory.
    let (st, all_bob_val) = send(&app, BOB, Method::GET, "/api/memories", None).await;
    assert_eq!(st, StatusCode::OK);
    let all_bob: Memories = serde_json::from_value(all_bob_val).unwrap();
    assert!(all_bob.memories.iter().any(|m| m.id == m_bob.id));
    assert!(!all_bob.memories.iter().any(|m| m.id == m_alice.id));

    // Skills still reject conv:<groupId> (400).
    let (st, _) = send(
        &app,
        ALICE,
        Method::POST,
        "/api/skills",
        Some(json!({
            "scope": format!("conv:{g_alice}"),
            "slug": "bad-conv-skill",
            "title": "Bad",
            "instruction": "No"
        })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Prompt & FTS5 retrieval for g_alice includes Alice's conv memory and NEVER Bob's.
    let conn = Connection::open(&db_path).unwrap();
    let hits_alice = crate::memory_retrieval::fts5_rank_ids_in_group(
        &conn,
        &bot_id,
        Some(&g_alice),
        "PostgreSQL Erlang",
    )
    .unwrap();
    assert_eq!(hits_alice, vec![m_alice.id.clone()]);

    let db = TestDb(std::sync::Mutex::new(Connection::open(&db_path).unwrap()));
    let cfg = crate::memory_retrieval::RetrievalConfig::fts5();
    let sec_alice = crate::memory_retrieval::prompt_sections_for_task_in_group(
        &db,
        &bot_id,
        Some(&g_alice),
        "database",
        &cfg,
    )
    .unwrap()
    .unwrap();
    assert!(sec_alice.contains("PostgreSQL 16"));
    assert!(!sec_alice.contains("Erlang"));

    // Alice can forget her own conv memory.
    let (st, _) = send(
        &app,
        ALICE,
        Method::DELETE,
        &format!("/api/memories/{}", m_alice.id),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
}

// ---- P0-2: Skill scripts ----

#[tokio::test]
async fn p0_2_skill_scripts_crud_limits_hydration_and_readonly_mount() {
    let (dir, db_path, host) = temp_host("p02");
    let (g_alice, _g_bob, bot_id) = seed_users_and_groups(&db_path);
    let app = host.router();

    // Create a skill.
    let (st, skill_val) = send(
        &app,
        ADMIN,
        Method::POST,
        "/api/skills",
        Some(json!({
            "scope": "user",
            "slug": "deploy-helper",
            "title": "Deploy Helper",
            "instruction": "Run the helper script."
        })),
    )
    .await;
    assert_eq!(st, StatusCode::CREATED);
    let skill_id = skill_val["id"].as_str().unwrap().to_string();

    // Invalid script name -> 400.
    let (st, err) = send(
        &app,
        ADMIN,
        Method::PUT,
        &format!("/api/skills/{skill_id}/scripts/.hidden.sh"),
        Some(json!({ "runtime": "sh", "content": "echo hi" })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["code"], "bad_skill_script_name");

    // Invalid runtime -> 400.
    let (st, err) = send(
        &app,
        ADMIN,
        Method::PUT,
        &format!("/api/skills/{skill_id}/scripts/run.rb"),
        Some(json!({ "runtime": "ruby", "content": "puts 1" })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["code"], "bad_skill_script_runtime");

    // Oversize content (> 64 KiB) -> 400.
    let big = "a".repeat(SKILL_SCRIPT_MAX_BYTES + 1);
    let (st, err) = send(
        &app,
        ADMIN,
        Method::PUT,
        &format!("/api/skills/{skill_id}/scripts/big.sh"),
        Some(json!({ "runtime": "sh", "content": big })),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(err["code"], "skill_script_too_large");

    // Valid PUT -> 200 with server-computed sha256 & sizeBytes.
    let script_body = "#!/bin/sh\necho hello\n";
    let (st, put_val) = send(
        &app,
        ADMIN,
        Method::PUT,
        &format!("/api/skills/{skill_id}/scripts/run.sh"),
        Some(json!({ "runtime": "sh", "content": script_body })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let saved: SkillScript = serde_json::from_value(put_val).unwrap();
    assert_eq!(saved.meta.name, "run.sh");
    assert_eq!(saved.meta.size_bytes, script_body.len() as u64);
    assert_eq!(saved.meta.sha256, robroz_policy::action_hash(script_body));
    assert_eq!(saved.content, script_body);

    // GET /api/skills/{id}/scripts and GET /api/skills/{id}/scripts/{name}.
    let (st, list_val) = send(
        &app,
        ADMIN,
        Method::GET,
        &format!("/api/skills/{skill_id}/scripts"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let list: SkillScripts = serde_json::from_value(list_val).unwrap();
    assert_eq!(list.scripts.len(), 1);
    assert_eq!(list.scripts[0].name, "run.sh");

    let (st, get_val) = send(
        &app,
        ADMIN,
        Method::GET,
        &format!("/api/skills/{skill_id}/scripts/run.sh"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let got: SkillScript = serde_json::from_value(get_val).unwrap();
    assert_eq!(got.content, script_body);

    // GET /api/skills hydrates Skill.scripts.
    let (st, skills_val) = send(&app, ADMIN, Method::GET, "/api/skills", None).await;
    assert_eq!(st, StatusCode::OK);
    let skills: Skills = serde_json::from_value(skills_val).unwrap();
    let hydrated = skills.skills.iter().find(|s| s.id == skill_id).unwrap();
    assert_eq!(hydrated.scripts.as_ref().unwrap().len(), 1);

    // Enable skill on group, materialize into control_dir, verify read-only & prompt block.
    let (st, _) = send(
        &app,
        ADMIN,
        Method::PUT,
        &format!("/api/groups/{g_alice}/skills/deploy-helper"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT);

    let conn = Connection::open(&db_path).unwrap();
    let kept = crate::skills::kept_for(&conn, &bot_id, &g_alice).unwrap();
    let prompt = crate::skills::prompt_section(&kept).unwrap();
    assert!(prompt.contains("/control/skills/deploy-helper/run.sh"));
    assert!(prompt.contains("requires normal approval"));

    let ctrl = dir.path().join("task-ctrl");
    std::fs::create_dir_all(&ctrl).unwrap();
    let written = crate::skills::materialize_scripts_for_task(&conn, &kept, &ctrl).unwrap();
    assert_eq!(written, 1);
    let mounted = ctrl.join("skills/deploy-helper/run.sh");
    assert_eq!(std::fs::read_to_string(&mounted).unwrap(), script_body);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&mounted).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o444);
    }

    // Tampered DB sha256 fails closed on materialization.
    conn.execute(
        "UPDATE skill_scripts SET sha256 = '0000' WHERE skill_id = ?1 AND name = 'run.sh'",
        [&skill_id],
    )
    .unwrap();
    let kept_tampered = crate::skills::kept_for(&conn, &bot_id, &g_alice).unwrap();
    let err =
        crate::skills::materialize_scripts_for_task(&conn, &kept_tampered, &ctrl).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);

    // Fix sha256 back by re-PUTting, then test 16-script cap (17th -> 409).
    let (st, _) = send(
        &app,
        ADMIN,
        Method::PUT,
        &format!("/api/skills/{skill_id}/scripts/run.sh"),
        Some(json!({ "runtime": "sh", "content": script_body })),
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    for i in 1..SKILL_SCRIPTS_PER_SKILL_MAX {
        let (st, _) = send(
            &app,
            ADMIN,
            Method::PUT,
            &format!("/api/skills/{skill_id}/scripts/s{i}.py"),
            Some(json!({ "runtime": "python", "content": "print(1)" })),
        )
        .await;
        assert_eq!(st, StatusCode::OK);
    }
    let (st, err) = send(
        &app,
        ADMIN,
        Method::PUT,
        &format!("/api/skills/{skill_id}/scripts/overflow.js"),
        Some(json!({ "runtime": "node", "content": "console.log(1)" })),
    )
    .await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(err["code"], "skill_scripts_limit");

    // DELETE removes script (204), second DELETE -> 404.
    let (st, _) = send(
        &app,
        ADMIN,
        Method::DELETE,
        &format!("/api/skills/{skill_id}/scripts/run.sh"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NO_CONTENT);

    let (st, _) = send(
        &app,
        ADMIN,
        Method::DELETE,
        &format!("/api/skills/{skill_id}/scripts/run.sh"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::NOT_FOUND);
}

// ---- P0-3: Cross-session task list & deep links ----

#[tokio::test]
async fn p0_3_cross_session_tasks_filter_cursor_deeplink_and_isolation() {
    let (_dir, db_path, host) = temp_host("p03");
    let (g_alice, g_bob, bot_id) = seed_users_and_groups(&db_path);
    let app = host.router();

    // Seed tasks across Alice's group (3 active + 1 done) and Bob's group (1 active).
    {
        let conn = Connection::open(&db_path).unwrap();
        let rows = [
            (
                "t-a1",
                g_alice.as_str(),
                "queued",
                "Alice task 1",
                "2026-12-24T10:01:00Z",
            ),
            (
                "t-a2",
                g_alice.as_str(),
                "running",
                "Alice task 2",
                "2026-12-24T10:02:00Z",
            ),
            (
                "t-a3",
                g_alice.as_str(),
                "blocked",
                "Alice task 3",
                "2026-12-24T10:03:00Z",
            ),
            (
                "t-a4",
                g_alice.as_str(),
                "done",
                "Alice done",
                "2026-12-24T10:04:00Z",
            ),
            (
                "t-b1",
                g_bob.as_str(),
                "running",
                "Bob secret task",
                "2026-12-24T10:05:00Z",
            ),
        ];
        for (id, gid, state, prompt, ts) in rows {
            conn.execute(
                "INSERT INTO tasks (id, group_id, assignee_bot_id, state, prompt, created_at, updated_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)",
                rusqlite::params![id, gid, bot_id, state, prompt, ts],
            )
            .unwrap();
        }
    }

    // Default active tasks for Alice: only t-a3, t-a2, t-a1 (newest first), no Bob task, no done task.
    let (st, val) = send(&app, ALICE, Method::GET, "/api/tasks", None).await;
    assert_eq!(st, StatusCode::OK);
    let page: CrossSessionTasks = serde_json::from_value(val).unwrap();
    let ids: Vec<&str> = page.tasks.iter().map(|t| t.id.as_str()).collect();
    assert_eq!(ids, vec!["t-a3", "t-a2", "t-a1"]);
    assert_eq!(page.tasks[0].deep_link, "robroz://task/t-a3");
    assert_eq!(page.tasks[0].group_name, "Alice Room");
    assert_eq!(page.tasks[0].assignee_bot_name, "Ada");
    assert_eq!(page.tasks[0].state, TaskState::Blocked);
    assert!(page.next_cursor.is_none());

    // Cursor pagination with limit=2.
    let (st, p1_val) = send(&app, ALICE, Method::GET, "/api/tasks?limit=2", None).await;
    assert_eq!(st, StatusCode::OK);
    let p1: CrossSessionTasks = serde_json::from_value(p1_val).unwrap();
    assert_eq!(p1.tasks.len(), 2);
    assert_eq!(p1.tasks[0].id, "t-a3");
    assert_eq!(p1.tasks[1].id, "t-a2");
    let cursor = p1.next_cursor.expect("should have nextCursor");

    let (st, p2_val) = send(
        &app,
        ALICE,
        Method::GET,
        &format!("/api/tasks?limit=2&cursor={cursor}"),
        None,
    )
    .await;
    assert_eq!(st, StatusCode::OK);
    let p2: CrossSessionTasks = serde_json::from_value(p2_val).unwrap();
    assert_eq!(p2.tasks.len(), 1);
    assert_eq!(p2.tasks[0].id, "t-a1");
    assert!(p2.next_cursor.is_none());

    // Status filter: done only.
    let (st, done_val) = send(&app, ALICE, Method::GET, "/api/tasks?status=done", None).await;
    assert_eq!(st, StatusCode::OK);
    let done: CrossSessionTasks = serde_json::from_value(done_val).unwrap();
    assert_eq!(done.tasks.len(), 1);
    assert_eq!(done.tasks[0].id, "t-a4");

    // Invalid status -> 400.
    let (st, _) = send(&app, ALICE, Method::GET, "/api/tasks?status=bogus", None).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);

    // Bob sees ONLY Bob's task (strict access isolation).
    let (st, bob_val) = send(&app, BOB, Method::GET, "/api/tasks", None).await;
    assert_eq!(st, StatusCode::OK);
    let bob_tasks: CrossSessionTasks = serde_json::from_value(bob_val).unwrap();
    assert_eq!(bob_tasks.tasks.len(), 1);
    assert_eq!(bob_tasks.tasks[0].id, "t-b1");
    assert_eq!(bob_tasks.tasks[0].deep_link, "robroz://task/t-b1");
}
