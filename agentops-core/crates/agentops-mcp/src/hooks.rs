//! The store-touching half of every Claude Code hook `agentops hook-capture`
//! handles. One implementation, two callers: `agentops-cli`'s hook handler
//! calls [`handle`] directly against the local store, and a repo connected
//! with `agentops connect --remote` forwards the same payload to the
//! server's `POST /repos/{id}/hooks/{event}`, which calls [`handle`] against
//! the server's store. The two paths can't drift because they run this
//! same function.
//!
//! Everything that doesn't need a store stays in `agentops-cli`
//! (`--compress` command rewriting, reading stdin, the detached
//! `sessionend` usage sync). [`is_relevant`] is also called client-side,
//! so a remote repo doesn't make an HTTP call for every ordinary tool call.
//!
//! - `posttooluse`: if a tool's own output is large enough that inlining it
//!   into context would be wasteful, redacts it and persists it in full as
//!   both a `session_events` row and a `NodeKind::ToolOutput` node (searchable
//!   via `nodes_fts`/`search_hybrid`, fetchable via `fetch_content`). Also
//!   cheaply categorizes every call (file edits, git commands, web
//!   references) into `session_events` regardless of output size, feeding
//!   `get_session_guide`.
//! - `posttoolusefailure`, `userpromptsubmit`: record narrower categories
//!   (`"error"`, `"user_intent"`) the same way.
//! - `pretooluse`: a secret-exposure warning and, when switched on, a
//!   command cue's recall (context only, never blocking); a plan check on
//!   `ExitPlanMode`; and the one denial, a write to Claude Code's own
//!   memory files, redirected to `add_note`.
//! - `sessionstart`: renders the session-resume guide on compact/resume/
//!   startup, via `session_guide::build`.
//!
//! [`handle`] returns the JSON object the hook prints on stdout, or `None`
//! when the hook has nothing to say.

use std::path::Path;

use agentops_graph::{GraphStore, NewNode, NodeKind};
use anyhow::{Context, Result};
use serde::Deserialize;
use serde_json::Value;

use crate::budget::{cap, DEFAULT_CHAR_BUDGET};

/// The `--event` names whose handling needs a store. Anything else is
/// client-only or unknown.
pub const STORE_EVENTS: &[&str] = &["posttooluse", "posttoolusefailure", "userpromptsubmit", "sessionstart", "pretooluse", "subagentstart", "stop"];

/// Host-neutral event names (H3) and the internal names they stand for.
/// Claude Code's hook names are the internal ones, so they map to
/// themselves; any host may send either. Everything past the entry points
/// (`hook-capture`, the hooks route, [`handle_with_personal`],
/// [`is_relevant`]) only ever sees internal names, and so does the wire.
const NEUTRAL_EVENTS: &[(&str, &str)] = &[
    ("session.open", "sessionstart"),
    ("prompt.submit", "userpromptsubmit"),
    ("tool.before", "pretooluse"),
    ("tool.after", "posttooluse"),
    ("tool.failed", "posttoolusefailure"),
    ("session.close", "sessionend"),
    ("turn.stop", "stop"),
];

/// The internal name for a hook event, whether it was given its
/// host-neutral or its Claude Code name; `None` for an unknown name.
pub fn canonical_event(event: &str) -> Option<&'static str> {
    NEUTRAL_EVENTS.iter().find(|(neutral, internal)| *neutral == event || *internal == event).map(|(_, internal)| *internal).or_else(|| STORE_EVENTS.iter().copied().find(|e| *e == event))
}

/// Subagent types `subagentstart` seeds. Planning and review agents: the
/// ones that read code before anything is decided. Matched exactly on the
/// payload's `agent_type`.
pub const SEEDED_AGENTS: &[&str] = &["Explore", "Plan", "plan-council-member", "plan-council-chair"];

/// Runs `event`'s store-touching logic for a raw hook `payload` against
/// `repo` in `store`. The payload's `cwd` is never used to pick the repo:
/// the caller already resolved it (from `cwd` locally, from the connection
/// on the server). Recall is lexical and graph only; see `handle_with`.
pub fn handle(store: &dyn GraphStore, repo: &str, event: &str, payload: &Value) -> Result<Option<Value>> {
    handle_with(store, repo, event, payload, None)
}

/// `handle`, with an embedder for the prompt and subagent seeds to also
/// recall by meaning (`recall_seed_with`). Only the long-running server
/// passes one, where the model stays loaded; a local hook process runs
/// `handle` and never loads it (ADR 0052).
pub fn handle_with(store: &dyn GraphStore, repo: &str, event: &str, payload: &Value, embedder: Option<&'static (dyn agentops_embeddings::Embedder + Sync)>) -> Result<Option<Value>> {
    handle_with_personal(store, repo, None, event, payload, embedder)
}

/// `handle_with`, plus the store repo of the user's personal connection
/// (milestone 5), which the server knows from the caller's account. Its
/// pins join the pin block after the repo's, and prompt and subagent seeds
/// add up to `PERSONAL_SEED_MAX` of its memories, labelled `personal`.
/// Work-time cues never use it: files and errors belong to the repo.
pub fn handle_with_personal(store: &dyn GraphStore, repo: &str, personal: Option<&str>, event: &str, payload: &Value, embedder: Option<&'static (dyn agentops_embeddings::Embedder + Sync)>) -> Result<Option<Value>> {
    let event = canonical_event(event).unwrap_or(event);
    // A session that handed its task off (H4) records nothing more.
    if event != "sessionstart" {
        if let Some(reason) = crate::handoff::refusal(store, repo, session_id(payload), crate::handoff::Layer::Hook)? {
            return Ok(handed_off_output(event, payload, &reason));
        }
    }
    match event {
        "posttooluse" => post_tool_use(store, repo, personal, payload, embedder),
        "posttoolusefailure" => post_tool_use_failure(store, repo, payload, embedder),
        "userpromptsubmit" => user_prompt_submit(store, repo, personal, payload, embedder),
        "sessionstart" => session_start(store, repo, personal, payload),
        "pretooluse" => pre_tool_use(store, repo, payload, command_cues_enabled()),
        "subagentstart" => subagent_start(store, repo, personal, payload, embedder),
        "stop" => stop(store, repo, payload),
        other => anyhow::bail!("unknown hook event '{other}'"),
    }
}

/// The one tool call a handed-off session may still make, so it can take
/// its task back. Matched exactly: a prefix let chaining and zsh's `=(...)`
/// through.
pub const CANCEL_COMMAND: &str = "agentops handoff --cancel";

/// What a handed-off session's hook returns: every tool call is denied
/// except the Bash command `CANCEL_COMMAND`, a prompt is told why, and
/// everything else is silent. Nothing is recorded.
fn handed_off_output(event: &str, payload: &Value, reason: &str) -> Option<Value> {
    match event {
        "pretooluse" => {
            let command = payload.get("tool_input").and_then(|i| i.get("command")).and_then(Value::as_str).unwrap_or_default();
            let cancel = payload.get("tool_name").and_then(Value::as_str) == Some("Bash") && command.trim() == CANCEL_COMMAND;
            (!cancel).then(|| serde_json::json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": reason } }))
        }
        "userpromptsubmit" => Some(hook_output("UserPromptSubmit", Some(reason), None)),
        _ => None,
    }
}

/// Whether `event` with this `payload` could do anything at all. Cheap and
/// store-free, so the CLI can skip a remote round trip (or a local store
/// open) for the common case: a `Read` that isn't an edit, a git op, a web
/// reference, or a large output, and a `PreToolUse` with nothing to warn
/// about.
pub fn is_relevant(event: &str, payload: &Value) -> bool {
    let tool_name = payload.get("tool_name").and_then(|v| v.as_str()).unwrap_or("");
    let tool_input = payload.get("tool_input").cloned().unwrap_or(Value::Null);
    match canonical_event(event).unwrap_or(event) {
        "posttooluse" => recorded_post_tool_event(payload, tool_name, &tool_input).is_some() || MEMORY_WRITE_TOOLS.contains(&tool_name) || FOLLOW_TOOLS.contains(&tool_name) || render_tool_response(payload.get("tool_response").unwrap_or(&Value::Null)).chars().count() > DEFAULT_CHAR_BUDGET,
        "pretooluse" => tool_name == "ExitPlanMode" || is_memory_write(tool_name, &tool_input) || detect_secret_exposure(tool_name, &tool_input).is_some() || command_cue(tool_name, &tool_input).is_some(),
        "userpromptsubmit" => payload.get("prompt").and_then(|v| v.as_str()).is_some_and(|p| !p.trim().is_empty() && !is_task_notification(p)),
        "subagentstart" => payload.get("agent_type").and_then(|v| v.as_str()).is_some_and(|t| SEEDED_AGENTS.contains(&t)),
        _ => true,
    }
}

/// The JSON every context-injecting hook prints. `additionalContext` goes
/// inside `hookSpecificOutput`; `systemMessage` (a warning shown to the
/// user) is one of Claude Code's top-level output fields, a sibling of
/// `hookSpecificOutput`. Each is omitted when `None`.
pub fn hook_output(event_name: &str, additional_context: Option<&str>, system_message: Option<&str>) -> Value {
    let mut specific = serde_json::json!({ "hookEventName": event_name });
    if let Some(context) = additional_context {
        specific["additionalContext"] = Value::String(context.to_string());
    }
    let mut output = serde_json::json!({ "hookSpecificOutput": specific });
    if let Some(message) = system_message {
        output["systemMessage"] = Value::String(message.to_string());
    }
    output
}

/// The payload field a remote CLI puts its `CLI_PROTOCOL` in.
pub const CLI_PROTOCOL_FIELD: &str = "cli_protocol";

/// The payload field the CLI puts its approval gate state in, on
/// `ExitPlanMode`: the plan check asks a gated plan for its `## Scope`
/// (ADR 0059). Absent from older CLIs, which have no gate.
pub const GATE_ENABLED_FIELD: &str = "gate_enabled";

/// On `sessionstart` from a CLI behind the server (`cli_protocol` below
/// `CLI_PROTOCOL`; a CLI from before the field existed sends none and
/// counts as 0), adds a reinstall warning as the output's top-level
/// `systemMessage` (gotcha 79051), creating the output if the hook had
/// nothing else to say. Any other event or an up-to-date CLI: unchanged.
pub fn with_protocol_warning(event: &str, payload: &Value, output: Option<Value>) -> Option<Value> {
    let cli = payload.get(CLI_PROTOCOL_FIELD).and_then(Value::as_u64).unwrap_or(0);
    if canonical_event(event) != Some("sessionstart") || cli >= u64::from(crate::CLI_PROTOCOL) {
        return output;
    }
    let message = format!("agentops CLI is behind the server (protocol {cli} < {}): reinstall the `agentops` on your PATH (the one hooks run): `cargo install --git https://github.com/Jesus-Glez60/agentops agentops-cli`, or `cargo install --path agentops-core/crates/agentops-cli` inside an AgentOps checkout; then restart Claude Code.", crate::CLI_PROTOCOL);
    let mut output = output.unwrap_or_else(|| hook_output("SessionStart", None, None));
    output["systemMessage"] = Value::String(message);
    Some(output)
}

fn session_id(payload: &Value) -> &str {
    payload.get("session_id").and_then(|v| v.as_str()).unwrap_or("unknown-session")
}

// ---------------------------------------------------------------------
// PostToolUse
// ---------------------------------------------------------------------

/// Claude Code's `PostToolUse` hook payload — only the fields this hook
/// actually uses; every other field Claude Code sends is ignored via serde's
/// default "unknown fields are fine" behavior (no `deny_unknown_fields`).
#[derive(Debug, Deserialize)]
struct PostToolUsePayload {
    tool_name: String,
    #[serde(default)]
    tool_input: Value,
    #[serde(default)]
    tool_response: Value,
}

fn post_tool_use(store: &dyn GraphStore, repo: &str, personal: Option<&str>, payload: &Value, embedder: Option<&'static (dyn agentops_embeddings::Embedder + Sync)>) -> Result<Option<Value>> {
    let session_id = session_id(payload);
    let raw = payload;
    let payload: PostToolUsePayload = serde_json::from_value(payload.clone()).context("parsing PostToolUse payload")?;

    // Cheap, always-on categorization -- independent of whether this call's
    // own output is large enough to warrant the full-capture path below.
    // Most calls match nothing here, and that's fine: unlike the MCP tools'
    // own event recording, there's no catch-all "activity" fallback: not
    // every tool call is guide-worthy.
    let recorded = recorded_post_tool_event(raw, &payload.tool_name, &payload.tool_input);
    if let Some((event_kind, description)) = &recorded {
        store.record_session_event_in(repo, session_id, &payload.tool_name, description, None, event_kind, agent_id(raw))?;
    }
    // A memory this session wrote counts as shown in all of its contexts
    // (milestone 3c): the author doesn't need it recalled (gotcha 235716).
    if MEMORY_WRITE_TOOLS.contains(&payload.tool_name.as_str()) {
        let ids = memory_write_ids(&payload.tool_input, &payload.tool_response);
        if !ids.is_empty() {
            store.record_session_event_in(repo, session_id, &payload.tool_name, &format!("ids {}", ids.iter().map(i64::to_string).collect::<Vec<_>>().join(",")), None, MEMORY_WRITTEN, agent_id(raw))?;
        }
    }
    // H1: a note this call created was written in this session by the
    // hook's agent (H3: Claude Code or Codex). Only `add_note`, only a new note: reclassifying or re-saving
    // isn't authorship. Bookkeeping, so a failure is only logged.
    if payload.tool_name == ADD_NOTE_TOOL {
        if let Some(id) = created_note_id(&payload.tool_response) {
            let note_repo = match (personal, payload.tool_input.get("path").and_then(Value::as_str)) {
                (Some(personal), Some(PERSONAL_PATH)) => personal,
                _ => repo,
            };
            let provenance = agentops_graph::Provenance { agent: Some(stamped_agent(raw).to_string()), session: Some(session_id.to_string()), origin: None };
            if let Err(e) = store.set_provenance(note_repo, id, &provenance) {
                eprintln!("agentops: recording who wrote note {id} failed (non-fatal): {e:#}");
            }
        }
    }

    // Looking up a memory this context was shown is the one use signal that
    // separates useful recall from noise (milestone 3c); bookkeeping, so a
    // failure is only logged.
    if FOLLOW_TOOLS.contains(&payload.tool_name.as_str()) {
        // A lookup with `path: "personal"` follows a personal pointer, whose
        // claims and pins live in the personal repo.
        let follow_repo = match (personal, payload.tool_input.get("path").and_then(Value::as_str)) {
            (Some(personal), Some(PERSONAL_PATH)) => personal,
            _ => repo,
        };
        if let Err(e) = record_follows(store, repo, follow_repo, session_id, agent_id(raw), &payload.tool_name, &payload.tool_input) {
            eprintln!("agentops: recording a follow failed (non-fatal): {e:#}");
        }
    }

    // A file read or edited inside the repo is a work cue (milestone 3b),
    // by its path; the content is never read for it or stored.
    let mut injected = None;
    // Recall is best-effort: a failed cue is recorded and the capture below
    // still runs (milestone 3c).
    if let (Some((FILE_READ | "file_modified", _)), Some(path)) = (&recorded, rel_path(raw)) {
        match work_cue(store, repo, raw, &agentops_retrieval::work_recall::WorkCue::File { path: path.to_string() }, embedder) {
            Ok(context) => injected = context,
            Err(e) => {
                let _ = store.record_session_event_in(repo, session_id, &payload.tool_name, &format!("work recall failed: {e:#}"), None, WORK_RECALL_ERROR, agent_id(raw));
            }
        }
    }
    // H7b: a matching snippet from the user's personal memories gets its
    // own slot after the repo's memory (hosted Postgres only).
    if let (Some(personal), Some((FILE_READ | "file_modified", _)), Some(path)) = (personal, &recorded, rel_path(raw)) {
        let used = injected.as_ref().map_or(crate::work_recall::WORK_RECALL_HEADER.chars().count(), |c: &String| c.chars().count()) + 1;
        match crate::work_recall::snippet_cue(store, repo, personal, session_id, agent_id(raw), path, crate::budget::WORK_RECALL_BUDGET.saturating_sub(used)) {
            Ok(Some(line)) => injected = Some(format!("{}\n{line}", injected.unwrap_or_else(|| crate::work_recall::WORK_RECALL_HEADER.to_string()))),
            Ok(None) => {}
            Err(e) => {
                let _ = store.record_session_event_in(repo, session_id, &payload.tool_name, &format!("snippet recall failed: {e:#}"), None, WORK_RECALL_ERROR, agent_id(raw));
            }
        }
    }
    let output = injected.map(|context| hook_output("PostToolUse", Some(&context), None));

    let text = render_tool_response(&payload.tool_response);
    if text.chars().count() <= DEFAULT_CHAR_BUDGET {
        // Small enough to not be worth capturing — the whole point is only
        // ever intervening on the outputs that would otherwise bloat context.
        return Ok(output);
    }

    // Stored in full (redacted, not truncated) — the whole point of a
    // Node-backed capture is that `fetch_content`/lexical search can reach
    // *all* of it later; only the inline tool responses in this crate
    // (get_symbol, related_context, explain_symbol) cap what they return.
    let redaction = agentops_security::redact(&text);

    let node_id = store.add_node(NewNode {
        kind: NodeKind::ToolOutput,
        repo: repo.to_string(),
        path: Some(format!("tool_output:{session_id}:{}", now_nanos())),
        name: Some(payload.tool_name.clone()),
        container: None,
        start_line: None,
        end_line: None,
        content: Some(redaction.text),
    })?;

    store.record_session_event(repo, session_id, &payload.tool_name, &format!("captured {} chars of tool output ({} secret(s) redacted)", text.chars().count(), redaction.redacted_count), Some(node_id), "tool_output")?;

    // CacheAligner-equivalent (Headroom-inspired, see the project's own
    // notes on this): this captured `ToolOutput` node is exactly the kind
    // of content a later session might reuse/re-embed verbatim -- flag it
    // if it carries volatile content (a fresh timestamp, session UUID/JWT,
    // or hash) that would look stale or misleading by the time it's reused.
    // Detector-only, same as `detect_cache_unsafe` itself: never mutates
    // the captured content, only warns. Best-effort, same as the warning
    // above it -- a failure to record this must never fail the hook.
    let hazards = crate::budget::detect_cache_unsafe(&text);
    if !hazards.is_empty() {
        let mut counts: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for hazard in &hazards {
            let kind = match hazard.kind {
                crate::budget::CacheHazardKind::Uuid => "UUID",
                crate::budget::CacheHazardKind::Jwt => "JWT",
                crate::budget::CacheHazardKind::HexHash => "hex hash",
                crate::budget::CacheHazardKind::Timestamp => "timestamp",
            };
            *counts.entry(kind).or_default() += 1;
        }
        let summary = counts.into_iter().map(|(kind, n)| format!("{n} {kind}")).collect::<Vec<_>>().join(", ");
        let _ = store.record_session_event(repo, session_id, &payload.tool_name, &format!("captured tool output contains volatile content ({summary}) — may look stale if reused verbatim in a later session"), Some(node_id), "cache_hazard_warning");
    }

    Ok(output)
}

/// Feeds `get_session_guide`'s "Files Modified"/"Git Ops"/"External
/// References" sections, and records every file read and search (milestone
/// 3b, F68) for work-time recall. Deliberately narrow, pattern-based, no
/// LLM call -- "Rejected Approaches"/"Constraints"/"Blockers" need actual
/// semantic judgment and are out of scope here (see the plan this was
/// built from).
///
/// A read is recorded by its repo-relative path (`rel_path`, which
/// `agentops hook-capture` puts in the payload), never its content; a read
/// outside the repo has none and isn't recorded. A read is the `Read` or
/// `NotebookRead` tool, or a Bash command that only reads one file
/// (`work_recall::bash_read_path`).
fn classify_post_tool_use(tool_name: &str, tool_input: &Value, rel_path: Option<&str>) -> Option<(&'static str, String)> {
    match tool_name {
        "Edit" | "Write" | "MultiEdit" | "NotebookEdit" => {
            let path = tool_input.get("file_path").or_else(|| tool_input.get("notebook_path")).and_then(|v| v.as_str())?;
            Some(("file_modified", path.to_string()))
        }
        "Read" | "NotebookRead" => Some((FILE_READ, rel_path?.to_string())),
        "Grep" | "Glob" => {
            let pattern = tool_input.get("pattern").and_then(|v| v.as_str())?;
            Some((SEARCH, agentops_security::redact(pattern).text))
        }
        "Bash" => {
            let command = tool_input.get("command").and_then(|v| v.as_str())?;
            if is_git_op(command) {
                return Some(("git_op", agentops_security::redact(command).text));
            }
            if agentops_retrieval::work_recall::is_verify_command(command) {
                return Some((VERIFY_RAN, agentops_security::redact(command).text));
            }
            agentops_retrieval::work_recall::bash_read_path(command)?;
            Some((FILE_READ, rel_path?.to_string()))
        }
        "WebFetch" | "WebSearch" => {
            let reference = tool_input.get("url").or_else(|| tool_input.get("query")).and_then(|v| v.as_str())?;
            Some(("external_reference", reference.to_string()))
        }
        "Skill" => {
            let skill = tool_input.get("skill").and_then(|v| v.as_str())?;
            FLOW_SKILLS.contains(&skill).then(|| (FLOW_SKILL, skill.to_string()))
        }
        name if RECALL_TOOLS.contains(&name) => Some((RECALL_CALL, name.to_string())),
        _ => None,
    }
}

/// `classify_post_tool_use`, minus task-start-flow evidence from a
/// subagent: a council member's recall must not stand in for the
/// planner's. Subagent payloads carry `agent_id` (logged live on Claude
/// Code 2.1.286, 2026-10-16); the main thread's don't.
fn recorded_post_tool_event(payload: &Value, tool_name: &str, tool_input: &Value) -> Option<(&'static str, String)> {
    let event = classify_post_tool_use(tool_name, tool_input, rel_path(payload))?;
    let from_subagent = payload.get("agent_id").is_some();
    (!(from_subagent && matches!(event.0, RECALL_CALL | FLOW_SKILL))).then_some(event)
}

/// `event_kind` of a file read (description: the repo-relative path) and
/// of a `Grep`/`Glob` search (description: the pattern).
pub const FILE_READ: &str = "file_read";
pub const SEARCH: &str = "search";
/// `event_kind` of a work cue that failed (description: the error); the
/// tool call is still recorded and captured.
pub const WORK_RECALL_ERROR: &str = "work_recall_error";

/// The payload field `agentops hook-capture` sets to the repo-relative path
/// of the file a tool call touches. The server never sees the repo root
/// (`call_remote` strips `cwd`), so the client works it out.
pub const REL_PATH_FIELD: &str = "agentops_rel_path";

/// The environment variable that turns recall during work off
/// (`AGENTOPS_WORK_RECALL=off`, which `connect --no-work-recall` sets), and
/// the payload field `hook-capture` forwards it in. Reads and cues are
/// still recorded; prompt-time recall is untouched.
pub const WORK_RECALL_ENV: &str = "AGENTOPS_WORK_RECALL";
pub const WORK_RECALL_FIELD: &str = "agentops_work_recall";

fn work_recall_settings(payload: &Value) -> crate::work_recall::Settings<'static> {
    crate::work_recall::Settings { enabled: payload.get(WORK_RECALL_FIELD).and_then(|v| v.as_bool()) != Some(false), ..Default::default() }
}

/// The payload field `agentops hook-capture` sets to this machine's
/// hostname, `normalize_host`d (milestone 4). Nothing else from the
/// client's environment is sent.
pub const CLIENT_HOST_FIELD: &str = "client_host";

/// A hostname as memory scopes compare it: trimmed, lowercased, up to its
/// first dot (macOS reports `name.local`). `None` when nothing is left.
pub fn normalize_host(raw: &str) -> Option<String> {
    let host = raw.trim().split('.').next().unwrap_or("").to_lowercase();
    (!host.is_empty()).then_some(host)
}

fn rel_path(payload: &Value) -> Option<&str> {
    payload.get(REL_PATH_FIELD).and_then(|v| v.as_str()).filter(|p| !p.is_empty())
}

/// The subagent a hook payload came from (Claude Code sets `agent_id` on a
/// subagent's tool calls); `None` for the main session.
fn agent_id(payload: &Value) -> Option<&str> {
    payload.get("agent_id").and_then(|v| v.as_str()).filter(|a| !a.is_empty())
}

/// `event_kind`s recording that the task-start flow actually ran, read back
/// by `check_presented_plan`.
pub const RECALL_CALL: &str = "recall_call";
pub const FLOW_SKILL: &str = "flow_skill";

/// The agentops tools that count as recall, and the skills the flow
/// requires in every planning episode.
const RECALL_TOOLS: &[&str] = &["mcp__agentops__related_context", "mcp__agentops__get_symbol", "mcp__agentops__list_gotchas", "mcp__agentops__fetch_content", "mcp__agentops__get_session_guide"];
const FLOW_SKILLS: &[&str] = &["plan", "library-docs", "audit-plan"];

/// The agentops tools that write a memory, and the `event_kind` their
/// PostToolUse records with the node ids written (description: `ids
/// 1,2,3`, as `recall_injected`).
pub const ADD_NOTE_TOOL: &str = "mcp__agentops__add_note";
/// `written_by_agent` for a note whose writer only Claude Code's hooks saw:
/// the hooks are Claude Code's, so the writer is too (H1).
pub const CLAUDE_CODE_AGENT: &str = "claude-code";
/// The payload field naming the coding tool whose hook this is
/// (`hook-capture --agent`, H3). A CLI before protocol 3 sends none.
pub const AGENT_FIELD: &str = "agent";
/// `written_by_agent` for a note Codex's hooks saw created (H3).
pub const CODEX_AGENT: &str = "codex";
/// The payload field carrying a remote hook call's idempotency key (H3):
/// the hooks route runs an event once per key, so the CLI can retry.
pub const EVENT_ID_FIELD: &str = "event_id";

/// The writer to stamp on a note a hook saw created: the payload's agent
/// when it is one this server knows, else Claude Code. The client asserts
/// it, so it is bounded to known names; write-once fills only an empty
/// writer, so it can never relabel one.
fn stamped_agent(payload: &Value) -> &'static str {
    match payload.get(AGENT_FIELD).and_then(Value::as_str) {
        Some(CODEX_AGENT) => CODEX_AGENT,
        _ => CLAUDE_CODE_AGENT,
    }
}
const MEMORY_WRITE_TOOLS: &[&str] = &[ADD_NOTE_TOOL, "mcp__agentops__ingest_notes", "mcp__agentops__set_memory_class", "mcp__agentops__set_memory_scope"];
pub const MEMORY_WRITTEN: &str = "memory_written";

/// Lookups that can follow a recalled pointer (milestone 4 item 2).
/// Forwarded from subagents too, unlike other agentops calls, so a follow
/// of a subagent seed is recorded in the subagent's context.
const FOLLOW_TOOLS: &[&str] = &["mcp__agentops__fetch_content", "mcp__agentops__get_symbol", "mcp__agentops__related_context"];
/// `event_kind` of a lookup of a memory the context was shown (description
/// `id N source S context C`, `node_id` N). `recall-stats` counts them.
pub const MEMORY_FOLLOWED: &str = "memory_followed";

/// `session_events.event_kind` for the model a session runs on, from the
/// `model` field of its `sessionstart` payload (Codex sends it; H5b1). The
/// usage join names the model for Claude Code sessions; Codex has no usage
/// rows, so `recall_stats` falls back to this. Recorded again only when it
/// changes.
pub const SESSION_MODEL: &str = "session_model";

/// The memory ids a follow tool's input names: `fetch_content`'s `id`,
/// `related_context`'s `symbol_id`, or, for `get_symbol`, which takes a
/// name, every shown memory titled exactly that.
fn followed_ids(store: &dyn GraphStore, repo: &str, tool_name: &str, tool_input: &Value, shown: &[agentops_graph::RecallShown]) -> Result<Vec<i64>> {
    Ok(match tool_name {
        "mcp__agentops__fetch_content" => tool_input.get("id").and_then(Value::as_i64).into_iter().collect(),
        "mcp__agentops__related_context" => tool_input.get("symbol_id").and_then(Value::as_i64).into_iter().collect(),
        _ => {
            let Some(name) = tool_input.get("name").and_then(Value::as_str) else { return Ok(Vec::new()) };
            let mut ids = Vec::new();
            for row in shown {
                if !ids.contains(&row.node_id) && store.get_node(repo, row.node_id)?.and_then(|n| n.name).as_deref() == Some(name) {
                    ids.push(row.node_id);
                }
            }
            ids
        }
    })
}

/// Records a `memory_followed` event for each id the call names that this
/// context was shown, with how: its `recall_shown` source, else `pin` for
/// a pinned memory (pins ride on every prompt and aren't claimed). The
/// context comes from `repo`'s events (compactions); the claims, pins and
/// the follow itself are `follow_repo`'s: `repo`, or the personal repo.
fn record_follows(store: &dyn GraphStore, repo: &str, follow_repo: &str, session_id: &str, agent: Option<&str>, tool_name: &str, tool_input: &Value) -> Result<()> {
    let context = crate::work_recall::claim_context(&store.session_events(repo, session_id)?, agent);
    let repo = follow_repo;
    let shown: Vec<agentops_graph::RecallShown> = store.recall_shown_rows(repo, Some(session_id), None)?.into_iter().filter(|r| r.context == context).collect();
    let mut pinned: Option<Vec<i64>> = None;
    for id in followed_ids(store, repo, tool_name, tool_input, &shown)? {
        let source = match shown.iter().find(|r| r.node_id == id) {
            Some(row) => row.source.clone(),
            None => {
                let pins = match &pinned {
                    Some(p) => p,
                    None => pinned.insert(crate::session_guide::active_pins(store, repo)?.into_iter().map(|n| n.id).collect()),
                };
                if !pins.contains(&id) {
                    continue;
                }
                "pin".to_string()
            }
        };
        store.record_session_event_in(repo, session_id, tool_name, &format!("id {id} source {source} context {context}"), Some(id), MEMORY_FOLLOWED, agent)?;
    }
    Ok(())
}

/// The node ids a memory-write tool call wrote: `set_memory_class`'s `id`
/// argument, else the reply's final `result: {json}` line (`node_id` from
/// `add_note`, `written_ids` from `ingest_notes`). Empty when nothing was
/// written, e.g. a dry run or a duplicate.
/// The `result: {json}` line an agentops tool's reply ends with.
fn result_line(tool_response: &Value) -> Option<Value> {
    render_tool_response(tool_response).lines().rev().find_map(|l| l.strip_prefix("result: ")).and_then(|l| serde_json::from_str::<Value>(l).ok())
}

/// The node an `add_note` reply says it created: written, and no node with
/// its key existed before.
fn created_note_id(tool_response: &Value) -> Option<i64> {
    let result = result_line(tool_response)?;
    let created = result.get("written").and_then(Value::as_bool) == Some(true) && result.get("already_exists").and_then(Value::as_bool) == Some(false);
    created.then(|| result.get("node_id").and_then(Value::as_i64)).flatten()
}

fn memory_write_ids(tool_input: &Value, tool_response: &Value) -> Vec<i64> {
    if let Some(id) = tool_input.get("id").and_then(Value::as_i64) {
        return vec![id];
    }
    let Some(result) = result_line(tool_response) else { return Vec::new() };
    if result.get("written").and_then(Value::as_bool) == Some(false) {
        return Vec::new();
    }
    let ids = result.get("written_ids").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_i64).collect());
    ids.unwrap_or_else(|| result.get("node_id").and_then(Value::as_i64).into_iter().collect())
}

/// A plain substring check, not a regex — no new dependency needed for
/// something this simple.
fn is_git_op(command: &str) -> bool {
    let trimmed = command.trim_start();
    if !trimmed.starts_with("git ") {
        return false;
    }
    const VERBS: &[&str] = &["commit", "push", "merge", "rebase", "checkout", "reset"];
    VERBS.iter().any(|v| trimmed.contains(v))
}

/// `tool_response` is whatever shape the underlying tool returned. Claude
/// Code's real shape for most tools is `{"type": "text", "text": "..."}` —
/// an object, not a bare string (confirmed against the real hook docs,
/// correcting an earlier assumption in this same function that stringified
/// the whole wrapper object, polluting captured content with JSON-escaping
/// noise and inflating what got measured against `DEFAULT_CHAR_BUDGET`).
/// Extracts `.text`/`.content` when present; falls back to stringifying the
/// whole value only if neither key holds a string, so an unrecognized shape
/// still degrades gracefully instead of panicking or losing data outright.
pub fn render_tool_response(value: &Value) -> String {
    match value {
        // Codex sends an MCP call's result as that result's JSON text
        // (gotcha 484565). Only that shape is unwrapped: any other string,
        // a JSON file's contents included, stays as it is.
        Value::String(s) => match serde_json::from_str::<Value>(s) {
            Ok(result) if result.get("content").is_some_and(Value::is_array) => render_tool_response(&result),
            _ => s.clone(),
        },
        Value::Null => String::new(),
        // Claude Code's MCP tool response: a bare list of content blocks.
        Value::Array(blocks) => blocks.iter().map(render_tool_response).collect::<Vec<_>>().join("\n"),
        // An MCP call result: its text blocks, in order.
        Value::Object(map) if map.get("content").is_some_and(Value::is_array) => map["content"].as_array().unwrap().iter().map(render_tool_response).collect::<Vec<_>>().join("\n"),
        Value::Object(map) => match map.get("text").or_else(|| map.get("content")).and_then(|v| v.as_str()) {
            Some(s) => s.to_string(),
            None => value.to_string(),
        },
        other => other.to_string(),
    }
}

// ---------------------------------------------------------------------
// PostToolUseFailure
// ---------------------------------------------------------------------

/// One work cue in the payload's context (`work_recall::on_cue`): the
/// context to inject, if any.
fn work_cue(store: &dyn GraphStore, repo: &str, payload: &Value, cue: &agentops_retrieval::work_recall::WorkCue, embedder: Option<&'static (dyn agentops_embeddings::Embedder + Sync)>) -> Result<Option<String>> {
    let mut log = crate::work_recall::StoreLog { store, repo, session_id: session_id(payload) };
    // Normalized here too: the scopes it's compared with are.
    let host = payload.get(CLIENT_HOST_FIELD).and_then(Value::as_str).and_then(normalize_host);
    let settings = crate::work_recall::Settings { client_host: host.as_deref(), ..work_recall_settings(payload) };
    Ok(crate::work_recall::on_cue(store, repo, &mut log, agent_id(payload), cue, embedder, settings)?.map(|i| i.context))
}

/// Claude Code's docs (as fetched) confirm `tool_name`/`tool_input` but
/// don't spell out the exact failure-details field name for this event --
/// `error` is a best-effort guess. Defaults to `Value::Null` if the real
/// field is named something else, which `render_tool_response` degrades to
/// an empty description for -- a silently-thin event, never a parse failure.
#[derive(Debug, Deserialize)]
struct PostToolUseFailurePayload {
    tool_name: String,
    #[serde(default)]
    error: Value,
}

fn post_tool_use_failure(store: &dyn GraphStore, repo: &str, payload: &Value, embedder: Option<&'static (dyn agentops_embeddings::Embedder + Sync)>) -> Result<Option<Value>> {
    let session_id = session_id(payload);
    let raw = payload;
    let payload: PostToolUseFailurePayload = serde_json::from_value(payload.clone()).context("parsing PostToolUseFailure payload")?;
    let description = render_tool_response(&payload.error);
    let capped = cap(&description, DEFAULT_CHAR_BUDGET, 0);
    let redacted = agentops_security::redact(&capped.text);
    store.record_session_event_in(repo, session_id, &payload.tool_name, &redacted.text, None, "error", agent_id(raw))?;
    // The error is a work cue, unless the user interrupted the call. An
    // interrupted check didn't run either, so it doesn't count for the gate.
    if raw.get("is_interrupt").and_then(|v| v.as_bool()).unwrap_or(false) {
        return Ok(None);
    }
    // A failed test run is still a check that ran (H8c): the gate asks
    // whether the checks ran, not whether they passed.
    if let Some(command) = (payload.tool_name == "Bash").then(|| raw.get("tool_input").and_then(|i| i.get("command")).and_then(Value::as_str)).flatten() {
        if agentops_retrieval::work_recall::is_verify_command(command) {
            store.record_session_event_in(repo, session_id, &payload.tool_name, &agentops_security::redact(command).text, None, VERIFY_RAN, agent_id(raw))?;
        }
    }
    let injected = work_cue(store, repo, raw, &agentops_retrieval::work_recall::WorkCue::Error { text: redacted.text }, embedder)?;
    Ok(injected.map(|context| hook_output("PostToolUseFailure", Some(&context), None)))
}

// ---------------------------------------------------------------------
// Stop: the verify gate (H8c)
// ---------------------------------------------------------------------

/// `event_kind` of a Bash call that ran the repo's checks (description:
/// the command), passed or failed: `work_recall::is_verify_command`.
pub const VERIFY_RAN: &str = "verify_ran";
/// `event_kind` of a stop the verify gate turned back (description: the
/// command it named). One per turn at most.
pub const VERIFY_NUDGED: &str = "verify_nudged";
/// `event_kind` of a stop the gate let through: the end of a turn. A turn
/// can start without a prompt row (a task notification or a subagent's
/// hand-back is filtered on the client), so the next turn starts after
/// this one instead of reaching back into a nudged turn.
pub const TURN_END: &str = "turn_end";
/// The payload field `agentops hook-capture` sets on a stop to the repo's
/// root, so the gate counts only edits inside the repo: a plan file or a
/// scratch file is recorded as an edit too, by its absolute path.
pub const REPO_ROOT_FIELD: &str = "agentops_repo_root";
pub const REPO_ROOT_CANONICAL_FIELD: &str = "agentops_repo_root_canonical";
/// The tag of a memory that names a repo's check command, in its first
/// `code span` (or first line).
pub const VERIFY_COMMAND_TAG: &str = "verify-command";

/// The opt-in verify gate on `Stop` (H8c, `connect --verify-gate`). When
/// this turn edited a file in the repo and no check ran after the last such
/// edit, the stop is turned back once with the repo's check command. A stop
/// with no new repo edit since a nudge is never turned back again: the
/// host's `stop_hook_active` covers a continuation, and a `verify_nudged`
/// row after the last edit covers hosts whose flag hasn't been seen live
/// (Codex). Silent when the
/// turn edited nothing, or the client sent no repo root. A turn starts
/// after its prompt (`user_intent`, or `recall_skipped` for a short one) or
/// after the last stop let through (`turn_end`), whichever is later.
fn stop(store: &dyn GraphStore, repo: &str, payload: &Value) -> Result<Option<Value>> {
    let session_id = session_id(payload);
    let blocked = stop_block(store, repo, session_id, payload)?;
    if blocked.is_none() {
        store.record_session_event(repo, session_id, "Stop", "", None, TURN_END)?;
    }
    Ok(blocked)
}

fn stop_block(store: &dyn GraphStore, repo: &str, session_id: &str, payload: &Value) -> Result<Option<Value>> {
    if payload.get("stop_hook_active").and_then(Value::as_bool) == Some(true) {
        return Ok(None);
    }
    let roots: Vec<String> = [REPO_ROOT_FIELD, REPO_ROOT_CANONICAL_FIELD].iter().filter_map(|f| payload.get(*f).and_then(Value::as_str)).filter(|r| !r.is_empty()).map(|r| format!("{}/", r.trim_end_matches('/'))).collect();
    if roots.is_empty() {
        return Ok(None);
    }
    let events = store.session_events(repo, session_id)?;
    let turn_start = events.iter().rposition(|e| e.agent_id.is_none() && (e.event_kind == "user_intent" || e.event_kind == RECALL_SKIPPED || e.event_kind == TURN_END)).map_or(0, |i| i + 1);
    let turn = &events[turn_start..];
    let Some(last_edit) = turn.iter().rposition(|e| e.event_kind == "file_modified" && roots.iter().any(|r| e.description.starts_with(r.as_str()))) else { return Ok(None) };
    // A check or a nudge since the last repo edit settles it. A nudge
    // before that edit doesn't: a stop the user interrupted fires no Stop,
    // writes no `turn_end`, and the next turn may have no prompt row.
    if turn[last_edit..].iter().any(|e| e.event_kind == VERIFY_RAN || e.event_kind == VERIFY_NUDGED) {
        return Ok(None);
    }
    let (command, reason) = match verify_command(store, repo)? {
        Some(CheckCommand::Tagged(c)) => (c.clone(), format!("Run `{c}`, this repo's check command (from a memory tagged `{VERIFY_COMMAND_TAG}`), and fix what fails before finishing, or say why it doesn't apply.")),
        Some(CheckCommand::LastRun(c)) => (c.clone(), format!("Run `{c}`, the last check run in this repo, or the repo's own tests and build if that one doesn't fit, and fix what fails before finishing, or say why it doesn't apply. (Tag a memory `{VERIFY_COMMAND_TAG}` to name the right command.)")),
        None => ("run the checks".to_string(), "Run this repo's tests and build (no check command is recorded yet) and fix what fails before finishing, or say why it doesn't apply.".to_string()),
    };
    store.record_session_event(repo, session_id, "Stop", &command, None, VERIFY_NUDGED)?;
    let reason = format!("Files in this repo changed, and no test or build has run since the last change. {reason}");
    Ok(Some(serde_json::json!({ "decision": "block", "reason": reason })))
}

/// Where the gate's check command came from: what it may claim about it.
enum CheckCommand {
    Tagged(String),
    LastRun(String),
}

/// The repo's check command: a memory tagged `verify-command` (its first
/// code span, else its first line that isn't a comment or a heading), else
/// the last check any session here ran. Read only when the gate is about to
/// turn a stop back.
fn verify_command(store: &dyn GraphStore, repo: &str) -> Result<Option<CheckCommand>> {
    for kind in [agentops_graph::NodeKind::Decision, agentops_graph::NodeKind::Gotcha, agentops_graph::NodeKind::Note] {
        for node in store.nodes_by_kind(repo, kind)? {
            let Some(content) = node.content.as_deref() else { continue };
            if !node.prominence.recallable() || !agentops_notes::tags_of(content).iter().any(|t| t == VERIFY_COMMAND_TAG) {
                continue;
            }
            let span = content.split('`').nth(1).filter(|s| !s.trim().is_empty() && !s.contains('\n'));
            let line = content.lines().map(str::trim).find(|l| !l.is_empty() && !l.starts_with("<!--") && !l.starts_with('#'));
            if let Some(command) = span.or(line) {
                return Ok(Some(CheckCommand::Tagged(command.trim().to_string())));
            }
        }
    }
    Ok(store.session_events_for_repo(repo, Some(VERIFY_RAN))?.pop().map(|e| CheckCommand::LastRun(e.description)))
}

// ---------------------------------------------------------------------
// UserPromptSubmit
// ---------------------------------------------------------------------

/// `tool_name` of the `user_intent` event a prompt is recorded as. The
/// plan-mode variant is how the next prompt tells whether a planning
/// episode is already under way; always compare it exactly.
pub const PROMPT_TOOL: &str = "user_prompt";
pub const PLAN_PROMPT_TOOL: &str = "user_prompt:plan";
/// `event_kind` recording which node ids a hook already showed this
/// session, so recall never repeats itself (description: `ids 1,2,3`).
pub const RECALL_INJECTED: &str = "recall_injected";
/// `event_kind` for a prompt that got no recall because it had nothing to
/// recall on (H2; description: the `TrivialReason`, e.g. `ack`).
pub const RECALL_SKIPPED: &str = "recall_skipped";

/// The task-start flow directive (`prompts/shared/plan-flow.md`), compiled in.
fn plan_flow_directive(agentops_path: &str) -> String {
    include_str!("../../../prompts/shared/plan-flow.md").replace("{MAX_PLAN_QUESTIONS}", &crate::budget::MAX_PLAN_QUESTIONS.to_string()).replace("{AGENTOPS_PATH}", agentops_path)
}

/// The `path` agents should pass to agentops tools: what `agentops
/// hook-capture` put in the payload (the connection id for a remote repo),
/// else this store's repo name.
fn agentops_path<'a>(payload: &'a Value, repo: &'a str) -> &'a str {
    payload.get("agentops_path").and_then(|v| v.as_str()).filter(|p| !p.is_empty()).unwrap_or(repo)
}

/// Sent on every later prompt of a planning episode instead of the full
/// directive: never restart the flow mid-episode.
const PLAN_FLOW_REMINDER: &str = "AgentOps task-start flow: you're mid-flow. Carry on from the step you're on, on the path you took: the full flow (recall, library-docs, pointed questions, audit-plan, then present with \"Research performed\" and \"Council verdict\"), or for a trivial change the short path (the plan skill, recall, pointed questions, then \"Research performed\" and \"Trivial change\"). Don't restart it.";

/// Claude Code delivers a finished background task as a `UserPromptSubmit`
/// whose prompt is the notification XML (spike, 2026-10-14), and a
/// subagent's hand-back as one whose prompt is `<agent-message from=...>`
/// (recorded hook payload, 2026-10-16; the transcript shows an extra
/// "Another Claude session sent a message:" line the hook never sees).
/// Neither is the user speaking, so neither is recorded or used for recall.
fn is_task_notification(prompt: &str) -> bool {
    let prompt = prompt.trim_start();
    prompt.starts_with("<task-notification>") || prompt.starts_with("<agent-message")
}

/// The session's most recent real user prompt, from either mode. Feeds the
/// subagent seed, which has no prompt of its own.
pub fn last_prompt(store: &dyn GraphStore, repo: &str, session_id: &str) -> Result<Option<String>> {
    Ok(store.session_events(repo, session_id)?.into_iter().rev().find(|e| e.event_kind == "user_intent" && (e.tool_name == PROMPT_TOOL || e.tool_name == PLAN_PROMPT_TOOL)).map(|e| e.description))
}

/// The node ids in a `recall_injected` description (`ids 1,2,3`).
pub fn parse_injected(description: &str) -> Vec<i64> {
    description.trim_start_matches("ids ").split(',').filter_map(|id| id.trim().parse().ok()).collect()
}

/// Appends a recall section to `parts` with as many pointers as fit in
/// `budget` (counting everything already in `parts`), and records which
/// ones went out, claiming them in the main context's `claim` key. Returns
/// nothing; an empty seed adds nothing.
fn push_seed(store: &dyn GraphStore, repo: &str, session_id: &str, claim: &str, parts: &mut Vec<String>, seed: &[agentops_retrieval::RecallPointer], budget: usize) -> Result<()> {
    const HEADER: &str = "Recalled from AgentOps for this task (pointers; `fetch_content` with the id returns the full text):";
    let used: usize = parts.iter().map(|p| p.chars().count() + 2).sum::<usize>() + HEADER.chars().count();
    let mut lines = Vec::new();
    let mut size = used;
    for pointer in seed {
        let line = pointer.render();
        size += line.chars().count() + 1;
        if size > budget {
            break;
        }
        lines.push((pointer.node_id, line));
    }
    if lines.is_empty() {
        return Ok(());
    }
    let ids = lines.iter().map(|(id, _)| id.to_string()).collect::<Vec<_>>().join(",");
    store.record_session_event(repo, session_id, "recall", &format!("ids {ids}"), None, RECALL_INJECTED)?;
    // A prompt seed may re-show memories on purpose (plan mode shows the
    // whole seed), so the claim only records them for work-time recall and
    // `recall-stats`; what it wins doesn't limit the seed.
    store.claim_shown(repo, session_id, claim, &lines.iter().map(|(id, _)| *id).collect::<Vec<_>>(), "prompt_seed")?;
    parts.push(format!("{HEADER}\n{}", lines.into_iter().map(|(_, l)| l).collect::<Vec<_>>().join("\n")));
    Ok(())
}

/// The `path` an agent passes to reach the personal connection.
pub const PERSONAL_PATH: &str = "personal";

/// Appends up to `PERSONAL_SEED_MAX` of the user's personal memories for
/// `query` to `parts`, after the repo's own seed and within `budget`
/// (counting everything already in `parts`), labelled `personal`. They are
/// claimed in the personal repo under the work repo's `context`, so a
/// context is shown each one once, `recall-stats` classes them from their
/// own repo, and a follow of one is found there. `written` (memories this
/// session wrote) is never shown back.
#[allow(clippy::too_many_arguments)]
fn push_personal_seed(store: &dyn GraphStore, personal: &str, session_id: &str, context: &str, query: &str, written: &std::collections::HashSet<i64>, source: &str, parts: &mut Vec<String>, budget: usize, embedder: Option<&'static (dyn agentops_embeddings::Embedder + Sync)>) -> Result<()> {
    const HEADER: &str = "Personal memories (about you, from every repo; `fetch_content` with `path: \"personal\"` and the id):";
    let mut exclude: std::collections::HashSet<i64> = store.recall_shown_rows(personal, Some(session_id), None)?.into_iter().filter(|r| r.context == context).map(|r| r.node_id).collect();
    exclude.extend(written);
    // Keyword matches only: a personal memory reached by meaning alone was
    // mostly noise on short prompts (two editor notes on "Proceed").
    let seed: Vec<agentops_retrieval::RecallPointer> = agentops_retrieval::recall_lexical_with(store, personal, query, crate::budget::PERSONAL_SEED_MAX, &exclude, embedder)?.into_iter().map(|(p, _)| p).collect();
    let mut size = parts.iter().map(|p| p.chars().count() + 2).sum::<usize>() + HEADER.chars().count();
    let mut lines = Vec::new();
    for pointer in &seed {
        let line = pointer.render().replacen("- [", "- [personal] [", 1);
        size += line.chars().count() + 1;
        if size > budget {
            break;
        }
        lines.push((pointer.node_id, line));
    }
    if lines.is_empty() {
        return Ok(());
    }
    store.claim_shown(personal, session_id, context, &lines.iter().map(|(id, _)| *id).collect::<Vec<_>>(), source)?;
    parts.push(format!("{HEADER}\n{}", lines.into_iter().map(|(_, l)| l).collect::<Vec<_>>().join("\n")));
    Ok(())
}

/// A plan-mode or default-mode prompt is a work cue too (milestone 3b): its
/// seed seeds the main context's activation, so recall during work carries
/// on from what the prompt was about.
fn record_prompt_cue(store: &dyn GraphStore, repo: &str, session_id: &str, seed: &[(agentops_retrieval::RecallPointer, f64)]) -> Result<()> {
    if seed.is_empty() {
        return Ok(());
    }
    let scores: Vec<(i64, f64)> = seed.iter().map(|(p, score)| (p.node_id, *score)).collect();
    store.record_session_event(repo, session_id, "prompt", &crate::work_recall::format_cue(&scores), None, crate::work_recall::WORK_CUE)?;
    Ok(())
}

/// Records the prompt, then injects context:
/// - always: pinned notes (sticky pins re-injected on every turn, the
///   "combat context drift" mechanism -- a pin is a standing directive);
/// - plan mode, first prompt of a planning episode (the previous prompt
///   wasn't in plan mode, or there was none): the task-start flow directive
///   and a recall seed of up to `PLAN_SEED_MAX_ITEMS` pointers;
/// - plan mode, later prompts (answers, refinements): a one-line reminder;
/// - any other mode: up to `DEFAULT_SEED_MAX_ITEMS` pointers not already
///   shown this session, so a new topic gets fresh recall and a follow-up
///   on the same topic gets nothing extra.
///
/// Everything fits in `PLAN_FLOW_BUDGET` plus `PIN_BUDGET` for the pins;
/// recall pointers are dropped first.
fn user_prompt_submit(store: &dyn GraphStore, repo: &str, personal: Option<&str>, payload: &Value, embedder: Option<&'static (dyn agentops_embeddings::Embedder + Sync)>) -> Result<Option<Value>> {
    use crate::budget::{DEFAULT_SEED_MAX_ITEMS, PLAN_FLOW_BUDGET, PLAN_SEED_MAX_ITEMS};

    let Some(prompt) = payload.get("prompt").and_then(|v| v.as_str()) else {
        return Ok(None);
    };
    if prompt.trim().is_empty() || is_task_notification(prompt) {
        return Ok(None);
    }
    let session_id = session_id(payload);
    let plan_mode = payload.get("permission_mode").and_then(|v| v.as_str()) == Some("plan");
    let events = store.session_events(repo, session_id)?;
    // A skipped prompt carries its mode too, so "ok" after leaving plan mode
    // still ends the planning episode.
    let continuing_episode = events.iter().rev().find(|e| e.event_kind == "user_intent" || e.event_kind == RECALL_SKIPPED).is_some_and(|e| e.tool_name == PLAN_PROMPT_TOOL);
    let prompt_tool = if plan_mode { PLAN_PROMPT_TOOL } else { PROMPT_TOOL };

    // "ok", "sigue", "/compact": pins and the plan-flow text still go out,
    // but no recall, no work cue, and no `user_intent` -- so it never becomes
    // the session's `last_prompt` that seeds subagents and the guide.
    if let Some(reason) = agentops_retrieval::trivial::is_trivial_prompt(prompt) {
        store.record_session_event(repo, session_id, prompt_tool, reason.as_str(), None, RECALL_SKIPPED)?;
        let mut parts = Vec::new();
        let pinned = crate::session_guide::build_pinned_context(store, repo, personal)?;
        if !pinned.is_empty() {
            parts.push(pinned);
        }
        if plan_mode && continuing_episode {
            parts.push(PLAN_FLOW_REMINDER.to_string());
        } else if plan_mode {
            parts.push(plan_flow_directive(agentops_path(payload, repo)));
        }
        if parts.is_empty() {
            return Ok(None);
        }
        let context = cap(&parts.join("\n\n"), PLAN_FLOW_BUDGET + crate::budget::PIN_BUDGET, 0).text;
        return Ok(Some(hook_output("UserPromptSubmit", Some(&context), None)));
    }

    let capped = cap(prompt, DEFAULT_CHAR_BUDGET, 0);
    let redacted = agentops_security::redact(&capped.text);
    store.record_session_event(repo, session_id, prompt_tool, &redacted.text, None, "user_intent")?;

    let mut parts = Vec::new();
    let pinned = crate::session_guide::build_pinned_context(store, repo, personal)?;
    if !pinned.is_empty() {
        parts.push(pinned);
    }
    if plan_mode && continuing_episode {
        parts.push(PLAN_FLOW_REMINDER.to_string());
    } else if plan_mode {
        parts.push(plan_flow_directive(agentops_path(payload, repo)));
        // The whole seed, even pointers shown earlier in the session: the
        // plan is built from this, and earlier context may be compacted.
        // Only memories the session wrote itself stay out.
        let seed = agentops_retrieval::recall_scored_with(store, repo, prompt, PLAN_SEED_MAX_ITEMS, &crate::work_recall::written_ids(&events), embedder)?;
        record_prompt_cue(store, repo, session_id, &seed)?;
        push_seed(store, repo, session_id, &crate::work_recall::claim_context(&events, None), &mut parts, &seed.into_iter().map(|(p, _)| p).collect::<Vec<_>>(), PLAN_FLOW_BUDGET + crate::budget::PIN_BUDGET)?;
    } else {
        // What the main context has been shown; a subagent's injections
        // went to its own context (milestone 3b).
        let shown = crate::work_recall::excluded_ids(&events, None);
        let seed = agentops_retrieval::recall_scored_with(store, repo, prompt, DEFAULT_SEED_MAX_ITEMS, &shown, embedder)?;
        record_prompt_cue(store, repo, session_id, &seed)?;
        push_seed(store, repo, session_id, &crate::work_recall::claim_context(&events, None), &mut parts, &seed.into_iter().map(|(p, _)| p).collect::<Vec<_>>(), PLAN_FLOW_BUDGET + crate::budget::PIN_BUDGET)?;
    }
    if let (Some(personal), false) = (personal, plan_mode && continuing_episode) {
        let context = crate::work_recall::claim_context(&events, None);
        push_personal_seed(store, personal, session_id, &context, prompt, &crate::work_recall::written_ids(&events), "prompt_seed", &mut parts, PLAN_FLOW_BUDGET + crate::budget::PIN_BUDGET, embedder)?;
    }
    if parts.is_empty() {
        return Ok(None);
    }
    let context = cap(&parts.join("\n\n"), PLAN_FLOW_BUDGET + crate::budget::PIN_BUDGET, 0).text;
    Ok(Some(hook_output("UserPromptSubmit", Some(&context), None)))
}

// ---------------------------------------------------------------------
// PreToolUse
// ---------------------------------------------------------------------

/// The server-side switch for command cues (`AGENTOPS_COMMAND_CUES=on`).
/// Off by default: in milestone 5's evidence replays every pointer they
/// injected was noise and they missed the one case they were built for
/// (E2; docs/engineering/handoffs/m5b-report.md), and a pointer that's usually
/// noise teaches agents to skip pointers. Replays still evaluate them. Read
/// on the server, from its own environment: setting it in a repo's Claude
/// settings does nothing.
pub const COMMAND_CUES_ENV: &str = "AGENTOPS_COMMAND_CUES";

fn command_cues_enabled() -> bool {
    std::env::var(COMMAND_CUES_ENV).is_ok_and(|v| v.eq_ignore_ascii_case("on"))
}

/// What this server offers a session (H3), returned beside the
/// `sessionstart` reply so a client can tell without guessing from its
/// version. `handoff` (H4) needs no key, so it is always on.
pub fn capabilities() -> Vec<&'static str> {
    capabilities_with(command_cues_enabled())
}

fn capabilities_with(command_cues: bool) -> Vec<&'static str> {
    command_cues.then_some("command_cues").into_iter().chain(["handoff"]).collect()
}

/// A proactive secret-exposure warning that reuses the existing
/// redaction/filename-classification code directly, joined with a command
/// cue's recall when `command_cues`. Neither sets `permissionDecision`:
/// the tool call proceeds through Claude Code's normal permission flow
/// untouched. Only a write to Claude Code's memory files is denied, and
/// `ExitPlanMode` gets the plan check. Recording the warning is
/// best-effort; the warning itself is the point.
fn pre_tool_use(store: &dyn GraphStore, repo: &str, payload: &Value, command_cues: bool) -> Result<Option<Value>> {
    let tool_name = payload.get("tool_name").and_then(|v| v.as_str()).unwrap_or("");
    let tool_input = payload.get("tool_input").cloned().unwrap_or(Value::Null);
    if tool_name == "ExitPlanMode" {
        let gated = payload.get(GATE_ENABLED_FIELD).and_then(Value::as_bool).unwrap_or(false);
        return check_presented_plan(store, repo, session_id(payload), &tool_input, gated);
    }
    if is_memory_write(tool_name, &tool_input) {
        let path = tool_input.get("file_path").and_then(|v| v.as_str()).unwrap_or_default();
        let _ = store.record_session_event(repo, session_id(payload), tool_name, path, None, MEMORY_WRITE_REDIRECTED);
        return Ok(Some(serde_json::json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": MEMORY_REDIRECT_REASON } })));
    }
    let warning = detect_secret_exposure(tool_name, &tool_input);
    if let Some(warning) = &warning {
        let _ = store.record_session_event(repo, session_id(payload), tool_name, warning, None, "secret_exposure_warning");
    }
    // A command that starts or calls a local server, deploys, or runs on
    // another host recalls before it runs (milestone 5 follow-up), so a
    // rule about where things run arrives in time. Context only: the
    // command is never denied or rewritten. Repo memories only.
    let recalled = match command_cue(tool_name, &tool_input).filter(|_| command_cues) {
        Some(cue) => work_cue(store, repo, payload, &cue, None).unwrap_or_else(|e| {
            eprintln!("agentops: command cue failed (non-fatal): {e:#}");
            None
        }),
        None => None,
    };
    if warning.is_none() && recalled.is_none() {
        return Ok(None);
    }
    let context = [warning.clone(), recalled].into_iter().flatten().collect::<Vec<_>>().join("\n\n");
    Ok(Some(hook_output("PreToolUse", Some(&context), warning.map(|w| format!("agentops: {w}")).as_deref())))
}

/// A `Bash` call whose command is a command cue (`command_class`).
fn command_cue(tool_name: &str, tool_input: &Value) -> Option<agentops_retrieval::work_recall::WorkCue> {
    if tool_name != "Bash" {
        return None;
    }
    let command = tool_input.get("command").and_then(Value::as_str)?;
    let (class, _) = agentops_retrieval::work_recall::command_class(command)?;
    Some(agentops_retrieval::work_recall::WorkCue::Command { class, text: agentops_security::redact(command).text })
}

/// `event_kind` of a write to Claude Code's local memory that was sent to
/// `add_note` instead.
pub const MEMORY_WRITE_REDIRECTED: &str = "memory_write_redirected";

const MEMORY_REDIRECT_REASON: &str = "AgentOps is this repo's memory: Claude Code's local memory files (MEMORY.md and the files beside it) aren't written here. Record this with the add_note MCP tool instead (it reaches the remote server when the repo is connected to one). Set note_type to gotcha, decision or knowledge, and add one tag saying what kind of memory it is: memory-kind:semantic (a fact and the reason behind it), memory-kind:episodic (what happened in a session), or memory-kind:procedural (a rule that must always hold). If it updates something already recorded, say so in the body. If it is about the user rather than this repo (their preferences, how they like to work), pass personal: true: it then follows them into every repo.";

/// A `Write`/`Edit`/`MultiEdit` into Claude Code's per-project memory
/// directory (`~/.claude/projects/<project>/memory/`). Reads aren't
/// touched: existing MEMORY.md files stay readable until they're imported
/// (milestone 2). Backslashes are normalized so a Windows path matches too.
fn is_memory_write(tool_name: &str, tool_input: &Value) -> bool {
    if !matches!(tool_name, "Write" | "Edit" | "MultiEdit") {
        return false;
    }
    let Some(path) = tool_input.get("file_path").and_then(|v| v.as_str()) else { return false };
    let path = path.replace('\\', "/");
    path.split_once("/.claude/projects/").is_some_and(|(_, rest)| rest.split('/').nth(1) == Some("memory"))
}

/// `event_kind` of a plan sent back for a missing section, and of one let
/// through anyway with a warning.
pub const PLAN_NUDGE: &str = "plan_nudge";
pub const PLAN_PRESENTED_INCOMPLETE: &str = "plan_presented_incomplete";
/// A plan that passed the check, described by the path it took ("short
/// path" or "full flow").
pub const PLAN_PRESENTED: &str = "plan_presented";

const RESEARCH_SECTION: (&str, &str) = ("Research performed", "recall first (the plan skill's gotcha/decision check) and record it under a \"Research performed\" heading");

/// Sections every presented plan must carry (headings, matched
/// case-insensitively), with what to do when one is missing.
const REQUIRED_PLAN_SECTIONS: &[(&str, &str)] = &[RESEARCH_SECTION, ("Council verdict", "run the audit-plan skill and put its verdict under a \"Council verdict\" heading")];

/// The short path's sections and skills, for a trivial change
/// (`plan_path`): no library-docs, no audit-plan, no council.
const SHORT_PATH_SECTIONS: &[(&str, &str)] = &[RESEARCH_SECTION, ("Trivial change", "list the file path(s) and a rough line count under a heading that starts with \"Trivial change\"")];
const SHORT_PATH_SKILLS: &[&str] = &["plan"];

/// Required on either path when the repo's approval gate is on (the CLI
/// says so in `GATE_ENABLED_FIELD`): the files and commands the plan may
/// change once accepted (ADR 0059).
static SCOPE_SECTION: (&str, &str) = ("Scope", "list every file the plan changes, plus `cmd: <command>` lines for commands it runs and `tool: <name>` lines for other tools that write, under a heading that is exactly \"Scope\", because this repo's approval gate needs an accepted plan before anything changes; under an accepted plan only calls in the approval tier ask: anything that may not be undoable, a command whose leading words include a destructive verb (delete, drop, reset, remove, kill, uninstall and similar) even when it's reversible, secrets, the gate's own state, and shell code the gate can't read ahead (`agentops gate explain '<cmd>'` shows how a command is judged); a `cmd:` line doesn't lower these, and a subagent is denied instead; anything else outside the Scope is allowed and logged as drift in .context/agentops-gate-log.jsonl");

/// The files a short-path plan may never touch: the flow's own enforcement
/// (decision 722386). They're fixed names, so unlike the other criteria
/// (auth, payment, data paths), which the agent declares, the check can
/// verify them against the plan's "Trivial change" section.
const SHORT_PATH_EXCLUDED_FILES: &[&str] = &["hooks.rs", "plan-flow.md", "plan.md", "audit-plan.md"];

/// A plan's heading lines, lowercased, leaving out `#` lines inside fenced
/// code blocks (a shell comment there isn't a heading).
fn plan_headings(plan: &str) -> Vec<String> {
    let mut in_fence = false;
    let mut headings = Vec::new();
    for line in plan.lines() {
        let t = line.trim_start();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
        } else if !in_fence && t.starts_with('#') {
            headings.push(t.to_lowercase());
        }
    }
    headings
}

/// Which flow a presented plan is held to.
#[derive(Debug, PartialEq)]
enum PlanPath {
    Full,
    Short,
    /// It has a "Trivial change" heading that doesn't qualify, and why:
    /// held to the full flow, and the send-back says so.
    Disqualified(String),
}

/// The short path: a heading that starts with "trivial change" once its
/// `#`s are stripped, with no negation in it ("not", "never", "-n't"), no
/// "Council verdict" heading (a plan with both is judged as a full one),
/// and no excluded file named in its section. Not
/// `agentops_retrieval::trivial`, which classifies prompts, not plans.
fn plan_path(plan: &str, headings: &[String]) -> PlanPath {
    let strip = |h: &str| h.trim_start().trim_start_matches('#').trim().to_string();
    let Some(heading) = headings.iter().map(|h| strip(h)).find(|h| h.starts_with("trivial change")) else {
        return PlanPath::Full;
    };
    let negated = heading.split(|c: char| !(c.is_alphanumeric() || c == '\'' || c == '’')).any(|w| matches!(w, "not" | "never" | "cannot") || w.ends_with("n't") || w.ends_with("n’t"));
    if negated {
        return PlanPath::Disqualified("its \"Trivial change\" heading is negated".into());
    }
    if headings.iter().any(|h| h.contains("council verdict")) {
        return PlanPath::Full;
    }
    // The section: from the trivial heading up to the next heading.
    let lines: Vec<&str> = plan.lines().collect();
    let is_heading = |l: &&str| l.trim_start().starts_with('#');
    let section = match lines.iter().position(|l| is_heading(l) && strip(&l.to_lowercase()).starts_with("trivial change")) {
        Some(i) => {
            let end = lines[i + 1..].iter().position(is_heading).map_or(lines.len(), |j| i + 1 + j);
            lines[i..end].join("\n").to_lowercase()
        }
        None => String::new(),
    };
    if let Some(file) = SHORT_PATH_EXCLUDED_FILES.iter().find(|f| section.contains(*f)) {
        return PlanPath::Disqualified(format!("its \"Trivial change\" section names {file}, part of the flow's own enforcement"));
    }
    PlanPath::Short
}

/// Soft enforcement of the task-start flow (milestone 1, item 6). On
/// Claude Code 2.1.286 a `PreToolUse` deny on `ExitPlanMode` is obeyed: the
/// plan isn't shown and the agent gets the reason (spike, 2026-10-14). The
/// first plan in a planning episode that lacks a required section, or
/// whose episode has no recorded recall call or flow skill run (see
/// `recorded_post_tool_event`), is denied with a reason naming what's
/// missing. After
/// `ENFORCE_MAX_NUDGES` nudges it goes through with a warning shown to the
/// user, so this can never loop. An episode starts after the last
/// ordinary-mode prompt. If `tool_input.plan` is missing (another Claude
/// Code version), the plan goes through untouched.
fn check_presented_plan(store: &dyn GraphStore, repo: &str, session_id: &str, tool_input: &Value, gated: bool) -> Result<Option<Value>> {
    let Some(plan) = tool_input.get("plan").and_then(|v| v.as_str()) else {
        return Ok(None);
    };
    let headings = plan_headings(plan);
    let path = plan_path(plan, &headings);
    let (sections, skills) = if path == PlanPath::Short { (SHORT_PATH_SECTIONS, SHORT_PATH_SKILLS) } else { (REQUIRED_PLAN_SECTIONS, FLOW_SKILLS) };
    let mut missing: Vec<&(&str, &str)> = sections.iter().filter(|(name, _)| !headings.iter().any(|h| h.contains(&name.to_lowercase()))).collect();
    // Matched exactly, not by `contains`: "Out of scope" isn't one.
    if gated && !crate::gate::has_scope_heading(plan) {
        missing.push(&SCOPE_SECTION);
    }

    // Evidence that the flow ran, from this episode only (after the last
    // ordinary-mode prompt). Headings alone let a plan that skipped recall
    // through (milestone 1 check 1, 2026-10-16).
    let events = store.session_events(repo, session_id)?;
    let episode = events.iter().rposition(|e| e.event_kind == "user_intent" && e.tool_name == PROMPT_TOOL).map_or(&events[..], |i| &events[i + 1..]);
    let mut unrun = Vec::new();
    if !episode.iter().any(|e| e.event_kind == RECALL_CALL) {
        unrun.push("recall (related_context, get_symbol or list_gotchas)".to_string());
    }
    for skill in skills {
        if !episode.iter().any(|e| e.event_kind == FLOW_SKILL && e.description == *skill) {
            unrun.push(format!("the {skill} skill"));
        }
    }
    if missing.is_empty() && unrun.is_empty() {
        // Which path passed, so the short path's use can be reviewed
        // against its revert criterion (decision 722386).
        let taken = if path == PlanPath::Short { "short path" } else { "full flow" };
        store.record_session_event(repo, session_id, "ExitPlanMode", taken, None, PLAN_PRESENTED)?;
        return Ok(None);
    }

    let mut problems = Vec::new();
    if let PlanPath::Disqualified(why) = &path {
        problems.push(format!("{why}, so the full flow applies"));
    }
    if !missing.is_empty() {
        problems.push(format!("this plan has no {} section", missing.iter().map(|(name, _)| format!("\"{name}\"")).collect::<Vec<_>>().join(" and ")));
    }
    if !unrun.is_empty() {
        problems.push(format!("there's no sign you ran {}", unrun.join(", ")));
    }
    let problems = problems.join("; ");
    let nudges_this_episode = episode.iter().filter(|e| e.event_kind == PLAN_NUDGE).count();
    if nudges_this_episode < crate::budget::ENFORCE_MAX_NUDGES {
        store.record_session_event(repo, session_id, "ExitPlanMode", &format!("plan sent back: {problems}"), None, PLAN_NUDGE)?;
        let mut steps: Vec<String> = unrun.iter().map(|step| format!("run {step}")).collect();
        steps.extend(missing.iter().map(|(_, step)| step.to_string()));
        let reason = format!("AgentOps task-start flow: {problems}. Before presenting it, {}. Then call ExitPlanMode again.", steps.join("; then "));
        return Ok(Some(serde_json::json!({ "hookSpecificOutput": { "hookEventName": "PreToolUse", "permissionDecision": "deny", "permissionDecisionReason": reason } })));
    }
    store.record_session_event(repo, session_id, "ExitPlanMode", &format!("plan presented anyway: {problems}"), None, PLAN_PRESENTED_INCOMPLETE)?;
    Ok(Some(hook_output("PreToolUse", None, Some(&format!("agentops: this plan skipped part of the task-start flow ({problems}). Review it with that in mind.")))))
}

fn detect_secret_exposure(tool_name: &str, tool_input: &Value) -> Option<String> {
    match tool_name {
        "Bash" => {
            let command = tool_input.get("command").and_then(|v| v.as_str())?;
            let redaction = agentops_security::redact(command);
            (redaction.redacted_count > 0).then(|| "this command appears to contain a credential-shaped string — double-check before running it".to_string())
        }
        "Read" | "Edit" | "Write" | "NotebookEdit" => {
            let path = tool_input.get("file_path").and_then(|v| v.as_str())?;
            agentops_security::is_secret_bearing_filename(Path::new(path)).then(|| format!("{path} looks like a secret-bearing file"))
        }
        _ => None,
    }
}

// ---------------------------------------------------------------------
// SubagentStart
// ---------------------------------------------------------------------

/// Subagents load no CLAUDE.md or AGENTS.md (spike, 2026-10-14), so this
/// hook is the only way project memory reaches them. For a planning or
/// review agent (`SEEDED_AGENTS`), injects the pinned notes and a recall
/// seed built from the session's latest user prompt (the payload carries no
/// task of its own), within `SUBAGENT_SEED_BUDGET`. Nothing is recorded as
/// injected: a subagent's context isn't the main session's, so the main
/// session must still be able to see these pointers itself.
fn subagent_start(store: &dyn GraphStore, repo: &str, personal: Option<&str>, payload: &Value, embedder: Option<&'static (dyn agentops_embeddings::Embedder + Sync)>) -> Result<Option<Value>> {
    use crate::budget::{PLAN_SEED_MAX_ITEMS, SUBAGENT_SEED_BUDGET};

    if !is_relevant("subagentstart", payload) {
        return Ok(None);
    }
    // Every seeded agent learns which `path` to pass. The council's own
    // prompt already says to look things up before grepping and haiku
    // ignored it (milestone 1 check 3), so it's repeated here, first, as
    // an experiment the next check 3 run decides.
    let path = agentops_path(payload, repo);
    let mut parts = vec![if payload.get("agent_type").and_then(|v| v.as_str()).is_some_and(|t| t.starts_with("plan-council-")) {
        format!("First, before any Read, Grep or Bash: call `get_symbol`, `related_context` or `list_gotchas` (`path: \"{path}\"`) for each file and symbol the plan names.")
    } else {
        format!("Pass `path: \"{path}\"` to every agentops tool.")
    }];
    let pinned = crate::session_guide::build_pinned_context(store, repo, personal)?;
    if !pinned.is_empty() {
        parts.push(pinned);
    }
    if let Some(prompt) = last_prompt(store, repo, session_id(payload))? {
        let written = crate::work_recall::written_ids(&store.session_events(repo, session_id(payload))?);
        let seed = agentops_retrieval::recall_seed_with(store, repo, &prompt, PLAN_SEED_MAX_ITEMS, &written, embedder)?;
        if !seed.is_empty() {
            // Shown in the subagent's own context, so its work-time recall
            // doesn't repeat it; the main session can still be shown these.
            if let Some(agent) = agent_id(payload) {
                let ids = seed.iter().map(|p| p.node_id.to_string()).collect::<Vec<_>>().join(",");
                store.record_session_event_in(repo, session_id(payload), "subagent_seed", &format!("ids {ids}"), None, RECALL_INJECTED, Some(agent))?;
                store.claim_shown(repo, session_id(payload), agent, &seed.iter().map(|p| p.node_id).collect::<Vec<_>>(), "subagent_seed")?;
            }
            const HEADER: &str = "Recalled from AgentOps for the task you were spawned for (pointers; query `get_symbol`/`related_context`/`list_gotchas` or `fetch_content` with the id before grepping):";
            parts.push(format!("{HEADER}\n{}", seed.iter().map(|p| p.render()).collect::<Vec<_>>().join("\n")));
        }
        if let (Some(personal), Some(agent)) = (personal, agent_id(payload)) {
            let written = crate::work_recall::written_ids(&store.session_events(repo, session_id(payload))?);
            push_personal_seed(store, personal, session_id(payload), agent, &prompt, &written, "subagent_seed", &mut parts, SUBAGENT_SEED_BUDGET + crate::budget::PIN_BUDGET, embedder)?;
        }
    }
    let context = cap(&parts.join("\n\n"), SUBAGENT_SEED_BUDGET + crate::budget::PIN_BUDGET, 0).text;
    Ok(Some(hook_output("SubagentStart", Some(&context), None)))
}

// ---------------------------------------------------------------------
// SessionStart
// ---------------------------------------------------------------------

fn session_start(store: &dyn GraphStore, repo: &str, personal: Option<&str>, payload: &Value) -> Result<Option<Value>> {
    // `source` is one of startup/resume/clear/compact/fork. AgentOps never
    // needs a `PreCompact` hook because `session_events` already persists
    // durably and incrementally throughout the session -- gating here is
    // the only "checkpoint" logic needed (ADR 0035). `startup` is included
    // so a brand-new session also gets primed: there's nothing yet to
    // resume, but `build_repo_briefing`'s fallback still has real
    // repo-level context to offer.
    let source = payload.get("source").and_then(|v| v.as_str());
    let Some(session_id) = payload.get("session_id").and_then(|v| v.as_str()) else {
        return Ok(None);
    };
    if let Some(model) = payload.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()) {
        let last = store.session_events(repo, session_id)?.into_iter().rev().find(|e| e.event_kind == SESSION_MODEL);
        if last.is_none_or(|e| e.description != model) {
            store.record_session_event(repo, session_id, "SessionStart", model, None, SESSION_MODEL)?;
        }
    }
    // A handoff receipt (H4) is taken on any start: the frozen guide goes
    // first, or the reason it wasn't accepted.
    let handoff = payload.get(crate::handoff::RECEIPT_FIELD).map(|r| {
        let (id, hash) = (r.get("receipt_id").and_then(Value::as_i64).unwrap_or_default(), r.get("content_hash").and_then(Value::as_str).unwrap_or_default());
        let agent = payload.get(AGENT_FIELD).and_then(Value::as_str).unwrap_or(CLAUDE_CODE_AGENT);
        match crate::handoff::receive(store, repo, session_id, agent, id, hash) {
            Ok(text) => format!("Another agent handed this task to you (AgentOps receipt {id}). Its session guide, frozen at the handoff, follows; check it against the repo before acting on it.\n\n{text}"),
            Err(e) => format!("An AgentOps handoff receipt was presented but not accepted: {e:#}. Nothing from it is loaded."),
        }
    });
    if handoff.is_none() && !matches!(source, Some("compact") | Some("resume") | Some("startup")) {
        return Ok(None);
    }
    // Earlier work-time injections left the context with the compaction:
    // they may be shown again, and activation starts over (milestone 3b).
    if source == Some("compact") {
        store.record_session_event(repo, session_id, "SessionStart", "compact", None, crate::work_recall::CONTEXT_RESET)?;
    }
    let guide = crate::session_guide::build(store, repo, session_id)?;
    let guide = if guide.is_empty() { crate::session_guide::build_repo_briefing(store, repo)? } else { guide };
    // Sticky pins are a standing directive, prepended ahead of the
    // session-resume guide/briefing -- and checked for emptiness only after
    // this concatenation, so a session with pins but no other activity yet
    // still emits output.
    let pinned = crate::session_guide::build_pinned_context(store, repo, personal)?;
    let guide = if pinned.is_empty() { guide } else if guide.is_empty() { pinned } else { format!("{pinned}\n\n{guide}") };
    let guide = match handoff {
        Some(handoff) if guide.is_empty() => handoff,
        Some(handoff) => format!("{handoff}\n\n{guide}"),
        None => guide,
    };
    Ok((!guide.is_empty()).then(|| hook_output("SessionStart", Some(&guide), None)))
}

/// Nanosecond timestamp used only to keep each captured event's `path`
/// unique (see `upsert_node`'s natural-key doc comment — `add_node` is used
/// directly here instead, since each hook-capture event is a distinct
/// occurrence to record, never one to update in place).
pub(crate) fn now_nanos() -> u128 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn store() -> (tempfile::TempDir, Box<dyn GraphStore>, String) {
        let dir = tempfile::tempdir().unwrap();
        let store = crate::open_store(dir.path()).unwrap();
        let repo = crate::repo_name(dir.path());
        (dir, store, repo)
    }

    #[test]
    fn render_tool_response_passes_through_a_plain_string() {
        assert_eq!(render_tool_response(&json!("hello")), "hello");
    }

    #[test]
    fn render_tool_response_extracts_text_from_the_real_claude_code_shape() {
        assert_eq!(render_tool_response(&json!({"type": "text", "text": "hello world"})), "hello world");
    }

    #[test]
    fn render_tool_response_falls_back_to_stringifying_an_unrecognized_shape() {
        assert_eq!(render_tool_response(&json!({"a": 1})), r#"{"a":1}"#);
    }

    #[test]
    fn is_git_op_recognizes_common_verbs_but_not_plain_git_status() {
        assert!(is_git_op("git commit -m 'wip'"));
        assert!(is_git_op("git push origin main"));
        assert!(!is_git_op("git status"));
        assert!(!is_git_op("echo git commit"));
    }

    #[test]
    fn is_relevant_skips_a_read_outside_the_repo_but_not_one_inside_an_edit_a_large_output_or_a_secret() {
        assert!(!is_relevant("posttooluse", &json!({ "tool_name": "Read", "tool_input": {"file_path": "/elsewhere/main.rs"}, "tool_response": "short" })), "no repo-relative path: outside the repo");
        assert!(is_relevant("posttooluse", &json!({ "tool_name": "Read", "tool_input": {"file_path": "/r/src/main.rs"}, "tool_response": "short", REL_PATH_FIELD: "src/main.rs" })));
        assert!(is_relevant("posttooluse", &json!({ "tool_name": "Grep", "tool_input": {"pattern": "fn main"} })));
        assert!(!is_relevant("posttooluse", &json!({ "tool_name": "Bash", "tool_input": {"command": "ls"}, "tool_response": "short" })));
        assert!(is_relevant("posttooluse", &json!({ "tool_name": "Edit", "tool_input": {"file_path": "src/main.rs"}, "tool_response": "ok" })));
        assert!(is_relevant("posttooluse", &json!({ "tool_name": "Read", "tool_response": "x".repeat(DEFAULT_CHAR_BUDGET + 1) })));
        assert!(!is_relevant("pretooluse", &json!({ "tool_name": "Read", "tool_input": {"file_path": "src/main.rs"} })));
        assert!(is_relevant("pretooluse", &json!({ "tool_name": "Read", "tool_input": {"file_path": ".env"} })));
        assert!(is_relevant("posttooluse", &json!({ "tool_name": "mcp__agentops__related_context", "tool_input": {} })));
        assert!(is_relevant("posttooluse", &json!({ "tool_name": "Skill", "tool_input": {"skill": "audit-plan"} })));
        assert!(!is_relevant("posttooluse", &json!({ "tool_name": "Skill", "tool_input": {"skill": "session"} })));
        assert!(!is_relevant("posttooluse", &json!({ "tool_name": "mcp__agentops__list_gotchas", "tool_input": {}, "agent_id": "a1" })), "a subagent's recall is never sent");
        assert!(is_relevant("posttooluse", &json!({ "tool_name": "mcp__agentops__fetch_content", "tool_input": {"id": 7}, "agent_id": "a1" })), "a subagent's follow is");
        assert!(is_relevant("userpromptsubmit", &json!({ "prompt": "hi" })));
        assert!(!is_relevant("userpromptsubmit", &json!({ "prompt": "<task-notification>x" })));
        assert!(!is_relevant("userpromptsubmit", &json!({ "prompt": "<agent-message from=\"a1\">\n[Subagent hand-back] report\n</agent-message>" })));
    }

    #[test]
    fn memory_write_ids_reads_the_result_line_or_set_memory_class_id_and_write_tools_are_relevant() {
        let reply = |text: &str| json!([{ "type": "text", "text": text }]);
        assert_eq!(memory_write_ids(&json!({}), &reply("Wrote x.md (gotcha).\nresult: {\"node_id\":7,\"written\":true}")), vec![7]);
        assert!(memory_write_ids(&json!({}), &reply("Not written: it nearly copies node 3.\nresult: {\"node_id\":null,\"written\":false}")).is_empty(), "a duplicate");
        assert!(memory_write_ids(&json!({}), &reply("Dry run: would write x.md.\nresult: {\"node_id\":9,\"written\":false}")).is_empty(), "a dry run");
        assert_eq!(memory_write_ids(&json!({}), &json!({ "type": "text", "text": "Ingested 40 note(s).\nresult: {\"written_ids\":[4,5]}" })), vec![4, 5]);
        assert_eq!(memory_write_ids(&json!({ "path": "r", "id": 12, "memory_class": "durable" }), &reply("Classed 12 durable.")), vec![12]);
        assert!(memory_write_ids(&json!({}), &reply("an error, no result line")).is_empty());
        for tool in MEMORY_WRITE_TOOLS {
            assert!(is_relevant("posttooluse", &json!({ "tool_name": tool, "tool_input": {}, "tool_response": "ok" })), "{tool} must reach the server");
        }
    }

    #[test]
    fn only_an_add_note_that_created_a_note_stamps_its_writer_and_never_over_an_earlier_one() {
        let (_dir, store, repo) = store();
        let post = |tool: &str, input: Value, text: String, session: &str| {
            handle(store.as_ref(), &repo, "posttooluse", &json!({ "tool_name": tool, "tool_input": input, "tool_response": [{ "type": "text", "text": text }], "session_id": session })).unwrap();
        };
        let provenance = |id: i64| store.get_node(&repo, id).unwrap().unwrap().provenance;

        let new = gotcha(store.as_ref(), &repo, "New note", "x");
        post("mcp__agentops__add_note", json!({ "path": repo }), format!("Wrote x.md.\nresult: {{\"node_id\":{new},\"written\":true,\"already_exists\":false}}"), "s1");
        assert_eq!(provenance(new), agentops_graph::Provenance { agent: Some(CLAUDE_CODE_AGENT.into()), session: Some("s1".into()), origin: None });

        let resaved = gotcha(store.as_ref(), &repo, "Old note", "x");
        post("mcp__agentops__add_note", json!({ "path": repo }), format!("Wrote x.md.\nresult: {{\"node_id\":{resaved},\"written\":true,\"already_exists\":true}}"), "s1");
        assert_eq!(provenance(resaved), agentops_graph::Provenance::default(), "a re-save is not authorship");

        let proposal = gotcha(store.as_ref(), &repo, "Merged proposal", "x");
        let by_consolidation = agentops_graph::Provenance { agent: Some("consolidation".into()), session: Some("s0".into()), origin: Some(agentops_graph::Origin::Consolidation) };
        store.set_provenance(&repo, proposal, &by_consolidation).unwrap();
        post("mcp__agentops__set_memory_class", json!({ "path": repo, "id": proposal, "memory_class": "durable" }), format!("Classed {proposal} durable."), "s2");
        post("mcp__agentops__add_note", json!({ "path": repo }), format!("Wrote x.md.\nresult: {{\"node_id\":{proposal},\"written\":true,\"already_exists\":false}}"), "s2");
        assert_eq!(provenance(proposal), by_consolidation, "neither a reclassification nor a later stamp rewrites the first writer");

        post("mcp__agentops__add_note", json!({ "path": repo }), "Wrote x.md.\nresult: {\"node_id\":999999,\"written\":true,\"already_exists\":false}".to_string(), "s3");
    }

    #[test]
    fn a_session_start_records_its_model_once_and_again_only_when_it_changes() {
        let (_dir, store, repo) = store();
        let start = |model: Option<&str>, source: &str| {
            let mut payload = json!({ "session_id": "c1", "source": source, "agent": "codex" });
            if let Some(m) = model {
                payload["model"] = json!(m);
            }
            handle(store.as_ref(), &repo, "sessionstart", &payload).unwrap();
        };
        start(Some("gpt-5.6-terra"), "startup");
        start(Some("gpt-5.6-terra"), "resume");
        start(None, "compact");
        start(Some("gpt-5.4-mini"), "resume");
        let models: Vec<String> = store.session_events(&repo, "c1").unwrap().into_iter().filter(|e| e.event_kind == SESSION_MODEL).map(|e| e.description).collect();
        assert_eq!(models, ["gpt-5.6-terra", "gpt-5.4-mini"]);
    }

    #[test]
    fn a_codex_add_note_is_stamped_codex_and_an_unknown_agent_falls_back_to_claude_code() {
        let (_dir, store, repo) = store();
        let provenance = |id: i64| store.get_node(&repo, id).unwrap().unwrap().provenance;
        // Codex's PostToolUse for an MCP tool, as the H3 step 0 probe saw it:
        // the call result arrives as its JSON text (gotcha 484565).
        let codex_post = |id: i64, agent: &str, session: &str| {
            let result = json!({ "content": [{ "type": "text", "text": format!("Wrote x.md (gotcha).\nresult: {{\"node_id\":{id},\"written\":true,\"already_exists\":false}}") }], "isError": false });
            handle(store.as_ref(), &repo, "tool.after", &json!({ "tool_name": "mcp__agentops__add_note", "tool_input": { "path": repo }, "tool_response": result.to_string(), "session_id": session, "model": "gpt-5.6-terra", "agent": agent })).unwrap();
        };

        let by_codex = gotcha(store.as_ref(), &repo, "Written from Codex", "x");
        codex_post(by_codex, "codex", "c1");
        assert_eq!(provenance(by_codex), agentops_graph::Provenance { agent: Some("codex".into()), session: Some("c1".into()), origin: None });
        let written: Vec<i64> = store.session_events(&repo, "c1").unwrap().iter().filter(|e| e.event_kind == MEMORY_WRITTEN).flat_map(|e| parse_injected(&e.description)).collect();
        assert_eq!(written, vec![by_codex], "it also counts as written in that session");

        let by_other = gotcha(store.as_ref(), &repo, "Written by an unknown tool", "x");
        codex_post(by_other, "some-other-tool", "c2");
        assert_eq!(provenance(by_other).agent.as_deref(), Some(CLAUDE_CODE_AGENT), "an agent this server doesn't know is never stored");
    }

    #[test]
    fn only_an_mcp_result_string_is_unwrapped() {
        let result = json!({ "content": [{ "type": "text", "text": "first" }, { "type": "text", "text": "second" }], "isError": false });
        assert_eq!(render_tool_response(&json!(result.to_string())), "first\nsecond");
        assert_eq!(render_tool_response(&result), "first\nsecond");
        let json_file = r#"{"name": "agentops", "version": "1"}"#;
        assert_eq!(render_tool_response(&json!(json_file)), json_file, "a JSON file's contents stay as they are");
    }

    #[test]
    fn a_memory_the_session_wrote_is_never_recalled_in_that_session_but_is_in_a_fresh_one() {
        let (_dir, store, repo) = store();
        let id = gotcha(store.as_ref(), &repo, "Release tagging needs the changelog bumped first", "Tagging a release fails unless docs/release.md has the changelog entry.");
        let wrote = json!({ "tool_name": "mcp__agentops__add_note", "tool_input": { "path": repo }, "tool_response": [{ "type": "text", "text": format!("Wrote x.md (gotcha) and ingested it.\nresult: {{\"node_id\":{id},\"written\":true}}") }], "session_id": "s" });
        handle(store.as_ref(), &repo, "posttooluse", &wrote).unwrap();
        let shows = |out: String| out.contains(&format!("(id {id})"));
        let read = |session: &str, agent: Option<&str>| {
            let mut payload = json!({ "tool_name": "Read", "tool_input": {"file_path": "/r/docs/release.md"}, "tool_response": {"type": "text", "text": "# Release checklist"}, "session_id": session, REL_PATH_FIELD: "docs/release.md" });
            if let Some(agent) = agent {
                payload["agent_id"] = json!(agent);
            }
            context(handle(store.as_ref(), &repo, "posttooluse", &payload).unwrap())
        };
        assert!(!shows(read("s", None)), "a file cue in the main context");
        assert!(!shows(read("s", Some("a1"))), "a subagent's file cue");
        assert!(!shows(prompt(store.as_ref(), &repo, "the release tagging changelog step", "default")), "a prompt seed");
        assert!(!shows(prompt(store.as_ref(), &repo, "plan the release tagging changelog step", "plan")), "a plan-mode seed");
        assert!(!shows(context(handle(store.as_ref(), &repo, "subagentstart", &json!({ "session_id": "s", "agent_type": "Explore", "agent_id": "a2" })).unwrap())), "a subagent's seed");
        handle(store.as_ref(), &repo, "sessionstart", &json!({ "session_id": "s", "source": "compact" })).unwrap();
        assert!(!shows(read("s", None)), "after a compaction");
        assert!(shows(read("fresh", None)), "a fresh session is shown it");
    }

    #[test]
    fn a_read_records_a_file_read_by_its_repo_relative_path_and_never_its_content() {
        let (_dir, store, repo) = store();
        let read = |tool: &str, input: Value, extra: Value| {
            let mut payload = json!({ "tool_name": tool, "tool_input": input, "tool_response": {"type": "text", "text": "SECRET FILE BODY"}, "session_id": "s" });
            payload.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            handle(store.as_ref(), &repo, "posttooluse", &payload).unwrap();
        };
        read("Read", json!({"file_path": "/home/u/repo/src/a.rs"}), json!({ REL_PATH_FIELD: "src/a.rs" }));
        read("Bash", json!({"command": "sed -n 1,40p /home/u/repo/docs/b.md"}), json!({ REL_PATH_FIELD: "docs/b.md", "agent_id": "agent-1" }));
        read("Read", json!({"file_path": "/etc/hosts"}), json!({}));
        read("Grep", json!({"pattern": "fn handle", "path": "src"}), json!({}));
        read("Glob", json!({"pattern": "**/*.md"}), json!({}));
        let events = store.session_events(&repo, "s").unwrap();
        // Work cues (an empty one per file that reached nothing) are another test's subject.
        let got: Vec<(&str, &str, &str, Option<&str>)> = events.iter().filter(|e| e.event_kind != crate::work_recall::WORK_CUE).map(|e| (e.event_kind.as_str(), e.tool_name.as_str(), e.description.as_str(), e.agent_id.as_deref())).collect();
        assert_eq!(got, [(FILE_READ, "Read", "src/a.rs", None), (FILE_READ, "Bash", "docs/b.md", Some("agent-1")), (SEARCH, "Grep", "fn handle", None), (SEARCH, "Glob", "**/*.md", None)], "a read outside the repo is not recorded");
        assert!(events.iter().all(|e| !e.description.contains("SECRET FILE BODY")));
        assert!(store.nodes_by_kind(&repo, NodeKind::ToolOutput).unwrap().is_empty());
    }

    #[test]
    fn reads_errors_and_prompts_record_work_cues_per_context_and_compaction_resets_the_main_one() {
        use crate::work_recall::{context_events, parse_cue, CONTEXT_RESET, WORK_CUE};
        let (_dir, store, repo) = store();
        let release = gotcha(store.as_ref(), &repo, "Release tagging needs the changelog bumped first", "Tagging a release fails unless docs/release.md has the changelog entry.");
        let psql = gotcha(store.as_ref(), &repo, "psql role postgres missing on CI", "psql fails: role postgres does not exist on the CI database.");
        let read = json!({ "tool_name": "Read", "tool_input": {"file_path": "/r/docs/release.md"}, "tool_response": {"type": "text", "text": "# Release checklist: tagging and changelog\n..."}, "session_id": "s", REL_PATH_FIELD: "docs/release.md" });
        handle(store.as_ref(), &repo, "posttooluse", &read).unwrap();
        handle(store.as_ref(), &repo, "posttoolusefailure", &json!({ "tool_name": "Bash", "error": "Exit code 2\npsql: error: FATAL: role \"postgres\" does not exist", "session_id": "s", "agent_id": "agent-a" })).unwrap();
        handle(store.as_ref(), &repo, "posttoolusefailure", &json!({ "tool_name": "Bash", "error": "psql: error: role postgres does not exist", "is_interrupt": true, "session_id": "s" })).unwrap();
        let events = store.session_events(&repo, "s").unwrap();
        let main_cues: Vec<Vec<(i64, f64)>> = context_events(&events, None).iter().filter(|e| e.event_kind == WORK_CUE).map(|e| parse_cue(&e.description)).collect();
        assert_eq!(main_cues.len(), 1, "the read is a cue; the interrupted call isn't: {events:?}");
        assert_eq!(main_cues[0][0].0, release, "the read's path reaches the doc's gotcha");
        let sub_cues: Vec<&agentops_graph::SessionEvent> = context_events(&events, Some("agent-a")).into_iter().filter(|e| e.event_kind == WORK_CUE).collect();
        assert_eq!(parse_cue(&sub_cues[0].description)[0].0, psql, "the subagent's error cue is the subagent's");
        assert!(events.iter().all(|e| !e.description.contains("tagging and changelog\n")), "no content stored");

        handle(store.as_ref(), &repo, "sessionstart", &json!({ "session_id": "s", "source": "compact" })).unwrap();
        let events = store.session_events(&repo, "s").unwrap();
        assert!(events.iter().any(|e| e.event_kind == CONTEXT_RESET));
        assert!(context_events(&events, None).iter().all(|e| e.event_kind != WORK_CUE), "after compaction the main context starts over");
        assert_eq!(context_events(&events, Some("agent-a")).iter().filter(|e| e.event_kind == WORK_CUE).count(), 1, "a subagent's context doesn't");

        handle(store.as_ref(), &repo, "userpromptsubmit", &json!({ "session_id": "s", "prompt": "the release tagging changelog step", "permission_mode": "default" })).unwrap();
        let events = store.session_events(&repo, "s").unwrap();
        let prompt_cue = context_events(&events, None).into_iter().find(|e| e.event_kind == WORK_CUE).expect("the prompt is a cue");
        assert_eq!(parse_cue(&prompt_cue.description)[0].0, release);
    }

    #[test]
    fn with_the_off_switch_nothing_is_injected_and_reads_are_still_recorded() {
        let (_dir, store, repo) = store();
        gotcha(store.as_ref(), &repo, "Release tagging needs the changelog bumped first", "Tagging a release fails unless docs/release.md has the changelog entry.");
        let read = |session: &str, off: bool| {
            let mut payload = json!({ "tool_name": "Read", "tool_input": {"file_path": "/r/docs/release.md"}, "tool_response": {"type": "text", "file": {"content": "# Release tagging changelog checklist"}}, "session_id": session, REL_PATH_FIELD: "docs/release.md" });
            if off {
                payload[WORK_RECALL_FIELD] = json!(false);
            }
            handle(store.as_ref(), &repo, "posttooluse", &payload).unwrap()
        };
        assert!(read("off", true).is_none(), "nothing injected");
        let events = store.session_events(&repo, "off").unwrap();
        assert!(events.iter().any(|e| e.event_kind == FILE_READ), "the read is still recorded");
        assert!(events.iter().all(|e| e.event_kind != RECALL_INJECTED));
        let on = context(read("on", false));
        assert!(on.contains("Release tagging"), "{on}");
    }

    #[test]
    fn a_failed_work_cue_is_recorded_and_the_output_is_still_captured() {
        let (dir, store, repo) = store();
        // The cue's own event insert fails; the capture's don't.
        let conn = rusqlite::Connection::open(crate::graph_db_path(dir.path())).unwrap();
        conn.execute_batch("CREATE TRIGGER cue_fails BEFORE INSERT ON session_events WHEN NEW.event_kind = 'work_cue' BEGIN SELECT RAISE(FAIL, 'cue store down'); END;").unwrap();
        let out = handle(store.as_ref(), &repo, "posttooluse", &json!({ "tool_name": "Read", "tool_input": {"file_path": "/r/src/a.rs"}, "tool_response": {"type": "text", "text": "x".repeat(DEFAULT_CHAR_BUDGET + 1)}, "session_id": "s", REL_PATH_FIELD: "src/a.rs" })).unwrap();
        assert!(out.is_none(), "nothing injected");
        let events = store.session_events(&repo, "s").unwrap();
        let failed = events.iter().find(|e| e.event_kind == WORK_RECALL_ERROR).expect("the failure is recorded");
        assert!(failed.description.contains("cue store down"), "{}", failed.description);
        assert!(events.iter().any(|e| e.event_kind == FILE_READ));
        assert_eq!(store.nodes_by_kind(&repo, NodeKind::ToolOutput).unwrap().len(), 1, "the output is still captured");
    }

    #[test]
    fn small_tool_output_is_not_captured() {
        let (_dir, store, repo) = store();
        handle(store.as_ref(), &repo, "posttooluse", &json!({ "tool_name": "Bash", "tool_response": "short output", "session_id": "sess-1" })).unwrap();
        assert!(store.nodes_by_kind(&repo, NodeKind::ToolOutput).unwrap().is_empty(), "small output should not be captured as a node");
    }

    #[test]
    fn large_tool_output_is_captured_redacted_and_recorded() {
        let (_dir, store, repo) = store();
        let big_output = format!("{}\nAWS_SECRET_ACCESS_KEY=wJalrXUtnFEMIK7MDENGbPxRfiCYEXAMPLE", "line of shell output\n".repeat(300));
        handle(store.as_ref(), &repo, "posttooluse", &json!({ "tool_name": "Bash", "tool_response": big_output, "session_id": "sess-2" })).unwrap();

        let nodes = store.nodes_by_kind(&repo, NodeKind::ToolOutput).unwrap();
        assert_eq!(nodes.len(), 1);
        assert_eq!(nodes[0].name.as_deref(), Some("Bash"));
        let content = nodes[0].content.as_deref().unwrap();
        assert!(content.contains("[REDACTED:unquoted-env-credential-assignment]"), "{content}");
        assert!(!content.contains("wJalrXUtnFEMIK7MDENGbPxRfiCYEXAMPLE"));
        assert!(content.contains("line of shell output"), "content should be stored in full, not truncated");

        let events = store.session_events(&repo, "sess-2").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].tool_name, "Bash");
    }

    #[test]
    fn large_tool_output_containing_a_uuid_also_records_a_cache_hazard_warning() {
        let (_dir, store, repo) = store();
        let big_output = format!("{}\nsession_id: 123e4567-e89b-12d3-a456-426614174000 done", "line of shell output\n".repeat(300));
        handle(store.as_ref(), &repo, "posttooluse", &json!({ "tool_name": "Bash", "tool_response": big_output, "session_id": "sess-hazard" })).unwrap();
        let events = store.session_events(&repo, "sess-hazard").unwrap();
        assert_eq!(events.len(), 2, "both the tool_output capture and the cache_hazard_warning must be recorded: {events:?}");
        assert!(events.iter().any(|e| e.event_kind == "cache_hazard_warning" && e.description.contains("UUID")), "{events:?}");
    }

    #[test]
    fn large_tool_output_with_no_volatile_content_records_no_cache_hazard_warning() {
        let (_dir, store, repo) = store();
        handle(store.as_ref(), &repo, "posttooluse", &json!({ "tool_name": "Bash", "tool_response": "line of shell output\n".repeat(300), "session_id": "sess-no-hazard" })).unwrap();
        let events = store.session_events(&repo, "sess-no-hazard").unwrap();
        assert!(!events.iter().any(|e| e.event_kind == "cache_hazard_warning"), "{events:?}");
    }

    #[test]
    fn a_real_claude_code_shaped_response_is_captured_as_plain_text_not_json_wrapped() {
        let (_dir, store, repo) = store();
        let big_text = "line of shell output\n".repeat(300);
        handle(store.as_ref(), &repo, "posttooluse", &json!({ "tool_name": "Bash", "tool_response": {"type": "text", "text": big_text}, "session_id": "sess-3" })).unwrap();
        let nodes = store.nodes_by_kind(&repo, NodeKind::ToolOutput).unwrap();
        assert_eq!(nodes.len(), 1);
        let content = nodes[0].content.as_deref().unwrap();
        assert!(!content.contains(r#""type":"text""#), "must not capture the JSON wrapper: {content}");
        assert!(content.starts_with("line of shell output"));
    }

    #[test]
    fn editing_a_file_records_a_file_modified_event_regardless_of_output_size() {
        let (_dir, store, repo) = store();
        handle(store.as_ref(), &repo, "posttooluse", &json!({ "tool_name": "Edit", "tool_input": {"file_path": "src/main.rs"}, "tool_response": "ok", "session_id": "sess-4" })).unwrap();
        let events = store.session_events(&repo, "sess-4").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_kind, "file_modified");
        assert_eq!(events[0].description, "src/main.rs");
    }

    #[test]
    fn a_git_commit_is_recorded_as_a_git_op_but_git_status_is_not() {
        let (_dir, store, repo) = store();
        handle(store.as_ref(), &repo, "posttooluse", &json!({ "tool_name": "Bash", "tool_input": {"command": "git commit -m 'wip'"}, "tool_response": "ok", "session_id": "sess-5" })).unwrap();
        handle(store.as_ref(), &repo, "posttooluse", &json!({ "tool_name": "Bash", "tool_input": {"command": "git status"}, "tool_response": "ok", "session_id": "sess-5" })).unwrap();
        let events = store.session_events(&repo, "sess-5").unwrap();
        assert_eq!(events.len(), 1, "only the commit should be recorded, not plain status: {events:?}");
        assert_eq!(events[0].event_kind, "git_op");
    }

    #[test]
    fn post_tool_use_failure_records_an_error_event() {
        let (_dir, store, repo) = store();
        handle(store.as_ref(), &repo, "posttoolusefailure", &json!({ "tool_name": "Bash", "error": "command not found", "session_id": "sess-6" })).unwrap();
        let events = store.session_events(&repo, "sess-6").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_kind, "error");
    }

    /// H8c: the verify gate turns a stop back once when the turn edited a
    /// file in the repo and no check ran after the last such edit.
    #[test]
    fn the_verify_gate_turns_a_stop_back_once_after_an_unchecked_edit() {
        let (_dir, store, repo) = store();
        let s = store.as_ref();
        let prompt = |sid: &str| handle(s, &repo, "userpromptsubmit", &json!({ "prompt": "fix the login bug in the session handler", "session_id": sid })).unwrap();
        let edit = |sid: &str, path: &str| handle(s, &repo, "posttooluse", &json!({ "tool_name": "Edit", "tool_input": { "file_path": path }, "session_id": sid })).unwrap();
        let bash = |sid: &str, command: &str| handle(s, &repo, "posttooluse", &json!({ "tool_name": "Bash", "tool_input": { "command": command }, "tool_response": "ok", "session_id": sid })).unwrap();
        let stop = |sid: &str, extra: Value| {
            let mut payload = json!({ "session_id": sid, REPO_ROOT_FIELD: "/work/app", REPO_ROOT_CANONICAL_FIELD: "/private/work/app" });
            payload.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            handle(s, &repo, "stop", &payload).unwrap()
        };

        prompt("s1");
        edit("s1", "/work/app/src/login.rs");
        let out = stop("s1", json!({})).expect("an unchecked edit is turned back");
        assert_eq!(out["decision"], "block");
        assert!(out["reason"].as_str().unwrap().contains("no check command is recorded yet"), "no command known yet: {out}");
        assert_eq!(stop("s1", json!({})), None, "never twice in a turn");
        assert_eq!(stop("s1", json!({ "stop_hook_active": true })), None);

        // Edit then check: nothing. The check is recorded and remembered.
        prompt("s2");
        edit("s2", "/work/app/src/login.rs");
        bash("s2", "cargo test -p app");
        assert_eq!(stop("s2", json!({})), None);
        assert!(is_relevant("posttooluse", &json!({ "tool_name": "Bash", "tool_input": { "command": "cargo test" }, "tool_response": "ok" })), "the client forwards a short check");

        // A check, then another edit: the last edit is unchecked; the repo's
        // last check is the command named.
        prompt("s3");
        bash("s3", "cargo test -p app");
        edit("s3", "/private/work/app/src/db.rs");
        let out = stop("s3", json!({})).unwrap();
        assert!(out["reason"].as_str().unwrap().contains("`cargo test -p app`, the last check run in this repo"), "{out}");

        // A failed check still counts.
        prompt("s4");
        edit("s4", "/work/app/src/login.rs");
        handle(s, &repo, "posttoolusefailure", &json!({ "tool_name": "Bash", "tool_input": { "command": "cargo test" }, "error": "1 test failed", "session_id": "s4" })).unwrap();
        assert_eq!(stop("s4", json!({})), None);

        // Nothing in the repo edited (a plan file, a scratch file), no edit
        // at all, or no root from the client: silent.
        prompt("s5");
        edit("s5", "/Users/me/.claude/plans/plan.md");
        assert_eq!(stop("s5", json!({})), None);
        prompt("s6");
        assert_eq!(stop("s6", json!({})), None);
        prompt("s7");
        edit("s7", "/work/app/src/login.rs");
        assert_eq!(handle(s, &repo, "stop", &json!({ "session_id": "s7" })).unwrap(), None);
        // A Bash-only edit isn't seen: the documented gap.
        prompt("s8");
        bash("s8", "sed -i '' s/a/b/ /work/app/src/login.rs");
        assert_eq!(stop("s8", json!({})), None);

        // A memory tagged verify-command wins over the last check, and Codex's
        // neutral event name reaches the same gate.
        agentops_graph::upsert_node(s, agentops_graph::NewNode { kind: agentops_graph::NodeKind::Decision, repo: repo.clone(), path: Some("vault:checks.md".into()), name: Some("How to run the checks".into()), container: None, start_line: None, end_line: None, content: Some("Run `agentops-test-remote --rust` on the server.\n<!-- agentops:tags verify-command -->".into()) }).unwrap();
        prompt("s9");
        edit("s9", "/work/app/src/login.rs");
        let out = handle(s, &repo, "turn.stop", &json!({ "session_id": "s9", REPO_ROOT_FIELD: "/work/app", "turn_id": "t1" })).unwrap().unwrap();
        assert!(out["reason"].as_str().unwrap().contains("`agentops-test-remote --rust`, this repo's check command (from a memory tagged"), "{out}");
    }

    /// Solo review of a216295: a nudged stop the user interrupts fires no
    /// Stop and writes no `turn_end`; a later turn with no prompt row still
    /// gets its own nudge. A host that never sends `stop_hook_active` isn't
    /// nudged twice for the same edits.
    #[test]
    fn an_interrupted_nudge_doesnt_silence_the_next_turn_and_a_flagless_host_isnt_nudged_twice() {
        let (_dir, store, repo) = store();
        let s = store.as_ref();
        let edit = |path: &str| handle(s, &repo, "posttooluse", &json!({ "tool_name": "Edit", "tool_input": { "file_path": path }, "session_id": "s" })).unwrap();
        let stop = || handle(s, &repo, "stop", &json!({ "session_id": "s", REPO_ROOT_FIELD: "/work/app" })).unwrap();
        handle(s, &repo, "userpromptsubmit", &json!({ "prompt": "fix the login bug in the session handler", "session_id": "s" })).unwrap();
        edit("/work/app/src/a.rs");
        assert!(stop().is_some(), "nudged");
        assert_eq!(stop(), None, "no flag, no new edit: not nudged again");
        edit("/work/app/src/a.rs");
        assert!(stop().is_some(), "the continuation edited again without checking");
        // The user interrupts: no Stop fires, so no turn_end. A task
        // notification opens the next turn, with no prompt row.
        edit("/work/app/src/b.rs");
        assert!(stop().is_some(), "the new turn's edit gets its own nudge");
    }

    /// Wrap review (2026-12-10): a turn that starts with no prompt row (a
    /// task notification is filtered on the client) mustn't inherit the
    /// previous turn's nudge; an interrupted check isn't a check; a tagged
    /// memory's heading isn't its command.
    #[test]
    fn a_turn_without_a_prompt_row_gets_its_own_nudge_and_an_interrupted_check_doesnt_count() {
        let (_dir, store, repo) = store();
        let s = store.as_ref();
        let edit = |path: &str| handle(s, &repo, "posttooluse", &json!({ "tool_name": "Edit", "tool_input": { "file_path": path }, "session_id": "s" })).unwrap();
        let stop = |active: bool| handle(s, &repo, "stop", &json!({ "session_id": "s", REPO_ROOT_FIELD: "/work/app", "stop_hook_active": active })).unwrap();
        handle(s, &repo, "userpromptsubmit", &json!({ "prompt": "fix the login bug in the session handler", "session_id": "s" })).unwrap();
        edit("/work/app/src/a.rs");
        assert!(stop(false).is_some(), "turn 1 is nudged");
        assert_eq!(stop(true), None, "its continuation stops");
        // Turn 2 began with a task notification: no prompt row reached the server.
        edit("/work/app/src/b.rs");
        assert!(stop(false).is_some(), "turn 2's unchecked edit gets its own nudge");
        assert_eq!(stop(true), None);

        // Turn 3: an interrupted check doesn't clear the gate.
        edit("/work/app/src/c.rs");
        handle(s, &repo, "posttoolusefailure", &json!({ "tool_name": "Bash", "tool_input": { "command": "cargo test" }, "error": "interrupted", "is_interrupt": true, "session_id": "s" })).unwrap();
        let out = stop(false).expect("an interrupted check didn't run");
        assert!(!out["reason"].as_str().unwrap().contains("`cargo test`"), "nor is it the command suggested: {out}");
        stop(true);

        // A tagged memory without a code span: its heading is skipped.
        agentops_graph::upsert_node(s, agentops_graph::NewNode { kind: agentops_graph::NodeKind::Note, repo: repo.clone(), path: Some("vault:c.md".into()), name: Some("Checks".into()), container: None, start_line: None, end_line: None, content: Some("# Checks\nmake ci\n<!-- agentops:tags verify-command -->".into()) }).unwrap();
        edit("/work/app/src/d.rs");
        let out = stop(false).unwrap();
        assert!(out["reason"].as_str().unwrap().contains("Run `make ci`, this repo's check command"), "{out}");
    }

    #[test]
    fn user_prompt_submit_records_user_intent() {
        let (_dir, store, repo) = store();
        handle(store.as_ref(), &repo, "userpromptsubmit", &json!({ "prompt": "fix the login bug", "session_id": "sess-7" })).unwrap();
        let events = store.session_events(&repo, "sess-7").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_kind, "user_intent");
        assert_eq!(events[0].description, "fix the login bug");
    }

    #[test]
    fn user_prompt_submit_ignores_an_empty_prompt() {
        let (_dir, store, repo) = store();
        handle(store.as_ref(), &repo, "userpromptsubmit", &json!({ "prompt": "   ", "session_id": "sess-8" })).unwrap();
        assert!(store.session_events(&repo, "sess-8").unwrap().is_empty());
    }

    #[test]
    fn pre_tool_use_warns_on_a_bash_command_with_a_credential_but_never_blocks() {
        let (_dir, store, repo) = store();
        let out = handle(store.as_ref(), &repo, "pretooluse", &json!({ "tool_name": "Bash", "tool_input": {"command": r#"export API_KEY="sk_live_abcdef1234567890ABCDEF""#}, "session_id": "sess-9" })).unwrap().unwrap();
        assert!(out["hookSpecificOutput"].get("permissionDecision").is_none(), "{out}");
        let events = store.session_events(&repo, "sess-9").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_kind, "secret_exposure_warning");
    }

    /// The redactor's newer rules feed the same warning (gotcha 862669).
    #[test]
    fn pre_tool_use_warns_on_an_anthropic_key_in_a_command() {
        let (_dir, store, repo) = store();
        let command = format!("curl -H 'x-api-key: sk-ant-api03-{}' https://api.anthropic.com", "a".repeat(40));
        let out = handle(store.as_ref(), &repo, "pretooluse", &json!({ "tool_name": "Bash", "tool_input": {"command": command}, "session_id": "sess-10" })).unwrap().unwrap();
        assert!(out["hookSpecificOutput"].get("permissionDecision").is_none(), "{out}");
        assert_eq!(store.session_events(&repo, "sess-10").unwrap()[0].event_kind, "secret_exposure_warning");
    }

    fn pre(store: &dyn GraphStore, repo: &str, command: &str, session: &str) -> Option<Value> {
        pre_tool_use(store, repo, &json!({ "tool_name": "Bash", "tool_input": {"command": command}, "session_id": session }), true).unwrap()
    }

    #[test]
    fn command_cues_are_off_unless_switched_on() {
        let (_dir, store, repo) = store();
        gotcha(store.as_ref(), &repo, "Never run a local server: serve-api runs on the remote server", "The live app is the server; a local serve or localhost run is the wrong one.");
        let payload = json!({ "tool_name": "Bash", "tool_input": {"command": "agentops serve-api --addr 127.0.0.1:8979"}, "session_id": "off" });
        assert!(pre_tool_use(store.as_ref(), &repo, &payload, false).unwrap().is_none(), "off: nothing injected");
        assert!(pre_tool_use(store.as_ref(), &repo, &payload, true).unwrap().is_some(), "on: the cue speaks");
    }

    #[test]
    fn a_command_that_starts_a_local_server_recalls_the_rule_before_it_runs_once_per_kind() {
        let (_dir, store, repo) = store();
        let rule = gotcha(store.as_ref(), &repo, "Never run a local server: serve-api runs on the remote server", "The live app is the server on thedamnserver; a local serve or localhost run is the wrong one.");
        gotcha(store.as_ref(), "personal--u1", "The user likes a local server for serve-api runs", "local server serve run localhost");
        let out = pre(store.as_ref(), &repo, "agentops serve-api --addr 127.0.0.1:8979", "c1").expect("a cue");
        assert!(out["hookSpecificOutput"].get("permissionDecision").is_none(), "never blocks: {out}");
        let context = out["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert!(context.contains(&format!("(id {rule})")), "{context}");
        assert!(!context.contains("The user likes"), "personal memories never ride on a command cue: {context}");
        assert!(out.get("systemMessage").is_none(), "no warning, no message");
        assert!(store.recall_shown_rows(&repo, Some("c1"), None).unwrap().iter().any(|r| r.node_id == rule && r.source == "command_cue"));

        assert!(pre(store.as_ref(), &repo, "curl -s http://127.0.0.1:8979/health", "c1").is_none(), "the same kind of action speaks once per context");
        assert!(pre(store.as_ref(), &repo, "cargo test", "c1").is_none(), "not an action cue");

        // A credential in the same command: the warning and the cue together.
        let both = pre(store.as_ref(), &repo, r#"API_KEY="sk_live_abcdef1234567890ABCDEF" agentops serve-api --addr 127.0.0.1:8979"#, "c2").unwrap();
        let context = both["hookSpecificOutput"]["additionalContext"].as_str().unwrap();
        assert!(context.contains("credential") && context.contains(&format!("(id {rule})")), "{context}");
        assert!(both["systemMessage"].as_str().unwrap().contains("agentops:"), "{both}");
    }

    #[test]
    fn pre_tool_use_warns_on_reading_a_dotenv_file() {
        let (_dir, store, repo) = store();
        handle(store.as_ref(), &repo, "pretooluse", &json!({ "tool_name": "Read", "tool_input": {"file_path": ".env"}, "session_id": "sess-10" })).unwrap();
        let events = store.session_events(&repo, "sess-10").unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].event_kind, "secret_exposure_warning");
    }

    #[test]
    fn pre_tool_use_is_silent_for_an_ordinary_read() {
        let (_dir, store, repo) = store();
        assert!(handle(store.as_ref(), &repo, "pretooluse", &json!({ "tool_name": "Read", "tool_input": {"file_path": "src/main.rs"}, "session_id": "sess-11" })).unwrap().is_none());
        assert!(store.session_events(&repo, "sess-11").unwrap().is_empty());
    }

    #[test]
    fn session_start_is_a_noop_on_an_unscanned_repo_and_primes_a_scanned_one() {
        let (_dir, store, repo) = store();
        // Must not error even though nothing has been scanned/recorded yet.
        handle(store.as_ref(), &repo, "sessionstart", &json!({ "source": "startup", "session_id": "sess-12" })).unwrap();

        store.add_node(NewNode { kind: NodeKind::Gotcha, repo: repo.clone(), path: None, name: Some("Watch out".into()), container: None, start_line: None, end_line: None, content: Some("A real gotcha.".into()) }).unwrap();
        store.record_scan(&repo, &[]).unwrap();
        let out = handle(store.as_ref(), &repo, "sessionstart", &json!({ "source": "startup", "session_id": "sess-13" })).unwrap().expect("a scanned repo primes a fresh session");
        assert_eq!(out["hookSpecificOutput"]["hookEventName"], "SessionStart");
    }

    fn gotcha(store: &dyn GraphStore, repo: &str, name: &str, content: &str) -> i64 {
        agentops_graph::upsert_node(store, NewNode { kind: NodeKind::Gotcha, repo: repo.into(), path: Some(format!("vault:{name}")), name: Some(name.into()), container: None, start_line: None, end_line: None, content: Some(content.into()) }).unwrap()
    }

    fn context(out: Option<Value>) -> String {
        out.map(|o| o["hookSpecificOutput"]["additionalContext"].as_str().unwrap_or_default().to_string()).unwrap_or_default()
    }

    fn prompt(store: &dyn GraphStore, repo: &str, text: &str, mode: &str) -> String {
        context(handle(store, repo, "userpromptsubmit", &json!({ "prompt": text, "session_id": "s", "permission_mode": mode })).unwrap())
    }

    fn follows(store: &dyn GraphStore, repo: &str) -> Vec<(String, Option<String>)> {
        store.session_events(repo, "s").unwrap().into_iter().filter(|e| e.event_kind == MEMORY_FOLLOWED).map(|e| (e.description, e.agent_id)).collect()
    }

    fn lookup(store: &dyn GraphStore, repo: &str, tool: &str, input: Value, agent: Option<&str>) {
        let mut payload = json!({ "session_id": "s", "tool_name": format!("mcp__agentops__{tool}"), "tool_input": input, "tool_response": "ok" });
        if let Some(agent) = agent {
            payload["agent_id"] = json!(agent);
        }
        handle(store, repo, "posttooluse", &payload).unwrap();
    }

    #[test]
    fn a_lookup_of_a_shown_memory_records_a_follow_with_how_it_was_shown() {
        let (_dir, store, repo) = store();
        let seeded = gotcha(store.as_ref(), &repo, "Hooks ignore the remote server", "hook capture opens the local store");
        let pin = gotcha(store.as_ref(), &repo, "Always check the remote marker", "a standing rule");
        store.set_curation(&repo, pin, agentops_graph::NodeProminence::Pinned, None).unwrap();
        let never = gotcha(store.as_ref(), &repo, "Unrelated", "nothing in common");
        assert!(prompt(store.as_ref(), &repo, "make the hooks follow the remote server", "default").contains(&format!("(id {seeded})")));

        lookup(store.as_ref(), &repo, "fetch_content", json!({ "path": "r", "id": seeded }), None);
        lookup(store.as_ref(), &repo, "get_symbol", json!({ "path": "r", "name": "Hooks ignore the remote server" }), None);
        lookup(store.as_ref(), &repo, "fetch_content", json!({ "path": "r", "id": pin }), None);
        lookup(store.as_ref(), &repo, "fetch_content", json!({ "path": "r", "id": never }), None);
        lookup(store.as_ref(), &repo, "related_context", json!({ "path": "r", "symbol_id": never }), None);
        assert_eq!(
            follows(store.as_ref(), &repo),
            vec![(format!("id {seeded} source prompt_seed context main#0"), None), (format!("id {seeded} source prompt_seed context main#0"), None), (format!("id {pin} source pin context main#0"), None)],
            "never-shown ids record nothing"
        );

        // A subagent's seed is its own context's: the follow is attributed to it.
        context(handle(store.as_ref(), &repo, "subagentstart", &json!({ "session_id": "s", "agent_type": "Explore", "agent_id": "a1" })).unwrap());
        lookup(store.as_ref(), &repo, "fetch_content", json!({ "path": "r", "id": seeded }), Some("a1"));
        lookup(store.as_ref(), &repo, "fetch_content", json!({ "path": "r", "id": seeded }), Some("a2"));
        let all = follows(store.as_ref(), &repo);
        assert_eq!(&all[3..], &[(format!("id {seeded} source subagent_seed context a1"), Some("a1".to_string()))], "a2 was never shown it");
    }

    #[test]
    fn a_cli_behind_the_server_is_warned_at_session_start_only() {
        let warn = |event: &str, payload: Value, output: Option<Value>| with_protocol_warning(event, &payload, output);
        let old = warn("sessionstart", json!({ "session_id": "s" }), None).expect("a CLI sending no protocol is protocol 0");
        assert!(old["systemMessage"].as_str().unwrap().contains("reinstall"), "{old}");
        assert_eq!(old["hookSpecificOutput"]["hookEventName"], "SessionStart");
        let guide = hook_output("SessionStart", Some("## Pinned"), None);
        let kept = warn("sessionstart", json!({}), Some(guide.clone())).unwrap();
        assert_eq!(kept["hookSpecificOutput"]["additionalContext"], "## Pinned", "the guide is kept");
        assert!(kept["systemMessage"].is_string());
        assert_eq!(warn("sessionstart", json!({ CLI_PROTOCOL_FIELD: crate::CLI_PROTOCOL }), Some(guide.clone())), Some(guide.clone()), "up to date: unchanged");
        assert_eq!(warn("userpromptsubmit", json!({}), None), None, "only session start warns");
        assert!(warn("sessionstart", json!({ CLI_PROTOCOL_FIELD: 2 }), None).is_some(), "protocol 2 (before the agent field) is behind");
    }

    #[test]
    fn a_host_neutral_event_name_does_what_its_claude_code_name_does() {
        for (neutral, internal) in NEUTRAL_EVENTS {
            assert_eq!(canonical_event(neutral), Some(*internal));
            assert_eq!(canonical_event(internal), Some(*internal), "Claude Code's name is still accepted");
        }
        assert_eq!(canonical_event("subagentstart"), Some("subagentstart"));
        assert_eq!(canonical_event("prompt.open"), None);

        let (_dir, store, repo) = store();
        let prompt = |event: &str, session: &str| handle(store.as_ref(), &repo, event, &json!({ "prompt": "fix the login bug", "session_id": session })).unwrap();
        assert_eq!(prompt("prompt.submit", "s1"), prompt("userpromptsubmit", "s2"));
        assert_eq!(store.session_events(&repo, "s1").unwrap().iter().filter(|e| e.event_kind == "user_intent").count(), 1, "recorded like a userpromptsubmit");
        assert!(is_relevant("prompt.submit", &json!({ "prompt": "fix it" })) && !is_relevant("prompt.submit", &json!({ "prompt": " " })));
        assert!(with_protocol_warning("session.open", &json!({}), None).is_some(), "session.open warns an old CLI like sessionstart");
        assert!(handle(store.as_ref(), &repo, "prompt.open", &json!({})).is_err(), "an unknown name is still refused");
    }

    #[test]
    fn a_handed_off_session_is_denied_tools_records_nothing_and_cancel_lifts_it() {
        let store = agentops_graph::SqliteGraphStore::open_in_memory().unwrap();
        handle(&store, "r", "userpromptsubmit", &json!({ "session_id": "s1", "prompt": "migrate the ledger" })).unwrap();
        let receipt = crate::handoff::hand_off(&store, "r", "s1", CLAUDE_CODE_AGENT, CODEX_AGENT, None, None).unwrap().receipt;
        let before = store.session_events("r", "s1").unwrap().len();

        let denied = handle(&store, "r", "pretooluse", &json!({ "session_id": "s1", "tool_name": "Edit", "tool_input": { "file_path": "src/a.rs" } })).unwrap().unwrap();
        assert_eq!(denied["hookSpecificOutput"]["permissionDecision"], json!("deny"));
        assert!(denied["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().contains("--cancel"), "{denied}");
        assert!(handle(&store, "r", "pretooluse", &json!({ "session_id": "s1", "tool_name": "Bash", "tool_input": { "command": " agentops handoff --cancel " } })).unwrap().is_none(), "cancel still runs");
        for (tool, command) in [
            ("Bash", "grep \"agentops handoff\" x && sed -i 's/a/b/' src/a.rs"),
            ("Bash", "agentops handoff --cancel =(touch x)"),
            ("Bash", "agentops handoff --cancel; rm x"),
            ("Bash", ""),
            ("Bash", "# agentops handoff --cancel"),
            ("Bash", "FOO=1 agentops handoff --cancel"),
            ("Bash", "/usr/local/bin/agentops handoff --cancel"),
            ("Bash", "agentops handoff --to codex"),
            ("Task", "agentops handoff --cancel"),
        ] {
            let out = handle(&store, "r", "pretooluse", &json!({ "session_id": "s1", "tool_name": tool, "tool_input": { "command": command } })).unwrap();
            assert_eq!(out.map(|o| o["hookSpecificOutput"]["permissionDecision"].clone()), Some(json!("deny")), "{tool} {command:?} must be denied");
        }
        let no_command = handle(&store, "r", "pretooluse", &json!({ "session_id": "s1", "tool_name": "Bash", "tool_input": {} })).unwrap();
        assert_eq!(no_command.map(|o| o["hookSpecificOutput"]["permissionDecision"].clone()), Some(json!("deny")), "a Bash call with no command is denied");
        assert!(handle(&store, "r", "posttooluse", &json!({ "session_id": "s1", "tool_name": "Edit", "tool_input": { "file_path": "src/a.rs" }, "tool_response": {} })).unwrap().is_none());
        let told = handle(&store, "r", "userpromptsubmit", &json!({ "session_id": "s1", "prompt": "keep going" })).unwrap().unwrap();
        assert!(told["hookSpecificOutput"]["additionalContext"].as_str().unwrap().contains("handed its task to codex (receipt") && told.to_string().contains("Every tool call of this session is denied in the checkout that handed it off"), "{told}");
        assert_eq!(store.session_events("r", "s1").unwrap().len(), before, "nothing recorded after the handoff");
        assert!(handle(&store, "r", "pretooluse", &json!({ "session_id": "s2", "tool_name": "Edit", "tool_input": { "file_path": "src/a.rs" } })).unwrap().is_none(), "another session writes freely");

        crate::handoff::cancel(&store, "r", receipt.receipt_id).unwrap();
        assert!(handle(&store, "r", "pretooluse", &json!({ "session_id": "s1", "tool_name": "Edit", "tool_input": { "file_path": "src/a.rs" } })).unwrap().is_none(), "cancelled: it writes again");
    }

    #[test]
    fn capabilities_name_what_is_switched_on() {
        assert_eq!(capabilities_with(true), vec!["command_cues", "handoff"]);
        assert_eq!(capabilities_with(false), vec!["handoff"]);
    }

    const ME: &str = "personal--u1";

    fn personal_prompt(store: &dyn GraphStore, repo: &str, text: &str, mode: &str) -> String {
        context(handle_with_personal(store, repo, Some(ME), "userpromptsubmit", &json!({ "prompt": text, "session_id": "s", "permission_mode": mode }), None).unwrap())
    }

    #[test]
    fn a_file_read_offers_a_matching_snippet_from_personal_memories_and_nothing_else() {
        let (_dir, store, repo) = store();
        let id = crate::work_recall::tests::snippet_note(store.as_ref(), ME);
        crate::work_recall::tests::job_symbol(store.as_ref(), &repo);
        let read = |file: &str, personal: Option<&str>| {
            context(handle_with_personal(store.as_ref(), &repo, personal, "posttooluse", &json!({ "session_id": "s", "tool_name": "Read", "tool_input": { "file_path": format!("/r/{file}") }, "tool_response": "short", REL_PATH_FIELD: file }), None).unwrap())
        };
        assert_eq!(read("src/jobs.rs", None), "", "no personal memories (local mode): nothing");
        let shown = read("src/jobs.rs", Some(ME));
        assert!(shown.starts_with(crate::work_recall::WORK_RECALL_HEADER) && shown.contains(&format!("- [personal snippet] sql-claim: Claim one queued row for exactly one worker (fetch_content path \"personal\" id {id})")), "{shown}");
        assert!(shown.chars().count() <= crate::budget::WORK_RECALL_BUDGET);
        assert_eq!(read("src/jobs.rs", Some(ME)), "", "a re-read shows it no more");
        assert_eq!(read("src/ui.rs", Some(ME)), "", "an unrelated file never shows it");
    }

    #[test]
    fn a_prompt_seed_adds_personal_memories_after_the_repos_own_once_per_context() {
        let (_dir, store, repo) = store();
        let ours = gotcha(store.as_ref(), &repo, "Deploys go through the release gate", "the release gate runs every suite");
        let mine = gotcha(store.as_ref(), ME, "The user wants the release gate explained briefly", "short answers about the release gate");
        let mine_pin = gotcha(store.as_ref(), ME, "Never deploy on Fridays", "a personal rule");
        store.set_curation(ME, mine_pin, agentops_graph::NodeProminence::Pinned, None).unwrap();

        let first = personal_prompt(store.as_ref(), &repo, "how does the release gate work", "default");
        assert!(first.contains(&format!("(personal, id {mine_pin})")), "personal pins join the pin block: {first}");
        let (repo_at, personal_at) = (first.find(&format!("(id {ours})")).unwrap(), first.find(&format!("- [personal] [gotcha] The user wants the release gate explained briefly (id {mine})")).unwrap());
        assert!(repo_at < personal_at, "the repo's seed comes first, so a cap trims personal lines first: {first}");
        assert!(first.contains("path: \"personal\""), "{first}");
        let claims = store.recall_shown_rows(ME, Some("s"), None).unwrap();
        assert_eq!(claims.iter().map(|r| (r.node_id, r.source.as_str(), r.context.as_str())).collect::<Vec<_>>(), vec![(mine, "prompt_seed", "main#0")], "claimed in the personal repo");
        assert!(store.recall_shown_rows(&repo, Some("s"), None).unwrap().iter().all(|r| r.node_id != mine), "never in the work repo's claims");

        let again = personal_prompt(store.as_ref(), &repo, "and the release gate again", "default");
        assert!(!again.contains("[personal]"), "shown once per context: {again}");

        // A follow names `path: "personal"` and is recorded in the personal repo.
        handle_with_personal(store.as_ref(), &repo, Some(ME), "posttooluse", &json!({ "session_id": "s", "tool_name": "mcp__agentops__fetch_content", "tool_input": { "path": "personal", "id": mine }, "tool_response": "ok" }), None).unwrap();
        let followed: Vec<_> = store.session_events(ME, "s").unwrap().into_iter().filter(|e| e.event_kind == MEMORY_FOLLOWED).map(|e| e.description).collect();
        assert_eq!(followed, vec![format!("id {mine} source prompt_seed context main#0")]);
        assert!(store.session_events(&repo, "s").unwrap().iter().all(|e| e.event_kind != MEMORY_FOLLOWED));
    }

    #[test]
    fn a_personal_memory_reached_only_through_similarity_is_never_seeded() {
        let (_dir, store, repo) = store();
        let worded = gotcha(store.as_ref(), ME, "The user wants release notes kept terse", "terse release notes");
        let neighbour = gotcha(store.as_ref(), ME, "Catppuccin theme everywhere", "editor colours");
        for (a, b) in [(worded, neighbour), (neighbour, worded)] {
            store.add_edge(ME, a, b, agentops_graph::EdgeRelation::SimilarTo).unwrap();
        }
        let out = personal_prompt(store.as_ref(), &repo, "write the release notes", "default");
        assert!(out.contains(&format!("(id {worded})")), "{out}");
        assert!(!out.contains(&format!("(id {neighbour})")), "a similarity hop is not a keyword match: {out}");
    }

    #[test]
    fn without_a_personal_connection_the_hooks_are_unchanged() {
        let (_dir, store, repo) = store();
        gotcha(store.as_ref(), &repo, "Deploys go through the release gate", "the release gate runs every suite");
        gotcha(store.as_ref(), ME, "The user wants the release gate explained briefly", "short answers about the release gate");
        let payload = json!({ "prompt": "how does the release gate work", "session_id": "plain", "permission_mode": "default" });
        let plain = handle_with(store.as_ref(), &repo, "userpromptsubmit", &payload, None).unwrap();
        assert!(!context(plain).contains("[personal]"));
    }

    #[test]
    fn a_seeded_subagent_gets_personal_memories_and_work_cues_never_do() {
        let (_dir, store, repo) = store();
        gotcha(store.as_ref(), &repo, "Deploys go through the release gate", "the release gate runs every suite");
        let mine = gotcha(store.as_ref(), ME, "docs/release.md is where the user keeps their release notes", "the release checklist file");
        personal_prompt(store.as_ref(), &repo, "plan the release checklist", "plan");
        let sub = context(handle_with_personal(store.as_ref(), &repo, Some(ME), "subagentstart", &json!({ "session_id": "s", "agent_type": "Explore", "agent_id": "a1" }), None).unwrap());
        assert!(sub.contains(&format!("- [personal] [gotcha] docs/release.md is where the user keeps their release notes (id {mine})")), "{sub}");
        assert!(store.recall_shown_rows(ME, Some("s"), None).unwrap().iter().any(|r| r.node_id == mine && r.context == "a1" && r.source == "subagent_seed"));

        // A read of that very file and an error naming it: repo cues only.
        let read = handle_with_personal(store.as_ref(), &repo, Some(ME), "posttooluse", &json!({ "tool_name": "Read", "tool_input": {"file_path": "/r/docs/release.md"}, "tool_response": {"type": "text", "text": "# Release notes"}, "session_id": "cue", REL_PATH_FIELD: "docs/release.md" }), None).unwrap();
        let failed = handle_with_personal(store.as_ref(), &repo, Some(ME), "posttoolusefailure", &json!({ "tool_name": "Bash", "error": "docs/release.md: release notes missing", "session_id": "cue" }), None).unwrap();
        for out in [read, failed] {
            assert!(!context(out).contains(&format!("(id {mine})")), "a work cue never recalls a personal memory");
        }
    }

    #[test]
    fn a_pin_past_its_class_date_is_not_shown_so_looking_it_up_is_no_follow() {
        let (_dir, store, repo) = store();
        let pin = gotcha(store.as_ref(), &repo, "A superseded rule", "replaced by a merged memory");
        store.set_curation(&repo, pin, agentops_graph::NodeProminence::Pinned, None).unwrap();
        store.set_memory_class(&repo, pin, agentops_graph::MemoryClass::Temporal, Some("2000-01-01")).unwrap();
        lookup(store.as_ref(), &repo, "fetch_content", json!({ "path": "r", "id": pin }), None);
        assert!(follows(store.as_ref(), &repo).is_empty());
    }

    #[test]
    fn the_first_plan_mode_prompt_gets_the_flow_and_a_seed_within_budget_and_later_ones_only_a_reminder() {
        let (_dir, store, repo) = store();
        let id = gotcha(store.as_ref(), &repo, "Hooks ignore the remote server", "hook capture opens the local store");
        let first = prompt(store.as_ref(), &repo, "make the hooks follow the remote server", "plan");
        assert!(first.contains("AgentOps task-start flow") && first.contains("at most 3"), "{first}");
        assert!(first.contains(&format!("(id {id})")), "the seed points at the matching gotcha: {first}");
        assert!(first.chars().count() <= crate::budget::PLAN_FLOW_BUDGET);

        let second = prompt(store.as_ref(), &repo, "yes, the server one", "plan");
        assert_eq!(second, PLAN_FLOW_REMINDER, "a later prompt in the same episode never restarts the flow");

        // Leaving plan mode and coming back starts a new episode.
        prompt(store.as_ref(), &repo, "ok go", "default");
        assert!(prompt(store.as_ref(), &repo, "plan the hooks server work again", "plan").contains("AgentOps task-start flow"));
    }

    #[test]
    fn a_default_mode_prompt_gets_only_pointers_it_hasnt_seen_this_session() {
        let (_dir, store, repo) = store();
        let hooks_id = gotcha(store.as_ref(), &repo, "Hooks ignore the remote server", "hook capture opens the local store");
        let tags_id = gotcha(store.as_ref(), &repo, "Tags dropped at ingest", "ingest keeps only the body");

        let first = prompt(store.as_ref(), &repo, "why do hooks ignore the server", "default");
        assert!(first.contains(&format!("(id {hooks_id})")) && !first.contains("task-start flow"), "{first}");
        assert!(prompt(store.as_ref(), &repo, "why do hooks ignore the server", "default").is_empty(), "the same topic again adds nothing new");
        let other = prompt(store.as_ref(), &repo, "now the ingest tags problem", "default");
        assert!(other.contains(&format!("(id {tags_id})")) && !other.contains(&format!("(id {hooks_id})")), "{other}");
    }

    #[test]
    fn pinned_notes_still_come_first_in_every_mode() {
        let (_dir, store, repo) = store();
        let pin = gotcha(store.as_ref(), &repo, "Always run tests on the server", "rule");
        store.set_curation(&repo, pin, agentops_graph::NodeProminence::Pinned, None).unwrap();
        for mode in ["default", "plan"] {
            assert!(prompt(store.as_ref(), &repo, "anything at all", mode).starts_with("## Pinned"), "{mode}");
        }
    }

    #[test]
    fn the_flow_tells_the_agent_which_path_to_pass_to_agentops_tools() {
        let (_dir, store, repo) = store();
        let with_hint = context(handle(store.as_ref(), &repo, "userpromptsubmit", &json!({ "prompt": "plan it", "session_id": "a", "permission_mode": "plan", "agentops_path": "conn-1" })).unwrap());
        assert!(with_hint.contains("Pass `path: \"conn-1\"`"), "{with_hint}");
        let without = context(handle(store.as_ref(), &repo, "userpromptsubmit", &json!({ "prompt": "plan it", "session_id": "b", "permission_mode": "plan" })).unwrap());
        assert!(without.contains(&format!("Pass `path: \"{repo}\"`")) && !without.contains("{AGENTOPS_PATH}"), "{without}");
    }

    #[test]
    fn a_task_notification_is_neither_recorded_nor_answered() {
        let (_dir, store, repo) = store();
        gotcha(store.as_ref(), &repo, "Hooks ignore the remote server", "hooks");
        let out = handle(store.as_ref(), &repo, "userpromptsubmit", &json!({ "prompt": "<task-notification>\n<summary>hooks agent finished</summary>", "session_id": "s", "permission_mode": "plan" })).unwrap();
        assert!(out.is_none());
        assert!(store.session_events(&repo, "s").unwrap().is_empty());
        let hand_back = "<agent-message from=\"a1\">\n[Subagent hand-back] the hooks report\n</agent-message>";
        assert!(handle(store.as_ref(), &repo, "userpromptsubmit", &json!({ "prompt": hand_back, "session_id": "s", "permission_mode": "plan" })).unwrap().is_none());
        assert!(store.session_events(&repo, "s").unwrap().is_empty());
        assert!(prompt(store.as_ref(), &repo, "plan the hooks work", "plan").contains("task-start flow"), "a notification never counts as the episode's first prompt");
    }

    #[test]
    fn last_prompt_reads_both_modes_and_ignores_notifications() {
        let (_dir, store, repo) = store();
        prompt(store.as_ref(), &repo, "first", "default");
        prompt(store.as_ref(), &repo, "second, planned", "plan");
        handle(store.as_ref(), &repo, "userpromptsubmit", &json!({ "prompt": "<task-notification>x", "session_id": "s" })).unwrap();
        assert_eq!(last_prompt(store.as_ref(), &repo, "s").unwrap().as_deref(), Some("second, planned"));
    }

    #[test]
    fn a_trivial_prompt_gets_pins_but_no_recall_and_never_becomes_the_last_prompt() {
        let (_dir, store, repo) = store();
        let pin = gotcha(store.as_ref(), &repo, "Always run tests on the server", "rule");
        store.set_curation(&repo, pin, agentops_graph::NodeProminence::Pinned, None).unwrap();
        let ok_id = gotcha(store.as_ref(), &repo, "ok responses from the hosted api", "an ok status can still carry an error body");
        prompt(store.as_ref(), &repo, "why do hooks ignore the server", "default");
        let before = store.session_events(&repo, "s").unwrap();

        let out = prompt(store.as_ref(), &repo, "Ok, gracias", "default");
        assert!(out.starts_with("## Pinned") && !out.contains(&format!("(id {ok_id})")), "pins only, no seed: {out}");
        let added: Vec<_> = store.session_events(&repo, "s").unwrap().into_iter().skip(before.len()).collect();
        assert_eq!(added.iter().map(|e| (e.event_kind.as_str(), e.description.as_str())).collect::<Vec<_>>(), vec![(RECALL_SKIPPED, "ack")], "no user_intent, work cue or injection: {added:?}");
        assert_eq!(last_prompt(store.as_ref(), &repo, "s").unwrap().as_deref(), Some("why do hooks ignore the server"));
        assert!(prompt(store.as_ref(), &repo, "/compact", "default").starts_with("## Pinned"));
    }

    #[test]
    fn a_trivial_prompt_in_plan_mode_keeps_the_flow_and_ends_an_episode_when_back_in_default() {
        let (_dir, store, repo) = store();
        prompt(store.as_ref(), &repo, "plan the hooks work", "plan");
        assert_eq!(prompt(store.as_ref(), &repo, "sigue", "plan"), PLAN_FLOW_REMINDER, "mid-episode, a trivial prompt still gets the reminder");
        prompt(store.as_ref(), &repo, "ok", "default");
        assert!(prompt(store.as_ref(), &repo, "plan the router next", "plan").contains("AgentOps task-start flow"), "\"ok\" outside plan mode ended the episode");
        assert!(prompt(store.as_ref(), &repo, "dale", "default").is_empty(), "no pins and no recall: nothing to inject");
    }

    #[test]
    fn a_planning_subagent_gets_pins_and_a_seed_from_the_last_prompt_and_others_get_nothing() {
        let (_dir, store, repo) = store();
        let id = gotcha(store.as_ref(), &repo, "Hooks ignore the remote server", "hook capture opens the local store");
        prompt(store.as_ref(), &repo, "make the hooks follow the remote server", "plan");
        let recorded = || store.session_events(&repo, "s").unwrap().into_iter().filter(|e| e.event_kind == RECALL_INJECTED && e.agent_id.is_none()).count();
        let before = recorded();
        let explore = context(handle(store.as_ref(), &repo, "subagentstart", &json!({ "session_id": "s", "agent_type": "Explore", "agent_id": "a1" })).unwrap());
        assert!(explore.contains(&format!("(id {id})")) && explore.starts_with(&format!("Pass `path: \"{repo}\"`")), "{explore}");
        let council = context(handle(store.as_ref(), &repo, "subagentstart", &json!({ "session_id": "s", "agent_type": "plan-council-member", "agent_id": "a2", "agentops_path": "conn-1" })).unwrap());
        assert!(council.starts_with("First, before any Read, Grep or Bash") && council.contains("`path: \"conn-1\"`") && council.contains(&format!("(id {id})")), "{council}");
        assert!(council.chars().count() <= crate::budget::SUBAGENT_SEED_BUDGET);
        assert!(explore.chars().count() <= crate::budget::SUBAGENT_SEED_BUDGET);
        assert!(handle(store.as_ref(), &repo, "subagentstart", &json!({ "session_id": "s", "agent_type": "statusline-setup" })).unwrap().is_none());
        assert_eq!(recorded(), before, "a subagent's seed never counts as shown to the main session");
        let events = store.session_events(&repo, "s").unwrap();
        assert!(crate::work_recall::shown_ids(&crate::work_recall::context_events(&events, Some("a1"))).contains(&id), "it counts as shown to that subagent");
    }

    #[test]
    fn a_needs_review_memory_never_reaches_a_prompt_seed_a_subagent_seed_or_the_pins() {
        let (_dir, store, repo) = store();
        let id = gotcha(store.as_ref(), &repo, "Hooks ignore the remote server", "hook capture opens the local store");
        store.set_curation(&repo, id, agentops_graph::NodeProminence::NeedsReview, Some("unclassified on import")).unwrap();
        let plan = prompt(store.as_ref(), &repo, "make the hooks follow the remote server", "plan");
        let explore = context(handle(store.as_ref(), &repo, "subagentstart", &json!({ "session_id": "s", "agent_type": "Explore", "agent_id": "a1" })).unwrap());
        let later = prompt(store.as_ref(), &repo, "hooks remote server again", "default");
        for text in [&plan, &explore, &later] {
            assert!(!text.contains(&format!("(id {id})")), "{text}");
        }
    }

    #[test]
    fn no_prompt_seed_or_subagent_seed_contains_a_doc_section() {
        let (_dir, store, repo) = store();
        let kept = gotcha(store.as_ref(), &repo, "Hooks ignore the remote server", "hook capture opens the local store");
        let digest = agentops_graph::upsert_node(store.as_ref(), agentops_graph::NewNode { kind: agentops_graph::NodeKind::DocSection, repo: repo.clone(), path: Some("doc:known-gotchas".into()), name: Some("Known Gotchas".into()), container: None, start_line: None, end_line: None, content: Some("hooks remote server local store capture everything".into()) }).unwrap();
        let plan = prompt(store.as_ref(), &repo, "make the hooks follow the remote server", "plan");
        let explore = context(handle(store.as_ref(), &repo, "subagentstart", &json!({ "session_id": "s", "agent_type": "Explore", "agent_id": "a1" })).unwrap());
        let other = prompt(store.as_ref(), &repo, "hooks remote server store capture", "default");
        assert!(plan.contains(&format!("(id {kept})")), "{plan}");
        for text in [&plan, &explore, &other] {
            assert!(!text.contains(&format!("(id {digest})")) && !text.contains("[doc_section]"), "{text}");
        }
    }

    fn present(store: &dyn GraphStore, repo: &str, plan: Option<&str>) -> Option<Value> {
        let input = plan.map(|p| json!({ "plan": p })).unwrap_or(json!({}));
        handle(store, repo, "pretooluse", &json!({ "session_id": "s", "tool_name": "ExitPlanMode", "tool_input": input })).unwrap()
    }

    /// A main-thread (or, with `agent`, subagent) tool call as Claude Code
    /// reports it to PostToolUse.
    fn tool_call(store: &dyn GraphStore, repo: &str, tool_name: &str, tool_input: Value, agent: Option<&str>) {
        let mut payload = json!({ "session_id": "s", "tool_name": tool_name, "tool_input": tool_input, "tool_response": "ok" });
        if let Some(agent) = agent {
            payload["agent_id"] = json!(agent);
            payload["agent_type"] = json!("plan-council-member");
        }
        handle(store, repo, "posttooluse", &payload).unwrap();
    }

    /// Everything the task-start flow asks for, from the main thread.
    fn run_flow(store: &dyn GraphStore, repo: &str) {
        tool_call(store, repo, "mcp__agentops__get_symbol", json!({ "name": "x" }), None);
        for skill in ["plan", "library-docs", "audit-plan"] {
            tool_call(store, repo, "Skill", json!({ "skill": skill }), None);
        }
    }

    #[test]
    fn a_plan_missing_a_section_is_sent_back_once_then_let_through_with_a_warning() {
        let (_dir, store, repo) = store();
        prompt(store.as_ref(), &repo, "plan something", "plan");
        run_flow(store.as_ref(), &repo);
        let incomplete = "# Plan\n\n## Research performed\n- checked\n";

        let first = present(store.as_ref(), &repo, Some(incomplete)).unwrap();
        assert_eq!(first["hookSpecificOutput"]["permissionDecision"], "deny");
        let reason = first["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap();
        assert!(reason.contains("\"Council verdict\"") && reason.contains("audit-plan") && !reason.contains("\"Research performed\""), "{reason}");

        let second = present(store.as_ref(), &repo, Some(incomplete)).unwrap();
        assert!(second["hookSpecificOutput"].get("permissionDecision").is_none(), "never more than ENFORCE_MAX_NUDGES nudges: {second}");
        assert!(second["systemMessage"].as_str().unwrap().contains("Council verdict"), "{second}");

        // A new planning episode gets its own nudge, and needs its own evidence.
        prompt(store.as_ref(), &repo, "go", "default");
        prompt(store.as_ref(), &repo, "plan the next thing", "plan");
        assert_eq!(present(store.as_ref(), &repo, Some(incomplete)).unwrap()["hookSpecificOutput"]["permissionDecision"], "deny");
    }

    const COMPLETE: &str = "# P\n## Research performed\nx\n## Council verdict\nclear";

    /// ADR 0059: a gated repo's plan needs an exact `## Scope`, on either
    /// path; an ungated one (or an older CLI, which sends no flag) doesn't.
    #[test]
    fn a_gated_plan_needs_an_exact_scope_heading_and_an_ungated_one_doesnt() {
        let gated = |store: &dyn GraphStore, repo: &str, plan: &str, flag: Option<bool>| {
            let mut payload = json!({ "session_id": "s", "tool_name": "ExitPlanMode", "tool_input": { "plan": plan } });
            if let Some(flag) = flag {
                payload[GATE_ENABLED_FIELD] = json!(flag);
            }
            handle(store, repo, "pretooluse", &payload).unwrap()
        };
        const TRIVIAL: &str = "# P\n## Research performed\nx\n## Trivial change\nREADME.md, 1 line";
        let scoped = |plan: &str| format!("{plan}\n## Scope\n- README.md");
        let cases: &[(String, Option<bool>, bool)] = &[
            (COMPLETE.into(), None, true),
            (COMPLETE.into(), Some(false), true),
            (COMPLETE.into(), Some(true), false),
            (format!("{COMPLETE}\n## Out of scope\n- docs/"), Some(true), false),
            (scoped(COMPLETE), Some(true), true),
            (TRIVIAL.into(), Some(true), false),
            (scoped(TRIVIAL), Some(true), true),
        ];
        for (plan, flag, passes) in cases {
            let (_dir, store, repo) = store();
            prompt(store.as_ref(), &repo, "plan something", "plan");
            run_flow(store.as_ref(), &repo);
            let out = gated(store.as_ref(), &repo, plan, *flag);
            if *passes {
                assert!(out.is_none(), "{plan:?} {flag:?}: {out:?}");
            } else {
                let reason = out.as_ref().and_then(|o| o["hookSpecificOutput"]["permissionDecisionReason"].as_str()).unwrap_or_default();
                assert!(reason.contains("\"Scope\"") && reason.contains("approval gate") && reason.contains("agentops gate explain") && reason.contains("even when it's reversible") && reason.contains("a subagent is denied instead"), "{plan:?} {flag:?}: {out:?}");
            }
        }
    }

    #[test]
    fn a_plan_whose_episode_skipped_recall_or_a_flow_skill_is_sent_back_naming_what_is_missing() {
        let (_dir, store, repo) = store();
        prompt(store.as_ref(), &repo, "plan something", "plan");
        tool_call(store.as_ref(), &repo, "Skill", json!({ "skill": "audit-plan" }), None);

        let first = present(store.as_ref(), &repo, Some(COMPLETE)).unwrap();
        assert_eq!(first["hookSpecificOutput"]["permissionDecision"], "deny");
        let reason = first["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap();
        assert!(reason.contains("recall") && reason.contains("the plan skill") && reason.contains("the library-docs skill") && !reason.contains("the audit-plan skill") && !reason.contains("section"), "{reason}");

        let second = present(store.as_ref(), &repo, Some(COMPLETE)).unwrap();
        assert!(second["hookSpecificOutput"].get("permissionDecision").is_none(), "{second}");
        assert!(second["systemMessage"].as_str().unwrap().contains("library-docs"), "{second}");
    }

    /// An overseer's presentation (ADR 0060, overseer.md step 5): a stored
    /// plan's render, the three sections and an empty `## Scope`, in a gated
    /// repo. It passes once the main thread ran recall and the three flow
    /// skills after `/overseer`, the interview's plan-mode prompts
    /// continuing the episode; without library-docs it is sent back, naming
    /// it.
    #[test]
    fn an_overseer_shaped_plan_passes_after_recall_and_the_three_flow_skills() {
        let contract = json!({ "done_when": [{ "item": "works", "proof": "test" }], "owned_paths": ["src/a.rs"], "risk": "low" });
        for skills in [&["plan", "library-docs", "audit-plan"][..], &["plan", "audit-plan"]] {
            let (_dir, store, repo) = store();
            prompt(store.as_ref(), &repo, "/overseer plan Phase 2", "default");
            prompt(store.as_ref(), &repo, "the outcome is the executor", "plan");
            let plan = crate::plans::create(store.as_ref(), &repo, &json!({ "title": "Phase 2", "milestones": [{ "title": "M1", "phases": [{ "title": "a", "contract": contract }] }] })).unwrap();
            tool_call(store.as_ref(), &repo, "mcp__agentops__list_gotchas", json!({ "path": "r" }), None);
            for skill in skills {
                tool_call(store.as_ref(), &repo, "Skill", json!({ "skill": skill }), None);
            }
            let text = format!("{}\n## Research performed\n- recall\n## Council verdict\nclear\n## Scope\n", crate::plans::render(&plan, None));
            let out = handle(store.as_ref(), &repo, "pretooluse", &json!({ "session_id": "s", "tool_name": "ExitPlanMode", "tool_input": { "plan": text }, GATE_ENABLED_FIELD: true })).unwrap();
            if skills.len() == 3 {
                assert!(out.is_none(), "the overseer's plan passes: {out:?}");
            } else {
                let reason = out.unwrap()["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().to_string();
                assert!(reason.contains("the library-docs skill") && !reason.contains("section"), "{reason}");
            }
        }
    }

    #[test]
    fn only_the_main_threads_recall_and_only_recall_tools_count_as_evidence() {
        let (_dir, store, repo) = store();
        prompt(store.as_ref(), &repo, "plan something", "plan");
        for skill in ["plan", "library-docs", "audit-plan"] {
            tool_call(store.as_ref(), &repo, "Skill", json!({ "skill": skill }), None);
        }
        // A council member's recall, and agentops tools that aren't recall.
        tool_call(store.as_ref(), &repo, "mcp__agentops__list_gotchas", json!({ "path": "r" }), Some("a1"));
        for tool in ["mcp__agentops__search_docs", "mcp__agentops__get_library", "mcp__agentops__get_docs"] {
            tool_call(store.as_ref(), &repo, tool, json!({}), None);
        }
        tool_call(store.as_ref(), &repo, "Skill", json!({ "skill": "session" }), None);
        let reason = present(store.as_ref(), &repo, Some(COMPLETE)).unwrap()["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().to_string();
        assert!(reason.contains("recall"), "{reason}");
        let kinds: Vec<String> = store.session_events(&repo, "s").unwrap().into_iter().map(|e| e.event_kind).collect();
        assert_eq!(kinds.iter().filter(|k| *k == RECALL_CALL).count(), 0, "{kinds:?}");
        assert_eq!(kinds.iter().filter(|k| *k == FLOW_SKILL).count(), 3, "{kinds:?}");
    }

    /// The short path for a trivial change (decision 722386): recall, the
    /// plan skill, "Research performed" and a "Trivial change" heading are
    /// enough; anything that isn't clearly that heading gets the full flow.
    #[test]
    fn a_trivial_change_plan_takes_the_short_path_and_nothing_else_does() {
        const TRIVIAL: &str = "# P\n## Research performed\nx\n## Trivial change\nREADME.md, 1 line";
        // (plan text, recall?, run every flow skill?, expected: None = passes, Some(words the reason names))
        let cases: &[(&str, bool, bool, Option<&[&str]>)] = &[
            (COMPLETE, true, true, None),
            (TRIVIAL, true, false, None),
            (TRIVIAL, false, false, Some(&["recall"])),
            ("# P\n## Trivial change\nREADME.md, 1 line", true, false, Some(&["\"Research performed\""])),
            ("# P\n## Research performed\nx\nThis is a trivial change.", true, false, Some(&["library-docs", "audit-plan"])),
            ("# P\n## Research performed\nx\n## Why this is not a trivial change\n", true, false, Some(&["library-docs", "audit-plan"])),
            ("# P\n## Research performed\nx\n## Trivial change\nx\n## Council verdict\nskipped", true, false, Some(&["library-docs", "audit-plan"])),
            // A heading that reaches the negation check, and its contractions.
            ("# P\n## Research performed\nx\n## Trivial change: not applicable\nx", true, false, Some(&["negated", "full flow", "audit-plan"])),
            ("# P\n## Research performed\nx\n## Trivial change (isn't)\nx", true, false, Some(&["negated", "audit-plan"])),
            // A word that merely contains "not" is no negation.
            ("# P\n## Research performed\nx\n## Trivial change — notes.md\nnotes.md, 2 lines", true, false, None),
            // The flow's own enforcement can never take the short path.
            ("# P\n## Research performed\nx\n## Trivial change\nagentops-mcp/src/hooks.rs, 2 lines", true, false, Some(&["hooks.rs", "full flow", "library-docs"])),
            ("# P\n## Research performed\nx\n## Trivial change\nprompts/shared/plan-flow.md, 1 line", true, false, Some(&["plan-flow.md"])),
            // `#` lines in a code fence are not headings, either way.
            ("# P\n## Research performed\nx\n```sh\n# trivial change\n```\n", true, false, Some(&["library-docs", "audit-plan"])),
            ("# P\n## Research performed\nx\n## Trivial change\nREADME.md, 1 line\n```sh\n# council verdict\n```", true, false, None),
        ];
        for (plan, recall, full, expected) in cases {
            let (_dir, store, repo) = store();
            prompt(store.as_ref(), &repo, "plan a one-line edit", "plan");
            if *recall {
                tool_call(store.as_ref(), &repo, "mcp__agentops__list_gotchas", json!({ "path": "r" }), None);
            }
            let skills: &[&str] = if *full { &["plan", "library-docs", "audit-plan"] } else { &["plan"] };
            for skill in skills {
                tool_call(store.as_ref(), &repo, "Skill", json!({ "skill": skill }), None);
            }
            let out = present(store.as_ref(), &repo, Some(plan));
            match expected {
                None => {
                    assert!(out.is_none(), "{plan:?} should pass: {out:?}");
                    let taken: Vec<String> = store.session_events(&repo, "s").unwrap().into_iter().filter(|e| e.event_kind == PLAN_PRESENTED).map(|e| e.description).collect();
                    assert_eq!(taken, [if *full { "full flow" } else { "short path" }], "{plan:?}");
                }
                Some(words) => {
                    let reason = out.as_ref().and_then(|o| o["hookSpecificOutput"]["permissionDecisionReason"].as_str()).unwrap_or_else(|| panic!("{plan:?} should be sent back: {out:?}"));
                    for word in *words {
                        assert!(reason.contains(word), "{plan:?}: {reason}");
                    }
                }
            }
        }
        // A trivial plan sent back once still never loops.
        let (_dir, store, repo) = store();
        prompt(store.as_ref(), &repo, "plan a one-line edit", "plan");
        tool_call(store.as_ref(), &repo, "Skill", json!({ "skill": "plan" }), None);
        assert_eq!(present(store.as_ref(), &repo, Some(TRIVIAL)).unwrap()["hookSpecificOutput"]["permissionDecision"], "deny");
        let second = present(store.as_ref(), &repo, Some(TRIVIAL)).unwrap();
        assert!(second["hookSpecificOutput"].get("permissionDecision").is_none() && second["systemMessage"].as_str().unwrap().contains("recall"), "{second}");
    }

    /// The longer directive still arrives whole behind a full set of pins:
    /// pins come first, and the cap trims the seed, not the flow.
    #[test]
    fn the_whole_flow_directive_fits_behind_a_full_set_of_pins() {
        let (_dir, store, repo) = store();
        for i in 0..40 {
            let id = gotcha(store.as_ref(), &repo, &format!("Standing rule number {i} about how this repo is worked on"), &"a long standing rule body ".repeat(12));
            store.set_curation(&repo, id, agentops_graph::NodeProminence::Pinned, None).unwrap();
        }
        let out = prompt(store.as_ref(), &repo, "plan a change to the hooks", "plan");
        let directive = plan_flow_directive("r");
        let last = directive.trim_end().lines().last().unwrap();
        assert!(out.contains(last), "the directive's last line was cut: {out}");
        assert!(out.chars().count() <= crate::budget::PLAN_FLOW_BUDGET + crate::budget::PIN_BUDGET, "{}", out.chars().count());
    }

    #[test]
    fn the_flow_directive_offers_the_short_path() {
        let text = plan_flow_directive("r");
        assert!(text.contains("Trivial change") && text.contains("If you're not sure it qualifies, it doesn't"), "{text}");
    }

    #[test]
    fn a_complete_plan_or_one_with_no_plan_text_goes_through_untouched() {
        let (_dir, store, repo) = store();
        run_flow(store.as_ref(), &repo);
        assert!(present(store.as_ref(), &repo, Some("# P\n## Research performed\nx\n### council VERDICT\nclear")).is_none());
        assert!(present(store.as_ref(), &repo, None).is_none(), "fail open when the plan text isn't in the payload");
        assert!(present(store.as_ref(), &repo, Some("Research performed and Council verdict mentioned only in prose")).is_some(), "only headings count");
    }

    #[test]
    fn a_write_into_claude_codes_memory_directory_is_redirected_to_add_note_and_nothing_else_is() {
        let (_dir, store, repo) = store();
        let pre = |tool: &str, path: &str| handle(store.as_ref(), &repo, "pretooluse", &json!({ "session_id": "s", "tool_name": tool, "tool_input": { "file_path": path } })).unwrap();
        for (tool, path) in [("Write", "/Users/me/.claude/projects/-Users-me-repo/memory/MEMORY.md"), ("Edit", "/Users/me/.claude/projects/-Users-me-repo/memory/feedback_x.md"), ("Write", r"C:\Users\me\.claude\projects\C--repo\memory\MEMORY.md")] {
            let out = pre(tool, path).unwrap_or_else(|| panic!("{tool} {path} must be denied"));
            assert_eq!(out["hookSpecificOutput"]["permissionDecision"], "deny");
            assert!(out["hookSpecificOutput"]["permissionDecisionReason"].as_str().unwrap().contains("add_note"));
        }
        assert!(pre("Read", "/Users/me/.claude/projects/-Users-me-repo/memory/MEMORY.md").is_none(), "reads stay allowed");
        assert!(pre("Write", "/Users/me/repo/src/memory/mod.rs").is_none());
        assert!(pre("Write", "/Users/me/.claude/projects/-Users-me-repo/notes.md").is_none());
        assert!(pre("Write", "/Users/me/.claude/plans/plan.md").is_none());
        assert_eq!(store.session_events(&repo, "s").unwrap().iter().filter(|e| e.event_kind == MEMORY_WRITE_REDIRECTED).count(), 3);
    }

    /// The server runs these hooks against Postgres, whose lexical search
    /// ANDs a multi-word query where SQLite ORs it. Skips when no Postgres
    /// is reachable; the server's CI sets AGENTOPS_TEST_DATABASE_URL.
    #[test]
    fn the_prompt_hook_records_and_recalls_against_postgres() {
        let url = std::env::var("AGENTOPS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://postgres:test@localhost:5433/agentops_test".to_string());
        let Ok(pg) = agentops_graph_pg::PostgresGraphStore::connect(&url) else {
            eprintln!("skipping the_prompt_hook_records_and_recalls_against_postgres: no Postgres reachable at {url}");
            return;
        };
        let repo = format!("hooks-pg-test-{}", now_nanos());
        let id = gotcha(&pg, &repo, "Hooks ignore the remote server", "hook capture opens the local store");
        let first = prompt(&pg, &repo, "make the hooks follow the remote server reliably", "plan");
        let events = pg.session_events(&repo, "s").unwrap();
        pg.wipe_repo(&repo).unwrap();
        assert!(first.contains("task-start flow") && first.contains(&format!("(id {id})")), "a multi-word prompt must still recall on Postgres: {first}");
        assert!(events.iter().any(|e| e.event_kind == "user_intent" && e.tool_name == PLAN_PROMPT_TOOL), "{events:?}");
    }

    #[test]
    fn hook_output_omits_absent_fields() {
        let out = hook_output("UserPromptSubmit", Some("ctx"), None);
        assert_eq!(out, json!({ "hookSpecificOutput": { "hookEventName": "UserPromptSubmit", "additionalContext": "ctx" } }));
    }
}
