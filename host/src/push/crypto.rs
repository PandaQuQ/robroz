//! RFC 8291 Web Push message encryption using RFC 8188 `aes128gcm`.
//!
//! Uses P-256 ECDH, HKDF-SHA256 (RFC 5869), and AES-128-GCM. Every push
//! payload is encrypted before leaving the host; if encryption fails, nothing
//! is sent.

use std::io::Read;

use aes_gcm::aead::{Aead, KeyInit};
use aes_gcm::{Aes128Gcm, Nonce};
use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
use base64::Engine;
use hmac::{Hmac, Mac};
use p256::ecdh::diffie_hellman;
use p256::elliptic_curve::sec1::ToSec1Point;
use p256::{PublicKey, SecretKey};
use sha2::Sha256;

use crate::push::vapid::generate_p256_secret_key;

type HmacSha256 = Hmac<Sha256>;

const DEFAULT_RECORD_SIZE: u32 = 4096;
const AES128GCM_HEADER_LEN: usize = 16 + 4 + 1 + 65; // salt + rs + idlen + keyid(65)

/// Decodes base64url, accepting either unpadded or properly padded input.
pub(crate) fn decode_base64url(value: &str) -> Option<Vec<u8>> {
    if value.contains('=') {
        URL_SAFE.decode(value).ok()
    } else {
        URL_SAFE_NO_PAD.decode(value).ok()
    }
}

/// Validates and parses a base64url-encoded 65-byte uncompressed P-256 public
/// key, verifying that the point actually lies on the P-256 curve.
pub(crate) fn parse_ua_public_key(b64: &str) -> Result<(PublicKey, [u8; 65]), String> {
    let bytes = decode_base64url(b64).ok_or_else(|| "invalid p256dh base64url".to_string())?;
    if bytes.len() != 65 || bytes[0] != 0x04 {
        return Err("p256dh must be a 65-byte uncompressed SEC 1 point".into());
    }
    let pk = PublicKey::from_sec1_bytes(&bytes)
        .map_err(|_| "p256dh is not a valid point on P-256".to_string())?;
    let mut raw = [0u8; 65];
    raw.copy_from_slice(&bytes);
    Ok((pk, raw))
}

/// Validates and parses a base64url-encoded 16-byte Web Push auth secret.
pub(crate) fn parse_auth_secret(b64: &str) -> Result<[u8; 16], String> {
    let bytes = decode_base64url(b64).ok_or_else(|| "invalid auth base64url".to_string())?;
    if bytes.len() != 16 {
        return Err("auth secret must be 16 bytes".into());
    }
    let mut out = [0u8; 16];
    out.copy_from_slice(&bytes);
    Ok(out)
}

fn hkdf_extract(salt: &[u8], ikm: &[u8]) -> [u8; 32] {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(salt).expect("HMAC accepts any key length");
    mac.update(ikm);
    let result = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&result);
    out
}

fn hkdf_expand(prk: &[u8; 32], info: &[u8], len: usize) -> Vec<u8> {
    assert!(len <= 32, "Web Push HKDF outputs are at most 32 bytes");
    let mut mac = <HmacSha256 as Mac>::new_from_slice(prk).expect("HMAC accepts 32-byte key");
    mac.update(info);
    mac.update(&[0x01]);
    let result = mac.finalize().into_bytes();
    result[..len].to_vec()
}

fn derive_cek_and_nonce(
    ecdh_secret: &[u8],
    auth_secret: &[u8; 16],
    ua_public: &[u8; 65],
    as_public: &[u8; 65],
    salt: &[u8; 16],
) -> ([u8; 16], [u8; 12]) {
    // RFC 8291 §3.3
    let prk_key = hkdf_extract(auth_secret, ecdh_secret);
    let mut key_info = Vec::with_capacity(14 + 65 + 65);
    key_info.extend_from_slice(b"WebPush: info\x00");
    key_info.extend_from_slice(ua_public);
    key_info.extend_from_slice(as_public);
    let ikm = hkdf_expand(&prk_key, &key_info, 32);

    // RFC 8188 §2.2 & §2.3
    let prk = hkdf_extract(salt, &ikm);
    let cek_vec = hkdf_expand(&prk, b"Content-Encoding: aes128gcm\x00", 16);
    let nonce_vec = hkdf_expand(&prk, b"Content-Encoding: nonce\x00", 12);
    let mut cek = [0u8; 16];
    let mut nonce = [0u8; 12];
    cek.copy_from_slice(&cek_vec);
    nonce.copy_from_slice(&nonce_vec);
    (cek, nonce)
}

/// Deterministic RFC 8291 `aes128gcm` encryption (used by `encrypt_aes128gcm`
/// and by the RFC 8291 Appendix A test vector).
pub(crate) fn encrypt_aes128gcm_with(
    ua_public: &PublicKey,
    ua_public_bytes: &[u8; 65],
    auth_secret: &[u8; 16],
    as_secret: &SecretKey,
    salt: &[u8; 16],
    record_size: u32,
    plaintext: &[u8],
) -> Result<Vec<u8>, String> {
    let as_point = as_secret.public_key().to_sec1_point(false);
    let as_bytes_slice = as_point.as_bytes();
    if as_bytes_slice.len() != 65 || as_bytes_slice[0] != 0x04 {
        return Err("unexpected ephemeral public key encoding".into());
    }
    let mut as_public_bytes = [0u8; 65];
    as_public_bytes.copy_from_slice(as_bytes_slice);

    let shared = diffie_hellman(as_secret.to_nonzero_scalar(), ua_public.as_affine());
    let (cek, nonce_bytes) = derive_cek_and_nonce(
        shared.raw_secret_bytes().as_slice(),
        auth_secret,
        ua_public_bytes,
        &as_public_bytes,
        salt,
    );

    // Single final record: plaintext || 0x02 (RFC 8188 §2).
    let mut padded = Vec::with_capacity(plaintext.len() + 1);
    padded.extend_from_slice(plaintext);
    padded.push(0x02);
    // Record size must accommodate padded plaintext + 16-byte GCM tag.
    if padded.len() + 16 > record_size as usize {
        return Err("plaintext exceeds aes128gcm record size".into());
    }

    let cipher = Aes128Gcm::new(&cek.into());
    let nonce = Nonce::from(nonce_bytes);
    let ciphertext = cipher
        .encrypt(&nonce, padded.as_slice())
        .map_err(|_| "aes128gcm encryption failed".to_string())?;

    let mut out = Vec::with_capacity(AES128GCM_HEADER_LEN + ciphertext.len());
    out.extend_from_slice(salt);
    out.extend_from_slice(&record_size.to_be_bytes());
    out.push(65u8);
    out.extend_from_slice(&as_public_bytes);
    out.extend_from_slice(&ciphertext);
    Ok(out)
}

/// Encrypts `plaintext` for a Web Push subscription per RFC 8291 (`aes128gcm`).
pub(crate) fn encrypt_aes128gcm(
    ua_public_b64: &str,
    auth_secret_b64: &str,
    plaintext: &[u8],
) -> Result<Vec<u8>, String> {
    let (ua_public, ua_public_bytes) = parse_ua_public_key(ua_public_b64)?;
    let auth_secret = parse_auth_secret(auth_secret_b64)?;
    let as_secret = generate_p256_secret_key()?;
    let mut salt = [0u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut salt))
        .map_err(|e| format!("failed to generate salt: {e}"))?;
    encrypt_aes128gcm_with(
        &ua_public,
        &ua_public_bytes,
        &auth_secret,
        &as_secret,
        &salt,
        DEFAULT_RECORD_SIZE,
        plaintext,
    )
}

#[cfg(test)]
pub(crate) fn decrypt_aes128gcm(
    ua_secret: &SecretKey,
    auth_secret: &[u8; 16],
    body: &[u8],
) -> Result<Vec<u8>, String> {
    if body.len() <= AES128GCM_HEADER_LEN + 16 {
        return Err("aes128gcm body too short".into());
    }
    let mut salt = [0u8; 16];
    salt.copy_from_slice(&body[0..16]);
    let _rs = u32::from_be_bytes([body[16], body[17], body[18], body[19]]);
    let idlen = body[20] as usize;
    if idlen != 65 {
        return Err(format!("unexpected keyid len: {idlen}"));
    }
    let mut as_public_bytes = [0u8; 65];
    as_public_bytes.copy_from_slice(&body[21..86]);
    let as_public = PublicKey::from_sec1_bytes(&as_public_bytes)
        .map_err(|_| "invalid as_public".to_string())?;

    let ua_point = ua_secret.public_key().to_sec1_point(false);
    let mut ua_public_bytes = [0u8; 65];
    ua_public_bytes.copy_from_slice(ua_point.as_bytes());

    let shared = diffie_hellman(ua_secret.to_nonzero_scalar(), as_public.as_affine());
    let (cek, nonce_bytes) = derive_cek_and_nonce(
        shared.raw_secret_bytes().as_slice(),
        auth_secret,
        &ua_public_bytes,
        &as_public_bytes,
        &salt,
    );

    let cipher = Aes128Gcm::new(&cek.into());
    let nonce = Nonce::from(nonce_bytes);
    let mut decrypted = cipher
        .decrypt(&nonce, &body[86..])
        .map_err(|_| "aes128gcm decryption failed".to_string())?;
    // Strip trailing 0x00 padding, then the 0x02 final-record delimiter.
    while decrypted.last() == Some(&0x00) {
        decrypted.pop();
    }
    if decrypted.pop() != Some(0x02) {
        return Err("missing 0x02 final record delimiter".into());
    }
    Ok(decrypted)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// RFC 8291 §5 (Appendix A) test vector.
    #[test]
    fn rfc8291_appendix_a_test_vector() {
        let ua_private = URL_SAFE_NO_PAD
            .decode("q1dXpw3UpT5VOmu_cf_v6ih07Aems3njxI-JWgLcM94")
            .unwrap();
        let ua_secret = SecretKey::from_slice(&ua_private).unwrap();
        let ua_public = ua_secret.public_key();
        let ua_public_b64 = "BCVxsr7N_eNgVRqvHtD0zTZsEc6-VV-JvLexhqUzORcxaOzi6-AYWXvTBHm4bjyPjs7Vd8pZGH6SRpkNtoIAiw4";
        let ua_public_raw = URL_SAFE_NO_PAD.decode(ua_public_b64).unwrap();
        let mut ua_public_bytes = [0u8; 65];
        ua_public_bytes.copy_from_slice(&ua_public_raw);

        let as_private = URL_SAFE_NO_PAD
            .decode("yfWPiYE-n46HLnH0KqZOF1fJJU3MYrct3AELtAQ-oRw")
            .unwrap();
        let as_secret = SecretKey::from_slice(&as_private).unwrap();

        let auth_raw = URL_SAFE_NO_PAD.decode("BTBZMqHH6r4Tts7J_aSIgg").unwrap();
        let mut auth_secret = [0u8; 16];
        auth_secret.copy_from_slice(&auth_raw);

        let salt_raw = URL_SAFE_NO_PAD.decode("DGv6ra1nlYgDCS1FRnbzlw").unwrap();
        let mut salt = [0u8; 16];
        salt.copy_from_slice(&salt_raw);

        let plaintext = b"When I grow up, I want to be a watermelon";
        let encrypted = encrypt_aes128gcm_with(
            &ua_public,
            &ua_public_bytes,
            &auth_secret,
            &as_secret,
            &salt,
            4096,
            plaintext,
        )
        .unwrap();

        let expected = URL_SAFE_NO_PAD
            .decode(
                "DGv6ra1nlYgDCS1FRnbzlwAAEABBBP4z9KsN6nGRTbVYI_c7VJSPQTBtkgcy27mlmlMoZIIgDll6e3vCYLocInmYWAmS6TlzAC8wEqKK6PBru3jl7A_yl95bQpu6cVPTpK4Mqgkf1CXztLVBSt2Ks3oZwbuwXPXLWyouBWLVWGNWQexSgSxsj_Qulcy4a-fN",
            )
            .unwrap();
        assert_eq!(encrypted, expected);

        let decrypted = decrypt_aes128gcm(&ua_secret, &auth_secret, &encrypted).unwrap();
        assert_eq!(decrypted, plaintext);
    }
}
