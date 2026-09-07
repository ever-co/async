//! Renewable leases coordinate receivers across replicas. The clock deadline
//! also fences a paused process before it can forward any more queued events.
use super::ConnectionRuntime;
use crate::{chrono::Utc, AsyncError, Pipeline, ResolvedConnection, Result, TenantConnection};
use std::{
    collections::HashMap,
    sync::{atomic::Ordering, Arc, Weak},
    time::Duration,
};
use tokio::{
    sync::mpsc,
    task::JoinHandle,
    time::{Instant, MissedTickBehavior},
};

const RENEW: Duration = Duration::from_secs(10);
const TTL_SECS: i64 = 30;
const LOOKUP_TIMEOUT: Duration = Duration::from_secs(3);

fn gateway_scope(record: &TenantConnection) -> Option<(String, String)> {
    let app = record
        .settings
        .get("application_id")?
        .as_str()
        .filter(|id| !id.is_empty())?;
    let workspace = record.workspace.as_deref().filter(|id| !id.is_empty())?;
    Some((app.to_owned(), workspace.to_owned()))
}

struct Worker {
    revision: u64,
    handle: JoinHandle<()>,
    next_start: Instant,
}
struct Workers(HashMap<String, Worker>);
impl Drop for Workers {
    fn drop(&mut self) {
        for worker in self.0.values() {
            worker.handle.abort();
        }
    }
}

impl ConnectionRuntime {
    pub fn start_sources(self: &Arc<Self>, pipeline: Weak<Pipeline>) -> Option<JoinHandle<()>> {
        if self.sources_started.swap(true, Ordering::SeqCst) {
            return None;
        }
        let runtime = self.clone();
        Some(tokio::spawn(async move {
            let mut workers = Workers(HashMap::new());
            let mut tick = tokio::time::interval(RENEW);
            tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
            loop {
                tick.tick().await;
                if pipeline.strong_count() == 0 {
                    break;
                }
                let records =
                    match tokio::time::timeout(LOOKUP_TIMEOUT, runtime.storage.load_connections())
                        .await
                    {
                        Ok(Ok(records)) => records,
                        _ => {
                            for (_, worker) in workers.0.drain() {
                                worker.handle.abort();
                            }
                            continue;
                        }
                    };
                // A duplicated saved app/guild also makes its shared callback
                // ambiguous. Withhold all of those receivers, rather than send
                // duplicate nudges under separate connection message keys.
                let mut scopes = HashMap::new();
                for record in records
                    .iter()
                    .filter(|r| r.enabled && r.provider == "discord")
                {
                    if let Some(scope) = gateway_scope(record) {
                        *scopes.entry(scope).or_insert(0usize) += 1;
                    }
                }
                let eligible: HashMap<_, _> = records
                    .into_iter()
                    .filter(|r| {
                        r.enabled
                            && r.provider == "discord"
                            && r.settings
                                .get("gateway_message_content_enabled")
                                .and_then(|v| v.as_bool())
                                == Some(true)
                            && gateway_scope(r).is_some_and(|scope| scopes.get(&scope) == Some(&1))
                    })
                    .map(|r| (r.id.clone(), r))
                    .collect();
                workers.0.retain(|id, worker| {
                    let same = eligible
                        .get(id)
                        .is_some_and(|r| r.revision == worker.revision);
                    if !same {
                        worker.handle.abort();
                    }
                    same
                });
                for (id, record) in eligible {
                    if workers
                        .0
                        .get(&id)
                        .is_some_and(|w| !w.handle.is_finished() || Instant::now() < w.next_start)
                    {
                        continue;
                    }
                    let revision = record.revision;
                    let this = runtime.clone();
                    let target = pipeline.clone();
                    let handle = tokio::spawn(async move {
                        if let Err(error) = this.receive_source(record, target).await {
                            tracing::warn!(error=%error,"connection receiver stopped; retrying after backoff");
                        }
                    });
                    workers.0.insert(
                        id,
                        Worker {
                            revision,
                            handle,
                            next_start: Instant::now() + Duration::from_secs(60),
                        },
                    );
                }
            }
        }))
    }

    async fn receive_source(
        self: Arc<Self>,
        record: TenantConnection,
        pipeline: Weak<Pipeline>,
    ) -> Result<()> {
        let holder = uuid::Uuid::new_v4().to_string();
        if !self.renew_source(&record, &holder).await? {
            return Ok(());
        }
        let outcome = self.run_leased_source(&record, &holder, pipeline).await;
        // Expiry remains the recovery path if release fails or this future is aborted.
        let _ = tokio::time::timeout(
            LOOKUP_TIMEOUT,
            self.storage
                .release_connection_lease(&record.tenant, &record.id, &holder),
        )
        .await;
        outcome
    }

    async fn renew_source(&self, record: &TenantConnection, holder: &str) -> Result<bool> {
        let current = tokio::time::timeout(
            LOOKUP_TIMEOUT,
            self.storage.get_connection(&record.tenant, &record.id),
        )
        .await
        .map_err(|_| AsyncError::Storage("source connection lookup timed out".into()))??;
        if !current.is_some_and(|r| {
            r.enabled
                && r.revision == record.revision
                && r.workspace == record.workspace
                && r.provider == record.provider
        }) {
            return Ok(false);
        }
        let Some(workspace) = record.workspace.as_deref() else {
            return Ok(false);
        };
        let binding = tokio::time::timeout(
            LOOKUP_TIMEOUT,
            self.storage.workspace_binding(&record.provider, workspace),
        )
        .await
        .map_err(|_| AsyncError::Storage("source workspace lookup timed out".into()))??;
        if binding.is_none_or(|b| b.tenant != record.tenant) {
            return Ok(false);
        }
        let now = Utc::now().timestamp();
        tokio::time::timeout(
            LOOKUP_TIMEOUT,
            self.storage.try_acquire_connection_lease(
                &record.tenant,
                &record.id,
                holder,
                now,
                now + TTL_SECS,
            ),
        )
        .await
        .map_err(|_| AsyncError::Storage("source lease renewal timed out".into()))?
    }

    async fn run_leased_source(
        &self,
        record: &TenantConnection,
        holder: &str,
        pipeline: Weak<Pipeline>,
    ) -> Result<()> {
        let resolved = ResolvedConnection {
            record: record.clone(),
            secrets: self.cipher.decrypt(record)?,
        };
        let (tx, mut rx) = mpsc::channel(128);
        let source = self.factory.run_source(&resolved, self.storage.clone(), tx);
        tokio::pin!(source);
        let mut renew = tokio::time::interval_at(Instant::now() + RENEW, RENEW);
        renew.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut deadline = Instant::now() + Duration::from_secs(TTL_SECS as u64 - 5);
        loop {
            tokio::select! {
                biased;
                _=renew.tick()=> {
                    if Instant::now()>=deadline || !self.renew_source(record,holder).await? {return Ok(());}
                    deadline=Instant::now()+Duration::from_secs(TTL_SECS as u64-5);
                }
                result=&mut source=>return result,
                event=rx.recv()=> {
                    let Some(mut event)=event else {return Ok(());};
                    if Instant::now()>=deadline {return Ok(());}
                    if event.channel!=record.provider || Some(event.workspace.as_str())!=record.workspace.as_deref() {continue;}
                    event.connection_id=Some(record.id.clone());event.tenant=record.tenant.clone();
                    let Some(pipeline)=pipeline.upgrade() else {return Ok(());};
                    tokio::spawn(async move {
                        if let Err(error)=pipeline.process_event(event).await {
                            tracing::warn!(error=%error,"Gateway event processing failed");
                        }
                    });
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::*;
    use std::{
        collections::BTreeMap,
        sync::{
            atomic::{AtomicUsize, Ordering},
            Mutex,
        },
    };

    #[derive(Default)]
    struct Source {
        active: Arc<AtomicUsize>,
        snapshots: Mutex<Vec<String>>,
    }
    struct Active(Arc<AtomicUsize>);
    impl Drop for Active {
        fn drop(&mut self) {
            self.0.fetch_sub(1, Ordering::SeqCst);
        }
    }
    #[async_trait]
    impl ConnectionFactory for Source {
        async fn verify(&self, _: &ResolvedConnection) -> Result<VerifiedConnection> {
            unreachable!()
        }
        fn channel(&self, _: &ResolvedConnection) -> Result<Arc<dyn ChannelPlugin>> {
            unreachable!()
        }
        fn connector(
            &self,
            _: &ResolvedConnection,
            _: &ResolveQuery,
        ) -> Result<Arc<dyn ConnectorPlugin>> {
            unreachable!()
        }
        async fn run_source(
            &self,
            c: &ResolvedConnection,
            _: Arc<dyn Storage>,
            _: mpsc::Sender<InboundEvent>,
        ) -> Result<()> {
            self.active.fetch_add(1, Ordering::SeqCst);
            let _active = Active(self.active.clone());
            self.snapshots
                .lock()
                .unwrap()
                .push(c.secrets.get("bot_token").unwrap().into());
            std::future::pending().await
        }
    }
    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }
    async fn fixture() -> (Arc<ConnectionRuntime>, Arc<Source>, TenantConnection) {
        let storage: Arc<dyn Storage> = Arc::new(MemoryStorage::new());
        let cipher =
            ConnectionCipher::from_base64("BwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwcHBwc=").unwrap();
        let source = Arc::new(Source::default());
        let record = TenantConnection {
            id: uuid::Uuid::new_v4().to_string(),
            tenant: "alpha".into(),
            provider: "discord".into(),
            label: "test".into(),
            enabled: true,
            settings: serde_json::json!({"gateway_message_content_enabled":true,"application_id":"456"}),
            workspace: Some("123".into()),
            revision: 1,
            encrypted_secrets: cipher
                .encrypt(
                    "alpha",
                    "placeholder",
                    "discord",
                    &ConnectionSecrets::default(),
                )
                .unwrap(),
        };
        let runtime = ConnectionRuntime::new(storage, cipher, source.clone());
        let record = save(&runtime, record, None, "first").await;
        (runtime, source, record)
    }
    async fn save(
        runtime: &ConnectionRuntime,
        mut record: TenantConnection,
        previous: Option<u64>,
        secret: &str,
    ) -> TenantConnection {
        record.encrypted_secrets = runtime
            .cipher
            .encrypt(
                &record.tenant,
                &record.id,
                &record.provider,
                &ConnectionSecrets::new(BTreeMap::from([("bot_token".into(), secret.into())])),
            )
            .unwrap();
        let binding = WorkspaceBinding {
            channel: record.provider.clone(),
            workspace: record.workspace.clone().unwrap(),
            tenant: record.tenant.clone(),
            label: record.label.clone(),
            installed_at: Utc::now(),
        };
        assert!(runtime
            .storage
            .save_connection(&record.tenant, &record, previous, Some(&binding))
            .await
            .unwrap());
        record
    }

    #[tokio::test(start_paused = true)]
    async fn replicas_share_one_receiver_and_disable_stops_it_before_restart() {
        let (runtime, source, mut record) = fixture().await;
        let one = tokio::spawn(runtime.clone().receive_source(record.clone(), Weak::new()));
        let two = tokio::spawn(runtime.clone().receive_source(record.clone(), Weak::new()));
        settle().await;
        assert_eq!(source.active.load(Ordering::SeqCst), 1);
        record.enabled = false;
        record.revision += 1;
        record = save(&runtime, record, Some(1), "first").await;
        tokio::time::advance(RENEW).await;
        settle().await;
        one.await.unwrap().unwrap();
        two.await.unwrap().unwrap();
        assert_eq!(source.active.load(Ordering::SeqCst), 0);
        record.enabled = true;
        record.revision += 1;
        record = save(&runtime, record, Some(2), "rotated").await;
        let restarted = tokio::spawn(runtime.clone().receive_source(record, Weak::new()));
        settle().await;
        assert_eq!(source.active.load(Ordering::SeqCst), 1);
        assert_eq!(*source.snapshots.lock().unwrap(), vec!["first", "rotated"]);
        restarted.abort();
        let _ = restarted.await;
        assert_eq!(source.active.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn lost_lease_fences_receiver_and_preserves_new_holders_lease() {
        let (runtime, source, record) = fixture().await;
        let receiver = tokio::spawn(runtime.clone().receive_source(record.clone(), Weak::new()));
        settle().await;
        assert_eq!(source.active.load(Ordering::SeqCst), 1);
        let future = Utc::now().timestamp() + 31;
        assert!(runtime
            .storage
            .try_acquire_connection_lease(
                &record.tenant,
                &record.id,
                "new-holder",
                future,
                future + 30
            )
            .await
            .unwrap());
        tokio::time::advance(RENEW).await;
        settle().await;
        receiver.await.unwrap().unwrap();
        assert_eq!(source.active.load(Ordering::SeqCst), 0);
        assert!(!runtime
            .storage
            .try_acquire_connection_lease(
                &record.tenant,
                &record.id,
                "third-holder",
                future,
                future + 30
            )
            .await
            .unwrap());
    }

    #[tokio::test(start_paused = true)]
    async fn independent_connections_run_together_and_rotation_cancels_only_old_snapshot() {
        let (runtime, source, mut record) = fixture().await;
        let mut other = record.clone();
        other.id = uuid::Uuid::new_v4().to_string();
        other.tenant = "beta".into();
        other.workspace = Some("456".into());
        other = save(&runtime, other, None, "other").await;
        let one = tokio::spawn(runtime.clone().receive_source(record.clone(), Weak::new()));
        let two = tokio::spawn(runtime.clone().receive_source(other, Weak::new()));
        settle().await;
        assert_eq!(source.active.load(Ordering::SeqCst), 2);
        record.revision += 1;
        save(&runtime, record, Some(1), "rotated").await;
        tokio::time::advance(RENEW).await;
        settle().await;
        one.await.unwrap().unwrap();
        assert_eq!(source.active.load(Ordering::SeqCst), 1);
        two.abort();
        let _ = two.await;
        assert_eq!(source.active.load(Ordering::SeqCst), 0);
    }

    #[tokio::test(start_paused = true)]
    async fn supervisor_withholds_duplicate_application_guild_until_one_is_disabled() {
        let (runtime, source, record) = fixture().await;
        let mut duplicate = record.clone();
        duplicate.id = uuid::Uuid::new_v4().to_string();
        duplicate = save(&runtime, duplicate, None, "duplicate").await;
        let pipeline = Pipeline::with_connections(
            Arc::new(PluginRegistry::new()),
            runtime.storage.clone(),
            ChannelPolicy::default(),
            Charter::default(),
            Some(runtime.clone()),
        );
        let supervisor = runtime.start_sources(Arc::downgrade(&pipeline)).unwrap();
        settle().await;
        assert_eq!(
            source.active.load(Ordering::SeqCst),
            0,
            "ambiguous saved installations cannot run duplicate receivers"
        );
        duplicate.settings["gateway_message_content_enabled"] = serde_json::json!(false);
        duplicate.revision += 1;
        duplicate = save(&runtime, duplicate, Some(1), "duplicate").await;
        tokio::time::advance(RENEW).await;
        settle().await;
        assert_eq!(
            source.active.load(Ordering::SeqCst),
            0,
            "an enabled interaction-only duplicate remains ambiguous"
        );
        duplicate.enabled = false;
        duplicate.revision += 1;
        save(&runtime, duplicate, Some(2), "duplicate").await;
        tokio::time::advance(RENEW).await;
        settle().await;
        assert_eq!(source.active.load(Ordering::SeqCst), 1);
        supervisor.abort();
        let _ = supervisor.await;
        settle().await;
        assert_eq!(source.active.load(Ordering::SeqCst), 0);
    }
}
