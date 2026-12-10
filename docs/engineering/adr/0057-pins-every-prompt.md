# 0057. Pins are sent on every prompt

H8 (Hermes ideas, round 2), 2026-12-10.

## Status

Accepted, 2026-12-10. The author decided it while planning H8; it closes H8a.

## Context

H8a proposed sending pins once per context, as Hermes does: SessionStart (startup, resume, compaction), and a prompt only when the pin set changed. The item's own spec said to check first whether repeating pins per prompt was deliberate and, if it was, to record why and drop the item.

It was deliberate, but only code comments said so:
- `agentops-mcp/src/hooks.rs` (`user_prompt_submit` doc): pins are "re-injected on every turn, the 'combat context drift' mechanism -- a pin is a standing directive".
- `agentops-mcp/src/session_guide.rs` (`build_pinned_context` doc): a pin is "a standing directive the agent should never lose sight of mid-session", called from both hooks.
- `agentops-mcp/src/budget.rs` (`PIN_BUDGET`): "Pins resend on every prompt, so their size is a cost on every turn."

Planning also found that SessionStart sends nothing for the `clear` and `fork` sources: it returns early unless the source is `compact`, `resume` or `startup`, or a handoff receipt is present. For those sessions, the prompt hook is the only path for pins.

## Decision

- **Pins stay on every UserPromptSubmit**, trivial prompts included, and on SessionStart and SubagentStart as before.
- **The cost is capped by `PIN_BUDGET` (3,000 characters) and `PIN_LINE_MAX` (180)**, not by sending less often. A pin that doesn't fit is named in the block's closing line, never dropped silently.
- **H8a is dropped.**

## Alternatives considered

- **Send pins once per context and on change (Hermes).** Rejected. A pin is a rule the agent must keep following through a long session, and nothing measures drift, so the saving can't be weighed against what it would cost. It would also need its own fix for `clear`/`fork` sessions, which get no SessionStart pins.
- **Skip pins on trivial prompts only.** Rejected for the same reason: a short "ok" often starts the next stretch of work.

## Consequences

- Each prompt costs up to 3,000 characters of pins. The budget comment is now the place to revisit that cost.
- Reopen this if a drift measurement exists, or if prompt caching makes a stable system section cheaper than per-turn context for the hosts AgentOps supports.

## Evidence

The comments cited above, at commit `04d48cf`; the H8 plan's research (2026-12-10); `handoffs/h8-report.md` §a.
