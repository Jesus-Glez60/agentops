//! `agentops route`: wires the router to the real agents, H4's handoff
//! calls and the terminal, and holds the one-writer guards: one router per
//! checkout (a lock file) and no worktrees (a receipt binds per checkout).
//! A separate clone of the same repo can't be detected. With `--plan` it
//! runs or merges one phase of a stored plan (`plan`) under the same lock.

use std::io::{BufRead, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};

use super::drivers::Drivers;
use super::{Agent, Clock, Handoffs, Notifier, OnReset, RouteEvent, Router, Settings};
use crate::handoff_cmd::{self, OpenHandoff, Received};

/// How long a handoff call may take: it makes one LLM call.
const HANDOFF_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) struct Options {
    pub(crate) path: PathBuf,
    pub(crate) task: String,
    pub(crate) agent: String,
    pub(crate) max_turns: u32,
    pub(crate) switch_threshold: String,
    pub(crate) on_reset: Option<String>,
    pub(crate) handoff_at: Option<f64>,
    pub(crate) permission_mode: String,
    pub(crate) sandbox: String,
    pub(crate) codex_model: Option<String>,
    pub(crate) turn_timeout: String,
    pub(crate) max_wait: String,
    /// `--plan`: run (or `--merge`) a phase of this stored plan instead of
    /// `task`.
    pub(crate) plan: Option<i64>,
    pub(crate) phase: Option<i64>,
    pub(crate) base: Option<String>,
    pub(crate) merge: Option<i64>,
}

/// Runs the task and returns the exit code.
pub(crate) fn run(o: Options) -> Result<i32> {
    let start = Agent::parse(&o.agent).with_context(|| format!("--agent {}: expected claude-code or codex", o.agent))?;
    let root = repo_root(&o.path)?;
    refuse_worktree(&root)?;
    let _lock = RouteLock::take(&root)?;
    if let Some(plan_id) = o.plan {
        return run_plan(&root, plan_id, start, o);
    }
    let (repo_setting, global_setting) = router_tomls(&root);
    let on_reset = resolve_on_reset(o.on_reset.as_deref(), repo_setting.as_deref(), global_setting.as_deref())?;
    let interrupted: Arc<AtomicBool> = Arc::default();
    let ui = super::tui::wanted(std::io::stdin().is_terminal(), std::io::stdout().is_terminal(), std::io::stderr().is_terminal()).then(|| super::tui::Ui::start(&o.task, super::rollout::latest_reading(false, crate::recall_eval::unix_secs() as i64).into_iter().map(|r| (Agent::Codex, r)).collect(), interrupted.clone()));
    on_ctrl_c(interrupted.clone(), ui.as_ref().map(|u| u.live()));
    let settings = Settings { max_turns: o.max_turns, switch_threshold: parse_duration(&o.switch_threshold)?.as_secs() as i64, on_reset, handoff_at: o.handoff_at, max_wait: parse_duration(&o.max_wait)?.as_secs() as i64 };
    let mut drivers = Drivers { root: root.clone(), claude: "claude".into(), codex: "codex".into(), permission_mode: o.permission_mode, sandbox: o.sandbox, codex_model: o.codex_model, turn_timeout: parse_duration(&o.turn_timeout)?, interrupted: interrupted.clone(), codex_sessions: super::rollout::sessions_root(), raw_dir: std::env::var_os("AGENTOPS_ROUTE_RAW").map(PathBuf::from), stream: ui.as_ref().map(|u| u.live()) };
    let mut handoffs = RealHandoffs { path: root };
    let mut clock = SystemClock { interrupted };
    let exit = match ui {
        Some(ui) => {
            let mut notifier = ui.notifier();
            let exit = Router { driver: &mut drivers, handoffs: &mut handoffs, clock: &mut clock, notifier: &mut notifier, settings, task: o.task }.run(start);
            drop(notifier);
            // The screen goes with the terminal: print the run's lines, as
            // headless would have.
            for line in ui.finish() {
                eprintln!("agentops route: {line}");
            }
            exit
        }
        None => Router { driver: &mut drivers, handoffs: &mut handoffs, clock: &mut clock, notifier: &mut Terminal, settings, task: o.task }.run(start),
    };
    eprintln!("agentops route: {exit:?}");
    Ok(exit as i32)
}

/// `--plan`, under the lock `run` took: merges `--merge`'s phase, or runs
/// `--phase` (else the next startable one), under the TUI when there is a
/// terminal on every side, as a plain route does. A run exits 0 in
/// review and 3 failed; a merge exits 0 done and 3 when the merge landed
/// but the done move failed. A refusal (an `Err`, exit 1) changed nothing,
/// except that a run may first fail a phase this checkout's dead run left
/// running, which it says.
fn run_plan(root: &Path, plan_id: i64, start: Agent, o: Options) -> Result<i32> {
    let base = o.base.clone().unwrap_or_else(|| super::plan::default_base(root));
    let mut store = super::plan::StorePlans { root: root.to_path_buf() };
    if let Some(phase_id) = o.merge {
        return Ok(match super::plan::merge_phase(root, &mut store, plan_id, phase_id, &base)? {
            super::plan::Merged::Done { merged } => {
                eprintln!("agentops route: merged phase {phase_id} into {base} at {merged}; it is done");
                0
            }
            super::plan::Merged::Landed { why, .. } => {
                eprintln!("agentops route: {why}");
                super::Exit::Stopped as i32
            }
        });
    }
    let on_reset = resolve_on_reset(o.on_reset.as_deref(), router_tomls(root).0.as_deref(), router_tomls(root).1.as_deref())?;
    let settings = Settings { max_turns: o.max_turns, switch_threshold: parse_duration(&o.switch_threshold)?.as_secs() as i64, on_reset, handoff_at: o.handoff_at, max_wait: parse_duration(&o.max_wait)?.as_secs() as i64 };
    let turn_timeout = parse_duration(&o.turn_timeout)?;
    let interrupted: Arc<AtomicBool> = Arc::default();
    let ui = super::tui::wanted(std::io::stdin().is_terminal(), std::io::stdout().is_terminal(), std::io::stderr().is_terminal()).then(|| super::tui::Ui::start(&format!("plan {plan_id}"), super::rollout::latest_reading(false, crate::recall_eval::unix_secs() as i64).into_iter().map(|r| (Agent::Codex, r)).collect(), interrupted.clone()));
    on_ctrl_c(interrupted.clone(), ui.as_ref().map(|u| u.live()));
    let mut drivers = Drivers { root: root.to_path_buf(), claude: "claude".into(), codex: "codex".into(), permission_mode: o.permission_mode, sandbox: o.sandbox, codex_model: o.codex_model, turn_timeout, interrupted: interrupted.clone(), codex_sessions: super::rollout::sessions_root(), raw_dir: std::env::var_os("AGENTOPS_ROUTE_RAW").map(PathBuf::from), stream: ui.as_ref().map(|u| u.live()) };
    let mut handoffs = RealHandoffs { path: root.to_path_buf() };
    let mut clock = SystemClock { interrupted };
    let (mut tui_notifier, mut terminal) = (ui.as_ref().map(|u| u.notifier()), Terminal);
    let notifier: &mut dyn Notifier = match &mut tui_notifier {
        Some(n) => n,
        None => &mut terminal,
    };
    let ended = super::plan::Executor { root, store: &mut store, driver: &mut drivers, handoffs: &mut handoffs, clock: &mut clock, notifier, settings }.run(plan_id, o.phase, &base, start);
    drop(tui_notifier);
    // As for a plain route: the screen goes, its lines are printed.
    if let Some(ui) = ui {
        for line in ui.finish() {
            eprintln!("agentops route: {line}");
        }
    }
    let ended = ended?;
    eprintln!("agentops route: {}", ended_line(plan_id, &ended));
    Ok(match ended {
        super::plan::Ended::InReview { .. } => 0,
        super::plan::Ended::Failed { .. } => super::Exit::Stopped as i32,
    })
}

/// The line a plan run ends with, after the screen is gone (or headless):
/// for a phase in review, what waits for the author and how to give it.
fn ended_line(plan_id: i64, ended: &super::plan::Ended) -> String {
    match ended {
        super::plan::Ended::InReview { phase_id, head } => format!("phase {phase_id} is in review; awaiting the author: {}", super::plan::merge_wait(plan_id, *phase_id, head)),
        super::plan::Ended::Failed { phase_id, why } => format!("phase {phase_id} failed: {why}"),
    }
}

pub(crate) fn repo_root(path: &Path) -> Result<PathBuf> {
    let out = std::process::Command::new("git").args(["rev-parse", "--show-toplevel"]).current_dir(path).output().context("running git")?;
    anyhow::ensure!(out.status.success(), "{} is not in a git repository", path.display());
    Ok(PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

/// A receipt binds per checkout (H4), so the router runs both agents in
/// one: it refuses a worktree, whose git dir differs from the common one.
pub(crate) fn refuse_worktree(root: &Path) -> Result<()> {
    let ask = |arg: &str| -> Result<PathBuf> {
        let out = std::process::Command::new("git").args(["rev-parse", "--path-format=absolute", arg]).current_dir(root).output()?;
        Ok(PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
    };
    let (dir, common) = (ask("--git-dir")?, ask("--git-common-dir")?);
    anyhow::ensure!(dir == common, "{} is a git worktree: run agentops route in the main checkout, where both agents share one handed-off list", root.display());
    Ok(())
}

/// One router per checkout: `.context/agentops-route.lock` holds the
/// running router's pid; a lock whose process is gone is taken over.
pub(crate) struct RouteLock(PathBuf);

impl RouteLock {
    pub(crate) fn take(root: &Path) -> Result<RouteLock> {
        let path = root.join(".context/agentops-route.lock");
        std::fs::create_dir_all(root.join(".context"))?;
        for _ in 0..2 {
            match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
                Ok(mut f) => {
                    write!(f, "{}", std::process::id())?;
                    return Ok(RouteLock(path));
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let pid = std::fs::read_to_string(&path).unwrap_or_default();
                    let alive = pid.trim().parse().is_ok_and(pid_alive);
                    anyhow::ensure!(!alive, "another agentops route (pid {}) is running in this checkout", pid.trim());
                    std::fs::remove_file(&path)?;
                }
                Err(e) => return Err(e.into()),
            }
        }
        anyhow::bail!("couldn't take {}", path.display())
    }
}

/// Whether process `pid` exists (`kill -0`); also how `route --plan`
/// tells its own dead run's phase from one started elsewhere.
pub(crate) fn pid_alive(pid: u32) -> bool {
    std::process::Command::new("kill").args(["-0", &pid.to_string()]).stderr(std::process::Stdio::null()).status().is_ok_and(|s| s.success())
}

impl Drop for RouteLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// The reset setting: this run's flag, then the repo's
/// `.agentops/router.toml`, then the user's `~/.config/agentops/router.toml`
/// (`on_reset = "switch-back" | "ask" | "notify"`), else notify.
pub(crate) fn resolve_on_reset(flag: Option<&str>, repo: Option<&str>, global: Option<&str>) -> Result<OnReset> {
    match setting("on_reset", flag, repo, global)? {
        None => Ok(OnReset::Notify),
        Some(v) => OnReset::parse(&v).with_context(|| format!("on_reset {v:?}: expected switch-back, ask or notify")),
    }
}

/// A router setting: this run's flag, then the repo's
/// `.agentops/router.toml`, then the user's `~/.config/agentops/router.toml`.
pub(crate) fn setting(key: &str, flag: Option<&str>, repo: Option<&str>, global: Option<&str>) -> Result<Option<String>> {
    let from_toml = |text: Option<&str>, place: &str| -> Result<Option<String>> {
        let Some(text) = text else { return Ok(None) };
        let table: toml::Table = text.parse().with_context(|| format!("reading {place}"))?;
        Ok(table.get(key).and_then(|v| v.as_str()).map(String::from))
    };
    Ok(match flag {
        Some(f) => Some(f.to_string()),
        None => match from_toml(repo, ".agentops/router.toml")? {
            Some(v) => Some(v),
            None => from_toml(global, "~/.config/agentops/router.toml")?,
        },
    })
}

/// The repo's and the user's `router.toml`, as text, when they exist.
pub(crate) fn router_tomls(root: &Path) -> (Option<String>, Option<String>) {
    (std::fs::read_to_string(root.join(".agentops/router.toml")).ok(), dirs::config_dir().and_then(|d| std::fs::read_to_string(d.join("agentops/router.toml")).ok()))
}

/// `90s`, `15m`, `2h`, or bare seconds.
pub(crate) fn parse_duration(s: &str) -> Result<Duration> {
    let (n, unit) = s.trim().split_at(s.trim().find(|c: char| !c.is_ascii_digit()).unwrap_or(s.trim().len()));
    let n: u64 = n.parse().with_context(|| format!("duration {s:?}"))?;
    Ok(Duration::from_secs(match unit {
        "" | "s" => n,
        "m" => n * 60,
        "h" => n * 3600,
        other => anyhow::bail!("duration {s:?}: unknown unit {other:?}"),
    }))
}

struct RealHandoffs {
    path: PathBuf,
}

impl Handoffs for RealHandoffs {
    fn hand_off(&mut self, from_session: &str, from: Agent, to: Agent, trigger: agentops_graph::HandoffTrigger, reason: &str) -> Result<agentops_mcp::handoff::HandedOff> {
        handoff_cmd::hand_off_here(&self.path, from_session, from.as_str(), to.as_str(), Some(reason), trigger)
    }
    fn open_handoff_of(&mut self, session: &str) -> Result<Option<OpenHandoff>> {
        handoff_cmd::open_handoff_of(&self.path, HANDOFF_TIMEOUT, session)
    }
    fn lost_reply(&self, e: &anyhow::Error) -> bool {
        handoff_cmd::lost_reply(e, crate::remote_marker::read_remote_marker(&self.path).is_some())
    }
    fn keep(&mut self, receipt: &agentops_mcp::handoff::Receipt) -> std::result::Result<(), String> {
        handoff_cmd::keep_handoff(&self.path, receipt, HANDOFF_TIMEOUT).map(|_| ())
    }
    fn receive(&mut self, receipt_id: i64, to_session: &str, agent: Agent, content_hash: &str) -> Result<Received> {
        handoff_cmd::receive_receipt(&self.path, HANDOFF_TIMEOUT, receipt_id, to_session, agent.as_str(), content_hash)
    }
    fn drop_pending(&mut self) {
        let _ = std::fs::remove_file(handoff_cmd::pending_path(&self.path));
    }
    fn cancel(&mut self, receipt_id: i64) -> Result<()> {
        handoff_cmd::cancel_receipt(&self.path, HANDOFF_TIMEOUT, receipt_id).map(|_| ())
    }
}

/// The first Ctrl-C sets the flag: the running turn stops, and an
/// unbound receipt is cancelled. A second one exits at once. Under the TUI
/// (`ui` set) a terminal's Ctrl-C is a key, so this only sees a signal
/// sent from outside; the notice goes to the live pane, and the terminal
/// is restored before exiting.
fn on_ctrl_c(set: Arc<AtomicBool>, ui: Option<std::sync::mpsc::Sender<String>>) {
    std::thread::spawn(move || {
        let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
        rt.block_on(async {
            while tokio::signal::ctrl_c().await.is_ok() {
                if set.swap(true, Ordering::SeqCst) {
                    if ui.is_some() {
                        super::tui::restore_terminal();
                    }
                    std::process::exit(130);
                }
                match &ui {
                    Some(live) => drop(live.send("stopping (Ctrl-C again to quit now)".into())),
                    None => eprintln!("agentops route: stopping (Ctrl-C again to quit now)"),
                }
            }
        });
    });
}

struct SystemClock {
    interrupted: Arc<AtomicBool>,
}

impl Clock for SystemClock {
    fn now(&self) -> i64 {
        crate::recall_eval::unix_secs() as i64
    }
    /// Returns early on Ctrl-C; the next turn then reports it.
    fn sleep_until(&mut self, t: i64) {
        while self.now() < t && !self.interrupted.load(Ordering::SeqCst) {
            std::thread::sleep(Duration::from_secs(1));
        }
    }
}

/// The headless line for a phase status change; `None` for every other
/// event, and for the plan as a run first reads it. The TUI logs it too.
pub(crate) fn phase_line(event: &RouteEvent) -> Option<String> {
    match event {
        RouteEvent::PhaseStatus { phase_id, title, from: Some(from), to } => Some(format!("phase {phase_id} ({title}): {} -> {}", from.as_db_str(), to.as_db_str())),
        _ => None,
    }
}

struct Terminal;

impl Notifier for Terminal {
    fn notify(&mut self, line: &str) {
        eprintln!("agentops route: {line}");
    }
    fn event(&mut self, event: &RouteEvent) {
        if let Some(line) = phase_line(event) {
            self.notify(&line);
        }
    }
    fn ask(&mut self, question: &str) -> bool {
        if !std::io::stdin().is_terminal() {
            self.notify(&format!("{question} (no terminal to ask; not switching)"));
            return false;
        }
        eprint!("agentops route: {question} [y/N] ");
        let mut answer = String::new();
        std::io::stdin().lock().read_line(&mut answer).is_ok() && answer.trim().eq_ignore_ascii_case("y")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Headless, a phase status change is one line, and nothing else a
    /// route sends is: a plain route's output stays as it was.
    #[test]
    fn headless_prints_one_line_per_phase_status_change_and_nothing_for_other_events() {
        use agentops_graph::PhaseStatus;
        let change = RouteEvent::PhaseStatus { phase_id: 5, title: "3.1 TUI plan pane".into(), from: Some(PhaseStatus::Pending), to: PhaseStatus::Running };
        assert_eq!(phase_line(&change).as_deref(), Some("phase 5 (3.1 TUI plan pane): pending -> running"));
        let read = RouteEvent::PhaseStatus { phase_id: 5, title: "t".into(), from: None, to: PhaseStatus::Pending };
        let others = [read, RouteEvent::AwaitingApproval { phase_id: 5, what: "a merge".into() }, RouteEvent::TurnStarted { agent: Agent::Codex, session: None, turn: 1, max: 2 }, RouteEvent::Benched { agent: Agent::Codex, until: None }];
        for e in others {
            assert_eq!(phase_line(&e), None, "{e:?}");
        }
    }

    /// Done-when "The approval wait outlives the screen": a run in review
    /// ends with a line naming the branch, the short head and the --merge
    /// command, printed after the TUI is torn down.
    #[test]
    fn an_in_review_run_ends_with_the_approval_wait() {
        let head = "0123456789abcdef0123456789abcdef01234567";
        let line = ended_line(1, &super::super::plan::Ended::InReview { phase_id: 7, head: head.into() });
        for want in ["phase 7 is in review", "plan/1/p7", "at 0123456789ab:", "`agentops route --plan 1 --merge 7`"] {
            assert!(line.contains(want), "missing {want:?} in {line}");
        }
        assert!(!line.contains(head), "the head is shown short: {line}");
        assert_eq!(ended_line(1, &super::super::plan::Ended::Failed { phase_id: 7, why: "max turns".into() }), "phase 7 failed: max turns");
    }

    /// Done-when "A TUI run leaves its status changes in the scrollback":
    /// the TUI notifier sends one phase_line note (the log `Ui::finish`
    /// prints) per real status change, none for the first read, and still
    /// passes every event on to the pane.
    #[test]
    fn the_tui_notifier_logs_each_real_status_change_for_the_scrollback() {
        use super::super::tui::{Msg, TuiNotifier, ASK_TIMEOUT};
        use agentops_graph::PhaseStatus;
        let (tx, rx) = std::sync::mpsc::channel();
        let mut n = TuiNotifier { tx, ask_timeout: ASK_TIMEOUT };
        let status = |from, to| RouteEvent::PhaseStatus { phase_id: 7, title: "3.1b".into(), from, to };
        let events = [status(None, PhaseStatus::Pending), status(Some(PhaseStatus::Pending), PhaseStatus::Running), RouteEvent::TurnStarted { agent: Agent::Codex, session: None, turn: 1, max: 2 }, status(Some(PhaseStatus::Running), PhaseStatus::InReview), RouteEvent::AwaitingApproval { phase_id: 7, what: "a merge".into() }];
        for e in &events {
            n.event(e);
        }
        let (mut notes, mut sent) = (Vec::new(), 0);
        for m in rx.try_iter() {
            match m {
                Msg::Note(l) => notes.push(l),
                Msg::Event(_) => sent += 1,
                _ => {}
            }
        }
        assert_eq!(notes, ["phase 7 (3.1b): pending -> running", "phase 7 (3.1b): running -> in_review"]);
        assert_eq!(sent, events.len(), "every event still reaches the pane");
    }

    #[test]
    fn the_reset_setting_comes_from_the_flag_then_the_repo_then_the_user() {
        let repo = Some(r#"on_reset = "switch-back""#);
        let global = Some(r#"on_reset = "ask""#);
        for (flag, repo, global, want) in [
            (Some("notify"), repo, global, OnReset::Notify),
            (None, repo, global, OnReset::SwitchBack),
            (None, None, global, OnReset::Ask),
            (None, Some("other = 1"), global, OnReset::Ask),
            (None, None, None, OnReset::Notify),
        ] {
            assert_eq!(resolve_on_reset(flag, repo, global).unwrap(), want, "{flag:?} {repo:?} {global:?}");
        }
        assert!(resolve_on_reset(Some("later"), None, None).is_err());
        assert!(resolve_on_reset(None, Some("on_reset = "), None).is_err());
    }

    #[test]
    fn the_consolidation_backend_is_a_router_setting_and_api_by_default() {
        let repo = Some("consolidate_backend = \"agent\"\ncodex_model = \"gpt-5.6-terra\"");
        assert_eq!(setting("consolidate_backend", None, None, None).unwrap(), None, "unset: the caller's default (api)");
        assert_eq!(setting("consolidate_backend", None, repo, Some("consolidate_backend = \"api\"")).unwrap().as_deref(), Some("agent"), "the repo's beats the user's");
        assert_eq!(setting("consolidate_backend", Some("api"), repo, None).unwrap().as_deref(), Some("api"), "the flag beats both");
        assert_eq!(setting("codex_model", None, repo, None).unwrap().as_deref(), Some("gpt-5.6-terra"));
    }

    #[test]
    fn durations_take_seconds_minutes_and_hours() {
        assert_eq!(parse_duration("15m").unwrap(), Duration::from_secs(900));
        assert_eq!(parse_duration("2h").unwrap(), Duration::from_secs(7200));
        assert_eq!(parse_duration("90").unwrap(), Duration::from_secs(90));
        assert!(parse_duration("3d").is_err());
    }

    fn git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git").args(args).current_dir(dir).env("GIT_AUTHOR_NAME", "t").env("GIT_AUTHOR_EMAIL", "t@t").env("GIT_COMMITTER_NAME", "t").env("GIT_COMMITTER_EMAIL", "t@t").output().unwrap();
        assert!(ok.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&ok.stderr));
    }

    #[test]
    fn a_worktree_is_refused_and_the_main_checkout_is_not() {
        let dir = tempfile::tempdir().unwrap();
        let main = dir.path().join("main");
        std::fs::create_dir(&main).unwrap();
        git(&main, &["init", "-q", "-b", "main"]);
        git(&main, &["commit", "-q", "--allow-empty", "-m", "x"]);
        git(&main, &["worktree", "add", "-q", "../wt"]);
        assert!(refuse_worktree(&main).is_ok());
        let err = refuse_worktree(&dir.path().join("wt")).unwrap_err().to_string();
        assert!(err.contains("is a git worktree"), "{err}");
    }

    #[test]
    fn a_second_router_in_a_checkout_is_refused_and_a_dead_ones_lock_is_taken_over() {
        let dir = tempfile::tempdir().unwrap();
        let first = RouteLock::take(dir.path()).unwrap();
        let err = RouteLock::take(dir.path()).err().unwrap().to_string();
        assert!(err.contains("another agentops route"), "{err}");
        drop(first);
        std::fs::write(dir.path().join(".context/agentops-route.lock"), "999999").unwrap();
        assert!(RouteLock::take(dir.path()).is_ok(), "a stale lock is taken over");
    }

    /// SPM2 2.3, done-when "One router per checkout": `route --plan` takes
    /// the same lock, so a second one while it is held is refused before
    /// it reads the plan or touches git.
    #[test]
    fn a_second_route_plan_while_the_lock_is_held_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        git(dir.path(), &["init", "-q", "-b", "main"]);
        git(dir.path(), &["commit", "-q", "--allow-empty", "-m", "x"]);
        let _held = RouteLock::take(dir.path()).unwrap();
        let options = |merge: Option<i64>| Options { path: dir.path().into(), task: String::new(), agent: "claude-code".into(), max_turns: 20, switch_threshold: "15m".into(), on_reset: None, handoff_at: None, permission_mode: "acceptEdits".into(), sandbox: "workspace-write".into(), codex_model: None, turn_timeout: "30m".into(), max_wait: "12h".into(), plan: Some(1), phase: None, base: None, merge };
        for merge in [None, Some(1)] {
            let err = run(options(merge)).unwrap_err().to_string();
            assert!(err.contains("another agentops route"), "{merge:?}: {err}");
        }
        assert!(!dir.path().join(".context/graph.db").exists(), "the plan store was never opened");
    }

    /// A panic in the router (the TUI's hook has restored the terminal by
    /// then) still releases the lock as it unwinds.
    #[test]
    fn a_panic_while_routing_releases_the_lock() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_path_buf();
        let result = std::panic::catch_unwind(move || {
            let _lock = RouteLock::take(&path).unwrap();
            panic!("router bug");
        });
        assert!(result.is_err());
        assert!(!dir.path().join(".context/agentops-route.lock").exists());
        assert!(RouteLock::take(dir.path()).is_ok());
    }
}
