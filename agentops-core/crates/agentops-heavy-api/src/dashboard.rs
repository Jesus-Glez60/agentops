//! Tenant-scoped equivalents of `agentops-api`'s single-operator dashboard
//! routes (`GET /activity`, `GET /local-search`, `GET /gotchas`,
//! `GET /repos/{id}/nodes/{node_id}`, `POST .../curation`,
//! `GET .../graph` x2, `GET /repos/{id}/docs`) -- backing the web
//! dashboard's Overview/Search/Knowledge Graph/Gotchas/Documentation
//! screens for a real tenant connection instead of `agentops-manifest`'s
//! local scan registry (which a hosted, multi-tenant deployment never
//! populates -- see this crate's root doc comment and
//! `agentops-server`'s doc comment on why the two route sets can't both be
//! mounted).
//!
//! Every handler here composes the exact same free functions
//! `agentops-api`'s own handlers do (`agentops_api::repos::summarize_repo`,
//! `agentops_api::search::connected_nodes`, `agentops_api::subgraph::
//! build_subgraph`/`build_repo_graph`, `agentops_api::repos::matches_bucket`,
//! etc. -- see each module's doc comment for why they're `pub`), just fed a
//! `ConnectionStore`-resolved checkout path (via `tenant_repo::
//! resolve_connection_path`) instead of a manifest-derived one. No new
//! graph/search/subgraph logic is written in this file.
//!
//! Every store-touching handler runs its blocking work inside
//! `tokio::task::spawn_blocking` -- `agentops_mcp::open_store` (and
//! anything that reads through it) can `block_on` an internally-owned
//! Tokio runtime when `AGENTOPS_DATABASE_URL` selects `PostgresGraphStore`
//! (see that store's own doc comment); calling it directly from this
//! already-async handler would panic under a Postgres-backed deployment,
//! the exact bug class this codebase has already hit three times (`/mcp`,
//! `agentops-api`'s `/tools/{name}`, and `indexing.rs`'s `run_job`).

use std::path::PathBuf;

use agentops_accounts::User;
use agentops_embeddings::LocalEmbedder;
use agentops_graph::{NodeKind, NodeProminence};
use agentops_manifest::ManifestEntry;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::tenant_repo::resolve_connection_path;
use crate::{require_session_capability, resolve_tenant, AppState, TenantQuery};

const DEFAULT_TOP_K: usize = 20;

/// Every `Active` connection for `tenant`, paired with its resolved
/// checkout path and `agentops_mcp::repo_name` -- the shared core every
/// handler below starts from, mirroring `agentops_api::repos::
/// open_scanned_repos`'s "skip anything that doesn't actually open" shape
/// but sourced from `ConnectionStore` instead of the manifest.
fn tenant_repo_paths(state: &AppState, tenant: &str) -> anyhow::Result<Vec<(String, PathBuf)>> {
    let store = state.store.lock().unwrap();
    let connections = store.list_connections(tenant)?;
    Ok(connections
        .into_iter()
        .filter(|c| matches!(c.status, agentops_repo_access::store::ConnectionStatus::Active))
        .map(|c| {
            let path = crate::indexing::checkout_path(&state.repo_checkouts_dir, tenant, &c.id);
            let name = agentops_mcp::repo_name(&path);
            (name, path)
        })
        .collect())
}

async fn tenant_and_capability(state: &AppState, user: &Option<axum::Extension<User>>, provided_tenant: Option<&str>) -> Result<String, (StatusCode, Json<Value>)> {
    let tenant = resolve_tenant(user, provided_tenant)?;
    require_session_capability(state, user, &tenant, agentops_teams::CAP_REPOS_VIEW)?;
    Ok(tenant)
}

/// A node route's repo `id`: one of `tenant`'s connections, or `personal`
/// for the signed-in caller's own personal connection (milestone 5), which
/// no other caller can name.
fn resolve_repo_path(state: &AppState, user_id: Option<i64>, tenant: &str, id: &str) -> Result<std::path::PathBuf, String> {
    if id == crate::personal::PERSONAL_ALIAS {
        let user_id = user_id.ok_or("personal memories need a signed-in user or a personal API key")?;
        return crate::personal::personal_path(state, user_id, false)?.ok_or_else(|| "no personal memories yet".to_string());
    }
    resolve_connection_path(state, tenant, id)
}

/// `GET /activity` -- tenant's connections' recent scan history, same shape
/// as `agentops-api`'s `activity_json`.
pub(crate) async fn activity_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, Query(q): Query<TenantQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<agentops_api::repos::ActivityEvent>> {
        let repos = tenant_repo_paths(&state, &tenant)?;
        let mut events = Vec::new();
        for (name, path) in repos {
            let Ok(store) = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path) else { continue };
            if let Ok(Some(scan)) = store.latest_scan(&name) {
                events.push(agentops_api::repos::ActivityEvent {
                    repo: name,
                    started_at: scan.started_at,
                    files_added: scan.files_added,
                    files_changed: scan.files_changed,
                    files_removed: scan.files_removed,
                    symbols_added: scan.symbols_added,
                    symbols_changed: scan.symbols_changed,
                    symbols_removed: scan.symbols_removed,
                });
            }
        }
        events.sort_by(|a, b| b.started_at.cmp(&a.started_at));
        events.truncate(20);
        Ok(events)
    })
    .await;

    match result {
        Ok(Ok(events)) => (StatusCode::OK, Json(json!({ "activity": events }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct LocalSearchQuery {
    tenant: Option<String>,
    q: String,
    /// Comma-separated connection ids/URLs; omitted or empty means "every
    /// one of the tenant's own connections" -- never able to reach another
    /// tenant's data even if a caller guesses an id, since resolution below
    /// is always scoped to the caller's own tenant.
    repos: Option<String>,
    kind: Option<String>,
    top_k: Option<usize>,
}

/// `GET /local-search` -- tenant-scoped hybrid search (dense + lexical +
/// exact name, `agentops_retrieval::search_hybrid`, the same ranking MCP
/// `local_semantic_search` uses). Dense-only search found nothing on repos
/// indexed the normal hosted way, since that path stores no embeddings.
/// `similarity` carries `HybridHit::relevance`.
pub(crate) async fn local_search_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, Query(q): Query<LocalSearchQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let top_k = q.top_k.unwrap_or(DEFAULT_TOP_K);
    let repo_filter: Option<Vec<String>> = q.repos.as_deref().map(|s| s.split(',').map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect());
    let kind_filter: Result<Vec<NodeKind>, String> =
        q.kind.as_deref().map(|s| s.split(',').map(str::trim).filter(|p| !p.is_empty()).map(|k| agentops_api::parse_kind(k).ok_or_else(|| k.to_string())).collect()).unwrap_or(Ok(Vec::new()));
    let kinds = match kind_filter {
        Ok(k) => k,
        Err(bad) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": format!("invalid 'kind': {bad:?}") }))),
    };
    let kind_passes: Vec<Option<NodeKind>> = if kinds.is_empty() { vec![None] } else { kinds.into_iter().map(Some).collect() };
    let query_text = q.q.clone();

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<agentops_api::search::SearchResult>> {
        let mut repos = tenant_repo_paths(&state, &tenant)?;
        if let Some(names) = &repo_filter {
            // Filter by either the resolved repo name or the raw connection
            // ref (id/URL) -- resolved separately via resolve_connection_path
            // per requested ref, same tenant-scoped safety property `/mcp`
            // already has (an unresolvable ref for this tenant is just
            // dropped, not treated as a literal name/path).
            let resolved: Vec<String> = names.iter().filter_map(|r| resolve_connection_path(&state, &tenant, r).ok()).map(|p| agentops_mcp::repo_name(&p)).collect();
            repos.retain(|(name, _)| resolved.contains(name));
        }

        let mut hits: Vec<agentops_api::search::SearchResult> = Vec::new();
        for (name, path) in &repos {
            let Ok(store) = agentops_mcp::resolve_store(state.pg_store.as_ref(), path) else { continue };
            for kind in &kind_passes {
                for hit in agentops_retrieval::search_hybrid(store.as_ref(), &LocalEmbedder, name, &query_text, top_k, *kind, false, None)? {
                    let relevance = hit.relevance();
                    let mut result = agentops_api::search::node_to_result(name, hit.node, 0.0);
                    result.similarity = relevance;
                    hits.push(result);
                }
            }
        }
        // Merges the per-repo lists, keeping the same curation demotion
        // `search_hybrid` applies within one repo.
        hits.sort_by(|a, b| {
            let rank_a = a.similarity * agentops_graph::prominence_rank_multiplier(a.prominence) as f32;
            let rank_b = b.similarity * agentops_graph::prominence_rank_multiplier(b.prominence) as f32;
            rank_b.partial_cmp(&rank_a).unwrap_or(std::cmp::Ordering::Equal)
        });
        hits.truncate(top_k);
        Ok(hits)
    })
    .await;

    match result {
        Ok(Ok(results)) => (StatusCode::OK, Json(json!({ "results": results }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

/// `GET /repos/{id}/nodes/{node_id}` -- `{id}` resolved the same way
/// `/repos/{id}/verify` etc. already are.
pub(crate) async fn node_detail_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath((id, node_id)): AxumPath<(String, i64)>, Query(q): Query<TenantQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<agentops_api::search::NodeDetail>> {
        let path = match resolve_connection_path(&state, &tenant, &id) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let repo = agentops_mcp::repo_name(&path);
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        let Some(node) = store.get_node(&repo, node_id)? else { return Ok(None) };
        let connected = agentops_api::search::connected_nodes(store.as_ref(), &repo, node_id)?;
        Ok(Some(agentops_api::search::NodeDetail {
            id: node.id,
            kind: node.kind,
            repo,
            path: node.path,
            name: node.name,
            container: node.container,
            start_line: node.start_line,
            end_line: node.end_line,
            content: node.content,
            curated: node.curated,
            prominence: node.prominence,
            curation_reason: node.curation_reason,
            applies_to: node.applies_to,
            connected,
        }))
    })
    .await;

    match result {
        Ok(Ok(Some(detail))) => (StatusCode::OK, Json(serde_json::to_value(detail).unwrap())),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, Json(json!({ "error": "no such node" }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

#[derive(Deserialize)]
pub(crate) struct SimilarityQuery {
    #[serde(default)]
    tenant: Option<String>,
    /// Comma-separated node ids. `#[serde(default)]` for the same reason
    /// as `TenantQuery::tenant`: an absent query string must not 400.
    #[serde(default)]
    to: String,
}

/// `GET /repos/{id}/nodes/{node_id}/similarity?to=a,b` -- the cosine
/// between `node_id`'s stored vector and each listed node's, read from the
/// store (no model is loaded). `SimilarTo` edges keep no score, so this is
/// how `agentops recall-eval --remote` tells an equivalent memory from a
/// miss. A listed id that doesn't exist or has no vector is left out of
/// `scores`, as is everything when `node_id` itself has none.
pub(crate) async fn node_similarity_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath((id, node_id)): AxumPath<(String, i64)>, Query(q): Query<SimilarityQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let to: Vec<i64> = q.to.split(',').filter_map(|s| s.trim().parse().ok()).collect();

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<serde_json::Map<String, Value>>> {
        let path = match resolve_connection_path(&state, &tenant, &id) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let repo = agentops_mcp::repo_name(&path);
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        let mut scores = serde_json::Map::new();
        let Some(source) = store.get_embedding(&repo, node_id)? else { return Ok(Some(scores)) };
        for other in to {
            if let Some(vector) = store.get_embedding(&repo, other)? {
                scores.insert(other.to_string(), json!(agentops_graph::similarity::cosine(&source, &vector)));
            }
        }
        Ok(Some(scores))
    })
    .await;

    match result {
        Ok(Ok(Some(scores))) => (StatusCode::OK, Json(json!({ "scores": scores }))),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, Json(json!({ "error": "no such repo connection" }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

/// Writes one curation action to the tenant's audit log (milestone 2, ADR
/// 0050: every curation is logged, not only team actions). The actor is
/// the session's or personal API key's user; the instance-wide key has
/// none, so the row's actor is NULL and `via` says so. Best effort: no
/// teams store, or a failed write, never fails the curation itself.
fn audit_curation(state: &AppState, tenant: &str, user: &Option<axum::Extension<User>>, action: &str, target: &str, mut metadata: Value) {
    let Some(teams) = &state.teams else {
        eprintln!("agentops: no teams store, so {action} on {target} isn't audit-logged");
        return;
    };
    let actor = user.as_ref().map(|axum::Extension(u)| u.id);
    if actor.is_none() {
        metadata["via"] = json!("instance_api_key");
    }
    if let Err(e) = teams.lock().unwrap().record_audit_event(tenant, actor, action, Some(target), None, &metadata.to_string()) {
        eprintln!("agentops: audit log write for {action} on {target} failed: {e:#}");
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct SetNodeKindBody {
    /// `gotcha`, `decision` or `knowledge` (a `Note`).
    kind: String,
}

/// `POST /repos/{id}/nodes/{node_id}/kind` -- the Gotchas workspace's "set
/// kind" on a memory, typically a `NeedsReview` one the importer couldn't
/// classify. Changes the node's kind in place and rewrites its note file's
/// frontmatter `type:` in the connection's notes folder (ADR 0045), or the
/// next reindex would ingest the file as a second node of the old kind.
/// Only memory nodes (gotcha, decision, note) can change kind.
pub(crate) async fn set_node_kind_json(
    State(state): State<AppState>,
    user: Option<axum::Extension<User>>,
    AxumPath((id, node_id)): AxumPath<(String, i64)>,
    Query(q): Query<TenantQuery>,
    Json(body): Json<SetNodeKindBody>,
) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let (kind, note_type) = match body.kind.as_str() {
        "gotcha" => (NodeKind::Gotcha, "gotcha"),
        "decision" => (NodeKind::Decision, "decision"),
        "knowledge" => (NodeKind::Note, "knowledge"),
        other => return (StatusCode::BAD_REQUEST, Json(json!({ "error": format!("invalid 'kind': {other:?} (expected gotcha, decision or knowledge)") }))),
    };

    let audit_state = state.clone();
    let audit_tenant = tenant.clone();
    let audit_target = format!("{id}/nodes/{node_id}");
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Result<(), (StatusCode, String)>> {
        let path = match resolve_connection_path(&state, &tenant, &id) {
            Ok(p) => p,
            Err(_) => return Ok(Err((StatusCode::NOT_FOUND, "no such node".into()))),
        };
        let repo = agentops_mcp::repo_name(&path);
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        let Some(node) = store.get_node(&repo, node_id)? else {
            return Ok(Err((StatusCode::NOT_FOUND, "no such node".into())));
        };
        if !matches!(node.kind, NodeKind::Gotcha | NodeKind::Decision | NodeKind::Note) {
            return Ok(Err((StatusCode::BAD_REQUEST, format!("only gotchas, decisions and notes change kind, not a {}", node.kind.as_db_str()))));
        }
        if let Some(rel) = node.path.as_deref().and_then(|p| p.strip_prefix("vault:")) {
            let file = crate::indexing::notes_dir_for_checkout(&path).join(rel);
            if let Ok(content) = std::fs::read_to_string(&file) {
                std::fs::write(&file, agentops_notes::with_frontmatter_type(&content, note_type))?;
            }
        }
        store.set_node_kind(&repo, node_id, kind)?;
        Ok(Ok(()))
    })
    .await;

    match result {
        Ok(Ok(Ok(()))) => {
            audit_curation(&audit_state, &audit_tenant, &user, "node_kind_set", &audit_target, json!({ "kind": note_type }));
            (StatusCode::OK, Json(json!({ "id": node_id, "kind": note_type })))
        }
        Ok(Ok(Err((status, error)))) => (status, Json(json!({ "error": error }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct SetCurationBody {
    prominence: String,
    reason: Option<String>,
}

fn parse_prominence(s: &str) -> Option<NodeProminence> {
    match s {
        "full" => Some(NodeProminence::Full),
        "reduced" => Some(NodeProminence::Reduced),
        "pinned" => Some(NodeProminence::Pinned),
        "needs_review" => Some(NodeProminence::NeedsReview),
        _ => None,
    }
}

/// `POST /repos/{id}/nodes/{node_id}/curation` -- path resolution mirrors
/// `node_detail_json` exactly. Gated only by `repos.view` (via
/// `tenant_and_capability`), on purpose: any authorized member may curate,
/// since the knowledge comes from working on the codebase (author decision,
/// 2026-10-13). `gotchas.resolve` in the permissions matrix is not checked.
pub(crate) async fn set_curation_json(
    State(state): State<AppState>,
    user: Option<axum::Extension<User>>,
    AxumPath((id, node_id)): AxumPath<(String, i64)>,
    Query(q): Query<TenantQuery>,
    Json(body): Json<SetCurationBody>,
) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let Some(prominence) = parse_prominence(&body.prominence) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": format!("invalid 'prominence': {:?}", body.prominence) })));
    };
    let reason = body.reason.as_deref().map(str::trim).filter(|r| !r.is_empty());
    if prominence.requires_reason() && reason.is_none() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "'reason' is required (non-empty) when prominence is 'reduced' or 'needs_review'" })));
    }
    let reason = reason.map(str::to_string);

    let audit_state = state.clone();
    let audit_tenant = tenant.clone();
    let audit_target = format!("{id}/nodes/{node_id}");
    let audit_metadata = json!({ "prominence": prominence.as_db_str(), "reason": reason });
    // `Some(false)`: a consolidation proposal still waiting, which only
    // accept/reject may decide (they supersede or delete; curation alone
    // would make it recallable with its sources still shown).
    let user_id = user.as_ref().map(|u| u.id);
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<bool>> {
        let path = match resolve_repo_path(&state, user_id, &tenant, &id) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let repo = agentops_mcp::repo_name(&path);
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        if store.get_node(&repo, node_id)?.is_none() {
            return Ok(None);
        }
        if store.proposals(&repo)?.iter().any(|p| p.proposal_id == node_id && p.state == "proposed") {
            return Ok(Some(false));
        }
        store.set_curation(&repo, node_id, prominence, reason.as_deref())?;
        Ok(Some(true))
    })
    .await;

    if matches!(result, Ok(Ok(Some(true)))) {
        audit_curation(&audit_state, &audit_tenant, &user, "node_curated", &audit_target, audit_metadata);
    }
    match result {
        Ok(Ok(Some(true))) => (StatusCode::OK, Json(json!({ "id": node_id, "prominence": prominence }))),
        Ok(Ok(Some(false))) => (StatusCode::CONFLICT, Json(json!({ "error": "this is a consolidation proposal: accept or reject it" }))),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, Json(json!({ "error": "no such node" }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct SubgraphQuery {
    tenant: Option<String>,
    mode: String,
    depth: Option<u32>,
    kind: Option<String>,
}

/// `GET /repos/{id}/nodes/{node_id}/graph` -- reuses
/// `agentops_api::subgraph::build_subgraph` unchanged.
pub(crate) async fn subgraph_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath((id, node_id)): AxumPath<(String, i64)>, Query(q): Query<SubgraphQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let depth = q.depth.unwrap_or(2).clamp(1, 4);
    let kind_filter: Result<Vec<NodeKind>, String> =
        q.kind.as_deref().map(|s| s.split(',').map(str::trim).filter(|p| !p.is_empty()).map(|k| agentops_api::parse_kind(k).ok_or_else(|| k.to_string())).collect()).unwrap_or(Ok(Vec::new()));
    let kinds = match kind_filter {
        Ok(k) => k,
        Err(bad) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": format!("invalid 'kind': {bad:?}") }))),
    };
    let mode = q.mode.clone();

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<agentops_api::subgraph::SubgraphResponse>> {
        let path = match resolve_connection_path(&state, &tenant, &id) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let repo = agentops_mcp::repo_name(&path);
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        agentops_api::subgraph::build_subgraph(store.as_ref(), &repo, node_id, &mode, depth, &kinds)
    })
    .await;

    match result {
        Ok(Ok(Some(subgraph))) => (StatusCode::OK, Json(serde_json::to_value(subgraph).unwrap())),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, Json(json!({ "error": "no such node, or invalid mode" }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct RepoGraphQuery {
    tenant: Option<String>,
    kind: Option<String>,
}

/// `GET /repos/{id}/graph` -- reuses `agentops_api::subgraph::build_repo_graph`.
pub(crate) async fn repo_graph_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<RepoGraphQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let kind_filter: Result<Vec<NodeKind>, String> =
        q.kind.as_deref().map(|s| s.split(',').map(str::trim).filter(|p| !p.is_empty()).map(|k| agentops_api::parse_kind(k).ok_or_else(|| k.to_string())).collect()).unwrap_or(Ok(Vec::new()));
    let kinds = match kind_filter {
        Ok(k) => k,
        Err(bad) => return (StatusCode::BAD_REQUEST, Json(json!({ "error": format!("invalid 'kind': {bad:?}") }))),
    };

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<agentops_api::subgraph::RepoGraphResponse>> {
        let path = match resolve_connection_path(&state, &tenant, &id) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let repo = agentops_mcp::repo_name(&path);
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        Ok(Some(agentops_api::subgraph::build_repo_graph(store.as_ref(), &repo, &kinds)?))
    })
    .await;

    match result {
        Ok(Ok(Some(graph))) => (StatusCode::OK, Json(serde_json::to_value(graph).unwrap())),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, Json(json!({ "error": "no such repo connection" }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

/// `GET /repos/{id}/usage` -- Module 8's usage/knowledge-reuse dashboard
/// card, reusing `agentops_api::usage::usage_summary` exactly (see that
/// module's doc comment for the aggregation/estimate approach).
pub(crate) async fn usage_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<agentops_api::usage::UsageSummary>> {
        let path = match resolve_connection_path(&state, &tenant, &id) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let repo = agentops_mcp::repo_name(&path);
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        Ok(Some(agentops_api::usage::usage_summary(store.as_ref(), &repo)?))
    })
    .await;

    match result {
        Ok(Ok(Some(summary))) => (StatusCode::OK, Json(serde_json::to_value(summary).unwrap())),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, Json(json!({ "error": "no such repo connection" }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct UsageSyncEntry {
    session_id: String,
    model: String,
    input_tokens: i64,
    output_tokens: i64,
    cache_read_tokens: i64,
    cache_write_tokens: i64,
    cost_estimate_usd: f64,
    /// Absent from CLIs older than this field -- defaults to 0 ("unknown").
    #[serde(default)]
    peak_context_tokens: i64,
    session_started_at: String,
    session_ended_at: String,
}

#[derive(Debug, Deserialize)]
pub(crate) struct UsageSyncBody {
    entries: Vec<UsageSyncEntry>,
    /// Per-session token breakdowns; absent from CLIs older than this field.
    #[serde(default)]
    reports: Vec<agentops_graph::NewSessionReport>,
}

/// `POST /repos/{id}/usage/sync` -- the hosted counterpart to
/// `agentops-cli usage sync`'s local-store path (`GraphStore::
/// upsert_session_usage` directly): a repo connected via `agentops connect
/// --remote` has no local graph store worth writing to, so the CLI pushes
/// its parsed Claude Code JSONL entries here instead, authenticated with
/// the same personal API key `connect_remote`'s device-login/`--api-key`
/// flow already obtained (see `require_api_key_or_session`, which this
/// router's blanket `.layer()` already applies -- no `/mcp`-only
/// `require_tenant_auth` needed here, since a personal API key is exactly
/// what that middleware also accepts).
pub(crate) async fn usage_sync_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>, Json(body): Json<UsageSyncBody>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<usize>> {
        let path = match resolve_connection_path(&state, &tenant, &id) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let repo = agentops_mcp::repo_name(&path);
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        for entry in &body.entries {
            store.upsert_session_usage(agentops_graph::NewSessionUsage {
                repo: repo.clone(),
                session_id: entry.session_id.clone(),
                model: entry.model.clone(),
                input_tokens: entry.input_tokens,
                output_tokens: entry.output_tokens,
                cache_read_tokens: entry.cache_read_tokens,
                cache_write_tokens: entry.cache_write_tokens,
                cost_estimate_usd: entry.cost_estimate_usd,
                peak_context_tokens: entry.peak_context_tokens,
                session_started_at: entry.session_started_at.clone(),
                session_ended_at: entry.session_ended_at.clone(),
            })?;
        }
        for report in &body.reports {
            // `repo` comes from the resolved connection, never the wire.
            store.upsert_session_report(agentops_graph::NewSessionReport { repo: repo.clone(), ..report.clone() })?;
        }
        Ok(Some(body.entries.len()))
    })
    .await;

    match result {
        Ok(Ok(Some(synced))) => (StatusCode::OK, Json(json!({ "synced": synced }))),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, Json(json!({ "error": "no such repo connection" }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

/// The embedder the server's hooks recall by meaning with. The model stays
/// loaded in this long-running process (warmed at startup by
/// `agentops-server`), unlike a local hook process, which never loads it
/// (ADR 0052).
static SERVER_EMBEDDER: LocalEmbedder = LocalEmbedder;

/// `POST /repos/{id}/hooks/{event}` -- the hosted half of `agentops
/// hook-capture`. A repo connected via `agentops connect --remote` forwards
/// each Claude Code hook payload here instead of opening a local graph, and
/// this runs the exact function the local path runs
/// (`agentops_mcp::hooks::handle`) against the connection's store, so the
/// two can't drift. The repo comes from the resolved connection, never from
/// the payload. Replies `{"output": <hook stdout JSON or null>}`. Same
/// personal-API-key auth as `usage_sync_json`.
pub(crate) async fn hook_event_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath((id, event)): AxumPath<(String, String)>, Query(q): Query<TenantQuery>, Json(payload): Json<Value>) -> (StatusCode, Json<Value>) {
    // A host-neutral name (`prompt.submit`, H3) is accepted too.
    let Some(event) = agentops_mcp::hooks::canonical_event(&event).filter(|e| agentops_mcp::hooks::STORE_EVENTS.contains(e)) else {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": format!("unknown hook event '{event}'") })));
    };
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };

    let user_id = user.as_ref().map(|u| u.id);
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<(Option<Value>, Option<bool>)>> {
        let path = match resolve_connection_path(&state, &tenant, &id) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let repo = agentops_mcp::repo_name(&path);
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        // The caller's personal memories join recall here (milestone 5);
        // never created by a hook, only found. Only on the shared Postgres
        // store: on SQLite they live in their own checkout's graph.db, and
        // this one store would read and write the work repo's file instead.
        let personal = user_id.filter(|_| state.pg_store.is_some()).and_then(|uid| crate::personal::personal_path(&state, uid, false).ok().flatten()).map(|p| agentops_mcp::repo_name(&p));
        // A retry of an event this server has seen (H3) runs nothing: it
        // gets the first call's reply, or none while that call still runs.
        let key = payload.get(agentops_mcp::hooks::EVENT_ID_FIELD).and_then(Value::as_str).filter(|k| !k.is_empty());
        if let Some(key) = key {
            match store.claim_hook_reply(&repo, key)? {
                agentops_graph::HookClaim::New => {}
                agentops_graph::HookClaim::Pending => return Ok(Some((None, None))),
                agentops_graph::HookClaim::Done(output) => return Ok(Some((output.and_then(|o| serde_json::from_str(&o).ok()), handoff_bound(store.as_ref(), &repo, &payload)?))),
            }
        }
        let output = match agentops_mcp::hooks::handle_with_personal(store.as_ref(), &repo, personal.as_deref(), event, &payload, Some(&SERVER_EMBEDDER)) {
            Ok(output) => agentops_mcp::hooks::with_protocol_warning(event, &payload, output),
            Err(e) => {
                if let Some(key) = key {
                    store.release_hook_reply(&repo, key)?;
                }
                return Err(e);
            }
        };
        if let Some(key) = key {
            store.finish_hook_reply(&repo, key, output.as_ref().map(Value::to_string).as_deref())?;
        }
        Ok(Some((output, handoff_bound(store.as_ref(), &repo, &payload)?)))
    })
    .await;

    match result {
        // Session start also says what this server offers (H3), and whether
        // a presented handoff receipt was taken (H4), beside the hook
        // output, so neither host's strict output schema ever sees them.
        Ok(Ok(Some((output, bound)))) if event == "sessionstart" => (StatusCode::OK, Json(json!({ "output": output, "capabilities": agentops_mcp::hooks::capabilities(), "handoff_bound": bound }))),
        Ok(Ok(Some((output, _)))) => (StatusCode::OK, Json(json!({ "output": output }))),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, Json(json!({ "error": "no such repo connection" }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

/// For a session start that presented a handoff receipt: whether the
/// receipt is now bound to this session. `None` when none was presented.
fn handoff_bound(store: &dyn agentops_graph::GraphStore, repo: &str, payload: &Value) -> anyhow::Result<Option<bool>> {
    let (Some(receipt), Some(session)) = (payload.get(agentops_mcp::handoff::RECEIPT_FIELD), payload.get("session_id").and_then(Value::as_str)) else { return Ok(None) };
    let Some(id) = receipt.get("receipt_id").and_then(Value::as_i64) else { return Ok(Some(false)) };
    Ok(Some(agentops_mcp::handoff::is_bound_to(store, repo, id, session)?))
}

#[derive(Deserialize)]
pub(crate) struct SetNodeTitleBody {
    title: String,
}

/// `POST /repos/{id}/nodes/{node_id}/title` -- renames a gotcha, decision
/// or note in place through `agentops_mcp::retitle_note` (id, edges, tags,
/// curation and vector kept; its note file in the checkout moves too).
/// `agentops import-memory --retitle` uses it to replace slug titles with
/// descriptions. Audit-logged like every curation action.
pub(crate) async fn set_node_title_json(
    State(state): State<AppState>,
    user: Option<axum::Extension<User>>,
    AxumPath((id, node_id)): AxumPath<(String, i64)>,
    Query(q): Query<TenantQuery>,
    Json(body): Json<SetNodeTitleBody>,
) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let title = body.title.trim().to_string();
    if title.is_empty() {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "'title' can't be empty" })));
    }

    let audit_state = state.clone();
    let audit_tenant = tenant.clone();
    let audit_target = format!("{id}/nodes/{node_id}");
    let new_title = title.clone();
    let user_id = user.as_ref().map(|u| u.id);
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Result<(Option<String>, bool), (StatusCode, String)>> {
        let path = match resolve_repo_path(&state, user_id, &tenant, &id) {
            Ok(p) => p,
            Err(_) => return Ok(Err((StatusCode::NOT_FOUND, "no such node".into()))),
        };
        let repo = agentops_mcp::repo_name(&path);
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        let Some(node) = store.get_node(&repo, node_id)? else {
            return Ok(Err((StatusCode::NOT_FOUND, "no such node".into())));
        };
        if !matches!(node.kind, NodeKind::Gotcha | NodeKind::Decision | NodeKind::Note) {
            return Ok(Err((StatusCode::BAD_REQUEST, format!("only gotchas, decisions and notes are retitled, not a {}", node.kind.as_db_str()))));
        }
        match agentops_mcp::retitle_note(store.as_ref(), &repo, &crate::indexing::notes_dir_for_checkout(&path), node_id, &title) {
            Ok(changed) => Ok(Ok((node.name, changed))),
            Err(e) => Ok(Err((StatusCode::CONFLICT, e.to_string()))),
        }
    })
    .await;

    match result {
        Ok(Ok(Ok((old, changed)))) => {
            if changed {
                audit_curation(&audit_state, &audit_tenant, &user, "node_retitled", &audit_target, json!({ "from": old, "to": new_title }));
            }
            (StatusCode::OK, Json(json!({ "id": node_id, "title": new_title, "changed": changed })))
        }
        Ok(Ok(Err((status, error)))) => (status, Json(json!({ "error": error }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

/// Most pointers `POST /repos/{id}/recall` returns.
const RECALL_DEEP_MAX: usize = 50;

#[derive(Deserialize)]
pub(crate) struct RecallBody {
    prompt: String,
    #[serde(default)]
    limit: Option<usize>,
}

/// `POST /repos/{id}/recall` -- the ranked recall pointers for `prompt`
/// from the same retrieval call the prompt hook makes, but deeper than a
/// seed (up to `RECALL_DEEP_MAX`) and without recording anything in the
/// session. `agentops recall-eval` uses it to tell a memory ranked just
/// below the seed from one recall never finds.
pub(crate) async fn recall_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>, Json(body): Json<RecallBody>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let limit = body.limit.unwrap_or(RECALL_DEEP_MAX).min(RECALL_DEEP_MAX);

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Vec<Value>>> {
        let path = match resolve_connection_path(&state, &tenant, &id) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let repo = agentops_mcp::repo_name(&path);
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        let pointers = agentops_retrieval::recall_seed_with(store.as_ref(), &repo, &body.prompt, limit, &Default::default(), Some(&SERVER_EMBEDDER))?;
        Ok(Some(pointers.into_iter().map(|p| json!({ "node_id": p.node_id, "kind": p.kind.as_db_str(), "title": p.title, "reason": p.reason })).collect()))
    })
    .await;

    match result {
        Ok(Ok(Some(pointers))) => (StatusCode::OK, Json(json!({ "pointers": pointers }))),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, Json(json!({ "error": "no such repo connection" }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

#[derive(Deserialize)]
pub(crate) struct WorkRecallBody {
    cue: agentops_retrieval::work_recall::WorkCue,
    #[serde(default)]
    sources: agentops_retrieval::work_recall::CueSources,
    #[serde(default)]
    limit: Option<usize>,
}

/// `POST /repos/{id}/work-recall` -- the candidates one work cue (a file or
/// an error) reaches, ranked, from the same resolution the `PostToolUse`
/// hook runs (`agentops_retrieval::work_recall::resolve_cue`), up to
/// `RECALL_DEEP_MAX`, recording nothing. `agentops work-recall-eval` scores
/// its cases against it.
pub(crate) async fn work_recall_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>, Json(body): Json<WorkRecallBody>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let limit = body.limit.unwrap_or(RECALL_DEEP_MAX).min(RECALL_DEEP_MAX);

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Vec<Value>>> {
        let path = match resolve_connection_path(&state, &tenant, &id) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let repo = agentops_mcp::repo_name(&path);
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        let candidates = agentops_retrieval::work_recall::resolve_cue(store.as_ref(), &repo, &body.cue, body.sources, Some(&SERVER_EMBEDDER))?;
        Ok(Some(candidates.into_iter().take(limit).map(|c| json!({ "node_id": c.pointer.node_id, "kind": c.pointer.kind.as_db_str(), "title": c.pointer.title, "reason": c.pointer.reason, "score": c.score })).collect()))
    })
    .await;

    match result {
        Ok(Ok(Some(candidates))) => (StatusCode::OK, Json(json!({ "candidates": candidates }))),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, Json(json!({ "error": "no such repo connection" }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

#[derive(Deserialize)]
pub(crate) struct WorkRecallReplayBody {
    #[serde(default)]
    events: Vec<agentops_mcp::work_recall::LoggedEvent>,
    steps: Vec<agentops_mcp::work_recall::ReplayStep>,
    #[serde(default)]
    min_score: Option<f64>,
    /// Cue sources for the ablation (milestone 3b revision 1); all by default.
    #[serde(default)]
    sources: agentops_retrieval::work_recall::CueSources,
    /// Replay as if the cues came from this host (milestone 4): an error
    /// cue then skips memories scoped to others.
    #[serde(default)]
    client_host: Option<String>,
}

/// `POST /repos/{id}/work-recall/replay` -- runs a chunk of a past
/// session's steps (cues, prompts, compactions) through the hook's own
/// work-time recall (`agentops_mcp::work_recall::replay`) against an
/// in-memory event log, never the store's. The caller passes the log the
/// previous chunk returned, so a long session replays in several requests.
/// Replies `{events, injections}`.
pub(crate) async fn work_recall_replay_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>, Json(body): Json<WorkRecallReplayBody>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Value>> {
        let path = match resolve_connection_path(&state, &tenant, &id) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let repo = agentops_mcp::repo_name(&path);
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        let mut log = agentops_mcp::work_recall::MemoryLog::from_logged(&body.events);
        let mut settings = agentops_mcp::work_recall::Settings::default();
        if let Some(min) = body.min_score {
            settings.min_score = min;
        }
        settings.sources = body.sources;
        let host = body.client_host.as_deref().and_then(agentops_mcp::hooks::normalize_host);
        settings.client_host = host.as_deref();
        let injections = agentops_mcp::work_recall::replay(store.as_ref(), &repo, &mut log, &body.steps, Some(&SERVER_EMBEDDER), settings)?;
        Ok(Some(json!({ "events": log.to_logged(), "injections": injections })))
    })
    .await;

    match result {
        Ok(Ok(Some(reply))) => (StatusCode::OK, Json(reply)),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, Json(json!({ "error": "no such repo connection" }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

#[derive(Deserialize)]
pub(crate) struct ClassifyMemoriesBody {
    #[serde(default)]
    offset: usize,
    /// Ask the tenant's LLM too. Off by default: on the labelled memories
    /// the title words hid no useful memory while Groq and Haiku hid 3-5,
    /// so an LLM only proposes, for a person to review (2026-10-22).
    #[serde(default)]
    llm: bool,
    #[serde(default)]
    limit: Option<usize>,
}

#[derive(serde::Deserialize)]
pub(crate) struct ClassifyKindBody {
    title: String,
    body: String,
}

/// `POST /memories/classify-kind` -- one MEMORY.md entry's kind (semantic,
/// episodic, procedural, or `null` for none) and the model's confidence,
/// judged with the org's own Anthropic or Groq credential
/// (`resolve_judge_config`), writing nothing. `import-memory --llm-classify`
/// calls it for entries no type, prefix or heuristic settles, so the laptop
/// needs no LLM key (milestone 5). 409 when the org has no key.
pub(crate) async fn classify_memory_kind_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, Query(q): Query<TenantQuery>, Json(body): Json<ClassifyKindBody>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let config = {
        let credentials = state.credentials.lock().unwrap();
        crate::resolve_judge_config(&credentials, state.secrets.as_ref(), &tenant)
    };
    let Some(config) = config else {
        return (StatusCode::CONFLICT, Json(json!({ "error": "this organization has no LLM key (Anthropic or Groq) to judge with" })));
    };
    let (provider, model) = (config.provider.name().to_string(), config.model.clone());
    match tokio::task::spawn_blocking(move || agentops_llm::classify_memory_kind(&config, &body.title, &body.body)).await {
        Ok(Ok((kind, confidence))) => (StatusCode::OK, Json(json!({ "memory_kind": kind, "confidence": confidence, "provider": provider, "model": model }))),
        Ok(Err(e)) => (StatusCode::BAD_GATEWAY, Json(json!({ "error": format!("{e:#}") }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

/// Most memories one classify request judges: each may cost an LLM call,
/// so the CLI pages through a repo instead of holding one request open.
const CLASSIFY_PAGE_MAX: usize = 50;

/// `POST /repos/{id}/memories/classify` -- proposes a class for a page of
/// the repo's gotchas, decisions and notes (ADR 0054), writing nothing.
/// A progress title is settled by its words, the rest stay durable. With
/// `llm: true`, the rest get one LLM call each when the tenant has an
/// Anthropic or Groq credential (`resolve_judge_config`); `judge` says
/// which decided. `agentops classify-memories` pages through it, shows
/// the author the proposals, and only then assigns them.
pub(crate) async fn classify_memories_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>, Json(body): Json<ClassifyMemoriesBody>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let llm = {
        let credentials = state.credentials.lock().unwrap();
        if body.llm { crate::resolve_judge_config(&credentials, state.secrets.as_ref(), &tenant) } else { None }
    };
    let limit = body.limit.unwrap_or(CLASSIFY_PAGE_MAX).min(CLASSIFY_PAGE_MAX);

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Value>> {
        let path = match resolve_connection_path(&state, &tenant, &id) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let repo = agentops_mcp::repo_name(&path);
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        let mut memories = Vec::new();
        for &kind in agentops_graph::similarity::MEMORY_KINDS {
            memories.extend(store.nodes_by_kind(&repo, kind)?);
        }
        memories.sort_by_key(|n| n.id);
        let total = memories.len();
        let mut proposals = Vec::new();
        // A failed judgment (rate limit, a provider error) falls back to the
        // title words for that memory and is reported, so one bad call
        // doesn't abort a paced run over the whole repo.
        let mut judge_errors = Vec::new();
        for node in memories.into_iter().skip(body.offset).take(limit) {
            let title = node.name.clone().unwrap_or_default();
            let judged = llm.as_ref().map(|config| agentops_llm::classify_memory_class(config, node.kind, &title, node.content.as_deref().unwrap_or("")));
            let (class, until) = match judged {
                Some(Ok(verdict)) => verdict,
                Some(Err(e)) => {
                    judge_errors.push(json!({ "node_id": node.id, "error": e.to_string() }));
                    (agentops_notes::heuristic_class(node.kind, &title).0, None)
                }
                None => (agentops_notes::heuristic_class(node.kind, &title).0, None),
            };
            proposals.push(json!({ "node_id": node.id, "kind": node.kind.as_db_str(), "title": title, "current": node.memory_class.as_db_str(), "memory_class": class.as_db_str(), "class_until": until }));
        }
        let judge = llm.as_ref().map(|c| c.provider.name().to_string()).unwrap_or_else(|| "heuristic".to_string());
        Ok(Some(json!({ "total": total, "offset": body.offset, "judge": judge, "judge_errors": judge_errors, "proposals": proposals })))
    })
    .await;

    match result {
        Ok(Ok(Some(reply))) => (StatusCode::OK, Json(reply)),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, Json(json!({ "error": "no such repo connection" }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

#[derive(Deserialize)]
pub(crate) struct MemoryScopeAssignment {
    node_id: i64,
    applies_to: Vec<String>,
}

#[derive(Deserialize)]
pub(crate) struct AssignMemoryScopesBody {
    assign: Vec<MemoryScopeAssignment>,
}

/// `POST /repos/{id}/memories/scope` -- ties memories to the hosts the
/// author approved (milestone 4), exactly as listed, each host
/// `normalize_host`d; an empty list clears a scope. An id that isn't a
/// memory in this repo refuses the whole batch before any write. Replies
/// `{assigned}`. `agentops classify-memories --scope --apply` sends it.
pub(crate) async fn assign_memory_scopes_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>, Json(body): Json<AssignMemoryScopesBody>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Result<usize, String>> {
        let path = match resolve_connection_path(&state, &tenant, &id) {
            Ok(p) => p,
            Err(_) => return Ok(Err("no such repo connection".into())),
        };
        let repo = agentops_mcp::repo_name(&path);
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        for a in &body.assign {
            match store.get_node(&repo, a.node_id)? {
                Some(n) if agentops_graph::similarity::MEMORY_KINDS.contains(&n.kind) => {}
                _ => return Ok(Err(format!("node {} isn't a memory in this repo", a.node_id))),
            }
        }
        for a in &body.assign {
            let mut hosts: Vec<String> = a.applies_to.iter().filter_map(|h| agentops_mcp::hooks::normalize_host(h)).collect();
            hosts.dedup();
            store.set_memory_scope(&repo, a.node_id, Some(&hosts))?;
        }
        Ok(Ok(body.assign.len()))
    })
    .await;
    match result {
        Ok(Ok(Ok(n))) => (StatusCode::OK, Json(json!({ "assigned": n }))),
        Ok(Ok(Err(e))) => (StatusCode::BAD_REQUEST, Json(json!({ "error": e }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

#[derive(Deserialize)]
pub(crate) struct ConsolidateBody {
    /// The session-end run: this session's candidates, at most
    /// `MAX_PROPOSALS_PER_SESSION`.
    #[serde(default)]
    session_id: Option<String>,
    /// Or exactly these candidate ids from a dry run, with no per-session
    /// maximum (the token cap still applies).
    #[serde(default)]
    candidates: Vec<String>,
}

/// Runs `f` against the connection's store, path and notes folder, inside
/// the shared Postgres pool so `add_note`'s own store opens reach the same
/// database. `None` for an unknown connection.
fn with_connection<T>(state: &AppState, tenant: &str, id: &str, f: impl FnOnce(&std::path::Path, &std::path::Path, &dyn agentops_graph::GraphStore, &str) -> anyhow::Result<T>) -> anyhow::Result<Option<T>> {
    let Ok(path) = resolve_connection_path(state, tenant, id) else { return Ok(None) };
    let notes_dir = crate::indexing::notes_dir_for_checkout(&path);
    std::fs::create_dir_all(&notes_dir)?;
    let repo = agentops_mcp::repo_name(&path);
    agentops_mcp::with_shared_postgres_store(state.pg_store.as_ref(), || {
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        f(&path, &notes_dir, store.as_ref(), &repo).map(Some)
    })
}

fn reply(result: Result<anyhow::Result<Option<Value>>, tokio::task::JoinError>) -> (StatusCode, Json<Value>) {
    match result {
        Ok(Ok(Some(reply))) => (StatusCode::OK, Json(reply)),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, Json(json!({ "error": "no such repo connection" }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("{e:#}") }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

/// `POST /repos/{id}/memories/consolidate` -- consolidation proposals
/// (milestone 4, ADR 0056) with the tenant's Anthropic, else Groq, key;
/// with neither, nothing runs and the reply says so (200). Proposals are
/// needs-review memories, never applied here.
pub(crate) async fn consolidate_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>, Json(body): Json<ConsolidateBody>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let config = {
        let credentials = state.credentials.lock().unwrap();
        crate::resolve_judge_config(&credentials, state.secrets.as_ref(), &tenant)
    };
    let result = tokio::task::spawn_blocking(move || {
        with_connection(&state, &tenant, &id, |path, notes, store, repo| {
            use agentops_mcp::proposals;
            if let Some(session) = body.session_id.as_deref() {
                return proposals::run_for_session(path, Some(notes), store, repo, session, config.as_ref());
            }
            let picked: Vec<proposals::Candidate> = body.candidates.iter().map(|c| proposals::Candidate::from_id(c).ok_or_else(|| anyhow::anyhow!("not a candidate id: {c}"))).collect::<anyhow::Result<_>>()?;
            let picked = proposals::unblocked(store, repo, picked)?;
            let Some(config) = config.as_ref() else { return Ok(json!({ "ran": false, "reason": "no LLM key (Anthropic or Groq)", "candidates": picked.len() })) };
            let log = proposals::generate(path, Some(notes), store, repo, config, &picked, None, "consolidate-batch")?;
            Ok(json!({ "ran": true, "log": log }))
        })
    })
    .await;
    reply(result)
}

#[derive(serde::Deserialize)]
pub(crate) struct ConsolidateRequestsBody {
    session_id: String,
}

/// `POST /repos/{id}/memories/consolidate/requests` -- a session end's
/// consolidation, for a client that makes the model call itself on an
/// agent with quota (H5b2): the session's open candidates, each with the
/// exact request this server would send and its sources' digest. Nothing
/// is written.
pub(crate) async fn consolidate_requests_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>, Json(body): Json<ConsolidateRequestsBody>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let result = tokio::task::spawn_blocking(move || with_connection(&state, &tenant, &id, |_, _, store, repo| Ok(json!({ "requests": agentops_mcp::proposals::session_requests(store, repo, &body.session_id)? })))).await;
    reply(result)
}

#[derive(serde::Deserialize)]
pub(crate) struct ConsolidateVerdictsBody {
    session_id: String,
    provider: String,
    model: String,
    items: Vec<agentops_mcp::proposals::ClientVerdict>,
}

/// `POST /repos/{id}/memories/consolidate/verdicts` -- the replies a client
/// got for `/requests`. Only the session's own open candidates count (any
/// other is listed `rejected`), only while their sources are unchanged
/// (else `stale`, left open), and each reply is parsed and written exactly
/// as an API reply would be, as needs-review proposals. The provider is
/// recorded as the client's claim.
pub(crate) async fn consolidate_verdicts_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>, Json(body): Json<ConsolidateVerdictsBody>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let result = tokio::task::spawn_blocking(move || with_connection(&state, &tenant, &id, |path, notes, store, repo| agentops_mcp::proposals::apply_client_verdicts(path, Some(notes), store, repo, &body.session_id, &body.provider, &body.model, &body.items))).await;
    reply(result)
}

#[derive(serde::Deserialize)]
pub(crate) struct HandoffBody {
    session_id: String,
    to_agent: String,
    #[serde(default)]
    from_agent: Option<String>,
    #[serde(default)]
    reason: Option<String>,
    /// Why (H5a): `manual` unless the router says `quota` or `billing`. An
    /// unknown value is rejected by the JSON extractor.
    #[serde(default)]
    trigger: agentops_graph::HandoffTrigger,
}

/// `POST /repos/{id}/sessions/handoff` -- hands a session to another agent
/// (H4) and returns its receipt and frozen guide. The tenant's Anthropic,
/// else Groq, key fills the guide's last three fields; without one the
/// handoff still goes through and says they're missing.
pub(crate) async fn handoff_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>, Json(body): Json<HandoffBody>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let config = {
        let credentials = state.credentials.lock().unwrap();
        crate::resolve_judge_config(&credentials, state.secrets.as_ref(), &tenant)
    };
    // The summary call is logged in llm_usage (provider, model, tokens,
    // error kind), and a failure's reason goes to the server log, since the
    // only other trace is the frozen guide (SPM2 1.1).
    let recorder = agentops_llm::UsageRecorder::default();
    let config = config.map(|c| c.with_usage_sink(recorder.clone()));
    let result = tokio::task::spawn_blocking(move || {
        with_connection(&state, &tenant, &id, |_, _, store, repo| {
            let from = body.from_agent.as_deref().unwrap_or(agentops_mcp::hooks::CLAUDE_CODE_AGENT);
            let handed = agentops_mcp::handoff::hand_off_reporting(store, repo, &body.session_id, from, &body.to_agent, body.reason.as_deref(), config.as_ref(), body.trigger);
            recorder.persist(store, repo);
            let (done, summary_error) = handed?;
            if let Some(error) = summary_error {
                eprintln!("agentops-heavy-api: handoff summary failed for {repo} (receipt {}): {}", done.receipt.receipt_id, agentops_security::redact(&error).text);
            }
            Ok(serde_json::to_value(done)?)
        })
    })
    .await;
    reply(result)
}

/// `POST /repos/{id}/sessions/handoff/{receipt_id}/cancel` -- cancels an
/// unbound handoff (H4), so the outgoing session can work again. 200 for
/// any receipt id, with the receipt's state (`cancelled`, `expired`,
/// `bound`, `unknown`) and `still_refused`, so the CLI can clear its local
/// receipt; auth, tenant and store errors keep their own status.
pub(crate) async fn cancel_handoff_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath((id, receipt_id)): AxumPath<(String, i64)>, Query(q): Query<TenantQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let result = tokio::task::spawn_blocking(move || {
        with_connection(&state, &tenant, &id, |_, _, store, repo| {
            Ok(serde_json::to_value(agentops_mcp::handoff::cancel(store, repo, receipt_id)?)?)
        })
    })
    .await;
    reply(result)
}

#[derive(serde::Deserialize)]
pub(crate) struct ReceiveBody {
    to_session: String,
    agent: String,
    content_hash: String,
}

/// `POST /repos/{id}/sessions/handoff/{receipt_id}/receive` -- binds a
/// receipt to the incoming session and returns the frozen guide (H5a): the
/// router binds it itself, since its receiver's hooks may not run. The
/// same session presenting it again gets the guide again. Any refusal
/// (taken, cancelled, expired, wrong hash or agent) is a 409 with `error`.
pub(crate) async fn receive_handoff_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath((id, receipt_id)): AxumPath<(String, i64)>, Query(q): Query<TenantQuery>, Json(body): Json<ReceiveBody>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let result = tokio::task::spawn_blocking(move || {
        with_connection(&state, &tenant, &id, |_, _, store, repo| {
            Ok(match agentops_mcp::handoff::receive(store, repo, &body.to_session, &body.agent, receipt_id, &body.content_hash) {
                Ok(guide) => json!({ "guide": guide }),
                Err(e) => json!({ "refused": format!("{e:#}") }),
            })
        })
    })
    .await;
    match reply(result) {
        (StatusCode::OK, Json(body)) if body.get("refused").is_some() => (StatusCode::CONFLICT, Json(json!({ "error": body["refused"] }))),
        other => other,
    }
}

/// `GET /repos/{id}/sessions/{session}/handoff` -- the session's open
/// handoff (bound, or live and unbound), or `{"handoff": null}`. The router
/// recovers a receipt whose handoff reply was lost through it (H5a).
pub(crate) async fn open_handoff_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath((id, session)): AxumPath<(String, String)>, Query(q): Query<TenantQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let result = tokio::task::spawn_blocking(move || {
        with_connection(&state, &tenant, &id, |_, _, store, repo| {
            let open = store.open_handoff_from(repo, &session)?;
            Ok(json!({ "handoff": open.map(|h| json!({ "receipt_id": h.receipt_id, "content_hash": h.content_hash, "from_agent": h.from_agent, "to_agent": h.to_agent, "to_session": h.to_session, "trigger": h.trigger, "created_at": h.created_at })) }))
        })
    })
    .await;
    reply(result)
}

/// Tenant plus one capability: `tenant_and_capability` with a stronger
/// capability than viewing, for the plan write and approve routes.
async fn tenant_with(state: &AppState, user: &Option<axum::Extension<User>>, provided_tenant: Option<&str>, capability: &str) -> Result<String, (StatusCode, Json<Value>)> {
    let tenant = resolve_tenant(user, provided_tenant)?;
    require_session_capability(state, user, &tenant, capability)?;
    Ok(tenant)
}

/// A plan route's reply: a `plans::Refused` keeps its status (400, 404,
/// 409), anything else is a 500, and no repo connection is a 404.
fn plan_reply(result: Result<anyhow::Result<Option<Value>>, tokio::task::JoinError>) -> (StatusCode, Json<Value>) {
    if let Ok(Err(e)) = &result {
        if let Some(refused) = e.downcast_ref::<agentops_mcp::plans::Refused>() {
            return (StatusCode::from_u16(refused.status).unwrap_or(StatusCode::BAD_REQUEST), Json(json!({ "error": refused.message })));
        }
    }
    reply(result)
}

/// Runs `f` on the repo's store off the async runtime, as a plan route.
async fn with_plans(state: AppState, tenant: String, id: String, f: impl FnOnce(&dyn agentops_graph::GraphStore, &str) -> anyhow::Result<Value> + Send + 'static) -> (StatusCode, Json<Value>) {
    plan_reply(tokio::task::spawn_blocking(move || with_connection(&state, &tenant, &id, |_, _, store, repo| f(store, repo))).await)
}

/// `GET /repos/{id}/plans` -- the repo's stored plans (ADR 0060), whole.
pub(crate) async fn plans_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    with_plans(state, tenant, id, |store, repo| Ok(json!({ "plans": store.plans(repo, None)?.iter().map(agentops_mcp::plans::to_json).collect::<Vec<_>>() }))).await
}

#[derive(Deserialize)]
pub(crate) struct PlanQuery {
    tenant: Option<String>,
    /// `true`: the rendering an overseer presents, as `get_plan render`.
    #[serde(default)]
    render: bool,
}

/// `GET /repos/{id}/plans/{plan_id}` -- one plan, whole; 404 when it isn't
/// this repo's. `?render=true` gives `{text}`, the Markdown an overseer
/// presents through `ExitPlanMode`.
pub(crate) async fn plan_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath((id, plan_id)): AxumPath<(String, i64)>, Query(q): Query<PlanQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let render = q.render;
    with_plans(state, tenant, id, move |store, repo| {
        let plan = agentops_mcp::plans::get(store, repo, plan_id)?;
        Ok(if render { json!({ "text": agentops_mcp::plans::render(&plan, None) }) } else { agentops_mcp::plans::to_json(&plan) })
    })
    .await
}

/// `POST /repos/{id}/plans` -- creates a plan, as the `create_plan` tool
/// (`plans.edit`); one invalid contract writes nothing (400).
pub(crate) async fn create_plan_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>, Json(body): Json<Value>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_with(&state, &user, q.tenant.as_deref(), agentops_teams::CAP_PLANS_EDIT).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    with_plans(state, tenant, id, move |store, repo| Ok(agentops_mcp::plans::to_json(&agentops_mcp::plans::create(store, repo, &body)?))).await
}

/// `PATCH /repos/{id}/plans/{plan_id}` -- edits a plan, as the
/// `update_plan` tool (`plans.edit`).
pub(crate) async fn update_plan_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath((id, plan_id)): AxumPath<(String, i64)>, Query(q): Query<TenantQuery>, Json(mut body): Json<Value>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_with(&state, &user, q.tenant.as_deref(), agentops_teams::CAP_PLANS_EDIT).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    if let Err(e) = object_body(&body) {
        return e;
    }
    body["plan_id"] = json!(plan_id);
    with_plans(state, tenant, id, move |store, repo| Ok(agentops_mcp::plans::to_json(&agentops_mcp::plans::update(store, repo, &body)?))).await
}

/// The plan routes that write into their body refuse one that isn't a JSON
/// object: indexing writes would panic on an array or string, and turn
/// `null` into an object silently.
fn object_body(body: &Value) -> Result<(), (StatusCode, Json<Value>)> {
    if body.is_object() {
        Ok(())
    } else {
        Err((StatusCode::BAD_REQUEST, Json(json!({ "error": "the body must be a JSON object" }))))
    }
}

/// The phase routes take a milestone of `plan_id` only.
fn milestone_of(store: &dyn agentops_graph::GraphStore, repo: &str, plan_id: i64, body: &Value) -> anyhow::Result<()> {
    let plan = agentops_mcp::plans::get(store, repo, plan_id)?;
    let milestone = body.get("milestone_id").and_then(Value::as_i64);
    if !plan.milestones.iter().any(|m| Some(m.id) == milestone) {
        return Err(agentops_mcp::plans::Refused { status: 404, message: format!("no milestone {} in plan {plan_id}", milestone.unwrap_or_default()) }.into());
    }
    Ok(())
}

/// `PUT /repos/{id}/plans/{plan_id}/phases` -- adds a phase to one of the
/// plan's milestones, as the `set_phase` tool (`plans.edit`).
pub(crate) async fn add_phase_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath((id, plan_id)): AxumPath<(String, i64)>, Query(q): Query<TenantQuery>, Json(mut body): Json<Value>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_with(&state, &user, q.tenant.as_deref(), agentops_teams::CAP_PLANS_EDIT).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    if let Some(obj) = body.as_object_mut() {
        obj.remove("phase_id");
    }
    with_plans(state, tenant, id, move |store, repo| {
        milestone_of(store, repo, plan_id, &body)?;
        Ok(json!({ "phase_id": agentops_mcp::plans::set_phase(store, repo, &body)? }))
    })
    .await
}

/// `PUT /repos/{id}/plans/{plan_id}/phases/{phase_id}` -- edits a phase's
/// title and contract (`plans.edit`); 409 while it runs or is in review.
pub(crate) async fn put_phase_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath((id, plan_id, phase_id)): AxumPath<(String, i64, i64)>, Query(q): Query<TenantQuery>, Json(mut body): Json<Value>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_with(&state, &user, q.tenant.as_deref(), agentops_teams::CAP_PLANS_EDIT).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    if let Err(e) = object_body(&body) {
        return e;
    }
    body["phase_id"] = json!(phase_id);
    with_plans(state, tenant, id, move |store, repo| {
        milestone_of(store, repo, plan_id, &body)?;
        Ok(json!({ "phase_id": agentops_mcp::plans::set_phase(store, repo, &body)? }))
    })
    .await
}

/// A plan route's raw body as a JSON object, read after the capability
/// check: a `Json` extractor would answer a bad body (422) before the
/// handler could answer a viewer's 403 (gotcha 903711). Malformed JSON and
/// a non-object are 400s with a JSON error.
fn object_from(bytes: &[u8]) -> Result<Value, (StatusCode, Json<Value>)> {
    let body: Value = serde_json::from_slice(bytes).map_err(|e| (StatusCode::BAD_REQUEST, Json(json!({ "error": format!("the body isn't valid JSON: {e}") }))))?;
    object_body(&body)?;
    Ok(body)
}

/// `POST /repos/{id}/plans/{plan_id}/phases/{phase_id}/status` -- moves a
/// phase under the transition table, as the `set_phase_status` tool
/// (`plans.edit`); 409 for a move not in the table, an unapproved start,
/// or in_review → done without a matching merge approval (ADR 0061).
/// `base_sha` is recorded on a move to running; in_review → done needs
/// `head_sha` and `merged_sha` (400 without them). Replies with the frozen
/// contract and the phase's stored shas, so the executor works the same on
/// a remote repo.
pub(crate) async fn phase_status_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath((id, plan_id, phase_id)): AxumPath<(String, i64, i64)>, Query(q): Query<TenantQuery>, body: axum::body::Bytes) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_with(&state, &user, q.tenant.as_deref(), agentops_teams::CAP_PLANS_EDIT).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let mut body = match object_from(&body) {
        Ok(b) => b,
        Err(e) => return e,
    };
    body["phase_id"] = json!(phase_id);
    with_plans(state, tenant, id, move |store, repo| {
        if !agentops_mcp::plans::get(store, repo, plan_id)?.milestones.iter().any(|m| m.phases.iter().any(|p| p.id == phase_id)) {
            return Err(agentops_mcp::plans::Refused { status: 404, message: format!("no phase {phase_id} in plan {plan_id}") }.into());
        }
        let (contract, rev) = agentops_mcp::plans::set_status(store, repo, &body)?;
        let plan = agentops_mcp::plans::get(store, repo, plan_id)?;
        let phase = plan.milestones.iter().flat_map(|m| &m.phases).find(|p| p.id == phase_id);
        Ok(json!({
            "phase_id": phase_id, "status": body["status"], "rev": rev, "contract": serde_json::from_str::<Value>(&contract).unwrap_or(Value::Null),
            "base_sha": phase.and_then(|p| p.base_sha.clone()), "merge_approved_sha": phase.and_then(|p| p.merge_approved_sha.clone()), "merged_sha": phase.and_then(|p| p.merged_sha.clone()),
        }))
    })
    .await
}

/// `POST /repos/{id}/plans/{plan_id}/phases/{phase_id}/handoff` -- a
/// worker's starting handoff, built from a running phase's contract and
/// frozen under a normal receipt (`plans.edit`; SPM2 2.1). Replies
/// `{receipt, guide}` like the session handoff route; the worker binds it
/// through `…/sessions/handoff/{receipt_id}/receive`. 400 for an unknown
/// agent, 404 for a phase not in the plan, 409 for one that isn't running.
/// The body is read after the capability check (gotcha 903711): malformed
/// JSON, a non-object, or a missing or non-string `to_agent` is a 400.
pub(crate) async fn phase_handoff_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath((id, plan_id, phase_id)): AxumPath<(String, i64, i64)>, Query(q): Query<TenantQuery>, body: axum::body::Bytes) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_with(&state, &user, q.tenant.as_deref(), agentops_teams::CAP_PLANS_EDIT).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let body = match object_from(&body) {
        Ok(b) => b,
        Err(e) => return e,
    };
    let Some(to_agent) = body.get("to_agent").and_then(Value::as_str).map(String::from) else {
        return (StatusCode::BAD_REQUEST, Json(json!({ "error": "to_agent is required and must be a string" })));
    };
    with_plans(state, tenant, id, move |store, repo| Ok(serde_json::to_value(agentops_mcp::handoff::hand_off_phase(store, repo, plan_id, phase_id, &to_agent)?)?)).await
}

#[derive(Deserialize)]
pub(crate) struct ApproveBody {
    session_id: Option<String>,
    milestones: Vec<ApproveMilestone>,
    /// The accepted plan text, which must contain the current rendering.
    presented: String,
}

#[derive(Deserialize)]
pub(crate) struct ApproveMilestone {
    id: i64,
    rev: i64,
}

/// `kind: "merge"` on `/approve` (ADR 0061): what the accepted merge
/// marker named, and the accepted text.
#[derive(Deserialize)]
pub(crate) struct ApproveMergeBody {
    phase_id: i64,
    head_sha: String,
    base_branch: String,
    presented: String,
}

/// `POST /repos/{id}/plans/{plan_id}/approve` -- approves milestones at the
/// revs the accepted plan named, all or none (`plans.approve`; ADR 0060),
/// or with `kind: "merge"` one in-review phase's merge at the head sha its
/// merge marker named (ADR 0061). `presented`, the accepted text, must
/// contain the plan's current rendering of those milestones, or the
/// phase's current merge rendering (409 otherwise). The approval gate's
/// hook calls it after an accepted `ExitPlanMode`; no UI does.
/// `approved_by` is the caller's account, never the body; the instance-wide
/// key has none. 409 also names milestones not at that rev, and a phase
/// that changed since it was presented. The body is read after the
/// capability check, so a bad one is a 400 for a member and a 403 for a
/// viewer.
pub(crate) async fn approve_plan_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath((id, plan_id)): AxumPath<(String, i64)>, Query(q): Query<TenantQuery>, body: axum::body::Bytes) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_with(&state, &user, q.tenant.as_deref(), agentops_teams::CAP_PLANS_APPROVE).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let body = match object_from(&body) {
        Ok(b) => b,
        Err(e) => return e,
    };
    let by = user.as_ref().map(|axum::Extension(u)| u.email.clone()).unwrap_or_else(|| "instance API key".into());
    let bad = |e: serde_json::Error| (StatusCode::BAD_REQUEST, Json(json!({ "error": format!("invalid approval body: {e}") })));
    match body.get("kind").and_then(Value::as_str) {
        Some("merge") => {
            let merge: ApproveMergeBody = match serde_json::from_value(body) {
                Ok(m) => m,
                Err(e) => return bad(e),
            };
            let marker = agentops_mcp::plans::MergeMarker { plan_id, phase_id: merge.phase_id, head_sha: merge.head_sha, base_branch: merge.base_branch };
            with_plans(state, tenant, id, move |store, repo| {
                agentops_mcp::plans::approve_merge(store, repo, &marker, &by, &merge.presented)?;
                Ok(json!({ "plan_id": plan_id, "kind": "merge", "phase_id": marker.phase_id, "merge_approved_sha": marker.head_sha, "approved_by": by }))
            })
            .await
        }
        None | Some("milestones") => {
            let body: ApproveBody = match serde_json::from_value(body) {
                Ok(b) => b,
                Err(e) => return bad(e),
            };
            let revs: Vec<(i64, i64)> = body.milestones.iter().map(|m| (m.id, m.rev)).collect();
            with_plans(state, tenant, id, move |store, repo| {
                agentops_mcp::plans::approve(store, repo, plan_id, &revs, &by, body.session_id.as_deref(), &body.presented)?;
                Ok(json!({ "plan_id": plan_id, "approved": revs.iter().map(|(m, rev)| json!({ "id": m, "rev": rev })).collect::<Vec<_>>(), "approved_by": by }))
            })
            .await
        }
        Some(other) => (StatusCode::BAD_REQUEST, Json(json!({ "error": format!("unknown approval kind '{other}' (milestones or merge)") }))),
    }
}

/// `POST /repos/{id}/memories/consolidate/candidates` -- the batch dry
/// run: every near-duplicate pair in the repo not already proposed or
/// rejected unchanged, with titles. Writes nothing; needs no key.
pub(crate) async fn consolidate_candidates_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let result = tokio::task::spawn_blocking(move || {
        with_connection(&state, &tenant, &id, |_, _, store, repo| {
            let mut out = Vec::new();
            for c in agentops_mcp::proposals::repo_candidates(store, repo)? {
                let mut sources = Vec::new();
                for &sid in &c.sources {
                    let n = store.get_node(repo, sid)?;
                    sources.push(json!({ "id": sid, "kind": n.as_ref().map(|n| n.kind.as_db_str()), "title": n.and_then(|n| n.name) }));
                }
                out.push(json!({ "id": c.id, "purpose": c.purpose, "cosine": c.cosine, "sources": sources }));
            }
            Ok(json!({ "candidates": out }))
        })
    })
    .await;
    reply(result)
}

/// `GET /repos/{id}/memories/proposals` -- every proposal still waiting,
/// with its sources' ids and titles, for the Gotchas workspace.
pub(crate) async fn proposals_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let result = tokio::task::spawn_blocking(move || {
        with_connection(&state, &tenant, &id, |_, _, store, repo| {
            let mut out = Vec::new();
            for p in store.proposals(repo)?.into_iter().filter(|p| p.state == "proposed") {
                let mut sources = Vec::new();
                for &sid in &p.source_ids {
                    let n = store.get_node(repo, sid)?;
                    sources.push(json!({ "id": sid, "kind": n.as_ref().map(|n| n.kind.as_db_str()), "title": n.and_then(|n| n.name) }));
                }
                out.push(json!({ "proposal_id": p.proposal_id, "created_at": p.created_at, "sources": sources }));
            }
            Ok(json!({ "proposals": out }))
        })
    })
    .await;
    reply(result)
}

/// `POST /repos/{id}/memories/proposals/{proposal_id}/{decision}` with
/// `accept` or `reject` -- a person's decision on a proposal. Accepting
/// supersedes its sources; rejecting deletes it and keeps the rejection.
pub(crate) async fn decide_proposal_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath((id, proposal_id, decision)): AxumPath<(String, i64, String)>, Query(q): Query<TenantQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    if decision != "accept" && decision != "reject" {
        return (StatusCode::NOT_FOUND, Json(json!({ "error": "expected accept or reject" })));
    }
    let result = tokio::task::spawn_blocking(move || {
        with_connection(&state, &tenant, &id, |path, notes, store, repo| {
            match decision.as_str() {
                "accept" => agentops_mcp::proposals::accept(path, store, repo, proposal_id)?,
                _ => agentops_mcp::proposals::reject(path, Some(notes), store, repo, proposal_id)?,
            }
            Ok(json!({ "proposal_id": proposal_id, "state": if decision == "accept" { "accepted" } else { "rejected" } }))
        })
    })
    .await;
    reply(result)
}

#[derive(Deserialize)]
pub(crate) struct RecallStatsQuery {
    #[serde(default)]
    tenant: Option<String>,
    /// Only what was shown or followed at or after this date or timestamp.
    #[serde(default)]
    since: Option<String>,
}

/// `GET /repos/{id}/recall/stats?since=` -- per source and memory class,
/// the memories recall showed and how many the agent looked up afterwards
/// (milestone 4 item 2). `agentops recall-stats --remote` renders it.
pub(crate) async fn recall_stats_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<RecallStatsQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Value>> {
        let path = match resolve_connection_path(&state, &tenant, &id) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let repo = agentops_mcp::repo_name(&path);
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        Ok(Some(serde_json::to_value(agentops_mcp::recall_stats::recall_stats(store.as_ref(), &repo, q.since.as_deref())?)?))
    })
    .await;
    match result {
        Ok(Ok(Some(reply))) => (StatusCode::OK, Json(reply)),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, Json(json!({ "error": "no such repo connection" }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

#[derive(Deserialize)]
pub(crate) struct MemoryClassAssignment {
    node_id: i64,
    memory_class: String,
    #[serde(default)]
    class_until: Option<String>,
}

#[derive(Deserialize)]
pub(crate) struct AssignMemoryClassesBody {
    assign: Vec<MemoryClassAssignment>,
}

/// `POST /repos/{id}/memories/class` -- sets the classes the author
/// approved, exactly as listed: a class the store doesn't know, or an id
/// that isn't a memory in this repo, refuses the whole batch before any
/// write. Replies `{assigned}`.
pub(crate) async fn assign_memory_classes_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>, Json(body): Json<AssignMemoryClassesBody>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    for a in &body.assign {
        let class = agentops_graph::MemoryClass::from_db_str(&a.memory_class);
        if class.as_db_str() != a.memory_class || (a.class_until.is_some() && class != agentops_graph::MemoryClass::Temporal) {
            return (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "error": format!("node {}: invalid memory_class {:?} / class_until {:?}", a.node_id, a.memory_class, a.class_until) })));
        }
    }

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Result<usize, String>>> {
        let path = match resolve_connection_path(&state, &tenant, &id) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let repo = agentops_mcp::repo_name(&path);
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        for a in &body.assign {
            let is_memory = store.get_node(&repo, a.node_id)?.is_some_and(|n| agentops_graph::similarity::MEMORY_KINDS.contains(&n.kind));
            if !is_memory {
                return Ok(Some(Err(format!("node {} is not a memory in this repo", a.node_id))));
            }
        }
        for a in &body.assign {
            store.set_memory_class(&repo, a.node_id, agentops_graph::MemoryClass::from_db_str(&a.memory_class), a.class_until.as_deref())?;
        }
        Ok(Some(Ok(body.assign.len())))
    })
    .await;

    match result {
        Ok(Ok(Some(Ok(assigned)))) => (StatusCode::OK, Json(json!({ "assigned": assigned }))),
        Ok(Ok(Some(Err(e)))) => (StatusCode::UNPROCESSABLE_ENTITY, Json(json!({ "error": e }))),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, Json(json!({ "error": "no such repo connection" }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

/// `GET /repos/{id}/docs` -- mirrors `agentops-api`'s `docs_json` cache-hit/
/// miss logic exactly (persisted `doc_pages` row if present, else a
/// heuristic-only page built on the fly, never persisted from here).
pub(crate) async fn docs_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, AxumPath(id): AxumPath<String>, Query(q): Query<TenantQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Option<Value>> {
        let path = match resolve_connection_path(&state, &tenant, &id) {
            Ok(p) => p,
            Err(_) => return Ok(None),
        };
        let store = agentops_mcp::resolve_store(state.pg_store.as_ref(), &path)?;
        let repo = agentops_mcp::repo_name(&path);

        if let Some((_generated_at, content_json)) = store.get_doc_page(&repo)? {
            let value: Value = serde_json::from_str(&content_json)?;
            return Ok(Some(value));
        }
        if store.latest_scan(&repo)?.is_none() {
            return Ok(None);
        }
        let report = agentops_scanner::scan_repo(&path)?;
        let ranked: Vec<PathBuf> = agentops_scanner::rank_files(&path, &report.files).into_iter().map(|(p, _)| p).collect();
        let doc_page = agentops_docgen::build_doc_page(store.as_ref(), &repo, &ranked, &[])?;
        Ok(Some(serde_json::to_value(doc_page)?))
    })
    .await;

    match result {
        Ok(Ok(Some(doc_page))) => (StatusCode::OK, Json(doc_page)),
        Ok(Ok(None)) => (StatusCode::NOT_FOUND, Json(json!({ "error": "no such repo connection, or it has not been scanned yet" }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

#[derive(Debug, Deserialize)]
pub(crate) struct GotchasQuery {
    tenant: Option<String>,
    bucket: Option<String>,
    /// Comma-separated connection ids/URLs; omitted or empty means every
    /// one of the tenant's own connections -- same resolution/safety
    /// property as `LocalSearchQuery::repos`.
    repos: Option<String>,
}

/// `GET /gotchas` -- tenant-scoped, iterating the tenant's own connections
/// instead of the manifest; reuses `agentops_api::repos::matches_bucket`/
/// `GOTCHA_BUCKETS` and `agentops_api::search::snippet`.
pub(crate) async fn gotchas_json(State(state): State<AppState>, user: Option<axum::Extension<User>>, Query(q): Query<GotchasQuery>) -> (StatusCode, Json<Value>) {
    let tenant = match tenant_and_capability(&state, &user, q.tenant.as_deref()).await {
        Ok(t) => t,
        Err(e) => return e,
    };
    let bucket = q.bucket.clone();
    if let Some(b) = &bucket {
        if !agentops_api::repos::GOTCHA_BUCKETS.contains(&b.as_str()) {
            return (StatusCode::BAD_REQUEST, Json(json!({ "error": format!("invalid 'bucket': {b:?}") })));
        }
    }
    let repo_filter: Option<Vec<String>> = q.repos.as_deref().map(|s| s.split(',').map(|p| p.trim().to_string()).filter(|p| !p.is_empty()).collect());

    let result = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<agentops_api::repos::GotchaSummary>> {
        let mut repos = tenant_repo_paths(&state, &tenant)?;
        if let Some(names) = &repo_filter {
            let resolved: Vec<String> = names.iter().filter_map(|r| resolve_connection_path(&state, &tenant, r).ok()).map(|p| agentops_mcp::repo_name(&p)).collect();
            repos.retain(|(name, _)| resolved.contains(name));
        }

        let mut gotchas = Vec::new();
        for (name, path) in &repos {
            let Ok(store) = agentops_mcp::resolve_store(state.pg_store.as_ref(), path) else { continue };
            for node in agentops_api::repos::bucket_kinds(bucket.as_deref()).iter().map(|&kind| store.nodes_by_kind(name, kind)).collect::<anyhow::Result<Vec<_>>>()?.into_iter().flatten() {
                if let Some(b) = &bucket {
                    if !agentops_api::repos::matches_bucket(&node, b) {
                        continue;
                    }
                }
                gotchas.push(agentops_api::repos::GotchaSummary {
                    repo: name.clone(),
                    id: node.id,
                    name: node.name,
                    path: node.path,
                    container: node.container,
                    start_line: node.start_line,
                    end_line: node.end_line,
                    snippet: agentops_api::search::snippet(&node.content),
                    curated: node.curated,
                    prominence: node.prominence,
                    curation_reason: node.curation_reason,
                    kind: node.kind,
                });
            }
        }
        Ok(gotchas)
    })
    .await;

    match result {
        Ok(Ok(gotchas)) => (StatusCode::OK, Json(json!({ "gotchas": gotchas }))),
        Ok(Err(e)) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": e.to_string() }))),
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({ "error": format!("internal task error: {e}") }))),
    }
}

/// Extends `GET /repos`'s `ConnectionView` with real counts for `Active`
/// connections -- reuses `agentops_api::repos::summarize_repo` fed a
/// synthetic `ManifestEntry` built from the resolved checkout path (see
/// `agentops_api::repos::summarize_repo`'s doc comment for why this is
/// legitimate reuse, not a hack). Returns `(None, None, false)` for a
/// non-`Active` connection or one whose store fails to open -- never
/// fabricated zeros, matching `RepoSummary.counts`'s own `None`-means-
/// "never scanned" contract.
pub(crate) fn connection_counts(state: &AppState, tenant: &str, connection_id: &str, active: bool) -> (Option<agentops_api::repos::RepoCounts>, Option<String>, bool) {
    if !active {
        return (None, None, false);
    }
    let path = crate::indexing::checkout_path(&state.repo_checkouts_dir, tenant, connection_id);
    let entry = ManifestEntry { path: path.display().to_string(), last_scanned_at: 0 };
    let summary = agentops_api::repos::summarize_repo(&entry, state.pg_store.as_ref());
    (summary.counts, summary.branch, summary.path_missing)
}

#[cfg(test)]
mod tests {
    use axum::body::Body;
    use axum::http::Request;
    use http_body_util::BodyExt;
    use serde_json::{json, Value};
    use tower::ServiceExt;

    use agentops_repo_access::secrets::EnvSecretsProvider;
    use agentops_repo_access::store::ConnectionStore;
    use std::sync::Arc;

    fn test_state() -> (ConnectionStore, Arc<dyn agentops_repo_access::secrets::SecretsProvider + Send + Sync>) {
        let store = ConnectionStore::open_in_memory().unwrap();
        let secrets: Arc<dyn agentops_repo_access::secrets::SecretsProvider + Send + Sync> = Arc::new(EnvSecretsProvider::from_hex(&"22".repeat(32)).unwrap());
        (store, secrets)
    }

    async fn body_json(response: axum::response::Response) -> Value {
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    fn signup(accounts: &agentops_accounts::AccountStore, email: &str) -> (agentops_accounts::User, String) {
        accounts.signup(agentops_accounts::NewAccount { email, password: "correct horse battery staple", first_name: "Ada", last_name: "Lovelace" }).unwrap()
    }

    /// Creates an `Active` connection whose checkout directory is real,
    /// scanned data (a genuine `agentops_mcp::scan_and_persist` call against
    /// `checkout_path(...)`) -- simulates a completed indexing job without
    /// running the full clone pipeline, same shortcut this crate's own
    /// `indexing.rs` tests aren't needed for since only the store-reading
    /// side is under test here.
    fn seed_active_indexed_connection(checkouts_dir: &std::path::Path, store: &ConnectionStore, secrets: &(dyn agentops_repo_access::secrets::SecretsProvider + Send + Sync), tenant: &str, repo_id: &str) -> String {
        let keypair = agentops_repo_access::generate_deploy_keypair_for_repo(secrets, tenant, repo_id).unwrap();
        let connection = store.create_ssh_connection(tenant, repo_id, "git@github.com:acme/widgets.git", &keypair).unwrap();
        store.set_status(tenant, &connection.id, agentops_repo_access::store::ConnectionStatus::Active).unwrap();

        let path = crate::indexing::checkout_path(checkouts_dir, tenant, &connection.id);
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("main.py"), "def greet():\n    return 'hi'\n").unwrap();
        agentops_mcp::scan_and_persist(&path, false).unwrap();
        connection.id
    }

    #[tokio::test]
    async fn get_repos_reports_real_counts_for_an_active_indexed_connection() {
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (user, token) = signup(&accounts, "dev@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&user.tenant, user.id, "admin").unwrap();

        seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &user.tenant, "widgets");

        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);

        let resp = app.oneshot(Request::builder().uri("/repos").header("authorization", format!("Bearer {token}")).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = body_json(resp).await;
        let connections = body["connections"].as_array().unwrap();
        assert_eq!(connections.len(), 1);
        assert_eq!(connections[0]["counts"]["files"], 1, "{body:?}");
        assert_eq!(connections[0]["counts"]["symbols"], 1, "{body:?}");
        assert_eq!(connections[0]["path_missing"], false);
    }

    // Hosted indexing persists without embeddings, so the old dense-only
    // search returned nothing for a symbol the graph plainly has.
    #[tokio::test]
    async fn local_search_finds_a_symbol_by_name_in_a_repo_indexed_without_embeddings() {
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (user, token) = signup(&accounts, "dev@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&user.tenant, user.id, "admin").unwrap();

        seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &user.tenant, "widgets");

        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);

        let resp = app.oneshot(Request::builder().uri("/local-search?q=greet").header("authorization", format!("Bearer {token}")).body(Body::empty()).unwrap()).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = body_json(resp).await;
        let results = body["results"].as_array().unwrap();
        assert!(results.iter().any(|r| r["name"] == "greet"), "{body:?}");
        let similarity = results[0]["similarity"].as_f64().unwrap();
        assert!(similarity > 0.0 && similarity <= 1.0, "similarity must stay a 0..1 relevance: {body:?}");
    }

    #[tokio::test]
    async fn gotchas_never_cross_tenants() {
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, owner_token) = signup(&accounts, "owner@example.com");
        let (other, other_token) = signup(&accounts, "other@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&owner.tenant, owner.id, "admin").unwrap();
        teams.add_member(&other.tenant, other.id, "admin").unwrap();

        let connection_id = seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &owner.tenant, "widgets");
        let path = crate::indexing::checkout_path(checkouts_dir.path(), &owner.tenant, &connection_id);
        let notes_dir = path.join(".agentops").join("notes");
        std::fs::create_dir_all(&notes_dir).unwrap();
        std::fs::write(notes_dir.join("gotcha.md"), "---\ntitle: \"A real gotcha\"\ntype: gotcha\n---\n\nSomething tricky.\n").unwrap();
        agentops_mcp::scan_and_persist(&path, false).unwrap();

        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);

        let owner_resp = app.clone().oneshot(Request::builder().uri("/gotchas").header("authorization", format!("Bearer {owner_token}")).body(Body::empty()).unwrap()).await.unwrap();
        let owner_body = body_json(owner_resp).await;
        assert_eq!(owner_body["gotchas"].as_array().unwrap().len(), 1, "{owner_body:?}");

        let other_resp = app.oneshot(Request::builder().uri("/gotchas").header("authorization", format!("Bearer {other_token}")).body(Body::empty()).unwrap()).await.unwrap();
        let other_body = body_json(other_resp).await;
        assert_eq!(other_body["gotchas"].as_array().unwrap().len(), 0, "a different tenant must never see this tenant's gotchas: {other_body:?}");
    }

    #[tokio::test]
    async fn node_detail_404s_when_a_different_tenant_requests_another_tenants_connection_id() {
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, owner_token) = signup(&accounts, "owner@example.com");
        let (other, other_token) = signup(&accounts, "other@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&owner.tenant, owner.id, "admin").unwrap();
        teams.add_member(&other.tenant, other.id, "admin").unwrap();

        let connection_id = seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &owner.tenant, "widgets");
        let path = crate::indexing::checkout_path(checkouts_dir.path(), &owner.tenant, &connection_id);
        let repo = agentops_mcp::repo_name(&path);
        let node_store = agentops_mcp::open_store(&path).unwrap();
        let node_id = node_store.nodes_by_kind(&repo, agentops_graph::NodeKind::Symbol).unwrap()[0].id;

        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);

        let owner_resp = app
            .clone()
            .oneshot(Request::builder().uri(format!("/repos/{connection_id}/nodes/{node_id}")).header("authorization", format!("Bearer {owner_token}")).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(owner_resp.status(), axum::http::StatusCode::OK);

        let other_resp = app
            .oneshot(Request::builder().uri(format!("/repos/{connection_id}/nodes/{node_id}")).header("authorization", format!("Bearer {other_token}")).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(other_resp.status(), axum::http::StatusCode::NOT_FOUND, "a different tenant must never resolve another tenant's connection id");
    }

    /// Live bug, 2026-10-09: /gotchas labels each gotcha with its store
    /// repo name (`<id>--<tenant>`), and the Gotchas screen posts curation
    /// with that -- every one 404'd ("153 of 153 couldn't be updated").
    #[tokio::test]
    async fn curation_accepts_the_store_repo_name_gotchas_lists_but_never_another_tenants() {
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, owner_token) = signup(&accounts, "owner@example.com");
        let (other, other_token) = signup(&accounts, "other@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&owner.tenant, owner.id, "admin").unwrap();
        teams.add_member(&other.tenant, other.id, "admin").unwrap();
        let connection_id = seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &owner.tenant, "widgets");

        let path = crate::indexing::checkout_path(checkouts_dir.path(), &owner.tenant, &connection_id);
        let repo = agentops_mcp::repo_name(&path);
        assert_eq!(repo, format!("{connection_id}--{}", owner.tenant));
        let node_id = agentops_mcp::open_store(&path)
            .unwrap()
            .add_node(agentops_graph::NewNode { kind: agentops_graph::NodeKind::Gotcha, repo: repo.clone(), path: None, name: Some("g".into()), container: None, start_line: None, end_line: None, content: Some("body".into()) })
            .unwrap();

        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);
        let post = |token: &str| {
            Request::builder()
                .method("POST")
                .uri(format!("/repos/{repo}/nodes/{node_id}/curation"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(json!({ "prominence": "full", "reason": null }).to_string()))
                .unwrap()
        };
        let resp = app.clone().oneshot(post(&owner_token)).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let resp = app.oneshot(post(&other_token)).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND, "another tenant must never resolve the owner's store name");
    }

    /// Milestone 2 item 1 end to end: a memory goes to `needs_review` (a
    /// reason is required), shows up in that bucket whatever its kind, gets
    /// its kind set (node and note file both), and every step is in the
    /// tenant's audit log with the acting user.
    #[tokio::test]
    async fn needs_review_is_listed_across_kinds_its_kind_can_be_set_and_every_curation_is_audited() {
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let teams_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, owner_token) = signup(&accounts, "owner@example.com");
        let teams = agentops_teams::TeamStore::open(&teams_dir.path().join("teams.db")).unwrap();
        teams.add_member(&owner.tenant, owner.id, "admin").unwrap();
        let connection_id = seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &owner.tenant, "widgets");
        let path = crate::indexing::checkout_path(checkouts_dir.path(), &owner.tenant, &connection_id);
        let repo = agentops_mcp::repo_name(&path);
        let notes_dir = crate::indexing::notes_dir_for_checkout(&path);
        std::fs::create_dir_all(&notes_dir).unwrap();
        std::fs::write(notes_dir.join("m.md"), "---\ntitle: \"m\"\ntype: knowledge\n---\n\nbody\n").unwrap();
        let node_id = agentops_mcp::open_store(&path)
            .unwrap()
            .add_node(agentops_graph::NewNode { kind: agentops_graph::NodeKind::Note, repo: repo.clone(), path: Some("vault:m.md".into()), name: Some("m".into()), container: None, start_line: None, end_line: None, content: Some("body".into()) })
            .unwrap();

        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);
        let post = |uri: String, body: Value| Request::builder().method("POST").uri(uri).header("authorization", format!("Bearer {owner_token}")).header("content-type", "application/json").body(Body::from(body.to_string())).unwrap();
        let curation = format!("/repos/{repo}/nodes/{node_id}/curation");

        let no_reason = app.clone().oneshot(post(curation.clone(), json!({ "prominence": "needs_review", "reason": " " }))).await.unwrap();
        assert_eq!(no_reason.status(), axum::http::StatusCode::BAD_REQUEST);
        let ok = app.clone().oneshot(post(curation.clone(), json!({ "prominence": "needs_review", "reason": "unclassified on import" }))).await.unwrap();
        assert_eq!(ok.status(), axum::http::StatusCode::OK);

        let listed = app.clone().oneshot(Request::builder().uri("/gotchas?bucket=needs_review").header("authorization", format!("Bearer {owner_token}")).body(Body::empty()).unwrap()).await.unwrap();
        let listed = body_json(listed).await;
        let entry = listed["gotchas"].as_array().unwrap().iter().find(|g| g["id"] == node_id).unwrap_or_else(|| panic!("{listed}")).clone();
        assert_eq!((entry["kind"].clone(), entry["prominence"].clone(), entry["curated"].clone()), (json!("Note"), json!("NeedsReview"), json!(false)));

        let bad_kind = app.clone().oneshot(post(format!("/repos/{repo}/nodes/{node_id}/kind"), json!({ "kind": "symbol" }))).await.unwrap();
        assert_eq!(bad_kind.status(), axum::http::StatusCode::BAD_REQUEST);
        let set_kind = app.clone().oneshot(post(format!("/repos/{repo}/nodes/{node_id}/kind"), json!({ "kind": "gotcha" }))).await.unwrap();
        assert_eq!(set_kind.status(), axum::http::StatusCode::OK);
        assert_eq!(agentops_mcp::open_store(&path).unwrap().get_node(&repo, node_id).unwrap().unwrap().kind, agentops_graph::NodeKind::Gotcha);
        assert!(std::fs::read_to_string(notes_dir.join("m.md")).unwrap().contains("type: gotcha"));
        let accepted = app.oneshot(post(curation, json!({ "prominence": "full", "reason": null }))).await.unwrap();
        assert_eq!(accepted.status(), axum::http::StatusCode::OK);

        let audit = agentops_teams::TeamStore::open(&teams_dir.path().join("teams.db")).unwrap().list_audit_log(&owner.tenant, None, None, None).unwrap();
        let mut actions: Vec<(String, Option<i64>)> = audit.iter().map(|e| (e.action.clone(), e.actor_user_id)).collect();
        actions.sort();
        assert_eq!(actions, vec![("node_curated".to_string(), Some(owner.id)), ("node_curated".to_string(), Some(owner.id)), ("node_kind_set".to_string(), Some(owner.id))]);
        assert!(audit.iter().any(|e| e.metadata.contains("needs_review") && e.metadata.contains("unclassified on import")), "{audit:?}");
    }

    #[tokio::test]
    async fn a_retitle_renames_the_node_and_its_file_refuses_a_taken_title_and_is_audited() {
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let teams_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, owner_token) = signup(&accounts, "owner@example.com");
        let teams = agentops_teams::TeamStore::open(&teams_dir.path().join("teams.db")).unwrap();
        teams.add_member(&owner.tenant, owner.id, "admin").unwrap();
        let connection_id = seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &owner.tenant, "widgets");
        let path = crate::indexing::checkout_path(checkouts_dir.path(), &owner.tenant, &connection_id);
        let repo = agentops_mcp::repo_name(&path);
        let notes_dir = crate::indexing::notes_dir_for_checkout(&path);
        std::fs::create_dir_all(&notes_dir).unwrap();
        std::fs::write(notes_dir.join("project-x.md"), "---\ntitle: \"project-x\"\ntype: knowledge\n---\n\nbody\n").unwrap();
        let (node_id, taken) = {
            let graph = agentops_mcp::open_store(&path).unwrap();
            let add = |p: &str, n: &str| graph.add_node(agentops_graph::NewNode { kind: agentops_graph::NodeKind::Note, repo: repo.clone(), path: Some(p.into()), name: Some(n.into()), container: None, start_line: None, end_line: None, content: Some("body".into()) }).unwrap();
            (add("vault:project-x.md", "project-x"), add("vault:already-here.md", "Already here"))
        };

        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);
        let post = |uri: String, body: Value| Request::builder().method("POST").uri(uri).header("authorization", format!("Bearer {owner_token}")).header("content-type", "application/json").body(Body::from(body.to_string())).unwrap();
        let title = |id: i64| format!("/repos/{repo}/nodes/{id}/title");

        let ok = app.clone().oneshot(post(title(node_id), json!({ "title": "Project X shipped its first release" }))).await.unwrap();
        assert_eq!(ok.status(), axum::http::StatusCode::OK);
        let node = agentops_mcp::open_store(&path).unwrap().get_node(&repo, node_id).unwrap().unwrap();
        assert_eq!((node.name.as_deref(), node.path.as_deref()), (Some("Project X shipped its first release"), Some("vault:project-x-shipped-its-first-release.md")));
        assert!(!notes_dir.join("project-x.md").exists());
        assert!(std::fs::read_to_string(notes_dir.join("project-x-shipped-its-first-release.md")).unwrap().contains("title: \"Project X shipped its first release\""));

        let clash = app.clone().oneshot(post(title(node_id), json!({ "title": "Already here" }))).await.unwrap();
        assert_eq!(clash.status(), axum::http::StatusCode::CONFLICT, "node {taken} holds that title");
        let empty = app.clone().oneshot(post(title(node_id), json!({ "title": "  " }))).await.unwrap();
        assert_eq!(empty.status(), axum::http::StatusCode::BAD_REQUEST);
        let same = app.oneshot(post(title(node_id), json!({ "title": "Project X shipped its first release" }))).await.unwrap();
        assert_eq!(body_json(same).await["changed"], json!(false));

        let audit = agentops_teams::TeamStore::open(&teams_dir.path().join("teams.db")).unwrap().list_audit_log(&owner.tenant, None, None, None).unwrap();
        let retitles: Vec<_> = audit.iter().filter(|e| e.action == "node_retitled").collect();
        assert_eq!(retitles.len(), 1, "only the real change is logged: {audit:?}");
        assert!(retitles[0].metadata.contains("project-x") && retitles[0].metadata.contains("first release"), "{:?}", retitles[0]);
    }

    #[tokio::test]
    async fn hook_events_round_trip_through_the_connections_store_and_never_cross_tenants() {
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, owner_token) = signup(&accounts, "owner@example.com");
        let (other, other_token) = signup(&accounts, "other@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&owner.tenant, owner.id, "admin").unwrap();
        teams.add_member(&other.tenant, other.id, "admin").unwrap();
        let connection_id = seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &owner.tenant, "widgets");
        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);
        let post = |event: &str, token: &str, payload: Value| {
            Request::builder()
                .method("POST")
                .uri(format!("/repos/{connection_id}/hooks/{event}"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(payload.to_string()))
                .unwrap()
        };

        // A prompt is recorded in the connection's store...
        let resp = app.clone().oneshot(post("userpromptsubmit", &owner_token, json!({ "session_id": "s1", "prompt": "fix the login bug" }))).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        // ...and the resume guide built from that same store shows it.
        let resp = app.clone().oneshot(post("sessionstart", &owner_token, json!({ "session_id": "s1", "source": "resume" }))).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = body_json(resp).await;
        let context = body["output"]["hookSpecificOutput"]["additionalContext"].as_str().unwrap_or_default().to_string();
        assert!(context.contains("fix the login bug"), "{body:?}");

        // The host-neutral names (H3) reach the same handlers.
        let resp = app.clone().oneshot(post("prompt.submit", &owner_token, json!({ "session_id": "s2", "prompt": "fix the signup bug" }))).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let body = body_json(app.clone().oneshot(post("session.open", &owner_token, json!({ "session_id": "s2", "source": "resume" }))).await.unwrap()).await;
        assert!(body["output"]["hookSpecificOutput"]["additionalContext"].as_str().unwrap_or_default().contains("fix the signup bug"), "{body:?}");
        assert!(body["capabilities"].is_array(), "session start says what the server offers: {body:?}");
        let body = body_json(app.clone().oneshot(post("prompt.submit", &owner_token, json!({ "session_id": "s2", "prompt": "and the logout bug" }))).await.unwrap()).await;
        assert!(body.get("capabilities").is_none(), "only session start carries them: {body:?}");

        let resp = app.clone().oneshot(post("nosuchevent", &owner_token, json!({}))).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND);
        let resp = app.clone().oneshot(post("session.close", &owner_token, json!({}))).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND, "session end is client-only: no store handler");
        let resp = app.oneshot(post("userpromptsubmit", &other_token, json!({ "session_id": "s1", "prompt": "x" }))).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND, "another tenant must never reach the owner's store");
    }

    #[tokio::test]
    async fn client_consolidation_asks_nothing_for_a_quiet_session_and_rejects_a_foreign_verdict() {
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, token) = signup(&accounts, "owner@example.com");
        let (_, other_token) = signup(&accounts, "other@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&owner.tenant, owner.id, "admin").unwrap();
        let connection_id = seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &owner.tenant, "widgets");
        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);
        let post = |rest: &str, token: &str, payload: Value| {
            let req = Request::builder().method("POST").uri(format!("/repos/{connection_id}/{rest}")).header("authorization", format!("Bearer {token}")).header("content-type", "application/json").body(Body::from(payload.to_string())).unwrap();
            let app = app.clone();
            async move {
                let resp = app.oneshot(req).await.unwrap();
                (resp.status(), body_json(resp).await)
            }
        };
        let (status, body) = post("memories/consolidate/requests", &token, json!({ "session_id": "quiet" })).await;
        assert_eq!((status, &body["requests"]), (axum::http::StatusCode::OK, &json!([])), "{body:?}");
        let verdict = json!({ "session_id": "quiet", "provider": "claude-code", "model": "m", "items": [{ "candidate_id": "m1-2", "digest": "d", "reply": "{\"worth\": true, \"kind\": \"gotcha\", \"title\": \"T\", \"body\": \"B\"}" }] });
        let (status, body) = post("memories/consolidate/verdicts", &token, verdict.clone()).await;
        assert_eq!((status, &body["ran"], &body["rejected"]), (axum::http::StatusCode::OK, &json!(false), &json!(["m1-2"])), "not this session's candidate: {body:?}");
        let (status, _) = post("memories/consolidate/verdicts", &other_token, verdict).await;
        assert!(status.is_client_error(), "another tenant never reaches the owner's store: {status}");
    }

    /// Every plan route once, the approval's stale, partial and success
    /// cases, and a viewer refused every write.
    #[tokio::test]
    async fn plan_routes_create_read_edit_and_approve_and_a_viewer_can_only_read() {
        use axum::http::StatusCode as S;
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, token) = signup(&accounts, "owner@example.com");
        let (viewer, viewer_token) = signup(&accounts, "viewer@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&owner.tenant, owner.id, "admin").unwrap();
        teams.add_member(&owner.tenant, viewer.id, "viewer").unwrap();
        accounts.switch_tenant(viewer.id, &owner.tenant).unwrap();
        let connection_id = seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &owner.tenant, "widgets");
        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);
        let call = |method: &str, rest: &str, token: &str, payload: Option<Value>| {
            let builder = Request::builder().method(method).uri(format!("/repos/{connection_id}/{rest}")).header("authorization", format!("Bearer {token}")).header("content-type", "application/json");
            let req = builder.body(payload.map(|p| Body::from(p.to_string())).unwrap_or_else(Body::empty)).unwrap();
            let app = app.clone();
            async move {
                let resp = app.oneshot(req).await.unwrap();
                let status = resp.status();
                // axum's own rejections (422) have a plain-text body.
                let bytes = resp.into_body().collect().await.unwrap().to_bytes();
                (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
            }
        };
        let contract = json!({ "goal": "g", "done_when": [{ "item": "works", "proof": "test" }], "owned_paths": ["src/a.rs"], "risk": "low" });
        let plan = json!({ "title": "P", "milestones": [{ "title": "M1", "phases": [{ "title": "a", "contract": contract }] }, { "title": "M2" }] });

        let (status, body) = call("POST", "plans", &token, Some(json!({ "title": "Bad", "milestones": [{ "title": "M", "phases": [{ "title": "x", "contract": { "risk": "low" } }] }] }))).await;
        assert_eq!(status, S::BAD_REQUEST, "an invalid contract: {body:?}");
        let (status, created) = call("POST", "plans", &token, Some(plan.clone())).await;
        assert_eq!(status, S::OK, "{created:?}");
        let plan_id = created["id"].as_i64().unwrap();
        let (m1, m2) = (created["milestones"][0]["id"].as_i64().unwrap(), created["milestones"][1]["id"].as_i64().unwrap());
        let a = created["milestones"][0]["phases"][0]["id"].as_i64().unwrap();
        let (status, list) = call("GET", "plans", &token, None).await;
        assert_eq!((status, list["plans"].as_array().map(Vec::len)), (S::OK, Some(1)));
        let (status, one) = call("GET", &format!("plans/{plan_id}"), &token, None).await;
        assert_eq!((status, one["milestones"][0]["approved"].clone()), (S::OK, json!(false)));
        assert_eq!(call("GET", "plans/999999", &token, None).await.0, S::NOT_FOUND);

        let (status, body) = call("PATCH", &format!("plans/{plan_id}"), &token, Some(json!({ "goal": "new" }))).await;
        assert_eq!((status, body["milestones"][0]["rev"].clone()), (S::OK, json!(2)), "a header edit raises rev");
        let (status, body) = call("PUT", &format!("plans/{plan_id}/phases"), &token, Some(json!({ "milestone_id": m2, "title": "b", "contract": contract }))).await;
        assert_eq!(status, S::OK, "{body:?}");
        let (status, _) = call("PUT", &format!("plans/{plan_id}/phases/{a}"), &token, Some(json!({ "milestone_id": m1, "title": "a2", "contract": contract }))).await;
        assert_eq!(status, S::OK);
        assert_eq!(call("PUT", &format!("plans/{plan_id}/phases"), &token, Some(json!({ "milestone_id": 999999, "title": "b", "contract": contract }))).await.0, S::NOT_FOUND, "a milestone of another plan");

        let start = || call("POST", &format!("plans/{plan_id}/phases/{a}/status"), &token, Some(json!({ "status": "running" })));
        assert_eq!(start().await.0, S::CONFLICT, "unapproved: no start");
        let current = call("GET", &format!("plans/{plan_id}"), &token, None).await.1;
        let rev = |i: usize| current["milestones"][i]["rev"].as_i64().unwrap();
        let shown = call("GET", &format!("plans/{plan_id}?render=true"), &token, None).await.1["text"].as_str().unwrap().to_string();
        assert!(shown.contains(&format!("agentops-plan: {plan_id} approve: m{m1}@{}", rev(0))), "{shown}");
        let (status, body) = call("POST", &format!("plans/{plan_id}/approve"), &token, Some(json!({ "session_id": "s1", "milestones": [{ "id": m1, "rev": rev(0) }, { "id": m2, "rev": 1 }], "presented": shown }))).await;
        assert_eq!(status, S::CONFLICT, "m2's rev moved on, so neither is approved: {body:?}");
        assert_eq!(call("GET", &format!("plans/{plan_id}"), &token, None).await.1["milestones"][0]["approved"], json!(false));
        let (status, body) = call("POST", &format!("plans/{plan_id}/approve"), &token, Some(json!({ "milestones": [{ "id": m1, "rev": rev(0) }], "presented": "not the rendering" }))).await;
        assert!(status == S::CONFLICT && body["error"].as_str().unwrap().contains("current rendering"), "accepted text that isn't the rendering: {body:?}");
        let (status, body) = call("POST", &format!("plans/{plan_id}/approve"), &token, Some(json!({ "milestones": [{ "id": m1, "rev": rev(0) }] }))).await;
        assert!(status == S::BAD_REQUEST && body["error"].as_str().unwrap().contains("presented"), "presented is required, read after the capability check: {status} {body:?}");
        let (status, body) = call("POST", &format!("plans/{plan_id}/approve"), &token, Some(json!({ "session_id": "s1", "milestones": [{ "id": m1, "rev": rev(0) }, { "id": m2, "rev": rev(1) }], "presented": shown, "approved_by": "spoofed" }))).await;
        assert_eq!((status, body["approved_by"].clone()), (S::OK, json!("owner@example.com")), "approved_by is the caller, not the body: {body:?}");
        let (status, body) = start().await;
        assert_eq!((status, body["status"].clone()), (S::OK, json!("running")), "{body:?}");
        assert_eq!(call("PUT", &format!("plans/{plan_id}/phases/{a}"), &token, Some(json!({ "milestone_id": m1, "title": "a3", "contract": contract }))).await.0, S::CONFLICT, "a running phase is locked");

        // A body that isn't a JSON object is a 400, never a panic.
        for bad in [json!(null), json!([]), json!("s"), json!(1)] {
            for (method, rest) in [("PATCH", format!("plans/{plan_id}")), ("PUT", format!("plans/{plan_id}/phases/{a}")), ("POST", format!("plans/{plan_id}/phases/{a}/status"))] {
                assert_eq!(call(method, &rest, &token, Some(bad.clone())).await.0, S::BAD_REQUEST, "{method} {rest} with {bad}");
            }
        }

        // A viewer reads, and is refused every write and the approval.
        assert_eq!(call("GET", &format!("plans/{plan_id}"), &viewer_token, None).await.0, S::OK);
        for (method, rest, payload) in [
            ("POST", "plans".to_string(), plan.clone()),
            ("PATCH", format!("plans/{plan_id}"), json!({ "goal": "x" })),
            ("PUT", format!("plans/{plan_id}/phases"), json!({ "milestone_id": m2, "title": "c", "contract": contract })),
            ("PUT", format!("plans/{plan_id}/phases/{a}"), json!({ "milestone_id": m1, "title": "c", "contract": contract })),
            ("POST", format!("plans/{plan_id}/phases/{a}/status"), json!({ "status": "in_review" })),
            ("POST", format!("plans/{plan_id}/approve"), json!({ "milestones": [{ "id": m1, "rev": 1 }], "presented": "x" })),
        ] {
            assert_eq!(call(method, &rest, &viewer_token, Some(payload)).await.0, S::FORBIDDEN, "{method} {rest}");
        }
    }

    /// SPM2 2.1: a member gets a running phase's contract-built handoff and
    /// a worker binds it through the receive route; a viewer gets 403, and
    /// a phase that isn't running is a 409.
    #[tokio::test]
    async fn a_member_hands_off_a_running_phase_through_the_route_and_a_viewer_cant() {
        use axum::http::StatusCode as S;
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, token) = signup(&accounts, "owner@example.com");
        let (member, member_token) = signup(&accounts, "member@example.com");
        let (viewer, viewer_token) = signup(&accounts, "viewer@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&owner.tenant, owner.id, "admin").unwrap();
        teams.add_member(&owner.tenant, member.id, "member").unwrap();
        teams.add_member(&owner.tenant, viewer.id, "viewer").unwrap();
        accounts.switch_tenant(member.id, &owner.tenant).unwrap();
        accounts.switch_tenant(viewer.id, &owner.tenant).unwrap();
        let connection_id = seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &owner.tenant, "widgets");
        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);
        let send = |method: &str, rest: String, token: &str, body: Body| {
            let req = Request::builder().method(method).uri(format!("/repos/{connection_id}/{rest}")).header("authorization", format!("Bearer {token}")).header("content-type", "application/json").body(body).unwrap();
            let app = app.clone();
            async move {
                let resp = app.oneshot(req).await.unwrap();
                let status = resp.status();
                let bytes = resp.into_body().collect().await.unwrap().to_bytes();
                (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
            }
        };
        let call = |method: &str, rest: String, token: &str, payload: Option<Value>| send(method, rest, token, payload.map(|p| Body::from(p.to_string())).unwrap_or_else(Body::empty));
        let contract = json!({ "goal": "build the plan handoff", "done_when": [{ "item": "the route works", "proof": "this test" }], "owned_paths": ["src/a.rs"], "risk": "low" });
        let (_, created) = call("POST", "plans".into(), &token, Some(json!({ "title": "P", "milestones": [{ "title": "M1", "phases": [{ "title": "a", "contract": contract }] }] }))).await;
        let (plan_id, m1, a) = (created["id"].as_i64().unwrap(), created["milestones"][0]["id"].as_i64().unwrap(), created["milestones"][0]["phases"][0]["id"].as_i64().unwrap());
        let handoff = format!("plans/{plan_id}/phases/{a}/handoff");
        let (status, body) = call("POST", handoff.clone(), &member_token, Some(json!({ "to_agent": "codex" }))).await;
        assert!(status == S::CONFLICT && body["error"].as_str().unwrap().contains("only for a running phase"), "pending: {status} {body:?}");
        let shown = call("GET", format!("plans/{plan_id}?render=true"), &token, None).await.1["text"].as_str().unwrap().to_string();
        assert_eq!(call("POST", format!("plans/{plan_id}/approve"), &token, Some(json!({ "milestones": [{ "id": m1, "rev": 1 }], "presented": shown }))).await.0, S::OK);
        assert_eq!(call("POST", format!("plans/{plan_id}/phases/{a}/status"), &token, Some(json!({ "status": "running" }))).await.0, S::OK);

        assert_eq!(call("POST", handoff.clone(), &viewer_token, Some(json!({ "to_agent": "codex" }))).await.0, S::FORBIDDEN, "a viewer lacks plans.edit");
        let (status, body) = call("POST", handoff.clone(), &member_token, Some(json!({ "to_agent": "codex" }))).await;
        assert_eq!(status, S::OK, "{body:?}");
        let guide = body["guide"].as_str().unwrap();
        assert!(guide.contains("## Goal\nbuild the plan handoff") && guide.contains("| the route works | this test |"), "{guide}");
        let (receipt, hash) = (body["receipt"]["receipt_id"].clone(), body["receipt"]["content_hash"].clone());
        assert_eq!(body["receipt"]["llm_fields"], json!(false));
        let (status, got) = call("POST", format!("sessions/handoff/{receipt}/receive"), &member_token, Some(json!({ "to_session": "w1", "agent": "codex", "content_hash": hash }))).await;
        assert_eq!((status, got["guide"].as_str()), (S::OK, Some(guide)), "a worker binds it like a session handoff");
        assert_eq!(call("POST", format!("plans/{plan_id}/phases/999999/handoff"), &member_token, Some(json!({ "to_agent": "codex" }))).await.0, S::NOT_FOUND);
        assert_eq!(call("POST", handoff.clone(), &member_token, Some(json!({ "to_agent": "gemini" }))).await.0, S::BAD_REQUEST);

        // SPM2 2.3 (gotcha 903711): the body is read after the capability
        // check, so a bad body is a 400 with a JSON error for a member and
        // still a 403 for a viewer.
        for bad in ["{}", r#"{"to_agent": 5}"#, "{not json", "[]"] {
            let (status, body) = send("POST", handoff.clone(), &member_token, Body::from(bad)).await;
            assert!(status == S::BAD_REQUEST && body["error"].is_string(), "member {bad}: {status} {body:?}");
        }
        for bad in ["{}", "{not json"] {
            assert_eq!(send("POST", handoff.clone(), &viewer_token, Body::from(bad)).await.0, S::FORBIDDEN, "viewer {bad}");
        }
    }

    /// SPM2 2.2 (ADR 0061): `/status` records base_sha and returns the
    /// frozen contract; a member with plans.approve approves a merge
    /// through `/approve` with `kind: "merge"`, a viewer gets 403 (a bad
    /// body too), and text that isn't the current merge rendering gets 409;
    /// then `/status` with head_sha and merged_sha moves the phase to done.
    #[tokio::test]
    async fn a_member_approves_a_merge_through_the_route_and_status_moves_it_to_done_with_the_shas() {
        use axum::http::StatusCode as S;
        let (base, head, merged) = ("b".repeat(40), "c".repeat(40), "d".repeat(40));
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, token) = signup(&accounts, "owner@example.com");
        let (member, member_token) = signup(&accounts, "member@example.com");
        let (viewer, viewer_token) = signup(&accounts, "viewer@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&owner.tenant, owner.id, "admin").unwrap();
        teams.add_member(&owner.tenant, member.id, "member").unwrap();
        teams.add_member(&owner.tenant, viewer.id, "viewer").unwrap();
        accounts.switch_tenant(member.id, &owner.tenant).unwrap();
        accounts.switch_tenant(viewer.id, &owner.tenant).unwrap();
        let connection_id = seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &owner.tenant, "widgets");
        let checkout = crate::indexing::checkout_path(checkouts_dir.path(), &owner.tenant, &connection_id);
        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);
        let send = |method: &str, rest: String, token: &str, body: Body| {
            let req = Request::builder().method(method).uri(format!("/repos/{connection_id}/{rest}")).header("authorization", format!("Bearer {token}")).header("content-type", "application/json").body(body).unwrap();
            let app = app.clone();
            async move {
                let resp = app.oneshot(req).await.unwrap();
                let status = resp.status();
                let bytes = resp.into_body().collect().await.unwrap().to_bytes();
                (status, serde_json::from_slice(&bytes).unwrap_or(Value::Null))
            }
        };
        let call = |method: &str, rest: String, token: &str, payload: Value| send(method, rest, token, Body::from(payload.to_string()));
        let contract = json!({ "goal": "merge it", "done_when": [{ "item": "merged", "proof": "this test" }], "owned_paths": ["src/a.rs"], "risk": "low" });
        let (_, created) = call("POST", "plans".into(), &token, json!({ "title": "P", "milestones": [{ "title": "M1", "phases": [{ "title": "a", "contract": contract }] }] })).await;
        let (plan_id, m1, a) = (created["id"].as_i64().unwrap(), created["milestones"][0]["id"].as_i64().unwrap(), created["milestones"][0]["phases"][0]["id"].as_i64().unwrap());
        let shown = send("GET", format!("plans/{plan_id}?render=true"), &token, Body::empty()).await.1["text"].as_str().unwrap().to_string();
        assert_eq!(call("POST", format!("plans/{plan_id}/approve"), &token, json!({ "milestones": [{ "id": m1, "rev": 1 }], "presented": shown })).await.0, S::OK);
        let status = format!("plans/{plan_id}/phases/{a}/status");

        // /status: the start records base_sha and returns the frozen contract.
        let (code, started) = call("POST", status.clone(), &member_token, json!({ "status": "running", "base_sha": base })).await;
        assert_eq!(code, S::OK, "{started:?}");
        assert_eq!((started["contract"]["goal"].clone(), started["base_sha"].clone()), (json!("merge it"), json!(base)), "{started:?}");
        assert_eq!(call("POST", status.clone(), &member_token, json!({ "status": "running", "base_sha": "nope" })).await.0, S::BAD_REQUEST, "a malformed sha");
        assert_eq!(call("POST", status.clone(), &member_token, json!({ "status": "in_review", "result": "the report" })).await.0, S::OK);
        let (_, one) = send("GET", format!("plans/{plan_id}"), &token, Body::empty()).await;
        assert_eq!(one["milestones"][0]["phases"][0]["base_sha"], json!(base), "stored");

        // Done before any merge approval is refused.
        let (code, body) = call("POST", status.clone(), &member_token, json!({ "status": "done", "head_sha": head, "merged_sha": merged })).await;
        assert!(code == S::CONFLICT && body["error"].as_str().unwrap().contains("no merge approval"), "{code} {body:?}");

        let plan = agentops_mcp::plans::get(agentops_mcp::open_store(&checkout).unwrap().as_ref(), &agentops_mcp::repo_name(&checkout), plan_id).unwrap();
        let rendering = agentops_mcp::plans::render_merge(&plan, a, &head, "main").unwrap();
        let approve = format!("plans/{plan_id}/approve");
        let merge = |presented: &str| json!({ "kind": "merge", "phase_id": a, "head_sha": head, "base_branch": "main", "presented": presented });
        assert_eq!(call("POST", approve.clone(), &viewer_token, merge(&rendering)).await.0, S::FORBIDDEN, "a viewer lacks plans.approve");
        assert_eq!(send("POST", approve.clone(), &viewer_token, Body::from("{not json")).await.0, S::FORBIDDEN, "a viewer's bad body is still a 403");
        assert_eq!(call("POST", approve.clone(), &viewer_token, json!({ "kind": "merge" })).await.0, S::FORBIDDEN);
        let (code, body) = call("POST", approve.clone(), &member_token, merge(&rendering.replace("the report", "another report"))).await;
        assert!(code == S::CONFLICT && body["error"].as_str().unwrap().contains("current merge rendering"), "wrong presented text: {code} {body:?}");
        assert_eq!(send("POST", approve.clone(), &member_token, Body::from("{not json")).await.0, S::BAD_REQUEST);
        assert_eq!(call("POST", approve.clone(), &member_token, json!({ "kind": "merge", "phase_id": a })).await.0, S::BAD_REQUEST, "missing fields");
        assert_eq!(call("POST", approve.clone(), &member_token, json!({ "kind": "revert", "presented": "x" })).await.0, S::BAD_REQUEST, "an unknown kind");
        let (code, body) = call("POST", approve.clone(), &member_token, merge(&format!("# Merge\n\n{rendering}\n## Scope\n"))).await;
        assert_eq!((code, body["merge_approved_sha"].clone(), body["approved_by"].clone()), (S::OK, json!(head), json!("member@example.com")), "{body:?}");

        // /status done: without both shas 400, another head 409, then done.
        assert_eq!(call("POST", status.clone(), &member_token, json!({ "status": "done", "head_sha": head })).await.0, S::BAD_REQUEST);
        assert_eq!(call("POST", status.clone(), &member_token, json!({ "status": "done", "head_sha": merged, "merged_sha": merged })).await.0, S::CONFLICT);
        assert_eq!(call("POST", status.clone(), &viewer_token, json!({ "status": "done", "head_sha": head, "merged_sha": merged })).await.0, S::FORBIDDEN);
        let (code, done) = call("POST", status.clone(), &member_token, json!({ "status": "done", "head_sha": head, "merged_sha": merged })).await;
        assert_eq!((code, done["status"].clone(), done["merged_sha"].clone(), done["merge_approved_sha"].clone()), (S::OK, json!("done"), json!(merged), json!(head)), "{done:?}");
        let (_, one) = send("GET", format!("plans/{plan_id}"), &token, Body::empty()).await;
        let p = &one["milestones"][0]["phases"][0];
        assert_eq!((p["status"].clone(), p["merged_sha"].clone(), p["merge_approved_by"].clone(), p["result"].clone()), (json!("done"), json!(merged), json!("member@example.com"), json!("the report")));
    }

    #[tokio::test]
    async fn a_session_hands_off_through_the_route_once_and_an_unbound_handoff_can_be_cancelled() {
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, token) = signup(&accounts, "owner@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&owner.tenant, owner.id, "admin").unwrap();
        let connection_id = seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &owner.tenant, "widgets");
        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);
        let post = |rest: &str, payload: Value| {
            let req = Request::builder().method("POST").uri(format!("/repos/{connection_id}/{rest}")).header("authorization", format!("Bearer {token}")).header("content-type", "application/json").body(Body::from(payload.to_string())).unwrap();
            let app = app.clone();
            async move {
                let resp = app.oneshot(req).await.unwrap();
                (resp.status(), body_json(resp).await)
            }
        };
        post("hooks/userpromptsubmit", json!({ "session_id": "s1", "prompt": "migrate the ledger" })).await;

        let (status, body) = post("sessions/handoff", json!({ "session_id": "s1", "to_agent": "codex", "reason": "quota" })).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body:?}");
        let receipt = body["receipt"]["receipt_id"].as_i64().unwrap();
        assert!(body["guide"].as_str().unwrap().contains("migrate the ledger") && body["receipt"]["content_hash"].as_str().unwrap().len() == 64, "{body:?}");
        let (status, body) = post("sessions/handoff", json!({ "session_id": "s1", "to_agent": "codex" })).await;
        assert!(status.is_server_error() && body["error"].as_str().unwrap().contains("already handed off"), "{body:?}");
        let (status, _) = post(&format!("sessions/handoff/{receipt}/cancel"), json!({})).await;
        assert_eq!(status, axum::http::StatusCode::OK);
        let (status, body) = post(&format!("sessions/handoff/{receipt}/cancel"), json!({})).await;
        assert_eq!((status, &body["state"], &body["still_refused"]), (axum::http::StatusCode::OK, &json!("cancelled"), &Value::Null), "a second cancel is still 200 with the state: {body:?}");
        let (status, body) = post("sessions/handoff/999999/cancel", json!({})).await;
        assert_eq!((status, &body["state"]), (axum::http::StatusCode::OK, &json!("unknown")), "{body:?}");
        // The JSON extractor refuses an unknown trigger with a plain-text body.
        let bad = Request::builder().method("POST").uri(format!("/repos/{connection_id}/sessions/handoff")).header("authorization", format!("Bearer {token}")).header("content-type", "application/json").body(Body::from(json!({ "session_id": "s1", "to_agent": "codex", "trigger": "weather" }).to_string())).unwrap();
        assert_eq!(app.clone().oneshot(bad).await.unwrap().status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY, "an unknown trigger is refused");
        let (status, again) = post("sessions/handoff", json!({ "session_id": "s1", "to_agent": "codex", "trigger": "quota" })).await;
        assert_eq!(status, axum::http::StatusCode::OK, "after a cancel the session can hand off again");
        let (status, body) = post("sessions/handoff", json!({ "session_id": "s1", "to_agent": "gemini" })).await;
        assert!(status.is_server_error() && body["error"].as_str().unwrap().contains("unknown agent"), "{body:?}");

        // The incoming session presents the receipt at its start.
        let presented = json!({ "receipt_id": again["receipt"]["receipt_id"], "content_hash": again["receipt"]["content_hash"] });
        let (_, wrong) = post("hooks/sessionstart", json!({ "session_id": "s2", "source": "startup", "agent": "claude-code", "handoff_receipt": presented })).await;
        assert_eq!(wrong["handoff_bound"], json!(false), "issued to codex: {wrong:?}");
        assert!(wrong["output"]["hookSpecificOutput"]["additionalContext"].as_str().unwrap().contains("not accepted"), "{wrong:?}");
        let (_, taken) = post("hooks/sessionstart", json!({ "session_id": "s2", "source": "startup", "agent": "codex", "handoff_receipt": presented })).await;
        assert_eq!(taken["handoff_bound"], json!(true), "{taken:?}");
        let (status, body) = post(&format!("sessions/handoff/{}/cancel", presented["receipt_id"]), json!({})).await;
        assert_eq!((status, &body["state"], &body["to_session"]), (axum::http::StatusCode::OK, &json!("bound"), &json!("s2")), "{body:?}");
        assert!(body["still_refused"].as_str().is_some_and(|r| r.contains("receipt")), "a taken receipt keeps the session refused: {body:?}");
        assert!(taken["output"]["hookSpecificOutput"]["additionalContext"].as_str().unwrap().contains("migrate the ledger"), "{taken:?}");
        let (_, plain) = post("hooks/sessionstart", json!({ "session_id": "s3", "source": "startup" })).await;
        assert!(plain["handoff_bound"].is_null(), "no receipt, no field value: {plain:?}");

        // H5a: the router binds a receipt itself, and finds a session's open
        // handoff when its handoff reply was lost.
        let get = |rest: String| {
            let req = Request::builder().method("GET").uri(format!("/repos/{connection_id}/{rest}")).header("authorization", format!("Bearer {token}")).body(Body::empty()).unwrap();
            let app = app.clone();
            async move {
                let resp = app.oneshot(req).await.unwrap();
                (resp.status(), body_json(resp).await)
            }
        };
        let (status, open) = get("sessions/s1/handoff".into()).await;
        assert_eq!((status, &open["handoff"]["to_session"], &open["handoff"]["trigger"]), (axum::http::StatusCode::OK, &json!("s2"), &json!("quota")), "{open:?}");
        let (_, none) = get("sessions/s3/handoff".into()).await;
        assert!(none["handoff"].is_null(), "{none:?}");
        let receive = |session: &str, agent: &str, hash: &Value| json!({ "to_session": session, "agent": agent, "content_hash": hash });
        let hash = &again["receipt"]["content_hash"];
        let (status, body) = post(&format!("sessions/handoff/{}/receive", presented["receipt_id"]), receive("s2", "codex", hash)).await;
        assert!(status == axum::http::StatusCode::OK && body["guide"].as_str().unwrap().contains("migrate the ledger"), "the taker can present it again: {status} {body:?}");
        let (status, body) = post(&format!("sessions/handoff/{}/receive", presented["receipt_id"]), receive("s9", "codex", hash)).await;
        assert!(status == axum::http::StatusCode::CONFLICT && body["error"].as_str().unwrap().contains("already taken"), "{status} {body:?}");

        let (_, fresh) = post("sessions/handoff", json!({ "session_id": "s2", "from_agent": "codex", "to_agent": "claude-code" })).await;
        let id = &fresh["receipt"]["receipt_id"];
        let (status, body) = post(&format!("sessions/handoff/{id}/receive"), receive("s4", "codex", &fresh["receipt"]["content_hash"])).await;
        assert!(status == axum::http::StatusCode::CONFLICT && body["error"].as_str().unwrap().contains("issued to claude-code"), "wrong agent: {body:?}");
        let (status, body) = post(&format!("sessions/handoff/{id}/receive"), receive("s4", "claude-code", &json!("0000"))).await;
        assert!(status == axum::http::StatusCode::CONFLICT && body["error"].as_str().unwrap().contains("hash"), "wrong hash: {body:?}");
        let (status, body) = post(&format!("sessions/handoff/{id}/receive"), receive("s4", "claude-code", &fresh["receipt"]["content_hash"])).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{body:?}");
        assert_eq!(get("sessions/s2/handoff".into()).await.1["handoff"]["to_session"], json!("s4"));
    }

    #[tokio::test]
    async fn a_hook_event_retried_with_its_key_runs_once_and_a_failed_one_can_be_retried() {
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, token) = signup(&accounts, "owner@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&owner.tenant, owner.id, "admin").unwrap();
        let connection_id = seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &owner.tenant, "widgets");
        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);
        let post = |event: &str, payload: Value| {
            let req = Request::builder().method("POST").uri(format!("/repos/{connection_id}/hooks/{event}")).header("authorization", format!("Bearer {token}")).header("content-type", "application/json").body(Body::from(payload.to_string())).unwrap();
            let app = app.clone();
            async move {
                let resp = app.oneshot(req).await.unwrap();
                (resp.status(), body_json(resp).await)
            }
        };
        let path = crate::indexing::checkout_path(checkouts_dir.path(), &owner.tenant, &connection_id);
        let graph = agentops_mcp::open_store(&path).unwrap();
        let repo = agentops_mcp::repo_name(&path);
        let prompts = |session: &str| graph.session_events(&repo, session).unwrap().iter().filter(|e| e.event_kind == "user_intent").count();

        let prompt = json!({ "session_id": "s1", "prompt": "fix the login bug", "event_id": "k1" });
        let (status, first) = post("userpromptsubmit", prompt.clone()).await;
        assert_eq!(status, axum::http::StatusCode::OK, "{first:?}");
        let (_, retried) = post("userpromptsubmit", prompt).await;
        assert_eq!(retried, first, "the retry gets the first call's reply");
        assert_eq!(prompts("s1"), 1, "and nothing is recorded twice");

        // A retry that arrives while the first call still runs gets no context.
        assert_eq!(graph.claim_hook_reply(&repo, "k2").unwrap(), agentops_graph::HookClaim::New);
        let (_, pending) = post("userpromptsubmit", json!({ "session_id": "s2", "prompt": "fix the login bug", "event_id": "k2" })).await;
        assert_eq!(pending, json!({ "output": null }));
        assert_eq!(prompts("s2"), 0);

        // A failed event frees its key, so the retry runs.
        let (status, _) = post("posttooluse", json!({ "session_id": "s3", "event_id": "k3" })).await;
        assert_eq!(status, axum::http::StatusCode::INTERNAL_SERVER_ERROR, "no tool_name: the handler fails");
        assert_eq!(graph.claim_hook_reply(&repo, "k3").unwrap(), agentops_graph::HookClaim::New, "the failed call released its key");
    }

    #[tokio::test]
    async fn node_similarity_scores_stored_vectors_skips_missing_ones_and_never_crosses_tenants() {
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, owner_token) = signup(&accounts, "owner@example.com");
        let (other, other_token) = signup(&accounts, "other@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&owner.tenant, owner.id, "admin").unwrap();
        teams.add_member(&other.tenant, other.id, "admin").unwrap();
        let connection_id = seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &owner.tenant, "widgets");

        let path = crate::indexing::checkout_path(checkouts_dir.path(), &owner.tenant, &connection_id);
        let (a, b, c, unembedded) = {
            let graph = agentops_mcp::open_store(&path).unwrap();
            let repo = agentops_mcp::repo_name(&path);
            let note = |name: &str| agentops_graph::upsert_node(graph.as_ref(), agentops_graph::NewNode { kind: agentops_graph::NodeKind::Note, repo: repo.clone(), path: Some(format!("vault:{name}")), name: Some(name.into()), container: None, start_line: None, end_line: None, content: Some(name.into()) }).unwrap();
            let (a, b, c, d) = (note("a"), note("b"), note("c"), note("d"));
            let vector = |i: usize| {
                let mut v = vec![0.0_f32; agentops_embeddings::EMBEDDING_DIM];
                v[i] = 1.0;
                v
            };
            graph.set_embedding(&repo, a, &vector(0)).unwrap();
            graph.set_embedding(&repo, b, &vector(0)).unwrap();
            graph.set_embedding(&repo, c, &vector(1)).unwrap();
            (a, b, c, d)
        };
        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);
        let get = |uri: String, token: &str| Request::builder().uri(uri).header("authorization", format!("Bearer {token}")).body(Body::empty()).unwrap();

        let resp = app.clone().oneshot(get(format!("/repos/{connection_id}/nodes/{a}/similarity?to={b},{c},{unembedded},999999"), &owner_token)).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let scores = body_json(resp).await["scores"].clone();
        assert!((scores[b.to_string()].as_f64().unwrap() - 1.0).abs() < 1e-6, "{scores}");
        assert!(scores[c.to_string()].as_f64().unwrap().abs() < 1e-6, "{scores}");
        assert_eq!(scores.as_object().unwrap().len(), 2, "a node with no vector, or no such node, is left out: {scores}");

        let resp = app.clone().oneshot(get(format!("/repos/{connection_id}/nodes/{a}/similarity"), &owner_token)).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK, "an absent `to` must not 400");
        assert_eq!(body_json(resp).await["scores"], json!({}));
        let resp = app.clone().oneshot(get(format!("/repos/{connection_id}/nodes/{unembedded}/similarity?to={a}"), &owner_token)).await.unwrap();
        assert_eq!(body_json(resp).await["scores"], json!({}));

        let resp = app.oneshot(get(format!("/repos/{connection_id}/nodes/{a}/similarity?to={b}"), &other_token)).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND, "another tenant must never reach the owner's store");
    }

    #[tokio::test]
    async fn recall_ranks_deeper_than_a_seed_records_no_session_and_never_crosses_tenants() {
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, owner_token) = signup(&accounts, "owner@example.com");
        let (other, other_token) = signup(&accounts, "other@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&owner.tenant, owner.id, "admin").unwrap();
        teams.add_member(&other.tenant, other.id, "admin").unwrap();
        let connection_id = seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &owner.tenant, "widgets");

        let path = crate::indexing::checkout_path(checkouts_dir.path(), &owner.tenant, &connection_id);
        let repo = agentops_mcp::repo_name(&path);
        {
            let graph = agentops_mcp::open_store(&path).unwrap();
            for n in 0..60 {
                let name = format!("webhook signature note {n}");
                agentops_graph::upsert_node(graph.as_ref(), agentops_graph::NewNode { kind: agentops_graph::NodeKind::Gotcha, repo: repo.clone(), path: Some(format!("vault:{n}.md")), name: Some(name.clone()), container: None, start_line: None, end_line: None, content: Some(name) }).unwrap();
            }
        }
        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);
        let post = |token: &str, body: Value| {
            Request::builder()
                .method("POST")
                .uri(format!("/repos/{connection_id}/recall"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };

        let resp = app.clone().oneshot(post(&owner_token, json!({ "prompt": "webhook signature", "limit": 500 }))).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let pointers = body_json(resp).await["pointers"].as_array().unwrap().clone();
        // recall_seed's candidate pool (PER_QUERY per keyword and kind)
        // bounds the list as much as the limit does.
        assert!(pointers.len() > 8 && pointers.len() <= super::RECALL_DEEP_MAX, "deeper than a seed, capped at {}: {}", super::RECALL_DEEP_MAX, pointers.len());
        assert_eq!(pointers[0]["kind"], "gotcha");
        assert!(pointers[0]["node_id"].as_i64().is_some() && pointers[0]["reason"].as_str().is_some());
        let graph = agentops_mcp::open_store(&path).unwrap();
        assert!(graph.session_events_for_repo(&repo, None).unwrap().is_empty(), "a recall probe records nothing");

        let resp = app.oneshot(post(&other_token, json!({ "prompt": "webhook signature" }))).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND, "another tenant must never reach the owner's store");
    }

    #[tokio::test]
    async fn work_recall_resolves_a_file_cue_records_no_session_and_never_crosses_tenants() {
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, owner_token) = signup(&accounts, "owner@example.com");
        let (other, other_token) = signup(&accounts, "other@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&owner.tenant, owner.id, "admin").unwrap();
        teams.add_member(&other.tenant, other.id, "admin").unwrap();
        let connection_id = seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &owner.tenant, "widgets");

        let path = crate::indexing::checkout_path(checkouts_dir.path(), &owner.tenant, &connection_id);
        let repo = agentops_mcp::repo_name(&path);
        let gotcha = {
            let graph = agentops_mcp::open_store(&path).unwrap();
            let node = |kind, path: &str, name: &str| agentops_graph::upsert_node(graph.as_ref(), agentops_graph::NewNode { kind, repo: repo.clone(), path: Some(path.into()), name: Some(name.into()), container: None, start_line: None, end_line: None, content: Some(name.into()) }).unwrap();
            let symbol = node(agentops_graph::NodeKind::Symbol, "src/hooks.rs", "handle");
            let gotcha = node(agentops_graph::NodeKind::Gotcha, "vault:g.md", "hook payload trap");
            graph.add_edge(&repo, gotcha, symbol, agentops_graph::EdgeRelation::Affects).unwrap();
            gotcha
        };
        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);
        let post = |token: &str, body: Value| {
            Request::builder()
                .method("POST")
                .uri(format!("/repos/{connection_id}/work-recall"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };

        let resp = app.clone().oneshot(post(&owner_token, json!({ "cue": { "kind": "file", "path": "src/hooks.rs" }, "sources": "affects_only" }))).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let candidates = body_json(resp).await["candidates"].as_array().unwrap().clone();
        assert_eq!(candidates.len(), 1);
        assert_eq!(candidates[0]["node_id"], json!(gotcha));
        assert_eq!(candidates[0]["reason"], "affects `handle`");
        let graph = agentops_mcp::open_store(&path).unwrap();
        assert!(graph.session_events_for_repo(&repo, None).unwrap().is_empty(), "a work-recall probe records nothing");

        let replay = |token: &str, body: Value| {
            Request::builder()
                .method("POST")
                .uri(format!("/repos/{connection_id}/work-recall/replay"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let steps = json!([{ "step": "cue", "cue": { "kind": "file", "path": "src/hooks.rs" } }, { "step": "cue", "cue": { "kind": "file", "path": "src/hooks.rs" } }]);
        let resp = app.clone().oneshot(replay(&owner_token, json!({ "steps": steps, "min_score": 0.1 }))).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let reply = body_json(resp).await;
        let injections = reply["injections"].as_array().unwrap();
        assert_eq!(injections.len(), 1, "shown once, never twice: {reply}");
        assert_eq!(injections[0]["shown"][0][0], json!(gotcha));
        // The returned log carries on: the next chunk doesn't show it again.
        let resp = app.clone().oneshot(replay(&owner_token, json!({ "events": reply["events"], "steps": [steps[0]], "min_score": 0.1 }))).await.unwrap();
        assert!(body_json(resp).await["injections"].as_array().unwrap().is_empty());
        // The ablation's sources reach the replay (their effect is tested in agentops-retrieval).
        let resp = app.clone().oneshot(replay(&owner_token, json!({ "steps": [steps[0]], "min_score": 0.1, "sources": "no_mentions" }))).await.unwrap();
        assert_eq!(body_json(resp).await["injections"][0]["shown"][0][0], json!(gotcha), "without mentions, Affects still reaches it");
        let resp = app.clone().oneshot(replay(&owner_token, json!({ "steps": [steps[0]], "sources": "no_such_source" }))).await.unwrap();
        assert!(resp.status().is_client_error(), "an unknown source is refused");
        assert!(graph.session_events_for_repo(&repo, None).unwrap().is_empty(), "a replay records nothing in the store");

        let resp = app.clone().oneshot(replay(&other_token, json!({ "steps": [] }))).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND);
        let resp = app.oneshot(post(&other_token, json!({ "cue": { "kind": "file", "path": "src/hooks.rs" } }))).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND, "another tenant must never reach the owner's store");
    }

    /// ADR 0054's backfill: classify proposes and writes nothing; class
    /// writes exactly what it's sent, refusing a bad batch before any write.
    #[tokio::test]
    async fn memory_classes_are_proposed_without_writing_then_assigned_as_sent() {
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, owner_token) = signup(&accounts, "owner@example.com");
        let (other, other_token) = signup(&accounts, "other@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&owner.tenant, owner.id, "admin").unwrap();
        teams.add_member(&other.tenant, other.id, "admin").unwrap();
        let connection_id = seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &owner.tenant, "widgets");
        let path = crate::indexing::checkout_path(checkouts_dir.path(), &owner.tenant, &connection_id);
        let repo = agentops_mcp::repo_name(&path);
        let (shipped, rule, symbol) = {
            let graph = agentops_mcp::open_store(&path).unwrap();
            let node = |kind, path: &str, name: &str| agentops_graph::upsert_node(graph.as_ref(), agentops_graph::NewNode { kind, repo: repo.clone(), path: Some(path.into()), name: Some(name.into()), container: None, start_line: None, end_line: None, content: Some(name.into()) }).unwrap();
            (node(agentops_graph::NodeKind::Note, "vault:a.md", "Widgets screen shipped end-to-end"), node(agentops_graph::NodeKind::Gotcha, "vault:b.md", "Widget ids are per tenant"), node(agentops_graph::NodeKind::Symbol, "src/w.rs", "widget"))
        };
        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);
        let send = |token: &str, rest: &str, body: Value| {
            Request::builder()
                .method("POST")
                .uri(format!("/repos/{connection_id}/memories/{rest}"))
                .header("authorization", format!("Bearer {token}"))
                .header("content-type", "application/json")
                .body(Body::from(body.to_string()))
                .unwrap()
        };
        let class_of = |id| agentops_mcp::open_store(&path).unwrap().get_node(&repo, id).unwrap().unwrap().memory_class;

        let resp = app.clone().oneshot(send(&owner_token, "classify", json!({}))).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let reply = body_json(resp).await;
        assert_eq!((reply["total"].clone(), reply["judge"].clone()), (json!(2), json!("heuristic")), "{reply}");
        let proposed = |id: i64| reply["proposals"].as_array().unwrap().iter().find(|p| p["node_id"] == json!(id)).unwrap()["memory_class"].clone();
        assert_eq!((proposed(shipped), proposed(rule)), (json!("progress"), json!("durable")));
        assert_eq!(class_of(shipped), agentops_graph::MemoryClass::Durable, "classify writes nothing");

        for bad in [json!([{ "node_id": shipped, "memory_class": "obsolete" }]), json!([{ "node_id": shipped, "memory_class": "progress", "class_until": "2026-12-01" }]), json!([{ "node_id": shipped, "memory_class": "progress" }, { "node_id": symbol, "memory_class": "progress" }])] {
            let resp = app.clone().oneshot(send(&owner_token, "class", json!({ "assign": bad }))).await.unwrap();
            assert_eq!(resp.status(), axum::http::StatusCode::UNPROCESSABLE_ENTITY, "{bad}");
        }
        assert_eq!(class_of(shipped), agentops_graph::MemoryClass::Durable, "a refused batch writes nothing");

        let resp = app.clone().oneshot(send(&owner_token, "class", json!({ "assign": [{ "node_id": shipped, "memory_class": "progress" }] }))).await.unwrap();
        assert_eq!(body_json(resp).await["assigned"], json!(1));
        assert_eq!(class_of(shipped), agentops_graph::MemoryClass::Progress);

        let resp = app.oneshot(send(&other_token, "class", json!({ "assign": [{ "node_id": rule, "memory_class": "progress" }] }))).await.unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::NOT_FOUND, "another tenant must never reach the owner's store");
    }

    #[tokio::test]
    async fn usage_sync_then_usage_json_round_trips_and_never_crosses_tenants() {
        let (store, secrets) = test_state();
        let checkouts_dir = tempfile::tempdir().unwrap();
        let accounts = agentops_accounts::AccountStore::open_in_memory().unwrap();
        let (owner, owner_token) = signup(&accounts, "owner@example.com");
        let (other, other_token) = signup(&accounts, "other@example.com");
        let teams = agentops_teams::TeamStore::open_in_memory().unwrap();
        teams.add_member(&owner.tenant, owner.id, "admin").unwrap();
        teams.add_member(&other.tenant, other.id, "admin").unwrap();

        let connection_id = seed_active_indexed_connection(checkouts_dir.path(), &store, secrets.as_ref(), &owner.tenant, "widgets");

        let app = crate::build_router(store, secrets, None, None, None, std::path::PathBuf::from("unused-docbrain-dir"), Some(accounts), Some(teams), agentops_repo_access::indexing_store::IndexingStore::open_in_memory().unwrap(), checkouts_dir.path().to_path_buf(), None);

        let entries = json!({ "entries": [{
            "session_id": "sess-1",
            "model": "claude-sonnet-5",
            "input_tokens": 1000,
            "output_tokens": 500,
            "cache_read_tokens": 0,
            "cache_write_tokens": 0,
            "cost_estimate_usd": 1.5,
            "session_started_at": "2026-09-03T00:00:00Z",
            "session_ended_at": "2026-09-03T01:00:00Z",
        }] });
        let sync_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/repos/{connection_id}/usage/sync"))
                    .header("authorization", format!("Bearer {owner_token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(entries.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(sync_resp.status(), axum::http::StatusCode::OK);
        assert_eq!(body_json(sync_resp).await["synced"], 1);

        let usage_resp = app
            .clone()
            .oneshot(Request::builder().uri(format!("/repos/{connection_id}/usage")).header("authorization", format!("Bearer {owner_token}")).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(usage_resp.status(), axum::http::StatusCode::OK);
        let usage_body = body_json(usage_resp).await;
        assert_eq!(usage_body["tokens"]["input_tokens"], 1000, "{usage_body:?}");
        assert_eq!(usage_body["tokens"]["output_tokens"], 500, "{usage_body:?}");

        // A newer CLI also sends per-session breakdowns; `repo` on the wire
        // is ignored in favour of the resolved connection.
        let with_reports = json!({ "entries": [], "reports": [{
            "repo": "someone-elses-repo",
            "session_id": "sess-1",
            "source": "transcript",
            "agent": "claude-code",
            "calls": 3,
            "total_context_tokens": 9000,
            "categories": { "tool:Bash": 6000, "baseline": 3000 },
            "resets": [{ "threshold": 150000, "resets": 0, "simulated_tokens": 9000, "savings": 0.0 }],
        }] });
        let resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/repos/{connection_id}/usage/sync"))
                    .header("authorization", format!("Bearer {owner_token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(with_reports.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), axum::http::StatusCode::OK);
        let usage_body = body_json(
            app.clone()
                .oneshot(Request::builder().uri(format!("/repos/{connection_id}/usage")).header("authorization", format!("Bearer {owner_token}")).body(Body::empty()).unwrap())
                .await
                .unwrap(),
        )
        .await;
        assert_eq!(usage_body["reports"][0]["total_context_tokens"], 9000, "{usage_body:?}");
        assert_eq!(usage_body["reports"][0]["top_categories"][0][0], "tool:Bash", "{usage_body:?}");

        let other_resp = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(format!("/repos/{connection_id}/usage/sync"))
                    .header("authorization", format!("Bearer {other_token}"))
                    .header("content-type", "application/json")
                    .body(Body::from(entries.to_string()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(other_resp.status(), axum::http::StatusCode::NOT_FOUND, "a different tenant must never be able to push usage into another tenant's connection");
    }
}
