//! `agentops` — single entry-point CLI for the vnext codebrain/docbrain
//! foundation. Every subcommand is a thin wrapper: parse args, call an
//! already-built library function, print the result — no business logic
//! lives here (see `agentops-mcp::{scan, notes, init}` for the shared
//! use cases this and the MCP tool table both call identically).
//!
//! Ruler/prompt-pack distribution and `sync-docs` are not here yet —
//! `agentops-ruler-bridge` is still a stub, and `sync-docs` is a separate
//! follow-up (see the plan).

mod guest_connect;
mod hook_capture;
mod classify_memories;
mod classify_scope;
mod compress_output;
mod consolidate_cmd;
mod doctor_cmd;
mod gate_cmd;
mod handoff_cmd;
mod librarian;
mod import_memory;
mod mcp_client;
mod recall_eval;
mod remote_marker;
mod review_cmd;
mod router;
mod snippet_cmd;
mod statusline;
mod usage;
mod usage_report;
mod work_recall_eval;

use std::path::{Path, PathBuf};

use agentops_graph::{GraphStore, NodeKind};
use agentops_repo_access::normalize_repo_path;
use anyhow::{Context, Result};
use clap::{Parser, Subcommand, ValueEnum};
use remote_marker::{read_remote_marker, remote_marker_path, write_remote_marker_file, RemoteMcpMarker};

#[derive(Parser)]
#[command(name = "agentops", version, about = "AgentOps codebrain/docbrain CLI")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Scan a repo into the graph and generate AGENTS.md.
    Install {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Persist an external notes location (e.g. a personal vault) into
        /// .agentops/config.json instead of the in-repo default.
        #[arg(long)]
        notes_path: Option<PathBuf>,
        /// Preview what would happen without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Embed each new/changed symbol so it's findable via `search`.
        /// Local, no API cost, but real CPU latency per symbol — off by
        /// default.
        #[arg(long)]
        with_embeddings: bool,
        /// Also runs an opt-in rust-analyzer pass: macro expansion, adding
        /// symbols for item-level macro invocations (`foo!(...);`)
        /// Tree-sitter itself can never see through, and cross-file
        /// `References` edges from `textDocument/references`. Best-effort: degrades
        /// silently to nothing if `rust-analyzer` isn't installed (`rustup
        /// component add rust-analyzer`) or a given invocation doesn't
        /// expand (e.g. a `#[derive(...)]`, confirmed not supported by this
        /// mechanism). Real per-scan latency cost (spawns a whole
        /// rust-analyzer process) — off by default.
        #[arg(long)]
        with_lsp: bool,
        /// Skip prompt-pack distribution via Ruler entirely.
        #[arg(long)]
        no_ruler: bool,
        /// Comma-separated agent ids to distribute the prompt pack to (e.g.
        /// claude,cursor). Passed straight through to `ruler apply --agents`.
        #[arg(long, value_delimiter = ',', default_value = "claude")]
        agents: Vec<String>,
    },
    /// Show what's currently scanned for a repo.
    Status {
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// One segment for Claude Code's status line: reads its JSON on stdin
    /// and prints this checkout's handoff, remote and graph state. Local
    /// files only -- never creates, migrates or connects to a graph.
    Statusline,
    /// List every repo `agentops install` has ever run against on this
    /// machine (from ~/.agentops/manifest.json).
    Repos,
    /// Remove a repo from ~/.agentops/manifest.json. Only touches the
    /// manifest — the repo's own .context/graph.db is untouched.
    Forget {
        #[arg(long)]
        path: PathBuf,
        /// Remove every *other* recorded repo instead, keeping only --path.
        #[arg(long)]
        all_except: bool,
    },
    /// Generate an onboarding/engineering doc (repo-map.md) from an
    /// already-scanned repo's graph.
    Docgen {
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// What changed in this repo's code/notes across scans. With no other
    /// flags, shows the most recent scan's full added/changed/removed diff.
    Changelog {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Show this specific scan's diff instead of the most recent one.
        #[arg(long)]
        since: Option<i64>,
        /// List this many recent scan summaries instead of one scan's full diff.
        #[arg(long)]
        limit: Option<usize>,
    },
    /// Add a gotcha/decision/knowledge note, symbol-matched into the graph.
    /// Omit --kind to classify the text automatically (same heuristic the
    /// add_note MCP tool uses when its note_type argument is omitted).
    Note {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long, value_enum)]
        kind: Option<NoteKindArg>,
        #[arg(long, value_delimiter = ',')]
        tags: Vec<String>,
        /// Embed the note so it's findable via `search`.
        #[arg(long)]
        with_embeddings: bool,
        title: String,
        text: String,
    },
    /// Recursively ingest a notes folder (a real vault or an unorganized
    /// one) into a repo's graph.
    IngestNotes {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        notes: Option<PathBuf>,
        /// Print the note -> symbol match table without writing anything.
        #[arg(long)]
        dry_run: bool,
        /// Classify freeform notes via the Anthropic API instead of the
        /// no-network heuristic (requires AGENTOPS_ANTHROPIC_API_KEY).
        #[arg(long)]
        llm_classify: bool,
        /// Re-rank each note's cheap-matched candidates with one Anthropic
        /// API call per note (requires AGENTOPS_ANTHROPIC_API_KEY).
        #[arg(long)]
        llm_match: bool,
        #[arg(long, default_value_t = 4)]
        min_name_len: usize,
        /// Embed every ingested note so it's findable via `search`.
        #[arg(long)]
        with_embeddings: bool,
    },
    /// Consolidation proposals (milestone 4): an LLM proposes merges of
    /// near-duplicate memories and durable lessons from progress ones, as
    /// needs-review memories that only a person accepts. `--session` is
    /// what the SessionEnd hook runs; `--all --dry-run` lists merge
    /// candidates; `--generate` proposes the picked ones.
    Consolidate {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        session: Option<String>,
        #[arg(long)]
        all: bool,
        #[arg(long)]
        dry_run: bool,
        /// Candidate ids from the dry run.
        #[arg(long, num_args = 1..)]
        generate: Vec<String>,
        /// Where the model call runs: `api` (the key; the server's, for a
        /// remote repo) or `agent` (one Claude Code or Codex turn on this
        /// machine, on whichever has quota). Else `consolidate_backend` in
        /// `.agentops/router.toml`, then `~/.config/agentops/router.toml`,
        /// else `api`.
        #[arg(long)]
        backend: Option<String>,
    },
    /// Hands this checkout's session to another agent (H4): freezes its
    /// guide under a receipt the first session of that agent started in
    /// this checkout picks up, and denies every tool call of the session
    /// from then on, in this checkout (only the Bash command `agentops
    /// handoff --cancel` runs). The deny needs the AgentOps server: on a
    /// network error, a timeout or an error reply, tool calls go through.
    /// The session defaults to the one the hooks last saw here.
    /// `--cancel` undoes a handoff the other agent hasn't picked up yet.
    Handoff {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// claude-code or codex.
        #[arg(long, required_unless_present = "cancel")]
        to: Option<String>,
        #[arg(long)]
        session: Option<String>,
        /// The outgoing session's agent, claude-code or codex. Needed with
        /// --session when that session isn't the last one recorded here.
        #[arg(long)]
        from: Option<String>,
        #[arg(long)]
        reason: Option<String>,
        /// With --session, cancels that session's handoff through the
        /// server when this checkout holds no receipt for it.
        #[arg(long, conflicts_with_all = ["to", "from", "reason"])]
        cancel: bool,
    },
    /// Runs a task headless on Claude Code or Codex, one turn per process,
    /// and hands it to the other agent when one hits its usage limit.
    /// Exits 0 when the agent replies DONE, 2 at --max-turns, 3 when a
    /// failure stops it, 4 when every agent is spent with no reset time, 5
    /// when the next reset is past --max-wait. With --plan it runs one
    /// phase of a stored plan instead, or merges one (--merge).
    Route {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long, required_unless_present = "plan")]
        task: Option<String>,
        /// Run the next startable phase of this stored plan (SPM2 2.3): on
        /// `plan/<plan>/p<phase>`, cut from --base, to in_review (exit 0) or
        /// failed (exit 3). Refused (exit 1) on a dirty tree or a HEAD off
        /// the base; a refusal changes nothing, except that a phase this
        /// checkout's dead run left running may be failed first.
        /// Not with --task (checked when it runs: a clap conflict would let
        /// `requires = "plan"` pass whenever --task is given).
        #[arg(long)]
        plan: Option<i64>,
        /// The phase to run instead of the next startable one; an in-review
        /// phase is a send-back, continued on its branch.
        #[arg(long, requires = "plan", conflicts_with = "merge")]
        phase: Option<i64>,
        /// The base branch; else the repo's default branch.
        #[arg(long, requires = "plan")]
        base: Option<String>,
        /// Merge this in-review phase (`git merge --no-ff`) under its stored
        /// merge approval, and mark it done (exit 0). Exit 3: the merge
        /// landed but the done move failed; run --merge again to finish.
        /// Exit 1: refused, or the merge was undone; the base is unchanged.
        #[arg(long, requires = "plan")]
        merge: Option<i64>,
        /// The agent to start on: claude-code or codex.
        #[arg(long, default_value = "claude-code")]
        agent: String,
        #[arg(long, default_value_t = 20)]
        max_turns: u32,
        /// A reset this close is waited out instead of switching.
        #[arg(long, default_value = "15m")]
        switch_threshold: String,
        /// switch-back, ask or notify; else .agentops/router.toml, then
        /// ~/.config/agentops/router.toml, else notify.
        #[arg(long)]
        on_reset: Option<String>,
        #[arg(long, default_value = "acceptEdits")]
        permission_mode: String,
        #[arg(long, default_value = "workspace-write")]
        sandbox: String,
        /// Codex's model (`codex exec -m`); else its config's.
        #[arg(long)]
        codex_model: Option<String>,
        #[arg(long, default_value = "30m")]
        turn_timeout: String,
        /// The longest to wait for a limit to reset; past it, exit 5.
        #[arg(long, default_value = "12h")]
        max_wait: String,
        /// Rehearsal: hand off once usage reaches this fraction.
        #[arg(long, hide = true)]
        handoff_at: Option<f64>,
    },
    /// Per source and memory class: memories recall showed, how many the
    /// agent then looked up, and the rate (milestone 4). Leaves out
    /// `recall-eval-*` sessions.
    RecallStats {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Read the server this repo is connected to.
        #[arg(long)]
        remote: bool,
        /// Only count what was shown or followed on or after this date
        /// (YYYY-MM-DD).
        #[arg(long)]
        since: Option<String>,
        /// Also split shown and followed by who wrote each memory: agent,
        /// the model of the session it was written in, and origin (H1).
        #[arg(long)]
        by_writer: bool,
    },
    /// Gives every memory with no recorded origin one, from the evidence
    /// the store holds: the import and consolidation tags, else `legacy`
    /// (H1). A dry run unless `--apply`. Runs against this repo's store, or the shared Postgres
    /// when `AGENTOPS_DATABASE_URL` is set (pass `--repo` there).
    ClassifyOrigins {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// The repo name in the store; defaults to the one `path` maps to.
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        apply: bool,
    },
    /// Gives this repo's existing gotchas, decisions and notes a memory
    /// class (durable, progress, experimental, temporal; ADR 0054) on the
    /// server it's connected to. Dry run by default: saves the proposals to
    /// `.context/classify-memories.{json,md}`. `--apply` writes exactly the
    /// saved proposals.
    ClassifyMemories {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        apply: bool,
        /// Propose which memories are tied to one machine instead
        /// (milestone 4), from host names in their text: this hostname,
        /// ~/.ssh/config aliases and --host. Saves
        /// .context/classify-memories.scope.{json,md}; --apply sends them.
        #[arg(long)]
        scope: bool,
        /// With --scope: another host name to look for (repeatable).
        #[arg(long = "host")]
        hosts: Vec<String>,
        /// Judge at most N memories a minute, for a free-tier provider's
        /// rate limit (at most 8 for Groq's free tier: 8,000 tokens a minute,
        /// about 650-900 per judgment).
        #[arg(long)]
        per_minute: Option<usize>,
        /// Re-judge only the saved proposals whose judge call failed.
        #[arg(long)]
        retry_failed: bool,
        /// Also ask the tenant's LLM (Anthropic, else Groq). Proposals
        /// only: on the labelled memories it hid useful ones the title
        /// words kept, so review before --apply.
        #[arg(long)]
        llm: bool,
    },
    /// Imports a Claude Code auto-memory directory (MEMORY.md and one file
    /// per entry) into AgentOps: into this repo's server connection when it
    /// has a remote marker, else its local graph. Dry run by default: writes
    /// only the report under `.context/memory-import/<date>/`. `--apply`
    /// first backs the directory up to `.context/memory-backup/<date>/`;
    /// the memory files themselves are never changed.
    ImportMemory {
        /// The repo whose memories these are (and whose connection they go to).
        #[arg(long, default_value = ".")]
        project: PathBuf,
        /// The memory directory; defaults to Claude Code's for `--project`.
        #[arg(long)]
        memory_dir: Option<PathBuf>,
        /// Write the notes. Without it, nothing changes.
        #[arg(long)]
        apply: bool,
        /// Where to write the JSON report (summary.md goes beside it).
        #[arg(long)]
        report: Option<PathBuf>,
        /// Classify entries with no type or prefix via the Anthropic API
        /// (requires AGENTOPS_ANTHROPIC_API_KEY).
        #[arg(long)]
        llm_classify: bool,
        /// Rename memories imported earlier under their file-slug title to
        /// their description (kept id, edges and tags). With `--apply`.
        #[arg(long)]
        retitle: bool,
        /// With --apply, back up the memory directory here instead of the
        /// project's `.context/memory-backup/<date>/` (milestone 5: backups
        /// of another repo's memories live outside every repo).
        #[arg(long)]
        backup_dir: Option<PathBuf>,
        /// Import into your personal memories (about you, recalled in every
        /// repo) on the server --project is connected to, instead of into
        /// --project. For the user-level memory directory; pass --memory-dir.
        #[arg(long, requires = "memory_dir")]
        personal: bool,
    },
    /// Links every gotcha, decision and note to the memories it reads most
    /// like (`SimilarTo` edges, ADR 0051), embedding any that has no vector
    /// yet. Only creates missing edges. Against the configured store, so
    /// on the server it backfills the hosted graph. Prints the candidate
    /// score distribution and how many memories still have no edges.
    LinkSimilar {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// First prune edges below the link threshold (keeping each
        /// memory's floor), reporting the unlinked share before and after.
        #[arg(long)]
        prune: bool,
    },
    /// Scores the prompt-time recall seed against fixed cases: each case
    /// goes through the same `UserPromptSubmit` hook path a real prompt
    /// takes (this repo's graph, or its server with `--remote`). Prints hit
    /// rate, MRR and latency; writes per-case JSON under
    /// `.context/recall-eval/`. Records its runs as `recall-eval-*` sessions.
    RecallEval {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Run against the server this repo is connected to.
        #[arg(long)]
        remote: bool,
        /// Locally, recall by meaning too, loading the embedding model as
        /// the server does (local hooks never do). For evaluating a
        /// restored database through AGENTOPS_DATABASE_URL.
        #[arg(long)]
        embed: bool,
        /// JSONL cases `{id, prompt, mode, targets}`; defaults to
        /// `.context/recall-eval.jsonl`.
        #[arg(long)]
        cases: Option<PathBuf>,
        /// Run every case in this mode instead of its own.
        #[arg(long, value_enum)]
        mode: Option<recall_eval::Mode>,
        /// Runs per case (latency percentiles come from all of them).
        #[arg(long, default_value_t = 5)]
        repeat: usize,
    },
    /// Measures recall during work (milestone 3b): `--sizing` counts the
    /// tool calls a work-time hook would see in this repo's transcripts;
    /// the default scores `.context/work-recall-eval.jsonl`'s file and
    /// error cues; `--replay` walks past sessions' tool calls in order.
    /// Records nothing in the graph.
    WorkRecallEval {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Run against the server this repo is connected to.
        #[arg(long)]
        remote: bool,
        /// Locally, resolve cues with the embedding model, as the server
        /// does (local hooks never do).
        #[arg(long)]
        embed: bool,
        /// JSONL cases `{id, cue: {kind, path?, text?}, targets}`; defaults
        /// to `.context/work-recall-eval.jsonl`.
        #[arg(long)]
        cases: Option<PathBuf>,
        /// Score a baseline instead of work-time recall.
        #[arg(long, value_enum)]
        baseline: Option<work_recall_eval::Baseline>,
        /// Runs per case (latency percentiles come from all of them).
        #[arg(long, default_value_t = 3)]
        repeat: usize,
        /// Count tool calls per session in the last 30 days of transcripts.
        #[arg(long)]
        sizing: bool,
        /// Session ids (or prefixes) to replay, in order.
        #[arg(long, num_args = 1..)]
        replay: Vec<String>,
        /// Replay with this activation threshold instead of
        /// `INJECT_MIN_SCORE` (a low one gives more to label).
        #[arg(long)]
        min_score: Option<f64>,
        /// Run with one file-cue source off, for the ablation: all,
        /// no_affects or no_mentions (cases and replay).
        #[arg(long)]
        sources: Option<String>,
        /// With --replay: also write a stratified labelling sample of N pointers
        /// (.context/work-recall-eval/to-label.{jsonl,md}).
        #[arg(long)]
        sample: Option<usize>,
        /// With --replay: run as if the cues came from this host, so error
        /// cues skip memories scoped to other hosts (milestone 4).
        #[arg(long)]
        client_host: Option<String>,
        /// The personal repo (e.g. personal--u1) whose snippets the cases
        /// marked `personal` are scored on; local graph only.
        #[arg(long)]
        personal_repo: Option<String>,
    },
    /// Dense-vector search over embedded symbols/gotchas/decisions/notes —
    /// requires having scanned/added notes with --with-embeddings first.
    Search {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long, default_value_t = 10)]
        top_k: usize,
        #[arg(long, value_enum)]
        kind: Option<SearchKindArg>,
        /// Fuse in lexical (keyword/BM25) and exact-name-match signals —
        /// unlike plain dense search, finds a node even if it was never
        /// embedded (--with-embeddings left off).
        #[arg(long)]
        hybrid: bool,
        /// With --hybrid, also spread activation from the fused top hits
        /// across Affects/References edges (Personalized PageRank) so a
        /// graph-connected result can outrank a purely textual/semantic
        /// match. Ignored without --hybrid.
        #[arg(long)]
        graph_expand: bool,
        query: String,
    },
    /// Generate an LLM explanation of a symbol (requires
    /// AGENTOPS_ANTHROPIC_API_KEY) and record it as a Definition node.
    Explain {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        symbol: String,
        /// File path relative to the repo root, or a `Container::name`
        /// qualifier, to disambiguate `symbol` if it isn't unique.
        #[arg(long)]
        file: Option<PathBuf>,
    },
    /// Watches a repo and automatically re-scans it on file changes — the
    /// repo must have already been scanned once (`agentops install`
    /// first). Runs until interrupted (Ctrl+C).
    Watch {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        with_embeddings: bool,
    },
    /// Run the stdio MCP server.
    Serve {
        #[arg(long, value_enum, default_value_t = AccessModeArg::Advisor)]
        access_mode: AccessModeArg,
    },
    /// Run the merged REST API server — agentops-api, docbrain-api, and
    /// agentops-heavy-api's routes on one port (see the `agentops-server`
    /// crate). Replaces the former separate `serve-api`/`docbrain-serve-api`
    /// split now that there's one open-core, no price gate.
    ServeApi {
        #[arg(long, value_enum, default_value_t = AccessModeArg::Advisor)]
        access_mode: AccessModeArg,
        #[arg(long, default_value = "127.0.0.1:8420")]
        addr: String,
    },
    /// Run the docbrain stdio MCP server (library docs/changelogs).
    DocbrainServe {
        #[arg(long)]
        db: Option<PathBuf>,
    },
    /// Scan a repo's dependencies and auto-register any docbrain doesn't
    /// already know about (registry metadata, then GitHub search, then an
    /// interactive prompt).
    SyncDocs {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        db: Option<PathBuf>,
        /// Skip the interactive fallback prompt for unresolved dependencies.
        #[arg(long)]
        no_interactive: bool,
    },
    /// Generate a new API key for agentops-api/docbrain-api's optional
    /// auth. Prints the raw key once and its hash (what the server needs).
    ApiKey {
        #[command(subcommand)]
        action: ApiKeyAction,
    },
    /// Manage native tasks (Module 7's hybrid task manager) — see
    /// `sync-linear` for two-way Linear sync.
    Task {
        #[command(subcommand)]
        action: TaskAction,
    },
    /// Usage/knowledge-reuse tracking (Module 8, CodeBurn-inspired).
    Usage {
        #[command(subcommand)]
        action: UsageAction,
    },
    /// Evaluates whether a cheap model can reliably catalogue this repo's
    /// gotchas as portable vs project-specific. Local-only: reads from the
    /// remote server, never writes back to it.
    Librarian {
        #[command(subcommand)]
        action: LibrarianAction,
    },
    /// Lists the note-to-symbol links whose note doesn't name its symbol
    /// specifically (mostly left by the old word-only matcher, possibly some
    /// an older --llm-match ingest kept); --apply deletes them. Runs on the hosted server when this repo is connected to one.
    Relink {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Delete the listed links (review the dry run first).
        #[arg(long)]
        apply: bool,
    },
    /// Reviews this branch's changes against the repo's recorded decisions
    /// and gotchas: which ones govern the code you changed, with evidence.
    /// Runs on the hosted server when this repo is connected to one.
    Review {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// What to diff against; default origin/HEAD.
        #[arg(long)]
        base: Option<String>,
        #[arg(long)]
        json: bool,
        /// Replays the last N first-parent commits and writes timings and
        /// findings to .context/review-measure/ (the R1 measurement gate).
        #[arg(long, hide = true)]
        measure: Option<usize>,
        /// With --measure: use the local graph even when connected.
        #[arg(long, hide = true)]
        local: bool,
        /// With --measure: leave out memories whose creation time is unknown.
        #[arg(long, hide = true)]
        strict_dates: bool,
        /// Run by the pre-push hook: reads git's pushed refs on stdin and
        /// never fails the push.
        #[arg(long, hide = true)]
        hook: bool,
        #[command(subcommand)]
        action: Option<ReviewAction>,
    },
    /// Snippets (H7a): reusable code saved to your personal memories with
    /// the save_snippet tool, installed here as Claude Code skills.
    Snippet {
        #[command(subcommand)]
        action: SnippetAction,
    },
    /// The human approval gate (ADR 0059): while it's on, Claude Code
    /// sessions here change only what a plan the human accepted lists
    /// under `## Scope`.
    Gate {
        #[command(subcommand)]
        action: GateAction,
    },
    /// Checks this machine's setup for AgentOps (H8b). Changes nothing.
    Doctor {
        #[command(subcommand)]
        action: DoctorAction,
    },
    /// Interactive first-run setup wizard for a classic (non-Docker,
    /// non-PM2) terminal deployment — collects the same config a Docker
    /// `.env` or the PM2 `/setup` page would, writes `.env` to the current
    /// directory, and optionally starts the app. Infra config only: this
    /// never creates an account itself (see `BootstrapConfig`'s doc comment
    /// on why org/user setup stays a browser step through `/login`).
    Init {
        /// Skip all prompts and accept every default (generated master
        /// key, SQLite-only, default addr, `first-user-only` signup mode) —
        /// for scripted/CI use.
        #[arg(long)]
        yes: bool,
        /// Write `.env` here instead of the current directory.
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Connect a coding tool (Claude Code, Cursor, Codex CLI, Gemini CLI, or
    /// any other Ruler-supported agent) to this repo — registers agentops's
    /// MCP server and distributes AGENTS.md/skills, without a full re-scan.
    /// Re-runnable any time you want to add another tool.
    Connect {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Comma-separated agent ids (e.g. claude,cursor,codex,gemini-cli) —
        /// skips the interactive multi-select prompt.
        #[arg(short = 'a', long, value_delimiter = ',')]
        agents: Vec<String>,
        /// Install skills, subagents and the hook suite + register the MCP
        /// server globally (user-level: ~/.claude/skills/, ~/.claude/agents/,
        /// ~/.claude/settings.json) instead of into --path, so every repo
        /// gets them. The hooks do nothing in a folder that isn't connected
        /// (no remote marker, no local graph). No repo gets
        /// scanned or registered by this alone -- do that afterward,
        /// per-project, via register_repo/scan_repo (an agent can do this
        /// itself once skills/MCP are available everywhere). --path is
        /// ignored when this is set.
        #[arg(short = 'g', long)]
        global: bool,
        #[arg(long, value_enum, default_value_t = AccessModeArg::Advisor)]
        access_mode: AccessModeArg,
        /// Skip all prompts — requires --agents to be set (and --api-key,
        /// if --remote is also set).
        #[arg(long)]
        yes: bool,
        /// Point your coding tool at a server-hosted agentops instance
        /// instead of registering a local stdio MCP server — for team
        /// members connecting their own machine to a shared deployment
        /// (e.g. https://agentops.example.com). Omit this for a solo
        /// self-hosted setup where the CLI and server are the same
        /// machine — that keeps today's local/stdio behavior unchanged.
        /// If omitted and the command is interactive, you're asked which
        /// case this is before anything else happens.
        #[arg(long)]
        remote: Option<String>,
        /// Personal API key for --remote (generate one from Settings ->
        /// API Keys in the web app). Prompted for interactively if omitted.
        #[arg(long, conflicts_with = "device_login")]
        api_key: Option<String>,
        /// Skip the interactive "how do you want to authenticate" prompt
        /// and go straight to browser-based device-authorization login —
        /// for non-interactive contexts with no stdin at all (e.g.
        /// `curl | sh`, which `connect.sh` uses this for), where even
        /// showing a menu would hang forever. A human running this
        /// directly in a terminal doesn't need this flag; the interactive
        /// menu already offers the same browser-login option as its
        /// default choice.
        #[arg(long, conflicts_with = "api_key")]
        device_login: bool,
        /// Accepted for backward compatibility; hooks are installed by
        /// default now (see `--no-hooks`).
        #[arg(long, hide = true, conflicts_with = "no_hooks")]
        with_hooks: bool,
        /// Skip installing the Claude Code hook suite (see `hook-capture`).
        /// Hooks are on by default because recall, the session guide and the
        /// plan-mode flow all depend on them: subagents never see AGENTS.md,
        /// and plan mode never calls MCP tools on its own. Claude Code only;
        /// ignored for other --agents.
        #[arg(long)]
        no_hooks: bool,
        /// Also rewrite known-noisy Bash commands (test runners, `git diff`/
        /// `log`, `grep`/`rg`) via `PreToolUse`'s `updatedInput` so their
        /// output is compressed *before* it reaches context, instead of only
        /// being captured after the fact once it's already oversized. A
        /// separate opt-in from the default hook suite: every hook it
        /// installs only ever *observes* (captures, warns, redacts) — this
        /// one changes the literal command that executes, a materially
        /// bigger trust boundary, so it's never bundled into the default
        /// hook suite. Claude Code only; conflicts with --no-hooks.
        #[arg(long, conflicts_with = "no_hooks")]
        compress_commands: bool,
        /// Turn off recall during work (milestone 3b): file reads, edits
        /// and errors no longer inject memories, though reads are still
        /// recorded and prompt-time recall is untouched. Sets
        /// `AGENTOPS_WORK_RECALL=off` in the repo's Claude settings `env`
        /// (`.claude/settings.json`, or `settings.local.json` for a guest
        /// connect);
        /// connecting again without it turns work-time recall back on.
        /// Claude Code only.
        #[arg(long, conflicts_with = "no_hooks")]
        no_work_recall: bool,
        /// With --remote, connect this repo the full way even though it
        /// isn't AgentOps' own: hooks in the tracked `.claude/settings.json`,
        /// AGENTS.md written if missing, `.gitignore` edited, Ruler run.
        /// Without it, every other repo gets a guest connect that changes
        /// no tracked file (see `guest_connect`).
        #[arg(long)]
        full: bool,
        /// Also install the verify gate (H8c): a Stop hook that, when the
        /// turn edited files in this repo and no test or build ran after
        /// the last edit, sends the agent back once with the repo's check
        /// command. Off by default; connecting again without it removes it.
        #[arg(long, conflicts_with = "no_hooks")]
        verify_gate: bool,
        /// With --global: remove what `connect --global` installed (AgentOps's
        /// user-level skills, subagents and hooks; a replaced agent of your own
        /// is restored). The user-level MCP entry stays.
        #[arg(long, requires = "global")]
        uninstall: bool,
    },
    /// Turns Claude Code's own auto-memory (MEMORY.md) off for this repo,
    /// in its untracked `.claude/settings.local.json`, or with --user for
    /// every repo in `~/.claude/settings.json`. Run it after
    /// `import-memory --apply` has been checked.
    MemoryOff {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        user: bool,
    },
    /// Internal: invoked by a Claude Code hook (installed via
    /// `connect`), not meant to be run by hand. Reads the
    /// hook's JSON payload from stdin; --event selects which hook fired.
    #[command(hide = true)]
    HookCapture {
        #[arg(long, default_value = "posttooluse")]
        event: String,
        /// Only meaningful for `--event pretooluse` -- see `Connect`'s
        /// `--compress-commands` doc comment. Baked into the installed hook
        /// command line itself by `maybe_install_claude_hooks`, not read
        /// from any separate config, so a hook invocation is fully
        /// self-describing.
        #[arg(long)]
        compress: bool,
        /// The coding tool running the hook (H3): `claude-code` or `codex`.
        /// A note it creates is stamped with it; the server falls back to
        /// `claude-code` for any other value.
        #[arg(long, default_value = agentops_mcp::hooks::CLAUDE_CODE_AGENT)]
        agent: String,
    },
    /// Internal: reads a command's raw output from stdin, compresses it
    /// according to `--kind`, and writes the compressed result to stdout —
    /// invoked as one stage of a `PreToolUse`-rewritten command's pipeline
    /// (see `hook_capture::rewrite_command`), never run by hand.
    #[command(hide = true)]
    CompressOutput {
        #[arg(long, value_enum)]
        kind: compress_output::CompressKind,
    },
    /// Internal audit: where credential-shaped strings sit in files (or
    /// stdin), one `rule<TAB>path<TAB>line<TAB>count` per hit, by the same
    /// rules as the redaction gate. Never prints the text it matched.
    #[command(hide = true)]
    RedactionScan {
        /// Files to scan; stdin when none.
        paths: Vec<PathBuf>,
    },
    /// One-off: copy one repo's entire local SQLite graph store into a
    /// Postgres-backed `PostgresGraphStore` (e.g. a server-hosted
    /// deployment). Not part of normal operation — `AGENTOPS_DATABASE_URL`
    /// already selects Postgres for everyday use (see `agentops-mcp::store`);
    /// this exists only to move a repo's history across backends once.
    /// `node_versions` (bi-temporal symbol content history) is deliberately
    /// NOT migrated: `GraphStore::snapshot_node_version` always stamps
    /// `valid_from` as "now", so replaying old versions through it would
    /// fabricate false timestamps rather than preserve real ones — the
    /// current content already carries forward via each node's own `content`
    /// field, and version history resumes fresh from the target's next scan.
    MigrateGraph {
        /// Path to the source SQLite graph.db file.
        #[arg(long)]
        from: PathBuf,
        /// Destination Postgres connection string.
        #[arg(long)]
        to: String,
        /// Repo key to migrate (must match what's in the source store).
        #[arg(long)]
        repo: String,
        /// Delete this repo's existing data on the destination first,
        /// instead of erroring out or attempting to merge into it.
        #[arg(long)]
        wipe_target: bool,
    },
}

#[derive(Subcommand)]
enum TaskAction {
    /// Creates a native task owned by this repo's graph.
    Create {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        description: Option<String>,
        #[arg(long)]
        priority: Option<String>,
        #[arg(long)]
        assignee: Option<String>,
        /// Correlates future scan/note/explain calls sharing this id into
        /// this task's `activity` view.
        #[arg(long)]
        session_id: Option<String>,
        title: String,
    },
    /// Lists every task recorded for a repo.
    List {
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Moves a task to a new status.
    UpdateStatus {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        id: i64,
        #[arg(value_enum)]
        status: TaskStatusArg,
    },
    /// Shortcut for `update-status <id> done`.
    Close {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        id: i64,
    },
    /// The task's built-in final-audit view: every activity correlated
    /// under its session_id, oldest first.
    Activity {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        id: i64,
    },
    /// Generates technical/non-technical/client-friendly summaries of a
    /// task's recorded activity (requires AGENTOPS_ANTHROPIC_API_KEY).
    /// Posts the technical + non-technical summaries as Linear comments if
    /// the task is Linear-synced (requires AGENTOPS_LINEAR_API_KEY); prints
    /// all three either way — client-friendly has no auto-post destination
    /// yet.
    Summarize {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        id: i64,
    },
    /// Pulls issues from Linear into this repo's tasks (idempotent — safe
    /// to run repeatedly). Requires AGENTOPS_LINEAR_API_KEY. Poll-based:
    /// there's no webhook infrastructure to push updates automatically yet,
    /// so re-run this periodically to pick up changes made in Linear.
    SyncLinear {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long, default_value_t = 50)]
        limit: u32,
        /// After pulling, also push this task's current local status back
        /// to its Linear issue (errors if it isn't Linear-synced).
        #[arg(long)]
        push: Option<i64>,
        /// Target this exact Linear workflow state name instead of
        /// inferring one from the task's TaskStatus — for teams with custom
        /// states (e.g. "Testing") beyond the generic 5. Only used with
        /// `--push`.
        #[arg(long)]
        status_name: Option<String>,
    },
}

#[derive(Subcommand)]
enum UsageAction {
    /// Parses this repo's local Claude Code JSONL session transcripts
    /// (under `~/.claude/projects/`) and upserts per-session token/cost
    /// totals into the graph store — safe to re-run against a still-active
    /// session, since it upserts rather than accumulates. Claude Code
    /// JSONL only for now (Codex/Cursor/Gemini CLI are future work).
    Sync {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Override `~/.claude` (mainly for testing against a different
        /// Claude Code data directory).
        #[arg(long)]
        claude_home: Option<PathBuf>,
        /// Push to a hosted deployment instead of writing to this
        /// machine's local graph store -- triggers a one-time browser
        /// device-login and persists the result into
        /// `.context/agentops-remote.json` (the same marker `agentops
        /// connect --remote` writes), so a later bare `usage sync` here
        /// reuses it with no `--remote` needed. Omit this once the repo is
        /// already connected via `agentops connect --remote` -- that
        /// marker is picked up automatically either way.
        #[arg(long)]
        remote: Option<String>,
        /// Sync only this one transcript (and its subagents) instead of
        /// every session for the repo -- what the SessionEnd hook runs.
        #[arg(long)]
        transcript: Option<PathBuf>,
    },
    /// Replays local Claude Code transcripts offline: where each session's
    /// context tokens went (re-read cost by category, calibrated against
    /// provider-reported usage) and what resetting the session at a
    /// context threshold would have saved. Reads only local JSONL.
    Report {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        claude_home: Option<PathBuf>,
        /// Session id (JSONL file stem); defaults to the most recent.
        #[arg(long, conflicts_with = "all")]
        session: Option<String>,
        /// Every session and subagent transcript, plus a corpus total.
        #[arg(long)]
        all: bool,
        /// Comma-separated context thresholds to simulate a reset at.
        #[arg(long, default_value = "100k,150k,200k")]
        reset_at: String,
        /// Context a reset resumes with on top of the baseline -- 30k
        /// matches real auto-compaction summaries (22-36k measured).
        #[arg(long, default_value = "30k")]
        handoff_tokens: String,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Subcommand)]
enum DoctorAction {
    /// Compares the AgentOps hooks installed in this repo (Claude Code's
    /// .claude/settings.json or settings.local.json, Codex's
    /// .codex/hooks.json) with what this CLI would install, and reports
    /// missing, stale, extra and old-format hooks, plus whether Codex
    /// trusts the project. Prints the `agentops connect` line that
    /// reinstalls them; changes nothing itself.
    Hooks {
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
}

#[derive(Subcommand)]
enum ReviewAction {
    /// Installs a pre-push hook that runs the review on every push. It
    /// prints findings and never blocks; an existing pre-push hook is left
    /// alone and the line to add is printed.
    InstallHook {
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Hides finding <fingerprint> from every later review of this repo.
    Dismiss {
        fingerprint: String,
        #[arg(long)]
        reason: Option<String>,
        /// The finding's category (decision, gotcha, ...), as the review printed it.
        #[arg(long)]
        category: Option<String>,
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Records that finding <fingerprint> was useful.
    Accept {
        fingerprint: String,
        #[arg(long)]
        category: Option<String>,
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Records that finding <fingerprint> was fixed.
    Resolve {
        fingerprint: String,
        #[arg(long)]
        category: Option<String>,
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
    /// Counts the reactions to this repo's findings and the precision they
    /// give (not meaningful below 30).
    Stats {
        #[arg(long, default_value = ".")]
        path: PathBuf,
    },
}

#[derive(Subcommand)]
enum GateAction {
    /// Turns the gate on in this checkout.
    On {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        reason: Option<String>,
    },
    /// Shows how the gate judges a Bash command: the commands it runs,
    /// where they write, the tier, and the answer. Changes nothing.
    Explain {
        command: String,
        #[arg(long, default_value = ".")]
        path: PathBuf,
        /// Judge it against this session's accepted plan.
        #[arg(long)]
        session: Option<String>,
    },
    /// Turns the gate off in this checkout. Recorded with who and why.
    Off {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        reason: String,
    },
}

#[derive(Subcommand)]
enum SnippetAction {
    /// Installs snippet <name> as a Claude Code skill in
    /// ~/.claude/skills/<name>/ (every repo loads it). Shows the skill and
    /// its files first and asks, unless --yes; never replaces a skill
    /// folder you made yourself.
    Install {
        name: String,
        /// A repo connected to the hosted server (its .context marker
        /// holds the key).
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        yes: bool,
    },
    /// Runs installed snippet <name>'s scripts/check here, from a temp
    /// copy with a scrubbed environment and a 120 s limit, and records
    /// pass or fail on the server: a failure marks the snippet needs
    /// review, so recall stops offering it. Shows the script and asks,
    /// unless --yes. A pass is the snippet's own test, not a safety review.
    Check {
        name: String,
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long)]
        yes: bool,
    },
}

#[derive(Subcommand)]
enum LibrarianAction {
    /// Fetches every gotcha from this repo's remote AgentOps server
    /// (`.context/agentops-remote.json`) into `<out>/notes.json`, and writes
    /// `<out>/labels.csv` with blank `scope`/`technology` columns for you to
    /// fill in. Never overwrites an existing labels.csv.
    ExportLabels {
        #[arg(long, default_value = ".")]
        path: PathBuf,
        #[arg(long, default_value = "librarian-eval")]
        out: PathBuf,
    },
    /// Classifies every labeled note with each model in `--models` and
    /// writes `<out>/report.md` + `report.json`. Each model must classify
    /// its first 5 notes cleanly (parseable verdict, real usage tokens) or
    /// it's gated out of the rest of the run.
    DryRun {
        /// TOML file of `[[model]]` entries: name, provider, model,
        /// api_key_env, and for non-anthropic providers base_url + json_mode
        /// (json_schema_strict | json_schema | json_object | guided_json).
        #[arg(long)]
        models: PathBuf,
        /// Directory holding notes.json + labels.csv from `export-labels`.
        #[arg(long, default_value = "librarian-eval")]
        labels: PathBuf,
        #[arg(long, default_value = "librarian-eval")]
        out: PathBuf,
        /// Classify only the first N labeled notes (cheap trial runs).
        #[arg(long)]
        limit: Option<usize>,
        /// Pass/fail thresholds for the report's decision section, e.g.
        /// --min-accuracy 0.85 --max-cost 0.001 --max-429-rate 0.05.
        #[arg(long)]
        min_accuracy: Option<f64>,
        #[arg(long)]
        max_cost: Option<f64>,
        #[arg(long = "max-429-rate")]
        max_rate_limited_rate: Option<f64>,
    },
}

#[derive(Clone, Copy, ValueEnum, Debug)]
enum TaskStatusArg {
    Todo,
    InProgress,
    InReview,
    Done,
    Cancelled,
}

impl From<TaskStatusArg> for agentops_graph::TaskStatus {
    fn from(status: TaskStatusArg) -> Self {
        match status {
            TaskStatusArg::Todo => agentops_graph::TaskStatus::Todo,
            TaskStatusArg::InProgress => agentops_graph::TaskStatus::InProgress,
            TaskStatusArg::InReview => agentops_graph::TaskStatus::InReview,
            TaskStatusArg::Done => agentops_graph::TaskStatus::Done,
            TaskStatusArg::Cancelled => agentops_graph::TaskStatus::Cancelled,
        }
    }
}

#[derive(Subcommand)]
enum ApiKeyAction {
    Generate,
}

#[derive(Clone, Copy, ValueEnum, Debug)]
enum AccessModeArg {
    Advisor,
    Full,
}

impl From<AccessModeArg> for agentops_mcp::AccessMode {
    fn from(mode: AccessModeArg) -> Self {
        match mode {
            AccessModeArg::Advisor => agentops_mcp::AccessMode::Advisor,
            AccessModeArg::Full => agentops_mcp::AccessMode::Full,
        }
    }
}

#[derive(Clone, Copy, ValueEnum, Debug)]
enum NoteKindArg {
    Gotcha,
    Decision,
    Knowledge,
}

#[derive(Clone, Copy, ValueEnum, Debug)]
enum SearchKindArg {
    Symbol,
    File,
    Gotcha,
    Decision,
    Note,
    Definition,
}

impl From<SearchKindArg> for NodeKind {
    fn from(kind: SearchKindArg) -> Self {
        match kind {
            SearchKindArg::Symbol => NodeKind::Symbol,
            SearchKindArg::File => NodeKind::File,
            SearchKindArg::Gotcha => NodeKind::Gotcha,
            SearchKindArg::Decision => NodeKind::Decision,
            SearchKindArg::Note => NodeKind::Note,
            SearchKindArg::Definition => NodeKind::Definition,
        }
    }
}

/// Deliberately *not* `#[tokio::main]` — every subcommand except
/// `serve-api`/`docbrain-serve-api` is synchronous, and `PostgresGraphStore`
/// (an optional `GraphStore` backend, see `agentops-graph-pg`) owns its
/// *own* internal Tokio runtime and calls `block_on` on it per query. An
/// ambient runtime wrapping the whole `main` would make every one of those
/// calls a nested `block_on` — confirmed via live testing against a real
/// Postgres backend to panic outright ("Cannot start a runtime from within
/// a runtime"), not a hypothetical concern. The two subcommands that are
/// genuinely async build their own runtime right where they're used
/// instead, the same pattern `PostgresGraphStore` itself already relies on.
fn main() -> Result<()> {
    // Only this binary loads `.env` (see the Cargo.toml comment on the
    // `dotenvy` dep) -- picks up whatever `agentops init` just wrote, or a
    // hand-written `.env` in the cwd. Missing file is fine (`.ok()`);
    // vars already set in the real environment always win, since dotenvy
    // never overwrites an existing var.
    dotenvy::dotenv().ok();

    let cli = Cli::parse();

    match cli.command {
        Command::Install { path, notes_path, dry_run, with_embeddings, with_lsp, no_ruler, agents } => {
            install(&path, notes_path.as_deref(), dry_run, with_embeddings, with_lsp, no_ruler, &agents)
        }
        Command::Status { path } => status(&path),
        Command::Statusline => statusline::run(),
        Command::Repos => repos(),
        Command::Forget { path, all_except } => forget(&path, all_except),
        Command::Docgen { path } => docgen(&path),
        Command::Changelog { path, since, limit } => changelog(&path, since, limit),
        Command::Note { path, kind, tags, with_embeddings, title, text } => note(&path, kind, &tags, with_embeddings, &title, &text),
        Command::LinkSimilar { path, prune } => link_similar(&path, prune),
        Command::RecallEval { path, remote, embed, cases, mode, repeat } => recall_eval::run(&path, remote, embed, cases.as_deref(), mode, repeat),
        Command::WorkRecallEval { path, remote, embed, cases, baseline, repeat, sizing, replay, min_score, sources, sample, client_host, personal_repo } => work_recall_eval::run(&path, work_recall_eval::Options { remote, embed, cases: cases.as_deref(), baseline, repeat, sizing, replay: &replay, min_score, sources: sources.as_deref(), sample, client_host: client_host.as_deref(), personal_repo: personal_repo.as_deref() }),
        Command::Consolidate { path, session, all, dry_run, generate, backend } => consolidate_cmd::run(&path, session.as_deref(), all, dry_run, &generate, backend.as_deref()),
        Command::Handoff { path, to, session, from, reason, cancel } => handoff_cmd::run(&path, to.as_deref(), session.as_deref(), from.as_deref(), reason.as_deref(), cancel),
        Command::Route { path, task, plan, phase, base, merge, agent, max_turns, switch_threshold, on_reset, permission_mode, sandbox, codex_model, turn_timeout, max_wait, handoff_at } => {
            anyhow::ensure!(task.is_none() || plan.is_none(), "--task and --plan can't be combined: a plan run's task is its phase");
            let code = router::cmd::run(router::cmd::Options { path, task: task.unwrap_or_default(), agent, max_turns, switch_threshold, on_reset, handoff_at, permission_mode, sandbox, codex_model, turn_timeout, max_wait, plan, phase, base, merge })?;
            std::process::exit(code)
        }
        Command::RecallStats { path, remote, since, by_writer } => recall_eval::stats(&path, remote, since.as_deref(), by_writer),
        Command::ClassifyOrigins { path, repo, apply } => {
            let repo = repo.unwrap_or_else(|| agentops_mcp::repo_name(&path));
            let report = agentops_mcp::provenance::classify_origins(agentops_mcp::open_store(&path)?.as_ref(), &repo, apply)?;
            print!("{}", agentops_mcp::provenance::render(&report));
            Ok(())
        }
        Command::ClassifyMemories { path, apply, scope: true, hosts, .. } => classify_scope::run(&path, apply, &hosts),
        Command::ClassifyMemories { path, apply, per_minute, retry_failed, llm, .. } => classify_memories::run(&path, apply, per_minute, retry_failed, llm),
        Command::ImportMemory { project, memory_dir, apply, report, llm_classify, retitle, backup_dir, personal } => import_memory::run(&project, memory_dir.as_deref(), apply, report.as_deref(), llm_classify, retitle, backup_dir.as_deref(), personal),
        Command::IngestNotes { path, notes, dry_run, llm_classify, llm_match, min_name_len, with_embeddings } => {
            ingest_notes(&path, notes.as_deref(), dry_run, llm_classify, llm_match, min_name_len, with_embeddings)
        }
        Command::Search { path, top_k, kind, hybrid, graph_expand, query } => search(&path, top_k, kind, hybrid, graph_expand, &query),
        Command::Explain { path, symbol, file } => explain(&path, &symbol, file.as_deref()),
        Command::Watch { path, with_embeddings } => {
            open_store(&path).context("repo must be scanned at least once (run `agentops install` first) before watching it")?;
            agentops_mcp::watch_and_rescan(&path, with_embeddings)
        }
        Command::Serve { access_mode } => agentops_mcp::run_stdio(access_mode.into()),
        Command::ServeApi { access_mode, addr } => {
            // SAFETY: single-threaded at this point in `main`, before the
            // tokio runtime (and thus any concurrent access to the
            // environment) starts — `agentops_server::run` reads these same
            // two vars, so setting them here is how CLI flags get threaded
            // into a function whose contract is "reads env, no params".
            unsafe {
                std::env::set_var("AGENTOPS_ADDR", &addr);
                std::env::set_var("AGENTOPS_ACCESS_MODE", if matches!(access_mode, AccessModeArg::Full) { "full" } else { "advisor" });
            }
            tokio::runtime::Runtime::new()?.block_on(agentops_server::run())
        }
        Command::DocbrainServe { db } => docbrain_mcp::run_stdio(&db.unwrap_or_else(docbrain_mcp::default_db_path)),
        Command::SyncDocs { path, db, no_interactive } => sync_docs(&path, db.as_deref(), no_interactive),
        Command::ApiKey { action: ApiKeyAction::Generate } => api_key_generate(),
        Command::Task { action } => match action {
            TaskAction::Create { path, description, priority, assignee, session_id, title } => task_create(&path, &title, description.as_deref(), priority.as_deref(), assignee.as_deref(), session_id.as_deref()),
            TaskAction::List { path } => task_list(&path),
            TaskAction::UpdateStatus { path, id, status } => task_update_status(&path, id, status.into()),
            TaskAction::Close { path, id } => task_update_status(&path, id, agentops_graph::TaskStatus::Done),
            TaskAction::Activity { path, id } => task_activity(&path, id),
            TaskAction::Summarize { path, id } => task_summarize(&path, id),
            TaskAction::SyncLinear { path, limit, push, status_name } => task_sync_linear(&path, limit, push, status_name.as_deref()),
        },
        Command::Usage { action } => match action {
            UsageAction::Sync { path, claude_home, remote, transcript } => usage_sync_command(&path, claude_home.as_deref(), remote.as_deref(), transcript.as_deref()),
            UsageAction::Report { path, claude_home, session, all, reset_at, handoff_tokens, json } => usage_report::report_command(usage_report::ReportArgs {
                path: &path,
                claude_home: claude_home.as_deref(),
                session: session.as_deref(),
                all,
                thresholds: reset_at.split(',').map(usage_report::parse_tokens).collect::<Result<_>>()?,
                handoff: usage_report::parse_tokens(&handoff_tokens)?,
                json,
            }),
        },
        Command::Doctor { action } => match action {
            DoctorAction::Hooks { path } => doctor_cmd::hooks(&path),
        },
        Command::Relink { path, apply } => review_cmd::relink(&path, apply),
        Command::Review { action: Some(ReviewAction::InstallHook { path }), .. } => review_cmd::install_hook(&path),
        Command::Review { path, hook: true, .. } => review_cmd::hook(&path),
        Command::Review { action: Some(ReviewAction::Dismiss { fingerprint, reason, category, path }), .. } => review_cmd::feedback(&path, &fingerprint, "dismissed", reason.as_deref(), category.as_deref()),
        Command::Review { action: Some(ReviewAction::Accept { fingerprint, category, path }), .. } => review_cmd::feedback(&path, &fingerprint, "accepted", None, category.as_deref()),
        Command::Review { action: Some(ReviewAction::Resolve { fingerprint, category, path }), .. } => review_cmd::feedback(&path, &fingerprint, "resolved", None, category.as_deref()),
        Command::Review { action: Some(ReviewAction::Stats { path }), .. } => review_cmd::stats(&path),
        Command::Review { path, measure: Some(n), local, strict_dates, .. } => review_cmd::measure(&path, n, local, strict_dates),
        Command::Review { path, base, json, measure: None, .. } => review_cmd::run(&path, base.as_deref(), json),
        Command::Gate { action } => match action {
            GateAction::On { path, reason } => gate_cmd::set(&path, true, reason.unwrap_or_else(|| "turned on".into())),
            GateAction::Off { path, reason } => gate_cmd::set(&path, false, reason),
            GateAction::Explain { command, path, session } => gate_cmd::explain(&path, &command, session.as_deref()),
        },
        Command::Snippet { action } => match action {
            SnippetAction::Install { name, path, yes } => snippet_cmd::install(&path, &name, yes),
            SnippetAction::Check { name, path, yes } => snippet_cmd::check(&path, &name, yes),
        },
        Command::Librarian { action } => match action {
            LibrarianAction::ExportLabels { path, out } => {
                let marker = read_remote_marker(&path).context("no .context/agentops-remote.json here -- export-labels reads gotchas from this repo's remote AgentOps server; run `agentops connect --remote` first")?;
                let count = librarian::export_labels(&marker.server_url, &marker.connection_id, &marker.api_key, &out)?;
                println!("Exported {count} gotcha(s) to {}. Fill in the scope (portable / project_specific) and technology columns of labels.csv, then run `agentops librarian dry-run`.", out.display());
                Ok(())
            }
            LibrarianAction::DryRun { models, labels, out, limit, min_accuracy, max_cost, max_rate_limited_rate } => {
                let thresholds = librarian::Thresholds { min_accuracy, max_cost_usd: max_cost, max_rate_limited_rate };
                let report = librarian::dry_run(&models, &labels, &out, limit, &thresholds)?;
                println!("Report written to {}", report.display());
                Ok(())
            }
        },
        Command::Init { yes, path } => init(yes, &path),
        Command::Connect { path, agents, global, access_mode, yes, remote, api_key, device_login, with_hooks: _, no_hooks, compress_commands, no_work_recall, full, verify_gate, uninstall } => {
            if uninstall {
                let home = dirs::home_dir().context("no home directory")?;
                uninstall_global_pack(&home, &codex_home(&home), || confirm_or_yes(yes, "Remove these?"))
            } else if global {
                connect_global(agents, access_mode, yes, remote, api_key, device_login, !no_hooks, compress_commands, no_work_recall)
            } else {
                connect(&path, agents, access_mode, yes, remote, api_key, device_login, !no_hooks, compress_commands, no_work_recall, full, verify_gate)
            }
        }
        Command::MemoryOff { path, user } => {
            let settings = if user { dirs::home_dir().context("no home directory")?.join(".claude").join("settings.json") } else { path.join(".claude").join("settings.local.json") };
            guest_connect::memory_off(&settings)
        }
        Command::HookCapture { event, compress, agent } => hook_capture::run(&event, compress, &agent),
        Command::CompressOutput { kind } => compress_output::run(kind),
        Command::RedactionScan { paths } => redaction_scan(&paths, &mut std::io::stdout().lock()),
        Command::MigrateGraph { from, to, repo, wipe_target } => migrate_graph(&from, &to, &repo, wipe_target),
    }
}

/// A consolidation candidate id (`m<a>-<b>`, `d<id>-...`) with its node ids
/// mapped into the destination store, or `None` if one isn't mapped.
fn remap_candidate(id: &str, map: &std::collections::HashMap<i64, i64>) -> Option<agentops_mcp::proposals::Candidate> {
    use agentops_mcp::proposals::Candidate;
    let candidate = Candidate::from_id(id)?;
    let ids = candidate.sources.iter().map(|old| map.get(old).copied()).collect::<Option<Vec<i64>>>()?;
    Some(if candidate.purpose == "merge" { Candidate::merge(ids[0], ids[1], 0.0) } else { Candidate::distill(ids) })
}

/// A rejection's or verdict's sources digest for the destination store.
/// The digest hashes the source ids, which migration renumbers, so one
/// that still matches its sources is recomputed there; a stale one is
/// copied as it is, and the candidate stays reopened.
fn migrated_digest(src: &dyn agentops_graph::GraphStore, dst: &dyn agentops_graph::GraphStore, repo: &str, old: &[i64], new: &[i64], stored: &str) -> Result<String> {
    use agentops_mcp::proposals::sources_digest;
    Ok(if sources_digest(src, repo, old)? == stored { sources_digest(dst, repo, new)? } else { stored.to_string() })
}

/// `migrate_graph`'s copy of the recall claims, consolidation proposals,
/// "not worth" verdicts and session handoffs (H4; a handoff's timestamp
/// resets to the migration time, like `session_events`). Returns (copied,
/// skipped) row counts.
fn migrate_recall_and_consolidation(src: &dyn agentops_graph::GraphStore, dst: &dyn agentops_graph::GraphStore, repo: &str, map: &std::collections::HashMap<i64, i64>) -> Result<(usize, usize)> {
    let (mut copied, mut skipped) = (0, 0);
    let mut claims: std::collections::BTreeMap<(String, String, String), Vec<i64>> = std::collections::BTreeMap::new();
    for row in src.recall_shown_rows(repo, None, None)? {
        match map.get(&row.node_id) {
            Some(&id) => claims.entry((row.session_id, row.context, row.source)).or_default().push(id),
            None => skipped += 1,
        }
    }
    for ((session, context, source), ids) in &claims {
        copied += dst.claim_shown(repo, session, context, ids, source)?.len();
    }
    for p in src.proposals(repo)? {
        let sources: Option<Vec<i64>> = p.source_ids.iter().map(|id| map.get(id).copied()).collect();
        let (Some(&proposal), Some(sources)) = (map.get(&p.proposal_id), sources) else {
            skipped += 1;
            continue;
        };
        if dst.proposals(repo)?.iter().any(|q| q.proposal_id == proposal) {
            continue;
        }
        dst.record_proposal(repo, proposal, &sources, &migrated_digest(src, dst, repo, &p.source_ids, &sources, &p.sources_digest)?)?;
        if p.state != "proposed" {
            dst.set_proposal_state(repo, proposal, &p.state)?;
        }
        copied += 1;
    }
    for (candidate, digest) in src.not_worth(repo)? {
        match remap_candidate(&candidate, map) {
            Some(mapped) => {
                let old = agentops_mcp::proposals::Candidate::from_id(&candidate).map(|c| c.sources).unwrap_or_default();
                dst.record_not_worth(repo, &mapped.id, &migrated_digest(src, dst, repo, &old, &mapped.sources, &digest)?)?;
                copied += 1;
            }
            None => skipped += 1,
        }
    }
    for h in src.handoffs(repo, None)? {
        let Some(&receipt) = map.get(&h.receipt_id) else {
            skipped += 1;
            continue;
        };
        if dst.handoffs(repo, Some(&h.from_session))?.iter().any(|d| d.receipt_id == receipt) {
            continue;
        }
        // The whole row travels: binding or cancelling it again would fail
        // once it is older than the TTL, and created_at keeps an expired
        // one expired.
        if !dst.record_handoff(repo, &agentops_graph::Handoff { receipt_id: receipt, ..h.clone() })? {
            eprintln!("migrate-graph: skipped handoff receipt {}: session {} already has an open one in the destination", h.receipt_id, h.from_session);
            skipped += 1;
            continue;
        }
        copied += 1;
    }
    // Plans (ADR 0060), whole, under new ids: the Postgres tables are
    // shared by every repo, so source ids could collide. Approval, status
    // and results travel; a link whose note didn't map is dropped. A plan
    // already copied (same title, creation time and session) is skipped,
    // so a rerun doesn't double it.
    let existing = dst.plans(repo, None)?;
    for plan in src.plans(repo, None)? {
        if existing.iter().any(|d| d.title == plan.title && d.created_at == plan.created_at && d.created_session == plan.created_session) {
            continue;
        }
        let links = plan.links.iter().filter_map(|l| map.get(&l.node_id).map(|&node_id| agentops_graph::PlanLink { node_id, ..l.clone() })).collect::<Vec<_>>();
        skipped += plan.links.len() - links.len();
        dst.import_plan(repo, &agentops_graph::Plan { links, ..plan })?;
        copied += 1;
    }
    // A repo's lifecycle (H6), as it was: an archived repo stays frozen.
    if let Some(row) = src.repo_lifecycle(repo)? {
        dst.restore_repo_lifecycle(repo, &row)?;
        copied += 1;
    }
    // Snippet use dates (H8e), keyed by name, so no id remap.
    for row in src.snippet_uses(repo)? {
        dst.restore_snippet_use(repo, &row)?;
        copied += 1;
    }
    // Review reactions, keyed by fingerprint, so no id remap.
    for row in src.review_states(repo)? {
        dst.set_review_state(repo, &row)?;
        copied += 1;
    }
    Ok((copied, skipped))
}

fn migrate_graph(from: &Path, to: &str, repo: &str, wipe_target: bool) -> Result<()> {
    use agentops_graph::{NewNode, NewScanHistoryEntry, NewTask};
    use std::collections::HashMap;

    let src = agentops_graph::SqliteGraphStore::open(from).with_context(|| format!("opening source SQLite store at {}", from.display()))?;
    let dst = agentops_graph_pg::PostgresGraphStore::connect(to).context("connecting to destination Postgres")?;

    if wipe_target {
        println!("Wiping existing repo={repo:?} data on destination...");
        dst.wipe_repo(repo)?;
    }

    // --- nodes (+ embeddings) ---
    let src_nodes = src.all_nodes(repo)?;
    let mut node_id_map: HashMap<i64, i64> = HashMap::new();
    for n in &src_nodes {
        let new_id = dst.add_node(NewNode {
            kind: n.kind,
            repo: repo.to_string(),
            path: n.path.clone(),
            name: n.name.clone(),
            container: n.container.clone(),
            start_line: n.start_line,
            end_line: n.end_line,
            content: n.content.clone(),
        })?;
        node_id_map.insert(n.id, new_id);
        // As it was: unknown stays unknown rather than taking the copy's time.
        dst.set_created_at(repo, new_id, src.created_at(repo, &[n.id])?.get(&n.id).map(String::as_str))?;
        if n.curated || n.prominence != agentops_graph::NodeProminence::Full {
            dst.set_curation(repo, new_id, n.prominence, n.curation_reason.as_deref())?;
        }
        if let Some(embedding) = src.get_embedding(repo, n.id)? {
            dst.set_embedding(repo, new_id, &embedding)?;
        }
        // Class (ADR 0054) and scope (milestone 4) decide whether recall
        // shows a memory at all; a copy without them would resurrect
        // superseded memories and unscope scoped ones.
        if n.memory_class != agentops_graph::MemoryClass::Durable || n.class_until.is_some() {
            dst.set_memory_class(repo, new_id, n.memory_class, n.class_until.as_deref())?;
        }
        if n.applies_to.is_some() {
            dst.set_memory_scope(repo, new_id, n.applies_to.as_deref())?;
        }
        // Provenance (H1): who wrote it can't be rediscovered after a copy.
        if n.provenance != agentops_graph::Provenance::default() {
            dst.set_provenance(repo, new_id, &n.provenance)?;
        }
    }
    println!("nodes: {} copied (with class, scope and provenance)", src_nodes.len());

    // --- edges ---
    let src_edges = src.all_edges(repo)?;
    let mut edges_copied = 0usize;
    for e in &src_edges {
        let (Some(&src_id), Some(&dst_id)) = (node_id_map.get(&e.src_id), node_id_map.get(&e.dst_id)) else {
            eprintln!("  skipping edge #{}: endpoint node missing from this migration (already deleted upstream)", e.id);
            continue;
        };
        dst.add_edge(repo, src_id, dst_id, e.relation)?;
        edges_copied += 1;
    }
    println!("edges: {edges_copied} copied ({} skipped)", src_edges.len() - edges_copied);

    // --- scan_history + entries ---
    let scans = src.list_scans(repo)?;
    for scan in &scans {
        let entries = src.scan_entries(scan.id)?;
        let new_entries: Vec<NewScanHistoryEntry> = entries
            .iter()
            .map(|e| NewScanHistoryEntry {
                // Soft reference (not an FK) on both backends — remap when
                // the node still exists in this migration, otherwise carry
                // the old id through unchanged (matches the pre-existing
                // "removed node" behavior: a dangling pointer is already the
                // accepted/expected state for those rows).
                node_id: node_id_map.get(&e.node_id).copied().unwrap_or(e.node_id),
                kind: e.kind,
                path: e.path.clone(),
                name: e.name.clone(),
                change: e.change,
            })
            .collect();
        dst.record_scan(repo, &new_entries)?;
    }
    println!("scan_history: {} copied", scans.len());

    // --- doc_page ---
    if let Some((generated_at, content_json)) = src.get_doc_page(repo)? {
        dst.save_doc_page(repo, &generated_at, &content_json)?;
        println!("doc_page: copied");
    }

    // --- session_events (node_id remapped) ---
    // These rows include the knowledge-reuse "hit" events the usage
    // dashboard counts, so they are copied rather than skipped. Their
    // original `created_at` is lost: `record_session_event` stamps the
    // current time on both backends, and the trait has no way to set it.
    let events = src.session_events_for_repo(repo, None)?;
    for e in &events {
        let node_id = e.node_id.map(|id| node_id_map.get(&id).copied().unwrap_or(id));
        dst.record_session_event(repo, &e.session_id, &e.tool_name, &e.description, node_id, &e.event_kind)?;
    }
    println!("session_events: {} copied (timestamps reset to the migration time)", events.len());

    // --- recall_shown, consolidation proposals and verdicts (milestones 4-5) ---
    // Every node id is mapped, and a row naming one this migration didn't
    // copy is skipped, never carried through: in the new store an old id
    // can belong to an unrelated node. Claims get the migration time as
    // `shown_at`, like session events.
    let (copied, skipped) = migrate_recall_and_consolidation(&src, &dst, repo, &node_id_map)?;
    println!("recall_shown + proposals + not-worth verdicts: {copied} copied, {skipped} skipped (a node not in this migration)");

    // --- session_usage + llm_usage + session_report (no node references -- straight copies) ---
    // Must be copied, not skipped: `wipe_repo` deletes both on the
    // destination, so with --wipe-target a skip would lose them outright.
    let session_usage = src.session_usage_for_repo(repo)?;
    for u in &session_usage {
        dst.upsert_session_usage(agentops_graph::NewSessionUsage {
            repo: repo.to_string(),
            session_id: u.session_id.clone(),
            model: u.model.clone(),
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            cache_read_tokens: u.cache_read_tokens,
            cache_write_tokens: u.cache_write_tokens,
            cost_estimate_usd: u.cost_estimate_usd,
            peak_context_tokens: u.peak_context_tokens,
            session_started_at: u.session_started_at.clone(),
            session_ended_at: u.session_ended_at.clone(),
        })?;
    }
    let llm_usage = src.llm_usage_for_repo(repo)?;
    for u in &llm_usage {
        dst.record_llm_usage(agentops_graph::NewLlmUsage {
            repo: repo.to_string(),
            operation: u.operation.clone(),
            provider: u.provider.clone(),
            model: u.model.clone(),
            input_tokens: u.input_tokens,
            output_tokens: u.output_tokens,
            cost_estimate_usd: u.cost_estimate_usd,
            latency_ms: u.latency_ms,
            success: u.success,
            error_kind: u.error_kind.clone(),
        })?;
    }
    let session_reports = src.session_reports_for_repo(repo)?;
    for r in &session_reports {
        dst.upsert_session_report(agentops_graph::NewSessionReport { repo: repo.to_string(), ..r.report.clone() })?;
    }
    println!("session_usage: {} copied, llm_usage: {} copied, session_report: {} copied", session_usage.len(), llm_usage.len(), session_reports.len());

    // --- tasks + task_links ---
    let tasks = src.list_tasks(repo)?;
    let mut task_id_map: HashMap<i64, i64> = HashMap::new();
    for t in &tasks {
        let new_id = dst.create_task(NewTask {
            repo: repo.to_string(),
            title: t.title.clone(),
            description: t.description.clone(),
            status: t.status,
            priority: t.priority.clone(),
            assignee: t.assignee.clone(),
            external_source: t.external_source.clone(),
            external_id: t.external_id.clone(),
            session_id: t.session_id.clone(),
        })?;
        task_id_map.insert(t.id, new_id);
    }
    let mut links_copied = 0usize;
    for t in &tasks {
        let Some(&new_task_id) = task_id_map.get(&t.id) else { continue };
        for link in src.task_links(t.id)? {
            let new_node_id = node_id_map.get(&link.node_id).copied().unwrap_or(link.node_id);
            dst.link_task(new_task_id, new_node_id, &link.relation)?;
            links_copied += 1;
        }
    }
    println!("tasks: {} copied ({links_copied} task_links)", tasks.len());

    // --- repo_state (recomputed, not copied verbatim) ---
    dst.refresh_repo_state(repo)?;
    println!("repo_state: refreshed");

    println!("\nmigrate-graph done: repo={repo:?} from={} to=<postgres>", from.display());
    Ok(())
}

fn init(yes: bool, path: &Path) -> Result<()> {
    use agentops_manifest::BootstrapConfig;

    println!("agentops init — sets up a classic (non-Docker, non-PM2) deployment.\n");

    let mut config = if yes {
        BootstrapConfig { secrets_master_key: agentops_manifest::bootstrap::generate_master_key()?, signup_mode: Some("first-user-only".to_string()), ..Default::default() }
    } else {
        let generate = dialoguer::Confirm::new().with_prompt("Generate a new AGENTOPS_SECRETS_MASTER_KEY?").default(true).interact()?;
        let secrets_master_key = if generate {
            let key = agentops_manifest::bootstrap::generate_master_key()?;
            println!("  generated: {key}");
            key
        } else {
            dialoguer::Password::new().with_prompt("AGENTOPS_SECRETS_MASTER_KEY (64 hex chars)").interact()?
        };

        let addr: String = dialoguer::Input::new().with_prompt("Bind address").default("127.0.0.1:8420".to_string()).interact_text()?;

        let use_postgres = dialoguer::Confirm::new().with_prompt("Use Postgres for the code-graph store? (No = local SQLite per repo)").default(false).interact()?;
        let database_url = if use_postgres { Some(dialoguer::Input::<String>::new().with_prompt("Postgres connection string").interact_text()?) } else { None };

        let open_signup = dialoguer::Confirm::new().with_prompt("Allow open signup after the first account? (No = invite-only, recommended for self-host)").default(false).interact()?;

        BootstrapConfig {
            secrets_master_key,
            addr: Some(addr),
            database_url,
            signup_mode: Some(if open_signup { "open".to_string() } else { "first-user-only".to_string() }),
            ..Default::default()
        }
    };

    if let Err(errors) = config.validate() {
        for e in &errors {
            eprintln!("error: {e}");
        }
        anyhow::bail!("invalid configuration, see errors above");
    }
    // The server refuses to start on a non-loopback address without this,
    // and generating it now costs nothing for a loopback-only setup.
    if let Some(raw) = config.ensure_instance_key()? {
        println!("Generated an instance API key for operator/machine REST access (shown once; only its hash is saved):\n  {raw}");
    }

    let env_path = path.join(".env");
    std::fs::write(&env_path, config.to_env_file()).with_context(|| format!("writing {}", env_path.display()))?;
    println!("\nWrote {}", env_path.display());
    println!("Tip: from your project repo (not this directory), run `agentops connect` to hook up Claude Code, Cursor, Codex CLI, Gemini CLI, or another coding tool.");

    let start_now = yes || dialoguer::Confirm::new().with_prompt("Start AgentOps now?").default(true).interact().unwrap_or(false);
    if !start_now {
        println!("Run `agentops serve-api` (from {}) when you're ready.", path.display());
        return Ok(());
    }

    // `main()`'s `dotenvy::dotenv().ok()` already ran before this `.env`
    // existed, so it never picked up what we just wrote -- apply the same
    // values to this process's environment directly instead of relying on
    // a reload. SAFETY: single-threaded here, before the tokio runtime
    // starts, same pattern `Command::ServeApi` already uses.
    unsafe {
        std::env::set_var("AGENTOPS_SECRETS_MASTER_KEY", &config.secrets_master_key);
        if let Some(addr) = &config.addr {
            std::env::set_var("AGENTOPS_ADDR", addr);
        }
        if let Some(db_url) = &config.database_url {
            std::env::set_var("AGENTOPS_DATABASE_URL", db_url);
        }
        if let Some(mode) = &config.signup_mode {
            std::env::set_var("AGENTOPS_SIGNUP_MODE", mode);
        }
    }
    println!("Starting agentops-server...");
    start_web_frontend_if_present(path);
    tokio::runtime::Runtime::new()?.block_on(agentops_server::run())
}

/// Best-effort: the frontend's standalone build only exists once a release
/// artifact (`agentops-web-standalone.tar.gz`) has been downloaded and
/// extracted, or a developer has run `npm run build` locally — neither is
/// guaranteed at `agentops init` time, so this looks in the couple of
/// places it could be and silently skips otherwise rather than failing the
/// whole command over an optional piece.
fn start_web_frontend_if_present(path: &Path) {
    // Three layouts: `install.sh`'s AGENTOPS_INSTALL_DIR/web (independent
    // of cwd, since a user typically doesn't run `agentops init` from
    // inside ~/.agentops), a `web/` dir next to `.env` (--path pointed
    // straight at an install dir), and a source checkout's own build
    // output (developer running from the repo).
    // Matches install.sh's AGENTOPS_INSTALL_DIR override / $HOME/.agentops default.
    let install_dir = std::env::var("AGENTOPS_INSTALL_DIR").ok().map(PathBuf::from).or_else(|| dirs::home_dir().map(|home| home.join(".agentops")));
    let install_dir_web = install_dir.map(|d| d.join("web/server.js"));
    let candidates = [install_dir_web, Some(path.join("web/server.js")), Some(path.join("apps/web/.next/standalone/server.js"))];
    let Some(server_js) = candidates.into_iter().flatten().find(|p| p.exists()) else {
        println!("(no bundled frontend found next to .env — run the web app separately if you want the UI)");
        return;
    };
    println!("Starting web frontend from {}...", server_js.display());
    if let Err(e) = std::process::Command::new("node").arg(&server_js).spawn() {
        eprintln!("warning: failed to start web frontend ({e}) — run it separately");
    }
}

fn install(path: &Path, notes_path: Option<&Path>, dry_run: bool, with_embeddings: bool, with_lsp: bool, no_ruler: bool, agents: &[String]) -> Result<()> {
    println!("Scanning {}...", path.display());
    let mut report = agentops_scanner::scan_repo(path).context("scanning repo")?;
    println!("Found {} files. {} secret(s) redacted.", report.files.len(), report.redacted_count);
    if !report.fallback_gap_files.is_empty() {
        println!("WARNING: no symbols extracted (parse failed, regex fallback also found none) for {} file(s): {:?}", report.fallback_gap_files.len(), report.fallback_gap_files);
    }

    if dry_run {
        let ranked = agentops_scanner::rank_files(path, &report.files);
        println!("--dry-run: would write to {} and AGENTS.md", agentops_mcp::describe_backend(path));
        println!("Top-ranked files: {:?}", ranked.iter().take(5.min(ranked.len())).map(|(p, _)| p).collect::<Vec<_>>());
        return Ok(());
    }

    let summary = if with_lsp {
        println!("Running opt-in rust-analyzer pass: macro expansion and cross-file references (best-effort)...");
        agentops_mcp::persist_with_lsp(path, &mut report, with_embeddings, std::time::Duration::from_secs(60), std::time::Duration::from_secs(30))
    } else {
        agentops_mcp::persist(path, &report, with_embeddings)
    }
    .context("persisting scan to graph store")?;
    if summary.pruned_files > 0 || summary.pruned_symbols > 0 {
        println!("Pruned {} stale file node(s) and {} stale symbol node(s) from prior scans.", summary.pruned_files, summary.pruned_symbols);
    }
    println!(
        "Wrote {} file node(s), {} symbol node(s), {} dependency edge(s), {} reference edge(s) to {}",
        summary.files,
        summary.symbols,
        summary.dependency_edges,
        summary.reference_edges,
        agentops_mcp::describe_backend(path)
    );

    let init_result = agentops_mcp::init_agents_md(path, notes_path).context("writing AGENTS.md")?;
    println!("Wrote {} (NOTES_PATH: {})", init_result.agents_md_path.display(), init_result.notes_path.display());

    if let Err(e) = agentops_manifest::record_scan(path) {
        println!("WARNING: failed to record this repo in ~/.agentops/manifest.json: {e}");
    }

    if !no_ruler {
        let agents_md_content = std::fs::read_to_string(&init_result.agents_md_path).context("re-reading AGENTS.md for Ruler distribution")?;
        distribute_via_ruler(path, &agents_md_content, agents, "advisor");
    }

    Ok(())
}

/// Shared by `install()` and `connect()`: builds `.ruler/` (rules/skills)
/// and runs `ruler apply` for the given agent ids. Every failure here is a
/// warning, not a hard error — matches `install()`'s existing posture that a
/// scan/AGENTS.md write should never be undone by an optional downstream
/// distribution step failing.
///
/// MCP registration itself is handled separately, by `write_user_level_mcp_
/// entries` below, at each tool's user-level (not project-level) config —
/// see that function's doc comment for why. `apply()` is called with
/// `with_mcp: false` accordingly; this fn only distributes `AGENTS.md`/the
/// prompt pack/skills.
///
/// **Remote-mode durability, not just a one-time write**: if
/// `.context/agentops-remote.json` exists (written by `connect_remote` the
/// first time `--remote` was used for this repo), this fn registers the
/// remote MCP entry instead of the local/stdio one. Without this, any
/// *later* call to this fn from a plain `agentops install` re-scan (which
/// also calls this, unconditionally, for any reason) would silently revert
/// a team member's coding tool back to the local/stdio entry — a real bug
/// caught auditing this feature's first draft, not a hypothetical.
fn distribute_via_ruler(path: &Path, agents_md_content: &str, agent_ids: &[String], access_mode: &str) {
    if !render_prompt_pack(path, agents_md_content, agent_ids) {
        return;
    }
    match read_remote_marker(path) {
        Some(marker) => write_user_level_mcp_entries(agent_ids, None, Some((&marker.server_url, &marker.api_key))),
        None => write_user_level_mcp_entries(agent_ids, Some(access_mode), None),
    }
}

/// `distribute_via_ruler`'s render half: builds `.ruler/` and runs `ruler
/// apply` into `path`, nothing outside it. `false` when `.ruler/` couldn't
/// be built (a failed apply still counts as rendered, as before).
fn render_prompt_pack(path: &Path, agents_md_content: &str, agent_ids: &[String]) -> bool {
    if let Err(e) = agentops_ruler_bridge::build_ruler_dir(path, agents_md_content) {
        println!("WARNING: failed to build .ruler/ (skipping prompt-pack distribution): {e}");
        return false;
    }
    let agent_ids_ref: Vec<&str> = agent_ids.iter().map(String::as_str).collect();
    match agentops_ruler_bridge::apply(path, &agent_ids_ref, false, false) {
        Ok(output) => println!("Distributed prompt pack via Ruler to {}:\n{output}", agent_ids_ref.join(", ")),
        Err(e) => println!("WARNING: `ruler apply` failed (prompt pack still built at .ruler/, scan/AGENTS.md unaffected): {e}"),
    }
    true
}

/// Where each named agent's MCP config actually lands, for the closing
/// summary — the USER-level (not project-level) path, matching each
/// vendor's own current docs (fetched directly while planning this, not
/// assumed): Claude Code's `~/.claude.json`, Cursor's `~/.cursor/mcp.json`,
/// Codex CLI's `~/.codex/config.toml`, Gemini CLI's `~/.gemini/settings.json`.
/// Anything else Ruler supports but isn't in this table just gets a generic
/// "check its docs" line.
fn mcp_config_location(agent_id: &str) -> Option<PathBuf> {
    user_level_mcp_config_path(agent_id)
}

/// Shared by `connect()`'s local and remote flows -- the "which coding
/// tool(s)" prompt/flags are identical either way, only what happens next
/// differs.
fn select_agents(mut agents: Vec<String>, yes: bool) -> Result<Vec<String>> {
    if !agents.is_empty() {
        return Ok(agents);
    }
    if yes {
        anyhow::bail!("--yes requires --agents to also be set (nothing to connect non-interactively otherwise)");
    }
    let named = ["claude", "cursor", "codex", "gemini-cli", "windsurf"];
    let labels = ["Claude Code", "Cursor", "Codex CLI", "Gemini CLI", "Windsurf"];
    let defaults = [true, true, false, false, false];
    let selected = dialoguer::MultiSelect::new().with_prompt("Which coding tool(s) do you want to connect? (space to toggle, enter to confirm)").items(&labels).defaults(&defaults).interact()?;
    agents.extend(selected.into_iter().map(|i| named[i].to_string()));

    while dialoguer::Confirm::new().with_prompt("Add another agent id (any Ruler-supported id not listed above)?").default(false).interact()? {
        let id: String = dialoguer::Input::new().with_prompt("Agent id").interact_text()?;
        if !id.trim().is_empty() {
            agents.push(id.trim().to_string());
        }
    }
    Ok(agents)
}

#[allow(clippy::too_many_arguments)]
fn connect(path: &Path, agents: Vec<String>, access_mode: AccessModeArg, yes: bool, remote: Option<String>, api_key: Option<String>, device_login: bool, with_hooks: bool, compress_commands: bool, no_work_recall: bool, full: bool, verify_gate: bool) -> Result<()> {
    // Before anything is written: the approval gate starts on only here.
    let fresh = gate_cmd::never_connected(path);
    // Whether to use local/stdio vs. remote/HTTP is not inferable from
    // anything about this invocation on its own (a solo dev can self-host
    // on their own separate personal server too) -- ask directly rather
    // than guessing, unless `--remote` already answers it or `--yes` opts
    // out of every prompt (defaulting to local, today's behavior, since a
    // non-interactive caller must opt into remote explicitly via the flag).
    let remote_url = match &remote {
        Some(url) => Some(url.trim().trim_end_matches('/').to_string()),
        None if yes => None,
        None => {
            let choice = dialoguer::Select::new()
                .with_prompt("Is agentops running on this machine, or on a separate server you'll connect to?")
                .items(&["This machine (local)", "A separate server (remote)"])
                .default(0)
                .interact()?;
            if choice == 1 {
                let url: String = dialoguer::Input::new().with_prompt("Server URL (e.g. http://192.168.1.10:3000 or https://agentops.example.com)").interact_text()?;
                Some(url.trim().trim_end_matches('/').to_string())
            } else {
                None
            }
        }
    };

    if let Some(server_url) = remote_url {
        let agents = select_agents(agents, yes)?;
        if agents.is_empty() {
            println!("No agents selected — nothing to do.");
            return Ok(());
        }
        if !full && !guest_connect::is_agentops_checkout(path) {
            return connect_guest_cmd(path, &server_url, api_key, &agents, yes, device_login, with_hooks, compress_commands, no_work_recall, verify_gate);
        }
        if with_hooks {
            maybe_install_claude_hooks(path, &agents, compress_commands, no_work_recall)?;
            maybe_install_codex_hooks(path, &agents, compress_commands)?;
            set_verify_gates(&path.join(".claude").join("settings.json"), &path.join(CODEX_HOOKS_PATH), &agents, verify_gate)?;
        }
        connect_remote(path, &server_url, api_key, &agents, yes, device_login)?;
        return gate_cmd::default_on(path, fresh, &agents, with_hooks);
    }

    let agents = select_agents(agents, yes)?;
    if agents.is_empty() {
        println!("No agents selected — nothing to do.");
        return Ok(());
    }

    agentops_ruler_bridge::preflight_check_npx()?;
    agentops_ruler_bridge::preflight_check_mcp_server_binary()?;

    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    let already_scanned = agentops_manifest::list_scanned_repos()?.iter().any(|e| Path::new(&e.path) == canonical);
    if !already_scanned {
        println!("This repo hasn't been scanned yet — MCP tools need a populated graph (.context/graph.db) to return anything useful.");
        let run_install = yes || dialoguer::Confirm::new().with_prompt("Run a scan now (`agentops install`-equivalent)?").default(true).interact()?;
        if run_install {
            install(path, None, false, false, false, true, &[])?; // with_lsp: false (this implicit scan-if-needed path never forces it on); no_ruler: true -- this function handles Ruler distribution itself, right after
        } else {
            println!("Continuing without scanning — MCP tools will return little until you run `agentops install`.");
        }
    }

    let agents_md_path = path.join("AGENTS.md");
    let agents_md_content = if agents_md_path.exists() {
        std::fs::read_to_string(&agents_md_path).context("reading existing AGENTS.md")?
    } else {
        let init_result = agentops_mcp::init_agents_md(path, None).context("writing AGENTS.md")?;
        println!("Wrote {}", init_result.agents_md_path.display());
        std::fs::read_to_string(&init_result.agents_md_path)?
    };

    let access_mode_str = if matches!(access_mode, AccessModeArg::Full) { "full" } else { "advisor" };
    distribute_via_ruler(path, &agents_md_content, &agents, access_mode_str);

    if with_hooks {
        maybe_install_claude_hooks(path, &agents, compress_commands, no_work_recall)?;
        maybe_install_codex_hooks(path, &agents, compress_commands)?;
        set_verify_gates(&path.join(".claude").join("settings.json"), &path.join(CODEX_HOOKS_PATH), &agents, verify_gate)?;
    }
    gate_cmd::default_on(path, fresh, &agents, with_hooks)?;

    println!("\nConnected: {}", agents.join(", "));
    for agent_id in &agents {
        match mcp_config_location(agent_id) {
            Some(loc) => println!("  {agent_id}: {} — restart {agent_id} to pick up the new MCP server.", loc.display()),
            None => println!("  {agent_id}: not a recognized agent id for user-level MCP registration — check its docs for how to register a stdio MCP server manually."),
        }
    }

    Ok(())
}

/// The hook suite `connect` installs by default (`--no-hooks` skips it), Claude Code only (see
/// `hook_capture`'s module doc comment for why). No-ops quietly for any
/// other agent id — hooks describe intent ("capture large tool
/// output for whichever selected agent supports it"), not a hard requirement
/// that every agent in `--agents` has hook support.
/// Installs the full AgentOps hook suite for Claude Code: `PostToolUse`
/// (large-output capture, shipped first), plus `PostToolUseFailure`
/// ("error" category), `UserPromptSubmit` ("user_intent" category),
/// `SessionStart` (renders the session-resume guide on compact/resume), and
/// `PreToolUse` (proactive secret-exposure warning, never blocking). One
/// `--event` per hook so `hook_capture::run` can dispatch without sniffing
/// payload shape.
fn maybe_install_claude_hooks(path: &Path, agents: &[String], compress_commands: bool, no_work_recall: bool) -> Result<()> {
    install_claude_hooks_at(&path.join(".claude").join("settings.json"), agents, compress_commands, no_work_recall)
}

/// `maybe_install_claude_hooks` into `settings_path`: the project's
/// `settings.json`, or for a guest connect its untracked
/// `settings.local.json`.
fn install_claude_hooks_at(settings_path: &Path, agents: &[String], compress_commands: bool, no_work_recall: bool) -> Result<()> {
    if !agents.iter().any(|a| a == "claude") {
        return Ok(());
    }
    for (event_name, event_flag, timeout) in CLAUDE_HOOKS {
        write_claude_hook(settings_path, event_name, &hook_command(event_name, event_flag, false, compress_commands), *timeout)?;
    }
    set_claude_env(settings_path, agentops_mcp::hooks::WORK_RECALL_ENV, no_work_recall.then_some("off"))?;
    let compress_note = match (compress_commands, no_work_recall) {
        (true, true) => ", command-output compression enabled, recall during work off",
        (true, false) => ", command-output compression enabled",
        (false, true) => ", recall during work off",
        (false, false) => "",
    };
    println!(
        "  claude: installed the agentops hook suite at {} (PostToolUse/PostToolUseFailure/UserPromptSubmit/SessionStart/PreToolUse/SessionEnd/SubagentStart{compress_note} — see the get_session_guide/fetch_content/local_semantic_search MCP tools).",
        settings_path.display()
    );
    Ok(())
}

/// Claude Code's AgentOps hooks: (event, `--event` flag, timeout in
/// seconds). The prompt hook gets 10 s, below Claude Code's 30 s default:
/// recall must never make a prompt feel stuck, and on timeout the prompt
/// still goes through. `agentops doctor hooks` checks installs against it.
pub(crate) const CLAUDE_HOOKS: &[(&str, &str, Option<u64>)] = &[
    ("PostToolUse", "posttooluse", None),
    ("PostToolUseFailure", "posttoolusefailure", None),
    ("UserPromptSubmit", "userpromptsubmit", Some(10)),
    ("SessionStart", "sessionstart", None),
    ("PreToolUse", "pretooluse", None),
    ("SessionEnd", "sessionend", None),
    ("SubagentStart", "subagentstart", Some(10)),
];

/// Codex's AgentOps hooks, as `CLAUDE_HOOKS`. Codex waits up to 600 s by
/// default; the prompt and subagent hooks get 10 s, as in Claude Code.
/// SessionEnd defaults to 1 s and allows 3: its work is spawned detached.
pub(crate) const CODEX_HOOKS: &[(&str, &str, Option<u64>)] = &[
    ("SessionStart", "session.open", None),
    ("UserPromptSubmit", "prompt.submit", Some(10)),
    ("PreToolUse", "tool.before", None),
    ("PostToolUse", "tool.after", None),
    ("SessionEnd", "session.close", Some(3)),
    ("SubagentStart", "subagentstart", Some(10)),
];

/// The verify gate's hook (H8c), installed only with `connect
/// --verify-gate`: (event, `--event` flag, timeout in seconds) for Claude
/// Code and for Codex. 10 s, like the prompt hook: a stop must never feel
/// stuck, and on timeout the agent just stops.
pub(crate) const CLAUDE_VERIFY_GATE: (&str, &str, Option<u64>) = ("Stop", "stop", Some(10));
pub(crate) const CODEX_VERIFY_GATE: (&str, &str, Option<u64>) = ("Stop", "turn.stop", Some(10));

/// Installs (`on`) or removes the verify gate in a Claude Code settings
/// file and a Codex hooks file, for the agents connected. Removing touches
/// only our Stop handler, and only a file that exists.
fn set_verify_gates(claude_file: &Path, codex_file: &Path, agents: &[String], on: bool) -> Result<()> {
    for (agent, file, (event, flag, timeout), codex) in [("claude", claude_file, CLAUDE_VERIFY_GATE, false), ("codex", codex_file, CODEX_VERIFY_GATE, true)] {
        if !agents.iter().any(|a| a == agent) {
            continue;
        }
        if on {
            write_claude_hook(file, event, &hook_command(event, flag, codex, false), timeout)?;
            println!("  {agent}: installed the verify gate (Stop) at {}", file.display());
        } else if file.exists() {
            update_settings_json(file, |root| remove_claude_hook(root, event))?;
        }
    }
    Ok(())
}

/// What every AgentOps hook command starts with (`hook_command`): how a
/// settings or hooks file's handlers are told apart from the user's own.
pub(crate) const AGENTOPS_HOOK_COMMAND: &str = "agentops hook-capture";

/// Drops every AgentOps handler from `event`'s matcher groups, keeping the
/// user's, and the event itself once it has no group left.
fn remove_claude_hook(root_obj: &mut serde_json::Map<String, serde_json::Value>, event_name: &str) {
    let Some(hooks) = root_obj.get_mut("hooks").and_then(|h| h.as_object_mut()) else { return };
    let ours = |h: &serde_json::Value| h.get("command").and_then(|c| c.as_str()).is_some_and(|c| c.starts_with(AGENTOPS_HOOK_COMMAND));
    let Some(event) = hooks.get_mut(event_name) else { return };
    match event {
        serde_json::Value::Array(groups) => {
            for group in groups.iter_mut() {
                if let Some(handlers) = group.get_mut("hooks").and_then(|h| h.as_array_mut()) {
                    handlers.retain(|h| !ours(h));
                }
            }
            groups.retain(|g| g.get("hooks").and_then(|h| h.as_array()).is_none_or(|h| !h.is_empty()));
            if groups.is_empty() {
                hooks.remove(event_name);
            }
        }
        legacy if ours(legacy) => {
            hooks.remove(event_name);
        }
        _ => {}
    }
}

/// The command one hook runs. `--compress` is only meaningful for
/// `--event pretooluse` (see `hook_capture::process_pre_tool_use`), so only
/// that command line carries it; every other event's command stays the same.
pub(crate) fn hook_command(event_name: &str, event_flag: &str, codex: bool, compress_commands: bool) -> String {
    let agent = if codex { " --agent codex" } else { "" };
    let compress = if compress_commands && event_name == "PreToolUse" { " --compress" } else { "" };
    format!("{AGENTOPS_HOOK_COMMAND} --event {event_flag}{agent}{compress}")
}

/// Where a repo keeps its Codex hooks (H3). Codex loads it only once the
/// project is trusted in Codex.
pub(crate) const CODEX_HOOKS_PATH: &str = ".codex/hooks.json";

fn maybe_install_codex_hooks(path: &Path, agents: &[String], compress_commands: bool) -> Result<()> {
    let home = dirs::home_dir().context("no home directory")?;
    install_repo_codex_hooks(&path.join(CODEX_HOOKS_PATH), agents, compress_commands, &home).map(|_| ())
}

/// A repo's Codex hook suite, for `connect` and the guest connect alike:
/// installed into `hooks_path`, unless `home` has it at the user level
/// (`connect --global`) -- then a repo copy would make Codex run each hook
/// twice, so ours is removed from it instead. `true` when it installed.
pub(crate) fn install_repo_codex_hooks(hooks_path: &Path, agents: &[String], compress_commands: bool, home: &Path) -> Result<bool> {
    let codex_home = codex_home(home);
    if codex_user_hooks_installed(&codex_home) {
        drop_repo_codex_hooks(hooks_path, agents, &codex_home)?;
        return Ok(false);
    }
    install_codex_hooks_at(hooks_path, agents, compress_commands)?;
    Ok(agents.iter().any(|a| a == "codex"))
}

/// Removes AgentOps's handlers for each of `events` from a Claude Code
/// settings or Codex hooks file, if it exists; the user's own stay.
fn remove_agentops_hooks(file: &Path, events: &[(&str, &str, Option<u64>)]) -> Result<()> {
    if !file.exists() {
        return Ok(());
    }
    update_settings_json(file, |root| {
        for (event, _, _) in events {
            remove_claude_hook(root, event);
        }
    })
}

/// With AgentOps's Codex hooks at the user level (`connect --global`), a
/// repo's own copy would make Codex run each twice: remove ours from it
/// instead of installing. The verify gate's Stop hook isn't in the suite,
/// so it stays.
pub(crate) fn drop_repo_codex_hooks(hooks_path: &Path, agents: &[String], codex_home: &Path) -> Result<()> {
    if !agents.iter().any(|a| a == "codex") {
        return Ok(());
    }
    remove_agentops_hooks(hooks_path, CODEX_HOOKS)?;
    println!("  codex: the hook suite is installed for this user in {}, so {} doesn't get its own copy (Codex would run both).", codex_home.join("hooks.json").display(), hooks_path.display());
    Ok(())
}

/// Installs the agentops hooks for Codex into `hooks_path` (H3). Codex's
/// `hooks.json` has Claude Code's shape (event -> matcher group ->
/// handler), so `write_claude_hook` writes it and keeps the user's own
/// groups. The commands use the host-neutral event names and `--agent
/// codex`. Codex has no failure event: a failed Bash call fires
/// `PostToolUse` (gotcha 484565), so there is no `tool.failed` hook.
pub(crate) fn install_codex_hooks_at(hooks_path: &Path, agents: &[String], compress_commands: bool) -> Result<()> {
    if !agents.iter().any(|a| a == "codex") {
        return Ok(());
    }
    if let Some(parent) = hooks_path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    for (event_name, event_flag, timeout) in CODEX_HOOKS {
        write_claude_hook(hooks_path, event_name, &hook_command(event_name, event_flag, true, compress_commands), *timeout)?;
    }
    println!("  codex: installed the agentops hook suite at {} (SessionStart/UserPromptSubmit/PreToolUse/PostToolUse/SessionEnd/SubagentStart). Codex runs a project's hooks only once the project is trusted and the hooks are reviewed in `/hooks`. The hooks reach the server through this repo's `.context/agentops-remote.json`; Codex's MCP entry still needs `AGENTOPS_API_KEY` exported.", hooks_path.display());
    Ok(())
}

/// Read-modify-write of a Claude Code settings file (`settings.json`,
/// `settings.local.json`, the user's `~/.claude/settings.json`): `update`
/// changes the top-level object, every other key is kept. A file that
/// isn't a JSON object is an error and is left as it is: these files are
/// the person's own, and replacing one with `{}` would lose their settings.
fn update_settings_json(settings_path: &Path, update: impl FnOnce(&mut serde_json::Map<String, serde_json::Value>)) -> Result<()> {
    let mut root: serde_json::Value = if settings_path.exists() {
        let raw = std::fs::read_to_string(settings_path).with_context(|| format!("reading {}", settings_path.display()))?;
        if raw.trim().is_empty() {
            serde_json::json!({})
        } else {
            serde_json::from_str(&raw).with_context(|| format!("{} isn't valid JSON; fix or remove it (nothing was changed)", settings_path.display()))?
        }
    } else {
        serde_json::json!({})
    };
    let Some(obj) = root.as_object_mut() else { anyhow::bail!("{} isn't a JSON object; fix or remove it (nothing was changed)", settings_path.display()) };
    update(obj);
    if let Some(parent) = settings_path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(settings_path, serde_json::to_string_pretty(&root)? + "\n").with_context(|| format!("writing {}", settings_path.display()))
}

/// Sets (or, with `None`, removes) one variable in a project-level
/// `.claude/settings.json`'s `env`, which Claude Code passes to every hook
/// it runs. Every other key is kept.
fn set_claude_env(settings_path: &Path, key: &str, value: Option<&str>) -> Result<()> {
    if !settings_path.exists() && value.is_none() {
        return Ok(());
    }
    update_settings_json(settings_path, |root| {
        let env = root.entry("env").or_insert_with(|| serde_json::json!({}));
        if !env.is_object() {
            *env = serde_json::json!({});
        }
        let env = env.as_object_mut().expect("just normalized to an object above");
        match value {
            Some(v) => {
                env.insert(key.to_string(), serde_json::Value::String(v.to_string()));
            }
            None => {
                env.remove(key);
            }
        }
        if env.is_empty() {
            root.remove("env");
        }
    })
}

/// Merges (never overwrites) one hook entry into a project-level
/// `.claude/settings.json` — same read-modify-write-preserving-unrelated-
/// keys shape `write_json_mcp_entry` already established for `.mcp.json`-
/// style files, applied to the `hooks` object instead of `mcpServers`.
/// Project-level, not user-level like the MCP registration above: hooks are
/// inherently project-scoped (they fire per repo Claude Code is working
/// in), unlike a global MCP server entry. Called once per hook event
/// (`maybe_install_claude_hooks` loops it) — each call only ever touches
/// its own `event_name` key, leaving every other hook (ours or a user's own)
/// untouched.
fn write_claude_hook(settings_path: &Path, event_name: &str, command: &str, timeout_secs: Option<u64>) -> Result<()> {
    update_settings_json(settings_path, |root_obj| add_claude_hook(root_obj, event_name, command, timeout_secs))
}

fn add_claude_hook(root_obj: &mut serde_json::Map<String, serde_json::Value>, event_name: &str, command: &str, timeout_secs: Option<u64>) {
    let hooks = root_obj.entry("hooks").or_insert_with(|| serde_json::json!({}));
    if !hooks.is_object() {
        *hooks = serde_json::json!({});
    }
    // Claude Code's schema is event -> [matcher group] -> [handler]; this
    // once wrote a bare `{"command": ..}` object instead, which Claude Code
    // never ran. Drop any earlier agentops handler (either shape) and keep
    // every other group, then append ours (no matcher = every occurrence).
    let ours = |h: &serde_json::Value| h.get("command").and_then(|c| c.as_str()).is_some_and(|c| c.starts_with("agentops hook-capture"));
    let event = hooks.as_object_mut().expect("just normalized to an object above").entry(event_name).or_insert_with(|| serde_json::json!([]));
    let mut groups = match event.take() {
        serde_json::Value::Array(groups) => groups,
        legacy if ours(&legacy) => Vec::new(),
        other if other.is_null() => Vec::new(),
        other => vec![other],
    };
    for group in &mut groups {
        if let Some(handlers) = group.get_mut("hooks").and_then(|h| h.as_array_mut()) {
            handlers.retain(|h| !ours(h));
        }
    }
    groups.retain(|g| g.get("hooks").and_then(|h| h.as_array()).is_none_or(|h| !h.is_empty()));
    let mut handler = serde_json::json!({ "type": "command", "command": command });
    if let Some(secs) = timeout_secs {
        handler["timeout"] = serde_json::json!(secs);
    }
    groups.push(serde_json::json!({ "hooks": [handler] }));
    *event = serde_json::Value::Array(groups);
}

fn write_remote_marker(path: &Path, server_url: &str, connection_id: &str, api_key: &str) -> Result<()> {
    let marker_path = remote_marker_path(path);
    if let Some(parent) = marker_path.parent() {
        std::fs::create_dir_all(parent).context("creating .context/")?;
    }
    let marker = RemoteMcpMarker { server_url: server_url.to_string(), connection_id: connection_id.to_string(), api_key: api_key.to_string() };
    write_remote_marker_file(&marker_path, &serde_json::to_string_pretty(&marker)?)
}

#[derive(serde::Deserialize)]
struct RepoConnectionSummary {
    id: String,
    repo_url: String,
}

/// Auto-matches this checkout's `git remote get-url origin` against the
/// caller's tenant's connected repos (`GET /repos`) so the common case
/// needs no manual picking; falls back to an interactive list when there's
/// no match (a fresh clone under a different remote URL, a repo connected
/// via GitHub App rather than SSH, etc.).
/// `None` covers both "not a git repo" and "no `origin` remote configured"
/// -- indistinguishable from here, and both mean the same thing to the
/// caller (nothing to auto-match against).
fn git_remote_url(path: &Path) -> Option<String> {
    std::process::Command::new("git")
        .args(["remote", "get-url", "origin"])
        .current_dir(path)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
}

/// Registers a brand-new, remote-less repo as a local-only connection via
/// the `register_repo` MCP tool's `local_id` argument (see its doc comment
/// in `agentops-heavy-api::tenant_repo` for what this does server-side).
/// Goes through `/mcp` (JSON-RPC `tools/call`), the same endpoint every
/// other MCP client uses, rather than a bespoke REST endpoint -- `/mcp`
/// already accepts a personal API key via `require_tenant_auth`, so this
/// reuses that auth path instead of adding a new one just for the CLI.
/// The generated id becomes the connection's id (see `register_repo`'s
/// server-side handling of `local_id`), so the caller can use it directly
/// as `resolve_connection_id`'s return value without a second round trip.
///
/// Also passes `path`'s directory basename as `name` -- purely a hint the
/// server stores to later recognize this same repo if it gets a real
/// GitHub remote and gets connected through the web UI, so the two don't
/// end up as separate, duplicate connections (see the `name`-matching
/// support in `register_repo`/`connect_from_installation`). Best-effort
/// only: if the basename can't be read as valid UTF-8, `name` is simply
/// omitted rather than failing registration over it.
fn register_local_repo(path: &Path, server_url: &str, api_key: &str) -> Result<String> {
    let local_id = agentops_repo_access::store::new_local_repo_id();
    let name = path.file_name().and_then(|n| n.to_str());
    let message = mcp_client::call_tool(server_url, api_key, "register_repo", serde_json::json!({ "local_id": local_id, "name": name }))?;
    // register_repo reports a store failure only through its message text
    // (e.g. "failed to register local repo '...': ..."), never `isError`,
    // and the id returned here is about to be persisted to
    // .context/agentops-remote.json, so the text is checked too.
    if message.starts_with("failed to register") {
        anyhow::bail!("register_repo failed: {message}");
    }
    println!("{message}");
    Ok(local_id)
}

/// The caller's tenant's connections (`GET /repos`).
fn fetch_connections(server_url: &str, api_key: &str) -> Result<Vec<RepoConnectionSummary>> {
    let mut response = ureq::get(format!("{server_url}/repos"))
        .header("Authorization", &format!("Bearer {api_key}"))
        .config()
        .http_status_as_error(false)
        .build()
        .call()
        .context("calling GET /repos")?;
    let status = response.status();
    if status.as_u16() == 401 {
        anyhow::bail!("the server rejected this API key (401) — generate a fresh one from Settings -> API Keys in the web app");
    }
    if !status.is_success() {
        let body = response.body_mut().read_to_string().unwrap_or_default();
        anyhow::bail!("GET /repos returned {status}: {body}");
    }
    let body: serde_json::Value = response.body_mut().read_json().context("parsing GET /repos response")?;
    Ok(body.get("connections").and_then(|v| serde_json::from_value(v.clone()).ok()).unwrap_or_default())
}

/// `guest` (a repo other than AgentOps itself, see `guest_connect`): a
/// remote that matches no connection registers a memory-only connection
/// instead of asking or failing, since the server can't index it anyway.
fn resolve_connection_id(path: &Path, server_url: &str, api_key: &str, yes: bool, guest: bool) -> Result<String> {
    let connections = fetch_connections(server_url, api_key)?;
    let git_remote = git_remote_url(path);

    // A remote-less checkout can always self-register as local-only (see
    // the `git_remote.is_none()` branch below) even with zero existing
    // connections -- only bail early here for the "has a remote, nothing
    // to match against yet" case, where sending the caller to the web app
    // is the only real recovery.
    if connections.is_empty() && git_remote.is_some() && !guest {
        anyhow::bail!("no repos are connected to your organization yet — connect one from the web app first (Repositories -> Connect a repository), then run this again");
    }

    if let Some(remote) = &git_remote {
        if let Some(matched) = connections.iter().find(|c| &c.repo_url == remote) {
            println!("Matched this checkout's git remote ({remote}) to the connected repo {:?}.", matched.id);
            return Ok(matched.id.clone());
        }
        // Fallback: same owner/repo path, different host -- covers a
        // checkout's remote going through an SSH config alias
        // (`git@my-alias:owner/repo.git`) that isn't literally
        // `github.com`/`gitlab.com`/etc, which the exact-string match above
        // can never satisfy no matter how correct the remote actually is.
        if let Some(remote_path) = normalize_repo_path(remote) {
            if let Some(matched) = connections.iter().find(|c| normalize_repo_path(&c.repo_url).as_deref() == Some(remote_path.as_str())) {
                println!("Matched this checkout's git remote ({remote}) to the connected repo {:?} (via {remote_path}).", matched.id);
                return Ok(matched.id.clone());
            }
        }
    }

    // "No remote at all" and "remote present but unmatched" are different
    // situations needing different advice and different recovery -- a repo
    // with no remote is never going to auto-match no matter which directory
    // you're in, but unlike an unmatched remote (which usually just means
    // the wrong directory, or a repo nobody's registered from the web app
    // yet) it's always safe to self-register: `register_repo`'s `local_id`
    // path (see its doc comment) exists exactly for this case, so there's
    // no need to send the caller to the web app or bail under --yes either.
    if guest {
        println!("No connection matches this checkout: registering it memory-only (no indexing; notes, similarity and keyword/meaning recall work; no code is indexed, so memories aren't linked to code symbols).");
        return register_local_repo(path, server_url, api_key);
    }

    if git_remote.is_none() {
        if yes || dialoguer::Confirm::new().with_prompt("This checkout has no git remote — register it as a local-only repo for your account? (it won't be cloned or indexed server-side; your own CLI's scans/notes will still attach to it)").default(true).interact()? {
            return register_local_repo(path, server_url, api_key);
        }
        anyhow::bail!("this checkout has no git remote and wasn't registered — run again to register it, or point at a different local path");
    }

    if yes {
        anyhow::bail!("couldn't auto-match this checkout's git remote to a connected repo, and --yes was set — run again without --yes to pick one interactively");
    }

    println!("This checkout's git remote ({}) doesn't match any of your connected repos.", git_remote.as_deref().unwrap_or(""));

    if dialoguer::Confirm::new().with_prompt("Check a different local path instead?").default(false).interact()? {
        let path_str: String = dialoguer::Input::new().with_prompt("Path to check").interact_text()?;
        let other_path = Path::new(&path_str);
        match git_remote_url(other_path) {
            Some(remote) => match connections.iter().find(|c| c.repo_url == remote) {
                Some(matched) => {
                    println!("Matched {}'s git remote ({remote}) to the connected repo {:?}.", other_path.display(), matched.id);
                    return Ok(matched.id.clone());
                }
                None => println!("That path's remote ({remote}) doesn't match any connected repo either."),
            },
            None => println!("No git remote found at that path either."),
        }
    }

    let labels: Vec<String> = connections.iter().map(|c| format!("{} ({})", c.repo_url, c.id)).collect();
    let selected = dialoguer::Select::new().with_prompt("Which connected repo is this?").items(&labels).interact()?;
    Ok(connections[selected].id.clone())
}

/// `gh auth login`-style device-authorization flow: no browser required on
/// this machine (works over SSH on a headless server, the whole reason
/// this was chosen over a local-loopback redirect) -- prints a short code
/// and a link, the person approves on *any* device's browser, this polls
/// until it gets a real API key back. Field/status names match RFC 8628
/// (OAuth 2.0 Device Authorization Grant) directly.
fn device_flow_login(server_url: &str) -> Result<String> {
    let device_name = hook_capture::hostname().unwrap_or_else(|| "this device".to_string());

    let mut response = ureq::post(format!("{server_url}/auth/cli/device")).config().http_status_as_error(false).build().send_json(serde_json::json!({ "device_name": device_name })).context("calling POST /auth/cli/device")?;
    if !response.status().is_success() {
        let body = response.body_mut().read_to_string().unwrap_or_default();
        anyhow::bail!("POST /auth/cli/device returned {}: {body}", response.status());
    }
    let start: serde_json::Value = response.body_mut().read_json().context("parsing POST /auth/cli/device response")?;
    let device_code = start["device_code"].as_str().context("missing device_code in response")?.to_string();
    let verification_uri_complete = start["verification_uri_complete"].as_str().context("missing verification_uri_complete in response")?;
    let user_code = start["user_code"].as_str().context("missing user_code in response")?;
    let expires_in = start["expires_in"].as_u64().unwrap_or(900);
    let interval = start["interval"].as_u64().unwrap_or(5).max(1);

    println!("\nOpen this URL to authorize this device (code: {user_code}):\n  {verification_uri_complete}\n");
    if open::that(verification_uri_complete).is_err() {
        println!("(couldn't open a browser automatically — copy the URL above into one on any device)");
    }
    println!("Waiting for approval...");

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(expires_in);
    loop {
        if std::time::Instant::now() >= deadline {
            anyhow::bail!("device authorization expired before it was approved — run this again");
        }
        std::thread::sleep(std::time::Duration::from_secs(interval));

        let mut poll_response = ureq::post(format!("{server_url}/auth/cli/device/token")).config().http_status_as_error(false).build().send_json(serde_json::json!({ "device_code": device_code })).context("calling POST /auth/cli/device/token")?;
        if !poll_response.status().is_success() {
            let body = poll_response.body_mut().read_to_string().unwrap_or_default();
            anyhow::bail!("POST /auth/cli/device/token returned {}: {body}", poll_response.status());
        }
        let poll_body: serde_json::Value = poll_response.body_mut().read_json().context("parsing POST /auth/cli/device/token response")?;

        if let Some(api_key) = poll_body["api_key"].as_str() {
            println!("Authorized.");
            return Ok(api_key.to_string());
        }
        match poll_body["error"].as_str() {
            Some("authorization_pending") | None => continue,
            Some("access_denied") => anyhow::bail!("the request was denied in the browser"),
            Some("expired_token") => anyhow::bail!("device authorization expired before it was approved — run this again"),
            Some(other) => anyhow::bail!("unexpected response from POST /auth/cli/device/token: {other}"),
        }
    }
}

/// Sentinel dropped inside every AgentOps-managed global skill directory
/// (content is irrelevant, only its presence matters) -- distinguishes a
/// skill this tool created from one the user already had under the same
/// name, so a re-install only ever overwrites its own prior output, never
/// a user's unrelated skill that happens to share a name with one of
/// AgentOps's own.
const GLOBAL_SKILL_MARKER: &str = ".agentops-managed";

/// The ownership manifest in `~/.claude/agents/`: one agent file name per
/// line, the ones AgentOps installed. An agent is a single file, so it
/// can't hold a `GLOBAL_SKILL_MARKER` of its own. Same file name as the
/// skill marker, so installs made before the two were split still read.
const GLOBAL_AGENT_MANIFEST: &str = ".agentops-managed";

/// `agentops connect --global` -- installs skills, subagents and hooks and
/// registers the MCP server at the user level instead of into a specific
/// `--path`. No repo gets scanned or registered by this alone; that's a
/// separate, per-project step (`register_repo`/`scan_repo`, which an agent
/// can do itself from any directory once this has run once).
///
/// The prompt pack is rendered by the real `ruler apply` into a throwaway
/// tempdir (`render_prompt_pack`) -- the `@include`-expansion into a
/// fully-resolved `SKILL.md` happens there, not in this crate. Nothing
/// outside the tempdir is written until the person has seen the preview
/// and said yes: only then does a remote login mint an API key and the MCP
/// entry get written (gotcha 689979), and then the pack is installed.
#[allow(clippy::too_many_arguments)]
fn connect_global(agents: Vec<String>, access_mode: AccessModeArg, yes: bool, remote: Option<String>, api_key: Option<String>, device_login: bool, hooks: bool, compress_commands: bool, no_work_recall: bool) -> Result<()> {
    let agents = select_agents(agents, yes)?;
    if agents.is_empty() {
        println!("No agents selected — nothing to do.");
        return Ok(());
    }

    agentops_ruler_bridge::preflight_check_npx()?;

    let remote_url = match &remote {
        Some(url) => Some(url.trim().trim_end_matches('/').to_string()),
        None if yes => None,
        None => {
            let choice = dialoguer::Select::new()
                .with_prompt("Is agentops running on this machine, or on a separate server you'll connect to?")
                .items(&["This machine (local)", "A separate server (remote)"])
                .default(0)
                .interact()?;
            if choice == 1 {
                let url: String = dialoguer::Input::new().with_prompt("Server URL (e.g. http://192.168.1.10:3000 or https://agentops.example.com)").interact_text()?;
                Some(url.trim().trim_end_matches('/').to_string())
            } else {
                None
            }
        }
    };

    let temp = tempfile::tempdir().context("creating a scratch directory to render skills into")?;
    let rendered = render_prompt_pack(temp.path(), "", &agents);

    let home = dirs::home_dir().context("no home directory")?;
    let pack = GlobalPack {
        home: &home,
        codex_home: &codex_home(&home),
        rendered: temp.path(),
        claude: agents.iter().any(|a| a == "claude"),
        codex: agents.iter().any(|a| a == "codex"),
        hooks: hooks.then_some((compress_commands, no_work_recall)),
    };
    anyhow::ensure!(rendered || !pack.claude, "the prompt pack couldn't be rendered (see the WARNING above) -- nothing was installed");
    let replaced = pack.preview()?;
    for agent_id in &agents {
        if let Some(loc) = mcp_config_location(agent_id) {
            println!("  mcp    -> {}", loc.display());
        }
    }
    if remote_url.is_some() && api_key.is_none() {
        println!("  (a remote server login mints a personal API key for this device first)");
    }
    if !confirm_or_yes(yes, "Install these?") {
        println!("Nothing installed.");
        return Ok(());
    }

    match &remote_url {
        Some(server_url) => {
            let api_key = resolve_api_key_for_remote(server_url, api_key, yes, device_login)?;
            write_user_level_mcp_entries(&agents, None, Some((server_url, &api_key)));
        }
        None => {
            let access_mode_str = if matches!(access_mode, AccessModeArg::Full) { "full" } else { "advisor" };
            write_user_level_mcp_entries(&agents, Some(access_mode_str), None);
        }
    }
    pack.apply(&replaced)?;

    println!("\nGlobally connected: {}", agents.join(", "));
    for agent_id in &agents {
        match mcp_config_location(agent_id) {
            Some(loc) => println!("  {agent_id}: {} — restart {agent_id} to pick up the new MCP server.", loc.display()),
            None => println!("  {agent_id}: not a recognized agent id for user-level MCP registration — check its docs for how to register a stdio MCP server manually."),
        }
    }
    println!("\nNo repo has been scanned or registered yet -- from any directory, ask an agent to register_repo/scan_repo (or create a new project and do the same) once it's connected. `agentops connect --global --uninstall` removes this install.");

    Ok(())
}

/// `yes`, or the person's answer to `prompt` (default No). With no terminal
/// to ask on (a `!` command in Claude Code, a pipe) it says so instead of
/// reading the failed prompt as a "no".
fn confirm_or_yes(yes: bool, prompt: &str) -> bool {
    yes || dialoguer::Confirm::new().with_prompt(prompt).default(false).interact().unwrap_or_else(|e| {
        println!("Couldn't ask ({e}) -- re-run with --yes to go ahead without the prompt.");
        false
    })
}

/// Codex's user-level config directory: `$CODEX_HOME`, else `~/.codex`.
pub(crate) fn codex_home(home: &Path) -> PathBuf {
    std::env::var_os("CODEX_HOME").map(PathBuf::from).unwrap_or_else(|| home.join(".codex"))
}

/// Whether `codex_home`'s `hooks.json` holds AgentOps's hooks. Codex runs
/// every matching hook from every file -- the same command in the user and
/// the project file runs twice -- so a repo connect skips its own copy
/// when this is true.
pub(crate) fn codex_user_hooks_installed(codex_home: &Path) -> bool {
    std::fs::read_to_string(codex_home.join("hooks.json")).is_ok_and(|s| s.contains(AGENTOPS_HOOK_COMMAND))
}

/// Errors unless `path` is missing or holds a JSON object -- the check
/// `update_settings_json` makes, done up front so a preview never promises
/// hooks that a malformed file would then refuse half-way through.
fn ensure_settings_writable(path: &Path) -> Result<()> {
    if !path.exists() {
        return Ok(());
    }
    let raw = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    let value: serde_json::Value = serde_json::from_str(&raw).with_context(|| format!("{} isn't valid JSON -- fix it, or pass --no-hooks; nothing was installed", path.display()))?;
    anyhow::ensure!(value.is_object(), "{} isn't a JSON object -- fix it, or pass --no-hooks; nothing was installed", path.display());
    Ok(())
}

/// The prompt pack `render_prompt_pack` rendered into `rendered`, to be
/// installed at the user level for every repo: for Claude Code under
/// `home` the skills, the subagents the skills spawn (`plan-council-*`,
/// `vault-archivist`, ...) and, with `hooks` (`Some((compress_commands,
/// no_work_recall))`), the hook suite in `~/.claude/settings.json`; for
/// Codex the hook suite in `codex_home/hooks.json`. A guest connect writes
/// no pack into its repo, so without this the plan flow its hooks inject
/// names skills and agents that aren't there.
struct GlobalPack<'a> {
    home: &'a Path,
    codex_home: &'a Path,
    rendered: &'a Path,
    claude: bool,
    codex: bool,
    hooks: Option<(bool, bool)>,
}

impl GlobalPack<'_> {
    fn skills_dir(&self) -> PathBuf {
        self.home.join(".claude").join("skills")
    }

    fn agents_dir(&self) -> PathBuf {
        self.home.join(".claude").join("agents")
    }

    fn rendered_agents(&self) -> PathBuf {
        self.rendered.join(".claude").join("agents")
    }

    /// Prints everything `apply` will do and returns the agent files that
    /// exist but aren't AgentOps's: `apply` keeps each as a backup. Writes
    /// nothing, and fails here rather than in `apply` on a hook file it
    /// couldn't update.
    fn preview(&self) -> Result<Vec<String>> {
        let names = |dir: &Path| -> Vec<String> {
            let mut names: Vec<String> = std::fs::read_dir(dir).map(|it| it.filter_map(|e| e.ok()).map(|e| e.file_name().to_string_lossy().into_owned()).collect()).unwrap_or_default();
            names.sort();
            names
        };
        if self.hooks.is_some() {
            if self.claude {
                ensure_settings_writable(&self.home.join(".claude").join("settings.json"))?;
            }
            if self.codex {
                ensure_settings_writable(&self.codex_home.join("hooks.json"))?;
            }
        }
        let mut replaced = Vec::new();
        println!("\nWill write for every repo on this machine:");
        if self.claude {
            let rendered_skills = self.rendered.join(".claude").join("skills");
            let skills = names(&rendered_skills);
            anyhow::ensure!(!skills.is_empty(), "the Ruler render produced no skills in {} -- nothing was installed (see the `ruler apply` output above)", rendered_skills.display());
            let agent_files = names(&self.rendered_agents());
            let owned = agent_manifest_names(&self.agents_dir());
            replaced = agent_files.iter().filter(|f| self.agents_dir().join(f).exists() && !owned.contains(*f)).cloned().collect();
            println!("  skills -> {}: {}", self.skills_dir().display(), skills.join(", "));
            for s in skills.iter().filter(|s| self.skills_dir().join(s).exists() && !self.skills_dir().join(s).join(GLOBAL_SKILL_MARKER).exists()) {
                println!("    {s} exists and isn't AgentOps's: it will be left as it is (and not installed)");
            }
            println!("  agents -> {}: {}", self.agents_dir().display(), agent_files.join(", "));
            for f in &replaced {
                println!("    {f} exists and isn't AgentOps's: it will be kept as {}", free_backup_path(&self.agents_dir(), f).display());
            }
            if self.hooks.is_some() {
                println!("  hooks  -> {}: {}", self.home.join(".claude").join("settings.json").display(), CLAUDE_HOOKS.iter().map(|(name, _, _)| *name).collect::<Vec<_>>().join(", "));
            }
        } else {
            println!("  (no skills or agents: Claude Code's ~/.claude/ is the only global location AgentOps knows for them)");
        }
        if self.codex && self.hooks.is_some() {
            println!("  hooks  -> {}: {}", self.codex_home.join("hooks.json").display(), CODEX_HOOKS.iter().map(|(name, _, _)| *name).collect::<Vec<_>>().join(", "));
        }
        if self.hooks.is_some() && (self.claude || self.codex) {
            println!("    They do nothing in a folder that isn't connected to AgentOps.");
        }
        Ok(replaced)
    }

    /// Writes what `preview` printed. `replaced` is its return value.
    fn apply(&self, replaced: &[String]) -> Result<()> {
        if self.claude {
            let count = merge_global_skills(&self.rendered.join(".claude").join("skills"), &self.skills_dir())?;
            println!("Merged {count} skill(s) into {}", self.skills_dir().display());
            let count = merge_global_agents(&self.rendered_agents(), &self.agents_dir(), replaced)?;
            println!("Merged {count} agent(s) into {}", self.agents_dir().display());
        }
        let Some((compress_commands, no_work_recall)) = self.hooks else { return Ok(()) };
        if self.claude {
            install_claude_hooks_at(&self.home.join(".claude").join("settings.json"), &["claude".to_string()], compress_commands, no_work_recall)?;
        }
        if self.codex {
            install_codex_hooks_at(&self.codex_home.join("hooks.json"), &["codex".to_string()], compress_commands)?;
            println!("  Codex runs a hook once per file that holds it: reconnect repos connected for Codex before this (`agentops connect`) to drop their own copy.");
        }
        if compress_commands {
            println!("  Note: a repo connected without --compress-commands has a different PreToolUse hook, so both run there.");
        }
        println!("  Re-run `agentops connect --global` after upgrading the CLI to refresh these.");
        Ok(())
    }
}

/// `agentops connect --global --uninstall`: removes what `GlobalPack::apply`
/// installed -- skills carrying `GLOBAL_SKILL_MARKER`, the agents in the
/// manifest (restoring the exact backup it made of a user's own agent),
/// and AgentOps's handlers from the user-level Claude Code and Codex hook
/// files -- after listing it and asking `confirm`. The user-level MCP entry
/// stays: a repo connected with `--remote` reaches the server through it.
fn uninstall_global_pack(home: &Path, codex_home: &Path, confirm: impl FnOnce() -> bool) -> Result<()> {
    let skills_dir = home.join(".claude").join("skills");
    let skills: Vec<PathBuf> = std::fs::read_dir(&skills_dir).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.join(GLOBAL_SKILL_MARKER).exists()).collect();
    let agents_dir = home.join(".claude").join("agents");
    let owned = read_agent_manifest(&agents_dir);
    let hook_files: Vec<(PathBuf, &[(&str, &str, Option<u64>)])> = [(home.join(".claude").join("settings.json"), CLAUDE_HOOKS), (codex_home.join("hooks.json"), CODEX_HOOKS)]
        .into_iter()
        .filter(|(f, _)| std::fs::read_to_string(f).is_ok_and(|s| s.contains(AGENTOPS_HOOK_COMMAND)))
        .collect();
    if skills.is_empty() && owned.is_empty() && hook_files.is_empty() {
        println!("Nothing of AgentOps's is installed for this user.");
        return Ok(());
    }
    println!("Will remove:");
    for s in &skills {
        println!("  skill  {}", s.display());
    }
    for entry in &owned {
        match entry.backup.as_deref() {
            Some(backup) => println!("  agent  {} (your previous one comes back from {backup})", agents_dir.join(&entry.name).display()),
            None => println!("  agent  {}", agents_dir.join(&entry.name).display()),
        }
    }
    for (file, _) in &hook_files {
        println!("  hooks  AgentOps's entries in {}", file.display());
    }
    println!("The MCP entry stays: repos connected with --remote reach the server through it.");
    if !confirm() {
        println!("Nothing removed.");
        return Ok(());
    }
    for s in &skills {
        std::fs::remove_dir_all(s).with_context(|| format!("removing {}", s.display()))?;
    }
    for entry in &owned {
        let path = agents_dir.join(&entry.name);
        if path.exists() {
            std::fs::remove_file(&path).with_context(|| format!("removing {}", path.display()))?;
        }
        if let Some(backup) = entry.backup.as_deref().map(|b| agents_dir.join(b)).filter(|b| b.exists()) {
            std::fs::rename(&backup, &path).with_context(|| format!("restoring {}", backup.display()))?;
            println!("Restored your previous {}", entry.name);
        }
    }
    let _ = std::fs::remove_file(agents_dir.join(GLOBAL_AGENT_MANIFEST));
    for (file, events) in &hook_files {
        remove_agentops_hooks(file, events)?;
    }
    println!("Removed {} skill(s), {} agent(s) and AgentOps's user-level hooks.", skills.len(), owned.len());
    if hook_files.iter().any(|(f, _)| f.starts_with(codex_home)) {
        println!("Repos connected for Codex while these hooks were installed have no hooks of their own: run `agentops connect --agents codex` in each to put them back.");
    }
    Ok(())
}

/// One line of `GLOBAL_AGENT_MANIFEST`: an agent file AgentOps installed,
/// and the file it moved the user's own agent of that name to, if any.
struct AgentManifestEntry {
    name: String,
    backup: Option<String>,
}

/// The agents AgentOps installed in `agents_dir`. A line is `name<TAB>backup`
/// (backup empty when nothing was replaced). A line without a tab is from
/// an install that only ever backed up to `<name>.bak`.
fn read_agent_manifest(agents_dir: &Path) -> Vec<AgentManifestEntry> {
    std::fs::read_to_string(agents_dir.join(GLOBAL_AGENT_MANIFEST))
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.is_empty())
        .map(|line| match line.split_once('\t') {
            Some((name, backup)) => AgentManifestEntry { name: name.to_string(), backup: (!backup.is_empty()).then(|| backup.to_string()) },
            None => AgentManifestEntry { name: line.to_string(), backup: Some(format!("{line}.bak")).filter(|b| agents_dir.join(b).exists()) },
        })
        .collect()
}

fn agent_manifest_names(agents_dir: &Path) -> Vec<String> {
    read_agent_manifest(agents_dir).into_iter().map(|e| e.name).collect()
}

/// `first` if nothing is there yet, else `nth(n)` for the first n from 1
/// that's free: a new file or directory never lands on an earlier one.
pub(crate) fn first_free_path(first: PathBuf, nth: impl Fn(usize) -> PathBuf) -> PathBuf {
    if !first.exists() {
        return first;
    }
    (1..).map(nth).find(|p| !p.exists()).expect("an unused path")
}

/// `<name>.bak`, or `<name>.bak.N` for the first N that's free.
fn free_backup_path(dir: &Path, name: &str) -> PathBuf {
    first_free_path(dir.join(format!("{name}.bak")), |n| dir.join(format!("{name}.bak.{n}")))
}

/// Copies each `*.md` in `rendered_agents_dir` into `global_agents_dir` and
/// records it, with any backup, in the manifest. Each of `replaced` (a
/// user's own agent under the same name, as `GlobalPack::preview` found)
/// is moved to a free backup name first, never deleted.
fn merge_global_agents(rendered_agents_dir: &Path, global_agents_dir: &Path, replaced: &[String]) -> Result<usize> {
    if !rendered_agents_dir.is_dir() {
        return Ok(0);
    }
    std::fs::create_dir_all(global_agents_dir).with_context(|| format!("creating {}", global_agents_dir.display()))?;
    let mut owned = read_agent_manifest(global_agents_dir);
    let mut count = 0;
    for entry in std::fs::read_dir(rendered_agents_dir).context("reading rendered agents directory")? {
        let entry = entry?;
        if !entry.file_type()?.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        let dest = global_agents_dir.join(&name);
        let mut backup = None;
        if replaced.contains(&name) && dest.exists() {
            let path = free_backup_path(global_agents_dir, &name);
            std::fs::rename(&dest, &path).with_context(|| format!("backing up {} to {}", dest.display(), path.display()))?;
            println!("Kept your previous {name} as {}", path.display());
            backup = path.file_name().map(|f| f.to_string_lossy().into_owned());
        }
        std::fs::copy(entry.path(), &dest).with_context(|| format!("copying to {}", dest.display()))?;
        match owned.iter_mut().find(|e| e.name == name) {
            // The first backup is the user's own agent; keep pointing at it.
            Some(existing) => existing.backup = existing.backup.take().or(backup),
            None => owned.push(AgentManifestEntry { name, backup }),
        }
        count += 1;
    }
    let lines: String = owned.iter().map(|e| format!("{}\t{}\n", e.name, e.backup.as_deref().unwrap_or(""))).collect();
    std::fs::write(global_agents_dir.join(GLOBAL_AGENT_MANIFEST), lines).context("writing the agent ownership manifest")?;
    Ok(count)
}

/// Copies each top-level skill subdirectory from `rendered_skills_dir`
/// (this run's freshly-rendered output) into `global_skills_dir`, but only
/// when the destination either doesn't exist yet or already carries
/// `GLOBAL_SKILL_MARKER` from a prior AgentOps install -- a same-named
/// directory without that marker is a user's own skill, left untouched
/// (with a warning), never silently overwritten. Returns how many skills
/// were actually written.
fn merge_global_skills(rendered_skills_dir: &Path, global_skills_dir: &Path) -> Result<usize> {
    if !rendered_skills_dir.is_dir() {
        return Ok(0);
    }
    std::fs::create_dir_all(global_skills_dir).with_context(|| format!("creating {}", global_skills_dir.display()))?;

    let mut count = 0;
    for entry in std::fs::read_dir(rendered_skills_dir).context("reading rendered skills directory")? {
        let entry = entry?;
        if !entry.file_type()?.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let dest = global_skills_dir.join(&name);
        if dest.exists() && !dest.join(GLOBAL_SKILL_MARKER).exists() {
            println!("WARNING: skipping {} -- a skill with this name already exists globally and wasn't created by agentops. Remove it first if you want agentops's version instead.", dest.display());
            continue;
        }
        if dest.exists() {
            std::fs::remove_dir_all(&dest).with_context(|| format!("removing previous version of {}", dest.display()))?;
        }
        copy_dir_recursive(&entry.path(), &dest)?;
        std::fs::write(dest.join(GLOBAL_SKILL_MARKER), "").with_context(|| format!("writing ownership marker for {}", dest.display()))?;
        count += 1;
    }
    Ok(count)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    std::fs::create_dir_all(dst).with_context(|| format!("creating {}", dst.display()))?;
    for entry in std::fs::read_dir(src)? {
        let entry = entry?;
        let dest_path = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_recursive(&entry.path(), &dest_path)?;
        } else {
            std::fs::copy(entry.path(), &dest_path).with_context(|| format!("copying to {}", dest_path.display()))?;
        }
    }
    Ok(())
}

/// Shared by `connect_remote` and `connect_global`'s own `--remote` path --
/// extracted after a council review of this session's diff flagged the
/// identical 14-line block living in both functions, risking divergence on
/// any future auth-method addition.
fn resolve_api_key_for_remote(server_url: &str, api_key: Option<String>, yes: bool, device_login: bool) -> Result<String> {
    match api_key {
        Some(k) => Ok(k),
        None if device_login => device_flow_login(server_url),
        None if yes => anyhow::bail!("--remote requires --api-key or --device-login when --yes is set (nothing to prompt for non-interactively)"),
        None => {
            let choice = dialoguer::Select::new().with_prompt("How do you want to authenticate?").items(&["Log in via browser (recommended)", "Paste an already-generated API key"]).default(0).interact()?;
            if choice == 0 {
                device_flow_login(server_url)
            } else {
                println!("Generate a personal API key from Settings -> API Keys in the web app.");
                Ok(dialoguer::Password::new().with_prompt("API key").interact()?)
            }
        }
    }
}

/// `connect --remote` in a repo other than AgentOps (see `guest_connect`).
#[allow(clippy::too_many_arguments)]
fn connect_guest_cmd(path: &Path, server_url: &str, api_key: Option<String>, agents: &[String], yes: bool, device_login: bool, with_hooks: bool, compress_commands: bool, no_work_recall: bool, verify_gate: bool) -> Result<()> {
    let api_key = resolve_api_key_for_remote(server_url, api_key, yes, device_login)?;
    let home = dirs::home_dir().context("no home directory for the user-level MCP entry")?;
    let opts = guest_connect::GuestOptions { agents, with_hooks, compress_commands, no_work_recall, verify_gate, home: &home };
    let (connection_id, writes) = guest_connect::connect_guest(path, server_url, &api_key, &opts, || resolve_connection_id(path, server_url, &api_key, yes, true), |id| marker_connection_exists(server_url, &api_key, id))?;
    println!("\nConnected to {server_url} (repo: {connection_id}) as a guest: no tracked file was changed.");
    if !writes.excluded.is_empty() {
        println!("  added to .git/info/exclude (local, never committed): {}", writes.excluded.join(", "));
    }
    for p in &writes.in_repo {
        println!("  wrote {}", p.display());
    }
    for p in &writes.outside_repo {
        println!("  wrote {} (user-level MCP entry) — restart the tool to pick it up", p.display());
    }
    // A guest connect writes no prompt pack, so the plan flow its hooks
    // inject needs the user-level one.
    let claude = home.join(".claude");
    let has_global_pack = claude.join("skills").join("plan").join(GLOBAL_SKILL_MARKER).exists() && agent_manifest_names(&claude.join("agents")).iter().any(|a| a == "plan-council-member.md");
    if agents.iter().any(|a| a == "claude") && !has_global_pack {
        println!("\nSkills and agents aren't installed for this user, so plan mode's plan/audit-plan flow can't run here — run `agentops connect --global` once.");
    }
    Ok(())
}

/// Whether the marker's connection still exists: a local-only stub merged
/// into a GitHub App connection leaves the marker on a dead id (gotcha
/// 54243), and a reconnect must then resolve again rather than reuse it.
fn marker_connection_exists(server_url: &str, api_key: &str, connection_id: &str) -> Result<bool> {
    Ok(fetch_connections(server_url, api_key)?.iter().any(|c| c.id == connection_id))
}

fn connect_remote(path: &Path, server_url: &str, api_key: Option<String>, agents: &[String], yes: bool, device_login: bool) -> Result<()> {
    let api_key = resolve_api_key_for_remote(server_url, api_key, yes, device_login)?;

    // Reuse a connection this exact repo was already registered under,
    // rather than re-resolving (and, for the no-remote case, re-registering
    // with a brand-new random local_id) on every re-run -- resolve_connection_id
    // has no way to rediscover a prior local-only registration on its own
    // (there's no git remote URL to match against GET /repos), so without
    // this check a second `connect --remote` on the same local-only repo
    // would silently create a duplicate connection server-side each time.
    let connection_id = match read_remote_marker(path) {
        Some(marker) if marker.server_url == server_url && marker_connection_exists(server_url, &api_key, &marker.connection_id)? => marker.connection_id,
        _ => resolve_connection_id(path, server_url, &api_key, yes, false)?,
    };

    let agents_md_path = path.join("AGENTS.md");
    let agents_md_content = if agents_md_path.exists() {
        std::fs::read_to_string(&agents_md_path).context("reading existing AGENTS.md")?
    } else {
        let init_result = agentops_mcp::init_agents_md(path, None).context("writing AGENTS.md")?;
        println!("Wrote {}", init_result.agents_md_path.display());
        std::fs::read_to_string(&init_result.agents_md_path)?
    };

    // Unconditional, not just inside `init_agents_md`'s branch above:
    // `write_remote_marker` right below is about to put a live API key at
    // `.context/agentops-remote.json`, and the AGENTS.md-already-exists
    // branch (the common re-run case) never calls `init_agents_md` at all
    // -- would otherwise leave that credential un-gitignored on any repo
    // that's already been bootstrapped once. Idempotent, safe to call
    // whether or not `init_agents_md` already ran this same invocation.
    agentops_mcp::ensure_gitignore_entries(path).context("updating .gitignore")?;

    // Written before `distribute_via_ruler` runs -- that fn checks for
    // this marker to skip the stdio `.ruler/mcp.json` entry and re-apply
    // the remote native entries as its own last step, every time it runs
    // from here on (not just this one call). See its doc comment. Also
    // carries `api_key` so a later plain `agentops install` re-run can
    // re-embed the same key without re-prompting or re-doing device-login.
    write_remote_marker(path, server_url, &connection_id, &api_key)?;
    distribute_via_ruler(path, &agents_md_content, agents, "advisor");

    println!("\nConnected to {server_url} (repo: {connection_id}).");
    if agents.iter().any(|a| a == "codex") {
        println!("Codex CLI still needs `AGENTOPS_API_KEY` exported in your shell — its config format doesn't support embedding a literal key: export AGENTOPS_API_KEY={api_key}");
    }
    for agent_id in agents {
        match mcp_config_location(agent_id) {
            Some(loc) => println!("  {agent_id}: {} — restart {agent_id} to pick up the new MCP server.", loc.display()),
            None => println!("  {agent_id}: not a recognized agent id for a remote entry — check its docs for how to register a Streamable HTTP MCP server manually."),
        }
    }
    Ok(())
}

/// Writes/refreshes the `"agentops"` entry directly in each target agent's
/// own native MCP config file, deliberately bypassing Ruler for this one
/// entry: several vendors use a genuinely different remote-MCP schema
/// (Claude Code needs an explicit `"type":"http"`; Cursor and Windsurf don't;
/// Codex CLI uses a separate `bearer_token_env_var` key, not string
/// interpolation; Gemini CLI's header env-var substitution isn't confirmed
/// by its own docs) -- verified against each vendor's own current docs
/// individually where possible, matching this codebase's established
/// "verify empirically, don't assume" convention, rather than trusting a
/// single generic entry translated by a pinned, unverified-for-this-case
/// Ruler version to get every vendor right. Read-modify-write: any *other*
/// MCP server already configured in these files is preserved untouched. Any
/// agent id outside this table (Ruler-supported but with no known remote
/// schema here) is skipped with a note in `connect_remote`'s own
/// closing summary -- its prompt-pack distribution via Ruler still works,
/// just not an automatic remote MCP entry.
/// Each vendor's USER-level (not project-level) MCP config file, per each
/// one's own current docs (fetched directly, not assumed): Claude Code's
/// `claude mcp add --scope user` writes `~/.claude.json` (top-level
/// `mcpServers`, same shape as its project `.mcp.json`); Cursor's own docs
/// say "Create `~/.cursor/mcp.json` ... for tools available everywhere" —
/// same schema as project-level, and this is also where any *other*
/// user-scope Cursor MCP servers already live, so this must merge, never
/// overwrite; Codex CLI supports both `~/.codex/config.toml` (global) and
/// `.codex/config.toml` (project, "for trusted projects only" per its own
/// docs); Gemini CLI's `~/.gemini/settings.json` uses the identical
/// `mcpServers` shape as its project-level file, just a different path.
fn user_level_mcp_config_path(agent_id: &str) -> Option<PathBuf> {
    user_level_mcp_config_path_in(&dirs::home_dir()?, agent_id)
}

fn user_level_mcp_config_path_in(home: &Path, agent_id: &str) -> Option<PathBuf> {
    match agent_id {
        "claude" => Some(home.join(".claude.json")),
        "cursor" => Some(home.join(".cursor").join("mcp.json")),
        "codex" => Some(home.join(".codex").join("config.toml")),
        "gemini-cli" => Some(home.join(".gemini").join("settings.json")),
        // Windsurf's own docs (fetched directly, not assumed): the MCP
        // config opened via Cascade's "Configure" button is
        // `~/.codeium/windsurf/mcp_config.json` (macOS/Linux) or
        // `%USERPROFILE%\.codeium\windsurf\mcp_config.json` (Windows) --
        // `dirs::home_dir()` already resolves the right base on all three.
        // Not independently confirmed the way Claude Code/Cursor were
        // (no Windsurf install on hand to test against, same limitation
        // documented on the Gemini header-substitution gotcha) -- if a user
        // reports this path wrong, that gotcha's "verify empirically, don't
        // assume" method (a stub server, or just checking the file lands)
        // applies here too.
        "windsurf" => Some(home.join(".codeium").join("windsurf").join("mcp_config.json")),
        _ => None,
    }
}

/// Registers (or refreshes) the `"agentops"` MCP entry at each target
/// agent's USER-level config, for either local (`access_mode` set) or
/// remote (`remote_server_url` set — exactly one of the two is ever
/// `Some`) mode. User-level, not project-level, deliberately: Cursor
/// currently has an active regression where project-level `.cursor/mcp.json`
/// isn't read by its Customize UI at all (confirmed via multiple reports on
/// Cursor's own community forum, independently reproduced live-testing this
/// feature — not a hypothetical), and since `agentops-mcp-server`'s
/// identity doesn't vary per repo the way `AGENTS.md`/notes content does,
/// one registration per machine is simpler regardless of that bug. Trade-
/// off, accepted deliberately: this makes the registration global — the
/// most recent `agentops install`/`connect`/`connect --remote` run on any
/// repo on this machine determines what "agentops" points to for every
/// tool, for every project. A user managing two genuinely separate AgentOps
/// deployments on one machine would need to re-run `connect` when switching
/// between them.
///
/// Bypasses Ruler entirely (unlike `AGENTS.md`/skills distribution) since
/// each of the four vendors uses a genuinely different schema (Claude Code
/// needs an explicit `"type"`; Codex CLI uses a separate `bearer_token_env_
/// var` key, not string interpolation; Gemini CLI's header env-var
/// substitution isn't confirmed by its own docs) — verified against each
/// vendor's own current docs individually, matching this codebase's
/// established "verify empirically, don't assume" convention, rather than
/// trusting a single generic entry translated by a pinned Ruler version.
/// Read-modify-write throughout: any *other* MCP server already configured
/// in these files (e.g. a user's existing Context7/Linear entries) is
/// preserved untouched.
fn write_user_level_mcp_entries(agent_ids: &[String], access_mode: Option<&str>, remote: Option<(&str, &str)>) {
    match dirs::home_dir() {
        Some(home) => write_user_level_mcp_entries_in(&home, agent_ids, access_mode, remote),
        None => println!("WARNING: no home directory, so agentops's MCP entry wasn't registered"),
    }
}

/// `write_user_level_mcp_entries` under `home` (a test passes a temp dir).
fn write_user_level_mcp_entries_in(home: &Path, agent_ids: &[String], access_mode: Option<&str>, remote: Option<(&str, &str)>) {
    for agent_id in agent_ids {
        let Some(config_path) = user_level_mcp_config_path_in(home, agent_id) else { continue };
        let result = if agent_id == "codex" {
            let entry = match remote {
                Some((url, _api_key)) => codex_remote_entry(url),
                None => codex_local_entry(access_mode.expect("exactly one of access_mode/remote is always Some")),
            };
            write_codex_mcp_entry(&config_path, entry)
        } else {
            let entry = match remote {
                Some((url, api_key)) => json_remote_entry(agent_id, url, api_key),
                None => json_local_entry(access_mode.expect("exactly one of access_mode/remote is always Some")),
            };
            write_json_mcp_entry(&config_path, entry)
        };
        if let Err(e) = result {
            println!("WARNING: failed to write agentops's MCP entry to {}: {e}", config_path.display());
        }
    }
}

fn json_local_entry(access_mode: &str) -> serde_json::Value {
    serde_json::json!({ "type": "stdio", "command": "agentops-mcp-server", "env": { "AGENTOPS_ACCESS_MODE": access_mode } })
}

/// Embeds the real key literally rather than an env-var reference —
/// deliberate, not an oversight: this writes to USER-level config (see
/// `write_user_level_mcp_entries`'s doc comment), never git-tracked, so the
/// project-level-config-could-be-committed risk that ruled out embedding a
/// literal key in an earlier session no longer applies. Without this, every
/// single MCP request from these three tools (independently authenticated,
/// no session caching) would fail unless the user separately exported
/// `AGENTOPS_API_KEY` in whatever shell launches their coding tool — the
/// exact friction this whole feature exists to remove. Codex CLI is the one
/// exception (see `codex_remote_entry`): its schema only accepts a named env
/// var, not a literal token, so it keeps the export requirement.
fn json_remote_entry(agent_id: &str, server_url: &str, api_key: &str) -> serde_json::Value {
    let url = format!("{server_url}/mcp");
    let bearer = format!("Bearer {api_key}");
    match agent_id {
        "claude" => serde_json::json!({ "type": "http", "url": url, "headers": { "Authorization": bearer } }),
        "gemini-cli" => serde_json::json!({ "httpUrl": url, "headers": { "Authorization": bearer } }),
        _ => serde_json::json!({ "url": url, "headers": { "Authorization": bearer } }), // cursor
    }
}

/// Claude Code (`~/.claude.json`), Cursor (`~/.cursor/mcp.json`), and Gemini
/// CLI (`~/.gemini/settings.json`) all use the same `{"mcpServers": {...}}`
/// JSON shape — see `write_user_level_mcp_entries`'s doc comment.
fn write_json_mcp_entry(config_path: &Path, entry: serde_json::Value) -> Result<()> {
    let mut root: serde_json::Value = if config_path.exists() {
        serde_json::from_str(&std::fs::read_to_string(config_path).with_context(|| format!("reading {}", config_path.display()))?).unwrap_or_else(|_| serde_json::json!({}))
    } else {
        serde_json::json!({})
    };
    if !root.is_object() {
        root = serde_json::json!({});
    }
    let root_obj = root.as_object_mut().expect("just normalized to an object above");
    let servers = root_obj.entry("mcpServers").or_insert_with(|| serde_json::json!({}));
    if !servers.is_object() {
        *servers = serde_json::json!({});
    }
    servers.as_object_mut().expect("just normalized to an object above").insert("agentops".to_string(), entry);

    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(config_path, serde_json::to_string_pretty(&root)?).with_context(|| format!("writing {}", config_path.display()))
}

fn codex_local_entry(access_mode: &str) -> toml::value::Table {
    let mut entry = toml::value::Table::new();
    entry.insert("command".to_string(), toml::Value::String("agentops-mcp-server".to_string()));
    let mut env = toml::value::Table::new();
    env.insert("AGENTOPS_ACCESS_MODE".to_string(), toml::Value::String(access_mode.to_string()));
    entry.insert("env".to_string(), toml::Value::Table(env));
    entry
}

/// Codex CLI's `~/.codex/config.toml` reads the bearer token from a *named
/// env var* (`bearer_token_env_var`), not string interpolation inside
/// `url`/headers the way the other three do — see `write_user_level_mcp_
/// entries`'s doc comment.
fn codex_remote_entry(server_url: &str) -> toml::value::Table {
    let mut entry = toml::value::Table::new();
    entry.insert("url".to_string(), toml::Value::String(format!("{server_url}/mcp")));
    entry.insert("bearer_token_env_var".to_string(), toml::Value::String("AGENTOPS_API_KEY".to_string()));
    entry
}

fn write_codex_mcp_entry(config_path: &Path, entry: toml::value::Table) -> Result<()> {
    let mut root: toml::Value = if config_path.exists() {
        std::fs::read_to_string(config_path).with_context(|| format!("reading {}", config_path.display()))?.parse().unwrap_or_else(|_| toml::Value::Table(Default::default()))
    } else {
        toml::Value::Table(Default::default())
    };
    let table = root.as_table_mut().ok_or_else(|| anyhow::anyhow!("{} is not a TOML table at its root", config_path.display()))?;
    let mcp_servers = table.entry("mcp_servers".to_string()).or_insert_with(|| toml::Value::Table(Default::default()));
    let mcp_servers_table = mcp_servers.as_table_mut().ok_or_else(|| anyhow::anyhow!("mcp_servers is not a table in {}", config_path.display()))?;
    mcp_servers_table.insert("agentops".to_string(), toml::Value::Table(entry));

    if let Some(parent) = config_path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("creating {}", parent.display()))?;
    }
    std::fs::write(config_path, toml::to_string_pretty(&root)?).with_context(|| format!("writing {}", config_path.display()))
}

fn repos() -> Result<()> {
    let repos = agentops_manifest::list_scanned_repos()?;
    if repos.is_empty() {
        println!("No repos recorded yet — run `agentops install` in one first.");
        return Ok(());
    }
    for entry in &repos {
        println!("{}  (last scanned unix {})", entry.path, entry.last_scanned_at);
    }
    Ok(())
}

fn forget(path: &Path, all_except: bool) -> Result<()> {
    if all_except {
        let removed = agentops_manifest::forget_all_except(path)?;
        println!("Removed {removed} other repo(s) from ~/.agentops/manifest.json, kept {}.", path.display());
    } else {
        let removed = agentops_manifest::forget(path)?;
        if removed {
            println!("Removed {} from ~/.agentops/manifest.json.", path.display());
        } else {
            println!("{} was not recorded in ~/.agentops/manifest.json — nothing to remove.", path.display());
        }
    }
    Ok(())
}

fn open_store(path: &Path) -> Result<(Box<dyn GraphStore>, String)> {
    let store = agentops_mcp::open_store(path)?;
    let repo = agentops_mcp::repo_name(path);
    // "Has this repo ever been scanned" needs a backend-agnostic check now
    // that AGENTOPS_DATABASE_URL can select Postgres — a SQLite file's
    // existence (the old check) is meaningless there, since no such file
    // is ever created for that backend, which would make every command
    // using this helper always report "not scanned" under Postgres.
    if store.latest_scan(&repo)?.is_none() {
        anyhow::bail!("no scans recorded for this repo yet — run `agentops install --path {}` first", path.display());
    }
    Ok((store, repo))
}

fn status(path: &Path) -> Result<()> {
    let (store, repo) = open_store(path)?;
    println!("Graph store: {}", agentops_mcp::describe_backend(path));
    println!("  files:       {}", store.count_nodes(&repo, &[NodeKind::File])?);
    println!("  symbols:     {}", store.count_nodes(&repo, &[NodeKind::Symbol])?);
    println!("  gotchas:     {}", store.count_nodes(&repo, &[NodeKind::Gotcha])?);
    println!("  decisions:   {}", store.count_nodes(&repo, &[NodeKind::Decision])?);
    println!("  notes:       {}", store.count_nodes(&repo, &[NodeKind::Note])?);
    println!("  definitions: {}", store.count_nodes(&repo, &[NodeKind::Definition])?);

    // A repo scanned before this feature existed, or with zero
    // gotchas/decisions ever recorded, genuinely has no row yet — omit the
    // section rather than printing an empty one.
    if let Some(state) = store.get_repo_state(&repo)? {
        let names = |ids: &[i64]| -> Result<Vec<String>> {
            let mut out = Vec::with_capacity(ids.len());
            for &id in ids {
                if let Some(node) = store.get_node(&repo, id)? {
                    out.push(node.name.unwrap_or_else(|| "(untitled)".to_string()));
                }
            }
            Ok(out)
        };
        if !state.top_gotcha_ids.is_empty() {
            println!("  top gotchas:   {}", names(&state.top_gotcha_ids)?.join(", "));
        }
        if !state.top_decision_ids.is_empty() {
            println!("  top decisions: {}", names(&state.top_decision_ids)?.join(", "));
        }
    }
    Ok(())
}

fn docgen(path: &Path) -> Result<()> {
    let out_path = agentops_mcp::generate_docs(path)?;
    println!("Wrote {}", out_path.display());
    Ok(())
}

fn print_scan_summary(scan: &agentops_graph::ScanHistory) {
    println!("Scan #{} ({})", scan.id, scan.started_at);
    println!(
        "  Files: +{} ~{} -{}   Symbols: +{} ~{} -{}   Notes added: {}",
        scan.files_added, scan.files_changed, scan.files_removed, scan.symbols_added, scan.symbols_changed, scan.symbols_removed, scan.notes_added
    );
}

fn changelog(path: &Path, since: Option<i64>, limit: Option<usize>) -> Result<()> {
    let (store, repo) = open_store(path)?;
    let scans = store.list_scans(&repo)?; // already DESC-ordered

    // `--limit` with no `--since`: list recent scans' summaries, not one
    // scan's full diff — useful before drilling into a specific one.
    if since.is_none() {
        if let Some(limit) = limit {
            if scans.is_empty() {
                println!("No scans recorded yet for this repo.");
                return Ok(());
            }
            for scan in scans.iter().take(limit) {
                print_scan_summary(scan);
            }
            return Ok(());
        }
    }

    let scan = match since {
        Some(id) => scans.into_iter().find(|s| s.id == id).ok_or_else(|| anyhow::anyhow!("no scan #{id} found for this repo"))?,
        None => match scans.into_iter().next() {
            Some(latest) => latest,
            None => {
                println!("No scans recorded yet for this repo.");
                return Ok(());
            }
        },
    };
    print_scan_summary(&scan);

    let entries = store.scan_entries(scan.id)?;
    if entries.is_empty() {
        println!("  (no changes)");
    }
    for e in &entries {
        let label = match (&e.name, &e.path) {
            (Some(name), Some(path)) => format!("{name} ({path})"),
            (Some(name), None) => name.clone(),
            (None, Some(path)) => path.clone(),
            (None, None) => "<unknown>".to_string(),
        };
        println!("  {:?} {:?} {}", e.change, e.kind, label);
    }
    Ok(())
}

fn task_create(path: &Path, title: &str, description: Option<&str>, priority: Option<&str>, assignee: Option<&str>, session_id: Option<&str>) -> Result<()> {
    let (store, repo) = open_store(path)?;
    let id = store.create_task(agentops_graph::NewTask {
        repo,
        title: title.to_string(),
        description: description.map(String::from),
        status: agentops_graph::TaskStatus::Todo,
        priority: priority.map(String::from),
        assignee: assignee.map(String::from),
        external_source: None,
        external_id: None,
        session_id: session_id.map(String::from),
    })?;
    println!("Created task {id}: {title}");
    Ok(())
}

fn task_list(path: &Path) -> Result<()> {
    let (store, repo) = open_store(path)?;
    let tasks = store.list_tasks(&repo)?;
    if tasks.is_empty() {
        println!("No tasks recorded.");
        return Ok(());
    }
    for t in &tasks {
        println!("[{}] task {}: {}{}", t.status.as_db_str(), t.id, t.title, t.external_source.as_deref().map(|s| format!(" (synced from {s})")).unwrap_or_default());
    }
    Ok(())
}

fn task_update_status(path: &Path, id: i64, status: agentops_graph::TaskStatus) -> Result<()> {
    let (store, _repo) = open_store(path)?;
    store.update_task_status(id, status)?;
    println!("Task {id} moved to {}", status.as_db_str());
    Ok(())
}

fn task_activity(path: &Path, id: i64) -> Result<()> {
    let (store, repo) = open_store(path)?;
    let task = store.get_task(id)?.ok_or_else(|| anyhow::anyhow!("task {id} not found"))?;
    let Some(session_id) = &task.session_id else {
        println!("Task {id} ({}) has no session_id — nothing to correlate.", task.title);
        return Ok(());
    };
    let events = store.session_events(&repo, session_id)?;
    if events.is_empty() {
        println!("Task {id} ({}) has session_id '{session_id}' but no activity recorded under it yet.", task.title);
        return Ok(());
    }
    for e in &events {
        println!("[{}] {}: {}", e.created_at, e.tool_name, e.description);
    }
    Ok(())
}

fn usage_sync_command(path: &Path, claude_home: Option<&Path>, remote: Option<&str>, transcript: Option<&Path>) -> Result<()> {
    let (entries, files_scanned) = match transcript {
        Some(file) => usage::collect_usage_entries_for_file(file)?,
        None => usage::collect_usage_entries(path, claude_home)?,
    };
    let reports = usage_report::reports_for_sync(path, claude_home, transcript)?;
    if files_scanned == 0 {
        println!("No Claude Code session files found for {} — nothing to sync.", path.display());
        return Ok(());
    }
    if entries.is_empty() {
        println!("Scanned {files_scanned} session file(s) but found no usable usage data.");
        return Ok(());
    }

    // `--remote` explicitly given: same one-time device-login + connection
    // resolution `connect_remote` does, then persists the marker so a
    // later bare `usage sync` here needs no `--remote` again.
    if let Some(server_url) = remote {
        let api_key = device_flow_login(server_url)?;
        let connection_id = resolve_connection_id(path, server_url, &api_key, false, false)?;
        write_remote_marker(path, server_url, &connection_id, &api_key)?;
        let synced = usage::push_usage_remote(server_url, &connection_id, &api_key, &entries, &reports)?;
        println!("Scanned {files_scanned} session file(s), synced {synced} session/model usage row(s) to {server_url} (repo: {connection_id}).");
        return Ok(());
    }

    // A repo connected via `agentops connect --remote` has its real graph
    // store on that server, not this machine's `.context/graph.db` --
    // writing locally in that case would land in a store nothing ever
    // reads (the same "check the remote marker first" discipline as
    // gotchas/notes). Push there instead when the marker exists.
    if let Some(marker) = read_remote_marker(path) {
        let synced = usage::push_usage_remote(&marker.server_url, &marker.connection_id, &marker.api_key, &entries, &reports)?;
        println!("Scanned {files_scanned} session file(s), synced {synced} session/model usage row(s) to {} (repo: {}).", marker.server_url, marker.connection_id);
        return Ok(());
    }

    // Deliberately not this module's own `open_store` wrapper -- that one
    // gates on "has this repo ever been scanned", which doesn't apply here:
    // usage tracking is sourced entirely from local Claude Code JSONL
    // transcripts, independent of whether `agentops install`/`scan_repo`
    // has ever run against this repo.
    let store = agentops_mcp::open_store(path)?;
    let repo = agentops_mcp::repo_name(path);
    let sessions_synced = usage::write_usage_locally(store.as_ref(), &repo, &entries, &reports)?;
    println!("Scanned {files_scanned} session file(s), synced {sessions_synced} session/model usage row(s) for {repo}.");
    Ok(())
}

fn task_summarize(path: &Path, id: i64) -> Result<()> {
    let (store, repo) = open_store(path)?;
    let task = store.get_task(id)?.ok_or_else(|| anyhow::anyhow!("task {id} not found"))?;
    let Some(session_id) = &task.session_id else {
        anyhow::bail!("task {id} ({}) has no session_id — nothing to summarize", task.title);
    };
    let events = store.session_events(&repo, session_id)?;
    if events.is_empty() {
        anyhow::bail!("task {id} ({}) has session_id '{session_id}' but no activity recorded under it yet", task.title);
    }

    // Default tier, not cheap: explicit user request, output goes to
    // Linear/stdout for a human to read directly. Revised after a wrap-skill
    // council audit flagged the original cheap-tier choice as mis-scoped
    // (2026-09-28).
    let recorder = agentops_llm::UsageRecorder::default();
    let config = agentops_llm::AnthropicConfig::from_env()?.with_usage_sink(recorder.clone());
    let summarized = agentops_llm::summarize_task_activity(&config, &task.title, &events);
    recorder.persist(store.as_ref(), &repo);
    let summaries = summarized?;

    println!("Technical:\n{}\n", summaries.technical);
    println!("Non-technical:\n{}\n", summaries.non_technical);
    println!("Client-friendly:\n{}\n", summaries.client_friendly);

    if task.external_source.as_deref() == Some("linear") {
        if let Some(external_id) = &task.external_id {
            match agentops_linear::LinearConfig::from_env() {
                Ok(linear_config) => {
                    agentops_linear::post_comment(&linear_config, external_id, &format!("**Technical summary**\n\n{}", summaries.technical))?;
                    agentops_linear::post_comment(&linear_config, external_id, &format!("**Non-technical summary**\n\n{}", summaries.non_technical))?;
                    println!("Posted technical + non-technical summaries as comments on {external_id}.");
                }
                Err(e) => println!("Skipping Linear comment post ({e:#})."),
            }
        }
    }

    Ok(())
}

fn task_sync_linear(path: &Path, limit: u32, push: Option<i64>, status_name: Option<&str>) -> Result<()> {
    let (store, repo) = open_store(path)?;
    let config = agentops_linear::LinearConfig::from_env()?;

    // Push *before* pulling — a real bug caught live-testing this against
    // the AgentOps testing Linear project: pulling first calls
    // `upsert_external_task`, which overwrites the very local status
    // change `--push` was about to send, so the push would silently send
    // whatever Linear already had (a no-op) instead of the local change.
    // Pushing first means the local change reaches Linear before anything
    // local gets overwritten; the pull that follows then correctly reflects
    // it back, along with everything else that changed upstream.
    if let Some(task_id) = push {
        agentops_linear::sync_push(store.as_ref(), &config, task_id, status_name)?;
        println!("Pushed task {task_id}'s status to Linear.");
    }

    let synced = agentops_linear::pull_issues(store.as_ref(), &config, &repo, limit)?;
    println!("Pulled {synced} issue(s) from Linear.");
    Ok(())
}

fn note(path: &Path, kind: Option<NoteKindArg>, tags: &[String], with_embeddings: bool, title: &str, text: &str) -> Result<()> {
    let note_type = kind.map(|k| match k {
        NoteKindArg::Gotcha => agentops_notes::NoteType::Gotcha,
        NoteKindArg::Decision => agentops_notes::NoteType::Decision,
        NoteKindArg::Knowledge => agentops_notes::NoteType::Knowledge,
    });
    let result = agentops_mcp::add_note(path, title, text, note_type, tags, None, with_embeddings)?;
    let type_str = match result.note_type {
        agentops_notes::NoteType::Gotcha => "gotcha",
        agentops_notes::NoteType::Decision => "decision",
        agentops_notes::NoteType::Knowledge => "knowledge",
        agentops_notes::NoteType::Context => "context",
    };
    println!("Wrote {} ({type_str}, {} edge(s) to related symbols, {} reinforced).", result.file_path.display(), result.edges_written, result.edges_reinforced);
    Ok(())
}

fn link_similar(path: &Path, prune: bool) -> Result<()> {
    let store = agentops_mcp::open_store(path)?;
    print!("{}", agentops_mcp::link_similar_backfill(store.as_ref(), &agentops_mcp::repo_name(path), prune)?);
    Ok(())
}

fn ingest_notes(path: &Path, notes_dir: Option<&Path>, dry_run: bool, llm_classify: bool, llm_match: bool, min_name_len: usize, with_embeddings: bool) -> Result<()> {
    let resolved_notes_dir = agentops_notes::resolve_notes_path(path, notes_dir);

    // Cheap tier: both the classifier and matcher here are automated,
    // best-effort adapters (ambiguous-case fallback and candidate re-ranking),
    // not the opt-in/interactive `explain_symbol` path.
    let recorder = agentops_llm::UsageRecorder::default();
    let llm_config = if llm_classify || llm_match { Some(agentops_llm::AnthropicConfig::from_env_cheap()?.with_usage_sink(recorder.clone())) } else { None };

    let heuristic_classifier = agentops_notes::HeuristicClassifier;
    let llm_classifier = llm_config.as_ref().map(|config| agentops_llm::LlmAssistedClassifier { config });
    let classifier: &dyn agentops_notes::NoteClassifier = match (&llm_classifier, llm_classify) {
        (Some(c), true) => c,
        _ => &heuristic_classifier,
    };

    let cheap_matcher = agentops_notes::WordBoundaryMatcher { min_name_len };
    let llm_matcher = llm_config.as_ref().map(|config| agentops_llm::LlmAssistedMatcher { config, min_name_len });
    let matcher: &dyn agentops_notes::SymbolMatcher = match (&llm_matcher, llm_match) {
        (Some(m), true) => m,
        _ => &cheap_matcher,
    };

    if dry_run {
        let (store, repo) = open_store(path)?;
        let notes = agentops_notes::walk_vault(&resolved_notes_dir, classifier)?;
        println!("Found {} note(s) under {}", notes.len(), resolved_notes_dir.display());
        for note in &notes {
            let matched_ids = matcher.match_symbols(store.as_ref(), &repo, &format!("{}\n{}", note.title, note.body))?;
            let names: Vec<String> = matched_ids.iter().filter_map(|&id| store.get_node(&repo, id).ok().flatten().and_then(|n| n.name)).collect();
            println!("[{:?}] {} -> {}", note.note_type, note.title, if names.is_empty() { "(no match)".to_string() } else { names.join(", ") });
        }
        // Real API calls were still made (and paid for) in a dry run --
        // only the notes themselves aren't written.
        recorder.persist(store.as_ref(), &repo);
        println!("\n(dry run — nothing written; drop --dry-run to ingest for real)");
        return Ok(());
    }

    let ingested = agentops_mcp::ingest_notes_dir(path, notes_dir, classifier, matcher, with_embeddings);
    if !recorder.records().is_empty() {
        let (store, repo) = open_store(path)?;
        recorder.persist(store.as_ref(), &repo);
    }
    let summary = ingested?;
    println!("Ingested {} of {} note(s) from {}, wrote {} edge(s), reinforced {}.", summary.notes_written, summary.notes_seen, resolved_notes_dir.display(), summary.edges_written, summary.edges_reinforced);
    Ok(())
}

fn search(path: &Path, top_k: usize, kind: Option<SearchKindArg>, hybrid: bool, graph_expand: bool, query: &str) -> Result<()> {
    use agentops_embeddings::Embedder;

    let (store, repo) = open_store(path)?;
    let kind = kind.map(NodeKind::from);

    if hybrid {
        let hits = agentops_retrieval::search_hybrid(store.as_ref(), &agentops_embeddings::LocalEmbedder, &repo, query, top_k, kind, graph_expand, None)?;
        if hits.is_empty() {
            println!("No matches.");
            return Ok(());
        }
        for h in &hits {
            let signals = [h.dense_rank.map(|_| "dense"), h.lexical_rank.map(|_| "lexical"), h.exact_rank.map(|_| "exact")].into_iter().flatten().collect::<Vec<_>>().join("+");
            let graph = h.graph_score.filter(|s| *s > 0.0).map(|s| format!(", graph {s:.4}")).unwrap_or_default();
            println!("{:?} {} (score {:.4}, signals: {signals}{graph}){}", h.node.kind, h.node.name.as_deref().unwrap_or("(untitled)"), h.fused_score, h.node.path.as_deref().map(|p| format!(" — {p}")).unwrap_or_default());
        }
        return Ok(());
    }

    let embedding = agentops_embeddings::LocalEmbedder.embed(query)?;
    let hits = store.search_similar(&repo, &embedding, top_k, kind)?;

    if hits.is_empty() {
        println!("No matches (nothing embedded yet, or nothing close enough — see install/note/ingest-notes's --with-embeddings flag).");
        return Ok(());
    }
    for (node, distance) in &hits {
        println!("{:?} {} (distance {distance:.4}){}", node.kind, node.name.as_deref().unwrap_or("(untitled)"), node.path.as_deref().map(|p| format!(" — {p}")).unwrap_or_default());
    }
    Ok(())
}

fn explain(path: &Path, symbol: &str, file: Option<&Path>) -> Result<()> {
    let (store, repo) = open_store(path)?;
    let symbol_id = agentops_llm::find_symbol_by_name(store.as_ref(), &repo, symbol, file)?;
    let recorder = agentops_llm::UsageRecorder::default();
    let config = agentops_llm::AnthropicConfig::from_env()?.with_usage_sink(recorder.clone());
    let explained = agentops_llm::explain_symbol(store.as_ref(), &config, &repo, symbol_id);
    recorder.persist(store.as_ref(), &repo);
    let definition_id = explained?;
    let definition = store.get_node(&repo, definition_id)?.context("definition node vanished immediately after being written")?;

    println!("Definition #{definition_id} for {symbol} (symbol #{symbol_id}):\n");
    println!("{}", definition.content.as_deref().unwrap_or(""));
    Ok(())
}

/// Docbrain's full 3-step discovery order: (1) registry metadata, (2)
/// GitHub search — both run via the shared `agentops_mcp::sync_docs` (also
/// used by the Linear webhook auto-kickoff dispatch path, which has no
/// terminal to prompt against) — then (3) ask the user, implemented here
/// since step 3 is inherently an interactive CLI concern. Single-tenant
/// this pass (`docbrain-graph` dropped `TenantContext`), so no `--org` flag
/// or visibility plumbing.
fn sync_docs(path: &Path, db: Option<&Path>, no_interactive: bool) -> Result<()> {
    let shared = agentops_mcp::sync_docs(path, db).context("running shared registry/GitHub discovery")?;

    println!("{} already known, {} discovered (registry/GitHub), {} unresolved after automatic discovery.", shared.already_known, shared.discovered, shared.unresolved.len());

    let mut asked = 0u32;
    let mut still_unresolved = Vec::new();
    if !shared.unresolved.is_empty() {
        let store = docbrain_graph::SqliteDocbrainStore::open(&db.map(Path::to_path_buf).unwrap_or_else(docbrain_mcp::default_db_path)).context("opening docbrain store")?;
        for name in &shared.unresolved {
            // Step 3: ask the user, interactively, right now — rather than
            // just printing a list to act on later. `interact_text()`
            // requires a real TTY (dialoguer reads raw terminal input, not
            // just redirected stdin); in a non-interactive context (CI,
            // piped input) it errors, and `.unwrap_or_default()` treats
            // that the same as "left blank" — a safe no-op, not a crash.
            if !no_interactive {
                let prompt = format!("'{name}' not found via registry or GitHub search. Enter a docs URL (blank to skip)");
                let answer: String = dialoguer::Input::new().with_prompt(prompt).allow_empty(true).interact_text().unwrap_or_default();
                if !answer.trim().is_empty() {
                    use docbrain_graph::DocbrainStore;
                    store.add_library(name, name, None, None, Some(answer.trim()))?;
                    println!("  registered (user-provided): {name} -> {}", answer.trim());
                    asked += 1;
                    continue;
                }
            }
            still_unresolved.push(name.clone());
        }
    }

    if asked > 0 {
        println!("{asked} registered from user input.");
    }
    if !still_unresolved.is_empty() {
        println!("Not found via any discovery step, and not provided manually:");
        for name in &still_unresolved {
            println!("  - {name}");
        }
    }

    Ok(())
}

fn api_key_generate() -> Result<()> {
    let (raw, hash) = agentops_security::api_key::generate_api_key()?;
    println!("Raw key (give this to whoever authenticates with it — shown once, not stored anywhere):");
    println!("  {raw}");
    println!();
    println!("Hash (configure this on the server — AGENTOPS_API_KEY_HASH or DOCBRAIN_API_KEY_HASH):");
    println!("  {hash}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// SPM2 2.3: `route` takes `--task` or `--plan`, and `--phase`,
    /// `--base` and `--merge` only with `--plan`.
    #[test]
    fn route_takes_a_task_or_a_plan_and_the_plan_flags_need_plan() {
        let parse = |args: &[&str]| Cli::try_parse_from([&["agentops", "route"], args].concat());
        for ok in [&["--task", "t"][..], &["--plan", "1"], &["--plan", "1", "--phase", "4", "--base", "main"], &["--plan", "1", "--merge", "4"]] {
            assert!(parse(ok).is_ok(), "{ok:?}");
        }
        for bad in [&[][..], &["--phase", "4", "--task", "t"], &["--merge", "4", "--task", "t"], &["--base", "main", "--task", "t"], &["--plan", "1", "--phase", "4", "--merge", "4"]] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        let Command::Route { task, plan, merge, .. } = parse(&["--plan", "1", "--merge", "4"]).unwrap().command else { panic!("route") };
        assert_eq!((task, plan, merge), (None, Some(1), Some(4)));
    }

    #[test]
    fn user_level_mcp_config_path_resolves_each_known_agent_and_none_for_unknown() {
        assert!(user_level_mcp_config_path("claude").unwrap().ends_with(".claude.json"));
        assert!(user_level_mcp_config_path("cursor").unwrap().ends_with(".cursor/mcp.json"));
        assert!(user_level_mcp_config_path("codex").unwrap().ends_with(".codex/config.toml"));
        assert!(user_level_mcp_config_path("gemini-cli").unwrap().ends_with(".gemini/settings.json"));
        assert!(user_level_mcp_config_path("windsurf").unwrap().ends_with(".codeium/windsurf/mcp_config.json"));
        assert!(user_level_mcp_config_path("some-other-ruler-agent").is_none());
    }

    /// The whole reason this write path exists: Cursor's `~/.cursor/mcp.json`
    /// already holds a user's *other* MCP servers (Context7, Linear, etc.)
    /// before agentops ever touches it -- overwriting the file instead of
    /// merging into it would silently disconnect those.
    #[test]
    fn write_json_mcp_entry_merges_into_an_existing_file_without_clobbering_other_servers() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("mcp.json");
        std::fs::write(&config_path, r#"{"mcpServers":{"linear":{"command":"linear-mcp"}},"otherTopLevelSetting":true}"#).unwrap();

        write_json_mcp_entry(&config_path, json_local_entry("advisor")).unwrap();

        let raw = std::fs::read_to_string(&config_path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["mcpServers"]["linear"]["command"], "linear-mcp", "a pre-existing, unrelated MCP server must survive: {parsed}");
        assert_eq!(parsed["otherTopLevelSetting"], true, "unrelated top-level settings must survive: {parsed}");
        assert_eq!(parsed["mcpServers"]["agentops"]["command"], "agentops-mcp-server");
        assert_eq!(parsed["mcpServers"]["agentops"]["env"]["AGENTOPS_ACCESS_MODE"], "advisor");
    }

    #[test]
    fn a_candidate_id_is_rewritten_through_the_id_map_or_dropped() {
        let map: std::collections::HashMap<i64, i64> = [(3, 30), (7, 5), (9, 90)].into_iter().collect();
        assert_eq!(remap_candidate("m3-7", &map).map(|c| c.id).as_deref(), Some("m5-30"), "a merge pair stays sorted");
        assert_eq!(remap_candidate("d3-7-9", &map).map(|c| c.id).as_deref(), Some("d5-30-90"));
        assert_eq!(remap_candidate("m3-4", &map), None, "an unmapped source drops the verdict");
    }

    /// The test Postgres, or `None` to skip: only when no URL is configured
    /// at all (a laptop run). With `AGENTOPS_TEST_DATABASE_URL` set, as on
    /// the CI server, a failed connection fails the test instead of
    /// skipping it silently (gotchas 54237, 54247).
    fn test_postgres() -> Option<(String, agentops_graph_pg::PostgresGraphStore)> {
        let Ok(url) = std::env::var("AGENTOPS_TEST_DATABASE_URL") else {
            eprintln!("SKIPPING: AGENTOPS_TEST_DATABASE_URL is unset");
            return None;
        };
        let store = agentops_graph_pg::PostgresGraphStore::connect(&url).unwrap_or_else(|e| panic!("AGENTOPS_TEST_DATABASE_URL is set but Postgres is unreachable: {e:#}"));
        Some((url, store))
    }

    #[test]
    fn migrate_graph_copies_class_scope_claims_proposals_and_verdicts_and_skips_unmapped_ids() {
        use agentops_graph::{GraphStore, MemoryClass, NewNode, NodeKind};
        let Some((url, dst)) = test_postgres() else { return };
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.db");
        let src = agentops_graph::SqliteGraphStore::open(&db).unwrap();
        let repo = format!("mig-m5-{}", std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos());
        let node = |name: &str| src.add_node(NewNode { kind: NodeKind::Gotcha, repo: repo.clone(), path: Some(format!("vault:{name}")), name: Some(name.into()), container: None, start_line: None, end_line: None, content: Some(name.into()) }).unwrap();
        let (a, b, c) = (node("a"), node("b"), node("c"));
        src.set_memory_class(&repo, a, MemoryClass::Temporal, Some("2026-12-31")).unwrap();
        src.set_memory_scope(&repo, b, Some(&["build-box".to_string()])).unwrap();
        let written_by = agentops_graph::Provenance { agent: Some("claude-code".into()), session: Some("s1".into()), origin: Some(agentops_graph::Origin::Agent) };
        src.set_provenance(&repo, a, &written_by).unwrap();
        src.claim_shown(&repo, "s1", "main#0", &[a, b], "prompt_seed").unwrap();
        src.claim_shown(&repo, "s1", "main#0", &[999_999], "file_cue").unwrap();
        let digest = agentops_mcp::proposals::sources_digest(&src, &repo, &[a, b]).unwrap();
        src.record_proposal(&repo, c, &[a, b], &digest).unwrap();
        src.set_proposal_state(&repo, c, "rejected").unwrap();
        src.record_not_worth(&repo, &format!("m{}-{}", a.min(b), a.max(b)), &digest).unwrap();
        src.record_not_worth(&repo, &format!("d{a}-{c}"), "stale").unwrap();
        src.record_not_worth(&repo, &format!("m{a}-999999"), "d2").unwrap();
        let guide = src.add_node(NewNode { kind: NodeKind::ToolOutput, repo: repo.clone(), path: Some("handoff:s1".into()), name: Some("handoff".into()), container: None, start_line: None, end_line: None, content: Some("guide".into()) }).unwrap();
        let handoff = |receipt_id: i64| agentops_graph::Handoff { receipt_id, from_session: "s1".into(), from_agent: "claude-code".into(), to_agent: "codex".into(), to_session: None, content_hash: "h".into(), reason: Some("quota".into()), llm_fields: true, created_at: String::new(), cancelled: false, expired: false, trigger: Default::default() };
        src.record_handoff(&repo, &agentops_graph::Handoff { trigger: agentops_graph::HandoffTrigger::Quota, ..handoff(guide) }).unwrap();
        src.set_repo_lifecycle(&repo, agentops_graph::RepoLifecycle::Archived, Some("contract ended")).unwrap();
        let snippet_use = agentops_graph::SnippetUse { name: "sql-claim".into(), last_saved_at: Some("2020-01-01 00:00:00".into()), installed_from_repo: Some("job-hunter".into()), ..Default::default() };
        src.restore_snippet_use(&repo, &snippet_use).unwrap();
        src.set_review_state(&repo, &agentops_graph::ReviewState { fingerprint: "fp".into(), category: "gotcha".into(), state: "dismissed".into(), reason: Some("fine here".into()), updated_at: None }).unwrap();
        src.set_created_at(&repo, a, Some("2020-01-01 00:00:00")).unwrap();
        src.set_created_at(&repo, b, None).unwrap();
        src.bind_handoff(&repo, guide, "s2").unwrap();
        src.record_handoff(&repo, &agentops_graph::Handoff { from_session: "s3".into(), ..handoff(999_999) }).unwrap();
        let lapsed = src.add_node(NewNode { kind: NodeKind::ToolOutput, repo: repo.clone(), path: Some("handoff:s4".into()), name: Some("handoff".into()), container: None, start_line: None, end_line: None, content: Some("old guide".into()) }).unwrap();
        src.record_handoff(&repo, &agentops_graph::Handoff { from_session: "s4".into(), created_at: "2020-01-01 00:00:00".into(), ..handoff(lapsed) }).unwrap();
        let milestone = agentops_graph::NewMilestone { title: "M1".into(), goal: String::new(), phases: vec![agentops_graph::NewPhase { title: "p".into(), contract: "{}".into() }] };
        let plan_id = src.create_plan(&repo, "Plan", "", &[], Some("s1"), &[milestone]).unwrap();
        let m1 = src.plans(&repo, Some(plan_id)).unwrap()[0].milestones[0].id;
        src.approve_milestones(&repo, plan_id, &[(m1, 1)], "me", Some("s1")).unwrap();
        src.link_plan(&repo, plan_id, a, "decision").unwrap();
        src.link_plan(&repo, plan_id, 999_999, "decision").unwrap();
        drop(src);

        for _ in 0..2 {
            migrate_graph(&db, &url, &repo, true).unwrap();
        }
        let by_name = |name: &str| dst.all_nodes(&repo).unwrap().into_iter().find(|n| n.name.as_deref() == Some(name)).unwrap();
        let (na, nb, nc) = (by_name("a"), by_name("b"), by_name("c"));
        assert_eq!(dst.all_nodes(&repo).unwrap().len(), 5, "wipe then copy twice: no duplicates");
        let node_at = |path: &str| dst.all_nodes(&repo).unwrap().into_iter().find(|n| n.path.as_deref() == Some(path)).unwrap().id;
        let handoffs = dst.handoffs(&repo, None).unwrap();
        assert_eq!(
            handoffs.iter().map(|h| (h.receipt_id, h.to_session.as_deref(), h.llm_fields, h.expired)).collect::<Vec<_>>(),
            vec![(node_at("handoff:s4"), None, true, true), (node_at("handoff:s1"), Some("s2"), true, false)],
            "remapped, still bound, an old one still expired; the unmapped one skipped"
        );
        assert_eq!(handoffs.iter().map(|h| h.trigger).collect::<Vec<_>>(), vec![agentops_graph::HandoffTrigger::Manual, agentops_graph::HandoffTrigger::Quota], "the trigger is copied");
        let plans = dst.plans(&repo, None).unwrap();
        assert_eq!(plans.len(), 1, "copied once: {plans:?}");
        let m = &plans[0].milestones[0];
        assert_eq!((m.approved(), m.approved_by.as_deref(), m.phases.len()), (true, Some("me"), 1), "the approval and phases travel");
        assert_eq!(plans[0].links, vec![agentops_graph::PlanLink { node_id: na.id, relation: "decision".into() }], "the link remapped, the unmapped one dropped");
        let lifecycle = dst.repo_lifecycle(&repo).unwrap().unwrap();
        assert_eq!((lifecycle.state, lifecycle.reason.as_deref()), (agentops_graph::RepoLifecycle::Archived, Some("contract ended")), "the lifecycle is copied");
        let created = dst.created_at(&repo, &[na.id, nb.id]).unwrap();
        assert!(created[&na.id].starts_with("2020-01-01 00:00:00"), "a known creation time is copied as it was: {created:?}");
        assert!(!created.contains_key(&nb.id), "an unknown one stays unknown, not the copy's time");
        let reviews = dst.review_states(&repo).unwrap();
        assert_eq!(reviews.iter().map(|r| (r.fingerprint.as_str(), r.category.as_str(), r.state.as_str(), r.reason.as_deref())).collect::<Vec<_>>(), vec![("fp", "gotcha", "dismissed", Some("fine here"))], "review reactions are copied");
        let copied = dst.snippet_uses(&repo).unwrap();
        assert_eq!(copied.len(), 1, "{copied:?}");
        assert!(copied[0].last_saved_at.as_deref().unwrap().starts_with("2020-01-01 00:00:00") && copied[0].installed_from_repo.as_deref() == Some("job-hunter"), "snippet use dates are copied as they were: {copied:?}");
        assert_eq!((na.memory_class, na.class_until.as_deref()), (MemoryClass::Temporal, Some("2026-12-31")));
        assert_eq!(nb.applies_to, Some(vec!["build-box".to_string()]));
        assert_eq!((&na.provenance, &nb.provenance), (&written_by, &agentops_graph::Provenance::default()));
        let shown: Vec<i64> = dst.recall_shown_rows(&repo, None, None).unwrap().into_iter().map(|r| r.node_id).collect();
        assert_eq!(shown.len(), 2, "the unmapped claim is skipped: {shown:?}");
        assert!(shown.contains(&na.id) && shown.contains(&nb.id));
        let proposals = dst.proposals(&repo).unwrap();
        assert_eq!((proposals.len(), proposals[0].proposal_id, proposals[0].state.as_str()), (1, nc.id, "rejected"));
        let verdicts = dst.not_worth(&repo).unwrap();
        let pair = format!("m{}-{}", na.id.min(nb.id), na.id.max(nb.id));
        let mut ids: Vec<&str> = verdicts.iter().map(|(id, _)| id.as_str()).collect();
        ids.sort();
        let distill = format!("d{}-{}", na.id.min(nc.id), na.id.max(nc.id));
        let mut want = vec![pair.as_str(), distill.as_str()];
        want.sort();
        assert_eq!(ids, want, "rewritten ids; the unmapped verdict skipped");
        assert!(verdicts.iter().any(|(id, d)| *id == distill && d == "stale"), "a stale digest is copied as it is");
        // What the verdicts and the rejection are for: the same sources,
        // unchanged, aren't offered again after the migration.
        use agentops_mcp::proposals::{unblocked, Candidate};
        let offered = unblocked(&dst, &repo, vec![Candidate::merge(na.id, nb.id, 0.9), Candidate::distill(vec![na.id, nc.id])]).unwrap();
        assert_eq!(offered.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(), vec![distill.as_str()], "the matching pair stays blocked, the stale one is reopened");
        dst.wipe_repo(&repo).unwrap();
    }

    #[test]
    fn migrate_graph_copies_session_reports_and_is_fine_with_none() {
        use agentops_graph::GraphStore;
        let Some((url, dst)) = test_postgres() else { return };
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("graph.db");
        let src = agentops_graph::SqliteGraphStore::open(&db).unwrap();
        let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos();
        let (with, without) = (format!("mig-reports-{stamp}"), format!("mig-none-{stamp}"));
        src.upsert_session_report(agentops_graph::NewSessionReport { repo: with.clone(), session_id: "s1".into(), source: "transcript".into(), agent: "claude-code".into(), total_context_tokens: 42, ..Default::default() }).unwrap();
        // A knowledge-reuse hit, which the usage dashboard counts (F23).
        src.record_session_event(&with, "s1", "list_gotchas", "1 gotcha", None, "hit").unwrap();
        drop(src);

        migrate_graph(&db, &url, &with, true).unwrap();
        migrate_graph(&db, &url, &without, true).unwrap();
        let copied = dst.session_reports_for_repo(&with).unwrap();
        assert_eq!((copied.len(), copied[0].report.total_context_tokens), (1, 42));
        let events = dst.session_events_for_repo(&with, Some("hit")).unwrap();
        assert_eq!(events.len(), 1, "session events must be copied, not skipped");
        assert!(dst.session_reports_for_repo(&without).unwrap().is_empty());
        dst.wipe_repo(&with).unwrap();
    }

    /// A server answering each request with the next of `bodies` (200,
    /// JSON); returns its URL and the requests' first lines.
    fn stub_server(bodies: Vec<serde_json::Value>) -> (String, std::thread::JoinHandle<Vec<String>>) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let handle = std::thread::spawn(move || {
            let mut lines = Vec::new();
            for body in bodies {
                let (mut stream, _) = listener.accept().unwrap();
                let mut buf = vec![0u8; 65536];
                let mut got = String::new();
                loop {
                    let n = std::io::Read::read(&mut stream, &mut buf).unwrap();
                    got.push_str(&String::from_utf8_lossy(&buf[..n]));
                    let Some((head, rest)) = got.split_once("\r\n\r\n") else { continue };
                    let len = head.lines().find_map(|l| l.to_lowercase().strip_prefix("content-length:").map(|v| v.trim().parse::<usize>().unwrap())).unwrap_or(0);
                    if n == 0 || rest.len() >= len {
                        break;
                    }
                }
                lines.push(got.lines().next().unwrap_or_default().to_string());
                let body = body.to_string();
                std::io::Write::write_all(&mut stream, format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len()).as_bytes()).unwrap();
            }
            lines
        });
        (url, handle)
    }

    #[test]
    fn a_guest_checkout_whose_remote_matches_no_connection_registers_memory_only() {
        let dir = tempfile::tempdir().unwrap();
        let git = |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(dir.path()).args(args).status().unwrap().success());
        git(&["init", "-q"]);
        git(&["remote", "add", "origin", "git@github-client:SomeClient/app.git"]);
        let other = serde_json::json!({ "connections": [{ "id": "Jesus-Glez60--agentops", "repo_url": "https://github.com/Jesus-Glez60/agentops.git" }] });
        let registered = serde_json::json!({ "jsonrpc": "2.0", "id": 1, "result": { "content": [{ "type": "text", "text": "registered local-only repo" }] } });
        let (url, server) = stub_server(vec![other.clone(), registered]);
        let id = resolve_connection_id(dir.path(), &url, "k", true, true).unwrap();
        assert!(!id.is_empty());
        let lines = server.join().unwrap();
        assert!(lines[0].starts_with("GET /repos") && lines[1].starts_with("POST /mcp"), "{lines:?}");

        // Not a guest: the same unmatched remote under --yes still refuses.
        let (url, _server) = stub_server(vec![other]);
        assert!(resolve_connection_id(dir.path(), &url, "k", true, false).is_err());
        assert!(!guest_connect::is_agentops_checkout(dir.path()));
    }

    fn last_hook_command(parsed: &serde_json::Value, event: &str) -> serde_json::Value {
        let groups = parsed["hooks"][event].as_array().unwrap_or_else(|| panic!("{event} is not a matcher-group array: {parsed}"));
        groups.last().unwrap()["hooks"][0]["command"].clone()
    }

    #[test]
    fn installing_the_hook_suite_twice_leaves_one_agentops_entry_per_event() {
        let dir = tempfile::tempdir().unwrap();
        maybe_install_claude_hooks(dir.path(), &["claude".to_string()], false, false).unwrap();
        maybe_install_claude_hooks(dir.path(), &["claude".to_string()], true, false).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.path().join(".claude").join("settings.json")).unwrap()).unwrap();
        let hooks = parsed["hooks"].as_object().unwrap();
        assert_eq!(hooks.len(), 7, "{parsed}");
        for (event, groups) in hooks {
            let ours = groups.as_array().unwrap().iter().flat_map(|g| g["hooks"].as_array().unwrap()).filter(|h| h["command"].as_str().unwrap().starts_with("agentops hook-capture")).count();
            assert_eq!(ours, 1, "{event}: {parsed}");
        }
    }

    #[test]
    fn write_claude_hook_replaces_a_legacy_bare_object_entry_and_never_duplicates_ours() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join(".claude").join("settings.json");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(&settings_path, r#"{"hooks":{"SessionEnd":{"command":"agentops hook-capture --event sessionend"}}}"#).unwrap();

        write_claude_hook(&settings_path, "SessionEnd", "agentops hook-capture --event sessionend", None).unwrap();
        write_claude_hook(&settings_path, "SessionEnd", "agentops hook-capture --event sessionend", None).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(parsed["hooks"]["SessionEnd"], serde_json::json!([{ "hooks": [{ "type": "command", "command": "agentops hook-capture --event sessionend" }] }]));
    }

    #[test]
    fn the_work_recall_switch_is_set_in_settings_env_and_cleared_without_touching_other_keys() {
        let dir = tempfile::tempdir().unwrap();
        let settings = dir.path().join(".claude").join("settings.json");
        std::fs::create_dir_all(settings.parent().unwrap()).unwrap();
        std::fs::write(&settings, r#"{"env": {"KEEP": "1"}, "theme": "dark"}"#).unwrap();
        maybe_install_claude_hooks(dir.path(), &["claude".to_string()], false, true).unwrap();
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert_eq!(v["env"]["AGENTOPS_WORK_RECALL"], "off");
        assert_eq!(v["env"]["KEEP"], "1");
        assert_eq!(v["theme"], "dark");
        assert!(v["hooks"]["PostToolUse"].is_array(), "hooks still installed");
        maybe_install_claude_hooks(dir.path(), &["claude".to_string()], false, false).unwrap();
        let v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        assert!(v["env"].get("AGENTOPS_WORK_RECALL").is_none(), "connecting again without the flag turns it back on");
        assert_eq!(v["env"]["KEEP"], "1");
    }

    /// A rendered pack as `distribute_via_ruler` leaves it in its tempdir.
    fn rendered_pack() -> tempfile::TempDir {
        let rendered = tempfile::tempdir().unwrap();
        let skill = rendered.path().join(".claude").join("skills").join("plan");
        std::fs::create_dir_all(&skill).unwrap();
        std::fs::write(skill.join("SKILL.md"), "plan v2").unwrap();
        let agents = rendered.path().join(".claude").join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join("vault-archivist.md"), "ours").unwrap();
        std::fs::write(agents.join("plan-council-chair.md"), "chair").unwrap();
        rendered
    }

    fn pack<'a>(home: &'a Path, codex_home: &'a Path, rendered: &'a Path, hooks: Option<(bool, bool)>) -> GlobalPack<'a> {
        GlobalPack { home, codex_home, rendered, claude: true, codex: false, hooks }
    }

    /// `connect_global`'s order: preview, then (once confirmed) apply.
    fn install(pack: &GlobalPack) {
        let replaced = pack.preview().unwrap();
        pack.apply(&replaced).unwrap();
    }

    #[test]
    fn the_global_pack_backs_up_a_users_agent_keeps_their_settings_and_reruns_cleanly() {
        let home = tempfile::tempdir().unwrap();
        let claude = home.path().join(".claude");
        std::fs::create_dir_all(claude.join("agents")).unwrap();
        std::fs::write(claude.join("agents").join("vault-archivist.md"), "theirs").unwrap();
        std::fs::write(claude.join("settings.json"), r#"{"statusLine":{"type":"command","command":"s.sh"},"permissions":{"allow":["Bash(ls)"]}}"#).unwrap();
        let rendered = rendered_pack();
        let codex = home.path().join(".codex");

        install(&pack(home.path(), &codex, rendered.path(), Some((false, false))));
        let agents = claude.join("agents");
        assert_eq!(std::fs::read_to_string(agents.join("vault-archivist.md")).unwrap(), "ours");
        assert_eq!(std::fs::read_to_string(agents.join("vault-archivist.md.bak")).unwrap(), "theirs", "the user's own agent is kept");
        assert_eq!(std::fs::read_to_string(claude.join("skills").join("plan").join("SKILL.md")).unwrap(), "plan v2");
        let settings: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(claude.join("settings.json")).unwrap()).unwrap();
        assert_eq!(last_hook_command(&settings, "UserPromptSubmit"), "agentops hook-capture --event userpromptsubmit");
        assert_eq!(settings["statusLine"]["command"], "s.sh");
        assert_eq!(settings["permissions"]["allow"][0], "Bash(ls)");
        assert!(!codex.exists(), "Codex not selected");

        // A rerun overwrites only its own files: the backup survives.
        std::fs::write(rendered.path().join(".claude").join("agents").join("vault-archivist.md"), "ours v2").unwrap();
        let p = pack(home.path(), &codex, rendered.path(), Some((false, false)));
        assert!(p.preview().unwrap().is_empty(), "nothing to back up once it's ours");
        install(&p);
        assert_eq!(std::fs::read_to_string(agents.join("vault-archivist.md")).unwrap(), "ours v2");
        assert_eq!(std::fs::read_to_string(agents.join("vault-archivist.md.bak")).unwrap(), "theirs");
        let settings: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(claude.join("settings.json")).unwrap()).unwrap();
        assert_eq!(settings["hooks"]["UserPromptSubmit"].as_array().unwrap().len(), 1, "no duplicate hook");

        // Lost manifest: AgentOps's own file now looks like the user's, and
        // its backup takes a free name instead of overwriting theirs.
        std::fs::remove_file(agents.join(GLOBAL_AGENT_MANIFEST)).unwrap();
        install(&pack(home.path(), &codex, rendered.path(), Some((false, false))));
        assert_eq!(std::fs::read_to_string(agents.join("vault-archivist.md.bak")).unwrap(), "theirs", "never overwritten");
        assert_eq!(std::fs::read_to_string(agents.join("vault-archivist.md.bak.1")).unwrap(), "ours v2");
    }

    #[test]
    fn the_global_pack_without_hooks_or_on_an_empty_render() {
        let home = tempfile::tempdir().unwrap();
        let codex = home.path().join(".codex");
        let rendered = rendered_pack();
        install(&pack(home.path(), &codex, rendered.path(), None));
        assert!(home.path().join(".claude").join("agents").join("plan-council-chair.md").exists());
        assert!(!home.path().join(".claude").join("settings.json").exists(), "--no-hooks");

        let empty = tempfile::tempdir().unwrap();
        assert!(pack(home.path(), &codex, empty.path(), None).preview().is_err(), "a failed render is an error, not \"Merged 0\"");
    }

    #[test]
    fn the_global_codex_hooks_go_to_codex_home_and_a_repo_connect_then_drops_its_copy() {
        let home = tempfile::tempdir().unwrap();
        let codex = home.path().join("codex-home");
        let rendered = rendered_pack();
        let repo = tempfile::tempdir().unwrap();
        let repo_hooks = repo.path().join(CODEX_HOOKS_PATH);
        install_codex_hooks_at(&repo_hooks, &["codex".to_string()], false).unwrap();

        install(&GlobalPack { codex: true, claude: false, ..pack(home.path(), &codex, rendered.path(), Some((false, false))) });
        assert!(codex_user_hooks_installed(&codex));
        assert!(!home.path().join(".claude").exists(), "Claude Code not selected");

        drop_repo_codex_hooks(&repo_hooks, &["codex".to_string()], &codex).unwrap();
        assert!(!std::fs::read_to_string(&repo_hooks).unwrap().contains("agentops hook-capture"), "Codex would run both copies");
    }

    /// A `.bak` that was already there isn't the user's agent: the install
    /// backed theirs up to `.bak.1`, and uninstall restores that one.
    #[test]
    fn uninstall_restores_exactly_the_backup_the_install_made() {
        let home = tempfile::tempdir().unwrap();
        let agents = home.path().join(".claude").join("agents");
        std::fs::create_dir_all(&agents).unwrap();
        std::fs::write(agents.join("vault-archivist.md"), "theirs").unwrap();
        std::fs::write(agents.join("vault-archivist.md.bak"), "an older file of theirs").unwrap();
        let codex = home.path().join(".codex");
        install(&pack(home.path(), &codex, rendered_pack().path(), None));
        assert_eq!(std::fs::read_to_string(agents.join("vault-archivist.md.bak.1")).unwrap(), "theirs");

        uninstall_global_pack(home.path(), &codex, || true).unwrap();
        assert_eq!(std::fs::read_to_string(agents.join("vault-archivist.md")).unwrap(), "theirs");
        assert_eq!(std::fs::read_to_string(agents.join("vault-archivist.md.bak")).unwrap(), "an older file of theirs", "untouched");
    }

    /// A settings file the hooks can't be merged into stops the install at
    /// the preview, before anything (the MCP entry included) is written.
    #[test]
    fn a_malformed_settings_file_fails_the_preview_not_the_apply() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".claude")).unwrap();
        std::fs::write(home.path().join(".claude").join("settings.json"), "{ not json").unwrap();
        let codex = home.path().join(".codex");
        let rendered = rendered_pack();
        assert!(pack(home.path(), &codex, rendered.path(), Some((false, false))).preview().is_err());
        assert!(pack(home.path(), &codex, rendered.path(), None).preview().is_ok(), "--no-hooks doesn't need it");
        assert!(!home.path().join(".claude").join("skills").exists());
    }

    #[test]
    fn uninstall_removes_only_agentops_files_and_hooks_and_restores_the_users_agent() {
        let home = tempfile::tempdir().unwrap();
        let claude = home.path().join(".claude");
        let codex = home.path().join(".codex");
        std::fs::create_dir_all(claude.join("agents")).unwrap();
        std::fs::create_dir_all(claude.join("skills").join("mine")).unwrap();
        std::fs::write(claude.join("agents").join("vault-archivist.md"), "theirs").unwrap();
        std::fs::write(claude.join("agents").join("helper.md"), "their other agent").unwrap();
        std::fs::write(claude.join("settings.json"), r#"{"hooks":{"Stop":[{"hooks":[{"type":"command","command":"user-stop-hook"}]}]}}"#).unwrap();
        let rendered = rendered_pack();
        install(&GlobalPack { codex: true, ..pack(home.path(), &codex, rendered.path(), Some((false, false))) });

        uninstall_global_pack(home.path(), &codex, || false).unwrap();
        assert!(claude.join("skills").join("plan").exists(), "declined: nothing removed");
        uninstall_global_pack(home.path(), &codex, || true).unwrap();
        assert!(!claude.join("skills").join("plan").exists());
        assert!(claude.join("skills").join("mine").exists(), "the user's skill stays");
        assert_eq!(std::fs::read_to_string(claude.join("agents").join("vault-archivist.md")).unwrap(), "theirs", "restored");
        assert!(!claude.join("agents").join("plan-council-chair.md").exists());
        assert!(claude.join("agents").join("helper.md").exists());
        assert!(!claude.join("agents").join(GLOBAL_AGENT_MANIFEST).exists());
        let settings = std::fs::read_to_string(claude.join("settings.json")).unwrap();
        assert!(!settings.contains("agentops hook-capture") && settings.contains("user-stop-hook"), "{settings}");
        assert!(!codex_user_hooks_installed(&codex));
    }

    #[test]
    fn write_claude_hook_creates_the_file_and_parent_dir_when_neither_exists_yet() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join(".claude").join("settings.json");

        write_claude_hook(&settings_path, "PostToolUse", "agentops hook-capture --event posttooluse", None).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(last_hook_command(&parsed, "PostToolUse"), "agentops hook-capture --event posttooluse");
    }

    #[test]
    fn codex_hooks_install_with_neutral_names_and_the_codex_agent_and_a_rerun_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let hooks_path = dir.path().join(CODEX_HOOKS_PATH);
        std::fs::create_dir_all(hooks_path.parent().unwrap()).unwrap();
        std::fs::write(&hooks_path, r#"{"description":"theirs","hooks":{"Stop":[{"hooks":[{"type":"command","command":"user-stop-hook"}]}]}}"#).unwrap();

        install_codex_hooks_at(&hooks_path, &["codex".to_string()], false).unwrap();
        let first = std::fs::read_to_string(&hooks_path).unwrap();
        install_codex_hooks_at(&hooks_path, &["codex".to_string()], false).unwrap();
        assert_eq!(std::fs::read_to_string(&hooks_path).unwrap(), first, "a rerun changes nothing");

        let parsed: serde_json::Value = serde_json::from_str(&first).unwrap();
        assert_eq!(last_hook_command(&parsed, "UserPromptSubmit"), "agentops hook-capture --event prompt.submit --agent codex");
        assert_eq!(parsed["hooks"]["UserPromptSubmit"][0]["hooks"][0]["timeout"], 10);
        assert_eq!(last_hook_command(&parsed, "PostToolUse"), "agentops hook-capture --event tool.after --agent codex");
        assert_eq!(parsed["hooks"]["SessionEnd"][0]["hooks"][0]["timeout"], 3, "Codex caps SessionEnd at 3 s");
        assert!(parsed["hooks"].get("PostToolUseFailure").is_none(), "Codex has no failure event");
        assert_eq!(last_hook_command(&parsed, "Stop"), "user-stop-hook", "the user's own hooks survive");
        assert_eq!(parsed["description"], "theirs");

        let other = tempfile::tempdir().unwrap();
        install_codex_hooks_at(&other.path().join(CODEX_HOOKS_PATH), &["claude".to_string()], false).unwrap();
        assert!(!other.path().join(CODEX_HOOKS_PATH).exists(), "only when codex is selected");
    }

    #[test]
    fn write_claude_hook_merges_without_clobbering_other_hooks_or_settings() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join(".claude").join("settings.json");
        std::fs::create_dir_all(settings_path.parent().unwrap()).unwrap();
        std::fs::write(
            &settings_path,
            r#"{"hooks":{"SessionStart":[{"hooks":[{"type":"command","command":"some-other-tool"}]}],"PostToolUse":[{"matcher":"Write","hooks":[{"type":"command","command":"user-linter"}]}]},"otherTopLevelSetting":true}"#,
        )
        .unwrap();

        write_claude_hook(&settings_path, "PostToolUse", "agentops hook-capture --event posttooluse", None).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(last_hook_command(&parsed, "SessionStart"), "some-other-tool", "a pre-existing, unrelated hook must survive: {parsed}");
        assert_eq!(parsed["hooks"]["PostToolUse"][0]["hooks"][0]["command"], "user-linter", "a user's own group on the same event must survive: {parsed}");
        assert_eq!(parsed["otherTopLevelSetting"], true, "unrelated top-level settings must survive: {parsed}");
        assert_eq!(last_hook_command(&parsed, "PostToolUse"), "agentops hook-capture --event posttooluse");
    }

    #[test]
    fn maybe_install_claude_hooks_installs_the_full_suite() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join(".claude").join("settings.json");

        maybe_install_claude_hooks(dir.path(), &["claude".to_string()], false, false).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        for (event, flag) in [("PostToolUse", "posttooluse"), ("PostToolUseFailure", "posttoolusefailure"), ("UserPromptSubmit", "userpromptsubmit"), ("SessionStart", "sessionstart"), ("PreToolUse", "pretooluse"), ("SessionEnd", "sessionend"), ("SubagentStart", "subagentstart")] {
            assert_eq!(last_hook_command(&parsed, event), format!("agentops hook-capture --event {flag}"), "{event}: {parsed}");
        }
        assert_eq!(parsed["hooks"]["UserPromptSubmit"][0]["hooks"][0]["timeout"], 10, "the prompt hook must time out well before Claude Code's 30 s default: {parsed}");
    }

    #[test]
    fn maybe_install_claude_hooks_is_a_noop_when_claude_is_not_among_the_selected_agents() {
        let dir = tempfile::tempdir().unwrap();
        maybe_install_claude_hooks(dir.path(), &["cursor".to_string()], false, false).unwrap();
        assert!(!dir.path().join(".claude").join("settings.json").exists());
    }

    #[test]
    fn maybe_install_claude_hooks_appends_compress_only_to_pretooluse_when_enabled() {
        let dir = tempfile::tempdir().unwrap();
        let settings_path = dir.path().join(".claude").join("settings.json");

        maybe_install_claude_hooks(dir.path(), &["claude".to_string()], true, false).unwrap();

        let parsed: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&settings_path).unwrap()).unwrap();
        assert_eq!(last_hook_command(&parsed, "PreToolUse"), "agentops hook-capture --event pretooluse --compress");
        assert_eq!(last_hook_command(&parsed, "PostToolUse"), "agentops hook-capture --event posttooluse", "compress must not leak onto unrelated hook events");
        assert_eq!(last_hook_command(&parsed, "SessionStart"), "agentops hook-capture --event sessionstart");
    }

    #[test]
    fn write_json_mcp_entry_creates_the_file_and_parent_dir_when_neither_exists_yet() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join(".cursor").join("mcp.json");

        write_json_mcp_entry(&config_path, json_remote_entry("cursor", "https://agentops.example.com", "ao_testkey")).unwrap();

        let raw = std::fs::read_to_string(&config_path).unwrap();
        let parsed: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed["mcpServers"]["agentops"]["url"], "https://agentops.example.com/mcp");
        assert_eq!(parsed["mcpServers"]["agentops"]["headers"]["Authorization"], "Bearer ao_testkey");
    }

    #[test]
    fn write_codex_mcp_entry_merges_into_existing_toml_without_clobbering_other_tables() {
        let dir = tempfile::tempdir().unwrap();
        let config_path = dir.path().join("config.toml");
        std::fs::write(&config_path, "[mcp_servers.other_server]\ncommand = \"other-mcp\"\n\n[some_unrelated_table]\nfoo = \"bar\"\n").unwrap();

        write_codex_mcp_entry(&config_path, codex_local_entry("full")).unwrap();

        let raw = std::fs::read_to_string(&config_path).unwrap();
        let parsed: toml::Value = raw.parse().unwrap();
        assert_eq!(parsed["mcp_servers"]["other_server"]["command"].as_str().unwrap(), "other-mcp", "a pre-existing, unrelated MCP server must survive: {raw}");
        assert_eq!(parsed["some_unrelated_table"]["foo"].as_str().unwrap(), "bar", "unrelated tables must survive: {raw}");
        assert_eq!(parsed["mcp_servers"]["agentops"]["command"].as_str().unwrap(), "agentops-mcp-server");
        assert_eq!(parsed["mcp_servers"]["agentops"]["env"]["AGENTOPS_ACCESS_MODE"].as_str().unwrap(), "full");
    }

    #[test]
    fn codex_remote_entry_uses_a_bearer_token_env_var_not_string_interpolation() {
        let entry = codex_remote_entry("https://agentops.example.com");
        assert_eq!(entry["url"].as_str().unwrap(), "https://agentops.example.com/mcp");
        assert_eq!(entry["bearer_token_env_var"].as_str().unwrap(), "AGENTOPS_API_KEY");
    }

    /// Milestone 1, item 3: council members review code directly, so they
    /// need the same graph lookups the planner has. Renders the prompt pack
    /// the way `connect` ships it (via `agentops-ruler-bridge`) and checks
    /// that both council agents list every read-only AgentOps tool and no
    /// write tool, with the tool registries' own `read_only_hint` as the
    /// source of truth, so a new tool can't silently go missing.
    #[test]
    fn council_agents_list_every_read_only_agentops_tool_and_no_write_tool() {
        let dir = tempfile::tempdir().unwrap();
        agentops_ruler_bridge::build_ruler_dir(dir.path(), "# AGENTS").unwrap();

        let core = agentops_mcp::list_tools(agentops_mcp::AccessMode::Full).into_iter().map(|t| (t.name, t.annotations.read_only_hint));
        let docbrain = docbrain_mcp::list_tools().into_iter().map(|t| (t.name, t.annotations.read_only_hint));
        let all: Vec<(&str, bool)> = core.chain(docbrain).collect();
        assert!(all.iter().any(|(_, ro)| *ro) && all.iter().any(|(_, ro)| !*ro));

        for agent in ["plan-council-member", "plan-council-chair"] {
            let rendered = std::fs::read_to_string(dir.path().join(format!(".ruler/agents/{agent}.md"))).unwrap();
            let tools_line = rendered.lines().find(|l| l.starts_with("tools:")).unwrap_or_else(|| panic!("{agent} has no tools: line"));
            let listed: std::collections::HashSet<&str> = tools_line.trim_start_matches("tools:").split(',').map(str::trim).collect();
            for (name, read_only) in &all {
                let full = format!("mcp__agentops__{name}");
                assert_eq!(listed.contains(full.as_str()), *read_only, "{agent}: {full} must be listed iff it is read-only ({tools_line})");
            }
        }
    }


    /// The question cap is a constant (`MAX_PLAN_QUESTIONS`) but the skills
    /// state it as prose; this keeps the two from drifting.
    #[test]
    fn plan_and_interview_me_state_the_same_question_cap_as_the_constant() {
        let dir = tempfile::tempdir().unwrap();
        agentops_ruler_bridge::build_ruler_dir(dir.path(), "# AGENTS").unwrap();
        let cap = format!("at most {} questions", agentops_mcp::budget::MAX_PLAN_QUESTIONS);
        for skill in ["plan", "interview-me"] {
            let rendered = std::fs::read_to_string(dir.path().join(format!(".ruler/skills/{skill}/SKILL.md"))).unwrap();
            assert!(rendered.contains(&cap) && rendered.contains("Open assumptions"), "{skill} must say \"{cap}\" and name the Open assumptions section");
        }
    }
}

/// `agentops redaction-scan`: each credential-shaped hit as
/// `rule<TAB>path<TAB>line<TAB>count`, through
/// `agentops_security::rule_hits`, so an audit says where secrets are and
/// never what they are. A match that spans lines (a header on one line, its
/// token on the next) prints `*` for the line: the whole text is scanned
/// too, and a rule finding more there than in the lines adds the
/// difference, a lower bound. A file it can't read prints
/// `path<TAB>unreadable`.
fn redaction_scan(paths: &[PathBuf], out: &mut impl std::io::Write) -> Result<()> {
    fn scan(out: &mut impl std::io::Write, label: &str, bytes: &[u8]) -> Result<()> {
        let text = String::from_utf8_lossy(bytes);
        let mut by_rule: std::collections::HashMap<&str, usize> = std::collections::HashMap::new();
        for (i, line) in text.lines().enumerate() {
            for (rule, n) in agentops_security::rule_hits(line) {
                writeln!(out, "{rule}\t{label}\t{}\t{n}", i + 1)?;
                *by_rule.entry(rule).or_default() += n;
            }
        }
        for (rule, n) in agentops_security::rule_hits(&text) {
            let extra = n.saturating_sub(by_rule.get(rule).copied().unwrap_or(0));
            if extra > 0 {
                writeln!(out, "{rule}\t{label}\t*\t{extra}")?;
            }
        }
        Ok(())
    }
    if paths.is_empty() {
        let mut bytes = Vec::new();
        std::io::Read::read_to_end(&mut std::io::stdin(), &mut bytes)?;
        return scan(out, "-", &bytes);
    }
    for path in paths {
        match std::fs::read(path) {
            Ok(bytes) => scan(out, &path.display().to_string(), &bytes)?,
            Err(_) => writeln!(out, "{}\tunreadable", path.display())?,
        }
    }
    Ok(())
}

#[cfg(test)]
mod redaction_scan_tests {
    /// The scan names the rule, file, line and count, and never the key.
    #[test]
    fn a_scan_reports_where_a_key_is_and_never_the_key() {
        let dir = tempfile::tempdir().unwrap();
        let key = format!("sk-ant-api03-{}", "a".repeat(40));
        let file = dir.path().join("log.txt");
        std::fs::write(&file, format!("fine\ncurl -H 'x: {key}' https://x\n")).unwrap();
        let missing = dir.path().join("missing.txt");
        let mut out = Vec::new();
        super::redaction_scan(&[file.clone(), missing.clone()], &mut out).unwrap();
        let out = String::from_utf8(out).unwrap();
        assert_eq!(out, format!("anthropic-api-key\t{}\t2\t1\n{}\tunreadable\n", file.display(), missing.display()));
        assert!(!out.contains(&key));
    }

    /// A header on one line and its token on the next is still found, with
    /// `*` for the line.
    #[test]
    fn a_secret_split_across_lines_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("headers.txt");
        std::fs::write(&file, format!("Authorization: Bearer\n{}\n", "a".repeat(40))).unwrap();
        let mut out = Vec::new();
        super::redaction_scan(std::slice::from_ref(&file), &mut out).unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), format!("bearer-token\t{}\t*\t1\n", file.display()));
    }
}
