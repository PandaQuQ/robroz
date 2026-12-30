//! Wave 6 item 1 (`contract-v0.4.9`): users and per-user tokens.
//!
//! - `POST /api/users`, `GET /api/users` (admin only).
//! - `POST /api/users/{id}/tokens`, `GET /api/users/{id}/tokens`,
//!   `DELETE /api/tokens/{id}` (admin only).
//!
//! A per-user token is `rbzu_` followed by base64url (no padding) of 32 bytes
//! from the OS CSPRNG. Only its SHA-256 hash is stored. The plaintext is
//! returned once, in the 201 response of `POST /api/users/{id}/tokens`, and is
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
pub(crate) fn authenticate(db: &Arc<Mutex<Connection>>, given: &str) -> Option<String> {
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
    Some(user_id)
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
                robroz_contract::error_codes::rejection::INVALID_FIELD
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

/// `DELETE /api/tokens/{id}`
pub(crate) async fn revoke_token(
    State(state): State<AppState>,
    Extension(user): Extension<CurrentUser>,
    AxumPath(token_id): AxumPath<String>,
) -> Response {
    let conn = lock_db(&state);
    if let Err(resp) = require_admin(&conn, &user) {
        return *resp;
    }
    let exists: rusqlite::Result<bool> = conn
        .query_row(
            "SELECT 1 FROM user_tokens WHERE id = ?1",
            [&token_id],
            |_| Ok(()),
        )
        .optional()
        .map(|v| v.is_some());
    match exists {
        Ok(true) => {}
        Ok(false) => return error_response(StatusCode::NOT_FOUND, host_text::TOKEN_NOT_FOUND),
        Err(err) => return db_error(err),
    }
    if let Err(err) = conn.execute(
        "UPDATE user_tokens SET revoked_at = ?1 WHERE id = ?2 AND revoked_at IS NULL",
        params![now_rfc3339(), token_id],
    ) {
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
