# H8 Hermes ideas, round 2: report

H8 is the last milestone in the Hermes plan (the doc "AgentOps × Hermes", Milestones tab). It brings five Hermes patterns into AgentOps, each shipped and tested on its own. This report states facts only, each tied to a file, a commit or a command's output. Anything not checked is marked **unverified**.

## a. Pins once per context: dropped (2026-12-10)

H8a's spec said: "Check first whether repeating pins per prompt was a deliberate choice; no ADR says so. If it was, record why and drop this item."

It was deliberate. Three code comments say so, at `04d48cf`:
- `user_prompt_submit` in `agentops-mcp/src/hooks.rs` calls per-prompt pins the "combat context drift" mechanism.
- `build_pinned_context` in `agentops-mcp/src/session_guide.rs` says a pin is a standing directive sent from both hooks.
- `PIN_BUDGET` in `agentops-mcp/src/budget.rs` says pins resend on every prompt, and sizes the budget for that.

Planning found one more reason to keep them. SessionStart sends nothing for the `clear` and `fork` sources, so in those sessions the prompt hook is the only path for pins.

[ADR 0057](../adr/0057-pins-every-prompt.md) records the decision. The author approved dropping the item on 2026-12-10. No code changed, so the shared gates weren't run for this item.

| Check | Evidence |
| --- | --- |
| Whether per-prompt pins were deliberate was checked | Yes: the three comments above |
| If deliberate, the reason is recorded and the item dropped | Met. ADR 0057, linked from `06-notes-and-consolidation.md` (Pins) |

## b. `agentops doctor hooks` (2026-12-10)

`agentops doctor hooks [--path <repo>]` checks a repo's installed AgentOps hooks against what this CLI would install. It writes nothing. When something is wrong it prints the `agentops connect` line that fixes it and exits non-zero. Details are in `13-agent-integration.md` ("Checking installed hooks").

What changed:
- The two hook tables moved out of the install functions into `CLAUDE_HOOKS` and `CODEX_HOOKS`, with one command builder, `hook_command`, in `agentops-cli/src/main.rs`. `connect` and the doctor read the same tables. The install tests still pass, so the install output is unchanged.
- New: `agentops-cli/src/doctor_cmd.rs`, plus the `doctor hooks` subcommand.
- **No `--fix`, and no protocol route.** The plan review dropped both. `connect` already reinstalls the hooks, so the doctor prints the line instead. The server already warns at session start when the CLI's protocol is behind.
- `CLI_PROTOCOL` stays at 5: nothing on the server changed.

### Live runs

On this repo:
```
claude: /Users/jesusglez/Repos/personal/agentops/.claude/settings.json matches this CLI
codex: /Users/jesusglez/Repos/personal/agentops/.codex/hooks.json matches this CLI
  project trust: trusted
  hook review: not readable from a file; check /hooks in Codex
CLI protocol: 5 (the server warns at SessionStart when the CLI is behind it)

All AgentOps hooks match this CLI.
```
On job-hunter, a guest connect, it found the hooks in `.claude/settings.local.json`, which match. Codex has no hooks there.

| Check | Evidence |
| --- | --- |
| A test for a missing hook | `a_removed_hook_is_missing` |
| A test for a stale command | `a_changed_command_or_timeout_is_stale`, `a_codex_command_in_the_claude_file_is_stale`, `two_agentops_hooks_on_one_event_are_stale` |
| A test for an old protocol | Not built. The doctor prints the local protocol and makes no server call; the server's session-start warning is the existing check (`hooks::with_protocol_warning`) |
| A test for a clean install | `a_clean_install_has_no_findings_with_or_without_compress`, `a_guest_install_in_settings_local_json_is_found` |
| Also tested | the old format (`the_old_bare_object_format_is_reported_once_not_also_as_missing`), extra hooks with user hooks left alone, Codex trust (`codex_trust_reads_the_projects_table`), and that the doctor never writes (`hooks_on_a_clean_repo_succeeds_and_a_broken_one_fails`) |
| A live run on this repo, recorded | Met. Above |
| Shared gates | `agentops-cli`: 171 passed, 0 failed, on the server. Only the CLI changed, so the eval and latency gates have nothing new to measure; the whole-workspace run comes before merge |

## d. `search_sessions` (2026-12-10, `4738b49`)

`search_sessions` is one read-only MCP tool (Advisor) over a repo's recorded session events: prompts, tool activity, decisions and errors. It is full-text and makes no LLM call. The arguments choose the mode:
- **`query`:** events holding every word, best match first, ties newest first, each cut to 300 characters.
- **`session_id` + `event_id`:** that event, whole, with `window` events either side.
- **`session_id` alone:** the whole session, as `get_session`.

Contracts are in `07-mcp-and-rest-contracts.md`; the migration is in `03-data-model.md` (step 33).

What changed:
- **Store method.** `GraphStore::search_session_events`. The window mode slices `session_events()` in the tool and needs no store method.
- **SQLite.** A `session_events_fts` FTS5 table with triggers and a one-time backfill, appended as migration 33.
- **Postgres.** A GIN expression index on `to_tsvector('english', description)`, not a stored generated column like `nodes.search_vector`, which would rewrite the table under an exclusive lock.
  - **Unverified:** the plain `CREATE INDEX` still blocks writes to `session_events` while it builds on the first deploy. Its length on production's table isn't measured.
- **Same rules in both stores.**
  - Every word must match (SQLite `AND`, Postgres `plainto_tsquery`), unlike node `search_lexical`, where SQLite ORs (gotcha 79049).
  - Repo is filtered before the limit (gotcha 450208).
  - Eval sessions are left out. Their prefix moved from `recall_stats.rs` to `agentops_graph::EVAL_SESSION_PREFIX` (gotcha 112998).
  - Postgres stems English words and SQLite doesn't.
- **Tenant isolation.** The tool reads only the repo `path` resolves to. On hosted, `resolve_connection_path` already limits that to the caller's own tenant, so no new tenant code was needed.
- **Council agents.** Both list the tool, since a test requires every read-only tool to be listed.

| Check | Evidence |
| --- | --- |
| A past prompt is found by its words | `search_session_events_needs_every_word_and_stays_in_its_repo` (SQLite, and Postgres against a real database: a planted failing assert fired, then was reverted, per gotcha 568901); `search_sessions_finds_by_words_shows_a_window_and_reads_a_session` (tool) |
| The window around a hit returns its neighbours | The tool test: event 6 with `window` 2 returns events 4–8 and marks 6 |
| Another tenant's sessions never appear | `search_sessions_never_shows_another_tenants_sessions` (heavy-api `/mcp`, two orgs). A search in the stranger's own repo misses, and naming the owner's repo is refused |
| p95 under 300 ms on production | **Met.** `9a4d9c9` was deployed at 18:16 UTC (the container was created at 18:16:01 and was healthy). 200 sequential calls through hosted `/mcp` from the author's Mac, network included, after 10 warm-up calls, rotating 10 queries: p50 75 ms, **p95 156 ms**, max 428 ms, 0 errors. The first reply had 7 real hits for "deploy key". **Unverified:** whether the Postgres planner uses `idx_session_events_fts` (psql over ssh is blocked, gotcha 235645); the latency holds either way |
| An existing database migrates | `the_session_events_fts_migration_indexes_existing_events` (an event written at schema 32 is found after migrating) |
| Shared gates | Rust workspace: 1,541 passed, 1 failed. The failure was `verify_triggers_indexing_and_the_job_reaches_succeeded_over_http`, a leftover temp dir keyed by pid (gotcha 657769, unrelated). It passed on rerun (heavy-api 208/0). Snapshot v2 at `4738b49`: 3 identical runs, work 4/20, snippet cases 0/2 with 0/2 false positives, prompt 14/20 (MRR 0.422; p50 93 ms, p95 115 ms). All equal the H7 baseline |
