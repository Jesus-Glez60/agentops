//! The real agents behind `AgentDriver`: one `claude -p` or `codex exec`
//! process per turn, run in the repo root, its JSON lines parsed as they
//! arrive. Claude Code's stream reports usage on every turn
//! (`rate_limit_event`); Codex's doesn't, so a Codex turn's usage comes
//! from its rollout file after it exits (`rollout`), and a Codex failure
//! on its own is never a quota.

use std::io::{BufRead, BufReader};
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use serde_json::Value;

use super::{says_done, Agent, AgentDriver, Failure, Interrupted, Reading, Session, TurnOutcome, TurnProfile};

/// Runs both agents. `claude` and `codex` are the programs to spawn, so a
/// test can point them at a script.
pub(crate) struct Drivers {
    pub(crate) root: PathBuf,
    pub(crate) claude: PathBuf,
    pub(crate) codex: PathBuf,
    pub(crate) permission_mode: String,
    pub(crate) sandbox: String,
    /// Codex's `-m`; else its config's model.
    pub(crate) codex_model: Option<String>,
    pub(crate) turn_timeout: Duration,
    /// Set by Ctrl-C: the running turn is stopped.
    pub(crate) interrupted: Arc<AtomicBool>,
    /// Codex's `sessions` directory, where a turn's usage is read; `None`
    /// reads none.
    pub(crate) codex_sessions: Option<PathBuf>,
    /// Each turn's stdout lines are copied here when set
    /// (`AGENTOPS_ROUTE_RAW`).
    pub(crate) raw_dir: Option<PathBuf>,
    /// The TUI's live pane: a display line per event, and the agent's
    /// stderr, which is piped here instead of inherited (it would tear a
    /// full-screen terminal).
    pub(crate) stream: Option<mpsc::Sender<String>>,
}

pub(crate) fn claude_args(session: &Session, prompt: &str, permission_mode: &str, extra: &[String]) -> Vec<String> {
    let mut args: Vec<String> = ["-p", "--output-format", "stream-json", "--verbose", "--permission-mode", permission_mode].iter().map(|s| s.to_string()).collect();
    match session {
        Session::New(Some(id)) => args.extend(["--session-id".into(), id.clone()]),
        Session::Resume(id) => args.extend(["--resume".into(), id.clone()]),
        Session::New(None) => {}
    }
    args.extend(extra.iter().cloned());
    args.extend(["--".into(), prompt.into()]);
    args
}

/// `--sandbox` and `-m` go before `resume`: Codex reads them there.
pub(crate) fn codex_args(session: &Session, prompt: &str, sandbox: &str, model: Option<&str>, extra: &[String]) -> Vec<String> {
    let mut args: Vec<String> = vec!["exec".into(), "--sandbox".into(), sandbox.into()];
    if let Some(m) = model {
        args.extend(["-m".into(), m.into()]);
    }
    args.extend(extra.iter().cloned());
    if let Session::Resume(id) = session {
        args.extend(["resume".into(), id.clone()]);
    }
    args.extend(["--json".into(), "--".into(), prompt.into()]);
    args
}

/// Folds Claude Code stream-json lines into a turn's outcome.
#[derive(Default)]
pub(crate) struct ClaudeStream {
    pub(crate) outcome: TurnOutcome,
}

impl ClaudeStream {
    pub(crate) fn line(&mut self, v: &Value) {
        if let Some(id) = v["session_id"].as_str() {
            self.outcome.session_id = id.to_string();
        }
        match v["type"].as_str() {
            Some("assistant") => {
                let text: String = v["message"]["content"].as_array().into_iter().flatten().filter_map(|b| b["text"].as_str()).collect::<Vec<_>>().join("\n");
                if !text.is_empty() {
                    self.outcome.last_message = text;
                }
                if let Some(kind) = v["error"].as_str() {
                    self.failure().kind = Some(kind.to_string());
                }
            }
            Some("rate_limit_event") => self.outcome.reading = Some(claude_reading(&v["rate_limit_info"])),
            Some("system") if v["subtype"].as_str() == Some("init") => self.outcome.model = v["model"].as_str().map(String::from),
            Some("result") => {
                if !v["structured_output"].is_null() {
                    self.outcome.structured = Some(v["structured_output"].to_string());
                }
                let u = &v["usage"];
                if u.is_object() {
                    let cache = ["cache_creation_input_tokens", "cache_read_input_tokens"].iter().filter_map(|k| u[*k].as_u64()).sum();
                    self.outcome.tokens = Some((u["input_tokens"].as_u64().unwrap_or_default(), u["output_tokens"].as_u64().unwrap_or_default(), cache));
                }
                if let Some(text) = v["result"].as_str() {
                    if v["is_error"].as_bool() == Some(true) {
                        self.failure().message = text.to_string();
                    } else if self.outcome.last_message.is_empty() {
                        self.outcome.last_message = text.to_string();
                    }
                }
                if v["is_error"].as_bool() == Some(true) {
                    let status = v["api_error_status"].as_u64().map(|s| s as u16);
                    self.failure().http_status = status;
                }
            }
            _ => {}
        }
    }

    fn failure(&mut self) -> &mut Failure {
        self.outcome.failure.get_or_insert_with(Failure::default)
    }

    pub(crate) fn finish(mut self) -> TurnOutcome {
        self.outcome.done = says_done(&self.outcome.last_message);
        self.outcome
    }
}

/// `rate_limit_info` to a reading: `blocked_until` is the latest reset of
/// the windows that refused (or the event's own, when it refused with no
/// per-window detail). The top-level `utilization` comes only with a
/// warning or refusal; otherwise it's the fullest window's.
pub(crate) fn claude_reading(info: &Value) -> Reading {
    let status = info["status"].as_str().unwrap_or_default().to_string();
    let windows = info["unifiedWindows"].as_object();
    let mut blocked_until = windows.into_iter().flatten().filter(|(_, w)| w["status"].as_str() == Some("rejected")).filter_map(|(_, w)| w["resetsAt"].as_i64()).max();
    if blocked_until.is_none() && status == "rejected" {
        blocked_until = info["resetsAt"].as_i64();
    }
    let fullest = windows.into_iter().flatten().filter_map(|(_, w)| w["utilization"].as_f64()).reduce(f64::max);
    Reading { utilization: info["utilization"].as_f64().or(fullest), status, blocked_until }
}

/// Folds `codex exec --json` lines into a turn's outcome.
#[derive(Default)]
pub(crate) struct CodexStream {
    pub(crate) outcome: TurnOutcome,
}

impl CodexStream {
    pub(crate) fn line(&mut self, v: &Value) {
        match v["type"].as_str() {
            Some("thread.started") => self.outcome.session_id = v["thread_id"].as_str().unwrap_or_default().to_string(),
            Some("item.completed") if v["item"]["type"].as_str() == Some("agent_message") => self.outcome.last_message = v["item"]["text"].as_str().unwrap_or_default().to_string(),
            // `cached_input_tokens` is part of `input_tokens`.
            Some("turn.completed") if v["usage"].is_object() => {
                let u = &v["usage"];
                let (input, cached) = (u["input_tokens"].as_u64().unwrap_or_default(), u["cached_input_tokens"].as_u64().unwrap_or_default());
                self.outcome.tokens = Some((input.saturating_sub(cached), u["output_tokens"].as_u64().unwrap_or_default(), cached));
            }
            Some("turn.failed") | Some("error") => {
                let message = v["error"]["message"].as_str().or(v["message"].as_str()).unwrap_or("codex reported an error").to_string();
                self.outcome.failure = Some(Failure { kind: None, http_status: None, message });
            }
            _ => {}
        }
    }

    pub(crate) fn finish(mut self) -> TurnOutcome {
        self.outcome.done = says_done(&self.outcome.last_message);
        self.outcome
    }
}

/// One line for the TUI's live pane: the assistant's text, or the tool it
/// called. `None` for events with nothing to show.
pub(crate) fn display_line(agent: Agent, v: &Value) -> Option<String> {
    let text = match (agent, v["type"].as_str()) {
        (Agent::ClaudeCode, Some("assistant")) => v["message"]["content"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|b| match b["type"].as_str() {
                Some("text") => b["text"].as_str().map(String::from),
                Some("tool_use") => b["name"].as_str().map(|n| format!("→ {n}")),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n"),
        (Agent::Codex, Some("item.completed")) => match v["item"]["type"].as_str() {
            Some("agent_message") => v["item"]["text"].as_str().unwrap_or_default().to_string(),
            Some("command_execution") => format!("→ {}", v["item"]["command"].as_str().unwrap_or_default()),
            Some(other) => format!("→ {other}"),
            None => String::new(),
        },
        _ => String::new(),
    };
    (!text.trim().is_empty()).then_some(text)
}

/// Sends each line `from` produces, read as lossy UTF-8 so one bad byte
/// can't end the reader and leave the child blocked on a full pipe.
fn forward_lines(from: impl std::io::Read + Send + 'static, to: mpsc::Sender<String>) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(from);
        let mut buf = Vec::new();
        loop {
            buf.clear();
            match reader.read_until(b'\n', &mut buf) {
                Ok(0) | Err(_) => break,
                Ok(_) => {
                    let line = String::from_utf8_lossy(&buf).trim_end_matches(['\n', '\r']).to_string();
                    if to.send(line).is_err() {
                        break;
                    }
                }
            }
        }
    });
}

impl AgentDriver for Drivers {
    fn run_turn(&mut self, agent: Agent, session: &Session, prompt: &str, profile: &TurnProfile, on_session: &mut dyn FnMut(&str) -> Result<()>) -> Result<TurnOutcome> {
        let (program, args) = match agent {
            Agent::ClaudeCode => (&self.claude, claude_args(session, prompt, &self.permission_mode, &profile.extra_args)),
            Agent::Codex => (&self.codex, codex_args(session, prompt, &self.sandbox, self.codex_model.as_deref(), &profile.extra_args)),
        };
        if self.interrupted.load(Ordering::SeqCst) {
            return Err(Interrupted.into());
        }
        // A chosen or resumed id is known before the turn starts.
        if let Session::New(Some(id)) | Session::Resume(id) = session {
            on_session(id)?;
        }
        // Its own process group, so a stop reaches the agent's tool
        // processes too, and the terminal's Ctrl-C reaches only the router.
        let stderr = if self.stream.is_some() { Stdio::piped() } else { Stdio::inherit() };
        let cwd = profile.cwd.as_ref().unwrap_or(&self.root);
        let mut child = Command::new(program).args(&args).current_dir(cwd).process_group(0).stdin(Stdio::null()).stdout(Stdio::piped()).stderr(stderr).spawn().with_context(|| format!("starting {}", program.display()))?;
        let (tx, rx) = mpsc::channel();
        forward_lines(child.stdout.take().context("no stdout")?, tx);
        // Its own reader, or a chatty agent blocks once the pipe fills.
        if let (Some(err), Some(stream)) = (child.stderr.take(), &self.stream) {
            forward_lines(err, stream.clone());
        }
        let deadline = Instant::now() + self.turn_timeout;
        let (mut claude, mut codex) = (ClaudeStream::default(), CodexStream::default());
        let mut raw = match &self.raw_dir {
            Some(dir) => {
                std::fs::create_dir_all(dir)?;
                Some(std::fs::File::create(dir.join(format!("{}-{}.jsonl", agent.as_str(), crate::recall_eval::unix_secs())))?)
            }
            None => None,
        };
        let mut announced = !matches!(session, Session::New(None));
        loop {
            // Checked every time round, not only when the agent goes quiet:
            // an agent printing a line every 200 ms would never be stopped.
            if self.interrupted.load(Ordering::SeqCst) {
                stop(&mut child);
                return Err(Interrupted.into());
            }
            match rx.recv_timeout(deadline.saturating_duration_since(Instant::now()).min(Duration::from_millis(200))) {
                Ok(line) => {
                    if let Some(f) = raw.as_mut() {
                        use std::io::Write;
                        let _ = writeln!(f, "{line}");
                    }
                    let Ok(v) = serde_json::from_str::<Value>(&line) else { continue };
                    if let (Some(stream), Some(shown)) = (&self.stream, display_line(agent, &v)) {
                        let _ = stream.send(shown);
                    }
                    match agent {
                        Agent::ClaudeCode => claude.line(&v),
                        Agent::Codex => codex.line(&v),
                    }
                    if !announced && agent == Agent::Codex && !codex.outcome.session_id.is_empty() {
                        announced = true;
                        if let Err(e) = on_session(&codex.outcome.session_id) {
                            stop(&mut child);
                            return Err(e);
                        }
                    }
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                Err(mpsc::RecvTimeoutError::Timeout) if Instant::now() >= deadline => {
                    stop(&mut child);
                    anyhow::bail!("{} turn timed out after {:?}", agent.as_str(), self.turn_timeout);
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
            }
        }
        let status = child.wait()?;
        let mut outcome = match agent {
            Agent::ClaudeCode => claude.finish(),
            Agent::Codex => codex.finish(),
        };
        if agent == Agent::Codex && !outcome.session_id.is_empty() {
            self.read_codex_usage(&mut outcome, matches!(session, Session::New(None)) && !profile.no_hooks);
        }
        if outcome.session_id.is_empty() {
            anyhow::bail!("{} exited ({status}) without a session id", agent.as_str());
        }
        if !announced {
            on_session(&outcome.session_id)?;
        }
        Ok(outcome)
    }
}

impl Drivers {
    /// Fills a Codex turn's reading from its rollout. On a session's first
    /// turn, also says when the AgentOps hooks didn't run for it: they
    /// rewrite the last-session file on every session start and prompt.
    fn read_codex_usage(&self, outcome: &mut TurnOutcome, first_turn: bool) {
        if first_turn {
            let last = std::fs::read_to_string(crate::handoff_cmd::last_session_path(&self.root)).unwrap_or_default();
            if !last.contains(&outcome.session_id) {
                outcome.notices.push(format!("Codex's AgentOps hooks didn't run for session {}: trust them in Codex's /hooks, or this session's work isn't recorded", outcome.session_id));
            }
        }
        let Some(root) = &self.codex_sessions else { return };
        let Some(text) = super::rollout::find(root, &outcome.session_id).and_then(|p| std::fs::read_to_string(p).ok()) else {
            outcome.notices.push(format!("no Codex rollout for thread {} under {}; its usage is unknown", outcome.session_id, root.display()));
            return;
        };
        let digest = super::rollout::digest(&text);
        outcome.reading = super::rollout::reading(&digest, outcome.last_message.trim().is_empty(), crate::recall_eval::unix_secs() as i64);
    }
}

/// SIGTERM to the turn's process group, then SIGKILL after 10 s.
pub(crate) fn stop(child: &mut std::process::Child) {
    let group = format!("-{}", child.id());
    let _ = Command::new("kill").args(["-TERM", "--", &group]).status();
    let until = Instant::now() + Duration::from_secs(10);
    while Instant::now() < until {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let _ = Command::new("kill").args(["-KILL", "--", &group]).status();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn fixture(name: &str) -> Vec<Value> {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/router").join(name);
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display())).lines().filter_map(|l| serde_json::from_str(l).ok()).collect()
    }

    #[test]
    fn a_real_claude_stream_gives_the_session_the_warning_and_the_reply() {
        let mut s = ClaudeStream::default();
        fixture("claude-ok.jsonl").iter().for_each(|v| s.line(v));
        let o = s.finish();
        assert!(!o.session_id.is_empty() && o.failure.is_none() && !o.done, "{o:?}");
        let r = o.reading.unwrap();
        assert_eq!((r.status.as_str(), r.blocked_until), ("allowed_warning", None), "a warning, even with overageStatus rejected, blocks nothing");
        assert!(r.utilization.unwrap() > 0.9);
    }

    #[test]
    fn an_allowed_reading_takes_the_fullest_windows_utilization() {
        let mut s = ClaudeStream::default();
        fixture("claude-allowed.jsonl").iter().for_each(|v| s.line(v));
        let r = s.finish().reading.unwrap();
        assert_eq!((r.status.as_str(), r.utilization, r.blocked_until), ("allowed", Some(0.71), None));
    }

    #[test]
    fn a_claude_limit_reads_as_rejected_until_the_latest_refusing_window_resets() {
        let mut s = ClaudeStream::default();
        fixture("claude-limit.jsonl").iter().for_each(|v| s.line(v));
        let o = s.finish();
        assert_eq!(o.reading.as_ref().map(|r| (r.status.as_str(), r.blocked_until)), Some(("rejected", Some(1796623200))), "{o:?}");
        assert_eq!(super::super::classify(&o), Some(super::super::FailureClass::Quota { blocked_until: Some(1796623200) }));
        assert_eq!(o.failure.unwrap().http_status, Some(429));
    }

    /// A real `--json-schema` turn (claude 2.1.311, hooks off): the reply is
    /// the result's `structured_output`, with its tokens and the model.
    #[test]
    fn a_real_structured_claude_turn_gives_the_schema_reply_its_tokens_and_model() {
        let mut s = ClaudeStream::default();
        fixture("claude-structured.jsonl").iter().for_each(|v| s.line(v));
        let o = s.finish();
        let reply: Value = serde_json::from_str(o.structured.as_deref().unwrap()).unwrap();
        assert_eq!((reply["worth"].as_bool(), reply["kind"].as_str()), (Some(true), Some("gotcha")), "{reply}");
        assert_eq!(o.tokens, Some((2, 459, 26332)), "the agent's own prompt is a cache write, kept apart");
        assert_eq!(o.model.as_deref(), Some("claude-opus-5-5"));
        assert_eq!(o.reading.map(|r| r.status), Some("allowed".into()));
        let mut c = CodexStream::default();
        fixture("codex-ok.jsonl").iter().for_each(|v| c.line(v));
        assert_eq!(c.finish().tokens, Some((16564 - 9984, 5, 9984)), "codex's turn.completed usage, its cached input apart");
    }

    #[test]
    fn a_real_codex_stream_gives_the_thread_and_the_reply_and_a_failure_is_never_quota() {
        let mut s = CodexStream::default();
        fixture("codex-ok.jsonl").iter().for_each(|v| s.line(v));
        let o = s.finish();
        assert_eq!((o.session_id.is_empty(), o.last_message.as_str(), o.done), (false, "ok", false));
        let mut s = CodexStream::default();
        fixture("codex-failed.jsonl").iter().for_each(|v| s.line(v));
        let o = s.finish();
        assert_eq!(super::super::classify(&o), Some(super::super::FailureClass::Other), "{o:?}");
    }

    #[test]
    fn the_args_resume_by_id_and_put_codexs_sandbox_before_resume() {
        assert_eq!(claude_args(&Session::New(Some("u".into())), "p", "acceptEdits", &[])[6..], ["--session-id", "u", "--", "p"]);
        assert_eq!(claude_args(&Session::Resume("u".into()), "p", "acceptEdits", &[])[6..], ["--resume", "u", "--", "p"]);
        assert_eq!(codex_args(&Session::Resume("t".into()), "p", "workspace-write", None, &[]), ["exec", "--sandbox", "workspace-write", "resume", "t", "--json", "--", "p"]);
        assert_eq!(codex_args(&Session::New(None), "p", "workspace-write", Some("m1"), &[])[3..5], ["-m", "m1"]);
        // A profile's args go before the prompt (and before Codex's resume).
        let extra = ["--x".to_string(), "1".to_string()];
        assert_eq!(claude_args(&Session::New(None), "p", "acceptEdits", &extra)[6..], ["--x", "1", "--", "p"]);
        assert_eq!(codex_args(&Session::New(None), "p", "read-only", None, &extra), ["exec", "--sandbox", "read-only", "--x", "1", "--json", "--", "p"]);
    }

    /// A turn past its timeout is stopped with its whole process group: the
    /// agent's own child (a tool it ran) dies with it.
    #[test]
    fn a_timed_out_turn_kills_the_agents_process_group() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("hang.sh");
        let pidfile = dir.path().join("tool.pid");
        std::fs::write(&script, format!("#!/bin/sh\nsleep 300 &\necho $! > {}\nwait\n", pidfile.display())).unwrap();
        std::process::Command::new("chmod").args(["+x", script.to_str().unwrap()]).status().unwrap();
        let mut d = Drivers { root: dir.path().to_path_buf(), claude: script.clone(), codex: script, permission_mode: "acceptEdits".into(), sandbox: "workspace-write".into(), codex_model: None, turn_timeout: Duration::from_secs(2), interrupted: Arc::default(), codex_sessions: None, raw_dir: None, stream: None };
        let err = d.run_turn(Agent::Codex, &Session::New(None), "go", &TurnProfile::default(), &mut |_: &str| Ok(())).unwrap_err().to_string();
        assert!(err.contains("timed out"), "{err}");
        let tool = std::fs::read_to_string(&pidfile).unwrap().trim().to_string();
        // Gone, or a zombie waiting for a reaper (a container's PID 1 may
        // not reap); allow the signal a moment to land.
        let running = || {
            let out = std::process::Command::new("ps").args(["-o", "stat=", "-p", &tool]).output().unwrap();
            let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
            !stat.is_empty() && !stat.starts_with('Z')
        };
        let until = Instant::now() + Duration::from_secs(3);
        while running() && Instant::now() < until {
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(!running(), "the agent's tool process {tool} outlived the stop");
    }

    #[test]
    fn an_interrupt_stops_the_turn() {
        let interrupted: Arc<AtomicBool> = Arc::default();
        let mut d = Drivers { root: ".".into(), claude: "sleep".into(), codex: "sleep".into(), permission_mode: "acceptEdits".into(), sandbox: "workspace-write".into(), codex_model: None, turn_timeout: Duration::from_secs(60), interrupted: interrupted.clone(), codex_sessions: None, raw_dir: None, stream: None };
        interrupted.store(true, Ordering::SeqCst);
        let err = d.run_turn(Agent::Codex, &Session::New(None), "go", &TurnProfile::default(), &mut |_: &str| Ok(())).unwrap_err();
        assert!(err.downcast_ref::<Interrupted>().is_some(), "{err}");
    }

    /// A Codex turn's usage comes from its rollout, and the first turn says
    /// when the hooks didn't record the session.
    #[test]
    fn a_codex_turn_reads_its_rollout_and_notices_hooks_that_didnt_run() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("codex.sh");
        std::fs::write(&script, "#!/bin/sh\nprintf '{\"type\":\"thread.started\",\"thread_id\":\"t-abc\"}\\n{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"working\"}}\\n'\n").unwrap();
        std::process::Command::new("chmod").args(["+x", script.to_str().unwrap()]).status().unwrap();
        let sessions = dir.path().join("sessions/2026/12/02");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::copy(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/router/codex-rollout-ok.jsonl"), sessions.join("rollout-2026-12-02T18-49-33-t-abc.jsonl")).unwrap();
        let root = tempfile::tempdir().unwrap();
        let mut d = Drivers { root: root.path().to_path_buf(), claude: script.clone(), codex: script, permission_mode: "acceptEdits".into(), sandbox: "workspace-write".into(), codex_model: None, turn_timeout: Duration::from_secs(20), interrupted: Arc::default(), codex_sessions: Some(dir.path().join("sessions")), raw_dir: Some(dir.path().join("raw")), stream: None };
        let o = d.run_turn(Agent::Codex, &Session::New(None), "go", &TurnProfile::default(), &mut |_: &str| Ok(())).unwrap();
        assert_eq!(o.reading.as_ref().map(|r| (r.status.as_str(), r.utilization)), Some(("allowed", Some(0.25))), "{o:?}");
        assert!(o.notices.iter().any(|n| n.contains("hooks didn't run for session t-abc")), "{:?}", o.notices);
        let raw: Vec<_> = std::fs::read_dir(dir.path().join("raw")).unwrap().collect();
        assert_eq!(raw.len(), 1, "one raw log per turn");

        // The hooks recorded the session: no notice. A resumed turn isn't checked.
        std::fs::create_dir_all(root.path().join(".context")).unwrap();
        std::fs::write(crate::handoff_cmd::last_session_path(root.path()), r#"{"session_id":"t-abc","agent":"codex"}"#).unwrap();
        let o = d.run_turn(Agent::Codex, &Session::New(None), "go", &TurnProfile::default(), &mut |_: &str| Ok(())).unwrap();
        assert!(o.notices.is_empty(), "{:?}", o.notices);
        d.codex_sessions = Some(dir.path().join("elsewhere"));
        let o = d.run_turn(Agent::Codex, &Session::Resume("t-abc".into()), "go", &TurnProfile::default(), &mut |_: &str| Ok(())).unwrap();
        assert!(o.reading.is_none() && o.notices.iter().any(|n| n.contains("no Codex rollout")), "{o:?}");
    }

    /// Both agents run in the repo root: a fake agent prints its cwd.
    #[test]
    fn both_drivers_run_their_agent_in_the_repo_root() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("fake-agent.sh");
        std::fs::write(&script, "#!/bin/sh\nprintf '{\"type\":\"thread.started\",\"thread_id\":\"t1\"}\\n{\"type\":\"item.completed\",\"item\":{\"type\":\"agent_message\",\"text\":\"%s\\\\nDONE\"}}\\n' \"$(pwd -P)\"\nprintf '{\"type\":\"system\",\"session_id\":\"s1\"}\\n{\"type\":\"assistant\",\"session_id\":\"s1\",\"message\":{\"content\":[{\"type\":\"text\",\"text\":\"%s\\\\nDONE\"}]}}\\n' \"$(pwd -P)\"\n").unwrap();
        std::process::Command::new("chmod").args(["+x", script.to_str().unwrap()]).status().unwrap();
        let root = tempfile::tempdir().unwrap();
        let want = root.path().canonicalize().unwrap().to_string_lossy().to_string();
        let mut d = Drivers { root: root.path().to_path_buf(), claude: script.clone(), codex: script, permission_mode: "acceptEdits".into(), sandbox: "workspace-write".into(), codex_model: None, turn_timeout: Duration::from_secs(20), interrupted: Arc::default(), codex_sessions: None, raw_dir: None, stream: None };
        for agent in [Agent::ClaudeCode, Agent::Codex] {
            let mut seen = Vec::new();
            let o = d.run_turn(agent, &Session::New(None), "go", &TurnProfile::default(), &mut |id: &str| {
                seen.push(id.to_string());
                Ok(())
            }).unwrap();
            assert!(o.last_message.starts_with(&want) && o.done, "{agent:?}: {o:?}");
            assert_eq!(seen.len(), 1, "the session is announced once");
        }
    }

    fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
        std::process::Command::new("chmod").args(["+x", path.to_str().unwrap()]).status().unwrap();
        path
    }

    fn drivers(root: &Path, agent: PathBuf) -> Drivers {
        Drivers { root: root.to_path_buf(), claude: agent.clone(), codex: agent, permission_mode: "acceptEdits".into(), sandbox: "workspace-write".into(), codex_model: None, turn_timeout: Duration::from_secs(20), interrupted: Arc::default(), codex_sessions: None, raw_dir: None, stream: None }
    }

    /// An invalid byte mid-stream doesn't end the reader: the lines after it
    /// still arrive and the turn finishes.
    #[test]
    fn an_invalid_utf8_line_doesnt_stall_the_turn() {
        let dir = tempfile::tempdir().unwrap();
        let agent = script(dir.path(), "bad-utf8.sh", r#"printf '{"type":"thread.started","thread_id":"t1"}\n\377\376 junk\n{"type":"item.completed","item":{"type":"agent_message","text":"DONE"}}\n'"#);
        let mut d = drivers(dir.path(), agent);
        let o = d.run_turn(Agent::Codex, &Session::New(None), "go", &TurnProfile::default(), &mut |_: &str| Ok(())).unwrap();
        assert!(o.done && o.session_id == "t1", "{o:?}");
    }

    /// With the TUI on, stderr is piped and read on its own thread: a flood
    /// of it can't block the agent, and it reaches the live pane.
    #[test]
    fn a_stderr_flood_reaches_the_stream_without_blocking_the_agent() {
        let dir = tempfile::tempdir().unwrap();
        let agent = script(dir.path(), "noisy.sh", r#"i=0; while [ $i -lt 20000 ]; do echo "noise $i" >&2; i=$((i+1)); done
printf '{"type":"thread.started","thread_id":"t1"}\n{"type":"item.completed","item":{"type":"agent_message","text":"DONE"}}\n'"#);
        let (tx, rx) = mpsc::channel();
        let mut d = drivers(dir.path(), agent);
        d.stream = Some(tx);
        let o = d.run_turn(Agent::Codex, &Session::New(None), "go", &TurnProfile::default(), &mut |_: &str| Ok(())).unwrap();
        assert!(o.done, "{o:?}");
        let shown: Vec<String> = rx.try_iter().collect();
        assert!(shown.iter().any(|l| l == "noise 19999"), "stderr reaches the stream");
        assert!(shown.iter().any(|l| l == "DONE"), "the reply is shown: {:?}", &shown[shown.len().saturating_sub(3)..]);
    }

    /// An agent that never goes quiet is still stopped by Ctrl-C.
    #[test]
    fn an_interrupt_stops_an_agent_that_never_goes_quiet() {
        let dir = tempfile::tempdir().unwrap();
        let agent = script(dir.path(), "chatty.sh", r#"printf '{"type":"thread.started","thread_id":"t1"}\n'; while true; do echo '{"type":"turn.started"}'; sleep 0.05; done"#);
        let mut d = drivers(dir.path(), agent);
        let flag = d.interrupted.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(500));
            flag.store(true, Ordering::SeqCst);
        });
        let started = Instant::now();
        let err = d.run_turn(Agent::Codex, &Session::New(None), "go", &TurnProfile::default(), &mut |_: &str| Ok(())).unwrap_err();
        assert!(err.downcast_ref::<Interrupted>().is_some(), "{err}");
        assert!(started.elapsed() < Duration::from_secs(12), "stopped promptly, not at the timeout");
    }

    /// A profile picks the working directory, adds its args, and with hooks
    /// off skips the "hooks didn't run" notice.
    #[test]
    fn a_profile_sets_the_cwd_and_args_and_skips_the_hooks_notice() {
        let dir = tempfile::tempdir().unwrap();
        let agent = script(dir.path(), "echo-args.sh", r#"printf '{"type":"thread.started","thread_id":"t1"}\n{"type":"item.completed","item":{"type":"agent_message","text":"%s|%s"}}\n' "$(pwd -P)" "$*""#);
        let cwd = tempfile::tempdir().unwrap();
        let mut d = drivers(dir.path(), agent);
        d.codex_sessions = Some(dir.path().join("none"));
        let profile = TurnProfile { cwd: Some(cwd.path().to_path_buf()), extra_args: vec!["--ephemeral".into()], no_hooks: true };
        let o = d.run_turn(Agent::Codex, &Session::New(None), "go", &profile, &mut |_: &str| Ok(())).unwrap();
        let (seen_cwd, seen_args) = o.last_message.split_once('|').unwrap();
        assert_eq!(seen_cwd, cwd.path().canonicalize().unwrap().to_string_lossy());
        assert!(seen_args.contains("--ephemeral"), "{seen_args}");
        assert!(!o.notices.iter().any(|n| n.contains("hooks didn't run")), "{:?}", o.notices);
    }

    #[test]
    fn the_live_pane_shows_replies_and_tool_calls_only() {
        let claude = serde_json::json!({"type":"assistant","message":{"content":[{"type":"text","text":"Reading it"},{"type":"tool_use","name":"Bash"}]}});
        assert_eq!(display_line(Agent::ClaudeCode, &claude).as_deref(), Some("Reading it\n→ Bash"));
        let codex = serde_json::json!({"type":"item.completed","item":{"type":"command_execution","command":"cargo test"}});
        assert_eq!(display_line(Agent::Codex, &codex).as_deref(), Some("→ cargo test"));
        assert_eq!(display_line(Agent::ClaudeCode, &serde_json::json!({"type":"rate_limit_event"})), None);
    }
}
