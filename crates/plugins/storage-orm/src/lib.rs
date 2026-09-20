//! # ever-async-storage-orm
//!
//! **One** implementation of [`Storage`], over SeaORM, serving SQLite, Postgres
//! and MySQL.
//!
//! ```toml
//! [storage]
//! driver = "orm"
//! path   = "everasync.db"              # SQLite — the self-hosted default
//!
//! # driver  = "orm"
//! # url_env = "EVERASYNC_DATABASE_URL" # Postgres or MySQL; the URL is a secret
//! ```
//!
//! ## Why it exists
//!
//! Until now the same schema was written twice — `SqliteStorage` in
//! `crates/core` (rusqlite, ~25 inline statements) and
//! `ever-async-storage-postgres` (tokio-postgres). Every column had to be added
//! in both places, and they had already drifted: Postgres creates
//! `idx_events_tenant_at` and `idx_pending_due`, SQLite creates neither. One
//! query set removes the class of bug rather than the instance, and adding
//! MySQL becomes a cargo feature instead of a third backend.
//!
//! Neither hand-written backend is removed. This one runs beside them, against
//! the *same* database file or server, so the swap can be tried and undone.
//!
//! ## Isolation
//!
//! Every scoped method takes `tenant` first and every scoped query filters on
//! it. The caller derives that argument from an authenticated
//! [`ever_async_core::Principal`] or from a workspace binding; nothing here
//! reads a tenant from anything a client could send. `tenant` also leads every
//! scoped index, so isolation and the query plan come from the same column.
//!
//! ## Single tenant is not a special case
//!
//! A self-hosted install runs these exact queries with `tenant = "default"`.
//! There is no branch anywhere in this file for it, and an existing
//! `everasync.db` is adopted in place with its rows intact — see
//! [`migration`] and `tests/legacy_upgrade.rs`.
//!
//! ## Secrets
//!
//! A database URL usually carries a password. It is never logged, never put in
//! an error, and never reachable through `Debug`; sqlx's own statement logging
//! is switched off for the same reason.
//!
//! ## Testing against a real Postgres
//!
//! `tests/storage.rs` runs the whole [`Storage`] contract against SQLite on
//! every `cargo test`. That is not enough for SaaS: SQLite has a single writer,
//! so the three properties a multi-replica deployment actually rests on — that
//! [`OrmStorage::claim_event`] elects exactly one winner at ingress, that
//! [`OrmStorage::claim_pending_nudge`] elects exactly one winner at delivery,
//! and that several replicas can migrate one database at the same instant — are
//! trivially true there and genuinely raced on Postgres. The dialect branch in
//! [`OrmStorage::counters_since`] is likewise unreachable without one.
//!
//! The two claims are the whole reason this backend can run more than once:
//! neither may be a read-then-write. Against a real Postgres, the naive
//! "look it up, then delete it" spelling of the nudge claim hands **every** one
//! of 16 racing callers the win — sixteen copies of one private nudge.
//!
//! Those tests live in `tests/live_postgres.rs`, and `tests/postgres_parity.rs`
//! runs this backend **beside** the hand-written `ever-async-storage-postgres`
//! against the same server, asserting that each reads what the other wrote —
//! which is the claim that justifies keeping both during the transition. All of
//! them are `#[ignore]`d, so CI never needs a database. Run them deliberately:
//!
//! ```sh
//! docker run -d --name everasync-pg-test \
//!     -e POSTGRES_PASSWORD=postgres -e POSTGRES_DB=everasync_test \
//!     -p 45432:5432 postgres:17-alpine
//! until docker exec everasync-pg-test pg_isready -U postgres -d everasync_test; do :; done
//!
//! export EVERASYNC_TEST_PG_URL=postgresql://postgres:postgres@127.0.0.1:45432/everasync_test
//! cargo test -p ever-async-storage-orm      -- --ignored
//! cargo test -p ever-async-storage-postgres -- --ignored   # same server
//!
//! docker rm -f everasync-pg-test
//! ```
//!
//! With `EVERASYNC_TEST_PG_URL` unset each test explains the skip and passes.
//! The tests that care which backend created the tables give themselves a
//! private Postgres schema, so they never depend on the order the rest of the
//! run happened to take.

pub mod entity;
mod map;
pub mod migration;

use chrono::{DateTime, Utc};
use ever_async_core::connections::{
    decode_discord_identify_deadline, discord_identify_permit, DISCORD_IDENTIFY_TENANT,
};
use ever_async_core::connections::{decode_lease, lease_json, lease_key, validate_lease};
use ever_async_core::storage::{decode_nudge_action, encode_nudge_action, nudge_action_key};
use ever_async_core::{
    async_trait, section_int, section_secret_opt, section_str, AsyncError, ChannelPolicy, Charter,
    DigestCounters, InboundEvent, Membership, PendingNudge, PluginSection, Result, Storage, Tenant,
    WorkspaceBinding,
};
use ever_async_core::{
    connections::{
        connection_key, decode_connection, encode_connection, validate_connection_write,
    },
    TenantConnection,
};
use sea_orm::sea_query::{Alias, Expr, Func, OnConflict};
use sea_orm::{
    ColumnTrait, Condition, ConnectOptions, ConnectionTrait, Database, DatabaseConnection,
    DbBackend, DbErr, EntityTrait, PaginatorTrait, QueryFilter, QueryOrder, QuerySelect, Set,
    TransactionSession, TransactionTrait,
};
use std::time::Duration;

fn connection_storage_error(_: DbErr) -> AsyncError {
    AsyncError::Storage("connection storage operation failed".into())
}

use crate::entity::{
    contexts, events, memberships, nudges, pending_nudges, policies, seen_events, settings,
    tenants, workspace_bindings,
};
use crate::migration::{Migrator, MigratorTrait};

fn connection_setting_insert(
    tenant: &str,
    key: String,
    json: String,
) -> sea_orm::Insert<settings::ActiveModel> {
    settings::Entity::insert(settings::ActiveModel {
        tenant: Set(tenant.to_string()),
        key: Set(key),
        json: Set(json),
    })
}

fn connection_insert_result(inserted: std::result::Result<u64, DbErr>) -> Result<u64> {
    match inserted {
        Ok(affected) => Ok(affected),
        Err(error)
            if matches!(
                error.sql_err(),
                Some(sea_orm::SqlErr::UniqueConstraintViolation(_))
            ) =>
        {
            Ok(0)
        }
        Err(error) => Err(connection_storage_error(error)),
    }
}

fn event_claim_insert(
    tenant: &str,
    message_key: &str,
) -> sea_orm::Insert<seen_events::ActiveModel> {
    seen_events::Entity::insert(seen_events::ActiveModel {
        tenant: Set(tenant.to_string()),
        message_key: Set(message_key.to_string()),
        at_ms: Set(Utc::now().timestamp_millis()),
    })
}

fn workspace_claim_insert(
    binding: &WorkspaceBinding,
) -> sea_orm::Insert<workspace_bindings::ActiveModel> {
    workspace_bindings::Entity::insert(workspace_bindings::ActiveModel {
        channel: Set(binding.channel.clone()),
        workspace: Set(binding.workspace.clone()),
        tenant: Set(binding.tenant.clone()),
        label: Set(binding.label.clone()),
        installed_at_ms: Set(binding.installed_at.timestamp_millis()),
    })
}

async fn claim_workspace<C: ConnectionTrait + TransactionTrait>(
    db: &C,
    binding: &WorkspaceBinding,
) -> Result<bool> {
    // On PostgreSQL a uniqueness error aborts its transaction. Roll back just
    // this insert before checking the existing owner; the connection CAS stays
    // in the outer transaction and rolls back too if the workspace is foreign.
    let savepoint = db.begin().await.map_err(connection_storage_error)?;
    let inserted = workspace_claim_insert(binding)
        .exec_without_returning(&savepoint)
        .await;
    if inserted.is_ok() {
        savepoint.commit().await.map_err(connection_storage_error)?;
    } else {
        savepoint
            .rollback()
            .await
            .map_err(connection_storage_error)?;
    }
    connection_insert_result(inserted)?;
    let owner = workspace_bindings::Entity::find_by_id((
        binding.channel.clone(),
        binding.workspace.clone(),
    ))
    .lock_exclusive()
    .one(db)
    .await
    .map_err(connection_storage_error)?;
    Ok(owner.is_some_and(|owner| owner.tenant == binding.tenant))
}

/// `settings.key` under which the per-tenant charter is stored.
const CHARTER_KEY: &str = "charter";

/// Connections in the pool when the config does not say otherwise.
const DEFAULT_POOL_SIZE: u32 = 16;

/// How long a caller waits for a connection before giving up. Without it a pool
/// exhausted by a stalled query would hang every request forever instead of
/// failing one of them.
const POOL_ACQUIRE_TIMEOUT: Duration = Duration::from_secs(30);

/// Advisory-lock key held while the schema is migrated on Postgres.
///
/// **Deliberately the same value `ever-async-storage-postgres` uses.** Postgres
/// advisory locks share one key space, so using its key means a rolling restart
/// that has both backends live — the one situation where the two race to create
/// the same tables — is serialized as well.
const SCHEMA_LOCK_KEY: i64 = 0x4556_4153_594e_4301;

/// Which database a URL points at.
///
/// Derived from the scheme alone, so **one** driver id — `orm` — serves all
/// three and the operator picks the database by writing a URL, not by picking a
/// different backend.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OrmBackend {
    /// `sqlite:` — the self-hosted default: one file, nothing to run.
    Sqlite,
    /// `postgres:` / `postgresql:` — SaaS, and any multi-replica self-host.
    Postgres,
    /// `mysql:` / `mariadb:` — behind this crate's `mysql` feature.
    MySql,
}

impl OrmBackend {
    /// The id used in logs and in [`OrmStorage::backend`].
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sqlite => "sqlite",
            Self::Postgres => "postgres",
            Self::MySql => "mysql",
        }
    }
}

/// A [`Storage`] backed by SeaORM.
pub struct OrmStorage {
    db: DatabaseConnection,
    backend: OrmBackend,
}

/// Deliberately opaque.
///
/// The connection holds the options it was built from, and those carry the
/// password. Deriving `Debug` would put a credential one `{:?}` — one stray
/// `dbg!`, one error context — away from a log line.
impl std::fmt::Debug for OrmStorage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OrmStorage")
    }
}

impl OrmStorage {
    /// Connect to `url`, run every pending migration, and return a ready
    /// backend.
    ///
    /// The backend is chosen by the URL scheme — `sqlite:`, `postgres:`,
    /// `mysql:`. **`url` is a secret**: it usually carries a password, so it is
    /// never logged and never appears in an error returned from here.
    pub async fn connect(url: &str) -> Result<Self> {
        Self::connect_with_pool_size(url, DEFAULT_POOL_SIZE).await
    }

    /// [`OrmStorage::connect`] with an explicit pool size.
    pub async fn connect_with_pool_size(url: &str, pool_size: u32) -> Result<Self> {
        let backend = backend_for(url)?;
        let in_memory = backend == OrmBackend::Sqlite && is_in_memory(url);

        let mut options = ConnectOptions::new(sqlite_creates_its_file(url, backend));
        options
            // An in-memory SQLite database lives only as long as a connection to
            // it is open. A pool that lets its last idle connection go would
            // take the whole database with it, so in-memory runs on exactly one
            // connection that is never reaped — and SQLite gains nothing from a
            // second one anyway, having a single writer.
            .max_connections(if in_memory { 1 } else { pool_size.max(1) })
            .min_connections(u32::from(in_memory))
            .acquire_timeout(POOL_ACQUIRE_TIMEOUT)
            // sqlx logs every statement it runs, with the values bound into it.
            // Policies and charters are a customer's words; they do not belong
            // in this process's log at INFO.
            .sqlx_logging(false);
        if in_memory {
            options.idle_timeout(None).max_lifetime(None);
        }

        let db = Database::connect(options)
            .await
            .map_err(|e| AsyncError::Storage(redact(&format!("connect: {e}"), url)))?;

        let storage = Self { db, backend };
        storage.enable_write_ahead_logging(in_memory).await?;
        storage.migrate().await?;
        tracing::info!(
            backend = backend.as_str(),
            pool_size = pool_size,
            "orm storage ready"
        );
        Ok(storage)
    }

    /// Build from a `[storage]` section.
    ///
    /// `url_env` names the environment variable holding the connection string,
    /// which is how a password stays out of the config file. With no `url_env`
    /// this falls back to `path` — a SQLite file, which carries no credential
    /// and so is safe to write in the file itself. That fallback is what makes
    /// `driver = "orm"` work for a self-hosted install with no other config
    /// change: it opens the same `everasync.db` the `sqlite` driver does.
    pub async fn from_config(section: &PluginSection) -> Result<Self> {
        let pool_size = section_int(section, "pool_size")
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(DEFAULT_POOL_SIZE);

        if let Some(url) = section_secret_opt(section, "url")? {
            return Self::connect_with_pool_size(&url, pool_size).await;
        }

        let path = section_str(section, "path").ok_or_else(|| {
            AsyncError::Config(
                "[storage] driver = \"orm\" needs either `url_env` — the name of the environment \
                 variable holding the connection string — or `path`, a SQLite file."
                    .to_string(),
            )
        })?;
        Self::connect_with_pool_size(&format!("sqlite://{path}"), pool_size).await
    }

    /// Adopt an already-open connection — for embedding, and for tests that
    /// want to control it themselves. Migrations still run.
    pub async fn from_connection(db: DatabaseConnection) -> Result<Self> {
        let backend = match db.get_database_backend() {
            DbBackend::Sqlite => OrmBackend::Sqlite,
            DbBackend::Postgres => OrmBackend::Postgres,
            DbBackend::MySql => OrmBackend::MySql,
            // `DatabaseBackend` is `#[non_exhaustive]`: a SeaORM upgrade can
            // add one. Refusing is the only honest answer — `counters_since`
            // has to know the dialect's spelling of an integer cast.
            other => {
                return Err(AsyncError::Storage(format!(
                    "unsupported database backend `{other:?}` — this build knows sqlite, \
                     postgres and mysql"
                )))
            }
        };
        let storage = Self { db, backend };
        storage.migrate().await?;
        Ok(storage)
    }

    /// Which database this instance is talking to.
    pub fn backend(&self) -> OrmBackend {
        self.backend
    }

    /// The underlying connection, for callers that need one of their own.
    pub fn connection(&self) -> &DatabaseConnection {
        &self.db
    }

    /// Put a SQLite file in WAL mode, as the hand-written backend does.
    ///
    /// Without it a reader blocks a writer, which on a file this process holds
    /// a pool of connections to means avoidable `SQLITE_BUSY`. The setting
    /// lives in the file header, so one connection setting it is enough and it
    /// survives restarts. Not applicable to an in-memory database, and not to
    /// Postgres or MySQL.
    async fn enable_write_ahead_logging(&self, in_memory: bool) -> Result<()> {
        if self.backend != OrmBackend::Sqlite || in_memory {
            return Ok(());
        }
        self.db
            .execute_unprepared("PRAGMA journal_mode=WAL;")
            .await
            .map(|_| ())
            .map_err(db_error("enable write-ahead logging"))
    }

    /// Bring the schema up to date.
    ///
    /// Every migration is tracked in `seaql_migrations`, so this is safe to run
    /// on every start: a database already at the current version does nothing,
    /// and one written by the old hand-rolled schema is adopted in place.
    async fn migrate(&self) -> Result<()> {
        match self.backend {
            // The only backend where several *processes* migrate one database
            // at the same instant.
            OrmBackend::Postgres => self.migrate_under_advisory_lock().await,
            OrmBackend::Sqlite | OrmBackend::MySql => Migrator::up(&self.db, None)
                .await
                .map_err(db_error("migrate")),
        }
    }

    /// Migrate with the schema gated by a Postgres advisory lock.
    ///
    /// 🛑 **`CREATE TABLE IF NOT EXISTS` is not race-safe in Postgres.** The
    /// existence check and the catalog insert are separate steps, so two
    /// connections creating the same table at the same moment both pass the
    /// check and the loser gets
    ///
    /// ```text
    /// duplicate key value violates unique constraint "pg_type_typname_nsp_index"
    /// ```
    ///
    /// — it fails to boot. A SaaS rollout starts every replica at once against
    /// one database, so that is not a corner case, it is the normal path; it was
    /// observed against a real Postgres 17 before this lock existed. The same
    /// reasoning is why `ever-async-storage-postgres` takes a lock around its
    /// own `CREATE TABLE IF NOT EXISTS` block, and this uses that crate's key so
    /// the two exclude each other as well as themselves.
    ///
    /// The lock is **transaction-scoped**, and the migrations run inside that
    /// same transaction: a replica that dies mid-migration takes its
    /// transaction down with it, which releases the lock and rolls the
    /// half-written schema back, rather than wedging every other replica behind
    /// a lock nobody will ever release. On Postgres DDL is transactional, so
    /// this costs nothing.
    async fn migrate_under_advisory_lock(&self) -> Result<()> {
        let gate = self
            .db
            .begin()
            .await
            .map_err(db_error("begin the schema transaction"))?;
        // The key is a compile-time `i64`, not a runtime value, so there is
        // nothing here that a caller could turn into syntax.
        gate.execute_unprepared(&format!("SELECT pg_advisory_xact_lock({SCHEMA_LOCK_KEY})"))
            .await
            .map_err(db_error("take the schema lock"))?;
        Migrator::up(&gate, None)
            .await
            .map_err(db_error("migrate"))?;
        gate.commit().await.map_err(db_error("commit the schema"))
    }
}

/// Map a driver error, naming the operation rather than the statement.
fn db_error(what: &str) -> impl Fn(DbErr) -> AsyncError + '_ {
    move |e| AsyncError::Storage(format!("{what}: {e}"))
}

/// Which backend a URL asks for, refusing anything this binary cannot open.
///
/// A scheme that is recognised but compiled out gets a different sentence from
/// one that does not exist: the config is right and the binary is wrong, which
/// is fixed by a rebuild rather than an edit.
fn backend_for(url: &str) -> Result<OrmBackend> {
    let scheme = url
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match scheme.as_str() {
        "sqlite" => Ok(OrmBackend::Sqlite),
        "postgres" | "postgresql" => Ok(OrmBackend::Postgres),
        "mysql" | "mariadb" => {
            #[cfg(feature = "mysql")]
            {
                Ok(OrmBackend::MySql)
            }
            #[cfg(not(feature = "mysql"))]
            {
                Err(AsyncError::Config(
                    "the storage URL asks for MySQL but this binary was built without the \
                     `mysql` feature of `ever-async-storage-orm` — rebuild with it enabled."
                        .to_string(),
                ))
            }
        }
        // The scheme is the only part of the URL safe to quote back: everything
        // after it can carry a password.
        other => Err(AsyncError::Config(format!(
            "unsupported storage URL scheme `{other}` — use sqlite:, postgres: or mysql:"
        ))),
    }
}

/// SQLite opens a file read-write but will **not create** one unless the URL
/// says so, so a first run against a fresh install would fail with "unable to
/// open database file". Everything else is left exactly as the operator wrote
/// it.
fn sqlite_creates_its_file(url: &str, backend: OrmBackend) -> String {
    if backend != OrmBackend::Sqlite || is_in_memory(url) || url.contains("mode=") {
        return url.to_string();
    }
    let separator = if url.contains('?') { '&' } else { '?' };
    format!("{url}{separator}mode=rwc")
}

/// Does this SQLite URL ask for a database that never touches disk?
///
/// Both spellings count: `sqlite::memory:` and `sqlite://:memory:`, plus the
/// explicit `?mode=memory`.
fn is_in_memory(url: &str) -> bool {
    url.contains(":memory:") || url.contains("mode=memory")
}

/// Strip anything that could carry a credential out of a message.
///
/// Driver errors are worth keeping — "connection refused" and "password
/// authentication failed" are different problems — but a driver is free to
/// quote the connection string it was handed, and that string is a secret. So
/// the URL, and the password inside it, are removed from any message that would
/// otherwise repeat them.
fn redact(message: &str, url: &str) -> String {
    let mut out = message.replace(url, "<url>");
    if let Some(password) = password_of(url) {
        out = out.replace(&password, "***");
    }
    out
}

/// The password in a `scheme://user:password@host` URL, if there is one.
fn password_of(url: &str) -> Option<String> {
    let after_scheme = url.split("://").nth(1)?;
    let authority = after_scheme.split('/').next()?;
    let credentials = authority.rsplit_once('@')?.0;
    let password = credentials.split_once(':')?.1;
    if password.is_empty() {
        None
    } else {
        Some(password.to_string())
    }
}

#[async_trait]
impl Storage for OrmStorage {
    async fn save_nudge_action(
        &self,
        tenant: &str,
        action: &ever_async_core::StoredNudgeAction,
    ) -> Result<()> {
        let json = encode_nudge_action(tenant, action)?;
        connection_setting_insert(tenant, nudge_action_key(&action.id)?, json)
            .exec_without_returning(&self.db)
            .await
            .map_err(connection_storage_error)?;
        Ok(())
    }
    async fn get_nudge_action(
        &self,
        tenant: &str,
        id: &str,
    ) -> Result<Option<ever_async_core::StoredNudgeAction>> {
        settings::Entity::find_by_id((tenant.to_string(), nudge_action_key(id)?))
            .one(&self.db)
            .await
            .map_err(connection_storage_error)?
            .map(|row| decode_nudge_action(tenant, id, &row.json))
            .transpose()
    }
    async fn claim_discord_identify(&self, application_id: &str, now: i64) -> Result<bool> {
        let (key, next) = discord_identify_permit(application_id, now)?;
        let old = settings::Entity::find_by_id((DISCORD_IDENTIFY_TENANT.to_string(), key.clone()))
            .one(&self.db)
            .await
            .map_err(connection_storage_error)?;
        let json = next.to_string();
        // CAS is the atomic decision, including when a hand-written adapter is
        // accessing the same database. No long-lived transaction is needed.
        let affected = if let Some(old) = old {
            if decode_discord_identify_deadline(&old.json)? > now {
                return Ok(false);
            }
            settings::Entity::update_many()
                .col_expr(settings::Column::Json, Expr::value(json))
                .filter(settings::Column::Tenant.eq(DISCORD_IDENTIFY_TENANT))
                .filter(settings::Column::Key.eq(&key))
                .filter(settings::Column::Json.eq(old.json))
                .exec(&self.db)
                .await
                .map_err(connection_storage_error)?
                .rows_affected
        } else {
            let inserted = connection_setting_insert(DISCORD_IDENTIFY_TENANT, key, json)
                .exec_without_returning(&self.db)
                .await;
            // Plain INSERT avoids MySQL's no-op UPDATE affected-row semantics:
            // only a real insertion wins, and a unique conflict is a denial.
            connection_insert_result(inserted)?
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
        let tx = self.db.begin().await.map_err(connection_storage_error)?;
        let record = settings::Entity::find_by_id((tenant.to_string(), connection_key(id)))
            .lock_exclusive()
            .one(&tx)
            .await
            .map_err(connection_storage_error)?;
        if !record
            .map(|r| decode_connection(tenant, &r.json).map(|c| c.enabled))
            .transpose()?
            .unwrap_or(false)
        {
            return Ok(false);
        }
        let key = lease_key(id);
        let old = settings::Entity::find_by_id((tenant.to_string(), key.clone()))
            .one(&tx)
            .await
            .map_err(connection_storage_error)?;
        if old
            .as_ref()
            .map(|r| decode_lease(&r.json))
            .transpose()?
            .is_some_and(|lease| !lease.permits(holder, now))
        {
            return Ok(false);
        }
        let json = lease_json(holder, expires_at)?;
        let affected = if let Some(old) = old {
            settings::Entity::update_many()
                .col_expr(settings::Column::Json, Expr::value(json))
                .filter(settings::Column::Tenant.eq(tenant))
                .filter(settings::Column::Key.eq(&key))
                .filter(settings::Column::Json.eq(old.json))
                .exec(&tx)
                .await
                .map_err(connection_storage_error)?
                .rows_affected
        } else {
            connection_insert_result(
                connection_setting_insert(tenant, key, json)
                    .exec_without_returning(&tx)
                    .await,
            )?
        };
        if affected != 1 {
            return Ok(false);
        }
        tx.commit().await.map_err(connection_storage_error)?;
        Ok(true)
    }
    async fn release_connection_lease(&self, tenant: &str, id: &str, holder: &str) -> Result<()> {
        let key = lease_key(id);
        let old = settings::Entity::find_by_id((tenant.to_string(), key.clone()))
            .one(&self.db)
            .await
            .map_err(connection_storage_error)?;
        if let Some(old) = old {
            if decode_lease(&old.json)?.holder == holder {
                settings::Entity::update_many()
                    .col_expr(settings::Column::Json, Expr::value(lease_json(holder, 0)?))
                    .filter(settings::Column::Tenant.eq(tenant))
                    .filter(settings::Column::Key.eq(key))
                    .filter(settings::Column::Json.eq(old.json))
                    .exec(&self.db)
                    .await
                    .map_err(connection_storage_error)?;
            }
        }
        Ok(())
    }
    async fn create_owned_tenant(&self, tenant: &Tenant, user_id: &str) -> Result<Membership> {
        ever_async_core::validate_slug(&tenant.slug)?;
        let membership = Membership {
            tenant: tenant.id.clone(),
            tenant_name: tenant.display_name.clone(),
            roles: vec![ever_async_core::Role::Board],
        };
        let tx = self.db.begin().await.map_err(connection_storage_error)?;
        tenants::Entity::insert(tenants::ActiveModel {
            id: Set(tenant.id.clone()),
            slug: Set(tenant.slug.clone()),
            display_name: Set(tenant.display_name.clone()),
            created_at_ms: Set(tenant.created_at.timestamp_millis()),
        })
        .exec_without_returning(&tx)
        .await
        .map_err(connection_storage_error)?;
        memberships::Entity::insert(memberships::ActiveModel {
            user_id: Set(user_id.to_string()),
            tenant: Set(tenant.id.clone()),
            tenant_name: Set(tenant.display_name.clone()),
            roles: Set(map::encode_json("roles", &membership.roles)?),
        })
        .exec_without_returning(&tx)
        .await
        .map_err(connection_storage_error)?;
        tx.commit().await.map_err(connection_storage_error)?;
        Ok(membership)
    }
    async fn get_connection(&self, tenant: &str, id: &str) -> Result<Option<TenantConnection>> {
        settings::Entity::find_by_id((tenant.to_string(), connection_key(id)))
            .one(&self.db)
            .await
            .map_err(connection_storage_error)?
            .map(|r| decode_connection(tenant, &r.json))
            .transpose()
    }
    async fn list_connections(&self, tenant: &str) -> Result<Vec<TenantConnection>> {
        settings::Entity::find()
            .filter(settings::Column::Tenant.eq(tenant))
            .filter(settings::Column::Key.starts_with("connection:"))
            .order_by_asc(settings::Column::Key)
            .all(&self.db)
            .await
            .map_err(connection_storage_error)?
            .iter()
            .map(|r| decode_connection(tenant, &r.json))
            .collect()
    }
    async fn load_connections(&self) -> Result<Vec<TenantConnection>> {
        settings::Entity::find()
            .filter(settings::Column::Key.starts_with("connection:"))
            .all(&self.db)
            .await
            .map_err(connection_storage_error)?
            .iter()
            .map(|r| decode_connection(&r.tenant, &r.json))
            .collect()
    }
    async fn find_connection(&self, id: &str) -> Result<Option<TenantConnection>> {
        let rows = settings::Entity::find()
            .filter(settings::Column::Key.eq(connection_key(id)))
            .limit(2)
            .all(&self.db)
            .await
            .map_err(connection_storage_error)?;
        if rows.len() > 1 {
            return Err(AsyncError::Storage("ambiguous connection identity".into()));
        }
        rows.first()
            .map(|r| decode_connection(&r.tenant, &r.json))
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
        let tx = self.db.begin().await.map_err(connection_storage_error)?;
        let old = settings::Entity::find_by_id((tenant.to_string(), key.clone()))
            .one(&tx)
            .await
            .map_err(connection_storage_error)?;
        if old
            .as_ref()
            .map(|r| decode_connection(tenant, &r.json).map(|c| c.revision))
            .transpose()?
            != expected
        {
            return Ok(false);
        }
        if settings::Entity::find()
            .filter(settings::Column::Key.eq(&key))
            .filter(settings::Column::Tenant.ne(tenant))
            .one(&tx)
            .await
            .map_err(connection_storage_error)?
            .is_some()
        {
            return Ok(false);
        }
        // The equality predicate is the CAS, even when another transaction read the same revision.
        let affected = if let Some(old) = old {
            settings::Entity::update_many()
                .col_expr(settings::Column::Json, Expr::value(json))
                .filter(settings::Column::Tenant.eq(tenant))
                .filter(settings::Column::Key.eq(&key))
                .filter(settings::Column::Json.eq(old.json))
                .exec(&tx)
                .await
                .map_err(connection_storage_error)?
                .rows_affected
        } else {
            connection_insert_result(
                connection_setting_insert(tenant, key, json)
                    .exec_without_returning(&tx)
                    .await,
            )?
        };
        if affected != 1 {
            return Ok(false);
        }
        if let Some(b) = binding {
            if !claim_workspace(&tx, b).await? {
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
        events::Entity::insert(events::ActiveModel {
            tenant: Set(tenant.to_string()),
            channel: Set(event.scope_channel().to_string()),
            conversation: Set(event.conversation.clone()),
            message_id: Set(event.message_id.clone()),
            thread_root: Set(event.thread_root.clone()),
            author_id: Set(event.author.id.clone()),
            is_edit: Set(event.is_edit),
            received_at_ms: Set(event.received_at.timestamp_millis()),
        })
        .exec_without_returning(&self.db)
        .await
        .map_err(db_error("record event"))?;
        Ok(())
    }

    /// The idempotency gate, decided by the database.
    ///
    /// An insert against the `(tenant, message_key)` primary key either creates
    /// the row or returns a unique-key conflict, atomically, so
    /// exactly one caller anywhere in the fleet is told `true` for a given key.
    /// The row count **is** the answer. A `SELECT` followed by an `INSERT`
    /// would let two replicas handling the same Slack retry both conclude
    /// "unseen" and nudge the author twice — which is why this is the one place
    /// in the crate that must never become a read-then-write.
    async fn claim_event(&self, tenant: &str, message_key: &str) -> Result<bool> {
        let inserted = connection_insert_result(
            event_claim_insert(tenant, message_key)
                .exec_without_returning(&self.db)
                .await,
        )?;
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
        let found = events::Entity::find()
            .filter(events::Column::Tenant.eq(tenant))
            .filter(events::Column::Channel.eq(channel))
            .filter(events::Column::Conversation.eq(conversation))
            .filter(events::Column::AuthorId.eq(author_id))
            .filter(events::Column::ReceivedAtMs.gt(since.timestamp_millis()))
            // Either a reply under the root, or an edit of the root itself.
            .filter(
                Condition::any()
                    .add(events::Column::ThreadRoot.eq(root))
                    .add(
                        Condition::all()
                            .add(events::Column::IsEdit.eq(true))
                            .add(events::Column::MessageId.eq(root)),
                    ),
            )
            .count(&self.db)
            .await
            .map_err(db_error("author follow-up"))?;
        Ok(found > 0)
    }

    async fn get_policy(
        &self,
        tenant: &str,
        channel: &str,
        conversation: &str,
    ) -> Result<Option<ChannelPolicy>> {
        let row = policies::Entity::find_by_id((
            tenant.to_string(),
            channel.to_string(),
            conversation.to_string(),
        ))
        .one(&self.db)
        .await
        .map_err(db_error("get policy"))?;
        row.map(|r| map::decode_json("policy", &r.json)).transpose()
    }

    async fn set_policy(
        &self,
        tenant: &str,
        channel: &str,
        conversation: &str,
        policy: &ChannelPolicy,
    ) -> Result<()> {
        let json = map::encode_json("policy", policy)?;
        policies::Entity::insert(policies::ActiveModel {
            tenant: Set(tenant.to_string()),
            channel: Set(channel.to_string()),
            conversation: Set(conversation.to_string()),
            json: Set(json),
        })
        .on_conflict(
            OnConflict::columns([
                policies::Column::Tenant,
                policies::Column::Channel,
                policies::Column::Conversation,
            ])
            .update_column(policies::Column::Json)
            .to_owned(),
        )
        .exec_without_returning(&self.db)
        .await
        .map_err(db_error("set policy"))?;
        Ok(())
    }

    async fn get_charter(&self, tenant: &str) -> Result<Option<Charter>> {
        let row = settings::Entity::find_by_id((tenant.to_string(), CHARTER_KEY.to_string()))
            .one(&self.db)
            .await
            .map_err(db_error("get charter"))?;
        row.map(|r| map::decode_json("charter", &r.json))
            .transpose()
    }

    async fn set_charter(&self, tenant: &str, charter: &Charter) -> Result<()> {
        let json = map::encode_json("charter", charter)?;
        settings::Entity::insert(settings::ActiveModel {
            tenant: Set(tenant.to_string()),
            key: Set(CHARTER_KEY.to_string()),
            json: Set(json),
        })
        .on_conflict(
            OnConflict::columns([settings::Column::Tenant, settings::Column::Key])
                .update_column(settings::Column::Json)
                .to_owned(),
        )
        .exec_without_returning(&self.db)
        .await
        .map_err(db_error("set charter"))?;
        Ok(())
    }

    async fn save_pending_nudge(&self, tenant: &str, nudge: &PendingNudge) -> Result<()> {
        let (json, due_at_ms) = map::pending_nudge_to_json(tenant, nudge)?;
        pending_nudges::Entity::insert(pending_nudges::ActiveModel {
            tenant: Set(tenant.to_string()),
            message_key: Set(nudge.message_key.clone()),
            json: Set(json),
            due_at_ms: Set(due_at_ms),
        })
        .on_conflict(
            OnConflict::columns([
                pending_nudges::Column::Tenant,
                pending_nudges::Column::MessageKey,
            ])
            .update_columns([
                pending_nudges::Column::Json,
                pending_nudges::Column::DueAtMs,
            ])
            .to_owned(),
        )
        .exec_without_returning(&self.db)
        .await
        .map_err(db_error("save pending nudge"))?;
        Ok(())
    }

    async fn delete_pending_nudge(&self, tenant: &str, message_key: &str) -> Result<()> {
        pending_nudges::Entity::delete_many()
            .filter(pending_nudges::Column::Tenant.eq(tenant))
            .filter(pending_nudges::Column::MessageKey.eq(message_key))
            .exec(&self.db)
            .await
            .map_err(db_error("delete pending nudge"))?;
        Ok(())
    }

    /// **The delivery gate**, and the second place in this crate that must
    /// never become a read-then-write.
    ///
    /// One `DELETE ... WHERE tenant = ? AND message_key = ?`, whose
    /// `rows_affected` *is* the answer: at most one row can match, because
    /// `(tenant, message_key)` is the primary key, and the database decides who
    /// removed it. Fetch the row, decide, then delete it — the obvious spelling
    /// — is two statements, so two replicas whose in-process nudge timers fire
    /// at the same instant would both read "pending" and both send, and the
    /// author would get two copies of a private nudge. That is the same race
    /// [`OrmStorage::claim_event`] closes at ingress, moved to delivery.
    ///
    /// `rows_affected` rather than `RETURNING` because this backend also serves
    /// MySQL, which has no `DELETE ... RETURNING`. It is the same single
    /// statement either way; only the spelling of "did I get it" differs.
    async fn claim_pending_nudge(&self, tenant: &str, message_key: &str) -> Result<bool> {
        let claimed = pending_nudges::Entity::delete_many()
            .filter(pending_nudges::Column::Tenant.eq(tenant))
            .filter(pending_nudges::Column::MessageKey.eq(message_key))
            .exec(&self.db)
            .await
            .map_err(db_error("claim pending nudge"))?;
        Ok(claimed.rows_affected == 1)
    }

    async fn load_pending_nudges(&self) -> Result<Vec<PendingNudge>> {
        let rows = pending_nudges::Entity::find()
            .order_by_asc(pending_nudges::Column::DueAtMs)
            .all(&self.db)
            .await
            .map_err(db_error("load pending nudges"))?;
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            match map::pending_nudge_from_model(row) {
                Ok(nudge) => out.push(nudge),
                // A row an older build wrote is skipped, not fatal: losing one
                // nudge beats refusing to boot.
                Err(e) => tracing::warn!(error = %e, "skipping undecodable pending nudge"),
            }
        }
        Ok(out)
    }

    async fn record_nudge(&self, tenant: &str, message_key: &str, author_id: &str) -> Result<()> {
        nudges::Entity::insert(nudges::ActiveModel {
            tenant: Set(tenant.to_string()),
            message_key: Set(message_key.to_string()),
            author_id: Set(author_id.to_string()),
            at_ms: Set(Utc::now().timestamp_millis()),
        })
        .exec_without_returning(&self.db)
        .await
        .map_err(db_error("record nudge"))?;
        Ok(())
    }

    async fn record_context_attached(
        &self,
        tenant: &str,
        message_key: &str,
        items: u32,
    ) -> Result<()> {
        contexts::Entity::insert(contexts::ActiveModel {
            tenant: Set(tenant.to_string()),
            message_key: Set(message_key.to_string()),
            items: Set(map::items_to_i64(items)),
            at_ms: Set(Utc::now().timestamp_millis()),
        })
        .exec_without_returning(&self.db)
        .await
        .map_err(db_error("record context attached"))?;
        Ok(())
    }

    async fn counters_since(&self, tenant: &str, since: DateTime<Utc>) -> Result<DigestCounters> {
        let ms = since.timestamp_millis();

        let events_seen = events::Entity::find()
            .filter(events::Column::Tenant.eq(tenant))
            .filter(events::Column::ReceivedAtMs.gt(ms))
            .count(&self.db)
            .await
            .map_err(db_error("count events"))?;

        let nudges_sent = nudges::Entity::find()
            .filter(nudges::Column::Tenant.eq(tenant))
            .filter(nudges::Column::AtMs.gt(ms))
            .count(&self.db)
            .await
            .map_err(db_error("count nudges"))?;

        // `SUM` is the one expression whose *type* is dialect-defined: over a
        // 64-bit integer Postgres yields NUMERIC, which will not decode as an
        // i64, so the result is cast back. MySQL spells that cast `SIGNED` and
        // rejects `BIGINT`; SQLite and Postgres both take `BIGINT`. This match
        // is the only place a dialect difference survives in this crate.
        let cast_to = match self.backend {
            OrmBackend::MySql => "SIGNED",
            OrmBackend::Sqlite | OrmBackend::Postgres => "BIGINT",
        };
        let total = Func::cast_as(
            Func::coalesce([
                Func::sum(Expr::col(contexts::Column::Items)).into(),
                Expr::val(0i64),
            ]),
            Alias::new(cast_to),
        );
        let context_items_attached: Option<i64> = contexts::Entity::find()
            .select_only()
            .expr_as(total, "total")
            .filter(contexts::Column::Tenant.eq(tenant))
            .filter(contexts::Column::AtMs.gt(ms))
            .into_tuple()
            .one(&self.db)
            .await
            .map_err(db_error("sum context items"))?;

        Ok(DigestCounters {
            events_seen,
            nudges_sent,
            context_items_attached: map::count_to_u64(context_items_attached.unwrap_or(0)),
        })
    }

    /// Register a new customer boundary.
    ///
    /// The id and slug are looked up first so the error names which one was
    /// taken; the PRIMARY KEY and UNIQUE constraint behind them, not this
    /// lookup, are what actually prevent a duplicate, so a race loses the
    /// helpful message but never creates a second row.
    async fn create_tenant(&self, tenant: &Tenant) -> Result<()> {
        // Refuse an unusable slug before it reaches the database, so the error
        // explains the rule rather than quoting a constraint name.
        ever_async_core::validate_slug(&tenant.slug)?;

        if self.get_tenant(&tenant.id).await?.is_some()
            || self.get_tenant_by_slug(&tenant.slug).await?.is_some()
        {
            return Err(AsyncError::Storage(format!(
                "tenant `{}` (slug `{}`) already exists",
                tenant.id, tenant.slug
            )));
        }

        tenants::Entity::insert(tenants::ActiveModel {
            id: Set(tenant.id.clone()),
            slug: Set(tenant.slug.clone()),
            display_name: Set(tenant.display_name.clone()),
            created_at_ms: Set(tenant.created_at.timestamp_millis()),
        })
        .exec_without_returning(&self.db)
        .await
        .map_err(|e| {
            AsyncError::Storage(format!(
                "create tenant `{}` (slug `{}`): {e}",
                tenant.id, tenant.slug
            ))
        })?;
        Ok(())
    }

    async fn get_tenant(&self, id: &str) -> Result<Option<Tenant>> {
        Ok(tenants::Entity::find_by_id(id.to_string())
            .one(&self.db)
            .await
            .map_err(db_error("get tenant"))?
            .map(map::tenant_from_model))
    }

    async fn get_tenant_by_slug(&self, slug: &str) -> Result<Option<Tenant>> {
        Ok(tenants::Entity::find()
            .filter(tenants::Column::Slug.eq(slug))
            .one(&self.db)
            .await
            .map_err(db_error("get tenant by slug"))?
            .map(map::tenant_from_model))
    }

    async fn list_tenants_for_user(&self, user_id: &str) -> Result<Vec<Membership>> {
        memberships::Entity::find()
            .filter(memberships::Column::UserId.eq(user_id))
            .order_by_asc(memberships::Column::Tenant)
            .all(&self.db)
            .await
            .map_err(db_error("list tenants"))?
            .into_iter()
            .map(map::membership_from_model)
            .collect()
    }

    async fn upsert_membership(&self, user_id: &str, membership: &Membership) -> Result<()> {
        let roles = map::encode_json("roles", &membership.roles)?;
        memberships::Entity::insert(memberships::ActiveModel {
            user_id: Set(user_id.to_string()),
            tenant: Set(membership.tenant.clone()),
            tenant_name: Set(membership.tenant_name.clone()),
            roles: Set(roles),
        })
        .on_conflict(
            OnConflict::columns([memberships::Column::UserId, memberships::Column::Tenant])
                .update_columns([memberships::Column::TenantName, memberships::Column::Roles])
                .to_owned(),
        )
        .exec_without_returning(&self.db)
        .await
        .map_err(db_error("upsert membership"))?;
        Ok(())
    }

    async fn bind_workspace(&self, binding: &WorkspaceBinding) -> Result<()> {
        if !claim_workspace(&self.db, binding).await? {
            return Err(AsyncError::Storage(
                "workspace belongs to another tenant".into(),
            ));
        }
        workspace_bindings::Entity::update_many()
            .col_expr(
                workspace_bindings::Column::Label,
                Expr::value(binding.label.clone()),
            )
            .col_expr(
                workspace_bindings::Column::InstalledAtMs,
                Expr::value(binding.installed_at.timestamp_millis()),
            )
            .filter(workspace_bindings::Column::Channel.eq(&binding.channel))
            .filter(workspace_bindings::Column::Workspace.eq(&binding.workspace))
            .filter(workspace_bindings::Column::Tenant.eq(&binding.tenant))
            .exec(&self.db)
            .await
            .map_err(connection_storage_error)?;
        Ok(())
    }

    async fn workspace_binding(
        &self,
        channel: &str,
        workspace: &str,
    ) -> Result<Option<WorkspaceBinding>> {
        Ok(
            workspace_bindings::Entity::find_by_id((channel.to_string(), workspace.to_string()))
                .one(&self.db)
                .await
                .map_err(db_error("workspace binding"))?
                .map(map::binding_from_model),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::QueryTrait;

    #[test]
    fn connection_claim_inserts_are_portable_mysql_sql() {
        let setting =
            connection_setting_insert("tenant", "key".into(), "{}".into()).build(DbBackend::MySql);
        assert_eq!(
            setting.sql,
            "INSERT INTO `settings` (`tenant`, `key`, `json`) VALUES (?, ?, ?)"
        );
        let binding = WorkspaceBinding {
            channel: "discord".into(),
            workspace: "123".into(),
            tenant: "tenant".into(),
            label: "Guild".into(),
            installed_at: Utc::now(),
        };
        let workspace = workspace_claim_insert(&binding).build(DbBackend::MySql);
        assert_eq!(workspace.sql, "INSERT INTO `workspace_bindings` (`channel`, `workspace`, `tenant`, `label`, `installed_at_ms`) VALUES (?, ?, ?, ?, ?)");
        let event = event_claim_insert("tenant", "nudge-action:uuid").build(DbBackend::MySql);
        assert_eq!(
            event.sql,
            "INSERT INTO `seen_events` (`tenant`, `message_key`, `at_ms`) VALUES (?, ?, ?)"
        );
    }

    #[test]
    fn connection_insert_errors_are_not_treated_as_success() {
        assert_eq!(connection_insert_result(Ok(1)).unwrap(), 1);
        assert!(
            connection_insert_result(Err(DbErr::Custom("database unavailable".into()))).is_err()
        );
    }

    #[test]
    fn the_scheme_picks_the_backend() {
        assert_eq!(
            backend_for("sqlite://everasync.db").unwrap(),
            OrmBackend::Sqlite
        );
        assert_eq!(backend_for("sqlite::memory:").unwrap(), OrmBackend::Sqlite);
        assert_eq!(
            backend_for("postgres://u:p@host/db").unwrap(),
            OrmBackend::Postgres
        );
        assert_eq!(
            backend_for("postgresql://u:p@host/db").unwrap(),
            OrmBackend::Postgres
        );
        // Case is not significant in a URL scheme.
        assert_eq!(
            backend_for("SQLite://everasync.db").unwrap(),
            OrmBackend::Sqlite
        );
    }

    /// MySQL is recognised either way — the difference is whether this binary
    /// can open it, and the error has to say which problem it is.
    #[test]
    fn mysql_is_recognised_and_reports_whether_it_was_built_in() {
        let result = backend_for("mysql://u:p@host/db");
        #[cfg(feature = "mysql")]
        assert_eq!(result.unwrap(), OrmBackend::MySql);
        #[cfg(not(feature = "mysql"))]
        {
            let message = result.unwrap_err().to_string();
            assert!(message.contains("`mysql` feature"), "{message}");
        }
    }

    #[test]
    fn an_unknown_scheme_is_refused_and_lists_the_real_ones() {
        let message = backend_for("mongodb://host/db").unwrap_err().to_string();
        assert!(message.contains("mongodb"), "{message}");
        assert!(message.contains("sqlite:"), "{message}");
    }

    /// A scheme error quotes only the scheme. Everything after it can carry a
    /// password, so none of it may reach the message.
    #[test]
    fn an_unknown_scheme_error_never_echoes_the_rest_of_the_url() {
        let message = backend_for("mongodb://user:hunter2@host/db")
            .unwrap_err()
            .to_string();
        assert!(
            !message.contains("hunter2"),
            "the password leaked: {message}"
        );
    }

    #[test]
    fn sqlite_urls_gain_the_flag_that_creates_the_file() {
        assert_eq!(
            sqlite_creates_its_file("sqlite://everasync.db", OrmBackend::Sqlite),
            "sqlite://everasync.db?mode=rwc"
        );
        assert_eq!(
            sqlite_creates_its_file("sqlite://everasync.db?cache=shared", OrmBackend::Sqlite),
            "sqlite://everasync.db?cache=shared&mode=rwc"
        );
        // Already said what it wants, or has no file to create.
        assert_eq!(
            sqlite_creates_its_file("sqlite://everasync.db?mode=ro", OrmBackend::Sqlite),
            "sqlite://everasync.db?mode=ro"
        );
        assert_eq!(
            sqlite_creates_its_file("sqlite::memory:", OrmBackend::Sqlite),
            "sqlite::memory:"
        );
        // Nothing else is touched.
        assert_eq!(
            sqlite_creates_its_file("postgres://u:p@host/db", OrmBackend::Postgres),
            "postgres://u:p@host/db"
        );
    }

    #[test]
    fn the_password_is_found_wherever_a_url_hides_one() {
        assert_eq!(
            password_of("postgres://user:hunter2@host:5432/db").as_deref(),
            Some("hunter2")
        );
        // An `@` inside the password: the last one separates the authority.
        assert_eq!(
            password_of("postgres://user:pa@ss@host/db").as_deref(),
            Some("pa@ss")
        );
        assert_eq!(password_of("postgres://user@host/db"), None);
        assert_eq!(password_of("sqlite://everasync.db"), None);
    }

    /// **No failure path may echo the connection string.** A driver is free to
    /// quote the URL it was handed back at us, and that URL is a secret.
    #[test]
    fn redaction_removes_both_the_url_and_the_password() {
        let url = "postgres://user:hunter2@host:5432/db";
        let message = redact(&format!("connect: failed to connect to {url}"), url);
        assert!(!message.contains("hunter2"), "{message}");
        assert!(!message.contains(url), "{message}");

        // Even when only the password is quoted, without the whole URL.
        let message = redact("connect: password authentication failed for hunter2", url);
        assert!(!message.contains("hunter2"), "{message}");
    }
}
