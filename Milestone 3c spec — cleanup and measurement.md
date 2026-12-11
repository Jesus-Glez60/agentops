# Milestone 3c spec — cleanup and measurement

Oct 22, 2026 · @Jesus Gonzalez

## Goal and decisions

Milestone 4 starts from numbers we trust. This milestone adds no features: it explains the prompt-time drop, fixes the evaluation sets, closes three small gaps, and takes the measurements milestone 4's design depends on. It starts from `docs/engineering/handoffs/m3b-report.md` (final, 2026-10-22).

**Decided (do not revisit):**

- **Labels are the primary measure of recall during work.** The targets are held-out noise at most 30% and useful at least a third. The redrawn cases guard against regressions; they're no longer the pass bar.
- **1 pointer per cue stays,** with the 0.6 floor, the memory classes, and every revision 1 and 2 rule.
- **Situational gotchas are milestone 4's problem.** They will get a scope on the memory: where it applies. This milestone only measures what that needs.
- **Measurements here, design in milestone 4.** The "used" and "contradicted" signals are measured now, so milestone 4's spec can decide whether reinforcement by use is viable at all.

## Items

### 1. Explain the prompt-time drop

Prompt-time `recall-eval` fell from 15/20 (m3a, `f001b01`) to 12/20, and run-to-run drift is ±1. Separate code from data:

- Run m3a's code (`f001b01`) and today's code against **the same, current graph**, same cases, `--repeat 5`. Pick the method (a second container against the same database, or a local snapshot) and say which in the plan. Nothing may write to the graph.
- If the old code also scores about 12, the cause is data. For each lost case, name what now outranks the target (node ids, and whether through keyword weights, new notes or classes). If the old code still scores 15, bisect the commits between.
- Report the cause per case. Fix it only if it's a code regression; a data cause is reported, not tuned away.

### 2. Redraw the evaluation sets

- In both sets (`recall-eval.jsonl` and `work-recall-eval.jsonl`), replace every case whose target is now not recallable: f05 and c17 (progress), and any other target that is progress, temporal past its date, or needs review. Draft replacements the same way as before and show me.
- Keep unchanged cases' ids, so results stay comparable.
- Record new baselines for both sets at the current commit, `--repeat 5`, with the spread across runs.
- Write down in `m3b-eval.md` that labels are now the primary measure for recall during work.

### 3. A memory written in the session is already shown

A memory created or updated in this session (by `add_note`, `ingest_notes` or `set_memory_class`) counts as shown in every context of the session. This closes 235646.

### 4. The guard test covers every hook

Extend `hooks_never_load_the_model` to every event `hooks::handle` accepts: `posttooluse`, `posttoolusefailure`, `subagentstart` and any others. It fails if any local hook path constructs the embedder.

### 5. A shorter header

The header is about a third of the injected volume. Cut it to the fewest words that still tell the agent these are recalled memories it can fetch by id. Re-measure the replay volume.

### 6. Measurements still missing

- **Latency through the installed binary:** remote `PostToolUse`, 40 calls, now that the cuts are in (the last measurement, 298 ms p95, predates them). Local `PostToolUse` against a local graph of realistic size (copy or build one of at least 3,000 nodes).
- **Parallel duplicates (F71):** run parallel reads of a hub file and count duplicate injections.
- **Recall error vs. large-output capture:** confirm a recall error no longer skips capture, or fix it so it doesn't.

### 7. Inputs milestone 4 will decide on

All counted over the revision 2 replay, in the same context, **after the injection only**:

- **Used: edits.** An edit to a symbol the injected memory `Affects`. Count, and the share of injections with an `Affects` edge at all.
- **Used: wording.** The memory's title, or a distinctive phrase from it (at least 4 consecutive non-stop words), in the agent's own text. Count, and spot-check 10 matches by hand for false positives.
- **Contradicted.** A later note on the same symbols as an injected memory; a later `set_memory_class` or retitle of it. Count each.
- **Agreement with labels.** For each signal, how often it fires on memories you labelled useful, neutral and noise. A signal is only worth building on if it fires more on useful than on noise.
- **Situational memories.** For the noisy held-out rows marked situational: what each was tied to (machine, OS, server vs local, tool version, one-off setup), as categories, not text. And what a hook payload or session already knows about the machine and setup (hostname, OS, cwd, remote marker, Claude Code version).

## Done when

- [ ] Each of the 3 lost prompt-time cases has a stated cause (code or data, and what outranks it), backed by the two-version comparison. A code regression is fixed; prompt-time recall is then back to 15/20 or better on the original cases.
- [ ] Both evaluation sets contain only recallable targets, and have new baselines with their run-to-run spread.
- [ ] A memory written earlier in a session is never injected back into it (test).
- [ ] `hooks_never_load_the_model` covers every event `hooks::handle` accepts, and passes.
- [ ] The header is shorter, and the replay median volume is reported before and after.
- [ ] Remote `PostToolUse` p95 through the installed binary is under 300 ms; local p95 under 50 ms on a graph of at least 3,000 nodes.
- [ ] F71's duplicate rate is measured, and a recall error no longer skips large-output capture.
- [ ] Every count in item 7 is reported, with the agreement-with-labels table.
- [ ] `cargo test --workspace` passes with Postgres. Held-out noise stays at 30% or under (re-score a 30-row sample if the header or the self-recall change affects what's shown).

## Instructions to the agent

1. Start with item 1, and tell me the comparison method before running it.
2. Show me the redrawn cases (item 2) before recording baselines.
3. Items 3 to 6 are small: one commit each, with tests. No plan council needed unless a change touches more than 3 files.
4. Item 7 is analysis only. Change no code for it beyond what the counting needs, and keep it in `.context/` or the eval harness.
5. No new features, no parameter tuning. Anything you'd want to change goes in the handoff as a proposal.

## Handoff report for milestone 4

Write `docs/engineering/handoffs/m3c-report.md` and stop. Facts with a commit, path or command output; mark anything unverified. No memory text, prompts or paths from other projects.

1. **What shipped:** one line per item with its commit; every deviation and who approved it.
2. **The prompt-time drop:** method, result per lost case, and what was fixed.
3. **New baselines:** both sets, with spread.
4. **Measurements:** latency (remote and local), F71, header volume before and after, any re-scored noise.
5. **The milestone 4 inputs (item 7)** in full, with the agreement-with-labels table first. End with your read, marked as yours: is reinforcement by use viable on these signals, and if so, which signal?
6. **The current state of consolidation** in one place: `end_session`, embedding consolidation and its scope, the unused LoRA adapter (F29), the run time of each on this graph (measure it), and what `SessionEnd` can start as a detached process.
7. **Open issues and proposals,** including what milestone 4 must not break.
