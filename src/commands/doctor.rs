use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{bail, Result};

use crate::config::{find_config, find_config_root};
use crate::wt;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolProbe {
    pub ok: bool,
    pub version: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DoctorReport {
    pub config_search_start: PathBuf,
    pub config_found: bool,
    pub config_root: Option<PathBuf>,
    /// Set when a `multitrunk.toml` was found (so `config_root` is `Some`)
    /// but failed to read or parse. Distinct from "not found" — the fix is
    /// to edit the existing file, not to copy a fresh example over it.
    pub config_error: Option<String>,
    pub catalog: Vec<String>,
    pub missing_checkouts: Vec<String>,
    pub git: ToolProbe,
    pub wt: ToolProbe,
}

impl DoctorReport {
    pub fn ok_to_proceed_with_caveats(&self) -> bool {
        self.git.ok && self.wt.ok
    }
}

pub fn collect_report(start: &Path) -> Result<DoctorReport> {
    let git = probe_tool("git");
    let wt = probe_tool("wt");

    let (config_found, config_root, config_error, catalog, missing_checkouts) =
        match find_config_root(start) {
            None => (false, None, None, vec![], vec![]),
            Some(root) => match find_config(start) {
                Ok((root, cfg)) => {
                    let catalog: Vec<String> =
                        cfg.catalog().iter().map(|s| s.to_string()).collect();
                    let missing = catalog
                        .iter()
                        .filter(|name| !wt::is_git_worktree(&root.join(name)))
                        .cloned()
                        .collect();
                    (true, Some(root), None, catalog, missing)
                }
                Err(e) => (false, Some(root), Some(format!("{e:#}")), vec![], vec![]),
            },
        };

    Ok(DoctorReport {
        config_search_start: start.to_path_buf(),
        config_found,
        config_root,
        config_error,
        catalog,
        missing_checkouts,
        git,
        wt,
    })
}

fn probe_tool(cmd: &str) -> ToolProbe {
    match Command::new(cmd).arg("--version").output() {
        Ok(out) if out.status.success() => {
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let version = if stdout.is_empty() { stderr } else { stdout };
            ToolProbe {
                ok: true,
                version: Some(version),
            }
        }
        Ok(out) => {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
            let msg = if stderr.is_empty() { stdout } else { stderr };
            ToolProbe {
                ok: false,
                version: Some(msg),
            }
        }
        Err(_) => ToolProbe {
            ok: false,
            version: None,
        },
    }
}

pub fn run() -> Result<()> {
    let start = env::current_dir()?;
    let report = collect_report(&start)?;
    print_report(&report);
    if !report.ok_to_proceed_with_caveats() {
        bail!("required tooling is missing (install git and worktrunk)");
    }
    if report.config_error.is_some() {
        bail!("multitrunk.toml is invalid — fix the errors printed above");
    }
    Ok(())
}

fn print_report(report: &DoctorReport) {
    if report.git.ok {
        let version = report.git.version.as_deref().unwrap_or("unknown");
        println!("git: ok ({version})");
    } else {
        println!("git: MISSING");
    }

    if report.wt.ok {
        let version = report.wt.version.as_deref().unwrap_or("unknown");
        println!("wt: ok ({version})");
    } else {
        println!("wt: MISSING — install from https://worktrunk.dev");
    }

    if report.config_found {
        let root = report
            .config_root
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        println!("multitrunk.toml: found at {root}");
        if !report.catalog.is_empty() {
            println!("catalog: {}", report.catalog.join(", "));
        }
        for name in &report.missing_checkouts {
            println!("missing checkout: {name}");
        }
    } else if let Some(err) = &report.config_error {
        let root = report
            .config_root
            .as_ref()
            .map(|p| p.display().to_string())
            .unwrap_or_default();
        println!("multitrunk.toml: invalid at {root}");
        for line in err.lines() {
            println!("  {line}");
        }
    } else {
        println!(
            "multitrunk.toml: not found from {} — copy examples/generic/multitrunk.toml \
             (https://github.com/yoyoyeti/multitrunk/src/main/examples/generic/multitrunk.toml)",
            report.config_search_start.display()
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;
    use tempfile::tempdir;

    #[test]
    fn reports_missing_config_without_failing_the_process_logic() {
        let dir = tempdir().unwrap();
        let report = collect_report(dir.path()).unwrap();
        assert!(!report.config_found, "{report:?}");
        assert!(report.config_error.is_none());
        assert!(report.config_root.is_none());
        assert!(report.catalog.is_empty());
        assert!(report.missing_checkouts.is_empty());
    }

    #[test]
    fn distinguishes_invalid_config_from_missing_config() {
        let dir = tempdir().unwrap();
        std::fs::write(
            dir.path().join("multitrunk.toml"),
            "this is [ not valid toml",
        )
        .unwrap();

        let report = collect_report(dir.path()).unwrap();

        assert!(!report.config_found, "{report:?}");
        assert_eq!(report.config_root.as_deref(), Some(dir.path()));
        assert!(
            report.config_error.is_some(),
            "a present-but-broken file must not be reported the same as a missing one: {report:?}"
        );
    }

    #[test]
    fn lists_catalog_and_missing_checkouts() {
        let root = tempdir().unwrap();
        std::fs::write(
            root.path().join("multitrunk.toml"),
            r#"
[[repositories]]
name = "api"
[[repositories]]
name = "web"
"#,
        )
        .unwrap();
        // only api is a real git repo
        let api = root.path().join("api");
        std::fs::create_dir_all(&api).unwrap();
        assert!(Command::new("git")
            .args(["init", "-b", "main"])
            .current_dir(&api)
            .status()
            .unwrap()
            .success());

        let report = collect_report(root.path()).unwrap();
        assert!(report.config_found);
        assert_eq!(report.catalog, vec!["api".to_string(), "web".to_string()]);
        assert!(report.missing_checkouts.iter().any(|n| n == "web"));
        assert!(!report.missing_checkouts.iter().any(|n| n == "api"));
    }
}
