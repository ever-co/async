//! Random material, PKCE, and constant-time comparison.
//!
//! Nothing here is clever: it exists so the OAuth flow draws its unguessable
//! values from one audited place, and so the equality that a security decision
//! rests on is never an ordinary `==`.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use rand::rngs::OsRng;
use rand::{RngCore, TryRngCore};
use sha2::{Digest, Sha256};
use subtle::ConstantTimeEq;

/// Fill `buf` from the OS CSPRNG.
///
/// If the OS source is unavailable — which on any supported platform means the
/// machine is already broken — fall back to the thread RNG, itself a ChaCha
/// CSPRNG seeded from the OS when the thread started. Falling back rather than
/// panicking matches `auth-token`: an auth provider that aborts the process on
/// a transient entropy hiccup is a denial of service, not a safety measure.
fn fill_random(buf: &mut [u8]) {
    if OsRng.try_fill_bytes(buf).is_err() {
        tracing::warn!("os entropy source unavailable; falling back to the thread rng");
        rand::rng().fill_bytes(buf);
    }
}

/// `bytes` bytes of randomness rendered as lower-case hex.
///
/// Used for state values and session tokens, where the string ends up in a URL
/// query or an `Authorization` header and must survive both untouched.
pub(crate) fn random_hex(bytes: usize) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut raw = vec![0u8; bytes];
    fill_random(&mut raw);

    let mut out = String::with_capacity(bytes * 2);
    for byte in raw {
        out.push(char::from(HEX[usize::from(byte >> 4)]));
        out.push(char::from(HEX[usize::from(byte & 0x0f)]));
    }
    out
}

/// `bytes` bytes of randomness rendered as unpadded base64url.
///
/// This is the shape RFC 7636 §4.1 wants for a PKCE `code_verifier`: 32 bytes
/// become 43 characters drawn only from the unreserved set, which is inside the
/// 43..=128 the spec allows.
pub(crate) fn random_urlsafe(bytes: usize) -> String {
    let mut raw = vec![0u8; bytes];
    fill_random(&mut raw);
    URL_SAFE_NO_PAD.encode(raw)
}

/// The PKCE `S256` challenge for a verifier: `base64url(SHA-256(verifier))`,
/// unpadded, per RFC 7636 §4.2.
///
/// Deriving the challenge that actually goes out is `oauth2`'s job now
/// ([`crate::OAuthProvider::authorize_url`]). This stays as the **independent
/// second implementation** the tests check that one against: the RFC 7636
/// Appendix B vector below pins this function, and
/// `pkce_is_sent_exactly_to_the_providers_that_support_it` pins `oauth2`'s
/// output to this function — so a silent change in either is a failing test
/// rather than a provider that starts refusing every exchange. That makes it
/// test-only code, hence the `dead_code` allowance rather than a deletion.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) fn pkce_challenge(verifier: &str) -> String {
    URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()))
}

/// Constant-time string equality.
///
/// Lengths are treated as public, which is true here: every state value and
/// every session token this crate mints is a fixed size.
pub(crate) fn ct_eq(a: &str, b: &str) -> bool {
    a.len() == b.len() && bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn random_hex_is_the_right_width_and_never_repeats() {
        let mut seen = HashSet::new();
        for _ in 0..64 {
            let value = random_hex(32);
            assert_eq!(value.len(), 64);
            assert!(value
                .chars()
                .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
            assert!(seen.insert(value), "generated a duplicate");
        }
    }

    #[test]
    fn random_urlsafe_is_unpadded_and_url_clean() {
        let value = random_urlsafe(32);
        // 32 bytes → ceil(32/3)*4 = 44 with padding, 43 without.
        assert_eq!(value.len(), 43);
        assert!(!value.contains('='), "padding would need escaping: {value}");
        assert!(
            value
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_'),
            "not url-safe: {value}"
        );
    }

    #[test]
    fn pkce_challenge_matches_the_rfc_7636_test_vector() {
        // RFC 7636, Appendix B. If this ever drifts, every PKCE-enabled
        // provider starts rejecting the exchange — with an error that looks
        // like a bad client secret, so pin it here instead.
        assert_eq!(
            pkce_challenge("dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk"),
            "E9Melhoa2OwvFrEMTJguCHaoeK1t8URWbuGJSstw-cM"
        );
    }

    #[test]
    fn pkce_challenge_is_not_the_verifier() {
        let verifier = random_urlsafe(32);
        let challenge = pkce_challenge(&verifier);
        assert_ne!(challenge, verifier);
        assert_eq!(challenge.len(), 43);
    }

    #[test]
    fn constant_time_equality_agrees_with_ordinary_equality() {
        assert!(ct_eq("evasess_abc", "evasess_abc"));
        assert!(!ct_eq("evasess_abc", "evasess_abd"));
        assert!(!ct_eq("evasess_abc", "evasess_ab"));
        assert!(ct_eq("", ""));
    }
}
