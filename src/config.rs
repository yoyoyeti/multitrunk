use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

#[derive(Debug, Deserialize, PartialEq)]
pub struct Hook {
    pub on: String,
    pub scope: HookScope,
    pub command: Vec<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub blocking: bool,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct PushCfg {
    #[serde(rename = "pr-url")]
    pub pr_url: Option<String>,
}

#[derive(Debug, Deserialize, PartialEq, Clone)]
#[serde(deny_unknown_fields)]
pub struct RepoHook {
    pub on: String,
    pub command: Vec<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub blocking: bool,
}

impl RepoHook {
    pub fn to_hook(&self) -> Hook {
        Hook {
            on: self.on.clone(),
            scope: HookScope::PerRepo,
            command: self.command.clone(),
            name: self.name.clone(),
            blocking: self.blocking,
        }
    }
}

#[derive(Debug, Deserialize, PartialEq, Clone, Copy)]
#[serde(rename_all = "kebab-case")]
pub enum HookScope {
    Once,
    TaskDir,
    PerRepo,
    Workspace,
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Deserialize, PartialEq, Clone)]
pub struct Repository {
    pub name: String,
    #[serde(default = "default_true")]
    pub default: bool,
    #[serde(default)]
    pub hooks: Vec<RepoHook>,
}

#[derive(Debug, Deserialize, PartialEq)]
pub struct Config {
    #[serde(rename = "trees-dir", default = "default_trees_dir")]
    pub trees_dir: String,
    pub repositories: Vec<Repository>,
    /// Explicit base branch for ALL repos. When unset (the common case), each
    /// repo's own default branch is auto-detected — this handles repos with
    /// differing defaults (e.g. api=main, web=master) without configuration.
    #[serde(default)]
    pub base: Option<String>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    /// Symlinks to create in each task's tree: path-relative-to-task-dir →
    /// target path template (supports `{{ root }}`/`{{ task_dir }}`/`{{ task }}`).
    /// Targets are DIRECTORIES (shared caches) — created if absent. Used to share
    /// heavy caches across trees (e.g. web's downloads/).
    #[serde(default)]
    pub links: BTreeMap<String, String>,
    #[serde(default)]
    pub hooks: Vec<Hook>,
    /// When true, `mt new` runs `wt step copy-ignored --require-include` per repo
    /// to copy only files a repo's `.worktreeinclude` allowlists into the fresh
    /// worktree (small per-tree files like `.env`; NOT giant build caches —
    /// those are shared via `[env]`/`[links]`). Off by default.
    #[serde(rename = "warm-worktrees", default)]
    pub warm_worktrees: bool,
    #[serde(default)]
    pub push: Option<PushCfg>,
}

fn default_trees_dir() -> String {
    "trees".to_string()
}

impl Config {
    pub fn parse(s: &str) -> Result<Config> {
        let value: toml::Value = toml::from_str(s).context("parsing multitrunk.toml")?;
        if value.get("editable").is_some() {
            bail!(
                "multitrunk.toml: `editable` was removed; use [[repositories]] \
                 (see docs/config.md — https://github.com/yoyoyeti/multitrunk/src/main/docs/config.md)"
            );
        }
        if let Some(hooks) = value.get("hooks").and_then(|h| h.as_array()) {
            for hook in hooks {
                if hook
                    .get("scope")
                    .and_then(|s| s.as_str())
                    .is_some_and(|s| s == "settings-dirs")
                {
                    bail!("multitrunk.toml: hook scope `settings-dirs` was renamed to `workspace`");
                }
            }
        }
        let c: Config = value
            .try_into()
            .map_err(|e| anyhow::anyhow!("parsing multitrunk.toml: {e}"))?;
        if c.repositories.is_empty() {
            bail!("multitrunk.toml: [[repositories]] must list at least one repo");
        }
        let mut seen = BTreeSet::new();
        for r in &c.repositories {
            if r.name.is_empty() {
                bail!("multitrunk.toml: repository name must be non-empty");
            }
            if !seen.insert(r.name.as_str()) {
                bail!("multitrunk.toml: duplicate repository name `{}`", r.name);
            }
        }
        Ok(c)
    }

    pub fn catalog(&self) -> Vec<&str> {
        self.repositories.iter().map(|r| r.name.as_str()).collect()
    }

    pub fn defaults(&self) -> Vec<&str> {
        self.repositories
            .iter()
            .filter(|r| r.default)
            .map(|r| r.name.as_str())
            .collect()
    }
}

/// Walk up from `start` looking for `multitrunk.toml`, without reading or
/// parsing it. Returns the directory containing it (the workspace root).
/// Split out from `find_config` so callers (namely `mt doctor`) can tell
/// "no file anywhere up the tree" apart from "found a file but it's invalid"
/// — both are `Err` from `find_config` alone.
pub fn find_config_root(start: &Path) -> Option<PathBuf> {
    let mut dir = start;
    loop {
        if dir.join("multitrunk.toml").is_file() {
            return Some(dir.to_path_buf());
        }
        dir = dir.parent()?;
    }
}

pub fn find_config(start: &Path) -> Result<(PathBuf, Config)> {
    let dir = find_config_root(start).ok_or_else(|| {
        anyhow::anyhow!(
            "no multitrunk.toml found from {}\n\
             hint: copy examples/generic/multitrunk.toml into your workspace root \
             (https://github.com/yoyoyeti/multitrunk/src/main/examples/generic/multitrunk.toml), \
             then run `mt doctor`",
            start.display()
        )
    })?;
    let candidate = dir.join("multitrunk.toml");
    let text = std::fs::read_to_string(&candidate)
        .with_context(|| format!("reading {}", candidate.display()))?;
    let cfg = Config::parse(&text)?;
    Ok((dir, cfg))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"
trees-dir = "trees"
base      = "main"

[[repositories]]
name = "api"

[[repositories]]
name = "web"

[[repositories]]
name = "worker"
default = false

[env]
TASK_BUILD_ROOT = "{{ task_dir }}/build_out"

[push]
pr-url = "https://example.org/{slug}/pull-requests/new?source={source}&dest={dest}"
"#;

    #[test]
    fn parses_full_config() {
        let c = Config::parse(SAMPLE).unwrap();
        assert_eq!(c.trees_dir, "trees");
        assert_eq!(c.catalog(), vec!["api", "web", "worker"]);
        assert_eq!(c.defaults(), vec!["api", "web"]);
        assert_eq!(c.base.as_deref(), Some("main"));
        assert_eq!(
            c.env.get("TASK_BUILD_ROOT").unwrap(),
            "{{ task_dir }}/build_out"
        );
        assert_eq!(
            c.push.as_ref().and_then(|push| push.pr_url.as_deref()),
            Some("https://example.org/{slug}/pull-requests/new?source={source}&dest={dest}")
        );
    }

    #[test]
    fn parses_repositories_default_omitted_is_true() {
        let c = Config::parse(
            r#"
[[repositories]]
name = "api"
[[repositories]]
name = "worker"
default = false
"#,
        )
        .unwrap();
        assert_eq!(c.catalog(), vec!["api", "worker"]);
        assert_eq!(c.defaults(), vec!["api"]);
    }

    #[test]
    fn rejects_editable_key_with_hint() {
        let err = Config::parse(r#"editable = ["api"]"#)
            .unwrap_err()
            .to_string();
        assert!(err.contains("editable"), "{err}");
        assert!(err.contains("repositories"), "{err}");
        assert!(err.contains("docs/config.md"), "{err}");
        assert!(err.contains("github.com/yoyoyeti/multitrunk"), "{err}");
    }

    #[test]
    fn rejects_duplicate_repository_names() {
        let err = Config::parse(
            r#"
[[repositories]]
name = "a"
[[repositories]]
name = "a"
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("duplicate"), "{err}");
    }

    #[test]
    fn rejects_empty_repositories() {
        assert!(Config::parse("trees-dir = \"trees\"\n").is_err());
    }

    #[test]
    fn applies_defaults() {
        let c = Config::parse(
            r#"
[[repositories]]
name = "only"
"#,
        )
        .unwrap();
        assert_eq!(c.trees_dir, "trees");
        assert!(c.base.is_none(), "base unset ⇒ per-repo auto-detect");
        assert!(c.env.is_empty());
        assert!(!c.warm_worktrees, "warm-worktrees defaults off");
        assert!(c.links.is_empty());
        assert!(c.hooks.is_empty());
        assert!(c.push.is_none());
        assert!(c.repositories[0].default);
    }

    #[test]
    fn parses_hooks() {
        let c = Config::parse(
            r#"
[[repositories]]
name = "a"
[[hooks]]
on="post-create"
scope="workspace"
command=["mt","json-set","x"]
"#,
        )
        .unwrap();
        assert_eq!(c.hooks.len(), 1);
        assert_eq!(c.hooks[0].on, "post-create");
        assert_eq!(c.hooks[0].scope, HookScope::Workspace);
    }

    #[test]
    fn parses_nested_repository_hooks() {
        let c = Config::parse(
            r#"
[[repositories]]
name = "web"
[[repositories.hooks]]
on = "post-create"
name = "build-tools"
blocking = false
command = ["git", "submodule", "update"]
"#,
        )
        .unwrap();
        assert_eq!(c.repositories[0].hooks.len(), 1);
        assert_eq!(
            c.repositories[0].hooks[0].name.as_deref(),
            Some("build-tools")
        );
        assert!(!c.repositories[0].hooks[0].blocking);
        let h = c.repositories[0].hooks[0].to_hook();
        assert_eq!(h.scope, HookScope::PerRepo);
    }

    #[test]
    fn rejects_scope_on_nested_repository_hook() {
        let err = Config::parse(
            r#"
[[repositories]]
name = "web"
[[repositories.hooks]]
on = "post-create"
scope = "per-repo"
command = ["true"]
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("scope") || err.contains("unknown"), "{err}");
    }

    #[test]
    fn rejects_settings_dirs_scope_with_workspace_hint() {
        let err = Config::parse(
            r#"
[[repositories]]
name = "a"
[[hooks]]
on = "post-create"
scope = "settings-dirs"
command = ["true"]
"#,
        )
        .unwrap_err()
        .to_string();
        assert!(err.contains("settings-dirs"), "{err}");
        assert!(err.contains("workspace"), "{err}");
    }

    #[test]
    fn parses_workspace_scope() {
        let c = Config::parse(
            r#"
[[repositories]]
name = "a"
[[hooks]]
on = "post-create"
scope = "workspace"
command = ["mt", "json-set", "x"]
"#,
        )
        .unwrap();
        assert_eq!(c.hooks[0].scope, HookScope::Workspace);
    }

    #[test]
    fn warm_worktrees_opt_in() {
        let c = Config::parse(
            r#"
warm-worktrees = true
[[repositories]]
name = "only"
"#,
        )
        .unwrap();
        assert!(c.warm_worktrees);
    }

    #[test]
    fn hook_blocking_and_name_defaults() {
        let c = Config::parse(
            r#"
[[repositories]]
name = "a"
[[hooks]]
on="post-create"
scope="once"
command=["true"]
"#,
        )
        .unwrap();
        assert_eq!(c.hooks[0].name, None);
        assert!(!c.hooks[0].blocking);
    }

    #[test]
    fn missing_config_hints_examples_and_doctor() {
        let tmp = tempfile::tempdir().unwrap();
        let err = find_config(tmp.path()).unwrap_err().to_string();
        assert!(err.contains("examples/generic"), "{err}");
        assert!(err.contains("github.com/yoyoyeti/multitrunk"), "{err}");
        assert!(err.contains("mt doctor"), "{err}");
    }

    #[test]
    fn hook_blocking_and_name_parse() {
        let c = Config::parse(
            r#"
[[repositories]]
name = "a"
[[hooks]]
on="post-create"
name="build-tools"
blocking=true
scope="per-repo"
command=["echo"]
"#,
        )
        .unwrap();
        assert_eq!(c.hooks[0].name.as_deref(), Some("build-tools"));
        assert!(c.hooks[0].blocking);
    }
}
