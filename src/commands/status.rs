use anyhow::Result;
use std::io::Write;
use std::path::PathBuf;

use crate::commands::push;
use crate::commands::Ctx;
use crate::manifest::{Manifest, RepoSource};
use crate::term::{self, Style};
use crate::wt;

struct RepoRow {
    name: String,
    base: String,
    branch: String,
    source: RepoSource,
    worktree: PathBuf,
    ahead: u64,
    behind: u64,
    dirty: bool,
    changed: u64,
    push_state: wt::PushState,
    head: String,
    subject: String,
    pr_url: Option<String>,
}

pub fn run(ctx: &Ctx, task: Option<&str>, json: bool) -> Result<()> {
    run_with_writer(
        ctx,
        task,
        json,
        term::stdout_color_enabled(),
        &mut std::io::stdout().lock(),
    )
}

fn run_with_writer(
    ctx: &Ctx,
    task: Option<&str>,
    json: bool,
    color: bool,
    output: &mut dyn Write,
) -> Result<()> {
    // An explicit task name is a lookup, not a scan: a typo must fail loudly
    // as "no such task", not fall through to the same generic message an
    // empty workspace gets ("No active tasks.") — that reading told the user
    // their whole workspace was empty when in fact other tasks existed.
    let explicit = task.is_some();
    let tasks = match task {
        Some(t) => {
            if !ctx.task_dir(t).join(".mt.toml").is_file() {
                anyhow::bail!("no such task `{t}` under {}", ctx.trees_dir().display());
            }
            vec![t.to_string()]
        }
        None => list_tasks(ctx)?,
    };
    let style = Style::new(color);
    let mut tasks_out = Vec::with_capacity(tasks.len());
    let mut human_blocks = Vec::new();
    let pr_template = ctx.cfg.push.as_ref().and_then(|p| p.pr_url.as_deref());

    for t in tasks {
        let task_dir = ctx.task_dir(&t);
        let m = match Manifest::load(&task_dir) {
            Ok(m) => m,
            Err(e) if explicit => return Err(e.context(format!("loading task `{t}`"))),
            Err(e) => {
                eprintln!("skip `{t}`: {e}");
                continue;
            }
        };

        let mut rows = Vec::with_capacity(m.repos.len());
        for r in &m.repos {
            let branch = r.branch_name(&t);
            let wtree = ctx.repo_worktree(&t, &r.name);
            let nearest = r.nearest();
            let (ahead, behind) = wt::ahead_behind(&wtree, nearest, branch)?;
            // Derived from git, not from the manifest's `pushed` flag: that flag
            // is only set by `mt push`, so it misreports any branch pushed by
            // other means and never resets when new commits land.
            let push_state = wt::push_state(&wtree, nearest, branch)?;
            let porcelain = wt::run("git", &["status", "--porcelain"], Some(&wtree))?;
            let changed = wt::porcelain_changed_count(&porcelain);
            let dirty = changed > 0;
            let (head, subject) = wt::head_subject(&wtree)?;
            let pr_url = match wt::remote_url(&wtree) {
                Ok(url) => push::pr_url(&url, pr_template, branch, nearest),
                Err(_) => None,
            };
            rows.push(RepoRow {
                name: r.name.clone(),
                base: nearest.to_string(),
                branch: branch.to_string(),
                source: r.source,
                worktree: wtree,
                ahead,
                behind,
                dirty,
                changed,
                push_state,
                head,
                subject,
                pr_url,
            });
        }

        let summary = summarize(&rows);
        if json {
            tasks_out.push(crate::json_out::StatusTask {
                task: t,
                summary,
                repos: rows
                    .into_iter()
                    .map(|r| crate::json_out::StatusRepo {
                        name: r.name,
                        base: r.base,
                        branch: r.branch,
                        source: r.source.as_str().to_string(),
                        worktree: r.worktree.display().to_string(),
                        ahead: r.ahead,
                        behind: r.behind,
                        dirty: r.dirty,
                        changed: r.changed,
                        pushed: r.push_state == wt::PushState::Pushed,
                        push_state: push_state_str(r.push_state).to_string(),
                        head: r.head,
                        subject: r.subject,
                        pr_url: r.pr_url,
                    })
                    .collect(),
            });
        } else {
            human_blocks.push(render_task(&t, &rows, style));
        }
    }

    if json {
        return crate::json_out::write(output, &crate::json_out::StatusOut { tasks: tasks_out });
    }

    if human_blocks.is_empty() {
        writeln!(output, "{}", style.dim("No active tasks."))?;
        return Ok(());
    }

    for (i, block) in human_blocks.iter().enumerate() {
        if i > 0 {
            writeln!(output)?;
        }
        write!(output, "{block}")?;
    }
    Ok(())
}

fn summarize(rows: &[RepoRow]) -> crate::json_out::StatusSummary {
    crate::json_out::StatusSummary {
        repos: rows.len() as u64,
        dirty: rows.iter().filter(|r| r.dirty).count() as u64,
        behind: rows.iter().filter(|r| r.behind > 0).count() as u64,
        ahead: rows.iter().filter(|r| r.ahead > 0).count() as u64,
        // Only repos with commits actually waiting to push. A repo with no
        // commits vs base has nothing to push, so counting it as "not pushed"
        // (the old behaviour) was noise on a freshly created task.
        not_pushed: rows
            .iter()
            .filter(|r| r.push_state == wt::PushState::Local)
            .count() as u64,
    }
}

fn push_state_str(state: wt::PushState) -> &'static str {
    match state {
        wt::PushState::NoCommits => "no_commits",
        wt::PushState::Pushed => "pushed",
        wt::PushState::Local => "local",
    }
}

fn render_task(task: &str, rows: &[RepoRow], style: Style) -> String {
    let summary = summarize(rows);
    let glyph = if summary.dirty > 0 || summary.behind > 0 {
        style.yellow("●")
    } else if summary.not_pushed > 0 {
        style.cyan("●")
    } else {
        style.green("●")
    };

    let mut out = String::new();
    out.push_str(&format!("{glyph} {}\n", style.bold(task)));
    out.push_str(&format!("  {}\n", style.dim(summary_line(&summary))));

    if rows.is_empty() {
        out.push_str(&format!("\n  {}\n", style.dim("(no repos)")));
        return out;
    }

    out.push('\n');

    let name_w = rows
        .iter()
        .map(|r| r.name.chars().count())
        .max()
        .unwrap_or(0);
    let sync_w = rows
        .iter()
        .map(|r| sync_plain(r).chars().count())
        .max()
        .unwrap_or(0);
    let state_w = rows
        .iter()
        .map(|r| state_plain(r).chars().count())
        .max()
        .unwrap_or(0);

    for (i, r) in rows.iter().enumerate() {
        let prefix = if i + 1 == rows.len() {
            "└─"
        } else {
            "├─"
        };
        let name = format!("{:<width$}", r.name, width = name_w);
        let sync_pad = " ".repeat(sync_w.saturating_sub(sync_plain(r).chars().count()));
        let state_pad = " ".repeat(state_w.saturating_sub(state_plain(r).chars().count()));
        let base_info = if r.branch == task {
            format!("← {}", r.base)
        } else {
            format!("← {} ({})", r.base, r.branch)
        };
        out.push_str(&format!(
            "  {} {}  {}{}  {}{}  {}\n",
            style.dim(prefix),
            style.bold(name),
            format_sync(r, style),
            sync_pad,
            format_state(r, style),
            state_pad,
            style.dim(base_info),
        ));
    }
    out
}

fn summary_line(summary: &crate::json_out::StatusSummary) -> String {
    let mut parts = vec![format!(
        "{} {}",
        summary.repos,
        if summary.repos == 1 { "repo" } else { "repos" }
    )];
    if summary.dirty > 0 {
        parts.push(format!("{} dirty", summary.dirty));
    }
    if summary.behind > 0 {
        parts.push(format!("{} behind", summary.behind));
    }
    if summary.ahead > 0 {
        parts.push(format!("{} ahead", summary.ahead));
    }
    if summary.not_pushed > 0 {
        parts.push(format!("{} not pushed", summary.not_pushed));
    }
    if summary.dirty == 0 && summary.behind == 0 && summary.not_pushed == 0 {
        parts.push("all clear".into());
    }
    parts.join(" · ")
}

fn sync_plain(r: &RepoRow) -> String {
    if r.ahead == 0 && r.behind == 0 {
        "synced".into()
    } else {
        let mut parts = Vec::new();
        if r.ahead > 0 {
            parts.push(format!("↑{}", r.ahead));
        }
        if r.behind > 0 {
            parts.push(format!("↓{}", r.behind));
        }
        parts.join(" ")
    }
}

fn state_plain(r: &RepoRow) -> String {
    format!(
        "{} · {}",
        if r.dirty { "dirty" } else { "clean" },
        push_label(r.push_state)
    )
}

/// The rendered label for a push state. `state_plain` sizes the column from
/// this, so the styled and plain renderings must use the same text.
fn push_label(state: wt::PushState) -> &'static str {
    match state {
        wt::PushState::NoCommits => "—",
        wt::PushState::Pushed => "pushed",
        wt::PushState::Local => "local",
    }
}

fn format_sync(r: &RepoRow, style: Style) -> String {
    if r.ahead == 0 && r.behind == 0 {
        return style.green("synced").to_string();
    }
    let mut parts = Vec::new();
    if r.ahead > 0 {
        parts.push(style.cyan(format!("↑{}", r.ahead)).to_string());
    }
    if r.behind > 0 {
        parts.push(style.red(format!("↓{}", r.behind)).to_string());
    }
    parts.join(" ")
}

fn format_state(r: &RepoRow, style: Style) -> String {
    let dirty = if r.dirty {
        style.yellow("dirty").to_string()
    } else {
        style.dim("clean").to_string()
    };
    let label = push_label(r.push_state);
    let push = match r.push_state {
        wt::PushState::Pushed => style.green(label).to_string(),
        wt::PushState::Local => style.magenta(label).to_string(),
        wt::PushState::NoCommits => style.dim(label).to_string(),
    };
    format!("{dirty} · {push}")
}

fn list_tasks(ctx: &Ctx) -> Result<Vec<String>> {
    let trees = ctx.trees_dir();
    let mut out = vec![];
    if trees.is_dir() {
        for entry in std::fs::read_dir(&trees)? {
            let entry = entry?;
            if entry.path().join(".mt.toml").is_file() {
                out.push(entry.file_name().to_string_lossy().into_owned());
            }
        }
    }
    out.sort();
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use serde_json::Value;

    fn row(
        name: &str,
        base: &str,
        branch: &str,
        ahead: u64,
        behind: u64,
        dirty: bool,
        push_state: wt::PushState,
    ) -> RepoRow {
        RepoRow {
            name: name.into(),
            base: base.into(),
            branch: branch.into(),
            source: RepoSource::New,
            worktree: PathBuf::from(format!("/tmp/{name}")),
            ahead,
            behind,
            dirty,
            changed: if dirty { 1 } else { 0 },
            push_state,
            head: String::new(),
            subject: String::new(),
            pr_url: None,
        }
    }

    #[test]
    fn json_command_emits_only_json() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg: Config::parse("[[repositories]]\nname = \"_unused\"\ndefault = false\n").unwrap(),
        };
        let task_dir = ctx.task_dir("task");
        std::fs::create_dir_all(&task_dir).unwrap();
        Manifest::new("task", Vec::new()).save(&task_dir).unwrap();
        let mut output = Vec::new();

        run_with_writer(&ctx, Some("task"), true, false, &mut output).unwrap();

        let value: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(value["tasks"][0]["task"], "task");
        assert_eq!(value["tasks"][0]["repos"], serde_json::json!([]));
        assert_eq!(value["tasks"][0]["summary"]["repos"], 0);
        assert!(!String::from_utf8_lossy(&output).contains("●"));
    }

    #[test]
    fn json_status_propagates_git_failure_without_output() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg: Config::parse(
                r#"
[[repositories]]
name = "missing"
"#,
            )
            .unwrap(),
        };
        let task_dir = ctx.task_dir("task");
        std::fs::create_dir_all(&task_dir).unwrap();
        Manifest::new("task", vec![("missing".into(), vec!["main".into()])])
            .save(&task_dir)
            .unwrap();
        let mut output = Vec::new();

        let error = run_with_writer(&ctx, Some("task"), true, false, &mut output).unwrap_err();

        assert!(error.to_string().contains("spawning `git`"));
        assert!(
            output.is_empty(),
            "failed status must not emit plausible JSON"
        );
    }

    // Regression: `status` used to report the manifest's sticky `pushed` bool,
    // which only `mt push` ever set. A task branch pushed with plain `git push`
    // showed "not pushed" forever, contradicting the git-derived `synced` in the
    // same row. Builds a real repo + bare origin so git is the only oracle.
    #[test]
    fn status_reports_hand_pushed_branch_as_pushed() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg: Config::parse("[[repositories]]\nname = \"repo\"\n").unwrap(),
        };
        let task_dir = ctx.task_dir("task");
        let wtree = ctx.repo_worktree("task", "repo");
        std::fs::create_dir_all(&wtree).unwrap();
        let git = |args: &[&str]| crate::wt::run("git", args, Some(&wtree)).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "test"]);
        std::fs::write(wtree.join("a.txt"), "a\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "base"]);
        git(&["checkout", "-b", "task"]);
        std::fs::write(wtree.join("a.txt"), "a\nwork\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "work"]);

        let bare = tmp.path().join("origin.git");
        crate::wt::run(
            "git",
            &[
                "clone",
                "--bare",
                wtree.to_str().unwrap(),
                bare.to_str().unwrap(),
            ],
            None,
        )
        .unwrap();
        git(&["remote", "add", "origin", bare.to_str().unwrap()]);
        // Pushed outside `mt push`, so the manifest flag stays false.
        git(&["push", "-u", "origin", "task"]);

        Manifest::new("task", vec![("repo".into(), vec!["main".into()])])
            .save(&task_dir)
            .unwrap();
        assert!(
            !Manifest::load(&task_dir)
                .unwrap()
                .repo("repo")
                .unwrap()
                .pushed,
            "precondition: the manifest flag must still be false"
        );

        let mut output = Vec::new();
        run_with_writer(&ctx, Some("task"), true, false, &mut output).unwrap();
        let value: Value = serde_json::from_slice(&output).unwrap();

        assert_eq!(value["tasks"][0]["repos"][0]["pushed"], true);
        assert_eq!(value["tasks"][0]["summary"]["not_pushed"], 0);
    }

    #[test]
    fn human_render_matches_tree_dashboard() {
        let task = "web-api-branch-build";
        let rows = vec![
            row("api", "main", task, 2, 0, false, wt::PushState::Pushed),
            row(
                "web",
                "experimental-agents",
                task,
                329,
                0,
                false,
                wt::PushState::Pushed,
            ),
            row(
                "worker",
                "feat-single-routing",
                task,
                10,
                0,
                false,
                wt::PushState::Local,
            ),
        ];
        let text = render_task(task, &rows, Style::new(false));
        assert_eq!(
            text,
            "\
● web-api-branch-build
  3 repos · 3 ahead · 1 not pushed

  ├─ api     ↑2    clean · pushed  ← main
  ├─ web     ↑329  clean · pushed  ← experimental-agents
  └─ worker  ↑10   clean · local   ← feat-single-routing
"
        );
    }

    #[test]
    fn human_render_all_clear_summary() {
        let rows = vec![row(
            "api",
            "main",
            "ok",
            0,
            0,
            false,
            wt::PushState::Pushed,
        )];
        let text = render_task("ok", &rows, Style::new(false));
        assert!(text.contains("1 repo · all clear"));
        assert!(text.contains("synced"));
        assert!(text.contains("clean · pushed"));
    }

    #[test]
    fn human_render_shows_branch_when_it_differs_from_task() {
        let rows = vec![row(
            "api",
            "main",
            "FEAT-7-fax-outgoing",
            1,
            0,
            false,
            wt::PushState::Local,
        )];
        let text = render_task("fax-out", &rows, Style::new(false));
        assert!(text.contains("← main (FEAT-7-fax-outgoing)"));
    }

    #[test]
    fn explicit_missing_task_errors_instead_of_reporting_empty_workspace() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg: Config::parse("[[repositories]]\nname = \"_unused\"\ndefault = false\n").unwrap(),
        };
        // A real, active task exists — the bug this guards against reported
        // "No active tasks." for a typo'd name even though this task is live.
        let task_dir = ctx.task_dir("real-task");
        std::fs::create_dir_all(&task_dir).unwrap();
        Manifest::new("real-task", Vec::new())
            .save(&task_dir)
            .unwrap();

        let mut output = Vec::new();
        let error =
            run_with_writer(&ctx, Some("typo-task"), false, false, &mut output).unwrap_err();

        assert!(
            error.to_string().contains("no such task `typo-task`"),
            "{error}"
        );
        assert!(output.is_empty(), "no output should be written on error");
    }

    #[test]
    fn empty_task_list_prints_friendly_message() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg: Config::parse("[[repositories]]\nname = \"_unused\"\ndefault = false\n").unwrap(),
        };
        let mut output = Vec::new();
        run_with_writer(&ctx, None, false, false, &mut output).unwrap();
        assert_eq!(String::from_utf8_lossy(&output), "No active tasks.\n");
    }
}
