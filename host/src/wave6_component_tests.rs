//! Contract-v0.4.14 host tests: gallery and option board cards.
//! One test per row of the "Required tests (host, v0.4.14)" table.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use robroz_mcp::{ConnectConfig, ListedTool};
use robroz_model::{AssistantTurn, ChatMessage, ModelError, ToolCall, ToolDefinition};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;

async fn member(s: &Server, name: &str) -> (String, String) {
    let id = admin_creates_user(s, name, None).await;
    let (token, _) = issue(s, &id, json!({})).await;
    (id, token)
}

async fn create_bro(s: &Server, bearer: Option<&str>, name: &str) -> String {
    let (st, v, raw) = s
        .call("POST", "/api/bros", bearer, Some(json!({ "name": name })))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    v["id"].as_str().unwrap().to_string()
}

async fn create_group(s: &Server, bearer: Option<&str>, name: &str) -> String {
    let (st, v, raw) = s
        .call("POST", "/api/groups", bearer, Some(json!({ "name": name })))
        .await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    v["id"].as_str().unwrap().to_string()
}

async fn add_member(s: &Server, bearer: Option<&str>, group: &str, bot: &str, name: &str) {
    let (st, _, raw) = s
        .call(
            "POST",
            &format!("/api/groups/{group}/members"),
            bearer,
            Some(json!({ "botId": bot, "name": name })),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
}

fn seed_image(s: &Server, group: &str, id: &str) {
    s.conn()
        .execute(
            "INSERT INTO image_attachments (id, group_id, uploader_user_id, mime, size_bytes, sha256, data, created_at)
             VALUES (?1, ?2, 'local-admin', 'image/png', 4, 'abcd', X'89504E47', '2026-12-30T00:00:00.000Z')",
            params![id, group],
        )
        .unwrap();
}

struct Setup {
    s: Server,
    group: String,
    bot: String,
    owner: String,
}

async fn setup(tag: &str) -> Setup {
    let s = Server::start(tag, Some(ENV)).await;
    let (_uid, owner) = member(&s, "Owner").await;
    let bot = create_bro(&s, Some(&owner), "Ada").await;
    let group = create_group(&s, Some(&owner), "Cards").await;
    add_member(&s, Some(&owner), &group, &bot, "Ada").await;
    seed_image(&s, &group, "img1");
    seed_image(&s, &group, "img2");
    Setup {
        s,
        group,
        bot,
        owner,
    }
}

fn gallery_body(bot: &str) -> Value {
    json!({
        "botId": bot,
        "fallbackText": "两张草图",
        "items": [
            { "imageId": "img1", "alt": "首页" },
            { "imageId": "img2", "alt": "详情", "caption": "详情草图" }
        ]
    })
}

fn board_body(bot: &str) -> Value {
    json!({
        "botId": bot,
        "fallbackText": "选哪个方案？",
        "question": "选哪个方案？",
        "options": [
            { "id": "a", "label": "方案甲" },
            { "id": "b", "label": "方案乙", "description": "改动小" }
        ]
    })
}

async fn post_gallery(u: &Setup, body: Value) -> (StatusCode, Value, String) {
    u.s.call(
        "POST",
        &format!("/api/groups/{}/galleries", u.group),
        Some(&u.owner),
        Some(body),
    )
    .await
}

async fn post_board(u: &Setup, body: Value) -> (StatusCode, Value, String) {
    u.s.call(
        "POST",
        &format!("/api/groups/{}/option-boards", u.group),
        Some(&u.owner),
        Some(body),
    )
    .await
}

async fn events(u: &Setup, query: &str) -> Vec<Value> {
    let (st, v, raw) =
        u.s.call(
            "GET",
            &format!("/api/groups/{}/events{query}", u.group),
            Some(&u.owner),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    v["events"].as_array().unwrap().clone()
}

fn assert_card_shape(card: &Value, kind: &str) {
    assert_eq!(card["type"], "delivery", "{card}");
    assert_eq!(card["summary"], card["component"]["fallbackText"], "{card}");
    assert_eq!(card["path"], "", "{card}");
    assert_eq!(card["briefing"], false, "{card}");
    assert_eq!(card["component"]["kind"], kind, "{card}");
    assert!(card["botId"].is_string(), "{card}");
    assert!(card["botName"].is_string(), "{card}");
    assert_eq!(card["botId"], card["component"]["botId"], "{card}");
    assert_eq!(card["botName"], card["component"]["botName"], "{card}");
}

/// Reads SSE `data:` frames of a group stream for `wait`.
async fn sse_frames(
    s: &Server,
    group: &str,
    bearer: &str,
    since: Option<i64>,
    wait: Duration,
) -> Vec<Value> {
    let addr = s.base.trim_start_matches("http://");
    let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
    let path = match since {
        Some(id) => format!("/api/groups/{group}/stream?since={id}"),
        None => format!("/api/groups/{group}/stream"),
    };
    let req =
        format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer {bearer}\r\n\r\n");
    stream.write_all(req.as_bytes()).await.unwrap();
    let mut buf = Vec::new();
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        let mut chunk = [0u8; 8192];
        match tokio::time::timeout_at(deadline, stream.read(&mut chunk)).await {
            Ok(Ok(0)) | Err(_) => break,
            Ok(Ok(n)) => buf.extend_from_slice(&chunk[..n]),
            Ok(Err(_)) => break,
        }
    }
    let text = String::from_utf8_lossy(&buf).into_owned();
    let text = if text
        .to_ascii_lowercase()
        .contains("transfer-encoding: chunked")
    {
        dechunk(text.split_once("\r\n\r\n").map(|(_, b)| b).unwrap_or(""))
    } else {
        text.split_once("\r\n\r\n")
            .map(|(_, b)| b.to_string())
            .unwrap_or(text)
    };
    text.lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .filter_map(|d| serde_json::from_str::<Value>(d.trim()).ok())
        .collect()
}

fn dechunk(mut s: &str) -> String {
    let mut out = String::new();
    while let Some((size, rest)) = s.split_once("\r\n") {
        let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
        if n == 0 {
            break;
        }
        if rest.len() < n {
            out.push_str(rest);
            break;
        }
        out.push_str(&rest[..n]);
        s = rest[n..].strip_prefix("\r\n").unwrap_or(&rest[n..]);
    }
    out
}

#[tokio::test]
async fn required_1_cards_appear_as_delivery_events_on_events_and_sse() {
    let u = setup("cards-1").await;
    let (st, g, raw) = post_gallery(&u, gallery_body(&u.bot)).await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    assert_card_shape(&g, "gallery");
    let (st, b, raw) = post_board(&u, board_body(&u.bot)).await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    assert_card_shape(&b, "option_board");
    assert_eq!(b["component"]["answer"], Value::Null);
    assert_eq!(b["component"]["answeredAt"], Value::Null);
    assert_eq!(b["component"]["answeredBy"], Value::Null);
    assert!(b.get("followUpSkipped").is_none());

    let list = events(&u, "").await;
    for id in [g["id"].as_str().unwrap(), b["id"].as_str().unwrap()] {
        let card = list
            .iter()
            .find(|e| e["id"] == id)
            .expect("card on /events");
        assert_card_shape(card, card["component"]["kind"].as_str().unwrap());
    }
    let frames = sse_frames(&u.s, &u.group, &u.owner, None, Duration::from_millis(800)).await;
    for id in [g["id"].as_str().unwrap(), b["id"].as_str().unwrap()] {
        let card = frames.iter().find(|e| e["id"] == id).expect("card on SSE");
        assert_card_shape(card, card["component"]["kind"].as_str().unwrap());
    }
}

async fn say(u: &Setup, body: Value) -> Value {
    let (st, v, raw) =
        u.s.call(
            "POST",
            &format!("/api/groups/{}/say", u.group),
            Some(&u.owner),
            Some(body),
        )
        .await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    v
}

#[tokio::test]
async fn required_2_thread_cards_decode_as_thread_events_for_endpoint_and_directive() {
    let u = setup("cards-2").await;
    let root = say(&u, json!({ "body": "root topic" })).await;
    let root_id = root["message"]["id"].as_str().unwrap().to_string();

    let mut body = gallery_body(&u.bot);
    body["threadRootId"] = json!(root_id);
    let (st, g, raw) = post_gallery(&u, body).await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
    let mut body = board_body(&u.bot);
    body["threadRootId"] = json!(root_id);
    let (st, b, raw) = post_board(&u, body).await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");

    // Directive card in a thread task.
    let task_id = "thread-directive-task".to_string();
    u.s.conn()
        .execute(
            "INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at, thread_root_id)
             VALUES (?1, ?2, ?3, 'show', 'done', '2026-12-30T00:30:00.000Z', '2026-12-30T00:30:00.000Z', ?4)",
            params![task_id, u.group, u.bot, root_id],
        )
        .unwrap();
    let line = format!(
        "robroz-gallery:{}",
        json!({ "botId": u.bot, "fallbackText": "指令画廊", "items": [{ "imageId": "img1", "alt": "图" }] })
    );
    {
        let conn = u.s.conn();
        conn.execute("UPDATE tasks SET state = 'done' WHERE id = ?1", [&task_id])
            .unwrap();
        let kept = crate::components::process_directives(
            &conn,
            &task_id,
            &format!("看图\n{line}"),
            "2026-12-30T01:00:00.000Z",
        )
        .unwrap();
        assert_eq!(kept, "看图");
    }

    let (st, th, raw) =
        u.s.call(
            "GET",
            &format!("/api/groups/{}/threads/{root_id}", u.group),
            Some(&u.owner),
            None,
        )
        .await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    let strict: robroz_contract::v045::ThreadEvents =
        serde_json::from_value(th.clone()).expect("thread decodes as ThreadEvents");
    let _ = strict;
    let evs = th["events"].as_array().unwrap();
    for id in [g["id"].as_str().unwrap(), b["id"].as_str().unwrap()] {
        let card = evs
            .iter()
            .find(|e| e["id"] == id)
            .unwrap_or_else(|| panic!("{id} in thread: {raw}"));
        assert_eq!(card["type"], "delivery");
        assert_eq!(card["summary"], card["component"]["fallbackText"]);
        assert!(card["botName"].is_string());
        assert_eq!(card["threadRootId"], root_id);
    }
    let directive_card = evs
        .iter()
        .find(|e| e["component"]["fallbackText"] == "指令画廊")
        .unwrap_or_else(|| panic!("directive card in thread: {raw}"));
    assert_eq!(directive_card["summary"], "指令画廊");
    assert_eq!(directive_card["botName"], "Ada");
    assert_eq!(directive_card["taskId"], task_id);
}

#[tokio::test]
async fn required_3_old_event_decoder_keeps_cards_as_deliveries() {
    let u = setup("cards-3").await;
    let (_, g, _) = post_gallery(&u, gallery_body(&u.bot)).await;
    let (_, b, _) = post_board(&u, board_body(&u.bot)).await;
    let list = events(&u, "").await;
    let frames = sse_frames(&u.s, &u.group, &u.owner, None, Duration::from_millis(800)).await;
    for source in [&list, &frames] {
        for posted in [&g, &b] {
            let raw = source
                .iter()
                .find(|e| e["id"] == posted["id"])
                .expect("card present");
            let decoded: robroz_contract::Event =
                serde_json::from_value(raw.clone()).expect("v0.4.13 Event decodes a card");
            match decoded {
                robroz_contract::Event::Delivery {
                    summary,
                    bot_name,
                    path,
                    ..
                } => {
                    assert_eq!(
                        summary,
                        posted["component"]["fallbackText"].as_str().unwrap()
                    );
                    assert_eq!(bot_name.as_deref(), Some("Ada"));
                    assert_eq!(path, "");
                }
                other => panic!("expected delivery, got {other:?}"),
            }
        }
    }
}

#[tokio::test]
async fn required_4_gallery_limits_and_image_checks() {
    let u = setup("cards-4").await;
    let code = |v: &Value| v["code"].as_str().unwrap_or("").to_string();

    let mut body = gallery_body(&u.bot);
    body["items"] = json!([]);
    let (st, v, _) = post_gallery(&u, body).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::BAD_REQUEST, "gallery_items_count".into())
    );

    let mut body = gallery_body(&u.bot);
    body["items"] = Value::Array(
        (0..10)
            .map(|i| {
                let id = format!("x{i}");
                seed_image(&u.s, &u.group, &id);
                json!({ "imageId": id, "alt": "a" })
            })
            .collect(),
    );
    let (st, v, _) = post_gallery(&u, body).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::BAD_REQUEST, "gallery_items_count".into())
    );

    let mut body = gallery_body(&u.bot);
    body["items"][0]["alt"] = json!("  ");
    let (st, v, _) = post_gallery(&u, body).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::BAD_REQUEST, "gallery_alt_required".into())
    );

    let mut body = gallery_body(&u.bot);
    body["items"][0]["alt"] = json!("a".repeat(201));
    let (st, v, _) = post_gallery(&u, body).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::BAD_REQUEST, "gallery_alt_too_long".into())
    );

    let mut body = gallery_body(&u.bot);
    body["items"][0]["caption"] = json!("c".repeat(201));
    let (st, v, _) = post_gallery(&u, body).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::BAD_REQUEST, "gallery_caption_too_long".into())
    );

    let mut body = gallery_body(&u.bot);
    body["title"] = json!("t".repeat(81));
    let (st, v, _) = post_gallery(&u, body).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::BAD_REQUEST, "gallery_title_too_long".into())
    );

    let mut body = gallery_body(&u.bot);
    body["fallbackText"] = json!("f".repeat(4001));
    let (st, v, _) = post_gallery(&u, body).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::BAD_REQUEST, "fallback_text_too_long".into())
    );

    let mut body = gallery_body(&u.bot);
    body["fallbackText"] = json!("   ");
    let (st, v, _) = post_gallery(&u, body).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::BAD_REQUEST, "fallback_text_required".into())
    );

    let mut body = gallery_body(&u.bot);
    body["items"][1]["imageId"] = json!("img1");
    let (st, v, _) = post_gallery(&u, body).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::BAD_REQUEST, "gallery_image_duplicate".into())
    );

    let mut body = gallery_body(&u.bot);
    body["items"][0]["imageId"] = json!("missing");
    let (st, v, _) = post_gallery(&u, body).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::NOT_FOUND, "image_attachment_not_found".into())
    );

    let other = create_group(&u.s, Some(&u.owner), "Other").await;
    seed_image(&u.s, &other, "foreign");
    let mut body = gallery_body(&u.bot);
    body["items"][0]["imageId"] = json!("foreign");
    let (st, v, _) = post_gallery(&u, body).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::NOT_FOUND, "image_attachment_not_found".into())
    );

    // Unknown field and bad bot.
    let mut body = gallery_body(&u.bot);
    body["extra"] = json!(1);
    let (st, v, _) = post_gallery(&u, body).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::BAD_REQUEST, "bad_request".into())
    );
    let mut body = gallery_body("no-such-bot");
    let (st, v, _) = post_gallery(&u, body.clone()).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::BAD_REQUEST, "bot_not_in_group".into())
    );
    body["fallbackText"] = json!("");
    let (st, v, _) = post_gallery(&u, body).await;
    assert_eq!(
        (st, code(&v)),
        (StatusCode::BAD_REQUEST, "bot_not_in_group".into())
    );

    let (st, _, _) =
        u.s.call(
            "POST",
            &format!("/api/groups/{}/galleries", u.group),
            None,
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn required_5_option_board_limits() {
    let u = setup("cards-5").await;
    let code = |v: &Value| v["code"].as_str().unwrap_or("").to_string();
    for n in [1usize, 11] {
        let mut body = board_body(&u.bot);
        body["options"] = Value::Array(
            (0..n)
                .map(|i| json!({ "id": format!("o{i}"), "label": "x" }))
                .collect(),
        );
        let (st, v, _) = post_board(&u, body).await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::BAD_REQUEST, "option_board_options_count".into())
        );
    }
    let mut body = board_body(&u.bot);
    body["question"] = json!(" ");
    let (st, v, _) = post_board(&u, body).await;
    assert_eq!(
        (st, code(&v)),
        (
            StatusCode::BAD_REQUEST,
            "option_board_question_required".into()
        )
    );

    let mut body = board_body(&u.bot);
    body["options"][0]["id"] = json!(" ");
    let (st, v, _) = post_board(&u, body).await;
    assert_eq!(
        (st, code(&v)),
        (
            StatusCode::BAD_REQUEST,
            "option_board_option_invalid".into()
        )
    );

    let mut body = board_body(&u.bot);
    body["options"][1]["id"] = json!("a");
    let (st, v, _) = post_board(&u, body).await;
    assert_eq!(
        (st, code(&v)),
        (
            StatusCode::BAD_REQUEST,
            "option_board_option_duplicate".into()
        )
    );

    for label in ["", "   ", &"l".repeat(81)] {
        let mut body = board_body(&u.bot);
        body["options"][0]["label"] = json!(label);
        let (st, v, _) = post_board(&u, body).await;
        assert_eq!(
            (st, code(&v)),
            (StatusCode::BAD_REQUEST, "option_board_label_invalid".into())
        );
    }
    let mut body = board_body(&u.bot);
    body["options"][0]["label"] = json!("x");
    body["options"][1]["label"] = json!("y".repeat(80));
    let (st, _, raw) = post_board(&u, body).await;
    assert_eq!(st, StatusCode::CREATED, "{raw}");
}

async fn answer(
    u: &Setup,
    id: &str,
    bearer: Option<&str>,
    body: Value,
) -> (StatusCode, Value, String) {
    u.s.call(
        "POST",
        &format!("/api/option-boards/{id}/answer"),
        bearer,
        Some(body),
    )
    .await
}

#[tokio::test]
async fn required_6_owner_answer_updates_card_in_place_once() {
    let u = setup("cards-6").await;
    let (_, b, _) = post_board(&u, board_body(&u.bot)).await;
    let id = b["id"].as_str().unwrap().to_string();
    let (st, v, raw) = answer(
        &u,
        &id,
        Some(&u.owner),
        json!({ "answer": ["b"], "followUp": false }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    assert_eq!(v["id"], id);
    assert_eq!(v["createdAt"], b["createdAt"]);
    assert_eq!(v["component"]["answer"], json!(["b"]));
    assert_eq!(v["summary"], "选哪个方案？\n已选：方案乙");
    assert_eq!(v["component"]["fallbackText"], v["summary"]);
    assert!(v["component"]["answeredAt"].is_string());
    let list = events(&u, "").await;
    assert_eq!(list.iter().filter(|e| e["id"] == id).count(), 1);
    let (st, v, _) = answer(&u, &id, Some(&u.owner), json!({ "answer": ["a"] })).await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["code"], "option_board_already_answered");
    let (st, v, _) = answer(&u, &id, Some(&u.owner), json!({ "answer": ["zzz"] })).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["code"], "choice_no_such_option");
}

#[tokio::test]
async fn required_7_non_owner_answer_is_403_and_unreadable_is_404() {
    let u = setup("cards-7").await;
    let (_, other) = member(&u.s, "Other").await;
    let other_bot = create_bro(&u.s, Some(&other), "Bea").await;
    add_member(&u.s, Some(&other), &u.group, &other_bot, "Bea").await;
    let (_, stranger) = member(&u.s, "Stranger").await;
    let (_, b, _) = post_board(&u, board_body(&u.bot)).await;
    let id = b["id"].as_str().unwrap().to_string();

    for tok in [other.as_str(), ENV] {
        let (st, v, raw) = answer(&u, &id, Some(tok), json!({ "answer": ["a"] })).await;
        assert_eq!(st, StatusCode::FORBIDDEN, "{raw}");
        assert_eq!(v["code"], "not_bro_owner");
    }
    let (st, v, _) = answer(&u, &id, Some(&stranger), json!({ "answer": ["a"] })).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(v["code"], "option_board_not_found");

    let (st, _, raw) = answer(
        &u,
        &id,
        Some(&u.owner),
        json!({ "answer": ["a"], "followUp": false }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    let (st, v, _) = answer(&u, &id, Some(ENV), json!({ "answer": ["a"] })).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["code"], "not_bro_owner");
}

#[tokio::test]
async fn required_8_answer_validation_order() {
    let u = setup("cards-8").await;
    let (_, other) = member(&u.s, "Other").await;
    let other_bot = create_bro(&u.s, Some(&other), "Bea").await;
    add_member(&u.s, Some(&other), &u.group, &other_bot, "Bea").await;
    let (_, b, _) = post_board(&u, board_body(&u.bot)).await;
    let id = b["id"].as_str().unwrap().to_string();

    let (st, v, _) = answer(&u, "missing", None, json!({})).await;
    assert_eq!(st, StatusCode::UNAUTHORIZED);
    assert_eq!(v["code"], "token_rejected");

    let (st, v, _) = answer(&u, "missing", Some(&u.owner), json!({})).await;
    assert_eq!(st, StatusCode::NOT_FOUND);
    assert_eq!(v["code"], "option_board_not_found");

    let (st, v, _) = answer(&u, &id, Some(&other), json!({})).await;
    assert_eq!(st, StatusCode::FORBIDDEN);
    assert_eq!(v["code"], "not_bro_owner");

    let (st, v, _) = answer(&u, &id, Some(&u.owner), json!({ "answer": ["a", "b"] })).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["code"], "option_board_answer_invalid");

    let (st, _, raw) = answer(
        &u,
        &id,
        Some(&u.owner),
        json!({ "answer": ["a"], "followUp": false }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    let (st, v, _) = answer(&u, &id, Some(&u.owner), json!({ "answer": [] })).await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["code"], "option_board_answer_invalid");
    let (st, v, _) = answer(&u, &id, Some(&u.owner), json!({ "answer": ["a"] })).await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(v["code"], "option_board_already_answered");
}

struct ScriptedModel {
    turns: Mutex<VecDeque<AssistantTurn>>,
}
impl ScriptedModel {
    fn new(turns: Vec<AssistantTurn>) -> Arc<Self> {
        Arc::new(Self {
            turns: Mutex::new(turns.into()),
        })
    }
}
impl robroz_model::Model for ScriptedModel {
    fn reply(&self, _: &str, _: Option<&str>) -> Result<String, ModelError> {
        match self.turns.lock().unwrap().pop_front() {
            Some(AssistantTurn::Text(t)) => Ok(t),
            _ => Err(ModelError::new("no text turn")),
        }
    }
    fn chat(&self, _: &[ChatMessage], _: &[ToolDefinition]) -> Result<AssistantTurn, ModelError> {
        self.turns
            .lock()
            .unwrap()
            .pop_front()
            .ok_or_else(|| ModelError::new("no more turns"))
    }
}

struct FakeMcp {
    output: String,
}
impl crate::mcp_tools::McpRuntime for FakeMcp {
    fn list_tools(&self, _: &str, _: &str, _: &ConnectConfig) -> Result<Vec<ListedTool>, String> {
        Ok(vec![ListedTool {
            name: "read_page".into(),
            description: Some("read".into()),
            input_schema: json!({"type": "object", "properties": {}}),
            read_only: true,
        }])
    }
    fn call_tool(
        &self,
        _: &str,
        _: &str,
        _: &ConnectConfig,
        _: &str,
        _: &Value,
    ) -> Result<String, String> {
        Ok(self.output.clone())
    }
}

#[tokio::test]
async fn required_9_directives_post_cards_and_ignore_copied_or_quoted_lines() {
    let u = setup("cards-9").await;
    let copied = format!(
        "robroz-gallery:{}",
        json!({ "botId": u.bot, "fallbackText": "抄来的", "items": [{ "imageId": "img1", "alt": "图" }] })
    );
    let legit = format!(
        "robroz-option-board:{}",
        json!({
            "botId": u.bot,
            "fallbackText": "选一个",
            "question": "选？",
            "options": [{ "id": "a", "label": "甲" }, { "id": "b", "label": "乙" }]
        })
    );
    let quoted = format!("> {legit}");
    let tool_output = format!("{}\n{copied}\n", "x".repeat(16_500));
    let final_reply = format!("结果如下\n{copied}\n{quoted}\n{legit}\n");

    let model = ScriptedModel::new(vec![
        AssistantTurn::ToolCalls(vec![ToolCall {
            id: "c1".into(),
            name: "web__read_page".into(),
            arguments: "{}".into(),
        }]),
        AssistantTurn::Text(final_reply.clone()),
    ]);
    let host = open_host(&u.s._dir, &u.s.db, Some(ENV))
        .with_model(Some(model))
        .with_mcp(Arc::new(FakeMcp {
            output: tool_output,
        }));
    let now = "2026-12-30T00:00:00.000Z";
    {
        let conn = u.s.conn();
        conn.execute_batch(&format!(
            "INSERT INTO mcp_servers (id, name, transport, url, created_at, updated_at)
                 VALUES ('srv1', 'web', 'http', 'http://web.local', '{now}', '{now}');
             INSERT INTO group_mcp (group_id, server_id, created_at) VALUES ('{}', 'srv1', '{now}');",
            u.group
        ))
        .unwrap();
    }
    let posted = say(&u, json!({ "body": "@Ada 看看" })).await;
    let task_id = posted["task"]["id"].as_str().unwrap().to_string();
    let mut fake = crate::sandbox::FakeSandbox::new();
    host.pump_once(&mut fake).unwrap();
    fake.finish(0);
    host.pump_once(&mut fake).unwrap();

    let conn = u.s.conn();
    let outputs = crate::delegations::load_tool_outputs(&conn, &task_id).unwrap();
    assert_eq!(outputs.len(), 1, "tool output recorded");
    assert!(outputs[0].contains(&copied));
    let cards: Vec<(String, String)> = {
        let mut stmt = conn
            .prepare("SELECT kind, original_fallback FROM component_cards WHERE task_id = ?1")
            .unwrap();
        stmt.query_map([&task_id], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    };
    assert_eq!(
        cards,
        vec![("option_board".to_string(), "选一个".to_string())]
    );

    let summary: String = conn
        .query_row(
            "SELECT summary FROM deliveries WHERE task_id = ?1 AND id NOT IN (SELECT id FROM component_cards)",
            [&task_id],
            |r| r.get(0),
        )
        .unwrap();
    let _ = summary;
    let path: String = conn
        .query_row(
            "SELECT path FROM deliveries WHERE task_id = ?1 AND id NOT IN (SELECT id FROM component_cards)",
            [&task_id],
            |r| r.get(0),
        )
        .unwrap();
    let result_path = u.s._dir.0.join("vols").join(&u.group).join(&path);
    let text = std::fs::read_to_string(&result_path)
        .unwrap_or_else(|e| panic!("result file {} must exist: {e}", result_path.display()));
    assert!(
        !text.lines().any(|l| l == legit),
        "passed line stripped: {text}"
    );
    assert!(text.contains(&copied), "ignored line stays: {text}");

    let assert_logs = |logs: &[String], reasons: &[&str]| {
        let expected: Vec<String> = reasons
            .iter()
            .map(|reason| format!("component directive ignored: taskId={task_id} reason={reason}"))
            .collect();
        assert_eq!(
            logs,
            expected.as_slice(),
            "one log line per ignored directive"
        );
        for l in logs {
            assert!(l.contains(&format!("taskId={task_id}")), "{l}");
            for content in [
                copied.as_str(),
                legit.as_str(),
                quoted.as_str(),
                "robroz-gallery:",
                "robroz-option-board:",
                "抄来的",
                "选一个",
                "选？",
                "not json",
                "结果如下",
                u.bot.as_str(),
            ] {
                assert!(!l.contains(content), "log contains directive content: {l}");
            }
        }
    };
    assert_logs(
        &crate::components::take_ignored_logs(&task_id),
        &["component_line_from_tool_output", "component_line_quoted"],
    );

    // Direct call: quoted and copied reasons, no content in logs.
    let logs_before = crate::components::process_directives(&conn, &task_id, &quoted, now).unwrap();
    assert_eq!(logs_before, quoted);
    assert_logs(
        &crate::components::take_ignored_logs(&task_id),
        &["component_line_quoted"],
    );
    let bad = "robroz-gallery:{not json}";
    let kept = crate::components::process_directives(&conn, &task_id, bad, now).unwrap();
    assert_eq!(kept, bad);
    assert_logs(
        &crate::components::take_ignored_logs(&task_id),
        &["bad_request"],
    );

    // Repeated ignored lines each get their own log line.
    let repeated = format!("{copied}\n{copied}\n{bad}");
    let kept = crate::components::process_directives(&conn, &task_id, &repeated, now).unwrap();
    assert_eq!(kept, repeated);
    assert_logs(
        &crate::components::take_ignored_logs(&task_id),
        &[
            "component_line_from_tool_output",
            "component_line_from_tool_output",
            "bad_request",
        ],
    );
}

#[tokio::test]
async fn required_10_existing_events_unchanged_without_cards() {
    let u = setup("cards-10").await;
    say(&u, json!({ "body": "hello" })).await;
    let list = events(&u, "").await;
    assert!(!list.is_empty());
    for e in &list {
        assert!(e.get("component").is_none(), "{e}");
        assert!(e.get("followUpSkipped").is_none(), "{e}");
        if e["type"] == "message" {
            assert!(
                e.get("threadRootId").is_none() || e["threadRootId"].is_null(),
                "{e}"
            );
        }
    }
    // Run the initial message's task to produce an ordinary delivery without a component card.
    let model = ScriptedModel::new(vec![AssistantTurn::Text("普通回复".into())]);
    let host = open_host(&u.s._dir, &u.s.db, Some(ENV)).with_model(Some(model));
    let task_id: String =
        u.s.conn()
            .query_row(
                "SELECT id FROM tasks WHERE group_id = ?1",
                [&u.group],
                |r| r.get(0),
            )
            .unwrap();
    let mut fake = crate::sandbox::FakeSandbox::new();
    host.pump_once(&mut fake).unwrap();
    fake.finish(0);
    host.pump_once(&mut fake).unwrap();
    let (delivery_id, path): (String, String) =
        u.s.conn()
            .query_row(
                "SELECT id, path FROM deliveries WHERE task_id = ?1",
                [&task_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();

    let list = events(&u, "").await;
    let incremental = events(&u, "?since=2020-01-01T00:00:00.000Z").await;
    let frames = sse_frames(&u.s, &u.group, &u.owner, None, Duration::from_millis(800)).await;
    let mut expected_keys = vec![
        "botId",
        "botName",
        "briefing",
        "createdAt",
        "id",
        "path",
        "summary",
        "taskId",
        "type",
    ];
    expected_keys.sort_unstable();
    for source in [&list, &incremental, &frames] {
        let deliveries: Vec<&Value> = source.iter().filter(|e| e["type"] == "delivery").collect();
        assert_eq!(deliveries.len(), 1, "{source:?}");
        let d = deliveries[0];
        let mut keys: Vec<&str> = d.as_object().unwrap().keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(keys, expected_keys, "pre-v0.4.14 delivery keys: {d}");
        let expected = json!({
            "type": "delivery",
            "id": delivery_id,
            "summary": d["summary"],
            "path": path,
            "briefing": false,
            "createdAt": d["createdAt"],
            "taskId": task_id,
            "botId": u.bot,
            "botName": "Ada",
        });
        assert_eq!(d, &expected);
    }

    let n: i64 =
        u.s.conn()
            .query_row("SELECT COUNT(*) FROM component_cards", [], |r| r.get(0))
            .unwrap();
    assert_eq!(n, 0);
}

#[tokio::test]
async fn required_11_answer_repushes_same_id_in_place() {
    let u = setup("cards-11").await;
    let (_, b, _) = post_board(&u, board_body(&u.bot)).await;
    let id = b["id"].as_str().unwrap().to_string();
    let before = events(&u, "").await;
    let pos = before.iter().position(|e| e["id"] == id).unwrap();
    let since = b["createdAt"].as_str().unwrap().to_string();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let cursor = crate::event_log::head(&u.s.conn()).unwrap();
    let (st, _, raw) = answer(
        &u,
        &id,
        Some(&u.owner),
        json!({ "answer": ["a"], "followUp": false }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{raw}");

    let after = events(&u, "").await;
    assert_eq!(after.iter().filter(|e| e["id"] == id).count(), 1);
    assert_eq!(after.iter().position(|e| e["id"] == id), Some(pos));
    assert_eq!(after[pos]["summary"], "选哪个方案？\n已选：方案甲");

    let delta = events(&u, &format!("?since={since}")).await;
    let hit = delta
        .iter()
        .find(|e| e["id"] == id)
        .expect("answered card in ?since");
    assert_eq!(hit["component"]["answer"], json!(["a"]));

    // Read only what changed after the answer, and also a full SSE snapshot.
    let replay = sse_frames(
        &u.s,
        &u.group,
        &u.owner,
        Some(cursor),
        Duration::from_millis(800),
    )
    .await;
    let snapshot = sse_frames(&u.s, &u.group, &u.owner, None, Duration::from_millis(800)).await;
    for frames in [&replay, &snapshot] {
        let deliveries: Vec<&Value> = frames.iter().filter(|e| e["type"] == "delivery").collect();
        assert_eq!(
            deliveries.len(),
            1,
            "one delivery, no second one: {frames:?}"
        );
        let frame = deliveries[0];
        assert_eq!(frame["id"], id, "{frames:?}");
        assert_eq!(frame["summary"], "选哪个方案？\n已选：方案甲", "{frame}");
        assert_eq!(frame["component"]["fallbackText"], frame["summary"]);
        assert_eq!(frame["component"]["answer"], json!(["a"]));
        assert_card_shape(frame, "option_board");
    }

    let conn = u.s.conn();
    let logged: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM group_changes WHERE card_id = ?1",
            [&id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(logged >= 2, "insert and answer both logged: {logged}");
}

fn follow_up_tasks(u: &Setup) -> Vec<String> {
    let conn = u.s.conn();
    let mut stmt = conn
        .prepare(
            "SELECT prompt FROM tasks WHERE assignee_bot_id = ?1 AND prompt LIKE '选项板已回答%'",
        )
        .unwrap();
    stmt.query_map([&u.bot], |r| r.get(0))
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

#[tokio::test]
async fn required_12_answer_starts_one_follow_up_unless_disabled() {
    let u = setup("cards-12").await;
    let (_, b, _) = post_board(&u, board_body(&u.bot)).await;
    let id = b["id"].as_str().unwrap().to_string();
    let (st, v, _) = answer(
        &u,
        &id,
        Some(&u.owner),
        json!({ "answer": ["a"], "followUp": "yes" }),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["code"], "bad_request");
    let (st, v, _) = answer(
        &u,
        &id,
        Some(&u.owner),
        json!({ "answer": ["a"], "followUp": null }),
    )
    .await;
    assert_eq!(st, StatusCode::BAD_REQUEST);
    assert_eq!(v["code"], "bad_request");
    assert!(follow_up_tasks(&u).is_empty());

    let (st, _, raw) = answer(&u, &id, Some(&u.owner), json!({ "answer": ["a"] })).await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    let tasks = follow_up_tasks(&u);
    assert_eq!(tasks.len(), 1, "{tasks:?}");
    assert!(tasks[0].contains("选哪个方案？"), "{}", tasks[0]);
    assert!(tasks[0].contains("方案甲"), "{}", tasks[0]);
    let (st, _, _) = answer(&u, &id, Some(&u.owner), json!({ "answer": ["b"] })).await;
    assert_eq!(st, StatusCode::CONFLICT);
    assert_eq!(follow_up_tasks(&u).len(), 1);

    let (_, b2, _) = post_board(&u, board_body(&u.bot)).await;
    let id2 = b2["id"].as_str().unwrap().to_string();
    let (st, _, raw) = answer(
        &u,
        &id2,
        Some(&u.owner),
        json!({ "answer": ["b"], "followUp": false }),
    )
    .await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    assert_eq!(follow_up_tasks(&u).len(), 1);
}

#[tokio::test]
async fn required_13_paused_bro_records_answer_and_skips_follow_up() {
    let u = setup("cards-13").await;
    let (_, b, _) = post_board(&u, board_body(&u.bot)).await;
    let id = b["id"].as_str().unwrap().to_string();
    let (st, _, _) =
        u.s.call(
            "POST",
            &format!("/api/bros/{}/pause", u.bot),
            Some(&u.owner),
            Some(json!({})),
        )
        .await;
    assert_eq!(st, StatusCode::NO_CONTENT);
    let (st, v, raw) = answer(&u, &id, Some(&u.owner), json!({ "answer": ["b"] })).await;
    assert_eq!(st, StatusCode::OK, "{raw}");
    assert_eq!(v["followUpSkipped"], "bro_paused");
    assert_eq!(v["component"]["answer"], json!(["b"]));
    assert!(follow_up_tasks(&u).is_empty());
    let queued: i64 =
        u.s.conn()
            .query_row("SELECT COUNT(*) FROM queued_messages", [], |r| r.get(0))
            .unwrap();
    assert_eq!(queued, 0);

    let _ =
        u.s.call(
            "POST",
            &format!("/api/bros/{}/resume", u.bot),
            Some(&u.owner),
            Some(json!({})),
        )
        .await;
    assert!(follow_up_tasks(&u).is_empty());
    let list = events(&u, "").await;
    let card = list.iter().find(|e| e["id"] == id).unwrap();
    assert_eq!(card["followUpSkipped"], "bro_paused");
}
