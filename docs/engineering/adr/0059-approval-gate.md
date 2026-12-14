# 0059. The human approval gate: PreToolUse blocks what an accepted plan doesn't cover

From the requirement doc "AgentOps — Human Approval Gate (IBM Rule) Requirement", v1 slice, 2026-12-14. The spike results are in `docs/engineering/spikes/gate-v1.md`.

## Status

Accepted, 2026-12-14. It supersedes part of [ADR 0049](0049-hooks-may-block-two-narrow-cases.md): `PreToolUse` now also blocks in a third case. When a repo's approval gate is on, a Claude Code tool call that no plan accepted by a human covers is blocked. 0049's two cases are unchanged.

**Amended 2026-12-14 (gotcha 805586).** Read-looking MCP tools now pass with no plan, and any other tool needs a `tool:` line naming it. Both rest on trusting names:

- **The read rule judges a tool by its name**, because the hook never sees an MCP tool's `readOnlyHint`. The payload carries only `mcp_server {name, source}`. A tool counts as a read when its name's first word is `read`, `get`, `list`, `search`, `find`, `guide`, `describe` or `view`, and none of its words is a write word (`create`, `update`, `delete`, `send`, `run`, …). A writer named like a reader (`get_and_archive_all`, or one whose write word isn't on the list) passes unasked.
- **`mcp__agentops__*` is trusted by server name.** A different server registered as `agentops` would pass too.
- **A `tool:` line fully trusts the tool it names, irreversible MCP tools included.** Tier 3 can't be covered only for Bash and file edits. `tool: *`, `tool: mcp__*` and lines naming Bash or an edit tool are dropped and reported.

## Context

The requirement draws on a 1979 IBM training slide: a computer can never be held accountable, so it must never make a management decision. Here, that means an agent may investigate freely, but it may change things only inside the scope of a plan a person approved, and that approval is on record.

Claude Code already has the approval step. The human accepts a plan through ExitPlanMode, and the spike showed that, in every mode tested, only an accepted plan fires `PostToolUse` on ExitPlanMode. What it lacks is a check that the work stays inside the plan's scope.

## Decision

**What counts as approval.** An accepted ExitPlanMode is the approval. The plan text comes from `tool_response.plan`. The plan's `## Scope` section becomes the session's approved scope. Each line is either a path (an exact file, or `dir/` for everything under it) or a `cmd: <prefix>` line.

**Risk tiers** (`agentops-mcp/src/gate.rs`, checked from the top down):

| Tier | What | With the gate on |
|---|---|---|
| 3: irreversible | `rm -r`, `git push`/`rebase`/`reset --hard`/`clean`, SQL `DROP`/`TRUNCATE`, deploy CLIs, `agentops gate`/`connect`/`disconnect`/`hook-capture`, secrets, and anything but plain reading that touches `.context/` or `.claude/` | Claude Code asks the human every time, plan or not |
| 0: read | Read, search and planning tools, every `mcp__agentops__*` tool, and read-only Bash with no redirect, substitution, `tee` or output flag (`find` limited to an allowlist of flags) | Always allowed |
| 1: scoped write | Edit, Write, MultiEdit and NotebookEdit; the repo's checks; `git add`/`commit`; `cmd:` lines | Allowed only when the accepted plan's scope covers it |
| 2: everything else | Unknown commands and tools, and every shell redirect | Denied; the reason says how to amend the plan |

**Where it is enforced.** On the client, in `agentops hook-capture` (`gate_check`, which runs first in `process_pre_tool_use`), against local files:
- `.context/agentops-gate.json` says whether the gate is on.
- `.context/agentops-plans/<session>.json` holds the session's approved plan.

No server call is involved, so a server outage neither blocks nor unblocks a session.

**What happens when the gate's own state can't be read:**
- A corrupt or unreadable gate or plan file blocks tier 1 and up. Reads, planning and ExitPlanMode stay open, so the session can always re-plan.
- With the gate on, a payload that can't be parsed or a missing session id is also denied.

**Which record wins.** The plan cache is the authority. After writing the cache, `capture_approval` records a Decision note tagged `approval-gate`, in memory class `progress`, so it is kept but never recalled. For a remote repo it goes through the server's `add_note`, with the session id, so `get_session` shows it. For a local repo it goes into the local graph, which has no session feed. Turning the gate on or off writes a note the same way. If the note can't be written, the approval still stands and the user is told.

**Default.** `agentops connect` turns the gate on only for a fresh connect: no remote marker and no AgentOps hook before the run, with Claude Code hooks being installed. Existing connections stay off until `agentops gate on`. An existing gate file, including a `gate off`, is never overwritten. Guest connects never turn it on.

**Plan flow.** On ExitPlanMode the CLI sends `gate_enabled`. The server's plan check then also requires a heading that is exactly "Scope", on both the full and the short path. A gate-off repo, a guest repo and an older CLI see no change.

## Alternatives considered

- **A server-side `gate.check` on every tool call, failing closed when the server is unreachable**, as the requirement doc describes. Not chosen. It would add a round trip to every tool call, which is the reason ordinary edits never reach the server (gotcha 518878). It would also have blocked every write during the 10-hour Postgres outage and the deSEC DNS outage.
- **A TUI review pane and REST approvals (phone approval)**. Deferred. Claude Code's own plan dialog and `ask` prompt already put a human in the loop.
- **Native `permissions.ask` rules for tier 3**. Not tested in the spike. They can't express "no plan, so deny", and they live in `.claude/`, which an agent can write.

## Consequences and known gaps

- **Threat model:** the gate stops a mistaken agent, not a hostile one. The gate files live where the agent's own code could write them, so a test in scope could flip them.
- Bash edits (`sed -i`, scripts) and code run by an in-scope test aren't checked against the scope. Only the commands themselves are classified.
- The gate is inert in unconnected folders, guest-connected repos and Codex (no ExitPlanMode). It only takes effect once the CLI is reinstalled at protocol 8 or later.
- Headless `claude -p` has no ExitPlanMode, so with the gate on it can't edit. That includes a handoff receiver in a gated repo. There is no exemption, because an agent could claim to be headless.
- `bypassPermissions` was not tested. It may resolve every `ask`.
- Subagents share the parent's session id, so the parent's plan covers them. `/clear` starts a new session id, which needs a new plan.
- An agent with shell access can drive a nested Claude Code session (the spike did, through tmux). The gate denies `tmux` as tier 2 unless a plan lists it.
- Denies and asks aren't recorded. Only approvals and toggles are.
- `.context/` is gitignored, so gate state doesn't travel with a clone.

## Evidence

- `docs/engineering/spikes/gate-v1.md`: acceptance signal, plan location, `ask` in each mode, session ids, and auto-mode acceptance.
- `agentops-mcp/src/gate.rs` (classifier and tests); `agentops-cli/src/hook_capture.rs` (`gate_check`, `capture_approval` and tests); `agentops-cli/src/gate_cmd.rs`.
- Gotchas 794277 (find flags), 794278 (plan in `tool_response`) and knowledge 794310 (auto-mode acceptance).
