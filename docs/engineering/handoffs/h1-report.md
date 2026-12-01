# H1 handoff: provenance on memories

**2026-12-01.** Covers milestone H1 of the Hermes plan (the doc "AgentOps × Hermes: patterns to adopt and improve", Milestones tab). Facts only, each tied to a commit or a command's output. Anything not verified is marked **unverified**.

**Result:** H1 shipped in `eabb619`, deployed with `01e741e`, and records writers live. Four changes from the doc were decided with the author before building:
- Existing memories are classified first.
- An unknown origin is recorded, never demoted to NeedsReview.
- There is no `stated` origin.
- The model is joined at read time from `session_usage` instead of being stored on each memory.

The production `classify-origins --apply` ran after the author approved the dry-run counts in §2.

| Done when | Result | |
| --- | --- | --- |
| `add_note` from a Claude Code session stores agent, model and session | Agent and session are stored. The model is joined from `session_usage` after SessionEnd. Tests pass on SQLite and on Postgres. | Met for agent and session; model **unverified** live (§3) |
| A rescan leaves the columns unchanged | `set_provenance_fills_only_empty_fields_survives_a_rescan...`, on both stores | Met |
| No origin → `NeedsReview`; `legacy` stays as it was | Changed with the author: unknowns are recorded (`import` or `legacy`) and never demoted | Met as changed |
| `migrate-graph` preserves the columns | `migrate_graph_copies_class_scope_claims_proposals_and_verdicts_and_skips_unmapped_ids` now also asserts provenance (Postgres, on CI) | Met |
| `recall-stats --by-writer` prints one row per agent and model | `splits_shown_and_followed_by_writer_with_the_model_from_session_usage`; live rows in §2 | Met |
| Shared gates hold | See `h2-report.md` (the same deploy) | Met |

## 1. What shipped (`eabb619`)

- **Data model.** `Node.provenance` holds `written_by_agent`, `written_in_session` and `origin` (`agent | consolidation | import | legacy`), in both stores.
  - The columns are nullable. SQLite gets an appended `M::up`; Postgres gets `ADD COLUMN IF NOT EXISTS`.
  - `set_provenance` fills only NULL fields, so the first writer's record stands, and it errors on an unknown id.
  - It is never set by `upsert_node`.
- **Writers.** Each write path sets provenance only for a memory it created:
  - The `add_note` tool sets origin from the tags (import, consolidation, else agent), takes the session from `session_id`, and takes the agent from the MCP client's name, lowercased. The stdio server now captures `initialize.clientInfo.name` (`str::to_lowercase`). Hosted `/mcp` has no `clientInfo` and drops a caller-sent `_client`, so a caller can't name its own writer.
  - The PostToolUse hook stamps the agent and the session, but only for an `add_note` whose reply says `already_exists: false`. `set_memory_class` and `set_memory_scope` also log `memory_written`, and they never stamp (gotcha 460160). The agent was always `claude-code` here; since H3 (`c4b7148`) it is `codex` when the hook says `--agent codex`, else `claude-code`.
  - Consolidation proposals record `consolidation` and their session.
  - The MEMORY.md import records `import`.
  - A note file found on disk is recorded as `import` with an unknown writer. `ingest_vault` reports `created_ids`, so `add_note`'s own ingest never pre-empts the tool's `agent` origin.
- **`agentops classify-origins [--apply]`.** It is a dry run by default and touches only NULL origins. The rules, in order: import tag, consolidation tag (both read with `tags_of`, gotcha 460161, through the same `origin_from_tags` that `add_note` uses), else `legacy`.
  - **Changed after the apply below:** the first version also had an "`add_note` seen by the hook" rule. It took the earliest `add_note` `memory_written` event as the writer. That event is logged for re-saves too (gotcha 479619), so the rule counted re-saves as authorship. It is removed. The 48 production labels it wrote stay, and correcting them needs its own approved reset.
- **`recall-stats --by-writer`.** Splits shown and followed counts by agent, the session's model (the `session_usage` row with the most output tokens) and origin. Every response carries this data; the flag only prints it.

## 2. Production dry run

The command ran from the CI image on the app's network, with the app's `AGENTOPS_DATABASE_URL`. Production ships no CLI (gotcha 469870). Read-only:

| Rule | Memories |
| --- | --- |
| Already had an origin | 1 (note 469870, written live in this session) |
| `add_note` seen by the hook → `claude-code` | 48 |
| Import tag → `import` | 46 |
| Consolidation tag → `consolidation` | 11 |
| No evidence → `legacy` | 357 |

77% land in `legacy`, as expected: hook events exist for few sessions (gotcha 195365).

**Applied 2026-12-01** with the author's approval. The apply wrote the same counts as the dry run, and a dry run afterwards reports all 463 memories as already classified.

The live `recall/stats` writer split afterwards:

| Agent | Model | Origin | Shown | Followed |
| --- | --- | --- | --- | --- |
| claude-code | claude-opus-5-5 | agent | 44 | 0 |
| consolidation | unknown | consolidation | 5 | 0 |
| unknown | unknown | import | 41 | 1 |
| unknown | unknown | legacy | 501 | 3 |

The model join works live. Classified consolidation proposals have no session (rule 1 can't recover one), so their model reads `unknown`.

## 3. Live checks

- **New note.** Note 469870, written through `add_note` from this session, reads in production as `origin=agent`, `written_by_agent=claude-code`, `written_in_session=80a42383-…` (read-only `psql`). The agent came from the hook stamp: hosted `/mcp` has no `clientInfo`.
- **Model.** **Unverified**: it appears once this session's SessionEnd syncs its usage.
- **`clientInfo` capture.** Covered by `initialize_remembers_the_client_name_and_add_note_records_it`. **Unverified** live: no stdio client has written to production since the deploy.

## 4. Known gaps

- Subagent memories are recorded as `claude-code`, with the parent session's model. `agent_id` is in `memory_written`, but H1 doesn't store it.
- The model is the session's largest-output model, which can misattribute a subagent's model (gotcha 54236).
- A session that never reaches SessionEnd has no usage row, so its model is unknown.
- Hosted `add_note` without hooks leaves agent and session NULL. H3 didn't change that: its events carry the agent on hook calls, not on hosted `/mcp`.
- An origin from tags is a caller's assertion: anyone can add the import tag. On hosted `/mcp`, `session_id` is a caller's assertion too. It is kept, because callers pass it to correlate their activity.
- Whether to demote any unknown-origin memories is decided in the Hermes doc's section 8, using `--by-writer` data after the apply.
