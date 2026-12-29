//! `PostgresGraphStore`: an optional `GraphStore` adapter for a shared,
//! multi-repo Postgres database — the "hypothetical future shared/
//! multi-tenant adapter" `agentops-graph`'s own module doc comment already
//! named as the reason repo-scoping is required on every trait method.
//! Part of `agentops-core`, available in every deployment. Schema:
//! `schema.sql` in this crate's root, a structural mirror of
//! `SqliteGraphStore`'s current schema, not a port of `main`'s stale
//! `agentops-heavy` one.
//!
//! **Sync bridge**: `GraphStore`'s trait methods are all synchronous
//! (matching `SqliteGraphStore`'s `rusqlite` calls), but `tokio-postgres`
//! is inherently async. Rather than making the trait itself async — which
//! would ripple through every existing caller (`agentops-mcp`,
//! `agentops-cli`, `agentops-api`, and all their tests) — this store owns a
//! `tokio::runtime::Runtime` internally and blocks on it per call. A call
//! therefore blocks its calling thread during I/O; an async caller
//! (`agentops-api`'s handlers) must wrap calls in `tokio::task::spawn_blocking`
//! to avoid stalling its executor, and must never call from inside an
//! already-running Tokio runtime directly (nested `block_on` panics).
//!
//! **Cheaply `Clone`, deliberately** — `connect()` used to be called fresh
//! on every HTTP request (a brand-new `Runtime` + connection pool per
//! call), which broke under real concurrent load: 54 simultaneous requests
//! meant 54 simultaneous pool creations competing for Postgres connections,
//! and 32 of them failed. Callers that live for the process's lifetime
//! (`agentops-heavy-api`/`agentops-api`'s `AppState`) now call `connect()`
//! once at startup and clone the result per request instead — cheap, since
//! `deadpool_postgres::Pool` is already `Arc`-backed internally and `rt` is
//! wrapped in `Arc` below purely so `Clone` is possible at all (`Runtime`
//! itself isn't `Clone`). See `agentops_mcp::store::open_shared_postgres_store`/
//! `resolve_store` for how callers actually get a shared instance.
//!
//! **Pool sizing** (`AGENTOPS_PG_POOL_MAX_SIZE`, default 25): grounded in
//! the standard Postgres pool-sizing guidance `(server_core_count * 2) +
//! effective_spindle_count` (Oracle's Real-World Performance Group,
//! corroborated across current PgBouncer/HikariCP-for-Postgres tuning
//! writeups) — 25 for a 12-core Postgres server on SSD storage. This is the
//! **Postgres server's** own core count, not this process's — deadpool's
//! own implicit default (`num_cpus::get() * 2`, used when unset) reflects
//! whatever container this Rust process happens to run in, which can
//! differ from the Postgres server's. Bigger is not automatically better:
//! the same research found shrinking an oversized pool dropped response
//! time from ~100ms to ~2ms — oversized pools measurably hurt latency, not
//! just waste memory. Override this env var only after profiling against
//! the real deployment's actual Postgres server core count/storage.

use agentops_embeddings::EMBEDDING_DIM;
use agentops_graph::{rank_notes_by_weight, Edge, EdgeRelation, GraphStore, NaturalKey, NewLlmUsage, NewNode, NewScanHistoryEntry, NewSessionReport, NewSessionUsage, NewTask, MemoryClass, Node, NodeKind, NodeProminence, NodeVersion, Origin, Provenance, RepoState, ScanChange, ScanHistory, ScanHistoryEntry, SessionEvent, SessionReport, SessionUsage, LlmUsage, Task, TaskLink, TaskStatus};
use anyhow::Result;
use std::collections::HashMap;
use std::sync::Arc;

const SCHEMA: &str = include_str!("../schema.sql");
/// The advisory lock `connect` holds while it applies `SCHEMA`.
const SCHEMA_LOCK_KEY: i64 = 0x6167_6f70_7373;

#[derive(Clone)]
pub struct PostgresGraphStore {
    // Kept alive for the store's whole lifetime, not just at construction —
    // `deadpool-postgres`'s `Runtime::Tokio1`-mode pool needs an active
    // Tokio context for background connection recycling the entire time
    // it's in use. Dropping this right after building the pool would panic
    // on the first query issued afterward. `Arc`-wrapped so the whole
    // struct can be cheaply `Clone`d (see module doc comment) — `Runtime`
    // itself has no `Clone` impl.
    rt: Arc<RuntimeGuard>,
    pool: deadpool_postgres::Pool,
}

/// Wraps `Runtime` purely so its *last* `Arc` clone's drop calls
/// `shutdown_background()` instead of `Runtime`'s own default `Drop`, which
/// blocks waiting for every worker thread to finish -- disallowed ("Cannot
/// drop a runtime in a context where blocking is not allowed") when that
/// final drop happens to run on a thread that's itself inside another async
/// context, e.g. an `axum::Router` (and the `PostgresGraphStore` it
/// captured, all the way back through `AppState`) going out of scope inside
/// `agentops-server::run`'s own `#[tokio::main]` runtime on graceful
/// shutdown. Confirmed live: this exact panic fired from a regression test
/// added for the sibling "Cannot start a runtime from within a runtime"
/// incident, one layer deeper -- fixing the connect-time panic surfaced
/// this drop-time one right behind it. `shutdown_background()` returns
/// immediately without waiting for in-flight queries to finish, an
/// acceptable tradeoff for a pool that's being torn down anyway (unlike a
/// mid-request cancellation, nothing is waiting on the result).
struct RuntimeGuard(Option<tokio::runtime::Runtime>);

impl Drop for RuntimeGuard {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            rt.shutdown_background();
        }
    }
}

// So every existing `self.rt.block_on(...)` call site keeps working
// unchanged through the `Arc<RuntimeGuard>` -- `Option::unwrap` is safe
// here since `0` is only ever `None` after `drop` has already run (nothing
// can call a method on a value mid-drop).
impl std::ops::Deref for RuntimeGuard {
    type Target = tokio::runtime::Runtime;
    fn deref(&self) -> &tokio::runtime::Runtime {
        self.0.as_ref().unwrap()
    }
}

/// Defaults to the standard `(postgres_server_cores * 2) + effective_spindle_count`
/// sizing guidance, not deadpool's implicit `num_cpus::get() * 2` (see this
/// module's own doc comment for why that default is the wrong basis here).
fn pg_pool_max_size() -> usize {
    std::env::var("AGENTOPS_PG_POOL_MAX_SIZE").ok().and_then(|v| v.parse().ok()).unwrap_or(25)
}

impl PostgresGraphStore {
    /// Connects to `database_url` and runs the schema migration (idempotent
    /// — every statement in `schema.sql` is `IF NOT EXISTS`). No repo-scoped
    /// file path, unlike `SqliteGraphStore::open`: one Postgres database
    /// serves every repo, distinguished entirely via the `repo` column.
    pub fn connect(database_url: &str) -> Result<Self> {
        let rt = tokio::runtime::Runtime::new()?;
        let pool = rt.block_on(async {
            let mut cfg = deadpool_postgres::Config::new();
            cfg.url = Some(database_url.to_string());
            cfg.pool = Some(deadpool_postgres::PoolConfig::new(pg_pool_max_size()));
            let pool = cfg.create_pool(Some(deadpool_postgres::Runtime::Tokio1), tokio_postgres::NoTls)?;
            let client = pool.get().await?;
            // One connect at a time applies the schema: `ALTER TABLE ... IF NOT
            // EXISTS` still takes an AccessExclusiveLock, and parallel test
            // stores applying it deadlocked (CI 2026-10-17 and 2026-10-25).
            client.batch_execute(&format!("SELECT pg_advisory_lock({SCHEMA_LOCK_KEY})")).await?;
            let applied = client.batch_execute(SCHEMA).await;
            client.batch_execute(&format!("SELECT pg_advisory_unlock({SCHEMA_LOCK_KEY})")).await?;
            applied?;
            Ok::<deadpool_postgres::Pool, anyhow::Error>(pool)
        })?;
        Ok(Self { rt: Arc::new(RuntimeGuard(Some(rt))), pool })
    }

    /// Deletes every row scoped to `repo` across every table — `nodes`
    /// (`edges` cascade automatically via the schema's `ON DELETE CASCADE`),
    /// plus the soft-referenced tables that don't cascade (`node_versions`,
    /// `task_links`, `scan_history_entries`) which would otherwise dangle
    /// against ids a subsequent fresh load reuses. Inherent, not a
    /// `GraphStore` trait method — this is a one-off wholesale-replace
    /// operation (used by `agentops-cli`'s `migrate-graph --wipe-target`),
    /// not a use case any normal caller needs.
    pub fn wipe_repo(&self, repo: &str) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("DELETE FROM node_versions WHERE node_id IN (SELECT id FROM nodes WHERE repo = $1)", &[&repo]).await?;
            client.execute("DELETE FROM task_links WHERE node_id IN (SELECT id FROM nodes WHERE repo = $1) OR task_id IN (SELECT id FROM tasks WHERE repo = $1)", &[&repo]).await?;
            client.execute("DELETE FROM scan_history_entries WHERE scan_id IN (SELECT id FROM scan_history WHERE repo = $1)", &[&repo]).await?;
            client.execute("DELETE FROM tasks WHERE repo = $1", &[&repo]).await?;
            client.execute("DELETE FROM scan_history WHERE repo = $1", &[&repo]).await?;
            client.execute("DELETE FROM doc_pages WHERE repo = $1", &[&repo]).await?;
            client.execute("DELETE FROM repo_state WHERE repo = $1", &[&repo]).await?;
            client.execute("DELETE FROM session_events WHERE repo = $1", &[&repo]).await?;
            client.execute("DELETE FROM recall_shown WHERE repo = $1", &[&repo]).await?;
            client.execute("DELETE FROM consolidation_proposals WHERE repo = $1", &[&repo]).await?;
            client.execute("DELETE FROM consolidation_not_worth WHERE repo = $1", &[&repo]).await?;
            client.execute("DELETE FROM hook_replies WHERE repo = $1", &[&repo]).await?;
            client.execute("DELETE FROM session_handoffs WHERE repo = $1", &[&repo]).await?;
            // Plan rows, children first.
            client.execute("DELETE FROM plan_phases WHERE repo = $1", &[&repo]).await?;
            client.execute("DELETE FROM plan_milestones WHERE repo = $1", &[&repo]).await?;
            client.execute("DELETE FROM plan_links WHERE repo = $1", &[&repo]).await?;
            client.execute("DELETE FROM plans WHERE repo = $1", &[&repo]).await?;
            client.execute("DELETE FROM repo_lifecycle WHERE repo = $1", &[&repo]).await?;
            client.execute("DELETE FROM snippet_use WHERE repo = $1", &[&repo]).await?;
            client.execute("DELETE FROM review_findings WHERE repo = $1", &[&repo]).await?;
            client.execute("DELETE FROM session_usage WHERE repo = $1", &[&repo]).await?;
            client.execute("DELETE FROM llm_usage WHERE repo = $1", &[&repo]).await?;
            client.execute("DELETE FROM session_report WHERE repo = $1", &[&repo]).await?;
            // Nodes last: edges cascade at the DB level, and the
            // soft-referenced tables above are already cleared, so nothing
            // left references these ids.
            client.execute("DELETE FROM nodes WHERE repo = $1", &[&repo]).await?;
            Ok(())
        })
    }
}

fn row_to_node(row: &tokio_postgres::Row) -> Node {
    let kind: String = row.get("kind");
    let prominence: String = row.get("prominence");
    Node {
        id: row.get("id"),
        kind: NodeKind::from_db_str(&kind),
        repo: row.get("repo"),
        path: row.get("path"),
        name: row.get("name"),
        container: row.get("container"),
        start_line: row.get("start_line"),
        end_line: row.get("end_line"),
        content: row.get("content"),
        curated: row.get("curated"),
        prominence: NodeProminence::from_db_str(&prominence),
        curation_reason: row.get("curation_reason"),
        // Initiative 3 (CLS-inspired retrieval plan): not wired up on this
        // backend yet -- see schema.sql's own note. `None` makes recency
        // ranking a no-op here rather than reading a wrong/absent column.
        last_touched_at: None,
        memory_class: MemoryClass::from_db_str(row.get::<_, &str>("memory_class")),
        class_until: row.get("class_until"),
        applies_to: agentops_graph::scope_from_db(row.get("applies_to")),
        provenance: Provenance {
            agent: row.get("written_by_agent"),
            session: row.get("written_in_session"),
            origin: row.get::<_, Option<&str>>("origin").map(Origin::from_db_str),
        },
    }
}

fn row_to_edge(row: &tokio_postgres::Row) -> Edge {
    let relation: String = row.get("relation");
    Edge {
        id: row.get("id"),
        repo: row.get("repo"),
        src_id: row.get("src_id"),
        dst_id: row.get("dst_id"),
        relation: EdgeRelation::from_db_str(&relation),
        weight: row.get("weight"),
        updated_at: row.get("updated_at"),
    }
}

fn row_to_repo_state(row: &tokio_postgres::Row) -> RepoState {
    let top_gotcha_ids: String = row.get("top_gotcha_ids");
    let top_decision_ids: String = row.get("top_decision_ids");
    RepoState {
        repo: row.get("repo"),
        updated_at: row.get("updated_at"),
        last_scan_id: row.get("last_scan_id"),
        top_gotcha_ids: serde_json::from_str(&top_gotcha_ids).unwrap_or_default(),
        top_decision_ids: serde_json::from_str(&top_decision_ids).unwrap_or_default(),
    }
}

// `weight`/`updated_at` are plain typed columns already (not a Postgres
// timestamp-vs-text mismatch the way `started_at` is), except `updated_at`
// itself: `TIMESTAMPTZ` needs the same `::text` cast `SCAN_HISTORY_COLUMNS`
// already established for `started_at`, so `row.get::<_, String>` works
// without a `chrono`/`time` dependency.
const EDGES_COLUMNS: &str = "id, repo, src_id, dst_id, relation, weight, updated_at::text AS updated_at";

fn row_to_node_version(row: &tokio_postgres::Row) -> NodeVersion {
    NodeVersion {
        id: row.get("id"),
        node_id: row.get("node_id"),
        content: row.get("content"),
        start_line: row.get("start_line"),
        end_line: row.get("end_line"),
        valid_from: row.get("valid_from"),
        valid_until: row.get("valid_until"),
    }
}

// Same `::text` cast reasoning as EDGES_COLUMNS — valid_until is nullable,
// and casting NULL::timestamptz to text stays NULL, so Option<String> reads
// back correctly either way.
const NODE_VERSIONS_COLUMNS: &str = "id, node_id, content, start_line, end_line, valid_from::text AS valid_from, valid_until::text AS valid_until";

fn row_to_session_event(row: &tokio_postgres::Row) -> SessionEvent {
    SessionEvent {
        id: row.get("id"),
        repo: row.get("repo"),
        session_id: row.get("session_id"),
        tool_name: row.get("tool_name"),
        description: row.get("description"),
        node_id: row.get("node_id"),
        event_kind: row.get("event_kind"),
        created_at: row.get("created_at"),
        agent_id: row.get("agent_id"),
    }
}

// Same `::text` cast reasoning as EDGES_COLUMNS.
const SESSION_EVENTS_COLUMNS: &str = "id, repo, session_id, tool_name, description, node_id, event_kind, created_at::text AS created_at, agent_id";

fn row_to_session_usage(row: &tokio_postgres::Row) -> SessionUsage {
    SessionUsage {
        id: row.get("id"),
        repo: row.get("repo"),
        session_id: row.get("session_id"),
        model: row.get("model"),
        input_tokens: row.get("input_tokens"),
        output_tokens: row.get("output_tokens"),
        cache_read_tokens: row.get("cache_read_tokens"),
        cache_write_tokens: row.get("cache_write_tokens"),
        cost_estimate_usd: row.get("cost_estimate_usd"),
        peak_context_tokens: row.get("peak_context_tokens"),
        session_started_at: row.get("session_started_at"),
        session_ended_at: row.get("session_ended_at"),
        recorded_at: row.get("recorded_at"),
    }
}

// Same `::text` cast reasoning as EDGES_COLUMNS -- session_started_at/
// session_ended_at/recorded_at are TIMESTAMPTZ in Postgres but TEXT in
// SQLite, so the shared Rust `SessionUsage` struct needs both backends to
// hand back plain strings.
const SESSION_USAGE_COLUMNS: &str = "id, repo, session_id, model, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_estimate_usd, peak_context_tokens, \
     session_started_at::text AS session_started_at, session_ended_at::text AS session_ended_at, recorded_at::text AS recorded_at";

fn row_to_llm_usage(row: &tokio_postgres::Row) -> LlmUsage {
    LlmUsage {
        id: row.get("id"),
        repo: row.get("repo"),
        operation: row.get("operation"),
        provider: row.get("provider"),
        model: row.get("model"),
        input_tokens: row.get("input_tokens"),
        output_tokens: row.get("output_tokens"),
        cost_estimate_usd: row.get("cost_estimate_usd"),
        latency_ms: row.get("latency_ms"),
        success: row.get("success"),
        error_kind: row.get("error_kind"),
        recorded_at: row.get("recorded_at"),
    }
}

// Same `::text` cast reasoning as SESSION_USAGE_COLUMNS.
const LLM_USAGE_COLUMNS: &str = "id, repo, operation, provider, model, input_tokens, output_tokens, cost_estimate_usd, latency_ms, success, error_kind, \
     recorded_at::text AS recorded_at";

fn row_to_task(row: &tokio_postgres::Row) -> Task {
    let status: String = row.get("status");
    Task {
        id: row.get("id"),
        repo: row.get("repo"),
        title: row.get("title"),
        description: row.get("description"),
        status: TaskStatus::from_db_str(&status),
        priority: row.get("priority"),
        assignee: row.get("assignee"),
        external_source: row.get("external_source"),
        external_id: row.get("external_id"),
        session_id: row.get("session_id"),
        created_at: row.get("created_at"),
        updated_at: row.get("updated_at"),
    }
}

const TASKS_COLUMNS: &str =
    "id, repo, title, description, status, priority, assignee, external_source, external_id, session_id, created_at::text AS created_at, updated_at::text AS updated_at";

fn row_to_task_link(row: &tokio_postgres::Row) -> TaskLink {
    TaskLink { task_id: row.get("task_id"), node_id: row.get("node_id"), relation: row.get("relation") }
}

fn row_to_scan_history(row: &tokio_postgres::Row) -> ScanHistory {
    ScanHistory {
        id: row.get("id"),
        repo: row.get("repo"),
        started_at: row.get("started_at"),
        files_added: row.get("files_added"),
        files_changed: row.get("files_changed"),
        files_removed: row.get("files_removed"),
        symbols_added: row.get("symbols_added"),
        symbols_changed: row.get("symbols_changed"),
        symbols_removed: row.get("symbols_removed"),
        notes_added: row.get("notes_added"),
    }
}

const SCAN_HISTORY_COLUMNS: &str = "id, repo, started_at::text AS started_at, files_added, files_changed, files_removed, symbols_added, symbols_changed, symbols_removed, notes_added";

/// An unbound handoff still waiting for its incoming session: the one rule
/// for "live" that refusing, binding, cancelling and `expired` share.
fn handoff_live() -> String {
    format!("(to_session IS NULL AND cancelled_at IS NULL AND created_at > now() - interval '{} hours')", agentops_graph::HANDOFF_TTL_HOURS)
}

/// A handoff that keeps its session from writing: bound and uncancelled,
/// or live. `open_handoff_from` and `record_handoff`'s guard share it.
fn handoff_open() -> String {
    format!("((to_session IS NOT NULL AND cancelled_at IS NULL) OR {})", handoff_live())
}

fn handoff_select() -> String {
    format!(r#"SELECT receipt_id, from_session, from_agent, to_agent, to_session, content_hash, reason, llm_fields, created_at::text, cancelled_at IS NOT NULL, (to_session IS NULL AND cancelled_at IS NULL AND NOT {}), COALESCE("trigger", 'manual') FROM session_handoffs"#, handoff_live())
}

fn row_to_handoff(r: &tokio_postgres::Row) -> agentops_graph::Handoff {
    agentops_graph::Handoff { receipt_id: r.get(0), from_session: r.get(1), from_agent: r.get(2), to_agent: r.get(3), to_session: r.get(4), content_hash: r.get(5), reason: r.get(6), llm_fields: r.get(7), created_at: r.get(8), cancelled: r.get(9), expired: r.get(10), trigger: agentops_graph::HandoffTrigger::from_db_str(r.get::<_, &str>(11)) }
}

impl GraphStore for PostgresGraphStore {
    fn add_node(&self, node: NewNode) -> Result<i64> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let row = client
                .query_one(
                    "INSERT INTO nodes (kind, repo, path, name, container, start_line, end_line, content) VALUES ($1,$2,$3,$4,$5,$6,$7,$8) RETURNING id",
                    &[&node.kind.as_db_str(), &node.repo, &node.path, &node.name, &node.container, &node.start_line, &node.end_line, &node.content],
                )
                .await?;
            Ok(row.get(0))
        })
    }

    fn get_node(&self, repo: &str, id: i64) -> Result<Option<Node>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let row = client.query_opt("SELECT * FROM nodes WHERE repo = $1 AND id = $2", &[&repo, &id]).await?;
            Ok(row.as_ref().map(row_to_node))
        })
    }

    fn nodes_by_kind(&self, repo: &str, kind: NodeKind) -> Result<Vec<Node>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let rows = client.query("SELECT * FROM nodes WHERE repo = $1 AND kind = $2", &[&repo, &kind.as_db_str()]).await?;
            Ok(rows.iter().map(row_to_node).collect())
        })
    }

    fn nodes_in_file(&self, repo: &str, path: &str) -> Result<Vec<Node>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let rows = client.query("SELECT * FROM nodes WHERE repo = $1 AND path = $2 ORDER BY id", &[&repo, &path]).await?;
            Ok(rows.iter().map(row_to_node).collect())
        })
    }

    fn nodes_mentioning(&self, repo: &str, needle: &str, kinds: &[NodeKind], limit: usize) -> Result<Vec<Node>> {
        let kinds: Vec<&str> = kinds.iter().map(|k| k.as_db_str()).collect();
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let rows = client.query("SELECT * FROM nodes WHERE repo = $1 AND kind = ANY($2) AND strpos(LOWER(content), LOWER($3)) > 0 ORDER BY id LIMIT $4", &[&repo, &kinds, &needle, &(limit as i64)]).await?;
            Ok(rows.iter().map(row_to_node).collect())
        })
    }

    fn count_files_named(&self, repo: &str, basename: &str) -> Result<usize> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let row = client.query_one("SELECT COUNT(*) FROM nodes WHERE repo = $1 AND kind = 'file' AND (path = $2 OR right(path, length($2) + 1) = '/' || $2)", &[&repo, &basename]).await?;
            Ok(row.get::<_, i64>(0) as usize)
        })
    }

    fn nodes_pinned(&self, repo: &str) -> Result<Vec<Node>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let rows = client.query("SELECT * FROM nodes WHERE repo = $1 AND prominence = 'pinned'", &[&repo]).await?;
            Ok(rows.iter().map(row_to_node).collect())
        })
    }

    fn all_nodes(&self, repo: &str) -> Result<Vec<Node>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let rows = client.query("SELECT * FROM nodes WHERE repo = $1", &[&repo]).await?;
            Ok(rows.iter().map(row_to_node).collect())
        })
    }

    fn find_node(&self, repo: &str, kind: NodeKind, path: Option<&str>, name: Option<&str>, container: Option<&str>) -> Result<Option<Node>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let row = client
                .query_opt(
                    "SELECT * FROM nodes WHERE repo = $1 AND kind = $2 AND path IS NOT DISTINCT FROM $3 AND name IS NOT DISTINCT FROM $4 AND container IS NOT DISTINCT FROM $5",
                    &[&repo, &kind.as_db_str(), &path, &name, &container],
                )
                .await?;
            Ok(row.as_ref().map(row_to_node))
        })
    }

    fn update_node(&self, repo: &str, id: i64, start_line: Option<i64>, end_line: Option<i64>, content: Option<String>) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("UPDATE nodes SET start_line = $1, end_line = $2, content = $3 WHERE repo = $4 AND id = $5", &[&start_line, &end_line, &content, &repo, &id]).await?;
            Ok(())
        })
    }

    fn set_curation(&self, repo: &str, node_id: i64, prominence: NodeProminence, reason: Option<&str>) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("UPDATE nodes SET curated = $5, prominence = $1, curation_reason = $2 WHERE repo = $3 AND id = $4", &[&prominence.as_db_str(), &reason, &repo, &node_id, &(prominence != NodeProminence::NeedsReview)]).await?;
            Ok(())
        })
    }

    fn set_memory_class(&self, repo: &str, node_id: i64, class: MemoryClass, until: Option<&str>) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("UPDATE nodes SET memory_class = $1, class_until = $2 WHERE repo = $3 AND id = $4", &[&class.as_db_str(), &until, &repo, &node_id]).await?;
            Ok(())
        })
    }

    fn set_memory_scope(&self, repo: &str, node_id: i64, hosts: Option<&[String]>) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("UPDATE nodes SET applies_to = $1 WHERE repo = $2 AND id = $3", &[&agentops_graph::scope_to_db(hosts), &repo, &node_id]).await?;
            Ok(())
        })
    }

    fn set_provenance(&self, repo: &str, node_id: i64, provenance: &Provenance) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let origin = provenance.origin.map(|o| o.as_db_str());
            let changed = client
                .execute(
                    "UPDATE nodes SET written_by_agent = COALESCE(written_by_agent, $1), written_in_session = COALESCE(written_in_session, $2), origin = COALESCE(origin, $3) WHERE repo = $4 AND id = $5",
                    &[&provenance.agent, &provenance.session, &origin, &repo, &node_id],
                )
                .await?;
            anyhow::ensure!(changed == 1, "no node {node_id} in {repo}");
            Ok(())
        })
    }

    fn set_node_kind(&self, repo: &str, node_id: i64, kind: NodeKind) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("UPDATE nodes SET kind = $1 WHERE repo = $2 AND id = $3", &[&kind.as_db_str(), &repo, &node_id]).await?;
            Ok(())
        })
    }

    fn rename_node(&self, repo: &str, node_id: i64, path: Option<&str>, name: &str) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("UPDATE nodes SET path = $1, name = $2 WHERE repo = $3 AND id = $4", &[&path, &name, &repo, &node_id]).await?;
            Ok(())
        })
    }

    fn delete_nodes(&self, repo: &str, ids: &[i64]) -> Result<()> {
        if ids.is_empty() {
            return Ok(());
        }
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            // Edges cascade (schema's `ON DELETE CASCADE`), and `embedding`
            // is a plain column on `nodes` itself — unlike SqliteGraphStore
            // (a separate `vec0` virtual table it must explicitly clean up
            // to avoid orphan rows), there's nothing else to delete here.
            client.execute("DELETE FROM nodes WHERE repo = $1 AND id = ANY($2)", &[&repo, &ids]).await?;
            Ok(())
        })
    }

    fn add_edge(&self, repo: &str, src_id: i64, dst_id: i64, relation: EdgeRelation) -> Result<i64> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let row = client
                .query_one(
                    "INSERT INTO edges (repo, src_id, dst_id, relation, weight, updated_at) VALUES ($1,$2,$3,$4,1.0,now()) RETURNING id",
                    &[&repo, &src_id, &dst_id, &relation.as_db_str()],
                )
                .await?;
            Ok(row.get(0))
        })
    }

    fn reinforce_edge(&self, repo: &str, edge_id: i64, bump_confirmed_at: bool) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = if bump_confirmed_at {
                "UPDATE edges SET weight = LEAST(weight + 0.5, 5.0), updated_at = now() WHERE repo = $1 AND id = $2"
            } else {
                "UPDATE edges SET weight = LEAST(weight + 0.5, 5.0) WHERE repo = $1 AND id = $2"
            };
            client.execute(sql, &[&repo, &edge_id]).await?;
            Ok(())
        })
    }

    fn edges_from(&self, repo: &str, src_id: i64) -> Result<Vec<Edge>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = format!("SELECT {EDGES_COLUMNS} FROM edges WHERE repo = $1 AND src_id = $2");
            let rows = client.query(&sql, &[&repo, &src_id]).await?;
            Ok(rows.iter().map(row_to_edge).collect())
        })
    }

    fn edges_to(&self, repo: &str, dst_id: i64) -> Result<Vec<Edge>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = format!("SELECT {EDGES_COLUMNS} FROM edges WHERE repo = $1 AND dst_id = $2");
            let rows = client.query(&sql, &[&repo, &dst_id]).await?;
            Ok(rows.iter().map(row_to_edge).collect())
        })
    }

    fn all_edges(&self, repo: &str) -> Result<Vec<Edge>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = format!("SELECT {EDGES_COLUMNS} FROM edges WHERE repo = $1");
            let rows = client.query(&sql, &[&repo]).await?;
            Ok(rows.iter().map(row_to_edge).collect())
        })
    }

    fn delete_edges_from(&self, repo: &str, src_id: i64, relation: EdgeRelation) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("DELETE FROM edges WHERE repo = $1 AND src_id = $2 AND relation = $3", &[&repo, &src_id, &relation.as_db_str()]).await?;
            Ok(())
        })
    }

    fn delete_edge(&self, repo: &str, edge_id: i64) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("DELETE FROM edges WHERE repo = $1 AND id = $2", &[&repo, &edge_id]).await?;
            Ok(())
        })
    }

    fn record_scan(&self, repo: &str, entries: &[NewScanHistoryEntry]) -> Result<i64> {
        self.rt.block_on(async {
            let mut client = self.pool.get().await?;
            let txn = client.transaction().await?;

            let count = |kind: NodeKind, change: ScanChange| entries.iter().filter(|e| e.kind == kind && e.change == change).count() as i64;
            let files_added = count(NodeKind::File, ScanChange::Added);
            let files_changed = count(NodeKind::File, ScanChange::Changed);
            let files_removed = count(NodeKind::File, ScanChange::Removed);
            let symbols_added = count(NodeKind::Symbol, ScanChange::Added);
            let symbols_changed = count(NodeKind::Symbol, ScanChange::Changed);
            let symbols_removed = count(NodeKind::Symbol, ScanChange::Removed);
            let notes_added = entries.iter().filter(|e| matches!(e.kind, NodeKind::Gotcha | NodeKind::Decision | NodeKind::Note) && e.change == ScanChange::Added).count() as i64;

            let row = txn
                .query_one(
                    "INSERT INTO scan_history (repo, files_added, files_changed, files_removed, symbols_added, symbols_changed, symbols_removed, notes_added) VALUES ($1,$2,$3,$4,$5,$6,$7,$8) RETURNING id",
                    &[&repo, &files_added, &files_changed, &files_removed, &symbols_added, &symbols_changed, &symbols_removed, &notes_added],
                )
                .await?;
            let scan_id: i64 = row.get(0);

            for entry in entries {
                txn.execute(
                    "INSERT INTO scan_history_entries (scan_id, node_id, kind, path, name, change) VALUES ($1,$2,$3,$4,$5,$6)",
                    &[&scan_id, &entry.node_id, &entry.kind.as_db_str(), &entry.path, &entry.name, &entry.change.as_db_str()],
                )
                .await?;
            }

            txn.commit().await?;
            Ok(scan_id)
        })
    }

    fn latest_scan(&self, repo: &str) -> Result<Option<ScanHistory>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = format!("SELECT {SCAN_HISTORY_COLUMNS} FROM scan_history WHERE repo = $1 ORDER BY started_at DESC, id DESC LIMIT 1");
            let row = client.query_opt(&sql, &[&repo]).await?;
            Ok(row.as_ref().map(row_to_scan_history))
        })
    }

    fn list_scans(&self, repo: &str) -> Result<Vec<ScanHistory>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = format!("SELECT {SCAN_HISTORY_COLUMNS} FROM scan_history WHERE repo = $1 ORDER BY started_at DESC, id DESC");
            let rows = client.query(&sql, &[&repo]).await?;
            Ok(rows.iter().map(row_to_scan_history).collect())
        })
    }

    fn scan_entries(&self, scan_id: i64) -> Result<Vec<ScanHistoryEntry>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let rows = client.query("SELECT * FROM scan_history_entries WHERE scan_id = $1", &[&scan_id]).await?;
            Ok(rows
                .iter()
                .map(|row| {
                    let kind: String = row.get("kind");
                    let change: String = row.get("change");
                    ScanHistoryEntry {
                        id: row.get("id"),
                        scan_id: row.get("scan_id"),
                        node_id: row.get("node_id"),
                        kind: NodeKind::from_db_str(&kind),
                        path: row.get("path"),
                        name: row.get("name"),
                        change: ScanChange::from_db_str(&change),
                    }
                })
                .collect())
        })
    }

    fn set_embedding(&self, repo: &str, node_id: i64, embedding: &[f32]) -> Result<()> {
        anyhow::ensure!(embedding.len() == EMBEDDING_DIM, "embedding has {} dims, expected {EMBEDDING_DIM}", embedding.len());
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let vector = pgvector::Vector::from(embedding.to_vec());
            let updated = client.execute("UPDATE nodes SET embedding = $1 WHERE repo = $2 AND id = $3", &[&vector, &repo, &node_id]).await?;
            anyhow::ensure!(updated == 1, "node #{node_id} not found in repo {repo:?}");
            Ok(())
        })
    }

    fn get_embedding(&self, repo: &str, node_id: i64) -> Result<Option<Vec<f32>>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let row = client.query_opt("SELECT embedding FROM nodes WHERE repo = $1 AND id = $2", &[&repo, &node_id]).await?;
            let Some(row) = row else { return Ok(None) };
            let vector: Option<pgvector::Vector> = row.get("embedding");
            Ok(vector.map(|v| v.to_vec()))
        })
    }

    fn get_embeddings(&self, repo: &str, ids: &[i64]) -> Result<std::collections::HashMap<i64, Vec<f32>>> {
        if ids.is_empty() {
            return Ok(Default::default());
        }
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let rows = client.query("SELECT id, embedding FROM nodes WHERE repo = $1 AND id = ANY($2) AND embedding IS NOT NULL", &[&repo, &ids]).await?;
            Ok(rows.into_iter().map(|row| (row.get::<_, i64>("id"), row.get::<_, pgvector::Vector>("embedding").to_vec())).collect())
        })
    }

    fn search_similar(&self, repo: &str, embedding: &[f32], top_k: usize, kind: Option<NodeKind>) -> Result<Vec<(Node, f32)>> {
        anyhow::ensure!(embedding.len() == EMBEDDING_DIM, "query embedding has {} dims, expected {EMBEDDING_DIM}", embedding.len());
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let vector = pgvector::Vector::from(embedding.to_vec());
            let top_k = top_k as i64;

            // `<=>` is pgvector's cosine distance (1 - cos); the trait's
            // contract is L2, as sqlite-vec returns. For the L2-normalized
            // vectors every embedder here writes, L2 = sqrt(2 * (1 - cos)).
            // Ordering stays on `<=>`, so the cosine index still serves it.
            // Returning `<=>` raw made every `1 - d^2/2` caller read ~0.95
            // for unrelated nodes (gotcha 744217).
            let rows = match kind {
                Some(k) => {
                    client
                        .query(
                            "SELECT *, sqrt(greatest(2 * (embedding <=> $1), 0)) AS distance FROM nodes WHERE repo = $2 AND kind = $3 AND embedding IS NOT NULL ORDER BY embedding <=> $1 LIMIT $4",
                            &[&vector, &repo, &k.as_db_str(), &top_k],
                        )
                        .await?
                }
                None => {
                    client
                        .query("SELECT *, sqrt(greatest(2 * (embedding <=> $1), 0)) AS distance FROM nodes WHERE repo = $2 AND embedding IS NOT NULL ORDER BY embedding <=> $1 LIMIT $3", &[&vector, &repo, &top_k])
                        .await?
                }
            };

            Ok(rows
                .iter()
                .map(|row| {
                    let node = row_to_node(row);
                    let distance: f64 = row.get("distance");
                    (node, distance as f32)
                })
                .collect())
        })
    }

    fn count_lexical(&self, repo: &str, query: &str, kinds: &[NodeKind]) -> Result<usize> {
        if query.trim().is_empty() || kinds.is_empty() {
            return Ok(0);
        }
        let kinds: Vec<&str> = kinds.iter().map(NodeKind::as_db_str).collect();
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let row = client.query_one("SELECT count(*) FROM nodes WHERE repo = $1 AND kind = ANY($2) AND search_vector @@ plainto_tsquery('english', $3)", &[&repo, &kinds, &query]).await?;
            Ok(row.get::<_, i64>(0) as usize)
        })
    }

    fn count_nodes(&self, repo: &str, kinds: &[NodeKind]) -> Result<usize> {
        let kinds: Vec<&str> = kinds.iter().map(NodeKind::as_db_str).collect();
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let row = client.query_one("SELECT count(*) FROM nodes WHERE repo = $1 AND kind = ANY($2)", &[&repo, &kinds]).await?;
            Ok(row.get::<_, i64>(0) as usize)
        })
    }

    // Ties on ts_rank break on id: without it, which tied rows make the
    // LIMIT followed physical row order, and one new note moved recall
    // cases (gotcha 326954, milestone 4).
    fn search_lexical(&self, repo: &str, query: &str, top_k: usize, kind: Option<NodeKind>) -> Result<Vec<(Node, f32)>> {
        if query.trim().is_empty() {
            return Ok(vec![]);
        }
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let top_k = top_k as i64;
            let rows = match kind {
                Some(k) => {
                    client
                        .query(
                            "SELECT *, ts_rank(search_vector, plainto_tsquery('english', $1)) AS rank FROM nodes \
                             WHERE repo = $2 AND kind = $3 AND search_vector @@ plainto_tsquery('english', $1) \
                             ORDER BY rank DESC, id LIMIT $4",
                            &[&query, &repo, &k.as_db_str(), &top_k],
                        )
                        .await?
                }
                None => {
                    client
                        .query(
                            "SELECT *, ts_rank(search_vector, plainto_tsquery('english', $1)) AS rank FROM nodes \
                             WHERE repo = $2 AND search_vector @@ plainto_tsquery('english', $1) \
                             ORDER BY rank DESC, id LIMIT $3",
                            &[&query, &repo, &top_k],
                        )
                        .await?
                }
            };
            Ok(rows.iter().map(|row| (row_to_node(row), row.get::<_, f32>("rank"))).collect())
        })
    }

    fn search_lexical_ties(&self, repo: &str, query: &str, top_k: usize, kind: Option<NodeKind>) -> Result<Vec<(Node, f32)>> {
        if query.trim().is_empty() {
            return Ok(vec![]);
        }
        // WITH TIES can't tie on the unique id, so the id order is applied
        // outside; the outer LIMIT is the cap.
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let (top_k, max) = (top_k as i64, (top_k * agentops_graph::LEXICAL_TIES_MAX_FACTOR) as i64);
            let kind = kind.map(|k| k.as_db_str());
            let rows = client
                .query(
                    "SELECT * FROM (SELECT *, ts_rank(search_vector, plainto_tsquery('english', $1)) AS rank FROM nodes \
                     WHERE repo = $2 AND ($3::text IS NULL OR kind = $3) AND search_vector @@ plainto_tsquery('english', $1) \
                     ORDER BY rank DESC FETCH FIRST $4 ROWS WITH TIES) t ORDER BY rank DESC, id LIMIT $5",
                    &[&query, &repo, &kind, &top_k, &max],
                )
                .await?;
            Ok(rows.iter().map(|row| (row_to_node(row), row.get::<_, f32>("rank"))).collect())
        })
    }

    fn search_exact(&self, repo: &str, query: &str, top_k: usize, kind: Option<NodeKind>) -> Result<Vec<(Node, f32)>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let top_k = top_k as i64;
            let rows = client
                .query(
                    "SELECT * FROM nodes WHERE repo = $1 AND ($2::text IS NULL OR kind = $2) AND (LOWER(name) = LOWER($3) OR LOWER(name) LIKE '%' || LOWER($3) || '%') \
                     ORDER BY CASE WHEN LOWER(name) = LOWER($3) THEN 0 ELSE 1 END, LENGTH(name) LIMIT $4",
                    &[&repo, &kind.map(|k| k.as_db_str()), &query, &top_k],
                )
                .await?;
            Ok(rows
                .iter()
                .map(|row| {
                    let node = row_to_node(row);
                    let exact = node.name.as_deref().is_some_and(|name| name.eq_ignore_ascii_case(query));
                    (node, if exact { 0.0 } else { 1.0 })
                })
                .collect())
        })
    }

    fn refresh_repo_state(&self, repo: &str) -> Result<RepoState> {
        // Ranking uses the exact same `rank_notes_by_weight` free function
        // `SqliteGraphStore` calls — computed in Rust, not in SQL, so the
        // two backends can never silently diverge on what "top" means.
        let top_gotcha_ids = rank_notes_by_weight(self, repo, NodeKind::Gotcha)?;
        let top_decision_ids = rank_notes_by_weight(self, repo, NodeKind::Decision)?;
        let last_scan_id = self.latest_scan(repo)?.map(|s| s.id);
        let gotcha_json = serde_json::to_string(&top_gotcha_ids)?;
        let decision_json = serde_json::to_string(&top_decision_ids)?;

        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let row = client
                .query_one(
                    "INSERT INTO repo_state (repo, updated_at, last_scan_id, top_gotcha_ids, top_decision_ids)
                     VALUES ($1, now(), $2, $3, $4)
                     ON CONFLICT (repo) DO UPDATE SET
                        updated_at = excluded.updated_at,
                        last_scan_id = excluded.last_scan_id,
                        top_gotcha_ids = excluded.top_gotcha_ids,
                        top_decision_ids = excluded.top_decision_ids
                     RETURNING updated_at::text",
                    &[&repo, &last_scan_id, &gotcha_json, &decision_json],
                )
                .await?;
            let updated_at: String = row.get(0);
            Ok(RepoState { repo: repo.to_string(), updated_at, last_scan_id, top_gotcha_ids, top_decision_ids })
        })
    }

    fn get_repo_state(&self, repo: &str) -> Result<Option<RepoState>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let row = client
                .query_opt("SELECT repo, updated_at::text AS updated_at, last_scan_id, top_gotcha_ids, top_decision_ids FROM repo_state WHERE repo = $1", &[&repo])
                .await?;
            Ok(row.as_ref().map(row_to_repo_state))
        })
    }

    fn save_doc_page(&self, repo: &str, generated_at: &str, content_json: &str) -> Result<()> {
        // `generated_at` comes from the caller (it's the same
        // `ScanHistory.started_at` text value already embedded inside
        // `content_json`'s `DocPage.generated_at` field — see
        // `agentops-mcp`'s orchestration) rather than a fresh `now()` here,
        // so the DB column and the JSON blob's own field can never drift
        // apart. `::timestamptz` parses the TEXT scan timestamp — but the
        // parameter itself must still be sent as TEXT on the wire (an
        // explicit `prepare_typed`, not left to the driver's own inference
        // from the `::timestamptz` cast site, which describes the
        // placeholder itself as `timestamptz` and then rejects a `&str`
        // value outright with "cannot convert between the Rust type `&str`
        // and the Postgres type `timestamptz`" — caught live via
        // `migrate-graph`'s dry run, this path had never actually been
        // exercised against Postgres before).
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let stmt = client
                .prepare_typed(
                    "INSERT INTO doc_pages (repo, generated_at, content)
                     VALUES ($1, $2::timestamptz, $3)
                     ON CONFLICT (repo) DO UPDATE SET
                        generated_at = excluded.generated_at,
                        content = excluded.content",
                    &[tokio_postgres::types::Type::TEXT, tokio_postgres::types::Type::TEXT, tokio_postgres::types::Type::TEXT],
                )
                .await?;
            client.execute(&stmt, &[&repo, &generated_at, &content_json]).await?;
            Ok(())
        })
    }

    fn get_doc_page(&self, repo: &str) -> Result<Option<(String, String)>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let row = client.query_opt("SELECT generated_at::text AS generated_at, content FROM doc_pages WHERE repo = $1", &[&repo]).await?;
            Ok(row.as_ref().map(|r| (r.get::<_, String>(0), r.get::<_, String>(1))))
        })
    }

    fn snapshot_node_version(&self, node_id: i64, content: Option<&str>, start_line: Option<i64>, end_line: Option<i64>) -> Result<()> {
        self.rt.block_on(async {
            let mut client = self.pool.get().await?;
            let txn = client.transaction().await?;
            txn.execute("UPDATE node_versions SET valid_until = now() WHERE node_id = $1 AND valid_until IS NULL", &[&node_id]).await?;
            txn.execute(
                "INSERT INTO node_versions (node_id, content, start_line, end_line, valid_from, valid_until) VALUES ($1, $2, $3, $4, now(), NULL)",
                &[&node_id, &content, &start_line, &end_line],
            )
            .await?;
            txn.commit().await?;
            Ok(())
        })
    }

    fn close_node_version(&self, node_id: i64) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("UPDATE node_versions SET valid_until = now() WHERE node_id = $1 AND valid_until IS NULL", &[&node_id]).await?;
            Ok(())
        })
    }

    fn node_history(&self, node_id: i64) -> Result<Vec<NodeVersion>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = format!("SELECT {NODE_VERSIONS_COLUMNS} FROM node_versions WHERE node_id = $1 ORDER BY id DESC");
            let rows = client.query(&sql, &[&node_id]).await?;
            Ok(rows.iter().map(row_to_node_version).collect())
        })
    }

    fn node_as_of(&self, node_id: i64, timestamp: &str) -> Result<Option<NodeVersion>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = format!(
                "SELECT {NODE_VERSIONS_COLUMNS} FROM node_versions \
                 WHERE node_id = $1 AND valid_from <= $2::timestamptz AND (valid_until IS NULL OR valid_until > $2::timestamptz) \
                 ORDER BY id DESC LIMIT 1"
            );
            // Same `prepare_typed` fix as `save_doc_page`: the `::timestamptz`
            // cast makes the driver describe $2 as `timestamptz`, which a
            // `&str` value can't satisfy directly.
            let stmt = client.prepare_typed(&sql, &[tokio_postgres::types::Type::INT8, tokio_postgres::types::Type::TEXT]).await?;
            let row = client.query_opt(&stmt, &[&node_id, &timestamp]).await?;
            Ok(row.as_ref().map(row_to_node_version))
        })
    }

    fn record_session_event_in(&self, repo: &str, session_id: &str, tool_name: &str, description: &str, node_id: Option<i64>, event_kind: &str, agent_id: Option<&str>) -> Result<i64> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let row = client
                .query_one(
                    "INSERT INTO session_events (repo, session_id, tool_name, description, node_id, event_kind, agent_id) VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id",
                    &[&repo, &session_id, &tool_name, &description, &node_id, &event_kind, &agent_id],
                )
                .await?;
            Ok(row.get(0))
        })
    }

    fn claim_shown(&self, repo: &str, session_id: &str, context: &str, ids: &[i64], source: &str) -> Result<Vec<i64>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let rows = client
                .query(
                    "INSERT INTO recall_shown (repo, session_id, context, node_id, source) SELECT $1, $2, $3, id, $5 FROM unnest($4::bigint[]) AS id \
                     ON CONFLICT DO NOTHING RETURNING node_id",
                    &[&repo, &session_id, &context, &ids, &source],
                )
                .await?;
            let won: std::collections::HashSet<i64> = rows.iter().map(|r| r.get(0)).collect();
            Ok(ids.iter().copied().filter(|id| won.contains(id)).collect())
        })
    }

    fn record_proposal(&self, repo: &str, proposal_id: i64, source_ids: &[i64], sources_digest: &str) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("INSERT INTO consolidation_proposals (repo, proposal_id, source_ids, sources_digest, state) VALUES ($1, $2, $3, $4, 'proposed')", &[&repo, &proposal_id, &agentops_graph::ids_to_db(source_ids), &sources_digest]).await?;
            Ok(())
        })
    }

    fn proposals(&self, repo: &str) -> Result<Vec<agentops_graph::ConsolidationProposal>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let rows = client.query("SELECT proposal_id, source_ids, sources_digest, state, created_at FROM consolidation_proposals WHERE repo = $1 ORDER BY created_at, proposal_id", &[&repo]).await?;
            Ok(rows.iter().map(|r| agentops_graph::ConsolidationProposal { proposal_id: r.get(0), source_ids: agentops_graph::ids_from_db(r.get::<_, &str>(1)), sources_digest: r.get(2), state: r.get(3), created_at: r.get(4) }).collect())
        })
    }

    fn set_proposal_state(&self, repo: &str, proposal_id: i64, state: &str) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let n = client.execute("UPDATE consolidation_proposals SET state = $1 WHERE repo = $2 AND proposal_id = $3", &[&state, &repo, &proposal_id]).await?;
            anyhow::ensure!(n == 1, "no proposal {proposal_id}");
            Ok(())
        })
    }

    fn created_at(&self, repo: &str, ids: &[i64]) -> Result<HashMap<i64, String>> {
        if ids.is_empty() {
            return Ok(HashMap::new());
        }
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let rows = client.query("SELECT id, to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD HH24:MI:SS') AS created_at FROM nodes WHERE repo = $1 AND id = ANY($2) AND created_at IS NOT NULL", &[&repo, &ids]).await?;
            Ok(rows.iter().map(|r| (r.get::<_, i64>(0), r.get::<_, String>(1))).collect())
        })
    }

    fn set_created_at(&self, repo: &str, id: i64, at: Option<&str>) -> Result<()> {
        // `$3::timestamptz` would make tokio-postgres bind a TIMESTAMPTZ,
        // which a Rust &str can't serialize to; binding text and casting
        // in SQL takes the store's own text form back.
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("UPDATE nodes SET created_at = ($3::text)::timestamptz WHERE repo = $1 AND id = $2", &[&repo, &id, &at]).await?;
            Ok(())
        })
    }

    fn set_review_state(&self, repo: &str, row: &agentops_graph::ReviewState) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client
                .execute(
                    "INSERT INTO review_findings (repo, fingerprint, category, state, reason) VALUES ($1, $2, $3, $4, $5) \
                     ON CONFLICT (repo, fingerprint) DO UPDATE SET category = CASE WHEN EXCLUDED.category = '' THEN review_findings.category ELSE EXCLUDED.category END, \
                     state = EXCLUDED.state, reason = EXCLUDED.reason, updated_at = now()",
                    &[&repo, &row.fingerprint, &row.category, &row.state, &row.reason],
                )
                .await?;
            Ok(())
        })
    }

    fn review_states(&self, repo: &str) -> Result<Vec<agentops_graph::ReviewState>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let rows = client.query("SELECT fingerprint, category, state, reason, updated_at::text AS updated_at FROM review_findings WHERE repo = $1 ORDER BY fingerprint", &[&repo]).await?;
            Ok(rows.iter().map(|r| agentops_graph::ReviewState { fingerprint: r.get(0), category: r.get(1), state: r.get(2), reason: r.get(3), updated_at: r.get(4) }).collect())
        })
    }

    fn record_not_worth(&self, repo: &str, candidate_id: &str, sources_digest: &str) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client
                .execute(
                    "INSERT INTO consolidation_not_worth (repo, candidate_id, sources_digest) VALUES ($1, $2, $3) \
                     ON CONFLICT (repo, candidate_id) DO UPDATE SET sources_digest = EXCLUDED.sources_digest, created_at = now()::text",
                    &[&repo, &candidate_id, &sources_digest],
                )
                .await?;
            Ok(())
        })
    }

    fn claim_hook_reply(&self, repo: &str, key: &str) -> Result<agentops_graph::HookClaim> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("DELETE FROM hook_replies WHERE created_at < now() - interval '1 day'", &[]).await?;
            if client.execute("INSERT INTO hook_replies (repo, event_id, state) VALUES ($1, $2, 'pending') ON CONFLICT DO NOTHING", &[&repo, &key]).await? == 1 {
                return Ok(agentops_graph::HookClaim::New);
            }
            let row = client.query_one("SELECT state, output FROM hook_replies WHERE repo = $1 AND event_id = $2", &[&repo, &key]).await?;
            let state: String = row.get(0);
            Ok(if state == "done" { agentops_graph::HookClaim::Done(row.get(1)) } else { agentops_graph::HookClaim::Pending })
        })
    }

    fn finish_hook_reply(&self, repo: &str, key: &str, output: Option<&str>) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("UPDATE hook_replies SET state = 'done', output = $1 WHERE repo = $2 AND event_id = $3", &[&output, &repo, &key]).await?;
            Ok(())
        })
    }

    fn release_hook_reply(&self, repo: &str, key: &str) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("DELETE FROM hook_replies WHERE repo = $1 AND event_id = $2", &[&repo, &key]).await?;
            Ok(())
        })
    }

    fn record_handoff(&self, repo: &str, h: &agentops_graph::Handoff) -> Result<bool> {
        self.rt.block_on(async {
            let mut client = self.pool.get().await?;
            let txn = client.transaction().await?;
            // The guard needs READ COMMITTED: each statement then sees rows
            // committed before it, so after the lock the insert sees a
            // concurrent handoff's row. Under REPEATABLE READ the snapshot
            // would predate the lock and both would insert.
            txn.batch_execute("SET TRANSACTION ISOLATION LEVEL READ COMMITTED").await?;
            txn.execute("SELECT pg_advisory_xact_lock(hashtextextended($1 || chr(31) || $2, 0))", &[&repo, &h.from_session]).await?;
            let sql = format!(
                "INSERT INTO session_handoffs (repo, receipt_id, from_session, from_agent, to_agent, content_hash, reason, llm_fields, created_at, to_session, cancelled_at, \"trigger\") \
                 SELECT $1, $2, $3, $4, $5, $6, $7, $8, COALESCE(NULLIF($9, '')::timestamptz, now()), $10, CASE WHEN $11 THEN now() END, $12 \
                 WHERE NOT EXISTS (SELECT 1 FROM session_handoffs WHERE repo = $1 AND from_session = $3 AND {})",
                handoff_open()
            );
            let inserted = txn.execute(&sql, &[&repo, &h.receipt_id, &h.from_session, &h.from_agent, &h.to_agent, &h.content_hash, &h.reason, &h.llm_fields, &h.created_at, &h.to_session, &h.cancelled, &h.trigger.as_db_str()]).await? == 1;
            txn.commit().await?;
            Ok(inserted)
        })
    }

    fn handoffs(&self, repo: &str, session: Option<&str>) -> Result<Vec<agentops_graph::Handoff>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let rows = client.query(&format!("{} WHERE repo = $1 AND ($2::text IS NULL OR from_session = $2 OR to_session = $2) ORDER BY created_at, receipt_id", handoff_select()), &[&repo, &session]).await?;
            Ok(rows.iter().map(row_to_handoff).collect())
        })
    }

    fn open_handoff_from(&self, repo: &str, session: &str) -> Result<Option<agentops_graph::Handoff>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = format!("{} WHERE repo = $1 AND from_session = $2 AND {} ORDER BY created_at DESC, receipt_id DESC LIMIT 1", handoff_select(), handoff_open());
            Ok(client.query_opt(&sql, &[&repo, &session]).await?.as_ref().map(row_to_handoff))
        })
    }

    fn bind_handoff(&self, repo: &str, receipt_id: i64, to_session: &str) -> Result<bool> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = format!("UPDATE session_handoffs SET to_session = $3 WHERE repo = $1 AND receipt_id = $2 AND {}", handoff_live());
            Ok(client.execute(&sql, &[&repo, &receipt_id, &to_session]).await? == 1)
        })
    }

    fn cancel_handoff(&self, repo: &str, receipt_id: i64) -> Result<bool> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            Ok(client.execute(&format!("UPDATE session_handoffs SET cancelled_at = now() WHERE repo = $1 AND receipt_id = $2 AND {}", handoff_live()), &[&repo, &receipt_id]).await? == 1)
        })
    }

    fn create_plan(&self, repo: &str, title: &str, goal: &str, decided: &[String], session: Option<&str>, milestones: &[agentops_graph::NewMilestone]) -> Result<i64> {
        let decided = serde_json::to_string(decided)?;
        self.rt.block_on(async {
            let mut client = self.pool.get().await?;
            let txn = client.transaction().await?;
            let now = agentops_graph::unix_now();
            let plan_id: i64 = txn.query_one("INSERT INTO plans (repo, title, goal, decided, created_session, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $6) RETURNING id", &[&repo, &title, &goal, &decided, &session, &now]).await?.get(0);
            for (i, m) in milestones.iter().enumerate() {
                let position = i as i64 + 1;
                let milestone_id: i64 = txn.query_one("INSERT INTO plan_milestones (repo, plan_id, position, title, goal) VALUES ($1, $2, $3, $4, $5) RETURNING id", &[&repo, &plan_id, &position, &m.title, &m.goal]).await?.get(0);
                for (j, p) in m.phases.iter().enumerate() {
                    let position = j as i64 + 1;
                    txn.execute("INSERT INTO plan_phases (repo, milestone_id, position, title, contract, updated_at) VALUES ($1, $2, $3, $4, $5, $6)", &[&repo, &milestone_id, &position, &p.title, &p.contract, &now]).await?;
                }
            }
            txn.commit().await?;
            Ok(plan_id)
        })
    }

    fn plans(&self, repo: &str, plan_id: Option<i64>) -> Result<Vec<agentops_graph::Plan>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let plans = client
                .query("SELECT id, title, goal, decided, created_session, created_at, updated_at FROM plans WHERE repo = $1 AND ($2::bigint IS NULL OR id = $2) ORDER BY id", &[&repo, &plan_id])
                .await?
                .iter()
                .map(|r| agentops_graph::Plan { id: r.get(0), title: r.get(1), goal: r.get(2), decided: serde_json::from_str(r.get(3)).unwrap_or_default(), created_session: r.get(4), created_at: r.get(5), updated_at: r.get(6), milestones: Vec::new(), links: Vec::new() })
                .collect();
            let milestones = client
                .query("SELECT plan_id, id, position, title, goal, rev, approved_rev, approved_at, approved_by, approved_session FROM plan_milestones WHERE repo = $1 AND ($2::bigint IS NULL OR plan_id = $2) ORDER BY plan_id, position, id", &[&repo, &plan_id])
                .await?
                .iter()
                .map(|r| (r.get(0), agentops_graph::Milestone { id: r.get(1), position: r.get(2), title: r.get(3), goal: r.get(4), rev: r.get(5), approved_rev: r.get(6), approved_at: r.get(7), approved_by: r.get(8), approved_session: r.get(9), phases: Vec::new() }))
                .collect();
            let phases = client
                .query("SELECT p.milestone_id, p.id, p.position, p.title, p.contract, p.status, p.result, p.updated_at, p.base_sha, p.merge_approved_sha, p.merge_approved_by, p.merged_sha FROM plan_phases p JOIN plan_milestones m ON m.id = p.milestone_id WHERE p.repo = $1 AND ($2::bigint IS NULL OR m.plan_id = $2) ORDER BY p.milestone_id, p.position, p.id", &[&repo, &plan_id])
                .await?
                .iter()
                .map(|r| {
                    (
                        r.get(0),
                        agentops_graph::Phase { id: r.get(1), position: r.get(2), title: r.get(3), contract: r.get(4), status: agentops_graph::PhaseStatus::from_db_str(r.get(5)).unwrap_or_default(), result: r.get(6), updated_at: r.get(7), base_sha: r.get(8), merge_approved_sha: r.get(9), merge_approved_by: r.get(10), merged_sha: r.get(11) },
                    )
                })
                .collect();
            let links = client
                .query("SELECT plan_id, node_id, relation FROM plan_links WHERE repo = $1 AND ($2::bigint IS NULL OR plan_id = $2) ORDER BY plan_id, node_id", &[&repo, &plan_id])
                .await?
                .iter()
                .map(|r| (r.get(0), agentops_graph::PlanLink { node_id: r.get(1), relation: r.get(2) }))
                .collect();
            Ok(agentops_graph::assemble_plans((plans, milestones, phases, links)))
        })
    }

    fn update_plan(&self, repo: &str, plan_id: i64, title: Option<&str>, goal: Option<&str>, decided: Option<&[String]>) -> Result<bool> {
        let decided = decided.map(serde_json::to_string).transpose()?;
        self.rt.block_on(async {
            let mut client = self.pool.get().await?;
            let txn = client.transaction().await?;
            let changed = txn.execute("UPDATE plans SET title = COALESCE($3, title), goal = COALESCE($4, goal), decided = COALESCE($5, decided), updated_at = $6 WHERE repo = $1 AND id = $2", &[&repo, &plan_id, &title, &goal, &decided, &agentops_graph::unix_now()]).await? == 1;
            if changed {
                txn.execute("UPDATE plan_milestones SET rev = rev + 1 WHERE repo = $1 AND plan_id = $2", &[&repo, &plan_id]).await?;
            }
            txn.commit().await?;
            Ok(changed)
        })
    }

    fn set_milestone(&self, repo: &str, plan_id: i64, milestone_id: Option<i64>, title: &str, goal: &str) -> Result<Option<i64>> {
        self.rt.block_on(async {
            let mut client = self.pool.get().await?;
            let txn = client.transaction().await?;
            let id = match milestone_id {
                Some(id) => (txn.execute("UPDATE plan_milestones SET title = $4, goal = $5, rev = rev + 1 WHERE repo = $1 AND plan_id = $2 AND id = $3", &[&repo, &plan_id, &id, &title, &goal]).await? == 1).then_some(id),
                None => match txn.query_opt("SELECT 1 FROM plans WHERE repo = $1 AND id = $2 FOR UPDATE", &[&repo, &plan_id]).await? {
                    Some(_) => Some(txn.query_one("INSERT INTO plan_milestones (repo, plan_id, position, title, goal) SELECT $1, $2, COALESCE(MAX(position), 0) + 1, $3, $4 FROM plan_milestones WHERE plan_id = $2 RETURNING id", &[&repo, &plan_id, &title, &goal]).await?.get(0)),
                    None => None,
                },
            };
            if id.is_some() {
                txn.execute("UPDATE plans SET updated_at = $3 WHERE repo = $1 AND id = $2", &[&repo, &plan_id, &agentops_graph::unix_now()]).await?;
            }
            txn.commit().await?;
            Ok(id)
        })
    }

    fn set_phase(&self, repo: &str, milestone_id: i64, phase_id: Option<i64>, phase: &agentops_graph::NewPhase) -> Result<agentops_graph::PhaseEdit> {
        use agentops_graph::{PhaseEdit, PhaseStatus};
        self.rt.block_on(async {
            let mut client = self.pool.get().await?;
            let txn = client.transaction().await?;
            let now = agentops_graph::unix_now();
            // The milestone row is locked first, so an approval waits for
            // the edit and then sees its new rev.
            if txn.query_opt("SELECT 1 FROM plan_milestones WHERE repo = $1 AND id = $2 FOR UPDATE", &[&repo, &milestone_id]).await?.is_none() {
                return Ok(PhaseEdit::Missing);
            }
            let edit = match phase_id {
                Some(id) => match txn.query_opt("SELECT status FROM plan_phases WHERE repo = $1 AND milestone_id = $2 AND id = $3 FOR UPDATE", &[&repo, &milestone_id, &id]).await? {
                    None => PhaseEdit::Missing,
                    Some(r) => match PhaseStatus::from_db_str(r.get(0)).unwrap_or_default() {
                        locked @ (PhaseStatus::Running | PhaseStatus::InReview) => PhaseEdit::Locked(locked),
                        _ => {
                            txn.execute("UPDATE plan_phases SET title = $2, contract = $3, updated_at = $4 WHERE id = $1", &[&id, &phase.title, &phase.contract, &now]).await?;
                            PhaseEdit::Written(id)
                        }
                    },
                },
                None => PhaseEdit::Written(txn.query_one("INSERT INTO plan_phases (repo, milestone_id, position, title, contract, updated_at) SELECT $1, $2, COALESCE(MAX(position), 0) + 1, $3, $4, $5 FROM plan_phases WHERE milestone_id = $2 RETURNING id", &[&repo, &milestone_id, &phase.title, &phase.contract, &now]).await?.get(0)),
            };
            if matches!(edit, PhaseEdit::Written(_)) {
                txn.execute("UPDATE plan_milestones SET rev = rev + 1 WHERE id = $1", &[&milestone_id]).await?;
            }
            txn.commit().await?;
            Ok(edit)
        })
    }

    fn move_phase(&self, repo: &str, phase_id: i64, from: &[agentops_graph::PhaseStatus], to: agentops_graph::PhaseStatus, needs_approval: bool, result: Option<&str>, refs: &agentops_graph::PhaseRefs) -> Result<agentops_graph::PhaseMove> {
        use agentops_graph::{PhaseMove, PhaseStatus};
        self.rt.block_on(async {
            let mut client = self.pool.get().await?;
            let txn = client.transaction().await?;
            let Some(row) = txn.query_opt("SELECT p.status, p.contract, m.rev, m.approved_rev, p.merge_approved_sha FROM plan_phases p JOIN plan_milestones m ON m.id = p.milestone_id WHERE p.repo = $1 AND p.id = $2 FOR UPDATE", &[&repo, &phase_id]).await? else {
                return Ok(PhaseMove::Missing);
            };
            let status = PhaseStatus::from_db_str(row.get(0)).unwrap_or_default();
            let (contract, rev, approved_rev, merge_approved): (String, i64, Option<i64>, Option<String>) = (row.get(1), row.get(2), row.get(3), row.get(4));
            if !from.contains(&status) {
                return Ok(PhaseMove::From(status));
            }
            if needs_approval && approved_rev != Some(rev) {
                return Ok(PhaseMove::NotApproved);
            }
            let (base, merged, clear) = match agentops_graph::merge_check(to, result, merge_approved, refs) {
                Ok(written) => written,
                Err(refused) => return Ok(refused),
            };
            txn.execute(
                "UPDATE plan_phases SET status = $2, result = COALESCE($3, result), updated_at = $4, base_sha = COALESCE($5, base_sha), merged_sha = COALESCE($6, merged_sha), merge_approved_sha = CASE WHEN $7 THEN NULL ELSE merge_approved_sha END, merge_approved_by = CASE WHEN $7 THEN NULL ELSE merge_approved_by END WHERE id = $1",
                &[&phase_id, &to.as_db_str(), &result, &agentops_graph::unix_now(), &base, &merged, &clear],
            )
            .await?;
            txn.commit().await?;
            Ok(PhaseMove::Moved { contract, rev })
        })
    }

    fn approve_merge(&self, repo: &str, phase_id: i64, head_sha: &str, by: &str, result: Option<&str>, base_sha: Option<&str>) -> Result<bool> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            Ok(client
                .execute("UPDATE plan_phases SET merge_approved_sha = $3, merge_approved_by = $4 WHERE repo = $1 AND id = $2 AND status = 'in_review' AND result IS NOT DISTINCT FROM $5 AND base_sha IS NOT DISTINCT FROM $6", &[&repo, &phase_id, &head_sha, &by, &result, &base_sha])
                .await?
                == 1)
        })
    }

    fn approve_milestones(&self, repo: &str, plan_id: i64, revs: &[(i64, i64)], by: &str, session: Option<&str>) -> Result<Vec<i64>> {
        let mut revs = revs.to_vec();
        // Locked in id order, so two approvals of one plan can't deadlock.
        revs.sort();
        self.rt.block_on(async {
            let mut client = self.pool.get().await?;
            let txn = client.transaction().await?;
            let now = agentops_graph::unix_now();
            let mut stale = Vec::new();
            for (milestone_id, rev) in &revs {
                txn.execute("SELECT 1 FROM plan_milestones WHERE repo = $1 AND plan_id = $2 AND id = $3 FOR UPDATE", &[&repo, &plan_id, milestone_id]).await?;
                let n = txn
                    .execute("UPDATE plan_milestones SET approved_rev = rev, approved_at = $5, approved_by = $6, approved_session = $7 WHERE repo = $1 AND plan_id = $2 AND id = $3 AND rev = $4", &[&repo, &plan_id, milestone_id, rev, &now, &by, &session])
                    .await?;
                if n == 0 {
                    stale.push(*milestone_id);
                }
            }
            if stale.is_empty() {
                txn.commit().await?;
            }
            Ok(stale)
        })
    }

    fn link_plan(&self, repo: &str, plan_id: i64, node_id: i64, relation: &str) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("INSERT INTO plan_links (repo, plan_id, node_id, relation) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING", &[&repo, &plan_id, &node_id, &relation]).await?;
            Ok(())
        })
    }

    fn import_plan(&self, repo: &str, plan: &agentops_graph::Plan) -> Result<i64> {
        let decided = serde_json::to_string(&plan.decided)?;
        self.rt.block_on(async {
            let mut client = self.pool.get().await?;
            let txn = client.transaction().await?;
            let plan_id: i64 = txn
                .query_one("INSERT INTO plans (repo, title, goal, decided, created_session, created_at, updated_at) VALUES ($1, $2, $3, $4, $5, $6, $7) RETURNING id", &[&repo, &plan.title, &plan.goal, &decided, &plan.created_session, &plan.created_at, &plan.updated_at])
                .await?
                .get(0);
            for m in &plan.milestones {
                let milestone_id: i64 = txn
                    .query_one(
                        "INSERT INTO plan_milestones (repo, plan_id, position, title, goal, rev, approved_rev, approved_at, approved_by, approved_session) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING id",
                        &[&repo, &plan_id, &m.position, &m.title, &m.goal, &m.rev, &m.approved_rev, &m.approved_at, &m.approved_by, &m.approved_session],
                    )
                    .await?
                    .get(0);
                for p in &m.phases {
                    txn.execute(
                        "INSERT INTO plan_phases (repo, milestone_id, position, title, contract, status, result, updated_at, base_sha, merge_approved_sha, merge_approved_by, merged_sha) VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)",
                        &[&repo, &milestone_id, &p.position, &p.title, &p.contract, &p.status.as_db_str(), &p.result, &p.updated_at, &p.base_sha, &p.merge_approved_sha, &p.merge_approved_by, &p.merged_sha],
                    )
                    .await?;
                }
            }
            for l in &plan.links {
                txn.execute("INSERT INTO plan_links (repo, plan_id, node_id, relation) VALUES ($1, $2, $3, $4) ON CONFLICT DO NOTHING", &[&repo, &plan_id, &l.node_id, &l.relation]).await?;
            }
            txn.commit().await?;
            Ok(plan_id)
        })
    }

    fn repo_lifecycle(&self, repo: &str) -> Result<Option<agentops_graph::RepoLifecycleRow>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let row = client.query_opt("SELECT state, changed_at::text, reason, dismissed_at::text FROM repo_lifecycle WHERE repo = $1", &[&repo]).await?;
            Ok(row.map(|r| agentops_graph::RepoLifecycleRow { state: agentops_graph::RepoLifecycle::from_db_str(r.get(0)).unwrap_or_default(), changed_at: r.get(1), reason: r.get(2), dismissed_at: r.get(3) }))
        })
    }

    fn set_repo_lifecycle(&self, repo: &str, state: agentops_graph::RepoLifecycle, reason: Option<&str>) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client
                .execute(
                    "INSERT INTO repo_lifecycle (repo, state, reason) VALUES ($1, $2, $3) \
                     ON CONFLICT (repo) DO UPDATE SET state = excluded.state, reason = excluded.reason, changed_at = now()",
                    &[&repo, &state.as_db_str(), &reason],
                )
                .await?;
            Ok(())
        })
    }

    fn dismiss_inactive(&self, repo: &str) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("INSERT INTO repo_lifecycle (repo, state, dismissed_at) VALUES ($1, 'active', now()) ON CONFLICT (repo) DO UPDATE SET dismissed_at = now()", &[&repo]).await?;
            Ok(())
        })
    }

    fn restore_repo_lifecycle(&self, repo: &str, row: &agentops_graph::RepoLifecycleRow) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client
                .execute(
                    "INSERT INTO repo_lifecycle (repo, state, changed_at, reason, dismissed_at) VALUES ($1, $2, $3::text::timestamptz, $4, $5::text::timestamptz) \
                     ON CONFLICT (repo) DO UPDATE SET state = excluded.state, changed_at = excluded.changed_at, reason = excluded.reason, dismissed_at = excluded.dismissed_at",
                    &[&repo, &row.state.as_db_str(), &row.changed_at, &row.reason, &row.dismissed_at],
                )
                .await?;
            Ok(())
        })
    }

    fn record_snippet_use(&self, repo: &str, name: &str, kind: agentops_graph::SnippetUseKind) -> Result<()> {
        let (column, from_repo) = match kind {
            agentops_graph::SnippetUseKind::Saved => ("last_saved_at", None),
            agentops_graph::SnippetUseKind::Installed { from_repo } => ("last_installed_at", Some(from_repo)),
            agentops_graph::SnippetUseKind::Checked => ("last_checked_at", None),
        };
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = format!(
                "INSERT INTO snippet_use (repo, name, {column}, installed_from_repo) VALUES ($1, $2, now(), $3) \
                 ON CONFLICT (repo, name) DO UPDATE SET {column} = now(), installed_from_repo = COALESCE(excluded.installed_from_repo, snippet_use.installed_from_repo)"
            );
            client.execute(&sql, &[&repo, &name, &from_repo]).await?;
            Ok(())
        })
    }

    fn snippet_uses(&self, repo: &str) -> Result<Vec<agentops_graph::SnippetUse>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let rows = client.query("SELECT name, last_saved_at::text, last_installed_at::text, last_checked_at::text, installed_from_repo FROM snippet_use WHERE repo = $1 ORDER BY name", &[&repo]).await?;
            Ok(rows.iter().map(|r| agentops_graph::SnippetUse { name: r.get(0), last_saved_at: r.get(1), last_installed_at: r.get(2), last_checked_at: r.get(3), installed_from_repo: r.get(4) }).collect())
        })
    }

    fn restore_snippet_use(&self, repo: &str, row: &agentops_graph::SnippetUse) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client
                .execute(
                    "INSERT INTO snippet_use (repo, name, last_saved_at, last_installed_at, last_checked_at, installed_from_repo) \
                     VALUES ($1, $2, $3::text::timestamptz, $4::text::timestamptz, $5::text::timestamptz, $6) \
                     ON CONFLICT (repo, name) DO UPDATE SET last_saved_at = excluded.last_saved_at, last_installed_at = excluded.last_installed_at, last_checked_at = excluded.last_checked_at, installed_from_repo = excluded.installed_from_repo",
                    &[&repo, &row.name, &row.last_saved_at, &row.last_installed_at, &row.last_checked_at, &row.installed_from_repo],
                )
                .await?;
            Ok(())
        })
    }

    fn not_worth(&self, repo: &str) -> Result<Vec<(String, String)>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let rows = client.query("SELECT candidate_id, sources_digest FROM consolidation_not_worth WHERE repo = $1 ORDER BY candidate_id", &[&repo]).await?;
            Ok(rows.iter().map(|r| (r.get(0), r.get(1))).collect())
        })
    }

    fn recall_shown_rows(&self, repo: &str, session_id: Option<&str>, since: Option<&str>) -> Result<Vec<agentops_graph::RecallShown>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let rows = client
                .query(
                    "SELECT session_id, context, node_id, source, shown_at FROM recall_shown WHERE repo = $1 AND ($2::text IS NULL OR session_id = $2) AND ($3::text IS NULL OR shown_at >= $3) ORDER BY shown_at, ctid",
                    &[&repo, &session_id, &since],
                )
                .await?;
            Ok(rows.iter().map(|r| agentops_graph::RecallShown { session_id: r.get(0), context: r.get(1), node_id: r.get(2), source: r.get(3), shown_at: r.get(4) }).collect())
        })
    }

    fn session_events(&self, repo: &str, session_id: &str) -> Result<Vec<SessionEvent>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = format!("SELECT {SESSION_EVENTS_COLUMNS} FROM session_events WHERE repo = $1 AND session_id = $2 ORDER BY id ASC");
            let rows = client.query(&sql, &[&repo, &session_id]).await?;
            Ok(rows.iter().map(row_to_session_event).collect())
        })
    }

    fn search_session_events(&self, repo: &str, query: &str, limit: usize) -> Result<Vec<SessionEvent>> {
        if query.trim().is_empty() {
            return Ok(vec![]);
        }
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = format!(
                "SELECT {SESSION_EVENTS_COLUMNS} FROM session_events \
                 WHERE repo = $1 AND to_tsvector('english', description) @@ plainto_tsquery('english', $2) AND NOT starts_with(session_id, $3) \
                 ORDER BY ts_rank(to_tsvector('english', description), plainto_tsquery('english', $2)) DESC, id DESC LIMIT $4"
            );
            let rows = client.query(&sql, &[&repo, &query, &agentops_graph::EVAL_SESSION_PREFIX, &(limit as i64)]).await?;
            Ok(rows.iter().map(row_to_session_event).collect())
        })
    }

    fn session_events_for_repo(&self, repo: &str, event_kind: Option<&str>) -> Result<Vec<SessionEvent>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let rows = match event_kind {
                Some(kind) => {
                    let sql = format!("SELECT {SESSION_EVENTS_COLUMNS} FROM session_events WHERE repo = $1 AND event_kind = $2 ORDER BY id ASC");
                    client.query(&sql, &[&repo, &kind]).await?
                }
                None => {
                    let sql = format!("SELECT {SESSION_EVENTS_COLUMNS} FROM session_events WHERE repo = $1 ORDER BY id ASC");
                    client.query(&sql, &[&repo]).await?
                }
            };
            Ok(rows.iter().map(row_to_session_event).collect())
        })
    }

    fn upsert_session_usage(&self, usage: NewSessionUsage) -> Result<i64> {
        // `$n::text::timestamptz`, not `$n::timestamptz`: the bare cast makes
        // Postgres describe the *placeholder* as timestamptz, which a Rust
        // `String` can't be serialized into ("error serializing parameter
        // 8") -- the same bug class `save_doc_page` fixes via
        // `prepare_typed`. The hosted `POST /usage/sync` failed on every
        // call until this was first exercised against a real database.
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = "INSERT INTO session_usage (repo, session_id, model, input_tokens, output_tokens, cache_read_tokens, cache_write_tokens, cost_estimate_usd, session_started_at, session_ended_at, peak_context_tokens) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9::text::timestamptz, $10::text::timestamptz, $11) \
                 ON CONFLICT (repo, session_id, model) DO UPDATE SET \
                    input_tokens = excluded.input_tokens, \
                    output_tokens = excluded.output_tokens, \
                    cache_read_tokens = excluded.cache_read_tokens, \
                    cache_write_tokens = excluded.cache_write_tokens, \
                    cost_estimate_usd = excluded.cost_estimate_usd, \
                    session_started_at = excluded.session_started_at, \
                    session_ended_at = excluded.session_ended_at, \
                    peak_context_tokens = excluded.peak_context_tokens, \
                    recorded_at = now() \
                 RETURNING id";
            let row = client
                .query_one(
                    sql,
                    &[
                        &usage.repo,
                        &usage.session_id,
                        &usage.model,
                        &usage.input_tokens,
                        &usage.output_tokens,
                        &usage.cache_read_tokens,
                        &usage.cache_write_tokens,
                        &usage.cost_estimate_usd,
                        &usage.session_started_at,
                        &usage.session_ended_at,
                        &usage.peak_context_tokens,
                    ],
                )
                .await?;
            Ok(row.get(0))
        })
    }

    fn session_usage_for_repo(&self, repo: &str) -> Result<Vec<SessionUsage>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = format!("SELECT {SESSION_USAGE_COLUMNS} FROM session_usage WHERE repo = $1 ORDER BY session_started_at DESC");
            let rows = client.query(&sql, &[&repo]).await?;
            Ok(rows.iter().map(row_to_session_usage).collect())
        })
    }

    fn upsert_session_report(&self, r: NewSessionReport) -> Result<Option<i64>> {
        // `query_opt`, not `query_one`: when the DO UPDATE's WHERE is false
        // (an agent report against a transcript one), RETURNING yields no
        // row (Postgres INSERT docs) -- that's "ignored", not an error.
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = "INSERT INTO session_report (repo, session_id, source, agent, calls, tasks, baseline_tokens, peak_context, total_context_tokens, output_tokens, compactions, categories_json, resets_json) \
                 VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13) \
                 ON CONFLICT (repo, session_id) DO UPDATE SET \
                    source = excluded.source, agent = excluded.agent, calls = excluded.calls, tasks = excluded.tasks, \
                    baseline_tokens = excluded.baseline_tokens, peak_context = excluded.peak_context, \
                    total_context_tokens = excluded.total_context_tokens, output_tokens = excluded.output_tokens, \
                    compactions = excluded.compactions, categories_json = excluded.categories_json, \
                    resets_json = excluded.resets_json, recorded_at = now() \
                 WHERE session_report.source = 'agent' OR excluded.source = 'transcript' \
                 RETURNING id";
            let (categories, resets) = (serde_json::to_string(&r.categories)?, serde_json::to_string(&r.resets)?);
            let row = client
                .query_opt(
                    sql,
                    &[&r.repo, &r.session_id, &r.source, &r.agent, &r.calls, &r.tasks, &r.baseline_tokens, &r.peak_context, &r.total_context_tokens, &r.output_tokens, &r.compactions, &categories, &resets],
                )
                .await?;
            Ok(row.map(|row| row.get(0)))
        })
    }

    fn session_reports_for_repo(&self, repo: &str) -> Result<Vec<SessionReport>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let rows = client
                .query(
                    "SELECT repo, session_id, source, agent, calls, tasks, baseline_tokens, peak_context, total_context_tokens, output_tokens, compactions, categories_json, resets_json, recorded_at::text \
                     FROM session_report WHERE repo = $1 ORDER BY recorded_at DESC, id DESC",
                    &[&repo],
                )
                .await?;
            rows.iter()
                .map(|row| {
                    let report = NewSessionReport {
                        repo: row.get(0),
                        session_id: row.get(1),
                        source: row.get(2),
                        agent: row.get(3),
                        calls: row.get(4),
                        tasks: row.get(5),
                        baseline_tokens: row.get(6),
                        peak_context: row.get(7),
                        total_context_tokens: row.get(8),
                        output_tokens: row.get(9),
                        compactions: row.get(10),
                        categories: serde_json::from_str(row.get(11))?,
                        resets: serde_json::from_str(row.get(12))?,
                    };
                    Ok(SessionReport { report, recorded_at: row.get(13) })
                })
                .collect()
        })
    }

    fn record_llm_usage(&self, usage: NewLlmUsage) -> Result<i64> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let row = client
                .query_one(
                    "INSERT INTO llm_usage (repo, operation, provider, model, input_tokens, output_tokens, cost_estimate_usd, latency_ms, success, error_kind) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10) RETURNING id",
                    &[
                        &usage.repo,
                        &usage.operation,
                        &usage.provider,
                        &usage.model,
                        &usage.input_tokens,
                        &usage.output_tokens,
                        &usage.cost_estimate_usd,
                        &usage.latency_ms,
                        &usage.success,
                        &usage.error_kind,
                    ],
                )
                .await?;
            Ok(row.get(0))
        })
    }

    fn llm_usage_for_repo(&self, repo: &str) -> Result<Vec<LlmUsage>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = format!("SELECT {LLM_USAGE_COLUMNS} FROM llm_usage WHERE repo = $1 ORDER BY id ASC");
            let rows = client.query(&sql, &[&repo]).await?;
            Ok(rows.iter().map(row_to_llm_usage).collect())
        })
    }

    fn create_task(&self, task: NewTask) -> Result<i64> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let status = task.status.as_db_str();
            let row = client
                .query_one(
                    "INSERT INTO tasks (repo, title, description, status, priority, assignee, external_source, external_id, session_id) \
                     VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING id",
                    &[&task.repo, &task.title, &task.description, &status, &task.priority, &task.assignee, &task.external_source, &task.external_id, &task.session_id],
                )
                .await?;
            Ok(row.get(0))
        })
    }

    fn get_task(&self, id: i64) -> Result<Option<Task>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = format!("SELECT {TASKS_COLUMNS} FROM tasks WHERE id = $1");
            let row = client.query_opt(&sql, &[&id]).await?;
            Ok(row.as_ref().map(row_to_task))
        })
    }

    fn list_tasks(&self, repo: &str) -> Result<Vec<Task>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = format!("SELECT {TASKS_COLUMNS} FROM tasks WHERE repo = $1 ORDER BY id ASC");
            let rows = client.query(&sql, &[&repo]).await?;
            Ok(rows.iter().map(row_to_task).collect())
        })
    }

    fn update_task_status(&self, id: i64, status: TaskStatus) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let status = status.as_db_str();
            client.execute("UPDATE tasks SET status = $1, updated_at = now() WHERE id = $2", &[&status, &id]).await?;
            Ok(())
        })
    }

    // Same reasoning as SqliteGraphStore's impl: a manual find-then-branch,
    // not a generic ON CONFLICT DO UPDATE, so created_at survives a resync.
    fn upsert_external_task(&self, task: NewTask) -> Result<i64> {
        anyhow::ensure!(task.external_source.is_some() && task.external_id.is_some(), "upsert_external_task requires both external_source and external_id");
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let existing = client.query_opt("SELECT id FROM tasks WHERE external_source = $1 AND external_id = $2", &[&task.external_source, &task.external_id]).await?;

            match existing {
                Some(row) => {
                    let id: i64 = row.get(0);
                    let status = task.status.as_db_str();
                    client
                        .execute(
                            "UPDATE tasks SET repo = $1, title = $2, description = $3, status = $4, priority = $5, assignee = $6, session_id = $7, updated_at = now() WHERE id = $8",
                            &[&task.repo, &task.title, &task.description, &status, &task.priority, &task.assignee, &task.session_id, &id],
                        )
                        .await?;
                    Ok(id)
                }
                None => {
                    let status = task.status.as_db_str();
                    let row = client
                        .query_one(
                            "INSERT INTO tasks (repo, title, description, status, priority, assignee, external_source, external_id, session_id) \
                             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9) RETURNING id",
                            &[&task.repo, &task.title, &task.description, &status, &task.priority, &task.assignee, &task.external_source, &task.external_id, &task.session_id],
                        )
                        .await?;
                    Ok(row.get(0))
                }
            }
        })
    }

    fn link_task(&self, task_id: i64, node_id: i64, relation: &str) -> Result<()> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("INSERT INTO task_links (task_id, node_id, relation) VALUES ($1, $2, $3) ON CONFLICT (task_id, node_id, relation) DO NOTHING", &[&task_id, &node_id, &relation]).await?;
            Ok(())
        })
    }

    fn task_links(&self, task_id: i64) -> Result<Vec<TaskLink>> {
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let rows = client.query("SELECT task_id, node_id, relation FROM task_links WHERE task_id = $1", &[&task_id]).await?;
            Ok(rows.iter().map(row_to_task_link).collect())
        })
    }

    // -- Batch overrides (Postgres pool/batching plan, Phase 2) --
    //
    // Real multi-row SQL, replacing the trait's loop-based defaults --
    // `scan.rs::persist`'s intended caller pays one round trip per phase
    // instead of one per row. Same `self.rt.block_on` + `self.pool.get()`
    // pattern every other method here already uses, no new concurrency
    // primitive.

    fn find_nodes_batch(&self, repo: &str, keys: &[(NodeKind, Option<&str>, Option<&str>, Option<&str>)]) -> Result<HashMap<NaturalKey, Node>> {
        if keys.is_empty() {
            return Ok(HashMap::new());
        }
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let kinds: Vec<&str> = keys.iter().map(|k| k.0.as_db_str()).collect();
            let paths: Vec<Option<&str>> = keys.iter().map(|k| k.1).collect();
            let names: Vec<Option<&str>> = keys.iter().map(|k| k.2).collect();
            let containers: Vec<Option<&str>> = keys.iter().map(|k| k.3).collect();
            // Same `IS NOT DISTINCT FROM` semantics as `find_node` itself
            // (see that method's own comment) -- a plain `=` join would
            // wrongly fail to match two keys that both have a NULL
            // path/name/container against each other.
            let rows = client
                .query(
                    "SELECT n.* FROM UNNEST($2::text[], $3::text[], $4::text[], $5::text[]) AS k(kind, path, name, container)
                     JOIN nodes n ON n.repo = $1 AND n.kind = k.kind
                         AND n.path IS NOT DISTINCT FROM k.path
                         AND n.name IS NOT DISTINCT FROM k.name
                         AND n.container IS NOT DISTINCT FROM k.container",
                    &[&repo, &kinds, &paths, &names, &containers],
                )
                .await?;
            let mut out = HashMap::new();
            for row in &rows {
                let node = row_to_node(row);
                out.insert((node.kind, node.path.clone(), node.name.clone(), node.container.clone()), node);
            }
            Ok(out)
        })
    }

    fn upsert_nodes_batch(&self, nodes: &[NewNode]) -> Result<Vec<i64>> {
        if nodes.is_empty() {
            return Ok(vec![]);
        }
        self.rt.block_on(async {
            let client = self.pool.get().await?;

            // Deduped, last-wins per natural key -- confirmed live against
            // real production data that the trait method's own documented
            // "no duplicate natural key within a batch" precondition does
            // NOT always hold in practice (the scanner can legitimately
            // emit two `Symbol` entries sharing the same `(path, name,
            // container)` for one file), and `ON CONFLICT DO UPDATE`
            // refuses to affect the same row twice within one statement
            // ("ON CONFLICT DO UPDATE command cannot affect row a second
            // time" -- a real Postgres error this exact scenario produced
            // in production, not a hypothetical). Last-wins matches the
            // trait default's own loop-based semantics: each subsequent
            // `upsert_node` call for the same key overwrites the previous
            // one's `start_line`/`end_line`/`content`. Only the *insert*
            // arrays are deduped -- the id-lookup query below still joins
            // against the full, non-deduped `nodes` slice, since every
            // duplicate-keyed input position resolves to the same
            // underlying row either way, so this doesn't break the
            // input-order-preserving contract of this method's return value.
            let mut dedup: HashMap<(&str, &str, Option<&str>, Option<&str>, Option<&str>), &NewNode> = HashMap::new();
            for n in nodes {
                dedup.insert((n.repo.as_str(), n.kind.as_db_str(), n.path.as_deref(), n.name.as_deref(), n.container.as_deref()), n);
            }
            let deduped: Vec<&NewNode> = dedup.into_values().collect();

            let repos: Vec<&str> = deduped.iter().map(|n| n.repo.as_str()).collect();
            let kinds: Vec<&str> = deduped.iter().map(|n| n.kind.as_db_str()).collect();
            let paths: Vec<Option<&str>> = deduped.iter().map(|n| n.path.as_deref()).collect();
            let names: Vec<Option<&str>> = deduped.iter().map(|n| n.name.as_deref()).collect();
            let containers: Vec<Option<&str>> = deduped.iter().map(|n| n.container.as_deref()).collect();
            let start_lines: Vec<Option<i64>> = deduped.iter().map(|n| n.start_line).collect();
            let end_lines: Vec<Option<i64>> = deduped.iter().map(|n| n.end_line).collect();
            let contents: Vec<Option<&str>> = deduped.iter().map(|n| n.content.as_deref()).collect();

            client
                .execute(
                    "INSERT INTO nodes (repo, kind, path, name, container, start_line, end_line, content)
                     SELECT * FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[], $5::text[], $6::bigint[], $7::bigint[], $8::text[])
                     ON CONFLICT (repo, kind, COALESCE(path, ''), COALESCE(name, ''), COALESCE(container, ''))
                     DO UPDATE SET start_line = EXCLUDED.start_line, end_line = EXCLUDED.end_line, content = EXCLUDED.content",
                    &[&repos, &kinds, &paths, &names, &containers, &start_lines, &end_lines, &contents],
                )
                .await?;

            // A second round trip to recover ids in input order -- against
            // the *full*, non-deduped input slice, so every original
            // position (including duplicate-keyed ones) gets an id back.
            // `RETURNING` on an `INSERT ... SELECT` can only return columns
            // of the target table, not the source query's own row number,
            // so ids can't be pulled straight off the statement above.
            // Still O(1) round trips for the whole batch, not O(n) -- and
            // guaranteed to find exactly one row per input node, since
            // `idx_nodes_natural_key` means the insert above just created
            // or updated exactly one row per distinct natural key.
            let repos: Vec<&str> = nodes.iter().map(|n| n.repo.as_str()).collect();
            let kinds: Vec<&str> = nodes.iter().map(|n| n.kind.as_db_str()).collect();
            let paths: Vec<Option<&str>> = nodes.iter().map(|n| n.path.as_deref()).collect();
            let names: Vec<Option<&str>> = nodes.iter().map(|n| n.name.as_deref()).collect();
            let containers: Vec<Option<&str>> = nodes.iter().map(|n| n.container.as_deref()).collect();
            let rows = client
                .query(
                    "SELECT k.ord, n.id FROM UNNEST($1::text[], $2::text[], $3::text[], $4::text[], $5::text[]) WITH ORDINALITY AS k(repo, kind, path, name, container, ord)
                     JOIN nodes n ON n.repo = k.repo AND n.kind = k.kind
                         AND n.path IS NOT DISTINCT FROM k.path
                         AND n.name IS NOT DISTINCT FROM k.name
                         AND n.container IS NOT DISTINCT FROM k.container",
                    &[&repos, &kinds, &paths, &names, &containers],
                )
                .await?;

            let mut id_by_ord: HashMap<i64, i64> = HashMap::new();
            for row in &rows {
                id_by_ord.insert(row.get::<_, i64>("ord"), row.get::<_, i64>("id"));
            }
            (1..=nodes.len() as i64)
                .map(|ord| id_by_ord.get(&ord).copied().ok_or_else(|| anyhow::anyhow!("upsert_nodes_batch: no row found for input #{ord} after insert -- unexpected")))
                .collect()
        })
    }

    fn add_edges_batch(&self, repo: &str, edges: &[(i64, i64, EdgeRelation)]) -> Result<()> {
        if edges.is_empty() {
            return Ok(());
        }
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let src_ids: Vec<i64> = edges.iter().map(|e| e.0).collect();
            let dst_ids: Vec<i64> = edges.iter().map(|e| e.1).collect();
            let relations: Vec<&str> = edges.iter().map(|e| e.2.as_db_str()).collect();
            client
                .execute(
                    "INSERT INTO edges (repo, src_id, dst_id, relation, weight, updated_at)
                     SELECT $1, src_id, dst_id, relation, 1.0, now()
                     FROM UNNEST($2::bigint[], $3::bigint[], $4::text[]) AS t(src_id, dst_id, relation)",
                    &[&repo, &src_ids, &dst_ids, &relations],
                )
                .await?;
            Ok(())
        })
    }

    fn set_embeddings_batch(&self, repo: &str, embeddings: &[(i64, Vec<f32>)]) -> Result<()> {
        if embeddings.is_empty() {
            return Ok(());
        }
        for (_, e) in embeddings {
            anyhow::ensure!(e.len() == EMBEDDING_DIM, "embedding has {} dims, expected {EMBEDDING_DIM}", e.len());
        }
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let ids: Vec<i64> = embeddings.iter().map(|(id, _)| *id).collect();
            let vectors: Vec<pgvector::Vector> = embeddings.iter().map(|(_, e)| pgvector::Vector::from(e.clone())).collect();
            let updated = client
                .execute(
                    "UPDATE nodes n SET embedding = t.embedding
                     FROM UNNEST($2::bigint[], $3::vector[]) AS t(id, embedding)
                     WHERE n.repo = $1 AND n.id = t.id",
                    &[&repo, &ids, &vectors],
                )
                .await?;
            anyhow::ensure!(updated as usize == embeddings.len(), "set_embeddings_batch: expected to update {} rows, updated {updated} -- some node ids weren't found in repo {repo:?}", embeddings.len());
            Ok(())
        })
    }

    fn snapshot_node_versions_batch(&self, repo: &str, versions: &[(i64, Option<&str>, Option<i64>, Option<i64>)]) -> Result<()> {
        let _ = repo;
        if versions.is_empty() {
            return Ok(());
        }
        self.rt.block_on(async {
            let mut client = self.pool.get().await?;
            let txn = client.transaction().await?;
            let node_ids: Vec<i64> = versions.iter().map(|v| v.0).collect();
            let contents: Vec<Option<&str>> = versions.iter().map(|v| v.1).collect();
            let start_lines: Vec<Option<i64>> = versions.iter().map(|v| v.2).collect();
            let end_lines: Vec<Option<i64>> = versions.iter().map(|v| v.3).collect();

            txn.execute("UPDATE node_versions SET valid_until = now() WHERE node_id = ANY($1) AND valid_until IS NULL", &[&node_ids]).await?;
            txn.execute(
                "INSERT INTO node_versions (node_id, content, start_line, end_line, valid_from, valid_until)
                 SELECT node_id, content, start_line, end_line, now(), NULL
                 FROM UNNEST($1::bigint[], $2::text[], $3::bigint[], $4::bigint[]) AS t(node_id, content, start_line, end_line)",
                &[&node_ids, &contents, &start_lines, &end_lines],
            )
            .await?;
            txn.commit().await?;
            Ok(())
        })
    }

    fn edges_from_batch(&self, repo: &str, src_ids: &[i64]) -> Result<HashMap<i64, Vec<Edge>>> {
        // Every requested src_id must appear in the result, mapped to an
        // empty Vec if it has no edges -- same "always present" contract
        // the trait default (looping `edges_from`) already has.
        let mut out: HashMap<i64, Vec<Edge>> = src_ids.iter().map(|&id| (id, Vec::new())).collect();
        if src_ids.is_empty() {
            return Ok(out);
        }
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = format!("SELECT {EDGES_COLUMNS} FROM edges WHERE repo = $1 AND src_id = ANY($2)");
            let rows = client.query(&sql, &[&repo, &src_ids]).await?;
            for row in &rows {
                let edge = row_to_edge(row);
                out.entry(edge.src_id).or_default().push(edge);
            }
            Ok(out)
        })
    }

    fn reinforce_edges_batch(&self, repo: &str, edge_ids: &[i64], bump_confirmed_at: bool) -> Result<()> {
        if edge_ids.is_empty() {
            return Ok(());
        }
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            let sql = if bump_confirmed_at {
                "UPDATE edges SET weight = LEAST(weight + 0.5, 5.0), updated_at = now() WHERE repo = $1 AND id = ANY($2)"
            } else {
                "UPDATE edges SET weight = LEAST(weight + 0.5, 5.0) WHERE repo = $1 AND id = ANY($2)"
            };
            client.execute(sql, &[&repo, &edge_ids]).await?;
            Ok(())
        })
    }

    fn delete_edges_batch(&self, repo: &str, edge_ids: &[i64]) -> Result<()> {
        if edge_ids.is_empty() {
            return Ok(());
        }
        self.rt.block_on(async {
            let client = self.pool.get().await?;
            client.execute("DELETE FROM edges WHERE repo = $1 AND id = ANY($2)", &[&repo, &edge_ids]).await?;
            Ok(())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentops_graph::{prune_stale_nodes, upsert_node};

    /// Live against a real local Postgres — matching this rebuild's
    /// established discipline of verifying adapters against the real thing,
    /// not mocks. Reads `AGENTOPS_TEST_DATABASE_URL` if set (CI can point
    /// this anywhere), otherwise a local `pgvector/pgvector` container.
    /// Skips (not fails) when nothing is reachable, so this crate's test
    /// suite doesn't hard-require Docker/Postgres on every machine.
    /// The test Postgres, or `None` to skip, but only when
    /// `AGENTOPS_TEST_DATABASE_URL` is unset (a laptop run against the
    /// default local port). With it set, as on the CI server, an
    /// unreachable database fails the test (gotcha 54237).
    fn test_store() -> Option<PostgresGraphStore> {
        let set = std::env::var("AGENTOPS_TEST_DATABASE_URL").ok();
        let url = set.clone().unwrap_or_else(|| "postgres://postgres:test@localhost:5433/agentops_test".to_string());
        match PostgresGraphStore::connect(&url) {
            Ok(store) => Some(store),
            Err(e) if set.is_some() => panic!("AGENTOPS_TEST_DATABASE_URL is set but Postgres is unreachable: {e:#}"),
            Err(e) => {
                eprintln!("skipping agentops-graph-pg live test: no Postgres reachable at {url} ({e})");
                None
            }
        }
    }

    macro_rules! require_store {
        () => {
            match test_store() {
                Some(s) => s,
                None => return,
            }
        };
    }

    fn node(repo: &str, kind: NodeKind, path: Option<&str>, name: Option<&str>) -> NewNode {
        NewNode { kind, repo: repo.to_string(), path: path.map(String::from), name: name.map(String::from), container: None, start_line: None, end_line: None, content: None }
    }

    #[test]
    fn upsert_inserts_then_updates_in_place_preserving_id() {
        let store = require_store!();
        let mut n = node("pg-repo-a", NodeKind::Symbol, Some("a.rs"), Some("foo"));
        n.content = Some("fn foo() {}".to_string());
        let id1 = upsert_node(&store, n.clone()).unwrap();

        n.content = Some("fn foo() { changed }".to_string());
        let id2 = upsert_node(&store, n).unwrap();

        assert_eq!(id1, id2, "re-upserting the same natural key must preserve the node's id");
        let got = store.get_node("pg-repo-a", id1).unwrap().unwrap();
        assert_eq!(got.content.as_deref(), Some("fn foo() { changed }"));

        store.delete_nodes("pg-repo-a", &[id1]).unwrap();
    }

    #[test]
    fn claim_shown_gives_parallel_callers_disjoint_shares() {
        let store = std::sync::Arc::new(require_store!());
        let repo = format!("pg-repo-claim-{}", std::process::id());
        let ids: Vec<i64> = (1..=20).collect();
        let handles: Vec<_> = (0..8)
            .map(|_| {
                let (store, repo, ids) = (store.clone(), repo.clone(), ids.clone());
                std::thread::spawn(move || store.claim_shown(&repo, "s", "main#0", &ids, "file_cue").unwrap())
            })
            .collect();
        let mut all: Vec<i64> = handles.into_iter().flat_map(|h| h.join().unwrap()).collect();
        all.sort();
        assert_eq!(all, ids, "every id claimed exactly once across 8 parallel calls");
        assert_eq!(store.claim_shown(&repo, "s", "main#1", &[5, 3], "file_cue").unwrap(), vec![5, 3], "a new epoch re-arms, in the caller's order");
        assert!(store.claim_shown(&repo, "s", "main#0", &[], "file_cue").unwrap().is_empty());
        assert_eq!(store.recall_shown_rows(&repo, Some("s"), None).unwrap().len(), 22, "20 in main#0, 2 in main#1");
        assert!(store.recall_shown_rows(&repo, None, Some("9999-01-01")).unwrap().is_empty());
        store.wipe_repo(&repo).unwrap();
        assert_eq!(store.claim_shown(&repo, "s", "main#0", &[1], "file_cue").unwrap(), vec![1], "wipe_repo clears the claims");
        store.wipe_repo(&repo).unwrap();
    }

    #[test]
    fn search_lexical_breaks_rank_ties_by_id_whatever_the_row_order() {
        let store = require_store!();
        let repo = format!("pg-repo-tie-{}", std::process::id());
        // 40 rows tied on ts_rank, every third rewritten after the rest so the
        // physical order isn't id order. Without the id tiebreak, the LIMIT
        // kept 9 of the highest ids (measured, milestone 4).
        let ids: Vec<i64> = (0..40)
            .map(|i| {
                let mut n = node(&repo, NodeKind::Gotcha, Some(&format!("t{i}.md")), Some("tie"));
                n.content = Some(if i % 3 == 0 { "placeholder" } else { "every tied word" }.to_string());
                upsert_node(&store, n).unwrap()
            })
            .collect();
        for &id in ids.iter().step_by(3) {
            store.update_node(&repo, id, None, None, Some("every tied word".to_string())).unwrap();
        }
        let hits: Vec<i64> = store.search_lexical(&repo, "tied", 10, Some(NodeKind::Gotcha)).unwrap().into_iter().map(|(n, _)| n.id).collect();
        assert_eq!(hits, ids[..10].to_vec());
        store.delete_nodes(&repo, &ids).unwrap();
    }

    #[test]
    fn search_lexical_ties_keeps_the_block_tied_at_the_cutoff_up_to_its_cap() {
        let store = require_store!();
        let repo = format!("pg-repo-ties-{}", std::process::id());
        let add = |i: usize, body: &str| {
            let mut n = node(&repo, NodeKind::Gotcha, Some(&format!("t{i}.md")), Some("tie"));
            n.content = Some(body.to_string());
            upsert_node(&store, n).unwrap()
        };
        let better: Vec<i64> = (0..2).map(|i| add(i, "tied tied word")).collect();
        let tied: Vec<i64> = (2..7).map(|i| add(i, "tied plain word")).collect();
        let hits: Vec<i64> = store.search_lexical_ties(&repo, "tied", 3, Some(NodeKind::Gotcha)).unwrap().into_iter().map(|(n, _)| n.id).collect();
        let many: Vec<i64> = (7..20).map(|i| add(i, "tied plain word")).collect();
        let capped: Vec<i64> = store.search_lexical_ties(&repo, "tied", 3, None).unwrap().into_iter().map(|(n, _)| n.id).collect();
        let all: Vec<i64> = [better.clone(), tied.clone(), many].concat();
        store.delete_nodes(&repo, &all).unwrap();
        assert_eq!(hits, [better, tied].concat(), "the 3rd hit ties with four more: all five come");
        assert_eq!(capped, all[..3 * agentops_graph::LEXICAL_TIES_MAX_FACTOR].to_vec(), "capped, rank then id");
    }

    /// The Postgres side of H8e's snippet use rows.
    #[test]
    fn snippet_use_stamps_each_kind_and_keeps_the_rest_on_postgres() {
        let store = require_store!();
        let repo = format!("personal--h8e-{}", std::process::id());
        store.record_snippet_use(&repo, "sql-claim", agentops_graph::SnippetUseKind::Installed { from_repo: "job-hunter" }).unwrap();
        store.record_snippet_use(&repo, "sql-claim", agentops_graph::SnippetUseKind::Checked).unwrap();
        store.record_snippet_use(&repo, "sql-claim", agentops_graph::SnippetUseKind::Saved).unwrap();
        let u = store.snippet_uses(&repo).unwrap().remove(0);
        assert!(u.last_saved_at.is_some() && u.last_installed_at.is_some() && u.last_checked_at.is_some(), "{u:?}");
        assert_eq!(u.installed_from_repo.as_deref(), Some("job-hunter"));
        let old = agentops_graph::SnippetUse { name: "old".into(), last_checked_at: Some("2020-01-01 00:00:00".into()), ..Default::default() };
        store.restore_snippet_use(&repo, &old).unwrap();
        let back = store.snippet_uses(&repo).unwrap().into_iter().find(|u| u.name == "old").unwrap();
        assert!(back.last_checked_at.as_deref().unwrap().starts_with("2020-01-01 00:00:00"), "{back:?}");
        assert!(agentops_graph::age_days(back.last_checked_at.as_deref().unwrap()) > 1000.0, "Postgres's text form parses");
        store.wipe_repo(&repo).unwrap();
        assert!(store.snippet_uses(&repo).unwrap().is_empty(), "wipe_repo clears it");
    }

    /// The Postgres side of H8d's session search: the same AND, repo, eval
    /// and newest-first-on-ties rules as SQLite.
    #[test]
    fn search_session_events_needs_every_word_and_stays_in_its_repo() {
        let store = require_store!();
        let repo = format!("pg-repo-h8d-{}", std::process::id());
        let other = format!("{repo}-other");
        let both = store.record_session_event(&repo, "s1", "user_prompt", "fix the flaky claim test", None, "user_intent").unwrap();
        store.record_session_event(&repo, "s1", "user_prompt", "the claim code is fine", None, "user_intent").unwrap();
        let later = store.record_session_event(&repo, "s2", "Bash", "claim test failed: exit 1", None, "error").unwrap();
        store.record_session_event(&other, "s3", "user_prompt", "claim test in another repo", None, "user_intent").unwrap();
        store.record_session_event(&repo, "recall-eval-1-e01-0", "user_prompt", "claim test from an eval run", None, "user_intent").unwrap();

        let hits: Vec<i64> = store.search_session_events(&repo, "claim test", 10).unwrap().iter().map(|e| e.id).collect();
        assert_eq!(hits.len(), 2, "only events holding both words, in this repo, outside eval sessions: {hits:?}");
        assert!(hits.contains(&both) && hits.contains(&later), "{hits:?}");
        assert_eq!(store.search_session_events(&repo, "claim test", 1).unwrap().len(), 1, "limit applies");
        assert!(store.search_session_events(&repo, "   ", 10).unwrap().is_empty());

        let old = store.record_session_event(&repo, "s4", "user_prompt", "rotate the deploy key", None, "user_intent").unwrap();
        let new = store.record_session_event(&repo, "s5", "user_prompt", "rotate the deploy key", None, "user_intent").unwrap();
        let ids: Vec<i64> = store.search_session_events(&repo, "deploy key", 10).unwrap().iter().map(|e| e.id).collect();
        assert_eq!(ids, [new, old], "ties on ts_rank break newest first");
        store.wipe_repo(&repo).unwrap();
        store.wipe_repo(&other).unwrap();
    }

    #[test]
    fn session_events_keep_their_agent_id_and_nodes_in_file_match_the_path_exactly() {
        let store = require_store!();
        let repo = format!("pg-repo-m3b-{}", std::process::id());
        store.record_session_event(&repo, "s", "Read", "src/a.rs", None, "file_read").unwrap();
        store.record_session_event_in(&repo, "s", "Read", "src/b.rs", None, "file_read", Some("agent-x")).unwrap();
        let events = store.session_events(&repo, "s").unwrap();
        assert_eq!(events.iter().map(|e| e.agent_id.as_deref()).collect::<Vec<_>>(), [None, Some("agent-x")]);

        let f = upsert_node(&store, node(&repo, NodeKind::Symbol, Some("src/a.rs"), Some("f"))).unwrap();
        let other = upsert_node(&store, node(&repo, NodeKind::Symbol, Some("src/a.rs.bak"), Some("g"))).unwrap();
        assert_eq!(store.nodes_in_file(&repo, "src/a.rs").unwrap().iter().map(|n| n.id).collect::<Vec<_>>(), [f]);

        let mut g = node(&repo, NodeKind::Gotcha, Some("vault:g"), Some("g"));
        g.content = Some("Edit agentops-cli/src/Usage.rs with care".into());
        let g = upsert_node(&store, g).unwrap();
        assert_eq!(store.nodes_mentioning(&repo, "agentops-cli/src/usage.rs", &[NodeKind::Gotcha], 10).unwrap().iter().map(|n| n.id).collect::<Vec<_>>(), [g]);
        let files: Vec<i64> = ["a/lib.rs", "b/lib.rs", "a/mylib.rs"].iter().map(|p| upsert_node(&store, node(&repo, NodeKind::File, Some(p), None)).unwrap()).collect();
        assert_eq!(store.count_files_named(&repo, "lib.rs").unwrap(), 2);
        store.delete_nodes(&repo, &[&[f, other, g][..], &files].concat()).unwrap();
        store.wipe_repo(&repo).unwrap();
    }

    #[test]
    fn a_clone_shares_the_same_pool_not_a_fresh_one() {
        // Regression test for the actual production incident this Clone
        // impl fixes: confirms a cloned store sees writes made through the
        // original (same pool/connections), not an independent one -- the
        // property that lets `AppState` share one `PostgresGraphStore`
        // across concurrent requests instead of `connect()`-ing fresh per
        // request.
        let store = require_store!();
        let cloned = store.clone();

        let id = upsert_node(&store, node("pg-repo-clone", NodeKind::File, Some("a.rs"), None)).unwrap();
        let seen_via_clone = cloned.get_node("pg-repo-clone", id).unwrap();
        assert!(seen_via_clone.is_some(), "a clone must see writes made through the original store");

        store.delete_nodes("pg-repo-clone", &[id]).unwrap();
    }

    #[test]
    fn find_node_null_safe_comparison_does_not_cross_match_different_names() {
        let store = require_store!();
        let a = upsert_node(&store, node("pg-repo-b", NodeKind::File, Some("a.rs"), None)).unwrap();
        let b = upsert_node(&store, node("pg-repo-b", NodeKind::File, Some("b.rs"), None)).unwrap();
        assert_ne!(a, b);

        let found = store.find_node("pg-repo-b", NodeKind::File, Some("a.rs"), None, None).unwrap();
        assert_eq!(found.unwrap().path.as_deref(), Some("a.rs"));

        store.delete_nodes("pg-repo-b", &[a, b]).unwrap();
    }

    fn llm_row(repo: &str, cost: Option<f64>, success: bool) -> agentops_graph::NewLlmUsage {
        agentops_graph::NewLlmUsage {
            repo: repo.into(),
            operation: "explain_symbol".into(),
            provider: "anthropic".into(),
            model: "claude-sonnet-5".into(),
            input_tokens: 120,
            output_tokens: 30,
            cost_estimate_usd: cost,
            latency_ms: 250,
            success,
            error_kind: (!success).then(|| "rate_limited".to_string()),
        }
    }

    fn unique_repo(prefix: &str) -> String {
        format!("{prefix}-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos())
    }

    #[test]
    fn llm_usage_round_trips_one_row_per_call_including_null_cost_and_failures() {
        let store = require_store!();
        let repo = unique_repo("pg-llm-usage");
        store.record_llm_usage(llm_row(&repo, Some(0.01), true)).unwrap();
        store.record_llm_usage(llm_row(&repo, Some(0.01), true)).unwrap();
        store.record_llm_usage(llm_row(&repo, None, false)).unwrap();

        let rows = store.llm_usage_for_repo(&repo).unwrap();
        assert_eq!(rows.len(), 3, "identical calls must each get their own row -- no unique key collapses them");
        assert_eq!(rows[2].cost_estimate_usd, None);
        assert!(!rows[2].success);
        assert_eq!(rows[2].error_kind.as_deref(), Some("rate_limited"));
        assert!(!rows[0].recorded_at.is_empty(), "TIMESTAMPTZ must come back as text via LLM_USAGE_COLUMNS' ::text cast");
        store.wipe_repo(&repo).unwrap();
    }

    #[test]
    fn a_repo_lifecycle_round_trips_on_postgres() {
        use agentops_graph::{RepoLifecycle, RepoLifecycleRow};
        let store = require_store!();
        let repo = unique_repo("pg-lifecycle");
        assert_eq!(store.repo_lifecycle(&repo).unwrap(), None);
        store.dismiss_inactive(&repo).unwrap();
        store.set_repo_lifecycle(&repo, RepoLifecycle::Sunset, Some("winding down")).unwrap();
        let row = store.repo_lifecycle(&repo).unwrap().unwrap();
        assert_eq!((row.state, row.reason.as_deref()), (RepoLifecycle::Sunset, Some("winding down")));
        assert!(row.dismissed_at.is_some() && agentops_graph::age_days(&row.changed_at) < 1.0, "{row:?}");
        let old = RepoLifecycleRow { state: RepoLifecycle::Archived, changed_at: "2020-01-02 03:04:05+00".into(), reason: None, dismissed_at: None };
        store.restore_repo_lifecycle(&repo, &old).unwrap();
        let back = store.repo_lifecycle(&repo).unwrap().unwrap();
        assert_eq!((back.state, &back.changed_at[..19], back.dismissed_at), (RepoLifecycle::Archived, "2020-01-02 03:04:05", None));
        store.wipe_repo(&repo).unwrap();
        assert_eq!(store.repo_lifecycle(&repo).unwrap(), None);
    }

    #[test]
    fn created_at_is_set_on_insert_and_kept_on_upsert_on_postgres() {
        let store = require_store!();
        let repo = unique_repo("pg-created");
        let id = upsert_node(&store, node(&repo, NodeKind::Gotcha, Some("g.md"), Some("g"))).unwrap();
        assert!(store.created_at(&repo, &[id]).unwrap().contains_key(&id), "the column default sets it");
        store.set_created_at(&repo, id, Some("2020-01-01 00:00:00+00")).unwrap();
        upsert_node(&store, NewNode { content: Some("changed".into()), ..node(&repo, NodeKind::Gotcha, Some("g.md"), Some("g")) }).unwrap();
        assert_eq!(store.created_at(&repo, &[id]).unwrap()[&id], "2020-01-01 00:00:00", "an upsert keeps it, read back in UTC");
        store.set_created_at(&repo, id, None).unwrap();
        assert!(store.created_at(&repo, &[id]).unwrap().is_empty());
        store.wipe_repo(&repo).unwrap();
    }

    #[test]
    fn review_state_upserts_keep_a_known_category_and_read_timestamps_as_text() {
        let store = require_store!();
        let repo = unique_repo("pg-review");
        store.set_review_state(&repo, &agentops_graph::ReviewState { fingerprint: "fp".into(), category: "gotcha".into(), state: "accepted".into(), ..Default::default() }).unwrap();
        store.set_review_state(&repo, &agentops_graph::ReviewState { fingerprint: "fp".into(), state: "dismissed".into(), reason: Some("fine here".into()), ..Default::default() }).unwrap();
        let rows = store.review_states(&repo).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!((rows[0].category.as_str(), rows[0].state.as_str(), rows[0].reason.as_deref()), ("gotcha", "dismissed", Some("fine here")));
        assert!(rows[0].updated_at.is_some());
        assert!(store.set_review_state(&repo, &agentops_graph::ReviewState { fingerprint: "x".into(), state: "open".into(), ..Default::default() }).is_err(), "only accepted, dismissed or resolved");
        store.wipe_repo(&repo).unwrap();
    }

    #[test]
    fn wipe_repo_removes_only_its_own_llm_and_session_usage() {
        let store = require_store!();
        let (a, b) = (unique_repo("pg-wipe-a"), unique_repo("pg-wipe-b"));
        for repo in [&a, &b] {
            store.record_llm_usage(llm_row(repo, Some(0.01), true)).unwrap();
            store
                .upsert_session_usage(NewSessionUsage {
                    repo: repo.to_string(),
                    session_id: "sess".into(),
                    model: "claude-sonnet-5".into(),
                    input_tokens: 1,
                    output_tokens: 1,
                    cache_read_tokens: 0,
                    cache_write_tokens: 0,
                    cost_estimate_usd: 0.0,
                    peak_context_tokens: 0,
                    session_started_at: "2026-10-09T00:00:00Z".into(),
                    session_ended_at: "2026-10-09T01:00:00Z".into(),
                })
                .unwrap();
        }

        for repo in [&a, &b] {
            store.upsert_session_report(NewSessionReport { repo: repo.to_string(), session_id: "sess".into(), source: "transcript".into(), agent: "claude-code".into(), ..Default::default() }).unwrap();
            store.record_not_worth(repo, "m1-2", "digest").unwrap();
            store.set_repo_lifecycle(repo, agentops_graph::RepoLifecycle::Archived, Some("done")).unwrap();
            store.set_review_state(repo, &agentops_graph::ReviewState { fingerprint: "fp".into(), state: "dismissed".into(), ..Default::default() }).unwrap();
        }

        store.wipe_repo(&a).unwrap();
        assert!(store.not_worth(&a).unwrap().is_empty());
        assert_eq!(store.not_worth(&b).unwrap().len(), 1, "another repo's not-worth verdicts survive (gotcha 54241)");
        assert_eq!(store.repo_lifecycle(&a).unwrap(), None);
        assert_eq!(store.repo_lifecycle(&b).unwrap().map(|r| r.state), Some(agentops_graph::RepoLifecycle::Archived));
        assert!(store.session_reports_for_repo(&a).unwrap().is_empty());
        assert_eq!(store.session_reports_for_repo(&b).unwrap().len(), 1);
        assert!(store.llm_usage_for_repo(&a).unwrap().is_empty());
        assert!(store.session_usage_for_repo(&a).unwrap().is_empty(), "wipe_repo previously left session_usage behind");
        assert!(store.review_states(&a).unwrap().is_empty());
        assert_eq!(store.review_states(&b).unwrap().len(), 1);
        assert_eq!(store.llm_usage_for_repo(&b).unwrap().len(), 1);
        assert_eq!(store.session_usage_for_repo(&b).unwrap().len(), 1);
        store.wipe_repo(&b).unwrap();
    }

    #[test]
    fn session_report_ignored_agent_write_is_ok_none_and_json_round_trips() {
        let store = require_store!();
        let repo = unique_repo("pg-report");
        let mk = |source: &str, total: i64| NewSessionReport {
            repo: repo.clone(),
            session_id: "s1".into(),
            source: source.into(),
            agent: "x".into(),
            total_context_tokens: total,
            categories: [("reminders".to_string(), total)].into(),
            resets: vec![agentops_graph::ResetSim { threshold: 150_000, resets: 1, simulated_tokens: 7, savings: 0.5 }],
            ..Default::default()
        };
        assert!(store.upsert_session_report(mk("agent", 1)).unwrap().is_some());
        assert!(store.upsert_session_report(mk("transcript", 100)).unwrap().is_some());
        // The case query_one would have turned into an error.
        assert_eq!(store.upsert_session_report(mk("agent", 999)).unwrap(), None);
        let rows = store.session_reports_for_repo(&repo).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].report, mk("transcript", 100));
        assert!(!rows[0].recorded_at.is_empty());
        store.wipe_repo(&repo).unwrap();
    }

    #[test]
    fn nodes_never_leak_across_repos() {
        let store = require_store!();
        let a = upsert_node(&store, node("pg-repo-c1", NodeKind::Symbol, Some("a.rs"), Some("foo"))).unwrap();
        let b = upsert_node(&store, node("pg-repo-c2", NodeKind::Symbol, Some("a.rs"), Some("foo"))).unwrap();

        assert!(store.get_node("pg-repo-c1", b).unwrap().is_none() || a != b);
        assert_eq!(store.nodes_by_kind("pg-repo-c1", NodeKind::Symbol).unwrap().iter().filter(|n| n.id == a).count(), 1);
        assert_eq!(store.nodes_by_kind("pg-repo-c1", NodeKind::Symbol).unwrap().iter().filter(|n| n.id == b).count(), 0);

        store.delete_nodes("pg-repo-c1", &[a]).unwrap();
        store.delete_nodes("pg-repo-c2", &[b]).unwrap();
    }

    #[test]
    fn references_edges_are_accepted_by_the_widened_relation_check_constraint() {
        // Regression test for the schema.sql migration this test file's
        // `connect()` re-applies on every run: `edges.relation`'s CHECK
        // constraint originally only admitted 'depends_on'/'documents'/
        // 'affects' -- without the widened constraint, this insert fails
        // with a real Postgres constraint-violation error, not a silent
        // no-op, so this is a meaningful live check that the migration
        // actually took effect against a real instance.
        let store = require_store!();
        let a = upsert_node(&store, node("pg-repo-refs", NodeKind::Symbol, Some("a.rs"), Some("foo"))).unwrap();
        let b = upsert_node(&store, node("pg-repo-refs", NodeKind::Symbol, Some("a.rs"), Some("bar"))).unwrap();
        store.add_edge("pg-repo-refs", a, b, EdgeRelation::References).unwrap();

        let edges = store.edges_from("pg-repo-refs", a).unwrap();
        assert_eq!(edges.len(), 1);
        assert_eq!(edges[0].relation, EdgeRelation::References, "must round-trip as References, not silently fall back to DependsOn");

        store.delete_nodes("pg-repo-refs", &[a, b]).unwrap();
    }

    #[test]
    fn edges_are_repo_scoped() {
        let store = require_store!();
        let a = upsert_node(&store, node("pg-repo-d", NodeKind::Symbol, Some("a.rs"), Some("foo"))).unwrap();
        let b = upsert_node(&store, node("pg-repo-d", NodeKind::Symbol, Some("a.rs"), Some("bar"))).unwrap();
        store.add_edge("pg-repo-d", a, b, EdgeRelation::DependsOn).unwrap();

        assert_eq!(store.edges_from("pg-repo-d", a).unwrap().len(), 1);
        assert_eq!(store.edges_from("pg-repo-other", a).unwrap().len(), 0, "a different repo scope must see zero edges even for the same node id");

        store.delete_nodes("pg-repo-d", &[a, b]).unwrap();
    }

    #[test]
    fn prune_stale_nodes_removes_only_untouched_nodes_in_scope() {
        let store = require_store!();
        let keep = upsert_node(&store, node("pg-repo-e", NodeKind::File, Some("keep.rs"), None)).unwrap();
        let stale = upsert_node(&store, node("pg-repo-e", NodeKind::File, Some("stale.rs"), None)).unwrap();

        let pruned = prune_stale_nodes(&store, "pg-repo-e", NodeKind::File, &[keep]).unwrap();
        assert_eq!(pruned.len(), 1);
        assert_eq!(pruned[0].id, stale);
        assert!(store.get_node("pg-repo-e", keep).unwrap().is_some());
        assert!(store.get_node("pg-repo-e", stale).unwrap().is_none());

        store.delete_nodes("pg-repo-e", &[keep]).unwrap();
    }

    #[test]
    fn record_scan_derives_aggregate_counts_from_entries() {
        let store = require_store!();
        // scan_history has no delete path via the public GraphStore trait
        // (by design — it's an append-only log), and this test runs
        // against a real, persistent database rather than a fresh
        // in-memory one — a fixed repo name would accumulate scan rows
        // across repeated `cargo test` runs and break the `list_scans`
        // count below on the second run. A unique repo name per test
        // process makes this test repeatable regardless of prior runs.
        let repo = format!("pg-repo-f-{}", std::process::id());
        let entries = vec![
            NewScanHistoryEntry { node_id: 1, kind: NodeKind::File, path: Some("a.rs".into()), name: None, change: ScanChange::Added },
            NewScanHistoryEntry { node_id: 2, kind: NodeKind::Symbol, path: Some("a.rs".into()), name: Some("foo".into()), change: ScanChange::Added },
        ];
        let scan_id = store.record_scan(&repo, &entries).unwrap();

        let scan = store.latest_scan(&repo).unwrap().unwrap();
        assert_eq!(scan.id, scan_id);
        assert_eq!(scan.files_added, 1);
        assert_eq!(scan.symbols_added, 1);
        assert_eq!(store.scan_entries(scan_id).unwrap().len(), 2);
        assert_eq!(store.list_scans(&repo).unwrap().len(), 1);
    }

    fn unit_vec(dominant: usize) -> Vec<f32> {
        let mut v = vec![0.0_f32; EMBEDDING_DIM];
        v[dominant] = 1.0;
        v
    }

    #[test]
    fn search_similar_ranks_nearest_first_and_respects_repo_kind_scoping() {
        let store = require_store!();
        let close = upsert_node(&store, node("pg-repo-g", NodeKind::Symbol, Some("a.rs"), Some("close"))).unwrap();
        let far = upsert_node(&store, node("pg-repo-g", NodeKind::Symbol, Some("b.rs"), Some("far"))).unwrap();
        let other_kind = upsert_node(&store, node("pg-repo-g", NodeKind::Gotcha, None, Some("gotcha"))).unwrap();
        store.set_embedding("pg-repo-g", close, &unit_vec(0)).unwrap();
        store.set_embedding("pg-repo-g", far, &unit_vec(EMBEDDING_DIM - 1)).unwrap();
        store.set_embedding("pg-repo-g", other_kind, &unit_vec(0)).unwrap();

        let hits = store.search_similar("pg-repo-g", &unit_vec(0), 2, Some(NodeKind::Symbol)).unwrap();
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].0.id, close, "the near vector must rank first: {hits:?}");

        store.delete_nodes("pg-repo-g", &[close, far, other_kind]).unwrap();
    }

    /// The `search_similar` contract is L2 distance on every store, so
    /// `1 - d^2/2` is the cosine here as on SQLite (gotcha 744217).
    #[test]
    fn search_similar_returns_l2_distance_like_sqlite() {
        let store = require_store!();
        let repo = unique_repo("pg-l2");
        let id = upsert_node(&store, node(&repo, NodeKind::Gotcha, None, Some("g"))).unwrap();
        let mut v = vec![0.0_f32; EMBEDDING_DIM];
        (v[0], v[1]) = (0.6, 0.8);
        store.set_embedding(&repo, id, &v).unwrap();
        let hits = store.search_similar(&repo, &unit_vec(0), 1, Some(NodeKind::Gotcha)).unwrap();
        let d = hits[0].1;
        assert!((d - 0.8_f32.sqrt()).abs() < 1e-4, "cosine 0.6 is L2 sqrt(0.8), got {d}");
        assert!((1.0 - d * d / 2.0 - 0.6).abs() < 1e-4);
        store.wipe_repo(&repo).unwrap();
    }

    #[test]
    fn set_embedding_replaces_rather_than_duplicating() {
        let store = require_store!();
        let id = upsert_node(&store, node("pg-repo-h", NodeKind::Symbol, Some("a.rs"), Some("sym"))).unwrap();
        store.set_embedding("pg-repo-h", id, &unit_vec(0)).unwrap();
        store.set_embedding("pg-repo-h", id, &unit_vec(1)).unwrap();

        let hits = store.search_similar("pg-repo-h", &unit_vec(1), 1, None).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0.id, id);

        store.delete_nodes("pg-repo-h", &[id]).unwrap();
    }

    /// The widened `edges_relation_check` accepts `similar_to`, and the
    /// shared linker works against Postgres's cosine KNN too (ADR 0051).
    #[test]
    fn similar_to_edges_round_trip_and_link_similar_works_on_postgres() {
        let store = require_store!();
        let repo = "pg-repo-similar";
        let mk = |name: &str, tilt: f32| {
            let id = upsert_node(&store, node(repo, NodeKind::Note, Some(format!("vault:{name}.md").as_str()), Some(name))).unwrap();
            let mut v = vec![0.0f32; 384];
            v[0] = 1.0;
            v[1] = tilt;
            store.set_embedding(repo, id, &v).unwrap();
            id
        };
        let a = mk("a", 0.0);
        let b = mk("b", 0.1);
        let summary = agentops_graph::similarity::link_similar(&store, repo, a).unwrap();
        assert_eq!(summary.edges_created, 2, "{summary:?}");
        let edge = store.edges_from(repo, b).unwrap().into_iter().find(|e| e.relation == EdgeRelation::SimilarTo).unwrap();
        assert_eq!(edge.dst_id, a);
        store.delete_nodes(repo, &[a, b]).unwrap();
    }

    #[test]
    fn needs_review_round_trips_uncurated_and_a_kind_change_keeps_the_node() {
        let store = require_store!();
        let id = upsert_node(&store, node("pg-repo-needs-review", NodeKind::Note, Some("vault:m.md"), Some("m"))).unwrap();
        store.set_curation("pg-repo-needs-review", id, NodeProminence::NeedsReview, Some("unclassified on import")).unwrap();
        let n = store.get_node("pg-repo-needs-review", id).unwrap().unwrap();
        assert_eq!(n.prominence, NodeProminence::NeedsReview);
        assert_eq!(n.curation_reason.as_deref(), Some("unclassified on import"));
        assert!(!n.curated);

        store.set_node_kind("pg-repo-needs-review", id, NodeKind::Decision).unwrap();
        let moved = store.get_node("pg-repo-needs-review", id).unwrap().unwrap();
        assert_eq!((moved.id, moved.kind), (id, NodeKind::Decision));
        store.delete_nodes("pg-repo-needs-review", &[id]).unwrap();
    }

    #[test]
    fn count_lexical_and_count_nodes_count_only_this_repos_listed_kinds() {
        const REPO: &str = "pg-repo-counts";
        let store = require_store!();
        store.wipe_repo(REPO).unwrap();
        let mut add = |kind: NodeKind, name: &str, content: &str| {
            let mut n = node(REPO, kind, Some(format!("vault:{name}.md").as_str()), Some(name));
            n.content = Some(content.into());
            upsert_node(&store, n).unwrap();
        };
        add(NodeKind::Note, "a", "the port remap broke hooks");
        add(NodeKind::Gotcha, "b", "hooks run on every commit");
        add(NodeKind::Symbol, "c", "fn hooks() {}");
        let memories = [NodeKind::Gotcha, NodeKind::Decision, NodeKind::Note];
        assert_eq!(store.count_lexical(REPO, "hooks", &memories).unwrap(), 2, "the symbol isn't a listed kind");
        assert_eq!(store.count_lexical(REPO, "port", &memories).unwrap(), 1);
        assert_eq!(store.count_lexical(REPO, "nothing", &memories).unwrap(), 0);
        assert_eq!(store.count_nodes(REPO, &memories).unwrap(), 2);
        assert_eq!(store.count_lexical("pg-repo-other", "hooks", &memories).unwrap(), 0);
        store.wipe_repo(REPO).unwrap();
    }

    #[test]
    fn get_embeddings_reads_every_embedded_vector_in_one_call_and_skips_the_rest() {
        const REPO: &str = "pg-repo-get-embeddings";
        let store = require_store!();
        store.wipe_repo(REPO).unwrap();
        let a = upsert_node(&store, node(REPO, NodeKind::Note, Some("vault:a.md"), Some("a"))).unwrap();
        let b = upsert_node(&store, node(REPO, NodeKind::Note, Some("vault:b.md"), Some("b"))).unwrap();
        let mut v = vec![0.0f32; 384];
        v[3] = 1.0;
        store.set_embedding(REPO, a, &v).unwrap();
        let got = store.get_embeddings(REPO, &[a, b, 999_999]).unwrap();
        assert_eq!(got.len(), 1);
        assert_eq!(got[&a], v);
        assert!(store.get_embeddings(REPO, &[]).unwrap().is_empty());
        assert!(store.get_embeddings("pg-repo-other", &[a]).unwrap().is_empty(), "repo-scoped");
        store.wipe_repo(REPO).unwrap();
    }

    #[test]
    fn rename_node_changes_only_the_natural_key() {
        const REPO: &str = "pg-repo-rename";
        let store = require_store!();
        store.wipe_repo(REPO).unwrap();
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
        store.wipe_repo(REPO).unwrap();
    }

    #[test]
    fn set_curation_survives_a_subsequent_rescan() {
        let store = require_store!();
        let n = node("pg-repo-review", NodeKind::Gotcha, None, Some("g"));
        let id = upsert_node(&store, n.clone()).unwrap();
        let fresh = store.get_node("pg-repo-review", id).unwrap().unwrap();
        assert!(!fresh.curated);
        assert_eq!(fresh.prominence, NodeProminence::Full);

        store.set_curation("pg-repo-review", id, NodeProminence::Reduced, Some("only affects old Linux envs")).unwrap();
        let curated = store.get_node("pg-repo-review", id).unwrap().unwrap();
        assert_eq!(curated.prominence, NodeProminence::Reduced);
        assert_eq!(curated.curation_reason.as_deref(), Some("only affects old Linux envs"));

        // Same natural key upserted again, exactly what a rescan does.
        upsert_node(&store, n).unwrap();
        let after_rescan = store.get_node("pg-repo-review", id).unwrap().unwrap();
        assert_eq!(after_rescan.prominence, NodeProminence::Reduced, "a rescan must not silently reset a curated gotcha's prominence back to Full");

        store.delete_nodes("pg-repo-review", &[id]).unwrap();
    }

    #[test]
    fn set_provenance_fills_only_empty_fields_and_survives_a_rescan_on_postgres() {
        let store = require_store!();
        let repo = format!("pg-repo-provenance-{}", std::process::id());
        let n = node(&repo, NodeKind::Gotcha, Some("vault:g.md"), Some("g"));
        let id = upsert_node(&store, n.clone()).unwrap();
        store.set_provenance(&repo, id, &Provenance { agent: None, session: Some("s1".into()), origin: Some(Origin::Agent) }).unwrap();
        store.set_provenance(&repo, id, &Provenance { agent: Some("claude-code".into()), session: Some("s2".into()), origin: Some(Origin::Import) }).unwrap();
        upsert_node(&store, n).unwrap();
        let got = store.get_node(&repo, id).unwrap().unwrap().provenance;
        let unknown = store.set_provenance(&repo, 999_999_999, &got);
        store.wipe_repo(&repo).unwrap();
        assert_eq!(got, Provenance { agent: Some("claude-code".into()), session: Some("s1".into()), origin: Some(Origin::Agent) });
        assert!(unknown.is_err());
    }

    #[test]
    fn proposals_round_trip_on_postgres() {
        let store = require_store!();
        let repo = format!("pg-repo-proposals-{}", std::process::id());
        store.record_proposal(&repo, 9, &[3, 4], "d1").unwrap();
        store.set_proposal_state(&repo, 9, "accepted").unwrap();
        let rows = store.proposals(&repo).unwrap();
        assert!(store.set_proposal_state(&repo, 9, "maybe").is_err(), "the CHECK constraint");
        store.wipe_repo(&repo).unwrap();
        assert_eq!((rows.len(), rows[0].source_ids.clone(), rows[0].state.as_str()), (1, vec![3, 4], "accepted"));
        assert!(store.proposals(&repo).unwrap().is_empty(), "wipe_repo clears them");
    }

    #[test]
    fn not_worth_verdicts_round_trip_on_postgres() {
        let store = require_store!();
        let repo = format!("pg-repo-not-worth-{}", std::process::id());
        store.record_not_worth(&repo, "m3-4", "d1").unwrap();
        store.record_not_worth(&repo, "m3-4", "d2").unwrap();
        assert_eq!(store.not_worth(&repo).unwrap(), vec![("m3-4".to_string(), "d2".to_string())], "a re-judge replaces the digest");
        store.wipe_repo(&repo).unwrap();
        assert!(store.not_worth(&repo).unwrap().is_empty(), "wipe_repo clears them");
    }

    #[test]
    fn handoffs_round_trip_on_postgres() {
        let store = require_store!();
        let repo = format!("pg-repo-handoffs-{}", std::process::id());
        let h = |id: i64, from: &str| agentops_graph::Handoff { receipt_id: id, from_session: from.into(), from_agent: "claude-code".into(), to_agent: "codex".into(), to_session: None, content_hash: "h".into(), reason: None, llm_fields: true, created_at: String::new(), cancelled: false, expired: false, trigger: Default::default() };
        store.record_handoff(&repo, &h(7, "s1")).unwrap();
        store.record_handoff(&repo, &h(8, "s3")).unwrap();
        let open = store.open_handoff_from(&repo, "s1").unwrap().map(|h| (h.receipt_id, h.llm_fields));
        let (bound, again) = (store.bind_handoff(&repo, 7, "s2").unwrap(), store.bind_handoff(&repo, 7, "s9").unwrap());
        let cancelled = (store.cancel_handoff(&repo, 8).unwrap(), store.cancel_handoff(&repo, 7).unwrap());
        let closed = store.open_handoff_from(&repo, "s3").unwrap();
        let received = store.handoffs(&repo, Some("s2")).unwrap();
        store.record_handoff(&repo, &h(9, "s6")).unwrap();
        store.rt.block_on(async { store.pool.get().await.unwrap().execute("UPDATE session_handoffs SET created_at = now() - interval '25 hours' WHERE repo = $1 AND receipt_id = 9", &[&repo]).await.unwrap() });
        let lapsed = (store.open_handoff_from(&repo, "s6").unwrap(), store.bind_handoff(&repo, 9, "s7").unwrap(), store.cancel_handoff(&repo, 9).unwrap(), store.handoffs(&repo, Some("s6")).unwrap().iter().map(|h| h.expired).collect::<Vec<_>>());
        store.wipe_repo(&repo).unwrap();
        assert_eq!(lapsed, (None, false, false, vec![true]), "expired on Postgres: not open, not bindable, not cancellable, marked expired");
        assert_eq!(open, Some((7, true)));
        assert_eq!((bound, again), (true, false), "binds once");
        assert_eq!(cancelled, (true, false), "only an unbound one cancels");
        assert!(closed.is_none());
        assert_eq!(received.iter().map(|h| h.to_session.clone()).collect::<Vec<_>>(), vec![Some("s2".to_string())]);
        assert!(store.handoffs(&repo, None).unwrap().is_empty(), "wipe_repo clears them");
    }

    #[test]
    fn a_session_has_one_open_handoff_on_postgres_even_under_concurrent_handoffs() {
        let (store, other) = (require_store!(), require_store!());
        let repo = format!("pg-repo-handoff-guard-{}", std::process::id());
        let h = |id: i64, from: &str| agentops_graph::Handoff { receipt_id: id, from_session: from.into(), from_agent: "claude-code".into(), to_agent: "codex".into(), to_session: None, content_hash: "h".into(), reason: None, llm_fields: false, created_at: String::new(), cancelled: false, expired: false, trigger: Default::default() };
        let sequential = (store.record_handoff(&repo, &h(1, "s1")).unwrap(), store.record_handoff(&repo, &h(2, "s1")).unwrap());
        store.rt.block_on(async { store.pool.get().await.unwrap().execute("UPDATE session_handoffs SET created_at = now() - interval '25 hours' WHERE repo = $1 AND receipt_id = 1", &[&repo]).await.unwrap() });
        let after_expiry = store.record_handoff(&repo, &h(3, "s1")).unwrap();
        let old = agentops_graph::Handoff { created_at: "2020-01-01 00:00:00+00".into(), ..h(4, "s4") };
        let copied = (store.record_handoff(&repo, &old).unwrap(), store.handoffs(&repo, Some("s4")).unwrap().iter().map(|h| h.expired).collect::<Vec<_>>());
        store.record_handoff(&repo, &agentops_graph::Handoff { trigger: agentops_graph::HandoffTrigger::Quota, ..h(5, "s5") }).unwrap();
        store.record_handoff(&repo, &h(6, "s6")).unwrap();
        store.rt.block_on(async { store.pool.get().await.unwrap().execute(r#"UPDATE session_handoffs SET "trigger" = NULL WHERE repo = $1 AND receipt_id = 6"#, &[&repo]).await.unwrap() });
        let first = |s: &str| store.handoffs(&repo, Some(s)).unwrap()[0].trigger;
        let triggers = (first("s5"), first("s6"));
        // Both stores connect before the barrier; the threads then race the
        // check-and-insert for one session, 20 times.
        let mut winners = Vec::new();
        for round in 0..20_i64 {
            let session = format!("race-{round}");
            let barrier = std::sync::Barrier::new(2);
            let (a, b) = std::thread::scope(|scope| {
                let first = scope.spawn(|| {
                    barrier.wait();
                    store.record_handoff(&repo, &h(1000 + 2 * round, &session)).unwrap()
                });
                let second = scope.spawn(|| {
                    barrier.wait();
                    other.record_handoff(&repo, &h(1001 + 2 * round, &session)).unwrap()
                });
                (first.join().unwrap(), second.join().unwrap())
            });
            winners.push(usize::from(a) + usize::from(b));
        }
        let rows = store.handoffs(&repo, None).unwrap().iter().filter(|h| h.from_session.starts_with("race-")).count();
        store.wipe_repo(&repo).unwrap();
        assert_eq!(sequential, (true, false), "a live one blocks a second");
        assert!(after_expiry, "an expired receipt doesn't block a new handoff");
        assert_eq!(copied, (true, vec![true]), "a given created_at is kept, so a copied old handoff stays expired");
        assert_eq!(triggers, (agentops_graph::HandoffTrigger::Quota, agentops_graph::HandoffTrigger::Manual), "the trigger round trips, and NULL reads as manual");
        assert_eq!((winners.iter().filter(|&&w| w == 1).count(), rows), (20, 20), "exactly one of two concurrent handoffs wins, every round: {winners:?}");
    }

    fn two_milestones() -> Vec<agentops_graph::NewMilestone> {
        let phase = |t: &str| agentops_graph::NewPhase { title: t.into(), contract: format!(r#"{{"goal":"{t}"}}"#) };
        vec![agentops_graph::NewMilestone { title: "M1".into(), goal: "g1".into(), phases: vec![phase("a"), phase("b")] }, agentops_graph::NewMilestone { title: "M2".into(), goal: "g2".into(), phases: vec![phase("c")] }]
    }

    #[test]
    fn plans_round_trip_on_postgres() {
        use agentops_graph::{PhaseEdit, PhaseMove, PhaseStatus::*};
        let store = require_store!();
        let repo = unique_repo("pg-plans");
        let id = store.create_plan(&repo, "Plan", "goal", &["one".into()], Some("s1"), &two_milestones()).unwrap();
        store.link_plan(&repo, id, 42, "decision").unwrap();
        store.link_plan(&repo, id, 42, "decision").unwrap();
        let read = || store.plans(&repo, Some(id)).unwrap().remove(0);
        let p = read();
        let shape: Vec<(String, i64, bool, Vec<(String, String)>)> = p.milestones.iter().map(|m| (m.title.clone(), m.rev, m.approved(), m.phases.iter().map(|ph| (ph.title.clone(), ph.contract.clone())).collect())).collect();
        let header = (p.title.clone(), p.goal.clone(), p.decided.clone(), p.created_session.clone(), p.links.clone());
        let (m1, m2) = (p.milestones[0].clone(), p.milestones[1].clone());
        let a = m1.phases[0].id;

        let before = store.move_phase(&repo, a, &[Pending], Running, true, None, &Default::default()).unwrap();
        let partial = store.approve_milestones(&repo, id, &[(m1.id, 1), (m2.id, 9)], "me", Some("s1")).unwrap();
        let after_partial = read().milestones[0].approved();
        let ok = store.approve_milestones(&repo, id, &[(m1.id, 1)], "me", Some("s1")).unwrap();
        let approved = read().milestones[0].clone();
        let edit = agentops_graph::NewPhase { title: "a2".into(), contract: "{}".into() };
        let edited = (store.set_phase(&repo, m1.id, Some(a), &edit).unwrap(), read().milestones[0].rev, read().milestones[0].approved());
        store.approve_milestones(&repo, id, &[(m1.id, 2)], "me", None).unwrap();
        let started = store.move_phase(&repo, a, &[Pending], Running, true, None, &Default::default()).unwrap();
        let locked = store.set_phase(&repo, m1.id, Some(a), &edit).unwrap();
        let in_review = (store.move_phase(&repo, a, &[Running], InReview, false, Some("report"), &Default::default()).unwrap(), read().milestones[0].phases[0].result.clone());
        let renamed = (store.update_plan(&repo, id, Some("Renamed"), None, None).unwrap(), read().milestones.iter().map(|m| m.rev).collect::<Vec<_>>());
        let imported = store.import_plan(&repo, &read()).unwrap();
        let copy = store.plans(&repo, Some(imported)).unwrap().remove(0);
        store.wipe_repo(&repo).unwrap();
        let wiped = store.plans(&repo, None).unwrap().len();

        assert_eq!(header, ("Plan".into(), "goal".into(), vec!["one".to_string()], Some("s1".into()), vec![agentops_graph::PlanLink { node_id: 42, relation: "decision".into() }]));
        assert_eq!(shape, vec![("M1".into(), 1, false, vec![("a".into(), r#"{"goal":"a"}"#.into()), ("b".into(), r#"{"goal":"b"}"#.into())]), ("M2".into(), 1, false, vec![("c".into(), r#"{"goal":"c"}"#.into())])]);
        assert_eq!(before, PhaseMove::NotApproved, "unapproved: no start");
        assert_eq!((partial, after_partial), (vec![m2.id], false), "all or none");
        assert!(ok.is_empty() && approved.approved() && approved.approved_by.as_deref() == Some("me"));
        assert_eq!(edited, (PhaseEdit::Written(a), 2, false), "an edited contract unapproves");
        assert_eq!(started, PhaseMove::Moved { contract: "{}".into(), rev: 2 });
        assert_eq!(locked, PhaseEdit::Locked(Running));
        assert_eq!(in_review, (PhaseMove::Moved { contract: "{}".into(), rev: 2 }, Some("report".into())));
        assert_eq!(renamed, (true, vec![3, 2]), "a plan edit raises every rev");
        assert_eq!((copy.milestones[0].rev, copy.milestones[0].approved_rev, copy.milestones[0].phases[0].status, copy.links.len()), (3, Some(2), InReview, 1), "an import keeps every column");
        assert_eq!(wiped, 0, "wipe_repo removes the plan rows");
    }

    /// SPM2 2.2 (ADR 0061), as on SQLite: in_review → done is refused with
    /// no merge approval, with one for another head, and with the approved
    /// head but no merged sha; with both it moves and records the merged
    /// sha. The refs travel through an import, and wipe_repo clears them.
    #[test]
    fn nothing_reaches_done_without_a_merge_approval_for_that_head_on_postgres() {
        use agentops_graph::{PhaseMove, PhaseRefs, PhaseStatus::*};
        let store = require_store!();
        let repo = unique_repo("pg-plan-merge");
        let id = store.create_plan(&repo, "Plan", "", &[], None, &two_milestones()).unwrap();
        let m1 = store.plans(&repo, Some(id)).unwrap()[0].milestones[0].clone();
        let a = m1.phases[0].id;
        let phase = || store.plans(&repo, Some(id)).unwrap()[0].milestones[0].phases[0].clone();
        let (base, head, other, merged) = ("b".repeat(40), "h".repeat(40), "o".repeat(40), "m".repeat(40));
        let with = |h: &str, m: Option<&str>| store.move_phase(&repo, a, &[InReview], Done, false, None, &PhaseRefs { head_sha: Some(h), merged_sha: m, ..Default::default() }).unwrap();
        store.approve_milestones(&repo, id, &[(m1.id, 1)], "me", None).unwrap();
        store.move_phase(&repo, a, &[Pending], Running, true, None, &PhaseRefs { base_sha: Some(&base), ..Default::default() }).unwrap();
        let based = phase().base_sha;
        store.move_phase(&repo, a, &[Running], InReview, false, Some("report"), &Default::default()).unwrap();

        let none = with(&head, Some(&merged));
        let other_text = store.approve_merge(&repo, a, &head, "me", Some("another report"), Some(&base)).unwrap();
        store.approve_merge(&repo, a, &other, "me", Some("report"), Some(&base)).unwrap();
        let other_head = with(&head, Some(&merged));
        store.approve_merge(&repo, a, &head, "me", Some("report"), Some(&base)).unwrap();
        let no_merged = with(&head, None);
        let still = (phase().status, phase().merge_approved_sha);
        let moved = with(&head, Some(&merged));
        let p = phase();
        let imported = store.import_plan(&repo, &store.plans(&repo, Some(id)).unwrap()[0]).unwrap();
        let copy = store.plans(&repo, Some(imported)).unwrap()[0].milestones[0].phases[0].clone();
        store.wipe_repo(&repo).unwrap();
        let wiped = store.plans(&repo, None).unwrap().len();

        assert_eq!(based.as_deref(), Some(base.as_str()), "the start records base_sha");
        assert_eq!(none, PhaseMove::Unmerged { approved: None }, "no approval");
        assert!(!other_text, "an approval of other text is refused");
        assert_eq!(other_head, PhaseMove::Unmerged { approved: Some(other.clone()) }, "an approval for another head");
        assert_eq!(no_merged, PhaseMove::Unmerged { approved: Some(head.clone()) }, "the approved head but no merged sha");
        assert_eq!(still, (InReview, Some(head.clone())), "every refusal left it in review");
        assert!(matches!(moved, PhaseMove::Moved { .. }), "{moved:?}");
        assert_eq!((p.status, p.merged_sha.as_deref(), p.merge_approved_sha.as_deref(), p.merge_approved_by.as_deref()), (Done, Some(merged.as_str()), Some(head.as_str()), Some("me")), "merged_sha stored, the approval kept as history");
        assert_eq!((copy.base_sha, copy.merge_approved_sha, copy.merge_approved_by, copy.merged_sha), (Some(base), Some(head), Some("me".into()), Some(merged)), "an import keeps the refs");
        assert_eq!(wiped, 0);
    }

    /// An approval racing an edit of the same milestone: whichever commits
    /// first, the milestone ends approved only if the approval saw the
    /// rev that is current, 20 times.
    #[test]
    fn an_approval_racing_an_edit_never_approves_a_rev_it_did_not_see_on_postgres() {
        let (store, other) = (require_store!(), require_store!());
        let repo = unique_repo("pg-plan-race");
        let edit = agentops_graph::NewPhase { title: "x".into(), contract: "{}".into() };
        for _ in 0..20 {
            let id = store.create_plan(&repo, "Plan", "", &[], None, &two_milestones()).unwrap();
            let m1 = store.plans(&repo, Some(id)).unwrap()[0].milestones[0].clone();
            let barrier = std::sync::Barrier::new(2);
            let stale = std::thread::scope(|scope| {
                let approve = scope.spawn(|| {
                    barrier.wait();
                    store.approve_milestones(&repo, id, &[(m1.id, 1)], "me", None).unwrap()
                });
                scope.spawn(|| {
                    barrier.wait();
                    other.set_phase(&repo, m1.id, Some(m1.phases[0].id), &edit).unwrap()
                });
                approve.join().unwrap()
            });
            let after = store.plans(&repo, Some(id)).unwrap()[0].milestones[0].clone();
            assert_eq!(after.rev, 2, "the edit always lands");
            assert!(!after.approved(), "rev 1 was approved at most, never the edited rev 2");
            assert_eq!(after.approved_rev.is_some(), stale.is_empty(), "approved_rev is set exactly when the approval won the race");
        }
        store.wipe_repo(&repo).unwrap();
    }

    #[test]
    fn hook_reply_keys_round_trip_on_postgres() {
        use agentops_graph::HookClaim;
        let store = require_store!();
        let repo = format!("pg-repo-hook-replies-{}", std::process::id());
        assert_eq!(store.claim_hook_reply(&repo, "k1").unwrap(), HookClaim::New);
        assert_eq!(store.claim_hook_reply(&repo, "k1").unwrap(), HookClaim::Pending);
        store.finish_hook_reply(&repo, "k1", Some(r#"{"x":1}"#)).unwrap();
        assert_eq!(store.claim_hook_reply(&repo, "k1").unwrap(), HookClaim::Done(Some(r#"{"x":1}"#.into())));
        assert_eq!(store.claim_hook_reply(&repo, "k2").unwrap(), HookClaim::New);
        store.release_hook_reply(&repo, "k2").unwrap();
        assert_eq!(store.claim_hook_reply(&repo, "k2").unwrap(), HookClaim::New, "a failed event's key is free again");
        store.wipe_repo(&repo).unwrap();
        assert_eq!(store.claim_hook_reply(&repo, "k1").unwrap(), HookClaim::New, "wipe_repo clears them");
        store.wipe_repo(&repo).unwrap();
    }

    #[test]
    fn set_memory_scope_survives_a_subsequent_rescan() {
        let store = require_store!();
        let repo = format!("pg-repo-scope-{}", std::process::id());
        let n = node(&repo, NodeKind::Gotcha, Some("vault:g.md"), Some("g"));
        let id = upsert_node(&store, n.clone()).unwrap();
        store.set_memory_scope(&repo, id, Some(&["laptop".to_string()])).unwrap();
        upsert_node(&store, n).unwrap();
        let got = store.get_node(&repo, id).unwrap().unwrap().applies_to;
        store.delete_nodes(&repo, &[id]).unwrap();
        assert_eq!(got, Some(vec!["laptop".to_string()]), "read back, not only written");
    }

    #[test]
    fn set_memory_class_survives_a_subsequent_rescan() {
        let store = require_store!();
        let n = node("pg-repo-class", NodeKind::Note, None, Some("Feature X shipped"));
        let id = upsert_node(&store, n.clone()).unwrap();
        let fresh = store.get_node("pg-repo-class", id).unwrap().unwrap();
        assert_eq!((fresh.memory_class, fresh.class_until), (MemoryClass::Durable, None));

        store.set_memory_class("pg-repo-class", id, MemoryClass::Temporal, Some("2026-11-01")).unwrap();
        upsert_node(&store, n).unwrap();
        let after_rescan = store.get_node("pg-repo-class", id).unwrap().unwrap();
        assert_eq!((after_rescan.memory_class, after_rescan.class_until.as_deref()), (MemoryClass::Temporal, Some("2026-11-01")), "read back, not only written");

        store.delete_nodes("pg-repo-class", &[id]).unwrap();
    }

    /// Regression test for the exact reasoning `schema.sql` documents:
    /// unlike `SqliteGraphStore` (a separate `vec0` table that needs
    /// explicit orphan cleanup), `embedding` lives inline on `nodes` here,
    /// so a deleted node's embedding disappears for free.
    #[test]
    fn deleting_a_node_removes_its_embedding_for_free_via_the_row_itself() {
        let store = require_store!();
        let id = upsert_node(&store, node("pg-repo-i", NodeKind::Symbol, Some("a.rs"), Some("sym"))).unwrap();
        store.set_embedding("pg-repo-i", id, &unit_vec(0)).unwrap();
        store.delete_nodes("pg-repo-i", &[id]).unwrap();

        let hits = store.search_similar("pg-repo-i", &unit_vec(0), 10, None).unwrap();
        assert!(hits.is_empty(), "found: {hits:?}");
    }

    #[test]
    fn set_embedding_rejects_a_node_outside_the_given_repo() {
        let store = require_store!();
        let id = upsert_node(&store, node("pg-repo-j", NodeKind::Symbol, Some("a.rs"), Some("sym"))).unwrap();
        assert!(store.set_embedding("pg-repo-other", id, &unit_vec(0)).is_err());
        store.delete_nodes("pg-repo-j", &[id]).unwrap();
    }

    #[test]
    fn upsert_nodes_batch_inserts_new_then_updates_the_same_natural_key_in_place() {
        let store = require_store!();
        let repo = "pg-repo-batch-upsert";
        let first = vec![node(repo, NodeKind::File, Some("a.py"), None)];
        let ids1 = store.upsert_nodes_batch(&first).unwrap();

        let mut second = node(repo, NodeKind::File, Some("a.py"), None);
        second.content = Some("changed".into());
        let ids2 = store.upsert_nodes_batch(&[second]).unwrap();

        assert_eq!(ids1, ids2, "same natural key must preserve the node's id, not create a second row");
        let got = store.get_node(repo, ids2[0]).unwrap().unwrap();
        assert_eq!(got.content.as_deref(), Some("changed"));

        store.delete_nodes(repo, &ids1).unwrap();
    }

    /// The highest-risk correctness detail this plan called out explicitly:
    /// a naive `UNNEST` + `=` join does *not* preserve `find_node`'s
    /// `IS NOT DISTINCT FROM` semantics for NULL path/name/container --
    /// two File nodes that both have no `name` must not collide with each
    /// other in a batch upsert.
    #[test]
    fn upsert_nodes_batch_does_not_cross_match_two_nodes_that_both_have_a_null_name() {
        let store = require_store!();
        let repo = "pg-repo-batch-null-safe";
        let nodes = vec![node(repo, NodeKind::File, Some("a.rs"), None), node(repo, NodeKind::File, Some("b.rs"), None)];
        let ids = store.upsert_nodes_batch(&nodes).unwrap();

        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1], "two distinct File nodes with no name must not collide into the same row");
        assert_eq!(store.get_node(repo, ids[0]).unwrap().unwrap().path.as_deref(), Some("a.rs"));
        assert_eq!(store.get_node(repo, ids[1]).unwrap().unwrap().path.as_deref(), Some("b.rs"));

        store.delete_nodes(repo, &ids).unwrap();
    }

    /// Regression test for the id-recovery join's ordinality-based ordering
    /// -- `upsert_nodes_batch` promises ids back in input order so a caller
    /// can `zip` the two slices; this is the property that promise actually
    /// depends on.
    #[test]
    fn upsert_nodes_batch_returns_ids_in_the_same_order_as_the_input() {
        let store = require_store!();
        let repo = "pg-repo-batch-order";
        let nodes: Vec<NewNode> = (0..5).map(|i| node(repo, NodeKind::File, Some(&format!("f{i}.rs")), None)).collect();
        let ids = store.upsert_nodes_batch(&nodes).unwrap();

        assert_eq!(ids.len(), 5);
        for (i, id) in ids.iter().enumerate() {
            let got = store.get_node(repo, *id).unwrap().unwrap();
            assert_eq!(got.path.as_deref(), Some(format!("f{i}.rs").as_str()), "id at position {i} must correspond to input position {i}");
        }

        store.delete_nodes(repo, &ids).unwrap();
    }

    /// Regression test for a real production incident: the scanner can
    /// legitimately emit two `Symbol` entries sharing the same natural key
    /// `(path, name, container)` within one file's symbol list, and the
    /// first version of this override sent both straight through to one
    /// `INSERT ... ON CONFLICT DO UPDATE` statement -- Postgres rejects
    /// that outright ("ON CONFLICT DO UPDATE command cannot affect row a
    /// second time"), which surfaced live as every scan of a real repo
    /// failing with "persisting scan: db error" the moment it hit a file
    /// with this shape. Confirms both that the call succeeds and that the
    /// id-lookup for the *duplicate* position still resolves correctly
    /// (same id as the position that actually won the upsert), preserving
    /// the "one id per input position" contract even though only one row
    /// existed in Postgres to answer both queries.
    #[test]
    fn upsert_nodes_batch_tolerates_two_entries_sharing_the_same_natural_key() {
        let store = require_store!();
        let repo = "pg-repo-batch-dup-key";
        let mut first = node(repo, NodeKind::Symbol, Some("a.rs"), Some("foo"));
        first.content = Some("v1".into());
        let mut second = node(repo, NodeKind::Symbol, Some("a.rs"), Some("foo"));
        second.content = Some("v2".into());

        let ids = store.upsert_nodes_batch(&[first, second]).unwrap();
        assert_eq!(ids.len(), 2, "one id per input position, even for the duplicate-keyed one");
        assert_eq!(ids[0], ids[1], "both positions share the same natural key, so they must resolve to the same underlying row");

        let got = store.get_node(repo, ids[0]).unwrap().unwrap();
        assert_eq!(got.content.as_deref(), Some("v2"), "last-wins, matching a sequential upsert_node loop's own semantics");

        store.delete_nodes(repo, &[ids[0]]).unwrap();
    }

    #[test]
    fn find_nodes_batch_does_not_cross_match_two_nodes_that_both_have_a_null_name() {
        let store = require_store!();
        let repo = "pg-repo-batch-find-null-safe";
        let ids = store.upsert_nodes_batch(&[node(repo, NodeKind::File, Some("a.rs"), None), node(repo, NodeKind::File, Some("b.rs"), None)]).unwrap();

        let found = store.find_nodes_batch(repo, &[(NodeKind::File, Some("a.rs"), None, None), (NodeKind::File, Some("b.rs"), None, None)]).unwrap();
        assert_eq!(found.len(), 2);
        assert_eq!(found.get(&(NodeKind::File, Some("a.rs".to_string()), None, None)).map(|n| n.path.as_deref()), Some(Some("a.rs")));
        assert_eq!(found.get(&(NodeKind::File, Some("b.rs".to_string()), None, None)).map(|n| n.path.as_deref()), Some(Some("b.rs")));

        store.delete_nodes(repo, &ids).unwrap();
    }

    #[test]
    fn set_embeddings_batch_round_trips_every_vector_to_its_own_node() {
        let store = require_store!();
        let repo = "pg-repo-batch-embed";
        let ids = store.upsert_nodes_batch(&[node(repo, NodeKind::Symbol, Some("a.rs"), Some("a")), node(repo, NodeKind::Symbol, Some("b.rs"), Some("b"))]).unwrap();

        store.set_embeddings_batch(repo, &[(ids[0], unit_vec(0)), (ids[1], unit_vec(1))]).unwrap();

        let hits = store.search_similar(repo, &unit_vec(0), 1, None).unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].0.id, ids[0], "the node embedded with unit_vec(0) must be the nearest match for that same query");

        store.delete_nodes(repo, &ids).unwrap();
    }

    #[test]
    fn add_edges_batch_creates_every_edge_in_one_call() {
        let store = require_store!();
        let repo = "pg-repo-batch-edges";
        let a = test_symbol_pg(&store, repo, "a");
        let b = test_symbol_pg(&store, repo, "b");
        let c = test_symbol_pg(&store, repo, "c");

        store.add_edges_batch(repo, &[(a, b, EdgeRelation::DependsOn), (a, c, EdgeRelation::References)]).unwrap();

        let edges = store.edges_from(repo, a).unwrap();
        assert_eq!(edges.len(), 2);

        store.delete_nodes(repo, &[a, b, c]).unwrap();
    }

    #[test]
    fn edges_from_batch_includes_an_empty_vec_for_a_src_id_with_no_edges() {
        let store = require_store!();
        let repo = "pg-repo-batch-edges-from";
        let a = test_symbol_pg(&store, repo, "a");
        let b = test_symbol_pg(&store, repo, "b");
        let c = test_symbol_pg(&store, repo, "c");
        store.add_edge(repo, a, b, EdgeRelation::DependsOn).unwrap();

        let result = store.edges_from_batch(repo, &[a, c]).unwrap();
        assert_eq!(result.get(&a).map(Vec::len), Some(1));
        assert_eq!(result.get(&c).map(Vec::len), Some(0), "a src_id with no edges must still appear, mapped to an empty Vec");

        store.delete_nodes(repo, &[a, b, c]).unwrap();
    }

    #[test]
    fn reinforce_edges_batch_bumps_every_edges_weight_and_respects_bump_confirmed_at() {
        let store = require_store!();
        let repo = "pg-repo-batch-reinforce";
        let a = test_symbol_pg(&store, repo, "a");
        let b = test_symbol_pg(&store, repo, "b");
        let c = test_symbol_pg(&store, repo, "c");
        let e1 = store.add_edge(repo, a, b, EdgeRelation::Affects).unwrap();
        let e2 = store.add_edge(repo, a, c, EdgeRelation::Affects).unwrap();

        store.reinforce_edges_batch(repo, &[e1, e2], false).unwrap();
        let edges = store.edges_from(repo, a).unwrap();
        assert!(edges.iter().all(|e| e.weight > 1.0), "{edges:?}");

        store.delete_nodes(repo, &[a, b, c]).unwrap();
    }

    #[test]
    fn delete_edges_batch_removes_every_listed_edge_but_leaves_others() {
        let store = require_store!();
        let repo = "pg-repo-batch-delete-edges";
        let a = test_symbol_pg(&store, repo, "a");
        let b = test_symbol_pg(&store, repo, "b");
        let c = test_symbol_pg(&store, repo, "c");
        let e1 = store.add_edge(repo, a, b, EdgeRelation::DependsOn).unwrap();
        let e2 = store.add_edge(repo, a, c, EdgeRelation::DependsOn).unwrap();

        store.delete_edges_batch(repo, &[e1]).unwrap();
        let remaining = store.edges_from(repo, a).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].id, e2);

        store.delete_nodes(repo, &[a, b, c]).unwrap();
    }

    #[test]
    fn snapshot_node_versions_batch_closes_the_open_row_and_opens_a_new_one_for_every_node() {
        let store = require_store!();
        let repo = "pg-repo-batch-versions";
        let a = test_symbol_pg(&store, repo, "a");
        let b = test_symbol_pg(&store, repo, "b");
        store.snapshot_node_version(a, Some("v1"), Some(1), Some(2)).unwrap();
        store.snapshot_node_version(b, Some("v1"), Some(1), Some(2)).unwrap();

        store.snapshot_node_versions_batch(repo, &[(a, Some("v2"), Some(1), Some(3)), (b, Some("v2"), Some(1), Some(3))]).unwrap();

        for id in [a, b] {
            let history = store.node_history(id).unwrap();
            assert_eq!(history.len(), 2, "{history:?}");
            assert_eq!(history[0].content.as_deref(), Some("v2"), "the most recent version must be the batch's new one");
            assert!(history[1].valid_until.is_some(), "the original version must have been closed, not left open");
        }

        store.delete_nodes(repo, &[a, b]).unwrap();
    }

    fn test_symbol_pg(store: &PostgresGraphStore, repo: &str, name: &str) -> i64 {
        upsert_node(store, node(repo, NodeKind::Symbol, Some(&format!("{name}.rs")), Some(name))).unwrap()
    }
}
