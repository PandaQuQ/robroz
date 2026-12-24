use rusqlite::Connection;

use super::{
    ArtifactSlotRow, NewProtocolCheckpoint, NewProtocolSession, ProtocolStore, SessionStateUpdate,
    SCHEMA,
};

fn mem_db() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    conn
}

#[test]
fn session_checkpoint_watchdog_and_event_key_round_trip() {
    let conn = mem_db();
    ProtocolStore::create_session(
        &conn,
        &NewProtocolSession {
            id: "task_01",
            user_id: "usr_a",
            group_id: "grp_1",
            protocol_name: "task_with_approval",
            protocol_version: 1,
            role_bindings_json: r#"{"user":"usr_a","host":"host","worker":"bot_1"}"#,
            current_states_json: r#"{"user":0,"host":0,"worker":0}"#,
            max_steps: 64,
            awaiting_event_key: Some("ci.done:pr#42"),
            next_deadline_at: Some("2026-12-24T16:00:00Z"),
            now: "2026-12-24T15:50:00Z",
        },
    )
    .unwrap();

    // User isolation.
    assert!(
        ProtocolStore::get_session_for_user(&conn, "task_01", "usr_a")
            .unwrap()
            .is_some()
    );
    assert!(
        ProtocolStore::get_session_for_user(&conn, "task_01", "usr_b")
            .unwrap()
            .is_none()
    );

    // Zero-LLM deadline and event-key index queries.
    let due = ProtocolStore::list_due_deadlines(&conn, "2026-12-24T16:01:00Z").unwrap();
    assert_eq!(due.len(), 1);
    assert_eq!(due[0].id, "task_01");

    let by_evt = ProtocolStore::find_by_event_key(&conn, "ci.done:pr#42").unwrap();
    assert_eq!(by_evt.len(), 1);
    assert_eq!(by_evt[0].id, "task_01");

    // Atomic checkpoint + interrupt state update.
    ProtocolStore::record_checkpoint(
        &conn,
        "task_01",
        &NewProtocolCheckpoint {
            seq: 1,
            from_role: "worker",
            to_role: "host",
            label: "request_approval",
            states_json: r#"{"user":1,"host":3,"worker":2}"#,
            event_id: Some("evt_1"),
            created_at: "2026-12-24T15:55:00Z",
        },
        &SessionStateUpdate {
            current_states_json: r#"{"user":1,"host":3,"worker":2}"#,
            step_count: 1,
            status: "interrupted",
            interrupt_kind: Some("approval"),
            interrupt_ref_id: Some("apr_01"),
            awaiting_event_key: None,
            next_deadline_at: None,
            last_error: None,
            updated_at: "2026-12-24T15:55:00Z",
        },
    )
    .unwrap();

    let row = ProtocolStore::get_session(&conn, "task_01")
        .unwrap()
        .unwrap();
    assert_eq!(row.status, "interrupted");
    assert_eq!(row.step_count, 1);
    assert_eq!(row.interrupt_kind.as_deref(), Some("approval"));
    assert_eq!(row.interrupt_ref_id.as_deref(), Some("apr_01"));
    assert!(
        ProtocolStore::list_due_deadlines(&conn, "2026-12-24T17:00:00Z")
            .unwrap()
            .is_empty()
    );

    let cps = ProtocolStore::list_checkpoints(&conn, "task_01").unwrap();
    assert_eq!(cps.len(), 1);
    assert_eq!(cps[0].label, "request_approval");
}

#[test]
fn artifact_slot_affine_ownership_transfer_enforces_current_owner() {
    let conn = mem_db();
    ProtocolStore::create_session(
        &conn,
        &NewProtocolSession {
            id: "task_handoff",
            user_id: "usr_a",
            group_id: "grp_1",
            protocol_name: "delegated_handoff",
            protocol_version: 1,
            role_bindings_json: r#"{"worker_a":"bot_a","worker_b":"bot_b"}"#,
            current_states_json: r#"{"worker_a":0,"worker_b":0}"#,
            max_steps: 32,
            awaiting_event_key: None,
            next_deadline_at: None,
            now: "2026-12-24T16:00:00Z",
        },
    )
    .unwrap();

    ProtocolStore::upsert_artifact_slot(
        &conn,
        &ArtifactSlotRow {
            session_id: "task_handoff".into(),
            slot_id: "plan_v1".into(),
            payload_sort: "HandoffBrief".into(),
            owner_role: "worker_a".into(),
            version: 1,
            schema_hash: "sha256:abc".into(),
            content_ref: "file://artifacts/plan_v1.json".into(),
            slice_spec: Some("$.steps[0]".into()),
            updated_at: "2026-12-24T16:00:01Z".into(),
        },
    )
    .unwrap();

    // Wrong source owner is rejected.
    assert!(!ProtocolStore::transfer_artifact_slot_owner(
        &conn,
        "task_handoff",
        "plan_v1",
        "worker_b",
        "host",
        "2026-12-24T16:00:02Z",
    )
    .unwrap());

    // Valid transfer succeeds once; replay from old owner fails.
    assert!(ProtocolStore::transfer_artifact_slot_owner(
        &conn,
        "task_handoff",
        "plan_v1",
        "worker_a",
        "worker_b",
        "2026-12-24T16:00:02Z",
    )
    .unwrap());
    assert!(!ProtocolStore::transfer_artifact_slot_owner(
        &conn,
        "task_handoff",
        "plan_v1",
        "worker_a",
        "worker_b",
        "2026-12-24T16:00:03Z",
    )
    .unwrap());

    let slot = ProtocolStore::get_artifact_slot(&conn, "task_handoff", "plan_v1")
        .unwrap()
        .unwrap();
    assert_eq!(slot.owner_role, "worker_b");
    assert_eq!(slot.version, 1);
}
