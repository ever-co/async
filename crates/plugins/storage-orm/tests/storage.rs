//! The `Storage` contract, exercised through `OrmStorage` against real SQLite.
//!
//! These mirror the tests the hand-written backends carry, because the point of
//! a second implementation of one trait is that it behaves like the first —
//! asserting it against the schema rather than assuming it from the schema.

use chrono::{DateTime, Utc};
use ever_async_core::{
    ChannelPolicy, InboundEvent, Membership, Role, Storage, Tenant, UserRef, WorkspaceBinding,
    DEFAULT_TENANT,
};
use ever_async_storage_orm::{OrmBackend, OrmStorage};
use std::sync::Arc;

mod support;
use support::{charter_of, nudge, TempDb};

async fn storage(label: &str) -> (TempDb, OrmStorage) {
    let db = TempDb::new(label);
    let storage = OrmStorage::connect(&db.url())
        .await
        .expect("sqlite should open");
    (db, storage)
}

fn event(conversation: &str, message_id: &str, thread_root: Option<&str>) -> InboundEvent {
    InboundEvent {
        connection_id: None,
        tenant: String::new(),
        channel: "slack".into(),
        workspace: "T1".into(),
        conversation: conversation.into(),
        message_id: message_id.into(),
        thread_root: thread_root.map(str::to_string),
        author: UserRef {
            id: "U1".into(),
            display_name: "Ada".into(),
            is_bot: false,
        },
        text: "I finished the PR".into(),
        links: Vec::new(),
        mentions: Vec::new(),
        is_edit: false,
        received_at: DateTime::from_timestamp_millis(5_000).unwrap_or(DateTime::<Utc>::UNIX_EPOCH),
    }
}

#[tokio::test]
async fn the_url_scheme_picks_the_backend() {
    let (_db, storage) = storage("backend").await;
    assert_eq!(storage.backend(), OrmBackend::Sqlite);
}

// ─── Isolation ────────────────────────────────────────────────────────────

/// **The isolation test.** Two tenants write to the same channel and the same
/// conversation id; neither may read a single field of the other's. This is the
/// guarantee that makes open sign-up safe, so it is asserted against this
/// backend rather than inferred from the schema.
#[tokio::test]
async fn two_tenants_cannot_see_each_others_policy_or_charter() {
    let (_db, s) = storage("isolation").await;

    let acme_policy = ChannelPolicy {
        nudge_delay_secs: 111,
        ..ChannelPolicy::default()
    };
    let globex_policy = ChannelPolicy {
        nudge_delay_secs: 222,
        ..ChannelPolicy::default()
    };
    s.set_policy("acme", "slack", "C1", &acme_policy)
        .await
        .unwrap();
    s.set_policy("globex", "slack", "C1", &globex_policy)
        .await
        .unwrap();
    s.set_charter("acme", &charter_of("Acme: link the ticket."))
        .await
        .unwrap();
    s.set_charter("globex", &charter_of("Globex: state the deadline."))
        .await
        .unwrap();

    // Each tenant reads back its own row, not the one written last.
    assert_eq!(
        s.get_policy("acme", "slack", "C1").await.unwrap(),
        Some(acme_policy)
    );
    assert_eq!(
        s.get_policy("globex", "slack", "C1").await.unwrap(),
        Some(globex_policy)
    );
    assert_eq!(
        s.get_charter("acme").await.unwrap(),
        Some(charter_of("Acme: link the ticket."))
    );
    assert_eq!(
        s.get_charter("globex").await.unwrap(),
        Some(charter_of("Globex: state the deadline."))
    );

    // A tenant nobody wrote for sees nothing at all — a fresh sign-up lands in
    // an empty tenant rather than in someone else's settings.
    assert_eq!(s.get_policy("stranger", "slack", "C1").await.unwrap(), None);
    assert_eq!(s.get_charter("stranger").await.unwrap(), None);
}

/// Digest counters are per tenant too — one tenant's activity must never show
/// up in another's report.
#[tokio::test]
async fn digest_counters_are_scoped_to_their_tenant() {
    let (_db, s) = storage("counters").await;
    let since = DateTime::<Utc>::UNIX_EPOCH;

    s.record_event("acme", &event("C1", "1.1", None))
        .await
        .unwrap();
    s.record_context_attached("acme", "slack:C1:1.1", 3)
        .await
        .unwrap();
    s.record_nudge("acme", "slack:C1:1.1", "U1").await.unwrap();

    let acme = s.counters_since("acme", since).await.unwrap();
    assert_eq!(acme.events_seen, 1);
    assert_eq!(acme.nudges_sent, 1);
    assert_eq!(acme.context_items_attached, 3);

    let globex = s.counters_since("globex", since).await.unwrap();
    assert_eq!(globex.events_seen, 0);
    assert_eq!(globex.nudges_sent, 0);
    assert_eq!(globex.context_items_attached, 0);
}

/// `SUM` is the one expression whose result type differs per dialect, so the
/// arithmetic is asserted rather than assumed — several rows, and none at all.
#[tokio::test]
async fn context_items_are_summed_not_counted() {
    let (_db, s) = storage("sum").await;
    let since = DateTime::<Utc>::UNIX_EPOCH;

    // No rows at all must be 0, not a failure to decode a NULL.
    assert_eq!(
        s.counters_since("acme", since)
            .await
            .unwrap()
            .context_items_attached,
        0
    );

    for items in [3_u32, 4, 5] {
        s.record_context_attached("acme", "slack:C1:1.1", items)
            .await
            .unwrap();
    }
    assert_eq!(
        s.counters_since("acme", since)
            .await
            .unwrap()
            .context_items_attached,
        12
    );
}

/// Events are scoped too, and the follow-up query is what decides whether a
/// nudge fires — a cross-tenant leak here would cancel someone else's nudge.
#[tokio::test]
async fn author_followup_is_scoped_and_matches_replies_and_edits() {
    let (_db, s) = storage("followup").await;
    let before = DateTime::<Utc>::UNIX_EPOCH;

    // A reply under the root.
    s.record_event("acme", &event("C1", "2.2", Some("1.1")))
        .await
        .unwrap();
    assert!(s
        .has_author_followup("acme", "slack", "C1", "1.1", "U1", before)
        .await
        .unwrap());

    // The same rows must be invisible to another tenant.
    assert!(!s
        .has_author_followup("globex", "slack", "C1", "1.1", "U1", before)
        .await
        .unwrap());

    // Another author's reply is not this author's follow-up.
    assert!(!s
        .has_author_followup("acme", "slack", "C1", "1.1", "U2", before)
        .await
        .unwrap());

    // An edit of the root message counts as a follow-up as well.
    let (_db2, s2) = storage("followup-edit").await;
    let mut edit = event("C1", "1.1", None);
    edit.is_edit = true;
    s2.record_event("acme", &edit).await.unwrap();
    assert!(s2
        .has_author_followup("acme", "slack", "C1", "1.1", "U1", before)
        .await
        .unwrap());

    // ...but only after the moment the nudge was scheduled.
    let after = DateTime::from_timestamp_millis(9_000).unwrap();
    assert!(!s2
        .has_author_followup("acme", "slack", "C1", "1.1", "U1", after)
        .await
        .unwrap());
}

// ─── The idempotency gate ─────────────────────────────────────────────────

#[tokio::test]
async fn claim_event_is_idempotent() {
    let (_db, s) = storage("claim").await;
    assert!(s.claim_event(DEFAULT_TENANT, "slack:C1:1.1").await.unwrap());
    assert!(!s.claim_event(DEFAULT_TENANT, "slack:C1:1.1").await.unwrap());
    assert!(s.claim_event(DEFAULT_TENANT, "slack:C1:2.2").await.unwrap());
}

/// The same platform message id in two tenants is two different messages, so
/// one tenant's de-duplication must never swallow another tenant's event.
#[tokio::test]
async fn claim_event_is_scoped_to_its_tenant() {
    let (_db, s) = storage("claim-scope").await;
    assert!(s.claim_event("acme", "slack:C1:1.1").await.unwrap());
    assert!(s.claim_event("globex", "slack:C1:1.1").await.unwrap());
}

/// **The gate has to hold under concurrency.** Slack retries aggressively, and
/// on Postgres several replicas can be handling the same retry at the same
/// instant. A read-then-write would let two of them both conclude "unseen" and
/// nudge the author twice; an insert that conflicts against the primary key
/// cannot. Exactly one caller may be told `true`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_one_of_many_racing_claims_wins() {
    let (_db, s) = storage("claim-race").await;
    let s = Arc::new(s);

    let racers: Vec<_> = (0..16)
        .map(|_| {
            let s = Arc::clone(&s);
            tokio::spawn(async move { s.claim_event("acme", "slack:C1:1.1").await })
        })
        .collect();

    let mut winners = 0;
    for racer in racers {
        if racer
            .await
            .expect("no task should panic")
            .expect("no claim should error")
        {
            winners += 1;
        }
    }
    assert_eq!(winners, 1, "exactly one racer may claim the message");
}

// ─── Pending nudges ───────────────────────────────────────────────────────

#[tokio::test]
async fn pending_nudges_round_trip_with_their_tenant() {
    let (_db, s) = storage("nudges").await;
    let acme = nudge("acme", "slack:C1:1.1");
    let globex = nudge("globex", "slack:C1:1.1");
    s.save_pending_nudge("acme", &acme).await.unwrap();
    s.save_pending_nudge("globex", &globex).await.unwrap();

    // Restore is global on purpose — boot has no principal to scope by — and
    // each nudge knows which tenant to fire in.
    let mut restored = s.load_pending_nudges().await.unwrap();
    restored.sort_by(|a, b| a.tenant.cmp(&b.tenant));
    assert_eq!(restored, vec![acme.clone(), globex.clone()]);

    // Deleting one tenant's nudge leaves the other's armed.
    s.delete_pending_nudge("acme", &acme.message_key)
        .await
        .unwrap();
    assert_eq!(s.load_pending_nudges().await.unwrap(), vec![globex]);
}

/// **The delivery gate.** With more than one replica every process arms its own
/// timer for the same nudge, so exactly one of them may be told it owns the
/// delivery — otherwise the author is nudged once per pod.
#[tokio::test]
async fn only_one_caller_claims_a_pending_nudge() {
    let (_db, s) = storage("nudge-claim").await;
    s.save_pending_nudge("acme", &nudge("acme", "slack:C1:1.1"))
        .await
        .unwrap();

    assert!(s.claim_pending_nudge("acme", "slack:C1:1.1").await.unwrap());
    assert!(
        !s.claim_pending_nudge("acme", "slack:C1:1.1").await.unwrap(),
        "a second claimant must lose"
    );
    // The claim consumed the row: the winner has nothing to delete, and a
    // restart cannot re-arm a nudge that has already been delivered.
    assert!(s.load_pending_nudges().await.unwrap().is_empty());

    // A nudge cancelled by a button press or `/async off` has no row left, so
    // every claimant loses and nobody nudges.
    assert!(!s
        .claim_pending_nudge("acme", "slack:C1:gone")
        .await
        .unwrap());
}

/// The same platform message id in two tenants is two different nudges.
#[tokio::test]
async fn a_nudge_claim_is_scoped_to_its_tenant() {
    let (_db, s) = storage("nudge-claim-tenant").await;
    s.save_pending_nudge("acme", &nudge("acme", "slack:C1:1.1"))
        .await
        .unwrap();
    s.save_pending_nudge("globex", &nudge("globex", "slack:C1:1.1"))
        .await
        .unwrap();

    assert!(s.claim_pending_nudge("acme", "slack:C1:1.1").await.unwrap());
    assert!(s
        .claim_pending_nudge("globex", "slack:C1:1.1")
        .await
        .unwrap());
}

/// Saving the same key twice replaces the nudge rather than failing or
/// duplicating it — a message edited during its grace period re-arms.
#[tokio::test]
async fn saving_a_pending_nudge_twice_replaces_it() {
    let (_db, s) = storage("nudges-replace").await;
    let mut n = nudge("acme", "slack:C1:1.1");
    s.save_pending_nudge("acme", &n).await.unwrap();

    n.due_at = DateTime::from_timestamp_millis(60_000).unwrap();
    n.text = "I finished the PR, ticket ABC-1".into();
    s.save_pending_nudge("acme", &n).await.unwrap();

    let restored = s.load_pending_nudges().await.unwrap();
    assert_eq!(restored.len(), 1, "the nudge must be replaced, not doubled");
    assert_eq!(restored[0].due_at.timestamp_millis(), 60_000);
    assert_eq!(restored[0].text, "I finished the PR, ticket ABC-1");
}

/// A nudge is saved under the tenant the **caller** resolved, whatever the
/// struct happened to carry.
#[tokio::test]
async fn the_callers_tenant_wins_over_the_structs() {
    let (_db, s) = storage("nudges-tenant").await;
    let n = nudge("stale", "slack:C1:1.1");
    s.save_pending_nudge("acme", &n).await.unwrap();

    let restored = s.load_pending_nudges().await.unwrap();
    assert_eq!(restored.len(), 1);
    assert_eq!(restored[0].tenant, "acme");
}

// ─── Tenancy tables ───────────────────────────────────────────────────────

#[tokio::test]
async fn tenants_and_memberships_round_trip() {
    let (_db, s) = storage("tenants").await;
    let acme = Tenant {
        id: "t-acme".into(),
        slug: "acme".into(),
        display_name: "Acme Corp".into(),
        created_at: DateTime::<Utc>::UNIX_EPOCH,
    };
    s.create_tenant(&acme).await.unwrap();
    assert_eq!(s.get_tenant("t-acme").await.unwrap(), Some(acme.clone()));
    assert_eq!(s.get_tenant_by_slug("acme").await.unwrap(), Some(acme));
    assert_eq!(s.get_tenant("t-nope").await.unwrap(), None);
    assert_eq!(s.get_tenant_by_slug("nope").await.unwrap(), None);

    // A duplicate id or slug is refused rather than silently overwriting.
    assert!(s
        .create_tenant(&Tenant {
            id: "t-acme".into(),
            slug: "other".into(),
            display_name: "Impostor".into(),
            created_at: DateTime::<Utc>::UNIX_EPOCH,
        })
        .await
        .is_err());
    assert!(s
        .create_tenant(&Tenant {
            id: "t-other".into(),
            slug: "acme".into(),
            display_name: "Impostor".into(),
            created_at: DateTime::<Utc>::UNIX_EPOCH,
        })
        .await
        .is_err());

    // A slug that would be ambiguous in a URL never reaches the database.
    assert!(s
        .create_tenant(&Tenant {
            id: "t-bad".into(),
            slug: "Not A Slug".into(),
            display_name: "Bad".into(),
            created_at: DateTime::<Utc>::UNIX_EPOCH,
        })
        .await
        .is_err());

    assert!(s.list_tenants_for_user("u1").await.unwrap().is_empty());
    s.upsert_membership("u1", &Membership::new("t-acme", vec![Role::Viewer]))
        .await
        .unwrap();
    s.upsert_membership("u1", &Membership::new("t-acme", vec![Role::Operator]))
        .await
        .unwrap();
    let held = s.list_tenants_for_user("u1").await.unwrap();
    assert_eq!(held.len(), 1, "upsert must replace, not duplicate");
    assert_eq!(held[0].roles, vec![Role::Operator]);
    assert!(s.list_tenants_for_user("u2").await.unwrap().is_empty());
}

#[tokio::test]
async fn workspace_bindings_round_trip() {
    let (_db, s) = storage("bindings").await;
    assert!(s.workspace_binding("slack", "T1").await.unwrap().is_none());

    let binding = WorkspaceBinding {
        channel: "slack".into(),
        workspace: "T1".into(),
        tenant: "t-acme".into(),
        label: "Acme".into(),
        installed_at: DateTime::<Utc>::UNIX_EPOCH,
    };
    s.bind_workspace(&binding).await.unwrap();
    assert_eq!(
        s.workspace_binding("slack", "T1").await.unwrap(),
        Some(binding.clone())
    );

    // Bindings are per channel: the same id on another platform is not it.
    assert!(s
        .workspace_binding("discord", "T1")
        .await
        .unwrap()
        .is_none());

    // A second tenant cannot take over the first tenant's workspace.
    let moved = WorkspaceBinding {
        tenant: "t-globex".into(),
        label: "Globex".into(),
        ..binding.clone()
    };
    assert!(s.bind_workspace(&moved).await.is_err());
    assert_eq!(
        s.workspace_binding("slack", "T1").await.unwrap(),
        Some(binding.clone())
    );
    let refreshed = WorkspaceBinding {
        label: "Acme renamed".into(),
        ..binding
    };
    s.bind_workspace(&refreshed).await.unwrap();
    assert_eq!(
        s.workspace_binding("slack", "T1").await.unwrap(),
        Some(refreshed)
    );
}

/// Everything survives the process going away — the reason a file backend
/// exists at all.
#[tokio::test]
async fn state_survives_a_reopen() {
    let db = TempDb::new("reopen");
    {
        let s = OrmStorage::connect(&db.url()).await.unwrap();
        s.set_charter("acme", &charter_of("Persisted."))
            .await
            .unwrap();
        s.save_pending_nudge("acme", &nudge("acme", "slack:C1:1.1"))
            .await
            .unwrap();
        assert!(s.claim_event("acme", "slack:C1:1.1").await.unwrap());
    }
    let s = OrmStorage::connect(&db.url()).await.unwrap();
    assert_eq!(
        s.get_charter("acme").await.unwrap(),
        Some(charter_of("Persisted."))
    );
    assert_eq!(s.load_pending_nudges().await.unwrap().len(), 1);
    assert!(!s.claim_event("acme", "slack:C1:1.1").await.unwrap());
}
