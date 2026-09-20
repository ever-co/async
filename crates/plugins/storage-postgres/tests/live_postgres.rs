//! Integration tests against a **real** Postgres.
//!
//! Every test here is `#[ignore]`d, so `cargo test` — and CI — never needs a
//! database. Run them deliberately, against a throwaway server:
//!
//! ```sh
//! docker run -d --name everasync-pg-test \
//!     -e POSTGRES_PASSWORD=postgres -e POSTGRES_DB=everasync_test \
//!     -p 45432:5432 postgres:17-alpine
//! until docker exec everasync-pg-test pg_isready -U postgres -d everasync_test; do :; done
//!
//! export EVERASYNC_TEST_PG_URL=postgresql://postgres:postgres@127.0.0.1:45432/everasync_test
//! cargo test -p ever-async-storage-postgres -- --ignored
//!
//! docker rm -f everasync-pg-test
//! ```
//!
//! The same URL runs `ever-async-storage-orm`'s live tests — see that crate's
//! `tests/live_postgres.rs` and `tests/postgres_parity.rs`, which assert that
//! the two backends agree against the same server.
//!
//! Without `EVERASYNC_TEST_PG_URL` set, each test prints why it did nothing and
//! passes, so `--ignored` on a machine with no database is not a wall of red.
//!
//! Every test namespaces its tenant ids with a fresh UUID, so re-runs — and
//! parallel runs against a shared database — never collide. `--test-threads=1`
//! is therefore not needed; the tests are written to survive each other.

use ever_async_core::{
    ChannelPolicy, Charter, InboundEvent, Membership, PendingNudge, Role, Storage, Tenant, UserRef,
    WorkspaceBinding,
};
use ever_async_storage_postgres::PostgresStorage;

use chrono::{DateTime, Utc};

/// Connect, or explain the skip and return `None`.
async fn storage() -> Option<PostgresStorage> {
    storage_with_pool(4).await
}

/// [`storage`] with an explicit pool size, for the tests that need one
/// connection per racer.
async fn storage_with_pool(pool_size: usize) -> Option<PostgresStorage> {
    let url = match std::env::var("EVERASYNC_TEST_PG_URL") {
        Ok(url) => url,
        Err(_) => {
            eprintln!("skipped: set EVERASYNC_TEST_PG_URL to run the live Postgres tests");
            return None;
        }
    };
    match PostgresStorage::connect_with_pool_size(&url, pool_size).await {
        Ok(s) => Some(s),
        Err(e) => panic!("EVERASYNC_TEST_PG_URL is set but unusable: {e}"),
    }
}

/// A tenant id nothing else in the database will ever use.
fn scratch_tenant(label: &str) -> String {
    format!("test-{label}-{}", uuid::Uuid::new_v4().simple())
}

fn nudge(tenant: &str, key: &str) -> PendingNudge {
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
        scheduled_at: DateTime::<Utc>::UNIX_EPOCH,
        due_at: DateTime::<Utc>::UNIX_EPOCH,
    }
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
            display_name: String::new(),
            is_bot: false,
        },
        text: "any update?".into(),
        links: Vec::new(),
        mentions: Vec::new(),
        is_edit: false,
        received_at: Utc::now(),
    }
}

/// Opening an existing database must be a no-op, not a second migration.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn schema_creation_is_idempotent() {
    let Some(s) = storage().await else { return };
    let tenant = scratch_tenant("idempotent");
    s.set_charter(&tenant, &charter("first")).await.unwrap();
    drop(s);

    // A second connect runs the whole schema again over a populated database.
    let Some(s) = storage().await else { return };
    assert_eq!(
        s.get_charter(&tenant).await.unwrap(),
        Some(charter("first"))
    );
}

fn charter(rule: &str) -> Charter {
    Charter {
        rules: vec![rule.to_string()],
    }
}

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
    s.set_charter(&acme, &charter("Acme: link the ticket."))
        .await
        .unwrap();
    s.set_charter(&globex, &charter("Globex: state the deadline."))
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
        Some(charter("Acme: link the ticket."))
    );
    assert_eq!(
        s.get_charter(&globex).await.unwrap(),
        Some(charter("Globex: state the deadline."))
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

/// How many callers race for one message key. One connection each, so the
/// contention is in Postgres rather than in the pool.
const RACERS: usize = 32;

/// **The gate that makes multiple replicas safe**: many callers racing on one
/// key, exactly one `true`.
///
/// On SQLite this proves little — a single writer serializes the callers, so
/// even a read-then-write would usually pass. On Postgres it is a genuine race,
/// and three things are arranged so that it stays one:
///
/// 1. A **multi-threaded** runtime, so the claims are not merely interleaved on
///    one thread but actually parallel.
/// 2. A pool with **one connection per racer**, warmed before the start, so
///    nobody is queued behind someone else's connection — every claim reaches
///    the server in its own session.
/// 3. A **barrier**, so the first racer cannot have committed before the last
///    one has even been scheduled.
///
/// Without all three the test would still pass against a read-then-write
/// implementation, which is the bug it exists to catch.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn concurrent_claims_elect_exactly_one_winner() {
    let Some(s) = storage_with_pool(RACERS).await else {
        return;
    };
    let tenant = scratch_tenant("claim");
    let key = "slack:C1:1.1";

    // Open every connection up front and hand them all back. deadpool creates
    // them lazily, so without this the first racers would win the race to a
    // connection rather than the race to the row.
    let mut warm = Vec::with_capacity(RACERS);
    for _ in 0..RACERS {
        warm.push(s.pool().get().await.expect("pool should hand out a client"));
    }
    drop(warm);

    let s = std::sync::Arc::new(s);
    let gate = std::sync::Arc::new(tokio::sync::Barrier::new(RACERS));
    let mut tasks = Vec::with_capacity(RACERS);
    for _ in 0..RACERS {
        let s = std::sync::Arc::clone(&s);
        let gate = std::sync::Arc::clone(&gate);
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

    let mine: Vec<PendingNudge> = s
        .load_pending_nudges()
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.tenant == acme || n.tenant == globex)
        .collect();
    assert_eq!(mine.len(), 2);
    assert!(mine.contains(&a));
    assert!(mine.contains(&g));

    s.delete_pending_nudge(&acme, &a.message_key).await.unwrap();
    let left: Vec<PendingNudge> = s
        .load_pending_nudges()
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.tenant == acme || n.tenant == globex)
        .collect();
    assert_eq!(left, vec![g]);
}

/// **The gate that makes the nudge scheduler safe above one replica.**
///
/// The scheduler is a per-process `tokio` timer map, so N replicas arm N timers
/// for the same nudge and all N fire — at boot every replica restores the same
/// global pending set. Exactly one may be told it owns the delivery, or the
/// author gets one private nudge per pod.
///
/// Raced exactly like [`concurrent_claims_elect_exactly_one_winner`] above:
/// multi-threaded runtime, one warmed connection per racer, one barrier.
/// Without all three, a `SELECT` then `DELETE` implementation would still pass,
/// which is the bug this test exists to catch.
#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn concurrent_nudge_claims_elect_exactly_one_winner() {
    let Some(s) = storage_with_pool(RACERS).await else {
        return;
    };
    let tenant = scratch_tenant("nudge-claim");
    let key = "slack:C1:1.1";
    s.save_pending_nudge(&tenant, &nudge(&tenant, key))
        .await
        .unwrap();

    // deadpool creates connections lazily, so open them all up front: the race
    // has to be for the row, not for a client.
    let mut warm = Vec::with_capacity(RACERS);
    for _ in 0..RACERS {
        warm.push(s.pool().get().await.expect("pool should hand out a client"));
    }
    drop(warm);

    let s = std::sync::Arc::new(s);
    let gate = std::sync::Arc::new(tokio::sync::Barrier::new(RACERS));
    let mut tasks = Vec::with_capacity(RACERS);
    for _ in 0..RACERS {
        let s = std::sync::Arc::clone(&s);
        let gate = std::sync::Arc::clone(&gate);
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
    assert!(
        !s.load_pending_nudges()
            .await
            .unwrap()
            .into_iter()
            .any(|n| n.tenant == tenant),
        "a claimed nudge must leave no row behind"
    );

    // A nudge that was never armed — cancelled by a button press, or belonging
    // to another tenant — has no row, so every claimant loses.
    let other = scratch_tenant("nudge-claim-other");
    assert!(!s.claim_pending_nudge(&other, key).await.unwrap());
}

/// Self-correction detection: the follow-up query must find a reply or an edit
/// by the same author, and must not find another tenant's.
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

/// `SUM` over a `BIGINT` column returns `NUMERIC` in Postgres — the cast in the
/// query is what keeps this decoding as an integer. Only a live database can
/// catch a regression here.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn digest_counters_sum_and_count_correctly() {
    let Some(s) = storage().await else { return };
    let tenant = scratch_tenant("counters");
    let since = Utc::now() - chrono::Duration::minutes(5);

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
    assert_eq!(c.context_items_attached, 7);

    // Nothing older than the window leaks in, and an empty tenant reads zero.
    let future = Utc::now() + chrono::Duration::minutes(5);
    let c = s.counters_since(&tenant, future).await.unwrap();
    assert_eq!(c.events_seen, 0);
    assert_eq!(c.nudges_sent, 0);
    assert_eq!(c.context_items_attached, 0);
}

/// A self-hosted install pointed at Postgres runs the same statements with the
/// implicit single tenant. Nothing special happens, which is the point.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn the_default_tenant_is_just_a_tenant() {
    let Some(s) = storage().await else { return };
    let key = format!("slack:C1:{}", uuid::Uuid::new_v4().simple());
    assert!(s
        .claim_event(ever_async_core::DEFAULT_TENANT, &key)
        .await
        .unwrap());
    assert!(!s
        .claim_event(ever_async_core::DEFAULT_TENANT, &key)
        .await
        .unwrap());
}
