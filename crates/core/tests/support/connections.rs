use ever_async_core::{
    chrono::Utc, ConnectionCipher, ConnectionSecrets, Storage, Tenant, TenantConnection,
    WorkspaceBinding,
};
use std::{collections::BTreeMap, sync::Arc};

pub async fn contract(storage: Arc<dyn Storage>) {
    let suffix = uuid::Uuid::new_v4().simple().to_string();
    let tenant = format!("owner-{suffix}");
    let other = format!("other-{suffix}");
    let customer = Tenant {
        id: tenant.clone(),
        slug: tenant.clone(),
        display_name: "Owner".into(),
        created_at: Utc::now(),
    };
    let member = storage
        .create_owned_tenant(&customer, "owner-user")
        .await
        .unwrap();
    assert_eq!(member.tenant, tenant);
    assert!(storage
        .list_tenants_for_user("owner-user")
        .await
        .unwrap()
        .iter()
        .any(|m| m.tenant == tenant));
    assert!(storage
        .create_owned_tenant(&customer, "intruder")
        .await
        .is_err());
    assert!(storage
        .list_tenants_for_user("intruder")
        .await
        .unwrap()
        .is_empty());
    let cipher =
        ConnectionCipher::from_base64("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let secrets = ConnectionSecrets::new(BTreeMap::from([(
        "bot_token".into(),
        "opaque-test-secret".into(),
    )]));
    let id = uuid::Uuid::new_v4().to_string();
    let workspace = format!("T-{suffix}");
    let record = TenantConnection {
        id: id.clone(),
        tenant: tenant.clone(),
        provider: "slack".into(),
        label: "One".into(),
        enabled: true,
        settings: serde_json::json!({}),
        workspace: Some(workspace.clone()),
        revision: 1,
        encrypted_secrets: cipher.encrypt(&tenant, &id, "slack", &secrets).unwrap(),
    };
    let binding = WorkspaceBinding {
        channel: "slack".into(),
        workspace: workspace.clone(),
        tenant: tenant.clone(),
        label: "Team".into(),
        installed_at: Utc::now(),
    };
    assert!(storage
        .save_connection(&tenant, &record, None, Some(&binding))
        .await
        .unwrap());
    assert!(storage.get_connection(&other, &id).await.unwrap().is_none());
    assert!(storage.list_connections(&other).await.unwrap().is_empty());
    assert_eq!(
        cipher
            .decrypt(&storage.get_connection(&tenant, &id).await.unwrap().unwrap())
            .unwrap()
            .get("bot_token"),
        Some("opaque-test-secret")
    );
    let stolen = TenantConnection {
        id: uuid::Uuid::new_v4().to_string(),
        tenant: other.clone(),
        ..record.clone()
    };
    let stolen_binding = WorkspaceBinding {
        tenant: other.clone(),
        ..binding.clone()
    };
    assert!(!storage
        .save_connection(&other, &stolen, None, Some(&stolen_binding))
        .await
        .unwrap());
    assert!(
        storage
            .get_connection(&other, &stolen.id)
            .await
            .unwrap()
            .is_none(),
        "failed binding must roll back the connection row"
    );
    assert!(!storage
        .save_connection(&tenant, &record, None, None)
        .await
        .unwrap());
    let next = TenantConnection {
        revision: 2,
        label: "Updated".into(),
        ..record.clone()
    };
    assert!(storage
        .save_connection(&tenant, &next, Some(1), Some(&binding))
        .await
        .unwrap());
    let stale_binding = WorkspaceBinding {
        workspace: format!("unused-{suffix}"),
        ..binding.clone()
    };
    let stale = TenantConnection {
        workspace: Some(stale_binding.workspace.clone()),
        ..next.clone()
    };
    assert!(!storage
        .save_connection(&tenant, &stale, Some(1), Some(&stale_binding))
        .await
        .unwrap());
    assert!(
        storage
            .workspace_binding("slack", &stale_binding.workspace)
            .await
            .unwrap()
            .is_none(),
        "stale CAS must not claim a workspace"
    );
    assert_eq!(
        storage
            .get_connection(&tenant, &id)
            .await
            .unwrap()
            .unwrap()
            .label,
        "Updated"
    );
    let mut disabled = next.clone();
    disabled.revision = 3;
    disabled.enabled = false;
    assert!(storage
        .save_connection(&tenant, &disabled, Some(2), None)
        .await
        .unwrap());
    assert!(!storage.find_connection(&id).await.unwrap().unwrap().enabled);
    assert!(storage
        .save_connection(&other, &next, Some(1), None)
        .await
        .is_err());
}

pub async fn concurrent_claim(storage: Arc<dyn Storage>) {
    let cipher =
        ConnectionCipher::from_base64("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let workspace = uuid::Uuid::new_v4().to_string();
    let mut tasks = Vec::new();
    for tenant in ["race-a", "race-b"] {
        let id = uuid::Uuid::new_v4().to_string();
        let binding = WorkspaceBinding {
            channel: "slack".into(),
            workspace: workspace.clone(),
            tenant: tenant.into(),
            label: "Race".into(),
            installed_at: Utc::now(),
        };
        let record = TenantConnection {
            id: id.clone(),
            tenant: tenant.into(),
            provider: "slack".into(),
            label: "Race".into(),
            enabled: true,
            settings: serde_json::json!({}),
            workspace: Some(workspace.clone()),
            revision: 1,
            encrypted_secrets: cipher
                .encrypt(tenant, &id, "slack", &ConnectionSecrets::default())
                .unwrap(),
        };
        let storage = storage.clone();
        tasks.push(tokio::spawn(async move {
            storage
                .save_connection(tenant, &record, None, Some(&binding))
                .await
        }));
    }
    let mut winners = 0;
    for task in tasks {
        if task.await.unwrap().unwrap() {
            winners += 1;
        }
    }
    assert_eq!(
        winners, 1,
        "exactly one competing tenant owns the workspace"
    );
}

pub async fn leases(storage: Arc<dyn Storage>) {
    let cipher =
        ConnectionCipher::from_base64("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let id = uuid::Uuid::new_v4().to_string();
    let record = TenantConnection {
        id: id.clone(),
        tenant: "leases".into(),
        provider: "discord".into(),
        label: "Lease".into(),
        enabled: true,
        settings: serde_json::json!({}),
        workspace: None,
        revision: 1,
        encrypted_secrets: cipher
            .encrypt("leases", &id, "discord", &ConnectionSecrets::default())
            .unwrap(),
    };
    assert!(storage
        .save_connection("leases", &record, None, None)
        .await
        .unwrap());
    assert!(!storage
        .try_acquire_connection_lease("other", &id, "a", 100, 130)
        .await
        .unwrap());
    assert!(storage
        .try_acquire_connection_lease("leases", &id, "a", 100, 130)
        .await
        .unwrap());
    assert!(!storage
        .try_acquire_connection_lease("leases", &id, "b", 110, 140)
        .await
        .unwrap());
    assert!(storage
        .try_acquire_connection_lease("leases", &id, "a", 110, 140)
        .await
        .unwrap());
    storage
        .release_connection_lease("leases", &id, "b")
        .await
        .unwrap();
    assert!(!storage
        .try_acquire_connection_lease("leases", &id, "b", 120, 150)
        .await
        .unwrap());
    assert!(storage
        .try_acquire_connection_lease("leases", &id, "b", 141, 171)
        .await
        .unwrap());
    storage
        .release_connection_lease("leases", &id, "a")
        .await
        .unwrap();
    assert!(!storage
        .try_acquire_connection_lease("leases", &id, "a", 150, 180)
        .await
        .unwrap());
    storage
        .release_connection_lease("leases", &id, "b")
        .await
        .unwrap();
    let mut tasks = Vec::new();
    for holder in ["x", "y"] {
        let (storage, id) = (storage.clone(), id.clone());
        tasks.push(tokio::spawn(async move {
            storage
                .try_acquire_connection_lease("leases", &id, holder, 200, 230)
                .await
                .unwrap()
        }));
    }
    let mut wins = 0;
    for task in tasks {
        if task.await.unwrap() {
            wins += 1;
        }
    }
    assert_eq!(wins, 1);
    let disabled = TenantConnection {
        enabled: false,
        revision: 2,
        ..record
    };
    assert!(storage
        .save_connection("leases", &disabled, Some(1), None)
        .await
        .unwrap());
    assert!(!storage
        .try_acquire_connection_lease("leases", &id, "z", 250, 280)
        .await
        .unwrap());
    assert!(storage
        .try_acquire_connection_lease("leases", &id, "z", 100, 500)
        .await
        .is_err());
}

pub async fn shared_cas(first: Arc<dyn Storage>, second: Arc<dyn Storage>) {
    let id = uuid::Uuid::new_v4().to_string();
    let cipher =
        ConnectionCipher::from_base64("AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA=").unwrap();
    let record = TenantConnection {
        id: id.clone(),
        tenant: "shared-cas".into(),
        provider: "discord".into(),
        label: "Before".into(),
        enabled: true,
        settings: serde_json::json!({}),
        workspace: None,
        revision: 1,
        encrypted_secrets: cipher
            .encrypt("shared-cas", &id, "discord", &ConnectionSecrets::default())
            .unwrap(),
    };
    assert!(first
        .save_connection("shared-cas", &record, None, None)
        .await
        .unwrap());
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut jobs = Vec::new();
    for (storage, label) in [(first.clone(), "first"), (second.clone(), "second")] {
        let record = TenantConnection {
            label: label.into(),
            revision: 2,
            ..record.clone()
        };
        let barrier = barrier.clone();
        jobs.push(tokio::spawn(async move {
            barrier.wait().await;
            storage
                .save_connection("shared-cas", &record, Some(1), None)
                .await
                .unwrap()
        }));
    }
    let mut winners = 0;
    for job in jobs {
        if job.await.unwrap() {
            winners += 1;
        }
    }
    assert_eq!(winners, 1, "all adapters must honor the same revision CAS");
    let barrier = Arc::new(tokio::sync::Barrier::new(2));
    let mut jobs = Vec::new();
    for (storage, holder) in [(first, "first"), (second, "second")] {
        let (barrier, id) = (barrier.clone(), id.clone());
        jobs.push(tokio::spawn(async move {
            barrier.wait().await;
            storage
                .try_acquire_connection_lease("shared-cas", &id, holder, 100, 130)
                .await
                .unwrap()
        }));
    }
    let mut winners = 0;
    for job in jobs {
        if job.await.unwrap() {
            winners += 1;
        }
    }
    assert_eq!(winners, 1, "all adapters must share one renewable lease");
}

pub async fn identify_permits(first: Arc<dyn Storage>, second: Arc<dyn Storage>) {
    let id = (uuid::Uuid::new_v4().as_u128() as u64).to_string();
    assert!(first.claim_discord_identify(&id, 100).await.unwrap());
    assert!(!second.claim_discord_identify(&id, 100).await.unwrap());
    assert!(!second.claim_discord_identify(&id, 105).await.unwrap());
    assert!(second.claim_discord_identify(&id, 106).await.unwrap());
    assert!(
        !first.claim_discord_identify(&id, 104).await.unwrap(),
        "backward clock must not reset pacing"
    );
    assert!(first.claim_discord_identify(&id, 112).await.unwrap());
    let other = (uuid::Uuid::new_v4().as_u128() as u64).to_string();
    assert!(
        second.claim_discord_identify(&other, 100).await.unwrap(),
        "independent bot applications must not throttle each other"
    );
    for invalid in ["", "0", "01", "-1", "1.0", "one", "18446744073709551616"] {
        assert!(first.claim_discord_identify(invalid, 100).await.is_err());
    }
    assert!(first.claim_discord_identify(&id, -1).await.is_err());
    assert!(first.claim_discord_identify(&id, i64::MAX).await.is_err());
    let fresh = (uuid::Uuid::new_v4().as_u128() as u64).to_string();
    for application_id in [id, fresh] {
        let barrier = Arc::new(tokio::sync::Barrier::new(16));
        let mut jobs = Vec::new();
        for i in 0..16 {
            let storage = if i % 2 == 0 {
                first.clone()
            } else {
                second.clone()
            };
            let (barrier, id) = (barrier.clone(), application_id.clone());
            jobs.push(tokio::spawn(async move {
                barrier.wait().await;
                storage.claim_discord_identify(&id, 200).await.unwrap()
            }));
        }
        let mut winners = 0;
        for job in jobs {
            if job.await.unwrap() {
                winners += 1;
            }
        }
        assert_eq!(winners,1,"replicas must share one application-wide IDENTIFY permit for both absent and expired records");
    }
}

pub async fn nudge_actions(first: Arc<dyn Storage>, second: Arc<dyn Storage>) {
    let id = uuid::Uuid::new_v4().to_string();
    let tenant = format!("actions-{id}");
    let action = ever_async_core::StoredNudgeAction {
        id: id.clone(),
        tenant: tenant.clone(),
        connection_id: uuid::Uuid::new_v4().to_string(),
        connection_revision: 7,
        application_id: "123".into(),
        workspace: "456".into(),
        conversation: "789".into(),
        message_id: "101".into(),
        author_id: "102".into(),
        rewrite: "Private proposed rewrite".into(),
        expires_at: Utc::now().timestamp() + 86400,
    };
    let encoded = ever_async_core::storage::encode_nudge_action(&tenant, &action).unwrap();
    assert!(
        ever_async_core::storage::decode_nudge_action("another-tenant", &id, &encoded).is_err()
    );
    assert!(ever_async_core::storage::decode_nudge_action(
        &tenant,
        &uuid::Uuid::new_v4().to_string(),
        &encoded
    )
    .is_err());
    for field in [
        "id",
        "connection_id",
        "application_id",
        "workspace",
        "author_id",
    ] {
        let mut corrupt = serde_json::to_value(&action).unwrap();
        corrupt[field] = serde_json::Value::String(String::new());
        assert!(
            ever_async_core::storage::decode_nudge_action(&tenant, &id, &corrupt.to_string())
                .is_err()
        );
    }
    first.save_nudge_action(&tenant, &action).await.unwrap();
    let restored = second
        .get_nudge_action(&tenant, &id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        serde_json::to_value(&restored).unwrap(),
        serde_json::to_value(&action).unwrap()
    );
    assert!(!format!("{restored:?}").contains("Private proposed rewrite"));
    assert!(second
        .get_nudge_action("another-tenant", &id)
        .await
        .unwrap()
        .is_none());
    assert!(second
        .save_nudge_action("another-tenant", &action)
        .await
        .is_err());
    assert!(second.get_nudge_action(&tenant, "../other").await.is_err());
    let replacement = ever_async_core::StoredNudgeAction {
        rewrite: "Tampered rewrite".into(),
        ..action.clone()
    };
    assert!(second
        .save_nudge_action(&tenant, &replacement)
        .await
        .is_err());
    assert_eq!(
        first
            .get_nudge_action(&tenant, &id)
            .await
            .unwrap()
            .unwrap()
            .rewrite,
        action.rewrite
    );
    let fresh = ever_async_core::StoredNudgeAction {
        id: uuid::Uuid::new_v4().to_string(),
        ..action
    };
    let barrier = Arc::new(tokio::sync::Barrier::new(16));
    let mut jobs = Vec::new();
    for i in 0..16 {
        let storage = if i % 2 == 0 {
            first.clone()
        } else {
            second.clone()
        };
        let (barrier, action, tenant) = (barrier.clone(), fresh.clone(), tenant.clone());
        jobs.push(tokio::spawn(async move {
            barrier.wait().await;
            storage.save_nudge_action(&tenant, &action).await.is_ok()
        }));
    }
    let mut wins = 0;
    for job in jobs {
        if job.await.unwrap() {
            wins += 1;
        }
    }
    assert_eq!(
        wins, 1,
        "action IDs cannot be overwritten by racing replicas"
    );
    let barrier = Arc::new(tokio::sync::Barrier::new(16));
    let mut jobs = Vec::new();
    for i in 0..16 {
        let storage = if i % 2 == 0 {
            first.clone()
        } else {
            second.clone()
        };
        let (barrier, tenant, key) = (
            barrier.clone(),
            tenant.clone(),
            format!("nudge-action:{}", fresh.id),
        );
        jobs.push(tokio::spawn(async move {
            barrier.wait().await;
            storage.claim_event(&tenant, &key).await.unwrap()
        }));
    }
    let mut wins = 0;
    for job in jobs {
        if job.await.unwrap() {
            wins += 1;
        }
    }
    assert_eq!(
        wins, 1,
        "action consumption must authorize at most one egress"
    );
}
