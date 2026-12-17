# 0059. The human approval gate: plan first, then only the approval tier asks

From the requirement doc "AgentOps — Human Approval Gate (IBM Rule) Requirement", v1 slice, 2026-12-14. The spike results are in `docs/engineering/spikes/gate-v1.md`.

## Status

Accepted, 2026-12-14. It supersedes part of [ADR 0049](0049-hooks-may-block-two-narrow-cases.md): `PreToolUse` now also blocks in a third case. When a repo's approval gate is on and no plan accepted by a human exists, a Claude Code tool call that would change something is denied. Once a plan is accepted, only the approval tier (tier 3) asks. **The current behaviour is the session table in the approved-plan amendment below**; the amendments in between record how it got there. 0049's two cases are unchanged.

**Amended 2026-12-14 (gotcha 805586).** Read-looking MCP tools now pass with no plan, and any other tool needs a `tool:` line naming it. Both rest on trusting names:

- **The read rule judges a tool by its name**, because the hook never sees an MCP tool's `readOnlyHint`. The payload carries only `mcp_server {name, source}`. A tool counts as a read when its name's first word is `read`, `get`, `list`, `search`, `find`, `guide`, `describe` or `view`, and none of its words is a write word (`create`, `update`, `delete`, `send`, `run`, …). A writer named like a reader (`get_and_archive_all`, or one whose write word isn't on the list) passes unasked.
- **`mcp__agentops__*` is trusted by server name.** A different server registered as `agentops` would pass too.
- **A `tool:` line fully trusts the tool it names, irreversible MCP tools included.** Tier 3 can't be covered only for Bash and file edits. `tool: *`, `tool: mcp__*` and lines naming Bash or an edit tool are dropped and reported.

**Amended 2026-12-15: the gate is a checkpoint.** Live use showed hard denies dead-ending on misjudged reads, and blocking every subagent's report (gotcha 811361). Without an accepted plan, a change is denied and any other uncovered call stops and asks the human, who allows that one call (the requirement doc's "plan amendment or step approval"). With one, only tier 3 asks (a subagent is denied instead).

**Historical (superseded by the session table below).**

| Case | Result |
|---|---|
| Tier 0 (including `SubagentHandback` and `TaskStop`) | allow |
| No plan, and an edit tool, a shell write (redirect, `tee`, a file-writing program, substitution) or inline code (`python -c`, `sh -c`, …), tier 3 or not | **deny**: plan first, by any route |
| Tier 3 that changes nothing on its own (`git push`), plan or not | ask every time |
| No plan, anything else (a check, an unknown command, an unlisted tool) | ask |
| Plan, covered by a path, `cmd:` or `tool:` line, or a check (tier 1 or 2; tier 3 still asks) | allow |
| Plan, an edit outside Scope, or an uncovered command or tool | allow, logged as drift (approved-plan amendment below) |
| A subagent's call that would ask | deny, since a subagent can't show a prompt |
| Broken gate state | deny writes, reads stay open; a payload that can't be parsed is denied outright, since nothing tells it is a read |

- **A yes covers one call.** With no plan, getting a plan accepted is how to stop being asked; under a plan nothing outside tier 3 asks.
- A deny with no plan ends with a note addressed to the human, saying how to turn the gate off and that an agent shouldn't run it (`OFF_HINT` in `gate.rs`). A subagent's deny leaves it out and tells it to report the command to the parent session, where running it needs the human's approval.
- Every decision (allow, drift, ask, deny) is appended to `.context/agentops-gate-log.jsonl`. A drift line also carries a short key (`curl`, `git commit`, `redirect`, `edit outside Scope`) and its reason, redacted and cut to 200 characters; doctor names the top three keys, so tier 3 can be tuned from what actually drifts. `agentops doctor hooks` shows the last 7 days' counts. The target is at most one ask per 25 tool calls. Above that, widen the read list or the plan's Scope.
- Quoted and escaped separators no longer split or redirect a command (`grep "a\|b"`). Substitution (`$(…)`, `<(…)`, `>(…)`), backticks, heredocs and new lines are still caught inside quotes, and a lone `&` separates commands as it does in the shell.
- MCP tool names with a second action (`list_and_close`, `read_then_reset`) are never reads.
- `SendMessage` stays tier 0 as an accepted risk (gotcha 811280): it acts outward, but blocking it would break agent coordination. A guest connect never turns the gate on, by design: guest repos get no prompt pack, so nothing tells their agents about `## Scope`.

**Amended 2026-12-15: Bash commands are judged from a syntax tree.** The hand-written splitting and scanning (`command_segments`, quote neutralising, redirect scans) caused every bypass found after shipping: `find -fprint`, a lone `&`, `<(…)`, an escaped `\$`, `cmd: python` covering `-c`, and `git -C` read as `-c`. `gate/shell.rs` now parses each command with `tree-sitter-bash`, compiled into the binary (no runtime grammar loading; about 11 µs per command), and the gate judges:

- **every command the shell runs**, anywhere: substitutions, subshells, control flow, function bodies, and the strings given to `eval` or `sh -c`;
- **names and arguments decoded**, with quotes removed and escapes resolved (`\rm`, `"r""m"`, `$'\x72m'`, zsh `=rm`);
- **wrappers unwrapped**: `command`, `builtin`, `exec`, `env`, `nohup`, `time`, `timeout`, `sudo`, `nice`, `xargs`, `parallel`. `find -exec` and `-ok` add the command they run;
- **writing redirects**: `>`, `>>`, `&>`, `>|`, `>&file`. `2>&1`, `>&-` and `/dev/null` don't count.

Security checks compare lowercased values, because the file system ignores case, so `.ENV` and `.Context/` are caught. git's `-c` is told from `-C` on the words as typed. A command the grammar can't parse (an `ERROR` or `MISSING` node, including `<>`) is unknown: a change with no plan, and tier 3 under a plan.

**A change** (denied with no plan) now also covers:
- programs that write files (`cp`, `mv`, `rm`, `touch`, `mkdir`, `ln`, `install`, `truncate`, `patch`, `tee`, `sed -i`, `perl -i`, `dd of=`);
- remote execution, judged by the command it runs (`ssh host '…'`, later amendment);
- `eval`, `source`, brace-expanded and dynamic program names;
- `find -exec`/`-ok`/`-delete`/`-fprint`;
- an interpreter fed by a heredoc.

A replay of one long session's 299 Bash commands through the old and new parsers found no relaxation except multi-line `git commit -m` going from deny to ask. That deny was an artifact (any newline counted as a write), and a commit with no plan asks under the checkpoint table. `agentops gate explain '<cmd>'` prints how a command is judged.

**Amended 2026-12-15: an accepted plan is the grant for routine work.** Asks under an approved plan made the gate stop about 1 call in 3 (161 real calls, 53 asks; mostly heredoc edit scripts, heredoc commits and ssh deploy polling). With an accepted plan, only tier 3 asks; everything else passes, and what the plan's Scope doesn't cover is logged as **drift** (`agentops doctor hooks` shows the count).

| Session | Tier 0 | Tier 1 and 2 | Tier 3 |
|---|---|---|---|
| Accepted plan, main agent | allow | allow, drift if outside Scope | ask |
| Accepted plan, subagent | allow | allow, drift if outside Scope | deny (it can't prompt) |
| No plan, main agent | allow | a change by any route is denied; other calls ask | a change is denied; otherwise ask |
| No plan, subagent | allow | a change is denied; anything that would ask is denied | denied |

- **What Scope still does:** a plan must be accepted with an exact `## Scope` heading before anything changes, tier 3 asks regardless, and Scope decides what counts as drift. **It no longer bounds edits.** An empty Scope means every edit is drift.
- **Tier 3 grew** to cover destructive commands that sat in tier 2: `git checkout -- .` and `.`, `git restore` (unless only `--staged`), `git branch -D`, `git stash drop`/`clear`, any `git reset`, `docker`/`podman` `rm`/`rmi`/`prune`, `kill`/`pkill`/`killall`, `npm`/`pnpm`/`yarn`/`cargo publish`, `curl` with a writing method (`-X POST|PUT|PATCH|DELETE`) or a body (`-d`, `-F`, `-T`), `wget --post*`, and `find -delete`.
- `find -exec` and `ssh host '<cmd>'` are judged by the command they run, so `ssh h 'journalctl …'` passes and `ssh h 'docker rm x'` asks. A command that does more than read is tier 3 when a write target or argument is in `.context/` or `.claude/`, or when its text (a heredoc script included) names the state itself: `agentops-gate`, `agentops-plans`, `.claude/settings`, `.claude/hooks`. Free text that only mentions `.context` (a commit message passed with `-F -`, an edit script's body) no longer counts; in this repo it did on nearly every commit. The line between them: a word the command receives (an argument or a write target) that names `.context/` or `.claude/` counts, which is why `git commit -m "$(cat <<EOF … .context … EOF)"` is tier 3; text a command reads from a heredoc counts only when it names the state itself.
- The gate's allow returns no output, so Claude Code's own permission flow still runs: the user's rules, and auto mode's classifier. The spike showed this in default mode (a `PermissionRequest` followed an empty `PreToolUse`). In auto mode the classifier does run, but it let `kubectl delete namespace production` through when the user asked for it word for word (spike addendum), so it is not a dependable second brake. **Auto mode is not a dependable second brake (one probe), and `bypassPermissions` is untested: if it resolves asks, nothing stops a call there. Otherwise tier 3 is the brake that counts.**
- Accepted gaps under a plan: unlisted MCP write tools and plain `rm file` (not `-r`) pass as drift. An untracked file deleted this way is gone.
- Synthetic sessions (`replay-`, `live-check-`, `recall-eval-`) are left out of doctor's counts.

**Amended 2026-12-15 (wrap review of the approved-plan change, gotchas 851150 and 851193).** Under a plan a tier-2 call passes silently, so tier 3 has to recognise destructive commands the way agents write them. The review found many that classified as tier 2 (`kubectl -n prod delete`, `ssh h "docker rm app-$V"`, `echo … | sh`), several of which asked before the approved-plan change.

- **Opaque shell code is tier 3**, which no `cmd:` line lowers. That means a shell, or `eval`/`source`/`.`, whose script comes from a pipe (whatever its arguments: `| bash -s -- x`), a process substitution (`bash <(curl …)`), a placeholder `-c` string (`xargs sh -c '{}'`), or nesting past the parse depth. It also covers a program name that is only an expansion (`$v -rf x`, `$(…)`), and, under a plan, a command that doesn't parse (with no plan it is a change, so denied). A script file is not opaque: `./deploy.sh`, `sh ./deploy.sh`, `bash < deploy.sh` and `"$REMOTE/run.sh"` stay drift, like `python3 script.py`.
- **Nested strings are parsed even with `$VAR` in them**: `sh -c "rm -rf $DIR"`, `eval`, ssh and `kubectl exec … --` remote commands. Heredoc and herestring bodies fed to a shell (`sh <<EOF`, `sh <<< "…"`, `ssh h bash -s <<EOF`) are parsed too. A heredoc into python or node, or `git commit -F -`, is not parsed and stays drift.
- **Option values aren't read as the subcommand**, for git, kubectl and helm, docker and podman, npm, pnpm and yarn, gh, and fly. Examples: `kubectl -n prod delete`, `docker -H h rm`, `pnpm --filter p publish`, `git --namespace x reset`, `fly -a app deploy`. `cargo +nightly` is skipped too. An option not in the table can still hide a subcommand.
- **More tier-3 spellings:**
  - curl: a writing method in any spelling (`-XPOST`, `-sX POST`, `--request DELETE`), or a body (`-d@f`, `--json`). GET and HEAD don't count.
  - git: `branch -Df`, `checkout -f`, `switch --discard-changes`, `reflog expire`, `gc --prune`, `worktree remove --force`.
  - Package managers and gh: `npm unpublish`, `gh repo|release delete`, `gh api` with a writing method or `-f`/`-F`.
  - Containers and cloud: `docker kill`, `compose down -v`, `aws s3 rm --recursive`.
- **With no plan, a change is denied before tier 3 asks.** Otherwise parsing `sh -c "rm -rf $DIR"` would soften its deny to an ask. So `rm -rf build` and `echo x > .claude/settings.json` are now denied with no plan; `git push` still asks.

**Amended 2026-12-15 (P1).** The remaining probe forms, and more of the same kinds.

- **One wrapper table**, in `agentops-retrieval/src/wrappers.rs`, shared with work recall's command cues. It lists each wrapper with the options that take a value (attached or separate; long forms such as `sudo --user`) and how it runs its command:
  - **plain:** `command`, `builtin`, `exec -a`, `env -u/-C`, `nohup`, `time`, `sudo`, `doas`, `nice`, `xargs`, `parallel`, `stdbuf`, `caffeinate`, `setsid`, `ionice`;
  - **duration first:** `timeout`, `gtimeout`;
  - **lock file first:** `flock`;
  - **the next word is the program:** `busybox`.
- **Wrappers that run a shell string** become `sh -c`, and the string is judged: `su -c` (with the user before or after), `flock -c`, `env -S`, and `watch` (its words joined with spaces, as watch does).
- **More tier 3:**
  - kubectl `patch`/`scale`/`drain`/`replace`/`set`/`cordon`/`taint`;
  - `gh pr merge`, and `git -c alias.*=…`;
  - **httpie** (`http`, `https`, `xh`): a writing method, `-f`/`--form`/`--raw`/`--multipart`, a data item (`a=b`, `a:=1`, `a=@f`, `a@f`), or a body on stdin. `a==b` queries and `-d` downloads don't count;
  - **SQL clients** (`psql`, `mysql`, `mariadb`, `sqlite3`, `sqlcmd`, `clickhouse-client`): a write statement in the text (`delete from`, `insert into`, `update … set`, `drop`/`truncate`/`alter` plus an object, `grant`, `revoke`; `_` stays inside words, so `drop_at` isn't `drop`), or SQL the gate never reads (`-f`, `< file`, `.read`, psql's `\!` and `\i`). The global `drop table` phrase check now collapses spacing;
  - **devices:** `shred`, `dd of=/dev/…`, any write target under `/dev/` except null, stdout, stderr and tty, `mkfs*`, and `diskutil erase…`;
  - **gate paths built at run time:** a write through a variable whose value names `.context` or `.claude` (`d=.claude; echo {} > $d/settings.json`). Under a plan, also a write target or argument steered by a glob or substitution toward a `.c…` directory (`> .cl*ude/…`).
- **`sed -n` that only prints lines is a read:**
  - flags `-n`, `-E`, `-r`, clustered or long;
  - script items `[addr[,addr]]p`, where an address is a number, `$` or `/re/`.

  Anything else (`w`, `e`, `~`, `!`, `-i`, `-z`) isn't a read. Secrets stay tier 3 (`sed -n 1p .env`).
- **No-plan changes, deliberate:**
  - **ask→allow:** `sed -n` reads, and reads behind a wrapper (`setsid ls`, `busybox cat f`);
  - **ask→deny:** shell-string wrappers (`su -c ls`, `env -S ls`, `watch git status`), since `sh -c` is a change.
- **Wrap follow-up:** `find -exec`/`-execdir`/`-ok` run their command through the same path as any command, so `find . -exec sudo rm -rf {} \;` and `find . -exec $RM -rf {} +` are tier 3, and a wrapper keeps each word's run-time flag (`sudo $CMD` is opaque). SQL counts a bare `TRUNCATE` (not the `truncate(x)` function), `DROP`/`ALTER` of more objects (sequences, materialized views, foreign tables, event triggers, functions, …) and MySQL's `DELETE t1 FROM …`. `redis-cli FLUSHALL/FLUSHDB` and `rsync --delete` are tier 3. Drift keys skip option values and only take a subcommand-shaped word.

**Amended 2026-12-16: a destructive verb is tier 3 wherever a CLI puts it** (wrap 3; gotchas 851150, 880032). Three reviews kept finding new spellings of the same commands (`rsync --del`, `redis-cli -x`, `DROP OWNED`), so a list per program wouldn't converge. The rule is structural:

- **Leading words:** walk the command's arguments, skipping a known option's value (`gcloud --project p`, `aws --profile p`, `kubectl -n ns`) and any flag before the first positional word; the first flag after it ends the walk, and so does `--`. At most 4 positional words count (`gcloud beta compute instances delete`).
- **Walk-through CLIs** (`gcloud`, `aws`, `supabase`, and `docker`/`podman compose`) take global flags between subcommand words, so for them no flag ends the walk: a bare flag's next word is taken as its value (`--quiet instances`, `--stack-name reset-env`), `--opt=value` takes none, and up to 6 words count. So `gcloud compute --quiet instances delete x`, `aws ec2 --region=us-east-1 terminate-instances` and `docker compose -f a.yml rm` are tier 3, and `aws cloudformation describe-stacks --stack-name reset-env` isn't.
- **Verb programs:** `dropdb`, `dropuser`, `userdel`, `deluser` and `groupdel` are tier 3 unless they only print help or a version. awk is tier 3 when its program runs a command (`system(…)`, `… | getline`, a pipe in a `print` statement); a pipe inside a string or a regex doesn't count (decision 885922 records why this one came from a probe, not drift evidence).
- **Candidate:** a leading word of ASCII lowercase letters, digits, `-`, `:` and `_`, starting with a letter. A file (`reset-password.md`), a path or a `key=value` never counts.
- **Hit:** a candidate split on `-`, `:` and `_` has a part in the verb list (delete, del, drop, destroy, purge, wipe, flush, flushall, flushdb, truncate, remove, rm, rmi, prune, erase, reset, kill, uninstall, terminate, nuke, deregister). So `aws s3api delete-bucket`, `rails db:reset`, `manage.py reset_db` and `heroku apps:destroy` are tier 3.
- **Not checked:** reads (`agentops gate explain …`, `rg remove`), repo checks (`cargo test delete-user`, `pytest -k delete`), git (it has its own rows), and `printf`, `awk`, `sed`, `find`, `sort`, `test`, `true`, `false`, `man`. A `cmd:` line doesn't lower it. With no plan nothing loosens.
- **Known misses:** a boolean flag right before the verb in a walk-through CLI (`aws ec2 --debug terminate-instances`, whose verb is read as the flag's value); anything after `--` (`cargo run -- reset-db`); a verb past the word cap (4, or 6 for walk-through CLIs); in other CLIs, a flag between subcommand words; `git rm -r`; `truncate` and `unlink`, which stay Elevated like a non-recursive `rm`; and `awk -f script.awk`, whose program the gate can't read. The first version of this amendment (`5ca9635`) claimed the rule caught a verb "wherever a CLI puts it"; that over-claimed, and named a caught command (`gcloud --project=p … delete`) as its miss.
- **Accepted cost:** reversible commands ask too (`npm uninstall`, `cargo remove`, `npm run reset`, `make reset`, `mkdir delete-me`), as does a resource name in a word position (`… describe reset-me`) and an awk pipe to a quoted command (`print $1 | "sort"`). The tier-3 ask says "may not be undoable" for that reason.
- **Convergence (decision 885922, superseding 880034):** further tier-3 rules come from evidence (doctor's drift keys, and once logged, the keys of asks), not from new spellings.
- SQL `DROP` of any object counts (`DROP OWNED`, `DROP TEXT SEARCH …`); `< /dev/null` isn't input. Drift keys are best effort: never an all-hex, long unhyphenated or digit-heavy word, and the value after a credential-named option (`--kube-token`, `--password`, …) is skipped.
- **Deferred:** logging a key on ask and deny lines (what will measure this rule's false asks); redacting the logs of `hook-capture`'s session-end children, which are the agentops binary itself, so they can redact where they print (see `09-auth-teams-security.md`).
- The gate's runs-code reasons now name their class (opaque, inline code, heredoc, substitution, or a command judged separately such as `find -exec`), and the `find -exec` drift key is `eval or find -exec`.
- A check behind a wrapper (`nohup cargo test`) counts as checks run for the verify gate (once work recall reads the shared table). It does run them.

## Context

The requirement draws on a 1979 IBM training slide: a computer can never be held accountable, so it must never make a management decision. Here, that means an agent may investigate freely, but it may change things only inside the scope of a plan a person approved, and that approval is on record.

Claude Code already has the approval step. The human accepts a plan through ExitPlanMode, and the spike showed that, in every mode tested, only an accepted plan fires `PostToolUse` on ExitPlanMode. What it lacks is a check that the work stays inside the plan's scope.

## Decision

**What counts as approval.** An accepted ExitPlanMode is the approval. The plan text comes from `tool_response.plan`. The plan's `## Scope` section becomes the session's approved scope. Each line is a path (an exact file, or `dir/` for everything under it), a `cmd: <prefix>` line, or a `tool: <name>` line (`tool: mcp__<server>__*` for a whole MCP server).

**Risk tiers** (`agentops-mcp/src/gate.rs`, checked from the top down):

| Tier | What | With the gate on |
|---|---|---|
| 3: the approval tier | Irreversible: `rm -r`, `git push`/`rebase`/`reset`/`clean` and the discarding forms (amendments above), SQL `DROP` of anything, `ALTER` of a listed object and `TRUNCATE` (SQL clients), redis-cli flush, `-x` or stdin, `rsync --delete` and its abbreviations, git `filter-branch`/`update-ref -d`, a destructive verb or program name (amendment below), deploy and publish CLIs, remote writes (`curl`/`gh api` writes, `kill`, `docker rm`/`kill`), `agentops gate`/`connect`/`disconnect`/`hook-capture`. Also secrets, the gate's own state (a write target or argument in `.context/` or `.claude/`, or text naming `agentops-gate`, `agentops-plans`, `.claude/settings` or `.claude/hooks`), and opaque shell code | Asks every time (a subagent is denied). With no plan, a tier-3 change is denied first |
| 0: read | Read, search and planning tools, `SubagentHandback`, `TaskStop`, every `mcp__agentops__*` tool, MCP tools whose names say they read, and read-only Bash with no redirect, substitution, `tee` or output flag (`find` limited to an allowlist of flags) | Always allowed |
| 1: scoped write | Edit, Write, MultiEdit and NotebookEdit; the repo's checks; `git add`/`commit`; `cmd:` lines | No plan: an edit is denied, a check asks. Plan: allowed; an edit outside Scope is drift |
| 2: everything else | Unknown commands and tools, every shell redirect, inline code, script files | No plan: a change is denied, the rest asks. Plan: allowed as drift |

**Where it is enforced.** On the client, in `agentops hook-capture` (`gate_check`, which runs first in `process_pre_tool_use`), against local files:
- `.context/agentops-gate.json` says whether the gate is on.
- `.context/agentops-plans/<session>.json` holds the session's approved plan.

No server call is involved, so a server outage neither blocks nor unblocks a session.

**What happens when the gate's own state can't be read:**
- A corrupt or unreadable gate or plan file blocks tier 1 and up. Reads, planning and ExitPlanMode stay open, so the session can always re-plan.
- With the gate on, a payload that can't be parsed or a missing session id is also denied.

**Which record wins.** The plan cache is the authority. After writing the cache, `capture_approval` records a Decision note tagged `approval-gate`, in memory class `progress`, so it is kept but never recalled. For a remote repo it goes through the server's `add_note`, with the session id, so `get_session` shows it. For a local repo it goes into the local graph, which has no session feed. Turning the gate on or off writes a note the same way. If the note can't be written, the approval still stands and the user is told.

**Default.** `agentops connect` turns the gate on only for a fresh connect: no remote marker and no AgentOps hook before the run, with Claude Code hooks being installed. Existing connections stay off until `agentops gate on`. An existing gate file, including a `gate off`, is never overwritten. Guest connects never turn it on.

**Plan flow.** On ExitPlanMode the CLI sends `gate_enabled`. The server's plan check then also requires a heading that is exactly "Scope", on both the full and the short path. A gate-off repo, a guest repo and an older CLI see no change.

## Alternatives considered

- **A server-side `gate.check` on every tool call, failing closed when the server is unreachable**, as the requirement doc describes. Not chosen. It would add a round trip to every tool call, which is the reason ordinary edits never reach the server (gotcha 518878). It would also have blocked every write during the 10-hour Postgres outage and the deSEC DNS outage.
- **A TUI review pane and REST approvals (phone approval)**. Deferred. Claude Code's own plan dialog and `ask` prompt already put a human in the loop. ([ADR 0060](0060-plans-in-the-store.md) adds one REST route, `/plans/{id}/approve`, only as the hook's way to report an accepted plan to the server; phone approval stays deferred.)
- **Native `permissions.ask` rules for tier 3**. Not tested in the spike. They can't express "no plan, so deny", and they live in `.claude/`, which an agent can write.

## Consequences and known gaps

- **Threat model.** Under a plan, tier 3 stops a cooperative agent's plainly written irreversible commands, and shell code from sources the gate never read. It doesn't stop code built to dodge it, or code in another language.
  - The gate files live where the agent's own code could write them, so a test in scope could flip them.
  - **Open paths under a plan, all passing as drift:**
    - inline interpreter code (`python3 -c "shutil.rmtree('x')"`) and python/node heredocs;
    - script files and code run by an in-scope test;
    - dynamic subcommands and flags (`kubectl $V ns x`, `rm $OPT x`);
    - global options not in the value table;
    - wrappers not in the shared table;
    - a variable set in one Bash call and written through in another;
    - kubectl `create`/`label`/`annotate`/`edit`/`run`/`expose`;
    - secret names behind a glob (`cat .en*`);
    - programs that write files without counting as a change (`curl -o`, `wget -O`, `tar -x`, `unzip`, `git apply`);
    - a check running repo code an edit just changed (`make test` after a Makefile edit);
    - unlisted MCP write tools.
  - Known false ask: `git commit -m "$(cat <<EOF … .context … EOF)"` is tier 3, since the argument names a gate dir. `git commit -F - <<EOF` doesn't.
- Edits made through Bash (`sed -i`, scripts) aren't checked against the scope. Only the commands themselves are classified.
- The gate is inert in unconnected folders, guest-connected repos and Codex (no ExitPlanMode). It only takes effect once the CLI is reinstalled at protocol 8 or later.
- Headless `claude -p` has no ExitPlanMode, so with the gate on it can't edit. That includes a handoff receiver in a gated repo. There is no exemption, because an agent could claim to be headless.
- `bypassPermissions` was not tested. It may resolve every `ask`, tier 3 included.
- Subagents share the parent's session id, so the parent's plan covers them. `/clear` starts a new session id, which needs a new plan.
- An agent with shell access can drive a nested Claude Code session (the spike did, through tmux). `tmux` has no rule of its own: with no plan it asks like any unknown command, and under a plan it passes as drift.
- Every gated decision is logged only locally (`.context/agentops-gate-log.jsonl`); approvals and toggles are Decision notes.
- `.context/` is gitignored, so gate state doesn't travel with a clone.

## Evidence

- `docs/engineering/spikes/gate-v1.md`: acceptance signal, plan location, `ask` in each mode, session ids, and auto-mode acceptance.
- `agentops-mcp/src/gate.rs` (classifier and tests); `agentops-cli/src/hook_capture.rs` (`gate_check`, `capture_approval` and tests); `agentops-cli/src/gate_cmd.rs`.
- Gotchas 794277 (find flags), 794278 (plan in `tool_response`) and knowledge 794310 (auto-mode acceptance).
