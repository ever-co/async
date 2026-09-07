//! The `Storage` contract, exercised through `OrmStorage` against a **real
//! Postgres**.
//!
//! `tests/storage.rs` runs the same contract against SQLite. That is not enough
//! for SaaS: SQLite has one writer, so the two properties the multi-replica
//! deployment actually depends on — that the idempotency gate elects exactly one
//! winner under parallelism, and that several replicas can boot against one
//! database at the same moment — are trivially true there and genuinely raced
//! here. The dialect-specific `SUM` cast in `counters_since` is likewise only
//! reachable on Postgres.
//!
//! Every test is `#[ignore]`d, so `cargo test` — and CI — never needs a
//! database. Run them deliberately, against a throwaway server:
//!
//! ```sh
//! docker run -d --name everasync-pg-test \
//!     -e POSTGRES_PASSWORD=postgres -e POSTGRES_DB=everasync_test \
//!     -p 45432:5432 postgres:17-alpine
//! until docker exec everasync-pg-test pg_isready -U postgres -d everasync_test; do :; done
//!
//! export EVERASYNC_TEST_PG_URL=postgresql://postgres:postgres@127.0.0.1:45432/everasync_test
//! cargo test -p ever-async-storage-orm -- --ignored
//!
//! docker rm -f everasync-pg-test
//! ```
//!
//! Without `EVERASYNC_TEST_PG_URL` set, each test prints why it did nothing and
//! passes, so `--ignored` on a machine with no database is not a wall of red.
//!
//! Every test namespaces its tenant ids with a fresh UUID, so re-runs — and the
//! parity suite running beside it against the same server — never collide.

use chrono::{DateTime, Utc};
use ever_async_core::{
    ChannelPolicy, InboundEvent, Membership, PendingNudge, Role, Storage, Tenant, UserRef,
    WorkspaceBinding, DEFAULT_TENANT,
};
use ever_async_storage_orm::{OrmBackend, OrmStorage};
use sea_orm::{ConnectionTrait, Database};
use std::sync::Arc;

mod support;
use support::{charter_of, nudge};

/// How many callers race for one message key, and how many replicas boot at
/// once. One pooled connection each, so the contention is in Postgres rather
/// than in the pool.
const RACERS: usize = 16;

/// The connection string, or an explanation of the skip.
fn url() -> Option<String> {
    match std::env::var("EVERASYNC_TEST_PG_URL") {
        Ok(url) => Some(url),
        Err(_) => {
            eprintln!("skipped: set EVERASYNC_TEST_PG_URL to run the live Postgres tests");
            None
        }
    }
}

/// Connect, or explain the skip and return `None`.
async fn storage() -> Option<OrmStorage> {
    storage_with_pool(4).await
}

async fn storage_with_pool(pool_size: u32) -> Option<OrmStorage> {
    let url = url()?;
    match OrmStorage::connect_with_pool_size(&url, pool_size).await {
        Ok(s) => Some(s),
        Err(e) => panic!("EVERASYNC_TEST_PG_URL is set but unusable: {e}"),
    }
}

/// A tenant id nothing else in the database will ever use.
fn scratch_tenant(label: &str) -> String {
    format!("orm-{label}-{}", uuid::Uuid::new_v4().simple())
}

fn event(channel: &str, conversation: &str, id: &str, author: &str) -> InboundEvent {
    InboundEvent {
        connection_id: None,
        tenant: String::new(),
        channel: channel.into(),
        workspace: "T1".into(),
        conversation: conversation.into(),
        message_id: id.into(),
        thread_root: None,
        author: UserRef {
            id: author.into(),
            display_name: "Ada".into(),
            is_bot: false,
        },
        text: "any update?".into(),
        links: Vec::new(),
        mentions: Vec::new(),
        is_edit: false,
        received_at: Utc::now(),
    }
}

// ─── Connecting ───────────────────────────────────────────────────────────

/// The scheme alone picks the backend, and picking Postgres is what selects the
/// `BIGINT` spelling of the `SUM` cast further down.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn the_url_scheme_picks_postgres() {
    let Some(s) = storage().await else { return };
    assert_eq!(s.backend(), OrmBackend::Postgres);
}

/// Re-opening a populated database must be a no-op, not a second migration.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn migrations_are_idempotent_over_a_populated_database() {
    let Some(s) = storage().await else { return };
    let tenant = scratch_tenant("idempotent");
    s.set_charter(&tenant, &charter_of("first")).await.unwrap();
    drop(s);

    // A second connect runs the migrator again over a populated database.
    let Some(s) = storage().await else { return };
    assert_eq!(
        s.get_charter(&tenant).await.unwrap(),
        Some(charter_of("first"))
    );
}

/// **Replicas boot together.** A SaaS rollout starts every pod at once and each
/// one runs the migrator against the same server, so a fresh database is
/// migrated by several connections simultaneously. Nothing may fail: not the
/// bookkeeping row in `seaql_migrations`, and not the DDL itself.
///
/// A private schema is used so the migration genuinely runs from empty — the
/// shared test database is already migrated by the time any other test has run,
/// and an already-migrated database would make this assert nothing. The schema
/// is only ever created, never dropped; a throwaway container takes it away.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn replicas_booting_together_all_migrate_one_fresh_database() {
    let Some(base) = url() else { return };

    // Hex from a UUID, so the name interpolated below cannot be anything but
    // an identifier.
    let schema = format!("everasync_boot_{}", uuid::Uuid::new_v4().simple());
    let admin = Database::connect(base.clone())
        .await
        .expect("connect to create the scratch schema");
    admin
        .execute_unprepared(&format!("CREATE SCHEMA IF NOT EXISTS {schema}"))
        .await
        .expect("create the scratch schema");
    drop(admin);

    let separator = if base.contains('?') { '&' } else { '?' };
    let scoped = format!("{base}{separator}options=-c%20search_path%3D{schema}");

    let gate = Arc::new(tokio::sync::Barrier::new(RACERS));
    let mut booting = Vec::with_capacity(RACERS);
    for _ in 0..RACERS {
        let scoped = scoped.clone();
        let gate = Arc::clone(&gate);
        booting.push(tokio::spawn(async move {
            gate.wait().await;
            OrmStorage::connect_with_pool_size(&scoped, 2).await
        }));
    }

    let mut replicas = Vec::with_capacity(RACERS);
    for (n, boot) in booting.into_iter().enumerate() {
        match boot.await.expect("no boot task should panic") {
            Ok(s) => replicas.push(s),
            Err(e) => panic!("replica {n} failed to migrate a database it shares: {e}"),
        }
    }

    // And the schema they raced to build actually works.
    let tenant = scratch_tenant("boot");
    assert!(replicas[0]
        .claim_event(&tenant, "slack:C1:1.1")
        .await
        .unwrap());
    assert!(!replicas[RACERS - 1]
        .claim_event(&tenant, "slack:C1:1.1")
        .await
        .unwrap());
}

// ─── Isolation ────────────────────────────────────────────────────────────

/// **The isolation test against the real engine.** Two tenants write the same
/// channel and conversation id; neither may read a field of the other's.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn two_tenants_cannot_see_each_other() {
    let Some(s) = storage().await else { return };
    let acme = scratch_tenant("acme");
    let globex = scratch_tenant("globex");
    let stranger = scratch_tenant("stranger");

    let acme_policy = ChannelPolicy {
        nudge_delay_secs: 111,
        ..ChannelPolicy::default()
    };
    let globex_policy = ChannelPolicy {
        nudge_delay_secs: 222,
        ..ChannelPolicy::default()
    };
    s.set_policy(&acme, "slack", "C1", &acme_policy)
        .await
        .unwrap();
    s.set_policy(&globex, "slack", "C1", &globex_policy)
        .await
        .unwrap();
    s.set_charter(&acme, &charter_of("Acme: link the ticket."))
        .await
        .unwrap();
    s.set_charter(&globex, &charter_of("Globex: state the deadline."))
        .await
        .unwrap();

    assert_eq!(
        s.get_policy(&acme, "slack", "C1").await.unwrap(),
        Some(acme_policy)
    );
    assert_eq!(
        s.get_policy(&globex, "slack", "C1").await.unwrap(),
        Some(globex_policy)
    );
    assert_eq!(
        s.get_charter(&acme).await.unwrap(),
        Some(charter_of("Acme: link the ticket."))
    );
    assert_eq!(
        s.get_charter(&globex).await.unwrap(),
        Some(charter_of("Globex: state the deadline."))
    );

    // A tenant nobody wrote for sees nothing — a fresh sign-up lands empty.
    assert_eq!(s.get_policy(&stranger, "slack", "C1").await.unwrap(), None);
    assert_eq!(s.get_charter(&stranger).await.unwrap(), None);

    // Counters are per tenant too.
    s.record_context_attached(&acme, "slack:C1:1.1", 3)
        .await
        .unwrap();
    s.record_nudge(&acme, "slack:C1:1.1", "U1").await.unwrap();
    let since = DateTime::<Utc>::UNIX_EPOCH;
    let acme_counts = s.counters_since(&acme, since).await.unwrap();
    assert_eq!(acme_counts.nudges_sent, 1);
    assert_eq!(acme_counts.context_items_attached, 3);
    let globex_counts = s.counters_since(&globex, since).await.unwrap();
    assert_eq!(globex_counts.nudges_sent, 0);
    assert_eq!(globex_counts.context_items_attached, 0);
}

/// Events are scoped too, and the follow-up query is what decides whether a
/// nudge fires — a cross-tenant leak here would cancel someone else's nudge.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn author_followup_is_found_and_stays_in_its_tenant() {
    let Some(s) = storage().await else { return };
    let acme = scratch_tenant("followup");
    let globex = scratch_tenant("followup-other");
    let since = Utc::now() - chrono::Duration::minutes(5);

    let mut reply = event("slack", "C1", "2.2", "U1");
    reply.thread_root = Some("1.1".into());
    s.record_event(&acme, &reply).await.unwrap();

    assert!(s
        .has_author_followup(&acme, "slack", "C1", "1.1", "U1", since)
        .await
        .unwrap());
    // Another tenant's identical thread does not count.
    assert!(!s
        .has_author_followup(&globex, "slack", "C1", "1.1", "U1", since)
        .await
        .unwrap());
    // Nor does a different author.
    assert!(!s
        .has_author_followup(&acme, "slack", "C1", "1.1", "U2", since)
        .await
        .unwrap());
    // Nor anything older than the moment the nudge was scheduled.
    let future = Utc::now() + chrono::Duration::minutes(5);
    assert!(!s
        .has_author_followup(&acme, "slack", "C1", "1.1", "U1", future)
        .await
        .unwrap());

    // An in-place edit of the root message counts as a follow-up.
    let acme2 = scratch_tenant("followup-edit");
    let mut edit = event("slack", "C1", "1.1", "U1");
    edit.is_edit = true;
    s.record_event(&acme2, &edit).await.unwrap();
    assert!(s
        .has_author_followup(&acme2, "slack", "C1", "1.1", "U1", since)
        .await
        .unwrap());
}

// ─── The idempotency gate ─────────────────────────────────────────────────

/// **The gate that makes multiple replicas safe**: many callers racing on one
/// key, exactly one `true`.
///
/// On SQLite this proves little — a single writer serializes the callers, so
/// even a read-then-write would usually pass. On Postgres it is a genuine race,
/// and three things are arranged so that it stays one:
///
/// 1. A **multi-threaded** runtime, so the claims are actually parallel.
/// 2. A pool with **one connection per racer**, warmed before the start, so
///    every claim reaches the server in its own session.
/// 3. A **barrier**, so the first racer cannot have committed before the last
///    one has even been scheduled.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn concurrent_claims_elect_exactly_one_winner() {
    let racers = u32::try_from(RACERS).expect("RACERS fits in a pool size");
    let Some(s) = storage_with_pool(racers).await else {
        return;
    };
    let s = Arc::new(s);
    let tenant = scratch_tenant("claim");
    let key = "slack:C1:1.1";

    // sqlx opens connections lazily, so without this the first racers would win
    // the race to a connection rather than the race to the row. Claiming
    // distinct keys concurrently is what forces the pool to grow.
    let warm: Vec<_> = (0..RACERS)
        .map(|n| {
            let s = Arc::clone(&s);
            let tenant = tenant.clone();
            tokio::spawn(async move { s.claim_event(&tenant, &format!("warm:{n}")).await })
        })
        .collect();
    for w in warm {
        w.await.unwrap().unwrap();
    }

    let gate = Arc::new(tokio::sync::Barrier::new(RACERS));
    let mut tasks = Vec::with_capacity(RACERS);
    for _ in 0..RACERS {
        let s = Arc::clone(&s);
        let gate = Arc::clone(&gate);
        let tenant = tenant.clone();
        tasks.push(tokio::spawn(async move {
            gate.wait().await;
            s.claim_event(&tenant, key).await.unwrap()
        }));
    }
    let mut winners = 0;
    for t in tasks {
        if t.await.unwrap() {
            winners += 1;
        }
    }
    assert_eq!(winners, 1, "exactly one caller may claim a message key");

    // The same platform id in another tenant is a different message.
    let other = scratch_tenant("claim-other");
    assert!(s.claim_event(&other, key).await.unwrap());
}

/// A self-hosted install pointed at Postgres runs the same statements with the
/// implicit single tenant. Nothing special happens, which is the point.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn the_default_tenant_is_just_a_tenant() {
    let Some(s) = storage().await else { return };
    let key = format!("orm:C1:{}", uuid::Uuid::new_v4().simple());
    assert!(s.claim_event(DEFAULT_TENANT, &key).await.unwrap());
    assert!(!s.claim_event(DEFAULT_TENANT, &key).await.unwrap());
}

// ─── Pending nudges ───────────────────────────────────────────────────────

#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn pending_nudges_roundtrip_with_their_tenant() {
    let Some(s) = storage().await else { return };
    let acme = scratch_tenant("nudge-acme");
    let globex = scratch_tenant("nudge-globex");
    let a = nudge(&acme, "slack:C1:1.1");
    let g = nudge(&globex, "slack:C1:1.1");
    s.save_pending_nudge(&acme, &a).await.unwrap();
    s.save_pending_nudge(&globex, &g).await.unwrap();

    // The restore is global on purpose — boot has no principal to scope by — so
    // other tests' rows are filtered out here rather than assumed absent.
    let mine = |all: Vec<PendingNudge>| -> Vec<PendingNudge> {
        all.into_iter()
            .filter(|n| n.tenant == acme || n.tenant == globex)
            .collect()
    };

    let restored = mine(s.load_pending_nudges().await.unwrap());
    assert_eq!(restored.len(), 2);
    assert!(restored.contains(&a));
    assert!(restored.contains(&g));

    // Saving the same key again replaces the nudge rather than duplicating it.
    let mut re_armed = a.clone();
    re_armed.due_at = DateTime::from_timestamp_millis(60_000).unwrap();
    re_armed.text = "I finished the PR, ticket ABC-1".into();
    s.save_pending_nudge(&acme, &re_armed).await.unwrap();
    let restored = mine(s.load_pending_nudges().await.unwrap());
    assert_eq!(restored.len(), 2, "the nudge must be replaced, not doubled");
    assert!(restored.contains(&re_armed));

    // Deleting one tenant's nudge leaves the other's armed.
    s.delete_pending_nudge(&acme, &a.message_key).await.unwrap();
    assert_eq!(mine(s.load_pending_nudges().await.unwrap()), vec![g]);
}

/// **The gate that makes the nudge scheduler safe above one replica**, raced
/// against the real engine.
///
/// The scheduler is a per-process `tokio` timer map, so N replicas arm N timers
/// for the same nudge and all N fire — at boot every replica restores the same
/// global pending set. Exactly one of them may be told it owns the delivery, or
/// the author is nudged once per pod, which is the worst failure this product
/// has.
///
/// On SQLite this proves nothing: one writer serializes the callers, so even a
/// `SELECT` followed by a `DELETE` would usually pass. Here it is a genuine
/// race, arranged the same way [`concurrent_claims_elect_exactly_one_winner`]
/// arranges the ingress one — multi-threaded runtime, one warmed connection per
/// racer, and a barrier so the first cannot commit before the last is
/// scheduled.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn concurrent_nudge_claims_elect_exactly_one_winner() {
    let racers = u32::try_from(RACERS).expect("RACERS fits in a pool size");
    let Some(s) = storage_with_pool(racers).await else {
        return;
    };
    let s = Arc::new(s);
    let tenant = scratch_tenant("nudge-claim");
    let key = "slack:C1:1.1";
    s.save_pending_nudge(&tenant, &nudge(&tenant, key))
        .await
        .unwrap();

    // sqlx opens connections lazily; without warming the pool the first racers
    // would win the race to a connection rather than the race to the row.
    let warm: Vec<_> = (0..RACERS)
        .map(|n| {
            let s = Arc::clone(&s);
            let tenant = tenant.clone();
            tokio::spawn(async move { s.claim_event(&tenant, &format!("warm:{n}")).await })
        })
        .collect();
    for w in warm {
        w.await.unwrap().unwrap();
    }

    let gate = Arc::new(tokio::sync::Barrier::new(RACERS));
    let mut tasks = Vec::with_capacity(RACERS);
    for _ in 0..RACERS {
        let s = Arc::clone(&s);
        let gate = Arc::clone(&gate);
        let tenant = tenant.clone();
        tasks.push(tokio::spawn(async move {
            gate.wait().await;
            s.claim_pending_nudge(&tenant, key).await.unwrap()
        }));
    }
    let mut winners = 0;
    for t in tasks {
        if t.await.unwrap() {
            winners += 1;
        }
    }
    assert_eq!(winners, 1, "exactly one replica may deliver a nudge");

    // The claim consumed the row, so a later restore cannot re-arm it.
    let still_there = s
        .load_pending_nudges()
        .await
        .unwrap()
        .into_iter()
        .any(|n| n.tenant == tenant);
    assert!(!still_there, "a claimed nudge must leave no row behind");

    // The same platform id in another tenant is a different nudge, and it was
    // never armed here — so nobody wins it.
    let other = scratch_tenant("nudge-claim-other");
    assert!(!s.claim_pending_nudge(&other, key).await.unwrap());
}

// ─── Tenancy tables ───────────────────────────────────────────────────────

#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn tenants_memberships_and_bindings_roundtrip() {
    let Some(s) = storage().await else { return };
    let id = scratch_tenant("record");
    let slug = format!("s{}", uuid::Uuid::new_v4().simple());
    let acme = Tenant {
        id: id.clone(),
        slug: slug.clone(),
        display_name: "Acme Corp".into(),
        created_at: DateTime::<Utc>::UNIX_EPOCH,
    };
    s.create_tenant(&acme).await.unwrap();
    assert_eq!(s.get_tenant(&id).await.unwrap(), Some(acme.clone()));
    assert_eq!(s.get_tenant_by_slug(&slug).await.unwrap(), Some(acme));
    assert_eq!(s.get_tenant(&scratch_tenant("nope")).await.unwrap(), None);

    // A duplicate id or slug is refused rather than silently overwriting.
    assert!(s
        .create_tenant(&Tenant {
            id: id.clone(),
            slug: format!("s{}", uuid::Uuid::new_v4().simple()),
            display_name: "Impostor".into(),
            created_at: DateTime::<Utc>::UNIX_EPOCH,
        })
        .await
        .is_err());
    assert!(s
        .create_tenant(&Tenant {
            id: scratch_tenant("other"),
            slug,
            display_name: "Impostor".into(),
            created_at: DateTime::<Utc>::UNIX_EPOCH,
        })
        .await
        .is_err());
    // A slug that would be ambiguous in a URL never reaches the database.
    assert!(s
        .create_tenant(&Tenant {
            id: scratch_tenant("bad"),
            slug: "Not A Slug".into(),
            display_name: "Bad".into(),
            created_at: DateTime::<Utc>::UNIX_EPOCH,
        })
        .await
        .is_err());

    let user = format!("u-{}", uuid::Uuid::new_v4().simple());
    assert!(s.list_tenants_for_user(&user).await.unwrap().is_empty());
    s.upsert_membership(&user, &Membership::new(id.as_str(), vec![Role::Viewer]))
        .await
        .unwrap();
    s.upsert_membership(&user, &Membership::new(id.as_str(), vec![Role::Operator]))
        .await
        .unwrap();
    let held = s.list_tenants_for_user(&user).await.unwrap();
    assert_eq!(held.len(), 1, "upsert must replace, not duplicate");
    assert_eq!(held[0].roles, vec![Role::Operator]);

    let workspace = format!("T{}", uuid::Uuid::new_v4().simple());
    assert!(s
        .workspace_binding("slack", &workspace)
        .await
        .unwrap()
        .is_none());
    let binding = WorkspaceBinding {
        channel: "slack".into(),
        workspace: workspace.clone(),
        tenant: id,
        label: "Acme".into(),
        installed_at: DateTime::<Utc>::UNIX_EPOCH,
    };
    s.bind_workspace(&binding).await.unwrap();
    assert_eq!(
        s.workspace_binding("slack", &workspace).await.unwrap(),
        Some(binding)
    );
    // Bindings are per channel: the same id on another platform is not it.
    assert!(s
        .workspace_binding("discord", &workspace)
        .await
        .unwrap()
        .is_none());
}

// ─── Digest counters ──────────────────────────────────────────────────────

/// `SUM` over a 64-bit integer returns `NUMERIC` in Postgres, which will not
/// decode as an `i64` — the `CAST(... AS BIGINT)` in `counters_since` is what
/// keeps this working, and the `OrmBackend::Postgres` arm that chooses that
/// spelling is unreachable on SQLite. Only a live Postgres can catch a
/// regression here.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn digest_counters_sum_and_count_correctly() {
    let Some(s) = storage().await else { return };
    let tenant = scratch_tenant("counters");
    let since = Utc::now() - chrono::Duration::minutes(5);

    // No rows at all must be 0, not a failure to decode a NULL.
    let empty = s.counters_since(&tenant, since).await.unwrap();
    assert_eq!(empty.events_seen, 0);
    assert_eq!(empty.nudges_sent, 0);
    assert_eq!(empty.context_items_attached, 0);

    s.record_event(&tenant, &event("slack", "C1", "1.1", "U1"))
        .await
        .unwrap();
    s.record_event(&tenant, &event("slack", "C1", "2.2", "U1"))
        .await
        .unwrap();
    s.record_nudge(&tenant, "slack:C1:1.1", "U1").await.unwrap();
    s.record_context_attached(&tenant, "slack:C1:1.1", 2)
        .await
        .unwrap();
    s.record_context_attached(&tenant, "slack:C1:2.2", 5)
        .await
        .unwrap();

    let c = s.counters_since(&tenant, since).await.unwrap();
    assert_eq!(c.events_seen, 2);
    assert_eq!(c.nudges_sent, 1);
    assert_eq!(c.context_items_attached, 7, "items are summed, not counted");

    // Nothing outside the window leaks in.
    let future = Utc::now() + chrono::Duration::minutes(5);
    let c = s.counters_since(&tenant, future).await.unwrap();
    assert_eq!(c.events_seen, 0);
    assert_eq!(c.nudges_sent, 0);
    assert_eq!(c.context_items_attached, 0);
}
