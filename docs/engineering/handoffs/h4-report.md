# H4 handoff: checkpoint and receipt

**2026-12-01.** This report covers milestone H4 of the Hermes plan (the doc "AgentOps × Hermes: patterns to adopt and improve", Milestones tab) and the H3 wrap's must-fix list that came before it. Facts only, each tied to a commit or a command's output; anything not verified is marked **unverified**.

**Result:** H4 shipped in six steps and two fixes, live at `4ac579c`. The wrap review's must-fix list followed the same day, live at `400011a` (§6), and its round 2 on 2026-12-02, live at `ce6ca51` (§7).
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
| Shared gates hold | Rust 1425/0, web 202, marketing 7 at `59d030b`; the fixes' crates pass again at `4ac579c`. Prompt eval 14/20, MRR 0.431, ranks identical in 5 processes. Work eval 5/20 ×3. p95 167 ms over 200 remote calls. Rerun after the follow-ups in §6 | Met (work eval re-baselined, note 528790) |

## 1. What shipped

| Step | Commit | What |
| --- | --- | --- |
| H3 | `3e5e590`, `8cb5cf9`, `195b28a` | The H3 wrap's must-fix list. **Slug:** the title is trimmed before its slug is hashed. **Docs and help text:** stale docs fixed, help text joined. **Work eval gate:** re-baselined to 5/20. The H2-build rerun was skipped with the author's agreement: it would have pointed an old binary at production Postgres, and work recall writes rows there. The scoring code is unchanged since `01e741e` |
| 1 | `8d12d4a` | `agentops_security::api_key::sha256_hex`, shared by the API key hash, the masked slug and the receipt. `sources_digest` keeps its streaming hasher, and a test pins its framing |
| 2 | `87d1919` | **`session_handoffs`:** SQLite step 30; Postgres `schema.sql`, `wipe_repo` and `migrate-graph` with ids remapped. **Store methods:** `record_handoff`, `handoffs`, `open_handoff_from`, `bind_handoff` (at most once) and `cancel_handoff` (unbound only); an unbound handoff expires after 24 hours. **Tests:** one pins that a `ToolOutput` node is never recalled. **Decision 513908:** sessions aren't nodes, so a table replaces the doc's edge |
| 3 | `7983e37` | **`handoff::hand_off`** freezes the session guide, redacted, as a `ToolOutput` node; the receipt is the node id plus its SHA-256. **LLM fields:** one budgeted LLM call adds rejected approaches, constraints and blockers. Without a key, or when the call fails, the guide says why and `llm_fields` is false. **Agents:** claude-code or codex only |
| 4 | `600552a` | **Tool and routes:** the MCP tool `hand_off_session`, `POST /repos/{id}/sessions/handoff` and `…/{receipt_id}/cancel`, and `handoff` in the capability list. **CLI:** `agentops handoff --to/--session/--reason/--cancel`. The hooks record the last session in `.context/agentops-session.json`, and the receipt waits in `.context/agentops-handoff.json`. **Errors:** `remote_send` now reports the server's error text |
| 5 | `712f83b` | **Receipt at session start:** hook-capture presents a receipt only to the agent it names, under a day old, and deletes the file once it is taken. `handoff::receive` checks the receipt and puts the frozen guide first. **Envelope and protocol:** the envelope carries `handoff_bound`, and `CLI_PROTOCOL` is 4 |
| 6 | `59d030b` | **One writer per task:** every tool call of a handed-off session is denied (since §6, except exactly the Bash command `agentops handoff --cancel`), its prompt is told why, and its other events stay silent; nothing is recorded. Its MCP write tools are refused, except `end_session`, `report_usage` and `hand_off_session`. **Hand-back:** a receiver carries the guide it took into its own handoff. **`get_session`:** lists handoffs |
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

- **The hold is a coordination lock, not a security boundary.** The hook asks the server, and on a network error, a timeout (3 s) or an error reply it lets the call through. The held agent can also run the cancel itself before a bind. H5 (the router milestone) enforces one writer by stopping the outgoing process.
- **Write tools the MCP gate can't tie to a session** escape it: five with no `session_id` in their schema, six where it's optional and not passed, and the hosted-only and docbrain tools (doc 07, "Handoff"; a test pins the first two lists). In the handing checkout the hook denies them anyway.
- **A lost server reply.** If the server records a handoff but its reply never arrives (a CLI transport error, or a `hand_off_session` that fails or times out), no local code has the receipt id, so nothing undoes it. The session isn't listed, so local tools run; only its AgentOps writes are refused until the receipt lapses after 24 h. H5's router closes this.
- **The hosted `/mcp` tool reads the LLM key from the server's environment,** not the tenant's, so it may skip the three fields. The REST route uses the tenant's key.
- **Handed-off sessions on other checkouts.** The handed-off list is per checkout. If the outgoing agent runs in a worktree, a second clone or on another machine, its ordinary tool calls there aren't forwarded, and only its prompts, memory writes and MCP writes are refused. H5a's "one checkout per task" rule is the plan for this.
- **Concurrency is covered at the store, not over `/mcp`.** Round 2 added the one-open-handoff guard and a Postgres race test (see §7). Concurrent handoffs through hosted `/mcp` itself are untested (gotcha 54023).
- **Unverified:**
  - a Codex session whose hooks are trusted in `/hooks`, without `--dangerously-bypass-hook-trust`;
  - a handoff in the other direction, from Codex to Claude Code, on production. It is covered by a test only.

## 6. Follow-ups from the wrap review

The wrap review (council and chair, `48353a0..c479a8a`) was clear with changes. The author added one item, so the must-fix list had 12. All 12 shipped in `ab0cade` … `400011a`, plus a CLI message fix after it.

| Item | Commit | What changed |
| --- | --- | --- |
| Bash exemption | `ab0cade` | **Before:** a substring match on any tool's command, so `grep "agentops handoff" x && sed -i …` ran. **Now:** only tool Bash with the command trimmed equal to `agentops handoff --cancel` (`hooks::CANCEL_COMMAND`) is allowed. **Review:** a prefix plus a denylist still let zsh's `=(…)` through. **Tests:** chaining, `=(…)`, a comment, an env prefix, a full path, `--to` and a non-Bash tool are all denied |
| The two handoff test sites can't skip on Postgres | `77fdb27` | The handoff Postgres test and agentops-graph-pg's `test_store` panic when `AGENTOPS_TEST_DATABASE_URL` is set and the database is unreachable (gotcha 54237). `/usr/local/bin/agentops-ci` sets it to a throwaway container. Older Postgres tests elsewhere still skip silently; they are listed for H5a |
| Postgres expiry; `expired`; `get_session` | `77fdb27` | **One rule:** each store has one `handoff_live()` predicate, shared by refusing, binding, cancelling and the new `expired` column, so cancel no longer cancels an expired receipt. **Display:** `get_session` says `expired`. **Test:** the Postgres round trip backdates a row |
| Cancel; `--from` | `adff78b` | **Cancel:** `handoff::cancel` returns the receipt's state after the attempt (cancelled, expired, bound, unknown) plus `still_refused`, and the route answers 200 with it. The CLI prints a line per state. **`--from`:** `--session` for a session the hooks didn't record last now needs `--from`, instead of guessing `claude-code` |
| MCP-tool path; consolidation after a handoff | `84e118c` | **A real bug (gotcha 528868):** the pin test found that Claude Code's bare list of MCP content blocks was stringified, so a self-handoff through `hand_off_session` was never listed. `render_tool_response` now renders the list. **The author's item:** a handed-off session's end still writes its needs-review proposal (`run_for_session`, ungated) |
| Wording; misplaced test; reuse | `400011a` | **Wording:** "every tool call is denied", the exact exception, the first session of the named agent takes the receipt, the deny holds in this checkout only, and an untaken handoff lapses after 24 h. Changed in the refusal, the notice, the tool, the help and doc 07. **Housekeeping:** the `tools.rs` test is moved back into place, and `unix_secs` and `hooks::now_nanos` are reused |
| No-receipt message | `84955a6` | `--cancel` with no local receipt now says a receiving session may already have taken it (round 2 dropped its pointer to `get_session`, which a refused agent can't call) |

**Live, at `400011a`** (outputs in `.context/h4-followups/`, gitignored):
- **Bypass denied.** In the bound session `2b7807d9-…`, Bash `grep "agentops handoff" README.md && touch .context/h4-bypass-probe` was denied with the new text, and no file was created (`live-bypass-probe.txt`).
- **Cancel.** A fresh session, `c3d41f8d-…`, handed off (receipt 533833) and printed the new notice. `--cancel` printed "Cancelled receipt 533833; session … can write again." (`live-cancel-probe.txt`).
- **Taken receipt.**
  - The same session handed off again (533834), and `codex exec` answered "Rename the OSPREY-QUEUE module; AgentOps receipt 533834."
  - `--cancel` then found no local receipt, because the hook removes it once it is taken. So the CLI's "bound" line shows only when a receipt is taken while its pending file stays (no hook ran in this checkout); round 2 added a CLI test for that, and the route test covers the state.
  - The message was clarified in the last row of the table (`live-bound-probe.txt`).

**Gates:**
- The full suite at `400011a`: Rust 1431/0, web 202, marketing 7 (`test-remote-400011a.log`).
- Prompt eval: 14/20, ranks identical in 5 processes, p95 175 ms over 200 calls (`recall-eval-repeat10.txt`, `recall-eval-process-{1..4}.txt`). MRR moved from 0.431 to 0.427 and the rank fingerprint changed with no hit lost. **Unverified:** that the cause is the eight notes this session added on hooks and handoffs.
- Work eval: 5/20 ×3 (`work-recall-eval-{1..3}.txt`).

## 7. Round 2

The wrap of §6 (council and chair, `ab0cade..84955a6`) was clear with changes: 7 must-fix items, and H5a waits on them. The author rewrote the race item before planning: a plain partial unique index would refuse a session's next handoff after its receipt expired unused.

| Item | Commit | What changed |
| --- | --- | --- |
| One open handoff per session | `8284fdc` | **Guard:** `record_handoff` checks and inserts in one step and returns false when the session has an open handoff. SQLite uses one `INSERT … WHERE NOT EXISTS`; Postgres a READ COMMITTED transaction holding `pg_advisory_xact_lock` on (repo, session). `hand_off` drops a losing handoff's guide node. **Tests:** both stores, including a new handoff after expiry; a Postgres race of two threads at a barrier, 20 rounds, exactly one winner each. **Mutation check:** with the lock removed, both won in 10 of 20 rounds (`.context/h4-round2/mutation-no-lock.log`). **Found in review:** migrate-graph lost a copied handoff's created_at, so an expired one came back live, and re-binding an old bound one failed silently. It now copies the whole row |
| Wording by layer | `7e2f068` | `refusal` takes a `Layer`. **Hook**, in the handing checkout: every tool call of the session is denied, MCP tools included, except the Bash cancel. **MCP**, anywhere else: write tools called with the session's id are denied. A test pins that write tools taking no `session_id` run there. The cancel reply no longer says "can write again" when another receipt still holds the session |
| Fail-open documented | `7e2f068` | The CLI notice, help, doc 07 and §5: the deny needs the server, and a network error, a 3 s timeout or an error reply lets calls through. A coordination lock, not a security boundary; H5's router stops the outgoing process |
| Probe: Codex's shell payload | — | From H3's capture (Codex CLI 0.167.1): `tool_name: "Bash"`, `tool_input.command` a string, so the exact-match exemption already fits. This round's Codex probe logged nothing: its hook wrote outside the sandbox. No code (note 538902) |
| Probe: subagent session ids | — | A subagent's tool calls carry the parent's `session_id`, plus `agent_id` and `agent_type`, so they are denied too. No code (note 538902) |
| MCP self-handoff end to end | `c13f0d0` | **A real bug, found in planning (gotcha 538901):** the `hand_off_session` path listed the session but left no pending receipt, so it couldn't cancel and no receiver here could take it. Its PostToolUse now leaves the same receipt the CLI does. The checkout holds one: a handoff from another session is refused while one waits, before the server records anything. `CLI_PROTOCOL` is 5. Live: below |
| Report | this section | "(this commit)" named, the Postgres row retitled, the "bound line" claim corrected, §5 updated |
| Fixes in passing | `afd0b1e` | The no-receipt message, an unreadable handed-off list forwarding every call, "200 for any receipt" instead of "always 200", and tests: the CLI cancel of a taken receipt, the exemption through the client filter, a Bash call with no command, a `CancelReply` round trip |

Deferred to H5a: a single-receipt lookup, a pending file keyed by receipt, SQLite `busy_timeout`, the `--from` contradiction check, the older Postgres skip sites, and a fail-closed deny.

**Deploy:** the first build of `afd0b1e` hung for 28 minutes in `ort-sys`'s build script (an ONNX Runtime download with no timeout) after its gate passed, so nothing deployed. It was cancelled from the `docker-buildx` client and redeployed with the report commit; live at `ce6ca51` (gotcha 543899).

**Live, at `ce6ca51`** (outputs in `.context/h4-round2/`, gitignored):
- **Run A, MCP self-handoff.** A fresh `claude -p` session called `hand_off_session` (receipt 548870). The pending receipt and the list entry were both left in the checkout. On resume, a Write was denied with the new Hook text, and no file was written. The exact `agentops handoff --cancel` ran and printed "Cancelled receipt 548870; session … can work again." The next Write succeeded, and the pending receipt and list entry were gone (`runA-*.txt`).
- **Run B, a receiver takes an MCP receipt.** A second self-handoff left receipt 548871. A `codex exec` without `--dangerously-bypass-hook-trust` didn't run the checkout's hooks (they aren't trusted in `/hooks`), so it saw no receipt. Run with the flag by the user (round 1's invocation; this session's permission classifier blocked it, and `runB-4-codex-user-run.txt` is the user's summary, not a transcript), Codex session `01a237ef-…` answered with the HERON-QUEUE task, claude-code and receipt 548871. The pending file was then gone, and its `get_session` shows "received a handoff from claude-code session 6f78e9ee-… (receipt 548871)" (`runB-*.txt`).
- **Race.** Two concurrent POSTs to the handoff route for one fresh session: one returned 200 with receipt 548872, the other 500 with "already handed off to codex (receipt 548872)". `get_session` lists one handoff. The receipt was then cancelled (`race.txt`). **Unverified:** that the losing request's guide node was deleted.

**Gates:**
- The full suite at `afd0b1e`: Rust 1433/0, web 202, marketing 7 (`test-full-pre-push.log`).
- Prompt eval at `ce6ca51`: 14/20, MRR 0.427, p95 187 ms over 200 runs (`recall-eval-repeat10.txt`).
- Work eval at `ce6ca51`: 4/20 ×3 (`work-recall-eval-{1..3}.txt`). **Re-baselined from 5/20 to 4/20**, under the rule of gotcha 513820: no scoring code changed (`git diff 84955a6..HEAD` is empty for `agentops-retrieval`, `work_recall.rs` and `similarity.rs`).
  - Only e08 moved (cue `Exit code 1 / ci test: build fail / ci test: health fail`, target 104450), from rank 1 to rank 2.
  - Production's `/work-recall` shows four memories tied at 1.0, each matching "test", "build" and "health" (`e08-candidates.txt`). The tie goes to recall's fused score, where decision 53968 also gets `SimilarTo` hop credit from two neighbours in the pool.
  - **Likely, not proven:** gotchas written this session that say "build", chiefly 543899, push the target down its kind's "build" list.
  - **Seen directly:** a gotcha written during this analysis that matched all three keywords took rank 1 within seconds. It was set to `progress` and the order returned (note 548877).
  - The defect is that hop credit lets an unrelated decision win an error cue's tie. It's listed as later recall-ranking work.


## 8. Round 3

The wrap of §7 (council and chair, `8284fdc..d7e5a8e`) was clear with changes. Both paths recorded a handoff on the server before writing the local receipt, and nothing undid it when that write failed (gotcha 553884).

| Item | Commit | What changed |
| --- | --- | --- |
| Keep or undo | `a4626a7` | `keep_handoff` writes the pending receipt, then lists the session. On either failure it removes what it wrote, cancels the receipt, and words the error from what the cancel found: cancelled, taken (the handoff stands), already gone, or the cancel failed too. The CLI and the `hand_off_session` PostToolUse both use it. A reply the hook can't read keeps nothing and warns. **Tests:** an unwritable receipt, an unreadable list and a second session's MCP handoff, each checked against the store; an unreadable reply, checked against the local files |
| Refusal wording | `a4626a7` | The hook clause says the deny holds in the checkout that handed off, and a bound handoff no longer offers the cancel. The cancel instruction adds "only if the user asks you to take the task back". The MCP clause drops `hand_off_session` from what still runs. The Bound line reuses the refusal's own "to return the task" sentence |
| Fixes in passing | `a4626a7` | `PendingReceipt::is_live`. An unreadable handed-off list counts every session as listed and isn't rewritten. A cancel prints first and drops the receipt last. `hand_off` keeps the guide when `record_handoff` errors (code-read only: an erroring store needs a test seam). The fail-open line takes its seconds from `REMOTE_HOOK_TIMEOUT` |
| Concurrency | `a4626a7` | A Postgres race of `hand_off` itself, 20 rounds: one winner each round, one guide per receipt, and the loser got past the early check in **20 of 20** rounds, so the cleanup ran every time (`.context/h4-round3/overlap-measure.log`) |
| Write tools the gate can't see | `a4626a7` | A test pins the two `tool_specs` lists that doc 07 quotes (it found `explain_symbol`, which the hand count missed) |
| Report | this section | §7's probe and run B rows say where their evidence comes from. The lost-reply gap stays open: if the server records a handoff but its reply is lost, nothing here has the receipt id to undo it. Local tools run, and the session's AgentOps writes are refused until the receipt lapses (§5) |

**Deploy:** the gate at `f2fff82` failed one unrelated test, `verify_triggers_indexing_and_the_job_reaches_succeeded_over_http` (known flaky, gotcha 62447; round 3 changed nothing in `agentops-heavy-api`). An empty commit, `ff22daa`, passed and is live.

**Live, at `ff22daa`** (outputs in `.context/h4-round3/`):
- **M2, an MCP self-handoff this checkout can't keep.** `.context/agentops-handoff.json` was made a directory, and a fresh `claude -p` session called `hand_off_session` (receipt 563916). The hook cancelled it: `get_session` shows "handed off to codex (cancelled)", and the session wasn't listed. On resume, an `add_note` dry run carrying the session's id, the one call an open handoff refuses, went through (`m2-*.txt`). The hook's `systemMessage` reaches the user, not the model, so this headless run checked the store, not the message (the message is pinned by unit tests).
- **M1, the CLI on the remote route.** With the same directory, `agentops handoff --to codex` printed "AgentOps couldn't keep receipt 563917 in this checkout (Is a directory (os error 21)), so the handoff was cancelled. Session … can work again; hand off again once that's fixed." `get_session` shows it cancelled, and the session wasn't listed (`m1-cli.txt`).
- **M3, the new refusal text.** A self-handoff (563918), then a Write on resume, was denied with "…Every tool call of this session is denied in the checkout that handed it off, AgentOps MCP tools included, except the Bash command `agentops handoff --cancel`… do that only if the user asks you to take the task back. Untaken, it lapses after 24 hours." The cancel then printed "Cancelled receipt 563918; session … can work again." (`m3-*.txt`).

**Gates:**
- The full suite at `f2fff82`: Rust 1438/0, web 202, marketing 7 (`test-full.log`).
- Prompt eval at `ff22daa`: 14/20, MRR 0.427, p95 184 ms over 200 runs.
- Work eval: 4/20, the re-baselined gate (note 548878).

**Round 4** (the wrap of round 3, clear with changes):
- A failed undo now keeps the receipt this call wrote, so `agentops handoff --cancel` can retry (gotcha 568942).
- The race test asserts that at least one round overlapped, because the runner can't show a passing test's output (gotcha 568901).
- The keep message for a taken receipt reuses the cancel reply's Bound line, instead of the hook text that called the session denied here.
- The Bound line and the bound refusal are pinned.
