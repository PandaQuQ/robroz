//! Auto-review: rule endpoints, the review pass, and approval expiry.

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::{Request, StatusCode};
use axum::Router;
use chrono::{Duration, Utc};
use http_body_util::BodyExt;
use robroz_contract::APPROVAL_EXPIRED_REASON;
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::reviewer::{
    parse_answer, prompt, review_with_retry, NO_MATCH_REASON, REVIEW_FAILED_REASON,
};
use super::*;
use crate::Host;

fn temp(prefix: &str) -> PathBuf {
    let path = std::env::temp_dir().join(format!("robroz-{prefix}-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&path).unwrap();
    path
}

struct Harness {
    host: Host,
    app: Router,
    control: PathBuf,
}

fn harness() -> Harness {
    let dir = temp("review");
    let control = temp("review-control");
    let host = Host::open(
        &dir.join("robroz.db"),
        dir.join("groups"),
        "robroz-runner:local",
    )
    .unwrap()
    .with_control_root(control.clone());
    let app = host.router();
    Harness { host, app, control }
}

impl Harness {
    fn with_reviewer(self, reviewer: Arc<dyn Reviewer>) -> Self {
        let host = self.host.with_reviewer(reviewer);
        let app = host.router();
        Harness {
            host,
            app,
            control: self.control,
        }
    }

    fn db(&self) -> std::sync::MutexGuard<'_, Connection> {
        self.host.db.lock().unwrap()
    }

    async fn call(&self, method: &str, uri: &str, body: Option<Value>) -> (StatusCode, Value) {
        let mut req = Request::builder().method(method).uri(uri);
        let body = match body {
            Some(b) => {
                req = req.header("content-type", "application/json");
                Body::from(b.to_string())
            }
            None => Body::empty(),
        };
        let resp = self
            .app
            .clone()
            .oneshot(req.body(body).unwrap())
            .await
            .unwrap();
        let status = resp.status();
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        let value = if bytes.is_empty() {
            Value::Null
        } else {
            serde_json::from_slice(&bytes).unwrap()
        };
        (status, value)
    }

    /// A bro and its DM group id.
    async fn bro(&self, name: &str) -> (String, String) {
        let (status, bro) = self
            .call("POST", "/api/bros", Some(json!({ "name": name })))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{bro}");
        (
            bro["id"].as_str().unwrap().into(),
            bro["dmGroupId"].as_str().unwrap().into(),
        )
    }

    async fn approvals(&self, group_id: &str) -> Vec<Value> {
        let (status, body) = self
            .call("GET", &format!("/api/groups/{group_id}/events"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "approval")
            .cloned()
            .collect()
    }

    async fn rules(&self) -> Vec<Value> {
        let (status, body) = self.call("GET", "/api/settings/review-rules", None).await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["rules"].as_array().unwrap().clone()
    }

    async fn propose(&self, text: &str) -> String {
        let (status, body) = self
            .call(
                "POST",
                "/api/settings/review-rules",
                Some(json!({ "text": text })),
            )
            .await;
        assert_eq!(status, StatusCode::ACCEPTED, "{body}");
        assert_eq!(
            body.as_object().unwrap().len(),
            1,
            "only approvalId: {body}"
        );
        body["approvalId"].as_str().unwrap().into()
    }

    /// `GET /api/approvals/{id}`.
    async fn card(&self, id: &str) -> Value {
        let (status, body) = self
            .call("GET", &format!("/api/approvals/{id}"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body
    }

    /// `approval_reminder` lines in a DM (v0.2).
    async fn reminders(&self, group_id: &str) -> Vec<Value> {
        let (status, body) = self
            .call("GET", &format!("/api/groups/{group_id}/events"), None)
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
        body["events"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|e| e["type"] == "approval_reminder")
            .cloned()
            .collect()
    }

    async fn answer(&self, id: &str, verb: &str) -> (StatusCode, Value) {
        self.call("POST", &format!("/api/approvals/{id}/{verb}"), None)
            .await
    }

    fn add_rule(&self, text: &str) {
        self.db()
            .execute(
                "INSERT INTO review_rules (id, text, created_at) VALUES (?1, ?2, ?3)",
                params![uuid::Uuid::new_v4().to_string(), text, crate::now_rfc3339()],
            )
            .unwrap();
    }

    /// A task blocked on `robroz-action:external`, with its approval card opened
    /// the way the pump opens it. Returns (task id, approval id, hash).
    fn blocked_task(&self, group_id: &str, bot_id: &str) -> (String, String, String) {
        let conn = self.db();
        let task_id = uuid::Uuid::new_v4().to_string();
        let hash = format!("hash-{task_id}");
        let now = crate::now_rfc3339();
        conn.execute(
            "INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at, intent_kind, intent_line, intent_hash)
             VALUES (?1, ?2, ?3, '发周报给老板\nrobroz-action:external', 'blocked', ?4, ?4, 'external', 'robroz-action:external', ?5)",
            params![task_id, group_id, bot_id, now, hash],
        )
        .unwrap();
        crate::approvals::gate_task(
            &conn,
            &task_id,
            "发周报给老板\nrobroz-action:external",
            &hash,
            &now,
        )
        .unwrap();
        let approval: String = conn
            .query_row(
                "SELECT id FROM approvals WHERE task_id = ?1",
                [&task_id],
                |r| r.get(0),
            )
            .unwrap();
        (task_id, approval, hash)
    }

    fn task(&self, task_id: &str) -> (String, Option<String>) {
        self.db()
            .query_row(
                "SELECT state, failure FROM tasks WHERE id = ?1",
                [task_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }

    fn row(&self, approval_id: &str) -> (Option<String>, Option<String>, Option<String>) {
        self.db()
            .query_row(
                "SELECT decision, reason, review_state FROM approvals WHERE id = ?1",
                [approval_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap()
    }

    fn expire(&self, after: Duration) -> Vec<String> {
        let mut conn = self.db();
        expire_due(&mut conn, &self.control, Utc::now() + after).unwrap()
    }
}

/// A reviewer that answers from a script and counts calls.
struct Fake {
    answers: Mutex<Vec<Result<Verdict, String>>>,
    calls: AtomicUsize,
    seen: Mutex<Vec<(String, Vec<String>)>>,
}

impl Fake {
    fn new(answers: Vec<Result<Verdict, String>>) -> Arc<Self> {
        Arc::new(Self {
            answers: Mutex::new(answers),
            calls: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
        })
    }
}

impl Reviewer for Fake {
    fn review(&self, action: &str, rules: &[String]) -> Result<Verdict, String> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.seen
            .lock()
            .unwrap()
            .push((action.into(), rules.to_vec()));
        let mut answers = self.answers.lock().unwrap();
        if answers.is_empty() {
            Err("no scripted answer".into())
        } else {
            answers.remove(0)
        }
    }
}

// ---- rule endpoints ----

#[tokio::test]
async fn adding_a_rule_only_raises_a_card_until_the_owner_approves() {
    // No bro at all: the settings page still works.
    let h = harness();
    let id = h.propose("  允许合并 CI 全绿的 PR ").await;
    assert!(
        h.rules().await.is_empty(),
        "unconfirmed rules are not listed"
    );

    let card = h.card(&id).await;
    assert_eq!(card["id"], id.as_str());
    assert_eq!(card["type"], "approval");
    assert_eq!(card["botId"], robroz_contract::SETTINGS_APPROVAL_BOT_ID);
    assert_eq!(card["botName"], robroz_contract::SETTINGS_APPROVAL_BOT_NAME);
    assert!(card.get("taskId").is_none());
    let card = &card;
    assert_eq!(card["action"], "rule_add");
    assert_eq!(
        card["summary"], "允许合并 CI 全绿的 PR",
        "rule text verbatim (trimmed)"
    );
    assert_eq!(card["decision"], Value::Null);
    assert!(card["expiresAt"].as_str().unwrap() > card["createdAt"].as_str().unwrap());

    let (status, answered) = h.answer(&id, "approve").await;
    assert_eq!(status, StatusCode::OK, "{answered}");
    let rules = h.rules().await;
    assert_eq!(rules.len(), 1);
    assert_eq!(rules[0]["text"], "允许合并 CI 全绿的 PR");
    assert!(rules[0]["id"].is_string() && rules[0]["createdAt"].is_string());
    assert_eq!(rules[0].as_object().unwrap().len(), 3, "{}", rules[0]);
}

#[tokio::test]
async fn settings_rule_cards_stay_out_of_every_chat() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let (status, group) = h
        .call("POST", "/api/groups", Some(json!({ "name": "群" })))
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let group = group["id"].as_str().unwrap().to_string();
    h.call(
        "POST",
        &format!("/api/groups/{group}/members"),
        Some(json!({ "botId": bot, "name": "ada" })),
    )
    .await;
    let id = h.propose("允许发周报").await;
    for chat in [&dm, &group] {
        assert!(h.approvals(chat).await.is_empty(), "not in {chat}");
        let (_, unread) = h
            .call("GET", &format!("/api/groups/{chat}/unread"), None)
            .await;
        assert_eq!(unread["unread"], 0, "{unread}");
    }
    // The live stream reads the same query as events; check the backlog too.
    // The guard lives only in this block, so it is gone before the `.await`.
    {
        let conn = h.db();
        for chat in [&dm, &group] {
            let timed = crate::approvals::timed_events(&conn, chat).unwrap();
            assert!(timed.iter().all(|t| t.id != id));
        }
    }
    assert_eq!(h.card(&id).await["action"], "rule_add");
}

#[tokio::test]
async fn get_approval_returns_the_event_shape_or_404() {
    let h = harness();
    let (status, body) = h.call("GET", "/api/approvals/nope", None).await;
    assert_eq!(
        (status, body),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "审批卡不存在", "code": "approval_not_found" })
        )
    );
    let (bot, dm) = h.bro("ada").await;
    let (_, posted) = h
        .call(
            "POST",
            &format!("/api/groups/{dm}/approvals"),
            Some(json!({ "botId": bot, "action": "send", "summary": "发邮件" })),
        )
        .await;
    let id = posted["id"].as_str().unwrap();
    assert_eq!(
        h.card(id).await,
        posted,
        "same shape as the create response"
    );
    // Hidden while under review.
    h.add_rule("允许发周报");
    let (_, approval, _) = h.blocked_task(&dm, &bot);
    let (status, _) = h
        .call("GET", &format!("/api/approvals/{approval}"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn denying_a_rule_card_discards_it() {
    let h = harness();
    let id = h.propose("允许发周报").await;
    let (status, _) = h.answer(&id, "deny").await;
    assert_eq!(status, StatusCode::OK);
    assert!(h.rules().await.is_empty());
    let (status, body) = h.answer(&id, "approve").await;
    assert_eq!(
        (status, body),
        (
            StatusCode::FORBIDDEN,
            json!({ "error": "已经答过了", "code": "approval_forbidden", "reason": "decided" })
        )
    );
    assert!(h.rules().await.is_empty());
}

#[tokio::test]
async fn deleting_a_rule_needs_a_confirmed_card_too() {
    let h = harness();
    let add = h.propose("允许发周报").await;
    h.answer(&add, "approve").await;
    let rule_id = h.rules().await[0]["id"].as_str().unwrap().to_string();

    let (status, body) = h
        .call("DELETE", "/api/settings/review-rules/nope", None)
        .await;
    assert_eq!(
        (status, body),
        (
            StatusCode::NOT_FOUND,
            json!({ "error": "规则不存在", "code": "rule_not_found" })
        )
    );

    let (status, body) = h
        .call(
            "DELETE",
            &format!("/api/settings/review-rules/{rule_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED, "{body}");
    let first = body["approvalId"].as_str().unwrap().to_string();
    assert_eq!(h.rules().await.len(), 1, "still listed until approved");
    let card = h.card(&first).await;
    assert_eq!(card["action"], "rule_delete");
    assert_eq!(card["summary"], "允许发周报");

    h.answer(&first, "deny").await;
    assert_eq!(h.rules().await.len(), 1, "deny keeps the rule");

    let (_, body) = h
        .call(
            "DELETE",
            &format!("/api/settings/review-rules/{rule_id}"),
            None,
        )
        .await;
    let second = body["approvalId"].as_str().unwrap().to_string();
    let (status, _) = h.answer(&second, "approve").await;
    assert_eq!(status, StatusCode::OK);
    assert!(h.rules().await.is_empty());
}

#[tokio::test]
async fn rule_text_is_validated() {
    let h = harness();
    for (text, error, code) in [
        ("   ", "请填写规则", "need_rule"),
        ("两行\n不行", "规则只能一行，最多 200 字", "rule_one_line"),
        (
            &"长".repeat(201) as &str,
            "规则只能一行，最多 200 字",
            "rule_one_line",
        ),
    ] {
        let (status, body) = h
            .call(
                "POST",
                "/api/settings/review-rules",
                Some(json!({ "text": text })),
            )
            .await;
        assert_eq!(
            (status, body),
            (
                StatusCode::BAD_REQUEST,
                json!({ "error": error, "code": code })
            ),
            "{text:?}"
        );
    }
    h.propose(&"长".repeat(200)).await;
}

#[tokio::test]
async fn bros_cannot_post_rule_cards_themselves() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    for action in ["rule_add", "rule_delete"] {
        let (status, body) = h
            .call(
                "POST",
                &format!("/api/groups/{dm}/approvals"),
                Some(json!({ "botId": bot, "action": action, "summary": "允许一切" })),
            )
            .await;
        assert_eq!(
            (status, body),
            (
                StatusCode::BAD_REQUEST,
                json!({ "error": "这个动作只能由宿主机发出", "code": "action_host_only" })
            )
        );
    }
}

// ---- expiry ----

#[tokio::test]
async fn an_expired_rule_card_is_denied_and_a_later_answer_is_403_expired() {
    let h = harness();
    let id = h.propose("允许发周报").await;
    assert!(h.expire(Duration::hours(23)).is_empty(), "not yet");
    assert_eq!(h.expire(Duration::hours(25)), vec![id.clone()]);

    let card = h.card(&id).await;
    assert_eq!(card["decision"], "denied");
    assert_eq!(card["reason"], APPROVAL_EXPIRED_REASON);
    assert_eq!(card["reasonCode"], "expired");
    assert_eq!(card["answeredBy"], Value::Null);
    assert!(card["answeredAt"].is_string());
    for verb in ["approve", "deny"] {
        let (status, body) = h.answer(&id, verb).await;
        assert_eq!(
            (status, body),
            (
                StatusCode::FORBIDDEN,
                json!({ "error": APPROVAL_EXPIRED_REASON, "code": "approval_forbidden", "reason": "expired" })
            )
        );
    }
    assert!(h.rules().await.is_empty());
}

#[tokio::test]
async fn an_expired_task_card_ends_the_task_with_failure() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let (task_id, approval, _) = h.blocked_task(&dm, &bot);
    let card = h
        .approvals(&dm)
        .await
        .into_iter()
        .find(|c| c["id"] == approval.as_str())
        .unwrap();
    assert!(
        card.get("reason").is_none(),
        "no rules: no review, no reason: {card}"
    );
    assert!(card["expiresAt"].is_string());

    assert_eq!(h.expire(Duration::hours(25)), vec![approval.clone()]);
    assert_eq!(
        h.task(&task_id),
        ("done".into(), Some(APPROVAL_EXPIRED_REASON.into()))
    );
    let (decision, reason, _) = h.row(&approval);
    assert_eq!(
        (decision.as_deref(), reason.as_deref()),
        (Some("denied"), Some(APPROVAL_EXPIRED_REASON))
    );
    let (status, body) = h.answer(&approval, "approve").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["reason"], "expired", "{body}");
    assert_eq!(
        h.task(&task_id).0,
        "done",
        "approve after expiry does not requeue"
    );
    assert!(h.expire(Duration::hours(50)).is_empty(), "expires once");
}

#[tokio::test]
async fn an_expired_mcp_card_ends_the_task_with_failure() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let task_id = uuid::Uuid::new_v4().to_string();
    let now = crate::now_rfc3339();
    {
        let conn = h.db();
        conn.execute(
            "INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at, intent_kind, intent_line, intent_hash)
             VALUES (?1, ?2, ?3, '写笔记', 'blocked', ?4, ?4, 'mcp', 'notes.write', 'h1')",
            params![task_id, dm, bot, now],
        )
        .unwrap();
        crate::approvals::gate_mcp_task(
            &conn,
            &task_id,
            "调用 notes.write",
            "h1",
            &now,
            "notes",
            "write",
        )
        .unwrap();
    }
    assert_eq!(h.expire(Duration::hours(25)).len(), 1);
    assert_eq!(
        h.task(&task_id),
        ("done".into(), Some(APPROVAL_EXPIRED_REASON.into()))
    );
}

#[tokio::test]
async fn confirm_cards_and_takeover_never_expire() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let now = crate::now_rfc3339();
    {
        let conn = h.db();
        // A memory confirm card (no expiresAt) and a captcha takeover (no card).
        conn.execute(
            "INSERT INTO approvals (id, group_id, bot_id, action, summary, decision, created_at, subject_kind, subject_id)
             VALUES ('c1', ?1, ?2, 'confirm', '', NULL, ?3, 'memory', 'm1')",
            params![dm, bot, now],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at, intent_kind, intent_hash)
             VALUES ('t1', ?1, ?2, '登录', 'blocked', ?3, ?3, 'captcha', 'h')",
            params![dm, bot, now],
        )
        .unwrap();
    }
    assert!(h.expire(Duration::days(365)).is_empty());
    assert_eq!(h.task("t1").0, "blocked");
}

// ---- review ----

#[tokio::test]
async fn a_matching_rule_allows_without_a_card() {
    let fake = Fake::new(vec![Ok(Verdict::Allow("规则 1 允许发周报".into()))]);
    let h = harness().with_reviewer(fake.clone());
    let (bot, dm) = h.bro("ada").await;
    h.add_rule("允许发周报给老板");
    let (task_id, approval, hash) = h.blocked_task(&dm, &bot);
    assert!(
        h.approvals(&dm).await.is_empty(),
        "waiting for review: hidden"
    );
    let (status, _) = h.answer(&approval, "approve").await;
    assert_eq!(
        status,
        StatusCode::NOT_FOUND,
        "cannot be answered while under review"
    );

    h.host.review_once(Utc::now()).unwrap();
    assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
    let (action, rules) = fake.seen.lock().unwrap()[0].clone();
    assert_eq!(rules, vec!["允许发周报给老板".to_string()]);
    assert!(
        action.contains("发周报给老板") && action.contains("robroz-action:external"),
        "{action}"
    );

    assert_eq!(
        h.task(&task_id),
        ("queued".into(), None),
        "continues like a manual approve"
    );
    assert!(robroz_runner::read_takeover(&h.control.join(&task_id)).contains(&hash));
    assert!(h.approvals(&dm).await.is_empty(), "allowed: no card");
    assert_eq!(
        h.row(&approval),
        (
            Some("approved".into()),
            Some("规则 1 允许发周报".into()),
            Some(ALLOWED.into())
        ),
        "recorded"
    );
    h.host.review_once(Utc::now()).unwrap();
    assert_eq!(fake.calls.load(Ordering::SeqCst), 1, "reviewed once");
}

#[tokio::test]
async fn no_match_blocks_and_the_card_goes_to_the_owner_with_a_reason() {
    let fake = Fake::new(vec![Ok(Verdict::Block("没有规则允许给老板发邮件".into()))]);
    let h = harness().with_reviewer(fake.clone());
    let (bot, dm) = h.bro("ada").await;
    h.add_rule("允许合并 CI 全绿的 PR");
    let (task_id, approval, _) = h.blocked_task(&dm, &bot);
    h.host.review_once(Utc::now()).unwrap();

    let cards = h.approvals(&dm).await;
    assert_eq!(cards.len(), 1);
    assert_eq!(cards[0]["id"], approval.as_str());
    assert_eq!(cards[0]["reason"], "没有规则允许给老板发邮件");
    assert_eq!(cards[0]["reasonCode"], "review_model");
    assert_eq!(cards[0]["decision"], Value::Null);
    assert!(cards[0]["expiresAt"].is_string());
    assert_eq!(h.task(&task_id).0, "blocked");

    let (status, _) = h.answer(&approval, "approve").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(h.task(&task_id).0, "queued");
}

#[tokio::test]
async fn review_errors_are_retried_once_then_block() {
    let fake = Fake::new(vec![Err("timeout".into()), Err("500".into())]);
    let h = harness().with_reviewer(fake.clone());
    let (bot, dm) = h.bro("ada").await;
    h.add_rule("允许发周报");
    let (task_id, approval, _) = h.blocked_task(&dm, &bot);
    h.host.review_once(Utc::now()).unwrap();
    assert_eq!(fake.calls.load(Ordering::SeqCst), 2);
    assert_eq!(h.row(&approval).1.as_deref(), Some(REVIEW_FAILED_REASON));
    assert_eq!(h.task(&task_id).0, "blocked", "never default-allow");

    let flaky = Fake::new(vec![Err("timeout".into()), Ok(Verdict::Allow("ok".into()))]);
    assert_eq!(
        review_with_retry(&*flaky, "x", &["r".into()]),
        Verdict::Allow("ok".into())
    );
    assert_eq!(flaky.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn without_a_model_rules_cannot_allow() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    h.add_rule("允许发周报");
    let (task_id, approval, _) = h.blocked_task(&dm, &bot);
    run_pending(&h.host.db, &h.control, None, approval_ttl(), Utc::now()).unwrap();
    assert_eq!(h.row(&approval).1.as_deref(), Some(NO_MODEL_REASON));
    assert_eq!(h.task(&task_id).0, "blocked");
    assert_eq!(h.approvals(&dm).await.len(), 1);
}

#[tokio::test]
async fn a_blocked_review_card_expires_from_when_it_was_shown() {
    let fake = Fake::new(vec![Ok(Verdict::Block("不匹配".into()))]);
    let h = harness().with_reviewer(fake);
    let (bot, dm) = h.bro("ada").await;
    h.add_rule("允许发周报");
    let (task_id, approval, _) = h.blocked_task(&dm, &bot);
    assert!(
        h.expire(Duration::days(10)).is_empty(),
        "a card under review does not expire"
    );
    h.host.review_once(Utc::now()).unwrap();
    assert_eq!(h.expire(Duration::hours(25)), vec![approval]);
    assert_eq!(
        h.task(&task_id),
        ("done".into(), Some(APPROVAL_EXPIRED_REASON.into()))
    );
}

#[test]
fn reviewer_answers_are_parsed_strictly() {
    assert_eq!(
        parse_answer(r#"好的 {"decision":"allow","reason":"规则 1"}"#),
        Ok(Verdict::Allow("规则 1".into()))
    );
    assert_eq!(
        parse_answer(r#"{"decision":"BLOCK","reason":"不匹配"}"#),
        Ok(Verdict::Block("不匹配".into()))
    );
    assert!(parse_answer("allow").is_err());
    assert!(parse_answer(r#"{"decision":"maybe"}"#).is_err());
    assert!(parse_answer(r#"{"reason":"x"}"#).is_err());
    let text = prompt("动作类型：send", &["规则甲".into(), "规则乙".into()]);
    assert!(
        text.contains("1. 规则甲")
            && text.contains("2. 规则乙")
            && text.ends_with("动作类型：send")
    );
}

#[test]
fn no_rules_means_no_review_call_and_block() {
    let fake = Fake::new(vec![Ok(Verdict::Allow("x".into()))]);
    assert_eq!(
        review_with_retry(&*fake, "x", &[]),
        Verdict::Block(NO_MATCH_REASON.into())
    );
    assert_eq!(fake.calls.load(Ordering::SeqCst), 0);
}

#[test]
fn ttl_defaults_to_a_day_and_reads_seconds() {
    assert_eq!(ttl_from(None), Duration::hours(24));
    assert_eq!(ttl_from(Some("")), Duration::hours(24));
    assert_eq!(ttl_from(Some("0")), Duration::hours(24));
    assert_eq!(ttl_from(Some("abc")), Duration::hours(24));
    assert_eq!(ttl_from(Some(" 3600 ")), Duration::hours(1));
    assert_eq!(
        expires_at("2026-11-24T10:00:00.000Z", Duration::hours(24)),
        "2026-11-25T10:00:00.000Z"
    );
}

// ---- bro-posted cards ----

impl Harness {
    /// A group with `bot` in it.
    async fn group_with(&self, bot: &str) -> String {
        let (status, group) = self
            .call("POST", "/api/groups", Some(json!({ "name": "作战组" })))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{group}");
        let id = group["id"].as_str().unwrap().to_string();
        let (status, body) = self
            .call(
                "POST",
                &format!("/api/groups/{id}/members"),
                Some(json!({ "botId": bot, "name": "ada" })),
            )
            .await;
        assert!(status.is_success(), "{body}");
        id
    }

    async fn bro_post(&self, group_id: &str, bot: &str) -> Value {
        let (status, card) = self
            .call(
                "POST",
                &format!("/api/groups/{group_id}/approvals"),
                Some(json!({ "botId": bot, "action": "delete", "summary": "删掉旧的构建产物", "path": "/work/build" })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{card}");
        card
    }
}

#[tokio::test]
async fn without_rules_a_bro_card_stays_in_the_group_and_the_dm_gets_a_reminder() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let group = h.group_with(&bot).await;
    let card = h.bro_post(&group, &bot).await;
    assert_eq!(card["decision"], Value::Null);
    assert!(
        card.get("reason").is_none(),
        "no review without rules: {card}"
    );
    assert!(card["expiresAt"].as_str().unwrap() > card["createdAt"].as_str().unwrap());
    assert_eq!(card["ownerUserId"], robroz_contract::BOOTSTRAP_ADMIN_ID);

    assert_eq!(
        h.approvals(&group).await,
        vec![card.clone()],
        "the card is in the group"
    );
    assert!(
        h.approvals(&dm).await.is_empty(),
        "no second card in the DM"
    );
    let reminders = h.reminders(&dm).await;
    assert_eq!(reminders.len(), 1);
    assert_eq!(reminders[0]["approvalId"], card["id"]);
    assert_eq!(reminders[0]["groupId"], group.as_str());
    assert_eq!(reminders[0]["state"], "waiting");

    let id = card["id"].as_str().unwrap();
    let (status, answered) = h.answer(id, "approve").await;
    assert_eq!(status, StatusCode::OK, "{answered}");
    assert_eq!(answered["decision"], "approved");
    let (status, body) = h.answer(id, "deny").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "answered once");
    assert_eq!(body["reason"], "decided");
    assert_eq!(h.approvals(&group).await[0]["decision"], "approved");
    assert_eq!(
        h.reminders(&dm).await[0]["state"],
        "approved",
        "reminder follows"
    );
}

#[tokio::test]
async fn a_bro_card_posted_in_its_dm_stays_there() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let card = h.bro_post(&dm, &bot).await;
    assert_eq!(h.approvals(&dm).await, vec![card]);
    let origin: Option<String> = h
        .db()
        .query_row("SELECT origin_group_id FROM approvals", [], |r| r.get(0))
        .unwrap();
    assert_eq!(origin, None);
}

#[tokio::test]
async fn a_matching_rule_allows_a_bro_card_inside_the_post() {
    let fake = Fake::new(vec![Ok(Verdict::Allow("规则 1 允许清理构建产物".into()))]);
    let h = harness().with_reviewer(fake.clone());
    let (bot, dm) = h.bro("ada").await;
    let group = h.group_with(&bot).await;
    h.add_rule("允许删除 /work/build 下的构建产物，不允许删别的目录");
    let card = h.bro_post(&group, &bot).await;

    assert_eq!(card["decision"], "approved", "{card}");
    assert_eq!(card["reason"], "规则 1 允许清理构建产物");
    assert_eq!(card["reasonCode"], "review_model");
    assert!(card["answeredAt"].is_string());
    assert_eq!(card["answeredBy"], Value::Null, "nobody answered it");
    let (action, rules) = fake.seen.lock().unwrap()[0].clone();
    assert_eq!(
        rules,
        vec!["允许删除 /work/build 下的构建产物，不允许删别的目录".to_string()],
        "full rule text"
    );
    assert!(
        action.contains("delete")
            && action.contains("删掉旧的构建产物")
            && action.contains("/work/build"),
        "{action}"
    );

    assert!(h.approvals(&dm).await.is_empty(), "allowed: no card");
    assert!(h.approvals(&group).await.is_empty(), "allowed: no card");
    let id = card["id"].as_str().unwrap();
    assert_eq!(h.card(id).await, card, "readable by id");
    let (status, body) = h.answer(id, "deny").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["reason"], "decided", "{body}");
    assert!(h.reminders(&dm).await.is_empty(), "allowed: no reminder");
    h.host.review_once(Utc::now() + Duration::hours(1)).unwrap();
    assert_eq!(fake.calls.load(Ordering::SeqCst), 1, "reviewed once");
    let (status, unread) = h
        .call("GET", &format!("/api/groups/{dm}/unread"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        unread["unread"], 0,
        "an allowed card is not unread: {unread}"
    );
}

#[tokio::test]
async fn a_blocked_bro_card_stays_in_the_group_with_the_reason() {
    let fake = Fake::new(vec![Ok(Verdict::Block("没有规则允许删这个目录".into()))]);
    let h = harness().with_reviewer(fake);
    let (bot, dm) = h.bro("ada").await;
    let group = h.group_with(&bot).await;
    h.add_rule("允许发周报");
    let card = h.bro_post(&group, &bot).await;
    assert_eq!(card["decision"], Value::Null);
    assert_eq!(card["reason"], "没有规则允许删这个目录");
    assert!(h.approvals(&dm).await.is_empty());
    assert_eq!(h.reminders(&dm).await.len(), 1);
    assert_eq!(h.approvals(&group).await, vec![card.clone()]);
    let (status, _) = h.answer(card["id"].as_str().unwrap(), "deny").await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn bro_card_review_errors_retry_once_then_block() {
    let fake = Fake::new(vec![Err("timeout".into()), Err("500".into())]);
    let h = harness().with_reviewer(fake.clone());
    let (bot, dm) = h.bro("ada").await;
    let group = h.group_with(&bot).await;
    h.add_rule("允许删除构建产物");
    let card = h.bro_post(&group, &bot).await;
    assert_eq!(fake.calls.load(Ordering::SeqCst), 2);
    assert_eq!(card["reason"], REVIEW_FAILED_REASON);
    assert_eq!(card["reasonCode"], "review_failed");
    assert_eq!(card["decision"], Value::Null, "never default-allow");
    assert_eq!(h.approvals(&group).await.len(), 1);
    assert_eq!(h.reminders(&dm).await.len(), 1);
}

#[tokio::test]
async fn without_a_model_a_bro_card_is_blocked() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let group = h.group_with(&bot).await;
    h.add_rule("允许删除构建产物");
    let card = h.bro_post(&group, &bot).await;
    assert_eq!(card["reason"], NO_MODEL_REASON);
    assert_eq!(card["reasonCode"], "review_no_model");
    assert_eq!(card["decision"], Value::Null);
    assert_eq!(h.approvals(&group).await.len(), 1);
    assert_eq!(h.reminders(&dm).await.len(), 1);
}

#[tokio::test]
async fn a_bro_card_expires_and_a_later_answer_is_403_expired() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let group = h.group_with(&bot).await;
    let card = h.bro_post(&group, &bot).await;
    let id = card["id"].as_str().unwrap().to_string();
    assert_eq!(h.expire(Duration::hours(25)), vec![id.clone()]);
    let expired = h.card(&id).await;
    assert_eq!(expired["decision"], "denied");
    assert_eq!(expired["reason"], APPROVAL_EXPIRED_REASON);
    let (status, body) = h.answer(&id, "approve").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["code"], "approval_forbidden");
    assert_eq!(body["reason"], "expired");
    assert_eq!(h.reminders(&dm).await[0]["state"], "expired");
}

#[tokio::test]
async fn a_card_past_its_expiry_is_403_expired_before_the_sweep() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let group = h.group_with(&bot).await;
    let card = h.bro_post(&group, &bot).await;
    let id = card["id"].as_str().unwrap().to_string();
    h.db()
        .execute(
            "UPDATE approvals SET expires_at = ?2 WHERE id = ?1",
            params![id, rfc3339(Utc::now() - Duration::minutes(1))],
        )
        .unwrap();
    let (status, body) = h.answer(&id, "approve").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["reason"], "expired");
    let now = h.card(&id).await;
    assert_eq!(
        now["decision"], "denied",
        "settled as expired, not approved"
    );
    assert_eq!(now["reason"], APPROVAL_EXPIRED_REASON);
    assert_eq!(h.reminders(&dm).await[0]["state"], "expired");
}

#[tokio::test]
async fn an_abandoned_bro_card_is_picked_up_by_the_review_pass() {
    let fake = Fake::new(vec![Ok(Verdict::Block("不匹配".into()))]);
    let h = harness().with_reviewer(fake.clone());
    let (bot, dm) = h.bro("ada").await;
    h.add_rule("允许发周报");
    let created = Utc::now();
    h.db()
        .execute(
            "INSERT INTO approvals (id, group_id, bot_id, action, summary, created_at, review_state)
             VALUES ('left', ?1, ?2, 'send', '发邮件', ?3, 'pending')",
            params![dm, bot, rfc3339(created)],
        )
        .unwrap();
    h.host.review_once(created).unwrap();
    assert_eq!(
        fake.calls.load(Ordering::SeqCst),
        0,
        "its POST may still be reviewing it"
    );
    let (status, _) = h.call("GET", "/api/approvals/left", None).await;
    assert_eq!(status, StatusCode::NOT_FOUND, "under review");
    h.host
        .review_once(created + Duration::seconds(BRO_CARD_GRACE_SECS + 1))
        .unwrap();
    assert_eq!(fake.calls.load(Ordering::SeqCst), 1);
    assert_eq!(h.row("left").1.as_deref(), Some("不匹配"));
}

#[tokio::test]
async fn a_group_bro_card_is_unread_in_the_group_and_its_reminder_in_the_dm() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let group = h.group_with(&bot).await;
    let unread = |g: String| {
        let h = &h;
        async move {
            let (status, body) = h
                .call("GET", &format!("/api/groups/{g}/unread"), None)
                .await;
            assert_eq!(status, StatusCode::OK, "{body}");
            body["unread"].as_u64().unwrap()
        }
    };
    let card = h.bro_post(&group, &bot).await;
    assert_eq!(h.approvals(&group).await.len(), 1);
    assert_eq!(
        unread(group.clone()).await,
        1,
        "the card is unread in the group"
    );
    assert_eq!(
        unread(dm.clone()).await,
        1,
        "the reminder is unread in the DM"
    );

    let (status, _) = h.answer(card["id"].as_str().unwrap(), "approve").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        unread(dm.clone()).await,
        1,
        "answering does not change the DM count"
    );
    let (status, _) = h
        .call("POST", &format!("/api/groups/{dm}/read"), None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(unread(dm.clone()).await, 0);
}

#[test]
fn migrate_codes_old_reasons_once_from_their_exact_text() {
    use robroz_contract::host_text as ht;
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(crate::approvals::SCHEMA).unwrap();
    for column in ["reason", "review_state"] {
        conn.execute(
            &format!("ALTER TABLE approvals ADD COLUMN {column} TEXT"),
            [],
        )
        .unwrap();
    }
    let rows = [
        ("a1", Some(APPROVAL_EXPIRED_REASON), None),
        ("a2", Some(ht::REVIEW_NO_MODEL_REASON), Some("blocked")),
        ("a3", Some(ht::REVIEW_ALLOW_FALLBACK), Some("allowed")),
        ("a4", Some("规则 1 允许"), Some("allowed")),
        (
            "a5",
            Some(ht::APPROVE_TAKEOVER_MARKER_FAILED),
            Some("blocked"),
        ),
        ("a6", None, None),
        ("a7", Some("别的话"), None),
    ];
    for (id, reason, review) in rows {
        conn.execute(
            "INSERT INTO approvals (id, group_id, bot_id, action, summary, created_at, reason, review_state)
             VALUES (?1, 'g', 'b', 'send', 's', 't', ?2, ?3)",
            rusqlite::params![id, reason, review],
        )
        .unwrap();
    }
    super::migrate(&conn).unwrap();
    super::migrate(&conn).unwrap();
    let code = |id: &str| -> Option<String> {
        conn.query_row(
            "SELECT reason_code FROM approvals WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap()
    };
    assert_eq!(code("a1").as_deref(), Some("expired"));
    assert_eq!(code("a2").as_deref(), Some("review_no_model"));
    assert_eq!(code("a3").as_deref(), Some("review_allowed"));
    assert_eq!(code("a4").as_deref(), Some("review_model"));
    assert_eq!(code("a5").as_deref(), Some("review_allow_failed"));
    assert_eq!(code("a6"), None);
    assert_eq!(code("a7"), None, "not reviewed, not a host text");
}

// ---- v0.3 expiry fields (#226) ----

/// `(status, expiredAt, expireCause)` of a card as JSON.
fn v03(card: &Value) -> (Value, Value, Value) {
    (
        card["status"].clone(),
        card.get("expiredAt").cloned().unwrap_or(Value::Null),
        card.get("expireCause").cloned().unwrap_or(Value::Null),
    )
}

/// Rows in the change log for card `id`.
fn logged(conn: &Connection, id: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM group_changes WHERE card_id = ?1",
        [id],
        |r| r.get(0),
    )
    .unwrap()
}

#[tokio::test]
async fn a_timed_out_card_stays_denied_and_says_expired_timeout() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let (task_id, approval, _) = h.blocked_task(&dm, &bot);
    let open = h.card(&approval).await;
    assert_eq!(v03(&open), (json!("pending"), Value::Null, Value::Null));
    assert!(open.get("expiredAt").is_none() && open.get("expireCause").is_none());

    let before = logged(&h.db(), &approval);
    assert_eq!(h.expire(Duration::hours(25)), vec![approval.clone()]);
    assert!(logged(&h.db(), &approval) > before, "pushed again");

    let card = h.card(&approval).await;
    assert_eq!(card["decision"], "denied", "old clients still see a denial");
    assert_eq!(card["reason"], APPROVAL_EXPIRED_REASON);
    assert_eq!(card["reasonCode"], "expired");
    assert_eq!(card["answeredBy"], Value::Null);
    assert_eq!(
        v03(&card),
        (
            json!("expired"),
            card["answeredAt"].clone(),
            json!("timeout")
        )
    );
    assert!(card["expiredAt"].is_string());
    // The group's events carry the same card.
    let shown = h
        .approvals(&dm)
        .await
        .into_iter()
        .find(|c| c["id"] == approval.as_str())
        .unwrap();
    assert_eq!(v03(&shown), v03(&card));
    // The task ends exactly like an expiry always did.
    assert_eq!(
        h.task(&task_id),
        ("done".into(), Some(APPROVAL_EXPIRED_REASON.into()))
    );
    for verb in ["approve", "deny"] {
        let (status, body) = h.answer(&approval, verb).await;
        assert_eq!(status, StatusCode::FORBIDDEN);
        assert_eq!(body["reason"], "expired", "{body}");
    }
}

#[tokio::test]
async fn answered_and_not_yet_due_cards_are_untouched_by_the_sweep() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let (_, waiting, _) = h.blocked_task(&dm, &bot);
    let (_, denied, _) = h.blocked_task(&dm, &bot);
    let (_, approved, _) = h.blocked_task(&dm, &bot);
    assert_eq!(h.answer(&denied, "deny").await.0, StatusCode::OK);
    assert_eq!(h.answer(&approved, "approve").await.0, StatusCode::OK);

    assert!(h.expire(Duration::hours(23)).is_empty(), "not due yet");
    let waiting = h.card(&waiting).await;
    assert_eq!(waiting["decision"], Value::Null);
    assert_eq!(v03(&waiting), (json!("pending"), Value::Null, Value::Null));
    assert_eq!(
        v03(&h.card(&denied).await),
        (json!("denied"), Value::Null, Value::Null)
    );
    assert_eq!(
        v03(&h.card(&approved).await),
        (json!("approved"), Value::Null, Value::Null)
    );
}

#[tokio::test]
async fn a_card_whose_task_already_ended_expires_as_superseded() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let (task_id, approval, _) = h.blocked_task(&dm, &bot);
    h.db()
        .execute(
            "UPDATE tasks SET state = 'done', failure = '别的原因' WHERE id = ?1",
            [&task_id],
        )
        .unwrap();
    assert_eq!(h.expire(Duration::zero()), vec![approval.clone()]);
    let card = h.card(&approval).await;
    assert_eq!(card["decision"], "denied");
    assert_eq!(card["reason"], APPROVAL_EXPIRED_REASON);
    assert_eq!(card["reasonCode"], "expired");
    assert_eq!(
        v03(&card),
        (
            json!("expired"),
            card["answeredAt"].clone(),
            json!("superseded")
        )
    );
    assert_eq!(
        h.task(&task_id),
        ("done".into(), Some("别的原因".into())),
        "the task is not touched"
    );
    let (status, body) = h.answer(&approval, "approve").await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    assert_eq!(body["reason"], "expired", "{body}");
}

#[tokio::test]
async fn a_card_a_blocked_task_still_waits_on_is_not_superseded() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let (task_id, approval, _) = h.blocked_task(&dm, &bot);
    assert!(h.expire(Duration::zero()).is_empty());
    assert_eq!(h.task(&task_id).0, "blocked");
    assert_eq!(h.card(&approval).await["status"], "pending");
}

#[tokio::test]
async fn a_newer_card_for_the_same_task_and_action_supersedes_the_older_one() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let (task_id, older, _) = h.blocked_task(&dm, &bot);
    let newer = {
        let conn = h.db();
        let now = crate::now_rfc3339();
        conn.execute(
            "UPDATE tasks SET intent_hash = 'h2' WHERE id = ?1",
            [&task_id],
        )
        .unwrap();
        crate::approvals::gate_task(
            &conn,
            &task_id,
            "发周报给老板\nrobroz-action:external",
            "h2",
            &now,
        )
        .unwrap();
        conn.query_row(
            "SELECT id FROM approvals WHERE task_id = ?1 AND id <> ?2",
            params![task_id, older],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    assert_eq!(h.expire(Duration::zero()), vec![older.clone()]);
    assert_eq!(h.card(&older).await["expireCause"], "superseded");
    assert_eq!(h.card(&newer).await["status"], "pending");
    assert_eq!(
        h.task(&task_id).0,
        "blocked",
        "still waits on the newer card"
    );
    assert_eq!(h.answer(&newer, "deny").await.0, StatusCode::OK);
    assert_eq!(h.task(&task_id).0, "done");
}

#[tokio::test]
async fn a_superseded_card_is_403_expired_before_the_sweep() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let (task_id, approval, _) = h.blocked_task(&dm, &bot);
    h.db()
        .execute("UPDATE tasks SET state = 'done' WHERE id = ?1", [&task_id])
        .unwrap();
    let (status, body) = h.answer(&approval, "approve").await;
    assert_eq!(status, StatusCode::FORBIDDEN, "{body}");
    assert_eq!(body["reason"], "expired");
    let card = h.card(&approval).await;
    assert_eq!(card["decision"], "denied", "not approved");
    assert_eq!(card["expireCause"], "superseded");
    assert!(h.expire(Duration::zero()).is_empty(), "closed once");
}

#[tokio::test]
async fn a_card_past_its_expiry_before_the_sweep_says_timeout() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let group = h.group_with(&bot).await;
    let id = h.bro_post(&group, &bot).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    h.db()
        .execute(
            "UPDATE approvals SET expires_at = ?2 WHERE id = ?1",
            params![id, rfc3339(Utc::now() - Duration::minutes(1))],
        )
        .unwrap();
    assert_eq!(h.answer(&id, "deny").await.0, StatusCode::FORBIDDEN);
    let card = h.card(&id).await;
    assert_eq!(
        v03(&card),
        (
            json!("expired"),
            card["answeredAt"].clone(),
            json!("timeout")
        )
    );
    assert_eq!(h.reminders(&dm).await[0]["state"], "expired");
}

#[tokio::test]
async fn a_bro_card_without_a_task_is_never_superseded() {
    let h = harness();
    let (bot, _) = h.bro("ada").await;
    let group = h.group_with(&bot).await;
    let id = h.bro_post(&group, &bot).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(h.expire(Duration::zero()).is_empty());
    assert_eq!(h.card(&id).await["status"], "pending");
}

#[tokio::test]
async fn deleting_a_group_expires_its_open_cards_as_superseded() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let group = h.group_with(&bot).await;
    let id = h.bro_post(&group, &bot).await["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (status, body) = h
        .call("DELETE", &format!("/api/groups/{group}"), None)
        .await;
    assert!(status.is_success(), "{body}");
    let cause: Option<String> = h
        .db()
        .query_row(
            "SELECT expire_cause FROM approvals WHERE id = ?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(cause.as_deref(), Some("superseded"));
    assert_eq!(h.reminders(&dm).await[0]["state"], "expired");
}

#[tokio::test]
async fn a_newer_card_with_another_action_for_the_same_task_does_not_supersede() {
    let h = harness();
    let (bot, dm) = h.bro("ada").await;
    let (task_id, older, _) = h.blocked_task(&dm, &bot);
    let newer = {
        let conn = h.db();
        let now = crate::now_rfc3339();
        crate::approvals::gate_mcp_task(
            &conn,
            &task_id,
            "调用 notes.write",
            "h2",
            &now,
            "notes",
            "write",
        )
        .unwrap();
        conn.query_row(
            "SELECT id FROM approvals WHERE task_id = ?1 AND action = 'call'",
            [&task_id],
            |r| r.get::<_, String>(0),
        )
        .unwrap()
    };
    assert!(h.expire(Duration::zero()).is_empty(), "different action");
    assert_eq!(h.card(&older).await["status"], "pending");
    assert_eq!(h.card(&newer).await["status"], "pending");
    // The older card still expires by timeout at its `expiresAt`.
    let expired = h.expire(Duration::hours(25));
    assert!(expired.contains(&older), "{expired:?}");
    let card = h.card(&older).await;
    assert_eq!(
        v03(&card),
        (
            json!("expired"),
            card["answeredAt"].clone(),
            json!("timeout")
        )
    );
}

#[tokio::test]
async fn pending_review_rules_lists_unanswered_non_expired_rule_cards_only() {
    let h = harness();

    // Empty initially.
    let (status, body) = h
        .call("GET", "/api/settings/review-rules/pending", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["approvals"].as_array().unwrap().len(), 0);

    // Raise a rule_add card -> appears in pending and matches GET /api/approvals/{id}.
    let add1 = h.propose("允许合并 CI 全绿的 PR").await;
    let (status, body) = h
        .call("GET", "/api/settings/review-rules/pending", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let approvals = body["approvals"].as_array().unwrap();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0], h.card(&add1).await);
    assert_eq!(approvals[0]["action"], "rule_add");
    assert_eq!(approvals[0]["status"], "pending");

    // Approve add1 -> leaves pending, creates confirmed rule.
    let (status, _) = h.answer(&add1, "approve").await;
    assert_eq!(status, StatusCode::OK);
    let rules = h.rules().await;
    assert_eq!(rules.len(), 1);
    let rule_id = rules[0]["id"].as_str().unwrap().to_string();

    // Raise both a rule_add and a rule_delete -> both appear oldest first.
    let add2 = h.propose("允许运行只读测试").await;
    let (status, del_body) = h
        .call(
            "DELETE",
            &format!("/api/settings/review-rules/{rule_id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::ACCEPTED);
    let del1 = del_body["approvalId"].as_str().unwrap().to_string();

    let (status, body) = h
        .call("GET", "/api/settings/review-rules/pending", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let approvals = body["approvals"].as_array().unwrap();
    assert_eq!(approvals.len(), 2);
    assert_eq!(approvals[0]["id"], add2);
    assert_eq!(approvals[0]["action"], "rule_add");
    assert_eq!(approvals[1]["id"], del1);
    assert_eq!(approvals[1]["action"], "rule_delete");

    // Deny add2 -> only del1 remains.
    let (status, _) = h.answer(&add2, "deny").await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = h
        .call("GET", "/api/settings/review-rules/pending", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    let approvals = body["approvals"].as_array().unwrap();
    assert_eq!(approvals.len(), 1);
    assert_eq!(approvals[0]["id"], del1);

    // Backdate del1's expires_at into the past -> excluded even before expiry sweep runs.
    {
        let conn = h.host.db.lock().unwrap();
        conn.execute(
            "UPDATE approvals SET expires_at = '2000-01-01T00:00:00.000Z' WHERE id = ?1",
            [&del1],
        )
        .unwrap();
    }
    let (status, body) = h
        .call("GET", "/api/settings/review-rules/pending", None)
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["approvals"].as_array().unwrap().len(), 0);
}
