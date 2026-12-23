# Contributing to Syncverse

Thank you for your interest in contributing to **Syncverse**!

## Architectural Invariants

Before opening a pull request, please review [`AGENTS.md`](AGENTS.md). Syncverse maintains strict architectural boundaries:

- **No monolithic external player wrappers**: Do not add dependencies on `mpv`, `libmpv`, `vlc`, `libvlc`, or subprocess/IPC wrappers around external media players.
- **No external database or search engines**: Do not add `sqlite`, `rusqlite`, `sqlx`, `sled`, `rocksdb`, `heed`, `tantivy`, `meilisearch`, or `diesel`. Chat persistence and search use the in-tree `syncplay_chat.bin` binary log and inverted index.
- **Zero compiler warnings**: All crates must compile cleanly with `#![deny(warnings)]`.
- **Unsafe code policy**: Keep code safe wherever possible; every `unsafe` block requires a `// SAFETY:` comment proving soundness.

## Local Verification

Run the following checks before submitting a pull request:

```bash
# 1. Dependency blacklist audit (ensures no banned players or database engines)
./scripts/audit_dependencies.sh

# 2. Strict Clippy linter check
cargo clippy --workspace --all-targets -- -D warnings

# 3. Full workspace test suite
cargo test --workspace -- --nocapture
```

You can also run the empirical invariant checks and intent harness:

```bash
python3 tests/empirical_challenge/test_demux_codecs_clock.py
python3 tests/empirical_challenge/test_sync_engine.py
python3 tests/empirical_challenge/test_smart_chat.py
python3 tests/empirical_challenge/test_ui_renderer.py
python3 scripts/intent_harness.py
```

## Pull Request Guidelines

- Keep changes focused and scoped to a single feature or fix.
- Add unit or integration tests for new behavior, ensuring multi-threaded tests are deterministic and avoid tight wall-clock assertions.
- Update documentation and `CHANGELOG.md` under `[Unreleased]` for user-visible changes.
