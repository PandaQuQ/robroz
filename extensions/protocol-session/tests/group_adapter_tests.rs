#![cfg(feature = "protocol-session")]

use std::sync::{Arc, Mutex};

use protoworkol::{
    CanonicalLogEntry, GroupHostAdapter, IncomingGroupMessage, ProjectionBudget, Role, RoomDigest,
    SlotRef, UnmentionedAgentPolicy,
};
use robroz_host::group_projection::SCHEMA as GROUP_SCHEMA;
use robroz_protocol_session::GroupRoutingRuntime;
use rusqlite::Connection;

fn setup_conn() -> Arc<Mutex<Connection>> {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE groups (id TEXT PRIMARY KEY, name TEXT NOT NULL, leader_bot_id TEXT);
         CREATE TABLE memberships (group_id TEXT NOT NULL, bot_id TEXT NOT NULL);
         INSERT INTO groups (id, name, leader_bot_id) VALUES ('room_ops', 'Ops', 'bot_pm');
         INSERT INTO memberships (group_id, bot_id) VALUES ('room_ops', 'bot_pm');
         INSERT INTO memberships (group_id, bot_id) VALUES ('room_ops', 'bot_be');
         INSERT INTO memberships (group_id, bot_id) VALUES ('room_ops', 'bot_fe');",
    )
    .unwrap();
    conn.execute_batch(GROUP_SCHEMA).unwrap();
    Arc::new(Mutex::new(conn))
}

#[test]
fn end_to_end_leader_routing_three_tier_projection_and_shared_watermarks() {
    let conn = setup_conn();
    let mut rt = GroupRoutingRuntime::new(conn, UnmentionedAgentPolicy::Silence);

    rt.adapter_mut()
        .save_room_digest(
            "room_ops",
            &RoomDigest {
                digest_hash: "sha256:m1".into(),
                covered_through_seq: 1,
                content: "Goal: ship v0.2 group projection.".into(),
            },
        )
        .unwrap();

    // 1. Unmentioned human message -> activates ONLY leader (`bot_pm`); bot_be & bot_fe stay Dormant.
    let (seq1, d1) = rt
        .ingest_and_route(
            "room_ops",
            IncomingGroupMessage {
                seq: 0,
                sender: Role::new(Role::USER),
                sender_is_human: true,
                mentions: vec![],
            },
            &CanonicalLogEntry {
                seq: 0,
                sender: Role::new(Role::USER),
                timestamp_utc: "2026-12-24T18:35:00Z".into(),
                summary_text: "Kick off v0.2 integration".into(),
                slot_refs: vec![],
                is_milestone: true,
            },
        )
        .unwrap();
    assert_eq!(seq1, 1);
    assert_eq!(d1.activate, vec![Role::new("bot_pm")]);
    assert!(d1.append_to_log);

    // Leader projects & commits seq 1; bot_be & bot_fe remain dormant(0/1).
    let p_pm = rt
        .project_for_role(
            "room_ops",
            &Role::new("bot_pm"),
            "ROBROZ v0.2",
            &ProjectionBudget::default(),
        )
        .unwrap();
    assert_eq!(
        p_pm.room_status.render_compact(),
        "bot_pm:active(0/1) bot_be:dormant(0/1) bot_fe:dormant(0/1)"
    );
    rt.commit_role_turn(
        "room_ops",
        &Role::new("bot_pm"),
        p_pm.next_last_seen_seq,
        &p_pm.digest_hash,
    )
    .unwrap();

    // 2. Leader explicitly mentions @bot_be with a SlotRef -> activates ONLY bot_be.
    let (seq2, d2) = rt
        .ingest_and_route(
            "room_ops",
            IncomingGroupMessage {
                seq: 0,
                sender: Role::new("bot_pm"),
                sender_is_human: false,
                mentions: vec![Role::new("bot_be")],
            },
            &CanonicalLogEntry {
                seq: 0,
                sender: Role::new("bot_pm"),
                timestamp_utc: "2026-12-24T18:35:10Z".into(),
                summary_text: "Implement GroupHostAdapter".into(),
                slot_refs: vec![SlotRef {
                    slot_id: "spec_v02".into(),
                    schema_uri: "urn:protoworkol:doc".into(),
                    version: 2,
                    digest: "sha256:s2".into(),
                    slice_hint: Some("section-4".into()),
                }],
                is_milestone: false,
            },
        )
        .unwrap();
    assert_eq!(seq2, 2);
    assert_eq!(d2.activate, vec![Role::new("bot_be")]);

    // bot_be wakes up and gets:
    // - Byte-identical Tier 1 stable_prefix (non-milestone)
    // - Exact shared RoomStatusSnapshot showing bot_pm:idle(1/2), bot_be:active(0/2), bot_fe:dormant(0/2)
    // - Full missed history [seq 1, seq 2] with 1-line SlotRef pointer
    let p_be = rt
        .project_for_role(
            "room_ops",
            &Role::new("bot_be"),
            "ROBROZ v0.2",
            &ProjectionBudget::default(),
        )
        .unwrap();
    assert_eq!(p_be.stable_prefix, p_pm.stable_prefix);
    assert_eq!(
        p_be.room_status.render_compact(),
        "bot_pm:idle(1/2) bot_be:active(0/2) bot_fe:dormant(0/2)"
    );
    assert_eq!(p_be.delta_entries.len(), 2);
    assert_eq!(
        p_be.delta_entries[1].slot_pointers,
        vec!["slot:spec_v02 kind=urn:protoworkol:doc v=2 slice=section-4"]
    );

    rt.commit_role_turn(
        "room_ops",
        &Role::new("bot_be"),
        p_be.next_last_seen_seq,
        &p_be.digest_hash,
    )
    .unwrap();
    let final_status = rt.adapter_mut().load_room_status("room_ops").unwrap();
    assert_eq!(
        final_status.render_compact(),
        "bot_pm:idle(1/2) bot_be:idle(2/2) bot_fe:dormant(0/2)"
    );
}
