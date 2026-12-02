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

/// What the deny depends on: the hook asks the server, and a hook that
/// can't get an answer lets the call through (`hook_capture`).
pub(crate) const FAIL_OPEN: &str = "The deny needs the AgentOps server: on a network error, a timeout (3 s) or an error reply, tool calls go through. It's a coordination lock, not a security boundary.";

/// One handoff makes at most one LLM call.
const TIMEOUT: Duration = Duration::from_secs(120);

/// The session the hooks last saw in this checkout, and its agent.
#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub(crate) struct LastSession {
    pub(crate) session_id: String,
    pub(crate) agent: String,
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

fn last_session_path(path: &Path) -> PathBuf {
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

/// A list that exists but doesn't parse counts every session as listed:
/// forwarding a call costs a round trip, missing a deny costs the lock.
pub(crate) fn is_handed_off(path: &Path, session: &str) -> bool {
    std::fs::read_to_string(handed_off_path(path)).ok().is_some_and(|s| serde_json::from_str::<Vec<String>>(&s).map_or(true, |l| l.iter().any(|s| s == session)))
}

pub(crate) fn mark_handed_off(path: &Path, session: &str, handed_off: bool) -> Result<()> {
    let mut list: Vec<String> = std::fs::read_to_string(handed_off_path(path)).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default();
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
    read_pending(path).filter(|p| p.from_session != from_session && crate::recall_eval::unix_secs().saturating_sub(p.created_at) < u64::from(agentops_graph::HANDOFF_TTL_HOURS) * 3600)
}

fn pending_conflict(p: &PendingReceipt) -> String {
    format!("receipt {} from session {} is still pending in this checkout, and only one fits: cancel it (`{}`) or let a {} session take it first", p.receipt_id, p.from_session, agentops_mcp::hooks::CANCEL_COMMAND, p.to_agent)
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


pub(crate) fn run(path: &Path, to: Option<&str>, session: Option<&str>, from: Option<&str>, reason: Option<&str>, cancel: bool) -> Result<()> {
    let marker = read_remote_marker(path);
    if cancel {
        let pending = read_pending(path).with_context(|| format!("No pending receipt in {}: no handoff was made from this checkout, or the receiving session already took it; a refused session can't look, so check from the receiving session or another one.", pending_path(path).display()))?;
        let reply: agentops_mcp::handoff::CancelReply = match &marker {
            Some(m) => serde_json::from_value(remote_send_within(m, &format!("sessions/handoff/{}/cancel", pending.receipt_id), Some(&json!({})), TIMEOUT)?).context("reading the cancel reply")?,
            None => agentops_mcp::handoff::cancel(agentops_mcp::open_store(path)?.as_ref(), &agentops_mcp::repo_name(path), pending.receipt_id)?,
        };
        // Whatever the state, this receipt is done here; the session stays
        // listed only while the server still refuses it.
        std::fs::remove_file(pending_path(path))?;
        if reply.still_refused.is_none() {
            mark_handed_off(path, &pending.from_session, false)?;
        }
        println!("{}", reply.message());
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
    // Checked before the server records anything, so a refusal leaves no
    // handoff behind that this checkout couldn't cancel.
    if let Some(other) = pending_from_another(path, &session) {
        anyhow::bail!("Can't hand off session {session}: {}.", pending_conflict(&other));
    }
    eprintln!("Handing off {from} session {session} to {to}.");
    let reply: Value = match &marker {
        Some(m) => remote_send_within(m, "sessions/handoff", Some(&json!({ "session_id": session, "to_agent": to, "from_agent": from, "reason": reason })), TIMEOUT)?,
        None => {
            let store = agentops_mcp::open_store(path)?;
            let config = agentops_llm::LlmConfig::from_env().ok();
            serde_json::to_value(agentops_mcp::handoff::hand_off(store.as_ref(), &agentops_mcp::repo_name(path), &session, &from, to, reason, config.as_ref())?)?
        }
    };
    let done: agentops_mcp::handoff::HandedOff = serde_json::from_value(reply).context("reading the handoff reply")?;
    mark_handed_off(path, &done.receipt.from_session, true)?;
    let pending = PendingReceipt::from(&done.receipt);
    write_pending(path, &pending)?;
    println!("{}", done.guide);
    if !done.receipt.llm_fields {
        eprintln!("Warning: no LLM filled rejected approaches, constraints and blockers; the guide says so.");
    }
    eprintln!("Receipt {} ({}). The first {to} session started in this checkout takes it.", pending.receipt_id, &pending.content_hash[..12]);
    eprintln!("From now on every tool call of session {} is denied in this checkout (not a worktree or second clone), except `{}`.", pending.from_session, agentops_mcp::hooks::CANCEL_COMMAND);
    eprintln!("That command undoes it until then; untaken, it lapses after {} hours.", agentops_graph::HANDOFF_TTL_HOURS);
    eprintln!("{FAIL_OPEN}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_local_handoff_uses_the_last_session_and_leaves_a_pending_receipt_that_cancel_removes() {
        let dir = tempfile::tempdir().unwrap();
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        let repo = agentops_mcp::repo_name(dir.path());
        store.record_session_event(&repo, "s1", "UserPromptSubmit", "migrate the ledger", None, "user_intent").unwrap();
        drop(store);
        assert!(run(dir.path(), Some("codex"), None, None, None, false).is_err(), "no session recorded yet");
        record_last_session(dir.path(), "s1", "claude-code").unwrap();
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
    }
}
