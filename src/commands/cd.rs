use crate::commands::Ctx;
use anyhow::{bail, Result};

pub fn run(ctx: &Ctx, task: &str) -> Result<()> {
    let dir = ctx.task_dir(task);
    if !dir.join(".mt.toml").is_file() {
        bail!("no such task `{task}` under {}", ctx.trees_dir().display());
    }
    println!("{}", dir.display());
    Ok(())
}
