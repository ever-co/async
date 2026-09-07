//! Provider routing — one [`LlmProvider`] face over a chain of real ones.
//!
//! Ever Async ships many providers (OpenAI, OpenRouter, Anthropic, Gemini,
//! Grok, Ollama, any OpenAI-compatible endpoint). A team configures a primary
//! and, optionally, fallbacks: when the primary errors — rate limit, outage,
//! spend cap — the next provider answers instead of the feature silently
//! disappearing. A local Ollama makes a good last resort.
//!
//! The router is itself a provider, so the pipeline never knows it exists.

use async_trait::async_trait;
use std::sync::Arc;
use tracing::warn;

use crate::charter::Charter;
use crate::classify::Classification;
use crate::context::ContextItem;
use crate::error::{AsyncError, Result};
use crate::event::InboundEvent;
use crate::metrics::{names, Metrics};
use crate::plugin::{LlmProvider, ModelInfo, PluginInfo, PluginKind};

pub struct LlmRouter {
    providers: Vec<Arc<dyn LlmProvider>>,
    metrics: Option<Arc<Metrics>>,
}

impl LlmRouter {
    /// Build a router. The first provider is the primary; the rest are
    /// fallbacks in order. Panics only on an empty chain, which the CLI
    /// prevents by never constructing a router without a provider.
    pub fn new(providers: Vec<Arc<dyn LlmProvider>>) -> Result<Self> {
        if providers.is_empty() {
            return Err(AsyncError::Config(
                "llm router needs at least one provider".into(),
            ));
        }
        Ok(Self {
            providers,
            metrics: None,
        })
    }

    pub fn with_metrics(mut self, metrics: Arc<Metrics>) -> Self {
        self.metrics = Some(metrics);
        self
    }

    /// Ids in routing order — surfaced by the dashboard's provider view.
    pub fn chain_ids(&self) -> Vec<String> {
        self.providers.iter().map(|p| p.info().id).collect()
    }

    /// The provider that answers first.
    pub fn primary(&self) -> Arc<dyn LlmProvider> {
        Arc::clone(&self.providers[0])
    }

    fn record(&self, provider: &str, op: &str, outcome: &str) {
        if let Some(m) = &self.metrics {
            m.incr_labeled(
                names::LLM_CALLS_TOTAL,
                &[
                    ("provider", provider),
                    ("operation", op),
                    ("outcome", outcome),
                ],
            );
        }
    }

    /// Run `call` against each provider in order, returning the first success.
    /// Every failure is logged and counted; the last error is returned.
    async fn route<'a, T, F, Fut>(&'a self, op: &str, call: F) -> Result<T>
    where
        F: Fn(Arc<dyn LlmProvider>) -> Fut,
        Fut: std::future::Future<Output = Result<T>> + 'a,
    {
        let mut last: Option<AsyncError> = None;
        for provider in &self.providers {
            let id = provider.info().id;
            match call(Arc::clone(provider)).await {
                Ok(value) => {
                    self.record(&id, op, "ok");
                    return Ok(value);
                }
                Err(e) => {
                    self.record(&id, op, "error");
                    warn!(provider = %id, operation = op, error = %e, "llm provider failed; trying next");
                    last = Some(e);
                }
            }
        }
        Err(last.unwrap_or_else(|| AsyncError::Llm("no llm provider available".into())))
    }
}

#[async_trait]
impl LlmProvider for LlmRouter {
    fn info(&self) -> PluginInfo {
        let primary = self.providers[0].info();
        PluginInfo {
            id: primary.id.clone(),
            name: if self.providers.len() > 1 {
                format!("{} (+{} fallback)", primary.name, self.providers.len() - 1)
            } else {
                primary.name.clone()
            },
            version: primary.version,
            kind: PluginKind::Llm,
            model: primary.model,
        }
    }

    async fn classify(&self, event: &InboundEvent, charter: &Charter) -> Result<Classification> {
        self.route(
            "classify",
            |p| async move { p.classify(event, charter).await },
        )
        .await
    }

    async fn suggest_rewrite(
        &self,
        event: &InboundEvent,
        context: &[ContextItem],
        charter: &Charter,
    ) -> Result<String> {
        self.route("suggest_rewrite", |p| async move {
            p.suggest_rewrite(event, context, charter).await
        })
        .await
    }

    async fn list_models(&self) -> Result<Vec<ModelInfo>> {
        self.providers[0].list_models().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::classify::Verdict;

    struct Stub {
        id: &'static str,
        ok: bool,
    }

    #[async_trait]
    impl LlmProvider for Stub {
        fn info(&self) -> PluginInfo {
            PluginInfo::new(self.id, self.id, "0.0.0", PluginKind::Llm)
        }
        async fn classify(&self, _: &InboundEvent, _: &Charter) -> Result<Classification> {
            if self.ok {
                Ok(Classification::clear(0.9))
            } else {
                Err(AsyncError::Llm(format!("{} is down", self.id)))
            }
        }
        async fn suggest_rewrite(
            &self,
            _: &InboundEvent,
            _: &[ContextItem],
            _: &Charter,
        ) -> Result<String> {
            if self.ok {
                Ok(format!("rewritten by {}", self.id))
            } else {
                Err(AsyncError::Llm("down".into()))
            }
        }
    }

    fn event() -> InboundEvent {
        InboundEvent {
            connection_id: None,
            tenant: crate::tenant::DEFAULT_TENANT.into(),
            channel: "test".into(),
            workspace: "w".into(),
            conversation: "c".into(),
            message_id: "1".into(),
            thread_root: None,
            author: crate::event::UserRef {
                id: "u".into(),
                display_name: String::new(),
                is_bot: false,
            },
            text: "hi".into(),
            links: vec![],
            mentions: vec![],
            is_edit: false,
            received_at: chrono::Utc::now(),
        }
    }

    #[tokio::test]
    async fn falls_back_when_primary_errors() {
        let router = LlmRouter::new(vec![
            Arc::new(Stub {
                id: "broken",
                ok: false,
            }),
            Arc::new(Stub {
                id: "backup",
                ok: true,
            }),
        ])
        .unwrap();
        let c = router
            .classify(&event(), &Charter::default())
            .await
            .unwrap();
        assert_eq!(c.verdict, Verdict::Clear);
        assert_eq!(
            router
                .suggest_rewrite(&event(), &[], &Charter::default())
                .await
                .unwrap(),
            "rewritten by backup"
        );
    }

    #[tokio::test]
    async fn reports_last_error_when_every_provider_fails() {
        let router = LlmRouter::new(vec![
            Arc::new(Stub { id: "a", ok: false }),
            Arc::new(Stub { id: "b", ok: false }),
        ])
        .unwrap();
        let err = router
            .classify(&event(), &Charter::default())
            .await
            .unwrap_err();
        assert!(matches!(err, AsyncError::Llm(_)));
    }

    #[tokio::test]
    async fn counts_provider_outcomes() {
        let metrics = Arc::new(Metrics::new());
        let router = LlmRouter::new(vec![
            Arc::new(Stub {
                id: "broken",
                ok: false,
            }),
            Arc::new(Stub {
                id: "backup",
                ok: true,
            }),
        ])
        .unwrap()
        .with_metrics(Arc::clone(&metrics));

        router
            .classify(&event(), &Charter::default())
            .await
            .unwrap();
        assert_eq!(
            metrics.get(
                names::LLM_CALLS_TOTAL,
                &[
                    ("provider", "broken"),
                    ("operation", "classify"),
                    ("outcome", "error")
                ]
            ),
            1
        );
        assert_eq!(
            metrics.get(
                names::LLM_CALLS_TOTAL,
                &[
                    ("provider", "backup"),
                    ("operation", "classify"),
                    ("outcome", "ok")
                ]
            ),
            1
        );
    }

    #[test]
    fn empty_chain_is_rejected() {
        assert!(LlmRouter::new(vec![]).is_err());
    }
}
