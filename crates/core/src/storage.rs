//! Storage abstraction. Default backend is embedded SQLite (zero-dependency
//! single file — EXTREME easy-to-run); `MemoryStorage` backs tests and
//! ephemeral runs. Postgres can arrive later as another impl of [`Storage`].
//!
//! **This layer is the tenant isolation boundary.** Every scoped method takes
//! the tenant as its first argument, and the caller derives it from the
//! authenticated [`crate::auth::Principal`] or from a
//! [`WorkspaceBinding`] — never from anything a client sent. Enforcing
//! isolation here rather than in the UI is what makes open sign-up safe: a
//! stranger lands in their own empty tenant and no query can reach out of it.
//!
//! Self-hosting is not a second code path. With no tenants configured every
//! call runs with [`DEFAULT_TENANT`] and the queries are the same ones the SaaS
//! runs, with a tenant count of one.

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use crate::charter::Charter;
use crate::connections::{
    connection_key, decode_connection, encode_connection, validate_connection_write,
};
use crate::connections::{
    decode_discord_identify_deadline, discord_identify_permit, DISCORD_IDENTIFY_TENANT,
};
use crate::connections::{decode_lease, lease_json, lease_key, validate_lease, ConnectionLease};
use crate::digest::DigestCounters;
use crate::error::{AsyncError, Result};
use crate::event::InboundEvent;
use crate::policy::ChannelPolicy;
use crate::tenant::{validate_slug, Membership, Tenant, WorkspaceBinding, DEFAULT_TENANT};
use crate::{StoredNudgeAction, TenantConnection};

/// Serde default for the tenant of a row written before tenancy existed.
fn default_tenant() -> String {
    DEFAULT_TENANT.to_string()
}

/// Internal settings key; callback routes must resolve the tenant first.
pub fn nudge_action_key(id: &str) -> Result<String> {
    if !uuid::Uuid::parse_str(id).is_ok_and(|uuid| !uuid.is_nil() && uuid.to_string() == id) {
        return Err(AsyncError::Storage("invalid nudge action ID".into()));
    }
    Ok(format!("nudge-action:{id}"))
}

fn validate_nudge_action(tenant: &str, action: &StoredNudgeAction) -> Result<()> {
    nudge_action_key(&action.id)?;
    nudge_action_key(&action.connection_id)?;
    if tenant.is_empty()
        || tenant != action.tenant
        || action.connection_revision == 0
        || action.expires_at <= 0
        || action.rewrite.is_empty()
        || [
            &action.tenant,
            &action.application_id,
            &action.workspace,
            &action.conversation,
            &action.message_id,
            &action.author_id,
        ]
        .iter()
        .any(|value| value.is_empty() || value.len() > 200)
    {
        return Err(AsyncError::Storage("invalid nudge action context".into()));
    }
    Ok(())
}

pub fn encode_nudge_action(tenant: &str, action: &StoredNudgeAction) -> Result<String> {
    validate_nudge_action(tenant, action)?;
    let json = serde_json::to_string(action)
        .map_err(|_| AsyncError::Storage("nudge action encode failed".into()))?;
    if json.len() > 65_536 {
        return Err(AsyncError::Storage(
            "nudge action context is too large".into(),
        ));
    }
    Ok(json)
}

pub fn decode_nudge_action(tenant: &str, id: &str, json: &str) -> Result<StoredNudgeAction> {
    nudge_action_key(id)?;
    if json.len() > 65_536 {
        return Err(AsyncError::Storage(
            "nudge action context is too large".into(),
        ));
    }
    let action: StoredNudgeAction = serde_json::from_str(json)
        .map_err(|_| AsyncError::Storage("nudge action decode failed".into()))?;
    validate_nudge_action(tenant, &action)?;
    if action.id != id {
        return Err(AsyncError::Storage("nudge action ID mismatch".into()));
    }
    Ok(action)
}

/// A nudge waiting out its grace period, persisted so a restart does not
/// silently drop every pending nudge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingNudge {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connection_id: Option<String>,
    /// Tenant the nudge belongs to. Defaulted on decode so a row written by a
    /// pre-tenancy build restores into the implicit single tenant.
    #[serde(default = "default_tenant")]
    pub tenant: String,
    pub message_key: String,
    pub channel: String,
    pub workspace: String,
    pub conversation: String,
    pub message_id: String,
    pub author_id: String,
    /// The original message text — the rewrite suggestion is generated when
    /// the nudge fires, so it survives a restart with the nudge.
    #[serde(default)]
    pub text: String,
    pub reasons: Vec<String>,
    /// When the grace period started (self-correction is judged from here).
    pub scheduled_at: DateTime<Utc>,
    /// When the nudge becomes due.
    pub due_at: DateTime<Utc>,
}

impl PendingNudge {
    /// Rebuild the minimal event the LLM needs to suggest a rewrite.
    pub fn to_event(&self) -> InboundEvent {
        InboundEvent {
            connection_id: self.connection_id.clone(),
            tenant: self.tenant.clone(),
            channel: self.channel.clone(),
            workspace: self.workspace.clone(),
            conversation: self.conversation.clone(),
            message_id: self.message_id.clone(),
            thread_root: None,
            author: crate::event::UserRef {
                id: self.author_id.clone(),
                display_name: String::new(),
                is_bot: false,
            },
            text: self.text.clone(),
            links: Vec::new(),
            mentions: Vec::new(),
            is_edit: false,
            received_at: self.scheduled_at,
        }
    }
}

/// Persistence for everything the pipeline remembers.
///
/// Every method whose data belongs to a customer takes `tenant` **first**. That
/// argument is the isolation boundary: an implementation must scope the query
/// by it, and a caller must derive it from the authenticated principal or a
/// workspace binding rather than from a request parameter.
#[async_trait]
pub trait Storage: Send + Sync {
    /// Immutable, tenant-scoped context behind an opaque Discord nudge button.
    async fn save_nudge_action(&self, _tenant: &str, _action: &StoredNudgeAction) -> Result<()> {
        Err(AsyncError::Storage(
            "nudge action storage is not supported".into(),
        ))
    }
    async fn get_nudge_action(
        &self,
        _tenant: &str,
        _id: &str,
    ) -> Result<Option<StoredNudgeAction>> {
        Err(AsyncError::Storage(
            "nudge action storage is not supported".into(),
        ))
    }
    /// Internal gateway IDENTIFY pacing, shared by every connection using one
    /// provider-verified application ID. `now` is trusted Unix seconds. There
    /// is no release: a failed or abandoned IDENTIFY still consumes its slot.
    async fn claim_discord_identify(&self, _application_id: &str, _now: i64) -> Result<bool> {
        Err(AsyncError::Storage(
            "Discord IDENTIFY permits are not supported".into(),
        ))
    }
    async fn try_acquire_connection_lease(
        &self,
        _tenant: &str,
        _id: &str,
        _holder: &str,
        _now: i64,
        _expires_at: i64,
    ) -> Result<bool> {
        Err(AsyncError::Storage(
            "connection leases are not supported".into(),
        ))
    }
    async fn release_connection_lease(
        &self,
        _tenant: &str,
        _id: &str,
        _holder: &str,
    ) -> Result<()> {
        Err(AsyncError::Storage(
            "connection leases are not supported".into(),
        ))
    }
    /// Atomically create a tenant and its initial Board membership.
    async fn create_owned_tenant(&self, _tenant: &Tenant, _user_id: &str) -> Result<Membership> {
        Err(AsyncError::Storage(
            "tenant creation is not supported by this storage".into(),
        ))
    }
    async fn list_connections(&self, _tenant: &str) -> Result<Vec<TenantConnection>> {
        Err(AsyncError::Storage(
            "connections are not supported by this storage".into(),
        ))
    }
    async fn get_connection(&self, tenant: &str, id: &str) -> Result<Option<TenantConnection>> {
        Ok(self
            .list_connections(tenant)
            .await?
            .into_iter()
            .find(|c| c.id == id))
    }
    /// Internal runtime startup/ingress lookup. Never exposed by a dashboard route.
    async fn load_connections(&self) -> Result<Vec<TenantConnection>> {
        Err(AsyncError::Storage(
            "connections are not supported by this storage".into(),
        ))
    }
    async fn find_connection(&self, id: &str) -> Result<Option<TenantConnection>> {
        let mut matches = self
            .load_connections()
            .await?
            .into_iter()
            .filter(|c| c.id == id);
        let found = matches.next();
        if matches.next().is_some() {
            return Err(AsyncError::Storage("ambiguous connection identity".into()));
        }
        Ok(found)
    }
    /// CAS and workspace ownership claim are one transaction. `false` means conflict.
    async fn save_connection(
        &self,
        _tenant: &str,
        _record: &TenantConnection,
        _expected_revision: Option<u64>,
        _binding: Option<&WorkspaceBinding>,
    ) -> Result<bool> {
        Err(AsyncError::Storage(
            "connections are not supported by this storage".into(),
        ))
    }
    async fn record_event(&self, tenant: &str, event: &InboundEvent) -> Result<()>;

    /// Idempotency gate: `true` the first time a message key is seen,
    /// `false` for redeliveries. Platforms retry webhooks aggressively
    /// (Slack resends on any slow ack) and a double nudge is unforgivable.
    async fn claim_event(&self, tenant: &str, message_key: &str) -> Result<bool>;

    /// Did the author add a thread reply (or edit) under `root` after `since`?
    async fn has_author_followup(
        &self,
        tenant: &str,
        channel: &str,
        conversation: &str,
        root: &str,
        author_id: &str,
        since: DateTime<Utc>,
    ) -> Result<bool>;

    async fn get_policy(
        &self,
        tenant: &str,
        channel: &str,
        conversation: &str,
    ) -> Result<Option<ChannelPolicy>>;
    async fn set_policy(
        &self,
        tenant: &str,
        channel: &str,
        conversation: &str,
        policy: &ChannelPolicy,
    ) -> Result<()>;

    /// This tenant's charter override; `None` means "use the configured
    /// default". One charter per tenant, never one global row.
    async fn get_charter(&self, tenant: &str) -> Result<Option<Charter>>;
    async fn set_charter(&self, tenant: &str, charter: &Charter) -> Result<()>;

    async fn save_pending_nudge(&self, tenant: &str, nudge: &PendingNudge) -> Result<()>;
    async fn delete_pending_nudge(&self, tenant: &str, message_key: &str) -> Result<()>;

    /// **Claim the right to fire one pending nudge.** `true` for exactly one
    /// caller anywhere in the fleet; `false` for every other caller, including a
    /// second call from the same process.
    ///
    /// The claim *consumes* the row, so a winner has nothing left to delete and
    /// a nudge that was already cancelled — a button press, `/async off`, a
    /// follow-up — has no row for anyone to win. Losing is the ordinary
    /// multi-replica outcome, not an error.
    ///
    /// This is [`Storage::claim_event`]'s gate moved from ingress to delivery,
    /// and it is what makes the nudge scheduler safe above one replica. The
    /// scheduler is an in-process `tokio` timer map with nothing in it that
    /// crosses processes: N replicas arm N timers for the same nudge (every one
    /// of them restores the same global set at boot) and all N fire. They are
    /// *allowed* to, because this call elects the one that delivers.
    ///
    /// 🛑 **It must be a single atomic statement.** Read the row, decide, then
    /// delete it, and two replicas both read "pending", both decide yes, and the
    /// author is nudged twice by a product whose whole premise is not being
    /// annoying — the same race the schema's `ON CONFLICT` gate exists to close
    /// at ingress. Implementations therefore run one
    /// `DELETE ... WHERE tenant = ? AND message_key = ?` (or an equivalent
    /// conditional update) and let its affected-row count *be* the answer, so
    /// the winner is picked by the database and not by this process.
    async fn claim_pending_nudge(&self, tenant: &str, message_key: &str) -> Result<bool>;

    /// Every nudge still pending **across all tenants**, for restoring the
    /// schedule after a restart. Deliberately global: boot has no principal to
    /// scope by, and each [`PendingNudge`] carries the tenant it belongs to.
    ///
    /// Every replica restoring every nudge is safe *because of*
    /// [`Storage::claim_pending_nudge`] — see that method.
    async fn load_pending_nudges(&self) -> Result<Vec<PendingNudge>>;

    async fn record_nudge(&self, tenant: &str, message_key: &str, author_id: &str) -> Result<()>;
    async fn record_context_attached(
        &self,
        tenant: &str,
        message_key: &str,
        items: u32,
    ) -> Result<()>;

    async fn counters_since(&self, tenant: &str, since: DateTime<Utc>) -> Result<DigestCounters>;

    // ── Tenant management ────────────────────────────────────────────────
    // Unused by a self-hosted install, which never creates a second tenant.

    /// Register a new customer boundary. Fails when the id or the slug is
    /// already taken, and rejects a slug that would be ambiguous in a URL.
    async fn create_tenant(&self, tenant: &Tenant) -> Result<()>;
    async fn get_tenant(&self, id: &str) -> Result<Option<Tenant>>;
    async fn get_tenant_by_slug(&self, slug: &str) -> Result<Option<Tenant>>;
    /// Every tenant this user belongs to — the source of a session's
    /// memberships, and of the dashboard's tenant switcher.
    async fn list_tenants_for_user(&self, user_id: &str) -> Result<Vec<Membership>>;
    /// Add or replace one user's standing in one tenant.
    async fn upsert_membership(&self, user_id: &str, membership: &Membership) -> Result<()>;
    /// Bind a chat workspace (Slack team, Discord guild) to a tenant. This is
    /// what an "Add to Slack" installation writes.
    async fn bind_workspace(&self, binding: &WorkspaceBinding) -> Result<()>;
    /// Which tenant owns this chat workspace, if any. `None` is the ordinary
    /// self-hosted answer and the caller falls back to [`DEFAULT_TENANT`].
    async fn workspace_binding(
        &self,
        channel: &str,
        workspace: &str,
    ) -> Result<Option<WorkspaceBinding>>;
}

// ─── In-memory backend ────────────────────────────────────────────────────

/// One delivered nudge, for digest counters.
struct NudgeRecord {
    tenant: String,
    at: DateTime<Utc>,
}

/// One context card attachment, for digest counters.
struct ContextRecord {
    tenant: String,
    items: u32,
    at: DateTime<Utc>,
}

#[derive(Default)]
struct MemoryInner {
    nudge_actions: HashMap<(String, String), StoredNudgeAction>,
    discord_identify_deadlines: HashMap<String, i64>,
    connections: HashMap<(String, String), TenantConnection>,
    connection_leases: HashMap<(String, String), ConnectionLease>,
    /// Events carry their own tenant, written from the argument rather than
    /// from the event, so the caller's resolved tenant is always authoritative.
    events: Vec<InboundEvent>,
    claimed: HashSet<(String, String)>,
    policies: HashMap<(String, String, String), ChannelPolicy>,
    charters: HashMap<String, Charter>,
    pending: HashMap<(String, String), PendingNudge>,
    nudges: Vec<NudgeRecord>,
    contexts: Vec<ContextRecord>,
    tenants: HashMap<String, Tenant>,
    memberships: HashMap<String, Vec<Membership>>,
    bindings: HashMap<(String, String), WorkspaceBinding>,
}

/// Non-persistent backend for tests and `--storage memory` runs.
#[derive(Default)]
pub struct MemoryStorage {
    inner: Mutex<MemoryInner>,
}

impl MemoryStorage {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, MemoryInner>> {
        self.inner
            .lock()
            .map_err(|_| AsyncError::Storage("memory storage poisoned".into()))
    }
}

#[async_trait]
impl Storage for MemoryStorage {
    async fn save_nudge_action(&self, tenant: &str, action: &StoredNudgeAction) -> Result<()> {
        encode_nudge_action(tenant, action)?;
        let mut inner = self.lock()?;
        let key = (tenant.to_string(), action.id.clone());
        if inner.nudge_actions.contains_key(&key) {
            return Err(AsyncError::Storage("nudge action already exists".into()));
        }
        inner.nudge_actions.insert(key, action.clone());
        Ok(())
    }
    async fn get_nudge_action(&self, tenant: &str, id: &str) -> Result<Option<StoredNudgeAction>> {
        nudge_action_key(id)?;
        Ok(self
            .lock()?
            .nudge_actions
            .get(&(tenant.to_string(), id.to_string()))
            .cloned())
    }
    async fn claim_discord_identify(&self, application_id: &str, now: i64) -> Result<bool> {
        let (key, next) = discord_identify_permit(application_id, now)?;
        let mut inner = self.lock()?;
        if inner
            .discord_identify_deadlines
            .get(&key)
            .is_some_and(|old| *old > now)
        {
            return Ok(false);
        }
        inner.discord_identify_deadlines.insert(key, next);
        Ok(true)
    }
    async fn try_acquire_connection_lease(
        &self,
        tenant: &str,
        id: &str,
        holder: &str,
        now: i64,
        expires_at: i64,
    ) -> Result<bool> {
        validate_lease(holder, now, expires_at)?;
        let mut inner = self.lock()?;
        let key = (tenant.to_string(), id.to_string());
        if !inner.connections.get(&key).is_some_and(|c| c.enabled) {
            return Ok(false);
        }
        if inner
            .connection_leases
            .get(&key)
            .is_some_and(|lease| !lease.permits(holder, now))
        {
            return Ok(false);
        }
        inner.connection_leases.insert(
            key,
            ConnectionLease {
                holder: holder.to_string(),
                expires_at,
            },
        );
        Ok(true)
    }
    async fn release_connection_lease(&self, tenant: &str, id: &str, holder: &str) -> Result<()> {
        if let Some(lease) = self
            .lock()?
            .connection_leases
            .get_mut(&(tenant.to_string(), id.to_string()))
        {
            if lease.holder == holder {
                lease.expires_at = 0;
            }
        }
        Ok(())
    }
    async fn create_owned_tenant(&self, tenant: &Tenant, user_id: &str) -> Result<Membership> {
        validate_slug(&tenant.slug)?;
        let mut inner = self.lock()?;
        if inner
            .tenants
            .values()
            .any(|t| t.id == tenant.id || t.slug == tenant.slug)
        {
            return Err(AsyncError::Storage("tenant already exists".into()));
        }
        let membership = Membership {
            tenant: tenant.id.clone(),
            tenant_name: tenant.display_name.clone(),
            roles: vec![crate::Role::Board],
        };
        inner.tenants.insert(tenant.id.clone(), tenant.clone());
        inner
            .memberships
            .entry(user_id.to_string())
            .or_default()
            .push(membership.clone());
        Ok(membership)
    }
    async fn list_connections(&self, tenant: &str) -> Result<Vec<TenantConnection>> {
        Ok(self
            .lock()?
            .connections
            .values()
            .filter(|c| c.tenant == tenant)
            .cloned()
            .collect())
    }
    async fn load_connections(&self) -> Result<Vec<TenantConnection>> {
        Ok(self.lock()?.connections.values().cloned().collect())
    }
    async fn save_connection(
        &self,
        tenant: &str,
        record: &TenantConnection,
        expected: Option<u64>,
        binding: Option<&WorkspaceBinding>,
    ) -> Result<bool> {
        validate_connection_write(tenant, record, expected, binding)?;
        let mut inner = self.lock()?;
        let key = (tenant.to_string(), record.id.clone());
        if inner.connections.get(&key).map(|c| c.revision) != expected
            || inner
                .connections
                .values()
                .any(|c| c.id == record.id && c.tenant != tenant)
        {
            return Ok(false);
        }
        if let Some(b) = binding {
            let k = (b.channel.clone(), b.workspace.clone());
            if inner
                .bindings
                .get(&k)
                .is_some_and(|old| old.tenant != tenant)
            {
                return Ok(false);
            }
            inner.bindings.insert(k, b.clone());
        }
        inner.connections.insert(key, record.clone());
        Ok(true)
    }
    async fn record_event(&self, tenant: &str, event: &InboundEvent) -> Result<()> {
        let mut stored = event.clone();
        stored.tenant = tenant.to_string();
        self.lock()?.events.push(stored);
        Ok(())
    }

    async fn claim_event(&self, tenant: &str, message_key: &str) -> Result<bool> {
        Ok(self
            .lock()?
            .claimed
            .insert((tenant.to_string(), message_key.to_string())))
    }

    async fn has_author_followup(
        &self,
        tenant: &str,
        channel: &str,
        conversation: &str,
        root: &str,
        author_id: &str,
        since: DateTime<Utc>,
    ) -> Result<bool> {
        Ok(self.lock()?.events.iter().any(|e| {
            e.tenant == tenant
                && e.scope_channel() == channel
                && e.conversation == conversation
                && e.author.id == author_id
                && e.received_at > since
                && (e.thread_root.as_deref() == Some(root) || (e.is_edit && e.message_id == root))
        }))
    }

    async fn get_policy(
        &self,
        tenant: &str,
        channel: &str,
        conversation: &str,
    ) -> Result<Option<ChannelPolicy>> {
        Ok(self
            .lock()?
            .policies
            .get(&(
                tenant.to_string(),
                channel.to_string(),
                conversation.to_string(),
            ))
            .cloned())
    }

    async fn set_policy(
        &self,
        tenant: &str,
        channel: &str,
        conversation: &str,
        policy: &ChannelPolicy,
    ) -> Result<()> {
        self.lock()?.policies.insert(
            (
                tenant.to_string(),
                channel.to_string(),
                conversation.to_string(),
            ),
            policy.clone(),
        );
        Ok(())
    }

    async fn get_charter(&self, tenant: &str) -> Result<Option<Charter>> {
        Ok(self.lock()?.charters.get(tenant).cloned())
    }

    async fn set_charter(&self, tenant: &str, charter: &Charter) -> Result<()> {
        self.lock()?
            .charters
            .insert(tenant.to_string(), charter.clone());
        Ok(())
    }

    async fn save_pending_nudge(&self, tenant: &str, nudge: &PendingNudge) -> Result<()> {
        let mut stored = nudge.clone();
        stored.tenant = tenant.to_string();
        self.lock()?
            .pending
            .insert((tenant.to_string(), nudge.message_key.clone()), stored);
        Ok(())
    }

    async fn delete_pending_nudge(&self, tenant: &str, message_key: &str) -> Result<()> {
        self.lock()?
            .pending
            .remove(&(tenant.to_string(), message_key.to_string()));
        Ok(())
    }

    async fn claim_pending_nudge(&self, tenant: &str, message_key: &str) -> Result<bool> {
        // `HashMap::remove` reports whether *this* call was the one that took
        // the entry, under a lock held across the whole operation — the
        // in-memory spelling of `DELETE ... ` returning its row count. Written
        // this way rather than as `contains_key` + `remove` so no backend
        // anywhere in the tree carries the read-then-write shape that races.
        Ok(self
            .lock()?
            .pending
            .remove(&(tenant.to_string(), message_key.to_string()))
            .is_some())
    }

    async fn load_pending_nudges(&self) -> Result<Vec<PendingNudge>> {
        Ok(self.lock()?.pending.values().cloned().collect())
    }

    async fn record_nudge(&self, tenant: &str, _message_key: &str, _author_id: &str) -> Result<()> {
        self.lock()?.nudges.push(NudgeRecord {
            tenant: tenant.to_string(),
            at: Utc::now(),
        });
        Ok(())
    }

    async fn record_context_attached(
        &self,
        tenant: &str,
        _message_key: &str,
        items: u32,
    ) -> Result<()> {
        self.lock()?.contexts.push(ContextRecord {
            tenant: tenant.to_string(),
            items,
            at: Utc::now(),
        });
        Ok(())
    }

    async fn counters_since(&self, tenant: &str, since: DateTime<Utc>) -> Result<DigestCounters> {
        let inner = self.lock()?;
        Ok(DigestCounters {
            events_seen: inner
                .events
                .iter()
                .filter(|e| e.tenant == tenant && e.received_at > since)
                .count() as u64,
            nudges_sent: inner
                .nudges
                .iter()
                .filter(|n| n.tenant == tenant && n.at > since)
                .count() as u64,
            context_items_attached: inner
                .contexts
                .iter()
                .filter(|c| c.tenant == tenant && c.at > since)
                .map(|c| u64::from(c.items))
                .sum(),
        })
    }

    async fn create_tenant(&self, tenant: &Tenant) -> Result<()> {
        validate_slug(&tenant.slug)?;
        let mut inner = self.lock()?;
        if inner.tenants.contains_key(&tenant.id) {
            return Err(AsyncError::Storage(format!(
                "tenant id `{}` already exists",
                tenant.id
            )));
        }
        if inner.tenants.values().any(|t| t.slug == tenant.slug) {
            return Err(AsyncError::Storage(format!(
                "tenant slug `{}` is already taken",
                tenant.slug
            )));
        }
        inner.tenants.insert(tenant.id.clone(), tenant.clone());
        Ok(())
    }

    async fn get_tenant(&self, id: &str) -> Result<Option<Tenant>> {
        Ok(self.lock()?.tenants.get(id).cloned())
    }

    async fn get_tenant_by_slug(&self, slug: &str) -> Result<Option<Tenant>> {
        Ok(self
            .lock()?
            .tenants
            .values()
            .find(|t| t.slug == slug)
            .cloned())
    }

    async fn list_tenants_for_user(&self, user_id: &str) -> Result<Vec<Membership>> {
        Ok(self
            .lock()?
            .memberships
            .get(user_id)
            .cloned()
            .unwrap_or_default())
    }

    async fn upsert_membership(&self, user_id: &str, membership: &Membership) -> Result<()> {
        let mut inner = self.lock()?;
        let held = inner.memberships.entry(user_id.to_string()).or_default();
        match held.iter_mut().find(|m| m.tenant == membership.tenant) {
            Some(existing) => *existing = membership.clone(),
            None => held.push(membership.clone()),
        }
        Ok(())
    }

    async fn bind_workspace(&self, binding: &WorkspaceBinding) -> Result<()> {
        let mut inner = self.lock()?;
        if inner
            .bindings
            .get(&(binding.channel.clone(), binding.workspace.clone()))
            .is_some_and(|old| old.tenant != binding.tenant)
        {
            return Err(AsyncError::Storage(
                "workspace belongs to another tenant".into(),
            ));
        }
        inner.bindings.insert(
            (binding.channel.clone(), binding.workspace.clone()),
            binding.clone(),
        );
        Ok(())
    }

    async fn workspace_binding(
        &self,
        channel: &str,
        workspace: &str,
    ) -> Result<Option<WorkspaceBinding>> {
        Ok(self
            .lock()?
            .bindings
            .get(&(channel.to_string(), workspace.to_string()))
            .cloned())
    }
}

// ─── SQLite backend (feature = "sqlite", on by default) ───────────────────

#[cfg(feature = "sqlite")]
mod sqlite {
    use super::*;
    use rusqlite::Connection;

    fn connection_storage_error(_: rusqlite::Error) -> AsyncError {
        AsyncError::Storage("connection storage operation failed".into())
    }

    /// One table that gained a `tenant` column when tenancy arrived.
    ///
    /// `body` is the column list of the *current* schema, used both to create
    /// the table fresh and to rebuild a pre-tenancy one; `legacy_columns` is
    /// what a pre-tenancy file holds, which is exactly what gets copied across.
    struct ScopedTable {
        name: &'static str,
        body: &'static str,
        legacy_columns: &'static str,
    }

    /// Every tenant-scoped table, newest schema.
    ///
    /// `tenant` is part of the PRIMARY KEY wherever there was one: without it a
    /// single global `settings.key = 'charter'` row would mean one charter for
    /// the whole deployment, and one tenant's policy would overwrite another's.
    const SCOPED_TABLES: &[ScopedTable] = &[
        ScopedTable {
            name: "events",
            body: "tenant TEXT NOT NULL DEFAULT 'default',
                   channel TEXT NOT NULL,
                   conversation TEXT NOT NULL,
                   message_id TEXT NOT NULL,
                   thread_root TEXT,
                   author_id TEXT NOT NULL,
                   is_edit INTEGER NOT NULL DEFAULT 0,
                   received_at_ms INTEGER NOT NULL",
            legacy_columns:
                "channel, conversation, message_id, thread_root, author_id, is_edit, received_at_ms",
        },
        ScopedTable {
            name: "seen_events",
            body: "tenant TEXT NOT NULL DEFAULT 'default',
                   message_key TEXT NOT NULL,
                   at_ms INTEGER NOT NULL,
                   PRIMARY KEY (tenant, message_key)",
            legacy_columns: "message_key, at_ms",
        },
        ScopedTable {
            name: "policies",
            body: "tenant TEXT NOT NULL DEFAULT 'default',
                   channel TEXT NOT NULL,
                   conversation TEXT NOT NULL,
                   json TEXT NOT NULL,
                   PRIMARY KEY (tenant, channel, conversation)",
            legacy_columns: "channel, conversation, json",
        },
        ScopedTable {
            name: "settings",
            body: "tenant TEXT NOT NULL DEFAULT 'default',
                   key TEXT NOT NULL,
                   json TEXT NOT NULL,
                   PRIMARY KEY (tenant, key)",
            legacy_columns: "key, json",
        },
        ScopedTable {
            name: "pending_nudges",
            body: "tenant TEXT NOT NULL DEFAULT 'default',
                   message_key TEXT NOT NULL,
                   json TEXT NOT NULL,
                   due_at_ms INTEGER NOT NULL,
                   PRIMARY KEY (tenant, message_key)",
            legacy_columns: "message_key, json, due_at_ms",
        },
        ScopedTable {
            name: "nudges",
            body: "tenant TEXT NOT NULL DEFAULT 'default',
                   message_key TEXT NOT NULL,
                   author_id TEXT NOT NULL,
                   at_ms INTEGER NOT NULL",
            legacy_columns: "message_key, author_id, at_ms",
        },
        ScopedTable {
            name: "contexts",
            body: "tenant TEXT NOT NULL DEFAULT 'default',
                   message_key TEXT NOT NULL,
                   items INTEGER NOT NULL,
                   at_ms INTEGER NOT NULL",
            legacy_columns: "message_key, items, at_ms",
        },
    ];

    /// Tables that only ever existed in the tenant-aware schema.
    const TENANCY_TABLES: &str = "CREATE TABLE IF NOT EXISTS tenants (
            id TEXT PRIMARY KEY,
            slug TEXT NOT NULL UNIQUE,
            display_name TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS memberships (
            user_id TEXT NOT NULL,
            tenant TEXT NOT NULL,
            tenant_name TEXT NOT NULL,
            roles TEXT NOT NULL,
            PRIMARY KEY (user_id, tenant)
        );
        CREATE TABLE IF NOT EXISTS workspace_bindings (
            channel TEXT NOT NULL,
            workspace TEXT NOT NULL,
            tenant TEXT NOT NULL,
            label TEXT NOT NULL DEFAULT '',
            installed_at_ms INTEGER NOT NULL,
            PRIMARY KEY (channel, workspace)
        );
        CREATE INDEX IF NOT EXISTS idx_bindings_tenant
            ON workspace_bindings (tenant);";

    /// Indexes over the scoped tables. Tenant leads every one of them, so a
    /// scoped query never scans another tenant's rows.
    const SCOPED_INDEXES: &str = "CREATE INDEX IF NOT EXISTS idx_events_thread
            ON events (tenant, channel, conversation, author_id, received_at_ms);
        CREATE INDEX IF NOT EXISTS idx_nudges_tenant_at ON nudges (tenant, at_ms);
        CREATE INDEX IF NOT EXISTS idx_contexts_tenant_at ON contexts (tenant, at_ms);";

    /// Embedded single-file backend. Connection access is serialized behind a
    /// mutex; statements are sub-millisecond at MVP scale.
    pub struct SqliteStorage {
        conn: Mutex<Connection>,
    }

    impl SqliteStorage {
        /// Open (creating if needed) the database at `path`, migrating a
        /// pre-tenancy file in place.
        pub fn open(path: &str) -> Result<Self> {
            let conn = Connection::open(path)
                .map_err(|e| AsyncError::Storage(format!("open {path}: {e}")))?;
            conn.execute_batch("PRAGMA journal_mode=WAL;")
                .map_err(|e| AsyncError::Storage(format!("pragma: {e}")))?;

            // Order matters: a legacy table has to grow its `tenant` column
            // before an index that mentions `tenant` can be created over it.
            migrate_tenant_column(&conn)?;
            create_schema(&conn)?;

            Ok(Self {
                conn: Mutex::new(conn),
            })
        }

        fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
            self.conn
                .lock()
                .map_err(|_| AsyncError::Storage("sqlite lock poisoned".into()))
        }
    }

    /// Create every table and index at the current schema. Idempotent.
    fn create_schema(conn: &Connection) -> Result<()> {
        for table in SCOPED_TABLES {
            let sql = format!(
                "CREATE TABLE IF NOT EXISTS {} ({});",
                table.name, table.body
            );
            conn.execute_batch(&sql)
                .map_err(|e| AsyncError::Storage(format!("create {}: {e}", table.name)))?;
        }
        conn.execute_batch(TENANCY_TABLES)
            .map_err(|e| AsyncError::Storage(format!("create tenancy tables: {e}")))?;
        conn.execute_batch(SCOPED_INDEXES)
            .map_err(|e| AsyncError::Storage(format!("create indexes: {e}")))?;
        Ok(())
    }

    /// Bring a database written before tenancy up to the current schema.
    ///
    /// An existing self-hosted install must keep working across the upgrade, so
    /// this rebuilds each pre-tenancy table with the `tenant` column added and
    /// every existing row assigned to [`DEFAULT_TENANT`] — that install *is*
    /// the default tenant. A rebuild rather than `ALTER TABLE ADD COLUMN`
    /// because the tenant has to join the PRIMARY KEY: leaving `settings.key`
    /// alone as the key would cap the whole deployment at one charter.
    ///
    /// Each table is converted in its own transaction, and a file already at
    /// the current schema is left completely untouched.
    fn migrate_tenant_column(conn: &Connection) -> Result<()> {
        for table in SCOPED_TABLES {
            if !table_exists(conn, table.name)? || column_exists(conn, table.name, "tenant")? {
                continue;
            }
            let name = table.name;
            let tmp = format!("{name}__tenant_migration");
            let cols = table.legacy_columns;
            let sql = format!(
                "BEGIN;
                 CREATE TABLE {tmp} ({body});
                 INSERT INTO {tmp} (tenant, {cols}) SELECT '{DEFAULT_TENANT}', {cols} FROM {name};
                 DROP TABLE {name};
                 ALTER TABLE {tmp} RENAME TO {name};
                 COMMIT;",
                body = table.body,
            );
            conn.execute_batch(&sql).map_err(|e| {
                AsyncError::Storage(format!("migrate {name} to the tenant-scoped schema: {e}"))
            })?;
            tracing::info!(
                table = name,
                tenant = DEFAULT_TENANT,
                "migrated pre-tenancy table; existing rows kept in the default tenant"
            );
        }
        Ok(())
    }

    fn table_exists(conn: &Connection, name: &str) -> Result<bool> {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = ?1",
                rusqlite::params![name],
                |row| row.get(0),
            )
            .map_err(|e| AsyncError::Storage(format!("inspect {name}: {e}")))?;
        Ok(count > 0)
    }

    fn column_exists(conn: &Connection, table: &str, column: &str) -> Result<bool> {
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM pragma_table_info(?1) WHERE name = ?2",
                rusqlite::params![table, column],
                |row| row.get(0),
            )
            .map_err(|e| AsyncError::Storage(format!("inspect {table}.{column}: {e}")))?;
        Ok(count > 0)
    }

    /// Read one optional string column, mapping "no rows" to `None`.
    fn optional_text(
        conn: &Connection,
        sql: &str,
        params: &[&dyn rusqlite::ToSql],
    ) -> Result<Option<String>> {
        conn.query_row(sql, params, |row| row.get::<_, String>(0))
            .map(Some)
            .or_else(|e| match e {
                rusqlite::Error::QueryReturnedNoRows => Ok(None),
                other => Err(AsyncError::Storage(other.to_string())),
            })
    }

    fn millis_to_utc(ms: i64) -> DateTime<Utc> {
        DateTime::<Utc>::from_timestamp_millis(ms).unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
    }

    #[async_trait]
    impl Storage for SqliteStorage {
        async fn save_nudge_action(&self, tenant: &str, action: &StoredNudgeAction) -> Result<()> {
            let json = encode_nudge_action(tenant, action)?;
            self.lock()?
                .execute(
                    "INSERT INTO settings (tenant,key,json) VALUES (?1,?2,?3)",
                    rusqlite::params![tenant, nudge_action_key(&action.id)?, json],
                )
                .map_err(connection_storage_error)?;
            Ok(())
        }
        async fn get_nudge_action(
            &self,
            tenant: &str,
            id: &str,
        ) -> Result<Option<StoredNudgeAction>> {
            use rusqlite::OptionalExtension;
            let key = nudge_action_key(id)?;
            let json: Option<String> = self
                .lock()?
                .query_row(
                    "SELECT json FROM settings WHERE tenant=?1 AND key=?2",
                    rusqlite::params![tenant, key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(connection_storage_error)?;
            json.as_deref()
                .map(|json| decode_nudge_action(tenant, id, json))
                .transpose()
        }
        async fn claim_discord_identify(&self, application_id: &str, now: i64) -> Result<bool> {
            let (key, next) = discord_identify_permit(application_id, now)?;
            use rusqlite::OptionalExtension;
            let mut conn = self.lock()?;
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(connection_storage_error)?;
            let old: Option<String> = tx
                .query_row(
                    "SELECT json FROM settings WHERE tenant=?1 AND key=?2",
                    rusqlite::params![DISCORD_IDENTIFY_TENANT, key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(connection_storage_error)?;
            if old
                .as_deref()
                .map(decode_discord_identify_deadline)
                .transpose()?
                .is_some_and(|deadline| deadline > now)
            {
                return Ok(false);
            }
            tx.execute(
                "INSERT INTO settings (tenant,key,json) VALUES (?1,?2,?3) ON CONFLICT(tenant,key) DO UPDATE SET json=excluded.json",
                rusqlite::params![DISCORD_IDENTIFY_TENANT,key,next.to_string()],
            ).map_err(connection_storage_error)?;
            tx.commit().map_err(connection_storage_error)?;
            Ok(true)
        }
        async fn try_acquire_connection_lease(
            &self,
            tenant: &str,
            id: &str,
            holder: &str,
            now: i64,
            expires_at: i64,
        ) -> Result<bool> {
            validate_lease(holder, now, expires_at)?;
            use rusqlite::OptionalExtension;
            let mut conn = self.lock()?;
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(connection_storage_error)?;
            let record: Option<String> = tx
                .query_row(
                    "SELECT json FROM settings WHERE tenant=?1 AND key=?2",
                    rusqlite::params![tenant, connection_key(id)],
                    |r| r.get(0),
                )
                .optional()
                .map_err(connection_storage_error)?;
            if !record
                .map(|j| decode_connection(tenant, &j).map(|c| c.enabled))
                .transpose()?
                .unwrap_or(false)
            {
                return Ok(false);
            }
            let key = lease_key(id);
            let old: Option<String> = tx
                .query_row(
                    "SELECT json FROM settings WHERE tenant=?1 AND key=?2",
                    rusqlite::params![tenant, key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(connection_storage_error)?;
            if old
                .as_deref()
                .map(decode_lease)
                .transpose()?
                .is_some_and(|lease| !lease.permits(holder, now))
            {
                return Ok(false);
            }
            tx.execute("INSERT INTO settings (tenant,key,json) VALUES (?1,?2,?3) ON CONFLICT(tenant,key) DO UPDATE SET json=excluded.json",rusqlite::params![tenant,key,lease_json(holder,expires_at)?]).map_err(connection_storage_error)?;
            tx.commit().map_err(connection_storage_error)?;
            Ok(true)
        }
        async fn release_connection_lease(
            &self,
            tenant: &str,
            id: &str,
            holder: &str,
        ) -> Result<()> {
            use rusqlite::OptionalExtension;
            let mut conn = self.lock()?;
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(connection_storage_error)?;
            let key = lease_key(id);
            let old: Option<String> = tx
                .query_row(
                    "SELECT json FROM settings WHERE tenant=?1 AND key=?2",
                    rusqlite::params![tenant, key],
                    |r| r.get(0),
                )
                .optional()
                .map_err(connection_storage_error)?;
            if old
                .as_deref()
                .map(decode_lease)
                .transpose()?
                .is_some_and(|lease| lease.holder == holder)
            {
                tx.execute(
                    "UPDATE settings SET json=?3 WHERE tenant=?1 AND key=?2",
                    rusqlite::params![tenant, key, lease_json(holder, 0)?],
                )
                .map_err(connection_storage_error)?;
            }
            tx.commit().map_err(connection_storage_error)?;
            Ok(())
        }
        async fn create_owned_tenant(&self, tenant: &Tenant, user_id: &str) -> Result<Membership> {
            validate_slug(&tenant.slug)?;
            let membership = Membership {
                tenant: tenant.id.clone(),
                tenant_name: tenant.display_name.clone(),
                roles: vec![crate::Role::Board],
            };
            let roles = serde_json::to_string(&membership.roles)
                .map_err(|_| AsyncError::Storage("membership encode failed".into()))?;
            let mut conn = self.lock()?;
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(connection_storage_error)?;
            tx.execute(
                "INSERT INTO tenants (id,slug,display_name,created_at_ms) VALUES (?1,?2,?3,?4)",
                rusqlite::params![
                    tenant.id,
                    tenant.slug,
                    tenant.display_name,
                    tenant.created_at.timestamp_millis()
                ],
            )
            .map_err(connection_storage_error)?;
            tx.execute(
                "INSERT INTO memberships (user_id,tenant,tenant_name,roles) VALUES (?1,?2,?3,?4)",
                rusqlite::params![user_id, tenant.id, tenant.display_name, roles],
            )
            .map_err(connection_storage_error)?;
            tx.commit().map_err(connection_storage_error)?;
            Ok(membership)
        }
        async fn get_connection(&self, tenant: &str, id: &str) -> Result<Option<TenantConnection>> {
            let conn = self.lock()?;
            use rusqlite::OptionalExtension;
            let json: Option<String> = conn
                .query_row(
                    "SELECT json FROM settings WHERE tenant=?1 AND key=?2",
                    rusqlite::params![tenant, connection_key(id)],
                    |row| row.get(0),
                )
                .optional()
                .map_err(connection_storage_error)?;
            json.map(|j| decode_connection(tenant, &j)).transpose()
        }
        async fn list_connections(&self, tenant: &str) -> Result<Vec<TenantConnection>> {
            let conn = self.lock()?;
            let mut stmt = conn.prepare("SELECT json FROM settings WHERE tenant=?1 AND key LIKE 'connection:%' ORDER BY key").map_err(connection_storage_error)?;
            let rows = stmt
                .query_map([tenant], |row| row.get::<_, String>(0))
                .map_err(connection_storage_error)?;
            rows.map(|r| decode_connection(tenant, &r.map_err(connection_storage_error)?))
                .collect()
        }
        async fn load_connections(&self) -> Result<Vec<TenantConnection>> {
            let conn = self.lock()?;
            let mut stmt = conn.prepare("SELECT tenant,json FROM settings WHERE key LIKE 'connection:%' ORDER BY tenant,key").map_err(connection_storage_error)?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(connection_storage_error)?;
            rows.map(|r| {
                let (tenant, json) = r.map_err(connection_storage_error)?;
                decode_connection(&tenant, &json)
            })
            .collect()
        }
        async fn find_connection(&self, id: &str) -> Result<Option<TenantConnection>> {
            let conn = self.lock()?;
            let mut stmt = conn
                .prepare("SELECT tenant,json FROM settings WHERE key=?1 LIMIT 2")
                .map_err(connection_storage_error)?;
            let rows = stmt
                .query_map([connection_key(id)], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .map_err(connection_storage_error)?;
            let records: Result<Vec<_>> = rows
                .map(|r| {
                    let (tenant, json) = r.map_err(connection_storage_error)?;
                    decode_connection(&tenant, &json)
                })
                .collect();
            let mut records = records?;
            if records.len() > 1 {
                return Err(AsyncError::Storage("ambiguous connection identity".into()));
            }
            Ok(records.pop())
        }
        async fn save_connection(
            &self,
            tenant: &str,
            record: &TenantConnection,
            expected: Option<u64>,
            binding: Option<&WorkspaceBinding>,
        ) -> Result<bool> {
            validate_connection_write(tenant, record, expected, binding)?;
            use rusqlite::OptionalExtension;
            let key = connection_key(&record.id);
            let json = encode_connection(record)?;
            let mut conn = self.lock()?;
            let tx = conn
                .transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)
                .map_err(connection_storage_error)?;
            let old: Option<String> = tx
                .query_row(
                    "SELECT json FROM settings WHERE tenant=?1 AND key=?2",
                    rusqlite::params![tenant, key],
                    |row| row.get(0),
                )
                .optional()
                .map_err(connection_storage_error)?;
            if old
                .as_deref()
                .map(|j| decode_connection(tenant, j).map(|c| c.revision))
                .transpose()?
                != expected
            {
                return Ok(false);
            }
            let other: bool = tx
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM settings WHERE key=?1 AND tenant<>?2)",
                    rusqlite::params![key, tenant],
                    |row| row.get(0),
                )
                .map_err(connection_storage_error)?;
            if other {
                return Ok(false);
            }
            if let Some(b) = binding {
                let count = tx.execute("INSERT INTO workspace_bindings (channel,workspace,tenant,label,installed_at_ms) VALUES (?1,?2,?3,?4,?5) ON CONFLICT(channel,workspace) DO UPDATE SET label=excluded.label,installed_at_ms=excluded.installed_at_ms WHERE workspace_bindings.tenant=excluded.tenant",rusqlite::params![b.channel,b.workspace,b.tenant,b.label,b.installed_at.timestamp_millis()]).map_err(connection_storage_error)?;
                if count != 1 {
                    return Ok(false);
                }
            }
            tx.execute("INSERT INTO settings (tenant,key,json) VALUES (?1,?2,?3) ON CONFLICT(tenant,key) DO UPDATE SET json=excluded.json",rusqlite::params![tenant,key,json]).map_err(connection_storage_error)?;
            tx.commit().map_err(connection_storage_error)?;
            Ok(true)
        }
        async fn record_event(&self, tenant: &str, event: &InboundEvent) -> Result<()> {
            self.lock()?
                .execute(
                    "INSERT INTO events
                     (tenant, channel, conversation, message_id, thread_root, author_id, is_edit,
                      received_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    rusqlite::params![
                        tenant,
                        event.scope_channel(),
                        event.conversation,
                        event.message_id,
                        event.thread_root,
                        event.author.id,
                        event.is_edit as i64,
                        event.received_at.timestamp_millis(),
                    ],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(())
        }

        async fn claim_event(&self, tenant: &str, message_key: &str) -> Result<bool> {
            let inserted = self
                .lock()?
                .execute(
                    "INSERT OR IGNORE INTO seen_events (tenant, message_key, at_ms)
                     VALUES (?1, ?2, ?3)",
                    rusqlite::params![tenant, message_key, Utc::now().timestamp_millis()],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(inserted == 1)
        }

        async fn has_author_followup(
            &self,
            tenant: &str,
            channel: &str,
            conversation: &str,
            root: &str,
            author_id: &str,
            since: DateTime<Utc>,
        ) -> Result<bool> {
            let count: i64 = self
                .lock()?
                .query_row(
                    "SELECT COUNT(*) FROM events
                     WHERE tenant = ?1 AND channel = ?2 AND conversation = ?3 AND author_id = ?4
                       AND received_at_ms > ?5
                       AND (thread_root = ?6 OR (is_edit = 1 AND message_id = ?6))",
                    rusqlite::params![
                        tenant,
                        channel,
                        conversation,
                        author_id,
                        since.timestamp_millis(),
                        root
                    ],
                    |row| row.get(0),
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(count > 0)
        }

        async fn get_policy(
            &self,
            tenant: &str,
            channel: &str,
            conversation: &str,
        ) -> Result<Option<ChannelPolicy>> {
            let conn = self.lock()?;
            let json = optional_text(
                &conn,
                "SELECT json FROM policies
                 WHERE tenant = ?1 AND channel = ?2 AND conversation = ?3",
                rusqlite::params![tenant, channel, conversation],
            )?;
            match json {
                None => Ok(None),
                Some(j) => serde_json::from_str(&j)
                    .map(Some)
                    .map_err(|e| AsyncError::Storage(format!("policy decode: {e}"))),
            }
        }

        async fn set_policy(
            &self,
            tenant: &str,
            channel: &str,
            conversation: &str,
            policy: &ChannelPolicy,
        ) -> Result<()> {
            let json = serde_json::to_string(policy)
                .map_err(|e| AsyncError::Storage(format!("policy encode: {e}")))?;
            self.lock()?
                .execute(
                    "INSERT INTO policies (tenant, channel, conversation, json)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (tenant, channel, conversation)
                        DO UPDATE SET json = excluded.json",
                    rusqlite::params![tenant, channel, conversation, json],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(())
        }

        async fn get_charter(&self, tenant: &str) -> Result<Option<Charter>> {
            let conn = self.lock()?;
            let json = optional_text(
                &conn,
                "SELECT json FROM settings WHERE tenant = ?1 AND key = 'charter'",
                rusqlite::params![tenant],
            )?;
            match json {
                None => Ok(None),
                Some(j) => serde_json::from_str(&j)
                    .map(Some)
                    .map_err(|e| AsyncError::Storage(format!("charter decode: {e}"))),
            }
        }

        async fn set_charter(&self, tenant: &str, charter: &Charter) -> Result<()> {
            let json = serde_json::to_string(charter)
                .map_err(|e| AsyncError::Storage(format!("charter encode: {e}")))?;
            self.lock()?
                .execute(
                    "INSERT INTO settings (tenant, key, json) VALUES (?1, 'charter', ?2)
                     ON CONFLICT (tenant, key) DO UPDATE SET json = excluded.json",
                    rusqlite::params![tenant, json],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(())
        }

        async fn save_pending_nudge(&self, tenant: &str, nudge: &PendingNudge) -> Result<()> {
            let mut stored = nudge.clone();
            stored.tenant = tenant.to_string();
            let json = serde_json::to_string(&stored)
                .map_err(|e| AsyncError::Storage(format!("nudge encode: {e}")))?;
            self.lock()?
                .execute(
                    "INSERT INTO pending_nudges (tenant, message_key, json, due_at_ms)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (tenant, message_key) DO UPDATE SET
                        json = excluded.json, due_at_ms = excluded.due_at_ms",
                    rusqlite::params![
                        tenant,
                        stored.message_key,
                        json,
                        stored.due_at.timestamp_millis()
                    ],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(())
        }

        async fn delete_pending_nudge(&self, tenant: &str, message_key: &str) -> Result<()> {
            self.lock()?
                .execute(
                    "DELETE FROM pending_nudges WHERE tenant = ?1 AND message_key = ?2",
                    rusqlite::params![tenant, message_key],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(())
        }

        async fn claim_pending_nudge(&self, tenant: &str, message_key: &str) -> Result<bool> {
            // One statement; its affected-row count is the answer. At most one
            // row can match — `(tenant, message_key)` is the primary key — so
            // the count is 1 for the caller that took the row and 0 for
            // everyone after it.
            //
            // SQLite has a single writer, so a `SELECT` followed by a `DELETE`
            // would pass every test in this file and still race the moment the
            // same code path runs on Postgres with two replicas. Keeping the
            // one-statement shape here is what makes the SQLite tests evidence
            // about the *contract* rather than about SQLite's lock.
            let deleted = self
                .lock()?
                .execute(
                    "DELETE FROM pending_nudges WHERE tenant = ?1 AND message_key = ?2",
                    rusqlite::params![tenant, message_key],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(deleted == 1)
        }

        async fn load_pending_nudges(&self) -> Result<Vec<PendingNudge>> {
            let conn = self.lock()?;
            let mut stmt = conn
                .prepare("SELECT tenant, json FROM pending_nudges ORDER BY due_at_ms ASC")
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            let mut out = Vec::new();
            for row in rows {
                let (tenant, json) = row.map_err(|e| AsyncError::Storage(e.to_string()))?;
                match serde_json::from_str::<PendingNudge>(&json) {
                    Ok(mut nudge) => {
                        // The column, not the blob, is authoritative: a row
                        // written before tenancy has no tenant in its JSON.
                        nudge.tenant = tenant;
                        out.push(nudge);
                    }
                    // A row written by an older schema is dropped, not fatal:
                    // losing one nudge beats refusing to boot.
                    Err(e) => tracing::warn!(error = %e, "skipping undecodable pending nudge"),
                }
            }
            Ok(out)
        }

        async fn record_nudge(
            &self,
            tenant: &str,
            message_key: &str,
            author_id: &str,
        ) -> Result<()> {
            self.lock()?
                .execute(
                    "INSERT INTO nudges (tenant, message_key, author_id, at_ms)
                     VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![
                        tenant,
                        message_key,
                        author_id,
                        Utc::now().timestamp_millis()
                    ],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(())
        }

        async fn record_context_attached(
            &self,
            tenant: &str,
            message_key: &str,
            items: u32,
        ) -> Result<()> {
            self.lock()?
                .execute(
                    "INSERT INTO contexts (tenant, message_key, items, at_ms)
                     VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![tenant, message_key, items, Utc::now().timestamp_millis()],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(())
        }

        async fn counters_since(
            &self,
            tenant: &str,
            since: DateTime<Utc>,
        ) -> Result<DigestCounters> {
            let conn = self.lock()?;
            let ms = since.timestamp_millis();
            let q = |sql: &str| -> Result<i64> {
                conn.query_row(sql, rusqlite::params![tenant, ms], |row| row.get(0))
                    .map_err(|e| AsyncError::Storage(e.to_string()))
            };
            Ok(DigestCounters {
                events_seen: q(
                    "SELECT COUNT(*) FROM events WHERE tenant = ?1 AND received_at_ms > ?2",
                )? as u64,
                nudges_sent: q("SELECT COUNT(*) FROM nudges WHERE tenant = ?1 AND at_ms > ?2")?
                    as u64,
                context_items_attached: q(
                    "SELECT COALESCE(SUM(items), 0) FROM contexts WHERE tenant = ?1 AND at_ms > ?2",
                )? as u64,
            })
        }

        async fn create_tenant(&self, tenant: &Tenant) -> Result<()> {
            validate_slug(&tenant.slug)?;
            self.lock()?
                .execute(
                    "INSERT INTO tenants (id, slug, display_name, created_at_ms)
                     VALUES (?1, ?2, ?3, ?4)",
                    rusqlite::params![
                        tenant.id,
                        tenant.slug,
                        tenant.display_name,
                        tenant.created_at.timestamp_millis(),
                    ],
                )
                .map_err(|e| match e {
                    rusqlite::Error::SqliteFailure(inner, _)
                        if inner.code == rusqlite::ErrorCode::ConstraintViolation =>
                    {
                        AsyncError::Storage(format!(
                            "tenant `{}` (slug `{}`) already exists",
                            tenant.id, tenant.slug
                        ))
                    }
                    other => AsyncError::Storage(other.to_string()),
                })?;
            Ok(())
        }

        async fn get_tenant(&self, id: &str) -> Result<Option<Tenant>> {
            let conn = self.lock()?;
            read_tenant(
                &conn,
                "SELECT id, slug, display_name, created_at_ms FROM tenants WHERE id = ?1",
                id,
            )
        }

        async fn get_tenant_by_slug(&self, slug: &str) -> Result<Option<Tenant>> {
            let conn = self.lock()?;
            read_tenant(
                &conn,
                "SELECT id, slug, display_name, created_at_ms FROM tenants WHERE slug = ?1",
                slug,
            )
        }

        async fn list_tenants_for_user(&self, user_id: &str) -> Result<Vec<Membership>> {
            let conn = self.lock()?;
            let mut stmt = conn
                .prepare(
                    "SELECT tenant, tenant_name, roles FROM memberships
                     WHERE user_id = ?1 ORDER BY tenant ASC",
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map(rusqlite::params![user_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            let mut out = Vec::new();
            for row in rows {
                let (tenant, tenant_name, roles) =
                    row.map_err(|e| AsyncError::Storage(e.to_string()))?;
                let roles = serde_json::from_str(&roles)
                    .map_err(|e| AsyncError::Storage(format!("roles decode: {e}")))?;
                out.push(Membership {
                    tenant,
                    tenant_name,
                    roles,
                });
            }
            Ok(out)
        }

        async fn upsert_membership(&self, user_id: &str, membership: &Membership) -> Result<()> {
            let roles = serde_json::to_string(&membership.roles)
                .map_err(|e| AsyncError::Storage(format!("roles encode: {e}")))?;
            self.lock()?
                .execute(
                    "INSERT INTO memberships (user_id, tenant, tenant_name, roles)
                     VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT (user_id, tenant) DO UPDATE SET
                        tenant_name = excluded.tenant_name, roles = excluded.roles",
                    rusqlite::params![user_id, membership.tenant, membership.tenant_name, roles],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(())
        }

        async fn bind_workspace(&self, binding: &WorkspaceBinding) -> Result<()> {
            let count = self
                .lock()?
                .execute(
                    "INSERT INTO workspace_bindings
                     (channel, workspace, tenant, label, installed_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT (channel, workspace) DO UPDATE SET
                        label = excluded.label,
                        installed_at_ms = excluded.installed_at_ms
                     WHERE workspace_bindings.tenant = excluded.tenant",
                    rusqlite::params![
                        binding.channel,
                        binding.workspace,
                        binding.tenant,
                        binding.label,
                        binding.installed_at.timestamp_millis(),
                    ],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            if count != 1 {
                return Err(AsyncError::Storage(
                    "workspace belongs to another tenant".into(),
                ));
            }
            Ok(())
        }

        async fn workspace_binding(
            &self,
            channel: &str,
            workspace: &str,
        ) -> Result<Option<WorkspaceBinding>> {
            self.lock()?
                .query_row(
                    "SELECT channel, workspace, tenant, label, installed_at_ms
                     FROM workspace_bindings WHERE channel = ?1 AND workspace = ?2",
                    rusqlite::params![channel, workspace],
                    |row| {
                        Ok(WorkspaceBinding {
                            channel: row.get(0)?,
                            workspace: row.get(1)?,
                            tenant: row.get(2)?,
                            label: row.get(3)?,
                            installed_at: millis_to_utc(row.get(4)?),
                        })
                    },
                )
                .map(Some)
                .or_else(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    other => Err(AsyncError::Storage(other.to_string())),
                })
        }
    }

    /// Shared body of [`Storage::get_tenant`] and [`Storage::get_tenant_by_slug`].
    fn read_tenant(conn: &Connection, sql: &str, key: &str) -> Result<Option<Tenant>> {
        conn.query_row(sql, rusqlite::params![key], |row| {
            Ok(Tenant {
                id: row.get(0)?,
                slug: row.get(1)?,
                display_name: row.get(2)?,
                created_at: millis_to_utc(row.get(3)?),
            })
        })
        .map(Some)
        .or_else(|e| match e {
            rusqlite::Error::QueryReturnedNoRows => Ok(None),
            other => Err(AsyncError::Storage(other.to_string())),
        })
    }
}

#[cfg(feature = "sqlite")]
pub use sqlite::SqliteStorage;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::Role;

    fn nudge(tenant: &str, key: &str) -> PendingNudge {
        PendingNudge {
            connection_id: None,
            tenant: tenant.into(),
            message_key: key.into(),
            channel: "slack".into(),
            workspace: "T1".into(),
            conversation: "C1".into(),
            message_id: "1.1".into(),
            author_id: "U1".into(),
            text: "I finished the PR".into(),
            reasons: vec!["no link".into()],
            scheduled_at: DateTime::<Utc>::UNIX_EPOCH,
            due_at: DateTime::<Utc>::UNIX_EPOCH,
        }
    }

    fn charter_of(rule: &str) -> Charter {
        Charter {
            rules: vec![rule.to_string()],
        }
    }

    #[tokio::test]
    async fn claim_event_is_idempotent() {
        let s = MemoryStorage::new();
        assert!(s.claim_event(DEFAULT_TENANT, "slack:C1:1.1").await.unwrap());
        assert!(!s.claim_event(DEFAULT_TENANT, "slack:C1:1.1").await.unwrap());
        assert!(s.claim_event(DEFAULT_TENANT, "slack:C1:2.2").await.unwrap());
    }

    /// The same platform message id in two tenants is two different messages,
    /// so one tenant's dedupe must never swallow another tenant's event.
    #[tokio::test]
    async fn claim_event_is_scoped_to_its_tenant() {
        let s = MemoryStorage::new();
        assert!(s.claim_event("acme", "slack:C1:1.1").await.unwrap());
        assert!(s.claim_event("globex", "slack:C1:1.1").await.unwrap());
    }

    #[tokio::test]
    async fn pending_nudges_roundtrip_with_their_tenant() {
        let s = MemoryStorage::new();
        let acme = nudge("acme", "slack:C1:1.1");
        let globex = nudge("globex", "slack:C1:1.1");
        s.save_pending_nudge("acme", &acme).await.unwrap();
        s.save_pending_nudge("globex", &globex).await.unwrap();

        // Restore is global on purpose — boot has no principal to scope by —
        // and each nudge knows which tenant to fire in.
        let mut restored = s.load_pending_nudges().await.unwrap();
        restored.sort_by(|a, b| a.tenant.cmp(&b.tenant));
        assert_eq!(restored, vec![acme.clone(), globex.clone()]);

        // Deleting one tenant's nudge leaves the other's armed.
        s.delete_pending_nudge("acme", &acme.message_key)
            .await
            .unwrap();
        assert_eq!(s.load_pending_nudges().await.unwrap(), vec![globex]);
    }

    /// **The delivery gate.** Every replica arms a timer for the same nudge, so
    /// exactly one of them may be told it owns the delivery.
    async fn assert_only_one_caller_claims_a_nudge(s: &dyn Storage) {
        let n = nudge(DEFAULT_TENANT, "slack:C1:1.1");
        s.save_pending_nudge(DEFAULT_TENANT, &n).await.unwrap();

        assert!(s
            .claim_pending_nudge(DEFAULT_TENANT, "slack:C1:1.1")
            .await
            .unwrap());
        assert!(
            !s.claim_pending_nudge(DEFAULT_TENANT, "slack:C1:1.1")
                .await
                .unwrap(),
            "a second claimant must lose, even in the same process"
        );

        // The claim consumed the row, so the winner has nothing left to delete
        // and a restart will not re-arm a nudge that has already been sent.
        assert!(s.load_pending_nudges().await.unwrap().is_empty());

        // A nudge that was cancelled — button, `/async off`, follow-up — has no
        // row, so every claimant loses and nobody nudges.
        assert!(!s
            .claim_pending_nudge(DEFAULT_TENANT, "slack:C1:never")
            .await
            .unwrap());
    }

    #[tokio::test]
    async fn memory_lets_only_one_caller_claim_a_nudge() {
        assert_only_one_caller_claims_a_nudge(&MemoryStorage::new()).await;
    }

    /// The same platform message id in two tenants is two different nudges, so
    /// one tenant's claim must not consume another tenant's row.
    #[tokio::test]
    async fn a_nudge_claim_is_scoped_to_its_tenant() {
        let s = MemoryStorage::new();
        s.save_pending_nudge("acme", &nudge("acme", "slack:C1:1.1"))
            .await
            .unwrap();
        s.save_pending_nudge("globex", &nudge("globex", "slack:C1:1.1"))
            .await
            .unwrap();

        assert!(s.claim_pending_nudge("acme", "slack:C1:1.1").await.unwrap());
        assert!(s
            .claim_pending_nudge("globex", "slack:C1:1.1")
            .await
            .unwrap());
    }

    /// **The gate under genuine concurrency.** A multi-threaded runtime and a
    /// barrier, so the claimants are actually parallel rather than merely
    /// interleaved: a `contains_key` followed by a `remove` would hand several
    /// of them `true` here, which is a double nudge in production.
    #[tokio::test(flavor = "multi_thread", worker_threads = 8)]
    async fn concurrent_nudge_claims_elect_exactly_one_winner() {
        const RACERS: usize = 32;

        let s = std::sync::Arc::new(MemoryStorage::new());
        s.save_pending_nudge("acme", &nudge("acme", "slack:C1:1.1"))
            .await
            .unwrap();

        let gate = std::sync::Arc::new(tokio::sync::Barrier::new(RACERS));
        let mut racers = Vec::with_capacity(RACERS);
        for _ in 0..RACERS {
            let s = std::sync::Arc::clone(&s);
            let gate = std::sync::Arc::clone(&gate);
            racers.push(tokio::spawn(async move {
                gate.wait().await;
                s.claim_pending_nudge("acme", "slack:C1:1.1").await
            }));
        }

        let mut winners = 0;
        for racer in racers {
            if racer
                .await
                .expect("no racer should panic")
                .expect("no claim should error")
            {
                winners += 1;
            }
        }
        assert_eq!(winners, 1, "exactly one replica may deliver a nudge");
    }

    #[tokio::test]
    async fn charter_override_roundtrips() {
        let s = MemoryStorage::new();
        assert!(s.get_charter(DEFAULT_TENANT).await.unwrap().is_none());
        let c = charter_of("Always link the ticket.");
        s.set_charter(DEFAULT_TENANT, &c).await.unwrap();
        assert_eq!(s.get_charter(DEFAULT_TENANT).await.unwrap(), Some(c));
    }

    /// **The isolation test.** Two tenants write to the same channel and the
    /// same conversation id; neither may read a single field of the other's.
    /// This is the guarantee that makes open sign-up safe, so it is asserted
    /// against every backend rather than assumed from the schema.
    async fn assert_tenants_cannot_see_each_other(s: &dyn Storage) {
        let acme_policy = ChannelPolicy {
            nudge_delay_secs: 111,
            ..ChannelPolicy::default()
        };
        let globex_policy = ChannelPolicy {
            nudge_delay_secs: 222,
            ..ChannelPolicy::default()
        };
        s.set_policy("acme", "slack", "C1", &acme_policy)
            .await
            .unwrap();
        s.set_policy("globex", "slack", "C1", &globex_policy)
            .await
            .unwrap();
        s.set_charter("acme", &charter_of("Acme: link the ticket."))
            .await
            .unwrap();
        s.set_charter("globex", &charter_of("Globex: state the deadline."))
            .await
            .unwrap();

        // Each tenant reads back its own row, not the one written last.
        assert_eq!(
            s.get_policy("acme", "slack", "C1").await.unwrap(),
            Some(acme_policy)
        );
        assert_eq!(
            s.get_policy("globex", "slack", "C1").await.unwrap(),
            Some(globex_policy)
        );
        assert_eq!(
            s.get_charter("acme").await.unwrap(),
            Some(charter_of("Acme: link the ticket."))
        );
        assert_eq!(
            s.get_charter("globex").await.unwrap(),
            Some(charter_of("Globex: state the deadline."))
        );

        // A tenant nobody wrote for sees nothing at all — a fresh sign-up
        // lands in an empty tenant rather than in someone else's settings.
        assert_eq!(s.get_policy("stranger", "slack", "C1").await.unwrap(), None);
        assert_eq!(s.get_charter("stranger").await.unwrap(), None);

        // Digest counters are per tenant too.
        s.record_context_attached("acme", "slack:C1:1.1", 3)
            .await
            .unwrap();
        s.record_nudge("acme", "slack:C1:1.1", "U1").await.unwrap();
        let since = DateTime::<Utc>::UNIX_EPOCH;
        let acme_counts = s.counters_since("acme", since).await.unwrap();
        assert_eq!(acme_counts.nudges_sent, 1);
        assert_eq!(acme_counts.context_items_attached, 3);
        let globex_counts = s.counters_since("globex", since).await.unwrap();
        assert_eq!(globex_counts.nudges_sent, 0);
        assert_eq!(globex_counts.context_items_attached, 0);
    }

    #[tokio::test]
    async fn memory_keeps_two_tenants_apart() {
        assert_tenants_cannot_see_each_other(&MemoryStorage::new()).await;
    }

    #[tokio::test]
    async fn tenant_records_and_memberships_roundtrip() {
        let s = MemoryStorage::new();
        let acme = Tenant {
            id: "t-acme".into(),
            slug: "acme".into(),
            display_name: "Acme Corp".into(),
            created_at: DateTime::<Utc>::UNIX_EPOCH,
        };
        s.create_tenant(&acme).await.unwrap();
        assert_eq!(s.get_tenant("t-acme").await.unwrap(), Some(acme.clone()));
        assert_eq!(s.get_tenant_by_slug("acme").await.unwrap(), Some(acme));
        assert_eq!(s.get_tenant("t-nope").await.unwrap(), None);

        // A duplicate id or slug is refused rather than silently overwriting.
        assert!(s
            .create_tenant(&Tenant {
                id: "t-acme".into(),
                slug: "other".into(),
                display_name: "Impostor".into(),
                created_at: DateTime::<Utc>::UNIX_EPOCH,
            })
            .await
            .is_err());
        assert!(s
            .create_tenant(&Tenant {
                id: "t-other".into(),
                slug: "acme".into(),
                display_name: "Impostor".into(),
                created_at: DateTime::<Utc>::UNIX_EPOCH,
            })
            .await
            .is_err());

        // A slug that would be ambiguous in a URL never reaches the database.
        assert!(s
            .create_tenant(&Tenant {
                id: "t-bad".into(),
                slug: "Not A Slug".into(),
                display_name: "Bad".into(),
                created_at: DateTime::<Utc>::UNIX_EPOCH,
            })
            .await
            .is_err());

        assert!(s.list_tenants_for_user("u1").await.unwrap().is_empty());
        s.upsert_membership("u1", &Membership::new("t-acme", vec![Role::Viewer]))
            .await
            .unwrap();
        s.upsert_membership("u1", &Membership::new("t-acme", vec![Role::Operator]))
            .await
            .unwrap();
        let held = s.list_tenants_for_user("u1").await.unwrap();
        assert_eq!(held.len(), 1, "upsert must replace, not duplicate");
        assert_eq!(held[0].roles, vec![Role::Operator]);
        assert!(s.list_tenants_for_user("u2").await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn an_unbound_workspace_has_no_binding() {
        let s = MemoryStorage::new();
        assert!(s.workspace_binding("slack", "T1").await.unwrap().is_none());

        let binding = WorkspaceBinding {
            channel: "slack".into(),
            workspace: "T1".into(),
            tenant: "t-acme".into(),
            label: "Acme".into(),
            installed_at: DateTime::<Utc>::UNIX_EPOCH,
        };
        s.bind_workspace(&binding).await.unwrap();
        assert_eq!(
            s.workspace_binding("slack", "T1").await.unwrap(),
            Some(binding)
        );
        // Bindings are per channel: the same id on another platform is not it.
        assert!(s
            .workspace_binding("discord", "T1")
            .await
            .unwrap()
            .is_none());
    }

    // ── SQLite-specific ───────────────────────────────────────────────────

    #[cfg(feature = "sqlite")]
    mod sqlite_tests {
        use super::*;

        /// A unique scratch path, so parallel tests never share a file.
        struct TempDb(std::path::PathBuf);

        impl TempDb {
            fn new(label: &str) -> Self {
                let mut path = std::env::temp_dir();
                path.push(format!(
                    "ever-async-{label}-{}.db",
                    uuid::Uuid::new_v4().simple()
                ));
                Self(path)
            }

            fn path(&self) -> String {
                self.0.to_string_lossy().into_owned()
            }
        }

        impl Drop for TempDb {
            fn drop(&mut self) {
                // Best effort: a leftover file in the temp dir is harmless, and
                // panicking in a destructor would mask the real failure.
                let _ = std::fs::remove_file(&self.0);
                for suffix in ["-wal", "-shm"] {
                    let mut side = self.0.clone();
                    side.as_mut_os_string().push(suffix);
                    let _ = std::fs::remove_file(&side);
                }
            }
        }

        #[tokio::test]
        async fn sqlite_keeps_two_tenants_apart() {
            let db = TempDb::new("isolation");
            let s = SqliteStorage::open(&db.path()).unwrap();
            assert_tenants_cannot_see_each_other(&s).await;
        }

        #[tokio::test]
        async fn sqlite_pending_nudges_roundtrip_with_their_tenant() {
            let db = TempDb::new("nudges");
            let s = SqliteStorage::open(&db.path()).unwrap();
            let acme = nudge("acme", "slack:C1:1.1");
            let globex = nudge("globex", "slack:C1:1.1");
            s.save_pending_nudge("acme", &acme).await.unwrap();
            s.save_pending_nudge("globex", &globex).await.unwrap();

            let mut restored = s.load_pending_nudges().await.unwrap();
            restored.sort_by(|a, b| a.tenant.cmp(&b.tenant));
            assert_eq!(restored, vec![acme.clone(), globex.clone()]);

            s.delete_pending_nudge("acme", &acme.message_key)
                .await
                .unwrap();
            assert_eq!(s.load_pending_nudges().await.unwrap(), vec![globex]);
        }

        /// The same delivery gate, asserted against real SQL rather than a
        /// `HashMap`, so the file backend cannot drift from the contract.
        #[tokio::test]
        async fn sqlite_lets_only_one_caller_claim_a_nudge() {
            let db = TempDb::new("nudge-claim");
            let s = SqliteStorage::open(&db.path()).unwrap();
            assert_only_one_caller_claims_a_nudge(&s).await;
        }

        #[tokio::test]
        async fn sqlite_tenant_tables_roundtrip() {
            let db = TempDb::new("tenants");
            let s = SqliteStorage::open(&db.path()).unwrap();
            let acme = Tenant {
                id: "t-acme".into(),
                slug: "acme".into(),
                display_name: "Acme Corp".into(),
                created_at: DateTime::<Utc>::UNIX_EPOCH,
            };
            s.create_tenant(&acme).await.unwrap();
            assert_eq!(s.get_tenant("t-acme").await.unwrap(), Some(acme.clone()));
            assert_eq!(s.get_tenant_by_slug("acme").await.unwrap(), Some(acme));
            assert!(s
                .create_tenant(&Tenant {
                    id: "t-acme".into(),
                    slug: "acme2".into(),
                    display_name: "Dup".into(),
                    created_at: DateTime::<Utc>::UNIX_EPOCH,
                })
                .await
                .is_err());

            s.upsert_membership("u1", &Membership::new("t-acme", vec![Role::Viewer]))
                .await
                .unwrap();
            s.upsert_membership("u1", &Membership::new("t-acme", vec![Role::Board]))
                .await
                .unwrap();
            let held = s.list_tenants_for_user("u1").await.unwrap();
            assert_eq!(held.len(), 1);
            assert_eq!(held[0].roles, vec![Role::Board]);

            let binding = WorkspaceBinding {
                channel: "slack".into(),
                workspace: "T1".into(),
                tenant: "t-acme".into(),
                label: "Acme".into(),
                installed_at: DateTime::<Utc>::UNIX_EPOCH,
            };
            s.bind_workspace(&binding).await.unwrap();
            assert_eq!(
                s.workspace_binding("slack", "T1").await.unwrap(),
                Some(binding)
            );
            assert!(s.workspace_binding("slack", "T2").await.unwrap().is_none());
        }

        /// The pre-tenancy schema, byte for byte as shipped before this change.
        const LEGACY_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS events (
                channel TEXT NOT NULL,
                conversation TEXT NOT NULL,
                message_id TEXT NOT NULL,
                thread_root TEXT,
                author_id TEXT NOT NULL,
                is_edit INTEGER NOT NULL DEFAULT 0,
                received_at_ms INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS idx_events_thread
                ON events (channel, conversation, author_id, received_at_ms);
            CREATE TABLE IF NOT EXISTS seen_events (
                message_key TEXT PRIMARY KEY,
                at_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS policies (
                channel TEXT NOT NULL,
                conversation TEXT NOT NULL,
                json TEXT NOT NULL,
                PRIMARY KEY (channel, conversation)
            );
            CREATE TABLE IF NOT EXISTS settings (
                key TEXT PRIMARY KEY,
                json TEXT NOT NULL
            );
            CREATE TABLE IF NOT EXISTS pending_nudges (
                message_key TEXT PRIMARY KEY,
                json TEXT NOT NULL,
                due_at_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS nudges (
                message_key TEXT NOT NULL,
                author_id TEXT NOT NULL,
                at_ms INTEGER NOT NULL
            );
            CREATE TABLE IF NOT EXISTS contexts (
                message_key TEXT NOT NULL,
                items INTEGER NOT NULL,
                at_ms INTEGER NOT NULL
            );";

        /// An existing self-hosted database must survive the upgrade with its
        /// data intact and land, in one piece, in the default tenant.
        #[tokio::test]
        async fn sqlite_migrates_an_old_schema_file_in_place() {
            let db = TempDb::new("migration");

            // ── Write a database in the pre-tenancy shape ────────────────
            {
                let conn = rusqlite::Connection::open(db.path()).unwrap();
                conn.execute_batch(LEGACY_SCHEMA).unwrap();
                conn.execute(
                    "INSERT INTO settings (key, json) VALUES ('charter', ?1)",
                    rusqlite::params![serde_json::to_string(&charter_of("Old rule.")).unwrap()],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO policies (channel, conversation, json) VALUES ('slack', 'C1', ?1)",
                    rusqlite::params![serde_json::to_string(&ChannelPolicy {
                        nudge_delay_secs: 99,
                        ..ChannelPolicy::default()
                    })
                    .unwrap()],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO seen_events (message_key, at_ms) VALUES ('slack:C1:1.1', 1)",
                    [],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO nudges (message_key, author_id, at_ms) VALUES ('slack:C1:1.1', 'U1', 1)",
                    [],
                )
                .unwrap();
                conn.execute(
                    "INSERT INTO contexts (message_key, items, at_ms) VALUES ('slack:C1:1.1', 2, 1)",
                    [],
                )
                .unwrap();
                // A nudge blob with no `tenant` key, exactly as an older build
                // would have serialized it.
                let legacy_json = serde_json::json!({
                    "message_key": "slack:C1:1.1",
                    "channel": "slack",
                    "workspace": "T1",
                    "conversation": "C1",
                    "message_id": "1.1",
                    "author_id": "U1",
                    "text": "I finished the PR",
                    "reasons": ["no link"],
                    "scheduled_at": "1970-01-01T00:00:00Z",
                    "due_at": "1970-01-01T00:00:00Z",
                })
                .to_string();
                conn.execute(
                    "INSERT INTO pending_nudges (message_key, json, due_at_ms)
                     VALUES ('slack:C1:1.1', ?1, 0)",
                    rusqlite::params![legacy_json],
                )
                .unwrap();
            }

            // ── Open it with the current code ────────────────────────────
            let s = SqliteStorage::open(&db.path()).unwrap();

            // Everything the self-hosted install had is still there, in the
            // implicit single tenant it has always effectively been in.
            assert_eq!(
                s.get_charter(DEFAULT_TENANT).await.unwrap(),
                Some(charter_of("Old rule."))
            );
            assert_eq!(
                s.get_policy(DEFAULT_TENANT, "slack", "C1")
                    .await
                    .unwrap()
                    .map(|p| p.nudge_delay_secs),
                Some(99)
            );
            // The claim survived, so a redelivery of an old message is still
            // recognised as a duplicate rather than nudging twice.
            assert!(!s.claim_event(DEFAULT_TENANT, "slack:C1:1.1").await.unwrap());
            let counters = s
                .counters_since(DEFAULT_TENANT, DateTime::<Utc>::UNIX_EPOCH)
                .await
                .unwrap();
            assert_eq!(counters.nudges_sent, 1);
            assert_eq!(counters.context_items_attached, 2);

            let restored = s.load_pending_nudges().await.unwrap();
            assert_eq!(restored.len(), 1);
            assert_eq!(restored[0].tenant, DEFAULT_TENANT);
            assert_eq!(restored[0].message_key, "slack:C1:1.1");

            // And the file is now genuinely multi-tenant: a second tenant can
            // hold its own charter alongside the migrated one.
            s.set_charter("acme", &charter_of("Acme rule."))
                .await
                .unwrap();
            assert_eq!(
                s.get_charter(DEFAULT_TENANT).await.unwrap(),
                Some(charter_of("Old rule."))
            );
            assert_eq!(
                s.get_charter("acme").await.unwrap(),
                Some(charter_of("Acme rule."))
            );

            // Re-opening an already-migrated file is a no-op, not a second
            // rebuild that would drop the rows.
            drop(s);
            let s = SqliteStorage::open(&db.path()).unwrap();
            assert_eq!(
                s.get_charter(DEFAULT_TENANT).await.unwrap(),
                Some(charter_of("Old rule."))
            );
            assert_eq!(
                s.get_charter("acme").await.unwrap(),
                Some(charter_of("Acme rule."))
            );
        }
    }
}
