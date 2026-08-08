//! Discord request-signature verification (Ed25519).
//!
//! Discord signs every Interactions delivery with the application's Ed25519
//! key pair. The signature covers `timestamp || raw_body` and arrives as
//! lowercase hex in `X-Signature-Ed25519`; the timestamp is a separate header,
//! `X-Signature-Timestamp`. Verification uses the application's **public** key,
//! so — unlike Slack's shared signing secret — nothing here is confidential,
//! only authentic.
//!
//! Discord actively probes this endpoint with deliberately invalid signatures
//! and **disables an endpoint that answers anything but a 4xx**. Every failure
//! therefore maps to [`AsyncError::Verification`], which the server renders as
//! 401, and nothing is parsed before it verifies.

use ed25519_dalek::{Signature, Verifier, VerifyingKey, PUBLIC_KEY_LENGTH, SIGNATURE_LENGTH};
use ever_async_core::{AsyncError, Result};

/// Replay window applied to `X-Signature-Timestamp`.
///
/// Discord documents no tolerance of its own; ±300s mirrors the Slack plugin,
/// so both channels reject a captured-and-replayed delivery the same way and
/// an operator has one number to reason about.
const TIMESTAMP_TOLERANCE_SECS: i64 = 300;

/// Reject stale/replayed deliveries: `timestamp` must be within ±300s of `now`
/// (both in Unix seconds).
pub(crate) fn check_timestamp(timestamp: &str, now: i64) -> Result<()> {
    let ts: i64 = timestamp
        .parse()
        .map_err(|_| AsyncError::Verification("malformed X-Signature-Timestamp".into()))?;
    if (now - ts).abs() > TIMESTAMP_TOLERANCE_SECS {
        return Err(AsyncError::Verification(
            "stale X-Signature-Timestamp".into(),
        ));
    }
    Ok(())
}

/// Decode the application's public key, as the developer portal prints it:
/// 64 lowercase hex characters.
///
/// A bad key is a [`AsyncError::Config`] rather than a verification failure —
/// it is the operator's typo, not the caller's, and it is worth failing
/// startup over instead of rejecting every interaction at runtime.
pub(crate) fn parse_public_key(hex_key: &str) -> Result<VerifyingKey> {
    let raw = hex::decode(hex_key.trim())
        .map_err(|_| AsyncError::Config("discord: public_key is not hex".into()))?;
    let raw: [u8; PUBLIC_KEY_LENGTH] = raw.try_into().map_err(|_| {
        AsyncError::Config(format!(
            "discord: public_key must be {PUBLIC_KEY_LENGTH} bytes ({} hex characters)",
            PUBLIC_KEY_LENGTH * 2
        ))
    })?;
    VerifyingKey::from_bytes(&raw)
        .map_err(|_| AsyncError::Config("discord: public_key is not a valid Ed25519 key".into()))
}

/// Check `X-Signature-Ed25519` over `timestamp || body`.
///
/// Uses `verify` (cofactored) rather than `verify_strict`: Discord's reference
/// implementations sign and verify with libsodium/TweetNaCl semantics, and a
/// channel plugin is the wrong place to be stricter than the platform it must
/// interoperate with. The distinction only concerns signature malleability,
/// which buys an attacker nothing here — forging still needs the private key.
pub(crate) fn verify_signature(
    public_key: &VerifyingKey,
    timestamp: &str,
    body: &[u8],
    signature: &str,
) -> Result<()> {
    let raw = hex::decode(signature)
        .map_err(|_| AsyncError::Verification("X-Signature-Ed25519 is not hex".into()))?;
    let raw: [u8; SIGNATURE_LENGTH] = raw
        .try_into()
        .map_err(|_| AsyncError::Verification("X-Signature-Ed25519 is the wrong length".into()))?;
    let signature = Signature::from_bytes(&raw);

    let mut message = Vec::with_capacity(timestamp.len() + body.len());
    message.extend_from_slice(timestamp.as_bytes());
    message.extend_from_slice(body);

    public_key
        .verify(&message, &signature)
        .map_err(|_| AsyncError::Verification("X-Signature-Ed25519 mismatch".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    /// A fixed seed instead of an RNG: the key pair is generated the same way
    /// Discord's is (from 32 secret bytes), and a failing test is reproducible.
    const SEED: [u8; 32] = [7u8; 32];
    const TIMESTAMP: &str = "1531420618";
    const BODY: &[u8] = br#"{"type":1}"#;

    fn keys() -> (SigningKey, VerifyingKey) {
        let signing = SigningKey::from_bytes(&SEED);
        let verifying = signing.verifying_key();
        (signing, verifying)
    }

    /// Sign exactly what Discord signs: `timestamp || body`.
    fn sign(signing: &SigningKey, timestamp: &str, body: &[u8]) -> String {
        let mut message = timestamp.as_bytes().to_vec();
        message.extend_from_slice(body);
        hex::encode(signing.sign(&message).to_bytes())
    }

    #[test]
    fn accepts_a_correct_signature() {
        let (signing, verifying) = keys();
        let signature = sign(&signing, TIMESTAMP, BODY);
        assert!(verify_signature(&verifying, TIMESTAMP, BODY, &signature).is_ok());
    }

    #[test]
    fn rejects_a_tampered_body() {
        let (signing, verifying) = keys();
        let signature = sign(&signing, TIMESTAMP, BODY);
        let err = verify_signature(&verifying, TIMESTAMP, br#"{"type":2}"#, &signature)
            .expect_err("a body the signature does not cover must fail");
        assert!(matches!(err, AsyncError::Verification(_)), "{err:?}");
    }

    #[test]
    fn rejects_a_tampered_signature() {
        let (signing, verifying) = keys();
        let mut signature = sign(&signing, TIMESTAMP, BODY).into_bytes();
        let last = signature.last_mut().expect("a signature is not empty");
        *last = if *last == b'0' { b'1' } else { b'0' };
        let signature = String::from_utf8(signature).expect("hex stays ASCII");
        let err = verify_signature(&verifying, TIMESTAMP, BODY, &signature)
            .expect_err("a flipped signature must fail");
        assert!(matches!(err, AsyncError::Verification(_)), "{err:?}");
    }

    #[test]
    fn rejects_a_signature_over_a_different_timestamp() {
        let (signing, verifying) = keys();
        // The timestamp is part of the signed message precisely so that a
        // captured body cannot be replayed under a fresh timestamp.
        let signature = sign(&signing, TIMESTAMP, BODY);
        assert!(verify_signature(&verifying, "1531420619", BODY, &signature).is_err());
    }

    #[test]
    fn rejects_a_signature_from_another_key() {
        let (signing, _) = keys();
        let other = SigningKey::from_bytes(&[9u8; 32]).verifying_key();
        let signature = sign(&signing, TIMESTAMP, BODY);
        assert!(verify_signature(&other, TIMESTAMP, BODY, &signature).is_err());
    }

    #[test]
    fn rejects_malformed_signature_headers() {
        let (_, verifying) = keys();
        assert!(verify_signature(&verifying, TIMESTAMP, BODY, "not-hex").is_err());
        // Right alphabet, wrong length.
        assert!(verify_signature(&verifying, TIMESTAMP, BODY, "abcd").is_err());
    }

    #[test]
    fn public_key_parsing_rejects_garbage() {
        let (_, verifying) = keys();
        let hex_key = hex::encode(verifying.to_bytes());
        assert!(parse_public_key(&hex_key).is_ok());
        // Whitespace from a copy-paste out of the developer portal is fine.
        assert!(parse_public_key(&format!("  {hex_key}\n")).is_ok());

        assert!(matches!(parse_public_key("zz"), Err(AsyncError::Config(_))));
        assert!(matches!(
            parse_public_key("abcd"),
            Err(AsyncError::Config(_))
        ));
    }

    #[test]
    fn timestamp_window_is_plus_minus_300s() {
        assert!(check_timestamp("1000", 1300).is_ok());
        assert!(check_timestamp("1300", 1000).is_ok());
        assert!(check_timestamp("1000", 1301).is_err());
        assert!(check_timestamp("not-a-number", 0).is_err());
    }
}
