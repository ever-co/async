//! Every statement this backend issues, in one place.
//!
//! Two properties are worth more than the tidiness:
//!
//! 1. **Nothing is ever formatted into a statement.** Every value travels as a
//!    `$n` bind parameter, so a conversation id or a tenant slug cannot become
//!    SQL. The statements below are `const` — there is no code path that builds
//!    one from a runtime string.
//! 2. **`tenant` leads every scoped predicate and every scoped index**, so a
//!    scoped query is answered from an index over one tenant's rows rather than
//!    by scanning the table and filtering afterwards. Isolation and the query
//!    plan come from the same column.
//!
//! The unit tests at the bottom assert both properties over the whole set, so a
//! statement added later cannot quietly drop either one.

/// `settings.key` under which the per-tenant charter is stored.
///
/// Bound as a parameter rather than written into the statement, which keeps the
/// "no literal ever appears in SQL" rule mechanically checkable.
pub(crate) const CHARTER_KEY: &str = "charter";

/// Advisory-lock key held while the schema is created.
///
/// Several replicas boot at once, and concurrent `CREATE TABLE IF NOT EXISTS`
/// can collide in the system catalogs. A transaction-scoped advisory lock
/// serializes them, and being transaction-scoped it is released even if a
/// replica dies mid-migration.
pub(crate) const SCHEMA_LOCK_KEY: i64 = 0x4556_4153_594e_4301;

/// Take the schema lock for the rest of the transaction.
pub(crate) const TAKE_SCHEMA_LOCK: &str = "SELECT pg_advisory_xact_lock($1)";

// ─── Schema ───────────────────────────────────────────────────────────────

/// The full schema, created idempotently on connect.
///
/// Every scoped table carries `tenant TEXT NOT NULL` and puts it **first** in
/// the primary key or index. Leaving it out of the key would be the classic
/// tenancy bug: one global `settings.key = 'charter'` row means one charter for
/// every customer, and one tenant's policy silently overwrites another's.
pub(crate) const SCHEMA: &[&str] = &[
    // ── Tenancy tables (global by design — they define the boundaries) ──
    "CREATE TABLE IF NOT EXISTS tenants (
        id TEXT PRIMARY KEY,
        slug TEXT NOT NULL UNIQUE,
        display_name TEXT NOT NULL,
        created_at_ms BIGINT NOT NULL
    )",
    "CREATE TABLE IF NOT EXISTS memberships (
        user_id TEXT NOT NULL,
        tenant TEXT NOT NULL,
        tenant_name TEXT NOT NULL,
        roles TEXT NOT NULL,
        PRIMARY KEY (user_id, tenant)
    )",
    "CREATE TABLE IF NOT EXISTS workspace_bindings (
        channel TEXT NOT NULL,
        workspace TEXT NOT NULL,
        tenant TEXT NOT NULL,
        label TEXT NOT NULL DEFAULT '',
        installed_at_ms BIGINT NOT NULL,
        PRIMARY KEY (channel, workspace)
    )",
    "CREATE INDEX IF NOT EXISTS idx_bindings_tenant ON workspace_bindings (tenant)",
    // ── Scoped tables ───────────────────────────────────────────────────
    "CREATE TABLE IF NOT EXISTS events (
        tenant TEXT NOT NULL,
        channel TEXT NOT NULL,
        conversation TEXT NOT NULL,
        message_id TEXT NOT NULL,
        thread_root TEXT,
        author_id TEXT NOT NULL,
        is_edit BOOLEAN NOT NULL DEFAULT FALSE,
        received_at_ms BIGINT NOT NULL
    )",
    // Serves has_author_followup: one index seek inside one tenant.
    "CREATE INDEX IF NOT EXISTS idx_events_thread
        ON events (tenant, channel, conversation, author_id, received_at_ms)",
    // Serves the digest's events_seen count.
    "CREATE INDEX IF NOT EXISTS idx_events_tenant_at ON events (tenant, received_at_ms)",
    // The idempotency gate. The primary key IS the gate: `ON CONFLICT DO
    // NOTHING` against it is atomic across replicas, where a read-then-write
    // would race and nudge the same person twice.
    "CREATE TABLE IF NOT EXISTS seen_events (
        tenant TEXT NOT NULL,
        message_key TEXT NOT NULL,
        at_ms BIGINT NOT NULL,
        PRIMARY KEY (tenant, message_key)
    )",
    "CREATE TABLE IF NOT EXISTS policies (
        tenant TEXT NOT NULL,
        channel TEXT NOT NULL,
        conversation TEXT NOT NULL,
        json TEXT NOT NULL,
        PRIMARY KEY (tenant, channel, conversation)
    )",
    "CREATE TABLE IF NOT EXISTS settings (
        tenant TEXT NOT NULL,
        key TEXT NOT NULL,
        json TEXT NOT NULL,
        PRIMARY KEY (tenant, key)
    )",
    "CREATE TABLE IF NOT EXISTS pending_nudges (
        tenant TEXT NOT NULL,
        message_key TEXT NOT NULL,
        json TEXT NOT NULL,
        due_at_ms BIGINT NOT NULL,
        PRIMARY KEY (tenant, message_key)
    )",
    // Restore-after-restart reads every tenant's nudges in due order.
    "CREATE INDEX IF NOT EXISTS idx_pending_due ON pending_nudges (due_at_ms)",
    "CREATE TABLE IF NOT EXISTS nudges (
        tenant TEXT NOT NULL,
        message_key TEXT NOT NULL,
        author_id TEXT NOT NULL,
        at_ms BIGINT NOT NULL
    )",
    "CREATE INDEX IF NOT EXISTS idx_nudges_tenant_at ON nudges (tenant, at_ms)",
    "CREATE TABLE IF NOT EXISTS contexts (
        tenant TEXT NOT NULL,
        message_key TEXT NOT NULL,
        items BIGINT NOT NULL,
        at_ms BIGINT NOT NULL
    )",
    "CREATE INDEX IF NOT EXISTS idx_contexts_tenant_at ON contexts (tenant, at_ms)",
];

// ─── Scoped writes ────────────────────────────────────────────────────────

pub(crate) const INSERT_EVENT: &str = "INSERT INTO events
    (tenant, channel, conversation, message_id, thread_root, author_id, is_edit, received_at_ms)
    VALUES ($1, $2, $3, $4, $5, $6, $7, $8)";

/// The idempotency gate. `ON CONFLICT DO NOTHING` reports 0 rows for a
/// redelivery and 1 for a first sighting, decided by the database rather than
/// by this process — which is what makes it correct with several replicas
/// racing on the same Slack retry.
pub(crate) const CLAIM_EVENT: &str = "INSERT INTO seen_events (tenant, message_key, at_ms)
    VALUES ($1, $2, $3)
    ON CONFLICT (tenant, message_key) DO NOTHING";

pub(crate) const UPSERT_POLICY: &str = "INSERT INTO policies (tenant, channel, conversation, json)
    VALUES ($1, $2, $3, $4)
    ON CONFLICT (tenant, channel, conversation) DO UPDATE SET json = EXCLUDED.json";

pub(crate) const UPSERT_SETTING: &str = "INSERT INTO settings (tenant, key, json)
    VALUES ($1, $2, $3)
    ON CONFLICT (tenant, key) DO UPDATE SET json = EXCLUDED.json";

pub(crate) const UPSERT_PENDING_NUDGE: &str =
    "INSERT INTO pending_nudges (tenant, message_key, json, due_at_ms)
    VALUES ($1, $2, $3, $4)
    ON CONFLICT (tenant, message_key)
        DO UPDATE SET json = EXCLUDED.json, due_at_ms = EXCLUDED.due_at_ms";

pub(crate) const DELETE_PENDING_NUDGE: &str =
    "DELETE FROM pending_nudges WHERE tenant = $1 AND message_key = $2";

/// **The delivery gate.** Whoever this statement returns a row to is the one
/// process in the fleet that sends this nudge.
///
/// 🛑 `SELECT` the row, decide, then `DELETE` it — the obvious spelling — is
/// wrong here for exactly the reason [`CLAIM_EVENT`] is an `ON CONFLICT` insert
/// rather than a lookup: the read and the write are two statements, so two
/// replicas whose in-process timers fire at the same instant both read
/// "pending", both conclude they should send, and the author gets two copies of
/// a private nudge. `DELETE ... RETURNING` is one statement. Postgres
/// serializes concurrent deletes of the same row and re-evaluates the predicate
/// against the committed version, so the loser matches nothing and returns no
/// row — the winner is chosen by the database, not by this process.
///
/// It is also why the claim *consumes* the row: the winner has nothing left to
/// clean up, and a nudge already cancelled by a button press or `/async off` has
/// no row for any replica to win.
pub(crate) const CLAIM_PENDING_NUDGE: &str =
    "DELETE FROM pending_nudges WHERE tenant = $1 AND message_key = $2 RETURNING message_key";

pub(crate) const INSERT_NUDGE: &str = "INSERT INTO nudges (tenant, message_key, author_id, at_ms)
    VALUES ($1, $2, $3, $4)";

pub(crate) const INSERT_CONTEXT: &str = "INSERT INTO contexts (tenant, message_key, items, at_ms)
    VALUES ($1, $2, $3, $4)";

// ─── Scoped reads ─────────────────────────────────────────────────────────

/// `$6` is the thread root, matched either as the parent of a reply or as the
/// id of the message itself when the author edited it in place.
pub(crate) const HAS_AUTHOR_FOLLOWUP: &str = "SELECT EXISTS (
        SELECT 1 FROM events
        WHERE tenant = $1 AND channel = $2 AND conversation = $3 AND author_id = $4
          AND received_at_ms > $5
          AND (thread_root = $6 OR (is_edit AND message_id = $6))
    )";

pub(crate) const SELECT_POLICY: &str =
    "SELECT json FROM policies WHERE tenant = $1 AND channel = $2 AND conversation = $3";

pub(crate) const SELECT_SETTING: &str = "SELECT json FROM settings WHERE tenant = $1 AND key = $2";

pub(crate) const COUNT_EVENTS_SINCE: &str =
    "SELECT COUNT(*) FROM events WHERE tenant = $1 AND received_at_ms > $2";

pub(crate) const COUNT_NUDGES_SINCE: &str =
    "SELECT COUNT(*) FROM nudges WHERE tenant = $1 AND at_ms > $2";

/// `SUM` over `BIGINT` yields `NUMERIC` in Postgres, which does not decode as
/// an `i64` — the cast is load-bearing, not cosmetic.
pub(crate) const SUM_CONTEXT_ITEMS_SINCE: &str =
    "SELECT COALESCE(SUM(items), 0)::BIGINT FROM contexts WHERE tenant = $1 AND at_ms > $2";

// ─── Global reads and writes ──────────────────────────────────────────────
//
// Deliberately unscoped. Boot has no principal to scope by, and tenancy rows
// are what *define* the boundaries, so they cannot sit inside one.

pub(crate) const SELECT_PENDING_NUDGES: &str =
    "SELECT tenant, json FROM pending_nudges ORDER BY due_at_ms ASC";

pub(crate) const INSERT_TENANT: &str =
    "INSERT INTO tenants (id, slug, display_name, created_at_ms) VALUES ($1, $2, $3, $4)";

pub(crate) const SELECT_TENANT_BY_ID: &str =
    "SELECT id, slug, display_name, created_at_ms FROM tenants WHERE id = $1";

pub(crate) const SELECT_TENANT_BY_SLUG: &str =
    "SELECT id, slug, display_name, created_at_ms FROM tenants WHERE slug = $1";

pub(crate) const SELECT_MEMBERSHIPS: &str =
    "SELECT tenant, tenant_name, roles FROM memberships WHERE user_id = $1 ORDER BY tenant ASC";

pub(crate) const UPSERT_MEMBERSHIP: &str =
    "INSERT INTO memberships (user_id, tenant, tenant_name, roles)
    VALUES ($1, $2, $3, $4)
    ON CONFLICT (user_id, tenant)
        DO UPDATE SET tenant_name = EXCLUDED.tenant_name, roles = EXCLUDED.roles";

pub(crate) const UPSERT_BINDING: &str =
    "INSERT INTO workspace_bindings (channel, workspace, tenant, label, installed_at_ms)
    VALUES ($1, $2, $3, $4, $5)
    ON CONFLICT (channel, workspace) DO UPDATE SET
        label = EXCLUDED.label,
        installed_at_ms = EXCLUDED.installed_at_ms
    WHERE workspace_bindings.tenant = EXCLUDED.tenant";

pub(crate) const SELECT_BINDING: &str = "SELECT channel, workspace, tenant, label, installed_at_ms
    FROM workspace_bindings WHERE channel = $1 AND workspace = $2";

#[cfg(test)]
mod tests {
    use super::*;

    /// Statements whose rows belong to a customer and which therefore must
    /// filter on `tenant = $1`.
    const SCOPED_FILTERS: &[(&str, &str)] = &[
        ("HAS_AUTHOR_FOLLOWUP", HAS_AUTHOR_FOLLOWUP),
        ("SELECT_POLICY", SELECT_POLICY),
        ("SELECT_SETTING", SELECT_SETTING),
        ("COUNT_EVENTS_SINCE", COUNT_EVENTS_SINCE),
        ("COUNT_NUDGES_SINCE", COUNT_NUDGES_SINCE),
        ("SUM_CONTEXT_ITEMS_SINCE", SUM_CONTEXT_ITEMS_SINCE),
        ("DELETE_PENDING_NUDGE", DELETE_PENDING_NUDGE),
        ("CLAIM_PENDING_NUDGE", CLAIM_PENDING_NUDGE),
    ];

    /// Scoped writes: `tenant` must be the first column and take `$1`.
    const SCOPED_INSERTS: &[(&str, &str)] = &[
        ("INSERT_EVENT", INSERT_EVENT),
        ("CLAIM_EVENT", CLAIM_EVENT),
        ("UPSERT_POLICY", UPSERT_POLICY),
        ("UPSERT_SETTING", UPSERT_SETTING),
        ("UPSERT_PENDING_NUDGE", UPSERT_PENDING_NUDGE),
        ("INSERT_NUDGE", INSERT_NUDGE),
        ("INSERT_CONTEXT", INSERT_CONTEXT),
    ];

    /// Statements that are global on purpose.
    const GLOBAL: &[(&str, &str)] = &[
        ("TAKE_SCHEMA_LOCK", TAKE_SCHEMA_LOCK),
        ("SELECT_PENDING_NUDGES", SELECT_PENDING_NUDGES),
        ("INSERT_TENANT", INSERT_TENANT),
        ("SELECT_TENANT_BY_ID", SELECT_TENANT_BY_ID),
        ("SELECT_TENANT_BY_SLUG", SELECT_TENANT_BY_SLUG),
        ("SELECT_MEMBERSHIPS", SELECT_MEMBERSHIPS),
        ("UPSERT_MEMBERSHIP", UPSERT_MEMBERSHIP),
        ("UPSERT_BINDING", UPSERT_BINDING),
        ("SELECT_BINDING", SELECT_BINDING),
    ];

    fn all() -> Vec<(&'static str, &'static str)> {
        let mut out = Vec::new();
        out.extend_from_slice(SCOPED_FILTERS);
        out.extend_from_slice(SCOPED_INSERTS);
        out.extend_from_slice(GLOBAL);
        out
    }

    /// The `$n` placeholder numbers appearing in a statement.
    fn placeholders(sql: &str) -> Vec<u32> {
        let bytes = sql.as_bytes();
        let mut out = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'$' {
                let mut j = i + 1;
                let mut n: u32 = 0;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    n = n * 10 + u32::from(bytes[j] - b'0');
                    j += 1;
                }
                if j > i + 1 {
                    out.push(n);
                }
                i = j;
            } else {
                i += 1;
            }
        }
        out
    }

    /// **The isolation test, at the SQL level.** A scoped read or delete that
    /// forgot `tenant = $1` would compile, pass a single-tenant test, and leak
    /// every other customer's rows.
    #[test]
    fn every_scoped_read_filters_on_tenant_first() {
        for (name, sql) in SCOPED_FILTERS {
            assert!(
                sql.contains("tenant = $1"),
                "{name} must filter on `tenant = $1`"
            );
        }
    }

    #[test]
    fn every_scoped_write_puts_tenant_first() {
        for (name, sql) in SCOPED_INSERTS {
            assert!(
                sql.contains("(tenant,"),
                "{name} must write `tenant` as its first column"
            );
            assert!(
                sql.contains("VALUES ($1,"),
                "{name} must bind the tenant to $1"
            );
        }
    }

    /// No value is ever formatted into SQL, so nothing a client sends can turn
    /// into syntax. A single quote anywhere would mean a literal crept in — the
    /// one exception is the empty-string column default in the schema.
    #[test]
    fn no_statement_contains_a_literal() {
        for (name, sql) in all() {
            assert!(
                !sql.contains('\''),
                "{name} contains a quoted literal; bind it as a parameter instead"
            );
        }
        let literals: usize = SCHEMA.iter().map(|s| s.matches('\'').count()).sum();
        assert_eq!(
            literals, 2,
            "only `label TEXT NOT NULL DEFAULT ''` may quote"
        );
    }

    /// Placeholders must run $1..$n with no gaps, or the parameter slice the
    /// caller passes silently mismatches the statement.
    #[test]
    fn placeholders_are_contiguous_from_one() {
        for (name, sql) in all() {
            let used = placeholders(sql);
            if used.is_empty() {
                continue;
            }
            let max = used.iter().copied().max().unwrap_or(0);
            for n in 1..=max {
                assert!(used.contains(&n), "{name} skips ${n}");
            }
            assert!(used.iter().all(|n| *n >= 1), "{name} uses $0");
        }
    }

    /// The claim is what stops a retried webhook from nudging twice. If it ever
    /// became a read-then-write, two replicas would both see "unseen".
    #[test]
    fn claim_is_an_atomic_insert_not_a_read_then_write() {
        assert!(CLAIM_EVENT.starts_with("INSERT INTO seen_events"));
        assert!(CLAIM_EVENT.contains("ON CONFLICT (tenant, message_key) DO NOTHING"));
        assert!(
            !CLAIM_EVENT.contains("SELECT"),
            "the claim must not read before writing"
        );
    }

    /// The delivery gate, held to the same standard as the ingress one. If it
    /// ever became a read-then-write, two replicas whose timers fire together
    /// would both decide to send and the author would be nudged twice — the one
    /// failure this product cannot have.
    #[test]
    fn the_nudge_claim_is_one_statement_not_a_read_then_write() {
        assert!(CLAIM_PENDING_NUDGE.starts_with("DELETE FROM pending_nudges"));
        assert!(
            CLAIM_PENDING_NUDGE.contains("RETURNING"),
            "the claim must report the row it took"
        );
        assert!(
            !CLAIM_PENDING_NUDGE.contains("SELECT"),
            "the claim must not read before writing"
        );
    }

    #[test]
    fn every_scoped_table_declares_a_tenant_column() {
        for table in [
            "events",
            "seen_events",
            "policies",
            "settings",
            "pending_nudges",
            "nudges",
            "contexts",
            "memberships",
            "workspace_bindings",
        ] {
            let ddl = SCHEMA
                .iter()
                .find(|s| s.contains(&format!("CREATE TABLE IF NOT EXISTS {table} (")))
                .unwrap_or_else(|| panic!("no CREATE TABLE for {table}"));
            assert!(
                ddl.contains("tenant TEXT NOT NULL"),
                "{table} must carry `tenant TEXT NOT NULL`"
            );
        }
    }

    /// Isolation and the query plan come from the same column: an index that
    /// did not lead with `tenant` would make a scoped query scan every
    /// tenant's rows.
    #[test]
    fn scoped_indexes_lead_with_tenant() {
        for index in [
            "idx_events_thread",
            "idx_events_tenant_at",
            "idx_nudges_tenant_at",
            "idx_contexts_tenant_at",
        ] {
            let ddl = SCHEMA
                .iter()
                .find(|s| s.contains(index))
                .unwrap_or_else(|| panic!("no index {index}"));
            assert!(ddl.contains("(tenant,"), "{index} must lead with `tenant`");
        }
    }

    /// Every table the scoped statements touch is actually created.
    #[test]
    fn schema_is_idempotent_and_complete() {
        for stmt in SCHEMA {
            assert!(
                stmt.contains("IF NOT EXISTS"),
                "schema statements must be re-runnable: {stmt}"
            );
        }
        for table in [
            "tenants",
            "memberships",
            "workspace_bindings",
            "events",
            "seen_events",
            "policies",
            "settings",
            "pending_nudges",
            "nudges",
            "contexts",
        ] {
            assert!(
                SCHEMA
                    .iter()
                    .any(|s| s.contains(&format!("CREATE TABLE IF NOT EXISTS {table} ("))),
                "{table} is missing from the schema"
            );
        }
    }

    /// `SUM` over `BIGINT` returns `NUMERIC`; without the cast the digest query
    /// fails to decode at runtime, which no amount of unit testing of Rust
    /// would catch.
    #[test]
    fn context_sum_is_cast_back_to_bigint() {
        assert!(SUM_CONTEXT_ITEMS_SINCE.contains("::BIGINT"));
        assert!(SUM_CONTEXT_ITEMS_SINCE.contains("COALESCE"));
    }
}
