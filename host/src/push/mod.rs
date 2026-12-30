//! Standard Web Push for the same-origin PWA web client (contract-v0.4.15).
//!
//! - VAPID (RFC 8292, ES256) with host-held P-256 key pair (`<db dir>/vapid-private.key`, mode `0600`).
//! - Mandatory RFC 8291 `aes128gcm` payload encryption (RFC 8188).
//! - SSRF defense with DNS re-resolution and IP pinning before every send and retry.
//! - Token-bound subscriptions, 10/user cap, 30s coalescing, 30/min rate limit (approvals exempt),
//!   and delivery-only live-SSE suppression per (token, group).

pub(crate) mod crypto;
pub(crate) mod identity;
pub(crate) mod sender;
pub(crate) mod transport;
pub(crate) mod vapid;

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Extension;
use chrono::Utc;
use robroz_contract::{
    push_redacted_endpoint_host, push_resolved_addresses_allowed, validate_push_endpoint,
    CreatePushSubscription, PushError, PushSubscriptionInfo, PushSubscriptions, VapidPublicKey,
    PUSH_SUBSCRIPTIONS_PER_USER_MAX,
};
use rusqlite::{params, OptionalExtension};
use serde_json::json;

use crate::extract::Path as AxumPath;
use crate::push::crypto::{parse_auth_secret, parse_ua_public_key};
use crate::push::transport::{PushResolver, PushTransport, SystemPushResolver, UreqPushTransport};
use crate::push::vapid::VapidKeyPair;
use crate::users::{self, CurrentTokenId, CurrentUser};
use crate::{db_error, lock_db, new_id, now_rfc3339, AppState};

pub(crate) use sender::{delete_subscriptions_for_token, migrate, push_once};

/// Tracks live SSE streams per `(token_id, group_id)`.
#[derive(Clone, Default)]
pub(crate) struct LiveSseTracker {
    counts: Arc<Mutex<HashMap<(String, String), usize>>>,
}

impl LiveSseTracker {
    pub(crate) fn register(&self, token_id: String, group_id: String) -> LiveSseGuard {
        let key = (token_id, group_id);
        let mut map = self.counts.lock().expect("live sse lock poisoned");
        *map.entry(key.clone()).or_insert(0) += 1;
        LiveSseGuard {
            counts: self.counts.clone(),
            key,
        }
    }

    pub(crate) fn is_live(&self, token_id: &str, group_id: &str) -> bool {
        let map = self.counts.lock().expect("live sse lock poisoned");
        map.get(&(token_id.to_string(), group_id.to_string()))
            .copied()
            .unwrap_or(0)
            > 0
    }
}

/// RAII guard held by an active SSE stream; decrements the `(token_id, group_id)`
/// live count on drop.
pub(crate) struct LiveSseGuard {
    counts: Arc<Mutex<HashMap<(String, String), usize>>>,
    key: (String, String),
}

impl Drop for LiveSseGuard {
    fn drop(&mut self) {
        let mut map = self.counts.lock().expect("live sse lock poisoned");
        if let Some(count) = map.get_mut(&self.key) {
            if *count <= 1 {
                map.remove(&self.key);
            } else {
                *count -= 1;
            }
        }
    }
}

/// Shared Web Push runtime state held by `Host` and `AppState`.
#[derive(Clone)]
pub(crate) struct PushRuntime {
    pub(crate) vapid: Arc<VapidKeyPair>,
    pub(crate) resolver: Arc<dyn PushResolver>,
    pub(crate) transport: Arc<dyn PushTransport>,
    pub(crate) live_sse: LiveSseTracker,
}

impl PushRuntime {
    pub(crate) fn open(db_path: &Path) -> Result<Self, String> {
        let vapid = Arc::new(VapidKeyPair::load_or_create(db_path)?);
        Ok(Self {
            vapid,
            resolver: Arc::new(SystemPushResolver),
            transport: Arc::new(UreqPushTransport),
            live_sse: LiveSseTracker::default(),
        })
    }
}

fn push_error_response(err: PushError) -> Response {
    let status = StatusCode::from_u16(err.status()).unwrap_or(StatusCode::BAD_REQUEST);
    let code = err.code();
    (
        status,
        crate::extract::Json(json!({ "error": code, "code": code })),
    )
        .into_response()
}

fn bad_request_response(msg: &str) -> Response {
    (
        StatusCode::BAD_REQUEST,
        crate::extract::Json(json!({ "error": msg, "code": "bad_request" })),
    )
        .into_response()
}

fn require_user_record(state: &AppState, user_id: &str) -> Result<(), Box<Response>> {
    let conn = lock_db(state);
    match users::load(&conn, user_id) {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Err(Box::new(push_error_response(PushError::UserRecordMissing))),
        Err(err) => Err(Box::new(db_error(err))),
    }
}

// ---------------------------------------------------------------------------
// HTTP Handlers
// ---------------------------------------------------------------------------

/// `GET /api/push/vapid-public-key`
/// Validation order: 401 token_rejected -> 403 push_user_record_missing -> 200.
pub(crate) async fn get_vapid_public_key(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    if let Err(resp) = require_user_record(&state, &user.0) {
        return *resp;
    }
    let body = VapidPublicKey {
        public_key: state.push.vapid.public_key_b64().to_string(),
    };
    let mut resp = (StatusCode::OK, crate::extract::Json(body)).into_response();
    resp.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    resp
}

/// `GET /api/me/push-subscriptions`
/// Validation order: 401 token_rejected -> 403 push_user_record_missing -> 200.
pub(crate) async fn list_subscriptions(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    let conn = lock_db(&state);
    match users::load(&conn, &user.0) {
        Ok(Some(_)) => {}
        Ok(None) => return push_error_response(PushError::UserRecordMissing),
        Err(err) => return db_error(err),
    }
    let now = Utc::now();
    if let Err(err) = sender::prune_expired_subscriptions(&conn, now.timestamp_millis()) {
        return db_error(err);
    }
    if let Err(err) = sender::prune_revoked_or_expired_token_subscriptions(&conn, now) {
        return db_error(err);
    }
    let mut stmt = match conn.prepare(
        "SELECT id, created_at, last_success_at, endpoint_host
         FROM push_subscriptions
         WHERE user_id = ?1
         ORDER BY created_at DESC, rowid DESC",
    ) {
        Ok(s) => s,
        Err(err) => return db_error(err),
    };
    let rows = match stmt.query_map([&user.0], |r| {
        Ok(PushSubscriptionInfo {
            id: r.get(0)?,
            created_at: r.get(1)?,
            last_success_at: r.get(2)?,
            endpoint_host: r.get(3)?,
        })
    }) {
        Ok(r) => r,
        Err(err) => return db_error(err),
    };
    let mut subscriptions = Vec::new();
    for row in rows {
        match row {
            Ok(info) => subscriptions.push(info),
            Err(err) => return db_error(err),
        }
    }
    (
        StatusCode::OK,
        crate::extract::Json(PushSubscriptions { subscriptions }),
    )
        .into_response()
}

/// `POST /api/me/push-subscriptions`
/// Validation order:
/// 1. 401 token_rejected
/// 2. 403 push_user_record_missing
/// 3. 400 bad_request (malformed JSON / unknown fields), then endpoint -> keys (incl. P-256 curve) -> expiration -> DNS check
/// 4. 409 push_subscription_conflict -> 409 push_subscription_limit_reached
/// 5. 201 new / 200 updated
pub(crate) async fn create_subscription(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    Extension(token_id): Extension<CurrentTokenId>,
    _headers: HeaderMap,
    body: Bytes,
) -> Response {
    // Step 2: 403 push_user_record_missing BEFORE body parsing.
    if let Err(resp) = require_user_record(&state, &user.0) {
        return *resp;
    }

    // Step 3a: JSON parse (CreatePushSubscription has deny_unknown_fields).
    let req: CreatePushSubscription = match serde_json::from_slice(&body) {
        Ok(v) => v,
        Err(_) => return bad_request_response("invalid request body"),
    };

    // Step 3b: contract validation in exact order: endpoint -> keys (+ curve check) -> expiration.
    let host = match validate_push_endpoint(&req.endpoint) {
        Ok(h) => h,
        Err(e) => return push_error_response(e),
    };
    if parse_ua_public_key(&req.keys.p256dh).is_err() || parse_auth_secret(&req.keys.auth).is_err()
    {
        return push_error_response(PushError::KeysInvalid);
    }
    let now = Utc::now();
    let now_ms_u64 = u64::try_from(now.timestamp_millis().max(0)).unwrap_or(0);
    if let Err(e) = req.validate(now_ms_u64) {
        return push_error_response(e);
    }
    let endpoint_host = match push_redacted_endpoint_host(&req.endpoint) {
        Ok(h) => h,
        Err(e) => return push_error_response(e),
    };

    // Step 3c: DNS check at registration (off DB lock).
    match state.push.resolver.resolve(&host) {
        Ok(addrs) if push_resolved_addresses_allowed(&addrs) => {}
        _ => return push_error_response(PushError::EndpointForbidden),
    }

    let exp_i64: Option<i64> = match req.expiration_time {
        Some(ms) => match i64::try_from(ms) {
            Ok(v) => Some(v),
            Err(_) => return push_error_response(PushError::ExpirationInvalid),
        },
        None => None,
    };

    // Step 4 & 5: atomic conflict check, cap check, and insert/update under the DB lock.
    let conn = lock_db(&state);
    let now_ms = now.timestamp_millis();
    if let Err(err) = sender::prune_expired_subscriptions(&conn, now_ms) {
        return db_error(err);
    }
    if let Err(err) = sender::prune_revoked_or_expired_token_subscriptions(&conn, now) {
        return db_error(err);
    }

    let existing: Option<(String, String, String, Option<String>)> = match conn
        .query_row(
            "SELECT id, user_id, created_at, last_success_at FROM push_subscriptions WHERE endpoint = ?1",
            [&req.endpoint],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .optional()
    {
        Ok(v) => v,
        Err(err) => return db_error(err),
    };

    if let Some((id, owner_id, created_at, last_success_at)) = existing {
        if owner_id != user.0 {
            return push_error_response(PushError::SubscriptionConflict);
        }
        if let Err(err) = conn.execute(
            "UPDATE push_subscriptions
             SET token_id = ?1, endpoint_host = ?2, p256dh = ?3, auth = ?4, expiration_time = ?5
             WHERE id = ?6",
            params![
                token_id.0,
                endpoint_host,
                req.keys.p256dh,
                req.keys.auth,
                exp_i64,
                id
            ],
        ) {
            return db_error(err);
        }
        let info = PushSubscriptionInfo {
            id,
            created_at,
            last_success_at,
            endpoint_host,
        };
        return (StatusCode::OK, crate::extract::Json(info)).into_response();
    }

    let count: i64 = match conn.query_row(
        "SELECT COUNT(*) FROM push_subscriptions WHERE user_id = ?1",
        [&user.0],
        |r| r.get(0),
    ) {
        Ok(c) => c,
        Err(err) => return db_error(err),
    };
    if usize::try_from(count.max(0)).unwrap_or(usize::MAX) >= PUSH_SUBSCRIPTIONS_PER_USER_MAX {
        return push_error_response(PushError::SubscriptionLimitReached);
    }

    let id = new_id();
    let created_at = now_rfc3339();
    if let Err(err) = conn.execute(
        "INSERT INTO push_subscriptions
            (id, user_id, token_id, endpoint, endpoint_host, p256dh, auth, expiration_time, created_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            id,
            user.0,
            token_id.0,
            req.endpoint,
            endpoint_host,
            req.keys.p256dh,
            req.keys.auth,
            exp_i64,
            created_at
        ],
    ) {
        return db_error(err);
    }
    let info = PushSubscriptionInfo {
        id,
        created_at,
        last_success_at: None,
        endpoint_host,
    };
    (StatusCode::CREATED, crate::extract::Json(info)).into_response()
}

/// `DELETE /api/me/push-subscriptions/{id}`
/// Validation order: 401 token_rejected -> 404 push_subscription_not_found (another user's) -> 403 push_user_record_missing -> 204.
pub(crate) async fn delete_subscription(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    let owner: Option<String> = match conn
        .query_row(
            "SELECT user_id FROM push_subscriptions WHERE id = ?1",
            [&id],
            |r| r.get(0),
        )
        .optional()
    {
        Ok(v) => v,
        Err(err) => return db_error(err),
    };
    // 404 before 403 when the id belongs to another user (admins included).
    if let Some(owner_id) = owner.as_deref() {
        if owner_id != user.0 {
            return push_error_response(PushError::SubscriptionNotFound);
        }
    }
    // 403 if the caller has no user record.
    match users::load(&conn, &user.0) {
        Ok(Some(_)) => {}
        Ok(None) => return push_error_response(PushError::UserRecordMissing),
        Err(err) => return db_error(err),
    }
    if owner.is_some() {
        if let Err(err) = sender::delete_subscription_by_id(&conn, &id) {
            return db_error(err);
        }
    }
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
mod tests;
