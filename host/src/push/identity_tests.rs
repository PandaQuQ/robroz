use super::*;
use crate::Host;

struct Temp(std::path::PathBuf);

impl Temp {
    fn new() -> Self {
        let p = std::env::temp_dir().join(format!("robroz-vapid-reset-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&p).unwrap();
        Self(p)
    }

    fn open(&self) -> Host {
        Host::open(
            &self.0.join("robroz.db"),
            self.0.join("volumes"),
            "robroz-runner:test",
        )
        .unwrap()
    }

    fn conn(&self) -> Connection {
        Connection::open(self.0.join("robroz.db")).unwrap()
    }

    fn stored(&self) -> String {
        self.conn()
            .query_row(
                "SELECT vapid_fingerprint FROM push_meta WHERE id = 1",
                [],
                |r| r.get(0),
            )
            .unwrap()
    }

    fn seed(&self) {
        self.conn()
            .execute_batch(
                "INSERT INTO push_subscriptions
                   (id, user_id, token_id, endpoint, endpoint_host, p256dh, auth, created_at)
                 VALUES
                   ('s1', 'local-admin', 'local-admin', 'https://fcm.googleapis.com/fcm/send/one', '***.googleapis.com', 'subscriber-public-one', 'subscriber-auth-one', '2026-12-30T00:00:00.000Z'),
                   ('s2', 'local-admin', 'local-admin', 'https://fcm.googleapis.com/fcm/send/two', '***.googleapis.com', 'subscriber-public-two', 'subscriber-auth-two', '2026-12-30T00:00:00.000Z');
                 INSERT INTO push_pending
                   (id, subscription_id, user_id, group_id, kind, source_table, source_id, created_at_ms, not_before_ms, expires_at_ms)
                 VALUES
                   ('p1', 's1', 'local-admin', 'g1', 'delivery', 'deliveries', 'd1', 0, 0, 9999999999999),
                   ('p2', 's2', 'local-admin', 'g1', 'delivery', 'deliveries', 'd2', 0, 0, 9999999999999);
                 INSERT INTO push_coalesce_state (subscription_id, group_id, kind, last_sent_at_ms)
                 VALUES ('s1', 'g1', 'delivery', 0);",
            )
            .unwrap();
    }

    fn counts(&self) -> Vec<i64> {
        let c = self.conn();
        ["push_subscriptions", "push_pending", "push_coalesce_state"]
            .iter()
            .map(|t| {
                c.query_row(&format!("SELECT COUNT(*) FROM {t}"), [], |r| r.get(0))
                    .unwrap()
            })
            .collect()
    }
}

impl Drop for Temp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn take_logs() -> Vec<String> {
    CAPTURED_LOGS.with(|logs| std::mem::take(&mut *logs.borrow_mut()))
}

#[test]
fn vapid_fingerprint_first_start_stores_it_and_keeps_subscriptions() {
    take_logs();
    let t = Temp::new();
    let host = t.open();
    let public = URL_SAFE_NO_PAD
        .decode(host.push.vapid.public_key_b64())
        .unwrap();
    let expected = URL_SAFE_NO_PAD.encode(Sha256::digest(&public));
    assert_eq!(t.stored(), expected);
    drop(host);

    // An existing database upgraded from before the fingerprint was stored.
    t.seed();
    t.conn().execute("DELETE FROM push_meta", []).unwrap();
    let host = t.open();
    assert_eq!(t.stored(), fingerprint(&host.push.vapid));
    assert_eq!(t.stored(), expected);
    assert_eq!(t.counts(), vec![2, 2, 1]);
    assert!(take_logs().is_empty());
}

#[test]
fn vapid_fingerprint_same_key_is_a_no_op() {
    let t = Temp::new();
    drop(t.open());
    t.seed();
    let before = t.stored();
    take_logs();
    let host = t.open();
    assert_eq!(t.stored(), before);
    assert_eq!(t.stored(), fingerprint(&host.push.vapid));
    assert_eq!(t.counts(), vec![2, 2, 1]);
    assert!(take_logs().is_empty());
    let mut conn = t.conn();
    let changes = conn.total_changes();
    sync(&mut conn, &host.push.vapid).unwrap();
    assert_eq!(conn.total_changes(), changes);
}

#[test]
fn vapid_fingerprint_changed_key_clears_subscriptions_and_warns_once() {
    let t = Temp::new();
    drop(t.open());
    t.seed();
    let old = t.stored();
    // As when the database is restored without its original key file.
    std::fs::remove_file(t.0.join("vapid-private.key")).unwrap();
    take_logs();
    let host = t.open();
    let new = fingerprint(&host.push.vapid);
    assert_ne!(old, new);
    assert_eq!(t.counts(), vec![0, 0, 0]);
    assert_eq!(t.stored(), new);
    let logs = take_logs();
    assert_eq!(logs.len(), 1, "{logs:?}");
    assert!(logs[0].starts_with("warn: "));
    assert!(logs[0].contains("deleted 2 subscriptions and 2 pending notifications"));
    assert!(logs[0].contains(&format!("old fingerprint={}", short(&old))));
    assert!(logs[0].contains(&format!("new fingerprint={}", short(&new))));

    drop(host);
    drop(t.open());
    assert!(
        take_logs().is_empty(),
        "the new fingerprint was already recorded"
    );
}

#[test]
fn vapid_fingerprint_change_log_contains_no_key_material() {
    let t = Temp::new();
    let host = t.open();
    let key_path = t.0.join("vapid-private.key");
    let old_private = std::fs::read_to_string(&key_path)
        .unwrap()
        .trim()
        .to_string();
    let old_public = host.push.vapid.public_key_b64().to_string();
    let old_fp = t.stored();
    drop(host);
    t.seed();

    // Replace the key file with another VAPID key.
    let replacement = VapidKeyPair::generate().unwrap();
    let new_private = replacement.raw_secret_b64_for_test();
    std::fs::write(&key_path, format!("{new_private}\n")).unwrap();
    take_logs();
    let host = t.open();
    assert_eq!(
        host.push.vapid.public_key_b64(),
        replacement.public_key_b64()
    );
    let logs = take_logs();
    assert_eq!(logs.len(), 1);
    let log = &logs[0];
    for secret in [
        old_private.as_str(),
        new_private.as_str(),
        old_public.as_str(),
        replacement.public_key_b64(),
        old_fp.as_str(),
        t.stored().as_str(),
        "subscriber-public-one",
        "subscriber-auth-one",
        "subscriber-public-two",
        "subscriber-auth-two",
        "https://fcm.googleapis.com/fcm/send/one",
        "https://fcm.googleapis.com/fcm/send/two",
    ] {
        assert!(!log.contains(secret), "log contains key material");
    }
    assert_eq!(t.stored(), fingerprint(&replacement));
    assert!(!t.stored().contains(&new_private));
}

#[test]
fn vapid_fingerprint_change_rolls_back_if_reset_fails() {
    let t = Temp::new();
    drop(t.open());
    t.seed();
    let old = t.stored();
    t.conn()
        .execute_batch(
            "CREATE TRIGGER fail_push_reset BEFORE UPDATE ON push_meta
             BEGIN SELECT RAISE(ABORT, 'test failure'); END;",
        )
        .unwrap();
    std::fs::remove_file(t.0.join("vapid-private.key")).unwrap();
    take_logs();
    let result = Host::open(
        &t.0.join("robroz.db"),
        t.0.join("volumes"),
        "robroz-runner:test",
    );
    assert!(result.is_err());
    assert_eq!(t.counts(), vec![2, 2, 1]);
    assert_eq!(t.stored(), old);
    assert!(take_logs().is_empty());
}
