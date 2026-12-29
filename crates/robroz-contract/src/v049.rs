//! Wave 6 item 1 (`contract-v0.4.9`) additive contract types: per-user tokens.
//!
//! - Users (admin only): `POST /api/users`, `GET /api/users`.
//! - Per-user tokens (admin only): `POST /api/users/{id}/tokens`,
//!   `GET /api/users/{id}/tokens`, `DELETE /api/tokens/{id}`.
//!
//! Today every request is the bootstrap admin [`crate::BOOTSTRAP_ADMIN_ID`]:
//! the env token (`ROBROZ_TOKEN` / `ROBROZ_TOKEN_FILE`), or any request when
//! no token is set. There is no way to authenticate as another user, so 403
//! `not_group_creator`, `not_group_member` and `not_bro_owner` for a second
//! user can only be unit-tested. A request that carries a valid per-user token
//! acts as the user the token is bound to, which makes those checks testable
//! end to end.
//!
//! Nothing here changes an existing type or endpoint. The env token and
//! loopback without a token keep working exactly as before and still act as
//! the bootstrap admin.
//!
//! Per-user tokens require an env token to be set. With no env token, every
//! request is the bootstrap admin and per-user tokens are not honoured.

use serde::{Deserialize, Serialize};

use crate::UserRole;

/// Prefix of every plaintext per-user token, so it is easy to tell apart
/// from the env token and to spot in logs or pastes.
pub const USER_TOKEN_PREFIX: &str = "rbzu_";

/// Number of random bytes in a per-user token (256 bits), before encoding.
pub const USER_TOKEN_RANDOM_BYTES: usize = 32;

/// Length of [`UserToken::last4`], in characters.
pub const USER_TOKEN_LAST4_LEN: usize = 4;

/// Maximum length of [`CreateUser::name`] and [`CreateUserToken::label`],
/// in Unicode scalar values, after trimming. Longer is `400 name_too_long`
/// (the existing code) for `name`, and `400 bad_request` for `label`.
pub const USER_NAME_MAX_CHARS: usize = 80;
/// See [`USER_NAME_MAX_CHARS`].
pub const USER_TOKEN_LABEL_MAX_CHARS: usize = 80;

// ---------------------------------------------------------------------------
// Users
// ---------------------------------------------------------------------------

/// A user of the host (`users` table: `id`, `name`, `role`, `created_at`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct User {
    pub id: String,
    pub name: String,
    pub role: UserRole,
    /// RFC 3339, UTC.
    pub created_at: String,
}

/// `POST /api/users` body. Admin only.
///
/// `name` is required, trimmed, non-empty (else `400 need_text`) and at most
/// [`USER_NAME_MAX_CHARS`] characters (else `400 name_too_long`). The trimmed
/// name must not exactly match the name of an existing user (else
/// `409 user_name_taken`, checked after authentication, authorization and
/// body validation).
/// `role` defaults to `member`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateUser {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<UserRole>,
}

/// `GET /api/users` response: every user, the bootstrap admin first, then
/// by `createdAt`. Admin only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Users {
    pub users: Vec<User>,
}

// ---------------------------------------------------------------------------
// Per-user tokens
// ---------------------------------------------------------------------------

/// `POST /api/users/{id}/tokens` body. Admin only. An empty body `{}` is valid.
///
/// `label`: optional device label, trimmed; blank is stored as `null`; at most
/// [`USER_TOKEN_LABEL_MAX_CHARS`] characters.
/// `expiresAt`: optional RFC 3339 time; must be in the future, else
/// `400 bad_request`. Omitted or `null`: the token does not expire.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateUserToken {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

/// Metadata of one per-user token, as returned by
/// `GET /api/users/{id}/tokens`. Never carries the secret or its hash:
/// `last4` is the only token material, the last [`USER_TOKEN_LAST4_LEN`]
/// characters of the plaintext token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserToken {
    /// Token id (UUID v4). Used by `DELETE /api/tokens/{id}`.
    pub id: String,
    /// The user this token authenticates as.
    pub user_id: String,
    pub label: Option<String>,
    /// Last 4 characters of the plaintext token. Not secret on its own.
    pub last4: String,
    pub created_at: String,
    /// `null` when the token does not expire.
    pub expires_at: Option<String>,
    /// `null` until the token has authenticated a request.
    pub last_used_at: Option<String>,
    /// `null` while the token is active. Revoked tokens stay listed.
    pub revoked_at: Option<String>,
}

/// `201` response of `POST /api/users/{id}/tokens`: the metadata plus the
/// plaintext `token`. The plaintext is returned **only here, only once**;
/// no other endpoint returns it, and the host stores only its SHA-256 hash.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatedUserToken {
    #[serde(flatten)]
    pub meta: UserToken,
    /// Plaintext token, `rbzu_` followed by base64url (no padding) of
    /// [`USER_TOKEN_RANDOM_BYTES`] random bytes. Send it as
    /// `Authorization: Bearer <token>`.
    pub token: String,
}

/// `GET /api/users/{id}/tokens` response: that user's tokens, newest first,
/// revoked ones included. Admin only.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UserTokens {
    pub tokens: Vec<UserToken>,
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta() -> UserToken {
        UserToken {
            id: "t-1".into(),
            user_id: "u-1".into(),
            label: Some("laptop".into()),
            last4: "9f2a".into(),
            created_at: "2026-12-29T02:00:00Z".into(),
            expires_at: None,
            last_used_at: None,
            revoked_at: None,
        }
    }

    #[test]
    fn user_round_trip_and_create_defaults_role() {
        let u = User {
            id: "u-1".into(),
            name: "Member".into(),
            role: UserRole::Member,
            created_at: "2026-12-29T02:00:00Z".into(),
        };
        let json = serde_json::to_string(&u).unwrap();
        assert_eq!(
            json,
            r#"{"id":"u-1","name":"Member","role":"member","createdAt":"2026-12-29T02:00:00Z"}"#
        );
        assert_eq!(serde_json::from_str::<User>(&json).unwrap(), u);

        let c: CreateUser = serde_json::from_str(r#"{"name":"Member"}"#).unwrap();
        assert_eq!(c.role, None);
        assert_eq!(serde_json::to_string(&c).unwrap(), r#"{"name":"Member"}"#);
        let c: CreateUser = serde_json::from_str(r#"{"name":"Ops","role":"admin"}"#).unwrap();
        assert_eq!(c.role, Some(UserRole::Admin));
        assert!(serde_json::from_str::<CreateUser>("{}").is_err());

        let list = Users { users: vec![u] };
        let json = serde_json::to_string(&list).unwrap();
        assert_eq!(serde_json::from_str::<Users>(&json).unwrap(), list);
    }

    #[test]
    fn create_user_token_body_is_optional() {
        let c: CreateUserToken = serde_json::from_str("{}").unwrap();
        assert_eq!(c, CreateUserToken::default());
        assert_eq!(serde_json::to_string(&c).unwrap(), "{}");
        let c: CreateUserToken =
            serde_json::from_str(r#"{"label":"phone","expiresAt":"2027-01-31T00:00:00Z"}"#)
                .unwrap();
        assert_eq!(c.label.as_deref(), Some("phone"));
        assert_eq!(c.expires_at.as_deref(), Some("2027-01-31T00:00:00Z"));
        let back: CreateUserToken =
            serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(back, c);
    }

    #[test]
    fn created_token_carries_plaintext_once_and_list_only_last4() {
        let created = CreatedUserToken {
            meta: meta(),
            token: "rbzu_example-plaintext-only-in-this-test-9f2a".into(),
        };
        let json = serde_json::to_string(&created).unwrap();
        assert!(json.contains(r#""token":"rbzu_"#));
        assert!(json.contains(r#""userId":"u-1""#));
        assert!(json.contains(r#""last4":"9f2a""#));
        assert!(json.contains(r#""expiresAt":null"#));
        assert!(json.contains(r#""lastUsedAt":null"#));
        assert!(json.contains(r#""revokedAt":null"#));
        let back: CreatedUserToken = serde_json::from_str(&json).unwrap();
        assert_eq!(back, created);
        assert!(created.token.starts_with(USER_TOKEN_PREFIX));
        assert!(created.token.ends_with(&created.meta.last4));

        // The list item type has no plaintext and no hash field.
        let list = UserTokens {
            tokens: vec![meta()],
        };
        let json = serde_json::to_string(&list).unwrap();
        let value: serde_json::Value = serde_json::from_str(&json).unwrap();
        let item = value["tokens"][0].as_object().unwrap();
        let mut keys: Vec<&str> = item.keys().map(String::as_str).collect();
        keys.sort_unstable();
        assert_eq!(
            keys,
            [
                "createdAt",
                "expiresAt",
                "id",
                "label",
                "last4",
                "lastUsedAt",
                "revokedAt",
                "userId"
            ]
        );
        assert!(!json.contains("\"token\""));
        assert!(!json.contains("hash"));
        assert!(!json.contains("prefix"));
        assert_eq!(serde_json::from_str::<UserTokens>(&json).unwrap(), list);
        assert_eq!(USER_TOKEN_LAST4_LEN, 4);
    }

    #[test]
    fn revoked_and_used_tokens_keep_their_timestamps() {
        let t = UserToken {
            last_used_at: Some("2026-12-29T03:00:00Z".into()),
            revoked_at: Some("2026-12-29T04:00:00Z".into()),
            expires_at: Some("2027-01-01T00:00:00Z".into()),
            label: None,
            ..meta()
        };
        let json = serde_json::to_string(&t).unwrap();
        assert!(json.contains(r#""label":null"#));
        assert!(json.contains(r#""revokedAt":"2026-12-29T04:00:00Z""#));
        assert_eq!(serde_json::from_str::<UserToken>(&json).unwrap(), t);
    }

    #[test]
    fn duplicate_user_name_maps_to_user_name_taken() {
        use crate::error_codes::{code_for_message, ERROR_CODES};
        use crate::host_text;

        assert_eq!(
            code_for_message(host_text::USER_NAME_TAKEN),
            Some("user_name_taken")
        );
        assert!(ERROR_CODES.contains(&(host_text::USER_NAME_TAKEN, "user_name_taken")));
        assert!(
            host_text::HOST_UI_STRINGS.contains(&("USER_NAME_TAKEN", host_text::USER_NAME_TAKEN))
        );
        assert_eq!(
            ERROR_CODES
                .iter()
                .filter(|(_, c)| *c == "user_name_taken")
                .count(),
            1
        );

        let error = serde_json::json!({
            "error": host_text::USER_NAME_TAKEN,
            "code": "user_name_taken"
        });
        let json = serde_json::to_string(&error).unwrap();
        let back: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(back, error);
        assert_eq!(
            code_for_message(back["error"].as_str().unwrap()),
            back["code"].as_str()
        );
    }
}
