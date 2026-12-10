//! `POST /mcp` -- the MCP Streamable HTTP transport (stateless mode: one
//! JSON response per POST, no SSE upgrade -- this server has no
//! server-initiated push, so the optional streaming half of the spec
//! doesn't apply) for a **remote-hosted** agentops instance. This is the
//! network-reachable counterpart to `agentops-mcp-server`'s stdio
//! `Dispatch` -- deliberately not a reuse of that struct, since its
//! `docbrain_store`/`heavy_index` fields are fixed per-process (a single
//! shared DB/Qdrant collection), not tenant-safe. Only `agentops_mcp`'s
//! tools are exposed here -- every one of them takes its own `path`
//! argument, which is what makes them safe to expose to many different
//! tenants from one process (data isolation is per-repo via `GraphStore`'s
//! own `repo`-scoping, unaffected by what's below). Each call still opens
//! its own logical store per invocation from the *caller's* point of view
//! (`agentops_mcp::call_tool` itself is unaware anything is shared) -- but
//! when `AGENTOPS_DATABASE_URL` selects `PostgresGraphStore`, the
//! underlying *connection pool* is now `AppState.pg_store`, shared across
//! every tenant/call in this process via `agentops_mcp::with_shared_postgres_store`
//! (see that function's own doc comment for the real incident this fixes:
//! without it, concurrent `/mcp` tool calls each opened an independent
//! pool and replayed the full schema DDL, causing real Postgres deadlocks
//! under load).
//!
//! **The `path` tool argument is never trusted as a literal filesystem
//! path here.** A local/stdio MCP client is a single trusted user's own
//! process -- a remote HTTP client is not. `path` must instead match a
//! `RepoConnection` id (or its `repo_url`) belonging to the caller's
//! tenant; it's resolved via `indexing::checkout_path` before reaching
//! `agentops_mcp::call_tool`. This is what stops a remote caller from
//! probing arbitrary paths on the server's filesystem.
//! The same rule covers other path-like arguments: `HOSTED_FORBIDDEN_ARGS`
//! (currently `notes_path`) is refused outright when a caller sends it. For
//! the note tools the server then sets `notes_path` itself, to the
//! connection's notes folder outside its checkout.
//!
//! **No role check here, by design**: any authenticated member of the org
//! may call every tool its access mode allows, including knowledge writes,
//! since that knowledge comes from working on the codebase (author decision,
//! 2026-10-13). The org-wide `mcp_access_mode` is the only gate.
//!
//! **`docbrain-mcp`'s tools are also dispatched from here** (library
//! docs/changelogs -- `list_libraries`, `search_docs`, etc.), mirroring
//! `agentops-mcp-server`'s local `Dispatch::call_tool`'s "check each tool
//! table's own name list, `agentops-mcp` -> `docbrain-mcp`" pattern. Unlike
//! `agentops_mcp`'s tools, these don't take a per-call `path` -- tenant
//! isolation instead routes to a separate SQLite file per tenant
//! (`docbrain_db_path_for_org(&state.docbrain_db_dir, Some(&caller.tenant))`),
//! the same per-tenant-file convention `docs_search_index_handler` already
//! uses elsewhere in this crate. `agentops-heavy-mcp`'s tools
//! (`semantic_search` etc.) are deliberately still not exposed here --
//! that needs its own tenant-safe `SemanticIndex` threading, out of scope
//! for this fix.

use axum::extract::State;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::{Extension, Json};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::tenant_repo::{register_repo, resolve_connection_path, unregister_repo, TenantCaller};
use crate::{docbrain_db_path_for_org, AppState};

/// Not one of `agentops_mcp::tool_specs()` -- see `handle_tools_call`'s
/// special-casing below for why (it needs `AppState`/tenant access that
/// generic tool signature doesn't carry). Appended to every `tools/list`
/// response here instead, so a client still discovers it via the normal
/// MCP listing rather than needing to know about it out-of-band.
fn register_repo_tool_definition() -> agentops_mcp::ToolDefinition {
    agentops_mcp::ToolDefinition {
        name: "register_repo",
        description: "Registers this repo as a connection for your organization, if it isn't connected yet. Use this when another tool call reports a repo/path isn't a recognized connection. Returns the existing connection if one already matches. Pass 'repo_url' (this repo's git remote) for a normal repo -- it still needs a human to finish connecting it (SSH deploy key or GitHub App) from Repositories -> Connect a repository before it can be scanned/indexed server-side. If the server can't or shouldn't clone this repo (no git remote, or a remote it has no access to), pass 'local_id' instead -- a short stable identifier you generate and reuse for this repo (e.g. a UUID) -- which registers it memory-only: notes and scans from this machine's own CLI attach to it directly, with no server-side clone or indexing.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "repo_url": { "type": "string", "description": "This repo's git remote URL. Omit if using local_id instead." },
                "local_id": { "type": "string", "description": "A stable identifier you generate for a repo with no git remote. Omit if using repo_url instead." },
                "name": { "type": "string", "description": "A short human-readable name for this repo (e.g. its directory name). Helps AgentOps recognize this same repo later if it gets a real GitHub connection, so the two don't end up as separate, duplicate connections. If omitted when using local_id, it's derived from local_id itself." },
            },
        }),
        annotations: agentops_mcp::ToolAnnotations { read_only_hint: false, destructive_hint: false, idempotent_hint: true, open_world_hint: false },
    }
}

/// Symmetry with `register_repo_tool_definition` -- see that fn's doc
/// comment for why this is special-cased the same way rather than going
/// through `agentops_mcp::call_tool`'s generic table.
fn unregister_repo_tool_definition() -> agentops_mcp::ToolDefinition {
    agentops_mcp::ToolDefinition {
        name: "unregister_repo",
        description: "Removes a repo connection for your organization by id. Does not wipe its graph/notes data -- for a full cleanup (connection + all recorded knowledge), use the web UI's \"Remove repository\" action instead.",
        input_schema: json!({
            "type": "object",
            "properties": {
                "id": { "type": "string", "description": "The connection id to remove, as shown by GET /repos or register_repo's own response." },
            },
            "required": ["id"],
        }),
        annotations: agentops_mcp::ToolAnnotations { read_only_hint: false, destructive_hint: true, idempotent_hint: true, open_world_hint: false },
    }
}

const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Core-tool arguments a remote caller may not pass, because the handler
/// would treat them as literal server filesystem paths. See the check in
/// `handle_tools_call`.
const HOSTED_FORBIDDEN_ARGS: &[&str] = &["notes_path"];
/// Core tools whose `notes_path` the server sets to the connection's notes
/// folder (`indexing::notes_dir_for_checkout`).
const NOTES_TOOLS: &[&str] = &["add_note", "ingest_notes", "init_agents_md"];
/// Tools outside `agentops-mcp`'s own access table that hosted `/mcp` serves
/// only in Full mode (author decision, 2026-10-13): `unregister_repo` is
/// destructive, and scraping and changelog sync fetch from the network on
/// the shared server. Hosted only -- a local stdio server belongs to its
/// user, and the web Libraries page gates by the `libraries.manage`
/// capability instead.
const HOSTED_FULL_ONLY_TOOLS: &[&str] = &["unregister_repo", "scrape_library", "sync_changelogs"];
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const PARSE_ERROR: i64 = -32700;

#[derive(Deserialize)]
pub(crate) struct JsonRpcRequest {
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

fn ok(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn err(id: Value, code: i64, message: impl Into<String>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.into() } })
}

/// A JSON-RPC *notification* (no `id`, e.g. `notifications/initialized`)
/// gets `202 Accepted` with no body per the Streamable HTTP spec, not a
/// JSON-RPC response -- there's nothing to reply to.
pub(crate) async fn mcp_handler(Extension(caller): Extension<TenantCaller>, State(state): State<AppState>, body: Result<Json<JsonRpcRequest>, axum::extract::rejection::JsonRejection>) -> Response {
    let Json(request) = match body {
        Ok(v) => v,
        Err(e) => return (StatusCode::BAD_REQUEST, Json(err(Value::Null, PARSE_ERROR, format!("parse error: {e}")))).into_response(),
    };
    let Some(id) = request.id else {
        return StatusCode::ACCEPTED.into_response();
    };

    let response = match request.method.as_str() {
        "initialize" => ok(
            id,
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "agentops-heavy-api", "version": env!("CARGO_PKG_VERSION") },
            }),
        ),
        "tools/list" => {
            let mode = resolve_access_mode(&state, &caller.tenant);
            let mut tools = agentops_mcp::list_tools(mode);
            tools.push(register_repo_tool_definition());
            tools.push(unregister_repo_tool_definition());
            // `docbrain_mcp::ToolDefinition` is a structurally similar but
            // distinct type from `agentops_mcp::ToolDefinition` -- both
            // serialize to the same MCP JSON shape, so the merged list is
            // built as `Value`s rather than trying to share one Rust type
            // across the two crates.
            let mut tools: Vec<Value> = tools.into_iter().map(|t| serde_json::to_value(t).unwrap()).collect();
            tools.extend(docbrain_mcp::list_tools().into_iter().map(|t| serde_json::to_value(t).unwrap()));
            if mode == agentops_mcp::AccessMode::Advisor {
                tools.retain(|t| !t["name"].as_str().is_some_and(|n| HOSTED_FULL_ONLY_TOOLS.contains(&n)));
            }
            ok(id, json!({ "tools": tools }))
        }
        "tools/call" => handle_tools_call(&state, &caller, id, &request.params).await,
        other => err(id, METHOD_NOT_FOUND, format!("method not found: {other}")),
    };
    Json(response).into_response()
}

/// Resolves the caller's tenant's own `mcp_access_mode` setting
/// (`GET/PUT /team/mcp-access-mode`, admin-toggleable, defaults `"advisor"`
/// -- read-only) instead of the single process-wide `AppState.mode`
/// (`AGENTOPS_ACCESS_MODE` env var). Falls back to `state.mode` when
/// `accounts`/`teams` aren't wired up at all -- the self-hosted,
/// single-operator deployment shape this crate's own `AppState.teams` doc
/// comment already models as `None`, where there's no per-tenant setting to
/// look up and the env var remains the only knob. `add_note`/`ingest_notes`
/// are unaffected by whatever this resolves to either way -- see those two
/// `ToolSpec.access` fields in `agentops-mcp::tools`.
fn resolve_access_mode(state: &AppState, tenant: &str) -> agentops_mcp::AccessMode {
    state
        .teams
        .as_ref()
        .and_then(|teams| teams.lock().unwrap().mcp_access_mode(tenant).ok().flatten())
        .map(|mode| if mode == "full" { agentops_mcp::AccessMode::Full } else { agentops_mcp::AccessMode::Advisor })
        .unwrap_or(state.mode)
}

/// Opens the caller's own per-tenant docbrain store
/// (`docbrain_db_path_for_org`) fresh, inside `spawn_blocking`, and
/// dispatches one docbrain tool call against it. Shared by `/mcp`'s
/// `tools/call` dispatch and `libraries_http.rs`'s REST tool-call route —
/// extracted so there's exactly one place that opens a per-tenant docbrain
/// store for a tool call, not two copies of the same idiom.
pub(crate) async fn call_docbrain_tool(state: &AppState, tenant: &str, name: &str, mut arguments: Value) -> Value {
    let db_path = docbrain_db_path_for_org(&state.docbrain_db_dir, Some(tenant));
    let name = name.to_string();
    // `scrape_library` is the one docbrain tool with an optional paid-API
    // fallback (Firecrawl, for JS-rendered doc pages the default
    // ureq+scraper path can't see) -- resolved vault-only, same as
    // `resolve_linear_config`, and threaded through `arguments` rather
    // than `docbrain_mcp::call_tool`'s dispatcher signature, since every
    // tool handler shares that one function-pointer shape and this is the
    // only one that needs a per-tenant secret. `None` (no key stored) is
    // the common case and changes nothing about today's scrape behavior.
    if name == "scrape_library" {
        // Distinguish "no key configured" (expected, common, silent) from
        // a real vault error (corrupted store, unreachable DB) -- a
        // council review of this code caught an earlier version
        // collapsing both into the same `None` via `.unwrap_or(None)`,
        // which would have silently masked a real vault failure as "this
        // tenant just didn't set up Firecrawl".
        let firecrawl_key = {
            let credentials = state.credentials.lock().unwrap();
            match crate::resolve_firecrawl_key(&credentials, state.secrets.as_ref(), tenant) {
                Ok(key) => key,
                Err(e) => {
                    eprintln!("call_docbrain_tool: failed to resolve Firecrawl key for tenant {tenant:?}, proceeding without the fallback: {e}");
                    None
                }
            }
        };
        if let (Some(key), Some(obj)) = (firecrawl_key, arguments.as_object_mut()) {
            obj.insert("_firecrawl_api_key".to_string(), json!(key));
        }
    }
    let call_result = tokio::task::spawn_blocking(move || {
        let store = docbrain_graph::SqliteDocbrainStore::open(&db_path)?;
        Ok::<_, anyhow::Error>(docbrain_mcp::call_tool(&store, &db_path, &name, &arguments))
    })
    .await;
    match call_result {
        Ok(Ok(Ok(result))) => serde_json::to_value(result).unwrap(),
        Ok(Ok(Err(refusal))) => json!({ "content": [{ "type": "text", "text": refusal }], "isError": true }),
        Ok(Err(e)) => json!({ "content": [{ "type": "text", "text": format!("opening docbrain store: {e}") }], "isError": true }),
        Err(e) => json!({ "content": [{ "type": "text", "text": format!("tool call panicked: {e}") }], "isError": true }),
    }
}

async fn handle_tools_call(state: &AppState, caller: &TenantCaller, id: Value, params: &Value) -> Value {
    let Some(name) = params.get("name").and_then(|v| v.as_str()) else {
        return err(id, INVALID_PARAMS, "missing 'name' in tools/call params");
    };
    let empty = json!({});
    let mut arguments = params.get("arguments").cloned().unwrap_or(empty);
    let mode = resolve_access_mode(state, &caller.tenant);
    if mode == agentops_mcp::AccessMode::Advisor && HOSTED_FULL_ONLY_TOOLS.contains(&name) {
        let message = format!("tool '{name}' requires Full access mode; an org admin can switch the org to Full on the Team page.");
        return ok(id, json!({ "content": [{ "type": "text", "text": message }], "isError": true }));
    }

    if name == "register_repo" {
        let repo_url = arguments.get("repo_url").and_then(|v| v.as_str());
        let local_id = arguments.get("local_id").and_then(|v| v.as_str());
        let name = arguments.get("name").and_then(|v| v.as_str());
        if repo_url.is_none() && local_id.is_none() {
            return err(id, INVALID_PARAMS, "register_repo requires either 'repo_url' or 'local_id' in its arguments");
        }
        let message = register_repo(state, &caller.tenant, repo_url, local_id, name);
        return ok(id, json!({ "content": [{ "type": "text", "text": message }], "isError": false }));
    }

    if name == "unregister_repo" {
        let Some(repo_id) = arguments.get("id").and_then(|v| v.as_str()) else {
            return err(id, INVALID_PARAMS, "unregister_repo requires 'id' in its arguments");
        };
        let message = unregister_repo(state, &caller.tenant, repo_id);
        return ok(id, json!({ "content": [{ "type": "text", "text": message }], "isError": false }));
    }

    if docbrain_mcp::list_tools().iter().any(|t| t.name == name) {
        let result = call_docbrain_tool(state, &caller.tenant, name, arguments.clone()).await;
        return ok(id, result);
    }

    // Only `path` is rewritten into the tenant's checkout below; any other
    // argument naming a server path would reach the handler as a literal
    // path. `notes_path` (add_note, ingest_notes, init_agents_md) did:
    // a caller could read every tenant's checkouts or write files anywhere.
    // Hosted notes always use the connection's own notes folder instead.
    if let Some(forbidden) = HOSTED_FORBIDDEN_ARGS.iter().find(|key| arguments.get(**key).is_some()) {
        let message = format!("'{forbidden}' is not accepted on the hosted server; notes go to the connection's own notes folder.");
        return ok(id, json!({ "content": [{ "type": "text", "text": message }], "isError": true }));
    }

    // `add_note personal: true` is a fact about the person, not the repo:
    // it goes to the caller's personal connection (milestone 5 item 4).
    if let Some(obj) = arguments.as_object_mut() {
        // `_client` is the stdio server's `clientInfo` name (H1). Hosted has
        // none, so a value here is the caller's own claim, and provenance is
        // write-once: a spoofed writer would stick.
        obj.remove("_client");
        if obj.remove("personal").and_then(|v| v.as_bool()) == Some(true) && name == "add_note" {
            obj.insert("path".into(), json!(crate::personal::PERSONAL_ALIAS));
        }
        // `review_repo` marks memories already copied to the caller's
        // personal memories, which are keyed by user, not by the repo's
        // tenant: the server passes that checkout, never the caller.
        obj.remove("personal_path");
        obj.remove("personal_notes_path");
        if name == "review_repo" || name == "record_snippet_install" {
            if let Some(Ok(Some(path))) = caller.user_id.map(|uid| crate::personal::personal_path(state, uid, false)) {
                obj.insert("personal_path".into(), json!(path.display().to_string()));
            }
        }
        // `save_snippet`'s `path` is the repo the code comes from; the
        // snippet itself goes to the caller's personal memories, created
        // on the first save, with notes in that connection's notes folder.
        if name == "save_snippet" {
            if let Some(Ok(Some(path))) = caller.user_id.map(|uid| crate::personal::personal_path(state, uid, true)) {
                obj.insert("personal_notes_path".into(), json!(crate::indexing::notes_dir_for_checkout(&path).display().to_string()));
                obj.insert("personal_path".into(), json!(path.display().to_string()));
            }
        }
    }

    if let Some(connection_ref) = arguments.get("path").and_then(|v| v.as_str()).map(str::to_string) {
        let resolved = if connection_ref == crate::personal::PERSONAL_ALIAS {
            match caller.user_id {
                Some(user_id) => match crate::personal::personal_path(state, user_id, NOTES_TOOLS.contains(&name)) {
                    Ok(Some(path)) => Ok(path),
                    Ok(None) => Err("you have no personal memories yet; add_note with personal: true records the first".to_string()),
                    Err(message) => Err(message),
                },
                None => Err("personal memories need a signed-in user or a personal API key".to_string()),
            }
        } else {
            resolve_connection_path(state, &caller.tenant, &connection_ref)
        };
        match resolved {
            Ok(resolved) => {
                arguments["path"] = json!(resolved.display().to_string());
                // Server-set, never caller-set (refused above): the
                // connection's notes folder outside its checkout, which
                // indexing deletes and re-clones on every job.
                if NOTES_TOOLS.contains(&name) {
                    let notes_dir = crate::indexing::notes_dir_for_checkout(&resolved);
                    if let Err(e) = std::fs::create_dir_all(&notes_dir) {
                        return ok(id, json!({ "content": [{ "type": "text", "text": format!("creating the notes folder: {e}") }], "isError": true }));
                    }
                    arguments["notes_path"] = json!(notes_dir.display().to_string());
                }
            }
            Err(message) => {
                return ok(id, json!({ "content": [{ "type": "text", "text": message }], "isError": true }));
            }
        }
    }

    // `spawn_blocking` -- required, not just a performance nicety. See
    // this module's doc comment note on `agentops_mcp::call_tool`; a real
    // panic ("Cannot start a runtime from within a runtime") caught live
    // against a Postgres-backed deployment is what surfaced this, here and
    // in `agentops-api`'s pre-existing `/tools/{name}` route.
    //
    // `with_shared_postgres_store` -- scopes `state.pg_store` as
    // `open_store`'s override for the duration of this one call, so every
    // `tools.rs` handler this dispatches to transparently reuses the shared
    // pool instead of connecting fresh. See that function's own doc
    // comment for the real incident (concurrent `/mcp` calls deadlocking
    // Postgres) this fixes.
    let name = name.to_string();
    let pg_store = state.pg_store.clone();
    let call_result = tokio::task::spawn_blocking(move || agentops_mcp::with_shared_postgres_store(pg_store.as_ref(), || agentops_mcp::call_tool(mode, &name, &arguments))).await;
    let result = match call_result {
        Ok(Ok(result)) => serde_json::to_value(result).unwrap(),
        Ok(Err(refusal)) => json!({ "content": [{ "type": "text", "text": refusal }], "isError": true }),
        Err(e) => json!({ "content": [{ "type": "text", "text": format!("tool call panicked: {e}") }], "isError": true }),
    };
    ok(id, result)
}
