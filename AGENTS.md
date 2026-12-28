# AGENTS.md

`storyship` is a Rust terminal RSS 2.0, RSS 1.0 (RDF), and Atom feed reader
(library + `storyship` CLI/TUI binary) backed by a local SQLite cache.

## Build and test

```bash
cargo fmt --check
cargo clippy --locked --all-targets
cargo build --locked
```

Run tests with isolated `HOME` and XDG directories while preserving the Rust
toolchain paths:

```bash
REAL_CARGO_HOME="${CARGO_HOME:-$HOME/.cargo}"
REAL_RUSTUP_HOME="${RUSTUP_HOME:-$HOME/.rustup}"
TMP_ENV="$(mktemp -d)"
trap 'rm -rf "$TMP_ENV"' EXIT
mkdir -p "$TMP_ENV/home" "$TMP_ENV/data" "$TMP_ENV/config"
CARGO_HOME="$REAL_CARGO_HOME" RUSTUP_HOME="$REAL_RUSTUP_HOME" \
  HOME="$TMP_ENV/home" XDG_DATA_HOME="$TMP_ENV/data" XDG_CONFIG_HOME="$TMP_ENV/config" \
  cargo test --locked
```

CI runs `cargo clippy --locked --all-targets` without `-D warnings` because
`src/lib/channel.rs` has two pre-existing warnings (`large_enum_variant` and
`type_complexity`).

## Module map

- `src/bin/main.rs`: CLI entry point; builds Tokio runtime, opens `Store`, handles `--file`/`--reload`/`--offline`, starts TUI.
- `src/lib/mod.rs`: library root with `#![deny(missing_docs)]`.
- `src/lib/args.rs`: `clap` CLI flags (`Args`).
- `src/lib/config.rs`: `AppConfig` loading via `config` and `confy` (`storyship`/`config`).
- `src/lib/consts.rs`: paging constants (`PAGING_MAX`, `DEFAULT_PAGES`).
- `src/lib/store.rs`: SQLite WAL cache, windowed queries, read state, refresh generations, migrations.
- `src/lib/fetcher.rs`: bounded parallel HTTP fetcher, SSRF and proxy guards, conditional requests, `RefreshCancel`.
- `src/lib/parser.rs`: streaming RSS 2.0, RSS 1.0 (RDF), and Atom parser with cancel flag and deadline.
- `src/lib/sanitize.rs`: strips terminal escapes, C0/C1 and BiDi controls; restricts URLs to `http://`/`https://`.
- `src/lib/channel.rs`: legacy RSS/Atom fetch and parse module (kept for its unit tests and public API).
- `src/lib/app.rs`: `App` state and background DB write operations (`DbWriteOp`).
- `src/lib/event.rs`, `src/lib/tui.rs`, `src/lib/ui.rs`, `src/lib/update.rs`: event loop, terminal lifecycle and DB writer task, rendering, input handling.
- `tests/`: integration, security, and regression tests plus `tests/support/feed_server.rs`.

## Rules and invariants

- **Cache opens stay lock-free**: `Store::open` must not require a write lock on an existing WAL cache. Only set `PRAGMA journal_mode = WAL` when not already WAL, and only run initial DDL when the `stories` table is missing.
- **Migrations live on the write path**: call `ensure_migrated()` from mutating methods (`ensure_feeds`, `allocate_refresh_gens`, `apply_feed_updates`), not from `Store::open`.
- **Default DB path**: `$STORYSHIP_DB`, then `$XDG_DATA_HOME/storyship/storyship.db`, then `$HOME/.local/share/storyship/storyship.db`.
- **Network safety**: `fetcher::build_client` disables automatic redirects (`Policy::none()`) and built-in proxy env handling (`.no_proxy()`), and attaches `SafeResolver` to block private/internal IPs (loopback only when `allow_loopback` is true). Redirects are re-validated with `validate_redirect_url`. `blocking_proxy_var` refuses `HTTP_PROXY`/`HTTPS_PROXY`/`ALL_PROXY` (upper or lowercase) unless the host matches `NO_PROXY`/`no_proxy`.
- **Sanitization**: pass untrusted feed text and URLs through `sanitize::sanitize_text` / `sanitize::sanitize_url`.
- **Shutdown bound**: keep `runtime.shutdown_timeout(Duration::from_millis(250))` in `src/bin/main.rs` so exit does not hang on blocking DNS lookups.
- **Test isolation**: always run tests with temporary `HOME`, `XDG_DATA_HOME`, and `XDG_CONFIG_HOME`; `AppConfig::new(None)` creates a default config via `confy` when `--config` is omitted (as in `tests/main_integration_test.rs`).
- **Docs lint**: `src/lib/mod.rs` enforces `#![deny(missing_docs)]` for public library items.
