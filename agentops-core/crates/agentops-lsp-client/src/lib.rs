//! A narrow, best-effort client for one `rust-analyzer` process.
//!
//! `document_symbols` was this crate's original purpose (disambiguating
//! Rust symbols in cases Tree-sitter's own extraction structurally
//! couldn't) -- since superseded: both cited motivating cases were tested
//! live and found to need no LSP involvement at all (generic/blanket impls:
//! already fully resolved by `ast_extract.rs`'s own syntactic `trait`-field
//! read) or to not be visible via this request at all (macro-generated
//! impls: confirmed live that `documentSymbol` shows none of a macro's
//! expansion, for either declarative or derive macros). Kept because it's
//! tested and working, not because it's still load-bearing for the pilot.
//!
//! `expand_macro` is the crate's real remaining value: `rust-analyzer`'s
//! own custom `rust-analyzer/expandMacro` LSP extension returns the literal
//! expanded Rust source text for a `macro_rules!`-style invocation --
//! something Tree-sitter structurally cannot see (it only ever parses the
//! invocation's call-site syntax, never its expansion). That text can be
//! fed straight back through `agentops_scanner::extract_symbols`, the exact
//! same path a normal scan already uses, producing real `Symbol` entries
//! indistinguishable in shape from hand-written ones -- no new graph
//! concept needed. Confirmed live this session **not** to work for
//! `#[derive(...)]`-style invocations (the request returns `null` at every
//! attempted position) -- that class of macro is out of scope for this
//! capability.
//!
//! Every public entry point returns `Result` and is meant to be treated as
//! best-effort by callers: a missing `rust-analyzer` binary, a workspace
//! that doesn't build, a slow/timed-out handshake, or (for `expand_macro`)
//! a position that isn't a `macro_rules!`-expandable invocation are all
//! normal, expected outcomes here, never a reason to fail or block a scan.
//! The already-shipped Tree-sitter-only extraction remains the floor.
//!
//! Verified live against a real `rust-analyzer 1.97.1` process during this
//! crate's own spikes (see the project's recorded knowledge graph and the
//! LSP pilot plan for the verification): `async-lsp` + `tokio::process` +
//! `tokio-util`'s `compat` feature is sufficient -- no need for a second,
//! independent async-runtime crate (`async-process`, used by `async-lsp`'s
//! own canonical example) purely for process-spawning compatibility.

use std::ops::ControlFlow;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use anyhow::{Context, Result};
use async_lsp::concurrency::ConcurrencyLayer;
use async_lsp::lsp_types::notification::{LogMessage, Progress, PublishDiagnostics, ShowMessage};
use async_lsp::lsp_types::request::WorkDoneProgressCreate;
use async_lsp::lsp_types::{
    ClientCapabilities, DidOpenTextDocumentParams, DocumentSymbolParams, DocumentSymbolResponse, InitializeParams, InitializedParams, Position, ReferenceContext, ReferenceParams,
    ProgressParamsValue, TextDocumentIdentifier, TextDocumentItem, TextDocumentPositionParams, Url, WindowClientCapabilities, WorkDoneProgress,
};
use async_lsp::panic::CatchUnwindLayer;
use async_lsp::router::Router;
use async_lsp::LanguageServer;
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tower::ServiceBuilder;

/// Pause between retries of a request rust-analyzer rejected as
/// `ContentModified` -- see `is_content_modified`.
const CONTENT_MODIFIED_RETRY_DELAY: Duration = Duration::from_millis(250);

/// How long to wait for rust-analyzer's first `$/progress` begin after the
/// handshake before giving up on progress tracking (the old fixed settle
/// delay), and how long no work must be in progress to count as settled.
const FIRST_PROGRESS_WAIT: Duration = Duration::from_secs(5);
const PROGRESS_QUIET: Duration = Duration::from_millis(500);

/// rust-analyzer's open `$/progress` work: whether any has begun, and the
/// tokens begun but not yet ended.
#[derive(Default)]
struct ProgressState {
    begun: bool,
    open: std::collections::HashSet<String>,
}

/// rust-analyzer answers `ContentModified` (-32801) when its view of the
/// workspace changed mid-request -- typically while it's still loading the
/// project right after spawn. The LSP spec expects the client to retry, so
/// position-based requests here do, until their `request_timeout` is spent.
/// Seen live in CI on a loaded box: `references` failed outright on the
/// first attempt.
fn is_content_modified(e: &async_lsp::Error) -> bool {
    matches!(e, async_lsp::Error::Response(r) if r.code == async_lsp::ErrorCode::CONTENT_MODIFIED)
}

/// One resolved symbol from a real language server's own
/// `textDocument/documentSymbol` response -- deliberately a plain, minimal
/// shape, not `lsp_types::SymbolInformation`/`DocumentSymbol` themselves, so
/// callers (e.g. `agentops-scanner`) never need this crate's `async-lsp`/
/// `lsp-types` dependency in their own signatures.
#[derive(Debug, Clone, PartialEq)]
pub struct LspSymbol {
    pub name: String,
    /// A ready-made disambiguator string when this symbol sits inside a
    /// container the language server can name precisely -- e.g.
    /// `"impl Foo"` for an inherent impl's method, `"impl SomeTrait for Foo"`
    /// for a trait impl's -- verified live to already distinguish exactly
    /// the case Tree-sitter's own `container` field can't on its own for
    /// generic/blanket impls.
    pub container_name: Option<String>,
    /// 1-indexed, matching `agentops_scanner::Symbol`'s own convention.
    pub start_line: u32,
    pub end_line: u32,
}

/// One `textDocument/references` hit -- a plain, minimal shape (not
/// `lsp_types::Location` itself), matching `LspSymbol`'s own "callers never
/// need this crate's `async-lsp`/`lsp-types` dependency in their own
/// signatures" convention.
#[derive(Debug, Clone, PartialEq)]
pub struct LspLocation {
    /// Absolute path, matching what callers already pass in to the request
    /// (not re-derived from the response's own `file://` URI, which could in
    /// principle point outside the queried workspace for a cross-crate
    /// reference -- round-tripping through `Url::to_file_path` keeps this
    /// crate's "never assume, verify" convention rather than silently
    /// dropping or mis-resolving a URI shape we haven't tested live).
    pub path: std::path::PathBuf,
    /// 0-indexed, matching raw LSP convention -- deliberately *not*
    /// normalized to `LspSymbol`'s 1-indexed convention here, since a
    /// reference location is a point (line, character), not a line range,
    /// and the two aren't comparable the way `LspSymbol::start_line` is to
    /// `agentops_scanner::Symbol::start_line`. Callers mapping this back to
    /// a symbol's enclosing line range must account for the offset
    /// themselves.
    pub line: u32,
    pub character: u32,
}

const DEFAULT_RUST_ANALYZER_BIN: &str = "rust-analyzer";

/// `rust-analyzer/expandMacro` -- a custom, non-standard LSP extension (not
/// part of `lsp_types::request`'s built-in set), documented at
/// rust-analyzer.github.io/book/contributing/lsp-extensions.html and
/// verified live this session against a real server. `async-lsp` supports
/// arbitrary custom requests by implementing `lsp_types::request::Request`
/// directly, the same mechanism its own generated omni-trait methods use
/// internally.
#[derive(serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExpandMacroParams {
    text_document: TextDocumentIdentifier,
    position: async_lsp::lsp_types::Position,
}

#[derive(serde::Serialize, serde::Deserialize)]
struct ExpandedMacro {
    #[allow(dead_code)]
    name: String,
    expansion: String,
}

enum ExpandMacro {}
impl async_lsp::lsp_types::request::Request for ExpandMacro {
    type Params = ExpandMacroParams;
    type Result = ExpandedMacro;
    const METHOD: &'static str = "rust-analyzer/expandMacro";
}

/// Same "call `shutdown_background()` on the runtime's own drop, not the
/// default blocking drop" precedent as
/// `agentops-graph-pg::PostgresGraphStore`'s own `RuntimeGuard` -- avoids a
/// "cannot drop a runtime in a context where blocking is not allowed" panic
/// if this ever gets dropped from inside another async context.
struct RuntimeGuard(Option<tokio::runtime::Runtime>);

impl Drop for RuntimeGuard {
    fn drop(&mut self) {
        if let Some(rt) = self.0.take() {
            rt.shutdown_background();
        }
    }
}

impl std::ops::Deref for RuntimeGuard {
    type Target = tokio::runtime::Runtime;
    fn deref(&self) -> &tokio::runtime::Runtime {
        self.0.as_ref().unwrap()
    }
}

/// A live connection to one `rust-analyzer` process, indexing one Cargo
/// workspace. Spawn once per scan (not once per file -- re-spawning per
/// file would re-pay the whole workspace's indexing cost every time),
/// query `document_symbols` per file, then let this drop (or call
/// `shutdown` explicitly) when done with the whole pass.
pub struct LspClient {
    rt: RuntimeGuard,
    server: async_lsp::ServerSocket,
    mainloop_task: tokio::task::JoinHandle<Result<(), async_lsp::Error>>,
    child: tokio::process::Child,
    /// Guards against sending a second LSP `shutdown` request, which the
    /// spec forbids -- lets `Drop` always call `shutdown()` safely
    /// regardless of whether a caller already did.
    shut_down: bool,
}

/// The install command for everything this crate needs.
pub const INSTALL_HINT: &str = "rustup component add rust-analyzer rust-src";

/// The standard library's source, which rust-analyzer needs to index
/// anything: the `rust-src` component, under `rustc --print sysroot`. A
/// required dependency, checked up front. Without it rust-analyzer runs
/// `rustup component add rust-src` itself on every start, which took 23s
/// in CI (gotcha 465018) and left requests timing out with empty results.
pub fn rust_src_path() -> Result<std::path::PathBuf> {
    let out = std::process::Command::new("rustc").args(["--print", "sysroot"]).output().context("running `rustc --print sysroot`")?;
    anyhow::ensure!(out.status.success(), "`rustc --print sysroot` failed: {}", String::from_utf8_lossy(&out.stderr).trim());
    let src = std::path::PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()).join("lib/rustlib/src/rust/library");
    anyhow::ensure!(src.is_dir(), "the rust-src component is missing (no {}); install it: `{INSTALL_HINT}`", src.display());
    Ok(src)
}

impl LspClient {
    /// Spawns `rust-analyzer` (must already be on `PATH`, with the
    /// `rust-src` component installed -- see `INSTALL_HINT`) rooted at
    /// `workspace_root`, and completes the `initialize`/`initialized`
    /// handshake, bounded by `handshake_timeout`. Refused up front when
    /// `rust-src` is missing.
    pub fn spawn(workspace_root: &Path, handshake_timeout: Duration) -> Result<Self> {
        rust_src_path()?;
        Self::spawn_with_binary(workspace_root, DEFAULT_RUST_ANALYZER_BIN, handshake_timeout)
    }

    /// Test seam for `spawn` -- lets a test point at a binary name that
    /// doesn't exist to exercise the "not installed" failure path without
    /// needing to actually uninstall the real one.
    pub fn spawn_with_binary(workspace_root: &Path, binary: &str, handshake_timeout: Duration) -> Result<Self> {
        let workspace_root = workspace_root.canonicalize().with_context(|| format!("resolving workspace root {}", workspace_root.display()))?;
        let rt = tokio::runtime::Runtime::new().context("starting a Tokio runtime for the LSP client")?;

        let (server, mainloop_task, child) = rt.block_on(spawn_and_handshake(workspace_root.clone(), binary.to_string(), handshake_timeout))?;

        Ok(Self { rt: RuntimeGuard(Some(rt)), server, mainloop_task, child, shut_down: false })
    }

    /// Resolves every symbol in `file` (must be inside this client's
    /// workspace root) via a real `textDocument/documentSymbol` request.
    /// `file`'s content is read fresh from disk and sent as the `didOpen`
    /// body -- no editor-style incremental sync, since this is a one-shot
    /// enrichment pass, not a live editing session.
    pub fn document_symbols(&mut self, file: &Path, request_timeout: Duration) -> Result<Vec<LspSymbol>> {
        let file = file.canonicalize().with_context(|| format!("resolving {}", file.display()))?;
        let uri = Url::from_file_path(&file).map_err(|_| anyhow::anyhow!("not a valid file:// URI: {}", file.display()))?;
        let text = std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
        let server = &mut self.server;

        self.rt.block_on(async move {
            server
                .did_open(DidOpenTextDocumentParams { text_document: TextDocumentItem { uri: uri.clone(), language_id: "rust".into(), version: 0, text } })
                .context("sending didOpen")?;

            let deadline = tokio::time::Instant::now() + request_timeout;
            let response = loop {
                let params = DocumentSymbolParams {
                    text_document: TextDocumentIdentifier { uri: uri.clone() },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                };
                match tokio::time::timeout_at(deadline, server.document_symbol(params)).await.context("rust-analyzer did not respond to documentSymbol within the timeout")? {
                    Err(e) if is_content_modified(&e) && tokio::time::Instant::now() + CONTENT_MODIFIED_RETRY_DELAY < deadline => tokio::time::sleep(CONTENT_MODIFIED_RETRY_DELAY).await,
                    other => break other?,
                }
            };

            Ok(flatten_document_symbol_response(response))
        })
    }

    /// Resolves every reference to the symbol at `line`/`character`
    /// (0-indexed, raw LSP convention) in `file` via a real
    /// `textDocument/references` request. `file`'s content is read fresh
    /// from disk and sent as the `didOpen` body, same one-shot-enrichment
    /// shape as `document_symbols`. `include_declaration: true` -- matches
    /// Serena's own `find_referencing_symbols` default (the declaration
    /// site itself is a legitimate "reference" for graph-edge purposes;
    /// callers who need call-sites only can filter it out themselves by
    /// comparing against the position they queried).
    pub fn references(&mut self, file: &Path, line: u32, character: u32, request_timeout: Duration) -> Result<Vec<LspLocation>> {
        let file = file.canonicalize().with_context(|| format!("resolving {}", file.display()))?;
        let uri = Url::from_file_path(&file).map_err(|_| anyhow::anyhow!("not a valid file:// URI: {}", file.display()))?;
        let text = std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
        let server = &mut self.server;

        self.rt.block_on(async move {
            server
                .did_open(DidOpenTextDocumentParams { text_document: TextDocumentItem { uri: uri.clone(), language_id: "rust".into(), version: 0, text } })
                .context("sending didOpen")?;

            let deadline = tokio::time::Instant::now() + request_timeout;
            let response = loop {
                let params = ReferenceParams {
                    text_document_position: TextDocumentPositionParams { text_document: TextDocumentIdentifier { uri: uri.clone() }, position: Position { line, character } },
                    work_done_progress_params: Default::default(),
                    partial_result_params: Default::default(),
                    context: ReferenceContext { include_declaration: true },
                };
                match tokio::time::timeout_at(deadline, server.references(params)).await.context("rust-analyzer did not respond to references within the timeout")? {
                    Err(e) if is_content_modified(&e) && tokio::time::Instant::now() + CONTENT_MODIFIED_RETRY_DELAY < deadline => tokio::time::sleep(CONTENT_MODIFIED_RETRY_DELAY).await,
                    other => break other?,
                }
            };

            Ok(response
                .unwrap_or_default()
                .into_iter()
                .filter_map(|loc| {
                    // Best-effort per this crate's documented contract: a
                    // location whose URI can't resolve to a real local path
                    // (e.g. a `jdt://`-style virtual document some servers
                    // emit for library sources, not something rust-analyzer
                    // itself is known to produce today) is dropped rather
                    // than failing the whole call -- no evidence this
                    // actually happens live for rust-analyzer, but the
                    // fallible `to_file_path` conversion exists regardless
                    // and must be handled one way or another.
                    loc.uri.to_file_path().ok().map(|path| LspLocation { path, line: loc.range.start.line, character: loc.range.start.character })
                })
                .collect())
        })
    }

    /// Expands the macro invocation at `line`/`character` (0-indexed, per
    /// LSP convention -- unlike this crate's own `LspSymbol::start_line`,
    /// which is 1-indexed to match `agentops_scanner::Symbol`) in `file` via
    /// `rust-analyzer`'s custom `rust-analyzer/expandMacro` extension,
    /// returning the literal expanded Rust source text. `Err` for anything
    /// that isn't a `macro_rules!`-style invocation the server can expand
    /// (confirmed live: `#[derive(...)]` positions return a JSON `null`
    /// result here, not an error -- `RustAnalyzerError` maps that to `Err`
    /// too, so callers only ever see one outcome shape: expansion text, or
    /// a reason it's unavailable) -- callers must treat this as a normal,
    /// per-invocation outcome, never a reason to fail the whole scan.
    pub fn expand_macro(&mut self, file: &Path, line: u32, character: u32, request_timeout: Duration) -> Result<String> {
        let file = file.canonicalize().with_context(|| format!("resolving {}", file.display()))?;
        let uri = Url::from_file_path(&file).map_err(|_| anyhow::anyhow!("not a valid file:// URI: {}", file.display()))?;
        let text = std::fs::read_to_string(&file).with_context(|| format!("reading {}", file.display()))?;
        let server = &mut self.server;

        self.rt.block_on(async move {
            // Self-sufficient regardless of whether `document_symbols` was
            // already called for this file -- `didOpen` is required before
            // rust-analyzer will resolve a position-based request.
            server
                .did_open(DidOpenTextDocumentParams { text_document: TextDocumentItem { uri: uri.clone(), language_id: "rust".into(), version: 0, text } })
                .context("sending didOpen")?;

            let params = ExpandMacroParams { text_document: TextDocumentIdentifier { uri }, position: async_lsp::lsp_types::Position { line, character } };
            let expanded = tokio::time::timeout(request_timeout, server.request::<ExpandMacro>(params))
                .await
                .context("rust-analyzer did not respond to expandMacro within the timeout")?
                .context("no macro expansion available at this position (not a macro_rules!-style invocation, or expansion failed)")?;
            Ok(expanded.expansion)
        })
    }

    /// Proper LSP `shutdown` request + `exit` notification, per the LSP
    /// spec -- confirmed live during this crate's own spike: skipping this
    /// and just dropping the connection panics inside `async-lsp` itself
    /// (`"Sender is alive"`) and logs a `"client exited without proper
    /// shutdown sequence"` error on the server side. Idempotent -- a second
    /// call (or `Drop` calling it after an explicit call already did) is a
    /// no-op.
    pub fn shutdown(&mut self) {
        if self.shut_down {
            return;
        }
        self.shut_down = true;
        let server = &mut self.server;
        // Best-effort: by the time we're shutting down, a failure here just
        // means the child process gets killed a little less gracefully --
        // `kill_on_drop(true)` on the spawn already guarantees it doesn't
        // outlive this struct regardless.
        let _ = self.rt.block_on(async move {
            LanguageServer::shutdown(server, ()).await?;
            server.exit(())?;
            Ok::<_, async_lsp::Error>(())
        });
    }
}

impl Drop for LspClient {
    fn drop(&mut self) {
        self.shutdown();
        self.mainloop_task.abort();
        let child = &mut self.child;
        let _ = self.rt.block_on(async move { tokio::time::timeout(Duration::from_secs(2), child.wait()).await });
    }
}

async fn spawn_and_handshake(workspace_root: std::path::PathBuf, binary: String, handshake_timeout: Duration) -> Result<(async_lsp::ServerSocket, tokio::task::JoinHandle<Result<(), async_lsp::Error>>, tokio::process::Child)> {
    let mut child = tokio::process::Command::new(&binary)
        .current_dir(&workspace_root)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .with_context(|| format!("spawning `{binary}` -- is it installed? (`{INSTALL_HINT}`)"))?;
    let stdout = child.stdout.take().context("rust-analyzer child had no stdout pipe")?.compat();
    let stdin = child.stdin.take().context("rust-analyzer child had no stdin pipe")?.compat_write();

    let progress = std::sync::Arc::new(std::sync::Mutex::new(ProgressState::default()));
    let progress_for_router = progress.clone();
    let (mainloop, mut server) = async_lsp::MainLoop::new_client(move |_server| {
        let mut router = Router::new(());
        // Registering these is not optional: an empty router breaks the
        // connection the moment rust-analyzer emits its first progress/
        // diagnostic notification during indexing -- confirmed live during
        // this crate's own spike. With `window.workDoneProgress` advertised,
        // rust-analyzer also asks the client to create each progress token
        // first and waits for the answer.
        router
            .request::<WorkDoneProgressCreate, _>(|_, _| async { Ok(()) })
            .notification::<Progress>(move |_, params| {
                let ProgressParamsValue::WorkDone(work) = params.value;
                let token = format!("{:?}", params.token);
                let mut state = progress_for_router.lock().unwrap();
                match work {
                    WorkDoneProgress::Begin(_) => {
                        state.begun = true;
                        state.open.insert(token);
                    }
                    WorkDoneProgress::End(_) => {
                        state.open.remove(&token);
                    }
                    WorkDoneProgress::Report(_) => {}
                }
                ControlFlow::Continue(())
            })
            .notification::<PublishDiagnostics>(|_, _| ControlFlow::Continue(()))
            .notification::<ShowMessage>(|_, _| ControlFlow::Continue(()))
            .notification::<LogMessage>(|_, _| ControlFlow::Continue(()));
        ServiceBuilder::new().layer(CatchUnwindLayer::default()).layer(ConcurrencyLayer::default()).service(router)
    });
    let mainloop_task = tokio::spawn(async move { mainloop.run_buffered(stdout, stdin).await });

    let root_uri = Url::from_directory_path(&workspace_root).map_err(|_| anyhow::anyhow!("workspace root is not a valid file:// URI: {}", workspace_root.display()))?;
    let capabilities = ClientCapabilities { window: Some(WindowClientCapabilities { work_done_progress: Some(true), ..Default::default() }), ..Default::default() };
    #[allow(deprecated)]
    let init_params = InitializeParams { root_uri: Some(root_uri), capabilities, ..Default::default() };
    tokio::time::timeout(handshake_timeout, server.initialize(init_params)).await.context("rust-analyzer did not respond to `initialize` within the timeout")??;
    server.initialized(InitializedParams {}).context("sending `initialized`")?;

    // `initialize` itself responds long before rust-analyzer finishes
    // loading the crate graph / macro-resolution database in the
    // background -- confirmed live this session: `expand_macro` called
    // immediately after the handshake unreliably returns a JSON `null`
    // (indistinguishable from the genuine "not expandable" case) rather
    // than the real expansion, and `textDocument/references` returns an
    // empty list (the flaky cross-file test, finding F47). So wait for
    // rust-analyzer's own `$/progress` work (roots scanned, indexing, ...)
    // to finish instead of a fixed delay.
    wait_for_indexing(&progress, handshake_timeout).await;

    Ok((server, mainloop_task, child))
}

/// Waits until rust-analyzer has begun some `$/progress` work and then has
/// none open for `PROGRESS_QUIET`, bounded by `timeout`. Falls back (with a
/// warning) when no progress begins within `FIRST_PROGRESS_WAIT` or the
/// timeout hits, so a server that reports no progress still proceeds.
async fn wait_for_indexing(progress: &std::sync::Mutex<ProgressState>, timeout: Duration) {
    let start = tokio::time::Instant::now();
    let mut quiet_since: Option<tokio::time::Instant> = None;
    loop {
        let (begun, open) = {
            let state = progress.lock().unwrap();
            (state.begun, state.open.len())
        };
        let now = tokio::time::Instant::now();
        if begun && open == 0 {
            if now.duration_since(*quiet_since.get_or_insert(now)) >= PROGRESS_QUIET {
                return;
            }
        } else {
            quiet_since = None;
        }
        if !begun && now.duration_since(start) >= FIRST_PROGRESS_WAIT {
            eprintln!("agentops-lsp-client: rust-analyzer reported no progress within {FIRST_PROGRESS_WAIT:?}; continuing without waiting for indexing");
            return;
        }
        if now.duration_since(start) >= timeout {
            eprintln!("agentops-lsp-client: rust-analyzer still had {open} progress item(s) open after {timeout:?}; continuing anyway");
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

/// Flattens `lsp_types`'s two possible `documentSymbol` response shapes
/// (nested `DocumentSymbol` tree, or flat `SymbolInformation` list) into one
/// plain `Vec<LspSymbol>` -- verified live that rust-analyzer returns the
/// flat shape by default (no hierarchical-symbol capability advertised),
/// but this handles both rather than assuming a future version won't
/// change that default.
fn flatten_document_symbol_response(response: Option<DocumentSymbolResponse>) -> Vec<LspSymbol> {
    match response {
        None => Vec::new(),
        Some(DocumentSymbolResponse::Flat(infos)) => infos
            .into_iter()
            .map(|info| LspSymbol { name: info.name, container_name: info.container_name, start_line: info.location.range.start.line + 1, end_line: info.location.range.end.line + 1 })
            .collect(),
        Some(DocumentSymbolResponse::Nested(symbols)) => {
            let mut out = Vec::new();
            flatten_nested(&symbols, None, &mut out);
            out
        }
    }
}

fn flatten_nested(symbols: &[async_lsp::lsp_types::DocumentSymbol], parent_name: Option<&str>, out: &mut Vec<LspSymbol>) {
    for symbol in symbols {
        out.push(LspSymbol { name: symbol.name.clone(), container_name: parent_name.map(str::to_string), start_line: symbol.range.start.line + 1, end_line: symbol.range.end.line + 1 });
        if let Some(children) = &symbol.children {
            flatten_nested(children, Some(&symbol.name), out);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture_root() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/impl_trait")
    }

    fn macro_fixture_root() -> std::path::PathBuf {
        std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/macro_impl")
    }

    #[test]
    fn spawn_fails_gracefully_when_rust_analyzer_binary_is_missing() {
        let result = LspClient::spawn_with_binary(&fixture_root(), "definitely-not-a-real-binary-xyz123", Duration::from_secs(5));
        assert!(result.is_err(), "a missing binary must return Err, never panic");
    }

    /// The LSP tests skip where rust-analyzer can't start, so a missing
    /// `rust-src` would otherwise turn them into silent skips. Wherever
    /// rust-analyzer is installed, `rust-src` must be too.
    #[test]
    fn rust_src_is_installed_wherever_rust_analyzer_is() {
        let installed = std::process::Command::new(DEFAULT_RUST_ANALYZER_BIN).arg("--version").output().is_ok_and(|o| o.status.success());
        if installed {
            rust_src_path().expect("rust-analyzer is installed but rust-src isn't");
        }
    }

    #[test]
    fn spawn_fails_gracefully_for_a_nonexistent_workspace_root() {
        let result = LspClient::spawn(std::path::Path::new("/definitely/does/not/exist/xyz123"), Duration::from_secs(5));
        assert!(result.is_err(), "a nonexistent workspace root must return Err, never panic");
    }

    // Requires a real `rust-analyzer` on PATH -- skipped (not `#[ignore]`d
    // outright, but tolerant of a missing binary) so this test suite still
    // passes in environments where `rustup component add rust-analyzer rust-src`
    // hasn't been run, consistent with this crate's own "best-effort, never
    // fatal" contract for the feature it backs.
    #[test]
    fn document_symbols_disambiguates_inherent_vs_trait_impl_on_the_same_type() {
        let mut client = match LspClient::spawn(&fixture_root(), Duration::from_secs(30)) {
            Ok(client) => client,
            Err(e) => {
                eprintln!("skipping: could not spawn a real rust-analyzer ({e:#}) -- install via `{INSTALL_HINT}` to run this test");
                return;
            }
        };

        let symbols = client.document_symbols(&fixture_root().join("src/lib.rs"), Duration::from_secs(30)).expect("documentSymbol request");

        // Three `forward` entries total: the trait's own abstract method
        // declaration (container "SomeTrait") plus one per impl block --
        // only the latter two are what this crate actually needs to
        // disambiguate.
        let impl_forwards: Vec<&LspSymbol> = symbols.iter().filter(|s| s.name == "forward" && s.container_name.as_deref().is_some_and(|c| c.starts_with("impl "))).collect();
        assert_eq!(impl_forwards.len(), 2, "both impl blocks' `forward` methods must be reported: {symbols:?}");
        let containers: std::collections::HashSet<_> = impl_forwards.iter().map(|s| s.container_name.as_deref()).collect();
        assert_eq!(containers, std::collections::HashSet::from([Some("impl Foo"), Some("impl SomeTrait for Foo")]), "the inherent and trait impls must be independently named: {symbols:?}");

        client.shutdown();
    }

    #[test]
    fn references_finds_the_call_site_for_an_inherent_method() {
        let mut client = match LspClient::spawn(&fixture_root(), Duration::from_secs(30)) {
            Ok(client) => client,
            Err(e) => {
                eprintln!("skipping: could not spawn a real rust-analyzer ({e:#}) -- install via `{INSTALL_HINT}` to run this test");
                return;
            }
        };

        // Line 7 (0-indexed): `    pub fn forward(&self) -> i32 {` -- the
        // inherent impl's own declaration. Character 15 lands on "forward".
        let locations = client.references(&fixture_root().join("src/lib.rs"), 7, 15, Duration::from_secs(30)).expect("references request");

        // `include_declaration: true`, so the declaration itself must be
        // among the hits, plus the real call-site this fixture provides
        // (`call_inherent_forward`'s `f.forward()`).
        assert!(locations.iter().any(|l| l.line == 7), "the declaration itself must be included: {locations:?}");
        assert!(locations.iter().any(|l| l.line > 17), "the call-site in call_inherent_forward must be found: {locations:?}");

        client.shutdown();
    }

    // Same "tolerant of a missing rust-analyzer" shape as the test above --
    // these exercise a genuinely different LSP request, not documentSymbol,
    // so they don't reuse that test's client.

    #[test]
    fn expand_macro_returns_the_literal_expansion_for_a_macro_rules_invocation() {
        let mut client = match LspClient::spawn(&macro_fixture_root(), Duration::from_secs(30)) {
            Ok(client) => client,
            Err(e) => {
                eprintln!("skipping: could not spawn a real rust-analyzer ({e:#}) -- install via `{INSTALL_HINT}` to run this test");
                return;
            }
        };

        // Line 12 (0-indexed): `impl_forward!(Foo);` -- character 2 lands on "impl_forward".
        let expansion = client.expand_macro(&macro_fixture_root().join("src/lib.rs"), 12, 2, Duration::from_secs(30)).expect("expandMacro request");
        assert!(expansion.contains("impl Foo"), "expansion must contain the generated impl block: {expansion:?}");
        assert!(expansion.contains("generated_forward"), "expansion must contain the generated method: {expansion:?}");

        client.shutdown();
    }

    #[test]
    fn expand_macro_returns_err_for_a_derive_macro_position_not_a_panic() {
        let mut client = match LspClient::spawn(&macro_fixture_root(), Duration::from_secs(30)) {
            Ok(client) => client,
            Err(e) => {
                eprintln!("skipping: could not spawn a real rust-analyzer ({e:#}) -- install via `{INSTALL_HINT}` to run this test");
                return;
            }
        };

        // Line 14 (0-indexed): `#[derive(Debug)]` -- confirmed live (this
        // session's spike) that rust-analyzer returns a JSON `null` result
        // for a derive-macro position, not an expansion. Tried at multiple
        // character offsets during the spike; character 4 (on "derive"
        // itself) is representative.
        let result = client.expand_macro(&macro_fixture_root().join("src/lib.rs"), 14, 4, Duration::from_secs(30));
        assert!(result.is_err(), "a derive-macro position must return Err, never panic or a spurious expansion: {result:?}");

        client.shutdown();
    }
}
