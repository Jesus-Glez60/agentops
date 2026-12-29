-- Postgres schema for `PostgresGraphStore` — a structural mirror of
-- `SqliteGraphStore`'s schema (agentops-core/crates/agentops-graph/src/sqlite.rs),
-- not a port of `main`'s stale agentops-heavy schema (which predates
-- `container`, repo-scoped edges, scan_history/scan_history_entries, and
-- the `note`/`definition` node kinds).
--
-- Every statement uses IF NOT EXISTS, matching the same reasoning as
-- docbrain's heavy-tier schema init: safe to re-run manually, not just via
-- a container's first-boot init.d hook.

CREATE EXTENSION IF NOT EXISTS vector;

CREATE TABLE IF NOT EXISTS nodes (
    id          BIGSERIAL PRIMARY KEY,
    kind        TEXT NOT NULL CHECK (kind IN ('symbol', 'file', 'gotcha', 'decision', 'definition', 'note')),
    repo        TEXT NOT NULL,
    path        TEXT,
    name        TEXT,
    container   TEXT,
    start_line  BIGINT,
    end_line    BIGINT,
    content     TEXT,
    -- BGE-small-en-v1.5, 384 dims (agentops_embeddings::EMBEDDING_DIM) —
    -- inline on the row itself, unlike SqliteGraphStore's separate `vec0`
    -- virtual table (sqlite-vec can't add a vector column to a normal
    -- table the way pgvector can), so pruning a node here can never leave
    -- an orphaned embedding row behind the way SqliteGraphStore's
    -- `delete_nodes` has to explicitly guard against.
    embedding   vector(384)
);
CREATE INDEX IF NOT EXISTS idx_nodes_repo_kind ON nodes(repo, kind);
CREATE INDEX IF NOT EXISTS idx_nodes_repo_path ON nodes(repo, path);
-- Cosine distance, matching sqlite-vec's KNN for the same embedding model.
CREATE INDEX IF NOT EXISTS idx_nodes_embedding ON nodes USING ivfflat (embedding vector_cosine_ops) WITH (lists = 100);

CREATE TABLE IF NOT EXISTS edges (
    id        BIGSERIAL PRIMARY KEY,
    repo      TEXT NOT NULL,
    src_id    BIGINT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    dst_id    BIGINT NOT NULL REFERENCES nodes(id) ON DELETE CASCADE,
    relation  TEXT NOT NULL CHECK (relation IN ('depends_on', 'documents', 'affects'))
);
CREATE INDEX IF NOT EXISTS idx_edges_repo_src ON edges(repo, src_id);
CREATE INDEX IF NOT EXISTS idx_edges_repo_dst ON edges(repo, dst_id);

-- Weighted, decaying `Affects` edges (see `agentops_graph::effective_weight`):
-- `IF NOT EXISTS` on `ADD COLUMN` is real Postgres syntax (unlike SQLite,
-- which has no equivalent — see `agentops-graph/src/sqlite.rs`'s
-- `rusqlite_migration`-based approach instead), so a plain `ALTER TABLE`
-- here is enough to reach an already-populated `edges` table too, not just
-- a fresh one. `TIMESTAMPTZ`, matching `scan_history.started_at`'s existing
-- convention, not `TEXT` — the Rust side reads it back cast to text (see
-- `EDGES_COLUMNS` in `src/lib.rs`), the same pattern `SCAN_HISTORY_COLUMNS`
-- already established for `started_at`.
ALTER TABLE edges ADD COLUMN IF NOT EXISTS weight DOUBLE PRECISION NOT NULL DEFAULT 1.0;
ALTER TABLE edges ADD COLUMN IF NOT EXISTS updated_at TIMESTAMPTZ NOT NULL DEFAULT now();

CREATE TABLE IF NOT EXISTS scan_history (
    id               BIGSERIAL PRIMARY KEY,
    repo             TEXT NOT NULL,
    started_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    files_added      BIGINT NOT NULL DEFAULT 0,
    files_changed    BIGINT NOT NULL DEFAULT 0,
    files_removed    BIGINT NOT NULL DEFAULT 0,
    symbols_added    BIGINT NOT NULL DEFAULT 0,
    symbols_changed  BIGINT NOT NULL DEFAULT 0,
    symbols_removed  BIGINT NOT NULL DEFAULT 0,
    notes_added      BIGINT NOT NULL DEFAULT 0
);
CREATE INDEX IF NOT EXISTS idx_scan_history_repo ON scan_history(repo, started_at);

-- node_id is deliberately not a hard FK to nodes(id): a Removed entry's
-- node has already been deleted by the time this table is read back.
CREATE TABLE IF NOT EXISTS scan_history_entries (
    id       BIGSERIAL PRIMARY KEY,
    scan_id  BIGINT NOT NULL REFERENCES scan_history(id),
    node_id  BIGINT NOT NULL,
    kind     TEXT NOT NULL,
    path     TEXT,
    name     TEXT,
    change   TEXT NOT NULL CHECK (change IN ('added', 'changed', 'removed'))
);
CREATE INDEX IF NOT EXISTS idx_scan_history_entries_scan ON scan_history_entries(scan_id);

-- Repo state (state memory): a single upserted-in-place snapshot row per
-- repo, deliberately not a history table (that's node_versions'/bi-temporal
-- versioning's job for node content) — "what does this repo's graph
-- currently think matters most."
CREATE TABLE IF NOT EXISTS repo_state (
    repo             TEXT PRIMARY KEY,
    updated_at       TIMESTAMPTZ NOT NULL DEFAULT now(),
    last_scan_id     BIGINT,
    top_gotcha_ids   TEXT NOT NULL,
    top_decision_ids TEXT NOT NULL
);

-- Documentation Viewer: a single upserted-in-place generated-doc-page
-- snapshot per repo, same shape as repo_state above. `content` is an
-- already-serialized `agentops_docgen::DocPage` JSON blob, written and read
-- as opaque text (see agentops-graph's GraphStore::save_doc_page doc
-- comment for why this crate never depends on that Rust type).
CREATE TABLE IF NOT EXISTS doc_pages (
    repo         TEXT PRIMARY KEY,
    generated_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    content      TEXT NOT NULL
);

-- Bi-temporal node versioning (Phase 2, 1.0 roadmap). node_id is
-- deliberately not a hard FK — history must survive the node's own
-- eventual pruning, same reasoning as scan_history_entries. TIMESTAMPTZ
-- matching edges.updated_at's existing convention; read back cast to text
-- via NODE_VERSIONS_COLUMNS in src/lib.rs, same pattern as EDGES_COLUMNS.
CREATE TABLE IF NOT EXISTS node_versions (
    id          BIGSERIAL PRIMARY KEY,
    node_id     BIGINT NOT NULL,
    content     TEXT,
    start_line  BIGINT,
    end_line    BIGINT,
    valid_from  TIMESTAMPTZ NOT NULL DEFAULT now(),
    valid_until TIMESTAMPTZ
);
CREATE INDEX IF NOT EXISTS idx_node_versions_node ON node_versions(node_id);

-- Cross-tool session correlation (Phase 3, 1.0 roadmap, Module 6). Not
-- scan-scoped — one row per notable write action, tagged with the
-- caller-supplied session_id.
CREATE TABLE IF NOT EXISTS session_events (
    id          BIGSERIAL PRIMARY KEY,
    repo        TEXT NOT NULL,
    session_id  TEXT NOT NULL,
    tool_name   TEXT NOT NULL,
    description TEXT NOT NULL,
    created_at  TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_session_events_repo_session ON session_events(repo, session_id);

-- Hybrid native task manager + Linear sync (Phase 3, 1.0 roadmap, Module
-- 7). external_source/external_id are both NULL for a native task; the
-- partial unique index only applies once external_source is set.
CREATE TABLE IF NOT EXISTS tasks (
    id              BIGSERIAL PRIMARY KEY,
    repo            TEXT NOT NULL,
    title           TEXT NOT NULL,
    description     TEXT,
    status          TEXT NOT NULL,
    priority        TEXT,
    assignee        TEXT,
    external_source TEXT,
    external_id     TEXT,
    session_id      TEXT,
    created_at      TIMESTAMPTZ NOT NULL DEFAULT now(),
    updated_at      TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_tasks_external ON tasks(external_source, external_id) WHERE external_source IS NOT NULL;
CREATE INDEX IF NOT EXISTS idx_tasks_repo ON tasks(repo);

CREATE TABLE IF NOT EXISTS task_links (
    task_id  BIGINT NOT NULL,
    node_id  BIGINT NOT NULL,
    relation TEXT NOT NULL
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_task_links_unique ON task_links(task_id, node_id, relation);

-- Lexical (BM25-equivalent) search signal (Phase 4, 1.0 roadmap) — the
-- Postgres mirror of SqliteGraphStore's FTS5 approach, same "database keeps
-- it in sync, not a Rust call site" reasoning: a generated `tsvector`
-- column plus a GIN index, so `ts_rank`-based lexical search stays current
-- automatically on every INSERT/UPDATE, with no separate write path (and
-- unlike SQLite's FTS5, Postgres's STORED GENERATED column handles the
-- pre-existing-row backfill for free — no separate backfill statement, no
-- risk of the self-referential-read corruption confirmed against SQLite's
-- FTS5 backfill, since a generated column is computed per-row by Postgres
-- itself, not populated by a second statement reading the same table).
ALTER TABLE nodes ADD COLUMN IF NOT EXISTS search_vector tsvector
    GENERATED ALWAYS AS (to_tsvector('english', coalesce(name, '') || ' ' || coalesce(content, ''))) STORED;
CREATE INDEX IF NOT EXISTS idx_nodes_search_vector ON nodes USING gin(search_vector);

-- Gotcha review workflow: triage state for a node (meaningful for Gotcha
-- kind, harmless/unused on others) -- same TEXT-column-with-a-constant
-- default shape as the SQLite migration for this same field.
-- Superseded within the same session by the curation columns below -- the
-- earlier `review_status` design modeled gotchas as bugs to close, which
-- is wrong (see the curation columns' own comment in agentops-graph).
ALTER TABLE nodes DROP COLUMN IF EXISTS review_status;
ALTER TABLE nodes ADD COLUMN IF NOT EXISTS curated BOOLEAN NOT NULL DEFAULT false;
ALTER TABLE nodes ADD COLUMN IF NOT EXISTS prominence TEXT NOT NULL DEFAULT 'full';
ALTER TABLE nodes ADD COLUMN IF NOT EXISTS curation_reason TEXT;

-- Milestone 3b revision 2 (ADR 0054): a memory's class and, for a temporal
-- one, its end date (UTC YYYY-MM-DD). Plain TEXT, like prominence, so
-- row_to_node reads them with no ::text cast; set only by set_memory_class.
ALTER TABLE nodes ADD COLUMN IF NOT EXISTS memory_class TEXT NOT NULL DEFAULT 'durable';
ALTER TABLE nodes ADD COLUMN IF NOT EXISTS class_until TEXT;
-- Milestone 4: the hosts a memory is tied to (a JSON list); NULL = everywhere.
ALTER TABLE nodes ADD COLUMN IF NOT EXISTS applies_to TEXT;
-- The class first shipped as "status"; it's "progress" now. Idempotent.
UPDATE nodes SET memory_class = 'progress' WHERE memory_class = 'status';
-- H1: who wrote each memory. NULL = not recorded yet; set only by
-- set_provenance, which fills NULLs and never overwrites.
ALTER TABLE nodes ADD COLUMN IF NOT EXISTS written_by_agent TEXT;
ALTER TABLE nodes ADD COLUMN IF NOT EXISTS written_in_session TEXT;
ALTER TABLE nodes ADD COLUMN IF NOT EXISTS origin TEXT;
CREATE INDEX IF NOT EXISTS idx_nodes_written_in_session ON nodes(repo, written_in_session);

-- Sticky-pin context: NodeProminence::Pinned is a free-TEXT value (no CHECK
-- constraint on this column, unlike kind/relation -- see the widening note
-- below), so it needs no schema change beyond this index. `nodes_pinned`
-- runs on every SessionStart and UserPromptSubmit hook invocation, so it
-- gets its own index rather than a full-table scan.
CREATE INDEX IF NOT EXISTS idx_nodes_repo_prominence ON nodes(repo, prominence);

-- Initiative 2 (CLS-inspired retrieval plan) adds NodeKind::DocSection and
-- EdgeRelation::Covers -- both CHECK constraints need widening. Widened
-- again for NodeKind::ToolOutput (session-wide hook-capture, Stream C of
-- the Context Mode gap-closing plan) -- same reasoning, no SQLite equivalent
-- exists to catch a missed widening here.
-- `nodes_kind_check`/`edges_relation_check` are Postgres's default
-- auto-generated names for the unnamed inline CHECKs in the original
-- `CREATE TABLE` statements above (`<table>_<column>_check`).
--
-- `edges_relation_check` had an earlier intermediate DROP/re-ADD here too
-- (widening 3 values -> 4, for `references`) -- **removed**, not just
-- superseded, because it's actively dangerous to leave in a file that gets
-- fully replayed via `batch_execute(SCHEMA)` on every single
-- `PostgresGraphStore::connect()` call, not just once at first deploy. As
-- soon as real `covers`-relation data exists (any repo with a
-- `NodeKind::DocSection`), replaying that intermediate 4-value `ADD
-- CONSTRAINT` re-validates every existing row against a list that no
-- longer includes a value real rows now have, and fails outright --
-- aborting the whole batch before ever reaching this final, correct
-- statement. Caught live: every `/mcp` tool call against a populated
-- Postgres-backed repo failed with "check constraint \"edges_relation_check\"
-- ... is violated by some row", opening a fresh `PostgresGraphStore`
-- (and therefore replaying this whole file) on every single call. The
-- general lesson, not just this one constraint: a schema file replayed on
-- every connection must only ever contain the *current target* shape for
-- anything that isn't naturally idempotent against real data (unlike
-- `ADD COLUMN IF NOT EXISTS`/`CREATE TABLE IF NOT EXISTS`, a `DROP
-- CONSTRAINT` + narrower re-`ADD` pair is not safe to keep around once
-- superseded) -- never a full literal migration history.
ALTER TABLE nodes DROP CONSTRAINT IF EXISTS nodes_kind_check;
ALTER TABLE nodes ADD CONSTRAINT nodes_kind_check CHECK (kind IN ('symbol', 'file', 'gotcha', 'decision', 'definition', 'note', 'doc_section', 'tool_output'));

ALTER TABLE edges DROP CONSTRAINT IF EXISTS edges_relation_check;
ALTER TABLE edges ADD CONSTRAINT edges_relation_check CHECK (relation IN ('depends_on', 'documents', 'affects', 'references', 'covers', 'similar_to'));

-- Initiative 3 (CLS-inspired retrieval plan) added Node.last_touched_at on
-- the SQLite backend only, deliberately not here: `nodes` queries in
-- src/lib.rs are almost all `SELECT *` (unlike `edges`, which already has a
-- dedicated `EDGES_COLUMNS` constant with a `::text` cast for exactly this
-- reason) -- wiring this column in properly means replacing every one of
-- those `SELECT *` call sites with an explicit, `::text`-cast column list,
-- a wide change with no live Postgres instance reachable in the session
-- that added it to verify against. `Node.last_touched_at` is `Option<String>`
-- specifically so `PostgresGraphStore` can return `None` (recency ranking
-- becomes a no-op there, not a crash) until this is done properly.


-- Postgres pool/batching plan, Phase 2: formalizes the natural-key identity
-- rule `find_node`'s `IS`-based match already enforces in Rust, at the
-- schema level -- enables `upsert_nodes_batch`'s `ON CONFLICT`-based bulk
-- upsert (see `PostgresGraphStore`'s batch overrides). A unique *index*, not
-- a named `CONSTRAINT` -- `CREATE UNIQUE INDEX IF NOT EXISTS` is safely
-- replayable on every connection the way a named constraint's `ADD
-- CONSTRAINT` (with no `IF NOT EXISTS` form in Postgres) is not, matching
-- this file's own replay-safety discipline documented above. `ON CONFLICT`
-- can target a unique index exactly the same way it targets a named
-- constraint. Confirmed safe against live production data before adding
-- this: `SELECT repo, kind, COALESCE(path,''), COALESCE(name,''),
-- COALESCE(container,''), COUNT(*) FROM nodes GROUP BY 1,2,3,4,5 HAVING
-- COUNT(*) > 1` returned zero rows against a real production database
-- (every current write path -- docgen's DocSection creation, the notes
-- vault's Note ingestion -- always sets a unique non-null synthetic `path`).
CREATE UNIQUE INDEX IF NOT EXISTS idx_nodes_natural_key
    ON nodes (repo, kind, COALESCE(path, ''), COALESCE(name, ''), COALESCE(container, ''));

-- Postgres pool/batching plan, Phase 3: two indexes the query patterns
-- above were missing. `node_versions`'s existing `idx_node_versions_node`
-- covers `node_history` (every version for a node), but `node_as_of`'s
-- "current open version" comparison (`valid_until IS NULL`) and
-- `close_node_version`/`snapshot_node_version`'s own `WHERE node_id = $1
-- AND valid_until IS NULL` updates had no index narrowing to just the
-- (usually single) open row -- a partial index matching that exact
-- predicate keeps those lookups cheap regardless of how many closed
-- historical versions a long-lived node accumulates. `task_links` had no
-- index on `node_id` at all -- `task_links` itself is only ever queried by
-- `task_id` (see `idx_task_links_unique`'s leading column) today, but
-- nothing in the schema stopped a future node-centric query ("which tasks
-- reference this node") from becoming a full scan.
CREATE INDEX IF NOT EXISTS idx_node_versions_node_current ON node_versions(node_id) WHERE valid_until IS NULL;
CREATE INDEX IF NOT EXISTS idx_task_links_node ON task_links(node_id);

-- Usage & knowledge-reuse tracking (Phase 5, 1.0 roadmap, Module 8).
-- node_id is deliberately not a hard FK, same reasoning as node_versions
-- above -- the referenced node may later be pruned. event_kind
-- distinguishes a knowledge "hit" (list_gotchas/get_symbol/related_context/
-- semantic_search returning a real result) from every pre-existing
-- write-tool "activity" row, without parsing description.
ALTER TABLE session_events ADD COLUMN IF NOT EXISTS node_id BIGINT;
ALTER TABLE session_events ADD COLUMN IF NOT EXISTS event_kind TEXT NOT NULL DEFAULT 'activity';
CREATE INDEX IF NOT EXISTS idx_session_events_repo_kind ON session_events(repo, event_kind);
-- Milestone 3b: the subagent an event came from; NULL for the main session.
ALTER TABLE session_events ADD COLUMN IF NOT EXISTS agent_id TEXT;

-- Per-session token/cost usage (Phase 5, 1.0 roadmap, Module 8), sourced
-- from `agentops-cli usage sync` parsing a local Claude Code JSONL
-- transcript -- not derived from any MCP tool call. One row per (repo,
-- session_id, model); re-syncing a still-growing session file upserts via
-- idx_session_usage_unique rather than double-counting.
CREATE TABLE IF NOT EXISTS session_usage (
    id                  BIGSERIAL PRIMARY KEY,
    repo                TEXT NOT NULL,
    session_id          TEXT NOT NULL,
    model               TEXT NOT NULL,
    input_tokens        BIGINT NOT NULL DEFAULT 0,
    output_tokens       BIGINT NOT NULL DEFAULT 0,
    cache_read_tokens   BIGINT NOT NULL DEFAULT 0,
    cache_write_tokens  BIGINT NOT NULL DEFAULT 0,
    cost_estimate_usd   DOUBLE PRECISION NOT NULL DEFAULT 0.0,
    session_started_at  TIMESTAMPTZ NOT NULL,
    session_ended_at    TIMESTAMPTZ NOT NULL,
    recorded_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_session_usage_unique ON session_usage(repo, session_id, model);
CREATE INDEX IF NOT EXISTS idx_session_usage_repo_time ON session_usage(repo, session_started_at);
-- Peak single-request context size for the bucket (see NewSessionUsage).
ALTER TABLE session_usage ADD COLUMN IF NOT EXISTS peak_context_tokens BIGINT NOT NULL DEFAULT 0;

-- AgentOps' own LLM spend ledger (agentops_graph::NewLlmUsage): one row per
-- call, failures included -- deliberately no unique index (a unique key on
-- operation/provider/model would reject every repeat call). Structural
-- mirror of SqliteGraphStore's llm_usage migration step.
CREATE TABLE IF NOT EXISTS llm_usage (
    id                  BIGSERIAL PRIMARY KEY,
    repo                TEXT NOT NULL,
    operation           TEXT NOT NULL,
    provider            TEXT NOT NULL,
    model               TEXT NOT NULL,
    input_tokens        BIGINT NOT NULL DEFAULT 0,
    output_tokens       BIGINT NOT NULL DEFAULT 0,
    cost_estimate_usd   DOUBLE PRECISION,
    latency_ms          BIGINT NOT NULL DEFAULT 0,
    success             BOOLEAN NOT NULL,
    error_kind          TEXT,
    recorded_at         TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE INDEX IF NOT EXISTS idx_llm_usage_repo_time ON llm_usage(repo, recorded_at);

-- Per-session token breakdown (agentops_graph::NewSessionReport): where a
-- session's re-read tokens went, from `agentops-cli usage report` (source
-- 'transcript', exact) or the report_usage MCP tool (source 'agent',
-- estimated). categories/resets are JSON in TEXT, like repo_state's id
-- lists. One row per (repo, session_id).
CREATE TABLE IF NOT EXISTS session_report (
    id                    BIGSERIAL PRIMARY KEY,
    repo                  TEXT NOT NULL,
    session_id            TEXT NOT NULL,
    source                TEXT NOT NULL,
    agent                 TEXT NOT NULL,
    calls                 BIGINT NOT NULL DEFAULT 0,
    tasks                 BIGINT NOT NULL DEFAULT 0,
    baseline_tokens       BIGINT NOT NULL DEFAULT 0,
    peak_context          BIGINT NOT NULL DEFAULT 0,
    total_context_tokens  BIGINT NOT NULL DEFAULT 0,
    output_tokens         BIGINT NOT NULL DEFAULT 0,
    compactions           BIGINT NOT NULL DEFAULT 0,
    categories_json       TEXT NOT NULL,
    resets_json           TEXT NOT NULL,
    recorded_at           TIMESTAMPTZ NOT NULL DEFAULT now()
);
CREATE UNIQUE INDEX IF NOT EXISTS idx_session_report_unique ON session_report(repo, session_id);

-- Milestone 4 (F71): which memories each context of a session has been
-- shown, one row each, so parallel hooks claim with ON CONFLICT DO NOTHING
-- instead of re-reading session_events. shown_at is TEXT, as Node's
-- timestamps are (no TIMESTAMPTZ-to-String mapping needed).
CREATE TABLE IF NOT EXISTS recall_shown (
    repo       TEXT NOT NULL,
    session_id TEXT NOT NULL,
    context    TEXT NOT NULL,
    node_id    BIGINT NOT NULL,
    source     TEXT NOT NULL,
    shown_at   TEXT NOT NULL DEFAULT (now()::text),
    PRIMARY KEY (repo, session_id, context, node_id)
);

-- Milestone 4 (ADR 0056): consolidation proposals, unapplied until a person
-- accepts. Rejected rows stay, with a digest of their sources' text, so the
-- same unchanged sources aren't proposed again.
CREATE TABLE IF NOT EXISTS consolidation_proposals (
    repo           TEXT NOT NULL,
    proposal_id    BIGINT NOT NULL,
    source_ids     TEXT NOT NULL,
    sources_digest TEXT NOT NULL,
    state          TEXT NOT NULL CHECK (state IN ('proposed', 'accepted', 'rejected')),
    created_at     TEXT NOT NULL DEFAULT (now()::text),
    PRIMARY KEY (repo, proposal_id)
);

-- Milestone 5: "not worth" verdicts, keyed on the candidate (`m<a>-<b>`,
-- `d<id>-...`) with the sources' digest, so an unchanged candidate isn't
-- judged again (gotcha 387533).
CREATE TABLE IF NOT EXISTS consolidation_not_worth (
    repo           TEXT NOT NULL,
    candidate_id   TEXT NOT NULL,
    sources_digest TEXT NOT NULL,
    created_at     TEXT NOT NULL DEFAULT (now()::text),
    PRIMARY KEY (repo, candidate_id)
);

-- H3: hook events' idempotency keys, so a retried POST runs once. Pruned
-- after a day; never migrated. CREATE only (gotcha 382829: no ALTER here).
CREATE TABLE IF NOT EXISTS hook_replies (
    repo       TEXT NOT NULL,
    event_id   TEXT NOT NULL,
    state      TEXT NOT NULL CHECK (state IN ('pending', 'done')),
    output     TEXT,
    created_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (repo, event_id)
);

-- H4: sessions handed to another agent. `receipt_id` is the guide's node,
-- a soft reference. Migrated with ids remapped. CREATE only (gotcha 382829).
CREATE TABLE IF NOT EXISTS session_handoffs (
    repo         TEXT NOT NULL,
    receipt_id   BIGINT NOT NULL,
    from_session TEXT NOT NULL,
    from_agent   TEXT NOT NULL,
    to_agent     TEXT NOT NULL,
    to_session   TEXT,
    content_hash TEXT NOT NULL,
    reason       TEXT,
    llm_fields   BOOLEAN NOT NULL DEFAULT false,
    created_at   TIMESTAMPTZ NOT NULL DEFAULT now(),
    cancelled_at TIMESTAMPTZ,
    "trigger"    TEXT,
    PRIMARY KEY (repo, receipt_id)
);
-- H5a: an older table gains "trigger" once. The check runs the ALTER only
-- when the column is missing, so a replay takes no exclusive lock (gotcha
-- 382829). NULL reads as manual.
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = 'session_handoffs' AND column_name = 'trigger') THEN
        ALTER TABLE session_handoffs ADD COLUMN "trigger" TEXT;
    END IF;
END
$$;
CREATE INDEX IF NOT EXISTS idx_session_handoffs_from ON session_handoffs(repo, from_session);
CREATE INDEX IF NOT EXISTS idx_session_handoffs_to ON session_handoffs(repo, to_session);

-- H6: where a repo is in its life; no row means active.
CREATE TABLE IF NOT EXISTS repo_lifecycle (
    repo TEXT PRIMARY KEY,
    state TEXT NOT NULL,
    changed_at TIMESTAMPTZ NOT NULL DEFAULT now(),
    reason TEXT,
    dismissed_at TIMESTAMPTZ
);

-- H8d: full-text search over session events (search_session_events). An
-- expression index, not a generated column like nodes.search_vector:
-- adding a STORED column would rewrite this large table under an
-- exclusive lock. Queries must use the same expression to hit it.
CREATE INDEX IF NOT EXISTS idx_session_events_fts ON session_events USING gin(to_tsvector('english', description));

-- H8e: when each snippet was last saved, installed or checked, by name in
-- the personal repo. Cleared by wipe_repo, copied by migrate-graph.
CREATE TABLE IF NOT EXISTS snippet_use (
    repo TEXT NOT NULL,
    name TEXT NOT NULL,
    last_saved_at TIMESTAMPTZ,
    last_installed_at TIMESTAMPTZ,
    last_checked_at TIMESTAMPTZ,
    installed_from_repo TEXT,
    PRIMARY KEY (repo, name)
);

-- Code review R1: a person's reaction to each finding, by fingerprint.
-- Cleared by wipe_repo, copied by migrate-graph.
CREATE TABLE IF NOT EXISTS review_findings (
    repo        TEXT NOT NULL,
    fingerprint TEXT NOT NULL,
    category    TEXT NOT NULL DEFAULT '',
    state       TEXT NOT NULL CHECK (state IN ('accepted', 'dismissed', 'resolved')),
    reason      TEXT,
    updated_at  TIMESTAMPTZ NOT NULL DEFAULT now(),
    PRIMARY KEY (repo, fingerprint)
);

-- When each node was first inserted (memory ages, dated review replays).
-- Existing rows stay NULL (unknown); new ones take the default. Read via
-- created_at::text, never through SELECT * (gotcha 53953).
ALTER TABLE nodes ADD COLUMN IF NOT EXISTS created_at TIMESTAMPTZ;
ALTER TABLE nodes ALTER COLUMN created_at SET DEFAULT now();

-- Plans (Super plan mode, ADR 0060): soft-keyed like session_handoffs,
-- times in unix seconds (no ::text casts). A milestone is approved while
-- approved_rev equals rev. Cleared by wipe_repo, copied by migrate-graph.
-- The indexes are created in DO blocks, not CREATE INDEX IF NOT EXISTS:
-- that takes a ShareLock on the table before checking, held to the end of
-- connect's one-transaction schema batch, and deadlocked against tests
-- writing plan rows (CI 2026-12-17; gotcha 382829's class).
CREATE TABLE IF NOT EXISTS plans (
    id BIGSERIAL PRIMARY KEY,
    repo TEXT NOT NULL,
    title TEXT NOT NULL,
    goal TEXT NOT NULL DEFAULT '',
    decided TEXT NOT NULL DEFAULT '[]',
    created_session TEXT,
    created_at BIGINT NOT NULL,
    updated_at BIGINT NOT NULL
);
DO $$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_indexes WHERE schemaname = current_schema() AND indexname = 'idx_plans_repo') THEN CREATE INDEX idx_plans_repo ON plans(repo); END IF; END $$;
CREATE TABLE IF NOT EXISTS plan_milestones (
    id BIGSERIAL PRIMARY KEY,
    repo TEXT NOT NULL,
    plan_id BIGINT NOT NULL,
    position BIGINT NOT NULL,
    title TEXT NOT NULL,
    goal TEXT NOT NULL DEFAULT '',
    rev BIGINT NOT NULL DEFAULT 1,
    approved_rev BIGINT,
    approved_at BIGINT,
    approved_by TEXT,
    approved_session TEXT
);
DO $$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_indexes WHERE schemaname = current_schema() AND indexname = 'idx_plan_milestones_plan') THEN CREATE INDEX idx_plan_milestones_plan ON plan_milestones(plan_id); END IF; END $$;
CREATE TABLE IF NOT EXISTS plan_phases (
    id BIGSERIAL PRIMARY KEY,
    repo TEXT NOT NULL,
    milestone_id BIGINT NOT NULL,
    position BIGINT NOT NULL,
    title TEXT NOT NULL,
    contract TEXT NOT NULL,
    status TEXT NOT NULL DEFAULT 'pending',
    result TEXT,
    updated_at BIGINT NOT NULL
);
DO $$ BEGIN IF NOT EXISTS (SELECT 1 FROM pg_indexes WHERE schemaname = current_schema() AND indexname = 'idx_plan_phases_milestone') THEN CREATE INDEX idx_plan_phases_milestone ON plan_phases(milestone_id); END IF; END $$;
-- SPM2 2.2 (ADR 0061): a phase's git refs, added once. Each ALTER runs only
-- when its column is missing, so a replay takes no exclusive lock (gotcha
-- 382829), as session_handoffs' "trigger" does.
DO $$
BEGIN
    IF NOT EXISTS (SELECT 1 FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = 'plan_phases' AND column_name = 'base_sha') THEN
        ALTER TABLE plan_phases ADD COLUMN base_sha TEXT;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = 'plan_phases' AND column_name = 'merge_approved_sha') THEN
        ALTER TABLE plan_phases ADD COLUMN merge_approved_sha TEXT;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = 'plan_phases' AND column_name = 'merge_approved_by') THEN
        ALTER TABLE plan_phases ADD COLUMN merge_approved_by TEXT;
    END IF;
    IF NOT EXISTS (SELECT 1 FROM information_schema.columns WHERE table_schema = current_schema() AND table_name = 'plan_phases' AND column_name = 'merged_sha') THEN
        ALTER TABLE plan_phases ADD COLUMN merged_sha TEXT;
    END IF;
END
$$;
CREATE TABLE IF NOT EXISTS plan_links (
    repo TEXT NOT NULL,
    plan_id BIGINT NOT NULL,
    node_id BIGINT NOT NULL,
    relation TEXT NOT NULL,
    UNIQUE (plan_id, node_id, relation)
);
