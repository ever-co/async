//! Tenant connection snapshots. No global registry mutation or per-tenant environment state.

use std::sync::{atomic::AtomicBool, Arc};
mod sources;

use crate::{
    async_trait, AsyncError, ChannelPlugin, ConnectionCipher, ConnectionVerifier, ConnectorPlugin,
    ResolveQuery, ResolvedConnection, Result, Storage, TenantConnection, VerifiedConnection,
};

#[async_trait]
pub trait ConnectionFactory: Send + Sync {
    async fn verify(&self, connection: &ResolvedConnection) -> Result<VerifiedConnection>;
    fn channel(&self, connection: &ResolvedConnection) -> Result<Arc<dyn ChannelPlugin>>;
    fn connector(
        &self,
        connection: &ResolvedConnection,
        query: &ResolveQuery,
    ) -> Result<Arc<dyn ConnectorPlugin>>;
    /// A long-running source, cancelled by dropping the future on lease loss.
    async fn run_source(
        &self,
        _connection: &ResolvedConnection,
        _storage: Arc<dyn Storage>,
        _events: tokio::sync::mpsc::Sender<crate::InboundEvent>,
    ) -> Result<()> {
        Err(AsyncError::Config(
            "background source is unavailable".into(),
        ))
    }
}

pub struct ChannelInstance {
    pub record: TenantConnection,
    pub plugin: Arc<dyn ChannelPlugin>,
}

pub struct ConnectionRuntime {
    storage: Arc<dyn Storage>,
    cipher: ConnectionCipher,
    factory: Arc<dyn ConnectionFactory>,
    sources_started: AtomicBool,
}

impl ConnectionRuntime {
    pub fn new(
        storage: Arc<dyn Storage>,
        cipher: ConnectionCipher,
        factory: Arc<dyn ConnectionFactory>,
    ) -> Arc<Self> {
        Arc::new(Self {
            storage,
            cipher,
            factory,
            sources_started: AtomicBool::new(false),
        })
    }
    pub fn storage(&self) -> &Arc<dyn Storage> {
        &self.storage
    }
    pub fn cipher(&self) -> &ConnectionCipher {
        &self.cipher
    }

    pub async fn channel(&self, id: &str) -> Result<ChannelInstance> {
        self.load_channel(id, false).await
    }

    /// Disabled records can answer signed setup challenges only. The pipeline
    /// refuses every other outcome before dispatching work.
    pub async fn ingress_channel(&self, id: &str) -> Result<ChannelInstance> {
        self.load_channel(id, true).await
    }

    async fn load_channel(&self, id: &str, allow_disabled: bool) -> Result<ChannelInstance> {
        let record = self
            .storage
            .find_connection(id)
            .await?
            .filter(|r| {
                (r.enabled || allow_disabled) && matches!(r.provider.as_str(), "slack" | "discord")
            })
            .ok_or_else(unavailable)?;
        let workspace = record
            .workspace
            .as_deref()
            .filter(|s| !s.is_empty())
            .ok_or_else(unavailable)?;
        let binding = self
            .storage
            .workspace_binding(&record.provider, workspace)
            .await?
            .ok_or_else(unavailable)?;
        if binding.tenant != record.tenant {
            return Err(unavailable());
        }
        let secrets = self.cipher.decrypt(&record)?;
        let resolved = ResolvedConnection {
            record: record.clone(),
            secrets,
        };
        let plugin = self.factory.channel(&resolved)?;
        Ok(ChannelInstance { record, plugin })
    }

    /// Re-read before processing and sending, including restored delayed work.
    pub async fn scoped_channel(
        &self,
        tenant: &str,
        id: &str,
        provider: &str,
        workspace: &str,
    ) -> Result<ChannelInstance> {
        let instance = self.channel(id).await?;
        if instance.record.tenant != tenant
            || instance.record.provider != provider
            || instance.record.workspace.as_deref() != Some(workspace)
        {
            return Err(unavailable());
        }
        Ok(instance)
    }

    pub async fn connectors(&self, query: &ResolveQuery) -> Result<Vec<Arc<dyn ConnectorPlugin>>> {
        let id = query.connection_id.as_deref().ok_or_else(unavailable)?;
        self.scoped_channel(&query.tenant, id, &query.channel, &query.workspace)
            .await?;
        let records = self.storage.list_connections(&query.tenant).await?;
        let mut result = Vec::new();
        for record in records {
            if !record.enabled
                || record.provider != "gauzy"
                || !accepts_source(&record.settings, id)
            {
                continue;
            }
            let secrets = self.cipher.decrypt(&record)?;
            result.push(
                self.factory
                    .connector(&ResolvedConnection { record, secrets }, query)?,
            );
        }
        Ok(result)
    }
}

#[async_trait]
impl ConnectionVerifier for ConnectionRuntime {
    async fn verify(&self, connection: &ResolvedConnection) -> Result<VerifiedConnection> {
        if let Some(ids) = connection.record.settings.get("source_connection_ids") {
            let ids = ids.as_array().ok_or_else(|| {
                AsyncError::Config("source_connection_ids must be an array".into())
            })?;
            for id in ids {
                let id = id.as_str().ok_or_else(|| {
                    AsyncError::Config("source connection id must be a string".into())
                })?;
                let source = self
                    .storage
                    .get_connection(&connection.record.tenant, id)
                    .await?
                    .ok_or_else(unavailable)?;
                if !matches!(source.provider.as_str(), "slack" | "discord") {
                    return Err(unavailable());
                }
            }
        }
        self.factory.verify(connection).await
    }
}

fn unavailable() -> AsyncError {
    AsyncError::Verification("connection is unavailable or outside the verified scope".into())
}

fn accepts_source(settings: &serde_json::Value, id: &str) -> bool {
    match settings.get("source_connection_ids") {
        None => true,
        Some(value) => value
            .as_array()
            .map(|ids| ids.iter().any(|v| v.as_str() == Some(id)))
            .unwrap_or(false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn omitted_source_list_is_tenant_wide_but_empty_and_malformed_lists_fail_closed() {
        assert!(accepts_source(&serde_json::json!({}), "one"));
        assert!(!accepts_source(
            &serde_json::json!({"source_connection_ids": []}),
            "one"
        ));
        assert!(!accepts_source(
            &serde_json::json!({"source_connection_ids": "one"}),
            "one"
        ));
        assert!(accepts_source(
            &serde_json::json!({"source_connection_ids": ["one"]}),
            "one"
        ));
        assert!(!accepts_source(
            &serde_json::json!({"source_connection_ids": ["two"]}),
            "one"
        ));
    }
}
