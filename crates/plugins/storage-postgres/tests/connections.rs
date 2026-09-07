use ever_async_storage_postgres::PostgresStorage;
use std::sync::Arc;
#[path = "../../../core/tests/support/connections.rs"]
mod support;
#[tokio::test]
#[ignore = "requires a disposable EVERASYNC_TEST_PG_URL database"]
async fn postgres_connection_contract_and_workspace_race() {
    let url = std::env::var("EVERASYNC_TEST_PG_URL")
        .expect("set EVERASYNC_TEST_PG_URL to a disposable test database");
    let storage = Arc::new(PostgresStorage::connect(&url).await.unwrap());
    support::contract(storage.clone()).await;
    support::concurrent_claim(storage.clone()).await;
    support::leases(storage.clone()).await;
    support::shared_cas(storage.clone(), storage.clone()).await;
    support::identify_permits(storage.clone(), storage.clone()).await;
    support::nudge_actions(storage.clone(), storage).await;
}
