//! The pipeline — Ever Async's engine room.
//!
//! Source → Ever Async → Target:
//! 1. **Ingress**: a channel plugin verifies + normalizes a webhook.
//! 2. **Classify**: heuristics first (fast, deterministic), LLM for the
//!    ambiguous middle depending on sensitivity.
//! 3. **Enrich**: connectors resolve references — and links already posted —
//!    into context, concurrently.
//! 4. **Decide**: policy gates (enabled, quiet hours, confidence threshold).
//! 5. **Act**: public in-thread context cards; private-only nudges after a
//!    grace delay the author can preempt by self-correcting, each carrying a
//!    one-click "Post this" button.

use chrono::Utc;
use futures::future::join_all;
use std::sync::Arc;
use std::time::Duration;
use tracing::{debug, info, warn};

use crate::action::{
    nudge_buttons, render_accepted_rewrite, render_charter_intro, render_context_card,
    render_nudge, ChannelAction, RewritePayload, ACTION_POST_REWRITE,
};
use crate::charter::Charter;
use crate::classify::{heuristic_classify, Verdict};
use crate::config::DigestConfig;
use crate::context::{ContextItem, ResolveQuery};
use crate::digest::{render_digest, DigestCounters};
use crate::error::{AsyncError, Result};
use crate::event::{ChannelJoin, InboundEvent, Interaction, SlashCommand};
use crate::metrics::{names, Metrics};
use crate::plugin::{IngressOutcome, IngressRequest, Notification};
use crate::policy::{ChannelPolicy, Sensitivity};
use crate::refs::refs_from_links;
use crate::registry::PluginRegistry;
use crate::scheduler::NudgeScheduler;
use crate::storage::{PendingNudge, Storage};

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
    metrics: Arc<Metrics>,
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
            metrics: Arc::new(Metrics::new()),
        })
    }

    pub fn registry(&self) -> &Arc<PluginRegistry> {
        &self.registry
    }

    pub fn storage(&self) -> &Arc<dyn Storage> {
        &self.storage
    }

    pub fn metrics(&self) -> &Arc<Metrics> {
        &self.metrics
    }

    /// The charter from config; [`Pipeline::charter`] prefers a stored override.
    pub fn default_charter(&self) -> &Charter {
        &self.charter
    }

    /// The charter in force: whatever the dashboard saved, else the config.
    pub async fn charter(&self) -> Charter {
        match self.storage.get_charter().await {
            Ok(Some(c)) => c,
            Ok(None) => self.charter.clone(),
            Err(e) => {
                warn!(error = %e, "charter lookup failed; using configured default");
                self.charter.clone()
            }
        }
    }

    pub async fn set_charter(&self, charter: &Charter) -> Result<()> {
        self.storage.set_charter(charter).await
    }

    pub fn default_policy(&self) -> &ChannelPolicy {
        &self.default_policy
    }

    /// Restore nudges that were pending when the process last stopped, and
    /// start the digest loop. Call once at startup.
    pub async fn start_background(self: &Arc<Self>, digest: DigestConfig) {
        match self.storage.load_pending_nudges().await {
            Ok(pending) => {
                if !pending.is_empty() {
                    info!(count = pending.len(), "restoring pending nudges");
                }
                for nudge in pending {
                    let remaining = (nudge.due_at - Utc::now())
                        .to_std()
                        .unwrap_or(Duration::ZERO);
                    Arc::clone(self).arm_nudge(nudge, remaining);
                }
            }
            Err(e) => warn!(error = %e, "could not restore pending nudges"),
        }

        if digest.enabled {
            Arc::clone(self).spawn_digest_loop(digest);
        }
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

        let outcome = match channel.ingest(req).await {
            Ok(o) => o,
            Err(e) => {
                let reason = match &e {
                    AsyncError::Verification(_) => "verification",
                    _ => "error",
                };
                self.metrics
                    .incr_labeled(names::INGRESS_REJECTED_TOTAL, &[("reason", reason)]);
                return Err(e);
            }
        };

        match outcome {
            IngressOutcome::Challenge(body) => Ok(IngressReply::Body(body)),
            IngressOutcome::Ignored => Ok(IngressReply::Ok),
            IngressOutcome::Command(cmd) => {
                let reply = self.handle_command(cmd).await?;
                Ok(IngressReply::Body(reply))
            }
            IngressOutcome::Interaction(interaction) => {
                // Acknowledge immediately; the platform gives us ~3s and the
                // reply is delivered through the interaction's callback URL.
                let this = Arc::clone(&self);
                tokio::spawn(async move {
                    if let Err(e) = this.handle_interaction(interaction).await {
                        warn!(error = %e, "interaction handling failed");
                    }
                });
                Ok(IngressReply::Ok)
            }
            IngressOutcome::Joined(join) => {
                let this = Arc::clone(&self);
                tokio::spawn(async move {
                    if let Err(e) = this.handle_join(join).await {
                        warn!(error = %e, "charter intro failed");
                    }
                });
                Ok(IngressReply::Ok)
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
        // Platforms retry webhooks whenever an ack looks slow. Claim the
        // message key first: a redelivery must never produce a second nudge.
        if !event.is_edit && !self.storage.claim_event(&event.message_key()).await? {
            self.metrics.incr_labeled(
                names::EVENTS_DUPLICATE_TOTAL,
                &[("channel", event.channel.as_str())],
            );
            debug!(key = %event.message_key(), "duplicate delivery ignored");
            return Ok(());
        }

        self.storage.record_event(&event).await?;
        self.metrics
            .incr_labeled(names::EVENTS_TOTAL, &[("channel", event.channel.as_str())]);

        if event.author.is_bot {
            return Ok(());
        }

        // A thread reply from anyone marks the conversation moving; a reply
        // from the author cancels their pending nudge (they self-corrected).
        if let Some(root) = &event.thread_root {
            let root_key = format!("{}:{}:{}", event.channel, event.conversation, root);
            self.cancel_nudge(&root_key).await;
            return Ok(());
        }
        if event.is_edit {
            // Author improved the message; drop any pending nudge for it.
            self.cancel_nudge(&event.message_key()).await;
            return Ok(());
        }

        let policy = self.policy_for(&event.channel, &event.conversation).await;
        if !policy.enabled {
            return Ok(());
        }
        let charter = self.charter().await;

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
                match llm.classify(&event, &charter).await {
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
        // Prose references ("the PR") plus, when enabled, the links the
        // author already posted — platform previews show a title, we show
        // whether it is approved, blocked, or waiting on someone.
        let mut refs = heur.refs.clone();
        if policy.unfurl_links {
            refs.extend(refs_from_links(&event.links));
        }
        let mut context_items = Vec::new();
        if !refs.is_empty() {
            let query = ResolveQuery {
                author: event.author.clone(),
                text: event.text.clone(),
                refs,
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
            self.metrics.incr_labeled(
                names::CONTEXT_CARDS_TOTAL,
                &[("channel", event.channel.as_str())],
            );
            return Ok(());
        }

        // Low-context and unfixable by us → schedule the private nudge.
        let quiet = policy
            .quiet_hours
            .map(|q| q.is_quiet_now())
            .unwrap_or(false);
        if actionable && !quiet {
            let now = Utc::now();
            let pending = PendingNudge {
                message_key: event.message_key(),
                channel: event.channel.clone(),
                workspace: event.workspace.clone(),
                conversation: event.conversation.clone(),
                message_id: event.message_id.clone(),
                author_id: event.author.id.clone(),
                text: event.text.clone(),
                reasons: classification.reasons.clone(),
                scheduled_at: now,
                due_at: now + chrono::Duration::seconds(policy.nudge_delay_secs as i64),
            };
            if let Err(e) = self.storage.save_pending_nudge(&pending).await {
                warn!(error = %e, "could not persist pending nudge; scheduling in memory only");
            }
            self.arm_nudge(pending, Duration::from_secs(policy.nudge_delay_secs));
        }
        Ok(())
    }

    /// Arm the delayed nudge: wait, re-check for self-correction, then send
    /// the private ephemeral with its one-click buttons.
    fn arm_nudge(self: Arc<Self>, pending: PendingNudge, delay: Duration) {
        let key = pending.message_key.clone();
        let this = Arc::clone(&self);
        self.scheduler.schedule(key.clone(), delay, async move {
            match this
                .storage
                .has_author_followup(
                    &pending.channel,
                    &pending.conversation,
                    &pending.message_id,
                    &pending.author_id,
                    pending.scheduled_at,
                )
                .await
            {
                Ok(true) => {
                    debug!(message = %key, "author self-corrected; nudge dropped");
                    this.metrics.incr(names::NUDGES_CANCELLED_TOTAL);
                    let _ = this.storage.delete_pending_nudge(&key).await;
                    return;
                }
                Ok(false) => {}
                Err(e) => {
                    warn!(error = %e, "follow-up check failed; dropping nudge");
                    return;
                }
            }

            let charter = this.charter().await;
            let event = pending.to_event();
            let rewrite = match this.registry.llm() {
                Some(llm) => llm.suggest_rewrite(&event, &[], &charter).await.ok(),
                None => None,
            };
            let text = render_nudge(&pending.reasons, rewrite.as_deref());
            // A nudge with a suggestion gets buttons: accepting it must cost
            // one click, never a copy-paste chore.
            let action = match &rewrite {
                Some(rw) => ChannelAction::EphemeralWithButtons {
                    conversation: pending.conversation.clone(),
                    user: pending.author_id.clone(),
                    text,
                    buttons: nudge_buttons(&pending.message_id, rw),
                },
                None => ChannelAction::Ephemeral {
                    conversation: pending.conversation.clone(),
                    user: pending.author_id.clone(),
                    text,
                },
            };
            if let Err(e) = this.act(&pending.channel, action).await {
                warn!(error = %e, "nudge delivery failed");
                return;
            }
            this.metrics.incr_labeled(
                names::NUDGES_TOTAL,
                &[("channel", pending.channel.as_str())],
            );
            if let Err(e) = this.storage.record_nudge(&key, &pending.author_id).await {
                warn!(error = %e, "nudge bookkeeping failed");
            }
            let _ = this.storage.delete_pending_nudge(&key).await;
        });
    }

    async fn cancel_nudge(&self, message_key: &str) {
        self.scheduler.cancel(message_key);
        if let Err(e) = self.storage.delete_pending_nudge(message_key).await {
            warn!(error = %e, "could not clear pending nudge");
        }
    }

    /// A button on a nudge was pressed.
    pub async fn handle_interaction(&self, interaction: Interaction) -> Result<()> {
        let reply = if interaction.action_id == ACTION_POST_REWRITE {
            match RewritePayload::decode(&interaction.value) {
                Some(payload) => {
                    self.act(
                        &interaction.channel,
                        ChannelAction::ThreadReply {
                            conversation: interaction.conversation.clone(),
                            thread_root: payload.thread_root,
                            text: render_accepted_rewrite(&interaction.user.id, &payload.rewrite),
                        },
                    )
                    .await?;
                    self.metrics.incr_labeled(
                        names::REWRITES_ACCEPTED_TOTAL,
                        &[("channel", interaction.channel.as_str())],
                    );
                    "✅ Posted to the thread — thanks for adding the context."
                }
                None => "⚠️ That suggestion expired. Just post the details in the thread.",
            }
        } else {
            "👍 Dismissed."
        };

        if let Some(url) = &interaction.response_url {
            self.act(
                &interaction.channel,
                ChannelAction::Replace {
                    response_url: url.clone(),
                    text: reply.to_string(),
                },
            )
            .await?;
        }
        Ok(())
    }

    /// Ever Async was invited somewhere: introduce the charter it will cite.
    pub async fn handle_join(&self, join: ChannelJoin) -> Result<()> {
        let charter = self.charter().await;
        self.act(
            &join.channel,
            ChannelAction::Post {
                conversation: join.conversation,
                text: render_charter_intro(&charter),
            },
        )
        .await
    }

    /// Fan the query out to every connector concurrently (bounded by a
    /// per-connector timeout), keep the best three answers.
    async fn resolve_context(&self, query: &ResolveQuery) -> Vec<ContextItem> {
        let futs = self.registry.connectors().into_iter().map(|connector| {
            let q = query.clone();
            let metrics = Arc::clone(&self.metrics);
            async move {
                let id = connector.info().id;
                let outcome =
                    match tokio::time::timeout(Duration::from_secs(6), connector.resolve(&q)).await
                    {
                        Ok(Ok(items)) => {
                            metrics.incr_labeled(
                                names::CONNECTOR_CALLS_TOTAL,
                                &[("connector", id.as_str()), ("outcome", "ok")],
                            );
                            items
                        }
                        Ok(Err(e)) => {
                            warn!(connector = %id, error = %e, "connector resolve failed");
                            metrics.incr_labeled(
                                names::CONNECTOR_CALLS_TOTAL,
                                &[("connector", id.as_str()), ("outcome", "error")],
                            );
                            Vec::new()
                        }
                        Err(_) => {
                            warn!(connector = %id, "connector resolve timed out");
                            metrics.incr_labeled(
                                names::CONNECTOR_CALLS_TOTAL,
                                &[("connector", id.as_str()), ("outcome", "timeout")],
                            );
                            Vec::new()
                        }
                    };
                outcome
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
        let kind = match &action {
            ChannelAction::Ephemeral { .. } => "ephemeral",
            ChannelAction::EphemeralWithButtons { .. } => "ephemeral_buttons",
            ChannelAction::ThreadReply { .. } => "thread_reply",
            ChannelAction::Post { .. } => "post",
            ChannelAction::DirectMessage { .. } => "direct_message",
            ChannelAction::Replace { .. } => "replace",
        };
        self.metrics.incr_labeled(
            names::ACTIONS_TOTAL,
            &[("channel", channel_id), ("kind", kind)],
        );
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
            [] | ["status"] => {
                let llm = match self.registry.llm() {
                    Some(p) => {
                        let info = p.info();
                        match info.model {
                            Some(m) => format!("{} · `{m}`", info.name),
                            None => info.name,
                        }
                    }
                    None => "heuristics only".to_string(),
                };
                format!(
                    "Ever Async here is *{}* — sensitivity `{:?}`, nudge delay {}s, \
                     min confidence {:.0}%, link enrichment {}.\nAI: {llm}",
                    if policy.enabled { "ON" } else { "OFF" },
                    policy.sensitivity,
                    policy.nudge_delay_secs,
                    policy.min_confidence * 100.0,
                    if policy.unfurl_links { "on" } else { "off" },
                )
            }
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
                other => {
                    format!("Unknown sensitivity `{other}` — use high, balanced, or conservative.")
                }
            },
            ["delay", secs] => match secs.parse::<u64>() {
                Ok(s) if s <= 3600 => {
                    policy.nudge_delay_secs = s;
                    self.save_policy(&cmd, &policy).await?;
                    format!("Nudge delay set to {s}s.")
                }
                _ => "Delay must be a number of seconds (0–3600).".to_string(),
            },
            ["unfurl", state] => match *state {
                "on" | "off" => {
                    policy.unfurl_links = *state == "on";
                    self.save_policy(&cmd, &policy).await?;
                    format!("Link enrichment {state}.")
                }
                other => format!("Unknown option `{other}` — use `on` or `off`."),
            },
            ["charter"] => {
                let charter = self.charter().await;
                format!("Our async communication charter:\n{}", charter.render())
            }
            ["digest"] => {
                let counters = self.digest(7).await?;
                render_digest("last 7 days", &counters)
            }
            _ => "Ever Async — commands: `/async status` · `/async on` · `/async off` · \
                  `/async sensitivity high|balanced|conservative` · `/async delay <secs>` · \
                  `/async unfurl on|off` · `/async charter` · `/async digest`"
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

    /// Periodically deliver the digest: DMs through a channel plugin, and
    /// optionally through every notify provider.
    fn spawn_digest_loop(self: Arc<Self>, config: DigestConfig) {
        tokio::spawn(async move {
            let period = Duration::from_secs(config.interval_hours.max(1) * 3600);
            let mut ticker = tokio::time::interval(period);
            // The first tick fires immediately; skip it so a restart does not
            // spam everyone with a digest.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if let Err(e) = self.deliver_digest(&config).await {
                    warn!(error = %e, "digest delivery failed");
                }
            }
        });
    }

    /// Compute and deliver one digest now. Public so `everasync digest --send`
    /// and the dashboard can trigger it on demand.
    pub async fn deliver_digest(&self, config: &DigestConfig) -> Result<()> {
        let counters = self.digest(config.days).await?;
        let period = format!("last {} days", config.days);
        let body = render_digest(&period, &counters);

        if let Some(channel_id) = &config.channel {
            for user in &config.recipients {
                self.act(
                    channel_id,
                    ChannelAction::DirectMessage {
                        user: user.clone(),
                        text: body.clone(),
                    },
                )
                .await?;
            }
        }

        if config.notify {
            for provider in self.registry.notifiers() {
                for recipient in &config.recipients {
                    let notification = Notification {
                        topic: "weekly_digest".to_string(),
                        recipient: recipient.clone(),
                        title: format!("Ever Async — {period}"),
                        body: body.clone(),
                    };
                    if let Err(e) = provider.deliver(&notification).await {
                        warn!(provider = %provider.info().id, error = %e, "digest notify failed");
                    }
                }
            }
        }
        info!(period = %period, "digest delivered");
        Ok(())
    }
}
