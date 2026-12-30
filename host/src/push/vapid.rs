//! VAPID P-256 key pair management and RFC 8292 ES256 JWT signing.
//!
//! The private key lives at `<db dir>/vapid-private.key` with mode `0600`,
//! created atomically on first use. It is never returned by any endpoint and
//! never appears in `Debug`, `Display`, logs or errors.

use std::fmt;
use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use p256::ecdsa::signature::Signer;
use p256::ecdsa::{Signature, SigningKey};
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::SecretKey;

pub(crate) const VAPID_KEY_FILENAME: &str = "vapid-private.key";
const VAPID_SUBJECT: &str = "mailto:push@robroz.local";
const VAPID_JWT_LIFETIME_SECS: u64 = 12 * 3600;

/// Host VAPID P-256 key pair. `Debug` and `Display` are redacted.
pub struct VapidKeyPair {
    secret: SecretKey,
    public_b64: String,
}

impl fmt::Debug for VapidKeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VapidKeyPair([REDACTED])")
    }
}

impl fmt::Display for VapidKeyPair {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("VapidKeyPair([REDACTED])")
    }
}

pub(crate) fn vapid_key_path(db_path: &Path) -> Option<PathBuf> {
    if db_path.to_str() == Some(":memory:") {
        return None;
    }
    let dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    Some(dir.join(VAPID_KEY_FILENAME))
}

/// Generates a fresh P-256 secret key using the OS CSPRNG.
pub(crate) fn generate_p256_secret_key() -> Result<SecretKey, String> {
    let mut urandom = std::fs::File::open("/dev/urandom")
        .map_err(|e| format!("failed to open /dev/urandom: {e}"))?;
    let mut buf = [0u8; 32];
    for _ in 0..64 {
        urandom
            .read_exact(&mut buf)
            .map_err(|e| format!("failed to read /dev/urandom: {e}"))?;
        if let Ok(sk) = SecretKey::from_slice(&buf) {
            return Ok(sk);
        }
    }
    Err("failed to generate valid P-256 scalar".into())
}

impl VapidKeyPair {
    pub(crate) fn from_secret(secret: SecretKey) -> Result<Self, String> {
        let point = secret.public_key().to_sec1_point(false);
        let bytes = point.as_bytes();
        if bytes.len() != 65 || bytes[0] != 0x04 {
            return Err("unexpected P-256 public key encoding".into());
        }
        let public_b64 = URL_SAFE_NO_PAD.encode(bytes);
        Ok(Self { secret, public_b64 })
    }

    pub(crate) fn generate() -> Result<Self, String> {
        Self::from_secret(generate_p256_secret_key()?)
    }

    /// Loads the VAPID private key beside `db_path`, or creates it atomically
    /// with mode `0600` on first use.
    pub fn load_or_create(db_path: &Path) -> Result<Self, String> {
        let Some(path) = vapid_key_path(db_path) else {
            return Self::generate();
        };
        if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("failed to create VAPID key dir: {e}"))?;
        }
        match Self::load_from_file(&path) {
            Ok(pair) => {
                tighten_mode_0600(&path);
                return Ok(pair);
            }
            Err(LoadError::NotFound) => {}
            Err(LoadError::Other(msg)) => return Err(msg),
        }

        let pair = Self::generate()?;
        let encoded = URL_SAFE_NO_PAD.encode(pair.secret.to_bytes());
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&path) {
            Ok(mut file) => {
                file.write_all(encoded.as_bytes())
                    .and_then(|()| file.write_all(b"\n"))
                    .and_then(|()| file.sync_all())
                    .map_err(|e| format!("failed to write VAPID key file: {e}"))?;
                tighten_mode_0600(&path);
                Ok(pair)
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                // Another startup raced us; read the winner's key.
                tighten_mode_0600(&path);
                Self::load_from_file(&path).map_err(|e| match e {
                    LoadError::NotFound => "VAPID key file disappeared".into(),
                    LoadError::Other(m) => m,
                })
            }
            Err(e) => Err(format!("failed to create VAPID key file: {e}")),
        }
    }

    fn load_from_file(path: &Path) -> Result<Self, LoadError> {
        let content = match std::fs::read_to_string(path) {
            Ok(c) => c,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Err(LoadError::NotFound),
            Err(e) => {
                return Err(LoadError::Other(format!(
                    "failed to read VAPID key file: {e}"
                )))
            }
        };
        let trimmed = content.trim();
        let raw = URL_SAFE_NO_PAD
            .decode(trimmed)
            .map_err(|_| LoadError::Other("VAPID key file is corrupted".into()))?;
        if raw.len() != 32 {
            return Err(LoadError::Other("VAPID key file has invalid length".into()));
        }
        let secret = SecretKey::from_slice(&raw)
            .map_err(|_| LoadError::Other("VAPID key file has invalid scalar".into()))?;
        Self::from_secret(secret).map_err(LoadError::Other)
    }

    /// 87-character unpadded base64url of the 65-byte uncompressed P-256 point.
    pub fn public_key_b64(&self) -> &str {
        &self.public_b64
    }

    /// Builds the RFC 8292 `Authorization: vapid t=..., k=...` header value.
    pub fn authorization_header(&self, endpoint: &str, now_unix: u64) -> Result<String, String> {
        let audience = endpoint_audience(endpoint)?;
        let jwt = self.sign_vapid_jwt(&audience, now_unix)?;
        Ok(format!("vapid t={jwt}, k={}", self.public_b64))
    }

    /// Signs an RFC 8292 ES256 VAPID JWT.
    pub fn sign_vapid_jwt(&self, audience: &str, now_unix: u64) -> Result<String, String> {
        let header = serde_json::json!({
            "typ": "JWT",
            "alg": "ES256"
        });
        let claims = serde_json::json!({
            "aud": audience,
            "exp": now_unix.saturating_add(VAPID_JWT_LIFETIME_SECS),
            "sub": VAPID_SUBJECT,
        });
        let header_b64 = URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&header).map_err(|e| format!("jwt header encode: {e}"))?);
        let claims_b64 = URL_SAFE_NO_PAD
            .encode(serde_json::to_vec(&claims).map_err(|e| format!("jwt claims encode: {e}"))?);
        let signing_input = format!("{header_b64}.{claims_b64}");
        let signing_key = SigningKey::from(&self.secret);
        let sig: Signature = signing_key.sign(signing_input.as_bytes());
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig.to_bytes());
        Ok(format!("{signing_input}.{sig_b64}"))
    }

    #[cfg(test)]
    pub(crate) fn raw_secret_b64_for_test(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.secret.to_bytes())
    }
}

enum LoadError {
    NotFound,
    Other(String),
}

fn tighten_mode_0600(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(meta) = std::fs::metadata(path) {
            let mut perm = meta.permissions();
            perm.set_mode(0o600);
            let _ = std::fs::set_permissions(path, perm);
        }
    }
    #[cfg(not(unix))]
    let _ = path;
}

/// Extracts the RFC 8292 audience (`https://<host>`) from a validated endpoint.
pub(crate) fn endpoint_audience(endpoint: &str) -> Result<String, String> {
    let parsed = url::Url::parse(endpoint).map_err(|_| "invalid endpoint url".to_string())?;
    let host = parsed
        .host_str()
        .ok_or_else(|| "endpoint missing host".to_string())?;
    Ok(format!("{}://{}", parsed.scheme(), host))
}

#[cfg(test)]
pub(crate) fn verify_vapid_jwt(
    jwt: &str,
    public_key_b64: &str,
) -> Result<serde_json::Value, String> {
    use p256::ecdsa::signature::Verifier;
    use p256::ecdsa::VerifyingKey;

    let parts: Vec<&str> = jwt.split('.').collect();
    if parts.len() != 3 {
        return Err("jwt must have 3 segments".into());
    }
    let signing_input = format!("{}.{}", parts[0], parts[1]);
    let sig_bytes = URL_SAFE_NO_PAD
        .decode(parts[2])
        .map_err(|e| format!("bad sig b64: {e}"))?;
    let sig = Signature::from_slice(&sig_bytes).map_err(|e| format!("bad sig: {e}"))?;
    let pk_bytes = URL_SAFE_NO_PAD
        .decode(public_key_b64)
        .map_err(|e| format!("bad pk b64: {e}"))?;
    let vk = VerifyingKey::from_sec1_bytes(&pk_bytes).map_err(|e| format!("bad pk: {e}"))?;
    vk.verify(signing_input.as_bytes(), &sig)
        .map_err(|e| format!("signature verification failed: {e}"))?;

    let header_bytes = URL_SAFE_NO_PAD
        .decode(parts[0])
        .map_err(|e| format!("bad header b64: {e}"))?;
    let header: serde_json::Value =
        serde_json::from_slice(&header_bytes).map_err(|e| format!("bad header json: {e}"))?;
    if header["alg"] != "ES256" || header["typ"] != "JWT" {
        return Err(format!("unexpected jwt header: {header}"));
    }
    let claims_bytes = URL_SAFE_NO_PAD
        .decode(parts[1])
        .map_err(|e| format!("bad claims b64: {e}"))?;
    serde_json::from_slice(&claims_bytes).map_err(|e| format!("bad claims json: {e}"))
}
