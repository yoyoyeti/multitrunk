use anyhow::{bail, Result};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};

use crate::ancestry;
use crate::commands::{create_symlink, Ctx};
use crate::events::EventWriter;
use crate::manifest::{Manifest, RepoEntry, RepoSource};
use crate::wt;

enum EventSink {
    Buffer(Vec<u8>),
    Stream(Box<dyn Write + Send>),
}

impl Write for EventSink {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        match self {
            Self::Buffer(vec) => vec.write(buf),
            Self::Stream(stream) => stream.write(buf),
        }
    }

    fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Buffer(vec) => vec.flush(),
            Self::Stream(stream) => stream.flush(),
        }
    }
}

impl EventSink {
    fn buffer() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self::Buffer(Vec::new())))
    }

    fn stdout() -> Arc<Mutex<Self>> {
        Arc::new(Mutex::new(Self::Stream(Box::new(std::io::stdout()))))
    }

    fn bytes(&self) -> &[u8] {
        match self {
            Self::Buffer(vec) => vec,
            Self::Stream(_) => panic!("event sink is not a buffer"),
        }
    }
}

fn copy_events_buffer_to_output(
    sink: &Arc<Mutex<EventSink>>,
    output: &mut dyn Write,
) -> Result<()> {
    let guard = sink.lock().unwrap();
    output.write_all(guard.bytes())?;
    output.flush()?;
    Ok(())
}

#[derive(Clone)]
struct EventEmitter {
    sink: Arc<Mutex<EventSink>>,
}

impl EventEmitter {
    fn new(sink: Arc<Mutex<EventSink>>) -> Self {
        Self { sink }
    }

    fn emit<T: serde::Serialize>(&self, value: &T) -> Result<()> {
        let mut guard = self.sink.lock().unwrap();
        EventWriter::new(&mut *guard).emit(value)
    }
}

fn emit_hook_event(emitter: Option<&EventEmitter>, event: &crate::hooks::HookEvent) {
    let Some(emitter) = emitter else {
        return;
    };
    let _ = match event {
        crate::hooks::HookEvent::Start(id) => emitter.emit(&crate::events::hook_start(
            &id.hook,
            id.blocking,
            id.repo.as_deref(),
            id.dir.as_deref(),
        )),
        crate::hooks::HookEvent::Done(id) => emitter.emit(&crate::events::hook_done(
            &id.hook,
            id.blocking,
            id.repo.as_deref(),
            id.dir.as_deref(),
        )),
        crate::hooks::HookEvent::Failed(id, error) => emitter.emit(&crate::events::hook_failed(
            &id.hook,
            id.blocking,
            id.repo.as_deref(),
            id.dir.as_deref(),
            error,
        )),
    };
}

trait AttachWorktreeOps {
    fn switch_existing(&self, canonical: &Path, branch: &str, worktree_path: &Path) -> Result<()>;
    fn remove(&self, canonical: &Path, branch: &str) -> Result<()>;
}

struct RealAttachWorktreeOps;

impl AttachWorktreeOps for RealAttachWorktreeOps {
    fn switch_existing(&self, canonical: &Path, branch: &str, worktree_path: &Path) -> Result<()> {
        wt::switch_existing(canonical, branch, worktree_path).and_then(|()| {
            if wt::is_git_worktree(worktree_path) {
                Ok(())
            } else {
                bail!(
                    "`wt switch` reported success but {} is not a git worktree",
                    worktree_path.display()
                )
            }
        })
    }

    fn remove(&self, canonical: &Path, branch: &str) -> Result<()> {
        wt::remove(canonical, branch, false)
    }
}

pub(crate) fn parse_repo_spec(spec: &str, task: &str) -> Result<(String, String)> {
    if let Some((repo, branch)) = spec.split_once('=') {
        if repo.is_empty() || branch.is_empty() {
            bail!("invalid repo spec `{spec}`; expected REPO or REPO=BRANCH");
        }
        Ok((repo.to_string(), branch.to_string()))
    } else {
        if spec.is_empty() || spec.contains('=') {
            bail!("invalid repo spec `{spec}`; expected REPO or REPO=BRANCH");
        }
        Ok((spec.to_string(), task.to_string()))
    }
}

/// Repo names the progress UI can show before resolve finishes. Explicit specs
/// name their repos immediately; a bare `mt attach <branch>` provisionally
/// lists the whole catalog (the final `start` after resolve narrows it).
fn provisional_attach_repos(
    task: &str,
    specs: &[String],
    catalog: &[String],
) -> Result<Vec<String>> {
    if specs.is_empty() {
        return Ok(catalog.to_vec());
    }
    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        let (repo, _) = parse_repo_spec(spec, task)?;
        out.push(repo);
    }
    Ok(out)
}

pub(crate) fn resolve_attach_repos(
    task: &str,
    specs: &[String],
    catalog: &[String],
    resolve: impl Fn(&str) -> Result<()>,
    exists: impl Fn(&str, &str) -> Result<bool>,
) -> Result<Vec<(String, String)>> {
    if specs.is_empty() {
        let mut out = Vec::new();
        for repo in catalog {
            if exists(repo, task)? {
                out.push((repo.clone(), task.to_string()));
            }
        }
        if out.is_empty() {
            bail!("no catalog repo has remote branch `{task}`");
        }
        return Ok(out);
    }

    let mut out = Vec::with_capacity(specs.len());
    for spec in specs {
        let (repo, branch) = parse_repo_spec(spec, task)?;
        resolve(&repo)?;
        if !exists(&repo, &branch)? {
            bail!("repo `{repo}` has no remote branch `{branch}`");
        }
        out.push((repo, branch));
    }
    Ok(out)
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    ctx: &Ctx,
    task: &str,
    specs: Vec<String>,
    json: bool,
    events: bool,
    wait_hooks: bool,
    bench: &mut crate::bench::Bench,
) -> Result<()> {
    if events {
        return run_with_io(
            ctx,
            task,
            specs,
            json,
            events,
            wait_hooks,
            &mut std::io::sink(),
            &mut std::io::stderr().lock(),
            Some(EventSink::stdout()),
            bench,
        );
    }
    run_with_io(
        ctx,
        task,
        specs,
        json,
        events,
        wait_hooks,
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
        None,
        bench,
    )
}

struct AttachRequest<'a> {
    task: &'a str,
    specs: Vec<String>,
    json: bool,
    events: bool,
    wait_hooks: bool,
}

struct AttachIo<'a> {
    output: &'a mut dyn std::io::Write,
    diagnostics: &'a mut dyn std::io::Write,
    events_sink: Option<Arc<Mutex<EventSink>>>,
}

#[allow(clippy::too_many_arguments)]
fn run_with_io(
    ctx: &Ctx,
    task: &str,
    specs: Vec<String>,
    json: bool,
    events: bool,
    wait_hooks: bool,
    output: &mut dyn std::io::Write,
    diagnostics: &mut dyn std::io::Write,
    events_sink_override: Option<Arc<Mutex<EventSink>>>,
    bench: &mut crate::bench::Bench,
) -> Result<()> {
    let copy_events_to_output = events && events_sink_override.is_none();
    let events_sink = if events {
        Some(events_sink_override.unwrap_or_else(EventSink::buffer))
    } else {
        None
    };
    let result = run_with_ops(
        ctx,
        AttachRequest {
            task,
            specs,
            json,
            events,
            wait_hooks,
        },
        AttachIo {
            output,
            diagnostics,
            events_sink: events_sink.clone(),
        },
        &RealAttachWorktreeOps,
        bench,
    );
    if copy_events_to_output {
        if let Some(sink) = events_sink {
            copy_events_buffer_to_output(&sink, output)?;
        }
    }
    result
}

fn run_with_ops(
    ctx: &Ctx,
    request: AttachRequest<'_>,
    io: AttachIo<'_>,
    ops: &impl AttachWorktreeOps,
    bench: &mut crate::bench::Bench,
) -> Result<()> {
    let AttachRequest {
        task,
        specs,
        json,
        events,
        wait_hooks,
    } = request;
    let AttachIo {
        output,
        diagnostics,
        events_sink,
    } = io;

    let events_emitter = events_sink
        .as_ref()
        .map(|sink| EventEmitter::new(Arc::clone(sink)));
    let task_dir = ctx.task_dir(task);
    if task_dir.exists() {
        bail!("task dir already exists: {}", task_dir.display());
    }

    let catalog: Vec<String> = ctx.cfg.catalog().into_iter().map(str::to_string).collect();

    // Emit progress *before* resolve/fetch/preflight. Those steps can take
    // seconds (per-repo `git fetch`), and the herdr plugin only animates
    // `...` after `repo_start` — matching `mt new`, which emits start as soon
    // as the repo list is known.
    let provisional = provisional_attach_repos(task, &specs, &catalog)?;
    if let Some(emitter) = &events_emitter {
        emitter.emit(&crate::events::start(task, &provisional))?;
        for repo in &provisional {
            emitter.emit(&crate::events::repo_start(repo))?;
        }
    }

    // A missing branch and a failed fetch (e.g. the remote has no such ref, or
    // a single-branch clone hasn't seen it yet) both just mean "not present" —
    // never abort the whole intersect over one repo's fetch hiccup.
    let exists = |repo: &str, branch: &str| -> Result<bool> {
        let canonical = ctx.canonical_repo(repo);
        let _ = wt::fetch_branch(&canonical, branch);
        wt::remote_branch_exists(&canonical, branch)
    };
    bench.mark("resolve_start");
    let repo_branches = resolve_attach_repos(
        task,
        &specs,
        &catalog,
        |name| ctx.resolve_repo_name(name),
        exists,
    )?;
    bench.mark("resolve_done");

    // Resolve each repo's base branch up front (mirrors `new`): a uniform
    // config `base` if set, else the repo's own auto-detected default. Doing
    // this before creating anything fails fast on an unresolvable base.
    // The default-branch lookup is best-effort: it only seeds the ancestry
    // root, so a repo with no `origin/HEAD` still works as long as config
    // `base` is set.
    let mut repo_entries: Vec<(String, String, Option<String>, String)> =
        Vec::with_capacity(repo_branches.len());
    for (repo, branch) in repo_branches {
        let default = wt::default_branch(&ctx.canonical_repo(&repo)).ok();
        let base = match &ctx.cfg.base {
            Some(b) => b.clone(),
            None => default.clone().ok_or_else(|| {
                anyhow::anyhow!(
                    "no default branch for `{repo}` (no origin/HEAD) and no `base` configured"
                )
            })?,
        };
        repo_entries.push((repo, branch, default, base));
    }

    // Preflight: `wt switch <branch>` on a canonical clone that's already
    // checked out on that branch can exit 0 without creating a worktree at
    // all (it has nowhere else to put the existing checkout). Catch that
    // before creating anything, rather than writing a manifest entry for a
    // worktree that was never made.
    for (repo, branch, _default, _base) in &repo_entries {
        let canonical = ctx.canonical_repo(repo);
        if wt::current_branch(&canonical)?.as_deref() == Some(branch.as_str()) {
            bail!(
                "repo `{repo}` is already checked out on `{branch}` in its canonical clone ({}); \
                 check out another branch there first (e.g. the default), then re-run attach",
                canonical.display()
            );
        }
    }

    let repo_names: Vec<String> = repo_entries.iter().map(|(name, ..)| name.clone()).collect();

    // Authoritative list after resolve — narrows a bare-attach provisional
    // catalog down to the repos that actually have the branch.
    if let Some(emitter) = &events_emitter {
        emitter.emit(&crate::events::start(task, &repo_names))?;
    }

    std::fs::create_dir_all(&task_dir)?;

    bench.mark("worktrees_start");
    let mut created: Vec<(String, String)> = Vec::with_capacity(repo_entries.len());
    for (repo, branch, _default, _base) in &repo_entries {
        if let Some(emitter) = &events_emitter {
            emitter.emit(&crate::events::repo_start(repo))?;
        }
        let worktree_path = ctx.repo_worktree(task, repo);
        let canonical = ctx.canonical_repo(repo);
        let switch_result = ops.switch_existing(&canonical, branch, &worktree_path);
        if let Err(e) = switch_result {
            if let Some(emitter) = &events_emitter {
                emitter.emit(&crate::events::repo_failed(repo, &format!("{e:#}")))?;
            }
            for (done_repo, done_branch) in &created {
                let _ = ops.remove(&ctx.canonical_repo(done_repo), done_branch);
            }
            let _ = std::fs::remove_dir_all(&task_dir);
            let error = format!(
                "failed attaching {repo}={branch}: {e:#}\nrolled back partial task `{task}`"
            );
            if let Some(emitter) = &events_emitter {
                emitter.emit(&crate::events::failed(&error))?;
            }
            bail!("{error}");
        }
        if let Some(emitter) = &events_emitter {
            emitter.emit(&crate::events::repo_done(repo))?;
        }
        created.push((repo.clone(), branch.clone()));
    }
    bench.mark("worktrees_done");

    for (link, target) in ctx.rendered_links(task) {
        if let Err(e) = create_symlink(&link, &target) {
            eprintln!(
                "(link {} → {} skipped: {e})",
                link.display(),
                target.display()
            );
        }
    }

    let (blocking_hooks, deferred_hooks) =
        crate::hooks::partition_hooks(&ctx.cfg.hooks, wait_hooks);
    if !blocking_hooks.is_empty()
        || crate::hooks::has_nested_blocking_hooks(&ctx.cfg, &repo_names, wait_hooks)
    {
        bench.mark("hooks_blocking_start");
        if let Some(emitter) = &events_emitter {
            emitter.emit(&crate::events::phase("hooks"))?;
        }
        let emitter_for_hooks = events_emitter.clone();
        crate::hooks::run_hooks_blocking(
            ctx,
            task,
            &repo_names,
            &blocking_hooks,
            json || events,
            diagnostics,
            |event| emit_hook_event(emitter_for_hooks.as_ref(), &event),
        );
        let emitter_for_nested = events_emitter.clone();
        crate::hooks::run_nested_hooks_blocking(
            ctx,
            task,
            &repo_names,
            wait_hooks,
            json || events,
            diagnostics,
            |event| emit_hook_event(emitter_for_nested.as_ref(), &event),
        );
        bench.mark("hooks_blocking_done");
    }
    let manifest = Manifest {
        task: task.to_string(),
        repos: repo_entries
            .iter()
            .map(|(name, branch, default, base)| RepoEntry {
                name: name.clone(),
                ancestry: ancestry::build_ancestry(&[], default.as_deref(), base),
                branch: Some(branch.clone()),
                source: RepoSource::Attach,
                pushed: false,
            })
            .collect(),
    };
    manifest.save(&task_dir)?;

    let env = ctx.rendered_env(task);
    let out_repos: Vec<crate::json_out::NewRepo> = repo_entries
        .into_iter()
        .map(|(name, branch, _default, base)| crate::json_out::NewRepo {
            worktree: ctx
                .repo_worktree(task, &name)
                .to_string_lossy()
                .into_owned(),
            name,
            base,
            branch,
            source: RepoSource::Attach.as_str().to_string(),
        })
        .collect();
    let out = crate::json_out::NewOut {
        task: task.to_string(),
        task_dir: task_dir.to_string_lossy().into_owned(),
        root: ctx.root.to_string_lossy().into_owned(),
        repos: out_repos,
        env,
    };

    bench.mark("result_ready");
    if events {
        if let Some(emitter) = &events_emitter {
            emitter.emit(&crate::events::phase("done"))?;
            emitter.emit(&crate::events::result(&out))?;
        }
        spawn_deferred_hooks_after_result(
            ctx,
            task,
            &repo_names,
            &deferred_hooks,
            wait_hooks,
            diagnostics,
        );
        return Ok(());
    }

    if json {
        crate::json_out::write(output, &out)?;
        spawn_deferred_hooks_after_result(
            ctx,
            task,
            &repo_names,
            &deferred_hooks,
            wait_hooks,
            diagnostics,
        );
        return Ok(());
    }

    println!("task `{task}` ready at {}", task_dir.display());
    if !out.env.is_empty() {
        println!("per-task env:");
        for (k, v) in &out.env {
            println!("  export {k}={v}");
        }
    }
    spawn_deferred_hooks_after_result(
        ctx,
        task,
        &repo_names,
        &deferred_hooks,
        wait_hooks,
        diagnostics,
    );

    Ok(())
}

// Spawn the deferred (non-blocking) `post-create` hooks in a detached child,
// after the caller already has its result. Mirrors
// `commands::new::spawn_deferred_hooks_after_result`: attach has already
// succeeded (worktrees created, manifest saved, result reported), so a spawn
// failure is diagnosed and swallowed rather than turning an
// otherwise-successful `attach` into an error.
//
// Spawns when there are global deferred hooks OR (unless `wait_hooks` already
// folded everything into the blocking batch) a task member declares a nested
// deferred hook.
fn spawn_deferred_hooks_after_result(
    ctx: &Ctx,
    task: &str,
    repos: &[String],
    hooks: &[&crate::config::Hook],
    wait_hooks: bool,
    diagnostics: &mut dyn std::io::Write,
) {
    let should_spawn = !hooks.is_empty()
        || (!wait_hooks && crate::hooks::has_deferred_nested_hooks(&ctx.cfg, repos));
    if !should_spawn {
        return;
    }
    if let Err(e) = crate::hooks::spawn_deferred_hooks(ctx, task, repos, hooks) {
        let _ = writeln!(diagnostics, "(deferred hooks skipped: {e:#})");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_bare_repo_uses_task_as_branch() {
        assert_eq!(
            parse_repo_spec("api", "FEAT-7").unwrap(),
            ("api".into(), "FEAT-7".into())
        );
    }

    #[test]
    fn parse_explicit_branch() {
        assert_eq!(
            parse_repo_spec("web=feature/fax", "t").unwrap(),
            ("web".into(), "feature/fax".into())
        );
    }

    #[test]
    fn intersect_skips_missing_remote() {
        let catalog = vec!["api".into(), "web".into(), "worker".into()];
        let resolve = |_name: &str| Ok(());
        let exists = |repo: &str, branch: &str| {
            Ok(matches!(
                (repo, branch),
                ("api", "FEAT-7") | ("web", "FEAT-7")
            ))
        };
        let got = resolve_attach_repos("FEAT-7", &[], &catalog, resolve, exists).unwrap();
        assert_eq!(
            got,
            vec![
                ("api".into(), "FEAT-7".into()),
                ("web".into(), "FEAT-7".into()),
            ]
        );
    }

    #[test]
    fn explicit_list_fails_if_remote_missing() {
        let catalog = vec!["api".into(), "web".into()];
        let resolve = |_name: &str| Ok(());
        let exists = |repo: &str, _b: &str| Ok(repo == "api");
        let err = resolve_attach_repos(
            "FEAT-7",
            &["api".into(), "web".into()],
            &catalog,
            resolve,
            exists,
        )
        .unwrap_err();
        assert!(format!("{err:#}").contains("web"));
    }

    #[test]
    fn heterogeneous_specs() {
        let catalog = vec!["api".into(), "web".into()];
        let resolve = |_name: &str| Ok(());
        let exists = |_r: &str, _b: &str| Ok(true);
        let got = resolve_attach_repos(
            "fax-out",
            &[
                "api=FEAT-7-fax-outgoing".into(),
                "web=feature/fax-out".into(),
            ],
            &catalog,
            resolve,
            exists,
        )
        .unwrap();
        assert_eq!(got[0].1, "FEAT-7-fax-outgoing");
        assert_eq!(got[1].1, "feature/fax-out");
    }

    /// Like [`init_bare_repo_with_feat`], but deliberately skips
    /// `remote set-head origin -a` so `origin/HEAD` stays unresolvable — the
    /// single-branch-clone case that `--base`/config `base` must route around.
    fn init_bare_repo_with_feat_no_origin_head(
        tmp_root: &std::path::Path,
        canonical_dest: &std::path::Path,
    ) {
        let name = canonical_dest
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let source = tmp_root.join(format!("{name}-source"));
        std::fs::create_dir_all(&source).unwrap();
        let git = |args: &[&str]| wt::run("git", args, Some(&source)).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "test"]);
        std::fs::write(source.join("a.txt"), "a\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "main"]);
        git(&["checkout", "-b", "feat"]);
        std::fs::write(source.join("feat.txt"), "feat\n").unwrap();
        git(&["add", "feat.txt"]);
        git(&["commit", "-m", "feat"]);

        let bare = tmp_root.join(format!("{name}-origin.git"));
        wt::run(
            "git",
            &[
                "clone",
                "--bare",
                &source.to_string_lossy(),
                &bare.to_string_lossy(),
            ],
            None,
        )
        .unwrap();
        wt::run(
            "git",
            &[
                "-C",
                &bare.to_string_lossy(),
                "symbolic-ref",
                "HEAD",
                "refs/heads/main",
            ],
            None,
        )
        .unwrap();

        wt::run(
            "git",
            &[
                "clone",
                "--single-branch",
                "-b",
                "main",
                &bare.to_string_lossy(),
                &canonical_dest.to_string_lossy(),
            ],
            None,
        )
        .unwrap();
    }

    // End-to-end smoke test against the real `wt` binary and real git, mirroring
    // the fixture style in `wt::tests`. Requires `wt` on PATH, like the rest of
    // `mt`'s test suite.
    fn init_bare_repo_main_only(tmp_root: &std::path::Path, canonical_dest: &std::path::Path) {
        let name = canonical_dest
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let source = tmp_root.join(format!("{name}-source"));
        std::fs::create_dir_all(&source).unwrap();
        let git = |args: &[&str]| wt::run("git", args, Some(&source)).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "test"]);
        std::fs::write(source.join("a.txt"), "a\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "main"]);

        let bare = tmp_root.join(format!("{name}-origin.git"));
        wt::run(
            "git",
            &[
                "clone",
                "--bare",
                &source.to_string_lossy(),
                &bare.to_string_lossy(),
            ],
            None,
        )
        .unwrap();
        wt::run(
            "git",
            &[
                "-C",
                &bare.to_string_lossy(),
                "symbolic-ref",
                "HEAD",
                "refs/heads/main",
            ],
            None,
        )
        .unwrap();

        wt::run(
            "git",
            &[
                "clone",
                "--single-branch",
                "-b",
                "main",
                &bare.to_string_lossy(),
                &canonical_dest.to_string_lossy(),
            ],
            None,
        )
        .unwrap();
        wt::run(
            "git",
            &[
                "-C",
                &canonical_dest.to_string_lossy(),
                "remote",
                "set-head",
                "origin",
                "-a",
            ],
            None,
        )
        .unwrap();
    }

    fn init_bare_repo_with_feat(tmp_root: &std::path::Path, canonical_dest: &std::path::Path) {
        let name = canonical_dest
            .file_name()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let source = tmp_root.join(format!("{name}-source"));
        std::fs::create_dir_all(&source).unwrap();
        let git = |args: &[&str]| wt::run("git", args, Some(&source)).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "test"]);
        std::fs::write(source.join("a.txt"), "a\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "main"]);
        git(&["checkout", "-b", "feat"]);
        std::fs::write(source.join("feat.txt"), "feat\n").unwrap();
        git(&["add", "feat.txt"]);
        git(&["commit", "-m", "feat"]);

        let bare = tmp_root.join(format!("{name}-origin.git"));
        wt::run(
            "git",
            &[
                "clone",
                "--bare",
                &source.to_string_lossy(),
                &bare.to_string_lossy(),
            ],
            None,
        )
        .unwrap();
        wt::run(
            "git",
            &[
                "-C",
                &bare.to_string_lossy(),
                "symbolic-ref",
                "HEAD",
                "refs/heads/main",
            ],
            None,
        )
        .unwrap();

        wt::run(
            "git",
            &[
                "clone",
                "--single-branch",
                "-b",
                "main",
                &bare.to_string_lossy(),
                &canonical_dest.to_string_lossy(),
            ],
            None,
        )
        .unwrap();
        wt::run(
            "git",
            &[
                "-C",
                &canonical_dest.to_string_lossy(),
                "remote",
                "set-head",
                "origin",
                "-a",
            ],
            None,
        )
        .unwrap();
    }

    // Regression test for the FEAT-7 smoke-test bug: if a repo's canonical
    // clone is *already checked out* on the attach branch, `wt switch` can
    // exit 0 without creating a worktree at all (there's nowhere else to put
    // an existing checkout). Attach must reject this up front rather than
    // writing a manifest entry for a worktree that was never made — which
    // previously left `status`/`rm` broken (`not a git repository` /
    // "main worktree cannot be removed").
    #[test]
    fn attach_rejects_repo_already_on_branch_in_canonical_clone() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        for repo in ["r1", "r2"] {
            init_bare_repo_with_feat(tmp.path(), &root.join(repo));
        }
        let ctx = Ctx {
            root: root.clone(),
            cfg: crate::config::Config::parse(
                r#"
[[repositories]]
name = "r1"
[[repositories]]
name = "r2"
"#,
            )
            .unwrap(),
        };

        // r1's canonical clone checks out `feat` directly (simulating a dev
        // who already `git checkout feat`'d in the canonical clone instead of
        // using mt), instead of staying on `main`.
        let r1 = root.join("r1");
        wt::fetch_branch(&r1, "feat").unwrap();
        wt::run(
            "git",
            &[
                "-C",
                &r1.to_string_lossy(),
                "checkout",
                "-b",
                "feat",
                "origin/feat",
            ],
            None,
        )
        .unwrap();

        let err = run(
            &ctx,
            "feat",
            Vec::new(),
            false,
            false,
            false,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap_err();
        let msg = format!("{err:#}");
        assert!(
            msg.contains("r1"),
            "error should name the offending repo: {msg}"
        );
        assert!(msg.contains("feat"), "error should name the branch: {msg}");
        assert!(
            msg.contains("already checked out"),
            "error should explain the cause: {msg}"
        );

        // No half-written task dir left behind, and r2's worktree (which
        // would have succeeded) must not have been created either.
        assert!(
            !ctx.task_dir("feat").exists(),
            "task dir must not survive a rejected attach"
        );
        assert!(!ctx.repo_worktree("feat", "r2").exists());
    }

    // Branch survival is force-independent, so driving this end-to-end test
    // with `force: true` pins both properties at once: an attached branch
    // survives `mt rm`, *and* `--force` widens `wt remove` only — it does not
    // widen branch deletion. (The unforced decision function stays covered by
    // `rm::tests::only_new_branches_are_deleted`.)
    #[test]
    fn attach_creates_worktrees_and_forced_rm_preserves_the_attached_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        for repo in ["r1", "r2"] {
            init_bare_repo_with_feat(tmp.path(), &root.join(repo));
        }
        let ctx = Ctx {
            root: root.clone(),
            cfg: crate::config::Config::parse(
                r#"
[[repositories]]
name = "r1"
[[repositories]]
name = "r2"
"#,
            )
            .unwrap(),
        };

        run(
            &ctx,
            "feat",
            Vec::new(),
            false,
            false,
            false,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap();

        for repo in ["r1", "r2"] {
            assert!(ctx.repo_worktree("feat", repo).is_dir());
        }

        let manifest = Manifest::load(&ctx.task_dir("feat")).unwrap();
        assert_eq!(manifest.repos.len(), 2);
        for entry in &manifest.repos {
            assert_eq!(entry.source, RepoSource::Attach);
            assert_eq!(entry.branch.as_deref(), Some("feat"));
        }

        crate::commands::rm::run(
            &ctx,
            "feat",
            crate::commands::rm::RmOptions {
                yes: true,
                force: true,
                check: false,
                json: false,
                events: false,
            },
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap();

        for repo in ["r1", "r2"] {
            let canonical = ctx.canonical_repo(repo);
            let listed = wt::run(
                "git",
                &[
                    "-C",
                    &canonical.to_string_lossy(),
                    "branch",
                    "--list",
                    "feat",
                ],
                None,
            )
            .unwrap();
            assert!(
                !listed.trim().is_empty(),
                "local branch `feat` should survive a forced `mt rm` for attached repo {repo}"
            );
        }
    }

    /// A single-branch clone with no `origin/HEAD` has no auto-detected
    /// default branch. Config `base` must still work as an escape hatch: the
    /// ancestry root is simply omitted rather than failing the whole attach.
    #[test]
    fn attach_without_resolvable_default_branch_falls_back_to_configured_base() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        for repo in ["r1", "r2"] {
            init_bare_repo_with_feat_no_origin_head(tmp.path(), &root.join(repo));
        }
        let ctx = Ctx {
            root: root.clone(),
            cfg: crate::config::Config::parse(
                r#"
base = "main"
[[repositories]]
name = "r1"
[[repositories]]
name = "r2"
"#,
            )
            .unwrap(),
        };

        run(
            &ctx,
            "feat",
            Vec::new(),
            false,
            false,
            false,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap();

        let manifest = Manifest::load(&ctx.task_dir("feat")).unwrap();
        assert_eq!(manifest.repos.len(), 2);
        for entry in &manifest.repos {
            assert_eq!(entry.ancestry, vec!["main".to_string()]);
        }
    }

    fn parse_ndjson(output: &[u8]) -> Vec<serde_json::Value> {
        std::str::from_utf8(output)
            .unwrap()
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn events_and_json_are_mutually_exclusive() {
        let err = crate::commands::new::validate_output_mode(true, true).unwrap_err();
        assert!(err
            .to_string()
            .contains("--json and --events cannot be used together"));
    }

    #[test]
    fn events_mode_emits_start_repo_phases_and_result() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        for repo in ["r1", "r2"] {
            init_bare_repo_with_feat(tmp.path(), &root.join(repo));
        }
        let ctx = Ctx {
            root: root.clone(),
            cfg: crate::config::Config::parse(
                r#"
[[repositories]]
name = "r1"
[[repositories]]
name = "r2"

[[hooks]]
on = "post-create"
scope = "once"
name = "check"
blocking = true
command = ["true"]
"#,
            )
            .unwrap(),
        };

        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let events_sink = EventSink::buffer();
        run_with_io(
            &ctx,
            "feat",
            Vec::new(),
            false,
            true,
            false,
            &mut output,
            &mut diagnostics,
            Some(Arc::clone(&events_sink)),
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap();
        copy_events_buffer_to_output(&events_sink, &mut output).unwrap();

        let lines = parse_ndjson(&output);
        assert_eq!(lines[0]["event"], "start");
        assert_eq!(lines[0]["task"], "feat");
        for repo in ["r1", "r2"] {
            assert!(lines
                .iter()
                .any(|v| v["event"] == "repo_start" && v["repo"] == repo));
            assert!(lines
                .iter()
                .any(|v| v["event"] == "repo_done" && v["repo"] == repo));
        }
        assert!(lines
            .iter()
            .any(|v| v["event"] == "phase" && v["phase"] == "hooks"));
        assert!(lines
            .iter()
            .any(|v| v["event"] == "phase" && v["phase"] == "done"));
        let result = lines.last().unwrap();
        assert_eq!(result["event"], "result");
        assert_eq!(result["task"], "feat");
        assert_eq!(result["repos"][0]["source"], "attach");
        assert_eq!(result["repos"][1]["source"], "attach");
    }

    /// Progress UI consumers (herdr plugin) animate on `repo_start`. Attach's
    /// resolve/fetch/preflight can take seconds, so those events must land
    /// *before* that work — otherwise the popup sits on blank Pending rows
    /// while `mt new` / `mt rm` already show `...`.
    #[test]
    fn events_mode_emits_start_and_repo_start_before_resolve_fails() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        for repo in ["r1", "r2"] {
            init_bare_repo_main_only(tmp.path(), &root.join(repo));
        }
        let ctx = Ctx {
            root: root.clone(),
            cfg: crate::config::Config::parse(
                r#"
[[repositories]]
name = "r1"
[[repositories]]
name = "r2"
"#,
            )
            .unwrap(),
        };

        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let events_sink = EventSink::buffer();
        let err = run_with_io(
            &ctx,
            "missing-branch",
            Vec::new(),
            false,
            true,
            false,
            &mut output,
            &mut diagnostics,
            Some(Arc::clone(&events_sink)),
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap_err();
        assert!(
            format!("{err:#}").contains("missing-branch"),
            "resolve should still fail when no repo has the branch: {err:#}"
        );
        copy_events_buffer_to_output(&events_sink, &mut output).unwrap();

        let lines = parse_ndjson(&output);
        assert!(
            !lines.is_empty(),
            "events must start before resolve fails so the UI can animate: {lines:?}"
        );
        assert_eq!(lines[0]["event"], "start");
        assert_eq!(lines[0]["task"], "missing-branch");
        for repo in ["r1", "r2"] {
            assert!(
                lines
                    .iter()
                    .any(|v| v["event"] == "repo_start" && v["repo"] == repo),
                "missing repo_start for {repo} before resolve failure: {lines:?}"
            );
        }
    }

    struct ControlledAttachOps {
        switch_failures: std::collections::BTreeMap<String, String>,
        removed: std::sync::Mutex<Vec<(String, String)>>,
    }

    impl AttachWorktreeOps for ControlledAttachOps {
        fn switch_existing(
            &self,
            canonical: &std::path::Path,
            _branch: &str,
            _worktree_path: &std::path::Path,
        ) -> Result<()> {
            let repo = canonical
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            if let Some(cause) = self.switch_failures.get(&repo) {
                return Err(anyhow::anyhow!(cause.clone()));
            }
            Ok(())
        }

        fn remove(&self, canonical: &std::path::Path, _branch: &str) -> Result<()> {
            let repo = canonical
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned();
            self.removed
                .lock()
                .unwrap()
                .push((repo, _branch.to_string()));
            Ok(())
        }
    }

    #[test]
    fn events_mode_failure_emits_failed_after_rollback() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().join("root");
        std::fs::create_dir_all(&root).unwrap();
        for repo in ["r1", "r2"] {
            init_bare_repo_with_feat(tmp.path(), &root.join(repo));
        }
        let ctx = Ctx {
            root: root.clone(),
            cfg: crate::config::Config::parse(
                r#"
[[repositories]]
name = "r1"
[[repositories]]
name = "r2"
"#,
            )
            .unwrap(),
        };
        let ops = ControlledAttachOps {
            switch_failures: [("r2".to_string(), "switch failed".to_string())]
                .into_iter()
                .collect(),
            removed: std::sync::Mutex::new(Vec::new()),
        };
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let events_sink = EventSink::buffer();

        let err = run_with_ops(
            &ctx,
            AttachRequest {
                task: "feat",
                specs: Vec::new(),
                json: false,
                events: true,
                wait_hooks: false,
            },
            AttachIo {
                output: &mut output,
                diagnostics: &mut diagnostics,
                events_sink: Some(Arc::clone(&events_sink)),
            },
            &ops,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap_err();
        copy_events_buffer_to_output(&events_sink, &mut output).unwrap();

        assert!(err.to_string().contains("failed attaching r2=feat"));
        assert_eq!(
            ops.removed.lock().unwrap().as_slice(),
            [("r1".to_string(), "feat".to_string())]
        );
        assert!(!ctx.task_dir("feat").exists());

        let lines = parse_ndjson(&output);
        assert!(lines
            .iter()
            .any(|v| v["event"] == "repo_start" && v["repo"] == "r1"));
        assert!(lines
            .iter()
            .any(|v| v["event"] == "repo_done" && v["repo"] == "r1"));
        assert!(lines
            .iter()
            .any(|v| v["event"] == "repo_failed" && v["repo"] == "r2"));
        assert!(lines.iter().any(|v| v["event"] == "failed"));
        assert!(!lines.iter().any(|v| v["event"] == "result"));
    }
}
