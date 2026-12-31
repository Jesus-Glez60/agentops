# MCP and REST contracts

Every MCP tool AgentOps defines, which surface exposes it, and under which access mode. Read this before adding a tool, changing a tool's arguments, or pointing a client at a server.

The measured inventory behind this doc is [survey/mcp-inventory.md](survey/mcp-inventory.md); counts are re-derived by `docs/engineering/scripts/mcp-tools.sh`. Where this doc and the survey differ, this doc is newer.

## Tool tables

Tools are defined in four places. Each surface composes some of them.

| Table | Defined in | Tools | Access mode | MCP annotations |
| --- | --- | --- | --- | --- |
| Core | `tool_specs` in `agentops-core/crates/agentops-mcp/src/tools.rs` | 22 | yes, `ToolSpec.access` | yes |
| docbrain | `docbrain-core/crates/docbrain-mcp/src/tools.rs` | 12 | hosted `/mcp` only, for 2 tools (`HOSTED_FULL_ONLY_TOOLS`) | yes |
| Semantic index | `agentops-core/crates/agentops-heavy-mcp/src/tools.rs` | 4 | no | yes |
| Hosted-only | `agentops-core/crates/agentops-heavy-api/src/mcp_http.rs` | 2 | `unregister_repo` is Full-only | yes |

40 distinct names exist (`consolidate_model` is no longer exposed; ADR 0042). No name appears in two tables: collisions were renamed before the tables were merged (module doc of `agentops-core/crates/agentops-mcp-server/src/lib.rs`):

| Old name | Table | New name | Kept by |
| --- | --- | --- | --- |
| `semantic_search` | core | `local_semantic_search` | semantic index |
| `get_changelog` | core | `list_scans` | docbrain |
| `search_docs` | semantic index | `search_docs_indexed` | docbrain |
| `index_docs` | semantic index | `index_docs_indexed` | docbrain |

## Surfaces

| Surface | Transport | Tables | Advisor | Full | Auth |
| --- | --- | --- | --- | --- | --- |
| `agentops-mcp-server` | stdio | core + docbrain (+ semantic index if `AGENTOPS_QDRANT_URL` is set) | 26 (30) | 34 (38) | none; local process |
| `POST /mcp` on `agentops-server` | Streamable HTTP, stateless | core + docbrain + hosted-only | 25 | 36 | session or personal API key (`require_tenant_auth`) |
| `GET /tools`, `POST /tools/{name}` | REST | core | 14 | 22 | instance key `AGENTOPS_API_KEY_HASH`, or none if unset |
| `GET /docbrain/tools`, `POST /docbrain/tools/{name}` | REST | docbrain | 12 | 12 | instance key |
| `agentops serve` | stdio | core | 14 | 22 | none |
| `agentops docbrain-serve` | stdio | docbrain | 12 | 12 | none |

`agentops connect` registers `agentops-mcp-server` with the client, or the hosted `/mcp` URL with `--remote`. The two CLI stdio servers predate the merge (`findings.md` F17, won't fix).

Hosted `/mcp` excludes the semantic-index table. Qdrant has no tenant concept, so those tools would need "tenant-safe `SemanticIndex` threading" first (`mcp_http.rs` module doc).

The `agentops-heavy-api` router can also mount its own `/tools` with the semantic-index table. `agentops-server` builds it without that route, to avoid a duplicate-route panic in `Router::merge`.

## Wire protocol

All MCP surfaces hand-roll JSON-RPC 2.0 instead of using an SDK. The core and docbrain copies are "deliberately duplicated, not shared" so the two products version independently (`agentops-core/crates/agentops-mcp/src/protocol.rs` module doc).

| Item | Value |
| --- | --- |
| Protocol version | `MCP_PROTOCOL_VERSION = "2024-11-05"` |
| Methods | `initialize`, `tools/list`, `tools/call` |
| Capabilities | `{ "tools": {} }` only; no resources, prompts or streaming |
| stdio framing | one JSON message per line (`run_stdio`) |
| HTTP framing | one JSON response per `POST`; no SSE |
| Notification (no `id`) | stdio: no reply. HTTP: `202 Accepted`, empty body. |
| Unknown method | JSON-RPC error `-32601` |
| `tools/call` without `name` | JSON-RPC error `-32602` |
| Unparseable request | JSON-RPC error `-32700` with "parse error"; HTTP also returns 400 |

All five servers use the JSON-RPC parse-error code -32700 (fixed for `findings.md` F34).

`serverInfo.name` differs per surface: `agentops-mcp`, `agentops-mcp-server`, or `agentops-heavy-api` on hosted `/mcp`.

### Tool results

Every tool returns a `CallToolResult`: one `text` content block and an `isError` flag. No tool returns structured JSON content. Failures are results, not protocol errors:

| Case | MCP surfaces | REST `POST /tools/{name}` |
| --- | --- | --- |
| Handler error | `isError: true`, full error chain (`{e:#}`) | 200 with the error result |
| Full-only tool in Advisor mode | `isError: true`, "requires Full access mode" | 200 with the error result |
| Unknown tool | `isError: true`, "unknown tool" | 404, `{ "error": ... }` |

On `agentops-mcp-server`, a Full-only tool called in Advisor mode reports "unknown tool". `Dispatch::call_tool` checks the mode-filtered listing before it reaches `call_tool`'s refusal.

The error chain uses `{e:#}` because a bare `{e}` showed only "db error" for Postgres failures (comment in `call_tool`).

## Access modes

`AccessMode` has two values (`agentops-core/crates/agentops-mcp/src/tools.rs`):

- `Advisor`: the default. Read tools plus three knowledge-writing tools.
- `Full`: everything.

The default is `Advisor` because the MCP client can be any editor or agent, and the server cannot know or trust which (`questions.md` A-5).

A Full-only tool is both hidden and refused. `list_tools(mode)` omits it; `call_tool` refuses it as a "defensive backstop" for a client that calls a tool it was never shown.

The core table is gated everywhere. On hosted `/mcp` only, `unregister_repo`, `scrape_library` and `sync_changelogs` are also Full-only (`HOSTED_FULL_ONLY_TOOLS`, ADR 0041); every other docbrain, semantic-index and hosted-only tool is available in both modes. The local stdio server does not gate them, since its user owns the machine. The web Libraries page is gated differently: scraping and syncing need the per-user `libraries.manage` capability, and the org's mode does not apply.

### Where the mode comes from

| Surface | Source | Read |
| --- | --- | --- |
| `agentops-mcp-server`, CLI `serve` | `AGENTOPS_ACCESS_MODE` env var, default `advisor` | at start |
| REST `/tools` | same env var | at start |
| Hosted `/mcp` | `organizations.mcp_access_mode`, default `'advisor'` (`agentops-core/crates/agentops-teams/src/lib.rs`) | every call (`resolve_access_mode`) |

An org admin changes the hosted mode with `PUT /team/mcp-access-mode`. Hosted `/mcp` falls back to the process mode when no teams store is configured. REST `/tools` takes only the instance key, so its caller is the operator and one process-wide mode fits; hosted `/mcp` is multi-tenant (ADR 0039).

### Knowledge writes in Advisor mode

Three core write tools are Advisor-mode on purpose. The comment on `add_note` explains: Advisor mode "exists to block destructive/costly actions"; recording a gotcha or decision is neither. `ingest_notes` uses "same reasoning". `persist_blueprint_doc` is in Advisor mode for the same reason (author answer A-8).

Read tools also write, in a small way. Calls such as `get_symbol` and `list_gotchas` record a "hit" session event, under `session_id` or `UNATTRIBUTED_SESSION` ("unattributed") when none is passed (`maybe_record_session_event`).

## Tool inventory

`*` marks a required input. R/W for the core table comes from `read_only_hint`. For docbrain and semantic-index tools it comes from reading each handler.

### Core tools

| Tool | Access | R/W | Inputs | Returns |
| --- | --- | --- | --- | --- |
| `status` | Advisor | R | `path*` | Last scan's counts plus the repo-state summary, or "no scans recorded yet". A non-active lifecycle state, or for an idle active repo a sunset suggestion (H6). |
| `set_repo_lifecycle` | Full | W | `path*`, `state*` (`active`, `sunset`, `deprecated`, `archived`), `reason` | "<repo> is now <state> (was <state>)", or, for an active repo set active, its inactivity notice dismissed (H6). |
| `review_repo` | Advisor | R | `path*`, `offset`, `limit` (50, at most 200) | A Markdown review before archiving: header, memories, promoted marks, snippet candidates, how to promote (H6). |
| `review_changes` | Advisor | R | `path*`, `diff*` (`git diff -U0`), `files` (path → new-side text; data, never read from disk), `outlines` (path → `{precise, symbols: [{name, container, start_line, end_line, source}]}`, source only on touched symbols; what the CLI sends, since whole files overran the request limit), `per_symbol_cap`, `per_run_cap`, `created_before` (replays: only memories created before this UTC `YYYY-MM-DD HH:MM:SS`), `strict_dates` (with it: also leave out memories of unknown creation time), `similarity` (off unless set here or in `.agentops/review.toml`; cosine >= 0.80, test symbols skipped) | Code review R1: a summary, then `result: {findings, overflow, hidden, touched, not_indexed, notices, last_scan, pack}`. Findings are `info` attention findings: a decision or gotcha whose `Affects` edge to a touched symbol names it specifically, capped per symbol and per run; dismissed fingerprints are hidden. No model call; the caller judges with the pack. |
| `relink_report` | Advisor | R | `path*`, `limit` (200) | Every `Affects` edge whose note fails `names_specifically` for its symbol (mostly links the old word-only matcher made, possibly some an older `--llm-match` ingest kept, which a re-ingest won't restore), grouped by note; `result: {count}`. |
| `relink_apply` | Full | W | `path*` | Deletes exactly what `relink_report` lists, recomputed at call time; `result: {removed}`. Only after the user reviewed the report. |
| `review_stats` | Advisor | R | `path*` | Reaction counts by category and state, then precision = accepted / (accepted + dismissed) with `resolved` counted as accepted, and its 95% Wilson interval; "not meaningful" below 30 reactions. `result:` carries the same as JSON. |
| `review_feedback` | Full | W | `path*`, `fingerprint*` (64 hex), `state*` (`accepted`, `dismissed`, `resolved`), `reason` (redacted), `category`, `session_id` | Records a reaction to a review finding by fingerprint, an insert when never seen. A dismissal hides the finding from every later review of the repo. |
| `save_snippet` | Full | W | `path*` (the source repo), `file*`, `symbol*`, `name*`, `description*`, `body*`, `files*`, `match_words*` (3-8, H7b), `session_id` | "Saved snippet <name> v<n> (node <id>) to your personal memories, from <repo> <symbol> at commit <sha>…" plus `result: {node_id, name, version, repo, commit, project_type}` (H7a, hosted only). |
| `list_snippets` | Advisor | R | `path*` (`personal`), `name` | One line per live snippet, with its lifecycle state and why (`[active: …]`, `[stale: …]`, `[archived, not offered by work-time recall: …]`, H8e); with `name`, its SKILL.md, files and `result: {node_id, needs_review, curation_reason, state, snippet}` (H7a). |
| `record_snippet_check` | Full | W | `path*` (`personal`), `name*`, `passed*`, `output` | Marks the snippet needs-review on a failed check, or clears a state a failed check set (H7a). Every check, passed or failed, is recorded as use (H8e). |
| `record_snippet_install` | Full | W | `path*` (the repo the install ran in), `name*` | Records an `agentops snippet install` as use, and the repo it ran in (H8e). The snippet is looked up in the caller's personal memories, whose checkout hosted `/mcp` passes as `personal_path`; a local server refuses. |
| `list_gotchas` | Advisor | R | `path*`, `session_id`, `query`, `tag`, `prominence` | One line per gotcha, title and node id; `Reduced` and `NeedsReview` last, marked with their reason. `prominence` (`full`, `pinned`, `reduced`, `needs_review`) keeps one curation state. `query` keeps gotchas whose title or body contains every word (case-insensitive); `tag` keeps those carrying that exact tag ([06-notes-and-consolidation.md](06-notes-and-consolidation.md), "Tags"); both combine with AND. Filtering happens in Rust, so both stores behave the same. With neither, the output is unchanged; with no match, `No gotchas match.` |
| `get_symbol` | Advisor | R | `path*`, `name*`, `file`, `session_id`, `max_chars` | Symbol source, then the gotchas and decisions that affect it, with staleness and curation markers. |
| `list_scans` | Advisor | R | `path*`, `limit` (default 10) | One line per scan with file and symbol deltas. |
| `related_context` | Advisor | R | `path*`, `symbol_id*`, `top_k`, `session_id`, `max_chars`, `compact` | Pattern-completed related symbols and their notes. |
| `fetch_content` | Advisor | R | `path*`, `id*`, `offset`, `limit` | A character slice of one node's full content. |
| `get_session_guide` | Advisor | R | `path*`, `session_id*` | Session-resume summary, at most 2,000 characters. |
| `get_session` | Advisor | R | `path*`, `session_id*` | The session's recorded events. |
| `search_sessions` | Advisor | R | `path*`, `query`, `session_id`, `event_id`, `window` (default 5, max 50), `limit` (default 20, max 100) | Full-text search over the repo's session events (H8d). The mode follows the arguments: `query` returns the events holding every word, best match first and ties newest first, each cut to 300 characters; `session_id` + `event_id` returns that event with `window` events either side, whole; `session_id` alone is `get_session`. Eval sessions are left out. |
| `list_tasks` | Advisor | R | `path*` | Tasks for the repo. |
| `get_task_activity` | Advisor | R | `path*`, `task_id*` | Events recorded under the task's `session_id`. |
| `local_semantic_search` | Advisor | R | `path*`, `query*`, `top_k`, `kind`, `mode`, `graph_expand` | Ranked hits, each starting with its node id (`#123`) for `fetch_content`; see [05-retrieval.md](05-retrieval.md). |
| `add_note` | Advisor | **W** | `path*`, `title*`, `body*`, `note_type`, `tags`, `with_embeddings`, `dry_run`, `skip_duplicates`, `session_id`, `notes_path` (local servers only; hosted `/mcp` refuses it and sets the connection's notes folder itself) | "Wrote <file> (<type>) and ingested it" with edge counts. With embeddings, the note is linked to similar memories (`SimilarTo`). `dry_run` classifies and compares against existing memories and writes nothing; `skip_duplicates` doesn't write a near-copy (cosine ≥ `DUPLICATE_MIN_SCORE`) and reinforces that memory instead. Either flag adds a final `result: {json}` line: `note_type`, `node_id`, `written`, `already_exists`, `duplicate_of`, `similar_to` (the importer reads it). |
| `ingest_notes` | Advisor | **W** | `path*`, `notes_path`, `with_embeddings`, `session_id` | Notes ingested, edges written and reinforced. |
| `persist_blueprint_doc` | Advisor | **W** | `path*`, `doc_id*`, `title*`, `markdown*`, `note_title*`, `note_type`, `session_id` | "Merged '<doc_id>' into <repo>'s Blueprint doc group." |
| `scan_repo` | Full | W | `path*`, `with_embeddings`, `session_id` | Files, symbols and dependency edges written; files and symbols pruned. |
| `explain_symbol` | Full | W, open-world | `path*`, `symbol_id*`, `session_id`, `max_chars` | The explanation, stored as a `Definition` node. Costs one LLM call. |
| `end_session` | Full | W | `path*`, `session_id*` | Embedding consolidation report; see [06-notes-and-consolidation.md](06-notes-and-consolidation.md). |
| `hand_off_session` | Full | W | `path*`, `session_id*`, `to_agent*` (`claude-code` or `codex`), `from_agent` (defaults to the client), `reason` | The receipt (`receipt_id`, `content_hash`, `from_session`, `to_agent`, `llm_fields`) and the frozen guide, as JSON (H4). From then on the session is denied, at two layers; see "Handoff" below. |
| `report_usage` | Full | W | `path*`, `session_id*`, `agent*`, `calls`, `output_tokens`, `total_context_tokens`, `peak_context`, `categories` | "Recorded agent-estimated usage", or "Ignored" when a transcript-based report already exists; agent estimates never replace one. |
| `create_task` | Full | W | `path*`, `title*`, `description`, `priority`, `assignee`, `session_id` | "Created task <id>: <title>". |
| `update_task_status` | Full | W | `path*`, `task_id*`, `status*` | "Task <id> moved to <status>". |
| `list_plans` | Advisor | R | `path*` | One line per stored plan: its id, title, and each milestone's rev and approval (ADR 0060). |
| `get_plan` | Advisor | R | `path*`, `plan_id*`, `render`, `milestones`, `merge_phase`, `head_sha`, `base_branch` | The plan as JSON (each phase with `base_sha`, `merge_approved_sha`, `merge_approved_by`, `merged_sha`), or with `render`, the Markdown an overseer presents through `ExitPlanMode`, ending in the marker the approval gate reads (`agentops-plan: <id> approve: m<id>@<rev>, …`). With `merge_phase`, `head_sha` and `base_branch`, the merge rendering of that in-review phase instead (ADR 0061): base branch, base sha, head sha and the stored report verbatim, ending in `agentops-plan: <id> merge: p<phase> head <sha> onto <branch>`; accepting it is the only way to approve a merge. |
| `create_plan` | Full | W | `path*`, `title*`, `goal`, `decided`, `session_id`, `milestones` | The created plan. Every contract is validated first (`plans::validate`); one refusal writes nothing. Milestones start unapproved. |
| `update_plan` | Full | W | `path*`, `plan_id*`, `title`, `goal`, `decided`, `milestone`, `link_decisions` | The plan after the edit. A header edit raises every milestone's rev; a milestone edit raises its own. |
| `set_phase` | Full | W | `path*`, `milestone_id*`, `phase_id`, `title*`, `contract*` | "Phase <id> written". Raises the milestone's rev; refused while the phase runs or is in review. |
| `set_phase_status` | Full | W | `path*`, `phase_id*`, `status*`, `result`, `base_sha`, `head_sha`, `merged_sha` | "Phase <id> is now <status>". Follows `plans::TRANSITIONS`; a move to running needs the milestone approved at its current rev, records `base_sha` (the base branch head the phase branch was cut from) and clears any merge approval, as does a `result`. in_review → done needs `head_sha` equal to the stored merge approval and `merged_sha`, which is recorded (ADR 0061); without either it is an error, and the phase stays in review. |
| `init_agents_md` | Full | W | `path*`, `notes_path` | "Wrote <AGENTS.md path> (NOTES_PATH: ...)". Overwrites `AGENTS.md` (gotcha 54112). |
| `generate_docs` | Full | W | `path*` | "Wrote <repo-map.md path>". |

`local_semantic_search`'s `kind` accepts all eight node kinds, parsed by `NodeKind::parse` (fixed for `findings.md` F19). `update_task_status` accepts `todo`, `in_progress`, `in_review`, `done` and `cancelled` (`parse_task_status`).

### docbrain tools

docbrain tools take no `path`. On stdio they use one SQLite file; on hosted `/mcp` they use one file per tenant (`docbrain_db_path_for_org`). See [08-docbrain.md](08-docbrain.md).

| Tool | R/W | Inputs | Notes |
| --- | --- | --- | --- |
| `list_libraries` | R | none | |
| `get_library` | R | `slug*` | |
| `discover_library` | **W**, open-world | `ecosystem*`, `name*` | Queries a package registry and registers the library if found (`add_library`). |
| `register_library` | W | `slug*`, `name*`, `docs_url*`, `github_repo`, `description` | |
| `scrape_library` | W, open-world | `slug*`, `version*`, `max_pages`, `background` | Can run as a background job. Hosted `/mcp` injects the tenant's Firecrawl key if one is stored. |
| `sync_changelogs` | W, open-world | `slug*`, `github_token`, `background` | Reads GitHub releases. |
| `get_docs` | R | `slug*`, `version*`, `max_tokens`, `include_examples` | |
| `search_docs` | R | `query*`, `slug`, `top_k`, `max_tokens`, `include_examples` | |
| `get_code_examples` | R | `node_id*` | |
| `get_changelog` | R | `slug*`, `from_version*`, `to_version*` | Library versions, unrelated to `list_scans`. |
| `list_changelog` | R | `slug*` | |
| `get_job_status` | R | `job_id*` | Polls `scrape_library` and `sync_changelogs` jobs. |

### Semantic-index tools (stdio only, with Qdrant)

| Tool | R/W | Inputs |
| --- | --- | --- |
| `semantic_search` | R | `path*`, `query*`, `top_k`, `session_id` |
| `semantic_index` | W | `path*` |
| `search_docs_indexed` | R | `slug*`, `query*`, `top_k` |
| `index_docs_indexed` | W | `slug*`, `db_path`, `org` |

The `agentops-mcp-server` module doc says `search_docs_indexed` and `index_docs_indexed` "may turn out to be redundant" with docbrain's own search.

### Hosted-only tools

`handle_tools_call` handles these before generic dispatch, because they need the tenant and app state that `call_tool`'s `(mode, name, arguments)` signature does not carry.

| Tool | Annotations | Inputs | Effect |
| --- | --- | --- | --- |
| `register_repo` | idempotent | `repo_url` or `local_id`, `name` | Registers the repo as a `Discovered`, `Pending` connection. A person still connects it in the web UI. `local_id` registers a repo with no git remote. |
| `unregister_repo` | destructive, idempotent | `id*` | Removes the connection. Graph and notes data stay; the web UI's "Remove repository" does the full cleanup. |

## Hosted path resolution

On a local surface, `path` is a filesystem path, and the store's repo key is the directory name (`repo_name`).

On hosted `/mcp`, `path` is never trusted as a literal path (`mcp_http.rs` module doc). `resolve_connection_path` (`agentops-core/crates/agentops-heavy-api/src/tenant_repo.rs`) accepts one of three forms, each only within the caller's tenant:

1. A connection id.
2. A store repo name, `<connection_id>--<tenant>`, as returned by `/gotchas` and `/search`. Only the caller's own tenant suffix is stripped.
3. A connection's `repo_url`.

It returns the checkout path `<repo_checkouts_dir>/<connection_id>--<tenant>`. The store's repo name is therefore `<connection_id>--<tenant>`, not the connection id (gotcha 54242). An unknown value returns an error result that suggests `register_repo`.

Only the `path` argument is rewritten. Arguments listed in `HOSTED_FORBIDDEN_ARGS` (currently `notes_path`) are refused with an `isError` result before dispatch, because the handler would treat them as literal server paths (`findings.md` F31).

Hosted calls run inside `spawn_blocking` and `with_shared_postgres_store`. The first avoids a nested Tokio runtime panic in the Postgres adapter. The second reuses one connection pool; per-call pools deadlocked Postgres under load (comments in `handle_tools_call`).

## Output budgets

Tools that could inline unbounded node content cap it (`agentops-core/crates/agentops-mcp/src/budget.rs`):

| Mechanism | Limit | Used by | Overflow |
| --- | --- | --- | --- |
| `cap` | `DEFAULT_CHAR_BUDGET = 4000` characters, or the call's `max_chars` | `get_symbol` (source and each note), `related_context`, `explain_symbol` | Appends "call fetch_content with id N for the full content". |
| `cap_sections` | `GUIDE_CHAR_BUDGET = 2000` characters in total | `get_session_guide` | Drops the lowest-priority sections first; no pointer, because a guide is an ephemeral summary. |
| `fetch_content` | caller's `offset`/`limit`, in characters | anyone holding a node id | Pages through the full content. |

Truncation always lands on a UTF-8 character boundary.

`compress_json` and `compress_json_then_cap` exist but no tool handler calls them yet. The doc comment calls them "staged infrastructure" and the `#[allow(dead_code)]` deliberate.

`list_gotchas` has no budget. It returns titles and ids only, so its size grows with the number of gotchas, not their length.

## Session correlation

Any core tool that accepts `session_id` records a session event under it (`maybe_record_session_event`). The id is chosen by the client; the server never issues one. Decision "Module 6 session correlation is protocol-native via session_id, not a new subsystem" records why. It adds no server or protocol concept, so it works for any MCP or REST client.

| Tool | Reads |
| --- | --- |
| `get_session` | Every event for the session, in order. |
| `search_sessions` | Events across the repo's sessions by their words, or the events around one hit. Both stores need every word to match (SQLite FTS5 `AND`, Postgres `plainto_tsquery`), unlike node `search_lexical`, where SQLite ORs. Postgres stems English words and SQLite doesn't, so a stemmed form can match on one store only. Scoped by `path`, so on a hosted server it only ever reads the caller's own tenant. |
| `get_session_guide` | A prioritized summary of the session: active task, files touched, decisions, errors, git operations, stated intent. Falls back to a repo briefing when the session has no events. |
| `get_task_activity` | Events recorded under the `session_id` stored on a task. |
| `end_session` | Requires at least one recorded event before it consolidates. |

`add_note` records a decision with event kind `decision`, which feeds the guide's "Decisions" section. Other writes record `activity`; reads record `hit`.

The same guide is built for Claude Code's `SessionStart` hook by `agentops-cli`, so the tool and the hook share one implementation (`agentops-core/crates/agentops-mcp/src/session_guide.rs` module doc). Pinned nodes are injected on every `SessionStart` and `UserPromptSubmit` (`build_pinned_context`). See [13-agent-integration.md](13-agent-integration.md).

## REST parity

REST mirrors the tool tables, not each tool:

- `POST /tools/{name}` calls the same `agentops_mcp::call_tool` the MCP surfaces use, so arguments and results are identical. The body is the tool's `arguments` object.
- `POST /docbrain/tools/{name}` does the same for docbrain.

The two REST routes differ from hosted `/mcp` in three ways:

1. Auth is the instance-wide key only; a personal API key is rejected (`check_bearer_api_key`). Without `AGENTOPS_API_KEY_HASH` the routes would be unauthenticated, so `agentops-server` refuses to start on a non-loopback address without it ([09-auth-teams-security.md](09-auth-teams-security.md), "Unset instance key").
2. `path` is a literal server path, not a connection id. The routes assume a trusted operator.
3. The mode is the process's `AGENTOPS_ACCESS_MODE`, not the org's setting.

So a hosted user cannot record a note with `POST /tools/add_note` and a personal key. `docs/vault-protocol.md` now says so; `docs/openapi.yaml` still describes `apiKeyAuth` loosely (`findings.md` F33).

`POST /repos/{id}/hooks/{event}` is the hosted half of `agentops hook-capture` (milestone 1). A remote-connected repo forwards each Claude Code hook payload there. It runs `agentops_mcp::hooks::handle`, the same function the local hook path calls, against the connection's store, and replies `{"output": <hook stdout JSON or null>}`. `event` is one of `posttooluse`, `posttoolusefailure`, `userpromptsubmit`, `sessionstart`, `pretooluse`, `subagentstart`; anything else is a 404. Auth is the same personal API key as `/repos/{id}/usage/sync` ([13-agent-integration.md](13-agent-integration.md), "Claude Code hooks").

`POST /repos/{id}/memories/scope` with `{assign: [{node_id, applies_to}]}` sets the hosts each memory is tied to, normalized. An empty list clears a scope, and an id that isn't a memory in the repo refuses the whole batch. It replies `{assigned}` (milestone 4; `classify-memories --scope --apply`). The MCP tool `set_memory_scope {path, id, applies_to}` does the same for one memory, and `add_note` takes `applies_to`. Hook payloads now carry `client_host`, the client's normalized hostname. `GET /repos/{id}/nodes/{node_id}` returns `applies_to`.

**A repo's lifecycle** (H6) is `active`, `sunset`, `deprecated` or `archived`. No row reads as `active`, and only `set_repo_lifecycle` changes it, never a scan. It refuses the personal memories connection.
- **What the states do:** `sunset` and `deprecated` are labels. `archived` freezes the repo, at the two places every scan goes through:
  - `persist_impl` refuses to write it, with "repo <repo> is archived; set_repo_lifecycle it back to active to scan". `scan_repo`, the CLI install and the hosted job all reach it.
  - A hosted indexing job (`POST /repos/{id}/index`, retry, webhook) stops before stage 2, which would delete the checkout to re-clone it. The job ends failed with that reason; the connection's status is left as it was.
- **Recall is unchanged.** It is per repo, so an archived repo's memories are never demoted elsewhere. Its portable knowledge outlives it by being copied to personal memories after `review_repo`.
- **`review_repo`** writes nothing and calls no LLM:
  - It lists the repo's gotchas and decisions (durable first, then by id, paged). Memories already copied to personal memories are marked, found by a body line `<!-- agentops:promoted-from <repo> <id> -->`; tags never reach the graph.
  - It names up to 10 symbols that memories point at (`Affects` edges) as snippet candidates.
  - The agent proposes which memories are portable, generalized, and the user approves each copy, written with `add_note personal: true`, `with_embeddings: true` and that line. Without embeddings a promoted memory loses the two personal seed slots to older embedded notes (H6 live run). Promotion copies; the memory stays in the repo.
- **Inactivity:** `status` suggests `set_repo_lifecycle sunset` for an active repo with no scan and no followed memory in 90 days. A never-scanned repo dates from its first event. Setting it active again dismisses the suggestion until there is newer activity and another 90 idle days.
  - Hosted scan dates are only as good as reindexing (gotcha 58357).
  - A follow of a personal memory is recorded under the personal repo, so a repo working mostly from personal memories can look idle.
- **Data:** `wipe_repo` clears the row and migrate-graph copies it. `unregister_repo` keeps it, as it keeps the rest of the repo's graph, so a re-attached connection keeps its state.

**Snippets** (H7a, `agentops-mcp/src/snippet.rs`) are reusable code kept as Claude Code skills in the user's personal memories, so they travel to every repo.
- **Stored as** one personal note, always a durable knowledge note. The title is `<name>: <description>`. The body is an identity marker `<!-- agentops:snippet <name> -->`, a lineage marker `<!-- agentops:snippet-lineage version=<n> repo=… commit=… project_type=… path=… symbol=… -->` (JSON string values; unknown keys ignored), the SKILL.md body, then one `<!-- agentops:snippet-file "<path>" [exec] -->` per file, each followed by a fence longer than any backtick run in it.
- **`lint`** runs on save and install:
  - `name`: 1-64 lowercase letters, digits or hyphens, no "anthropic" or "claude", not a shipped skill's name.
  - `description`: one line, 1-1024 characters, no `<`, `>` or `$ARGUMENTS`.
  - The body has the sections `## What it does`, `## Inputs`, `## Minimal example` (with a code block), `## Variants`, `## When not to use it`, in that order.
  - Files live under `scripts/`, `templates/`, `references/` or `assets/`, at most 256 KB in all. `scripts/check` is required, and only it may be executable.
- **`save_snippet`** reads the lineage from the source repo's checkout. The symbol must be in its graph and the file inside it; the commit is its HEAD, which on the hosted server is the last indexed commit. It refuses:
  - the personal repo, or a directory that isn't a git checkout;
  - text the secret gate would change, since the installed script would differ;
  - a title whose file name another snippet already takes.
  - Saving a name again bumps its version. The same title updates the note in place; a new one supersedes the old note.
  - Hosted `/mcp` sets `personal_path` and `personal_notes_path` itself, creating the personal memories on the first save, and drops any a caller sends. Without them (a local server) the tool refuses.
- **Match words** (H7b): 3-8 lowercase words of 3+ letters or digits, none of `src lib rs crates core mod main test tests index agentops`, stored as `match="a,b,c"` in the lineage marker (older readers ignore the key). They decide which files offer the snippet at work time (doc 05).
- **`record_snippet_check`:** a failure sets `NeedsReview` with the reason `snippet check failed: <first line>`, so recall stops offering it; a pass clears only that.
- **Lifecycle** (H8e, `snippet::lifecycles`): computed when read, with no LLM and nothing moved or deleted.
  - **Use** is a `memory_followed` row on the snippet's note, or its last save, install or check. Saves, installs and checks are kept by name in `snippet_use`: an install or a check has no session to record an event under.
  - **States:** active; stale after `STALE_DAYS` (30) without use; archived after `ARCHIVED_DAYS` (90). Any new use makes it active again.
  - **Exempt (always active):** a pinned snippet, and one last installed in a repo whose H6 lifecycle is active.
  - **Nothing recorded** (a snippet saved before H8e) reads as active. A date that doesn't parse is skipped, never read as old.
  - Archived snippets stay listable and installable. Work-time file cues stop offering them (doc 05, "The snippet slot"), and work out the state only once a file matches.
  - `migrate-graph` copies `snippet_use` as it was. It re-stamps session events, though, so a migration resets the date of the last follow.
- **The CLI** (`agentops snippet install|check <name>`, doc 13) calls `list_snippets`, `record_snippet_check` and `record_snippet_install` through `/mcp`.

Consolidation proposals (milestone 4, [ADR 0056](adr/0056-consolidation-proposals.md)), same auth as the hook route:
- `POST /repos/{id}/memories/consolidate` with `{session_id}` runs the session-end pass, at most 3 proposals. With `{candidates: [ids]}` it proposes exactly those dry-run candidates. Without a tenant LLM key it replies `{ran: false, reason}`, status 200; otherwise `{ran: true, log}`, the run's `consolidation_run` record.
- `POST /repos/{id}/memories/consolidate/candidates` lists the repo's unblocked merge pairs with titles and writes nothing.
- `POST /repos/{id}/memories/consolidate/requests` with `{session_id}` (H5b2) returns the session-end pass's requests, for a client that makes the model call itself on an agent with quota (`agentops consolidate --backend agent`): `{requests: [{candidate_id, digest, operation, prompt, schema, max_tokens}]}`, at most 3, writing nothing.
- `POST /repos/{id}/memories/consolidate/verdicts` with `{session_id, provider, model, items: [{candidate_id, digest, reply, input_tokens?, output_tokens?, cache_tokens?}]}` applies those replies.
  - **Trust boundary:** only the session's own open candidates count; any other is listed in `rejected`. A changed source's reply is listed in `stale` and the candidate stays open.
  - The server builds each prompt again and takes the reply only for it, then parses and writes it exactly as an API reply.
  - The provider is recorded as the client's claim (`<provider> (client)`).
- `GET /repos/{id}/memories/proposals` lists waiting proposals with their sources.
- `POST /repos/{id}/memories/proposals/{proposal_id}/accept|reject` is a person's decision. `POST .../nodes/{node_id}/curation` refuses a waiting proposal (409).
- The CLI is `agentops consolidate --session <id> | --all --dry-run | --generate <id>...`, with `--backend api|agent` (else `consolidate_backend` in `router.toml`, else `api`).

Handoff (H4), same auth as the hook route:
- `POST /repos/{id}/sessions/handoff` with `{session_id, to_agent, from_agent?, reason?, trigger?}` hands a session to another agent and replies `{receipt, guide}`, as `hand_off_session` does. The tenant's Anthropic, else Groq, key fills the guide's rejected approaches, constraints and blockers. Without one, the guide says they're missing and `receipt.llm_fields` is false. A refusal (unknown agent, already handed off, no activity) is a 500 with `{error}`. A session has at most one open handoff: the store checks and inserts in one step (an advisory lock on Postgres), so of two concurrent handoffs one gets the receipt and the other this refusal. `trigger` is `manual` (the default), `quota` or `billing`; another value is a 422. The MCP tool and the CLI always record `manual`: only the router hands off at a limit.
- `POST /repos/{id}/sessions/handoff/{receipt_id}/receive` with `{to_session, agent, content_hash}` binds the receipt to `to_session` and replies `{guide}`, as a `sessionstart` carrying the receipt would. Any refusal (taken, cancelled, expired, wrong hash or agent) is a 409 with `{error}`. The session that took the receipt can present it again and gets the guide, so a lost reply is safe to retry. The router uses it because its receiver's hooks may not run (`codex exec` skips untrusted project hooks).
- `GET /repos/{id}/sessions/{session}/handoff` replies `{handoff: {receipt_id, content_hash, from_agent, to_agent, to_session, trigger, created_at} | null}`: the session's open handoff, bound or live. This recovers a receipt whose handoff reply was lost.
- **Plans** (Super plan mode, [ADR 0060](adr/0060-plans-in-the-store.md)): `GET /repos/{id}/plans` and `GET /repos/{id}/plans/{plan_id}` read (`repos.view`). `POST /repos/{id}/plans`, `PATCH /repos/{id}/plans/{plan_id}`, `PUT /repos/{id}/plans/{plan_id}/phases[/{phase_id}]` and `POST …/phases/{phase_id}/status` write, as the MCP tools do, and need `plans.edit` (admin, member). A refusal keeps its status: 400 for an invalid contract, 404 for a plan, milestone or phase that isn't this repo's, 409 for a locked phase or a move the table refuses. `/status` (SPM2 2.2, [ADR 0061](adr/0061-merge-approval-and-worker-scope.md)) also takes `base_sha` (recorded on a move to running), `head_sha` and `merged_sha` (both required for in_review → done: 400 without them, 409 unless `head_sha` equals the stored merge approval), and replies `{phase_id, status, rev, contract, base_sha, merge_approved_sha, merged_sha}` with the frozen contract. It reads its body after the capability check, so a viewer gets 403 and a member's malformed body 400.
- `POST /repos/{id}/plans/{plan_id}/phases/{phase_id}/handoff` with `{to_agent}` (`plans.edit`, SPM2 2.1) replies `{receipt, guide}` like the session handoff route, but the guide is built from the phase contract: goal, decided, items, the done-when table, owned and forbidden paths, depends_on and exposes, the memory_ids' bodies, and earlier done phases' reports, each cut visibly (`[truncated: …]`) within its own budget (`handoff::PHASE_*_CHAR_BUDGET`, not `GUIDE_CHAR_BUDGET`), and it ends with the instruction to report in handoff-report shape. It is offered only for a running phase (409 otherwise; 404 for a phase not in the plan, 400 for an unknown agent). The body is read after the capability check (SPM2 2.3), so a viewer gets 403 whatever it sends, and malformed JSON, a non-object or a missing or non-string `to_agent` is a 400 with a JSON `error`. No LLM call, so `llm_fields` is false. The receipt is a normal one (`from_agent` `agentops-plan`, a fresh `from_session` per call), bound through `…/receive`. Locally, `handoff_cmd::hand_off_phase_here` calls `handoff::hand_off_phase` on the store.
- `POST /repos/{id}/plans/{plan_id}/approve` with `{session_id, milestones: [{id, rev}], presented}` needs `plans.approve` (admin, member). Its intended caller is the approval gate's hook, after the author accepts the rendered plan through `ExitPlanMode`; there is no MCP tool for it. `presented` is the accepted text: it must contain the plan's current rendering of those milestones, whitespace aside, or it is a 409 (a missing `presented` or a malformed body is a 400, read after the capability check, so a viewer gets 403). Then all or none in one transaction; a milestone not at its rev is a 409 and nothing is approved. `GET /repos/{id}/plans/{plan_id}?render=true` returns `{text}`, the same rendering as `get_plan render`. `approved_by` is the caller's account, or `instance API key`, never the body. ADR 0060 has the trust boundary. With `{kind: "merge", phase_id, head_sha, base_branch, presented}` (SPM2 2.2, ADR 0061) it approves one in-review phase's merge instead: `presented` must contain the phase's current merge rendering for that head and branch (409 otherwise), and the phase must still have the report and base sha it showed (409); then `merge_approved_sha` is `head_sha` and `merge_approved_by` the caller. The hook sends it for an accepted text ending in a merge marker and writes no session plan for it. An unknown `kind` is a 400.
- `POST /repos/{id}/sessions/handoff/{receipt_id}/cancel` cancels an unbound, unexpired handoff. It replies 200 for any receipt id, with `{receipt_id, state, to_session?, from_session, still_refused}`, where `state` is `cancelled`, `expired`, `bound` or `unknown` and `still_refused` is the outgoing session's refusal afterwards, or null when it can work. Auth, tenant and store errors keep their own status. It is a POST, not a DELETE, like the proposal decisions.
- A `sessionstart` payload may carry `handoff_receipt: {receipt_id, content_hash}`. The hook output then starts with the frozen guide, or with why it wasn't accepted. The envelope adds `handoff_bound` (true, false, or null when none was presented) beside `output` and `capabilities`, which always lists `handoff`.
- Once a session hands off, it is denied at two layers (`handoff::Layer`):
  - **The hook, in the checkout that handed off.** `.context/agentops-handed-off.json` lists the sessions handed off there, and only their tool calls skip the hook's client-side filter. For a listed session, every `pretooluse` returns `permissionDecision: deny`, AgentOps MCP tools included, except the Bash command `agentops handoff --cancel`, matched exactly (`hooks::CANCEL_COMMAND`). Its `userpromptsubmit` returns the reason as context, and its other events return nothing; none of them record anything. A subagent's tool calls carry the parent's `session_id`, so they are denied too. Codex's shell tool is also named `Bash` with a string `command`.
  - **The MCP server, anywhere else** (another checkout or worktree, hosted `/mcp`). Write tools called with the session's `session_id` return an error; read tools, `end_session` and `report_usage` run (`hand_off_session` passes the gate, but the store refuses a second handoff of an open session). The gate can't always see the session, and three sets of write tools escape it:
    - no `session_id` in the schema: `generate_docs`, `init_agents_md`, `record_snippet_check`, `record_snippet_install`, `relink_apply`, `set_memory_class`, `set_memory_scope`, `set_phase`, `set_phase_status`, `set_repo_lifecycle`, `update_plan`, `update_task_status`;
    - an optional `session_id`, gated only when passed: `add_note`, `create_plan`, `create_task`, `explain_symbol`, `ingest_notes`, `persist_blueprint_doc`, `review_feedback`, `save_snippet`, `scan_repo`;
    - tools hosted `/mcp` serves outside `call_tool`, never gated: `register_repo`, `unregister_repo` and docbrain's tools.

    `the_write_tools_the_handoff_gate_cant_always_see_are_the_documented_ones` pins the first two lists. The consolidate route and usage sync aren't gated.
- The deny needs the server: the hook lets a call through on a network error, a timeout (3 s) or an error reply. It is a coordination lock, not a security boundary, and the held agent can run the cancel itself before a bind. H5 (the router milestone) enforces one writer by stopping the outgoing process.
- The first session of the named agent started in the handing checkout takes the receipt. An unbound handoff lapses after `HANDOFF_TTL_HOURS` (24), and the session can work again; a bound one doesn't lapse.
- The CLI is `agentops handoff --to <agent> [--session <id> [--from <agent>]] [--reason <text>] | --cancel [--session <id>]`. `--from` is required when `--session` isn't the session the hooks last recorded in this checkout, because no store records a session's agent. A handoff through the `hand_off_session` tool leaves the same pending receipt in the checkout, from its PostToolUse hook, as the CLI does. The checkout holds one pending receipt: a handoff from another session is refused while one waits. Both paths try to keep a handoff whole or not at all (`handoff_cmd::keep_handoff`): if the receipt can't be written or the session can't be listed, the receipt is cancelled and the message says what the cancel found. Two cases leave it open, and the message says so. If the cancel itself fails, a receipt this call wrote stays, so `agentops handoff --cancel` can retry. If the hook can't read the `hand_off_session` reply, it keeps nothing; `agentops handoff --cancel --session <id>` then cancels the handoff through the server if it happened (H5b1). It finds the session's open handoff with the `GET …/sessions/{session}/handoff` route, cancels it while unbound, takes the session off the handed-off list, and refuses a bound one. It needs the session named: a bare `--cancel` never guesses, since the last-session file moves with every prompt. A listed session can't run it, because the hook exempts only the bare command. Untaken, a receipt lapses after 24 h.
- **A lost handoff reply** (H5b1): when a remote handoff call fails in transport, with no HTTP status, the handoff may still have been recorded. `agentops handoff` and the router then look up the session's open handoff and keep it if it's unbound and to the agent asked for; its guide reaches the receiver when it binds. A refusal ("already handed off", any HTTP status, any local-store error) is never adopted, so an older receipt is never presented as the new one. `CLI_PROTOCOL` is 5.
- `agentops route --task <text> [--agent claude-code|codex] [--max-turns 20] [--switch-threshold 15m] [--on-reset switch-back|ask|notify] [--permission-mode acceptEdits] [--sandbox workspace-write] [--codex-model <model>] [--turn-timeout 30m] [--max-wait 12h]` (H5a) runs a task headless, one `claude -p --output-format stream-json --verbose` or `codex exec --json` process per turn in the repo root, sending a fixed continuation prompt until the last assistant message has a line that is exactly `DONE`.
  - **Exit codes:** 0 done; 2 `--max-turns` reached; 3 stopped by a failure, a refused bind or Ctrl-C; 4 every agent spent with no known reset; 5 every agent spent and the next reset past `--max-wait` (a free Codex plan resets monthly), so the router never sleeps for weeks.
  - **Limits.** Only Claude Code's stream reports usage (`rate_limit_event`, on every turn). A turn whose final event has `status: rejected` is a quota hit; `overageStatus` is ignored, since it reads `rejected` on a mere warning. A billing error is a billing hit. A bare 429, a 5xx, `overloaded` or a network error is an outage. An outage and anything else stop the run without a handoff.
  - **Codex limits** (H5b1). `codex exec --json` reports no usage, so after each Codex turn the router reads the thread's rollout, `$CODEX_HOME/sessions/YYYY/MM/DD/rollout-…-<thread>.jsonl`. A resumed thread appends to its first file.
    - **Utilization:** the fullest window of the last `token_count` reading in the `codex` bucket. `--handoff-at` and the per-turn line therefore work for Codex too.
    - **A hit:** that reading has a window at 100% whose `resets_at` is still ahead, and the turn ended with no agent message. That's the signature of all 11 recorded hits. Not hits: a turn that finishes at exactly 100%, a full window whose reset passed, and the `premium` bucket's null-window readings.
    - With no rollout found, the turn has no reading, and the router says so. A Codex failure on its own is never a quota.
    - On a Codex session's first turn, if the hooks didn't rewrite the last-session file, the router says Codex's AgentOps hooks didn't run (trust them in `/hooks`). Without them, nothing from that session is recorded.
  - **Raw streams:** `AGENTOPS_ROUTE_RAW=<dir>` copies each turn's stdout lines to `<dir>/<agent>-<unix>.jsonl`.
  - **On a hit:** a reset within `--switch-threshold` is waited out on the same session. Otherwise the router hands off with trigger `quota` or `billing`, keeps the receipt as `agentops handoff` does (`keep_handoff`), and binds it through the receive route: for Claude Code on a fresh `--session-id` before its first turn, for Codex when `thread.started` names the session. The spent agent is benched until its latest refusing window resets, or for good when no reset is known. With both spent, it waits for the earliest reset.
  - **Reset setting:** `--on-reset`, else `.agentops/router.toml`, else `~/.config/agentops/router.toml` (`on_reset = "…"`), else `notify`. Once the starting agent's reset passes, `switch-back` hands back with trigger `manual` on a new session (a handed-off session is never resumed), `ask` asks on the terminal (no terminal: no switch), and `notify` prints and stays.
  - **One writer.** A turn's process has exited before any handoff, so the outgoing agent is stopped before the receiver starts. One router per checkout (`.context/agentops-route.lock`, holding the pid; a dead one's lock is taken over), and none in a git worktree, since a receipt binds per checkout. A separate clone of the same repo can't be detected.
  - **Stopping.** Each turn runs in its own process group. `--turn-timeout` or Ctrl-C sends it SIGTERM, then SIGKILL after 10 s. Ctrl-C cancels a receipt no session has bound; a bound one stays, and the notice names its session. A second Ctrl-C exits at once.
  - **Rehearsal:** hidden `--handoff-at <fraction>` hands off (trigger `manual`) once a Claude Code reading reaches the fraction, for a live switch without spending a limit.
- `agentops route --plan <id> [--phase <id>] [--base <branch>]` (SPM2 2.3) runs one phase of a stored plan and exits; `agentops route --plan <id> --merge <phase_id>` merges one. Both take the route lock, and neither takes `--task`. The base is `--base`, else the remote's default branch (`origin/HEAD`), else `init.defaultBranch`, else `main`. Locally it calls `plans::` on the checkout's store; on a remote repo the plan routes (`GET …/plans/{plan_id}`, `POST …/phases/{phase_id}/status`, `POST …/phases/{phase_id}/handoff`). The other `route` flags apply to the worker's turns.
  - **Which phase:** `--phase`, or the plan's first phase that isn't done. A pending or failed phase starts; an in-review one starts only with `--phase` (a send-back). A failed phase can't be sent back: it reruns.
  - **Refusals before any git change:** `git status --porcelain` shows anything (untracked files included), HEAD isn't on the base, or the store refuses the start (an unapproved milestone: 409). Then `base_sha` is recorded with the start (`plans::start_phase`, or `/status` with `base_sha`). A start whose reply is lost is re-read: if the phase is running from that `base_sha`, the run goes on.
  - **A dead run's phase:** a run writes `.context/agentops-route-plan-<plan_id>.json` (`{plan_id, phase_id, pid, started}`, one file per plan) before it starts the phase, removes it when the start is refused, and removes it when it exits, unless the phase couldn't be moved to failed (then it stays, for the next run). After the guards above, under the route lock, a run that finds its plan's file with a dead pid fails the phase it names, if still running; it leaves any other running phase alone (one moved to running by hand, or by another checkout) and says so. A plain run (no `--phase`) refuses when the next phase is running. A start error is re-read only when it may be a lost reply (`PlanStore::lost_reply`: a remote transport failure, never an HTTP status or a local-store error); a refusal ends the run.
  - **Branches:** pending → running cuts `plan/<plan_id>/p<phase_id>` from the base head (refused if it exists); failed → running recreates it from the current base head, first saving an old head that differs from the base under `refs/agentops/failed/<plan_id>/p<phase_id>/<unix-seconds>` (printed; a failure result also names the ref its branch head was saved at); a send-back (in_review → running) checks out the existing branch and passes the stored `base_sha` again. HEAD is back on the base at every exit; anything left uncommitted is stashed first.
  - **The worker:** the first turn's prompt is the phase's plan handoff guide (`hand_off_phase_here`), whose receipt the first session binds. In each session's `on_session`, before its turn proceeds, the executor calls `gate_cmd::grant_worker_scope` with the phase's owned paths; the initial session and each one after a quota or billing handoff. A received plan guide is carried whole into such a handoff's guide (not cut to `GUIDE_CHAR_BUDGET`), so the router's takeover prompt still has the done-when table and the report instruction. A lost reply to the plan handoff isn't retried (a retry would mint a second receipt); the phase fails, and the result says the first receipt may be left unbound.
  - **The checks, after the worker says DONE:** the phase must still be running at the milestone rev it started at; HEAD must be on the phase branch; every path in `git diff --name-only --no-renames base_sha...head` and in `git status --porcelain` must be under an owned path and under no forbidden one (`router::plan::owned_violations`; an owned directory covers new files under it, forbidden beats owned); nothing may be left uncommitted; and each done-when item's text must appear in the final message, whitespace collapsed. Then the phase moves to in_review with that final message, verbatim, as its result.
  - **Failure:** any refused check, a worker that stops without DONE (an error, Ctrl-C, max turns, a refused handoff) or a panic moves the phase to failed with a result saying why: the paths to have fixed by a rerun for an owned-path violation, `report incomplete` and the missing items for a short report. The phase is re-read first and failed only while it is still running (or, for a change under the run, in review): an in_review move whose reply was lost, found in review with the report, ends the run in review. A phase found in any other status (moved by hand, say) is left as is, its result untouched, and the run's failure text says so; when it is in review and its branch head is known, that text also ends with `It waits for <merge_wait>.`, the same how-to-merge line the plan pane shows (SPM2 live task 1.1, `677364d`). Codex turns run no AgentOps hooks, so for them the owned-path check is the only enforcement (advisory).
  - **Merge:** refused on a dirty tree, a missing base branch, HEAD off the base, no merge approval, a base head other than `base_sha` (no rebase: it would void the approval), or a branch head other than `merge_approved_sha`. Then `git merge --no-ff`, a check that the merge commit's parents are `base_sha` and the head, and in_review → done with `head_sha` and `merged_sha` and no `result`. A failed merge or parent check resets the base to its prior head; the phase stays in review. The merge commit's tree must also equal `git merge-tree --write-tree base_sha head` (git 2.38+). A failed done move after a landed merge leaves the merge: the next `--merge` sees a base head whose parents are `base_sha` and `merge_approved_sha` and whose tree is their clean merge, and retries only the done move.
  - **Worker permissions (required, not checked by the executor):** a Claude Code worker runs headless, so any Bash command its permission mode or allowlist doesn't cover comes back "requires approval" with no one to approve it. To prove and commit its phase it needs at least `cargo build`/`cargo check`, `agentops-test-remote`, `git add` and `git commit` allowed (this repo: `.claude/settings.local.json`). Without them the worker can only stop without DONE or report proofs it never ran (gotchas 946425, 946630). Local `cargo test`, writes under `.context/` (the gate's approval tier) or outside the working directories, and `git -C`/`cd … &&` forms were refused on SPM2 3.1b, so a worker proves its phase with `agentops-test-remote` writing under `<repo>/target/`. A worker that writes the phase report from the server also needs the MCP read tools it cites (`get_plan`, `get_session`, `fetch_content`) allowed.
  - **CLI version:** `route --plan` runs the locally installed `agentops`. A merged phase that changes the CLI side reaches the next phase's run only after `cargo install --path agentops-core/crates/agentops-cli --locked` from the merged main; a push to main deploys only the server (gotchas 235644, 331536; findings F74).
  - **Exit codes:** a run exits 0 in review and 3 failed. A merge exits 0 merged and done, and 3 when the merge landed but the done move failed (rerun `--merge` to finish). 1 is a refusal: a merge refusal leaves the base unchanged, and so does an undone merge, unless the reset itself failed: then the error says so and names the sha to reset the base to by hand; a run refusal changed nothing, except that a phase this checkout's dead run left running may have been failed first, which the run prints.

`GET /repos/{id}/recall/stats[?since=YYYY-MM-DD]` returns `recall-stats`' counts as JSON: `rows` (`source`, `memory_class`, `shown` or null for pins, `followed`), `sessions_shown`, `sessions_followed` and `total_followed` (milestone 4; [13-agent-integration.md](13-agent-integration.md), "Recording use"). Same auth as the hook route.

Dashboard REST routes such as `/gotchas`, `/local-search` and `/repos/{id}/nodes/{node_id}/curation` are separate handlers for the web UI, not tool wrappers. Their behavior can differ from the matching tool; `/local-search` is dense-only, for example ([05-retrieval.md](05-retrieval.md)).

### OpenAPI spec

`docs/openapi.yaml` is hand-written, not generated. It was added with decision "README, OpenAPI spec, llms.txt, and docbrain self-seed shipped". Any route change needs a matching manual edit. Known gaps:

- `/mcp`'s description says it exposes only the core tool set. It also exposes docbrain and the two hosted-only tools.
- `apiKeyAuth` describes both `agentops api-key generate` and `POST /auth/api-keys` keys. `/tools/*` accepts only the first kind (`findings.md` F33).
- `/tools/{name}` documents only a 200; an unknown tool returns 404.

## Adding a tool

| Kind | Where | What you get for free |
| --- | --- | --- |
| Core | one `ToolSpec` row in `tool_specs()`: `name`, `description`, `access`, `annotations`, `input_schema`, `handler` | Listing, dispatch and access gating on stdio, hosted `/mcp`, REST `/tools` and CLI `serve` |
| docbrain | `docbrain-core/crates/docbrain-mcp/src/tools.rs`, with an `annotations` value | stdio, hosted `/mcp` (per-tenant store), REST `/docbrain/tools`. A network-fetching tool must also go in `HOSTED_FULL_ONLY_TOOLS` and the web route's `MANAGE_TOOLS` |
| Needs the tenant or app state | a special case in `handle_tools_call`, plus a `ToolDefinition` added to the hosted `tools/list` | hosted `/mcp` only |

Rules for a core tool:

- Pick `access` deliberately. `Advisor` makes a write tool callable by every client by default.
- Every core tool takes `path` first. On hosted `/mcp`, only `path` is rewritten, so any other argument that names a file or directory must be validated by the handler.
- Accept `session_id` if the tool should appear in session activity, and call `maybe_record_session_event`.
- Cap any node content with `budget::cap` and the call's `max_chars`.
- Make the handler synchronous. Async surfaces already wrap `call_tool` in `spawn_blocking`.
- Declare every argument the handler reads in `input_schema`.
- Update `docs/openapi.yaml` only if a REST route changes; tools are listed at runtime by `GET /tools`.

`ToolSpec` replaced three hand-synced lists (listing, dispatch, access) that could drift (`tool_specs` doc comment).

## Open questions

None. Q5b and Q6 were answered (ADRs 0039, 0041). Related findings: F17 (CLI stdio servers, won't fix); F7, F19, F31, F33, F34 and F44 are resolved.
