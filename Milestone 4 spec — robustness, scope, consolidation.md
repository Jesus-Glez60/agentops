# Milestone 4 spec — robustness, scope, consolidation

Oct 24, 2026 · @Jesus Gonzalez

## Goal and decisions

Adding a memory never silently hides another. Memories tied to one machine stay quiet elsewhere. At session end, the session's progress turns into proposed durable memories that you accept or reject. This is the requirement's last phase ("session ends → consolidation"), redefined at the level of memories rather than model weights. It starts from `docs/engineering/handoffs/m3c-report.md` (2026-10-23).

**Decided (do not revisit):**

- **Robustness first.** The 3c report showed one new gotcha pushing a target from rank 1 to 32 (the hard `DENSE_TOP_K` cutoff), and another case lost to untied keyword ranks. Both are fixed before anything else, with a stability test.
- **Consolidation means memory-level proposals.** An LLM proposes merges and durable summaries; they enter as needs-review; you accept them. Nothing is accepted automatically. This follows 3b's lesson: an LLM only proposes.
- **Model training is parked.** Embedding consolidation has no training data on this graph, and the LoRA pass hangs and has no consumer (F29). An ADR records why and what would reopen it. The download hang isn't investigated.
- **Reinforcement by use is deferred.** Only "followed" is a real signal, and it's too sparse (2.8% of pointers). This milestone records it live as an event; weights don't change.
- **Memories can be scoped to a machine.** The local hook adds the hostname. 4 of the 6 non-progress noise rows were tied to one server's deploy setup or one SSH alias.

## Items

### 1. Recall robustness

- **Keyword ties.** `search_lexical` breaks ties by node id, on SQLite and Postgres, so the same graph always ranks the same. This was c09's cause.
- **No cliff at the nearest-by-meaning cutoff.** A memory's boost from meaning decays smoothly with its rank, over a wider window (`DENSE_WINDOW`), instead of all-or-nothing at 20. One new close neighbour should cost a target a few places, not 31. This was c20's cause. Propose the curve in the plan.
- **F71.** Recording an injection is insert-if-absent on (session, context, node), so parallel reads of one file inject each memory once. A losing parallel call injects nothing.
- **Stability test.** Run `recall-eval` on the 10-20 and 10-21 backups with the new code, fresh restore each. Then, on the 10-20 graph, add the 26 memories from 10-21 one at a time and record each eval target's rank after each addition.

### 2. Record "followed"

- When `fetch_content`, `get_symbol` or `related_context` names a node id already shown in that context (pin, seed or injection), record a `memory_followed` event with the node id and how it was shown (prompt seed, subagent seed, file cue, error cue).
- `agentops recall-stats [--since]` reports, per source and per memory class: shown, followed, and the follow rate.
- No weights change. Write down in `m3b-eval.md` the data point at which to revisit: at least 200 follows from at least 20 ordinary (non-meta) sessions.

### 3. Memory scope

- **The client adds `client_host`** (hostname) to every payload it forwards. Never the OS username or anything else from the environment.
- **A memory gains an optional `applies_to`:** a list of hosts. It's set by `add_note` (`applies_to`), and corrected with a `set_memory_scope` tool, both kept across rescans like `memory_class`.
- **An error cue skips** a memory scoped to other hosts. Prompt seeds, subagent seeds and file cues still show it, labelled with its host, since you may be working on that machine's setup from another one.
- **Backfill:** `agentops classify-memories --scope` proposes scopes from hostnames and SSH aliases found in titles and bodies. You review the proposals; `--apply` writes exactly what was reviewed, as with classes. The 4 known situational memories are the test.

### 4. Consolidation proposals

- **Trigger.** `SessionEnd` starts a detached `agentops consolidate --session <id>`, like `usage sync`. It runs on the server for remote repos. It does nothing if the session wrote no memories and touched no progress memories.
- **Inputs:** the session's `memory_written` nodes, progress memories it touched, and near-duplicate pairs among them and their neighbours (cosine `MERGE_MIN_SCORE` to `DUPLICATE_MIN_SCORE`).
- **The LLM proposes two things:** a merge of near-duplicates into one memory, and a durable memory distilled from progress memories (a decision, gotcha or fact that outlives the episode). Anthropic, else Groq, as with `classify-memories`, opt-in by key. With no key, nothing runs.
- **A proposal is a needs-review node** tagged `proposed-by:consolidation`, with its source ids recorded but **not applied**. The web workspace shows it next to its sources.
- **Accepting it** makes it `Full`, `durable`, and applies `supersedes`: the sources become progress (if not already) and stop being recalled. **Rejecting it** deletes the proposal and records the rejection, so the same sources aren't proposed again unless they change.
- **Limits:** at most `MAX_PROPOSALS_PER_SESSION`, a token cap per run, and every run logged with its cost.
- **A batch mode** for the existing graph: `agentops consolidate --all --dry-run` lists merge candidates and what it would propose. You pick which to generate.

### 5. Park model training

An ADR records that embedding consolidation and the LoRA pass are parked, why (no training data; unused adapter; download hang), and what would reopen them. `end_session` stays as it is, documented as a no-op on this graph.

## Parameters

Starting values, each a named constant.

| Name | Value | Why |
| --- | --- | --- |
| `DENSE_WINDOW` | 50 | Wide enough that the 21st neighbour still counts a little |
| Dense boost curve | Proposed in the plan | Must be monotonic and continuous over the window |
| `MERGE_MIN_SCORE` | 0.85 | The band where 3a found same-fact pairs (0.85–0.92) |
| `DUPLICATE_MIN_SCORE` | 0.92 | Unchanged; above it, the importer already treats a pair as one memory |
| `MAX_PROPOSALS_PER_SESSION` | 3 | Few enough that you review them |
| Token cap per run | 20,000 tokens | Bounds the cost of a long session |
| Follow-up threshold | 200 follows, 20 ordinary sessions | When to revisit reinforcement by use |

## Done when

**Robustness:**

- [ ] On the 10-20 and 10-21 backups, the original prompt-time cases score within 1 of each other, and at least 14/20 on both.
- [ ] Adding any one of the 26 memories from 10-21 moves no eval target that was in the seed by more than `STABILITY_MAX_DROP` (3) ranks.
- [ ] The same graph ranks identically in repeated runs in separate processes (5 runs).
- [ ] Parallel reads of one file inject each memory once (F71 re-measured: 0% duplicates).
- [ ] Both redrawn sets score at least their 3c baselines (13/20 prompt, 6/20 work), and held-out noise stays at 30% or under (re-score 30 rows).

**Followed:**

- [ ] A live session where the agent looks up a recalled id records `memory_followed`, with the right source.
- [ ] `recall-stats` reports follow rates per source and class.

**Scope:**

- [ ] Payloads carry `client_host`, and nothing else new from the environment.
- [ ] An error cue on another host skips a scoped memory; a file cue shows it with its host label (tests).
- [ ] The 4 known situational memories are scoped through the reviewed backfill, and their error-cue noise rows no longer appear when the replay is run with a different host.

**Consolidation:**

- [ ] A session that wrote memories produces at most 3 proposals after it ends, as needs-review nodes with sources recorded and unapplied.
- [ ] Accepting applies `supersedes`; rejecting records the rejection, and the same sources aren't proposed again.
- [ ] With no LLM key, nothing runs and nothing fails.
- [ ] A batch dry run on the graph lists merge candidates. I generate and review at least 10 proposals, and at least half are worth accepting.
- [ ] After accepting, prompt-time and work-time evaluations don't drop.

**Docs:** engineering docs for each item, the ADR parking model training, and an ADR for consolidation proposals.

## Out of scope

- Changing memory weights from use; the decision waits for the follow data.
- Embedding or LoRA training, and the `hf_hub` hang.
- The second import pass over other projects, and the rules milestone.
- Infrastructure: the flaky indexing test (F48) and a deploy gate for the laptop CLI. Worth a separate small task; it has blocked deploys more than once.

## Instructions to the agent

1. Item 1 first. Propose the dense boost curve and the stability test method in the plan, using this repo's `plan` and `audit-plan` skills.
2. Then items 2 to 5, one commit per item, with tests, doc updates and the evaluation scores.
3. Show me the scope backfill proposals before `--apply`, and the batch consolidation dry run before generating proposals.
4. Never accept a consolidation proposal yourself; only I do.
5. Flag anything here that contradicts the code or that you think is wrong.

## Handoff report

Write `docs/engineering/handoffs/m4-report.md` and stop. Facts with a commit, path or command output; mark anything unverified; no memory text, prompts or paths from other projects.

1. **What shipped:** per item, with commits and every deviation with its approval.
2. **Robustness:** the stability results (both backups, the 26 additions), the curve chosen, and both evaluation sets before and after.
3. **Follow data so far:** `recall-stats` output, and how many ordinary sessions it covers.
4. **Scope:** the backfill result and the replay comparison.
5. **Consolidation:** proposals generated, accepted and rejected with your categories for rejections (not text), cost per run, and the effect of accepted proposals on the evaluations.
6. **The state of the requirement.** For each outcome in the cue-driven memory requirement: met, partly met or open, with the evidence. This decides what comes next: the rules milestone, the second import pass, or reinforcement.
7. **Open issues** and what must not break.
