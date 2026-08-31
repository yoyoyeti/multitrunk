# mt (multitrunk)

`mt` coordinates multi-repo git worktrees as **tasks**: a named group of
per-repo worktrees under `trees/<task>/`, all on the same branch name, managed
from one workspace root. Canonical clones live at `<root>/<repo>/`; `mt new`
creates the grouped task directory and uses [Worktrunk](https://worktrunk.dev)
(`wt`) to fork worktrees for each configured repository.

## Prerequisites

- Rust toolchain (to build/install `mt`)
- `git`
- [Worktrunk](https://worktrunk.dev) — the `wt` CLI on your `PATH`

## Install

```bash
cargo install multitrunk
```

Requires [Worktrunk](https://worktrunk.dev) (`wt`) on your `PATH`.

From a checkout:

```bash
git clone https://github.com/yoyoyeti/multitrunk && cd multitrunk && cargo install --path .
```

Or install a specific revision from GitHub:

```bash
cargo install --git https://github.com/yoyoyeti/multitrunk
```

## Updating

```bash
cargo install multitrunk --force
```

Pin a release with `cargo install multitrunk --version X.Y.Z`. Maintainers:
see [`RELEASING.md`](RELEASING.md).

## Shell completions

Static completions plus task-name completion for zsh:

```bash
source completions/mt.zsh
```

Or generate for any supported shell:

```bash
mt completion bash
mt completion zsh
mt completion fish
```

## Quickstart

1. Copy a starter config to your workspace root and edit the repository names:

   ```bash
   cp examples/generic/multitrunk.toml multitrunk.toml
   ```

2. Validate the workspace:

   ```bash
   mt doctor
   ```

3. Create a task, inspect status, and list tasks:

   ```bash
   mt new my-feature
   mt status
   mt ls
   mt diff          # nearest live ancestor; see mt diff --help
   mt diff --stat --against main
   mt diff --targets --json
   ```

## Configuration

Full reference: [`docs/config.md`](docs/config.md)

## Task manifest and `mt diff`

Each task stores per-repo fork ancestry in `trees/<task>/.mt.toml` (not
`multitrunk.toml`). Writers emit `ancestry = ["main", …, nearest-parent]`.
`mt status` / `mt push` compare against the **nearest** entry (last element);
`mt diff` can pick any **live** ancestor.

| Flag | Meaning |
|---|---|
| `--against <ref>` | Diff vs that ancestry label (`nearest` or omit ⇒ nearest live ancestor) |
| `--dirty omit\|include` | `omit` ⇒ commits only; `include` ⇒ always fold in the working tree |
| `--targets` | With `--json`, list live ancestor labels (nearest-first) instead of diffing |
| `--stat`, `--committed`, `--json` | `--json` adds `ancestry`, `ancestry_live`, `against`, `merge_base` |

Missing ancestor refs (for example a deleted parent task branch) are filtered
from the live list — `mt diff` keeps working when another node such as `main`
still resolves.

## Companion: Herdr plugin

Optional UI for browsing and managing multitrunk tasks:

https://github.com/yoyoyeti/multitrunk-herdr-plugin

## Repository

https://github.com/yoyoyeti/multitrunk

## Performance / benchmarking

Set `MT_BENCH=1` on commands that emit `--events` progress (e.g. `mt new`,
`mt attach`, `mt rm`) to record phase timings as newline-delimited JSON under
the current directory (or `MT_BENCH_DIR`). Each line includes `phase`, `t_ms`
(elapsed from process start), `t_epoch_ms` (wall-clock millis at the mark),
and `run_id`. When invoked from the Herdr plugin with bench enabled, `mt`
inherits `MULTITRUNK_BENCH_RUN_ID` so its records share the plugin action and
popup `run_id`; otherwise each process generates its own `<pid>-<timestamp>`
id.

```bash
MT_BENCH=1 mt new my-feature --events
MT_BENCH_RUN_ID=shared-run MT_BENCH=1 mt attach my-feature --events
```

Unset or `0`/`false` disables recording entirely.

## License

MIT
