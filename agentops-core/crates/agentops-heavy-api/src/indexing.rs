//! Orchestrates the clone -> scan -> embed -> docgen pipeline that turns a
//! connected repo into something searchable and documented, plus the
//! polled-progress endpoints the "Connect repository" wizard's indexing
//! screen reads from.
//!
//! This is the first detached background task (`tokio::spawn`) anywhere in
//! this codebase's production code -- there's no existing pattern to
//! mirror, so a few things are deliberate here rather than assumed:
//! - the spawned future's body never lets an internal error escape as an
//!   unhandled `Result` -- every fallible step is `match`ed and, on `Err`,
//!   written to `indexing_jobs.status = 'failed'` plus a log line, not
//!   silently dropped;
//! - only cheap-to-clone `Arc`-wrapped state is captured into the `async
//!   move` block (`state.indexing`/`state.store`/`state.secrets` are
//!   already `Arc`s on `AppState`), not a second, independently-opened
//!   store handle;
//! - there is deliberately no graceful-shutdown story yet (this server
//!   doesn't have one at all today) -- a job in flight when the process
//!   exits is left `status = 'running'` forever. The status-poll response
//!   doesn't currently correct for this; a real deployment would want the
//!   frontend (or a future janitor pass) to treat a `running` job whose
//!   `current_stage` hasn't advanced in some time as probably-dead rather
//!   than trusting `running` indefinitely. Flagged, not solved here.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::sync::Mutex as AsyncMutex;

use agentops_accounts::User;
use agentops_heavy_embeddings::SemanticIndex;
use agentops_repo_access::indexing_store::{IndexingStore, JobKind, JobStatus, StageStatus, STAGE_ORDER};
use agentops_repo_access::secrets::SecretsProvider;
use agentops_repo_access::store::{ConnectionStatus, ConnectionStore, RepoConnection};

use crate::{require_session_capability, resolve_tenant, AppState};

/// Exactly the state `create_and_spawn_job`/`run_job` need, decoupled from
/// the full `AppState` -- so `github_app_routes`' webhook receiver (which
/// deliberately opens its own independent second connections to the same
/// underlying SQLite files, matching `LinearModuleState`'s established
/// precedent, rather than trying to share `AppState`'s handles across an
/// unrelated router-construction path) can spawn indexing jobs too, without
/// needing to fabricate an entire `AppState` (accounts/teams/docbrain-dir
/// and all) it has no other use for.
#[derive(Clone)]
pub struct IndexingDeps {
    pub indexing: Arc<Mutex<IndexingStore>>,
    pub connections: Arc<Mutex<ConnectionStore>>,
    pub secrets: Arc<dyn SecretsProvider + Send + Sync>,
    pub search_index: Option<Arc<AsyncMutex<SemanticIndex>>>,
    pub repo_checkouts_dir: PathBuf,
    /// Needed only for cloning `ConnectionMethod::GitHubApp` connections
    /// (a fresh installation token has to be minted for the clone) --
    /// `None` when no GitHub App is registered for this deployment, in
    /// which case a GitHub-App-method job fails cleanly at the clone stage
    /// rather than panicking on a missing config.
    pub github_app_config: Option<crate::github_app_routes::GitHubAppConfig>,
}

impl AppState {
    pub fn indexing_deps(&self) -> IndexingDeps {
        IndexingDeps {
            indexing: self.indexing.clone(),
            connections: self.store.clone(),
            secrets: self.secrets.clone(),
            search_index: self.search_index.clone(),
            repo_checkouts_dir: self.repo_checkouts_dir.clone(),
            github_app_config: self.github_app_config.clone(),
        }
    }
}

/// One `<tenant>/<connection_id>` subdirectory per connection under
/// `repo_checkouts_dir` -- the directory name is `connection_id` itself,
/// deliberately **not** anything derived from `repo_url` or a
/// canonicalized path. This guarantees `agentops_mcp::scan::repo_name()`
/// (which canonicalizes the path and takes its final component) resolves
/// to exactly this same `connection_id` string once the clone exists,
/// without ever needing to canonicalize a not-yet-existing path up front
/// (whose fallback behavior -- the raw path string -- is exactly the
/// raw-path-vs-canonicalized-name mismatch a prior live-tested bug hit).
/// A flat, single directory-component checkout path, not the two-level
/// `<tenant>/<connection_id>` layout this used to have. That layout broke
/// tenant isolation for every consumer of `agentops_mcp::scan::repo_name`
/// (which only ever reads a path's *final* component to derive the
/// Postgres `repo` key, which the frontend also renders directly as
/// human-readable text -- `ActivityEvent.repo`/`GotchaSummary.repo`, see
/// `activity-ticker.tsx`/`gotchas/page.tsx`) -- including deep inside
/// `agentops-mcp::scan::persist` and `agentops_mcp::call_tool`'s dispatch,
/// neither of which has a tenant parameter to thread through, since both
/// are shared with the genuinely single-tenant CLI/stdio path. Two
/// different tenants each naming a connection `"repo-1"` (allowed --
/// `ConnectionStore`'s primary key is `(tenant, id)`, not `id` alone)
/// collided their entire code graph under one shared key.
///
/// `{connection_id}--{tenant}`, not a hash: real production tenant ids are
/// always exactly 32 hex characters (`agentops_accounts::new_random_id`, 16
/// random bytes hex-encoded) -- a **fixed, known length** appended as the
/// suffix makes this injective regardless of what characters
/// `connection_id` itself contains, for any two real tenant ids (two
/// different (connection_id, tenant) pairs can only produce the same
/// joined string if their last 32 characters -- necessarily both full
/// tenant ids -- are equal, which forces the remaining prefixes, and
/// therefore the connection ids, to be equal too). No need to verify
/// `connection_id` is delimiter-safe, and it stays visible as a readable
/// prefix rather than being hashed away. (No length assertion here --
/// this crate's own tests widely use short literal tenant strings as
/// fixtures, not real ids; the proof is about production `User.tenant`
/// values, which `resolve_tenant` is the only path that produces.)
pub(crate) fn checkout_path(repo_checkouts_dir: &std::path::Path, tenant: &str, connection_id: &str) -> PathBuf {
    repo_checkouts_dir.join(format!("{connection_id}--{tenant}"))
}

/// Where a hosted connection's note files live: `<checkouts>/.notes/<name>`,
/// beside the checkout rather than inside it, because every indexing job
/// deletes and re-clones the checkout. `.notes` cannot collide with a
/// checkout, since every checkout name ends in `--<tenant>`. Indexing points
/// the checkout's `.agentops/config.json` here so `persist` re-matches
/// these notes on every scan; hosted `/mcp` passes it as `notes_path`.
pub(crate) fn notes_dir_for_checkout(checkout: &std::path::Path) -> PathBuf {
    let name = checkout.file_name().map(|n| n.to_os_string()).unwrap_or_default();
    checkout.parent().unwrap_or(checkout).join(".notes").join(name)
}

/// Creates the checkout's notes folder and records it in the checkout's
/// `.agentops/config.json`, which `agentops_notes::resolve_notes_path`
/// reads. Run after every clone, since the clone has no config.
pub(crate) fn point_checkout_at_notes(checkout: &std::path::Path) -> anyhow::Result<()> {
    let notes_dir = notes_dir_for_checkout(checkout);
    std::fs::create_dir_all(&notes_dir)?;
    agentops_notes::write_notes_path(checkout, &notes_dir.display().to_string())
}

/// Removes a connection's note files. Notes recorded through it stay in
/// the graph; only the files that feed re-matching go.
pub(crate) fn remove_connection_notes(repo_checkouts_dir: &std::path::Path, tenant: &str, connection_id: &str) {
    let dir = notes_dir_for_checkout(&checkout_path(repo_checkouts_dir, tenant, connection_id));
    if dir.exists() {
        if let Err(e) = std::fs::remove_dir_all(&dir) {
            eprintln!("removing notes folder {}: {e}", dir.display());
        }
    }
}

/// Deletes every Postgres graph row (nodes, session events/usage, LLM
/// spend, ...) for one tenant's connection, via `PostgresGraphStore::
/// wipe_repo` under the same repo name every other store lookup derives
/// from its checkout path. Shared by `DELETE /repos/{id}` and org deletion
/// so the two can't drift on which repo name they wipe. Blocking --
/// `wipe_repo` runs `rt.block_on` internally, so call this only from
/// `spawn_blocking`, never directly on an async task.
pub(crate) fn wipe_connection_graph(pg: &agentops_mcp::PostgresGraphStore, repo_checkouts_dir: &std::path::Path, tenant: &str, connection_id: &str) -> anyhow::Result<()> {
    let path = checkout_path(repo_checkouts_dir, tenant, connection_id);
    // `repo_name` canonicalizes, and falls back to the *whole path string*
    // when the checkout directory is gone -- a name no row was ever stored
    // under, so the wipe would silently match nothing. The directory name
    // itself is what every stored row uses either way.
    let repo = if path.exists() { agentops_mcp::repo_name(&path) } else { format!("{connection_id}--{tenant}") };
    pg.wipe_repo(&repo)
}

/// 16 random bytes, hex-encoded -- same shape as `team.rs`'s
/// `new_random_tenant_id`, a small deliberate duplication of the pattern
/// rather than a shared dependency for one more call site.
fn new_random_job_id() -> String {
    agentops_repo_access::store::new_local_repo_id()
}

/// Creates the job row (+ all 9 stage rows) and spawns the orchestration
/// task. Returns the new job's id immediately -- the caller does not wait
/// for the job to finish.
pub fn create_and_spawn_job(deps: &IndexingDeps, tenant: String, connection: RepoConnection, kind: JobKind) -> anyhow::Result<String> {
    let local_path = checkout_path(&deps.repo_checkouts_dir, &tenant, &connection.id);
    // Pre-clone: the checkout directory's own name, which is what
    // `agentops_mcp::scan::repo_name()` derives post-clone and so the key
    // every row `persist` writes is stored under -- not `connection.id`,
    // which stages 7-8 used to query and found nothing under (gotcha 54242).
    let repo_name = format!("{}--{tenant}", connection.id);

    let job_id = new_random_job_id();
    {
        let store = deps.indexing.lock().unwrap();
        store.create_job(&tenant, &job_id, &connection.id, &repo_name, &local_path.to_string_lossy(), kind)?;
    }

    let deps = deps.clone();
    let job_id_for_task = job_id.clone();
    tokio::spawn(async move {
        run_job(deps, tenant, job_id_for_task, connection, local_path, repo_name).await;
    });

    Ok(job_id)
}

/// Runs every stage in `STAGE_ORDER` in sequence, recording progress as it
/// goes. Never panics past its own boundary by design (see module doc) --
/// every step's error is caught and turned into a `fail_stage`/`finish_job`
/// call, not propagated as an unhandled `Result` out of an `async` task
/// nothing awaits.
async fn run_job(deps: IndexingDeps, tenant: String, job_id: String, connection: RepoConnection, local_path: PathBuf, repo_name: String) {
    macro_rules! log {
        ($($arg:tt)*) => {{
            let line = format!($($arg)*);
            let store = deps.indexing.lock().unwrap();
            let _ = store.append_log(&tenant, &job_id, &line);
        }};
    }
    macro_rules! start_stage {
        ($stage:expr) => {{
            let store = deps.indexing.lock().unwrap();
            let _ = store.start_stage(&tenant, &job_id, $stage);
        }};
    }
    macro_rules! finish_stage {
        ($stage:expr, $current:expr, $total:expr) => {{
            let store = deps.indexing.lock().unwrap();
            let _ = store.finish_stage(&tenant, &job_id, $stage, $current, $total);
        }};
    }
    macro_rules! fail_and_return {
        ($stage:expr, $reason:expr) => {{
            let reason = $reason;
            log!("FAILED at {}: {reason}", $stage);
            let store = deps.indexing.lock().unwrap();
            let _ = store.fail_stage(&tenant, &job_id, $stage, &reason);
            let _ = store.finish_job(&tenant, &job_id, JobStatus::Failed);
            drop(store);
            let conn_store = deps.connections.lock().unwrap();
            let _ = conn_store.set_status(&tenant, &connection.id, ConnectionStatus::Failed(reason));
            return;
        }};
    }

    // H6: an archived repo is frozen. Checked before stage 2, which deletes
    // the checkout to re-clone it; the connection itself stays as it was.
    let (archived_path, archived_repo) = (local_path.clone(), repo_name.clone());
    match tokio::task::spawn_blocking(move || agentops_mcp::lifecycle::is_archived_at(&archived_path, &archived_repo)).await {
        Ok(Ok(true)) => {
            let reason = agentops_mcp::lifecycle::archived_refusal(&repo_name);
            log!("skipped: {reason}");
            let store = deps.indexing.lock().unwrap();
            let _ = store.fail_stage(&tenant, &job_id, STAGE_ORDER[0], &reason);
            let _ = store.finish_job(&tenant, &job_id, JobStatus::Failed);
            return;
        }
        Ok(Ok(false)) => {}
        Ok(Err(e)) => log!("couldn't read the repo's lifecycle ({e:#}); indexing anyway, and persisting refuses an archived repo"),
        Err(e) => log!("couldn't read the repo's lifecycle ({e}); indexing anyway, and persisting refuses an archived repo"),
    }

    // Stage 1: connection verified. For an SSH connection reaching this
    // job at all, `verify_repo`'s own key check already ran successfully
    // (or this is a reindex/retry of an already-`Active` connection) --
    // there's nothing further to check here, this stage exists in the
    // stage list purely to mirror the wizard's own mental model of "auth
    // confirmed" as its own step.
    start_stage!(STAGE_ORDER[0]);
    log!("connection verified");
    finish_stage!(STAGE_ORDER[0], None, None);

    // Stage 2: repository cloned -- the real clone into this job's own
    // working tree (see this fn's module doc + create_and_spawn_job's
    // comment on why this is a second clone, not a reuse of verify_repo's
    // throwaway one).
    start_stage!(STAGE_ORDER[1]);
    // `git clone` refuses to clone into an already-existing non-empty
    // directory -- `checkout_path` is stable per (tenant, connection_id), so
    // without this, every job after the very first one against a given
    // connection (any ordinary reindex, not just a branch switch) would fail
    // right here.
    if local_path.exists() {
        log!("removing existing checkout at {}", local_path.display());
        if let Err(e) = std::fs::remove_dir_all(&local_path) {
            fail_and_return!(STAGE_ORDER[1], format!("removing existing checkout: {e}"));
        }
    }
    log!("cloning {} into {}", connection.repo_url, local_path.display());
    if let Some(parent) = local_path.parent() {
        if let Err(e) = std::fs::create_dir_all(parent) {
            fail_and_return!(STAGE_ORDER[1], format!("creating checkout parent directory: {e}"));
        }
    }
    match &connection.method {
        agentops_repo_access::store::ConnectionMethod::Ssh => {
            let Some(encrypted_key) = &connection.encrypted_private_key_openssh else {
                fail_and_return!(STAGE_ORDER[1], "connection has no SSH key".to_string());
            };
            let unlocked = match agentops_repo_access::UnlockedKey::unlock_for_repo(deps.secrets.as_ref(), &tenant, &connection.id, encrypted_key) {
                Ok(k) => k,
                Err(e) => fail_and_return!(STAGE_ORDER[1], format!("unlocking deploy key: {e}")),
            };
            if let Err(e) = agentops_repo_access::clone_repo(&connection.repo_url, &local_path, &unlocked, agentops_repo_access::GITHUB_KNOWN_HOSTS) {
                fail_and_return!(STAGE_ORDER[1], format!("{e}"));
            }
        }
        agentops_repo_access::store::ConnectionMethod::GitHubApp => {
            let Some(config) = &deps.github_app_config else {
                fail_and_return!(STAGE_ORDER[1], "no GitHub App is configured for this deployment".to_string());
            };
            let Some(installation_id) = &connection.installation_id else {
                fail_and_return!(STAGE_ORDER[1], "connection has no installation id".to_string());
            };
            let installation_id: u64 = match installation_id.parse() {
                Ok(v) => v,
                Err(_) => fail_and_return!(STAGE_ORDER[1], "connection's installation id is not numeric".to_string()),
            };
            let token = match crate::github_app_routes::fresh_installation_token(config, installation_id).await {
                Ok(t) => t,
                Err(e) => fail_and_return!(STAGE_ORDER[1], format!("minting installation token: {e}")),
            };
            if let Err(e) = agentops_repo_access::clone_repo_https(&connection.repo_url, &local_path, &token) {
                fail_and_return!(STAGE_ORDER[1], format!("{e}"));
            }
        }
        agentops_repo_access::store::ConnectionMethod::Discovered => {
            let message = if agentops_repo_access::store::is_local_only_url(&connection.repo_url) {
                "this repo has no git remote — it can never be cloned or indexed server-side; scans and notes come from the registering machine's own CLI instead".to_string()
            } else {
                "this repo was auto-discovered but not yet connected — finish connecting it from Repositories before it can be indexed".to_string()
            };
            fail_and_return!(STAGE_ORDER[1], message);
        }
    }
    log!("clone complete");
    if let Some(branch) = &connection.tracked_branch {
        log!("checking out branch {branch:?}");
        if let Err(e) = agentops_repo_access::checkout_branch(&local_path, branch) {
            fail_and_return!(STAGE_ORDER[1], format!("checking out branch {branch:?}: {e}"));
        }
    }
    // Notes live outside the checkout (deleted above on every job); point
    // the fresh clone at them so `persist` re-matches them below.
    if let Err(e) = point_checkout_at_notes(&local_path) {
        fail_and_return!(STAGE_ORDER[1], format!("pointing the checkout at its notes folder: {e}"));
    }
    finish_stage!(STAGE_ORDER[1], None, None);

    // Stage 3: files discovered.
    start_stage!(STAGE_ORDER[2]);
    let report = match agentops_scanner::scan_repo(&local_path) {
        Ok(r) => r,
        Err(e) => fail_and_return!(STAGE_ORDER[2], format!("scanning repo: {e}")),
    };
    log!("discovered {} files", report.files.len());
    finish_stage!(STAGE_ORDER[2], Some(report.files.len() as i64), Some(report.files.len() as i64));

    // Stages 4-6: symbols extracted / dependencies mapped / knowledge nodes
    // created -- one `persist()` call under the hood (see this module's
    // doc comment and the plan: `persist()` is monolithic internally, so
    // these three stages complete back-to-back right after it returns, no
    // live sub-progress within it for this pass. This is also where
    // `scan_history`/`scan_history_entries` gets written automatically, as
    // a normal side effect of `persist()` -- no separate code needed to
    // keep that table populated.
    start_stage!(STAGE_ORDER[3]);
    // `spawn_blocking` -- required, not just a performance nicety.
    // `agentops-graph-pg`'s own doc comment documents that `GraphStore`
    // calls (which `persist()` makes, transitively) `block_on` an
    // internally-owned Tokio runtime when `AGENTOPS_DATABASE_URL` is set,
    // and that an async caller must wrap them in `spawn_blocking` or hit a
    // nested-runtime panic. This `async fn` (already running inside a
    // `tokio::spawn`'d task) is exactly that async caller -- caught live,
    // twice, against a real Postgres-backed deployment: the panic aborts
    // this task with no `Err` ever returned, so `indexing_jobs` is left at
    // `status = 'running'` forever with no failure recorded, looking
    // exactly like a hang.
    // Ranked once here for stage 8, which used to re-scan the whole repo
    // just to recompute this.
    let ranked: Vec<PathBuf> = agentops_scanner::rank_files(&local_path, &report.files).into_iter().map(|(p, _)| p).collect();
    let local_path_for_blocking = local_path.clone();
    let persist_result = match tokio::task::spawn_blocking(move || agentops_mcp::scan::persist(&local_path_for_blocking, &report, false)).await {
        Ok(v) => v,
        Err(e) => fail_and_return!(STAGE_ORDER[3], format!("scan task panicked: {e}")),
    };
    let summary = match persist_result {
        Ok(s) => s,
        Err(e) => fail_and_return!(STAGE_ORDER[3], format!("persisting scan: {e}")),
    };
    log!("extracted {} symbols", summary.symbols);
    finish_stage!(STAGE_ORDER[3], Some(summary.symbols as i64), Some(summary.symbols as i64));

    start_stage!(STAGE_ORDER[4]);
    log!("mapped {} dependency edges, {} reference edges", summary.dependency_edges, summary.reference_edges);
    finish_stage!(STAGE_ORDER[4], None, None);

    start_stage!(STAGE_ORDER[5]);
    log!("knowledge nodes created ({} files, {} pruned)", summary.files, summary.pruned_files);
    // Memories get vectors and SimilarTo edges here (F58): persist runs
    // without embeddings, so a note added on the server would otherwise
    // stay unembedded and unlinked until a manual backfill. Incremental:
    // only memories without a vector. Never fails the job. The Postgres
    // store must not be opened on a runtime thread (gotcha 54054).
    let local_for_memories = local_path.clone();
    match tokio::task::spawn_blocking(move || -> anyhow::Result<(usize, usize)> {
        let store = agentops_mcp::open_store(&local_for_memories)?;
        let (embedded, links) = agentops_mcp::embed_and_link_new(store.as_ref(), &agentops_mcp::repo_name(&local_for_memories))?;
        Ok((embedded, links.edges_created))
    })
    .await
    {
        Ok(Ok((embedded, edges))) => log!("embedded {embedded} memories that had no vector, created {edges} SimilarTo edges"),
        Ok(Err(e)) => log!("embedding new memories failed (the job continues): {e:#}"),
        Err(e) => log!("embedding new memories panicked (the job continues): {e}"),
    }
    finish_stage!(STAGE_ORDER[5], None, None);

    // Stage 7: embeddings generated -- reuses /search/index's own internals
    // directly rather than a self-HTTP-call. Skipped (marked done
    // instantly) when Qdrant isn't configured for this deployment, matching
    // the existing "optional feature, don't fail the job" posture
    // `search_not_configured` already establishes for /search* routes.
    start_stage!(STAGE_ORDER[6]);
    match &deps.search_index {
        None => {
            log!("semantic search not configured for this deployment -- skipping embeddings");
            finish_stage!(STAGE_ORDER[6], Some(0), Some(0));
        }
        Some(search_index) => {
            // The same store `persist` just wrote to (Postgres when
            // configured), in `spawn_blocking` for the reason given above.
            let (path, repo) = (local_path.clone(), repo_name.clone());
            let collected = tokio::task::spawn_blocking(move || -> anyhow::Result<_> {
                let graph_store = agentops_mcp::open_store(&path)?;
                agentops_heavy_embeddings::collect_index_items(graph_store.as_ref(), &repo)
            })
            .await;
            let items = match collected {
                Ok(Ok(items)) => Some(items),
                Ok(Err(e)) => fail_and_return!(STAGE_ORDER[6], format!("collecting items to embed: {e}")),
                Err(e) => fail_and_return!(STAGE_ORDER[6], format!("embedding task panicked: {e}")),
            };
            if let Some(items) = items {
                let mut index = search_index.lock().await;
                match index.index_items(&items).await {
                    Ok(count) => {
                        log!("embedded {count} items");
                        finish_stage!(STAGE_ORDER[6], Some(count as i64), Some(items.len() as i64));
                    }
                    Err(e) => {
                        drop(index);
                        fail_and_return!(STAGE_ORDER[6], format!("indexing embeddings: {e}"));
                    }
                }
            }
        }
    }

    // Stage 8: documentation generated -- AGENTS.md-style onboarding doc
    // (what `agentops install` already produces), not `docbrain-ingest`
    // (which needs an external docs URL most freshly-connected code repos
    // won't have).
    start_stage!(STAGE_ORDER[7]);
    let (path, repo) = (local_path.clone(), repo_name.clone());
    let doc_result = tokio::task::spawn_blocking(move || generate_onboarding_doc(&path, &repo, &ranked)).await.unwrap_or_else(|e| Err(anyhow::anyhow!("documentation task panicked: {e}")));
    match doc_result {
        Ok(out_path) => {
            log!("wrote {}", out_path.display());
            finish_stage!(STAGE_ORDER[7], None, None);
        }
        Err(e) => {
            // Best-effort, matching `persist()`'s own "only a genuine
            // failure to build/persist the doc page propagates" posture for
            // its LLM-assisted labeling step -- a docgen failure shouldn't
            // sink an otherwise-successful index.
            log!("documentation generation failed (non-fatal): {e}");
            finish_stage!(STAGE_ORDER[7], None, None);
        }
    }

    // Stage 9: index ready.
    start_stage!(STAGE_ORDER[8]);
    log!("index ready");
    finish_stage!(STAGE_ORDER[8], None, None);
    {
        let store = deps.indexing.lock().unwrap();
        let _ = store.finish_job(&tenant, &job_id, JobStatus::Succeeded);
    }
    {
        let conn_store = deps.connections.lock().unwrap();
        let _ = conn_store.set_status(&tenant, &connection.id, ConnectionStatus::Active);
    }
}

/// Mirrors `agentops-mcp::docgen::generate_docs` (private to that crate, so
/// reimplemented here rather than exposed cross-crate for one call site) --
/// renders from the configured store (Postgres when set, like `persist`)
/// using the PageRank ordering the job already computed, then writes
/// `repo-map.md` under the checkout. Blocking: call from `spawn_blocking`.
fn generate_onboarding_doc(repo_path: &std::path::Path, repo_name: &str, ranked: &[PathBuf]) -> anyhow::Result<PathBuf> {
    let store = agentops_mcp::open_store(repo_path)?;
    let doc = agentops_docgen::render_onboarding_doc(store.as_ref(), repo_name, ranked)?;
    let out_path = repo_path.join("repo-map.md");
    agentops_docgen::write_to_file(&doc, &out_path)?;
    Ok(out_path)
}

#[derive(Debug, Deserialize, Default)]
pub struct StartIndexingRequest {
    #[serde(default)]
    tenant: Option<String>,
    #[serde(default)]
    kind: Option<String>,
}

pub async fn start_indexing(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, body: Option<Json<StartIndexingRequest>>) -> (StatusCode, Json<Value>) {
    let body = body.map(|Json(b)| b).unwrap_or_default();
    let tenant = match resolve_tenant(&user, body.tenant.as_deref()) {
        Ok(t) => t,
        Err(e) => return e,
    };
    if let Err(e) = require_session_capability(&state, &user, &tenant, agentops_teams::CAP_REPOS_REINDEX) {
        return e;
    }

    let connection = {
        let store = state.store.lock().unwrap();
        match store.get_connection(&tenant, &id) {
            Ok(Some(c)) => c,
            Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "no such connection for this tenant" }))),
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        }
    };

    let has_prior_job = { state.indexing.lock().unwrap().latest_job_for_connection(&tenant, &id) };
    let default_kind = match has_prior_job {
        Ok(Some(_)) => JobKind::Reindex,
        Ok(None) => JobKind::Initial,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    };
    let kind = match body.kind.as_deref() {
        Some("initial") => JobKind::Initial,
        Some("reindex") => JobKind::Reindex,
        Some(other) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": format!("unknown kind {other:?}, expected \"initial\" or \"reindex\"") }))),
        None => default_kind,
    };

    match create_and_spawn_job(&state.indexing_deps(), tenant, connection, kind) {
        Ok(job_id) => (StatusCode::ACCEPTED, Json(json!({ "job_id": job_id }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct IndexStatusQuery {
    #[serde(default)]
    tenant: Option<String>,
    #[serde(default)]
    job_id: Option<String>,
}

pub async fn indexing_status(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<IndexStatusQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match resolve_tenant(&user, q.tenant.as_deref()) {
        Ok(t) => t,
        Err(e) => return e,
    };
    if let Err(e) = require_session_capability(&state, &user, &tenant, agentops_teams::CAP_REPOS_VIEW) {
        return e;
    }

    let store = state.indexing.lock().unwrap();
    let job = match &q.job_id {
        Some(job_id) => store.get_job(&tenant, job_id),
        None => store.latest_job_for_connection(&tenant, &id),
    };
    let job = match job {
        Ok(Some(j)) => j,
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "no indexing job found for this connection" }))),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    };
    let stages = match store.list_stages(&tenant, &job.id) {
        Ok(s) => s,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    };

    // Server-computed, matching `list_repos`'s `can_connect` convention of
    // never asking the frontend to reimplement this logic client-side.
    let done_count = stages.iter().filter(|s| s.status == StageStatus::Done).count();
    let overall_percent = ((done_count as f64 / STAGE_ORDER.len() as f64) * 100.0).round() as i64;

    (
        StatusCode::OK,
        Json(json!({
            "job": {
                "id": job.id,
                "kind": job.kind,
                "status": job.status,
                "current_stage": job.current_stage,
                "created_at": job.created_at,
                "finished_at": job.finished_at,
            },
            "stages": stages,
            "overall_percent": overall_percent,
        })),
    )
}

pub async fn retry_indexing(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<IndexStatusQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match resolve_tenant(&user, q.tenant.as_deref()) {
        Ok(t) => t,
        Err(e) => return e,
    };
    if let Err(e) = require_session_capability(&state, &user, &tenant, agentops_teams::CAP_REPOS_REINDEX) {
        return e;
    }

    let connection = {
        let store = state.store.lock().unwrap();
        match store.get_connection(&tenant, &id) {
            Ok(Some(c)) => c,
            Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "no such connection for this tenant" }))),
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        }
    };

    let job = match &q.job_id {
        Some(job_id) => state.indexing.lock().unwrap().get_job(&tenant, job_id),
        None => state.indexing.lock().unwrap().latest_job_for_connection(&tenant, &id),
    };
    match job {
        Ok(Some(j)) if j.status != JobStatus::Failed => {
            return (StatusCode::CONFLICT, Json(json!({ "error": "the referenced job is not in a failed state" })));
        }
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "no indexing job found for this connection" }))),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Ok(Some(_)) => {}
    }

    match create_and_spawn_job(&state.indexing_deps(), tenant, connection, JobKind::Reindex) {
        Ok(job_id) => (StatusCode::ACCEPTED, Json(json!({ "job_id": job_id }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Hosted notes used to live inside the checkout, which every job
    // deletes, so they were matched to symbols only once (and never, if
    // written before the first index).
    #[test]
    fn hosted_notes_outside_the_checkout_are_rematched_on_every_reindex() {
        use agentops_graph::{EdgeRelation, NodeKind};
        let dir = tempfile::tempdir().unwrap();
        let path = checkout_path(&dir.path().join("repo-checkouts"), "tenant-a", "repo-1");
        let notes_dir = notes_dir_for_checkout(&path);
        assert!(!notes_dir.starts_with(&path), "the notes folder must not be inside the checkout");

        // Written before the repo was ever indexed, as an early add_note is.
        std::fs::create_dir_all(&notes_dir).unwrap();
        std::fs::write(notes_dir.join("token-bug.md"), "---\ntitle: \"Token bug\"\ntype: gotcha\n---\n\nverify_token has a known workaround.\n").unwrap();

        for _ in 0..2 {
            // What each indexing job does: a fresh clone, then persist.
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).unwrap();
            std::fs::write(path.join("auth.py"), "def verify_token():\n    pass\n").unwrap();
            point_checkout_at_notes(&path).unwrap();
            let report = agentops_scanner::scan_repo(&path).unwrap();
            agentops_mcp::scan::persist(&path, &report, false).unwrap();

            let store = agentops_mcp::open_store(&path).unwrap();
            let repo = agentops_mcp::repo_name(&path);
            let gotcha = store.nodes_by_kind(&repo, NodeKind::Gotcha).unwrap().into_iter().next().expect("the note must be ingested");
            let edges: Vec<_> = store.edges_from(&repo, gotcha.id).unwrap().into_iter().filter(|e| e.relation == EdgeRelation::Affects).collect();
            assert_eq!(edges.len(), 1, "the note must be attached to verify_token after each reindex: {edges:?}");
        }
        assert!(notes_dir.join("token-bug.md").exists(), "the note file must survive the reindexes");
    }

    #[test]
    fn removing_a_connections_notes_deletes_its_notes_folder() {
        let dir = tempfile::tempdir().unwrap();
        let checkouts = dir.path().join("repo-checkouts");
        let notes_dir = notes_dir_for_checkout(&checkout_path(&checkouts, "tenant-a", "repo-1"));
        std::fs::create_dir_all(&notes_dir).unwrap();
        std::fs::write(notes_dir.join("n.md"), "x").unwrap();
        remove_connection_notes(&checkouts, "tenant-a", "repo-1");
        assert!(!notes_dir.exists());
    }

    // Stages 7-8 used to query the graph under `connection.id` while
    // `persist` stored rows under the checkout directory's name
    // (`<connection_id>--<tenant>`), so both stages silently found nothing.
    #[test]
    fn the_embedding_and_docs_stages_read_the_rows_persist_wrote_under_the_tenant_key() {
        let dir = tempfile::tempdir().unwrap();
        let checkouts = dir.path().join("repo-checkouts");
        let path = checkout_path(&checkouts, "tenant-a", "repo-1");
        std::fs::create_dir_all(path.join("src")).unwrap();
        std::fs::write(path.join("src/lib.rs"), "pub fn distinctive_symbol_name() {}\n").unwrap();

        let report = agentops_scanner::scan_repo(&path).unwrap();
        let ranked: Vec<PathBuf> = agentops_scanner::rank_files(&path, &report.files).into_iter().map(|(p, _)| p).collect();
        agentops_mcp::scan::persist(&path, &report, false).unwrap();

        // The same key `create_and_spawn_job` now hands `run_job`.
        let repo_name = "repo-1--tenant-a";
        let store = agentops_mcp::open_store(&path).unwrap();
        let items = agentops_heavy_embeddings::collect_index_items(store.as_ref(), repo_name).unwrap();
        assert!(!items.is_empty(), "stage 7 must find the nodes persist wrote");

        let out = generate_onboarding_doc(&path, repo_name, &ranked).unwrap();
        let doc = std::fs::read_to_string(out).unwrap();
        assert!(!doc.contains("- Symbols indexed: 0\n"), "stage 8's doc must describe the persisted graph, got:\n{doc}");
    }

    // Regression test for a real, confirmed bug: `checkout_path` used to
    // build a two-level `<tenant>/<connection_id>` directory, but
    // `agentops_mcp::scan::repo_name` only ever reads a path's *final*
    // component to derive the Postgres `repo` isolation key -- so two
    // tenants each naming a connection `"repo-1"` (allowed --
    // `ConnectionStore`'s primary key is `(tenant, id)`, not `id` alone)
    // collided their entire code graph under one shared key. This is the
    // direct proof the hashed, flat directory name closes that collision.
    #[test]
    fn checkout_path_never_collides_across_tenants_sharing_a_connection_id() {
        let dir = std::path::Path::new("/tmp/agentops-repo-checkouts");
        let a = checkout_path(dir, "tenant-a", "repo-1");
        let b = checkout_path(dir, "tenant-b", "repo-1");
        assert_ne!(a, b, "two different tenants naming a connection the same thing must never resolve to the same checkout path");

        // Same (tenant, connection_id) must still be deterministic --
        // reindexing an existing connection needs to find its own prior
        // checkout, not silently start cloning into a new directory every time.
        let a_again = checkout_path(dir, "tenant-a", "repo-1");
        assert_eq!(a, a_again, "the same (tenant, connection_id) pair must always resolve to the same checkout path");

        // Also confirms the collision is closed at the repo_name() level,
        // not just the path level -- since repo_name() only reads the
        // final path component, and that's exactly what a colliding
        // Postgres `repo` key would have been derived from.
        assert_ne!(agentops_mcp::repo_name(&a), agentops_mcp::repo_name(&b));
    }

    /// The general injectivity proof in `checkout_path`'s doc comment
    /// depends on real tenant ids having a fixed 32-hex-char length --
    /// this proves the case that actually matters (a connection id that
    /// itself contains the `--` delimiter) using realistic-length ids, not
    /// just the short, trivially-distinct fixture strings the test above
    /// uses.
    #[test]
    fn checkout_path_stays_unambiguous_even_when_connection_id_contains_the_delimiter() {
        let dir = std::path::Path::new("/tmp/agentops-repo-checkouts");
        let tenant_a = "a".repeat(32);
        let tenant_b = "b".repeat(32);
        // Crafted so a naive split-on-"--" could misparse: "foo--repo-1" + tenant_b
        // has the same shape as "foo" + "--" + "repo-1--" + tenant_b would if
        // connection_id and tenant were confused for each other.
        let a = checkout_path(dir, &tenant_a, "foo--repo-1");
        let b = checkout_path(dir, &tenant_b, "foo");
        assert_ne!(a, b, "a connection id containing the delimiter must not be able to collide with a different (shorter connection id, different tenant) pair");
    }
}
#[derive(Debug, Deserialize, Default)]
pub struct BranchesQuery {
    #[serde(default)]
    tenant: Option<String>,
}

/// `GET /repos/{id}/branches` -- lists every branch on the connection's
/// remote, for the dashboard's branch picker. SSH connections go over
/// `git ls-remote`; GitHub App connections call GitHub's REST API directly
/// (faster, no clone needed) -- see `agentops_repo_access::list_remote_branches`
/// and `agentops_github_app::list_repo_branches` respectively.
pub async fn list_branches(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<BranchesQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match resolve_tenant(&user, q.tenant.as_deref()) {
        Ok(t) => t,
        Err(e) => return e,
    };
    if let Err(e) = require_session_capability(&state, &user, &tenant, agentops_teams::CAP_REPOS_VIEW) {
        return e;
    }

    let connection = {
        let store = state.store.lock().unwrap();
        match store.get_connection(&tenant, &id) {
            Ok(Some(c)) => c,
            Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "no such connection for this tenant" }))),
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        }
    };

    let branches = match &connection.method {
        agentops_repo_access::store::ConnectionMethod::Ssh => {
            let Some(encrypted_key) = &connection.encrypted_private_key_openssh else {
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "connection has no SSH key" })));
            };
            let unlocked = match agentops_repo_access::UnlockedKey::unlock_for_repo(state.secrets.as_ref(), &tenant, &connection.id, encrypted_key) {
                Ok(k) => k,
                Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("unlocking deploy key: {e}") }))),
            };
            agentops_repo_access::list_remote_branches(&connection.repo_url, &unlocked, agentops_repo_access::GITHUB_KNOWN_HOSTS)
        }
        agentops_repo_access::store::ConnectionMethod::GitHubApp => {
            let Some(config) = &state.github_app_config else {
                return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": "no GitHub App is configured for this deployment" })));
            };
            let Some(installation_id) = &connection.installation_id else {
                return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "connection has no installation id" })));
            };
            let installation_id: u64 = match installation_id.parse() {
                Ok(v) => v,
                Err(_) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "connection's installation id is not numeric" }))),
            };
            let token = match crate::github_app_routes::fresh_installation_token(config, installation_id).await {
                Ok(t) => t,
                Err(e) => return (StatusCode::BAD_GATEWAY, Json(json!({ "error": format!("minting installation token: {e}") }))),
            };
            // GitHub App connections' repo_url is always exactly
            // `https://github.com/{owner}/{repo}.git` (see
            // github_app_routes.rs's ConnectFromInstallationRequest handler).
            let owner_repo = connection.repo_url.strip_prefix("https://github.com/").and_then(|s| s.strip_suffix(".git")).unwrap_or(&connection.repo_url);
            agentops_github_app::list_repo_branches(&token, owner_repo)
        }
        agentops_repo_access::store::ConnectionMethod::Discovered => {
            let error = if agentops_repo_access::store::is_local_only_url(&connection.repo_url) {
                "this repo has no git remote — it has no branches to list server-side"
            } else {
                "this repo was auto-discovered but not yet connected — finish connecting it from Repositories first"
            };
            return (StatusCode::CONFLICT, Json(json!({ "error": error })));
        }
    };

    match branches {
        Ok(b) => (StatusCode::OK, Json(json!({ "branches": b }))),
        Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({ "error": e.to_string() }))),
    }
}

#[derive(Debug, Deserialize)]
pub struct SetBranchRequest {
    #[serde(default)]
    tenant: Option<String>,
    branch: Option<String>,
}

/// `PATCH /repos/{id}/branch` -- persists the tracked-branch override
/// (`branch: null` clears it, back to "index whatever the clone's default
/// branch is") and immediately spawns a reindex job against it, the same way
/// picking a branch and the existing reindex button both end up at
/// `create_and_spawn_job`.
pub async fn set_branch(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Json(body): Json<SetBranchRequest>) -> (StatusCode, Json<Value>) {
    let tenant = match resolve_tenant(&user, body.tenant.as_deref()) {
        Ok(t) => t,
        Err(e) => return e,
    };
    if let Err(e) = require_session_capability(&state, &user, &tenant, agentops_teams::CAP_REPOS_REINDEX) {
        return e;
    }

    {
        let store = state.store.lock().unwrap();
        if let Err(e) = store.set_tracked_branch(&tenant, &id, body.branch.as_deref()) {
            return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() })));
        }
    }

    let connection = {
        let store = state.store.lock().unwrap();
        match store.get_connection(&tenant, &id) {
            Ok(Some(c)) => c,
            Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "no such connection for this tenant" }))),
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        }
    };

    match create_and_spawn_job(&state.indexing_deps(), tenant, connection, JobKind::Reindex) {
        Ok(job_id) => (StatusCode::ACCEPTED, Json(json!({ "job_id": job_id }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}
