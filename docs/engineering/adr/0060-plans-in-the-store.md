# 0060. Plans live in the store, and only an accepted plan approves them

Super plan mode, Phase 1 (SPM1), 2026-12-17.

## Status

Accepted, 2026-12-17. It amends [ADR 0059](0059-approval-gate.md): 0059 deferred "REST approvals (phone approval)". This record adds one REST approval route, used only as the gate hook's way of reporting an accepted plan to the server. No UI approves a plan, and phone approval stays deferred.

## Context

The "Super plan mode spec" has an overseer session plan a big task, deliberate on it with the council, and hand phases to workers. The plan has to outlive the overseer's context: a restart or a router handoff mustn't lose it. Before this, the gate knew a plan only as a Claude Code session's accepted `ExitPlanMode`, saved per session under `.context/agentops-plans/`, and the server stored nothing about plans. Tasks are flat and synced with Linear, so they couldn't hold milestones and phases.

## Decision

- **The model.** A plan has milestones, a milestone has phases, and a phase has a contract in milestone-spec shape (`goal`, `decided`, `items`, `done_when [{item, proof}]`, `owned_paths`, `forbidden_paths`, `depends_on`, `exposes`, `memory_ids`, `risk`). The four tables (`plans`, `plan_milestones`, `plan_phases`, `plan_links`) are soft-keyed like `session_handoffs` (decision 513908), with times in unix seconds on both stores. The contract is JSON text; `agentops_mcp::plans` owns its shape.
- **Approval is a comparison.** Each milestone has a `rev` that every edit raises in the same transaction: to the milestone, to one of its phases, or to the plan's header. A milestone is approved while `approved_rev` equals `rev`. So an approved contract can't change without falling back to unapproved. A phase's status and result are execution state and don't raise `rev`.
- **Contracts are checked.** A contract is refused with no owned paths, no done-when rows, no risk, a path that is absolute, empty (`.`), outside the repo or in `.context/`/`.claude/` (case-insensitive), a path both owned and forbidden, or a memory id not in the repo. `create_plan` validates everything first, so one bad contract writes nothing.
- **Phases follow a closed table** (`plans::TRANSITIONS`): pending → running, running → in_review or failed, in_review → done, failed or running, failed → running. A move to running needs the milestone approved at its current `rev`; the store checks and moves in one transaction and returns the approved contract and `rev`, which the executor freezes. A running or in-review phase's contract can't change.
- **Approval is meant to come from an accepted `ExitPlanMode`.** `get_plan render` gives the plan as Markdown, with no state in it (no approval, no phase status), ending in a marker, `agentops-plan: <id> approve: m<id>@<rev>, …`, which names exactly the milestones presented. When the author accepts it in a gated repo, `capture_approval` approves those milestones at those revs: in the local store, or through `POST /repos/{id}/plans/{plan_id}/approve` for a remote repo. The accepted text must contain the plan's current rendering of exactly those milestones, whitespace aside (`plans::approve`; remotely the route checks the `presented` text the hook sends), so an appended marker, an edited block or a stale render approves nothing. Then it is all or none, in one transaction with a conditional write per milestone (and `FOR UPDATE` on Postgres), so a milestone edited in between makes the whole approval fail. The hook says what happened, and says "unknown" when it can't tell (a server error or a timeout). The "Plan approved" note is linked to the plan.
- **There is no approve MCP tool.** The gate trusts every `mcp__agentops__*` tool by name (0059), so any agent could call one and approve its own plan. The `/approve` route needs `plans.approve` and the accepted text; the hook is its intended caller, not its only possible one (see Consequences).
- **Capabilities.** Reading plans needs `repos.view`. The write routes need the new `plans.edit`, and `/approve` needs the new `plans.approve`, both for admins and members, never viewers. `approved_by` is the caller's account (the session's or the personal API key's user), never taken from the body.

## Alternatives considered

- **Reuse tasks.** Not chosen. Tasks have no parent or order, and Linear sync assumes they are flat.
- **An approve MCP tool.** Not chosen, for the self-approval reason above.
- **A stored "approved" flag.** Not chosen. It would need every edit path to remember to clear it; comparing `rev` makes a forgotten path fail safe.
- **One JSON row per plan.** Not chosen. The conditional per-milestone write that keeps approval atomic is simpler on rows.
- **Keeping ids in migrate-graph.** Not possible on Postgres, where every repo shares the tables, so a copied id could collide. migrate-graph writes the tree under new ids and keeps every other column.

## Consequences

- **The trust boundary.** The server can't tell the hook from anything else holding the repo's key, and the text check doesn't change that: it compares text, so markup the author's view hides isn't caught, and on the remote path the caller supplies `presented` (and can fetch a rendering with `?render=true`). It binds approval to the current content and to the milestones shown, not to a human having read them.
  - A personal API key is checked like a session, so `plans.approve` applies. The instance-wide key skips capability checks (the existing model), and its approvals are recorded as `instance API key`.
  - Under the gate, an agent's `curl -X POST` to `/approve` is tier 3, so the human is asked. But 0059's open paths still reach the route with no ask: inline interpreter code, and scripts run by an in-scope test (0059, "Open paths under a plan").
  - A token only the hook holds would close this; it belongs to the deferred phone-approval work.
- **Approval needs the gate.** With the gate off, an accepted plan with a marker approves nothing, and the hook says so.
- **Claude Code only.** The gate records approvals only for Claude Code, so the approving overseer is a Claude Code session. Codex can read plans.
- **The session's gate approval is separate.** If plan approval fails, edits are still allowed under the session's plan, but no phase can start.
- **Guest repos** get no skills (gotcha 689949), so the `overseer` skill isn't there; the tools are.
- **Plan rows survive an organization deletion**, as other graph rows do (gotcha 54151).

## Evidence

- Commits `69192c9` (store), `e034344` (contracts and tools), `0559873` (routes), `6af8098` (approval through the hook), `0b8f578` (the overseer skill).
- Tests:
  - stores: `plans_round_trip_on_sqlite` / `_on_postgres`, `an_approval_racing_an_edit_never_approves_a_rev_it_did_not_see_on_postgres`;
  - rules: `plans::tests` (one per contract rule, every transition);
  - routes: `plan_routes_create_read_edit_and_approve_and_a_viewer_can_only_read`;
  - the hook: `accepting_a_rendered_plan_approves_its_milestones_and_links_the_note`, `a_remote_repo_approves_through_the_route_and_links_the_note`.
- Report: `docs/engineering/handoffs/spm1-report.md`.
