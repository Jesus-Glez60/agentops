# Milestone 5 spec — second import pass and evidence

Oct 26, 2026 · @Jesus Gonzalez

## Goal and decisions

Every project you work in uses AgentOps memory instead of MEMORY.md, your personal memories follow you into every repo, and the requirement's last unmeasured outcome gets its evidence. Until now every measured session was a session working on AgentOps itself; this milestone is what produces ordinary sessions. It starts from `docs/engineering/handoffs/m4-report.md` (2026-10-25).

**Decided (do not revisit):**

- **The second import pass comes next,** not the rules milestone. Pinned rules already keep rules always present.
- **Client projects are decided one by one in the dry run.** Nothing from a client project reaches the server until I approve that client.
- **User-level memories get a personal connection** whose memories join recall in every repo, within a small budget.
- **The agent proposes evidence sessions and I confirm 3.**
- **Two milestone 4 bugs are fixed first:** a superseded pin stays pinned, and "not worth" verdicts are re-asked at every session end.
- **The "budget" outcome counts as met** against the targets that replaced the 3,000-character median in 3b (noise and useful share, 1 pointer per cue).

## Items

### 1. Two bug fixes

- **Accepting a proposal unpins its sources.** Fix 104416 on production after deploy. Pins also respect the memory class: a temporal pin past its date, or a progress pin, is never injected.
- **"Not worth" is recorded,** keyed on the sources' content digest, like a rejection. The same unchanged pair is never re-judged.
- Add a price for Groq's `openai/gpt-oss-120b` to `agentops_llm::pricing`, so consolidation logs a dollar cost.

### 2. Connections and hooks for each project

- **Each imported project gets a server connection.** Use the existing paths: the GitHub App where the repo is on GitHub and you have access, an SSH deploy key otherwise. If code can't be indexed, a memory-only connection is acceptable: notes, similarity and keyword or meaning recall work, `Affects` links don't. Say which projects end up memory-only.
- **Hooks never land in a tracked file.** In every repo except AgentOps, `connect` writes hooks and the auto-memory switch to `.claude/settings.local.json`, never `.claude/settings.json`. After `connect`, `git status` in that repo shows no change. This matters most in client repos. The remote marker still needs `.context/agentops-remote.json`. Where `.context/` or `settings.local.json` isn't ignored, `connect` adds them to that repo's `.git/info/exclude`, which is local and never committed.
- **No `AGENTS.md`/`CLAUDE.md` regeneration** in these repos. `connect` must not overwrite their existing files.

### 3. Importer gaps

- **Inline MEMORY.md entries:** parse entries written directly in MEMORY.md (ai-fitness-app has 106 lines and 0 entry files; ztrack-v2 is mixed). One record per entry, with the same report schema.
- **Entries without a type** now go through the heuristic classifier, then `--llm-classify` as proposals, then needs-review. This is the first real use of those paths; report the split.
- **Scope proposals at import:** run the same host and SSH-alias matching as `classify-memories --scope`, as proposals for review.

### 4. Personal connection

- **One personal connection per account,** created on demand, holding your user-level memories. No per-repo configuration: the server knows it from the API key's account.
- **It joins recall in every repo:**
  - Personal pins share the pin block, within `PIN_BUDGET`.
  - Prompt and subagent seeds get up to `PERSONAL_SEED_MAX` personal pointers, labelled "personal".
  - Work-time cues don't use it: files and errors belong to the repo.
- **New personal memories:** `add_note` gains `personal: true` for facts about you rather than the repo. The milestone 1 redirect message tells agents when to use it.
- **Local mode** (no server) doesn't get personal recall. Say so in the docs.

### 5. Rollout, one project at a time

1. **One dry-run report for all projects:** per project, entries, kinds, signal split, expected needs-review count, scope proposals, and whether it's a client project. Client projects are listed under an alias (p01, p02…), with their real names only in the local report.
2. **I approve per project.** Skipped projects keep MEMORY.md untouched.
3. **For each approved project:** back up, connect, import with `--apply`, then switch auto-memory off in its `settings.local.json`.
4. **The user-level directory** goes to the personal connection. User-level auto-memory is switched off only after a session in a second repo shows a personal memory recalled.

### 6. Evidence sessions

- Search transcripts from before milestone 1 (before 2026-10-14) for sessions where I corrected the agent about something its MEMORY.md already held. Propose up to 10 candidates: session id, date, project alias, and the MEMORY.md entry involved. Real names and text stay in the local report.
- I confirm 3. Replay each with the replay harness on today's graph, step by step, up to the step that went wrong. Report whether the memory was recalled before that step, by which path (pin, prompt seed, subagent seed, file cue, error cue), and at what rank.
- This closes the requirement's outcome "measured on a replay of the evidence sessions".

### 7. Ordinary-session data

- `recall-stats` separates **ordinary** sessions from **meta** ones. A meta session is one in the AgentOps repo that touches memory or recall code, or any eval or replay session. Everything else is ordinary.
- From the first imported project onward, the counting runs on its own. The handoff reports what has accumulated.

## Parameters and privacy

| Name | Value | Why |
| --- | --- | --- |
| `PERSONAL_SEED_MAX` | 2 | Personal facts help, but the repo's own memories come first |
| `PIN_BUDGET` | Unchanged (3,000), shared by repo and personal pins | If both don't fit, repo pins win and the report names what was cut |
| Latency | Prompt-hook p95 under 300 ms remote, including the personal query | The second connection must not make prompts slower than before |

**Privacy rules:**

- **Nothing in the public repo** names a client project or quotes any memory, prompt or path from another project. Use aliases (p01…) and counts. Real names live only in `.context/`.
- **A client project's memories never leave your machine** until I approve that client in the dry run.
- **No file in another repo is changed** except `.claude/settings.local.json`, and only if that file is git-ignored there. `git status` must stay clean.
- **Backups** of every imported memory directory go under `~/.agentops/backups/<project-alias>/<date>/`, outside every repo. Another repo's `.context/` may not be git-ignored, so nothing is written there either.

## Done when

**Fixes:**

- [ ] Accepting a proposal unpins its sources; 104416 is no longer injected on production. A progress or expired temporal pin is never injected (tests).
- [ ] An unchanged pair judged "not worth" is not sent to the LLM again (test, and one live session end).
- [ ] Consolidation runs log a dollar cost.

**Import:**

- [ ] Every approved project: entries in equal records out, backup present and identical, auto-memory off in its local settings, and `git status` in that repo unchanged.
- [ ] Inline MEMORY.md files import entry by entry.
- [ ] The heuristic, LLM-proposal and needs-review paths each ran on real entries, with counts reported. I've reviewed the needs-review queue.
- [ ] Re-running the import on any project creates nothing.

**Personal:**

- [ ] In a repo other than AgentOps, a prompt seed shows a personal memory labelled "personal", and personal pins appear in the pin block (live).
- [ ] A personal memory never appears from a file or error cue (test).
- [ ] User-level auto-memory is off, after the check above passed.
- [ ] Prompt-hook p95 stays under 300 ms remote.

**Evidence:**

- [ ] 3 confirmed sessions replayed, each with: recalled before the failing step or not, by which path, and at what rank. This decides the requirement's "measured" outcome.

**No regressions:**

- [ ] Both evaluation sets in AgentOps still score 15/20 (prompt) and 6/20 (work); the stability check (worst drop at most 3 ranks) still holds.

## Out of scope

- Changing memory weights from use. The follow threshold (200 follows, 20 ordinary sessions) still decides.
- An explicit "this memory is wrong" signal. If the evidence replays show it's needed, propose it in the handoff.
- The rules milestone, model training, and the infrastructure task (F48, the CLI deploy gate).
- Personal recall in local mode.

## Instructions to the agent

1. Item 1 first, deployed and verified.
2. Then propose a plan for items 2 to 4 with this repo's `plan` and `audit-plan` skills. Say which projects can be indexed and which will be memory-only.
3. Send me the all-project dry run (item 5) and wait for my per-project approval. Import approved projects one at a time, verifying each before the next.
4. Send me the evidence candidates (item 6) and wait for my 3.
5. Never import a client project I haven't approved, and never change a tracked file in another repo.

## Handoff report

Write `docs/engineering/handoffs/m5-report.md` and stop. Facts with a commit, path or command output; mark anything unverified; client projects by alias only; no memory text, prompts or paths from other projects.

1. **What shipped:** per item, with commits and every deviation with its approval.
2. **Import:** per project alias, entries, kinds, signal split, needs-review count, scope proposals, indexed or memory-only, and the result of the re-run check.
3. **Personal connection:** the live check, the pin block size with personal pins, and latency.
4. **Evidence:** per confirmed session, the result, the path and the rank, and what it says about the requirement.
5. **Ordinary sessions so far:** `recall-stats` for ordinary sessions only, how many there are, and follows.
6. **The requirement, updated:** each outcome as met, partly met or open, with evidence.
7. **Open issues,** what must not break, and your read of what should come next: the rules milestone, reinforcement, or an explicit "wrong" signal.
