//! `agentops route` (H5a): runs a task headless on Claude Code or Codex,
//! one turn per process, and hands it to the other agent through H4's
//! receipt when one hits its usage limit. The decision logic lives here,
//! behind traits for the agents, the handoff calls, the clock and the
//! terminal, so the harness tests below drive it with fakes; `drivers`
//! runs the real agents and `cmd` wires the command.
//!
//! The router is the one writer: an agent only runs while the router has
//! a turn of it in flight, and a turn's process has exited before the
//! router asks for a handoff, so the outgoing agent is stopped before the
//! receiver starts whatever its hooks do.

pub(crate) mod cmd;
pub(crate) mod drivers;
pub(crate) mod judge;
pub(crate) mod plan;
pub(crate) mod rollout;
pub(crate) mod tui;

use std::collections::HashMap;

use agentops_graph::HandoffTrigger;
use anyhow::Result;

use crate::handoff_cmd::{OpenHandoff, Received};

/// A turn the user stopped with Ctrl-C.
#[derive(Debug)]
pub(crate) struct Interrupted;

impl std::fmt::Display for Interrupted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("interrupted")
    }
}

impl std::error::Error for Interrupted {}

/// The prompt every turn after the first gets.
pub(crate) const CONTINUE: &str = "Continue the task. When it is finished, reply with a line that says only DONE.";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Agent {
    ClaudeCode,
    Codex,
}

impl Agent {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Agent::ClaudeCode => agentops_mcp::hooks::CLAUDE_CODE_AGENT,
            Agent::Codex => agentops_mcp::hooks::CODEX_AGENT,
        }
    }

    pub(crate) fn parse(s: &str) -> Option<Agent> {
        match s {
            "claude-code" => Some(Agent::ClaudeCode),
            "codex" => Some(Agent::Codex),
            _ => None,
        }
    }

    pub(crate) fn other(self) -> Agent {
        match self {
            Agent::ClaudeCode => Agent::Codex,
            Agent::Codex => Agent::ClaudeCode,
        }
    }
}

/// Which session a turn runs in: a new one (with its id chosen upfront,
/// as Claude Code allows, or assigned by the agent, as Codex does) or an
/// existing one resumed.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Session {
    New(Option<String>),
    Resume(String),
}

/// An agent's usage after a turn. `blocked_until` is the latest reset
/// among the windows that refused it (Unix seconds).
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Reading {
    pub(crate) utilization: Option<f64>,
    pub(crate) status: String,
    pub(crate) blocked_until: Option<i64>,
}

/// A turn that ended on an error: the agent's error kind (`rate_limit`,
/// `billing_error`, `overloaded`, …) when it names one, the HTTP status,
/// and the message.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Failure {
    pub(crate) kind: Option<String>,
    pub(crate) http_status: Option<u16>,
    pub(crate) message: String,
}

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct TurnOutcome {
    pub(crate) session_id: String,
    pub(crate) last_message: String,
    pub(crate) done: bool,
    pub(crate) reading: Option<Reading>,
    pub(crate) failure: Option<Failure>,
    /// Things the driver noticed, for the terminal.
    pub(crate) notices: Vec<String>,
    /// The reply to a `--json-schema` request (Claude Code's
    /// `structured_output`), as JSON text.
    pub(crate) structured: Option<String>,
    /// Uncached input, output and prompt-cache tokens, when the agent
    /// reports them.
    pub(crate) tokens: Option<(u64, u64, u64)>,
    /// The model that answered, when the agent says.
    pub(crate) model: Option<String>,
}

/// Whether the last assistant message says the task is finished: a line
/// that is exactly `DONE`.
pub(crate) fn says_done(last_message: &str) -> bool {
    last_message.lines().any(|l| l.trim() == "DONE")
}

/// Why a turn stopped the task. Only `Quota` and `Billing` hand off.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum FailureClass {
    Quota { blocked_until: Option<i64> },
    Billing { blocked_until: Option<i64> },
    Outage,
    Other,
}

/// A usage limit is the agent saying so (`status: rejected`), never a
/// bare 429, which can be a short rate limit; `overageStatus` plays no
/// part (it reads `rejected` on a mere warning).
pub(crate) fn classify(outcome: &TurnOutcome) -> Option<FailureClass> {
    let reading = outcome.reading.as_ref();
    if reading.is_some_and(|r| r.status == "rejected") {
        return Some(FailureClass::Quota { blocked_until: reading.and_then(|r| r.blocked_until) });
    }
    let failure = outcome.failure.as_ref()?;
    let lower = failure.message.to_lowercase();
    Some(if failure.kind.as_deref() == Some("billing_error") || ["billing", "credit balance", "payment"].iter().any(|w| lower.contains(w)) {
        FailureClass::Billing { blocked_until: reading.and_then(|r| r.blocked_until) }
    } else if failure.kind.as_deref() == Some("overloaded") || failure.http_status.is_some_and(|s| s == 429 || s >= 500) || ["network", "timed out", "connection", "stream disconnected"].iter().any(|w| lower.contains(w)) {
        FailureClass::Outage
    } else {
        FailureClass::Other
    })
}

/// How one turn runs, beyond the agent's usual settings. The router's
/// turns use the default; a one-off judgment (consolidation) runs in an
/// empty directory with its own flags and AgentOps's hooks off.
#[derive(Debug, Clone, Default)]
pub(crate) struct TurnProfile {
    /// Where the agent runs; else the repo root.
    pub(crate) cwd: Option<std::path::PathBuf>,
    /// Added before the prompt (and before Codex's `resume`).
    pub(crate) extra_args: Vec<String>,
    /// The turn runs with AgentOps's hooks off, so it isn't told they
    /// didn't record it.
    pub(crate) no_hooks: bool,
}

/// Runs one turn of an agent. `on_session` is called once the session id
/// is known (before the turn for a chosen id, at `thread.started` for
/// Codex); an `Err` from it stops the turn.
pub(crate) trait AgentDriver {
    fn run_turn(&mut self, agent: Agent, session: &Session, prompt: &str, profile: &TurnProfile, on_session: &mut dyn FnMut(&str) -> Result<()>) -> Result<TurnOutcome>;
}

/// The agents to try for a one-off turn, `preferred` first: an agent whose
/// last known reading refuses with a reset still ahead is left out.
pub(crate) fn pick_agents(preferred: Agent, known: &HashMap<Agent, Reading>, now: i64) -> Vec<Agent> {
    [preferred, preferred.other()].into_iter().filter(|a| !known.get(a).is_some_and(|r| r.status == "rejected" && r.blocked_until.is_some_and(|t| t > now))).collect()
}

/// Runs one turn on the first of `order` that isn't at its limit: a turn
/// that classifies as a quota or billing stop moves to the next agent; any
/// other failure ends it. `seen` gets every turn's outcome, the refused
/// ones included, so a caller remembers who is spent. `Err` when no agent
/// is left.
pub(crate) fn run_with_fallback(driver: &mut dyn AgentDriver, order: &[Agent], prompt: &str, profile: &dyn Fn(Agent) -> TurnProfile, seen: &mut dyn FnMut(Agent, &TurnOutcome)) -> Result<(Agent, TurnOutcome)> {
    anyhow::ensure!(!order.is_empty(), "no agent has quota: every one is at its limit until its reset");
    for &agent in order {
        let outcome = driver.run_turn(agent, &Session::New(None), prompt, &profile(agent), &mut |_| Ok(()))?;
        seen(agent, &outcome);
        match classify(&outcome) {
            Some(FailureClass::Quota { .. } | FailureClass::Billing { .. }) => continue,
            Some(class) => anyhow::bail!("{} stopped ({class:?}): {}", agent.as_str(), outcome.failure.map(|f| f.message).unwrap_or_default()),
            None => return Ok((agent, outcome)),
        }
    }
    anyhow::bail!("every agent is at its limit")
}

/// H4's handoff calls, as the router uses them.
pub(crate) trait Handoffs {
    /// Records the handoff; `Err` when no reply came back (a refusal or a
    /// lost reply alike).
    fn hand_off(&mut self, from_session: &str, from: Agent, to: Agent, trigger: HandoffTrigger, reason: &str) -> Result<agentops_mcp::handoff::HandedOff>;
    fn open_handoff_of(&mut self, session: &str) -> Result<Option<OpenHandoff>>;
    /// Whether `hand_off`'s error may hide a recorded handoff (a lost
    /// reply), rather than a refusal.
    fn lost_reply(&self, e: &anyhow::Error) -> bool;
    /// Keeps the receipt in this checkout (H4's `keep_handoff`, which
    /// cancels the handoff itself when it can't keep it).
    fn keep(&mut self, receipt: &agentops_mcp::handoff::Receipt) -> std::result::Result<(), String>;
    fn receive(&mut self, receipt_id: i64, to_session: &str, agent: Agent, content_hash: &str) -> Result<Received>;
    /// Removes the pending receipt once the router has bound it.
    fn drop_pending(&mut self);
    fn cancel(&mut self, receipt_id: i64) -> Result<()>;
}

pub(crate) trait Clock {
    fn now(&self) -> i64;
    fn sleep_until(&mut self, t: i64);
}

/// What happened, for a UI that shows state rather than lines. Every
/// router event is sent beside the `notify` line that already reports it,
/// so a notifier that ignores events loses nothing. The two plan events
/// (`route --plan` only) have no such line: the headless notifier prints,
/// and the TUI logs, a line for each phase status change itself.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum RouteEvent {
    TurnStarted { agent: Agent, session: Option<String>, turn: u32, max: u32 },
    Reading { agent: Agent, reading: Reading },
    /// `until`: `None` when the agent is usable again; `Some(None)` when
    /// benched with no known reset.
    Benched { agent: Agent, until: Option<Option<i64>> },
    HandedOff { trigger: HandoffTrigger, receipt_id: i64, from: Agent, to: Agent, to_session: Option<String> },
    /// A plan phase's status: `from` is `None` for the plan as the run
    /// first reads it, else the status the phase moved from.
    PhaseStatus { phase_id: i64, title: String, from: Option<agentops_graph::PhaseStatus>, to: agentops_graph::PhaseStatus },
    /// What waits for the author's approval on a phase, and how to give it.
    AwaitingApproval { phase_id: i64, what: String },
}

pub(crate) trait Notifier {
    fn notify(&mut self, line: &str);
    fn event(&mut self, _event: &RouteEvent) {}
    /// A yes/no question; `false` when there is no one to ask.
    fn ask(&mut self, question: &str) -> bool;
}

/// What to do when the agent the task started on is usable again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OnReset {
    SwitchBack,
    Ask,
    Notify,
}

impl OnReset {
    pub(crate) fn parse(s: &str) -> Option<OnReset> {
        match s {
            "switch-back" => Some(OnReset::SwitchBack),
            "ask" => Some(OnReset::Ask),
            "notify" => Some(OnReset::Notify),
            _ => None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct Settings {
    pub(crate) max_turns: u32,
    /// A reset this close (seconds) is waited out on the same agent.
    pub(crate) switch_threshold: i64,
    pub(crate) on_reset: OnReset,
    /// Rehearsal: hand off (as `manual`) once a reading reaches this.
    pub(crate) handoff_at: Option<f64>,
    /// The longest the router sleeps for a reset (seconds).
    pub(crate) max_wait: i64,
}

/// How a run ended; the command's exit code.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Exit {
    Done = 0,
    MaxTurns = 2,
    Stopped = 3,
    AllSpentNoReset = 4,
    /// Every agent is spent and the next reset is past `max_wait` (a free
    /// Codex plan resets monthly).
    ResetTooFar = 5,
}

pub(crate) struct Router<'a> {
    pub(crate) driver: &'a mut dyn AgentDriver,
    pub(crate) handoffs: &'a mut dyn Handoffs,
    pub(crate) clock: &'a mut dyn Clock,
    pub(crate) notifier: &'a mut dyn Notifier,
    pub(crate) settings: Settings,
    pub(crate) task: String,
}

/// A handoff the receiver has to bind at its session start (Codex: once
/// `thread.started` names the session).
struct PendingBind {
    receipt_id: i64,
    content_hash: String,
}

/// How a plan phase's worker starts (SPM2 2.3): its first prompt, and the
/// plan handoff's receipt its first session binds (Claude Code: on a
/// session id chosen before the turn; Codex: at `thread.started`).
pub(crate) struct Start {
    pub(crate) prompt: String,
    pub(crate) receipt: agentops_mcp::handoff::Receipt,
}

impl Router<'_> {
    pub(crate) fn run(&mut self, start: Agent) -> Exit {
        self.run_with(start, None, &mut |_| Ok(())).0
    }

    /// `run`, optionally from a plan handoff (`from`), calling `on_new`
    /// with every session's id in its `on_session`, after any bind and
    /// before the turn proceeds; an `Err` from it stops the turn. Also
    /// returns the last turn's final assistant message.
    pub(crate) fn run_with(&mut self, start: Agent, from: Option<Start>, on_new: &mut dyn FnMut(&str) -> Result<()>) -> (Exit, String) {
        let mut last = String::new();
        let exit = self.drive(start, from, on_new, &mut last);
        (exit, last)
    }

    fn drive(&mut self, start: Agent, from: Option<Start>, on_new: &mut dyn FnMut(&str) -> Result<()>, last: &mut String) -> Exit {
        let original = start;
        let mut active = start;
        let mut session = Session::New(None);
        let mut prompt = format!("{}\n\nWhen the task is finished, reply with a line that says only DONE.", self.task);
        let mut pending_bind: Option<PendingBind> = None;
        if let Some(from) = from {
            prompt = from.prompt;
            pending_bind = Some(PendingBind { receipt_id: from.receipt.receipt_id, content_hash: from.receipt.content_hash });
            if start == Agent::ClaudeCode {
                session = Session::New(Some(new_session_id()));
            }
        }
        // Agents waiting for a limit to reset; `None` means no known reset,
        // so the router never switches back to it on its own.
        let mut benched: HashMap<Agent, Option<i64>> = HashMap::new();
        let mut rehearsed = false;
        let mut retried_start = false;
        let mut turns = 0;
        loop {
            if turns >= self.settings.max_turns {
                self.notifier.notify(&format!("stopped after {turns} turns without DONE"));
                return Exit::MaxTurns;
            }
            // The original agent's reset has passed: apply the setting once.
            if active != original {
                if let Some(Some(reset)) = benched.get(&original).copied() {
                    if self.clock.now() >= reset {
                        benched.remove(&original);
                        self.notifier.event(&RouteEvent::Benched { agent: original, until: None });
                        let back = match self.settings.on_reset {
                            OnReset::SwitchBack => true,
                            OnReset::Ask => self.notifier.ask(&format!("{} is usable again; switch back to it?", original.as_str())),
                            OnReset::Notify => false,
                        };
                        if back {
                            match self.switch(&mut active, &mut session, &mut prompt, &mut pending_bind, original, HandoffTrigger::Manual, "the original agent's limit reset") {
                                Ok(()) => continue,
                                Err(exit) => return exit,
                            }
                        }
                        self.notifier.notify(&format!("{} is usable again; staying on {}", original.as_str(), active.as_str()));
                    }
                }
            }

            let current = match &session {
                Session::New(id) => id.clone(),
                Session::Resume(id) => Some(id.clone()),
            };
            self.notifier.event(&RouteEvent::TurnStarted { agent: active, session: current, turn: turns + 1, max: self.settings.max_turns });
            let bind = pending_bind.take();
            let mut bind_error: Option<String> = None;
            let mut bound = false;
            let mut refused = false;
            let outcome = {
                let handoffs = &mut *self.handoffs;
                let on_new = &mut *on_new;
                let mut on_session = |id: &str| -> Result<()> {
                    let Some(b) = &bind else { return on_new(id) };
                    for attempt in 0..2 {
                        match handoffs.receive(b.receipt_id, id, active, &b.content_hash) {
                            Ok(Received::Guide(_)) => {
                                handoffs.drop_pending();
                                bound = true;
                                return on_new(id);
                            }
                            Ok(Received::Refused(e)) => {
                                refused = true;
                                bind_error = Some(format!("receipt {} was refused: {e}", b.receipt_id));
                                anyhow::bail!("receipt refused");
                            }
                            Err(e) if attempt == 1 => {
                                bind_error = Some(format!("couldn't bind receipt {}: {e:#}", b.receipt_id));
                                anyhow::bail!("bind failed");
                            }
                            Err(_) => {}
                        }
                    }
                    on_new(id)
                };
                self.driver.run_turn(active, &session, &prompt, &TurnProfile::default(), &mut on_session)
            };
            turns += 1;
            let outcome = match outcome {
                Ok(o) => o,
                Err(e) => {
                    let interrupted = e.downcast_ref::<Interrupted>().is_some();
                    if let Some(b) = &bind {
                        if refused {
                            self.notifier.notify(&bind_error.unwrap_or_default());
                            return Exit::Stopped;
                        }
                        if !bound {
                            // The receiver never got a session: undo the handoff.
                            let _ = self.handoffs.cancel(b.receipt_id);
                            self.notifier.notify(&format!("{} didn't start ({}); cancelled receipt {}", active.as_str(), bind_error.unwrap_or_else(|| format!("{e:#}")), b.receipt_id));
                            return Exit::Stopped;
                        }
                    }
                    // Claude Code's receipt is bound before its first turn, so
                    // that turn gets one more try on the same session.
                    if let (Session::New(Some(id)), false) = (&session, interrupted) {
                        if !retried_start {
                            retried_start = true;
                            self.notifier.notify(&format!("{} didn't start ({e:#}); retrying once", active.as_str()));
                            continue;
                        }
                        self.notifier.notify(&format!("{} didn't start on session {id} ({e:#}); its receipt is bound to that session, so `claude --resume {id}` continues the task with this prompt:\n{prompt}", active.as_str()));
                        return Exit::Stopped;
                    }
                    let bound_note = match &session {
                        Session::New(Some(id)) => format!("; its receipt stays bound to session {id}"),
                        _ => String::new(),
                    };
                    self.notifier.notify(&format!("{} turn {}: {e:#}{bound_note}", active.as_str(), if interrupted { "stopped" } else { "failed" }));
                    return Exit::Stopped;
                }
            };
            if let Some(e) = bind_error {
                self.notifier.notify(&e);
                return Exit::Stopped;
            }
            session = Session::Resume(outcome.session_id.clone());
            if let Some(r) = &outcome.reading {
                self.notifier.event(&RouteEvent::Reading { agent: active, reading: r.clone() });
            }
            for n in &outcome.notices {
                self.notifier.notify(n);
            }
            let usage = match &outcome.reading {
                Some(r) => format!("{} {}", r.status, r.utilization.map(|u| format!("{:.0}%", u * 100.0)).unwrap_or_else(|| "(no utilization)".into())),
                None => "no usage reading".into(),
            };
            self.notifier.notify(&format!("turn {turns}: {} session {} ({usage})", active.as_str(), outcome.session_id));
            if let Some(r) = outcome.reading.as_ref().filter(|r| r.status == "allowed_warning") {
                self.notifier.notify(&format!("{} usage warning ({:.0}%)", active.as_str(), r.utilization.unwrap_or_default() * 100.0));
            }
            last.clone_from(&outcome.last_message);
            if outcome.done {
                self.notifier.notify(&format!("{} reports DONE", active.as_str()));
                return Exit::Done;
            }
            if let (Some(at), false) = (self.settings.handoff_at, rehearsed) {
                if outcome.reading.as_ref().and_then(|r| r.utilization).is_some_and(|u| u >= at) {
                    rehearsed = true;
                    let to = active.other();
                    match self.switch(&mut active, &mut session, &mut prompt, &mut pending_bind, to, HandoffTrigger::Manual, "rehearsal (--handoff-at)") {
                        Ok(()) => continue,
                        Err(exit) => return exit,
                    }
                }
            }
            let (trigger, blocked_until) = match classify(&outcome) {
                None => {
                    prompt = CONTINUE.to_string();
                    continue;
                }
                Some(FailureClass::Quota { blocked_until }) => (HandoffTrigger::Quota, blocked_until),
                Some(FailureClass::Billing { blocked_until }) => (HandoffTrigger::Billing, blocked_until),
                Some(class) => {
                    let failure = outcome.failure.map(|f| f.message).unwrap_or_default();
                    self.notifier.notify(&format!("{} stopped ({class:?}): {failure}", active.as_str()));
                    return Exit::Stopped;
                }
            };
            prompt = CONTINUE.to_string();
            // A reset this close is cheaper to wait out than a switch.
            if let Some(t) = blocked_until.filter(|t| t - self.clock.now() <= self.settings.switch_threshold) {
                self.notifier.notify(&format!("waiting until {} ({} resets)", clock_text(t, self.clock.now()), active.as_str()));
                self.clock.sleep_until(t);
                continue;
            }
            benched.insert(active, blocked_until);
            self.notifier.event(&RouteEvent::Benched { agent: active, until: Some(blocked_until) });
            let other = active.other();
            if benched.contains_key(&other) {
                // Every agent is spent: wait for the earliest known reset.
                let Some((agent, t)) = benched.iter().filter_map(|(a, t)| t.map(|t| (*a, t))).min_by_key(|(_, t)| *t) else {
                    self.notifier.notify("every agent is at its limit and none gave a reset time");
                    return Exit::AllSpentNoReset;
                };
                if t - self.clock.now() > self.settings.max_wait {
                    self.notifier.notify(&format!("every agent is at its limit; the next reset is {} ({}), past --max-wait", clock_text(t, self.clock.now()), agent.as_str()));
                    return Exit::ResetTooFar;
                }
                self.notifier.notify(&format!("every agent is at its limit; waiting until {} ({} resets)", clock_text(t, self.clock.now()), agent.as_str()));
                self.clock.sleep_until(t);
                benched.remove(&agent);
                self.notifier.event(&RouteEvent::Benched { agent, until: None });
                if agent == active {
                    continue;
                }
                match self.switch(&mut active, &mut session, &mut prompt, &mut pending_bind, agent, trigger, "the other agent's limit reset") {
                    Ok(()) => continue,
                    Err(exit) => return exit,
                }
            }
            match self.switch(&mut active, &mut session, &mut prompt, &mut pending_bind, other, trigger, "usage limit") {
                Ok(()) => {}
                Err(exit) => return exit,
            }
        }
    }

    /// Hands the task from the active agent to `to`: the outgoing turn has
    /// already exited. Keeps the receipt, binds it (Claude Code: now, on a
    /// fresh session id; Codex: at its first turn's `thread.started`) and
    /// makes `to` the active agent on a new session.
    #[allow(clippy::too_many_arguments)]
    fn switch(&mut self, active: &mut Agent, session: &mut Session, prompt: &mut String, pending_bind: &mut Option<PendingBind>, to: Agent, trigger: HandoffTrigger, reason: &str) -> std::result::Result<(), Exit> {
        let Session::Resume(from_session) = session.clone() else {
            self.notifier.notify("no session to hand off yet");
            return Err(Exit::Stopped);
        };
        let from = *active;
        let (receipt, guide) = match self.handoffs.hand_off(&from_session, from, to, trigger, reason) {
            Ok(done) => (done.receipt, Some(done.guide)),
            Err(e) => {
                // Only a lost reply may have been recorded; a refusal
                // ("already handed off") never is, and its older receipt
                // isn't this handoff's.
                let open = if self.handoffs.lost_reply(&e) { self.handoffs.open_handoff_of(&from_session).ok().flatten() } else { None };
                match crate::handoff_cmd::recover_lost_reply(open, &from_session, to.as_str()) {
                    Some(receipt) => (receipt, None),
                    None => {
                        self.notifier.notify(&format!("handoff from {} to {} returned no receipt: {e:#}", from.as_str(), to.as_str()));
                        return Err(Exit::Stopped);
                    }
                }
            }
        };
        if let Err(e) = self.handoffs.keep(&receipt) {
            self.notifier.notify(&e);
            return Err(Exit::Stopped);
        }
        let mut guide = guide;
        match to {
            Agent::ClaudeCode => {
                let id = new_session_id();
                let mut result = self.handoffs.receive(receipt.receipt_id, &id, to, &receipt.content_hash);
                if result.is_err() {
                    result = self.handoffs.receive(receipt.receipt_id, &id, to, &receipt.content_hash);
                }
                match result {
                    Ok(Received::Guide(g)) => {
                        self.handoffs.drop_pending();
                        guide.get_or_insert(g);
                    }
                    Ok(Received::Refused(e)) => {
                        self.notifier.notify(&format!("receipt {} was refused: {e}", receipt.receipt_id));
                        return Err(Exit::Stopped);
                    }
                    Err(e) => {
                        self.notifier.notify(&format!("couldn't bind receipt {}: {e:#}", receipt.receipt_id));
                        return Err(Exit::Stopped);
                    }
                }
                *session = Session::New(Some(id));
            }
            Agent::Codex => {
                *pending_bind = Some(PendingBind { receipt_id: receipt.receipt_id, content_hash: receipt.content_hash.clone() });
                *session = Session::New(None);
            }
        }
        self.notifier.notify(&format!("handed off from {} to {} (receipt {}, {})", from.as_str(), to.as_str(), receipt.receipt_id, trigger.as_db_str()));
        let to_session = match session {
            Session::New(id) => id.clone(),
            Session::Resume(id) => Some(id.clone()),
        };
        self.notifier.event(&RouteEvent::HandedOff { trigger, receipt_id: receipt.receipt_id, from, to, to_session });
        *prompt = format!("{}\n\nYou are taking over this task from {}: {}\n\nWhen it is finished, reply with a line that says only DONE.", guide.unwrap_or_default(), from.as_str(), self.task);
        *active = to;
        Ok(())
    }
}

/// A random UUID (v4 layout) for a Claude Code session the router starts.
pub(crate) fn new_session_id() -> String {
    let hex = agentops_security::api_key::generate_master_key().unwrap_or_else(|_| format!("{:064x}", crate::recall_eval::unix_secs()));
    format!("{}-{}-4{}-8{}-{}", &hex[0..8], &hex[8..12], &hex[13..16], &hex[17..20], &hex[20..32])
}

/// `HH:MM UTC` for a waiting notice, with the days to go when it's not
/// within a day.
pub(crate) fn clock_text(t: i64, now: i64) -> String {
    let secs = t.rem_euclid(86_400);
    let days = (t - now) / 86_400;
    let hm = format!("{:02}:{:02} UTC", secs / 3600, secs % 3600 / 60);
    if days >= 1 { format!("{hm}, in {days} days") } else { hm }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::{Cell, RefCell};
    use std::collections::VecDeque;
    use std::rc::Rc;

    type Log = Rc<RefCell<Vec<String>>>;

    /// Shared with `FakeAgent`, which advances it by `step` per turn.
    pub(crate) struct FakeClock {
        pub(crate) t: Rc<Cell<i64>>,
    }

    impl Clock for FakeClock {
        fn now(&self) -> i64 {
            self.t.get()
        }
        fn sleep_until(&mut self, t: i64) {
            self.t.set(self.t.get().max(t));
        }
    }

    /// Replays scripted turns per agent and logs each call.
    pub(crate) struct FakeAgent {
        pub(crate) script: HashMap<Agent, VecDeque<TurnOutcome>>,
        log: Log,
        pub(crate) calls: Vec<(Agent, Session)>,
        next_id: u32,
        clock: Rc<Cell<i64>>,
        step: i64,
    }

    impl AgentDriver for FakeAgent {
        fn run_turn(&mut self, agent: Agent, session: &Session, _prompt: &str, _profile: &TurnProfile, on_session: &mut dyn FnMut(&str) -> Result<()>) -> Result<TurnOutcome> {
            self.calls.push((agent, session.clone()));
            self.log.borrow_mut().push(format!("start {}", agent.as_str()));
            let id = match session {
                Session::New(Some(id)) | Session::Resume(id) => id.clone(),
                Session::New(None) => {
                    self.next_id += 1;
                    format!("{}-{}", agent.as_str(), self.next_id)
                }
            };
            on_session(&id)?;
            let mut outcome = self.script.get_mut(&agent).and_then(|q| q.pop_front()).unwrap_or_else(|| done(""));
            outcome.session_id = id;
            self.clock.set(self.clock.get() + self.step);
            self.log.borrow_mut().push(format!("exit {}", agent.as_str()));
            Ok(outcome)
        }
    }

    pub(crate) struct FakeHandoffs {
        log: Log,
        pub(crate) handed: Vec<(String, Agent, Agent, HandoffTrigger)>,
        lose_reply: bool,
        pub(crate) refuse: bool,
        no_receipt: bool,
        refuse_bind: bool,
        cancelled: Vec<i64>,
        next: i64,
    }

    impl Handoffs for FakeHandoffs {
        fn hand_off(&mut self, from_session: &str, from: Agent, to: Agent, trigger: HandoffTrigger, _reason: &str) -> Result<agentops_mcp::handoff::HandedOff> {
            if self.no_receipt {
                anyhow::bail!("server unreachable");
            }
            self.next += 1;
            self.handed.push((from_session.to_string(), from, to, trigger));
            self.log.borrow_mut().push(format!("handoff {}", self.next));
            if self.lose_reply {
                anyhow::bail!("reply lost");
            }
            if self.refuse {
                anyhow::bail!("session {from_session} is already handed off to {} (receipt {})", to.as_str(), self.next);
            }
            Ok(agentops_mcp::handoff::HandedOff { receipt: agentops_mcp::handoff::Receipt { receipt_id: self.next, content_hash: "h".into(), from_session: from_session.into(), to_agent: to.as_str().into(), llm_fields: false }, guide: "the guide".into() })
        }
        fn lost_reply(&self, e: &anyhow::Error) -> bool {
            e.to_string().contains("reply lost")
        }
        fn open_handoff_of(&mut self, session: &str) -> Result<Option<OpenHandoff>> {
            Ok(self.handed.iter().rposition(|h| h.0 == session).map(|i| OpenHandoff { receipt_id: i as i64 + 1, content_hash: "h".into(), to_agent: self.handed[i].2.as_str().into(), to_session: None }))
        }
        fn keep(&mut self, _receipt: &agentops_mcp::handoff::Receipt) -> std::result::Result<(), String> {
            Ok(())
        }
        fn receive(&mut self, receipt_id: i64, to_session: &str, _agent: Agent, _hash: &str) -> Result<Received> {
            self.log.borrow_mut().push(format!("bind {receipt_id} {to_session}"));
            Ok(if self.refuse_bind { Received::Refused("already taken".into()) } else { Received::Guide("the guide".into()) })
        }
        fn drop_pending(&mut self) {}
        fn cancel(&mut self, receipt_id: i64) -> Result<()> {
            self.cancelled.push(receipt_id);
            Ok(())
        }
    }

    #[derive(Default)]
    pub(crate) struct Notes {
        pub(crate) lines: Vec<String>,
        pub(crate) answer: bool,
        pub(crate) events: Vec<RouteEvent>,
    }

    impl Notifier for Notes {
        fn notify(&mut self, line: &str) {
            self.lines.push(line.to_string());
        }
        fn ask(&mut self, question: &str) -> bool {
            self.lines.push(format!("asked: {question}"));
            self.answer
        }
        fn event(&mut self, event: &RouteEvent) {
            self.events.push(event.clone());
        }
    }

    pub(crate) fn turn() -> TurnOutcome {
        TurnOutcome { reading: Some(Reading { utilization: Some(0.5), status: "allowed".into(), blocked_until: None }), ..Default::default() }
    }

    pub(crate) fn done(msg: &str) -> TurnOutcome {
        TurnOutcome { last_message: format!("{msg}\nDONE"), done: true, ..Default::default() }
    }

    pub(crate) fn limit(blocked_until: Option<i64>) -> TurnOutcome {
        TurnOutcome { reading: Some(Reading { utilization: Some(1.0), status: "rejected".into(), blocked_until }), failure: Some(Failure { kind: Some("rate_limit".into()), http_status: Some(429), message: "You've hit your session limit".into() }), ..Default::default() }
    }

    struct World {
        agent: FakeAgent,
        handoffs: FakeHandoffs,
        clock: FakeClock,
        notes: Notes,
        settings: Settings,
    }

    fn world(claude: Vec<TurnOutcome>, codex: Vec<TurnOutcome>) -> World {
        let (agent, handoffs, clock) = fakes(claude, codex);
        World { agent, handoffs, clock, notes: Notes::default(), settings: settings() }
    }

    /// The fake agents, handoffs and clock a harness drives the router
    /// with, sharing one log and one clock.
    pub(crate) fn fakes(claude: Vec<TurnOutcome>, codex: Vec<TurnOutcome>) -> (FakeAgent, FakeHandoffs, FakeClock) {
        let log: Log = Rc::default();
        let t = Rc::new(Cell::new(1_000_000));
        (
            FakeAgent { script: HashMap::from([(Agent::ClaudeCode, claude.into()), (Agent::Codex, codex.into())]), log: log.clone(), calls: Vec::new(), next_id: 0, clock: t.clone(), step: 0 },
            FakeHandoffs { log, handed: Vec::new(), lose_reply: false, refuse: false, no_receipt: false, refuse_bind: false, cancelled: Vec::new(), next: 0 },
            FakeClock { t },
        )
    }

    pub(crate) fn settings() -> Settings {
        Settings { max_turns: 20, switch_threshold: 15 * 60, on_reset: OnReset::Notify, handoff_at: None, max_wait: 12 * 3600 }
    }

    impl World {
        fn run(&mut self, start: Agent) -> Exit {
            Router { driver: &mut self.agent, handoffs: &mut self.handoffs, clock: &mut self.clock, notifier: &mut self.notes, settings: self.settings.clone(), task: "build the ledger".into() }.run(start)
        }
        fn log(&self) -> Vec<String> {
            self.handoffs.log.borrow().clone()
        }
    }

    #[test]
    fn a_limit_hands_off_with_trigger_quota_and_the_receiver_takes_the_receipt() {
        let mut w = world(vec![turn(), limit(Some(1_000_000 + 4 * 3600))], vec![turn(), done("committed")]);
        assert_eq!(w.run(Agent::ClaudeCode), Exit::Done);
        assert_eq!(w.handoffs.handed, vec![("claude-code-1".to_string(), Agent::ClaudeCode, Agent::Codex, HandoffTrigger::Quota)]);
        let log = w.log();
        assert!(log.iter().any(|l| l == "bind 1 codex-2"), "codex binds at thread.started: {log:?}");
        // The outgoing turn exited before the handoff, and the receiver
        // started only after it.
        let pos = |s: &str| log.iter().position(|l| l == s).unwrap();
        assert!(log.iter().rposition(|l| l == "exit claude-code").unwrap() < pos("handoff 1") && pos("handoff 1") < log.iter().position(|l| l == "start codex").unwrap(), "{log:?}");
    }

    #[test]
    fn a_quota_handoff_sends_turn_reading_bench_handoff_and_unbench_events_in_order() {
        let reset = 1_000_000 + 4 * 3600;
        let mut w = world(vec![turn(), limit(Some(reset))], vec![turn(), turn(), turn(), done("")]);
        w.agent.step = 3600;
        assert_eq!(w.run(Agent::ClaudeCode), Exit::Done);
        let kinds: Vec<String> = w
            .notes
            .events
            .iter()
            .map(|e| match e {
                RouteEvent::TurnStarted { agent, turn, max, .. } => format!("turn {} {turn}/{max}", agent.as_str()),
                RouteEvent::Reading { agent, reading } => format!("reading {} {}", agent.as_str(), reading.status),
                RouteEvent::Benched { agent, until: Some(until) } => format!("benched {} {until:?}", agent.as_str()),
                RouteEvent::Benched { agent, until: None } => format!("usable {}", agent.as_str()),
                RouteEvent::HandedOff { trigger, receipt_id, from, to, to_session } => format!("handoff {}->{} #{receipt_id} {} {}", from.as_str(), to.as_str(), trigger.as_db_str(), to_session.is_none()),
                other => format!("{other:?}"),
            })
            .collect();
        assert_eq!(
            kinds[..6],
            [
                "turn claude-code 1/20".to_string(),
                "reading claude-code allowed".into(),
                "turn claude-code 2/20".into(),
                "reading claude-code rejected".into(),
                format!("benched claude-code Some({reset})"),
                // Codex's session id is only known at its first turn.
                "handoff claude-code->codex #1 quota true".into(),
            ],
            "{kinds:?}"
        );
        assert!(kinds.contains(&"usable claude-code".to_string()), "the reset passed while on codex: {kinds:?}");
        assert!(kinds.iter().filter(|k| k.starts_with("turn codex")).count() >= 2, "{kinds:?}");
    }

    #[test]
    fn a_handoff_to_claude_code_binds_a_fresh_session_before_its_first_turn() {
        let mut w = world(vec![turn(), done("")], vec![turn(), limit(Some(1_000_000 + 4 * 3600))]);
        assert_eq!(w.run(Agent::Codex), Exit::Done);
        let fresh = match &w.agent.calls.iter().find(|c| c.0 == Agent::ClaudeCode).unwrap().1 {
            Session::New(Some(id)) => id.clone(),
            other => panic!("a fresh, chosen session: {other:?}"),
        };
        let log = w.log();
        assert!(log.iter().position(|l| *l == format!("bind 1 {fresh}")).unwrap() < log.iter().rposition(|l| l == "start claude-code").unwrap(), "bound before its first turn: {log:?}");
    }

    #[test]
    fn a_handoff_that_returns_no_receipt_stops_and_notifies() {
        let mut w = world(vec![turn(), limit(Some(2_000_000))], vec![]);
        w.handoffs.no_receipt = true;
        assert_eq!(w.run(Agent::ClaudeCode), Exit::Stopped);
        assert!(w.notes.lines.iter().any(|l| l.contains("returned no receipt")), "{:?}", w.notes.lines);
        assert!(w.agent.calls.iter().all(|c| c.0 == Agent::ClaudeCode), "codex never starts");
    }

    #[test]
    fn a_lost_handoff_reply_is_recovered_from_the_sessions_open_handoff() {
        let mut w = world(vec![turn(), limit(Some(2_000_000))], vec![done("")]);
        w.handoffs.lose_reply = true;
        assert_eq!(w.run(Agent::ClaudeCode), Exit::Done);
        assert!(w.log().iter().any(|l| l.starts_with("bind 1 ")), "{:?}", w.log());
    }

    #[test]
    fn a_refused_handoff_is_never_adopted_even_with_an_open_one_there() {
        // The fake records the handoff, then refuses: an older open handoff
        // to the same agent is what recovery would have adopted.
        let mut w = world(vec![turn(), limit(Some(2_000_000))], vec![done("")]);
        w.handoffs.refuse = true;
        assert_eq!(w.run(Agent::ClaudeCode), Exit::Stopped);
        assert!(w.notes.lines.iter().any(|l| l.contains("already handed off")), "{:?}", w.notes.lines);
        assert!(!w.log().iter().any(|l| l.starts_with("bind ")), "no bind: {:?}", w.log());
    }

    #[test]
    fn a_reset_inside_the_threshold_is_waited_out_without_a_switch() {
        let mut w = world(vec![limit(Some(1_000_000 + 10 * 60)), done("")], vec![]);
        assert_eq!(w.run(Agent::ClaudeCode), Exit::Done);
        assert!(w.handoffs.handed.is_empty());
        assert_eq!(w.clock.now(), 1_000_000 + 10 * 60, "slept to the reset");
        assert_eq!(w.agent.calls[1].1, Session::Resume("claude-code-1".into()), "the same session resumes");
    }

    #[test]
    fn with_every_quota_spent_it_waits_for_the_earliest_reset_then_continues() {
        let claude_reset = 1_000_000 + 5 * 3600;
        let codex_reset = 1_000_000 + 2 * 3600;
        let mut w = world(vec![limit(Some(claude_reset))], vec![limit(Some(codex_reset)), done("")]);
        assert_eq!(w.run(Agent::ClaudeCode), Exit::Done);
        assert_eq!(w.clock.now(), codex_reset, "woke at the earliest reset");
        assert_eq!(w.handoffs.handed.len(), 1, "codex resumes its own session after its reset; no second handoff");
        // Codex's session is the second one the fake hands out.
        assert_eq!(w.agent.calls.last().unwrap(), &(Agent::Codex, Session::Resume("codex-2".into())));
    }

    #[test]
    fn a_reset_past_max_wait_stops_without_sleeping() {
        // Claude Code gave no reset; Codex's free window resets in 28 days.
        let mut w = world(vec![limit(None)], vec![limit(Some(1_000_000 + 28 * 86_400))]);
        assert_eq!(w.run(Agent::ClaudeCode), Exit::ResetTooFar);
        assert_eq!(w.clock.now(), 1_000_000, "never slept");
        assert!(w.notes.lines.iter().any(|l| l.contains("past --max-wait") && l.contains("in 28 days")), "{:?}", w.notes.lines);
    }

    #[test]
    fn with_every_quota_spent_and_no_reset_time_it_stops() {
        let mut w = world(vec![limit(None)], vec![limit(None)]);
        assert_eq!(w.run(Agent::ClaudeCode), Exit::AllSpentNoReset);
    }

    #[test]
    fn each_reset_setting_behaves_as_described_and_switching_back_is_a_new_handoff() {
        // Each turn takes an hour; Claude Code's limit resets three hours in,
        // while Codex is working.
        let reset = 1_000_000 + 3 * 3600;
        for (on_reset, answer, switches_back) in [(OnReset::SwitchBack, false, true), (OnReset::Ask, true, true), (OnReset::Ask, false, false), (OnReset::Notify, false, false)] {
            let mut w = world(vec![turn(), limit(Some(reset)), done("")], vec![turn(), turn(), done("")]);
            w.agent.step = 3600;
            w.settings.on_reset = on_reset;
            w.notes.answer = answer;
            assert_eq!(w.run(Agent::ClaudeCode), Exit::Done, "{on_reset:?}");
            assert_eq!(w.handoffs.handed.len() == 2, switches_back, "{on_reset:?} answer {answer}: {:?}", w.handoffs.handed);
            if switches_back {
                let back = &w.handoffs.handed[1];
                assert_eq!((back.1, back.2, back.3), (Agent::Codex, Agent::ClaudeCode, HandoffTrigger::Manual));
                // Switching back is a new session; the handed-off one is never
                // resumed (its bound handoff still refuses it).
                let later: Vec<_> = w.agent.calls[2..].iter().filter(|c| c.0 == Agent::ClaudeCode).collect();
                assert!(!later.is_empty() && later.iter().all(|c| matches!(&c.1, Session::New(Some(id)) if id != "claude-code-1")), "{:?}", w.agent.calls);
            } else {
                assert!(w.notes.lines.iter().any(|l| l.contains("usable again; staying on codex")), "{:?}", w.notes.lines);
            }
        }
    }

    /// D2: `--on-reset ask` answered in the TUI. The real `TuiNotifier`
    /// talks to a real `App` on another thread, where the "user" presses y
    /// (or nothing, and the question times out as no).
    #[test]
    fn ask_on_reset_is_answered_in_the_tui_and_a_timeout_stays() {
        use super::tui::{App, Msg, TuiNotifier};
        use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        for (key, switches_back) in [(Some('y'), true), (Some('n'), false), (None, false)] {
            let reset = 1_000_000 + 3 * 3600;
            let mut w = world(vec![turn(), limit(Some(reset)), done("")], vec![turn(), turn(), done("")]);
            w.agent.step = 3600;
            w.settings.on_reset = OnReset::Ask;
            let (tx, rx) = std::sync::mpsc::channel::<Msg>();
            let ui = std::thread::spawn(move || {
                let mut app = App::new("t", 0);
                while let Ok(msg) = rx.recv() {
                    app.apply(msg);
                    if app.question.is_some() {
                        match key {
                            Some(c) => {
                                app.key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
                            }
                            None => app.question = None, // walk away; the reply sender drops unanswered
                        }
                    }
                }
                app.log
            });
            let mut notifier = TuiNotifier { tx, ask_timeout: std::time::Duration::from_millis(200) };
            let exit = Router { driver: &mut w.agent, handoffs: &mut w.handoffs, clock: &mut w.clock, notifier: &mut notifier, settings: w.settings.clone(), task: "t".into() }.run(Agent::ClaudeCode);
            drop(notifier);
            let log = ui.join().unwrap();
            assert_eq!(exit, Exit::Done, "{key:?}");
            assert_eq!(w.handoffs.handed.len() == 2, switches_back, "{key:?}: {:?}", w.handoffs.handed);
            if !switches_back {
                assert!(log.iter().any(|l| l.contains("usable again; staying on codex")), "{key:?}: {log:?}");
            }
        }
    }

    #[test]
    fn a_one_off_turn_skips_a_spent_agent_and_falls_back_on_a_limit() {
        let now = 1_000_000;
        let spent = HashMap::from([(Agent::Codex, Reading { utilization: Some(1.0), status: "rejected".into(), blocked_until: Some(now + 60) })]);
        assert_eq!(pick_agents(Agent::ClaudeCode, &spent, now), [Agent::ClaudeCode]);
        assert_eq!(pick_agents(Agent::ClaudeCode, &spent, now + 61), [Agent::ClaudeCode, Agent::Codex], "its reset passed");
        assert_eq!(pick_agents(Agent::Codex, &HashMap::new(), now), [Agent::Codex, Agent::ClaudeCode]);

        let profile = |_: Agent| TurnProfile::default();
        let mut w = world(vec![limit(Some(now + 3600))], vec![done("{}")]);
        let (agent, outcome) = run_with_fallback(&mut w.agent, &[Agent::ClaudeCode, Agent::Codex], "judge", &profile, &mut |_, _| {}).unwrap();
        assert_eq!((agent, outcome.done), (Agent::Codex, true));
        let mut w = world(vec![limit(None)], vec![limit(None)]);
        let err = run_with_fallback(&mut w.agent, &[Agent::ClaudeCode, Agent::Codex], "judge", &profile, &mut |_, _| {}).unwrap_err().to_string();
        assert!(err.contains("every agent is at its limit"), "{err}");
        assert!(run_with_fallback(&mut w.agent, &[], "judge", &profile, &mut |_, _| {}).unwrap_err().to_string().contains("no agent has quota"));
        let mut w = world(vec![TurnOutcome { failure: Some(Failure { kind: Some("overloaded".into()), http_status: Some(529), message: "busy".into() }), ..Default::default() }], vec![done("")]);
        assert!(run_with_fallback(&mut w.agent, &[Agent::ClaudeCode, Agent::Codex], "judge", &profile, &mut |_, _| {}).is_err(), "an outage isn't a reason to switch");
        assert!(w.agent.calls.iter().all(|c| c.0 == Agent::ClaudeCode));
    }

    #[test]
    fn an_outage_or_other_failure_never_hands_off() {
        for failure in [Failure { kind: Some("overloaded".into()), http_status: Some(529), message: "overloaded".into() }, Failure { kind: None, http_status: Some(429), message: "slow down".into() }, Failure { kind: None, http_status: None, message: "something odd".into() }] {
            let mut w = world(vec![TurnOutcome { failure: Some(failure.clone()), ..Default::default() }], vec![]);
            assert_eq!(w.run(Agent::ClaudeCode), Exit::Stopped, "{failure:?}");
            assert!(w.handoffs.handed.is_empty(), "{failure:?}");
        }
    }

    #[test]
    fn a_refused_bind_stops_and_a_receiver_that_never_starts_cancels_the_receipt() {
        let mut w = world(vec![turn(), limit(Some(2_000_000))], vec![]);
        w.handoffs.refuse_bind = true;
        assert_eq!(w.run(Agent::ClaudeCode), Exit::Stopped);
        assert!(w.notes.lines.iter().any(|l| l.contains("refused")), "{:?}", w.notes.lines);
        assert!(w.handoffs.cancelled.is_empty(), "a refused (taken) receipt isn't cancelled");

        // Codex never starts: the receipt nobody bound is cancelled.
        let mut w = world(vec![turn(), limit(Some(2_000_000))], vec![]);
        let exit = run_failing(&mut w, Agent::ClaudeCode, Agent::Codex, 1, || anyhow::anyhow!("codex not installed"));
        assert_eq!(exit, Exit::Stopped);
        assert_eq!(w.handoffs.cancelled, vec![1], "the unbound receipt is cancelled");
    }

    /// Fails the first `fails` turns of `agent`, with `error`.
    struct Failing<'a> {
        inner: &'a mut FakeAgent,
        agent: Agent,
        fails: u32,
        error: fn() -> anyhow::Error,
    }

    impl AgentDriver for Failing<'_> {
        fn run_turn(&mut self, agent: Agent, session: &Session, prompt: &str, profile: &TurnProfile, on_session: &mut dyn FnMut(&str) -> Result<()>) -> Result<TurnOutcome> {
            if agent == self.agent && self.fails > 0 {
                self.fails -= 1;
                self.inner.calls.push((agent, session.clone()));
                return Err((self.error)());
            }
            self.inner.run_turn(agent, session, prompt, profile, on_session)
        }
    }

    fn run_failing(w: &mut World, start: Agent, agent: Agent, fails: u32, error: fn() -> anyhow::Error) -> Exit {
        let mut driver = Failing { inner: &mut w.agent, agent, fails, error };
        Router { driver: &mut driver, handoffs: &mut w.handoffs, clock: &mut w.clock, notifier: &mut w.notes, settings: w.settings.clone(), task: "t".into() }.run(start)
    }

    #[test]
    fn a_claude_code_receiver_that_fails_to_start_is_retried_once_on_its_bound_session() {
        let mut w = world(vec![done("")], vec![turn(), limit(Some(2_000_000))]);
        assert_eq!(run_failing(&mut w, Agent::Codex, Agent::ClaudeCode, 1, || anyhow::anyhow!("spawn failed")), Exit::Done);
        let claude: Vec<_> = w.agent.calls.iter().filter(|c| c.0 == Agent::ClaudeCode).collect();
        assert_eq!(claude.len(), 2);
        assert_eq!(claude[0].1, claude[1].1, "the retry uses the same bound session");

        let mut w = world(vec![], vec![turn(), limit(Some(2_000_000))]);
        assert_eq!(run_failing(&mut w, Agent::Codex, Agent::ClaudeCode, 2, || anyhow::anyhow!("spawn failed")), Exit::Stopped);
        assert!(w.notes.lines.iter().any(|l| l.contains("claude --resume") && l.contains("the guide")), "{:?}", w.notes.lines);
        assert!(w.handoffs.cancelled.is_empty(), "a bound receipt isn't cancelled");
    }

    #[test]
    fn ctrl_c_before_a_codex_receiver_binds_cancels_the_receipt_and_after_a_bind_leaves_it() {
        let mut w = world(vec![turn(), limit(Some(2_000_000))], vec![]);
        assert_eq!(run_failing(&mut w, Agent::ClaudeCode, Agent::Codex, 1, || Interrupted.into()), Exit::Stopped);
        assert_eq!(w.handoffs.cancelled, vec![1]);

        let mut w = world(vec![], vec![turn(), limit(Some(2_000_000))]);
        assert_eq!(run_failing(&mut w, Agent::Codex, Agent::ClaudeCode, 1, || Interrupted.into()), Exit::Stopped);
        assert!(w.handoffs.cancelled.is_empty());
        assert!(w.notes.lines.iter().any(|l| l.contains("stopped: interrupted; its receipt stays bound")), "{:?}", w.notes.lines);
        assert_eq!(w.agent.calls.iter().filter(|c| c.0 == Agent::ClaudeCode).count(), 1, "an interrupt isn't retried");
    }

    #[test]
    fn the_rehearsal_flag_hands_off_as_manual_once_usage_reaches_it() {
        let mut w = world(vec![turn(), turn()], vec![done("")]);
        w.settings.handoff_at = Some(0.4);
        assert_eq!(w.run(Agent::ClaudeCode), Exit::Done);
        assert_eq!(w.handoffs.handed.iter().map(|h| h.3).collect::<Vec<_>>(), vec![HandoffTrigger::Manual]);
    }

    #[test]
    fn a_run_without_done_stops_at_max_turns() {
        let mut w = world(vec![turn(), turn(), turn()], vec![]);
        w.settings.max_turns = 3;
        assert_eq!(w.run(Agent::ClaudeCode), Exit::MaxTurns);
    }

    #[test]
    fn classify_reads_the_status_not_the_overage_or_a_bare_429() {
        let warn = TurnOutcome { reading: Some(Reading { utilization: Some(0.94), status: "allowed_warning".into(), blocked_until: None }), ..Default::default() };
        assert_eq!(classify(&warn), None, "a warning (overageStatus rejected or not) is no limit");
        assert_eq!(classify(&limit(Some(5))), Some(FailureClass::Quota { blocked_until: Some(5) }));
        let bare = TurnOutcome { failure: Some(Failure { kind: None, http_status: Some(429), message: "Too Many Requests".into() }), ..Default::default() };
        assert_eq!(classify(&bare), Some(FailureClass::Outage));
        let billing = TurnOutcome { failure: Some(Failure { kind: Some("billing_error".into()), http_status: Some(400), message: "Credit balance too low".into() }), ..Default::default() };
        assert_eq!(classify(&billing), Some(FailureClass::Billing { blocked_until: None }));
        assert!(says_done("all good\nDONE\n") && !says_done("**DONE**") && !says_done("Not DONE yet"));
    }

    #[test]
    fn a_new_session_id_is_a_uuid() {
        let id = new_session_id();
        assert_eq!(id.len(), 36);
        assert_eq!(id.split('-').map(str::len).collect::<Vec<_>>(), vec![8, 4, 4, 4, 12]);
        assert_ne!(id, new_session_id());
    }
}
