# 0061. A phase merges only with a stored approval of its head, and a worker gets its phase's scope

Super plan mode, Phase 2 (SPM2 2.2), 2026-12-29.

## Status

Accepted, 2026-12-29. It amends [ADR 0060](0060-plans-in-the-store.md): 0060 left in_review → done unchecked and approved milestones only. This record adds a second approval, for merging one phase, through the same accepted-`ExitPlanMode` path and the same `/approve` route, and a second kind of gate grant, a worker's scope.

## Context

SPM2's executor (`agentops route --plan`) runs one phase on its own branch, `plan/<plan_id>/p<phase_id>`, and stores the worker's report as the phase result. Under 0060 nothing stopped any tool, or the executor itself, from moving a phase to done: `TRANSITIONS` lists in_review → done with no check. The plan says merging needs the author's approval of the phase report, enforced by the store, so no tool can mark a phase done without it (decision 909721, refined by 927851 and 927857).

Two facts shape the design. A `--no-ff` merge makes a new commit, so the approval can't name the sha that lands; it has to name the branch head that was presented. And the server can't see git: it can compare shas it is given, not check that a merge happened.

The worker is a fresh Claude Code (or Codex) session started by the router. Under the gate (0059) a session with no accepted plan can't change anything, and the worker never presents a plan of its own: its phase contract is the plan the author approved.

## Decision

- **Refs on the phase.** `plan_phases` gains `base_sha`, `merge_approved_sha`, `merge_approved_by` and `merged_sha` on both stores. migrate-graph copies them and `wipe_repo` already clears the table. The head sha isn't stored: the executor reads the branch tip from git and passes it.
- **base_sha at start.** `plans::start_phase(store, repo, phase_id, base_sha)` moves the phase to running and records `base_sha` in the same `move_phase` transaction. A send-back passes the stored one again; a restart from failed passes the new base head.
- **The merge rendering.** `get_plan` with `merge_phase`, `head_sha` and `base_branch` returns `plans::render_merge`: the phase, its base branch, its base sha, the head sha and the stored phase result verbatim, never regenerated. It ends with a merge marker, a second kind in 0060's marker grammar: `agentops-plan: <plan> merge: p<phase> head <sha> onto <branch>`. Only an in-review phase renders.
- **Approval is the same comparison.** When the author accepts that text in a gated repo, `capture_approval` reads it from `tool_response.plan` (gotcha 794278) and calls `plans::approve_merge`: locally, or through the existing `POST /repos/{id}/plans/{plan_id}/approve` with `kind: "merge"` (`plans.approve`). There is no separate `/approve-merge` route. `approve_merge` renders the phase again for the marker's head and branch and uses the same presented check as `approve` (`collapsed()` containment), so an edited or stale rendering approves nothing. The store then writes `merge_approved_sha` and `merge_approved_by` only while the phase is still in review with the report and base sha that rendering showed. A merge acceptance never writes the session's plan file, so the overseer's own gate scope is unchanged. There is no MCP tool that approves a merge, for 0060's self-approval reason.
- **The head/merged sha binding.** in_review → done takes `head_sha` and `merged_sha`. Both stores' `move_phase` refuse it unless `head_sha` equals `merge_approved_sha` and a `merged_sha` is given, then record `merged_sha`; the approval stays on the row as history. A move to running, or any result write, clears `merge_approved_sha` first, so an approval only ever covers the state the author saw, and a done move that also writes a result is refused. `set_phase_status` and `POST …/phases/{id}/status` take the shas (and `/status` takes `base_sha` and returns the frozen contract, so the executor works the same on a remote repo).
- **The caller-asserted gap.** `merged_sha` is caller-asserted: the server can't see git. The client is expected to check `merged_sha^1 = base_sha` and `merged_sha^2 = head_sha` before it calls. So once a merge is approved, **any caller with `plans.edit` (MCP `set_phase_status` or `/status`) that knows the approved head sha can mark the phase done without a real merge.** What can't be forged is the approval itself: it still needs the author's accepted rendering of that report at that head. Only the merge is unverified.
- **The worker-scope trust grant.** `gate_cmd::grant_worker_scope(root, session_id, owned_paths)` writes an approved plan for a worker session under `.context/agentops-plans/`, with a Scope built from its phase's owned paths and marked `owned_only`. That is a new trust grant: a session gets an approved scope it never presented, on the strength of the author's approval of the phase contract (0060) and of the executor that calls it. Under it the gate allows edits under the owned paths (an owned directory covers new files under it) and **denies an edit-class tool call** (Edit, Write, MultiEdit, NotebookEdit) anywhere else, instead of 0059's drift. Shell writes are not covered: a Bash `sed -i` or `>` outside the owned paths still passes as drift, as it would under any accepted plan (0059). Those are caught after the turn by 2.3's owned-path diff check (`git diff --name-only base_sha...head` plus `git status --porcelain`), which fails the phase. The paths pass `plans::contract_path` first, so an absolute path, the whole repo (`.`, gotcha 903496), a path outside it or one in `.context/`/`.claude/` grants nothing. Codex runs no AgentOps hooks (gotcha 552170), so for a Codex worker the executor's owned-path diff check (2.3) is the only enforcement, and it is advisory.
- **The merge bootstrap (decision 927857).** The stored approval can't apply before it exists. Phases 2.1 and 2.2 merge with `git merge --no-ff` only after agentops-test-remote `OVERALL PASS` (read from the suite's own line, gotcha 195358), a fresh-session review and the author's explicit OK in chat; the push needs a message that says push (gotcha 771881), and commit and push are separate calls (gotcha 706195). Before each push, server-log evidence is captured and the overseer records the OK as a decision note labelled "unenforced: no stored approval yet". 2.3 is the first merge through a stored approval. It is done by hand, after 2.2 is deployed and served and the CLI reinstalled from that sha (capture_approval runs on the client), applying the executor's refusals by hand: clean tree, base head equals base_sha (no rebase), branch head equals merge_approved_sha, merge parents are base_sha and the head; then `set_phase_status` done with `head_sha` and `merged_sha` and no `result`. From 3.1 on, phases merge through `route --plan --merge`.
- **The live-check rule (decision 927784).** A building phase's done-when is proven on its branch; nothing is pushed to main to make a live check possible. Live proof is its own later phase, run on deployed main. If that phase fails because of merged code, the fix is two **new** phases appended with `set_phase`: a revert phase that reverts the merge and every merged phase depending on it (by `depends_on`), newest first, and a redo phase, cut from the base after the revert merges, that first reverts the revert and then fixes. Each gets the normal review and a stored merge approval. There is no done → running transition and no revert marker kind; the original phases stay done as history. Server-log evidence is committed before any push to main, since a deploy empties the log.

## Alternatives considered

- **Approve the merged sha.** Not possible: a `--no-ff` merge commit doesn't exist until after the approval.
- **A separate `/approve-merge` route** (decision 909721's first wording). Not chosen: `/approve` with a `kind` reuses the capability, the presented check and the hook's error handling.
- **A merge approval MCP tool.** Not chosen, for the self-approval reason (0060).
- **Verify the merge on the server.** Not possible: the server has no checkout of the client's branches. Stated as the gap above instead of hidden.
- **Workers under drift.** Not chosen: an ordinary accepted plan passes edits outside its Scope as drift (0059). A worker never presented its scope and can't explain drift to anyone, so outside its owned paths it is denied.
- **A done → running transition, or a revert marker, for a bad merge.** Not chosen: re-merging an already-merged branch is a no-op, and a send-back would reuse the old base_sha. New phases keep history linear.

## Consequences

- **The gap above stands** until the server can see the repo's refs. Every merge commit is checkable after the fact: its parents should be `base_sha` and `merge_approved_sha` from `get_plan`.
- **A merge approval follows the content, not a reader**, as in 0060: it binds the rendering's text (report, base and head), and on the remote path the caller supplies `presented`.
- **Phases started before this change** have no `base_sha`; their merge rendering says "not recorded", and they need an approval like any other phase to reach done. That includes 2.2 itself if it is marked done after this code is deployed.
- **The worker scope stops edit tools, not the shell.** For shell writes, and for Codex workers, which run no AgentOps hooks at all, the owned-path diff check is the only enforcement, and it acts when the phase ends, not when the write happens.
- **A worker can't widen its own scope**: an `ExitPlanMode` it gets accepted doesn't replace an `owned_only` plan, and approves nothing.
- **The worker scope is local state**, like every session plan (0059): it lives in the checkout's `.context/`, and only the gate hook on that machine enforces it.

## Evidence

- Branch `plan/1/p3`.
- Tests:
  - stores: `nothing_reaches_done_without_a_merge_approval_for_that_head_on_sqlite` / `_on_postgres`, `an_imported_plan_keeps_every_column_under_new_ids`;
  - rules: `plans::tests::base_sha_is_recorded_at_start_and_a_restart_or_a_result_write_clears_the_merge_approval`, `done_needs_both_shas_and_an_approval_of_that_head`, `a_merge_is_approved_only_through_its_current_rendering_and_its_marker_parses_back`;
  - MCP: `set_phase_status_over_mcp_cant_mark_a_phase_done_without_its_merge_approval`;
  - routes: `a_member_approves_a_merge_through_the_route_and_status_moves_it_to_done_with_the_shas`;
  - the hook: `accepting_a_rendered_merge_approves_it_and_an_edited_or_stale_one_approves_nothing`, `a_merge_approval_leaves_the_session_scope_byte_identical`, `a_remote_repo_approves_a_merge_through_the_approve_route_with_kind_merge`;
  - the worker scope: `gate_cmd::tests::a_granted_worker_scope_allows_edits_under_owned_paths_and_denies_the_rest`, `hook_capture::tests::a_granted_worker_scope_is_enforced_by_the_hook` (its own accepted plan replaces nothing), `a_malformed_merge_marker_approves_nothing_and_leaves_the_session_plan_alone`.
- Decisions 909721, 927851, 927857, 927784.
