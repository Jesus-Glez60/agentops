# Milestone 3a spec — recall quality

Oct 19, 2026 · @Jesus Gonzalez

## Goal and context

The recall seed finds the right memory for at least 80% of a fixed set of evaluation prompts, measured the same way before and after. Milestone 2's five-prompt check got 2 of 5.

This milestone is recall quality only. Recall on file reads, edits and errors is milestone 3b, which builds on a seed that works. It starts from `docs/engineering/handoffs/m2-report.md` (commit `d64af3b`, 2026-10-19).

**Why the seed missed** (report section 5):

- Digest doc sections took 3 of 8 slots on every prompt (F53).
- Two prompts share no words with their memory, so keyword search can't find them.
- A memory reached through a similarity link counts as one weak match and loses to keyword hits.
- Imported notes are titled with file slugs (F55).
- One "miss" recalled an older note holding the same fact, so the check undercounted.

**Decisions already made (do not revisit):**

- **Meaning-based recall on the server path.** The rule "no embedding model inside a hook" was about loading the model in a fresh local process on every call. Remote hooks are handled by the long-running server, where `LocalEmbedder` keeps the model loaded. They may embed the prompt there, within a latency budget. The local path stays keyword-only.
- Imported notes are re-titled from their descriptions, keeping node ids and edges.
- `SIMILAR_MIN_SCORE` goes to 0.82, and existing edges below it are pruned.
- A similarity neighbour inherits its source's strength instead of counting as one match.
- Digest doc sections are left out of every recall seed (plan mode, default mode and subagent).
- Hosted reindexing embeds notes, so the similarity backfill isn't a manual step (F58).

**Milestone 2 deviations, now approved:** pin lines cut at `PIN_LINE_MAX = 180`; a rescan creates missing `SimilarTo` edges but never reinforces them; the local `agentops-api` has no audit log and no set-kind route.

## Work items

Seven items. Item 0 comes first and its baseline is recorded before anything else changes, so every later item can be measured against it.

| # | Item | Main files |
| --- | --- | --- |
| 0 | Recall evaluation: a fixed prompt set, a command that scores the seed, and a baseline | `agentops-cli` (new subcommand), `agentops-retrieval` |
| 1 | Re-title imported notes from their descriptions | `agentops-graph` (rename keeping id), `agentops-cli` (`import-memory`), `agentops-heavy-api` |
| 2 | No digest doc sections in any recall seed | `agentops-retrieval/src/recall.rs`, `agentops-mcp/src/hooks.rs` |
| 3 | Similarity neighbours inherit their source's strength | `agentops-retrieval/src/recall.rs` |
| 4 | Meaning-based recall on the server path | `agentops-retrieval` (new entry point), `agentops-mcp/src/hooks.rs`, `agentops-heavy-api/src/dashboard.rs` |
| 5 | Similarity threshold 0.82, prune below it | `agentops-graph/src/similarity.rs`, `agentops-server link-similar` |
| 6 | Embed and link notes on hosted reindex | `agentops-heavy-api` (reindex job), `agentops-graph/src/similarity.rs` |

Run the evaluation after every item and record its score in the commit message. Engineering docs: `05-retrieval.md` (2, 3, 4, 5), `06-notes-and-consolidation.md` (1, 6), `13-agent-integration.md` (4). Item 4 needs an ADR that amends milestone 1's "no embeddings in hooks" decision.

## Behavior

### 0. Recall evaluation

- **The prompt set** lives in `.context/recall-eval.jsonl` (git-ignored; prompts can reveal private memories). One line per case: `{id, prompt, mode (plan|default), targets: [node_id]}`.
- **Start with 20 cases:** milestone 2's five, plus 15 more. Draft the 15 yourself from the graph: pick memories of different kinds and write a prompt someone would type when that memory matters. Phrase at least half without the memory's own words. Show me the draft before scoring anything; I'll edit it.
- **Equivalents count as hits.** A recalled node whose `SimilarTo` score with a target is at least `EQUIVALENT_MIN_SCORE` counts, and is reported as "equivalent" rather than an exact hit. This settles milestone 2's prompt 2.
- **`agentops recall-eval [--remote] [--cases <file>]`** runs every case through the same code path the hook uses (local, or the server route with `--remote`). It reports per case: rank of the first target or equivalent, whether a digest section appears, and the seed's node kinds. Overall: hit rate within the seed limit, mean reciprocal rank, and p50/p95 latency.
- **Baseline:** run it on the server before any other item and commit the summary (no prompts, no memory text) to `docs/engineering/handoffs/m3a-eval.md`.

### 1. Re-title imported notes

- A rename operation that changes a node's title and natural key in place, keeping its id, edges, tags, prominence and embedding. Re-embed, since the title is part of the text.
- `import-memory --retitle` sets each imported note's title from its frontmatter `description`, cut to a readable length at a word boundary. Notes whose description is empty keep their title and get a warning.
- Re-running the importer after a rename must still find the note (natural key plus `imported:memory-md`), not create a duplicate.
- New imports use the description as the title from the start.

### 2. No digest sections in the seed

`recall_seed` stops returning `DocSection` nodes, in every mode. Doc sections stay in search, in the gist-then-detail tier and in the repo briefing. They are summaries for orientation, not memories.

### 3. Neighbour scoring

- A neighbour reached through `SimilarTo` scores `source score × cosine × HOP_FACTOR`, not a flat one-cue value.
- If a node is reached both directly and through a hop, it keeps the higher score and both reasons.
- Still one hop, never from a doc section, and excluded, pinned and needs-review neighbours are still dropped.

### 4. Meaning-based recall on the server

- A new entry point next to `recall_seed`, which keeps its signature: it takes an optional embedder. With none, behavior is exactly `recall_seed`'s.
- **With an embedder:** embed the prompt once, find the nearest gotchas, decisions and notes by cosine (above `DENSE_MIN_SCORE`), and fuse them with the keyword candidates by reciprocal rank fusion. Then apply item 3's hop from the fused top, and item 2's rule and the exclusion rules as before.
- **Only the server passes an embedder.** `hooks::handle` gets it from the caller: the server route passes `LocalEmbedder`; the local CLI path passes none. A local hook process never loads the model.
- **Latency guard:** if embedding plus nearest-neighbour search exceeds `DENSE_TIMEOUT_MS`, drop the dense half and return the keyword result. Log it once per occurrence.
- **Warm start:** the server embeds one dummy string at startup, so the first real prompt doesn't pay the model load.
- Both the plan-mode seed and the subagent seed use it; the default-mode seed too.

### 5. Threshold and prune

- `SIMILAR_MIN_SCORE` becomes 0.82.
- `link-similar --prune` deletes `SimilarTo` edges whose stored score is below the threshold, then re-links any node left with fewer than `SIMILAR_MIN_EDGES` edges using its best neighbours above `SIMILAR_FLOOR_SCORE`.
- Report the unlinked share before and after. Memories with no edge of any kind should stay rare; if more than 5% end up unlinked, say so before changing anything else.

### 6. Embed on reindex

The hosted reindex embeds any gotcha, decision or note that has no vector, then runs `link_similar` on it. This is incremental: already-embedded, unchanged nodes are skipped. F58 is closed when a new note on the server gets its vector and edges without any manual step.

## Contracts and parameters

### Interfaces that must not change

From milestones 1 and 2: `recall_seed`'s signature; the `user_prompt` / `user_prompt:plan` tool names; the `recall_injected` format; `tags_of` reading the last line; `memory-kind:*` tags; needs-review nodes never recalled; pins first, within `PIN_BUDGET`, never silently cut; the importer idempotent on `add_note`'s natural key. And still: no embedding model in a **local** hook process.

### Evaluation output

`recall-eval` prints a table and writes JSON with `{case_id, mode, first_hit_rank, hit_type (exact|equivalent|miss), digest_in_seed, seed_kinds, latency_ms}` per case, plus `{hit_rate, mrr, p50_ms, p95_ms}` overall. The JSON lives under `.context/`; only the summary numbers go in the repo.

### Parameters

Starting values, each a named constant. Tune each with the evaluation and report the value you settle on.

| Name | Value | Why |
| --- | --- | --- |
| `EQUIVALENT_MIN_SCORE` | 0.88 | Above the 0.85–0.90 band, where the report found same-fact pairs |
| `HOP_FACTOR` | 0.8 | A neighbour of a strong match can beat a weak keyword hit, but not its own source |
| `DENSE_MIN_SCORE` | 0.55 cosine | A prompt is shorter than a note, so prompt-to-note scores run lower than note-to-note |
| `DENSE_TOP_K` | 20 | Candidates before fusion |
| Fusion | Reciprocal rank fusion, k = 60 | Standard, and needs no score calibration between keyword and dense |
| `DENSE_TIMEOUT_MS` | 250 | Keeps remote hook p95 under the 1 s target with room to spare |
| `SIMILAR_MIN_SCORE` | 0.82 | Decided; about the top quarter of pairs in milestone 2's distribution |
| `SIMILAR_MIN_EDGES` | 1 | Every memory keeps at least one association if any exists |
| `SIMILAR_FLOOR_SCORE` | 0.75 | The old threshold, used only to keep a memory from becoming unlinked |

## Done when

**Automated** (`cargo test --workspace` passes with Postgres, plus these new tests):

- [ ] `recall_seed` with no embedder returns exactly what it returned before item 4, on a fixture graph.
- [ ] No seed in any mode contains a `DocSection`.
- [ ] A neighbour of a strong match outranks a one-keyword hit, and never outranks its own source.
- [ ] With an embedder, a prompt sharing no word with a note recalls it; with a stalled embedder, the result arrives within `DENSE_TIMEOUT_MS` plus 50 ms and equals the keyword result.
- [ ] A local hook process never constructs `LocalEmbedder` (a test that fails if it does).
- [ ] Rename keeps id, edges, tags and prominence; re-running the importer after a rename creates nothing.
- [ ] Prune leaves no `SimilarTo` edge below 0.82 except floor edges, and no memory below `SIMILAR_MIN_EDGES` when a neighbour above the floor exists.
- [ ] A note added on the server gets a vector and edges after the next reindex, with no manual step.

**Measured on the server, against the evaluation set:**

- [ ] Hit rate at the seed limit is at least 80% in plan mode (16 of 20), with the baseline stated beside it.
- [ ] At least 4 of milestone 2's 5 prompts hit (exact or equivalent).
- [ ] Hook latency p95 stays under 1 s remote, and adds no more than 150 ms over milestone 2's measurement (p95 148 ms in plan mode).
- [ ] The dense timeout fired in fewer than 1% of evaluation runs.
- [ ] The unlinked share after pruning is stated, and is under 5%.

**Manual:**

- [ ] I read the re-titled notes in the web workspace and they read as titles, not slugs.

**Docs:** the engineering docs named under Work items, and the ADR amending "no embeddings in hooks".

## Out of scope

- Recall on file reads, edits and errors, session activation state, and repeat suppression (milestone 3b).
- Per-keyword rarity (IDF) weighting, unless the evaluation shows the target can't be met without it. If so, stop and say so.
- Meaning-based recall in local mode, or a local long-running process.
- Merging near-duplicate memories. Count them in the handoff instead.
- The second import pass over other projects, and the rules milestone.

## Instructions to the agent

1. Build item 0 and show me the 15 drafted evaluation prompts before scoring anything.
2. After I approve the set, record the baseline. Then propose an implementation plan for items 1 to 6 with this repo's `plan` and `audit-plan` skills.
3. Flag anything in this spec that contradicts the code or that you think is wrong.
4. After approval, one item per commit, in order, each with its tests, doc update and evaluation score.
5. If the evaluation regresses after an item, stop and report before continuing.

## Handoff report for milestone 3b

When all items are merged and measured, write `docs/engineering/handoffs/m3a-report.md` and stop. Facts with a path, commit or command output; mark anything unverified. No memory text and no evaluation prompts in it: the repo is public.

1. **What shipped:** one line per item with its commit, its evaluation score, every deviation and who approved it.
2. **Evaluation:** baseline and final hit rate, MRR and latency; per item, the change in hit rate; which cases still miss, by category (vocabulary, ranking, noise, missing memory), not by text.
3. **Final parameter values,** and for each, whether the evaluation supported it.
4. **Interfaces milestone 3b will reuse:** exact signatures of the new recall entry point, the embedder plumbing through `hooks::handle`, and the evaluation command.
5. **Inputs for recall during work:**
   - From `session_events` on the server over the last 30 days: how often `Read`, `Edit`, `Write`, `Grep` and failed tool calls occur per session (median and p95). That sets how often a work-time hook would fire.
   - How many recallable memories are reachable from a file path today: through `Affects` edges to symbols in that file, through path mentions in note text, or not at all. Give counts for the 20 most-touched files.
   - The current `PostToolUse` hook's latency, remote and local.
   - What the session guide already tracks about files touched, which an activation state could reuse.
6. **Open issues:** new findings (also in `findings.md`), what milestone 3b must not break, and questions for its spec.
