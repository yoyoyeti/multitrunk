use std::path::Path;

use anyhow::Result;

use crate::wt;

#[derive(Clone, Copy)]
pub enum AgainstRequest<'a> {
    Nearest,
    Named(&'a str),
}

pub struct ResolvedAgainst<'a> {
    pub against: &'a str,
    pub fallback: bool,
}

pub fn dedupe_preserve(order: Vec<String>) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::with_capacity(order.len());
    for item in order {
        if seen.insert(item.clone()) {
            out.push(item);
        }
    }
    out
}

/// Prepend `default_branch` when it is not already first. Returns true if updated.
pub fn heal_ancestry(ancestry: &mut Vec<String>, default_branch: &str) -> bool {
    if ancestry.first().map(|s| s.as_str()) == Some(default_branch) {
        return false;
    }
    *ancestry = prepend_default(std::mem::take(ancestry), default_branch);
    true
}

pub fn prepend_default(ancestry: Vec<String>, default_branch: &str) -> Vec<String> {
    if ancestry.first().map(|s| s.as_str()) == Some(default_branch) {
        ancestry
    } else {
        let mut out = vec![default_branch.to_string()];
        out.extend(ancestry);
        out
    }
}

pub fn append_parent(ancestry: Vec<String>, parent: &str) -> Vec<String> {
    let mut out = ancestry;
    out.push(parent.to_string());
    out
}

/// `default_branch` is best-effort: when it's `None` (e.g. no resolvable
/// `origin/HEAD`), the ancestry root is simply omitted rather than failing —
/// callers that only have a `--base`/config `base` escape hatch still get a
/// usable (if rootless) ancestry.
pub fn build_ancestry(
    parent_ancestry: &[String],
    default_branch: Option<&str>,
    fork_parent: &str,
) -> Vec<String> {
    let mut ancestry = parent_ancestry.to_vec();
    if let Some(default_branch) = default_branch {
        ancestry = prepend_default(ancestry, default_branch);
    }
    ancestry = append_parent(ancestry, fork_parent);
    dedupe_preserve(ancestry)
}

pub fn migrate_legacy_base(base: &str, default_branch: Option<&str>) -> Vec<String> {
    build_ancestry(&[], default_branch, base)
}

pub fn live_ancestry(worktree: &Path, ancestry: &[String]) -> Result<Vec<String>> {
    let mut live = Vec::new();
    for rev in ancestry {
        if wt::rev_resolves(worktree, rev)? {
            live.push(rev.clone());
        }
    }
    Ok(live)
}

pub fn nearest<'a>(ancestry: &'a [String]) -> Option<&'a str> {
    ancestry.last().map(|s| s.as_str())
}

pub fn resolve_against<'a>(
    live: &'a [String],
    requested: AgainstRequest<'_>,
) -> Result<ResolvedAgainst<'a>> {
    let nearest = nearest(live).ok_or_else(|| anyhow::anyhow!("no live ancestry entries"))?;
    match requested {
        AgainstRequest::Nearest => Ok(ResolvedAgainst {
            against: nearest,
            fallback: false,
        }),
        AgainstRequest::Named(name) => {
            if let Some(found) = live.iter().find(|entry| entry.as_str() == name) {
                Ok(ResolvedAgainst {
                    against: found.as_str(),
                    fallback: false,
                })
            } else {
                Ok(ResolvedAgainst {
                    against: nearest,
                    fallback: true,
                })
            }
        }
    }
}

pub struct TargetInfo {
    pub name: String,
    pub is_default: bool,
    pub is_nearest: bool,
}

/// Union of live ancestry labels across repos for `mt diff --targets`.
/// `repos` pairs each repo's full stored `ancestry` with its live-filtered
/// subset, in repo order. Names that are the nearest live entry for any repo
/// sort first (deduped); remaining names keep first-seen root-to-nearest
/// order across the repo list.
pub fn diff_targets(repos: &[(Vec<String>, Vec<String>)]) -> Vec<TargetInfo> {
    let mut first_seen: Vec<String> = Vec::new();
    for (_, live) in repos {
        for name in live {
            if !first_seen.contains(name) {
                first_seen.push(name.clone());
            }
        }
    }
    let is_nearest = |name: &str| {
        repos
            .iter()
            .any(|(_, live)| live.last().map(String::as_str) == Some(name))
    };
    let is_default = |name: &str| {
        repos
            .iter()
            .any(|(ancestry, _)| ancestry.first().map(String::as_str) == Some(name))
    };

    let mut out: Vec<TargetInfo> = first_seen
        .into_iter()
        .map(|name| TargetInfo {
            is_default: is_default(&name),
            is_nearest: is_nearest(&name),
            name,
        })
        .collect();
    out.sort_by_key(|t| !t.is_nearest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heal_prepends_default_when_missing() {
        let mut a = vec!["web-integration-tests".into()];
        assert!(heal_ancestry(&mut a, "main"));
        assert_eq!(a, vec!["main", "web-integration-tests"]);
    }

    #[test]
    fn heal_noop_when_default_first() {
        let mut a = vec!["main".into(), "parent".into()];
        assert!(!heal_ancestry(&mut a, "main"));
        assert_eq!(a, vec!["main", "parent"]);
    }

    #[test]
    fn build_nests_under_parent_and_dedupes_default() {
        let a = build_ancestry(&["main".into()], Some("main"), "web-integration-tests");
        assert_eq!(a, vec!["main", "web-integration-tests"]);
    }

    #[test]
    fn build_with_integration_base_keeps_default_first() {
        let a = build_ancestry(&[], Some("master"), "pr-shift-left-integration");
        assert_eq!(a, vec!["master", "pr-shift-left-integration"]);
    }

    #[test]
    fn build_without_resolvable_default_omits_root() {
        let a = build_ancestry(&["parent".into()], None, "fork-parent");
        assert_eq!(a, vec!["parent", "fork-parent"]);
    }

    #[test]
    fn migrate_legacy_with_default() {
        assert_eq!(
            migrate_legacy_base("web-integration-tests", Some("main")),
            vec!["main", "web-integration-tests"]
        );
    }

    #[test]
    fn resolve_named_falls_back_to_nearest() {
        let live = vec!["main".into(), "parent".into()];
        let r = resolve_against(&live, AgainstRequest::Named("missing")).unwrap();
        assert_eq!(r.against, "parent");
        assert!(r.fallback);
    }

    #[test]
    fn resolve_named_matches_non_nearest_entry() {
        let live = vec!["main".into(), "parent".into(), "fork-parent".into()];
        let r = resolve_against(&live, AgainstRequest::Named("main")).unwrap();
        assert_eq!(r.against, "main");
        assert!(!r.fallback);
    }

    #[test]
    fn resolve_named_errors_when_empty() {
        assert!(resolve_against(&[], AgainstRequest::Named("main")).is_err());
    }

    #[test]
    fn resolve_nearest_errors_when_empty() {
        assert!(resolve_against(&[], AgainstRequest::Nearest).is_err());
    }

    #[test]
    fn diff_targets_orders_nearest_first_then_first_seen() {
        // Both repos share `main` as default but fork further onto their own
        // nearer parent. `main` is seen first while scanning either repo's
        // live list, yet it must sort *after* both nearest labels — proving
        // the ordering is nearest-first, not merely first-seen.
        let repos = vec![
            (
                vec!["main".into(), "parent-a".into()],
                vec!["main".into(), "parent-a".into()],
            ),
            (
                vec!["main".into(), "parent-b".into()],
                vec!["main".into(), "parent-b".into()],
            ),
        ];
        let targets = diff_targets(&repos);
        let names: Vec<&str> = targets.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["parent-a", "parent-b", "main"]);
        assert!(targets[0].is_nearest && !targets[0].is_default);
        assert!(targets[1].is_nearest && !targets[1].is_default);
        assert!(!targets[2].is_nearest && targets[2].is_default);
    }

    #[test]
    fn diff_targets_dedupes_and_marks_default_across_repos() {
        let repos = vec![
            (vec!["main".into()], vec!["main".into()]),
            (vec!["master".into()], vec!["master".into()]),
        ];
        let targets = diff_targets(&repos);
        assert_eq!(targets.len(), 2);
        assert!(targets.iter().all(|t| t.is_default && t.is_nearest));
    }

    #[test]
    fn live_ancestry_filters_to_resolvable_refs() {
        let tmp = tempfile::tempdir().unwrap();
        let repo = tmp.path();
        let git = |args: &[&str]| wt::run("git", args, Some(repo)).unwrap();
        git(&["init", "-b", "main"]);
        git(&["config", "user.email", "test@example.com"]);
        git(&["config", "user.name", "test"]);
        std::fs::write(repo.join("a.txt"), "a\n").unwrap();
        git(&["add", "a.txt"]);
        git(&["commit", "-m", "base"]);

        let ancestry = vec!["main".into(), "gone-branch".into()];
        let live = live_ancestry(repo, &ancestry).unwrap();
        assert_eq!(live, vec!["main"]);
    }
}
