# H5b1 router correctness: report

**2026-12-03.** H5b is the second half of H5, the router, in the Hermes plan (the doc "AgentOps × Hermes: patterns to adopt and improve", Milestones tab). It was split into two parts:
- **H5b1, this report:** correctness.
- **H5b2:** the full-screen terminal UI, and consolidation on whichever agent has quota.

Facts only, each tied to a file, a commit or a command's output. Anything not checked is marked **unverified**.

## 1. What shipped

| Commit | What |
| --- | --- |
| `c37b488` | **Codex usage from the rollout.** `router/rollout.rs` reads `$CODEX_HOME/sessions/…/rollout-…-<thread>.jsonl` after each Codex turn. A turn is rejected when a full `codex`-bucket window's reset is still ahead and the turn said nothing. **`--max-wait` (12h) and exit 5.** The hooks-didn't-run notice. `AGENTOPS_ROUTE_RAW`. |
| `8eb300b` | **`session_model`:** a `sessionstart` payload's `model`, recorded again only on change. `recall_stats` falls back to it when the session has no usage rows. |
| `a1fa338` | **Lost-reply recovery runs only on a remote transport failure** (fixes H5a's adoption of a refused handoff; gotcha 589360). `agentops handoff` gains it. **`--cancel --session <id>`** cancels through the server. **An atomic pending receipt.** |

**The Codex hit signature** (note 589361):
- **The evidence:** a replay of the 24 local rollouts found 11 hit turns across about 8 episodes. Before each, the last `codex` reading was at 100% with a future reset, and the turn ended empty.
- **Fixtures, all trimmed from those rollouts:**
  - three hits (2026-07-02, 07-03 and 07-08; the last is a weekly window);
  - a turn that finished at exactly 100%;
  - a `premium`-only segment;
  - today's rollout at 25%.
- **Not hits** (tested): a turn that finishes at 100%, a full window whose reset passed, and a null `premium` reading.

**Why `--max-wait`:** this account's Codex plan is free, with one 43200-minute window. With Claude Code benched without a reset, H5a's router would have slept until Codex's reset, about 28 days away (the council's Completeness-checker).

**Codex's model, and its limit:** the model comes from the hook, so router-run `codex exec` records it only once Codex's project hooks are trusted (gotcha 552170). Until then, the router says so on each Codex session's first turn.

**Dropped from the plan (council):**
- A "usage limit" text rule: it matched none of the recorded texts and would have reversed H5a's rule that a bare 429 is an outage.
- The `rate_limit_reached_type` branch: the field was null in all 1681 readings.

## 2. Done-when → proof

| Item | Proof | Result |
| --- | --- | --- |
| A Codex hit hands back with `quota` | `rollout::tests::the_recorded_hits_read_as_rejected_until_the_full_window_resets` (each fixture classifies as Quota); the router harness hands off on a Codex limit | Met |
| No false hit | `a_turn_that_finishes_at_100_a_stale_full_window_and_a_premium_null_are_no_hits` | Met |
| No sleep past `--max-wait` | `a_reset_past_max_wait_stops_without_sleeping` | Met |
| A Codex turn reads its rollout; the hooks notice | `a_codex_turn_reads_its_rollout_and_notices_hooks_that_didnt_run` | Met |
| Codex memories carry a model | `a_session_start_records_its_model_once_and_again_only_when_it_changes`, `a_codex_memory_takes_its_model_from_the_session_start_when_usage_has_none` | Met (unit). Live: needs trusted hooks |
| A refused handoff is never adopted | `a_refused_handoff_is_never_adopted_even_with_an_open_one_there` (router), `a_second_handoff_of_an_open_session_is_refused_never_adopted` (CLI) | Met |
| A lost reply is kept and cancellable; `--cancel --session` remote | `a_lost_remote_reply_is_kept_and_then_cancelled_through_the_server` (scripted server) | Met |
| `--cancel --session` locally; bound refused; bare never guesses | `cancel_with_a_session_and_no_receipt_here_cancels_through_the_store_and_refuses_a_bound_one` | Met |
| Atomic pending receipt | `the_pending_receipt_is_written_whole_with_no_temp_file_left` | Met |
| Row 9 live (Claude → Codex) | step 5 of the plan | Open |
| Codex → Claude live | none: no safe way to hit a free 30-day window | **Untested**, proven on fixtures only |

## 3. Gates
- Full Rust suite: 1483/0 at the docs commit (before the push).
- **Deploy:** `683eda7` deployed at 17:23 UTC.
- **Prompt eval at `683eda7`:** 14/20, MRR 0.420, p50 145 ms, p95 182 ms over 200 runs (`.context/h5b/recall-eval-repeat10.txt`). H5a's p95 of 318 ms, left unverified, didn't recur. [Likely] It was post-deploy warm-up, but there is one run on each side.
- **Work eval:** 4/20 ×3, the re-baselined gate.

## 4. Live checks
- **One Codex route turn** (`.context/h5b/codex-check.err`): `turn 1: codex session 01a23cef… (allowed 28%)`, then DONE, exit 0. The rollout reader works live (yesterday's rollout read 25%).
- **The hooks notice fired, correctly.** `get_session` on `01a23cef…` returns "No activity recorded", so Codex's AgentOps hooks didn't run. This checkout's project is trusted in `~/.codex/config.toml`, but hook trust is a separate approval, given in Codex's interactive `/hooks`.
  - **Still to do:** trust the hooks there, then rerun the turn and check that `session_model` appears.
  - **Until then:** router-run Codex sessions record nothing.
- **Row 9 has not run.** At 17:24 UTC Claude Code's 5-hour window was at 30% (reset 20:50 UTC) and its weekly window at 75%. The run's trigger is 85% on either window.
  - **Task, agreed with the author:** the shared Postgres test helper for the ten `AGENTOPS_TEST_DATABASE_URL` skip sites (gotcha 54237).
  - **Bounds:** branch `h5b1-live`, `--max-turns 8`, abort if Codex passes 35%.

## 5. Deferred
On 2026-12-03 the author moved the multi-agent work to a separate project, "Multi-agent router" (decision 594611; Milestones doc under H5), and the Hermes milestones continue with Claude Code only. Moved:
- **Row 9 live:** the task and bounds are agreed, as in §4.
- **Codex → Claude Code live.**
- **Codex hook trust** and the live `session_model` check.
- **H5b2.**

The reason: a free Codex plan at 31% of its 30-day window, with each turn costing about 3 points (gotcha 594523).
