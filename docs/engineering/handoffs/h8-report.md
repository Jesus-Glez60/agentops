# H8 Hermes ideas, round 2: report

H8 is the last milestone in the Hermes plan (the doc "AgentOps × Hermes", Milestones tab). It brings five Hermes patterns into AgentOps, each shipped and tested on its own. This report states facts only, each tied to a file, a commit or a command's output. Anything not checked is marked **unverified**.

## a. Pins once per context: dropped (2026-12-10)

H8a's spec said: "Check first whether repeating pins per prompt was a deliberate choice; no ADR says so. If it was, record why and drop this item."

It was deliberate. Three code comments say so, at `04d48cf`:
- `user_prompt_submit` in `agentops-mcp/src/hooks.rs` calls per-prompt pins the "combat context drift" mechanism.
- `build_pinned_context` in `agentops-mcp/src/session_guide.rs` says a pin is a standing directive sent from both hooks.
- `PIN_BUDGET` in `agentops-mcp/src/budget.rs` says pins resend on every prompt, and sizes the budget for that.

Planning found one more reason to keep them. SessionStart sends nothing for the `clear` and `fork` sources, so in those sessions the prompt hook is the only path for pins.

[ADR 0057](../adr/0057-pins-every-prompt.md) records the decision. The author approved dropping the item on 2026-12-10. No code changed, so the shared gates weren't run for this item.

| Check | Evidence |
| --- | --- |
| Whether per-prompt pins were deliberate was checked | Yes: the three comments above |
| If deliberate, the reason is recorded and the item dropped | Met. ADR 0057, linked from `06-notes-and-consolidation.md` (Pins) |
