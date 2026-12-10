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

## c. Verify gate on Stop (2026-12-10, `f083b0f`)

`agentops connect --verify-gate` installs an opt-in Stop hook for Claude Code and Codex. When a turn edited a file under the repo and no check ran after the last such edit, the gate turns the stop back once, naming the repo's check command. [ADR 0058](../adr/0058-stop-may-turn-back-once.md) records why the hook may block. The behaviour is in `13-agent-integration.md` (the `Stop` row).

What changed:
- **Classifier.** `work_recall::is_verify_command` recognises tests, builds, type checks and linters. It shares its command parsing with `command_class` through `command_segments`, but it is not a cue class: a test run recalls nothing. The plan's "Verify class" would have made every `cargo test` a command cue.
- **Recording.** A matching Bash call records `verify_ran` from PostToolUse and from PostToolUseFailure, so a failed check counts. The client now forwards these calls; before, `is_relevant` dropped short Bash calls.
- **Only repo files count.** This session's own plan and scratch files were recorded as edits, by absolute path. So on a stop the client sends the repo root, as found and canonical, and the gate counts only edits under it.
- **The command named.** First a memory tagged `verify-command` (its first code span). The plan's next step, the stack's default from `build_test_commands`, became the repo's last recorded check: the server has no checkout to detect a stack from. Last comes a plain "run the repo's tests and build".
- **At most once per turn.** The gate stops on `stop_hook_active` and also on a `verify_nudged` row, because the Codex live check was skipped (the author's call) and Codex's flag hasn't been seen live.
- **Opt-in.** `--verify-gate` on `connect` and the guest connect. Connecting again without it removes only our Stop handler, and the doctor expects the gate when it is installed. `CLI_PROTOCOL` is 7.

| Check | Evidence |
| --- | --- |
| An edit without a check gets one nudge naming the command | `the_verify_gate_turns_a_stop_back_once_after_an_unchecked_edit`, which checks the plain fallback, the repo's last check (`cargo test -p app`) and a tagged memory (`agentops-test-remote --rust`) |
| An edit then a check gets none | The same test. A failed check counts too (PostToolUseFailure) |
| A second stop in the same turn is never blocked | The same test: `verify_nudged`, and `stop_hook_active` |
| The setting is off by default | Not installed without the flag; connecting without it removes only ours (`an_installed_verify_gate_is_expected_not_extra_and_removing_it_keeps_user_stop_hooks`) |
| One live session recorded | **Met, Claude Code.** `f083b0f` was deployed at 20:08 UTC, with the local CLI rebuilt. The Stop hook was added only to the untracked `settings.local.json`, then restored byte for byte. A headless session (110f8c4c) wrote `.context/h8c-live.txt` and was told to run nothing. Its stop was turned back once ("Stop hook feedback: Files in this repo changed…"). The agent said why the checks didn't apply, and its next stop went through. The server's feed shows one `Write` and one `verify_nudged` row. **Codex: unverified live** |
| Also tested | Edits outside the repo (a plan file), a turn without edits, and a stop with no root are silent. A Bash-only edit isn't seen (the documented gap). The client forwards a short `cargo test`. Codex's `turn.stop` name reaches the gate. No hook loads the embedding model (`every_store_hook_runs_without_loading_the_embedding_model`) |
| Shared gates | Rust workspace 1,550 passed, 0 failed. Snapshot v2 at `f083b0f`: 3 identical runs, work 4/20, snippet cases 0/2 with 0/2 false positives, prompt 14/20 (MRR 0.422; p50 94 ms, p95 120 ms). All equal the baseline |

**Wrap-review fixes (2026-12-10).** The wrap council found three defects in the shipped gate, fixed in one follow-up commit:
- **Turn boundary.** A turn opened by a task notification or a subagent's hand-back has no prompt row, because the client filters those prompts. Such a turn reached back into the previous one, and a nudge there silenced its unchecked edits. Every stop the gate lets through now records `turn_end`, and a turn starts after the later of the two.
- **Interrupted runs.** A check the user interrupted no longer counts, and is no longer offered as the command.
- **The nudge's wording.** It says where the command came from: a tagged memory, the last check run here, or nothing recorded. A tagged memory's Markdown heading is never taken as the command.

The test is `a_turn_without_a_prompt_row_gets_its_own_nudge_and_an_interrupted_check_doesnt_count`.

The solo review of that commit found one more hole. Claude Code fires no Stop when the user interrupts, so a nudged turn the user interrupted wrote no `turn_end`, and a later turn with no prompt row inherited its nudge. The gate now counts only a check or a nudge **since the last repo edit**. A stop with no new edit since a nudge is still never blocked; a new unchecked edit is. ADR 0058 is amended to match. Test: `an_interrupted_nudge_doesnt_silence_the_next_turn_and_a_flagless_host_isnt_nudged_twice`, which also covers a host that never sends `stop_hook_active`.

Known gaps:
- **Bash edits.** Edits made through Bash scripts (sed, codegen) leave no `file_modified` row, so the gate stays silent.
- **Codex edits.** Codex edits files through `apply_patch`. Whether those become `file_modified` rows is unverified, so on Codex the gate may never fire.
- **Non-code files.** The live run showed that any file under the repo counts, even a gitignored text file the checks never read (gotcha 673804). The cost is one extra round; a client-side `git check-ignore` filter is the fix if it proves noisy.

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

## e. Snippet lifecycle (2026-12-10, `8afdb47`)

Snippets are now active, stale or archived by use, with no LLM. Nothing is moved or deleted. The rules are in `07-mcp-and-rest-contracts.md` ("Lifecycle"):
- **Use** is a follow of the snippet's note, or its last save, install or check.
- **Stale** after 30 days without use; **archived** after 90; active again on any use.
- **Exempt:** pinned snippets, and ones last installed in a repo whose lifecycle is active.
- Archived snippets stay listable and installable. Work-time file cues stop offering them.

What changed, against the plan:
- **The state is computed when read** (`snippet::lifecycles`), so there is no state table. The plan review chose this over storing moves. It also covers the spec's dry run: nothing ever moves, and `list_snippets` shows each snippet's state and why. The planned `agentops snippet curate` report would have repeated `list_snippets`, so it wasn't built.
- **Use dates live in `snippet_use`** (migration 34), keyed by name in the personal repo. An install or a check has no session, so it can't be a session event, and the name survives `migrate-graph`'s renumbering. `migrate-graph` copies the rows as they were; Postgres `wipe_repo` clears them.
- **Saves are recorded as use too.** `Node` has no creation date, and `last_touched_at` is empty on Postgres, so the plan's "save date" fallback had nothing to read. A snippet saved before H8e, with nothing recorded, reads as active. The first deploy therefore archives nothing.
- **Installs are reported.**
  - `agentops snippet install` calls the new `record_snippet_install` with the repo's connection (protocol 6). The server resolves the repo and passes the caller's own personal checkout itself, as for `save_snippet`.
  - A failed report prints a warning and keeps the install.
  - The plan's "no remote marker" case can't happen: installing already needs the marker.
- **Recall cost.** The snippet slot works out the state only after a file matches, which is rare, so a hook that matches nothing pays nothing.
- **A date that doesn't parse is skipped.** `age_days` reads one as infinitely old, which would have archived the snippet.

| Check | Evidence |
| --- | --- |
| A test for each move | `a_snippets_state_follows_its_newest_use_and_its_exemptions`: saved 3 days ago is active, 40 is stale, 100 is archived; old but checked yesterday, or followed today, is active again |
| A test for each exemption | The same test: pinned; installed in a repo with no lifecycle row, hence active; **not** exempt once that repo is sunset |
| The dry run leaves the store unchanged | Nothing moves: the state is computed when read, and `lifecycles` writes nothing |
| `list_snippets` shows the state | `[archived, not offered by work-time recall: last saved 100 day(s) ago]` in the unit test. Hosted: `[active: last saved 0 day(s) ago]`, then `[active: installed in <repo>, an active repo]` after `record_snippet_install` (`a_snippet_is_saved_from_a_repo_into_the_callers_own_personal_memories`) |
| sql-atomic-claim stays active while used | **Met, live.** `b09ce09` was deployed at 18:46 UTC; the local CLI was rebuilt from it (protocol 6). Before: `[active: no use recorded yet]`, as it was saved before H8e. `agentops snippet install sql-atomic-claim --path .` printed no warning. After: `[active: installed in Jesus-Glez60--agentops--49c2f2401c26a680cead915491c1b933, an active repo]`. `agentops doctor hooks` still reports every hook matching with the new CLI |
| Also tested | Work-time recall skips an archived snippet and offers it again after a check (`an_archived_snippet_is_not_offered_until_it_is_used_again`). A check, even a failed one, and an install are recorded (`a_check_and_an_install_are_recorded_as_use`). `snippet_use` round-trips on SQLite and on real Postgres (`snippet_use_stamps_each_kind_and_keeps_the_rest[_on_postgres]`). `migrate-graph` copies it as it was (`migrate_graph_copies_class_scope_claims_proposals_and_verdicts_and_skips_unmapped_ids`). A teammate's install records nothing (the hosted test) |
| Shared gates | Rust workspace 1,547 passed, 0 failed. Snapshot v2 at `8afdb47`: 3 identical runs, work 4/20, snippet cases 0/2 with 0/2 false positives, prompt 14/20 (MRR 0.422; p50 95 ms, p95 114 ms). All equal the baseline |
| Known gap | `migrate-graph` re-stamps session events with the migration time, so after a migration a snippet's last follow reads as that day. Save, install and check dates are kept |

## H8 as a whole

| Check | Evidence |
| --- | --- |
| Each item's own checks hold, or the item is dropped with a recorded reason | **a:** dropped, ADR 0057. **b, c, d, e:** met, with the exceptions in their tables: b's old-protocol test wasn't built (the server's session-start warning already covers it), and c is unverified live on Codex |
| Shared gates hold after each item | b: the CLI crate only, 171/0. c, d, e: the whole workspace and 3 identical snapshot runs each, all equal to the H7 baseline (work 4/20, prompt 14/20, MRR 0.422) |

Shipped to production, in order: H8d (`9a4d9c9`, 18:16 UTC), H8e (`b09ce09`, 18:46), H8c (`f083b0f`, 20:08), all on 2026-12-10. H8a and H8b went out with the first push. `CLI_PROTOCOL` went 5 → 7.
