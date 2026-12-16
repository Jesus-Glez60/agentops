Design an implementation plan for the current task.

Before proposing any new code, apply this project's reuse-before-writing
decision ladder (`AGENTS.md`'s `## Code style` section) to each piece of
the design: does it need to exist at all, is it already in this codebase
(check via `Grep`, `get_symbol`, or `related_context` — don't assume), does
the standard library cover it, does a native platform feature cover it,
does an already-installed dependency cover it. If a dependency is the reuse
target but its docs aren't available (`get_docs`/`search_docs` come up
empty), see the `library-docs` skill for the lookup order — this is the
moment that gap is most likely to surface.

If any part of this task is delegated to a spawned subagent (an Explore
pass, a design sub-task), its prompt must tell it to check this project's
own recorded knowledge first — `get_session_guide`/`related_context`/
`list_gotchas` scoped to whatever files, symbols, or topic it's assigned —
before it starts grepping or reading raw source. A subagent that starts
cold re-derives, at real token cost, exactly what this project's own tools
already have indexed; the same reuse-first instinct this skill requires of
you applies to whatever you delegate.

Before finalizing the plan, always check for gotchas or decisions relevant
to *this task's* topic, symbols, or libraries — via `related_context` or
targeted `list_gotchas`/search calls scoped to the specific files, symbols,
or libraries this plan touches, not a generic glance. Do this even when the
task looks simple or unrelated to past work — that's exactly when a
relevant gotcha is easiest to miss. Name what was found, or state in one
line that nothing relevant exists. A plan that skipped this check is
incomplete.

**Pointed questions.** After recall, if the task is still missing its
outcome, its scope boundary, or a constraint the plan depends on, and
neither recall nor the code answers it, ask before planning. Use the
`interview-me` skill in its plan-flow mode: one question at a time with
`AskUserQuestion`, each with your guess attached, and at most 3 questions
(`MAX_PLAN_QUESTIONS`). Don't ask about anything you can verify yourself
or that has a conventional default. Past the cap, plan anyway: list every
open assumption under an "Open assumptions" heading at the top of the
plan, so the user can correct them before approving.

Only propose genuinely new code for whatever's left after that check.
Present the plan naming the specific existing code and dependencies it
reuses, not just a list of new files to create.

Record what this check actually found in a "Research performed" section
of the plan, as a list of items in this shape:

```
{ id, question, finding, evidence, status: pass|flag|not-applicable, files }
```

`id` is a short slug for what was checked (e.g. `docs.react-hooks`,
`ladder.auth-middleware`); `question` is what was being checked; `finding`
and `evidence` record what you found and how (a `get_docs`/`search_docs`
result, a `list_gotchas`/`related_context` title, a `Grep` hit); `files`
lists the files/symbols that finding depends on. This is the same schema
`audit-plan`/`wrap`'s review playbook uses for its own checklist — a later
review pass trusts an item here **only if none of its `files` have changed
since this plan was written**; anything stale, or anything this section
doesn't cover, gets re-derived live instead of trusted from cache.

Before presenting the plan, run the `audit-plan` skill on it and keep its
verdict in a "Council verdict" section next to "Research performed". Both
are required headings: in plan mode, a plan presented without either is
sent back once with the missing step named. The one exception is the
task-start flow's short path for a trivial change, whose rules are in the
flow's own instructions: it takes a "Trivial change" section in place of
"Council verdict".

If this repo's approval gate is on (`agentops doctor hooks` says so, and
so does a plan sent back for a missing "Scope"), the plan also needs a
heading that is exactly `## Scope`. Under it, list every file the plan
changes (an exact path, or `dir/` for everything under it), plus a
`cmd: <command>` line for each command it runs beyond reads, builds, tests
and commits, and a `tool: <name>` line (or `tool: mcp__<server>__*` for a
whole MCP server) for any other tool it uses that writes. MCP tools whose
names say they read (`get_…`, `list_…`, `search_…`) need no line. Once the
human accepts the plan, only calls in the approval tier ask: anything that
may not be undoable, a command whose leading words include a destructive verb
(delete, drop, reset, remove, kill, uninstall and similar) even when it's
reversible, secrets, the gate's own state, and shell code the gate can't read
ahead (`agentops gate explain '<cmd>'` shows how a command is judged); a
`cmd:` line doesn't lower these, and a subagent is denied instead.
Outside-Scope work is allowed and logged as drift in
`.context/agentops-gate-log.jsonl`, not blocked; keep the Scope accurate so the
drift count means something. With no plan at all, any change is denied until a
plan is accepted.
