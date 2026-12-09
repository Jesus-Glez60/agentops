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
