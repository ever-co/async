//! The two indexes the SQLite backend never got.
//!
//! This is the drift this crate exists to end, written down. Both hand-written
//! backends describe the same tables, but `ever-async-storage-postgres` creates
//! `idx_events_tenant_at` and `idx_pending_due` while `SqliteStorage` creates
//! neither — so the digest's `events_seen` count and the restore-after-restart
//! nudge scan fall back to a table scan on SQLite and use an index on Postgres.
//! Nobody decided that; the second copy of the schema simply missed them.
//!
//! It is a separate migration rather than part of the baseline on purpose: a
//! database that already ran the baseline — including one adopted in place from
//! an existing self-hosted file — picks these up on the next start, which is
//! exactly the property versioned migrations are for.

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[derive(DeriveIden)]
enum Events {
    Table,
    Tenant,
    ReceivedAtMs,
}

#[derive(DeriveIden)]
enum PendingNudges {
    Table,
    DueAtMs,
}

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        // Serves the digest's `events_seen` count, which filters on tenant and
        // then on time — so the index leads with `tenant` like every other
        // scoped one.
        manager
            .create_index(
                Index::create()
                    .if_not_exists()
                    .name("idx_events_tenant_at")
                    .table(Events::Table)
                    .col(Events::Tenant)
                    .col(Events::ReceivedAtMs)
                    .to_owned(),
            )
            .await?;

        // Restore-after-restart reads every tenant's pending nudges in due
        // order, so this one is deliberately not tenant-scoped: boot has no
        // principal to scope by.
        manager
            .create_index(
                Index::create()
                    .if_not_exists()
                    .name("idx_pending_due")
                    .table(PendingNudges::Table)
                    .col(PendingNudges::DueAtMs)
                    .to_owned(),
            )
            .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        for (name, table) in [
            ("idx_events_tenant_at", Events::Table.into_iden()),
            ("idx_pending_due", PendingNudges::Table.into_iden()),
        ] {
            manager
                .drop_index(Index::drop().name(name).table(table).to_owned())
                .await?;
        }
        Ok(())
    }
}
