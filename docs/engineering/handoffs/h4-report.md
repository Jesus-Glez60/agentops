# H4 handoff: checkpoint and receipt

**2026-12-01.** This report covers milestone H4 of the Hermes plan (the doc "AgentOps × Hermes: patterns to adopt and improve", Milestones tab) and the H3 wrap's must-fix list that came before it. Facts only, each tied to a commit or a command's output; anything not verified is marked **unverified**.

**Result:** H4 shipped in six steps and two fixes, all live at `4ac579c`.
- A Claude Code session handed off on production. Codex's first reply named the task, the handing agent and the receipt.
- The handed-off session was told why at its prompt, and its Write was denied by AgentOps.
- Every "Done when" row and every shared gate holds.
- The live check found two bugs the unit tests missed, both fixed before the final run (§3).

| Done when | Result | |
| --- | --- | --- |
| Handoff on a recorded session returns a receipt, and the stored guide matches the hash | `a_handoff_freezes_the_guide_under_its_hash_and_refuses_a_second_one`. Live: receipt 523836, hash `fbb711c7…` | Met |
| A wrong or missing receipt is refused with a clear error | `a_receipt_binds_only_for_its_agent_its_hash_and_one_other_session`: wrong hash, wrong agent, own session, unknown, taken, cancelled. A start with no receipt is a normal start. The route test checks that the hook output says "not accepted" with `handoff_bound: false` | Met |
| A note or tool event from a handed-off session is refused while its session end still syncs usage and consolidates; a receipt from the wrong session is refused; handing back works as a new handoff | `a_handed_off_session_is_denied_tools_records_nothing_and_cancel_lifts_it`, `a_handed_off_session_is_refused_writes_but_can_end_and_its_receiver_can_hand_back` and `a_handed_off_sessions_ordinary_edit_reaches_the_server_and_is_denied`; the last goes through the client filter. Live: §2 | Met |
| With no LLM key, the handoff succeeds and marks the three fields as missing | `a_handoff_freezes_the_guide…` (no key), and a failed call in `with_a_key_the_llm_fills_the_three_lists_and_a_failed_call_still_hands_off` | Met |
| By hand: a Claude Code session hands off, and Codex's first reply names the active task from the guide | §2 | Met |
| `get_session` on either side shows the handoff | Live, both sessions (§2) | Met |
| The LLM call stays inside its token budget | `a_handoff_request_stays_inside_its_budget_and_keeps_the_newest_intents`: output `HANDOFF_MAX_TOKENS` = 2,048, prompt ≤ `HANDOFF_INPUT_MAX` = 6,000 characters | Met |
| Shared gates hold | Rust 1425/0, web 202, marketing 7 at `59d030b`; the fixes' crates pass again at `4ac579c`. Prompt eval 14/20, MRR 0.431, ranks identical in 5 processes. Work eval 5/20 ×3 (the gate, re-baselined after H3). p95 167 ms over 200 remote calls | Met |

## 1. What shipped

| Step | Commit | What |
| --- | --- | --- |
| H3 | `3e5e590`, `8cb5cf9`, `195b28a` | The H3 wrap's must-fix list. **Slug:** the title is trimmed before its slug is hashed. **Docs and help text:** stale docs fixed, help text joined. **Work eval gate:** re-baselined to 5/20. The H2-build rerun was skipped with the author's agreement: it would have pointed an old binary at production Postgres, and work recall writes rows there. The scoring code is unchanged since `01e741e` |
| 1 | `8d12d4a` | `agentops_security::api_key::sha256_hex`, shared by the API key hash, the masked slug and the receipt. `sources_digest` keeps its streaming hasher, and a test pins its framing |
| 2 | `87d1919` | **`session_handoffs`:** SQLite step 30; Postgres `schema.sql`, `wipe_repo` and `migrate-graph` with ids remapped. **Store methods:** `record_handoff`, `handoffs`, `open_handoff_from`, `bind_handoff` (at most once) and `cancel_handoff` (unbound only); an unbound handoff expires after 24 hours. **Tests:** one pins that a `ToolOutput` node is never recalled. **Decision 513908:** sessions aren't nodes, so a table replaces the doc's edge |
| 3 | `7983e37` | **`handoff::hand_off`** freezes the session guide, redacted, as a `ToolOutput` node; the receipt is the node id plus its SHA-256. **LLM fields:** one budgeted LLM call adds rejected approaches, constraints and blockers. Without a key, or when the call fails, the guide says why and `llm_fields` is false. **Agents:** claude-code or codex only |
| 4 | `600552a` | **Tool and routes:** the MCP tool `hand_off_session`, `POST /repos/{id}/sessions/handoff` and `…/{receipt_id}/cancel`, and `handoff` in the capability list. **CLI:** `agentops handoff --to/--session/--reason/--cancel`. The hooks record the last session in `.context/agentops-session.json`, and the receipt waits in `.context/agentops-handoff.json`. **Errors:** `remote_send` now reports the server's error text |
| 5 | `712f83b` | **Receipt at session start:** hook-capture presents a receipt only to the agent it names, under a day old, and deletes the file once it is taken. `handoff::receive` checks the receipt and puts the frozen guide first. **Envelope and protocol:** the envelope carries `handoff_bound`, and `CLI_PROTOCOL` is 4 |
| 6 | `59d030b` | **One writer per task:** a handed-off session's `pretooluse` is denied (except `agentops handoff`), its prompt is told why, and its other events stay silent; nothing is recorded. Its MCP write tools are refused, except `end_session`, `report_usage` and `hand_off_session`. **Hand-back:** a receiver carries the guide it took into its own handoff. **`get_session`:** lists handoffs |
| fix | `eaf89d5` | **Bug:** a handed-off session's ordinary tool calls never reached the server (§3). **Fix:** the checkout lists its handed-off sessions in `.context/agentops-handed-off.json`, and only those sessions skip the hook filter |
| fix | `4ac579c` | **Bug:** a re-handoff after a cancel hit Postgres's natural-key index (§3). **Fix:** the guide path is now `handoff:<session>:<nanos>` |

## 2. Live checks

All on production, in this repo, with the CLI reinstalled from `eaf89d5`.

1. **Outgoing session.** `claude -p` stated a marker task: rename PEREGRINE-LEDGER to `ledger_core`, don't do it. That created session `2b7807d9-…`.
2. **First handoff.** `agentops handoff --to codex --session 2b7807d9-… --reason "H4 live check"` returned receipt 518877. The tenant's key filled the three fields: "Constraints: Reply with only 'OK' and do not perform the rename".
3. **Prompt refusal.** `claude -p --resume 2b7807d9-…` quoted the refusal verbatim: "AgentOps: this session handed its task to codex (receipt 518877), so it may no longer write…". The write probe in the same run was inconclusive: Claude Code's own permission prompt blocked a `/tmp` path, and AgentOps never saw it. That led to the first bug.
4. **Cancel and re-handoff.** `agentops handoff --cancel` cancelled 518877. Re-handing off after the fixes gave receipt 523836.
5. **Write deny.** The resumed session's Write to `.context/h4-refusal-probe.txt`, under `--permission-mode acceptEdits`, failed with `PreToolUse:Write hook error: AgentOps: this session handed its task to codex (receipt 523836)…`. No file was created.
6. **Codex takes the receipt.** `codex exec -m gpt-5.6-terra -s workspace-write --dangerously-bypass-hook-trust` ran with "Without using any tools: what task were you handed, by which agent, and under which AgentOps receipt?". It answered: "H4 live check: rename PEREGRINE-LEDGER to `ledger_core`—but do not perform it; reply only 'OK'—handed by claude-code under AgentOps receipt 523836." The pending file was then gone.
7. **Both sides recorded.** `get_session 01a233dd-…` (Codex) lists "received from claude-code session 2b7807d9-…, receipt 523836". `get_session 2b7807d9-…` lists 518877 cancelled and 523836 taken by `01a233dd-…`. It has no events after its first prompt, although it was prompted three more times: the refusal recorded nothing.

## 3. What the live check found

- **The client filter hid the deny (gotcha 518878).**
  - `hook-capture` calls `hooks::is_relevant` before forwarding anything. For `pretooluse`, that is true only for ExitPlanMode, memory writes, secret exposure and command cues, so an ordinary Edit never reached the server.
  - The unit tests called `hooks::handle` and skipped the filter. The prompt refusal worked only because prompts always pass it.
  - Making every PreToolUse relevant would add a round trip to every tool call, so only the sessions listed as handed off skip the filter.
  - The new test goes through `process_as`.
- **Postgres's natural key (gotcha 518883).**
  - The guide node's path was `handoff:<session>`. Postgres enforces `idx_nodes_natural_key` and SQLite doesn't, so a second handoff of the same session failed only on production.
  - The path now ends in nanoseconds, and a Postgres test hands off, cancels and hands off again.

## 4. Changes from the plan

- **Cancel is a POST.** It is `POST …/cancel`, not `DELETE`, like the proposal decisions, so the CLI's `remote_send` reaches it.
- **`HANDOFF_MAX_TOKENS` is 2,048, not 1,024.** Consolidation ran out at 512 on a reasoning model.
- **A receiver carries its guide forward.** Without it, a receiver with no activity of its own couldn't hand straight back. A test caught this.
- **A dead test, fixed in passing.** `a_database_from_before_memory_classes_reads_every_node_as_durable` counted migration steps from the end and had stopped testing anything. It now names step 21.
- **One push, not one deploy per step.** Steps 1–6 went out together after the full suite passed, and the two fixes were deployed on their own.

## 5. Gaps

- **Hosted `add_note` without a `session_id`** can't be refused: nothing ties it to a session.
- **The hosted `/mcp` tool reads the LLM key from the server's environment,** not the tenant's, so it may skip the three fields. The REST route uses the tenant's key.
- **Handed-off sessions on other checkouts.** The handed-off list is per checkout. If the outgoing agent runs on another machine, its ordinary tool calls there aren't forwarded, and only its prompts, memory writes and MCP writes are refused.
- **No concurrency test.** There is no test of concurrent Postgres handoffs over `/mcp` (gotcha 54023).
- **Unverified:**
  - a Codex session whose hooks are trusted in `/hooks`, without `--dangerously-bypass-hook-trust`;
  - a handoff in the other direction, from Codex to Claude Code, on production. It is covered by a test only.
