//! Session handoff (H4): one session hands its work to another agent
//! through a stored, verifiable checkpoint. The outgoing session's guide is
//! frozen as a `ToolOutput` node (never recalled, so it reaches the other
//! side only through its receipt), and its SHA-256 is the receipt the
//! incoming session presents back. From then on the outgoing session is
//! refused writes, so the task has one writer.

use agentops_graph::{GraphStore, Handoff, NewNode, NodeKind};
use agentops_llm::{HandoffFields, LlmConfig};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};

use crate::hooks::{CLAUDE_CODE_AGENT, CODEX_AGENT};

/// The agents a handoff can name. A client asserts them, so they are
/// bounded to the ones this server knows, like the hook writer stamp.
pub fn known_agent(name: &str) -> Option<&'static str> {
    [CLAUDE_CODE_AGENT, CODEX_AGENT].into_iter().find(|a| *a == name)
}

/// What the outgoing side hands over: the incoming session presents
/// `receipt_id` and `content_hash` at its start.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Receipt {
    pub receipt_id: i64,
    pub content_hash: String,
    pub from_session: String,
    pub to_agent: String,
    /// False when no LLM filled rejected approaches, constraints and
    /// blockers (no key, or the call failed).
    pub llm_fields: bool,
}

/// A handoff's receipt and the guide text it froze.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandedOff {
    pub receipt: Receipt,
    pub guide: String,
}

/// Hands `from_session` to `to_agent`: freezes its guide, adds what an LLM
/// finds in it when `llm` is set, and records the handoff. Refused for an
/// unknown agent, a session already handed off, or one with no recorded
/// activity. A manual handoff; the router uses [`hand_off_as`].
pub fn hand_off(store: &dyn GraphStore, repo: &str, from_session: &str, from_agent: &str, to_agent: &str, reason: Option<&str>, llm: Option<&LlmConfig>) -> Result<HandedOff> {
    hand_off_as(store, repo, from_session, from_agent, to_agent, reason, llm, agentops_graph::HandoffTrigger::Manual)
}

/// `hand_off`, recording why (H5a): the router hands off on a quota or
/// billing limit.
#[allow(clippy::too_many_arguments)]
pub fn hand_off_as(store: &dyn GraphStore, repo: &str, from_session: &str, from_agent: &str, to_agent: &str, reason: Option<&str>, llm: Option<&LlmConfig>, trigger: agentops_graph::HandoffTrigger) -> Result<HandedOff> {
    hand_off_reporting(store, repo, from_session, from_agent, to_agent, reason, llm, trigger).map(|(done, _)| done)
}

/// The longest summary error the guide and the server log carry: a
/// provider's error can embed its whole reply or response body.
pub const SUMMARY_ERROR_MAX: usize = 300;

/// What the LLM summary gave: the three lists, or why it didn't.
enum Summary {
    Filled(HandoffFields),
    /// The call failed (an HTTP or transport error, or text that isn't JSON).
    Failed(String),
    /// The reply was JSON but not the three lists.
    Unreadable(String),
}

/// One summary call, keeping the reason when it fails, prefixed with the
/// provider and model and cut to `SUMMARY_ERROR_MAX`.
fn summarize(config: &LlmConfig, guide: &str, intents: &[String]) -> Summary {
    let reason = |e: String| format!("{}/{}: {e}", config.provider.name(), config.model).chars().take(SUMMARY_ERROR_MAX).collect::<String>();
    match agentops_llm::summarize_handoff(config, guide, intents) {
        Ok((Some(fields), _)) => Summary::Filled(fields),
        Ok((None, result)) => Summary::Unreadable(reason(serde_json::from_str::<HandoffFields>(&result.text).err().map(|e| e.to_string()).unwrap_or_default())),
        Err(e) => Summary::Failed(reason(format!("{e:#}"))),
    }
}

/// `hand_off_as`, also returning why the LLM summary failed, if it did, so
/// the server can log it (SPM2 1.1). The guide carries the same reason.
#[allow(clippy::too_many_arguments)]
pub fn hand_off_reporting(store: &dyn GraphStore, repo: &str, from_session: &str, from_agent: &str, to_agent: &str, reason: Option<&str>, llm: Option<&LlmConfig>, trigger: agentops_graph::HandoffTrigger) -> Result<(HandedOff, Option<String>)> {
    let unknown = |a: &str| anyhow!("unknown agent {a:?}: expected {CLAUDE_CODE_AGENT} or {CODEX_AGENT}");
    let (from, to) = (known_agent(from_agent).ok_or_else(|| unknown(from_agent))?, known_agent(to_agent).ok_or_else(|| unknown(to_agent))?);
    if let Some(open) = store.open_handoff_from(repo, from_session)? {
        anyhow::bail!("session {from_session} is already handed off to {} (receipt {})", open.to_agent, open.receipt_id);
    }
    let mut guide = crate::session_guide::build(store, repo, from_session)?;
    // A session that took this task from another agent hands that context
    // on too, so a quick hand-back loses nothing. A session guide is capped
    // like the guide; a plan guide (from `PLAN_AGENT`) is carried whole, so
    // a worker handed off on a limit still sees its done-when table, owned
    // paths and report instruction (gotcha 928067). It is already redacted
    // and within `PHASE_GUIDE_CHAR_BUDGET`, and the router's takeover prompt
    // delivers it, not a hook field with `budget::HOOK_FIELD_MAX`.
    if let Some(earlier) = store.handoffs(repo, Some(from_session))?.into_iter().filter(|h| h.to_session.as_deref() == Some(from_session)).next_back() {
        if let Some(text) = store.get_node(repo, earlier.receipt_id)?.and_then(|n| n.content) {
            let text: String = if earlier.from_agent == PLAN_AGENT { text } else { text.chars().take(crate::session_guide::GUIDE_CHAR_BUDGET).collect() };
            guide = format!("{guide}\n\n## Received from {} (receipt {})\n{}", earlier.from_agent, earlier.receipt_id, text.trim()).trim_start().to_string();
        }
    }
    anyhow::ensure!(!guide.is_empty(), "session {from_session} has no recorded activity to hand off");
    let intents: Vec<String> = store.session_events(repo, from_session)?.into_iter().filter(|e| e.event_kind == "user_intent").map(|e| e.description).collect();
    let fields = llm.map(|config| summarize(config, &guide, &intents));
    let text = agentops_security::redact(&render(from, from_session, reason, &guide, fields.as_ref())).text;
    let receipt = freeze(store, repo, from_session, from, to, reason, &text, matches!(fields, Some(Summary::Filled(_))), trigger)?;
    let summary_error = match fields {
        Some(Summary::Failed(e) | Summary::Unreadable(e)) => Some(e),
        _ => None,
    };
    Ok((HandedOff { receipt, guide: text }, summary_error))
}

/// Stores redacted `text` as the frozen guide and records the handoff
/// under its hash: the part a session handoff and a plan handoff share.
#[allow(clippy::too_many_arguments)]
fn freeze(store: &dyn GraphStore, repo: &str, from_session: &str, from: &str, to: &str, reason: Option<&str>, text: &str, llm_fields: bool, trigger: agentops_graph::HandoffTrigger) -> Result<Receipt> {
    // Unique per handoff, like captured tool output: Postgres enforces the
    // nodes' natural key, so a re-handoff after a cancel needs a new path.
    let nanos = crate::hooks::now_nanos();
    let receipt_id = store.add_node(NewNode { kind: NodeKind::ToolOutput, repo: repo.to_string(), path: Some(format!("handoff:{from_session}:{nanos}")), name: Some(format!("handoff to {to}")), container: None, start_line: None, end_line: None, content: Some(text.to_string()) })?;
    let receipt = Receipt { receipt_id, content_hash: agentops_security::api_key::sha256_hex(text.as_bytes()), from_session: from_session.to_string(), to_agent: to.to_string(), llm_fields };
    // The store's guard is the real check: a concurrent handoff of this
    // session may have won since the one above. A loser drops its guide.
    let recorded = store.record_handoff(repo, &Handoff { receipt_id, from_session: from_session.to_string(), from_agent: from.to_string(), to_agent: to.to_string(), to_session: None, content_hash: receipt.content_hash.clone(), reason: reason.map(String::from), llm_fields, created_at: String::new(), cancelled: false, expired: false, trigger });
    // An error leaves the guide: the row may have been committed anyway.
    if !recorded? {
        let _ = store.delete_nodes(repo, &[receipt_id]);
        match store.open_handoff_from(repo, from_session)? {
            Some(h) => anyhow::bail!("session {from_session} is already handed off to {} (receipt {}): a concurrent handoff won", h.to_agent, h.receipt_id),
            None => anyhow::bail!("session {from_session} lost a concurrent handoff, and the one that won is already closed; hand off again"),
        }
    }
    store.record_session_event(repo, from_session, "handoff", &format!("handed off to {to} (receipt {receipt_id})"), Some(receipt_id), "handoff")?;
    Ok(receipt)
}

/// The `from_agent` a plan handoff records: no agent session hands it off.
pub const PLAN_AGENT: &str = "agentops-plan";

/// The longest plan handoff guide, before its closing instruction. It
/// isn't `GUIDE_CHAR_BUDGET`: a contract alone can pass 2000 characters.
pub const PHASE_GUIDE_CHAR_BUDGET: usize = 40_000;

/// The longest memory body a plan handoff carries.
pub const PHASE_MEMORY_CHAR_BUDGET: usize = 2_500;

/// The longest earlier phase report a plan handoff carries. A report opens
/// with its summary paragraph, so the head of it is the summary.
pub const PHASE_REPORT_CHAR_BUDGET: usize = 3_000;

/// How a cut is shown in a plan handoff guide.
pub const TRUNCATED: &str = "[truncated:";

/// How a redaction marker opens (`[REDACTED:<rule>]`).
const REDACTED_OPEN: &str = "[REDACTED:";

/// `text`, cut to `max` characters with a visible mark saying so. A cut
/// never ends inside a `[REDACTED:…]` marker: it backs up to the marker's
/// start, so no partial marker is left.
fn cut(text: &str, max: usize) -> String {
    let total = text.chars().count();
    if total <= max {
        return text.trim_end().to_string();
    }
    let mut end = text.char_indices().nth(max).map_or(text.len(), |(i, _)| i);
    if let Some((start, _)) = text.match_indices(REDACTED_OPEN).find(|(s, _)| *s < end && text[*s..].find(']').is_some_and(|close| s + close >= end)) {
        end = start;
    }
    format!("{}\n{TRUNCATED} {max} of {total} characters shown]", text[..end].trim_end())
}

/// How a plan handoff guide ends, whatever was cut before it.
pub const PHASE_REPORT_INSTRUCTION: &str = "## When you finish\nEnd with your phase report as your final message, in handoff-report shape (docs/engineering/handoffs/h5b2-report.md): a one-paragraph summary; the commits (sha and what each did); a done-when → proof table whose rows start with each done-when item's text exactly as written above, then the test names and the result; the exposed signatures you shipped; deviations and waivers; what you didn't check; and the changed files, each in the owned paths.";

/// Hands a running phase to `to_agent` (SPM2 2.1): its guide is built from
/// the phase contract, not from session events. Sections, in order: goal,
/// decided, items, the done-when table, owned and forbidden paths,
/// depends_on and exposes, the memory_ids' bodies (each redacted, then
/// cut to `PHASE_MEMORY_CHAR_BUDGET`), and the reports of earlier done
/// phases (each redacted, then cut to `PHASE_REPORT_CHAR_BUDGET`); the
/// whole redacted, then cut to `PHASE_GUIDE_CHAR_BUDGET`, then
/// `PHASE_REPORT_INSTRUCTION`. Frozen and
/// recorded like a session handoff, so `receive` binds it. No LLM call:
/// the contract is the summary, and `llm_fields` is false. Refused (a
/// `plans::Refused`) for an unknown agent (400), a phase that isn't in
/// the plan (404) or one that isn't running (409).
pub fn hand_off_phase(store: &dyn GraphStore, repo: &str, plan_id: i64, phase_id: i64, to_agent: &str) -> Result<HandedOff> {
    use crate::plans::{PhaseContract, Refused};
    let refused = |status: u16, message: String| -> anyhow::Error { Refused { status, message }.into() };
    let to = known_agent(to_agent).ok_or_else(|| refused(400, format!("unknown agent {to_agent:?}: expected {CLAUDE_CODE_AGENT} or {CODEX_AGENT}")))?;
    let plan = crate::plans::get(store, repo, plan_id)?;
    let (m, p) = plan.milestones.iter().find_map(|m| m.phases.iter().find(|p| p.id == phase_id).map(|p| (m, p))).ok_or_else(|| refused(404, format!("no phase {phase_id} in plan {plan_id}")))?;
    if p.status != agentops_graph::PhaseStatus::Running {
        return Err(refused(409, format!("phase {phase_id} is {}; a plan handoff is offered only for a running phase", p.status.as_db_str())));
    }
    let c: PhaseContract = serde_json::from_str(&p.contract)?;
    let bullets = |items: &[String], code: bool| items.iter().map(|i| if code { format!("- `{i}`\n") } else { format!("- {i}\n") }).collect::<String>();
    let none = |items: &[String], code: bool| if items.is_empty() { "- none\n".to_string() } else { bullets(items, code) };
    let mut out = format!("# Plan handoff: {}, phase {}.{} {}\n\nPlan {plan_id}, phase id {phase_id}, milestone \"{}\" at rev {}. Risk: {}.\n\n", plan.title, m.position, p.position, p.title, m.title, m.rev, serde_json::to_value(c.risk)?.as_str().unwrap_or_default());
    out += &format!("## Goal\n{}\n\n", c.goal.trim());
    out += &format!("## Decided\n{}\n", none(&c.decided, false));
    out += &format!("## Items\n{}\n", none(&c.items, false));
    out += "## Done when\n| Done when | Proof |\n| --- | --- |\n";
    for d in &c.done_when {
        out += &format!("| {} | {} |\n", d.item.replace('|', "\\|"), d.proof.replace('|', "\\|"));
    }
    out += &format!("\n## Owned and forbidden paths\nOwned (change nothing else):\n{}Forbidden:\n{}\n", none(&c.owned_paths, true), none(&c.forbidden_paths, true));
    out += &format!("## Depends on and exposes\nDepends on:\n{}Exposes:\n{}\n", none(&c.depends_on, false), none(&c.exposes, false));
    out += "## Memories\n";
    if c.memory_ids.is_empty() {
        out += "- none\n";
    }
    for id in &c.memory_ids {
        match store.get_node(repo, *id)? {
            Some(n) => out += &format!("### Memory {id}: {}\n{}\n\n", n.name.unwrap_or_default(), cut(&agentops_security::redact(n.content.as_deref().unwrap_or_default()).text, PHASE_MEMORY_CHAR_BUDGET)),
            None => out += &format!("### Memory {id}\nNot in this repo any more.\n\n"),
        }
    }
    out += "\n## Earlier phases' reports\n";
    let earlier: Vec<_> = plan.milestones.iter().flat_map(|em| em.phases.iter().map(move |ep| (em, ep))).filter(|(em, ep)| (em.position, ep.position) < (m.position, p.position) && ep.status == agentops_graph::PhaseStatus::Done).collect();
    if earlier.is_empty() {
        out += "- none\n";
    }
    for (em, ep) in earlier {
        out += &format!("### Phase {}.{} {}\n{}\n\n", em.position, ep.position, ep.title, cut(&agentops_security::redact(ep.result.as_deref().unwrap_or("No report was stored.")).text, PHASE_REPORT_CHAR_BUDGET));
    }
    // Redacted before every cut: a secret cut in two leaves a head too
    // short for any rule to match. Memory bodies and reports were redacted
    // above; this pass takes the contract and titles, and leaves markers be.
    let out = agentops_security::redact(&out).text;
    let text = format!("{}\n\n{PHASE_REPORT_INSTRUCTION}\n", cut(&out, PHASE_GUIDE_CHAR_BUDGET));
    // A session id of its own per handoff: a restarted or sent-back phase
    // hands off again, and a taken receipt stays open for good.
    let from_session = format!("plan:{plan_id}:p{phase_id}:{}", crate::hooks::now_nanos());
    let reason = format!("plan {plan_id} phase {}.{}", m.position, p.position);
    let receipt = freeze(store, repo, &from_session, PLAN_AGENT, to, Some(&reason), &text, false, agentops_graph::HandoffTrigger::Manual)?;
    Ok(HandedOff { receipt, guide: text })
}

/// The session-start payload field carrying a receipt the incoming
/// session presents: `{receipt_id, content_hash}`.
pub const RECEIPT_FIELD: &str = "handoff_receipt";

/// The incoming side: binds the receipt to `to_session` and returns the
/// frozen guide. Refused, with the reason, when the receipt is unknown or
/// cancelled, its hash doesn't match, it was issued to another agent, it
/// is the session's own, another session already took it, or it expired.
/// Presenting it again from the session that took it returns the guide
/// again, so a retried session start is safe.
pub fn receive(store: &dyn GraphStore, repo: &str, to_session: &str, agent: &str, receipt_id: i64, content_hash: &str) -> Result<String> {
    let h = store.handoffs(repo, None)?.into_iter().find(|h| h.receipt_id == receipt_id).ok_or_else(|| anyhow!("no handoff with receipt {receipt_id}"))?;
    anyhow::ensure!(!h.cancelled, "receipt {receipt_id} was cancelled");
    anyhow::ensure!(h.content_hash == content_hash, "receipt {receipt_id}'s hash doesn't match the one presented");
    anyhow::ensure!(h.to_agent == agent, "receipt {receipt_id} was issued to {}, not {agent}", h.to_agent);
    anyhow::ensure!(h.from_session != to_session, "session {to_session} can't take its own handoff");
    match h.to_session.as_deref() {
        Some(bound) if bound == to_session => {}
        Some(other) => anyhow::bail!("receipt {receipt_id} was already taken by session {other}"),
        None => {
            anyhow::ensure!(store.bind_handoff(repo, receipt_id, to_session)?, "receipt {receipt_id} expired: an unbound handoff lasts {} hours", agentops_graph::HANDOFF_TTL_HOURS);
            store.record_session_event(repo, to_session, "SessionStart", &format!("received a handoff from {} session {} (receipt {receipt_id})", h.from_agent, h.from_session), Some(receipt_id), "handoff_received")?;
        }
    }
    let text = store.get_node(repo, receipt_id)?.and_then(|n| n.content).ok_or_else(|| anyhow!("receipt {receipt_id}'s guide is gone"))?;
    anyhow::ensure!(agentops_security::api_key::sha256_hex(text.as_bytes()) == content_hash, "receipt {receipt_id}'s stored guide no longer matches its hash");
    Ok(text)
}

/// Where a handed-off session's call is denied, which decides what the
/// refusal can truthfully say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Layer {
    /// The hook, in the checkout that handed off: every tool call of the
    /// session is denied, MCP tools included, except `CANCEL_COMMAND`.
    Hook,
    /// The MCP server, anywhere else: only write tools called with the
    /// session's id are denied.
    Mcp,
}

/// Where a bound handoff's refusal starts saying who returns the task, which
/// the cancel reply's Bound line reuses.
const BOUND_TAIL: &str = "It doesn't lapse.";

/// Why `session` is denied, when it handed its task off: the message its
/// denied calls get at `layer`. `None` when it may work.
pub fn refusal(store: &dyn GraphStore, repo: &str, session: &str, layer: Layer) -> Result<Option<String>> {
    Ok(store.open_handoff_from(repo, session)?.map(|h| {
        let cancel = crate::hooks::CANCEL_COMMAND;
        let hook = "Every tool call of this session is denied in the checkout that handed it off, AgentOps MCP tools included";
        let (head, hook_scope, tail) = match &h.to_session {
            Some(to) => (
                format!("AgentOps: this session handed its task to {} (receipt {}), and session {to} took it.", h.to_agent, h.receipt_id),
                format!("{hook}; its events are no longer recorded."),
                format!("{BOUND_TAIL} To return the task, session {to} runs `agentops handoff --to {}`.", h.from_agent),
            ),
            None => (
                format!("AgentOps: this session handed its task to {} (receipt {}).", h.to_agent, h.receipt_id),
                format!("{hook}, except the Bash command `{cancel}`; its events are no longer recorded."),
                format!("To take it back, run `{cancel}` in the checkout that handed it off, before a {} session starts there; do that only if the user asks you to take the task back. Untaken, it lapses after {} hours.", h.to_agent, agentops_graph::HANDOFF_TTL_HOURS),
            ),
        };
        let scope = match layer {
            Layer::Hook => hook_scope,
            // hand_off_session passes this gate, but the store refuses a
            // second handoff of an open session.
            Layer::Mcp => "AgentOps write tools called with this session's id are denied; read tools, end_session and report_usage still run.".to_string(),
        };
        format!("{head} {scope} {tail}")
    }))
}

/// `get_session`'s lines for the handoffs `session` gave or took.
pub fn session_lines(store: &dyn GraphStore, repo: &str, session: &str) -> Result<Vec<String>> {
    Ok(store
        .handoffs(repo, Some(session))?
        .into_iter()
        .map(|h| {
            if h.from_session == session {
                let state = if h.cancelled { "cancelled".to_string() } else if h.expired { "expired".to_string() } else { h.to_session.clone().map_or("pending".to_string(), |s| format!("session {s}")) };
                format!("- [{}] handed off to {} ({state}), receipt {}", h.created_at, h.to_agent, h.receipt_id)
            } else {
                format!("- [{}] received from {} session {}, receipt {}", h.created_at, h.from_agent, h.from_session, h.receipt_id)
            }
        })
        .collect())
}

/// Whether `receipt_id` is bound to `session`: what a client checks after
/// a session start to know the receipt was taken.
pub fn is_bound_to(store: &dyn GraphStore, repo: &str, receipt_id: i64, session: &str) -> Result<bool> {
    Ok(store.handoffs(repo, Some(session))?.iter().any(|h| h.receipt_id == receipt_id && h.to_session.as_deref() == Some(session)))
}

/// Cancels an unbound handoff, so the outgoing session can work again.
/// Refused once the incoming session has bound it.
pub fn cancel(store: &dyn GraphStore, repo: &str, receipt_id: i64) -> Result<CancelReply> {
    let cancelled_now = store.cancel_handoff(repo, receipt_id)?;
    // The state comes from the row as it stands after the update, so a bind
    // or an expiry racing the cancel is reported as what it is.
    let row = store.handoffs(repo, None)?.into_iter().find(|h| h.receipt_id == receipt_id);
    let outcome = match &row {
        None => CancelOutcome::Unknown,
        Some(_) if cancelled_now => CancelOutcome::Cancelled,
        Some(h) if h.expired => CancelOutcome::Expired,
        Some(Handoff { to_session: Some(to), .. }) => CancelOutcome::Bound { to_session: to.clone() },
        Some(h) if h.cancelled => CancelOutcome::Cancelled,
        Some(_) => CancelOutcome::Unknown,
    };
    let still_refused = match &row {
        // The CLI in the handing checkout is the only caller that prints it.
        Some(h) => refusal(store, repo, &h.from_session, Layer::Hook)?,
        None => None,
    };
    Ok(CancelReply { receipt_id, outcome, from_session: row.map(|h| h.from_session), still_refused })
}

/// What a cancel found: the receipt's state after the attempt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum CancelOutcome {
    Cancelled,
    Expired,
    Bound { to_session: String },
    Unknown,
}

/// `cancel`'s reply, also the cancel route's body. `still_refused` is the
/// outgoing session's refusal after the cancel, `None` when it can write.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CancelReply {
    pub receipt_id: i64,
    #[serde(flatten)]
    pub outcome: CancelOutcome,
    pub from_session: Option<String>,
    pub still_refused: Option<String>,
}

impl CancelReply {
    /// The line `agentops handoff --cancel` prints.
    pub fn message(&self) -> String {
        let (id, s) = (self.receipt_id, self.from_session.as_deref().unwrap_or("?"));
        match (&self.outcome, &self.still_refused) {
            // Another open receipt from the same session keeps it denied.
            (CancelOutcome::Cancelled, Some(still)) => format!("Cancelled receipt {id}, but session {s} is still denied: {still}"),
            (CancelOutcome::Expired, Some(still)) => format!("Receipt {id} had already expired, but session {s} is still denied: {still}"),
            (CancelOutcome::Cancelled, None) => format!("Cancelled receipt {id}; session {s} can work again."),
            (CancelOutcome::Expired, None) => format!("Receipt {id} had already expired; session {s} can work again."),
            // The refusal's tail names who returns the task, and how.
            (CancelOutcome::Bound { to_session }, still) => format!("Receipt {id} was already taken by session {to_session}; session {s} stays denied. {}", still.as_deref().and_then(|r| r.find(BOUND_TAIL).map(|i| &r[i..])).unwrap_or_default()).trim_end().to_string(),
            (CancelOutcome::Unknown, _) => format!("No open handoff for receipt {id}; removed the local receipt."),
        }
    }
}

/// The frozen text: who handed off and why, the guide, then the LLM's
/// three lists, or a line saying why they are missing (no key, or the
/// call's error). The caller redacts the whole text.
fn render(from: &str, from_session: &str, reason: Option<&str>, guide: &str, fields: Option<&Summary>) -> String {
    let mut out = format!("# Handoff from {from}, session {from_session}\n\n");
    if let Some(reason) = reason {
        out += &format!("Reason: {reason}\n\n");
    }
    out += guide.trim_end();
    out += "\n\n";
    match fields {
        Some(Summary::Filled(f)) => {
            for (heading, items) in [("Rejected approaches", &f.rejected_approaches), ("Constraints", &f.constraints), ("Blockers", &f.blockers)] {
                let list = if items.is_empty() { "- none recorded".to_string() } else { items.iter().map(|i| format!("- {i}")).collect::<Vec<_>>().join("\n") };
                out += &format!("## {heading}\n{list}\n\n");
            }
        }
        Some(Summary::Failed(e)) => out += &format!("Rejected approaches, constraints and blockers: not recorded (the LLM call failed: {e}).\n"),
        Some(Summary::Unreadable(e)) => out += &format!("Rejected approaches, constraints and blockers: not recorded (the reply didn't match the schema: {e}).\n"),
        None => out += "Rejected approaches, constraints and blockers: not recorded (no LLM key).\n",
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentops_graph::SqliteGraphStore;

    fn session(store: &SqliteGraphStore, id: &str) {
        store.record_session_event("r", id, "UserPromptSubmit", "migrate the ledger to Postgres", None, "user_intent").unwrap();
        store.record_session_event("r", id, "Edit", "src/ledger.rs", None, "file_modified").unwrap();
    }

    #[test]
    fn a_handoff_freezes_the_guide_under_its_hash_and_refuses_a_second_one() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        session(&store, "s1");
        let done = hand_off(&store, "r", "s1", "claude-code", "codex", Some("quota"), None).unwrap();
        let node = store.get_node("r", done.receipt.receipt_id).unwrap().unwrap();
        assert_eq!(node.kind, NodeKind::ToolOutput);
        assert_eq!(agentops_security::api_key::sha256_hex(node.content.unwrap().as_bytes()), done.receipt.content_hash, "the stored guide matches the receipt");
        assert!(done.guide.contains("src/ledger.rs") && done.guide.contains("Reason: quota"), "{}", done.guide);
        assert!(done.guide.contains("not recorded (no LLM key)") && !done.receipt.llm_fields, "no key: the three fields are marked missing");
        assert_eq!(store.open_handoff_from("r", "s1").unwrap().map(|h| h.receipt_id), Some(done.receipt.receipt_id));
        assert!(hand_off(&store, "r", "s1", "claude-code", "codex", None, None).unwrap_err().to_string().contains("already handed off"));
    }

    #[test]
    fn a_receipt_binds_only_for_its_agent_its_hash_and_one_other_session() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        session(&store, "s1");
        let r = hand_off(&store, "r", "s1", "claude-code", "codex", None, None).unwrap().receipt;
        let refused = |session: &str, agent: &str, hash: &str| receive(&store, "r", session, agent, r.receipt_id, hash).unwrap_err().to_string();
        assert!(refused("s2", "codex", "bad").contains("hash doesn't match"));
        assert!(refused("s2", "claude-code", &r.content_hash).contains("issued to codex"));
        assert!(refused("s1", "codex", &r.content_hash).contains("its own handoff"));
        assert!(receive(&store, "r", "s2", "codex", 999, &r.content_hash).unwrap_err().to_string().contains("no handoff"));
        assert!(!is_bound_to(&store, "r", r.receipt_id, "s2").unwrap(), "no refusal bound it");

        let guide = receive(&store, "r", "s2", "codex", r.receipt_id, &r.content_hash).unwrap();
        assert!(guide.contains("src/ledger.rs"));
        assert!(is_bound_to(&store, "r", r.receipt_id, "s2").unwrap());
        assert_eq!(receive(&store, "r", "s2", "codex", r.receipt_id, &r.content_hash).unwrap(), guide, "a retried session start gets it again");
        assert!(refused("s3", "codex", &r.content_hash).contains("already taken by session s2"));
        let back = hand_off(&store, "r", "s2", "codex", "claude-code", None, None).unwrap();
        assert!(back.guide.contains("## Received from claude-code") && back.guide.contains("src/ledger.rs"), "a hand-back carries the task on: {}", back.guide);
        assert!(matches!(cancel(&store, "r", r.receipt_id).unwrap().outcome, CancelOutcome::Bound { .. }), "a taken receipt can't be cancelled");

        session(&store, "s4");
        let c = hand_off(&store, "r", "s4", "claude-code", "codex", None, None).unwrap().receipt;
        cancel(&store, "r", c.receipt_id).unwrap();
        assert!(receive(&store, "r", "s5", "codex", c.receipt_id, &c.content_hash).unwrap_err().to_string().contains("cancelled"));
    }

    /// Two handoffs of one session at once: one wins, and a loser that got
    /// past the early check drops its guide. Rounds where both got past it
    /// are counted, since only those exercise the cleanup.
    #[test]
    fn concurrent_handoffs_of_a_session_leave_one_receipt_and_no_orphan_guide_on_postgres() {
        let url = std::env::var("AGENTOPS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://postgres:test@localhost:5433/agentops_test".to_string());
        let connect = || match agentops_graph_pg::PostgresGraphStore::connect(&url) {
            Ok(pg) => Some(pg),
            Err(e) if std::env::var("AGENTOPS_TEST_DATABASE_URL").is_ok() => panic!("AGENTOPS_TEST_DATABASE_URL is set but Postgres is unreachable: {e:#}"),
            Err(_) => None,
        };
        let (Some(a), Some(b)) = (connect(), connect()) else {
            eprintln!("skipping concurrent_handoffs_of_a_session_leave_one_receipt_and_no_orphan_guide_on_postgres: no Postgres reachable at {url}");
            return;
        };
        let repo = format!("handoff-race-{}", std::process::id());
        let mut overlaps = 0;
        for round in 0..20 {
            let session = format!("race-{round}");
            a.record_session_event(&repo, &session, "UserPromptSubmit", "migrate the ledger", None, "user_intent").unwrap();
            let barrier = std::sync::Barrier::new(2);
            let (x, y) = std::thread::scope(|scope| {
                let first = scope.spawn(|| {
                    barrier.wait();
                    hand_off(&a, &repo, &session, "claude-code", "codex", None, None)
                });
                let second = scope.spawn(|| {
                    barrier.wait();
                    hand_off(&b, &repo, &session, "claude-code", "codex", None, None)
                });
                (first.join().unwrap(), second.join().unwrap())
            });
            assert_eq!(usize::from(x.is_ok()) + usize::from(y.is_ok()), 1, "round {round}: exactly one wins: {:?} {:?}", x.as_ref().err(), y.as_ref().err());
            overlaps += [&x, &y].iter().filter(|r| r.as_ref().err().is_some_and(|e| e.to_string().contains("a concurrent handoff won"))).count();
            let prefix = format!("handoff:{session}:");
            let guides = a.all_nodes(&repo).unwrap().into_iter().filter(|n| n.path.as_deref().is_some_and(|p| p.starts_with(&prefix))).count();
            assert_eq!((guides, a.handoffs(&repo, Some(&session)).unwrap().len()), (1, 1), "round {round}: one guide for one receipt");
        }
        a.wipe_repo(&repo).unwrap();
        eprintln!("concurrent handoffs: {overlaps} of 20 rounds had the loser get past the early check");
        // Without an overlap the cleanup never ran, and the guide count above
        // proves nothing (20 of 20 overlapped when measured).
        assert!(overlaps > 0, "no round had both handoffs past the early check, so the loser's cleanup went unexercised");
    }

    /// Postgres enforces the nodes' natural key, which SQLite doesn't: a
    /// second handoff of one session after a cancel must still store.
    #[test]
    fn a_session_hands_off_again_after_a_cancel_on_postgres() {
        let url = std::env::var("AGENTOPS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://postgres:test@localhost:5433/agentops_test".to_string());
        let pg = match agentops_graph_pg::PostgresGraphStore::connect(&url) {
            Ok(pg) => pg,
            Err(e) if std::env::var("AGENTOPS_TEST_DATABASE_URL").is_ok() => panic!("AGENTOPS_TEST_DATABASE_URL is set but Postgres is unreachable: {e:#}"),
            Err(_) => {
                eprintln!("skipping a_session_hands_off_again_after_a_cancel_on_postgres: no Postgres reachable at {url}");
                return;
            }
        };
        let repo = format!("handoff-pg-{}", std::process::id());
        pg.record_session_event(&repo, "s1", "UserPromptSubmit", "migrate the ledger", None, "user_intent").unwrap();
        let first = hand_off(&pg, &repo, "s1", "claude-code", "codex", None, None).map(|d| d.receipt);
        let cancelled = first.as_ref().ok().map(|r| cancel(&pg, &repo, r.receipt_id));
        let second = hand_off(&pg, &repo, "s1", "claude-code", "codex", None, None).map(|d| d.receipt);
        let received = second.as_ref().ok().map(|r| receive(&pg, &repo, "s2", "codex", r.receipt_id, &r.content_hash).is_ok());
        pg.wipe_repo(&repo).unwrap();
        assert!(first.is_ok() && matches!(&cancelled, Some(Ok(c)) if c.outcome == CancelOutcome::Cancelled), "{first:?} {cancelled:?}");
        assert!(second.is_ok(), "{second:?}");
        assert_eq!(received, Some(true));
    }

    #[test]
    fn cancel_reports_the_receipts_real_state() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.db");
        let store = SqliteGraphStore::open(&db).unwrap();
        for s in ["s1", "s3", "s5"] {
            session(&store, s);
        }
        let open = hand_off(&store, "r", "s1", "claude-code", "codex", None, None).unwrap().receipt;
        let c = cancel(&store, "r", open.receipt_id).unwrap();
        assert_eq!((&c.outcome, c.still_refused.is_none()), (&CancelOutcome::Cancelled, true));
        assert!(c.message().contains("can work again"), "{}", c.message());

        let taken = hand_off(&store, "r", "s3", "claude-code", "codex", None, None).unwrap().receipt;
        receive(&store, "r", "s4", "codex", taken.receipt_id, &taken.content_hash).unwrap();
        let c = cancel(&store, "r", taken.receipt_id).unwrap();
        assert_eq!(c.outcome, CancelOutcome::Bound { to_session: "s4".into() });
        assert!(c.message().ends_with("stays denied. It doesn't lapse. To return the task, session s4 runs `agentops handoff --to claude-code`."), "the Bound line reuses the refusal's tail: {}", c.message());
        let bound = refusal(&store, "r", "s3", Layer::Hook).unwrap().unwrap();
        assert!(bound.contains("denied in the checkout that handed it off, AgentOps MCP tools included; its events are no longer recorded.") && !bound.contains("except"), "a bound refusal offers no cancel: {bound}");
        let bare = CancelReply { still_refused: None, ..c.clone() };
        assert!(bare.message().ends_with("stays denied."), "no tail, no trailing space: {:?}", bare.message());

        let lapsed = hand_off(&store, "r", "s5", "claude-code", "codex", None, None).unwrap().receipt;
        rusqlite::Connection::open(&db).unwrap().execute("UPDATE session_handoffs SET created_at = datetime('now', '-25 hours') WHERE receipt_id = ?1", [lapsed.receipt_id]).unwrap();
        let c = cancel(&store, "r", lapsed.receipt_id).unwrap();
        assert_eq!((&c.outcome, c.still_refused.is_none()), (&CancelOutcome::Expired, true));
        assert!(c.message().starts_with(&format!("Receipt {} had already expired", lapsed.receipt_id)), "{}", c.message());
        assert!(store.handoffs("r", Some("s5")).unwrap()[0].expired, "an expired receipt isn't cancelled over");
        // The expired receipt no longer blocks a new handoff; cancelling the
        // old one then says the session is still denied by the new one.
        let again = hand_off(&store, "r", "s5", "claude-code", "codex", None, None).unwrap().receipt;
        let c = cancel(&store, "r", lapsed.receipt_id).unwrap();
        assert_eq!(c.outcome, CancelOutcome::Expired);
        assert!(c.still_refused.as_deref().is_some_and(|r| r.contains(&again.receipt_id.to_string())), "{c:?}");
        assert!(c.message().contains("still denied") && !c.message().contains("can work again"), "{}", c.message());

        let c = cancel(&store, "r", 999_999).unwrap();
        assert_eq!((c.outcome, c.from_session), (CancelOutcome::Unknown, None));
        assert_eq!(serde_json::to_value(cancel(&store, "r", taken.receipt_id).unwrap()).unwrap()["state"], serde_json::json!("bound"), "the route's body carries state");
        // The CLI parses the route's body back: every state round-trips.
        for outcome in [CancelOutcome::Cancelled, CancelOutcome::Expired, CancelOutcome::Bound { to_session: "s4".into() }, CancelOutcome::Unknown] {
            let reply = CancelReply { receipt_id: 7, outcome, from_session: Some("s1".into()), still_refused: Some("denied".into()) };
            assert_eq!(serde_json::from_value::<CancelReply>(serde_json::to_value(&reply).unwrap()).unwrap(), reply);
        }
    }

    #[test]
    fn get_session_lines_say_pending_then_expired() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.db");
        let store = SqliteGraphStore::open(&db).unwrap();
        session(&store, "s1");
        let r = hand_off(&store, "r", "s1", "claude-code", "codex", None, None).unwrap().receipt;
        assert!(session_lines(&store, "r", "s1").unwrap()[0].contains("(pending)"));
        rusqlite::Connection::open(&db).unwrap().execute("UPDATE session_handoffs SET created_at = datetime('now', '-25 hours') WHERE receipt_id = ?1", [r.receipt_id]).unwrap();
        assert!(session_lines(&store, "r", "s1").unwrap()[0].contains("(expired)"), "{:?}", session_lines(&store, "r", "s1"));
        assert!(refusal(&store, "r", "s1", Layer::Hook).unwrap().is_none(), "expired: the session writes again");
    }

    #[test]
    fn an_unknown_agent_or_an_empty_session_is_refused() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        session(&store, "s1");
        assert!(hand_off(&store, "r", "s1", "claude-code", "gemini", None, None).unwrap_err().to_string().contains("unknown agent"));
        assert!(hand_off(&store, "r", "s1", "someone", "codex", None, None).is_err());
        assert!(hand_off(&store, "r", "s9", "claude-code", "codex", None, None).unwrap_err().to_string().contains("no recorded activity"));
        assert!(store.handoffs("r", None).unwrap().is_empty(), "nothing recorded");
    }

    #[test]
    fn with_a_key_the_llm_fills_the_three_lists_and_a_failed_call_still_hands_off() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        session(&store, "s1");
        session(&store, "s2");
        let url = crate::proposals::tests::mock_llm(vec![(r#"{"rejected_approaches": ["sqlx: no runtime here"], "constraints": ["keep SQLite working"], "blockers": []}"#, 900, 120), ("not json", 900, 5)]);
        let config = crate::proposals::tests::config(&url);
        let done = hand_off(&store, "r", "s1", "claude-code", "codex", None, Some(&config)).unwrap();
        assert!(done.receipt.llm_fields);
        assert!(done.guide.contains("## Rejected approaches\n- sqlx: no runtime here") && done.guide.contains("## Blockers\n- none recorded"), "{}", done.guide);
        let failed = hand_off(&store, "r", "s2", "claude-code", "codex", None, Some(&config)).unwrap();
        assert!(!failed.receipt.llm_fields && failed.guide.contains("the LLM call failed"));
    }

    /// SPM2 1.1: a failed summary keeps its reason in the frozen guide,
    /// prefixed with the provider and model, and the handoff still goes
    /// through. Only `hand_off` is used, so the test builds on the old code
    /// too and fails there on wording: it read "not recorded (the LLM call
    /// failed)." with no reason.
    #[test]
    fn a_failed_summary_records_why_in_the_guide_and_the_handoff_still_goes_through() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        for s in ["s1", "s2", "s3"] {
            session(&store, s);
        }
        let url = crate::proposals::tests::mock_llm(vec![("not json", 900, 5), (r#"{"rejected_approaches": []}"#, 900, 5)]);
        let config = crate::proposals::tests::config(&url);
        let line = |guide: &str| guide.lines().find(|l| l.starts_with("Rejected approaches, constraints and blockers")).unwrap_or_default().to_string();

        // Text that isn't JSON: the call fails with the provider's error.
        let done = hand_off(&store, "r", "s1", "claude-code", "codex", None, Some(&config)).unwrap();
        assert!(!done.receipt.llm_fields && store.handoffs("r", Some("s1")).unwrap().len() == 1, "the handoff is written");
        assert!(line(&done.guide).starts_with("Rejected approaches, constraints and blockers: not recorded (the LLM call failed: anthropic/claude-sonnet-5: ") && done.guide.contains("non-JSON"), "{}", done.guide);

        // JSON of the wrong shape: its own wording, with serde's reason.
        let done = hand_off(&store, "r", "s2", "claude-code", "codex", None, Some(&config)).unwrap();
        assert!(line(&done.guide).contains("not recorded (the reply didn't match the schema: anthropic/claude-sonnet-5: missing field"), "{}", done.guide);

        // Nothing listening: a transport error.
        let closed = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", listener.local_addr().unwrap())
        };
        let done = hand_off(&store, "r", "s3", "claude-code", "codex", None, Some(&crate::proposals::tests::config(&closed))).unwrap();
        assert!(!done.receipt.llm_fields && line(&done.guide).contains("the LLM call failed: anthropic/claude-sonnet-5: calling the Anthropic Messages API"), "{}", done.guide);
    }

    /// `hand_off_reporting` returns the same reason for the server log, cut
    /// to `SUMMARY_ERROR_MAX` (a provider error can embed its whole reply),
    /// and nothing when the summary worked or no key is set.
    #[test]
    fn the_summary_error_is_returned_for_the_log_and_capped() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        for s in ["s1", "s2", "s3"] {
            session(&store, s);
        }
        let long = Box::leak(format!("not json {}", "x".repeat(2_000)).into_boxed_str());
        let url = crate::proposals::tests::mock_llm(vec![(long, 900, 5), (r#"{"rejected_approaches": [], "constraints": [], "blockers": []}"#, 900, 5)]);
        let config = crate::proposals::tests::config(&url);
        let (done, error) = hand_off_reporting(&store, "r", "s1", "claude-code", "codex", None, Some(&config), Default::default()).unwrap();
        let error = error.expect("the reason is returned");
        assert!(error.starts_with("anthropic/claude-sonnet-5: ") && error.chars().count() == SUMMARY_ERROR_MAX, "{error}");
        assert!(done.guide.contains(&error), "the guide carries the same capped text");
        let (done, error) = hand_off_reporting(&store, "r", "s2", "claude-code", "codex", None, Some(&config), Default::default()).unwrap();
        assert!(done.receipt.llm_fields && error.is_none());
        assert!(hand_off_reporting(&store, "r", "s3", "claude-code", "codex", None, None, Default::default()).unwrap().1.is_none(), "no key: nothing to log");
    }

    /// A two-phase plan whose milestone is approved: phase one is done with
    /// a report, phase two (returned) is pending. Its contract names every
    /// field and two memories, one too long to carry whole.
    fn phase_plan(store: &dyn GraphStore, repo: &str) -> (i64, i64) {
        let short = memory(store, repo, "short gotcha", "Commit and push are separate calls.".into());
        let long = memory(store, repo, "long gotcha", format!("The head of the long body. {}", "y".repeat(PHASE_MEMORY_CHAR_BUDGET)));
        let second = serde_json::json!({
            "goal": "Build the plan handoff", "decided": ["Its own char budget"], "items": ["hand_off_phase in handoff.rs"],
            "done_when": [{ "item": "The guide carries the contract", "proof": "Unit test | asserting it" }],
            "owned_paths": ["src/handoff.rs"], "forbidden_paths": ["src/router"], "depends_on": ["M1 summary errors"], "exposes": ["handoff::hand_off_phase"],
            "memory_ids": [short, long], "risk": "medium",
        });
        plan_with(store, repo, second, "Phase one summary: the ground is laid.\n\nMore detail.")
    }

    fn memory(store: &dyn GraphStore, repo: &str, title: &str, body: String) -> i64 {
        store.add_node(NewNode { kind: NodeKind::Gotcha, repo: repo.into(), path: Some(format!("vault:{title}")), name: Some(title.into()), container: None, start_line: None, end_line: None, content: Some(body) }).unwrap()
    }

    /// `phase_plan` with the second phase's contract and the first phase's
    /// stored report given.
    fn plan_with(store: &dyn GraphStore, repo: &str, second: serde_json::Value, report: &str) -> (i64, i64) {
        use serde_json::json;
        let first = json!({ "goal": "lay the ground", "done_when": [{ "item": "ground laid", "proof": "a test" }], "owned_paths": ["src/a.rs"], "risk": "low" });
        let plan = crate::plans::create(store, repo, &json!({ "title": "SPM", "milestones": [{ "title": "M", "phases": [{ "title": "First", "contract": first }, { "title": "Second", "contract": second }] }] })).unwrap();
        let m = &plan.milestones[0];
        crate::plans::approve(store, repo, plan.id, &[(m.id, m.rev)], "me", None, &crate::plans::render(&plan, None)).unwrap();
        let first = m.phases[0].id;
        crate::plans::start_phase(store, repo, first, crate::plans::testing::BASE).unwrap();
        crate::plans::move_phase(store, repo, first, agentops_graph::PhaseStatus::InReview, Some(report), &Default::default()).unwrap();
        crate::plans::testing::merge(store, repo, first);
        (plan.id, m.phases[1].id)
    }

    /// SPM2 2.1: the frozen guide carries every contract field, in the
    /// decided order, each memory body (cut visibly when long), the earlier
    /// done phase's report, and ends with the report instruction.
    #[test]
    fn a_plan_handoff_freezes_the_contract_and_the_memory_bodies() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let (plan, phase) = phase_plan(&store, "r");
        crate::plans::start_phase(&store, "r", phase, crate::plans::testing::BASE).unwrap();
        let done = hand_off_phase(&store, "r", plan, phase, "codex").unwrap();
        let node = store.get_node("r", done.receipt.receipt_id).unwrap().unwrap();
        assert_eq!(node.content.as_deref(), Some(done.guide.as_str()), "the guide is what was frozen");
        assert_eq!(agentops_security::api_key::sha256_hex(done.guide.as_bytes()), done.receipt.content_hash);
        assert!(!done.receipt.llm_fields && done.receipt.to_agent == "codex" && done.receipt.from_session.starts_with(&format!("plan:{plan}:p{phase}:")));
        let g = &done.guide;
        let in_order = ["## Goal\nBuild the plan handoff", "## Decided\n- Its own char budget", "## Items\n- hand_off_phase in handoff.rs", "| The guide carries the contract | Unit test \\| asserting it |", "Owned (change nothing else):\n- `src/handoff.rs`", "Forbidden:\n- `src/router`", "Depends on:\n- M1 summary errors", "Exposes:\n- handoff::hand_off_phase", "### Memory", "Commit and push are separate calls.", "The head of the long body.", "## Earlier phases' reports\n### Phase 1.1 First\nPhase one summary: the ground is laid.", PHASE_REPORT_INSTRUCTION];
        let mut at = 0;
        for part in in_order {
            let found = g[at..].find(part).unwrap_or_else(|| panic!("{part:?} missing or out of order in:\n{g}"));
            at += found + part.len();
        }
        assert!(g.contains("Risk: medium") && g.contains("phase 1.2 Second"), "{g}");
        assert!(g.contains(&format!("{TRUNCATED} {PHASE_MEMORY_CHAR_BUDGET} of ")), "the long memory's cut is visible: {g}");
        assert!(!g.contains(&"y".repeat(PHASE_MEMORY_CHAR_BUDGET)), "and it is cut");
        assert!(g.trim_end().ends_with(PHASE_REPORT_INSTRUCTION), "the instruction comes last");
        assert!(store.open_handoff_from("r", &done.receipt.from_session).unwrap().is_some_and(|h| h.from_agent == PLAN_AGENT && h.to_session.is_none()));

        // The whole guide has a budget of its own, and its cut is visible
        // too; the closing instruction survives it.
        assert!(cut(&"z".repeat(PHASE_GUIDE_CHAR_BUDGET + 10), PHASE_GUIDE_CHAR_BUDGET).ends_with(&format!("{TRUNCATED} {PHASE_GUIDE_CHAR_BUDGET} of {} characters shown]", PHASE_GUIDE_CHAR_BUDGET + 10)));
        assert!(PHASE_GUIDE_CHAR_BUDGET > crate::session_guide::GUIDE_CHAR_BUDGET);
    }

    /// SPM2 2.1: pending, in-review, done and failed phases are refused
    /// with a 409, and nothing is stored: no guide node, no handoff row.
    #[test]
    fn a_plan_handoff_of_a_phase_that_isnt_running_is_refused_and_writes_nothing() {
        use agentops_graph::PhaseStatus::*;
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let (plan, phase) = phase_plan(&store, "r");
        let nodes = || store.all_nodes("r").unwrap().len();
        let before = nodes();
        let refused = |status| {
            let e = hand_off_phase(&store, "r", plan, phase, "codex").unwrap_err();
            let r = e.downcast_ref::<crate::plans::Refused>().unwrap_or_else(|| panic!("{status:?}: not a refusal: {e:#}"));
            assert!(r.status == 409 && r.message.contains("only for a running phase"), "{status:?}: {r:?}");
        };
        refused(Pending);
        crate::plans::start_phase(&store, "r", phase, crate::plans::testing::BASE).unwrap();
        crate::plans::move_phase(&store, "r", phase, InReview, None, &Default::default()).unwrap();
        refused(InReview);
        crate::plans::testing::merge(&store, "r", phase);
        refused(Done);
        store.move_phase("r", phase, &[Done], Failed, false, None, &Default::default()).unwrap();
        refused(Failed);
        assert_eq!(nodes(), before, "no guide was stored");
        assert!(store.handoffs("r", None).unwrap().is_empty(), "no handoff was recorded");

        let e = hand_off_phase(&store, "r", plan, 999, "codex").unwrap_err();
        assert_eq!(e.downcast_ref::<crate::plans::Refused>().map(|r| r.status), Some(404));
        let e = hand_off_phase(&store, "r", plan, phase, "gemini").unwrap_err();
        assert_eq!(e.downcast_ref::<crate::plans::Refused>().map(|r| r.status), Some(400));
    }

    /// SPM2 2.1: `receive` binds a plan handoff's receipt as it binds a
    /// session's, and a restarted phase can hand off again.
    #[test]
    fn a_plan_handoff_is_received_like_a_session_handoff_and_a_restart_hands_off_again() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let (plan, phase) = phase_plan(&store, "r");
        crate::plans::start_phase(&store, "r", phase, crate::plans::testing::BASE).unwrap();
        let done = hand_off_phase(&store, "r", plan, phase, "claude-code").unwrap();
        let r = &done.receipt;
        assert!(receive(&store, "r", "w1", "codex", r.receipt_id, &r.content_hash).unwrap_err().to_string().contains("issued to claude-code"));
        assert_eq!(receive(&store, "r", "w1", "claude-code", r.receipt_id, &r.content_hash).unwrap(), done.guide);
        assert!(is_bound_to(&store, "r", r.receipt_id, "w1").unwrap());
        assert!(receive(&store, "r", "w2", "claude-code", r.receipt_id, &r.content_hash).unwrap_err().to_string().contains("already taken by session w1"));
        assert!(session_lines(&store, "r", "w1").unwrap()[0].contains(&format!("received from {PLAN_AGENT}")));

        crate::plans::move_phase(&store, "r", phase, agentops_graph::PhaseStatus::Failed, None, &Default::default()).unwrap();
        crate::plans::start_phase(&store, "r", phase, crate::plans::testing::BASE).unwrap();
        let again = hand_off_phase(&store, "r", plan, phase, "codex").unwrap();
        assert_ne!(again.receipt.receipt_id, r.receipt_id, "a restarted phase gets a new receipt");
    }

    /// SPM2 2.1 send-back: a secret in the contract, in a memory body or in
    /// an earlier phase's report never reaches the frozen guide, and one
    /// that straddles a memory's cut leaves no recognisable head behind.
    /// Fake keys are built at run time (gotcha 874143).
    #[test]
    fn a_plan_handoff_redacts_every_input_before_it_cuts() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let aws = format!("AKIA{}", "K".repeat(16));
        let gitlab = format!("glpat-{}", "G".repeat(20));
        let anthropic = format!("sk-ant-api03-{}", "N".repeat(40));
        let github = format!("ghp_{}", "H".repeat(36));
        let plain = memory(&store, "r", "plain secret", format!("The key is {gitlab} here."));
        // The github token starts 20 characters before the body's cut, so a
        // cut made first keeps a 20-character head no rule matches.
        let straddle = memory(&store, "r", "straddling secret", format!("{}{github} tail", "p".repeat(PHASE_MEMORY_CHAR_BUDGET - 20)));
        let second = serde_json::json!({
            "goal": format!("Ship it with {aws} set"), "done_when": [{ "item": "it ships", "proof": "a test" }],
            "owned_paths": ["src/handoff.rs"], "memory_ids": [plain, straddle], "risk": "low",
        });
        let (plan, phase) = plan_with(&store, "r", second, &format!("Phase one summary: used {anthropic} to call the model."));
        crate::plans::start_phase(&store, "r", phase, crate::plans::testing::BASE).unwrap();
        let g = hand_off_phase(&store, "r", plan, phase, "codex").unwrap().guide;
        for rule in ["aws-access-key-id", "gitlab-token", "anthropic-api-key"] {
            assert!(g.contains(&format!("[REDACTED:{rule}]")), "{rule} marker missing: {g}");
        }
        for secret in [&aws, &gitlab, &anthropic, &github] {
            for n in 12..=secret.len() {
                assert!(!g.contains(&secret[..n]), "a {n}-character head of {secret:?} reached the guide: {g}");
            }
        }
        assert!(g.contains(&format!("{TRUNCATED} {PHASE_MEMORY_CHAR_BUDGET} of ")), "the straddling body was still cut");
        assert_eq!(agentops_security::redact(&g).text, g, "redacting the frozen guide again changes nothing");
    }

    /// SPM2 2.1 send-back: a guide over `PHASE_GUIDE_CHAR_BUDGET` shows its
    /// cut and still ends with the report instruction.
    #[test]
    fn a_plan_handoff_over_its_budget_is_cut_visibly_and_keeps_its_closing_instruction() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let count = PHASE_GUIDE_CHAR_BUDGET / PHASE_MEMORY_CHAR_BUDGET + 2;
        let ids: Vec<i64> = (0..count).map(|i| memory(&store, "r", &format!("big {i}"), "m ".repeat(PHASE_MEMORY_CHAR_BUDGET))).collect();
        let second = serde_json::json!({ "goal": "a big phase", "done_when": [{ "item": "done", "proof": "a test" }], "owned_paths": ["src/a.rs"], "memory_ids": ids, "risk": "low" });
        let (plan, phase) = plan_with(&store, "r", second, "Phase one summary.");
        crate::plans::start_phase(&store, "r", phase, crate::plans::testing::BASE).unwrap();
        let g = hand_off_phase(&store, "r", plan, phase, "codex").unwrap().guide;
        assert!(g.contains(&format!("{TRUNCATED} {PHASE_GUIDE_CHAR_BUDGET} of ")), "the whole guide's cut is visible");
        assert!(g.trim_end().ends_with(PHASE_REPORT_INSTRUCTION), "the instruction survives the cut");
        assert!(g.chars().count() < PHASE_GUIDE_CHAR_BUDGET + PHASE_REPORT_INSTRUCTION.chars().count() + 100);
    }

    /// No head of `secret` 12 characters or longer is in `guide`.
    fn assert_no_head(guide: &str, secret: &str) {
        for n in 12..=secret.len() {
            assert!(!guide.contains(&secret[..n]), "a {n}-character head of {secret:?} reached the guide: {guide}");
        }
    }

    /// SPM2 2.3: a github token straddling `PHASE_REPORT_CHAR_BUDGET` in an
    /// earlier phase's report leaves no recognisable head, because the
    /// report is redacted before its cut. It fails with the report's redact
    /// moved after its cut.
    #[test]
    fn a_secret_straddling_an_earlier_reports_cut_leaves_no_head() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let github = format!("ghp_{}", "H".repeat(36));
        let second = serde_json::json!({ "goal": "next phase", "done_when": [{ "item": "it ships", "proof": "a test" }], "owned_paths": ["src/a.rs"], "risk": "low" });
        let (plan, phase) = plan_with(&store, "r", second, &format!("{}{github} tail", "p".repeat(PHASE_REPORT_CHAR_BUDGET - 20)));
        crate::plans::start_phase(&store, "r", phase, crate::plans::testing::BASE).unwrap();
        let g = hand_off_phase(&store, "r", plan, phase, "codex").unwrap().guide;
        assert_no_head(&g, &github);
        assert!(g.contains(&format!("{TRUNCATED} {PHASE_REPORT_CHAR_BUDGET} of ")), "the report was still cut: {g}");
    }

    /// SPM2 2.3: a github token straddling `PHASE_GUIDE_CHAR_BUDGET` in a
    /// long contract field leaves no recognisable head, because the whole
    /// guide is redacted before its cut. It fails with that redact moved
    /// after the cut. The goal's offset in the guide is measured on a twin
    /// plan first, so the token starts 20 characters before the cut.
    #[test]
    fn a_secret_straddling_the_whole_guides_cut_leaves_no_head() {
        let guide_for = |goal: String| {
            let store = SqliteGraphStore::open_in_memory().unwrap();
            let second = serde_json::json!({ "goal": goal, "done_when": [{ "item": "it ships", "proof": "a test" }], "owned_paths": ["src/a.rs"], "risk": "low" });
            let (plan, phase) = plan_with(&store, "r", second, "Phase one summary.");
            crate::plans::start_phase(&store, "r", phase, crate::plans::testing::BASE).unwrap();
            hand_off_phase(&store, "r", plan, phase, "codex").unwrap().guide
        };
        let probe = guide_for("GOALSTART".into());
        let offset = probe[..probe.find("GOALSTART").unwrap()].chars().count();
        let github = format!("ghp_{}", "H".repeat(36));
        let g = guide_for(format!("{}{github} {}", "p".repeat(PHASE_GUIDE_CHAR_BUDGET - offset - 20), "q".repeat(100)));
        assert_no_head(&g, &github);
        assert!(g.contains(&format!("{TRUNCATED} {PHASE_GUIDE_CHAR_BUDGET} of ")), "the guide was still cut: {g}");
        assert!(g.trim_end().ends_with(PHASE_REPORT_INSTRUCTION));
    }

    /// SPM2 2.3: a cut whose budget falls anywhere inside a redaction
    /// marker backs up to the marker's start and keeps no part of it.
    #[test]
    fn a_cut_never_splits_a_redaction_marker() {
        let text = "keep this [REDACTED:github-pat] and the rest of the text";
        let (start, end) = (text.find('[').unwrap(), text.find(']').unwrap());
        for max in start + 1..=end {
            let out = cut(text, max);
            assert!(!out.contains("[REDACTED") && !out.contains("[RED"), "max {max}: {out:?}");
            assert!(out.starts_with("keep this\n[truncated:"), "max {max}: {out:?}");
        }
        assert!(cut(text, end + 1).starts_with("keep this [REDACTED:github-pat]\n"), "a cut just past the marker keeps it whole");
        assert!(cut(text, start).starts_with("keep this\n"), "a cut at its start keeps none of it");
    }

    /// SPM2 2.3 (gotcha 928067): a worker that received a plan guide and is
    /// handed off on a limit passes the whole plan guide on, done-when table
    /// and report instruction included; a received session guide is still
    /// cut to `GUIDE_CHAR_BUDGET`.
    #[test]
    fn a_received_plan_guide_is_handed_on_whole_and_a_session_guide_is_still_cut() {
        use crate::session_guide::GUIDE_CHAR_BUDGET;
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let (plan, phase) = phase_plan(&store, "r");
        crate::plans::start_phase(&store, "r", phase, crate::plans::testing::BASE).unwrap();
        let first = hand_off_phase(&store, "r", plan, phase, "claude-code").unwrap();
        assert!(first.guide.chars().count() > GUIDE_CHAR_BUDGET, "the plan guide is past the session budget");
        receive(&store, "r", "w1", "claude-code", first.receipt.receipt_id, &first.receipt.content_hash).unwrap();
        let next = hand_off_as(&store, "r", "w1", "claude-code", "codex", Some("usage limit"), None, agentops_graph::HandoffTrigger::Quota).unwrap();
        assert!(next.guide.contains(first.guide.trim()), "the whole plan guide is carried: {}", next.guide);
        assert!(next.guide.contains("| The guide carries the contract | Unit test \\| asserting it |") && next.guide.contains(PHASE_REPORT_INSTRUCTION));

        session(&store, "s1");
        store.record_session_event("r", "s1", "UserPromptSubmit", &"migrate the ledger to Postgres, table by table. ".repeat(60), None, "user_intent").unwrap();
        let session_guide = hand_off(&store, "r", "s1", "claude-code", "codex", None, None).unwrap();
        assert!(session_guide.guide.chars().count() > GUIDE_CHAR_BUDGET, "{}", session_guide.guide.chars().count());
        receive(&store, "r", "s2", "codex", session_guide.receipt.receipt_id, &session_guide.receipt.content_hash).unwrap();
        let back = hand_off(&store, "r", "s2", "codex", "claude-code", None, None).unwrap();
        let head: String = session_guide.guide.chars().take(GUIDE_CHAR_BUDGET).collect();
        assert!(back.guide.contains(head.trim()) && !back.guide.contains(session_guide.guide.trim()), "a session guide is cut to {GUIDE_CHAR_BUDGET}: {}", back.guide);
    }
}
