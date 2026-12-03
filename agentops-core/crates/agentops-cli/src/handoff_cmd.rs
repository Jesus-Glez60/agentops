//! `agentops handoff` (H4): hands this checkout's current session to
//! another agent, locally or through the server, and leaves the receipt
//! in `.context/agentops-handoff.json` for the incoming agent's session
//! start. Two small local files carry what the CLI can't otherwise see:
//! the session the hooks last saw here, and the pending receipt.

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::recall_eval::remote_send_within;
use crate::remote_marker::read_remote_marker;

/// One handoff makes at most one LLM call.
const TIMEOUT: Duration = Duration::from_secs(120);

/// The session the hooks last saw in this checkout, and its agent.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct LastSession {
    pub(crate) session_id: String,
    pub(crate) agent: String,
}

impl PendingReceipt {
    /// Not yet past the handoff TTL, by this machine's clock.
    pub(crate) fn is_live(&self) -> bool {
        crate::recall_eval::unix_secs().saturating_sub(self.created_at) < u64::from(agentops_graph::HANDOFF_TTL_HOURS) * 3600
    }
}

impl From<&agentops_mcp::handoff::Receipt> for PendingReceipt {
    fn from(r: &agentops_mcp::handoff::Receipt) -> Self {
        PendingReceipt { receipt_id: r.receipt_id, content_hash: r.content_hash.clone(), to_agent: r.to_agent.clone(), created_at: crate::recall_eval::unix_secs(), from_session: r.from_session.clone() }
    }
}

/// A receipt waiting for the incoming agent's session start.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct PendingReceipt {
    pub(crate) receipt_id: i64,
    pub(crate) content_hash: String,
    pub(crate) to_agent: String,
    /// Unix seconds, so the hook skips a receipt the server has expired.
    pub(crate) created_at: u64,
    #[serde(default)]
    pub(crate) from_session: String,
}

pub(crate) fn last_session_path(path: &Path) -> PathBuf {
    path.join(".context").join("agentops-session.json")
}

pub(crate) fn pending_path(path: &Path) -> PathBuf {
    path.join(".context").join("agentops-handoff.json")
}

/// The sessions handed off from this checkout. The hooks' client-side
/// filter drops most tool calls before they reach the server (gotcha
/// 518878), so a listed session's tool calls are forwarded for the server
/// to deny. A stale entry only costs a round trip: the server decides.
fn handed_off_path(path: &Path) -> PathBuf {
    path.join(".context").join("agentops-handed-off.json")
}

/// The handed-off list: empty when the file doesn't exist, an error when it
/// can't be read or parsed.
fn read_handed_off(path: &Path) -> Result<Vec<String>> {
    match std::fs::read_to_string(handed_off_path(path)) {
        Ok(text) => serde_json::from_str(&text).with_context(|| format!("{} is unreadable; fix or delete it", handed_off_path(path).display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(e).with_context(|| format!("reading {}", handed_off_path(path).display())),
    }
}

/// A list that can't be read counts every session as listed: forwarding a
/// call costs a round trip, missing a deny costs the lock.
pub(crate) fn is_handed_off(path: &Path, session: &str) -> bool {
    read_handed_off(path).map_or(true, |l| l.iter().any(|s| s == session))
}

/// Adds or removes `session`. A list that can't be read is left alone
/// rather than rewritten without the sessions it held.
pub(crate) fn mark_handed_off(path: &Path, session: &str, handed_off: bool) -> Result<()> {
    let mut list = read_handed_off(path)?;
    list.retain(|s| s != session);
    if handed_off {
        list.push(session.to_string());
    }
    std::fs::create_dir_all(path.join(".context"))?;
    std::fs::write(handed_off_path(path), serde_json::to_string(&list)?)?;
    Ok(())
}

/// Called by the prompt and session-start hooks: remembers the session, so
/// `agentops handoff` knows which one to hand off without asking.
pub(crate) fn record_last_session(path: &Path, session_id: &str, agent: &str) -> Result<()> {
    std::fs::create_dir_all(path.join(".context"))?;
    std::fs::write(last_session_path(path), serde_json::to_string(&LastSession { session_id: session_id.into(), agent: agent.into() })?)?;
    Ok(())
}

pub(crate) fn read_pending(path: &Path) -> Option<PendingReceipt> {
    serde_json::from_str(&std::fs::read_to_string(pending_path(path)).ok()?).ok()
}

/// A receipt from another session still waiting here: the file holds one,
/// so a second handoff would overwrite it and leave that one uncancellable.
fn pending_from_another(path: &Path, from_session: &str) -> Option<PendingReceipt> {
    read_pending(path).filter(|p| p.from_session != from_session && p.is_live())
}

fn pending_conflict(p: &PendingReceipt) -> String {
    format!("receipt {} from session {} is still pending in this checkout, which holds one at a time: session {}'s handoff is undone by `{}` (only if the user asks), or taken by a {} session", p.receipt_id, p.from_session, p.from_session, agentops_mcp::hooks::CANCEL_COMMAND, p.to_agent)
}

/// Leaves `pending` for the incoming agent's session start. Refused while
/// another session's receipt still waits here.
pub(crate) fn write_pending(path: &Path, pending: &PendingReceipt) -> Result<()> {
    if let Some(other) = pending_from_another(path, &pending.from_session) {
        anyhow::bail!("{}", pending_conflict(&other));
    }
    std::fs::create_dir_all(path.join(".context"))?;
    std::fs::write(pending_path(path), serde_json::to_string_pretty(pending)?)?;
    Ok(())
}
/// Cancels `receipt_id` on the server this checkout is connected to, or in
/// its local store.
pub(crate) fn cancel_receipt(path: &Path, timeout: Duration, receipt_id: i64) -> Result<agentops_mcp::handoff::CancelReply> {
    match read_remote_marker(path) {
        Some(m) => serde_json::from_value(remote_send_within(&m, &format!("sessions/handoff/{receipt_id}/cancel"), Some(&json!({})), timeout)?).context("reading the cancel reply"),
        None => agentops_mcp::handoff::cancel(agentops_mcp::open_store(path)?.as_ref(), &agentops_mcp::repo_name(path), receipt_id),
    }
}

/// Records a handoff on the server this checkout is connected to, or in
/// its local store, and returns the receipt and frozen guide. One LLM call
/// at most.
pub(crate) fn hand_off_here(path: &Path, session: &str, from: &str, to: &str, reason: Option<&str>, trigger: agentops_graph::HandoffTrigger) -> Result<agentops_mcp::handoff::HandedOff> {
    let reply: Value = match read_remote_marker(path) {
        Some(m) => remote_send_within(&m, "sessions/handoff", Some(&json!({ "session_id": session, "to_agent": to, "from_agent": from, "reason": reason, "trigger": trigger })), TIMEOUT)?,
        None => {
            let store = agentops_mcp::open_store(path)?;
            let config = agentops_llm::LlmConfig::from_env().ok();
            serde_json::to_value(agentops_mcp::handoff::hand_off_as(store.as_ref(), &agentops_mcp::repo_name(path), session, from, to, reason, config.as_ref(), trigger)?)?
        }
    };
    serde_json::from_value(reply).context("reading the handoff reply")
}

/// What binding a receipt gave: the frozen guide, or a refusal (taken,
/// cancelled, expired, wrong hash or agent) that retrying won't change.
#[derive(Debug, PartialEq)]
pub(crate) enum Received {
    Guide(String),
    Refused(String),
}

/// Binds `receipt_id` to `to_session` (H5a): the router does this itself,
/// since its receiver's hooks may not run. `Err` is a transport failure,
/// which is safe to retry: the same session presenting a receipt again is
/// accepted.
pub(crate) fn receive_receipt(path: &Path, timeout: Duration, receipt_id: i64, to_session: &str, agent: &str, content_hash: &str) -> Result<Received> {
    match read_remote_marker(path) {
        Some(m) => match remote_send_within(&m, &format!("sessions/handoff/{receipt_id}/receive"), Some(&json!({ "to_session": to_session, "agent": agent, "content_hash": content_hash })), timeout) {
            Ok(reply) => Ok(Received::Guide(reply["guide"].as_str().context("reading the receive reply")?.to_string())),
            // remote_send_within reports a non-2xx as "… returned 409: …".
            Err(e) if format!("{e:#}").contains(" returned 409") => Ok(Received::Refused(format!("{e:#}"))),
            Err(e) => Err(e),
        },
        None => Ok(match agentops_mcp::handoff::receive(agentops_mcp::open_store(path)?.as_ref(), &agentops_mcp::repo_name(path), to_session, agent, receipt_id, content_hash) {
            Ok(guide) => Received::Guide(guide),
            Err(e) => Received::Refused(format!("{e:#}")),
        }),
    }
}

/// A session's open handoff, as the router needs it to recover a receipt
/// whose handoff reply was lost.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct OpenHandoff {
    pub(crate) receipt_id: i64,
    pub(crate) content_hash: String,
    pub(crate) to_agent: String,
    pub(crate) to_session: Option<String>,
}

/// The open handoff (bound, or live and unbound) `session` gave, if any.
pub(crate) fn open_handoff_of(path: &Path, timeout: Duration, session: &str) -> Result<Option<OpenHandoff>> {
    match read_remote_marker(path) {
        Some(m) => {
            let reply = remote_send_within(&m, &format!("sessions/{session}/handoff"), None, timeout)?;
            let h = &reply["handoff"];
            Ok((!h.is_null()).then(|| OpenHandoff { receipt_id: h["receipt_id"].as_i64().unwrap_or_default(), content_hash: h["content_hash"].as_str().unwrap_or_default().to_string(), to_agent: h["to_agent"].as_str().unwrap_or_default().to_string(), to_session: h["to_session"].as_str().map(String::from) }))
        }
        None => Ok(agentops_mcp::open_store(path)?.open_handoff_from(&agentops_mcp::repo_name(path), session)?.map(|h| OpenHandoff { receipt_id: h.receipt_id, content_hash: h.content_hash, to_agent: h.to_agent, to_session: h.to_session })),
    }
}

/// Keeps a new handoff in this checkout: the pending receipt its receiver
/// presents and its cancel reads, then the session's place on the list.
/// If either can't be kept, the handoff is cancelled, since a half-kept
/// one either can't be cancelled here or doesn't deny the session's
/// calls; the error says what the cancel found.
pub(crate) fn keep_handoff(path: &Path, receipt: &agentops_mcp::handoff::Receipt, timeout: Duration) -> std::result::Result<PendingReceipt, String> {
    let pending = PendingReceipt::from(receipt);
    let wrote = write_pending(path, &pending);
    let kept = match &wrote {
        Ok(()) => mark_handed_off(path, &pending.from_session, true),
        Err(e) => Err(anyhow::anyhow!("{e:#}")),
    };
    let Err(e) = kept else { return Ok(pending) };
    // The receipt this call wrote goes only once the cancel is done, so a
    // failed cancel leaves `agentops handoff --cancel` something to retry.
    let drop_receipt = || {
        if wrote.is_ok() {
            let _ = std::fs::remove_file(pending_path(path));
        }
    };
    let (id, s, hours) = (pending.receipt_id, &pending.from_session, agentops_graph::HANDOFF_TTL_HOURS);
    let lead = format!("AgentOps couldn't keep receipt {id} in this checkout ({e:#})");
    use agentops_mcp::handoff::CancelOutcome;
    Err(match cancel_receipt(path, timeout, id) {
        Ok(reply) => {
            drop_receipt();
            match (&reply.outcome, &reply.still_refused) {
                (CancelOutcome::Cancelled, None) => format!("{lead}, so the handoff was cancelled. Session {s} can work again; hand off again once the cause above is fixed."),
                (CancelOutcome::Expired, None) => format!("{lead}; the receipt had already expired, so session {s} can work again."),
                (CancelOutcome::Unknown, None) => format!("{lead}; the receipt was already gone, so session {s} can work again."),
                _ => format!("{lead}. {}", reply.message()),
            }
        }
        Err(e2) if wrote.is_ok() => format!("{lead}, and cancelling it failed too ({e2:#}). The receipt is still here, so `{}` retries the cancel; until then, or until it lapses in {hours} hours, AgentOps write tools called with session {s}'s id are refused, and other tools here run.", agentops_mcp::hooks::CANCEL_COMMAND),
        Err(e2) => format!("{lead}, and cancelling it failed too ({e2:#}). Until it lapses in {hours} hours, AgentOps write tools called with session {s}'s id are refused; other tools here run. `get_session` shows the receipt."),
    })
}

pub(crate) fn run(path: &Path, to: Option<&str>, session: Option<&str>, from: Option<&str>, reason: Option<&str>, cancel: bool) -> Result<()> {
    if cancel {
        let pending = read_pending(path).with_context(|| format!("No pending receipt in {}: no handoff was made from this checkout, or the receiving session already took it. If a receiving session took it, the handing session stays denied here, and only the receiving session can return the task. If a handoff here couldn't be kept, its message named the receipt, and `get_session` shows it.", pending_path(path).display()))?;
        let reply = cancel_receipt(path, TIMEOUT, pending.receipt_id)?;
        println!("{}", reply.message());
        // The session stays listed only while the server still refuses it.
        // The receipt goes last, so a failure above leaves a cancel to retry
        // (a cancelled receipt cancels again as "cancelled").
        if reply.still_refused.is_none() {
            if let Err(e) = mark_handed_off(path, &pending.from_session, false) {
                eprintln!("Warning: couldn't take session {} off the handed-off list: {e:#}", pending.from_session);
            }
        }
        std::fs::remove_file(pending_path(path))?;
        return Ok(());
    }
    let to = to.context("give --to <agent> (claude-code or codex), or --cancel")?;
    let last: Option<LastSession> = std::fs::read_to_string(last_session_path(path)).ok().and_then(|s| serde_json::from_str(&s).ok());
    // No store records a session's agent, only the last-session file.
    let (session, from) = match (session, &last) {
        (Some(s), _) => match (from, last.as_ref().filter(|l| l.session_id == s)) {
            (Some(f), _) => (s.to_string(), f.to_string()),
            (None, Some(l)) => (s.to_string(), l.agent.clone()),
            (None, None) => anyhow::bail!("Session {s} isn't the last one the hooks recorded here, so its agent is unknown: pass --from claude-code or --from codex."),
        },
        (None, Some(l)) => (l.session_id.clone(), from.map_or_else(|| l.agent.clone(), String::from)),
        (None, None) => anyhow::bail!("no session recorded in {}; pass --session <id>", last_session_path(path).display()),
    };
    // Saves a server call; `keep_handoff` undoes a handoff this checkout
    // can't keep.
    if let Some(other) = pending_from_another(path, &session) {
        anyhow::bail!("Can't hand off session {session}: {}.", pending_conflict(&other));
    }
    eprintln!("Handing off {from} session {session} to {to}.");
    let done = hand_off_here(path, &session, &from, to, reason, agentops_graph::HandoffTrigger::Manual).with_context(|| format!("if the server recorded the handoff anyway, `get_session` on session {session} shows its receipt, which lapses after {} hours", agentops_graph::HANDOFF_TTL_HOURS))?;
    let pending = keep_handoff(path, &done.receipt, TIMEOUT).map_err(anyhow::Error::msg)?;
    println!("{}", done.guide);
    if !done.receipt.llm_fields {
        eprintln!("Warning: no LLM filled rejected approaches, constraints and blockers; the guide says so.");
    }
    eprintln!("Receipt {} ({}). The first {to} session started in this checkout takes it.", pending.receipt_id, &pending.content_hash[..12]);
    eprintln!("From now on every tool call of session {} is denied in this checkout (not a worktree or second clone), except `{}`.", pending.from_session, agentops_mcp::hooks::CANCEL_COMMAND);
    eprintln!("That command undoes it until then; untaken, it lapses after {} hours.", agentops_graph::HANDOFF_TTL_HOURS);
    // The hook asks the server, and a hook that can't get an answer lets
    // the call through (`hook_capture`).
    eprintln!("The deny needs the AgentOps server: on a network error, a timeout ({} s) or an error reply, tool calls go through. It's a coordination lock, not a security boundary.", crate::hook_capture::REMOTE_HOOK_TIMEOUT.as_secs());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_handoff_uses_the_last_session_and_leaves_a_pending_receipt_that_cancel_removes() {
        let dir = tempfile::tempdir().unwrap();
        assert!(run(dir.path(), Some("codex"), None, None, None, false).is_err(), "no session recorded yet");
        let repo = recorded(dir.path(), "s1");
        run(dir.path(), Some("codex"), None, None, Some("quota"), false).unwrap();
        let pending = read_pending(dir.path()).unwrap();
        assert_eq!(pending.to_agent, "codex");
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        assert_eq!(store.open_handoff_from(&repo, "s1").unwrap().map(|h| (h.receipt_id, h.from_agent)), Some((pending.receipt_id, "claude-code".to_string())));
        drop(store);
        assert!(is_handed_off(dir.path(), "s1"), "its tool calls will be forwarded");
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        store.record_session_event(&repo, "s2", "UserPromptSubmit", "write the docs", None, "user_intent").unwrap();
        drop(store);
        let refused = run(dir.path(), Some("codex"), Some("s2"), Some("claude-code"), None, false).unwrap_err().to_string();
        assert!(refused.contains(&format!("receipt {} from session s1 is still pending", pending.receipt_id)), "{refused}");
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        assert!(store.open_handoff_from(&repo, "s2").unwrap().is_none(), "refused before the store records anything");
        drop(store);
        run(dir.path(), None, None, None, None, true).unwrap();
        assert!(read_pending(dir.path()).is_none());
        assert!(!is_handed_off(dir.path(), "s1"));

        let store = agentops_mcp::open_store(dir.path()).unwrap();
        store.record_session_event(&repo, "s9", "UserPromptSubmit", "a Codex session", None, "user_intent").unwrap();
        drop(store);
        let err = run(dir.path(), Some("claude-code"), Some("s9"), None, None, false).unwrap_err().to_string();
        assert!(err.contains("its agent is unknown: pass --from"), "{err}");
        run(dir.path(), Some("claude-code"), Some("s9"), Some("codex"), None, false).unwrap();
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        assert_eq!(store.open_handoff_from(&repo, "s9").unwrap().map(|h| h.from_agent), Some("codex".to_string()));
        assert!(agentops_mcp::open_store(dir.path()).unwrap().open_handoff_from(&repo, "s1").unwrap().is_none());

        // A receipt taken while its pending file stayed (no hook ran here):
        // cancel reports the taker, drops the file and keeps s9 listed.
        let pending = read_pending(dir.path()).unwrap();
        agentops_mcp::handoff::receive(store.as_ref(), &repo, "s10", "claude-code", pending.receipt_id, &pending.content_hash).unwrap();
        drop(store);
        run(dir.path(), None, None, None, None, true).unwrap();
        assert!(read_pending(dir.path()).is_none(), "the local receipt is done either way");
        assert!(is_handed_off(dir.path(), "s9"), "still denied, so still listed");

        std::fs::write(handed_off_path(dir.path()), "not json").unwrap();
        assert!(is_handed_off(dir.path(), "anyone"), "an unreadable list forwards every call");
        assert!(mark_handed_off(dir.path(), "s11", true).is_err(), "and isn't rewritten without the sessions it held");
        assert_eq!(std::fs::read_to_string(handed_off_path(dir.path())).unwrap(), "not json");
    }

    /// A checkout with one recorded session, ready to hand off.
    fn recorded(dir: &Path, session: &str) -> String {
        let store = agentops_mcp::open_store(dir).unwrap();
        let repo = agentops_mcp::repo_name(dir);
        store.record_session_event(&repo, session, "UserPromptSubmit", "migrate the ledger", None, "user_intent").unwrap();
        record_last_session(dir, session, "claude-code").unwrap();
        repo
    }

    #[test]
    fn a_handoff_this_checkout_cant_keep_is_cancelled_and_leaves_nothing_behind() {
        // The receipt can't be written: the handoff is cancelled.
        let dir = tempfile::tempdir().unwrap();
        let repo = recorded(dir.path(), "s1");
        std::fs::create_dir_all(pending_path(dir.path())).unwrap();
        let err = run(dir.path(), Some("codex"), None, None, None, false).unwrap_err().to_string();
        assert!(err.contains("so the handoff was cancelled") && err.contains("Session s1 can work again"), "{err}");
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        assert!(store.open_handoff_from(&repo, "s1").unwrap().is_none(), "nothing open on the server");
        assert!(store.handoffs(&repo, Some("s1")).unwrap()[0].cancelled);
        drop(store);
        assert!(!is_handed_off(dir.path(), "s1"));

        // The receipt is written but the session can't be listed: the
        // receipt is removed again and the handoff cancelled.
        let dir = tempfile::tempdir().unwrap();
        let repo = recorded(dir.path(), "s1");
        std::fs::create_dir_all(dir.path().join(".context")).unwrap();
        std::fs::write(handed_off_path(dir.path()), "not json").unwrap();
        let err = run(dir.path(), Some("codex"), None, None, None, false).unwrap_err().to_string();
        assert!(err.contains("so the handoff was cancelled") && err.contains("unreadable"), "{err}");
        assert!(read_pending(dir.path()).is_none(), "the receipt it wrote is gone");
        assert!(agentops_mcp::open_store(dir.path()).unwrap().open_handoff_from(&repo, "s1").unwrap().is_none());
    }

    #[test]
    fn the_router_binds_a_receipt_itself_and_finds_a_sessions_open_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let repo = recorded(dir.path(), "s1");
        let t = Duration::from_secs(5);
        assert_eq!(open_handoff_of(dir.path(), t, "s1").unwrap(), None);
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        let done = agentops_mcp::handoff::hand_off_as(store.as_ref(), &repo, "s1", "claude-code", "codex", None, None, agentops_graph::HandoffTrigger::Quota).unwrap();
        drop(store);
        let open = open_handoff_of(dir.path(), t, "s1").unwrap().unwrap();
        assert_eq!((open.receipt_id, open.to_agent.as_str(), open.to_session.as_deref()), (done.receipt.receipt_id, "codex", None));
        let id = done.receipt.receipt_id;
        assert!(matches!(receive_receipt(dir.path(), t, id, "s2", "codex", &done.receipt.content_hash).unwrap(), Received::Guide(g) if g == done.guide));
        assert!(matches!(receive_receipt(dir.path(), t, id, "s2", "codex", &done.receipt.content_hash).unwrap(), Received::Guide(_)), "the taker can present it again");
        assert!(matches!(receive_receipt(dir.path(), t, id, "s3", "codex", &done.receipt.content_hash).unwrap(), Received::Refused(e) if e.contains("already taken")));
        assert_eq!(open_handoff_of(dir.path(), t, "s1").unwrap().unwrap().to_session.as_deref(), Some("s2"));
    }

    #[test]
    fn a_cancel_still_cancels_when_the_list_is_unreadable() {
        let dir = tempfile::tempdir().unwrap();
        let repo = recorded(dir.path(), "s1");
        run(dir.path(), Some("codex"), None, None, None, false).unwrap();
        std::fs::write(handed_off_path(dir.path()), "not json").unwrap();
        run(dir.path(), None, None, None, None, true).unwrap();
        assert!(read_pending(dir.path()).is_none(), "the receipt is done");
        assert!(agentops_mcp::open_store(dir.path()).unwrap().open_handoff_from(&repo, "s1").unwrap().is_none(), "and cancelled");
        let err = run(dir.path(), None, None, None, None, true).unwrap_err().to_string();
        assert!(err.contains("only the receiving session can return the task"), "the no-receipt message: {err}");
    }
}
