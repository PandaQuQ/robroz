use std::path::PathBuf;

use axum::body::Body;
use axum::http::{Request, StatusCode};
use http_body_util::BodyExt;
use robroz_contract::{Event, HandoffRole, HandoffVia, TaskState};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::*;
use crate::event_log::tests::{db, T0};
use crate::progress::Progress;

const T1: &str = "2026-11-27T00:01:00.000Z";
const T2: &str = "2026-11-27T00:02:00.000Z";
const T3: &str = "2026-11-27T00:03:00.000Z";
const T4: &str = "2026-11-27T00:04:00.000Z";
const T5: &str = "2026-11-27T00:05:00.000Z";

const ASK: &str = "@bo  check   the deploy logs\nrobroz-progress: reading\nthen report back";

/// `g1` with ada (`b1`) and bo (`b2`). Ada's turn task `t1` delivered at
/// `T1`, cleanly. Nothing has replied yet.
fn group_with_two_bros() -> Connection {
    let conn = db();
    conn.execute_batch(&format!(
        "INSERT INTO bots (id, tenant_id, name, owner_user_id) VALUES ('b2', 'local', 'bo', 'local-admin');
         INSERT INTO memberships (group_id, bot_id) VALUES ('g1', 'b2');
         INSERT INTO messages (id, group_id, kind, body, created_at) VALUES ('m0', 'g1', 'text', 'go', '{T0}');
         INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at)
             VALUES ('t1', 'g1', 'b1', 'go', 'done', '{T0}', '{T1}');
         INSERT INTO turns (id, group_id, message_id, bot_id, position, body, task_id, depth, created_at)
             VALUES ('turn0', 'g1', 'm0', 'b1', 0, 'go', 't1', 0, '{T0}');
         INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at)
             VALUES ('d1', 'g1', 't1', 's', 'out.md', 0, '{T1}');"
    ))
    .unwrap();
    conn
}

/// Ada's reply names bo; bo's turn starts at `T2`. Returns bo's task id
/// (still hidden).
fn hand_off(conn: &Connection) -> String {
    assert_eq!(
        crate::turns::open_bro_round(conn, "t1", ASK, T1).unwrap(),
        Some(1)
    );
    let started = crate::turns::advance(conn, None, T2).unwrap();
    assert_eq!(started.len(), 1, "bo's turn starts");
    started[0].clone()
}

fn cards(conn: &Connection) -> Vec<Event> {
    timed_events(conn, "g1")
        .unwrap()
        .into_iter()
        .map(|t| t.event)
        .collect()
}

fn entries(conn: &Connection, task: &str) -> Vec<HandoffEntry> {
    transcript(conn, "g1", &card_id(task), None)
        .unwrap()
        .unwrap()
        .entries
}

fn set_state(conn: &Connection, task: &str, state: &str, container_up: bool, at: &str) {
    conn.execute(
        "UPDATE tasks SET state = ?2, container_up = ?3, updated_at = ?4 WHERE id = ?1",
        params![task, state, container_up, at],
    )
    .unwrap();
}

// ---- text

#[test]
fn bodies_lose_control_lines_and_are_cut_at_the_contract_max() {
    assert_eq!(
        entry_body("  hi\nrobroz-progress: x\n   robroz-silent\nthere  ").as_deref(),
        Some("hi\nthere")
    );
    assert_eq!(entry_body("robroz-progress: only"), None);
    assert_eq!(entry_body("   "), None);
    let long = "长".repeat(HANDOFF_ENTRY_BODY_MAX + 10);
    let cut = entry_body(&long).unwrap();
    assert_eq!(cut.chars().count(), HANDOFF_ENTRY_BODY_MAX);
    assert!(cut.ends_with('…'));
    let exact = "x".repeat(HANDOFF_ENTRY_BODY_MAX);
    assert_eq!(entry_body(&exact).unwrap(), exact, "not cut at the max");
}

#[test]
fn the_brief_is_one_short_line() {
    assert_eq!(
        brief("robroz-progress: x\n\n  check   the\tlogs  \nmore").as_deref(),
        Some("check the logs")
    );
    assert_eq!(brief("robroz-silent"), None);
    let cut = brief(&"a".repeat(BRIEF_MAX + 1)).unwrap();
    assert_eq!(cut.chars().count(), BRIEF_MAX);
    assert!(cut.ends_with('…'));
    let exact = "b".repeat(BRIEF_MAX);
    assert_eq!(
        brief(&exact).as_deref(),
        Some(exact.as_str()),
        "not cut at the max"
    );
}

#[test]
fn a_long_brief_is_cut_on_a_char_boundary_and_never_rejected() {
    // 1, 2, 3 and 4 byte characters, with spaces, far past the limit.
    let words = ["记", "é", "€", "🙂", "👨‍👩‍👧", "한"];
    let long = (0..400)
        .map(|i| words[i % words.len()])
        .collect::<Vec<_>>()
        .join(" ");
    let cut = brief(&long).expect("cut, not rejected");
    assert_eq!(cut.chars().count(), BRIEF_MAX);
    let kept = cut.strip_suffix('…').unwrap();
    assert!(long.starts_with(kept), "a prefix, cut between characters");
    assert!(long.is_char_boundary(kept.len()));
    // A non-ASCII line of exactly the limit is kept whole.
    let exact: String = "交接".chars().cycle().take(BRIEF_MAX).collect();
    assert_eq!(brief(&exact).as_deref(), Some(exact.as_str()));
}

#[test]
fn since_is_a_whole_number_or_nothing() {
    assert_eq!(parse_since(None), Ok(None));
    assert_eq!(parse_since(Some(" ")), Ok(None));
    assert_eq!(parse_since(Some("3")), Ok(Some(3)));
    assert_eq!(parse_since(Some("0")), Ok(Some(0)));
    for bad in ["-1", "x", "1.5", "2026-11-27T00:00:00Z"] {
        assert_eq!(parse_since(Some(bad)), Err(()), "{bad}");
    }
}

// ---- opening and the card

#[test]
fn a_reply_naming_another_bro_hands_off_to_its_turn() {
    let conn = group_with_two_bros();
    assert!(cards(&conn).is_empty());
    let task = hand_off(&conn);
    assert!(
        cards(&conn).is_empty(),
        "no card while bo's turn is still hidden"
    );
    assert_eq!(
        transcript(&conn, "g1", &card_id(&task), None).unwrap(),
        Err(NoTranscript::Handoff),
        "and no transcript"
    );

    crate::turns::reveal(&conn, &task, T3).unwrap();
    let cards = cards(&conn);
    assert_eq!(cards.len(), 1);
    let Event::Handoff {
        id,
        via,
        from_bot_id,
        from_bot_name,
        to_bot_id,
        to_bot_name,
        task_id,
        parent_task_id,
        brief,
        state,
        entry_count,
        created_at,
        updated_at,
    } = cards[0].clone()
    else {
        panic!("{:?}", cards[0]);
    };
    assert_eq!(id, format!("handoff:{task}"));
    assert_eq!(via, HandoffVia::Bro);
    assert_eq!(from_bot_id.as_deref(), Some("b1"));
    assert_eq!(from_bot_name.as_deref(), Some("ada"));
    assert_eq!((to_bot_id.as_str(), to_bot_name.as_str()), ("b2", "bo"));
    assert_eq!(task_id, task);
    assert_eq!(parent_task_id.as_deref(), Some("t1"));
    assert_eq!(brief.as_deref(), Some("check the deploy logs"));
    assert_eq!(state, TaskState::Queued);
    assert_eq!(entry_count, 1, "the instruction");
    assert_eq!(created_at, T1, "when the work was passed on");
    assert_eq!(updated_at, T3, "the reveal moved the task");

    let lines = entries(&conn, &task);
    assert_eq!(lines.len(), 1);
    assert_eq!(lines[0].seq, 1);
    assert_eq!(lines[0].role, HandoffRole::Instruction);
    assert_eq!(lines[0].bot_id.as_deref(), Some("b1"));
    assert_eq!(lines[0].bot_name.as_deref(), Some("ada"));
    assert_eq!(
        lines[0].body,
        "@bo  check   the deploy logs\nthen report back"
    );
    assert_eq!(lines[0].created_at, T1);
}

#[test]
fn a_reply_that_names_nobody_hands_off_nothing() {
    let conn = group_with_two_bros();
    assert_eq!(
        crate::turns::open_bro_round(&conn, "t1", "logs look fine", T1).unwrap(),
        Some(1),
        "bo still gets a turn"
    );
    let started = crate::turns::advance(&conn, None, T2).unwrap();
    crate::turns::reveal(&conn, &started[0], T3).unwrap();
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM handoffs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0);
    assert!(cards(&conn).is_empty());
}

#[test]
fn a_silent_turn_keeps_the_hand_off_hidden() {
    let conn = group_with_two_bros();
    let task = hand_off(&conn);
    set_state(&conn, &task, "running", false, T3);
    assert!(crate::turns::end_silent(&conn, &task, T4).unwrap());
    assert!(cards(&conn).is_empty(), "a silent turn shows nothing");
    assert_eq!(
        transcript(&conn, "g1", &card_id(&task), None).unwrap(),
        Err(NoTranscript::Handoff)
    );
}

#[test]
fn a_turn_that_never_starts_has_no_card() {
    let conn = group_with_two_bros();
    crate::turns::open_bro_round(&conn, "t1", ASK, T1).unwrap();
    conn.execute("DELETE FROM memberships WHERE bot_id = 'b2'", [])
        .unwrap();
    assert!(crate::turns::advance(&conn, None, T2).unwrap().is_empty());
    let task: Option<String> = conn
        .query_row("SELECT task_id FROM handoffs", [], |r| r.get(0))
        .unwrap();
    assert_eq!(task, None);
    assert!(cards(&conn).is_empty());
}

#[test]
fn the_card_follows_the_task_state() {
    let conn = group_with_two_bros();
    let task = hand_off(&conn);
    crate::turns::reveal(&conn, &task, T3).unwrap();
    for (state, want) in [
        ("running", TaskState::Running),
        ("blocked", TaskState::Blocked),
        ("done", TaskState::Done),
    ] {
        set_state(&conn, &task, state, false, T4);
        let Event::Handoff { state, .. } = &cards(&conn)[0] else {
            unreachable!()
        };
        assert_eq!(*state, want);
    }
}

#[test]
fn a_renamed_bro_shows_its_new_name_and_a_removed_bro_its_old_one() {
    let conn = group_with_two_bros();
    let task = hand_off(&conn);
    crate::turns::reveal(&conn, &task, T3).unwrap();
    conn.execute("UPDATE bots SET name = 'Bo2' WHERE id = 'b2'", [])
        .unwrap();
    conn.execute("DELETE FROM bots WHERE id = 'b1'", [])
        .unwrap();
    let Event::Handoff {
        from_bot_name,
        to_bot_name,
        ..
    } = &cards(&conn)[0]
    else {
        unreachable!()
    };
    assert_eq!(from_bot_name.as_deref(), Some("ada"));
    assert_eq!(to_bot_name, "Bo2");
}

// ---- transcript lines

#[test]
fn the_receiving_bros_own_progress_lines_join_the_transcript() {
    let conn = group_with_two_bros();
    let task = hand_off(&conn);
    crate::turns::reveal(&conn, &task, T3).unwrap();
    set_state(&conn, &task, "running", true, T3);
    // Host key moments are not the bro's words.
    assert!(crate::progress::set_progress(&conn, &task, &Progress::started()).unwrap());
    assert_eq!(entries(&conn, &task).len(), 1);
    assert!(
        crate::progress::set_progress(&conn, &task, &Progress::custom("reading logs")).unwrap()
    );
    // Same text again changes nothing, so no new line.
    assert!(
        !crate::progress::set_progress(&conn, &task, &Progress::custom("reading logs")).unwrap()
    );
    let lines = entries(&conn, &task);
    assert_eq!(lines.len(), 2);
    assert_eq!(lines[1].seq, 2);
    assert_eq!(lines[1].role, HandoffRole::Progress);
    assert_eq!(lines[1].bot_id.as_deref(), Some("b2"));
    assert_eq!(lines[1].bot_name.as_deref(), Some("bo"));
    assert_eq!(lines[1].body, "reading logs");
    let Event::Handoff {
        entry_count,
        updated_at,
        ..
    } = &cards(&conn)[0]
    else {
        unreachable!()
    };
    assert_eq!(*entry_count, 2);
    assert_eq!(updated_at, &lines[1].created_at);

    // A task that is no hand-off writes no line.
    set_state(&conn, "t1", "running", true, T3);
    assert!(crate::progress::set_progress(&conn, "t1", &Progress::custom("mine")).unwrap());
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM handoff_entries", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 2);
}

fn deliver(conn: &Connection, task: &str, id: &str, at: &str, failure: Option<&str>) {
    conn.execute(
        "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at, failure)
         VALUES (?1, 'g1', ?2, 's', 'out.md', 0, ?3, ?4)",
        params![id, task, at, failure],
    )
    .unwrap();
}

#[test]
fn only_a_clean_spoken_delivery_is_a_reply() {
    let conn = group_with_two_bros();
    let task = hand_off(&conn);
    crate::turns::reveal(&conn, &task, T3).unwrap();

    deliver(&conn, &task, "df", T3, Some("模型没回"));
    assert!(!record_reply(&conn, &task, "all clear", T3).unwrap());
    deliver(&conn, &task, "dn", T4, None);
    assert!(!record_reply(&conn, &task, "all clear", "2026-01-01T00:00:00.000Z").unwrap());
    assert!(!record_reply(&conn, &task, crate::turns::SILENT_REPLY, T4).unwrap());
    assert!(!record_reply(&conn, &task, "robroz-progress: only", T4).unwrap());
    assert!(record_reply(&conn, &task, "all clear\nrobroz-progress: done", T4).unwrap());
    // A follow-up's second step adds a second reply.
    deliver(&conn, &task, "d2", T5, None);
    assert!(record_reply(&conn, &task, "and the new logs too", T5).unwrap());

    let lines = entries(&conn, &task);
    let roles: Vec<_> = lines.iter().map(|l| (l.seq, l.role)).collect();
    assert_eq!(
        roles,
        vec![
            (1, HandoffRole::Instruction),
            (2, HandoffRole::Reply),
            (3, HandoffRole::Reply)
        ]
    );
    assert_eq!(lines[1].body, "all clear");
    assert_eq!(lines[1].bot_name.as_deref(), Some("bo"));
    // `since` returns only later lines.
    let later = transcript(&conn, "g1", &card_id(&task), Some(2))
        .unwrap()
        .unwrap();
    assert_eq!(later.entries.len(), 1);
    assert_eq!(later.entries[0].seq, 3);
    let none = transcript(&conn, "g1", &card_id(&task), Some(9))
        .unwrap()
        .unwrap();
    assert!(none.entries.is_empty());

    // Ada's own task is no hand-off: her replies write nothing.
    assert!(!record_reply(&conn, "t1", "hello", T1).unwrap());
}

// ---- visibility

#[test]
fn the_transcript_is_found_only_in_its_own_group() {
    let conn = group_with_two_bros();
    let task = hand_off(&conn);
    crate::turns::reveal(&conn, &task, T3).unwrap();
    conn.execute(
        "INSERT INTO groups (id, tenant_id, name, created_at) VALUES ('g2', 'local', 'other', ?1)",
        [T0],
    )
    .unwrap();
    assert_eq!(
        transcript(&conn, "nope", &card_id(&task), None).unwrap(),
        Err(NoTranscript::Group)
    );
    assert_eq!(
        transcript(&conn, "g2", &card_id(&task), None).unwrap(),
        Err(NoTranscript::Handoff),
        "another group's hand-off"
    );
    for id in [task.as_str(), "handoff:nope", "queue:x", "handoff:"] {
        assert_eq!(
            transcript(&conn, "g1", id, None).unwrap(),
            Err(NoTranscript::Handoff),
            "{id}"
        );
    }
    assert!(timed_events(&conn, "g2").unwrap().is_empty());
}

// ---- live stream and deletion

fn changed_cards(conn: &Connection, after: i64) -> Vec<String> {
    let mut stmt = conn
        .prepare(
            "SELECT card_id FROM group_changes WHERE group_id = 'g1' AND seq > ?1 ORDER BY seq",
        )
        .unwrap();
    let rows = stmt.query_map([after], |r| r.get(0)).unwrap();
    rows.map(Result::unwrap).collect()
}

fn head(conn: &Connection) -> i64 {
    crate::event_log::head(conn).unwrap()
}

#[test]
fn task_changes_and_new_lines_push_the_card_again() {
    let conn = group_with_two_bros();
    let task = hand_off(&conn);
    let card = card_id(&task);
    let before = head(&conn);
    crate::turns::reveal(&conn, &task, T3).unwrap();
    assert!(changed_cards(&conn, before).contains(&card), "reveal");

    let before = head(&conn);
    set_state(&conn, &task, "done", false, T4);
    assert!(changed_cards(&conn, before).contains(&card), "state");

    let before = head(&conn);
    deliver(&conn, &task, "d2", T5, None);
    record_reply(&conn, &task, "all clear", T5).unwrap();
    assert!(changed_cards(&conn, before).contains(&card), "new line");

    // The stream rebuilds just that card from its id.
    let only = [card.clone()].into_iter().collect();
    let rebuilt = crate::group_cards(&conn, "g1", crate::Cards::Only(&only))
        .unwrap()
        .unwrap();
    assert_eq!(rebuilt.len(), 1);
    assert!(matches!(
        rebuilt[0].event,
        Event::Handoff { entry_count: 2, .. }
    ));
    // `?since=` sees it change after the reveal.
    let since = crate::group_cards(&conn, "g1", crate::Cards::Since(T4))
        .unwrap()
        .unwrap();
    assert!(since.iter().any(|t| t.id == card));
}

#[test]
fn deleting_the_group_removes_its_hand_offs() {
    let conn = group_with_two_bros();
    let task = hand_off(&conn);
    crate::turns::reveal(&conn, &task, T3).unwrap();
    crate::groups::delete_rows(&conn, "g1", "g").unwrap();
    for table in ["handoffs", "handoff_entries"] {
        let n: i64 = conn
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0, "{table}");
    }
}

// ---- the route, through the real router

fn temp_paths() -> (PathBuf, PathBuf) {
    let id = uuid::Uuid::new_v4();
    let db = std::env::temp_dir().join(format!("robroz-test-{id}.db"));
    let volumes = std::env::temp_dir().join(format!("robroz-vol-{id}"));
    std::fs::create_dir_all(&volumes).unwrap();
    (db, volumes)
}

async fn get_json(app: &axum::Router, uri: &str) -> (StatusCode, Value) {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = response.into_body().collect().await.unwrap().to_bytes();
    (status, serde_json::from_slice(&bytes).unwrap())
}

#[tokio::test]
async fn the_transcript_route_answers_with_the_contract_shapes_and_codes() {
    let (path, volumes) = temp_paths();
    let host = crate::Host::open(&path, &volumes, "robroz-runner:local").unwrap();
    let app = host.router();
    let task = {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "INSERT INTO groups (id, tenant_id, name, created_at) VALUES ('g1', 'local', 'g', '{T0}');
             INSERT INTO groups (id, tenant_id, name, created_at) VALUES ('g2', 'local', 'h', '{T0}');
             INSERT INTO bots (id, tenant_id, name, owner_user_id) VALUES ('b1', 'local', 'ada', 'local-admin');
             INSERT INTO bots (id, tenant_id, name, owner_user_id) VALUES ('b2', 'local', 'bo', 'local-admin');
             INSERT INTO memberships (group_id, bot_id) VALUES ('g1', 'b1');
             INSERT INTO memberships (group_id, bot_id) VALUES ('g1', 'b2');
             INSERT INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at)
                 VALUES ('t1', 'g1', 'b1', 'go', 'done', '{T0}', '{T1}');
             INSERT INTO turns (id, group_id, message_id, bot_id, position, body, task_id, depth, created_at)
                 VALUES ('turn0', 'g1', 'm0', 'b1', 0, 'go', 't1', 0, '{T0}');
             INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at)
                 VALUES ('d1', 'g1', 't1', 's', 'out.md', 0, '{T1}');"
        ))
        .unwrap();
        let task = hand_off(&conn);
        let route = format!("/api/groups/g1/handoffs/{}/transcript", card_id(&task));
        let (status, body) = get_json(&app, &route).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "hidden: {body}");
        assert_eq!(body["code"], "handoff_not_found");
        crate::turns::reveal(&conn, &task, T3).unwrap();
        deliver_on(&conn, &task);
        task
    };
    let card = card_id(&task);
    let route = format!("/api/groups/g1/handoffs/{card}/transcript");

    let (status, body) = get_json(&app, &route).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(
        body,
        json!({
            "handoffId": card,
            "entries": [
                {"seq": 1, "role": "instruction", "botId": "b1", "botName": "ada",
                 "body": "@bo  check   the deploy logs\nthen report back", "createdAt": T1},
                {"seq": 2, "role": "reply", "botId": "b2", "botName": "bo",
                 "body": "all clear", "createdAt": T4}
            ]
        })
    );
    let (status, body) = get_json(&app, &format!("{route}?since=1")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["entries"].as_array().unwrap().len(), 1);
    assert_eq!(body["entries"][0]["seq"], 2);

    let (status, body) = get_json(&app, &format!("{route}?since=abc")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
    assert_eq!(body["code"], "bad_request");

    let (status, body) = get_json(
        &app,
        &format!("/api/groups/nope/handoffs/{card}/transcript"),
    )
    .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(body["code"], "group_not_found");
    assert!(body["error"].is_string());

    for uri in [
        format!("/api/groups/g2/handoffs/{card}/transcript"),
        "/api/groups/g1/handoffs/handoff:nope/transcript".to_string(),
        format!("/api/groups/g1/handoffs/{task}/transcript"),
    ] {
        let (status, body) = get_json(&app, &uri).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{uri}: {body}");
        assert_eq!(body["code"], "handoff_not_found", "{uri}");
        assert!(body["error"].is_string());
    }

    // The card is in the group's events, with the contract's field names.
    let (status, events) = get_json(&app, "/api/groups/g1/events").await;
    assert_eq!(status, StatusCode::OK);
    let chip = events["events"]
        .as_array()
        .unwrap()
        .iter()
        .find(|e| e["type"] == "handoff")
        .expect("a handoff card");
    assert_eq!(
        chip,
        &json!({
            "type": "handoff", "id": card, "via": "bro",
            "fromBotId": "b1", "fromBotName": "ada",
            "toBotId": "b2", "toBotName": "bo", "taskId": task,
            "parentTaskId": "t1", "brief": "check the deploy logs",
            "state": "done", "entryCount": 2,
            "createdAt": T1, "updatedAt": T4
        })
    );
    // Hand-offs never count as unread.
    let (_, unread) = get_json(&app, "/api/groups/g1/unread").await;
    let (_, unread_without) = {
        let conn = Connection::open(&path).unwrap();
        conn.execute("DELETE FROM handoffs", []).unwrap();
        get_json(&app, "/api/groups/g1/unread").await
    };
    assert_eq!(unread, unread_without);
    drop(host);
    let _ = std::fs::remove_file(&path);
    let _ = std::fs::remove_dir_all(&volumes);
}

/// Bo finishes at `T4` with a clean reply.
fn deliver_on(conn: &Connection, task: &str) {
    set_state(conn, task, "done", false, T4);
    conn.execute(
        "INSERT INTO deliveries (id, group_id, task_id, summary, path, briefing, created_at)
         VALUES ('d2', 'g1', ?1, 's', 'out.md', 0, ?2)",
        params![task, T4],
    )
    .unwrap();
    assert!(record_reply(conn, task, "all clear", T4).unwrap());
}
