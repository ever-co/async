//! Storage abstraction. Default backend is embedded SQLite (zero-dependency
//! single file — EXTREME easy-to-run); `MemoryStorage` backs tests and
//! ephemeral runs. Postgres can arrive later as another impl of [`Storage`].

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

use crate::charter::Charter;
use crate::digest::DigestCounters;
use crate::error::{AsyncError, Result};
use crate::event::InboundEvent;
use crate::policy::ChannelPolicy;

/// A nudge waiting out its grace period, persisted so a restart does not
/// silently drop every pending nudge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PendingNudge {
    pub message_key: String,
    pub channel: String,
    pub workspace: String,
    pub conversation: String,
    pub message_id: String,
    pub author_id: String,
    /// The original message text — the rewrite suggestion is generated when
    /// the nudge fires, so it survives a restart with the nudge.
    #[serde(default)]
    pub text: String,
    pub reasons: Vec<String>,
    /// When the grace period started (self-correction is judged from here).
    pub scheduled_at: DateTime<Utc>,
    /// When the nudge becomes due.
    pub due_at: DateTime<Utc>,
}

impl PendingNudge {
    /// Rebuild the minimal event the LLM needs to suggest a rewrite.
    pub fn to_event(&self) -> InboundEvent {
        InboundEvent {
            channel: self.channel.clone(),
            workspace: self.workspace.clone(),
            conversation: self.conversation.clone(),
            message_id: self.message_id.clone(),
            thread_root: None,
            author: crate::event::UserRef {
                id: self.author_id.clone(),
                display_name: String::new(),
                is_bot: false,
            },
            text: self.text.clone(),
            links: Vec::new(),
            mentions: Vec::new(),
            is_edit: false,
            received_at: self.scheduled_at,
        }
    }
}

#[async_trait]
pub trait Storage: Send + Sync {
    async fn record_event(&self, event: &InboundEvent) -> Result<()>;

    /// Idempotency gate: `true` the first time a message key is seen,
    /// `false` for redeliveries. Platforms retry webhooks aggressively
    /// (Slack resends on any slow ack) and a double nudge is unforgivable.
    async fn claim_event(&self, message_key: &str) -> Result<bool>;

    /// Did the author add a thread reply (or edit) under `root` after `since`?
    async fn has_author_followup(
        &self,
        channel: &str,
        conversation: &str,
        root: &str,
        author_id: &str,
        since: DateTime<Utc>,
    ) -> Result<bool>;

    async fn get_policy(&self, channel: &str, conversation: &str) -> Result<Option<ChannelPolicy>>;
    async fn set_policy(
        &self,
        channel: &str,
        conversation: &str,
        policy: &ChannelPolicy,
    ) -> Result<()>;

    /// Workspace charter override; `None` means "use the configured default".
    async fn get_charter(&self) -> Result<Option<Charter>>;
    async fn set_charter(&self, charter: &Charter) -> Result<()>;

    async fn save_pending_nudge(&self, nudge: &PendingNudge) -> Result<()>;
    async fn delete_pending_nudge(&self, message_key: &str) -> Result<()>;
    /// Every nudge still pending, for restoring the schedule after a restart.
    async fn load_pending_nudges(&self) -> Result<Vec<PendingNudge>>;

    async fn record_nudge(&self, message_key: &str, author_id: &str) -> Result<()>;
    async fn record_context_attached(&self, message_key: &str, items: u32) -> Result<()>;

    async fn counters_since(&self, since: DateTime<Utc>) -> Result<DigestCounters>;
}

// ─── In-memory backend ────────────────────────────────────────────────────

#[derive(Default)]
struct MemoryInner {
    events: Vec<InboundEvent>,
    claimed: HashSet<String>,
    policies: HashMap<(String, String), ChannelPolicy>,
    charter: Option<Charter>,
    pending: HashMap<String, PendingNudge>,
    nudges: Vec<(String, String, DateTime<Utc>)>,
    contexts: Vec<(String, u32, DateTime<Utc>)>,
}

/// Non-persistent backend for tests and `--storage memory` runs.
#[derive(Default)]
pub struct MemoryStorage {
    inner: Mutex<MemoryInner>,
}

impl MemoryStorage {
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, MemoryInner>> {
        self.inner
            .lock()
            .map_err(|_| AsyncError::Storage("memory storage poisoned".into()))
    }
}

#[async_trait]
impl Storage for MemoryStorage {
    async fn record_event(&self, event: &InboundEvent) -> Result<()> {
        self.lock()?.events.push(event.clone());
        Ok(())
    }

    async fn claim_event(&self, message_key: &str) -> Result<bool> {
        Ok(self.lock()?.claimed.insert(message_key.to_string()))
    }

    async fn has_author_followup(
        &self,
        channel: &str,
        conversation: &str,
        root: &str,
        author_id: &str,
        since: DateTime<Utc>,
    ) -> Result<bool> {
        Ok(self.lock()?.events.iter().any(|e| {
            e.channel == channel
                && e.conversation == conversation
                && e.author.id == author_id
                && e.received_at > since
                && (e.thread_root.as_deref() == Some(root) || (e.is_edit && e.message_id == root))
        }))
    }

    async fn get_policy(&self, channel: &str, conversation: &str) -> Result<Option<ChannelPolicy>> {
        Ok(self
            .lock()?
            .policies
            .get(&(channel.to_string(), conversation.to_string()))
            .cloned())
    }

    async fn set_policy(
        &self,
        channel: &str,
        conversation: &str,
        policy: &ChannelPolicy,
    ) -> Result<()> {
        self.lock()?.policies.insert(
            (channel.to_string(), conversation.to_string()),
            policy.clone(),
        );
        Ok(())
    }

    async fn get_charter(&self) -> Result<Option<Charter>> {
        Ok(self.lock()?.charter.clone())
    }

    async fn set_charter(&self, charter: &Charter) -> Result<()> {
        self.lock()?.charter = Some(charter.clone());
        Ok(())
    }

    async fn save_pending_nudge(&self, nudge: &PendingNudge) -> Result<()> {
        self.lock()?
            .pending
            .insert(nudge.message_key.clone(), nudge.clone());
        Ok(())
    }

    async fn delete_pending_nudge(&self, message_key: &str) -> Result<()> {
        self.lock()?.pending.remove(message_key);
        Ok(())
    }

    async fn load_pending_nudges(&self) -> Result<Vec<PendingNudge>> {
        Ok(self.lock()?.pending.values().cloned().collect())
    }

    async fn record_nudge(&self, message_key: &str, author_id: &str) -> Result<()> {
        self.lock()?
            .nudges
            .push((message_key.to_string(), author_id.to_string(), Utc::now()));
        Ok(())
    }

    async fn record_context_attached(&self, message_key: &str, items: u32) -> Result<()> {
        self.lock()?
            .contexts
            .push((message_key.to_string(), items, Utc::now()));
        Ok(())
    }

    async fn counters_since(&self, since: DateTime<Utc>) -> Result<DigestCounters> {
        let inner = self.lock()?;
        Ok(DigestCounters {
            events_seen: inner
                .events
                .iter()
                .filter(|e| e.received_at > since)
                .count() as u64,
            nudges_sent: inner.nudges.iter().filter(|(_, _, at)| *at > since).count() as u64,
            context_items_attached: inner
                .contexts
                .iter()
                .filter(|(_, _, at)| *at > since)
                .map(|(_, n, _)| u64::from(*n))
                .sum(),
        })
    }
}

// ─── SQLite backend (feature = "sqlite", on by default) ───────────────────

#[cfg(feature = "sqlite")]
mod sqlite {
    use super::*;
    use rusqlite::Connection;

    /// Embedded single-file backend. Connection access is serialized behind a
    /// mutex; statements are sub-millisecond at MVP scale.
    pub struct SqliteStorage {
        conn: Mutex<Connection>,
    }

    impl SqliteStorage {
        pub fn open(path: &str) -> Result<Self> {
            let conn = Connection::open(path)
                .map_err(|e| AsyncError::Storage(format!("open {path}: {e}")))?;
            conn.execute_batch(
                "PRAGMA journal_mode=WAL;
                CREATE TABLE IF NOT EXISTS events (
                    channel TEXT NOT NULL,
                    conversation TEXT NOT NULL,
                    message_id TEXT NOT NULL,
                    thread_root TEXT,
                    author_id TEXT NOT NULL,
                    is_edit INTEGER NOT NULL DEFAULT 0,
                    received_at_ms INTEGER NOT NULL
                );
                CREATE INDEX IF NOT EXISTS idx_events_thread
                    ON events (channel, conversation, author_id, received_at_ms);
                CREATE TABLE IF NOT EXISTS seen_events (
                    message_key TEXT PRIMARY KEY,
                    at_ms INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS policies (
                    channel TEXT NOT NULL,
                    conversation TEXT NOT NULL,
                    json TEXT NOT NULL,
                    PRIMARY KEY (channel, conversation)
                );
                CREATE TABLE IF NOT EXISTS settings (
                    key TEXT PRIMARY KEY,
                    json TEXT NOT NULL
                );
                CREATE TABLE IF NOT EXISTS pending_nudges (
                    message_key TEXT PRIMARY KEY,
                    json TEXT NOT NULL,
                    due_at_ms INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS nudges (
                    message_key TEXT NOT NULL,
                    author_id TEXT NOT NULL,
                    at_ms INTEGER NOT NULL
                );
                CREATE TABLE IF NOT EXISTS contexts (
                    message_key TEXT NOT NULL,
                    items INTEGER NOT NULL,
                    at_ms INTEGER NOT NULL
                );",
            )
            .map_err(|e| AsyncError::Storage(format!("migrate: {e}")))?;
            Ok(Self {
                conn: Mutex::new(conn),
            })
        }

        fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>> {
            self.conn
                .lock()
                .map_err(|_| AsyncError::Storage("sqlite lock poisoned".into()))
        }
    }

    #[async_trait]
    impl Storage for SqliteStorage {
        async fn record_event(&self, event: &InboundEvent) -> Result<()> {
            self.lock()?
                .execute(
                    "INSERT INTO events
                     (channel, conversation, message_id, thread_root, author_id, is_edit, received_at_ms)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                    rusqlite::params![
                        event.channel,
                        event.conversation,
                        event.message_id,
                        event.thread_root,
                        event.author.id,
                        event.is_edit as i64,
                        event.received_at.timestamp_millis(),
                    ],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(())
        }

        async fn claim_event(&self, message_key: &str) -> Result<bool> {
            let inserted = self
                .lock()?
                .execute(
                    "INSERT OR IGNORE INTO seen_events (message_key, at_ms) VALUES (?1, ?2)",
                    rusqlite::params![message_key, Utc::now().timestamp_millis()],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(inserted == 1)
        }

        async fn has_author_followup(
            &self,
            channel: &str,
            conversation: &str,
            root: &str,
            author_id: &str,
            since: DateTime<Utc>,
        ) -> Result<bool> {
            let count: i64 = self
                .lock()?
                .query_row(
                    "SELECT COUNT(*) FROM events
                     WHERE channel = ?1 AND conversation = ?2 AND author_id = ?3
                       AND received_at_ms > ?4
                       AND (thread_root = ?5 OR (is_edit = 1 AND message_id = ?5))",
                    rusqlite::params![
                        channel,
                        conversation,
                        author_id,
                        since.timestamp_millis(),
                        root
                    ],
                    |row| row.get(0),
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(count > 0)
        }

        async fn get_policy(
            &self,
            channel: &str,
            conversation: &str,
        ) -> Result<Option<ChannelPolicy>> {
            let json: Option<String> = self
                .lock()?
                .query_row(
                    "SELECT json FROM policies WHERE channel = ?1 AND conversation = ?2",
                    rusqlite::params![channel, conversation],
                    |row| row.get(0),
                )
                .map(Some)
                .or_else(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    other => Err(AsyncError::Storage(other.to_string())),
                })?;
            match json {
                None => Ok(None),
                Some(j) => serde_json::from_str(&j)
                    .map(Some)
                    .map_err(|e| AsyncError::Storage(format!("policy decode: {e}"))),
            }
        }

        async fn set_policy(
            &self,
            channel: &str,
            conversation: &str,
            policy: &ChannelPolicy,
        ) -> Result<()> {
            let json = serde_json::to_string(policy)
                .map_err(|e| AsyncError::Storage(format!("policy encode: {e}")))?;
            self.lock()?
                .execute(
                    "INSERT INTO policies (channel, conversation, json) VALUES (?1, ?2, ?3)
                     ON CONFLICT (channel, conversation) DO UPDATE SET json = excluded.json",
                    rusqlite::params![channel, conversation, json],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(())
        }

        async fn get_charter(&self) -> Result<Option<Charter>> {
            let json: Option<String> = self
                .lock()?
                .query_row(
                    "SELECT json FROM settings WHERE key = 'charter'",
                    [],
                    |row| row.get(0),
                )
                .map(Some)
                .or_else(|e| match e {
                    rusqlite::Error::QueryReturnedNoRows => Ok(None),
                    other => Err(AsyncError::Storage(other.to_string())),
                })?;
            match json {
                None => Ok(None),
                Some(j) => serde_json::from_str(&j)
                    .map(Some)
                    .map_err(|e| AsyncError::Storage(format!("charter decode: {e}"))),
            }
        }

        async fn set_charter(&self, charter: &Charter) -> Result<()> {
            let json = serde_json::to_string(charter)
                .map_err(|e| AsyncError::Storage(format!("charter encode: {e}")))?;
            self.lock()?
                .execute(
                    "INSERT INTO settings (key, json) VALUES ('charter', ?1)
                     ON CONFLICT (key) DO UPDATE SET json = excluded.json",
                    rusqlite::params![json],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(())
        }

        async fn save_pending_nudge(&self, nudge: &PendingNudge) -> Result<()> {
            let json = serde_json::to_string(nudge)
                .map_err(|e| AsyncError::Storage(format!("nudge encode: {e}")))?;
            self.lock()?
                .execute(
                    "INSERT INTO pending_nudges (message_key, json, due_at_ms) VALUES (?1, ?2, ?3)
                     ON CONFLICT (message_key) DO UPDATE SET
                        json = excluded.json, due_at_ms = excluded.due_at_ms",
                    rusqlite::params![nudge.message_key, json, nudge.due_at.timestamp_millis()],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(())
        }

        async fn delete_pending_nudge(&self, message_key: &str) -> Result<()> {
            self.lock()?
                .execute(
                    "DELETE FROM pending_nudges WHERE message_key = ?1",
                    rusqlite::params![message_key],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(())
        }

        async fn load_pending_nudges(&self) -> Result<Vec<PendingNudge>> {
            let conn = self.lock()?;
            let mut stmt = conn
                .prepare("SELECT json FROM pending_nudges ORDER BY due_at_ms ASC")
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            let rows = stmt
                .query_map([], |row| row.get::<_, String>(0))
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            let mut out = Vec::new();
            for row in rows {
                let json = row.map_err(|e| AsyncError::Storage(e.to_string()))?;
                match serde_json::from_str(&json) {
                    Ok(n) => out.push(n),
                    // A row written by an older schema is dropped, not fatal:
                    // losing one nudge beats refusing to boot.
                    Err(e) => tracing::warn!(error = %e, "skipping undecodable pending nudge"),
                }
            }
            Ok(out)
        }

        async fn record_nudge(&self, message_key: &str, author_id: &str) -> Result<()> {
            self.lock()?
                .execute(
                    "INSERT INTO nudges (message_key, author_id, at_ms) VALUES (?1, ?2, ?3)",
                    rusqlite::params![message_key, author_id, Utc::now().timestamp_millis()],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(())
        }

        async fn record_context_attached(&self, message_key: &str, items: u32) -> Result<()> {
            self.lock()?
                .execute(
                    "INSERT INTO contexts (message_key, items, at_ms) VALUES (?1, ?2, ?3)",
                    rusqlite::params![message_key, items, Utc::now().timestamp_millis()],
                )
                .map_err(|e| AsyncError::Storage(e.to_string()))?;
            Ok(())
        }

        async fn counters_since(&self, since: DateTime<Utc>) -> Result<DigestCounters> {
            let conn = self.lock()?;
            let ms = since.timestamp_millis();
            let q = |sql: &str| -> Result<i64> {
                conn.query_row(sql, rusqlite::params![ms], |row| row.get(0))
                    .map_err(|e| AsyncError::Storage(e.to_string()))
            };
            Ok(DigestCounters {
                events_seen: q("SELECT COUNT(*) FROM events WHERE received_at_ms > ?1")? as u64,
                nudges_sent: q("SELECT COUNT(*) FROM nudges WHERE at_ms > ?1")? as u64,
                context_items_attached: q(
                    "SELECT COALESCE(SUM(items), 0) FROM contexts WHERE at_ms > ?1",
                )? as u64,
            })
        }
    }
}

#[cfg(feature = "sqlite")]
pub use sqlite::SqliteStorage;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn claim_event_is_idempotent() {
        let s = MemoryStorage::new();
        assert!(s.claim_event("slack:C1:1.1").await.unwrap());
        assert!(!s.claim_event("slack:C1:1.1").await.unwrap());
        assert!(s.claim_event("slack:C1:2.2").await.unwrap());
    }

    #[tokio::test]
    async fn pending_nudges_roundtrip() {
        let s = MemoryStorage::new();
        let n = PendingNudge {
            message_key: "slack:C1:1.1".into(),
            channel: "slack".into(),
            workspace: "T1".into(),
            conversation: "C1".into(),
            message_id: "1.1".into(),
            author_id: "U1".into(),
            text: "I finished the PR".into(),
            reasons: vec!["no link".into()],
            scheduled_at: Utc::now(),
            due_at: Utc::now(),
        };
        s.save_pending_nudge(&n).await.unwrap();
        assert_eq!(s.load_pending_nudges().await.unwrap(), vec![n.clone()]);
        s.delete_pending_nudge(&n.message_key).await.unwrap();
        assert!(s.load_pending_nudges().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn charter_override_roundtrips() {
        let s = MemoryStorage::new();
        assert!(s.get_charter().await.unwrap().is_none());
        let c = Charter {
            rules: vec!["Always link the ticket.".into()],
        };
        s.set_charter(&c).await.unwrap();
        assert_eq!(s.get_charter().await.unwrap(), Some(c));
    }
}
