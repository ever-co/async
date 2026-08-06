//! Slack request-signature verification (`v0` scheme).
//!
//! Basestring is `v0:{timestamp}:{raw_body}`, MAC'd with HMAC-SHA256 under
//! the app's signing secret; the header carries `v0=` + lowercase hex.
//! Comparison MUST be constant-time — `Mac::verify_slice` provides that.

use ever_async_core::{AsyncError, Result};
use hmac::{Hmac, Mac};
use sha2::Sha256;

type HmacSha256 = Hmac<Sha256>;

/// Replay window Slack documents for `X-Slack-Request-Timestamp`.
const TIMESTAMP_TOLERANCE_SECS: i64 = 300;

/// Reject stale/replayed requests: `timestamp` must be within ±300s of `now`
/// (both in Unix seconds).
pub(crate) fn check_timestamp(timestamp: &str, now: i64) -> Result<()> {
    let ts: i64 = timestamp
        .parse()
        .map_err(|_| AsyncError::Verification("malformed X-Slack-Request-Timestamp".into()))?;
    if (now - ts).abs() > TIMESTAMP_TOLERANCE_SECS {
        return Err(AsyncError::Verification(
            "stale X-Slack-Request-Timestamp".into(),
        ));
    }
    Ok(())
}

/// Constant-time check of `X-Slack-Signature` against the recomputed MAC.
pub(crate) fn verify_signature(
    secret: &str,
    timestamp: &str,
    body: &[u8],
    signature: &str,
) -> Result<()> {
    let hex_sig = signature
        .strip_prefix("v0=")
        .ok_or_else(|| AsyncError::Verification("X-Slack-Signature missing v0= prefix".into()))?;
    let claimed = hex::decode(hex_sig)
        .map_err(|_| AsyncError::Verification("X-Slack-Signature is not hex".into()))?;
    let mut mac = HmacSha256::new_from_slice(secret.as_bytes())
        .map_err(|_| AsyncError::Verification("unusable signing secret".into()))?;
    mac.update(b"v0:");
    mac.update(timestamp.as_bytes());
    mac.update(b":");
    mac.update(body);
    mac.verify_slice(&claimed)
        .map_err(|_| AsyncError::Verification("X-Slack-Signature mismatch".into()))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SECRET: &str = "8f742231b10e8888abcd99yyyzzz85a5";
    const TIMESTAMP: &str = "1531420618";
    const BODY: &[u8] = b"token=xyz&team_id=T1DC2JH3J&command=%2Fweather&text=94070";

    /// Same code path the verifier uses, producing the header value.
    fn sign(secret: &str, timestamp: &str, body: &[u8]) -> String {
        let mut mac = HmacSha256::new_from_slice(secret.as_bytes()).unwrap();
        mac.update(b"v0:");
        mac.update(timestamp.as_bytes());
        mac.update(b":");
        mac.update(body);
        format!("v0={}", hex::encode(mac.finalize().into_bytes()))
    }

    #[test]
    fn accepts_correct_signature() {
        let sig = sign(SECRET, TIMESTAMP, BODY);
        assert!(verify_signature(SECRET, TIMESTAMP, BODY, &sig).is_ok());
    }

    #[test]
    fn rejects_tampered_signature() {
        let mut sig = sign(SECRET, TIMESTAMP, BODY).into_bytes();
        let last = sig.last_mut().unwrap();
        *last = if *last == b'0' { b'1' } else { b'0' };
        let tampered = String::from_utf8(sig).unwrap();
        let err = verify_signature(SECRET, TIMESTAMP, BODY, &tampered).unwrap_err();
        assert!(matches!(err, AsyncError::Verification(_)));
    }

    #[test]
    fn rejects_tampered_body() {
        let sig = sign(SECRET, TIMESTAMP, BODY);
        let err = verify_signature(SECRET, TIMESTAMP, b"token=evil", &sig).unwrap_err();
        assert!(matches!(err, AsyncError::Verification(_)));
    }

    #[test]
    fn rejects_missing_prefix_and_bad_hex() {
        let sig = sign(SECRET, TIMESTAMP, BODY);
        assert!(verify_signature(SECRET, TIMESTAMP, BODY, &sig[3..]).is_err());
        assert!(verify_signature(SECRET, TIMESTAMP, BODY, "v0=zz-not-hex").is_err());
    }

    #[test]
    fn timestamp_window_is_plus_minus_300s() {
        assert!(check_timestamp("1000", 1300).is_ok());
        assert!(check_timestamp("1300", 1000).is_ok());
        assert!(check_timestamp("1000", 1301).is_err());
        assert!(check_timestamp("not-a-number", 0).is_err());
    }
}
