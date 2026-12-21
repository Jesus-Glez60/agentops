# SPM1 live run (P4): plan 1, "SPM2: sequential executor"

The plan the overseer stored and the author approved through `ExitPlanMode` on 2026-12-17. It is SPM1's P4 proof; see [spm1-report.md](spm1-report.md) §4. Below the state table is `GET /repos/Jesus-Glez60--agentops/plans/1?render=true`, the rendering the approval checked against, unchanged.

## Approval state (`GET /repos/Jesus-Glez60--agentops/plans/1`, read 2026-12-21)

| Milestone | rev | approved_rev | Approved at | Approved by | Session |
| --- | --- | --- | --- | --- | --- |
| m1 | 2 | 2 | 2026-12-17 20:12:29 UTC | jagschuy@gmail.com | `f13d810b-2274-4892-933f-df54a50a35c9` |
| m2 | 5 | 5 | 2026-12-17 20:12:29 UTC | jagschuy@gmail.com | `f13d810b-2274-4892-933f-df54a50a35c9` |
| m3 | 2 | 2 | 2026-12-17 20:12:29 UTC | jagschuy@gmail.com | `f13d810b-2274-4892-933f-df54a50a35c9` |

- **Linked notes:** decisions 909721, 909722, 909723, 909724 (written during planning), 909760 ("Plan approved: SPM2: sequential executor", the hook's approval note) and 909762 (the bootstrap decision, written after approval).
- **Phase status:** phase 1 (1.1) is `running`, started after the approval; phases 2–6 are `pending`.

## The rendering

# SPM2: sequential executor

Run an approved plan one phase at a time: `agentops route --plan` starts a worker on a phase branch from a handoff built from the phase contract, checks owned paths, stores the worker's report, and merges only after the author's stored merge approval. First, the handoff summary's failing model call (h5b2-report §5) is diagnosed and fixed, because every worker starts from a handoff guide.

**Decided:**
- Scope is spec Phase 2 only. Review at handoff (Phase 3), pairing (4), parallel phases (5) and goal mode (6) are out. Before each merge, the overseer delegates review to a fresh session that is not the phase author.
- The handoff-summary failure is diagnosed AND fixed in M1. The executor depends on it.
- One phase per invocation: `agentops route --plan <id>` takes the existing route lock, runs one phase to in_review or failed, and exits. There is no daemon, and the overseer session never holds the lock. It works on local and remote repos.
- The executor drives the router's own Router and Drivers in process, not a second router process. One router per checkout stays the rule.
- A worker starts from a synthesized plan handoff: the guide holds the frozen contract, the bodies of its memory_ids and the earlier phases' reports, under a normal H4 receipt. It never starts from the overseer's own session.
- A phase branch is `plan/<plan_id>/p<phase_id>`, cut from the base branch (`--base`, defaulting to the repo's default branch) when the phase starts. The store records that base sha.
- Merging needs a stored merge approval: an accepted ExitPlanMode presenting the phase report, with a merge marker naming the phase and the branch head sha. The store enforces it in move_phase, so no tool can mark a phase done without it. Same trust model as ADR 0060.
- Only the executor moves phase status. It fails a phase whose status changed under it.
- A worker session gets an approved gate scope built from its phase's owned paths (a new trust grant, ADR 0061). Codex turns run no AgentOps hooks, so for them the owned-path diff check is the only enforcement (advisory).
- Claude Code and Codex only. Tests run on thedamnserver via agentops-test-remote.

## Milestone 1: M1: Handoff summary works (m1, rev 2)

The handoff summary's model call succeeds on this remote repo, and when it fails the reason is recorded, not discarded.

### Phase 1.1: 1.1 Diagnose and fix the failing handoff-summary call

Find why `summarize_handoff` failed in the H5b2 rehearsal (receipt 897571, 'not recorded (the LLM call failed)'), fix the cause, and stop discarding the error.

**Risk:** medium

**Decided:**
- This repo is remote, so the call runs server-side in `handoff_json` through `resolve_judge_config` (tenant Anthropic credential first, then Groq). Investigate that path first, then the local `LlmConfig::from_env` path.
- The error must reach somewhere a person can read it (a server log line and a field on the receipt or handoff record). `.ok()` at agentops-mcp/src/handoff.rs:70 goes.
- A handoff still succeeds when the summary call fails. Only its LLM fields are missing.

**Items:**
- Reproduce: one handoff on this remote repo with the server's logs captured, plus the server's credential resolution for this tenant.
- Root cause, with evidence. Candidates: no tenant Anthropic credential, so Groq's structured-output shape is used (gotcha 54235); a truncated or unparseable JSON reply (gotcha 392377); a schema the provider refuses.
- Fix the cause.
- Record the failure reason instead of discarding it.
- A gotcha note for the root cause, via add_note.

**Owned paths:** `agentops-core/crates/agentops-mcp/src/handoff.rs`, `agentops-core/crates/agentops-llm/src`, `agentops-core/crates/agentops-heavy-api/src/lib.rs`, `agentops-core/crates/agentops-heavy-api/src/dashboard.rs`, `agentops-core/crates/agentops-cli/src/handoff_cmd.rs`, `docs/engineering/findings.md`

**Forbidden paths:** `agentops-core/crates/agentops-cli/src/router`, `agentops-core/crates/agentops-mcp/src/plans.rs`

**Exposes:** `handoff record and receipt carry the summary error text when the call fails`

**Memories handed over:** 54235, 392377, 553884, 891743

| Done when | Proof |
| --- | --- |
| Root cause named with evidence | A gotcha note id whose body cites the reproduction command and the server log line or error text |
| A failing summary call records its reason | A unit test in agentops-mcp handoff.rs: a mock LLM error leaves the handoff written, llm_fields false, and the error text stored. Passes on agentops-test-remote |
| The fix is covered by a test that fails on the old code | Test name cited in the phase report. The reviewer reverts the fix locally and sees it fail |
| A live handoff on this remote repo carries the summary | After deploy, an `agentops handoff` on this repo. The receipt shows llm_fields true and the guide has a filled 'Rejected approaches, constraints and blockers' section (output cited) |

## Milestone 2: M2: The executor (m2, rev 5)

An approved phase runs through `agentops route --plan` on its own branch, from a contract-built handoff, with owned paths enforced, and merges only with a stored merge approval.

### Phase 2.1: 2.1 Synthesized plan handoff

Build a worker's starting handoff from a running phase's contract instead of from session events, and freeze it under a normal H4 receipt.

**Risk:** medium

**Decided:**
- The guide sections, in order: phase goal, decided, items, the done-when table, owned and forbidden paths, depends_on/exposes, the bodies of memory_ids (each truncated), and earlier done phases' reports (summaries). It ends with the instruction to finish with a report in handoff-report shape.
- It has its own char budget, not GUIDE_CHAR_BUDGET (2000). Truncation is visible in the text.
- It is offered only for a phase in `running` status, and the receipt is bound by the existing receive path.
- Remote repos get a REST route. Local repos call the store directly.

**Items:**
- `handoff::hand_off_phase` (agentops-mcp): builds, redacts, hashes and stores the receipt.
- Remote route `POST /repos/{id}/plans/{plan_id}/phases/{phase_id}/handoff` with plans.edit, in docs/openapi.yaml.
- CLI-side entry in handoff_cmd.rs used by the router, local or remote.
- Tests for the guide text, refusals and the route.

**Owned paths:** `agentops-core/crates/agentops-mcp/src/handoff.rs`, `agentops-core/crates/agentops-mcp/src/session_guide.rs`, `agentops-core/crates/agentops-mcp/src/plans.rs`, `agentops-core/crates/agentops-heavy-api/src/lib.rs`, `agentops-core/crates/agentops-heavy-api/src/dashboard.rs`, `agentops-core/crates/agentops-cli/src/handoff_cmd.rs`, `docs/openapi.yaml`, `docs/engineering/07-mcp-and-rest-contracts.md`

**Forbidden paths:** `agentops-core/crates/agentops-cli/src/router`, `agentops-core/crates/agentops-cli/src/hook_capture.rs`

**Depends on:** `M1: handoff summary errors recorded`

**Exposes:** `handoff::hand_off_phase(store, repo, phase_id) -> receipt`, `POST /repos/{id}/plans/{plan_id}/phases/{phase_id}/handoff`, `handoff_cmd::hand_off_phase_here(root, plan_id, phase_id)`

**Memories handed over:** 538901, 553884, 589380, 552170

| Done when | Proof |
| --- | --- |
| The guide carries the contract and the memory bodies | Unit test asserting every contract field and each memory body (or its truncation mark) appears in the frozen guide |
| A non-running phase is refused | Unit test: pending, in_review and done phases are refused and no receipt is written |
| The remote route works and is capability-checked | heavy-api route test: a member gets a receipt, a viewer gets 403 |
| A worker can receive it | Test: receive_receipt binds the plan handoff's receipt the way it binds a session handoff |

### Phase 2.2: 2.2 Stored merge approval, phase refs and worker scope

A phase can move from in_review to done only after the author accepts its merge presentation through ExitPlanMode. The approval is stored, bound to the branch head sha and enforced in the store. The store also records each phase's base sha, and a router worker session can be granted a gate scope.

**Risk:** high

**Decided:**
- Reuse SPM1's approval machinery. Merge is a new kind in the existing marker grammar (e.g. `agentops-merge: 1 phase p3 head <40-hex sha>`), parsed beside parse_marker (plans.rs:422), and compared with plans::approve's presented check and collapsed() (plans.rs:302-328). No second comparison.
- The merge render (get_plan with a merge flag for one phase) shows the phase id, base branch, base_sha, head sha and the stored phase result (the worker's report) verbatim, never regenerated. It ends with the merge marker.
- Columns on plan_phases: base_sha, merge_approved_sha, and merge_approved_by (matching milestone approvals). head_sha isn't stored: the executor reads the branch tip from git.
- base_sha is set by start_phase in the same transaction as pending/failed -> running, through one named store function, and returned with the frozen contract.
- The in_review -> done check is inside move_phase on both stores: merge_approved_sha must equal the sha the caller passes. A move to running or any later result write clears merge_approved_sha. So MCP set_phase_status can't mark a phase done without approval.
- capture_approval (hook_capture.rs) records a merge approval locally, or through the existing `POST /repos/{id}/plans/{plan_id}/approve` with a kind field (plans.approve). It reads the plan text from tool_response.plan (gotcha 794278). For a merge marker it skips write_plan (gate_cmd.rs:78), so the overseer session's gate scope is unchanged.
- Remote executor path: the existing `POST /repos/{id}/plans/{plan_id}/phases/{phase_id}/status` is extended to take base_sha and the merged sha and to return the frozen contract, so `route --plan` works on a remote repo.
- Worker scope: grant_worker_scope(root, session_id, owned_paths) writes an approved plan with a Scope built from owned_paths under .context/agentops-plans/ (gate_cmd.rs:42). ADR 0061 states this new trust grant.
- No MCP tool approves a merge (the self-approval reason from ADR 0060). ADR 0061 amends 0060.
- A directory in owned_paths covers new files under it.

**Items:**
- Store: base_sha, merge_approved_sha and merge_approved_by on SQLite and Postgres, plus schema, wipe_repo (gotcha 54241) and migrate-graph (graph and store-open crates).
- plans.rs: the merge render, the marker kind, approve_merge, start_phase recording base_sha, and the move_phase done check.
- hook_capture.rs and gate_cmd.rs: the merge branch of capture_approval (no write_plan) and grant_worker_scope.
- heavy-api: the kind field on /approve, and base_sha and the merged sha on /phases/{id}/status.
- The overseer prompts (prompts/shared/overseer.md and prompts/skills/overseer.md): the merge-presentation step.
- ADR 0061, adr/README.md, the 07 contracts doc and openapi.

**Owned paths:** `agentops-core/crates/agentops-mcp/src/plans.rs`, `agentops-core/crates/agentops-mcp/src/tools.rs`, `agentops-core/crates/agentops-mcp/src/gate.rs`, `agentops-core/crates/agentops-graph/src`, `agentops-core/crates/agentops-graph-pg/src`, `agentops-core/crates/agentops-store-open/src`, `agentops-core/crates/agentops-heavy-api/src/lib.rs`, `agentops-core/crates/agentops-heavy-mcp/src`, `agentops-core/crates/agentops-cli/src/hook_capture.rs`, `agentops-core/crates/agentops-cli/src/gate_cmd.rs`, `agentops-core/prompts/shared/overseer.md`, `agentops-core/prompts/skills/overseer.md`, `docs/engineering/adr`, `docs/engineering/07-mcp-and-rest-contracts.md`, `docs/openapi.yaml`

**Forbidden paths:** `agentops-core/crates/agentops-cli/src/router`, `agentops-core/crates/agentops-mcp/src/handoff.rs`

**Depends on:** `ADR 0060 plan store and approval path (plans::approve, capture_approval)`

**Exposes:** `plans::render_merge, plans::approve_merge, the merge marker kind`, `plans::start_phase(.., base_sha) -> (contract, rev); move_phase(to=Done, merged_sha) checks the approval`, `gate_cmd::grant_worker_scope(root, session_id, owned_paths)`, `POST …/approve with kind=merge; POST …/phases/{id}/status with base_sha and merged_sha`

**Memories handed over:** 794278, 903495, 903711, 903712, 54241, 903539, 657635

| Done when | Proof |
| --- | --- |
| Nothing merges without approval, in the store | Store test on SQLite and Postgres: in_review -> done is refused with no approval and with an approval for another sha, and allowed with a matching one |
| The MCP tool can't bypass it | heavy-api /mcp test (Full mode, gotcha 657635): set_phase_status done with no approval returns an error and the phase stays in_review |
| Approval only through the accepted render | Hook test modelled on accepting_a_rendered_plan_approves_its_milestones_and_links_the_note, using tool_response.plan: an accepted merge render approves; an edited or stale render approves nothing |
| A merge approval leaves the session scope alone | Hook test: after an accepted merge render, the session's .context/agentops-plans/<session>.json is byte-identical to before |
| The remote path works and is capability-checked | heavy-api route tests: a member with plans.approve approves a merge; a viewer gets 403; wrong presented text gets 409; /status returns the frozen contract and stores base_sha |
| base_sha is recorded at start, and restarts clear the approval | Unit test: start_phase stores the given base_sha; after running -> in_review -> approved -> running, merge_approved_sha is null; a result write after approval clears it |
| A worker scope can be granted | Unit test: after grant_worker_scope, gate decide allows an Edit under an owned path and asks or denies one outside it |
| Decision recorded | docs/engineering/adr/0061-*.md exists, states the worker-scope trust grant, and is listed in adr/README.md |

### Phase 2.3: 2.3 `agentops route --plan`: run one phase, enforce paths, merge

One invocation runs the next startable phase of an approved plan to in_review (or failed), locally or on a remote repo. A separate merge invocation merges an approved phase and marks it done.

**Risk:** high

**Decided:**
- `agentops route --plan <id> [--phase <id>] [--base <branch>]` runs a phase; `agentops route --plan <id> --merge <phase_id>` merges one. Both take the existing route lock. The base branch is `--base`, defaulting to the repo's default branch.
- Before any git change: refuse if `git status --porcelain` shows anything (untracked files included) or HEAD isn't on the base. Then start through plans::start_phase (locally) or the /status route (remote, from 2.2), which records base_sha. An unapproved milestone refuses here.
- Branches: pending -> running cuts `plan/<plan_id>/p<phase_id>` from the base head. A send-back (in_review -> running) reuses the branch and its base_sha. failed -> running recreates the branch from the current base. HEAD is restored to the base on every exit.
- The worker: the first turn's prompt is the plan handoff from 2.1. In on_session, before the turn proceeds, the executor calls gate_cmd::grant_worker_scope for the worker's session. After that the Router loop runs unchanged, quota and billing handoffs included, and each new session gets the scope too.
- Codex turns are advisory: Codex runs no AgentOps hooks (gotcha 552170), so for them the owned-path check below is the only enforcement. The phase report says so.
- Owned paths: a pure function owned_violations(paths, owned, forbidden) -> Vec<String>, fed by `git diff --name-only base_sha...head` plus `git status --porcelain`. Any violation fails the phase. The result lists the paths, and the failure message tells the overseer which paths to have fixed.
- The report is the worker's final assistant message, stored verbatim as the phase result. Floor check: each done_when item text must appear in it (whitespace-collapsed contains); otherwise the phase fails with 'report incomplete' and the missing items are listed.
- Every exit path (error, interrupt, panic, max turns) moves running -> failed. A run that takes the lock and finds a phase still running with no live lock holder moves it to failed first.
- The executor fails a phase whose status or rev changed under it during the run.
- Merge: refuse on a dirty tree, a missing base branch, a base head other than base_sha, or a branch head other than merge_approved_sha. Then `git merge --no-ff`, read the merged sha, and move in_review -> done with it. If the merge fails, the phase stays in_review and the base is reset to its prior head.

**Items:**
- router/plan.rs: the guards, branch handling, worker scope, owned_violations, report floor check, failure recovery and merge.
- Flags in main.rs and router/cmd.rs.
- Harness tests built on FakeAgent and FakeHandoffs (router/mod.rs tests), a fake plan store and a temp git repo.
- The overseer prompts: the fix-request step after an owned-path failure.
- 07 contracts doc rows for the new flags.

**Owned paths:** `agentops-core/crates/agentops-cli/src/router`, `agentops-core/crates/agentops-cli/src/main.rs`, `agentops-core/crates/agentops-cli/src/review_cmd.rs`, `agentops-core/prompts/shared/overseer.md`, `agentops-core/prompts/skills/overseer.md`, `docs/engineering/07-mcp-and-rest-contracts.md`

**Forbidden paths:** `agentops-core/crates/agentops-mcp/src/plans.rs`, `agentops-core/crates/agentops-cli/src/hook_capture.rs`, `agentops-core/crates/agentops-graph/src`

**Depends on:** `2.1 handoff_cmd::hand_off_phase_here`, `2.2 start_phase(base_sha), move_phase done check, the /status route and grant_worker_scope`

**Exposes:** `agentops route --plan <id> [--phase <id>] [--base <branch>]`, `agentops route --plan <id> --merge <phase_id>`, `router::plan::owned_violations`

**Memories handed over:** 589360, 579058, 589382, 538799, 897573, 552170, 909755

| Done when | Proof |
| --- | --- |
| A three-phase plan runs end to end with fake agents | Harness test: three phases go pending -> running -> in_review -> (approved) done, each on its own branch, merged in order |
| The next phase starts from the new base | Same harness test: p2's base_sha equals the base head after p1's merge commit |
| A commit outside owned paths fails its phase | Harness test: the fake worker commits a file outside owned_paths; the phase ends failed and the result lists the path. Plus owned_violations unit tests (owned dir covers new files; forbidden beats owned; uncommitted files count) |
| A quota handoff mid-phase keeps the phase going | Harness test with a forced Quota outcome: the second agent finishes on the same branch and the phase reaches in_review; a refused handoff is not adopted (gotcha 589360) |
| Nothing merges without approval | Harness test: --merge with no approval, an older sha, or a moved base leaves the base unchanged and the phase in_review |
| An unapproved milestone or a dirty tree can't start | Harness tests: both exit non-zero with no branch created and the phase still pending |
| The report is stored, and an incomplete one fails | Harness tests: the stored result equals the final message byte for byte; a message missing a done_when item fails 'report incomplete', listing it |
| A killed run recovers | Harness test: a phase left running with a dead lock holder is moved to failed by the next run, which then retries on a recreated branch |
| A send-back continues the same branch | Harness test: in_review -> running keeps the branch and base_sha and clears the approval |
| The worker's session gets the scope | Harness test: grant_worker_scope is called with each worker session id (initial and after a handoff) before that session's first turn returns |
| One router per checkout | Test: a second route --plan while the lock is held is refused |
| A status changed under the run fails the phase | Harness test: the fake store's phase rev changes mid-run, and the phase ends failed |

## Milestone 3: M3: Visible and proven live (m3, rev 2)

The TUI shows the plan, and one real two-phase task runs live with its branches, reports and merges cited in spm2-report.md.

### Phase 3.1: 3.1 TUI plan pane

During `route --plan`, the TUI shows each phase's status, its agent and session, and what waits for the author's approval.

**Risk:** low

**Decided:**
- New RouteEvent variants only, with a default no-op notify, so headless output stays unchanged.
- The headless Terminal prints one line per phase status change.

**Items:**
- RouteEvent::PhaseStatus and RouteEvent::AwaitingApproval.
- A plan pane in tui.rs.
- TestBackend render tests.

**Owned paths:** `agentops-core/crates/agentops-cli/src/router/tui.rs`, `agentops-core/crates/agentops-cli/src/router/mod.rs`, `agentops-core/crates/agentops-cli/src/router/plan.rs`, `agentops-core/crates/agentops-cli/src/router/cmd.rs`

**Forbidden paths:** `agentops-core/crates/agentops-mcp`, `agentops-core/crates/agentops-graph/src`

**Depends on:** `2.3 router/plan.rs`

**Exposes:** `RouteEvent::PhaseStatus, RouteEvent::AwaitingApproval`

**Memories handed over:** 584175

| Done when | Proof |
| --- | --- |
| The pane shows status, agent, session and the approval wait | TestBackend render test in router/tui.rs asserting each field |
| Headless output is unchanged for plain route | The existing router harness tests pass unchanged on agentops-test-remote |

### Phase 3.2: 3.2 Live two-phase run and spm2-report

Run one real two-phase task from this repo through the executor live, and write the facts-only report.

**Risk:** medium

**Decided:**
- The task is small and real, chosen and approved as its own plan by the author. It is not a synthetic test task (the H5b2 rehearsal's wording made Codex repeat step 1).
- Mind Codex's budget: a one-word turn costs about 3 points (gotcha 594523). Claude Code drives by default.
- Anything not checked live is marked unverified.

**Items:**
- The live run: two phases, each merged after a stored merge approval.
- docs/engineering/handoffs/spm2-report.md in the h5b2-report shape.
- 07 contracts doc rows for the new CLI modes.

**Owned paths:** `docs/engineering/handoffs/spm2-report.md`, `docs/engineering/07-mcp-and-rest-contracts.md`, `docs/engineering/findings.md`

**Forbidden paths:** `agentops-core/crates`

**Depends on:** `M2 complete and deployed`, `3.1 plan pane`

**Exposes:** `docs/engineering/handoffs/spm2-report.md`

**Memories handed over:** 594523, 897573, 589382, 568902

| Done when | Proof |
| --- | --- |
| One real two-phase task runs live | spm2-report.md cites both branch names, both stored phase reports (get_plan output) and both merge commits' shas |
| The merges were approved through the gate | The report cites each phase's merge_approved_sha and approver from get_plan, matching the merge commits' parents |
| The handoff guide was contract-built and summarized | The report cites the receipt ids, llm_fields true, and the guide's contract sections from get_session |

Approving this plan approves milestones "M1: Handoff summary works" (rev 2), "M2: The executor" (rev 5), "M3: Visible and proven live" (rev 2) of plan 1.

agentops-plan: 1 approve: m1@2, m2@5, m3@2
