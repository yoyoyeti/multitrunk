use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context, Result};

pub fn run(cmd: &str, args: &[&str], cwd: Option<&Path>) -> Result<String> {
    let mut c = Command::new(cmd);
    c.args(args);
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    let out = c.output().map_err(|e| {
        let hint = if cmd == "wt" && e.kind() == std::io::ErrorKind::NotFound {
            spawn_failure_hint(cmd, &e)
        } else {
            format!("spawning `{cmd}`")
        };
        anyhow::Error::from(e).context(hint)
    })?;
    if !out.status.success() {
        bail!(
            "`{cmd} {}` failed ({}): {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

// `git diff --exit-code` / `--quiet` exit 1 when there are differences; that
// must not be treated as failure when callers pass those flags through.
pub fn run_diff(args: &[&str], cwd: Option<&Path>) -> Result<String> {
    let mut c = Command::new("git");
    c.args(args);
    if let Some(d) = cwd {
        c.current_dir(d);
    }
    let out = c
        .output()
        .map_err(|e| anyhow::Error::from(e).context("spawning `git`"))?;
    let code = out.status.code().unwrap_or(-1);
    if !out.status.success() && code != 1 {
        bail!(
            "`git {}` failed ({}): {}",
            args.join(" "),
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

// worktrunk ignores `worktree-path` set in project (.config/wt.toml) config —
// it is a user-config-only scalar. So mt forces the exact target per-invocation
// via `--config-set`, passing the already-computed absolute path as a quoted
// TOML string (the value is parsed as TOML, hence the embedded quotes).
pub fn switch_create(
    repo_dir: &Path,
    branch: &str,
    base: &str,
    worktree_path: &Path,
) -> Result<()> {
    let dir = repo_dir.to_string_lossy();
    let wt_override = format!("worktree-path=\"{}\"", worktree_path.to_string_lossy());
    run(
        "wt",
        &[
            "-C",
            &dir,
            "--config-set",
            &wt_override,
            "switch",
            "--create",
            branch,
            "--base",
            base,
            "--no-cd",
            "-y",
        ],
        None,
    )
    .map(|_| ())
}

// Push the task branch to origin and set upstream. This is a real `git push`
// to the remote (unlike `wt merge`/`wt step push`, which are local-only) — the
// branch is preserved so a PR can be opened against it. Idempotent: re-pushing
// an up-to-date branch just reports "up-to-date".
pub fn push(worktree_dir: &Path, branch: &str) -> Result<()> {
    run("git", &["push", "-u", "origin", branch], Some(worktree_dir)).map(|_| ())
}

// The repo's default branch (e.g. `main` or `master`), read from
// `refs/remotes/origin/HEAD`. This is what a fresh task branch should fork from
// and target, and it differs per repo (api=main, web=master), so mt resolves
// it per repo rather than assuming one workspace-wide base. If origin/HEAD isn't
// set locally, guide the user to the one-time fix rather than failing opaquely.
pub fn default_branch(repo_dir: &Path) -> Result<String> {
    let dir = repo_dir.to_string_lossy();
    match run(
        "git",
        &[
            "-C",
            &dir,
            "symbolic-ref",
            "--short",
            "refs/remotes/origin/HEAD",
        ],
        None,
    ) {
        Ok(out) => parse_default_branch(&out)
            .with_context(|| format!("resolving default branch for {}", repo_dir.display())),
        Err(e) => bail!(
            "could not resolve default branch for {} ({e}); \
             set it once with `git -C {} remote set-head origin -a`, \
             or pin `base` in multitrunk.toml / pass --base",
            repo_dir.display(),
            repo_dir.display()
        ),
    }
}

// Parse the branch name out of `symbolic-ref --short refs/remotes/origin/HEAD`
// output (e.g. `origin/main` → `main`). Errors on empty output.
fn parse_default_branch(symbolic_ref_out: &str) -> Result<String> {
    let full = symbolic_ref_out.trim();
    let branch = full.strip_prefix("origin/").unwrap_or(full);
    if branch.is_empty() {
        bail!("empty origin/HEAD");
    }
    Ok(branch.to_string())
}

// The branch currently checked out in the canonical repo, or None when detached
// (or on a bare/empty repo). A fresh task should fork from what the user is
// actually working on — the branch they have checked out — which is far more
// useful than the repo's default branch when they're mid-feature. Callers fall
// back to `default_branch` when this is None. `git branch --show-current` prints
// the branch name, or an empty line when HEAD is detached.
pub fn current_branch(repo_dir: &Path) -> Result<Option<String>> {
    let dir = repo_dir.to_string_lossy();
    let out = run("git", &["-C", &dir, "branch", "--show-current"], None)?;
    Ok(parse_current_branch(&out))
}

// Parse `git branch --show-current` output: a branch name, or None when the
// output is empty (detached HEAD).
fn parse_current_branch(show_current_out: &str) -> Option<String> {
    let name = show_current_out.trim();
    if name.is_empty() {
        None
    } else {
        Some(name.to_string())
    }
}

// origin's URL for the repo at `worktree_dir`, used to derive the PR-create link.
pub fn remote_url(worktree_dir: &Path) -> Result<String> {
    let out = run("git", &["remote", "get-url", "origin"], Some(worktree_dir))?;
    Ok(out.trim().to_string())
}

// Copy the repo's `.worktreeinclude`-allowlisted gitignored files (small
// per-tree files like `.env`; `--require-include` means nothing is copied
// without an allowlist) from the canonical repo's main worktree into the new
// task branch's worktree. Heavy build caches are shared via [env]/[links], not
// copied here. Run from the canonical repo; `--to` names the new task branch.
// Best-effort at call site.
pub fn copy_ignored(canonical_repo: &Path, branch: &str) -> Result<()> {
    let dir = canonical_repo.to_string_lossy();
    run(
        "wt",
        &[
            "-C",
            &dir,
            "step",
            "copy-ignored",
            "--to",
            branch,
            "--require-include",
        ],
        None,
    )
    .map(|_| ())
}

pub fn remove_argv(dir: &str, branch: &str, force: bool) -> Vec<String> {
    let mut argv = vec![
        "-C".to_string(),
        dir.to_string(),
        "remove".to_string(),
        branch.to_string(),
        "-y".to_string(),
    ];
    if force {
        argv.push("-f".to_string());
    }
    argv
}

pub fn remove(repo_dir: &Path, branch: &str, force: bool) -> Result<()> {
    let dir = repo_dir.to_string_lossy();
    let argv = remove_argv(&dir, branch, force);
    let borrowed: Vec<&str> = argv.iter().map(String::as_str).collect();
    run("wt", &borrowed, None).map(|_| ())
}

// Fetch one branch from origin with an explicit refspec so
// `refs/remotes/origin/<branch>` exists even on single-branch clones.
pub fn fetch_branch(repo_dir: &Path, branch: &str) -> Result<()> {
    let dir = repo_dir.to_string_lossy();
    let refspec = format!("refs/heads/{branch}:refs/remotes/origin/{branch}");
    run("git", &["-C", &dir, "fetch", "origin", &refspec], None).map(|_| ())
}

// True when `refs/remotes/origin/<branch>` exists locally after fetch.
pub fn remote_branch_exists(repo_dir: &Path, branch: &str) -> Result<bool> {
    let git_ref = format!("refs/remotes/origin/{branch}");
    ref_exists(repo_dir, &git_ref)
}

// Switch to an existing branch in a new worktree at `worktree_path`.
pub fn switch_existing(repo_dir: &Path, branch: &str, worktree_path: &Path) -> Result<()> {
    let dir = repo_dir.to_string_lossy();
    let wt_override = format!("worktree-path=\"{}\"", worktree_path.to_string_lossy());
    run(
        "wt",
        &[
            "-C",
            &dir,
            "--config-set",
            &wt_override,
            "switch",
            branch,
            "--no-cd",
            "-y",
        ],
        None,
    )
    .map(|_| ())
}

// True when `path` is the root of a real git worktree. Used to catch `wt
// switch` silently no-op'ing instead of creating the forced worktree path —
// e.g. when the canonical clone is already checked out on the target branch,
// `wt switch <branch>` can exit 0 without ever creating a worktree at
// `worktree_path`, leaving mt with a manifest entry pointing at a directory
// that isn't a git repo at all. Intentionally lenient on errors (missing dir,
// `git` not found, etc. all read as "not a worktree") since callers treat
// `false` as a failure to roll back from, not a hard error.
pub fn is_git_worktree(path: &Path) -> bool {
    let dir = path.to_string_lossy();
    Command::new("git")
        .args(["-C", &dir, "rev-parse", "--is-inside-work-tree"])
        .output()
        .map(|out| out.status.success() && out.stdout.starts_with(b"true"))
        .unwrap_or(false)
}

// Delete the task branch from the canonical repo, if it still exists. `wt
// remove` only deletes a branch that's merged into the repo's *default* branch;
// a task branched off a feature branch (e.g. experimental-agents, not master) counts as
// unmerged and is kept — which then blocks recreating the task ("branch already
// exists"). mt owns the task branch, so it removes it explicitly with a force
// delete. Idempotent: a missing branch is a no-op, so a retry after a partial
// removal (worktree gone, branch stranded) still finishes cleanup.
pub fn delete_branch(repo_dir: &Path, branch: &str) -> Result<()> {
    let dir = repo_dir.to_string_lossy();
    // `git branch --list <name>` prints the branch if it exists, nothing if not.
    let listed = run("git", &["-C", &dir, "branch", "--list", branch], None)?;
    if listed.trim().is_empty() {
        return Ok(());
    }
    run("git", &["-C", &dir, "branch", "-D", branch], None).map(|_| ())
}

/// True when `branch` has commits not in `base` that are also not yet on
/// `origin/<branch>`. Dirty trees alone do not count; already-pushed tips are
/// skipped so re-running `mt push` only selects repos with new commits.
pub fn repo_has_changes(worktree_dir: &Path, base: &str, branch: &str) -> Result<bool> {
    let vs_base = format!("{base}..{branch}");
    let count = run(
        "git",
        &["rev-list", "--count", &vs_base],
        Some(worktree_dir),
    )?;
    if parse_rev_count(&count)? == 0 {
        return Ok(false);
    }
    let remote_ref = format!("refs/remotes/origin/{branch}");
    if !ref_exists(worktree_dir, &remote_ref)? {
        return Ok(true);
    }
    let vs_remote = format!("origin/{branch}..{branch}");
    let unpushed = run(
        "git",
        &["rev-list", "--count", &vs_remote],
        Some(worktree_dir),
    )?;
    Ok(parse_rev_count(&unpushed)? > 0)
}

/// How `branch`'s commits stand relative to `origin/<branch>`, derived entirely
/// from git rather than from a manifest flag. `mt status` used to read a sticky
/// `pushed` bool that only `mt push` ever set, so a branch pushed with plain
/// `git push` reported "not pushed" forever (and a branch with new commits after
/// an `mt push` kept reporting "pushed").
///
/// Compares against the *local* `refs/remotes/origin/<branch>`, matching
/// `repo_has_changes`: no network, so a branch pushed from a different checkout
/// reads as `Local` until the next fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PushState {
    /// No commits on `branch` beyond `base` — nothing to push yet.
    NoCommits,
    /// Every commit vs `base` is on `origin/<branch>`.
    Pushed,
    /// Commits exist that `origin/<branch>` does not have (or has no ref at all).
    Local,
}

pub fn push_state(worktree_dir: &Path, base: &str, branch: &str) -> Result<PushState> {
    Ok(match unpushed_count(worktree_dir, base, branch)? {
        None => PushState::NoCommits,
        Some(0) => PushState::Pushed,
        Some(_) => PushState::Local,
    })
}

/// How many commits on `branch` (vs `base`) are not on `origin/<branch>`.
/// `None` means there are no commits vs `base` at all — distinct from
/// `Some(0)` ("all pushed"), which is the distinction `PushState` encodes.
///
/// `mt rm`'s confirm prompt needs the count, not just the tri-state, so this is
/// the shared primitive: reporting "3 unpushed commits" while `push_state` says
/// `Pushed` would be a contradiction no test could catch if the two walked the
/// git history independently.
pub fn unpushed_count(worktree_dir: &Path, base: &str, branch: &str) -> Result<Option<u64>> {
    let vs_base = format!("{base}..{branch}");
    let count = run(
        "git",
        &["rev-list", "--count", &vs_base],
        Some(worktree_dir),
    )?;
    let vs_base_count = parse_rev_count(&count)?;
    if vs_base_count == 0 {
        return Ok(None);
    }
    // No remote-tracking ref at all: every commit vs base is unpushed.
    let remote_ref = format!("refs/remotes/origin/{branch}");
    if !ref_exists(worktree_dir, &remote_ref)? {
        return Ok(Some(vs_base_count));
    }
    let vs_remote = format!("origin/{branch}..{branch}");
    let unpushed = run(
        "git",
        &["rev-list", "--count", &vs_remote],
        Some(worktree_dir),
    )?;
    Ok(Some(parse_rev_count(&unpushed)?))
}

fn ref_exists(worktree_dir: &Path, git_ref: &str) -> Result<bool> {
    let dir = worktree_dir.to_string_lossy();
    let status = Command::new("git")
        .args(["-C", &dir, "show-ref", "--verify", "--quiet", git_ref])
        .status()
        .with_context(|| format!("spawning `git show-ref` for {git_ref}"))?;
    Ok(status.success())
}

/// True when `rev` resolves to a commit in `worktree_dir` (bare branch names work).
pub fn rev_resolves(worktree_dir: &Path, rev: &str) -> Result<bool> {
    let dir = worktree_dir.to_string_lossy();
    let spec = format!("{rev}^{{commit}}");
    // Apple Git still prints the SHA with `--quiet`, and `.status()` inherits
    // stdout — so JSON modes (`mt diff --targets --json`) would be polluted.
    // Always discard both streams; success is the status code alone.
    let status = Command::new("git")
        .args(["-C", &dir, "rev-parse", "--verify", "--quiet", &spec])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .with_context(|| format!("spawning `git rev-parse` for {rev}"))?;
    Ok(status.success())
}

fn parse_rev_count(s: &str) -> Result<u64> {
    s.trim()
        .parse()
        .with_context(|| format!("invalid `git rev-list --count` output: {s:?}"))
}

/// The merge base of `a` and `b` in `worktree_dir`, or `None` when the two
/// refs share no common ancestor (e.g. unrelated histories) rather than
/// treating that as a hard error — callers use this to enrich diff JSON, not
/// to gate whether the diff itself can proceed.
pub fn merge_base(worktree_dir: &Path, a: &str, b: &str) -> Result<Option<String>> {
    let dir = worktree_dir.to_string_lossy();
    let out = Command::new("git")
        .args(["-C", &dir, "merge-base", a, b])
        .output()
        .with_context(|| "spawning `git merge-base`")?;
    if out.status.success() {
        let sha = String::from_utf8_lossy(&out.stdout).trim().to_string();
        Ok(if sha.is_empty() { None } else { Some(sha) })
    } else {
        Ok(None)
    }
}

/// (ahead, behind) of `branch` relative to `base`, computed in `worktree_dir`.
pub fn ahead_behind(worktree_dir: &Path, base: &str, branch: &str) -> Result<(u64, u64)> {
    let range = format!("{base}...{branch}");
    let out = run(
        "git",
        &["rev-list", "--left-right", "--count", &range],
        Some(worktree_dir),
    )?;
    parse_left_right(&out)
}

/// Short HEAD hash and subject for the tip commit in `worktree_dir`.
/// Empty strings when the worktree has no commits yet.
pub fn head_subject(worktree_dir: &Path) -> Result<(String, String)> {
    let out = run(
        "git",
        &["log", "-1", "--format=%h%x00%s"],
        Some(worktree_dir),
    );
    match out {
        Ok(text) => Ok(parse_head_subject(&text)),
        Err(e) => {
            let msg = e.to_string();
            if msg.contains("does not have any commits yet")
                || msg.contains("unknown revision")
                || msg.contains("bad default revision")
            {
                Ok((String::new(), String::new()))
            } else {
                Err(e)
            }
        }
    }
}

fn parse_head_subject(text: &str) -> (String, String) {
    let text = text.trim_end_matches('\n');
    match text.split_once('\0') {
        Some((head, subject)) => (head.to_string(), subject.to_string()),
        None => {
            let head = text.trim();
            if head.is_empty() {
                (String::new(), String::new())
            } else {
                (head.to_string(), String::new())
            }
        }
    }
}

pub fn porcelain_changed_count(porcelain: &str) -> u64 {
    porcelain.lines().filter(|line| !line.is_empty()).count() as u64
}

pub fn parse_left_right(s: &str) -> Result<(u64, u64)> {
    let mut it = s.split_whitespace();
    let behind = it
        .next()
        .context("missing behind count in `git rev-list --left-right --count` output")?
        .parse::<u64>()
        .context("invalid behind count in `git rev-list --left-right --count` output")?;
    let ahead = it
        .next()
        .context("missing ahead count in `git rev-list --left-right --count` output")?
        .parse::<u64>()
        .context("invalid ahead count in `git rev-list --left-right --count` output")?;
    if it.next().is_some() {
        bail!("extra fields in `git rev-list --left-right --count` output");
    }
    Ok((ahead, behind))
}

fn spawn_failure_hint(cmd: &str, err: &std::io::Error) -> String {
    if cmd == "wt" && err.kind() == std::io::ErrorKind::NotFound {
        "spawning `wt` failed — install Worktrunk and ensure `wt` is on PATH \
         (https://worktrunk.dev)"
            .to_string()
    } else {
        format!("spawning `{cmd}`")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;
    use std::path::Path;

    #[test]
    fn missing_binary_message_mentions_worktrunk() {
        let msg = spawn_failure_hint("wt", &io::Error::from(io::ErrorKind::NotFound));
        assert!(msg.contains("worktrunk.dev"), "{msg}");
    }

    #[test]
    fn parses_left_right_counts() {
        // `git rev-list --left-right --count base...branch` => "<behind>\t<ahead>"
        assert_eq!(parse_left_right("2\t5").unwrap(), (5, 2));
        assert!(parse_left_right("").is_err());
        assert!(parse_left_right("two\t5").is_err());
        assert!(parse_left_right("2").is_err());
        assert!(parse_left_right("2\t5\textra").is_err());
    }

    #[test]
    fn parses_rev_list_count_strictly() {
        assert_eq!(parse_rev_count("7\n").unwrap(), 7);
        assert!(parse_rev_count("").is_err());
        assert!(parse_rev_count("not-a-count").is_err());
    }

    #[test]
    fn parses_default_branch() {
        assert_eq!(parse_default_branch("origin/main\n").unwrap(), "main");
        assert_eq!(parse_default_branch("origin/master").unwrap(), "master");
        // A branch name containing a slash keeps everything after the first
        // `origin/` (only the remote prefix is stripped).
        assert_eq!(
            parse_default_branch("origin/release/2.0").unwrap(),
            "release/2.0"
        );
        assert!(parse_default_branch("").is_err());
    }

    #[test]
    fn remove_argv_appends_force_only_when_requested() {
        assert_eq!(
            remove_argv("/w/web", "feat", false),
            vec!["-C", "/w/web", "remove", "feat", "-y"]
        );
        assert_eq!(
            remove_argv("/w/web", "feat", true),
            vec!["-C", "/w/web", "remove", "feat", "-y", "-f"]
        );
    }

    #[test]
    fn parses_current_branch() {
        assert_eq!(parse_current_branch("main\n").as_deref(), Some("main"));
        assert_eq!(
            parse_current_branch("experimental-agents-v2").as_deref(),
            Some("experimental-agents-v2")
        );
        // Detached HEAD → `git branch --show-current` prints nothing.
        assert_eq!(parse_current_branch(""), None);
        assert_eq!(parse_current_branch("  \n"), None);
    }

    #[test]
    fn parses_head_subject() {
        assert_eq!(
            parse_head_subject("abc1234\0fix: wire keys\n"),
            ("abc1234".into(), "fix: wire keys".into())
        );
        assert_eq!(parse_head_subject(""), ("".into(), "".into()));
        assert_eq!(
            parse_head_subject("abc1234\n"),
            ("abc1234".into(), "".into())
        );
    }

    #[test]
    fn counts_porcelain_entries() {
        assert_eq!(porcelain_changed_count(""), 0);
        assert_eq!(porcelain_changed_count(" M src/a.rs\n?? new.rs\n"), 2);
    }

    #[test]
    fn run_diff_treats_exit_1_as_success() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        init_test_repo(repo);
        let git = |args: &[&str]| run("git", args, Some(repo)).unwrap();
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "base"]);
        std::fs::write(repo.join("a.txt"), "a\nchanged\n").unwrap();

        let diff = run_diff(&["diff", "--exit-code"], Some(repo)).unwrap();
        assert!(
            diff.contains("changed"),
            "expected diff output to contain the change, got: {diff:?}"
        );
        assert!(
            run("git", &["diff", "--exit-code"], Some(repo)).is_err(),
            "plain `run` must treat git diff --exit-code status 1 as failure"
        );
    }

    fn init_test_repo(dir: &Path) {
        let git = |args: &[&str]| run("git", args, Some(dir)).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "test"]);
    }

    fn bare_origin_with_feat(tmp: &tempfile::TempDir) -> (std::path::PathBuf, std::path::PathBuf) {
        let source = tmp.path().join("source");
        std::fs::create_dir_all(&source).unwrap();
        init_test_repo(&source);
        let git_src = |args: &[&str]| run("git", args, Some(&source)).unwrap();
        std::fs::write(source.join("a.txt"), "a\n").unwrap();
        git_src(&["add", "a.txt"]);
        git_src(&["commit", "-m", "main"]);
        git_src(&["checkout", "-b", "feat"]);
        std::fs::write(source.join("feat.txt"), "feat\n").unwrap();
        git_src(&["add", "feat.txt"]);
        git_src(&["commit", "-m", "feat"]);

        let bare = tmp.path().join("origin.git");
        run(
            "git",
            &[
                "clone",
                "--bare",
                source.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
            None,
        )
        .unwrap();
        run(
            "git",
            &[
                "-C",
                bare.to_str().unwrap(),
                "symbolic-ref",
                "HEAD",
                "refs/heads/main",
            ],
            None,
        )
        .unwrap();

        let canonical = tmp.path().join("canonical");
        run(
            "git",
            &[
                "clone",
                "--single-branch",
                "-b",
                "main",
                bare.to_str().unwrap(),
                canonical.to_str().unwrap(),
            ],
            None,
        )
        .unwrap();
        run(
            "git",
            &[
                "-C",
                canonical.to_str().unwrap(),
                "remote",
                "set-head",
                "origin",
                "-a",
            ],
            None,
        )
        .unwrap();

        (canonical, bare)
    }

    #[test]
    fn remote_branch_exists_after_fetch() {
        let tmp = tempfile::tempdir().unwrap();
        let (canonical, _bare) = bare_origin_with_feat(&tmp);

        assert!(
            !remote_branch_exists(&canonical, "feat").unwrap(),
            "feat should not exist on canonical before fetch"
        );

        fetch_branch(&canonical, "feat").unwrap();
        assert!(remote_branch_exists(&canonical, "feat").unwrap());
        assert!(!remote_branch_exists(&canonical, "nope").unwrap());
    }

    #[test]
    fn switch_existing_creates_worktree_at_forced_path() {
        let tmp = tempfile::tempdir().unwrap();
        let (canonical, _bare) = bare_origin_with_feat(&tmp);
        fetch_branch(&canonical, "feat").unwrap();

        let target = tmp.path().join("worktrees").join("feat");
        switch_existing(&canonical, "feat", &target).unwrap();

        assert!(target.is_dir());
        let branch = run(
            "git",
            &["-C", target.to_str().unwrap(), "branch", "--show-current"],
            None,
        )
        .unwrap();
        assert_eq!(branch.trim(), "feat");

        let list = run(
            "git",
            &["-C", canonical.to_str().unwrap(), "worktree", "list"],
            None,
        )
        .unwrap();
        assert!(list.contains(target.to_str().unwrap()));
    }

    #[test]
    fn is_git_worktree_distinguishes_real_worktree_from_plain_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let (canonical, _bare) = bare_origin_with_feat(&tmp);
        assert!(is_git_worktree(&canonical));

        fetch_branch(&canonical, "feat").unwrap();
        let target = tmp.path().join("worktrees").join("feat");
        switch_existing(&canonical, "feat", &target).unwrap();
        assert!(is_git_worktree(&target));

        let not_a_worktree = tmp.path().join("empty-dir");
        std::fs::create_dir_all(&not_a_worktree).unwrap();
        assert!(!is_git_worktree(&not_a_worktree));

        assert!(!is_git_worktree(&tmp.path().join("does-not-exist")));
    }

    #[test]
    fn repo_has_changes_skips_already_pushed_and_dirty_only() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| run("git", args, Some(&repo)).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "test"]);
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "base"]);

        // Dirty on a branch with no commits vs base → not pushable.
        git(&["checkout", "-b", "clean-task"]);
        std::fs::write(repo.join("dirt.txt"), "x\n").unwrap();
        assert!(
            !repo_has_changes(&repo, "main", "clean-task").unwrap(),
            "dirty-only worktree must not count as pushable changes"
        );
        std::fs::remove_file(repo.join("dirt.txt")).unwrap();

        // Unpushed commits vs base → needs push.
        git(&["checkout", "-b", "task"]);
        std::fs::write(repo.join("a.txt"), "a\nchanged\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "work"]);
        assert!(repo_has_changes(&repo, "main", "task").unwrap());

        // After origin/task matches local tip, nothing left to push.
        let bare = tmp.path().join("origin.git");
        run(
            "git",
            &[
                "clone",
                "--bare",
                repo.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
            None,
        )
        .unwrap();
        git(&["remote", "add", "origin", bare.to_str().unwrap()]);
        git(&["push", "-u", "origin", "task"]);
        assert!(
            !repo_has_changes(&repo, "main", "task").unwrap(),
            "already-pushed tip must not be selected again"
        );

        // A new local commit after the push selects the repo again.
        std::fs::write(repo.join("a.txt"), "a\nchanged\nagain\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "more work"]);
        assert!(repo_has_changes(&repo, "main", "task").unwrap());
    }

    // The bug this replaced: `mt status` read a manifest bool that only
    // `mt push` set, so a plain `git push` never cleared "not pushed", and new
    // commits after an `mt push` never restored it.
    #[test]
    fn rev_resolves_detects_existing_and_missing_refs() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        init_test_repo(repo);
        let git = |args: &[&str]| run("git", args, Some(repo)).unwrap();
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "base"]);
        assert!(rev_resolves(repo, "main").unwrap());
        assert!(!rev_resolves(repo, "no-such-branch").unwrap());
    }

    #[test]
    fn merge_base_finds_common_ancestor_and_none_when_unrelated() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        init_test_repo(repo);
        let git = |args: &[&str]| run("git", args, Some(repo)).unwrap();
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "base"]);
        let base_sha = run("git", &["rev-parse", "HEAD"], Some(repo))
            .unwrap()
            .trim()
            .to_string();
        git(&["checkout", "-b", "feat"]);
        std::fs::write(repo.join("b.txt"), "b\n").unwrap();
        git(&["add", "b.txt"]);
        git(&["commit", "-m", "feat"]);

        let found = merge_base(repo, "main", "feat").unwrap();
        assert_eq!(found.as_deref(), Some(base_sha.as_str()));

        assert!(
            merge_base(repo, "feat", "no-such-branch")
                .unwrap()
                .is_none(),
            "an unresolvable ref must yield None, not an error"
        );
    }

    #[test]
    fn push_state_tracks_git_not_a_manifest_flag() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let git = |args: &[&str]| run("git", args, Some(&repo)).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "test"]);
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "base"]);

        // A branch with no commits vs base is distinct from one with unpushed
        // work — both rendered as "local" before.
        git(&["checkout", "-b", "task"]);
        assert_eq!(
            push_state(&repo, "main", "task").unwrap(),
            PushState::NoCommits
        );

        // Dirty-only still means no commits to push.
        std::fs::write(repo.join("dirt.txt"), "x\n").unwrap();
        assert_eq!(
            push_state(&repo, "main", "task").unwrap(),
            PushState::NoCommits
        );
        std::fs::remove_file(repo.join("dirt.txt")).unwrap();

        // Commits with no origin ref at all → Local.
        std::fs::write(repo.join("a.txt"), "a\nchanged\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "work"]);
        assert_eq!(push_state(&repo, "main", "task").unwrap(), PushState::Local);

        let bare = tmp.path().join("origin.git");
        run(
            "git",
            &[
                "clone",
                "--bare",
                repo.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
            None,
        )
        .unwrap();
        git(&["remote", "add", "origin", bare.to_str().unwrap()]);

        // The regression: pushed by hand, entirely outside `mt push`.
        git(&["push", "-u", "origin", "task"]);
        assert_eq!(
            push_state(&repo, "main", "task").unwrap(),
            PushState::Pushed,
            "a branch pushed with plain `git push` must read as pushed"
        );

        // And the mirror image: new work after a push must not stay "pushed".
        std::fs::write(repo.join("a.txt"), "a\nchanged\nagain\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "more work"]);
        assert_eq!(
            push_state(&repo, "main", "task").unwrap(),
            PushState::Local,
            "commits made after a push must not keep reporting pushed"
        );
    }
}
