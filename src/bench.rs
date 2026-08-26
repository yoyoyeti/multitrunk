use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

const RUN_ID_ENVS: &[&str] = &["MT_BENCH_RUN_ID", "MULTITRUNK_BENCH_RUN_ID"];

pub struct Bench {
    enabled: bool,
    start: Instant,
    events: Vec<(String, u128, u128)>,
    path: Option<PathBuf>,
    run_id: String,
}

impl Bench {
    /// A Bench that never writes anything; `mark`/`flush` are no-ops. Kept
    /// around for tests that need a `&mut Bench` but don't care about output.
    #[cfg(test)]
    pub fn disabled() -> Self {
        Self::with_output(false, ".")
    }

    /// Explicit constructor for tests: writes to `dir` (when `enabled`)
    /// without touching process-global env, so tests can run in parallel
    /// without racing each other over `MT_BENCH`/`MT_BENCH_DIR`.
    pub fn with_output(enabled: bool, dir: impl AsRef<Path>) -> Self {
        let run_id = if enabled {
            resolve_run_id()
        } else {
            String::new()
        };
        let path = if enabled {
            Some(dir.as_ref().join(bench_filename()))
        } else {
            None
        };
        Self {
            enabled,
            start: Instant::now(),
            events: Vec::new(),
            path,
            run_id,
        }
    }

    pub fn from_env() -> Self {
        let enabled = std::env::var("MT_BENCH")
            .map(|v| {
                let v = v.trim();
                !v.is_empty() && v != "0" && v != "false"
            })
            .unwrap_or(false);

        Self::with_output(enabled, bench_output_dir())
    }

    #[allow(dead_code)]
    pub fn is_enabled(&self) -> bool {
        self.enabled
    }

    #[cfg(test)]
    pub fn run_id(&self) -> &str {
        &self.run_id
    }

    pub fn mark(&mut self, phase: &str) {
        if !self.enabled {
            return;
        }
        let t_ms = self.start.elapsed().as_millis();
        let t_epoch_ms = epoch_ms();
        self.events.push((phase.to_string(), t_ms, t_epoch_ms));
    }

    /// Appends any pending events to the output file and clears them. Append
    /// (not overwrite) so a manual mid-run flush followed by the Drop-time
    /// flush doesn't clobber earlier lines.
    pub fn flush(&mut self) {
        if !self.enabled {
            self.events.clear();
            return;
        }

        if self.events.is_empty() {
            return;
        }

        let Some(path) = self.path.clone() else {
            self.events.clear();
            return;
        };

        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }

        let mut output = String::new();
        for (phase, t_ms, t_epoch_ms) in &self.events {
            let line = serde_json::json!({
                "phase": phase,
                "t_ms": t_ms,
                "t_epoch_ms": t_epoch_ms,
                "run_id": self.run_id,
            });
            if let Ok(json) = serde_json::to_string(&line) {
                output.push_str(&json);
                output.push('\n');
            }
        }

        let result = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .and_then(|mut f| f.write_all(output.as_bytes()));
        if let Err(e) = result {
            eprintln!("mt bench: failed to write {}: {e}", path.display());
        }
        self.events.clear();
    }
}

impl Drop for Bench {
    fn drop(&mut self) {
        self.flush();
    }
}

fn epoch_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn generate_run_id() -> String {
    let pid = std::process::id();
    let ts = epoch_ms();
    format!("{pid}-{ts}")
}

pub fn resolve_run_id() -> String {
    for key in RUN_ID_ENVS {
        if let Ok(value) = std::env::var(key) {
            let value = value.trim();
            if !value.is_empty() {
                return value.to_string();
            }
        }
    }
    generate_run_id()
}

fn bench_filename() -> String {
    let pid = std::process::id();
    let ts = epoch_ms();
    format!("mt-bench-{pid}-{ts}.jsonl")
}

fn bench_output_dir() -> PathBuf {
    if let Ok(dir) = std::env::var("MT_BENCH_DIR") {
        if !dir.is_empty() {
            return PathBuf::from(dir);
        }
    }
    std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::Value;
    use std::sync::{Mutex, OnceLock};

    fn env_lock() -> &'static Mutex<()> {
        static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
        LOCK.get_or_init(|| Mutex::new(()))
    }

    // The only test left touching process env: it's exercising `from_env`'s
    // own parsing, so there's no way to avoid the env var here. Every other
    // test drives `Bench` through `with_output` instead, so this lock now
    // serializes against nothing else.
    #[test]
    fn from_env_disabled_when_unset_or_zero_or_false() {
        let _g = env_lock().lock().unwrap();
        std::env::remove_var("MT_BENCH");
        assert!(!Bench::from_env().is_enabled());
        std::env::set_var("MT_BENCH", "0");
        assert!(!Bench::from_env().is_enabled());
        std::env::set_var("MT_BENCH", "false");
        assert!(!Bench::from_env().is_enabled());
        std::env::remove_var("MT_BENCH");
    }

    #[test]
    fn mark_and_flush_writes_ordered_phases_with_correlation_fields() {
        let _g = env_lock().lock().unwrap();
        std::env::set_var("MT_BENCH_RUN_ID", "mt-run-7");
        let dir = tempfile::tempdir().unwrap();
        let mut b = Bench::with_output(true, dir.path());
        assert!(b.is_enabled());
        assert_eq!(b.run_id(), "mt-run-7");
        b.mark("worktrees_start");
        b.mark("worktrees_done");
        b.flush();
        let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(entries.len(), 1);
        let text = std::fs::read_to_string(entries[0].as_ref().unwrap().path()).unwrap();
        let lines: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        assert_eq!(lines[0]["phase"], "worktrees_start");
        assert_eq!(lines[1]["phase"], "worktrees_done");
        assert_eq!(lines[0]["run_id"], "mt-run-7");
        assert_eq!(lines[1]["run_id"], "mt-run-7");
        assert!(lines[0]["t_ms"].as_u64().unwrap() <= lines[1]["t_ms"].as_u64().unwrap());
        assert!(lines[0]["t_epoch_ms"].as_u64().is_some());
        assert!(
            lines[0]["t_epoch_ms"].as_u64().unwrap() <= lines[1]["t_epoch_ms"].as_u64().unwrap()
        );
        std::env::remove_var("MT_BENCH_RUN_ID");
    }

    #[test]
    fn resolve_run_id_prefers_mt_bench_run_id_over_multitrunk() {
        let _g = env_lock().lock().unwrap();
        std::env::set_var("MT_BENCH_RUN_ID", "mt-id");
        std::env::set_var("MULTITRUNK_BENCH_RUN_ID", "plugin-id");
        assert_eq!(resolve_run_id(), "mt-id");
        std::env::remove_var("MT_BENCH_RUN_ID");
        assert_eq!(resolve_run_id(), "plugin-id");
        std::env::remove_var("MULTITRUNK_BENCH_RUN_ID");
    }

    #[test]
    fn flush_is_noop_when_disabled() {
        let mut b = Bench::disabled();
        b.mark("x");
        b.flush();
    }

    #[test]
    fn second_flush_appends_instead_of_overwriting() {
        let dir = tempfile::tempdir().unwrap();
        let mut b = Bench::with_output(true, dir.path());
        b.mark("a");
        b.flush();
        b.mark("b");
        b.flush();

        let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(entries.len(), 1, "both flushes must land in the same file");
        let text = std::fs::read_to_string(entries[0].as_ref().unwrap().path()).unwrap();
        let phases: Vec<Value> = text
            .lines()
            .map(|l| serde_json::from_str::<Value>(l).unwrap())
            .collect();
        assert_eq!(phases.len(), 2, "second flush must append, not overwrite");
        assert_eq!(phases[0]["phase"], "a");
        assert_eq!(phases[1]["phase"], "b");
    }

    #[test]
    fn drop_flushes_pending_events_without_an_explicit_flush_call() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut b = Bench::with_output(true, dir.path());
            b.mark("dropped_without_flush");
        }
        let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(entries.len(), 1, "Drop must flush pending events to disk");
        let text = std::fs::read_to_string(entries[0].as_ref().unwrap().path()).unwrap();
        assert!(text.contains("dropped_without_flush"), "{text}");
    }

    #[test]
    fn output_filename_matches_mt_bench_pid_timestamp_pattern() {
        let dir = tempfile::tempdir().unwrap();
        let mut b = Bench::with_output(true, dir.path());
        b.mark("x");
        b.flush();

        let entries: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(entries.len(), 1);
        let name = entries[0].as_ref().unwrap().file_name();
        let name = name.to_string_lossy();
        let rest = name
            .strip_prefix("mt-bench-")
            .and_then(|s| s.strip_suffix(".jsonl"))
            .unwrap_or_else(|| panic!("unexpected bench filename: {name}"));
        let parts: Vec<&str> = rest.split('-').collect();
        assert_eq!(parts.len(), 2, "expected <pid>-<timestamp>, got {rest}");
        assert!(
            parts
                .iter()
                .all(|p| !p.is_empty() && p.chars().all(|c| c.is_ascii_digit())),
            "expected two numeric segments, got {rest}"
        );
    }
}
