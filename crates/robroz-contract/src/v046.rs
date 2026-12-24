//! Wave 3 (`contract-v0.4.6`) additive contract types:
//! - P2-1: In-chat secret request cards and custom MCP proposal cards.
//! - P2-2: Mobile voice input transcription and compact approval card view.

use serde::{Deserialize, Serialize};

use crate::{McpSecretIn, McpSecretInput, McpServer};

// ---------------------------------------------------------------------------
// P2-1: In-chat secret request cards
// ---------------------------------------------------------------------------

/// Max length for a secret request card label.
pub const SECRET_REQUEST_LABEL_MAX: usize = 120;

/// Max length for a secret request card description.
pub const SECRET_REQUEST_DESCRIPTION_MAX: usize = 400;

/// Lifecycle state of an in-chat secret request card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SecretRequestStatus {
    Pending,
    Submitted,
    Cancelled,
    Expired,
}

/// Where a submitted secret value is stored on the host.
/// The secret value itself is never written to chat history or event logs.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(
    tag = "kind",
    rename_all = "snake_case",
    rename_all_fields = "camelCase"
)]
pub enum SecretRequestTarget {
    /// Store on an existing MCP server's secret slot (`mcp_servers.secrets`).
    McpServerSecret {
        server_id: String,
        secret_name: String,
    },
    /// Store as a named environment secret in the host vault.
    EnvSecret { env_name: String },
}

/// `POST /api/groups/{id}/secret-requests` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateSecretRequest {
    pub bot_id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub target: SecretRequestTarget,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_in_secs: Option<u64>,
}

/// In-chat secret request card returned by `POST/GET /api/groups/{id}/secret-requests`
/// and `POST /api/secret-requests/{id}/submit|cancel`.
///
/// Security invariant: the secret value is NEVER included in this struct or
/// in any event stream. Only optional `key_last4` may be returned after submit.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretRequestCard {
    pub id: String,
    pub group_id: String,
    pub bot_id: String,
    pub bot_name: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub target: SecretRequestTarget,
    pub status: SecretRequestStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_last4: Option<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
}

/// `GET /api/groups/{id}/secret-requests` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SecretRequests {
    pub requests: Vec<SecretRequestCard>,
}

/// `POST /api/secret-requests/{id}/submit` body (owner-only, single-use).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SubmitSecretRequestBody {
    pub value: String,
}

// ---------------------------------------------------------------------------
// P2-1: In-chat custom MCP proposal cards
// ---------------------------------------------------------------------------

/// Max length for an MCP proposal summary.
pub const MCP_PROPOSAL_SUMMARY_MAX: usize = 300;

/// Lifecycle state of an in-chat custom MCP proposal card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum McpProposalStatus {
    Pending,
    Installed,
    Dismissed,
    Expired,
}

/// Secret slot declared by a custom MCP proposal card so the client can render
/// masked inputs before calling `POST /api/mcp-proposals/{id}/accept`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpProposalSecretSpec {
    pub name: String,
    #[serde(rename = "in")]
    pub placement: McpSecretIn,
    #[serde(default)]
    pub required: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// `POST /api/groups/{id}/mcp-proposals` body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateMcpProposal {
    pub bot_id: String,
    pub name: String,
    pub transport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secret_specs: Option<Vec<McpProposalSecretSpec>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// In-chat custom MCP proposal card returned by `POST/GET /api/groups/{id}/mcp-proposals`
/// and `POST /api/mcp-proposals/{id}/dismiss`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpProposalCard {
    pub id: String,
    pub group_id: String,
    pub bot_id: String,
    pub bot_name: String,
    pub name: String,
    pub transport: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub command: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub args: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    #[serde(default)]
    pub secret_specs: Vec<McpProposalSecretSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    pub status: McpProposalStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_user_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_name: Option<String>,
    pub created_at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<String>,
}

/// `GET /api/groups/{id}/mcp-proposals` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpProposals {
    pub proposals: Vec<McpProposalCard>,
}

/// `POST /api/mcp-proposals/{id}/accept` body (owner-only).
/// Reuses [`McpSecretInput`] so secret validation matches `POST /api/mcp/servers`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcceptMcpProposalBody {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub secrets: Option<Vec<McpSecretInput>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attach_to_group: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approve_stdio_command: Option<bool>,
}

/// `POST /api/mcp-proposals/{id}/accept` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AcceptMcpProposalResponse {
    pub proposal: McpProposalCard,
    pub server: McpServer,
}

// ---------------------------------------------------------------------------
// P2-2: Mobile voice input transcription & compact approval card
// ---------------------------------------------------------------------------

/// Maximum size per uploaded voice clip (10 MiB).
pub const VOICE_ATTACHMENT_MAX_BYTES: usize = 10 * 1024 * 1024;

/// Maximum duration for a single voice clip (5 minutes = 300,000 ms).
pub const VOICE_DURATION_MAX_MS: u32 = 300_000;

/// Allowed audio MIME types for `POST /api/groups/{id}/voice/transcribe`.
pub const VOICE_ALLOWED_MIMES: &[&str] = &[
    "audio/webm",
    "audio/ogg",
    "audio/mpeg",
    "audio/mp4",
    "audio/wav",
    "audio/aac",
];

/// Returns true iff `mime` (ignoring optional parameters like `; codecs=opus`)
/// is in [`VOICE_ALLOWED_MIMES`].
pub fn is_allowed_voice_mime(mime: &str) -> bool {
    let base = mime.split(';').next().unwrap_or("").trim();
    VOICE_ALLOWED_MIMES
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(base))
}

/// `POST /api/groups/{id}/voice/transcribe` response.
/// The client inserts `text` into the message composer draft for user review.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct VoiceTranscript {
    pub id: String,
    pub text: String,
    pub mime: String,
    pub size_bytes: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub sha256: String,
}

/// Density hint for mobile compact approval cards.
/// Uses existing `Event::Approval` fields without changing the event wire shape.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalCardDensity {
    Compact,
    Expanded,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_request_round_trips_without_secret_value() {
        let card = SecretRequestCard {
            id: "sr-1".into(),
            group_id: "g-1".into(),
            bot_id: "b-1".into(),
            bot_name: "DocsBot".into(),
            label: "GitHub API Token".into(),
            description: Some("Used to read private repositories.".into()),
            target: SecretRequestTarget::McpServerSecret {
                server_id: "mcp-1".into(),
                secret_name: "GITHUB_TOKEN".into(),
            },
            status: SecretRequestStatus::Submitted,
            owner_user_id: Some("u-1".into()),
            owner_name: Some("Owner".into()),
            key_last4: Some("9f2a".into()),
            created_at: "2026-12-24T21:00:00Z".into(),
            answered_at: Some("2026-12-24T21:01:00Z".into()),
            expires_at: None,
        };
        let json = serde_json::to_string(&card).unwrap();
        assert!(json.contains(r#""kind":"mcp_server_secret""#));
        assert!(json.contains(r#""serverId":"mcp-1""#));
        assert!(json.contains(r#""keyLast4":"9f2a""#));
        assert!(!json.contains(r#""value""#));
        let back: SecretRequestCard = serde_json::from_str(&json).unwrap();
        assert_eq!(back, card);
    }

    #[test]
    fn mcp_proposal_round_trips() {
        let card = McpProposalCard {
            id: "mp-1".into(),
            group_id: "g-1".into(),
            bot_id: "b-1".into(),
            bot_name: "DocsBot".into(),
            name: "Linear".into(),
            transport: "http".into(),
            command: None,
            args: None,
            url: Some("https://mcp.linear.app/sse".into()),
            secret_specs: vec![McpProposalSecretSpec {
                name: "Authorization".into(),
                placement: McpSecretIn::Header,
                required: true,
                description: Some("Bearer token".into()),
            }],
            summary: Some("Read and update Linear issues.".into()),
            status: McpProposalStatus::Pending,
            server_id: None,
            owner_user_id: Some("u-1".into()),
            owner_name: Some("Owner".into()),
            created_at: "2026-12-24T21:00:00Z".into(),
            answered_at: None,
        };
        let json = serde_json::to_string(&card).unwrap();
        assert!(json.contains(r#""in":"header""#));
        assert!(json.contains(r#""status":"pending""#));
        let back: McpProposalCard = serde_json::from_str(&json).unwrap();
        assert_eq!(back, card);
    }

    #[test]
    fn voice_mime_allowlist_and_transcript_round_trip() {
        assert!(is_allowed_voice_mime("audio/webm"));
        assert!(is_allowed_voice_mime("audio/webm; codecs=opus"));
        assert!(is_allowed_voice_mime("AUDIO/OGG"));
        assert!(is_allowed_voice_mime("audio/mp4"));
        assert!(!is_allowed_voice_mime("text/html"));
        assert!(!is_allowed_voice_mime("application/octet-stream"));

        let tr = VoiceTranscript {
            id: "vt-1".into(),
            text: "Ship Wave 3 contract".into(),
            mime: "audio/webm".into(),
            size_bytes: 24_576,
            duration_ms: Some(3200),
            language: Some("en".into()),
            sha256: "a".repeat(64),
        };
        let json = serde_json::to_string(&tr).unwrap();
        let back: VoiceTranscript = serde_json::from_str(&json).unwrap();
        assert_eq!(back, tr);
    }
}
