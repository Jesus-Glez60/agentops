# SPM1 plans stored in AgentOps: report

**2026-12-21.** SPM1 is Phase 1 of the "Super plan mode spec" (claude.ai artifact `GcWGEnR8VyJ4GBAtysNFui`). It makes a plan a stored object: milestones, phases, and contracts in milestone-spec shape. An overseer session writes the plan, deliberates on it with the council, and gets it approved by the author through the approval gate. No worker runs in this phase. The design is [ADR 0060](../adr/0060-plans-in-the-store.md).

Facts only, each tied to a commit, a test or a command's output. Anything not checked is marked **unverified**.

## 1. What shipped

All of it is on `main`, fast-forwarded from `spm1`, and deployed as `0e0557b` (testing at 18:04, deployed at 18:13 UTC on 2026-12-17).

| Commit | What |
| --- | --- |
| `69192c9` | **Storage on both stores.** Four soft-keyed tables (`plans`, `plan_milestones`, `plan_phases`, `plan_links`), with times in unix seconds. A milestone is approved while `approved_rev` equals `rev`; every edit raises `rev` in the same transaction. Approval is all or none (conditional writes, plus `FOR UPDATE` on Postgres). Starting a phase checks approval and moves it in one transaction. `migrate-graph` copies plans under new ids. |
| `e034344` | **Contracts and tools.** `agentops-mcp/src/plans.rs` validates contracts and owns the closed phase-status table and `render`. MCP tools: `list_plans` and `get_plan` (read), and `create_plan`, `update_plan`, `set_phase`, `set_phase_status` (Full). There is no approve tool. |
| `0559873` | **REST routes.** Seven plan routes. The new capabilities `plans.edit` and `plans.approve` go to admins and members, never viewers. `approved_by` comes from the caller's account. |
| `6af8098` | **Approval through the gate hook.** `capture_approval` reads the marker at the end of the rendered plan and approves those milestones, locally or through `/approve`. |
| `0b8f578` | **The `overseer` skill**, shipped through the Ruler pack. Its name is reserved for snippets (gotcha 903498). |
| `3a11aef` | **ADR 0060**, plus a cross-reference in ADR 0059. |
| `178f9a1` | **Review fix (R1, R2).** The overseer enters plan mode and invokes `plan`, `library-docs` and `audit-plan` with the Skill tool. It edits only with `update_plan`/`set_phase`, re-renders after its last edit, and pastes the render as one block. |
| `fb5b5a9` | **Review fixes (R3–R7, R9).** Approval needs the accepted text to contain the current rendering of exactly the named milestones; `render` carries no state; owned paths are trimmed first. The hook's messages say only what it knows (refused, unknown, link failed, malformed marker, early returns); `remote_request` returns a typed `RemoteStatus`. `GET /plans/{id}?render=true`. `CLI_PROTOCOL` 9. |
| `0e0557b` | **Review fixes (R8, R10).** Non-object request bodies get 400; plan indexes are created in `DO` blocks; doc 09's permissions table gains the two capabilities. |

## 2. Done-when → proof

| # | Done when | Proof | Result |
| --- | --- | --- | --- |
| P1 | A plan with milestones, phases and contracts round-trips on both stores | `plans_round_trip_on_sqlite`, `plans_round_trip_on_postgres`, `an_imported_plan_keeps_every_column_under_new_ids`, and the plan case in `migrate_graph_copies_class_scope_claims_proposals_and_verdicts_and_skips_unmapped_ids` | Met |
| P2 | A contract missing owned paths, done-when or risk level is refused | `plans::tests`: `a_contract_missing_owned_paths_done_when_or_risk_is_refused`, `a_path_that_is_absolute_empty_outside_the_repo_or_in_a_gate_dir_is_refused` (with leading-space cases), `a_path_both_owned_and_forbidden_and_an_unknown_memory_are_refused`, `create_writes_nothing_when_one_contract_is_bad` | Met |
| P3 | An unapproved plan can't start a phase, and an approved contract can't change silently | See the list below | Met |
| P4 | The overseer plans one real task from this repo | Plan 1, "SPM2: sequential executor", approved live; §4 and [spm1-plan.md](spm1-plan.md) | Met |

The P3 tests:
- start guard and every illegal move: `every_move_outside_the_table_is_refused_and_starting_needs_approval_at_the_current_rev`;
- an edit unapproves: `an_edit_to_an_approved_milestone_raises_rev_and_unapproves_it_on_sqlite`;
- a race against an edit: `an_approval_racing_an_edit_never_approves_a_rev_it_did_not_see_on_postgres`;
- the text check: `approval_needs_the_accepted_text_to_contain_the_current_rendering`;
- routes: `plan_routes_create_read_edit_and_approve_and_a_viewer_can_only_read`;
- the hook (through `process_as`): `accepting_a_rendered_plan_approves_its_milestones_and_links_the_note`, `a_stale_marker_approves_nothing_and_says_so_but_the_session_plan_stands`, `a_marker_naming_a_milestone_the_text_doesnt_show_approves_nothing`, `a_remote_repo_approves_through_the_route_and_links_the_note`, `a_remote_refusal_or_an_unreachable_server_approves_nothing_and_says_so_in_time`, `a_failed_remote_link_is_reported_while_the_approval_stands`, `a_malformed_marker_and_an_early_return_say_the_plan_was_not_approved`;
- live: the overseer could start phase 1 only after approval (§4).

## 3. Tests and gates

`agentops-test-remote --rust` passed after each commit, judged on its `OVERALL PASS` line:

| After | Passed / failed |
| --- | --- |
| `69192c9` | 1691/0 |
| `e034344` | 1699/0 |
| `0559873` | 1700/0 |
| `6af8098` | 1706/0 |
| `0b8f578` | 1706/0 |
| `178f9a1` | 1707/0 |
| `fb5b5a9` (groups 2 and 3, one run) | 1711/0 |
| `0e0557b` | 1711/0 |

Two runs failed and were fixed before their commit:
- **The shipped-skills test.** `overseer` was missing from `snippet::RESERVED_NAMES`.
- **A Postgres deadlock.** `CREATE INDEX IF NOT EXISTS` took a ShareLock inside `connect`'s one-transaction schema batch (gotcha 903712).

**The Postgres proof is real.** The server's test runner sets `AGENTOPS_TEST_DATABASE_URL`, and with it set an unreachable database fails the test instead of skipping it (gotchas 54237, 771887).

**The autodeploy gate** (every suite, in containers) passed at `0e0557b`. After the deploy, `GET /repos/…/plans` answered `200 {"plans":[]}`.

## 4. P4: the live run

- **Set-up:**
  - the CLI was reinstalled at protocol 9;
  - `agentops connect --global` installed the `overseer` skill;
  - the gate was on (`agentops doctor hooks`);
  - the tenant was in Full MCP access mode, since `create_task` appeared in the session's tools.
- **The overseer session** (`f13d810b…`, through `get_session`):
  - started with `/overseer`, then recall;
  - `create_plan` at 19:51 UTC;
  - four decision notes (909721–909724), linked with `update_plan`;
  - the `plan`, `library-docs` and `audit-plan` skills, invoked with the Skill tool;
  - a fresh `get_plan` after its last edit (20:04:06);
  - `ExitPlanMode` at 20:05:24, which passed the plan check ("full flow").
- **The check before acceptance.** The presented text contained production's `?render=true` rendering, whitespace aside. That is the same comparison `plans::approve` makes.
- **The acceptance** (2026-12-17, 20:12:29 UTC):
  - all three milestones were approved at their current revs (m1@2, m2@5, m3@2), `approved_by` `jagschuy@gmail.com`, `approved_session` `f13d810b…`;
  - the hook wrote the "Plan approved" note (909760), and it is linked to the plan;
  - the session's gate approval was saved locally.
- **After approval,** at the author's "proceed", the overseer recorded decision 909762 (phases of M1 and M2 run by hand until the executor exists) and moved phase 1 to `running`.
  - Its prompt's step 6 says to stop. The author authorized going on, so this is recorded, not a defect.
  - It also shows the start guard live: production let phase 1 start only with its milestone approved at the current rev.
- **What the overseer found.** It recorded gotcha 909755: the route lock's stale takeover can race and delete a fresh lock. That belongs to SPM2.

## 5. Deviations from the approved plan
- **`migrate-graph` writes new ids,** not the same ids as the plan said (decision 903518). The Postgres tables are shared by every repo, so kept ids could collide. Every other column is kept, and links are remapped.
- **`start_phase` is a thin wrapper** that only Phase 2 will call. The `set_phase_status` tool and the REST status route call `move_phase`, which runs the same check-and-move transaction and doesn't return the snapshot.
- **`GET /plans/{id}?render=true`** was added, so the route test and remote clients can get the rendering. The MCP tool already had it.
- **Review fix groups 2 and 3 are one commit** (`fb5b5a9`), because their edits overlap in `hook_capture.rs` and `plans.rs`. The combination had its own server run.
- **`snippet.rs` and `recall_eval.rs` changed,** which the original Scope didn't list. The fix plan's Scope does.

## 6. Known gaps and open issues
- **Editing while a phase runs.** A milestone or plan can be edited while one of its phases runs. The milestone falls back to unapproved, but the phase continues, and `in_review → done` needs no approval. This is reachable now through `set_phase_status`. It is carried into SPM2.
- **Untested: a local link failure after a committed approval.** `link_plan` is `INSERT OR IGNORE`, so there is no simple failing input. The code reports it as its own note instead of "NOT approved".
- **The trust boundary (ADR 0060).**
  - The server can't tell the hook from another holder of the repo's key.
  - The text check binds approval to the current content and the milestones shown, not to a human having read them: hidden markup isn't caught, and on the remote path the caller supplies `presented`.
  - The plan check sends a plan back only once (`ENFORCE_MAX_NUDGES`), so the text check is the binding control.
  - A token held only by the hook is deferred to the phone-approval work.
- **Lock order on Postgres.** `move_phase` locks phase and milestone in the planner's order, and `set_phase` locks milestone first. Concurrent calls can deadlock with a retryable 40P01. This is carried into SPM2.
- **The other indexes.** About 30 older `CREATE INDEX IF NOT EXISTS` lines in `schema.sql` keep the low-rate deadlock risk (gotchas 382829, 903712).
- **The orphan approval note.** A refused approval leaves a "Plan approved" note, which records the session's gate approval (that still stands) but isn't linked to the plan.
- **Notes:** 903525 duplicates 771887 and can be lowered in review.
- **Not done:** docs 13 and `llms.txt`; a test tying doc 09 to `PERMISSIONS_MATRIX`.

## 7. Carried into SPM2
- Refuse plan and milestone edits while a phase of that milestone runs or is in review. Decide whether `in_review → done` needs approval.
- One Postgres lock order: milestone, then phase.
- `set_phase_status` to running returns the approved snapshot; the executor calls `start_phase`.
- Bind approval to a token minted by `render` and held only by the hook.
- A worker's gate Scope comes from its phase's `owned_paths`.
- The flag: the handoff summary's failing model call (h5b2-report §5). It is plan 1's phase 1.1, now running.
