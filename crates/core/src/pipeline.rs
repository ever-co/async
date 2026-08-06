//! The pipeline — Ever Async's engine room.
//!
//! Source → Ever Async → Target:
//! 1. **Ingress**: a channel plugin verifies + normalizes a webhook.
//! 2. **Classify**: heuristics first (fast, deterministic), LLM for the
//!    ambiguous middle depending on sensitivity.
//! 3. **Enrich**: connectors resolve references into context, concurrently.
//! 4. **Decide**: policy gates (enabled, quiet hours, confidence threshold).
//! 5. **Act**: public in-thread context cards; private-only nudges after a
//!    grace delay the author can preempt by self-correcting.

use chrono::Utc;
use futures::future::join_all;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, warn};

use crate::action::{render_context_card, render_nudge, ChannelAction};
use crate::charter::Charter;
use crate::classify::{heuristic_classify, Classification, Verdict};
use crate::context::{ContextItem, ResolveQuery};
use crate::digest::DigestCounters;
use crate::error::{AsyncError, Result};
use crate::event::{InboundEvent, SlashCommand};
use crate::plugin::{IngressOutcome, IngressRequest};
use crate::policy::{ChannelPolicy, Sensitivity};
use crate::registry::PluginRegistry;
use crate::scheduler::NudgeScheduler;
use crate::storage::Storage;

/// What the HTTP layer should answer an ingress request with.
#[derive(Debug, Clone)]
pub enum IngressReply {
    /// Plain 200 acknowledgement.
    Ok,
    /// 200 with this body (Slack URL-verification echo, slash-command reply).
    Body(String),
}

pub struct Pipeline {
    registry: Arc<PluginRegistry>,
    storage: Arc<dyn Storage>,
    scheduler: NudgeScheduler,
    default_policy: ChannelPolicy,
    charter: Charter,
}

impl Pipeline {
    pub fn new(
        registry: Arc<PluginRegistry>,
        storage: Arc<dyn Storage>,
        default_policy: ChannelPolicy,
        charter: Charter,
    ) -> Arc<Self> {
        Arc::new(Self {
            registry,
            storage,
            scheduler: NudgeScheduler::new(),
            default_policy,
            charter,
        })
    }

    pub fn registry(&self) -> &Arc<PluginRegistry> {
        &self.registry
    }

    pub fn storage(&self) -> &Arc<dyn Storage> {
        &self.storage
    }

    pub fn charter(&self) -> &Charter {
        &self.charter
    }

    /// Entry point for `POST /ingress/{channel_id}`. Fast-acks event batches
    /// by spawning per-event processing; webhooks must never wait on LLMs.
    pub async fn handle_ingress(
        self: Arc<Self>,
        channel_id: &str,
        req: IngressRequest,
    ) -> Result<IngressReply> {
        let channel = self
            .registry
            .channel(channel_id)
            .ok_or_else(|| AsyncError::NotFound(format!("channel `{channel_id}`")))?;

        match channel.ingest(req).await? {
            IngressOutcome::Challenge(body) => Ok(IngressReply::Body(body)),
            IngressOutcome::Ignored => Ok(IngressReply::Ok),
            IngressOutcome::Command(cmd) => {
                let reply = self.handle_command(cmd).await?;
                Ok(IngressReply::Body(reply))
            }
            IngressOutcome::Events(events) => {
                for event in events {
                    let this = Arc::clone(&self);
                    tokio::spawn(async move {
                        if let Err(e) = this.clone().process_event(event).await {
                            warn!(error = %e, "event processing failed");
                        }
                    });
                }
                Ok(IngressReply::Ok)
            }
        }
    }

    /// Full per-message run: classify → enrich → decide → act.
    pub async fn process_event(self: Arc<Self>, event: InboundEvent) -> Result<()> {
        self.storage.record_event(&event).await?;

        if event.author.is_bot {
            return Ok(());
        }

        // A thread reply from anyone marks the conversation moving; a reply
        // from the author cancels their pending nudge (they self-corrected).
        if let Some(root) = &event.thread_root {
            let root_key = format!("{}:{}:{}", event.channel, event.conversation, root);
            self.scheduler.cancel(&root_key);
            return Ok(());
        }
        if event.is_edit {
            // Author improved the message; drop any pending nudge for it.
            self.scheduler.cancel(&event.message_key());
            return Ok(());
        }

        let policy = self.policy_for(&event.channel, &event.conversation).await;
        if !policy.enabled {
            return Ok(());
        }

        // ── Classify ──────────────────────────────────────────────────
        let heur = heuristic_classify(&event);
        let mut classification = heur.classification.clone();
        let mut actionable = heur.certain && classification.verdict == Verdict::LowContext;

        // The ambiguous middle goes to the LLM — except under Conservative,
        // where deterministic rules alone may trigger a nudge.
        let llm_threshold = match policy.sensitivity {
            Sensitivity::Conservative => None,
            Sensitivity::Balanced => Some(0.8_f32),
            Sensitivity::High => Some(0.6_f32),
        };
        if !heur.certain {
            if let (Some(threshold), Some(llm)) = (llm_threshold, self.registry.llm()) {
                match llm.classify(&event, &self.charter).await {
                    Ok(c) => {
                        if c.verdict == Verdict::LowContext && c.confidence >= threshold {
                            classification = c;
                            actionable = true;
                        }
                    }
                    Err(e) => warn!(error = %e, "llm classification failed"),
                }
            }
        }

        // ── Enrich ────────────────────────────────────────────────────
        let mut context_items = Vec::new();
        if !heur.refs.is_empty() {
            let query = ResolveQuery {
                author: event.author.clone(),
                text: event.text.clone(),
                refs: heur.refs.clone(),
                conversation: event.conversation.clone(),
            };
            context_items = self.resolve_context(&query).await;
        }
        let strong: Vec<ContextItem> = context_items
            .iter()
            .filter(|c| c.confidence >= policy.min_confidence)
            .cloned()
            .collect();

        // ── Decide + act ──────────────────────────────────────────────
        // Confident context → public thread card (the message is now
        // actionable for everyone; no nudge needed).
        if !strong.is_empty() {
            let card = render_context_card(&strong);
            self.act(
                &event.channel,
                ChannelAction::ThreadReply {
                    conversation: event.conversation.clone(),
                    thread_root: event.message_id.clone(),
                    text: card,
                },
            )
            .await?;
            self.storage
                .record_context_attached(&event.message_key(), strong.len() as u32)
                .await?;
            return Ok(());
        }

        // Low-context and unfixable by us → schedule the private nudge.
        let quiet = policy
            .quiet_hours
            .map(|q| q.is_quiet_now())
            .unwrap_or(false);
        if actionable && !quiet {
            self.clone().schedule_nudge(event, classification, policy);
        }
        Ok(())
    }

    /// Wait out the grace period, re-check for self-correction, then send
    /// the private (ephemeral) nudge.
    fn schedule_nudge(
        self: Arc<Self>,
        event: InboundEvent,
        classification: Classification,
        policy: ChannelPolicy,
    ) {
        let key = event.message_key();
        let delay = Duration::from_secs(policy.nudge_delay_secs);
        let scheduled_at = Utc::now();
        let this = Arc::clone(&self);
        self.scheduler.schedule(key.clone(), delay, async move {
            match this
                .storage
                .has_author_followup(
                    &event.channel,
                    &event.conversation,
                    &event.message_id,
                    &event.author.id,
                    scheduled_at,
                )
                .await
            {
                Ok(true) => {
                    debug!(message = %key, "author self-corrected; nudge dropped");
                    return;
                }
                Ok(false) => {}
                Err(e) => {
                    warn!(error = %e, "follow-up check failed; dropping nudge");
                    return;
                }
            }

            let rewrite = match this.registry.llm() {
                Some(llm) => llm.suggest_rewrite(&event, &[], &this.charter).await.ok(),
                None => None,
            };
            let text = render_nudge(&classification.reasons, rewrite.as_deref());
            let action = ChannelAction::Ephemeral {
                conversation: event.conversation.clone(),
                user: event.author.id.clone(),
                text,
            };
            if let Err(e) = this.act(&event.channel, action).await {
                warn!(error = %e, "nudge delivery failed");
                return;
            }
            if let Err(e) = this.storage.record_nudge(&key, &event.author.id).await {
                warn!(error = %e, "nudge bookkeeping failed");
            }
        });
    }

    /// Fan the query out to every connector concurrently (bounded by a
    /// per-connector timeout), keep the best three answers.
    async fn resolve_context(&self, query: &ResolveQuery) -> Vec<ContextItem> {
        let futs = self.registry.connectors().into_iter().map(|connector| {
            let q = query.clone();
            async move {
                let id = connector.info().id;
                match tokio::time::timeout(Duration::from_secs(6), connector.resolve(&q)).await {
                    Ok(Ok(items)) => items,
                    Ok(Err(e)) => {
                        warn!(connector = %id, error = %e, "connector resolve failed");
                        Vec::new()
                    }
                    Err(_) => {
                        warn!(connector = %id, "connector resolve timed out");
                        Vec::new()
                    }
                }
            }
        });
        let mut items: Vec<ContextItem> = join_all(futs).await.into_iter().flatten().collect();
        items.sort_by(|a, b| {
            b.confidence
                .partial_cmp(&a.confidence)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        items.truncate(3);
        items
    }

    async fn act(&self, channel_id: &str, action: ChannelAction) -> Result<()> {
        let channel = self
            .registry
            .channel(channel_id)
            .ok_or_else(|| AsyncError::NotFound(format!("channel `{channel_id}`")))?;
        channel.act(&action).await
    }

    async fn policy_for(&self, channel: &str, conversation: &str) -> ChannelPolicy {
        match self.storage.get_policy(channel, conversation).await {
            Ok(Some(p)) => p,
            Ok(None) => self.default_policy.clone(),
            Err(e) => {
                warn!(error = %e, "policy lookup failed; using default");
                self.default_policy.clone()
            }
        }
    }

    /// `/async ...` — per-conversation control, replied privately by the
    /// platform (Slack shows slash-command responses ephemerally).
    pub async fn handle_command(&self, cmd: SlashCommand) -> Result<String> {
        let mut policy = self.policy_for(&cmd.channel, &cmd.conversation).await;
        let parts: Vec<String> = cmd
            .text
            .split_whitespace()
            .map(|s| s.to_lowercase())
            .collect();
        let parts: Vec<&str> = parts.iter().map(String::as_str).collect();

        let reply = match parts.as_slice() {
            [] | ["status"] => format!(
                "Ever Async here is *{}* — sensitivity `{:?}`, nudge delay {}s, min confidence {:.0}%.",
                if policy.enabled { "ON" } else { "OFF" },
                policy.sensitivity,
                policy.nudge_delay_secs,
                policy.min_confidence * 100.0
            ),
            ["on"] => {
                policy.enabled = true;
                self.save_policy(&cmd, &policy).await?;
                "Ever Async is ON for this conversation.".to_string()
            }
            ["off"] => {
                policy.enabled = false;
                self.save_policy(&cmd, &policy).await?;
                "Ever Async is OFF for this conversation.".to_string()
            }
            ["sensitivity", level] => match *level {
                "high" => {
                    policy.sensitivity = Sensitivity::High;
                    self.save_policy(&cmd, &policy).await?;
                    "Sensitivity set to high.".to_string()
                }
                "balanced" => {
                    policy.sensitivity = Sensitivity::Balanced;
                    self.save_policy(&cmd, &policy).await?;
                    "Sensitivity set to balanced.".to_string()
                }
                "conservative" => {
                    policy.sensitivity = Sensitivity::Conservative;
                    self.save_policy(&cmd, &policy).await?;
                    "Sensitivity set to conservative.".to_string()
                }
                other => format!(
                    "Unknown sensitivity `{other}` — use high, balanced, or conservative."
                ),
            },
            ["delay", secs] => match secs.parse::<u64>() {
                Ok(s) if s <= 3600 => {
                    policy.nudge_delay_secs = s;
                    self.save_policy(&cmd, &policy).await?;
                    format!("Nudge delay set to {s}s.")
                }
                _ => "Delay must be a number of seconds (0–3600).".to_string(),
            },
            ["charter"] => format!("Our async communication charter:\n{}", self.charter.render()),
            ["digest"] => {
                let counters = self.digest(7).await?;
                crate::digest::render_digest("last 7 days", &counters)
            }
            _ => "Ever Async — commands: `/async status` · `/async on` · `/async off` · \
                  `/async sensitivity high|balanced|conservative` · `/async delay <secs>` · \
                  `/async charter` · `/async digest`"
                .to_string(),
        };
        Ok(reply)
    }

    async fn save_policy(&self, cmd: &SlashCommand, policy: &ChannelPolicy) -> Result<()> {
        self.storage
            .set_policy(&cmd.channel, &cmd.conversation, policy)
            .await
    }

    pub async fn digest(&self, days: i64) -> Result<DigestCounters> {
        let since = Utc::now() - chrono::Duration::days(days);
        self.storage.counters_since(since).await
    }
}
