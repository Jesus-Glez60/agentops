# 0058. The Stop hook may turn a stop back once (verify gate)

H8 (Hermes ideas, round 2), 2026-12-10.

## Status

Accepted, 2026-12-10, with H8c. It adds a third blocking case to the two in [ADR 0049](0049-hooks-may-block-two-narrow-cases.md), on a different hook.

Amended 2026-12-10, after the wrap reviews. "At most once per turn" now means: a stop with no new repo edit since a nudge is never turned back again. On Claude Code a continuation carries `stop_hook_active` and is never blocked. On a host without the flag, an agent that edits again after a nudge, still without checking, is nudged again for those edits. This closes a hole: Claude Code fires no Stop on a user interrupt, so a turn-scoped "already nudged" silenced the edits of a later turn that had no prompt row. The "caps continuations at 8" point below is from Claude Code's hooks reference (Stop decision control).

## Context

Hermes runs a `pre_verify` callback once per turn: when code was edited and the agent is about to finish, it can keep the agent going. AgentOps had no Stop hook. Agents here sometimes finish a turn having edited code without running the tests, so a check the user would have asked for never ran.

## Decision

- **Opt-in.** The gate is installed only by `agentops connect --verify-gate`. It is off by default, and connecting again without the flag removes it.
- **When it fires.** The `Stop` hook turns a stop back (`decision: "block"`) only when the turn edited a file under the repo and no check ran after the last such edit. A check is a Bash call `is_verify_command` matches, passed or failed: the gate asks whether the checks ran, not whether they passed.
- **At most once per turn.** The host's `stop_hook_active` stops a second block, and so does a `verify_nudged` row recorded with the first, because Codex's flag hasn't been seen live.
- **What it says.** It names the repo's check command: a memory tagged `verify-command`, else the last check the repo ran, else "run the repo's tests and build". The agent may also say why the checks don't apply.

## Alternatives considered

- **Always on.** Rejected. A stop that bounces is a behaviour change people should choose; some repos have no checks.
- **Inject a reminder instead of blocking** (`additionalContext` on Stop). Rejected. Claude Code shows it as hook feedback and continues just the same, so the block costs no more and works the same way on Codex.
- **Block until the checks pass.** Rejected. It could loop, and a failing check may be the point of the turn. Claude Code also caps continuations at 8.

## Consequences

- A turn that edited code without checking costs one more round, and tells the agent the exact command.
- **Not seen by the gate:** edits made through Bash scripts; on Codex, possibly any edit made through `apply_patch`. The gate stays silent there, which fails open.
- One more remote call per turn for repos that opt in.

## Evidence

`handoffs/h8-report.md` §c; `hooks::stop` and its test `the_verify_gate_turns_a_stop_back_once_after_an_unchecked_edit`.
