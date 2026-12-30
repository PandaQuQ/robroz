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
/// token with `POST /api/me/tokens`. A token is active when it is neither
/// revoked nor expired. Creating another one at this limit is
/// `409 token_limit_reached`. The admin-only `POST /api/users/{id}/tokens`
/// is not limited, as in `contract-v0.4.9`.
pub const SELF_TOKEN_ACTIVE_MAX: usize = 20;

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
}
