use super::*;
use crate::event_log::tests::{db, T0};

fn line<'a>(message_id: &'a str) -> Line<'a> {
    Line {
        message_id,
        group_id: "g1",
        bot_id: "b1",
        prompt: "do",
        body: "@ada do",
        in_group: true,
        single: false,
    }
}

fn state_of(conn: &Connection, message_id: &str) -> String {
    conn.query_row(
        "SELECT state FROM queued_messages WHERE message_id = ?1",
        [message_id],
        |r| r.get(0),
    )
    .unwrap()
}

#[test]
fn a_bro_with_a_queued_or_running_task_is_busy_and_blocked_is_not() {
    let conn = db();
    assert!(!busy(&conn, "g1", "b1").unwrap());
    for (state, expected) in [
        ("queued", true),
        ("running", true),
        ("blocked", false),
        ("done", false),
    ] {
        conn.execute(
            "INSERT OR REPLACE INTO tasks (id, group_id, assignee_bot_id, prompt, state, created_at, updated_at)
             VALUES ('t1', 'g1', 'b1', 'do', ?1, ?2, ?2)",
            params![state, T0],
        )
        .unwrap();
        assert_eq!(busy(&conn, "g1", "b1").unwrap(), expected, "{state}");
        assert!(!busy(&conn, "dm1", "b1").unwrap(), "per group");
    }
}

#[test]
fn lines_of_a_bro_that_left_the_group_are_removed_not_run() {
    let conn = db();
    enqueue(&conn, &line("m1"), T0).unwrap();
    enqueue(&conn, &line("m2"), T0).unwrap();
    assert!(
        must_wait(&conn, "g1", "b1").unwrap(),
        "earlier lines go first"
    );
    conn.execute("DELETE FROM memberships WHERE bot_id = 'b1'", [])
        .unwrap();
    assert!(drain(&conn, T0).unwrap().is_empty());
    assert_eq!(state_of(&conn, "m1"), "removed");
    assert_eq!(state_of(&conn, "m2"), "removed");
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM tasks", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, 0);
}

#[test]
fn the_card_counts_its_place_among_waiting_lines_only() {
    let conn = db();
    for id in ["m1", "m2", "m3"] {
        enqueue(&conn, &line(id), T0).unwrap();
    }
    let position = |id: &str| match card(&conn, id).unwrap().unwrap().event {
        Event::Queue { position, .. } => position,
        _ => unreachable!(),
    };
    assert_eq!(
        (position("m1"), position("m2"), position("m3")),
        (Some(1), Some(2), Some(3))
    );
    assert!(remove(&conn, "queue:m2", T0).unwrap().is_ok());
    assert_eq!(
        (position("m1"), position("m2"), position("m3")),
        (Some(1), None, Some(2))
    );
    assert_eq!(
        remove(&conn, "queue:m2", T0).unwrap(),
        Err(NotRemoved::NotQueued)
    );
    assert_eq!(remove(&conn, "m1", T0).unwrap(), Err(NotRemoved::NotFound));
}
