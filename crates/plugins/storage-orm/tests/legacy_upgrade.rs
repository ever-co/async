//! **The test this crate exists to pass.**
//!
//! A company self-hosting Ever Async has an `everasync.db` on disk, written by
//! the old hand-rolled schema — possibly from before tenancy existed at all.
//! Switching them to `driver = "orm"` must adopt that file: keep every row,
//! keep de-duplication working, and leave them in the single implicit tenant
//! they have always effectively been in. Not wiped, and not rejected.
//!
//! The fixtures below are written with **rusqlite** — the very driver the old
//! backend used — so what SeaORM opens is a genuine old file rather than this
//! crate's idea of one.

use chrono::{DateTime, Utc};
use ever_async_core::{ChannelPolicy, Storage, DEFAULT_TENANT};
use ever_async_storage_orm::OrmStorage;

mod support;
use support::{charter_of, TempDb};

/// The pre-tenancy schema, byte for byte as it shipped: no `tenant` column
/// anywhere, `settings` keyed on `key` alone, and an `idx_events_thread` that
/// does not lead with a tenant.
const LEGACY_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS events (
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
    );";

/// Write a database in the pre-tenancy shape, with a row in every table.
fn write_legacy_database(path: &str) {
    let conn = rusqlite::Connection::open(path).expect("open the legacy fixture");
    conn.execute_batch(LEGACY_SCHEMA).expect("legacy schema");

    conn.execute(
        "INSERT INTO settings (key, json) VALUES ('charter', ?1)",
        rusqlite::params![serde_json::to_string(&charter_of("Old rule.")).unwrap()],
    )
    .expect("legacy charter");

    conn.execute(
        "INSERT INTO policies (channel, conversation, json) VALUES ('slack', 'C1', ?1)",
        rusqlite::params![serde_json::to_string(&ChannelPolicy {
            nudge_delay_secs: 99,
            ..ChannelPolicy::default()
        })
        .unwrap()],
    )
    .expect("legacy policy");

    conn.execute(
        "INSERT INTO seen_events (message_key, at_ms) VALUES ('slack:C1:1.1', 1)",
        [],
    )
    .expect("legacy claim");

    conn.execute(
        "INSERT INTO nudges (message_key, author_id, at_ms) VALUES ('slack:C1:1.1', 'U1', 1)",
        [],
    )
    .expect("legacy nudge");

    conn.execute(
        "INSERT INTO contexts (message_key, items, at_ms) VALUES ('slack:C1:1.1', 2, 1)",
        [],
    )
    .expect("legacy context");

    conn.execute(
        "INSERT INTO events
         (channel, conversation, message_id, thread_root, author_id, is_edit, received_at_ms)
         VALUES ('slack', 'C1', '2.2', '1.1', 'U1', 0, 5000)",
        [],
    )
    .expect("legacy event");

    // A nudge blob with no `tenant` key at all, exactly as an older build
    // serialized it.
    let legacy_json = serde_json::json!({
        "message_key": "slack:C1:1.1",
        "channel": "slack",
        "workspace": "T1",
        "conversation": "C1",
        "message_id": "1.1",
        "author_id": "U1",
        "text": "I finished the PR",
        "reasons": ["no link"],
        "scheduled_at": "1970-01-01T00:00:00Z",
        "due_at": "1970-01-01T00:00:00Z",
    })
    .to_string();
    conn.execute(
        "INSERT INTO pending_nudges (message_key, json, due_at_ms)
         VALUES ('slack:C1:1.1', ?1, 0)",
        rusqlite::params![legacy_json],
    )
    .expect("legacy pending nudge");
}

/// Every index on a table, as SQLite itself reports it.
fn index_sql(path: &str, name: &str) -> Option<String> {
    let conn = rusqlite::Connection::open(path).expect("reopen to inspect");
    conn.query_row(
        "SELECT COALESCE(sql, '') FROM sqlite_master WHERE type = 'index' AND name = ?1",
        rusqlite::params![name],
        |row| row.get::<_, String>(0),
    )
    .ok()
}

/// A pre-tenancy database is adopted in place: every row survives, and every
/// one of them lands in the default tenant.
#[tokio::test]
async fn a_pre_tenancy_database_keeps_its_rows_under_the_default_tenant() {
    let db = TempDb::new("legacy");
    write_legacy_database(&db.path());

    let storage = OrmStorage::connect(&db.url())
        .await
        .expect("the old file should be adopted, not rejected");

    // ── The rows the self-hosted install had are all still readable ──────
    assert_eq!(
        storage.get_charter(DEFAULT_TENANT).await.unwrap(),
        Some(charter_of("Old rule.")),
        "the charter written before tenancy must survive"
    );
    assert_eq!(
        storage
            .get_policy(DEFAULT_TENANT, "slack", "C1")
            .await
            .unwrap()
            .map(|p| p.nudge_delay_secs),
        Some(99),
        "the per-conversation policy must survive"
    );

    // The claim survived, so a redelivery of an old message is still recognised
    // as a duplicate rather than nudging somebody a second time.
    assert!(
        !storage
            .claim_event(DEFAULT_TENANT, "slack:C1:1.1")
            .await
            .unwrap(),
        "de-duplication must not reset across the upgrade"
    );

    let counters = storage
        .counters_since(DEFAULT_TENANT, DateTime::<Utc>::UNIX_EPOCH)
        .await
        .unwrap();
    assert_eq!(counters.nudges_sent, 1);
    assert_eq!(counters.context_items_attached, 2);
    assert_eq!(counters.events_seen, 1);

    // The migrated event is still findable by the query the pipeline actually
    // runs — an author's follow-up under a thread root.
    assert!(storage
        .has_author_followup(
            DEFAULT_TENANT,
            "slack",
            "C1",
            "1.1",
            "U1",
            DateTime::<Utc>::UNIX_EPOCH,
        )
        .await
        .unwrap());

    // A nudge blob written with no `tenant` key restores into the default
    // tenant rather than failing to decode and being dropped.
    let restored = storage.load_pending_nudges().await.unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].tenant, DEFAULT_TENANT);
    assert_eq!(restored[0].message_key, "slack:C1:1.1");
    assert_eq!(restored[0].author_id, "U1");
}

/// Adoption is not a one-way patch: the file comes out genuinely multi-tenant,
/// which is the whole reason `tenant` had to join those primary keys.
#[tokio::test]
async fn an_adopted_database_can_then_hold_a_second_tenant() {
    let db = TempDb::new("legacy-multi");
    write_legacy_database(&db.path());

    let storage = OrmStorage::connect(&db.url()).await.unwrap();
    storage
        .set_charter("acme", &charter_of("Acme rule."))
        .await
        .unwrap();

    // Had `settings` kept its old `key`-only primary key, this second charter
    // would have overwritten the first.
    assert_eq!(
        storage.get_charter(DEFAULT_TENANT).await.unwrap(),
        Some(charter_of("Old rule."))
    );
    assert_eq!(
        storage.get_charter("acme").await.unwrap(),
        Some(charter_of("Acme rule."))
    );

    // Same for the claim: one platform message id in two tenants is two
    // different messages.
    assert!(storage.claim_event("acme", "slack:C1:1.1").await.unwrap());
}

/// Re-opening an already-adopted file is a no-op, not a second rebuild that
/// would drop the rows. This is the property `seaql_migrations` buys, and the
/// one a hand-rolled "add the column if it is missing" gets wrong most easily.
#[tokio::test]
async fn re_opening_an_adopted_database_changes_nothing() {
    let db = TempDb::new("legacy-reopen");
    write_legacy_database(&db.path());

    let storage = OrmStorage::connect(&db.url()).await.unwrap();
    storage
        .set_charter("acme", &charter_of("Acme rule."))
        .await
        .unwrap();
    drop(storage);

    for _ in 0..2 {
        let storage = OrmStorage::connect(&db.url())
            .await
            .expect("an adopted file reopens cleanly");
        assert_eq!(
            storage.get_charter(DEFAULT_TENANT).await.unwrap(),
            Some(charter_of("Old rule.")),
            "a second migration pass must not drop the adopted rows"
        );
        assert_eq!(
            storage.get_charter("acme").await.unwrap(),
            Some(charter_of("Acme rule."))
        );
        assert_eq!(storage.load_pending_nudges().await.unwrap().len(), 1);
    }
}

/// The pre-tenancy `idx_events_thread` covers the same name over *different*
/// columns. Left in place it would satisfy `CREATE INDEX IF NOT EXISTS` and
/// every scoped query would quietly scan other tenants' rows on its way to the
/// answer — correct results, wrong plan, invisible in a functional test.
#[tokio::test]
async fn the_pre_tenancy_index_is_replaced_by_a_tenant_leading_one() {
    let db = TempDb::new("legacy-index");
    write_legacy_database(&db.path());

    let before = index_sql(&db.path(), "idx_events_thread").expect("the legacy index exists");
    assert!(
        !before.contains("tenant"),
        "fixture is wrong — the legacy index must not mention tenant: {before}"
    );

    let storage = OrmStorage::connect(&db.url()).await.unwrap();
    drop(storage);

    let after = index_sql(&db.path(), "idx_events_thread").expect("the index still exists");
    assert!(
        after.contains("tenant"),
        "the adopted index must lead with tenant: {after}"
    );
    // The column list, with the quoting each backend applies stripped off.
    let columns = after
        .split_once('(')
        .map(|(_, rest)| rest.trim_start().trim_start_matches(['"', '`', '[']))
        .unwrap_or_default();
    assert!(
        columns.starts_with("tenant"),
        "tenant must be the FIRST column of the index, not merely present: {after}"
    );

    // The digest index the SQLite backend never had arrives with the second
    // migration, on top of the adopted baseline.
    assert!(
        index_sql(&db.path(), "idx_events_tenant_at").is_some(),
        "the ordered migration after the baseline must have run"
    );
    assert!(index_sql(&db.path(), "idx_pending_due").is_some());
}

/// An empty file — a brand-new self-hosted install — is created, not "adopted".
/// The same code path has to serve both.
#[tokio::test]
async fn a_brand_new_database_is_created_from_nothing() {
    let db = TempDb::new("fresh");
    let storage = OrmStorage::connect(&db.url())
        .await
        .expect("a missing file must be created, not reported as an error");

    assert_eq!(storage.get_charter(DEFAULT_TENANT).await.unwrap(), None);
    storage
        .set_charter(DEFAULT_TENANT, &charter_of("First rule."))
        .await
        .unwrap();
    assert_eq!(
        storage.get_charter(DEFAULT_TENANT).await.unwrap(),
        Some(charter_of("First rule."))
    );
}

/// A database written by the **current** hand-written SQLite backend is adopted
/// untouched, and stays readable by it afterwards.
///
/// This is what makes the swap reversible: both implementations can be pointed
/// at one file, so `driver = "orm"` can be tried and undone without a dump and
/// restore. It is also the strongest available check that the migration
/// reproduces the hand-written schema rather than a lookalike.
#[tokio::test]
async fn the_orm_and_the_hand_written_backend_share_one_file() {
    let db = TempDb::new("interop");

    // Written by the hand-written backend...
    {
        let sqlite = ever_async_core::SqliteStorage::open(&db.path()).unwrap();
        sqlite
            .set_charter(DEFAULT_TENANT, &charter_of("Written by rusqlite."))
            .await
            .unwrap();
        sqlite
            .record_nudge("acme", "slack:C1:1.1", "U1")
            .await
            .unwrap();
        assert!(sqlite.claim_event("acme", "slack:C1:9.9").await.unwrap());
    }

    // ...read and extended through the ORM...
    {
        let orm = OrmStorage::connect(&db.url())
            .await
            .expect("the current schema must be adopted as it is");
        assert_eq!(
            orm.get_charter(DEFAULT_TENANT).await.unwrap(),
            Some(charter_of("Written by rusqlite."))
        );
        assert!(
            !orm.claim_event("acme", "slack:C1:9.9").await.unwrap(),
            "the other backend's claim must still count as seen"
        );
        orm.set_charter("acme", &charter_of("Written by SeaORM."))
            .await
            .unwrap();
    }

    // ...and still readable by the backend that started it.
    {
        let sqlite = ever_async_core::SqliteStorage::open(&db.path()).unwrap();
        assert_eq!(
            sqlite.get_charter("acme").await.unwrap(),
            Some(charter_of("Written by SeaORM.")),
            "a row the ORM wrote must be readable by the hand-written backend"
        );
        assert_eq!(
            sqlite.get_charter(DEFAULT_TENANT).await.unwrap(),
            Some(charter_of("Written by rusqlite."))
        );
    }
}
