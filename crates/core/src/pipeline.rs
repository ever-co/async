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
use crate::config::{DigestConfig, NudgeConfig};
use crate::context::{ContextItem, ResolveQuery};
use crate::digest::{render_digest, DigestCounters};
use crate::error::{AsyncError, Result};
use crate::event::{ChannelJoin, InboundEvent, Interaction, SlashCommand};
use crate::metrics::{names, Metrics};
use crate::plugin::{IngressOutcome, IngressRequest, Notification};
use crate::policy::{ChannelPolicy, Sensitivity};
use crate::refs::refs_from_links;
use crate::registry::PluginRegistry;
use crate::runtime::ConnectionRuntime;
use crate::scheduler::NudgeScheduler;
use crate::storage::{PendingNudge, Storage};
use crate::tenant::DEFAULT_TENANT;
mod discord;
mod slack;

/// What the HTTP layer should answer an ingress request with.
#[derive(Debug, Clone)]
pub enum IngressReply {
    /// Plain 200 acknowledgement.
    Ok,
    /// 200 with this body (Slack URL-verification echo, slash-command reply).
    Body(String),
    /// Platform protocol response (Discord interactions require JSON).
    Json(serde_json::Value),
}

/// What [`Pipeline::start_background`] actually did.
///
/// Returned rather than logged-and-forgotten so a caller — and the tests — can
/// see which halves started. "The digest loop is off by default" is a claim
/// worth being able to assert: it is per-process, so N replicas send N digests,
/// and wiring the restore up must not switch it on as a side effect.
#[derive(Debug)]
pub struct Background {
    /// Nudges re-armed on this process's scheduler.
    pub restored: usize,
    /// Nudges this process claimed and dropped for being too far overdue to be
    /// worth sending. Counted fleet-wide by
    /// [`names::NUDGES_STALE_DROPPED_TOTAL`]: the claim means the row — and the
    /// count — goes exactly once however many replicas booted.
    pub dropped_stale: usize,
    /// The digest loop's task, `None` when `[digest] enabled = false` (the
    /// default). Dropping it detaches the task, which keeps running; the handle
    /// exists so a caller can abort it.
    pub digest: Option<tokio::task::JoinHandle<()>>,
    /// Tenant Gateway receiver supervisor, coordinated by renewable storage leases.
    pub sources: Option<tokio::task::JoinHandle<()>>,
}

pub struct Pipeline {
    registry: Arc<PluginRegistry>,
    storage: Arc<dyn Storage>,
    scheduler: NudgeScheduler,
    default_policy: ChannelPolicy,
    charter: Charter,
    metrics: Arc<Metrics>,
    connections: Option<Arc<ConnectionRuntime>>,
}

impl Pipeline {
    pub fn new(
        registry: Arc<PluginRegistry>,
        storage: Arc<dyn Storage>,
        default_policy: ChannelPolicy,
        charter: Charter,
    ) -> Arc<Self> {
        Self::with_connections(registry, storage, default_policy, charter, None)
    }

    pub fn with_connections(
        registry: Arc<PluginRegistry>,
        storage: Arc<dyn Storage>,
        default_policy: ChannelPolicy,
        charter: Charter,
        connections: Option<Arc<ConnectionRuntime>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            registry,
            storage,
            scheduler: NudgeScheduler::new(),
            default_policy,
            charter,
            metrics: Arc::new(Metrics::new()),
            connections,
        })
    }

    pub fn connections(&self) -> Option<&Arc<ConnectionRuntime>> {
        self.connections.as_ref()
    }

    async fn source_tenant(
        &self,
        connection: Option<&str>,
        channel: &str,
        workspace: &str,
    ) -> Result<String> {
        if let Some(id) = connection {
            let runtime = self.connections.as_ref().ok_or_else(|| {
                AsyncError::Verification("managed connections unavailable".into())
            })?;
            let source = runtime.channel(id).await?;
            if source.record.provider != channel
                || source.record.workspace.as_deref() != Some(workspace)
            {
                return Err(AsyncError::Verification(
                    "workspace does not match connection".into(),
                ));
            }
            return Ok(source.record.tenant);
        }
        let tenant = self.tenant_for(channel, workspace).await?;
        if self.connections.is_some() && tenant != DEFAULT_TENANT {
            return Err(AsyncError::Verification(
                "tenant requires its own connection ingress".into(),
            ));
        }
        if self.connections.is_some()
            && self
                .storage
                .list_connections(&tenant)
                .await?
                .iter()
                .any(|r| r.provider == channel && r.workspace.as_deref() == Some(workspace))
        {
            return Err(AsyncError::Verification(
                "workspace requires its connection ingress".into(),
            ));
        }
        Ok(tenant)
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
    /// start the digest loop. **Call once at startup** — `run_with_sso` in
    /// `crates/server` is the single call site, and `run` reaches it by
    /// delegation, so the serve path restores exactly once.
    ///
    /// [`Storage::load_pending_nudges`] is global, so **every replica restores
    /// every pending nudge** and arms its own timer for each. That fan-out is
    /// deliberate: timers are per process and cannot elect anything, so instead
    /// of trying to shard them, all of them are allowed to fire and
    /// [`Storage::claim_pending_nudge`] elects the single one that delivers.
    /// N timers, one nudge. It also makes the restore robust — no nudge is tied
    /// to a replica that may not come back.
    ///
    /// ## Overdue nudges are not all worth sending
    ///
    /// A nudge that fell due while the process was down has no timer left to
    /// wait out, so the naive restore arms it with `Duration::ZERO` and it
    /// fires the moment storage answers. For a restart that is right — the
    /// nudge is seconds late and the conversation has not moved. For the first
    /// boot after an outage it is the worst thing this product can do: a batch
    /// of hours-old nudges arriving together, every one of them about a message
    /// nobody is looking at any more. Being ignorable is survivable; being
    /// noisy is what gets a bot turned off.
    ///
    /// So a restored nudge is only armed when it is due in the future, or
    /// overdue by no more than `[nudges] max_overdue_secs` (default 15 min —
    /// see [`NudgeConfig`] for why that number). Anything staler is **claimed
    /// and dropped**: claimed, not merely skipped, because leaving the row
    /// behind would hand it to the next boot to reconsider forever, and because
    /// the claim is what makes the drop happen once fleet-wide instead of once
    /// per replica. The claim is the same one a delivery takes, so a nudge is
    /// never both dropped here and sent somewhere else.
    ///
    /// ⚠️ **The digest loop has had no such treatment.** It is a plain
    /// per-process interval, so N replicas deliver N digests. It starts only
    /// when `[digest] enabled` is set, which defaults to `false`; keep it that
    /// way while `replicas > 1` until the loop gets its own claim — see
    /// `spawn_digest_loop` below.
    pub async fn start_background(
        self: &Arc<Self>,
        digest: DigestConfig,
        nudges: NudgeConfig,
    ) -> Background {
        let max_overdue = Duration::from_secs(nudges.max_overdue_secs);
        let mut restored = 0usize;
        let mut dropped_stale = 0usize;

        match self.storage.load_pending_nudges().await {
            Ok(pending) => {
                if !pending.is_empty() {
                    info!(count = pending.len(), "restoring pending nudges");
                }
                for nudge in pending {
                    let now = Utc::now();
                    // `to_std` fails on a negative span and only on that, so
                    // `Err` here *is* "still in its grace period" and `Ok(d)`
                    // is "came due `d` ago".
                    match (now - nudge.due_at).to_std() {
                        Ok(overdue) if overdue > max_overdue => {
                            if self.claim_nudge(&nudge.tenant, &nudge.message_key).await {
                                dropped_stale += 1;
                                self.metrics.incr(names::NUDGES_STALE_DROPPED_TOTAL);
                                info!(
                                    message = %nudge.message_key,
                                    overdue_secs = overdue.as_secs(),
                                    "pending nudge is too far overdue to be useful; dropped"
                                );
                            }
                        }
                        // Overdue, but recently enough that the conversation is
                        // plausibly still live: fire as soon as the timer runs.
                        Ok(_) => {
                            restored += 1;
                            Arc::clone(self).arm_nudge(nudge, Duration::ZERO);
                        }
                        // Not due yet — wait out whatever is left of the grace
                        // period, exactly as the original timer would have.
                        Err(_) => {
                            let remaining = (nudge.due_at - now).to_std().unwrap_or(Duration::ZERO);
                            restored += 1;
                            Arc::clone(self).arm_nudge(nudge, remaining);
                        }
                    }
                }
            }
            Err(e) => warn!(error = %e, "could not restore pending nudges"),
        }

        if dropped_stale > 0 {
            warn!(
                count = dropped_stale,
                max_overdue_secs = nudges.max_overdue_secs,
                "dropped pending nudges that were overdue beyond the cutoff"
            );
        }

        let digest = if digest.enabled {
            Some(Arc::clone(self).spawn_digest_loop(digest))
        } else {
            None
        };

        Background {
            restored,
            dropped_stale,
            digest,
            sources: self
                .connections
                .as_ref()
                .and_then(|runtime| runtime.start_sources(Arc::downgrade(self))),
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

        let mut outcome = match channel.ingest(req).await {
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

        stamp_connection(&mut outcome, None);
        self.dispatch_ingress(outcome, channel_id == "discord")
            .await
    }

    /// Opaque installation route. Signature verification precedes identity checks;
    /// only signed provider/workspace fields can route a shared application callback.
    pub async fn handle_connection_ingress(
        self: Arc<Self>,
        id: &str,
        req: IngressRequest,
    ) -> Result<IngressReply> {
        let runtime = self
            .connections
            .as_ref()
            .ok_or_else(|| AsyncError::NotFound("connections".into()))?;
        let source = runtime.ingress_channel(id).await?;
        let supported = match source.record.provider.as_str() {
            "slack" => matches!(req.path.as_str(), "/events" | "/commands" | "/interactions"),
            "discord" => matches!(req.path.as_str(), "" | "/" | "/interactions"),
            _ => false,
        };
        if !supported {
            return Err(AsyncError::Verification(
                "unsupported connection callback path".into(),
            ));
        }
        let outcome = source.plugin.ingest(req.clone()).await?;
        let (source, mut outcome) = if source.record.provider == "discord" {
            self.route_discord_callback(source, req, outcome).await?
        } else if source.record.provider == "slack" {
            self.route_slack_callback(source, req, outcome).await?
        } else {
            (source, outcome)
        };
        validate_outcome_scope(
            &outcome,
            &source.record.provider,
            source.record.workspace.as_deref().unwrap_or_default(),
        )?;
        if !source.record.enabled && !matches!(outcome, IngressOutcome::Challenge(_)) {
            return Err(AsyncError::Verification("connection is disabled".into()));
        }
        stamp_connection(&mut outcome, Some(&source.record.id));
        self.dispatch_ingress(outcome, source.record.provider == "discord")
            .await
    }

    async fn dispatch_ingress(
        self: Arc<Self>,
        outcome: IngressOutcome,
        discord: bool,
    ) -> Result<IngressReply> {
        match outcome {
            IngressOutcome::Challenge(body) => {
                if discord {
                    Ok(IngressReply::Json(serde_json::from_str(&body).map_err(
                        |_| AsyncError::Channel("invalid Discord challenge response".into()),
                    )?))
                } else {
                    Ok(IngressReply::Body(body))
                }
            }
            IngressOutcome::Ignored => Ok(IngressReply::Ok),
            IngressOutcome::Command(cmd) => {
                let reply = self.handle_command(cmd).await?;
                if discord {
                    Ok(IngressReply::Json(
                        serde_json::json!({"type":4,"data":{"content":reply,"flags":64}}),
                    ))
                } else {
                    Ok(IngressReply::Body(reply))
                }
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
                if discord {
                    Ok(IngressReply::Json(serde_json::json!({"type":6})))
                } else {
                    Ok(IngressReply::Ok)
                }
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
        event.tenant = self
            .source_tenant(
                event.connection_id.as_deref(),
                &event.channel,
                &event.workspace,
            )
            .await?;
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
            let root_key = format!("{}:{}:{}", event.scope_channel(), event.conversation, root);
            self.cancel_nudge(&tenant, &root_key).await;
            return Ok(());
        }
        if event.is_edit {
            // Author improved the message; drop any pending nudge for it.
            self.cancel_nudge(&tenant, &event.message_key()).await;
            return Ok(());
        }

        let policy = self
            .policy_for(&tenant, event.scope_channel(), &event.conversation)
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
                connection_id: event.connection_id.clone(),
                tenant: event.tenant.clone(),
                channel: event.channel.clone(),
                workspace: event.workspace.clone(),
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
                &tenant,
                event.connection_id.as_deref(),
                &event.workspace,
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
                connection_id: event.connection_id.clone(),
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
                // Not "scheduling in memory only" any more: delivery goes
                // through a claim on this row, so a nudge that truly never
                // landed cannot be claimed and will not be sent. Failing closed
                // is the point — sending unclaimed is the double-nudge this
                // gate exists to prevent.
                warn!(
                    error = %e,
                    "could not persist pending nudge; it will only be delivered if the write \
                     actually landed"
                );
            }
            // Armed either way. A write that returns an error may still have
            // committed — a timeout on the ack is the ordinary case — and then
            // the row is there and this timer's claim succeeds. If it really did
            // not land, the claim finds nothing and the nudge is dropped.
            self.arm_nudge(pending, Duration::from_secs(policy.nudge_delay_secs));
        }
        Ok(())
    }

    /// Arm the delayed nudge: wait, re-check for self-correction, claim the
    /// right to deliver, then send the private ephemeral with its one-click
    /// buttons.
    ///
    /// The tenant comes off the [`PendingNudge`] rather than an argument, so a
    /// nudge restored from disk at boot — where there is no request and no
    /// principal — still reads and writes in the tenant it was scheduled in.
    ///
    /// ## Why the self-correction check runs *before* the claim
    ///
    /// Both orders deliver exactly one nudge, so the choice is about what
    /// happens when something goes wrong in between.
    ///
    /// 1. **The claim is irreversible** — it deletes the row, and nothing
    ///    re-creates it. Taking it last means the gap between "this nudge is
    ///    still warranted" and "it has been sent" is a single `act` call. Claim
    ///    first and that gap grows to include a storage round-trip: a replica
    ///    that dies in it has consumed the nudge and no other replica can
    ///    deliver it, even though every other replica is holding a live timer
    ///    for it.
    /// 2. **Self-correction is a property of the message, not of the race.**
    ///    The follow-up check is a pure read that returns the same answer on
    ///    every replica, so running it everywhere costs one query and keeps
    ///    "the author already fixed it" a decision about the author rather than
    ///    about who won. Claiming first would mean the losers never evaluate it
    ///    at all — fine today, and quietly wrong the first time that branch
    ///    grows a side effect.
    ///
    /// The cost is one extra follow-up query per replica per nudge, which at
    /// this scale is noise; the drop path still claims, so the row is deleted
    /// once and `NUDGES_CANCELLED_TOTAL` counts once fleet-wide rather than
    /// once per replica.
    ///
    /// ## Delivery is at-most-once, deliberately
    ///
    /// The claim is taken before `act`, so a nudge whose delivery *fails* is
    /// gone: the row is consumed and no restart will retry it. That is the
    /// intended trade. The alternative — put the row back on failure — turns a
    /// delivery that timed out but actually landed into a second nudge hours
    /// later, and double-nudging is the worst failure this product has. Missing
    /// one nudge is a bad minute; nudging twice is why someone turns it off.
    fn arm_nudge(self: Arc<Self>, pending: PendingNudge, delay: Duration) {
        let key = pending.message_key.clone();
        // Scheduler keys are process-global, so they carry the tenant too: two
        // tenants can hold the same platform message id, and cancelling one
        // must not disarm the other.
        let slot = format!("{}/{key}", pending.tenant);
        let this = Arc::clone(&self);
        self.scheduler.schedule(slot, delay, async move {
            let tenant = pending.tenant.clone();
            if !matches!(this.source_tenant(pending.connection_id.as_deref(), &pending.channel, &pending.workspace).await, Ok(ref resolved) if resolved == &tenant) {
                this.claim_nudge(&tenant, &key).await;
                return;
            }
            let policy = this.policy_for(&tenant, pending.connection_id.as_deref().unwrap_or(&pending.channel), &pending.conversation).await;
            if !policy.enabled {
                this.claim_nudge(&tenant, &key).await;
                return;
            }
            match this
                .storage
                .has_author_followup(
                    &tenant,
                    pending.connection_id.as_deref().unwrap_or(&pending.channel),
                    &pending.conversation,
                    &pending.message_id,
                    &pending.author_id,
                    pending.scheduled_at,
                )
                .await
            {
                Ok(true) => {
                    // The claim doubles as the delete here, so the row goes
                    // once and the counter moves once however many replicas
                    // reached the same verdict.
                    if this.claim_nudge(&tenant, &key).await {
                        debug!(message = %key, "author self-corrected; nudge dropped");
                        this.metrics.incr(names::NUDGES_CANCELLED_TOTAL);
                    }
                    return;
                }
                Ok(false) => {}
                Err(e) => {
                    warn!(error = %e, "follow-up check failed; dropping nudge");
                    return;
                }
            }

            // Still warranted. Claim it: from here exactly one process in the
            // fleet is sending this nudge, and everyone else has already
            // returned above.
            if !this.claim_nudge(&tenant, &key).await {
                return;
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
                    buttons: match this.managed_nudge_buttons(&pending,rw).await {
                        Ok(buttons)=>buttons,
                        Err(error)=> {warn!(error=%error,"could not persist nudge action");return;}
                    },
                },
                None => ChannelAction::Ephemeral {
                    conversation: pending.conversation.clone(),
                    user: pending.author_id.clone(),
                    text,
                },
            };
            if let Err(e) = this.act(&tenant, pending.connection_id.as_deref(), &pending.workspace, &pending.channel, action).await {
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
            // No delete here: the claim above already consumed the row.
        });
    }

    /// Win the right to act on one pending nudge — or discover that another
    /// replica already has it.
    ///
    /// A lost claim is the ordinary shape of a multi-replica deployment, not a
    /// fault: N timers fire, N-1 of them find the row gone. It is logged at
    /// `debug` and counted, and nothing else happens — an operator reading
    /// `WARN` should never see the normal case.
    ///
    /// A claim that could not be *decided* — storage unreachable — is treated
    /// as lost. Sending anyway would mean sending without knowing whether
    /// someone else already did, and the whole point of the claim is to never
    /// be in that position.
    async fn claim_nudge(&self, tenant: &str, message_key: &str) -> bool {
        match self.storage.claim_pending_nudge(tenant, message_key).await {
            Ok(true) => true,
            Ok(false) => {
                debug!(
                    message = %message_key,
                    "pending nudge already claimed elsewhere; nothing to do"
                );
                self.metrics.incr(names::NUDGES_CLAIM_LOST_TOTAL);
                false
            }
            Err(e) => {
                warn!(error = %e, "could not claim pending nudge; not sending");
                false
            }
        }
    }

    /// Cancel a pending nudge: disarm *this* process's timer, and delete the
    /// row that lets any process deliver it.
    ///
    /// Deleting the row is the part that travels. Another replica's timer for
    /// the same nudge is unreachable from here and will still fire — it fires
    /// into [`Storage::claim_pending_nudge`], finds nothing, and does nothing.
    ///
    /// Before the claim existed this was the second double-nudge path, and the
    /// nastier one: a **button press** or **`/async off`** leaves no author
    /// follow-up behind, so the surviving replica's self-correction re-check
    /// answered "still warranted" and it nudged someone who had just asked it
    /// to stop.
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
            .source_tenant(
                interaction.connection_id.as_deref(),
                &interaction.channel,
                &interaction.workspace,
            )
            .await?;
        debug!(
            %tenant,
            action = %interaction.action_id,
            channel = %interaction.channel,
            "interaction received"
        );

        let stored = if interaction.channel == "discord" && interaction.connection_id.is_some() {
            let connection = self
                .connections
                .as_ref()
                .ok_or_else(|| AsyncError::Verification("managed connections unavailable".into()))?
                .channel(interaction.connection_id.as_deref().unwrap())
                .await?
                .record;
            let stored = self.discord_action(&connection, &interaction).await?;
            if !self
                .storage
                .claim_event(&tenant, &format!("nudge-action:{}", stored.id))
                .await?
            {
                return Ok(());
            }
            Some(stored)
        } else {
            None
        };
        let reply = if interaction.action_id == ACTION_POST_REWRITE {
            let payload = stored
                .map(|action| RewritePayload {
                    thread_root: action.message_id,
                    rewrite: action.rewrite,
                })
                .or_else(|| RewritePayload::decode(&interaction.value));
            match payload {
                Some(payload) => {
                    self.act(
                        &tenant,
                        interaction.connection_id.as_deref(),
                        &interaction.workspace,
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
                &tenant,
                interaction.connection_id.as_deref(),
                &interaction.workspace,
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
        let tenant = self
            .source_tenant(
                join.connection_id.as_deref(),
                &join.channel,
                &join.workspace,
            )
            .await?;
        let charter = self.charter(&tenant).await;
        self.act(
            &tenant,
            join.connection_id.as_deref(),
            &join.workspace,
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
        let connectors = if query.connection_id.is_some() {
            match &self.connections {
                Some(runtime) => match runtime.connectors(query).await {
                    Ok(connectors) => connectors,
                    Err(e) => {
                        warn!(error = %e, "connection snapshot unavailable");
                        return Vec::new();
                    }
                },
                None => return Vec::new(),
            }
        } else if self.connections.is_none() || query.tenant == DEFAULT_TENANT {
            self.registry.connectors()
        } else {
            return Vec::new();
        };
        let futs = connectors.into_iter().map(|connector| {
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

    async fn act(
        &self,
        tenant: &str,
        connection: Option<&str>,
        workspace: &str,
        channel_id: &str,
        action: ChannelAction,
    ) -> Result<()> {
        let channel = if let Some(id) = connection {
            let runtime = self.connections.as_ref().ok_or_else(|| {
                AsyncError::Verification("managed connections unavailable".into())
            })?;
            let source = runtime
                .scoped_channel(tenant, id, channel_id, workspace)
                .await?;
            if let ChannelAction::Replace { response_url, .. } = &action {
                validate_callback_url(channel_id, &source.record.settings, response_url)?;
            }
            source.plugin
        } else {
            if self.connections.is_some() && tenant != DEFAULT_TENANT {
                return Err(AsyncError::Verification(
                    "tenant connection required".into(),
                ));
            }
            self.registry
                .channel(channel_id)
                .ok_or_else(|| AsyncError::NotFound(format!("channel `{channel_id}`")))?
        };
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
        let tenant = self
            .source_tenant(cmd.connection_id.as_deref(), &cmd.channel, &cmd.workspace)
            .await?;
        let mut policy = self
            .policy_for(
                &tenant,
                cmd.connection_id.as_deref().unwrap_or(&cmd.channel),
                &cmd.conversation,
            )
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
            .set_policy(
                tenant,
                cmd.connection_id.as_deref().unwrap_or(&cmd.channel),
                &cmd.conversation,
                policy,
            )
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
    ///
    /// The [`tokio::task::JoinHandle`] travels back out through
    /// [`Background::digest`]: dropping it detaches the loop, which is what the
    /// serve path wants, and holding it is what lets a test assert the loop was
    /// never started at all.
    fn spawn_digest_loop(self: Arc<Self>, config: DigestConfig) -> tokio::task::JoinHandle<()> {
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
        })
    }

    /// Compute and deliver one digest now, counting only `tenant`'s activity.
    /// Public so `everasync digest --send` and the dashboard can trigger it on
    /// demand.
    pub async fn deliver_digest(&self, tenant: &str, config: &DigestConfig) -> Result<()> {
        if self.connections.is_some() && tenant != DEFAULT_TENANT {
            return Err(AsyncError::Config(
                "scheduled digest recipients are configured for the dedicated default tenant only"
                    .into(),
            ));
        }
        let counters = self.digest(tenant, config.days).await?;
        let period = format!("last {} days", config.days);
        let body = render_digest(&period, &counters);

        if let Some(channel_id) = &config.channel {
            for user in &config.recipients {
                self.act(
                    tenant,
                    None,
                    "",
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

fn validate_outcome_scope(outcome: &IngressOutcome, provider: &str, workspace: &str) -> Result<()> {
    let check = |channel: &str, actual: &str| {
        if channel == provider && actual == workspace && !workspace.is_empty() {
            Ok(())
        } else {
            Err(AsyncError::Verification(
                "ingress workspace does not match connection".into(),
            ))
        }
    };
    match outcome {
        IngressOutcome::Events(events) => {
            for event in events {
                check(&event.channel, &event.workspace)?;
            }
            Ok(())
        }
        IngressOutcome::Command(cmd) => check(&cmd.channel, &cmd.workspace),
        IngressOutcome::Interaction(value) => check(&value.channel, &value.workspace),
        IngressOutcome::Joined(value) => check(&value.channel, &value.workspace),
        IngressOutcome::Challenge(_) | IngressOutcome::Ignored => Ok(()),
    }
}

fn validate_callback_url(provider: &str, settings: &serde_json::Value, value: &str) -> Result<()> {
    let url = url::Url::parse(value)
        .map_err(|_| AsyncError::Verification("invalid callback URL".into()))?;
    let common = url.scheme() == "https"
        && url.port_or_known_default() == Some(443)
        && url.username().is_empty()
        && url.password().is_none()
        && url.fragment().is_none();
    let valid = match provider {
        "slack" => url.host_str() == Some("hooks.slack.com") && url.path().starts_with("/actions/"),
        "discord" => settings
            .get("application_id")
            .and_then(|v| v.as_str())
            .is_some_and(|id| {
                url.host_str() == Some("discord.com")
                    && url.path().starts_with(&format!("/api/v10/webhooks/{id}/"))
            }),
        _ => false,
    };
    if common && valid {
        Ok(())
    } else {
        Err(AsyncError::Verification(
            "callback URL is outside provider scope".into(),
        ))
    }
}

fn stamp_connection(outcome: &mut IngressOutcome, id: Option<&str>) {
    let id = id.map(str::to_owned);
    match outcome {
        IngressOutcome::Events(events) => {
            for event in events {
                event.connection_id = id.clone();
            }
        }
        IngressOutcome::Command(cmd) => cmd.connection_id = id,
        IngressOutcome::Interaction(value) => value.connection_id = id,
        IngressOutcome::Joined(value) => value.connection_id = id,
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::UserRef;
    use crate::plugin::{ChannelPlugin, PluginInfo, PluginKind};
    use crate::registry::PluginRegistry;
    use crate::storage::MemoryStorage;
    use crate::tenant::WorkspaceBinding;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn managed_callback_urls_cannot_target_other_hosts_or_applications() {
        let settings = serde_json::json!({"application_id":"123"});
        assert!(validate_callback_url(
            "slack",
            &settings,
            "https://hooks.slack.com/actions/T1/B1/callback"
        )
        .is_ok());
        assert!(validate_callback_url(
            "discord",
            &settings,
            "https://discord.com/api/v10/webhooks/123/token"
        )
        .is_ok());
        for url in [
            "http://127.0.0.1/actions/a",
            "https://hooks.slack.com.evil.example/actions/a",
            "https://user:pass@hooks.slack.com/actions/a",
            "https://hooks.slack.com:8443/actions/a",
        ] {
            assert!(validate_callback_url("slack", &settings, url).is_err());
        }
        assert!(validate_callback_url(
            "discord",
            &settings,
            "https://discord.com/api/v10/webhooks/456/token"
        )
        .is_err());
    }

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
            connection_id: None,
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
            connection_id: None,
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

    #[tokio::test]
    async fn connector_query_uses_the_trusted_workspace_binding() {
        struct CaptureQuery(Arc<std::sync::Mutex<Vec<serde_json::Value>>>);

        #[async_trait::async_trait]
        impl crate::plugin::ConnectorPlugin for CaptureQuery {
            fn info(&self) -> PluginInfo {
                PluginInfo::new("capture", "Capture query", "test", PluginKind::Connector)
            }

            async fn resolve(&self, query: &ResolveQuery) -> Result<Vec<ContextItem>> {
                self.0
                    .lock()
                    .unwrap()
                    .push(serde_json::to_value(query).unwrap());
                Ok(vec![])
            }
        }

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
        let captured = Arc::new(std::sync::Mutex::new(vec![]));
        let registry = PluginRegistry::new();
        registry.register_connector(Arc::new(CaptureQuery(Arc::clone(&captured))));
        let p = Pipeline::new(
            Arc::new(registry),
            storage,
            ChannelPolicy::default(),
            Charter::default(),
        );
        for (workspace, message_id) in [("T-acme", "1.1"), ("T-unbound", "2.1")] {
            let mut inbound = event(workspace, message_id);
            inbound.text = "Here is the linked task".into();
            inbound.links =
                vec!["https://app.gauzy.co/#/pages/tasks/dashboard?taskId=task-1".into()];
            Arc::clone(&p).process_event(inbound).await.unwrap();
        }
        let queries = captured.lock().unwrap();
        assert_eq!(queries.len(), 2);
        assert_eq!(queries[0]["tenant"], "acme");
        assert_eq!(queries[0]["channel"], "slack");
        assert_eq!(queries[0]["workspace"], "T-acme");
        assert_eq!(queries[1]["tenant"], DEFAULT_TENANT);
        assert_eq!(queries[1]["workspace"], "T-unbound");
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

    // ── Two replicas, one nudge ──────────────────────────────────────────
    //
    // These are the tests behind `replicas > 1`. A "replica" is a `Pipeline`
    // of its own — its own scheduler, its own metrics, its own timers — over
    // **one shared `Storage`**, which is exactly the shape of two pods against
    // one Postgres. Nothing is mocked at the seam that matters: the claim runs
    // through the real `Storage` implementation.

    /// A channel that performs no I/O and counts the private nudges it was
    /// asked to deliver. The count is the thing under test: the author must see
    /// one ephemeral, however many replicas armed a timer.
    struct RecordingChannel {
        ephemerals: Arc<AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl ChannelPlugin for RecordingChannel {
        fn info(&self) -> PluginInfo {
            PluginInfo::new("slack", "Recording", "test", PluginKind::Channel)
        }

        async fn ingest(&self, _req: IngressRequest) -> Result<IngressOutcome> {
            Ok(IngressOutcome::Ignored)
        }

        async fn act(&self, action: &ChannelAction) -> Result<()> {
            if matches!(
                action,
                ChannelAction::Ephemeral { .. } | ChannelAction::EphemeralWithButtons { .. }
            ) {
                self.ephemerals.fetch_add(1, Ordering::SeqCst);
            }
            Ok(())
        }
    }

    /// One replica: its own pipeline over the shared storage, delivering into
    /// the shared ephemeral counter.
    fn replica(storage: &Arc<dyn Storage>, ephemerals: &Arc<AtomicUsize>) -> Arc<Pipeline> {
        let registry = PluginRegistry::new();
        registry.register_channel(Arc::new(RecordingChannel {
            ephemerals: Arc::clone(ephemerals),
        }));
        Pipeline::new(
            Arc::new(registry),
            Arc::clone(storage),
            ChannelPolicy::default(),
            Charter::default(),
        )
    }

    fn pending_nudge() -> PendingNudge {
        let now = Utc::now();
        PendingNudge {
            connection_id: None,
            tenant: DEFAULT_TENANT.into(),
            message_key: "slack:C1:1.1".into(),
            channel: "slack".into(),
            workspace: "T1".into(),
            conversation: "C1".into(),
            message_id: "1.1".into(),
            author_id: "U1".into(),
            text: "I finished the PR".into(),
            reasons: vec!["no link".into()],
            scheduled_at: now - chrono::Duration::seconds(60),
            due_at: now,
        }
    }

    /// The same nudge, due `due_in` from now — negative for one that fell due
    /// while the process was down. `scheduled_at` keeps its real distance from
    /// `due_at`, so the self-correction window a restored nudge is judged
    /// against is the one it actually had.
    fn pending_nudge_due_in(due_in: chrono::Duration) -> PendingNudge {
        let due_at = Utc::now() + due_in;
        PendingNudge {
            connection_id: None,
            due_at,
            scheduled_at: due_at - chrono::Duration::seconds(150),
            ..pending_nudge()
        }
    }

    /// The `[nudges]` config with one cutoff spelled out.
    fn cutoff(secs: u64) -> NudgeConfig {
        NudgeConfig {
            max_overdue_secs: secs,
        }
    }

    /// Every fire path ends in exactly one of three counters, so their sum is a
    /// complete progress signal.
    fn decisions(p: &Pipeline) -> u64 {
        p.metrics()
            .get(names::NUDGES_TOTAL, &[("channel", "slack")])
            + p.metrics().get(names::NUDGES_CANCELLED_TOTAL, &[])
            + p.metrics().get(names::NUDGES_CLAIM_LOST_TOTAL, &[])
    }

    /// One counter summed across the fleet, the way Prometheus would.
    fn total(replicas: &[&Arc<Pipeline>], metric: &str, labels: &[(&str, &str)]) -> u64 {
        let mut sum = 0;
        for p in replicas {
            sum += p.metrics().get(metric, labels);
        }
        sum
    }

    /// Wait until every armed timer has reached a decision, then fail loudly if
    /// one never did.
    ///
    /// Polling a counter rather than sleeping a guessed duration: a fixed sleep
    /// either makes the suite slow or makes it flaky, and a timer that silently
    /// never fired would look exactly like a pass.
    async fn settle(replicas: &[&Arc<Pipeline>], expected: u64) {
        let deadline = std::time::Instant::now() + Duration::from_secs(10);
        loop {
            let mut seen = 0;
            for p in replicas {
                seen += decisions(p);
            }
            if seen >= expected {
                return;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "only {seen} of {expected} armed nudge timers reached a decision"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    /// **The test this whole change exists for.** Two replicas restore the same
    /// pending nudge and both arm a timer for it — which is what every rollout
    /// does, since `load_pending_nudges` is global. The author must be nudged
    /// **once**.
    #[tokio::test]
    async fn two_replicas_arm_one_nudge_and_exactly_one_fires() {
        let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
        let ephemerals = Arc::new(AtomicUsize::new(0));
        let a = replica(&storage, &ephemerals);
        let b = replica(&storage, &ephemerals);

        let pending = pending_nudge();
        storage
            .save_pending_nudge(DEFAULT_TENANT, &pending)
            .await
            .unwrap();

        Arc::clone(&a).arm_nudge(pending.clone(), Duration::ZERO);
        Arc::clone(&b).arm_nudge(pending, Duration::ZERO);
        settle(&[&a, &b], 2).await;

        assert_eq!(
            ephemerals.load(Ordering::SeqCst),
            1,
            "the author must receive exactly one nudge, not one per replica"
        );
        assert_eq!(
            total(&[&a, &b], names::NUDGES_TOTAL, &[("channel", "slack")]),
            1
        );
        assert_eq!(
            total(&[&a, &b], names::NUDGES_CLAIM_LOST_TOTAL, &[]),
            1,
            "the replica that lost must say so, and say it quietly"
        );
        assert!(
            storage.load_pending_nudges().await.unwrap().is_empty(),
            "the claim consumes the row, so a restart cannot re-arm a sent nudge"
        );
    }

    /// **Self-correction still outranks the claim.** The author replied in the
    /// thread during the grace period, so both replicas must drop the nudge —
    /// winning a claim is permission to deliver, never a reason to.
    #[tokio::test]
    async fn self_correction_wins_over_the_claim() {
        let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
        let ephemerals = Arc::new(AtomicUsize::new(0));
        let a = replica(&storage, &ephemerals);
        let b = replica(&storage, &ephemerals);

        let pending = pending_nudge();
        storage
            .save_pending_nudge(DEFAULT_TENANT, &pending)
            .await
            .unwrap();

        // The author added the missing context themselves.
        let mut followup = event("T1", "2.2");
        followup.thread_root = Some("1.1".into());
        storage
            .record_event(DEFAULT_TENANT, &followup)
            .await
            .unwrap();

        Arc::clone(&a).arm_nudge(pending.clone(), Duration::ZERO);
        Arc::clone(&b).arm_nudge(pending, Duration::ZERO);
        settle(&[&a, &b], 2).await;

        assert_eq!(
            ephemerals.load(Ordering::SeqCst),
            0,
            "nobody may nudge an author who already fixed it"
        );
        assert_eq!(
            total(&[&a, &b], names::NUDGES_CANCELLED_TOTAL, &[]),
            1,
            "the drop is counted once for the fleet, not once per replica"
        );
        assert_eq!(total(&[&a, &b], names::NUDGES_CLAIM_LOST_TOTAL, &[]), 1);
        assert!(storage.load_pending_nudges().await.unwrap().is_empty());
    }

    /// A lost claim is an ordinary outcome, not an error: nothing is delivered,
    /// nothing is counted as a delivery or as a self-correction, no `Err`
    /// escapes, and the only trace is one counter (the log line is `debug`).
    ///
    /// The row is missing here for the reason it is missing in production after
    /// a **button press** or **`/async off`** — the case where there is no
    /// author follow-up to save the author from a second nudge, which is what
    /// made the surviving-timer bug dangerous.
    #[tokio::test]
    async fn a_lost_claim_is_quiet_and_harmless() {
        let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
        let ephemerals = Arc::new(AtomicUsize::new(0));
        let p = replica(&storage, &ephemerals);

        // Deliberately never saved: the nudge was cancelled while the timer was
        // still running.
        Arc::clone(&p).arm_nudge(pending_nudge(), Duration::ZERO);
        settle(&[&p], 1).await;

        assert_eq!(ephemerals.load(Ordering::SeqCst), 0);
        assert_eq!(p.metrics().get(names::NUDGES_CLAIM_LOST_TOTAL, &[]), 1);
        assert_eq!(
            p.metrics()
                .get(names::NUDGES_TOTAL, &[("channel", "slack")]),
            0
        );
        assert_eq!(p.metrics().get(names::NUDGES_CANCELLED_TOTAL, &[]), 0);
    }

    /// A single replica — the shape every self-hosted install runs — is
    /// unaffected: one timer, one claim, one nudge, and the loss counter stays
    /// at zero so it can be alerted on.
    #[tokio::test]
    async fn one_replica_still_nudges_exactly_once() {
        let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
        let ephemerals = Arc::new(AtomicUsize::new(0));
        let p = replica(&storage, &ephemerals);

        let pending = pending_nudge();
        storage
            .save_pending_nudge(DEFAULT_TENANT, &pending)
            .await
            .unwrap();
        Arc::clone(&p).arm_nudge(pending, Duration::ZERO);
        settle(&[&p], 1).await;

        assert_eq!(ephemerals.load(Ordering::SeqCst), 1);
        assert_eq!(
            p.metrics()
                .get(names::NUDGES_TOTAL, &[("channel", "slack")]),
            1
        );
        assert_eq!(p.metrics().get(names::NUDGES_CLAIM_LOST_TOTAL, &[]), 0);
    }

    // ── Surviving a restart ──────────────────────────────────────────────
    //
    // `start_background` is what makes a persisted nudge mean anything: until
    // it is called, the rows are written and never read back. These tests cover
    // the three shapes a restored nudge can have — not due yet, late but still
    // relevant, and too old to be anything but noise — plus the two properties
    // wiring it up must not break: the digest stays off unless asked for, and
    // the claim still elects one deliverer when every replica restores the
    // same nudge.

    /// A nudge whose grace period is still running is re-armed for the time it
    /// has left, not fired on the spot. The row stays, because this process may
    /// not be the one that ends up delivering it.
    #[tokio::test]
    async fn a_nudge_due_in_the_future_is_rearmed_on_boot() {
        let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
        let ephemerals = Arc::new(AtomicUsize::new(0));
        let p = replica(&storage, &ephemerals);

        let pending = pending_nudge_due_in(chrono::Duration::seconds(3600));
        storage
            .save_pending_nudge(DEFAULT_TENANT, &pending)
            .await
            .unwrap();

        let bg = p
            .start_background(DigestConfig::default(), cutoff(900))
            .await;

        assert_eq!(bg.restored, 1, "a nudge still in its grace period is armed");
        assert_eq!(bg.dropped_stale, 0);

        // A negative assertion needs the timer to have had its chance. Without
        // this wait the test passes for the wrong reason: nothing has run yet,
        // so a nudge armed with `Duration::ZERO` — the bug — looks identical to
        // one armed for an hour.
        tokio::time::sleep(Duration::from_millis(100)).await;

        assert_eq!(
            p.scheduler.pending_count(),
            1,
            "the restored nudge must hold a live timer, not have been consumed"
        );
        assert_eq!(
            ephemerals.load(Ordering::SeqCst),
            0,
            "it is not due for an hour; nothing may be sent yet"
        );
        assert_eq!(decisions(&p), 0);
        assert_eq!(
            storage.load_pending_nudges().await.unwrap().len(),
            1,
            "the row survives until someone claims it"
        );
    }

    /// A nudge that came due during a short restart is still worth sending: the
    /// message is minutes old and the thread is still live. It fires as soon as
    /// the schedule is back, through the ordinary self-correction + claim path.
    #[tokio::test]
    async fn a_nudge_overdue_within_the_cutoff_still_fires() {
        let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
        let ephemerals = Arc::new(AtomicUsize::new(0));
        let p = replica(&storage, &ephemerals);

        // A minute late — the shape of any rolling deploy.
        let pending = pending_nudge_due_in(-chrono::Duration::seconds(60));
        storage
            .save_pending_nudge(DEFAULT_TENANT, &pending)
            .await
            .unwrap();

        let bg = p
            .start_background(DigestConfig::default(), cutoff(900))
            .await;
        assert_eq!(bg.restored, 1);
        assert_eq!(bg.dropped_stale, 0);
        settle(&[&p], 1).await;

        assert_eq!(
            ephemerals.load(Ordering::SeqCst),
            1,
            "a nudge one minute late is still a useful nudge"
        );
        assert_eq!(
            p.metrics()
                .get(names::NUDGES_TOTAL, &[("channel", "slack")]),
            1
        );
        assert_eq!(
            p.metrics().get(names::NUDGES_STALE_DROPPED_TOTAL, &[]),
            0,
            "nothing here is stale"
        );
        assert!(storage.load_pending_nudges().await.unwrap().is_empty());
    }

    /// **The failure this guard exists for.** Three days after the fact, a
    /// nudge is not help — it is a bot bringing up something everyone has
    /// forgotten. It must be dropped, and the row must be *consumed* so it is
    /// not reconsidered on every subsequent boot forever.
    #[tokio::test]
    async fn a_nudge_overdue_beyond_the_cutoff_is_dropped_and_its_row_consumed() {
        let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
        let ephemerals = Arc::new(AtomicUsize::new(0));
        let p = replica(&storage, &ephemerals);

        let pending = pending_nudge_due_in(-chrono::Duration::days(3));
        storage
            .save_pending_nudge(DEFAULT_TENANT, &pending)
            .await
            .unwrap();

        let bg = p
            .start_background(DigestConfig::default(), cutoff(900))
            .await;

        assert_eq!(bg.dropped_stale, 1);
        assert_eq!(bg.restored, 0);
        assert_eq!(
            p.scheduler.pending_count(),
            0,
            "a dropped nudge must not leave a timer behind"
        );
        assert_eq!(
            p.metrics().get(names::NUDGES_STALE_DROPPED_TOTAL, &[]),
            1,
            "the drop has to be visible — a silent one is indistinguishable from a bug"
        );
        assert_eq!(ephemerals.load(Ordering::SeqCst), 0);
        assert_eq!(
            p.metrics()
                .get(names::NUDGES_TOTAL, &[("channel", "slack")]),
            0
        );
        assert!(
            storage.load_pending_nudges().await.unwrap().is_empty(),
            "the row is consumed through the claim, not left to rot in the table"
        );

        // And it stays gone: the next boot has nothing to reconsider, so the
        // counter cannot climb once per restart for one dead nudge.
        let again = p
            .start_background(DigestConfig::default(), cutoff(900))
            .await;
        assert_eq!(again.dropped_stale, 0);
        assert_eq!(p.metrics().get(names::NUDGES_STALE_DROPPED_TOTAL, &[]), 1);
    }

    /// Restoring nudges must not switch the digest on as a side effect. The
    /// loop is still a plain per-process interval, so N replicas would deliver
    /// N digests — it starts only when the operator asked for it.
    #[tokio::test]
    async fn the_digest_loop_starts_only_when_it_is_enabled() {
        let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
        let ephemerals = Arc::new(AtomicUsize::new(0));
        let p = replica(&storage, &ephemerals);

        assert!(
            !DigestConfig::default().enabled,
            "the shipped default has to stay off — the rest of this test assumes it"
        );
        let off = p
            .start_background(DigestConfig::default(), cutoff(900))
            .await;
        assert!(
            off.digest.is_none(),
            "no digest loop may run with `[digest] enabled = false`"
        );

        let on = p
            .start_background(
                DigestConfig {
                    enabled: true,
                    ..DigestConfig::default()
                },
                cutoff(900),
            )
            .await;
        let handle = on
            .digest
            .expect("`[digest] enabled = true` must actually start the loop");
        handle.abort();
    }

    /// The claim has to keep working through the restore path, which is where
    /// the fan-out is largest: every replica loads the same global set at boot
    /// and arms its own timer. Two pipelines, one shared storage, one nudge —
    /// the author sees one ephemeral.
    #[tokio::test]
    async fn two_replicas_restoring_the_same_nudge_deliver_exactly_one() {
        let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
        let ephemerals = Arc::new(AtomicUsize::new(0));
        let a = replica(&storage, &ephemerals);
        let b = replica(&storage, &ephemerals);

        // Due shortly *after* boot, so both replicas certainly restore it
        // before either timer fires — the race under test is the claim, not
        // which process finished reading storage first.
        let pending = pending_nudge_due_in(chrono::Duration::milliseconds(250));
        storage
            .save_pending_nudge(DEFAULT_TENANT, &pending)
            .await
            .unwrap();

        let ba = a
            .start_background(DigestConfig::default(), cutoff(900))
            .await;
        let bb = b
            .start_background(DigestConfig::default(), cutoff(900))
            .await;
        assert_eq!(
            (ba.restored, bb.restored),
            (1, 1),
            "both replicas must arm it — the fan-out is the design, the claim is the fix"
        );

        settle(&[&a, &b], 2).await;

        assert_eq!(
            ephemerals.load(Ordering::SeqCst),
            1,
            "a restart must not nudge the author once per replica"
        );
        assert_eq!(
            total(&[&a, &b], names::NUDGES_TOTAL, &[("channel", "slack")]),
            1
        );
        assert_eq!(total(&[&a, &b], names::NUDGES_CLAIM_LOST_TOTAL, &[]), 1);
        assert!(storage.load_pending_nudges().await.unwrap().is_empty());
    }

    /// The drop is a fleet-wide event too. Whichever replica reaches the row
    /// first consumes it through the same claim a delivery takes, so the
    /// counter moves once however many pods booted — otherwise the metric would
    /// read `replicas ×` the number of nudges actually lost.
    #[tokio::test]
    async fn a_stale_nudge_is_dropped_once_across_replicas() {
        let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
        let ephemerals = Arc::new(AtomicUsize::new(0));
        let a = replica(&storage, &ephemerals);
        let b = replica(&storage, &ephemerals);

        storage
            .save_pending_nudge(
                DEFAULT_TENANT,
                &pending_nudge_due_in(-chrono::Duration::days(3)),
            )
            .await
            .unwrap();

        let ba = a
            .start_background(DigestConfig::default(), cutoff(900))
            .await;
        let bb = b
            .start_background(DigestConfig::default(), cutoff(900))
            .await;

        assert_eq!(
            ba.dropped_stale + bb.dropped_stale,
            1,
            "exactly one replica may consume the row"
        );
        assert_eq!(
            total(&[&a, &b], names::NUDGES_STALE_DROPPED_TOTAL, &[]),
            1,
            "the counter moves once for the fleet, not once per replica"
        );
        assert_eq!(ephemerals.load(Ordering::SeqCst), 0);
        assert!(storage.load_pending_nudges().await.unwrap().is_empty());
    }
}
