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

#[tokio::test]
async fn memory_nudge_action_storage() {
    let s = Arc::new(MemoryStorage::new());
    support::nudge_actions(s.clone(), s).await;
}
#[tokio::test]
async fn sqlite_nudge_action_storage() {
    let s = Arc::new(SqliteStorage::open(":memory:").unwrap());
    support::nudge_actions(s.clone(), s).await;
}

#[tokio::test]
async fn sqlite_nudge_action_survives_reopen() {
    use ever_async_core::{chrono::Utc, Storage, StoredNudgeAction};
    let path = std::env::temp_dir().join(format!("everasync-action-{}.db", uuid::Uuid::new_v4()));
    let action = StoredNudgeAction {
        id: uuid::Uuid::new_v4().to_string(),
        tenant: "tenant".into(),
        connection_id: uuid::Uuid::new_v4().to_string(),
        connection_revision: 1,
        application_id: "123".into(),
        workspace: "456".into(),
        conversation: "789".into(),
        message_id: "101".into(),
        author_id: "102".into(),
        rewrite: "Persisted private proposal".into(),
        expires_at: Utc::now().timestamp() + 86400,
    };
    {
        let storage = SqliteStorage::open(path.to_str().unwrap()).unwrap();
        storage.save_nudge_action("tenant", &action).await.unwrap();
    }
    {
        let storage = SqliteStorage::open(path.to_str().unwrap()).unwrap();
        let restored = storage
            .get_nudge_action("tenant", &action.id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(restored.rewrite, action.rewrite);
        assert_eq!(restored.connection_id, action.connection_id);
    }
    std::fs::remove_file(path).unwrap();
}
