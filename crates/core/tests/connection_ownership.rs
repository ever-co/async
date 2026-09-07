use ever_async_core::{chrono::Utc, MemoryStorage, SqliteStorage, Storage, WorkspaceBinding};

async fn ownership(storage: &dyn Storage) {
    let binding = WorkspaceBinding {
        channel: "slack".into(),
        workspace: "T-owned".into(),
        tenant: "tenant-a".into(),
        label: "Workspace".into(),
        installed_at: Utc::now(),
    };
    storage.bind_workspace(&binding).await.unwrap();
    let takeover = WorkspaceBinding {
        tenant: "tenant-b".into(),
        ..binding.clone()
    };
    assert!(
        storage.bind_workspace(&takeover).await.is_err(),
        "another tenant must not claim an owned workspace"
    );
    assert_eq!(
        storage
            .workspace_binding("slack", "T-owned")
            .await
            .unwrap()
            .unwrap()
            .tenant,
        "tenant-a"
    );
    storage.bind_workspace(&binding).await.unwrap();
}

#[tokio::test]
async fn memory_workspace_claim_cannot_transfer_ownership() {
    ownership(&MemoryStorage::new()).await;
}

#[tokio::test]
async fn sqlite_workspace_claim_cannot_transfer_ownership() {
    ownership(&SqliteStorage::open(":memory:").unwrap()).await;
}
