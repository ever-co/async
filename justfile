# Ever Async task runner — https://just.systems
# Windows: install `just` (winget install Casey.Just | cargo install just |
# scoop install just); recipes are plain sh commands, Git Bash provides sh.

# List available recipes
default:
    @just --list

# Type-check the whole Rust workspace
check:
    cargo check --workspace --all-features

# Run every Rust test
test:
    cargo test --workspace --all-features

# Format Rust code in place
fmt:
    cargo fmt --all

# Clippy over the whole workspace (advisory — see .github/workflows/ci.yml)
lint:
    cargo clippy --workspace --all-features

# Release build of the workspace (produces target/release/everasync)
build:
    cargo build --release --workspace

# Dashboard dev server with hot reload
dashboard-dev:
    pnpm --filter @ever-async/dashboard dev

# Production dashboard build (packages/apps/dashboard/dist)
dashboard-build:
    pnpm --filter @ever-async/dashboard build

# Build the deployment image
docker-build:
    docker build -t everasync:local .

# Run the server from source (expects everasync.toml in the repo root)
serve:
    cargo run -p ever-async-cli -- serve
