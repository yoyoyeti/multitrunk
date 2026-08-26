//! `mt diff` — inspect task changes vs a chosen live ancestor per repo.

use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use anyhow::{bail, Result};

use crate::ancestry::{self, AgainstRequest};
use crate::commands::Ctx;
use crate::manifest::Manifest;
use crate::term;
use crate::wt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirtyMode {
    Omit,
    Include,
}

pub struct DiffOptions {
    pub repo: Option<String>,
    pub stat: bool,
    pub committed_only: bool,
    pub against: Option<String>,
    pub dirty: Option<DirtyMode>,
    pub targets: bool,
    pub json: bool,
    pub git_args: Vec<String>,
}

pub fn run(
    ctx: &Ctx,
    task: &str,
    opts: DiffOptions,
    bench: &mut crate::bench::Bench,
) -> Result<()> {
    let color = !opts.json && term::stdout_color_enabled();
    run_with_writer(
        ctx,
        task,
        opts,
        color,
        &mut std::io::stdout().lock(),
        bench,
    )
}

struct ProbedRepo {
    name: String,
    ancestry: Vec<String>,
    ancestry_live: Vec<String>,
    against: String,
    against_fallback: bool,
    branch: String,
    wtree: PathBuf,
    merge_base: Option<String>,
    ahead: u64,
    dirty: bool,
    changed: u64,
    included: bool,
}

fn run_with_writer(
    ctx: &Ctx,
    task: &str,
    opts: DiffOptions,
    color: bool,
    out: &mut dyn Write,
    bench: &mut crate::bench::Bench,
) -> Result<()> {
    if !ctx.task_dir(task).join(".mt.toml").is_file() {
        bail!("no such task `{task}` under {}", ctx.trees_dir().display());
    }
    if opts.targets && !opts.json {
        bail!("--targets requires --json");
    }
    let mut m = Manifest::load(&ctx.task_dir(task))?;
    if m.heal_ancestries(|repo| wt::default_branch(&ctx.canonical_repo(repo)))? {
        m.save(&ctx.task_dir(task))?;
    }
    let force = opts.repo.is_some();
    let names: Vec<String> = match &opts.repo {
        Some(r) => {
            if m.repo(r).is_none() {
                bail!("repo `{r}` is not part of task `{task}`");
            }
            vec![r.clone()]
        }
        None => m.repos.iter().map(|r| r.name.clone()).collect(),
    };

    let requested_label = match opts.against.as_deref() {
        None => "nearest".to_string(),
        Some(r) => r.to_string(),
    };
    let request = match opts.against.as_deref() {
        None | Some("nearest") => AgainstRequest::Nearest,
        Some(r) => AgainstRequest::Named(r),
    };

    if opts.targets {
        return write_targets(ctx, task, &m, &names, out);
    }

    let effective_committed_only = match opts.dirty {
        Some(DirtyMode::Omit) => true,
        Some(DirtyMode::Include) => false,
        None => opts.committed_only,
    };
    let dirty_mode_str = match opts.dirty {
        Some(DirtyMode::Omit) => "omit",
        Some(DirtyMode::Include) => "include",
        None => "auto",
    };

    bench.mark("select_start");
    // Probe each repo in parallel — ahead/behind + porcelain are independent
    // git calls and dominate `mt diff --json` wall time on multi-repo tasks.
    let workers = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1)
        .max(1)
        .min(names.len().max(1));
    let next = AtomicUsize::new(0);
    let results: Mutex<Vec<Option<Result<Option<ProbedRepo>>>>> = Mutex::new(
        std::iter::repeat_with(|| None)
            .take(names.len())
            .collect(),
    );
    std::thread::scope(|scope| {
        for _ in 0..workers {
            scope.spawn(|| loop {
                let index = next.fetch_add(1, Ordering::Relaxed);
                let Some(name) = names.get(index) else {
                    break;
                };
                let entry = m.repo(name).expect("repo in manifest");
                let branch = entry.branch_name(task).to_string();
                let wtree = ctx.repo_worktree(task, name);
                let probed = probe_repo(
                    name,
                    &entry.ancestry,
                    &branch,
                    &wtree,
                    request,
                    effective_committed_only,
                    force,
                );
                results.lock().unwrap()[index] = Some(probed);
            });
        }
    });
    let mut probed = Vec::with_capacity(names.len());
    for slot in results.into_inner().unwrap() {
        if let Some(row) = slot.expect("every repo probed")? {
            probed.push(row);
        }
    }
    bench.mark("select_done");

    if let AgainstRequest::Named(r) = request {
        if !probed.is_empty() && probed.iter().all(|p| p.against_fallback) {
            bail!("against `{r}` not found in any repo");
        }
    }

    bench.mark("result_ready");
    if opts.json {
        let repos_out = probed
            .iter()
            .filter(|row| row.included)
            .map(|row| crate::json_out::DiffRepo {
                name: row.name.clone(),
                ancestry: row.ancestry.clone(),
                ancestry_live: row.ancestry_live.clone(),
                against: row.against.clone(),
                against_requested: requested_label.clone(),
                against_fallback: row.against_fallback,
                base: row.against.clone(),
                branch: row.branch.clone(),
                worktree: row.wtree.display().to_string(),
                range: range_str(&row.against, &row.branch),
                merge_base: row.merge_base.clone(),
                ahead: row.ahead,
                dirty: row.dirty,
                changed: row.changed,
            })
            .collect();
        return crate::json_out::write(
            out,
            &crate::json_out::DiffOut {
                task: task.to_string(),
                task_dir: ctx.task_dir(task).display().to_string(),
                against: requested_label,
                dirty_mode: dirty_mode_str.to_string(),
                repos: repos_out,
            },
        );
    }

    let selected: Vec<&ProbedRepo> = probed.iter().filter(|row| row.included).collect();
    if selected.is_empty() {
        writeln!(out, "nothing to diff in task `{task}`")?;
        return Ok(());
    }

    for (i, row) in selected.iter().enumerate() {
        if i > 0 {
            writeln!(out)?;
        }
        let show_dirty = row.dirty;
        writeln!(
            out,
            "{}",
            render_header(&row.name, &row.against, &row.branch, row.ahead, show_dirty)
        )?;

        let mut flags: Vec<String> = Vec::new();
        if opts.stat {
            flags.push("--stat".into());
        }
        flags.extend(opts.git_args.iter().cloned());

        if row.ahead > 0 {
            let range = range_str(&row.against, &row.branch);
            let argv = diff_argv(color, &flags, Some(&range));
            let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
            let text = wt::run_diff(&refs, Some(&row.wtree))?;
            write!(out, "{text}")?;
        }

        if show_dirty {
            let argv = diff_argv(color, &flags, None);
            let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
            let text = wt::run_diff(&refs, Some(&row.wtree))?;
            write!(out, "{text}")?;

            let mut cached_flags = vec!["--cached".to_string()];
            cached_flags.extend(flags.iter().cloned());
            let argv = diff_argv(color, &cached_flags, None);
            let refs: Vec<&str> = argv.iter().map(String::as_str).collect();
            let text = wt::run_diff(&refs, Some(&row.wtree))?;
            write!(out, "{text}")?;

            let porcelain = wt::run("git", &["status", "--porcelain"], Some(&row.wtree))?;
            let untracked: Vec<&str> = porcelain.lines().filter(|l| l.starts_with("??")).collect();
            if !untracked.is_empty() {
                writeln!(out, "Untracked:")?;
                for line in untracked {
                    writeln!(out, "{line}")?;
                }
            }
        }
    }

    Ok(())
}

fn probe_repo(
    name: &str,
    full_ancestry: &[String],
    branch: &str,
    wtree: &std::path::Path,
    request: AgainstRequest<'_>,
    committed_only: bool,
    force: bool,
) -> Result<Option<ProbedRepo>> {
    let live = ancestry::live_ancestry(wtree, full_ancestry)?;
    if live.is_empty() {
        // No stored ancestor resolves in this worktree — soft-skip the repo
        // rather than failing the whole task, consistent with `write_targets`
        // and the "don't fail the whole task for one repo" rule.
        return Ok(None);
    }
    let resolved = ancestry::resolve_against(&live, request)?;
    let against = resolved.against.to_string();
    let against_fallback = resolved.fallback;
    let (ahead, _behind) = wt::ahead_behind(wtree, &against, branch)?;
    let porcelain = wt::run("git", &["status", "--porcelain"], Some(wtree))?;
    let changed = wt::porcelain_changed_count(&porcelain);
    let dirty = changed > 0;
    let included = should_include(ahead, dirty, committed_only, force);
    let (dirty_out, changed_out) = if committed_only {
        (false, 0)
    } else {
        (dirty, changed)
    };
    let merge_base = wt::merge_base(wtree, &against, branch)?;
    Ok(Some(ProbedRepo {
        name: name.to_string(),
        ancestry: full_ancestry.to_vec(),
        ancestry_live: live,
        against,
        against_fallback,
        branch: branch.to_string(),
        wtree: wtree.to_path_buf(),
        merge_base,
        ahead,
        dirty: dirty_out,
        changed: changed_out,
        included,
    }))
}

fn write_targets(
    ctx: &Ctx,
    task: &str,
    m: &Manifest,
    names: &[String],
    out: &mut dyn Write,
) -> Result<()> {
    let mut per_repo = Vec::with_capacity(names.len());
    for name in names {
        let entry = m.repo(name).expect("repo in manifest");
        let wtree = ctx.repo_worktree(task, name);
        let live = ancestry::live_ancestry(&wtree, &entry.ancestry)?;
        per_repo.push((entry.ancestry.clone(), live));
    }
    let targets = ancestry::diff_targets(&per_repo)
        .into_iter()
        .map(|t| crate::json_out::DiffTarget {
            name: t.name,
            is_default: t.is_default,
            is_nearest: t.is_nearest,
        })
        .collect();
    crate::json_out::write(
        out,
        &crate::json_out::DiffTargetsOut {
            task: task.to_string(),
            targets,
        },
    )
}

fn diff_argv(color: bool, flags: &[String], range: Option<&str>) -> Vec<String> {
    let mut argv = vec!["diff".to_string()];
    if color {
        argv.push("--color=always".into());
    }
    argv.extend(flags.iter().cloned());
    if let Some(range) = range {
        argv.push(range.into());
    }
    argv
}

pub(crate) fn should_include(ahead: u64, dirty: bool, committed_only: bool, force: bool) -> bool {
    if force {
        return true;
    }
    if ahead > 0 {
        return true;
    }
    !committed_only && dirty
}

pub(crate) fn range_str(against: &str, branch: &str) -> String {
    format!("{against}...{branch}")
}

pub(crate) fn render_header(
    name: &str,
    against: &str,
    branch: &str,
    ahead: u64,
    dirty: bool,
) -> String {
    let mut line = format!("══ {name}  {against}...{branch}");
    if ahead > 0 {
        line.push_str(&format!("  +{ahead}"));
    }
    if dirty {
        if ahead > 0 {
            line.push_str(" · dirty");
        } else {
            line.push_str("  · dirty");
        }
    }
    line
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::manifest::Manifest;
    use serde_json::Value;
    use std::path::PathBuf;

    fn setup_task_repo(tmp: &tempfile::TempDir, task: &str, repo: &str) -> (Ctx, PathBuf) {
        setup_task_repo_with_ancestry(tmp, task, repo, vec!["main".into()])
    }

    fn setup_task_repo_with_ancestry(
        tmp: &tempfile::TempDir,
        task: &str,
        repo: &str,
        ancestry: Vec<String>,
    ) -> (Ctx, PathBuf) {
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg: Config::parse(&format!("[[repositories]]\nname = \"{repo}\"\n")).unwrap(),
        };
        let wtree = ctx.repo_worktree(task, repo);
        std::fs::create_dir_all(&wtree).unwrap();
        let git = |args: &[&str]| crate::wt::run("git", args, Some(&wtree)).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "test"]);
        std::fs::write(wtree.join("a.txt"), "a\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "base"]);
        git(&["checkout", "-b", task]);
        Manifest::new(task, vec![(repo.into(), ancestry)])
            .save(&ctx.task_dir(task))
            .unwrap();
        (ctx, wtree)
    }

    fn default_opts() -> DiffOptions {
        DiffOptions {
            repo: None,
            stat: false,
            committed_only: false,
            against: None,
            dirty: None,
            targets: false,
            json: true,
            git_args: Vec::new(),
        }
    }

    fn run_json(ctx: &Ctx, task: &str, opts: DiffOptions) -> Value {
        let mut output = Vec::new();
        run_with_writer(
            ctx,
            task,
            opts,
            false,
            &mut output,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap();
        serde_json::from_slice(&output).unwrap()
    }

    fn run_human(ctx: &Ctx, task: &str, opts: DiffOptions) -> String {
        let mut output = Vec::new();
        run_with_writer(
            ctx,
            task,
            opts,
            false,
            &mut output,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap();
        String::from_utf8(output).unwrap()
    }

    #[test]
    fn selection_matrix() {
        // force always includes
        assert!(should_include(0, false, false, true));
        assert!(should_include(0, false, true, true));
        // ahead includes
        assert!(should_include(1, false, false, false));
        assert!(should_include(1, false, true, false));
        // dirty alone includes unless --committed
        assert!(should_include(0, true, false, false));
        assert!(!should_include(0, true, true, false));
        // clean + no ahead skipped
        assert!(!should_include(0, false, false, false));
        assert!(!should_include(0, false, true, false));
    }

    #[test]
    fn header_formats_ahead_and_dirty() {
        assert_eq!(
            render_header("api", "main", "t", 2, true),
            "══ api  main...t  +2 · dirty"
        );
        assert_eq!(
            render_header("api", "main", "t", 2, false),
            "══ api  main...t  +2"
        );
        assert_eq!(
            render_header("api", "main", "t", 0, true),
            "══ api  main...t  · dirty"
        );
        assert_eq!(
            render_header("api", "main", "t", 0, false),
            "══ api  main...t"
        );
    }

    #[test]
    fn range_is_three_dot() {
        assert_eq!(range_str("main", "feat"), "main...feat");
    }

    #[test]
    fn json_empty_when_clean() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _) = setup_task_repo(&tmp, "task", "repo");
        let value = run_json(&ctx, "task", default_opts());
        assert_eq!(value["repos"].as_array().unwrap().len(), 0);
        assert_eq!(value["against"], "nearest");
        assert_eq!(value["dirty_mode"], "auto");
    }

    #[test]
    fn json_includes_ahead() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, wtree) = setup_task_repo(&tmp, "task", "repo");
        let git = |args: &[&str]| crate::wt::run("git", args, Some(&wtree)).unwrap();
        std::fs::write(wtree.join("a.txt"), "a\nwork\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "work"]);

        let value = run_json(&ctx, "task", default_opts());
        let repos = value["repos"].as_array().unwrap();
        assert_eq!(repos.len(), 1);
        assert!(repos[0]["ahead"].as_u64().unwrap() >= 1);
        assert_eq!(repos[0]["range"], "main...task");
        assert_eq!(repos[0]["against"], "main");
        assert_eq!(repos[0]["base"], "main");
        assert_eq!(repos[0]["against_requested"], "nearest");
        assert_eq!(repos[0]["against_fallback"], false);
        assert!(repos[0]["merge_base"].is_string());
    }

    #[test]
    fn json_includes_dirty_only() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, wtree) = setup_task_repo(&tmp, "task", "repo");
        std::fs::write(wtree.join("b.txt"), "b\n").unwrap();

        let value = run_json(&ctx, "task", default_opts());
        let repos = value["repos"].as_array().unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0]["ahead"], 0);
        assert_eq!(repos[0]["dirty"], true);
        assert!(repos[0]["changed"].as_u64().unwrap() > 0);
    }

    #[test]
    fn json_committed_skips_dirty_only() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, wtree) = setup_task_repo(&tmp, "task", "repo");
        std::fs::write(wtree.join("b.txt"), "b\n").unwrap();

        let mut opts = default_opts();
        opts.committed_only = true;
        let value = run_json(&ctx, "task", opts);
        assert_eq!(value["repos"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn json_force_repo_when_clean() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _) = setup_task_repo(&tmp, "task", "repo");
        let mut opts = default_opts();
        opts.repo = Some("repo".into());
        let value = run_json(&ctx, "task", opts);
        let repos = value["repos"].as_array().unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0]["ahead"], 0);
        assert_eq!(repos[0]["dirty"], false);
        assert_eq!(repos[0]["changed"], 0);
    }

    #[test]
    fn json_unknown_repo_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _) = setup_task_repo(&tmp, "task", "repo");
        let mut opts = default_opts();
        opts.repo = Some("missing".into());
        let mut output = Vec::new();
        let err = run_with_writer(
            &ctx,
            "task",
            opts,
            false,
            &mut output,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("not part of task"));
    }

    #[test]
    fn unknown_task_errors_before_manifest_load() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg: Config::parse("[[repositories]]\nname = \"repo\"\n").unwrap(),
        };
        let mut output = Vec::new();
        let err = run_with_writer(
            &ctx,
            "typo-task",
            default_opts(),
            false,
            &mut output,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("no such task `typo-task`"),
            "{}",
            err
        );
    }

    #[test]
    fn json_committed_zeroes_dirty_when_ahead() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, wtree) = setup_task_repo(&tmp, "task", "repo");
        let git = |args: &[&str]| crate::wt::run("git", args, Some(&wtree)).unwrap();
        std::fs::write(wtree.join("a.txt"), "a\nwork\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "work"]);
        std::fs::write(wtree.join("dirt.txt"), "dirt\n").unwrap();

        let mut opts = default_opts();
        opts.committed_only = true;
        let value = run_json(&ctx, "task", opts);
        let repos = value["repos"].as_array().unwrap();
        assert_eq!(repos.len(), 1);
        assert!(repos[0]["ahead"].as_u64().unwrap() >= 1);
        assert_eq!(repos[0]["dirty"], false);
        assert_eq!(repos[0]["changed"], 0);
    }

    fn human_opts() -> DiffOptions {
        DiffOptions {
            repo: None,
            stat: false,
            committed_only: false,
            against: None,
            dirty: None,
            targets: false,
            json: false,
            git_args: Vec::new(),
        }
    }

    #[test]
    fn human_nothing_to_diff() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _) = setup_task_repo(&tmp, "task", "repo");
        let out = run_human(&ctx, "task", human_opts());
        assert!(out.contains("nothing to diff in task"));
    }

    #[test]
    fn human_shows_header_and_stat_for_ahead() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, wtree) = setup_task_repo(&tmp, "task", "repo");
        let git = |args: &[&str]| crate::wt::run("git", args, Some(&wtree)).unwrap();
        std::fs::write(wtree.join("a.txt"), "a\nwork\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "work"]);

        let mut opts = human_opts();
        opts.stat = true;
        let out = run_human(&ctx, "task", opts);
        assert!(out.contains("══ repo  main...task"));
        assert!(out.contains("+1") || out.contains("+2"));
        assert!(
            out.contains("files changed") || out.contains('|'),
            "expected --stat summary, got: {out:?}"
        );
    }

    #[test]
    fn human_shows_working_tree_for_dirty() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, wtree) = setup_task_repo(&tmp, "task", "repo");
        std::fs::write(wtree.join("b.txt"), "b\n").unwrap();

        let out = run_human(&ctx, "task", human_opts());
        assert!(out.contains("· dirty"));
        assert!(out.contains("b.txt") || out.contains("?? b.txt"));
    }

    #[test]
    fn human_committed_omits_dirty_section() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, wtree) = setup_task_repo(&tmp, "task", "repo");
        let git = |args: &[&str]| crate::wt::run("git", args, Some(&wtree)).unwrap();
        std::fs::write(wtree.join("a.txt"), "a\nwork\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "work"]);
        std::fs::write(wtree.join("dirt.txt"), "dirt\n").unwrap();

        let mut opts = human_opts();
        opts.committed_only = true;
        let out = run_human(&ctx, "task", opts);
        assert!(!out.contains("dirt.txt"));
    }

    // Regression: nested tasks store the parent branch as the nearest
    // ancestry entry. Once `mt rm` deletes that branch, `mt diff` used to
    // hard-fail with "unknown revision" instead of falling back to the next
    // live entry (the repo default).
    #[test]
    fn deleted_parent_still_diffs_against_default() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, wtree) =
            setup_task_repo_with_ancestry(&tmp, "task", "repo", vec!["main".into(), "gone".into()]);
        let git = |args: &[&str]| crate::wt::run("git", args, Some(&wtree)).unwrap();
        std::fs::write(wtree.join("a.txt"), "a\nwork\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "work"]);

        let mut opts = default_opts();
        opts.against = Some("nearest".into());
        let value = run_json(&ctx, "task", opts);
        let repos = value["repos"].as_array().unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0]["against"], "main");
        assert_eq!(repos[0]["ancestry_live"], serde_json::json!(["main"]));
        assert!(repos[0]["ahead"].as_u64().unwrap() >= 1);
    }

    #[test]
    fn against_named_ref_differs_from_nearest() {
        // A nested task: `task` forks from `parent`, which itself forked from
        // `main`. Vs `parent` must show only the task's own commit; vs `main`
        // must also include `parent`'s commit — the whole point of letting
        // `--against` pick a different chain node than the stored nearest.
        let tmp = tempfile::tempdir().unwrap();
        let task = "task";
        let repo = "repo";
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg: Config::parse(&format!("[[repositories]]\nname = \"{repo}\"\n")).unwrap(),
        };
        let wtree = ctx.repo_worktree(task, repo);
        std::fs::create_dir_all(&wtree).unwrap();
        let git = |args: &[&str]| crate::wt::run("git", args, Some(&wtree)).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "test"]);
        std::fs::write(wtree.join("a.txt"), "a\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "base"]);
        git(&["checkout", "-b", "parent"]);
        std::fs::write(wtree.join("p.txt"), "p\n").unwrap();
        git(&["add", "p.txt"]);
        git(&["commit", "-m", "parent-work"]);
        git(&["checkout", "-b", task]);
        std::fs::write(wtree.join("t.txt"), "t\n").unwrap();
        git(&["add", "t.txt"]);
        git(&["commit", "-m", "task-work"]);
        Manifest::new(task, vec![(repo.into(), vec!["main".into(), "parent".into()])])
            .save(&ctx.task_dir(task))
            .unwrap();

        let mut opts = default_opts();
        opts.against = Some("parent".into());
        let value = run_json(&ctx, task, opts);
        let vs_parent = value["repos"][0]["ahead"].as_u64().unwrap();
        assert_eq!(value["repos"][0]["against"], "parent");
        assert_eq!(value["repos"][0]["against_fallback"], false);
        assert_eq!(vs_parent, 1);

        let mut opts = default_opts();
        opts.against = Some("main".into());
        let value = run_json(&ctx, task, opts);
        let vs_main = value["repos"][0]["ahead"].as_u64().unwrap();
        assert_eq!(value["repos"][0]["against"], "main");

        assert!(
            vs_main > vs_parent,
            "vs main ({vs_main}) should include parent's own commit on top of vs parent ({vs_parent})"
        );
    }

    #[test]
    fn against_named_ref_missing_in_one_repo_succeeds_per_repo_fallback() {
        // Multi-repo: repo-a has `parent` live; repo-b does not. Bail gate is
        // all(|p| p.against_fallback) — one non-fallback repo prevents the
        // hard-fail that fires only when every repo fell back.
        let tmp = tempfile::tempdir().unwrap();
        let task = "task";
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg: Config::parse(
                "[[repositories]]\nname = \"repo-a\"\n\n[[repositories]]\nname = \"repo-b\"\n",
            )
            .unwrap(),
        };

        let wtree_a = ctx.repo_worktree(task, "repo-a");
        std::fs::create_dir_all(&wtree_a).unwrap();
        let git_a = |args: &[&str]| crate::wt::run("git", args, Some(&wtree_a)).unwrap();
        git_a(&["init", "-b", "main"]);
        git_a(&["config", "user.email", "test@example.com"]);
        git_a(&["config", "user.name", "test"]);
        std::fs::write(wtree_a.join("a.txt"), "a\n").unwrap();
        git_a(&["add", "a.txt"]);
        git_a(&["commit", "-m", "base"]);
        git_a(&["checkout", "-b", "parent"]);
        std::fs::write(wtree_a.join("p.txt"), "p\n").unwrap();
        git_a(&["add", "p.txt"]);
        git_a(&["commit", "-m", "parent-work"]);
        git_a(&["checkout", "-b", task]);
        std::fs::write(wtree_a.join("t.txt"), "t\n").unwrap();
        git_a(&["add", "t.txt"]);
        git_a(&["commit", "-m", "task-work-a"]);

        let wtree_b = ctx.repo_worktree(task, "repo-b");
        std::fs::create_dir_all(&wtree_b).unwrap();
        let git_b = |args: &[&str]| crate::wt::run("git", args, Some(&wtree_b)).unwrap();
        git_b(&["init", "-b", "main"]);
        git_b(&["config", "user.email", "test@example.com"]);
        git_b(&["config", "user.name", "test"]);
        std::fs::write(wtree_b.join("b.txt"), "b\n").unwrap();
        git_b(&["add", "b.txt"]);
        git_b(&["commit", "-m", "base"]);
        git_b(&["checkout", "-b", task]);
        std::fs::write(wtree_b.join("b2.txt"), "b2\n").unwrap();
        git_b(&["add", "b2.txt"]);
        git_b(&["commit", "-m", "task-work-b"]);
        std::fs::write(wtree_b.join("b3.txt"), "b3\n").unwrap();
        git_b(&["add", "b3.txt"]);
        git_b(&["commit", "-m", "task-work-b2"]);

        Manifest::new(
            task,
            vec![
                ("repo-a".into(), vec!["main".into(), "parent".into()]),
                ("repo-b".into(), vec!["main".into()]),
            ],
        )
        .save(&ctx.task_dir(task))
        .unwrap();

        let mut opts = default_opts();
        opts.against = Some("parent".into());
        let value = run_json(&ctx, task, opts);
        let repos = value["repos"].as_array().unwrap();
        assert_eq!(repos.len(), 2, "{repos:?}");

        let mut by_name = std::collections::BTreeMap::new();
        for repo in repos {
            by_name.insert(repo["name"].as_str().unwrap(), repo);
        }

        let repo_a = by_name["repo-a"];
        let repo_b = by_name["repo-b"];
        assert_eq!(repo_a["against"], "parent");
        assert_eq!(repo_a["against_fallback"], false);
        assert_eq!(repo_a["ahead"], 1);
        assert_eq!(repo_a["range"], "parent...task");

        assert_eq!(repo_b["against"], "main");
        assert_eq!(repo_b["against_fallback"], true);
        assert_eq!(repo_b["ahead"], 2);
        assert_eq!(repo_b["range"], "main...task");
    }

    // Regression: a repo whose entire stored ancestry has rotted away (every
    // entry unresolvable in that worktree) must be soft-skipped, not abort
    // the whole task — mirrors `write_targets`' handling of the same case and
    // the spec rule "do not fail the whole task for one repo mismatch".
    #[test]
    fn repo_with_fully_unresolvable_ancestry_is_omitted_not_fatal() {
        let tmp = tempfile::tempdir().unwrap();
        let task = "task";
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg: Config::parse(
                "[[repositories]]\nname = \"dead\"\n\n[[repositories]]\nname = \"alive\"\n",
            )
            .unwrap(),
        };

        // `dead`: worktree exists, but every stored ancestry entry is a ref
        // that was never created here — `live_ancestry` resolves to empty.
        let wtree_dead = ctx.repo_worktree(task, "dead");
        std::fs::create_dir_all(&wtree_dead).unwrap();
        let git_dead = |args: &[&str]| crate::wt::run("git", args, Some(&wtree_dead)).unwrap();
        git_dead(&["init", "-b", task]);
        git_dead(&["config", "user.email", "test@example.com"]);
        git_dead(&["config", "user.name", "test"]);
        std::fs::write(wtree_dead.join("d.txt"), "d\n").unwrap();
        git_dead(&["add", "d.txt"]);
        git_dead(&["commit", "-m", "base"]);

        // `alive`: healthy, ahead of its live ancestor.
        let wtree_alive = ctx.repo_worktree(task, "alive");
        std::fs::create_dir_all(&wtree_alive).unwrap();
        let git_alive = |args: &[&str]| crate::wt::run("git", args, Some(&wtree_alive)).unwrap();
        git_alive(&["init", "-b", "main"]);
        git_alive(&["config", "user.email", "test@example.com"]);
        git_alive(&["config", "user.name", "test"]);
        std::fs::write(wtree_alive.join("a.txt"), "a\n").unwrap();
        git_alive(&["add", "a.txt"]);
        git_alive(&["commit", "-m", "base"]);
        git_alive(&["checkout", "-b", task]);
        std::fs::write(wtree_alive.join("t.txt"), "t\n").unwrap();
        git_alive(&["add", "t.txt"]);
        git_alive(&["commit", "-m", "task-work"]);

        Manifest::new(
            task,
            vec![
                ("dead".into(), vec!["main".into(), "gone-parent".into()]),
                ("alive".into(), vec!["main".into()]),
            ],
        )
        .save(&ctx.task_dir(task))
        .unwrap();

        let value = run_json(&ctx, task, default_opts());
        let repos = value["repos"].as_array().unwrap();
        let names: Vec<&str> = repos.iter().map(|r| r["name"].as_str().unwrap()).collect();
        assert_eq!(names, vec!["alive"], "{repos:?}");
    }

    #[test]
    fn against_named_ref_missing_everywhere_bails() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _) = setup_task_repo(&tmp, "task", "repo");
        let mut opts = default_opts();
        opts.against = Some("no-such-ref".into());
        let mut output = Vec::new();
        let err = run_with_writer(
            &ctx,
            "task",
            opts,
            false,
            &mut output,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap_err();
        assert!(
            err.to_string().contains("against `no-such-ref` not found in any repo"),
            "{err}"
        );
        assert!(output.is_empty());
    }

    #[test]
    fn against_named_ref_on_repoless_task_does_not_bail() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg: Config::parse("[[repositories]]\nname = \"_unused\"\ndefault = false\n").unwrap(),
        };
        std::fs::create_dir_all(ctx.task_dir("task")).unwrap();
        Manifest::new("task", Vec::new())
            .save(&ctx.task_dir("task"))
            .unwrap();

        let mut opts = default_opts();
        opts.against = Some("no-such-ref".into());
        let value = run_json(&ctx, "task", opts);
        assert_eq!(value["repos"].as_array().unwrap().len(), 0);
    }

    #[test]
    fn dirty_omit_excludes_dirty_only_repo() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, wtree) = setup_task_repo(&tmp, "task", "repo");
        std::fs::write(wtree.join("b.txt"), "b\n").unwrap();

        let mut opts = default_opts();
        opts.dirty = Some(DirtyMode::Omit);
        let value = run_json(&ctx, "task", opts);
        assert_eq!(value["repos"].as_array().unwrap().len(), 0);
        assert_eq!(value["dirty_mode"], "omit");
    }

    #[test]
    fn dirty_include_reports_dirty_mode() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, wtree) = setup_task_repo(&tmp, "task", "repo");
        std::fs::write(wtree.join("b.txt"), "b\n").unwrap();

        let mut opts = default_opts();
        opts.dirty = Some(DirtyMode::Include);
        let value = run_json(&ctx, "task", opts);
        let repos = value["repos"].as_array().unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0]["dirty"], true);
        assert_eq!(value["dirty_mode"], "include");
    }

    #[test]
    fn dirty_include_overrides_committed_only() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, wtree) = setup_task_repo(&tmp, "task", "repo");
        std::fs::write(wtree.join("b.txt"), "b\n").unwrap();

        let mut opts = default_opts();
        opts.committed_only = true;
        opts.dirty = Some(DirtyMode::Include);
        let value = run_json(&ctx, "task", opts);
        let repos = value["repos"].as_array().unwrap();
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0]["dirty"], true);
        assert_eq!(value["dirty_mode"], "include");
    }

    #[test]
    fn targets_without_json_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _) = setup_task_repo(&tmp, "task", "repo");
        let mut opts = human_opts();
        opts.targets = true;
        let mut output = Vec::new();
        let err = run_with_writer(
            &ctx,
            "task",
            opts,
            false,
            &mut output,
            &mut crate::bench::Bench::disabled(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("--targets requires --json"));
    }

    #[test]
    fn targets_json_lists_live_ancestors_nearest_first() {
        let tmp = tempfile::tempdir().unwrap();
        let (ctx, _) = setup_task_repo_with_ancestry(
            &tmp,
            "task",
            "repo",
            vec!["main".into(), "gone".into()],
        );
        let mut opts = default_opts();
        opts.targets = true;
        let value = run_json(&ctx, "task", opts);
        let targets = value["targets"].as_array().unwrap();
        assert_eq!(targets.len(), 1, "gone must be filtered out: {targets:?}");
        assert_eq!(targets[0]["name"], "main");
        assert_eq!(targets[0]["is_default"], true);
        assert_eq!(targets[0]["is_nearest"], true);
    }
}
