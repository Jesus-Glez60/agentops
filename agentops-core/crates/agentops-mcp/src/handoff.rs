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
/// activity.
pub fn hand_off(store: &dyn GraphStore, repo: &str, from_session: &str, from_agent: &str, to_agent: &str, reason: Option<&str>, llm: Option<&LlmConfig>) -> Result<HandedOff> {
    let unknown = |a: &str| anyhow!("unknown agent {a:?}: expected {CLAUDE_CODE_AGENT} or {CODEX_AGENT}");
    let (from, to) = (known_agent(from_agent).ok_or_else(|| unknown(from_agent))?, known_agent(to_agent).ok_or_else(|| unknown(to_agent))?);
    if let Some(open) = store.open_handoff_from(repo, from_session)? {
        anyhow::bail!("session {from_session} is already handed off to {} (receipt {})", open.to_agent, open.receipt_id);
    }
    let guide = crate::session_guide::build(store, repo, from_session)?;
    anyhow::ensure!(!guide.is_empty(), "session {from_session} has no recorded activity to hand off");
    let intents: Vec<String> = store.session_events(repo, from_session)?.into_iter().filter(|e| e.event_kind == "user_intent").map(|e| e.description).collect();
    let fields = match llm {
        Some(config) => Some(agentops_llm::summarize_handoff(config, &guide, &intents).ok().and_then(|(fields, _)| fields)),
        None => None,
    };
    let text = agentops_security::redact(&render(from, from_session, reason, &guide, fields.as_ref())).text;
    let receipt_id = store.add_node(NewNode { kind: NodeKind::ToolOutput, repo: repo.to_string(), path: Some(format!("handoff:{from_session}")), name: Some(format!("handoff to {to}")), container: None, start_line: None, end_line: None, content: Some(text.clone()) })?;
    let receipt = Receipt { receipt_id, content_hash: agentops_security::api_key::sha256_hex(text.as_bytes()), from_session: from_session.to_string(), to_agent: to.to_string(), llm_fields: matches!(fields, Some(Some(_))) };
    store.record_handoff(repo, &Handoff { receipt_id, from_session: from_session.to_string(), from_agent: from.to_string(), to_agent: to.to_string(), to_session: None, content_hash: receipt.content_hash.clone(), reason: reason.map(String::from), llm_fields: receipt.llm_fields, created_at: String::new(), cancelled: false })?;
    store.record_session_event(repo, from_session, "handoff", &format!("handed off to {to} (receipt {receipt_id})"), Some(receipt_id), "handoff")?;
    Ok(HandedOff { receipt, guide: text })
}

/// Cancels an unbound handoff, so the outgoing session can write again.
/// Refused once the incoming session has bound it.
pub fn cancel(store: &dyn GraphStore, repo: &str, receipt_id: i64) -> Result<()> {
    anyhow::ensure!(store.cancel_handoff(repo, receipt_id)?, "receipt {receipt_id} isn't an open, unbound handoff: it is bound, cancelled, expired or unknown");
    Ok(())
}

/// The frozen text: who handed off and why, the guide, then the LLM's
/// three lists, or a line saying why they are missing. `fields` is `None`
/// with no key, `Some(None)` when the call failed or couldn't be read.
fn render(from: &str, from_session: &str, reason: Option<&str>, guide: &str, fields: Option<&Option<HandoffFields>>) -> String {
    let mut out = format!("# Handoff from {from}, session {from_session}\n\n");
    if let Some(reason) = reason {
        out += &format!("Reason: {reason}\n\n");
    }
    out += guide.trim_end();
    out += "\n\n";
    match fields {
        Some(Some(f)) => {
            for (heading, items) in [("Rejected approaches", &f.rejected_approaches), ("Constraints", &f.constraints), ("Blockers", &f.blockers)] {
                let list = if items.is_empty() { "- none recorded".to_string() } else { items.iter().map(|i| format!("- {i}")).collect::<Vec<_>>().join("\n") };
                out += &format!("## {heading}\n{list}\n\n");
            }
        }
        Some(None) => out += "Rejected approaches, constraints and blockers: not recorded (the LLM call failed).\n",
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
}
