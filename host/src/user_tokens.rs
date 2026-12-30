//! Wave 6 item 1 (`contract-v0.4.9`): users and per-user tokens.
//!
//! - `POST /api/users`, `GET /api/users` (admin only).
//! - `POST /api/users/{id}/tokens`, `GET /api/users/{id}/tokens` (admin only).
//! - `GET /api/me/tokens`, `POST /api/me/tokens` (contract-v0.4.10): the caller's own tokens.
//! - `DELETE /api/tokens/{id}`: an admin or the token's owner.
//!
//! A per-user token is `rbzu_` followed by base64url (no padding) of 32 bytes
//! from the OS CSPRNG. Only its SHA-256 hash is stored. The plaintext is
//! returned once, in the 201 response of `POST /api/users/{id}/tokens` or
//! `POST /api/me/tokens`, and is
//! never logged.
//!
//! Per-user tokens are honoured only when an env token (`ROBROZ_TOKEN` /
//! `ROBROZ_TOKEN_FILE`) is set; see [`authenticate`]. With no env token the
//! host stays open and every request is the bootstrap admin, as before.

use std::io::Read;
use std::sync::{Arc, Mutex};

use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::Extension;
use chrono::{DateTime, SecondsFormat, Utc};
use robroz_contract::{
    host_text, CreateUser, CreateUserToken, CreatedUserToken, User, UserRole, UserToken,
    UserTokens, Users, USER_NAME_MAX_CHARS, USER_TOKEN_LABEL_MAX_CHARS, USER_TOKEN_PREFIX,
    USER_TOKEN_RANDOM_BYTES,
};
use rusqlite::{params, Connection, OptionalExtension};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

use crate::extract::{Json, Path as AxumPath};
use crate::users::{self, CurrentUser};
use crate::{db_error, error_response, lock_db, new_id, now_rfc3339, AppState};

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS user_tokens (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL REFERENCES users(id),
    label TEXT,
    token_hash TEXT NOT NULL UNIQUE,
    last4 TEXT NOT NULL,
    created_at TEXT NOT NULL,
    expires_at TEXT,
    last_used_at TEXT,
    revoked_at TEXT
);
CREATE INDEX IF NOT EXISTS idx_user_tokens_user ON user_tokens (user_id);";

/// Adds `user_tokens` and the unique index on `users.name`. Additive and
/// idempotent.
///
/// The index is on the stored name with the default binary collation:
/// `POST /api/users` stores trimmed names, and names that differ only in case
/// are different. If existing users already share a name, the migration fails
/// before changing anything. The error names the count and the user ids, never
/// the names themselves.
pub(crate) fn migrate(conn: &Connection) -> rusqlite::Result<()> {
    let duplicate_ids: Vec<String> = {
        let mut stmt = conn.prepare(
            "SELECT id FROM users
             WHERE name IN (
                 SELECT name FROM users GROUP BY name COLLATE BINARY HAVING COUNT(*) > 1
             )
             ORDER BY id",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    if !duplicate_ids.is_empty() {
        let message = format!(
            "cannot create unique index on users.name: {} existing users have duplicate names (user ids: {}); rename these users and restart the host",
            duplicate_ids.len(),
            duplicate_ids.join(", ")
        );
        eprintln!("robroz-host: migration failed: {message}");
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE),
            Some(message),
        ));
    }
    conn.execute_batch(SCHEMA)?;
    conn.execute_batch(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_users_name_unique ON users (name COLLATE BINARY);",
    )
}

// ---------------------------------------------------------------------------
// Token generation, hashing, lookup
// ---------------------------------------------------------------------------

pub(crate) fn base64url_nopad(bytes: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b0 = chunk[0] as u32;
        let b1 = *chunk.get(1).unwrap_or(&0) as u32;
        let b2 = *chunk.get(2).unwrap_or(&0) as u32;
        let n = (b0 << 16) | (b1 << 8) | b2;
        out.push(ALPHABET[(n >> 18) as usize & 63] as char);
        out.push(ALPHABET[(n >> 12) as usize & 63] as char);
        if chunk.len() > 1 {
            out.push(ALPHABET[(n >> 6) as usize & 63] as char);
        }
        if chunk.len() > 2 {
            out.push(ALPHABET[n as usize & 63] as char);
        }
    }
    out
}

/// A new plaintext token from the OS CSPRNG (`/dev/urandom`).
fn generate_token() -> std::io::Result<String> {
    let mut bytes = [0u8; USER_TOKEN_RANDOM_BYTES];
    std::fs::File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(format!("{USER_TOKEN_PREFIX}{}", base64url_nopad(&bytes)))
}

fn sha256_hex(token: &str) -> String {
    let digest = Sha256::digest(token.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn last4(token: &str) -> String {
    let chars: Vec<char> = token.chars().collect();
    chars[chars
        .len()
        .saturating_sub(robroz_contract::USER_TOKEN_LAST4_LEN)..]
        .iter()
        .collect()
}

fn parse_time(s: &str) -> Option<DateTime<Utc>> {
    DateTime::parse_from_rfc3339(s)
        .ok()
        .map(|t| t.with_timezone(&Utc))
}

/// Looks up the user a presented bearer token authenticates as, if it is a
/// valid, unrevoked, unexpired per-user token. Every stored hash is compared
/// with `subtle` `ct_eq`, so the comparison time does not depend on where a
/// match is. On success `last_used_at` is updated.
///
/// Only called by the bearer middleware, which runs only when an env token is
/// set, so per-user tokens are never honoured on an open host.
pub(crate) fn authenticate(db: &Arc<Mutex<Connection>>, given: &str) -> Option<(String, String)> {
    if !given.starts_with(USER_TOKEN_PREFIX) {
        return None;
    }
    let given_hash = sha256_hex(given);
    let conn = db.lock().expect("sqlite connection lock poisoned");
    let mut stmt = conn
        .prepare("SELECT id, user_id, token_hash, expires_at, revoked_at FROM user_tokens")
        .ok()?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, Option<String>>(3)?,
                r.get::<_, Option<String>>(4)?,
            ))
        })
        .ok()?;
    let mut found: Option<(String, String, Option<String>, Option<String>)> = None;
    for row in rows {
        let (id, user_id, hash, expires_at, revoked_at) = row.ok()?;
        if bool::from(hash.as_bytes().ct_eq(given_hash.as_bytes())) {
            found = Some((id, user_id, expires_at, revoked_at));
        }
    }
    let (id, user_id, expires_at, revoked_at) = found?;
    if revoked_at.is_some() {
        return None;
    }
    if let Some(exp) = expires_at {
        match parse_time(&exp) {
            Some(t) if t > Utc::now() => {}
            _ => return None,
        }
    }
    // The token's user must still exist.
    users::load(&conn, &user_id).ok()??;
    let _ = conn.execute(
        "UPDATE user_tokens SET last_used_at = ?1 WHERE id = ?2",
        params![now_rfc3339(), id],
    );
    Some((user_id, id))
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn not_admin() -> Response {
    error_response(StatusCode::FORBIDDEN, host_text::NOT_ADMIN)
}

/// `Err(response)` unless the caller is an admin. Runs before any body or
/// path lookup, so 403 comes before 404 and 400.
fn require_admin(conn: &Connection, user: &CurrentUser) -> Result<(), Box<Response>> {
    match users::is_admin(conn, &user.0) {
        Ok(true) => Ok(()),
        Ok(false) => Err(Box::new(not_admin())),
        Err(err) => Err(Box::new(db_error(err))),
    }
}

fn user_exists(conn: &Connection, id: &str) -> rusqlite::Result<bool> {
    conn.query_row("SELECT 1 FROM users WHERE id = ?1", [id], |_| Ok(()))
        .optional()
        .map(|v| v.is_some())
}

fn role_str(role: UserRole) -> &'static str {
    match role {
        UserRole::Admin => "admin",
        UserRole::Member => "member",
    }
}

/// Parses a JSON body after the authorization checks. An empty body is
/// treated as `{}`. Rejections keep axum's status and the usual codes.
fn parse_body<T: serde::de::DeserializeOwned>(
    headers: &axum::http::HeaderMap,
    body: &Bytes,
) -> Result<T, Box<Response>> {
    parse_body_with(headers, body, false)
}

fn parse_body_with<T: serde::de::DeserializeOwned>(
    headers: &axum::http::HeaderMap,
    body: &Bytes,
    unknown_field_code: bool,
) -> Result<T, Box<Response>> {
    if body.is_empty() {
        return serde_json::from_value(serde_json::json!({}))
            .map_err(|_| Box::new(error_response(StatusCode::BAD_REQUEST, "invalid body")));
    }
    let ct_ok = headers
        .get(axum::http::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .map(|v| {
            let mime = v.split(';').next().unwrap_or("").trim();
            mime == "application/json" || mime.ends_with("+json")
        })
        .unwrap_or(false);
    if !ct_ok {
        return Err(Box::new(
            (
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                Json(serde_json::json!({
                    "error": "Expected request with `Content-Type: application/json`",
                    "code": robroz_contract::error_codes::rejection::UNSUPPORTED_MEDIA_TYPE,
                })),
            )
                .into_response(),
        ));
    }
    serde_json::from_slice(body).map_err(|e| {
        Box::new({
            let code = if e.is_data() {
                if unknown_field_code && e.to_string().starts_with("unknown field ") {
                    robroz_contract::error_codes::rejection::UNKNOWN_FIELD
                } else {
                    robroz_contract::error_codes::rejection::INVALID_FIELD
                }
            } else {
                robroz_contract::error_codes::rejection::INVALID_JSON
            };
            let status = if e.is_data() {
                StatusCode::UNPROCESSABLE_ENTITY
            } else {
                StatusCode::BAD_REQUEST
            };
            (
                status,
                Json(serde_json::json!({ "error": e.to_string(), "code": code })),
            )
                .into_response()
        })
    })
}

// ---------------------------------------------------------------------------
// Users
// ---------------------------------------------------------------------------

/// `POST /api/users`
pub(crate) async fn create_user(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Response {
    let conn = lock_db(&state);
    if let Err(resp) = require_admin(&conn, &user) {
        return *resp;
    }
    let req: CreateUser = match parse_body(&headers, &body) {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    let name = req.name.trim();
    if name.is_empty() {
        return error_response(StatusCode::BAD_REQUEST, host_text::NEED_TEXT);
    }
    if name.chars().count() > USER_NAME_MAX_CHARS {
        return error_response(StatusCode::BAD_REQUEST, host_text::NAME_TOO_LONG);
    }
    let taken: rusqlite::Result<bool> = conn
        .query_row(
            "SELECT 1 FROM users WHERE name = ?1 LIMIT 1",
            [name],
            |_| Ok(()),
        )
        .optional()
        .map(|v| v.is_some());
    match taken {
        Ok(true) => return error_response(StatusCode::CONFLICT, host_text::USER_NAME_TAKEN),
        Ok(false) => {}
        Err(err) => return db_error(err),
    }
    let role = req.role.unwrap_or(UserRole::Member);
    let id = new_id();
    let created_at = now_rfc3339();
    if let Err(resp) = insert_user(&conn, &id, name, role, &created_at) {
        return *resp;
    }
    (
        StatusCode::CREATED,
        Json(User {
            id,
            name: name.to_string(),
            role,
            created_at,
        }),
    )
        .into_response()
}

/// Inserts a user. A violation of the unique index on `users.name` is the
/// same 409 `user_name_taken` as the check before the insert (backstop for a
/// concurrent insert). Other errors, including a duplicate id, stay 500.
fn insert_user(
    conn: &Connection,
    id: &str,
    name: &str,
    role: UserRole,
    created_at: &str,
) -> Result<(), Box<Response>> {
    match conn.execute(
        "INSERT INTO users (id, name, role, created_at) VALUES (?1, ?2, ?3, ?4)",
        params![id, name, role_str(role), created_at],
    ) {
        Ok(_) => Ok(()),
        Err(rusqlite::Error::SqliteFailure(err, Some(message)))
            if err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
                && message == "UNIQUE constraint failed: users.name" =>
        {
            Err(Box::new(error_response(
                StatusCode::CONFLICT,
                host_text::USER_NAME_TAKEN,
            )))
        }
        Err(err) => Err(Box::new(db_error(err))),
    }
}

/// `GET /api/users`
pub(crate) async fn list_users(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
) -> Response {
    let conn = lock_db(&state);
    if let Err(resp) = require_admin(&conn, &user) {
        return *resp;
    }
    let result = (|| -> rusqlite::Result<Vec<User>> {
        let mut stmt = conn.prepare(
            "SELECT id, name, role, created_at FROM users
             ORDER BY (id = ?1) DESC, created_at ASC, id ASC",
        )?;
        let rows = stmt.query_map([robroz_contract::BOOTSTRAP_ADMIN_ID], |r| {
            let role: String = r.get(2)?;
            Ok(User {
                id: r.get(0)?,
                name: r.get(1)?,
                role: if role == "admin" {
                    UserRole::Admin
                } else {
                    UserRole::Member
                },
                created_at: r.get(3)?,
            })
        })?;
        rows.collect()
    })();
    match result {
        Ok(users) => (StatusCode::OK, Json(Users { users })).into_response(),
        Err(err) => db_error(err),
    }
}

// ---------------------------------------------------------------------------
// Tokens
// ---------------------------------------------------------------------------

fn load_tokens(conn: &Connection, user_id: &str) -> rusqlite::Result<Vec<UserToken>> {
    let mut stmt = conn.prepare(
        "SELECT id, user_id, label, last4, created_at, expires_at, last_used_at, revoked_at
         FROM user_tokens WHERE user_id = ?1
         ORDER BY created_at DESC, rowid DESC",
    )?;
    let rows = stmt.query_map([user_id], |r| {
        Ok(UserToken {
            id: r.get(0)?,
            user_id: r.get(1)?,
            label: r.get(2)?,
            last4: r.get(3)?,
            created_at: r.get(4)?,
            expires_at: r.get(5)?,
            last_used_at: r.get(6)?,
            revoked_at: r.get(7)?,
        })
    })?;
    rows.collect()
}

/// `POST /api/users/{id}/tokens`
pub(crate) async fn create_token(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(user_id): AxumPath<String>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Response {
    let conn = lock_db(&state);
    if let Err(resp) = require_admin(&conn, &user) {
        return *resp;
    }
    match user_exists(&conn, &user_id) {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::NOT_FOUND, host_text::USER_NOT_FOUND),
        Err(err) => return db_error(err),
    }
    let req: CreateUserToken = match parse_body(&headers, &body) {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    issue_token(&conn, user_id, req, false)
}

/// Shared issuer for admin and self-service token creation.
/// The caller holds the database lock, so the cap check and the insert are
/// atomic with respect to other requests.
fn issue_token(
    conn: &Connection,
    user_id: String,
    req: CreateUserToken,
    enforce_cap: bool,
) -> Response {
    let label = req
        .label
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    if label
        .as_deref()
        .is_some_and(|l| l.chars().count() > USER_TOKEN_LABEL_MAX_CHARS)
    {
        return error_response(StatusCode::BAD_REQUEST, "label 太长");
    }
    let expires_at = match req.expires_at.as_deref() {
        None => None,
        Some(raw) => match parse_time(raw.trim()) {
            Some(t) if t > Utc::now() => Some(t.to_rfc3339_opts(SecondsFormat::Millis, true)),
            _ => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "expiresAt 必须是将来的 RFC 3339 时间",
                )
            }
        },
    };
    if enforce_cap {
        match active_token_count(conn, &user_id) {
            Ok(n) if robroz_contract::self_token_limit_reached(n) => {
                return error_response(StatusCode::CONFLICT, host_text::TOKEN_LIMIT_REACHED)
            }
            Ok(_) => {}
            Err(err) => return db_error(err),
        }
    }
    let token = match generate_token() {
        Ok(t) => t,
        Err(_) => return error_response(StatusCode::INTERNAL_SERVER_ERROR, "无法生成令牌"),
    };
    let meta = UserToken {
        id: new_id(),
        user_id: user_id.clone(),
        label,
        last4: last4(&token),
        created_at: now_rfc3339(),
        expires_at,
        last_used_at: None,
        revoked_at: None,
    };
    if let Err(err) = conn.execute(
        "INSERT INTO user_tokens (id, user_id, label, token_hash, last4, created_at, expires_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
        params![
            meta.id,
            meta.user_id,
            meta.label,
            sha256_hex(&token),
            meta.last4,
            meta.created_at,
            meta.expires_at,
        ],
    ) {
        return db_error(err);
    }
    (StatusCode::CREATED, Json(CreatedUserToken { meta, token })).into_response()
}

/// `GET /api/users/{id}/tokens`
pub(crate) async fn list_tokens(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(user_id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    if let Err(resp) = require_admin(&conn, &user) {
        return *resp;
    }
    match user_exists(&conn, &user_id) {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::NOT_FOUND, host_text::USER_NOT_FOUND),
        Err(err) => return db_error(err),
    }
    match load_tokens(&conn, &user_id) {
        Ok(tokens) => (StatusCode::OK, Json(UserTokens { tokens })).into_response(),
        Err(err) => db_error(err),
    }
}

fn not_token_owner() -> Response {
    error_response(StatusCode::FORBIDDEN, host_text::NOT_TOKEN_OWNER)
}

fn caller<'a>(
    user: &'a CurrentUser,
    root: Option<&crate::users::RootAdminAuth>,
) -> robroz_contract::SelfTokenCaller<'a> {
    match root {
        Some(_) if user.0 == robroz_contract::BOOTSTRAP_ADMIN_ID => {
            robroz_contract::SelfTokenCaller::EnvAdmin
        }
        _ => robroz_contract::SelfTokenCaller::PerUser(&user.0),
    }
}

/// Resolves the caller of `GET` / `POST /api/me/tokens`. A missing user
/// record is 403 `not_token_owner`.
fn require_self_user(
    conn: &Connection,
    user: &CurrentUser,
    root: Option<&crate::users::RootAdminAuth>,
) -> Result<String, Box<Response>> {
    let mut db_err = None;
    let resolved = robroz_contract::resolve_self_token_user(caller(user, root), |id| {
        match user_exists(conn, id) {
            Ok(exists) => exists,
            Err(err) => {
                db_err = Some(err);
                false
            }
        }
    })
    .map(str::to_string);
    if let Some(err) = db_err {
        return Err(Box::new(db_error(err)));
    }
    resolved.map_err(|_| Box::new(not_token_owner()))
}

/// Number of tokens of `user_id` that are neither revoked nor expired,
/// whether self-issued or issued by an admin.
fn active_token_count(conn: &Connection, user_id: &str) -> rusqlite::Result<usize> {
    let mut stmt = conn
        .prepare("SELECT expires_at FROM user_tokens WHERE user_id = ?1 AND revoked_at IS NULL")?;
    let now = Utc::now();
    let rows = stmt.query_map([user_id], |r| r.get::<_, Option<String>>(0))?;
    let mut active = 0;
    for row in rows {
        match row? {
            None => active += 1,
            // Same rule as `authenticate`: an unparsable expiry is expired.
            Some(exp) => {
                if parse_time(&exp).is_some_and(|t| t > now) {
                    active += 1;
                }
            }
        }
    }
    Ok(active)
}

/// `GET /api/me/tokens`
pub(crate) async fn list_my_tokens(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    root: Option<Extension<crate::users::RootAdminAuth>>,
) -> Response {
    let conn = lock_db(&state);
    let user_id = match require_self_user(&conn, &user, root.as_ref().map(|e| &e.0)) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    match load_tokens(&conn, &user_id) {
        Ok(tokens) => (StatusCode::OK, Json(UserTokens { tokens })).into_response(),
        Err(err) => db_error(err),
    }
}

/// `POST /api/me/tokens`
pub(crate) async fn create_my_token(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    root: Option<Extension<crate::users::RootAdminAuth>>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Response {
    let conn = lock_db(&state);
    let user_id = match require_self_user(&conn, &user, root.as_ref().map(|e| &e.0)) {
        Ok(id) => id,
        Err(resp) => return *resp,
    };
    let req: robroz_contract::CreateMyToken = match parse_body_with(&headers, &body, true) {
        Ok(v) => v,
        Err(resp) => return *resp,
    };
    issue_token(&conn, user_id, req.into(), true)
}

/// `DELETE /api/tokens/{id}`
pub(crate) async fn revoke_token(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    root: Option<Extension<crate::users::RootAdminAuth>>,
    AxumPath(token_id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    let owner: Option<String> = match conn
        .query_row(
            "SELECT user_id FROM user_tokens WHERE id = ?1",
            [&token_id],
            |r| r.get(0),
        )
        .optional()
    {
        Ok(v) => v,
        Err(err) => return db_error(err),
    };
    let mut db_err = None;
    let decision = robroz_contract::decide_caller_token_revoke(
        caller(&user, root.as_ref().map(|e| &e.0)),
        owner.as_deref(),
        |id| match users::load(&conn, id) {
            Ok(found) => found.map(|(_, role)| role == UserRole::Admin),
            Err(err) => {
                db_err = Some(err);
                None
            }
        },
    );
    if let Some(err) = db_err {
        return db_error(err);
    }
    match decision {
        robroz_contract::TokenRevokeDecision::Allow => {}
        robroz_contract::TokenRevokeDecision::NotFound => {
            return error_response(StatusCode::NOT_FOUND, host_text::TOKEN_NOT_FOUND)
        }
        robroz_contract::TokenRevokeDecision::NotTokenOwner => return not_token_owner(),
    }
    if let Err(err) = conn.execute(
        "UPDATE user_tokens SET revoked_at = ?1 WHERE id = ?2 AND revoked_at IS NULL",
        params![now_rfc3339(), token_id],
    ) {
        return db_error(err);
    }
    if let Err(err) = crate::push::delete_subscriptions_for_token(&conn, &token_id) {
        return db_error(err);
    }
    StatusCode::NO_CONTENT.into_response()
}

#[cfg(test)]
pub(crate) fn insert_user_for_test(
    conn: &Connection,
    id: &str,
    name: &str,
) -> Result<(), Box<Response>> {
    insert_user(conn, id, name, UserRole::Member, "2026-12-30T00:00:00.000Z")
}
