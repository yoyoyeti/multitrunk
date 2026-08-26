use clap::{CommandFactory, Parser, Subcommand};

mod ancestry;
mod bench;
mod commands;
mod config;
mod events;
mod hooks;
mod json_out;
mod json_set;
mod manifest;
mod template;
mod term;
mod wt;

#[derive(Parser)]
#[command(
    name = "mt",
    version,
    about = "multitrunk: multi-repo worktree coordination"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum DirtyArg {
    Omit,
    Include,
}

impl From<DirtyArg> for commands::diff::DirtyMode {
    fn from(value: DirtyArg) -> Self {
        match value {
            DirtyArg::Omit => commands::diff::DirtyMode::Omit,
            DirtyArg::Include => commands::diff::DirtyMode::Include,
        }
    }
}

#[derive(Subcommand)]
enum Command {
    /// Create a task: worktrees across repositories under one branch
    New {
        task: String,
        /// Repos to include (default: [[repositories]] with default = true)
        repos: Vec<String>,
        /// Base branch for all repos (overrides config and per-repo defaults)
        #[arg(long)]
        base: Option<String>,
        /// Emit a single JSON result on stdout
        #[arg(long)]
        json: bool,
        /// Emit NDJSON progress events on stdout (mutually exclusive with --json)
        #[arg(long)]
        events: bool,
        /// Treat every post-create hook as blocking for this run (no deferred child)
        #[arg(long)]
        wait_hooks: bool,
    },
    /// Attach existing origin branches into a task tree
    Attach {
        task: String,
        /// REPO or REPO=BRANCH (default: catalog repos that have origin/<task>)
        repos: Vec<String>,
        /// Emit a single JSON result on stdout
        #[arg(long)]
        json: bool,
        /// Emit NDJSON progress events on stdout (mutually exclusive with --json)
        #[arg(long)]
        events: bool,
        /// Treat every post-create hook as blocking for this run (no deferred child)
        #[arg(long)]
        wait_hooks: bool,
    },
    /// List active tasks
    Ls {
        /// Emit a single JSON result on stdout
        #[arg(long)]
        json: bool,
    },
    /// Print the grouped dir path for a task (for `cd "$(mt cd <task>)"`)
    Cd { task: Option<String> },
    /// Cross-repo status dashboard
    Status {
        task: Option<String>,
        /// Emit a single JSON result on stdout
        #[arg(long)]
        json: bool,
    },
    /// Show changes vs a chosen live ancestor (git diff / --json for tools)
    Diff {
        /// Task name (defaults to the task tree you're in)
        task: Option<String>,
        /// Limit to one repo
        #[arg(short, long)]
        repo: Option<String>,
        /// Pass --stat to git diff
        #[arg(long)]
        stat: bool,
        /// Commits vs base only (ignore working-tree dirt)
        #[arg(long)]
        committed: bool,
        /// Ancestry entry to diff against (omit or "nearest" ⇒ nearest live parent)
        #[arg(long)]
        against: Option<String>,
        /// omit ⇒ commits only; include ⇒ always fold in the working tree
        #[arg(long)]
        dirty: Option<DirtyArg>,
        /// With --json: emit the task's live ancestor labels instead of diffing
        #[arg(long)]
        targets: bool,
        /// Emit structured facts (no patch text)
        #[arg(long)]
        json: bool,
        /// Extra args forwarded to git diff
        #[arg(last = true)]
        git_args: Vec<String>,
    },
    /// Push changed repos' task branch to origin and print PR links
    Push {
        /// Task name (defaults to the task tree you're in)
        task: Option<String>,
        /// Limit to one repo (default: all changed repos)
        #[arg(short, long)]
        repo: Option<String>,
        /// Emit a single JSON result on stdout
        #[arg(long)]
        json: bool,
    },
    /// Remove a task's worktrees and grouped dir
    Rm {
        /// Task name (defaults to the task tree you're in)
        task: Option<String>,
        /// Skip the confirmation prompt
        #[arg(short, long)]
        yes: bool,
        /// Discard uncommitted changes (passes `-f` to `wt remove`)
        #[arg(long)]
        force: bool,
        /// Report what would block removal; mutate nothing
        #[arg(long)]
        check: bool,
        /// Emit a single JSON result on stdout
        #[arg(long)]
        json: bool,
        /// Emit NDJSON progress events on stdout (mutually exclusive with --json)
        #[arg(long)]
        events: bool,
    },
    /// Check tooling and workspace config (non-mutating)
    Doctor,
    /// Print a shell completion script (bash, zsh, fish, elvish, powershell)
    Completion { shell: clap_complete::Shell },
    /// Print task names, one per line (for shell completion helpers)
    #[command(hide = true, name = "__tasks")]
    Tasks,
    /// Idempotently set a string key in a JSON settings file (engine primitive)
    #[command(hide = true, name = "json-set")]
    JsonSet {
        file: String,
        key: String,
        value: String,
    },
    /// Run a task's deferred (non-blocking) post-create hooks (internal;
    /// spawned by `mt new`/`mt attach` — not for direct use).
    #[command(hide = true, name = "__run-deferred-hooks")]
    RunDeferredHooks {
        task: String,
        #[arg(long, value_delimiter = ',')]
        repos: Vec<String>,
    },
}

fn main() -> anyhow::Result<()> {
    // Constructed before argument parsing / config load so a `--events`-mode
    // report can see process startup and config-load costs, not just the
    // command body. Lives for the rest of `main`; its `Drop` flushes on any
    // return path, including an early `?`.
    let mut bench = bench::Bench::from_env();
    bench.mark("process_start");

    let cli = Cli::parse();

    if let Command::JsonSet { file, key, value } = &cli.command {
        json_set::json_set(std::path::Path::new(file), key, value)?;
        return Ok(());
    }

    if let Command::Doctor = cli.command {
        return commands::doctor::run();
    }

    // Completion is independent of workspace config — handle it before Ctx::load
    // so `mt completion zsh` works from anywhere.
    if let Command::Completion { shell } = cli.command {
        let mut cmd = Cli::command();
        let name = cmd.get_name().to_string();
        clap_complete::generate(shell, &mut cmd, name, &mut std::io::stdout());
        return Ok(());
    }

    let ctx = commands::Ctx::load()?;
    bench.mark("config_loaded");
    match cli.command {
        Command::New {
            task,
            repos,
            base,
            json,
            events,
            wait_hooks,
        } => {
            commands::new::validate_output_mode(json, events)?;
            commands::new::run(
                &ctx, &task, repos, base, json, events, wait_hooks, &mut bench,
            )?;
        }
        Command::Attach {
            task,
            repos,
            json,
            events,
            wait_hooks,
        } => {
            commands::new::validate_output_mode(json, events)?;
            commands::attach::run(&ctx, &task, repos, json, events, wait_hooks, &mut bench)?;
        }
        Command::Ls { json } => commands::ls::run(&ctx, json)?,
        Command::Cd { task } => {
            let task = ctx.resolve_task(task.as_deref())?;
            commands::cd::run(&ctx, &task)?
        }
        Command::Status { task, json } => commands::status::run(&ctx, task.as_deref(), json)?,
        Command::Diff {
            task,
            repo,
            stat,
            committed,
            against,
            dirty,
            targets,
            json,
            git_args,
        } => {
            let task = ctx.resolve_task(task.as_deref())?;
            commands::diff::run(
                &ctx,
                &task,
                commands::diff::DiffOptions {
                    repo,
                    stat,
                    committed_only: committed,
                    against,
                    dirty: dirty.map(Into::into),
                    targets,
                    json,
                    git_args,
                },
                &mut bench,
            )?
        }
        Command::Push { task, repo, json } => {
            let task = ctx.resolve_task(task.as_deref())?;
            commands::push::run(&ctx, &task, repo.as_deref(), json)?
        }
        Command::Rm {
            task,
            yes,
            force,
            check,
            json,
            events,
        } => {
            let task = ctx.resolve_task(task.as_deref())?;
            commands::rm::run(
                &ctx,
                &task,
                commands::rm::RmOptions {
                    yes,
                    force,
                    check,
                    json,
                    events,
                },
                &mut bench,
            )?
        }
        Command::Tasks => {
            for name in ctx.task_names() {
                println!("{name}");
            }
        }
        Command::RunDeferredHooks { task, repos } => {
            hooks::run_deferred_hooks(&ctx, &task, &repos);
        }
        Command::Doctor => unreachable!("handled above"),
        Command::Completion { .. } => unreachable!("handled above"),
        Command::JsonSet { .. } => unreachable!("handled above"),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hidden_run_deferred_hooks_subcommand() {
        let cli =
            Cli::try_parse_from(["mt", "__run-deferred-hooks", "task1", "--repos", "a,b"]).unwrap();
        match cli.command {
            Command::RunDeferredHooks { task, repos } => {
                assert_eq!(task, "task1");
                assert_eq!(repos, vec!["a".to_string(), "b".to_string()]);
            }
            _ => panic!("expected RunDeferredHooks"),
        }
    }

    #[test]
    fn parses_hidden_run_deferred_hooks_subcommand_without_repos() {
        let cli = Cli::try_parse_from(["mt", "__run-deferred-hooks", "task1"]).unwrap();
        match cli.command {
            Command::RunDeferredHooks { task, repos } => {
                assert_eq!(task, "task1");
                assert!(repos.is_empty());
            }
            _ => panic!("expected RunDeferredHooks"),
        }
    }

    #[test]
    fn parses_diff_subcommand() {
        let cli = Cli::try_parse_from([
            "mt",
            "diff",
            "t",
            "--repo",
            "a",
            "--stat",
            "--committed",
            "--against",
            "main",
            "--dirty",
            "include",
            "--json",
            "--",
            "--ignore-space-change",
        ])
        .unwrap();
        match cli.command {
            Command::Diff {
                task,
                repo,
                stat,
                committed,
                against,
                dirty,
                targets,
                json,
                git_args,
            } => {
                assert_eq!(task.as_deref(), Some("t"));
                assert_eq!(repo.as_deref(), Some("a"));
                assert!(stat && committed && json);
                assert_eq!(against.as_deref(), Some("main"));
                assert_eq!(dirty, Some(DirtyArg::Include));
                assert!(!targets);
                assert_eq!(git_args, vec!["--ignore-space-change"]);
            }
            _ => panic!("expected Diff"),
        }
    }

    #[test]
    fn parses_diff_targets_flag() {
        let cli = Cli::try_parse_from(["mt", "diff", "t", "--targets", "--json"]).unwrap();
        match cli.command {
            Command::Diff { targets, dirty, .. } => {
                assert!(targets);
                assert_eq!(dirty, None);
            }
            _ => panic!("expected Diff"),
        }
    }

    #[test]
    fn rm_parses_check_force_and_output_flags() {
        let cli = Cli::try_parse_from(["mt", "rm", "t", "--check", "--events"]).unwrap();
        match cli.command {
            Command::Rm {
                task,
                yes,
                force,
                check,
                json,
                events,
            } => {
                assert_eq!(task.as_deref(), Some("t"));
                assert!(!yes);
                assert!(!force);
                assert!(check);
                assert!(!json);
                assert!(events);
            }
            _ => panic!("expected Rm"),
        }

        let cli = Cli::try_parse_from(["mt", "rm", "t", "-y", "--force"]).unwrap();
        match cli.command {
            Command::Rm { yes, force, .. } => {
                assert!(yes);
                assert!(force);
            }
            _ => panic!("expected Rm"),
        }
    }
}
