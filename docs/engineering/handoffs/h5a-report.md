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

## 1. The router

`agentops route` (`agentops-cli/src/router/`) is a headless loop: one `claude -p` or `codex exec` process per turn, in the repo root. The contract is in [07-mcp-and-rest-contracts.md](../07-mcp-and-rest-contracts.md). Commits:

- `a86c127`: `session_handoffs."trigger"` (`manual`, `quota`, `billing`), SQLite migration 31, Postgres `DO` block, `hand_off_as`, and the REST body field.
- `46e43bf`: the receive route and the session's open-handoff route, with CLI wrappers.
- `e07111b`: the router, its drivers and the command.

**Design:**
- **Logic and process control are separate.** `Router::run` holds the decisions, behind four traits: `AgentDriver`, `Handoffs`, `Clock` and `Notifier`. The harness tests drive it with a fake agent that logs its starts and exits, fake handoffs, and a fake clock the agent advances per turn. `drivers.rs` holds the real processes, and `cmd.rs` holds the guards.
- **Quota is `status: rejected`, nothing weaker.** The real stream in `tests/fixtures/router/claude-ok.jsonl` is an `allowed_warning` at 94% with `overageStatus: rejected`, and it classifies as no limit. `claude-limit.jsonl` is synthesized in the shape of step 0's transcript records. Its benching time is the latest reset among the refusing windows.
- **The router binds the receipt itself.** Codex's project hooks don't run under `codex exec` until trusted (gotcha 552170), so the receive route makes the bind independent of hooks. When a hook also presents the receipt for the same session, that's accepted, because the taker can present it again.
- **A lost handoff reply is recovered.** `hand_off` failing is followed by `GET …/sessions/{session}/handoff`. An unbound handoff to the intended agent is taken as the receipt.
- **Process control.** Each turn runs in its own process group, so a stop reaches the agent's tools (gotcha 579058). Ctrl-C is caught: before a bind it cancels the receipt, and after a bind it names the session.

**Done-when rows → proof** (all in `router/`):

| # | Row | Test |
|---|---|---|
| 2 | A scripted limit hands off with `trigger = quota`, and the receiver takes the receipt | `a_limit_hands_off_with_trigger_quota_and_the_receiver_takes_the_receipt`, `a_handoff_to_claude_code_binds_a_fresh_session_before_its_first_turn` |
| 3 | No receipt stops and notifies | `a_handoff_that_returns_no_receipt_stops_and_notifies` |
| 4 | A reset inside the threshold causes no switch | `a_reset_inside_the_threshold_is_waited_out_without_a_switch` |
| 5 | All spent waits for the earliest reset, then continues | `with_every_quota_spent_it_waits_for_the_earliest_reset_then_continues` |
| 6 | Each reset setting, at each scope; switching back is a new handoff | `each_reset_setting_behaves_as_described_and_switching_back_is_a_new_handoff`, `the_reset_setting_comes_from_the_flag_then_the_repo_then_the_user` |
| 7 | A second agent in another checkout is refused | `a_worktree_is_refused_and_the_main_checkout_is_not`, `a_second_router_in_a_checkout_is_refused_…`, `both_drivers_run_their_agent_in_the_repo_root` |
| 8 | The outgoing process has exited before the receiver starts, with the hook unreachable | `a_limit_hands_off_…` (log order: exit, handoff, start; `FakeHandoffs` has no hook) |
| 10 | Every handoff is in `session_handoffs` with its trigger | `a_handoff_keeps_its_trigger_and_an_older_row_reads_as_manual` (SQLite), the Postgres round trip, and the dashboard route test |

**Also tested:**
- Outages, bare 429s and other failures never hand off.
- With every agent spent and no reset time, the run exits 4.
- A refused bind stops without cancelling the receipt.
- A Codex receiver that never starts gets its receipt cancelled.
- A Claude Code receiver that fails to start is retried once, on the same session.
- Ctrl-C before and after a bind.
- A timed-out turn kills its whole process group.
- `--handoff-at`, and the max-turns exit.

**Decision 513908's "Deferred to H5a" list:**
- **The lost-reply gap:** closed for the router (the GET route). The CLI's own `agentops handoff` still can't recover a lost reply; it can use the same route in H5b.
- **Process identity:** dropped (574010). The router owns its agents' processes.
- **Re-deferred to H5b:** recording `from_agent` per session; pruning; the layer per checkout; a `--cancel` server fallback; atomic local files.

**Gates:**
- Full Rust suite: 1468/0 at `8dc68e5`, which deployed at 02:45 UTC.
- Prompt eval at `8dc68e5`: 14/20, MRR 0.417 (from 0.427, no hit lost), p50 163 ms, p95 318 ms over 200 runs (`.context/h5a/recall-eval-repeat10.txt`). The p95 is up from about 185 ms in one run right after a deploy. **Unverified:** whether that is warm-up or regression. The MRR drift fits the new notes competing for ranks, as in H4. **Unverified.**
- Work eval: 4/20 ×3, the re-baselined gate (`work-recall-eval-{1..3}.txt`).

**Live smoke** (`.context/h5a/smoke-{1,2}.err`), each fix needed to get it through committed as `9e541e8`:
1. **The first runs never handed off.** One finished in a single turn, and the router checks DONE before the rehearsal threshold. The next one had a reading with no utilization: an `allowed` event carries only per-window figures (five_hour 0.64, seven_day 0.71). A reading now falls back to the fullest window, and there's a fixture for it.
2. **Codex then refused:** "The 'gpt-5.5' model is not supported when using Codex with a ChatGPT account". That is `~/.codex/config.toml`'s default. `--codex-model` now passes `-m`.
3. **The full run:** `agentops route --task "<two steps>" --agent claude-code --handoff-at 0.0 --codex-model gpt-5.6-terra`.
   - Turn 1: Claude Code, at 71%.
   - Handoff with receipt 584174, trigger `manual`.
   - Turn 2: Codex, which bound the receipt at `thread.started` (session `01a239ce…`).
   - Turn 3: `codex exec --sandbox … -m … resume <id>`, which wrote the file and replied DONE. Exit 0.
   - `GET …/sessions/b02b4657…/handoff` on the live server returns `to_session` = that Codex session and `trigger: manual`.
4. **Codex alone:** `--agent codex`, one turn, the file written, exit 0.

Receipts 584172 (bound to the Codex session that refused its model) and 584174 remain, as test data.

**Still unverified:** a real `status: rejected` stream. That's row 9, in H5b.
