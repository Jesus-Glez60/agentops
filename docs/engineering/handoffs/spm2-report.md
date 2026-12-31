# SPM2 sequential executor: live two-phase run (phase 3.2) report

**2026-12-31.** SPM2 phase 3.2 (plan 1, phase id 6) is plan 1's live-check phase (decision 927784). The live task was plan 2, "SPM2 live task: left-as-is merge hint and a stale dead_code allow", approved as its own plan (milestone 4, rev 1, approved by jagschuy@gmail.com in session `f13d810b…`, decision note 958872). The overseer ran its two phases through `agentops route --plan 2` and `--merge`, and pushed each merge on the author's word. This report was written afterwards by the 3.2 worker, itself started by `agentops route --plan 1 --phase 6`.

Facts only, each tied to a commit, a stored record or a command's output. Anything not checked is marked **unverified**. Sources:
- `get_plan` for plans 1 and 2;
- `get_session` for the overseer session (`f13d810b-2274-4892-933f-df54a50a35c9`) and the three worker sessions;
- `fetch_content` for evidence notes 958888 and 965010;
- the autodeploy journal (`ssh thedamnserver 'journalctl -u agentops-autodeploy --since "2026-12-31 18:00" --no-pager | grep -E "new commit|deployed|Started|OVERALL|no change"'`, read at server time 21:24:29 UTC);
- a read-only query of `session_handoffs` on the hosted Postgres (below);
- `git log` in this checkout.

All times are UTC. Commit dates in git are -08:00 and are converted here.

## 1. What ran

| Phase | Branch | Base | Head (= merge_approved_sha) | Merge commit (= merged_sha) | Status |
| --- | --- | --- | --- | --- | --- |
| Plan 2, phase 8 (1.1): merge hint when a run leaves an in-review phase as is | `plan/2/p8` | `24682a2f165f2ddb623e83b14ee38f12dbf4ca81` | `677364d3be7dd3109ce99d4a1af0ab936c25eaae` | `97af01807c9b96ad81f717154e391ed5889d80ab` | done |
| Plan 2, phase 9 (1.2): remove the stale dead_code allow on `hand_off_phase_here` | `plan/2/p9` | `97af01807c9b96ad81f717154e391ed5889d80ab` | `e289b33851f638f4e04d1f4a61ee1b50dffa277e` | `30e63735b439c6ccb15947d80b01a3c36c868528` | done |

What each commit did, from the stored phase reports:
- `677364d`: `router/plan.rs`. In the left-as-is branch, when the found status is in_review and the branch head is known, the failure `why` now ends with `It waits for <merge_wait>.` (plan.rs:445). The test `a_phase_left_as_is_sends_its_status_and_the_merge_wait_when_in_review` is extended.
- `e289b33`: `handoff_cmd.rs`. One line deleted: `#[allow(dead_code)] // The plan executor (SPM2 2.3) calls it; until then only tests do.`
- `97af018` and `30e6373`: `--no-ff` merges whose messages, `Merge plan/2/p8: …` and `Merge plan/2/p9: …`, are the format `merge_phase` writes (`format!("Merge {branch}: {}", p.title)`, plan.rs:626).

## 2. Done-when → proof

| Done when | Proof | Result |
| --- | --- | --- |
| One real two-phase task runs live | **Branches:** `plan/2/p8` and `plan/2/p9`, both still present locally (`git branch --list 'plan/2/*'`). **Stored phase reports:** `get_plan` plan 2, phase 8 `result` ("## Phase report: SPM2 live task 1.1, merge hint when a run leaves an in-review phase as is", ending `DONE`) and phase 9 `result` ("## Phase report: SPM2 live task 1.2, remove the stale dead_code allow on hand_off_phase_here", ending `DONE`). Both are stored verbatim and both phases are `done`. **Merge commits:** `97af01807c9b96ad81f717154e391ed5889d80ab` and `30e63735b439c6ccb15947d80b01a3c36c868528`, both on `main` and `origin/main` (`git rev-parse origin/main` = `30e6373…`). Each worker started from a plan handoff minted by the executor: the `from_session` values `plan:2:p8:1798748017949170378` and `plan:2:p9:1798750931377946395` (agent `agentops-plan`) come only from `hand_off_phase`. | Met |
| The merges were approved through the gate | From `get_plan` plan 2: phase 8 `merge_approved_sha` `677364d3be7dd3109ce99d4a1af0ab936c25eaae`, `merge_approved_by` `jagschuy@gmail.com`; phase 9 `merge_approved_sha` `e289b33851f638f4e04d1f4a61ee1b50dffa277e`, `merge_approved_by` `jagschuy@gmail.com`. From `git log -1 --format='%H %P'`: `97af018`'s parents are `24682a2…` (phase 8's `base_sha`) and `677364d…` (its approved sha). `30e6373`'s parents are `97af018…` (phase 9's `base_sha`) and `e289b33…` (its approved sha). The overseer session records `Merge approved: plan 2 phase p8 at 677364d3be7d` at 20:25:48, before the merge commit's 20:26:08, and `Merge approved: plan 2 phase p9 at e289b33851f6` at 21:11:22, before 21:11:31. | Met |
| The handoff guide was contract-built | **Plan receipts**, from `session_handoffs` on the hosted Postgres (query below): **958874** (phase 8, `from_agent` agentops-plan, to session `0597b304…`, `llm_fields` **f**, trigger manual, 20:13:37); **965004** (phase 9, to session `55b77a3c…`, `llm_fields` **f**, 21:02:11); **971126** (this phase, to session `51c48faf…`, `llm_fields` **f**, 21:24:05). `llm_fields` false is by design: `hand_off_phase` calls `freeze(…, false, …)` (handoff.rs:238), because the contract is the summary (SPM2 2.1). **Contract sections**, from `get_session`: each worker's first `user_prompt` is the guide, with `# Plan handoff: …`, `## Goal`, `## Decided`, `## Items`, `## Done when` (the contract's table), `## Owned and forbidden paths`, `## Depends on and exposes`, `## Memories` (946476 and 195358 for phase 8, 195358 for phase 9), `## Earlier phases' reports` ("none" for phase 8, phase 1.1's report for phase 9) and `## When you finish`. **Session handoffs during the run:** none. Every handoff recorded since 20:00 is one of the three plan receipts above (second query below), so no quota or billing handoff happened. | Met |
| The run used the deployed server and a reinstalled CLI | **Server:** for each run, the journal's `deployed <sha>` line comes before the run's plan receipt. Phase 8: `deployed 24682a2f165f` at 19:49:33 (app container Started 19:49:21), receipt at 20:13:37. Phase 9: `deployed 97af01807c9b` at 21:01:41 (Started 21:01:29), receipt at 21:02:11. This phase: `deployed 30e63735b439` at 21:23:35 (Started 21:23:24; `docker inspect` StartedAt 21:23:23.96), receipt at 21:24:05. **CLI:** the overseer's `cargo install` output names the source tree. At 11:40 -08:00 (19:40) it replaced the `cli-dff0bf9` build with `cli-24682a2`. At 13:15 -08:00 (21:15) it replaced that with `cli-30e6373`. No other reinstall appears in the transcript. So phase 8 ran with CLI 24682a2 = main 24682a2, and this phase ran with CLI 30e6373 = main 30e6373. **Phase 9 ran with CLI 24682a2 while main and the server were at 97af018.** | **Partly met.** Met for phase 8 and for this phase. Not met for phase 9's run: its CLI predates phase 8's merge (findings F74) |
| Server evidence was captured before the next deploy | **Note 958888** (before pushing 97af018): server `date -u` **2026-12-31T20:42:42Z**. The journal's `new commit 97af01807c9b (deployed: 24682a2f165f) -- testing` is at **20:53:07**, so the note is earlier. **Note 965010** (before pushing 30e6373): server `date -u` **2026-12-31T21:13:25Z**. The journal's `new commit 30e63735b439 (deployed: 97af01807c9b) -- testing` is at **21:14:41**, so the note is earlier. Each note quotes both PM2 error logs (0 bytes) and the out logs, with the exact `docker exec` and `journalctl` commands, and names the sha about to be pushed. | Met |

**Queries** (read-only, `ssh thedamnserver`, server time 21:25:43):

```
sudo docker exec agentops-app-postgres-1 sh -c "psql -U \$POSTGRES_USER -d \$POSTGRES_DB -At -c \"SELECT receipt_id, from_session, from_agent, to_agent, to_session, llm_fields, \\\"trigger\\\", created_at FROM session_handoffs WHERE receipt_id IN (958874, 965004, 971126) ORDER BY receipt_id\""
958874|plan:2:p8:1798748017949170378|agentops-plan|claude-code|0597b304-4894-45bf-81c2-aeb18da1a69a|f|manual|2026-12-31 20:13:37.954508+00
965004|plan:2:p9:1798750931377946395|agentops-plan|claude-code|55b77a3c-6f02-412c-802a-8c365b1a0a21|f|manual|2026-12-31 21:02:11.385837+00
971126|plan:1:p6:1798752245146556428|agentops-plan|claude-code|51c48faf-9c90-4812-8512-5ddeeaadda91|f|manual|2026-12-31 21:24:05.159167+00
```

The same table with `WHERE created_at >= '2026-12-31 20:00:00+00'` (every repo) returned only those three rows.

## 3. Timeline (UTC)

| Time | Event | Source |
| --- | --- | --- |
| 19:40 | CLI reinstalled from 24682a2 | overseer transcript (`cargo install` output) |
| 19:49:33 | `deployed 24682a2f165f` | journal |
| 20:13:28 | Plan 2 approved | overseer `get_session` |
| 20:13:37 | Receipt 958874, phase 8 worker `0597b304…` starts | `session_handoffs`, worker `get_session` |
| 20:18:12 | Phase 8 worker runs `agentops-test-remote`, then commits 677364d | worker `get_session` |
| 20:25:48 | Merge approval stored, phase 8 at 677364d | overseer `get_session` |
| 20:26:08 | Merge commit 97af018 | git |
| 20:42:34 | Author: "push" | overseer `get_session` |
| 20:42:42 | Evidence note 958888 server time | note body |
| 20:51:39 | `git push origin main` (24682a2..97af018) | overseer `get_session` |
| 20:53:07 → 21:01:41 | `new commit 97af01807c9b` → OVERALL PASS 20:57:47 → `deployed 97af01807c9b` | journal |
| 21:02:11 | Receipt 965004, phase 9 worker `55b77a3c…` starts | `session_handoffs` |
| 21:06:58 | Phase 9 worker runs `agentops-test-remote`, then commits e289b33 | worker `get_session` |
| 21:11:22 | Merge approval stored, phase 9 at e289b33 | overseer `get_session` |
| 21:11:31 | Merge commit 30e6373 | git |
| 21:13:15 | Author: "push and allowlist" | overseer `get_session` |
| 21:13:25 | Evidence note 965010 server time | note body |
| 21:14:41 → 21:23:35 | `new commit 30e63735b439` → OVERALL PASS 21:19:36 → `deployed 30e63735b439` | journal |
| 21:14:47 | Author: "reinstall and start 3.2" | overseer `get_session` |
| 21:15 | CLI reinstalled from 30e6373 | overseer transcript |
| 21:24:05 | Receipt 971126, this phase's worker `51c48faf…` starts | `session_handoffs` |

## 4. What the live run proved about plan 1's merged code

- **2.1, the synthesized plan handoff:** three live plan receipts were frozen with `llm_fields` false and bound to the worker sessions (`to_session` set). Each guide carried the contract's sections in order, and phase 9's guide carried phase 8's stored report.
- **2.2, the stored merge approval:** both phases reached `done` with `merge_approved_sha` equal to the merge's second parent and `merged_sha` recorded.
- **2.3, `route --plan` and `--merge`:** each phase ran on its own `plan/2/p<id>` branch cut from the then-current main. Each stopped at in_review with the worker's final message stored verbatim. Each merged `--no-ff` with `merge_phase`'s message format. HEAD is back on main.
- **3.1/3.1b, the plan pane:** **unverified live**. The TUI only runs when all three streams are terminals, and nothing recorded shows whether the overseer's runs had one.
- **No send-back:** no merged phase's code failed in the run, so no revert or redo phase was added (decision 927784).

## 5. Tests and gates

- **Phase 8 worker:** `OVERALL PASS in 3m` (run-20261231-201424), quoted in its stored report.
- **Phase 9 worker:** `OVERALL PASS in 3m`, quoted in its stored report. `cargo build -p agentops-cli` printed only `Finished …` (no warning).
- **Autodeploy gate:** `OVERALL PASS in 4m` at 20:57:47 for 97af018 and at 21:19:36 for 30e6373.
- **This phase** changes only docs and runs no suite.

## 6. Deviations

- **Phase 8's written proof wasn't met as written, and the merge was approved anyway.** The contract asked that "the stored result … contain merge_wait's text". The worker put the hint only in the returned `why`, and its test asserts the stored result does **not** contain it. Its reason: a left-as-is phase's result belongs to whoever moved it, and storing the hint would overwrite that. The stored report says so under its deviations, and the author approved the merge with that report presented.
- **Phase 9 ran on a stale CLI** (§2, findings F74). No harm, because phase 9 doesn't touch the router. But "reinstall the CLI from the pushed sha" was applied before the first run and before 3.2, not between the two plan 2 phases.
- **Phase 9's worker piped the suite** (`agentops-test-remote 2>&1 | tail -40`, `get_session` at 21:06:58) instead of writing it to a file as plan 2's decided item says. It committed in a separate call after reading `OVERALL PASS`, so a red suite couldn't have been committed through a grep chain (gotcha 195358). The deviation is recorded in its own report.

## 7. Not checked (unverified)

- **The exact `route` command lines the overseer ran.** I couldn't read them: the gate refused reading them from the transcript. That the executor ran each phase is inferred from the `agentops-plan` receipts, the `plan:2:p<id>:` session ids, the `plan/2/p<id>` branches and the merge message format.
- **The fresh-session review of each phase.** No review session id is recorded anywhere I could read.
- **The plan pane in a real terminal** during these runs (§4).
- **That `agentops-test-remote` ran each worker's uncommitted tree.** Both worker reports mark this [Likely].
- **The laptop binary's own version.** `agentops --version` and `ls ~/.cargo/bin/agentops` were refused in this session. The install shas come from the overseer's `cargo install` output only.

## 8. Changed files (this phase)

- `docs/engineering/handoffs/spm2-report.md` (new)
- `docs/engineering/07-mcp-and-rest-contracts.md`: under `route --plan`, the left-as-is failure text with the merge hint, the worker permission requirement (gotchas 946425, 946630) and the installed-CLI note.
- `docs/engineering/findings.md`: F74.
