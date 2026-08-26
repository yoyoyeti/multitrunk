# Contributing

## Prerequisites

`cargo test` / `make test` exercise integration paths that shell out to real
`git` and **Worktrunk** (`wt`). Install [Worktrunk](https://worktrunk.dev) and
ensure `wt` is on your `PATH` before running the test suite.

## Checks before opening a PR

```bash
cargo fmt --all -- --check
cargo clippy --all-targets -- -D warnings
cargo test
```

Or `make fmt-check clippy test`.

## Adding or editing `examples/**/multitrunk.toml`

Many developers' personal global gitignore (`core.excludesfile`) blanket-ignores
`multitrunk.toml` by filename, since it's normally a per-workspace file you
don't commit. That pattern also matches the *tracked* fixtures under
`examples/`. If `git status`/`git add` silently doesn't pick up a new or
edited `examples/**/multitrunk.toml`, check `git check-ignore -v <path>` and
use `git add -f` if it's your global ignore catching it — the file itself is
fine to commit.
