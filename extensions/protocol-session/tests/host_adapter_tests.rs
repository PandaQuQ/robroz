#![cfg(feature = "protocol-session")]

use std::collections::BTreeMap;

use protoworkol::{
    protocols, ArtifactSlotMeta, EscalationTarget, HookPolicy, Label, MonitorEffect, PayloadSort,
    Role, TransitionMode,
};
use robroz_host::protocol_session::{ProtocolStore, SCHEMA};
use robroz_protocol_session::ProtocolRuntime;
use rusqlite::Connection;

fn mem_db() -> Connection {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
    conn.execute_batch(SCHEMA).unwrap();
    conn
}

#[test]
fn task_with_approval_interrupt_persists_restores_and_completes() {
    let conn = mem_db();
    let global = protocols::task_with_approval();
    let bindings = BTreeMap::from([
        ("user".to_string(), "usr_1".to_string()),
        ("host".to_string(), "host".to_string()),
        ("worker".to_string(), "bot_1".to_string()),
    ]);

    let mut rt = ProtocolRuntime::start_session(
        &conn,
        "task_apr_1",
        "usr_1",
        "grp_1",
        "task_with_approval",
        1,
        &global,
        &bindings,
        32,
        HookPolicy::default(),
        Some("2026-12-24T17:00:00Z"),
        "2026-12-24T16:30:00Z",
    )
    .unwrap();

    rt.on_event(
        &Role::new(Role::USER),
        &Role::new(Role::HOST),
        &Label::new("submit_task"),
        PayloadSort::TaskRef,
        None,
        None,
        "2026-12-24T16:30:01Z",
    )
    .unwrap();
    rt.on_event(
        &Role::new(Role::HOST),
        &Role::new(Role::WORKER),
        &Label::new("dispatch"),
        PayloadSort::TaskRef,
        None,
        None,
        "2026-12-24T16:30:02Z",
    )
    .unwrap();
    rt.on_event(
        &Role::new(Role::WORKER),
        &Role::new(Role::HOST),
        &Label::new("request_approval"),
        PayloadSort::ApprovalRequest,
        None,
        None,
        "2026-12-24T16:30:03Z",
    )
    .unwrap();
    let (outcome, effects) = rt
        .on_event(
            &Role::new(Role::HOST),
            &Role::new(Role::USER),
            &Label::new("approval_card"),
            PayloadSort::ApprovalRequest,
            None,
            None,
            "2026-12-24T16:30:04Z",
        )
        .unwrap();
    assert!(outcome.awaiting_human.is_some());
    assert!(effects
        .iter()
        .any(|e| matches!(e, MonitorEffect::AwaitHuman { .. })));

    let interrupted = ProtocolStore::get_session(&conn, "task_apr_1")
        .unwrap()
        .unwrap();
    assert_eq!(interrupted.status, "interrupted");
    assert_eq!(interrupted.step_count, 4);

    // Simulate host crash & restore purely from SQLite.
    drop(rt);
    let mut restored =
        ProtocolRuntime::restore(&conn, "task_apr_1", &global, HookPolicy::default()).unwrap();
    assert_eq!(restored.driver.monitor().step_count(), 4);

    restored
        .on_event(
            &Role::new(Role::USER),
            &Role::new(Role::HOST),
            &Label::new("approve"),
            PayloadSort::ApprovalDecision,
            None,
            None,
            "2026-12-24T16:31:00Z",
        )
        .unwrap();
    restored
        .on_event(
            &Role::new(Role::HOST),
            &Role::new(Role::WORKER),
            &Label::new("approved"),
            PayloadSort::ApprovalDecision,
            None,
            None,
            "2026-12-24T16:31:01Z",
        )
        .unwrap();
    restored
        .on_event(
            &Role::new(Role::WORKER),
            &Role::new(Role::HOST),
            &Label::new("complete"),
            PayloadSort::Text,
            None,
            None,
            "2026-12-24T16:31:02Z",
        )
        .unwrap();
    let (final_outcome, _) = restored
        .on_event(
            &Role::new(Role::HOST),
            &Role::new(Role::USER),
            &Label::new("deliver"),
            PayloadSort::Text,
            None,
            None,
            "2026-12-24T16:31:03Z",
        )
        .unwrap();
    assert!(final_outcome.completed);

    let done = ProtocolStore::get_session(&conn, "task_apr_1")
        .unwrap()
        .unwrap();
    assert_eq!(done.status, "completed");
    assert_eq!(done.step_count, 8);
    assert_eq!(
        ProtocolStore::list_checkpoints(&conn, "task_apr_1")
            .unwrap()
            .len(),
        8
    );
}

#[test]
fn zero_copy_slot_handoff_control_only_and_watchdog_escalation() {
    let conn = mem_db();
    let global = protocols::delegated_handoff();
    let mut policy = HookPolicy::default();
    policy
        .label_modes
        .insert("submit_task".into(), TransitionMode::ControlOnly);
    policy.label_modes.insert(
        "handoff".into(),
        TransitionMode::HostTransform {
            transform_name: "slice_plan_for_worker_b".into(),
            input_slots: vec!["plan_slot".into()],
            output_slot: "plan_slot_b".into(),
        },
    );

    let mut rt = ProtocolRuntime::start_session(
        &conn,
        "task_zc_1",
        "usr_1",
        "grp_1",
        "delegated_handoff",
        1,
        &global,
        &BTreeMap::new(),
        32,
        policy,
        Some("2026-12-24T16:35:00Z"),
        "2026-12-24T16:30:00Z",
    )
    .unwrap();

    rt.register_slot(
        ArtifactSlotMeta {
            slot_id: "plan_slot".into(),
            schema_uri: "urn:robroz:sort:HandoffBrief".into(),
            owner_role: Role::new(Role::WORKER_A),
            version: 1,
            digest: "sha256:plan1".into(),
            slice_hint: Some("$.phase2".into()),
        },
        "HandoffBrief",
        "file://slots/plan.json",
        "2026-12-24T16:30:00Z",
    )
    .unwrap();

    // ControlOnly emits 0 LLM dispatches.
    let (_, e1) = rt
        .on_event(
            &Role::new(Role::USER),
            &Role::new(Role::HOST),
            &Label::new("submit_task"),
            PayloadSort::TaskRef,
            None,
            None,
            "2026-12-24T16:30:01Z",
        )
        .unwrap();
    assert!(e1.is_empty());
    assert!(rt.adapter.dispatches.is_empty());

    // Dispatch to worker_a schedules a SQLite deadline for the zero-LLM watchdog.
    rt.on_event(
        &Role::new(Role::HOST),
        &Role::new(Role::WORKER_A),
        &Label::new("dispatch"),
        PayloadSort::TaskRef,
        None,
        None,
        "2026-12-24T16:30:02Z",
    )
    .unwrap();
    let due = ProtocolStore::list_due_deadlines(&conn, "2026-12-24T16:40:00Z").unwrap();
    assert_eq!(due.len(), 1);

    // 1st timeout nudges (DispatchAgent), 2nd timeout escalates to AwaitHuman(User).
    let t1 = rt
        .on_timeout(&Role::new(Role::WORKER_A), "2026-12-24T16:40:01Z")
        .unwrap();
    assert!(t1
        .iter()
        .any(|e| matches!(e, MonitorEffect::DispatchAgent { .. })));
    let t2 = rt
        .on_timeout(&Role::new(Role::WORKER_A), "2026-12-24T16:45:01Z")
        .unwrap();
    assert!(matches!(
        t2.as_slice(),
        [MonitorEffect::AwaitHuman {
            target: EscalationTarget::User,
            ..
        }]
    ));

    // HostTransform handoff transfers affine ownership to host with zero LLM calls.
    let (_, handoff_effects) = rt
        .on_event(
            &Role::new(Role::WORKER_A),
            &Role::new(Role::HOST),
            &Label::new("handoff"),
            PayloadSort::HandoffBrief,
            Some("plan_slot"),
            None,
            "2026-12-24T16:46:00Z",
        )
        .unwrap();
    assert!(matches!(
        handoff_effects.as_slice(),
        [MonitorEffect::RunHostTransform { .. }]
    ));

    let slot_row = ProtocolStore::get_artifact_slot(&conn, "task_zc_1", "plan_slot")
        .unwrap()
        .unwrap();
    assert_eq!(slot_row.owner_role, "host");
}
