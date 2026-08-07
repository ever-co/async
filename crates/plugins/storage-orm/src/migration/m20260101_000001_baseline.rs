//! Baseline: the whole schema, plus adoption of a database written by the old
//! hand-rolled backends.
//!
//! Three shapes of database arrive here and all three must end up identical:
//!
//! 1. **Empty** — every table is created.
//! 2. **Pre-tenancy** — a self-hosted `everasync.db` from before tenancy
//!    existed. Its tables have no `tenant` column at all. They are brought
//!    forward, and every existing row becomes [`DEFAULT_TENANT`]'s: that
//!    install *is* the default tenant, so nothing is lost and nothing moves.
//! 3. **Current** — already tenant-scoped, written by `SqliteStorage` or
//!    `ever-async-storage-postgres`. Nothing is touched; the tables are adopted
//!    exactly as they are, so the two implementations can run against the same
//!    database and a deployment can switch back.
//!
//! Whichever it was, this migration then records itself in `seaql_migrations`,
//! which is what lets every later migration assume a known starting point.
//!
//! ## Why four tables are rebuilt rather than altered
//!
//! `tenant` has to join the PRIMARY KEY of `seen_events`, `policies`,
//! `settings` and `pending_nudges`. Adding the column alone would leave
//! `settings` keyed on `key`, so the whole deployment would share **one**
//! charter row and one tenant's policy would overwrite another's. SQLite cannot
//! alter a primary key at all, so each of the four is rebuilt: new table, every
//! row copied into `DEFAULT_TENANT`, drop, rename.
//!
//! `events`, `nudges` and `contexts` have no primary key in any backend, so
//! they only need the column added — no copy, no rewrite of a potentially large
//! table.
//!
//! ## Column widths
//!
//! Any column that takes part in a primary key or an index is `varchar(255)`;
//! everything else is `text`. That is a MySQL constraint leaking one level —
//! MySQL refuses to index a `TEXT` column without a prefix length — and 255 is
//! far beyond the platform ids, slugs and message keys that go in those
//! columns. An adopted database keeps whatever types it already had; Postgres
//! and SQLite treat the two the same way.

use ever_async_core::DEFAULT_TENANT;
use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

/// Suffix for the transient table a rebuild copies into.
const UPGRADE_SUFFIX: &str = "__orm_upgrade";

/// Width of every key and indexed column. See the module docs.
const KEY_LEN: u32 = 255;

// ─── Identifiers ──────────────────────────────────────────────────────────
//
// Deliberately declared here rather than reused from `crate::entity`: a
// migration is a historical record of what ran, and must not change meaning
// because an entity was later renamed. `tests/schema.rs` reads every column
// back through the entities, which is what keeps the two honest.

#[derive(DeriveIden)]
enum Tenants {
    Table,
    Id,
    Slug,
    DisplayName,
    CreatedAtMs,
}

#[derive(DeriveIden)]
enum Memberships {
    Table,
    UserId,
    Tenant,
    TenantName,
    Roles,
}

#[derive(DeriveIden)]
enum WorkspaceBindings {
    Table,
    Channel,
    Workspace,
    Tenant,
    Label,
    InstalledAtMs,
}

#[derive(DeriveIden)]
enum Events {
    Table,
    Tenant,
    Channel,
    Conversation,
    MessageId,
    ThreadRoot,
    AuthorId,
    IsEdit,
    ReceivedAtMs,
}

#[derive(DeriveIden)]
enum SeenEvents {
    Table,
    Tenant,
    MessageKey,
    AtMs,
}

#[derive(DeriveIden)]
enum Policies {
    Table,
    Tenant,
    Channel,
    Conversation,
    Json,
}

#[derive(DeriveIden)]
enum Settings {
    Table,
    Tenant,
    Key,
    Json,
}

#[derive(DeriveIden)]
enum PendingNudges {
    Table,
    Tenant,
    MessageKey,
    Json,
    DueAtMs,
}

#[derive(DeriveIden)]
enum Nudges {
    Table,
    Tenant,
    MessageKey,
    AuthorId,
    AtMs,
}

#[derive(DeriveIden)]
enum Contexts {
    Table,
    Tenant,
    MessageKey,
    Items,
    AtMs,
}

// ─── Table definitions ────────────────────────────────────────────────────
//
// Each takes the table to build, so the same definition serves both the real
// table and the temporary one a legacy rebuild copies into. One definition per
// table, used twice — the whole point of this crate applied to itself.

fn seen_events_table<T: IntoTableRef>(table: T) -> TableCreateStatement {
    Table::create()
        .table(table)
        .col(
            ColumnDef::new(SeenEvents::Tenant)
                .string_len(KEY_LEN)
                .not_null(),
        )
        .col(
            ColumnDef::new(SeenEvents::MessageKey)
                .string_len(KEY_LEN)
                .not_null(),
        )
        .col(ColumnDef::new(SeenEvents::AtMs).big_integer().not_null())
        .primary_key(
            Index::create()
                .col(SeenEvents::Tenant)
                .col(SeenEvents::MessageKey),
        )
        .to_owned()
}

fn policies_table<T: IntoTableRef>(table: T) -> TableCreateStatement {
    Table::create()
        .table(table)
        .col(
            ColumnDef::new(Policies::Tenant)
                .string_len(KEY_LEN)
                .not_null(),
        )
        .col(
            ColumnDef::new(Policies::Channel)
                .string_len(KEY_LEN)
                .not_null(),
        )
        .col(
            ColumnDef::new(Policies::Conversation)
                .string_len(KEY_LEN)
                .not_null(),
        )
        .col(ColumnDef::new(Policies::Json).text().not_null())
        .primary_key(
            Index::create()
                .col(Policies::Tenant)
                .col(Policies::Channel)
                .col(Policies::Conversation),
        )
        .to_owned()
}

fn settings_table<T: IntoTableRef>(table: T) -> TableCreateStatement {
    Table::create()
        .table(table)
        .col(
            ColumnDef::new(Settings::Tenant)
                .string_len(KEY_LEN)
                .not_null(),
        )
        .col(ColumnDef::new(Settings::Key).string_len(KEY_LEN).not_null())
        .col(ColumnDef::new(Settings::Json).text().not_null())
        .primary_key(Index::create().col(Settings::Tenant).col(Settings::Key))
        .to_owned()
}

fn pending_nudges_table<T: IntoTableRef>(table: T) -> TableCreateStatement {
    Table::create()
        .table(table)
        .col(
            ColumnDef::new(PendingNudges::Tenant)
                .string_len(KEY_LEN)
                .not_null(),
        )
        .col(
            ColumnDef::new(PendingNudges::MessageKey)
                .string_len(KEY_LEN)
                .not_null(),
        )
        .col(ColumnDef::new(PendingNudges::Json).text().not_null())
        .col(
            ColumnDef::new(PendingNudges::DueAtMs)
                .big_integer()
                .not_null(),
        )
        .primary_key(
            Index::create()
                .col(PendingNudges::Tenant)
                .col(PendingNudges::MessageKey),
        )
        .to_owned()
}

/// The four tables whose PRIMARY KEY has to gain `tenant`, paired with the
/// columns a pre-tenancy version of them holds — which is exactly what a
/// rebuild copies across.
type Rebuild = (
    &'static str,
    fn(TableRef) -> TableCreateStatement,
    &'static [&'static str],
);

fn rebuildable() -> [Rebuild; 4] {
    [
        (
            "seen_events",
            seen_events_table::<TableRef>,
            &["message_key", "at_ms"],
        ),
        (
            "policies",
            policies_table::<TableRef>,
            &["channel", "conversation", "json"],
        ),
        ("settings", settings_table::<TableRef>, &["key", "json"]),
        (
            "pending_nudges",
            pending_nudges_table::<TableRef>,
            &["message_key", "json", "due_at_ms"],
        ),
    ]
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    /// Force a transaction even where the backend would not use one by
    /// default.
    ///
    /// SQLite is the case that matters: it is where the in-place upgrade of a
    /// real self-hosted file happens, its DDL *is* transactional, and a crash
    /// half way through a rebuild would otherwise leave a dropped table and no
    /// replacement. MySQL commits DDL implicitly and cannot honour this; there
    /// the rebuild is best-effort, which is why the temporary table is dropped
    /// defensively before each one.
    fn use_transaction(&self) -> Option<bool> {
        Some(true)
    }

    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        adopt_legacy_tables(manager).await?;
        create_tables(manager).await?;
        create_indexes(manager).await?;
        Ok(())
    }

    /// Deliberately not reversible.
    ///
    /// Rolling this back means dropping every table in the product, including
    /// the rows an adopted self-hosted database brought with it. There is no
    /// safe automatic answer, so it refuses rather than guessing.
    async fn down(&self, _manager: &SchemaManager) -> Result<(), DbErr> {
        Err(DbErr::Migration(
            "the baseline is not reversible: rolling it back would drop every table, \
             including the rows adopted from an existing database"
                .to_owned(),
        ))
    }
}

/// Bring any pre-tenancy table forward. A table that is absent, or already has
/// `tenant`, is left completely alone.
async fn adopt_legacy_tables(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    for (name, define, legacy_columns) in rebuildable() {
        if !is_pre_tenancy(manager, name).await? {
            continue;
        }
        rebuild_with_tenant(manager, name, define, legacy_columns).await?;
    }

    // The append-only logs keep their rows in place: no primary key to change,
    // so the column is simply added and every existing row defaults into the
    // tenant this install has always implicitly been.
    for name in ["events", "nudges", "contexts"] {
        if !is_pre_tenancy(manager, name).await? {
            continue;
        }

        // The pre-tenancy `idx_events_thread` indexes the same name over
        // different columns and would survive a later `CREATE INDEX IF NOT
        // EXISTS`, leaving scoped queries to scan every tenant's rows. Drop it
        // so the tenant-leading one below actually gets created.
        if manager.has_index(name, LEGACY_EVENTS_INDEX).await? {
            manager
                .drop_index(
                    Index::drop()
                        .name(LEGACY_EVENTS_INDEX)
                        .table(Alias::new(name))
                        .to_owned(),
                )
                .await?;
        }

        manager
            .alter_table(
                Table::alter()
                    .table(Alias::new(name))
                    .add_column(
                        // The three tables spell it identically; `Events::Tenant`
                        // would be the same string. Naming it once keeps the loop
                        // over one ident type.
                        ColumnDef::new(Alias::new("tenant"))
                            .string_len(KEY_LEN)
                            .not_null()
                            .default(DEFAULT_TENANT),
                    )
                    .to_owned(),
            )
            .await?;

        tracing::info!(
            table = name,
            tenant = DEFAULT_TENANT,
            "adopted a pre-tenancy table; existing rows kept in the default tenant"
        );
    }

    Ok(())
}

/// The one index a pre-tenancy database shipped with.
const LEGACY_EVENTS_INDEX: &str = "idx_events_thread";

/// Does this table exist *and* predate tenancy?
///
/// Both halves matter: absent means "create it fresh", and present-with-tenant
/// means "adopt it untouched". Only present-without-tenant needs work.
async fn is_pre_tenancy(manager: &SchemaManager<'_>, table: &str) -> Result<bool, DbErr> {
    if !manager.has_table(table).await? {
        return Ok(false);
    }
    Ok(!manager.has_column(table, "tenant").await?)
}

/// Rebuild one pre-tenancy table with `tenant` at the front of its primary key,
/// carrying every existing row into [`DEFAULT_TENANT`].
async fn rebuild_with_tenant(
    manager: &SchemaManager<'_>,
    name: &str,
    define: fn(TableRef) -> TableCreateStatement,
    legacy_columns: &[&str],
) -> Result<(), DbErr> {
    let original = Alias::new(name);
    let temporary = Alias::new(format!("{name}{UPGRADE_SUFFIX}"));

    // A previous run that died between creating this and renaming it would
    // otherwise block the rebuild. Only reachable on MySQL, whose DDL cannot be
    // rolled back.
    manager
        .drop_table(
            Table::drop()
                .table(temporary.clone())
                .if_exists()
                .to_owned(),
        )
        .await?;
    manager
        .create_table(define(temporary.clone().into_table_ref()))
        .await?;

    // `SELECT 'default', <legacy columns>` — the tenant is a constant because
    // every row in a pre-tenancy database belongs to the one implicit tenant.
    let mut columns: Vec<Alias> = vec![Alias::new("tenant")];
    columns.extend(legacy_columns.iter().map(|c| Alias::new(*c)));
    let mut source = Query::select();
    source.expr(Expr::val(DEFAULT_TENANT));
    for column in legacy_columns {
        source.column(Alias::new(*column));
    }
    source.from(original.clone());

    let copy = Query::insert()
        .into_table(temporary.clone())
        .columns(columns)
        .select_from(source.to_owned())
        .map_err(|e| DbErr::Migration(format!("copy {name} into the tenant-scoped shape: {e}")))?
        .to_owned();
    manager.execute(copy).await?;

    manager
        .drop_table(Table::drop().table(original.clone()).to_owned())
        .await?;
    manager
        .rename_table(Table::rename().table(temporary, original).to_owned())
        .await?;

    tracing::info!(
        table = name,
        tenant = DEFAULT_TENANT,
        "rebuilt a pre-tenancy table with a tenant-scoped primary key; existing rows kept in \
         the default tenant"
    );
    Ok(())
}

/// Create every table at the current schema. A table that already exists — a
/// freshly adopted one included — is left as it is.
async fn create_tables(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_table(
            Table::create()
                .table(Tenants::Table)
                .if_not_exists()
                .col(
                    ColumnDef::new(Tenants::Id)
                        .string_len(KEY_LEN)
                        .not_null()
                        .primary_key(),
                )
                .col(
                    ColumnDef::new(Tenants::Slug)
                        .string_len(KEY_LEN)
                        .not_null()
                        .unique_key(),
                )
                .col(ColumnDef::new(Tenants::DisplayName).text().not_null())
                .col(
                    ColumnDef::new(Tenants::CreatedAtMs)
                        .big_integer()
                        .not_null(),
                )
                .to_owned(),
        )
        .await?;

    manager
        .create_table(
            Table::create()
                .table(Memberships::Table)
                .if_not_exists()
                .col(
                    ColumnDef::new(Memberships::UserId)
                        .string_len(KEY_LEN)
                        .not_null(),
                )
                .col(
                    ColumnDef::new(Memberships::Tenant)
                        .string_len(KEY_LEN)
                        .not_null(),
                )
                .col(ColumnDef::new(Memberships::TenantName).text().not_null())
                .col(ColumnDef::new(Memberships::Roles).text().not_null())
                .primary_key(
                    Index::create()
                        .col(Memberships::UserId)
                        .col(Memberships::Tenant),
                )
                .to_owned(),
        )
        .await?;

    manager
        .create_table(
            Table::create()
                .table(WorkspaceBindings::Table)
                .if_not_exists()
                .col(
                    ColumnDef::new(WorkspaceBindings::Channel)
                        .string_len(KEY_LEN)
                        .not_null(),
                )
                .col(
                    ColumnDef::new(WorkspaceBindings::Workspace)
                        .string_len(KEY_LEN)
                        .not_null(),
                )
                .col(
                    ColumnDef::new(WorkspaceBindings::Tenant)
                        .string_len(KEY_LEN)
                        .not_null(),
                )
                .col(
                    ColumnDef::new(WorkspaceBindings::Label)
                        .text()
                        .not_null()
                        .default(""),
                )
                .col(
                    ColumnDef::new(WorkspaceBindings::InstalledAtMs)
                        .big_integer()
                        .not_null(),
                )
                .primary_key(
                    Index::create()
                        .col(WorkspaceBindings::Channel)
                        .col(WorkspaceBindings::Workspace),
                )
                .to_owned(),
        )
        .await?;

    manager
        .create_table(
            Table::create()
                .table(Events::Table)
                .if_not_exists()
                .col(
                    ColumnDef::new(Events::Tenant)
                        .string_len(KEY_LEN)
                        .not_null()
                        .default(DEFAULT_TENANT),
                )
                .col(
                    ColumnDef::new(Events::Channel)
                        .string_len(KEY_LEN)
                        .not_null(),
                )
                .col(
                    ColumnDef::new(Events::Conversation)
                        .string_len(KEY_LEN)
                        .not_null(),
                )
                .col(ColumnDef::new(Events::MessageId).text().not_null())
                .col(ColumnDef::new(Events::ThreadRoot).text().null())
                .col(
                    ColumnDef::new(Events::AuthorId)
                        .string_len(KEY_LEN)
                        .not_null(),
                )
                .col(
                    ColumnDef::new(Events::IsEdit)
                        .boolean()
                        .not_null()
                        .default(false),
                )
                .col(
                    ColumnDef::new(Events::ReceivedAtMs)
                        .big_integer()
                        .not_null(),
                )
                .to_owned(),
        )
        .await?;

    manager
        .create_table(
            seen_events_table(SeenEvents::Table)
                .if_not_exists()
                .to_owned(),
        )
        .await?;
    manager
        .create_table(policies_table(Policies::Table).if_not_exists().to_owned())
        .await?;
    manager
        .create_table(settings_table(Settings::Table).if_not_exists().to_owned())
        .await?;
    manager
        .create_table(
            pending_nudges_table(PendingNudges::Table)
                .if_not_exists()
                .to_owned(),
        )
        .await?;

    manager
        .create_table(
            Table::create()
                .table(Nudges::Table)
                .if_not_exists()
                .col(
                    ColumnDef::new(Nudges::Tenant)
                        .string_len(KEY_LEN)
                        .not_null()
                        .default(DEFAULT_TENANT),
                )
                .col(ColumnDef::new(Nudges::MessageKey).text().not_null())
                .col(ColumnDef::new(Nudges::AuthorId).text().not_null())
                .col(ColumnDef::new(Nudges::AtMs).big_integer().not_null())
                .to_owned(),
        )
        .await?;

    manager
        .create_table(
            Table::create()
                .table(Contexts::Table)
                .if_not_exists()
                .col(
                    ColumnDef::new(Contexts::Tenant)
                        .string_len(KEY_LEN)
                        .not_null()
                        .default(DEFAULT_TENANT),
                )
                .col(ColumnDef::new(Contexts::MessageKey).text().not_null())
                .col(ColumnDef::new(Contexts::Items).big_integer().not_null())
                .col(ColumnDef::new(Contexts::AtMs).big_integer().not_null())
                .to_owned(),
        )
        .await?;

    Ok(())
}

/// Indexes over the scoped tables. **`tenant` leads every one of them**, so a
/// scoped query is answered from an index over one tenant's rows instead of
/// scanning the table and filtering afterwards: isolation and the query plan
/// come from the same column.
///
/// The names match the ones both hand-written backends use, so this crate
/// adopts their indexes rather than building a second set beside them.
async fn create_indexes(manager: &SchemaManager<'_>) -> Result<(), DbErr> {
    manager
        .create_index(
            Index::create()
                .if_not_exists()
                .name(LEGACY_EVENTS_INDEX)
                .table(Events::Table)
                .col(Events::Tenant)
                .col(Events::Channel)
                .col(Events::Conversation)
                .col(Events::AuthorId)
                .col(Events::ReceivedAtMs)
                .to_owned(),
        )
        .await?;

    manager
        .create_index(
            Index::create()
                .if_not_exists()
                .name("idx_nudges_tenant_at")
                .table(Nudges::Table)
                .col(Nudges::Tenant)
                .col(Nudges::AtMs)
                .to_owned(),
        )
        .await?;

    manager
        .create_index(
            Index::create()
                .if_not_exists()
                .name("idx_contexts_tenant_at")
                .table(Contexts::Table)
                .col(Contexts::Tenant)
                .col(Contexts::AtMs)
                .to_owned(),
        )
        .await?;

    manager
        .create_index(
            Index::create()
                .if_not_exists()
                .name("idx_bindings_tenant")
                .table(WorkspaceBindings::Table)
                .col(WorkspaceBindings::Tenant)
                .to_owned(),
        )
        .await?;

    Ok(())
}
