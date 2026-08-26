use crate::commands::Ctx;
use crate::manifest::Manifest;
use anyhow::{Context, Result};

pub fn run(ctx: &Ctx, json: bool) -> Result<()> {
    run_with_writer(ctx, json, &mut std::io::stdout().lock())
}

fn run_with_writer(ctx: &Ctx, json: bool, output: &mut dyn std::io::Write) -> Result<()> {
    let trees = ctx.trees_dir();
    // Surface a real read error (permissions, I/O) rather than reporting "no
    // tasks"; a missing trees dir just means there are none yet.
    if trees.is_dir() {
        std::fs::read_dir(&trees).with_context(|| format!("reading {}", trees.display()))?;
    }
    let names = ctx.task_names();
    if json {
        let mut tasks = Vec::with_capacity(names.len());
        for name in names {
            let dir = ctx.task_dir(&name);
            match Manifest::load(&dir) {
                Ok(manifest) => {
                    let task = manifest.task.clone();
                    tasks.push(crate::json_out::LsTask {
                        task: manifest.task,
                        repos: manifest
                            .repos
                            .into_iter()
                            .map(|repo| {
                                let base = repo.nearest().to_string();
                                crate::json_out::LsRepo {
                                    branch: repo.branch_name(&task).to_string(),
                                    name: repo.name,
                                    base,
                                }
                            })
                            .collect(),
                    })
                }
                Err(error) => eprintln!("skip `{name}`: {error}"),
            }
        }
        return crate::json_out::write(output, &crate::json_out::LsOut { tasks });
    }
    if names.is_empty() {
        println!("no tasks under {}", trees.display());
        return Ok(());
    }
    for name in names {
        let dir = ctx.task_dir(&name);
        match Manifest::load(&dir) {
            Ok(m) => {
                let repos: Vec<String> = m
                    .repos
                    .iter()
                    .map(|r| format!("{}@{}", r.name, r.nearest()))
                    .collect();
                println!(
                    "{}  repos={}  [{}]",
                    m.task,
                    m.repos.len(),
                    repos.join(", ")
                );
            }
            Err(_) => println!("{name}  (unreadable .mt.toml)"),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use serde_json::Value;

    #[test]
    fn json_command_emits_only_json_without_human_empty_state() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx {
            root: tmp.path().to_path_buf(),
            cfg: Config::parse("[[repositories]]\nname = \"_unused\"\ndefault = false\n").unwrap(),
        };
        let mut output = Vec::new();

        run_with_writer(&ctx, true, &mut output).unwrap();

        let value: Value = serde_json::from_slice(&output).unwrap();
        assert_eq!(value["tasks"], serde_json::json!([]));
        assert!(!String::from_utf8_lossy(&output).contains("no tasks"));
    }
}
