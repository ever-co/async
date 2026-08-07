//! Versioned, ordered, idempotent migrations.
//!
//! This replaces the ad-hoc `CREATE TABLE IF NOT EXISTS` batch plus hand-rolled
//! column-add that each hand-written backend carries. `sea-orm-migration` keeps
//! a `seaql_migrations` table, so every migration runs exactly once per
//! database and later ones run in order on top.
//!
//! ## The upgrade that matters
//!
//! An existing self-hosted `everasync.db` — written by the old hand-rolled
//! schema, possibly from before tenancy existed at all — must be **adopted**:
//! not wiped, not rejected. [`m20260101_000001_baseline`] detects the legacy
//! shape table by table and brings it forward, then records itself in
//! `seaql_migrations` so [`m20260101_000002_digest_indexes`] and everything
//! after it run cleanly against a known starting point.

mod m20260101_000001_baseline;
mod m20260101_000002_digest_indexes;

use sea_orm_migration::prelude::*;
pub use sea_orm_migration::MigratorTrait;

/// Every migration, in the order they must run.
pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20260101_000001_baseline::Migration),
            Box::new(m20260101_000002_digest_indexes::Migration),
        ]
    }
}
