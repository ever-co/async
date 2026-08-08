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
//!
//! Every one of those steps runs inside exactly one tenant. The tenant is
//! resolved **once**, at the top, from the workspace the message arrived in
//! (see [`Pipeline::tenant_for`]) and then passed to every storage call — so
//! the charter quoted, the policy applied and the digest counted are always
//! the ones belonging to the customer whose Slack team sent the message.
//! An unbound workspace resolves to [`DEFAULT_TENANT`] silently: that is the
//! self-hosted shape, where there is nothing to bind and nothing to warn about.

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
use crate::tenant::DEFAULT_TENANT;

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
    ///
    /// Config is deployment-wide, so this is the fallback for *every* tenant
    /// that has not saved one of its own — which self-hosted never does.
    pub fn default_charter(&self) -> &Charter {
        &self.charter
    }

    /// The charter in force **for `tenant`**: whatever that tenant saved, else
    /// the configured default.
    pub async fn charter(&self, tenant: &str) -> Charter {
        match self.storage.get_charter(tenant).await {
            Ok(Some(c)) => c,
            Ok(None) => self.charter.clone(),
            Err(e) => {
                warn!(error = %e, "charter lookup failed; using configured default");
                self.charter.clone()
            }
        }
    }

    pub async fn set_charter(&self, tenant: &str, charter: &Charter) -> Result<()> {
        self.storage.set_charter(tenant, charter).await
    }

    /// Which tenant owns the workspace a message arrived in.
    ///
    /// The single place the tenant of an inbound message is decided, and it
    /// reads the binding an installation wrote — never anything in the payload,
    /// because a webhook body is attacker-shaped input and a tenant id taken
    /// from it would let anyone address another customer's rows.
    ///
    /// No binding means no installation, which is the ordinary self-hosted
    /// state: answer [`DEFAULT_TENANT`] and stay quiet. A storage *failure* is
    /// different and propagates, so a lookup that could not run fails the
    /// message closed instead of dropping it into the default tenant.
    async fn tenant_for(&self, channel: &str, workspace: &str) -> Result<String> {
        Ok(self
            .storage
            .workspace_binding(channel, workspace)
            .await?
            .map(|binding| binding.tenant)
            .unwrap_or_else(|| DEFAULT_TENANT.to_string()))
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
        // Count this BEFORE returning, or a scan probing `/ingress/<anything>`
        // is invisible to `ever_async_ingress_rejected_total` — the one signal
        // that would show it. The channel lookup used to return early and the
        // counter only covered failures on channels that happened to exist.
        let channel = match self.registry.channel(channel_id) {
            Some(c) => c,
            None => {
                self.metrics.incr_labeled(
                    names::INGRESS_REJECTED_TOTAL,
                    &[("reason", "unknown_channel")],
                );
                return Err(AsyncError::NotFound(format!("channel `{channel_id}`")));
            }
        };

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
    pub async fn process_event(self: Arc<Self>, mut event: InboundEvent) -> Result<()> {
        // Resolve the tenant exactly once, before anything is read or written.
        // Whatever the channel plugin put in `event.tenant` is overwritten: the
        // binding is the authority, the payload is not.
        event.tenant = self.tenant_for(&event.channel, &event.workspace).await?;
        let tenant = event.tenant.clone();

        // Platforms retry webhooks whenever an ack looks slow. Claim the
        // message key first: a redelivery must never produce a second nudge.
        if !event.is_edit
            && !self
                .storage
                .claim_event(&tenant, &event.message_key())
                .await?
        {
            self.metrics.incr_labeled(
                names::EVENTS_DUPLICATE_TOTAL,
                &[("channel", event.channel.as_str())],
            );
            debug!(key = %event.message_key(), "duplicate delivery ignored");
            return Ok(());
        }

        self.storage.record_event(&tenant, &event).await?;
        self.metrics
            .incr_labeled(names::EVENTS_TOTAL, &[("channel", event.channel.as_str())]);

        if event.author.is_bot {
            return Ok(());
        }

        // A thread reply from anyone marks the conversation moving; a reply
        // from the author cancels their pending nudge (they self-corrected).
        if let Some(root) = &event.thread_root {
            let root_key = format!("{}:{}:{}", event.channel, event.conversation, root);
            self.cancel_nudge(&tenant, &root_key).await;
            return Ok(());
        }
        if event.is_edit {
            // Author improved the message; drop any pending nudge for it.
            self.cancel_nudge(&tenant, &event.message_key()).await;
            return Ok(());
        }

        let policy = self
            .policy_for(&tenant, &event.channel, &event.conversation)
            .await;
        if !policy.enabled {
            return Ok(());
        }
        let charter = self.charter(&tenant).await;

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
                .record_context_attached(&tenant, &event.message_key(), strong.len() as u32)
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
                tenant: tenant.clone(),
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
            if let Err(e) = self.storage.save_pending_nudge(&tenant, &pending).await {
                warn!(error = %e, "could not persist pending nudge; scheduling in memory only");
            }
            self.arm_nudge(pending, Duration::from_secs(policy.nudge_delay_secs));
        }
        Ok(())
    }

    /// Arm the delayed nudge: wait, re-check for self-correction, then send
    /// the private ephemeral with its one-click buttons.
    ///
    /// The tenant comes off the [`PendingNudge`] rather than an argument, so a
    /// nudge restored from disk at boot — where there is no request and no
    /// principal — still reads and writes in the tenant it was scheduled in.
    fn arm_nudge(self: Arc<Self>, pending: PendingNudge, delay: Duration) {
        let key = pending.message_key.clone();
        // Scheduler keys are process-global, so they carry the tenant too: two
        // tenants can hold the same platform message id, and cancelling one
        // must not disarm the other.
        let slot = format!("{}/{key}", pending.tenant);
        let this = Arc::clone(&self);
        self.scheduler.schedule(slot, delay, async move {
            let tenant = pending.tenant.clone();
            match this
                .storage
                .has_author_followup(
                    &tenant,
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
                    let _ = this.storage.delete_pending_nudge(&tenant, &key).await;
                    return;
                }
                Ok(false) => {}
                Err(e) => {
                    warn!(error = %e, "follow-up check failed; dropping nudge");
                    return;
                }
            }

            let charter = this.charter(&tenant).await;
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
            if let Err(e) = this
                .storage
                .record_nudge(&tenant, &key, &pending.author_id)
                .await
            {
                warn!(error = %e, "nudge bookkeeping failed");
            }
            let _ = this.storage.delete_pending_nudge(&tenant, &key).await;
        });
    }

    async fn cancel_nudge(&self, tenant: &str, message_key: &str) {
        self.scheduler.cancel(&format!("{tenant}/{message_key}"));
        if let Err(e) = self.storage.delete_pending_nudge(tenant, message_key).await {
            warn!(error = %e, "could not clear pending nudge");
        }
    }

    /// A button on a nudge was pressed.
    pub async fn handle_interaction(&self, interaction: Interaction) -> Result<()> {
        // Resolved the same way as a message, so a button press is attributed
        // to the tenant that owns the workspace it came from — and so a lookup
        // failure refuses the interaction rather than guessing.
        let tenant = self
            .tenant_for(&interaction.channel, &interaction.workspace)
            .await?;
        debug!(
            %tenant,
            action = %interaction.action_id,
            channel = %interaction.channel,
            "interaction received"
        );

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
    ///
    /// The charter posted is the one belonging to the tenant that owns this
    /// workspace — introducing another customer's rules would be both wrong
    /// and a disclosure.
    pub async fn handle_join(&self, join: ChannelJoin) -> Result<()> {
        let tenant = self.tenant_for(&join.channel, &join.workspace).await?;
        let charter = self.charter(&tenant).await;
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

    async fn policy_for(&self, tenant: &str, channel: &str, conversation: &str) -> ChannelPolicy {
        match self.storage.get_policy(tenant, channel, conversation).await {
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
        let tenant = self.tenant_for(&cmd.channel, &cmd.workspace).await?;
        let mut policy = self
            .policy_for(&tenant, &cmd.channel, &cmd.conversation)
            .await;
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
                self.save_policy(&tenant, &cmd, &policy).await?;
                "Ever Async is ON for this conversation.".to_string()
            }
            ["off"] => {
                policy.enabled = false;
                self.save_policy(&tenant, &cmd, &policy).await?;
                "Ever Async is OFF for this conversation.".to_string()
            }
            ["sensitivity", level] => match *level {
                "high" => {
                    policy.sensitivity = Sensitivity::High;
                    self.save_policy(&tenant, &cmd, &policy).await?;
                    "Sensitivity set to high.".to_string()
                }
                "balanced" => {
                    policy.sensitivity = Sensitivity::Balanced;
                    self.save_policy(&tenant, &cmd, &policy).await?;
                    "Sensitivity set to balanced.".to_string()
                }
                "conservative" => {
                    policy.sensitivity = Sensitivity::Conservative;
                    self.save_policy(&tenant, &cmd, &policy).await?;
                    "Sensitivity set to conservative.".to_string()
                }
                other => {
                    format!("Unknown sensitivity `{other}` — use high, balanced, or conservative.")
                }
            },
            ["delay", secs] => match secs.parse::<u64>() {
                Ok(s) if s <= 3600 => {
                    policy.nudge_delay_secs = s;
                    self.save_policy(&tenant, &cmd, &policy).await?;
                    format!("Nudge delay set to {s}s.")
                }
                _ => "Delay must be a number of seconds (0–3600).".to_string(),
            },
            ["unfurl", state] => match *state {
                "on" | "off" => {
                    policy.unfurl_links = *state == "on";
                    self.save_policy(&tenant, &cmd, &policy).await?;
                    format!("Link enrichment {state}.")
                }
                other => format!("Unknown option `{other}` — use `on` or `off`."),
            },
            ["charter"] => {
                let charter = self.charter(&tenant).await;
                format!("Our async communication charter:\n{}", charter.render())
            }
            ["digest"] => {
                let counters = self.digest(&tenant, 7).await?;
                render_digest("last 7 days", &counters)
            }
            _ => "Ever Async — commands: `/async status` · `/async on` · `/async off` · \
                  `/async sensitivity high|balanced|conservative` · `/async delay <secs>` · \
                  `/async unfurl on|off` · `/async charter` · `/async digest`"
                .to_string(),
        };
        Ok(reply)
    }

    async fn save_policy(
        &self,
        tenant: &str,
        cmd: &SlashCommand,
        policy: &ChannelPolicy,
    ) -> Result<()> {
        self.storage
            .set_policy(tenant, &cmd.channel, &cmd.conversation, policy)
            .await
    }

    /// Digest counters for one tenant. The caller supplies the tenant from an
    /// authenticated principal or a resolved binding, never from a parameter
    /// the client chose.
    pub async fn digest(&self, tenant: &str, days: i64) -> Result<DigestCounters> {
        let since = Utc::now() - chrono::Duration::days(days);
        self.storage.counters_since(tenant, since).await
    }

    /// Periodically deliver the digest: DMs through a channel plugin, and
    /// optionally through every notify provider.
    ///
    /// `[digest]` names its recipients in the process's own config file, which
    /// is a self-hosted idea — one deployment, one set of people — so the
    /// scheduled loop delivers [`DEFAULT_TENANT`]'s counters. A SaaS digest is
    /// per-tenant and belongs to the tenant's own settings, not to this file;
    /// until those exist the loop stays honest about which tenant it counted.
    fn spawn_digest_loop(self: Arc<Self>, config: DigestConfig) {
        tokio::spawn(async move {
            let period = Duration::from_secs(config.interval_hours.max(1) * 3600);
            let mut ticker = tokio::time::interval(period);
            // The first tick fires immediately; skip it so a restart does not
            // spam everyone with a digest.
            ticker.tick().await;
            loop {
                ticker.tick().await;
                if let Err(e) = self.deliver_digest(DEFAULT_TENANT, &config).await {
                    warn!(error = %e, "digest delivery failed");
                }
            }
        });
    }

    /// Compute and deliver one digest now, counting only `tenant`'s activity.
    /// Public so `everasync digest --send` and the dashboard can trigger it on
    /// demand.
    pub async fn deliver_digest(&self, tenant: &str, config: &DigestConfig) -> Result<()> {
        let counters = self.digest(tenant, config.days).await?;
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
        info!(period = %period, %tenant, "digest delivered");
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::UserRef;
    use crate::registry::PluginRegistry;
    use crate::storage::MemoryStorage;
    use crate::tenant::WorkspaceBinding;

    fn pipeline(storage: Arc<dyn Storage>) -> Arc<Pipeline> {
        Pipeline::new(
            Arc::new(PluginRegistry::new()),
            storage,
            ChannelPolicy::default(),
            Charter::default(),
        )
    }

    fn event(workspace: &str, message_id: &str) -> InboundEvent {
        InboundEvent {
            // Deliberately a lie: a channel plugin cannot know the tenant, and
            // the pipeline must overwrite whatever arrives here.
            tenant: "attacker-supplied".into(),
            channel: "slack".into(),
            workspace: workspace.into(),
            conversation: "C1".into(),
            message_id: message_id.into(),
            thread_root: None,
            author: UserRef {
                id: "U1".into(),
                display_name: "Ada".into(),
                is_bot: false,
            },
            text: "Hi team, can I get some help please?".into(),
            links: vec![],
            mentions: vec![],
            is_edit: false,
            received_at: Utc::now(),
        }
    }

    /// A scan hitting `/ingress/<not-a-channel>` must be visible in the
    /// metrics. It used to return early on the registry miss, so probing a
    /// channel that does not exist produced no signal at all — the alert on
    /// this counter would have stayed silent through exactly the traffic it
    /// exists to surface.
    #[tokio::test]
    async fn probing_an_unknown_channel_is_counted() {
        let storage = Arc::new(MemoryStorage::new());
        let p = pipeline(Arc::clone(&storage) as Arc<dyn Storage>);

        let req = IngressRequest {
            path: "/events".into(),
            headers: Default::default(),
            body: Default::default(),
        };
        let err = Arc::clone(&p)
            .handle_ingress("not-a-real-channel", req)
            .await
            .unwrap_err();

        assert!(matches!(err, AsyncError::NotFound(_)), "got {err:?}");
        assert_eq!(
            p.metrics().get(
                names::INGRESS_REJECTED_TOTAL,
                &[("reason", "unknown_channel")]
            ),
            1,
            "an unknown-channel probe must increment the rejection counter"
        );
    }

    /// The self-hosted path: nothing is bound, so everything lands in the one
    /// implicit tenant — and it happens silently, with no configuration.
    #[tokio::test]
    async fn an_unbound_workspace_resolves_to_the_default_tenant() {
        let storage = Arc::new(MemoryStorage::new());
        let p = pipeline(Arc::clone(&storage) as Arc<dyn Storage>);

        Arc::clone(&p)
            .process_event(event("T-any", "1.1"))
            .await
            .unwrap();

        let counters = p.digest(DEFAULT_TENANT, 1).await.unwrap();
        assert_eq!(
            counters.events_seen, 1,
            "the event belongs to the default tenant"
        );
    }

    /// A bound workspace lands in its own tenant, and the tenant a channel
    /// plugin put in the payload is ignored — a client-supplied tenant id is
    /// an authorization bug, so the binding is the only authority.
    #[tokio::test]
    async fn a_bound_workspace_wins_over_anything_in_the_payload() {
        let storage = Arc::new(MemoryStorage::new());
        storage
            .bind_workspace(&WorkspaceBinding {
                channel: "slack".into(),
                workspace: "T-acme".into(),
                tenant: "acme".into(),
                label: "Acme".into(),
                installed_at: Utc::now(),
            })
            .await
            .unwrap();
        let p = pipeline(Arc::clone(&storage) as Arc<dyn Storage>);

        Arc::clone(&p)
            .process_event(event("T-acme", "1.1"))
            .await
            .unwrap();

        assert_eq!(p.digest("acme", 1).await.unwrap().events_seen, 1);
        assert_eq!(
            p.digest("attacker-supplied", 1).await.unwrap().events_seen,
            0
        );
        assert_eq!(p.digest(DEFAULT_TENANT, 1).await.unwrap().events_seen, 0);
    }

    /// Two tenants, same channel and same conversation id: each sees its own
    /// charter and its own policy, and neither sees the other's.
    #[tokio::test]
    async fn each_tenant_gets_its_own_charter_and_policy() {
        let storage = Arc::new(MemoryStorage::new());
        for (workspace, tenant) in [("T-acme", "acme"), ("T-globex", "globex")] {
            storage
                .bind_workspace(&WorkspaceBinding {
                    channel: "slack".into(),
                    workspace: workspace.into(),
                    tenant: tenant.into(),
                    label: String::new(),
                    installed_at: Utc::now(),
                })
                .await
                .unwrap();
        }
        let p = pipeline(Arc::clone(&storage) as Arc<dyn Storage>);

        p.set_charter(
            "acme",
            &Charter {
                rules: vec!["Acme: link the ticket.".into()],
            },
        )
        .await
        .unwrap();
        p.set_charter(
            "globex",
            &Charter {
                rules: vec!["Globex: state the deadline.".into()],
            },
        )
        .await
        .unwrap();

        assert_eq!(
            p.charter("acme").await.rules,
            vec!["Acme: link the ticket.".to_string()]
        );
        assert_eq!(
            p.charter("globex").await.rules,
            vec!["Globex: state the deadline.".to_string()]
        );
        // A tenant with nothing stored falls back to the configured default,
        // never to another tenant's rules.
        assert_eq!(p.charter(DEFAULT_TENANT).await, Charter::default());

        // `/async off` in Acme's workspace must not silence Globex.
        let off = SlashCommand {
            channel: "slack".into(),
            workspace: "T-acme".into(),
            conversation: "C1".into(),
            user: UserRef {
                id: "U1".into(),
                display_name: "Ada".into(),
                is_bot: false,
            },
            text: "off".into(),
            response_url: None,
        };
        p.handle_command(off).await.unwrap();

        assert!(!p.policy_for("acme", "slack", "C1").await.enabled);
        assert!(p.policy_for("globex", "slack", "C1").await.enabled);
    }

    /// The same platform message id in two workspaces is two messages. If the
    /// dedupe gate were global, the second tenant's message would be silently
    /// dropped as a redelivery.
    #[tokio::test]
    async fn dedupe_does_not_leak_across_tenants() {
        let storage = Arc::new(MemoryStorage::new());
        for (workspace, tenant) in [("T-acme", "acme"), ("T-globex", "globex")] {
            storage
                .bind_workspace(&WorkspaceBinding {
                    channel: "slack".into(),
                    workspace: workspace.into(),
                    tenant: tenant.into(),
                    label: String::new(),
                    installed_at: Utc::now(),
                })
                .await
                .unwrap();
        }
        let p = pipeline(Arc::clone(&storage) as Arc<dyn Storage>);

        Arc::clone(&p)
            .process_event(event("T-acme", "1.1"))
            .await
            .unwrap();
        Arc::clone(&p)
            .process_event(event("T-globex", "1.1"))
            .await
            .unwrap();

        assert_eq!(p.digest("acme", 1).await.unwrap().events_seen, 1);
        assert_eq!(p.digest("globex", 1).await.unwrap().events_seen, 1);
    }
}
