//! Tenant-owned connection records and authenticated credential envelopes.
//! Provider code is supplied through `ConnectionVerifier`; core never imports plugins.

use crate::{async_trait, AsyncError, Result, WorkspaceBinding};
use base64::{engine::general_purpose::STANDARD, Engine};
use ring::{
    aead,
    rand::{SecureRandom, SystemRandom},
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{collections::BTreeMap, fmt, sync::Arc};

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ConnectionSecrets(BTreeMap<String, String>);

impl ConnectionSecrets {
    pub fn new(values: BTreeMap<String, String>) -> Self {
        Self(values)
    }
    pub fn values(&self) -> &BTreeMap<String, String> {
        &self.0
    }
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }
    pub fn merge(&mut self, values: BTreeMap<String, String>) {
        self.0.extend(values);
    }
}
impl fmt::Debug for ConnectionSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ConnectionSecrets(<redacted>)")
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct EncryptedConnectionSecrets(String);
impl EncryptedConnectionSecrets {
    pub fn encoded(&self) -> &str {
        &self.0
    }
}
impl fmt::Debug for EncryptedConnectionSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("EncryptedConnectionSecrets(<redacted>)")
    }
}

/// Internal persistence representation. HTTP handlers use a separate redacted view.
#[derive(Clone, Serialize, Deserialize)]
pub struct TenantConnection {
    pub id: String,
    pub tenant: String,
    pub provider: String,
    pub label: String,
    pub enabled: bool,
    pub settings: Value,
    pub workspace: Option<String>,
    pub encrypted_secrets: EncryptedConnectionSecrets,
    pub revision: u64,
}
impl fmt::Debug for TenantConnection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TenantConnection")
            .field("id", &self.id)
            .field("tenant", &self.tenant)
            .field("provider", &self.provider)
            .field("enabled", &self.enabled)
            .field("revision", &self.revision)
            .finish_non_exhaustive()
    }
}

#[derive(Clone, Debug)]
pub struct ResolvedConnection {
    pub record: TenantConnection,
    pub secrets: ConnectionSecrets,
}

pub struct VerifiedConnection {
    /// Canonical provider configuration, with no credentials.
    pub settings: Value,
    /// Identity obtained from the provider, never accepted from a form as proof.
    pub workspace: Option<String>,
}

#[async_trait]
pub trait ConnectionVerifier: Send + Sync {
    async fn verify(&self, connection: &ResolvedConnection) -> Result<VerifiedConnection>;
    async fn refresh(&self) -> Result<()> {
        Ok(())
    }
}

#[derive(Clone)]
pub struct ConnectionCipher(Arc<aead::LessSafeKey>);
impl fmt::Debug for ConnectionCipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("ConnectionCipher(<redacted>)")
    }
}
impl ConnectionCipher {
    pub fn from_base64(encoded: &str) -> Result<Self> {
        let mut bytes = STANDARD.decode(encoded.trim()).map_err(|_| key_error())?;
        let key = aead::UnboundKey::new(&aead::AES_256_GCM, &bytes).map_err(|_| key_error());
        bytes.fill(0);
        Ok(Self(Arc::new(aead::LessSafeKey::new(key?))))
    }

    pub fn encrypt(
        &self,
        tenant: &str,
        id: &str,
        provider: &str,
        secrets: &ConnectionSecrets,
    ) -> Result<EncryptedConnectionSecrets> {
        let mut nonce = [0u8; 12];
        SystemRandom::new()
            .fill(&mut nonce)
            .map_err(|_| crypto_error())?;
        let mut payload = serde_json::to_vec(secrets).map_err(|_| crypto_error())?;
        self.0
            .seal_in_place_append_tag(
                aead::Nonce::assume_unique_for_key(nonce),
                aead::Aad::from(aad(tenant, id, provider)?),
                &mut payload,
            )
            .map_err(|_| crypto_error())?;
        let mut envelope = nonce.to_vec();
        envelope.extend_from_slice(&payload);
        Ok(EncryptedConnectionSecrets(format!(
            "v1.{}",
            STANDARD.encode(envelope)
        )))
    }

    pub fn decrypt(&self, record: &TenantConnection) -> Result<ConnectionSecrets> {
        let raw = record
            .encrypted_secrets
            .0
            .strip_prefix("v1.")
            .ok_or_else(crypto_error)?;
        let mut bytes = STANDARD.decode(raw).map_err(|_| crypto_error())?;
        if bytes.len() < 28 {
            return Err(crypto_error());
        }
        let nonce: [u8; 12] = bytes[..12].try_into().map_err(|_| crypto_error())?;
        let result = self.0.open_in_place(
            aead::Nonce::assume_unique_for_key(nonce),
            aead::Aad::from(aad(&record.tenant, &record.id, &record.provider)?),
            &mut bytes[12..],
        );
        let decoded = match result {
            Ok(plain) => serde_json::from_slice(plain).map_err(|_| crypto_error()),
            Err(_) => Err(crypto_error()),
        };
        bytes.fill(0);
        decoded
    }
}
fn aad(tenant: &str, id: &str, provider: &str) -> Result<Vec<u8>> {
    serde_json::to_vec(&["everasync-connection-v1", tenant, id, provider])
        .map_err(|_| crypto_error())
}
fn key_error() -> AsyncError {
    AsyncError::Config("connection encryption requires a 32-byte base64 key".into())
}
fn crypto_error() -> AsyncError {
    AsyncError::Verification("connection credential envelope is invalid".into())
}

pub fn connection_key(id: &str) -> String {
    format!("connection:{id}")
}

/// Internal, secret-free runtime state; this is not a customer tenant or a
/// connection record, and no management route accepts this namespace.
pub const DISCORD_IDENTIFY_TENANT: &str = "__everasync_runtime__";

/// One shared key per provider-verified bot application, across all tenants.
/// Six integer seconds leave at least five elapsed seconds between permits.
pub fn discord_identify_permit(application_id: &str, now: i64) -> Result<(String, i64)> {
    let id = application_id.parse::<u64>().ok();
    if !id.is_some_and(|id| id != 0 && id.to_string() == application_id) || now < 0 {
        return Err(AsyncError::Storage(
            "invalid Discord IDENTIFY permit".into(),
        ));
    }
    let next = now
        .checked_add(6)
        .ok_or_else(|| AsyncError::Storage("invalid Discord IDENTIFY permit".into()))?;
    Ok((format!("discord-identify:{application_id}"), next))
}

pub fn decode_discord_identify_deadline(json: &str) -> Result<i64> {
    serde_json::from_str::<i64>(json)
        .ok()
        .filter(|deadline| *deadline >= 6)
        .ok_or_else(|| AsyncError::Storage("invalid stored Discord IDENTIFY permit".into()))
}

#[derive(Clone, Serialize, Deserialize)]
pub struct ConnectionLease {
    pub holder: String,
    pub expires_at: i64,
}
impl ConnectionLease {
    pub fn permits(&self, holder: &str, now: i64) -> bool {
        self.holder == holder || self.expires_at <= now
    }
}
pub fn lease_key(id: &str) -> String {
    format!("connection-lease:{id}")
}
pub fn lease_json(holder: &str, expires_at: i64) -> Result<String> {
    serde_json::to_string(&ConnectionLease {
        holder: holder.to_string(),
        expires_at,
    })
    .map_err(|_| AsyncError::Storage("lease encode failed".into()))
}
pub fn decode_lease(json: &str) -> Result<ConnectionLease> {
    serde_json::from_str(json).map_err(|_| AsyncError::Storage("lease decode failed".into()))
}
pub fn validate_lease(holder: &str, now: i64, expires_at: i64) -> Result<()> {
    if holder.is_empty()
        || holder.len() > 200
        || now < 0
        || expires_at <= now
        || expires_at.saturating_sub(now) > 120
    {
        Err(AsyncError::Storage("invalid connection lease".into()))
    } else {
        Ok(())
    }
}
pub fn encode_connection(record: &TenantConnection) -> Result<String> {
    serde_json::to_string(record)
        .map_err(|_| AsyncError::Storage("connection encode failed".into()))
}
pub fn decode_connection(tenant: &str, json: &str) -> Result<TenantConnection> {
    let record: TenantConnection = serde_json::from_str(json)
        .map_err(|_| AsyncError::Storage("connection decode failed".into()))?;
    if record.tenant != tenant {
        return Err(AsyncError::Storage("connection tenant mismatch".into()));
    }
    Ok(record)
}
pub fn validate_connection_write(
    tenant: &str,
    record: &TenantConnection,
    expected: Option<u64>,
    binding: Option<&WorkspaceBinding>,
) -> Result<()> {
    let next_revision = expected
        .unwrap_or(0)
        .checked_add(1)
        .ok_or_else(|| AsyncError::Storage("invalid connection revision".into()))?;
    if record.tenant != tenant
        || record.revision != next_revision
        || uuid::Uuid::parse_str(&record.id).is_err()
    {
        return Err(AsyncError::Storage("invalid connection write".into()));
    }
    if let Some(b) = binding {
        if b.tenant != tenant
            || b.channel != record.provider
            || Some(&b.workspace) != record.workspace.as_ref()
        {
            return Err(AsyncError::Storage("invalid connection binding".into()));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn invalid_identify_deadlines_fail_closed() {
        for invalid in [
            "",
            "null",
            "{}",
            "\"100\"",
            "-1",
            "0",
            "5",
            "1.5",
            "9223372036854775808",
        ] {
            assert!(decode_discord_identify_deadline(invalid).is_err());
        }
        assert_eq!(decode_discord_identify_deadline("106").unwrap(), 106);
    }
    fn record(cipher: &ConnectionCipher) -> TenantConnection {
        let secrets =
            ConnectionSecrets::new(BTreeMap::from([("token".into(), "never-log-me".into())]));
        TenantConnection {
            id: "id".into(),
            tenant: "a".into(),
            provider: "slack".into(),
            label: "Slack".into(),
            enabled: true,
            settings: Value::Null,
            workspace: None,
            revision: 1,
            encrypted_secrets: cipher.encrypt("a", "id", "slack", &secrets).unwrap(),
        }
    }
    #[test]
    fn encryption_is_random_and_rejects_tampering_and_cross_tenant_moves() {
        let cipher = ConnectionCipher::from_base64(&STANDARD.encode([7; 32])).unwrap();
        let one = record(&cipher);
        let two = record(&cipher);
        assert_ne!(
            one.encrypted_secrets.encoded(),
            two.encrypted_secrets.encoded()
        );
        assert_eq!(
            cipher.decrypt(&one).unwrap().get("token"),
            Some("never-log-me")
        );
        for field in ["tenant", "id", "provider"] {
            let mut moved = one.clone();
            match field {
                "tenant" => moved.tenant.push('x'),
                "id" => moved.id.push('x'),
                _ => moved.provider.push('x'),
            }
            assert!(cipher.decrypt(&moved).is_err());
        }
        let mut corrupt = one.clone();
        let mut envelope = STANDARD
            .decode(corrupt.encrypted_secrets.0.strip_prefix("v1.").unwrap())
            .unwrap();
        *envelope.last_mut().unwrap() ^= 1;
        corrupt.encrypted_secrets.0 = format!("v1.{}", STANDARD.encode(envelope));
        assert!(cipher.decrypt(&corrupt).is_err());
        assert!(ConnectionCipher::from_base64(&STANDARD.encode([8; 32]))
            .unwrap()
            .decrypt(&one)
            .is_err());
        let debug = format!("{one:?} {:?} {cipher:?}", cipher.decrypt(&one).unwrap());
        assert!(!debug.contains("never-log-me"));
        assert!(!debug.contains(one.encrypted_secrets.encoded()));
        assert!(!encode_connection(&one).unwrap().contains("never-log-me"));
    }
}
