# H6 repo lifecycle: report

**2026-12-04.** H6 is the milestone after the router in the Hermes plan (the doc "AgentOps × Hermes", Milestones tab); the router itself was split off into the "Multi-agent router" project (decision 594611). This report states facts only, each tied to a file, a commit or a command's output. Anything not checked is marked **unverified**.

## 1. What changed from the milestone as written
- **Ranking is untouched.** The milestone's main rows, "an archived repo's memories rank lower" and "pins and recent follows keep their rank", assumed recall crosses repos. It doesn't: `recall_ranked_with`, `resolve_cue` and `on_cue` each take one repo, and the only cross-repo source is hosted personal memories. The author dropped those rows and chose instead to keep an archived repo's knowledge alive by copying its portable memories into personal memories.
- **No LLM classifier.** The librarian's `classify_for_library` was never measured: every scope label in `librarian-eval/labels.csv` is blank. It is also wired to the server's own key, not the tenant's (`tools.rs`, `LlmConfig::from_env`). `review_repo` calls no LLM. The agent proposes which memories are portable, and the user approves each copy.
- **Inactivity is a `status` line, not a proposal.** The consolidation proposals path is merge-shaped: accepting supersedes sources, rejecting deletes a node.
- **Unregistering keeps the lifecycle row,** as it keeps the rest of the repo's graph (`tenant_repo::unregister_repo`). The plan had it cleared, but the sync tool path can't reach Postgres. A re-attached connection keeps its old memories, so it keeps its state too, and the refusal message says how to reactivate.

## 2. What shipped
| Commit | What |
| --- | --- |
| `0e8ec9b` | `repo_lifecycle` on both stores (SQLite migration 32; Postgres `CREATE TABLE IF NOT EXISTS`). `wipe_repo` clears it; migrate-graph copies it. |
| `8bcfe5e` | `set_repo_lifecycle` (Full mode; refuses the personal connection). The freeze: `persist_impl` refuses an archived repo, and a hosted job stops before stage 2 deletes the checkout, without marking the connection failed. `status` shows a non-active state. |
| `476203a` | `review_repo`: memories (durable first, then by id, paged); promoted marks found by the `<!-- agentops:promoted-from <repo> <id> -->` line; up to 10 snippet candidates by `Affects` edges; how to promote. |
| `fef427d` | The `status` inactivity line: 90 days with no scan and no followed memory; dismissal; never-scanned repos. |

## 3. Done-when → proof
| Item | Proof | Result |
| --- | --- | --- |
| Only `set_repo_lifecycle` changes the state; a rescan doesn't | `an_archived_repo_is_never_scanned_into_and_a_rescan_keeps_its_state`, `only_set_changes_the_state_and_archiving_refuses_writes` | Met |
| An archived repo isn't scanned or reindexed | the same test (`scan_and_persist` refused, no scan row), and `verify_triggers_indexing_and_the_job_reaches_succeeded_over_http` (a reindex ends failed with "is archived" and the checkout survives) | Met |
| `review_repo` leaves the store unchanged | `a_review_lists_memories_marks_promoted_ones_names_snippet_candidates_and_writes_nothing` (node, edge and event counts, plus the lifecycle row) | Met |
| It lists memories, marks promoted ones and names snippet candidates | same test | Met |
| An inactivity line appears, and a dismissal holds until new activity | `an_idle_repo_is_suggested_for_sunset_until_dismissed_and_again_after_new_activity_and_idleness`, `status_suggests_sunset_only_for_an_active_repo_and_dates_a_never_scanned_one` | Met |
| The personal connection has no lifecycle and isn't reviewed | `the_personal_connection_has_no_lifecycle`; the review test | Met |
| Both stores and migrate-graph | `a_repo_lifecycle_round_trips_and_keeps_its_dismissal`, `a_populated_database_from_before_repo_lifecycle_migrates`, `a_repo_lifecycle_round_trips_on_postgres`, `wipe_repo_removes_only_its_own_…`, the migrate-graph test | Met |
| A real sunset repo is reviewed, memories are promoted, and one is recalled in another repo | live run, one go-ahead per write | Open |
| Shared gates hold | below | Met |

## 4. Gates (before the push)
- **Rust suite:** 1493/0. The first full run caught one real gap: the council agents must list every read-only tool, so `review_repo` was added to both prompt files.
- **Retrieval untouched:** `git diff 0043cce..HEAD` is empty for `agentops-retrieval`, `work_recall.rs` and `similarity.rs`.
- **Prompt eval:** 14/20, MRR 0.420, p95 243 ms over 200 runs. **Work eval:** 4/20 ×3. Both query the deployed build, so they confirm the baseline H6 doesn't touch.

## 5. Known limits
- Hosted scan dates are only as good as reindexing (gotcha 58357: webhooks 401 since about October), so the inactivity line will be noisy for hosted repos.
- A follow of a personal memory is recorded under the personal repo, so a repo working mostly from personal memories can look idle.
- There is no web UI for lifecycle.

## 6. Live run (job-hunter, 2026-12-04 to 12-07)
The run happened on the hosted server, with one go-ahead per write. The author's first pick was a DDS repo, but none of the DDS repos has any AgentOps data, so the run used job-hunter.

| Step | Result |
| --- | --- |
| a. `review_repo` | 12 durable memories (5 project-specific, 7 portable) and 8 snippet candidates (`.context/h6/review-job-hunter.md`). |
| b. Promotion batch 1 | The author approved 3 of 4 drafts, written to `personal--u1` as notes 605001 to 605003, with promoted-from lines for 54221, 54223, 54226 and 54232. |
| b. Check | **Failed first, then fixed.** The review marked nothing: it guessed the personal repo from the org tenant, but personal memories are keyed by user (`personal--u1`), and in SQLite mode they sit in their own graph file. Fixed in `ed2fb12` (hosted `/mcp` passes the caller's own personal checkout; gotcha 605004). The deployed fix marks all four. |
| c. `set_repo_lifecycle archived` | `status` shows "archived since 2026-12-07" with the reason. Hosted `scan_repo` is refused with the exact text. |
| d. Probe from r6 | **Failed first, then passed.** The `userpromptsubmit` hook from the r6 checkout, with a prompt sharing 8 words with the sqlx note's title, seeded two older notes instead. The promoted notes had no embeddings, so they lost the fused ranking (gotcha 610255). Re-saved with `with_embeddings: true` (same ids and content), the note came first: `[personal]`, 8 keyword hits, meaning 0.89. `review_repo`'s promotion instructions now ask for embeddings. |

**Batch 2 (E to H), 2026-12-09.** The author asked to test it with OpenRouter and Groq keys first. The live app held neither key, so the local `agentops librarian dry-run` ran with the keys in its environment for that one command. It scored the classifier against the review's 12 labeled memories (note 625941):
- Groq and OpenRouter `gpt-oss-120b` were both gated out on a long multi-topic note: one ran out of completion tokens, the other returned unwrapped JSON.
- Groq `qwen3.8-27b` reached 50% scope accuracy, with 4 failed calls.

The classifier stays unused, as decided. The author approved the agent's four drafts, written to `personal--u1` with embeddings as notes 625943 to 625946 (promoted from 54228, 54229, 54231 and 54223). A re-run of `review_repo` marks all 7 portable memories as already promoted.

**Outside H6:** r6-stream-hub has no AgentOps hooks configured (no `.claude/settings.json`), so its own Claude Code sessions don't recall anything until `agentops connect` installs them. The probe ran the same hook command by hand.
