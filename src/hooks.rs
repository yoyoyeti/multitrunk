use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::Context;

use crate::commands::Ctx;
use crate::config::{Config, Hook, HookScope, RepoHook};
use crate::template;

/// Identity of a running hook, carried by [`HookEvent`]. For `per-repo` scope
/// this is one identity per `(hook, repo)`; for `once`/`task-dir`/
/// `workspace` it is one aggregated identity per hook name (no
/// repo/dir — those scopes may touch several directories per hook).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HookIdentity {
    pub hook: String,
    pub blocking: bool,
    pub repo: Option<String>,
    pub dir: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookEvent {
    Start(HookIdentity),
    Done(HookIdentity),
    Failed(HookIdentity, String),
}

/// User-facing label for a hook: explicit `name`, else first command argv, else `"hook"`.
pub fn hook_display_name(hook: &Hook) -> &str {
    hook.name
        .as_deref()
        .unwrap_or_else(|| hook.command.first().map(|s| s.as_str()).unwrap_or("hook"))
}

/// Partition `post-create` hooks into blocking (run before `mt new` returns) and deferred.
pub fn partition_hooks(hooks: &[Hook], wait_hooks: bool) -> (Vec<&Hook>, Vec<&Hook>) {
    let post_create: Vec<&Hook> = hooks.iter().filter(|h| h.on == "post-create").collect();
    if wait_hooks {
        return (post_create, Vec::new());
    }
    let mut blocking = Vec::new();
    let mut deferred = Vec::new();
    for hook in post_create {
        if hook.blocking {
            blocking.push(hook);
        } else {
            deferred.push(hook);
        }
    }
    (blocking, deferred)
}

/// Run `hooks` to completion, reporting progress via `on_event`. Best-effort:
/// a failing hook is diagnosed and reported as [`HookEvent::Failed`] but never
/// aborts the run.
///
/// Each hook subprocess inherits the rendered `[env]` block as well as the
/// `MT_*` vars, so a hook that shells out to a build tool resolves the same
/// paths the caller does.
///
/// Identity/aggregation rules (mirrors the `--events` design):
/// - `scope = per-repo`: one `Start`/`Done`/`Failed` per repo directory.
/// - `once` / `task-dir` / `workspace`: one aggregated `Start` before the
///   first directory, one `Done` after all directories succeed, or `Failed`
///   on the first directory that fails — remaining directories still run
///   best-effort.
pub fn run_hooks_blocking(
    ctx: &Ctx,
    task: &str,
    repos: &[String],
    hooks: &[&Hook],
    json: bool,
    diagnostics: &mut dyn Write,
    mut on_event: impl FnMut(HookEvent),
) {
    let env = ctx.rendered_env(task);
    for hook in hooks {
        let display_name = hook_display_name(hook).to_string();
        let dirs = scope_dirs(ctx, task, repos, hook.scope);
        match hook.scope {
            HookScope::PerRepo => {
                for dir in dirs {
                    let (repo, worktree) = repo_context(ctx, task, repos, &dir, hook.scope);
                    let identity = HookIdentity {
                        hook: display_name.clone(),
                        blocking: hook.blocking,
                        repo: repo.clone(),
                        dir: Some(dir.to_string_lossy().into_owned()),
                    };
                    on_event(HookEvent::Start(identity.clone()));
                    let vars = hook_vars(ctx, task, &dir, repo.as_deref(), worktree.as_deref());
                    match run_one(&hook.command, &vars, &env, json, diagnostics) {
                        Ok(()) => on_event(HookEvent::Done(identity)),
                        Err(e) => {
                            let _ = writeln!(
                                diagnostics,
                                "(hook `{}` for {} skipped: {e})",
                                hook.command.join(" "),
                                dir.display()
                            );
                            on_event(HookEvent::Failed(identity, e.to_string()));
                        }
                    }
                }
            }
            HookScope::Once | HookScope::TaskDir | HookScope::Workspace => {
                let identity = HookIdentity {
                    hook: display_name.clone(),
                    blocking: hook.blocking,
                    repo: None,
                    dir: None,
                };
                on_event(HookEvent::Start(identity.clone()));
                let mut first_error: Option<String> = None;
                for dir in dirs {
                    let vars = hook_vars(ctx, task, &dir, None, None);
                    if let Err(e) = run_one(&hook.command, &vars, &env, json, diagnostics) {
                        let _ = writeln!(
                            diagnostics,
                            "(hook `{}` for {} skipped: {e})",
                            hook.command.join(" "),
                            dir.display()
                        );
                        if first_error.is_none() {
                            first_error = Some(e.to_string());
                        }
                    }
                }
                match first_error {
                    Some(error) => on_event(HookEvent::Failed(identity, error)),
                    None => on_event(HookEvent::Done(identity)),
                }
            }
        }
    }
}

/// `true` when at least one repo in `repos` (task members) declares a nested
/// (`[[repositories.hooks]]`) `post-create` hook that would run deferred
/// (`!blocking`). Used by `new`/`attach` to decide whether to spawn the
/// deferred-hooks worker at all even when there are no *global* deferred hooks.
pub fn has_deferred_nested_hooks(cfg: &Config, repos: &[String]) -> bool {
    cfg.repositories.iter().any(|r| {
        repos.iter().any(|n| n == &r.name)
            && r.hooks.iter().any(|h| h.on == "post-create" && !h.blocking)
    })
}

/// `true` when at least one repo in `repos` (task members) declares a nested
/// `post-create` hook that belongs in the *blocking* batch — either it is
/// itself `blocking`, or `wait_hooks` folds every hook into the blocking
/// batch. Used by `new`/`attach` to decide whether to emit the `hooks` phase
/// event / call [`run_nested_hooks_blocking`] even when there are no global
/// blocking hooks.
pub fn has_nested_blocking_hooks(cfg: &Config, repos: &[String], wait_hooks: bool) -> bool {
    cfg.repositories.iter().any(|r| {
        repos.iter().any(|n| n == &r.name)
            && r.hooks
                .iter()
                .any(|h| h.on == "post-create" && (wait_hooks || h.blocking))
    })
}

/// Run nested (`[[repositories.hooks]]`) `post-create` hooks for task
/// members only, in catalog order, after the global hooks have already run.
/// Each hook runs via [`run_hooks_blocking`] scoped to just its own repo
/// (`scope = per-repo`, restricted to `&[repo_name]`) so identities/dirs stay
/// consistent with hand-written per-repo global hooks.
///
/// Filtering mirrors [`partition_hooks`]: when `wait_hooks` is set every
/// nested hook runs here; otherwise only `blocking == true` ones do (the
/// deferred ones run later via the nested-deferred path).
pub fn run_nested_hooks_blocking(
    ctx: &Ctx,
    task: &str,
    repos: &[String],
    wait_hooks: bool,
    json: bool,
    diagnostics: &mut dyn Write,
    mut on_event: impl FnMut(HookEvent),
) {
    run_nested_hooks_filtered(ctx, task, repos, json, diagnostics, &mut on_event, |rh| {
        wait_hooks || rh.blocking
    });
}

/// Shared core for [`run_nested_hooks_blocking`] and the nested-deferred path
/// in [`run_deferred_hooks_with`]: walks task-member repos in catalog order,
/// running each nested `post-create` hook that passes `filter`.
fn run_nested_hooks_filtered(
    ctx: &Ctx,
    task: &str,
    repos: &[String],
    json: bool,
    diagnostics: &mut dyn Write,
    on_event: &mut dyn FnMut(HookEvent),
    filter: impl Fn(&RepoHook) -> bool,
) {
    for repo in &ctx.cfg.repositories {
        if !repos.iter().any(|n| n == &repo.name) {
            continue;
        }
        for rh in &repo.hooks {
            if rh.on != "post-create" || !filter(rh) {
                continue;
            }
            let hook = rh.to_hook();
            let hooks = [&hook];
            let only = [repo.name.clone()];
            run_hooks_blocking(
                ctx,
                task,
                &only,
                &hooks,
                json,
                &mut *diagnostics,
                &mut *on_event,
            );
        }
    }
}

/// Run only the deferred (`!blocking`) `post-create` hooks for `task`,
/// reporting each hook's progress via [`notify_hooks`]. Used by the hidden
/// `mt __run-deferred-hooks` worker spawned by [`spawn_deferred_hooks`].
pub fn run_deferred_hooks(ctx: &Ctx, task: &str, repos: &[String]) {
    run_deferred_hooks_with(ctx, task, repos, notify_hooks);
}

/// Testable seam for [`run_deferred_hooks`]: `notify` replaces the real
/// [`notify_hooks`] call so tests can assert on hook filtering/aggregation
/// without sending real notifications.
fn run_deferred_hooks_with(
    ctx: &Ctx,
    task: &str,
    repos: &[String],
    mut notify: impl FnMut(&str, &str),
) {
    let hooks: Vec<&Hook> = ctx
        .cfg
        .hooks
        .iter()
        .filter(|h| h.on == "post-create" && !h.blocking)
        .collect();
    let mut diagnostics = std::io::stderr();
    run_hooks_blocking(ctx, task, repos, &hooks, false, &mut diagnostics, |event| {
        notify_hook_event(task, &event, &mut notify)
    });
    run_nested_hooks_filtered(
        ctx,
        task,
        repos,
        false,
        &mut diagnostics,
        &mut |event| notify_hook_event(task, &event, &mut notify),
        |rh| !rh.blocking,
    );
}

fn notify_hook_event(task: &str, event: &HookEvent, notify: &mut impl FnMut(&str, &str)) {
    const TITLE: &str = "Multitrunk hooks";
    match event {
        HookEvent::Start(identity) => {
            notify(TITLE, &format!("{task}: running {}…", hook_label(identity)));
        }
        HookEvent::Done(identity) => {
            notify(TITLE, &format!("{task}: {} done", hook_label(identity)));
        }
        HookEvent::Failed(identity, error) => {
            notify(
                TITLE,
                &format!(
                    "{task}: {} failed: {}",
                    hook_label(identity),
                    first_line(error)
                ),
            );
        }
    }
}

fn hook_label(identity: &HookIdentity) -> String {
    match &identity.repo {
        Some(repo) => format!("{} · {}", identity.hook, repo),
        None => identity.hook.clone(),
    }
}

fn first_line(s: &str) -> &str {
    s.lines().next().unwrap_or(s)
}

/// Spawn a detached child (`mt __run-deferred-hooks`) that runs `hooks` (plus
/// any nested deferred hooks, re-filtered by task membership inside the
/// child) after this process returns. The parent does not wait; failures to
/// *spawn* are returned, but the child's own hook failures are only ever
/// surfaced via [`notify_hooks`] from within the child. A no-op (`Ok(())`, no
/// process spawned) when `hooks` is empty and no task member declares a nested
/// deferred hook.
pub fn spawn_deferred_hooks(
    ctx: &Ctx,
    task: &str,
    repos: &[String],
    hooks: &[&Hook],
) -> anyhow::Result<()> {
    if hooks.is_empty() && !has_deferred_nested_hooks(&ctx.cfg, repos) {
        return Ok(());
    }
    let exe = std::env::current_exe().context("resolving current mt executable")?;
    spawn_deferred_hooks_with(&exe, ctx, task, repos)
}

fn spawn_deferred_hooks_with(
    exe: &Path,
    ctx: &Ctx,
    task: &str,
    repos: &[String],
) -> anyhow::Result<()> {
    let mut command = Command::new(exe);
    command
        .current_dir(&ctx.root)
        .arg("__run-deferred-hooks")
        .arg(task);
    if !repos.is_empty() {
        command.arg("--repos").arg(repos.join(","));
    }
    // stdout must be `null`, not `inherit`: when `mt new --events` is piped
    // (e.g. by the Herdr plugin), a detached child inheriting stdout keeps the
    // pipe's write end open, so the consumer never sees EOF until slow deferred
    // hooks finish. stderr can stay inherited for diagnostics.
    command
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::inherit());
    // Detach from the calling process group so the parent (`mt new`/`mt
    // attach`) can return while deferred hooks keep running — mirrors
    // `commands::rm::spawn_detached_rm`.
    #[cfg(unix)]
    unsafe {
        use std::os::unix::process::CommandExt;
        command.pre_exec(|| {
            if libc::setsid() == -1 {
                Err(std::io::Error::last_os_error())
            } else {
                Ok(())
            }
        });
    }
    command
        .spawn()
        .context("spawning detached deferred-hooks worker")?;
    Ok(())
}

/// Notify about deferred-hook progress: `herdr notification show` when a
/// herdr binary is available (`HERDR_BIN_PATH` env var, else `herdr` on
/// `PATH`), else a `(hooks) ...` line on stderr.
pub fn notify_hooks(title: &str, body: &str) {
    let herdr_bin_path = std::env::var("HERDR_BIN_PATH").ok();
    let path_var = std::env::var("PATH").ok();
    let herdr = resolve_herdr_bin(herdr_bin_path, path_var.as_deref());
    notify_hooks_via(title, body, herdr.as_deref(), &mut std::io::stderr());
}

fn resolve_herdr_bin(herdr_bin_path: Option<String>, path_var: Option<&str>) -> Option<PathBuf> {
    if let Some(p) = herdr_bin_path {
        if !p.is_empty() {
            return Some(PathBuf::from(p));
        }
    }
    let path_var = path_var?;
    std::env::split_paths(path_var)
        .map(|dir| dir.join("herdr"))
        .find(|candidate| is_executable(candidate))
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

fn notify_hooks_via(title: &str, body: &str, herdr: Option<&Path>, stderr: &mut dyn Write) {
    match herdr {
        Some(bin) => match Command::new(bin)
            .args(["notification", "show", title, "--body", body])
            .status()
        {
            Ok(status) if status.success() => {}
            Ok(status) => {
                let _ = writeln!(stderr, "(hooks) {title}: {body} [herdr exited {status}]");
            }
            Err(e) => {
                let _ = writeln!(stderr, "(hooks) {title}: {body} [herdr notify failed: {e}]");
            }
        },
        None => {
            let _ = writeln!(stderr, "(hooks) {title}: {body}");
        }
    }
}

fn scope_dirs(ctx: &Ctx, task: &str, repos: &[String], scope: HookScope) -> Vec<PathBuf> {
    let task_dir = ctx.task_dir(task);
    match scope {
        HookScope::Once | HookScope::TaskDir => vec![task_dir],
        HookScope::PerRepo => repos.iter().map(|r| ctx.repo_worktree(task, r)).collect(),
        HookScope::Workspace => {
            let mut dirs = vec![ctx.root.clone(), task_dir];
            for r in repos {
                dirs.push(ctx.repo_worktree(task, r));
            }
            for r in ctx.cfg.catalog() {
                dirs.push(ctx.canonical_repo(r));
            }
            dirs
        }
    }
}

fn repo_context(
    ctx: &Ctx,
    task: &str,
    repos: &[String],
    dir: &std::path::Path,
    scope: HookScope,
) -> (Option<String>, Option<String>) {
    if scope != HookScope::PerRepo {
        return (None, None);
    }
    for r in repos {
        if ctx.repo_worktree(task, r) == dir {
            return (Some(r.clone()), Some(dir.to_string_lossy().into_owned()));
        }
    }
    (None, None)
}

fn hook_vars(
    ctx: &Ctx,
    task: &str,
    dir: &std::path::Path,
    repo: Option<&str>,
    worktree: Option<&str>,
) -> BTreeMap<String, String> {
    let mut vars = BTreeMap::new();
    vars.insert("dir".into(), dir.to_string_lossy().into_owned());
    vars.insert("task".into(), task.to_string());
    vars.insert(
        "task_dir".into(),
        ctx.task_dir(task).to_string_lossy().into_owned(),
    );
    vars.insert("root".into(), ctx.root.to_string_lossy().into_owned());
    vars.insert("repo".into(), repo.unwrap_or("").to_string());
    vars.insert("worktree".into(), worktree.unwrap_or("").to_string());
    vars.insert("memory_store".into(), ctx.memory_store());
    vars
}

fn run_one(
    command: &[String],
    vars: &BTreeMap<String, String>,
    env: &BTreeMap<String, String>,
    json: bool,
    diagnostics: &mut dyn Write,
) -> anyhow::Result<()> {
    if command.is_empty() {
        anyhow::bail!("empty hook command");
    }
    let argv: Vec<String> = command
        .iter()
        .map(|arg| template::render_map(arg, vars))
        .collect();
    let mut child = Command::new(&argv[0]);
    child.args(&argv[1..]);
    // Applied before MT_* so an `[env]` entry can never shadow a hook's identity.
    for (key, value) in env {
        child.env(key, value);
    }
    for (key, value) in vars {
        child.env(format!("MT_{}", key.to_uppercase()), value);
    }
    let status = if json {
        child.stdout(Stdio::piped()).stderr(Stdio::inherit());
        let output = child.output()?;
        diagnostics.write_all(&output.stdout)?;
        output.status
    } else {
        child.status()?
    };
    if !status.success() {
        anyhow::bail!("command exited {status}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::commands::Ctx;
    use crate::config::{Config, Hook, HookScope};
    use std::path::PathBuf;

    fn hook(on: &str, blocking: bool, command: Vec<&str>, name: Option<&str>) -> Hook {
        hook_scoped(on, HookScope::Once, blocking, command, name)
    }

    fn hook_scoped(
        on: &str,
        scope: HookScope,
        blocking: bool,
        command: Vec<&str>,
        name: Option<&str>,
    ) -> Hook {
        Hook {
            on: on.into(),
            scope,
            command: command.into_iter().map(str::to_string).collect(),
            name: name.map(str::to_string),
            blocking,
        }
    }

    fn ctx_for_repos(repos: &[&str]) -> (Ctx, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::parse(
            &repos
                .iter()
                .map(|r| format!("[[repositories]]\nname = {r:?}\n"))
                .collect::<String>(),
        )
        .unwrap();
        (
            Ctx {
                root: tmp.path().to_path_buf(),
                cfg,
            },
            tmp,
        )
    }

    #[test]
    fn partition_respects_blocking_unless_wait_hooks() {
        let hooks = vec![
            hook("post-create", true, vec!["a"], None),
            hook("post-create", false, vec!["b"], None),
            hook("pre-create", false, vec!["c"], None),
        ];
        let (blocking, deferred) = partition_hooks(&hooks, false);
        assert_eq!(blocking.len(), 1);
        assert_eq!(deferred.len(), 1);
        assert_eq!(hook_display_name(blocking[0]), "a");
        assert_eq!(hook_display_name(deferred[0]), "b");

        let (blocking, deferred) = partition_hooks(&hooks, true);
        assert_eq!(blocking.len(), 2);
        assert_eq!(deferred.len(), 0);
    }

    #[test]
    fn hook_display_name_prefers_name_then_command0() {
        assert_eq!(
            hook_display_name(&hook("post-create", false, vec!["/bin/echo"], Some("lint"))),
            "lint"
        );
        assert_eq!(
            hook_display_name(&hook("post-create", false, vec!["/bin/echo"], None)),
            "/bin/echo"
        );
        assert_eq!(
            hook_display_name(&hook("post-create", false, vec![], None)),
            "hook"
        );
    }

    fn ctx_with(hooks_toml: &str) -> Ctx {
        let cfg = Config::parse(&format!(
            "[[repositories]]\nname = \"api\"\n[[repositories]]\nname = \"web\"\n{hooks_toml}"
        ))
        .unwrap();
        Ctx {
            root: PathBuf::from("/w"),
            cfg,
        }
    }

    #[test]
    fn workspace_scope_covers_root_taskdir_worktrees_and_canonical() {
        let ctx = ctx_with("");
        let dirs = scope_dirs(&ctx, "t", &["api".into()], HookScope::Workspace);
        assert_eq!(
            dirs,
            vec![
                PathBuf::from("/w"),
                PathBuf::from("/w/trees/t"),
                PathBuf::from("/w/trees/t/api"),
                PathBuf::from("/w/api"),
                PathBuf::from("/w/web"),
            ]
        );
    }

    #[test]
    fn once_task_dir_and_per_repo_scopes_map_in_order() {
        let ctx = ctx_with("");
        let task_dir = PathBuf::from("/w/trees/t");
        let repos = vec!["web".into(), "api".into()];

        assert_eq!(
            scope_dirs(&ctx, "t", &repos, HookScope::Once),
            vec![task_dir.clone()]
        );
        assert_eq!(
            scope_dirs(&ctx, "t", &repos, HookScope::TaskDir),
            vec![task_dir]
        );
        assert_eq!(
            scope_dirs(&ctx, "t", &repos, HookScope::PerRepo),
            vec![
                PathBuf::from("/w/trees/t/web"),
                PathBuf::from("/w/trees/t/api"),
            ]
        );
    }

    #[test]
    fn per_repo_scope_sets_repo_var() {
        let ctx = ctx_with("");
        let dir = PathBuf::from("/w/trees/t/web");
        let (repo, wt) = repo_context(
            &ctx,
            "t",
            &["api".into(), "web".into()],
            &dir,
            HookScope::PerRepo,
        );
        assert_eq!(repo.as_deref(), Some("web"));
        assert_eq!(wt.as_deref(), Some("/w/trees/t/web"));
    }

    #[test]
    fn empty_command_fails() {
        let err = run_one(
            &[],
            &BTreeMap::new(),
            &BTreeMap::new(),
            false,
            &mut Vec::new(),
        )
        .unwrap_err();
        assert_eq!(err.to_string(), "empty hook command");
    }

    #[test]
    fn non_zero_command_fails() {
        let command = vec!["/bin/sh".into(), "-c".into(), "exit 7".into()];
        let err = run_one(
            &command,
            &BTreeMap::new(),
            &BTreeMap::new(),
            false,
            &mut Vec::new(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("command exited"));
        assert!(err.to_string().contains('7'));
    }

    #[test]
    fn failed_hook_does_not_prevent_later_hooks() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::parse(
            r#"[[repositories]]
name = "api"
[[hooks]]
on="post-create"
scope="once"
command=["/bin/sh", "-c", "exit 7"]
[[hooks]]
on="post-create"
scope="once"
command=["/bin/sh", "-c", "printf continued > \"$MT_ROOT/continued\""]
"#,
        )
        .unwrap();
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg,
        };
        let hooks: Vec<&Hook> = ctx.cfg.hooks.iter().collect();

        run_hooks_blocking(&ctx, "t", &[], &hooks, false, &mut Vec::new(), |_event| {});

        assert_eq!(
            std::fs::read_to_string(tmp.path().join("continued")).unwrap(),
            "continued"
        );
    }

    #[test]
    fn hook_subprocess_inherits_rendered_env_block() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::parse(
            r#"[[repositories]]
name = "api"
[env]
CARGO_TARGET_DIR = "{{ task_dir }}/cargo-target"
[[hooks]]
on="post-create"
scope="once"
command=["/bin/sh", "-c", "printf '%s' \"$CARGO_TARGET_DIR\" > \"$MT_ROOT/seen\""]
"#,
        )
        .unwrap();
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg,
        };
        let hooks: Vec<&Hook> = ctx.cfg.hooks.iter().collect();

        run_hooks_blocking(&ctx, "t", &[], &hooks, false, &mut Vec::new(), |_event| {});

        let seen = std::fs::read_to_string(tmp.path().join("seen")).unwrap();
        assert_eq!(
            seen,
            ctx.task_dir("t").join("cargo-target").to_string_lossy(),
            "hook must see the same rendered CARGO_TARGET_DIR the caller applies"
        );
    }

    #[test]
    fn per_repo_scope_emits_start_and_done_per_dir() {
        let (ctx, _tmp) = ctx_for_repos(&["a", "b"]);
        let hook = hook_scoped(
            "post-create",
            HookScope::PerRepo,
            false,
            vec!["true"],
            Some("check"),
        );
        let hooks = vec![&hook];
        let mut events = Vec::new();

        run_hooks_blocking(
            &ctx,
            "t",
            &["a".into(), "b".into()],
            &hooks,
            false,
            &mut Vec::new(),
            |e| events.push(e),
        );

        assert_eq!(events.len(), 4);
        assert_eq!(
            events[0],
            HookEvent::Start(HookIdentity {
                hook: "check".into(),
                blocking: false,
                repo: Some("a".into()),
                dir: Some(ctx.repo_worktree("t", "a").to_string_lossy().into_owned()),
            })
        );
        assert!(matches!(&events[1], HookEvent::Done(id) if id.repo.as_deref() == Some("a")));
        assert!(matches!(&events[2], HookEvent::Start(id) if id.repo.as_deref() == Some("b")));
        assert!(matches!(&events[3], HookEvent::Done(id) if id.repo.as_deref() == Some("b")));
    }

    #[test]
    fn per_repo_scope_emits_failed_for_failing_repo_and_still_runs_next_repo() {
        let (ctx, _tmp) = ctx_for_repos(&["bad", "good"]);
        let hook = hook_scoped(
            "post-create",
            HookScope::PerRepo,
            false,
            vec!["/bin/sh", "-c", "test \"$MT_REPO\" != bad"],
            Some("check"),
        );
        let hooks = vec![&hook];
        let mut events = Vec::new();

        run_hooks_blocking(
            &ctx,
            "t",
            &["bad".into(), "good".into()],
            &hooks,
            false,
            &mut Vec::new(),
            |e| events.push(e),
        );

        assert_eq!(events.len(), 4);
        match &events[1] {
            HookEvent::Failed(id, error) => {
                assert_eq!(id.repo.as_deref(), Some("bad"));
                assert!(error.contains("command exited"));
            }
            other => panic!("expected Failed for `bad`, got {other:?}"),
        }
        assert!(matches!(&events[3], HookEvent::Done(id) if id.repo.as_deref() == Some("good")));
    }

    #[test]
    fn aggregated_scope_emits_one_start_and_one_done_for_all_dirs() {
        let (ctx, tmp) = ctx_for_repos(&["a"]);
        let hook = hook_scoped(
            "post-create",
            HookScope::Workspace,
            true,
            vec!["/bin/sh", "-c", "printf x >> \"$MT_ROOT/count\""],
            Some("sync"),
        );
        let hooks = vec![&hook];
        let mut events = Vec::new();

        run_hooks_blocking(
            &ctx,
            "t",
            &["a".into()],
            &hooks,
            false,
            &mut Vec::new(),
            |e| events.push(e),
        );

        assert_eq!(events.len(), 2);
        assert_eq!(
            events[0],
            HookEvent::Start(HookIdentity {
                hook: "sync".into(),
                blocking: true,
                repo: None,
                dir: None,
            })
        );
        assert_eq!(
            events[1],
            HookEvent::Done(HookIdentity {
                hook: "sync".into(),
                blocking: true,
                repo: None,
                dir: None,
            })
        );
        // once per workspace dir (root, task_dir, task_dir/a, root/a) — 4 dirs.
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("count"))
                .unwrap()
                .len(),
            4
        );
    }

    #[test]
    fn aggregated_scope_emits_failed_once_on_first_failure_but_continues_remaining_dirs() {
        let (ctx, tmp) = ctx_for_repos(&["a"]);
        let hook = hook_scoped(
            "post-create",
            HookScope::Workspace,
            true,
            vec![
                "/bin/sh",
                "-c",
                "printf x >> \"$MT_ROOT/count\"; test \"$MT_DIR\" != \"$MT_ROOT\"",
            ],
            Some("sync"),
        );
        let hooks = vec![&hook];
        let mut events = Vec::new();

        run_hooks_blocking(
            &ctx,
            "t",
            &["a".into()],
            &hooks,
            false,
            &mut Vec::new(),
            |e| events.push(e),
        );

        assert_eq!(events.len(), 2);
        assert!(matches!(&events[0], HookEvent::Start(_)));
        match &events[1] {
            HookEvent::Failed(id, error) => {
                assert_eq!(id.hook, "sync");
                assert!(error.contains("command exited"));
            }
            other => panic!("expected Failed, got {other:?}"),
        }
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("count"))
                .unwrap()
                .len(),
            4,
            "all 4 dirs should still run despite the first one failing"
        );
    }

    #[test]
    fn run_deferred_hooks_runs_only_non_blocking_post_create_hooks() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::parse(
            r#"[[repositories]]
name = "a"
[[hooks]]
on="post-create"
blocking=true
scope="once"
command=["/bin/sh", "-c", "printf x >> \"$MT_ROOT/blocking\""]
[[hooks]]
on="post-create"
name="deferred"
blocking=false
scope="once"
command=["/bin/sh", "-c", "printf x >> \"$MT_ROOT/deferred\""]
[[hooks]]
on="pre-create"
blocking=false
scope="once"
command=["/bin/sh", "-c", "printf x >> \"$MT_ROOT/pre\""]
"#,
        )
        .unwrap();
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg,
        };
        let mut notifications = Vec::new();

        run_deferred_hooks_with(&ctx, "t", &[], |title, body| {
            notifications.push((title.to_string(), body.to_string()));
        });

        assert!(tmp.path().join("deferred").exists());
        assert!(!tmp.path().join("blocking").exists());
        assert!(!tmp.path().join("pre").exists());
        assert_eq!(
            notifications,
            vec![
                (
                    "Multitrunk hooks".to_string(),
                    "t: running deferred…".to_string()
                ),
                (
                    "Multitrunk hooks".to_string(),
                    "t: deferred done".to_string()
                ),
            ]
        );
    }

    #[test]
    fn nested_hooks_run_only_for_task_members_after_globals() {
        let tmp = tempfile::tempdir().unwrap();
        let marker = tmp.path().join("order");
        let cfg = Config::parse(
            r#"
[[repositories]]
name = "api"
[[repositories]]
name = "web"
[[repositories.hooks]]
on = "post-create"
name = "build-tools"
blocking = true
command = ["/bin/sh", "-c", "printf nest >> \"$MT_ROOT/order\""]
[[hooks]]
on = "post-create"
name = "memory"
blocking = true
scope = "once"
command = ["/bin/sh", "-c", "printf glob >> \"$MT_ROOT/order\""]
"#,
        )
        .unwrap();
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg,
        };
        let repos = vec!["api".into()]; // web NOT in task
        let (blocking, _) = partition_hooks(&ctx.cfg.hooks, false);
        run_hooks_blocking(&ctx, "t", &repos, &blocking, false, &mut Vec::new(), |_| {});
        run_nested_hooks_blocking(&ctx, "t", &repos, false, false, &mut Vec::new(), |_| {});
        let order = std::fs::read_to_string(&marker).unwrap();
        assert_eq!(order, "glob"); // nested web hook must not run
    }

    #[test]
    fn nested_hooks_run_for_member_with_repo_events() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::parse(
            r#"
[[repositories]]
name = "web"
[[repositories.hooks]]
on = "post-create"
name = "build-tools"
blocking = true
command = ["/bin/sh", "-c", "true"]
"#,
        )
        .unwrap();
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg,
        };
        let repos = vec!["web".into()];
        let mut events = Vec::new();
        run_nested_hooks_blocking(&ctx, "t", &repos, false, false, &mut Vec::new(), |e| {
            events.push(e);
        });
        match &events[0] {
            HookEvent::Start(id) => {
                assert_eq!(id.hook, "build-tools");
                assert_eq!(id.repo.as_deref(), Some("web"));
            }
            other => panic!("expected Start, got {other:?}"),
        }
    }

    #[test]
    fn run_deferred_includes_nested_non_blocking_after_globals() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::parse(
            r#"
[[repositories]]
name = "a"
[[repositories.hooks]]
on = "post-create"
name = "nested-deferred"
blocking = false
command = ["/bin/sh", "-c", "printf nest >> \"$MT_ROOT/order\""]
[[repositories.hooks]]
on = "post-create"
name = "nested-blocking"
blocking = true
command = ["/bin/sh", "-c", "printf x >> \"$MT_ROOT/nested_blocking\""]
[[hooks]]
on = "post-create"
name = "global-deferred"
blocking = false
scope = "once"
command = ["/bin/sh", "-c", "printf glob >> \"$MT_ROOT/order\""]
"#,
        )
        .unwrap();
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg,
        };

        run_deferred_hooks_with(&ctx, "t", &["a".into()], |_, _| {});

        let order = std::fs::read_to_string(tmp.path().join("order")).unwrap();
        assert_eq!(
            order, "globnest",
            "nested deferred hooks must run after global deferred hooks"
        );
        assert!(
            !tmp.path().join("nested_blocking").exists(),
            "blocking nested hooks must not run in the deferred path"
        );
    }

    #[test]
    fn spawn_deferred_hooks_is_a_noop_when_no_hooks() {
        let (ctx, _tmp) = ctx_for_repos(&["a"]);
        spawn_deferred_hooks(&ctx, "t", &["a".into()], &[]).unwrap();
    }

    #[test]
    fn has_deferred_nested_hooks_is_false_when_owning_repo_not_in_task() {
        let cfg = Config::parse(
            r#"
[[repositories]]
name = "api"
[[repositories]]
name = "web"
[[repositories.hooks]]
on = "post-create"
name = "build-tools"
blocking = false
command = ["true"]
"#,
        )
        .unwrap();
        assert!(has_deferred_nested_hooks(&cfg, &["web".into()]));
        assert!(!has_deferred_nested_hooks(&cfg, &["api".into()]));
    }

    #[test]
    fn spawn_deferred_hooks_is_a_noop_when_nested_hooks_belong_to_non_member_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::parse(
            r#"
[[repositories]]
name = "api"
[[repositories]]
name = "web"
[[repositories.hooks]]
on = "post-create"
name = "build-tools"
blocking = false
command = ["true"]
"#,
        )
        .unwrap();
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg,
        };
        spawn_deferred_hooks(&ctx, "t", &["api".into()], &[]).unwrap();
    }

    fn write_executable_script(path: &std::path::Path, body: &str) {
        std::fs::write(path, body).unwrap();
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        std::os::unix::fs::PermissionsExt::set_mode(&mut perms, 0o755);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[test]
    fn spawn_deferred_hooks_with_launches_a_detached_worker_with_task_and_repos() {
        let script_dir = tempfile::tempdir().unwrap();
        let script = script_dir.path().join("stub-mt");
        write_executable_script(
            &script,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/argv.txt\"\n",
        );

        let (ctx, _root_tmp) = ctx_for_repos(&["a", "b"]);
        spawn_deferred_hooks_with(&script, &ctx, "t", &["a".into(), "b".into()]).unwrap();

        let argv_path = script_dir.path().join("argv.txt");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !argv_path.exists() {
            if std::time::Instant::now() > deadline {
                panic!("timed out waiting for detached worker to run");
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(
            std::fs::read_to_string(argv_path).unwrap(),
            "__run-deferred-hooks\nt\n--repos\na,b\n"
        );
    }

    // Hermetic coverage for the "spawn failure" branch that `new`/`attach`
    // now treat as best-effort (warn, keep succeeding) rather than a hard
    // error: `Command::spawn` fails immediately (ENOENT) for a nonexistent
    // executable, with no subprocess or timing dependency.
    #[test]
    fn spawn_deferred_hooks_with_errs_for_a_missing_executable() {
        let (ctx, _tmp) = ctx_for_repos(&["a"]);
        let err = spawn_deferred_hooks_with(
            Path::new("/definitely/missing/mt-exe-does-not-exist"),
            &ctx,
            "t",
            &["a".into()],
        )
        .unwrap_err();
        assert!(err
            .to_string()
            .contains("spawning detached deferred-hooks worker"));
    }

    // Regression for Critical C1: a detached deferred-hooks child must not keep
    // the parent's stdout open. When `mt new --events` is piped (e.g. by the
    // Herdr plugin), a child that inherits stdout holds the pipe's write end, so
    // a consumer that finishes on EOF hangs until slow hooks (build-tools) finish.
    // Here we point *this* process' stdout at a pipe, spawn a slow worker, then
    // assert the read end reaches EOF promptly — proving the child did not
    // inherit fd 1 (it is wired to `Stdio::null()`).
    #[test]
    fn spawn_deferred_hooks_child_does_not_inherit_parent_stdout() {
        use std::io::Read;
        use std::os::unix::io::FromRawFd;

        let script_dir = tempfile::tempdir().unwrap();
        let script = script_dir.path().join("slow-mt");
        // Simulate slow deferred hooks: write to stdout, then sleep well past
        // the test's EOF deadline before exiting.
        write_executable_script(&script, "#!/bin/sh\necho leak\nsleep 3\n");

        let (ctx, _root_tmp) = ctx_for_repos(&["a"]);

        let mut fds = [0i32; 2];
        assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
        let (read_fd, write_fd) = (fds[0], fds[1]);
        // Mark the raw pipe fds close-on-exec so the child can only hold the
        // write end via an explicitly inherited fd 1 — the exact wiring under
        // test — not by inheriting these raw descriptors.
        for fd in [read_fd, write_fd] {
            assert_eq!(
                unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
                0
            );
        }
        let saved_stdout = unsafe { libc::dup(1) };
        assert!(saved_stdout >= 0);

        // Briefly make this process' stdout the pipe's write end so an
        // inheriting child would keep the read end from ever seeing EOF.
        assert!(unsafe { libc::dup2(write_fd, 1) } >= 0);
        let spawn = spawn_deferred_hooks_with(&script, &ctx, "t", &["a".into()]);
        assert!(unsafe { libc::dup2(saved_stdout, 1) } >= 0);
        unsafe {
            libc::close(saved_stdout);
            libc::close(write_fd);
        }
        spawn.unwrap();

        // With the child's stdout wired to null, closing the parent's own copy
        // leaves no open write end, so the read end hits EOF immediately — even
        // though the worker is still sleeping.
        let mut reader = unsafe { std::fs::File::from_raw_fd(read_fd) };
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            let _ = reader.read_to_end(&mut buf);
            let _ = tx.send(());
        });
        rx.recv_timeout(std::time::Duration::from_millis(2000))
            .expect("read end did not reach EOF promptly — deferred child leaked parent stdout");
    }

    #[test]
    fn resolve_herdr_bin_prefers_explicit_env_path() {
        assert_eq!(
            resolve_herdr_bin(Some("/opt/herdr".into()), None),
            Some(PathBuf::from("/opt/herdr"))
        );
    }

    #[test]
    fn resolve_herdr_bin_ignores_empty_explicit_path_and_falls_back_to_path_search() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("herdr");
        write_executable_script(&bin, "#!/bin/sh\n");
        let path_var = tmp.path().to_string_lossy().into_owned();

        assert_eq!(
            resolve_herdr_bin(Some(String::new()), Some(&path_var)),
            Some(bin)
        );
    }

    #[test]
    fn resolve_herdr_bin_finds_executable_on_path() {
        let tmp = tempfile::tempdir().unwrap();
        let bin = tmp.path().join("herdr");
        write_executable_script(&bin, "#!/bin/sh\n");
        let path_var = tmp.path().to_string_lossy().into_owned();

        assert_eq!(resolve_herdr_bin(None, Some(&path_var)), Some(bin));
    }

    #[test]
    fn resolve_herdr_bin_skips_non_executable_file_on_path() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("herdr"), "not executable").unwrap();
        let path_var = tmp.path().to_string_lossy().into_owned();

        assert_eq!(resolve_herdr_bin(None, Some(&path_var)), None);
    }

    #[test]
    fn resolve_herdr_bin_none_when_absent_everywhere() {
        let tmp = tempfile::tempdir().unwrap();
        let path_var = tmp.path().to_string_lossy().into_owned();
        assert_eq!(resolve_herdr_bin(None, Some(&path_var)), None);
        assert_eq!(resolve_herdr_bin(None, None), None);
    }

    #[test]
    fn notify_hooks_via_falls_back_to_stderr_without_herdr() {
        let mut buf = Vec::new();
        notify_hooks_via("Multitrunk hooks", "t: running check…", None, &mut buf);
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "(hooks) Multitrunk hooks: t: running check…\n"
        );
    }

    #[test]
    fn notify_hooks_via_invokes_herdr_notification_show_with_title_and_body() {
        let tmp = tempfile::tempdir().unwrap();
        let script = tmp.path().join("herdr");
        write_executable_script(
            &script,
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$(dirname \"$0\")/args.txt\"\n",
        );

        let mut buf = Vec::new();
        notify_hooks_via("Multitrunk hooks", "t: check done", Some(&script), &mut buf);

        assert_eq!(
            std::fs::read_to_string(tmp.path().join("args.txt")).unwrap(),
            "notification\nshow\nMultitrunk hooks\n--body\nt: check done\n"
        );
        assert!(buf.is_empty(), "no stderr fallback expected on success");
    }

    #[test]
    fn notify_hooks_via_falls_back_to_stderr_when_herdr_binary_is_missing() {
        let mut buf = Vec::new();
        notify_hooks_via(
            "Multitrunk hooks",
            "t: check done",
            Some(Path::new("/definitely/missing/herdr")),
            &mut buf,
        );
        let output = String::from_utf8(buf).unwrap();
        assert!(output.starts_with("(hooks) Multitrunk hooks: t: check done [herdr notify failed:"));
    }
}
