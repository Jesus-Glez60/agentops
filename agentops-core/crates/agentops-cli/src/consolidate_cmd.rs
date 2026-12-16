//! `agentops consolidate` (milestone 4 item 4, ADR 0056): consolidation
//! proposals. `--session <id>` is what the `SessionEnd` hook starts,
//! detached: for a remote repo the server runs it with the tenant's key;
//! locally it uses `AGENTOPS_ANTHROPIC_API_KEY`. With no key nothing runs.
//! `--all --dry-run` lists the repo's merge candidates without writing,
//! into `.context/consolidate.dry-run.{json,md}` (titles stay in that
//! local file); `--generate <id>...` proposes exactly the picked ones.
//! Nothing here accepts a proposal: a person does, in the Gotchas
//! workspace.
//!
//! With the `agent` backend (H5b2; opt-in, `--backend` or
//! `consolidate_backend` in `router.toml`) the model call is one Claude
//! Code or Codex turn on this machine, on whichever has quota. For a
//! remote repo the server still builds every prompt and writes every
//! proposal: the client fetches the requests, judges them, and posts the
//! replies back.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::recall_eval::remote_send_within;
use crate::remote_marker::read_remote_marker;

/// A run makes a few LLM calls under a 20,000-token cap.
const TIMEOUT: Duration = Duration::from_secs(300);

pub(crate) fn run(path: &Path, session: Option<&str>, all: bool, dry_run: bool, generate: &[String], backend: Option<&str>) -> Result<()> {
    let marker = read_remote_marker(path);
    let agent = match agent_backend(path, backend)? {
        Some(codex_model) if session.is_some() || !generate.is_empty() => Some(crate::router::judge::AgentJudge::new(codex_model, crate::router::Agent::ClaudeCode)?),
        _ => None,
    };
    if let Some(judge) = &agent {
        if !judge.any_agent() {
            println!("{}", json!({ "ran": false, "reason": "agent backend: no agent has quota (each is at its limit until its reset)" }));
            return Ok(());
        }
    }
    let reply = if let Some(session) = session {
        match (&marker, agent) {
            (Some(m), Some(mut judge)) => remote_with_agent(m, session, &mut judge)?,
            (None, Some(mut judge)) => {
                let (store, repo) = (agentops_mcp::open_store(path)?, agentops_mcp::repo_name(path));
                agentops_mcp::proposals::run_for_session_with(path, None, store.as_ref(), &repo, session, Some((("agent", "?"), &mut |o: &str, p: &str, s: &Value, t: u32| judge.judge(o, p, s, t))), "")?
            }
            (Some(m), None) => remote_send_within(m, "memories/consolidate", Some(&json!({ "session_id": session })), TIMEOUT)?,
            (None, None) => {
                let (store, repo) = (agentops_mcp::open_store(path)?, agentops_mcp::repo_name(path));
                agentops_mcp::proposals::run_for_session(path, None, store.as_ref(), &repo, session, agentops_llm::LlmConfig::from_env().ok().as_ref())?
            }
        }
    } else if all && dry_run {
        let listed = match &marker {
            Some(m) => remote_send_within(m, "memories/consolidate/candidates", Some(&json!({})), TIMEOUT)?,
            None => {
                let (store, repo) = (agentops_mcp::open_store(path)?, agentops_mcp::repo_name(path));
                let mut out = Vec::new();
                for c in agentops_mcp::proposals::repo_candidates(store.as_ref(), &repo)? {
                    let sources: Vec<Value> = c.sources.iter().map(|&id| -> Result<Value> { let n = store.get_node(&repo, id)?; Ok(json!({ "id": id, "kind": n.as_ref().map(|n| n.kind.as_db_str()), "title": n.and_then(|n| n.name) })) }).collect::<Result<_>>()?;
                    out.push(json!({ "id": c.id, "purpose": c.purpose, "cosine": c.cosine, "sources": sources }));
                }
                json!({ "candidates": out })
            }
        };
        save_dry_run(path, &listed)?;
        return Ok(());
    } else if !generate.is_empty() {
        match &marker {
            Some(_) if agent.is_some() => anyhow::bail!("--generate with the agent backend runs only on a local repo; a remote repo's agent run is the session end's (--session)"),
            Some(m) => remote_send_within(m, "memories/consolidate", Some(&json!({ "candidates": generate })), TIMEOUT)?,
            None => {
                let (store, repo) = (agentops_mcp::open_store(path)?, agentops_mcp::repo_name(path));
                let picked = generate.iter().map(|c| agentops_mcp::proposals::Candidate::from_id(c).with_context(|| format!("not a candidate id: {c}"))).collect::<Result<Vec<_>>>()?;
                let picked = agentops_mcp::proposals::unblocked(store.as_ref(), &repo, picked)?;
                if let Some(mut judge) = agent {
                    let log = agentops_mcp::proposals::generate_with(path, None, store.as_ref(), &repo, ("agent", "?"), &mut |o: &str, p: &str, s: &Value, t: u32| judge.judge(o, p, s, t), &picked, None, "consolidate-batch")?;
                    println!("{}", serde_json::to_string(&json!({ "ran": true, "log": log }))?);
                    return Ok(());
                }
                match agentops_llm::LlmConfig::from_env() {
                    Ok(config) => json!({ "ran": true, "log": agentops_mcp::proposals::generate(path, None, store.as_ref(), &repo, &config, &picked, None, "consolidate-batch")? }),
                    Err(_) => json!({ "ran": false, "reason": "no LLM key (AGENTOPS_ANTHROPIC_API_KEY)", "candidates": picked.len() }),
                }
            }
        }
    } else {
        anyhow::bail!("give --session <id>, --all --dry-run, or --generate <candidate id>...");
    };
    println!("{}", serde_json::to_string(&reply)?);
    Ok(())
}

/// `Some(codex model)` when the agent backend is chosen: `--backend`, else
/// `consolidate_backend` in `router.toml` (repo, then user), else `api`.
fn agent_backend(path: &Path, flag: Option<&str>) -> Result<Option<Option<String>>> {
    let root = crate::router::cmd::repo_root(path).unwrap_or_else(|_| path.to_path_buf());
    let (repo, global) = crate::router::cmd::router_tomls(&root);
    match crate::router::cmd::setting("consolidate_backend", flag, repo.as_deref(), global.as_deref())?.as_deref() {
        None | Some("api") => Ok(None),
        Some("agent") => Ok(Some(crate::router::cmd::setting("codex_model", None, repo.as_deref(), global.as_deref())?)),
        Some(other) => anyhow::bail!("consolidate backend {other:?}: expected api or agent"),
    }
}

/// A remote repo's session end on this machine's agent: the server's
/// requests, judged here, the replies posted back. A judgment that fails
/// (every agent spent) stops the run; the replies so far still go back,
/// and the rest stay open for the next session end.
fn remote_with_agent(marker: &crate::remote_marker::RemoteMcpMarker, session: &str, judge: &mut crate::router::judge::AgentJudge) -> Result<Value> {
    let asked = remote_send_within(marker, "memories/consolidate/requests", Some(&json!({ "session_id": session })), TIMEOUT)?;
    let requests = asked["requests"].as_array().cloned().unwrap_or_default();
    if requests.is_empty() {
        return Ok(json!({ "ran": false, "reason": "no open candidate for this session" }));
    }
    let (mut items, mut label, mut error) = (Vec::new(), ("agent".to_string(), "?".to_string()), None);
    for r in &requests {
        let max_tokens = r["max_tokens"].as_u64().unwrap_or(4_096) as u32;
        match judge.judge(r["operation"].as_str().unwrap_or_default(), r["prompt"].as_str().unwrap_or_default(), &r["schema"], max_tokens) {
            Ok(call) => {
                label = (call.provider.clone(), call.model.clone());
                items.push(json!({ "candidate_id": r["candidate_id"], "digest": r["digest"], "reply": call.text, "input_tokens": call.input_tokens, "output_tokens": call.output_tokens, "cache_tokens": call.cache_tokens }));
            }
            Err(e) => {
                error = Some(format!("{e:#}"));
                break;
            }
        }
    }
    let mut reply = if items.is_empty() {
        json!({ "ran": false, "reason": "no judgment came back" })
    } else {
        remote_send_within(marker, "memories/consolidate/verdicts", Some(&json!({ "session_id": session, "provider": label.0, "model": label.1, "items": items })), TIMEOUT)?
    };
    if let Some(e) = error {
        reply["client_error"] = json!(e);
    }
    Ok(reply)
}

/// Saves the batch dry run for review: the JSON (stable candidate ids,
/// their sources and cosines) and a Markdown table.
fn save_dry_run(path: &Path, listed: &Value) -> Result<()> {
    let candidates = listed["candidates"].as_array().cloned().unwrap_or_default();
    let dir = path.join(".context");
    std::fs::create_dir_all(&dir)?;
    std::fs::write(dir.join("consolidate.dry-run.json"), serde_json::to_string_pretty(&candidates)?)?;
    let mut md = format!("# Consolidation dry run\n\n{} merge candidates (cosine {} to {}). Nothing was written. Generate the ones worth it with `agentops consolidate --generate <id>...`.\n\n| Candidate | Cosine | Sources |\n| --- | --- | --- |\n", candidates.len(), agentops_mcp::proposals::MERGE_MIN_SCORE, agentops_graph::similarity::DUPLICATE_MIN_SCORE);
    for c in &candidates {
        let sources = c["sources"].as_array().map(|s| s.iter().map(|s| format!("{} [{}] {}", s["id"], s["kind"].as_str().unwrap_or("?"), s["title"].as_str().unwrap_or("(gone)").replace('|', "\\|"))).collect::<Vec<_>>().join("<br>")).unwrap_or_default();
        md += &format!("| {} | {} | {sources} |\n", c["id"].as_str().unwrap_or(""), c["cosine"].as_f64().map(|v| format!("{v:.3}")).unwrap_or_default());
    }
    std::fs::write(dir.join("consolidate.dry-run.md"), md)?;
    println!("{} merge candidates; review .context/consolidate.dry-run.md.", candidates.len());
    Ok(())
}
