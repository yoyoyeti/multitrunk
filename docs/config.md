# `multitrunk.toml` reference

`mt` reads a workspace-level `multitrunk.toml` to learn which git repositories
belong to the workspace, where task trees live, and how to wire environment
variables, symlinks, hooks, and PR URLs. Copy one of the starter examples to your
workspace root and edit the repo names:

- [`examples/generic/`](../examples/generic/multitrunk.toml) — small fictional
  three-repo layout (`api`, `web`, `worker`)

## Discovery

From your current working directory, `mt` walks up the directory tree looking
for `multitrunk.toml`. The directory that contains the file is the **workspace
root**. All paths below are relative to that root unless noted.

Canonical clones live at `<root>/<repo-name>/`. Each **task** gets a grouped
directory at `<root>/<trees-dir>/<task>/` with one worktree per repo.

## Top-level keys

### `trees-dir` (optional)

Directory under the workspace root where task trees are created. Defaults to
`"trees"`.

```toml
trees-dir = "trees"
```

### `base` (optional)

When set, every repo in a new task forks from this branch instead of each
repo's own `origin/HEAD` default. Omit it when repos use different default
branches (for example `main` vs `master`). You can also pass `--base` on
`mt new` / `mt attach` for a one-off override.

```toml
base = "main"
```

### `warm-worktrees` (optional)

When `true`, `mt new` runs `wt step copy-ignored --require-include` per repo to
copy only files a repo's `.worktreeinclude` allowlists into the fresh worktree
(small per-tree files like `.env`). Heavy build caches should be shared via
`[env]` and `[links]`, not copied. Defaults to `false`.

```toml
warm-worktrees = true
```

## `[[repositories]]`

Lists the git repositories in the workspace catalog. At least one entry is
required; names must be unique and non-empty.

| Field | Required | Default | Description |
|---|---|---|---|
| `name` | yes | — | Directory name under the workspace root for the canonical clone |
| `default` | no | `true` | When `false`, the repo is in the catalog but not included in a new task unless you name it explicitly |

```toml
[[repositories]]
name = "api"

[[repositories]]
name = "worker"
default = false
```

### `[[repositories.hooks]]`

Hooks attached to a single repository. They always run with `per-repo` scope
(each command runs once per task worktree for that repo). Do not set `scope`
here — it is only valid on top-level `[[hooks]]`.

Supported fields:

| Field | Required | Default | Description |
|---|---|---|---|
| `on` | yes | — | Event name (today: `post-create`) |
| `command` | yes | — | argv list; supports hook template variables |
| `name` | no | first argv | Display name in progress output |
| `blocking` | no | `false` | When `true`, runs before `mt new` returns; when `false`, runs in a detached deferred worker |

```toml
[[repositories]]
name = "web"

[[repositories.hooks]]
on = "post-create"
name = "build-tools"
blocking = false
command = [
  "git", "-C", "{{ worktree }}",
  "submodule", "update", "--init", "--", "build-tools",
]
```

## Top-level `[[hooks]]`

Workspace-wide hooks. Unlike nested `[[repositories.hooks]]`, these require an
explicit `scope`.

| Field | Required | Default | Description |
|---|---|---|---|
| `on` | yes | — | Event name (today: `post-create`) |
| `scope` | yes | — | Where the hook runs (see below) |
| `command` | yes | — | argv list; supports hook template variables |
| `name` | no | first argv | Display name in progress output |
| `blocking` | no | `false` | When `true`, runs before `mt new` returns |

### Hook scopes

| Scope | Runs in | Use for |
|---|---|---|
| `once` | The task directory once | One-shot setup for the whole task |
| `task-dir` | The task directory once | Same directories as `once` |
| `per-repo` | Each task worktree, once per repo in the task | Per-repo commands (prefer `[[repositories.hooks]]` when the hook belongs to one repo) |
| `workspace` | Workspace root, task dir, each task worktree, and each canonical catalog clone | Cross-cutting setup that touches multiple directories (for example shared editor settings) |

```toml
[[hooks]]
on = "post-create"
name = "bootstrap"
blocking = true
scope = "per-repo"
command = ["npm", "ci"]
```

### Blocking vs deferred hooks

On `mt new`, `post-create` hooks with `blocking = true` run before the command
returns. Non-blocking `post-create` hooks run in a detached background worker
after `mt new` succeeds. Pass `--wait-hooks` to treat all hooks as blocking.

Hook failures are reported but do not fail `mt new` — they are best-effort.

## `[env]`

Key/value map of environment variables for build tooling in each task tree.
Values support template variables (see below). `mt new`/`mt attach` print
these as `export KEY=value` lines after the task is created — they are not
injected into your interactive shell automatically; source the printed lines
yourself (e.g. `eval "$(mt new foo | grep ^export)"`) or set them from your
own shell config. Hook subprocesses do inherit the rendered `[env]` block
(see [Hook commands](#hook-commands)).

```toml
[env]
TASK_BUILD_ROOT = "{{ task_dir }}/build_out"
CARGO_TARGET_DIR = "{{ task_dir }}/cargo-target"
```

## `[links]`

Symlinks to create in each task tree. Keys are paths relative to the task
directory; values are target path templates (usually under `{{ root }}/.cache/`
for shared caches). Missing targets are created.

A target whose last segment has an extension (`compile_commands.json`) is
created as an empty **file**; anything else becomes a **directory**. An existing
target is never truncated.

```toml
[links]
"build_out/downloads" = "{{ root }}/.cache/web-downloads"
```

## `[push]`

### `pr-url` (optional)

Template for a pull-request URL printed (or emitted in JSON) after `mt push`.
Placeholders:

| Placeholder | Value |
|---|---|
| `{slug}` | `owner/repo` parsed from the worktree's `origin` remote URL |
| `{source}` | The branch that was pushed |
| `{dest}` | The repo's nearest ancestry entry from the task manifest (fork parent for push/PR links) |

```toml
[push]
pr-url = "https://github.com/{slug}/compare/{dest}...{source}?expand=1"
```

When `pr-url` is unset or the remote URL cannot be parsed, `mt push` still
pushes but omits the PR link.

## Task manifest (`.mt.toml`)

Each task directory `trees/<task>/` carries a `.mt.toml` manifest written by
`mt new` / `mt attach`. It records which repos belong to the task and their
fork ancestry — not the workspace `multitrunk.toml` keys above.

### Per-repo `ancestry`

Writers emit a root-to-nearest chain per repo (the task branch itself is never
stored):

```toml
[[repos]]
name = "api"
ancestry = ["main", "web-integration-tests"]
```

- **Nearest** (last entry) is the fork parent: `mt status` / `mt push` /
  ahead-behind use it.
- **Root** (first entry) is usually the repo default branch (`main` / `master`).
- Nested tasks append the parent task branch onto the parent's stored ancestry.
- Missing refs in the chain are omitted from live lists; `mt diff` filters them
  instead of hard-failing when another ancestor still resolves.

### `mt diff` flags

```text
mt diff [<task>] [--against <ref>|nearest] [--dirty omit|include]
         [--repo <r>] [--stat] [--committed] [--json] [--targets] [-- <git-diff-args>...]
```

| Flag | Meaning |
|---|---|
| `--against` | Ancestry label to compare against; omit or `nearest` ⇒ nearest **live** ancestor |
| `--dirty omit` | Committed range only (same intent as `--committed`) |
| `--dirty include` | Always include working-tree changes |
| `--targets` | With `--json`, emit live ancestor labels (nearest-first union across repos) instead of patch text |
| `--json` | Structured output: `ancestry`, `ancestry_live`, `against`, `merge_base` |

## Template variables

### `[env]` and `[links]`

| Variable | Expands to |
|---|---|
| `{{ task }}` | Task name |
| `{{ task_dir }}` | Absolute path to `<root>/<trees-dir>/<task>/` |
| `{{ root }}` | Absolute path to the workspace root |

Unknown variables are left verbatim in the output.

### Hook commands

Hooks support the env/links variables above, plus:

| Variable | Expands to |
|---|---|
| `{{ dir }}` | Absolute path of the directory this hook invocation is running for |
| `{{ repo }}` | Repo name (`per-repo` scope only; empty otherwise) |
| `{{ worktree }}` | Absolute path to the repo's task worktree (`per-repo` scope only; empty otherwise) |
| `{{ memory_store }}` | Claude Code auto-memory path derived from the workspace root (`~/.claude/projects/<slug>/memory`) |

Hook subprocesses also receive each variable as an environment variable with an
`MT_` prefix and uppercase name (for example `MT_TASK`, `MT_ROOT`).

They additionally inherit the rendered `[env]` block, so a hook that shells out
to a build tool resolves the same paths the caller does — a `cargo` hook sees
the per-tree `CARGO_TARGET_DIR` rather than writing a second target dir outside
the task dir. `[env]` is applied first, so it can never shadow an `MT_*` key.
