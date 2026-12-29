//! REST API for hosted repo access: drives `agentops-repo-access`'s SSH
//! deploy-key flow and exposes the `agentops-github-app` install URL,
//! behind the same API-key auth pattern as `agentops-api`/`docbrain-api`.
//!
//! **The encrypted private key blob is never returned by any endpoint** —
//! every response DTO here is built by hand from `RepoConnection` rather
//! than serializing it directly, specifically so a future field added to
//! `RepoConnection` doesn't silently leak into an HTTP response the way it
//! would if this server just re-serialized the store's row type.
//!
//! Ported from `main`, adapted in two places for the current codebase:
//! (1) `agentops_embeddings` is `agentops_heavy_embeddings` now (this
//! rebuild's rename to avoid colliding with the new open-core
//! `agentops-embeddings` crate); (2) `docbrain-graph` is single-tenant this
//! rebuild (no `TenantContext`), so multi-tenant
//! isolation for docbrain content is achieved by routing to **one SQLite
//! file per tenant** (`docbrain_db_dir/<org>.db`) rather than a
//! trait-level tenant parameter — the same "isolate by connection string,
//! not by type" approach `agentops-graph-pg` already uses for repos.
//! **Known, flagged limitation of that approach**: Qdrant itself has no
//! tenant concept — it filters by `repo`/`kind` only — so while each
//! tenant's docbrain *source* content is stored separately, the shared
//! vector index doesn't enforce tenant isolation on its own (same
//! trust-at-index-time posture `main` already had). Real per-tenant vector
//! isolation is future work, not solved here.

use std::sync::{Arc, Mutex};

use axum::extract::{Path as AxumPath, Query, Request, State};
use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, patch, post, put};
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Mutex as AsyncMutex;
use tower_http::cors::CorsLayer;

use agentops_accounts::{AccountStore, User};
use agentops_heavy_embeddings::SemanticIndex;
use agentops_repo_access::secrets::SecretsProvider;
use agentops_repo_access::store::{ConnectionStatus, ConnectionStore, RepoConnection};
use agentops_teams::TeamStore;

mod accounts_integrations;
mod client_ip;
mod contact_routes;
mod dashboard;
mod github_app_routes;
mod indexing;
mod libraries_http;
mod linear_webhook;
mod mcp_http;
mod personal;
mod rate_limit;
mod team;
mod tenant_repo;
pub use accounts_integrations::build_accounts_integrations_router;
pub use linear_webhook::{AutoKickoffTeamConfig, SeenDeliveries};
pub use team::build_team_router;

/// Single source of truth for the paired frontend's Next.js `basePath` --
/// `accounts_integrations::cli_device_start` and
/// `github_app_routes::redirect_to_frontend` both used to hardcode `/suite`
/// independently, with only a comment asking whoever changes one to update
/// the other (and `apps/web/next.config.ts` independently again). Reading
/// the same `AGENTOPS_WEB_APP_BASE_PATH` env var here — which
/// `next.config.ts` also reads via its `env` config, under the identical
/// name — means both sides of the frontend/backend split move together by
/// changing one deployment value instead of editing code in two languages.
/// Defaults to `/suite` (today's committed default) when unset, same
/// pattern as `mode`/`install_state_secret` above: not threaded through
/// `build_router*`'s already-at-the-argument-limit signature, read directly
/// by the two call sites that need it.
pub(crate) fn web_app_base_path() -> String {
    std::env::var("AGENTOPS_WEB_APP_BASE_PATH").unwrap_or_else(|_| "/suite".to_string())
}

#[derive(Clone)]
pub struct AppState {
    store: Arc<Mutex<ConnectionStore>>,
    secrets: Arc<dyn SecretsProvider + Send + Sync>,
    /// Its own independent connection to the same `credentials.sqlite` the
    /// accounts/team/linear route tables each already open separately
    /// (see `build_full_router`'s comment on that pattern) — needed so the
    /// `/mcp` dispatch path (`mcp_http::call_docbrain_tool`) can resolve a
    /// per-tenant Firecrawl key for `scrape_library`, the one docbrain tool
    /// with an optional paid-API fallback. Not threaded through
    /// `build_router_with_tools_flag`'s already-at-the-limit argument list
    /// — opened directly where `mode`/`install_state_secret`/`web_app_url`
    /// already are, same convention.
    credentials: Arc<Mutex<agentops_integrations::CredentialStore>>,
    /// GitHub App URL slug, if a GitHub App has actually been registered
    /// for this deployment — `GET /repos/github-app/install-url` 404s with
    /// a clear message when this is `None` rather than returning a bogus URL.
    github_app_slug: Option<String>,
    api_key_hash: Option<String>,
    /// `None` when Qdrant isn't configured — `/search*` routes return `503`
    /// with a clear message rather than the server refusing to start at all
    /// over an optional feature.
    search_index: Option<Arc<AsyncMutex<SemanticIndex>>>,
    /// Directory holding one docbrain SQLite file per tenant
    /// (`<org>.db`, or `default.db` when no `org` is given) — see the
    /// module doc comment for why this replaces `main`'s `TenantContext`.
    docbrain_db_dir: std::path::PathBuf,
    /// `Some` once a deployment has accounts/teams wired up (session auth
    /// available for `/repos/*` alongside the existing API-key path);
    /// `None` keeps this router's original self-hosted-single-operator
    /// behavior byte-for-byte (API-key-only, client-supplied `tenant`) —
    /// see `require_api_key_or_session`'s doc comment.
    accounts: Option<Arc<Mutex<AccountStore>>>,
    teams: Option<Arc<Mutex<TeamStore>>>,
    /// Live progress tracking for the clone -> scan -> embed -> docgen
    /// pipeline -- see `indexing.rs`'s module doc comment for why this is a
    /// separate table from both the `tasks` project-task tracker and
    /// `scan_history`.
    indexing: Arc<Mutex<agentops_repo_access::indexing_store::IndexingStore>>,
    /// Root directory each indexing job clones a connection's remote into,
    /// one subdirectory per `<tenant>/<connection_id>` -- see
    /// `indexing::checkout_path`'s doc comment for why the directory name
    /// is derived from `connection_id` rather than anything canonicalized
    /// from a not-yet-existing path.
    repo_checkouts_dir: std::path::PathBuf,
    /// `Some` once a real GitHub App is registered for this deployment
    /// (App id, private key, webhook secret all present) -- the
    /// installation-listing/connect-from-installation/webhook routes 404
    /// or reject with a clear message when this is `None`, same posture as
    /// `github_app_slug` for the install-url endpoint (a deployment without
    /// these env vars still boots normally, GitHub App just isn't usable).
    github_app_config: Option<github_app_routes::GitHubAppConfig>,
    /// Access mode for `/mcp`'s `agentops_mcp` tool table (Advisor/Full) --
    /// read from `AGENTOPS_ACCESS_MODE`, same env var and default
    /// (Advisor) `agentops-api`/`agentops-mcp-server` already use. Not
    /// threaded through this crate's public `build_router*` constructor
    /// signatures (already at the `too_many_arguments` limit) -- read
    /// directly in `build_router_with_tools_flag`, matching `build_full_
    /// router`'s own established pattern of reading its env vars itself
    /// rather than requiring every caller to pass them through.
    mode: agentops_mcp::AccessMode,
    /// HMAC secret signing the GitHub App install `state` token -- see
    /// `github_app_routes::install_state`'s doc comment for why the
    /// install/callback handoff needs this instead of a session cookie.
    /// Read directly in `build_router_with_tools_flag`, same
    /// already-at-the-argument-limit rationale as `mode` above. Required:
    /// `github_app_install_url` 503s with a clear message when unset,
    /// matching `load_github_app_config`'s all-or-nothing posture for the
    /// GitHub App feature as a whole.
    install_state_secret: Option<String>,
    /// Absolute base URL of the paired frontend deployment (e.g.
    /// `https://app.agentops.dedyn.io`), used to build an absolute redirect
    /// target when `github_app_callback` needs to send the browser back to
    /// the frontend after a failure -- the callback itself always runs on
    /// this API's own origin, which is a different domain from the
    /// frontend, so a relative redirect would land nowhere useful. Also
    /// read directly here, same as `install_state_secret`/`mode`.
    web_app_url: Option<String>,
    /// Process-lifetime shared `PostgresGraphStore`, when `AGENTOPS_DATABASE_URL`
    /// is set -- see `agentops_mcp::open_shared_postgres_store`'s doc
    /// comment for the incident this fixes (every handler used to call
    /// `agentops_mcp::open_store` fresh per request, meaning a brand-new
    /// connection pool per request under Postgres). `None` when Postgres
    /// isn't configured; handlers resolve their store via
    /// `agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)`, which
    /// falls back to `open_store`'s existing per-call SQLite/Postgres
    /// behavior in that case. Read directly here, same
    /// already-at-the-argument-limit rationale as `mode`/`install_state_secret`/
    /// `web_app_url` above. Fails fast (`.expect`) at startup if Postgres is
    /// configured but unreachable -- strictly better than today's
    /// first-request failure.
    pg_store: Option<agentops_mcp::PostgresGraphStore>,
}

pub fn build_router(
    store: ConnectionStore,
    secrets: Arc<dyn SecretsProvider + Send + Sync>,
    github_app_slug: Option<String>,
    api_key_hash: Option<String>,
    search_index: Option<Arc<AsyncMutex<SemanticIndex>>>,
    docbrain_db_dir: std::path::PathBuf,
    accounts: Option<AccountStore>,
    teams: Option<TeamStore>,
    indexing: agentops_repo_access::indexing_store::IndexingStore,
    repo_checkouts_dir: std::path::PathBuf,
    github_app_config: Option<github_app_routes::GitHubAppConfig>,
) -> Router {
    // Safe to connect directly here (not `spawn_blocking`-wrapped) only
    // because this function is itself synchronous -- a caller running
    // inside an already-active Tokio runtime must not call this function
    // directly either (same hazard `build_full_router`'s own doc comment
    // documents); every current caller of this specific function is a
    // genuinely sync context (tests, `agentops-cli`), unlike
    // `build_full_router` below, which is why that one connects via
    // `spawn_blocking` instead of calling this function's sibling pattern.
    let pg_store = agentops_mcp::open_shared_postgres_store().expect("connect to AGENTOPS_DATABASE_URL");
    build_router_with_tools_flag(store, secrets, github_app_slug, api_key_hash, search_index, docbrain_db_dir, accounts, teams, indexing, repo_checkouts_dir, github_app_config, pg_store, true)
}

/// `pg_store` is connected by the caller, not internally -- unlike this
/// function's sync public caller just above (safe to connect directly,
/// since they're only ever invoked from genuinely sync contexts),
/// `build_full_router` below is `async` and gets awaited from inside an
/// already-running Tokio runtime in production (`agentops-server::run`)
/// -- `PostgresGraphStore::connect()` spins up and
/// enters its own dedicated `Runtime` internally (see that struct's own doc
/// comment), which panics ("Cannot start a runtime from within a runtime")
/// if attempted from a thread that already has one entered. Confirmed live:
/// this exact panic took down `agentops-server` on deploy the first time
/// this function tried to connect internally instead of accepting an
/// already-connected store -- `build_full_router` now connects via
/// `spawn_blocking` (safe: that pool's threads have no ambient Tokio
/// context of their own) and passes the result in here.
#[allow(clippy::too_many_arguments)]
fn build_router_with_tools_flag(
    store: ConnectionStore,
    secrets: Arc<dyn SecretsProvider + Send + Sync>,
    github_app_slug: Option<String>,
    api_key_hash: Option<String>,
    search_index: Option<Arc<AsyncMutex<SemanticIndex>>>,
    docbrain_db_dir: std::path::PathBuf,
    accounts: Option<AccountStore>,
    teams: Option<TeamStore>,
    indexing: agentops_repo_access::indexing_store::IndexingStore,
    repo_checkouts_dir: std::path::PathBuf,
    github_app_config: Option<github_app_routes::GitHubAppConfig>,
    pg_store: Option<agentops_mcp::PostgresGraphStore>,
    include_tools: bool,
) -> Router {
    let mode = match std::env::var("AGENTOPS_ACCESS_MODE").as_deref() {
        Ok("full") => agentops_mcp::AccessMode::Full,
        _ => agentops_mcp::AccessMode::Advisor,
    };
    let install_state_secret = std::env::var("AGENTOPS_GITHUB_INSTALL_STATE_SECRET").ok();
    let web_app_url = std::env::var("AGENTOPS_WEB_APP_URL").ok();
    let credentials_db_path = std::env::var("AGENTOPS_INTEGRATIONS_DB").map(std::path::PathBuf::from).unwrap_or_else(|_| default_integrations_db_path());
    let credentials = Arc::new(Mutex::new(agentops_integrations::CredentialStore::open(&credentials_db_path).expect("open integrations credential vault")));
    let state = AppState {
        store: Arc::new(Mutex::new(store)),
        secrets,
        credentials,
        github_app_slug,
        api_key_hash,
        search_index,
        docbrain_db_dir,
        accounts: accounts.map(|a| Arc::new(Mutex::new(a))),
        teams: teams.map(|t| Arc::new(Mutex::new(t))),
        indexing: Arc::new(Mutex::new(indexing)),
        repo_checkouts_dir,
        github_app_config,
        mode,
        install_state_secret,
        web_app_url,
        pg_store,
    };
    let mut router = Router::new()
        .route("/repos/connect", post(connect_repo))
        .route("/repos", get(list_repos))
        .route("/repos/{id}/verify", post(verify_repo))
        .route("/repos/{id}/index", post(indexing::start_indexing))
        .route("/repos/{id}/index/status", get(indexing::indexing_status))
        .route("/repos/{id}/index/retry", post(indexing::retry_indexing))
        .route("/repos/{id}/branches", get(indexing::list_branches))
        .route("/repos/{id}/branch", patch(indexing::set_branch))
        .route("/repos/{id}/regenerate-key", post(regenerate_key))
        .route("/repos/{id}", delete(delete_repo))
        .route("/repos/{id}/attach-ssh", post(attach_ssh))
        .route("/repos/{id}/attach-github-app", post(attach_github_app))
        .route("/repos/github-app/install-url", get(github_app_install_url))
        .route("/repos/github-app/callback", get(github_app_routes::github_app_callback))
        .route("/repos/github-app/installations", get(github_app_routes::list_installations_handler))
        .route("/repos/github-app/installations/{id}/repos", get(github_app_routes::list_installation_repos_handler))
        .route("/repos/github-app/installations/{id}/connect", post(github_app_routes::connect_from_installation))
        .route("/search/index", post(search_index_handler))
        .route("/search", get(search_query_handler))
        .route("/docs/search/index", post(docs_search_index_handler))
        .route("/docs/search", get(docs_search_query_handler))
        // Dashboard unification (Initiative 1) -- tenant-scoped equivalents
        // of agentops-api's single-operator dashboard routes, at the exact
        // same paths. See `agentops_api::build_router_without_dashboard_routes`'s
        // doc comment for why `agentops-server` must exclude those instead
        // of mounting both.
        .route("/activity", get(dashboard::activity_json))
        .route("/local-search", get(dashboard::local_search_json))
        .route("/gotchas", get(dashboard::gotchas_json))
        .route("/repos/{id}/nodes/{node_id}", get(dashboard::node_detail_json))
        .route("/repos/{id}/nodes/{node_id}/curation", post(dashboard::set_curation_json))
        .route("/repos/{id}/nodes/{node_id}/kind", post(dashboard::set_node_kind_json))
        .route("/repos/{id}/nodes/{node_id}/title", post(dashboard::set_node_title_json))
        .route("/repos/{id}/nodes/{node_id}/graph", get(dashboard::subgraph_json))
        .route("/repos/{id}/nodes/{node_id}/similarity", get(dashboard::node_similarity_json))
        .route("/repos/{id}/graph", get(dashboard::repo_graph_json))
        .route("/repos/{id}/docs", get(dashboard::docs_json))
        .route("/repos/{id}/usage", get(dashboard::usage_json))
        .route("/repos/{id}/usage/sync", post(dashboard::usage_sync_json))
        .route("/repos/{id}/hooks/{event}", post(dashboard::hook_event_json))
        .route("/repos/{id}/recall", post(dashboard::recall_json))
        .route("/repos/{id}/recall/stats", get(dashboard::recall_stats_json))
        .route("/repos/{id}/work-recall", post(dashboard::work_recall_json))
        .route("/repos/{id}/work-recall/replay", post(dashboard::work_recall_replay_json))
        .route("/repos/{id}/memories/classify", post(dashboard::classify_memories_json))
        .route("/memories/classify-kind", post(dashboard::classify_memory_kind_json))
        .route("/repos/{id}/memories/class", post(dashboard::assign_memory_classes_json))
        .route("/repos/{id}/memories/scope", post(dashboard::assign_memory_scopes_json))
        .route("/repos/{id}/memories/consolidate", post(dashboard::consolidate_json))
        .route("/repos/{id}/memories/consolidate/candidates", post(dashboard::consolidate_candidates_json))
        .route("/repos/{id}/memories/consolidate/requests", post(dashboard::consolidate_requests_json))
        .route("/repos/{id}/memories/consolidate/verdicts", post(dashboard::consolidate_verdicts_json))
        .route("/repos/{id}/memories/proposals", get(dashboard::proposals_json))
        .route("/repos/{id}/memories/proposals/{proposal_id}/{decision}", post(dashboard::decide_proposal_json))
        .route("/repos/{id}/sessions/handoff", post(dashboard::handoff_json))
        .route("/repos/{id}/sessions/handoff/{receipt_id}/cancel", post(dashboard::cancel_handoff_json))
        .route("/repos/{id}/sessions/handoff/{receipt_id}/receive", post(dashboard::receive_handoff_json))
        .route("/repos/{id}/sessions/{session}/handoff", get(dashboard::open_handoff_json))
        .route("/repos/{id}/plans", get(dashboard::plans_json).post(dashboard::create_plan_json))
        .route("/repos/{id}/plans/{plan_id}", get(dashboard::plan_json).patch(dashboard::update_plan_json))
        .route("/repos/{id}/plans/{plan_id}/phases", put(dashboard::add_phase_json))
        .route("/repos/{id}/plans/{plan_id}/phases/{phase_id}", put(dashboard::put_phase_json))
        .route("/repos/{id}/plans/{plan_id}/phases/{phase_id}/status", post(dashboard::phase_status_json))
        .route("/repos/{id}/plans/{plan_id}/phases/{phase_id}/handoff", post(dashboard::phase_handoff_json))
        .route("/repos/{id}/plans/{plan_id}/approve", post(dashboard::approve_plan_json))
        .route("/libraries", get(libraries_http::list_libraries_json))
        .route("/libraries/tools/{name}", post(libraries_http::call_library_tool_json))
        .route("/libraries/{slug}", get(libraries_http::get_library_json));
    if include_tools {
        router = router.route("/tools", get(heavy_tools_list_handler)).route("/tools/{name}", post(heavy_tools_call_handler));
    }
    let router = router.layer(middleware::from_fn_with_state(state.clone(), require_api_key_or_session)).with_state(state.clone());

    // `/mcp` deliberately isn't part of the router above -- it needs its
    // own auth layer (`tenant_repo::require_tenant_auth`, session or
    // per-user API key only, never the instance-wide key -- see that fn's
    // doc comment), not the blanket `require_api_key_or_session` every
    // other route here gets. Building and merging it separately, each
    // already `.with_state(...)`'d before the merge, avoids double-layering
    // (both auth checks running on every `/mcp` request) that a single
    // shared `.layer()` call over everything would cause.
    let mcp_router = Router::new().route("/mcp", post(mcp_http::mcp_handler)).layer(middleware::from_fn_with_state(state.clone(), tenant_repo::require_tenant_auth)).with_state(state);

    router.merge(mcp_router).layer(CorsLayer::permissive())
}

/// Standalone `/health` — split out of [`build_router`] so a merged
/// multi-service process (e.g. `agentops-server`) can mount its own single
/// shared `/health` instead of one copy per merged service (`Router::merge`
/// panics on a duplicate route).
fn health_router() -> Router {
    Router::new().route("/health", get(health)).layer(CorsLayer::permissive())
}

/// Session-first, then a per-user API key, then instance-wide-key
/// fallback: if `accounts` is configured and the bearer token verifies as
/// a live session, a `User` extension is inserted and the request
/// proceeds on the **session path** (handlers below branch on
/// `Option<Extension<User>>`'s presence to pick tenant derivation and
/// capability gating). A personal API key (`POST /auth/api-keys`, the same
/// ones `agentops connect --remote` uses) is checked next and, if valid,
/// behaves identically to a session -- same tenant derivation, same
/// capability checks, nothing extra granted -- rather than falling all the
/// way through to the unscoped instance-wide key. Otherwise falls through
/// to the original API-key check unchanged -- byte-for-byte the same
/// behavior this router always had when `accounts` is `None` (the
/// deployment truly has no session concept, e.g. a bare
/// `agentops-heavy-api` invocation not wired to `run()`'s full stack) or
/// when the bearer token simply isn't a valid session token or personal
/// key (a real instance-wide key, or garbage either way ends up
/// re-checked against `verify_api_key` exactly as before).
async fn require_api_key_or_session(State(state): State<AppState>, mut req: Request, next: Next) -> Response {
    if let Some(accounts) = &state.accounts {
        if let Some(token) = req.headers().get(axum::http::header::AUTHORIZATION).and_then(|v| v.to_str().ok()).and_then(|v| v.strip_prefix("Bearer ")) {
            let verified = { accounts.lock().unwrap().verify_session(token) };
            if let Ok(user) = verified {
                req.extensions_mut().insert(user);
                return next.run(req).await;
            }
            // Scoped block so the `MutexGuard` (not `Send`) never crosses
            // the `.await` below -- same reasoning as `require_mcp_auth`'s
            // doc comment.
            let key_user = {
                let accounts = accounts.lock().unwrap();
                accounts.verify_user_api_key(token).ok().flatten().and_then(|(user_id, _tenant)| accounts.get_user_by_id(user_id).ok().flatten())
            };
            if let Some(user) = key_user {
                req.extensions_mut().insert(user);
                return next.run(req).await;
            }
        }
    }
    require_api_key(State(state), req, next).await
}

async fn require_api_key(State(state): State<AppState>, req: Request, next: Next) -> Response {
    match agentops_security::api_key::check_bearer_api_key(req.headers(), state.api_key_hash.as_deref()) {
        Ok(()) => next.run(req).await,
        Err((status, body)) => (status, body).into_response(),
    }
}

/// Session path: server-derived tenant from the verified `User`, ignoring
/// any client-supplied value entirely (the core fix this migration makes
/// -- a session can't spoof another tenant by editing a query param).
/// API-key path: unchanged, client-supplied `tenant` required (the
/// existing self-hosted-single-operator trust model, kept exactly as-is).
fn resolve_tenant(user: &Option<axum::Extension<User>>, provided: Option<&str>) -> Result<String, (StatusCode, Json<Value>)> {
    if let Some(axum::Extension(user)) = user {
        return Ok(user.tenant.clone());
    }
    provided.map(str::to_string).ok_or_else(|| (StatusCode::BAD_REQUEST, Json(json!({ "error": "tenant is required" }))))
}

async fn health() -> &'static str {
    "ok"
}

/// `AGENTOPS_DATA_DIR` (default `~/.agentops`) — the directory every
/// `default_*_path`/`default_*_dir` function below resolves under, so a
/// self-hosted deployment only needs to set one path to relocate all of
/// this crate's storage at once; each specific `AGENTOPS_*_DB`/`*_DIR` env
/// var (checked at each call site, not here) still overrides its own
/// default individually.
fn agentops_data_dir() -> std::path::PathBuf {
    if let Ok(dir) = std::env::var("AGENTOPS_DATA_DIR") {
        return std::path::PathBuf::from(dir);
    }
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
    std::path::PathBuf::from(home).join(".agentops")
}

fn default_modules_db_path() -> std::path::PathBuf {
    agentops_data_dir().join("modules.sqlite")
}

/// One SQLite file per tenant under `dir` — `<org>.db`, or `default.db`
/// when no `org` is given (a single self-hosted operator with no
/// multi-tenant needs). See the module doc comment for why this replaces
/// `main`'s `TenantContext` parameter.
pub(crate) fn docbrain_db_path_for_org(dir: &std::path::Path, org: Option<&str>) -> std::path::PathBuf {
    match org {
        Some(org) => dir.join(format!("{org}.db")),
        None => dir.join("default.db"),
    }
}

/// `$AGENTOPS_DATA_DIR/docbrain-tenants/` — a directory, not a single file,
/// since this deployment routes one file per tenant. Named
/// `docbrain-tenants` rather than `docbrain` specifically to avoid reading
/// as a near-duplicate of `docbrain_mcp::default_db_path`'s single-file
/// `docbrain.db` (the unrelated single-tenant, CLI-facing store) sitting in
/// the same parent directory — the two are genuinely different storage
/// models, not two copies of the same thing.
fn default_docbrain_db_dir() -> std::path::PathBuf {
    agentops_data_dir().join("docbrain-tenants")
}

fn default_accounts_db_path() -> std::path::PathBuf {
    agentops_data_dir().join("accounts.sqlite")
}

fn default_integrations_db_path() -> std::path::PathBuf {
    agentops_data_dir().join("integrations.sqlite")
}

fn default_teams_db_path() -> std::path::PathBuf {
    agentops_data_dir().join("teams.sqlite")
}

/// `$AGENTOPS_DATA_DIR/repo-checkouts/` -- where indexing jobs actually
/// clone a connection's remote into a working tree before scanning it.
fn default_repo_checkouts_dir() -> std::path::PathBuf {
    agentops_data_dir().join("repo-checkouts")
}

/// Reads `AGENTOPS_GITHUB_APP_ID`, `AGENTOPS_GITHUB_APP_PRIVATE_KEY` (a raw
/// PEM string) or `AGENTOPS_GITHUB_APP_PRIVATE_KEY_PATH` (a file containing
/// one, easier to manage than a multi-line PEM crammed into an env var),
/// and `AGENTOPS_GITHUB_WEBHOOK_SECRET` -- same family as the existing
/// `AGENTOPS_GITHUB_APP_SLUG`. All three must be present for GitHub App
/// support to be enabled; a partially-configured deployment (e.g. someone
/// set the App id but forgot the webhook secret) is treated the same as
/// fully unconfigured, not a half-working state, so a config mistake fails
/// obviously (routes 404/503) rather than partially working in a confusing
/// way.
fn load_github_app_config() -> Option<github_app_routes::GitHubAppConfig> {
    let app_id: u64 = std::env::var("AGENTOPS_GITHUB_APP_ID").ok()?.parse().ok()?;
    let private_key_pem = match std::env::var("AGENTOPS_GITHUB_APP_PRIVATE_KEY") {
        Ok(pem) => pem,
        Err(_) => std::fs::read_to_string(std::env::var("AGENTOPS_GITHUB_APP_PRIVATE_KEY_PATH").ok()?).ok()?,
    };
    let webhook_secret = std::env::var("AGENTOPS_GITHUB_WEBHOOK_SECRET").ok()?;
    Some(github_app_routes::GitHubAppConfig { app_id, private_key_pem, webhook_secret })
}

/// Resolves a `LinearConfig` for `tenant` — **vault only, deliberately no
/// env-var fallback.** Env-var-sourced credentials were an intentional
/// bootstrap-era convenience (Phase 6/7's own live testing used
/// `AGENTOPS_LINEAR_API_KEY` directly); once the vault actually works
/// end-to-end, keeping that fallback alive undermines the entire point of
/// having it — a hands-off deployment shouldn't need an operator-set env
/// var per provider at all. The only supported ways to get a credential
/// into this deployment now are `POST /integrations/{provider}` (BYOK,
/// already built) or a future OAuth flow (designed, not yet implemented).
/// A tenant with nothing stored gets a clear, actionable error, not a
/// silent env-var read.
fn resolve_linear_config(credentials: &agentops_integrations::CredentialStore, secrets: &dyn SecretsProvider, tenant: &str) -> anyhow::Result<agentops_linear::LinearConfig> {
    let cred = credentials
        .get_credential(secrets, tenant, "linear")?
        .ok_or_else(|| anyhow::anyhow!("no Linear credential stored for tenant {tenant:?} — add one via POST /integrations/linear"))?;
    Ok(agentops_linear::LinearConfig { api_key: cred.secret.to_string(), api_url: "https://api.linear.app/graphql".to_string() })
}

/// Resolves a stored Firecrawl key for `tenant`, if any — vault-only, same
/// as `resolve_linear_config`, but `Ok(None)` rather than an error when
/// nothing's stored: Firecrawl is an optional fallback for docbrain's
/// scraper (JS-rendered pages the default ureq+scraper path can't see),
/// not a required integration, so a tenant with nothing configured just
/// gets the existing scrape behavior instead of an error.
pub(crate) fn resolve_firecrawl_key(credentials: &agentops_integrations::CredentialStore, secrets: &dyn SecretsProvider, tenant: &str) -> anyhow::Result<Option<String>> {
    Ok(credentials.get_credential(secrets, tenant, "firecrawl")?.map(|cred| cred.secret.to_string()))
}

/// Same vault-only resolution as `resolve_linear_config`, for
/// `agentops_llm::AnthropicConfig`.
pub(crate) fn resolve_anthropic_config(credentials: &agentops_integrations::CredentialStore, secrets: &dyn SecretsProvider, tenant: &str) -> anyhow::Result<agentops_llm::AnthropicConfig> {
    let cred = credentials
        .get_credential(secrets, tenant, "anthropic")?
        .ok_or_else(|| anyhow::anyhow!("no Anthropic credential stored for tenant {tenant:?} — add one via POST /integrations/anthropic"))?;
    // The crate's default model, honoring `AGENTOPS_ANTHROPIC_MODEL` like
    // `AnthropicConfig::from_env`, rather than a second hardcoded id.
    let mut config = agentops_llm::AnthropicConfig { api_key: cred.secret.to_string(), max_tokens: 1024, ..Default::default() };
    if let Ok(model) = std::env::var("AGENTOPS_ANTHROPIC_MODEL") {
        config.model = model;
    }
    Ok(config)
}

/// The model a cheap judgment (the memory-class backfill) runs on: the
/// tenant's Anthropic credential when it has one, else its Groq credential
/// (`POST /integrations/groq`, on `AGENTOPS_GROQ_MODEL` or
/// `agentops_llm::GROQ_DEFAULT_MODEL`), else `None`.
pub(crate) fn resolve_judge_config(credentials: &agentops_integrations::CredentialStore, secrets: &dyn SecretsProvider, tenant: &str) -> Option<agentops_llm::LlmConfig> {
    if let Ok(config) = resolve_anthropic_config(credentials, secrets, tenant) {
        return Some(config);
    }
    let groq = credentials.get_credential(secrets, tenant, "groq").ok().flatten()?;
    Some(agentops_llm::groq_config(&groq.secret, std::env::var("AGENTOPS_GROQ_MODEL").ok()))
}

/// Loads the embedding model in the background with one dummy embed, so
/// the first prompt hook doesn't pay the load inside its dense-recall
/// budget (`DENSE_TIMEOUT_MS`). Never blocks: a prompt that arrives first
/// just falls back to keyword recall. Called by `agentops-server` at
/// startup, not by `build_full_router`, so tests never load the model.
pub fn warm_embedder() {
    std::thread::spawn(|| {
        use agentops_embeddings::Embedder;
        let started = std::time::Instant::now();
        match agentops_embeddings::LocalEmbedder.embed("warm up the recall embedder") {
            Ok(_) => println!("agentops-heavy-api: embedding model warm in {} ms", started.elapsed().as_millis()),
            Err(e) => eprintln!("agentops-heavy-api: embedding model warm-up failed: {e:#}"),
        }
    });
}

/// Builds this service's complete, ready-to-serve `Router` — every route
/// table this crate owns (`/repos/*`, `/search*`, `/docs/search*`,
/// the GitHub/Linear webhook receivers, `/auth/*`,
/// `/integrations*`, `/team*`) merged together, plus `/health`, for
/// `agentops-server` to compose alongside `agentops-api`'s and
/// `docbrain-api`'s routers. Reads `AGENTOPS_SECRETS_MASTER_KEY`
/// (required — see `agentops_repo_access::secrets::EnvSecretsProvider`),
/// `AGENTOPS_API_KEY_HASH` (optional — unset means unauthenticated,
/// matching `agentops-api`/`docbrain-api`'s convention), `AGENTOPS_GITHUB_APP_SLUG`
/// (optional), and `AGENTOPS_QDRANT_URL` (optional — enables `/search*` on
/// its own; loading the BGE-M3 model can take real time on first run,
/// downloading it if not already cached).
///
/// `include_tools`: `false` when composing into a process that already
/// mounts `agentops-api`'s `/tools` (`agentops-server`); `true` only in
/// tests, through [`build_router`].
pub async fn build_full_router(db_path: &std::path::Path, include_tools: bool) -> anyhow::Result<Router> {
    let store = ConnectionStore::open(db_path)?;
    let secrets: Arc<dyn SecretsProvider + Send + Sync> = Arc::new(agentops_repo_access::secrets::EnvSecretsProvider::from_env()?);
    let github_app_slug = std::env::var("AGENTOPS_GITHUB_APP_SLUG").ok();
    let github_app_config = load_github_app_config();
    if github_app_config.is_none() {
        println!("AGENTOPS_GITHUB_APP_ID/PRIVATE_KEY/WEBHOOK_SECRET not fully set — GitHub App installation/webhook routes disabled for this deployment.");
    }
    let api_key_hash = std::env::var("AGENTOPS_API_KEY_HASH").ok();

    let search_index = match std::env::var("AGENTOPS_QDRANT_URL") {
        Ok(qdrant_url) => {
            println!("AGENTOPS_QDRANT_URL set — loading BGE-M3 + bge-reranker-v2-m3 (download on first run, cached after)...");
            let collection = std::env::var("AGENTOPS_QDRANT_COLLECTION").unwrap_or_else(|_| "agentops_semantic".to_string());
            let index = SemanticIndex::connect(&qdrant_url, &collection)?;
            index.ensure_collection().await?;
            println!("Semantic search ready (collection {collection:?} at {qdrant_url}).");
            Some(Arc::new(AsyncMutex::new(index)))
        }
        Err(_) => {
            println!("AGENTOPS_QDRANT_URL not set — /search* routes disabled for this deployment.");
            None
        }
    };

    let docbrain_db_dir = std::env::var("DOCBRAIN_DB_DIR").map(std::path::PathBuf::from).unwrap_or_else(|_| default_docbrain_db_dir());
    std::fs::create_dir_all(&docbrain_db_dir)?;

    // Resolved early (rather than alongside the other accounts/teams
    // connections further down) because `build_router`'s own
    // `/repos/*` session path needs its own independent connections to
    // both files, same "second connection to the same store" pattern
    // `accounts_for_linear`/`accounts_for_teams` already established below.
    let accounts_db_path = std::env::var("AGENTOPS_ACCOUNTS_DB").map(std::path::PathBuf::from).unwrap_or_else(|_| default_accounts_db_path());
    let teams_db_path = std::env::var("AGENTOPS_TEAMS_DB").map(std::path::PathBuf::from).unwrap_or_else(|_| default_teams_db_path());
    let accounts_for_repos = agentops_accounts::AccountStore::open(&accounts_db_path)?;
    let teams_for_repos = agentops_teams::TeamStore::open(&teams_db_path)?;

    // Same primary `db_path` file as `ConnectionStore` (not its own
    // `AGENTOPS_*_DB` env var) -- `ConnectionStore::open(db_path)` above
    // already establishes that this specific subsystem shares the primary
    // file rather than following Accounts/Teams/Integrations/Modules' own
    // per-subsystem file convention.
    let indexing_store = agentops_repo_access::indexing_store::IndexingStore::open(db_path)?;
    let repo_checkouts_dir = std::env::var("AGENTOPS_REPO_CHECKOUTS_DIR").map(std::path::PathBuf::from).unwrap_or_else(|_| default_repo_checkouts_dir());
    std::fs::create_dir_all(&repo_checkouts_dir)?;

    // Independent second connections to the same primary db file, for the
    // public `/webhooks/github` receiver -- same "own connection, not a
    // shared AppState handle" precedent `LinearModuleState` already
    // established (`linear_webhook.rs`'s doc comment), since `build_router`
    // doesn't expose the `AppState` it constructs internally.
    let webhook_deps = indexing::IndexingDeps {
        indexing: Arc::new(Mutex::new(agentops_repo_access::indexing_store::IndexingStore::open(db_path)?)),
        connections: Arc::new(Mutex::new(ConnectionStore::open(db_path)?)),
        secrets: secrets.clone(),
        search_index: search_index.clone(),
        repo_checkouts_dir: repo_checkouts_dir.clone(),
        github_app_config: github_app_config.clone(),
    };

    // Connected via `spawn_blocking`, not called directly -- this function
    // is `async` and gets awaited from inside an already-running Tokio
    // runtime in production (`agentops-server::run`, this crate's own
    // `run`); `PostgresGraphStore::connect()` spins up and enters its own
    // dedicated `Runtime` internally, which panics ("Cannot start a runtime
    // from within a runtime") if attempted directly from a thread that
    // already has one entered. `spawn_blocking`'s pool threads have no
    // ambient Tokio context of their own, so connecting there is safe --
    // same fix already applied to every HTTP-handler call site that opens a
    // store (see `PostgresGraphStore`'s own module doc comment).
    let pg_store = tokio::task::spawn_blocking(agentops_mcp::open_shared_postgres_store).await??;

    let mut app = build_router_with_tools_flag(
        store,
        secrets.clone(),
        github_app_slug,
        api_key_hash,
        search_index,
        docbrain_db_dir.clone(),
        Some(accounts_for_repos),
        Some(teams_for_repos),
        indexing_store,
        repo_checkouts_dir.clone(),
        github_app_config.clone(),
        pg_store.clone(),
        include_tools,
    );
    // Org deletion's cascade needs both to wipe each connection's graph.
    let (graph_pg_store, repo_checkouts_dir_for_teams) = (pg_store.clone(), repo_checkouts_dir);
    app = github_app_routes::merge_github_webhook_route(app, webhook_deps, github_app_config);

    // Phase 7: accounts + the generic integrations vault. Phase 6c: the
    // generic per-tenant module-enrollment store (Linear auto-kickoff is
    // its first consumer). Always opened (cheap — SQLite files created on
    // demand). `build_accounts_integrations_router` takes `accounts`/
    // `credentials` by value, so `linear_webhook`'s own routes open their
    // own independent second connections to the same files rather than
    // sharing these — see `linear_webhook::LinearModuleState`'s doc comment
    // for why that's a deliberate choice, not an accidental duplicate.
    let credentials_db_path = std::env::var("AGENTOPS_INTEGRATIONS_DB").map(std::path::PathBuf::from).unwrap_or_else(|_| default_integrations_db_path());
    let modules_db_path = std::env::var("AGENTOPS_MODULES_DB").map(std::path::PathBuf::from).unwrap_or_else(|_| default_modules_db_path());
    let accounts = agentops_accounts::AccountStore::open(&accounts_db_path)?;
    let credentials = agentops_integrations::CredentialStore::open(&credentials_db_path)?;

    // Phase 6c: no more boot-time config file, no more global `enabled`
    // switch, no more hardcoded "default" tenant — auto-kickoff is a
    // per-account opt-in now (`POST /linear/auto-kickoff`, session-authed).
    // These routes and the webhook receiver are mounted unconditionally;
    // whether anything is actually enrolled is a runtime, per-tenant
    // question the routes/handler answer themselves, not a startup gate.
    let linear_modules = Arc::new(Mutex::new(agentops_integration_modules::ModuleStore::open(&modules_db_path)?));
    let linear_credentials_2 = Arc::new(Mutex::new(agentops_integrations::CredentialStore::open(&credentials_db_path)?));
    let accounts_for_linear = Arc::new(Mutex::new(agentops_accounts::AccountStore::open(&accounts_db_path)?));

    // Reuses the same connected `pg_store` from above rather than opening a
    // second independent pool -- unlike `webhook_deps`/`linear_modules`'s
    // deliberate "own SQLite connection" precedent (see
    // `LinearModuleState`'s doc comment), there's no reason to pay for a
    // second Postgres pool within this same process just to mirror that
    // pattern; `PostgresGraphStore::clone()` is cheap (see its own doc
    // comment) and every connect() this crate performs already goes through
    // this one `spawn_blocking`-wrapped call above.
    app = linear_webhook::merge_linear_webhook_route(app, linear_modules.clone(), linear_credentials_2.clone(), secrets.clone(), pg_store.clone(), docbrain_db_dir.clone());
    app = linear_webhook::merge_linear_module_routes(app, linear_modules, linear_credentials_2, secrets.clone(), accounts_for_linear, pg_store);
    if std::env::var("AGENTOPS_LINEAR_WEBHOOK_URL").is_err() {
        println!("AGENTOPS_LINEAR_WEBHOOK_URL is not set — POST /linear/auto-kickoff will report 503 until it's configured.");
    }
    println!("Linear auto-kickoff live: POST /linear/auto-kickoff (session-authed opt-in), /webhooks/linear.");

    // Independent connection to teams.sqlite, same pattern as
    // `accounts_for_repos`/`accounts_for_teams` -- needed to gate the
    // org-wide `/integrations*` routes behind `integrations.manage`.
    let teams_for_integrations = agentops_teams::TeamStore::open(&teams_db_path)?;
    // Same `AGENTOPS_WEB_APP_URL` `AppState` reads above for the GitHub App
    // callback -- re-read here rather than threading it across functions,
    // matching this file's existing per-call-site env-var-read convention.
    // No fallback default: `cli_device_start` returns a clear error if
    // this is unset rather than minting a device code pointing at a
    // guessed, possibly-wrong URL (the API backend and the web frontend
    // are commonly on different domains in a real deployment).
    let web_app_url_for_accounts = std::env::var("AGENTOPS_WEB_APP_URL").ok();
    if web_app_url_for_accounts.is_none() {
        println!("AGENTOPS_WEB_APP_URL is not set — device-authorization CLI login (`agentops connect --remote`'s browser-login option) will report an error until it's configured; pasting an API key still works.");
    }
    app = app.merge(build_accounts_integrations_router(accounts, credentials, secrets, teams_for_integrations, web_app_url_for_accounts));
    println!("Accounts + integrations vault live: POST /auth/signup, POST /auth/login, GET /auth/me, POST /auth/logout, GET /integrations, POST /integrations/{{provider}}.");

    // Team Management's Members tab — own connection to the same
    // accounts.sqlite/teams.sqlite (see `team` module's doc comment for
    // why, matching `accounts_for_linear`/`accounts_for_repos` above). Also
    // its own `credentials`/`docbrain_db_dir` -- needed only by
    // `POST /team/delete-organization`'s cascade.
    let accounts_for_teams = agentops_accounts::AccountStore::open(&accounts_db_path)?;
    let teams = agentops_teams::TeamStore::open(&teams_db_path)?;
    let repos_for_teams = ConnectionStore::open(db_path)?;
    let credentials_for_teams = agentops_integrations::CredentialStore::open(&credentials_db_path)?;
    let graph_wipe = graph_pg_store.map(|pg| team::GraphWipe { pg, repo_checkouts_dir: repo_checkouts_dir_for_teams });
    app = app.merge(team::build_team_router_with_graph_wipe(accounts_for_teams, teams, repos_for_teams, credentials_for_teams, docbrain_db_dir, graph_wipe));
    println!("Team Management live: GET /team, GET /team/members, PATCH/DELETE /team/members/{{id}}, GET/PUT /team/repo-access, POST /team/delete-organization.");

    Ok(app.merge(health_router()).merge(contact_routes::contact_router()))
}

#[derive(Debug, Deserialize)]
struct ConnectRequest {
    /// `None` on the session path (the frontend never sends it, tenant is
    /// derived from the session instead); required on the API-key path.
    /// See `resolve_tenant`. `#[serde(default)]` even though `serde_json`
    /// already defaults a missing `Option` field to `None` on its own --
    /// kept for symmetry with `TenantQuery::tenant` below, where the
    /// attribute is load-bearing, not just belt-and-suspenders.
    #[serde(default)]
    tenant: Option<String>,
    repo_id: String,
    repo_url: String,
}

/// The only shape a `RepoConnection` is ever allowed to leave this server
/// in — see the module doc: no encrypted-key field exists on this type at
/// all, so there's nothing to forget to strip.
#[derive(Debug, Serialize)]
struct ConnectionView {
    id: String,
    tenant: String,
    repo_url: String,
    method: String,
    public_key_openssh: Option<String>,
    status: String,
    created_at: String,
    /// Additive dashboard-unification fields (Initiative 1) -- `None`/`false`
    /// for a non-`Active` connection or one whose store hasn't opened yet,
    /// same "never fabricated zeros" contract `agentops_api::repos::
    /// RepoSummary.counts` already has. Filled in by `list_repos` via
    /// `dashboard::connection_counts`, not by this `From` impl (which has no
    /// `AppState`/tenant to resolve a checkout path with).
    #[serde(skip_serializing_if = "Option::is_none")]
    counts: Option<agentops_api::repos::RepoCounts>,
    #[serde(skip_serializing_if = "Option::is_none")]
    branch: Option<String>,
    path_missing: bool,
    /// User-selected branch override, straight off the stored row -- unlike
    /// `branch` above (live-read, filled in separately by `list_repos`),
    /// this is real persisted state so it's set directly here.
    #[serde(skip_serializing_if = "Option::is_none")]
    tracked_branch: Option<String>,
}

impl From<RepoConnection> for ConnectionView {
    fn from(c: RepoConnection) -> Self {
        let status = match &c.status {
            ConnectionStatus::Pending => "pending".to_string(),
            ConnectionStatus::Active => "active".to_string(),
            ConnectionStatus::Failed(reason) => format!("failed: {reason}"),
        };
        let method = match c.method {
            agentops_repo_access::store::ConnectionMethod::Ssh => "ssh".to_string(),
            agentops_repo_access::store::ConnectionMethod::GitHubApp => "github_app".to_string(),
            agentops_repo_access::store::ConnectionMethod::Discovered => "discovered".to_string(),
        };
        ConnectionView {
            id: c.id,
            tenant: c.tenant,
            repo_url: c.repo_url,
            method,
            public_key_openssh: c.public_key_openssh,
            status,
            created_at: c.created_at,
            counts: None,
            branch: None,
            path_missing: false,
            tracked_branch: c.tracked_branch,
        }
    }
}

/// Session-path-only capability gate -- a `None` `user` (API-key path)
/// skips it entirely, matching that path's existing trust model (a valid
/// API key already implies full access, same as before this migration).
fn require_session_capability(state: &AppState, user: &Option<axum::Extension<User>>, tenant: &str, capability: &str) -> Result<(), (StatusCode, Json<Value>)> {
    let Some(axum::Extension(user)) = user else { return Ok(()) };
    let Some(teams) = &state.teams else {
        // A session verified but this deployment has no `teams` store
        // wired up -- an inconsistent configuration (accounts without
        // teams), fail closed rather than silently granting access.
        return Err((StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": "session auth is configured but team/capability data is not" }))));
    };
    let teams = teams.lock().unwrap();
    // Must run before the capability check -- a brand-new user who has
    // never touched `/team/*` has no membership row at all yet, and
    // `has_capability` fails closed for that (correctly, in isolation).
    // Without this, such a user would be universally 403'd from every
    // session-authed `/repos/*` route, since only `/team/*` handlers used
    // to run this backfill. Caught via live testing against this exact
    // scenario (a fresh signup hitting `/repos` before ever visiting Team
    // Management), not assumed.
    if let Err(e) = teams.ensure_membership(tenant, user.id) {
        return Err((StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))));
    }
    match agentops_teams::has_capability(&teams, tenant, user.id, capability) {
        Ok(true) => Ok(()),
        Ok(false) => Err((StatusCode::FORBIDDEN, Json(json!({ "error": format!("missing required capability: {capability}") })))),
        Err(e) => Err((StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() })))),
    }
}

async fn connect_repo(State(state): State<AppState>, user: Option<axum::Extension<User>>, Json(req): Json<ConnectRequest>) -> (StatusCode, Json<Value>) {
    let tenant = match resolve_tenant(&user, req.tenant.as_deref()) {
        Ok(t) => t,
        Err(e) => return e,
    };
    if let Err(e) = require_session_capability(&state, &user, &tenant, agentops_teams::CAP_REPOS_CONNECT) {
        return e;
    }

    let keypair = match agentops_repo_access::generate_deploy_keypair_for_repo(state.secrets.as_ref(), &tenant, &req.repo_id) {
        Ok(k) => k,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("generating deploy key: {e}") }))),
    };

    let store = state.store.lock().unwrap();
    match store.create_ssh_connection(&tenant, &req.repo_id, &req.repo_url, &keypair) {
        Ok(connection) => {
            let view = ConnectionView::from(connection);
            (
                StatusCode::CREATED,
                Json(json!({
                    "connection": view,
                    "instructions": "Add public_key_openssh as a read-only Deploy Key on the repo, then POST /repos/{id}/verify?tenant=... to confirm it works.",
                })),
            )
        }
        Err(e) => (StatusCode::CONFLICT, Json(json!({ "error": e.to_string() }))),
    }
}

#[derive(Debug, Deserialize)]
struct TenantQuery {
    /// `None` on the session path -- see `ConnectRequest::tenant`. Also
    /// deliberately **ignored** on the session path even when a client
    /// sends one (`resolve_tenant` never reads it once a `User` is
    /// present), so a session-authed caller can't spoof another tenant by
    /// setting `?tenant=` to something other than their own.
    ///
    /// `#[serde(default)]` is **load-bearing** here, not decorative --
    /// `axum::extract::Query` deserializes via `serde_urlencoded`, which
    /// (unlike `serde_json`) does not treat a struct's only field being
    /// `Option<T>` as automatically satisfied when the query string is
    /// totally absent; without this attribute, a bare `GET /repos` with no
    /// `?tenant=` at all 400s with "missing field `tenant`" before the
    /// handler ever runs. Caught via live testing against a real server
    /// (curl) after this exact request shape passed clean in every
    /// in-process `Router::oneshot` test -- worth flagging as a real gap
    /// in that testing approach's fidelity for `Query` extractors
    /// specifically, not just a one-off bug.
    #[serde(default)]
    tenant: Option<String>,
}

async fn list_repos(State(state): State<AppState>, user: Option<axum::Extension<User>>, Query(q): Query<TenantQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match resolve_tenant(&user, q.tenant.as_deref()) {
        Ok(t) => t,
        Err(e) => return e,
    };
    if let Err(e) = require_session_capability(&state, &user, &tenant, agentops_teams::CAP_REPOS_VIEW) {
        return e;
    }

    let connections = {
        let store = state.store.lock().unwrap();
        match store.list_connections(&tenant) {
            Ok(c) => c,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        }
    };

    // Session path only: filter to repos this member actually has access
    // to (role default + any per-user override) -- omitted from the
    // response entirely, not just hidden client-side. The API-key path is
    // unfiltered, matching its existing full-access trust model.
    let connections = if let (Some(axum::Extension(user)), Some(teams)) = (&user, &state.teams) {
        let teams = teams.lock().unwrap();
        match connections
            .into_iter()
            .map(|c| {
                let allowed = agentops_teams::effective_repo_access(&teams, &tenant, user.id, &c.id)?;
                Ok((c, allowed))
            })
            .collect::<anyhow::Result<Vec<_>>>()
        {
            Ok(with_access) => with_access.into_iter().filter(|(_, allowed)| *allowed).map(|(c, _)| c).collect(),
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        }
    } else {
        connections
    };

    // Server-computed, so the frontend never reimplements capability logic
    // client-side just to decide whether to show a "Connect repository"
    // button -- API-key path always `true` (full access, matching that
    // path's existing trust model, same as the filtering above).
    let can_connect = if let (Some(axum::Extension(user)), Some(teams)) = (&user, &state.teams) {
        let teams = teams.lock().unwrap();
        match agentops_teams::has_capability(&teams, &tenant, user.id, agentops_teams::CAP_REPOS_CONNECT) {
            Ok(v) => v,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        }
    } else {
        true
    };

    // Counts computed on a blocking thread -- `dashboard::connection_counts`
    // opens each `Active` connection's graph store, which can `block_on` an
    // internally-owned Tokio runtime under `AGENTOPS_DATABASE_URL` (see
    // `dashboard`'s module doc comment); must not run directly on this
    // already-async handler's thread.
    let tenant_for_counts = tenant.clone();
    let result = tokio::task::spawn_blocking(move || -> Vec<ConnectionView> {
        connections
            .into_iter()
            .map(|c| {
                let active = c.status == ConnectionStatus::Active;
                let id = c.id.clone();
                let mut view = ConnectionView::from(c);
                let (counts, branch, path_missing) = dashboard::connection_counts(&state, &tenant_for_counts, &id, active);
                view.counts = counts;
                view.branch = branch;
                view.path_missing = path_missing;
                view
            })
            .collect()
    })
    .await;

    let views = match result {
        Ok(views) => views,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    };
    (StatusCode::OK, Json(json!({ "connections": views, "can_connect": can_connect })))
}

async fn verify_repo(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match resolve_tenant(&user, q.tenant.as_deref()) {
        Ok(t) => t,
        Err(e) => return e,
    };
    if let Err(e) = require_session_capability(&state, &user, &tenant, agentops_teams::CAP_REPOS_CONNECT) {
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

    let Some(encrypted_key) = &connection.encrypted_private_key_openssh else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "connection has no SSH key (not an SSH-method connection)" })));
    };

    let result = verify_ssh_connection(state.secrets.as_ref(), &tenant, &id, encrypted_key, &connection.repo_url);

    let outcome = {
        let store = state.store.lock().unwrap();
        match &result {
            Ok(()) => {
                let _ = store.set_status(&tenant, &id, ConnectionStatus::Active);
                Ok(())
            }
            Err(e) => {
                let reason = e.to_string();
                let _ = store.set_status(&tenant, &id, ConnectionStatus::Failed(reason.clone()));
                Err(reason)
            }
        }
    };

    match outcome {
        Ok(()) => {
            // The key check above is a throwaway clone into a scratch temp
            // dir, discarded either way -- the job below does its own,
            // separate real clone into the job's working tree. A known,
            // deliberate simplification vs. reusing that first clone as the
            // job's own checkout (which would save one clone): kept simple
            // for this pass, flagged rather than silently accepted as
            // optimal.
            let job_id = match indexing::create_and_spawn_job(&state.indexing_deps(), tenant.clone(), connection.clone(), agentops_repo_access::indexing_store::JobKind::Initial) {
                Ok(id) => Some(id),
                Err(e) => {
                    // Verification itself succeeded -- don't fail the whole
                    // request over the indexing job failing to even start;
                    // report it, let the caller retry indexing separately.
                    eprintln!("verify_repo: connection {tenant}/{id} verified but failed to start indexing job: {e}");
                    None
                }
            };
            (StatusCode::OK, Json(json!({ "status": "active", "job_id": job_id })))
        }
        Err(reason) => (StatusCode::OK, Json(json!({ "status": "failed", "reason": reason }))),
    }
}

/// Attempts a throwaway clone into a scratch temp directory purely to
/// confirm the deploy key actually works — this is a credential check, not
/// the repo-sync pipeline (that's separate, future work), so the clone is
/// discarded either way.
fn verify_ssh_connection(secrets: &dyn SecretsProvider, tenant: &str, repo_id: &str, encrypted_key: &str, repo_url: &str) -> anyhow::Result<()> {
    let unlocked = agentops_repo_access::UnlockedKey::unlock_for_repo(secrets, tenant, repo_id, encrypted_key)?;
    // Unique per call, not just per pid: a container's server often gets the
    // same pid after a restart, and one leftover dir then failed every verify
    // with "destination path already exists" (gotcha 657769).
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let dest = std::env::temp_dir().join(format!("agentops-verify-{tenant}-{repo_id}-{}-{nanos}", std::process::id()));
    let result = agentops_repo_access::clone_repo(repo_url, &dest, &unlocked, agentops_repo_access::GITHUB_KNOWN_HOSTS);
    let _ = std::fs::remove_dir_all(&dest);
    result
}

/// `POST /repos/{id}/regenerate-key` -- the failure screen's "Regenerate
/// deploy key" action. SSH-only: 404s for a GitHub App connection (nothing
/// to regenerate, there's no key custodied on our side for that method).
async fn regenerate_key(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match resolve_tenant(&user, q.tenant.as_deref()) {
        Ok(t) => t,
        Err(e) => return e,
    };
    if let Err(e) = require_session_capability(&state, &user, &tenant, agentops_teams::CAP_REPOS_CONNECT) {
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
    if connection.method != agentops_repo_access::store::ConnectionMethod::Ssh {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "not an SSH-method connection -- nothing to regenerate" })));
    }

    let keypair = match agentops_repo_access::generate_deploy_keypair_for_repo(state.secrets.as_ref(), &tenant, &id) {
        Ok(k) => k,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("generating deploy key: {e}") }))),
    };
    let store = state.store.lock().unwrap();
    match store.replace_ssh_keypair(&tenant, &id, &keypair) {
        Ok(connection) => (StatusCode::OK, Json(json!({ "connection": ConnectionView::from(connection) }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

/// `DELETE /repos/{id}` -- unregisters one connection: wipes its
/// `agentops-graph-pg` data (nodes/edges/notes/doc_pages/etc, best-effort,
/// via `wipe_repo`) first, then deletes the `repo_connections` row last, as
/// the actual point of no return -- same ordering `delete_organization`
/// already uses for its own leaf-stores-first cascade. `wipe_repo` is
/// skipped (not an error) when this deployment has no Postgres configured
/// -- nothing to wipe in that case.
///
/// `wipe_repo` calls `.block_on()` on `PostgresGraphStore`'s own internally-
/// owned `Runtime` -- doing that directly from this `async fn` panics with
/// "Cannot start a runtime from within a runtime" (a real past incident,
/// see that gotcha), so it's wrapped in `spawn_blocking` here, same as
/// every other call site in this codebase that touches `pg_store`.
async fn delete_repo(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match resolve_tenant(&user, q.tenant.as_deref()) {
        Ok(t) => t,
        Err(e) => return e,
    };
    if let Err(e) = require_session_capability(&state, &user, &tenant, agentops_teams::CAP_REPOS_CONNECT) {
        return e;
    }

    let exists = { state.store.lock().unwrap().get_connection(&tenant, &id).ok().flatten().is_some() };
    if !exists {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "no such connection for this tenant" })));
    }

    if let Some(pg) = state.pg_store.clone() {
        // `id` is a confirmed connection id (checked just above), so its
        // checkout path -- and the repo name derived from it -- is exactly
        // what `resolve_connection_path` would have produced.
        let (dir, tenant_for_blocking, id_for_blocking) = (state.repo_checkouts_dir.clone(), tenant.clone(), id.clone());
        let wipe_result = tokio::task::spawn_blocking(move || indexing::wipe_connection_graph(&pg, &dir, &tenant_for_blocking, &id_for_blocking)).await;
        if let Ok(Err(e)) = wipe_result {
            eprintln!("delete_repo: failed to wipe graph data for {tenant}/{id}: {e} -- continuing to delete the connection row anyway");
        }
    }
    indexing::remove_connection_notes(&state.repo_checkouts_dir, &tenant, &id);

    let store = state.store.lock().unwrap();
    match store.delete_connection(&tenant, &id) {
        Ok(_) => (StatusCode::NO_CONTENT, Json(json!({}))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

#[derive(Debug, Deserialize)]
struct AttachSshRequest {
    #[serde(default)]
    tenant: Option<String>,
    repo_url: String,
}

/// `POST /repos/{id}/attach-ssh` -- completes a `Discovered` connection (a
/// true local-only placeholder, or a real-but-unauthenticated repo
/// `register_repo` already found) with a real SSH deploy-key remote, in
/// place, same id. See `ConnectionStore::attach_ssh_remote` for the
/// eligibility guard and `register_repo`-style dedup check.
async fn attach_ssh(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Json(req): Json<AttachSshRequest>) -> (StatusCode, Json<Value>) {
    let tenant = match resolve_tenant(&user, req.tenant.as_deref()) {
        Ok(t) => t,
        Err(e) => return e,
    };
    if let Err(e) = require_session_capability(&state, &user, &tenant, agentops_teams::CAP_REPOS_CONNECT) {
        return e;
    }

    let keypair = match agentops_repo_access::generate_deploy_keypair_for_repo(state.secrets.as_ref(), &tenant, &id) {
        Ok(k) => k,
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("generating deploy key: {e}") }))),
    };

    let store = state.store.lock().unwrap();
    match store.attach_ssh_remote(&tenant, &id, &req.repo_url, &keypair) {
        Ok(connection) => (
            StatusCode::OK,
            Json(json!({
                "connection": ConnectionView::from(connection),
                "instructions": "Add public_key_openssh as a read-only Deploy Key on the repo, then POST /repos/{id}/verify?tenant=... to confirm it works.",
            })),
        ),
        Err(e) => (StatusCode::CONFLICT, Json(json!({ "error": e.to_string() }))),
    }
}

#[derive(Debug, Deserialize)]
struct AttachGithubAppRequest {
    #[serde(default)]
    tenant: Option<String>,
    installation_id: String,
    full_name: String,
}

/// `POST /repos/{id}/attach-github-app` -- same as `attach_ssh` but for the
/// GitHub App method. `"webhook_autoreindex": true` is always included on
/// success -- an upgraded connection keeps its original `id`, which won't
/// match what the webhook push handler's primary lookup derives from
/// `full_name.replace('/', "--")`, but `github_webhook_handler` falls back
/// to a `repo_url`-based lookup (scoped to `GitHubApp`-method connections)
/// for exactly this case, so automatic push-triggered reindexing still
/// works for an upgraded connection, same as a freshly-created one.
async fn attach_github_app(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Json(req): Json<AttachGithubAppRequest>) -> (StatusCode, Json<Value>) {
    let tenant = match resolve_tenant(&user, req.tenant.as_deref()) {
        Ok(t) => t,
        Err(e) => return e,
    };
    if let Err(e) = require_session_capability(&state, &user, &tenant, agentops_teams::CAP_REPOS_CONNECT) {
        return e;
    }

    let owns_installation = { state.indexing.lock().unwrap().get_installation(&tenant, &req.installation_id) };
    match owns_installation {
        Ok(Some(_)) => {}
        Ok(None) => return (StatusCode::NOT_FOUND, Json(json!({ "error": "no such installation for this tenant" }))),
        Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }

    let repo_url = format!("https://github.com/{}.git", req.full_name);
    let store = state.store.lock().unwrap();
    match store.attach_github_app_remote(&tenant, &id, &repo_url, &req.installation_id) {
        Ok(connection) => (
            StatusCode::OK,
            Json(json!({
                "connection": ConnectionView::from(connection),
                "webhook_autoreindex": true,
                "webhook_autoreindex_reason": "this connection kept its original id when it was upgraded, which doesn't match the id GitHub webhooks derive from the repo's owner/name -- the webhook handler falls back to a repo_url lookup for exactly this case, so pushes still auto-reindex.",
            })),
        ),
        Err(e) => (StatusCode::CONFLICT, Json(json!({ "error": e.to_string() }))),
    }
}

/// Mints a `state` token (see `github_app_routes::install_state`) and
/// embeds it in the returned install URL -- this is the one point in the
/// whole install/callback handoff where a live session still exists, so
/// it's also the one point `CAP_REPOS_CONNECT` gets checked; the callback
/// itself (a different origin, reached only after a full round trip
/// through github.com) trusts the token instead of re-resolving a session.
async fn github_app_install_url(State(state): State<AppState>, user: Option<axum::Extension<User>>, Query(q): Query<TenantQuery>) -> (StatusCode, Json<Value>) {
    let Some(slug) = &state.github_app_slug else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "no GitHub App is configured for this deployment (AGENTOPS_GITHUB_APP_SLUG not set)" })));
    };
    let Some(secret) = &state.install_state_secret else {
        return (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": "AGENTOPS_GITHUB_INSTALL_STATE_SECRET not set for this deployment" })));
    };
    let tenant = match resolve_tenant(&user, q.tenant.as_deref()) {
        Ok(t) => t,
        Err(e) => return e,
    };
    if let Err(e) = require_session_capability(&state, &user, &tenant, agentops_teams::CAP_REPOS_CONNECT) {
        return e;
    }
    // 10 minutes -- long enough to cover a real install click-through on
    // github.com, short enough that a leaked/logged URL isn't a standing
    // credential.
    let state_token = github_app_routes::install_state::mint(secret, &tenant, 600);
    let install_url = format!("{}?state={state_token}", agentops_github_app::install_url(slug));
    (StatusCode::OK, Json(json!({ "install_url": install_url })))
}

/// `503 Service Unavailable` — this deployment simply doesn't have Qdrant
/// configured.
fn search_not_configured() -> (StatusCode, Json<Value>) {
    (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "error": "semantic search is not configured for this deployment (AGENTOPS_QDRANT_URL not set)" })))
}

/// `GET /tools` — reuses `agentops-heavy-mcp`'s tool table directly (one
/// implementation, two transports, same pattern `agentops-api`/
/// `docbrain-api` already use for their own `/tools`), closing the gap
/// where this crate's REST doc-search/index handlers used to reimplement
/// logic in parallel with the MCP tool of the same purpose.
async fn heavy_tools_list_handler() -> Json<Value> {
    Json(json!({ "tools": agentops_heavy_mcp::list_tools() }))
}

/// `POST /tools/{name}` — same 503 posture as `/search*`/`/docs/search*`
/// when Qdrant isn't configured, since every tool in this table needs the
/// same `SemanticIndex`.
async fn heavy_tools_call_handler(State(state): State<AppState>, AxumPath(name): AxumPath<String>, body: Option<Json<Value>>) -> (StatusCode, Json<Value>) {
    let Some(search_index) = &state.search_index else { return search_not_configured() };
    let empty = json!({});
    let args = body.map(|Json(v)| v).unwrap_or(empty);
    let mut index = search_index.lock().await;
    let result = agentops_heavy_mcp::call_tool(&mut index, &name, &args).await;
    (StatusCode::OK, Json(serde_json::to_value(result).unwrap()))
}

#[derive(Debug, Deserialize)]
struct SearchIndexRequest {
    path: String,
}

/// Embeds and indexes every Symbol/Gotcha/Decision node from a scanned
/// repo's graph store — call this after `agentops install`, before
/// `/search` will return anything useful for that repo.
async fn search_index_handler(State(state): State<AppState>, Json(req): Json<SearchIndexRequest>) -> (StatusCode, Json<Value>) {
    let Some(search_index) = &state.search_index else { return search_not_configured() };

    // Collecting items is synchronous and fully finishes — including
    // dropping `store` — before the `.await` below. `&dyn GraphStore` isn't
    // provably `Sync` (SQLite connections aren't), so it must never be held
    // across an await; see collect_index_items's doc comment.
    let items = {
        let repo_path = std::path::Path::new(&req.path);
        let db_path = repo_path.join(".context").join("graph.db");
        let store = match agentops_graph::SqliteGraphStore::open(&db_path) {
            Ok(s) => s,
            Err(e) => return (StatusCode::NOT_FOUND, Json(json!({ "error": format!("opening graph store at {}: {e}", db_path.display()) }))),
        };
        // Must be the canonicalized repo name (what nodes are actually
        // stored under), not the raw request path — see repo_name's doc
        // comment; a real bug caught via live testing against this repo.
        let repo = agentops_heavy_embeddings::repo_name(repo_path);
        match agentops_heavy_embeddings::collect_index_items(&store, &repo) {
            Ok(items) => items,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        }
    };

    let mut index = search_index.lock().await;
    match index.index_items(&items).await {
        Ok(count) => (StatusCode::OK, Json(json!({ "indexed": count }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

#[derive(Debug, Deserialize)]
struct SearchQuery {
    path: String,
    q: String,
    #[serde(default = "default_top_k")]
    top_k: u64,
}

fn default_top_k() -> u64 {
    5
}

/// Real semantic search — ranks by meaning, not keyword overlap. Requires
/// `/search/index` to have been run for `path` at least once first.
async fn search_query_handler(State(state): State<AppState>, Query(q): Query<SearchQuery>) -> (StatusCode, Json<Value>) {
    let Some(search_index) = &state.search_index else { return search_not_configured() };

    let mut index = search_index.lock().await;
    // Must match the same repo_name value indexing used — see
    // search_index_handler's comment.
    let repo = agentops_heavy_embeddings::repo_name(std::path::Path::new(&q.path));
    match index.search(&q.q, q.top_k, Some(&repo)).await {
        Ok(hits) => {
            let results: Vec<Value> = hits
                .into_iter()
                .map(|h| json!({ "id": h.id, "score": h.score, "kind": h.kind, "name": h.name, "path": h.path, "text": h.text }))
                .collect();
            (StatusCode::OK, Json(json!({ "results": results })))
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

#[derive(Debug, Deserialize)]
struct DocsIndexRequest {
    slug: String,
    org: Option<String>,
}

/// Embeds and indexes every doc node docbrain has for `slug` (across all its
/// scraped versions), so `/docs/search` has something to find — the REST
/// equivalent of `agentops-heavy-mcp`'s `index_docs` tool, same underlying
/// `collect_doc_index_items`/shared-collection design (see that crate's doc
/// comment for why docbrain and codebrain content safely share one Qdrant
/// collection and one BGE-M3 model instance). `org` selects which tenant's
/// docbrain SQLite file to read from — see the module doc comment.
async fn docs_search_index_handler(State(state): State<AppState>, Json(req): Json<DocsIndexRequest>) -> (StatusCode, Json<Value>) {
    let Some(search_index) = &state.search_index else { return search_not_configured() };
    let db_path = docbrain_db_path_for_org(&state.docbrain_db_dir, req.org.as_deref());

    // Same discipline as search_index_handler: the store is opened and
    // fully done with — including being dropped — before the `.await`
    // below. It wraps a rusqlite::Connection (!Sync), so a reference to it
    // must never cross an .await.
    let items = {
        let store = match docbrain_graph::SqliteDocbrainStore::open(&db_path) {
            Ok(s) => s,
            Err(e) => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("opening docbrain store at {}: {e}", db_path.display()) }))),
        };
        match agentops_heavy_embeddings::collect_doc_index_items(&store, &req.slug) {
            Ok(items) => items,
            Err(e) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": e.to_string() }))),
        }
    };

    let mut index = search_index.lock().await;
    match index.index_items(&items).await {
        Ok(count) => (StatusCode::OK, Json(json!({ "indexed": count }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

#[derive(Debug, Deserialize)]
struct DocsSearchQuery {
    slug: String,
    q: String,
    #[serde(default = "default_top_k")]
    top_k: u64,
}

/// Semantic search scoped to docbrain doc content only — `search_scoped`'s
/// `kind: "doc"` filter is what keeps this from ever surfacing a codebrain
/// symbol/gotcha/decision result, even from the same shared collection.
/// No `org` parameter here, matching `main`: Qdrant filters by `repo`/`kind`,
/// not tenant, so tenant isolation for docbrain content is enforced at
/// index time instead (see the module doc comment's flagged limitation) —
/// `docs_search_index_handler` only ever reads doc nodes from the indexing
/// caller's own tenant's docbrain file in the first place, so nothing a
/// different tenant couldn't already see gets into the shared index.
async fn docs_search_query_handler(State(state): State<AppState>, Query(q): Query<DocsSearchQuery>) -> (StatusCode, Json<Value>) {
    let Some(search_index) = &state.search_index else { return search_not_configured() };

    let mut index = search_index.lock().await;
    match index.search_scoped(&q.q, q.top_k, Some(&q.slug), Some("doc")).await {
        Ok(hits) => {
            let results: Vec<Value> = hits
                .into_iter()
                .map(|h| json!({ "id": h.id, "score": h.score, "slug": h.repo, "topic": h.name, "version": h.path, "text": h.text }))
                .collect();
            (StatusCode::OK, Json(json!({ "results": results })))
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentops_graph::GraphStore as _;
    use agentops_repo_access::secrets::EnvSecretsProvider;
    use docbrain_graph::DocbrainStore as _;
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use std::path::PathBuf;
    use tower::ServiceExt;

    fn test_state() -> (ConnectionStore, Arc<dyn SecretsProvider + Send + Sync>) {
        let store = ConnectionStore::open_in_memory().unwrap();
        let secrets: Arc<dyn SecretsProvider + Send + Sync> = Arc::new(EnvSecretsProvider::from_hex(&"22".repeat(32)).unwrap());
        (store, secrets)
    }

    fn test_indexing_store() -> agentops_repo_access::indexing_store::IndexingStore {
        agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap()
    }

    async fn body_json(response: axum::response::Response) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    /// Locks in the deprecation: an empty vault must produce a clear error
    /// naming `POST /integrations/linear`, never silently fall back to
    /// `AGENTOPS_LINEAR_API_KEY` even if that env var happens to be set in
    /// the test process's own environment.
    #[test]
    fn resolve_linear_config_never_falls_back_to_the_env_var() {
        std::env::set_var("AGENTOPS_LINEAR_API_KEY", "lin_api_should_never_be_read");
        let credentials = agentops_integrations::CredentialStore::open_in_memory().unwrap();
        let secrets: Arc<dyn SecretsProvider + Send + Sync> = Arc::new(EnvSecretsProvider::from_hex(&"22".repeat(32)).unwrap());

        let err = resolve_linear_config(&credentials, secrets.as_ref(), "default").unwrap_err();
        assert!(err.to_string().contains("POST /integrations/linear"), "{err}");

        std::env::remove_var("AGENTOPS_LINEAR_API_KEY");
    }

    #[test]
    fn resolve_linear_config_reads_the_vault_once_a_credential_is_stored() {
        let credentials = agentops_integrations::CredentialStore::open_in_memory().unwrap();
        let secrets: Arc<dyn SecretsProvider + Send + Sync> = Arc::new(EnvSecretsProvider::from_hex(&"22".repeat(32)).unwrap());
        credentials
            .store_credential(secrets.as_ref(), "default", agentops_integrations::NewCredential { provider: "linear", auth_type: agentops_integrations::AuthType::ApiKey, secret: "lin_api_from_vault", refresh_token: None, expires_at: None })
            .unwrap();

        let config = resolve_linear_config(&credentials, secrets.as_ref(), "default").unwrap();
        assert_eq!(config.api_key, "lin_api_from_vault");
    }

    #[test]
    fn resolve_firecrawl_key_returns_none_rather_than_erroring_when_nothing_is_stored() {
        let credentials = agentops_integrations::CredentialStore::open_in_memory().unwrap();
        let secrets: Arc<dyn SecretsProvider + Send + Sync> = Arc::new(EnvSecretsProvider::from_hex(&"22".repeat(32)).unwrap());

        let key = resolve_firecrawl_key(&credentials, secrets.as_ref(), "default").unwrap();
        assert_eq!(key, None, "no key stored means no fallback, not an error -- docbrain's scraper must still work");
    }

    #[test]
    fn resolve_firecrawl_key_never_cross_resolves_between_tenants() {
        let credentials = agentops_integrations::CredentialStore::open_in_memory().unwrap();
        let secrets: Arc<dyn SecretsProvider + Send + Sync> = Arc::new(EnvSecretsProvider::from_hex(&"22".repeat(32)).unwrap());
        credentials
            .store_credential(secrets.as_ref(), "tenant-a", agentops_integrations::NewCredential { provider: "firecrawl", auth_type: agentops_integrations::AuthType::ApiKey, secret: "fc-tenant-a-key", refresh_token: None, expires_at: None })
            .unwrap();

        assert_eq!(resolve_firecrawl_key(&credentials, secrets.as_ref(), "tenant-a").unwrap(), Some("fc-tenant-a-key".to_string()));
        assert_eq!(resolve_firecrawl_key(&credentials, secrets.as_ref(), "tenant-b").unwrap(), None, "tenant-b stored nothing and must never see tenant-a's key");
    }

    #[test]
    fn the_class_judge_prefers_anthropic_then_groq_then_nothing() {
        let credentials = agentops_integrations::CredentialStore::open_in_memory().unwrap();
        let secrets: Arc<dyn SecretsProvider + Send + Sync> = Arc::new(EnvSecretsProvider::from_hex(&"33".repeat(32)).unwrap());
        let store = |tenant: &str, provider: &str, secret: &str| credentials.store_credential(secrets.as_ref(), tenant, agentops_integrations::NewCredential { provider, auth_type: agentops_integrations::AuthType::ApiKey, secret, refresh_token: None, expires_at: None }).unwrap();
        assert!(resolve_judge_config(&credentials, secrets.as_ref(), "tenant-a").is_none(), "no key: the title words judge");
        store("tenant-a", "groq", "gsk-a");
        let groq = resolve_judge_config(&credentials, secrets.as_ref(), "tenant-a").unwrap();
        assert_eq!((groq.provider.name(), groq.api_url.as_str(), groq.api_key.as_str()), ("groq", agentops_llm::GROQ_API_URL, "gsk-a"));
        store("tenant-a", "anthropic", "sk-a");
        assert_eq!(resolve_judge_config(&credentials, secrets.as_ref(), "tenant-a").unwrap().provider.name(), "anthropic");
        assert!(resolve_judge_config(&credentials, secrets.as_ref(), "tenant-b").is_none(), "never another tenant's key");
    }

    #[test]
    fn resolve_anthropic_config_never_falls_back_to_the_env_var() {
        std::env::set_var("AGENTOPS_ANTHROPIC_API_KEY", "sk-should-never-be-read");
        let credentials = agentops_integrations::CredentialStore::open_in_memory().unwrap();
        let secrets: Arc<dyn SecretsProvider + Send + Sync> = Arc::new(EnvSecretsProvider::from_hex(&"22".repeat(32)).unwrap());

        let err = resolve_anthropic_config(&credentials, secrets.as_ref(), "default").unwrap_err();
        assert!(err.to_string().contains("POST /integrations/anthropic"), "{err}");

        std::env::remove_var("AGENTOPS_ANTHROPIC_API_KEY");
    }

    #[tokio::test]
    async fn health_check_ok() {
        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None).merge(health_router());
        let resp = app.oneshot(Request::builder().uri("/health").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    fn signup(accounts: &agentops_accounts::AccountStore, email: &str) -> (User, String) {
        accounts.signup(agentops_accounts::NewAccount { email, password: "correct horse battery staple", first_name: "Ada", last_name: "Lovelace" }).unwrap()
    }

    #[tokio::test]
    async fn api_key_path_is_unaffected_when_no_session_store_is_configured_and_still_requires_a_body_tenant() {
        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);
        let req = Request::builder()
            .method("POST")
            .uri("/repos/connect")
            .header("content-type", "application/json")
            .body(Body::from(json!({"repo_id": "widgets", "repo_url": "git@github.com:acme/widgets.git"}).to_string()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST, "no session and no body tenant -- must not silently pick a tenant");
    }

    #[tokio::test]
    async fn session_authed_list_repos_ignores_a_spoofed_tenant_query_param() {
        let (store, secrets) = test_state();
        // A connection that belongs to a *different* tenant, seeded
        // directly on the store before it's handed to the router.
        {
            let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), "other-tenant", "other-repo").unwrap();
            store.create_ssh_connection("other-tenant", "other-repo", "git@github.com:other/other.git", &keypair).unwrap();
        }

        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (user, token) = signup(&accounts, "dev@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&user.tenant, user.id, "admin").unwrap();
        {
            let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), &user.tenant, "own-repo").unwrap();
            store.create_ssh_connection(&user.tenant, "own-repo", "git@github.com:acme/own.git", &keypair).unwrap();
        }

        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), test_indexing_store(), std::env::temp_dir(), None);

        let spoofed = Request::builder().uri("/repos?tenant=other-tenant").header("authorization", format!("Bearer {token}")).body(Body::empty()).unwrap();
        let resp = app.oneshot(spoofed).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let connections = body["connections"].as_array().unwrap();
        assert_eq!(connections.len(), 1, "must only ever see the session's own tenant's repos, regardless of the query param");
        assert_eq!(connections[0]["repo_url"], "git@github.com:acme/own.git");
    }

    /// Regression test for a real bug caught via live testing: a brand-new
    /// signup who has never touched `/team/*` has no membership row yet,
    /// A personal API key (`create_user_api_key`, the ones `agentops
    /// connect --remote` uses) must behave exactly like that same user's
    /// session on `/repos*` -- this is what lets the CLI's remote flow
    /// call `GET /repos` to auto-match a connection without ever needing
    /// a session cookie, while still being properly tenant-scoped rather
    /// than falling through to the unscoped instance-wide key.
    #[tokio::test]
    async fn a_personal_api_key_behaves_like_that_users_session_on_repos() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (user, _) = signup(&accounts, "dev@example.com");
        let (_, raw_key) = accounts.create_user_api_key(user.id, "Laptop").unwrap();
        {
            let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), &user.tenant, "widgets").unwrap();
            store.create_ssh_connection(&user.tenant, "widgets", "git@github.com:acme/widgets.git", &keypair).unwrap();
        }
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), test_indexing_store(), std::env::temp_dir(), None);

        let resp = app.oneshot(Request::builder().uri("/repos").header("authorization", format!("Bearer {raw_key}")).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["connections"].as_array().unwrap().len(), 1, "no ?tenant= query param needed -- resolved from the key, like a session");
        assert_eq!(body["connections"][0]["repo_url"], "git@github.com:acme/widgets.git");
    }

    /// so `has_capability` (correctly, in isolation) fails closed --
    /// without `require_session_capability` also running
    /// `teams.ensure_membership` first, such a user was universally 403'd
    /// from every session-authed `/repos/*` route, since only `/team/*`
    /// handlers used to run that backfill.
    #[tokio::test]
    async fn a_brand_new_signup_who_never_touched_team_management_can_still_use_repos() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (_, token) = signup(&accounts, "fresh@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), test_indexing_store(), std::env::temp_dir(), None);

        let list = app.clone().oneshot(Request::builder().uri("/repos").header("authorization", format!("Bearer {token}")).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(list.status(), StatusCode::OK);
        assert_eq!(body_json(list).await["can_connect"], true, "a brand-new user's first touch backfills them as admin, same as /team/*");

        let connect = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/repos/connect")
                    .header("authorization", format!("Bearer {token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"repo_id": "widgets", "repo_url": "git@github.com:acme/widgets.git"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(connect.status(), StatusCode::CREATED);
    }

    #[tokio::test]
    async fn get_repos_reports_can_connect_based_on_the_callers_capability() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (admin, admin_token) = signup(&accounts, "admin@example.com");
        let (viewer, viewer_token) = signup(&accounts, "viewer@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&admin.tenant, admin.id, "admin").unwrap();
        teams.add_member(&admin.tenant, viewer.id, "viewer").unwrap();
        accounts.switch_tenant(viewer.id, &admin.tenant).unwrap();

        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), test_indexing_store(), std::env::temp_dir(), None);

        let admin_view = app.clone().oneshot(Request::builder().uri("/repos").header("authorization", format!("Bearer {admin_token}")).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(body_json(admin_view).await["can_connect"], true);

        let viewer_view = app.oneshot(Request::builder().uri("/repos").header("authorization", format!("Bearer {viewer_token}")).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(body_json(viewer_view).await["can_connect"], false);
    }

    #[tokio::test]
    async fn session_authed_connect_requires_the_repos_connect_capability() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (admin, admin_token) = signup(&accounts, "admin@example.com");
        let (viewer, viewer_token) = signup(&accounts, "viewer@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&admin.tenant, admin.id, "admin").unwrap();
        teams.add_member(&admin.tenant, viewer.id, "viewer").unwrap();
        accounts.switch_tenant(viewer.id, &admin.tenant).unwrap();

        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), test_indexing_store(), std::env::temp_dir(), None);

        let forbidden = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/repos/connect")
                    .header("authorization", format!("Bearer {viewer_token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"repo_id": "widgets", "repo_url": "git@github.com:acme/widgets.git"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(forbidden.status(), StatusCode::FORBIDDEN, "a viewer lacks repos.connect");

        let allowed = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/repos/connect")
                    .header("authorization", format!("Bearer {admin_token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(json!({"repo_id": "widgets", "repo_url": "git@github.com:acme/widgets.git"}).to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(allowed.status(), StatusCode::CREATED, "an admin has repos.connect");
    }

    #[tokio::test]
    async fn session_authed_list_repos_filters_out_a_repo_with_an_explicit_no_access_override() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (admin, admin_token) = signup(&accounts, "admin@example.com");
        let (dev, dev_token) = signup(&accounts, "dev@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&admin.tenant, admin.id, "admin").unwrap();
        teams.add_member(&admin.tenant, dev.id, "member").unwrap();
        accounts.switch_tenant(dev.id, &admin.tenant).unwrap();
        {
            let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), &admin.tenant, "widgets").unwrap();
            store.create_ssh_connection(&admin.tenant, "widgets", "git@github.com:acme/widgets.git", &keypair).unwrap();
        }
        // `dev` has `repos.view` (a member does by default) but is
        // explicitly denied access to this specific repo.
        teams.set_repo_override(&admin.tenant, dev.id, "widgets", false).unwrap();

        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), test_indexing_store(), std::env::temp_dir(), None);

        let admin_view = app.clone().oneshot(Request::builder().uri("/repos").header("authorization", format!("Bearer {admin_token}")).body(Body::empty()).unwrap()).await.unwrap();
        let body = body_json(admin_view).await;
        assert_eq!(body["connections"].as_array().unwrap().len(), 1, "admin can see it");

        let dev_view = app.oneshot(Request::builder().uri("/repos").header("authorization", format!("Bearer {dev_token}")).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(dev_view.status(), StatusCode::OK, "dev has repos.view, so the request itself succeeds");
        let body = body_json(dev_view).await;
        assert_eq!(body["connections"].as_array().unwrap().len(), 0, "the override-denied repo is omitted from the response entirely, not just hidden client-side");
    }

    #[tokio::test]
    async fn connect_then_list_round_trips_over_http() {
        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);

        let connect_req = Request::builder()
            .method("POST")
            .uri("/repos/connect")
            .header("content-type", "application/json")
            .body(Body::from(json!({"tenant": "acme", "repo_id": "widgets", "repo_url": "git@github.com:acme/widgets.git"}).to_string()))
            .unwrap();
        let resp = app.clone().oneshot(connect_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp).await;
        let public_key = body["connection"]["public_key_openssh"].as_str().unwrap();
        assert!(public_key.starts_with("ssh-ed25519"));
        assert_eq!(body["connection"]["status"], "pending");
        // The encrypted private key must never appear anywhere in the response.
        assert!(!body.to_string().contains("PRIVATE KEY"));

        let list_req = Request::builder().uri("/repos?tenant=acme").body(Body::empty()).unwrap();
        let resp = app.oneshot(list_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let connections = body["connections"].as_array().unwrap();
        assert_eq!(connections.len(), 1);
        assert_eq!(connections[0]["repo_url"], "git@github.com:acme/widgets.git");
    }

    #[tokio::test]
    async fn list_never_leaks_across_tenants() {
        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);

        for (tenant, repo_id, url) in [("acme", "w", "url-a"), ("globex", "g", "url-b")] {
            let req = Request::builder()
                .method("POST")
                .uri("/repos/connect")
                .header("content-type", "application/json")
                .body(Body::from(json!({"tenant": tenant, "repo_id": repo_id, "repo_url": url}).to_string()))
                .unwrap();
            app.clone().oneshot(req).await.unwrap();
        }

        let resp = app.oneshot(Request::builder().uri("/repos?tenant=acme").body(Body::empty()).unwrap()).await.unwrap();
        let body = body_json(resp).await;
        let connections = body["connections"].as_array().unwrap();
        assert_eq!(connections.len(), 1);
        assert_eq!(connections[0]["repo_url"], "url-a");
    }

    #[tokio::test]
    async fn regenerate_key_issues_a_fresh_keypair_and_resets_status_to_pending() {
        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);

        let connect_req = Request::builder()
            .method("POST")
            .uri("/repos/connect")
            .header("content-type", "application/json")
            .body(Body::from(json!({"tenant": "acme", "repo_id": "widgets", "repo_url": "ssh://git@127.0.0.1:1/nonexistent.git"}).to_string()))
            .unwrap();
        let resp = app.clone().oneshot(connect_req).await.unwrap();
        let original = body_json(resp).await;
        let original_key = original["connection"]["public_key_openssh"].as_str().unwrap().to_string();

        let regen_req = Request::builder().method("POST").uri("/repos/widgets/regenerate-key?tenant=acme").body(Body::empty()).unwrap();
        let resp = app.oneshot(regen_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let new_key = body["connection"]["public_key_openssh"].as_str().unwrap();
        assert_ne!(new_key, original_key, "regenerating must issue a genuinely fresh keypair, not echo the old one");
        assert_eq!(body["connection"]["status"], "pending", "a regenerated key resets the connection to pending, mirroring a brand-new connect");
    }

    /// Drives the real async `DELETE /repos/{id}` handler end-to-end (not
    /// just `ConnectionStore::delete_connection` in isolation) -- this is
    /// the test that would catch the "Cannot start a runtime from within a
    /// runtime" class of panic if the `spawn_blocking` wrapping around
    /// `wipe_repo` were ever removed or done wrong. No `AGENTOPS_DATABASE_URL`
    /// in the test environment, so `pg_store` is `None` here and the wipe
    /// step is skipped -- this test covers the connection-row deletion and
    /// the handler not panicking; a live Postgres-backed deployment is what
    /// actually exercises the `spawn_blocking(wipe_repo)` call itself.
    #[tokio::test]
    async fn delete_repo_removes_the_connection_and_returns_no_content() {
        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);

        let connect_req = Request::builder()
            .method("POST")
            .uri("/repos/connect")
            .header("content-type", "application/json")
            .body(Body::from(json!({"tenant": "acme", "repo_id": "widgets", "repo_url": "git@github.com:acme/widgets.git"}).to_string()))
            .unwrap();
        app.clone().oneshot(connect_req).await.unwrap();

        let delete_req = Request::builder().method("DELETE").uri("/repos/widgets?tenant=acme").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(delete_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NO_CONTENT);

        let list_req = Request::builder().method("GET").uri("/repos?tenant=acme").body(Body::empty()).unwrap();
        let resp = app.oneshot(list_req).await.unwrap();
        let body = body_json(resp).await;
        assert!(body["connections"].as_array().unwrap().is_empty(), "the deleted connection must not still be listed: {body:?}");
    }

    #[tokio::test]
    async fn delete_repo_404s_for_a_connection_that_never_existed() {
        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);

        let delete_req = Request::builder().method("DELETE").uri("/repos/does-not-exist?tenant=acme").body(Body::empty()).unwrap();
        let resp = app.oneshot(delete_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn attach_ssh_turns_a_local_only_connection_into_a_real_one_preserving_its_id() {
        let (store, secrets) = test_state();
        // Same shape `register_repo`'s local_id path produces --
        // `create_discovered_connection` directly, since the store is owned
        // here before `build_router` takes it, no need to round-trip
        // through the MCP tool's auth-token plumbing just to seed this.
        store.create_discovered_connection("acme", "job-hunter", "local:job-hunter", None).unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);

        let attach_req = Request::builder()
            .method("POST")
            .uri("/repos/job-hunter/attach-ssh")
            .header("content-type", "application/json")
            .body(Body::from(json!({"tenant": "acme", "repo_url": "git@github.com:acme/job-hunter.git"}).to_string()))
            .unwrap();
        let resp = app.oneshot(attach_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["connection"]["id"], "job-hunter", "attaching a remote must preserve the original connection id");
        assert_eq!(body["connection"]["method"], "ssh");
        assert_eq!(body["connection"]["repo_url"], "git@github.com:acme/job-hunter.git");
    }

    #[tokio::test]
    async fn attach_ssh_409s_against_an_already_real_connection() {
        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);

        let connect_req = Request::builder()
            .method("POST")
            .uri("/repos/connect")
            .header("content-type", "application/json")
            .body(Body::from(json!({"tenant": "acme", "repo_id": "widgets", "repo_url": "git@github.com:acme/widgets.git"}).to_string()))
            .unwrap();
        app.clone().oneshot(connect_req).await.unwrap();

        let attach_req = Request::builder()
            .method("POST")
            .uri("/repos/widgets/attach-ssh")
            .header("content-type", "application/json")
            .body(Body::from(json!({"tenant": "acme", "repo_url": "git@github.com:acme/widgets.git"}).to_string()))
            .unwrap();
        let resp = app.oneshot(attach_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn attach_github_app_turns_a_local_only_connection_into_active_preserving_its_id() {
        let (store, secrets) = test_state();
        store.create_discovered_connection("acme", "job-hunter", "local:job-hunter", None).unwrap();
        let indexing = test_indexing_store();
        indexing.create_installation("acme", "install-123", "acme-corp", Some("Organization")).unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, indexing, std::env::temp_dir(), None);

        let attach_req = Request::builder()
            .method("POST")
            .uri("/repos/job-hunter/attach-github-app")
            .header("content-type", "application/json")
            .body(Body::from(json!({"tenant": "acme", "installation_id": "install-123", "full_name": "acme/job-hunter"}).to_string()))
            .unwrap();
        let resp = app.oneshot(attach_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["connection"]["id"], "job-hunter", "attaching a remote must preserve the original connection id");
        assert_eq!(body["connection"]["method"], "github_app");
        assert_eq!(body["connection"]["status"], "active");
        assert_eq!(body["connection"]["repo_url"], "https://github.com/acme/job-hunter.git");
        assert_eq!(body["webhook_autoreindex"], true, "the webhook handler's repo_url fallback must cover an upgraded connection's preserved original id");
        assert!(body["webhook_autoreindex_reason"].as_str().unwrap().contains("original id"), "{body:?}");
    }

    #[tokio::test]
    async fn attach_github_app_404s_for_an_installation_the_tenant_doesnt_own() {
        let (store, secrets) = test_state();
        store.create_discovered_connection("acme", "job-hunter", "local:job-hunter", None).unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);

        let attach_req = Request::builder()
            .method("POST")
            .uri("/repos/job-hunter/attach-github-app")
            .header("content-type", "application/json")
            .body(Body::from(json!({"tenant": "acme", "installation_id": "does-not-exist", "full_name": "acme/job-hunter"}).to_string()))
            .unwrap();
        let resp = app.oneshot(attach_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn attach_github_app_409s_against_an_already_real_connection() {
        let (store, secrets) = test_state();
        let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), "acme", "job-hunter").unwrap();
        store.create_ssh_connection("acme", "job-hunter", "git@github.com:acme/job-hunter.git", &keypair).unwrap();
        let indexing = test_indexing_store();
        indexing.create_installation("acme", "install-123", "acme-corp", Some("Organization")).unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, indexing, std::env::temp_dir(), None);

        let attach_req = Request::builder()
            .method("POST")
            .uri("/repos/job-hunter/attach-github-app")
            .header("content-type", "application/json")
            .body(Body::from(json!({"tenant": "acme", "installation_id": "install-123", "full_name": "acme/job-hunter"}).to_string()))
            .unwrap();
        let resp = app.oneshot(attach_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CONFLICT);
    }

    #[tokio::test]
    async fn connect_from_installation_flags_a_matching_stale_local_only_stub_without_auto_attaching() {
        let (store, secrets) = test_state();
        store.create_discovered_connection("acme", "job-hunter-uuid1", "local:job-hunter-uuid1", Some("job-hunter")).unwrap();
        let indexing = test_indexing_store();
        indexing.create_installation("acme", "install-123", "acme-corp", Some("Organization")).unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, indexing, std::env::temp_dir(), None);

        let req = Request::builder()
            .method("POST")
            .uri("/repos/github-app/installations/install-123/connect")
            .header("content-type", "application/json")
            .body(Body::from(json!({"tenant": "acme", "repo_full_names": ["acme-corp/job-hunter"]}).to_string()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp).await;
        let entry = &body["connections"][0];
        // A brand-new connection must still be created -- the matching
        // stub is a suggestion to review, never an automatic merge.
        assert_ne!(entry["connection"]["id"], "job-hunter-uuid1", "must not silently attach to the stale stub");
        assert_eq!(entry["connection"]["id"], "acme-corp--job-hunter");
        let suggested = entry["suggested_merge"].as_array().expect("a name match must be surfaced as suggested_merge");
        assert_eq!(suggested.len(), 1);
        assert_eq!(suggested[0]["stale_connection_id"], "job-hunter-uuid1");
        assert_eq!(suggested[0]["stale_connection_name"], "job-hunter");
    }

    #[tokio::test]
    async fn connect_from_installation_surfaces_every_match_when_multiple_stale_stubs_share_a_name() {
        let (store, secrets) = test_state();
        store.create_discovered_connection("acme", "job-hunter-uuid1", "local:job-hunter-uuid1", Some("job-hunter")).unwrap();
        store.create_discovered_connection("acme", "job-hunter-uuid2", "local:job-hunter-uuid2", Some("job-hunter")).unwrap();
        let indexing = test_indexing_store();
        indexing.create_installation("acme", "install-123", "acme-corp", Some("Organization")).unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, indexing, std::env::temp_dir(), None);

        let req = Request::builder()
            .method("POST")
            .uri("/repos/github-app/installations/install-123/connect")
            .header("content-type", "application/json")
            .body(Body::from(json!({"tenant": "acme", "repo_full_names": ["acme-corp/job-hunter"]}).to_string()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp).await;
        let entry = &body["connections"][0];
        assert_eq!(entry["connection"]["id"], "acme-corp--job-hunter");
        let suggested = entry["suggested_merge"].as_array().expect("ambiguous name matches must still be surfaced, not silently dropped");
        assert_eq!(suggested.len(), 2, "both stale stubs must be listed -- the endpoint must never guess which one is right: {suggested:?}");
        let stale_ids: std::collections::HashSet<&str> = suggested.iter().map(|m| m["stale_connection_id"].as_str().unwrap()).collect();
        assert_eq!(stale_ids, std::collections::HashSet::from(["job-hunter-uuid1", "job-hunter-uuid2"]));
    }

    #[tokio::test]
    async fn connect_from_installation_omits_suggested_merge_when_no_name_matches() {
        let (store, secrets) = test_state();
        let indexing = test_indexing_store();
        indexing.create_installation("acme", "install-123", "acme-corp", Some("Organization")).unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, indexing, std::env::temp_dir(), None);

        let req = Request::builder()
            .method("POST")
            .uri("/repos/github-app/installations/install-123/connect")
            .header("content-type", "application/json")
            .body(Body::from(json!({"tenant": "acme", "repo_full_names": ["acme-corp/widgets"]}).to_string()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
        let body = body_json(resp).await;
        assert!(body["connections"][0].get("suggested_merge").is_none(), "{body:?}");
    }

    #[tokio::test]
    async fn verify_against_unreachable_host_marks_connection_failed() {
        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);

        let connect_req = Request::builder()
            .method("POST")
            .uri("/repos/connect")
            .header("content-type", "application/json")
            .body(Body::from(json!({"tenant": "acme", "repo_id": "widgets", "repo_url": "ssh://git@127.0.0.1:1/nonexistent.git"}).to_string()))
            .unwrap();
        app.clone().oneshot(connect_req).await.unwrap();

        let verify_req = Request::builder().method("POST").uri("/repos/widgets/verify?tenant=acme").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(verify_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["status"], "failed");

        let list_req = Request::builder().uri("/repos?tenant=acme").body(Body::empty()).unwrap();
        let resp = app.oneshot(list_req).await.unwrap();
        let body = body_json(resp).await;
        assert!(body["connections"][0]["status"].as_str().unwrap().starts_with("failed"));
    }

    /// A real local bare git repo (no SSH server needed -- git treats a
    /// plain filesystem path as a local clone and never invokes
    /// `GIT_SSH_COMMAND` for it), used to drive the full connect -> verify
    /// -> index pipeline end to end against real `git`/`agentops_scanner`/
    /// `agentops_mcp::persist` calls, not mocks.
    fn init_bare_repo_with_one_commit() -> PathBuf {
        let bare = std::env::temp_dir().join(format!("agentops-test-bare-{}", uuid_like()));
        let scratch = std::env::temp_dir().join(format!("agentops-test-scratch-{}", uuid_like()));
        std::process::Command::new("git").args(["init", "--bare", "-q", "-b", "main"]).arg(&bare).status().unwrap();
        std::process::Command::new("git").args(["clone", "-q"]).arg(&bare).arg(&scratch).status().unwrap();
        std::fs::write(scratch.join("README.md"), "# widgets\n").unwrap();
        std::process::Command::new("git").args(["-C"]).arg(&scratch).args(["add", "."]).status().unwrap();
        std::process::Command::new("git").args(["-C"]).arg(&scratch).args(["-c", "user.email=t@t.com", "-c", "user.name=t", "commit", "-q", "-m", "init"]).status().unwrap();
        std::process::Command::new("git").args(["-C"]).arg(&scratch).args(["push", "-q", "origin", "HEAD:refs/heads/main"]).status().unwrap();
        let _ = std::fs::remove_dir_all(&scratch);
        bare
    }

    fn uuid_like() -> String {
        let mut bytes = [0u8; 8];
        getrandom::fill(&mut bytes).unwrap();
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[tokio::test]
    async fn verify_triggers_indexing_and_the_job_reaches_succeeded_over_http() {
        let bare_repo = init_bare_repo_with_one_commit();
        let checkouts_dir = std::env::temp_dir().join(format!("agentops-test-checkouts-{}", uuid_like()));

        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), checkouts_dir.clone(), None);

        let connect_req = Request::builder()
            .method("POST")
            .uri("/repos/connect")
            .header("content-type", "application/json")
            .body(Body::from(json!({"tenant": "acme", "repo_id": "widgets", "repo_url": bare_repo.to_string_lossy()}).to_string()))
            .unwrap();
        let resp = app.clone().oneshot(connect_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);

        let verify_req = Request::builder().method("POST").uri("/repos/widgets/verify?tenant=acme").body(Body::empty()).unwrap();
        let resp = app.clone().oneshot(verify_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let verify_body = body_json(resp).await;
        assert_eq!(verify_body["status"], "active", "{verify_body:#}");
        assert!(verify_body["job_id"].is_string(), "verify must kick off an indexing job, not just flip the connection to active");

        // The job runs on a detached `tokio::spawn`'d task -- poll the real
        // status endpoint (the same way the frontend will) rather than
        // reaching into orchestration internals, which are private to this
        // module.
        let mut final_status = String::new();
        for _ in 0..100 {
            let status_req = Request::builder().uri("/repos/widgets/index/status?tenant=acme").body(Body::empty()).unwrap();
            let resp = app.clone().oneshot(status_req).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = body_json(resp).await;
            final_status = body["job"]["status"].as_str().unwrap().to_string();
            if final_status != "running" {
                if final_status != "succeeded" {
                    panic!("indexing job did not succeed: {}", serde_json::to_string_pretty(&body).unwrap());
                }
                assert_eq!(body["overall_percent"], 100);
                let stages = body["stages"].as_array().unwrap();
                assert_eq!(stages.len(), 9);
                for stage in stages {
                    assert_eq!(stage["status"], "done", "stage {:?} should be done: {stage:?}", stage["stage"]);
                }
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(final_status, "succeeded", "indexing job against a real local repo must reach succeeded");

        let expected_checkout = crate::indexing::checkout_path(&checkouts_dir, "acme", "widgets");
        assert!(expected_checkout.join("README.md").exists(), "the job must actually clone into its checkout dir");
        assert!(expected_checkout.join("repo-map.md").exists(), "the docgen stage must actually write repo-map.md");

        // H6: an archived repo's reindex stops before stage 2, which would
        // delete the checkout to re-clone it.
        let repo = agentops_mcp::repo_name(&expected_checkout);
        agentops_mcp::open_store(&expected_checkout).unwrap().set_repo_lifecycle(&repo, agentops_graph::RepoLifecycle::Archived, None).unwrap();
        let resp = app.clone().oneshot(Request::builder().method("POST").uri("/repos/widgets/index").header("content-type", "application/json").body(Body::from(json!({ "tenant": "acme" }).to_string())).unwrap()).await.unwrap();
        assert!(resp.status().is_success(), "{}", resp.status());
        let mut body = Value::Null;
        for _ in 0..100 {
            let resp = app.clone().oneshot(Request::builder().uri("/repos/widgets/index/status?tenant=acme").body(Body::empty()).unwrap()).await.unwrap();
            body = body_json(resp).await;
            if body["job"]["status"] != "running" {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        assert_eq!(body["job"]["status"], "failed", "{body:#}");
        assert!(body.to_string().contains("is archived"), "the stage says why: {body:#}");
        assert!(expected_checkout.join("README.md").exists(), "the checkout wasn't deleted");

        let _ = std::fs::remove_dir_all(&bare_repo);
        let _ = std::fs::remove_dir_all(&checkouts_dir);
    }

    #[tokio::test]
    async fn install_url_404s_when_no_app_is_configured() {
        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);
        let resp = app.oneshot(Request::builder().uri("/repos/github-app/install-url?tenant=acme").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    #[tokio::test]
    async fn install_url_503s_without_a_state_secret_then_succeeds_with_a_signed_state_token_once_configured() {
        // Both assertions live in one test, run sequentially, rather than
        // two separate #[tokio::test]s racing on the same process-global
        // env var under cargo's default parallel test execution.
        // SAFETY: no other test in this binary reads/writes this env var.
        unsafe { std::env::remove_var("AGENTOPS_GITHUB_INSTALL_STATE_SECRET") };
        {
            let (store, secrets) = test_state();
            let app = build_router(store, secrets, Some("agentops-dev".to_string()), None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);
            let resp = app.oneshot(Request::builder().uri("/repos/github-app/install-url?tenant=acme").body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
        }

        unsafe { std::env::set_var("AGENTOPS_GITHUB_INSTALL_STATE_SECRET", "test-install-state-secret") };
        {
            let (store, secrets) = test_state();
            let app = build_router(store, secrets, Some("agentops-dev".to_string()), None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);
            let resp = app.oneshot(Request::builder().uri("/repos/github-app/install-url?tenant=acme").body(Body::empty()).unwrap()).await.unwrap();
            assert_eq!(resp.status(), StatusCode::OK);
            let body = body_json(resp).await;
            let install_url = body["install_url"].as_str().unwrap();
            assert!(install_url.starts_with("https://github.com/apps/agentops-dev/installations/new?state="), "unexpected install_url: {install_url}");
            let token = install_url.split("state=").nth(1).unwrap();
            assert_eq!(
                github_app_routes::install_state::verify("test-install-state-secret", token),
                Ok(github_app_routes::install_state::InstallState { tenant: "acme".to_string() })
            );
        }
        unsafe { std::env::remove_var("AGENTOPS_GITHUB_INSTALL_STATE_SECRET") };
    }

    #[tokio::test]
    async fn missing_api_key_is_rejected_when_one_is_required() {
        let (store, secrets) = test_state();
        let (_, hash) = agentops_security::api_key::generate_api_key().unwrap();
        let app = build_router(store, secrets, None, Some(hash), None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);
        let resp = app.oneshot(Request::builder().uri("/repos?tenant=acme").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn the_handoff_route_rejects_a_call_without_the_key() {
        let (store, secrets) = test_state();
        let (_, hash) = agentops_security::api_key::generate_api_key().unwrap();
        let app = build_router(store, secrets, None, Some(hash), None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);
        let req = Request::builder().method("POST").uri("/repos/x/sessions/handoff").header("content-type", "application/json").body(Body::from(r#"{"session_id":"s1","to_agent":"codex"}"#)).unwrap();
        assert_eq!(app.oneshot(req).await.unwrap().status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn health_check_bypasses_auth_even_when_a_key_is_required() {
        let (store, secrets) = test_state();
        let (_, hash) = agentops_security::api_key::generate_api_key().unwrap();
        let app = build_router(store, secrets, None, Some(hash), None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None).merge(health_router());
        let resp = app.oneshot(Request::builder().uri("/health").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn search_returns_503_when_not_configured() {
        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);
        let resp = app.oneshot(Request::builder().uri("/search?path=/tmp/x&q=hello").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn tools_list_reuses_the_heavy_mcp_tool_table() {
        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);
        let resp = app.oneshot(Request::builder().uri("/tools").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body: Value = serde_json::from_slice(&resp.into_body().collect().await.unwrap().to_bytes()).unwrap();
        assert_eq!(body["tools"].as_array().unwrap().len(), agentops_heavy_mcp::list_tools().len());
    }

    #[tokio::test]
    async fn tools_call_returns_503_when_not_configured() {
        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);
        let req = Request::builder().method("POST").uri("/tools/semantic_search").header("content-type", "application/json").body(Body::from(json!({}).to_string())).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn search_index_returns_503_when_not_configured() {
        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);
        let req = Request::builder()
            .method("POST")
            .uri("/search/index")
            .header("content-type", "application/json")
            .body(Body::from(json!({"path": "/tmp/x"}).to_string()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn docs_search_returns_503_when_not_configured() {
        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);
        let resp = app.oneshot(Request::builder().uri("/docs/search?slug=next&q=hello").body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    #[tokio::test]
    async fn docs_search_index_returns_503_when_not_configured() {
        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);
        let req = Request::builder()
            .method("POST")
            .uri("/docs/search/index")
            .header("content-type", "application/json")
            .body(Body::from(json!({"slug": "next"}).to_string()))
            .unwrap();
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// Same real-Qdrant/real-BGE-M3 live-test convention as
    /// `search_index_then_query_finds_the_right_symbol_over_http`, for the
    /// docbrain side — and specifically checks the kind isolation guarantee:
    /// indexes both a codebrain symbol and a docbrain doc section with
    /// deliberately overlapping content, then confirms /docs/search only
    /// ever returns the doc. Adapted from main: no TenantContext, docbrain
    /// store lives at the per-tenant path this server itself computes.
    #[tokio::test]
    async fn docs_search_index_then_query_finds_the_right_doc_over_http() {
        let Ok(qdrant_url) = std::env::var("AGENTOPS_TEST_QDRANT_URL") else { return };

        let dir = tempfile::tempdir().unwrap();
        let docbrain_db_dir = dir.path().join("docbrain");
        std::fs::create_dir_all(&docbrain_db_dir).unwrap();
        let docbrain_db_path = docbrain_db_path_for_org(&docbrain_db_dir, None);
        {
            use docbrain_graph::{DocbrainStore, NewDocNode, NodeKind as DocNodeKind};
            let docs_store = docbrain_graph::SqliteDocbrainStore::open(&docbrain_db_path).unwrap();
            docs_store.add_library("next", "Next.js", None, None, Some("https://nextjs.org/docs")).unwrap();
            docs_store
                .upsert_doc_node(
                    "next",
                    NewDocNode {
                        version: "15.1.3",
                        topic: "App Router caching",
                        content: "Use the fetch cache option to control revalidation behavior.",
                        content_hash: "hash1",
                        token_count: 10,
                        embedding: None,
                        kind: DocNodeKind::Prose,
                    },
                )
                .unwrap();
        }

        let index = SemanticIndex::connect(&qdrant_url, "agentops_heavy_api_docs_test").unwrap();
        index.ensure_collection().await.unwrap();
        let search_index = Some(Arc::new(AsyncMutex::new(index)));

        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, search_index, docbrain_db_dir, None, None, test_indexing_store(), std::env::temp_dir(), None);

        let index_req = Request::builder()
            .method("POST")
            .uri("/docs/search/index")
            .header("content-type", "application/json")
            .body(Body::from(json!({"slug": "next"}).to_string()))
            .unwrap();
        let resp = app.clone().oneshot(index_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["indexed"], 1);

        let search_req = Request::builder()
            .uri("/docs/search?slug=next&q=how+do+I+control+fetch+revalidation")
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(search_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let results = body["results"].as_array().unwrap();
        assert_eq!(results.len(), 1, "{body:?}");
        assert_eq!(results[0]["topic"], "App Router caching");
        assert_eq!(results[0]["version"], "15.1.3");
    }

    /// Exercises the full HTTP round trip (not just the library) against a
    /// REAL Qdrant instance and the REAL downloaded BGE-M3 model. Set
    /// AGENTOPS_TEST_QDRANT_URL to run; skipped otherwise, matching
    /// agentops-heavy-embeddings' own live-test convention. This is
    /// specifically the regression test for the `!Send` future bug fixed
    /// alongside this endpoint (a `&dyn GraphStore` held across an
    /// `.await`, which only ever showed up through axum's Handler bound,
    /// not in library-level tests) — it must go through the real router
    /// and a real, indexed repo, or it wouldn't have caught that bug.
    #[tokio::test]
    async fn search_index_then_query_finds_the_right_symbol_over_http() {
        let Ok(qdrant_url) = std::env::var("AGENTOPS_TEST_QDRANT_URL") else { return };

        let dir = tempfile::tempdir().unwrap();
        let repo_path = dir.path().to_string_lossy().to_string();
        let db_path = dir.path().join(".context").join("graph.db");
        // Nodes are stored under the canonicalized repo name, not the raw
        // path — the real bug caught via live testing against this repo
        // itself (search_index_handler now uses repo_name too).
        let repo = agentops_heavy_embeddings::repo_name(dir.path());
        {
            let graph_store = agentops_graph::SqliteGraphStore::open(&db_path).unwrap();
            graph_store
                .add_node(agentops_graph::NewNode {
                    kind: agentops_graph::NodeKind::Gotcha,
                    repo: repo.clone(),
                    path: None,
                    name: Some("ssh-host-key-pinning".into()),
                    container: None,
                    start_line: None,
                    end_line: None,
                    content: Some("Pin the SSH host key so a man-in-the-middle can't intercept the deploy key handshake.".into()),
                })
                .unwrap();
        }

        let index = SemanticIndex::connect(&qdrant_url, "agentops_heavy_api_test").unwrap();
        index.ensure_collection().await.unwrap();
        let search_index = Some(Arc::new(AsyncMutex::new(index)));

        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, search_index, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);

        let index_req = Request::builder()
            .method("POST")
            .uri("/search/index")
            .header("content-type", "application/json")
            .body(Body::from(json!({"path": repo_path}).to_string()))
            .unwrap();
        let resp = app.clone().oneshot(index_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["indexed"], 1);

        let search_req = Request::builder()
            .uri(format!("/search?path={}&q=SSH+connection+security", urlencoding_path(&repo_path)))
            .body(Body::empty())
            .unwrap();
        let resp = app.oneshot(search_req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        let results = body["results"].as_array().unwrap();
        assert_eq!(results.len(), 1, "{body:?}");
        assert_eq!(results[0]["name"], "ssh-host-key-pinning");
    }

    fn urlencoding_path(s: &str) -> String {
        s.replace('/', "%2F")
    }

    fn mcp_request(method: &str, params: Value, id: i64) -> Request<Body> {
        Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .body(Body::from(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string()))
            .unwrap()
    }

    #[tokio::test]
    async fn mcp_rejects_a_request_with_no_credentials() {
        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);
        let resp = app.oneshot(mcp_request("initialize", json!({}), 1)).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn mcp_rejects_the_instance_wide_api_key_since_it_carries_no_tenant() {
        let (store, secrets) = test_state();
        let app = build_router(store, secrets, None, Some(agentops_security::api_key::hash_api_key("instance-key")), None, PathBuf::from("unused-docbrain-dir"), None, None, test_indexing_store(), std::env::temp_dir(), None);
        let mut req = mcp_request("initialize", json!({}), 1);
        req.headers_mut().insert("authorization", "Bearer instance-key".parse().unwrap());
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::UNAUTHORIZED, "the instance-wide key has no tenant, so it must not grant /mcp access");
    }

    #[tokio::test]
    async fn mcp_initialize_and_tools_list_work_with_a_valid_session() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (_, token) = signup(&accounts, "dev@example.com");
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), None, test_indexing_store(), std::env::temp_dir(), None);

        let mut req = mcp_request("initialize", json!({}), 1);
        req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
        let body = body_json(resp).await;
        assert_eq!(body["result"]["serverInfo"]["name"], "agentops-heavy-api");

        let mut req = mcp_request("tools/list", json!({}), 2);
        req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        let resp = app.oneshot(req).await.unwrap();
        let body = body_json(resp).await;
        let names: Vec<&str> = body["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"status"), "{names:?}");
        assert!(names.contains(&"list_libraries"), "docbrain-mcp's tools must also be exposed over /mcp: {names:?}");
    }

    #[tokio::test]
    async fn mcp_dispatches_docbrain_tools_scoped_to_the_callers_own_tenant() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, owner_token) = signup(&accounts, "owner@example.com");
        let (other, other_token) = signup(&accounts, "other@example.com");
        let docbrain_dir = tempfile::tempdir().unwrap();
        let app = build_router(store, secrets, None, None, None, docbrain_dir.path().to_path_buf(), Some(accounts), None, test_indexing_store(), std::env::temp_dir(), None);

        let mut req = mcp_request("tools/call", json!({ "name": "register_library", "arguments": { "slug": "react", "name": "React", "docs_url": "https://react.dev" } }), 1);
        req.headers_mut().insert("authorization", format!("Bearer {owner_token}").parse().unwrap());
        let resp = app.clone().oneshot(req).await.unwrap();
        let body = body_json(resp).await;
        assert_eq!(body["result"]["isError"], false, "{body:?}");

        // The registering tenant sees it...
        let mut req = mcp_request("tools/call", json!({ "name": "list_libraries", "arguments": {} }), 2);
        req.headers_mut().insert("authorization", format!("Bearer {owner_token}").parse().unwrap());
        let resp = app.clone().oneshot(req).await.unwrap();
        let body = body_json(resp).await;
        assert!(body["result"]["content"][0]["text"].as_str().unwrap().contains("react"), "{body:?}");

        // ...a different tenant, with its own docbrain SQLite file, does not.
        let mut req = mcp_request("tools/call", json!({ "name": "list_libraries", "arguments": {} }), 3);
        req.headers_mut().insert("authorization", format!("Bearer {other_token}").parse().unwrap());
        let resp = app.oneshot(req).await.unwrap();
        let body = body_json(resp).await;
        assert!(!body["result"]["content"][0]["text"].as_str().unwrap().contains("react"), "a different tenant must not see this tenant's docbrain libraries: {body:?}");
    }

    // Regression test for the bug that motivated moving these routes out of
    // `docbrain-api`: `agentops-server` used to mount `docbrain-api`'s
    // router with one global, non-tenant `SqliteDocbrainStore` opened once
    // at process startup, so every tenant on the hosted server shared one
    // docbrain database -- the frontend's Libraries page showed stale/wrong
    // data while `/mcp` tool calls (already correctly tenant-scoped) showed
    // real data for the same org. This proves the new `GET /libraries` REST
    // route is scoped exactly like `/mcp` already was, not a second,
    // differently-broken implementation.
    #[tokio::test]
    async fn get_libraries_is_scoped_to_the_callers_own_tenant() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, owner_token) = signup(&accounts, "owner@example.com");
        let (_, other_token) = signup(&accounts, "other@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        let docbrain_dir = tempfile::tempdir().unwrap();
        let app = build_router(store, secrets, None, None, None, docbrain_dir.path().to_path_buf(), Some(accounts), Some(teams), test_indexing_store(), std::env::temp_dir(), None);

        // Seed a library directly in the owner tenant's own docbrain
        // SQLite file (`docbrain_db_path_for_org`, the same per-tenant path
        // the route under test resolves) -- a doc_snapshot is required, not
        // just `add_library`, since `list_libraries_json` deliberately
        // filters to libraries with real ingested content (see that
        // handler's own comment); this avoids a real network scrape in a
        // unit test.
        {
            let db_path = docbrain_db_path_for_org(docbrain_dir.path(), Some(&owner.tenant));
            let owner_store = docbrain_graph::SqliteDocbrainStore::open(&db_path).unwrap();
            owner_store.add_library("react", "React", None, None, Some("https://react.dev")).unwrap();
            owner_store.add_doc_snapshot("react", "19.0.0").unwrap();
        }

        let owner_list = app.clone().oneshot(Request::builder().uri("/libraries").header("authorization", format!("Bearer {owner_token}")).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(owner_list.status(), StatusCode::OK);
        let owner_body = body_json(owner_list).await;
        assert!(
            owner_body["libraries"].as_array().unwrap().iter().any(|l| l["slug"] == "react"),
            "the registering tenant must see its own library over REST: {owner_body:?}"
        );

        let other_list = app.oneshot(Request::builder().uri("/libraries").header("authorization", format!("Bearer {other_token}")).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(other_list.status(), StatusCode::OK);
        let other_body = body_json(other_list).await;
        assert!(
            !other_body["libraries"].as_array().unwrap().iter().any(|l| l["slug"] == "react"),
            "a different tenant must not see this tenant's libraries over REST: {other_body:?}"
        );
    }

    #[tokio::test]
    async fn mcp_accepts_a_per_user_api_key_and_a_notification_gets_202_with_no_body() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (user, _) = signup(&accounts, "dev@example.com");
        let (_, raw_key) = accounts.create_user_api_key(user.id, "Laptop").unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), None, test_indexing_store(), std::env::temp_dir(), None);

        let mut req = mcp_request("tools/list", json!({}), 1);
        req.headers_mut().insert("authorization", format!("Bearer {raw_key}").parse().unwrap());
        let resp = app.clone().oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        // A notification (no `id`) gets 202 + empty body, not a JSON-RPC
        // response -- there's nothing to reply to.
        let mut req = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json")
            .header("authorization", format!("Bearer {raw_key}"))
            .body(Body::from(json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }).to_string()))
            .unwrap();
        req.headers_mut().insert("authorization", format!("Bearer {raw_key}").parse().unwrap());
        let resp = app.oneshot(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::ACCEPTED);
        let bytes = resp.into_body().collect().await.unwrap().to_bytes();
        assert!(bytes.is_empty());
    }

    #[tokio::test]
    async fn mcp_tools_call_resolves_path_to_the_callers_own_connection_and_rejects_someone_elses() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (user, token) = signup(&accounts, "dev@example.com");
        {
            let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), &user.tenant, "own-repo").unwrap();
            store.create_ssh_connection(&user.tenant, "own-repo", "git@github.com:acme/own.git", &keypair).unwrap();
        }
        {
            let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), "other-tenant", "their-repo").unwrap();
            store.create_ssh_connection("other-tenant", "their-repo", "git@github.com:other/other.git", &keypair).unwrap();
        }
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), None, test_indexing_store(), std::env::temp_dir(), None);

        // A connection belonging to a different tenant must be refused,
        // never treated as a literal filesystem path.
        let mut req = mcp_request("tools/call", json!({ "name": "status", "arguments": { "path": "their-repo" } }), 1);
        req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        let resp = app.clone().oneshot(req).await.unwrap();
        let body = body_json(resp).await;
        assert_eq!(body["result"]["isError"], true);
        assert!(body["result"]["content"][0]["text"].as_str().unwrap().contains("not a repo connection"), "{body:?}");

        // The caller's own connection resolves past the tenant check --
        // `status` on a never-scanned repo succeeds gracefully ("no scans
        // recorded yet"), it doesn't error, so this is the right signal
        // that resolution reached the tool at all rather than being
        // refused at the tenant-ownership check.
        let mut req = mcp_request("tools/call", json!({ "name": "status", "arguments": { "path": "own-repo" } }), 2);
        req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        let resp = app.oneshot(req).await.unwrap();
        let body = body_json(resp).await;
        assert_eq!(body["result"]["isError"], false, "{body:?}");
        assert!(body["result"]["content"][0]["text"].as_str().unwrap().contains("no scans recorded yet"), "{body:?}");
    }

    #[tokio::test]
    async fn a_personal_note_lands_in_the_callers_own_personal_tenant_and_a_teammate_can_never_reach_it() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, owner_token) = signup(&accounts, "owner@example.com");
        let (mate, _) = signup(&accounts, "mate@example.com");
        accounts.switch_tenant(mate.id, &owner.tenant).unwrap();
        let (_, mate_key) = accounts.create_user_api_key(mate.id, "Laptop").unwrap();
        let checkouts = tempfile::tempdir().unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), None, test_indexing_store(), checkouts.path().to_path_buf(), None);
        let call = |token: &str, name: &str, arguments: Value, n: i64| {
            let mut req = mcp_request("tools/call", json!({ "name": name, "arguments": arguments }), n);
            req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
            let app = app.clone();
            async move { body_json(app.oneshot(req).await.unwrap()).await }
        };
        let text = |body: &Value| body["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string();
        let personal = |user_id: i64| crate::indexing::checkout_path(checkouts.path(), &crate::personal::personal_tenant(user_id), "personal");

        // A read before any write creates nothing.
        let body = call(&owner_token, "status", json!({ "path": "personal" }), 1).await;
        assert!(text(&body).contains("no personal memories yet"), "{body:?}");
        assert!(!personal(owner.id).exists());

        let body = call(&owner_token, "add_note", json!({ "personal": true, "path": "some-repo", "title": "Prefers terse answers", "body": "The user wants short replies." }), 2).await;
        assert_eq!(body["result"]["isError"], false, "{body:?}");
        let notes = crate::indexing::notes_dir_for_checkout(&personal(owner.id));
        assert!(text(&body).contains(&notes.display().to_string()), "written to the owner's personal notes folder: {body:?}");
        assert_eq!(call(&owner_token, "status", json!({ "path": "personal" }), 3).await["result"]["isError"], false);

        // The teammate shares the org, and still only ever reaches their own.
        let body = call(&mate_key, "status", json!({ "path": "personal" }), 4).await;
        assert!(text(&body).contains("no personal memories yet"), "{body:?}");
        for guess in [format!("personal--u{}", owner.id), "personal".to_string() + "--" + &crate::personal::personal_tenant(owner.id), format!("u{}", owner.id)] {
            let body = call(&mate_key, "status", json!({ "path": guess }), 5).await;
            assert_eq!(body["result"]["isError"], true, "{guess}: {body:?}");
            assert!(text(&body).contains("not a repo connection"), "{guess}: {body:?}");
        }
        assert!(!personal(mate.id).exists());
    }

    /// H8d: `search_sessions` is scoped by `path`, so another org's user
    /// never sees a tenant's sessions, by search or by naming its repo.
    #[tokio::test]
    async fn search_sessions_never_shows_another_tenants_sessions() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, owner_token) = signup(&accounts, "owner@example.com");
        let (stranger, stranger_token) = signup(&accounts, "stranger@elsewhere.com");
        assert_ne!(owner.tenant, stranger.tenant);
        let checkouts = tempfile::tempdir().unwrap();
        for (tenant, repo) in [(&owner.tenant, "own-repo"), (&stranger.tenant, "their-repo")] {
            let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), tenant, repo).unwrap();
            store.create_ssh_connection(tenant, repo, &format!("git@github.com:acme/{repo}.git"), &keypair).unwrap();
            std::fs::create_dir_all(crate::indexing::checkout_path(checkouts.path(), tenant, repo)).unwrap();
        }
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), None, test_indexing_store(), checkouts.path().to_path_buf(), None);
        let call = |token: &str, name: &str, arguments: Value, n: i64| {
            let mut req = mcp_request("tools/call", json!({ "name": name, "arguments": arguments }), n);
            req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
            let app = app.clone();
            async move { body_json(app.oneshot(req).await.unwrap()).await }
        };
        let text = |body: &Value| body["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string();

        let body = call(&owner_token, "add_note", json!({ "path": "own-repo", "title": "Quarterly payroll export quirk", "body": "x", "session_id": "owner-session" }), 1).await;
        assert_eq!(body["result"]["isError"], false, "{body:?}");
        let owners = text(&call(&owner_token, "search_sessions", json!({ "path": "own-repo", "query": "payroll export" }), 2).await);
        assert!(owners.contains("owner-session"), "the owner finds their own session: {owners}");

        let theirs = text(&call(&stranger_token, "search_sessions", json!({ "path": "their-repo", "query": "payroll export" }), 3).await);
        assert!(!theirs.contains("owner-session"), "{theirs}");
        let guessed = call(&stranger_token, "search_sessions", json!({ "path": "own-repo", "query": "payroll export" }), 4).await;
        assert_eq!(guessed["result"]["isError"], true, "{guessed:?}");
        assert!(!text(&guessed).contains("owner-session"), "{guessed:?}");
    }

    #[tokio::test]
    async fn review_repo_marks_only_what_the_caller_promoted_to_their_own_personal_memories() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, owner_token) = signup(&accounts, "owner@example.com");
        let (mate, _) = signup(&accounts, "mate@example.com");
        accounts.switch_tenant(mate.id, &owner.tenant).unwrap();
        let (_, mate_key) = accounts.create_user_api_key(mate.id, "Laptop").unwrap();
        let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), &owner.tenant, "old-repo").unwrap();
        store.create_ssh_connection(&owner.tenant, "old-repo", "git@github.com:acme/old.git", &keypair).unwrap();
        let checkouts = tempfile::tempdir().unwrap();
        let checkout = crate::indexing::checkout_path(checkouts.path(), &owner.tenant, "old-repo");
        std::fs::create_dir_all(&checkout).unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), None, test_indexing_store(), checkouts.path().to_path_buf(), None);
        let call = |token: &str, name: &str, arguments: Value, n: i64| {
            let mut req = mcp_request("tools/call", json!({ "name": name, "arguments": arguments }), n);
            req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
            let app = app.clone();
            async move { body_json(app.oneshot(req).await.unwrap()).await }
        };
        let text = |body: &Value| body["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string();

        let body = call(&owner_token, "add_note", json!({ "path": "old-repo", "title": "SQLite needs the file touched first", "body": "x", "note_type": "gotcha" }), 1).await;
        let id: i64 = text(&body).split("\"node_id\":").nth(1).and_then(|t| t.split(',').next()).and_then(|n| n.trim().parse().ok()).unwrap_or_else(|| panic!("{body:?}"));
        let repo = agentops_mcp::repo_name(&checkout);
        let line = agentops_mcp::lifecycle::promoted_from_line(&repo, id);
        let body = call(&owner_token, "add_note", json!({ "personal": true, "path": "old-repo", "title": "Touch the SQLite file before sqlx migrate", "body": format!("Generalized.\n\n{line}") }), 2).await;
        assert_eq!(body["result"]["isError"], false, "{body:?}");

        let marked = format!("gotcha {id}: SQLite needs the file touched first (already promoted)");
        let owners = text(&call(&owner_token, "review_repo", json!({ "path": "old-repo" }), 3).await);
        assert!(owners.contains(&marked), "the owner's own copy is found: {owners}");
        let owner_personal = crate::indexing::checkout_path(checkouts.path(), &crate::personal::personal_tenant(owner.id), "personal");
        let mates = text(&call(&mate_key, "review_repo", json!({ "path": "old-repo", "personal_path": owner_personal }), 4).await);
        assert!(mates.contains(&format!("gotcha {id}:")) && !mates.contains("(already promoted)"), "a teammate's review never reads another user's personal memories, even when asked: {mates}");
    }

    #[tokio::test]
    async fn a_snippet_is_saved_from_a_repo_into_the_callers_own_personal_memories() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, owner_token) = signup(&accounts, "owner@example.com");
        let (mate, _) = signup(&accounts, "mate@example.com");
        accounts.switch_tenant(mate.id, &owner.tenant).unwrap();
        let (_, mate_key) = accounts.create_user_api_key(mate.id, "Laptop").unwrap();
        let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), &owner.tenant, "src-repo").unwrap();
        store.create_ssh_connection(&owner.tenant, "src-repo", "git@github.com:acme/src.git", &keypair).unwrap();
        let checkouts = tempfile::tempdir().unwrap();
        let checkout = crate::indexing::checkout_path(checkouts.path(), &owner.tenant, "src-repo");
        std::fs::create_dir_all(checkout.join("src")).unwrap();
        std::fs::write(checkout.join("Cargo.toml"), "[package]\nname = \"src\"\n").unwrap();
        std::fs::write(checkout.join("src/db.rs"), "pub fn claim() {}\n").unwrap();
        for args in [vec!["init", "-q"], vec!["add", "."], vec!["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-m", "init"]] {
            assert!(std::process::Command::new("git").arg("-C").arg(&checkout).args(&args).status().unwrap().success());
        }
        let repo = agentops_mcp::repo_name(&checkout);
        let graph = agentops_mcp::open_store(&checkout).unwrap();
        graph.add_node(agentops_graph::NewNode { kind: agentops_graph::NodeKind::Symbol, repo: repo.clone(), path: Some("src/db.rs".into()), name: Some("claim".into()), container: None, start_line: Some(1), end_line: Some(1), content: None }).unwrap();
        // Saving is Full mode only.
        let teams = TeamStore::open_in_memory().unwrap();
        teams.set_mcp_access_mode(&owner.tenant, "full").unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), test_indexing_store(), checkouts.path().to_path_buf(), None);
        let call = |token: &str, name: &str, arguments: Value, n: i64| {
            let mut req = mcp_request("tools/call", json!({ "name": name, "arguments": arguments }), n);
            req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
            let app = app.clone();
            async move { body_json(app.oneshot(req).await.unwrap()).await }
        };
        let text = |body: &Value| body["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string();
        let personal = crate::indexing::checkout_path(checkouts.path(), &crate::personal::personal_tenant(owner.id), "personal");
        let elsewhere = tempfile::tempdir().unwrap();

        let body = "## What it does\nClaims a row.\n\n## Inputs\nA table.\n\n## Minimal example\n```sql\nUPDATE t SET s = 'running' WHERE id = ? AND s = 'queued';\n```\n\n## Variants\nRETURNING.\n\n## When not to use it\nMulti-row claims.";
        let args = json!({
            "path": "src-repo", "file": "src/db.rs", "symbol": "claim", "name": "atomic-claim", "description": "Claim one queued row atomically", "body": body,
            "files": [{ "path": "scripts/check", "content": "#!/bin/sh\ntrue\n", "exec": true }], "match_words": ["claim", "queued", "status"],
            // Server-set only: a caller's choice of where to write is dropped.
            "personal_path": elsewhere.path(), "personal_notes_path": elsewhere.path(),
        });
        assert!(!personal.exists());
        let saved = call(&owner_token, "save_snippet", args, 1).await;
        assert_eq!(saved["result"]["isError"], false, "{saved:?}");
        assert!(text(&saved).contains(&format!("from {repo} claim at commit")), "{saved:?}");
        let notes = crate::indexing::notes_dir_for_checkout(&personal);
        assert!(notes.join("atomic-claim-claim-one-queued-row-atomically.md").exists(), "the first save creates the personal memories and writes to their notes folder");
        assert_eq!(std::fs::read_dir(elsewhere.path()).unwrap().count(), 0);

        let listed = text(&call(&owner_token, "list_snippets", json!({ "path": "personal" }), 2).await);
        assert!(listed.contains("- atomic-claim v1 "), "{listed}");
        let one = text(&call(&owner_token, "list_snippets", json!({ "path": "personal", "name": "atomic-claim" }), 3).await);
        assert!(one.starts_with("---\nname: atomic-claim\ndescription: \"Claim one queued row atomically\""), "{one}");
        assert!(one.contains("\"exec\":true"), "{one}");

        let mates = text(&call(&mate_key, "list_snippets", json!({ "path": "personal" }), 4).await);
        assert!(mates.contains("no personal memories yet"), "{mates}");
        assert!(!crate::indexing::checkout_path(checkouts.path(), &crate::personal::personal_tenant(mate.id), "personal").exists());

        // H8e: a save is use; an install from a repo is recorded in the
        // caller's own personal memories, wherever the caller says they are.
        assert!(listed.contains("[active: last saved 0 day(s) ago]"), "{listed}");
        let installed = call(&owner_token, "record_snippet_install", json!({ "path": "src-repo", "name": "atomic-claim", "personal_path": elsewhere.path() }), 5).await;
        assert_eq!(installed["result"]["isError"], false, "{installed:?}");
        let listed = text(&call(&owner_token, "list_snippets", json!({ "path": "personal" }), 6).await);
        assert!(listed.contains(&format!("[active: installed in {repo}, an active repo]")), "{listed}");
        let theirs = call(&mate_key, "record_snippet_install", json!({ "path": "src-repo", "name": "atomic-claim" }), 7).await;
        assert_eq!(theirs["result"]["isError"], true, "a teammate has no personal memories, so nothing is recorded: {theirs:?}");
        assert!(!crate::indexing::checkout_path(checkouts.path(), &crate::personal::personal_tenant(mate.id), "personal").exists());
    }

    #[tokio::test]
    async fn classify_kind_needs_the_orgs_own_llm_key() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (user, _) = signup(&accounts, "dev@example.com");
        let (_, token) = accounts.create_user_api_key(user.id, "Laptop").unwrap();
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), test_indexing_store(), std::env::temp_dir(), None);
        let req = Request::builder().method("POST").uri("/memories/classify-kind").header("authorization", format!("Bearer {token}")).header("content-type", "application/json").body(Body::from(json!({ "title": "t", "body": "b" }).to_string())).unwrap();
        let resp = app.oneshot(req).await.unwrap();
        let status = resp.status();
        let body = body_json(resp).await;
        assert_eq!(status, StatusCode::CONFLICT, "{body}");
        assert!(body["error"].as_str().unwrap().contains("no LLM key"), "{body}");
    }

    #[test]
    fn a_personal_tenant_never_looks_like_an_org_tenant() {
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (user, _) = signup(&accounts, "dev@example.com");
        assert!(user.tenant.chars().all(|c| c.is_ascii_hexdigit()), "{}", user.tenant);
        assert!(!crate::personal::personal_tenant(7).chars().all(|c| c.is_ascii_hexdigit()));
        assert!(agentops_repo_access::store::is_local_only_url(&format!("{}personal", agentops_repo_access::store::LOCAL_ONLY_URL_PREFIX)));
    }

    #[tokio::test]
    async fn mcp_tools_call_refuses_notes_path_so_a_caller_cannot_read_or_write_outside_its_checkout() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (user, token) = signup(&accounts, "dev@example.com");
        {
            let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), &user.tenant, "own-repo").unwrap();
            store.create_ssh_connection(&user.tenant, "own-repo", "git@github.com:acme/own.git", &keypair).unwrap();
        }
        let checkouts = tempfile::tempdir().unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), None, test_indexing_store(), checkouts.path().to_path_buf(), None);

        let target = elsewhere.path().join("planted");
        let calls = [
            ("add_note", json!({ "path": "own-repo", "title": "x", "body": "y", "notes_path": target })),
            ("ingest_notes", json!({ "path": "own-repo", "notes_path": elsewhere.path() })),
            ("init_agents_md", json!({ "path": "own-repo", "notes_path": target })),
        ];
        for (i, (name, arguments)) in calls.into_iter().enumerate() {
            let mut req = mcp_request("tools/call", json!({ "name": name, "arguments": arguments }), i as i64 + 1);
            req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
            let body = body_json(app.clone().oneshot(req).await.unwrap()).await;
            assert_eq!(body["result"]["isError"], true, "{name}: {body:?}");
            assert!(body["result"]["content"][0]["text"].as_str().unwrap().contains("notes_path"), "{name}: {body:?}");
        }
        assert!(!target.exists(), "a refused call must not create anything at the caller's path");

        // Without `notes_path`, add_note still works, writing to the
        // connection's notes folder beside (not inside) its checkout.
        let mut req = mcp_request("tools/call", json!({ "name": "add_note", "arguments": { "path": "own-repo", "title": "Real note", "body": "plain text" } }), 9);
        req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        let body = body_json(app.oneshot(req).await.unwrap()).await;
        assert_eq!(body["result"]["isError"], false, "{body:?}");
        let notes_dir = crate::indexing::notes_dir_for_checkout(&crate::indexing::checkout_path(checkouts.path(), &user.tenant, "own-repo"));
        assert!(body["result"]["content"][0]["text"].as_str().unwrap().contains(&notes_dir.display().to_string()), "{body:?}");
    }

    #[tokio::test]
    async fn mcp_add_note_ignores_a_callers_client_name_since_hosted_has_no_client_info() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (user, token) = signup(&accounts, "dev@example.com");
        {
            let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), &user.tenant, "own-repo").unwrap();
            store.create_ssh_connection(&user.tenant, "own-repo", "git@github.com:acme/own.git", &keypair).unwrap();
        }
        let checkouts = tempfile::tempdir().unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), None, test_indexing_store(), checkouts.path().to_path_buf(), None);

        let mut req = mcp_request("tools/call", json!({ "name": "add_note", "arguments": { "path": "own-repo", "title": "Spoofed writer", "body": "plain text", "note_type": "gotcha", "_client": "spoofed", "session_id": "s1" } }), 1);
        req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        let body = body_json(app.oneshot(req).await.unwrap()).await;
        assert_eq!(body["result"]["isError"], false, "{body:?}");

        let checkout = crate::indexing::checkout_path(checkouts.path(), &user.tenant, "own-repo");
        let graph = agentops_graph::SqliteGraphStore::open(&agentops_mcp::graph_db_path(&checkout)).unwrap();
        let repo = agentops_mcp::repo_name(&checkout);
        let note = agentops_graph::GraphStore::nodes_by_kind(&graph, &repo, agentops_graph::NodeKind::Gotcha).unwrap().into_iter().find(|n| n.name.as_deref() == Some("Spoofed writer")).expect("the note was written");
        assert_eq!(note.provenance, agentops_graph::Provenance { agent: None, session: Some("s1".into()), origin: Some(agentops_graph::Origin::Agent) }, "the session is kept, the caller's client name is not");
    }

    #[tokio::test]
    async fn mcp_register_repo_creates_a_pending_discovered_connection_scoped_to_the_callers_tenant() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (_user, token) = signup(&accounts, "dev@example.com");
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), None, test_indexing_store(), std::env::temp_dir(), None);

        let mut req = mcp_request("tools/call", json!({ "name": "register_repo", "arguments": { "repo_url": "git@github.com:acme/widgets.git" } }), 1);
        req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        let resp = app.clone().oneshot(req).await.unwrap();
        let body = body_json(resp).await;
        assert_eq!(body["result"]["isError"], false, "{body:?}");
        assert!(body["result"]["content"][0]["text"].as_str().unwrap().contains("Registered"), "{body:?}");

        // A follow-up `path`-based tool call against the id this just
        // created must now resolve past the tenant-ownership check -- same
        // "no scans recorded yet" success signal the sibling path test
        // above uses.
        let mut req = mcp_request("tools/call", json!({ "name": "status", "arguments": { "path": "acme--widgets" } }), 2);
        req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        let resp = app.oneshot(req).await.unwrap();
        let body = body_json(resp).await;
        assert!(body["result"]["content"][0]["text"].as_str().unwrap().contains("no scans recorded yet"), "{body:?}");
    }

    #[tokio::test]
    async fn mcp_register_repo_returns_the_existing_connection_instead_of_duplicating() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (user, token) = signup(&accounts, "dev@example.com");
        let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), &user.tenant, "own-repo").unwrap();
        store.create_ssh_connection(&user.tenant, "own-repo", "git@github.com:acme/widgets.git", &keypair).unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), None, test_indexing_store(), std::env::temp_dir(), None);

        let mut req = mcp_request("tools/call", json!({ "name": "register_repo", "arguments": { "repo_url": "git@github.com:acme/widgets.git" } }), 1);
        req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        let resp = app.oneshot(req).await.unwrap();
        let body = body_json(resp).await;
        assert_eq!(body["result"]["isError"], false, "{body:?}");
        assert!(body["result"]["content"][0]["text"].as_str().unwrap().contains("already connected"), "{body:?}");
    }

    #[tokio::test]
    async fn mcp_register_repo_only_ever_sees_the_callers_own_tenants_connections() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (user, token) = signup(&accounts, "dev@example.com");
        let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), "other-tenant", "their-repo").unwrap();
        store.create_ssh_connection("other-tenant", "their-repo", "git@github.com:acme/widgets.git", &keypair).unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), None, test_indexing_store(), std::env::temp_dir(), None);

        let mut req = mcp_request("tools/call", json!({ "name": "register_repo", "arguments": { "repo_url": "git@github.com:acme/widgets.git" } }), 1);
        req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        let resp = app.oneshot(req).await.unwrap();
        let body = body_json(resp).await;
        // Must register a *new* connection for this caller's own tenant,
        // not silently reuse another tenant's row with the same repo_url.
        assert!(body["result"]["content"][0]["text"].as_str().unwrap().contains("Registered"), "{body:?}");
    }

    /// A repo with no git remote at all (never pushed anywhere) can still
    /// register via `register_repo`'s `local_id` argument -- the bug this
    /// locks in the fix for: previously `register_repo` only ever accepted
    /// `repo_url`, so a caller with nothing URL-shaped to pass had no way
    /// to register such a repo and every other tool's `path` resolution
    /// dead-ended with "not a repo connection id or URL."
    #[tokio::test]
    async fn mcp_register_repo_accepts_a_local_id_for_a_repo_with_no_remote() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (_user, token) = signup(&accounts, "dev@example.com");
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), None, test_indexing_store(), std::env::temp_dir(), None);

        let mut req = mcp_request("tools/call", json!({ "name": "register_repo", "arguments": { "local_id": "deadbeef" } }), 1);
        req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        let resp = app.clone().oneshot(req).await.unwrap();
        let body = body_json(resp).await;
        assert_eq!(body["result"]["isError"], false, "{body:?}");
        assert!(body["result"]["content"][0]["text"].as_str().unwrap().contains("Registered memory-only repo"), "{body:?}");

        // A follow-up call against the id it just registered must resolve,
        // exactly like the repo_url-based path already does above.
        let mut req = mcp_request("tools/call", json!({ "name": "status", "arguments": { "path": "deadbeef" } }), 2);
        req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        let resp = app.oneshot(req).await.unwrap();
        let body = body_json(resp).await;
        assert!(body["result"]["content"][0]["text"].as_str().unwrap().contains("no scans recorded yet"), "{body:?}");
    }

    /// Registering the same `local_id` twice must return the existing
    /// connection, not create a duplicate row or error -- same idempotent
    /// posture as the `repo_url` path's own duplicate test above.
    #[tokio::test]
    async fn mcp_register_repo_with_local_id_is_idempotent() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (_user, token) = signup(&accounts, "dev@example.com");
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), None, test_indexing_store(), std::env::temp_dir(), None);

        for _ in 0..2 {
            let mut req = mcp_request("tools/call", json!({ "name": "register_repo", "arguments": { "local_id": "cafef00d" } }), 1);
            req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
            let resp = app.clone().oneshot(req).await.unwrap();
            let _ = body_json(resp).await;
        }
        let mut req = mcp_request("tools/call", json!({ "name": "register_repo", "arguments": { "local_id": "cafef00d" } }), 1);
        req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        let resp = app.oneshot(req).await.unwrap();
        let body = body_json(resp).await;
        assert!(body["result"]["content"][0]["text"].as_str().unwrap().contains("already registered"), "{body:?}");
    }

    /// Locks in the per-tenant access-mode resolution `mcp_http::resolve_access_mode`
    /// does: with no `AGENTOPS_ACCESS_MODE` env var set (this process's own
    /// default, always Advisor in tests) and no team setting configured
    /// either, `/mcp` must still refuse a `Full`-only tool -- but `add_note`
    /// (knowledge-growing, deliberately exempt) must succeed regardless.
    #[tokio::test]
    async fn mcp_access_mode_defaults_to_advisor_refusing_scan_repo_but_add_note_bypasses_the_gate() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (user, token) = signup(&accounts, "dev@example.com");
        let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), &user.tenant, "own-repo").unwrap();
        store.create_ssh_connection(&user.tenant, "own-repo", "git@github.com:acme/own.git", &keypair).unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(TeamStore::open_in_memory().unwrap()), test_indexing_store(), std::env::temp_dir(), None);

        let mut req = mcp_request("tools/call", json!({ "name": "scan_repo", "arguments": { "path": "own-repo" } }), 1);
        req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        let resp = app.clone().oneshot(req).await.unwrap();
        let body = body_json(resp).await;
        assert_eq!(body["result"]["isError"], true, "{body:?}");
        assert!(body["result"]["content"][0]["text"].as_str().unwrap().contains("requires Full access mode"), "{body:?}");

        let mut req = mcp_request("tools/call", json!({ "name": "add_note", "arguments": { "path": "own-repo", "title": "Advisor mode still grows knowledge", "body": "add_note bypasses the access-mode gate entirely." } }), 2);
        req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        let resp = app.oneshot(req).await.unwrap();
        let body = body_json(resp).await;
        assert_eq!(body["result"]["isError"], false, "{body:?}");
    }

    /// The actual per-tenant resolution, not just the process-wide default:
    /// an admin's `mcp_access_mode` setting (what `PUT /team/mcp-access-mode`
    /// writes) must unlock `Full`-only tools over `/mcp` even though the
    /// process's own `AGENTOPS_ACCESS_MODE` env var is unset (Advisor).
    #[tokio::test]
    async fn mcp_access_mode_full_from_team_settings_unlocks_a_full_only_tool() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (user, token) = signup(&accounts, "dev@example.com");
        let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), &user.tenant, "own-repo").unwrap();
        store.create_ssh_connection(&user.tenant, "own-repo", "git@github.com:acme/own.git", &keypair).unwrap();

        // `scan_repo` (unlike `status`) actually walks the filesystem, so
        // the connection's checkout path must exist for real -- otherwise
        // a `full`-mode call would still fail, just for the wrong reason
        // ("no such directory"), and wouldn't prove the access-mode gate
        // itself opened up.
        let checkouts_dir = tempfile::tempdir().unwrap();
        let repo_dir = checkouts_dir.path().join(&user.tenant).join("own-repo");
        std::fs::create_dir_all(&repo_dir).unwrap();
        std::fs::write(repo_dir.join("main.py"), "def greet():\n    return 'hi'\n").unwrap();

        let teams = TeamStore::open_in_memory().unwrap();
        teams.set_mcp_access_mode(&user.tenant, "full").unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), test_indexing_store(), checkouts_dir.path().to_path_buf(), None);

        let mut req = mcp_request("tools/call", json!({ "name": "scan_repo", "arguments": { "path": "own-repo" } }), 1);
        req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
        let resp = app.oneshot(req).await.unwrap();
        let body = body_json(resp).await;
        assert_eq!(body["result"]["isError"], false, "{body:?}");
    }

    /// SPM2 2.2 (ADR 0061) over hosted `/mcp` in Full mode (gotcha 657635):
    /// `set_phase_status` can't move an in-review phase to done with no
    /// merge approval, or without head_sha or merged_sha; the phase stays
    /// in review. With an approval of that head and both shas it moves. A
    /// hand start through the same tool records its base_sha.
    #[tokio::test]
    async fn set_phase_status_over_mcp_cant_mark_a_phase_done_without_its_merge_approval() {
        use agentops_graph::PhaseStatus;
        let (base, head, merged) = ("b".repeat(40), "c".repeat(40), "d".repeat(40));
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (user, token) = signup(&accounts, "dev@example.com");
        let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), &user.tenant, "plan-repo").unwrap();
        store.create_ssh_connection(&user.tenant, "plan-repo", "git@github.com:acme/plan.git", &keypair).unwrap();
        let checkouts = tempfile::tempdir().unwrap();
        let checkout = crate::indexing::checkout_path(checkouts.path(), &user.tenant, "plan-repo");
        std::fs::create_dir_all(&checkout).unwrap();
        let repo = agentops_mcp::repo_name(&checkout);
        let graph = agentops_mcp::open_store(&checkout).unwrap();
        let contract = json!({ "goal": "g", "done_when": [{ "item": "works", "proof": "test" }], "owned_paths": ["src/a.rs"], "risk": "low" });
        let plan = agentops_mcp::plans::create(graph.as_ref(), &repo, &json!({ "title": "P", "milestones": [{ "title": "M1", "phases": [{ "title": "a", "contract": contract }] }] })).unwrap();
        let (m1, a) = (plan.milestones[0].id, plan.milestones[0].phases[0].id);
        agentops_mcp::plans::approve(graph.as_ref(), &repo, plan.id, &[(m1, 1)], "me", None, &agentops_mcp::plans::render(&plan, None)).unwrap();
        let status = || agentops_mcp::plans::get(graph.as_ref(), &repo, plan.id).unwrap().milestones[0].phases[0].status;
        let teams = TeamStore::open_in_memory().unwrap();
        teams.set_mcp_access_mode(&user.tenant, "full").unwrap();
        let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), test_indexing_store(), checkouts.path().to_path_buf(), None);
        let set_status = |to: &str, extra: Value| {
            let mut arguments = json!({ "path": "plan-repo", "phase_id": a, "status": to });
            arguments.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
            let mut req = mcp_request("tools/call", json!({ "name": "set_phase_status", "arguments": arguments }), 1);
            req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
            let app = app.clone();
            async move { body_json(app.oneshot(req).await.unwrap()).await }
        };
        let done = |extra: Value| set_status("done", extra);
        let text = |body: &Value| body["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string();

        // A hand start through the tool records base_sha (send-back item 1).
        let body = set_status("running", json!({ "base_sha": base })).await;
        assert_eq!(body["result"]["isError"], false, "{body:?}");
        assert_eq!(agentops_mcp::plans::get(graph.as_ref(), &repo, plan.id).unwrap().milestones[0].phases[0].base_sha.as_deref(), Some(base.as_str()), "set_phase_status running stored base_sha");
        agentops_mcp::plans::move_phase(graph.as_ref(), &repo, a, PhaseStatus::InReview, Some("report"), &Default::default()).unwrap();

        for (extra, why) in [(json!({ "head_sha": head, "merged_sha": merged }), "no merge approval"), (json!({}), "needs head_sha"), (json!({ "merged_sha": merged }), "needs head_sha")] {
            let body = done(extra.clone()).await;
            assert!(body["result"]["isError"] == true && text(&body).contains(why), "{extra}: {body:?}");
            assert_eq!(status(), PhaseStatus::InReview, "{extra}: still in review");
        }
        let marker = agentops_mcp::plans::MergeMarker { plan_id: plan.id, phase_id: a, head_sha: head.clone(), base_branch: "main".into() };
        let current = agentops_mcp::plans::get(graph.as_ref(), &repo, plan.id).unwrap();
        agentops_mcp::plans::approve_merge(graph.as_ref(), &repo, &marker, "me", &agentops_mcp::plans::render_merge(&current, a, &head, "main").unwrap()).unwrap();
        for (extra, why) in [(json!({ "head_sha": head }), "needs head_sha"), (json!({ "merged_sha": merged }), "needs head_sha"), (json!({ "head_sha": merged, "merged_sha": merged }), "is for head")] {
            let body = done(extra.clone()).await;
            assert!(body["result"]["isError"] == true && text(&body).contains(why), "{extra}: {body:?}");
            assert_eq!(status(), PhaseStatus::InReview, "{extra}: still in review");
        }
        let body = done(json!({ "head_sha": head, "merged_sha": merged })).await;
        assert_eq!(body["result"]["isError"], false, "{body:?}");
        let after = agentops_mcp::plans::get(graph.as_ref(), &repo, plan.id).unwrap().milestones[0].phases[0].clone();
        assert_eq!((after.status, after.merged_sha.as_deref()), (PhaseStatus::Done, Some(merged.as_str())));
    }

    /// Code review R1 over hosted `/mcp`: `review_changes` is read-only and
    /// runs in the default Advisor mode; `review_feedback` writes, so it
    /// needs Full, and a dismissal it records is what the next review hides.
    #[tokio::test]
    async fn review_changes_runs_in_advisor_mode_and_review_feedback_needs_full() {
        let diff = "diff --git a/main.py b/main.py\n--- a/main.py\n+++ b/main.py\n@@ -2 +2 @@\n-    return 'hi'\n+    return 'hello'\n";
        let fingerprint = "ab".repeat(32);
        for mode in [None, Some("full")] {
            let (store, secrets) = test_state();
            let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
            let (user, token) = signup(&accounts, "dev@example.com");
            let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), &user.tenant, "own-repo").unwrap();
            store.create_ssh_connection(&user.tenant, "own-repo", "git@github.com:acme/own.git", &keypair).unwrap();
            let checkouts_dir = tempfile::tempdir().unwrap();
            let repo_dir = checkouts_dir.path().join(&user.tenant).join("own-repo");
            std::fs::create_dir_all(&repo_dir).unwrap();
            std::fs::write(repo_dir.join("main.py"), "def greet():\n    return 'hello'\n").unwrap();
            let teams = TeamStore::open_in_memory().unwrap();
            if let Some(mode) = mode {
                teams.set_mcp_access_mode(&user.tenant, mode).unwrap();
            }
            let app = build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), test_indexing_store(), checkouts_dir.path().to_path_buf(), None);
            let call = |name: &str, arguments: Value| {
                let mut req = mcp_request("tools/call", json!({ "name": name, "arguments": arguments }), 1);
                req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
                app.clone().oneshot(req)
            };

            let body = body_json(call("review_changes", json!({ "path": "own-repo", "diff": diff, "files": { "main.py": "def greet():\n    return 'hello'\n" }, "similarity": false })).await.unwrap()).await;
            assert_eq!(body["result"]["isError"], false, "{body:?}");
            let text = body["result"]["content"][0]["text"].as_str().unwrap();
            assert!(text.lines().any(|l| l.starts_with("result: {")), "{text}");

            let body = body_json(call("review_feedback", json!({ "path": "own-repo", "fingerprint": fingerprint, "state": "dismissed", "reason": "fine here" })).await.unwrap()).await;
            let text = body["result"]["content"][0]["text"].as_str().unwrap_or_default().to_string();
            match mode {
                None => assert!(body["result"]["isError"] == true && text.contains("requires Full access mode"), "{body:?}"),
                Some(_) => assert!(body["result"]["isError"] == false && text.starts_with("Dismissed"), "{body:?}"),
            }

            // review_stats is read-only: Advisor reads it, and in Full mode it
            // counts the dismissal just recorded.
            let body = body_json(call("review_stats", json!({ "path": "own-repo" })).await.unwrap()).await;
            assert_eq!(body["result"]["isError"], false, "{body:?}");
            let text = body["result"]["content"][0]["text"].as_str().unwrap();
            match mode {
                None => assert!(text.starts_with("no reactions recorded yet"), "{text}"),
                Some(_) => assert!(text.contains("dismissed") && text.contains("not meaningful"), "{text}"),
            }
        }
    }

    /// The web Libraries page scrapes over REST, gated by the
    /// `libraries.manage` capability (admin and member), not by the org's
    /// MCP access mode.
    #[tokio::test]
    async fn web_library_scraping_needs_libraries_manage_but_reading_needs_only_view() {
        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (admin, _) = signup(&accounts, "admin@example.com");
        let (viewer, viewer_token) = signup(&accounts, "viewer@example.com");
        let (member, member_token) = signup(&accounts, "member@example.com");
        accounts.switch_tenant(viewer.id, &admin.tenant).unwrap();
        accounts.switch_tenant(member.id, &admin.tenant).unwrap();
        let teams = TeamStore::open_in_memory().unwrap();
        teams.add_member(&admin.tenant, admin.id, "admin").unwrap();
        teams.add_member(&admin.tenant, viewer.id, "viewer").unwrap();
        teams.add_member(&admin.tenant, member.id, "member").unwrap();
        let docbrain_dir = tempfile::tempdir().unwrap();
        let app = build_router(store, secrets, None, None, None, docbrain_dir.path().to_path_buf(), Some(accounts), Some(teams), test_indexing_store(), std::env::temp_dir(), None);

        let call = |token: &str, name: &str| {
            Request::builder()
                .method("POST")
                .uri(format!("/libraries/tools/{name}"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({ "slug": "nope", "version": "1" }).to_string()))
                .unwrap()
        };
        let resp = app.clone().oneshot(call(&viewer_token, "scrape_library")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
        assert!(body_json(resp).await["error"].as_str().unwrap().contains("libraries.manage"));
        let resp = app.clone().oneshot(call(&viewer_token, "get_docs")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "a viewer can still read docs");
        let resp = app.clone().oneshot(call(&member_token, "scrape_library")).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "a member may scrape (the unknown slug fails inside the tool, not at the gate)");
    }

    /// Q6 (author decision): on hosted `/mcp`, `unregister_repo`,
    /// `scrape_library` and `sync_changelogs` are Full-only.
    #[tokio::test]
    async fn hosted_mcp_hides_and_refuses_unregister_and_doc_fetching_tools_in_advisor_mode() {
        for full in [false, true] {
            let (store, secrets) = test_state();
            let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
            let (user, token) = signup(&accounts, "dev@example.com");
            let teams = TeamStore::open_in_memory().unwrap();
            if full {
                teams.set_mcp_access_mode(&user.tenant, "full").unwrap();
            }
            let docbrain_dir = tempfile::tempdir().unwrap();
            let app = build_router(store, secrets, None, None, None, docbrain_dir.path().to_path_buf(), Some(accounts), Some(teams), test_indexing_store(), std::env::temp_dir(), None);

            let mut req = mcp_request("tools/list", json!({}), 1);
            req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
            let body = body_json(app.clone().oneshot(req).await.unwrap()).await;
            let names: Vec<&str> = body["result"]["tools"].as_array().unwrap().iter().filter_map(|t| t["name"].as_str()).collect();
            for gated in ["unregister_repo", "scrape_library", "sync_changelogs"] {
                assert_eq!(names.contains(&gated), full, "full={full}, {gated} listed: {names:?}");
            }
            assert!(names.contains(&"register_library"), "register_library stays available in every mode");

            let calls = [("unregister_repo", json!({ "id": "nope" })), ("scrape_library", json!({ "slug": "nope", "version": "1" })), ("sync_changelogs", json!({ "slug": "nope" }))];
            for (i, (name, arguments)) in calls.into_iter().enumerate() {
                let mut req = mcp_request("tools/call", json!({ "name": name, "arguments": arguments }), i as i64 + 2);
                req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
                let body = body_json(app.clone().oneshot(req).await.unwrap()).await;
                let text = body["result"]["content"][0]["text"].as_str().unwrap_or_default();
                assert_eq!(text.contains("requires Full access mode"), !full, "full={full}, {name}: {body:?}");
            }
        }
    }

    /// MCP-side companion to `agentops-api::search`'s
    /// `fifty_four_concurrent_curation_requests_all_succeed_against_a_shared_postgres_pool`
    /// -- the original production incident was specifically a REST/dashboard
    /// action, but the shared-pool fix (`AppState.pg_store`) is generic
    /// infrastructure every store-touching route benefits from, including
    /// `/mcp`. Fires 54 concurrent `tools/call` "status" requests through
    /// the real `/mcp` route against a Postgres-backed router and asserts
    /// every one comes back `isError: false` -- confirming an agent
    /// hammering this endpoint (the actual expected `/mcp` usage pattern,
    /// unlike the human-paced dashboard) doesn't reintroduce the
    /// thundering-herd pool-exhaustion shape either.
    ///
    /// Live against a real local Postgres; skips (not fails) when nothing
    /// is reachable. `#[ignore]`d for the same env-var-mutation reason as
    /// this file's other Postgres-path tests.
    #[tokio::test]
    #[ignore = "mutates the process-global AGENTOPS_DATABASE_URL env var; run in isolation, see doc comment"]
    async fn fifty_four_concurrent_mcp_status_calls_all_succeed_against_a_shared_postgres_pool() {
        let url = std::env::var("AGENTOPS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://postgres:test@localhost:5433/agentops_test".to_string());
        let reachable = { let url = url.clone(); tokio::task::spawn_blocking(move || agentops_mcp::PostgresGraphStore::connect(&url).is_ok()).await.unwrap_or(false) };
        if !reachable {
            eprintln!("skipping fifty_four_concurrent_mcp_status_calls_all_succeed_against_a_shared_postgres_pool: no Postgres reachable at {url}");
            return;
        }

        // SAFETY: guarded by the same reasoning as this file's other
        // Postgres-path `#[ignore]`d tests -- run in isolation.
        unsafe { std::env::set_var("AGENTOPS_DATABASE_URL", &url) };

        let (store, secrets) = test_state();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (user, token) = signup(&accounts, "dev@example.com");
        {
            let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets.as_ref(), &user.tenant, "own-repo").unwrap();
            store.create_ssh_connection(&user.tenant, "own-repo", "git@github.com:acme/own.git", &keypair).unwrap();
        }
        // `spawn_blocking`-wrapped: `build_router` connects to Postgres
        // internally when `AGENTOPS_DATABASE_URL` is set, and this whole
        // test body is itself already async (same reasoning as every other
        // Postgres-path test added this session).
        let app = tokio::task::spawn_blocking(move || build_router(store, secrets, None, None, None, PathBuf::from("unused-docbrain-dir"), Some(accounts), None, test_indexing_store(), std::env::temp_dir(), None)).await.unwrap();

        let handles: Vec<_> = (0..54)
            .map(|i| {
                let app = app.clone();
                let token = token.clone();
                tokio::spawn(async move {
                    let mut req = mcp_request("tools/call", json!({ "name": "status", "arguments": { "path": "own-repo" } }), i);
                    req.headers_mut().insert("authorization", format!("Bearer {token}").parse().unwrap());
                    let resp = app.oneshot(req).await.unwrap();
                    assert_eq!(resp.status(), StatusCode::OK);
                    body_json(resp).await
                })
            })
            .collect();

        let mut errors = Vec::new();
        for h in handles {
            let body = h.await.unwrap();
            if body["result"]["isError"] != false {
                errors.push(body["result"]["content"][0]["text"].as_str().unwrap_or("<no text>").to_string());
            }
        }
        assert!(errors.is_empty(), "expected all 54 concurrent /mcp status calls to succeed with isError: false, got {} errors, first few: {:?}", errors.len(), &errors[..errors.len().min(3)]);

        // SAFETY: guarded by the reasoning above.
        unsafe { std::env::remove_var("AGENTOPS_DATABASE_URL") };
    }

    /// Regression test for a real deploy-time incident: `build_full_router`
    /// is `async` and gets `.await`ed from inside an already-running Tokio
    /// runtime in production (`agentops-server::run`) -- every other test
    /// in this file calls `build_router` with no `AGENTOPS_DATABASE_URL` set, so
    /// none of them exercised the Postgres-connect path from within an
    /// async context. The first version of the Postgres pool/batching plan
    /// connected internally inside `build_router_with_tools_flag` (a sync
    /// fn called directly, unwrapped, from this same async call chain) --
    /// confirmed live: this panicked the whole merged server on deploy with
    /// "Cannot start a runtime from within a runtime" the moment
    /// `AGENTOPS_DATABASE_URL` was set. This test reproduces the exact
    /// shape (an async `#[tokio::test]` calling `build_full_router`, real
    /// Postgres configured) that would have caught it before it ever
    /// reached a real deployment.
    ///
    /// Live against a real local Postgres; skips (not fails) when nothing
    /// is reachable. `#[ignore]`d for the same reason `agentops-mcp::scan`'s
    /// Postgres-path tests are: mutates the process-global
    /// `AGENTOPS_DATABASE_URL`, which every other test in this large suite
    /// implicitly assumes is unset. Run in isolation: `cargo test -p
    /// agentops-heavy-api -- --ignored --test-threads=1
    /// build_full_router_does_not_panic_when_awaited_from_an_already_running_tokio_runtime_with_postgres_configured`.
    #[tokio::test]
    #[ignore = "mutates the process-global AGENTOPS_DATABASE_URL env var; run in isolation, see doc comment"]
    async fn build_full_router_does_not_panic_when_awaited_from_an_already_running_tokio_runtime_with_postgres_configured() {
        let url = std::env::var("AGENTOPS_TEST_DATABASE_URL").unwrap_or_else(|_| "postgres://postgres:test@localhost:5433/agentops_test".to_string());
        // `spawn_blocking`-wrapped for the same reason the fix under test
        // requires it -- this is itself an async test body, so calling
        // `connect()` directly here would panic for the exact bug this test
        // exists to catch, before ever reaching the code under test.
        let reachable = { let url = url.clone(); tokio::task::spawn_blocking(move || agentops_mcp::PostgresGraphStore::connect(&url).is_ok()).await.unwrap_or(false) };
        if !reachable {
            eprintln!("skipping build_full_router_does_not_panic_when_awaited_from_an_already_running_tokio_runtime_with_postgres_configured: no Postgres reachable at {url}");
            return;
        }

        // SAFETY: no other test in this suite runs concurrently with an
        // `#[ignore]`d test under `--test-threads=1`, which this test's own
        // doc comment requires it be run under.
        unsafe {
            std::env::set_var("AGENTOPS_DATABASE_URL", &url);
            std::env::set_var("AGENTOPS_SECRETS_MASTER_KEY", "11".repeat(32));
        }

        let db_dir = tempfile::tempdir().unwrap();
        let result = build_full_router(&db_dir.path().join("heavy-api.sqlite"), true).await;

        unsafe {
            std::env::remove_var("AGENTOPS_DATABASE_URL");
            std::env::remove_var("AGENTOPS_SECRETS_MASTER_KEY");
        }

        assert!(result.is_ok(), "build_full_router must not panic or error when awaited from within an already-running Tokio runtime with Postgres configured: {result:?}");
    }
}
