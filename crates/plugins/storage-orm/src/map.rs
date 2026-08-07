//! Row → domain mapping, with no database anywhere near it.
//!
//! Everything here takes a SeaORM `Model` (or the primitives one decodes into)
//! and returns a core domain type, so the parts most likely to be wrong — which
//! of a column and a JSON blob wins for a nudge's tenant, what an out-of-range
//! timestamp does — are unit-testable without a connection.

use chrono::{DateTime, Utc};
use ever_async_core::{AsyncError, Membership, PendingNudge, Result, Tenant, WorkspaceBinding};

use crate::entity::{memberships, pending_nudges, tenants, workspace_bindings};

/// Milliseconds since the epoch back into a timestamp.
///
/// A row whose timestamp is out of range falls back to the epoch rather than
/// failing the whole query: one absurd value should not take the digest — or
/// the restart-time nudge restore — down with it.
pub(crate) fn millis_to_utc(ms: i64) -> DateTime<Utc> {
    DateTime::<Utc>::from_timestamp_millis(ms).unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
}

/// `COUNT(*)`/`SUM(...)` are never negative, but the wire type is signed.
pub(crate) fn count_to_u64(n: i64) -> u64 {
    n.max(0) as u64
}

/// `record_context_attached` takes a `u32`; the column is a 64-bit integer.
pub(crate) fn items_to_i64(items: u32) -> i64 {
    i64::from(items)
}

pub(crate) fn tenant_from_model(model: tenants::Model) -> Tenant {
    Tenant {
        id: model.id,
        slug: model.slug,
        display_name: model.display_name,
        created_at: millis_to_utc(model.created_at_ms),
    }
}

pub(crate) fn binding_from_model(model: workspace_bindings::Model) -> WorkspaceBinding {
    WorkspaceBinding {
        channel: model.channel,
        workspace: model.workspace,
        tenant: model.tenant,
        label: model.label,
        installed_at: millis_to_utc(model.installed_at_ms),
    }
}

pub(crate) fn membership_from_model(model: memberships::Model) -> Result<Membership> {
    let roles = serde_json::from_str(&model.roles)
        .map_err(|e| AsyncError::Storage(format!("roles decode: {e}")))?;
    Ok(Membership {
        tenant: model.tenant,
        tenant_name: model.tenant_name,
        roles,
    })
}

/// Decode a stored nudge, with the **column** — not the blob — deciding the
/// tenant.
///
/// The blob is whatever the writer serialized; the column is what the query
/// that found this row filtered on. Letting the blob win would mean a nudge
/// could fire into a tenant its row does not live in. A pre-tenancy blob has no
/// `tenant` key at all and decodes to the default, which the column then
/// confirms.
pub(crate) fn pending_nudge_from_model(model: pending_nudges::Model) -> Result<PendingNudge> {
    let mut nudge: PendingNudge = serde_json::from_str(&model.json)
        .map_err(|e| AsyncError::Storage(format!("pending nudge decode: {e}")))?;
    nudge.tenant = model.tenant;
    Ok(nudge)
}

/// Serialize a nudge for storage, stamping the caller's tenant onto it first so
/// the blob and the column can never disagree.
pub(crate) fn pending_nudge_to_json(tenant: &str, nudge: &PendingNudge) -> Result<(String, i64)> {
    let mut stored = nudge.clone();
    stored.tenant = tenant.to_string();
    let json = serde_json::to_string(&stored)
        .map_err(|e| AsyncError::Storage(format!("pending nudge encode: {e}")))?;
    Ok((json, stored.due_at.timestamp_millis()))
}

/// Decode a JSON column into a domain value, naming what failed.
pub(crate) fn decode_json<T: serde::de::DeserializeOwned>(what: &str, json: &str) -> Result<T> {
    serde_json::from_str(json).map_err(|e| AsyncError::Storage(format!("{what} decode: {e}")))
}

/// Encode a domain value for a JSON column.
pub(crate) fn encode_json<T: serde::Serialize>(what: &str, value: &T) -> Result<String> {
    serde_json::to_string(value).map_err(|e| AsyncError::Storage(format!("{what} encode: {e}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ever_async_core::{ChannelPolicy, Charter, Role, DEFAULT_TENANT};

    fn nudge_json(tenant: Option<&str>) -> String {
        let mut v = serde_json::json!({
            "message_key": "slack:C1:1.1",
            "channel": "slack",
            "workspace": "T1",
            "conversation": "C1",
            "message_id": "1.1",
            "author_id": "U1",
            "text": "I finished the PR",
            "reasons": ["no link"],
            "scheduled_at": "1970-01-01T00:00:00Z",
            "due_at": "1970-01-01T00:00:10Z",
        });
        if let Some(t) = tenant {
            v["tenant"] = serde_json::Value::String(t.to_string());
        }
        v.to_string()
    }

    fn nudge_model(tenant: &str, json: String) -> pending_nudges::Model {
        pending_nudges::Model {
            tenant: tenant.to_string(),
            message_key: "slack:C1:1.1".to_string(),
            json,
            due_at_ms: 10_000,
        }
    }

    #[test]
    fn millis_round_trip_and_survive_nonsense() {
        assert_eq!(millis_to_utc(0), DateTime::<Utc>::UNIX_EPOCH);
        assert_eq!(
            millis_to_utc(1_700_000_000_000).timestamp_millis(),
            1_700_000_000_000
        );
        assert_eq!(millis_to_utc(i64::MIN), DateTime::<Utc>::UNIX_EPOCH);
    }

    #[test]
    fn counts_never_go_negative() {
        assert_eq!(count_to_u64(7), 7);
        assert_eq!(count_to_u64(0), 0);
        assert_eq!(count_to_u64(-1), 0);
        assert_eq!(items_to_i64(u32::MAX), 4_294_967_295);
    }

    #[test]
    fn tenant_and_binding_map_from_their_columns() {
        let t = tenant_from_model(tenants::Model {
            id: "t-acme".into(),
            slug: "acme".into(),
            display_name: "Acme Corp".into(),
            created_at_ms: 0,
        });
        assert_eq!(t.id, "t-acme");
        assert_eq!(t.slug, "acme");
        assert_eq!(t.display_name, "Acme Corp");
        assert_eq!(t.created_at, DateTime::<Utc>::UNIX_EPOCH);

        let b = binding_from_model(workspace_bindings::Model {
            channel: "slack".into(),
            workspace: "T1".into(),
            tenant: "t-acme".into(),
            label: "Acme".into(),
            installed_at_ms: 1_000,
        });
        assert_eq!(b.channel, "slack");
        assert_eq!(b.tenant, "t-acme");
        assert_eq!(b.installed_at.timestamp_millis(), 1_000);
    }

    #[test]
    fn memberships_decode_their_roles() {
        let m = membership_from_model(memberships::Model {
            user_id: "u1".into(),
            tenant: "t-acme".into(),
            tenant_name: "Acme".into(),
            roles: r#"["operator"]"#.into(),
        })
        .unwrap();
        assert_eq!(m.tenant, "t-acme");
        assert_eq!(m.roles, vec![Role::Operator]);

        // Garbage in the column is an error, not a silent empty role set —
        // "no roles" and "unreadable roles" must not look the same.
        assert!(membership_from_model(memberships::Model {
            user_id: "u1".into(),
            tenant: "t".into(),
            tenant_name: "t".into(),
            roles: "not json".into(),
        })
        .is_err());
    }

    /// **The column wins.** A blob claiming another tenant must not move the
    /// nudge: the row's own column is what the scoped query matched.
    #[test]
    fn pending_nudge_takes_its_tenant_from_the_column() {
        let n = pending_nudge_from_model(nudge_model("acme", nudge_json(Some("globex")))).unwrap();
        assert_eq!(n.tenant, "acme");
        assert_eq!(n.message_key, "slack:C1:1.1");
        assert_eq!(n.due_at.timestamp_millis(), 10_000);
    }

    /// A row written before tenancy existed restores into the single implicit
    /// tenant rather than failing to decode.
    #[test]
    fn a_pre_tenancy_blob_restores_into_the_default_tenant() {
        let n = pending_nudge_from_model(nudge_model(DEFAULT_TENANT, nudge_json(None))).unwrap();
        assert_eq!(n.tenant, DEFAULT_TENANT);
        assert_eq!(n.author_id, "U1");
        assert_eq!(n.reasons, vec!["no link".to_string()]);
    }

    #[test]
    fn nudge_encode_stamps_the_callers_tenant_and_reports_the_due_time() {
        let mut n =
            pending_nudge_from_model(nudge_model("acme", nudge_json(Some("acme")))).unwrap();
        n.tenant = "stale".into();
        let (json, due_ms) = pending_nudge_to_json("acme", &n).unwrap();
        assert_eq!(due_ms, 10_000);
        assert!(json.contains("\"tenant\":\"acme\""));
        assert!(!json.contains("stale"));
    }

    #[test]
    fn json_columns_round_trip_policies_and_charters() {
        let policy = ChannelPolicy {
            nudge_delay_secs: 111,
            ..ChannelPolicy::default()
        };
        let encoded = encode_json("policy", &policy).unwrap();
        assert_eq!(
            decode_json::<ChannelPolicy>("policy", &encoded).unwrap(),
            policy
        );

        let charter = Charter {
            rules: vec!["Link the ticket.".into()],
        };
        let encoded = encode_json("charter", &charter).unwrap();
        assert_eq!(
            decode_json::<Charter>("charter", &encoded).unwrap(),
            charter
        );

        let err = decode_json::<Charter>("charter", "{").unwrap_err();
        assert!(err.to_string().contains("charter decode"));
    }
}
