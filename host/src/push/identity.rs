//! Keeps push subscriptions tied to the VAPID key that created them.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rusqlite::{Connection, OptionalExtension, TransactionBehavior};
use sha2::{Digest, Sha256};

use crate::push::vapid::VapidKeyPair;

#[cfg(test)]
thread_local! {
    pub(crate) static CAPTURED_LOGS: std::cell::RefCell<Vec<String>> =
        const { std::cell::RefCell::new(Vec::new()) };
}

/// SHA-256 of the uncompressed VAPID public key, as base64url without padding.
pub(crate) fn fingerprint(vapid: &VapidKeyPair) -> String {
    let public = URL_SAFE_NO_PAD
        .decode(vapid.public_key_b64())
        .expect("VAPID public key is base64url");
    URL_SAFE_NO_PAD.encode(Sha256::digest(public))
}

fn short(fp: &str) -> String {
    fp.chars().take(8).collect()
}

fn warn(line: String) {
    eprintln!("{line}");
    #[cfg(test)]
    CAPTURED_LOGS.with(|logs| logs.borrow_mut().push(line));
}

/// Records the current VAPID fingerprint. If the key changed since the last
/// start, removes every subscription and pending notification atomically.
pub(crate) fn sync(conn: &mut Connection, vapid: &VapidKeyPair) -> rusqlite::Result<()> {
    let current = fingerprint(vapid);
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let stored: Option<String> = tx
        .query_row(
            "SELECT vapid_fingerprint FROM push_meta WHERE id = 1",
            [],
            |r| r.get(0),
        )
        .optional()?;
    match stored {
        None => {
            tx.execute(
                "INSERT INTO push_meta (id, vapid_fingerprint) VALUES (1, ?1)",
                [&current],
            )?;
            tx.commit()?;
        }
        Some(old) if old == current => {}
        Some(old) => {
            let pending = tx.execute("DELETE FROM push_pending", [])?;
            tx.execute("DELETE FROM push_coalesce_state", [])?;
            let subscriptions = tx.execute("DELETE FROM push_subscriptions", [])?;
            tx.execute(
                "UPDATE push_meta SET vapid_fingerprint = ?1 WHERE id = 1",
                [&current],
            )?;
            tx.commit()?;
            warn(format!(
                "warn: push: VAPID key changed; deleted {subscriptions} subscriptions and {pending} pending notifications (old fingerprint={}, new fingerprint={})",
                short(&old),
                short(&current)
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "identity_tests.rs"]
mod tests;
