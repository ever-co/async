//! Plugin registry — maps plugin ids to live instances. Assembled once at
//! startup by the CLI from config + enabled cargo features. These are the
//! dedicated self-hosted instances. Tenant-managed channels and connectors
//! are constructed by [`crate::runtime::ConnectionRuntime`] from persisted
//! records and never inserted into these provider-global maps.

use dashmap::DashMap;
use std::sync::{Arc, RwLock};

use crate::plugin::{
    AuthProvider, ChannelPlugin, ConnectorPlugin, LlmProvider, NotifyProvider, PluginInfo,
};

#[derive(Default)]
pub struct PluginRegistry {
    channels: DashMap<String, Arc<dyn ChannelPlugin>>,
    connectors: DashMap<String, Arc<dyn ConnectorPlugin>>,
    llm: RwLock<Option<Arc<dyn LlmProvider>>>,
    notifiers: DashMap<String, Arc<dyn NotifyProvider>>,
    /// At most one. `None` means the server runs in `local_trusted` mode.
    auth: RwLock<Option<Arc<dyn AuthProvider>>>,
    /// An explicit, separate credential verifier for the HTTP metrics route.
    /// Never part of the primary auth provider or tenant API authentication.
    metrics_auth: RwLock<Option<Arc<dyn AuthProvider>>>,
}

impl PluginRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register_channel(&self, plugin: Arc<dyn ChannelPlugin>) {
        self.channels.insert(plugin.info().id, plugin);
    }

    pub fn register_connector(&self, plugin: Arc<dyn ConnectorPlugin>) {
        self.connectors.insert(plugin.info().id, plugin);
    }

    pub fn set_llm(&self, provider: Arc<dyn LlmProvider>) {
        *self.llm.write().expect("llm lock poisoned") = Some(provider);
    }

    pub fn register_notifier(&self, provider: Arc<dyn NotifyProvider>) {
        self.notifiers.insert(provider.info().id, provider);
    }

    pub fn channel(&self, id: &str) -> Option<Arc<dyn ChannelPlugin>> {
        self.channels.get(id).map(|e| Arc::clone(&e))
    }

    pub fn connectors(&self) -> Vec<Arc<dyn ConnectorPlugin>> {
        self.connectors.iter().map(|e| Arc::clone(&e)).collect()
    }

    pub fn llm(&self) -> Option<Arc<dyn LlmProvider>> {
        self.llm.read().expect("llm lock poisoned").clone()
    }

    pub fn set_auth(&self, provider: Arc<dyn AuthProvider>) {
        *self.auth.write().expect("auth lock poisoned") = Some(provider);
    }

    pub fn auth(&self) -> Option<Arc<dyn AuthProvider>> {
        self.auth.read().expect("auth lock poisoned").clone()
    }

    pub fn set_metrics_auth(&self, provider: Arc<dyn AuthProvider>) {
        *self
            .metrics_auth
            .write()
            .expect("metrics auth lock poisoned") = Some(provider);
    }

    pub fn metrics_auth(&self) -> Option<Arc<dyn AuthProvider>> {
        self.metrics_auth
            .read()
            .expect("metrics auth lock poisoned")
            .clone()
    }

    pub fn notifiers(&self) -> Vec<Arc<dyn NotifyProvider>> {
        self.notifiers.iter().map(|e| Arc::clone(&e)).collect()
    }

    /// Everything registered, for `/api/v1/status` and `everasync doctor`.
    pub fn inventory(&self) -> Vec<PluginInfo> {
        let mut out: Vec<PluginInfo> = Vec::new();
        out.extend(self.channels.iter().map(|e| e.info()));
        out.extend(self.connectors.iter().map(|e| e.info()));
        if let Some(llm) = self.llm() {
            out.push(llm.info());
        }
        out.extend(self.notifiers.iter().map(|e| e.info()));
        if let Some(auth) = self.auth() {
            out.push(auth.info());
        }
        out
    }
}
