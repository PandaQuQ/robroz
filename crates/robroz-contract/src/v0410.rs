//! Wave 6 (`contract-v0.4.10`) additive contract:
//! users manage their own tokens.
//!
//! - `GET /api/me`: unchanged; returns the calling user as [`crate::Me`].
//! - `GET /api/me/tokens`: lists only the caller's tokens as [`crate::UserTokens`].
//! - `POST /api/me/tokens`: [`CreateMyToken`] creates a token for the caller and
//!   returns [`crate::CreatedUserToken`], with the plaintext token only once.
//! - `DELETE /api/tokens/{id}`: allowed for an admin (unchanged) and for the
//!   user who owns the token.
//!
//! The storage and authentication rules of `contract-v0.4.9` are unchanged.

use serde::{Deserialize, Serialize};

/// Maximum number of active per-user tokens a user may hold when creating a
/// token with `POST /api/me/tokens`. It counts all active tokens under that
/// user, whether self-issued or issued by an admin. A token is active when it
/// is neither revoked nor expired. Creating another one at this limit is
/// `409 token_limit_reached`. Only the admin issuance endpoint
/// `POST /api/users/{id}/tokens` is exempt from this limit, as in
/// `contract-v0.4.9`.
pub const SELF_TOKEN_ACTIVE_MAX: usize = 20;

/// Whether `POST /api/me/tokens` must reject a new token given the number of
/// active tokens the user already has, including admin-issued ones.
pub fn self_token_limit_reached(active_tokens: usize) -> bool {
    active_tokens >= SELF_TOKEN_ACTIVE_MAX
}

/// How an authenticated request reached the self-service token endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SelfTokenCaller<'a> {
    /// The env admin token (`ROBROZ_TOKEN` or `ROBROZ_TOKEN_FILE`).
    EnvAdmin,
    /// No env token is set; open loopback.
    OpenLoopback,
    /// A per-user token bound to this user id.
    PerUser(&'a str),
}

/// The user that `GET` / `POST /api/me/tokens` and self-revoke act as.
/// The env admin token and open loopback map to [`crate::BOOTSTRAP_ADMIN_ID`].
pub fn self_token_user_id(caller: SelfTokenCaller<'_>) -> &str {
    match caller {
        SelfTokenCaller::EnvAdmin | SelfTokenCaller::OpenLoopback => crate::BOOTSTRAP_ADMIN_ID,
        SelfTokenCaller::PerUser(id) => id,
    }
}

/// Resolves the user for `GET /api/me/tokens` and `POST /api/me/tokens` only,
/// given whether the host has a `users` record for the resolved id.
/// If there is no such record, the result is
/// [`TokenRevokeDecision::NotTokenOwner`] (403 `not_token_owner`), never 500.
/// `DELETE /api/tokens/{id}` does not use this function; it uses
/// [`decide_caller_token_revoke`].
pub fn resolve_self_token_user(
    caller: SelfTokenCaller<'_>,
    user_exists: impl FnOnce(&str) -> bool,
) -> Result<&str, TokenRevokeDecision> {
    let id = self_token_user_id(caller);
    if user_exists(id) {
        Ok(id)
    } else {
        Err(TokenRevokeDecision::NotTokenOwner)
    }
}

/// `POST /api/me/tokens` body. The new token always belongs to the
/// authenticated caller. Unknown fields, such as `userId`, are rejected with
/// 422 `unknown_field`, so a caller cannot name another user in this request.
///
/// `label` and `expiresAt` follow the same rules as [`crate::CreateUserToken`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct CreateMyToken {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

impl From<CreateMyToken> for crate::CreateUserToken {
    fn from(body: CreateMyToken) -> Self {
        Self {
            label: body.label,
            expires_at: body.expires_at,
        }
    }
}

/// Result of checking whether a caller may revoke a token with
/// `DELETE /api/tokens/{id}` (`contract-v0.4.10`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TokenRevokeDecision {
    /// Revoke the token, or do nothing if it is already revoked: 204.
    Allow,
    /// 404 `token_not_found`. Only an admin receives this.
    NotFound,
    /// 403 `not_token_owner`. A non-admin receives this both for another
    /// user's token and for an unknown token id.
    NotTokenOwner,
}

impl TokenRevokeDecision {
    /// HTTP status of the decision.
    pub fn status(self) -> u16 {
        match self {
            Self::Allow => 204,
            Self::NotFound => 404,
            Self::NotTokenOwner => 403,
        }
    }

    /// Error code of the decision, or `None` when allowed.
    pub fn error_code(self) -> Option<&'static str> {
        match self {
            Self::Allow => None,
            Self::NotFound => Some("token_not_found"),
            Self::NotTokenOwner => Some("not_token_owner"),
        }
    }
}

/// Decides whether an authenticated caller may revoke a token.
/// `token_owner` is the `userId` of the stored token, or `None` when no token
/// has that id. Authentication is checked before this is called.
/// An admin, including the env admin token and open loopback, never needs a
/// `users` record: an existing token is revoked (204) and an unknown id is
/// 404 `token_not_found`.
pub fn decide_token_revoke(
    caller_id: &str,
    caller_is_admin: bool,
    token_owner: Option<&str>,
) -> TokenRevokeDecision {
    match token_owner {
        Some(_) if caller_is_admin => TokenRevokeDecision::Allow,
        None if caller_is_admin => TokenRevokeDecision::NotFound,
        Some(owner) if owner == caller_id => TokenRevokeDecision::Allow,
        _ => TokenRevokeDecision::NotTokenOwner,
    }
}

/// Decides `DELETE /api/tokens/{id}` for any authenticated caller.
/// The env admin token and open loopback always use the admin branch and
/// never look up a user record. Only a per-user caller looks up its user:
/// `lookup_is_admin` returns `Some(is_admin)`, or `None` when that user has no
/// record, in which case the decision is 403 `not_token_owner`.
pub fn decide_caller_token_revoke(
    caller: SelfTokenCaller<'_>,
    token_owner: Option<&str>,
    lookup_is_admin: impl FnOnce(&str) -> Option<bool>,
) -> TokenRevokeDecision {
    match caller {
        SelfTokenCaller::EnvAdmin | SelfTokenCaller::OpenLoopback => {
            decide_token_revoke(crate::BOOTSTRAP_ADMIN_ID, true, token_owner)
        }
        SelfTokenCaller::PerUser(id) => match lookup_is_admin(id) {
            Some(is_admin) => decide_token_revoke(id, is_admin, token_owner),
            None => TokenRevokeDecision::NotTokenOwner,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error_codes::{code_for_message, ERROR_CODES};
    use crate::{host_text, CreatedUserToken, Me, UserRole, UserToken, UserTokens};

    fn meta() -> UserToken {
        UserToken {
            id: "t-1".into(),
            user_id: "u-1".into(),
            label: Some("laptop".into()),
            last4: "9f2a".into(),
            created_at: "2026-12-30T00:00:00.000Z".into(),
            expires_at: None,
            last_used_at: None,
            revoked_at: None,
        }
    }

    #[test]
    fn create_my_token_round_trip_and_rejects_another_user() {
        let empty: CreateMyToken = serde_json::from_str("{}").unwrap();
        assert_eq!(empty, CreateMyToken::default());
        assert_eq!(serde_json::to_string(&empty).unwrap(), "{}");

        let json = r#"{"label":"phone","expiresAt":"2027-01-31T00:00:00Z"}"#;
        let body: CreateMyToken = serde_json::from_str(json).unwrap();
        assert_eq!(serde_json::to_string(&body).unwrap(), json);
        let back: CreateMyToken =
            serde_json::from_str(&serde_json::to_string(&body).unwrap()).unwrap();
        assert_eq!(back, body);

        let converted: crate::CreateUserToken = body.clone().into();
        assert_eq!(converted.label, body.label);
        assert_eq!(converted.expires_at, body.expires_at);

        assert!(serde_json::from_str::<CreateMyToken>(r#"{"userId":"u-2"}"#).is_err());
        assert!(serde_json::from_str::<CreateMyToken>(r#"{"user_id":"u-2"}"#).is_err());
        assert!(serde_json::from_str::<CreateMyToken>(r#"{"role":"admin"}"#).is_err());

        // The existing admin request keeps accepting unknown fields.
        assert!(serde_json::from_str::<crate::CreateUserToken>(r#"{"userId":"u-2"}"#).is_ok());
    }

    #[test]
    fn self_token_created_once_and_list_only_last4() {
        let created = CreatedUserToken {
            meta: meta(),
            token: "rbzu_example-plaintext-only-in-this-test-9f2a".into(),
        };
        let json = serde_json::to_string(&created).unwrap();
        assert_eq!(
            serde_json::from_str::<CreatedUserToken>(&json).unwrap(),
            created
        );

        let mut revoked = meta();
        revoked.id = "t-2".into();
        revoked.revoked_at = Some("2026-12-30T01:00:00.000Z".into());
        let list = UserTokens {
            tokens: vec![meta(), revoked],
        };
        let json = serde_json::to_string(&list).unwrap();
        assert!(!json.contains(&created.token));
        assert!(!json.contains("\"token\""));
        assert!(!json.contains("hash"));
        assert!(!json.contains("prefix"));
        let value = serde_json::to_value(&list).unwrap();
        assert_eq!(value["tokens"][0]["last4"], "9f2a");
        assert!(value["tokens"][1]["revokedAt"].is_string());
        assert_eq!(serde_json::from_str::<UserTokens>(&json).unwrap(), list);
    }

    #[test]
    fn revoke_allowed_only_for_owner_or_admin() {
        use TokenRevokeDecision::*;
        assert_eq!(decide_token_revoke("u-1", false, Some("u-1")), Allow);
        assert_eq!(
            decide_token_revoke("u-1", false, Some("u-2")),
            NotTokenOwner
        );
        assert_eq!(decide_token_revoke("u-1", false, None), NotTokenOwner);
        // Existing admin behaviour is unchanged.
        assert_eq!(decide_token_revoke("local-admin", true, Some("u-2")), Allow);
        assert_eq!(
            decide_token_revoke("local-admin", true, Some("local-admin")),
            Allow
        );
        assert_eq!(decide_token_revoke("local-admin", true, None), NotFound);

        assert_eq!((Allow.status(), Allow.error_code()), (204, None));
        assert_eq!(
            (NotFound.status(), NotFound.error_code()),
            (404, Some("token_not_found"))
        );
        assert_eq!(
            (NotTokenOwner.status(), NotTokenOwner.error_code()),
            (403, Some("not_token_owner"))
        );
    }

    #[test]
    fn self_token_error_codes_are_distinct_and_mapped() {
        for (text, code, name) in [
            (
                host_text::NOT_TOKEN_OWNER,
                "not_token_owner",
                "NOT_TOKEN_OWNER",
            ),
            (
                host_text::TOKEN_LIMIT_REACHED,
                "token_limit_reached",
                "TOKEN_LIMIT_REACHED",
            ),
            (
                host_text::TOKEN_REJECTED,
                "token_rejected",
                "TOKEN_REJECTED",
            ),
        ] {
            assert_eq!(code_for_message(text), Some(code));
            assert_eq!(ERROR_CODES.iter().filter(|(_, c)| *c == code).count(), 1);
            assert!(host_text::HOST_UI_STRINGS.contains(&(name, text)));
        }
        assert_ne!(host_text::NOT_TOKEN_OWNER, host_text::TOKEN_REJECTED);
        assert_eq!(SELF_TOKEN_ACTIVE_MAX, 20);

        let error = serde_json::json!({
            "error": host_text::NOT_TOKEN_OWNER,
            "code": "not_token_owner"
        });
        let json = serde_json::to_string(&error).unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&json).unwrap(),
            error
        );
    }

    #[test]
    fn loopback_bootstrap_admin_me_shape_is_unchanged() {
        let me = Me {
            id: crate::BOOTSTRAP_ADMIN_ID.into(),
            name: crate::BOOTSTRAP_ADMIN_NAME.into(),
            role: UserRole::Admin,
        };
        let json = serde_json::to_string(&me).unwrap();
        assert_eq!(
            json,
            r#"{"id":"local-admin","name":"admin","role":"admin"}"#
        );
        assert_eq!(serde_json::from_str::<Me>(&json).unwrap(), me);
    }

    #[test]
    fn self_token_cap_counts_admin_issued_tokens() {
        // 18 admin-issued and 1 self-issued active token: one more is allowed.
        let admin_issued = 18;
        let self_issued = 1;
        assert!(!self_token_limit_reached(admin_issued + self_issued));
        assert!(self_token_limit_reached(admin_issued + self_issued + 1));
        // An admin may have issued more than the limit through the exempt endpoint.
        assert!(self_token_limit_reached(SELF_TOKEN_ACTIVE_MAX));
        assert!(self_token_limit_reached(SELF_TOKEN_ACTIVE_MAX + 5));
        assert!(!self_token_limit_reached(0));
    }

    #[test]
    fn env_admin_and_open_loopback_map_to_bootstrap_admin() {
        for caller in [SelfTokenCaller::EnvAdmin, SelfTokenCaller::OpenLoopback] {
            assert_eq!(self_token_user_id(caller), crate::BOOTSTRAP_ADMIN_ID);
            assert_eq!(
                resolve_self_token_user(caller, |id| id == "local-admin"),
                Ok("local-admin")
            );
            let missing = resolve_self_token_user(caller, |_| false).unwrap_err();
            assert_eq!(missing, TokenRevokeDecision::NotTokenOwner);
            assert_eq!(
                (missing.status(), missing.error_code()),
                (403, Some("not_token_owner"))
            );
        }
        let id = self_token_user_id(SelfTokenCaller::EnvAdmin);
        assert_eq!(
            decide_token_revoke(id, true, Some(crate::BOOTSTRAP_ADMIN_ID)),
            TokenRevokeDecision::Allow
        );
        assert_eq!(
            resolve_self_token_user(SelfTokenCaller::PerUser("u-1"), |id| id == "u-1"),
            Ok("u-1")
        );
        assert_eq!(
            resolve_self_token_user(SelfTokenCaller::PerUser("u-2"), |id| id == "u-1"),
            Err(TokenRevokeDecision::NotTokenOwner)
        );
    }

    #[test]
    fn env_admin_revoke_does_not_need_user_record() {
        for caller in [SelfTokenCaller::EnvAdmin, SelfTokenCaller::OpenLoopback] {
            let no_lookup = |_: &str| -> Option<bool> {
                panic!("env admin and open loopback must not look up a user record to revoke")
            };
            for owner in [Some("local-admin"), Some("u-1")] {
                let d = decide_caller_token_revoke(caller, owner, no_lookup);
                assert_eq!((d.status(), d.error_code()), (204, None));
            }
            let d = decide_caller_token_revoke(caller, None, no_lookup);
            assert_eq!((d.status(), d.error_code()), (404, Some("token_not_found")));
            // The missing user record still blocks GET / POST /api/me/tokens.
            assert_eq!(
                resolve_self_token_user(caller, |_| false),
                Err(TokenRevokeDecision::NotTokenOwner)
            );
        }

        let member = SelfTokenCaller::PerUser("u-1");
        assert_eq!(
            decide_caller_token_revoke(member, Some("u-1"), |_| Some(false)),
            TokenRevokeDecision::Allow
        );
        assert_eq!(
            decide_caller_token_revoke(member, Some("u-2"), |_| Some(false)),
            TokenRevokeDecision::NotTokenOwner
        );
        assert_eq!(
            decide_caller_token_revoke(member, None, |_| Some(false)),
            TokenRevokeDecision::NotTokenOwner
        );
        assert_eq!(
            decide_caller_token_revoke(member, Some("u-2"), |_| Some(true)),
            TokenRevokeDecision::Allow
        );
        assert_eq!(
            decide_caller_token_revoke(member, Some("u-1"), |_| None),
            TokenRevokeDecision::NotTokenOwner
        );
    }
}
