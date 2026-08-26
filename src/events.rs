use serde::Serialize;
use std::io::Write;

pub struct EventWriter<W: Write> {
    out: W,
}

impl<W: Write> EventWriter<W> {
    pub fn new(out: W) -> Self {
        Self { out }
    }

    pub fn emit<T: Serialize>(&mut self, value: &T) -> anyhow::Result<()> {
        serde_json::to_writer(&mut self.out, value)?;
        self.out.write_all(b"\n")?;
        self.out.flush()?;
        Ok(())
    }
}

#[derive(Serialize)]
pub struct StartEvent<'a> {
    pub event: &'static str,
    pub task: &'a str,
    pub repos: &'a [String],
}

#[derive(Serialize)]
pub struct RepoStartEvent<'a> {
    pub event: &'static str,
    pub repo: &'a str,
}

#[derive(Serialize)]
pub struct RepoDoneEvent<'a> {
    pub event: &'static str,
    pub repo: &'a str,
}

#[derive(Serialize)]
pub struct RepoFailedEvent<'a> {
    pub event: &'static str,
    pub repo: &'a str,
    pub error: &'a str,
}

#[derive(Serialize)]
pub struct PhaseEvent {
    pub event: &'static str,
    pub phase: &'static str,
}

#[derive(Serialize)]
pub struct FailedEvent<'a> {
    pub event: &'static str,
    pub error: &'a str,
}

#[derive(Serialize)]
pub struct HookStartEvent<'a> {
    pub event: &'static str,
    pub hook: &'a str,
    pub blocking: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<&'a str>,
}

#[derive(Serialize)]
pub struct HookDoneEvent<'a> {
    pub event: &'static str,
    pub hook: &'a str,
    pub blocking: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<&'a str>,
}

#[derive(Serialize)]
pub struct HookFailedEvent<'a> {
    pub event: &'static str,
    pub hook: &'a str,
    pub blocking: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dir: Option<&'a str>,
    pub error: &'a str,
}

#[derive(Serialize)]
pub struct ResultEvent<'a> {
    pub event: &'static str,
    #[serde(flatten)]
    pub body: &'a crate::json_out::NewOut,
}

#[derive(Serialize)]
pub struct CheckStartEvent<'a> {
    pub event: &'static str,
    pub task: &'a str,
    pub repos: &'a [String],
}

#[derive(Serialize)]
pub struct RepoCheckedEvent<'a> {
    pub event: &'static str,
    #[serde(flatten)]
    pub repo: &'a crate::json_out::RmCheckRepo,
}

#[derive(Serialize)]
pub struct CheckResultEvent<'a> {
    pub event: &'static str,
    #[serde(flatten)]
    pub body: &'a crate::json_out::RmCheckOut,
}

pub fn start<'a>(task: &'a str, repos: &'a [String]) -> StartEvent<'a> {
    StartEvent {
        event: "start",
        task,
        repos,
    }
}

pub fn repo_start<'a>(repo: &'a str) -> RepoStartEvent<'a> {
    RepoStartEvent {
        event: "repo_start",
        repo,
    }
}

pub fn repo_done<'a>(repo: &'a str) -> RepoDoneEvent<'a> {
    RepoDoneEvent {
        event: "repo_done",
        repo,
    }
}

pub fn repo_failed<'a>(repo: &'a str, error: &'a str) -> RepoFailedEvent<'a> {
    RepoFailedEvent {
        event: "repo_failed",
        repo,
        error,
    }
}

pub fn phase(phase: &'static str) -> PhaseEvent {
    PhaseEvent {
        event: "phase",
        phase,
    }
}

pub fn result<'a>(body: &'a crate::json_out::NewOut) -> ResultEvent<'a> {
    ResultEvent {
        event: "result",
        body,
    }
}

pub fn failed<'a>(error: &'a str) -> FailedEvent<'a> {
    FailedEvent {
        event: "failed",
        error,
    }
}

pub fn check_start<'a>(task: &'a str, repos: &'a [String]) -> CheckStartEvent<'a> {
    CheckStartEvent {
        event: "check_start",
        task,
        repos,
    }
}

pub fn repo_checked<'a>(repo: &'a crate::json_out::RmCheckRepo) -> RepoCheckedEvent<'a> {
    RepoCheckedEvent {
        event: "repo_checked",
        repo,
    }
}

pub fn check_result<'a>(body: &'a crate::json_out::RmCheckOut) -> CheckResultEvent<'a> {
    CheckResultEvent {
        event: "check_result",
        body,
    }
}

pub fn hook_start<'a>(
    hook: &'a str,
    blocking: bool,
    repo: Option<&'a str>,
    dir: Option<&'a str>,
) -> HookStartEvent<'a> {
    HookStartEvent {
        event: "hook_start",
        hook,
        blocking,
        repo,
        dir,
    }
}

pub fn hook_done<'a>(
    hook: &'a str,
    blocking: bool,
    repo: Option<&'a str>,
    dir: Option<&'a str>,
) -> HookDoneEvent<'a> {
    HookDoneEvent {
        event: "hook_done",
        hook,
        blocking,
        repo,
        dir,
    }
}

pub fn hook_failed<'a>(
    hook: &'a str,
    blocking: bool,
    repo: Option<&'a str>,
    dir: Option<&'a str>,
    error: &'a str,
) -> HookFailedEvent<'a> {
    HookFailedEvent {
        event: "hook_failed",
        hook,
        blocking,
        repo,
        dir,
        error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn emit_writes_one_json_object_per_line_and_flushes() {
        let mut buf = Vec::new();
        let mut w = EventWriter::new(&mut buf);
        let repos = vec!["a".to_string()];
        w.emit(&start("t", &repos)).unwrap();
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "{\"event\":\"start\",\"task\":\"t\",\"repos\":[\"a\"]}\n"
        );
    }

    #[test]
    fn hook_start_serializes_event_and_skips_none_optionals() {
        let json = serde_json::to_string(&hook_start("lint", true, None, None)).unwrap();
        assert_eq!(
            json,
            r#"{"event":"hook_start","hook":"lint","blocking":true}"#
        );

        let json = serde_json::to_string(&hook_start("lint", false, Some("api"), Some("/w/t")))
            .unwrap();
        assert_eq!(
            json,
            r#"{"event":"hook_start","hook":"lint","blocking":false,"repo":"api","dir":"/w/t"}"#
        );
    }

    #[test]
    fn hook_done_and_failed_include_error_only_on_failed() {
        let done = serde_json::to_string(&hook_done("lint", true, None, None)).unwrap();
        assert_eq!(
            done,
            r#"{"event":"hook_done","hook":"lint","blocking":true}"#
        );

        let failed =
            serde_json::to_string(&hook_failed("lint", false, None, None, "boom")).unwrap();
        assert_eq!(
            failed,
            r#"{"event":"hook_failed","hook":"lint","blocking":false,"error":"boom"}"#
        );
    }

    #[test]
    fn check_events_serialize_with_their_discriminators() {
        let repos = vec!["api".to_string(), "web".to_string()];
        assert_eq!(
            serde_json::to_string(&check_start("t", &repos)).unwrap(),
            r#"{"event":"check_start","task":"t","repos":["api","web"]}"#
        );

        let repo = crate::json_out::RmCheckRepo {
            name: "web".into(),
            untracked: 18499,
            modified: 0,
            unpushed: 0,
            staged: 0,
            blocked: true,
            paths: vec!["build_out/".into()],
            error: None,
        };
        assert_eq!(
            serde_json::to_string(&repo_checked(&repo)).unwrap(),
            r#"{"event":"repo_checked","name":"web","untracked":18499,"modified":0,"staged":0,"unpushed":0,"blocked":true,"paths":["build_out/"]}"#
        );

        let body = crate::json_out::RmCheckOut {
            task: "t".into(),
            blocked: false,
            repos: Vec::new(),
        };
        assert_eq!(
            serde_json::to_string(&check_result(&body)).unwrap(),
            r#"{"event":"check_result","task":"t","blocked":false,"repos":[]}"#
        );
    }
}
