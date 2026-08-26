use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use anyhow::{bail, Context, Result};

use crate::commands::Ctx;
use crate::manifest::{Manifest, RepoSource};
use crate::wt;

pub struct RmOptions {
    pub yes: bool,
    pub force: bool,
    pub check: bool,
    pub json: bool,
    pub events: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Confirm {
    No,
    Yes,
    Force,
}

pub fn run(
    ctx: &Ctx,
    task: &str,
    opts: RmOptions,
    bench: &mut crate::bench::Bench,
) -> Result<()> {
    crate::commands::new::validate_output_mode(opts.json, opts.events)?;

    if opts.check {
        return run_check(ctx, task, opts.json, opts.events, bench);
    }

    let task_dir = ctx.task_dir(task);
    run_gated(
        ctx,
        task,
        &task_dir,
        opts,
        &mut std::io::stdout(),
        bench,
        || confirm(ctx, task, &task_dir),
    )
}

// Split out of `run` so tests can inject a fake `confirm` and drive the real
// removal loop against real `wt`/git without a terminal — otherwise the
// `resolve_gate` result is only ever consumed by production code, and a
// mutation at that one consumption site (e.g. discarding the escalated
// `force`, or dropping the abort-on-`None` arm) has no test that fails.
// `machine_out` carries the `--events` stream and the `--json` body so both
// machine contracts can be asserted from a test without capturing the real
// stdout; the human prose stays on `println!`.
#[allow(clippy::too_many_arguments)]
fn run_gated(
    ctx: &Ctx,
    task: &str,
    task_dir: &Path,
    opts: RmOptions,
    machine_out: &mut dyn Write,
    bench: &mut crate::bench::Bench,
    confirm: impl FnOnce() -> Result<Confirm>,
) -> Result<()> {
    if !task_dir.join(".mt.toml").is_file() {
        bail!("no such task `{task}` under {}", ctx.trees_dir().display());
    }

    // Are we standing inside the tree we're about to remove? Removal still works
    // (the dir is deleted out from under the shell), but the shell's cwd is then
    // gone, so we warn the user to cd out afterward.
    let inside = std::env::current_dir()
        .map(|cwd| cwd.starts_with(task_dir))
        .unwrap_or(false);

    let force = match resolve_gate(opts.yes, opts.events, opts.json, opts.force, confirm)? {
        None => {
            println!("aborted");
            return Ok(());
        }
        Some(resolved) => resolved,
    };

    let m = Manifest::load(task_dir)?;
    let mut emitter = opts
        .events
        .then(|| crate::events::EventWriter::new(&mut *machine_out));
    if let Some(emitter) = emitter.as_mut() {
        let names: Vec<String> = m.repos.iter().map(|r| r.name.clone()).collect();
        emitter.emit(&crate::events::start(task, &names))?;
    }

    bench.mark("worktrees_start");
    // Idempotent per repo: `wt remove` the worktree if it still exists, then
    // delete the local branch (a no-op if already gone) — but only when mt
    // created that branch itself. `wt remove` leaves the branch behind when
    // it isn't merged into the repo's default branch — which a task off a
    // feature branch never is — so mt deletes the branch itself, otherwise
    // recreating the task fails with "branch already exists". An attached
    // branch is owned by whoever created it outside mt, so `rm` must never
    // delete it. Doing both under one existence-tolerant loop means a retry
    // after a partial removal finishes cleanup instead of bailing.
    let mut failures = 0;
    for r in &m.repos {
        let name = &r.name;
        let branch = r.branch_name(task);
        let canonical = ctx.canonical_repo(name);
        if let Some(emitter) = emitter.as_mut() {
            emitter.emit(&crate::events::repo_start(name))?;
        }
        if ctx.repo_worktree(task, name).exists() {
            if let Err(e) = wt::remove(&canonical, branch, force) {
                let message = format!("{e:#}");
                eprintln!("warning: `wt remove` for {name} failed: {e}");
                if let Some(emitter) = emitter.as_mut() {
                    emitter.emit(&crate::events::repo_failed(name, &message))?;
                }
                failures += 1;
                // Leave the branch alone if the worktree removal failed — the
                // branch may still be checked out in the lingering worktree.
                continue;
            }
        }
        if should_delete_local_branch(r.source) {
            if let Err(e) = wt::delete_branch(&canonical, branch) {
                let message = format!("{e:#}");
                eprintln!("warning: deleting branch `{branch}` in {name} failed: {e}");
                if let Some(emitter) = emitter.as_mut() {
                    emitter.emit(&crate::events::repo_failed(name, &message))?;
                }
                failures += 1;
                continue;
            }
        }
        if let Some(emitter) = emitter.as_mut() {
            emitter.emit(&crate::events::repo_done(name))?;
        }
    }
    bench.mark("worktrees_done");

    if failures > 0 {
        let message = format!(
            "{failures} cleanup step(s) failed; leaving {} in place",
            task_dir.display()
        );
        if let Some(emitter) = emitter.as_mut() {
            emitter.emit(&crate::events::failed(&message))?;
        }
        bail!(message);
    }

    if task_dir.exists() {
        remove_task_dir(task_dir)?;
    }
    // `--events` and `--json` are both machine contracts and carry the same
    // body; only the framing differs. Bare `mt rm` keeps its prose.
    bench.mark("result_ready");
    if opts.events || opts.json {
        let body = crate::json_out::NewOut {
            task: task.to_string(),
            task_dir: task_dir.display().to_string(),
            root: ctx.root.display().to_string(),
            repos: Vec::new(),
            env: Default::default(),
        };
        match emitter.as_mut() {
            Some(emitter) => emitter.emit(&crate::events::result(&body))?,
            None => crate::json_out::write(machine_out, &body)?,
        }
    } else {
        println!("removed task `{task}`");
    }
    if inside && !opts.events && !opts.json {
        println!(
            "note: your shell is still in the deleted tree — cd out (e.g. `cd {}`)",
            ctx.root.display()
        );
    }

    Ok(())
}

fn run_check(
    ctx: &Ctx,
    task: &str,
    json: bool,
    events: bool,
    bench: &mut crate::bench::Bench,
) -> Result<()> {
    bench.mark("check_start");
    let check = crate::commands::rm_check::check_task(
        ctx,
        task,
        &crate::commands::rm_check::GitStatusProbe,
    )?;
    bench.mark("check_done");
    let body = crate::json_out::rm_check_out(&check);

    bench.mark("result_ready");
    if events {
        let names: Vec<String> = check.repos.iter().map(|r| r.name.clone()).collect();
        let mut emitter = crate::events::EventWriter::new(std::io::stdout());
        emitter.emit(&crate::events::check_start(task, &names))?;
        for repo in &body.repos {
            emitter.emit(&crate::events::repo_checked(repo))?;
        }
        emitter.emit(&crate::events::check_result(&body))?;
        return Ok(());
    }
    if json {
        let mut out = std::io::stdout();
        serde_json::to_writer(&mut out, &body)?;
        out.write_all(b"\n")?;
        return Ok(());
    }
    print!("{}", render_blockers(&check));
    Ok(())
}

/// Human-readable blocker summary, shared by bare `mt rm --check` and the
/// interactive prompt.
pub(crate) fn render_blockers(check: &crate::commands::rm_check::TaskCheck) -> String {
    if !check.blocked {
        return format!("task `{}` is clean\n", check.task);
    }
    // "unsaved work" rather than "uncommitted changes": a repo can be blocked
    // purely by committed-but-unpushed commits, for which the old wording was
    // simply false.
    let mut text = format!("task `{}` has unsaved work:\n", check.task);
    for repo in check.repos.iter().filter(|repo| repo.blocked) {
        match &repo.error {
            Some(error) => text.push_str(&format!("  {}  unreadable ({error})\n", repo.name)),
            None => text.push_str(&format!(
                "  {}  {}\n",
                repo.name,
                describe_counts(repo.untracked, repo.modified, repo.staged, repo.unpushed)
            )),
        }
    }
    text
}

fn describe_counts(untracked: u64, modified: u64, staged: u64, unpushed: u64) -> String {
    let mut parts = Vec::new();
    // Unpushed commits lead: they are the most valuable thing at stake (real
    // committed work) and the least visible, since no `git status` shows them.
    if unpushed > 0 {
        parts.push(format!(
            "{} unpushed commit{}",
            abbreviate(unpushed),
            if unpushed == 1 { "" } else { "s" }
        ));
    }
    if untracked > 0 {
        parts.push(format!("{} untracked", abbreviate(untracked)));
    }
    if modified > 0 {
        parts.push(format!("{} modified", abbreviate(modified)));
    }
    if staged > 0 {
        parts.push(format!("{} staged", abbreviate(staged)));
    }
    parts.join(", ")
}

/// The consequence line on the force gate, naming each class of loss against
/// the repos it actually applies to. Lumping both under "discards uncommitted
/// changes" understated the damage: deleting a branch with unpushed commits
/// throws away committed work, which is a different (and worse-sounding) thing
/// than discarding edits, and users reasonably read "uncommitted" as excluding
/// it.
pub(crate) fn describe_force_consequence(check: &crate::commands::rm_check::TaskCheck) -> String {
    let names = |select: fn(&crate::commands::rm_check::RepoCheck) -> bool| -> Vec<&str> {
        check
            .repos
            .iter()
            .filter(|repo| repo.blocked && select(repo))
            .map(|repo| repo.name.as_str())
            .collect()
    };
    let unpushed = names(|repo| repo.unpushed > 0);
    let dirty = names(|repo| repo.untracked + repo.modified + repo.staged > 0);
    // A repo blocked only by an unreadable probe belongs to neither class, but
    // force still removes it, so it must not vanish from the warning.
    let unreadable = names(|repo| {
        repo.error.is_some() && repo.unpushed + repo.untracked + repo.modified + repo.staged == 0
    });

    let mut clauses = Vec::new();
    if !unpushed.is_empty() {
        let total: u64 = check
            .repos
            .iter()
            .filter(|repo| repo.blocked)
            .map(|repo| repo.unpushed)
            .sum();
        clauses.push(format!(
            "deletes branch{} with {} unpushed commit{} in {}",
            if unpushed.len() == 1 { "" } else { "es" },
            abbreviate(total),
            if total == 1 { "" } else { "s" },
            unpushed.join(", ")
        ));
    }
    if !dirty.is_empty() {
        clauses.push(format!(
            "discards uncommitted changes in {}",
            dirty.join(", ")
        ));
    }
    if !unreadable.is_empty() {
        clauses.push(format!("removes unreadable {}", unreadable.join(", ")));
    }
    format!(
        "force removal — {}. this cannot be undone.",
        clauses.join("; ")
    )
}

/// Large counts read better abbreviated: `18k` over `18499`.
pub(crate) fn abbreviate(n: u64) -> String {
    match n {
        0..=999 => n.to_string(),
        1000..=9999 => format!("{:.1}k", n as f64 / 1000.0),
        _ => format!("{}k", n / 1000),
    }
}

/// Make the live task path disappear immediately, then finish reclaiming disk
/// in a detached `rm -rf`. Large per-task `build_out` trees made a synchronous
/// `remove_dir_all` the dominant cost of `mt rm` / herdr hotkey teardown.
fn remove_task_dir(task_dir: &Path) -> Result<()> {
    let trash = reserve_trash_path(task_dir)?;
    match std::fs::rename(task_dir, &trash) {
        Ok(()) => spawn_detached_rm(&trash).with_context(|| {
            format!(
                "renamed {} → {} but failed to spawn background delete",
                task_dir.display(),
                trash.display()
            )
        }),
        Err(error) => {
            // Cross-device rename (or other rename failure): fall back to sync.
            let _ = std::fs::remove_dir_all(&trash);
            std::fs::remove_dir_all(task_dir).with_context(|| {
                format!(
                    "removing {} after rename failed ({error})",
                    task_dir.display()
                )
            })
        }
    }
}

fn reserve_trash_path(task_dir: &Path) -> Result<PathBuf> {
    let trees_dir = task_dir
        .parent()
        .with_context(|| format!("task dir {} has no parent", task_dir.display()))?;
    let task_name = task_dir
        .file_name()
        .with_context(|| format!("task dir {} has no file name", task_dir.display()))?
        .to_string_lossy();
    let removing = trees_dir.join(".removing");
    std::fs::create_dir_all(&removing)
        .with_context(|| format!("creating trash dir {}", removing.display()))?;
    for attempt in 0_u32.. {
        let candidate = removing.join(format!("{task_name}-{}-{attempt}", std::process::id()));
        if !candidate.exists() {
            return Ok(candidate);
        }
    }
    unreachable!("u32 trash path attempts exhausted")
}

fn spawn_detached_rm(path: &Path) -> Result<()> {
    let mut command = Command::new("rm");
    command
        .arg("-rf")
        .arg("--")
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    // Detach from the calling process group so `mt rm` can return (and herdr
    // can finish its worker) while disk reclaim continues.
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
        .with_context(|| format!("spawning `rm -rf -- {}`", path.display()))?;
    Ok(())
}

/// Only mt-created ("new") branches are mt's to delete; an attached branch is
/// owned by whoever created it outside mt and must survive `rm`.
pub(crate) fn should_delete_local_branch(source: RepoSource) -> bool {
    source == RepoSource::New
}

/// The single gate deciding whether `run` proceeds and with what `force`
/// value. `None` means abort. `confirm` is only invoked when a prompt is
/// actually needed, so callers that pass `-y`/`--events` never touch stdin —
/// but the branching that used to live inline in `run` (and swallowed a
/// dropped `Confirm::No` arm or a discarded escalation without any test
/// noticing) is now this one function, exercised end-to-end with a fake
/// `confirm` closure instead of only at the `Confirm -> bool` mapping.
fn resolve_gate(
    yes: bool,
    events: bool,
    json: bool,
    force: bool,
    confirm: impl FnOnce() -> Result<Confirm>,
) -> Result<Option<bool>> {
    // `--events` and `--json` are machine contracts with no way to answer a
    // prompt, so both imply `-y` (matching `mt new`/`mt attach`).
    if yes || events || json {
        return Ok(Some(force));
    }
    Ok(match confirm()? {
        Confirm::No => None,
        Confirm::Yes => Some(force),
        Confirm::Force => Some(true),
    })
}

// If stdin isn't a terminal (piped/non-interactive), refuse rather than guess —
// the caller can pass `-y` to skip the prompt in scripts.
fn confirm(ctx: &Ctx, task: &str, task_dir: &std::path::Path) -> Result<Confirm> {
    use std::io::IsTerminal;
    if !std::io::stdin().is_terminal() {
        bail!("refusing to remove `{task}` non-interactively; pass -y to confirm");
    }

    let check = crate::commands::rm_check::check_task(
        ctx,
        task,
        &crate::commands::rm_check::GitStatusProbe,
    )?;

    confirm_with(
        &check,
        task,
        task_dir,
        std::io::stdin().lock(),
        std::io::stdout(),
    )
}

/// The prompt/read logic behind `confirm()`, taking the check result and I/O
/// as parameters so the two-step ordering (force? reachable only after
/// continue? answers Yes) and the exact prompt strings can be pinned in tests
/// without a real terminal.
fn confirm_with(
    check: &crate::commands::rm_check::TaskCheck,
    task: &str,
    task_dir: &std::path::Path,
    mut input: impl std::io::BufRead,
    mut output: impl Write,
) -> Result<Confirm> {
    if !check.blocked {
        write!(
            output,
            "remove task `{task}` and its tree at {}? [y/N] ",
            task_dir.display()
        )?;
        output.flush()?;
        return read_confirmation(&mut input);
    }

    write!(output, "{}", render_blockers(check))?;
    write!(output, "continue? [y/N] ")?;
    output.flush()?;
    if read_confirmation(&mut input)? != Confirm::Yes {
        return Ok(Confirm::No);
    }

    // Second, separate keypress: `y` above only confirmed intent. `mt rm`
    // mutates per repo as it goes, so a speculative unforced attempt on a
    // blocked tree would destroy the clean repos before bailing.
    writeln!(output, "{}", describe_force_consequence(check))?;
    write!(output, "force? [f/N] ")?;
    output.flush()?;
    read_force_confirmation(&mut input)
}

fn read_confirmation(mut input: impl std::io::BufRead) -> Result<Confirm> {
    let mut line = String::new();
    input.read_line(&mut line)?;
    Ok(match line.trim() {
        "y" | "Y" => Confirm::Yes,
        _ => Confirm::No,
    })
}

fn read_force_confirmation(mut input: impl std::io::BufRead) -> Result<Confirm> {
    let mut line = String::new();
    input.read_line(&mut line)?;
    Ok(match line.trim() {
        "f" | "F" => Confirm::Force,
        _ => Confirm::No,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{Duration, Instant};

    fn rm_ctx(tmp: &tempfile::TempDir) -> Ctx {
        Ctx {
            root: tmp.path().to_path_buf(),
            cfg: crate::config::Config::parse(
                "[[repositories]]\nname = \"_unused\"\ndefault = false\n",
            )
            .unwrap(),
        }
    }

    fn write_rm_task(tmp: &tempfile::TempDir, repos: &[&str]) {
        let task_dir = tmp.path().join("trees/t");
        std::fs::create_dir_all(&task_dir).unwrap();
        let mut manifest = String::from("task = \"t\"\n");
        for repo in repos {
            std::fs::create_dir_all(task_dir.join(repo)).unwrap();
            manifest.push_str(&format!("[[repos]]\nname = \"{repo}\"\nbase = \"main\"\n"));
        }
        std::fs::write(task_dir.join(".mt.toml"), manifest).unwrap();
    }

    // `--check` is read-only: it must leave the task dir and every worktree
    // exactly where they were, blocked or not.
    #[test]
    fn check_mode_mutates_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = rm_ctx(&tmp);
        write_rm_task(&tmp, &["api"]);

        run(
            &ctx,
            "t",
            RmOptions {
                yes: false,
                force: false,
                check: true,
                json: true,
                events: false,
            },
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap();

        assert!(tmp.path().join("trees/t/.mt.toml").is_file());
        assert!(tmp.path().join("trees/t/api").exists());
    }

    #[test]
    fn check_mode_rejects_json_with_events() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = rm_ctx(&tmp);
        write_rm_task(&tmp, &["api"]);

        let error = run(
            &ctx,
            "t",
            RmOptions {
                yes: false,
                force: false,
                check: true,
                json: true,
                events: true,
            },
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "--json and --events cannot be used together"
        );
    }

    #[test]
    fn check_mode_ignores_missing_confirmation() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = rm_ctx(&tmp);
        write_rm_task(&tmp, &["api"]);

        // No `-y`, non-interactive stdin: a real removal would bail here.
        // A check must not prompt at all.
        run(
            &ctx,
            "t",
            RmOptions {
                yes: false,
                force: false,
                check: true,
                json: true,
                events: false,
            },
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap();
    }

    #[test]
    fn confirmation_accepts_only_explicit_yes() {
        assert_eq!(read_confirmation("y\n".as_bytes()).unwrap(), Confirm::Yes);
        assert_eq!(read_confirmation("Y\n".as_bytes()).unwrap(), Confirm::Yes);
        assert_eq!(read_confirmation("\n".as_bytes()).unwrap(), Confirm::No);
        assert_eq!(read_confirmation("yes\n".as_bytes()).unwrap(), Confirm::No);
        assert_eq!(read_confirmation("n\n".as_bytes()).unwrap(), Confirm::No);
    }

    #[test]
    fn confirmation_refuses_eof() {
        assert_eq!(read_confirmation(&[][..]).unwrap(), Confirm::No);
    }

    #[test]
    fn force_confirmation_accepts_only_explicit_f() {
        assert_eq!(
            read_force_confirmation("f\n".as_bytes()).unwrap(),
            Confirm::Force
        );
        assert_eq!(
            read_force_confirmation("F\n".as_bytes()).unwrap(),
            Confirm::Force
        );
        assert_eq!(
            read_force_confirmation("y\n".as_bytes()).unwrap(),
            Confirm::No
        );
        assert_eq!(
            read_force_confirmation("\n".as_bytes()).unwrap(),
            Confirm::No
        );
        assert_eq!(
            read_force_confirmation("force\n".as_bytes()).unwrap(),
            Confirm::No
        );
        assert_eq!(read_force_confirmation(&[][..]).unwrap(), Confirm::No);
    }

    // `-y` must skip the prompt entirely and pass `opts.force` straight
    // through; the closure panicking if called proves confirm was never
    // invoked, not just that the result happened to match.
    #[test]
    fn resolve_gate_yes_skips_confirm_and_keeps_force() {
        assert_eq!(
            resolve_gate(true, false, false, true, || panic!("must not prompt")).unwrap(),
            Some(true)
        );
        assert_eq!(
            resolve_gate(true, false, false, false, || panic!("must not prompt")).unwrap(),
            Some(false)
        );
    }

    // `--events` implies `-y`: same skip, independent of the `yes` flag.
    #[test]
    fn resolve_gate_events_skips_confirm_and_keeps_force() {
        assert_eq!(
            resolve_gate(false, true, false, true, || panic!("must not prompt")).unwrap(),
            Some(true)
        );
    }

    // Interactive `y`: proceed unforced, using whatever `opts.force` already
    // was (which starts false unless `--force -y` — i.e. bare `y` never
    // escalates on its own).
    #[test]
    fn resolve_gate_interactive_yes_proceeds_unforced() {
        assert_eq!(
            resolve_gate(false, false, false, false, || Ok(Confirm::Yes)).unwrap(),
            Some(false)
        );
    }

    // `y` must not silently discard a `--force` the caller already passed, or
    // `mt rm --force` (without `-y`) would answer `y` and remove unforced.
    #[test]
    fn resolve_gate_interactive_yes_preserves_prior_force() {
        assert_eq!(
            resolve_gate(false, false, false, true, || Ok(Confirm::Yes)).unwrap(),
            Some(true)
        );
    }

    // Interactive `f`: proceed forced regardless of the prior `force` value —
    // this is the escalation path the whole feature exists for.
    #[test]
    fn resolve_gate_interactive_force_escalates() {
        assert_eq!(
            resolve_gate(false, false, false, false, || Ok(Confirm::Force)).unwrap(),
            Some(true)
        );
    }

    // Interactive `n`: abort. `None` must reach `run` and stop it from ever
    // calling `wt::remove` — dropping this arm is the exact regression a
    // reviewer mutation found uncaught in round 1.
    #[test]
    fn resolve_gate_interactive_no_aborts() {
        assert_eq!(
            resolve_gate(false, false, false, false, || Ok(Confirm::No)).unwrap(),
            None
        );
    }

    fn clean_check(task: &str) -> crate::commands::rm_check::TaskCheck {
        crate::commands::rm_check::TaskCheck {
            task: task.to_string(),
            blocked: false,
            repos: Vec::new(),
        }
    }

    fn blocked_check(task: &str, repo: &str) -> crate::commands::rm_check::TaskCheck {
        use crate::commands::rm_check::RepoCheck;
        crate::commands::rm_check::TaskCheck {
            task: task.to_string(),
            blocked: true,
            repos: vec![RepoCheck {
                name: repo.to_string(),
                untracked: 1,
                modified: 0,
                unpushed: 0,
                staged: 0,
                blocked: true,
                paths: vec!["dirt.txt".into()],
                error: None,
            }],
        }
    }

    // Exact prompt string a sibling plugin repo mirrors verbatim; changing it
    // here without updating that repo breaks its parsing.
    #[test]
    fn confirm_with_clean_tree_prompts_once_and_never_asks_force() {
        let check = clean_check("t");
        let task_dir = Path::new("/trees/t");
        let mut out = Vec::new();

        let result = confirm_with(&check, "t", task_dir, "y\n".as_bytes(), &mut out).unwrap();

        assert_eq!(result, Confirm::Yes);
        let rendered = String::from_utf8(out).unwrap();
        assert_eq!(rendered, "remove task `t` and its tree at /trees/t? [y/N] ");
        assert!(!rendered.contains("force?"));
    }

    // The ordering invariant: `force?` must be unreachable unless `continue?`
    // was answered `y`. A single `n` on a blocked tree must stop at the first
    // prompt, never print the force warning, and never read a second line.
    #[test]
    fn confirm_with_blocked_tree_stops_at_continue_when_declined() {
        let check = blocked_check("t", "web");
        let task_dir = Path::new("/trees/t");
        let mut out = Vec::new();

        // Only one line available; if the code tried to read a second prompt
        // it would hit EOF and read_force_confirmation would return `No` too,
        // masking the bug — so additionally assert the force text never printed.
        let result = confirm_with(&check, "t", task_dir, "n\n".as_bytes(), &mut out).unwrap();

        assert_eq!(result, Confirm::No);
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("continue? [y/N] "), "{rendered}");
        assert!(!rendered.contains("force removal"), "{rendered}");
        assert!(!rendered.contains("force? [f/N] "), "{rendered}");
    }

    // Reaching `force?` requires `continue?` == Yes first; this pins that the
    // second prompt is reachable at all, and exercises the exact strings for
    // the force-warning line and the `force?` prompt.
    #[test]
    fn confirm_with_blocked_tree_reaches_force_prompt_after_continue_yes() {
        let check = blocked_check("t", "web");
        let task_dir = Path::new("/trees/t");
        let mut out = Vec::new();

        let result = confirm_with(&check, "t", task_dir, "y\nf\n".as_bytes(), &mut out).unwrap();

        assert_eq!(result, Confirm::Force);
        let rendered = String::from_utf8(out).unwrap();
        assert!(rendered.contains("continue? [y/N] "), "{rendered}");
        assert!(
            rendered.contains(
                "force removal — discards uncommitted changes in web. this cannot be undone.\n"
            ),
            "{rendered}"
        );
        assert!(rendered.contains("force? [f/N] "), "{rendered}");
    }

    // Same path as the test above, for the class the old wording denied: the
    // force line must say committed work on a branch is what gets deleted.
    // Driven through the real `confirm_with` so the string is the one a user
    // actually sees, not just `describe_force_consequence`'s return value.
    #[test]
    fn force_prompt_states_branch_deletion_for_unpushed_commits() {
        use crate::commands::rm_check::{RepoCheck, TaskCheck};
        let check = TaskCheck {
            task: "t".into(),
            blocked: true,
            repos: vec![RepoCheck {
                name: "api".into(),
                untracked: 0,
                modified: 0,
                staged: 0,
                unpushed: 3,
                blocked: true,
                paths: Vec::new(),
                error: None,
            }],
        };
        let mut out = Vec::new();

        let result = confirm_with(
            &check,
            "t",
            Path::new("/trees/t"),
            "y\nf\n".as_bytes(),
            &mut out,
        )
        .unwrap();

        assert_eq!(result, Confirm::Force);
        let rendered = String::from_utf8(out).unwrap();
        assert!(
            rendered.contains(
                "force removal — deletes branch with 3 unpushed commits in api. \
                 this cannot be undone.\n"
            ),
            "{rendered}"
        );
        // The dirty-only phrasing must not appear: nothing here is uncommitted.
        assert!(
            !rendered.contains("discards uncommitted changes"),
            "{rendered}"
        );
    }

    // Both classes on one task: each clause names only the repos it applies to,
    // so neither loss is misattributed.
    #[test]
    fn force_prompt_names_each_loss_class_against_its_own_repos() {
        use crate::commands::rm_check::{RepoCheck, TaskCheck};
        let check = TaskCheck {
            task: "t".into(),
            blocked: true,
            repos: vec![
                RepoCheck {
                    name: "api".into(),
                    untracked: 0,
                    modified: 0,
                    staged: 0,
                    unpushed: 1,
                    blocked: true,
                    paths: Vec::new(),
                    error: None,
                },
                RepoCheck {
                    name: "web".into(),
                    untracked: 4,
                    modified: 0,
                    staged: 0,
                    unpushed: 0,
                    blocked: true,
                    paths: Vec::new(),
                    error: None,
                },
            ],
        };
        let mut out = Vec::new();

        confirm_with(
            &check,
            "t",
            Path::new("/trees/t"),
            "y\nf\n".as_bytes(),
            &mut out,
        )
        .unwrap();

        let rendered = String::from_utf8(out).unwrap();
        assert!(
            rendered.contains(
                "force removal — deletes branch with 1 unpushed commit in api; \
                 discards uncommitted changes in web. this cannot be undone.\n"
            ),
            "{rendered}"
        );
    }

    #[test]
    fn abbreviate_switches_format_at_thousand_boundaries() {
        assert_eq!(abbreviate(0), "0");
        assert_eq!(abbreviate(3), "3");
        assert_eq!(abbreviate(999), "999");
        assert_eq!(abbreviate(1000), "1.0k");
        assert_eq!(abbreviate(1500), "1.5k");
        assert_eq!(abbreviate(9999), "10.0k");
        assert_eq!(abbreviate(10000), "10k");
        assert_eq!(abbreviate(18499), "18k");
    }

    #[test]
    fn render_blockers_lists_only_blocked_repos_with_abbreviated_counts() {
        use crate::commands::rm_check::{RepoCheck, TaskCheck};
        let check = TaskCheck {
            task: "t".into(),
            blocked: true,
            repos: vec![
                RepoCheck {
                    name: "api".into(),
                    untracked: 0,
                    modified: 0,
                    unpushed: 0,
                    staged: 0,
                    blocked: false,
                    paths: Vec::new(),
                    error: None,
                },
                RepoCheck {
                    name: "web".into(),
                    untracked: 18499,
                    modified: 2,
                    unpushed: 0,
                    staged: 0,
                    blocked: true,
                    paths: Vec::new(),
                    error: None,
                },
            ],
        };

        let text = render_blockers(&check);

        assert!(text.contains("task `t` has unsaved work:"), "{text}");
        assert!(text.contains("web  18k untracked, 2 modified"), "{text}");
        assert!(!text.contains("api"), "{text}");
    }

    // Unpushed commits are invisible to `git status`, so the row would
    // otherwise render an empty reason after the repo name.
    #[test]
    fn render_blockers_names_unpushed_commits_as_the_reason() {
        use crate::commands::rm_check::{RepoCheck, TaskCheck};
        let repo = |name: &str, unpushed: u64| RepoCheck {
            name: name.into(),
            untracked: 0,
            modified: 0,
            staged: 0,
            unpushed,
            blocked: unpushed > 0,
            paths: Vec::new(),
            error: None,
        };
        let check = TaskCheck {
            task: "t".into(),
            blocked: true,
            repos: vec![repo("api", 3), repo("web", 1)],
        };

        let text = render_blockers(&check);

        assert!(text.contains("api  3 unpushed commits"), "{text}");
        // Singular for one, so the prompt does not read "1 unpushed commits".
        assert!(text.contains("web  1 unpushed commit\n"), "{text}");
    }

    // Both classes at once: each repo states its own reason rather than the
    // whole task getting one blanket label.
    #[test]
    fn render_blockers_leads_with_unpushed_then_dirty_counts() {
        use crate::commands::rm_check::{RepoCheck, TaskCheck};
        let check = TaskCheck {
            task: "t".into(),
            blocked: true,
            repos: vec![RepoCheck {
                name: "api".into(),
                untracked: 2,
                modified: 1,
                staged: 0,
                unpushed: 4,
                blocked: true,
                paths: Vec::new(),
                error: None,
            }],
        };

        assert!(
            render_blockers(&check).contains("api  4 unpushed commits, 2 untracked, 1 modified"),
            "{}",
            render_blockers(&check)
        );
    }

    #[test]
    fn only_new_branches_are_deleted() {
        assert!(should_delete_local_branch(RepoSource::New));
        assert!(!should_delete_local_branch(RepoSource::Attach));
    }

    // The regression that motivated the whole design: a blocked repo must not
    // be reported clean, and an untracked build directory is exactly what
    // blocked `api-fixes-2`.
    #[test]
    fn untracked_directory_blocks_check_against_real_git() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = rm_ctx(&tmp);
        write_rm_task(&tmp, &["web"]);
        let worktree = tmp.path().join("trees/t/web");
        crate::wt::run("git", &["init", "-b", "main"], Some(&worktree)).unwrap();
        crate::wt::run("git", &["config", "user.email", "t@e.com"], Some(&worktree)).unwrap();
        crate::wt::run("git", &["config", "user.name", "t"], Some(&worktree)).unwrap();
        // A real base commit and task branch, so the unpushed probe runs against
        // real git too rather than against an unborn HEAD no task tree ever has.
        std::fs::write(worktree.join("tracked.txt"), "a\n").unwrap();
        crate::wt::run("git", &["add", "tracked.txt"], Some(&worktree)).unwrap();
        crate::wt::run("git", &["commit", "-qm", "base"], Some(&worktree)).unwrap();
        crate::wt::run("git", &["checkout", "-qb", "t"], Some(&worktree)).unwrap();
        std::fs::create_dir_all(worktree.join("build_out")).unwrap();
        std::fs::write(worktree.join("build_out/blob.bin"), b"x").unwrap();

        let check = crate::commands::rm_check::check_task(
            &ctx,
            "t",
            &crate::commands::rm_check::GitStatusProbe,
        )
        .unwrap();

        assert!(check.blocked);
        assert_eq!(check.repos[0].untracked, 1);
        assert!(
            check.repos[0].paths.iter().any(|p| p.contains("build_out")),
            "{:?}",
            check.repos[0].paths
        );
    }

    // The bug this feature fixes, end-to-end against real git: all work is
    // committed, so `git status` is completely silent and the old
    // porcelain-only check reported "clean" — while `mt rm` deletes the branch
    // with `git branch -D` and takes the commits with it. Pushing the same
    // commits to a bare origin must then unblock, proving the gate keys on
    // reachability from `origin/<branch>` and not merely on "has commits".
    #[test]
    fn committed_unpushed_work_blocks_check_against_real_git() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = rm_ctx(&tmp);
        write_rm_task(&tmp, &["web"]);
        let worktree = tmp.path().join("trees/t/web");
        let git = |args: &[&str]| crate::wt::run("git", args, Some(&worktree)).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "t@e.com"]);
        git(&["config", "user.name", "t"]);
        std::fs::write(worktree.join("a.txt"), "a\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-qm", "base"]);

        // Commit real work on the task branch, leaving the tree spotless.
        git(&["checkout", "-qb", "t"]);
        std::fs::write(worktree.join("a.txt"), "a\nwork\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-qm", "work"]);
        assert_eq!(
            crate::wt::run("git", &["status", "--porcelain", "-uall"], Some(&worktree)).unwrap(),
            "",
            "precondition: the tree must be spotless, so only the commit check can block"
        );

        let check = crate::commands::rm_check::check_task(
            &ctx,
            "t",
            &crate::commands::rm_check::GitStatusProbe,
        )
        .unwrap();

        assert!(
            check.blocked,
            "a clean tree holding unpushed commits must still block removal"
        );
        assert_eq!(check.repos[0].unpushed, 1);
        assert_eq!(
            (
                check.repos[0].untracked,
                check.repos[0].modified,
                check.repos[0].staged
            ),
            (0, 0, 0),
            "nothing dirty: the block comes from the commit, not from porcelain"
        );
        assert!(
            render_blockers(&check).contains("web  1 unpushed commit"),
            "{}",
            render_blockers(&check)
        );

        // Push it, and the same task is releasable — the work is safe on origin.
        let bare = tmp.path().join("origin.git");
        crate::wt::run(
            "git",
            &[
                "clone",
                "--bare",
                "-q",
                worktree.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
            None,
        )
        .unwrap();
        git(&["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&["push", "-q", "-u", "origin", "t"]);

        let after = crate::commands::rm_check::check_task(
            &ctx,
            "t",
            &crate::commands::rm_check::GitStatusProbe,
        )
        .unwrap();

        assert!(
            !after.blocked,
            "pushed commits are safe on origin, so removal must not block"
        );
        assert_eq!(after.repos[0].unpushed, 0);
    }

    // Force must not widen branch deletion. That property is pinned
    // end-to-end against real git by
    // `commands::attach::tests::attach_creates_worktrees_and_forced_rm_preserves_the_attached_branch`,
    // which drives `rm::run` with `force: true`; the unforced decision
    // function itself stays covered by `only_new_branches_are_deleted` above.
    #[test]
    fn remove_task_dir_unlinks_path_immediately() {
        let trees = tempfile::tempdir().unwrap();
        let task_dir = trees.path().join("slow-task");
        let build_out = task_dir.join("build_out");
        std::fs::create_dir_all(&build_out).unwrap();
        // Large enough that a sync delete would be noticeable if we waited on it;
        // the rename path must return with the live path already gone.
        std::fs::write(build_out.join("blob.bin"), vec![0_u8; 32 * 1024 * 1024]).unwrap();
        std::fs::write(task_dir.join(".mt.toml"), "task = \"slow-task\"\n").unwrap();

        let started = Instant::now();
        remove_task_dir(&task_dir).unwrap();
        let elapsed = started.elapsed();

        assert!(
            !task_dir.exists(),
            "live task path must be gone after return"
        );
        assert!(
            elapsed < Duration::from_millis(250),
            "expected rename+detach handoff, took {elapsed:?}"
        );

        let deadline = Instant::now() + Duration::from_secs(5);
        let removing = trees.path().join(".removing");
        while Instant::now() < deadline {
            let empty = !removing.exists()
                || std::fs::read_dir(&removing)
                    .map(|entries| entries.count() == 0)
                    .unwrap_or(true);
            if empty && !task_dir.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!(
            "background trash cleanup did not finish under {}",
            removing.display()
        );
    }

    fn real_wt_task(tmp: &tempfile::TempDir) -> (Ctx, PathBuf) {
        let canonical = tmp.path().join("web");
        std::fs::create_dir_all(&canonical).unwrap();
        crate::wt::run("git", &["init", "-b", "main"], Some(&canonical)).unwrap();
        crate::wt::run(
            "git",
            &["config", "user.email", "t@e.com"],
            Some(&canonical),
        )
        .unwrap();
        crate::wt::run("git", &["config", "user.name", "t"], Some(&canonical)).unwrap();
        std::fs::write(canonical.join("a.txt"), "a\n").unwrap();
        crate::wt::run("git", &["add", "a.txt"], Some(&canonical)).unwrap();
        crate::wt::run("git", &["commit", "-m", "init"], Some(&canonical)).unwrap();

        let ctx = rm_ctx(tmp);
        let task_dir = ctx.task_dir("t");
        std::fs::create_dir_all(&task_dir).unwrap();
        std::fs::write(
            task_dir.join(".mt.toml"),
            "task = \"t\"\n[[repos]]\nname = \"web\"\nbase = \"main\"\n",
        )
        .unwrap();

        let worktree = ctx.repo_worktree("t", "web");
        crate::wt::switch_create(&canonical, "t", "main", &worktree).unwrap();
        (ctx, worktree)
    }

    // `wt remove --force` can finish deleting the worktree in the background
    // after the `wt` process exits, so asserting `!path.exists()` immediately
    // is an undocumented dependence on `wt`'s internal ordering; poll instead
    // of trusting that the deletion always lands synchronously by the time
    // this process's `Command::output()` returns.
    fn wait_until_gone(path: &Path) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if !path.exists() {
                return;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("{} was not removed in time", path.display());
    }

    // End-to-end gate against the real `wt` binary (not a fake): `force`
    // reaching `wt::remove` as `-f` from the `rm::run` layer is what lets a
    // dirty worktree actually go away. Without force, real `wt remove`
    // refuses a dirty worktree and exits non-zero, so this also proves the
    // unforced path truly leaves the tree alone rather than merely asserting
    // an argv shape.
    #[test]
    fn run_force_true_removes_dirty_worktree_via_real_wt() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, worktree) = real_wt_task(&tmp);
        std::fs::write(worktree.join("dirt.txt"), "x\n").unwrap();

        run(
            &ctx,
            "t",
            RmOptions {
                yes: true,
                force: true,
                check: false,
                json: false,
                events: false,
            },
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap();

        wait_until_gone(&worktree);
        assert!(!ctx.task_dir("t").exists());
    }

    // The mirror case: with `force: false`, real `wt remove` refuses the same
    // dirty worktree, `rm::run` reports the failure, and the worktree survives.
    // If the force bool were ever inverted at the `run()` call site, this test
    // would start deleting the dirty tree (or the paired forced test above
    // would start failing) — either way the mutation is caught.
    #[test]
    fn run_force_false_leaves_dirty_worktree_via_real_wt() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, worktree) = real_wt_task(&tmp);
        std::fs::write(worktree.join("dirt.txt"), "x\n").unwrap();

        let result = run(
            &ctx,
            "t",
            RmOptions {
                yes: true,
                force: false,
                check: false,
                json: false,
                events: false,
            },
            &mut crate::bench::Bench::disabled(),
        );

        assert!(
            result.is_err(),
            "unforced removal of a dirty tree must fail"
        );
        assert!(
            worktree.exists(),
            "unforced removal must not touch the dirty worktree"
        );
    }

    // Drives `run_gated` (the layer `run` delegates to) with a fake `confirm`
    // returning `Confirm::Force`, against the real `wt` binary. `opts.force`
    // starts false, so this only succeeds if the escalation from the fake
    // prompt genuinely reaches the `force` bool passed to `wt::remove` — the
    // exact call-site consumption a reviewer mutation (`Some(_resolved) =>
    // opts.force`) found uncaught, because that mutation still resolves to
    // `false` here and `wt remove` without `-f` fails on a dirty tree.
    #[test]
    fn run_gated_interactive_force_removes_dirty_worktree_via_real_wt() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, worktree) = real_wt_task(&tmp);
        std::fs::write(worktree.join("dirt.txt"), "x\n").unwrap();
        let task_dir = ctx.task_dir("t");

        run_gated(
            &ctx,
            "t",
            &task_dir,
            RmOptions {
                yes: false,
                force: false,
                check: false,
                json: false,
                events: false,
            },
            &mut std::io::sink(),
            &mut crate::bench::Bench::disabled(),
            || Ok(Confirm::Force),
        )
        .unwrap();

        wait_until_gone(&worktree);
    }

    // `mt rm t --json` used to print the `removed task` prose and exit 0, so a
    // caller parsing it got nothing. `--json` carries the same body the
    // `result` event does.
    #[test]
    fn json_mode_emits_the_result_body_instead_of_prose() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, worktree) = real_wt_task(&tmp);
        let task_dir = ctx.task_dir("t");
        let mut out = Vec::new();

        run_gated(
            &ctx,
            "t",
            &task_dir,
            RmOptions {
                yes: true,
                force: false,
                check: false,
                json: true,
                events: false,
            },
            &mut out,
            &mut crate::bench::Bench::disabled(),
            || panic!("must not prompt"),
        )
        .unwrap();

        wait_until_gone(&worktree);
        let rendered = String::from_utf8(out).unwrap();
        assert!(!rendered.contains("removed task"), "{rendered}");
        let value: serde_json::Value = serde_json::from_str(&rendered).unwrap();
        assert_eq!(value["task"], "t");
        assert_eq!(value["task_dir"], task_dir.display().to_string());
        assert_eq!(value["root"], ctx.root.display().to_string());
    }

    // `--json` is a machine contract with no way to answer a prompt, so like
    // `--events` it must imply `-y`. The panicking closure proves the prompt
    // was never reached, not merely that the answer happened to match.
    #[test]
    fn json_mode_implies_yes_and_never_prompts() {
        assert_eq!(
            resolve_gate(false, false, true, false, || panic!("must not prompt")).unwrap(),
            Some(false)
        );
        assert_eq!(
            resolve_gate(false, false, true, true, || panic!("must not prompt")).unwrap(),
            Some(true)
        );
    }

    // The end-to-end form of the above: `run_gated` with only `json: true`
    // (no `-y`) must remove the tree without touching the confirm closure.
    #[test]
    fn json_alone_removes_without_confirming() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, worktree) = real_wt_task(&tmp);
        let task_dir = ctx.task_dir("t");

        run_gated(
            &ctx,
            "t",
            &task_dir,
            RmOptions {
                yes: false,
                force: false,
                check: false,
                json: true,
                events: false,
            },
            &mut std::io::sink(),
            &mut crate::bench::Bench::disabled(),
            || panic!("--json must not prompt"),
        )
        .unwrap();

        wait_until_gone(&worktree);
        assert!(!task_dir.exists());
    }

    // The mirror case for the abort arm: a fake `confirm` answering `No` must
    // return `Ok(())` ("aborted") and never call `wt::remove` at all. The
    // reviewer's second mutation collapsed the `None => abort` arm so that a
    // declined prompt fell through into the removal loop with `opts.force`;
    // against this real dirty tree that reaches `wt::remove` with no `-f`,
    // which fails and turns the `Ok(())`/aborted result into an `Err` from
    // the "cleanup step(s) failed" bail — so asserting `Ok(())` here, not
    // just that the worktree survives, is what catches that mutation.
    #[test]
    fn run_gated_interactive_no_aborts_without_touching_worktree() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, worktree) = real_wt_task(&tmp);
        std::fs::write(worktree.join("dirt.txt"), "x\n").unwrap();
        let task_dir = ctx.task_dir("t");

        let result = run_gated(
            &ctx,
            "t",
            &task_dir,
            RmOptions {
                yes: false,
                force: false,
                check: false,
                json: false,
                events: false,
            },
            &mut std::io::sink(),
            &mut crate::bench::Bench::disabled(),
            || Ok(Confirm::No),
        );

        assert!(
            result.is_ok(),
            "declining must abort cleanly, not error: {result:?}"
        );
        assert!(
            worktree.exists(),
            "declined removal must not touch the worktree"
        );
        assert!(
            task_dir.exists(),
            "declined removal must not touch the task dir"
        );
    }
}
