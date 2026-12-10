# H7 snippet library: report

H7 is the milestone after the repo lifecycle in the Hermes plan (the doc "AgentOps × Hermes", Milestones tab). This report states facts only, each tied to a file, a commit or a command's output. Anything not checked is marked **unverified**.

## 0. Step 0: a work eval that can prove something (2026-12-09)
Before any snippet code, the milestone asked for two things:
- **Freeze the gate's graph.** The work eval had fallen from 6/20 to 4/20, and each drop was re-baselined as graph drift.
- **Fix the tie-break that lost e08.** e08 is a work-eval error case: its cue is `Exit code 1 / ci test: build fail / ci test: health fail`, and its target is gotcha 104450.

The author also moved the prompt eval onto the same snapshot.

### The frozen snapshot
- **Source:** the production nightly dump of 2026-12-09, restored into a scratch pgvector container (the production image).
- **Repo only:** every row of every other repo was deleted, and the ids were kept as they are.
  - `migrate-graph` would renumber the ids and break the case targets (gotcha 450304).
  - Rows in tables without a `repo` column (`node_versions`, `scan_history_entries`, `task_links`) were deleted when their parent row was gone.
  - Every foreign key was checked for orphans afterwards; there were none.
- **Contents:** 8,335 nodes and 21,597 edges.
- **Storage:** on the eval host, mode 600. Other tenants' data isn't kept past the normal backup rotation.
- **Identity:**

| Input | sha256 |
| --- | --- |
| Snapshot (`agentops-repo-20261209.dump`) | `bafe4111c3b39d696a389a9518bcdefdfda489ccbde0dd4b68061fe2fbfee426` |
| `work-recall-eval.jsonl` (20 cases) | `b829938d7299985434c9c04ce0325848c7666705aa6dfafd127636441e59ab23` |
| `recall-eval.jsonl` (20 cases) | `ef7303e718f8855a2a89a39918d6e12420ddde58e8bd4f222f227d037385a88b` |

The case files stay untracked (`.context/`), so these hashes are how a run proves which cases it used.

### The harness
`scripts/eval-snapshot.sh` builds the CLI from a source tree and runs it against the snapshot.

**Before the first run, it checks:**
- the snapshot holds exactly the given repo key, which is also the `--path` directory name (`repo_name()`; recall drops query words found in the repo name);
- every case target exists in the snapshot.

**Each run:**
- gets a fresh `CREATE DATABASE … TEMPLATE` copy, because `recall-eval` records sessions;
- runs a fresh CLI process for each eval, with `--embed`;
- has its own output directory.

**A run fails** on:
- any `dense recall` line on stderr, meaning recall by meaning timed out or failed and fell back to keywords;
- a change of UTC date during the run, since class rules depend on it.

**Runs must agree** on `(case_id, first_hit_rank, hit)` for the work eval and on `(case_id, first_hit_rank, hit_type, deep_rank)` for the prompt eval. Any difference stops the harness.

**Safety:**
- The script never reads `AGENTOPS_DATABASE_URL`. Each eval gets a URL for the scratch container the script starts.
- The script contains no hosts, keys or passwords; the password comes from `EVAL_PG_PASSWORD`.

### Baseline at `3a827a4`

| Eval | Result, 3 identical runs |
| --- | --- |
| Work (error and file cues) | 4/20 |
| Prompt | 14/20 (14 exact), MRR 0.422, latency p50 117 ms / p95 156 ms |

- **No fallbacks:** no `dense recall` fallback in any run.
- **Same as the live gate:** both results equal the live-graph numbers last recorded.
- **The prompt number is snapshot-local:** production also seeds up to 2 personal memories (`hooks.rs:735`), which a local run leaves out.

### e08: the tie rule can't win it, so step 0 stops here
On the snapshot, e08's target is at rank 2, behind decision 53968. A throwaway diagnostic build printed each candidate's place before and after the `SimilarTo` hop. It was never committed and has been deleted.
- **The hop doesn't decide it.** Before `hop()` runs, 53968 is already ahead: fused score 0.016393 against 0.016129. The hop adds "similar to" reasons to 53968 but changes no score.
  - Note 548877's likely cause, that a hop credit puts 53968 ahead, is wrong.
  - The rule planned for step 3, which breaks ties by the order before the hop, would change nothing. It wasn't built.
- **What decides it is the per-kind keyword pools.**
  - On keywords alone (no `--embed`), both memories match "test", "build" and "health" with the same rarity strength (6.635).
  - Each keyword ranks memories only against memories of the same kind. The decision ranks near the top of the small decision pool on every keyword: keyword score 2.25.
  - The target is one of many gotchas that use those words: keyword score 0.736.
  - Neither memory has a match by meaning, so fusion keeps that order: rank 1 against rank 2, with the scores above.
- **Winning e08 means changing keyword scoring across kinds.** That's ranking work that moves other cases. Gotcha 430970 records two such attempts that traded one eval for the other. It's outside step 0, and it shouldn't be fitted to one case.

### The gate
The gate is now the snapshot run, at the step 1 numbers: **work 4/20 and prompt 14/20 (MRR 0.422)**, 3 identical runs on the snapshot above.
- **Information only:** the live-graph runs.
- **Never lower:** a lower number needs a recorded reason and the author's approval.
- **Refreshing the snapshot** needs the same. Triggers: a schema migration the snapshot can't restore into, new or changed cases, or a deliberate re-baseline.

### Known limits, unchanged
- An error cue still takes the first 20 ranked results before dropping those not matched by a keyword (`work_recall.rs:393`). A keyword match ranked below 20 can never appear.
- The eval calls `resolve_cue` directly, so it skips `on_cue`'s filter for memories scoped to other hosts.
  - Two of the 12 error-case targets are scoped to `thedamnserver` in the snapshot: 104450 (e08's) and 54102.
  - In a live session on any other host, the hook would skip both even at rank 1. The eval scores them as if the cue came from that host.

## 1. H7a: snippets become installable skills
The author split H7. H7a is the snippet itself. H7b, next, makes work-time file cues read personal memories and adds the cross-repo eval case.

### What changed from the milestone as written
- **No `extract_snippet` tool.** `review_repo`, `get_symbol` and `related_context` already give the agent everything it needs to draft one. `save_snippet` records the lineage itself and carries the instruction to show the user the whole package and save only on approval.
- **A snippet is a personal note, not a folder on the server.** It needs no new node kind or storage, it goes through the app's own write path, and it is installed locally as a folder.
- **Checks run on the user's machine** (the author's choice). The server only records pass or fail.

### What shipped
| Commit | What |
| --- | --- |
| `2acd83a` | The snippet format and `lint` (`agentops-mcp/src/snippet.rs`). The shipped skills are checked against the frontmatter rules and are reserved names. |
| `7b9af6d` | `save_snippet`, `list_snippets`, `record_snippet_check`; hosted `/mcp` sets the personal paths itself. |
| `df5b7ec` | `agentops snippet install` and `check`. |

### Done-when → proof
| Item | Proof | Result |
| --- | --- | --- |
| The linter rejects a snippet missing a required section | `lint_rejects_each_rule`, `save_refuses_an_invalid_a_redacted_or_a_colliding_snippet` | pass |
| A snippet whose check fails becomes `NeedsReview` | `a_failed_check_takes_the_snippet_out_of_recall_and_only_a_pass_brings_it_back`; live run step 5 | pass |
| A snippet extracted from a test repo records repo, commit and project type | `a_saved_snippet_records_its_lineage_and_a_new_save_supersedes_it`, `a_snippet_is_saved_from_a_repo_into_the_callers_own_personal_memories` | pass |
| Claude Code loads one snippet as a skill and uses it | live run step 4: the r6 session's `Skill` call | pass |
| Shared gates hold | Rust suite; `scripts/eval-snapshot.sh` | below |

### Gates
- **Rust:** the full suite at `df5b7ec`: 1,515 passed, 0 failed.
- **Frozen snapshot** (`scripts/eval-snapshot.sh` at `df5b7ec`, 1 run): work 4/20, prompt 14/20 (MRR 0.422), no `dense recall` fallback.
  - Every case's rank matches the step 0 baseline exactly. That's expected: the snapshot holds only this repo's rows, and snippets are personal memories.

### Live run (hosted, 2026-12-09), one go-ahead per write
1. **Draft.** From job-hunter's snippet candidates, `apply_to_application` and gotcha 54232, the agent drafted `sql-atomic-claim`.
   - It is generalized: the claim is one `UPDATE … WHERE status = 'queued' RETURNING`, a `SELECT` on the losing path tells 404 from 409, and a failure puts the row back.
   - Its `scripts/check` claims one SQLite row twice and expects exactly one win.
2. **Save** (approved). `save_snippet` wrote node 641709, v1, with lineage job-hunter `apply_to_application` at `4e0556a` (the hosted checkout's HEAD).
   - The project type came out "Unknown": `detect_stack` reads only the repo root, and job-hunter keeps its manifests in `backend/` and `apply-worker/` (gotcha 641710).
3. **Install and check.** `agentops snippet install sql-atomic-claim --yes` wrote `~/.claude/skills/sql-atomic-claim/` (with the marker; `scripts/check` 0755). `check` passed: "ok: one claim won, the second got nothing".
   - The running Claude Code session listed the new skill at once.
4. **Use.** A fresh headless session in r6-stream-hub (`43620037-6995-4ce2-8e12-2e29d097bdc9`) was asked how workers should take a job from a SQLite table so only one gets it. The skill wasn't named in the prompt.
   - Its only tool call was `Skill {"skill": "sql-atomic-claim"}`.
   - It answered with the claim `UPDATE … RETURNING` and the follow-up `SELECT`.
5. **Failure path.**
   - Editing the installed check to expect the wrong row gave the drift warning, a failed check, and the snippet marked `needs review` in `list_snippets`. The CLI said the installed skill was still active.
   - A reinstall and a passing check cleared it: "passed its check and is recalled again".
   - **Found here:** the stored reason was `exit status: 1`, not the script's `FAIL:` line, because the status came first and only the first line is kept. Fixed in the next commit: the script's output comes first, and the status goes last.

## 2. H7b: a snippet surfaces on a matching file in another repo
H7a's snippets reached another repo only through keyword prompt seeds and Claude Code's own skill matching. Work-time file cues read only the work repo's graph.

### The author's decisions
- **Snippets only, on file cues.** Other personal memories stay off them: work-time noise is content, not score (253842).
- **Declared match words.** A file matches when its path and symbol words hold at least 2 of them and at least half.
- **A slot of its own,** after the repo's memory, so the repo gates can't move.
- **Honest words.** They are drawn from the snippet's own text and frozen with every eval cue before the first run. A miss is the result, not something to tune away.

### What shipped
| Commit | What |
| --- | --- |
| `da9c593` | Match words (format, lint, `save_snippet`); `snippet::matching`; `snippet_cue` and its hook wiring. |
| `04b8a62` | `work-recall-eval` snippet and `expect_none` cases (`--personal-repo`, local only); the harness flag. |

### Known before measuring
The council found that the snippet's own vocabulary (claim, queued, status, worker, atomic) appears in agentops' claim code only as `claim` and `status`. Under the half rule, the cross-repo case may miss. That would mean declared words don't bridge two repos' vocabularies. The measurement below decides.

### Measurement (2026-12-10), words frozen before the run
- **Match words** (approved by the author from the snippet's own text): `claim, queued, worker, status, atomic`. `sql-atomic-claim` was re-saved as v2 in place: node 641709, `match=` in its lineage marker.
- **Cases** (frozen first; `work-recall-eval.jsonl` sha256 `10b4cd40…72334574`): `s01` agentops-graph-pg `lib.rs`, `s02` agentops-graph `sqlite.rs` (both expect the snippet); `n01` heavy-api `lib.rs` (a hub) and `n02` retrieval `words.rs`, both `expect_none`.
- **Snapshot v2** (sha256 `de6a0306…f0b7e60`, mode 600): the frozen 12-09 agentops rows plus one row, node 641709, read from production with one `COPY (SELECT …)`. Generated columns were left for Postgres to recompute, and the nodes sequence was reset and checked.
- **Result at `c5e237b`**, 3 identical runs, no dense fallback:
  - repo cases: work 4/20 and prompt 14/20 (MRR 0.422), identical to the step 0 baseline case by case;
  - **snippet cases: 0/2 hits, false positives 0/2.**

| case | file symbols | words found | needed |
| --- | --- | --- | --- |
| `s01` | 160 | claim, status | 3 of 5 |
| `s02` | 187 | claim, status | 3 of 5 |
| `n01` | 126 | status | (none expected) |
| `n02` | 2 | none | (none expected) |

**H7b's result: declared words don't bridge two repos' vocabularies.**
- The snippet says "queued", "worker" and "atomic" because job-hunter's code was about a job queue. agentops' claim code (`claim_shown`, `claim_hook_reply`, `bind_handoff`) does the same atomic claim with none of those words.
- The rule is safe: no false positive on the hub or the unrelated file.
- But it doesn't recall the snippet where it applies. The Done-when row "a file cue in the matching area surfaces the snippet in another repo" is **not met**.
- Tuning the words or the threshold to make `s01` pass would fit the eval to this case (430970), so it wasn't done.

## 3. H7c: does meaning find the matching files?
**Frozen before any score (2026-12-10):** `.context/snippet-match-labels.json`, sha256 `263deff2e933e2076eab69f575d52e33330c79577afed5540743a12156783897`.
- **Snippet:** 641709.
- **Positives:** agentops-graph-pg `lib.rs`, agentops-graph `sqlite.rs`, agentops-teams `lib.rs`.
- **Negatives:** every other agentops file with a symbol. Files that call or describe claims, and the trait file, are reported but still count as negatives.
- **The rule:** every positive above every negative by at least 0.02 cosine; ties fail.
- **The score:** the BGE cosine between the snippet's description, match words and body (up to "## Variants") and the file's path words plus symbol names, sorted.
- **What a pass means:** a held-out check with a second snippet, not code. A fail closes H7.
- **Not measurable:** stored symbol vectors, because nothing writes them to the graph store. Only file names embedded at measure time are scored.

### Result (2026-12-10): fail
The measurement was a throwaway example built at `0b6260b`, run twice on snapshot v2 by `~/agentops-eval/snippet-measure.sh`. Both runs gave identical scores. It covered 369 files: 3 positives and 366 negatives.

| | value |
| --- | --- |
| **gap** (lowest positive minus highest negative) | **−0.032** (rule: at least +0.02), so **fail** |
| gap without the teams file | −0.032 (unchanged) |
| positive ranks | graph `sqlite.rs` 1 (0.720), teams `lib.rs` 6 (0.687), graph-pg `lib.rs` 10 (0.680) |
| top negatives | docbrain-graph `sqlite.rs` 2 (0.712), mcp `lifecycle.rs` 3, `tools.rs` 4, `scan.rs` 5, repo-access `indexing_store.rs` 7, `proposals.rs` 8 |
| files that call or describe claims (report-only) | `work_recall.rs` 9, the graph trait 11, cli `main.rs` 13, `hooks.rs` 24, `work_recall_eval.rs` 25, `recall_stats.rs` 29, `dashboard.rs` 33 |
| rank AUC; recall@3; recall@5 | 0.990; 1 of 3; 1 of 3 |
| mean score by file size | 1-2 symbols 0.504 (157 files); 3-10 0.535 (110); 11-50 0.603 (83); 51+ 0.651 (19) |
| word rule on the same labels | 0 of 3 positives, 0 of 366 negatives |
| truncated file texts | 0 |
| embed latency | cold first call 345 ms (over the 250 ms budget), warm p95 30 ms, max 93 ms |

**What it means:**
- Meaning ranks the claim files high: an AUC of 0.99, with all three in the top 10 of 369.
- But no threshold separates them. Negatives sit between them, led by another project's SQLite store (docbrain-graph `sqlite.rs`, with no claim code; its only `ON CONFLICT` is an upsert), and then by agentops' own store and lifecycle code.
- The score follows file size and "this is a storage file" more than "this file claims a row". Big files score higher (0.65 against 0.50).
- With n_pos = 3 this is a weak test, but it fails by a wide margin under a rule written in advance. It isn't a near miss.

**H7's cross-repo row stays not met.** Neither words (H7b) nor the meaning of file names (H7c) separate a snippet's matching area. As agreed, this closes H7. What still works:
- The snippet slot itself, which is safe, with no false positives.
- Snippets reaching other repos through Claude Code's own skill matching (H7a, r6).
- Keyword prompt seeds.

**Next idea (not done):** a signal inside the code itself (statement shape, such as an `UPDATE … WHERE status` with a row-count check), or letting the user attach a snippet to files. Either needs its own plan.

### The project type (gotcha 641710), `9bf772c`
- **Snippet lineage** takes the stack of the nearest directory up from the source file: job-hunter's `backend/src/main.rs` → "Rust".
- **`review_repo`'s header** lists each top-level subfolder's stack when the root has no manifest: sorted; hidden folders, docs, examples, node_modules, target and vendor skipped.
- **Unchanged:** `detect_stack` and AGENTS.md generation.
- **Gates at `9bf772c`:** the full Rust suite (1,527 passed, 0 failed); snapshot v2 with work 4/20 and prompt 14/20, identical to the baseline case by case; snippet cases 0/2 with 0/2 false positives, as at `c5e237b`.
