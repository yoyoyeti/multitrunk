# Changelog

## Unreleased

## 0.1.1 — 2026-08-31

- fix: clippy `needless_lifetimes` on `ancestry::nearest` (Rust 1.98).
- chore: rustfmt cleanups for CI.

## 0.1.0 — Open-source release

- Publish to crates.io as the `multitrunk` crate (binary: `mt`).
- feat: per-repo `ancestry` in task `.mt.toml` (nearest entry drives status/push).
- feat: `mt diff --against` / `--dirty` / `--targets`.
- feat: hook subprocesses inherit the rendered `[env]` block.
- fix: `[links]` file targets are created as files, not directories.
- fix: `mt doctor` reports invalid config distinctly from missing config.
- fix: `mt status <bad-task-name>` errors with "no such task".
