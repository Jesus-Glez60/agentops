//! Driving (inbound) adapter: MCP tool handlers, plus the use-case
//! functions they call. Handlers stay thin — see `scan.rs`'s
//! `scan_and_persist` for the actual scan-persistence use case, shared
//! identically by the CLI and the MCP `scan_repo` tool.

pub mod budget;
pub mod gate;
pub mod handoff;
pub mod hooks;
pub mod lifecycle;

/// The contract between `agentops hook-capture` (the laptop CLI) and the
/// server. Bump it whenever the CLI must change for a server feature to
/// work: a new hook relevance rule, a new payload field the server reads,
/// a command the server's features depend on. A CLI sends it with every
/// remote hook; at session start the server warns a CLI that is behind
/// (`hooks::with_protocol_warning`), since a stale CLI otherwise filters
/// new cues out before the server sees them (gotchas 235644, 331536).
pub const CLI_PROTOCOL: u32 = 9; // 2: Bash PreToolUse forwards command cues; 3: the `agent` field (H3); 4: session start presents a handoff receipt (H4); 5: an MCP self-handoff leaves its receipt, and cancel reads the state reply (H4 round 2); 6: `snippet install` records the install (H8e); 7: Bash checks pass the hook filter, and a stop carries the repo root for the verify gate (H8c); 8: the approval gate enforces in hook-capture, and ExitPlanMode carries gate_enabled (ADR 0059); 9: accepting a rendered plan sends its text to /plans/{id}/approve, which requires it (ADR 0060)
pub mod plans;
pub mod proposals;
pub mod provenance;
pub mod recall_stats;
pub mod review;
mod consolidate;
mod docgen;
mod init;
mod notes;
mod protocol;
pub mod scan;
mod server;
pub mod session_guide;
pub mod snippet;
mod store;
mod sync_docs;
mod tools;
mod watch;
pub mod work_recall;

pub use docgen::generate_docs;
pub use init::{ensure_gitignore_entries, init_agents_md, InitResult};
pub use notes::{add_note, add_note_with, apply_memory_class, origin_from_tags, record_provenance, IMPORTED_TAG, embed_and_link_new, embed_missing_memories, ingest_notes_dir, link_similar_backfill, retitle_note, slug, AddMode, AddNoteResult};
pub use protocol::{CallToolResult, ContentBlock, ToolAnnotations, ToolDefinition};
pub use scan::{enrich_with_macro_expansions, graph_db_path, persist, persist_with_lsp, repo_name, scan_and_persist, scan_and_persist_with_lsp, ScanPersistSummary};
pub use agentops_graph_pg::PostgresGraphStore;
pub use store::{describe_backend, open_shared_postgres_store, open_store, resolve_store, with_shared_postgres_store};
pub use sync_docs::{sync_docs, SyncDocsSummary};
pub use tools::{call_tool, list_tools, AccessMode};
pub use watch::watch_and_rescan;

use std::io::{BufRead, Write};

/// Runs the stdio MCP server until stdin closes. `mode` is fixed for the
/// whole process — set once at startup (a CLI flag), not negotiated
/// per-request.
pub fn run_stdio(mode: AccessMode) -> anyhow::Result<()> {
    let stdin = std::io::stdin();
    let mut stdout = std::io::stdout();

    for line in stdin.lock().lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Some(response) = server::handle_message(mode, &line) {
            writeln!(stdout, "{response}")?;
            stdout.flush()?;
        }
    }

    Ok(())
}
