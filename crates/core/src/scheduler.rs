//! Delayed-nudge scheduler. A nudge waits `nudge_delay_secs` before firing so
//! authors get the chance to add context on their own; a follow-up from the
//! author cancels the pending nudge.
//!
//! ## This map is per process, and that is fine
//!
//! Nothing in here crosses a process boundary, so with N replicas the same
//! nudge is armed N times and all N timers fire. **Timers are not the
//! coordination mechanism — storage is.** Before sending, the fire path claims
//! the nudge with [`crate::storage::Storage::claim_pending_nudge`], a single
//! atomic statement that exactly one caller in the fleet wins; the losers do
//! nothing. So the fan-out is harmless by construction, including the big one
//! at boot where every replica restores every pending nudge.
//!
//! [`NudgeScheduler::cancel`] is local for the same reason: it disarms this
//! process's timer only. The cancellation that travels is deleting the row —
//! another replica's surviving timer then loses its claim and stays quiet.

use dashmap::DashMap;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;
use tokio::task::JoinHandle;

#[derive(Clone, Default)]
pub struct NudgeScheduler {
    pending: Arc<DashMap<String, JoinHandle<()>>>,
}

impl NudgeScheduler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Schedule `fut` to run after `delay`. Re-scheduling the same key
    /// replaces (aborts) the previous pending task.
    pub fn schedule<F>(&self, key: String, delay: Duration, fut: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        if let Some((_, old)) = self.pending.remove(&key) {
            old.abort();
        }
        let pending = Arc::clone(&self.pending);
        let cleanup_key = key.clone();
        let handle = tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            fut.await;
            pending.remove(&cleanup_key);
        });
        self.pending.insert(key, handle);
    }

    /// Cancel a pending nudge (author followed up, message deleted, ...).
    pub fn cancel(&self, key: &str) {
        if let Some((_, handle)) = self.pending.remove(key) {
            handle.abort();
        }
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }
}
