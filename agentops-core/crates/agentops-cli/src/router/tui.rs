//! `agentops route`'s full-screen terminal UI (H5b2). The router runs on
//! the main thread as before and talks to the UI only through messages:
//! `TuiNotifier` is its `Notifier`, and the drivers' live stream feeds the
//! same thread. `App` is the UI's state, folded from those messages and
//! the keys, and `render` draws it, so both are tested without a terminal.
//!
//! Raw mode turns Ctrl-C into a key: the first one sets the same flag the
//! headless signal handler sets (the turn stops and an unbound receipt is
//! cancelled), the second restores the terminal and exits 130.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;

use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Layout};
use ratatui::text::Line;
use ratatui::widgets::{Block, Clear, Paragraph, Wrap};
use ratatui::Frame;

use agentops_graph::PhaseStatus;

use super::{clock_text, Agent, Notifier, Reading, RouteEvent};

/// How long a question waits before the router takes "no" (stay on the
/// current agent, as `notify` would): a reset can come hours after anyone
/// last looked.
pub(crate) const ASK_TIMEOUT: Duration = Duration::from_secs(10 * 60);

const LIVE_KEEP: usize = 500;

/// Set by the panic hook, so the UI thread stops drawing over the restored
/// terminal while the panic unwinds.
static STOP_DRAWING: AtomicBool = AtomicBool::new(false);

pub(crate) enum Msg {
    Event(RouteEvent),
    Note(String),
    Live(String),
    Ask(String, Sender<bool>),
    Finish,
}

/// What a key asks of the caller.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum KeyAction {
    None,
    /// First Ctrl-C: stop the turn.
    Interrupt,
    /// Second Ctrl-C: restore the terminal and exit 130.
    Quit,
}

#[derive(Default)]
pub(crate) struct App {
    pub(crate) task: String,
    pub(crate) agent: Option<Agent>,
    pub(crate) session: Option<String>,
    pub(crate) turn: u32,
    pub(crate) max: u32,
    pub(crate) usage: HashMap<Agent, Reading>,
    pub(crate) benched: HashMap<Agent, Option<i64>>,
    pub(crate) handoffs: Vec<String>,
    pub(crate) live: VecDeque<String>,
    /// Every notify line, printed again after the terminal is restored.
    pub(crate) log: Vec<String>,
    pub(crate) question: Option<(String, Sender<bool>)>,
    pub(crate) ctrl_c: u8,
    pub(crate) now: i64,
    /// `route --plan`'s phases, in plan order; empty for a plain route,
    /// which then has no plan pane.
    pub(crate) phases: Vec<PhaseRow>,
    /// What waits for the author's approval, by phase.
    pub(crate) awaiting: Vec<(i64, String)>,
    /// The phase this run moved to running: the only row a turn stamps. A
    /// phase running elsewhere is read with `from: None` and never is.
    pub(crate) worked: Option<i64>,
}

pub(crate) struct PhaseRow {
    pub(crate) id: i64,
    pub(crate) title: String,
    pub(crate) status: PhaseStatus,
    /// The agent and session that last worked it in this run.
    pub(crate) agent: Option<(Agent, Option<String>)>,
}

impl App {
    pub(crate) fn new(task: &str, now: i64) -> App {
        App { task: task.lines().next().unwrap_or_default().to_string(), now, ..Default::default() }
    }

    /// Folds one message; `false` once the run is over.
    pub(crate) fn apply(&mut self, msg: Msg) -> bool {
        match msg {
            Msg::Event(RouteEvent::TurnStarted { agent, session, turn, max }) => {
                if let Some(row) = self.phases.iter_mut().find(|r| Some(r.id) == self.worked) {
                    row.agent = Some((agent, session.clone()));
                }
                (self.agent, self.session, self.turn, self.max) = (Some(agent), session, turn, max);
            }
            Msg::Event(RouteEvent::PhaseStatus { phase_id, title, from, to }) => {
                if from.is_some() && to == PhaseStatus::Running {
                    self.worked = Some(phase_id);
                }
                match self.phases.iter_mut().find(|r| r.id == phase_id) {
                    Some(row) => (row.title, row.status) = (title, to),
                    None => self.phases.push(PhaseRow { id: phase_id, title, status: to, agent: None }),
                }
                if to != PhaseStatus::InReview {
                    self.awaiting.retain(|(id, _)| *id != phase_id);
                }
            }
            Msg::Event(RouteEvent::AwaitingApproval { phase_id, what }) => {
                self.awaiting.retain(|(id, _)| *id != phase_id);
                self.awaiting.push((phase_id, what));
            }
            Msg::Event(RouteEvent::Reading { agent, reading }) => {
                self.usage.insert(agent, reading);
            }
            Msg::Event(RouteEvent::Benched { agent, until: Some(until) }) => {
                self.benched.insert(agent, until);
            }
            Msg::Event(RouteEvent::Benched { agent, until: None }) => {
                self.benched.remove(&agent);
            }
            Msg::Event(RouteEvent::HandedOff { trigger, receipt_id, from, to, to_session }) => {
                let session = to_session.map(|s| short(&s)).unwrap_or_else(|| "(at its first turn)".into());
                self.handoffs.push(format!("{} {} #{receipt_id} {} → {} {session}", clock_text(self.now, self.now), trigger.as_db_str(), from.as_str(), to.as_str()));
            }
            Msg::Note(line) => self.log.push(line),
            Msg::Live(line) => {
                self.live.extend(line.lines().map(String::from));
                while self.live.len() > LIVE_KEEP {
                    self.live.pop_front();
                }
            }
            Msg::Ask(question, reply) => self.question = Some((question, reply)),
            Msg::Finish => return false,
        }
        true
    }

    pub(crate) fn key(&mut self, key: KeyEvent) -> KeyAction {
        if key.kind != KeyEventKind::Press {
            return KeyAction::None;
        }
        if key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL) {
            self.ctrl_c += 1;
            if self.ctrl_c > 1 {
                return KeyAction::Quit;
            }
            self.log.push("stopping (Ctrl-C again to quit now)".into());
            return KeyAction::Interrupt;
        }
        let answer = match key.code {
            KeyCode::Char('y') | KeyCode::Char('Y') => true,
            KeyCode::Char('n') | KeyCode::Char('N') | KeyCode::Enter => false,
            _ => return KeyAction::None,
        };
        if let Some((question, reply)) = self.question.take() {
            self.log.push(format!("{question} {}", if answer { "yes" } else { "no" }));
            let _ = reply.send(answer);
        }
        KeyAction::None
    }
}

fn short(session: &str) -> String {
    match session.char_indices().nth(8) {
        Some((i, _)) => format!("{}…", &session[..i]),
        None => session.to_string(),
    }
}

fn usage_line(agent: Agent, app: &App) -> String {
    let mut line = format!("{:<12}", agent.as_str());
    match app.usage.get(&agent) {
        Some(r) => {
            line += &r.utilization.map(|u| format!("{:>4.0}%  ", u * 100.0)).unwrap_or_else(|| "   ?%  ".into());
            line += &r.status;
            if let Some(t) = r.blocked_until {
                line += &format!("  resets {}", clock_text(t, app.now));
            }
        }
        None => line += "  no reading yet",
    }
    line
}

/// The last lines of `lines` that fit in `height` rows.
fn tail(lines: &[String], height: u16) -> Vec<Line<'_>> {
    let keep = height.saturating_sub(2) as usize;
    lines[lines.len().saturating_sub(keep)..].iter().map(|l| Line::raw(l.as_str())).collect()
}

/// The plan pane's lines: what waits for the author first, so a long plan
/// can't push it off the pane, then one row per phase.
fn plan_lines(app: &App) -> Vec<String> {
    let mut lines: Vec<String> = app.awaiting.iter().map(|(id, what)| format!("awaiting the author: phase {id}: {what}")).collect();
    for row in &app.phases {
        let mut line = format!("{:>4}  {:<10} {}", format!("p{}", row.id), row.status.as_db_str(), row.title);
        if let Some((agent, session)) = &row.agent {
            line += &format!("   {} · {}", agent.as_str(), session.as_deref().map(short).unwrap_or_else(|| "new session".into()));
        }
        lines.push(line);
    }
    lines
}

pub(crate) fn render(app: &App, frame: &mut Frame) {
    let plan = plan_lines(app);
    let plan_height = if plan.is_empty() { 0 } else { (plan.len() as u16 + 2).min(12) };
    let [header, plan_area, middle, live, log, footer] = Layout::vertical([Constraint::Length(1), Constraint::Length(plan_height), Constraint::Length(5), Constraint::Min(5), Constraint::Length(8), Constraint::Length(1)]).areas(frame.area());
    if !plan.is_empty() {
        let plan: Vec<Line> = plan.iter().map(|l| Line::raw(l.as_str())).collect();
        frame.render_widget(Paragraph::new(plan).block(Block::bordered().title(" plan ")), plan_area);
    }
    let agent = app.agent.map(|a| a.as_str()).unwrap_or("starting");
    let session = app.session.as_deref().map(short).unwrap_or_else(|| "new session".into());
    frame.render_widget(Paragraph::new(format!("task: {}   {agent} · {session}   turn {}/{}", app.task, app.turn, app.max)), header);

    let [usage, handoffs] = Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)]).areas(middle);
    let usage_lines: Vec<Line> = [Agent::ClaudeCode, Agent::Codex].into_iter().map(|a| Line::raw(usage_line(a, app))).collect();
    frame.render_widget(Paragraph::new(usage_lines).block(Block::bordered().title(" usage ")), usage);
    let mut right: Vec<String> = app.handoffs.clone();
    let mut benched: Vec<_> = app.benched.iter().collect();
    benched.sort_by_key(|(a, _)| a.as_str());
    for (agent, until) in benched {
        right.push(match until {
            Some(t) => format!("benched: {} until {}", agent.as_str(), clock_text(*t, app.now)),
            None => format!("benched: {} (no reset time)", agent.as_str()),
        });
    }
    frame.render_widget(Paragraph::new(tail(&right, handoffs.height)).block(Block::bordered().title(" handoffs ")), handoffs);

    let live_lines: Vec<String> = app.live.iter().cloned().collect();
    frame.render_widget(Paragraph::new(tail(&live_lines, live.height)).block(Block::bordered().title(" live ")), live);
    frame.render_widget(Paragraph::new(tail(&app.log, log.height)).block(Block::bordered().title(" log ")), log);
    frame.render_widget(Paragraph::new("Ctrl-C stop turn · Ctrl-C again quit"), footer);

    if let Some((question, _)) = &app.question {
        let [_, band, _] = Layout::vertical([Constraint::Fill(1), Constraint::Length(4), Constraint::Fill(1)]).areas(frame.area());
        frame.render_widget(Clear, band);
        frame.render_widget(Paragraph::new(format!("{question}\n[y] yes   [n] no")).wrap(Wrap { trim: true }).block(Block::bordered().title(" question ")), band);
    }
}

/// The router's `Notifier` while the UI runs.
pub(crate) struct TuiNotifier {
    pub(crate) tx: Sender<Msg>,
    pub(crate) ask_timeout: Duration,
}

impl Notifier for TuiNotifier {
    fn notify(&mut self, line: &str) {
        let _ = self.tx.send(Msg::Note(line.to_string()));
    }
    /// A phase status change is also a log line, as headless prints it, so
    /// it is printed again once the screen is gone.
    fn event(&mut self, event: &RouteEvent) {
        if let Some(line) = super::cmd::phase_line(event) {
            let _ = self.tx.send(Msg::Note(line));
        }
        let _ = self.tx.send(Msg::Event(event.clone()));
    }
    fn ask(&mut self, question: &str) -> bool {
        let (reply, answer) = mpsc::channel();
        if self.tx.send(Msg::Ask(question.to_string(), reply)).is_err() {
            return false;
        }
        match answer.recv_timeout(self.ask_timeout) {
            Ok(yes) => yes,
            Err(_) => {
                self.notify(&format!("no answer in {} min; staying", self.ask_timeout.as_secs() / 60));
                false
            }
        }
    }
}

/// TUI when the router has a terminal on every side; else today's lines.
pub(crate) fn wanted(stdin: bool, stdout: bool, stderr: bool) -> bool {
    stdin && stdout && stderr
}

/// Leaves raw mode and the alternate screen; safe to call twice.
pub(crate) fn restore_terminal() {
    STOP_DRAWING.store(true, Ordering::SeqCst);
    ratatui::restore();
}

/// A running UI: its thread owns the terminal until `finish`.
pub(crate) struct Ui {
    tx: Sender<Msg>,
    live: Sender<String>,
    thread: std::thread::JoinHandle<Vec<String>>,
}

impl Ui {
    /// Takes the terminal. `seed` is the usage known before the first turn
    /// (Codex's, from its newest rollout).
    pub(crate) fn start(task: &str, seed: Vec<(Agent, Reading)>, interrupted: Arc<AtomicBool>) -> Ui {
        let (tx, rx) = mpsc::channel::<Msg>();
        let (live, live_rx) = mpsc::channel::<String>();
        let mut terminal = ratatui::init();
        // ratatui's hook restores the terminal; stop drawing first.
        let restore_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            STOP_DRAWING.store(true, Ordering::SeqCst);
            restore_hook(info);
        }));
        let mut app = App::new(task, now());
        for (agent, reading) in seed {
            app.usage.insert(agent, reading);
        }
        let thread = std::thread::spawn(move || {
            run(&mut app, &mut terminal, &rx, &live_rx, &interrupted);
            app.log
        });
        Ui { tx, live, thread }
    }

    pub(crate) fn notifier(&self) -> TuiNotifier {
        TuiNotifier { tx: self.tx.clone(), ask_timeout: ASK_TIMEOUT }
    }

    pub(crate) fn live(&self) -> Sender<String> {
        self.live.clone()
    }

    /// Gives the terminal back and returns the log, for printing.
    pub(crate) fn finish(self) -> Vec<String> {
        let _ = self.tx.send(Msg::Finish);
        let log = self.thread.join().unwrap_or_default();
        restore_terminal();
        log
    }
}

fn now() -> i64 {
    crate::recall_eval::unix_secs() as i64
}

fn run(app: &mut App, terminal: &mut ratatui::DefaultTerminal, rx: &Receiver<Msg>, live: &Receiver<String>, interrupted: &AtomicBool) {
    loop {
        app.now = now();
        for line in live.try_iter() {
            app.apply(Msg::Live(line));
        }
        loop {
            match rx.try_recv() {
                Ok(msg) => {
                    if !app.apply(msg) {
                        return;
                    }
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }
        if STOP_DRAWING.load(Ordering::SeqCst) {
            return;
        }
        let _ = terminal.draw(|f| render(app, f));
        // Wakes for a key, else redraws at least once a second (the reset
        // countdown during a long wait).
        if event::poll(Duration::from_millis(100)).unwrap_or(false) {
            if let Ok(Event::Key(key)) = event::read() {
                match app.key(key) {
                    KeyAction::None => {}
                    KeyAction::Interrupt => interrupted.store(true, Ordering::SeqCst),
                    KeyAction::Quit => {
                        restore_terminal();
                        for line in &app.log {
                            eprintln!("agentops route: {line}");
                        }
                        std::process::exit(130);
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentops_graph::HandoffTrigger;
    use ratatui::backend::TestBackend;
    use ratatui::Terminal;

    fn press(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    fn screen(app: &App, w: u16, h: u16) -> String {
        let mut t = Terminal::new(TestBackend::new(w, h)).unwrap();
        t.draw(|f| render(app, f)).unwrap();
        let buf = t.backend().buffer();
        (0..h).map(|y| (0..w).map(|x| buf[(x, y)].symbol()).collect::<String>()).collect::<Vec<_>>().join("\n")
    }

    fn reading(u: f64, status: &str, blocked_until: Option<i64>) -> Reading {
        Reading { utilization: Some(u), status: status.into(), blocked_until }
    }

    #[test]
    fn events_fill_the_header_usage_handoffs_and_benched_agent() {
        let now = 1_000_000;
        let mut app = App::new("build the ledger\nsecond line", now);
        app.apply(Msg::Event(RouteEvent::TurnStarted { agent: Agent::Codex, session: Some("01a23cef-xyz".into()), turn: 4, max: 30 }));
        app.apply(Msg::Event(RouteEvent::Reading { agent: Agent::ClaudeCode, reading: reading(1.0, "rejected", Some(now + 3600)) }));
        app.apply(Msg::Event(RouteEvent::Reading { agent: Agent::Codex, reading: reading(0.31, "allowed", None) }));
        app.apply(Msg::Event(RouteEvent::Benched { agent: Agent::ClaudeCode, until: Some(Some(now + 3600)) }));
        app.apply(Msg::Event(RouteEvent::HandedOff { trigger: HandoffTrigger::Quota, receipt_id: 812, from: Agent::ClaudeCode, to: Agent::Codex, to_session: None }));
        app.apply(Msg::Live("→ cargo test".into()));
        app.apply(Msg::Note("turn 3: claude-code session s1 (rejected 100%)".into()));
        let s = screen(&app, 140, 30);
        for want in ["task: build the ledger", "codex · 01a23cef…", "turn 4/30", "claude-code  100%  rejected  resets", "codex         31%  allowed", "quota #812 claude-code → codex (at its first turn)", "benched: claude-code until", "→ cargo test", "turn 3: claude-code session s1"] {
            assert!(s.contains(want), "missing {want:?} in\n{s}");
        }
        assert!(!s.contains("second line"), "the header shows the task's first line");

        app.apply(Msg::Event(RouteEvent::Benched { agent: Agent::ClaudeCode, until: None }));
        assert!(!screen(&app, 140, 30).contains("benched:"), "usable again");
    }

    /// Done-when "The pane shows status, agent, session and the approval
    /// wait".
    #[test]
    fn the_plan_pane_shows_each_phase_status_its_agent_and_session_and_the_approval_wait() {
        let mut app = App::new("plan 1", 0);
        let status = |id: i64, title: &str, from, to| Msg::Event(RouteEvent::PhaseStatus { phase_id: id, title: title.into(), from, to });
        assert!(!screen(&app, 140, 30).contains("┌ plan "), "a plain route has no plan pane");
        app.apply(status(4, "2.3 route --plan", None, PhaseStatus::Done));
        app.apply(status(5, "3.1 TUI plan pane", None, PhaseStatus::Pending));
        app.apply(status(6, "3.2 live proof", None, PhaseStatus::Pending));
        app.apply(status(5, "3.1 TUI plan pane", Some(PhaseStatus::Pending), PhaseStatus::Running));
        app.apply(Msg::Event(RouteEvent::TurnStarted { agent: Agent::ClaudeCode, session: Some("7f3e9a21-0000".into()), turn: 1, max: 30 }));
        let s = screen(&app, 140, 30);
        for want in ["┌ plan ", "p4  done       2.3 route --plan", "p5  running    3.1 TUI plan pane   claude-code · 7f3e9a21…", "p6  pending    3.2 live proof"] {
            assert!(s.contains(want), "missing {want:?} in\n{s}");
        }
        assert!(s.lines().filter(|l| l.contains("3.2 live proof")).all(|l| !l.contains("claude-code")), "only the worked phase names an agent:\n{s}");

        // A quota handoff: the phase row follows the new agent and session.
        app.apply(Msg::Event(RouteEvent::TurnStarted { agent: Agent::Codex, session: None, turn: 2, max: 30 }));
        assert!(screen(&app, 140, 30).contains("3.1 TUI plan pane   codex · new session"));
        app.apply(Msg::Event(RouteEvent::TurnStarted { agent: Agent::Codex, session: Some("01a23cef-xyz".into()), turn: 3, max: 30 }));

        app.apply(status(5, "3.1 TUI plan pane", Some(PhaseStatus::Running), PhaseStatus::InReview));
        app.apply(Msg::Event(RouteEvent::AwaitingApproval { phase_id: 5, what: "the merge of plan/1/p5 at 0123456789ab".into() }));
        let s = screen(&app, 140, 30);
        for want in ["awaiting the author: phase 5: the merge of plan/1/p5 at 0123456789ab", "p5  in_review  3.1 TUI plan pane   codex · 01a23cef…"] {
            assert!(s.contains(want), "missing {want:?} in\n{s}");
        }
        let lines: Vec<&str> = s.lines().collect();
        let row = |needle: &str| lines.iter().position(|l| l.contains(needle)).unwrap();
        assert!(row("awaiting the author") < row("p4  done"), "the wait comes first:\n{s}");

        // A send-back: running again, so nothing waits any more.
        app.apply(status(5, "3.1 TUI plan pane", Some(PhaseStatus::InReview), PhaseStatus::Running));
        assert!(!screen(&app, 140, 30).contains("awaiting the author"));
    }

    /// Done-when "Only this run's phase shows an agent and session": two
    /// phases are running as the run reads the plan (started elsewhere),
    /// and this run starts a third. A turn stamps only the third, which
    /// keeps its agent once it leaves running.
    #[test]
    fn only_the_phase_this_run_started_shows_the_agent_and_session() {
        let mut app = App::new("plan 1", 0);
        let status = |id: i64, from, to| Msg::Event(RouteEvent::PhaseStatus { phase_id: id, title: format!("phase {id}"), from, to });
        app.apply(status(1, None, PhaseStatus::Running));
        app.apply(status(2, None, PhaseStatus::Running));
        app.apply(status(3, None, PhaseStatus::Pending));
        app.apply(status(3, Some(PhaseStatus::Pending), PhaseStatus::Running));
        app.apply(Msg::Event(RouteEvent::TurnStarted { agent: Agent::ClaudeCode, session: Some("7f3e9a21-0000".into()), turn: 1, max: 30 }));
        let s = screen(&app, 140, 30);
        let row = |s: &str, id: i64| s.lines().find(|l| l.contains(&format!("p{id}  "))).unwrap_or_default().to_string();
        assert!(row(&s, 3).contains("phase 3   claude-code · 7f3e9a21…"), "this run's phase:\n{s}");
        for id in [1, 2] {
            assert!(row(&s, id).contains("running") && !row(&s, id).contains("claude-code"), "phase {id}, running elsewhere, names no agent:\n{s}");
        }

        app.apply(status(3, Some(PhaseStatus::Running), PhaseStatus::InReview));
        let s = screen(&app, 140, 30);
        assert!(row(&s, 3).contains("in_review") && row(&s, 3).contains("claude-code · 7f3e9a21…"), "it keeps its last agent:\n{s}");
    }

    #[test]
    fn the_live_pane_keeps_only_the_newest_lines() {
        let mut app = App::new("t", 0);
        for n in 0..(LIVE_KEEP + 10) {
            app.apply(Msg::Live(format!("line {n}")));
        }
        assert_eq!(app.live.len(), LIVE_KEEP);
        assert_eq!(app.live.front().map(String::as_str), Some("line 10"));
        let s = screen(&app, 80, 24);
        assert!(s.contains(&format!("line {}", LIVE_KEEP + 9)), "the newest line is on screen:\n{s}");
    }

    #[test]
    fn a_question_shows_as_a_modal_and_y_or_n_answers_it() {
        let mut app = App::new("t", 0);
        let (reply, answer) = mpsc::channel();
        app.apply(Msg::Ask("claude-code is usable again; switch back to it?".into(), reply));
        assert!(screen(&app, 80, 24).contains("[y] yes"));
        assert_eq!(app.key(press(KeyCode::Char('x'), KeyModifiers::NONE)), KeyAction::None);
        assert!(app.question.is_some(), "another key doesn't answer");
        app.key(press(KeyCode::Char('y'), KeyModifiers::NONE));
        assert_eq!(answer.try_recv(), Ok(true));
        assert!(app.question.is_none() && !screen(&app, 80, 24).contains("[y] yes"));
    }

    #[test]
    fn the_first_ctrl_c_stops_the_turn_and_the_second_quits() {
        let mut app = App::new("t", 0);
        let ctrl_c = press(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(app.key(ctrl_c), KeyAction::Interrupt);
        assert!(app.log.iter().any(|l| l.contains("Ctrl-C again")));
        assert_eq!(app.key(ctrl_c), KeyAction::Quit);
        assert_eq!(app.key(press(KeyCode::Char('c'), KeyModifiers::NONE)), KeyAction::None, "a plain c is nothing");
    }

    #[test]
    fn an_unanswered_question_times_out_as_no() {
        let (tx, rx) = mpsc::channel();
        let mut n = TuiNotifier { tx, ask_timeout: Duration::from_millis(50) };
        assert!(!n.ask("switch back?"));
        let msgs: Vec<Msg> = rx.try_iter().collect();
        assert!(matches!(msgs.first(), Some(Msg::Ask(..))));
        assert!(msgs.iter().any(|m| matches!(m, Msg::Note(l) if l.contains("no answer"))));
    }

    #[test]
    fn the_tui_runs_only_with_a_terminal_on_every_side() {
        assert!(wanted(true, true, true));
        for (i, o, e) in [(false, true, true), (true, false, true), (true, true, false)] {
            assert!(!wanted(i, o, e), "{i} {o} {e}: plain lines");
        }
    }

    #[test]
    fn a_narrow_short_terminal_still_renders() {
        let mut app = App::new("a long task name that will not fit in twenty columns", 0);
        app.apply(Msg::Note("x".into()));
        let _ = screen(&app, 20, 6);
        for id in 0..20 {
            app.apply(Msg::Event(RouteEvent::PhaseStatus { phase_id: id, title: "a phase with a long title".into(), from: None, to: PhaseStatus::Pending }));
        }
        app.apply(Msg::Event(RouteEvent::AwaitingApproval { phase_id: 3, what: "a merge".into() }));
        let _ = screen(&app, 20, 6);
    }
}
