# Milestone 3b spec — recall during work

Oct 20, 2026 · @Jesus Gonzalez

## Goal and context

While Claude Code works, the file it opens or edits and the errors it hits recall the memories that matter, without any tool call, in the main session and in subagents. Recall is selective: a few pointers when something new becomes relevant, never the same memory twice, and never a flood on every read.

This is the middle phase of the requirement's lifecycle ("cue appears → cued recall"). It starts from `docs/engineering/handoffs/m3a-report.md` (2026-10-20). Prompt-time recall is at 15 of 20; this milestone adds a stronger cue rather than tuning the prompt seed further.

**Decisions already made (do not revisit):**

- **15/20 is accepted** for prompt-time recall. This milestone is judged on its own evaluation.
- **Size it from session transcripts,** which `usage` already parses, not from `session_events` (F68 makes those lower bounds). No pilot week of extra recording before building.
- **Files with no linked memory use the file itself as the cue:** its path, title and first heading go through the same recall as a prompt. This covers docs, configs and anything else.
- **Meaning-based recall stays server-only.** Local hooks never load the model.
- **3a's seven unapproved deviations are approved.** The missing unique index on the note key goes in `findings.md` as a known race.

**Why precision matters more here than at prompt time:** a hook on every read multiplies whatever noise recall has. A prompt seed of 8 with 3 bad pointers is tolerable once per prompt. The same ratio on 45 reads per session is not. So this milestone measures noise as carefully as hits.

## Work items

Six items. Item 0 builds the measurement before any recall changes.

| # | Item | Main files |
| --- | --- | --- |
| 0 | Sizing from transcripts, a work-time evaluation set, and a replay harness | `agentops-cli` (`usage` parser, new `work-recall-eval`) |
| 1 | Record file reads and searches as session events (F68) | `agentops-mcp/src/hooks.rs` (`classify_post_tool_use`) |
| 2 | Cue resolution: a file or an error becomes candidate memories | `agentops-retrieval` (new `work_recall` module), `agentops-graph` |
| 3 | Session activation: recent cues add up, older ones fade | `agentops-retrieval`, `agentops-mcp/src/session_guide.rs` |
| 4 | Injection: what is shown, when, how much, and never twice | `agentops-mcp/src/hooks.rs`, `agentops-mcp/src/budget.rs` |
| 5 | Off switch and configuration | `agentops-mcp`, `agentops-cli` (`connect`) |

Run the work-time evaluation after items 2, 3 and 4, and the prompt-time evaluation (`recall-eval`) after item 4, so 3a's 15/20 doesn't regress. Engineering docs: `05-retrieval.md` (2, 3), `13-agent-integration.md` (1, 4, 5), `03-data-model.md` (1). Item 3 gets an ADR.

## Behavior

### 0. Sizing and evaluation

**Sizing.** From the Claude Code transcripts for this repo over the last 30 days (main sessions and subagents, counted separately): per session, the median and p95 of Read, Edit, Write, Grep, Glob and failed tool calls, and of distinct files touched. Record it in `docs/engineering/handoffs/m3b-eval.md`. This sets how often the hook fires and how much it may add per session.

**Evaluation set** (`.context/work-recall-eval.jsonl`, git-ignored). 20 cases, each `{id, cue: {kind: file|error, path?, text?}, targets: [node_id]}`:

- 10 **file cases** where the target memory is *not* linked to that file through `Affects`, so a plain graph lookup can't pass them. Include at least 3 docs or config files.
- 10 **error cases** taken from real failed tool calls in transcripts, each with a gotcha that explains it.

Draft them from the graph and transcripts, and show me before scoring.

**Replay harness.** `agentops work-recall-eval` has two modes, and both use the same code path as the hook and record nothing to the graph:

- **Cases:** runs each case as a single cue. Reports hit within the injection limit, rank, and latency.
- **Replay:** feeds 5 real past sessions through the hook event by event, in order, with activation and repeat suppression live. Reports per session: injections, characters added, distinct memories shown, and every injection with its cue (node ids and paths only) in a file under `.context/`. I label each injection *useful*, *neutral* or *noise*.

### 1. Record reads

`PostToolUse` records `Read` and `NotebookRead` as a `file_read` event, and `Grep`/`Glob` as a `search` event: path or pattern only, never file content. Existing categories and the guide's "files touched" stay as they are. This closes F68 for reads, and item 3 depends on it.

### 2. Cue resolution

**A file cue** collects candidates from three sources, in this order of trust:

1. Memories with `Affects` edges to symbols defined in the file.
2. Memories whose text mentions the file's repo-relative path. A bare basename only counts when it is unique in the repo, which removes 3a's `lib.rs` overcount.
3. **The file itself as a query**, built from its path, its title or first heading, and its top-level symbol names, at most `FILE_CUE_TEXT_MAX` characters, then passed to `recall_seed_with`. The server path adds meaning-based recall; the local path stays keyword and graph only.

Then one `SimilarTo` hop, at most 2 neighbours per source, as at prompt time.

**An error cue** uses the failed tool's error text, cleaned of paths, line numbers, hashes and timestamps, as a query to `recall_seed_with`. Gotchas get `ERROR_GOTCHA_BOOST`. This is the parked idea of intent-based weighting, applied to errors.

Skip cues for paths under `.git/`, `.context/`, `target/`, `node_modules/`, lockfiles and generated files. Make the skip list one constant.

### 3. Session activation

Activation models priming: memories touched by several recent cues are more relevant than ones touched once, long ago.

- **Derived, not stored.** A memory's activation is the sum, over the session's last `ACTIVATION_WINDOW` cue events, of its candidate score for each cue times `ACTIVATION_DECAY` raised to that cue's age. It is computed from `session_events` on each hook call. No new table.
- **Activation is per context.** The main session and each subagent (`agent_id`) have their own, because a subagent has its own context window.
- **The prompt counts as a cue.** A plan-mode or default-mode prompt seeds activation with its recall result, so work-time recall continues from what the prompt was about.

### 4. Injection

On each cue, after activation:

- **Show** at most `WORK_RECALL_MAX_ITEMS` pointers whose activation is at least `INJECT_MIN_SCORE`, as `PostToolUse` or `PostToolUseFailure` `additionalContext`, within `WORK_RECALL_BUDGET`. Same pointer format as the prompt seed, with the reason naming the cue ("you opened `src/x.rs`", "after this error").
- **Never twice in one context.** A memory already shown, by a pin, a prompt seed, a subagent seed or an earlier injection, is skipped. The shown set is per context, and it resets after compaction, because the earlier injections have left the context.
- **A session ceiling.** At most `MAX_INJECTED_PER_CONTEXT` pointers per context. After that, only error cues inject.
- **Silence is normal.** Most cues inject nothing. Record a `recall_injected` event only when something is shown, in its existing format.
- **Needs-review memories are never shown.** Pins are never repeated.

### 5. Off switch

`AGENTOPS_WORK_RECALL=off` (environment) or `work_recall: false` in the repo's AgentOps config disables items 2 to 4 without touching prompt-time recall. `connect` gains `--no-work-recall`. Reads are still recorded (item 1), so the switch never loses data.

## Contracts and parameters

### Interfaces that must not change

From 3a's report: the local hook never loads the model (`hooks_never_load_the_model` stays green); `recall_seed`'s signature, and `recall_seed_with(.., None)` equal to it; the tool names `user_prompt` / `user_prompt:plan`; the `recall_injected` format; `tags_of`; `memory-kind:*`; needs-review never recalled; pins first within `PIN_BUDGET`; the importer idempotent after `--retitle`; at most 2 hop neighbours per source. Prompt-time `recall-eval` stays at 15/20 or better.

### New session events

`file_read` and `search`, with the tool name and path or pattern in the description. The repo-relative path is the cue; absolute paths are stored relative to the repo root.

### Evaluation output

Cases: `{case_id, cue_kind, first_hit_rank, hit, latency_ms}` and overall `{hit_rate, mrr, p50_ms, p95_ms}`. Replay: per session `{events, cues, injections, chars_added, distinct_memories}` plus the labelling file. Prompts, paths and memory text stay under `.context/`; only summary numbers go in the repo.

### Parameters

Starting values, each a named constant. Item 0's sizing and the replay set the final ones.

| Name | Value | Why |
| --- | --- | --- |
| `WORK_RECALL_MAX_ITEMS` | 3 | A glance, not a briefing |
| `WORK_RECALL_BUDGET` | 800 characters | About 3 pointers; small enough to add on many tool results |
| `INJECT_MIN_SCORE` | Set from the replay | The precision lever: raise it until noise is under the target |
| `ACTIVATION_WINDOW` | 20 cue events | Roughly the current stretch of work |
| `ACTIVATION_DECAY` | 0.85 per cue | A cue 10 events ago counts about 20% |
| `MAX_INJECTED_PER_CONTEXT` | 30 pointers | Caps the worst case at a few thousand characters per session |
| `ERROR_GOTCHA_BOOST` | 1.5 | An error is when a gotcha matters most |
| `FILE_CUE_TEXT_MAX` | 300 characters | Path, heading and a few symbol names |
| Latency, `PostToolUse` | p95 under 50 ms local, under 300 ms remote | It runs on every read; 3a measured 9 ms local and 49 ms remote before recall |

## Done when

**Automated** (`cargo test --workspace` passes with Postgres, plus these new tests):

- [ ] A `Read` records a `file_read` event with a repo-relative path and no content; a `Grep` records a `search` event.
- [ ] A file with no `Affects`-linked memory, such as a Markdown doc, gets candidates through the file-as-query fallback.
- [ ] A basename shared by two files never counts as a path mention.
- [ ] A memory touched by three recent cues outranks one touched once, ten cues ago.
- [ ] A memory shown by a pin, a seed or an earlier injection is never injected again in the same context; after compaction it can be.
- [ ] A subagent's injections don't count as shown for the main session, and the reverse.
- [ ] Past `MAX_INJECTED_PER_CONTEXT`, only error cues inject.
- [ ] With the off switch set, no injection happens and reads are still recorded.
- [ ] Skip-list paths never produce a cue.
- [ ] `hooks_never_load_the_model` still passes.

**Measured on the server:**

- [ ] Work-time cases: at least 14 of 20 hit within `WORK_RECALL_MAX_ITEMS` (at least 7 of 10 file cases and 7 of 10 error cases).
- [ ] Replay of 5 sessions, labelled by me: no more than 30% of injections are noise, and at least a third are useful.
- [ ] Replay: median characters added per session under 3,000, and no session over `MAX_INJECTED_PER_CONTEXT` pointers in any context.
- [ ] `PostToolUse` latency meets its targets: p95 under 50 ms local, under 300 ms remote.
- [ ] Prompt-time `recall-eval` still at 15/20 or better.

**Manual:**

- [ ] One real working session in this repo: I note at least one injection that told me or the agent something useful we hadn't asked for.

**Docs:** the engineering docs named under Work items, the ADR for session activation, and the unique-index race in `findings.md`.

## Out of scope

- Strengthening memories that get used, flagging ones that get contradicted, and automatic consolidation at session end (milestone 4).
- Further prompt-time tuning, or a larger embedding model (BGE-M3). Note in the handoff if the work-time evaluation suggests the model is the limit.
- Meaning-based recall in local mode.
- The second import pass and the rules milestone.
- The CI disk size (F66).

## Instructions to the agent

1. Do item 0's sizing first and show me the numbers. Then draft the 20 evaluation cases and pick the 5 replay sessions; show me both before scoring.
2. Record the baseline: the cases scored with recall reduced to plain `Affects` lookup, which is what an agent gets today if it calls `get_symbol` itself.
3. Propose an implementation plan for items 1 to 5 with this repo's `plan` and `audit-plan` skills.
4. Flag anything here that contradicts the code or that you think is wrong.
5. After approval, one item per commit, in order, with tests, doc updates and the evaluation scores.
6. Before setting `INJECT_MIN_SCORE`, send me the replay labelling file and wait for my labels.

## Handoff report for milestone 4

When everything is merged and measured, write `docs/engineering/handoffs/m3b-report.md` and stop. Facts with a commit, path or command output; mark anything unverified. No memory text, prompts or file paths from other projects: the repo is public.

1. **What shipped:** one line per item with its commit and scores, every deviation and who approved it.
2. **Evaluation:** baseline and final for cases and replay; the labelled noise and useful shares; which cases miss, by category.
3. **Final parameter values** and whether the evaluation supported each.
4. **Interfaces milestone 4 will reuse:** exact signatures for cue resolution, activation, injection and the shown set, and the replay harness.
5. **Inputs for reinforcement and consolidation:**
   - What a session records today that could tell whether an injected memory was *used*: a later `fetch_content` or `get_symbol` on it, an edit to a symbol it affects, its title quoted in the agent's text. Give counts from the replays for each signal.
   - What could tell it was *contradicted*: a note written later in the session on the same symbols, a user correction, a revert. Same: counts.
   - The current state of consolidation: `end_session` (never called automatically), embedding consolidation, the unused LoRA adapter (F29), and what each needs to run at session end inside the `SessionEnd` budget (1.5 s, raisable to 60 s) or as a detached process.
   - Volume: session events per session on the server now that reads are recorded.
6. **Open issues:** new findings, what milestone 4 must not break, and questions for its spec.

## Revision 1 (2026-10-20): after the draft report

The draft report (`m3b-report.md`, before labels) showed recall during work at 10/20 cases and 44k–181k characters per replayed session, against a 3,000 median. Most of that volume is structural, so these rules come before the threshold is set. Apply them, rerun, and only then send the labelling sample.

**Decided:**

1. **Only the first cue per file injects.** A re-read, or a later edit, of a file already cued in the same context adds activation but never injects. This ends the mention-list drain (gotcha 235636). Check whether a file was already cued before any resolution work, so a re-read costs almost nothing.
2. **Subagents get a small ceiling.** In a subagent context, only error cues and first reads inject, up to `SUBAGENT_MAX_INJECTED = 8` pointers. They already get a `SubagentStart` seed. The main session keeps `MAX_INJECTED_PER_CONTEXT`.
3. **An error cue needs a keyword match.** An error injects a memory only if keyword search matched it. Meaning-based scores can re-rank keyword matches but never add a candidate on their own. This stops the unrelated memories that the self-explanatory git error injected.
4. **The replay labels come after the rerun.** Rerun the replay with rules 1–3, then send a new sample of about 100 pointers: all from error cues, all main-session pointers above the provisional threshold, and a random rest. The 273-pointer sample is dropped.
5. **The re-read deviation is approved,** and superseded by rule 1. The ceiling spanning compactions stays.

**Also before labelling, an ablation.** Rerun the 20 cases with each candidate source switched off in turn: path mentions, dampened `Affects`, file as query, the `SimilarTo` hop. Report each source's hits and how much volume it adds in the replay. A source that adds no hits and adds volume is removed; show me the table first. The simple approach (prompt recall on the cue text) scored 11/20, so the resolver has to justify each source it adds.

**Targets, unchanged:** cases 14/20 (7/10 per half), replay median at most 3,000 characters, noise at most 30% and at least a third useful, remote p95 under 300 ms. If the cases can't reach 14/20 after the ablation, say so and show the best configuration. Don't tune against the 20 cases until they pass.

**Added to the milestone 4 handoff:** measure the two unmeasured "used" signals: an edit to a symbol an injected memory affects, and the memory's title or a distinctive phrase from it appearing in the agent's text afterwards. Count both over the rerun replay, in order (after the injection only). Following a pointer happened 9 times in 1,505 injections, which is too rare to learn from.
