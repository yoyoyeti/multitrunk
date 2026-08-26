use anyhow::{bail, Context, Result};

use crate::commands::Ctx;
use crate::manifest::Manifest;
use crate::wt;

pub fn run(ctx: &Ctx, task: &str, repo: Option<&str>, json: bool) -> Result<()> {
    run_with_writer(ctx, task, repo, json, &mut std::io::stdout().lock())
}

fn run_with_writer(
    ctx: &Ctx,
    task: &str,
    repo: Option<&str>,
    json: bool,
    output: &mut dyn std::io::Write,
) -> Result<()> {
    let task_dir = ctx.task_dir(task);
    let mut m = Manifest::load(&task_dir)?;

    let targets: Vec<String> = match repo {
        Some(r) => {
            if m.repo(r).is_none() {
                bail!("repo `{r}` is not part of task `{task}`");
            }
            vec![r.to_string()]
        }
        None => m
            .repos
            .iter()
            .map(|r| {
                let w = ctx.repo_worktree(task, &r.name);
                wt::repo_has_changes(&w, r.nearest(), r.branch_name(task))
                    .map(|changed| (r, changed))
            })
            .collect::<Result<Vec<_>>>()?
            .into_iter()
            .filter(|(_, changed)| *changed)
            .map(|(r, _)| r.name.clone())
            .collect(),
    };

    if targets.is_empty() {
        if json {
            return crate::json_out::write(
                output,
                &crate::json_out::PushOut {
                    task: task.to_string(),
                    pushed: Vec::new(),
                },
            );
        }
        println!("nothing to push in task `{task}`");
        return Ok(());
    }

    let mut pushed = Vec::with_capacity(targets.len());
    for name in &targets {
        // Invariant: every target name came from `m.repos`, so the lookup exists.
        let entry = m.repo(name).expect("target repo is in the manifest");
        let base = entry.nearest().to_string();
        let branch = entry.branch_name(task).to_string();
        let wtree = ctx.repo_worktree(task, name);
        if !json {
            println!("pushing {name} …");
        }
        wt::push(&wtree, &branch)?;
        m.mark_pushed(name);
        m.save(&task_dir)?;

        let remote_url = wt::remote_url(&wtree);
        let link = if json {
            let url = required_remote_url(remote_url, name)?;
            let template = ctx.cfg.push.as_ref().and_then(|p| p.pr_url.as_deref());
            pr_url(&url, template, &branch, &base)
        } else {
            match remote_url {
                Ok(url) => {
                    let template = ctx.cfg.push.as_ref().and_then(|p| p.pr_url.as_deref());
                    let link = pr_url(&url, template, &branch, &base);
                    match &link {
                        Some(link) => println!("  PR: {link}  (target {base})"),
                        None => println!(
                            "  (no PR-URL template configured or unrecognized remote; open the PR manually)"
                        ),
                    }
                    link
                }
                Err(e) => {
                    println!("  (could not read origin url: {e})");
                    None
                }
            }
        };
        pushed.push(crate::json_out::PushRepo {
            name: name.clone(),
            base,
            branch,
            pr_url: link,
        });
    }
    if json {
        return crate::json_out::write(
            output,
            &crate::json_out::PushOut {
                task: task.to_string(),
                pushed,
            },
        );
    }
    println!("pushed: {}", targets.join(", "));
    println!("Branches are on origin; open the PRs above, then merge them.");
    Ok(())
}

fn required_remote_url(remote_url: Result<String>, repo: &str) -> Result<String> {
    remote_url.with_context(|| format!("reading origin url for `{repo}`"))
}

// Extract an "owner/repo" slug from a git remote URL, host-agnostic.
pub fn repo_slug(remote_url: &str) -> Option<String> {
    let remote = remote_url.trim();
    let path = if let Some((scheme, rest)) = remote.split_once("://") {
        let mut scheme_chars = scheme.chars();
        if !scheme_chars.next().is_some_and(|c| c.is_ascii_alphabetic())
            || !scheme_chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
            || rest.chars().any(char::is_whitespace)
        {
            return None;
        }
        let (authority, path) = rest.split_once('/')?;
        valid_uri_authority(authority).then_some(path)?
    } else if let Some((authority, path)) = remote.split_once(':') {
        if !valid_scp_authority(authority)
            || path.is_empty()
            || authority.contains('/')
            || authority.chars().any(char::is_whitespace)
        {
            return None;
        }
        path
    } else {
        return None;
    };
    if path.contains(['?', '#']) || path.chars().any(char::is_whitespace) {
        return None;
    }
    let slug = path.trim_matches('/');
    let slug = slug.strip_suffix(".git").unwrap_or(slug);
    let parts: Vec<&str> = slug.split('/').filter(|s| !s.is_empty()).collect();
    if parts.len() < 2 || parts.iter().any(|part| matches!(*part, "." | "..")) {
        return None;
    }
    Some(parts.join("/"))
}

fn valid_uri_authority(authority: &str) -> bool {
    if authority.is_empty() {
        return false;
    }
    let host_port = authority
        .rsplit_once('@')
        .map_or(authority, |(_, host_port)| host_port);
    if host_port.is_empty() {
        return false;
    }
    if let Some(rest) = host_port.strip_prefix('[') {
        let Some((host, suffix)) = rest.split_once(']') else {
            return false;
        };
        return !host.is_empty()
            && (suffix.is_empty()
                || suffix.strip_prefix(':').is_some_and(|port| {
                    !port.is_empty() && port.bytes().all(|b| b.is_ascii_digit())
                }));
    }
    match host_port.rsplit_once(':') {
        Some((host, port)) => {
            !host.is_empty()
                && !host.contains(':')
                && !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit())
        }
        None => !host_port.contains(':'),
    }
}

fn valid_scp_authority(authority: &str) -> bool {
    match authority.split_once('@') {
        Some((user, host)) => !user.is_empty() && !host.is_empty() && !host.contains('@'),
        None => !authority.is_empty(),
    }
}

pub fn pr_url(
    remote_url: &str,
    template: Option<&str>,
    source: &str,
    dest: &str,
) -> Option<String> {
    let template = template?;
    let slug = repo_slug(remote_url)?;
    Some(
        template
            .replace("{slug}", &slug)
            .replace("{source}", source)
            .replace("{dest}", dest),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use serde_json::Value;

    #[test]
    fn slug_from_ssh_and_https() {
        assert_eq!(
            repo_slug("git@example.org:team/api.git").as_deref(),
            Some("team/api")
        );
        assert_eq!(
            repo_slug("https://example.org/team/web.git").as_deref(),
            Some("team/web")
        );
        assert_eq!(
            repo_slug("ssh://git@example.org/team/tools.git").as_deref(),
            Some("team/tools")
        );
    }

    #[test]
    fn slug_from_uri_ignores_credentials_and_port() {
        assert_eq!(
            repo_slug("ssh://git@example.org:2222/team/repo.git").as_deref(),
            Some("team/repo")
        );
        assert_eq!(
            repo_slug("https://user:secret@example.org:8443/team/repo.git").as_deref(),
            Some("team/repo")
        );
    }

    #[test]
    fn slug_from_bracketed_ipv6_uri() {
        assert_eq!(
            repo_slug("ssh://git@[2001:db8::1]:2222/team/repo.git").as_deref(),
            Some("team/repo")
        );
    }

    #[test]
    fn slug_and_pr_url_reject_hostless_filesystem_paths() {
        let template = "https://example.org/{slug}/pull-requests/new";
        for remote in [
            "/srv/git/team/repo.git",
            "../team/repo.git",
            "team/repo.git",
        ] {
            assert_eq!(repo_slug(remote), None, "{remote:?} must be rejected");
            assert_eq!(
                pr_url(remote, Some(template), "task", "main"),
                None,
                "{remote:?} must not produce a PR URL"
            );
        }
    }

    #[test]
    fn slug_rejects_malformed_remotes() {
        for remote in [
            "",
            "not-a-remote",
            "ssh://git@example.org:2222",
            "https:///team/repo.git",
            "1ssh://git@example.org/team/repo.git",
            "ht tp://example.org/team/repo.git",
            "git@example.org:",
            "git@:team/repo.git",
            "@example.org:team/repo.git",
            "ssh://git@example.org:bad/team/repo.git",
        ] {
            assert_eq!(repo_slug(remote), None, "{remote:?} must be rejected");
        }
    }

    #[test]
    fn pr_url_fills_template() {
        let template = "https://example.org/{slug}/pull-requests/new?source={source}&dest={dest}";
        assert_eq!(
            pr_url(
                "git@example.org:team/api.git",
                Some(template),
                "mytask",
                "main",
            )
            .unwrap(),
            "https://example.org/team/api/pull-requests/new?source=mytask&dest=main"
        );
    }

    #[test]
    fn pr_url_none_without_template() {
        assert!(pr_url("git@example.org:team/api.git", None, "task", "main").is_none());
    }

    #[test]
    fn pr_url_none_for_unrecognized_remote() {
        let template = "https://example.org/{slug}/pull-requests/new";
        assert!(pr_url("not-a-remote", Some(template), "task", "main").is_none());
    }

    #[test]
    fn json_command_emits_only_json_without_human_empty_state() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg: Config::parse("[[repositories]]\nname = \"_unused\"\ndefault = false\n").unwrap(),
        };
        let task_dir = ctx.task_dir("task");
        std::fs::create_dir_all(&task_dir).unwrap();
        Manifest::new("task", Vec::new()).save(&task_dir).unwrap();
        let mut output = Vec::new();

        run_with_writer(&ctx, "task", None, true, &mut output).unwrap();

        let value: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(value["task"], "task");
        assert_eq!(value["pushed"], serde_json::json!([]));
        assert!(!String::from_utf8_lossy(&output).contains("nothing to push"));
    }

    #[test]
    fn json_push_propagates_git_failure_without_output() {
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

        let error = run_with_writer(&ctx, "task", None, true, &mut output).unwrap_err();

        assert!(error.to_string().contains("spawning `git`"));
        assert!(
            output.is_empty(),
            "failed push must not emit plausible JSON"
        );
    }

    #[test]
    fn json_push_propagates_remote_lookup_failure() {
        let error =
            required_remote_url(Err(anyhow::anyhow!("origin missing")), "repo").unwrap_err();
        assert!(error.to_string().contains("origin url for `repo`"));
        assert!(format!("{error:#}").contains("origin missing"));
    }
}
