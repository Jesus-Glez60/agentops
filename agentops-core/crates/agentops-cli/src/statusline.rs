//! `agentops statusline`: one segment for Claude Code's status line. Reads
//! the status line's JSON on stdin and prints this checkout's AgentOps
//! state, or nothing when the checkout has none. It runs after every
//! assistant message, so it only reads local files: no `open_store` (which
//! creates and migrates a graph, or connects to Postgres), no network.

use std::io::Read;
use std::path::Path;

use anyhow::Result;
use agentops_graph::{GraphStore, NodeKind, SqliteGraphStore};
use serde_json::Value;

use crate::handoff_cmd::{is_handed_off, read_pending};
use crate::remote_marker::read_remote_marker;

pub fn run() -> Result<()> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let payload: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
    let cwd = payload["workspace"]["current_dir"].as_str().or(payload["cwd"].as_str()).unwrap_or(".");
    let root = crate::hook_capture::hook_repo_root(Path::new(cwd), payload["workspace"]["project_dir"].as_str());
    let session = payload["session_id"].as_str().unwrap_or_default();
    if let Some(segment) = segment(&root, session, crate::recall_eval::unix_secs()) {
        print!("{segment}");
    }
    Ok(())
}

const RED: &str = "\x1b[31m";
const YELLOW: &str = "\x1b[33m";
const CYAN: &str = "\x1b[36m";
const DIM: &str = "\x1b[2m";
const RESET: &str = "\x1b[0m";

/// `None` when the checkout was never installed or connected: no
/// `.context/` means nothing to show, and nothing is created.
fn segment(root: &Path, session: &str, now: u64) -> Option<String> {
    if !root.join(".context").is_dir() {
        return None;
    }
    let mut parts = Vec::new();
    if !session.is_empty() && is_handed_off(root, session) {
        parts.push(format!("{RED}⛔ handed off{RESET}"));
    } else if let Some(p) = read_pending(root).filter(|p| p.is_live()) {
        parts.push(format!("{YELLOW}→{}{RESET}", p.to_agent));
    }
    if read_remote_marker(root).is_some() {
        parts.push(format!("{CYAN}◆ ⇄remote{RESET}"));
    } else if let Some(graph) = local_graph(root, now) {
        parts.push(graph);
    }
    (!parts.is_empty()).then(|| parts.join(" "))
}

/// `◆ 91g/50d · 2d`: gotchas, decisions, and days since the last scan.
fn local_graph(root: &Path, now: u64) -> Option<String> {
    let store = SqliteGraphStore::open_read_only(&agentops_mcp::graph_db_path(root)).ok()?;
    let repo = agentops_mcp::repo_name(root);
    let gotchas = store.count_nodes(&repo, &[NodeKind::Gotcha]).ok()?;
    let decisions = store.count_nodes(&repo, &[NodeKind::Decision]).ok()?;
    let age = store.latest_scan(&repo).ok().flatten().and_then(|s| days_since(&s.started_at, now)).map(|d| format!(" · {d}d")).unwrap_or_default();
    Some(format!("{CYAN}◆{RESET} {DIM}{gotchas}g/{decisions}d{age}{RESET}"))
}

/// Whole days from a SQLite `datetime('now')` timestamp (`YYYY-MM-DD ...`,
/// UTC) to `now`.
fn days_since(timestamp: &str, now: u64) -> Option<u64> {
    let mut ymd = timestamp.get(..10)?.split('-').map(|n| n.parse::<i64>().ok());
    let (y, m, d) = (ymd.next()??, ymd.next()??, ymd.next()??);
    // Days since 1970-01-01 (Howard Hinnant's days_from_civil).
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (m + if m > 2 { -3 } else { 9 }) + 2) / 5 + d - 1;
    let days = era * 146_097 + yoe * 365 + yoe / 4 - yoe / 100 + doy - 719_468;
    Some((now as i64 / 86_400 - days).max(0) as u64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentops_graph::{upsert_node, NewNode};

    #[test]
    fn a_checkout_without_agentops_state_prints_nothing_and_gets_no_context_dir() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(segment(dir.path(), "s", 0), None);
        assert!(!dir.path().join(".context").exists());
    }

    #[test]
    fn a_local_graph_shows_its_counts_without_being_migrated_or_written() {
        let dir = tempfile::tempdir().unwrap();
        let db = agentops_mcp::graph_db_path(dir.path());
        let repo = agentops_mcp::repo_name(dir.path());
        let store = SqliteGraphStore::open(&db).unwrap();
        for (kind, name) in [(NodeKind::Gotcha, "g1"), (NodeKind::Gotcha, "g2"), (NodeKind::Decision, "d1")] {
            upsert_node(&store, NewNode { kind, repo: repo.clone(), path: None, name: Some(name.into()), container: None, start_line: None, end_line: None, content: None }).unwrap();
        }
        drop(store);
        let before = std::fs::metadata(&db).unwrap().modified().unwrap();
        let out = segment(dir.path(), "s", 0).unwrap();
        assert!(out.contains("2g/1d"), "{out}");
        assert_eq!(std::fs::metadata(&db).unwrap().modified().unwrap(), before);
    }

    #[test]
    fn a_handed_off_session_says_so_and_a_remote_checkout_shows_no_counts() {
        let dir = tempfile::tempdir().unwrap();
        crate::handoff_cmd::mark_handed_off(dir.path(), "s", true).unwrap();
        std::fs::write(crate::remote_marker::remote_marker_path(dir.path()), r#"{"server_url":"https://x","connection_id":"c","api_key":"k"}"#).unwrap();
        let out = segment(dir.path(), "s", 0).unwrap();
        assert!(out.contains("⛔ handed off") && out.contains("⇄remote"), "{out}");
        assert!(!segment(dir.path(), "other", 0).unwrap().contains("handed off"));
    }

    #[test]
    fn days_since_counts_whole_utc_days() {
        // 2026-10-06 00:00:00 UTC
        let day = 1_791_244_800;
        assert_eq!(days_since("2026-10-06 01:11:20", day + 3_600), Some(0));
        assert_eq!(days_since("2026-10-04 23:59:59", day), Some(2));
        assert_eq!(days_since("garbage", day), None);
    }
}
