use std::collections::BTreeMap;
use std::env;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::config::{find_config, Config};
use crate::template;
use crate::wt;

pub mod attach;
pub mod cd;
pub mod diff;
pub mod doctor;
pub mod ls;
pub mod new;
pub mod push;
pub mod rm;
pub mod rm_check;
pub mod status;

pub struct Ctx {
    pub root: PathBuf,
    pub cfg: Config,
}

impl Ctx {
    pub fn load() -> Result<Ctx> {
        let cwd = env::current_dir()?;
        let (root, cfg) = find_config(&cwd)?;
        Ok(Ctx { root, cfg })
    }

    pub fn trees_dir(&self) -> PathBuf {
        self.root.join(&self.cfg.trees_dir)
    }

    pub fn task_dir(&self, task: &str) -> PathBuf {
        self.trees_dir().join(task)
    }

    pub fn repo_worktree(&self, task: &str, repo: &str) -> PathBuf {
        self.task_dir(task).join(repo)
    }

    pub fn canonical_repo(&self, repo: &str) -> PathBuf {
        self.root.join(repo)
    }

    /// Accept a repo name if it is in `[[repositories]]` or is an ad-hoc git
    /// repository (canonical clone) at `<root>/<name>`.
    pub fn resolve_repo_name(&self, name: &str) -> Result<()> {
        if self.cfg.repositories.iter().any(|r| r.name == name) {
            return Ok(());
        }
        let path = self.canonical_repo(name);
        if wt::is_git_worktree(&path) {
            return Ok(());
        }
        bail!(
            "repo `{name}` is not in multitrunk.toml [[repositories]] and \
             {} is not a git repository",
            path.display()
        );
    }

    /// The workspace's default Claude auto-memory store, derived from the root
    /// path (slug = root with '/' → '-'), matching Claude Code's per-project
    /// store convention. Exposed to hooks as `{{ memory_store }}`.
    pub fn memory_store(&self) -> String {
        let slug = self.root.to_string_lossy().replace('/', "-");
        format!("~/.claude/projects/{slug}/memory")
    }

    pub fn rendered_env(&self, task: &str) -> BTreeMap<String, String> {
        let dir = self.task_dir(task);
        self.cfg
            .env
            .iter()
            .map(|(k, v)| (k.clone(), template::render(v, task, &dir, &self.root)))
            .collect()
    }

    /// Resolved symlinks to create in a task's tree: (link_path, target_path).
    /// `[links]` maps a path relative to the task dir → a target path template
    /// (usually a `{{ root }}`-based shared cache). Used to share heavy caches
    /// (e.g. web's downloads/) across trees without copying.
    pub fn rendered_links(&self, task: &str) -> Vec<(PathBuf, PathBuf)> {
        let dir = self.task_dir(task);
        self.cfg
            .links
            .iter()
            .map(|(rel, target_tmpl)| {
                let link = dir.join(rel);
                let target = PathBuf::from(template::render(target_tmpl, task, &dir, &self.root));
                (link, target)
            })
            .collect()
    }

    /// The task whose grouped dir contains `cwd`, if any. Returns the path
    /// segment immediately under `<root>/<trees-dir>/`.
    pub fn current_task_at(&self, cwd: &Path) -> Option<String> {
        task_for_path(&self.trees_dir(), cwd)
    }

    /// Resolve the task a command should act on: the explicit arg if given,
    /// else the task inferred from the current directory. Errors if neither.
    pub fn resolve_task(&self, explicit: Option<&str>) -> Result<String> {
        if let Some(t) = explicit {
            return Ok(t.to_string());
        }
        let cwd = env::current_dir()?;
        match self.current_task_at(&cwd) {
            Some(t) => Ok(t),
            None => bail!(
                "no task given and not inside a task tree (run from {}/<task>/ or pass the task name)",
                self.trees_dir().display()
            ),
        }
    }

    /// Names of all tasks with a manifest under the trees dir (for completion/ls).
    pub fn task_names(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Ok(entries) = std::fs::read_dir(self.trees_dir()) {
            for e in entries.flatten() {
                if e.path().join(".mt.toml").is_file() {
                    if let Some(name) = e.file_name().to_str() {
                        out.push(name.to_string());
                    }
                }
            }
        }
        out.sort();
        out
    }
}

/// Idempotent: an existing `link` already pointing at `target` (compared
/// canonically, to tolerate /var vs /private/var and other symlinked path
/// segments) is a no-op; one pointing elsewhere is an error the caller logs.
///
/// A target with an extension is created as an empty file, not a directory.
/// Blindly `create_dir_all`-ing every target turned a `compile_commands.json`
/// link into a *directory* of that name, which clangd silently ignored.
pub fn create_symlink(link: &Path, target: &Path) -> Result<()> {
    if target.extension().is_some() {
        if let Some(parent) = target.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating shared target dir {}", parent.display()))?;
        }
        if !target.exists() {
            std::fs::File::create(target)
                .with_context(|| format!("creating shared target {}", target.display()))?;
        }
    } else {
        std::fs::create_dir_all(target)
            .with_context(|| format!("creating shared target {}", target.display()))?;
    }
    if let Some(parent) = link.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("creating {}", parent.display()))?;
    }
    match std::fs::read_link(link) {
        Ok(existing) if same_path(&existing, target) => return Ok(()),
        Ok(existing) => bail!(
            "{} already links to {} (not {})",
            link.display(),
            existing.display(),
            target.display()
        ),
        Err(_) if link.exists() => bail!("{} exists and is not a symlink", link.display()),
        Err(_) => {}
    }
    std::os::unix::fs::symlink(target, link)
        .with_context(|| format!("linking {} → {}", link.display(), target.display()))
}

/// True if both paths resolve to the same location. Falls back to a raw compare
/// when either can't be canonicalized (e.g. not yet created).
fn same_path(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

/// Pure helper: given the trees dir and a cwd, return the task segment if cwd
/// is `<trees_dir>/<task>` or any descendant of it. None otherwise.
fn task_for_path(trees_dir: &Path, cwd: &Path) -> Option<String> {
    let trees_dir = std::fs::canonicalize(trees_dir).unwrap_or_else(|_| trees_dir.to_path_buf());
    let cwd = std::fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
    let rel = cwd.strip_prefix(&trees_dir).ok()?;
    let first = rel.components().next()?;
    match first {
        std::path::Component::Normal(s) => s.to_str().map(|s| s.to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx() -> Ctx {
        let cfg = Config::parse(
            r#"[[repositories]]
name = "api"
[[repositories]]
name = "web"
[env]
TASK_BUILD_ROOT = "{{ task_dir }}/build_out""#,
        )
        .unwrap();
        Ctx {
            root: PathBuf::from("/w"),
            cfg,
        }
    }

    #[test]
    fn builds_paths() {
        let c = ctx();
        assert_eq!(c.trees_dir(), PathBuf::from("/w/trees"));
        assert_eq!(c.task_dir("foo"), PathBuf::from("/w/trees/foo"));
        assert_eq!(
            c.repo_worktree("foo", "api"),
            PathBuf::from("/w/trees/foo/api")
        );
        assert_eq!(c.canonical_repo("web"), PathBuf::from("/w/web"));
    }

    #[test]
    fn resolve_repo_name_accepts_catalog_and_adhoc_git_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        let cfg = Config::parse(
            r#"
[[repositories]]
name = "a"
"#,
        )
        .unwrap();
        let ctx = Ctx {
            root: root.to_path_buf(),
            cfg,
        };
        ctx.resolve_repo_name("a").unwrap();

        let adhoc = root.join("b");
        std::fs::create_dir_all(&adhoc).unwrap();
        std::process::Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(&adhoc)
            .status()
            .unwrap();
        ctx.resolve_repo_name("b").unwrap();

        let err = ctx.resolve_repo_name("missing").unwrap_err().to_string();
        assert!(err.contains("missing"), "{err}");
        assert!(err.contains("not a git repository"), "{err}");
    }

    #[test]
    fn memory_store_slugifies_root() {
        let c = ctx();
        assert_eq!(c.memory_store(), "~/.claude/projects/-w/memory");
    }

    #[test]
    fn renders_env() {
        let c = ctx();
        let env = c.rendered_env("foo");
        assert_eq!(
            env.get("TASK_BUILD_ROOT").unwrap(),
            "/w/trees/foo/build_out"
        );
    }

    #[test]
    fn task_for_path_at_task_root_and_descendants() {
        let trees = PathBuf::from("/w/trees");
        assert_eq!(
            task_for_path(&trees, Path::new("/w/trees/foo")),
            Some("foo".into())
        );
        assert_eq!(
            task_for_path(&trees, Path::new("/w/trees/foo/api/src")),
            Some("foo".into())
        );
    }

    #[test]
    fn task_for_path_outside_trees_is_none() {
        let trees = PathBuf::from("/w/trees");
        assert_eq!(task_for_path(&trees, Path::new("/w/api")), None);
        assert_eq!(task_for_path(&trees, Path::new("/w/trees")), None);
        assert_eq!(task_for_path(&trees, Path::new("/other")), None);
    }

    #[test]
    fn symlink_to_a_file_target_stays_a_file() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("cache/compile_commands.json");
        let link = tmp.path().join("web/compile_commands.json");

        create_symlink(&link, &target).unwrap();

        assert!(
            target.is_file(),
            "a target with an extension must be a file, not a directory"
        );
        assert!(std::fs::read_link(&link).is_ok(), "link must be a symlink");
        assert!(link.is_file(), "link must resolve to a file");
    }

    #[test]
    fn symlink_to_a_dir_target_stays_a_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("cache/web-downloads");
        let link = tmp.path().join("build_out/downloads");

        create_symlink(&link, &target).unwrap();

        assert!(target.is_dir());
        assert!(link.is_dir());
    }

    #[test]
    fn symlink_preserves_existing_file_target_contents() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("cache/compile_commands.json");
        std::fs::create_dir_all(target.parent().unwrap()).unwrap();
        std::fs::write(&target, "[{\"file\":\"a.cpp\"}]").unwrap();

        create_symlink(&tmp.path().join("web/compile_commands.json"), &target).unwrap();

        assert_eq!(
            std::fs::read_to_string(&target).unwrap(),
            "[{\"file\":\"a.cpp\"}]",
            "an existing target must never be truncated"
        );
    }

    #[test]
    fn symlink_is_idempotent_for_file_targets() {
        let tmp = tempfile::tempdir().unwrap();
        let target = tmp.path().join("cache/compile_commands.json");
        let link = tmp.path().join("web/compile_commands.json");

        create_symlink(&link, &target).unwrap();
        create_symlink(&link, &target).expect("second call must be a no-op");
    }
}
