//! Shared fixtures for the integration tests.
//!
//! Compiled into each test binary separately, so a helper only one of them uses
//! would otherwise be reported as dead code in the other.
#![allow(dead_code)]

use ever_async_core::{Charter, PendingNudge};

/// A unique scratch database, removed when the test ends.
///
/// A file rather than `:memory:` on purpose: the upgrade this crate has to get
/// right happens to a file on someone's disk, and a file is also what lets one
/// test hand a database from one backend to another.
pub struct TempDb(std::path::PathBuf);

impl TempDb {
    pub fn new(label: &str) -> Self {
        let mut path = std::env::temp_dir();
        path.push(format!(
            "ever-async-orm-{label}-{}.db",
            uuid::Uuid::new_v4().simple()
        ));
        Self(path)
    }

    /// The plain filesystem path, for fixtures written with rusqlite.
    pub fn path(&self) -> String {
        self.0.to_string_lossy().into_owned()
    }

    /// The same database as a SeaORM connection URL.
    pub fn url(&self) -> String {
        format!("sqlite://{}", self.path())
    }
}

impl Drop for TempDb {
    fn drop(&mut self) {
        // Best effort: a leftover file in the temp directory is harmless, and
        // panicking in a destructor would mask the real failure.
        let _ = std::fs::remove_file(&self.0);
        for suffix in ["-wal", "-shm"] {
            let mut side = self.0.clone();
            side.as_mut_os_string().push(suffix);
            let _ = std::fs::remove_file(&side);
        }
    }
}

pub fn charter_of(rule: &str) -> Charter {
    Charter {
        rules: vec![rule.to_string()],
    }
}

pub fn nudge(tenant: &str, key: &str) -> PendingNudge {
    PendingNudge {
        connection_id: None,
        tenant: tenant.into(),
        message_key: key.into(),
        channel: "slack".into(),
        workspace: "T1".into(),
        conversation: "C1".into(),
        message_id: "1.1".into(),
        author_id: "U1".into(),
        text: "I finished the PR".into(),
        reasons: vec!["no link".into()],
        scheduled_at: chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
        due_at: chrono::DateTime::<chrono::Utc>::UNIX_EPOCH,
    }
}
