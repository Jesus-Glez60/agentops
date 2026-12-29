//! The approval gate's local state (ADR 0059): whether the gate is on in
//! this checkout, and each session's approved plan. Both live in
//! `.context/`, so `hook-capture` decides without a server call. The plan
//! cache is the authority; the Decision note written alongside it is the
//! audit trail, and losing it never opens or closes the gate.

use std::path::{Path, PathBuf};
use std::time::Duration;

use agentops_mcp::gate::Scope;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::handoff_cmd::write_atomic;
use crate::remote_marker::read_remote_marker;

/// The approval note is written inside a hook, so it gets a short leash.
const RECORD_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct GateState {
    pub(crate) enabled: bool,
    pub(crate) reason: String,
    pub(crate) actor: String,
    pub(crate) set_at: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub(crate) struct ApprovedPlan {
    pub(crate) plan: String,
    pub(crate) scope: Scope,
    pub(crate) approved_at: u64,
    pub(crate) permission_mode: Option<String>,
}

pub(crate) fn gate_path(root: &Path) -> PathBuf {
    root.join(".context").join("agentops-gate.json")
}

fn plans_dir(root: &Path) -> PathBuf {
    root.join(".context").join("agentops-plans")
}

/// The gate's state: `None` when there's no file (the gate is off), an
/// error when the file can't be read or parsed (the hook then fails closed).
pub(crate) fn read_gate(root: &Path) -> Result<Option<GateState>> {
    read_json(&gate_path(root))
}

/// Whether the gate is on here; an unreadable file counts as on.
pub(crate) fn gate_on(root: &Path) -> bool {
    read_gate(root).map_or(true, |g| g.is_some_and(|g| g.enabled))
}

pub(crate) fn write_gate(root: &Path, state: &GateState) -> Result<()> {
    std::fs::create_dir_all(root.join(".context"))?;
    write_atomic(&gate_path(root), &serde_json::to_vec_pretty(state)?)
}

/// Session ids name files, so only Claude Code's own shape is accepted.
pub(crate) fn valid_session(session: &str) -> bool {
    !session.is_empty() && session.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

fn plan_path(root: &Path, session: &str) -> Result<PathBuf> {
    anyhow::ensure!(valid_session(session), "invalid session id {session:?}");
    Ok(plans_dir(root).join(format!("{session}.json")))
}

/// The session's approved plan: `None` when none was approved, an error
/// when the file can't be read or parsed.
pub(crate) fn read_plan(root: &Path, session: &str) -> Result<Option<ApprovedPlan>> {
    read_json(&plan_path(root, session)?)
}

/// Replaces the session's plan: an amended plan is presented whole.
pub(crate) fn write_plan(root: &Path, session: &str, plan: &ApprovedPlan) -> Result<()> {
    let path = plan_path(root, session)?;
    std::fs::create_dir_all(plans_dir(root))?;
    write_atomic(&path, &serde_json::to_vec_pretty(plan)?)
}

/// Grants a router worker session an approved plan whose Scope is its
/// phase's owned paths (ADR 0061's worker-scope trust grant): the session
/// may edit those files, and under those directories, new files included;
/// an edit anywhere else is denied, not passed as drift. The paths go
/// through the contract's path rule, so an absolute path, the whole repo,
/// one outside it or one in the gate's own directories is refused and
/// nothing is written. Replaces any plan the session had.
#[allow(dead_code)] // The plan executor (SPM2 2.3) calls it; until then only tests do.
pub(crate) fn grant_worker_scope(root: &Path, session_id: &str, owned_paths: &[String]) -> Result<()> {
    let paths = owned_paths.iter().map(|p| agentops_mcp::plans::contract_path(p).map_err(anyhow::Error::msg)).collect::<Result<Vec<_>>>()?;
    anyhow::ensure!(!paths.is_empty(), "a worker scope needs at least one owned path");
    let plan = format!("# Worker scope for session {session_id}\n\nGranted by the plan executor from the phase's owned paths (ADR 0061).\n\n## Scope\n{}\n", paths.iter().map(|p| format!("- {p}")).collect::<Vec<_>>().join("\n"));
    let scope = Scope { paths, owned_only: true, ..Scope::default() };
    write_plan(root, session_id, &ApprovedPlan { plan, scope, approved_at: crate::recall_eval::unix_secs(), permission_mode: None })
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map(Some).with_context(|| format!("{} is unreadable; delete it or rewrite it with `agentops gate on|off`", path.display())),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
    }
}

/// Each checkpoint stop, one JSON line: how often the gate asks, so its
/// prompt rate can be watched (ADR 0059). Local only, like the rest of
/// the gate's state.
fn log_path(root: &Path) -> PathBuf {
    root.join(".context").join("agentops-gate-log.jsonl")
}

/// Appends one gated decision to the log; a drift line also carries its
/// key and reason (redacted, at most 200 characters), so doctor can name
/// what drifts. Best effort: a log that can't be written never changes a
/// decision. recall-eval runs aren't counted.
pub(crate) fn log_stop(root: &Path, session: &str, tool: &str, decision: &str, drift: Option<(&str, &str)>) {
    if session.starts_with(agentops_graph::EVAL_SESSION_PREFIX) {
        return;
    }
    let mut line = json!({ "at": crate::recall_eval::unix_secs(), "session": session, "tool": tool, "decision": decision });
    if let Some((key, reason)) = drift {
        line["key"] = json!(agentops_security::redact(key).text);
        line["reason"] = json!(agentops_security::redact(reason).text.chars().take(200).collect::<String>());
    }
    let line = line.to_string();
    let _ = std::fs::OpenOptions::new().create(true).append(true).open(log_path(root)).and_then(|mut f| std::io::Write::write_all(&mut f, format!("{line}\n").as_bytes()));
}

/// What the gate decided since some time: every gated call, and how many
/// stopped at an ask or a deny.
#[derive(Debug, Default, PartialEq)]
pub(crate) struct Stops {
    pub(crate) calls: usize,
    pub(crate) asks: usize,
    pub(crate) denies: usize,
    /// Allowed under an accepted plan but outside its Scope.
    pub(crate) drift: usize,
    /// The most frequent drift keys, at most 3: count descending, then key.
    /// A drift line written before keys existed counts above, not here.
    pub(crate) top_drift: Vec<(String, usize)>,
}

/// The log's decisions since `since` (unix seconds).
pub(crate) fn stops_since(root: &Path, since: u64) -> Stops {
    let text = std::fs::read_to_string(log_path(root)).unwrap_or_default();
    // Test runs feed the hook made-up sessions; they aren't real use.
    let synthetic = |v: &serde_json::Value| v["session"].as_str().is_some_and(|s| [agentops_graph::EVAL_SESSION_PREFIX, "replay-", "live-check-"].iter().any(|p| s.starts_with(p)));
    let recent = text.lines().filter_map(|l| serde_json::from_str::<serde_json::Value>(l).ok()).filter(|v| v["at"].as_u64().is_some_and(|t| t >= since) && !synthetic(v));
    let mut keys: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
    let mut stops = recent.fold(Stops::default(), |mut s, v| {
        s.calls += 1;
        match v["decision"].as_str() {
            Some("ask") => s.asks += 1,
            Some("deny") => s.denies += 1,
            Some("drift") => {
                s.drift += 1;
                if let Some(key) = v["key"].as_str().filter(|k| !k.is_empty()) {
                    *keys.entry(key.to_string()).or_default() += 1;
                }
            }
            _ => {}
        }
        s
    });
    let mut top: Vec<(String, usize)> = keys.into_iter().collect();
    top.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    top.truncate(3);
    stops.top_drift = top;
    stops
}

/// Who is at this machine, for the record.
pub(crate) fn actor() -> String {
    std::env::var("USER").unwrap_or_else(|_| "unknown".into())
}

/// Writes a never-recalled Decision note tagged `approval-gate`: through the
/// server's `add_note` for a remote repo (with the session, so
/// `get_session` shows it), else into the local graph. Returns the note's
/// node id when the reply carries one, so a plan can link it.
pub(crate) fn record_decision(root: &Path, session: Option<&str>, title: &str, body: &str) -> Result<Option<i64>> {
    if let Some(marker) = read_remote_marker(root) {
        let mut args = json!({ "path": marker.connection_id, "title": title, "body": body, "note_type": "decision", "memory_class": "progress", "tags": ["approval-gate"] });
        if let Some(session) = session {
            args["session_id"] = json!(session);
        }
        let reply = crate::mcp_client::call_tool_within(&marker.server_url, &marker.api_key, "add_note", args, Some(RECORD_TIMEOUT))?;
        anyhow::ensure!(reply.contains("\"written\":true") || reply.contains("\"already_exists\":true"), "the server didn't write it: {}", reply.lines().next().unwrap_or_default());
        // add_note's last line is `result: {json}` with the node id.
        let result = reply.lines().rev().find_map(|l| l.strip_prefix("result: ")).and_then(|j| serde_json::from_str::<serde_json::Value>(j).ok());
        return Ok(result.and_then(|r| r["node_id"].as_i64()));
    }
    let tags = vec!["approval-gate".to_string()];
    let written = agentops_mcp::add_note(root, title, body, Some(agentops_notes::NoteType::Decision), &tags, None, false)?;
    let node_id = written.node_id.context("the note wasn't written")?;
    agentops_mcp::apply_memory_class(root, node_id, title, Some((agentops_graph::MemoryClass::Progress, None)), &[])?;
    Ok(Some(node_id))
}

/// Whether `root` has never been connected: no remote marker and no
/// AgentOps hook in its Claude settings. Not `is_connected`, which a
/// leftover `graph.db` or `AGENTOPS_DATABASE_URL` alone makes true.
pub(crate) fn never_connected(root: &Path) -> bool {
    let hooked = ["settings.json", "settings.local.json"].iter().any(|f| std::fs::read_to_string(root.join(".claude").join(f)).is_ok_and(|t| t.contains(crate::AGENTOPS_HOOK_COMMAND)));
    read_remote_marker(root).is_none() && !hooked
}

/// After a fresh connect that installed Claude Code hooks: the gate starts
/// on (ADR 0059). An existing gate file, an earlier `gate off` included,
/// is left alone.
pub(crate) fn default_on(root: &Path, fresh: bool, agents: &[String], with_hooks: bool) -> Result<()> {
    if !fresh || !with_hooks || !agents.iter().any(|a| a == "claude") || gate_path(root).exists() {
        return Ok(());
    }
    write_gate(root, &GateState { enabled: true, reason: "on by default for a new connect".into(), actor: "agentops connect".into(), set_at: crate::recall_eval::unix_secs() })?;
    println!("Approval gate: on. Under an accepted plan, Claude Code asks you only for approval-tier calls and logs other work outside `## Scope` as drift; with no plan it can't change anything. Turn it off with `agentops gate off --reason <why>`.");
    Ok(())
}

/// `agentops gate explain`: prints how the gate judges `command`, against
/// `session`'s accepted plan when given.
pub(crate) fn explain(root: &Path, command: &str, session: Option<&str>) -> Result<()> {
    let plan = match session {
        Some(s) => read_plan(root, s)?,
        None => None,
    };
    print!("{}", agentops_mcp::gate::explain(command, plan.as_ref().map(|p| &p.scope)));
    Ok(())
}

/// `agentops gate on|off`: switches the gate here and records who did it.
/// `off` always has a reason: clap requires `--reason` for it.
pub(crate) fn set(root: &Path, enabled: bool, reason: String) -> Result<()> {
    let state = GateState { enabled, reason: reason.clone(), actor: actor(), set_at: crate::recall_eval::unix_secs() };
    write_gate(root, &state)?;
    let word = if enabled { "on" } else { "off" };
    println!("approval gate: {word} in {}", root.display());
    let title = format!("Approval gate turned {word} by {}", state.actor);
    if let Err(e) = record_decision(root, None, &title, &format!("Reason: {reason}\nScope: this checkout ({})", root.display())) {
        println!("warning: the change took effect, but no audit note was written: {e:#}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_missing_gate_file_is_off_and_a_corrupt_one_is_an_error_that_counts_as_on() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_gate(dir.path()).unwrap(), None);
        assert!(!gate_on(dir.path()));
        std::fs::create_dir_all(dir.path().join(".context")).unwrap();
        std::fs::write(gate_path(dir.path()), "{not json").unwrap();
        assert!(read_gate(dir.path()).unwrap_err().to_string().contains("delete it"));
        assert!(gate_on(dir.path()));
        write_gate(dir.path(), &GateState { enabled: false, reason: "r".into(), actor: "a".into(), set_at: 1 }).unwrap();
        assert!(!gate_on(dir.path()));
    }

    #[test]
    fn plans_round_trip_per_session_and_a_crafted_session_id_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read_plan(dir.path(), "abc-1").unwrap(), None);
        let plan = ApprovedPlan { plan: "## Scope\n- src/a.rs".into(), scope: Scope::parse("## Scope\n- src/a.rs").unwrap(), approved_at: 5, permission_mode: Some("auto".into()) };
        write_plan(dir.path(), "abc-1", &plan).unwrap();
        assert_eq!(read_plan(dir.path(), "abc-1").unwrap(), Some(plan));
        assert_eq!(read_plan(dir.path(), "abc-2").unwrap(), None);
        for bad in ["", "../x", "a/b", "a.b"] {
            assert!(read_plan(dir.path(), bad).is_err(), "{bad:?}");
        }
    }

    /// SPM2 2.2 (ADR 0061): a granted worker scope lets the gate allow an
    /// Edit under an owned path (a new file under an owned directory too)
    /// and deny one outside it; a path the contract rule refuses grants
    /// nothing.
    #[test]
    fn a_granted_worker_scope_allows_edits_under_owned_paths_and_denies_the_rest() {
        use agentops_mcp::gate::{decide, Decision};
        let dir = tempfile::tempdir().unwrap();
        grant_worker_scope(dir.path(), "worker-1", &["src/plans.rs".into(), "./docs/adr".into()]).unwrap();
        let plan = read_plan(dir.path(), "worker-1").unwrap().unwrap();
        assert_eq!((plan.scope.paths.clone(), plan.scope.owned_only), (vec!["src/plans.rs".to_string(), "docs/adr".to_string()], true));
        let edit = |path: &str| decide("Edit", &json!({ "file_path": path }), Some(path), Some(&plan.scope), None, false);
        assert_eq!(edit("src/plans.rs"), Decision::Allow);
        assert_eq!(edit("docs/adr/0061-new.md"), Decision::Allow, "an owned directory covers a new file under it");
        for outside in ["src/other.rs", "docs/adr-index.md", "/etc/hosts"] {
            assert!(matches!(edit(outside), Decision::Deny(ref r) if r.contains("outside this phase's owned paths")), "{outside}: {:?}", edit(outside));
        }
        assert!(matches!(decide("Write", &json!({ "file_path": "src/new.rs" }), Some("src/new.rs"), Some(&plan.scope), None, true), Decision::Deny(_)), "a worker's subagent too");
        // An ordinary accepted plan still passes the same edit as drift.
        let ordinary = Scope::parse("## Scope\n- src/plans.rs").unwrap();
        assert!(matches!(decide("Edit", &json!({ "file_path": "src/other.rs" }), Some("src/other.rs"), Some(&ordinary), None, false), Decision::Drift(..)));

        for bad in ["/etc", ".", "../x", ".context/agentops-gate.json", ".Claude/settings.json"] {
            assert!(grant_worker_scope(dir.path(), "worker-2", &[bad.to_string()]).is_err(), "{bad}");
        }
        assert!(grant_worker_scope(dir.path(), "worker-2", &[]).is_err(), "no owned paths");
        assert!(grant_worker_scope(dir.path(), "a/b", &["src/a.rs".into()]).is_err(), "a crafted session id");
        assert_eq!(read_plan(dir.path(), "worker-2").unwrap(), None, "nothing written");
    }

    #[test]
    fn the_stop_log_counts_recent_asks_and_denies_and_skips_recall_eval() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".context")).unwrap();
        log_stop(dir.path(), "s1", "Bash", "ask", None);
        log_stop(dir.path(), "s1", "Edit", "deny", None);
        log_stop(dir.path(), "s1", "Bash", "ask", None);
        log_stop(dir.path(), "s1", "Read", "allow", None);
        log_stop(dir.path(), "s1", "Bash", "drift", None);
        log_stop(dir.path(), "recall-eval-1", "Bash", "ask", None);
        log_stop(dir.path(), "replay-noplan", "Bash", "deny", None);
        log_stop(dir.path(), "live-check-noplan", "Bash", "drift", Some(("curl", "x")));
        assert_eq!(stops_since(dir.path(), 0), Stops { calls: 5, asks: 2, denies: 1, drift: 1, top_drift: vec![] });
        assert_eq!(stops_since(dir.path(), u64::MAX), Stops::default());
    }

    /// Drift lines carry a key and a redacted, character-cut reason; doctor
    /// gets the top three keys, ties broken by key.
    #[test]
    fn drift_keys_rank_and_reasons_are_redacted_and_cut() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".context")).unwrap();
        for (key, n) in [("curl", 3), ("git commit", 2), ("redirect", 2), ("python3", 1)] {
            for _ in 0..n {
                log_stop(dir.path(), "s1", "Bash", "drift", Some((key, "`curl https://x` isn't covered")));
            }
        }
        log_stop(dir.path(), "s1", "Bash", "drift", None);
        let s = stops_since(dir.path(), 0);
        assert_eq!(s.drift, 9, "a line without a key still counts");
        assert_eq!(s.top_drift, vec![("curl".to_string(), 3), ("git commit".to_string(), 2), ("redirect".to_string(), 2)]);
        let secret = format!("curl -H 'Authorization: token {}' {}", "ghp_".to_string() + &"a".repeat(36), "é".repeat(300));
        log_stop(dir.path(), "s2", "Bash", "drift", Some(("curl", &secret)));
        let last = std::fs::read_to_string(log_path(dir.path())).unwrap().lines().last().unwrap().to_string();
        let v: serde_json::Value = serde_json::from_str(&last).unwrap();
        let reason = v["reason"].as_str().unwrap();
        assert!(!reason.contains("ghp_aaaa"), "{reason}");
        assert!(reason.chars().count() <= 200);
        assert_eq!(v["key"], "curl");
        // The key is redacted too: it's built from the command's words.
        log_stop(dir.path(), "s3", "Bash", "drift", Some((&format!("gh {}", "ghp_".to_string() + &"a".repeat(36)), "x")));
        let last = std::fs::read_to_string(log_path(dir.path())).unwrap().lines().last().unwrap().to_string();
        assert!(!last.contains("ghp_aaaa"), "{last}");
    }
}
