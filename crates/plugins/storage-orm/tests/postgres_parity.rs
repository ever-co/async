//! **The two Postgres backends, against one server, asserted to agree.**
//!
//! Two implementations of [`Storage`] are pointed at Postgres today: the
//! hand-written `ever-async-storage-postgres` that SaaS runs now, and the
//! `OrmStorage` in this crate that is meant to replace it. Keeping both is only
//! defensible while a switch either way is invisible to everything above the
//! storage layer — and "invisible" is a claim about *observable results*, not
//! about the SQL, so it is asserted here rather than reviewed.
//!
//! Each test writes with one backend and reads with the other, in both
//! directions, over the same database. That covers the two failure modes that
//! matter during a transition:
//!
//! * a **cutover** — rows written by the old backend must still be readable
//!   after the deployment switches `driver`, and vice versa if it switches
//!   back;
//! * a **rollout** — during a rolling restart both backends are live at once
//!   against one database, so the idempotency gate has to be *one* gate.
//!
//! Every test is `#[ignore]`d. Run them the same way as the rest:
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
//! Both backends create their schema on connect — the hand-written one with
//! `CREATE TABLE IF NOT EXISTS` under an advisory lock, this one with versioned
//! migrations that adopt existing tables untouched — so whichever connects
//! first, the second finds the tables already there and leaves them alone. That
//! adoption is itself part of what these tests exercise.

use chrono::{DateTime, Utc};
use ever_async_core::{
    ChannelPolicy, DigestCounters, InboundEvent, Membership, Role, Storage, Tenant, UserRef,
    WorkspaceBinding,
};
use ever_async_storage_orm::OrmStorage;
use ever_async_storage_postgres::PostgresStorage;
use sea_orm::{ConnectionTrait, Database};

mod support;
use support::{charter_of, nudge};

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

/// Both backends, connected to the same database, or an explained skip.
///
/// The ORM is connected **first** on purpose: it is the candidate, so the
/// hand-written backend is the one asked to adopt a schema it did not create,
/// which is the direction a real cutover takes.
async fn both() -> Option<(OrmStorage, PostgresStorage)> {
    let url = url()?;
    let orm = match OrmStorage::connect_with_pool_size(&url, 4).await {
        Ok(s) => s,
        Err(e) => panic!("EVERASYNC_TEST_PG_URL is set but unusable by the orm backend: {e}"),
    };
    let hand = match PostgresStorage::connect_with_pool_size(&url, 4).await {
        Ok(s) => s,
        Err(e) => panic!("EVERASYNC_TEST_PG_URL is set but unusable by the postgres backend: {e}"),
    };
    Some((orm, hand))
}

/// A tenant id nothing else in the database will ever use.
fn scratch_tenant(label: &str) -> String {
    format!("parity-{label}-{}", uuid::Uuid::new_v4().simple())
}

fn event(conversation: &str, id: &str, author: &str) -> InboundEvent {
    InboundEvent {
        connection_id: None,
        tenant: String::new(),
        channel: "slack".into(),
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

fn counters(c: &DigestCounters) -> (u64, u64, u64) {
    (c.events_seen, c.nudges_sent, c.context_items_attached)
}

/// A private, empty Postgres schema, and a URL scoped to it.
///
/// Whichever backend connects to the shared test database first is the one that
/// created its tables, and after that the other only ever adopts. A test that
/// needs a specific *creation order* therefore needs a namespace of its own.
///
/// Only ever created, never dropped — a throwaway container takes it away, and
/// this file is not the place to teach anyone to point `DROP` at a URL from the
/// environment.
async fn private_schema(label: &str) -> Option<String> {
    let base = url()?;
    // The label is reduced to `[a-z0-9_]` and the rest is hex from a UUID, so
    // the name interpolated below cannot be anything but an identifier.
    let label: String = label
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '_' })
        .collect();
    let schema = format!("everasync_{label}_{}", uuid::Uuid::new_v4().simple());
    let admin = Database::connect(base.clone())
        .await
        .expect("connect to create the scratch schema");
    admin
        .execute_unprepared(&format!("CREATE SCHEMA IF NOT EXISTS {schema}"))
        .await
        .expect("create the scratch schema");
    drop(admin);

    let separator = if base.contains('?') { '&' } else { '?' };
    Some(format!(
        "{base}{separator}options=-c%20search_path%3D{schema}"
    ))
}

// ─── The idempotency gate ─────────────────────────────────────────────────

/// **The gate has to be one gate.** During a rolling restart a pod on the old
/// backend and a pod on the new one handle the same Slack retry. If each kept
/// its own notion of "seen", the author would be nudged twice — the exact bug
/// the gate exists to prevent, reappearing precisely at the moment of the
/// switch.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn the_two_backends_share_one_idempotency_gate() {
    let Some((orm, hand)) = both().await else {
        return;
    };
    let tenant = scratch_tenant("gate");

    // Claimed by the ORM: the hand-written backend must see a redelivery.
    assert!(orm.claim_event(&tenant, "slack:C1:1.1").await.unwrap());
    assert!(!hand.claim_event(&tenant, "slack:C1:1.1").await.unwrap());

    // And the other way round.
    assert!(hand.claim_event(&tenant, "slack:C1:2.2").await.unwrap());
    assert!(!orm.claim_event(&tenant, "slack:C1:2.2").await.unwrap());

    // Scoping agrees too: the same platform id in another tenant is a
    // different message to both of them.
    let other = scratch_tenant("gate-other");
    assert!(hand.claim_event(&other, "slack:C1:1.1").await.unwrap());
    assert!(!orm.claim_event(&other, "slack:C1:1.1").await.unwrap());
}

// ─── Per-tenant configuration ─────────────────────────────────────────────

/// A policy or a charter written before a cutover has to survive it, in either
/// direction — this is the customer's own configuration.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn policies_and_charters_written_by_one_backend_are_read_by_the_other() {
    let Some((orm, hand)) = both().await else {
        return;
    };
    let by_orm = scratch_tenant("cfg-orm");
    let by_hand = scratch_tenant("cfg-hand");

    let policy = ChannelPolicy {
        nudge_delay_secs: 137,
        ..ChannelPolicy::default()
    };
    let charter = charter_of("Link the ticket.");

    orm.set_policy(&by_orm, "slack", "C1", &policy)
        .await
        .unwrap();
    orm.set_charter(&by_orm, &charter).await.unwrap();
    assert_eq!(
        hand.get_policy(&by_orm, "slack", "C1").await.unwrap(),
        Some(policy.clone())
    );
    assert_eq!(hand.get_charter(&by_orm).await.unwrap(), Some(charter));

    let policy = ChannelPolicy {
        nudge_delay_secs: 271,
        ..ChannelPolicy::default()
    };
    let charter = charter_of("State the deadline.");
    hand.set_policy(&by_hand, "slack", "C1", &policy)
        .await
        .unwrap();
    hand.set_charter(&by_hand, &charter).await.unwrap();
    assert_eq!(
        orm.get_policy(&by_hand, "slack", "C1").await.unwrap(),
        Some(policy.clone())
    );
    assert_eq!(orm.get_charter(&by_hand).await.unwrap(), Some(charter));

    // An upsert by the other backend replaces rather than duplicating, so the
    // reader sees exactly one answer.
    let replaced = ChannelPolicy {
        nudge_delay_secs: 999,
        ..ChannelPolicy::default()
    };
    orm.set_policy(&by_hand, "slack", "C1", &replaced)
        .await
        .unwrap();
    assert_eq!(
        hand.get_policy(&by_hand, "slack", "C1").await.unwrap(),
        Some(replaced)
    );

    // And a tenant neither wrote for reads empty on both.
    let stranger = scratch_tenant("cfg-stranger");
    assert_eq!(
        orm.get_policy(&stranger, "slack", "C1").await.unwrap(),
        None
    );
    assert_eq!(
        hand.get_policy(&stranger, "slack", "C1").await.unwrap(),
        None
    );
    assert_eq!(orm.get_charter(&stranger).await.unwrap(), None);
    assert_eq!(hand.get_charter(&stranger).await.unwrap(), None);
}

// ─── Pending nudges ───────────────────────────────────────────────────────

/// A nudge armed by one backend must fire from the other. This is what a
/// rolling restart does to every nudge that is mid-grace-period: it is saved by
/// the pod that saw the message and restored by whichever pod comes back.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn a_nudge_armed_by_one_backend_is_restored_by_the_other() {
    let Some((orm, hand)) = both().await else {
        return;
    };
    let by_orm = scratch_tenant("nudge-orm");
    let by_hand = scratch_tenant("nudge-hand");
    let a = nudge(&by_orm, "slack:C1:1.1");
    let b = nudge(&by_hand, "slack:C1:2.2");

    orm.save_pending_nudge(&by_orm, &a).await.unwrap();
    hand.save_pending_nudge(&by_hand, &b).await.unwrap();

    // The restore is global, so both are filtered to this test's tenants.
    let mine = |all: Vec<ever_async_core::PendingNudge>| {
        let mut kept: Vec<_> = all
            .into_iter()
            .filter(|n| n.tenant == by_orm || n.tenant == by_hand)
            .collect();
        kept.sort_by(|x, y| x.tenant.cmp(&y.tenant));
        kept
    };

    let from_orm = mine(orm.load_pending_nudges().await.unwrap());
    let from_hand = mine(hand.load_pending_nudges().await.unwrap());
    assert_eq!(
        from_orm, from_hand,
        "both backends must restore the same nudges, decoded the same way"
    );
    assert_eq!(from_orm.len(), 2);
    assert!(from_orm.contains(&a));
    assert!(from_orm.contains(&b));

    // A delete by one backend disarms it for the other.
    hand.delete_pending_nudge(&by_orm, &a.message_key)
        .await
        .unwrap();
    assert_eq!(mine(orm.load_pending_nudges().await.unwrap()), vec![b]);
}

/// **The delivery gate has to be one gate.** During a rolling restart a pod on
/// the old backend and a pod on the new one both restore the same pending nudge
/// and both arm a timer for it. If each backend had its own notion of "claimed"
/// the author would be nudged twice — the exact failure the gate exists to
/// prevent, reappearing precisely at the moment of the switch.
///
/// The two spell the claim differently on purpose — the hand-written backend
/// uses `DELETE ... RETURNING`, the ORM uses the same `DELETE`'s affected-row
/// count, because MySQL has no `RETURNING` — so that they agree is worth
/// asserting rather than assuming.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn the_two_backends_share_one_nudge_claim() {
    let Some((orm, hand)) = both().await else {
        return;
    };

    // Armed by the ORM pod, claimed by the hand-written one.
    let first = scratch_tenant("claim-nudge-orm");
    orm.save_pending_nudge(&first, &nudge(&first, "slack:C1:1.1"))
        .await
        .unwrap();
    assert!(hand
        .claim_pending_nudge(&first, "slack:C1:1.1")
        .await
        .unwrap());
    assert!(
        !orm.claim_pending_nudge(&first, "slack:C1:1.1")
            .await
            .unwrap(),
        "the ORM pod must see the nudge the hand-written pod already took"
    );

    // And the other direction.
    let second = scratch_tenant("claim-nudge-hand");
    hand.save_pending_nudge(&second, &nudge(&second, "slack:C1:2.2"))
        .await
        .unwrap();
    assert!(orm
        .claim_pending_nudge(&second, "slack:C1:2.2")
        .await
        .unwrap());
    assert!(
        !hand
            .claim_pending_nudge(&second, "slack:C1:2.2")
            .await
            .unwrap(),
        "the hand-written pod must see the nudge the ORM pod already took"
    );

    // Both claims consumed their row, in both backends' view of the table.
    for restored in [
        orm.load_pending_nudges().await.unwrap(),
        hand.load_pending_nudges().await.unwrap(),
    ] {
        assert!(!restored
            .into_iter()
            .any(|n| n.tenant == first || n.tenant == second));
    }
}

// ─── Events, follow-ups and digest counters ───────────────────────────────

/// The follow-up query decides whether a nudge fires at all, and the digest
/// counters are what a customer sees in their report. Both must give the same
/// answer over rows either backend wrote.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn events_and_counters_agree_over_rows_either_backend_wrote() {
    let Some((orm, hand)) = both().await else {
        return;
    };
    let tenant = scratch_tenant("digest");
    let since = Utc::now() - chrono::Duration::minutes(5);

    // An empty tenant reads zero on both — including the `SUM` over no rows,
    // which is where the dialect-specific cast lives.
    assert_eq!(
        counters(&orm.counters_since(&tenant, since).await.unwrap()),
        counters(&hand.counters_since(&tenant, since).await.unwrap())
    );

    // Half the rows written by each.
    orm.record_event(&tenant, &event("C1", "1.1", "U1"))
        .await
        .unwrap();
    hand.record_event(&tenant, &event("C1", "2.2", "U1"))
        .await
        .unwrap();
    orm.record_nudge(&tenant, "slack:C1:1.1", "U1")
        .await
        .unwrap();
    hand.record_nudge(&tenant, "slack:C1:2.2", "U1")
        .await
        .unwrap();
    orm.record_context_attached(&tenant, "slack:C1:1.1", 2)
        .await
        .unwrap();
    hand.record_context_attached(&tenant, "slack:C1:2.2", 5)
        .await
        .unwrap();

    let from_orm = orm.counters_since(&tenant, since).await.unwrap();
    let from_hand = hand.counters_since(&tenant, since).await.unwrap();
    assert_eq!(counters(&from_orm), counters(&from_hand));
    assert_eq!(counters(&from_orm), (2, 2, 7));

    // A reply recorded by one backend cancels the nudge the other scheduled.
    let mut reply = event("C1", "3.3", "U1");
    reply.thread_root = Some("1.1".into());
    hand.record_event(&tenant, &reply).await.unwrap();
    assert!(orm
        .has_author_followup(&tenant, "slack", "C1", "1.1", "U1", since)
        .await
        .unwrap());
    assert!(hand
        .has_author_followup(&tenant, "slack", "C1", "1.1", "U1", since)
        .await
        .unwrap());

    // An in-place edit is a follow-up to both, and the `is_edit` column round
    // trips between a Rust `bool` and Postgres `BOOLEAN` through either driver.
    let edited = scratch_tenant("digest-edit");
    let mut edit = event("C1", "1.1", "U1");
    edit.is_edit = true;
    orm.record_event(&edited, &edit).await.unwrap();
    assert!(hand
        .has_author_followup(&edited, "slack", "C1", "1.1", "U1", since)
        .await
        .unwrap());

    // Neither sees another tenant's rows.
    let stranger = scratch_tenant("digest-stranger");
    assert!(!orm
        .has_author_followup(&stranger, "slack", "C1", "1.1", "U1", since)
        .await
        .unwrap());
    assert!(!hand
        .has_author_followup(&stranger, "slack", "C1", "1.1", "U1", since)
        .await
        .unwrap());
}

// ─── Tenancy tables ───────────────────────────────────────────────────────

/// Tenancy rows are what sign-in resolves against, so a cutover that lost them
/// would lock every customer out. Written by one backend, read by the other.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn tenants_memberships_and_bindings_cross_read() {
    let Some((orm, hand)) = both().await else {
        return;
    };

    let by_orm = Tenant {
        id: scratch_tenant("t-orm"),
        slug: format!("s{}", uuid::Uuid::new_v4().simple()),
        display_name: "Written by the ORM".into(),
        created_at: DateTime::<Utc>::UNIX_EPOCH,
    };
    let by_hand = Tenant {
        id: scratch_tenant("t-hand"),
        slug: format!("s{}", uuid::Uuid::new_v4().simple()),
        display_name: "Written by hand".into(),
        created_at: DateTime::<Utc>::UNIX_EPOCH,
    };
    orm.create_tenant(&by_orm).await.unwrap();
    hand.create_tenant(&by_hand).await.unwrap();

    assert_eq!(
        hand.get_tenant(&by_orm.id).await.unwrap(),
        Some(by_orm.clone())
    );
    assert_eq!(
        hand.get_tenant_by_slug(&by_orm.slug).await.unwrap(),
        Some(by_orm.clone())
    );
    assert_eq!(
        orm.get_tenant(&by_hand.id).await.unwrap(),
        Some(by_hand.clone())
    );
    assert_eq!(
        orm.get_tenant_by_slug(&by_hand.slug).await.unwrap(),
        Some(by_hand.clone())
    );

    // A membership upserted by one is the standing the other reads — the same
    // row, replaced rather than duplicated.
    let user = format!("u-{}", uuid::Uuid::new_v4().simple());
    orm.upsert_membership(
        &user,
        &Membership::new(by_orm.id.as_str(), vec![Role::Viewer]),
    )
    .await
    .unwrap();
    hand.upsert_membership(
        &user,
        &Membership::new(by_orm.id.as_str(), vec![Role::Operator]),
    )
    .await
    .unwrap();
    let from_orm = orm.list_tenants_for_user(&user).await.unwrap();
    let from_hand = hand.list_tenants_for_user(&user).await.unwrap();
    assert_eq!(from_orm, from_hand);
    assert_eq!(from_orm.len(), 1, "upsert must replace, not duplicate");
    assert_eq!(from_orm[0].roles, vec![Role::Operator]);

    // A workspace binding is how an inbound webhook resolves its tenant before
    // any principal exists; both backends must resolve it identically.
    let workspace = format!("T{}", uuid::Uuid::new_v4().simple());
    let binding = WorkspaceBinding {
        channel: "slack".into(),
        workspace: workspace.clone(),
        tenant: by_hand.id.clone(),
        label: "Acme".into(),
        installed_at: DateTime::<Utc>::UNIX_EPOCH,
    };
    hand.bind_workspace(&binding).await.unwrap();
    assert_eq!(
        orm.workspace_binding("slack", &workspace).await.unwrap(),
        Some(binding.clone())
    );

    // Neither backend may transfer a workspace into another tenant.
    let moved = WorkspaceBinding {
        tenant: by_orm.id.clone(),
        label: "Acme, moved".into(),
        ..binding.clone()
    };
    assert!(orm.bind_workspace(&moved).await.is_err());
    assert!(hand.bind_workspace(&moved).await.is_err());
    assert_eq!(
        hand.workspace_binding("slack", &workspace).await.unwrap(),
        Some(binding.clone())
    );
    // Reinstall metadata can still be refreshed by the existing owner.
    let refreshed = WorkspaceBinding {
        label: "Acme, refreshed".into(),
        ..binding
    };
    orm.bind_workspace(&refreshed).await.unwrap();
    assert_eq!(
        hand.workspace_binding("slack", &workspace).await.unwrap(),
        Some(refreshed)
    );
    assert!(hand
        .workspace_binding("discord", &workspace)
        .await
        .unwrap()
        .is_none());
    assert!(orm
        .workspace_binding("discord", &workspace)
        .await
        .unwrap()
        .is_none());
}

/// **Where the two deliberately differ, and why it does not matter.**
///
/// `create_tenant` refuses a taken id or slug in both backends, but by different
/// mechanisms: the hand-written one lets the `UNIQUE` constraint fire and
/// translates the error, this one looks the row up first so it can name which of
/// the two was taken. The *outcome* — an error, and no second row — is what
/// callers depend on, and it has to be identical across a mixed deployment,
/// including when the duplicate was created by the other backend.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn both_backends_refuse_a_duplicate_tenant_created_by_the_other() {
    let Some((orm, hand)) = both().await else {
        return;
    };

    let original = Tenant {
        id: scratch_tenant("dupe"),
        slug: format!("s{}", uuid::Uuid::new_v4().simple()),
        display_name: "Original".into(),
        created_at: DateTime::<Utc>::UNIX_EPOCH,
    };
    orm.create_tenant(&original).await.unwrap();

    // A duplicate id, offered to the backend that did not create it.
    assert!(hand
        .create_tenant(&Tenant {
            slug: format!("s{}", uuid::Uuid::new_v4().simple()),
            display_name: "Impostor".into(),
            ..original.clone()
        })
        .await
        .is_err());
    // A duplicate slug, likewise.
    assert!(hand
        .create_tenant(&Tenant {
            id: scratch_tenant("dupe-other"),
            display_name: "Impostor".into(),
            ..original.clone()
        })
        .await
        .is_err());

    // And in the other direction.
    let by_hand = Tenant {
        id: scratch_tenant("dupe-hand"),
        slug: format!("s{}", uuid::Uuid::new_v4().simple()),
        display_name: "Original".into(),
        created_at: DateTime::<Utc>::UNIX_EPOCH,
    };
    hand.create_tenant(&by_hand).await.unwrap();
    assert!(orm
        .create_tenant(&Tenant {
            display_name: "Impostor".into(),
            ..by_hand.clone()
        })
        .await
        .is_err());

    // Nothing was overwritten by any of the refusals.
    assert_eq!(
        hand.get_tenant(&original.id).await.unwrap(),
        Some(original.clone())
    );
    assert_eq!(orm.get_tenant(&original.id).await.unwrap(), Some(original));
    assert_eq!(hand.get_tenant(&by_hand.id).await.unwrap(), Some(by_hand));

    // A slug that would be ambiguous in a URL is refused by both, before the
    // database is involved at all.
    for label in ["Not A Slug", ""] {
        let bad = Tenant {
            id: scratch_tenant("bad"),
            slug: label.into(),
            display_name: "Bad".into(),
            created_at: DateTime::<Utc>::UNIX_EPOCH,
        };
        assert!(
            orm.create_tenant(&bad).await.is_err(),
            "orm accepted {label:?}"
        );
        assert!(
            hand.create_tenant(&bad).await.is_err(),
            "postgres accepted {label:?}"
        );
    }
}

// ─── Which backend created the schema ─────────────────────────────────────
//
// Both backends create their tables on connect, and both are written to adopt
// tables that are already there. Which one got there first is therefore a real
// variable, and it is not the same in the two directions a transition can move:
// a **cutover** hands the ORM a schema the hand-written backend built, and a
// **rollback** hands the hand-written backend one the ORM's migrations built.
// The tests above run against the shared test database, whose creation order is
// whatever the run happened to do; these two pin each order down.

/// One representative pass over the trait, writing with each backend and
/// reading with the other.
async fn each_reads_what_the_other_wrote(orm: &OrmStorage, hand: &PostgresStorage) {
    let tenant = scratch_tenant("order");
    let since = Utc::now() - chrono::Duration::minutes(5);

    // The idempotency gate is one gate.
    assert!(orm.claim_event(&tenant, "slack:C1:1.1").await.unwrap());
    assert!(!hand.claim_event(&tenant, "slack:C1:1.1").await.unwrap());
    assert!(hand.claim_event(&tenant, "slack:C1:2.2").await.unwrap());
    assert!(!orm.claim_event(&tenant, "slack:C1:2.2").await.unwrap());

    // Configuration.
    let policy = ChannelPolicy {
        nudge_delay_secs: 137,
        ..ChannelPolicy::default()
    };
    orm.set_policy(&tenant, "slack", "C1", &policy)
        .await
        .unwrap();
    assert_eq!(
        hand.get_policy(&tenant, "slack", "C1").await.unwrap(),
        Some(policy)
    );
    hand.set_charter(&tenant, &charter_of("Link the ticket."))
        .await
        .unwrap();
    assert_eq!(
        orm.get_charter(&tenant).await.unwrap(),
        Some(charter_of("Link the ticket."))
    );

    // A nudge armed by one and restored by the other.
    let armed = nudge(&tenant, "slack:C1:1.1");
    orm.save_pending_nudge(&tenant, &armed).await.unwrap();
    let restored: Vec<_> = hand
        .load_pending_nudges()
        .await
        .unwrap()
        .into_iter()
        .filter(|n| n.tenant == tenant)
        .collect();
    assert_eq!(restored, vec![armed]);

    // Events, follow-ups and counters.
    let mut reply = event("C1", "3.3", "U1");
    reply.thread_root = Some("1.1".into());
    hand.record_event(&tenant, &reply).await.unwrap();
    assert!(orm
        .has_author_followup(&tenant, "slack", "C1", "1.1", "U1", since)
        .await
        .unwrap());
    orm.record_context_attached(&tenant, "slack:C1:1.1", 4)
        .await
        .unwrap();
    hand.record_nudge(&tenant, "slack:C1:1.1", "U1")
        .await
        .unwrap();
    assert_eq!(
        counters(&orm.counters_since(&tenant, since).await.unwrap()),
        counters(&hand.counters_since(&tenant, since).await.unwrap())
    );
    assert_eq!(
        counters(&hand.counters_since(&tenant, since).await.unwrap()),
        (1, 1, 4)
    );

    // Tenancy rows, which sign-in resolves against.
    let record = Tenant {
        id: scratch_tenant("order-t"),
        slug: format!("s{}", uuid::Uuid::new_v4().simple()),
        display_name: "Acme Corp".into(),
        created_at: DateTime::<Utc>::UNIX_EPOCH,
    };
    hand.create_tenant(&record).await.unwrap();
    assert_eq!(
        orm.get_tenant_by_slug(&record.slug).await.unwrap(),
        Some(record.clone())
    );
    let user = format!("u-{}", uuid::Uuid::new_v4().simple());
    orm.upsert_membership(
        &user,
        &Membership::new(record.id.as_str(), vec![Role::Operator]),
    )
    .await
    .unwrap();
    assert_eq!(
        hand.list_tenants_for_user(&user).await.unwrap(),
        orm.list_tenants_for_user(&user).await.unwrap()
    );

    let workspace = format!("T{}", uuid::Uuid::new_v4().simple());
    let binding = WorkspaceBinding {
        channel: "slack".into(),
        workspace: workspace.clone(),
        tenant: record.id,
        label: "Acme".into(),
        installed_at: DateTime::<Utc>::UNIX_EPOCH,
    };
    orm.bind_workspace(&binding).await.unwrap();
    assert_eq!(
        hand.workspace_binding("slack", &workspace).await.unwrap(),
        Some(binding)
    );
}

/// **The cutover.** A self-host or SaaS install running `driver = "postgres"`
/// switches to `driver = "orm"`: the migrations must adopt tables the
/// hand-written `CREATE TABLE IF NOT EXISTS` block created, in place, and the
/// two must still agree afterwards.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn the_orm_adopts_a_schema_the_hand_written_backend_created() {
    let Some(url) = private_schema("cutover").await else {
        return;
    };
    let hand = PostgresStorage::connect_with_pool_size(&url, 4)
        .await
        .expect("the hand-written backend should create the schema");
    let orm = OrmStorage::connect_with_pool_size(&url, 4)
        .await
        .expect("the orm should adopt a schema it did not create");
    each_reads_what_the_other_wrote(&orm, &hand).await;
}

/// **The rollback.** The switch above has to be undoable: an install already on
/// `driver = "orm"` must be able to go back to `driver = "postgres"` against the
/// database the migrations built. This is the direction that would break first,
/// because the migrations describe some columns as `varchar(255)` where the
/// hand-written schema says `TEXT` — the hand-written backend has to be happy
/// with tables that are not byte-for-byte its own.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn the_hand_written_backend_adopts_a_schema_the_orm_created() {
    let Some(url) = private_schema("rollback").await else {
        return;
    };
    let orm = OrmStorage::connect_with_pool_size(&url, 4)
        .await
        .expect("the orm should create the schema");
    let hand = PostgresStorage::connect_with_pool_size(&url, 4)
        .await
        .expect("the hand-written backend should adopt a schema it did not create");
    each_reads_what_the_other_wrote(&orm, &hand).await;
}

/// **The one difference the two schemas actually have, pinned down.**
///
/// The migrations give every key and indexed column `varchar(255)`; the
/// hand-written `CREATE TABLE` block gives it `TEXT`. That is deliberate — MySQL
/// will not index a `TEXT` column without a prefix length, and this crate exists
/// to serve MySQL too — but it means the ceiling on a message key is set by
/// **whichever backend created the database**, not by the one reading it. Both
/// backends inherit the same ceiling once the tables exist, so this is not one
/// backend being stricter than the other; it is a property of the schema they
/// share.
///
/// 255 is far beyond any real key — `slack:C01234567:1234567890.123456` is 35
/// characters — so nothing in the product is near it. It is asserted anyway
/// because "the two schemas are interchangeable" is the claim that keeps both
/// backends alive, and this is the single place it is not quite true. If the
/// widths are ever unified, this test fails and gets deleted on purpose.
#[tokio::test]
#[ignore = "needs EVERASYNC_TEST_PG_URL"]
async fn the_key_length_ceiling_is_set_by_whichever_backend_created_the_schema() {
    let Some(orm_made) = private_schema("width-orm").await else {
        return;
    };
    let Some(hand_made) = private_schema("width-hand").await else {
        return;
    };
    // Longer than the migrations' `varchar(255)`, shorter than anything `TEXT`
    // would object to.
    let long_key = format!("slack:C1:{}", "9".repeat(300));

    // Schema built by the migrations: 255, and both backends see that ceiling.
    let orm = OrmStorage::connect_with_pool_size(&orm_made, 2)
        .await
        .unwrap();
    let hand = PostgresStorage::connect_with_pool_size(&orm_made, 2)
        .await
        .unwrap();
    let tenant = scratch_tenant("width");
    assert!(
        orm.claim_event(&tenant, &long_key).await.is_err(),
        "a varchar(255) key column should refuse a 309-character key"
    );
    assert!(
        hand.claim_event(&tenant, &long_key).await.is_err(),
        "the ceiling belongs to the schema, not to the backend reading it"
    );

    // Schema built by hand: TEXT, so the same key is accepted — again by both.
    // The hand-written backend connects first here, so it is the creator.
    let hand = PostgresStorage::connect_with_pool_size(&hand_made, 2)
        .await
        .unwrap();
    let orm = OrmStorage::connect_with_pool_size(&hand_made, 2)
        .await
        .unwrap();
    let tenant = scratch_tenant("width");
    assert!(hand.claim_event(&tenant, &long_key).await.unwrap());
    assert!(
        !orm.claim_event(&tenant, &long_key).await.unwrap(),
        "and the gate still recognises it as the same key"
    );
}
