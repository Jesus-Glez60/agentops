# H5a router: report

**2026-12-02.** Milestone H5a is the first half of H5, the router, in the Hermes plan (the doc "AgentOps × Hermes: patterns to adopt and improve", Milestones tab). It covers facts only, each tied to a file, a docs node or a command's output. Anything not verified is marked **unverified**.

## 0. Step 0: the quota probe

Step 0 runs before any router code. For each agent it records:
- what happens when its limits hit: the message, the exit code, any hook event or field, and the reset time;
- where usage can be read before the limit.

The answer comes from this Mac's own history and the agents' docs. No limit was triggered on purpose.

**Result:**

| Agent | Before the limit | At the limit | Reset time | Hook | Verdict |
| --- | --- | --- | --- | --- | --- |
| Claude Code | The status line's `rate_limits.five_hour` and `seven_day` (`used_percentage`, `resets_at`); interactive only, subscribers only | Transcript line `error: rate_limit`, 429, `quotaLimits {status: rejected, rateLimitType, resetsAt}`; text "You've hit your session limit · resets 1:10pm (America/Tijuana)" or "…weekly limit · resets Oct 4 at 11pm…" | `resetsAt` (Unix seconds); text only before 2026-09-27 | `StopFailure` with `error: rate_limit` (log-only) | **Conditional GO** |
| Codex | The rollout's `token_count.rate_limits`: `used_percent`, `window_minutes` (300, 10080, 43200), `resets_at` | Three stages: a 100% reading, then a turn whose reading has a null window, then that turn ends empty (`last_agent_message: null`, ~0.5 s); no error event is logged | `resets_at` (Unix seconds) | `PostModelRequest` with `status: failed` (diagnostic); `Stop` | **GO** for the warning, **conditional GO** for the hit |

**Evidence** (`.context/h5a-probe/`, gitignored):
- `claude-limit-records.jsonl`: 40 limit records from `~/.claude/projects/**/*.jsonl`. 31 are structured (30 `five_hour`, 1 `seven_day`). The other 9, from 2026-09-18 to 09-21, carry the reset time only in the text.
- `codex-rate-limits.jsonl`: one reading per window, plus the 2026-07-02 run-up and the empty turn.
- `summary.md`: the counts and where each comes from.

**Docs:**
- `claude-code-hooks`: `StopFailure`.
- `claude-code-statusline`: `rate_limits`. These docs were indexed this session.
- `codex-cli`: `PostModelRequest`, `Stop`, and hook trust.

**What the evidence rules out:**
- Codex's `rate_limit_reached_type` and `spend_control_reached` are null in all 1273 readings.
- A null last message alone isn't a Codex hit signature: 26 of 39 empty turns follow ordinary readings.
- `~/.codex/logs_2.sqlite` has 0 log rows.
- Claude Code transcripts carry no usage reading before a rejection.

**Passive loggers** (local, untracked; they capture what only a live limit shows):
- **Claude Code:** `StopFailure` in `.claude/settings.local.json` runs `.context/h5a-probe/claude-stopfailure.sh`, which appends to `stopfailure.jsonl`.
- **Codex:** `PostModelRequest` and `Stop` in `.codex/hooks.json` run `.context/h5a-probe/codex-limit.sh`, which appends to `codex-limit.jsonl`. It logs:
  - a failed request;
  - an empty turn whose rollout ends in a null or 100% window.
- **Checks:** hand-made payloads, two that must log and three that must not; `claude -p` still runs, and the project hooks still record the session.
- **To turn the Codex logger on,** trust the two new entries in Codex's `/hooks`. Until then Codex skips them (gotcha 552170). `agentops connect` can rewrite `.codex/hooks.json`; if it does, re-add the entries.

**Unverified until a limit hits on its own:**
- the stdout, stderr and exit code of `claude -p` and `codex exec` at a limit;
- the `StopFailure` payload (`error_details`);
- the `status` and `error` of a Codex `PostModelRequest` at a limit.

**Dropped:** a probe for the outgoing agent's process id.
- The H5a scope says the router owns both agents' processes and stops the outgoing one before starting the receiver. A process it spawns is its child, so it has the id.
- Sessions it didn't start keep H4's hook lock as the backstop.

**Notes:**
- 574008: Claude Code's limit signals.
- 574009: Codex's limit signals.
- 574010: the decision, which replaces the process-identity entry in 558935.
