# H5b2 router UI and consolidation on the agent with quota: report

**2026-12-16.** H5b2 is Phase 0 of the "Super plan mode spec" doc. It was deferred out of H5b1 on 2026-12-03 ([h5b-report.md](h5b-report.md) §5). Scope, agreed with the author:
- `agentops route`'s full-screen terminal UI, with `--on-reset ask` answered in it;
- headless output and exit codes unchanged;
- consolidation on whichever agent has quota, for local and remote repos;
- H5b1's deferred live checks.

Facts only, each tied to a file, a commit or a command's output. Anything not checked is marked **unverified**. Evidence files are in `.context/h5b/` (gitignored, on the author's machine).

## 1. What shipped

All on `main`, fast-forwarded from `h5b2` and deployed as `8333f64` at 02:07 UTC on 2026-12-17.

| Commit | What |
| --- | --- |
| `219ed17` | **Route events.** `Notifier::event(&RouteEvent)`, a default no-op: `TurnStarted`, `Reading`, `Benched` (with unbench as `until: None`), `HandedOff`. They are sent beside the existing lines, so headless output doesn't change. |
| `3fda614` | **Drivers.** `TurnProfile { cwd, extra_args, no_hooks }` on `AgentDriver::run_turn` (the router passes the default). A live stream of display lines: assistant text and `→ tool`. stdout is read lossily (`read_until`), so an invalid UTF-8 byte no longer stalls a turn until timeout. stderr gets its own reader thread when streamed. Interrupt is checked on every loop iteration, not only on a quiet timeout. Claude's `structured_output`, `usage` and model are parsed, and so is Codex's `turn.completed` usage. |
| `b3cb886` | **TUI** (`router/tui.rs`, ratatui 0.30). It is used only when stdin, stdout and stderr are all terminals; anything else gets today's plain lines (no `--ui` flag). Panes: header, usage, handoffs and benched agent, live, log, footer. `--on-reset ask` opens a y/n modal that times out after 10 min and then stays, as `notify` does. Ctrl-C once stops the turn; twice, it restores the terminal and exits 130. After the screen closes, the log prints to the normal terminal, then the exit line. |
| `84a9a7b` | **Consolidation on the agent with quota.** `consolidate_backend = "api" \| "agent"` (flag `--backend`, then `.agentops/router.toml`, then `~/.config/agentops/router.toml`; **default `api`**). `router/judge.rs` runs each judgment as one agent turn in an empty temp dir. Claude Code gets `--json-schema … --settings '{"disableAllHooks": true}' --strict-mcp-config`; Codex gets `--output-schema … --ephemeral --skip-git-repo-check --sandbox read-only -m <codex_model>`. `pick_agents`/`run_with_fallback` in `router/mod.rs` skip a spent agent and try the other on a limit. Remote repos get two routes, `POST /repos/{id}/memories/consolidate/requests` and `…/verdicts` (§4). |
| `8333f64` | **Prompt-cache tokens stay out of `RUN_TOKEN_CAP`** (gotcha 897567, which supersedes 891758). Found by live D4: one Claude Code judgment carries about 26k cache tokens of its own system prompt. |

**Not `--bare`** (gotcha 891743): bare mode never reads the subscription login. `disableAllHooks` was live-gated instead, below.

## 2. Done-when → proof

| # | Done when | Proof | Result |
| --- | --- | --- | --- |
| D1 | The TUI shows usage, turns, handoffs, benched agent | Seven `TestBackend` render tests in `router/tui.rs`. A real pty run (`stty rows 40 cols 120`, a fake `claude`): alternate screen entered and left, panes and live stream drawn, log printed after restore, exit 0 (`tui-fake-claude.txt`). Live: the Claude → Codex rehearsal in §5 (`tui-rehearsal.raw`) | Met, except the benched agent, which shows in the render tests only: a `manual` handoff benches nobody |
| D2 | `--on-reset ask` works in the TUI | `ask_on_reset_is_answered_in_the_tui_and_a_timeout_stays` (fake clock, TUI notifier: `y` switches back, a timeout stays) | Met |
| D3 | Headless output and exit codes unchanged | The router harness tests pass with only the fake's new `run_turn` argument changed. Headless `Terminal` keeps the default no-op `event` | Met |
| D4 | A consolidation runs on the agent with quota | **Local:** `d4-local.json`, provider `claude-code`, model `claude-opus-5-5`, proposal 3 written as needs-review. **Remote:** `d4-remote.json`, this session (`12a0a151…`), 3 candidates judged, provider `claude-code (client)`, model `claude-opus-5-5`, `cap_reached: false`, input 6 + cache 83,018, output 596, 3 not worth merging. | Met |
| D5 | H5b1's deferred live checks ran | See §5 | **Partly**: hook trust, `session_model` and the Claude → Codex receipt binding ran live. Row 9 and a live Codex → Claude Code handoff did not |

**The `disableAllHooks` gate** (the plan's stop condition):
- A plain `claude -p` run logged 2 `hook_started` events (`hooks-control.jsonl`). The same run with `--settings '{"disableAllHooks": true}'` logged 0 (`hooks-disabled.jsonl`).
- The result event carried `structured_output` and `usage`, and `apiKeySource` was `none` (the subscription login).
- That capture, trimmed, is `tests/fixtures/router/claude-structured.jsonl`.

**Live D4 notes:**
- The `disableAllHooks` gate above was run before D4, as the plan required.
- `d4-local.json` predates `8333f64`. Its `input_tokens` 26,509 still includes the cache tokens, which is what led to the fix.
- In the remote run, three judgments fit under the cap only because of `8333f64`. Before it, the first judgment alone passed 20,000.

## 3. Tests and gates
- `agentops-test-remote` (thedamnserver): agentops-cli 205, 210 and 219 passed after steps 1–3. Full Rust 1685/0 after step 4. The four touched crates 823/0 after `8333f64`.
- **The autodeploy gate** (all suites, in containers) passed at `8333f64`: testing at 01:59:03, building at 02:03:53, deployed at 02:07:52 UTC.
- After the deploy, `POST …/consolidate/requests` with an unknown session returned `200 {"requests":[]}`.
- Test names added:
  - Router: `a_quota_handoff_sends_turn_reading_bench_handoff_and_unbench_events_in_order`, `a_one_off_turn_skips_a_spent_agent_and_falls_back_on_a_limit`.
  - Drivers: `an_invalid_utf8_line_doesnt_stall_the_turn`, `a_stderr_flood_reaches_the_stream_without_blocking_the_agent`, `an_interrupt_stops_an_agent_that_never_goes_quiet`, `a_profile_sets_the_cwd_and_args_and_skips_the_hooks_notice`, `a_real_structured_claude_turn_gives_the_schema_reply_its_tokens_and_model`.
  - Lock: `a_panic_while_routing_releases_the_lock`.
  - Proposals: `generate_with_calls_the_judge_once_per_candidate_with_the_token_floor`, `a_judge_failure_mid_batch_keeps_what_was_made_and_leaves_the_rest_open`, `client_verdicts_reject_foreign_candidates_and_drop_stale_ones`, `prompt_cache_tokens_are_logged_but_not_counted_against_the_cap`.
  - Heavy-api: `client_consolidation_asks_nothing_for_a_quiet_session_and_rejects_a_foreign_verdict`.

## 4. The verdicts route is a trust boundary
- The client judges each candidate itself and posts its reply to `…/verdicts`. The server:
  - rejects a `candidate_id` that isn't open for that session;
  - drops a reply whose `digest` no longer matches the sources as stale;
  - runs the reply through the same `parse_proposal` and title-slug guard as an API reply;
  - records the provider as client-asserted (`"<agent> (client)"`).
- Both routes use `tenant_and_capability` with `CAP_REPOS_VIEW`, the same check as `consolidate_json`.
- **Not defended:** a client with repo access can still write any well-formed proposal text for an open candidate. Proposals are needs-review, so a human sees each one before it counts.

## 5. Live checks

| Check | Status |
| --- | --- |
| Codex hook trust | **Met.** The author approved all 8 hooks in `/hooks`. `~/.codex/config.toml` gained a `[hooks.state]` entry with a `trusted_hash` for each (gotcha 897573). |
| `session_model` on a router-run Codex session | **Met.** `get_session` on `01a281ce…` shows `SessionStart: received a handoff … (receipt 897571)`, `SessionStart: gpt-5.6-terra`, then prompt and recall rows. All of it came from Codex's own hooks, without `--dangerously-bypass-hook-trust`. |
| D1 live: Claude → Codex rehearsal in the TUI | **Met** (`tui-rehearsal.raw`). Command: `agentops route --agent claude-code --handoff-at 0.0 --max-turns 2 --codex-model gpt-5.6-terra --task "<two steps>"`, in a pty at 140×40. What it did:<ul><li>The TUI drew Claude Code's turn (live `READY`, usage 72%).</li><li>The handoff pane read `02:22 UTC manual #897571 claude-code → codex`.</li><li>Codex's turn followed, with its stderr in the live pane.</li><li>The log printed after restore; exit 2 (max turns), as bounded.</li></ul>Codex went from 31% to 33%. `--handoff-at` is a hidden flag. |
| Row 9 (a real Claude → Codex quota handoff) | **Unverified.** Codex is at 33%, with a reset around 2026-12-31 (`resets_at` 1798738798). The agreed bound, abort above 35%, leaves room for about one turn, which is not enough for an 8-turn task. |
| Codex → Claude Code | **Unverified live.** Only the Claude → Codex direction ran, with trigger `manual`. A real Codex quota hit is still unsafe to provoke on a free 30-day window. |

**Seen in the rehearsal, not fixed:**
- **Codex repeated step 1.** The handoff prompt carries the task text word for word, including "Step 1 (this turn)", so Codex replied `READY` instead of doing step 2. This comes from the test task's wording, not the router.
- **The handoff summary's LLM call failed.** The prompt said "Rejected approaches, constraints and blockers: not recorded (the LLM call failed)". The cause wasn't looked into. **Unverified** whether it predates H5b2; H5b2 didn't change the handoff summary.

## 6. Known gaps
- **The last live line can be left undrawn** when a turn ends right after it. The log printed after restore has the whole outcome, but the live pane may lag by one line at exit.
- **Terminal restore on panic** relies on ratatui's panic hook, wrapped in `Ui::start`. It is unit-tested only for the route lock (`a_panic_while_routing_releases_the_lock`); it was not tried in a real pty.
- **`docs/openapi.yaml`** lists the two new routes but not the older consolidate and handoff routes. This gap predates H5b2.
- **Remote `--generate` with `--backend agent`** isn't supported; it bails with a message. `--generate` runs on the agent locally only.
- **Codex as the judge** is tested with a fake binary only (`a_judgment_falls_back_to_codex_and_returns_its_reply_and_tokens`). No live Codex judgment ran, to save its window.
