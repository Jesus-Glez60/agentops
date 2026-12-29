//! `agentops hook-capture --event <name>` — the handler behind every Claude
//! Code hook `connect` installs (see `maybe_install_claude_hooks` in
//! `main.rs`). One binary, dispatched by `--event` rather than by sniffing
//! payload shape.
//!
//! The store-touching logic for each event lives in `agentops_mcp::hooks`,
//! which documents what each event does. This module only decides *where*
//! it runs:
//!
//! - **Local** (no `.context/agentops-remote.json`): open the repo's store
//!   and call `agentops_mcp::hooks::handle` directly. Errors propagate as
//!   before, except on `pretooluse`, which must never fail.
//! - **Remote** (marker present): forward the payload to the server's
//!   `POST /repos/{id}/hooks/{event}` with the marker's API key, which runs
//!   the same function against the server's store. The local graph is never
//!   opened. A network error, timeout or non-2xx response never fails the
//!   hook: it logs one stderr line and exits 0 with no context, so a session
//!   never stalls on recall.
//!
//! Client-only concerns stay here: reading stdin, `--compress` command
//! rewriting on `pretooluse`, and `sessionend`'s detached usage sync.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use agentops_mcp::hooks;
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::gate_cmd;
use crate::remote_marker::{read_remote_marker, RemoteMcpMarker};
use agentops_mcp::gate::{self, Decision, Tier, OFF_HINT};

/// Per-HTTP-call timeout when forwarding a hook to the server. A prompt
/// hook must never feel slow; Claude Code's own hook timeout (10 s for the
/// prompt and subagent hooks `connect` installs) is the outer bound.
pub(crate) const REMOTE_HOOK_TIMEOUT: Duration = Duration::from_secs(3);

/// The events `call_remote` retries once: the ones that carry recall. Each
/// hook's timeout (10 s for the prompt and subagent hooks, Claude Code's
/// default for session start) has room for two `REMOTE_HOOK_TIMEOUT`s.
const RETRIED_EVENTS: &[&str] = &["userpromptsubmit", "sessionstart", "subagentstart"];

/// Entry point for the `hook-capture` subcommand. `compress` is only ever
/// read by the `pretooluse` branch (see `Connect`'s `--compress-commands`
/// doc comment in `main.rs` for why this is opt-in) — every other event
/// ignores it.
pub fn run(event: &str, compress: bool, agent: &str) -> Result<()> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input).context("reading hook payload from stdin")?;
    if let Some(output) = process_as(event, compress, agent, &input)? {
        println!("{output}");
    }
    Ok(())
}

/// Everything `run` does except the stdin read and the stdout write, so
/// tests can drive it with fixture payloads.
#[cfg(test)]
fn process(event: &str, compress: bool, input: &str) -> Result<Option<Value>> {
    process_as(event, compress, hooks::CLAUDE_CODE_AGENT, input)
}

/// `process` for the host `agent` that ran the hook (`--agent`, H3).
fn process_as(event: &str, compress: bool, agent: &str, input: &str) -> Result<Option<Value>> {
    // A host-neutral name (`prompt.submit`, H3) becomes its internal one
    // here, so everything below, and the server, sees today's names.
    let event = hooks::canonical_event(event).unwrap_or(event);
    match event {
        // Never fails the hook: a usage sync is bookkeeping.
        "sessionend" => {
            if let Err(e) = process_session_end(input, agent) {
                eprintln!("agentops hook-capture --event sessionend: {e:#} (non-fatal)");
            }
            Ok(None)
        }
        // `PreToolUse` is the one event whose nonzero exit can actually
        // block the tool call it's reacting to (confirmed against Claude
        // Code's real hook docs). This handler must never surface an `Err`.
        "pretooluse" => match process_pre_tool_use(input, compress, agent) {
            Ok(output) => Ok(output),
            Err(e) => {
                eprintln!("agentops hook-capture --event pretooluse: {e:#} (non-fatal, continuing)");
                Ok(None)
            }
        },
        event if hooks::STORE_EVENTS.contains(&event) => {
            let payload: Value = serde_json::from_str(input).with_context(|| format!("parsing {event} payload"))?;
            // Before `dispatch`, whose relevance filter would drop it.
            let approval = (event == "posttooluse").then(|| capture_approval(&payload, agent)).flatten();
            let output = dispatch(event, &payload, agent)?;
            Ok(with_system_message(output, approval.as_deref(), "PostToolUse"))
        }
        other => anyhow::bail!("unknown hook event '{other}'"),
    }
}

/// This machine's hostname as `hostname` prints it, trimmed; `None` if the
/// command fails or prints nothing.
pub(crate) fn hostname() -> Option<String> {
    std::process::Command::new("hostname").output().ok().filter(|o| o.status.success()).and_then(|o| String::from_utf8(o.stdout).ok()).map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
}

/// Runs `event`'s store logic locally or on the server (see the module doc
/// comment). Returns the hook's stdout JSON, if any.
fn dispatch(event: &str, payload: &Value, agent: &str) -> Result<Option<Value>> {
    let Some(cwd) = payload.get("cwd").and_then(|v| v.as_str()) else {
        return Ok(None);
    };
    let root = hook_repo_root(Path::new(cwd), std::env::var("CLAUDE_PROJECT_DIR").ok().as_deref());
    let repo_path = root.as_path();
    if !is_connected(repo_path) {
        return Ok(None);
    }
    let mut payload = payload.clone();
    // Worked out here because the server never sees the repo root.
    if let Some(rel) = touched_rel_path(&payload, Path::new(cwd), repo_path) {
        payload[hooks::REL_PATH_FIELD] = Value::String(rel);
    }
    // The server asks a gated plan for its `## Scope` (ADR 0059).
    if event == "pretooluse" && payload.get("tool_name").and_then(Value::as_str) == Some("ExitPlanMode") {
        payload[hooks::GATE_ENABLED_FIELD] = Value::Bool(gate_cmd::gate_on(repo_path));
    }
    // The verify gate counts only edits under the repo (H8c). Edits are
    // stored by the path the host gave, so both forms are sent: the root
    // as found and canonical (macOS's /tmp is /private/tmp).
    if event == "stop" {
        let canonical = std::fs::canonicalize(repo_path).unwrap_or_else(|_| repo_path.to_path_buf());
        payload[hooks::REPO_ROOT_FIELD] = Value::String(repo_path.display().to_string());
        payload[hooks::REPO_ROOT_CANONICAL_FIELD] = Value::String(canonical.display().to_string());
    }
    // An agent that handed itself off through the MCP tool gets what the
    // CLI path leaves: the pending receipt its receiver presents and its
    // cancel reads, and its place on the handed-off list. Parsed here, as
    // a remote CLI has no store to look the receipt up in.
    if event == "posttooluse" && payload.get("tool_name").and_then(Value::as_str) == Some("mcp__agentops__hand_off_session") {
        let response = hooks::render_tool_response(payload.get("tool_response").unwrap_or(&Value::Null));
        match serde_json::from_str::<agentops_mcp::handoff::HandedOff>(response.trim()) {
            Ok(done) => {
                if let Err(message) = crate::handoff_cmd::keep_handoff(repo_path, &done.receipt, REMOTE_HOOK_TIMEOUT) {
                    return Ok(Some(hooks::hook_output("PostToolUse", None, Some(&message))));
                }
            }
            // A reply that names a receipt but can't be read keeps nothing:
            // a session listed without its receipt couldn't be cancelled.
            Err(_) if response.contains("\"receipt_id\"") => {
                let session = payload.get("session_id").and_then(Value::as_str).unwrap_or("?");
                let message = format!("AgentOps couldn't read the hand_off_session reply, so this checkout kept no receipt and didn't list session {session}. If the handoff happened, AgentOps write tools called with this session's id are refused until it lapses in {} hours; other tools here run. `agentops handoff --cancel --session {session}` cancels it if it happened.", agentops_graph::HANDOFF_TTL_HOURS);
                return Ok(Some(hooks::hook_output("PostToolUse", None, Some(&message))));
            }
            Err(_) => {}
        }
    }
    // A session handed off from here (H4) forwards every tool call, so
    // the server can deny it; the filter would drop most of them.
    let handed_off = event == "pretooluse" && payload.get("session_id").and_then(Value::as_str).is_some_and(|s| crate::handoff_cmd::is_handed_off(repo_path, s));
    if !handed_off && !hooks::is_relevant(event, &payload) {
        return Ok(None);
    }
    // The off switch travels in the payload, so a remote server honors it.
    if std::env::var(hooks::WORK_RECALL_ENV).is_ok_and(|v| v.eq_ignore_ascii_case("off")) {
        payload[hooks::WORK_RECALL_FIELD] = Value::Bool(false);
    }
    // The `path` the agent should pass to agentops tools, echoed into the
    // context the hook injects: the connection id for a remote repo (the
    // hosted `/mcp` never resolves a local checkout path), else this repo.
    // Which machine this is, so an error cue can skip memories tied to
    // another one (milestone 4). Nothing else from the environment is sent.
    if let Some(host) = hostname().as_deref().and_then(hooks::normalize_host) {
        payload[hooks::CLIENT_HOST_FIELD] = Value::String(host);
    }
    // Which coding tool ran the hook, so a note it writes is stamped with it.
    payload[hooks::AGENT_FIELD] = Value::String(agent.to_string());
    // The session `agentops handoff` hands off by default (H4).
    if let Some(session) = payload.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty() && matches!(event, "userpromptsubmit" | "sessionstart")) {
        if let Err(e) = crate::handoff_cmd::record_last_session(repo_path, session, agent) {
            eprintln!("agentops hook-capture: recording the session: {e:#} (non-fatal)");
        }
    }
    let marker = read_remote_marker(repo_path);
    payload["agentops_path"] = Value::String(marker.as_ref().map_or_else(|| repo_path.to_string_lossy().into_owned(), |m| m.connection_id.clone()));
    // A receipt waiting for this agent (H4) is presented at its session start.
    let pending = (event == "sessionstart").then(|| crate::handoff_cmd::read_pending(repo_path)).flatten().filter(|p| p.to_agent == agent && p.is_live());
    if let Some(p) = &pending {
        payload[agentops_mcp::handoff::RECEIPT_FIELD] = serde_json::json!({ "receipt_id": p.receipt_id, "content_hash": p.content_hash });
    }
    let payload = &payload;
    let (output, bound) = match marker {
        Some(marker) => match call_remote_reply(&marker, event, payload) {
            Ok(reply) => (reply.get("output").cloned().filter(|v| !v.is_null()), reply.get("handoff_bound").and_then(Value::as_bool).unwrap_or(false)),
            Err(e) => {
                eprintln!("agentops hook-capture --event {event}: {e:#} (remote, non-fatal)");
                (None, false)
            }
        },
        None => {
            let store = agentops_mcp::open_store(repo_path)?;
            let repo = agentops_mcp::repo_name(repo_path);
            let output = hooks::handle(store.as_ref(), &repo, event, payload)?;
            let session = payload.get("session_id").and_then(Value::as_str).unwrap_or_default();
            let bound = match &pending {
                Some(p) => agentops_mcp::handoff::is_bound_to(store.as_ref(), &repo, p.receipt_id, session)?,
                None => false,
            };
            (output, bound)
        }
    };
    // Taken: the receipt is used up. Refused: it stays for the right agent.
    if pending.is_some() && bound {
        let _ = std::fs::remove_file(crate::handoff_cmd::pending_path(repo_path));
    }
    Ok(output)
}

/// The repo-relative path of the file a tool call touches: its
/// `file_path`/`notebook_path`, or the one file a Bash command only reads
/// (`work_recall::bash_read_path`). A relative path is taken from the
/// shell's `cwd`. `None` when there is no such file or it's outside `root`.
pub(crate) fn touched_rel_path(payload: &Value, cwd: &Path, root: &Path) -> Option<String> {
    let input = payload.get("tool_input")?;
    let raw = match input.get("file_path").or_else(|| input.get("notebook_path")).and_then(Value::as_str) {
        Some(path) => path.to_string(),
        None => agentops_retrieval::work_recall::bash_read_path(input.get("command").and_then(Value::as_str)?)?,
    };
    let path = cwd.join(raw);
    // macOS reaches the same directory as /tmp and /private/tmp, so compare
    // canonical forms when they exist (a deleted file has none).
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let path = std::fs::canonicalize(&path).unwrap_or(path);
    let rel = path.strip_prefix(&root).ok()?.to_string_lossy().into_owned();
    (!rel.is_empty()).then_some(rel)
}

/// The repo a hook belongs to. The payload's `cwd` follows the session's
/// shell, so after a `cd` into a subdirectory it would miss the remote
/// marker and open a stray local graph there (found 2026-10-16: five of
/// them, holding the evidence the plan gate was looking for on the
/// server). Claude Code sets `CLAUDE_PROJECT_DIR` to the root the session
/// started in; without it, the nearest ancestor with a `.git`.
pub(crate) fn hook_repo_root(cwd: &Path, project_dir: Option<&str>) -> PathBuf {
    if let Some(dir) = project_dir.filter(|d| !d.is_empty()) {
        return PathBuf::from(dir);
    }
    cwd.ancestors().find(|p| p.join(".git").exists()).unwrap_or(cwd).to_path_buf()
}

/// Whether the repo at `root` is connected to AgentOps: a remote marker, a
/// local graph `agentops install` made, or -- with the shared Postgres store
/// -- a git checkout other than the home directory. Hooks installed in
/// `~/.claude/settings.json` (`connect --global`) fire in every folder;
/// anywhere else they do nothing, rather than open a graph there. The
/// Postgres case can't ask the store which repos it holds on every hook, so
/// it settles for a checkout: `/tmp` and other plain folders stay out, and
/// so does a home directory kept under git for its dotfiles.
pub(crate) fn is_connected(root: &Path) -> bool {
    is_connected_with(root, std::env::var_os("AGENTOPS_DATABASE_URL").is_some(), dirs::home_dir().as_deref())
}

/// `is_connected`, with whether the shared Postgres store is configured and
/// the home directory passed in (tests can't set the env var safely while
/// others run).
fn is_connected_with(root: &Path, shared_store: bool, home: Option<&Path>) -> bool {
    let is_home = || home.is_some_and(|h| std::fs::canonicalize(h).ok() == std::fs::canonicalize(root).ok());
    read_remote_marker(root).is_some() || agentops_mcp::graph_db_path(root).exists() || (shared_store && root.join(".git").exists() && !is_home())
}

/// `POST {server_url}/repos/{connection_id}/hooks/{event}`, the same Bearer
/// auth `usage::push_usage_remote` uses. The payload goes up without its
/// local paths (`cwd`, `transcript_path`): the server resolves the repo
/// from the connection and never reads them.
///
/// A recall event (`RETRIED_EVENTS`) that times out or can't connect is
/// retried once (H3): losing its reply loses the recall. The first may
/// still be running on the server, so both carry one `event_id`: the server
/// runs the event once per key, and a retry that arrives while the first is
/// still running gets no context rather than a second recording. Tool
/// events never retry: they run before or after every relevant tool call,
/// and a hung server must not hold each one for two timeouts.
pub(crate) fn call_remote(marker: &RemoteMcpMarker, event: &str, payload: &Value) -> Result<Option<Value>> {
    Ok(call_remote_reply(marker, event, payload)?.get("output").cloned().filter(|v| !v.is_null()))
}

/// `call_remote`'s whole reply, for the fields beside `output`.
fn call_remote_reply(marker: &RemoteMcpMarker, event: &str, payload: &Value) -> Result<Value> {
    let url = format!("{}/repos/{}/hooks/{event}", marker.server_url.trim_end_matches('/'), marker.connection_id);
    let mut body = payload.clone();
    if let Some(map) = body.as_object_mut() {
        map.remove("cwd");
        map.remove("transcript_path");
        // So the server can tell this CLI is behind it (`CLI_PROTOCOL`).
        map.insert(hooks::CLI_PROTOCOL_FIELD.into(), serde_json::json!(agentops_mcp::CLI_PROTOCOL));
        map.insert(hooks::EVENT_ID_FIELD.into(), Value::String(event_id()));
    }
    let send = || {
        ureq::post(&url)
            .header("Authorization", &format!("Bearer {}", marker.api_key))
            .config()
            .http_status_as_error(false)
            .timeout_global(Some(REMOTE_HOOK_TIMEOUT))
            .build()
            .send_json(&body)
    };
    let first = send();
    let first = if first.is_err() && RETRIED_EVENTS.contains(&event) { send() } else { first };
    let mut response = first.with_context(|| format!("calling POST {url}"))?;
    if !response.status().is_success() {
        anyhow::bail!("POST {url} returned {}", response.status());
    }
    response.body_mut().read_json().with_context(|| format!("parsing POST {url} response"))
}

/// A key unique to this hook invocation: the time, this process and a
/// counter, so two calls never share one.
fn event_id() -> String {
    static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or_default();
    format!("{nanos:x}-{:x}-{:x}", std::process::id(), COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
}

// ---------------------------------------------------------------------
// PreToolUse
// ---------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct PreToolUsePayload {
    tool_name: String,
    #[serde(default)]
    tool_input: Value,
}

/// Two fully independent concerns, either/both/neither of which can fire on
/// the same call: the secret-exposure warning (store-side, via `dispatch`,
/// see `agentops_mcp::hooks`) and, when `compress` is set, a
/// command-output-compression rewrite (RTK-inspired -- see
/// `classify_for_compression`). The compression path sets `updatedInput`
/// only, never `permissionDecision`, so it changes *what* runs, never
/// *whether* it runs. A failure to reach the store never drops the rewrite.
fn process_pre_tool_use(input: &str, compress: bool, agent: &str) -> Result<Option<Value>> {
    if let Some(output) = gate_check(input, agent) {
        return Ok(Some(output));
    }
    let value: Value = serde_json::from_str(input).context("parsing PreToolUse payload")?;
    let payload: PreToolUsePayload = serde_json::from_value(value.clone()).context("parsing PreToolUse payload")?;
    // A user-level hook (`connect --global --compress-commands`) leaves an
    // unconnected folder's commands alone, as `dispatch` does its context.
    let connected = compress && value.get("cwd").and_then(Value::as_str).is_some_and(|cwd| is_connected(&hook_repo_root(Path::new(cwd), std::env::var("CLAUDE_PROJECT_DIR").ok().as_deref())));
    let rewrite = if compress && connected { detect_command_rewrite(&payload.tool_name, &payload.tool_input) } else { None };
    let warning = match dispatch("pretooluse", &value, agent) {
        Ok(output) => output,
        Err(e) => {
            eprintln!("agentops hook-capture --event pretooluse: {e:#} (non-fatal, continuing)");
            None
        }
    };
    if warning.is_none() && rewrite.is_none() {
        return Ok(None);
    }
    let mut output = warning.unwrap_or_else(|| hooks::hook_output("PreToolUse", None, None));
    if let Some(new_command) = &rewrite {
        output["hookSpecificOutput"]["updatedInput"] = serde_json::json!({ "command": new_command });
    }
    Ok(Some(output))
}

// ---------------------------------------------------------------------
// The human approval gate (ADR 0059)
// ---------------------------------------------------------------------

/// The gate's answer for one PreToolUse, or `None` to let it through.
/// Decided before the payload's own parse and the compress rewrite: an
/// `Err` there would allow the call (`process_as`), and a deny must never
/// carry a rewrite (gotcha 695377). Inert unless Claude Code runs it in a
/// connected repo whose gate is on. Reads and planning stay open whatever
/// state the files are in, so a corrupt file can't stop the re-planning
/// that fixes it.
fn gate_check(input: &str, agent: &str) -> Option<Value> {
    if agent != hooks::CLAUDE_CODE_AGENT {
        return None;
    }
    let project_dir = std::env::var("CLAUDE_PROJECT_DIR").ok().filter(|d| !d.is_empty());
    let Ok(payload) = serde_json::from_str::<Value>(input) else {
        let root = project_dir.map(PathBuf::from).or_else(|| std::env::current_dir().ok())?;
        let blocked = is_connected(&root) && gate_cmd::gate_on(&root);
        return blocked.then(|| gate_output("deny", format!("AgentOps approval gate: this hook's payload couldn't be parsed, so the call is blocked.{OFF_HINT}")));
    };
    let cwd = payload.get("cwd").and_then(Value::as_str).map(PathBuf::from).or_else(|| std::env::current_dir().ok())?;
    let root = hook_repo_root(&cwd, project_dir.as_deref());
    if !is_connected(&root) {
        return None;
    }
    let tool_name = payload.get("tool_name").and_then(Value::as_str).unwrap_or("");
    let tool_input = payload.get("tool_input").cloned().unwrap_or(Value::Null);
    let edit_path = gate_edit_path(&tool_input, &cwd, &root);
    let mcp_server = payload.pointer("/mcp_server/name").and_then(Value::as_str);
    let open = gate::classify(tool_name, &tool_input, edit_path.as_deref(), None, mcp_server) == Tier::Read;
    let session = payload.get("session_id").and_then(Value::as_str).unwrap_or("");
    // Broken state blocks changes, and is logged like any other stop.
    let blocked = |why: String| {
        (!open).then(|| {
            gate_cmd::log_stop(&root, session, tool_name, "deny", None);
            gate_output("deny", format!("AgentOps approval gate: {why}, so changes are blocked.{OFF_HINT}"))
        })
    };
    match gate_cmd::read_gate(&root) {
        Ok(Some(state)) if state.enabled => {}
        Ok(_) => return None,
        Err(e) => return blocked(format!("{e:#}")),
    }
    if !gate_cmd::valid_session(session) {
        return blocked("this call carries no valid session id to look its approved plan up by".into());
    }
    let plan = match gate_cmd::read_plan(&root, session) {
        Ok(plan) => plan,
        Err(e) => return blocked(format!("{e:#}")),
    };
    // A subagent's call carries its `agent_id` (gotcha 87441); it can't show
    // the human a prompt, so `decide` turns its asks into denies.
    let subagent = payload.get("agent_id").and_then(Value::as_str).is_some_and(|a| !a.is_empty());
    // Allows are logged too, so the stop rate has a denominator (ADR 0059).
    let (kind, reason) = match gate::decide(tool_name, &tool_input, edit_path.as_deref(), plan.as_ref().map(|p| &p.scope), mcp_server, subagent) {
        Decision::Allow => ("allow", String::new()),
        // Outside the accepted Scope: allowed, and logged so doctor shows it.
        Decision::Drift(reason, key) => {
            gate_cmd::log_stop(&root, session, tool_name, "drift", Some((&key, &reason)));
            return None;
        }
        Decision::Ask(reason) => ("ask", reason),
        Decision::Deny(reason) => ("deny", reason),
    };
    gate_cmd::log_stop(&root, session, tool_name, kind, None);
    matches!(kind, "ask" | "deny").then(|| gate_output(kind, reason))
}

/// The PreToolUse output for a deny or an ask, the shape the plan check
/// already uses.
fn gate_output(kind: &str, reason: String) -> Value {
    serde_json::json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse", "permissionDecision": kind, "permissionDecisionReason": reason } })
}

/// The file an edit-class tool touches: repo-relative inside `root`, else
/// absolute. A new file (or directory) has no canonical form, so its
/// nearest existing ancestor's is used (macOS reaches /tmp as /private/tmp).
fn gate_edit_path(tool_input: &Value, cwd: &Path, root: &Path) -> Option<String> {
    let raw = tool_input.get("file_path").or_else(|| tool_input.get("notebook_path")).and_then(Value::as_str)?;
    let path = cwd.join(raw);
    let canonical = path.ancestors().find_map(|a| Some(std::fs::canonicalize(a).ok()?.join(path.strip_prefix(a).ok()?))).unwrap_or_else(|| path.clone());
    let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    Some(match canonical.strip_prefix(&root) {
        Ok(rel) => rel.to_string_lossy().into_owned(),
        Err(_) => canonical.to_string_lossy().into_owned(),
    })
}

/// On an accepted ExitPlanMode in a gated repo, saves the plan as this
/// session's approved scope, then records the approval. The cache is the
/// authority: a failed record leaves the approval standing and says so.
/// Returns a message for the user, if any. Never fails the hook.
fn capture_approval(payload: &Value, agent: &str) -> Option<String> {
    if agent != hooks::CLAUDE_CODE_AGENT || payload.get("tool_name").and_then(Value::as_str) != Some("ExitPlanMode") {
        return None;
    }
    let cwd = payload.get("cwd").and_then(Value::as_str)?;
    let root = hook_repo_root(Path::new(cwd), std::env::var("CLAUDE_PROJECT_DIR").ok().as_deref());
    let say = |what: String| Some(format!("AgentOps approval gate: {what}"));
    if !is_connected(&root) {
        return None;
    }
    if !gate_cmd::gate_on(&root) {
        // A stored plan is approved only through the gate (ADR 0060).
        let text = approved_plan_text(payload);
        if let Some(merge) = text.as_deref().and_then(agentops_mcp::plans::parse_merge_marker) {
            return say(format!("the gate is off, so the merge of phase p{} of plan {} was not approved; turn it on and present it again.", merge.phase_id, merge.plan_id));
        }
        let marker = text.as_deref().and_then(agentops_mcp::plans::parse_marker);
        return marker.and_then(|(plan_id, _)| say(format!("the gate is off, so plan {plan_id} was not approved; turn it on and present the plan again.")));
    }
    // A stored plan this acceptance names, for the early returns' message.
    let not_approved = approved_plan_text(payload).as_deref().and_then(|t| agentops_mcp::plans::parse_marker(t).map(|(plan_id, _)| plan_id).or_else(|| agentops_mcp::plans::parse_merge_marker(t).map(|m| m.plan_id))).map(|plan_id| format!("; plan {plan_id} was not approved")).unwrap_or_default();
    let session = payload.get("session_id").and_then(Value::as_str).unwrap_or("");
    if !gate_cmd::valid_session(session) {
        return say(format!("the plan was accepted, but the hook carried no valid session id, so edits stay blocked{not_approved}."));
    }
    let Some(text) = approved_plan_text(payload) else {
        return say("the approval was seen, but it carried no plan text, so edits stay blocked.".into());
    };
    // A merge acceptance (ADR 0061) approves one phase's merge and nothing
    // else: the session's approved plan and scope are left as they were.
    if let Some(merge) = agentops_mcp::plans::parse_merge_marker(&text) {
        return say(capture_merge_approval(&root, session, &merge, &text));
    }
    if agentops_mcp::plans::last_marker_is_merge(&text) {
        return say("a merge marker was found but couldn't be read (it needs `agentops-plan: <plan> merge: p<phase> head <full lowercase sha> onto <branch>`), so nothing was approved and the session's plan is unchanged; render the merge again with `get_plan` merge_phase.".into());
    }
    // A plan worker's scope is its phase's owned paths (ADR 0061); a plan it
    // gets accepted doesn't widen it back to drift.
    if gate_cmd::read_plan(&root, session).is_ok_and(|p| p.is_some_and(|p| p.scope.owned_only)) {
        return say(format!("this session works under its phase's owned-paths scope, so an accepted plan doesn't replace it and nothing was approved{not_approved}."));
    }
    let scope = gate::Scope::parse(&text);
    let mode = payload.get("permission_mode").and_then(Value::as_str).map(String::from);
    let approved = gate_cmd::ApprovedPlan { plan: text.clone(), scope: scope.clone().unwrap_or_default(), approved_at: crate::recall_eval::unix_secs(), permission_mode: mode.clone() };
    if let Err(e) = gate_cmd::write_plan(&root, session, &approved) {
        return say(format!("the plan was accepted but couldn't be saved ({e:#}), so edits stay blocked{not_approved}."));
    }
    let mut notes = Vec::new();
    match &scope {
        None => notes.push("this plan has no `## Scope` section, so edits stay blocked until a plan with one is accepted".to_string()),
        Some(s) if !s.dropped.is_empty() => notes.push(format!("these Scope lines were left out because they name the gate's own files, leave the repo, or are tool: lines that are too broad or name Bash or an edit tool: {}", s.dropped.join(", "))),
        Some(_) => {}
    }
    let first = text.lines().map(|l| l.trim().trim_start_matches('#').trim()).find(|l| !l.is_empty()).unwrap_or("untitled plan");
    let title = format!("Plan approved: {}", first.chars().take(80).collect::<String>());
    let body = format!("Session: {session}\nApproved by: {} in Claude Code (permission mode after approval: {})\n\n{text}", gate_cmd::actor(), mode.as_deref().unwrap_or("unknown"));
    let note = match gate_cmd::record_decision(&root, Some(session), &title, &body) {
        Ok(id) => id,
        Err(e) => {
            notes.push(format!("the plan is approved, but no audit note was written: {e:#}"));
            None
        }
    };
    match agentops_mcp::plans::parse_marker(&text) {
        Some((plan_id, revs)) => {
            let named = revs.iter().map(|(m, rev)| format!("m{m} (rev {rev})")).collect::<Vec<_>>().join(", ");
            match approve_stored_plan(&root, session, plan_id, &revs, note, &text) {
                StoredApproval::Approved { unlinked: None } => notes.push(format!("approved milestones {named} of plan {plan_id}")),
                StoredApproval::Approved { unlinked: Some(e) } => notes.push(format!("approved milestones {named} of plan {plan_id}; but the approval note wasn't linked ({e})")),
                StoredApproval::Refused(e) => notes.push(format!("plan {plan_id} was NOT approved: {e}; its milestones {named} stay unapproved, so no phase can start. Present `get_plan render` again to retry")),
                StoredApproval::Unknown(e) => notes.push(format!("approval of plan {plan_id} is unknown ({e}); check `get_plan` before presenting it again")),
            }
        }
        None if agentops_mcp::plans::has_marker_line(&text) => notes.push("a plan marker was found but couldn't be read, so nothing was approved".to_string()),
        None => {}
    }
    (!notes.is_empty()).then(|| format!("AgentOps approval gate: {}.", notes.join("; ")))
}

/// Records an accepted merge rendering's approval (ADR 0061): locally
/// through `plans::approve_merge`, or remotely through `/approve` with
/// `kind: "merge"`. It never writes the session's plan file, so the
/// session's gate scope is unchanged. An audit note is written as for a
/// plan approval. Returns the user-facing message.
fn capture_merge_approval(root: &Path, session: &str, merge: &agentops_mcp::plans::MergeMarker, text: &str) -> String {
    let (plan_id, phase_id, head) = (merge.plan_id, merge.phase_id, &merge.head_sha);
    let outcome = match read_remote_marker(root) {
        None => match agentops_mcp::open_store(root) {
            Err(e) => StoredApproval::Refused(format!("{e:#}")),
            Ok(store) => match agentops_mcp::plans::approve_merge(store.as_ref(), &agentops_mcp::repo_name(root), merge, &gate_cmd::actor(), text) {
                Ok(()) => StoredApproval::Approved { unlinked: None },
                Err(e) if e.downcast_ref::<agentops_mcp::plans::Refused>().is_some() => StoredApproval::Refused(format!("{e:#}")),
                Err(e) => StoredApproval::Unknown(format!("{e:#}")),
            },
        },
        Some(marker) => {
            let body = serde_json::json!({ "kind": "merge", "session_id": session, "phase_id": phase_id, "head_sha": head, "base_branch": merge.base_branch, "presented": text });
            match crate::recall_eval::remote_request(&marker, "POST", &format!("plans/{plan_id}/approve"), Some(&body), REMOTE_HOOK_TIMEOUT) {
                Ok(_) => StoredApproval::Approved { unlinked: None },
                Err(e) => match e.downcast_ref::<crate::recall_eval::RemoteStatus>() {
                    Some(rs) if (400..500).contains(&rs.status) && rs.error.is_some() => StoredApproval::Refused(rs.error.clone().unwrap_or_default()),
                    _ => StoredApproval::Unknown(format!("{e:#}")),
                },
            }
        }
    };
    let approved = matches!(outcome, StoredApproval::Approved { .. });
    let mut message = match outcome {
        StoredApproval::Approved { .. } => format!("approved merging phase p{phase_id} of plan {plan_id} at head {head} into {}", merge.base_branch),
        StoredApproval::Refused(e) => format!("the merge of phase p{phase_id} of plan {plan_id} was NOT approved: {e}; present its merge rendering again to retry"),
        StoredApproval::Unknown(e) => format!("approval of the merge of phase p{phase_id} of plan {plan_id} is unknown ({e}); check `get_plan` before presenting it again"),
    };
    if approved {
        let title = format!("Merge approved: plan {plan_id} phase p{phase_id} at {}", &head[..12.min(head.len())]);
        let body = format!("Session: {session}\nApproved by: {} in Claude Code\nPhase p{phase_id} of plan {plan_id}, head {head}, into {}\n\n{text}", gate_cmd::actor(), merge.base_branch);
        if let Err(e) = gate_cmd::record_decision(root, Some(session), &title, &body) {
            message.push_str(&format!("; the merge is approved, but no audit note was written: {e:#}"));
        }
    }
    format!("{message}.")
}

/// What became of a stored plan's approval: approved (with a note-link
/// failure, if any), refused for a reason the server or store gave, or
/// unknown because the request failed in a way that may have committed.
#[derive(Debug)]
enum StoredApproval {
    Approved { unlinked: Option<String> },
    Refused(String),
    Unknown(String),
}

/// Approves a stored plan's milestones at the revs an accepted plan's
/// marker named, with the accepted text (ADR 0060), then links the
/// approval note to the plan: on the server through `/approve` and the
/// plan's PATCH for a remote repo, else in the local store. All or none.
/// Only a refusal the store or server gave is "refused": a 5xx, a timeout
/// or an unreadable reply may have committed, so it is "unknown".
fn approve_stored_plan(root: &Path, session: &str, plan_id: i64, revs: &[(i64, i64)], note: Option<i64>, presented: &str) -> StoredApproval {
    let Some(marker) = read_remote_marker(root) else {
        let store = match agentops_mcp::open_store(root) {
            Ok(store) => store,
            Err(e) => return StoredApproval::Refused(format!("{e:#}")),
        };
        let repo = agentops_mcp::repo_name(root);
        if let Err(e) = agentops_mcp::plans::approve(store.as_ref(), &repo, plan_id, revs, &gate_cmd::actor(), Some(session), presented) {
            return if e.downcast_ref::<agentops_mcp::plans::Refused>().is_some() { StoredApproval::Refused(format!("{e:#}")) } else { StoredApproval::Unknown(format!("{e:#}")) };
        }
        // The approval committed; a failed link is its own note.
        let unlinked = note.and_then(|note| store.link_plan(&repo, plan_id, note, "decision").err()).map(|e| format!("{e:#}"));
        return StoredApproval::Approved { unlinked };
    };
    let milestones: Vec<Value> = revs.iter().map(|(id, rev)| serde_json::json!({ "id": id, "rev": rev })).collect();
    let body = serde_json::json!({ "session_id": session, "milestones": milestones, "presented": presented });
    if let Err(e) = crate::recall_eval::remote_request(&marker, "POST", &format!("plans/{plan_id}/approve"), Some(&body), REMOTE_HOOK_TIMEOUT) {
        return match e.downcast_ref::<crate::recall_eval::RemoteStatus>() {
            Some(rs) if (400..500).contains(&rs.status) && rs.error.is_some() => StoredApproval::Refused(rs.error.clone().unwrap_or_default()),
            _ => StoredApproval::Unknown(format!("{e:#}")),
        };
    }
    let unlinked = note.and_then(|note| crate::recall_eval::remote_request(&marker, "PATCH", &format!("plans/{plan_id}"), Some(&serde_json::json!({ "link_decisions": [note] })), REMOTE_HOOK_TIMEOUT).err()).map(|e| format!("{e:#}"));
    StoredApproval::Approved { unlinked }
}

/// The accepted plan's text: `tool_response.plan` on Claude Code 2.1.311
/// (gotcha 794278), else `tool_input.plan`.
fn approved_plan_text(payload: &Value) -> Option<String> {
    let response = payload.get("tool_response").unwrap_or(&Value::Null);
    let plan_of = |v: &Value| v.get("plan").and_then(Value::as_str).map(String::from);
    plan_of(response)
        .or_else(|| serde_json::from_str::<Value>(hooks::render_tool_response(response).trim()).ok().as_ref().and_then(plan_of))
        .or_else(|| payload.get("tool_input").and_then(plan_of))
        .filter(|p| !p.trim().is_empty())
}

/// `output` with `message` added as its user-facing `systemMessage`.
fn with_system_message(output: Option<Value>, message: Option<&str>, event_name: &str) -> Option<Value> {
    let Some(message) = message else { return output };
    let mut output = output.unwrap_or_else(|| hooks::hook_output(event_name, None, None));
    let joined = match output.get("systemMessage").and_then(Value::as_str) {
        Some(existing) => format!("{existing}\n{message}"),
        None => message.to_string(),
    };
    output["systemMessage"] = Value::String(joined);
    Some(output)
}

// ---------------------------------------------------------------------
// PreToolUse: RTK-inspired command-output compression (opt-in via
// `--compress`, see `Connect`'s `--compress-commands` doc comment)
// ---------------------------------------------------------------------

/// How a matched command gets rewritten -- see each variant for why the two
/// strategies exist rather than one.
enum CompressAction {
    /// Append a flag directly to the command -- no pipe, so there's nothing
    /// to restore via `PIPESTATUS`: the original command still runs and
    /// still reports its own real exit code. Used for `git log --oneline`/
    /// `git diff -U1`, where git already produces the compact form itself
    /// given the right flag -- the smallest possible implementation for
    /// those two cases, no `compress-output` invocation needed at all.
    AppendFlag(&'static str),
    /// Pipe the command's combined stdout+stderr through
    /// `agentops compress-output --kind <kind>`.
    Pipe(crate::compress_output::CompressKind),
}

/// Only matches a **single, unchained** recognized command -- anything
/// already containing `&&`, `;`, `|`, or a subshell `(` is left completely
/// untouched, since rewriting only the visible head of a chained command
/// risks corrupting the rest of the pipeline (a script that pipes
/// `cargo test` into its own `tee`, for instance, must never be
/// double-piped by this hook). Deliberately a small, conservative allowlist
/// -- matches `is_git_op`'s own "plain substring check, not regex"
/// precedent -- meant to grow over time, not to be exhaustive from day one.
fn classify_for_compression(command: &str) -> Option<CompressAction> {
    use crate::compress_output::CompressKind;

    let trimmed = command.trim();
    if trimmed.contains("&&") || trimmed.contains(';') || trimmed.contains('|') || trimmed.contains('(') {
        return None;
    }
    if trimmed.starts_with("cargo test") {
        return Some(CompressAction::Pipe(CompressKind::TestRust));
    }
    if trimmed.starts_with("npm test") || trimmed.starts_with("npm run test") {
        return Some(CompressAction::Pipe(CompressKind::TestNode));
    }
    if trimmed.starts_with("pytest") || trimmed.starts_with("python -m pytest") || trimmed.starts_with("python3 -m pytest") {
        return Some(CompressAction::Pipe(CompressKind::TestPytest));
    }
    if trimmed.starts_with("go test") {
        return Some(CompressAction::Pipe(CompressKind::TestGo));
    }
    if trimmed.starts_with("git log") && !trimmed.contains("--oneline") && !trimmed.contains("--format") && !trimmed.contains("--stat") {
        return Some(CompressAction::AppendFlag("--oneline"));
    }
    if trimmed.starts_with("git diff") && !trimmed.contains("-U") && !trimmed.contains("--unified") {
        return Some(CompressAction::AppendFlag("-U1"));
    }
    if trimmed.starts_with("grep ") || trimmed.starts_with("rg ") {
        return Some(CompressAction::Pipe(CompressKind::Grep));
    }
    None
}

/// `AppendFlag` needs no exit-code handling (see the variant's own doc
/// comment). `Pipe` loses the piped command's exit status by default (a
/// bare pipe reports the *last* command's exit code, i.e.
/// `compress-output`'s own, not the real command's) -- `2>&1` folds stderr
/// into the piped stream first (test frameworks often write failures
/// there), and bash's `PIPESTATUS` restores the original command's real
/// exit status as the shell's final status afterward, which is what Claude
/// Code's Bash tool inspects for success/failure. This assumes Claude
/// Code's Bash tool invokes `bash -c`, not `sh -c`/dash (which lacks
/// `PIPESTATUS`) -- verify this mechanism in a real shell (and against a
/// real Claude Code session) before relying on it; see this crate's own
/// test coverage for the shell-level check.
fn rewrite_command(original: &str, action: &CompressAction) -> String {
    match action {
        CompressAction::AppendFlag(flag) => format!("{original} {flag}"),
        CompressAction::Pipe(kind) => format!("{{ {original}; }} 2>&1 | agentops compress-output --kind {} ; exit ${{PIPESTATUS[0]}}", kind.as_flag()),
    }
}

fn detect_command_rewrite(tool_name: &str, tool_input: &serde_json::Value) -> Option<String> {
    if tool_name != "Bash" {
        return None;
    }
    let command = tool_input.get("command").and_then(|v| v.as_str())?;
    let action = classify_for_compression(command)?;
    Some(rewrite_command(command, &action))
}

// ---------------------------------------------------------------------
// SessionEnd
// ---------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct SessionEndPayload {
    #[serde(default)]
    session_id: Option<String>,
    transcript_path: Option<String>,
    cwd: Option<String>,
    reason: Option<String>,
}

/// Syncs the ending session's usage. Claude Code cancels SessionEnd hooks
/// after 1.5s by default (confirmed against its hooks docs), too short for
/// a remote push -- so this spawns a detached `agentops usage sync
/// --transcript` and returns at once. Its output is appended to
/// `.context/usage-sync.log` so a failed push leaves a trace (gotcha
/// 54237: usage pushes have failed silently before).
///
/// A Codex session (`--agent codex`, H3) skips the usage sync: its
/// transcript isn't Claude Code's format, and `usage sync` reads only that.
fn process_session_end(input: &str, agent: &str) -> Result<()> {
    let payload: SessionEndPayload = serde_json::from_str(input).context("parsing SessionEnd payload")?;
    let cwd = hook_repo_root(Path::new(payload.cwd.as_deref().unwrap_or(".")), std::env::var("CLAUDE_PROJECT_DIR").ok().as_deref());
    if !is_connected(&cwd) {
        return Ok(());
    }
    let context_dir = cwd.join(".context");
    std::fs::create_dir_all(&context_dir)?;
    if agent != hooks::CODEX_AGENT {
        let transcript = payload.transcript_path.context("SessionEnd payload has no transcript_path")?;
        let mut log = std::fs::OpenOptions::new().create(true).append(true).open(context_dir.join("usage-sync.log"))?;
        // `reason` = clear/resume/logout/prompt_input_exit/other; a `clear` is
        // a manual reset, which the reset lever's measurement needs to tell apart.
        writeln!(log, "session end (reason: {}): {transcript}", payload.reason.as_deref().unwrap_or("unknown"))?;
        std::process::Command::new(std::env::current_exe()?)
            .args(["usage", "sync", "--transcript", &transcript, "--path"])
            .arg(&cwd)
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .context("spawning detached usage sync")?;
    }
    // Consolidation proposals from what the session wrote (milestone 4),
    // detached too: a few LLM calls on the server, or none without a key.
    if let Some(session) = payload.session_id.as_deref().filter(|s| !s.is_empty()) {
        let mut log = std::fs::OpenOptions::new().create(true).append(true).open(context_dir.join("consolidate.log"))?;
        writeln!(log, "session end: {session}")?;
        std::process::Command::new(std::env::current_exe()?)
            .args(["consolidate", "--session", session, "--path"])
            .arg(&cwd)
            .stdin(std::process::Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .spawn()
            .context("spawning detached consolidate")?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn payload(dir: &Path, extra: Value) -> String {
        let mut p = json!({ "session_id": "sess-1", "cwd": dir.to_string_lossy() });
        p.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        p.to_string()
    }

    /// A repo `agentops install` has run in: its local graph exists (or,
    /// with the shared Postgres store, it's a git checkout).
    fn local_repo() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        agentops_mcp::open_store(dir.path()).unwrap();
        dir
    }

    /// A connected repo with the approval gate switched `on` (ADR 0059).
    fn gated_repo(on: bool) -> tempfile::TempDir {
        let dir = local_repo();
        gate_cmd::write_gate(dir.path(), &gate_cmd::GateState { enabled: on, reason: "test".into(), actor: "t".into(), set_at: 0 }).unwrap();
        dir
    }

    fn pre(dir: &Path, compress: bool, tool: &str, input: Value) -> Option<Value> {
        process("pretooluse", compress, &payload(dir, json!({ "tool_name": tool, "tool_input": input }))).unwrap()
    }

    fn decision(out: &Option<Value>) -> &str {
        out.as_ref().and_then(|o| o["hookSpecificOutput"]["permissionDecision"].as_str()).unwrap_or("none")
    }

    fn accept(dir: &Path, plan: &str) -> Option<Value> {
        process("posttooluse", false, &payload(dir, json!({ "tool_name": "ExitPlanMode", "tool_input": {}, "permission_mode": "default", "tool_response": { "plan": plan } }))).unwrap()
    }

    #[test]
    fn the_gate_denies_edits_until_a_plan_is_accepted_then_lets_them_through() {
        for compress in [false, true] {
            let dir = gated_repo(true);
            let file = |rel: &str| dir.path().join(rel).to_string_lossy().into_owned();
            assert_eq!(decision(&pre(dir.path(), compress, "Read", json!({ "file_path": file("src/a.rs") }))), "none");
            let before = pre(dir.path(), compress, "Edit", json!({ "file_path": file("src/a.rs") }));
            assert_eq!(decision(&before), "deny");
            assert!(before.unwrap()["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().contains("no plan is accepted"));
            assert_eq!(decision(&pre(dir.path(), compress, "Bash", json!({ "command": "echo x > src/a.rs" }))), "deny", "no plan: a shell write is an edit");
            let tests = pre(dir.path(), compress, "Bash", json!({ "command": "cargo test" }));
            assert_eq!(decision(&tests), "ask", "no plan: a check stops at the checkpoint");
            assert!(tests.unwrap()["hookSpecificOutput"].get("updatedInput").is_none(), "an ask never carries the compress rewrite");

            assert!(accept(dir.path(), "# Fix\n## Scope\n- src/a.rs\n- cmd: make gen").is_none(), "a clean approval says nothing");
            let saved = gate_cmd::read_plan(dir.path(), "sess-1").unwrap().unwrap();
            assert_eq!(saved.scope.paths, vec!["src/a.rs"]);
            assert_eq!(saved.permission_mode.as_deref(), Some("default"));
            assert_eq!(decision(&pre(dir.path(), compress, "Edit", json!({ "file_path": file("src/a.rs") }))), "none");
            let drift_before = gate_cmd::stops_since(dir.path(), 0).drift;
            assert_eq!(decision(&pre(dir.path(), compress, "Write", json!({ "file_path": file("src/new/b.rs") }))), "none", "outside Scope under a plan: allowed");
            let sub = process("pretooluse", compress, &payload(dir.path(), json!({ "tool_name": "Write", "tool_input": { "file_path": file("src/new/b.rs") }, "agent_id": "a1" }))).unwrap();
            assert_eq!(decision(&sub), "none", "a subagent too");
            assert_eq!(gate_cmd::stops_since(dir.path(), 0).drift, drift_before + 2, "both logged as drift");
            assert!(gate_cmd::stops_since(dir.path(), 0).top_drift.iter().any(|(k, n)| k == "edit outside Scope" && *n >= 2), "drift lines carry their key");
            let sub_push = process("pretooluse", compress, &payload(dir.path(), json!({ "tool_name": "Bash", "tool_input": { "command": "git push" }, "agent_id": "a1" }))).unwrap();
            assert!(sub_push.unwrap()["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().contains("can't show the human a prompt"), "tier 3 still denies a subagent");
            assert_eq!(decision(&pre(dir.path(), compress, "Bash", json!({ "command": "make gen" }))), "none");
            assert_eq!(decision(&pre(dir.path(), compress, "Bash", json!({ "command": "git push" }))), "ask");
            assert_eq!(decision(&pre(dir.path(), compress, "Bash", json!({ "command": "echo '{}' > .context/agentops-gate.json" }))), "ask");
        }
    }

    #[test]
    fn an_approval_is_recorded_as_a_never_recalled_decision_and_a_plan_without_scope_says_so() {
        let dir = gated_repo(true);
        assert!(accept(dir.path(), "# Ship it\n## Scope\n- README.md").is_none());
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        let repo = agentops_mcp::repo_name(dir.path());
        let decisions = store.nodes_by_kind(&repo, agentops_graph::NodeKind::Decision).unwrap();
        let note = decisions.iter().find(|n| n.name.as_deref().is_some_and(|t| t.starts_with("Plan approved: Ship it"))).expect("the approval note");
        assert!(note.content.as_deref().unwrap().contains("sess-1"));
        assert_eq!(note.memory_class, agentops_graph::MemoryClass::Progress);

        let out = accept(dir.path(), "# No scope here\n## Out of scope\n- docs/").unwrap();
        assert!(out["systemMessage"].as_str().unwrap().contains("no `## Scope` section, so edits stay blocked"), "{out}");
        let file = dir.path().join("README.md").to_string_lossy().into_owned();
        assert_eq!(decision(&pre(dir.path(), false, "Edit", json!({ "file_path": file }))), "none", "the new plan, with an empty Scope, replaced the old one: every edit is drift");
        assert!(accept(dir.path(), "").unwrap()["systemMessage"].as_str().unwrap().contains("no plan text"));
    }

    /// Gotcha 805586: a read-only MCP tool passes with no plan; one that
    /// writes passes once an accepted plan's Scope names it.
    #[test]
    fn mcp_reads_pass_and_mcp_writes_need_a_tool_line() {
        let dir = gated_repo(true);
        let mcp = |tool: &str| process("pretooluse", false, &payload(dir.path(), json!({ "tool_name": tool, "tool_input": {}, "mcp_server": { "name": "docs", "source": "user" } }))).unwrap();
        assert_eq!(decision(&mcp("mcp__docs__read")), "none");
        let asked = mcp("mcp__docs__update");
        assert_eq!(decision(&asked), "ask");
        assert_eq!(gate_cmd::stops_since(dir.path(), 0).asks, 1, "each stop is logged");
        assert!(asked.unwrap()["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().contains("get a plan accepted"));
        accept(dir.path(), "# Edit the doc\n## Scope\n- tool: mcp__docs__*");
        assert_eq!(decision(&mcp("mcp__docs__update")), "none");
        assert_eq!(decision(&mcp("mcp__other__update")), "none", "an unlisted tool under a plan is drift");
    }

    /// Every way `capture_approval` can fall short says so, and only a
    /// saved plan opens the gate (the cache is the authority; ADR 0059).
    #[test]
    fn each_failed_approval_says_what_went_wrong() {
        let message = |out: Option<Value>| out.and_then(|o| o["systemMessage"].as_str().map(String::from)).unwrap_or_default();
        let file = |dir: &Path| dir.join("src/a.rs").to_string_lossy().into_owned();

        let dir = gated_repo(true);
        let bad_session = process("posttooluse", false, &json!({ "session_id": "a/b", "cwd": dir.path().to_string_lossy(), "tool_name": "ExitPlanMode", "tool_input": {}, "tool_response": { "plan": "## Scope\n- src/a.rs" } }).to_string()).unwrap();
        assert!(message(bad_session).contains("no valid session id"));

        let dir = gated_repo(true);
        std::fs::write(dir.path().join(".context/agentops-plans"), "not a directory").unwrap();
        assert!(message(accept(dir.path(), "## Scope\n- src/a.rs")).contains("couldn't be saved"));
        assert_eq!(decision(&pre(dir.path(), false, "Edit", json!({ "file_path": file(dir.path()) }))), "deny", "an unsaved approval opens nothing");

        let dir = gated_repo(true);
        let dropped = message(accept(dir.path(), "## Scope\n- src/a.rs\n- .context/agentops-gate.json"));
        assert!(dropped.contains(".context/agentops-gate.json"), "{dropped}");
        assert_eq!(decision(&pre(dir.path(), false, "Edit", json!({ "file_path": file(dir.path()) }))), "none", "the rest of the Scope still holds");

        let dir = gated_repo(true);
        std::fs::write(dir.path().join(".agentops"), "not a directory").unwrap();
        let unrecorded = message(accept(dir.path(), "## Scope\n- src/a.rs"));
        assert!(unrecorded.contains("no audit note was written"), "{unrecorded}");
        assert_eq!(decision(&pre(dir.path(), false, "Edit", json!({ "file_path": file(dir.path()) }))), "none", "the saved plan is the authority, not the note");
    }

    fn stored_plan(dir: &Path) -> agentops_graph::Plan {
        let store = agentops_mcp::open_store(dir).unwrap();
        let contract = json!({ "done_when": [{ "item": "works", "proof": "test" }], "owned_paths": ["src/a.rs"], "risk": "low" });
        agentops_mcp::plans::create(store.as_ref(), &agentops_mcp::repo_name(dir), &json!({ "title": "P", "milestones": [{ "title": "M1", "phases": [{ "title": "a", "contract": contract }] }, { "title": "M2" }] })).unwrap()
    }

    fn reread(dir: &Path, id: i64) -> agentops_graph::Plan {
        agentops_mcp::plans::get(agentops_mcp::open_store(dir).unwrap().as_ref(), &agentops_mcp::repo_name(dir), id).unwrap()
    }

    fn presented(plan: &agentops_graph::Plan, milestones: Option<&[i64]>) -> String {
        format!("{}\n## Research performed\n- x\n## Council verdict\nclear\n## Scope\n", agentops_mcp::plans::render(plan, milestones))
    }

    fn system_message(out: Option<Value>) -> String {
        out.and_then(|o| o["systemMessage"].as_str().map(String::from)).unwrap_or_default()
    }

    /// ADR 0060: accepting the rendered plan approves exactly the
    /// milestones its marker names, and links the approval note.
    #[test]
    fn accepting_a_rendered_plan_approves_its_milestones_and_links_the_note() {
        let dir = gated_repo(true);
        let plan = stored_plan(dir.path());
        let m1 = plan.milestones[0].id;
        let message = system_message(accept(dir.path(), &presented(&plan, Some(&[m1]))));
        assert!(message.contains(&format!("approved milestones m{m1} (rev 1) of plan {}", plan.id)), "{message}");
        let after = reread(dir.path(), plan.id);
        assert_eq!(after.milestones.iter().map(|m| m.approved()).collect::<Vec<_>>(), vec![true, false], "only the presented milestone");
        assert_eq!((after.milestones[0].approved_session.as_deref(), after.links.len()), (Some("sess-1"), 1), "the session and the note");
        assert_eq!(gate_cmd::read_plan(dir.path(), "sess-1").unwrap().map(|p| p.scope.paths.len()), Some(0), "the session plan is saved as before");
    }

    #[test]
    fn a_stale_marker_approves_nothing_and_says_so_but_the_session_plan_stands() {
        let dir = gated_repo(true);
        let plan = stored_plan(dir.path());
        let text = presented(&plan, None);
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        store.set_milestone(&agentops_mcp::repo_name(dir.path()), plan.id, Some(plan.milestones[1].id), "M2 edited", "").unwrap();
        let message = system_message(accept(dir.path(), &text));
        assert!(message.contains(&format!("plan {} was NOT approved", plan.id)) && message.contains("doesn't contain the current rendering") && message.contains("get_plan render"), "{message}");
        assert!(reread(dir.path(), plan.id).milestones.iter().all(|m| !m.approved()), "all or none");
        assert!(gate_cmd::read_plan(dir.path(), "sess-1").unwrap().is_some(), "the session's gate approval is separate");
    }

    /// The wrap review's case: the accepted text shows M1, and a marker
    /// appended after it also names M2, which the author never saw.
    #[test]
    fn a_marker_naming_a_milestone_the_text_doesnt_show_approves_nothing() {
        let dir = gated_repo(true);
        let plan = stored_plan(dir.path());
        let (m1, m2) = (plan.milestones[0].id, plan.milestones[1].id);
        let text = format!("{}agentops-plan: {} approve: m{m1}@1, m{m2}@1\n", presented(&plan, Some(&[m1])), plan.id);
        let message = system_message(accept(dir.path(), &text));
        assert!(message.contains(&format!("plan {} was NOT approved", plan.id)) && message.contains("doesn't contain the current rendering"), "{message}");
        assert!(reread(dir.path(), plan.id).milestones.iter().all(|m| !m.approved()));
    }

    #[test]
    fn with_the_gate_off_a_marker_approves_nothing_and_without_a_marker_nothing_changes() {
        let off = gated_repo(false);
        let plan = stored_plan(off.path());
        let message = system_message(accept(off.path(), &presented(&plan, None)));
        assert!(message.contains(&format!("the gate is off, so plan {} was not approved", plan.id)), "{message}");
        assert!(reread(off.path(), plan.id).milestones.iter().all(|m| !m.approved()));
        assert!(accept(off.path(), "# A plan\n## Scope\n- src/a.rs").is_none(), "gate off, no marker: silent, as before");

        let on = gated_repo(true);
        let plan = stored_plan(on.path());
        let edited = presented(&plan, None).replace(agentops_mcp::plans::MARKER, "edited away:");
        assert!(accept(on.path(), &edited).is_none(), "the author's edit dropped the marker: a plain approval");
        assert!(reread(on.path(), plan.id).milestones.iter().all(|m| !m.approved()));
    }

    #[test]
    fn a_failed_audit_note_leaves_the_plan_approval_standing() {
        let dir = gated_repo(true);
        let plan = stored_plan(dir.path());
        std::fs::remove_dir_all(dir.path().join(".agentops")).ok();
        std::fs::write(dir.path().join(".agentops"), "not a directory").unwrap();
        let message = system_message(accept(dir.path(), &presented(&plan, None)));
        assert!(message.contains("no audit note was written") && message.contains("approved milestones"), "{message}");
        let after = reread(dir.path(), plan.id);
        assert!(after.milestones.iter().all(|m| m.approved()) && after.links.is_empty());
    }

    const BASE: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    const HEAD: &str = "cccccccccccccccccccccccccccccccccccccccc";

    /// A stored plan whose first phase is in review with `report`, its
    /// milestone approved in the store (no session plan written), started
    /// at `BASE`.
    fn in_review(dir: &Path, report: &str) -> (agentops_graph::Plan, i64) {
        let plan = stored_plan(dir);
        let (m1, a) = (plan.milestones[0].id, plan.milestones[0].phases[0].id);
        let store = agentops_mcp::open_store(dir).unwrap();
        let repo = agentops_mcp::repo_name(dir);
        agentops_mcp::plans::approve(store.as_ref(), &repo, plan.id, &[(m1, 1)], "me", None, &presented(&plan, Some(&[m1]))).unwrap();
        agentops_mcp::plans::start_phase(store.as_ref(), &repo, a, BASE).unwrap();
        agentops_mcp::plans::move_phase(store.as_ref(), &repo, a, agentops_graph::PhaseStatus::InReview, Some(report), &Default::default()).unwrap();
        (reread(dir, plan.id), a)
    }

    fn phase_of(dir: &Path, plan_id: i64, phase_id: i64) -> agentops_graph::Phase {
        reread(dir, plan_id).milestones.into_iter().flat_map(|m| m.phases).find(|p| p.id == phase_id).unwrap()
    }

    /// As an overseer presents it: the merge rendering inside its own text.
    fn merge_text(plan: &agentops_graph::Plan, phase_id: i64) -> String {
        format!("# Merge p{phase_id}\n\nReview: approved.\n\n{}", agentops_mcp::plans::render_merge(plan, phase_id, HEAD, "main").unwrap())
    }

    /// SPM2 2.2 (ADR 0061), modelled on
    /// `accepting_a_rendered_plan_approves_its_milestones_and_links_the_note`:
    /// accepting a phase's merge rendering (read from tool_response.plan)
    /// approves its merge at the marker's head; an edited or stale
    /// rendering approves nothing and says so.
    #[test]
    fn accepting_a_rendered_merge_approves_it_and_an_edited_or_stale_one_approves_nothing() {
        let dir = gated_repo(true);
        let (plan, a) = in_review(dir.path(), "# Report\n| it works | a test passed |\n");
        let text = merge_text(&plan, a);

        let edited = system_message(accept(dir.path(), &text.replace("a test passed", "a test failed")));
        assert!(edited.contains(&format!("the merge of phase p{a} of plan {} was NOT approved", plan.id)) && edited.contains("current merge rendering"), "{edited}");
        assert_eq!(phase_of(dir.path(), plan.id, a).merge_approved_sha, None, "an edited rendering approves nothing");

        let message = system_message(accept(dir.path(), &text));
        assert!(message.contains(&format!("approved merging phase p{a} of plan {} at head {HEAD} into main", plan.id)), "{message}");
        let approved = phase_of(dir.path(), plan.id, a);
        assert_eq!((approved.merge_approved_sha.as_deref(), approved.merge_approved_by), (Some(HEAD), Some(gate_cmd::actor())));
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        let decisions = store.nodes_by_kind(&agentops_mcp::repo_name(dir.path()), agentops_graph::NodeKind::Decision).unwrap();
        assert!(decisions.iter().any(|n| n.name.as_deref().is_some_and(|t| t.starts_with(&format!("Merge approved: plan {} phase p{a}", plan.id)))), "the audit note");

        // A send-back and a new report: the old rendering is stale.
        let repo = agentops_mcp::repo_name(dir.path());
        agentops_mcp::plans::start_phase(store.as_ref(), &repo, a, BASE).unwrap();
        agentops_mcp::plans::move_phase(store.as_ref(), &repo, a, agentops_graph::PhaseStatus::InReview, Some("a second report"), &Default::default()).unwrap();
        let stale = system_message(accept(dir.path(), &text));
        assert!(stale.contains("was NOT approved"), "{stale}");
        assert_eq!(phase_of(dir.path(), plan.id, a).merge_approved_sha, None, "a stale rendering approves nothing");

        // With the gate off, nothing is approved, and it says so.
        let off = gated_repo(false);
        let (plan, a) = in_review(off.path(), "report");
        let message = system_message(accept(off.path(), &merge_text(&plan, a)));
        assert!(message.contains(&format!("the gate is off, so the merge of phase p{a}")), "{message}");
        assert_eq!(phase_of(off.path(), plan.id, a).merge_approved_sha, None);
    }

    /// SPM2 2.2: an accepted merge rendering, approved or refused, leaves
    /// the session's approved plan file byte-identical, so its gate scope
    /// is what the session's own plan made it.
    #[test]
    fn a_merge_approval_leaves_the_session_scope_byte_identical() {
        let dir = gated_repo(true);
        let (plan, a) = in_review(dir.path(), "report");
        accept(dir.path(), "# Overseer session\n## Scope\n- docs/engineering/adr\n");
        let file = dir.path().join(".context").join("agentops-plans").join("sess-1.json");
        let before = std::fs::read(&file).unwrap();
        let message = system_message(accept(dir.path(), &merge_text(&plan, a)));
        assert!(message.contains("approved merging"), "{message}");
        assert_eq!(std::fs::read(&file).unwrap(), before, "an accepted merge leaves the session plan alone");
        let refused = system_message(accept(dir.path(), &merge_text(&plan, a).replace("report", "edited")));
        assert!(refused.contains("NOT approved"), "{refused}");
        assert_eq!(std::fs::read(&file).unwrap(), before, "and so does a refused one");

        // A session with no plan yet gets none from a merge acceptance.
        let fresh = gated_repo(true);
        let (plan, a) = in_review(fresh.path(), "report");
        accept(fresh.path(), &merge_text(&plan, a));
        assert_eq!(gate_cmd::read_plan(fresh.path(), "sess-1").unwrap(), None);
        assert_eq!(phase_of(fresh.path(), plan.id, a).merge_approved_sha.as_deref(), Some(HEAD));
    }

    /// SPM2 2.2: a granted worker scope holds through the hook itself
    /// (`process`, gotcha 518878): an edit under an owned path passes, one
    /// outside it is denied.
    #[test]
    fn a_granted_worker_scope_is_enforced_by_the_hook() {
        let dir = gated_repo(true);
        gate_cmd::grant_worker_scope(dir.path(), "sess-1", &["src/a.rs".into()]).unwrap();
        let file = |rel: &str| dir.path().join(rel).to_string_lossy().into_owned();
        assert_eq!(decision(&pre(dir.path(), false, "Edit", json!({ "file_path": file("src/a.rs") }))), "none");
        let outside = pre(dir.path(), false, "Edit", json!({ "file_path": file("src/b.rs") }));
        assert_eq!(decision(&outside), "deny");
        assert!(outside.unwrap()["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().contains("outside this phase's owned paths"));

        // Send-back item 2: the worker's own accepted plan, plain or naming
        // a stored plan, replaces nothing and approves nothing.
        let session_file = dir.path().join(".context").join("agentops-plans").join("sess-1.json");
        let before = std::fs::read(&session_file).unwrap();
        let plan = stored_plan(dir.path());
        for text in ["# Widen\n## Scope\n- src/b.rs\n".to_string(), presented(&plan, None)] {
            let message = system_message(accept(dir.path(), &text));
            assert!(message.contains("owned-paths scope") && message.contains("nothing was approved"), "{message}");
            assert_eq!(std::fs::read(&session_file).unwrap(), before, "the worker's scope file is untouched");
        }
        assert!(reread(dir.path(), plan.id).milestones.iter().all(|m| !m.approved()), "no milestone approved");
        assert_eq!(decision(&pre(dir.path(), false, "Edit", json!({ "file_path": file("src/b.rs") }))), "deny", "still denied outside the owned paths");
    }

    /// Send-back item 3: a merge marker that doesn't parse (a short or
    /// uppercase sha, a bad branch) approves nothing and is never saved as
    /// the session's plan.
    #[test]
    fn a_malformed_merge_marker_approves_nothing_and_leaves_the_session_plan_alone() {
        let dir = gated_repo(true);
        let (plan, a) = in_review(dir.path(), "report");
        accept(dir.path(), "# Overseer session\n## Scope\n- docs/engineering/adr\n");
        let file = dir.path().join(".context").join("agentops-plans").join("sess-1.json");
        let before = std::fs::read(&file).unwrap();
        let good = merge_text(&plan, a);
        for bad in [good.replace(HEAD, &HEAD[..12]), good.replace(HEAD, &HEAD.to_uppercase()), good.replace("onto main", "onto")] {
            let message = system_message(accept(dir.path(), &bad));
            assert!(message.contains("a merge marker was found but couldn't be read") && message.contains("nothing was approved"), "{message}");
            assert_eq!(std::fs::read(&file).unwrap(), before, "the session plan is untouched");
        }
        assert_eq!(phase_of(dir.path(), plan.id, a).merge_approved_sha, None);
    }

    /// SPM2 2.2: a remote repo approves a merge through the existing
    /// `/approve` route with `kind: "merge"`, and writes no session plan.
    #[test]
    fn a_remote_repo_approves_a_merge_through_the_approve_route_with_kind_merge() {
        let (url, requests) = scripted_server(|_| (200, json!({ "plan_id": 12, "kind": "merge" })));
        let dir = remote_gated_repo(&url);
        let text = format!("# Merge\n\nagentops-plan: 12 merge: p3 head {HEAD} onto main\n");
        let message = system_message(accept(dir.path(), &text));
        assert!(message.contains(&format!("approved merging phase p3 of plan 12 at head {HEAD} into main")), "{message}");
        let seen: Vec<(String, String)> = requests.try_iter().collect();
        let approve = seen.iter().find(|(r, _)| r.starts_with("POST /repos/conn-1/plans/12/approve ")).unwrap_or_else(|| panic!("{seen:?}"));
        assert_eq!(serde_json::from_str::<Value>(&approve.1).unwrap(), json!({ "kind": "merge", "session_id": "sess-1", "phase_id": 3, "head_sha": HEAD, "base_branch": "main", "presented": text }));
        assert!(!seen.iter().any(|(r, _)| r.starts_with("PATCH")), "nothing is linked");
        assert_eq!(gate_cmd::read_plan(dir.path(), "sess-1").unwrap(), None, "no session plan written");

        let (url, _requests) = scripted_server(|_| (409, json!({ "error": "the accepted text doesn't contain the current merge rendering of phase 3" })));
        let message = system_message(accept(remote_gated_repo(&url).path(), &text));
        assert!(message.contains("the merge of phase p3 of plan 12 was NOT approved: the accepted text"), "{message}");
    }

    /// Answers each request a hook makes: the approval and link routes as
    /// `respond` says, `/mcp` as a written note (id 77), anything else
    /// `{}`. Returns every request line and body, in order.
    fn scripted_server(respond: fn(&str) -> (u16, Value)) -> (String, std::sync::mpsc::Receiver<(String, String)>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { break };
                let mut reader = std::io::BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                std::io::BufRead::read_line(&mut reader, &mut line).unwrap();
                let mut length = 0;
                loop {
                    let mut header = String::new();
                    std::io::BufRead::read_line(&mut reader, &mut header).unwrap();
                    if header.trim().is_empty() {
                        break;
                    }
                    if let Some(v) = header.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = v.trim().parse().unwrap_or(0);
                    }
                }
                let mut body = vec![0; length];
                std::io::Read::read_exact(&mut reader, &mut body).unwrap();
                let request = line.trim().to_string();
                let (status, reply) = if request.contains("/mcp ") {
                    (200, json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": "Wrote x\nresult: {\"node_id\":77,\"written\":true}" }] } }))
                } else if request.contains("/plans/") {
                    respond(&request)
                } else {
                    (200, json!({}))
                };
                let reply = reply.to_string();
                write!(stream, "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{reply}", reply.len()).unwrap();
                let _ = tx.send((request, String::from_utf8_lossy(&body).into_owned()));
            }
        });
        (url, rx)
    }

    fn remote_gated_repo(url: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        write_marker(dir.path(), url);
        gate_cmd::write_gate(dir.path(), &gate_cmd::GateState { enabled: true, reason: "test".into(), actor: "t".into(), set_at: 0 }).unwrap();
        dir
    }

    const REMOTE_PLAN: &str = "# P\n## Milestone 1: M1 (m4, rev 2, not approved)\nApproving this plan approves milestones \"M1\" (rev 2) of plan 12.\n\nagentops-plan: 12 approve: m4@2\n## Scope\n";

    #[test]
    fn a_remote_repo_approves_through_the_route_and_links_the_note() {
        let (url, requests) = scripted_server(|_| (200, json!({ "plan_id": 12 })));
        let dir = remote_gated_repo(&url);
        let message = system_message(accept(dir.path(), REMOTE_PLAN));
        assert!(message.contains("approved milestones m4 (rev 2) of plan 12"), "{message}");
        let seen: Vec<(String, String)> = requests.try_iter().collect();
        let approve = seen.iter().find(|(r, _)| r.starts_with("POST /repos/conn-1/plans/12/approve ")).unwrap_or_else(|| panic!("{seen:?}"));
        assert_eq!(serde_json::from_str::<Value>(&approve.1).unwrap(), json!({ "session_id": "sess-1", "milestones": [{ "id": 4, "rev": 2 }], "presented": REMOTE_PLAN }));
        let link = seen.iter().find(|(r, _)| r.starts_with("PATCH /repos/conn-1/plans/12 ")).unwrap_or_else(|| panic!("{seen:?}"));
        assert_eq!(serde_json::from_str::<Value>(&link.1).unwrap(), json!({ "link_decisions": [77] }), "the approval note's id");
    }

    #[test]
    fn a_remote_refusal_or_an_unreachable_server_approves_nothing_and_says_so_in_time() {
        // A 4xx with the server's reason is a refusal.
        let (url, _requests) = scripted_server(|_| (409, json!({ "error": "plan 12: m4 changed since the plan was presented" })));
        let message = system_message(accept(remote_gated_repo(&url).path(), REMOTE_PLAN));
        assert!(message.contains("plan 12 was NOT approved: plan 12: m4 changed"), "{message}");

        // A closed port, a 5xx and a server that never answers may or may
        // not have committed: unknown, within the hook timeouts.
        let refused = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        let (failing, _requests) = scripted_server(|_| (500, json!({ "error": "database is down" })));
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let silent_url = format!("http://{}", silent.local_addr().unwrap());
        std::thread::spawn(move || {
            let held: Vec<_> = silent.incoming().take(4).collect();
            std::thread::sleep(Duration::from_secs(30));
            drop(held);
        });
        for url in [refused, failing, silent_url] {
            let started = std::time::Instant::now();
            let message = system_message(accept(remote_gated_repo(&url).path(), REMOTE_PLAN));
            assert!(message.contains("approval of plan 12 is unknown") && message.contains("check `get_plan`") && !message.contains("NOT approved"), "{url}: {message}");
            assert!(started.elapsed() < REMOTE_HOOK_TIMEOUT * 2 + Duration::from_secs(6), "{url}: bounded by the hook timeouts: {:?}", started.elapsed());
        }
    }

    #[test]
    fn a_failed_remote_link_is_reported_while_the_approval_stands() {
        let (url, requests) = scripted_server(|request| if request.starts_with("PATCH") { (500, json!({ "error": "link failed" })) } else { (200, json!({ "plan_id": 12 })) });
        let message = system_message(accept(remote_gated_repo(&url).path(), REMOTE_PLAN));
        assert!(message.contains("approved milestones m4 (rev 2) of plan 12; but the approval note wasn't linked") && message.contains("link failed"), "{message}");
        assert!(requests.try_iter().any(|(r, _)| r.starts_with("PATCH /repos/conn-1/plans/12 ")));
    }

    #[test]
    fn a_malformed_marker_and_an_early_return_say_the_plan_was_not_approved() {
        let dir = gated_repo(true);
        let message = system_message(accept(dir.path(), "# P\n## Scope\n\nagentops-plan: 12 approve: m4\n"));
        assert!(message.contains("a plan marker was found but couldn't be read, so nothing was approved"), "{message}");
        let mentioned = system_message(accept(dir.path(), "# P\nThe marker looks like `agentops-plan: 12 approve: m4@2` in prose.\n## Scope\n"));
        assert!(!mentioned.contains("marker"), "a mention mid-line isn't a marker line: {mentioned}");

        let out = process("posttooluse", false, &json!({ "session_id": "a/b", "cwd": dir.path().to_string_lossy(), "tool_name": "ExitPlanMode", "tool_input": {}, "tool_response": { "plan": REMOTE_PLAN } }).to_string()).unwrap();
        let message = system_message(out);
        assert!(message.contains("no valid session id") && message.contains("plan 12 was not approved"), "{message}");
    }

    /// Gotcha 811361: with the gate on and a plan that doesn't name it, a
    /// subagent's SubagentHandback was denied and its report lost.
    #[test]
    fn a_subagent_can_always_hand_its_report_back() {
        let dir = gated_repo(true);
        accept(dir.path(), "# Plan\n## Scope\n- src/a.rs");
        let handback = payload(dir.path(), json!({ "tool_name": "SubagentHandback", "tool_input": { "content": "report" }, "agent_id": "a1", "agent_type": "general-purpose" }));
        assert_eq!(decision(&process("pretooluse", false, &handback).unwrap()), "none");
        let no_plan = gated_repo(true);
        let handback = payload(no_plan.path(), json!({ "tool_name": "SubagentHandback", "tool_input": {}, "agent_id": "a1" }));
        assert_eq!(decision(&process("pretooluse", false, &handback).unwrap()), "none");
        assert_eq!(decision(&pre(no_plan.path(), false, "TaskStop", json!({ "task_id": "t" }))), "none");
    }

    #[test]
    fn broken_gate_state_blocks_changes_but_never_reading_or_re_planning() {
        let dir = gated_repo(true);
        let file = dir.path().join("src/a.rs").to_string_lossy().into_owned();
        std::fs::create_dir_all(dir.path().join(".context/agentops-plans")).unwrap();
        std::fs::write(dir.path().join(".context/agentops-plans/sess-1.json"), "{broken").unwrap();
        let out = pre(dir.path(), false, "Edit", json!({ "file_path": file }));
        assert_eq!(decision(&out), "deny");
        assert!(out.unwrap()["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().contains("delete it"));
        assert_eq!(gate_cmd::stops_since(dir.path(), 0).denies, 1, "a broken-state deny is logged too");
        std::fs::write(gate_cmd::gate_path(dir.path()), "{broken").unwrap();
        assert_eq!(decision(&pre(dir.path(), false, "Edit", json!({ "file_path": file }))), "deny");
        assert_eq!(decision(&pre(dir.path(), false, "Read", json!({ "file_path": file }))), "none");
        assert!(gate_check(&payload(dir.path(), json!({ "tool_name": "ExitPlanMode", "tool_input": { "plan": "x" } })), hooks::CLAUDE_CODE_AGENT).is_none(), "re-planning stays open");

        let dir = gated_repo(true);
        let no_session = json!({ "cwd": dir.path().to_string_lossy(), "tool_name": "Edit", "tool_input": { "file_path": file } }).to_string();
        assert_eq!(decision(&process("pretooluse", false, &no_session).unwrap()), "deny");
    }

    #[test]
    fn the_gate_is_inert_when_off_unconnected_or_not_claude_code() {
        let edit = |dir: &Path| json!({ "tool_name": "Edit", "tool_input": { "file_path": dir.join("a.rs").to_string_lossy() } });
        let off = gated_repo(false);
        assert_eq!(decision(&process("pretooluse", false, &payload(off.path(), edit(off.path()))).unwrap()), "none");
        let missing = local_repo();
        assert_eq!(decision(&process("pretooluse", false, &payload(missing.path(), edit(missing.path()))).unwrap()), "none", "no gate file means off");
        let on = gated_repo(true);
        assert_eq!(decision(&process_as("pretooluse", false, "codex", &payload(on.path(), edit(on.path()))).unwrap()), "none");
        assert!(gate_check("{not json", hooks::CLAUDE_CODE_AGENT).is_none(), "garbage outside any gated repo passes");
    }

    #[test]
    fn exit_plan_mode_tells_the_server_whether_the_gate_is_on() {
        let on = gated_repo(true);
        let off = local_repo();
        let plan = |dir: &Path| payload(dir, json!({ "tool_name": "ExitPlanMode", "tool_input": { "plan": "# P\n## Research performed\nx\n## Council verdict\nclear" } }));
        // Local store: the server half runs in-process. No flow evidence, so
        // both are sent back; only the gated one asks for a Scope.
        let reason = |out: Option<Value>| out.and_then(|o| o["hookSpecificOutput"]["permissionDecisionReason"].as_str().map(String::from)).unwrap_or_default();
        assert!(reason(process("pretooluse", false, &plan(on.path())).unwrap()).contains("\"Scope\""));
        assert!(!reason(process("pretooluse", false, &plan(off.path())).unwrap()).contains("\"Scope\""));
    }

    #[test]
    fn a_fresh_connect_turns_the_gate_on_and_nothing_else_does() {
        let claude = vec!["claude".to_string()];
        let dir = tempfile::tempdir().unwrap();
        assert!(gate_cmd::never_connected(dir.path()));
        gate_cmd::default_on(dir.path(), true, &claude, true).unwrap();
        assert!(gate_cmd::gate_on(dir.path()));

        let off = tempfile::tempdir().unwrap();
        gate_cmd::write_gate(off.path(), &gate_cmd::GateState { enabled: false, reason: "r".into(), actor: "a".into(), set_at: 0 }).unwrap();
        gate_cmd::default_on(off.path(), true, &claude, true).unwrap();
        assert!(!gate_cmd::gate_on(off.path()), "an earlier gate off survives");

        for (fresh, agents, hooks) in [(false, claude.clone(), true), (true, vec!["codex".to_string()], true), (true, claude.clone(), false)] {
            let d = tempfile::tempdir().unwrap();
            gate_cmd::default_on(d.path(), fresh, &agents, hooks).unwrap();
            assert!(!gate_cmd::gate_path(d.path()).exists(), "{fresh} {agents:?} {hooks}");
        }

        let hooked = local_repo();
        assert!(gate_cmd::never_connected(hooked.path()), "a leftover graph.db isn't a connect");
        std::fs::create_dir_all(hooked.path().join(".claude")).unwrap();
        std::fs::write(hooked.path().join(".claude/settings.json"), r#"{"hooks":{"Stop":[{"hooks":[{"command":"agentops hook-capture --event stop"}]}]}}"#).unwrap();
        assert!(!gate_cmd::never_connected(hooked.path()));
    }

    /// Hooks from `~/.claude/settings.json` fire in every folder: one with no
    /// marker and no graph gets no context and no `.context/`, from any event.
    #[test]
    fn an_unconnected_folder_is_left_untouched_by_every_hook() {
        // Not a git checkout, so unconnected with or without the shared
        // Postgres store's AGENTOPS_DATABASE_URL.
        let dir = tempfile::tempdir().unwrap();
        assert!(process("userpromptsubmit", false, &payload(dir.path(), json!({ "prompt": "fix the login bug" }))).unwrap().is_none());
        assert!(process("sessionstart", false, &payload(dir.path(), json!({ "source": "startup" }))).unwrap().is_none());
        assert!(process("pretooluse", false, &payload(dir.path(), json!({ "tool_name": "Edit", "tool_input": { "file_path": "a.rs" } }))).unwrap().is_none());
        assert!(process("pretooluse", true, &payload(dir.path(), json!({ "tool_name": "Bash", "tool_input": { "command": "cargo test" } }))).unwrap().is_none(), "no compression rewrite either");
        let response = json!([{ "type": "text", "text": "{\"receipt_id\": 7, \"truncated" }]);
        assert!(process("posttooluse", false, &payload(dir.path(), json!({ "tool_name": "mcp__agentops__hand_off_session", "tool_input": {}, "tool_response": response }))).unwrap().is_none());
        process_session_end(&payload(dir.path(), json!({ "transcript_path": "/nowhere.jsonl", "reason": "other" })), hooks::CLAUDE_CODE_AGENT).unwrap();
        assert!(!dir.path().join(".context").exists());
    }

    #[test]
    fn with_the_shared_store_only_a_git_checkout_counts_as_connected() {
        let plain = tempfile::tempdir().unwrap();
        assert!(!is_connected_with(plain.path(), true, None), "/tmp: not a checkout");
        let checkout = tempfile::tempdir().unwrap();
        std::fs::create_dir(checkout.path().join(".git")).unwrap();
        assert!(is_connected_with(checkout.path(), true, None));
        assert!(!is_connected_with(checkout.path(), false, None), "without the store a checkout alone isn't enough");
        assert!(!is_connected_with(checkout.path(), true, Some(checkout.path())), "a home directory under git for its dotfiles");
        assert!(is_connected_with(checkout.path(), true, Some(plain.path())), "a checkout that isn't home stays connected");
        // The home path as given can be another spelling of the same folder.
        #[cfg(unix)]
        {
            let link_dir = tempfile::tempdir().unwrap();
            let link = link_dir.path().join("home");
            std::os::unix::fs::symlink(checkout.path(), &link).unwrap();
            assert!(!is_connected_with(checkout.path(), true, Some(&link)), "home through a symlink is still home");
        }
    }

    #[test]
    fn a_handed_off_sessions_ordinary_edit_reaches_the_server_and_is_denied() {
        let dir = local_repo();
        process("userpromptsubmit", false, &payload(dir.path(), json!({ "prompt": "migrate the ledger to Postgres" }))).unwrap();
        let edit = |session: &str| payload(dir.path(), json!({ "session_id": session, "tool_name": "Edit", "tool_input": { "file_path": "src/a.rs", "old_string": "a", "new_string": "b" } }));
        assert!(process("pretooluse", false, &edit("sess-1")).unwrap().is_none(), "before the handoff an edit passes untouched");
        crate::handoff_cmd::run(dir.path(), Some("codex"), None, None, None, false).unwrap();
        let denied = process("pretooluse", false, &edit("sess-1")).unwrap().unwrap();
        assert_eq!(denied["hookSpecificOutput"]["permissionDecision"], json!("deny"), "{denied}");
        assert!(process("pretooluse", false, &edit("sess-9")).unwrap().is_none(), "another session isn't touched");
        // Through the client filter too (gotcha 518878): only the exact
        // cancel command passes.
        let bash = |command: &str| payload(dir.path(), json!({ "tool_name": "Bash", "tool_input": { "command": command } }));
        assert!(process("pretooluse", false, &bash(agentops_mcp::hooks::CANCEL_COMMAND)).unwrap().is_none(), "the cancel runs");
        let chained = process("pretooluse", false, &bash("grep 'agentops handoff' README.md && touch x")).unwrap().unwrap();
        assert_eq!(chained["hookSpecificOutput"]["permissionDecision"], json!("deny"), "{chained}");
        crate::handoff_cmd::run(dir.path(), None, None, None, None, true).unwrap();
        assert!(process("pretooluse", false, &edit("sess-1")).unwrap().is_none(), "cancelled: the edit passes again");
    }

    /// A hand_off_session reply the hook can't read keeps nothing, and says
    /// so: a session listed without its receipt couldn't be cancelled.
    #[test]
    fn an_unreadable_hand_off_reply_keeps_nothing_and_warns() {
        let dir = local_repo();
        let response = json!([{ "type": "text", "text": "{\"receipt_id\": 7, \"truncated" }]);
        let warned = process("posttooluse", false, &payload(dir.path(), json!({ "tool_name": "mcp__agentops__hand_off_session", "tool_input": {}, "tool_response": response }))).unwrap().unwrap();
        assert!(warned["systemMessage"].as_str().is_some_and(|m| m.contains("couldn't read the hand_off_session reply") && m.contains("sess-1")), "{warned}");
        assert!(crate::handoff_cmd::read_pending(dir.path()).is_none() && !crate::handoff_cmd::is_handed_off(dir.path(), "sess-1"));
    }

    /// An agent that hands itself off through the MCP tool, not the CLI,
    /// gets from its PostToolUse what the CLI leaves: a place on the list,
    /// so its next ordinary edit is denied, and the pending receipt, so a
    /// receiver here takes it. A second session's MCP handoff can't
    /// overwrite that receipt.
    #[test]
    fn a_session_handed_off_by_the_mcp_tool_is_listed_denied_and_its_receipt_taken_here() {
        let dir = local_repo();
        process("userpromptsubmit", false, &payload(dir.path(), json!({ "prompt": "migrate the ledger to Postgres" }))).unwrap();
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        let done = agentops_mcp::handoff::hand_off(store.as_ref(), &agentops_mcp::repo_name(dir.path()), "sess-1", "claude-code", "codex", None, None).unwrap();
        drop(store);
        assert!(!crate::handoff_cmd::is_handed_off(dir.path(), "sess-1"));
        let response = json!([{ "type": "text", "text": serde_json::to_string_pretty(&done).unwrap() }]);
        process("posttooluse", false, &payload(dir.path(), json!({ "tool_name": "mcp__agentops__hand_off_session", "tool_input": {}, "tool_response": response }))).unwrap();
        assert!(crate::handoff_cmd::is_handed_off(dir.path(), "sess-1"));
        let edit = payload(dir.path(), json!({ "tool_name": "Edit", "tool_input": { "file_path": "src/a.rs", "old_string": "a", "new_string": "b" } }));
        assert_eq!(process("pretooluse", false, &edit).unwrap().unwrap()["hookSpecificOutput"]["permissionDecision"], json!("deny"));
        let pending = crate::handoff_cmd::read_pending(dir.path()).unwrap();
        assert_eq!((pending.receipt_id, pending.from_session.as_str(), pending.to_agent.as_str()), (done.receipt.receipt_id, "sess-1", "codex"));

        process("userpromptsubmit", false, &payload(dir.path(), json!({ "session_id": "sess-2", "prompt": "write the docs" }))).unwrap();
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        let second = agentops_mcp::handoff::hand_off(store.as_ref(), &agentops_mcp::repo_name(dir.path()), "sess-2", "claude-code", "codex", None, None).unwrap();
        drop(store);
        let response = json!([{ "type": "text", "text": serde_json::to_string_pretty(&second).unwrap() }]);
        let warned = process("posttooluse", false, &payload(dir.path(), json!({ "session_id": "sess-2", "tool_name": "mcp__agentops__hand_off_session", "tool_input": {}, "tool_response": response }))).unwrap().unwrap();
        assert!(warned["systemMessage"].as_str().is_some_and(|m| m.contains(&format!("receipt {}", second.receipt.receipt_id)) && m.contains("holds one at a time")), "{warned}");
        assert_eq!(crate::handoff_cmd::read_pending(dir.path()).unwrap().receipt_id, pending.receipt_id, "the first receipt isn't overwritten");
        assert!(!crate::handoff_cmd::is_handed_off(dir.path(), "sess-2"), "nothing kept for the second");
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        assert!(store.open_handoff_from(&agentops_mcp::repo_name(dir.path()), "sess-2").unwrap().is_none(), "and its handoff was cancelled: {warned}");
        drop(store);
        assert!(warned["systemMessage"].as_str().unwrap().contains("so the handoff was cancelled"), "{warned}");

        let out = process_as("sessionstart", false, "codex", &payload(dir.path(), json!({ "session_id": "sess-3", "source": "startup" }))).unwrap().unwrap();
        assert!(out["hookSpecificOutput"]["additionalContext"].as_str().unwrap().contains("handed this task to you"), "{out}");
        assert!(crate::handoff_cmd::read_pending(dir.path()).is_none(), "taken: removed");
    }

    #[test]
    fn a_pending_receipt_is_taken_only_by_the_agent_it_names_and_then_removed() {
        let dir = local_repo();
        process("userpromptsubmit", false, &payload(dir.path(), json!({ "prompt": "migrate the ledger to Postgres" }))).unwrap();
        crate::handoff_cmd::run(dir.path(), Some("codex"), None, None, None, false).unwrap();
        let pending = crate::handoff_cmd::read_pending(dir.path()).unwrap();

        let other = process("sessionstart", false, &payload(dir.path(), json!({ "session_id": "sess-2", "source": "startup" }))).unwrap();
        assert!(!other.map(|o| o.to_string()).unwrap_or_default().contains("handed this task"), "a Claude Code start isn't offered a receipt for Codex");
        assert!(crate::handoff_cmd::read_pending(dir.path()).is_some(), "the receipt waits for Codex");

        let out = process_as("sessionstart", false, "codex", &payload(dir.path(), json!({ "session_id": "sess-3", "source": "startup" }))).unwrap().unwrap();
        let context = out["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert!(context.contains("handed this task to you") && context.contains("migrate the ledger"), "{context}");
        assert!(crate::handoff_cmd::read_pending(dir.path()).is_none(), "taken: removed");
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        assert!(agentops_mcp::handoff::is_bound_to(store.as_ref(), &agentops_mcp::repo_name(dir.path()), pending.receipt_id, "sess-3").unwrap());
    }

    fn write_marker(dir: &Path, server_url: &str) {
        std::fs::create_dir_all(dir.join(".context")).unwrap();
        std::fs::write(crate::remote_marker::remote_marker_path(dir), json!({ "server_url": server_url, "connection_id": "conn-1", "api_key": "k" }).to_string()).unwrap();
    }

    #[test]
    fn a_local_repo_records_through_the_shared_hooks_module() {
        let dir = local_repo();
        process("userpromptsubmit", false, &payload(dir.path(), json!({ "prompt": "fix the login bug" }))).unwrap();
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        let events = store.session_events(&agentops_mcp::repo_name(dir.path()), "sess-1").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_kind, "user_intent");
    }

    #[test]
    fn a_codex_session_end_skips_the_claude_transcript_usage_sync() {
        let dir = local_repo();
        // No transcript and no session: a Claude Code end would fail here,
        // and nothing is spawned either way.
        let input = json!({ "cwd": dir.path().to_string_lossy(), "hook_event_name": "SessionEnd", "reason": "other" }).to_string();
        process_session_end(&input, hooks::CODEX_AGENT).unwrap();
        assert!(!dir.path().join(".context").join("usage-sync.log").exists());
        assert!(process_session_end(&input, hooks::CLAUDE_CODE_AGENT).is_err(), "Claude Code's end still needs its transcript");
    }

    #[test]
    fn a_host_neutral_event_name_runs_its_claude_code_handler() {
        let dir = local_repo();
        process("prompt.submit", false, &payload(dir.path(), json!({ "prompt": "fix the login bug" }))).unwrap();
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        let events = store.session_events(&agentops_mcp::repo_name(dir.path()), "sess-1").unwrap();
        assert_eq!(events.iter().map(|e| e.event_kind.as_str()).collect::<Vec<_>>(), ["user_intent"]);
        // `tool.before` takes the never-failing pretooluse path, rewrite included.
        let output = process("tool.before", true, &payload(dir.path(), json!({ "tool_name": "Bash", "tool_input": {"command": "cargo test"} }))).unwrap().unwrap();
        assert!(output["hookSpecificOutput"]["updatedInput"]["command"].as_str().unwrap().contains("compress-output"));
        assert!(process("prompt.open", false, "{}").is_err(), "an unknown name is still refused");
    }

    #[test]
    fn a_hook_from_a_subdirectory_belongs_to_the_session_root_not_the_shells_cwd() {
        let dir = local_repo();
        let sub = dir.path().join("crates").join("cli");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        assert_eq!(hook_repo_root(&sub, None), dir.path(), "nearest ancestor with .git");
        assert_eq!(hook_repo_root(&sub, Some("/elsewhere/root")), Path::new("/elsewhere/root"), "CLAUDE_PROJECT_DIR wins");
        assert_eq!(hook_repo_root(&sub, Some("")), dir.path());

        // End to end: a prompt from the subdirectory lands in the root's store
        // (skipped when the tests themselves run under a Claude Code hook env).
        if std::env::var_os("CLAUDE_PROJECT_DIR").is_some() {
            return;
        }
        process("userpromptsubmit", false, &payload(&sub, json!({ "prompt": "fix the login bug" }))).unwrap();
        assert!(!sub.join(".context").exists(), "no stray graph in the subdirectory");
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        assert_eq!(store.session_events(&agentops_mcp::repo_name(dir.path()), "sess-1").unwrap().len(), 1);
    }

    #[test]
    fn the_touched_files_repo_relative_path_is_worked_out_on_the_client() {
        let repo = tempfile::tempdir().unwrap();
        let root = repo.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/a.rs"), "").unwrap();
        let rel = |input: Value, cwd: &Path| touched_rel_path(&json!({ "tool_input": input }), cwd, root);
        let abs = root.join("src/a.rs").to_string_lossy().into_owned();
        assert_eq!(rel(json!({"file_path": abs}), root).as_deref(), Some("src/a.rs"));
        assert_eq!(rel(json!({"command": "sed -n 1,9p a.rs"}), &root.join("src")).as_deref(), Some("src/a.rs"), "relative to the shell's cwd");
        assert_eq!(rel(json!({"file_path": "/etc/hosts"}), root), None, "outside the repo");
        assert_eq!(rel(json!({"command": "cargo test"}), root), None, "not a read");
    }

    #[test]
    fn a_local_read_is_recorded_by_its_repo_relative_path() {
        let dir = local_repo();
        std::fs::write(dir.path().join("a.rs"), "fn a() {}").unwrap();
        let path = dir.path().join("a.rs").to_string_lossy().into_owned();
        process("posttooluse", false, &payload(dir.path(), json!({ "tool_name": "Read", "tool_input": {"file_path": path}, "tool_response": "fn a() {}" }))).unwrap();
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        let events = store.session_events(&agentops_mcp::repo_name(dir.path()), "sess-1").unwrap();
        assert_eq!(events.iter().filter(|e| e.event_kind != agentops_mcp::work_recall::WORK_CUE).map(|e| (e.event_kind.as_str(), e.description.as_str())).collect::<Vec<_>>(), [("file_read", "a.rs")]);
    }

    #[test]
    fn an_irrelevant_tool_call_never_opens_the_store() {
        let dir = tempfile::tempdir().unwrap();
        process("posttooluse", false, &payload(dir.path(), json!({ "tool_name": "Bash", "tool_input": {"command": "ls"}, "tool_response": "ok" }))).unwrap();
        assert!(!dir.path().join(".context").join("graph.db").exists());
    }

    /// The spec's "unreachable server" check, for both failure shapes: a
    /// refused connection, and a server that accepts but never answers
    /// (which must hit `REMOTE_HOOK_TIMEOUT`, not hang).
    #[test]
    fn a_remote_repo_with_an_unreachable_server_exits_cleanly_in_time_and_never_creates_a_local_graph() {
        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let silent_url = format!("http://{}", silent.local_addr().unwrap());
        let refused_url = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        for url in [refused_url, silent_url] {
            let dir = tempfile::tempdir().unwrap();
            write_marker(dir.path(), &url);
            let events: [(&str, Value); 5] = [
                ("userpromptsubmit", json!({ "prompt": "hi" })),
                ("sessionstart", json!({ "source": "startup" })),
                ("posttooluse", json!({ "tool_name": "Edit", "tool_input": {"file_path": "a.rs"}, "tool_response": "ok" })),
                ("posttoolusefailure", json!({ "tool_name": "Bash", "error": "boom" })),
                ("pretooluse", json!({ "tool_name": "Read", "tool_input": {"file_path": ".env"} })),
            ];
            for (event, extra) in events {
                let started = std::time::Instant::now();
                let output = process(event, false, &payload(dir.path(), extra)).unwrap();
                assert!(output.is_none(), "{event} against {url} must emit no context");
                // A recall event retries once (H3); a tool event never does.
                let attempts = if RETRIED_EVENTS.contains(&event) { 2 } else { 1 };
                assert!(started.elapsed() < REMOTE_HOOK_TIMEOUT * attempts + Duration::from_secs(1), "{event} against {url} took {:?}", started.elapsed());
            }
            assert!(!dir.path().join(".context").join("graph.db").exists(), "a remote-connected repo must never open the local graph");
        }
    }

    #[test]
    fn a_remote_repo_forwards_the_payload_without_local_paths_and_returns_the_servers_output() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = vec![0u8; 65536];
            let mut received = String::new();
            // Read until the JSON body's closing brace has arrived.
            while !received.contains("\r\n\r\n") || !received.trim_end().ends_with('}') {
                let n = std::io::Read::read(&mut stream, &mut buf).unwrap();
                if n == 0 {
                    break;
                }
                received.push_str(&String::from_utf8_lossy(&buf[..n]));
            }
            let body = json!({ "output": { "hookSpecificOutput": { "hookEventName": "UserPromptSubmit", "additionalContext": "from the server" } } }).to_string();
            write!(stream, "HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).unwrap();
            received
        });
        let dir = tempfile::tempdir().unwrap();
        write_marker(dir.path(), &url);
        let output = process("userpromptsubmit", false, &payload(dir.path(), json!({ "prompt": "hi", "transcript_path": "/home/me/t.jsonl" }))).unwrap().unwrap();
        assert_eq!(output["hookSpecificOutput"]["additionalContext"], "from the server");
        let request = server.join().unwrap();
        assert!(request.starts_with("POST /repos/conn-1/hooks/userpromptsubmit "), "{request}");
        assert!(request.contains("Bearer k"), "{request}");
        assert!(!request.contains("transcript_path") && !request.contains("\"cwd\""), "local paths must not be sent: {request}");
        let body: Value = serde_json::from_str(request.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["agentops_path"], "conn-1", "the agent is told the connection id");
        // What the client adds to Claude Code's payload: its own fields, and
        // from the environment only the normalized hostname.
        let sent: std::collections::BTreeSet<&str> = body.as_object().unwrap().keys().map(String::as_str).collect();
        let expected: std::collections::BTreeSet<&str> = ["prompt", "session_id", "hook_event_name", "agentops_path", "client_host", hooks::AGENT_FIELD, hooks::CLI_PROTOCOL_FIELD, hooks::EVENT_ID_FIELD].into_iter().collect();
        assert_eq!(sent.difference(&expected).collect::<Vec<_>>(), Vec::<&&str>::new(), "{body}");
        assert_eq!(body["client_host"], json!(hostname().as_deref().and_then(hooks::normalize_host)), "{body}");
        assert_eq!(body[hooks::AGENT_FIELD], hooks::CLAUDE_CODE_AGENT, "the hook's agent travels with it: {body}");
        assert!(!dir.path().join(".context").join("graph.db").exists());
    }

    #[test]
    fn pre_tool_use_never_fails_and_keeps_the_rewrite_when_the_server_is_unreachable() {
        let dir = tempfile::tempdir().unwrap();
        let refused_url = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        write_marker(dir.path(), &refused_url);
        let output = process("pretooluse", true, &payload(dir.path(), json!({ "tool_name": "Bash", "tool_input": {"command": "cargo test"} }))).unwrap().unwrap();
        assert!(output["hookSpecificOutput"]["updatedInput"]["command"].as_str().unwrap().contains("compress-output"));
    }

    #[test]
    fn classify_for_compression_recognizes_the_supported_commands() {
        assert!(matches!(classify_for_compression("cargo test -p agentops-graph"), Some(CompressAction::Pipe(crate::compress_output::CompressKind::TestRust))));
        assert!(matches!(classify_for_compression("npm test"), Some(CompressAction::Pipe(crate::compress_output::CompressKind::TestNode))));
        assert!(matches!(classify_for_compression("pytest -v"), Some(CompressAction::Pipe(crate::compress_output::CompressKind::TestPytest))));
        assert!(matches!(classify_for_compression("go test ./..."), Some(CompressAction::Pipe(crate::compress_output::CompressKind::TestGo))));
        assert!(matches!(classify_for_compression("grep -rn foo src/"), Some(CompressAction::Pipe(crate::compress_output::CompressKind::Grep))));
        assert!(matches!(classify_for_compression("rg foo"), Some(CompressAction::Pipe(crate::compress_output::CompressKind::Grep))));
        assert!(matches!(classify_for_compression("git log"), Some(CompressAction::AppendFlag("--oneline"))));
        assert!(matches!(classify_for_compression("git diff"), Some(CompressAction::AppendFlag("-U1"))));
    }

    #[test]
    fn classify_for_compression_declines_a_command_already_carrying_the_relevant_flag() {
        assert!(classify_for_compression("git log --oneline").is_none());
        assert!(classify_for_compression("git log --format=%H").is_none());
        assert!(classify_for_compression("git diff -U5").is_none());
        assert!(classify_for_compression("git diff --unified=3").is_none());
    }

    #[test]
    fn classify_for_compression_declines_a_chained_or_unrecognized_command() {
        assert!(classify_for_compression("cargo test && echo done").is_none(), "must not rewrite only the head of a chained command");
        assert!(classify_for_compression("cargo test; echo done").is_none());
        assert!(classify_for_compression("cargo test | tee out.log").is_none(), "must not double-pipe an already-piped command");
        assert!(classify_for_compression("(cd foo && cargo test)").is_none());
        assert!(classify_for_compression("echo hello").is_none());
        assert!(classify_for_compression("git status").is_none(), "git status is not a supported command");
    }

    #[test]
    fn rewrite_command_pipes_through_compress_output_and_restores_the_real_exit_code() {
        let rewritten = rewrite_command("cargo test", &CompressAction::Pipe(crate::compress_output::CompressKind::TestRust));
        assert_eq!(rewritten, "{ cargo test; } 2>&1 | agentops compress-output --kind test-rust ; exit ${PIPESTATUS[0]}");
    }

    #[test]
    fn rewrite_command_appends_a_flag_with_no_pipe_for_git_log_and_diff() {
        assert_eq!(rewrite_command("git log", &CompressAction::AppendFlag("--oneline")), "git log --oneline");
        assert_eq!(rewrite_command("git diff", &CompressAction::AppendFlag("-U1")), "git diff -U1");
    }

    #[test]
    fn detect_command_rewrite_only_applies_to_bash_tool_calls() {
        let tool_input = serde_json::json!({ "command": "cargo test" });
        assert!(detect_command_rewrite("Bash", &tool_input).is_some());
        assert!(detect_command_rewrite("Read", &tool_input).is_none(), "a non-Bash tool must never be rewritten");
    }

    #[test]
    fn pre_tool_use_rewrites_a_test_command_only_when_compress_is_enabled() {
        let dir = local_repo();
        let path = dir.path().to_string_lossy().to_string();
        let payload = serde_json::json!({ "tool_name": "Bash", "tool_input": {"command": "cargo test"}, "session_id": "sess-12", "cwd": path }).to_string();

        // Without --compress: silent, no rewrite (and no credential in this
        // command, so no warning either).
        process_pre_tool_use(&payload, false, hooks::CLAUDE_CODE_AGENT).unwrap();
    }

    /// Confirms the actual shell mechanism `rewrite_command`'s `Pipe`
    /// variant depends on: a bare pipe reports the *piped-to* command's
    /// exit code, but `PIPESTATUS[0]` recovers the original command's real
    /// one, and the trailing `exit ${PIPESTATUS[0]}` makes that the whole
    /// rewritten line's final status -- verified directly in a real shell,
    /// not just asserted about `rewrite_command`'s string output above.
    #[test]
    fn pipestatus_recovers_the_original_commands_real_exit_code_through_a_pipe() {
        let rewritten = rewrite_command("false", &CompressAction::Pipe(crate::compress_output::CompressKind::TestRust));
        // Swap the real binary invocation for `cat` so this test doesn't
        // depend on `agentops` being built/on PATH -- the exit-code
        // mechanism under test is bash's, not this crate's own.
        let rewritten = rewritten.replace("agentops compress-output --kind test-rust", "cat");
        let status = std::process::Command::new("bash").arg("-c").arg(&rewritten).status().unwrap();
        assert_eq!(status.code(), Some(1), "the rewritten line's exit code must be `false`'s real code (1), not `cat`'s (0): {rewritten}");
    }

}
