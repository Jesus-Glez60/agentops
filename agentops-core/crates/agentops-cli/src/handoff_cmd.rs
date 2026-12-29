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
    write_atomic(&pending_path(path), serde_json::to_string_pretty(pending)?.as_bytes())
}

/// Writes `bytes` to `dest` whole or not at all: a torn receipt would read
/// as none, and `--cancel` couldn't find it. Mode 0644, as `fs::write`
/// leaves it under the usual umask.
pub(crate) fn write_atomic(dest: &Path, bytes: &[u8]) -> Result<()> {
    use std::io::Write;
    use std::os::unix::fs::PermissionsExt;
    let mut tmp = tempfile::NamedTempFile::new_in(dest.parent().context("no parent directory")?)?;
    tmp.write_all(bytes)?;
    tmp.as_file().sync_all()?;
    tmp.as_file().set_permissions(std::fs::Permissions::from_mode(0o644))?;
    tmp.persist(dest)?;
    Ok(())
}

/// Whether a failed handoff call may still have been recorded: the reply
/// was lost on the way back. A refusal ("already handed off", an HTTP
/// status) wasn't recorded and is never adopted; a local store either
/// recorded it or refused it.
pub(crate) fn lost_reply(e: &anyhow::Error, remote: bool) -> bool {
    // remote_send_within reports any HTTP status as "… returned NNN".
    remote && !format!("{e:#}").contains(" returned ")
}

/// After a lost reply, the unbound handoff `session` gave to `to`, if the
/// server recorded it.
pub(crate) fn recover_lost_reply(open: Option<OpenHandoff>, session: &str, to: &str) -> Option<agentops_mcp::handoff::Receipt> {
    open.filter(|o| o.to_session.is_none() && o.to_agent == to).map(|o| agentops_mcp::handoff::Receipt { receipt_id: o.receipt_id, content_hash: o.content_hash, from_session: session.to_string(), to_agent: o.to_agent, llm_fields: false })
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

/// A running phase's starting handoff to `to` (SPM2 2.1), built from its
/// contract on the server this checkout is connected to, or in its local
/// store. The worker binds it with `receive_receipt`. No LLM call.
#[allow(dead_code)] // The plan executor (SPM2 2.3) calls it; until then only tests do.
pub(crate) fn hand_off_phase_here(path: &Path, plan_id: i64, phase_id: i64, to: &str) -> Result<agentops_mcp::handoff::HandedOff> {
    let reply: Value = match read_remote_marker(path) {
        Some(m) => remote_send_within(&m, &format!("plans/{plan_id}/phases/{phase_id}/handoff"), Some(&json!({ "to_agent": to })), TIMEOUT)?,
        None => serde_json::to_value(agentops_mcp::handoff::hand_off_phase(agentops_mcp::open_store(path)?.as_ref(), &agentops_mcp::repo_name(path), plan_id, phase_id, to)?)?,
    };
    serde_json::from_value(reply).context("reading the plan handoff reply")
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

/// `--cancel --session <id>` with no receipt for it here: the session's
/// open handoff, found on the server (or the local store), is cancelled
/// while unbound. The session is named, never guessed: the last-session
/// file moves with every prompt.
fn cancel_on_server(path: &Path, session: &str) -> Result<()> {
    let open = open_handoff_of(path, TIMEOUT, session)?.with_context(|| format!("session {session} has no open handoff"))?;
    if let Some(to_session) = &open.to_session {
        anyhow::bail!("receipt {} is bound to {} session {to_session}; only that session can return the task", open.receipt_id, open.to_agent);
    }
    eprintln!("Cancelling receipt {} (session {session} to {}).", open.receipt_id, open.to_agent);
    let reply = cancel_receipt(path, TIMEOUT, open.receipt_id)?;
    println!("{}", reply.message());
    if reply.still_refused.is_none() {
        if let Err(e) = mark_handed_off(path, session, false) {
            eprintln!("Warning: couldn't take session {session} off the handed-off list: {e:#}");
        }
    }
    Ok(())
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
        Err(e2) => format!("{lead}, and cancelling it failed too ({e2:#}). Until it lapses in {hours} hours, AgentOps write tools called with session {s}'s id are refused; other tools here run. `agentops handoff --cancel --session {s}` cancels it through the server."),
    })
}

pub(crate) fn run(path: &Path, to: Option<&str>, session: Option<&str>, from: Option<&str>, reason: Option<&str>, cancel: bool) -> Result<()> {
    if cancel {
        let Some(pending) = read_pending(path).filter(|p| session.is_none_or(|s| s == p.from_session)) else {
            return match session {
                Some(s) => cancel_on_server(path, s),
                None => anyhow::bail!("No pending receipt in {}: no handoff was made from this checkout, or the receiving session already took it. If a receiving session took it, the handing session stays denied here, and only the receiving session can return the task. If a handoff here couldn't be kept, `agentops handoff --cancel --session <id>` cancels it through the server.", pending_path(path).display()),
            };
        };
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
    let pending = match hand_off_here(path, &session, &from, to, reason, agentops_graph::HandoffTrigger::Manual) {
        Ok(done) => {
            let pending = keep_handoff(path, &done.receipt, TIMEOUT).map_err(anyhow::Error::msg)?;
            println!("{}", done.guide);
            if !done.receipt.llm_fields {
                eprintln!("Warning: no LLM filled rejected approaches, constraints and blockers; the guide says so.");
            }
            pending
        }
        Err(e) => {
            let recovered = if lost_reply(&e, read_remote_marker(path).is_some()) { recover_lost_reply(open_handoff_of(path, TIMEOUT, &session).ok().flatten(), &session, to) } else { None };
            let Some(receipt) = recovered else {
                return Err(e.context(format!("if the server recorded the handoff anyway, `agentops handoff --cancel --session {session}` cancels it; untaken, it lapses after {} hours", agentops_graph::HANDOFF_TTL_HOURS)));
            };
            eprintln!("The handoff reply was lost ({e:#}), but the server recorded it; its guide reaches the receiving session when it takes the receipt.");
            keep_handoff(path, &receipt, TIMEOUT).map_err(anyhow::Error::msg)?
        }
    };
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

    /// SPM2 2.1: `receive_receipt` binds a plan handoff's receipt the way it
    /// binds a session handoff's (the test above): the guide for the named
    /// agent, again for the same session, refused for another.
    #[test]
    fn the_router_binds_a_plan_handoffs_receipt_like_a_session_handoffs() {
        use agentops_graph::PhaseStatus;
        let dir = tempfile::tempdir().unwrap();
        let t = Duration::from_secs(5);
        let repo = agentops_mcp::repo_name(dir.path());
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        let contract = json!({ "goal": "build the plan handoff", "done_when": [{ "item": "a worker can receive it", "proof": "this test" }], "owned_paths": ["src/a.rs"], "risk": "low" });
        let plan = agentops_mcp::plans::create(store.as_ref(), &repo, &json!({ "title": "P", "milestones": [{ "title": "M", "phases": [{ "title": "a", "contract": contract }] }] })).unwrap();
        let (m, phase) = (&plan.milestones[0], plan.milestones[0].phases[0].id);
        agentops_mcp::plans::approve(store.as_ref(), &repo, plan.id, &[(m.id, m.rev)], "me", None, &agentops_mcp::plans::render(&plan, None)).unwrap();
        drop(store);
        let err = format!("{:#}", hand_off_phase_here(dir.path(), plan.id, phase, "codex").unwrap_err());
        assert!(err.contains("only for a running phase"), "pending: {err}");
        agentops_mcp::plans::move_phase(agentops_mcp::open_store(dir.path()).unwrap().as_ref(), &repo, phase, PhaseStatus::Running, None, &Default::default()).unwrap();

        let done = hand_off_phase_here(dir.path(), plan.id, phase, "codex").unwrap();
        assert!(done.guide.contains("| a worker can receive it | this test |"), "{}", done.guide);
        let id = done.receipt.receipt_id;
        assert!(matches!(receive_receipt(dir.path(), t, id, "w1", "claude-code", &done.receipt.content_hash).unwrap(), Received::Refused(e) if e.contains("issued to codex")));
        assert!(matches!(receive_receipt(dir.path(), t, id, "w1", "codex", &done.receipt.content_hash).unwrap(), Received::Guide(g) if g == done.guide));
        assert!(matches!(receive_receipt(dir.path(), t, id, "w1", "codex", &done.receipt.content_hash).unwrap(), Received::Guide(_)), "the taker can present it again");
        assert!(matches!(receive_receipt(dir.path(), t, id, "w2", "codex", &done.receipt.content_hash).unwrap(), Received::Refused(e) if e.contains("already taken")));
        assert_eq!(open_handoff_of(dir.path(), t, &done.receipt.from_session).unwrap().unwrap().to_session.as_deref(), Some("w1"));
    }

    /// The remote path posts to the plan handoff route and reads its reply.
    #[test]
    fn a_remote_plan_handoff_posts_to_the_phase_route() {
        let dir = tempfile::tempdir().unwrap();
        let reply = json!({ "receipt": { "receipt_id": 7, "content_hash": "abc", "from_session": "plan:3:p4:1", "to_agent": "codex", "llm_fields": false }, "guide": "# Plan handoff" });
        let (url, server) = script_server(vec![Some(reply)]);
        std::fs::create_dir_all(dir.path().join(".context")).unwrap();
        std::fs::write(crate::remote_marker::remote_marker_path(dir.path()), json!({ "server_url": url, "connection_id": "conn-1", "api_key": "k" }).to_string()).unwrap();
        let done = hand_off_phase_here(dir.path(), 3, 4, "codex").unwrap();
        assert_eq!((done.receipt.receipt_id, done.guide.as_str()), (7, "# Plan handoff"));
        assert!(server.join().unwrap()[0].starts_with("POST /repos/conn-1/plans/3/phases/4/handoff "));
    }

    #[test]
    fn only_a_remote_reply_lost_in_transport_is_recovered_and_only_as_the_unbound_handoff_it_asked_for() {
        let transport = anyhow::anyhow!("connection reset").context("calling POST http://x/repos/c/sessions/handoff");
        let refused = anyhow::anyhow!("POST http://x/repos/c/sessions/handoff returned 500: session s1 is already handed off to codex (receipt 7)");
        assert!(lost_reply(&transport, true));
        assert!(!lost_reply(&refused, true), "an HTTP status is a reply");
        assert!(!lost_reply(&transport, false), "a local store recorded it or refused it");
        let open = |to_session: Option<&str>, to: &str| Some(OpenHandoff { receipt_id: 7, content_hash: "h".into(), to_agent: to.into(), to_session: to_session.map(String::from) });
        assert_eq!(recover_lost_reply(open(None, "codex"), "s1", "codex").map(|r| (r.receipt_id, r.from_session)), Some((7, "s1".into())));
        assert_eq!(recover_lost_reply(open(Some("s2"), "codex"), "s1", "codex"), None, "a bound handoff isn't this one");
        assert_eq!(recover_lost_reply(open(None, "claude-code"), "s1", "codex"), None, "nor one to another agent");
        assert_eq!(recover_lost_reply(None, "s1", "codex"), None);
    }

    #[test]
    fn a_second_handoff_of_an_open_session_is_refused_never_adopted() {
        let dir = tempfile::tempdir().unwrap();
        recorded(dir.path(), "s1");
        run(dir.path(), Some("codex"), None, None, None, false).unwrap();
        let first = read_pending(dir.path()).unwrap().receipt_id;
        std::fs::remove_file(pending_path(dir.path())).unwrap();
        let err = format!("{:#}", run(dir.path(), Some("codex"), None, None, None, false).unwrap_err());
        assert!(err.contains("already handed off") && err.contains("--cancel --session s1"), "{err}");
        assert!(read_pending(dir.path()).is_none(), "receipt {first} wasn't adopted");
    }

    #[test]
    fn cancel_with_a_session_and_no_receipt_here_cancels_through_the_store_and_refuses_a_bound_one() {
        let dir = tempfile::tempdir().unwrap();
        let repo = recorded(dir.path(), "s1");
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        let done = agentops_mcp::handoff::hand_off(store.as_ref(), &repo, "s1", "claude-code", "codex", None, None).unwrap();
        drop(store);
        mark_handed_off(dir.path(), "s1", true).unwrap();
        let err = run(dir.path(), None, None, None, None, true).unwrap_err().to_string();
        assert!(err.contains("--cancel --session <id>"), "a bare --cancel never guesses: {err}");
        run(dir.path(), None, Some("s1"), None, None, true).unwrap();
        assert!(agentops_mcp::open_store(dir.path()).unwrap().open_handoff_from(&repo, "s1").unwrap().is_none(), "cancelled");
        assert!(!is_handed_off(dir.path(), "s1"), "and off the list");
        let err = run(dir.path(), None, Some("s1"), None, None, true).unwrap_err().to_string();
        assert!(err.contains("no open handoff"), "{err}");

        let store = agentops_mcp::open_store(dir.path()).unwrap();
        let again = agentops_mcp::handoff::hand_off(store.as_ref(), &repo, "s1", "claude-code", "codex", None, None).unwrap();
        agentops_mcp::handoff::receive(store.as_ref(), &repo, "s2", "codex", again.receipt.receipt_id, &again.receipt.content_hash).unwrap();
        drop(store);
        let err = run(dir.path(), None, Some("s1"), None, None, true).unwrap_err().to_string();
        assert!(err.contains("bound to codex session s2"), "{err}");
        assert_ne!(done.receipt.receipt_id, again.receipt.receipt_id);
    }

    /// Serves one scripted reply per connection (`None` hangs up without
    /// one, a lost reply) and returns each request's first line.
    fn script_server(replies: Vec<Option<Value>>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let mut seen = Vec::new();
            for reply in replies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = vec![0u8; 65536];
                let mut req = String::new();
                loop {
                    let n = stream.read(&mut buf).unwrap();
                    req.push_str(&String::from_utf8_lossy(&buf[..n]));
                    if n == 0 || (req.contains("\r\n\r\n") && (req.starts_with("GET") || req.trim_end().ends_with('}'))) {
                        break;
                    }
                }
                seen.push(req.lines().next().unwrap_or_default().to_string());
                if let Some(body) = reply {
                    let body = body.to_string();
                    write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).unwrap();
                }
            }
            seen
        });
        (url, server)
    }

    #[test]
    fn a_lost_remote_reply_is_kept_and_then_cancelled_through_the_server() {
        let dir = tempfile::tempdir().unwrap();
        record_last_session(dir.path(), "s1", "claude-code").unwrap();
        let open = json!({ "handoff": { "receipt_id": 42, "content_hash": "abcdef0123456789", "from_agent": "claude-code", "to_agent": "codex", "to_session": null, "trigger": "manual", "created_at": "now" } });
        let cancelled = json!({ "receipt_id": 42, "state": "cancelled", "from_session": "s1", "still_refused": null });
        let (url, server) = script_server(vec![None, Some(open.clone()), Some(open), Some(cancelled)]);
        std::fs::write(crate::remote_marker::remote_marker_path(dir.path()), json!({ "server_url": url, "connection_id": "conn-1", "api_key": "k" }).to_string()).unwrap();

        run(dir.path(), Some("codex"), None, None, None, false).unwrap();
        assert_eq!(read_pending(dir.path()).map(|p| p.receipt_id), Some(42), "the recorded handoff is kept");
        assert!(is_handed_off(dir.path(), "s1"));
        std::fs::remove_file(pending_path(dir.path())).unwrap();
        run(dir.path(), None, Some("s1"), None, None, true).unwrap();
        assert!(!is_handed_off(dir.path(), "s1"));
        let seen = server.join().unwrap();
        assert!(seen[0].starts_with("POST /repos/conn-1/sessions/handoff ") && seen[1].starts_with("GET /repos/conn-1/sessions/s1/handoff ") && seen[3].starts_with("POST /repos/conn-1/sessions/handoff/42/cancel "), "{seen:?}");
    }

    #[test]
    fn the_pending_receipt_is_written_whole_with_no_temp_file_left() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        recorded(dir.path(), "s1");
        run(dir.path(), Some("codex"), None, None, None, false).unwrap();
        let names: Vec<_> = std::fs::read_dir(dir.path().join(".context")).unwrap().map(|e| e.unwrap().file_name().into_string().unwrap()).collect();
        assert!(names.iter().all(|n| !n.starts_with(".tmp")), "{names:?}");
        assert_eq!(std::fs::metadata(pending_path(dir.path())).unwrap().permissions().mode() & 0o777, 0o644);
        assert!(read_pending(dir.path()).is_some());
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
