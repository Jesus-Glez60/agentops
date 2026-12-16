# 0056. Consolidation proposals

Milestone 4 item 4, 2026-10-24.

## Status

Accepted, 2026-10-24.

## Context

Sessions leave near-duplicate memories (milestone 3a found same-fact pairs at cosine 0.85-0.92) and progress memories whose lesson is never written down as a rule. Milestone 3b showed that an LLM is useful only as a proposer: its classifications hid useful gotchas that the title words kept. So consolidation must never apply anything by itself.

## Decision

- **Trigger.** `SessionEnd` starts a detached `agentops consolidate --session <id>`, as it does `usage sync`.
  - For a remote repo it runs on the server (`POST /repos/{id}/memories/consolidate`), with the tenant's Anthropic key, else Groq.
  - Locally it uses `AGENTOPS_ANTHROPIC_API_KEY`.
  - With no key, nothing runs and nothing fails.
  - **The agent backend** (H5b2, opt-in: `--backend agent`, or `consolidate_backend = "agent"` in `.agentops/router.toml` or `~/.config/agentops/router.toml`) makes each call a Claude Code or Codex turn on this machine, on whichever has quota.
    - The turn runs in an empty directory with AgentOps's hooks off: `--settings '{"disableAllHooks": true}'`, not `--bare`, which can't use the subscription login (gotcha 891743). So it isn't recorded as a session, and its end can't start another run.
    - For a remote repo the server still builds the prompts and writes the proposals, through `/memories/consolidate/requests` and `/verdicts`.
    - The default stays `api`, so a session end never spends subscription quota unasked.
  - It also does nothing when the session wrote no memory (`memory_written`) and wrote or followed no progress memory.
- **Candidates** (`agentops_mcp::proposals`):
  - **merge:** pairs among the session's written memories and their 5 nearest neighbours, at cosine `MERGE_MIN_SCORE` (0.85) up to `DUPLICATE_MIN_SCORE` (0.92). Both memories must be recallable and not progress.
  - **distill:** the progress memories the session wrote or followed, up to 6, newest first.
  - Candidate ids are stable: `m<a>-<b>`, `d<id>-...`.
- **One call per candidate** (`agentops_llm::propose_memory`, structured JSON). The reply is `worth: false`, or a kind, title and body.
  - At most `MAX_PROPOSALS_PER_SESSION` (3) per session end.
  - A run stops before any call once it has spent `RUN_TOKEN_CAP` (20,000) input plus output tokens, and keeps what it wrote.
  - Every run is logged as a `consolidation_run` session event: proposals, tokens, estimated USD (null for a model `agentops_llm::pricing` has no rate for, such as Groq's), provider, model, and the error that stopped it, if any.
- **What leaves the server.** A run sends the titles and bodies of its candidate memories, unredacted, to the tenant's configured provider (Anthropic or Groq). Turning it off means removing the tenant's LLM credentials.
- **A proposal** is a note written by `add_note`. It is:
  - `NeedsReview`, so recall never shows it, with the curation reason "proposed by consolidation from <ids>";
  - durable, and tagged `proposed-by:consolidation`;
  - recorded in `consolidation_proposals` with its sources and a SHA-256 digest of their ids, titles and bodies;
  - not applied: nothing about its sources changes.
  - titled so its file slug differs from every existing memory's; a merge often reuses its source's title (gotchas 368727, 387589).
- **Only a person decides**, in the Gotchas workspace (`POST .../memories/proposals/{id}/accept|reject`). The plain curation route refuses a waiting proposal (409).
  - **Accept:** the proposal becomes `Full` and durable, and its sources are superseded the way `add_note`'s `supersedes` does it (temporal, ending today), so recall drops them. The spec said the sources become progress. The author chose to reuse `supersedes` instead, because a merged-away gotcha isn't a progress record (2026-10-24). If a source is pinned, the pin moves to the proposal, and every source must still exist before anything changes.
  - **Reject:** the proposal's node and note file are deleted, and the rejection is kept with its digest. The same sources aren't proposed again until one of them changes.
- **Batch.** `agentops consolidate --all --dry-run` lists every unblocked merge pair in the repo, writing nothing. `--generate <id>...` proposes exactly the picked ones: the token cap applies, the per-session maximum doesn't.

## Alternatives considered

- **Apply merges automatically above a threshold.** Rejected: milestone 3b's LLM judgments hid useful memories.
- **Store the sources in the curation reason only.** It can't be queried, and it gives rejections no digest.
- **Reject by reducing.** Decision 54003 keeps knowledge curated, never dismissed. An unaccepted proposal isn't knowledge yet, though: it's a draft an LLM wrote. Deleting it on rejection keeps the graph free of drafts. Its sources, which are knowledge, are never touched.

## Consequences

- Recall, search and the importer are unchanged until a person accepts.
- A merge is close to its own sources by design, so proposals are written with `AddMode::Write`, which never checks for duplicates.
- Cost is bounded per run and visible in `consolidation_run` events.

## Evidence

`handoffs/m4-report.md` §5 (proposals generated, accepted and rejected); tests in `agentops-mcp/src/proposals.rs`.
