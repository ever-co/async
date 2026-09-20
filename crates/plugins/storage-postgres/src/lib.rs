//! # ever-async-storage-postgres
//!
//! A Postgres implementation of [`Storage`], for SaaS mode and for any
//! self-hosted install that wants more than one replica.
//!
//! ```toml
//! [storage]
//! driver  = "postgres"
//! url_env = "EVERASYNC_DATABASE_URL"   # the URL lives in the environment
//! ```
//!
//! ## Why this backend exists
//!
//! SQLite stays the default, and for one company its single writer is a feature:
//! webhook de-duplication and `/async off` are trivially consistent. It cannot,
//! however, back two replicas — each would hold its own file, and each would
//! think it was the first to see a retried Slack event, so the same person would
//! be nudged twice. Postgres is what makes the deployment horizontal.
//!
//! That difference shapes the code. **This backend genuinely runs concurrently**,
//! so anything that reads state and then acts on it is a race. There are two
//! gates, and both are one statement whose row count *is* the answer, never a
//! `SELECT` followed by a write:
//!
//! - [`PostgresStorage::claim_event`] — `INSERT … ON CONFLICT DO NOTHING` at
//!   ingress, so a retried webhook produces one nudge, not one per replica.
//! - [`PostgresStorage::claim_pending_nudge`] — `DELETE … RETURNING` at
//!   delivery, so the per-process nudge timers may all fire and exactly one of
//!   them sends. This is what makes the in-process scheduler safe above one
//!   replica, including the boot-time restore, where every replica arms a timer
//!   for every pending nudge.
//!
//! Schema creation takes an advisory lock for the same reason: replicas boot
//! together.
//!
//! ## Isolation
//!
//! Every scoped method takes `tenant` first and every scoped statement filters
//! on it — see [`sql`] and the tests there. Callers derive that argument from an
//! authenticated principal or a workspace binding; nothing in this crate reads a
//! tenant from anything a client could send.
//!
//! ## Single tenant is not a special case
//!
//! A self-hosted install pointed at Postgres runs the same statements with
//! `tenant = "default"`. There is no branch anywhere in this file for it.
//!
//! ## Testing against a real Postgres
//!
//! The unit tests below need no database. The ones that matter — isolation
//! between two tenants, and [`PostgresStorage::claim_event`] under genuine
//! parallelism — do, so they live in `tests/live_postgres.rs` and are
//! `#[ignore]`d: CI never needs a server, and nobody has to remember a flag to
//! keep it that way. Run them against a throwaway one:
//!
//! ```sh
//! docker run -d --name everasync-pg-test \
//!     -e POSTGRES_PASSWORD=postgres -e POSTGRES_DB=everasync_test \
//!     -p 45432:5432 postgres:17-alpine
//! until docker exec everasync-pg-test pg_isready -U postgres -d everasync_test; do :; done
//!
//! export EVERASYNC_TEST_PG_URL=postgresql://postgres:postgres@127.0.0.1:45432/everasync_test
//! cargo test -p ever-async-storage-postgres -- --ignored
//! cargo test -p ever-async-storage-orm     -- --ignored   # same server, both suites
//!
//! docker rm -f everasync-pg-test
//! ```
//!
//! With `EVERASYNC_TEST_PG_URL` unset each test explains the skip and passes.
//! The second command is worth running with the first: `ever-async-storage-orm`
//! carries a parity suite that points **both** backends at that one database and
//! asserts they agree, which is what justifies keeping this crate and the ORM
//! one alive at the same time.
//!
//! ## TLS
//!
//! Connections are made without TLS, which suits the intended topology: an
//! in-cluster Postgres reached over a private network, or a local socket. For a
//! managed database across an untrusted network, terminate TLS in front of it
//! (a sidecar or a pooler such as PgBouncer); wiring `rustls` directly into the
//! driver would need a further dependency and is deliberately not done here.

mod map;
mod sql;

use std::time::Duration;

use chrono::{DateTime, Utc};
use deadpool_postgres::{Manager, ManagerConfig, Object, Pool, RecyclingMethod};
use ever_async_core::connections::{
    decode_discord_identify_deadline, discord_identify_permit, DISCORD_IDENTIFY_TENANT,
};
use ever_async_core::connections::{decode_lease, lease_json, lease_key, validate_lease};
use ever_async_core::storage::{decode_nudge_action, encode_nudge_action, nudge_action_key};
use ever_async_core::{
    async_trait, section_int, section_secret, AsyncError, ChannelPolicy, Charter, DigestCounters,
    InboundEvent, Membership, PendingNudge, PluginSection, Result, Storage, Tenant,
    WorkspaceBinding,
};
use ever_async_core::{
    connections::{
        connection_key, decode_connection, encode_connection, validate_connection_write,
    },
    TenantConnection,
};
use tokio_postgres::error::SqlState;
use tokio_postgres::types::ToSql;
use tokio_postgres::NoTls;

fn connection_storage_error(_: tokio_postgres::Error) -> AsyncError {
    AsyncError::Storage("connection storage operation failed".into())
}

/// Pooled connections when the config does not say otherwise.
const DEFAULT_POOL_SIZE: usize = 16;

/// How long a caller waits for a connection before giving up. Without this a
/// pool exhausted by a stalled query would hang every request forever instead
/// of failing one of them.
const POOL_WAIT_TIMEOUT: Duration = Duration::from_secs(30);

/// Postgres-backed [`Storage`], over a `deadpool` connection pool.
///
/// Cheap to clone in the sense that matters: the pool is shared, so a single
/// instance serves the whole process.
pub struct PostgresStorage {
    pool: Pool,
}

/// Deliberately opaque.
///
/// The pool holds the `tokio_postgres::Config` it was built from, and that
/// carries the password. Deriving `Debug` would put a credential one
/// `{:?}` — one stray `dbg!`, one error context — away from a log line.
impl std::fmt::Debug for PostgresStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PostgresStorage")
    }
}

impl PostgresStorage {
    /// Connect to `url`, create the schema if it is not there, and return a
    /// ready backend.
    ///
    /// `url` is a libpq-style connection string
    /// (`postgresql://user:password@host:5432/everasync`). **It is a secret** —
    /// it usually carries a password — so it is never logged, and it never
    /// appears in an error returned from here.
    pub async fn connect(url: &str) -> Result<Self> {
        Self::connect_with_pool_size(url, DEFAULT_POOL_SIZE).await
    }

    /// [`PostgresStorage::connect`] with an explicit pool size.
    pub async fn connect_with_pool_size(url: &str, pool_size: usize) -> Result<Self> {
        let pg_config: tokio_postgres::Config = url
            .parse()
            // The parse error names the offending syntax, not the value; the
            // URL itself is deliberately kept out of the message.
            .map_err(|e| AsyncError::Storage(format!("invalid postgres connection string: {e}")))?;
        let dbname = pg_config.get_dbname().unwrap_or_default().to_string();

        let manager = Manager::from_config(
            pg_config,
            NoTls,
            ManagerConfig {
                recycling_method: RecyclingMethod::Fast,
            },
        );
        let pool = Pool::builder(manager)
            .max_size(pool_size.max(1))
            .wait_timeout(Some(POOL_WAIT_TIMEOUT))
            .runtime(deadpool_postgres::Runtime::Tokio1)
            .build()
            .map_err(|e| AsyncError::Storage(format!("build postgres pool: {e}")))?;

        let storage = Self { pool };
        storage.ensure_schema().await?;
        tracing::info!(
            database = %dbname,
            pool_size = pool_size,
            "postgres storage ready"
        );
        Ok(storage)
    }

    /// Build from a `[storage]` section: `url_env` names the environment
    /// variable holding the connection string, and the string itself never
    /// appears in the config file.
    ///
    /// Optional `pool_size` overrides the default of 16.
    pub async fn from_config(section: &PluginSection) -> Result<Self> {
        let url = section_secret(section, "url")?;
        let pool_size = section_int(section, "pool_size")
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(DEFAULT_POOL_SIZE);
        Self::connect_with_pool_size(&url, pool_size).await
    }

    /// Adopt an already-built pool — for embedding, and for tests that want to
    /// control the pool themselves. The schema is still created if missing.
    pub async fn from_pool(pool: Pool) -> Result<Self> {
        let storage = Self { pool };
        storage.ensure_schema().await?;
        Ok(storage)
    }

    /// The underlying pool, for callers that need a connection of their own.
    pub fn pool(&self) -> &Pool {
        &self.pool
    }

    async fn client(&self) -> Result<Object> {
        self.pool
            .get()
            .await
            .map_err(|e| AsyncError::Storage(format!("postgres pool: {e}")))
    }

    /// Create every table and index, idempotently.
    ///
    /// Held under a transaction-scoped advisory lock because several replicas
    /// boot at the same moment and concurrent `CREATE TABLE IF NOT EXISTS`
    /// statements can collide in the system catalogs. Transaction-scoped so the
    /// lock is released even if a replica dies mid-way.
    async fn ensure_schema(&self) -> Result<()> {
        let mut client = self.client().await?;
        let tx = client
            .transaction()
            .await
            .map_err(|e| AsyncError::Storage(format!("begin schema transaction: {e}")))?;
        tx.execute(sql::TAKE_SCHEMA_LOCK, &[&sql::SCHEMA_LOCK_KEY])
            .await
            .map_err(|e| AsyncError::Storage(format!("take schema lock: {e}")))?;
        for stmt in sql::SCHEMA {
            tx.batch_execute(stmt)
                .await
                .map_err(|e| AsyncError::Storage(format!("create schema: {e}")))?;
        }
        tx.commit()
            .await
            .map_err(|e| AsyncError::Storage(format!("commit schema: {e}")))?;
        Ok(())
    }

    /// Run a statement, reporting how many rows it changed.
    async fn execute(&self, what: &str, stmt: &str, params: &[&(dyn ToSql + Sync)]) -> Result<u64> {
        self.client()
            .await?
            .execute(stmt, params)
            .await
            .map_err(|e| AsyncError::Storage(format!("{what}: {e}")))
    }

    /// Read a single `TEXT` column, mapping "no rows" to `None`.
    async fn optional_text(
        &self,
        what: &str,
        stmt: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<Option<String>> {
        let row = self
            .client()
            .await?
            .query_opt(stmt, params)
            .await
            .map_err(|e| AsyncError::Storage(format!("{what}: {e}")))?;
        match row {
            None => Ok(None),
            Some(row) => row
                .try_get::<_, String>(0)
                .map(Some)
                .map_err(|e| AsyncError::Storage(format!("{what}: {e}"))),
        }
    }

    /// Read a single `BIGINT` aggregate.
    async fn scalar_i64(
        &self,
        what: &str,
        stmt: &str,
        params: &[&(dyn ToSql + Sync)],
    ) -> Result<i64> {
        let row = self
            .client()
            .await?
            .query_one(stmt, params)
            .await
            .map_err(|e| AsyncError::Storage(format!("{what}: {e}")))?;
        row.try_get(0)
            .map_err(|e| AsyncError::Storage(format!("{what}: {e}")))
    }

    /// Shared body of [`Storage::get_tenant`] and [`Storage::get_tenant_by_slug`].
    async fn read_tenant(&self, what: &str, stmt: &str, key: &str) -> Result<Option<Tenant>> {
        let row = self
            .client()
            .await?
            .query_opt(stmt, &[&key])
            .await
            .map_err(|e| AsyncError::Storage(format!("{what}: {e}")))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let decode = |e: tokio_postgres::Error| AsyncError::Storage(format!("{what}: {e}"));
        Ok(Some(map::tenant_from_parts(
            row.try_get(0).map_err(decode)?,
            row.try_get(1).map_err(decode)?,
            row.try_get(2).map_err(decode)?,
            row.try_get(3).map_err(decode)?,
        )))
    }
}

#[async_trait]
impl Storage for PostgresStorage {
    async fn save_nudge_action(
        &self,
        tenant: &str,
        action: &ever_async_core::StoredNudgeAction,
    ) -> Result<()> {
        let json = encode_nudge_action(tenant, action)?;
        let key = nudge_action_key(&action.id)?;
        self.client()
            .await?
            .execute(
                "INSERT INTO settings (tenant,key,json) VALUES ($1,$2,$3)",
                &[&tenant, &key, &json],
            )
            .await
            .map_err(connection_storage_error)?;
        Ok(())
    }
    async fn get_nudge_action(
        &self,
        tenant: &str,
        id: &str,
    ) -> Result<Option<ever_async_core::StoredNudgeAction>> {
        let key = nudge_action_key(id)?;
        self.client()
            .await?
            .query_opt(sql::SELECT_SETTING, &[&tenant, &key])
            .await
            .map_err(connection_storage_error)?
            .map(|row| decode_nudge_action(tenant, id, row.get(0)))
            .transpose()
    }
    async fn claim_discord_identify(&self, application_id: &str, now: i64) -> Result<bool> {
        let (key, next) = discord_identify_permit(application_id, now)?;
        let client = self.client().await?;
        let old = client
            .query_opt(sql::SELECT_SETTING, &[&DISCORD_IDENTIFY_TENANT, &key])
            .await
            .map_err(connection_storage_error)?;
        let json = next.to_string();
        // Compare-and-set also coordinates with ORM instances using this DB.
        // A denied or raced claim never rewrites the deadline.
        let affected = if let Some(row) = old {
            let previous: String = row.get(0);
            if decode_discord_identify_deadline(&previous)? > now {
                return Ok(false);
            }
            client
                .execute(
                    "UPDATE settings SET json=$3 WHERE tenant=$1 AND key=$2 AND json=$4",
                    &[&DISCORD_IDENTIFY_TENANT, &key, &json, &previous],
                )
                .await
                .map_err(connection_storage_error)?
        } else {
            client.execute(
                "INSERT INTO settings (tenant,key,json) VALUES ($1,$2,$3) ON CONFLICT (tenant,key) DO NOTHING",
                &[&DISCORD_IDENTIFY_TENANT, &key, &json],
            ).await.map_err(connection_storage_error)?
        };
        Ok(affected == 1)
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
        let mut client = self.client().await?;
        let tx = client
            .transaction()
            .await
            .map_err(connection_storage_error)?;
        let record_key = connection_key(id);
        tx.query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
            &[&record_key],
        )
        .await
        .map_err(connection_storage_error)?;
        let record = tx
            .query_opt(
                "SELECT json FROM settings WHERE tenant=$1 AND key=$2 FOR UPDATE",
                &[&tenant, &record_key],
            )
            .await
            .map_err(connection_storage_error)?;
        if !record
            .map(|r| decode_connection(tenant, r.get(0)).map(|c| c.enabled))
            .transpose()?
            .unwrap_or(false)
        {
            return Ok(false);
        }
        let key = lease_key(id);
        let old = tx
            .query_opt(sql::SELECT_SETTING, &[&tenant, &key])
            .await
            .map_err(connection_storage_error)?;
        if old
            .map(|r| decode_lease(r.get(0)))
            .transpose()?
            .is_some_and(|lease| !lease.permits(holder, now))
        {
            return Ok(false);
        }
        tx.execute(
            sql::UPSERT_SETTING,
            &[&tenant, &key, &lease_json(holder, expires_at)?],
        )
        .await
        .map_err(connection_storage_error)?;
        tx.commit().await.map_err(connection_storage_error)?;
        Ok(true)
    }
    async fn release_connection_lease(&self, tenant: &str, id: &str, holder: &str) -> Result<()> {
        let mut client = self.client().await?;
        let tx = client
            .transaction()
            .await
            .map_err(connection_storage_error)?;
        tx.query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
            &[&connection_key(id)],
        )
        .await
        .map_err(connection_storage_error)?;
        let key = lease_key(id);
        let old: Option<String> = tx
            .query_opt(sql::SELECT_SETTING, &[&tenant, &key])
            .await
            .map_err(connection_storage_error)?
            .map(|r| r.get(0));
        if let Some(old) = old {
            if decode_lease(&old)?.holder == holder {
                tx.execute(
                    "UPDATE settings SET json=$3 WHERE tenant=$1 AND key=$2 AND json=$4",
                    &[&tenant, &key, &lease_json(holder, 0)?, &old],
                )
                .await
                .map_err(connection_storage_error)?;
            }
        }
        tx.commit().await.map_err(connection_storage_error)?;
        Ok(())
    }
    async fn create_owned_tenant(&self, tenant: &Tenant, user_id: &str) -> Result<Membership> {
        ever_async_core::validate_slug(&tenant.slug)?;
        let membership = Membership {
            tenant: tenant.id.clone(),
            tenant_name: tenant.display_name.clone(),
            roles: vec![ever_async_core::Role::Board],
        };
        let roles = map::encode_json("roles", &membership.roles)?;
        let mut client = self.client().await?;
        let tx = client
            .transaction()
            .await
            .map_err(connection_storage_error)?;
        tx.execute(
            sql::INSERT_TENANT,
            &[
                &tenant.id,
                &tenant.slug,
                &tenant.display_name,
                &tenant.created_at.timestamp_millis(),
            ],
        )
        .await
        .map_err(connection_storage_error)?;
        tx.execute(
            sql::UPSERT_MEMBERSHIP,
            &[&user_id, &tenant.id, &tenant.display_name, &roles],
        )
        .await
        .map_err(connection_storage_error)?;
        tx.commit().await.map_err(connection_storage_error)?;
        Ok(membership)
    }
    async fn get_connection(&self, tenant: &str, id: &str) -> Result<Option<TenantConnection>> {
        let row = self
            .client()
            .await?
            .query_opt(sql::SELECT_SETTING, &[&tenant, &connection_key(id)])
            .await
            .map_err(connection_storage_error)?;
        row.map(|r| decode_connection(tenant, r.get(0))).transpose()
    }
    async fn list_connections(&self, tenant: &str) -> Result<Vec<TenantConnection>> {
        self.client().await?.query("SELECT json FROM settings WHERE tenant=$1 AND key LIKE 'connection:%' ORDER BY key",&[&tenant]).await.map_err(connection_storage_error)?
            .iter().map(|row| decode_connection(tenant,row.get(0))).collect()
    }
    async fn load_connections(&self) -> Result<Vec<TenantConnection>> {
        self.client().await?.query("SELECT tenant,json FROM settings WHERE key LIKE 'connection:%' ORDER BY tenant,key",&[]).await.map_err(connection_storage_error)?
            .iter().map(|row| decode_connection(row.get(0),row.get(1))).collect()
    }
    async fn find_connection(&self, id: &str) -> Result<Option<TenantConnection>> {
        let rows = self
            .client()
            .await?
            .query(
                "SELECT tenant,json FROM settings WHERE key=$1 LIMIT 2",
                &[&connection_key(id)],
            )
            .await
            .map_err(connection_storage_error)?;
        if rows.len() > 1 {
            return Err(AsyncError::Storage("ambiguous connection identity".into()));
        }
        rows.first()
            .map(|r| decode_connection(r.get(0), r.get(1)))
            .transpose()
    }
    async fn save_connection(
        &self,
        tenant: &str,
        record: &TenantConnection,
        expected: Option<u64>,
        binding: Option<&WorkspaceBinding>,
    ) -> Result<bool> {
        validate_connection_write(tenant, record, expected, binding)?;
        let key = connection_key(&record.id);
        let json = encode_connection(record)?;
        let mut client = self.client().await?;
        let tx = client
            .transaction()
            .await
            .map_err(connection_storage_error)?;
        // Serialize both absent-row creates and updates for this opaque identity.
        tx.query_one(
            "SELECT pg_advisory_xact_lock(hashtextextended($1,0))",
            &[&key],
        )
        .await
        .map_err(connection_storage_error)?;
        let old: Option<String> = tx
            .query_opt(sql::SELECT_SETTING, &[&tenant, &key])
            .await
            .map_err(connection_storage_error)?
            .map(|r| r.get(0));
        if old
            .as_deref()
            .map(|j| decode_connection(tenant, j).map(|c| c.revision))
            .transpose()?
            != expected
        {
            return Ok(false);
        }
        if tx
            .query_opt(
                "SELECT 1 FROM settings WHERE key=$1 AND tenant<>$2 LIMIT 1",
                &[&key, &tenant],
            )
            .await
            .map_err(connection_storage_error)?
            .is_some()
        {
            return Ok(false);
        }
        let affected = if let Some(old) = old {
            tx.execute(
                "UPDATE settings SET json=$3 WHERE tenant=$1 AND key=$2 AND json=$4",
                &[&tenant, &key, &json, &old],
            )
            .await
            .map_err(connection_storage_error)?
        } else {
            tx.execute("INSERT INTO settings (tenant,key,json) VALUES ($1,$2,$3) ON CONFLICT(tenant,key) DO NOTHING",&[&tenant,&key,&json]).await.map_err(connection_storage_error)?
        };
        if affected != 1 {
            return Ok(false);
        }
        if let Some(b) = binding {
            let count = tx
                .execute(
                    sql::UPSERT_BINDING,
                    &[
                        &b.channel,
                        &b.workspace,
                        &b.tenant,
                        &b.label,
                        &b.installed_at.timestamp_millis(),
                    ],
                )
                .await
                .map_err(connection_storage_error)?;
            if count != 1 {
                return Ok(false);
            }
        }
        tx.commit().await.map_err(connection_storage_error)?;
        Ok(true)
    }
    async fn record_event(&self, tenant: &str, event: &InboundEvent) -> Result<()> {
        // The `tenant` argument wins over `event.tenant`: the caller resolved it
        // from a binding or a principal, the event carries whatever a webhook
        // produced.
        self.execute(
            "record event",
            sql::INSERT_EVENT,
            &[
                &tenant,
                &event.scope_channel(),
                &event.conversation,
                &event.message_id,
                &event.thread_root,
                &event.author.id,
                &event.is_edit,
                &event.received_at.timestamp_millis(),
            ],
        )
        .await?;
        Ok(())
    }

    /// The idempotency gate, decided by the database.
    ///
    /// `ON CONFLICT DO NOTHING` inserts or does not, atomically, so exactly one
    /// caller anywhere in the fleet gets `true` for a given key — which is the
    /// whole reason this backend can run with several replicas. A `SELECT`
    /// followed by an `INSERT` would let two replicas handling the same Slack
    /// retry both conclude "unseen" and nudge the author twice.
    async fn claim_event(&self, tenant: &str, message_key: &str) -> Result<bool> {
        let inserted = self
            .execute(
                "claim event",
                sql::CLAIM_EVENT,
                &[&tenant, &message_key, &Utc::now().timestamp_millis()],
            )
            .await?;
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
        let row = self
            .client()
            .await?
            .query_one(
                sql::HAS_AUTHOR_FOLLOWUP,
                &[
                    &tenant,
                    &channel,
                    &conversation,
                    &author_id,
                    &since.timestamp_millis(),
                    &root,
                ],
            )
            .await
            .map_err(|e| AsyncError::Storage(format!("author follow-up: {e}")))?;
        row.try_get(0)
            .map_err(|e| AsyncError::Storage(format!("author follow-up: {e}")))
    }

    async fn get_policy(
        &self,
        tenant: &str,
        channel: &str,
        conversation: &str,
    ) -> Result<Option<ChannelPolicy>> {
        let json = self
            .optional_text(
                "get policy",
                sql::SELECT_POLICY,
                &[&tenant, &channel, &conversation],
            )
            .await?;
        json.map(|j| map::decode_json("policy", &j)).transpose()
    }

    async fn set_policy(
        &self,
        tenant: &str,
        channel: &str,
        conversation: &str,
        policy: &ChannelPolicy,
    ) -> Result<()> {
        let json = map::encode_json("policy", policy)?;
        self.execute(
            "set policy",
            sql::UPSERT_POLICY,
            &[&tenant, &channel, &conversation, &json],
        )
        .await?;
        Ok(())
    }

    async fn get_charter(&self, tenant: &str) -> Result<Option<Charter>> {
        let json = self
            .optional_text(
                "get charter",
                sql::SELECT_SETTING,
                &[&tenant, &sql::CHARTER_KEY],
            )
            .await?;
        json.map(|j| map::decode_json("charter", &j)).transpose()
    }

    async fn set_charter(&self, tenant: &str, charter: &Charter) -> Result<()> {
        let json = map::encode_json("charter", charter)?;
        self.execute(
            "set charter",
            sql::UPSERT_SETTING,
            &[&tenant, &sql::CHARTER_KEY, &json],
        )
        .await?;
        Ok(())
    }

    async fn save_pending_nudge(&self, tenant: &str, nudge: &PendingNudge) -> Result<()> {
        let (json, due_at_ms) = map::pending_nudge_to_json(tenant, nudge)?;
        self.execute(
            "save pending nudge",
            sql::UPSERT_PENDING_NUDGE,
            &[&tenant, &nudge.message_key, &json, &due_at_ms],
        )
        .await?;
        Ok(())
    }

    async fn delete_pending_nudge(&self, tenant: &str, message_key: &str) -> Result<()> {
        self.execute(
            "delete pending nudge",
            sql::DELETE_PENDING_NUDGE,
            &[&tenant, &message_key],
        )
        .await?;
        Ok(())
    }

    /// The delivery gate, decided by the database — see [`sql`].
    ///
    /// `query_opt` is safe here without a `LIMIT`: `(tenant, message_key)` is
    /// the primary key, so the statement can return at most one row.
    async fn claim_pending_nudge(&self, tenant: &str, message_key: &str) -> Result<bool> {
        let row = self
            .client()
            .await?
            .query_opt(sql::CLAIM_PENDING_NUDGE, &[&tenant, &message_key])
            .await
            .map_err(|e| AsyncError::Storage(format!("claim pending nudge: {e}")))?;
        Ok(row.is_some())
    }

    async fn load_pending_nudges(&self) -> Result<Vec<PendingNudge>> {
        let rows = self
            .client()
            .await?
            .query(sql::SELECT_PENDING_NUDGES, &[])
            .await
            .map_err(|e| AsyncError::Storage(format!("load pending nudges: {e}")))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let tenant: String = row
                .try_get(0)
                .map_err(|e| AsyncError::Storage(format!("load pending nudges: {e}")))?;
            let json: String = row
                .try_get(1)
                .map_err(|e| AsyncError::Storage(format!("load pending nudges: {e}")))?;
            match map::pending_nudge_from_parts(tenant, &json) {
                Ok(nudge) => out.push(nudge),
                // A row an older build wrote is skipped, not fatal: losing one
                // nudge beats refusing to boot.
                Err(e) => tracing::warn!(error = %e, "skipping undecodable pending nudge"),
            }
        }
        Ok(out)
    }

    async fn record_nudge(&self, tenant: &str, message_key: &str, author_id: &str) -> Result<()> {
        self.execute(
            "record nudge",
            sql::INSERT_NUDGE,
            &[
                &tenant,
                &message_key,
                &author_id,
                &Utc::now().timestamp_millis(),
            ],
        )
        .await?;
        Ok(())
    }

    async fn record_context_attached(
        &self,
        tenant: &str,
        message_key: &str,
        items: u32,
    ) -> Result<()> {
        self.execute(
            "record context attached",
            sql::INSERT_CONTEXT,
            &[
                &tenant,
                &message_key,
                &map::items_to_i64(items),
                &Utc::now().timestamp_millis(),
            ],
        )
        .await?;
        Ok(())
    }

    async fn counters_since(&self, tenant: &str, since: DateTime<Utc>) -> Result<DigestCounters> {
        let ms = since.timestamp_millis();
        let params: [&(dyn ToSql + Sync); 2] = [&tenant, &ms];
        Ok(DigestCounters {
            events_seen: map::count_to_u64(
                self.scalar_i64("count events", sql::COUNT_EVENTS_SINCE, &params)
                    .await?,
            ),
            nudges_sent: map::count_to_u64(
                self.scalar_i64("count nudges", sql::COUNT_NUDGES_SINCE, &params)
                    .await?,
            ),
            context_items_attached: map::count_to_u64(
                self.scalar_i64("sum context items", sql::SUM_CONTEXT_ITEMS_SINCE, &params)
                    .await?,
            ),
        })
    }

    async fn create_tenant(&self, tenant: &Tenant) -> Result<()> {
        // Refuse an unusable slug before it reaches the database, so the error
        // explains the rule rather than quoting a constraint name.
        ever_async_core::validate_slug(&tenant.slug)?;
        self.client()
            .await?
            .execute(
                sql::INSERT_TENANT,
                &[
                    &tenant.id,
                    &tenant.slug,
                    &tenant.display_name,
                    &tenant.created_at.timestamp_millis(),
                ],
            )
            .await
            .map_err(|e| {
                if e.code() == Some(&SqlState::UNIQUE_VIOLATION) {
                    AsyncError::Storage(format!(
                        "tenant `{}` (slug `{}`) already exists",
                        tenant.id, tenant.slug
                    ))
                } else {
                    AsyncError::Storage(format!("create tenant: {e}"))
                }
            })?;
        Ok(())
    }

    async fn get_tenant(&self, id: &str) -> Result<Option<Tenant>> {
        self.read_tenant("get tenant", sql::SELECT_TENANT_BY_ID, id)
            .await
    }

    async fn get_tenant_by_slug(&self, slug: &str) -> Result<Option<Tenant>> {
        self.read_tenant("get tenant by slug", sql::SELECT_TENANT_BY_SLUG, slug)
            .await
    }

    async fn list_tenants_for_user(&self, user_id: &str) -> Result<Vec<Membership>> {
        let rows = self
            .client()
            .await?
            .query(sql::SELECT_MEMBERSHIPS, &[&user_id])
            .await
            .map_err(|e| AsyncError::Storage(format!("list tenants: {e}")))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let decode =
                |e: tokio_postgres::Error| AsyncError::Storage(format!("list tenants: {e}"));
            let tenant: String = row.try_get(0).map_err(decode)?;
            let tenant_name: String = row.try_get(1).map_err(decode)?;
            let roles: String = row.try_get(2).map_err(decode)?;
            out.push(map::membership_from_parts(tenant, tenant_name, &roles)?);
        }
        Ok(out)
    }

    async fn upsert_membership(&self, user_id: &str, membership: &Membership) -> Result<()> {
        let roles = map::encode_json("roles", &membership.roles)?;
        self.execute(
            "upsert membership",
            sql::UPSERT_MEMBERSHIP,
            &[
                &user_id,
                &membership.tenant,
                &membership.tenant_name,
                &roles,
            ],
        )
        .await?;
        Ok(())
    }

    async fn bind_workspace(&self, binding: &WorkspaceBinding) -> Result<()> {
        let count = self
            .execute(
                "bind workspace",
                sql::UPSERT_BINDING,
                &[
                    &binding.channel,
                    &binding.workspace,
                    &binding.tenant,
                    &binding.label,
                    &binding.installed_at.timestamp_millis(),
                ],
            )
            .await?;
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
        let row = self
            .client()
            .await?
            .query_opt(sql::SELECT_BINDING, &[&channel, &workspace])
            .await
            .map_err(|e| AsyncError::Storage(format!("workspace binding: {e}")))?;
        let Some(row) = row else {
            return Ok(None);
        };
        let decode =
            |e: tokio_postgres::Error| AsyncError::Storage(format!("workspace binding: {e}"));
        Ok(Some(map::binding_from_parts(
            row.try_get(0).map_err(decode)?,
            row.try_get(1).map_err(decode)?,
            row.try_get(2).map_err(decode)?,
            row.try_get(3).map_err(decode)?,
            row.try_get(4).map_err(decode)?,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `from_config` reads the URL out of the environment named by `url_env`,
    /// so the connection string — which carries a password — never sits in the
    /// config file. A missing `url_env` is a config error, not a panic.
    #[tokio::test]
    async fn from_config_requires_url_env() {
        let section: PluginSection =
            ever_async_core::toml::from_str("pool_size = 4").unwrap_or_default();
        let err = PostgresStorage::from_config(&section)
            .await
            .expect_err("a section with no url_env cannot connect");
        let msg = err.to_string();
        assert!(msg.contains("url_env"), "unexpected error: {msg}");
    }

    /// An unparseable connection string fails before any I/O, and says so.
    #[tokio::test]
    async fn an_unparseable_url_is_rejected_before_any_io() {
        let err = PostgresStorage::connect("postgresql://u:hunter2@localhost:notaport/db")
            .await
            .expect_err("an unparseable URL cannot connect");
        let msg = err.to_string();
        assert!(
            msg.contains("invalid postgres connection string"),
            "unexpected error: {msg}"
        );
    }

    /// **No failure path may echo the connection string**, which carries the
    /// password. Asserted on the connect path as well as the parse path,
    /// because a driver error wrapped into a message is the likeliest way a
    /// credential reaches a log line.
    #[tokio::test]
    async fn no_connect_failure_leaks_the_password() {
        for url in [
            // Rejected while parsing.
            "postgresql://u:hunter2@localhost:notaport/db",
            // Parses, then fails to reach a host that cannot resolve.
            "postgresql://u:hunter2@everasync.invalid:5432/db",
        ] {
            let msg = PostgresStorage::connect(url)
                .await
                .expect_err("neither URL can connect")
                .to_string();
            assert!(!msg.contains("hunter2"), "the password leaked: {msg}");
            assert!(!msg.contains(url), "the URL leaked: {msg}");
        }
    }
}
