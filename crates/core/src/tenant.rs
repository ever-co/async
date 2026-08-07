//! Tenancy — the isolation boundary.
//!
//! Ever Async is one binary in two shapes. Self-hosted, there is exactly **one**
//! implicit tenant ([`DEFAULT_TENANT`]) and nobody ever sees the word; as a SaaS
//! there are many, and every row a user can reach is scoped to theirs.
//!
//! Isolation is enforced in the storage layer, never in the UI. That is what
//! makes open sign-up safe: a stranger who registers lands in their own empty
//! tenant and cannot reach anyone else's policies or charter. Without that,
//! a public signup form on a writable API would be a vulnerability — which is
//! precisely why sign-up was refused before tenancy existed.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::auth::Role;
use crate::error::{AsyncError, Result};

/// The single implicit tenant a self-hosted install runs in.
///
/// Self-hosting is not a special case in the code — it is a tenant count of
/// one, so the same queries run in both shapes.
pub const DEFAULT_TENANT: &str = "default";

/// A customer boundary. Everything user-visible hangs off one of these.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Tenant {
    /// Stable opaque id, used as the foreign key on every scoped row.
    pub id: String,
    /// URL-safe handle shown to humans (`acme`).
    pub slug: String,
    pub display_name: String,
    pub created_at: DateTime<Utc>,
}

impl Tenant {
    /// The implicit tenant of a self-hosted install.
    pub fn default_tenant() -> Self {
        Self {
            id: DEFAULT_TENANT.to_string(),
            slug: DEFAULT_TENANT.to_string(),
            display_name: "Default".to_string(),
            created_at: DateTime::<Utc>::UNIX_EPOCH,
        }
    }

    pub fn is_default(&self) -> bool {
        self.id == DEFAULT_TENANT
    }
}

/// Slugs are used in URLs and must stay unambiguous.
pub fn validate_slug(slug: &str) -> Result<()> {
    let ok = !slug.is_empty()
        && slug.len() <= 40
        && slug
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        && !slug.starts_with('-')
        && !slug.ends_with('-');
    if ok {
        Ok(())
    } else {
        Err(AsyncError::Config(format!(
            "invalid tenant slug `{slug}` — use 1-40 chars of a-z, 0-9 and '-', not starting or ending with '-'"
        )))
    }
}

/// One person's standing in one tenant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Membership {
    pub tenant: String,
    /// Display name of the tenant, so a switcher needs no extra lookup.
    #[serde(default)]
    pub tenant_name: String,
    pub roles: Vec<Role>,
}

impl Membership {
    pub fn new(tenant: impl Into<String>, roles: Vec<Role>) -> Self {
        let tenant = tenant.into();
        Self {
            tenant_name: tenant.clone(),
            tenant,
            roles,
        }
    }
}

/// Where a chat workspace is bound. An installation is what ties a Slack team
/// or Discord guild to a tenant, so a login from that workspace can resolve to
/// the right tenant with no picker.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceBinding {
    /// Channel plugin id: "slack", "discord".
    pub channel: String,
    /// Platform-native workspace id (Slack team id, Discord guild id).
    pub workspace: String,
    pub tenant: String,
    /// Human label for the dashboard ("Acme Corp", "acme.slack.com").
    #[serde(default)]
    pub label: String,
    pub installed_at: DateTime<Utc>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_tenant_is_marked_default() {
        let t = Tenant::default_tenant();
        assert!(t.is_default());
        assert_eq!(t.id, DEFAULT_TENANT);
    }

    #[test]
    fn slug_rules() {
        for good in ["acme", "acme-corp", "a", "team123"] {
            assert!(validate_slug(good).is_ok(), "{good} should be valid");
        }
        for bad in [
            "",
            "-acme",
            "acme-",
            "Acme",
            "acme corp",
            "acme_corp",
            &"x".repeat(41),
        ] {
            assert!(validate_slug(bad).is_err(), "{bad} should be invalid");
        }
    }

    #[test]
    fn membership_defaults_its_display_name_to_the_id() {
        let m = Membership::new("acme", vec![Role::Operator]);
        assert_eq!(m.tenant, "acme");
        assert_eq!(m.tenant_name, "acme");
    }
}
