use ever_async_core::{MemoryStorage, SqliteStorage};
use std::sync::Arc;
#[path = "support/connections.rs"]
mod support;
#[tokio::test]
async fn memory_connection_contract() {
    support::contract(Arc::new(MemoryStorage::new())).await;
}
#[tokio::test]
async fn sqlite_connection_contract() {
    support::contract(Arc::new(SqliteStorage::open(":memory:").unwrap())).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn memory_atomic_workspace_race() {
    support::concurrent_claim(Arc::new(MemoryStorage::new())).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn sqlite_atomic_workspace_race() {
    support::concurrent_claim(Arc::new(SqliteStorage::open(":memory:").unwrap())).await;
}
#[tokio::test]
async fn memory_lease_contract() {
    support::leases(Arc::new(MemoryStorage::new())).await;
}
#[tokio::test]
async fn sqlite_lease_contract() {
    support::leases(Arc::new(SqliteStorage::open(":memory:").unwrap())).await;
}
#[tokio::test]
async fn memory_connection_revision_cas() {
    let storage = Arc::new(MemoryStorage::new());
    support::shared_cas(storage.clone(), storage).await;
}
#[tokio::test]
async fn sqlite_connection_revision_cas() {
    let storage = Arc::new(SqliteStorage::open(":memory:").unwrap());
    support::shared_cas(storage.clone(), storage).await;
}

#[tokio::test]
async fn memory_discord_identify_permit() {
    let s = Arc::new(MemoryStorage::new());
    support::identify_permits(s.clone(), s).await;
}
#[tokio::test]
async fn sqlite_discord_identify_permit() {
    let s = Arc::new(SqliteStorage::open(":memory:").unwrap());
    support::identify_permits(s.clone(), s).await;
}
