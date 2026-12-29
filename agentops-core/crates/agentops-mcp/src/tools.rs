//! Tool definitions and dispatch — driven from **one table** (`tool_specs`).
//! `main` gated write tools via `READ_ONLY_TOOLS`/`WRITE_TOOLS` name-only
//! arrays *plus* a separate `list_tools()` definition list *plus* a
//! separate `call_tool()` dispatch match — three independently-maintained
//! places, confirmed still in sync there but with zero test coverage that
//! would catch future drift. Here, `access: AccessMode` is just another
//! field on the same `ToolSpec` row `list_tools()`/`call_tool()` both
//! derive from — that class of bug can't exist because there's only one
//! table to update when a tool is added.

use std::path::{Path, PathBuf};

use agentops_graph::{GraphStore, NewNode, NewTask, NodeKind, TaskStatus};
use serde_json::{json, Value};

use crate::protocol::{CallToolResult, ToolAnnotations, ToolDefinition};
use crate::scan::repo_name;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessMode {
    /// Read-only tools only — the safe default for an untrusted or
    /// read-only integration.
    Advisor,
    /// Every tool, including ones that write to the graph store, the
    /// filesystem, or call an external (paid) API.
    Full,
}

type Handler = fn(&Value) -> anyhow::Result<String>;

struct ToolSpec {
    name: &'static str,
    description: &'static str,
    access: AccessMode,
    annotations: ToolAnnotations,
    input_schema: fn() -> Value,
    handler: Handler,
}

fn tool_specs() -> Vec<ToolSpec> {
    const READ_ONLY: ToolAnnotations = ToolAnnotations { read_only_hint: true, destructive_hint: false, idempotent_hint: true, open_world_hint: false };
    const WRITE_IDEMPOTENT: ToolAnnotations = ToolAnnotations { read_only_hint: false, destructive_hint: false, idempotent_hint: true, open_world_hint: false };

    vec![
        ToolSpec {
            name: "status",
            description: "Reports the latest scan summary for a repo (files/symbols added/changed/removed).",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] }),
            handler: tool_status,
        },
        ToolSpec {
            name: "list_gotchas",
            description: "Lists the Gotcha nodes recorded for a repo. With no filter, every gotcha. `query` keeps gotchas whose title or body contains every word of it (case-insensitive); `tag` keeps gotchas carrying that exact tag (from the note's frontmatter or add_note's tags, e.g. a library slug). Both together combine with AND. `prominence` keeps only gotchas in that curation state (full, pinned, reduced or needs_review); without it every state is listed and reduced/needs-review ones are marked. Pass session_id to correlate this call into a cross-tool activity feed (see get_session) and count it toward the usage dashboard's knowledge-reuse tracking.",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "session_id": { "type": "string" }, "query": { "type": "string", "description": "Words that must all appear in the title or body" }, "tag": { "type": "string", "description": "Exact tag, e.g. a library slug" }, "prominence": { "type": "string", "enum": ["full", "pinned", "reduced", "needs_review"], "description": "Only gotchas in this curation state" } }, "required": ["path"] }),
            handler: tool_list_gotchas,
        },
        ToolSpec {
            name: "get_symbol",
            description: "Looks up a symbol by name (optionally disambiguated by file path). Pass session_id to correlate this call into a cross-tool activity feed (see get_session) and count it toward the usage dashboard's knowledge-reuse tracking.",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || {
                json!({ "type": "object", "properties": { "path": { "type": "string" }, "name": { "type": "string" }, "file": { "type": "string" }, "session_id": { "type": "string" }, "max_chars": { "type": "integer", "description": "Truncation budget for returned content (default 4000). Truncated content includes a node id — pass it to fetch_content for the rest." } }, "required": ["path", "name"] })
            },
            handler: tool_get_symbol,
        },
        ToolSpec {
            // Renamed from `get_changelog` (a stale name, always a
            // mismatch with this tool's actual "recent scans" behavior) —
            // also resolves a real name collision with `docbrain-mcp`'s
            // own `get_changelog` tool (library version-to-version
            // changelog entries, an unrelated concept) once both tool
            // tables are merged into one dispatcher.
            name: "list_scans",
            description: "Lists recent scans for a repo, most recent first.",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "limit": { "type": "integer" } }, "required": ["path"] }),
            handler: tool_get_changelog,
        },
        ToolSpec {
            name: "scan_repo",
            description: "Scans the repo at `path` and persists it to the graph store — token-bounded change detection (Added/Changed/Removed), safe to call repeatedly. Set with_embeddings to also make new/changed symbols findable via semantic_search (local, no API cost, but real CPU latency — off by default). Pass session_id to correlate this call into a cross-tool activity feed (see get_session).",
            access: AccessMode::Full,
            annotations: WRITE_IDEMPOTENT,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "with_embeddings": { "type": "boolean" }, "session_id": { "type": "string" } }, "required": ["path"] }),
            handler: tool_scan_repo,
        },
        ToolSpec {
            name: "add_note",
            description: "Writes a new note (gotcha/decision/knowledge) to the repo's notes folder and ingests it into the graph in one step — the write-back tool for an agent that just learned something worth remembering. Omit note_type to let it be classified automatically. Set with_embeddings to make it findable via semantic_search (and linked to similar memories). dry_run classifies and compares the note against existing memories without writing anything; skip_duplicates writes it unless it nearly copies an existing memory. Every call ends with a `result: {json}` line with node_id, written, already_exists, duplicate_of and similar_to. Pass session_id to correlate this call into a cross-tool activity feed (see get_session).",
            // `Advisor`, not `Full` -- deliberately available in both access
            // modes, unlike every other write tool. Advisor mode exists to
            // block destructive/costly actions (bulk rescans, paid LLM
            // calls via explain_symbol); growing the knowledge base by
            // recording a gotcha/decision is neither, and gating it behind
            // `Full` would defeat the point of an advisor that's supposed
            // to keep getting smarter across sessions even when an org
            // hasn't opted a caller into write access generally.
            access: AccessMode::Advisor,
            annotations: WRITE_IDEMPOTENT,
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "title": { "type": "string" },
                        "body": { "type": "string" },
                        "note_type": { "type": "string", "enum": ["gotcha", "decision", "knowledge"] },
                        "tags": { "type": "array", "items": { "type": "string" } },
                        "with_embeddings": { "type": "boolean" },
                        "dry_run": { "type": "boolean", "description": "Classify and compare only; write nothing." },
                        "skip_duplicates": { "type": "boolean", "description": "Don't write a near-copy of an existing memory; reinforce that memory instead." },
                        "session_id": { "type": "string" },
                        "notes_path": { "type": "string", "description": "Override the notes folder (local servers only; refused on a hosted server)." },
                        "memory_class": { "type": "string", "enum": ["durable", "progress", "experimental", "temporal"], "description": "What kind of truth it holds; omit to classify from the title. progress: records where the work stands (shipped, a session or milestone summary, a plan or requirements); never recalled. experimental: provisional. temporal: true until class_until." },
                        "class_until": { "type": "string", "description": "For temporal: the UTC date (YYYY-MM-DD) it stops being recalled." },
                        "supersedes": { "type": "array", "items": { "type": "integer" }, "description": "Node ids this note replaces; they stop being recalled today." },
                        "applies_to": { "type": "array", "items": { "type": "string" }, "description": "Hostnames of the machines this is tied to (one server's setup, one SSH alias); omit for everywhere. An error on another machine won't recall it." },
                        "personal": { "type": "boolean", "description": "A fact about the user rather than this repo (their preferences, how they like to work): it goes to their personal memories, recalled in every repo they work in. Hosted servers only." },
                    },
                    "required": ["path", "title", "body"],
                })
            },
            handler: tool_add_note,
        },
        ToolSpec {
            name: "set_memory_class",
            description: "Sets a gotcha/decision/note's class: durable, progress (records where the work stands: shipped, a summary, a plan; never recalled), experimental (shown, labelled) or temporal (recalled until class_until, a UTC YYYY-MM-DD date). The fix for a memory the classifier got wrong. Search and list_gotchas still show every class.",
            // Same reasoning as `add_note`: curating the knowledge base is
            // neither destructive nor costly.
            access: AccessMode::Advisor,
            annotations: WRITE_IDEMPOTENT,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "id": { "type": "integer" }, "memory_class": { "type": "string", "enum": ["durable", "progress", "experimental", "temporal"] }, "class_until": { "type": "string" } }, "required": ["path", "id", "memory_class"] }),
            handler: tool_set_memory_class,
        },
        ToolSpec {
            name: "set_repo_lifecycle",
            description: "Moves a repo through its life: active, sunset (winding down), deprecated (reviewed, knowledge promoted) or archived (frozen: scans into it are refused). Only this tool changes it, never a scan. Setting active on an active repo dismisses its inactivity notice. Run review_repo before archiving.",
            access: AccessMode::Full,
            annotations: WRITE_IDEMPOTENT,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "state": { "type": "string", "enum": ["active", "sunset", "deprecated", "archived"] }, "reason": { "type": "string" } }, "required": ["path", "state"] }),
            handler: tool_set_repo_lifecycle,
        },
        ToolSpec {
            name: "review_repo",
            description: "Read-only review of a repo before it is archived: its gotchas and decisions (durable first, oldest first, paged with offset/limit), which are already promoted to personal memories, and the symbols its memories point at most (snippet candidates). Propose the portable ones to the user, generalized; on approval, copy each with add_note personal: true and the promoted-from line the report gives.",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "offset": { "type": "integer" }, "limit": { "type": "integer" } }, "required": ["path"] }),
            handler: tool_review_repo,
        },
        ToolSpec {
            name: "review_changes",
            description: "Reviews a change against this repo's memory (code review R1): pass a `git diff -U0` and, for each touched file, its new-side text (`files`) or outline (`outlines`). Returns, after a summary, a `result:` line with the report: `findings` (info-level \"attention\" findings, each a recorded decision or gotcha that governs a symbol you changed, with its evidence, age and prominence), `touched`, `not_indexed`, `notices`, and `pack` (the evidence to judge with: hunks, touched symbols, related symbols, memories, the findings schema and `allowed_evidence_ids`). Writes nothing and calls no model: you judge. Check each attention finding against the change, report only real problems to the user citing ids from `allowed_evidence_ids`, and record the user's reaction with review_feedback. Dismissed findings are already hidden.",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "diff": { "type": "string", "description": "`git diff -U0 <base>...HEAD`, redacted." },
                        "files": { "type": "object", "additionalProperties": { "type": "string" }, "description": "Repo-relative path to that file's text at HEAD, for each touched file. Data only: the server never reads these paths." },
                        "outlines": { "type": "object", "description": "Instead of `files` (what `agentops review` sends): path to {precise, symbols: [{name, container, start_line, end_line, source}]}, source only on touched symbols." },
                        "per_symbol_cap": { "type": "integer" },
                        "per_run_cap": { "type": "integer" },
                        "created_before": { "type": "string", "description": "Replays: cite only memories created before this UTC time, YYYY-MM-DD HH:MM:SS." },
                        "strict_dates": { "type": "boolean", "description": "With created_before: also leave out memories whose creation time is unknown." },
                        "similarity": { "type": "boolean", "description": "Also recall memories close in meaning to the added lines (cosine >= 0.80, test symbols skipped), when the store holds their vectors. Default off, else the repo's .agentops/review.toml." },
                    },
                    "required": ["path", "diff"],
                })
            },
            handler: tool_review_changes,
        },
        ToolSpec {
            name: "relink_report",
            description: "Lists the note-to-symbol links (Affects edges) whose note doesn't name its symbol specifically: mostly links the old word-only matcher made (possibly some an older --llm-match ingest kept), such as a gotcha saying \"Command-only\" linked to a `Command` enum. They mislead get_symbol, work recall and docgen badges. Writes nothing; relink_apply deletes exactly these, after the user has reviewed this list.",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "limit": { "type": "integer", "description": "Links listed in the text, default 200; the count is always the full one." } }, "required": ["path"] }),
            handler: tool_relink_report,
        },
        ToolSpec {
            name: "relink_apply",
            description: "Deletes the links relink_report lists, recomputed now. Call it only after the user reviewed relink_report's list and said to apply it.",
            access: AccessMode::Full,
            annotations: ToolAnnotations { read_only_hint: false, destructive_hint: true, idempotent_hint: true, open_world_hint: false },
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] }),
            handler: tool_relink_apply,
        },
        ToolSpec {
            name: "review_stats",
            description: "Counts the reactions to this repo's review findings by category and state, and the precision they give: accepted / (accepted + dismissed), resolved counted as accepted. Below 30 reactions the precision is labelled not meaningful, with its 95% interval.",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] }),
            handler: tool_review_stats,
        },
        ToolSpec {
            name: "review_feedback",
            description: "Records the user's reaction to a review finding, by the fingerprint review_changes or `agentops review` reported: dismissed (hidden from every later review, with an optional reason), accepted, or resolved. Call it only for a reaction the user gave.",
            access: AccessMode::Full,
            annotations: WRITE_IDEMPOTENT,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "fingerprint": { "type": "string" }, "state": { "type": "string", "enum": ["accepted", "dismissed", "resolved"] }, "reason": { "type": "string" }, "category": { "type": "string" }, "session_id": { "type": "string" } }, "required": ["path", "fingerprint", "state"] }),
            handler: tool_review_feedback,
        },
        ToolSpec {
            name: "save_snippet",
            description: "Saves a snippet, a reusable piece of code packaged as a Claude Code skill, to the user's personal memories (hosted server only). Draft it first from review_repo's snippet candidates, get_symbol and related_context: a SKILL.md body with the sections ## What it does, ## Inputs, ## Minimal example (with a code block), ## Variants and ## When not to use it, generalized (no client names, internal paths or secrets), and an executable scripts/check that tests it. Show the user the whole package and call this only on their approval. `path` is the repo the code comes from, with `file` and `symbol` naming it there; its lineage (repo, commit, project type) is recorded from that checkout. Saving a name again bumps its version. The user installs it with `agentops snippet install <name>`.",
            access: AccessMode::Full,
            annotations: ToolAnnotations { read_only_hint: false, destructive_hint: false, idempotent_hint: false, open_world_hint: false },
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "The repo the code comes from." },
                        "file": { "type": "string", "description": "The source file, relative to the repo." },
                        "symbol": { "type": "string", "description": "The symbol the snippet is drafted from, in that file." },
                        "name": { "type": "string", "description": "Lowercase letters, digits and hyphens; at most 64; no 'anthropic' or 'claude'." },
                        "description": { "type": "string", "description": "One line: what it does and when to use it. No < or >." },
                        "body": { "type": "string", "description": "The SKILL.md body (no frontmatter) with the five sections." },
                        "files": { "type": "array", "items": { "type": "object", "properties": { "path": { "type": "string" }, "content": { "type": "string" }, "exec": { "type": "boolean" } }, "required": ["path", "content"] }, "description": "Supporting files under scripts/, templates/, references/ or assets/; scripts/check (exec: true) is required." },
                        "match_words": { "type": "array", "items": { "type": "string" }, "description": "3-8 lowercase words from the snippet's own subject (not from any one repo's code): a file in another repo whose path and symbol names hold at least 2 of them, and at least half, gets the snippet offered when opened. Agree them with the user." },
                        "session_id": { "type": "string" },
                    },
                    "required": ["path", "file", "symbol", "name", "description", "body", "files", "match_words"],
                })
            },
            handler: tool_save_snippet,
        },
        ToolSpec {
            name: "list_snippets",
            description: "Lists the user's snippets (path: \"personal\", hosted server only): name, version, description, check state and lineage. With `name`, also that snippet's whole package (SKILL.md and files) in the result line, as `agentops snippet install` reads it.",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "name": { "type": "string" } }, "required": ["path"] }),
            handler: tool_list_snippets,
        },
        ToolSpec {
            name: "record_snippet_check",
            description: "Records the result of `agentops snippet check <name>`, the snippet's own test run on the user's machine (path: \"personal\"). A failure marks the snippet needs-review, so recall stops offering it; a later pass clears that.",
            access: AccessMode::Full,
            annotations: WRITE_IDEMPOTENT,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "name": { "type": "string" }, "passed": { "type": "boolean" }, "output": { "type": "string" } }, "required": ["path", "name", "passed"] }),
            handler: tool_record_snippet_check,
        },
        ToolSpec {
            name: "record_snippet_install",
            description: "Records that `agentops snippet install <name>` ran in the repo `path` (H8e). Installs count as use, and a snippet last installed in a repo that is still active is never marked stale or archived. On the hosted server the snippet is looked up in the caller's personal memories.",
            access: AccessMode::Full,
            annotations: WRITE_IDEMPOTENT,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "name": { "type": "string" } }, "required": ["path", "name"] }),
            handler: tool_record_snippet_install,
        },
        ToolSpec {
            name: "set_memory_scope",
            description: "Ties a gotcha/decision/note to the machines it is about (hostnames where Claude Code runs), or clears that with an empty list. An error on another machine won't recall it; prompts and files still do, labelled with its hosts.",
            access: AccessMode::Advisor,
            annotations: WRITE_IDEMPOTENT,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "id": { "type": "integer" }, "applies_to": { "type": "array", "items": { "type": "string" } } }, "required": ["path", "id", "applies_to"] }),
            handler: tool_set_memory_scope,
        },
        ToolSpec {
            name: "ingest_notes",
            description: "Walks a notes folder (a real vault or an unorganized one) and ingests every note into the graph — classifying freeform notes with no frontmatter/folder signal via the heuristic classifier. Set with_embeddings to make every note findable via semantic_search. Pass session_id to correlate this call into a cross-tool activity feed (see get_session).",
            // `Advisor`, same reasoning as `add_note` just above.
            access: AccessMode::Advisor,
            annotations: WRITE_IDEMPOTENT,
            input_schema: || {
                json!({ "type": "object", "properties": { "path": { "type": "string" }, "notes_path": { "type": "string" }, "with_embeddings": { "type": "boolean" }, "session_id": { "type": "string" } }, "required": ["path"] })
            },
            handler: tool_ingest_notes,
        },
        ToolSpec {
            name: "explain_symbol",
            description: "Explains a symbol via the Anthropic API and persists the result as a Definition node linked to it. Requires AGENTOPS_ANTHROPIC_API_KEY. Costs a real API call — never run automatically during a scan. Pass session_id to correlate this call into a cross-tool activity feed (see get_session).",
            access: AccessMode::Full,
            annotations: ToolAnnotations { read_only_hint: false, destructive_hint: false, idempotent_hint: false, open_world_hint: true },
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "symbol_id": { "type": "integer" }, "session_id": { "type": "string" }, "max_chars": { "type": "integer", "description": "Truncation budget for the returned explanation (default 4000)." } }, "required": ["path", "symbol_id"] }),
            handler: tool_explain_symbol,
        },
        ToolSpec {
            name: "related_context",
            description: "Pattern completion around a symbol (Initiative 4, CLS-inspired retrieval plan): finds symbols elsewhere in the repo that are similar (dense embedding, requires with_embeddings from an earlier scan) or graph-connected (Personalized PageRank over Affects/References edges) to the given symbol, and returns each one's own recorded Gotcha/Decision notes. Read-only, no LLM call — the same recombined context explain_symbol now folds into its prompt automatically, exposed directly so an agent session can ask 'what's associated with this symbol' without triggering a full explanation. Pass session_id to correlate this call into a cross-tool activity feed (see get_session) and count it toward the usage dashboard's knowledge-reuse tracking.",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "symbol_id": { "type": "integer" }, "top_k": { "type": "integer" }, "session_id": { "type": "string" }, "max_chars": { "type": "integer", "description": "Truncation budget for each note's text (default 4000)." }, "compact": { "type": "boolean", "description": "Defaults to false. Set true to return note titles/ids only, no body text at all -- a cheaper first pass before fetching full detail." } }, "required": ["path", "symbol_id"] }),
            handler: tool_related_context,
        },
        ToolSpec {
            name: "fetch_content",
            description: "Fetches the full, untruncated content of a node whose id was surfaced (truncated) by get_symbol, explain_symbol, related_context, or a search hit. Use when a truncated result looks relevant and you need the rest. Optionally scope to a char range with offset/limit for very large content.",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "id": { "type": "integer" }, "offset": { "type": "integer" }, "limit": { "type": "integer" } }, "required": ["path", "id"] }),
            handler: tool_fetch_content,
        },
        ToolSpec {
            name: "get_session_guide",
            description: "A prioritized, size-budgeted summary of one session (active task, files modified, decisions, unresolved errors, git ops, external references, secret-exposure warnings) — for orienting quickly, unlike get_session's full unbounded dump. Same data Claude Code's SessionStart hook injects automatically after a compaction/resume, exposed here so an agent can pull it on demand too.",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "session_id": { "type": "string" } }, "required": ["path", "session_id"] }),
            handler: tool_get_session_guide,
        },
        ToolSpec {
            name: "get_session",
            description: "Returns the correlated cross-tool activity feed for one session_id in a repo — every scan_repo/add_note/ingest_notes/explain_symbol call that was made with that same session_id, oldest first. Empty if session_id was never passed to any write tool for this repo.",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "session_id": { "type": "string" } }, "required": ["path", "session_id"] }),
            handler: tool_get_session,
        },
        ToolSpec {
            name: "search_sessions",
            description: "Searches this repo's past sessions (H8d): prompts, tool activity, decisions and errors the hooks recorded, full-text, no LLM. The mode follows the arguments. With `query`: the events whose text holds every word, best match first (up to `limit`, default 20). With `session_id` and `event_id` (from a hit): that event with the `window` events before and after it (default 5). With `session_id` alone: the whole session, as get_session. Eval sessions are left out. Text is stored redacted.",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || json!({ "type": "object", "properties": {
                "path": { "type": "string" },
                "query": { "type": "string", "description": "Words that must all appear" },
                "session_id": { "type": "string", "description": "A session to read, whole or around event_id" },
                "event_id": { "type": "integer", "description": "An event id from a hit; needs session_id" },
                "window": { "type": "integer", "description": "Events either side of event_id (default 5, at most 50)" },
                "limit": { "type": "integer", "description": "Most hits returned (default 20, at most 100)" }
            }, "required": ["path"] }),
            handler: tool_search_sessions,
        },
        ToolSpec {
            name: "end_session",
            description: "Signals that an agent session is done (Initiative 5, CLS-inspired retrieval plan) and triggers embedding consolidation: trains a small per-repo projection head on top of the frozen base embeddings, using this repo's own plasticity-shaped Affects/References edges as a replay buffer, and promotes it only if it doesn't regress retrieval quality against whatever's currently active. Requires session_id to have been passed to at least one earlier write tool call in this repo (scan_repo/add_note/ingest_notes/explain_symbol) — otherwise there's no recorded activity to confirm consolidation is warranted. No-ops gracefully (never errors) if there isn't enough plasticity signal yet. Real, if modest, CPU cost — call once at the natural end of a work session, not after every tool call.",
            access: AccessMode::Full,
            annotations: ToolAnnotations { read_only_hint: false, destructive_hint: false, idempotent_hint: false, open_world_hint: false },
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "session_id": { "type": "string" } }, "required": ["path", "session_id"] }),
            handler: tool_end_session,
        },
        ToolSpec {
            name: "hand_off_session",
            description: "Hands this session's work to another agent (H4): freezes the session guide, adds the rejected approaches, constraints and blockers when an LLM key is set, and returns a receipt (receipt_id, content_hash) the incoming agent presents at its session start. From then on the session is denied, so the task has one writer: in the checkout that handed off, the hook denies every tool call of the session, AgentOps MCP tools included, except the Bash command `agentops handoff --cancel`; elsewhere, AgentOps write tools called with this session's id are denied. Its session end still runs. Refused if the session is already handed off or has no recorded activity. to_agent and from_agent are claude-code or codex; from_agent defaults to this client.",
            access: AccessMode::Full,
            annotations: ToolAnnotations { read_only_hint: false, destructive_hint: false, idempotent_hint: false, open_world_hint: false },
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "session_id": { "type": "string" }, "to_agent": { "type": "string", "enum": ["claude-code", "codex"] }, "from_agent": { "type": "string", "enum": ["claude-code", "codex"] }, "reason": { "type": "string" } }, "required": ["path", "session_id", "to_agent"] }),
            handler: tool_hand_off_session,
        },
        ToolSpec {
            name: "report_usage",
            description: "Fallback for agents with no local session transcript (e.g. Cursor, Codex): records this session's token usage as an agent-estimated report, shown on the usage dashboard labelled as estimated. Claude Code sessions are reported automatically from their transcript -- do not call this from Claude Code. Never overwrites a transcript-based report for the same session_id.",
            access: AccessMode::Full,
            annotations: WRITE_IDEMPOTENT,
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "session_id": { "type": "string" },
                        "agent": { "type": "string", "description": "Which coding agent, e.g. 'cursor'." },
                        "calls": { "type": "integer" },
                        "output_tokens": { "type": "integer" },
                        "total_context_tokens": { "type": "integer", "description": "Sum of the context sent across all model calls." },
                        "peak_context": { "type": "integer", "description": "Largest single call's context." },
                        "categories": { "type": "object", "additionalProperties": { "type": "integer" }, "description": "Optional: category name -> tokens." },
                    },
                    "required": ["path", "session_id", "agent"],
                })
            },
            handler: tool_report_usage,
        },
        ToolSpec {
            name: "create_task",
            description: "Creates a native task owned by AgentOps (not synced to Linear). Pass session_id to correlate future scan_repo/add_note/etc. calls into this task's activity feed via get_task_activity.",
            access: AccessMode::Full,
            annotations: WRITE_IDEMPOTENT,
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "title": { "type": "string" },
                        "description": { "type": "string" },
                        "priority": { "type": "string" },
                        "assignee": { "type": "string" },
                        "session_id": { "type": "string" },
                    },
                    "required": ["path", "title"],
                })
            },
            handler: tool_create_task,
        },
        ToolSpec {
            name: "list_tasks",
            description: "Lists every task (native or Linear-synced) recorded for a repo.",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] }),
            handler: tool_list_tasks,
        },
        ToolSpec {
            name: "update_task_status",
            description: "Moves a task to a new status (todo, in_progress, in_review, done, cancelled).",
            access: AccessMode::Full,
            annotations: WRITE_IDEMPOTENT,
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "task_id": { "type": "integer" },
                        "status": { "type": "string", "enum": ["todo", "in_progress", "in_review", "done", "cancelled"] },
                    },
                    "required": ["path", "task_id", "status"],
                })
            },
            handler: tool_update_task_status,
        },
        ToolSpec {
            name: "get_task_activity",
            description: "The task's built-in final-audit view: every session_events row correlated under the task's session_id (see create_task's session_id), oldest first. Empty if the task has no session_id or no activity was recorded under it.",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "task_id": { "type": "integer" } }, "required": ["path", "task_id"] }),
            handler: tool_get_task_activity,
        },
        ToolSpec {
            name: "list_plans",
            description: "Lists the plans stored for a repo (Super plan mode, ADR 0060): each plan's id and title, and each milestone's rev and whether it is approved.",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] }),
            handler: tool_list_plans,
        },
        ToolSpec {
            name: "get_plan",
            description: "One stored plan, whole: milestones, phases, contracts, status, results, approval (a milestone is approved while approved_rev equals rev) and each phase's git refs (base_sha, merge_approved_sha, merge_approved_by, merged_sha). With render: true, returns the Markdown an overseer presents through ExitPlanMode instead; its last line is the marker the approval gate reads, naming exactly the milestones and revs that accepting the plan approves. `milestones` limits the rendered text to those milestone ids. With merge_phase, head_sha and base_branch, returns the merge rendering of that in-review phase instead (ADR 0061): its base branch, base sha, the head sha to merge and its stored report verbatim, ending with the merge marker; accepting it through ExitPlanMode is the only way to approve the merge.",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "plan_id": { "type": "integer" },
                        "render": { "type": "boolean" },
                        "milestones": { "type": "array", "items": { "type": "integer" } },
                        "merge_phase": { "type": "integer", "description": "An in-review phase to render for merging." },
                        "head_sha": { "type": "string", "description": "With merge_phase: the phase branch's head, the full sha." },
                        "base_branch": { "type": "string", "description": "With merge_phase: the branch it merges into." },
                    },
                    "required": ["path", "plan_id"],
                })
            },
            handler: tool_get_plan,
        },
        ToolSpec {
            name: "create_plan",
            description: "Stores a new plan with its milestones and phases in one step (ADR 0060). Each phase has a contract: goal, decided, items, done_when [{item, proof}], owned_paths, forbidden_paths, depends_on, exposes, memory_ids, and risk (low, medium or high). A contract with no owned_paths, no done_when, no risk, a path that is absolute, outside the repo or in .context/ or .claude/, a path both owned and forbidden, or a memory id not in this repo is refused, and then nothing is written. Every milestone starts unapproved: only accepting the rendered plan through ExitPlanMode in a gated repo approves it.",
            access: AccessMode::Full,
            annotations: ToolAnnotations { read_only_hint: false, destructive_hint: false, idempotent_hint: false, open_world_hint: false },
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "title": { "type": "string" },
                        "goal": { "type": "string" },
                        "decided": { "type": "array", "items": { "type": "string" } },
                        "session_id": { "type": "string" },
                        "milestones": { "type": "array", "items": { "type": "object", "properties": { "title": { "type": "string" }, "goal": { "type": "string" }, "phases": { "type": "array", "items": { "type": "object", "properties": { "title": { "type": "string" }, "contract": { "type": "object" } }, "required": ["title", "contract"] } } }, "required": ["title"] } },
                    },
                    "required": ["path", "title"],
                })
            },
            handler: tool_create_plan,
        },
        ToolSpec {
            name: "update_plan",
            description: "Edits a stored plan: its title, goal or decided items (which unapproves every milestone), one milestone (`milestone`: {id, title, goal}; no id adds one at the end; an edit unapproves that milestone), and links decision notes (`link_decisions`: node ids).",
            access: AccessMode::Full,
            annotations: WRITE_IDEMPOTENT,
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "plan_id": { "type": "integer" },
                        "title": { "type": "string" },
                        "goal": { "type": "string" },
                        "decided": { "type": "array", "items": { "type": "string" } },
                        "milestone": { "type": "object", "properties": { "id": { "type": "integer" }, "title": { "type": "string" }, "goal": { "type": "string" } }, "required": ["title"] },
                        "link_decisions": { "type": "array", "items": { "type": "integer" } },
                    },
                    "required": ["path", "plan_id"],
                })
            },
            handler: tool_update_plan,
        },
        ToolSpec {
            name: "set_phase",
            description: "Adds a phase at the end of a milestone, or edits a phase's title and contract (with phase_id). Either unapproves the milestone. The contract is validated as in create_plan. Refused while the phase is running or in review.",
            access: AccessMode::Full,
            annotations: WRITE_IDEMPOTENT,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "milestone_id": { "type": "integer" }, "phase_id": { "type": "integer" }, "title": { "type": "string" }, "contract": { "type": "object" } }, "required": ["path", "milestone_id", "title", "contract"] }),
            handler: tool_set_phase,
        },
        ToolSpec {
            name: "set_phase_status",
            description: "Moves a phase: pending → running, running → in_review or failed, in_review → done, failed or running (sent back), failed → running. Every other move is refused. A move to running needs the milestone approved at its current rev, records base_sha (the base branch head the phase branch was cut from; pass the stored one again on a send-back) and clears any merge approval. in_review → done needs head_sha equal to the phase's stored merge approval (recorded only when the author accepts its merge rendering through ExitPlanMode) and merged_sha, the merge commit, which is recorded; send no `result` with it, since writing one clears the approval. `result` stores the phase's report (Markdown).",
            access: AccessMode::Full,
            annotations: WRITE_IDEMPOTENT,
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "phase_id": { "type": "integer" },
                        "status": { "type": "string", "enum": ["running", "in_review", "done", "failed"] },
                        "result": { "type": "string" },
                        "base_sha": { "type": "string", "description": "A move to running: the base branch head the phase branch was cut from (the full sha)." },
                        "head_sha": { "type": "string", "description": "in_review → done: the merged branch head, which must equal the stored merge approval." },
                        "merged_sha": { "type": "string", "description": "in_review → done: the merge commit's sha." },
                    },
                    "required": ["path", "phase_id", "status"],
                })
            },
            handler: tool_set_phase_status,
        },
        ToolSpec {
            name: "init_agents_md",
            description: "Writes (or refreshes) AGENTS.md for this repo with a resolved NOTES_PATH, and ensures .gitignore excludes generated scan output. Lets an agent bootstrap the write-back protocol for itself over MCP, without needing shell access to the CLI's `install` command.",
            access: AccessMode::Full,
            annotations: WRITE_IDEMPOTENT,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" }, "notes_path": { "type": "string" } }, "required": ["path"] }),
            handler: tool_init_agents_md,
        },
        ToolSpec {
            name: "generate_docs",
            description: "Renders this repo's onboarding/engineering doc (repo-map.md) from the indexed graph — stats, a ranked file/symbol map, and every gotcha/decision with the symbol it affects. Requires the repo to have been scanned already.",
            access: AccessMode::Full,
            annotations: WRITE_IDEMPOTENT,
            input_schema: || json!({ "type": "object", "properties": { "path": { "type": "string" } }, "required": ["path"] }),
            handler: tool_generate_docs,
        },
        ToolSpec {
            name: "persist_blueprint_doc",
            description: "Merges one of the project-blueprint skill's 8 planning docs (PRD, Design Brief, Architecture, AI Agents Guide, Data Design, Technical Requirements, Security Guide, App Flow) into the repo's Documentation Viewer page, as plain-language prose plus a snapshot of an already-written add_note note (call add_note first with the ADR-style content, then this tool with the same note_title). Requires the repo to have been scanned already.",
            // `Advisor`, same reasoning as `add_note` — this grows the
            // documented knowledge base, it doesn't rescan or call a paid
            // API.
            access: AccessMode::Advisor,
            annotations: WRITE_IDEMPOTENT,
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "doc_id": { "type": "string", "enum": ["prd", "design_brief", "architecture", "ai_agents_guide", "data_design", "technical_requirements", "security_guide", "app_flow"] },
                        "title": { "type": "string" },
                        "markdown": { "type": "string" },
                        "note_title": { "type": "string", "description": "Must match the title of a note already written via add_note." },
                        "note_type": { "type": "string", "enum": ["knowledge", "decision"], "description": "Defaults to knowledge — picks which kind of note note_title resolves against." },
                        "session_id": { "type": "string" },
                    },
                    "required": ["path", "doc_id", "title", "markdown", "note_title"],
                })
            },
            handler: tool_persist_blueprint_doc,
        },
        ToolSpec {
            // Renamed from `semantic_search` — collides with
            // `agentops-heavy-mcp`'s own `semantic_search` tool (a
            // genuinely different backend: Qdrant-backed, requires
            // `semantic_index` to have run first) once both tool tables
            // are merged into one dispatcher. Heavy's keeps the shorter
            // name, consistent with the REST-layer precedent (heavy's
            // meaning wins the clean path on a collision).
            name: "local_semantic_search",
            description: "Dense-vector search over whatever symbols/gotchas/decisions/notes have been embedded (see scan_repo/add_note/ingest_notes's with_embeddings flag) — complements get_symbol's exact-name lookup with 'find something like this' search. Only returns hits among nodes that were actually embedded; nothing is embedded by default. Set mode to 'hybrid' to fuse in lexical (keyword/BM25) and exact-name-match signals too — no embedding required for a node to be found via those signals, and a literal function-name query reliably surfaces it even when nothing was ever embedded. With mode 'hybrid', set graph_expand to also spread activation from the fused top hits across Affects/References edges (Personalized PageRank) so graph-connected results can outrank a purely textual/semantic match — off by default. Set mode to 'gist_then_detail' for two-tier retrieval: first matches the repo's generated documentation sections (the compressed 'gist' of a module/repo), then searches only the symbols/gotchas/decisions those matched sections actually cover — sharper results for a broad/module-level query, at the cost of ignoring kind filtering and anything outside a matched section's coverage (falls back to an unscoped search if no section matches). Each hit starts with its node id (`#123`) for fetch_content (and, for a symbol, related_context).",
            access: AccessMode::Advisor,
            annotations: READ_ONLY,
            input_schema: || {
                json!({
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "query": { "type": "string" },
                        "top_k": { "type": "integer" },
                        "kind": { "type": "string", "enum": ["symbol", "file", "gotcha", "decision", "note", "definition", "doc_section", "tool_output"] },
                        "mode": { "type": "string", "enum": ["dense", "hybrid", "gist_then_detail"] },
                        "graph_expand": { "type": "boolean" },
                    },
                    "required": ["path", "query"],
                })
            },
            handler: tool_semantic_search,
        },
    ]
}

pub fn list_tools(mode: AccessMode) -> Vec<ToolDefinition> {
    tool_specs()
        .into_iter()
        .filter(|s| mode == AccessMode::Full || s.access == AccessMode::Advisor)
        .map(|s| ToolDefinition { name: s.name, description: s.description, input_schema: (s.input_schema)(), annotations: s.annotations })
        .collect()
}

pub fn call_tool(mode: AccessMode, name: &str, args: &Value) -> Result<CallToolResult, String> {
    let specs = tool_specs();
    let Some(spec) = specs.iter().find(|s| s.name == name) else {
        return Err(format!("unknown tool '{name}'"));
    };
    // Defensive backstop, same reasoning `main` documented for its
    // equivalent re-check: `list_tools` already omits Full-only tools from
    // Advisor's listing structurally, but a client that calls a tool it was
    // never shown must still be refused here, not just left unlisted.
    if mode == AccessMode::Advisor && spec.access == AccessMode::Full {
        return Ok(CallToolResult::error(format!("tool '{name}' requires Full access mode")));
    }
    // A session that handed its task off (H4): its write tools are denied
    // when the call carries its session_id. A call without one can't be
    // tied to it, so this layer only backs up the hook (doc 07). Ending
    // it, reporting its usage and handing off again stay open.
    if !spec.annotations.read_only_hint && !["end_session", "report_usage", "hand_off_session"].contains(&name) {
        if let (Some(session), Ok((store, repo))) = (get_str(args, "session_id"), repo_context(args)) {
            if let Some(reason) = crate::handoff::refusal(store.as_ref(), &repo, session, crate::handoff::Layer::Mcp).map_err(|e| format!("{e:#}"))? {
                return Ok(CallToolResult::error(reason));
            }
        }
    }

    Ok(match (spec.handler)(args) {
        Ok(text) => CallToolResult::success(text),
        // `{e:#}` (anyhow's alternate Display), not `{e}` -- plain `{}`
        // only shows the outermost error's own message, which for a
        // `tokio_postgres::Error` wrapping `Kind::Db` is literally just
        // the four-word string "db error" with no detail at all (that
        // crate's own `Display` impl for the error *kind*, not the
        // underlying `DbError` payload, which only surfaces via the
        // `source()` chain). `{:#}` walks the whole chain, showing every
        // `.context(...)` layer down to the real cause. Caught live: a
        // genuine Postgres-side failure was completely invisible behind
        // "db error" with nothing to actually debug from.
        Err(e) => CallToolResult::error(format!("{e:#}")),
    })
}

fn get_str<'a>(args: &'a Value, key: &str) -> Option<&'a str> {
    args.get(key).and_then(|v| v.as_str())
}

fn get_bool(args: &Value, key: &str) -> bool {
    args.get(key).and_then(|v| v.as_bool()).unwrap_or(false)
}

/// The per-call truncation budget for content that flows through
/// `budget::cap` — `max_chars` in `args` overrides the shared default.
fn max_chars(args: &Value) -> usize {
    args.get("max_chars").and_then(|v| v.as_u64()).map(|n| n as usize).unwrap_or(crate::budget::DEFAULT_CHAR_BUDGET)
}

fn repo_context(args: &Value) -> anyhow::Result<(Box<dyn GraphStore>, String)> {
    let path_str = get_str(args, "path").ok_or_else(|| anyhow::anyhow!("missing required 'path'"))?;
    let path = Path::new(path_str);
    let store = crate::store::open_store(path)?;
    Ok((store, repo_name(path)))
}

/// AgentOps's MCP server is now registered once, globally, for every repo
/// on the machine (no per-repo `connect` step marks a repo as "known"
/// anymore) — so a repo an agent has never `scan_repo`'d against looks
/// identical to one that's genuinely empty: `open_store` silently
/// auto-creates an empty `.context/graph.db` either way. Read tools that
/// would otherwise return a bare "nothing found" call this to distinguish
/// the two and nudge the agent toward `scan_repo` instead of concluding
/// there's just nothing to know yet.
fn never_scanned_hint(store: &dyn GraphStore, repo: &str) -> anyhow::Result<Option<&'static str>> {
    Ok(if store.latest_scan(repo)?.is_none() { Some(" (this repo has never been scanned — call scan_repo first, then retry)") } else { None })
}

/// Module 6/8 (cross-tool session correlation + knowledge-reuse tracking):
/// every write tool that accepts an optional `session_id` calls this after
/// its own write succeeds, tagged `event_kind: "activity"`; a read tool
/// that actually returned an existing node calls it tagged `event_kind:
/// "hit"` with that node's id. A missing/absent `session_id` is a normal,
/// expected case (most callers don't correlate sessions) — a silent no-op,
/// not an error. Deliberately one helper for both kinds, not two — a
/// prior project's near-identical usage-logging feature let its "activity"
/// and "hit" recording paths diverge into separate helpers with different
/// call signatures, which caused duplicate logging calls and type
/// conflicts; collapsing into one signature here avoids that class of bug
/// entirely rather than fixing it after the fact.
/// Session id a `"hit"` is filed under when the call carried none. Agents
/// (Claude Code included) rarely pass `session_id`, and gating hits on it
/// left the dashboard's "Knowledge hits" at 0 despite real use. Other event
/// kinds feed per-session activity feeds, so they still require a real id.
pub const UNATTRIBUTED_SESSION: &str = "unattributed";

fn maybe_record_session_event(path: &Path, args: &Value, tool_name: &str, description: &str, node_id: Option<i64>, event_kind: &str) -> anyhow::Result<()> {
    let session_id = get_str(args, "session_id").or((event_kind == "hit").then_some(UNATTRIBUTED_SESSION));
    if let Some(session_id) = session_id {
        let store = crate::store::open_store(path)?;
        store.record_session_event(&repo_name(path), session_id, tool_name, description, node_id, event_kind)?;
    }
    Ok(())
}

fn tool_status(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    match store.latest_scan(&repo)? {
        Some(scan) => {
            let mut out = format!(
                "repo: {repo}\nlast scan: {}\nfiles: +{} ~{} -{}\nsymbols: +{} ~{} -{}",
                scan.started_at, scan.files_added, scan.files_changed, scan.files_removed, scan.symbols_added, scan.symbols_changed, scan.symbols_removed
            );
            out.push_str(&render_repo_state_section(store.as_ref(), &repo)?);
            out.push_str(&crate::lifecycle::status_lines(store.as_ref(), &repo)?);
            Ok(out)
        }
        None => Ok(format!("repo: {repo}\nno scans recorded yet — call scan_repo first{}", crate::lifecycle::status_lines(store.as_ref(), &repo)?)),
    }
}

/// `get_repo_state` returning `None` is a real, expected state (a repo
/// scanned before this feature existed, or one with zero gotchas/decisions
/// ever recorded) — omit the section entirely rather than erroring or
/// printing an empty one.
fn render_repo_state_section(store: &dyn GraphStore, repo: &str) -> anyhow::Result<String> {
    let Some(state) = store.get_repo_state(repo)? else {
        return Ok(String::new());
    };
    if state.top_gotcha_ids.is_empty() && state.top_decision_ids.is_empty() {
        return Ok(String::new());
    }

    let names = |ids: &[i64]| -> anyhow::Result<Vec<String>> {
        let mut out = Vec::with_capacity(ids.len());
        for &id in ids {
            if let Some(node) = store.get_node(repo, id)? {
                out.push(node.name.unwrap_or_else(|| "(untitled)".to_string()));
            }
        }
        Ok(out)
    };

    let mut out = String::new();
    if !state.top_gotcha_ids.is_empty() {
        out.push_str(&format!("\ntop gotchas: {}", names(&state.top_gotcha_ids)?.join(", ")));
    }
    if !state.top_decision_ids.is_empty() {
        out.push_str(&format!("\ntop decisions: {}", names(&state.top_decision_ids)?.join(", ")));
    }
    Ok(out)
}

fn tool_list_gotchas(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let mut gotchas = store.nodes_by_kind(&repo, NodeKind::Gotcha)?;
    if gotchas.is_empty() {
        let hint = never_scanned_hint(store.as_ref(), &repo)?.unwrap_or_default();
        return Ok(format!("No gotchas recorded.{hint}"));
    }
    // Filtered in Rust over the already-loaded list rather than through
    // `search_lexical`, so both stores behave the same: SQLite FTS ORs a
    // multi-word query while Postgres ANDs it.
    let query = get_str(args, "query").map(str::trim).filter(|q| !q.is_empty());
    let tag = get_str(args, "tag").map(str::trim).filter(|t| !t.is_empty());
    let prominence = get_str(args, "prominence").map(str::trim).filter(|p| !p.is_empty());
    if prominence.is_some_and(|p| !["full", "pinned", "reduced", "needs_review"].contains(&p)) {
        anyhow::bail!("invalid prominence {prominence:?} (expected full, pinned, reduced or needs_review)");
    }
    if query.is_some() || tag.is_some() || prominence.is_some() {
        let words: Vec<String> = query.map(|q| q.split_whitespace().map(str::to_lowercase).collect()).unwrap_or_default();
        gotchas.retain(|n| {
            let content = n.content.as_deref().unwrap_or("");
            let haystack = format!("{} {}", n.name.as_deref().unwrap_or(""), content).to_lowercase();
            words.iter().all(|w| haystack.contains(w.as_str())) && tag.is_none_or(|t| agentops_notes::tags_of(content).iter().any(|have| have.eq_ignore_ascii_case(t))) && prominence.is_none_or(|p| n.prominence.as_db_str() == p)
        });
        if gotchas.is_empty() {
            return Ok("No gotchas match.".to_string());
        }
    }
    // Full-prominence first -- every gotcha is still listed (this is
    // permanent knowledge, never hidden), just ranked so a curated-down
    // one doesn't dominate an agent's attention over ones nobody's
    // demoted.
    gotchas.sort_by_key(|n| agentops_graph::prominence_label(n.prominence).is_some());
    let rendered = gotchas
        .iter()
        .map(|n| {
            let reduced = agentops_graph::prominence_label(n.prominence).map(|label| format!(" ⚠ {label} — {}", n.curation_reason.as_deref().unwrap_or("no reason recorded"))).unwrap_or_default();
            format!("- {} (node {}){reduced}", n.name.as_deref().unwrap_or("(untitled)"), n.id)
        })
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(path_str) = get_str(args, "path") {
        // Already compact (title+id, no body) by construction -- this
        // tool has no detail/compact toggle, so the only cost-accounting
        // metadata worth recording is what actually went out, not a
        // deferred/saved estimate the way related_context's compact mode
        // has.
        maybe_record_session_event(Path::new(path_str), args, "list_gotchas", &format!("listed {} gotcha(s), {} byte(s)", gotchas.len(), rendered.len()), None, "hit")?;
    }
    Ok(rendered)
}

fn tool_get_symbol(args: &Value) -> anyhow::Result<String> {
    use agentops_graph::EdgeRelation;

    let (store, repo) = repo_context(args)?;
    let name = get_str(args, "name").ok_or_else(|| anyhow::anyhow!("missing required 'name'"))?;
    let file = get_str(args, "file").map(Path::new);
    let id = match agentops_llm::find_symbol_by_name(store.as_ref(), &repo, name, file) {
        Ok(id) => id,
        Err(e) => {
            let hint = never_scanned_hint(store.as_ref(), &repo)?.unwrap_or_default();
            anyhow::bail!("{e}{hint}");
        }
    };
    let node = store.get_node(&repo, id)?.ok_or_else(|| anyhow::anyhow!("symbol resolved but node #{id} not found"))?;
    if let Some(path_str) = get_str(args, "path") {
        maybe_record_session_event(Path::new(path_str), args, "get_symbol", &format!("looked up symbol {name}"), Some(id), "hit")?;
    }

    let capped_content = crate::budget::cap(node.content.as_deref().unwrap_or(""), max_chars(args), id);
    let mut out = format!(
        "{} ({}) — {}:{}-{}\n\n{}",
        node.name.as_deref().unwrap_or(name),
        "symbol",
        node.path.as_deref().unwrap_or("?"),
        node.start_line.unwrap_or(0),
        node.end_line.unwrap_or(0),
        capped_content.text
    );

    // Codebrain-2's payoff: a gotcha/decision recorded against this exact
    // symbol should resurface right here, where an agent is actually about
    // to touch the code — not just in the full generated repo-map doc.
    let affecting: Vec<_> = store.edges_to(&repo, id)?.into_iter().filter(|e| e.relation == EdgeRelation::Affects).collect();
    // Resolved once (not once for scoring, again for rendering) into a
    // lookup both the sort and the render loop below share.
    let notes_by_src: std::collections::HashMap<i64, agentops_graph::Node> = affecting.iter().filter_map(|e| store.get_node(&repo, e.src_id).ok().flatten().map(|n| (e.src_id, n))).collect();
    let mut affecting = affecting;
    // Most-relevant first — reinforced, recently-matched gotchas/decisions
    // outrank ones nobody's confirmed still apply; a curated-down note is
    // further damped so it doesn't outrank an un-curated one on weight alone.
    affecting.sort_by(|a, b| {
        let dampen = |edge: &agentops_graph::Edge| notes_by_src.get(&edge.src_id).map(|n| agentops_graph::prominence_rank_multiplier(n.prominence)).unwrap_or(1.0);
        let score_a = agentops_graph::effective_weight(a.weight, agentops_graph::age_days(&a.updated_at)) * dampen(a);
        let score_b = agentops_graph::effective_weight(b.weight, agentops_graph::age_days(&b.updated_at)) * dampen(b);
        score_b.partial_cmp(&score_a).unwrap_or(std::cmp::Ordering::Equal)
    });
    if !affecting.is_empty() {
        // Hallucination-prevention (bi-temporal versioning's actual payoff,
        // not optional — see module-2's design doc): a gotcha/decision is
        // only trustworthy if the symbol hasn't changed since it was last
        // confirmed relevant. `edge.updated_at` is bumped every time
        // `connect_many` re-matches/reinforces this note against this
        // symbol (including on every rescan) — if the symbol has a version
        // whose `valid_from` is *newer* than that, the code changed after
        // the note was last confirmed, and the note might be stale. Plain
        // string comparison is safe here: both timestamps always come from
        // the same backend in the same format within one comparison.
        let symbol_history = store.node_history(id)?;
        let is_possibly_stale = |edge_updated_at: &str| symbol_history.iter().any(|v| v.valid_from.as_str() > edge_updated_at);

        let mut gotchas = Vec::new();
        let mut decisions = Vec::new();
        for edge in &affecting {
            if let Some(note) = notes_by_src.get(&edge.src_id) {
                let staleness = if is_possibly_stale(&edge.updated_at) { " ⚠ possibly stale — this symbol changed since this note was last confirmed relevant" } else { "" };
                let reduced = agentops_graph::prominence_label(note.prominence).map(|label| format!(" ⚠ {label} — {}", note.curation_reason.as_deref().unwrap_or("no reason recorded"))).unwrap_or_default();
                let capped_note = crate::budget::cap(note.content.as_deref().unwrap_or(""), max_chars(args), edge.src_id);
                let entry = format!("- {}: {}{}{}", note.name.as_deref().unwrap_or("(untitled)"), capped_note.text, staleness, reduced);
                match note.kind {
                    NodeKind::Gotcha => gotchas.push(entry),
                    NodeKind::Decision => decisions.push(entry),
                    _ => {}
                }
            }
        }
        if !gotchas.is_empty() {
            out.push_str(&format!("\n\n## Known gotchas affecting this symbol\n\n{}", gotchas.join("\n")));
        }
        if !decisions.is_empty() {
            out.push_str(&format!("\n\n## Decisions affecting this symbol\n\n{}", decisions.join("\n")));
        }
    }

    Ok(out)
}

/// Composes `budget::compress_json` with persistence for whatever it drops,
/// so a caller gets back JSON that stays fully reversible via the existing
/// `fetch_content` tool, dropped items included — `compress_json` itself
/// has no `GraphStore` dependency (see its own doc comment), so this is
/// where that gap closes: each dropped item is stored as a `NodeKind::
/// ToolOutput` node (the exact mechanism `agentops-cli::hook_capture`
/// already uses for over-budget tool output -- reused here rather than
/// inventing a second ad-hoc-content scheme, resolving the open design
/// question the plan for this work originally flagged), and the compressed
/// value gets one `fetch_content`-pointing note per dropped item instead of
/// `compress_json`'s own generic drop-count marker.
///
/// **Does not itself guarantee the result fits `budget`**: `compress_json`
/// always preserves every error-keyword/rare-value item regardless of
/// budget (by design — a preserved item is never worth dropping just to
/// hit a size target), so the output can exceed `budget` when those alone
/// are large. Callers that need a hard size ceiling must still run the
/// result through `cap`/`cap_sections` afterward; this function only adds
/// *content-aware* compression ahead of that existing floor, it doesn't
/// replace it.
///
/// Not yet called from any live tool handler -- staged infrastructure,
/// exercised directly by its own tests rather than wired into a specific
/// `tool_*` function yet. Choosing which existing JSON-array-shaped tool
/// response(s) should actually route through this (vs. today's plain
/// `cap`/`cap_sections`) is real follow-up work, not done in this pass --
/// `#[allow(dead_code)]` below is deliberate, not an oversight.
#[allow(dead_code)]
fn compress_json_then_cap(store: &dyn GraphStore, repo: &str, value: &Value, budget: usize) -> anyhow::Result<Value> {
    let compressed = crate::budget::compress_json(value, budget);
    if compressed.dropped.is_empty() {
        return Ok(compressed.value);
    }

    let mut fetch_notes = Vec::with_capacity(compressed.dropped.len());
    for (idx, original_json) in &compressed.dropped {
        let node_id = store.add_node(NewNode {
            kind: NodeKind::ToolOutput,
            repo: repo.to_string(),
            path: Some(format!("tool_output:compressed:{}", crate::hooks::now_nanos())),
            name: None,
            container: None,
            start_line: None,
            end_line: None,
            content: Some(original_json.clone()),
        })?;
        fetch_notes.push(json!({ "dropped_item_index": idx, "fetch_content_id": node_id }));
    }

    // Replace `compress_json`'s own generic `_compressed_items_dropped`
    // marker with the real per-item fetch pointers. The marker is always
    // the array's last element when anything was dropped, per `compress_
    // json`'s own current implementation — but that's an invariant of its
    // implementation, not its public contract, so don't blindly `pop()`
    // and trust it: only remove the last element if it's actually shaped
    // like that marker. A future `compress_json` change that broke this
    // invariant would otherwise silently replace a real data item with the
    // marker instead of the marker itself — corrupting the response with
    // no error raised anywhere.
    let mut items = compressed.value.as_array().cloned().unwrap_or_default();
    let last_is_marker = items.last().and_then(|v| v.as_object()).is_some_and(|o| o.contains_key("_compressed_items_dropped"));
    if last_is_marker {
        items.pop();
    }
    items.push(json!({ "_compressed_items_dropped": fetch_notes }));
    Ok(Value::Array(items))
}

/// Companion to `budget::cap` — every truncated tool response points here by
/// id so an agent can retrieve what was cut off, instead of the response
/// simply being unbounded to begin with.
fn tool_fetch_content(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let id = args.get("id").and_then(|v| v.as_i64()).ok_or_else(|| anyhow::anyhow!("missing required 'id'"))?;
    let node = store.get_node(&repo, id)?.ok_or_else(|| anyhow::anyhow!("node #{id} not found in repo {repo:?}"))?;
    let content = node.content.unwrap_or_default();

    let offset = args.get("offset").and_then(|v| v.as_u64()).unwrap_or(0) as usize;
    let limit = args.get("limit").and_then(|v| v.as_u64()).map(|n| n as usize);
    let chars: Vec<char> = content.chars().collect();
    let end = limit.map(|l| (offset + l).min(chars.len())).unwrap_or(chars.len());
    let slice: String = chars.get(offset.min(chars.len())..end.max(offset.min(chars.len()))).unwrap_or_default().iter().collect();
    Ok(slice)
}

fn tool_get_changelog(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let limit = args.get("limit").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
    let scans = store.list_scans(&repo)?;
    if scans.is_empty() {
        return Ok("No scans recorded.".to_string());
    }
    Ok(scans
        .into_iter()
        .take(limit)
        .map(|s| format!("{}: files +{}~{}-{} symbols +{}~{}-{}", s.started_at, s.files_added, s.files_changed, s.files_removed, s.symbols_added, s.symbols_changed, s.symbols_removed))
        .collect::<Vec<_>>()
        .join("\n"))
}

fn tool_scan_repo(args: &Value) -> anyhow::Result<String> {
    let path_str = get_str(args, "path").ok_or_else(|| anyhow::anyhow!("missing required 'path'"))?;
    let summary = crate::scan::scan_and_persist(Path::new(path_str), get_bool(args, "with_embeddings"))?;
    let description = format!(
        "scanned: {} files, {} symbols, {} dependency edges ({} files pruned, {} symbols pruned)",
        summary.files, summary.symbols, summary.dependency_edges, summary.pruned_files, summary.pruned_symbols
    );
    maybe_record_session_event(Path::new(path_str), args, "scan_repo", &description, None, "activity")?;
    Ok(format!(
        "Scanned {}: {} files, {} symbols, {} dependency edges ({} files pruned, {} symbols pruned)",
        path_str, summary.files, summary.symbols, summary.dependency_edges, summary.pruned_files, summary.pruned_symbols
    ))
}

/// `memory_class` and `class_until` from a tool call, `None` when no class
/// was given. An unknown class, a date that isn't `YYYY-MM-DD`, or a date
/// on anything but a temporal class is refused.
fn parse_memory_class_args(args: &Value) -> anyhow::Result<Option<(agentops_graph::MemoryClass, Option<String>)>> {
    use agentops_graph::MemoryClass;
    let until = get_str(args, "class_until").map(str::to_string);
    let Some(name) = get_str(args, "memory_class") else {
        anyhow::ensure!(until.is_none(), "class_until needs memory_class \"temporal\"");
        return Ok(None);
    };
    let class = MemoryClass::from_db_str(name);
    anyhow::ensure!(class.as_db_str() == name, "invalid memory_class '{name}', expected durable, progress, experimental or temporal");
    if let Some(date) = &until {
        anyhow::ensure!(class == MemoryClass::Temporal, "class_until only applies to a temporal memory");
        let b = date.as_bytes();
        anyhow::ensure!(b.len() == 10 && b[4] == b'-' && b[7] == b'-' && date.chars().filter(char::is_ascii_digit).count() == 8, "class_until must be YYYY-MM-DD, got '{date}'");
    }
    Ok(Some((class, until)))
}

fn tool_set_memory_class(args: &Value) -> anyhow::Result<String> {
    let path_str = get_str(args, "path").ok_or_else(|| anyhow::anyhow!("missing required 'path'"))?;
    let id = args.get("id").and_then(Value::as_i64).ok_or_else(|| anyhow::anyhow!("missing required 'id'"))?;
    let (class, until) = parse_memory_class_args(args)?.ok_or_else(|| anyhow::anyhow!("missing required 'memory_class'"))?;
    let store = crate::store::open_store(Path::new(path_str))?;
    let repo = crate::scan::repo_name(Path::new(path_str));
    let node = store.get_node(&repo, id)?.ok_or_else(|| anyhow::anyhow!("no node {id}"))?;
    anyhow::ensure!(agentops_graph::similarity::MEMORY_KINDS.contains(&node.kind), "only gotchas, decisions and notes have a class, not a {}", node.kind.as_db_str());
    store.set_memory_class(&repo, id, class, until.as_deref())?;
    Ok(format!("Node {id} is now {}{}.", class.as_db_str(), until.map(|u| format!(" until {u}")).unwrap_or_default()))
}

fn tool_review_repo(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let root = get_str(args, "path").map(Path::new);
    let offset = args.get("offset").and_then(Value::as_u64).unwrap_or(0) as usize;
    let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(50).clamp(1, 200) as usize;
    // Set by hosted /mcp from the signed-in user, never by the caller.
    let personal = match get_str(args, "personal_path").map(Path::new) {
        Some(p) => Some((crate::store::open_store(p)?, repo_name(p))),
        None => None,
    };
    crate::lifecycle::review(store.as_ref(), &repo, root, personal.as_ref().map(|(s, r)| (s.as_ref(), r.as_str())), offset, limit)
}

fn tool_review_changes(args: &Value) -> anyhow::Result<String> {
    use crate::review::{run_review, ReviewConfig, ReviewInput};
    let (store, repo) = repo_context(args)?;
    let diff = get_str(args, "diff").ok_or_else(|| anyhow::anyhow!("missing required 'diff'"))?;
    let files = match args.get("files") {
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| anyhow::anyhow!("files: {e}"))?,
        None => Default::default(),
    };
    let outlines = match args.get("outlines") {
        Some(v) => serde_json::from_value(v.clone()).map_err(|e| anyhow::anyhow!("outlines: {e}"))?,
        None => Default::default(),
    };
    let mut config = get_str(args, "path").map(|p| ReviewConfig::load(Path::new(p))).transpose()?.unwrap_or_default();
    if let Some(n) = args.get("per_symbol_cap").and_then(Value::as_u64) {
        config.per_symbol_cap = n as usize;
    }
    if let Some(n) = args.get("per_run_cap").and_then(Value::as_u64) {
        config.per_run_cap = n as usize;
    }
    if let Some(on) = args.get("similarity").and_then(Value::as_bool) {
        config.similarity = on;
    }
    config.validate()?;
    let embedder = agentops_embeddings::LocalEmbedder;
    let dismissed = crate::review::dismissed(store.as_ref(), &repo)?;
    let report = run_review(store.as_ref(), &repo, Some(&embedder as &dyn agentops_embeddings::Embedder), &ReviewInput { diff: diff.to_string(), files, outlines, created_before: get_str(args, "created_before").map(String::from), strict_dates: args.get("strict_dates").and_then(Value::as_bool).unwrap_or(false) }, &config, &dismissed)?;
    let mut summary = format!("{} attention finding(s) on {} touched symbol(s); {} cut by the caps, {} hidden as dismissed.", report.findings.len(), report.touched.len(), report.overflow, report.hidden);
    for f in &report.findings {
        summary.push_str(&format!("\n- [{}] {}:{} {} (fingerprint {})", f.category, f.path, f.line.unwrap_or(0), f.message, f.fingerprint));
    }
    for n in &report.notices {
        summary.push_str(&format!("\nNote: {n}"));
    }
    Ok(format!("{summary}\nresult: {}", serde_json::to_string(&report)?))
}

/// A relink run's links as text: grouped by note, at most `limit` lines.
fn relink_text(stale: &[agentops_notes::StaleLink], limit: usize, verb: &str) -> String {
    let notes: std::collections::BTreeSet<i64> = stale.iter().map(|l| l.note_id).collect();
    let mut out = format!("{} link(s) from {} note(s) {verb}.\n", stale.len(), notes.len());
    let mut sorted: Vec<&agentops_notes::StaleLink> = stale.iter().collect();
    sorted.sort_by(|a, b| (a.note.as_str(), a.symbol.as_str()).cmp(&(b.note.as_str(), b.symbol.as_str())));
    for l in sorted.iter().take(limit) {
        out.push_str(&format!("- \"{}\" -> {}\n", l.note, l.symbol));
    }
    if stale.len() > limit {
        out.push_str(&format!("... and {} more\n", stale.len() - limit));
    }
    out
}

fn tool_relink_report(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(200).clamp(1, 5000) as usize;
    let stale = agentops_notes::relink(store.as_ref(), &repo, false)?;
    Ok(format!("{}result: {}", relink_text(&stale, limit, "would be removed"), json!({ "count": stale.len() })))
}

fn tool_relink_apply(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let removed = agentops_notes::relink(store.as_ref(), &repo, true)?;
    Ok(format!("{}result: {}", relink_text(&removed, 50, "removed"), json!({ "removed": removed.len() })))
}

fn tool_review_stats(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let stats = crate::review::stats(store.as_ref(), &repo)?;
    Ok(format!("{}result: {}", crate::review::render_stats(&stats), serde_json::to_string(&stats)?))
}

fn tool_review_feedback(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let required = |key: &str| get_str(args, key).ok_or_else(|| anyhow::anyhow!("missing required '{key}'"));
    crate::review::record_feedback(store.as_ref(), &repo, required("fingerprint")?, required("state")?, get_str(args, "reason"), get_str(args, "category"))
}

fn tool_save_snippet(args: &Value) -> anyhow::Result<String> {
    use crate::snippet::{Snippet, SnippetFile};
    // Set by hosted /mcp from the signed-in user, never by the caller.
    let (Some(personal), Some(notes)) = (get_str(args, "personal_path"), get_str(args, "personal_notes_path")) else { anyhow::bail!("{}", crate::snippet::NEEDS_PERSONAL) };
    let (store, repo) = repo_context(args)?;
    let required = |key: &str| get_str(args, key).ok_or_else(|| anyhow::anyhow!("missing required '{key}'"));
    let lineage = crate::snippet::lineage_for(store.as_ref(), &repo, Path::new(required("path")?), required("symbol")?, required("file")?)?;
    let files: Vec<SnippetFile> = serde_json::from_value(args.get("files").cloned().unwrap_or(Value::Array(Vec::new()))).map_err(|e| anyhow::anyhow!("files: {e}"))?;
    let match_words: Vec<String> = serde_json::from_value(args.get("match_words").cloned().ok_or_else(|| anyhow::anyhow!("missing required 'match_words'"))?).map_err(|e| anyhow::anyhow!("match_words: {e}"))?;
    let snippet = Snippet { name: required("name")?.to_string(), description: required("description")?.to_string(), body: required("body")?.to_string(), files, lineage, match_words };
    let (id, saved) = crate::snippet::save(Path::new(personal), Path::new(notes), snippet, true)?;
    let l = &saved.lineage;
    let structured = json!({ "node_id": id, "name": saved.name, "version": l.version, "repo": l.repo, "commit": l.commit, "project_type": l.project_type });
    Ok(format!("Saved snippet {} v{} (node {id}) to your personal memories, from {} {} at commit {}. Install it with `agentops snippet install {}`.\nresult: {structured}", saved.name, l.version, l.repo, l.symbol, l.commit, saved.name))
}

/// The personal repo a snippet tool was pointed at; anything else is
/// refused.
fn personal_context(args: &Value) -> anyhow::Result<(Box<dyn GraphStore>, String)> {
    let (store, repo) = repo_context(args)?;
    anyhow::ensure!(crate::lifecycle::is_personal(&repo), "{}", crate::snippet::NEEDS_PERSONAL);
    Ok((store, repo))
}

fn tool_list_snippets(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = personal_context(args)?;
    let snippets = crate::snippet::live_snippets(store.as_ref(), &repo)?;
    let states = crate::snippet::lifecycles(store.as_ref(), &repo, &snippets)?;
    let Some(name) = get_str(args, "name") else { return Ok(crate::snippet::list_text(&snippets, &states)) };
    let s = snippets.iter().find(|s| s.snippet.name == name).ok_or_else(|| anyhow::anyhow!("no snippet named {name:?}"))?;
    let state = states.get(name).map(|l| match l.state {
        crate::snippet::UseState::Active => "active",
        crate::snippet::UseState::Stale => "stale",
        crate::snippet::UseState::Archived => "archived",
    });
    let structured = json!({ "node_id": s.id, "needs_review": s.prominence == agentops_graph::NodeProminence::NeedsReview, "curation_reason": s.curation_reason, "state": state, "snippet": s.snippet });
    let files: Vec<String> = s.snippet.files.iter().map(|f| format!("{}{}", f.path, if f.exec { " (executable)" } else { "" })).collect();
    Ok(format!("{}\n{}Files: {}\nresult: {structured}", s.snippet.skill_md(), crate::snippet::list_text(std::slice::from_ref(s), &states), files.join(", ")))
}

fn tool_record_snippet_check(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = personal_context(args)?;
    let name = get_str(args, "name").ok_or_else(|| anyhow::anyhow!("missing required 'name'"))?;
    let passed = args.get("passed").and_then(Value::as_bool).ok_or_else(|| anyhow::anyhow!("missing required 'passed'"))?;
    crate::snippet::record_check(store.as_ref(), &repo, name, passed, get_str(args, "output").unwrap_or(""))
}

/// `path` is the repo the install ran in; the snippet lives in the
/// caller's personal memories, whose checkout hosted /mcp passes as
/// `personal_path` (never the caller), as for `save_snippet`.
fn tool_record_snippet_install(args: &Value) -> anyhow::Result<String> {
    let Some(personal) = get_str(args, "personal_path") else { anyhow::bail!("{}", crate::snippet::NEEDS_PERSONAL) };
    let (_, from_repo) = repo_context(args)?;
    let name = get_str(args, "name").ok_or_else(|| anyhow::anyhow!("missing required 'name'"))?;
    let store = crate::store::open_store(Path::new(personal))?;
    crate::snippet::record_install(store.as_ref(), &crate::scan::repo_name(Path::new(personal)), name, &from_repo)
}

fn tool_set_repo_lifecycle(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let state_str = get_str(args, "state").ok_or_else(|| anyhow::anyhow!("missing required 'state'"))?;
    let state = agentops_graph::RepoLifecycle::from_db_str(state_str).ok_or_else(|| anyhow::anyhow!("state {state_str:?}: expected active, sunset, deprecated or archived"))?;
    crate::lifecycle::set(store.as_ref(), &repo, state, get_str(args, "reason"))
}

/// `applies_to` from a tool call, each host `normalize_host`d; `None` when
/// absent. Errors on anything but a list of strings.
fn parse_scope_args(args: &Value) -> anyhow::Result<Option<Vec<String>>> {
    let Some(value) = args.get("applies_to") else { return Ok(None) };
    let list = value.as_array().ok_or_else(|| anyhow::anyhow!("applies_to must be a list of hostnames"))?;
    let mut hosts = Vec::new();
    for item in list {
        let raw = item.as_str().ok_or_else(|| anyhow::anyhow!("applies_to must be a list of hostnames"))?;
        if let Some(host) = crate::hooks::normalize_host(raw) {
            if !hosts.contains(&host) {
                hosts.push(host);
            }
        }
    }
    Ok(Some(hosts))
}

fn tool_set_memory_scope(args: &Value) -> anyhow::Result<String> {
    let path_str = get_str(args, "path").ok_or_else(|| anyhow::anyhow!("missing required 'path'"))?;
    let id = args.get("id").and_then(Value::as_i64).ok_or_else(|| anyhow::anyhow!("missing required 'id'"))?;
    let hosts = parse_scope_args(args)?.ok_or_else(|| anyhow::anyhow!("missing required 'applies_to'"))?;
    let store = crate::store::open_store(Path::new(path_str))?;
    let repo = crate::scan::repo_name(Path::new(path_str));
    let node = store.get_node(&repo, id)?.ok_or_else(|| anyhow::anyhow!("no node {id}"))?;
    anyhow::ensure!(agentops_graph::similarity::MEMORY_KINDS.contains(&node.kind), "only gotchas, decisions and notes have a scope, not a {}", node.kind.as_db_str());
    store.set_memory_scope(&repo, id, Some(&hosts))?;
    Ok(if hosts.is_empty() { format!("Node {id} applies everywhere.") } else { format!("Node {id} applies to {}.", hosts.join(", ")) })
}

fn tool_add_note(args: &Value) -> anyhow::Result<String> {
    // The hosted server routes `personal: true` to the user's personal
    // connection before this runs; locally there is none.
    anyhow::ensure!(!get_bool(args, "personal"), "personal memories need a hosted server (agentops connect --remote): in local mode every memory belongs to the repo");
    let path_str = get_str(args, "path").ok_or_else(|| anyhow::anyhow!("missing required 'path'"))?;
    let title = get_str(args, "title").ok_or_else(|| anyhow::anyhow!("missing required 'title'"))?;
    let body = get_str(args, "body").ok_or_else(|| anyhow::anyhow!("missing required 'body'"))?;
    let note_type_str = get_str(args, "note_type");
    let tags: Vec<String> = args.get("tags").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(|v| v.as_str().map(String::from)).collect()).unwrap_or_default();
    let explicit_notes_path = get_str(args, "notes_path").map(PathBuf::from);

    let note_type = match note_type_str {
        Some("gotcha") => Some(agentops_notes::NoteType::Gotcha),
        Some("decision") => Some(agentops_notes::NoteType::Decision),
        Some("knowledge") => Some(agentops_notes::NoteType::Knowledge),
        None => None,
        Some(other) => anyhow::bail!("invalid note_type '{other}', expected gotcha, decision, or knowledge"),
    };

    // Checked before anything is written, so a bad class writes nothing.
    let explicit_class = parse_memory_class_args(args)?;
    let scope = parse_scope_args(args)?;
    let supersedes: Vec<i64> = args.get("supersedes").and_then(|v| v.as_array()).map(|a| a.iter().filter_map(Value::as_i64).collect()).unwrap_or_default();

    let mode = if get_bool(args, "dry_run") {
        crate::notes::AddMode::DryRun
    } else if get_bool(args, "skip_duplicates") {
        crate::notes::AddMode::WriteUnlessDuplicate
    } else {
        crate::notes::AddMode::Write
    };
    let result = crate::notes::add_note_with(Path::new(path_str), title, body, note_type, &tags, explicit_notes_path.as_deref(), get_bool(args, "with_embeddings"), mode)?;
    let title = result.title.as_str();
    let type_str = match result.note_type {
        agentops_notes::NoteType::Gotcha => "gotcha",
        agentops_notes::NoteType::Decision => "decision",
        agentops_notes::NoteType::Knowledge => "knowledge",
        agentops_notes::NoteType::Context => "context",
    };
    // Decisions get their own event_kind (feeds get_session_guide's
    // "Decisions" section) — everything else stays the generic "activity"
    // this call already recorded before that guide existed.
    let event_kind = if result.note_type == agentops_notes::NoteType::Decision { "decision" } else { "activity" };
    if let (true, Some(id)) = (result.written, result.node_id) {
        crate::notes::apply_memory_class(Path::new(path_str), id, title, explicit_class, &supersedes)?;
        if let Some(hosts) = scope.as_deref() {
            crate::store::open_store(Path::new(path_str))?.set_memory_scope(&crate::scan::repo_name(Path::new(path_str)), id, Some(hosts))?;
        }
        // H1: only a note this call created gets a writer; `_client` is the
        // MCP client's own name, which the stdio server adds from `initialize`.
        if !result.already_exists {
            let provenance = agentops_graph::Provenance { agent: get_str(args, "_client").map(String::from), session: get_str(args, "session_id").map(String::from), origin: Some(crate::notes::origin_from_tags(&tags).unwrap_or(agentops_graph::Origin::Agent)) };
            crate::notes::record_provenance(Path::new(path_str), id, &provenance)?;
        }
    }
    if result.written {
        maybe_record_session_event(Path::new(path_str), args, "add_note", &format!("added {type_str} note: {title}"), None, event_kind)?;
    }
    let text = if result.written {
        let masked = if result.redacted > 0 { format!(" {} secret(s) were redacted before writing.", result.redacted) } else { String::new() };
        format!("Wrote {} ({type_str}) and ingested it ({} edge(s) to related symbols, {} reinforced).{masked}", result.file_path.display(), result.edges_written, result.edges_reinforced)
    } else if let Some((id, score)) = result.duplicate_of.filter(|_| mode != crate::notes::AddMode::DryRun) {
        format!("Not written: it nearly copies node {id} (cosine {score:.3}), whose similarity edges were reinforced instead.")
    } else {
        format!("Dry run: would write {} ({type_str}). Nothing was written.", result.file_path.display())
    };
    // Every mode ends with this line; the PostToolUse hook reads `node_id`
    // from it to count the note as shown in this session (milestone 3c).
    let structured = json!({
        "note_type": type_str,
        "node_id": result.node_id,
        "written": result.written,
        "already_exists": result.already_exists,
        "redacted": result.redacted,
        "duplicate_of": result.duplicate_of.map(|(id, score)| json!({ "node_id": id, "score": score })),
        "similar_to": result.similar_to.iter().map(|(id, score)| json!({ "node_id": id, "score": score })).collect::<Vec<_>>(),
    });
    Ok(format!("{text}\nresult: {structured}"))
}

fn tool_ingest_notes(args: &Value) -> anyhow::Result<String> {
    let path_str = get_str(args, "path").ok_or_else(|| anyhow::anyhow!("missing required 'path'"))?;
    let explicit_notes_path = get_str(args, "notes_path").map(PathBuf::from);

    let classifier = agentops_notes::HeuristicClassifier;
    let matcher = agentops_notes::WordBoundaryMatcher::default();
    let summary = crate::notes::ingest_notes_dir(Path::new(path_str), explicit_notes_path.as_deref(), &classifier, &matcher, get_bool(args, "with_embeddings"))?;

    let notes_dir = agentops_notes::resolve_notes_path(Path::new(path_str), explicit_notes_path.as_deref());
    maybe_record_session_event(Path::new(path_str), args, "ingest_notes", &format!("ingested {} note(s) from {}", summary.notes_written, notes_dir.display()), None, "activity")?;
    // `written_ids` are the notes this call created or changed, which the
    // PostToolUse hook counts as shown in this session (milestone 3c).
    Ok(format!("Ingested {} note(s) from {}, wrote {} edge(s), reinforced {}.\nresult: {}", summary.notes_written, notes_dir.display(), summary.edges_written, summary.edges_reinforced, json!({ "written_ids": summary.written_ids })))
}

fn tool_init_agents_md(args: &Value) -> anyhow::Result<String> {
    let path_str = get_str(args, "path").ok_or_else(|| anyhow::anyhow!("missing required 'path'"))?;
    let notes_path = get_str(args, "notes_path").map(PathBuf::from);
    let result = crate::init::init_agents_md(Path::new(path_str), notes_path.as_deref())?;
    Ok(format!("Wrote {} (NOTES_PATH: {})", result.agents_md_path.display(), result.notes_path.display()))
}

fn tool_generate_docs(args: &Value) -> anyhow::Result<String> {
    let path_str = get_str(args, "path").ok_or_else(|| anyhow::anyhow!("missing required 'path'"))?;
    let out_path = crate::docgen::generate_docs(Path::new(path_str))?;
    Ok(format!("Wrote {}", out_path.display()))
}

fn tool_persist_blueprint_doc(args: &Value) -> anyhow::Result<String> {
    let path_str = get_str(args, "path").ok_or_else(|| anyhow::anyhow!("missing required 'path'"))?;
    let doc_id = get_str(args, "doc_id").ok_or_else(|| anyhow::anyhow!("missing required 'doc_id'"))?;
    let title = get_str(args, "title").ok_or_else(|| anyhow::anyhow!("missing required 'title'"))?;
    let markdown = get_str(args, "markdown").ok_or_else(|| anyhow::anyhow!("missing required 'markdown'"))?;
    let note_title = get_str(args, "note_title").ok_or_else(|| anyhow::anyhow!("missing required 'note_title'"))?;
    let note_type = get_str(args, "note_type").unwrap_or("knowledge");

    let store = crate::store::open_store(Path::new(path_str))?;
    let repo = repo_name(Path::new(path_str));
    crate::docgen::upsert_blueprint_section(store.as_ref(), &repo, doc_id, title, markdown.to_string(), note_title, note_type)?;

    maybe_record_session_event(Path::new(path_str), args, "persist_blueprint_doc", &format!("persisted blueprint doc '{doc_id}': {title}"), None, "activity")?;
    Ok(format!("Merged '{doc_id}' into {repo}'s Blueprint doc group."))
}

fn parse_node_kind(s: &str) -> Option<NodeKind> {
    NodeKind::parse(s)
}

/// Renders a `HybridHit::path` citation as `"\n  via: A --[Rel]--> B ..."`,
/// or `""` for `None`/an empty path (a hit that's itself a PPR seed, or one
/// `graph_expand` never ran for). Extracted out of `tool_semantic_search`'s
/// inline rendering closure specifically so it's directly unit-testable —
/// a council review caught that this new, user-facing output format had
/// zero test coverage, and exercising it through `search_hybrid`'s real
/// seed-selection dynamics turned out impractical (a graph-connected hit
/// in a small fixture is almost always a seed itself, with an empty path).
fn format_citation_trail(path: Option<&[agentops_retrieval::GraphPathHop]>) -> String {
    let Some(hops) = path.filter(|p| !p.is_empty()) else { return String::new() };
    let trail = hops
        .iter()
        .map(|hop| {
            let arrow = if hop.forward { format!("--[{:?}]-->", hop.relation) } else { format!("<--[{:?}]--", hop.relation) };
            let loc = hop.node.path.as_deref().map(|path| format!(" ({path}{})", hop.node.start_line.map(|l| format!(":{l}")).unwrap_or_default())).unwrap_or_default();
            format!(" {arrow} {}{loc}", hop.node.name.as_deref().unwrap_or("(untitled)"))
        })
        .collect::<String>();
    format!("\n  via:{trail}")
}

fn tool_semantic_search(args: &Value) -> anyhow::Result<String> {
    use agentops_embeddings::Embedder;

    let (store, repo) = repo_context(args)?;
    let query = get_str(args, "query").ok_or_else(|| anyhow::anyhow!("missing required 'query'"))?;
    let top_k = args.get("top_k").and_then(|v| v.as_u64()).unwrap_or(10) as usize;
    let kind = match get_str(args, "kind") {
        Some(k) => Some(parse_node_kind(k).ok_or_else(|| anyhow::anyhow!("invalid kind '{k}'"))?),
        None => None,
    };

    // "gist_then_detail" (Initiative 2, CLS-inspired retrieval plan):
    // two-tier retrieval over agentops-docgen's already-compressed
    // NodeKind::DocSection "gist" tier, then a detail-tier search scoped to
    // what the matched section(s) actually cover. `kind` doesn't apply to
    // this mode -- the gist pass is always DocSection-only by construction,
    // the detail pass is always unfiltered by kind.
    if get_str(args, "mode") == Some("gist_then_detail") {
        let hits = agentops_retrieval::search_gist_then_detail(store.as_ref(), &agentops_embeddings::LocalEmbedder, &repo, query, top_k)?;
        if hits.is_empty() {
            return Ok("No matches.".to_string());
        }
        let rendered = hits
            .iter()
            .map(|h| format!("- #{} {:?} {} (score {:.4}){}", h.node.id, h.node.kind, h.node.name.as_deref().unwrap_or("(untitled)"), h.fused_score, h.node.path.as_deref().map(|p| format!(" — {p}")).unwrap_or_default()))
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(path_str) = get_str(args, "path") {
            maybe_record_session_event(Path::new(path_str), args, "local_semantic_search", &format!("gist_then_detail: {} hit(s), {} byte(s)", hits.len(), rendered.len()), None, "hit")?;
        }
        return Ok(rendered);
    }

    // "hybrid" (Phase 4): fuses dense + lexical + exact-match via
    // Reciprocal Rank Fusion (agentops_retrieval::search_hybrid) — finds
    // an exact function-name query dense-only search would miss, and gives
    // keyword-heavy queries real BM25 relevance, not just embedding
    // similarity. Default stays "dense" (today's original behavior) so
    // existing callers/tests see no change unless they opt in.
    if get_str(args, "mode") == Some("hybrid") {
        // `graph_expand` (Initiative 0, CLS-inspired retrieval plan): seeds
        // a bounded, in-memory Personalized PageRank from the RRF-fused top
        // hits and folds each node's graph-connectedness into the sort key.
        // Off by default so existing callers see no behavior change.
        let graph_expand = get_bool(args, "graph_expand");
        // Initiative 5: if this repo has a promoted projection head, the
        // dense signal re-ranks through it instead of raw base-embedding
        // similarity. `None` for a never-consolidated repo, transparently
        // falling back to today's unprojected ranking.
        let projector = crate::consolidate::load_active_projector(&repo);
        let hits = agentops_retrieval::search_hybrid(store.as_ref(), &agentops_embeddings::LocalEmbedder, &repo, query, top_k, kind, graph_expand, projector.as_ref().map(|p| p as &dyn agentops_retrieval::EmbeddingProjector))?;
        if hits.is_empty() {
            return Ok("No matches.".to_string());
        }
        let rendered = hits
            .iter()
            .map(|h| {
                let signals = [h.dense_rank.map(|_| "dense"), h.lexical_rank.map(|_| "lexical"), h.exact_rank.map(|_| "exact")].into_iter().flatten().collect::<Vec<_>>().join("+");
                let graph = h.graph_score.filter(|s| *s > 0.0).map(|s| format!(", graph {s:.4}")).unwrap_or_default();
                let reduced = agentops_graph::prominence_label(h.node.prominence).map(|label| format!(" ⚠ {label} — {}", h.node.curation_reason.as_deref().unwrap_or("no reason recorded"))).unwrap_or_default();
                // Graphify-style citation: the real edge chain `graph_score`
                // came from, not just the opaque number -- so a caller can
                // trust it without re-verifying via Grep. Only present when
                // there's a non-empty path to show; a hit's own seed status
                // or an unexpanded search leaves this blank, same as `graph`.
                let citation = format_citation_trail(h.path.as_deref());
                format!(
                    "- #{} {:?} {} (score {:.4}, signals: {signals}{graph}){}{reduced}{citation}",
                    h.node.id,
                    h.node.kind,
                    h.node.name.as_deref().unwrap_or("(untitled)"),
                    h.fused_score,
                    h.node.path.as_deref().map(|p| format!(" — {p}")).unwrap_or_default()
                )
            })
            .collect::<Vec<_>>()
            .join("\n");
        if let Some(path_str) = get_str(args, "path") {
            maybe_record_session_event(Path::new(path_str), args, "local_semantic_search", &format!("hybrid: {} hit(s), {} byte(s), graph_expand={graph_expand}", hits.len(), rendered.len()), None, "hit")?;
        }
        return Ok(rendered);
    }

    let embedding = agentops_embeddings::LocalEmbedder.embed(query)?;
    // Fetch a buffer beyond top_k so re-ranking by curation has real hits
    // to reorder against, same buffer-then-truncate shape search_hybrid
    // already uses -- otherwise a curated-down node either never entered
    // the result set at all, or got truncated away before it could be
    // pushed down past ones that would otherwise rank just below it.
    let fetch_k = (top_k * 3).max(10);
    let mut hits = store.search_similar(&repo, &embedding, fetch_k, kind)?;
    if hits.is_empty() {
        return Ok("No matches (nothing embedded yet, or nothing close enough — see scan_repo/add_note/ingest_notes's with_embeddings flag).".to_string());
    }
    // Lower distance is better, so a Reduced node's *effective* distance is
    // pushed up (divided by the multiplier), not its raw distance changed --
    // the displayed `distance` below stays the real, undamped value.
    hits.sort_by(|(node_a, distance_a), (node_b, distance_b)| {
        let rank_a = distance_a / agentops_graph::prominence_rank_multiplier(node_a.prominence) as f32;
        let rank_b = distance_b / agentops_graph::prominence_rank_multiplier(node_b.prominence) as f32;
        rank_a.partial_cmp(&rank_b).unwrap_or(std::cmp::Ordering::Equal)
    });
    hits.truncate(top_k);

    let rendered = hits
        .iter()
        .map(|(n, distance)| {
            let reduced = agentops_graph::prominence_label(n.prominence).map(|label| format!(" ⚠ {label} — {}", n.curation_reason.as_deref().unwrap_or("no reason recorded"))).unwrap_or_default();
            format!("- #{} {:?} {} (distance {distance:.4}){}{reduced}", n.id, n.kind, n.name.as_deref().unwrap_or("(untitled)"), n.path.as_deref().map(|p| format!(" — {p}")).unwrap_or_default())
        })
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(path_str) = get_str(args, "path") {
        maybe_record_session_event(Path::new(path_str), args, "local_semantic_search", &format!("dense: {} hit(s), {} byte(s)", hits.len(), rendered.len()), None, "hit")?;
    }
    Ok(rendered)
}

fn tool_get_session(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let session_id = get_str(args, "session_id").ok_or_else(|| anyhow::anyhow!("missing required 'session_id'"))?;
    let events = store.session_events(&repo, session_id)?;
    let handoffs = crate::handoff::session_lines(store.as_ref(), &repo, session_id)?;
    if events.is_empty() && handoffs.is_empty() {
        return Ok(format!("No activity recorded for session '{session_id}' in {repo}."));
    }
    let mut lines: Vec<String> = events.iter().map(|e| format!("- [{}] {}: {}", e.created_at, e.tool_name, e.description)).collect();
    if !handoffs.is_empty() {
        lines.push("Handoffs:".to_string());
        lines.extend(handoffs);
    }
    Ok(lines.join("\n"))
}

/// Longest event text a `search_sessions` hit shows; the window mode
/// shows the event whole.
const SESSION_HIT_CHARS: usize = 300;

fn event_line(e: &agentops_graph::SessionEvent, cut: bool) -> String {
    let text = match e.description.char_indices().nth(SESSION_HIT_CHARS) {
        Some((i, _)) if cut => format!("{}…", &e.description[..i]),
        _ => e.description.clone(),
    };
    format!("- [{}] event {} · {}: {}", e.created_at, e.id, e.tool_name, text)
}

/// `search_sessions` (H8d): one tool, three modes chosen by its arguments,
/// as Hermes's `session_search`. Scoped to the repo `path` resolves to, so
/// on hosted it never sees another tenant's sessions.
fn tool_search_sessions(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let int = |key: &str, default: u64, max: u64| args.get(key).and_then(Value::as_u64).unwrap_or(default).clamp(1, max) as usize;
    let session_id = get_str(args, "session_id");
    if let Some(query) = get_str(args, "query").filter(|q| !q.trim().is_empty()) {
        let hits = store.search_session_events(&repo, query, int("limit", 20, 100))?;
        if hits.is_empty() {
            return Ok(format!("No session event in {repo} holds every word of \"{query}\"."));
        }
        let mut lines = vec![format!("{} hit(s) for \"{query}\", best first. For the events around one, call again with its session_id and event_id.", hits.len())];
        for e in &hits {
            lines.push(format!("session {}", e.session_id));
            lines.push(event_line(e, true));
        }
        return Ok(lines.join("\n"));
    }
    let Some(session_id) = session_id else { anyhow::bail!("pass `query`, or `session_id` (with `event_id` for the events around one)") };
    let Some(event_id) = args.get("event_id").and_then(Value::as_i64) else { return tool_get_session(args) };
    let events = store.session_events(&repo, session_id)?;
    let Some(at) = events.iter().position(|e| e.id == event_id) else { anyhow::bail!("event {event_id} isn't in session '{session_id}' in {repo}") };
    let n = int("window", 5, 50);
    let (from, to) = (at.saturating_sub(n), (at + n + 1).min(events.len()));
    let mut lines = vec![format!("Session {session_id}, events {} to {} of {} (event {event_id} marked):", from + 1, to, events.len())];
    lines.extend(events[from..to].iter().map(|e| if e.id == event_id { format!("{} ◀", event_line(e, false)) } else { event_line(e, false) }));
    Ok(lines.join("\n"))
}

/// The prioritized, size-budgeted counterpart to `get_session`'s flat
/// unbounded dump — same underlying `session_events`, but shaped for
/// "orient me quickly" rather than "show me everything." Shares its
/// implementation with `agentops-cli`'s `SessionStart` hook handler via
/// `crate::session_guide::build`, so both stay in sync.
fn tool_get_session_guide(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let session_id = get_str(args, "session_id").ok_or_else(|| anyhow::anyhow!("missing required 'session_id'"))?;
    let guide = crate::session_guide::build(store.as_ref(), &repo, session_id)?;
    if !guide.is_empty() {
        return Ok(guide);
    }
    // No activity under this session_id yet (a brand-new session) -- fall
    // back to a repo-level briefing (scan stats, top gotchas/decisions)
    // instead of a bare "nothing here," so a cold start still gets something
    // useful in this one call.
    let briefing = crate::session_guide::build_repo_briefing(store.as_ref(), &repo)?;
    if !briefing.is_empty() {
        return Ok(briefing);
    }
    Ok(format!("No activity recorded for session '{session_id}' in {repo}, and no scan history either — call scan_repo first."))
}

fn tool_report_usage(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let required = |key: &str| get_str(args, key).map(str::to_string).ok_or_else(|| anyhow::anyhow!("missing required '{key}'"));
    let int = |key: &str| args.get(key).and_then(Value::as_i64).unwrap_or(0);
    let categories = args
        .get("categories")
        .and_then(Value::as_object)
        .map(|m| m.iter().filter_map(|(k, v)| v.as_i64().map(|n| (k.clone(), n))).collect())
        .unwrap_or_default();
    let session_id = required("session_id")?;
    let stored = store.upsert_session_report(agentops_graph::NewSessionReport {
        repo: repo.clone(),
        session_id: session_id.clone(),
        source: "agent".into(),
        agent: required("agent")?,
        calls: int("calls"),
        output_tokens: int("output_tokens"),
        total_context_tokens: int("total_context_tokens"),
        peak_context: int("peak_context"),
        categories,
        ..Default::default()
    })?;
    Ok(match stored {
        Some(_) => format!("Recorded agent-estimated usage for session '{session_id}' in {repo}."),
        None => format!("Ignored: session '{session_id}' in {repo} already has a transcript-based report, which agent estimates never replace."),
    })
}

fn tool_hand_off_session(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let session_id = get_str(args, "session_id").ok_or_else(|| anyhow::anyhow!("missing required 'session_id'"))?;
    let to_agent = get_str(args, "to_agent").ok_or_else(|| anyhow::anyhow!("missing required 'to_agent'"))?;
    let from_agent = get_str(args, "from_agent").or_else(|| get_str(args, "_client").and_then(crate::handoff::known_agent)).unwrap_or(crate::hooks::CLAUDE_CODE_AGENT);
    let config = agentops_llm::LlmConfig::from_env().ok();
    let done = crate::handoff::hand_off(store.as_ref(), &repo, session_id, from_agent, to_agent, get_str(args, "reason"), config.as_ref())?;
    Ok(serde_json::to_string_pretty(&done)?)
}

fn tool_end_session(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let session_id = get_str(args, "session_id").ok_or_else(|| anyhow::anyhow!("missing required 'session_id'"))?;

    let events = store.session_events(&repo, session_id)?;
    if events.is_empty() {
        return Ok(format!("No activity recorded for session '{session_id}' in {repo} — nothing to consolidate."));
    }

    let report = crate::consolidate::run_embedding_consolidation(store.as_ref(), &repo)?;
    if !report.attempted {
        return Ok(format!("Consolidation skipped: {}", report.reason));
    }
    Ok(format!(
        "Consolidation ran on {} example(s) (candidate recall@{} {:.3} vs. baseline {:.3}): {}",
        report.examples_used,
        agentops_embeddings_train::RECALL_K,
        report.candidate_recall,
        report.baseline_recall,
        report.reason
    ))
}

fn parse_task_status(s: &str) -> Option<TaskStatus> {
    match s {
        "todo" => Some(TaskStatus::Todo),
        "in_progress" => Some(TaskStatus::InProgress),
        "in_review" => Some(TaskStatus::InReview),
        "done" => Some(TaskStatus::Done),
        "cancelled" => Some(TaskStatus::Cancelled),
        _ => None,
    }
}

fn tool_create_task(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let title = get_str(args, "title").ok_or_else(|| anyhow::anyhow!("missing required 'title'"))?;
    let task = NewTask {
        repo,
        title: title.to_string(),
        description: get_str(args, "description").map(String::from),
        status: TaskStatus::Todo,
        priority: get_str(args, "priority").map(String::from),
        assignee: get_str(args, "assignee").map(String::from),
        external_source: None,
        external_id: None,
        session_id: get_str(args, "session_id").map(String::from),
    };
    let id = store.create_task(task)?;
    Ok(format!("Created task {id}: {title}"))
}

fn tool_list_tasks(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let tasks = store.list_tasks(&repo)?;
    if tasks.is_empty() {
        return Ok("No tasks recorded.".to_string());
    }
    Ok(tasks.iter().map(|t| format!("- [{}] task {}: {}", t.status.as_db_str(), t.id, t.title)).collect::<Vec<_>>().join("\n"))
}

fn tool_update_task_status(args: &Value) -> anyhow::Result<String> {
    let (store, _repo) = repo_context(args)?;
    let task_id = args.get("task_id").and_then(|v| v.as_i64()).ok_or_else(|| anyhow::anyhow!("missing required 'task_id'"))?;
    let status_str = get_str(args, "status").ok_or_else(|| anyhow::anyhow!("missing required 'status'"))?;
    let status = parse_task_status(status_str).ok_or_else(|| anyhow::anyhow!("invalid status '{status_str}'"))?;
    store.update_task_status(task_id, status)?;
    Ok(format!("Task {task_id} moved to {status_str}"))
}

fn tool_list_plans(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let plans = store.plans(&repo, None)?;
    if plans.is_empty() {
        return Ok("No plans stored.".to_string());
    }
    Ok(plans
        .iter()
        .map(|p| {
            let milestones = p.milestones.iter().map(|m| format!("m{} rev {} {}", m.id, m.rev, if m.approved() { "approved" } else { "not approved" })).collect::<Vec<_>>().join(", ");
            format!("- plan {}: {} ({milestones})", p.id, p.title)
        })
        .collect::<Vec<_>>()
        .join("\n"))
}

fn tool_get_plan(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let plan_id = args.get("plan_id").and_then(Value::as_i64).ok_or_else(|| anyhow::anyhow!("missing required 'plan_id'"))?;
    let plan = crate::plans::get(store.as_ref(), &repo, plan_id)?;
    if let Some(phase_id) = args.get("merge_phase").and_then(Value::as_i64) {
        let (head, base) = (get_str(args, "head_sha").unwrap_or_default(), get_str(args, "base_branch").unwrap_or_default());
        return crate::plans::render_merge(&plan, phase_id, head, base);
    }
    if args.get("render").and_then(Value::as_bool).unwrap_or(false) {
        let ids: Option<Vec<i64>> = args.get("milestones").and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_i64).collect());
        return Ok(crate::plans::render(&plan, ids.as_deref()));
    }
    Ok(serde_json::to_string_pretty(&crate::plans::to_json(&plan))?)
}

fn tool_create_plan(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let plan = crate::plans::create(store.as_ref(), &repo, args)?;
    Ok(format!("Created plan {} ({} milestones, all unapproved).\n{}", plan.id, plan.milestones.len(), serde_json::to_string_pretty(&crate::plans::to_json(&plan))?))
}

fn tool_update_plan(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let plan = crate::plans::update(store.as_ref(), &repo, args)?;
    Ok(serde_json::to_string_pretty(&crate::plans::to_json(&plan))?)
}

fn tool_set_phase(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let phase_id = crate::plans::set_phase(store.as_ref(), &repo, args)?;
    Ok(format!("Phase {phase_id} written; its milestone is unapproved until the plan is approved again."))
}

fn tool_set_phase_status(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let (_, rev) = crate::plans::set_status(store.as_ref(), &repo, args)?;
    Ok(format!("Phase {} is now {} (milestone rev {rev}).", args.get("phase_id").and_then(Value::as_i64).unwrap_or_default(), get_str(args, "status").unwrap_or_default()))
}

fn tool_get_task_activity(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let task_id = args.get("task_id").and_then(|v| v.as_i64()).ok_or_else(|| anyhow::anyhow!("missing required 'task_id'"))?;
    let task = store.get_task(task_id)?.ok_or_else(|| anyhow::anyhow!("task {task_id} not found"))?;
    let Some(session_id) = &task.session_id else {
        return Ok(format!("Task {task_id} ({}) has no session_id — nothing to correlate.", task.title));
    };
    let events = store.session_events(&repo, session_id)?;
    if events.is_empty() {
        return Ok(format!("Task {task_id} ({}) has session_id '{session_id}' but no activity recorded under it yet.", task.title));
    }
    Ok(events.iter().map(|e| format!("- [{}] {}: {}", e.created_at, e.tool_name, e.description)).collect::<Vec<_>>().join("\n"))
}

fn tool_related_context(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let symbol_id = args.get("symbol_id").and_then(|v| v.as_i64()).ok_or_else(|| anyhow::anyhow!("missing required 'symbol_id'"))?;
    let top_k = args.get("top_k").and_then(|v| v.as_u64()).unwrap_or(5) as usize;

    let results = agentops_retrieval::pattern_complete(store.as_ref(), &agentops_embeddings::LocalEmbedder, &repo, symbol_id, top_k)?;
    if results.is_empty() {
        return Ok("No related symbols found.".to_string());
    }
    // Progressive disclosure, opt-in: `compact: true` returns note
    // titles/ids with no body text at all (not even a `max_chars`-capped
    // one) -- a cheap "is there anything here, and which node ids do I
    // actually need" first pass, before a second call (full-detail, or
    // `fetch_content` on a specific id) pays for the bodies. Defaults to
    // `false` so every existing caller's output is byte-for-byte
    // unchanged -- this project's own skills (`plan`, `session`, `wrap`)
    // call this today expecting full bodies, so flipping the default
    // would be a real breaking change, not a pure optimization.
    let compact = get_bool(args, "compact");
    // Tracked alongside rendering (not a second pass over `results`) so
    // the cost-accounting log below can report what compact mode actually
    // saved -- the sum of each note's real body length that got skipped,
    // not a guess.
    let mut deferred_bytes: usize = 0;
    let rendered = results
        .iter()
        .map(|m| {
            let via = match m.via {
                agentops_retrieval::PatternCompletionSource::Similar(s) => format!("similar, {s:.2} cosine similarity"),
                agentops_retrieval::PatternCompletionSource::Graph(s) => format!("graph-connected, {s:.4} PageRank mass"),
            };
            let notes = if m.notes.is_empty() {
                String::new()
            } else {
                let rendered = m
                    .notes
                    .iter()
                    .map(|(id, kind, title, text, _, _)| {
                        if compact {
                            deferred_bytes += text.len();
                            format!("    - [{kind:?}] {title} (node {id})")
                        } else {
                            let capped = crate::budget::cap(text, max_chars(args), *id);
                            format!("    - [{kind:?}] {title}: {}", capped.text)
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                format!("\n{rendered}")
            };
            format!("- {} ({via}){}{notes}", m.node.name.as_deref().unwrap_or("(untitled)"), m.node.path.as_deref().map(|p| format!(" — {p}")).unwrap_or_default())
        })
        .collect::<Vec<_>>()
        .join("\n");
    if let Some(path_str) = get_str(args, "path") {
        let deferred = if deferred_bytes > 0 { format!(", deferred ~{deferred_bytes} body byte(s) (compact)") } else { String::new() };
        maybe_record_session_event(Path::new(path_str), args, "related_context", &format!("found {} related item(s), {} byte(s) returned{deferred}", results.len(), rendered.len()), Some(symbol_id), "hit")?;
    }
    Ok(rendered)
}

fn tool_explain_symbol(args: &Value) -> anyhow::Result<String> {
    let (store, repo) = repo_context(args)?;
    let symbol_id = args.get("symbol_id").and_then(|v| v.as_i64()).ok_or_else(|| anyhow::anyhow!("missing required 'symbol_id'"))?;
    let recorder = agentops_llm::UsageRecorder::default();
    let config = agentops_llm::AnthropicConfig::from_env()?.with_usage_sink(recorder.clone());
    let explained = agentops_llm::explain_symbol(store.as_ref(), &config, &repo, symbol_id);
    // Persisted before `?` so a failed call's spend is recorded too.
    recorder.persist(store.as_ref(), &repo);
    let definition_id = explained?;
    let definition = store.get_node(&repo, definition_id)?.ok_or_else(|| anyhow::anyhow!("definition node not found after creation"))?;
    if let Some(session_id) = get_str(args, "session_id") {
        store.record_session_event(&repo, session_id, "explain_symbol", &format!("explained symbol {symbol_id}"), None, "activity")?;
    }
    let capped = crate::budget::cap(definition.content.as_deref().unwrap_or(""), max_chars(args), definition_id);
    Ok(capped.text)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Closes the exact gap `main` left open: every tool `list_tools()`
    /// advertises for a mode must actually be dispatchable in that mode,
    /// and a Full-only tool must never be listed OR allowed under Advisor.
    #[test]
    fn every_advisor_tool_is_dispatchable_and_no_full_tool_leaks_into_advisor() {
        let advisor_tools = list_tools(AccessMode::Advisor);
        let full_tools = list_tools(AccessMode::Full);
        assert!(full_tools.len() > advisor_tools.len(), "Full must see strictly more tools than Advisor");

        let advisor_names: std::collections::HashSet<_> = advisor_tools.iter().map(|t| t.name).collect();
        for spec in tool_specs() {
            if spec.access == AccessMode::Full {
                assert!(!advisor_names.contains(spec.name), "'{}' is Full-only and must not appear in Advisor's list_tools", spec.name);
                let result = call_tool(AccessMode::Advisor, spec.name, &json!({}));
                let call_result = result.expect("a known tool name must dispatch, not return 'unknown tool'");
                assert!(call_result.is_error, "'{}' must be refused when called directly under Advisor mode", spec.name);
            }
        }
    }

    /// Locks in the "knowledge-growing tools bypass the access-mode gate"
    /// decision: `add_note`/`ingest_notes` must be both listed and
    /// dispatchable under Advisor (read-only) mode, unlike every other
    /// write tool -- an org that hasn't opted a caller into `Full` access
    /// must still be able to grow the knowledge base.
    #[test]
    fn add_note_and_ingest_notes_are_available_under_advisor_mode() {
        let advisor_names: std::collections::HashSet<_> = list_tools(AccessMode::Advisor).iter().map(|t| t.name).collect();
        assert!(advisor_names.contains("add_note"), "{advisor_names:?}");
        assert!(advisor_names.contains("ingest_notes"), "{advisor_names:?}");

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().to_string();

        let result = call_tool(AccessMode::Advisor, "add_note", &json!({ "path": path, "title": "Advisor can still add notes", "body": "growing the knowledge base is not a Full-only action." })).unwrap();
        assert!(!result.is_error, "{:?}", result.content);
    }

    #[test]
    fn status_surfaces_top_gotchas_after_a_scan_with_notes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("auth.py"), "def verify_token():\n    pass\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Token bug", "body": "verify_token has a known workaround for a bug." })).unwrap();
        // add_note alone doesn't refresh repo_state — only persist() does
        // (Module C's hook point) — so scan again to pick it up.
        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();

        let result = call_tool(AccessMode::Full, "status", &json!({ "path": path })).unwrap();
        assert!(result.content[0].text.contains("top gotchas"), "{:?}", result.content);
        assert!(result.content[0].text.contains("Token bug"), "{:?}", result.content);
    }

    #[test]
    fn status_omits_repo_state_section_when_none_recorded_yet() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def greet():\n    return 'hi'\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        let result = call_tool(AccessMode::Full, "status", &json!({ "path": path })).unwrap();
        assert!(!result.content[0].text.contains("top gotchas"), "{:?}", result.content);
    }

    #[test]
    fn unknown_tool_name_is_rejected_before_dispatch() {
        let err = call_tool(AccessMode::Full, "totally_made_up_tool", &json!({})).unwrap_err();
        assert!(err.contains("unknown tool"));
    }

    /// Now that MCP registration is global (no per-repo `connect` step
    /// marks a repo as "known" anymore -- see the `agentops-cli` session
    /// that moved MCP config to user-level), a never-scanned repo and a
    /// genuinely-empty one look identical to `open_store`. `list_gotchas`
    /// must distinguish them so an agent gets nudged toward `scan_repo`
    /// instead of concluding there's just nothing to know yet.
    #[test]
    fn list_gotchas_on_a_never_scanned_repo_hints_at_scan_repo() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().to_string();

        let result = call_tool(AccessMode::Full, "list_gotchas", &json!({ "path": path })).unwrap();
        assert!(result.content[0].text.contains("never been scanned"), "{:?}", result.content);
        assert!(result.content[0].text.contains("scan_repo"), "{:?}", result.content);
    }

    #[test]
    fn list_gotchas_on_a_scanned_but_genuinely_empty_repo_does_not_suggest_scanning() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def greet():\n    return 'hi'\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        let result = call_tool(AccessMode::Full, "list_gotchas", &json!({ "path": path })).unwrap();
        assert!(!result.content[0].text.contains("never been scanned"), "{:?}", result.content);
    }

    #[test]
    fn get_symbol_on_a_never_scanned_repo_hints_at_scan_repo() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().to_string();

        let result = call_tool(AccessMode::Full, "get_symbol", &json!({ "path": path, "name": "greet" })).unwrap();
        assert!(result.is_error);
        assert!(result.content[0].text.contains("never been scanned"), "{:?}", result.content);
    }

    #[test]
    fn scan_then_status_then_list_gotchas_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def greet():\n    return 'hi'\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        let scan_result = call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        assert!(!scan_result.is_error, "{:?}", scan_result.content);

        let status_result = call_tool(AccessMode::Full, "status", &json!({ "path": path })).unwrap();
        assert!(!status_result.is_error);
        assert!(status_result.content[0].text.contains("files: +1"));
    }

    #[test]
    fn add_note_writes_a_file_and_ingests_it_into_the_graph() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("auth.py"), "def verify_token():\n    pass\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        let result = call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Token bug", "body": "verify_token has a known workaround for a bug." })).unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        assert!(result.content[0].text.contains("gotcha"), "gotcha-shaped body must be auto-classified: {:?}", result.content);

        let gotchas_result = call_tool(AccessMode::Full, "list_gotchas", &json!({ "path": path })).unwrap();
        assert!(gotchas_result.content[0].text.contains("Token bug"));
    }

    /// ADR 0054: a note's class comes from the caller when given, else from
    /// its title; `supersedes` ends the old memory today; a wrong class is
    /// fixed with `set_memory_class`; a bad class writes nothing.
    #[test]
    fn add_note_scopes_a_memory_to_hosts_and_set_memory_scope_corrects_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().to_string();
        let store = crate::store::open_store(dir.path()).unwrap();
        let repo = crate::scan::repo_name(dir.path());
        let r = call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Deploy box keeps logs in PM2", "body": "x", "note_type": "gotcha", "applies_to": ["Deploy-Box.local", "deploy-box"] })).unwrap();
        assert!(!r.is_error, "{:?}", r.content);
        let id = store.nodes_by_kind(&repo, NodeKind::Gotcha).unwrap().into_iter().find(|n| n.name.as_deref() == Some("Deploy box keeps logs in PM2")).unwrap().id;
        assert_eq!(store.get_node(&repo, id).unwrap().unwrap().applies_to, Some(vec!["deploy-box".to_string()]), "normalized and deduplicated");
        assert!(!call_tool(AccessMode::Advisor, "set_memory_scope", &json!({ "path": path, "id": id, "applies_to": [] })).unwrap().is_error);
        assert_eq!(store.get_node(&repo, id).unwrap().unwrap().applies_to, None, "an empty list is everywhere");
        assert!(call_tool(AccessMode::Advisor, "set_memory_scope", &json!({ "path": path, "id": id, "applies_to": "deploy-box" })).unwrap().is_error, "not a list");
    }

    /// H1: a note the tool creates records its writer once; re-saving it,
    /// even from another client and session, changes nothing, and the
    /// import tag records an import.
    #[test]
    fn add_note_records_who_wrote_a_new_note_and_a_re_save_keeps_it() {
        use agentops_graph::{Origin, Provenance};
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().to_string();
        let store = crate::store::open_store(dir.path()).unwrap();
        let repo = crate::scan::repo_name(dir.path());
        let provenance = |title: &str| store.nodes_by_kind(&repo, NodeKind::Gotcha).unwrap().into_iter().find(|n| n.name.as_deref() == Some(title)).unwrap().provenance;

        for (client, session) in [("claude-code", "s1"), ("codex", "s2")] {
            let r = call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Pool runs out at 50", "body": "x", "note_type": "gotcha", "session_id": session, "_client": client })).unwrap();
            assert!(!r.is_error, "{:?}", r.content);
        }
        assert_eq!(provenance("Pool runs out at 50"), Provenance { agent: Some("claude-code".into()), session: Some("s1".into()), origin: Some(Origin::Agent) });

        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Imported entry", "body": "x", "note_type": "gotcha", "tags": [crate::notes::IMPORTED_TAG] })).unwrap();
        assert_eq!(provenance("Imported entry"), Provenance { origin: Some(Origin::Import), ..Default::default() });
    }

    #[test]
    fn add_note_sets_a_memory_class_and_set_memory_class_corrects_it() {
        use agentops_graph::MemoryClass;
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("auth.py"), "def verify_token():\n    pass\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();
        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        let store = crate::store::open_store(dir.path()).unwrap();
        let repo = crate::scan::repo_name(dir.path());
        let id_of = |title: &str| store.nodes_by_kind(&repo, NodeKind::Note).unwrap().into_iter().chain(store.nodes_by_kind(&repo, NodeKind::Gotcha).unwrap()).find(|n| n.name.as_deref() == Some(title)).unwrap();

        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Token refresh shipped", "body": "verify_token refresh is live." })).unwrap();
        assert_eq!(id_of("Token refresh shipped").memory_class, MemoryClass::Progress, "a progress title is classed by its words");

        let old = id_of("Token refresh shipped").id;
        let r = call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Token TTL workaround", "body": "verify_token has a workaround for a bug until the fix.", "memory_class": "temporal", "class_until": "2026-12-01", "supersedes": [old] })).unwrap();
        assert!(!r.is_error, "{:?}", r.content);
        let new = id_of("Token TTL workaround");
        assert_eq!((new.memory_class, new.class_until.as_deref()), (MemoryClass::Temporal, Some("2026-12-01")));
        let superseded = store.get_node(&repo, old).unwrap().unwrap();
        assert_eq!((superseded.memory_class, superseded.class_until), (MemoryClass::Temporal, Some(agentops_graph::utc_today())));

        let fixed = call_tool(AccessMode::Advisor, "set_memory_class", &json!({ "path": path, "id": old, "memory_class": "durable" })).unwrap();
        assert!(!fixed.is_error, "{:?}", fixed.content);
        assert_eq!(store.get_node(&repo, old).unwrap().unwrap().memory_class, MemoryClass::Durable);

        for bad in [json!({ "memory_class": "obsolete" }), json!({ "memory_class": "progress", "class_until": "2026-12-01" }), json!({ "memory_class": "temporal", "class_until": "next week" })] {
            let mut args = json!({ "path": path, "title": "Never written", "body": "x" });
            args.as_object_mut().unwrap().extend(bad.as_object().unwrap().clone());
            assert!(call_tool(AccessMode::Full, "add_note", &args).unwrap().is_error, "{bad}");
        }
        assert!(!dir.path().join(".agentops/notes/never-written.md").exists() && store.nodes_by_kind(&repo, NodeKind::Note).unwrap().iter().all(|n| n.name.as_deref() != Some("Never written")), "a refused class writes nothing");
    }

    /// Codebrain-2's actual payoff: a gotcha recorded against a symbol must
    /// resurface when that exact symbol is pulled via `get_symbol` — not
    /// just in the separately-generated full repo-map doc. Caught a real
    /// gap this way: `get_symbol` originally never rendered `Affects` edges
    /// at all, and separately, notes written before a repo's first scan had
    /// nothing to match against and stayed permanently unattached.
    #[test]
    fn get_symbol_surfaces_gotchas_affecting_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("auth.py"), "def verify_token():\n    pass\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Token bug", "body": "verify_token has a known workaround for a bug." })).unwrap();

        let result = call_tool(AccessMode::Full, "get_symbol", &json!({ "path": path, "name": "verify_token" })).unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        assert!(result.content[0].text.contains("Known gotchas affecting this symbol"), "{:?}", result.content);
        assert!(result.content[0].text.contains("Token bug"), "{:?}", result.content);
        assert!(!result.content[0].text.contains("possibly stale"), "a gotcha whose symbol hasn't changed since must not be flagged: {:?}", result.content);
    }

    /// Phase 2's actual payoff, not just a table nobody consults: a gotcha
    /// must be visibly flagged once the symbol it's attached to changes
    /// *after* the gotcha was last confirmed relevant — otherwise `get_symbol`
    /// keeps confidently repeating advice that may no longer be true.
    #[test]
    fn get_symbol_flags_a_gotcha_as_stale_once_the_symbol_changes_after_it() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("auth.py"), "def verify_token():\n    pass\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Token bug", "body": "verify_token has a known workaround for a bug." })).unwrap();

        // Ensure the edit lands in a later second than the edge's
        // `updated_at` — same reasoning as agentops-graph's own
        // bi-temporal tests (CURRENT_TIMESTAMP has second granularity).
        std::thread::sleep(std::time::Duration::from_secs(1));
        std::fs::write(dir.path().join("auth.py"), "def verify_token():\n    return True\n").unwrap();
        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();

        let result = call_tool(AccessMode::Full, "get_symbol", &json!({ "path": path, "name": "verify_token" })).unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        assert!(result.content[0].text.contains("Token bug"), "{:?}", result.content);
        assert!(result.content[0].text.contains("possibly stale"), "a gotcha whose symbol changed since must be flagged: {:?}", result.content);
    }

    #[test]
    fn get_symbol_omits_the_gotchas_section_when_none_apply() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def untouched():\n    pass\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        let result = call_tool(AccessMode::Full, "get_symbol", &json!({ "path": path, "name": "untouched" })).unwrap();
        assert!(!result.content[0].text.contains("Known gotchas affecting this symbol"), "{:?}", result.content);
    }

    #[test]
    fn get_symbol_truncates_large_content_and_fetch_content_returns_the_rest() {
        let dir = tempfile::tempdir().unwrap();
        // 5000 chars of body, well past the default 4000-char budget.
        let body = "x".repeat(5000);
        std::fs::write(dir.path().join("main.py"), format!("def big():\n    \"\"\"{body}\"\"\"\n    pass\n")).unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        let result = call_tool(AccessMode::Full, "get_symbol", &json!({ "path": path, "name": "big" })).unwrap();
        let text = &result.content[0].text;
        assert!(text.contains("truncated"), "{text}");
        assert!(text.len() < body.len(), "response should be shorter than the untruncated body");

        // Pull the id out of the truncation note and fetch the rest.
        let id_str = text.split("fetch_content with id ").nth(1).and_then(|s| s.split_whitespace().next()).expect("truncation note must include an id");
        let id: i64 = id_str.parse().unwrap();
        let full = call_tool(AccessMode::Full, "fetch_content", &json!({ "path": path, "id": id })).unwrap();
        assert!(!full.is_error, "{:?}", full.content);
        assert!(full.content[0].text.contains(&body), "fetch_content must return the untruncated content");
    }

    #[test]
    fn get_symbol_respects_a_max_chars_override() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def small():\n    pass\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        let result = call_tool(AccessMode::Full, "get_symbol", &json!({ "path": path, "name": "small", "max_chars": 5 })).unwrap();
        assert!(result.content[0].text.contains("truncated"), "{:?}", result.content);
    }

    #[test]
    fn fetch_content_errors_clearly_for_an_unknown_id() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().to_string();
        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();

        let result = call_tool(AccessMode::Full, "fetch_content", &json!({ "path": path, "id": 999999 })).unwrap();
        assert!(result.is_error, "{:?}", result.content);
    }

    #[test]
    fn compress_json_then_cap_round_trips_a_dropped_item_through_fetch_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().to_string();
        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();

        let store = crate::store::open_store(dir.path()).unwrap();
        let repo = repo_name(dir.path());

        let mut items = Vec::new();
        for i in 0..50 {
            items.push(json!({"status": "ok", "id": i, "padding": "x".repeat(50)}));
        }
        let value = Value::Array(items);

        let compressed = compress_json_then_cap(store.as_ref(), &repo, &value, 200).unwrap();
        let kept = compressed.as_array().unwrap();
        let marker = kept.last().expect("something must have been dropped at this budget");
        let fetch_notes = marker.get("_compressed_items_dropped").and_then(|v| v.as_array()).expect("marker must carry fetch_content pointers, not just a count");
        assert!(!fetch_notes.is_empty(), "{compressed:?}");

        let first_id = fetch_notes[0].get("fetch_content_id").and_then(|v| v.as_i64()).expect("each dropped item must carry a real node id");
        let full = call_tool(AccessMode::Full, "fetch_content", &json!({ "path": path, "id": first_id })).unwrap();
        assert!(!full.is_error, "{:?}", full.content);
        let recovered: Value = serde_json::from_str(&full.content[0].text).expect("fetch_content must return the dropped item's original JSON, byte-for-byte parseable");
        assert_eq!(recovered.get("status").and_then(|s| s.as_str()), Some("ok"));
    }

    /// A repeatedly-reinforced gotcha must outrank a once-matched one when
    /// both affect the same symbol — re-adding the same note (same title,
    /// same body) re-matches and reinforces its existing edge via
    /// `connect_many`, rather than creating a duplicate.
    #[test]
    fn get_symbol_ranks_reinforced_gotchas_before_once_matched_ones() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("auth.py"), "def verify_token():\n    pass\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Rare issue", "body": "verify_token has a rare bug." })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Reinforced issue", "body": "verify_token has a frequently-hit bug." })).unwrap();
        // Re-adding the same title/body re-matches and reinforces its
        // existing edge instead of duplicating it.
        for _ in 0..3 {
            call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Reinforced issue", "body": "verify_token has a frequently-hit bug." })).unwrap();
        }

        let result = call_tool(AccessMode::Full, "get_symbol", &json!({ "path": path, "name": "verify_token" })).unwrap();
        let text = &result.content[0].text;
        let reinforced_pos = text.find("Reinforced issue").expect("must appear");
        let rare_pos = text.find("Rare issue").expect("must appear");
        assert!(reinforced_pos < rare_pos, "the more-reinforced gotcha must be listed first: {text}");
    }

    #[test]
    fn list_gotchas_annotates_a_reduced_prominence_entry_and_sorts_it_last() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def greet():\n    return 'hi'\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Full prominence gotcha", "body": "greet has a known bug, kept as-is." })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Niche gotcha", "body": "greet has a rare bug that only affects old Linux envs." })).unwrap();

        let store = crate::store::open_store(dir.path()).unwrap();
        let repo = crate::scan::repo_name(dir.path());
        let niche = store.nodes_by_kind(&repo, NodeKind::Gotcha).unwrap().into_iter().find(|n| n.name.as_deref() == Some("Niche gotcha")).unwrap();
        store.set_curation(&repo, niche.id, agentops_graph::NodeProminence::Reduced, Some("only affects old Linux envs")).unwrap();

        let result = call_tool(AccessMode::Full, "list_gotchas", &json!({ "path": path })).unwrap();
        let text = &result.content[0].text;
        assert!(text.contains("⚠ reduced prominence — only affects old Linux envs"), "{text}");
        let full_pos = text.find("Full prominence gotcha").unwrap();
        let niche_pos = text.find("Niche gotcha").unwrap();
        assert!(full_pos < niche_pos, "a Reduced-prominence gotcha must sort after Full ones, not before: {text}");
    }

    #[test]
    fn list_gotchas_marks_needs_review_unfiltered_and_filters_by_prominence() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def greet():\n    return 'hi'\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();
        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Settled gotcha", "note_type": "gotcha", "body": "greet has a known bug." })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Unsettled gotcha", "note_type": "gotcha", "body": "greet might misbehave." })).unwrap();
        let store = crate::store::open_store(dir.path()).unwrap();
        let repo = crate::scan::repo_name(dir.path());
        let unsettled = store.nodes_by_kind(&repo, NodeKind::Gotcha).unwrap().into_iter().find(|n| n.name.as_deref() == Some("Unsettled gotcha")).unwrap();
        store.set_curation(&repo, unsettled.id, agentops_graph::NodeProminence::NeedsReview, Some("unclassified on import")).unwrap();

        let all = call_tool(AccessMode::Full, "list_gotchas", &json!({ "path": path })).unwrap().content[0].text.clone();
        assert!(all.contains("Settled gotcha") && all.contains("Unsettled gotcha ") && all.contains("⚠ needs review — unclassified on import"), "{all}");
        assert!(all.find("Settled gotcha").unwrap() < all.find("Unsettled gotcha").unwrap(), "{all}");
        let only = call_tool(AccessMode::Full, "list_gotchas", &json!({ "path": path, "prominence": "needs_review" })).unwrap().content[0].text.clone();
        assert!(only.contains("Unsettled gotcha") && !only.contains("Settled gotcha "), "{only}");
        assert!(call_tool(AccessMode::Full, "list_gotchas", &json!({ "path": path, "prominence": "hidden" })).unwrap().is_error);
    }

    #[test]
    fn list_gotchas_filters_by_query_by_tag_by_both_and_is_unchanged_with_neither() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def greet():\n    return 'hi'\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();
        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "note_type": "gotcha", "title": "Axum Query rejects absent options", "body": "Option fields need serde default.", "tags": ["axum"] })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "note_type": "gotcha", "title": "Axum merge panics on duplicate routes", "body": "Router::merge panics.", "tags": ["axum", "routing"] })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "note_type": "gotcha", "title": "SQLite default timestamps", "body": "ALTER TABLE rejects CURRENT_TIMESTAMP. Not about axum routing.", "tags": ["sqlite"] })).unwrap();
        let list = |extra: Value| {
            let mut args = json!({ "path": path });
            args.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            call_tool(AccessMode::Full, "list_gotchas", &args).unwrap().content[0].text.clone()
        };

        let store = crate::store::open_store(dir.path()).unwrap();
        let repo = crate::scan::repo_name(dir.path());
        let mut nodes = store.nodes_by_kind(&repo, NodeKind::Gotcha).unwrap();
        nodes.sort_by_key(|n| n.prominence == agentops_graph::NodeProminence::Reduced);
        let today = nodes.iter().map(|n| format!("- {} (node {})", n.name.as_deref().unwrap(), n.id)).collect::<Vec<_>>().join("\n");
        assert_eq!(list(json!({})), today, "no filter: byte-identical to the unfiltered listing");
        assert_eq!(list(json!({ "query": "  ", "tag": "" })), today, "blank filters count as no filter");

        let by_tag = list(json!({ "tag": "AXUM" }));
        assert!(by_tag.contains("Query rejects") && by_tag.contains("merge panics") && !by_tag.contains("SQLite"), "tag is exact but case-insensitive, and body text never counts as a tag: {by_tag}");
        let by_query = list(json!({ "query": "axum routing" }));
        assert!(by_query.contains("SQLite") && !by_query.contains("Query rejects"), "every query word must appear in title or body: {by_query}");
        let both = list(json!({ "query": "panics", "tag": "routing" }));
        assert!(both.contains("merge panics") && both.lines().count() == 1, "{both}");
        assert_eq!(list(json!({ "tag": "nope" })), "No gotchas match.");
    }

    #[test]
    fn get_symbol_annotates_and_demotes_a_reduced_prominence_gotcha() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("auth.py"), "def verify_token():\n    pass\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Popular issue", "body": "verify_token has a common bug." })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Niche issue", "body": "verify_token has a rare bug." })).unwrap();

        let store = crate::store::open_store(dir.path()).unwrap();
        let repo = crate::scan::repo_name(dir.path());
        let niche = store.nodes_by_kind(&repo, NodeKind::Gotcha).unwrap().into_iter().find(|n| n.name.as_deref() == Some("Niche issue")).unwrap();
        store.set_curation(&repo, niche.id, agentops_graph::NodeProminence::Reduced, Some("edge case, rarely hit")).unwrap();

        let result = call_tool(AccessMode::Full, "get_symbol", &json!({ "path": path, "name": "verify_token" })).unwrap();
        let text = &result.content[0].text;
        assert!(text.contains("⚠ reduced prominence — edge case, rarely hit"), "{text}");
        let popular_pos = text.find("Popular issue").unwrap();
        let niche_pos = text.find("Niche issue").unwrap();
        assert!(popular_pos < niche_pos, "even with identical raw weight, a Reduced gotcha must rank after a Full one: {text}");
    }

    #[test]
    fn semantic_search_dense_mode_annotates_a_reduced_prominence_hit() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("auth.py"), "def verify_token():\n    pass\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path, "with_embeddings": true })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Token gotcha", "body": "verify_token has a known workaround.", "with_embeddings": true })).unwrap();

        let store = crate::store::open_store(dir.path()).unwrap();
        let repo = crate::scan::repo_name(dir.path());
        let gotcha = store.nodes_by_kind(&repo, NodeKind::Gotcha).unwrap().into_iter().next().unwrap();
        store.set_curation(&repo, gotcha.id, agentops_graph::NodeProminence::Reduced, Some("narrow edge case")).unwrap();

        let result = call_tool(AccessMode::Full, "local_semantic_search", &json!({ "path": path, "query": "verify_token workaround", "kind": "gotcha" })).unwrap();
        let text = &result.content[0].text;
        assert!(text.contains("⚠ reduced prominence — narrow edge case"), "{text}");
    }

    #[test]
    fn a_handed_off_session_is_refused_writes_but_can_end_and_its_receiver_can_hand_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().to_string();
        crate::scan::scan_and_persist(dir.path(), false).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Ledger plan", "body": "Move it to Postgres.", "note_type": "decision", "session_id": "s1" })).unwrap();
        let text = |r: CallToolResult| serde_json::to_value(&r).unwrap().to_string();
        let handed = call_tool(AccessMode::Full, "hand_off_session", &json!({ "path": path, "session_id": "s1", "to_agent": "codex" })).unwrap();
        assert!(!handed.is_error, "{}", text(handed));

        let refused = call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Late note", "body": "x", "note_type": "gotcha", "session_id": "s1" })).unwrap();
        let (refused_is_error, refused) = (refused.is_error, text(refused));
        assert!(refused_is_error && refused.contains("AgentOps write tools called with this session's id are denied; read tools, end_session and report_usage still run."), "{refused}");
        let ended = call_tool(AccessMode::Full, "end_session", &json!({ "path": path, "session_id": "s1" })).unwrap();
        assert!(!text(ended).contains("are denied"), "session end still runs");
        // A write tool that takes no session_id can't be tied to the
        // session: the documented gap the hook covers in this checkout.
        let (store, repo) = repo_context(&json!({ "path": path })).unwrap();
        let note = store.nodes_by_kind(&repo, NodeKind::Decision).unwrap().remove(0).id;
        let unscoped = call_tool(AccessMode::Full, "set_memory_scope", &json!({ "path": path, "id": note, "applies_to": ["box"] })).unwrap();
        assert!(!unscoped.is_error, "{}", text(unscoped));
        let description = list_tools(AccessMode::Full).into_iter().find(|t| t.name == "hand_off_session").unwrap().description;
        assert!(description.contains(crate::hooks::CANCEL_COMMAND), "the static description names the one exempt command");
        assert!(call_tool(AccessMode::Full, "get_session", &json!({ "path": path, "session_id": "s1" })).map(text).unwrap().contains("handed off to codex (pending)"));

        let receipt = store.handoffs(&repo, Some("s1")).unwrap().remove(0);
        crate::handoff::receive(store.as_ref(), &repo, "s2", "codex", receipt.receipt_id, &receipt.content_hash).unwrap();
        assert!(call_tool(AccessMode::Full, "get_session", &json!({ "path": path, "session_id": "s2" })).map(text).unwrap().contains("received from claude-code session s1"));
        let back = call_tool(AccessMode::Full, "hand_off_session", &json!({ "path": path, "session_id": "s2", "from_agent": "codex", "to_agent": "claude-code" })).unwrap();
        assert!(!back.is_error, "the receiver hands back with a new handoff: {}", text(back));
        let db = rusqlite::Connection::open(agentops_store_open::graph_db_path(dir.path())).unwrap();
        db.execute("UPDATE session_handoffs SET created_at = datetime('now', '-25 hours') WHERE from_session = 's2'", []).unwrap();
        assert!(call_tool(AccessMode::Full, "get_session", &json!({ "path": path, "session_id": "s2" })).map(text).unwrap().contains("handed off to claude-code (expired)"), "an untaken handoff past its TTL reads as expired");
    }

    /// The write tools the handoff gate can't tie to a session (doc 07,
    /// "Handoff"): those whose schema has no `session_id`, and those where
    /// it is optional, which the gate checks only when it's passed.
    #[test]
    fn the_write_tools_the_handoff_gate_cant_always_see_are_the_documented_ones() {
        let (mut absent, mut optional) = (Vec::new(), Vec::new());
        for spec in tool_specs().into_iter().filter(|s| !s.annotations.read_only_hint) {
            let schema = (spec.input_schema)();
            if schema["properties"].get("session_id").is_none() {
                absent.push(spec.name);
            } else if !schema["required"].as_array().is_some_and(|r| r.iter().any(|v| v == "session_id")) {
                optional.push(spec.name);
            }
        }
        absent.sort_unstable();
        optional.sort_unstable();
        assert_eq!(absent, ["generate_docs", "init_agents_md", "record_snippet_check", "record_snippet_install", "relink_apply", "set_memory_class", "set_memory_scope", "set_phase", "set_phase_status", "set_repo_lifecycle", "update_plan", "update_task_status"]);
        assert_eq!(optional, ["add_note", "create_plan", "create_task", "explain_symbol", "ingest_notes", "persist_blueprint_doc", "review_feedback", "save_snippet", "scan_repo"]);
    }

    /// Module 6's actual payoff: two separate MCP calls (simulating two
    /// different clients/tools — e.g. Cursor scanning, Claude Code adding a
    /// note) that happen to share one `session_id` must show up as one
    /// correlated feed via `get_session`, protocol-native (nothing
    /// AgentOps-specific about how the caller got the id).
    #[test]
    fn two_calls_sharing_a_session_id_produce_one_correlated_feed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def greet():\n    return 'hi'\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();
        let session_id = "sess-abc123";

        let scan_result = call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path, "session_id": session_id })).unwrap();
        assert!(!scan_result.is_error, "{:?}", scan_result.content);
        let note_result = call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "found something", "body": "greet has a rare bug.", "session_id": session_id })).unwrap();
        assert!(!note_result.is_error, "{:?}", note_result.content);
        // A call under a *different* session must not leak into the feed.
        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path, "session_id": "sess-unrelated" })).unwrap();

        let session_result = call_tool(AccessMode::Full, "get_session", &json!({ "path": path, "session_id": session_id })).unwrap();
        assert!(!session_result.is_error, "{:?}", session_result.content);
        let text = &session_result.content[0].text;
        assert!(text.contains("scan_repo"), "{text}");
        assert!(text.contains("add_note"), "{text}");
        assert_eq!(text.matches("sess-unrelated").count(), 0, "the other session must not appear: {text}");
    }

    /// H8d: `search_sessions` picks its mode from its arguments: words find
    /// hits, an event id returns its neighbours, a session alone reads whole.
    #[test]
    fn search_sessions_finds_by_words_shows_a_window_and_reads_a_session() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().to_string();
        let (store, repo) = repo_context(&json!({ "path": path })).unwrap();
        let ids: Vec<i64> = (0..12).map(|i| store.record_session_event(&repo, "s1", "user_prompt", &format!("step {i} of the rollout"), None, "user_intent").unwrap()).collect();
        let target = store.record_session_event(&repo, "s1", "user_prompt", "rotate the staging deploy key", None, "user_intent").unwrap();
        store.record_session_event(&repo, "s2", "user_prompt", "the deploy went fine", None, "user_intent").unwrap();
        let text = |args: Value| {
            let r = call_tool(AccessMode::Advisor, "search_sessions", &args).unwrap();
            (r.is_error, r.content[0].text.clone())
        };

        let (err, hits) = text(json!({ "path": path, "query": "deploy key" }));
        assert!(!err, "{hits}");
        assert!(hits.contains(&format!("event {target}")) && hits.contains("session s1"), "{hits}");
        assert!(!hits.contains("went fine"), "every word must match: {hits}");

        let (err, window) = text(json!({ "path": path, "session_id": "s1", "event_id": ids[6], "window": 2 }));
        assert!(!err, "{window}");
        for (i, id) in ids.iter().enumerate() {
            assert_eq!(window.contains(&format!("event {id} ")), (4..=8).contains(&i), "event {i}: {window}");
        }
        assert!(window.contains(&format!("event {} · user_prompt: step 6 of the rollout ◀", ids[6])), "{window}");

        let (err, whole) = text(json!({ "path": path, "session_id": "s1" }));
        assert!(!err && whole.contains("rotate the staging deploy key") && whole.contains("step 0"), "{whole}");

        assert!(text(json!({ "path": path, "session_id": "s2", "event_id": target })).0, "an event from another session is refused");
        assert!(text(json!({ "path": path })).0, "no query and no session is an error");
    }

    #[test]
    fn related_context_and_local_semantic_search_log_real_byte_cost_to_the_session_feed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("auth.py"), "def helper():\n    pass\n\ndef seed():\n    return helper()\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();
        let session_id = "sess-cost-accounting";

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path, "with_embeddings": true, "session_id": session_id })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Helper workaround", "body": "`helper()` has a known workaround for a long-standing bug that took a while to track down.", "session_id": session_id })).unwrap();

        let store = crate::store::open_store(std::path::Path::new(&path)).unwrap();
        let repo = crate::scan::repo_name(std::path::Path::new(&path));
        let seed_id = store.find_node(&repo, agentops_graph::NodeKind::Symbol, Some("auth.py"), Some("seed"), None).unwrap().unwrap().id;
        drop(store);

        // Full detail, then compact -- the feed must show a nonzero
        // deferred-bytes estimate only for the compact call, since that's
        // the one actually skipping body text.
        call_tool(AccessMode::Advisor, "related_context", &json!({ "path": path, "symbol_id": seed_id, "session_id": session_id })).unwrap();
        call_tool(AccessMode::Advisor, "related_context", &json!({ "path": path, "symbol_id": seed_id, "compact": true, "session_id": session_id })).unwrap();
        call_tool(AccessMode::Advisor, "local_semantic_search", &json!({ "path": path, "query": "seed", "mode": "dense", "session_id": session_id })).unwrap();

        let feed = call_tool(AccessMode::Full, "get_session", &json!({ "path": path, "session_id": session_id })).unwrap();
        let text = &feed.content[0].text;
        assert!(text.contains("related_context"), "{text}");
        assert!(text.contains("byte(s) returned"), "related_context's log must report a real byte count, not just a hit count: {text}");
        assert!(text.contains("deferred ~"), "the compact-mode call must report a nonzero deferred-bytes estimate: {text}");
        assert!(text.contains("local_semantic_search"), "{text}");
        assert!(text.contains("dense: "), "local_semantic_search's dense-mode call must be logged, which it never was before: {text}");
    }

    #[test]
    fn list_gotchas_and_get_symbol_record_hit_events_when_session_id_is_passed() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("auth.py"), "def verify_token():\n    pass\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();
        let session_id = "sess-hits";

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Token bug", "body": "verify_token has a known workaround for a bug." })).unwrap();

        let gotchas_result = call_tool(AccessMode::Advisor, "list_gotchas", &json!({ "path": path, "session_id": session_id })).unwrap();
        assert!(!gotchas_result.is_error, "{:?}", gotchas_result.content);
        let symbol_result = call_tool(AccessMode::Advisor, "get_symbol", &json!({ "path": path, "name": "verify_token", "session_id": session_id })).unwrap();
        assert!(!symbol_result.is_error, "{:?}", symbol_result.content);

        let session_result = call_tool(AccessMode::Advisor, "get_session", &json!({ "path": path, "session_id": session_id })).unwrap();
        let text = &session_result.content[0].text;
        assert!(text.contains("list_gotchas"), "{text}");
        assert!(text.contains("get_symbol"), "{text}");
        // A completeness-council review flagged that list_gotchas' new
        // byte-count logging (added alongside the other 3 instrumented
        // tools) had no coverage here, unlike those three.
        assert!(text.contains("byte(s)"), "list_gotchas' log entry must report a real byte count, matching the other instrumented tools: {text}");
    }

    #[test]
    fn list_gotchas_without_session_id_counts_an_unattributed_hit_but_never_joins_another_session() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("auth.py"), "def verify_token():\n    pass\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Token bug", "body": "verify_token has a known workaround for a bug." })).unwrap();
        call_tool(AccessMode::Advisor, "list_gotchas", &json!({ "path": path })).unwrap();

        let session_result = call_tool(AccessMode::Advisor, "get_session", &json!({ "path": path, "session_id": "never-used" })).unwrap();
        assert!(session_result.content[0].text.contains("No activity recorded"), "{:?}", session_result.content);

        // ...but it does count toward the repo's knowledge hits.
        let store = crate::store::open_store(dir.path()).unwrap();
        let hits = store.session_events_for_repo(&repo_name(dir.path()), Some("hit")).unwrap();
        assert_eq!(hits.iter().filter(|e| e.session_id == UNATTRIBUTED_SESSION).count(), 1);
    }

    /// Module 7's actual differentiator, not the CRUD: a task's own
    /// `session_id` transitively pulls in everything Module 6 already
    /// correlated under it — `get_task_activity` doesn't need its own
    /// separate write path.
    #[test]
    fn get_task_activity_surfaces_everything_correlated_under_the_tasks_session_id() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def greet():\n    return 'hi'\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();
        let session_id = "task-sess-1";

        let create_result = call_tool(AccessMode::Full, "create_task", &json!({ "path": path, "title": "fix greet", "session_id": session_id })).unwrap();
        assert!(!create_result.is_error, "{:?}", create_result.content);
        let task_id: i64 = create_result.content[0].text.split_whitespace().nth(2).unwrap().trim_end_matches(':').parse().unwrap();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path, "session_id": session_id })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "greet quirk", "body": "greet has a quirk.", "session_id": session_id })).unwrap();

        let activity = call_tool(AccessMode::Full, "get_task_activity", &json!({ "path": path, "task_id": task_id })).unwrap();
        assert!(!activity.is_error, "{:?}", activity.content);
        let text = &activity.content[0].text;
        assert!(text.contains("scan_repo"), "{text}");
        assert!(text.contains("add_note"), "{text}");
    }

    #[test]
    fn get_task_activity_reports_no_session_id_for_a_task_created_without_one() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def greet():\n    return 'hi'\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        let create_result = call_tool(AccessMode::Full, "create_task", &json!({ "path": path, "title": "untracked task" })).unwrap();
        let task_id: i64 = create_result.content[0].text.split_whitespace().nth(2).unwrap().trim_end_matches(':').parse().unwrap();

        let activity = call_tool(AccessMode::Full, "get_task_activity", &json!({ "path": path, "task_id": task_id })).unwrap();
        assert!(activity.content[0].text.contains("no session_id"), "{:?}", activity.content);
    }

    #[test]
    fn create_list_and_update_task_status_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def greet():\n    return 'hi'\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        let create_result = call_tool(AccessMode::Full, "create_task", &json!({ "path": path, "title": "do the thing" })).unwrap();
        assert!(!create_result.is_error, "{:?}", create_result.content);
        let task_id: i64 = create_result.content[0].text.split_whitespace().nth(2).unwrap().trim_end_matches(':').parse().unwrap();

        let list_result = call_tool(AccessMode::Full, "list_tasks", &json!({ "path": path })).unwrap();
        assert!(list_result.content[0].text.contains("do the thing"), "{:?}", list_result.content);
        assert!(list_result.content[0].text.contains("[todo]"), "{:?}", list_result.content);

        let update_result = call_tool(AccessMode::Full, "update_task_status", &json!({ "path": path, "task_id": task_id, "status": "in_progress" })).unwrap();
        assert!(!update_result.is_error, "{:?}", update_result.content);

        let list_after = call_tool(AccessMode::Full, "list_tasks", &json!({ "path": path })).unwrap();
        assert!(list_after.content[0].text.contains("[in_progress]"), "{:?}", list_after.content);
    }

    /// Phase 4's actual payoff, exposed through the existing tool rather
    /// than a new one: a literal function-name query surfaces the symbol
    /// even though it was never embedded (with_embeddings left off), via
    /// mode=hybrid's exact-match signal.
    #[test]
    fn semantic_search_hybrid_mode_finds_an_unembedded_symbol_by_exact_name() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("auth.py"), "def verify_token_signature():\n    pass\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path, "with_embeddings": false })).unwrap();

        let dense_result = call_tool(AccessMode::Advisor, "local_semantic_search", &json!({ "path": path, "query": "verify_token_signature" })).unwrap();
        assert!(dense_result.content[0].text.contains("No matches"), "dense-only search finds nothing since nothing was embedded: {:?}", dense_result.content);

        let hybrid_result = call_tool(AccessMode::Advisor, "local_semantic_search", &json!({ "path": path, "query": "verify_token_signature", "mode": "hybrid" })).unwrap();
        assert!(!hybrid_result.is_error, "{:?}", hybrid_result.content);
        assert!(hybrid_result.content[0].text.contains("verify_token_signature"), "{:?}", hybrid_result.content);
        assert!(hybrid_result.content[0].text.contains("exact"), "the exact signal must be the one that found it: {:?}", hybrid_result.content);
    }

    /// `related_context` (Initiative 4) end-to-end over MCP: a symbol
    /// referencing another symbol elsewhere in the file must surface that
    /// connected symbol's own recorded gotcha, without any LLM call.
    #[test]
    fn related_context_surfaces_a_graph_connected_symbols_gotcha() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("auth.py"), "def helper():\n    pass\n\ndef seed():\n    return helper()\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Helper workaround", "body": "`helper()` has a known workaround for a bug." })).unwrap();

        let store = crate::store::open_store(std::path::Path::new(&path)).unwrap();
        let repo = crate::scan::repo_name(std::path::Path::new(&path));
        let seed_id = store.find_node(&repo, agentops_graph::NodeKind::Symbol, Some("auth.py"), Some("seed"), None).unwrap().unwrap().id;
        drop(store);

        let result = call_tool(AccessMode::Advisor, "related_context", &json!({ "path": path, "symbol_id": seed_id })).unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        assert!(result.content[0].text.contains("helper"), "{:?}", result.content);
        assert!(result.content[0].text.contains("Helper workaround"), "{:?}", result.content);
        assert!(result.content[0].text.contains("graph-connected"), "{:?}", result.content);

        // Progressive disclosure: `compact: true` must still name the note
        // (title + node id, so a caller knows what to `fetch_content` if it
        // wants the rest) but never include its body text.
        let compact_result = call_tool(AccessMode::Advisor, "related_context", &json!({ "path": path, "symbol_id": seed_id, "compact": true })).unwrap();
        assert!(!compact_result.is_error, "{:?}", compact_result.content);
        assert!(compact_result.content[0].text.contains("Helper workaround"), "compact mode must still name the note: {:?}", compact_result.content);
        assert!(compact_result.content[0].text.contains("(node "), "compact mode must still give the node id: {:?}", compact_result.content);
        assert!(
            !compact_result.content[0].text.contains("known workaround for a bug"),
            "compact mode must never include the note's body text: {:?}",
            compact_result.content
        );
    }

    #[test]
    fn related_context_reports_no_matches_for_an_isolated_symbol() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def lonely():\n    pass\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();
        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();

        let store = crate::store::open_store(std::path::Path::new(&path)).unwrap();
        let repo = crate::scan::repo_name(std::path::Path::new(&path));
        let id = store.find_node(&repo, agentops_graph::NodeKind::Symbol, Some("main.py"), Some("lonely"), None).unwrap().unwrap().id;
        drop(store);

        let result = call_tool(AccessMode::Advisor, "related_context", &json!({ "path": path, "symbol_id": id })).unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        assert!(result.content[0].text.contains("No related symbols found"), "{:?}", result.content);
    }

    #[test]
    fn related_context_compact_mode_with_a_related_symbol_that_has_no_notes_never_panics_or_mentions_deferred_bytes() {
        // A completeness-council review flagged this edge case: a related
        // symbol with zero notes attached (`m.notes.is_empty()`) combined
        // with `compact: true` -- `deferred_bytes` must stay 0 and no
        // "deferred ~" text should appear, since nothing was actually
        // skipped.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("auth.py"), "def helper():\n    pass\n\ndef seed():\n    return helper()\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();
        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        // Deliberately no add_note call -- `helper` has a real graph-connected
        // relationship to `seed` but zero notes attached to it.

        let store = crate::store::open_store(std::path::Path::new(&path)).unwrap();
        let repo = crate::scan::repo_name(std::path::Path::new(&path));
        let seed_id = store.find_node(&repo, agentops_graph::NodeKind::Symbol, Some("auth.py"), Some("seed"), None).unwrap().unwrap().id;
        drop(store);

        let result = call_tool(AccessMode::Advisor, "related_context", &json!({ "path": path, "symbol_id": seed_id, "compact": true })).unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        assert!(result.content[0].text.contains("helper"), "{:?}", result.content);
        assert!(!result.content[0].text.contains("deferred ~"), "a related symbol with no notes must never report deferred bytes: {:?}", result.content);
    }

    /// `end_session` (Initiative 5) refuses to consolidate for a
    /// `session_id` that never did anything in this repo -- the gate
    /// `run_embedding_consolidation` is deliberately never even reached
    /// for.
    #[test]
    fn report_usage_records_an_estimate_but_never_replaces_a_transcript_report() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def greet():\n    return 'hi'\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();
        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();

        let fresh = call_tool(AccessMode::Full, "report_usage", &json!({ "path": path, "session_id": "cursor-1", "agent": "cursor", "total_context_tokens": 5000, "categories": { "tool:Read": 3000 } })).unwrap();
        assert!(!fresh.is_error && fresh.content[0].text.starts_with("Recorded"), "{:?}", fresh.content);

        let store = crate::store::open_store(dir.path()).unwrap();
        let repo = repo_name(dir.path());
        store.upsert_session_report(agentops_graph::NewSessionReport { repo: repo.clone(), session_id: "cc-1".into(), source: "transcript".into(), agent: "claude-code".into(), total_context_tokens: 77, ..Default::default() }).unwrap();
        let ignored = call_tool(AccessMode::Full, "report_usage", &json!({ "path": path, "session_id": "cc-1", "agent": "cursor", "total_context_tokens": 1 })).unwrap();
        assert!(!ignored.is_error && ignored.content[0].text.starts_with("Ignored"), "{:?}", ignored.content);

        let rows = store.session_reports_for_repo(&repo).unwrap();
        let get = |id: &str| rows.iter().find(|r| r.report.session_id == id).unwrap().report.clone();
        assert_eq!((get("cursor-1").source.as_str(), get("cursor-1").categories["tool:Read"]), ("agent", 3000));
        assert_eq!((get("cc-1").source.as_str(), get("cc-1").total_context_tokens), ("transcript", 77), "the transcript row must be unchanged");
    }

    #[test]
    fn end_session_reports_nothing_to_consolidate_for_an_unused_session_id() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def greet():\n    return 'hi'\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();
        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();

        let result = call_tool(AccessMode::Full, "end_session", &json!({ "path": path, "session_id": "never-used" })).unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        assert!(result.content[0].text.contains("nothing to consolidate"), "{:?}", result.content);
    }

    /// End-to-end over MCP: a session that did real work (scan_repo with a
    /// session_id) is a valid `end_session` call -- it must not error even
    /// though a single freshly-scanned tiny repo has far fewer than
    /// `MIN_REPLAY_PAIRS` plasticity-bearing edges yet, so the honest
    /// outcome here is a graceful skip, not a promoted model. The heavier
    /// "enough real signal to actually train and promote" path is already
    /// covered by `agentops-embeddings-train`'s own
    /// `consolidate_trains_and_promotes_on_a_first_real_run` test; this
    /// test's job is only the MCP tool wiring (session gating, dispatch,
    /// response formatting), not re-proving the ML internals.
    #[test]
    fn end_session_runs_consolidation_when_the_session_did_real_work() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def greet():\n    return 'hi'\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();
        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path, "session_id": "sess-e2e" })).unwrap();

        let result = call_tool(AccessMode::Full, "end_session", &json!({ "path": path, "session_id": "sess-e2e" })).unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        assert!(result.content[0].text.contains("Consolidation skipped:"), "a tiny fresh repo has too few plasticity-bearing pairs to train on yet: {:?}", result.content);

        let repo = crate::scan::repo_name(dir.path());
        if let Some(home) = dirs::home_dir() {
            let _ = std::fs::remove_dir_all(home.join(".agentops").join("models").join(&repo));
        }
    }

    /// `mode=gist_then_detail` (Initiative 2) end-to-end over MCP: a scan
    /// with embeddings enabled indexes the generated overview DocSection as
    /// its own searchable node, and a query matching it must return real
    /// results, not "No matches" -- the whole point of Initiative 2 being
    /// that docgen's output stops being search-invisible.
    #[test]
    fn semantic_search_gist_then_detail_mode_returns_real_results_after_a_scan() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def greet():\n    return 'hi'\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path, "with_embeddings": true })).unwrap();

        let result = call_tool(AccessMode::Advisor, "local_semantic_search", &json!({ "path": path, "query": "repository overview symbols indexed", "mode": "gist_then_detail" })).unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        assert!(!result.content[0].text.contains("No matches"), "the indexed overview section must be findable: {:?}", result.content);
    }

    /// `graph_expand` (Initiative 0) is opt-in over the MCP surface:
    /// omitting it must leave the ranking/fused score untouched, and passing
    /// it must not error even for a lone symbol with no `Affects`/
    /// `References` edges -- it trivially becomes its own PPR seed (nonzero
    /// self-restart mass), so the *text* does gain a `graph` annotation, but
    /// the underlying `fused_score` and hit identity/order must be identical
    /// either way, since there's no second node for activation to actually
    /// redistribute toward.
    #[test]
    fn semantic_search_hybrid_mode_accepts_graph_expand_without_erroring_or_changing_the_fused_score() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("auth.py"), "def verify_token_signature():\n    pass\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();
        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path, "with_embeddings": false })).unwrap();

        let default_result = call_tool(AccessMode::Advisor, "local_semantic_search", &json!({ "path": path, "query": "verify_token_signature", "mode": "hybrid" })).unwrap();
        let expanded_result = call_tool(AccessMode::Advisor, "local_semantic_search", &json!({ "path": path, "query": "verify_token_signature", "mode": "hybrid", "graph_expand": true })).unwrap();
        assert!(!expanded_result.is_error, "{:?}", expanded_result.content);
        assert!(expanded_result.content[0].text.contains("verify_token_signature"), "{:?}", expanded_result.content);
        assert!(expanded_result.content[0].text.contains("score 0.0328"), "the fused score itself must be unaffected by graph_expand: {:?}", expanded_result.content);
        assert!(!default_result.content[0].text.contains("graph "), "graph_expand off must never render a graph-score annotation: {:?}", default_result.content);
        assert!(expanded_result.content[0].text.contains("graph "), "graph_expand on must render the annotation once a node has nonzero PPR mass: {:?}", expanded_result.content);
    }

    #[test]
    fn format_citation_trail_renders_a_real_two_hop_trail_with_directional_arrows() {
        // A completeness-council review flagged that the citation-rendering
        // format (the "via: A --[Relation]--> B" trail) had zero test
        // coverage despite being new, user-facing output. Exercising this
        // through `search_hybrid`'s real seed-selection dynamics turned out
        // impractical (a graph-connected hit in a small fixture becomes a
        // seed itself, with an empty path) -- test the extracted rendering
        // function directly against hand-built hops instead.
        fn node(id: i64, name: &str, path: &str, start_line: i64) -> agentops_graph::Node {
            agentops_graph::Node {
                id,
                kind: NodeKind::Symbol,
                repo: "demo".into(),
                path: Some(path.into()),
                name: Some(name.into()),
                container: None,
                start_line: Some(start_line),
                end_line: Some(start_line + 1),
                content: None,
                curated: false,
                prominence: agentops_graph::NodeProminence::Full,
                curation_reason: None,
                memory_class: agentops_graph::MemoryClass::Durable,
                class_until: None, applies_to: None, provenance: Default::default(),
                last_touched_at: None,
            }
        }
        let path = vec![
            agentops_retrieval::GraphPathHop { relation: agentops_graph::EdgeRelation::Affects, forward: true, node: node(2, "mid", "b.rs", 10) },
            agentops_retrieval::GraphPathHop { relation: agentops_graph::EdgeRelation::References, forward: false, node: node(3, "target", "c.rs", 20) },
        ];

        let rendered = format_citation_trail(Some(&path));
        assert!(rendered.contains("via:"), "{rendered}");
        assert!(rendered.contains("--[Affects]--> mid (b.rs:10)"), "{rendered}");
        assert!(rendered.contains("<--[References]-- target (c.rs:20)"), "{rendered}");

        assert_eq!(format_citation_trail(None), "", "no path must render nothing");
        assert_eq!(format_citation_trail(Some(&[])), "", "an empty path (hit is itself a seed) must render nothing");
    }

    #[test]
    fn get_session_reports_no_activity_for_a_session_id_never_used() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def greet():\n    return 'hi'\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        let result = call_tool(AccessMode::Full, "get_session", &json!({ "path": path, "session_id": "never-used" })).unwrap();
        assert!(!result.is_error);
        assert!(result.content[0].text.contains("No activity recorded"), "{:?}", result.content);
    }

    #[test]
    fn get_session_guide_falls_back_to_a_repo_briefing_for_a_fresh_session() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("main.py"), "def greet():\n    return 'hi'\n").unwrap();
        let path = dir.path().to_string_lossy().to_string();

        call_tool(AccessMode::Full, "scan_repo", &json!({ "path": path })).unwrap();
        call_tool(AccessMode::Full, "add_note", &json!({ "path": path, "title": "Watch out", "body": "A real gotcha to show up in the briefing.", "note_type": "gotcha" })).unwrap();

        let result = call_tool(AccessMode::Full, "get_session_guide", &json!({ "path": path, "session_id": "never-used" })).unwrap();
        assert!(!result.is_error, "{:?}", result.content);
        assert!(result.content[0].text.contains("## Repo"), "{:?}", result.content);
        assert!(result.content[0].text.contains("Watch out"), "{:?}", result.content);
    }

    #[test]
    fn get_session_guide_reports_clearly_when_nothing_exists_at_all() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().to_string_lossy().to_string();

        let result = call_tool(AccessMode::Full, "get_session_guide", &json!({ "path": path, "session_id": "never-used" })).unwrap();
        assert!(!result.is_error);
        assert!(result.content[0].text.contains("call scan_repo first"), "{:?}", result.content);
    }
}
