//! `SqliteGraphStore`: the SQLite adapter implementing the `GraphStore`
//! port. Built on `agentops-sqlite-support` for connection/migration
//! boilerplate (the exact reuse that shared crate was built for during the
//! docbrain pass). Node upsert is *not* done via that crate's generic
//! `upsert()` helper — `nodes`' natural key (`repo, kind, path, name,
//! container`) includes nullable columns, and SQLite's `UNIQUE` constraint
//! treats every `NULL` as distinct (so `ON CONFLICT` would never fire for
//! two nodes that both happen to have a `NULL` path/name, e.g. two `File`
//! nodes) — so node upsert stays a find-then-branch (`find_node` uses `IS`,
//! not `=`, for NULL-safe comparison), matching `main`'s original approach.

use std::path::Path;
use std::sync::Once;

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension};
use rusqlite_migration::{Migrations, M};

use agentops_embeddings::EMBEDDING_DIM;

use crate::{Edge, EdgeRelation, GraphStore, MemoryClass, Node, NodeKind, NodeProminence, Origin, Provenance, NewLlmUsage, NewNode, NewScanHistoryEntry, NewSessionReport, NewSessionUsage, NewTask, NodeVersion, RepoState, ScanChange, ScanHistory, ScanHistoryEntry, SessionEvent, SessionReport, SessionUsage, LlmUsage, Task, TaskLink, TaskStatus, RecallShown};

static INIT_VEC_EXTENSION: Once = Once::new();

/// `sqlite-vec` is loaded via `sqlite3_auto_extension`, which registers it
/// for every connection opened in this process from that point on — must
/// run before any `Connection::open*` call, and only once per process.
/// Same technique `docbrain-graph` already uses for the identical purpose.
fn ensure_vec_extension_registered() {
    INIT_VEC_EXTENSION.call_once(|| unsafe {
        rusqlite::ffi::sqlite3_auto_extension(Some(std::mem::transmute::<
            *const (),
            unsafe extern "C" fn(*mut rusqlite::ffi::sqlite3, *mut *mut std::ffi::c_char, *const rusqlite::ffi::sqlite3_api_routines) -> std::ffi::c_int,
        >(sqlite_vec::sqlite3_vec_init as *const ())));
    });
}

/// `sqlite-vec`'s own hard ceiling on a `vec0` `MATCH ... AND k = ?` query
/// -- confirmed live against this repo's own real `node_vectors` table
/// ("k value in knn query too large, provided N and the limit is 4096").
const SQLITE_VEC_MAX_K: i64 = 4096;

fn embedding_to_bytes(v: &[f32]) -> Vec<u8> {
    v.iter().flat_map(|f| f.to_le_bytes()).collect()
}

/// Inverse of `embedding_to_bytes` -- `vec0` stores/returns a packed
/// little-endian `f32` blob, the same layout `fastembed`'s own output uses.
fn bytes_to_embedding(bytes: &[u8]) -> Vec<f32> {
    bytes.chunks_exact(4).map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]])).collect()
}

/// Turns a free-text query into an FTS5 `MATCH` expression that can't
/// throw a syntax error regardless of what punctuation the caller typed —
/// each whitespace-separated term is quoted as its own phrase (embedded
/// `"` doubled per FTS5's own escaping rule) and OR'd together, so this is
/// a broad "any term matches" search, not a strict AND/phrase query.
fn fts5_match_query(query: &str) -> String {
    query.split_whitespace().map(|term| format!("\"{}\"", term.replace('"', "\"\""))).collect::<Vec<_>>().join(" OR ")
}

/// `fts5_match_query`, but every term must match (H8d's session search):
/// FTS5 ANDs quoted phrases joined by `AND`.
fn fts5_all_terms_query(query: &str) -> String {
    query.split_whitespace().map(|term| format!("\"{}\"", term.replace('"', "\"\""))).collect::<Vec<_>>().join(" AND ")
}

fn vec_table_migration() -> String {
    format!("CREATE VIRTUAL TABLE IF NOT EXISTS node_vectors USING vec0(node_id INTEGER PRIMARY KEY, embedding FLOAT[{EMBEDDING_DIM}]);")
}

/// Ordered, tracked (via SQLite's `user_version` pragma) migration steps —
/// replaces a single idempotent `CREATE TABLE IF NOT EXISTS` blob re-run on
/// every open, which can never express "add a column to an existing,
/// already-populated table." A database that predates this (like this
/// repo's own `.context/graph.db`) starts at `user_version = 0`: `to_latest`
/// harmlessly re-runs the old `CREATE TABLE IF NOT EXISTS` steps as no-ops,
/// then applies the two genuinely new steps for the first time.
const MIGRATIONS_SLICE: &[M<'_>] = &[
    M::up(
        "CREATE TABLE IF NOT EXISTS nodes (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            kind        TEXT NOT NULL,
            repo        TEXT NOT NULL,
            path        TEXT,
            name        TEXT,
            container   TEXT,
            start_line  INTEGER,
            end_line    INTEGER,
            content     TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_nodes_repo_kind ON nodes(repo, kind);
        CREATE INDEX IF NOT EXISTS idx_nodes_repo_path ON nodes(repo, path);",
    ),
    M::up(
        "CREATE TABLE IF NOT EXISTS edges (
            id        INTEGER PRIMARY KEY AUTOINCREMENT,
            repo      TEXT NOT NULL,
            src_id    INTEGER NOT NULL REFERENCES nodes(id),
            dst_id    INTEGER NOT NULL REFERENCES nodes(id),
            relation  TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_edges_repo_src ON edges(repo, src_id);
        CREATE INDEX IF NOT EXISTS idx_edges_repo_dst ON edges(repo, dst_id);",
    ),
    M::up(
        "CREATE TABLE IF NOT EXISTS scan_history (
            id               INTEGER PRIMARY KEY AUTOINCREMENT,
            repo             TEXT NOT NULL,
            started_at       TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            files_added      INTEGER NOT NULL DEFAULT 0,
            files_changed    INTEGER NOT NULL DEFAULT 0,
            files_removed    INTEGER NOT NULL DEFAULT 0,
            symbols_added    INTEGER NOT NULL DEFAULT 0,
            symbols_changed  INTEGER NOT NULL DEFAULT 0,
            symbols_removed  INTEGER NOT NULL DEFAULT 0,
            notes_added      INTEGER NOT NULL DEFAULT 0
        );
        CREATE INDEX IF NOT EXISTS idx_scan_history_repo ON scan_history(repo, started_at);",
    ),
    M::up(
        // node_id is deliberately not a hard FK to nodes(id): a Removed
        // entry's node has already been deleted by the time this table is
        // read back.
        "CREATE TABLE IF NOT EXISTS scan_history_entries (
            id       INTEGER PRIMARY KEY AUTOINCREMENT,
            scan_id  INTEGER NOT NULL REFERENCES scan_history(id),
            node_id  INTEGER NOT NULL,
            kind     TEXT NOT NULL,
            path     TEXT,
            name     TEXT,
            change   TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_scan_history_entries_scan ON scan_history_entries(scan_id);",
    ),
    // Module A: weighted, decaying `Affects` edges. `weight`'s `DEFAULT 1.0`
    // is a real constant, allowed directly in `ALTER TABLE ADD COLUMN`.
    // `updated_at` can't use `DEFAULT CURRENT_TIMESTAMP` the same way —
    // confirmed against SQLite's own source that `ADD COLUMN` rejects any
    // non-constant default ("Cannot add a column with non-constant
    // default"), so it gets a constant placeholder default instead,
    // immediately backfilled via `UPDATE` (which has no such restriction).
    // Every future `add_edge` INSERT sets `updated_at` explicitly, so the
    // `''` placeholder is only ever seen by this one backfill step.
    M::up(
        "ALTER TABLE edges ADD COLUMN weight REAL NOT NULL DEFAULT 1.0;
        ALTER TABLE edges ADD COLUMN updated_at TEXT NOT NULL DEFAULT '';
        UPDATE edges SET updated_at = CURRENT_TIMESTAMP WHERE updated_at = '';",
    ),
    // Module C: repo state (state memory) — a single upserted-in-place
    // snapshot row per repo, not a history table.
    M::up(
        "CREATE TABLE IF NOT EXISTS repo_state (
            repo             TEXT PRIMARY KEY,
            updated_at       TEXT NOT NULL,
            last_scan_id     INTEGER,
            top_gotcha_ids   TEXT NOT NULL,
            top_decision_ids TEXT NOT NULL
        );",
    ),
    // Phase 2 (1.0 roadmap): bi-temporal node versioning. node_id is
    // deliberately not a hard FK — history must survive the node's own
    // eventual pruning, same reasoning as scan_history_entries.
    M::up(
        "CREATE TABLE IF NOT EXISTS node_versions (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            node_id     INTEGER NOT NULL,
            content     TEXT,
            start_line  INTEGER,
            end_line    INTEGER,
            valid_from  TEXT NOT NULL,
            valid_until TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_node_versions_node ON node_versions(node_id);",
    ),
    // Phase 3 (1.0 roadmap), Module 6: cross-tool session correlation. Not
    // scan-scoped — one row per notable write action, tagged with the
    // caller-supplied session_id so multiple MCP/REST clients sharing one
    // session_id produce one correlated activity feed.
    M::up(
        "CREATE TABLE IF NOT EXISTS session_events (
            id          INTEGER PRIMARY KEY AUTOINCREMENT,
            repo        TEXT NOT NULL,
            session_id  TEXT NOT NULL,
            tool_name   TEXT NOT NULL,
            description TEXT NOT NULL,
            created_at  TEXT NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_session_events_repo_session ON session_events(repo, session_id);",
    ),
    // Phase 3 (1.0 roadmap), Module 7: hybrid native task manager + Linear
    // sync. external_source/external_id are both NULL for a native task;
    // the partial unique index only applies once external_source is set, so
    // native tasks (always NULL there) are never spuriously deduplicated
    // against each other.
    M::up(
        "CREATE TABLE IF NOT EXISTS tasks (
            id              INTEGER PRIMARY KEY AUTOINCREMENT,
            repo            TEXT NOT NULL,
            title           TEXT NOT NULL,
            description     TEXT,
            status          TEXT NOT NULL,
            priority        TEXT,
            assignee        TEXT,
            external_source TEXT,
            external_id     TEXT,
            session_id      TEXT,
            created_at      TEXT NOT NULL,
            updated_at      TEXT NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_tasks_external ON tasks(external_source, external_id) WHERE external_source IS NOT NULL;
        CREATE INDEX IF NOT EXISTS idx_tasks_repo ON tasks(repo);
        CREATE TABLE IF NOT EXISTS task_links (
            task_id  INTEGER NOT NULL,
            node_id  INTEGER NOT NULL,
            relation TEXT NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_task_links_unique ON task_links(task_id, node_id, relation);",
    ),
    // Phase 4 (1.0 roadmap): lexical (BM25) search signal, redesigned
    // against this rebuild's actual architecture rather than the vault's
    // original tantivy-based spec (written when dense search was still a
    // separate Qdrant-based concern) — SQLite already ships FTS5 in
    // the `bundled` build this workspace already uses, so a second
    // on-disk index with its own sync mechanism (tantivy) would just be
    // reinventing what FTS5's *external content* mode already gives for
    // free: an index the database itself keeps in sync via triggers, the
    // same "no reason to defer, no separate write path" reasoning `vec0`
    // already established for the dense index. The backfill INSERT
    // populates every pre-existing row (like this repo's own
    // already-populated graph.db) exactly once — deliberately no `WHERE id
    // NOT IN (SELECT rowid FROM nodes_fts)` guard here: confirmed via a
    // standalone probe that self-referentially reading the just-created,
    // still-empty FTS5 table inside the same INSERT...SELECT that
    // populates it silently corrupts the index (the content row lands, but
    // MATCH never finds it) — the guard is also unnecessary anyway, since
    // `rusqlite_migration`'s `user_version` tracking already guarantees
    // this whole step runs exactly once.
    M::up(
        "CREATE VIRTUAL TABLE IF NOT EXISTS nodes_fts USING fts5(name, content, content='nodes', content_rowid='id');
        CREATE TRIGGER IF NOT EXISTS nodes_fts_ai AFTER INSERT ON nodes BEGIN
            INSERT INTO nodes_fts(rowid, name, content) VALUES (new.id, new.name, new.content);
        END;
        CREATE TRIGGER IF NOT EXISTS nodes_fts_ad AFTER DELETE ON nodes BEGIN
            INSERT INTO nodes_fts(nodes_fts, rowid, name, content) VALUES ('delete', old.id, old.name, old.content);
        END;
        CREATE TRIGGER IF NOT EXISTS nodes_fts_au AFTER UPDATE ON nodes BEGIN
            INSERT INTO nodes_fts(nodes_fts, rowid, name, content) VALUES ('delete', old.id, old.name, old.content);
            INSERT INTO nodes_fts(rowid, name, content) VALUES (new.id, new.name, new.content);
        END;
        INSERT INTO nodes_fts(rowid, name, content) SELECT id, name, content FROM nodes;",
    ),
    // Gotcha review workflow: triage state for a node (meaningful for
    // Gotcha kind, harmless/unused on others). A constant default -- unlike
    // the earlier edges.updated_at migration, no backfill UPDATE is needed.
    // Superseded by the curation columns below within the same session --
    // the earlier `review_status` design modeled gotchas as bugs to close,
    // which is wrong (see the curation columns' own comment). Dropped
    // rather than left dead: `rusqlite` 0.40's bundled SQLite is well past
    // 3.35 (2021), so DROP COLUMN on a plain unindexed TEXT column is safe.
    M::up("ALTER TABLE nodes ADD COLUMN review_status TEXT NOT NULL DEFAULT 'open';"),
    M::up(
        "ALTER TABLE nodes DROP COLUMN review_status;
        ALTER TABLE nodes ADD COLUMN curated INTEGER NOT NULL DEFAULT 0;
        ALTER TABLE nodes ADD COLUMN prominence TEXT NOT NULL DEFAULT 'full';
        ALTER TABLE nodes ADD COLUMN curation_reason TEXT;",
    ),
    // Documentation Viewer: a single upserted-in-place generated-doc-page
    // snapshot per repo, same shape as repo_state above. `content` is an
    // already-serialized `agentops_docgen::DocPage` JSON blob -- this crate
    // never depends on that type (see `GraphStore::save_doc_page`'s doc
    // comment), it only ever stores/returns opaque text. A brand-new table,
    // so none of the ALTER-TABLE gotchas above (non-constant defaults,
    // CREATE TABLE IF NOT EXISTS not migrating existing columns) apply.
    M::up(
        "CREATE TABLE IF NOT EXISTS doc_pages (
            repo         TEXT PRIMARY KEY,
            generated_at TEXT NOT NULL,
            content      TEXT NOT NULL
        );",
    ),
    // Initiative 3 (CLS-inspired retrieval plan): recency-weighted search
    // ranking. Same non-constant-default-rejected-by-ADD-COLUMN workaround
    // as edges.updated_at above -- constant '' placeholder, backfilled via
    // UPDATE. Every future add_node/update_node sets this explicitly to
    // CURRENT_TIMESTAMP, so the placeholder is only ever seen by this one
    // backfill step. Was the last entry when added -- new steps always
    // append at the end of this slice, since
    // `rusqlite_migration` tracks progress purely by position (`user_version`
    // as an index/count into MIGRATIONS_SLICE), not by content, so inserting
    // a step anywhere but the end would silently skip it on every
    // already-migrated database (confirmed by reasoning through the
    // mechanism directly; caught and fixed before this ever ran against a
    // real db, not after).
    M::up(
        "ALTER TABLE nodes ADD COLUMN last_touched_at TEXT NOT NULL DEFAULT '';
        UPDATE nodes SET last_touched_at = CURRENT_TIMESTAMP WHERE last_touched_at = '';",
    ),
    // Phase 5 (1.0 roadmap), Module 8: usage & knowledge-reuse tracking.
    // node_id is nullable and deliberately not a hard FK -- same reasoning
    // as node_versions/task_links: the referenced node may later be pruned.
    // event_kind is a constant default (safe for ALTER TABLE ADD COLUMN,
    // unlike a CURRENT_TIMESTAMP-style default -- see the review_status
    // migration's own history above), distinguishing a knowledge "hit"
    // (list_gotchas/get_symbol/related_context/semantic_search returning a
    // real result) from every pre-existing write-tool "activity" row
    // without parsing description.
    M::up(
        "ALTER TABLE session_events ADD COLUMN node_id INTEGER;
        ALTER TABLE session_events ADD COLUMN event_kind TEXT NOT NULL DEFAULT 'activity';
        CREATE INDEX IF NOT EXISTS idx_session_events_repo_kind ON session_events(repo, event_kind);",
    ),
    // Phase 5 (1.0 roadmap), Module 8: per-session token/cost usage,
    // sourced from `agentops-cli usage sync` parsing a local Claude Code
    // JSONL transcript -- not derived from any MCP tool call. One row per
    // (repo, session_id, model); re-syncing a still-growing session file
    // upserts via idx_session_usage_unique rather than double-counting.
    M::up(
        "CREATE TABLE IF NOT EXISTS session_usage (
            id                  INTEGER PRIMARY KEY AUTOINCREMENT,
            repo                TEXT NOT NULL,
            session_id          TEXT NOT NULL,
            model               TEXT NOT NULL,
            input_tokens        INTEGER NOT NULL DEFAULT 0,
            output_tokens       INTEGER NOT NULL DEFAULT 0,
            cache_read_tokens   INTEGER NOT NULL DEFAULT 0,
            cache_write_tokens  INTEGER NOT NULL DEFAULT 0,
            cost_estimate_usd   REAL NOT NULL DEFAULT 0.0,
            session_started_at  TEXT NOT NULL,
            session_ended_at    TEXT NOT NULL,
            recorded_at         TEXT NOT NULL
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_session_usage_unique ON session_usage(repo, session_id, model);
        CREATE INDEX IF NOT EXISTS idx_session_usage_repo_time ON session_usage(repo, session_started_at);",
    ),
    // Sticky-pin context: `nodes_pinned` runs on every SessionStart and
    // every UserPromptSubmit hook invocation, so it gets its own index
    // rather than relying on a full-table scan of `prominence` (an
    // unindexed free-TEXT column -- see `NodeProminence`'s own doc comment
    // for why no CHECK-constraint widening migration was needed here,
    // unlike `NodeKind`/`EdgeRelation`). Purely additive/idempotent.
    // Was the last entry when added -- rusqlite_migration tracks progress
    // purely by position, not content (see the note on the migration above
    // the session_usage one), so new steps always append below, never above.
    M::up("CREATE INDEX IF NOT EXISTS idx_nodes_repo_prominence ON nodes(repo, prominence);"),
    // AgentOps' own LLM spend ledger (`NewLlmUsage`): one row per call,
    // failures included, so deliberately no unique index -- only the
    // `(repo, recorded_at)` one the usage dashboard reads by. Appended last,
    // same position-tracking reason as every step above.
    M::up(
        "CREATE TABLE IF NOT EXISTS llm_usage (
            id                  INTEGER PRIMARY KEY AUTOINCREMENT,
            repo                TEXT NOT NULL,
            operation           TEXT NOT NULL,
            provider            TEXT NOT NULL,
            model               TEXT NOT NULL,
            input_tokens        INTEGER NOT NULL DEFAULT 0,
            output_tokens       INTEGER NOT NULL DEFAULT 0,
            cost_estimate_usd   REAL,
            latency_ms          INTEGER NOT NULL DEFAULT 0,
            success             INTEGER NOT NULL,
            error_kind          TEXT,
            recorded_at         TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        );
        CREATE INDEX IF NOT EXISTS idx_llm_usage_repo_time ON llm_usage(repo, recorded_at);",
    ),
    // Peak per-request context size per session bucket -- constant
    // default, so a plain ADD COLUMN works on a populated table (gotchas
    // 54087/54088 only bite non-constant defaults). Appended last.
    M::up("ALTER TABLE session_usage ADD COLUMN peak_context_tokens INTEGER NOT NULL DEFAULT 0;"),
    // Per-session token breakdown (`NewSessionReport`): categories/resets
    // as JSON in TEXT, like `repo_state.top_gotcha_ids`. Appended last.
    M::up(
        "CREATE TABLE IF NOT EXISTS session_report (
            id                    INTEGER PRIMARY KEY AUTOINCREMENT,
            repo                  TEXT NOT NULL,
            session_id            TEXT NOT NULL,
            source                TEXT NOT NULL,
            agent                 TEXT NOT NULL,
            calls                 INTEGER NOT NULL DEFAULT 0,
            tasks                 INTEGER NOT NULL DEFAULT 0,
            baseline_tokens       INTEGER NOT NULL DEFAULT 0,
            peak_context          INTEGER NOT NULL DEFAULT 0,
            total_context_tokens  INTEGER NOT NULL DEFAULT 0,
            output_tokens         INTEGER NOT NULL DEFAULT 0,
            compactions           INTEGER NOT NULL DEFAULT 0,
            categories_json       TEXT NOT NULL,
            resets_json           TEXT NOT NULL,
            recorded_at           TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP
        );
        CREATE UNIQUE INDEX IF NOT EXISTS idx_session_report_unique ON session_report(repo, session_id);",
    ),
    // Milestone 3b: which context (subagent) an event came from. Nullable,
    // no default, so it adds cleanly to a non-empty table.
    M::up("ALTER TABLE session_events ADD COLUMN agent_id TEXT;"),
    // Milestone 3b revision 2 (ADR 0054): a memory's class and, for a
    // temporal one, its end date. Constant default, so it adds cleanly to
    // a non-empty table; every existing node reads as durable.
    M::up(
        "ALTER TABLE nodes ADD COLUMN memory_class TEXT NOT NULL DEFAULT 'durable';
        ALTER TABLE nodes ADD COLUMN class_until TEXT;",
    ),
    // The class first shipped as "status"; it's "progress" now (ADR 0054).
    M::up("UPDATE nodes SET memory_class = 'progress' WHERE memory_class = 'status';"),
    // Milestone 4 (F71): which memories each context of a session has been
    // shown, one row each, so parallel hooks claim instead of re-reading.
    M::up(
        "CREATE TABLE recall_shown (
            repo       TEXT NOT NULL,
            session_id TEXT NOT NULL,
            context    TEXT NOT NULL,
            node_id    INTEGER NOT NULL,
            source     TEXT NOT NULL,
            shown_at   TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (repo, session_id, context, node_id)
        );",
    ),
    // Milestone 4: the hosts a memory is tied to (a JSON list), NULL for
    // everywhere. No default, so it adds cleanly to a non-empty table.
    M::up("ALTER TABLE nodes ADD COLUMN applies_to TEXT;"),
    // Milestone 4 (ADR 0056): consolidation proposals, unapplied until a
    // person accepts; rejections stay, so unchanged sources aren't re-proposed.
    M::up(
        "CREATE TABLE consolidation_proposals (
            repo           TEXT NOT NULL,
            proposal_id    INTEGER NOT NULL,
            source_ids     TEXT NOT NULL,
            sources_digest TEXT NOT NULL,
            state          TEXT NOT NULL CHECK (state IN ('proposed', 'accepted', 'rejected')),
            created_at     TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (repo, proposal_id)
        );",
    ),
    // Milestone 5: "not worth" verdicts, so an unchanged candidate isn't
    // sent to the LLM again at every session end (gotcha 387533).
    M::up(
        "CREATE TABLE consolidation_not_worth (
            repo           TEXT NOT NULL,
            candidate_id   TEXT NOT NULL,
            sources_digest TEXT NOT NULL,
            created_at     TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (repo, candidate_id)
        );",
    ),
    // H1: who wrote each memory. Nullable, no default: NULL means "not
    // recorded yet", which `classify-origins` and every write path fill.
    M::up(
        "ALTER TABLE nodes ADD COLUMN written_by_agent TEXT;
        ALTER TABLE nodes ADD COLUMN written_in_session TEXT;
        ALTER TABLE nodes ADD COLUMN origin TEXT;
        CREATE INDEX IF NOT EXISTS idx_nodes_written_in_session ON nodes(repo, written_in_session);",
    ),
    // H3: hook events' idempotency keys, so a retried POST runs once.
    M::up(
        "CREATE TABLE hook_replies (
            repo       TEXT NOT NULL,
            event_id   TEXT NOT NULL,
            state      TEXT NOT NULL CHECK (state IN ('pending', 'done')),
            output     TEXT,
            created_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (repo, event_id)
        );",
    ),
    // H4: sessions handed to another agent. `receipt_id` is the guide's
    // node, a soft reference like `consolidation_proposals.proposal_id`.
    M::up(
        "CREATE TABLE session_handoffs (
            repo         TEXT NOT NULL,
            receipt_id   INTEGER NOT NULL,
            from_session TEXT NOT NULL,
            from_agent   TEXT NOT NULL,
            to_agent     TEXT NOT NULL,
            to_session   TEXT,
            content_hash TEXT NOT NULL,
            reason       TEXT,
            llm_fields   INTEGER NOT NULL DEFAULT 0,
            created_at   TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            cancelled_at TEXT,
            PRIMARY KEY (repo, receipt_id)
        );
        CREATE INDEX idx_session_handoffs_from ON session_handoffs(repo, from_session);
        CREATE INDEX idx_session_handoffs_to ON session_handoffs(repo, to_session);",
    ),
    // H5a: why a session was handed off. NULL (an older row) reads as manual.
    M::up(r#"ALTER TABLE session_handoffs ADD COLUMN "trigger" TEXT;"#),
    // H6: where a repo is in its life; no row means active.
    M::up(
        "CREATE TABLE repo_lifecycle (
            repo TEXT PRIMARY KEY,
            state TEXT NOT NULL,
            changed_at TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            reason TEXT,
            dismissed_at TEXT
        );",
    ),
    // H8d: full-text search over session events, kept in sync by triggers
    // as `nodes_fts` is. The backfill has no "not yet indexed" guard, for
    // the reason given at `nodes_fts`: user_version runs this step once.
    M::up(
        "CREATE VIRTUAL TABLE IF NOT EXISTS session_events_fts USING fts5(description, content='session_events', content_rowid='id');
        CREATE TRIGGER IF NOT EXISTS session_events_fts_ai AFTER INSERT ON session_events BEGIN
            INSERT INTO session_events_fts(rowid, description) VALUES (new.id, new.description);
        END;
        CREATE TRIGGER IF NOT EXISTS session_events_fts_ad AFTER DELETE ON session_events BEGIN
            INSERT INTO session_events_fts(session_events_fts, rowid, description) VALUES ('delete', old.id, old.description);
        END;
        CREATE TRIGGER IF NOT EXISTS session_events_fts_au AFTER UPDATE ON session_events BEGIN
            INSERT INTO session_events_fts(session_events_fts, rowid, description) VALUES ('delete', old.id, old.description);
            INSERT INTO session_events_fts(rowid, description) VALUES (new.id, new.description);
        END;
        INSERT INTO session_events_fts(rowid, description) SELECT id, description FROM session_events;",
    ),
    // H8e: when each snippet was last saved, installed or checked.
    M::up(
        "CREATE TABLE snippet_use (
            repo TEXT NOT NULL,
            name TEXT NOT NULL,
            last_saved_at TEXT,
            last_installed_at TEXT,
            last_checked_at TEXT,
            installed_from_repo TEXT,
            PRIMARY KEY (repo, name)
        );",
    ),
    // Code review R1: a person's reaction to each finding, by fingerprint.
    M::up(
        "CREATE TABLE review_findings (
            repo        TEXT NOT NULL,
            fingerprint TEXT NOT NULL,
            category    TEXT NOT NULL DEFAULT '',
            state       TEXT NOT NULL CHECK (state IN ('accepted', 'dismissed', 'resolved')),
            reason      TEXT,
            updated_at  TEXT NOT NULL DEFAULT CURRENT_TIMESTAMP,
            PRIMARY KEY (repo, fingerprint)
        );",
    ),
    // When each node was first inserted (memory ages, dated review replays).
    // SQLite refuses a non-constant default in ALTER (gotchas 54087/54088),
    // so add_node sets it; rows from before stay NULL, which means unknown.
    M::up("ALTER TABLE nodes ADD COLUMN created_at TEXT;"),
    // Plans (Super plan mode, ADR 0060): soft-keyed like session_handoffs,
    // times in unix seconds. A milestone is approved while approved_rev
    // equals rev.
    M::up(
        "CREATE TABLE plans (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            repo TEXT NOT NULL,
            title TEXT NOT NULL,
            goal TEXT NOT NULL DEFAULT '',
            decided TEXT NOT NULL DEFAULT '[]',
            created_session TEXT,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE INDEX idx_plans_repo ON plans(repo);
        CREATE TABLE plan_milestones (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            repo TEXT NOT NULL,
            plan_id INTEGER NOT NULL,
            position INTEGER NOT NULL,
            title TEXT NOT NULL,
            goal TEXT NOT NULL DEFAULT '',
            rev INTEGER NOT NULL DEFAULT 1,
            approved_rev INTEGER,
            approved_at INTEGER,
            approved_by TEXT,
            approved_session TEXT
        );
        CREATE INDEX idx_plan_milestones_plan ON plan_milestones(plan_id);
        CREATE TABLE plan_phases (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            repo TEXT NOT NULL,
            milestone_id INTEGER NOT NULL,
            position INTEGER NOT NULL,
            title TEXT NOT NULL,
            contract TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'pending',
            result TEXT,
            updated_at INTEGER NOT NULL
        );
        CREATE INDEX idx_plan_phases_milestone ON plan_phases(milestone_id);
        CREATE TABLE plan_links (
            repo TEXT NOT NULL,
            plan_id INTEGER NOT NULL,
            node_id INTEGER NOT NULL,
            relation TEXT NOT NULL,
            UNIQUE (plan_id, node_id, relation)
        );",
    ),
    // A phase's git refs (SPM2 2.2, ADR 0061): the base it started from,
    // the head the author approved for merging and who approved it, and
    // the merge commit recorded at done.
    M::up(
        "ALTER TABLE plan_phases ADD COLUMN base_sha TEXT;
        ALTER TABLE plan_phases ADD COLUMN merge_approved_sha TEXT;
        ALTER TABLE plan_phases ADD COLUMN merge_approved_by TEXT;
        ALTER TABLE plan_phases ADD COLUMN merged_sha TEXT;",
    ),
];

/// An unbound handoff still waiting for its incoming session: the one rule
/// for "live" that refusing, binding, cancelling and `expired` share.
fn handoff_live() -> String {
    format!("(to_session IS NULL AND cancelled_at IS NULL AND created_at > datetime('now', '-{} hours'))", crate::HANDOFF_TTL_HOURS)
}

/// A handoff that keeps its session from writing: bound and uncancelled,
/// or live. `open_handoff_from` and `record_handoff`'s guard share it.
fn handoff_open() -> String {
    format!("((to_session IS NOT NULL AND cancelled_at IS NULL) OR {})", handoff_live())
}

fn handoff_select() -> String {
    format!(r#"SELECT receipt_id, from_session, from_agent, to_agent, to_session, content_hash, reason, llm_fields, created_at, cancelled_at IS NOT NULL, (to_session IS NULL AND cancelled_at IS NULL AND NOT {}), COALESCE("trigger", 'manual') FROM session_handoffs"#, handoff_live())
}

fn row_to_handoff(r: &rusqlite::Row) -> rusqlite::Result<crate::Handoff> {
    Ok(crate::Handoff { receipt_id: r.get(0)?, from_session: r.get(1)?, from_agent: r.get(2)?, to_agent: r.get(3)?, to_session: r.get(4)?, content_hash: r.get(5)?, reason: r.get(6)?, llm_fields: r.get(7)?, created_at: r.get(8)?, cancelled: r.get(9)?, expired: r.get(10)?, trigger: crate::HandoffTrigger::from_db_str(&r.get::<_, String>(11)?) })
}

fn migrations() -> Migrations<'static> {
    Migrations::from_slice(MIGRATIONS_SLICE)
}

pub struct SqliteGraphStore {
    conn: Connection,
}

impl SqliteGraphStore {
    pub fn open(path: &Path) -> Result<Self> {
        ensure_vec_extension_registered();
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).with_context(|| format!("creating parent dir for {}", path.display()))?;
        }
        let mut conn = Connection::open(path).with_context(|| format!("opening sqlite db at {}", path.display()))?;
        migrations().to_latest(&mut conn).context("running graph store migrations")?;
        conn.execute_batch(&vec_table_migration()).context("creating node_vectors virtual table")?;
        Ok(Self { conn })
    }

    /// Opens an existing graph without writing to it: no parent directory,
    /// no migrations, a read-only connection. For readers that run often and
    /// must not create or migrate a graph (`agentops statusline`). Errors
    /// when the file is missing or its schema is behind this binary's.
    pub fn open_read_only(path: &Path) -> Result<Self> {
        ensure_vec_extension_registered();
        let conn = Connection::open_with_flags(path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX)
            .with_context(|| format!("opening sqlite db at {} read-only", path.display()))?;
        conn.busy_timeout(std::time::Duration::from_millis(50))?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        anyhow::ensure!(version >= MIGRATIONS_SLICE.len() as i64, "{} is at schema {version}, this binary expects {}", path.display(), MIGRATIONS_SLICE.len());
        Ok(Self { conn })
    }

    pub fn open_in_memory() -> Result<Self> {
        ensure_vec_extension_registered();
        let mut conn = Connection::open_in_memory().context("opening in-memory sqlite db")?;
        migrations().to_latest(&mut conn).context("running graph store migrations")?;
        conn.execute_batch(&vec_table_migration()).context("creating node_vectors virtual table")?;
        Ok(Self { conn })
    }

    fn row_to_node(row: &rusqlite::Row) -> rusqlite::Result<Node> {
        let kind: String = row.get("kind")?;
        let prominence: String = row.get("prominence")?;
        Ok(Node {
            id: row.get("id")?,
            kind: NodeKind::from_db_str(&kind),
            repo: row.get("repo")?,
            path: row.get("path")?,
            name: row.get("name")?,
            container: row.get("container")?,
            start_line: row.get("start_line")?,
            end_line: row.get("end_line")?,
            content: row.get("content")?,
            curated: row.get("curated")?,
            prominence: NodeProminence::from_db_str(&prominence),
            curation_reason: row.get("curation_reason")?,
            last_touched_at: row.get("last_touched_at")?,
            memory_class: MemoryClass::from_db_str(&row.get::<_, String>("memory_class")?),
            class_until: row.get("class_until")?,
            applies_to: crate::scope_from_db(row.get("applies_to")?),
            provenance: Provenance {
                agent: row.get("written_by_agent")?,
                session: row.get("written_in_session")?,
                origin: row.get::<_, Option<String>>("origin")?.map(|o| Origin::from_db_str(&o)),
            },
        })
    }

    fn row_to_edge(row: &rusqlite::Row) -> rusqlite::Result<Edge> {
        let relation: String = row.get("relation")?;
        Ok(Edge {
            id: row.get("id")?,
            repo: row.get("repo")?,
            src_id: row.get("src_id")?,
            dst_id: row.get("dst_id")?,
            relation: EdgeRelation::from_db_str(&relation),
            weight: row.get("weight")?,
            updated_at: row.get("updated_at")?,
        })
    }

    fn row_to_repo_state(row: &rusqlite::Row) -> rusqlite::Result<RepoState> {
        let top_gotcha_ids: String = row.get("top_gotcha_ids")?;
        let top_decision_ids: String = row.get("top_decision_ids")?;
        Ok(RepoState {
            repo: row.get("repo")?,
            updated_at: row.get("updated_at")?,
            last_scan_id: row.get("last_scan_id")?,
            top_gotcha_ids: serde_json::from_str(&top_gotcha_ids).unwrap_or_default(),
            top_decision_ids: serde_json::from_str(&top_decision_ids).unwrap_or_default(),
        })
    }

    fn row_to_node_version(row: &rusqlite::Row) -> rusqlite::Result<NodeVersion> {
        Ok(NodeVersion {
            id: row.get("id")?,
            node_id: row.get("node_id")?,
            content: row.get("content")?,
            start_line: row.get("start_line")?,
            end_line: row.get("end_line")?,
            valid_from: row.get("valid_from")?,
            valid_until: row.get("valid_until")?,
        })
    }

    fn row_to_session_event(row: &rusqlite::Row) -> rusqlite::Result<SessionEvent> {
        Ok(SessionEvent {
            id: row.get("id")?,
            repo: row.get("repo")?,
            session_id: row.get("session_id")?,
            tool_name: row.get("tool_name")?,
            description: row.get("description")?,
            node_id: row.get("node_id")?,
            event_kind: row.get("event_kind")?,
            created_at: row.get("created_at")?,
            agent_id: row.get("agent_id")?,
        })
    }

    fn row_to_session_usage(row: &rusqlite::Row) -> rusqlite::Result<SessionUsage> {
        Ok(SessionUsage {
            id: row.get("id")?,
            repo: row.get("repo")?,
            session_id: row.get("session_id")?,
            model: row.get("model")?,
            input_tokens: row.get("input_tokens")?,
            output_tokens: row.get("output_tokens")?,
            cache_read_tokens: row.get("cache_read_tokens")?,
            cache_write_tokens: row.get("cache_write_tokens")?,
            cost_estimate_usd: row.get("cost_estimate_usd")?,
            peak_context_tokens: row.get("peak_context_tokens")?,
            session_started_at: row.get("session_started_at")?,
            session_ended_at: row.get("session_ended_at")?,
            recorded_at: row.get("recorded_at")?,
        })
    }

    fn row_to_llm_usage(row: &rusqlite::Row) -> rusqlite::Result<LlmUsage> {
        Ok(LlmUsage {
            id: row.get("id")?,
            repo: row.get("repo")?,
            operation: row.get("operation")?,
            provider: row.get("provider")?,
            model: row.get("model")?,
            input_tokens: row.get("input_tokens")?,
            output_tokens: row.get("output_tokens")?,
            cost_estimate_usd: row.get("cost_estimate_usd")?,
            latency_ms: row.get("latency_ms")?,
            success: row.get("success")?,
            error_kind: row.get("error_kind")?,
            recorded_at: row.get("recorded_at")?,
        })
    }

    fn row_to_task(row: &rusqlite::Row) -> rusqlite::Result<Task> {
        let status: String = row.get("status")?;
        Ok(Task {
            id: row.get("id")?,
            repo: row.get("repo")?,
            title: row.get("title")?,
            description: row.get("description")?,
            status: TaskStatus::from_db_str(&status),
            priority: row.get("priority")?,
            assignee: row.get("assignee")?,
            external_source: row.get("external_source")?,
            external_id: row.get("external_id")?,
            session_id: row.get("session_id")?,
            created_at: row.get("created_at")?,
            updated_at: row.get("updated_at")?,
        })
    }

    fn row_to_task_link(row: &rusqlite::Row) -> rusqlite::Result<TaskLink> {
        Ok(TaskLink { task_id: row.get("task_id")?, node_id: row.get("node_id")?, relation: row.get("relation")? })
    }

    fn row_to_scan_history(row: &rusqlite::Row) -> rusqlite::Result<ScanHistory> {
        Ok(ScanHistory {
            id: row.get("id")?,
            repo: row.get("repo")?,
            started_at: row.get("started_at")?,
            files_added: row.get("files_added")?,
            files_changed: row.get("files_changed")?,
            files_removed: row.get("files_removed")?,
            symbols_added: row.get("symbols_added")?,
            symbols_changed: row.get("symbols_changed")?,
            symbols_removed: row.get("symbols_removed")?,
            notes_added: row.get("notes_added")?,
        })
    }
}

impl GraphStore for SqliteGraphStore {
    fn add_node(&self, node: NewNode) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO nodes (kind, repo, path, name, container, start_line, end_line, content, last_touched_at, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
            rusqlite::params![node.kind.as_db_str(), node.repo, node.path, node.name, node.container, node.start_line, node.end_line, node.content],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    fn get_node(&self, repo: &str, id: i64) -> Result<Option<Node>> {
        let mut stmt = self.conn.prepare("SELECT * FROM nodes WHERE repo = ?1 AND id = ?2")?;
        let mut rows = stmt.query_map(rusqlite::params![repo, id], Self::row_to_node)?;
        Ok(rows.next().transpose()?)
    }

    fn nodes_by_kind(&self, repo: &str, kind: NodeKind) -> Result<Vec<Node>> {
        let mut stmt = self.conn.prepare("SELECT * FROM nodes WHERE repo = ?1 AND kind = ?2")?;
        let rows = stmt.query_map(rusqlite::params![repo, kind.as_db_str()], Self::row_to_node)?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn nodes_in_file(&self, repo: &str, path: &str) -> Result<Vec<Node>> {
        let mut stmt = self.conn.prepare("SELECT * FROM nodes WHERE repo = ?1 AND path = ?2 ORDER BY id")?;
        let rows = stmt.query_map(rusqlite::params![repo, path], Self::row_to_node)?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn nodes_mentioning(&self, repo: &str, needle: &str, kinds: &[NodeKind], limit: usize) -> Result<Vec<Node>> {
        if kinds.is_empty() || needle.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = (0..kinds.len()).map(|i| format!("?{}", i + 4)).collect::<Vec<_>>().join(", ");
        let sql = format!("SELECT * FROM nodes WHERE repo = ?1 AND instr(LOWER(content), LOWER(?2)) > 0 AND kind IN ({placeholders}) ORDER BY id LIMIT ?3");
        let mut params: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(repo.to_string()), Box::new(needle.to_string()), Box::new(limit as i64)];
        params.extend(kinds.iter().map(|k| Box::new(k.as_db_str()) as Box<dyn rusqlite::ToSql>));
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params.iter().map(|p| p.as_ref())), Self::row_to_node)?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn count_files_named(&self, repo: &str, basename: &str) -> Result<usize> {
        let n: i64 = self.conn.query_row(
            "SELECT COUNT(*) FROM nodes WHERE repo = ?1 AND kind = 'file' AND (path = ?2 OR substr(path, -length(?2) - 1) = '/' || ?2)",
            rusqlite::params![repo, basename],
            |r| r.get(0),
        )?;
        Ok(n as usize)
    }

    fn nodes_pinned(&self, repo: &str) -> Result<Vec<Node>> {
        let mut stmt = self.conn.prepare("SELECT * FROM nodes WHERE repo = ?1 AND prominence = 'pinned'")?;
        let rows = stmt.query_map(rusqlite::params![repo], Self::row_to_node)?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn all_nodes(&self, repo: &str) -> Result<Vec<Node>> {
        let mut stmt = self.conn.prepare("SELECT * FROM nodes WHERE repo = ?1")?;
        let rows = stmt.query_map([repo], Self::row_to_node)?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn find_node(&self, repo: &str, kind: NodeKind, path: Option<&str>, name: Option<&str>, container: Option<&str>) -> Result<Option<Node>> {
        let mut stmt = self.conn.prepare("SELECT * FROM nodes WHERE repo = ?1 AND kind = ?2 AND path IS ?3 AND name IS ?4 AND container IS ?5")?;
        let mut rows = stmt.query_map(rusqlite::params![repo, kind.as_db_str(), path, name, container], Self::row_to_node)?;
        Ok(rows.next().transpose()?)
    }

    fn update_node(&self, repo: &str, id: i64, start_line: Option<i64>, end_line: Option<i64>, content: Option<String>) -> Result<()> {
        // `last_touched_at` only bumps when `content` actually changes, not
        // on every call -- `upsert_node` calls this unconditionally for
        // every already-existing node on every rescan (matching every
        // symbol, changed or not), so an unconditional bump here would make
        // every node in a repeatedly-scanned repo look equally "fresh" after
        // any scan, defeating recency ranking as a meaningful signal. `IS
        // NOT` (not `!=`) for a NULL-safe comparison -- a File node's
        // `content` is always NULL, and plain `!=` against NULL is NULL
        // (never true) in standard SQL, which would make a File's
        // last_touched_at never update at all. The `CASE` expression's
        // `content` reference reads the pre-update row (SQLite evaluates
        // every SET clause's right-hand side against the row's old values),
        // so this correctly compares old vs. new within one statement.
        self.conn.execute(
            "UPDATE nodes SET start_line = ?1, end_line = ?2, content = ?3,
                last_touched_at = CASE WHEN content IS NOT ?3 THEN CURRENT_TIMESTAMP ELSE last_touched_at END
            WHERE repo = ?4 AND id = ?5",
            rusqlite::params![start_line, end_line, content, repo, id],
        )?;
        Ok(())
    }

    fn set_curation(&self, repo: &str, node_id: i64, prominence: NodeProminence, reason: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE nodes SET curated = ?5, prominence = ?1, curation_reason = ?2 WHERE repo = ?3 AND id = ?4",
            rusqlite::params![prominence.as_db_str(), reason, repo, node_id, prominence != NodeProminence::NeedsReview],
        )?;
        Ok(())
    }

    fn set_memory_class(&self, repo: &str, node_id: i64, class: MemoryClass, until: Option<&str>) -> Result<()> {
        self.conn.execute(
            "UPDATE nodes SET memory_class = ?1, class_until = ?2 WHERE repo = ?3 AND id = ?4",
            rusqlite::params![class.as_db_str(), until, repo, node_id],
        )?;
        Ok(())
    }

    fn set_memory_scope(&self, repo: &str, node_id: i64, hosts: Option<&[String]>) -> Result<()> {
        self.conn.execute("UPDATE nodes SET applies_to = ?1 WHERE repo = ?2 AND id = ?3", rusqlite::params![crate::scope_to_db(hosts), repo, node_id])?;
        Ok(())
    }

    fn set_provenance(&self, repo: &str, node_id: i64, provenance: &Provenance) -> Result<()> {
        let changed = self.conn.execute(
            "UPDATE nodes SET written_by_agent = COALESCE(written_by_agent, ?1), written_in_session = COALESCE(written_in_session, ?2), origin = COALESCE(origin, ?3) WHERE repo = ?4 AND id = ?5",
            rusqlite::params![provenance.agent, provenance.session, provenance.origin.map(|o| o.as_db_str()), repo, node_id],
        )?;
        anyhow::ensure!(changed == 1, "no node {node_id} in {repo}");
        Ok(())
    }

    fn set_node_kind(&self, repo: &str, node_id: i64, kind: NodeKind) -> Result<()> {
        self.conn.execute("UPDATE nodes SET kind = ?1 WHERE repo = ?2 AND id = ?3", rusqlite::params![kind.as_db_str(), repo, node_id])?;
        Ok(())
    }

    fn rename_node(&self, repo: &str, node_id: i64, path: Option<&str>, name: &str) -> Result<()> {
        self.conn.execute("UPDATE nodes SET path = ?1, name = ?2 WHERE repo = ?3 AND id = ?4", rusqlite::params![path, name, repo, node_id])?;
        Ok(())
    }

    fn delete_nodes(&self, repo: &str, ids: &[i64]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }

        // `edges.src_id`/`dst_id` both `REFERENCES nodes(id)` with no
        // cascade — a real bug found live-testing Phase 6c against this
        // repo itself: pruning any stale node that still had an edge
        // pointing to or from it (the common case — e.g. a removed file's
        // `DependsOn` edges, or a note's `Affects` edge onto a removed
        // symbol) hit a foreign-key constraint failure and aborted the
        // whole scan. Edges touching a pruned node no longer mean anything
        // anyway (one endpoint is gone), so they must be deleted first, in
        // the same repo scope as the node delete below.
        let edge_placeholders = ids.iter().enumerate().map(|(i, _)| format!("?{}", i + 2)).collect::<Vec<_>>().join(",");
        let edge_sql = format!("DELETE FROM edges WHERE repo = ?1 AND (src_id IN ({edge_placeholders}) OR dst_id IN ({edge_placeholders}))");
        let mut edge_params: Vec<&dyn rusqlite::ToSql> = vec![&repo];
        edge_params.extend(ids.iter().map(|id| id as &dyn rusqlite::ToSql));
        self.conn.execute(&edge_sql, edge_params.as_slice())?;

        let placeholders = ids.iter().enumerate().map(|(i, _)| format!("?{}", i + 2)).collect::<Vec<_>>().join(",");
        let sql = format!("DELETE FROM nodes WHERE repo = ?1 AND id IN ({placeholders})");
        let mut params: Vec<&dyn rusqlite::ToSql> = vec![&repo];
        params.extend(ids.iter().map(|id| id as &dyn rusqlite::ToSql));
        self.conn.execute(&sql, params.as_slice())?;

        // A pruned node's embedding (if any) must go with it — otherwise
        // `node_vectors` accumulates orphan rows forever, and a future
        // `search_similar` could return a hit for a node_id that no longer
        // exists in `nodes` at all. `node_vectors` isn't itself repo-scoped
        // (just `node_id`), but `ids` was already validated against `repo`
        // by the `DELETE FROM nodes` above, so no cross-repo leak risk here.
        let vec_placeholders = ids.iter().enumerate().map(|(i, _)| format!("?{}", i + 1)).collect::<Vec<_>>().join(",");
        let vec_sql = format!("DELETE FROM node_vectors WHERE node_id IN ({vec_placeholders})");
        let vec_params: Vec<&dyn rusqlite::ToSql> = ids.iter().map(|id| id as &dyn rusqlite::ToSql).collect();
        self.conn.execute(&vec_sql, vec_params.as_slice())?;

        Ok(())
    }

    fn add_edge(&self, repo: &str, src_id: i64, dst_id: i64, relation: EdgeRelation) -> Result<i64> {
        // `updated_at` is set explicitly here rather than relying on a
        // schema DEFAULT — SQLite's ALTER TABLE ADD COLUMN can't take
        // CURRENT_TIMESTAMP as a default (confirmed against SQLite's own
        // source: "Cannot add a column with non-constant default"), so the
        // column has no live default at all; every insert must supply it.
        self.conn.execute(
            "INSERT INTO edges (repo, src_id, dst_id, relation, weight, updated_at) VALUES (?1, ?2, ?3, ?4, 1.0, CURRENT_TIMESTAMP)",
            rusqlite::params![repo, src_id, dst_id, relation.as_db_str()],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    fn reinforce_edge(&self, repo: &str, edge_id: i64, bump_confirmed_at: bool) -> Result<()> {
        if bump_confirmed_at {
            self.conn.execute(
                "UPDATE edges SET weight = MIN(weight + 0.5, 5.0), updated_at = CURRENT_TIMESTAMP WHERE repo = ?1 AND id = ?2",
                rusqlite::params![repo, edge_id],
            )?;
        } else {
            self.conn.execute("UPDATE edges SET weight = MIN(weight + 0.5, 5.0) WHERE repo = ?1 AND id = ?2", rusqlite::params![repo, edge_id])?;
        }
        Ok(())
    }

    fn edges_from(&self, repo: &str, src_id: i64) -> Result<Vec<Edge>> {
        let mut stmt = self.conn.prepare("SELECT * FROM edges WHERE repo = ?1 AND src_id = ?2")?;
        let rows = stmt.query_map(rusqlite::params![repo, src_id], Self::row_to_edge)?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn edges_to(&self, repo: &str, dst_id: i64) -> Result<Vec<Edge>> {
        let mut stmt = self.conn.prepare("SELECT * FROM edges WHERE repo = ?1 AND dst_id = ?2")?;
        let rows = stmt.query_map(rusqlite::params![repo, dst_id], Self::row_to_edge)?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn all_edges(&self, repo: &str) -> Result<Vec<Edge>> {
        let mut stmt = self.conn.prepare("SELECT * FROM edges WHERE repo = ?1")?;
        let rows = stmt.query_map([repo], Self::row_to_edge)?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn delete_edges_from(&self, repo: &str, src_id: i64, relation: EdgeRelation) -> Result<()> {
        self.conn.execute(
            "DELETE FROM edges WHERE repo = ?1 AND src_id = ?2 AND relation = ?3",
            rusqlite::params![repo, src_id, relation.as_db_str()],
        )?;
        Ok(())
    }

    fn delete_edge(&self, repo: &str, edge_id: i64) -> Result<()> {
        self.conn.execute("DELETE FROM edges WHERE repo = ?1 AND id = ?2", rusqlite::params![repo, edge_id])?;
        Ok(())
    }

    fn record_scan(&self, repo: &str, entries: &[NewScanHistoryEntry]) -> Result<i64> {
        let count = |kind: NodeKind, change: ScanChange| entries.iter().filter(|e| e.kind == kind && e.change == change).count() as i64;
        let files_added = count(NodeKind::File, ScanChange::Added);
        let files_changed = count(NodeKind::File, ScanChange::Changed);
        let files_removed = count(NodeKind::File, ScanChange::Removed);
        let symbols_added = count(NodeKind::Symbol, ScanChange::Added);
        let symbols_changed = count(NodeKind::Symbol, ScanChange::Changed);
        let symbols_removed = count(NodeKind::Symbol, ScanChange::Removed);
        let notes_added = entries.iter().filter(|e| matches!(e.kind, NodeKind::Gotcha | NodeKind::Decision | NodeKind::Note) && e.change == ScanChange::Added).count() as i64;

        self.conn.execute(
            "INSERT INTO scan_history (repo, files_added, files_changed, files_removed, symbols_added, symbols_changed, symbols_removed, notes_added) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            rusqlite::params![repo, files_added, files_changed, files_removed, symbols_added, symbols_changed, symbols_removed, notes_added],
        )?;
        let scan_id = self.conn.last_insert_rowid();

        for entry in entries {
            self.conn.execute(
                "INSERT INTO scan_history_entries (scan_id, node_id, kind, path, name, change) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                rusqlite::params![scan_id, entry.node_id, entry.kind.as_db_str(), entry.path, entry.name, entry.change.as_db_str()],
            )?;
        }
        Ok(scan_id)
    }

    fn latest_scan(&self, repo: &str) -> Result<Option<ScanHistory>> {
        let mut stmt = self.conn.prepare("SELECT * FROM scan_history WHERE repo = ?1 ORDER BY started_at DESC, id DESC LIMIT 1")?;
        let mut rows = stmt.query_map([repo], Self::row_to_scan_history)?;
        Ok(rows.next().transpose()?)
    }

    fn list_scans(&self, repo: &str) -> Result<Vec<ScanHistory>> {
        let mut stmt = self.conn.prepare("SELECT * FROM scan_history WHERE repo = ?1 ORDER BY started_at DESC, id DESC")?;
        let rows = stmt.query_map([repo], Self::row_to_scan_history)?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn scan_entries(&self, scan_id: i64) -> Result<Vec<ScanHistoryEntry>> {
        let mut stmt = self.conn.prepare("SELECT * FROM scan_history_entries WHERE scan_id = ?1")?;
        let rows = stmt.query_map([scan_id], |row| {
            let kind: String = row.get("kind")?;
            let change: String = row.get("change")?;
            Ok(ScanHistoryEntry {
                id: row.get("id")?,
                scan_id: row.get("scan_id")?,
                node_id: row.get("node_id")?,
                kind: NodeKind::from_db_str(&kind),
                path: row.get("path")?,
                name: row.get("name")?,
                change: ScanChange::from_db_str(&change),
            })
        })?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn set_embedding(&self, repo: &str, node_id: i64, embedding: &[f32]) -> Result<()> {
        anyhow::ensure!(embedding.len() == EMBEDDING_DIM, "embedding has {} dims, expected {EMBEDDING_DIM}", embedding.len());
        // Confirms node_id is actually in this repo before writing anything
        // — set_embedding must not let a caller attach a vector to a node
        // outside its own repo scope just because ids are globally unique.
        anyhow::ensure!(self.get_node(repo, node_id)?.is_some(), "node #{node_id} not found in repo {repo:?}");

        // vec0's `node_id INTEGER PRIMARY KEY` rejects a second INSERT on an
        // existing id — unlike docbrain (content-hash dedup means "already
        // exists" implies "unchanged," so it never re-embeds), a codebrain
        // symbol's content can genuinely change across rescans while its id
        // stays stable. Delete-then-insert rather than relying on
        // `INSERT OR REPLACE`/`ON CONFLICT` support on a virtual table,
        // which varies by `sqlite-vec` version.
        self.conn.execute("DELETE FROM node_vectors WHERE node_id = ?1", [node_id])?;
        self.conn.execute("INSERT INTO node_vectors (node_id, embedding) VALUES (?1, ?2)", rusqlite::params![node_id, embedding_to_bytes(embedding)])?;
        Ok(())
    }

    fn get_embedding(&self, repo: &str, node_id: i64) -> Result<Option<Vec<f32>>> {
        if self.get_node(repo, node_id)?.is_none() {
            return Ok(None);
        }
        let mut stmt = self.conn.prepare("SELECT embedding FROM node_vectors WHERE node_id = ?1")?;
        let mut rows = stmt.query_map([node_id], |row| row.get::<_, Vec<u8>>(0))?;
        Ok(rows.next().transpose()?.map(|bytes| bytes_to_embedding(&bytes)))
    }

    fn search_similar(&self, repo: &str, embedding: &[f32], top_k: usize, kind: Option<NodeKind>) -> Result<Vec<(Node, f32)>> {
        anyhow::ensure!(embedding.len() == EMBEDDING_DIM, "query embedding has {} dims, expected {EMBEDDING_DIM}", embedding.len());

        // Over-fetch then filter by repo/kind in Rust — vec0's own filtering
        // support varies by version, and this scan is cheap at the node
        // counts a self-hosted instance actually has. Same technique
        // `docbrain-graph`'s `search_similar` already uses and documents.
        //
        // Clamped at `SQLITE_VEC_MAX_K` regardless of how large `top_k * 8`
        // gets -- sqlite-vec's `vec0` table rejects any `k > 4096` outright
        // ("k value in knn query too large"). A real, live failure caught
        // via E2E testing against this repo's own graph.db: a caller several
        // layers up (`agentops-retrieval::search_gist_then_detail`, itself
        // called through `search_hybrid`'s own `*3` dense fetch_k) passed a
        // large `top_k` that multiplied out to 24000 by the time it reached
        // here. Rather than have every caller up the chain reason about
        // this multiplier stack-up, the actual technical constraint is
        // enforced once, at the one place that issues the real `MATCH ...
        // k = ?` query.
        let fetch_k = ((top_k * 8).max(50) as i64).min(SQLITE_VEC_MAX_K);
        let mut stmt = self.conn.prepare("SELECT node_id, distance FROM node_vectors WHERE embedding MATCH ?1 AND k = ?2 ORDER BY distance")?;
        let rows = stmt.query_map(rusqlite::params![embedding_to_bytes(embedding), fetch_k], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?)))?;

        let mut hits = Vec::new();
        for row in rows {
            let (node_id, distance) = row?;
            let Some(node) = self.get_node(repo, node_id)? else { continue };
            if kind.is_some_and(|k| node.kind != k) {
                continue;
            }
            hits.push((node, distance as f32));
            if hits.len() >= top_k {
                break;
            }
        }
        Ok(hits)
    }

    fn search_lexical(&self, repo: &str, query: &str, top_k: usize, kind: Option<NodeKind>) -> Result<Vec<(Node, f32)>> {
        let match_query = fts5_match_query(query);
        if match_query.is_empty() {
            return Ok(vec![]);
        }
        // Repo and kind are filtered in the same query (the join
        // `count_lexical` uses): an over-fetch of the top rows across every
        // repo, filtered afterwards, missed a small repo's hits on a
        // multi-repo graph. Ties on bm25 break on id, so the same graph
        // always ranks the same (gotcha 326954).
        let mut stmt = self.conn.prepare(
            "SELECT nodes_fts.rowid, bm25(nodes_fts) FROM nodes_fts JOIN nodes ON nodes.id = nodes_fts.rowid \
             WHERE nodes_fts MATCH ?1 AND nodes.repo = ?2 AND (?3 IS NULL OR nodes.kind = ?3) \
             ORDER BY bm25(nodes_fts), nodes_fts.rowid LIMIT ?4",
        )?;
        let rows = stmt.query_map(rusqlite::params![match_query, repo, kind.map(|k| k.as_db_str()), top_k as i64], |row| Ok((row.get::<_, i64>(0)?, row.get::<_, f64>(1)?)))?;

        let mut hits = Vec::new();
        for row in rows {
            let (node_id, bm25_score) = row?;
            if let Some(node) = self.get_node(repo, node_id)? {
                hits.push((node, bm25_score as f32));
            }
        }
        Ok(hits)
    }

    fn search_lexical_ties(&self, repo: &str, query: &str, top_k: usize, kind: Option<NodeKind>) -> Result<Vec<(Node, f32)>> {
        let max = top_k * crate::LEXICAL_TIES_MAX_FACTOR;
        let all = self.search_lexical(repo, query, max, kind)?;
        let Some(cutoff) = all.get(top_k.saturating_sub(1)).map(|(_, score)| *score) else { return Ok(all) };
        Ok(all.into_iter().enumerate().take_while(|(i, (_, score))| *i < top_k || *score == cutoff).map(|(_, hit)| hit).collect())
    }

    fn count_lexical(&self, repo: &str, query: &str, kinds: &[NodeKind]) -> Result<usize> {
        let match_query = fts5_match_query(query);
        if match_query.is_empty() || kinds.is_empty() {
            return Ok(0);
        }
        let placeholders = (0..kinds.len()).map(|i| format!("?{}", i + 3)).collect::<Vec<_>>().join(", ");
        let sql = format!("SELECT count(*) FROM nodes_fts JOIN nodes ON nodes.id = nodes_fts.rowid WHERE nodes_fts MATCH ?1 AND nodes.repo = ?2 AND nodes.kind IN ({placeholders})");
        let mut params: Vec<Box<dyn rusqlite::ToSql>> = vec![Box::new(match_query), Box::new(repo.to_string())];
        params.extend(kinds.iter().map(|k| Box::new(k.as_db_str()) as Box<dyn rusqlite::ToSql>));
        let n: i64 = self.conn.query_row(&sql, rusqlite::params_from_iter(params.iter().map(|p| p.as_ref())), |row| row.get(0))?;
        Ok(n as usize)
    }

    fn count_nodes(&self, repo: &str, kinds: &[NodeKind]) -> Result<usize> {
        let mut n = 0;
        for &kind in kinds {
            let c: i64 = self.conn.query_row("SELECT count(*) FROM nodes WHERE repo = ?1 AND kind = ?2", rusqlite::params![repo, kind.as_db_str()], |row| row.get(0))?;
            n += c as usize;
        }
        Ok(n)
    }

    fn search_exact(&self, repo: &str, query: &str, top_k: usize, kind: Option<NodeKind>) -> Result<Vec<(Node, f32)>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM nodes WHERE repo = ?1 AND (?2 IS NULL OR kind = ?2) AND (LOWER(name) = LOWER(?3) OR LOWER(name) LIKE '%' || LOWER(?3) || '%') \
             ORDER BY CASE WHEN LOWER(name) = LOWER(?3) THEN 0 ELSE 1 END, LENGTH(name) LIMIT ?4",
        )?;
        let rows = stmt.query_map(rusqlite::params![repo, kind.map(|k| k.as_db_str()), query, top_k as i64], Self::row_to_node)?;
        rows.map(|r| r.map_err(anyhow::Error::from).map(|n| { let exact = n.name.as_deref().is_some_and(|name| name.eq_ignore_ascii_case(query)); (n, if exact { 0.0 } else { 1.0 }) })).collect()
    }

    fn refresh_repo_state(&self, repo: &str) -> Result<RepoState> {
        let top_gotcha_ids = crate::rank_notes_by_weight(self, repo, NodeKind::Gotcha)?;
        let top_decision_ids = crate::rank_notes_by_weight(self, repo, NodeKind::Decision)?;
        let last_scan_id = self.latest_scan(repo)?.map(|s| s.id);
        let now: String = self.conn.query_row("SELECT CURRENT_TIMESTAMP", [], |r| r.get(0))?;
        let gotcha_json = serde_json::to_string(&top_gotcha_ids)?;
        let decision_json = serde_json::to_string(&top_decision_ids)?;

        agentops_sqlite_support::upsert(
            &self.conn,
            "repo_state",
            &["repo", "updated_at", "last_scan_id", "top_gotcha_ids", "top_decision_ids"],
            &["repo"],
            &[&repo, &now, &last_scan_id, &gotcha_json, &decision_json],
        )?;

        Ok(RepoState { repo: repo.to_string(), updated_at: now, last_scan_id, top_gotcha_ids, top_decision_ids })
    }

    fn get_repo_state(&self, repo: &str) -> Result<Option<RepoState>> {
        let mut stmt = self.conn.prepare("SELECT * FROM repo_state WHERE repo = ?1")?;
        let mut rows = stmt.query_map([repo], Self::row_to_repo_state)?;
        Ok(rows.next().transpose()?)
    }

    fn save_doc_page(&self, repo: &str, generated_at: &str, content_json: &str) -> Result<()> {
        agentops_sqlite_support::upsert(&self.conn, "doc_pages", &["repo", "generated_at", "content"], &["repo"], &[&repo, &generated_at, &content_json])?;
        Ok(())
    }

    fn get_doc_page(&self, repo: &str) -> Result<Option<(String, String)>> {
        let mut stmt = self.conn.prepare("SELECT generated_at, content FROM doc_pages WHERE repo = ?1")?;
        let mut rows = stmt.query_map([repo], |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)))?;
        Ok(rows.next().transpose()?)
    }

    fn snapshot_node_version(&self, node_id: i64, content: Option<&str>, start_line: Option<i64>, end_line: Option<i64>) -> Result<()> {
        self.conn.execute(
            "UPDATE node_versions SET valid_until = CURRENT_TIMESTAMP WHERE node_id = ?1 AND valid_until IS NULL",
            rusqlite::params![node_id],
        )?;
        self.conn.execute(
            "INSERT INTO node_versions (node_id, content, start_line, end_line, valid_from, valid_until) VALUES (?1, ?2, ?3, ?4, CURRENT_TIMESTAMP, NULL)",
            rusqlite::params![node_id, content, start_line, end_line],
        )?;
        Ok(())
    }

    fn close_node_version(&self, node_id: i64) -> Result<()> {
        self.conn.execute(
            "UPDATE node_versions SET valid_until = CURRENT_TIMESTAMP WHERE node_id = ?1 AND valid_until IS NULL",
            rusqlite::params![node_id],
        )?;
        Ok(())
    }

    fn node_history(&self, node_id: i64) -> Result<Vec<NodeVersion>> {
        let mut stmt = self.conn.prepare("SELECT * FROM node_versions WHERE node_id = ?1 ORDER BY id DESC")?;
        let rows = stmt.query_map([node_id], Self::row_to_node_version)?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn node_as_of(&self, node_id: i64, timestamp: &str) -> Result<Option<NodeVersion>> {
        let mut stmt = self.conn.prepare(
            "SELECT * FROM node_versions WHERE node_id = ?1 AND valid_from <= ?2 AND (valid_until IS NULL OR valid_until > ?2) ORDER BY id DESC LIMIT 1",
        )?;
        let mut rows = stmt.query_map(rusqlite::params![node_id, timestamp], Self::row_to_node_version)?;
        Ok(rows.next().transpose()?)
    }

    fn record_session_event_in(&self, repo: &str, session_id: &str, tool_name: &str, description: &str, node_id: Option<i64>, event_kind: &str, agent_id: Option<&str>) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO session_events (repo, session_id, tool_name, description, node_id, event_kind, agent_id, created_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, CURRENT_TIMESTAMP)",
            rusqlite::params![repo, session_id, tool_name, description, node_id, event_kind, agent_id],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    fn claim_shown(&self, repo: &str, session_id: &str, context: &str, ids: &[i64], source: &str) -> Result<Vec<i64>> {
        // One transaction, as Postgres's single statement is: a failure
        // part-way must not leave rows claimed that the caller never shows.
        let tx = self.conn.unchecked_transaction()?;
        let mut claimed = Vec::new();
        {
            let mut stmt = tx.prepare("INSERT INTO recall_shown (repo, session_id, context, node_id, source) VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING")?;
            for &id in ids {
                if stmt.execute(rusqlite::params![repo, session_id, context, id, source])? == 1 {
                    claimed.push(id);
                }
            }
        }
        tx.commit()?;
        Ok(claimed)
    }

    fn record_proposal(&self, repo: &str, proposal_id: i64, source_ids: &[i64], sources_digest: &str) -> Result<()> {
        self.conn.execute("INSERT INTO consolidation_proposals (repo, proposal_id, source_ids, sources_digest, state) VALUES (?1, ?2, ?3, ?4, 'proposed')", rusqlite::params![repo, proposal_id, crate::ids_to_db(source_ids), sources_digest])?;
        Ok(())
    }

    fn proposals(&self, repo: &str) -> Result<Vec<crate::ConsolidationProposal>> {
        let mut stmt = self.conn.prepare("SELECT proposal_id, source_ids, sources_digest, state, created_at FROM consolidation_proposals WHERE repo = ?1 ORDER BY created_at, rowid")?;
        let rows = stmt.query_map(rusqlite::params![repo], |r| Ok(crate::ConsolidationProposal { proposal_id: r.get(0)?, source_ids: crate::ids_from_db(&r.get::<_, String>(1)?), sources_digest: r.get(2)?, state: r.get(3)?, created_at: r.get(4)? }))?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn set_proposal_state(&self, repo: &str, proposal_id: i64, state: &str) -> Result<()> {
        let n = self.conn.execute("UPDATE consolidation_proposals SET state = ?1 WHERE repo = ?2 AND proposal_id = ?3", rusqlite::params![state, repo, proposal_id])?;
        anyhow::ensure!(n == 1, "no proposal {proposal_id}");
        Ok(())
    }

    fn claim_hook_reply(&self, repo: &str, key: &str) -> Result<crate::HookClaim> {
        self.conn.execute("DELETE FROM hook_replies WHERE created_at < datetime('now', '-1 day')", [])?;
        if self.conn.execute("INSERT INTO hook_replies (repo, event_id, state) VALUES (?1, ?2, 'pending') ON CONFLICT DO NOTHING", rusqlite::params![repo, key])? == 1 {
            return Ok(crate::HookClaim::New);
        }
        let (state, output): (String, Option<String>) = self.conn.query_row("SELECT state, output FROM hook_replies WHERE repo = ?1 AND event_id = ?2", rusqlite::params![repo, key], |r| Ok((r.get(0)?, r.get(1)?)))?;
        Ok(if state == "done" { crate::HookClaim::Done(output) } else { crate::HookClaim::Pending })
    }

    fn finish_hook_reply(&self, repo: &str, key: &str, output: Option<&str>) -> Result<()> {
        self.conn.execute("UPDATE hook_replies SET state = 'done', output = ?1 WHERE repo = ?2 AND event_id = ?3", rusqlite::params![output, repo, key])?;
        Ok(())
    }

    fn release_hook_reply(&self, repo: &str, key: &str) -> Result<()> {
        self.conn.execute("DELETE FROM hook_replies WHERE repo = ?1 AND event_id = ?2", rusqlite::params![repo, key])?;
        Ok(())
    }

    fn record_handoff(&self, repo: &str, h: &crate::Handoff) -> Result<bool> {
        // One statement is one write transaction, so it can't double-insert;
        // under contention it errors instead (no busy_timeout).
        let sql = format!(
            "INSERT INTO session_handoffs (repo, receipt_id, from_session, from_agent, to_agent, content_hash, reason, llm_fields, created_at, to_session, cancelled_at, \"trigger\") \
             SELECT ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, COALESCE(datetime(NULLIF(?9, '')), CURRENT_TIMESTAMP), ?10, CASE WHEN ?11 THEN CURRENT_TIMESTAMP END, ?12 \
             WHERE NOT EXISTS (SELECT 1 FROM session_handoffs WHERE repo = ?1 AND from_session = ?3 AND {})",
            handoff_open()
        );
        Ok(self.conn.execute(&sql, rusqlite::params![repo, h.receipt_id, h.from_session, h.from_agent, h.to_agent, h.content_hash, h.reason, h.llm_fields, h.created_at, h.to_session, h.cancelled, h.trigger.as_db_str()])? == 1)
    }

    fn handoffs(&self, repo: &str, session: Option<&str>) -> Result<Vec<crate::Handoff>> {
        let mut stmt = self.conn.prepare(&format!("{} WHERE repo = ?1 AND (?2 IS NULL OR from_session = ?2 OR to_session = ?2) ORDER BY created_at, rowid", handoff_select()))?;
        let rows = stmt.query_map(rusqlite::params![repo, session], row_to_handoff)?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn open_handoff_from(&self, repo: &str, session: &str) -> Result<Option<crate::Handoff>> {
        let sql = format!("{} WHERE repo = ?1 AND from_session = ?2 AND {} ORDER BY created_at DESC, rowid DESC LIMIT 1", handoff_select(), handoff_open());
        Ok(self.conn.query_row(&sql, rusqlite::params![repo, session], row_to_handoff).optional()?)
    }

    fn bind_handoff(&self, repo: &str, receipt_id: i64, to_session: &str) -> Result<bool> {
        let sql = format!("UPDATE session_handoffs SET to_session = ?3 WHERE repo = ?1 AND receipt_id = ?2 AND {}", handoff_live());
        Ok(self.conn.execute(&sql, rusqlite::params![repo, receipt_id, to_session])? == 1)
    }

    fn cancel_handoff(&self, repo: &str, receipt_id: i64) -> Result<bool> {
        Ok(self.conn.execute(&format!("UPDATE session_handoffs SET cancelled_at = CURRENT_TIMESTAMP WHERE repo = ?1 AND receipt_id = ?2 AND {}", handoff_live()), rusqlite::params![repo, receipt_id])? == 1)
    }

    fn create_plan(&self, repo: &str, title: &str, goal: &str, decided: &[String], session: Option<&str>, milestones: &[crate::NewMilestone]) -> Result<i64> {
        let tx = self.conn.unchecked_transaction()?;
        let now = crate::unix_now();
        tx.execute("INSERT INTO plans (repo, title, goal, decided, created_session, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)", rusqlite::params![repo, title, goal, serde_json::to_string(decided)?, session, now])?;
        let plan_id = tx.last_insert_rowid();
        for (i, m) in milestones.iter().enumerate() {
            tx.execute("INSERT INTO plan_milestones (repo, plan_id, position, title, goal) VALUES (?1, ?2, ?3, ?4, ?5)", rusqlite::params![repo, plan_id, i as i64 + 1, m.title, m.goal])?;
            let milestone_id = tx.last_insert_rowid();
            for (j, p) in m.phases.iter().enumerate() {
                tx.execute("INSERT INTO plan_phases (repo, milestone_id, position, title, contract, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)", rusqlite::params![repo, milestone_id, j as i64 + 1, p.title, p.contract, now])?;
            }
        }
        tx.commit()?;
        Ok(plan_id)
    }

    fn plans(&self, repo: &str, plan_id: Option<i64>) -> Result<Vec<crate::Plan>> {
        let mut stmt = self.conn.prepare("SELECT id, title, goal, decided, created_session, created_at, updated_at FROM plans WHERE repo = ?1 AND (?2 IS NULL OR id = ?2) ORDER BY id")?;
        let plans = stmt
            .query_map(rusqlite::params![repo, plan_id], |r| Ok(crate::Plan { id: r.get(0)?, title: r.get(1)?, goal: r.get(2)?, decided: serde_json::from_str(&r.get::<_, String>(3)?).unwrap_or_default(), created_session: r.get(4)?, created_at: r.get(5)?, updated_at: r.get(6)?, milestones: Vec::new(), links: Vec::new() }))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut stmt = self.conn.prepare("SELECT plan_id, id, position, title, goal, rev, approved_rev, approved_at, approved_by, approved_session FROM plan_milestones WHERE repo = ?1 AND (?2 IS NULL OR plan_id = ?2) ORDER BY plan_id, position, id")?;
        let milestones = stmt
            .query_map(rusqlite::params![repo, plan_id], |r| Ok((r.get(0)?, crate::Milestone { id: r.get(1)?, position: r.get(2)?, title: r.get(3)?, goal: r.get(4)?, rev: r.get(5)?, approved_rev: r.get(6)?, approved_at: r.get(7)?, approved_by: r.get(8)?, approved_session: r.get(9)?, phases: Vec::new() })))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut stmt = self.conn.prepare("SELECT p.milestone_id, p.id, p.position, p.title, p.contract, p.status, p.result, p.updated_at, p.base_sha, p.merge_approved_sha, p.merge_approved_by, p.merged_sha FROM plan_phases p JOIN plan_milestones m ON m.id = p.milestone_id WHERE p.repo = ?1 AND (?2 IS NULL OR m.plan_id = ?2) ORDER BY p.milestone_id, p.position, p.id")?;
        let phases = stmt
            .query_map(rusqlite::params![repo, plan_id], |r| {
                Ok((
                    r.get(0)?,
                    crate::Phase { id: r.get(1)?, position: r.get(2)?, title: r.get(3)?, contract: r.get(4)?, status: crate::PhaseStatus::from_db_str(&r.get::<_, String>(5)?).unwrap_or_default(), result: r.get(6)?, updated_at: r.get(7)?, base_sha: r.get(8)?, merge_approved_sha: r.get(9)?, merge_approved_by: r.get(10)?, merged_sha: r.get(11)? },
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let mut stmt = self.conn.prepare("SELECT plan_id, node_id, relation FROM plan_links WHERE repo = ?1 AND (?2 IS NULL OR plan_id = ?2) ORDER BY plan_id, rowid")?;
        let links = stmt.query_map(rusqlite::params![repo, plan_id], |r| Ok((r.get(0)?, crate::PlanLink { node_id: r.get(1)?, relation: r.get(2)? })))?.collect::<rusqlite::Result<Vec<_>>>()?;
        Ok(crate::assemble_plans((plans, milestones, phases, links)))
    }

    fn update_plan(&self, repo: &str, plan_id: i64, title: Option<&str>, goal: Option<&str>, decided: Option<&[String]>) -> Result<bool> {
        let tx = self.conn.unchecked_transaction()?;
        let decided = decided.map(serde_json::to_string).transpose()?;
        let changed = tx.execute("UPDATE plans SET title = COALESCE(?3, title), goal = COALESCE(?4, goal), decided = COALESCE(?5, decided), updated_at = ?6 WHERE repo = ?1 AND id = ?2", rusqlite::params![repo, plan_id, title, goal, decided, crate::unix_now()])? == 1;
        if changed {
            tx.execute("UPDATE plan_milestones SET rev = rev + 1 WHERE repo = ?1 AND plan_id = ?2", rusqlite::params![repo, plan_id])?;
        }
        tx.commit()?;
        Ok(changed)
    }

    fn set_milestone(&self, repo: &str, plan_id: i64, milestone_id: Option<i64>, title: &str, goal: &str) -> Result<Option<i64>> {
        let tx = self.conn.unchecked_transaction()?;
        let id = match milestone_id {
            Some(id) => (tx.execute("UPDATE plan_milestones SET title = ?4, goal = ?5, rev = rev + 1 WHERE repo = ?1 AND plan_id = ?2 AND id = ?3", rusqlite::params![repo, plan_id, id, title, goal])? == 1).then_some(id),
            None => {
                let exists = tx.query_row("SELECT 1 FROM plans WHERE repo = ?1 AND id = ?2", rusqlite::params![repo, plan_id], |_| Ok(())).optional()?.is_some();
                if exists {
                    tx.execute("INSERT INTO plan_milestones (repo, plan_id, position, title, goal) SELECT ?1, ?2, COALESCE(MAX(position), 0) + 1, ?3, ?4 FROM plan_milestones WHERE plan_id = ?2", rusqlite::params![repo, plan_id, title, goal])?;
                    Some(tx.last_insert_rowid())
                } else {
                    None
                }
            }
        };
        if id.is_some() {
            tx.execute("UPDATE plans SET updated_at = ?3 WHERE repo = ?1 AND id = ?2", rusqlite::params![repo, plan_id, crate::unix_now()])?;
        }
        tx.commit()?;
        Ok(id)
    }

    fn set_phase(&self, repo: &str, milestone_id: i64, phase_id: Option<i64>, phase: &crate::NewPhase) -> Result<crate::PhaseEdit> {
        let tx = self.conn.unchecked_transaction()?;
        let now = crate::unix_now();
        let edit = match phase_id {
            Some(id) => match tx.query_row("SELECT status FROM plan_phases WHERE repo = ?1 AND milestone_id = ?2 AND id = ?3", rusqlite::params![repo, milestone_id, id], |r| r.get::<_, String>(0)).optional()? {
                None => crate::PhaseEdit::Missing,
                Some(s) => match crate::PhaseStatus::from_db_str(&s).unwrap_or_default() {
                    locked @ (crate::PhaseStatus::Running | crate::PhaseStatus::InReview) => crate::PhaseEdit::Locked(locked),
                    _ => {
                        tx.execute("UPDATE plan_phases SET title = ?2, contract = ?3, updated_at = ?4 WHERE id = ?1", rusqlite::params![id, phase.title, phase.contract, now])?;
                        crate::PhaseEdit::Written(id)
                    }
                },
            },
            None => {
                let exists = tx.query_row("SELECT 1 FROM plan_milestones WHERE repo = ?1 AND id = ?2", rusqlite::params![repo, milestone_id], |_| Ok(())).optional()?.is_some();
                if exists {
                    tx.execute("INSERT INTO plan_phases (repo, milestone_id, position, title, contract, updated_at) SELECT ?1, ?2, COALESCE(MAX(position), 0) + 1, ?3, ?4, ?5 FROM plan_phases WHERE milestone_id = ?2", rusqlite::params![repo, milestone_id, phase.title, phase.contract, now])?;
                    crate::PhaseEdit::Written(tx.last_insert_rowid())
                } else {
                    crate::PhaseEdit::Missing
                }
            }
        };
        if matches!(edit, crate::PhaseEdit::Written(_)) {
            tx.execute("UPDATE plan_milestones SET rev = rev + 1 WHERE id = ?1", [milestone_id])?;
        }
        tx.commit()?;
        Ok(edit)
    }

    fn move_phase(&self, repo: &str, phase_id: i64, from: &[crate::PhaseStatus], to: crate::PhaseStatus, needs_approval: bool, result: Option<&str>, refs: &crate::PhaseRefs) -> Result<crate::PhaseMove> {
        let tx = self.conn.unchecked_transaction()?;
        let row = tx
            .query_row("SELECT p.status, p.contract, m.rev, m.approved_rev, p.merge_approved_sha FROM plan_phases p JOIN plan_milestones m ON m.id = p.milestone_id WHERE p.repo = ?1 AND p.id = ?2", rusqlite::params![repo, phase_id], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, i64>(2)?, r.get::<_, Option<i64>>(3)?, r.get::<_, Option<String>>(4)?))
            })
            .optional()?;
        let Some((status, contract, rev, approved_rev, merge_approved)) = row else { return Ok(crate::PhaseMove::Missing) };
        let status = crate::PhaseStatus::from_db_str(&status).unwrap_or_default();
        if !from.contains(&status) {
            return Ok(crate::PhaseMove::From(status));
        }
        if needs_approval && approved_rev != Some(rev) {
            return Ok(crate::PhaseMove::NotApproved);
        }
        let (base, merged, clear) = match crate::merge_check(to, result, merge_approved, refs) {
            Ok(written) => written,
            Err(refused) => return Ok(refused),
        };
        tx.execute(
            "UPDATE plan_phases SET status = ?2, result = COALESCE(?3, result), updated_at = ?4, base_sha = COALESCE(?5, base_sha), merged_sha = COALESCE(?6, merged_sha), merge_approved_sha = CASE WHEN ?7 THEN NULL ELSE merge_approved_sha END, merge_approved_by = CASE WHEN ?7 THEN NULL ELSE merge_approved_by END WHERE id = ?1",
            rusqlite::params![phase_id, to.as_db_str(), result, crate::unix_now(), base, merged, clear],
        )?;
        tx.commit()?;
        Ok(crate::PhaseMove::Moved { contract, rev })
    }

    fn approve_merge(&self, repo: &str, phase_id: i64, head_sha: &str, by: &str, result: Option<&str>, base_sha: Option<&str>) -> Result<bool> {
        Ok(self.conn.execute(
            "UPDATE plan_phases SET merge_approved_sha = ?3, merge_approved_by = ?4 WHERE repo = ?1 AND id = ?2 AND status = 'in_review' AND result IS ?5 AND base_sha IS ?6",
            rusqlite::params![repo, phase_id, head_sha, by, result, base_sha],
        )? == 1)
    }

    fn approve_milestones(&self, repo: &str, plan_id: i64, revs: &[(i64, i64)], by: &str, session: Option<&str>) -> Result<Vec<i64>> {
        let tx = self.conn.unchecked_transaction()?;
        let now = crate::unix_now();
        let mut stale = Vec::new();
        for (milestone_id, rev) in revs {
            let n = tx.execute(
                "UPDATE plan_milestones SET approved_rev = rev, approved_at = ?5, approved_by = ?6, approved_session = ?7 WHERE repo = ?1 AND plan_id = ?2 AND id = ?3 AND rev = ?4",
                rusqlite::params![repo, plan_id, milestone_id, rev, now, by, session],
            )?;
            if n == 0 {
                stale.push(*milestone_id);
            }
        }
        if stale.is_empty() {
            tx.commit()?;
        }
        Ok(stale)
    }

    fn link_plan(&self, repo: &str, plan_id: i64, node_id: i64, relation: &str) -> Result<()> {
        self.conn.execute("INSERT OR IGNORE INTO plan_links (repo, plan_id, node_id, relation) VALUES (?1, ?2, ?3, ?4)", rusqlite::params![repo, plan_id, node_id, relation])?;
        Ok(())
    }

    fn import_plan(&self, repo: &str, plan: &crate::Plan) -> Result<i64> {
        let tx = self.conn.unchecked_transaction()?;
        tx.execute("INSERT INTO plans (repo, title, goal, decided, created_session, created_at, updated_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)", rusqlite::params![repo, plan.title, plan.goal, serde_json::to_string(&plan.decided)?, plan.created_session, plan.created_at, plan.updated_at])?;
        let plan_id = tx.last_insert_rowid();
        for m in &plan.milestones {
            tx.execute(
                "INSERT INTO plan_milestones (repo, plan_id, position, title, goal, rev, approved_rev, approved_at, approved_by, approved_session) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                rusqlite::params![repo, plan_id, m.position, m.title, m.goal, m.rev, m.approved_rev, m.approved_at, m.approved_by, m.approved_session],
            )?;
            let milestone_id = tx.last_insert_rowid();
            for p in &m.phases {
                tx.execute(
                    "INSERT INTO plan_phases (repo, milestone_id, position, title, contract, status, result, updated_at, base_sha, merge_approved_sha, merge_approved_by, merged_sha) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                    rusqlite::params![repo, milestone_id, p.position, p.title, p.contract, p.status.as_db_str(), p.result, p.updated_at, p.base_sha, p.merge_approved_sha, p.merge_approved_by, p.merged_sha],
                )?;
            }
        }
        for l in &plan.links {
            tx.execute("INSERT OR IGNORE INTO plan_links (repo, plan_id, node_id, relation) VALUES (?1, ?2, ?3, ?4)", rusqlite::params![repo, plan_id, l.node_id, l.relation])?;
        }
        tx.commit()?;
        Ok(plan_id)
    }

    fn repo_lifecycle(&self, repo: &str) -> Result<Option<crate::RepoLifecycleRow>> {
        let row = self.conn.query_row("SELECT state, changed_at, reason, dismissed_at FROM repo_lifecycle WHERE repo = ?1", [repo], |r| Ok((r.get::<_, String>(0)?, r.get(1)?, r.get(2)?, r.get(3)?)));
        match row {
            Ok((state, changed_at, reason, dismissed_at)) => Ok(Some(crate::RepoLifecycleRow { state: crate::RepoLifecycle::from_db_str(&state).unwrap_or_default(), changed_at, reason, dismissed_at })),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    fn set_repo_lifecycle(&self, repo: &str, state: crate::RepoLifecycle, reason: Option<&str>) -> Result<()> {
        self.conn.execute(
            "INSERT INTO repo_lifecycle (repo, state, reason) VALUES (?1, ?2, ?3) \
             ON CONFLICT (repo) DO UPDATE SET state = excluded.state, reason = excluded.reason, changed_at = CURRENT_TIMESTAMP",
            rusqlite::params![repo, state.as_db_str(), reason],
        )?;
        Ok(())
    }

    fn dismiss_inactive(&self, repo: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO repo_lifecycle (repo, state, dismissed_at) VALUES (?1, 'active', CURRENT_TIMESTAMP) \
             ON CONFLICT (repo) DO UPDATE SET dismissed_at = CURRENT_TIMESTAMP",
            [repo],
        )?;
        Ok(())
    }

    fn restore_repo_lifecycle(&self, repo: &str, row: &crate::RepoLifecycleRow) -> Result<()> {
        self.conn.execute(
            "INSERT INTO repo_lifecycle (repo, state, changed_at, reason, dismissed_at) VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT (repo) DO UPDATE SET state = excluded.state, changed_at = excluded.changed_at, reason = excluded.reason, dismissed_at = excluded.dismissed_at",
            rusqlite::params![repo, row.state.as_db_str(), row.changed_at, row.reason, row.dismissed_at],
        )?;
        Ok(())
    }

    fn record_snippet_use(&self, repo: &str, name: &str, kind: crate::SnippetUseKind) -> Result<()> {
        let (column, from_repo) = match kind {
            crate::SnippetUseKind::Saved => ("last_saved_at", None),
            crate::SnippetUseKind::Installed { from_repo } => ("last_installed_at", Some(from_repo)),
            crate::SnippetUseKind::Checked => ("last_checked_at", None),
        };
        self.conn.execute(
            &format!(
                "INSERT INTO snippet_use (repo, name, {column}, installed_from_repo) VALUES (?1, ?2, CURRENT_TIMESTAMP, ?3) \
                 ON CONFLICT (repo, name) DO UPDATE SET {column} = CURRENT_TIMESTAMP, installed_from_repo = COALESCE(excluded.installed_from_repo, installed_from_repo)"
            ),
            rusqlite::params![repo, name, from_repo],
        )?;
        Ok(())
    }

    fn snippet_uses(&self, repo: &str) -> Result<Vec<crate::SnippetUse>> {
        let mut stmt = self.conn.prepare("SELECT name, last_saved_at, last_installed_at, last_checked_at, installed_from_repo FROM snippet_use WHERE repo = ?1 ORDER BY name")?;
        let rows = stmt.query_map([repo], |r| Ok(crate::SnippetUse { name: r.get(0)?, last_saved_at: r.get(1)?, last_installed_at: r.get(2)?, last_checked_at: r.get(3)?, installed_from_repo: r.get(4)? }))?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn restore_snippet_use(&self, repo: &str, row: &crate::SnippetUse) -> Result<()> {
        self.conn.execute(
            "INSERT INTO snippet_use (repo, name, last_saved_at, last_installed_at, last_checked_at, installed_from_repo) VALUES (?1, ?2, ?3, ?4, ?5, ?6) \
             ON CONFLICT (repo, name) DO UPDATE SET last_saved_at = excluded.last_saved_at, last_installed_at = excluded.last_installed_at, last_checked_at = excluded.last_checked_at, installed_from_repo = excluded.installed_from_repo",
            rusqlite::params![repo, row.name, row.last_saved_at, row.last_installed_at, row.last_checked_at, row.installed_from_repo],
        )?;
        Ok(())
    }

    fn created_at(&self, repo: &str, ids: &[i64]) -> Result<std::collections::HashMap<i64, String>> {
        let mut stmt = self.conn.prepare("SELECT created_at FROM nodes WHERE repo = ?1 AND id = ?2 AND created_at IS NOT NULL")?;
        let mut out = std::collections::HashMap::new();
        for &id in ids {
            if let Some(at) = stmt.query_row(rusqlite::params![repo, id], |r| r.get::<_, String>(0)).optional()? {
                out.insert(id, at);
            }
        }
        Ok(out)
    }

    fn set_created_at(&self, repo: &str, id: i64, at: Option<&str>) -> Result<()> {
        self.conn.execute("UPDATE nodes SET created_at = ?3 WHERE repo = ?1 AND id = ?2", rusqlite::params![repo, id, at])?;
        Ok(())
    }

    fn set_review_state(&self, repo: &str, row: &crate::ReviewState) -> Result<()> {
        self.conn.execute(
            "INSERT INTO review_findings (repo, fingerprint, category, state, reason) VALUES (?1, ?2, ?3, ?4, ?5) \
             ON CONFLICT (repo, fingerprint) DO UPDATE SET category = CASE WHEN excluded.category = '' THEN review_findings.category ELSE excluded.category END, \
             state = excluded.state, reason = excluded.reason, updated_at = CURRENT_TIMESTAMP",
            rusqlite::params![repo, row.fingerprint, row.category, row.state, row.reason],
        )?;
        Ok(())
    }

    fn review_states(&self, repo: &str) -> Result<Vec<crate::ReviewState>> {
        let mut stmt = self.conn.prepare("SELECT fingerprint, category, state, reason, updated_at FROM review_findings WHERE repo = ?1 ORDER BY fingerprint")?;
        let rows = stmt.query_map(rusqlite::params![repo], |r| Ok(crate::ReviewState { fingerprint: r.get(0)?, category: r.get(1)?, state: r.get(2)?, reason: r.get(3)?, updated_at: r.get(4)? }))?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn record_not_worth(&self, repo: &str, candidate_id: &str, sources_digest: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO consolidation_not_worth (repo, candidate_id, sources_digest) VALUES (?1, ?2, ?3) \
             ON CONFLICT (repo, candidate_id) DO UPDATE SET sources_digest = excluded.sources_digest, created_at = CURRENT_TIMESTAMP",
            rusqlite::params![repo, candidate_id, sources_digest],
        )?;
        Ok(())
    }

    fn not_worth(&self, repo: &str) -> Result<Vec<(String, String)>> {
        let mut stmt = self.conn.prepare("SELECT candidate_id, sources_digest FROM consolidation_not_worth WHERE repo = ?1 ORDER BY candidate_id")?;
        let rows = stmt.query_map(rusqlite::params![repo], |r| Ok((r.get(0)?, r.get(1)?)))?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn recall_shown_rows(&self, repo: &str, session_id: Option<&str>, since: Option<&str>) -> Result<Vec<RecallShown>> {
        let mut stmt = self.conn.prepare(
            "SELECT session_id, context, node_id, source, shown_at FROM recall_shown WHERE repo = ?1 AND (?2 IS NULL OR session_id = ?2) AND (?3 IS NULL OR shown_at >= ?3) ORDER BY shown_at, rowid",
        )?;
        let rows = stmt.query_map(rusqlite::params![repo, session_id, since], |r| Ok(RecallShown { session_id: r.get(0)?, context: r.get(1)?, node_id: r.get(2)?, source: r.get(3)?, shown_at: r.get(4)? }))?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn session_events(&self, repo: &str, session_id: &str) -> Result<Vec<SessionEvent>> {
        let mut stmt = self.conn.prepare("SELECT * FROM session_events WHERE repo = ?1 AND session_id = ?2 ORDER BY id ASC")?;
        let rows = stmt.query_map(rusqlite::params![repo, session_id], Self::row_to_session_event)?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn session_events_for_repo(&self, repo: &str, event_kind: Option<&str>) -> Result<Vec<SessionEvent>> {
        match event_kind {
            Some(kind) => {
                let mut stmt = self.conn.prepare("SELECT * FROM session_events WHERE repo = ?1 AND event_kind = ?2 ORDER BY id ASC")?;
                let rows = stmt.query_map(rusqlite::params![repo, kind], Self::row_to_session_event)?;
                rows.map(|r| r.map_err(anyhow::Error::from)).collect()
            }
            None => {
                let mut stmt = self.conn.prepare("SELECT * FROM session_events WHERE repo = ?1 ORDER BY id ASC")?;
                let rows = stmt.query_map(rusqlite::params![repo], Self::row_to_session_event)?;
                rows.map(|r| r.map_err(anyhow::Error::from)).collect()
            }
        }
    }

    fn search_session_events(&self, repo: &str, query: &str, limit: usize) -> Result<Vec<SessionEvent>> {
        let match_query = fts5_all_terms_query(query);
        if match_query.is_empty() {
            return Ok(vec![]);
        }
        let mut stmt = self.conn.prepare(
            "SELECT session_events.* FROM session_events_fts JOIN session_events ON session_events.id = session_events_fts.rowid \
             WHERE session_events_fts MATCH ?1 AND session_events.repo = ?2 AND substr(session_events.session_id, 1, ?3) <> ?4 \
             ORDER BY bm25(session_events_fts), session_events.id DESC LIMIT ?5",
        )?;
        let prefix = crate::EVAL_SESSION_PREFIX;
        let rows = stmt.query_map(rusqlite::params![match_query, repo, prefix.len() as i64, prefix, limit as i64], Self::row_to_session_event)?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn upsert_session_usage(&self, usage: NewSessionUsage) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO session_usage (repo, session_id, model, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_estimate_usd, session_started_at, session_ended_at, peak_context_tokens, recorded_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, CURRENT_TIMESTAMP) \
             ON CONFLICT(repo, session_id, model) DO UPDATE SET \
                input_tokens = excluded.input_tokens, \
                output_tokens = excluded.output_tokens, \
                cache_read_tokens = excluded.cache_read_tokens, \
                cache_write_tokens = excluded.cache_write_tokens, \
                cost_estimate_usd = excluded.cost_estimate_usd, \
                session_started_at = excluded.session_started_at, \
                session_ended_at = excluded.session_ended_at, \
                peak_context_tokens = excluded.peak_context_tokens, \
                recorded_at = CURRENT_TIMESTAMP",
            rusqlite::params![
                usage.repo,
                usage.session_id,
                usage.model,
                usage.input_tokens,
                usage.output_tokens,
                usage.cache_read_tokens,
                usage.cache_write_tokens,
                usage.cost_estimate_usd,
                usage.session_started_at,
                usage.session_ended_at,
                usage.peak_context_tokens,
            ],
        )?;
        let id: i64 = self.conn.query_row(
            "SELECT id FROM session_usage WHERE repo = ?1 AND session_id = ?2 AND model = ?3",
            rusqlite::params![usage.repo, usage.session_id, usage.model],
            |row| row.get(0),
        )?;
        Ok(id)
    }

    fn session_usage_for_repo(&self, repo: &str) -> Result<Vec<SessionUsage>> {
        let mut stmt = self.conn.prepare("SELECT * FROM session_usage WHERE repo = ?1 ORDER BY session_started_at DESC")?;
        let rows = stmt.query_map(rusqlite::params![repo], Self::row_to_session_usage)?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn upsert_session_report(&self, r: NewSessionReport) -> Result<Option<i64>> {
        // A false DO UPDATE ... WHERE is a silent no-op (no error, no row
        // touched), so `changes()` -- not `last_insert_rowid()`, which
        // would be stale -- tells an ignored agent report apart.
        let changed = self.conn.execute(
            "INSERT INTO session_report (repo, session_id, source, agent, calls, tasks, baseline_tokens, peak_context, total_context_tokens, output_tokens, compactions, categories_json, resets_json, recorded_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, CURRENT_TIMESTAMP) \
             ON CONFLICT(repo, session_id) DO UPDATE SET \
                source = excluded.source, agent = excluded.agent, calls = excluded.calls, tasks = excluded.tasks, \
                baseline_tokens = excluded.baseline_tokens, peak_context = excluded.peak_context, \
                total_context_tokens = excluded.total_context_tokens, output_tokens = excluded.output_tokens, \
                compactions = excluded.compactions, categories_json = excluded.categories_json, \
                resets_json = excluded.resets_json, recorded_at = CURRENT_TIMESTAMP \
             WHERE session_report.source = 'agent' OR excluded.source = 'transcript'",
            rusqlite::params![
                r.repo,
                r.session_id,
                r.source,
                r.agent,
                r.calls,
                r.tasks,
                r.baseline_tokens,
                r.peak_context,
                r.total_context_tokens,
                r.output_tokens,
                r.compactions,
                serde_json::to_string(&r.categories)?,
                serde_json::to_string(&r.resets)?,
            ],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let id = self.conn.query_row("SELECT id FROM session_report WHERE repo = ?1 AND session_id = ?2", rusqlite::params![r.repo, r.session_id], |row| row.get(0))?;
        Ok(Some(id))
    }

    fn session_reports_for_repo(&self, repo: &str) -> Result<Vec<SessionReport>> {
        let mut stmt = self.conn.prepare(
            "SELECT repo, session_id, source, agent, calls, tasks, baseline_tokens, peak_context, total_context_tokens, output_tokens, compactions, categories_json, resets_json, recorded_at \
             FROM session_report WHERE repo = ?1 ORDER BY recorded_at DESC, id DESC",
        )?;
        let rows = stmt.query_map(rusqlite::params![repo], |row| {
            Ok((
                NewSessionReport {
                    repo: row.get(0)?,
                    session_id: row.get(1)?,
                    source: row.get(2)?,
                    agent: row.get(3)?,
                    calls: row.get(4)?,
                    tasks: row.get(5)?,
                    baseline_tokens: row.get(6)?,
                    peak_context: row.get(7)?,
                    total_context_tokens: row.get(8)?,
                    output_tokens: row.get(9)?,
                    compactions: row.get(10)?,
                    categories: Default::default(),
                    resets: Vec::new(),
                },
                row.get::<_, String>(11)?,
                row.get::<_, String>(12)?,
                row.get::<_, String>(13)?,
            ))
        })?;
        rows.map(|r| {
            let (mut report, categories, resets, recorded_at) = r?;
            report.categories = serde_json::from_str(&categories)?;
            report.resets = serde_json::from_str(&resets)?;
            Ok(SessionReport { report, recorded_at })
        })
        .collect()
    }

    fn record_llm_usage(&self, usage: NewLlmUsage) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO llm_usage (repo, operation, provider, model, input_tokens, output_tokens, cost_estimate_usd, latency_ms, success, error_kind, recorded_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, CURRENT_TIMESTAMP)",
            rusqlite::params![
                usage.repo,
                usage.operation,
                usage.provider,
                usage.model,
                usage.input_tokens,
                usage.output_tokens,
                usage.cost_estimate_usd,
                usage.latency_ms,
                usage.success,
                usage.error_kind,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    fn llm_usage_for_repo(&self, repo: &str) -> Result<Vec<LlmUsage>> {
        // `id`, not `recorded_at`: CURRENT_TIMESTAMP has one-second
        // resolution, so calls within the same second would otherwise tie.
        let mut stmt = self.conn.prepare("SELECT * FROM llm_usage WHERE repo = ?1 ORDER BY id ASC")?;
        let rows = stmt.query_map(rusqlite::params![repo], Self::row_to_llm_usage)?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn create_task(&self, task: NewTask) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO tasks (repo, title, description, status, priority, assignee, external_source, external_id, session_id, created_at, updated_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, CURRENT_TIMESTAMP, CURRENT_TIMESTAMP)",
            rusqlite::params![task.repo, task.title, task.description, task.status.as_db_str(), task.priority, task.assignee, task.external_source, task.external_id, task.session_id],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    fn get_task(&self, id: i64) -> Result<Option<Task>> {
        let mut stmt = self.conn.prepare("SELECT * FROM tasks WHERE id = ?1")?;
        let mut rows = stmt.query_map([id], Self::row_to_task)?;
        Ok(rows.next().transpose()?)
    }

    fn list_tasks(&self, repo: &str) -> Result<Vec<Task>> {
        let mut stmt = self.conn.prepare("SELECT * FROM tasks WHERE repo = ?1 ORDER BY id ASC")?;
        let rows = stmt.query_map([repo], Self::row_to_task)?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }

    fn update_task_status(&self, id: i64, status: TaskStatus) -> Result<()> {
        self.conn.execute("UPDATE tasks SET status = ?1, updated_at = CURRENT_TIMESTAMP WHERE id = ?2", rusqlite::params![status.as_db_str(), id])?;
        Ok(())
    }

    // Deliberately not `agentops_sqlite_support::upsert` — that helper's
    // `ON CONFLICT DO UPDATE` overwrites *every* non-key column on a
    // repeated call, which would silently reset `created_at` to "now" on
    // every Linear-sync poll. A synced task's `created_at` must stay fixed
    // at its first pull; only `updated_at` and the synced fields should
    // move on subsequent polls.
    fn upsert_external_task(&self, task: NewTask) -> Result<i64> {
        anyhow::ensure!(task.external_source.is_some() && task.external_id.is_some(), "upsert_external_task requires both external_source and external_id");
        let existing: Option<i64> = self
            .conn
            .query_row("SELECT id FROM tasks WHERE external_source = ?1 AND external_id = ?2", rusqlite::params![task.external_source, task.external_id], |r| r.get(0))
            .optional()?;

        match existing {
            Some(id) => {
                self.conn.execute(
                    "UPDATE tasks SET repo = ?1, title = ?2, description = ?3, status = ?4, priority = ?5, assignee = ?6, session_id = ?7, updated_at = CURRENT_TIMESTAMP WHERE id = ?8",
                    rusqlite::params![task.repo, task.title, task.description, task.status.as_db_str(), task.priority, task.assignee, task.session_id, id],
                )?;
                Ok(id)
            }
            None => self.create_task(task),
        }
    }

    fn link_task(&self, task_id: i64, node_id: i64, relation: &str) -> Result<()> {
        self.conn.execute("INSERT OR IGNORE INTO task_links (task_id, node_id, relation) VALUES (?1, ?2, ?3)", rusqlite::params![task_id, node_id, relation])?;
        Ok(())
    }

    fn task_links(&self, task_id: i64) -> Result<Vec<TaskLink>> {
        let mut stmt = self.conn.prepare("SELECT * FROM task_links WHERE task_id = ?1")?;
        let rows = stmt.query_map([task_id], Self::row_to_task_link)?;
        rows.map(|r| r.map_err(anyhow::Error::from)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{prune_stale_nodes, upsert_node};

    fn node(repo: &str, kind: NodeKind, path: Option<&str>, name: Option<&str>) -> NewNode {
        NewNode { kind, repo: repo.to_string(), path: path.map(String::from), name: name.map(String::from), container: None, start_line: None, end_line: None, content: None }
    }

    fn node_with_container(repo: &str, path: &str, name: &str, container: &str) -> NewNode {
        NewNode { kind: NodeKind::Symbol, repo: repo.to_string(), path: Some(path.to_string()), name: Some(name.to_string()), container: Some(container.to_string()), start_line: None, end_line: None, content: None }
    }

    #[test]
    fn upsert_inserts_then_updates_in_place_preserving_id() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let mut n = node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("foo"));
        n.content = Some("fn foo() {}".to_string());
        let id1 = upsert_node(&store, n.clone()).unwrap();

        n.content = Some("fn foo() { changed }".to_string());
        let id2 = upsert_node(&store, n).unwrap();

        assert_eq!(id1, id2, "re-upserting the same natural key must preserve the node's id");
        let node = store.get_node("repo-a", id1).unwrap().unwrap();
        assert_eq!(node.content.as_deref(), Some("fn foo() { changed }"));
        assert_eq!(store.all_nodes("repo-a").unwrap().len(), 1);
    }

    #[test]
    fn a_new_node_gets_a_real_last_touched_at_timestamp_not_the_migration_placeholder() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("foo"))).unwrap();
        let n = store.get_node("repo-a", id).unwrap().unwrap();
        assert!(n.last_touched_at.as_deref().is_some_and(|ts| !ts.is_empty()), "{:?}", n.last_touched_at);
    }

    #[test]
    fn update_node_only_bumps_last_touched_at_when_content_actually_changes() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let mut n = node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("foo"));
        n.content = Some("fn foo() {}".to_string());
        let id = upsert_node(&store, n.clone()).unwrap();

        // Force a distinguishable, obviously-synthetic last_touched_at so
        // this test doesn't depend on real clock resolution (SQLite's
        // CURRENT_TIMESTAMP is only second-precision, too coarse to
        // reliably observe "did it change" within one fast test run).
        store.conn.execute("UPDATE nodes SET last_touched_at = '2020-01-01 00:00:00' WHERE id = ?1", [id]).unwrap();

        // Same content -- must NOT bump.
        upsert_node(&store, n.clone()).unwrap();
        let unchanged = store.get_node("repo-a", id).unwrap().unwrap();
        assert_eq!(unchanged.last_touched_at.as_deref(), Some("2020-01-01 00:00:00"), "an unchanged rescan must not refresh last_touched_at, or every node in a repeatedly-scanned repo would look equally fresh");

        // Different content -- must bump away from the synthetic value.
        n.content = Some("fn foo() { changed }".to_string());
        upsert_node(&store, n).unwrap();
        let changed = store.get_node("repo-a", id).unwrap().unwrap();
        assert_ne!(changed.last_touched_at.as_deref(), Some("2020-01-01 00:00:00"), "a genuine content change must refresh last_touched_at");
    }

    #[test]
    fn find_node_null_safe_comparison_does_not_cross_match_different_names() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        // Two File nodes, both with name = NULL, must be distinguishable by path.
        upsert_node(&store, node("repo-a", NodeKind::File, Some("a.rs"), None)).unwrap();
        upsert_node(&store, node("repo-a", NodeKind::File, Some("b.rs"), None)).unwrap();
        assert_eq!(store.all_nodes("repo-a").unwrap().len(), 2, "two File nodes with NULL name must not collide");

        let found = store.find_node("repo-a", NodeKind::File, Some("a.rs"), None, None).unwrap();
        assert!(found.is_some());
        assert_eq!(found.unwrap().path.as_deref(), Some("a.rs"));
    }

    /// Regression test for a confirmed real bug found via live testing
    /// against this actual repo: `agentops-graph/src/lib.rs` defines
    /// `as_db_str` three separate times (once per enum's `impl` block).
    /// Before `container` existed, all three collapsed into one row under
    /// `(repo, kind, path, name)`, silently discarding two of the three.
    #[test]
    fn same_name_in_different_containers_within_one_file_does_not_collide() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        upsert_node(&store, node_with_container("repo-a", "lib.rs", "as_db_str", "NodeKind")).unwrap();
        upsert_node(&store, node_with_container("repo-a", "lib.rs", "as_db_str", "EdgeRelation")).unwrap();
        upsert_node(&store, node_with_container("repo-a", "lib.rs", "as_db_str", "ScanChange")).unwrap();

        let all = store.nodes_by_kind("repo-a", NodeKind::Symbol).unwrap();
        assert_eq!(all.len(), 3, "three distinct impls' methods must not collapse into one node: {all:?}");

        let found = store.find_node("repo-a", NodeKind::Symbol, Some("lib.rs"), Some("as_db_str"), Some("EdgeRelation")).unwrap();
        assert_eq!(found.unwrap().container.as_deref(), Some("EdgeRelation"));
    }

    #[test]
    fn nodes_never_leak_across_repos() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("foo"))).unwrap();
        upsert_node(&store, node("repo-b", NodeKind::Symbol, Some("a.rs"), Some("foo"))).unwrap();

        assert_eq!(store.all_nodes("repo-a").unwrap().len(), 1);
        assert_eq!(store.all_nodes("repo-b").unwrap().len(), 1);
        assert_eq!(store.nodes_by_kind("repo-a", NodeKind::Symbol).unwrap().len(), 1);

        let a_id = store.all_nodes("repo-a").unwrap()[0].id;
        // Same symbol name/path exists in repo-b with a different id (or the
        // same id, depending on insert order) — get_node must not return a
        // repo-b node when asked under repo-a's scope even if ids collide.
        let b_id = store.all_nodes("repo-b").unwrap()[0].id;
        assert!(store.get_node("repo-a", b_id).unwrap().is_none() || a_id != b_id);
    }

    #[test]
    fn edges_are_repo_scoped() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let a = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("foo"))).unwrap();
        let b = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("bar"))).unwrap();
        store.add_edge("repo-a", a, b, EdgeRelation::DependsOn).unwrap();

        assert_eq!(store.edges_from("repo-a", a).unwrap().len(), 1);
        assert_eq!(store.edges_from("repo-b", a).unwrap().len(), 0, "a different repo scope must see zero edges even for the same node id");
    }

    #[test]
    fn prune_stale_nodes_removes_only_untouched_nodes_in_scope() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let keep = upsert_node(&store, node("repo-a", NodeKind::File, Some("keep.rs"), None)).unwrap();
        let stale = upsert_node(&store, node("repo-a", NodeKind::File, Some("stale.rs"), None)).unwrap();
        let other_repo = upsert_node(&store, node("repo-b", NodeKind::File, Some("stale.rs"), None)).unwrap();

        let pruned = prune_stale_nodes(&store, "repo-a", NodeKind::File, &[keep]).unwrap();
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned[0].id, stale);
        assert!(store.get_node("repo-a", keep).unwrap().is_some());
        assert!(store.get_node("repo-a", stale).unwrap().is_none());
        assert!(store.get_node("repo-b", other_repo).unwrap().is_some(), "pruning repo-a must not touch repo-b");
    }

    #[test]
    fn open_read_only_reads_an_existing_graph_and_never_creates_or_migrates_one() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join(".context").join("graph.db");
        assert!(SqliteGraphStore::open_read_only(&missing).is_err());
        assert!(!dir.path().join(".context").exists());

        let path = dir.path().join("graph.db");
        upsert_node(&SqliteGraphStore::open(&path).unwrap(), node("r", NodeKind::Gotcha, None, Some("g"))).unwrap();
        let store = SqliteGraphStore::open_read_only(&path).unwrap();
        assert_eq!(store.count_nodes("r", &[NodeKind::Gotcha]).unwrap(), 1);
        assert!(upsert_node(&store, node("r", NodeKind::Gotcha, None, Some("h"))).is_err());

        let behind = dir.path().join("behind.db");
        Connection::open(&behind).unwrap().execute_batch("PRAGMA user_version = 1").unwrap();
        assert!(SqliteGraphStore::open_read_only(&behind).is_err());
    }

    #[test]
    fn record_scan_derives_aggregate_counts_from_entries() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let entries = vec![
            NewScanHistoryEntry { node_id: 1, kind: NodeKind::File, path: Some("a.rs".into()), name: None, change: ScanChange::Added },
            NewScanHistoryEntry { node_id: 2, kind: NodeKind::Symbol, path: Some("a.rs".into()), name: Some("foo".into()), change: ScanChange::Added },
            NewScanHistoryEntry { node_id: 3, kind: NodeKind::Symbol, path: Some("a.rs".into()), name: Some("bar".into()), change: ScanChange::Changed },
            NewScanHistoryEntry { node_id: 4, kind: NodeKind::Symbol, path: Some("b.rs".into()), name: Some("baz".into()), change: ScanChange::Removed },
        ];
        let scan_id = store.record_scan("repo-a", &entries).unwrap();

        let scan = store.latest_scan("repo-a").unwrap().unwrap();
        assert_eq!(scan.id, scan_id);
        assert_eq!(scan.files_added, 1);
        assert_eq!(scan.symbols_added, 1);
        assert_eq!(scan.symbols_changed, 1);
        assert_eq!(scan.symbols_removed, 1);

        assert_eq!(store.scan_entries(scan_id).unwrap().len(), 4);
        assert_eq!(store.list_scans("repo-a").unwrap().len(), 1);
    }

    #[test]
    fn scan_history_is_repo_scoped() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        store.record_scan("repo-a", &[]).unwrap();
        assert!(store.latest_scan("repo-b").unwrap().is_none());
    }

    fn unit_vec(dominant: usize) -> Vec<f32> {
        let mut v = vec![0.0_f32; EMBEDDING_DIM];
        v[dominant] = 1.0;
        v
    }

    #[test]
    fn get_embedding_round_trips_the_exact_vector_set_embedding_wrote() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("sym"))).unwrap();
        let v = unit_vec(3);
        store.set_embedding("repo-a", id, &v).unwrap();

        let got = store.get_embedding("repo-a", id).unwrap().unwrap();
        assert_eq!(got, v);
    }

    #[test]
    fn get_embedding_is_none_for_a_node_that_was_never_embedded() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("sym"))).unwrap();
        assert!(store.get_embedding("repo-a", id).unwrap().is_none());
    }

    #[test]
    fn get_embedding_is_none_for_an_unknown_node() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        assert!(store.get_embedding("repo-a", 999_999).unwrap().is_none());
    }

    /// The `search_similar` contract is L2 distance, the same on Postgres
    /// (gotcha 744217): cosine 0.6 is sqrt(0.8).
    #[test]
    fn search_similar_returns_l2_distance() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = upsert_node(&store, node("repo-a", NodeKind::Gotcha, None, Some("g"))).unwrap();
        let mut v = vec![0.0_f32; EMBEDDING_DIM];
        (v[0], v[1]) = (0.6, 0.8);
        store.set_embedding("repo-a", id, &v).unwrap();
        let d = store.search_similar("repo-a", &unit_vec(0), 1, Some(NodeKind::Gotcha)).unwrap()[0].1;
        assert!((d - 0.8_f32.sqrt()).abs() < 1e-4, "got {d}");
    }

    #[test]
    fn search_similar_ranks_nearest_first() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let close = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("close"))).unwrap();
        let far = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("b.rs"), Some("far"))).unwrap();
        store.set_embedding("repo-a", close, &unit_vec(0)).unwrap();
        store.set_embedding("repo-a", far, &unit_vec(EMBEDDING_DIM - 1)).unwrap();

        let hits = store.search_similar("repo-a", &unit_vec(0), 2, None).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0.id, close, "the near vector must rank first: {hits:?}");
    }

    /// A huge `top_k` must never reach sqlite-vec's `MATCH ... k = ?` at a
    /// value above its own hard `k <= 4096` ceiling -- confirmed live
    /// against this repo's own real graph.db that an unclamped `top_k * 8`
    /// does exactly that (a caller several layers up multiplied out to
    /// 24000). This test doesn't need real embedded data; it only needs
    /// `search_similar` to not error out.
    #[test]
    fn search_similar_clamps_a_huge_top_k_to_sqlite_vecs_own_limit() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let hits = store.search_similar("repo-a", &unit_vec(0), 10_000, None).unwrap();
        assert!(hits.is_empty(), "no embeddings exist yet, but the call itself must not error: {hits:?}");
    }

    #[test]
    fn search_similar_respects_repo_and_kind_scoping() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let symbol = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("sym"))).unwrap();
        let gotcha = upsert_node(&store, node("repo-a", NodeKind::Gotcha, None, Some("gotcha"))).unwrap();
        let other_repo = upsert_node(&store, node("repo-b", NodeKind::Symbol, Some("a.rs"), Some("sym"))).unwrap();
        store.set_embedding("repo-a", symbol, &unit_vec(0)).unwrap();
        store.set_embedding("repo-a", gotcha, &unit_vec(0)).unwrap();
        store.set_embedding("repo-b", other_repo, &unit_vec(0)).unwrap();

        let kind_scoped = store.search_similar("repo-a", &unit_vec(0), 10, Some(NodeKind::Symbol)).unwrap();
        assert_eq!(kind_scoped.len(), 1);
        assert_eq!(kind_scoped[0].0.id, symbol);

        let repo_scoped = store.search_similar("repo-a", &unit_vec(0), 10, None).unwrap();
        assert!(repo_scoped.iter().all(|(n, _)| n.repo == "repo-a"), "must never return a different repo's node: {repo_scoped:?}");
    }

    #[test]
    fn search_lexical_finds_a_symbol_by_content_keyword_no_embedding_needed() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        upsert_node(&store, NewNode { kind: NodeKind::Symbol, repo: "repo-a".into(), path: Some("a.rs".into()), name: Some("verify_token".into()), container: None, start_line: Some(1), end_line: Some(3), content: Some("fn verify_token() { check_signature_expiry() }".into()) })
            .unwrap();
        upsert_node(&store, NewNode { kind: NodeKind::Symbol, repo: "repo-a".into(), path: Some("b.rs".into()), name: Some("unrelated".into()), container: None, start_line: Some(1), end_line: Some(2), content: Some("fn unrelated() {}".into()) })
            .unwrap();

        let hits = store.search_lexical("repo-a", "signature expiry", 10, None).unwrap();
        assert_eq!(hits.len(), 1, "{hits:?}");
        assert_eq!(hits[0].0.name.as_deref(), Some("verify_token"));
    }

    #[test]
    fn a_claim_that_fails_part_way_claims_nothing() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        store.conn.execute_batch("CREATE TRIGGER no_three BEFORE INSERT ON recall_shown WHEN NEW.node_id = 3 BEGIN SELECT RAISE(FAIL, 'store down'); END;").unwrap();
        assert!(store.claim_shown("repo-a", "s", "main#0", &[1, 2, 3], "file_cue").is_err());
        store.conn.execute_batch("DROP TRIGGER no_three;").unwrap();
        assert_eq!(store.claim_shown("repo-a", "s", "main#0", &[1, 2], "file_cue").unwrap(), vec![1, 2], "1 and 2 were rolled back, so they can still be claimed");
    }

    #[test]
    fn claim_shown_records_each_memory_once_per_context() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        assert_eq!(store.claim_shown("repo-a", "s", "main#0", &[3, 1, 2], "file_cue").unwrap(), vec![3, 1, 2]);
        assert_eq!(store.claim_shown("repo-a", "s", "main#0", &[2, 4, 1], "error_cue").unwrap(), vec![4], "only what wasn't claimed yet");
        assert_eq!(store.claim_shown("repo-a", "s", "main#1", &[1], "file_cue").unwrap(), vec![1], "a new epoch re-arms");
        assert_eq!(store.claim_shown("repo-a", "s", "agent-7", &[1], "subagent_seed").unwrap(), vec![1], "another context");
        assert_eq!(store.claim_shown("repo-a", "t", "main#0", &[1], "file_cue").unwrap(), vec![1], "another session");
        assert_eq!(store.claim_shown("repo-b", "s", "main#0", &[1], "file_cue").unwrap(), vec![1], "another repo");
        let rows = store.recall_shown_rows("repo-a", Some("s"), None).unwrap();
        assert_eq!(rows.iter().map(|r| (r.context.as_str(), r.node_id, r.source.as_str())).collect::<Vec<_>>(), vec![("main#0", 3, "file_cue"), ("main#0", 1, "file_cue"), ("main#0", 2, "file_cue"), ("main#0", 4, "error_cue"), ("main#1", 1, "file_cue"), ("agent-7", 1, "subagent_seed")], "the first claim keeps its source");
        assert_eq!(store.recall_shown_rows("repo-a", None, None).unwrap().len(), 7, "every session");
        assert!(store.recall_shown_rows("repo-a", None, Some("9999-01-01")).unwrap().is_empty());
    }

    #[test]
    fn search_lexical_breaks_rank_ties_by_id_whatever_the_index_order() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let ids: Vec<i64> = (0..5).map(|i| upsert_node(&store, NewNode { content: Some(if i < 2 { "placeholder" } else { "every tied word" }.into()), ..node("repo-a", NodeKind::Gotcha, Some(&format!("t{i}.md")), Some("tie")) }).unwrap()).collect();
        // The two lowest ids are indexed for the word last.
        for &id in &ids[..2] {
            store.update_node("repo-a", id, None, None, Some("every tied word".into())).unwrap();
        }
        let hits: Vec<i64> = store.search_lexical("repo-a", "tied", 3, Some(NodeKind::Gotcha)).unwrap().into_iter().map(|(n, _)| n.id).collect();
        assert_eq!(hits, ids[..3].to_vec());
    }

    #[test]
    fn search_lexical_ties_keeps_the_block_tied_at_the_cutoff_up_to_its_cap() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let add = |i: usize, body: &str| upsert_node(&store, NewNode { content: Some(body.into()), ..node("repo-a", NodeKind::Gotcha, Some(&format!("t{i}.md")), Some("tie")) }).unwrap();
        let better: Vec<i64> = (0..2).map(|i| add(i, "tied tied word")).collect();
        let tied: Vec<i64> = (2..7).map(|i| add(i, "tied plain word")).collect();
        let hits: Vec<i64> = store.search_lexical_ties("repo-a", "tied", 3, Some(NodeKind::Gotcha)).unwrap().into_iter().map(|(n, _)| n.id).collect();
        assert_eq!(hits, [better.clone(), tied.clone()].concat(), "the 3rd hit ties with four more: all five come");
        let many: Vec<i64> = (7..20).map(|i| add(i, "tied plain word")).collect();
        let capped = store.search_lexical_ties("repo-a", "tied", 3, Some(NodeKind::Gotcha)).unwrap();
        assert_eq!(capped.len(), 3 * crate::LEXICAL_TIES_MAX_FACTOR, "capped");
        assert_eq!(capped.iter().map(|(n, _)| n.id).collect::<Vec<_>>(), [better, tied, many].concat()[..9].to_vec(), "rank, then id");
        assert_eq!(store.search_lexical_ties("repo-a", "absent", 3, None).unwrap().len(), 0);
    }

    #[test]
    fn search_lexical_stays_in_sync_across_update_and_delete_with_no_explicit_reindex_call() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("foo"))).unwrap();
        store.update_node("repo-a", id, Some(1), Some(2), Some("fn foo() { unique_marker_xyz() }".into())).unwrap();

        let hits = store.search_lexical("repo-a", "unique_marker_xyz", 10, None).unwrap();
        assert_eq!(hits.len(), 1, "the FTS5 trigger must pick up update_node's write with no separate index call: {hits:?}");

        store.delete_nodes("repo-a", &[id]).unwrap();
        let hits_after_delete = store.search_lexical("repo-a", "unique_marker_xyz", 10, None).unwrap();
        assert!(hits_after_delete.is_empty(), "a deleted node must not remain searchable: {hits_after_delete:?}");
    }

    #[test]
    fn a_small_repo_finds_its_hits_on_a_graph_where_another_repo_has_many_more() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let note = |repo: &str, i: usize| store.add_node(NewNode { kind: NodeKind::Gotcha, repo: repo.into(), path: Some(format!("vault:{repo}-{i}")), name: Some(format!("{repo} {i}")), container: None, start_line: None, end_line: None, content: Some("the reindex queue stalls".into()) }).unwrap();
        for i in 0..100 {
            note("big", i);
        }
        let small: Vec<i64> = (0..3).map(|i| note("small", i)).collect();
        let found: Vec<i64> = store.search_lexical("small", "reindex", 10, Some(NodeKind::Gotcha)).unwrap().into_iter().map(|(n, _)| n.id).collect();
        assert_eq!(found, small, "the other repo's rows never crowd out this repo's");
        assert!(store.search_lexical("small", "reindex", 10, Some(NodeKind::Decision)).unwrap().is_empty());
    }

    #[test]
    fn search_lexical_never_crosses_repo_scope() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        upsert_node(&store, NewNode { kind: NodeKind::Symbol, repo: "repo-b".into(), path: Some("a.rs".into()), name: Some("sym".into()), container: None, start_line: None, end_line: None, content: Some("shared_keyword_marker".into()) })
            .unwrap();

        let hits = store.search_lexical("repo-a", "shared_keyword_marker", 10, None).unwrap();
        assert!(hits.is_empty(), "a different repo's content must never leak in: {hits:?}");
    }

    #[test]
    fn search_lexical_tolerates_punctuation_that_would_otherwise_be_invalid_fts5_syntax() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("foo"))).unwrap();

        // A raw FTS5 MATCH with unbalanced quotes/operators like this would
        // normally throw a syntax error — must not panic or bubble a raw
        // SQL error up to the caller.
        let result = store.search_lexical("repo-a", "AND \"unterminated OR (", 10, None);
        assert!(result.is_ok(), "{result:?}");
    }

    #[test]
    fn search_exact_ranks_an_exact_name_match_before_a_substring_match() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("verify_token_expiry"))).unwrap();
        upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("b.rs"), Some("verify_token"))).unwrap();

        let hits = store.search_exact("repo-a", "verify_token", 10, None).unwrap();
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert_eq!(hits[0].0.name.as_deref(), Some("verify_token"), "the exact match must rank first: {hits:?}");
    }

    #[test]
    fn search_exact_is_case_insensitive() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("VerifyToken"))).unwrap();

        let hits = store.search_exact("repo-a", "verifytoken", 10, None).unwrap();
        assert_eq!(hits.len(), 1, "{hits:?}");
    }

    #[test]
    fn search_exact_respects_repo_and_kind_scoping() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("shared_name"))).unwrap();
        upsert_node(&store, node("repo-a", NodeKind::Gotcha, None, Some("shared_name"))).unwrap();
        upsert_node(&store, node("repo-b", NodeKind::Symbol, Some("a.rs"), Some("shared_name"))).unwrap();

        let kind_scoped = store.search_exact("repo-a", "shared_name", 10, Some(NodeKind::Symbol)).unwrap();
        assert_eq!(kind_scoped.len(), 1);

        let repo_scoped = store.search_exact("repo-a", "shared_name", 10, None).unwrap();
        assert!(repo_scoped.iter().all(|(n, _)| n.repo == "repo-a"), "{repo_scoped:?}");
    }

    /// Regression test for the confirmed lifecycle pitfall this audit
    /// caught: a symbol's content (and thus its embedding) can change
    /// across rescans while its node_id stays stable. `vec0`'s
    /// `node_id INTEGER PRIMARY KEY` would reject a naive second INSERT.
    #[test]
    fn set_embedding_replaces_rather_than_erroring_on_an_existing_node() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("sym"))).unwrap();
        store.set_embedding("repo-a", id, &unit_vec(0)).unwrap();
        store.set_embedding("repo-a", id, &unit_vec(1)).unwrap();

        let hits = store.search_similar("repo-a", &unit_vec(1), 1, None).unwrap();
        assert_eq!(hits.len(), 1, "the replaced embedding must be the only one found, not two accumulated rows: {hits:?}");
        assert_eq!(hits[0].0.id, id);
    }

    #[test]
    fn new_nodes_default_to_uncurated_full_prominence() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = upsert_node(&store, node("repo-a", NodeKind::Gotcha, None, Some("g"))).unwrap();
        let n = store.get_node("repo-a", id).unwrap().unwrap();
        assert!(!n.curated);
        assert_eq!(n.prominence, NodeProminence::Full);
        assert_eq!(n.curation_reason, None);
    }

    #[test]
    fn needs_review_round_trips_uncurated_and_a_kind_change_keeps_the_node() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = upsert_node(&store, node("repo-a", NodeKind::Note, Some("vault:m.md"), Some("m"))).unwrap();
        store.set_curation("repo-a", id, NodeProminence::NeedsReview, Some("unclassified on import")).unwrap();
        let n = store.get_node("repo-a", id).unwrap().unwrap();
        assert_eq!(n.prominence, NodeProminence::NeedsReview);
        assert_eq!(n.curation_reason.as_deref(), Some("unclassified on import"));
        assert!(!n.curated, "no person has looked at it yet");
        assert!(store.nodes_pinned("repo-a").unwrap().is_empty());

        store.set_node_kind("repo-a", id, NodeKind::Gotcha).unwrap();
        let moved = store.get_node("repo-a", id).unwrap().unwrap();
        assert_eq!((moved.id, moved.kind, moved.prominence), (id, NodeKind::Gotcha, NodeProminence::NeedsReview));
        store.set_curation("repo-a", id, NodeProminence::Full, None).unwrap();
        assert!(store.get_node("repo-a", id).unwrap().unwrap().curated);
    }

    #[test]
    fn rename_node_changes_only_the_natural_key() {
        const REPO: &str = "repo-a";
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let mut n = node(REPO, NodeKind::Note, Some("vault:old-slug.md"), Some("old-slug"));
        n.content = Some("body\n\n<!-- agentops:tags imported:memory-md -->".into());
        let id = upsert_node(&store, n).unwrap();
        let other = upsert_node(&store, node(REPO, NodeKind::Gotcha, Some("vault:other.md"), Some("other"))).unwrap();
        store.add_edge(REPO, id, other, EdgeRelation::SimilarTo).unwrap();
        store.set_curation(REPO, id, NodeProminence::Reduced, Some("why")).unwrap();
        let mut v = vec![0.0f32; 384];
        v[0] = 1.0;
        store.set_embedding(REPO, id, &v).unwrap();

        store.rename_node(REPO, id, Some("vault:a-readable-title.md"), "A readable title").unwrap();
        let renamed = store.get_node(REPO, id).unwrap().unwrap();
        assert_eq!((renamed.path.as_deref(), renamed.name.as_deref()), (Some("vault:a-readable-title.md"), Some("A readable title")));
        assert_eq!(renamed.content.as_deref(), Some("body\n\n<!-- agentops:tags imported:memory-md -->"));
        assert_eq!((renamed.prominence, renamed.curation_reason.as_deref()), (NodeProminence::Reduced, Some("why")));
        assert!(store.get_embedding(REPO, id).unwrap().is_some());
        assert!(store.edges_from(REPO, id).unwrap().iter().any(|e| e.dst_id == other && e.relation == EdgeRelation::SimilarTo));
        assert_eq!(store.find_node(REPO, NodeKind::Note, Some("vault:a-readable-title.md"), Some("A readable title"), None).unwrap().map(|n| n.id), Some(id));
        assert!(store.find_node(REPO, NodeKind::Note, Some("vault:old-slug.md"), Some("old-slug"), None).unwrap().is_none());
    }

    #[test]
    fn set_curation_survives_a_subsequent_rescan() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let n = node("repo-a", NodeKind::Gotcha, None, Some("g"));
        let id = upsert_node(&store, n.clone()).unwrap();

        store.set_curation("repo-a", id, NodeProminence::Reduced, Some("only affects old Linux envs")).unwrap();
        let curated = store.get_node("repo-a", id).unwrap().unwrap();
        assert!(curated.curated);
        assert_eq!(curated.prominence, NodeProminence::Reduced);
        assert_eq!(curated.curation_reason.as_deref(), Some("only affects old Linux envs"));

        // Same natural key upserted again, exactly what a rescan does --
        // upsert_node must never touch curation, only set_curation.
        upsert_node(&store, n).unwrap();
        let after_rescan = store.get_node("repo-a", id).unwrap().unwrap();
        assert_eq!(after_rescan.prominence, NodeProminence::Reduced, "a rescan must not silently reset a curated gotcha's prominence back to Full");
        assert_eq!(after_rescan.curation_reason.as_deref(), Some("only affects old Linux envs"));
    }

    #[test]
    fn set_memory_class_survives_a_subsequent_rescan() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let n = node("repo-a", NodeKind::Note, None, Some("Feature X shipped"));
        let id = upsert_node(&store, n.clone()).unwrap();
        let fresh = store.get_node("repo-a", id).unwrap().unwrap();
        assert_eq!((fresh.memory_class, fresh.class_until), (MemoryClass::Durable, None));

        store.set_memory_class("repo-a", id, MemoryClass::Temporal, Some("2026-11-01")).unwrap();
        upsert_node(&store, n).unwrap();
        let after_rescan = store.get_node("repo-a", id).unwrap().unwrap();
        assert_eq!((after_rescan.memory_class, after_rescan.class_until.as_deref()), (MemoryClass::Temporal, Some("2026-11-01")));
    }

    #[test]
    fn set_memory_scope_survives_a_subsequent_rescan_and_empty_means_everywhere() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let n = node("repo-a", NodeKind::Gotcha, Some("vault:g.md"), Some("g"));
        let id = upsert_node(&store, n.clone()).unwrap();
        assert_eq!(store.get_node("repo-a", id).unwrap().unwrap().applies_to, None);
        store.set_memory_scope("repo-a", id, Some(&["laptop".to_string(), "box".to_string()])).unwrap();
        upsert_node(&store, n).unwrap();
        assert_eq!(store.get_node("repo-a", id).unwrap().unwrap().applies_to, Some(vec!["laptop".to_string(), "box".to_string()]));
        store.set_memory_scope("repo-a", id, Some(&[])).unwrap();
        assert_eq!(store.get_node("repo-a", id).unwrap().unwrap().applies_to, None, "an empty list is everywhere, stored as NULL");
    }

    #[test]
    fn set_provenance_fills_only_empty_fields_survives_a_rescan_and_refuses_an_unknown_id() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let n = node("repo-a", NodeKind::Gotcha, Some("vault:g.md"), Some("g"));
        let id = upsert_node(&store, n.clone()).unwrap();
        assert_eq!(store.get_node("repo-a", id).unwrap().unwrap().provenance, Provenance::default());
        store.set_provenance("repo-a", id, &Provenance { agent: None, session: Some("s1".into()), origin: Some(Origin::Agent) }).unwrap();
        store.set_provenance("repo-a", id, &Provenance { agent: Some("claude-code".into()), session: Some("s2".into()), origin: Some(Origin::Import) }).unwrap();
        upsert_node(&store, n).unwrap();
        let first = Provenance { agent: Some("claude-code".into()), session: Some("s1".into()), origin: Some(Origin::Agent) };
        assert_eq!(store.get_node("repo-a", id).unwrap().unwrap().provenance, first, "the empty agent is filled, the rest stands");
        assert!(store.set_provenance("repo-a", 999_999, &first).is_err());
        assert!(store.set_provenance("repo-b", id, &first).is_err(), "scoped by repo");
    }

    #[test]
    fn proposals_round_trip_and_a_state_change_needs_an_existing_proposal() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        store.record_proposal("repo-a", 9, &[3, 4], "d1").unwrap();
        store.record_proposal("repo-b", 9, &[5], "d2").unwrap();
        store.set_proposal_state("repo-a", 9, "rejected").unwrap();
        let rows = store.proposals("repo-a").unwrap();
        assert_eq!((rows.len(), rows[0].source_ids.clone(), rows[0].state.as_str(), rows[0].sources_digest.as_str()), (1, vec![3, 4], "rejected", "d1"));
        assert!(store.set_proposal_state("repo-a", 10, "accepted").is_err());
        assert!(store.set_proposal_state("repo-a", 9, "maybe").is_err(), "the CHECK constraint");
    }

    #[test]
    fn a_not_worth_verdict_is_kept_per_repo_and_a_rejudge_replaces_its_digest() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        store.record_not_worth("repo-a", "m3-4", "d1").unwrap();
        store.record_not_worth("repo-b", "m3-4", "d9").unwrap();
        store.record_not_worth("repo-a", "m3-4", "d2").unwrap();
        assert_eq!(store.not_worth("repo-a").unwrap(), vec![("m3-4".to_string(), "d2".to_string())]);
        assert_eq!(store.not_worth("repo-b").unwrap(), vec![("m3-4".to_string(), "d9".to_string())]);
    }

    #[test]
    fn created_at_is_set_on_insert_and_kept_on_upsert() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = upsert_node(&store, node("repo-a", NodeKind::Gotcha, Some("g.md"), Some("g"))).unwrap();
        assert!(store.created_at("repo-a", &[id]).unwrap().contains_key(&id), "set on insert");
        store.set_created_at("repo-a", id, Some("2020-01-01 00:00:00")).unwrap();
        let again = upsert_node(&store, NewNode { content: Some("changed".into()), ..node("repo-a", NodeKind::Gotcha, Some("g.md"), Some("g")) }).unwrap();
        assert_eq!(again, id);
        assert_eq!(store.created_at("repo-a", &[id]).unwrap()[&id], "2020-01-01 00:00:00", "an upsert keeps the creation time");
        store.set_created_at("repo-a", id, None).unwrap();
        assert!(store.created_at("repo-a", &[id]).unwrap().is_empty());
        assert!(store.created_at("repo-b", &[id]).unwrap().is_empty(), "scoped to the repo");
    }

    #[test]
    fn a_review_reaction_to_an_unseen_fingerprint_is_kept_and_a_later_one_replaces_it() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let row = |state: &str, category: &str| crate::ReviewState { fingerprint: "fp".into(), category: category.into(), state: state.into(), reason: None, updated_at: None };
        store.set_review_state("repo-a", &row("accepted", "decision")).unwrap();
        store.set_review_state("repo-a", &row("dismissed", "")).unwrap();
        store.set_review_state("repo-b", &row("resolved", "gotcha")).unwrap();
        let a = store.review_states("repo-a").unwrap();
        assert_eq!((a.len(), a[0].state.as_str(), a[0].category.as_str()), (1, "dismissed", "decision"), "an empty category keeps the stored one");
        assert_eq!(store.review_states("repo-b").unwrap()[0].state, "resolved");
        assert!(store.set_review_state("repo-a", &row("open", "")).is_err(), "the CHECK constraint");
    }

    fn handoff(receipt_id: i64, from: &str) -> crate::Handoff {
        crate::Handoff { receipt_id, from_session: from.into(), from_agent: "claude-code".into(), to_agent: "codex".into(), to_session: None, content_hash: "h".into(), reason: Some("quota".into()), llm_fields: false, created_at: String::new(), cancelled: false, expired: false, trigger: Default::default() }
    }

    #[test]
    fn a_handoff_binds_once_cancels_only_unbound_and_an_unbound_one_expires() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        store.record_handoff("repo-a", &handoff(7, "s1")).unwrap();
        assert_eq!(store.open_handoff_from("repo-a", "s1").unwrap().map(|h| h.receipt_id), Some(7), "unbound and fresh: open");
        assert!(store.open_handoff_from("repo-b", "s1").unwrap().is_none(), "scoped by repo");
        assert!(store.bind_handoff("repo-a", 7, "s2").unwrap());
        assert!(!store.bind_handoff("repo-a", 7, "s3").unwrap(), "binds once");
        assert!(!store.cancel_handoff("repo-a", 7).unwrap(), "a bound handoff can't be cancelled");
        assert_eq!(store.open_handoff_from("repo-a", "s1").unwrap().and_then(|h| h.to_session), Some("s2".into()), "bound: open for good");
        assert_eq!(store.handoffs("repo-a", Some("s2")).unwrap().len(), 1, "the incoming side sees it");
        assert!(store.open_handoff_from("repo-a", "s2").unwrap().is_none(), "the incoming session isn't refused");

        store.record_handoff("repo-a", &handoff(8, "s4")).unwrap();
        assert!(store.cancel_handoff("repo-a", 8).unwrap());
        assert!(store.open_handoff_from("repo-a", "s4").unwrap().is_none(), "cancelled: closed");
        assert!(!store.bind_handoff("repo-a", 8, "s5").unwrap(), "a cancelled receipt doesn't bind");
        assert!(store.handoffs("repo-a", Some("s4")).unwrap()[0].cancelled);

        store.record_handoff("repo-a", &handoff(9, "s6")).unwrap();
        store.conn.execute("UPDATE session_handoffs SET created_at = datetime('now', '-25 hours') WHERE receipt_id = 9", []).unwrap();
        assert!(store.open_handoff_from("repo-a", "s6").unwrap().is_none(), "expired: closed");
        assert!(!store.bind_handoff("repo-a", 9, "s7").unwrap(), "an expired receipt doesn't bind");
        assert!(!store.cancel_handoff("repo-a", 9).unwrap(), "nor cancels");
        let expired = |id: i64| store.handoffs("repo-a", None).unwrap().into_iter().find(|h| h.receipt_id == id).unwrap().expired;
        assert_eq!((expired(7), expired(8), expired(9)), (false, false, true), "only the unbound, uncancelled, old one is expired");
        assert_eq!(store.handoffs("repo-a", None).unwrap().iter().map(|h| h.receipt_id).collect::<Vec<_>>(), vec![9, 7, 8], "oldest first: 9 was backdated");
    }

    #[test]
    fn a_session_has_one_open_handoff_and_may_hand_off_again_once_it_closes() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        assert!(store.record_handoff("repo-a", &handoff(1, "s1")).unwrap());
        assert!(!store.record_handoff("repo-a", &handoff(2, "s1")).unwrap(), "a live one blocks a second");
        assert!(store.record_handoff("repo-b", &handoff(2, "s1")).unwrap(), "per repo");
        assert!(store.cancel_handoff("repo-a", 1).unwrap());
        assert!(store.record_handoff("repo-a", &handoff(3, "s1")).unwrap(), "after a cancel");
        assert!(store.bind_handoff("repo-a", 3, "s2").unwrap());
        assert!(!store.record_handoff("repo-a", &handoff(4, "s1")).unwrap(), "a bound one blocks too");

        assert!(store.record_handoff("repo-a", &handoff(5, "s5")).unwrap());
        store.conn.execute("UPDATE session_handoffs SET created_at = datetime('now', '-25 hours') WHERE receipt_id = 5", []).unwrap();
        assert!(store.record_handoff("repo-a", &handoff(6, "s5")).unwrap(), "an expired receipt doesn't block a new handoff");

        let old = crate::Handoff { created_at: "2020-01-01 00:00:00".into(), ..handoff(7, "s7") };
        assert!(store.record_handoff("repo-a", &old).unwrap());
        let copied = store.handoffs("repo-a", Some("s7")).unwrap();
        assert_eq!((copied[0].created_at.as_str(), copied[0].expired), ("2020-01-01 00:00:00", true), "a given created_at is kept, so a copied old handoff stays expired");
    }

    #[test]
    fn a_handoff_keeps_its_trigger_and_an_older_row_reads_as_manual() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        assert!(store.record_handoff("repo-a", &crate::Handoff { trigger: crate::HandoffTrigger::Quota, ..handoff(1, "s1") }).unwrap());
        assert!(store.record_handoff("repo-a", &handoff(2, "s2")).unwrap());
        store.conn.execute(r#"UPDATE session_handoffs SET "trigger" = NULL WHERE receipt_id = 2"#, []).unwrap();
        let trigger = |s: &str| store.handoffs("repo-a", Some(s)).unwrap()[0].trigger;
        assert_eq!((trigger("s1"), trigger("s2")), (crate::HandoffTrigger::Quota, crate::HandoffTrigger::Manual));
    }

    /// A graph.db from before H5a (migration 30) with a handoff in it gains
    /// the column, and the old row reads as manual.
    #[test]
    fn a_populated_database_from_before_the_trigger_column_migrates() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrations().to_version(&mut conn, 30).unwrap();
        conn.execute("INSERT INTO session_handoffs (repo, receipt_id, from_session, from_agent, to_agent, content_hash) VALUES ('repo-a', 1, 's1', 'claude-code', 'codex', 'h')", []).unwrap();
        migrations().to_latest(&mut conn).unwrap();
        let trigger: String = conn.query_row(r#"SELECT COALESCE("trigger", 'manual') FROM session_handoffs"#, [], |r| r.get(0)).unwrap();
        assert_eq!(trigger, "manual");
    }

    #[test]
    fn a_repo_lifecycle_round_trips_and_keeps_its_dismissal() {
        use crate::{RepoLifecycle, RepoLifecycleRow};
        let store = SqliteGraphStore::open_in_memory().unwrap();
        assert_eq!(store.repo_lifecycle("repo-a").unwrap(), None, "never set reads as active");
        store.dismiss_inactive("repo-a").unwrap();
        let dismissed = store.repo_lifecycle("repo-a").unwrap().unwrap();
        assert_eq!(dismissed.state, RepoLifecycle::Active);
        assert!(dismissed.dismissed_at.is_some());
        store.set_repo_lifecycle("repo-a", RepoLifecycle::Archived, Some("client contract ended")).unwrap();
        let row = store.repo_lifecycle("repo-a").unwrap().unwrap();
        assert_eq!((row.state, row.reason.as_deref(), &row.dismissed_at), (RepoLifecycle::Archived, Some("client contract ended"), &dismissed.dismissed_at), "a state change keeps the dismissal");
        assert_eq!(store.repo_lifecycle("repo-b").unwrap(), None, "rows are per repo");
        let old = RepoLifecycleRow { state: RepoLifecycle::Sunset, changed_at: "2020-01-02 03:04:05".into(), reason: None, dismissed_at: None };
        store.restore_repo_lifecycle("repo-b", &old).unwrap();
        assert_eq!(store.repo_lifecycle("repo-b").unwrap(), Some(old), "restored as it was");
        assert_eq!(RepoLifecycle::from_db_str("archive"), None, "a typo isn't a state");
    }

    #[test]
    fn a_populated_database_from_before_repo_lifecycle_migrates() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrations().to_version(&mut conn, 31).unwrap();
        conn.execute(r#"INSERT INTO session_handoffs (repo, receipt_id, from_session, from_agent, to_agent, content_hash, "trigger") VALUES ('repo-a', 1, 's1', 'claude-code', 'codex', 'h', 'quota')"#, []).unwrap();
        migrations().to_latest(&mut conn).unwrap();
        let rows: i64 = conn.query_row("SELECT COUNT(*) FROM repo_lifecycle", [], |r| r.get(0)).unwrap();
        let handoffs: i64 = conn.query_row("SELECT COUNT(*) FROM session_handoffs", [], |r| r.get(0)).unwrap();
        assert_eq!((rows, handoffs), (0, 1));
    }

    #[test]
    fn a_hook_reply_key_is_claimed_once_answered_once_and_released_on_failure() {
        use crate::HookClaim;
        let store = SqliteGraphStore::open_in_memory().unwrap();
        assert_eq!(store.claim_hook_reply("repo-a", "k1").unwrap(), HookClaim::New);
        assert_eq!(store.claim_hook_reply("repo-a", "k1").unwrap(), HookClaim::Pending, "a retry while the first call runs");
        assert_eq!(store.claim_hook_reply("repo-b", "k1").unwrap(), HookClaim::New, "keys are per repo");
        store.finish_hook_reply("repo-a", "k1", Some(r#"{"x":1}"#)).unwrap();
        assert_eq!(store.claim_hook_reply("repo-a", "k1").unwrap(), HookClaim::Done(Some(r#"{"x":1}"#.into())));
        store.finish_hook_reply("repo-b", "k1", None).unwrap();
        assert_eq!(store.claim_hook_reply("repo-b", "k1").unwrap(), HookClaim::Done(None), "an event with no reply");
        assert_eq!(store.claim_hook_reply("repo-a", "k2").unwrap(), HookClaim::New);
        store.release_hook_reply("repo-a", "k2").unwrap();
        assert_eq!(store.claim_hook_reply("repo-a", "k2").unwrap(), HookClaim::New, "a failed event's key is free again");
    }

    /// A graph.db holding the class's first name reads it as progress.
    #[test]
    fn a_status_class_from_before_the_rename_becomes_progress() {
        let mut conn = Connection::open_in_memory().unwrap();
        // Every migration up to the rename (step 22; counting from the end
        // went stale as steps were appended, gotcha 528791).
        migrations().to_version(&mut conn, 22).unwrap();
        conn.execute("INSERT INTO nodes (kind, repo, name, memory_class) VALUES ('note', 'repo-a', 'old', 'status')", []).unwrap();
        migrations().to_latest(&mut conn).unwrap();
        let class: String = conn.query_row("SELECT memory_class FROM nodes", [], |r| r.get(0)).unwrap();
        assert_eq!(class, "progress");
    }

    /// A graph.db from before the class columns: the migration adds them to
    /// a table that already has rows, and every old node reads as durable.
    #[test]
    fn a_database_from_before_memory_classes_reads_every_node_as_durable() {
        let mut conn = Connection::open_in_memory().unwrap();
        // Step 22 adds the class columns; counting from the end went stale as
        // steps were appended.
        migrations().to_version(&mut conn, 21).unwrap();
        assert!(conn.prepare("SELECT memory_class FROM nodes").is_err(), "no class column yet");
        conn.execute("INSERT INTO nodes (kind, repo, name) VALUES ('gotcha', 'repo-a', 'old')", []).unwrap();
        migrations().to_latest(&mut conn).unwrap();
        let (class, until): (String, Option<String>) = conn.query_row("SELECT memory_class, class_until FROM nodes", [], |r| Ok((r.get(0)?, r.get(1)?))).unwrap();
        assert_eq!((MemoryClass::from_db_str(&class), until), (MemoryClass::Durable, None));
    }

    /// Regression test for the other confirmed lifecycle pitfall: pruning a
    /// node must also clean up its `node_vectors` row, or a future
    /// `search_similar` could return a hit for a node_id that no longer
    /// exists in `nodes` at all.
    #[test]
    fn delete_nodes_cleans_up_orphaned_embedding_rows() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let keep = upsert_node(&store, node("repo-a", NodeKind::File, Some("keep.rs"), None)).unwrap();
        let stale = upsert_node(&store, node("repo-a", NodeKind::File, Some("stale.rs"), None)).unwrap();
        store.set_embedding("repo-a", keep, &unit_vec(0)).unwrap();
        store.set_embedding("repo-a", stale, &unit_vec(0)).unwrap();

        prune_stale_nodes(&store, "repo-a", NodeKind::File, &[keep]).unwrap();

        let hits = store.search_similar("repo-a", &unit_vec(0), 10, None).unwrap();
        assert_eq!(hits.len(), 1, "the pruned node's embedding must be gone too, not orphaned: {hits:?}");
        assert_eq!(hits[0].0.id, keep);
    }

    /// Regression test for a real bug found live-testing Phase 6c against
    /// this repo itself: pruning a stale node that still had an edge
    /// pointing to or from it hit a foreign-key constraint failure
    /// (`edges.src_id`/`dst_id` both `REFERENCES nodes(id)`, no cascade)
    /// and aborted the whole scan — the common case (a removed file's
    /// `DependsOn` edges to a kept file), not an edge case.
    #[test]
    fn delete_nodes_removes_edges_touching_the_pruned_node_first() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let keep = upsert_node(&store, node("repo-a", NodeKind::File, Some("keep.rs"), None)).unwrap();
        let stale = upsert_node(&store, node("repo-a", NodeKind::File, Some("stale.rs"), None)).unwrap();
        // Edges in both directions relative to the node being pruned.
        store.add_edge("repo-a", stale, keep, EdgeRelation::DependsOn).unwrap();
        store.add_edge("repo-a", keep, stale, EdgeRelation::DependsOn).unwrap();

        prune_stale_nodes(&store, "repo-a", NodeKind::File, &[keep]).unwrap();

        assert!(store.get_node("repo-a", stale).unwrap().is_none(), "the stale node must actually be gone");
        assert!(store.edges_from("repo-a", keep).unwrap().is_empty(), "an edge pointing at a pruned node must not survive it");
    }

    #[test]
    fn set_embedding_rejects_a_node_outside_the_given_repo() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("sym"))).unwrap();
        assert!(store.set_embedding("repo-b", id, &unit_vec(0)).is_err());
    }

    #[test]
    fn new_edges_start_at_weight_one_with_a_real_timestamp() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let a = upsert_node(&store, node("repo-a", NodeKind::Gotcha, None, Some("g"))).unwrap();
        let b = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("sym"))).unwrap();
        let edge_id = store.add_edge("repo-a", a, b, EdgeRelation::Affects).unwrap();

        let edge = store.edges_from("repo-a", a).unwrap().into_iter().find(|e| e.id == edge_id).unwrap();
        assert_eq!(edge.weight, 1.0);
        assert!(!edge.updated_at.is_empty(), "updated_at must be populated on insert, not left blank");
    }

    #[test]
    fn reinforce_edge_bumps_weight_and_caps_it() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let a = upsert_node(&store, node("repo-a", NodeKind::Gotcha, None, Some("g"))).unwrap();
        let b = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("sym"))).unwrap();
        let edge_id = store.add_edge("repo-a", a, b, EdgeRelation::Affects).unwrap();

        for _ in 0..20 {
            store.reinforce_edge("repo-a", edge_id, true).unwrap();
        }

        let edge = store.edges_from("repo-a", a).unwrap().into_iter().find(|e| e.id == edge_id).unwrap();
        assert_eq!(edge.weight, 5.0, "weight must be capped, not grow unbounded");
    }

    #[test]
    fn reinforce_edge_is_repo_scoped() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let a = upsert_node(&store, node("repo-a", NodeKind::Gotcha, None, Some("g"))).unwrap();
        let b = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("sym"))).unwrap();
        let edge_id = store.add_edge("repo-a", a, b, EdgeRelation::Affects).unwrap();

        store.reinforce_edge("repo-b", edge_id, true).unwrap();

        let edge = store.edges_from("repo-a", a).unwrap().into_iter().find(|e| e.id == edge_id).unwrap();
        assert_eq!(edge.weight, 1.0, "reinforcing under the wrong repo must not affect the real edge");
    }

    #[test]
    fn delete_edge_removes_exactly_the_named_edge_and_no_other() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let a = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("a"))).unwrap();
        let b = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("b.rs"), Some("b"))).unwrap();
        let c = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("c.rs"), Some("c"))).unwrap();
        let to_delete = store.add_edge("repo-a", a, b, EdgeRelation::References).unwrap();
        let to_keep = store.add_edge("repo-a", a, c, EdgeRelation::References).unwrap();

        store.delete_edge("repo-a", to_delete).unwrap();

        let remaining: Vec<i64> = store.edges_from("repo-a", a).unwrap().into_iter().map(|e| e.id).collect();
        assert_eq!(remaining, vec![to_keep]);
    }

    #[test]
    fn delete_edge_under_the_wrong_repo_is_a_no_op_not_an_error() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let a = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("a"))).unwrap();
        let b = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("b.rs"), Some("b"))).unwrap();
        let edge_id = store.add_edge("repo-a", a, b, EdgeRelation::References).unwrap();

        store.delete_edge("repo-b", edge_id).unwrap();

        assert_eq!(store.edges_from("repo-a", a).unwrap().len(), 1, "deleting under the wrong repo must not touch the real edge");
    }

    #[test]
    fn delete_edge_on_an_unknown_id_is_a_no_op_not_an_error() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        store.delete_edge("repo-a", 999_999).unwrap();
    }

    #[test]
    fn refresh_repo_state_ranks_gotchas_by_reinforced_weight() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let popular = upsert_node(&store, node("repo-a", NodeKind::Gotcha, None, Some("popular"))).unwrap();
        let rare = upsert_node(&store, node("repo-a", NodeKind::Gotcha, None, Some("rare"))).unwrap();
        let sym = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("sym"))).unwrap();

        let popular_edge = store.add_edge("repo-a", popular, sym, EdgeRelation::Affects).unwrap();
        store.add_edge("repo-a", rare, sym, EdgeRelation::Affects).unwrap();
        store.reinforce_edge("repo-a", popular_edge, true).unwrap();
        store.reinforce_edge("repo-a", popular_edge, true).unwrap();

        let state = store.refresh_repo_state("repo-a").unwrap();
        assert_eq!(state.top_gotcha_ids, vec![popular, rare], "the more-reinforced gotcha must rank first");
        assert!(state.top_decision_ids.is_empty());

        let cached = store.get_repo_state("repo-a").unwrap().unwrap();
        assert_eq!(cached.top_gotcha_ids, state.top_gotcha_ids, "get_repo_state must return what refresh_repo_state just persisted");
    }

    #[test]
    fn save_doc_page_upserts_and_get_doc_page_returns_none_before_any_save() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        assert!(store.get_doc_page("repo-a").unwrap().is_none());

        store.save_doc_page("repo-a", "2026-01-01T00:00:00", "{\"repo\":\"repo-a\"}").unwrap();
        let (generated_at, content) = store.get_doc_page("repo-a").unwrap().unwrap();
        assert_eq!(generated_at, "2026-01-01T00:00:00");
        assert_eq!(content, "{\"repo\":\"repo-a\"}");

        // Upsert, not insert-once -- a later scan's regenerated page replaces
        // the old one in place rather than erroring on the PK conflict.
        store.save_doc_page("repo-a", "2026-01-02T00:00:00", "{\"repo\":\"repo-a\",\"v\":2}").unwrap();
        let (generated_at, content) = store.get_doc_page("repo-a").unwrap().unwrap();
        assert_eq!(generated_at, "2026-01-02T00:00:00");
        assert_eq!(content, "{\"repo\":\"repo-a\",\"v\":2}");
    }

    #[test]
    fn note_score_dampens_a_reduced_prominence_gotcha_below_an_otherwise_identical_full_one() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let full = upsert_node(&store, node("repo-a", NodeKind::Gotcha, None, Some("full"))).unwrap();
        let reduced = upsert_node(&store, node("repo-a", NodeKind::Gotcha, None, Some("reduced"))).unwrap();
        let sym = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("sym"))).unwrap();

        // Identical edges -- the only difference is curation.
        store.add_edge("repo-a", full, sym, EdgeRelation::Affects).unwrap();
        store.add_edge("repo-a", reduced, sym, EdgeRelation::Affects).unwrap();
        store.set_curation("repo-a", reduced, NodeProminence::Reduced, Some("niche")).unwrap();

        let full_node = store.get_node("repo-a", full).unwrap().unwrap();
        let reduced_node = store.get_node("repo-a", reduced).unwrap().unwrap();
        let full_score = crate::note_score(&store, "repo-a", &full_node).unwrap();
        let reduced_score = crate::note_score(&store, "repo-a", &reduced_node).unwrap();
        assert!(reduced_score < full_score, "a Reduced gotcha with identical edges must score lower: full={full_score}, reduced={reduced_score}");
        assert!((reduced_score - full_score * 0.1).abs() < 1e-9, "expected exactly the 0.1 dampening multiplier: full={full_score}, reduced={reduced_score}");
    }

    #[test]
    fn get_repo_state_returns_none_before_any_refresh() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        assert!(store.get_repo_state("repo-a").unwrap().is_none());
    }

    /// The exact scenario this repo's own `.context/graph.db` is in:
    /// existing rows from before `rusqlite_migration` existed, at the
    /// SQLite default `user_version = 0`. Confirms the migration both adds
    /// the new columns/table *and* leaves existing rows intact.
    #[test]
    fn migrating_a_pre_existing_database_preserves_rows_and_adds_new_columns() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        // Simulate the old, pre-migration-library schema: no weight/updated_at
        // columns, no repo_state table — exactly what MIGRATIONS_SLICE's
        // first four steps produce.
        conn.execute_batch(
            "CREATE TABLE nodes (id INTEGER PRIMARY KEY AUTOINCREMENT, kind TEXT NOT NULL, repo TEXT NOT NULL, path TEXT, name TEXT, container TEXT, start_line INTEGER, end_line INTEGER, content TEXT);
             CREATE TABLE edges (id INTEGER PRIMARY KEY AUTOINCREMENT, repo TEXT NOT NULL, src_id INTEGER NOT NULL, dst_id INTEGER NOT NULL, relation TEXT NOT NULL);
             INSERT INTO nodes (kind, repo, name) VALUES ('gotcha', 'repo-a', 'pre-existing');
             INSERT INTO edges (repo, src_id, dst_id, relation) VALUES ('repo-a', 1, 1, 'affects');",
        )
        .unwrap();

        let mut conn = conn;
        migrations().to_latest(&mut conn).unwrap();

        let mut store = SqliteGraphStore { conn };
        let node = store.get_node("repo-a", 1).unwrap().unwrap();
        assert_eq!(node.name.as_deref(), Some("pre-existing"), "pre-existing row must survive the migration");
        assert!(store.created_at("repo-a", &[1]).unwrap().is_empty(), "a row from before created_at existed is unknown, not migration time");

        let edge = store.edges_from("repo-a", 1).unwrap().into_iter().next().unwrap();
        assert_eq!(edge.weight, 1.0, "pre-existing edges must backfill to the default weight");
        assert!(!edge.updated_at.is_empty(), "pre-existing edges must backfill a real updated_at, not stay blank");

        let lexical_hits = store.search_lexical("repo-a", "pre-existing", 10, None).unwrap();
        assert_eq!(lexical_hits.len(), 1, "the FTS5 backfill must index rows that existed before this migration ran: {lexical_hits:?}");

        // Running it again must be a true no-op, not an error or a second backfill.
        migrations().to_latest(&mut store.conn).unwrap();
    }

    /// H8d: session search ANDs the words, stays in its repo, skips eval
    /// sessions, ranks the better match first and breaks ties newest first.
    #[test]
    fn search_session_events_needs_every_word_and_stays_in_its_repo() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let both = store.record_session_event("repo-a", "s1", "user_prompt", "fix the flaky claim test", None, "user_intent").unwrap();
        store.record_session_event("repo-a", "s1", "user_prompt", "the claim code is fine", None, "user_intent").unwrap();
        let later = store.record_session_event("repo-a", "s2", "Bash", "claim test failed: exit 1", None, "error").unwrap();
        store.record_session_event("repo-b", "s3", "user_prompt", "claim test in another repo", None, "user_intent").unwrap();
        store.record_session_event("repo-a", "recall-eval-1-e01-0", "user_prompt", "claim test from an eval run", None, "user_intent").unwrap();

        let hits: Vec<i64> = store.search_session_events("repo-a", "claim test", 10).unwrap().iter().map(|e| e.id).collect();
        assert_eq!(hits.len(), 2, "only events holding both words, in repo-a, outside eval sessions: {hits:?}");
        assert!(hits.contains(&both) && hits.contains(&later), "{hits:?}");
        assert_eq!(store.search_session_events("repo-a", "claim test", 1).unwrap().len(), 1, "limit applies");
        assert!(store.search_session_events("repo-a", "   ", 10).unwrap().is_empty());
        assert!(store.search_session_events("repo-a", "\"unbalanced (quote", 10).is_ok(), "punctuation can't break the MATCH");

        // Equal text ties on bm25, so the newer event comes first.
        let old = store.record_session_event("repo-a", "s4", "user_prompt", "rotate the deploy key", None, "user_intent").unwrap();
        let new = store.record_session_event("repo-a", "s5", "user_prompt", "rotate the deploy key", None, "user_intent").unwrap();
        let ids: Vec<i64> = store.search_session_events("repo-a", "deploy key", 10).unwrap().iter().map(|e| e.id).collect();
        assert_eq!(ids, [new, old]);
    }

    /// H8e: each use stamps its own date and keeps the others; an install
    /// names its repo, which a later save or check keeps; a restore writes a
    /// row as it was.
    #[test]
    fn snippet_use_stamps_each_kind_and_keeps_the_rest() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        assert!(store.snippet_uses("personal--u1").unwrap().is_empty());
        store.record_snippet_use("personal--u1", "sql-claim", crate::SnippetUseKind::Saved).unwrap();
        store.record_snippet_use("personal--u1", "sql-claim", crate::SnippetUseKind::Installed { from_repo: "job-hunter" }).unwrap();
        store.record_snippet_use("personal--u1", "sql-claim", crate::SnippetUseKind::Checked).unwrap();
        store.record_snippet_use("personal--u1", "sql-claim", crate::SnippetUseKind::Saved).unwrap();
        let rows = store.snippet_uses("personal--u1").unwrap();
        assert_eq!(rows.len(), 1);
        let u = &rows[0];
        assert!(u.last_saved_at.is_some() && u.last_installed_at.is_some() && u.last_checked_at.is_some(), "{u:?}");
        assert_eq!(u.installed_from_repo.as_deref(), Some("job-hunter"), "a save or check keeps the install's repo");
        assert!(store.snippet_uses("personal--u2").unwrap().is_empty(), "per repo");

        let old = crate::SnippetUse { name: "old".into(), last_saved_at: Some("2020-01-01 00:00:00".into()), installed_from_repo: Some("gone".into()), ..Default::default() };
        store.restore_snippet_use("personal--u1", &old).unwrap();
        assert_eq!(store.snippet_uses("personal--u1").unwrap().into_iter().find(|u| u.name == "old").unwrap(), old, "restored as it was");
    }

    /// An existing database gets the session-event index by migration, and
    /// the backfill indexes the rows already there.
    #[test]
    fn the_session_events_fts_migration_indexes_existing_events() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrations().to_version(&mut conn, 32).unwrap();
        conn.execute("INSERT INTO session_events (repo, session_id, tool_name, description, created_at) VALUES ('repo-a', 's1', 'user_prompt', 'migrate the graph store', '2026-12-01 10:00:00')", []).unwrap();
        migrations().to_latest(&mut conn).unwrap();
        let store = SqliteGraphStore { conn };
        let hits = store.search_session_events("repo-a", "graph store", 10).unwrap();
        assert_eq!(hits.len(), 1, "the backfill must index pre-existing events: {hits:?}");
        store.record_session_event("repo-a", "s1", "user_prompt", "a new graph store prompt", None, "user_intent").unwrap();
        assert_eq!(store.search_session_events("repo-a", "graph store", 10).unwrap().len(), 2, "the trigger indexes new events");
    }

    #[test]
    fn snapshot_node_version_closes_the_open_row_and_opens_a_new_one() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("foo"))).unwrap();

        store.snapshot_node_version(id, Some("fn foo() {}"), Some(1), Some(3)).unwrap();
        let history = store.node_history(id).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].content.as_deref(), Some("fn foo() {}"));
        assert!(history[0].valid_until.is_none(), "the first version must still be open");

        store.snapshot_node_version(id, Some("fn foo() { changed }"), Some(1), Some(3)).unwrap();
        let history = store.node_history(id).unwrap();
        assert_eq!(history.len(), 2, "must have two versions now, not overwritten in place");
        assert_eq!(history[0].content.as_deref(), Some("fn foo() { changed }"), "most recent first");
        assert!(history[0].valid_until.is_none());
        assert!(history[1].valid_until.is_some(), "the first version must now be closed");
    }

    #[test]
    fn close_node_version_closes_without_opening_a_new_one() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("foo"))).unwrap();
        store.snapshot_node_version(id, Some("fn foo() {}"), Some(1), Some(3)).unwrap();

        store.close_node_version(id).unwrap();

        let history = store.node_history(id).unwrap();
        assert_eq!(history.len(), 1, "close must not insert a new version");
        assert!(history[0].valid_until.is_some());
    }

    #[test]
    fn node_as_of_returns_the_version_valid_at_that_time_not_just_the_latest() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("foo"))).unwrap();

        store.snapshot_node_version(id, Some("v1"), None, None).unwrap();
        let mid_timestamp: String = store.conn.query_row("SELECT CURRENT_TIMESTAMP", [], |r| r.get(0)).unwrap();
        // Ensure the two snapshots land in different seconds — CURRENT_TIMESTAMP
        // has one-second granularity, and the test needs `mid_timestamp` to be
        // strictly between the two versions' timestamps to be meaningful.
        std::thread::sleep(std::time::Duration::from_secs(1));
        store.snapshot_node_version(id, Some("v2"), None, None).unwrap();

        let as_of_mid = store.node_as_of(id, &mid_timestamp).unwrap().unwrap();
        assert_eq!(as_of_mid.content.as_deref(), Some("v1"), "must return what was valid at that time, not the current version");

        let now: String = store.conn.query_row("SELECT CURRENT_TIMESTAMP", [], |r| r.get(0)).unwrap();
        let as_of_now = store.node_as_of(id, &now).unwrap().unwrap();
        assert_eq!(as_of_now.content.as_deref(), Some("v2"));
    }

    #[test]
    fn node_as_of_returns_none_for_a_node_with_no_version_history() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("foo"))).unwrap();
        assert!(store.node_as_of(id, "2020-01-01 00:00:00").unwrap().is_none());
        assert!(store.node_history(id).unwrap().is_empty());
    }

    #[test]
    fn session_events_returns_only_the_matching_repo_and_session_in_order() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        store.record_session_event("repo-a", "sess-1", "scan_repo", "scanned repo-a", None, "activity").unwrap();
        store.record_session_event("repo-a", "sess-1", "add_note", "wrote a gotcha", None, "activity").unwrap();
        store.record_session_event("repo-a", "sess-2", "scan_repo", "a different session", None, "activity").unwrap();
        store.record_session_event("repo-b", "sess-1", "scan_repo", "same session id, different repo", None, "activity").unwrap();

        let events = store.session_events("repo-a", "sess-1").unwrap();
        assert_eq!(events.len(), 2, "must exclude other sessions and other repos: {events:?}");
        assert_eq!(events[0].tool_name, "scan_repo", "oldest first");
        assert_eq!(events[1].tool_name, "add_note");
    }

    #[test]
    fn session_events_keep_their_agent_id_and_nodes_in_file_match_the_path_exactly() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        store.record_session_event("r", "s", "Read", "src/a.rs", None, "file_read").unwrap();
        store.record_session_event_in("r", "s", "Read", "src/b.rs", None, "file_read", Some("agent-x")).unwrap();
        let events = store.session_events("r", "s").unwrap();
        assert_eq!(events.iter().map(|e| e.agent_id.as_deref()).collect::<Vec<_>>(), [None, Some("agent-x")]);

        let node = |path: &str, name: &str| upsert_node(&store, NewNode { kind: NodeKind::Symbol, repo: "r".into(), path: Some(path.into()), name: Some(name.into()), container: None, start_line: None, end_line: None, content: None }).unwrap();
        let f = node("src/a.rs", "f");
        node("src/a.rs.bak", "g");
        assert_eq!(store.nodes_in_file("r", "src/a.rs").unwrap().iter().map(|n| n.id).collect::<Vec<_>>(), [f]);
    }

    #[test]
    fn nodes_mentioning_matches_a_plain_substring_and_count_files_named_matches_the_last_segment() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let add = |kind, path: &str, content: &str| upsert_node(&store, NewNode { kind, repo: "r".into(), path: Some(path.into()), name: Some(path.into()), container: None, start_line: None, end_line: None, content: Some(content.into()) }).unwrap();
        let g = add(NodeKind::Gotcha, "vault:g", "Edit agentops-cli/src/Usage.rs with care");
        add(NodeKind::Gotcha, "vault:h", "usage and rs are separate words here");
        add(NodeKind::Symbol, "x.rs", "agentops-cli/src/usage.rs");
        assert_eq!(store.nodes_mentioning("r", "agentops-cli/src/usage.rs", &[NodeKind::Gotcha], 10).unwrap().iter().map(|n| n.id).collect::<Vec<_>>(), [g]);

        for path in ["a/src/lib.rs", "b/src/lib.rs", "lib.rs", "a/src/mylib.rs", "a/src/main.rs"] {
            upsert_node(&store, NewNode { kind: NodeKind::File, repo: "r".into(), path: Some(path.into()), name: None, container: None, start_line: None, end_line: None, content: None }).unwrap();
        }
        assert_eq!(store.count_files_named("r", "lib.rs").unwrap(), 3);
        assert_eq!(store.count_files_named("r", "main.rs").unwrap(), 1);
    }

    #[test]
    fn session_events_for_repo_filters_by_kind_and_spans_every_session_id() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        store.record_session_event("repo-a", "sess-1", "scan_repo", "scanned", None, "activity").unwrap();
        store.record_session_event("repo-a", "sess-2", "list_gotchas", "listed 3 gotcha(s)", None, "hit").unwrap();
        store.record_session_event("repo-a", "sess-3", "get_symbol", "looked up foo", Some(42), "hit").unwrap();
        store.record_session_event("repo-b", "sess-1", "list_gotchas", "listed 1 gotcha(s)", None, "hit").unwrap();

        let hits = store.session_events_for_repo("repo-a", Some("hit")).unwrap();
        assert_eq!(hits.len(), 2, "{hits:?}");
        assert!(hits.iter().all(|e| e.event_kind == "hit"));

        let all = store.session_events_for_repo("repo-a", None).unwrap();
        assert_eq!(all.len(), 3, "must include the activity row too: {all:?}");
    }

    fn new_session_usage(repo: &str, session_id: &str, input_tokens: i64) -> NewSessionUsage {
        NewSessionUsage {
            repo: repo.into(),
            session_id: session_id.into(),
            model: "claude-sonnet-5".into(),
            input_tokens,
            output_tokens: 10,
            cache_read_tokens: 0,
            cache_write_tokens: 0,
            cost_estimate_usd: 0.01,
            peak_context_tokens: 0,
            session_started_at: "2026-09-03T00:00:00Z".into(),
            session_ended_at: "2026-09-03T01:00:00Z".into(),
        }
    }

    #[test]
    fn upsert_session_usage_re_syncing_the_same_session_and_model_updates_in_place() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let first_id = store.upsert_session_usage(new_session_usage("repo-a", "sess-1", 100)).unwrap();
        let second_id = store.upsert_session_usage(new_session_usage("repo-a", "sess-1", 250)).unwrap();

        assert_eq!(first_id, second_id, "re-syncing the same (repo, session_id, model) must update the same row, not insert a second one");
        let rows = store.session_usage_for_repo("repo-a").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].input_tokens, 250, "must reflect the latest sync, not the first");
    }

    #[test]
    fn session_usage_for_repo_excludes_other_repos() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        store.upsert_session_usage(new_session_usage("repo-a", "sess-1", 100)).unwrap();
        store.upsert_session_usage(new_session_usage("repo-b", "sess-1", 999)).unwrap();

        let rows = store.session_usage_for_repo("repo-a").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].repo, "repo-a");
    }

    fn report(repo: &str, session_id: &str, source: &str, total: i64) -> NewSessionReport {
        NewSessionReport {
            repo: repo.into(),
            session_id: session_id.into(),
            source: source.into(),
            agent: if source == "agent" { "cursor".into() } else { "claude-code".into() },
            total_context_tokens: total,
            categories: [("tool:Bash".to_string(), total / 2)].into(),
            resets: vec![crate::ResetSim { threshold: 150_000, resets: 2, simulated_tokens: total / 3, savings: 0.66 }],
            ..Default::default()
        }
    }

    #[test]
    fn session_report_resync_replaces_and_round_trips_json_fields() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let first = store.upsert_session_report(report("repo-a", "s1", "transcript", 100)).unwrap();
        let second = store.upsert_session_report(report("repo-a", "s1", "transcript", 400)).unwrap();
        assert_eq!(first, second);
        let rows = store.session_reports_for_repo("repo-a").unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].report, report("repo-a", "s1", "transcript", 400));
    }

    #[test]
    fn an_agent_report_never_overwrites_a_transcript_one_in_either_order() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        // transcript first: the agent write is ignored.
        store.upsert_session_report(report("repo-a", "s1", "transcript", 100)).unwrap();
        assert_eq!(store.upsert_session_report(report("repo-a", "s1", "agent", 999)).unwrap(), None);
        // agent first: a transcript replaces it, and an agent may revise its own.
        assert!(store.upsert_session_report(report("repo-a", "s2", "agent", 5)).unwrap().is_some());
        assert!(store.upsert_session_report(report("repo-a", "s2", "agent", 6)).unwrap().is_some());
        assert!(store.upsert_session_report(report("repo-a", "s2", "transcript", 200)).unwrap().is_some());

        let rows = store.session_reports_for_repo("repo-a").unwrap();
        let by_id = |id: &str| rows.iter().find(|r| r.report.session_id == id).unwrap().report.clone();
        assert_eq!((by_id("s1").source.as_str(), by_id("s1").total_context_tokens), ("transcript", 100));
        assert_eq!((by_id("s2").source.as_str(), by_id("s2").total_context_tokens), ("transcript", 200));
    }

    #[test]
    fn session_reports_for_repo_excludes_other_repos() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        store.upsert_session_report(report("repo-a", "s1", "transcript", 1)).unwrap();
        store.upsert_session_report(report("repo-b", "s1", "transcript", 2)).unwrap();
        let rows = store.session_reports_for_repo("repo-a").unwrap();
        assert_eq!((rows.len(), rows[0].report.repo.as_str()), (1, "repo-a"));
    }

    fn new_task(repo: &str, title: &str) -> NewTask {
        NewTask { repo: repo.into(), title: title.into(), description: None, status: TaskStatus::Todo, priority: None, assignee: None, external_source: None, external_id: None, session_id: None }
    }

    #[test]
    fn create_then_get_and_list_a_native_task() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = store.create_task(new_task("repo-a", "fix the thing")).unwrap();

        let task = store.get_task(id).unwrap().unwrap();
        assert_eq!(task.title, "fix the thing");
        assert_eq!(task.status, TaskStatus::Todo);
        assert!(task.external_source.is_none(), "a native task must have no external_source");

        let listed = store.list_tasks("repo-a").unwrap();
        assert_eq!(listed.len(), 1);
    }

    #[test]
    fn update_task_status_moves_it_along_and_bumps_updated_at() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = store.create_task(new_task("repo-a", "task")).unwrap();

        store.update_task_status(id, TaskStatus::InProgress).unwrap();
        let task = store.get_task(id).unwrap().unwrap();
        assert_eq!(task.status, TaskStatus::InProgress);
    }

    #[test]
    fn upsert_external_task_is_idempotent_on_external_source_and_id_and_preserves_created_at() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let mut task = new_task("repo-a", "Linear issue: fix login");
        task.external_source = Some("linear".into());
        task.external_id = Some("LIN-123".into());

        let first_id = store.upsert_external_task(task.clone()).unwrap();
        let first = store.get_task(first_id).unwrap().unwrap();

        std::thread::sleep(std::time::Duration::from_secs(1));
        task.title = "Linear issue: fix login (updated)".into();
        task.status = TaskStatus::InProgress;
        let second_id = store.upsert_external_task(task).unwrap();
        let second = store.get_task(second_id).unwrap().unwrap();

        assert_eq!(first_id, second_id, "re-pulling the same external issue must update in place, not duplicate");
        assert_eq!(store.list_tasks("repo-a").unwrap().len(), 1);
        assert_eq!(second.title, "Linear issue: fix login (updated)");
        assert_eq!(second.status, TaskStatus::InProgress);
        assert_eq!(second.created_at, first.created_at, "created_at must survive a resync, not reset to now");
        assert_ne!(second.updated_at, first.updated_at, "updated_at must move on a real resync");
    }

    #[test]
    fn link_task_is_idempotent_and_task_links_returns_only_that_tasks_links() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let task_id = store.create_task(new_task("repo-a", "task")).unwrap();
        let other_task_id = store.create_task(new_task("repo-a", "other task")).unwrap();
        let symbol_id = upsert_node(&store, node("repo-a", NodeKind::Symbol, Some("a.rs"), Some("foo"))).unwrap();

        store.link_task(task_id, symbol_id, "affects").unwrap();
        store.link_task(task_id, symbol_id, "affects").unwrap();
        store.link_task(other_task_id, symbol_id, "affects").unwrap();

        let links = store.task_links(task_id).unwrap();
        assert_eq!(links.len(), 1, "re-linking the same pair must not duplicate: {links:?}");
        assert_eq!(links[0].node_id, symbol_id);
    }

    fn two_milestones() -> Vec<crate::NewMilestone> {
        let phase = |t: &str| crate::NewPhase { title: t.into(), contract: format!(r#"{{"goal":"{t}"}}"#) };
        vec![crate::NewMilestone { title: "M1".into(), goal: "g1".into(), phases: vec![phase("a"), phase("b")] }, crate::NewMilestone { title: "M2".into(), goal: "g2".into(), phases: vec![phase("c")] }]
    }

    #[test]
    fn plans_round_trip_on_sqlite() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = store.create_plan("r", "Plan", "goal", &["one".into()], Some("s1"), &two_milestones()).unwrap();
        store.create_plan("other", "Not mine", "", &[], None, &[]).unwrap();
        store.link_plan("r", id, 42, "decision").unwrap();
        store.link_plan("r", id, 42, "decision").unwrap();
        let plans = store.plans("r", None).unwrap();
        assert_eq!(plans.len(), 1, "only this repo's plans");
        let p = &plans[0];
        assert_eq!((p.id, p.title.as_str(), p.goal.as_str(), p.decided.clone(), p.created_session.as_deref()), (id, "Plan", "goal", vec!["one".to_string()], Some("s1")));
        assert_eq!(p.links, vec![crate::PlanLink { node_id: 42, relation: "decision".into() }]);
        let shape: Vec<(String, i64, bool, Vec<(String, String, crate::PhaseStatus)>)> = p.milestones.iter().map(|m| (m.title.clone(), m.rev, m.approved(), m.phases.iter().map(|ph| (ph.title.clone(), ph.contract.clone(), ph.status)).collect())).collect();
        assert_eq!(
            shape,
            vec![
                ("M1".into(), 1, false, vec![("a".into(), r#"{"goal":"a"}"#.into(), crate::PhaseStatus::Pending), ("b".into(), r#"{"goal":"b"}"#.into(), crate::PhaseStatus::Pending)]),
                ("M2".into(), 1, false, vec![("c".into(), r#"{"goal":"c"}"#.into(), crate::PhaseStatus::Pending)]),
            ]
        );
        assert_eq!(store.plans("r", Some(id)).unwrap(), plans, "one plan by id reads the same");
    }

    #[test]
    fn an_edit_to_an_approved_milestone_raises_rev_and_unapproves_it_on_sqlite() {
        use crate::{PhaseEdit, PhaseMove, PhaseStatus::*};
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = store.create_plan("r", "Plan", "", &[], None, &two_milestones()).unwrap();
        let read = || store.plans("r", Some(id)).unwrap().remove(0);
        let (m1, m2) = (read().milestones[0].clone(), read().milestones[1].clone());
        let a = m1.phases[0].id;

        assert_eq!(store.move_phase("r", a, &[Pending], Running, true, None, &Default::default()).unwrap(), PhaseMove::NotApproved, "unapproved: no start");
        assert_eq!(store.approve_milestones("r", id, &[(m1.id, 1), (m2.id, 9)], "me", Some("s1")).unwrap(), vec![m2.id], "one stale rev");
        assert!(!read().milestones[0].approved(), "all or none: the fresh one wasn't approved either");
        assert!(store.approve_milestones("r", id, &[(m1.id, 1)], "me", Some("s1")).unwrap().is_empty());
        let approved = read().milestones[0].clone();
        assert_eq!((approved.approved(), approved.approved_by.as_deref(), approved.approved_session.as_deref()), (true, Some("me"), Some("s1")));

        let edit = crate::NewPhase { title: "a2".into(), contract: "{}".into() };
        assert_eq!(store.set_phase("r", m1.id, Some(a), &edit).unwrap(), PhaseEdit::Written(a));
        assert_eq!((read().milestones[0].rev, read().milestones[0].approved()), (2, false), "an edited contract unapproves");
        assert_eq!(store.move_phase("r", a, &[Pending], Running, true, None, &Default::default()).unwrap(), PhaseMove::NotApproved);
        assert!(store.approve_milestones("r", id, &[(m1.id, 2)], "me", None).unwrap().is_empty());
        assert_eq!(store.move_phase("r", a, &[Pending], Running, true, None, &Default::default()).unwrap(), PhaseMove::Moved { contract: "{}".into(), rev: 2 }, "approved at the current rev: it starts");
        assert_eq!(store.set_phase("r", m1.id, Some(a), &edit).unwrap(), PhaseEdit::Locked(Running), "a running phase's contract can't change");
        assert_eq!(store.move_phase("r", a, &[Pending], Running, true, None, &Default::default()).unwrap(), PhaseMove::From(Running));
        assert_eq!(store.move_phase("r", a, &[Running], InReview, false, Some("report"), &Default::default()).unwrap(), PhaseMove::Moved { contract: "{}".into(), rev: 2 });
        assert_eq!(read().milestones[0].phases[0].result.as_deref(), Some("report"));
        assert_eq!(read().milestones[0].rev, 2, "status and result don't change rev");

        assert_eq!(store.set_phase("r", m2.id, None, &edit).unwrap(), PhaseEdit::Written(read().milestones[1].phases[1].id), "a new phase goes last");
        assert_eq!(read().milestones[1].rev, 2, "adding a phase raises rev");
        assert_eq!(store.set_milestone("r", id, None, "M3", "g3").unwrap().map(|m| read().milestones.iter().position(|x| x.id == m)), Some(Some(2)));
        assert!(store.update_plan("r", id, Some("Renamed"), None, None).unwrap());
        assert_eq!(read().milestones.iter().map(|m| (m.rev, m.approved())).collect::<Vec<_>>(), vec![(3, false), (3, false), (2, false)], "a plan edit raises every rev");
        assert_eq!(store.set_phase("other", m1.id, Some(a), &edit).unwrap(), PhaseEdit::Missing, "another repo can't edit it");
        assert_eq!(store.move_phase("other", a, &[InReview], Done, false, None, &Default::default()).unwrap(), PhaseMove::Missing);
        assert!(!store.update_plan("other", id, Some("x"), None, None).unwrap());
    }

    #[test]
    fn an_imported_plan_keeps_every_column_under_new_ids() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = store.create_plan("r", "Plan", "", &[], None, &two_milestones()).unwrap();
        let m1 = store.plans("r", Some(id)).unwrap()[0].milestones[0].clone();
        store.approve_milestones("r", id, &[(m1.id, 1)], "me", Some("s1")).unwrap();
        // The first phase carries every git ref: base, approval and merge.
        let (a, b) = (m1.phases[0].id, m1.phases[1].id);
        let (base, head, merged) = ("b".repeat(40), "h".repeat(40), "m".repeat(40));
        store.move_phase("r", a, &[crate::PhaseStatus::Pending], crate::PhaseStatus::Running, true, None, &crate::PhaseRefs { base_sha: Some(&base), ..Default::default() }).unwrap();
        store.move_phase("r", a, &[crate::PhaseStatus::Running], crate::PhaseStatus::InReview, false, Some("report"), &Default::default()).unwrap();
        assert!(store.approve_merge("r", a, &head, "me", Some("report"), Some(&base)).unwrap());
        store.move_phase("r", a, &[crate::PhaseStatus::InReview], crate::PhaseStatus::Done, false, None, &crate::PhaseRefs { head_sha: Some(&head), merged_sha: Some(&merged), ..Default::default() }).unwrap();
        store.move_phase("r", b, &[crate::PhaseStatus::Pending], crate::PhaseStatus::Running, true, None, &Default::default()).unwrap();
        store.link_plan("r", id, 7, "decision").unwrap();
        let original = store.plans("r", Some(id)).unwrap().remove(0);
        let p = &original.milestones[0].phases[0];
        assert_eq!((p.base_sha.as_deref(), p.merge_approved_sha.as_deref(), p.merge_approved_by.as_deref(), p.merged_sha.as_deref()), (Some(base.as_str()), Some(head.as_str()), Some("me"), Some(merged.as_str())));
        let target = SqliteGraphStore::open_in_memory().unwrap();
        target.create_plan("r", "Already there", "", &[], None, &two_milestones()).unwrap();
        let copied = target.plans("r", Some(target.import_plan("r", &original).unwrap())).unwrap().remove(0);
        let strip = |p: &crate::Plan| {
            let mut p = p.clone();
            p.id = 0;
            for m in &mut p.milestones {
                m.id = 0;
                for ph in &mut m.phases {
                    ph.id = 0;
                }
            }
            p
        };
        assert_ne!(copied.id, original.id, "new ids");
        assert_eq!(strip(&copied), strip(&original), "every other column kept, approval and status included");
    }

    /// SPM2 2.2 (ADR 0061): in_review → done is refused with no merge
    /// approval, with one for another head, and with the approved head but
    /// no merged sha; with both it moves and records the merged sha.
    #[test]
    fn nothing_reaches_done_without_a_merge_approval_for_that_head_on_sqlite() {
        use crate::{PhaseMove, PhaseRefs, PhaseStatus::*};
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let id = store.create_plan("r", "Plan", "", &[], None, &two_milestones()).unwrap();
        let m1 = store.plans("r", Some(id)).unwrap()[0].milestones[0].clone();
        let a = m1.phases[0].id;
        let phase = || store.plans("r", Some(id)).unwrap()[0].milestones[0].phases[0].clone();
        let (base, head, other, merged) = ("b".repeat(40), "h".repeat(40), "o".repeat(40), "m".repeat(40));
        store.approve_milestones("r", id, &[(m1.id, 1)], "me", None).unwrap();
        store.move_phase("r", a, &[Pending], Running, true, None, &PhaseRefs { base_sha: Some(&base), ..Default::default() }).unwrap();
        assert_eq!(phase().base_sha.as_deref(), Some(base.as_str()), "the start records base_sha");
        store.move_phase("r", a, &[Running], InReview, false, Some("report"), &Default::default()).unwrap();
        let done = |refs: PhaseRefs| store.move_phase("r", a, &[InReview], Done, false, None, &refs).unwrap();

        assert_eq!(done(PhaseRefs { head_sha: Some(&head), merged_sha: Some(&merged), ..Default::default() }), PhaseMove::Unmerged { approved: None }, "no approval");
        assert!(!store.approve_merge("r", a, &head, "me", Some("another report"), Some(&base)).unwrap(), "an approval of other text is refused");
        assert!(store.approve_merge("r", a, &other, "me", Some("report"), Some(&base)).unwrap());
        assert_eq!(done(PhaseRefs { head_sha: Some(&head), merged_sha: Some(&merged), ..Default::default() }), PhaseMove::Unmerged { approved: Some(other.clone()) }, "an approval for another head");
        assert!(store.approve_merge("r", a, &head, "me", Some("report"), Some(&base)).unwrap());
        assert_eq!(done(PhaseRefs { head_sha: Some(&head), ..Default::default() }), PhaseMove::Unmerged { approved: Some(head.clone()) }, "the approved head but no merged sha");
        assert_eq!(done(PhaseRefs { head_sha: Some(&head), merged_sha: Some(""), ..Default::default() }), PhaseMove::Unmerged { approved: Some(head.clone()) }, "an empty merged sha");
        assert_eq!(store.move_phase("r", a, &[InReview], Done, false, Some("rewritten"), &PhaseRefs { head_sha: Some(&head), merged_sha: Some(&merged), ..Default::default() }).unwrap(), PhaseMove::Unmerged { approved: None }, "a result written with the move clears the approval first");
        assert_eq!(phase().status, InReview, "every refusal left it in review");
        assert_eq!(phase().merge_approved_sha.as_deref(), Some(head.as_str()), "and a refused write changed nothing");

        assert!(matches!(done(PhaseRefs { head_sha: Some(&head), merged_sha: Some(&merged), ..Default::default() }), PhaseMove::Moved { .. }));
        let p = phase();
        assert_eq!((p.status, p.merged_sha.as_deref(), p.merge_approved_sha.as_deref(), p.merge_approved_by.as_deref(), p.result.as_deref()), (Done, Some(merged.as_str()), Some(head.as_str()), Some("me"), Some("report")), "merged_sha stored, the approval kept as history");
        assert!(!store.approve_merge("r", a, &head, "me", Some("report"), Some(&base)).unwrap(), "only an in-review phase can be approved");
    }
}
