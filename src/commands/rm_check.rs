use std::path::Path;

use anyhow::Result;

use crate::commands::Ctx;
use crate::manifest::Manifest;

pub const MAX_SAMPLE_PATHS: usize = 5;

#[derive(Debug, Clone, PartialEq)]
pub struct RepoCheck {
    pub name: String,
    pub untracked: u64,
    pub modified: u64,
    pub staged: u64,
    /// Commits on the task branch that `origin/<branch>` does not have. These
    /// block removal too: `mt rm` deletes the branch with `git branch -D`, so
    /// committed-but-unpushed work is discarded just as silently as a dirty
    /// tree — and a `git status` probe cannot see it, which is why this is a
    /// separate signal rather than another porcelain bucket.
    ///
    /// Always 0 for an attached repo, whose branch `mt rm` deliberately leaves
    /// behind (`rm::should_delete_local_branch`); its commits are not at risk,
    /// so counting them would block removal over nothing.
    pub unpushed: u64,
    pub blocked: bool,
    pub paths: Vec<String>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct TaskCheck {
    pub task: String,
    pub blocked: bool,
    pub repos: Vec<RepoCheck>,
}

pub trait StatusProbe {
    fn porcelain(&self, worktree: &Path) -> Result<String>;

    /// Commits on `branch` not yet on `origin/<branch>`; `None` when there are
    /// no commits vs `base` at all. Offline by design (see `wt::unpushed_count`)
    /// — a network fetch here would run on every `mt rm` and every herdr
    /// teardown keypress.
    fn unpushed(&self, worktree: &Path, base: &str, branch: &str) -> Result<Option<u64>>;
}

pub struct GitStatusProbe;

impl StatusProbe for GitStatusProbe {
    fn porcelain(&self, worktree: &Path) -> Result<String> {
        crate::wt::run("git", &["status", "--porcelain", "-uall"], Some(worktree))
    }

    fn unpushed(&self, worktree: &Path, base: &str, branch: &str) -> Result<Option<u64>> {
        crate::wt::unpushed_count(worktree, base, branch)
    }
}

/// Bucket one repo's porcelain output and fold in its unpushed-commit count.
/// `blocked` is this module's judgment and the only thing downstream consumers
/// are allowed to act on: a probe error in *either* signal is blocked with zero
/// counts, because a repo we cannot fully inspect must not be silently removed.
///
/// `unpushed` is `Ok(None)` both for "no commits vs base" and for a repo whose
/// branch survives removal (attached) — in neither case is there commit work to
/// lose.
pub fn classify(name: &str, porcelain: Result<String>, unpushed: Result<Option<u64>>) -> RepoCheck {
    let mut check = RepoCheck {
        name: name.to_string(),
        untracked: 0,
        modified: 0,
        staged: 0,
        unpushed: 0,
        blocked: false,
        paths: Vec::new(),
        error: None,
    };

    let porcelain = match porcelain {
        Ok(text) => text,
        Err(error) => {
            check.blocked = true;
            check.error = Some(format!("{error:#}"));
            return check;
        }
    };

    match unpushed {
        Ok(count) => check.unpushed = count.unwrap_or(0),
        Err(error) => {
            check.blocked = true;
            check.error = Some(format!("{error:#}"));
            return check;
        }
    }

    for line in porcelain.lines() {
        if line.trim().is_empty() {
            continue;
        }
        if line.starts_with("??") {
            check.untracked += 1;
        } else if line.len() >= 4 && !matches!(line.as_bytes()[0], b' ' | b'?') {
            check.staged += 1;
        } else {
            check.modified += 1;
        }
        if check.paths.len() < MAX_SAMPLE_PATHS {
            check.paths.push(sample_path(line));
        }
    }

    check.blocked = check.untracked + check.modified + check.staged + check.unpushed > 0;
    check
}

/// The displayable path for one porcelain entry. Two porcelain details make the
/// raw tail wrong to show a user: a rename/copy renders as `old -> new` (the
/// *destination* is what still exists on disk), and a path with non-ASCII or
/// control bytes is C-quoted with octal escapes (`"caf\303\251.txt"`), which
/// would reach the popup with its quotes and escapes intact.
fn sample_path(line: &str) -> String {
    let code = line.get(..2).unwrap_or("");
    let payload = line.get(3..).unwrap_or(line).trim();
    let payload = if code.contains('R') || code.contains('C') {
        rename_destination(payload)
    } else {
        payload
    };
    unquote(payload)
}

/// The `to` side of a porcelain `from -> to` pair. A quoted source is delimited
/// unambiguously by its closing quote; an unquoted one is split on the first
/// ` -> `, which is porcelain v1's own (inherently ambiguous) encoding.
fn rename_destination(payload: &str) -> &str {
    if payload.starts_with('"') {
        if let Some(end) = closing_quote(payload) {
            if let Some(rest) = payload[end + 1..].strip_prefix(" -> ") {
                return rest;
            }
        }
    }
    payload
        .split_once(" -> ")
        .map(|(_, to)| to)
        .unwrap_or(payload)
}

/// Byte index of the `"` closing a leading quoted path, skipping escaped ones.
fn closing_quote(quoted: &str) -> Option<usize> {
    let bytes = quoted.as_bytes();
    let mut index = 1;
    while index < bytes.len() {
        match bytes[index] {
            b'\\' => index += 2,
            b'"' => return Some(index),
            _ => index += 1,
        }
    }
    None
}

/// Decode git's C-style quoting (`core.quotepath`): octal byte escapes plus the
/// usual `\n`/`\t`/`\"`/`\\` forms. Bytes are reassembled first so a multi-byte
/// UTF-8 character split across escapes decodes as one character.
fn unquote(path: &str) -> String {
    if !path.starts_with('"') {
        return path.to_string();
    }
    let Some(end) = closing_quote(path) else {
        return path.to_string();
    };
    let body = &path.as_bytes()[1..end];
    let mut out: Vec<u8> = Vec::with_capacity(body.len());
    let mut index = 0;
    while index < body.len() {
        if body[index] != b'\\' || index + 1 >= body.len() {
            out.push(body[index]);
            index += 1;
            continue;
        }
        let escape = body[index + 1];
        index += 2;
        match escape {
            b'n' => out.push(b'\n'),
            b't' => out.push(b'\t'),
            b'r' => out.push(b'\r'),
            b'a' => out.push(0x07),
            b'b' => out.push(0x08),
            b'f' => out.push(0x0c),
            b'v' => out.push(0x0b),
            b'0'..=b'7' => {
                let mut value = u32::from(escape - b'0');
                let mut digits = 1;
                while digits < 3 && index < body.len() && (b'0'..=b'7').contains(&body[index]) {
                    value = value * 8 + u32::from(body[index] - b'0');
                    index += 1;
                    digits += 1;
                }
                out.push(value as u8);
            }
            other => out.push(other),
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub fn check_task(ctx: &Ctx, task: &str, probe: &dyn StatusProbe) -> Result<TaskCheck> {
    let task_dir = ctx.task_dir(task);
    if !task_dir.join(".mt.toml").is_file() {
        anyhow::bail!("no such task `{task}` under {}", ctx.trees_dir().display());
    }
    let manifest = Manifest::load(&task_dir)?;

    let mut repos = Vec::with_capacity(manifest.repos.len());
    for entry in &manifest.repos {
        let worktree = ctx.repo_worktree(task, &entry.name);
        // A worktree that is already gone cannot block removal; `mt rm`'s
        // per-repo loop skips it too.
        if !worktree.exists() {
            repos.push(RepoCheck {
                name: entry.name.clone(),
                untracked: 0,
                modified: 0,
                staged: 0,
                unpushed: 0,
                blocked: false,
                paths: Vec::new(),
                error: None,
            });
            continue;
        }
        // Only a branch mt will delete can lose commits. An attached branch
        // outlives `rm`, so probing it would block removal over work that is
        // in no danger.
        let unpushed = if crate::commands::rm::should_delete_local_branch(entry.source) {
            probe.unpushed(&worktree, entry.nearest(), entry.branch_name(task))
        } else {
            Ok(None)
        };
        repos.push(classify(&entry.name, probe.porcelain(&worktree), unpushed));
    }

    Ok(TaskCheck {
        task: task.to_string(),
        blocked: repos.iter().any(|repo| repo.blocked),
        repos,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `classify` for the porcelain-only cases: a branch with no commits vs
    /// base, so the unpushed signal contributes nothing and each test's
    /// assertions are about porcelain bucketing alone.
    fn classify_porcelain(name: &str, porcelain: Result<String>) -> RepoCheck {
        classify(name, porcelain, Ok(None))
    }

    #[test]
    fn clean_repo_is_not_blocked() {
        let check = classify_porcelain("api", Ok(String::new()));
        assert_eq!(
            check,
            RepoCheck {
                name: "api".into(),
                untracked: 0,
                modified: 0,
                staged: 0,
                unpushed: 0,
                blocked: false,
                paths: Vec::new(),
                error: None,
            }
        );
    }

    // The gap this closes: committed work emits no porcelain at all, so the
    // three status counts are 0 and the tree reads "clean" — while `mt rm`
    // deletes the branch with `git branch -D` and the commits go with it.
    #[test]
    fn unpushed_commits_block_a_spotlessly_clean_tree() {
        let check = classify("api", Ok(String::new()), Ok(Some(3)));
        assert_eq!((check.untracked, check.modified, check.staged), (0, 0, 0));
        assert_eq!(check.unpushed, 3);
        assert!(
            check.blocked,
            "committed-but-unpushed work must block removal"
        );
    }

    #[test]
    fn fully_pushed_commits_do_not_block() {
        let check = classify("api", Ok(String::new()), Ok(Some(0)));
        assert_eq!(check.unpushed, 0);
        assert!(!check.blocked);
    }

    // Symmetric with the porcelain probe: an unpushed count we could not
    // compute must not read as zero.
    #[test]
    fn unpushed_probe_failure_is_blocked_with_error() {
        let check = classify(
            "api",
            Ok(String::new()),
            Err(anyhow::anyhow!("bad rev-list")),
        );
        assert!(check.blocked);
        assert_eq!(check.unpushed, 0);
        assert_eq!(check.error.as_deref(), Some("bad rev-list"));
    }

    #[test]
    fn untracked_only_is_blocked_and_counted() {
        let check = classify_porcelain("web", Ok("?? build_out/\n?? scratch.txt\n".into()));
        assert_eq!(check.untracked, 2);
        assert_eq!(check.modified, 0);
        assert_eq!(check.staged, 0);
        assert!(check.blocked);
        assert_eq!(check.paths, vec!["build_out/", "scratch.txt"]);
    }

    #[test]
    fn worktree_modification_counts_as_modified_not_staged() {
        let check = classify_porcelain("api", Ok(" M src/a.rs\n".into()));
        assert_eq!((check.untracked, check.modified, check.staged), (0, 1, 0));
        assert!(check.blocked);
    }

    #[test]
    fn index_entries_count_as_staged() {
        let check = classify_porcelain("api", Ok("M  src/a.rs\nA  src/b.rs\n".into()));
        assert_eq!((check.untracked, check.modified, check.staged), (0, 0, 2));
        assert!(check.blocked);
    }

    #[test]
    fn mixed_states_are_bucketed_independently() {
        let check = classify(
            "web",
            Ok("?? build_out/\n M src/a.rs\nM  src/b.rs\nMM src/c.rs\n".into()),
            Ok(None),
        );
        assert_eq!((check.untracked, check.modified, check.staged), (1, 1, 2));
        assert!(check.blocked);
    }

    // A probe failure must never read as clean: we cannot see the tree, so we
    // must not authorize a silent removal of it.
    #[test]
    fn probe_failure_is_blocked_with_error_and_no_counts() {
        let check = classify_porcelain("web", Err(anyhow::anyhow!("not a git repository")));
        assert!(check.blocked);
        assert_eq!((check.untracked, check.modified, check.staged), (0, 0, 0));
        assert_eq!(check.error.as_deref(), Some("not a git repository"));
        assert!(check.paths.is_empty());
    }

    #[test]
    fn sample_paths_are_capped_but_counts_are_not() {
        let porcelain: String = (0..9).map(|i| format!("?? f{i}\n")).collect();
        let check = classify_porcelain("web", Ok(porcelain));
        assert_eq!(check.untracked, 9);
        assert_eq!(check.paths.len(), MAX_SAMPLE_PATHS);
        assert_eq!(check.paths[0], "f0");
    }

    // Porcelain renders a rename as `old -> new`. The popup shows these paths
    // as "what is at stake", so the surviving destination is the useful half —
    // the raw tail read as a single nonexistent path containing an arrow.
    #[test]
    fn rename_samples_keep_only_the_destination_path() {
        let check = classify(
            "api",
            Ok("R  old.txt -> new.txt\nC  a.txt -> b.txt\n".into()),
            Ok(None),
        );
        assert_eq!(check.paths, vec!["new.txt", "b.txt"]);
    }

    // git C-quotes any path with non-ASCII bytes (default `core.quotepath`),
    // so the raw tail arrives as `"caf\303\251.txt"` — quotes and octal escapes
    // included. The exact byte shapes asserted here and above are what real git
    // emits; `real_git_emits_the_rename_and_quoting_shapes_we_decode` pins that.
    #[test]
    fn quoted_non_ascii_samples_are_unquoted_and_decoded() {
        let check = classify_porcelain("web", Ok("?? \"caf\\303\\251.txt\"\n".into()));
        assert_eq!(check.paths, vec!["café.txt"]);
    }

    // A rename of a non-ASCII path is both cases at once: quoted on both sides
    // of the arrow, so the destination has to be located by its closing quote
    // rather than by splitting on the first ` -> `.
    #[test]
    fn quoted_rename_samples_take_the_decoded_destination() {
        let check = classify(
            "web",
            Ok("R  \"caf\\303\\251.txt\" -> \"th\\303\\251.txt\"\n".into()),
            Ok(None),
        );
        assert_eq!(check.paths, vec!["thé.txt"]);
    }

    // A literal ` -> ` inside a filename is why the quoted form must be split
    // on the quote, not the arrow.
    #[test]
    fn quoted_rename_source_containing_an_arrow_does_not_confuse_the_split() {
        let check = classify_porcelain("web", Ok("R  \"a -> b.txt\" -> \"c.txt\"\n".into()));
        assert_eq!(check.paths, vec!["c.txt"]);
    }

    // Escaped quotes and the usual control escapes decode too, and an
    // unterminated quote falls back to the raw payload rather than panicking.
    #[test]
    fn escapes_decode_and_malformed_quoting_falls_back() {
        assert_eq!(
            classify_porcelain("web", Ok("?? \"say \\\"hi\\\".txt\"\n".into())).paths,
            vec!["say \"hi\".txt"]
        );
        assert_eq!(
            classify_porcelain("web", Ok("?? \"tab\\there.txt\"\n".into())).paths,
            vec!["tab\there.txt"]
        );
        assert_eq!(
            classify_porcelain("web", Ok("?? \"unterminated.txt\n".into())).paths,
            vec!["\"unterminated.txt"]
        );
    }

    #[test]
    fn blank_lines_are_ignored() {
        let check = classify_porcelain("api", Ok("\n?? a\n\n".into()));
        assert_eq!(check.untracked, 1);
        assert_eq!(check.paths, vec!["a"]);
    }

    // The fixtures above are hand-written porcelain; this pins that real git
    // actually emits those exact shapes, so `classify`'s decoding is tested
    // against git's behavior rather than against my guess at it. Without this,
    // the unit tests could agree with a wrong assumption forever.
    #[test]
    fn real_git_emits_the_rename_and_quoting_shapes_we_decode() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path().join("r");
        std::fs::create_dir_all(&repo).unwrap();
        for argv in [
            vec!["init", "-q", "-b", "main"],
            vec!["config", "user.email", "t@e.com"],
            vec!["config", "user.name", "t"],
        ] {
            crate::wt::run("git", &argv, Some(&repo)).unwrap();
        }
        std::fs::write(repo.join("old.txt"), "a\n").unwrap();
        std::fs::write(repo.join("café.txt"), "b\n").unwrap();
        crate::wt::run("git", &["add", "-A"], Some(&repo)).unwrap();
        crate::wt::run("git", &["commit", "-qm", "init"], Some(&repo)).unwrap();
        crate::wt::run("git", &["mv", "old.txt", "new.txt"], Some(&repo)).unwrap();
        crate::wt::run("git", &["mv", "café.txt", "thé.txt"], Some(&repo)).unwrap();
        std::fs::write(repo.join("naïve.txt"), "c\n").unwrap();

        let porcelain = GitStatusProbe.porcelain(&repo).unwrap();

        assert!(
            porcelain.contains("old.txt -> new.txt"),
            "git no longer renders renames as `old -> new`: {porcelain}"
        );
        assert!(
            porcelain.contains("\"caf\\303\\251.txt\" -> \"th\\303\\251.txt\""),
            "git no longer C-quotes non-ASCII paths: {porcelain}"
        );

        let check = classify_porcelain("r", Ok(porcelain));
        let mut paths = check.paths.clone();
        paths.sort();
        assert_eq!(paths, vec!["naïve.txt", "new.txt", "thé.txt"]);
    }

    #[test]
    fn task_is_blocked_when_any_repo_is_blocked() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(&tmp);
        write_task(&tmp, &["api", "web"]);
        let probe = MapProbe::new(&[("api", Ok("")), ("web", Ok("?? build_out/"))]);

        let check = check_task(&ctx, "t", &probe).unwrap();

        assert!(check.blocked);
        assert_eq!(check.task, "t");
        assert_eq!(check.repos.len(), 2);
        assert!(!check.repos[0].blocked);
        assert!(check.repos[1].blocked);
    }

    #[test]
    fn task_is_clean_when_every_repo_is_clean() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(&tmp);
        write_task(&tmp, &["api", "web"]);
        let probe = MapProbe::new(&[("api", Ok("")), ("web", Ok(""))]);

        let check = check_task(&ctx, "t", &probe).unwrap();

        assert!(!check.blocked);
        assert!(check.repos.iter().all(|repo| !repo.blocked));
    }

    // A repo whose worktree is already gone (partial prior removal) has nothing
    // to block on — `mt rm`'s loop skips it, so the check must too.
    #[test]
    fn missing_worktree_is_reported_clean_without_probing() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(&tmp);
        write_task(&tmp, &["api"]);
        std::fs::remove_dir_all(tmp.path().join("trees/t/api")).unwrap();
        let probe = MapProbe::new(&[]);

        let check = check_task(&ctx, "t", &probe).unwrap();

        assert!(!check.blocked);
        assert!(!check.repos[0].blocked);
        assert_eq!(check.repos[0].error, None);
    }

    // The end-to-end shape of the fix: nothing is dirty anywhere, so the old
    // porcelain-only check called the whole task clean and `mt rm` deleted the
    // branch (and its commits) behind a single `y`.
    #[test]
    fn task_with_only_unpushed_commits_is_blocked() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(&tmp);
        write_task(&tmp, &["api", "web"]);
        let probe =
            MapProbe::new(&[("api", Ok("")), ("web", Ok(""))]).with_unpushed(&[("web", 2)]);

        let check = check_task(&ctx, "t", &probe).unwrap();

        assert!(check.blocked, "unpushed commits must block the task");
        assert!(!check.repos[0].blocked);
        assert!(check.repos[1].blocked);
        assert_eq!(check.repos[1].unpushed, 2);
        // Blocked purely on commits: the porcelain buckets stay empty, so a
        // consumer rendering only those would show an empty reason.
        assert_eq!(
            (
                check.repos[1].untracked,
                check.repos[1].modified,
                check.repos[1].staged
            ),
            (0, 0, 0)
        );
    }

    // `mt rm` leaves an attached branch alone (`should_delete_local_branch`), so
    // its commits are never at risk and must not block. Asserted as "never
    // probed" rather than "reported 0" so the exemption cannot be faked by a
    // probe that happens to return zero.
    #[test]
    fn attached_repo_branch_is_not_probed_for_unpushed_commits() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(&tmp);
        write_task_with_sources(&tmp, &[("api", "attach"), ("web", "new")]);
        let probe = MapProbe::new(&[("api", Ok("")), ("web", Ok(""))])
            // Would block if it were consulted.
            .with_unpushed(&[("api", 7), ("web", 0)]);

        let check = check_task(&ctx, "t", &probe).unwrap();

        assert!(!check.blocked);
        assert_eq!(check.repos[0].unpushed, 0);
        let probed: Vec<String> = probe
            .unpushed_probed()
            .into_iter()
            .map(|(repo, _, _)| repo)
            .collect();
        assert_eq!(
            probed,
            vec!["web"],
            "an attached repo's branch survives `rm`, so it must not be probed"
        );
    }

    // The probe has to be asked about the repo's own base and the task branch;
    // passing the task name where a custom `branch` is set would silently
    // measure the wrong ref (and `rev-list` would error on a nonexistent one).
    #[test]
    fn unpushed_probe_receives_the_repos_base_and_task_branch() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(&tmp);
        let task_dir = tmp.path().join("trees/t");
        std::fs::create_dir_all(task_dir.join("api")).unwrap();
        std::fs::write(
            task_dir.join(".mt.toml"),
            "task = \"t\"\n[[repos]]\nname = \"api\"\nbase = \"master\"\nbranch = \"custom-branch\"\n",
        )
        .unwrap();
        let probe = MapProbe::new(&[("api", Ok(""))]);

        check_task(&ctx, "t", &probe).unwrap();

        assert_eq!(
            probe.unpushed_probed(),
            vec![(
                "api".to_string(),
                "master".to_string(),
                "custom-branch".to_string()
            )]
        );
    }

    #[test]
    fn unknown_task_errors() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = test_ctx(&tmp);
        let probe = MapProbe::new(&[]);

        let error = check_task(&ctx, "nope", &probe).unwrap_err();

        assert!(error.to_string().contains("no such task `nope`"));
    }

    fn test_ctx(tmp: &tempfile::TempDir) -> Ctx {
        Ctx {
            root: tmp.path().to_path_buf(),
            cfg: crate::config::Config::parse(
                "[[repositories]]\nname = \"_unused\"\ndefault = false\n",
            )
            .unwrap(),
        }
    }

    fn write_task(tmp: &tempfile::TempDir, repos: &[&str]) {
        write_task_with_sources(tmp, &repos.iter().map(|r| (*r, "new")).collect::<Vec<_>>());
    }

    /// `write_task`, but each repo carries an explicit `source` (`"new"` /
    /// `"attach"`) so the attached-branch exemption can be exercised.
    fn write_task_with_sources(tmp: &tempfile::TempDir, repos: &[(&str, &str)]) {
        let task_dir = tmp.path().join("trees/t");
        std::fs::create_dir_all(&task_dir).unwrap();
        let mut manifest = String::from("task = \"t\"\n");
        for (repo, source) in repos {
            std::fs::create_dir_all(task_dir.join(repo)).unwrap();
            manifest.push_str(&format!(
                "[[repos]]\nname = \"{repo}\"\nbase = \"main\"\nsource = \"{source}\"\n"
            ));
        }
        std::fs::write(task_dir.join(".mt.toml"), manifest).unwrap();
    }

    struct MapProbe {
        entries: Vec<(String, std::result::Result<String, String>)>,
        /// Per-repo unpushed counts; a repo absent here reports `None` ("no
        /// commits vs base"), which is what most porcelain-focused tests want.
        unpushed: Vec<(String, u64)>,
        /// Every `(repo, base, branch)` the unpushed probe was actually asked
        /// about. Lets a test distinguish "probed and got 0" from "never
        /// probed" — the difference between an attached branch being exempt and
        /// merely happening to look clean.
        unpushed_calls: std::sync::Mutex<Vec<(String, String, String)>>,
    }

    impl MapProbe {
        fn new(entries: &[(&str, std::result::Result<&str, &str>)]) -> Self {
            Self {
                entries: entries
                    .iter()
                    .map(|(name, result)| {
                        (
                            (*name).to_string(),
                            match result {
                                Ok(text) => Ok((*text).to_string()),
                                Err(error) => Err((*error).to_string()),
                            },
                        )
                    })
                    .collect(),
                unpushed: Vec::new(),
                unpushed_calls: std::sync::Mutex::new(Vec::new()),
            }
        }

        fn with_unpushed(mut self, unpushed: &[(&str, u64)]) -> Self {
            self.unpushed = unpushed
                .iter()
                .map(|(name, count)| ((*name).to_string(), *count))
                .collect();
            self
        }

        fn unpushed_probed(&self) -> Vec<(String, String, String)> {
            self.unpushed_calls.lock().unwrap().clone()
        }
    }

    impl StatusProbe for MapProbe {
        fn porcelain(&self, worktree: &Path) -> Result<String> {
            let name = worktree.file_name().unwrap().to_string_lossy().to_string();
            match self.entries.iter().find(|(key, _)| *key == name) {
                Some((_, Ok(text))) => Ok(text.clone()),
                Some((_, Err(error))) => Err(anyhow::anyhow!(error.clone())),
                None => panic!("unexpected probe for {name}"),
            }
        }

        fn unpushed(&self, worktree: &Path, base: &str, branch: &str) -> Result<Option<u64>> {
            let name = worktree.file_name().unwrap().to_string_lossy().to_string();
            self.unpushed_calls.lock().unwrap().push((
                name.clone(),
                base.to_string(),
                branch.to_string(),
            ));
            Ok(self
                .unpushed
                .iter()
                .find(|(key, _)| *key == name)
                .map(|(_, count)| *count))
        }
    }
}
