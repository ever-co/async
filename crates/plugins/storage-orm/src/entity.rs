//! Every table, described once.
//!
//! This file is the point of the crate. The two hand-written backends each
//! carry their own copy of this schema — `SqliteStorage` in `crates/core` and
//! `ever-async-storage-postgres` — and they have already drifted: the Postgres
//! set has `idx_events_tenant_at` and `idx_pending_due`, the SQLite set never
//! got either. Describing the tables once, here, is what stops the next column
//! from being added to one backend and forgotten in the other.
//!
//! ## Tenancy
//!
//! Every scoped table carries `tenant`, and `tenant` is **first** in the
//! primary key wherever there is one. That is not cosmetic. A `settings` table
//! keyed on `key` alone would hold one `charter` row for the whole deployment,
//! so every customer would share one charter and one tenant's policy would
//! silently overwrite another's. The key is the isolation.
//!
//! ## Why three tables declare a primary key the database does not have
//!
//! `events`, `nudges` and `contexts` are append-only logs. Neither hand-written
//! backend gave them a primary key, because nothing ever looks a row up by one —
//! they are only ever inserted, counted, and scanned inside one tenant.
//!
//! SeaORM nonetheless requires `DeriveEntityModel` to name a primary key. So
//! each of the three names one, **as entity metadata only**: the migrations
//! create no such constraint, and no code path in this crate calls
//! `find_by_id`, `update`, or `delete` on them. Declaring one is what lets the
//! ORM adopt the existing tables untouched — the alternative, adding a
//! surrogate `id`, would force a full table rebuild on every existing database
//! including the ones already at the current schema, and would buy nothing.

/// Customer boundaries. Global by design: these rows *define* the tenants, so
/// they cannot themselves sit inside one.
pub mod tenants {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "tenants")]
    pub struct Model {
        /// Stable opaque id, used as the `tenant` value on every scoped row.
        #[sea_orm(primary_key, auto_increment = false)]
        pub id: String,
        /// URL-safe handle. Unique, because it is what a URL resolves by.
        #[sea_orm(unique)]
        pub slug: String,
        pub display_name: String,
        pub created_at_ms: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// One person's standing in one tenant.
pub mod memberships {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "memberships")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub user_id: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub tenant: String,
        pub tenant_name: String,
        /// `Vec<Role>` as JSON. Stored as text rather than a native array so
        /// the column means the same thing on all three backends.
        pub roles: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// Which tenant owns a chat workspace (a Slack team, a Discord guild).
///
/// Keyed on the platform pair rather than on the tenant: the lookup that
/// matters runs before a tenant is known — it is what *resolves* the tenant for
/// an inbound event.
pub mod workspace_bindings {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "workspace_bindings")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub channel: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub workspace: String,
        pub tenant: String,
        pub label: String,
        pub installed_at_ms: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// Every message the pipeline saw. Append-only; see the module docs for why the
/// primary key below is metadata rather than a constraint.
pub mod events {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "events")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub tenant: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub channel: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub conversation: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub message_id: String,
        /// Parent message when this is a thread reply.
        pub thread_root: Option<String>,
        pub author_id: String,
        /// `true` when the platform delivered this as an edit of `message_id`.
        pub is_edit: bool,
        #[sea_orm(primary_key, auto_increment = false)]
        pub received_at_ms: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// The idempotency gate. Its primary key **is** the gate: an insert that
/// conflicts with it is how a redelivered webhook is recognised, atomically,
/// without reading first. See `OrmStorage::claim_event`.
pub mod seen_events {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "seen_events")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub tenant: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub message_key: String,
        pub at_ms: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// Per-conversation policy overrides, as JSON.
pub mod policies {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "policies")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub tenant: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub channel: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub conversation: String,
        pub json: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// Per-tenant key/value settings. The charter lives here under `key =
/// 'charter'` — **one row per tenant**, which is exactly what putting `tenant`
/// in the primary key buys.
pub mod settings {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "settings")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub tenant: String,
        /// A reserved word in MySQL. Harmless: sea-query quotes every
        /// identifier it emits, per dialect.
        #[sea_orm(primary_key, auto_increment = false)]
        pub key: String,
        pub json: String,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// Nudges waiting out their grace period, so a restart does not drop them.
pub mod pending_nudges {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "pending_nudges")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub tenant: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub message_key: String,
        /// The serialized [`ever_async_core::PendingNudge`].
        pub json: String,
        pub due_at_ms: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// Delivered nudges, for digest counters. Append-only.
pub mod nudges {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "nudges")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub tenant: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub message_key: String,
        pub author_id: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub at_ms: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}

/// Context cards attached, for digest counters. Append-only.
pub mod contexts {
    use sea_orm::entity::prelude::*;

    #[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel)]
    #[sea_orm(table_name = "contexts")]
    pub struct Model {
        #[sea_orm(primary_key, auto_increment = false)]
        pub tenant: String,
        #[sea_orm(primary_key, auto_increment = false)]
        pub message_key: String,
        /// How many items that card carried. `i64` because the column is a
        /// 64-bit integer on every backend; the trait hands us a `u32`.
        pub items: i64,
        #[sea_orm(primary_key, auto_increment = false)]
        pub at_ms: i64,
    }

    #[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
    pub enum Relation {}

    impl ActiveModelBehavior for ActiveModel {}
}
