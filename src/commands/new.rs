use anyhow::{bail, Result};
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use crate::ancestry;
use crate::commands::{create_symlink, Ctx};
use crate::events::EventWriter;
use crate::manifest::Manifest;
use crate::wt;

trait WorktreeOps: Sync {
    fn switch_create(
        &self,
        repo_dir: &Path,
        branch: &str,
        base: &str,
        worktree_path: &Path,
    ) -> Result<()>;
    fn copy_ignored(&self, canonical_repo: &Path, branch: &str) -> Result<()>;
    fn remove(&self, repo_dir: &Path, branch: &str) -> Result<()>;
    /// The checked-out branch at `repo_dir`, or None when detached. Errors when
    /// `repo_dir` is not a git worktree.
    fn current_branch(&self, repo_dir: &Path) -> Result<Option<String>>;
    fn default_branch(&self, repo_dir: &Path) -> Result<String>;
}

struct RealWorktreeOps;

impl WorktreeOps for RealWorktreeOps {
    fn switch_create(
        &self,
        repo_dir: &Path,
        branch: &str,
        base: &str,
        worktree_path: &Path,
    ) -> Result<()> {
        wt::switch_create(repo_dir, branch, base, worktree_path)
    }

    fn copy_ignored(&self, canonical_repo: &Path, branch: &str) -> Result<()> {
        wt::copy_ignored(canonical_repo, branch)
    }

    fn remove(&self, repo_dir: &Path, branch: &str) -> Result<()> {
        wt::remove(repo_dir, branch, false)
    }

    fn current_branch(&self, repo_dir: &Path) -> Result<Option<String>> {
        wt::current_branch(repo_dir)
    }

    fn default_branch(&self, repo_dir: &Path) -> Result<String> {
        wt::default_branch(repo_dir)
    }
}

struct CreateOutcome {
    repo: String,
    result: Result<()>,
    warm_warning: Option<anyhow::Error>,
}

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

fn worker_count_for(ctx: &Ctx) -> usize {
    std::thread::available_parallelism()
        .map(std::num::NonZeroUsize::get)
        .unwrap_or(1)
        .min(ctx.cfg.repositories.len().max(1))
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

/// Each repo's base branch. Precedence, highest first:
///   1. explicit `--base`            (uniform across repos)
///   2. branch-off parent's per-repo branch (see [`resolve_repo_base`])
///   3. config `base`                (uniform, if set)
///   4. the repo's currently checked-out branch — fork off what the user is
///      actually working on (e.g. a feature branch), per repo.
///   5. the repo's own default branch, auto-detected — the fallback when the
///      canonical checkout is detached; handles differing defaults
///      (api=main, web=master) with no config.
///
/// A branch-off (2) deliberately outranks config `base` (3): the whole point of
/// running `mt new` from inside a tree is to fork that tree's work, and a
/// workspace-wide `base` would otherwise silently defeat it.
///
/// Auto-detect (2/4/5) runs before any worktree is created, so a repo with an
/// unresolvable base fails fast. A bad explicit `--base` (1) is caught later by
/// `wt switch --create`, which triggers the caller's rollback.
fn resolve_repo_bases(
    ctx: &Ctx,
    parent: Option<&str>,
    repos: &[String],
    base: Option<&str>,
    ops: &impl WorktreeOps,
) -> Result<Vec<(String, String)>> {
    let uniform = base.map(str::to_string).or_else(|| {
        if parent.is_some() {
            None
        } else {
            ctx.cfg.base.clone()
        }
    });
    let mut repo_bases = Vec::with_capacity(repos.len());
    for repo in repos {
        let resolved = match &uniform {
            Some(base) => base.clone(),
            None => resolve_repo_base(ctx, parent, repo, ops)?,
        };
        repo_bases.push((repo.clone(), resolved));
    }
    Ok(repo_bases)
}

/// One repo's base branch under precedence rules 2/4/5.
///
/// Branching off a parent task reads the branch checked out in that parent's
/// worktree for THIS repo — not the parent task name. A tree's branch only
/// equals its task name when `mt new` created it and nobody switched since, and
/// `mt attach` explicitly builds trees whose branches differ per repo
/// (`repo=branch`). Using the task name there names a branch that does not exist
/// in that repo, so `wt switch --create` fails and the whole task rolls back.
///
/// When the parent has no worktree for the repo (the new task's repo set was
/// widened past the parent's) or that worktree is detached, this falls through
/// to rules 4/5 against the canonical checkout, so a widened repo set still
/// resolves rather than failing outright.
fn resolve_repo_base(
    ctx: &Ctx,
    parent: Option<&str>,
    repo: &str,
    ops: &impl WorktreeOps,
) -> Result<String> {
    if let Some(parent) = parent {
        let parent_worktree = ctx.repo_worktree(parent, repo);
        if let Ok(Some(branch)) = ops.current_branch(&parent_worktree) {
            return Ok(branch);
        }
    }
    let canonical = ctx.canonical_repo(repo);
    match ops.current_branch(&canonical)? {
        Some(branch) => Ok(branch),
        None => ops.default_branch(&canonical),
    }
}

fn create_worktrees(
    ctx: &Ctx,
    task: &str,
    repo_bases: &[(String, String)],
    warm: bool,
    worker_count: usize,
    ops: &impl WorktreeOps,
    events: Option<&EventEmitter>,
) -> Vec<CreateOutcome> {
    let workers = worker_count.max(1).min(repo_bases.len());
    let next = AtomicUsize::new(0);
    let results = Mutex::new(
        std::iter::repeat_with(|| None)
            .take(repo_bases.len())
            .collect::<Vec<Option<CreateOutcome>>>(),
    );
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some((repo, base)) = repo_bases.get(index) else {
                    break;
                };
                if let Some(emitter) = events {
                    let _ = emitter.emit(&crate::events::repo_start(repo));
                }
                let result = ops.switch_create(
                    &ctx.canonical_repo(repo),
                    task,
                    base,
                    &ctx.repo_worktree(task, repo),
                );
                if let Some(emitter) = events {
                    match &result {
                        Ok(()) => {
                            let _ = emitter.emit(&crate::events::repo_done(repo));
                        }
                        Err(error) => {
                            let _ = emitter
                                .emit(&crate::events::repo_failed(repo, &format!("{error:#}")));
                        }
                    }
                }
                let warm_warning = if result.is_ok() && warm {
                    ops.copy_ignored(&ctx.canonical_repo(repo), task).err()
                } else {
                    None
                };
                results.lock().unwrap()[index] = Some(CreateOutcome {
                    repo: repo.clone(),
                    result,
                    warm_warning,
                });
            });
        }
    });
    results
        .into_inner()
        .unwrap()
        .into_iter()
        .map(Option::unwrap)
        .collect()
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

pub fn validate_output_mode(json: bool, events: bool) -> Result<()> {
    if json && events {
        anyhow::bail!("--json and --events cannot be used together");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
pub fn run(
    ctx: &Ctx,
    task: &str,
    repos: Vec<String>,
    base: Option<String>,
    json: bool,
    events: bool,
    wait_hooks: bool,
    bench: &mut crate::bench::Bench,
) -> Result<()> {
    if events {
        return run_with_io(
            ctx,
            task,
            repos,
            base,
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
        repos,
        base,
        json,
        events,
        wait_hooks,
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
        None,
        bench,
    )
}

struct NewRequest<'a> {
    task: &'a str,
    repos: Vec<String>,
    base: Option<String>,
    json: bool,
    events: bool,
    wait_hooks: bool,
}

struct NewIo<'a> {
    output: &'a mut dyn std::io::Write,
    diagnostics: &'a mut dyn std::io::Write,
    events_sink: Option<Arc<Mutex<EventSink>>>,
}

#[allow(clippy::too_many_arguments)]
fn run_with_io(
    ctx: &Ctx,
    task: &str,
    repos: Vec<String>,
    base: Option<String>,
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
        NewRequest {
            task,
            repos,
            base,
            json,
            events,
            wait_hooks,
        },
        NewIo {
            output,
            diagnostics,
            events_sink: events_sink.clone(),
        },
        worker_count_for(ctx),
        &RealWorktreeOps,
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
    request: NewRequest<'_>,
    io: NewIo<'_>,
    worker_count: usize,
    ops: &impl WorktreeOps,
    bench: &mut crate::bench::Bench,
) -> Result<()> {
    let NewRequest {
        task,
        repos,
        base,
        json,
        events,
        wait_hooks,
    } = request;
    let NewIo {
        output,
        diagnostics,
        events_sink,
    } = io;

    let events_emitter = events_sink
        .as_ref()
        .map(|sink| EventEmitter::new(Arc::clone(sink)));

    // Branch-off: when run from inside a parent task's tree, default the new
    // task's base to the parent's branch and its repo set to the parent's repos
    // (so the base branch exists in each). The new task's worktrees still land
    // at the flat sibling path `trees/<task>/<repo>` — never nested inside the
    // parent — so there's no worktree-in-worktree confusion. Explicit --base and
    // repo args override these defaults.
    let parent = std::env::current_dir()
        .ok()
        .and_then(|cwd| ctx.current_task_at(&cwd));
    if let Some(p) = &parent {
        if p == task {
            bail!("task `{task}` is the task you're already in");
        }
    }
    let parent_manifest = if let Some(p) = parent.as_deref() {
        let mut pm = Manifest::load(&ctx.task_dir(p)).ok();
        if let Some(ref mut m) = pm {
            if m.heal_ancestries(|repo| ops.default_branch(&ctx.canonical_repo(repo)))? {
                m.save(&ctx.task_dir(p))?;
            }
        }
        pm
    } else {
        None
    };

    let repos = if !repos.is_empty() {
        repos
    } else if let Some(pm) = &parent_manifest {
        pm.repos.iter().map(|r| r.name.clone()).collect()
    } else {
        let d: Vec<String> = ctx.cfg.defaults().into_iter().map(str::to_string).collect();
        if d.is_empty() {
            bail!("no default repositories; pass repos explicitly or set default = true");
        }
        d
    };

    for r in &repos {
        ctx.resolve_repo_name(r)?;
    }

    let repo_bases = resolve_repo_bases(ctx, parent.as_deref(), &repos, base.as_deref(), ops)?;
    if !json && !events {
        if let Some(p) = &parent {
            println!(
                "branching task `{task}` off `{p}` (repos: {})",
                repos.join(", ")
            );
        }
    }

    let task_dir = ctx.task_dir(task);
    if task_dir.exists() {
        bail!("task dir already exists: {}", task_dir.display());
    }
    // Create the task dir itself so the manifest (and, for a repo-less config,
    // everything downstream) has a home. Project-specific subdirs (build roots,
    // shared-cache parents) are NOT created here — those are driven entirely by
    // `[env]`/`[links]` config: a `[links]` entry's parent is created by the link
    // step below, keeping mt generic.
    std::fs::create_dir_all(&task_dir)?;

    if let Some(emitter) = &events_emitter {
        emitter.emit(&crate::events::start(task, &repos))?;
    }

    bench.mark("worktrees_start");
    let outcomes = create_worktrees(
        ctx,
        task,
        &repo_bases,
        ctx.cfg.warm_worktrees,
        worker_count,
        ops,
        events_emitter.as_ref(),
    );
    for outcome in &outcomes {
        if let Some(warning) = &outcome.warm_warning {
            let _ = writeln!(diagnostics, "(warm {} skipped: {warning})", outcome.repo);
        }
    }
    let failures: Vec<String> = outcomes
        .iter()
        .filter_map(|outcome| {
            outcome
                .result
                .as_ref()
                .err()
                .map(|error| format!("  {}: {error:#}", outcome.repo))
        })
        .collect();
    if !failures.is_empty() {
        for outcome in &outcomes {
            if outcome.result.is_ok() {
                let _ = ops.remove(&ctx.canonical_repo(&outcome.repo), task);
            }
        }
        let _ = std::fs::remove_dir_all(&task_dir);
        let error = format!(
            "failed creating worktrees:\n{}\nrolled back partial task `{task}`",
            failures.join("\n")
        );
        if let Some(emitter) = &events_emitter {
            emitter.emit(&crate::events::failed(&error))?;
        }
        bail!("{error}");
    }
    bench.mark("worktrees_done");

    // Shared-cache symlinks (e.g. web's downloads/ → a shared dir). Create the
    // target dir if missing, then link. Best-effort: a link failure warns but
    // doesn't abort — a missing link just means a cold cache for that path.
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
        || crate::hooks::has_nested_blocking_hooks(&ctx.cfg, &repos, wait_hooks)
    {
        bench.mark("hooks_blocking_start");
        if let Some(emitter) = &events_emitter {
            emitter.emit(&crate::events::phase("hooks"))?;
        }
        let emitter_for_hooks = events_emitter.clone();
        crate::hooks::run_hooks_blocking(
            ctx,
            task,
            &repos,
            &blocking_hooks,
            json || events,
            diagnostics,
            |event| emit_hook_event(emitter_for_hooks.as_ref(), &event),
        );
        let emitter_for_nested = events_emitter.clone();
        crate::hooks::run_nested_hooks_blocking(
            ctx,
            task,
            &repos,
            wait_hooks,
            json || events,
            diagnostics,
            |event| emit_hook_event(emitter_for_nested.as_ref(), &event),
        );
        bench.mark("hooks_blocking_done");
    }

    let repo_ancestries: Vec<(String, Vec<String>)> = repo_bases
        .iter()
        .map(|(name, fork_parent)| {
            let default = ops.default_branch(&ctx.canonical_repo(name)).ok();
            let parent_ancestry = parent_manifest
                .as_ref()
                .and_then(|pm| pm.repo(name))
                .map(|e| e.ancestry.as_slice())
                .unwrap_or(&[]);
            let ancestry =
                ancestry::build_ancestry(parent_ancestry, default.as_deref(), fork_parent);
            (name.clone(), ancestry)
        })
        .collect();

    let manifest = Manifest::new(task, repo_ancestries);
    manifest.save(&task_dir)?;

    let env = ctx.rendered_env(task);
    let out_repos: Vec<crate::json_out::NewRepo> = repo_bases
        .into_iter()
        .map(|(name, base)| crate::json_out::NewRepo {
            worktree: ctx
                .repo_worktree(task, &name)
                .to_string_lossy()
                .into_owned(),
            name,
            base,
            branch: task.to_string(),
            source: crate::manifest::RepoSource::New.as_str().to_string(),
        })
        .collect();
    let out = crate::json_out::NewOut {
        task: task.to_string(),
        task_dir: task_dir.to_string_lossy().into_owned(),
        root: ctx.root.to_string_lossy().into_owned(),
        repos: out_repos,
        env,
    };

    // Deferred hooks are detached only after the result is reported: the
    // caller sees a successful `new` regardless of whether the detach itself
    // succeeds, and a failed detach never delays or blocks the reported
    // result.
    bench.mark("result_ready");
    if events {
        if let Some(emitter) = &events_emitter {
            emitter.emit(&crate::events::phase("done"))?;
            emitter.emit(&crate::events::result(&out))?;
        }
        spawn_deferred_hooks_after_result(
            ctx,
            task,
            &repos,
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
            &repos,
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
    spawn_deferred_hooks_after_result(ctx, task, &repos, &deferred_hooks, wait_hooks, diagnostics);

    Ok(())
}

// Spawn the deferred (non-blocking) `post-create` hooks in a detached child,
// after the caller already has its result. Hooks are best-effort: `new` has
// already succeeded (worktrees created, manifest saved, result reported), so
// a spawn failure (e.g. an unresolvable `current_exe`) is diagnosed and
// swallowed rather than turning an otherwise-successful `new` into an error.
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
    use crate::config::Config;
    use anyhow::Context;
    use serde_json::Value;
    use std::collections::{BTreeMap, BTreeSet};
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Barrier, Mutex};

    struct FailingWriter;

    impl io::Write for FailingWriter {
        fn write(&mut self, _buf: &[u8]) -> io::Result<usize> {
            Err(io::Error::other("diagnostics unavailable"))
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct ControlledOps {
        active: AtomicUsize,
        max_active: AtomicUsize,
        barrier: Option<Barrier>,
        create_failures: BTreeMap<String, String>,
        warm_failures: BTreeSet<String>,
        completed: Mutex<Vec<String>>,
        removed: Mutex<Vec<String>>,
        /// repo path -> checked-out branch (None = detached). A path absent from
        /// the map is "not a git worktree" and makes `current_branch` error,
        /// which is how a parent tree lacking a repo is modelled.
        branches: BTreeMap<PathBuf, Option<String>>,
        default_branches: BTreeMap<PathBuf, String>,
    }

    impl ControlledOps {
        fn with_barrier(parties: usize) -> Self {
            Self {
                active: AtomicUsize::new(0),
                max_active: AtomicUsize::new(0),
                barrier: Some(Barrier::new(parties)),
                create_failures: BTreeMap::new(),
                warm_failures: BTreeSet::new(),
                completed: Mutex::new(Vec::new()),
                removed: Mutex::new(Vec::new()),
                branches: BTreeMap::new(),
                default_branches: BTreeMap::new(),
            }
        }

        /// Register `repo_dir` as a git worktree on `branch` (None = detached).
        fn with_branch(mut self, repo_dir: PathBuf, branch: Option<&str>) -> Self {
            self.branches.insert(repo_dir, branch.map(str::to_string));
            self
        }

        fn with_default_branch(mut self, repo_dir: PathBuf, branch: &str) -> Self {
            self.default_branches.insert(repo_dir, branch.to_string());
            self
        }

        fn failing_create(
            failures: impl IntoIterator<Item = (&'static str, &'static str)>,
            parties: usize,
        ) -> Self {
            Self {
                create_failures: failures
                    .into_iter()
                    .map(|(repo, cause)| (repo.to_string(), cause.to_string()))
                    .collect(),
                ..Self::with_barrier(parties)
            }
        }

        fn failing_warm(failures: impl IntoIterator<Item = &'static str>) -> Self {
            Self {
                warm_failures: failures.into_iter().map(str::to_string).collect(),
                ..Self::with_barrier(1)
            }
        }

        fn finished(&self, repo: &str) -> bool {
            self.completed
                .lock()
                .unwrap()
                .iter()
                .any(|done| done == repo)
        }

        fn release_workers(&self) {
            if let Some(barrier) = &self.barrier {
                barrier.wait();
            }
        }

        fn removed(&self) -> Vec<String> {
            self.removed.lock().unwrap().clone()
        }
    }

    impl WorktreeOps for ControlledOps {
        fn switch_create(
            &self,
            repo_dir: &Path,
            _branch: &str,
            _base: &str,
            _worktree_path: &Path,
        ) -> Result<()> {
            let repo = repo_dir.file_name().unwrap().to_string_lossy().into_owned();
            let active = self.active.fetch_add(1, Ordering::SeqCst) + 1;
            self.max_active.fetch_max(active, Ordering::SeqCst);
            if let Some(barrier) = &self.barrier {
                barrier.wait();
            }
            self.active.fetch_sub(1, Ordering::SeqCst);
            if let Some(cause) = self.create_failures.get(&repo) {
                return Err(anyhow::anyhow!(cause.clone()))
                    .with_context(|| format!("fixture operation for {repo}"));
            }
            self.completed.lock().unwrap().push(repo);
            Ok(())
        }

        fn copy_ignored(&self, repo_dir: &Path, _branch: &str) -> Result<()> {
            let repo = repo_dir.file_name().unwrap().to_string_lossy().into_owned();
            if self.warm_failures.contains(&repo) {
                bail!("warm {repo} failed")
            }
            Ok(())
        }

        fn remove(&self, repo_dir: &Path, _branch: &str) -> Result<()> {
            self.removed
                .lock()
                .unwrap()
                .push(repo_dir.file_name().unwrap().to_string_lossy().into_owned());
            Ok(())
        }

        fn current_branch(&self, repo_dir: &Path) -> Result<Option<String>> {
            match self.branches.get(repo_dir) {
                Some(branch) => Ok(branch.clone()),
                None => bail!("not a git worktree: {}", repo_dir.display()),
            }
        }

        fn default_branch(&self, repo_dir: &Path) -> Result<String> {
            self.default_branches
                .get(repo_dir)
                .cloned()
                .with_context(|| format!("no default branch for {}", repo_dir.display()))
        }
    }

    // --- base resolution (branch-off) ---

    fn repos(names: &[&str]) -> Vec<String> {
        names.iter().map(|n| n.to_string()).collect()
    }

    /// A branch-off must take each repo's base from that repo's own parent
    /// worktree. Using the parent TASK NAME uniformly (the pre-fix behaviour)
    /// names a branch that need not exist in every repo — an `mt attach` tree
    /// has per-repo branches by construction — and then `wt switch --create`
    /// fails and rolls the whole task back.
    #[test]
    fn branch_off_takes_each_repos_base_from_that_repos_parent_worktree() {
        let (ctx, _tmp) = test_ctx(&["api", "web"]);
        let ops = ControlledOps::with_barrier(1)
            .with_branch(ctx.repo_worktree("parent", "api"), Some("parent"))
            .with_branch(
                ctx.repo_worktree("parent", "web"),
                Some("pr-shift-left-integration"),
            );

        let bases =
            resolve_repo_bases(&ctx, Some("parent"), &repos(&["api", "web"]), None, &ops)
                .unwrap();

        assert_eq!(
            bases,
            vec![
                ("api".to_string(), "parent".to_string()),
                ("web".to_string(), "pr-shift-left-integration".to_string()),
            ],
            "web's base must be its parent worktree's branch, not the task name"
        );
    }

    /// The bug this whole fix exists for, in its original shape: no parent means
    /// no branch-off, and each repo falls back to its own canonical branch.
    #[test]
    fn without_a_parent_each_repo_falls_back_to_its_own_canonical_branch() {
        let (ctx, _tmp) = test_ctx(&["api", "web"]);
        let ops = ControlledOps::with_barrier(1)
            .with_branch(ctx.canonical_repo("api"), Some("main"))
            .with_branch(ctx.canonical_repo("web"), Some("master"));

        let bases = resolve_repo_bases(&ctx, None, &repos(&["api", "web"]), None, &ops).unwrap();

        assert_eq!(
            bases,
            vec![
                ("api".to_string(), "main".to_string()),
                ("web".to_string(), "master".to_string()),
            ]
        );
    }

    #[test]
    fn explicit_base_outranks_a_branch_off() {
        let (ctx, _tmp) = test_ctx(&["api"]);
        let ops = ControlledOps::with_barrier(1)
            .with_branch(ctx.repo_worktree("parent", "api"), Some("parent"));

        let bases = resolve_repo_bases(
            &ctx,
            Some("parent"),
            &repos(&["api"]),
            Some("release"),
            &ops,
        )
        .unwrap();

        assert_eq!(bases, vec![("api".to_string(), "release".to_string())]);
    }

    /// Precedence 2 over 3: a workspace-wide config `base` must not defeat an
    /// explicit branch-off, or running `mt new` from inside a tree would
    /// silently fork the wrong thing.
    #[test]
    fn branch_off_outranks_config_base() {
        let (mut ctx, _tmp) = test_ctx(&["api"]);
        ctx.cfg.base = Some("main".into());
        let ops = ControlledOps::with_barrier(1)
            .with_branch(ctx.repo_worktree("parent", "api"), Some("feature"));

        let bases =
            resolve_repo_bases(&ctx, Some("parent"), &repos(&["api"]), None, &ops).unwrap();

        assert_eq!(bases, vec![("api".to_string(), "feature".to_string())]);
        // And with no parent, config base still applies.
        let bases = resolve_repo_bases(&ctx, None, &repos(&["api"]), None, &ops).unwrap();
        assert_eq!(bases, vec![("api".to_string(), "main".to_string())]);
    }

    /// Widening the repo set past the parent's: the parent has no worktree for
    /// `worker`, so that repo falls through to its canonical branch instead of
    /// failing the whole task.
    #[test]
    fn branch_off_falls_back_for_a_repo_the_parent_lacks() {
        let (ctx, _tmp) = test_ctx(&["api", "worker"]);
        let ops = ControlledOps::with_barrier(1)
            .with_branch(ctx.repo_worktree("parent", "api"), Some("parent"))
            .with_branch(ctx.canonical_repo("worker"), Some("master"));

        let bases = resolve_repo_bases(
            &ctx,
            Some("parent"),
            &repos(&["api", "worker"]),
            None,
            &ops,
        )
        .unwrap();

        assert_eq!(
            bases,
            vec![
                ("api".to_string(), "parent".to_string()),
                ("worker".to_string(), "master".to_string()),
            ]
        );
    }

    /// A detached parent worktree is not a usable base; fall through to the
    /// canonical checkout rather than passing an empty branch name to `wt`.
    #[test]
    fn detached_parent_worktree_falls_back_to_canonical() {
        let (ctx, _tmp) = test_ctx(&["api"]);
        let ops = ControlledOps::with_barrier(1)
            .with_branch(ctx.repo_worktree("parent", "api"), None)
            .with_branch(ctx.canonical_repo("api"), Some("main"));

        let bases =
            resolve_repo_bases(&ctx, Some("parent"), &repos(&["api"]), None, &ops).unwrap();

        assert_eq!(bases, vec![("api".to_string(), "main".to_string())]);
    }

    /// Rule 5: detached canonical checkout falls back to the auto-detected
    /// default branch, which may differ per repo.
    #[test]
    fn detached_canonical_checkout_uses_the_repos_default_branch() {
        let (ctx, _tmp) = test_ctx(&["web"]);
        let ops = ControlledOps::with_barrier(1)
            .with_branch(ctx.canonical_repo("web"), None)
            .with_default_branch(ctx.canonical_repo("web"), "master");

        let bases = resolve_repo_bases(&ctx, None, &repos(&["web"]), None, &ops).unwrap();

        assert_eq!(bases, vec![("web".to_string(), "master".to_string())]);
    }

    fn test_ctx(repos: &[&str]) -> (Ctx, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::parse(
            &repos
                .iter()
                .map(|repo| format!("[[repositories]]\nname = {repo:?}\n"))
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

    fn warm_test_ctx(repos: &[&str]) -> (Ctx, tempfile::TempDir) {
        let (mut ctx, tmp) = test_ctx(repos);
        ctx.cfg.warm_worktrees = true;
        (ctx, tmp)
    }

    fn ops_with_repo_defaults(ctx: &Ctx, ops: ControlledOps, branch: &str) -> ControlledOps {
        let mut ops = ops;
        for repo in ctx.cfg.catalog() {
            let canonical = ctx.canonical_repo(repo);
            ops = ops
                .with_default_branch(canonical.clone(), branch)
                .with_branch(canonical, Some(branch));
        }
        ops
    }

    #[test]
    fn json_command_emits_only_json_with_absolute_paths_and_isolates_hook_output() {
        let (ctx, _tmp) = ctx_with_hooks(
            r#"[[hooks]]
on = "post-create"
scope = "once"
blocking = true
command = ["/bin/sh", "-c", "printf hook-noise"]
"#,
        );
        let ops = ops_with_repo_defaults(&ctx, ControlledOps::with_barrier(1), "main");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();

        run_with_ops(
            &ctx,
            NewRequest {
                task: "task",
                repos: vec![],
                base: Some("main".into()),
                json: true,
                events: false,
                wait_hooks: false,
            },
            NewIo {
                output: &mut output,
                diagnostics: &mut diagnostics,
                events_sink: None,
            },
            1,
            &ops,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap();

        let value: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(value["task"], "task");
        assert!(std::path::Path::new(value["root"].as_str().unwrap()).is_absolute());
        assert!(std::path::Path::new(value["task_dir"].as_str().unwrap()).is_absolute());
        assert!(!String::from_utf8_lossy(&output).contains("hook-noise"));
        assert_eq!(diagnostics, b"hook-noise");
    }

    #[test]
    fn independent_worktree_creates_overlap_and_results_keep_repo_order() {
        let (ctx, _tmp) = test_ctx(&["slow", "fast"]);
        let ops = ControlledOps::with_barrier(2);

        let outcomes = create_worktrees(
            &ctx,
            "task",
            &[
                ("slow".into(), "main".into()),
                ("fast".into(), "master".into()),
            ],
            false,
            2,
            &ops,
            None,
        );

        assert!(ops.max_active.load(Ordering::SeqCst) >= 2);
        assert_eq!(
            outcomes
                .iter()
                .map(|outcome| outcome.repo.as_str())
                .collect::<Vec<_>>(),
            ["slow", "fast"]
        );
    }

    #[test]
    fn worktree_creates_do_not_exceed_worker_count() {
        let (ctx, _tmp) = test_ctx(&["one", "two", "three", "four"]);
        let ops = ControlledOps::with_barrier(2);

        create_worktrees(
            &ctx,
            "task",
            &[
                ("one".into(), "main".into()),
                ("two".into(), "main".into()),
                ("three".into(), "main".into()),
                ("four".into(), "main".into()),
            ],
            false,
            2,
            &ops,
            None,
        );

        assert!(ops.max_active.load(Ordering::SeqCst) <= 2);
    }

    #[test]
    fn failures_wait_for_all_workers_roll_back_successes_and_report_all_causes_in_order() {
        let (ctx, tmp) = test_ctx(&["alpha", "beta", "gamma"]);
        let ops = ops_with_repo_defaults(
            &ctx,
            ControlledOps::failing_create(
                [
                    ("alpha", "injected alpha root cause"),
                    ("gamma", "injected gamma root cause"),
                ],
                3,
            ),
            "main",
        );

        let error = run_with_ops(
            &ctx,
            NewRequest {
                task: "task",
                repos: vec![],
                base: Some("main".into()),
                json: true,
                events: false,
                wait_hooks: false,
            },
            NewIo {
                output: &mut Vec::new(),
                diagnostics: &mut Vec::new(),
                events_sink: None,
            },
            3,
            &ops,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap_err();

        assert_eq!(ops.max_active.load(Ordering::SeqCst), 3);
        assert!(ops.finished("beta"));
        assert_eq!(ops.removed(), ["beta"]);
        assert!(!tmp.path().join("trees/task").exists());
        assert_eq!(
            error.to_string(),
            "failed creating worktrees:\n  alpha: fixture operation for alpha: injected alpha root cause\n  gamma: fixture operation for gamma: injected gamma root cause\nrolled back partial task `task`"
        );
    }

    #[test]
    fn warm_warnings_are_emitted_in_configured_repository_order() {
        let (ctx, _tmp) = warm_test_ctx(&["first", "second"]);
        let ops = ops_with_repo_defaults(
            &ctx,
            ControlledOps::failing_warm(["first", "second"]),
            "main",
        );
        let mut diagnostics = Vec::new();

        run_with_ops(
            &ctx,
            NewRequest {
                task: "task",
                repos: vec![],
                base: Some("main".into()),
                json: true,
                events: false,
                wait_hooks: false,
            },
            NewIo {
                output: &mut Vec::new(),
                diagnostics: &mut diagnostics,
                events_sink: None,
            },
            2,
            &ops,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap();

        assert_eq!(
            String::from_utf8(diagnostics).unwrap(),
            "(warm first skipped: warm first failed)\n(warm second skipped: warm second failed)\n"
        );
    }

    #[test]
    fn diagnostics_failure_does_not_prevent_create_failure_rollback() {
        let (ctx, tmp) = warm_test_ctx(&["failed", "completed"]);
        let ops = ops_with_repo_defaults(
            &ctx,
            ControlledOps {
                create_failures: [("failed".to_string(), "failed".to_string())]
                    .into_iter()
                    .collect(),
                warm_failures: ["completed".to_string()].into_iter().collect(),
                ..ControlledOps::with_barrier(1)
            },
            "main",
        );

        let error = run_with_ops(
            &ctx,
            NewRequest {
                task: "task",
                repos: vec![],
                base: Some("main".into()),
                json: true,
                events: false,
                wait_hooks: false,
            },
            NewIo {
                output: &mut Vec::new(),
                diagnostics: &mut FailingWriter,
                events_sink: None,
            },
            2,
            &ops,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap_err();

        assert_eq!(ops.removed(), ["completed"]);
        assert!(!tmp.path().join("trees/task").exists());
        assert!(error.to_string().contains("failed"));
    }

    fn parse_ndjson(output: &[u8]) -> Vec<Value> {
        std::str::from_utf8(output)
            .unwrap()
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn bare_new_errors_when_no_default_repositories() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg: Config::parse(
                r#"
[[repositories]]
name = "worker"
default = false
"#,
            )
            .unwrap(),
        };
        let err = run_with_io(
            &ctx,
            "task",
            vec![],
            None,
            false,
            false,
            false,
            &mut Vec::new(),
            &mut Vec::new(),
            None,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("no default repositories"), "{err}");
    }

    #[test]
    fn events_mode_emits_start_phases_and_result_with_default_repo() {
        let (ctx, _tmp) = test_ctx(&["_unused"]);
        let ops = ops_with_repo_defaults(&ctx, ControlledOps::with_barrier(1), "main");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let events_sink = EventSink::buffer();
        run_with_ops(
            &ctx,
            NewRequest {
                task: "task",
                repos: vec![],
                base: Some("main".into()),
                json: false,
                events: true,
                wait_hooks: false,
            },
            NewIo {
                output: &mut output,
                diagnostics: &mut diagnostics,
                events_sink: Some(Arc::clone(&events_sink)),
            },
            1,
            &ops,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap();
        copy_events_buffer_to_output(&events_sink, &mut output).unwrap();
        let lines = parse_ndjson(&output);
        assert_eq!(lines[0]["event"], "start");
        assert!(lines
            .iter()
            .any(|v| v["event"] == "phase" && v["phase"] == "done"));
        let result = lines.last().unwrap();
        assert_eq!(result["event"], "result");
        assert_eq!(result["task"], "task");
    }

    #[test]
    fn events_mode_emits_repo_start_and_done_per_repo() {
        let (ctx, _tmp) = test_ctx(&["a", "b"]);
        let ops = ops_with_repo_defaults(&ctx, ControlledOps::with_barrier(2), "main");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();

        let events_sink = EventSink::buffer();
        run_with_ops(
            &ctx,
            NewRequest {
                task: "task",
                repos: vec![],
                base: Some("main".into()),
                json: false,
                events: true,
                wait_hooks: false,
            },
            NewIo {
                output: &mut output,
                diagnostics: &mut diagnostics,
                events_sink: Some(Arc::clone(&events_sink)),
            },
            2,
            &ops,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap();
        copy_events_buffer_to_output(&events_sink, &mut output).unwrap();

        let lines = parse_ndjson(&output);
        for repo in ["a", "b"] {
            assert!(lines
                .iter()
                .any(|v| v["event"] == "repo_start" && v["repo"] == repo));
            assert!(lines
                .iter()
                .any(|v| v["event"] == "repo_done" && v["repo"] == repo));
        }
        assert_eq!(lines.last().unwrap()["event"], "result");
    }

    #[test]
    fn events_mode_emits_repo_start_before_workers_complete() {
        use std::time::{Duration, Instant};

        let (ctx, _tmp) = test_ctx(&["slow", "fast"]);
        let ops = ops_with_repo_defaults(&ctx, ControlledOps::with_barrier(3), "main");
        let events_sink = EventSink::buffer();
        std::thread::scope(|scope| {
            let poll_sink = Arc::clone(&events_sink);
            scope.spawn(|| {
                run_with_ops(
                    &ctx,
                    NewRequest {
                        task: "task",
                        repos: vec![],
                        base: Some("main".into()),
                        json: false,
                        events: true,
                        wait_hooks: false,
                    },
                    NewIo {
                        output: &mut Vec::new(),
                        diagnostics: &mut Vec::new(),
                        events_sink: Some(events_sink),
                    },
                    2,
                    &ops,
                    &mut crate::bench::Bench::disabled(),
                )
                .unwrap();
            });

            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                let bytes = poll_sink.lock().unwrap().bytes().to_vec();
                if bytes
                    .windows(b"repo_start".len())
                    .any(|w| w == b"repo_start")
                {
                    assert!(!ops.finished("slow"));
                    assert!(!ops.finished("fast"));
                    ops.release_workers();
                    break;
                }
                if Instant::now() > deadline {
                    panic!("timed out waiting for repo_start event");
                }
                std::thread::sleep(Duration::from_millis(5));
            }
        });
    }

    #[test]
    fn events_mode_failure_emits_repo_failed_and_failed_without_result() {
        let (ctx, tmp) = test_ctx(&["good", "bad"]);
        let ops = ops_with_repo_defaults(
            &ctx,
            ControlledOps::failing_create([("bad", "create failed")], 2),
            "main",
        );
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();

        let events_sink = EventSink::buffer();
        let err = run_with_ops(
            &ctx,
            NewRequest {
                task: "task",
                repos: vec![],
                base: Some("main".into()),
                json: false,
                events: true,
                wait_hooks: false,
            },
            NewIo {
                output: &mut output,
                diagnostics: &mut diagnostics,
                events_sink: Some(Arc::clone(&events_sink)),
            },
            2,
            &ops,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap_err();
        copy_events_buffer_to_output(&events_sink, &mut output).unwrap();

        assert!(err.to_string().contains("failed creating worktrees"));
        assert!(!tmp.path().join("trees/task").exists());

        let lines = parse_ndjson(&output);
        assert!(lines
            .iter()
            .any(|v| v["event"] == "repo_failed" && v["repo"] == "bad"));
        assert!(lines.iter().any(|v| v["event"] == "failed"));
        assert!(!lines.iter().any(|v| v["event"] == "result"));
    }

    fn ctx_with_hooks(hooks_toml: &str) -> (Ctx, tempfile::TempDir) {
        let tmp = tempfile::tempdir().unwrap();
        let cfg = Config::parse(&format!(
            "[[repositories]]\nname = \"_unused\"\n{hooks_toml}"
        ))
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
    fn events_mode_emits_hook_start_and_done_before_result_for_a_blocking_hook() {
        let (ctx, _tmp) = ctx_with_hooks(
            r#"[[hooks]]
on = "post-create"
scope = "once"
name = "check"
blocking = true
command = ["true"]
"#,
        );
        let ops = ops_with_repo_defaults(&ctx, ControlledOps::with_barrier(1), "main");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let events_sink = EventSink::buffer();

        run_with_ops(
            &ctx,
            NewRequest {
                task: "task",
                repos: vec![],
                base: Some("main".into()),
                json: false,
                events: true,
                wait_hooks: false,
            },
            NewIo {
                output: &mut output,
                diagnostics: &mut diagnostics,
                events_sink: Some(Arc::clone(&events_sink)),
            },
            1,
            &ops,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap();
        copy_events_buffer_to_output(&events_sink, &mut output).unwrap();

        let lines = parse_ndjson(&output);
        assert!(lines
            .iter()
            .any(|v| v["event"] == "phase" && v["phase"] == "hooks"));
        let start_idx = lines
            .iter()
            .position(|v| v["event"] == "hook_start" && v["hook"] == "check")
            .expect("hook_start for `check`");
        let done_idx = lines
            .iter()
            .position(|v| v["event"] == "hook_done" && v["hook"] == "check")
            .expect("hook_done for `check`");
        let result_idx = lines
            .iter()
            .position(|v| v["event"] == "result")
            .expect("result event");
        assert!(start_idx < done_idx, "hook_start must precede hook_done");
        assert!(
            done_idx < result_idx,
            "blocking hooks must finish before result"
        );
    }

    #[test]
    fn deferred_hook_does_not_block_new_from_returning() {
        let (ctx, _tmp) = ctx_with_hooks(
            r#"[[hooks]]
on = "post-create"
scope = "once"
name = "slow"
command = ["/bin/sh", "-c", "sleep 2"]
"#,
        );
        let ops = ops_with_repo_defaults(&ctx, ControlledOps::with_barrier(1), "main");
        let mut output = Vec::new();
        let mut diagnostics = Vec::new();
        let events_sink = EventSink::buffer();

        let started = std::time::Instant::now();
        run_with_ops(
            &ctx,
            NewRequest {
                task: "task",
                repos: vec![],
                base: Some("main".into()),
                json: false,
                events: true,
                wait_hooks: false,
            },
            NewIo {
                output: &mut output,
                diagnostics: &mut diagnostics,
                events_sink: Some(Arc::clone(&events_sink)),
            },
            1,
            &ops,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap();
        copy_events_buffer_to_output(&events_sink, &mut output).unwrap();
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "a deferred (non-blocking) hook must not delay `new`'s return"
        );

        let lines = parse_ndjson(&output);
        assert!(
            !lines.iter().any(|v| v["event"] == "hook_start"),
            "deferred hooks never appear on the blocking --events stream"
        );
        assert!(
            !lines
                .iter()
                .any(|v| v["event"] == "phase" && v["phase"] == "hooks"),
            "no blocking hooks means the hooks phase never begins"
        );
        assert!(lines.iter().any(|v| v["event"] == "result"));
    }

    #[test]
    fn nested_new_appends_parent_branch_to_ancestry() {
        let (ctx, _tmp) = test_ctx(&["api"]);
        let parent = "parent";
        let child = "child";

        let parent_dir = ctx.task_dir(parent);
        std::fs::create_dir_all(&parent_dir).unwrap();
        Manifest::new(parent, vec![("api".into(), vec!["main".into()])])
            .save(&parent_dir)
            .unwrap();

        let parent_wtree = ctx.repo_worktree(parent, "api");
        std::fs::create_dir_all(&parent_wtree).unwrap();

        let ops = ops_with_repo_defaults(
            &ctx,
            ControlledOps::with_barrier(1)
                .with_branch(ctx.repo_worktree(parent, "api"), Some("parent")),
            "main",
        );

        let prev_cwd = std::env::current_dir().unwrap();
        std::env::set_current_dir(&parent_wtree).unwrap();
        let result = run_with_ops(
            &ctx,
            NewRequest {
                task: child,
                repos: vec!["api".into()],
                base: None,
                json: true,
                events: false,
                wait_hooks: false,
            },
            NewIo {
                output: &mut Vec::new(),
                diagnostics: &mut Vec::new(),
                events_sink: None,
            },
            1,
            &ops,
            &mut crate::bench::Bench::disabled(),
        );
        std::env::set_current_dir(&prev_cwd).unwrap();
        result.unwrap();

        let child_manifest = Manifest::load(&ctx.task_dir(child)).unwrap();
        assert_eq!(
            child_manifest.repo("api").unwrap().ancestry,
            vec!["main".to_string(), "parent".to_string()]
        );
    }

    #[test]
    fn explicit_base_keeps_default_branch_first_in_ancestry() {
        let (ctx, _tmp) = test_ctx(&["web"]);
        let ops = ControlledOps::with_barrier(1)
            .with_branch(ctx.canonical_repo("web"), Some("master"))
            .with_default_branch(ctx.canonical_repo("web"), "master");

        run_with_ops(
            &ctx,
            NewRequest {
                task: "task",
                repos: vec!["web".into()],
                base: Some("pr-shift-left-integration".into()),
                json: true,
                events: false,
                wait_hooks: false,
            },
            NewIo {
                output: &mut Vec::new(),
                diagnostics: &mut Vec::new(),
                events_sink: None,
            },
            1,
            &ops,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap();

        let manifest = Manifest::load(&ctx.task_dir("task")).unwrap();
        assert_eq!(
            manifest.repo("web").unwrap().ancestry,
            vec![
                "master".to_string(),
                "pr-shift-left-integration".to_string()
            ]
        );
    }

    /// A repo with no `origin/HEAD` (e.g. a single-branch clone) has no
    /// resolvable default. `--base` must still work as an escape hatch: the
    /// ancestry root is simply omitted rather than failing the whole task.
    #[test]
    fn explicit_base_without_resolvable_default_omits_ancestry_root() {
        let (ctx, _tmp) = test_ctx(&["web"]);
        let ops =
            ControlledOps::with_barrier(1).with_branch(ctx.canonical_repo("web"), Some("master"));

        run_with_ops(
            &ctx,
            NewRequest {
                task: "task",
                repos: vec!["web".into()],
                base: Some("pr-shift-left-integration".into()),
                json: true,
                events: false,
                wait_hooks: false,
            },
            NewIo {
                output: &mut Vec::new(),
                diagnostics: &mut Vec::new(),
                events_sink: None,
            },
            1,
            &ops,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap();

        let manifest = Manifest::load(&ctx.task_dir("task")).unwrap();
        assert_eq!(
            manifest.repo("web").unwrap().ancestry,
            vec!["pr-shift-left-integration".to_string()]
        );
    }

    #[test]
    fn json_and_events_rejected_before_creating_task_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg: Config::parse("[[repositories]]\nname = \"_unused\"\ndefault = false\n").unwrap(),
        };
        let err = validate_output_mode(true, true).unwrap_err();
        assert_eq!(
            err.to_string(),
            "--json and --events cannot be used together"
        );
        assert!(!tmp.path().join("trees/task").exists());
        let _ = ctx;
    }
}
