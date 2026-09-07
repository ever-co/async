use ever_async_storage_orm::OrmStorage;
use std::sync::Arc;
#[path = "../../../core/tests/support/connections.rs"]
mod support;
#[tokio::test]
async fn orm_sqlite_connection_contract() {
    support::contract(Arc::new(
        OrmStorage::connect("sqlite::memory:").await.unwrap(),
    ))
    .await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn orm_sqlite_atomic_workspace_race() {
    support::concurrent_claim(Arc::new(
        OrmStorage::connect("sqlite::memory:").await.unwrap(),
    ))
    .await;
}
#[tokio::test]
async fn orm_sqlite_lease_contract() {
    support::leases(Arc::new(
        OrmStorage::connect("sqlite::memory:").await.unwrap(),
    ))
    .await;
}
#[tokio::test]
async fn orm_sqlite_connection_revision_cas() {
    let storage = Arc::new(OrmStorage::connect("sqlite::memory:").await.unwrap());
    support::shared_cas(storage.clone(), storage).await;
}

#[tokio::test]
#[ignore = "requires a disposable EVERASYNC_TEST_PG_URL database"]
async fn orm_postgres_connection_contract_and_workspace_race() {
    let url = std::env::var("EVERASYNC_TEST_PG_URL")
        .expect("set EVERASYNC_TEST_PG_URL to a disposable test database");
    let storage = Arc::new(OrmStorage::connect(&url).await.unwrap());
    support::contract(storage.clone()).await;
    support::concurrent_claim(storage.clone()).await;
    support::leases(storage).await;
}

#[tokio::test]
#[ignore = "requires a disposable EVERASYNC_TEST_PG_URL database"]
async fn postgres_adapters_share_revision_and_lease_cas() {
    let url = std::env::var("EVERASYNC_TEST_PG_URL")
        .expect("set EVERASYNC_TEST_PG_URL to a disposable test database");
    let orm = Arc::new(OrmStorage::connect(&url).await.unwrap());
    let hand = Arc::new(
        ever_async_storage_postgres::PostgresStorage::connect(&url)
            .await
            .unwrap(),
    );
    support::shared_cas(orm, hand).await;
}

#[tokio::test]
async fn orm_sqlite_discord_identify_permit() {
    let s = Arc::new(OrmStorage::connect("sqlite::memory:").await.unwrap());
    support::identify_permits(s.clone(), s).await;
}

#[tokio::test]
#[ignore = "requires a disposable EVERASYNC_TEST_PG_URL database"]
async fn postgres_adapters_share_discord_identify_permit() {
    let url = std::env::var("EVERASYNC_TEST_PG_URL")
        .expect("set EVERASYNC_TEST_PG_URL to a disposable test database");
    let orm = Arc::new(OrmStorage::connect(&url).await.unwrap());
    let hand = Arc::new(
        ever_async_storage_postgres::PostgresStorage::connect(&url)
            .await
            .unwrap(),
    );
    support::identify_permits(orm, hand).await;
}

#[tokio::test]
async fn orm_sqlite_nudge_action_storage() {
    let s = Arc::new(OrmStorage::connect("sqlite::memory:").await.unwrap());
    support::nudge_actions(s.clone(), s).await;
}

#[tokio::test]
#[ignore = "requires a disposable EVERASYNC_TEST_PG_URL database"]
async fn postgres_adapters_share_nudge_action_storage() {
    let url = std::env::var("EVERASYNC_TEST_PG_URL")
        .expect("set EVERASYNC_TEST_PG_URL to a disposable test database");
    let orm = Arc::new(OrmStorage::connect(&url).await.unwrap());
    let hand = Arc::new(
        ever_async_storage_postgres::PostgresStorage::connect(&url)
            .await
            .unwrap(),
    );
    support::nudge_actions(orm, hand).await;
}
