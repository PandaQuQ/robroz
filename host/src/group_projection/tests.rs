use rusqlite::Connection;

use super::{CanonicalLogRow, GroupProjectionStore, RoomDigestRow, SCHEMA};

#[test]
fn group_projection_store_persists_leader_log_cursors_and_digest() {
    let conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE groups (id TEXT PRIMARY KEY, name TEXT NOT NULL, leader_bot_id TEXT);
         CREATE TABLE memberships (group_id TEXT NOT NULL, bot_id TEXT NOT NULL);
         INSERT INTO groups (id, name, leader_bot_id) VALUES ('g1', 'ops', NULL);
         INSERT INTO memberships (group_id, bot_id) VALUES ('g1', 'bot_pm');
         INSERT INTO memberships (group_id, bot_id) VALUES ('g1', 'bot_be');
         INSERT INTO memberships (group_id, bot_id) VALUES ('g1', 'bot_fe');",
    )
    .unwrap();
    conn.execute_batch(SCHEMA).unwrap();

    GroupProjectionStore::set_leader_bot_id(&conn, "g1", Some("bot_pm")).unwrap();
    assert_eq!(
        GroupProjectionStore::get_leader_bot_id(&conn, "g1").unwrap(),
        Some("bot_pm".to_string())
    );

    let seq1 = GroupProjectionStore::append_canonical_log(
        &conn,
        &CanonicalLogRow {
            group_id: "g1".into(),
            seq: 0,
            sender: "user".into(),
            timestamp_utc: "2026-12-24T18:30:00Z".into(),
            summary_text: "ship v0.2".into(),
            slot_refs_json: "[]".into(),
            is_milestone: true,
        },
        "2026-12-24T18:30:00Z",
    )
    .unwrap();
    assert_eq!(seq1, 1);

    GroupProjectionStore::save_room_digest(
        &conn,
        &RoomDigestRow {
            group_id: "g1".into(),
            digest_hash: "sha256:m1".into(),
            covered_through_seq: 1,
            content: "Goal: ship v0.2".into(),
        },
        "2026-12-24T18:30:00Z",
    )
    .unwrap();
    assert_eq!(
        GroupProjectionStore::load_room_digest(&conn, "g1")
            .unwrap()
            .unwrap()
            .digest_hash,
        "sha256:m1"
    );

    // Only leader consumes seq 1; bot_be & bot_fe stay dormant with read_seq=0.
    GroupProjectionStore::save_role_cursor(
        &conn,
        "g1",
        "bot_pm",
        1,
        "sha256:m1",
        "2026-12-24T18:30:01Z",
    )
    .unwrap();
    let status = GroupProjectionStore::load_protocol_status_view(&conn, "g1").unwrap();
    assert_eq!(status.head_seq, 1);
    assert_eq!(
        status.compact,
        "bot_pm:idle(1/1) bot_be:dormant(0/1) bot_fe:dormant(0/1)"
    );
}
