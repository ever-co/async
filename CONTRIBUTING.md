# Contributing to Ever Async

Thanks for helping build the open-source context layer for async work. Before
anything else, read [ARCHITECTURE.md](ARCHITECTURE.md) — it explains the design
priorities that every change is judged against (speed, modularity, politeness).

## Dev setup

- **Rust** — install [rustup](https://rustup.rs); `rust-toolchain.toml` pins the
  toolchain to **1.94** and rustup picks it up automatically on the first
  `cargo` command. No manual toolchain selection needed. The workspace **MSRV is
  1.85** (`Cargo.toml` `rust-version`, matched by `clippy.toml`): the toolchain
  tracks what dependencies need — SeaORM 2 and the sqlx 0.9 stack under it
  declare `rust-version = 1.94` — while the MSRV tracks what the code needs.
  `ever-async-storage-orm` is the only crate that needs 1.94; keep new code
  compiling on 1.85.
- **Node** — Node 22+ with **pnpm 10** (`corepack enable` provisions the exact
  version pinned in `package.json#packageManager`).
- **just** (optional, recommended) — task runner for the common commands below.
  On Windows install it explicitly (`winget install Casey.Just` or
  `cargo install just`); recipes run through `sh`, which Git Bash provides.

```bash
just            # list recipes
just check      # cargo check --workspace --all-features
just test       # cargo test  --workspace --all-features
just fmt        # cargo fmt --all
just lint       # cargo clippy --workspace --all-features
just serve      # cargo run -p ever-async-cli -- serve
just dashboard-dev
```

Copy `.env.example` to `.env` for any secrets your local run needs — secrets
never live in `everasync.toml`, only environment-variable names do (`*_env`
keys).

## Branch model: develop → stage → main

Every change follows the three-branch promotion cascade:

1. Branch from **`develop`**, open a PR back into `develop`.
2. Promotion to **`stage`** and then **`main`** happens by merging the branch
   below it (PR from `develop` → `stage`, then `stage` → `main`).
3. **No cherry-picks.** Promote the whole branch or wait — cherry-picking
   diverges the branches and manufactures merge conflicts later. If `develop`
   carries unfinished work, finish or gate it; do not pick around it.

`main` is the released state; CI runs on pushes and PRs to all three branches.

## Commit messages

Conventional Commits: `type(scope): summary` — e.g.
`feat(channel-slack): verify request signatures`,
`fix(core): cancel nudge on thread reply`, `docs: slack app manifest`.
Common types: `feat`, `fix`, `docs`, `refactor`, `test`, `chore`, `ci`.

## Architecture rule: plugins depend only on core

This is the one non-negotiable dependency rule:

- `crates/core` (**ever-async-core**) never names a platform and never depends
  on a plugin.
- Every crate under `crates/plugins/` depends **only** on `ever-async-core`
  (plus external crates from `[workspace.dependencies]`).
- `crates/cli` is the sole composition root — the only place plugins meet.

A PR that makes core aware of Slack, or a plugin aware of another plugin, will
be declined regardless of how convenient it is.

## Adding a channel or connector plugin

Use `crates/plugins/channel-slack` or `channel-discord` as the template. They
are deliberately the same shape — `lib.rs` (config + trait impl), `verify.rs`
(signature gate), `events.rs` (ingress parsing), `api.rs` (egress) — so reading
one teaches you the other, and the differences between them are exactly the
places a platform forces your hand.

1. **Create the crate** at `crates/plugins/channel-<name>/` (or
   `connector-<name>/`), package name `ever-async-channel-<name>`. Depend on
   `ever-async-core = { workspace = true }` and nothing else internal.
2. **Implement the trait** — `ChannelPlugin` (`ingest` + `act`) or
   `ConnectorPlugin` (`resolve`). `ingest` MUST verify the platform signature
   and return `AsyncError::Verification` on failure before parsing anything.
3. **Register the workspace member** — add the crate to `[workspace] members`
   and `[workspace.dependencies]` in the root `Cargo.toml`.
4. **Feature-gate it in the CLI** — in `crates/cli/Cargo.toml`, add the crate
   as an `optional = true` dependency plus a feature
   (`<name> = ["dep:ever-async-channel-<name>"]`), and add it to the `default`
   feature list if it should ship by default.
5. **Wire assembly** — register the plugin in `crates/cli/src/assemble.rs`
   behind `#[cfg(feature = "<name>")]`, constructing it from its config section
   (`[channels.<name>]` / `[connectors.<name>]`).
6. **Config + secrets** — the plugin deserializes its own raw TOML section;
   secrets go through `ever_async_core::section_secret` (`<key>_env = "VAR"`
   in config, value in the environment). Never log a secret, and never derive
   `Debug` on a struct holding one — write it by hand and print `<redacted>`.
   Add the variable to `.env.example`, add the section to the `everasync init`
   template in `crates/cli/src/init.rs`, and add a row to the reference table in
   `docs/configuration.md`.
7. **Docs + tests** — a setup guide under `docs/channels/` or
   `docs/connectors/` (matching the plugin's family; `docs/integrations/` is for
   cross-product contracts like Ever Gauzy SSO) and unit tests for signature
   verification and normalization. New pages are picked up by the docs sidebar
   automatically inside an autogenerated category; a page in a new folder needs a
   category added to `packages/apps/docs/sidebarsPlatform.ts`.

The result must compile out cleanly: `cargo check -p ever-async-cli
--no-default-features` must still build without your crate.

## Before you push

```bash
just fmt && just lint && just test
```

CI enforces `cargo fmt --check`; clippy is advisory during the MVP but will
become `-D warnings` — treat new warnings as bugs.
