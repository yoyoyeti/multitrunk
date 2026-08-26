use serde::Serialize;
use std::collections::BTreeMap;
use std::io::Write;

#[derive(Serialize)]
pub struct NewRepo {
    pub name: String,
    pub base: String,
    pub branch: String,
    pub source: String,
    pub worktree: String,
}

#[derive(Serialize)]
pub struct NewOut {
    pub task: String,
    pub task_dir: String,
    pub root: String,
    pub repos: Vec<NewRepo>,
    pub env: BTreeMap<String, String>,
}

#[derive(Serialize)]
pub struct LsRepo {
    pub name: String,
    pub base: String,
    pub branch: String,
}

#[derive(Serialize)]
pub struct LsTask {
    pub task: String,
    pub repos: Vec<LsRepo>,
}

#[derive(Serialize)]
pub struct LsOut {
    pub tasks: Vec<LsTask>,
}

#[derive(Serialize)]
pub struct StatusSummary {
    pub repos: u64,
    pub dirty: u64,
    pub behind: u64,
    pub ahead: u64,
    pub not_pushed: u64,
}

#[derive(Serialize)]
pub struct StatusRepo {
    pub name: String,
    pub base: String,
    pub branch: String,
    pub source: String,
    pub worktree: String,
    pub ahead: u64,
    pub behind: u64,
    pub dirty: bool,
    pub changed: u64,
    /// True only when every commit vs base is on `origin/<branch>`. Kept
    /// alongside `push_state` because a bool cannot distinguish "nothing to
    /// push yet" from "commits waiting"; both serialize here as `false`.
    pub pushed: bool,
    /// `"pushed" | "local" | "no_commits"` — the full state behind `pushed`.
    pub push_state: String,
    pub head: String,
    pub subject: String,
    pub pr_url: Option<String>,
}

#[derive(Serialize)]
pub struct StatusTask {
    pub task: String,
    pub summary: StatusSummary,
    pub repos: Vec<StatusRepo>,
}

#[derive(Serialize)]
pub struct StatusOut {
    pub tasks: Vec<StatusTask>,
}

#[derive(Serialize)]
pub struct PushRepo {
    pub name: String,
    pub base: String,
    pub branch: String,
    pub pr_url: Option<String>,
}

#[derive(Serialize)]
pub struct PushOut {
    pub task: String,
    pub pushed: Vec<PushRepo>,
}

#[derive(Serialize)]
pub struct DiffRepo {
    pub name: String,
    pub ancestry: Vec<String>,
    pub ancestry_live: Vec<String>,
    pub against: String,
    pub against_requested: String,
    pub against_fallback: bool,
    /// Compat alias for `against` — kept for consumers written against the
    /// pre-ancestry single-`base` shape.
    pub base: String,
    pub branch: String,
    pub worktree: String,
    pub range: String,
    pub merge_base: Option<String>,
    pub ahead: u64,
    pub dirty: bool,
    pub changed: u64,
}

#[derive(Serialize)]
pub struct DiffOut {
    pub task: String,
    pub task_dir: String,
    pub against: String,
    pub dirty_mode: String,
    pub repos: Vec<DiffRepo>,
}

#[derive(Serialize)]
pub struct DiffTarget {
    pub name: String,
    pub is_default: bool,
    pub is_nearest: bool,
}

#[derive(Serialize)]
pub struct DiffTargetsOut {
    pub task: String,
    pub targets: Vec<DiffTarget>,
}

#[derive(Serialize)]
pub struct RmCheckRepo {
    pub name: String,
    pub untracked: u64,
    pub modified: u64,
    pub staged: u64,
    /// Commits the task branch would lose to `git branch -D`. Invisible to a
    /// `git status` probe, so consumers must not infer "clean" from the three
    /// porcelain counts alone — read `blocked`.
    pub unpushed: u64,
    pub blocked: bool,
    pub paths: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

#[derive(Serialize)]
pub struct RmCheckOut {
    pub task: String,
    pub blocked: bool,
    pub repos: Vec<RmCheckRepo>,
}

pub fn rm_check_out(check: &crate::commands::rm_check::TaskCheck) -> RmCheckOut {
    RmCheckOut {
        task: check.task.clone(),
        blocked: check.blocked,
        repos: check
            .repos
            .iter()
            .map(|repo| RmCheckRepo {
                name: repo.name.clone(),
                untracked: repo.untracked,
                modified: repo.modified,
                staged: repo.staged,
                unpushed: repo.unpushed,
                blocked: repo.blocked,
                paths: repo.paths.clone(),
                error: repo.error.clone(),
            })
            .collect(),
    }
}

pub fn write<T: Serialize>(output: &mut dyn Write, value: &T) -> anyhow::Result<()> {
    serde_json::to_writer_pretty(&mut *output, value)?;
    writeln!(output)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::collections::{BTreeMap, BTreeSet};

    fn assert_exact_keys(value: &Value, expected: &[&str]) {
        let actual: BTreeSet<&str> = value
            .as_object()
            .expect("contract value must be an object")
            .keys()
            .map(String::as_str)
            .collect();
        let expected: BTreeSet<&str> = expected.iter().copied().collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn new_out_matches_frozen_contract_keys() {
        let out = NewOut {
            task: "mytask".into(),
            task_dir: "/w/trees/mytask".into(),
            root: "/w".into(),
            repos: vec![NewRepo {
                name: "api".into(),
                base: "main".into(),
                branch: "mytask".into(),
                source: "new".into(),
                worktree: "/w/trees/mytask/api".into(),
            }],
            env: BTreeMap::new(),
        };
        let v: Value = serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_exact_keys(&v, &["task", "task_dir", "root", "repos", "env"]);
        assert!(v["task"].is_string() && v["task_dir"].is_string() && v["root"].is_string());
        assert!(v["repos"].is_array() && v["env"].is_object());
        let r = &v["repos"][0];
        assert_exact_keys(r, &["name", "base", "branch", "source", "worktree"]);
        assert!(r["name"].is_string() && r["base"].is_string() && r["worktree"].is_string());
        assert!(r["branch"].is_string() && r["source"].is_string());
    }

    #[test]
    fn ls_out_matches_frozen_contract_keys() {
        let out = LsOut {
            tasks: vec![LsTask {
                task: "t".into(),
                repos: vec![LsRepo {
                    name: "a".into(),
                    base: "main".into(),
                    branch: "t".into(),
                }],
            }],
        };
        let v: Value = serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_exact_keys(&v, &["tasks"]);
        let task = &v["tasks"][0];
        assert_exact_keys(task, &["task", "repos"]);
        assert!(task["task"].is_string() && task["repos"].is_array());
        let repo = &task["repos"][0];
        assert_exact_keys(repo, &["name", "base", "branch"]);
        assert!(repo["name"].is_string() && repo["base"].is_string() && repo["branch"].is_string());
    }

    #[test]
    fn status_out_types_match_contract() {
        let out = StatusOut {
            tasks: vec![StatusTask {
                task: "t".into(),
                summary: StatusSummary {
                    repos: 1,
                    dirty: 1,
                    behind: 0,
                    ahead: 1,
                    not_pushed: 1,
                },
                repos: vec![StatusRepo {
                    name: "a".into(),
                    base: "main".into(),
                    branch: "t".into(),
                    source: "new".into(),
                    worktree: "/w/trees/t/a".into(),
                    ahead: 3,
                    behind: 0,
                    dirty: true,
                    changed: 2,
                    pushed: false,
                    push_state: "local".into(),
                    head: "abc1234".into(),
                    subject: "fix stuff".into(),
                    pr_url: None,
                }],
            }],
        };
        let v: Value = serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_exact_keys(&v, &["tasks"]);
        let task = &v["tasks"][0];
        assert_exact_keys(task, &["task", "summary", "repos"]);
        assert!(task["task"].is_string() && task["repos"].is_array());
        assert_exact_keys(
            &task["summary"],
            &["repos", "dirty", "behind", "ahead", "not_pushed"],
        );
        let repo = &task["repos"][0];
        assert_exact_keys(
            repo,
            &[
                "name",
                "base",
                "branch",
                "source",
                "worktree",
                "ahead",
                "behind",
                "dirty",
                "changed",
                "pushed",
                "push_state",
                "head",
                "subject",
                "pr_url",
            ],
        );
        assert!(repo["name"].is_string() && repo["base"].is_string());
        assert!(repo["branch"].is_string() && repo["source"].is_string());
        assert!(repo["worktree"].is_string());
        assert!(repo["ahead"].is_u64() && repo["behind"].is_u64() && repo["changed"].is_u64());
        assert!(repo["dirty"].is_boolean() && repo["pushed"].is_boolean());
        assert!(repo["push_state"].is_string());
        assert!(repo["head"].is_string() && repo["subject"].is_string());
        assert!(repo["pr_url"].is_null());
    }

    #[test]
    fn diff_out_types_match_contract() {
        let out = DiffOut {
            task: "t".into(),
            task_dir: "/w/trees/t".into(),
            against: "main".into(),
            dirty_mode: "auto".into(),
            repos: vec![DiffRepo {
                name: "a".into(),
                ancestry: vec!["main".into(), "parent".into()],
                ancestry_live: vec!["main".into()],
                against: "main".into(),
                against_requested: "main".into(),
                against_fallback: true,
                base: "main".into(),
                branch: "t".into(),
                worktree: "/w/trees/t/a".into(),
                range: "main...t".into(),
                merge_base: Some("abc1234".into()),
                ahead: 2,
                dirty: true,
                changed: 3,
            }],
        };
        let v: Value = serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_exact_keys(&v, &["task", "task_dir", "against", "dirty_mode", "repos"]);
        assert!(v["task"].is_string() && v["task_dir"].is_string() && v["repos"].is_array());
        assert!(v["against"].is_string() && v["dirty_mode"].is_string());
        let repo = &v["repos"][0];
        assert_exact_keys(
            repo,
            &[
                "name",
                "ancestry",
                "ancestry_live",
                "against",
                "against_requested",
                "against_fallback",
                "base",
                "branch",
                "worktree",
                "range",
                "merge_base",
                "ahead",
                "dirty",
                "changed",
            ],
        );
        assert!(repo["ahead"].is_u64() && repo["changed"].is_u64());
        assert!(repo["dirty"].is_boolean() && repo["against_fallback"].is_boolean());
        assert!(repo["name"].is_string() && repo["base"].is_string());
        assert!(repo["against"].is_string() && repo["against_requested"].is_string());
        assert!(repo["ancestry"].is_array() && repo["ancestry_live"].is_array());
        assert!(repo["branch"].is_string() && repo["worktree"].is_string());
        assert_eq!(repo["range"], "main...t");
        assert_eq!(repo["base"], repo["against"]);
        assert_eq!(repo["merge_base"], "abc1234");
    }

    #[test]
    fn diff_targets_out_types_match_contract() {
        let out = DiffTargetsOut {
            task: "t".into(),
            targets: vec![DiffTarget {
                name: "main".into(),
                is_default: true,
                is_nearest: false,
            }],
        };
        let v: Value = serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_exact_keys(&v, &["task", "targets"]);
        assert!(v["task"].is_string() && v["targets"].is_array());
        let target = &v["targets"][0];
        assert_exact_keys(target, &["name", "is_default", "is_nearest"]);
        assert!(target["name"].is_string());
        assert!(target["is_default"].is_boolean() && target["is_nearest"].is_boolean());
    }

    #[test]
    fn push_out_allows_null_pr_url() {
        let out = PushOut {
            task: "t".into(),
            pushed: vec![PushRepo {
                name: "a".into(),
                base: "main".into(),
                branch: "t".into(),
                pr_url: None,
            }],
        };
        let v: Value = serde_json::from_str(&serde_json::to_string(&out).unwrap()).unwrap();
        assert_exact_keys(&v, &["task", "pushed"]);
        assert!(v["task"].is_string() && v["pushed"].is_array());
        let repo = &v["pushed"][0];
        assert_exact_keys(repo, &["name", "base", "branch", "pr_url"]);
        assert!(repo["name"].is_string() && repo["base"].is_string() && repo["branch"].is_string());
        assert!(repo["pr_url"].is_null());
    }

    use crate::commands::rm_check::{RepoCheck, TaskCheck};

    #[test]
    fn rm_check_out_maps_repos_and_skips_absent_error() {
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
                    modified: 0,
                    unpushed: 0,
                    staged: 0,
                    blocked: true,
                    paths: vec!["build_out/".into()],
                    error: None,
                },
            ],
        };

        let json = serde_json::to_string(&rm_check_out(&check)).unwrap();

        assert_eq!(
            json,
            r#"{"task":"t","blocked":true,"repos":[{"name":"api","untracked":0,"modified":0,"staged":0,"unpushed":0,"blocked":false,"paths":[]},{"name":"web","untracked":18499,"modified":0,"staged":0,"unpushed":0,"blocked":true,"paths":["build_out/"]}]}"#
        );
    }

    #[test]
    fn rm_check_out_includes_probe_error_when_present() {
        let check = TaskCheck {
            task: "t".into(),
            blocked: true,
            repos: vec![RepoCheck {
                name: "web".into(),
                untracked: 0,
                modified: 0,
                unpushed: 0,
                staged: 0,
                blocked: true,
                paths: Vec::new(),
                error: Some("not a git repository".into()),
            }],
        };

        let json = serde_json::to_string(&rm_check_out(&check)).unwrap();

        assert!(json.contains(r#""error":"not a git repository""#), "{json}");
    }
}
