//! Recursive markdown notes-folder ingestion, symbol-matched into the same
//! repo-scoped graph gotchas/decisions live in. Deliberately generalized:
//! `main` assumed an organized, Obsidian-style vault (frontmatter `type:` /
//! folder-name classification only) — most users won't have this, so a
//! `NoteClassifier` port handles freeform, unorganized notes too (a
//! README, a scattered NOTES.md) instead of silently bucketing everything
//! that lacks a signal into `Knowledge`. A real vault and an unorganized
//! notes folder are the *same* code path here — both are just a directory
//! of Markdown files, some with frontmatter and some without.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use agentops_graph::{upsert_node, EdgeRelation, GraphStore, NewNode, Node, NodeKind};
use anyhow::{Context, Result};
use regex::Regex;
use serde::Deserialize;

/// The notes' own frontmatter `type:` convention. `Gotcha`/`Decision` reuse
/// the existing `NodeKind` variants directly; `Knowledge`/`Context` (and
/// anything untyped and unclassifiable) become `NodeKind::Note`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoteType {
    Gotcha,
    Decision,
    Knowledge,
    Context,
}

impl NoteType {
    pub fn node_kind(self) -> NodeKind {
        match self {
            NoteType::Gotcha => NodeKind::Gotcha,
            NoteType::Decision => NodeKind::Decision,
            NoteType::Knowledge | NoteType::Context => NodeKind::Note,
        }
    }

    fn from_str_hint(s: &str) -> Option<Self> {
        match s.to_lowercase().as_str() {
            "gotcha" | "gotchas" => Some(NoteType::Gotcha),
            "decision" | "decisions" => Some(NoteType::Decision),
            "knowledge" => Some(NoteType::Knowledge),
            "context" | "contexts" => Some(NoteType::Context),
            _ => None,
        }
    }

    /// Infers a type: frontmatter `type:` → parent folder name → the given
    /// `NoteClassifier` (heuristic or LLM-assisted) when neither gives a
    /// signal at all. Only the last step can genuinely guess from content —
    /// the first two are exact, structural signals.
    fn infer(frontmatter_type: Option<&str>, parent_folder: Option<&str>, body: &str, classifier: &dyn NoteClassifier) -> Result<Self> {
        if let Some(t) = frontmatter_type.and_then(Self::from_str_hint) {
            return Ok(t);
        }
        if let Some(t) = parent_folder.and_then(Self::from_str_hint) {
            return Ok(t);
        }
        classifier.classify(body)
    }
}

/// The note-type classification port — the actual generalization this
/// module exists for. `HeuristicClassifier` (this crate) is the default,
/// no-network adapter; `LlmAssistedClassifier` (`agentops-llm`) is a second
/// adapter for genuinely ambiguous content.
pub trait NoteClassifier {
    fn classify(&self, note_body: &str) -> Result<NoteType>;
}

/// Gotcha-shaped vs. decision-shaped language, scored by keyword presence.
/// `confident` is `false` when there's a tie (including "no keywords at
/// all", scored as a 0-0 tie) — a signal `LlmAssistedClassifier` uses to
/// decide whether a note is worth an API call, without this crate itself
/// needing to know anything about LLMs.
const GOTCHA_KEYWORDS: &[&str] = &["workaround", "doesn't work", "does not work", "known issue", "fails when", "gotcha", "silently", "broken", "bug"];
const DECISION_KEYWORDS: &[&str] = &["decided to", "we chose", "chose to", "instead of", "tradeoff", "trade-off", "rationale"];

/// Scores `body` for gotcha-shaped vs. decision-shaped language. Exposed
/// (not just wrapped by `HeuristicClassifier`) so `LlmAssistedClassifier`
/// can reuse the exact same scoring to decide whether it's worth an API
/// call, without duplicating the keyword lists in `agentops-llm`.
pub fn heuristic_score(body: &str) -> (NoteType, bool) {
    let lower = body.to_lowercase();
    let gotcha_score = GOTCHA_KEYWORDS.iter().filter(|k| lower.contains(*k)).count();
    let decision_score = DECISION_KEYWORDS.iter().filter(|k| lower.contains(*k)).count();

    match gotcha_score.cmp(&decision_score) {
        std::cmp::Ordering::Greater => (NoteType::Gotcha, true),
        std::cmp::Ordering::Less => (NoteType::Decision, true),
        // Tie — including 0-0 (no keywords at all) — is genuinely
        // inconclusive, not confidently "neither".
        std::cmp::Ordering::Equal => (NoteType::Knowledge, false),
    }
}

/// Title phrases that record progress ("X shipped", "Y implemented", a
/// milestone "finished" or "piloted", "requirements for" a next feature)
/// rather than a cause, rule or warning. Titles only, never bodies: bodies
/// use these words in passing (the same reason `import_memory`'s stale
/// check reads only one-line summaries). Single words like "session",
/// "plan" or "milestone" were tried against all 390 memory titles and
/// rejected: they caught real decisions (2026-10-22).
const PROGRESS_WORDS: &[&str] = &["shipped", "implemented", "complete", "completed", "made public", "live verified", "fully wired", "rebuilt", "finished", "piloted", "requirements for"];

/// A memory's class from its kind and title alone (ADR 0054):
/// `(Progress, true)` when a decision's or note's title records progress
/// in whole words, or starts a session summary ("Session 5 ..."), else
/// `(Durable, false)`, meaning unsure, for an LLM-assisted classifier to
/// settle. A gotcha is never classed progress by words: it's a warning
/// even when its title says what shipped ("... -- hook_capture.rs shipped
/// assuming the latter"), and hiding one costs more than showing a stale
/// note. Whole words, so "incomplete" and "Completeness" don't count (the
/// backfill's first dry run, 2026-10-22). Only progress is ever read from
/// words; experimental and temporal need a judgment or an explicit
/// `add_note` argument.
pub fn heuristic_class(kind: NodeKind, title: &str) -> (agentops_graph::MemoryClass, bool) {
    let tokens: Vec<String> = title.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(str::to_string).collect();
    let words = format!(" {} ", tokens.join(" "));
    let session_summary = tokens.windows(2).any(|w| w[0] == "session" && w[1].chars().all(|c| c.is_ascii_digit()));
    if kind != NodeKind::Gotcha && (session_summary || PROGRESS_WORDS.iter().any(|w| words.contains(&format!(" {w} ")))) {
        (agentops_graph::MemoryClass::Progress, true)
    } else {
        (agentops_graph::MemoryClass::Durable, false)
    }
}

/// The default, no-network classifier — used whenever frontmatter and
/// folder name both give no signal, and no LLM-assisted classifier is
/// configured (or the heuristic is confident enough not to need one).
pub struct HeuristicClassifier;

impl NoteClassifier for HeuristicClassifier {
    fn classify(&self, note_body: &str) -> Result<NoteType> {
        Ok(heuristic_score(note_body).0)
    }
}

#[derive(Debug, Deserialize, Default)]
struct Frontmatter {
    title: Option<String>,
    #[serde(rename = "type")]
    note_type: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    /// Actually parsed this time — `main`'s doc comments claimed this field
    /// existed but it was never deserialized.
    status: Option<String>,
}

/// One parsed note, ready for symbol matching + graph insertion.
#[derive(Debug, Clone)]
pub struct VaultNote {
    pub title: String,
    pub note_type: NoteType,
    pub tags: Vec<String>,
    pub status: Option<String>,
    pub body: String,
    /// Relative to the notes root — used as the note's graph `path` (with a
    /// `vault:` prefix, see `ingest_vault`) for idempotent re-ingestion.
    pub source_path: PathBuf,
}

/// Splits a markdown file's leading `---`-delimited YAML frontmatter (the
/// standard Obsidian convention) from its body. Returns `(frontmatter,
/// body)` — `frontmatter` is `None` if the file doesn't start with `---`,
/// or if the YAML fails to parse (never fails ingestion over a malformed
/// note; the whole file becomes body text instead).
fn split_frontmatter(content: &str) -> (Option<Frontmatter>, &str) {
    let Some(rest) = content.strip_prefix("---\n").or_else(|| content.strip_prefix("---\r\n")) else {
        return (None, content);
    };
    let Some(end) = rest.find("\n---") else {
        return (None, content);
    };
    let yaml = &rest[..end];
    let after_delimiter = end + "\n---".len();
    let body_start = rest[after_delimiter..].find('\n').map(|i| after_delimiter + i + 1).unwrap_or(rest.len());
    let body = &rest[body_start..];

    match serde_saphyr::from_str::<Frontmatter>(yaml) {
        Ok(fm) => (Some(fm), body),
        Err(_) => (None, content),
    }
}

/// Recursively walks `root` for `*.md` files and parses each into a
/// `VaultNote`, classifying its type via frontmatter → folder name →
/// `classifier` in that order. `root` can be a real Obsidian vault or an
/// unorganized `.agentops/notes/` folder — both are just a directory of
/// Markdown files to this function.
pub fn walk_vault(root: &Path, classifier: &dyn NoteClassifier) -> Result<Vec<VaultNote>> {
    let mut notes = Vec::new();
    for entry in walkdir::WalkDir::new(root).into_iter().filter_map(|e| e.ok()) {
        let path = entry.path();
        if !path.is_file() || path.extension().and_then(|e| e.to_str()) != Some("md") {
            continue;
        }
        let content = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
        let (frontmatter, body) = split_frontmatter(&content);
        let parent_folder = path.parent().and_then(|p| p.file_name()).and_then(|n| n.to_str());

        let fm = frontmatter.unwrap_or_default();
        let note_type = NoteType::infer(fm.note_type.as_deref(), parent_folder, body, classifier)?;
        let title = fm
            .title
            .filter(|t| !t.is_empty())
            .or_else(|| first_h1(body))
            .unwrap_or_else(|| path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "(untitled)".to_string()));

        let source_path = path.strip_prefix(root).unwrap_or(path).to_path_buf();
        notes.push(VaultNote { title, note_type, tags: fm.tags, status: fm.status, body: body.trim().to_string(), source_path });
    }
    Ok(notes)
}

fn first_h1(body: &str) -> Option<String> {
    body.lines().find_map(|l| l.strip_prefix("# ").map(|t| t.trim().to_string()))
}

/// Names repeated across more than this many distinct symbols in the repo
/// are excluded entirely as framework-convention noise (e.g. every Next.js
/// API route file exports functions literally named `GET`/`POST`/`PUT` —
/// not a meaningful unique identifier). A real, deliberately-named symbol
/// naturally appears once.
const MAX_NAME_OCCURRENCES: usize = 3;

/// Pure, storeless name-matching core: which of `candidates` (id, name) are
/// word-boundary-mentioned in `text`, deduped against framework-convention
/// noise names (`MAX_NAME_OCCURRENCES`), longest-name-first so a more
/// specific match wins over a short substring collision. Shared by
/// `match_symbols` (repo-wide candidates vs. one note body) and
/// `match_same_file_references` (per-file candidates vs. each symbol's own
/// source, called once per symbol in that file).
fn match_names_in_text(candidates: &[(i64, &str)], text: &str, min_name_len: usize) -> Result<Vec<(i64, usize)>> {
    let mut name_counts: HashMap<&str, usize> = HashMap::new();
    for (_, name) in candidates {
        *name_counts.entry(*name).or_insert(0) += 1;
    }

    let mut ranked: Vec<&(i64, &str)> = candidates.iter().filter(|(_, name)| name.len() >= min_name_len && name_counts.get(name).copied().unwrap_or(0) <= MAX_NAME_OCCURRENCES).collect();
    ranked.sort_by_key(|(_, name)| std::cmp::Reverse(name.len()));

    let mut matches = Vec::new();
    for (id, name) in ranked {
        let pattern = Regex::new(&format!(r"\b{}\b", regex::escape(name))).context("building word-boundary pattern")?;
        if pattern.is_match(text) {
            matches.push((*id, name.len()));
        }
    }
    Ok(matches)
}

/// A name a bare-word match can be trusted for: `snake_case` or with a
/// second capital (`ReviewConfig`). `Command`, `connect` or `proxy` are
/// also English words.
pub fn distinctive(name: &str) -> bool {
    name.contains('_') || name.chars().skip(1).any(|c| c.is_uppercase())
}

/// Files with at most this many symbols are named for their symbols: a note
/// on `proxy.ts` is about `proxy`, one on `main.rs` is not about every enum
/// in it.
pub const SMALL_FILE_SYMBOLS: usize = 3;

/// A name shorter than this that isn't distinctive (`repo`, `hook`, `run`)
/// is everyday vocabulary in notes, even in backticks: in backticks it
/// counts only when the note also names the symbol's file.
pub const SHORT_NAME: usize = 5;

fn is_source_ext(ext: &str) -> bool {
    matches!(ext, "rs" | "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" | "py" | "go" | "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" | "cs")
}

/// The source files `text` names, by file name (`apps/web/vitest.setup.mts`
/// gives `vitest.setup.mts`).
fn files_named(text: &str) -> std::collections::HashSet<&str> {
    text.split(|c: char| c.is_whitespace() || "`'\"()[]<>,;".contains(c))
        .map(|token| token.trim_end_matches(['.', '\'', '!', '?', ':']))
        // `hook.rs:20`, `Foo.tsx:42:7` and `a.rs:3-9` name the file too.
        .map(|token| token.trim_end_matches(|c: char| c.is_ascii_digit() || c == ':' || c == '-'))
        .filter(|token| token.rsplit_once('.').is_some_and(|(stem, ext)| !stem.is_empty() && is_source_ext(ext)))
        .map(|token| token.rsplit(['/', ':']).next().unwrap_or(token))
        .collect()
}

/// Whether `text` means `symbol` rather than merely containing its name as
/// a word, which is all an `Affects` edge proves (`WordBoundaryMatcher`).
/// A distinctive name is enough. Otherwise a note that names source files,
/// none of them the symbol's, is about other code; else any of: the name qualified by its own container or crate; the
/// name in backticks or called, not qualified by some other container; or
/// the symbol's file named when that file is small. A gotcha saying
/// "Command-only", one about cmdk's `Command` in `.tsx` files, or one about
/// `PostgresGraphStore::connect()` naming `tools.rs`, is not about the
/// CLI's `Command` enum or `connect` (gotcha 738688).
pub fn names_specifically(text: &str, symbol: &Node, file_symbols: usize) -> bool {
    let Some(name) = symbol.name.as_deref().filter(|n| !n.is_empty()) else { return false };
    if distinctive(name) {
        return true;
    }
    let path = symbol.path.as_deref().unwrap_or("");
    let own_file = path.rsplit('/').next().unwrap_or(path);
    let named = files_named(text);
    if !named.is_empty() && !named.contains(own_file) {
        return false;
    }
    let is_ident = |c: char| c.is_alphanumeric() || c == '_';
    // Occurrences of `name` as a word, not after `::` or `.` (another
    // container's member).
    let unqualified = |hay: &str| -> Vec<usize> {
        hay.match_indices(name).map(|(i, _)| i).filter(|&i| !hay[..i].ends_with(is_ident) && !hay[i + name.len()..].starts_with(is_ident) && !hay[..i].ends_with("::") && !hay[..i].ends_with('.')).collect()
    };
    // In backticks a name glued to `-`, `/` or `.` is part of a command or a
    // path (`hook-capture`, `agentops-cli/src`), not the symbol.
    let in_code = |span: &str| unqualified(span).into_iter().any(|i| !span[..i].ends_with(['-', '/']) && !span[i + name.len()..].starts_with(['-', '/', '.']));
    let in_backticks = (name.chars().count() >= SHORT_NAME || named.contains(own_file)) && text.split('`').skip(1).step_by(2).any(in_code);
    // A top-level item has no container, but its crate (the directory
    // above `src`) qualifies it too: `agentops_graph::Node` (gotcha 777504).
    let krate = path.split('/').collect::<Vec<_>>().windows(2).find(|w| w[1] == "src").map(|w| w[0].replace('-', "_"));
    // As a whole path: `agentops_graph::NodeKind` doesn't name `Node`.
    let whole = |q: String| text.match_indices(&q).any(|(i, _)| !text[..i].ends_with(is_ident) && !text[i + q.len()..].starts_with(is_ident));
    let qualified = symbol.container.as_deref().is_some_and(|c| whole(format!("{c}::{name}")) || whole(format!("{c}.{name}")))
        || krate.is_some_and(|k| whole(format!("{k}::{name}")));
    let called = unqualified(text).into_iter().any(|i| text[i + name.len()..].starts_with('('));
    let file = !own_file.is_empty() && file_symbols <= SMALL_FILE_SYMBOLS && named.contains(own_file);
    in_backticks || qualified || called || file
}

/// Cheap, no-network default symbol matcher: word-boundary regex over
/// `note_body`, returning **all** matches above `min_name_len` characters
/// (one note can affect several symbols), ranked longest-name-first so a
/// more specific match wins over a short substring collision.
///
/// A word-boundary hit only proves the name appears as a word, so each one
/// must also pass `names_specifically`: a gotcha saying "Command-only" is not
/// about a `Command` enum (gotcha 738688).
pub fn match_symbols(store: &dyn GraphStore, repo: &str, note_body: &str, min_name_len: usize) -> Result<Vec<(i64, usize)>> {
    let all_symbols = store.nodes_by_kind(repo, NodeKind::Symbol)?;
    let candidates: Vec<(i64, &str)> = all_symbols.iter().filter_map(|s| s.name.as_deref().map(|n| (s.id, n))).collect();
    let per_file = symbols_per_file(&all_symbols);
    let by_id: HashMap<i64, &agentops_graph::Node> = all_symbols.iter().map(|s| (s.id, s)).collect();
    Ok(match_names_in_text(&candidates, note_body, min_name_len)?
        .into_iter()
        .filter(|(id, _)| by_id.get(id).is_some_and(|s| names_specifically(note_body, s, file_count(&per_file, s))))
        .collect())
}

fn symbols_per_file(symbols: &[agentops_graph::Node]) -> HashMap<&str, usize> {
    let mut out: HashMap<&str, usize> = HashMap::new();
    for s in symbols {
        *out.entry(s.path.as_deref().unwrap_or("")).or_default() += 1;
    }
    out
}

fn file_count(per_file: &HashMap<&str, usize>, symbol: &agentops_graph::Node) -> usize {
    per_file.get(symbol.path.as_deref().unwrap_or("")).copied().unwrap_or(0)
}

/// An `Affects` edge `relink` found that its note doesn't name its symbol
/// specifically.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct StaleLink {
    pub edge_id: i64,
    pub note_id: i64,
    pub note: String,
    pub symbol: String,
}

/// Walks every memory's existing `Affects` edges (ingestion only ever adds
/// them) and returns those whose note fails `names_specifically` for its
/// symbol: mostly links the old word-only matcher made, but also any an
/// older `--llm-match` ingest kept for a note that describes a symbol
/// without naming it, which a re-ingest won't restore. With `apply`, deletes
/// them. Recomputed on every call, so an apply removes exactly what a
/// report run at the same moment lists.
pub fn relink(store: &dyn GraphStore, repo: &str, apply: bool) -> Result<Vec<StaleLink>> {
    let symbols = store.nodes_by_kind(repo, NodeKind::Symbol)?;
    let per_file = symbols_per_file(&symbols);
    let by_id: HashMap<i64, &agentops_graph::Node> = symbols.iter().map(|s| (s.id, s)).collect();
    let mut stale = Vec::new();
    for kind in [NodeKind::Gotcha, NodeKind::Decision, NodeKind::Note] {
        for note in store.nodes_by_kind(repo, kind)? {
            // The text ingest matched: title and body, not the tags line.
            let text = format!("{}\n{}", note.name.as_deref().unwrap_or(""), body_of(note.content.as_deref().unwrap_or("")));
            for edge in store.edges_from(repo, note.id)?.into_iter().filter(|e| e.relation == EdgeRelation::Affects) {
                let Some(symbol) = by_id.get(&edge.dst_id) else { continue };
                if !names_specifically(&text, symbol, file_count(&per_file, symbol)) {
                    let label = format!("{}::{}", symbol.path.as_deref().unwrap_or(""), symbol.name.as_deref().unwrap_or(""));
                    stale.push(StaleLink { edge_id: edge.id, note_id: note.id, note: note.name.clone().unwrap_or_default(), symbol: label });
                }
            }
        }
    }
    if apply && !stale.is_empty() {
        store.delete_edges_batch(repo, &stale.iter().map(|s| s.edge_id).collect::<Vec<_>>())?;
    }
    Ok(stale)
}

/// Fallback same-file symbol reference detection for files where
/// tree-sitter parsing failed (`ScannedFile.used_tree_sitter == false`) --
/// full-body word-boundary text matching, since there's no AST to walk in
/// that case. Only meant to be called for that fallback case; the
/// AST-precise `agentops_scanner::resolve_same_file_symbol_references` is
/// the primary path for every file tree-sitter successfully parsed. Purely
/// in-memory, no `GraphStore` round trip -- `scan.rs` already has this data
/// before persistence finishes. Self-matches excluded (a symbol's body
/// always contains its own name at least once; that's not a reference
/// worth an edge for).
pub fn match_same_file_references(symbols: &[(i64, &str, &str)], min_name_len: usize) -> Result<Vec<(i64, i64, usize)>> {
    let candidates: Vec<(i64, &str)> = symbols.iter().map(|(id, name, _)| (*id, *name)).collect();
    let mut pairs = Vec::new();
    for (from_id, _, source) in symbols {
        for (to_id, len) in match_names_in_text(&candidates, source, min_name_len)? {
            if to_id != *from_id {
                pairs.push((*from_id, to_id, len));
            }
        }
    }
    Ok(pairs)
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ConnectSummary {
    pub added: usize,
    pub reinforced: usize,
}

/// Connects `note_id` to every id in `targets` via `relation`. An edge that
/// already exists is **reinforced** (its weight bumped, see
/// `GraphStore::reinforce_edge`) rather than silently skipped, so a note
/// that keeps matching the same symbol across repeated ingestions (e.g.
/// every rescan) strengthens that relationship over time instead of the
/// second-and-later ingestions being a true no-op.
///
/// `bump_confirmed_at` is forwarded to `reinforce_edge` verbatim — see its
/// doc comment. Must be `false` for the automatic every-scan rematch and
/// `true` only for an explicit, human-initiated reinforcement.
pub fn connect_many(store: &dyn GraphStore, repo: &str, note_id: i64, targets: &[i64], relation: EdgeRelation, bump_confirmed_at: bool) -> Result<ConnectSummary> {
    let existing: HashMap<i64, i64> = store.edges_from(repo, note_id)?.into_iter().filter(|e| e.relation == relation).map(|e| (e.dst_id, e.id)).collect();
    let mut summary = ConnectSummary::default();
    for &target_id in targets {
        match existing.get(&target_id) {
            Some(&edge_id) => {
                store.reinforce_edge(repo, edge_id, bump_confirmed_at)?;
                summary.reinforced += 1;
            }
            None => {
                store.add_edge(repo, note_id, target_id, relation)?;
                summary.added += 1;
            }
        }
    }
    Ok(summary)
}

/// Picks which candidate symbols a note is actually about — the seam an
/// LLM-assisted re-ranker plugs into without `agentops-notes` itself
/// gaining a network dependency.
pub trait SymbolMatcher {
    fn match_symbols(&self, store: &dyn GraphStore, repo: &str, note_body: &str) -> Result<Vec<i64>>;
}

/// The cheap default matcher, as a `SymbolMatcher`.
pub struct WordBoundaryMatcher {
    pub min_name_len: usize,
}

impl Default for WordBoundaryMatcher {
    fn default() -> Self {
        Self { min_name_len: 4 }
    }
}

impl SymbolMatcher for WordBoundaryMatcher {
    fn match_symbols(&self, store: &dyn GraphStore, repo: &str, note_body: &str) -> Result<Vec<i64>> {
        Ok(match_symbols(store, repo, note_body, self.min_name_len)?.into_iter().map(|(id, _)| id).collect())
    }
}

#[derive(Debug, Default)]
pub struct IngestSummary {
    pub notes_seen: usize,
    pub notes_written: usize,
    pub edges_written: usize,
    pub edges_reinforced: usize,
    /// Node ids of the notes this ingest created or whose content it
    /// changed. `notes_written` counts every note seen, unchanged ones
    /// included (each is upserted in place).
    pub written_ids: Vec<i64>,
    /// Node ids of the notes this ingest created: no node had their key
    /// before. A file ingest records them as imported (H1).
    pub created_ids: Vec<i64>,
}

/// Starts the line `ingest_vault` appends to a note's node content to carry
/// its frontmatter tags into the graph (`Node` has no tags field, and a
/// column would need a migration in both stores). An HTML comment, so a
/// Markdown render hides it, and a hand-written body can't produce one by
/// accident. Lexical search sees the tag words too, which is intended.
pub const TAGS_MARKER: &str = "<!-- agentops:tags ";

/// `body` plus, when there are tags, a final `<!-- agentops:tags a, b -->`
/// line.
/// `content` (a note file) with its frontmatter `type:` set to `note_type`
/// (`gotcha`, `decision` or `knowledge`), added after the opening `---`
/// when the frontmatter has none. A file with no frontmatter gets one. Used
/// when a person changes a note's kind, so the next ingest reads the new
/// kind instead of recreating a node of the old one.
pub fn with_frontmatter_type(content: &str, note_type: &str) -> String {
    let Some(rest) = content.strip_prefix("---\n") else {
        return format!("---\ntype: {note_type}\n---\n\n{content}");
    };
    let Some(end) = rest.find("\n---") else {
        return format!("---\ntype: {note_type}\n---\n\n{content}");
    };
    let (front, after) = rest.split_at(end);
    let mut lines: Vec<String> = front.lines().filter(|l| !l.trim_start().starts_with("type:")).map(str::to_string).collect();
    lines.push(format!("type: {note_type}"));
    format!("---\n{}{after}", lines.join("\n"))
}

/// `content` with its frontmatter `title` set to `title` (double-quoted,
/// escaped the way `add_note` writes it), adding frontmatter if there is
/// none. Used to keep a renamed note's file and node in step.
pub fn with_frontmatter_title(content: &str, title: &str) -> String {
    let line = format!("title: \"{}\"", title.replace('\\', "\\\\").replace('"', "\\\""));
    let Some(rest) = content.strip_prefix("---\n") else {
        return format!("---\n{line}\n---\n\n{content}");
    };
    let Some(end) = rest.find("\n---") else {
        return format!("---\n{line}\n---\n\n{content}");
    };
    let (front, after) = rest.split_at(end);
    let mut lines: Vec<String> = vec![line];
    lines.extend(front.lines().filter(|l| !l.trim_start().starts_with("title:")).map(str::to_string));
    format!("---\n{}{after}", lines.join("\n"))
}

pub fn content_with_tags(body: &str, tags: &[String]) -> String {
    let tags: Vec<&str> = tags.iter().map(|t| t.trim()).filter(|t| !t.is_empty()).collect();
    if tags.is_empty() {
        return body.to_string();
    }
    format!("{body}\n\n{TAGS_MARKER}{} -->", tags.join(", "))
}

/// A node's content without the tags line `content_with_tags` appended: the
/// note's body, as ingest matched it.
pub fn body_of(content: &str) -> &str {
    let trimmed = content.trim_end();
    match trimmed.rsplit_once('\n') {
        Some((body, last)) if last.trim().starts_with(TAGS_MARKER) => body.trim_end(),
        None if trimmed.trim().starts_with(TAGS_MARKER) => "",
        _ => content,
    }
}

/// The tags `content_with_tags` stored in a node's content: only its last
/// line is read, and only if it is a tags marker.
pub fn tags_of(content: &str) -> Vec<String> {
    let Some(last) = content.trim_end().lines().last() else { return Vec::new() };
    let Some(list) = last.trim().strip_prefix(TAGS_MARKER).and_then(|rest| rest.strip_suffix("-->")) else { return Vec::new() };
    list.split(',').map(|t| t.trim().to_string()).filter(|t| !t.is_empty()).collect()
}

/// Ingests `notes` into `repo`'s graph: one node per `VaultNote`
/// (`Gotcha`/`Decision`/`Note` per its inferred type), matched to symbols
/// via `matcher` and connected via `Affects` edges (note → symbol,
/// preserving the direction `agentops-docgen` depends on).
///
/// Idempotent: a note's `path` is `vault:{source_path}` (disambiguates from
/// a scanned code file's path in the same `nodes` table) and its `name` is
/// its title, so `upsert_node`'s natural key updates an unchanged note in
/// place on re-ingestion instead of duplicating it.
///
/// `bump_confirmed_at` — see `connect_many`'s doc comment. Callers: the
/// automatic every-scan rematch (`scan::persist`) must pass `false`;
/// explicit single/import ingestion from `add_note`/`import_notes`
/// (`agentops-mcp/src/notes.rs`) passes `true`.
pub fn ingest_vault(store: &dyn GraphStore, repo: &str, notes: &[VaultNote], matcher: &dyn SymbolMatcher, bump_confirmed_at: bool) -> Result<IngestSummary> {
    let mut summary = IngestSummary { notes_seen: notes.len(), ..Default::default() };

    for note in notes {
        let vault_path = format!("vault:{}", note.source_path.to_string_lossy());
        let content = content_with_tags(&note.body, &note.tags);
        let before = store.find_node(repo, note.note_type.node_kind(), Some(&vault_path), Some(&note.title), None)?;
        let created = before.is_none();
        let changed = before.is_none_or(|n| n.content.as_deref() != Some(content.as_str()));
        let note_id = upsert_node(
            store,
            NewNode {
                kind: note.note_type.node_kind(),
                repo: repo.to_string(),
                path: Some(vault_path),
                name: Some(note.title.clone()),
                container: None,
                start_line: None,
                end_line: None,
                content: Some(content),
            },
        )?;
        summary.notes_written += 1;
        if created {
            summary.created_ids.push(note_id);
        }
        if changed {
            summary.written_ids.push(note_id);
        }

        // The title too: review and relink judge links on title + body.
        let targets = matcher.match_symbols(store, repo, &format!("{}\n{}", note.title, note.body))?;
        let connected = connect_many(store, repo, note_id, &targets, EdgeRelation::Affects, bump_confirmed_at)?;
        summary.edges_written += connected.added;
        summary.edges_reinforced += connected.reinforced;
    }

    Ok(summary)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_progress_title_is_classed_progress_by_words() {
        use agentops_graph::MemoryClass;
        for title in ["Documentation Viewer: shipped end-to-end, 2026-08-13", "agentops-cli implemented 2026-08-10", "Phase 2/3 live-verified against this repo", "Session 5 full design-parity redesign", "Milestone 3a finished at 15/20", "Confirmed requirements for the next feature"] {
            assert_eq!(heuristic_class(NodeKind::Note, title), (MemoryClass::Progress, true), "{title}");
        }
        for title in ["SQLite UPDATE silently no-ops when row doesn't exist", "ink color ramp was incomplete", "the real cost driver is Completeness-checker's tool calls", "Module 6 session correlation is protocol-native via session_id", "audit-plan council design: one chair"] {
            assert_eq!(heuristic_class(NodeKind::Note, title), (MemoryClass::Durable, false), "{title}");
        }
        assert_eq!(heuristic_class(NodeKind::Gotcha, "tool_response is an object, not a string -- hook_capture.rs shipped assuming the latter"), (MemoryClass::Durable, false), "a gotcha stays a warning");
    }
    use agentops_graph::SqliteGraphStore;

    fn write_note(dir: &Path, rel_path: &str, content: &str) {
        let full = dir.join(rel_path);
        std::fs::create_dir_all(full.parent().unwrap()).unwrap();
        std::fs::write(full, content).unwrap();
    }

    fn node(repo: &str, path: &str, name: &str) -> NewNode {
        NewNode { kind: NodeKind::Symbol, repo: repo.to_string(), path: Some(path.to_string()), name: Some(name.to_string()), container: None, start_line: Some(1), end_line: Some(2), content: Some("..".to_string()) }
    }

    #[test]
    fn tags_round_trip_through_node_content_and_only_the_final_marker_counts() {
        let content = content_with_tags("Body mentioning <!-- agentops:tags fake --> inline.", &["zoho".into(), " crm ".into(), "".into()]);
        assert!(content.ends_with("<!-- agentops:tags zoho, crm -->"), "{content}");
        assert_eq!(tags_of(&content), vec!["zoho", "crm"]);
        assert_eq!(content_with_tags("no tags", &[]), "no tags");
        assert!(tags_of("Body\n<!-- agentops:tags x -->\nmore text after").is_empty(), "a marker that isn't the last line is body text");
    }

    #[test]
    fn ingest_vault_stores_frontmatter_tags_in_the_node_content() {
        let dir = tempfile::tempdir().unwrap();
        write_note(dir.path(), "gotchas/zoho.md", "---\ntitle: \"Zoho duplicate contact\"\ntype: gotcha\ntags: [zoho, crm]\n---\n\nBody text here.\n");
        let notes = walk_vault(dir.path(), &HeuristicClassifier).unwrap();
        let store = SqliteGraphStore::open_in_memory().unwrap();
        ingest_vault(&store, "demo", &notes, &WordBoundaryMatcher::default(), false).unwrap();
        let node = store.nodes_by_kind("demo", agentops_graph::NodeKind::Gotcha).unwrap().remove(0);
        assert_eq!(tags_of(node.content.as_deref().unwrap()), vec!["zoho", "crm"]);
        assert!(node.content.unwrap().starts_with("Body text here."));
    }

    #[test]
    fn ingest_vault_lists_only_new_and_changed_notes_as_written() {
        let dir = tempfile::tempdir().unwrap();
        write_note(dir.path(), "gotchas/a.md", "---\ntitle: \"A\"\ntype: gotcha\n---\n\nFirst body.\n");
        write_note(dir.path(), "gotchas/b.md", "---\ntitle: \"B\"\ntype: gotcha\n---\n\nSecond body.\n");
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let ingest = || ingest_vault(&store, "demo", &walk_vault(dir.path(), &HeuristicClassifier).unwrap(), &WordBoundaryMatcher::default(), false).unwrap();
        assert_eq!(ingest().written_ids.len(), 2, "both are new");
        let again = ingest();
        assert_eq!((again.notes_written, again.written_ids.len()), (2, 0), "an unchanged note is upserted but not written");
        write_note(dir.path(), "gotchas/b.md", "---\ntitle: \"B\"\ntype: gotcha\n---\n\nSecond body, edited.\n");
        let b = store.nodes_by_kind("demo", NodeKind::Gotcha).unwrap().into_iter().find(|n| n.name.as_deref() == Some("B")).unwrap().id;
        assert_eq!(ingest().written_ids, vec![b]);
    }

    #[test]
    fn walk_vault_parses_frontmatter_title_type_tags_and_status() {
        let dir = tempfile::tempdir().unwrap();
        write_note(dir.path(), "gotchas/zoho.md", "---\ntitle: \"Zoho duplicate contact\"\ntype: gotcha\ntags: [zoho, crm]\nstatus: evergreen\n---\n\nBody text here.\n");

        let notes = walk_vault(dir.path(), &HeuristicClassifier).unwrap();
        assert_eq!(notes.len(), 1);
        assert_eq!(notes[0].title, "Zoho duplicate contact");
        assert_eq!(notes[0].note_type, NoteType::Gotcha);
        assert_eq!(notes[0].tags, vec!["zoho", "crm"]);
        assert_eq!(notes[0].status.as_deref(), Some("evergreen"), "status must actually be parsed now, not just documented");
        assert_eq!(notes[0].body, "Body text here.");
    }

    #[test]
    fn walk_vault_infers_type_from_parent_folder_when_frontmatter_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        write_note(dir.path(), "decisions/use-sqlite.md", "No frontmatter, just prose.\n");

        let notes = walk_vault(dir.path(), &HeuristicClassifier).unwrap();
        assert_eq!(notes[0].note_type, NoteType::Decision);
        assert_eq!(notes[0].title, "use-sqlite");
    }

    /// The actual point of this module: a note with NO organizational
    /// signal at all (no frontmatter, no folder convention) must still get
    /// a real classification from its content, not a silent Knowledge dump.
    #[test]
    fn walk_vault_classifies_freeform_gotcha_shaped_note_with_no_frontmatter_or_folder_signal() {
        let dir = tempfile::tempdir().unwrap();
        write_note(dir.path(), "NOTES.md", "There's a known issue where the cache silently returns stale data — this is a workaround until we fix it properly.\n");

        let notes = walk_vault(dir.path(), &HeuristicClassifier).unwrap();
        assert_eq!(notes[0].note_type, NoteType::Gotcha, "gotcha-shaped language must be classified as a gotcha even with zero structural signal");
    }

    #[test]
    fn walk_vault_classifies_freeform_decision_shaped_note_with_no_frontmatter_or_folder_signal() {
        let dir = tempfile::tempdir().unwrap();
        write_note(dir.path(), "README.md", "We decided to use SQLite instead of Postgres for the light tier, as a tradeoff favoring zero-infra deployment.\n");

        let notes = walk_vault(dir.path(), &HeuristicClassifier).unwrap();
        assert_eq!(notes[0].note_type, NoteType::Decision);
    }

    #[test]
    fn walk_vault_falls_back_to_first_h1_for_title_when_frontmatter_has_none() {
        let dir = tempfile::tempdir().unwrap();
        write_note(dir.path(), "knowledge/misc.md", "---\ntype: knowledge\n---\n\n# The Real Title\n\nBody.\n");

        let notes = walk_vault(dir.path(), &HeuristicClassifier).unwrap();
        assert_eq!(notes[0].title, "The Real Title");
        assert_eq!(notes[0].note_type, NoteType::Knowledge);
    }

    #[test]
    fn walk_vault_only_reads_markdown_files_recursively() {
        let dir = tempfile::tempdir().unwrap();
        write_note(dir.path(), "a/b/c/deep.md", "deep note\n");
        write_note(dir.path(), "notes.txt", "not markdown, must be ignored\n");

        let notes = walk_vault(dir.path(), &HeuristicClassifier).unwrap();
        assert_eq!(notes.len(), 1);
        assert!(notes[0].source_path.to_string_lossy().contains("deep.md"));
    }

    #[test]
    fn match_symbols_prefers_longer_more_specific_names_and_respects_min_len() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        upsert_node(&store, node("demo", "a.rs", "enrichZohoContact")).unwrap();
        upsert_node(&store, node("demo", "b.rs", "session")).unwrap();
        upsert_node(&store, node("demo", "c.rs", "id")).unwrap();

        let matches = match_symbols(&store, "demo", "Calls enrichZohoContact during `session()` id lookup.", 4).unwrap();
        let lens: Vec<_> = matches.iter().map(|(_, len)| *len).collect();
        assert_eq!(matches.len(), 2, "the 2-char name below min_name_len must be excluded: {matches:?}");
        assert!(lens.contains(&"enrichZohoContact".len()));
        assert!(lens.contains(&"session".len()));
    }

    #[test]
    fn match_symbols_drops_a_word_only_match() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        for i in 0..5 {
            upsert_node(&store, node("demo", "src/main.rs", &format!("helper_{i}"))).unwrap();
        }
        let command = upsert_node(&store, node("demo", "src/main.rs", "Command")).unwrap();
        let prose = "$ARGUMENTS is a Claude Code Command-only templating variable";
        assert!(match_symbols(&store, "demo", prose, 4).unwrap().is_empty(), "a word in prose is not the enum (gotcha 738688)");
        let cmdk = "Rendering `Command` (cmdk) throws; stubbed in `apps/web/vitest.setup.mts`";
        assert!(match_symbols(&store, "demo", cmdk, 4).unwrap().is_empty(), "another language's Command");
        let real = "Add the variant to the `Command` enum in main.rs";
        assert_eq!(match_symbols(&store, "demo", real, 4).unwrap().iter().map(|(id, _)| *id).collect::<Vec<_>>(), vec![command]);
    }

    fn note(store: &SqliteGraphStore, title: &str, body: &str) -> i64 {
        upsert_node(store, NewNode { kind: NodeKind::Gotcha, repo: "demo".into(), path: Some(format!("vault:{title}.md")), name: Some(title.into()), container: None, start_line: None, end_line: None, content: Some(body.into()) }).unwrap()
    }

    /// Links made before the stricter matcher: one false (prose only), one
    /// that names its symbol (as an LLM-assisted match would have kept).
    fn stale_and_real_links() -> (SqliteGraphStore, i64, i64) {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        for i in 0..5 {
            upsert_node(&store, node("demo", "src/main.rs", &format!("helper_{i}"))).unwrap();
        }
        let command = upsert_node(&store, node("demo", "src/main.rs", "Command")).unwrap();
        let false_note = note(&store, "cmdk polyfills", "Command palette components need ResizeObserver");
        let real_note = note(&store, "clap enum order", "New variants of `Command` go before Snippet");
        let stale = store.add_edge("demo", false_note, command, EdgeRelation::Affects).unwrap();
        let kept = store.add_edge("demo", real_note, command, EdgeRelation::Affects).unwrap();
        (store, stale, kept)
    }

    #[test]
    fn relink_report_lists_failing_existing_edges() {
        let (store, stale, _) = stale_and_real_links();
        let report = relink(&store, "demo", false).unwrap();
        assert_eq!(report.iter().map(|l| (l.edge_id, l.note.as_str(), l.symbol.as_str())).collect::<Vec<_>>(), vec![(stale, "cmdk polyfills", "src/main.rs::Command")]);
        assert_eq!(store.edges_from("demo", report[0].note_id).unwrap().len(), 1, "a report changes nothing");
    }

    #[test]
    fn relink_apply_keeps_an_llm_matched_edge_that_names_its_symbol() {
        let (store, stale, kept) = stale_and_real_links();
        assert_eq!(relink(&store, "demo", true).unwrap().len(), 1);
        let left: Vec<i64> = store.all_edges("demo").unwrap().into_iter().map(|e| e.id).collect();
        assert!(left.contains(&kept) && !left.contains(&stale));
    }

    #[test]
    fn a_file_with_a_line_number_still_counts_as_named() {
        let mut run = agentops_graph::Node { id: 1, kind: NodeKind::Symbol, repo: "demo".into(), path: Some("src/hook.rs".into()), name: Some("run".into()), container: None, start_line: None, end_line: None, content: None, curated: false, prominence: agentops_graph::NodeProminence::Full, curation_reason: None, last_touched_at: None, memory_class: Default::default(), class_until: None, applies_to: None, provenance: Default::default() };
        assert!(names_specifically("The `run` loop in `hook.rs:20` never exits", &run, 50));
        assert!(names_specifically("see src/hook.rs:20:4 where `run` spins", &run, 50));
        run.path = Some("src/other.rs".into());
        assert!(!names_specifically("The `run` loop in `hook.rs:20-31` never exits", &run, 50), "names only another file");
    }

    #[test]
    fn a_crate_qualified_path_names_a_top_level_type() {
        let node_type = agentops_graph::Node { id: 1, kind: NodeKind::Symbol, repo: "demo".into(), path: Some("agentops-core/crates/agentops-graph/src/lib.rs".into()), name: Some("Node".into()), container: None, start_line: None, end_line: None, content: None, curated: false, prominence: agentops_graph::NodeProminence::Full, curation_reason: None, last_touched_at: None, memory_class: Default::default(), class_until: None, applies_to: None, provenance: Default::default() };
        // Gotcha 679157's own wording.
        assert!(names_specifically("- `agentops_graph::Node` has no `created_at` field.", &node_type, 200));
        assert!(!names_specifically("- `agentops_scanner::Node` has no `created_at` field.", &node_type, 200), "another crate's Node");
        assert!(!names_specifically("match on `agentops_graph::NodeKind::Symbol`", &node_type, 200), "a sibling type");
        assert!(!names_specifically("see `myagentops_graph::Node`", &node_type, 200), "a crate whose name ends the same");
    }

    #[test]
    fn relink_ignores_the_tags_line_like_ingest_does() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        for i in 0..5 {
            upsert_node(&store, node("demo", "src/main.rs", &format!("helper_{i}"))).unwrap();
        }
        let command = upsert_node(&store, node("demo", "src/main.rs", "Command")).unwrap();
        // The body names the enum in main.rs; the tags line names another file.
        let tagged = note(&store, "clap enum order", &content_with_tags("New variants of `Command` go before Snippet in main.rs", &["see lib.rs".to_string()]));
        store.add_edge("demo", tagged, command, EdgeRelation::Affects).unwrap();
        assert!(relink(&store, "demo", false).unwrap().is_empty(), "the tags line must not flip the verdict");
        assert_eq!(body_of(&content_with_tags("body", &["t".to_string()])), "body");
        assert_eq!(body_of("no tags here"), "no tags here");
    }

    #[test]
    fn relink_apply_is_idempotent() {
        let (store, _, _) = stale_and_real_links();
        relink(&store, "demo", true).unwrap();
        assert!(relink(&store, "demo", true).unwrap().is_empty());
    }

    #[test]
    fn match_symbols_excludes_names_repeated_across_many_files_as_framework_noise() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        for path in ["a/route.js", "b/route.js", "c/route.js", "d/route.js"] {
            upsert_node(&store, node("demo", path, "POST")).unwrap();
        }
        upsert_node(&store, node("demo", "zoho.js", "enrichZohoContact")).unwrap();

        let matches = match_symbols(&store, "demo", "Sends a POST request that calls enrichZohoContact internally.", 4).unwrap();
        assert_eq!(matches.len(), 1, "POST must be excluded as framework noise: {matches:?}");
    }

    #[test]
    fn match_symbols_is_repo_scoped() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        upsert_node(&store, node("other-repo", "a.rs", "verify_token")).unwrap();

        let matches = match_symbols(&store, "demo", "Calls verify_token here.", 4).unwrap();
        assert!(matches.is_empty(), "a same-named symbol in a different repo must not match");
    }

    #[test]
    fn match_same_file_references_finds_a_word_boundary_mention() {
        let symbols = [(1_i64, "helper", "fn main() { helper(); }"), (2_i64, "helper", "")];
        let pairs = match_same_file_references(&symbols, 4).unwrap();
        assert_eq!(pairs.len(), 1);
        assert_eq!((pairs[0].0, pairs[0].1), (1, 2));
    }

    #[test]
    fn match_same_file_references_excludes_self_matches() {
        // Every symbol's own source trivially contains its own name --
        // that's not a reference worth an edge for.
        let symbols = [(1_i64, "factorial", "fn factorial(n: u64) -> u64 { n * factorial(n - 1) }")];
        assert!(match_same_file_references(&symbols, 4).unwrap().is_empty());
    }

    #[test]
    fn match_same_file_references_never_sees_cross_file_candidates() {
        // Candidates are only ever whatever's passed in this call -- no
        // store lookup, so cross-file leakage is impossible by construction,
        // not just by convention.
        let symbols = [(1_i64, "helper", "fn main() { helper(); }")];
        assert!(match_same_file_references(&symbols, 4).unwrap().is_empty(), "helper isn't in this slice's candidates, so it can't match");
    }

    #[test]
    fn match_same_file_references_respects_noise_and_min_len_filters() {
        let symbols = [(1_i64, "caller", "fn caller() { let id = 1; POST(); }"), (2_i64, "id", ""), (3_i64, "POST", ""), (4_i64, "POST", ""), (5_i64, "POST", ""), (6_i64, "POST", "")];
        let pairs = match_same_file_references(&symbols, 4).unwrap();
        assert!(pairs.is_empty(), "'id' below min_name_len and 'POST' repeated past MAX_NAME_OCCURRENCES must both be excluded: {pairs:?}");
    }

    #[test]
    fn connect_many_reinforces_instead_of_duplicating_an_existing_edge() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let note_id = store.add_node(NewNode { kind: NodeKind::Note, repo: "demo".into(), path: None, name: Some("n".into()), container: None, start_line: None, end_line: None, content: Some("x".into()) }).unwrap();
        let target_id = upsert_node(&store, node("demo", "a.rs", "f")).unwrap();

        let first = connect_many(&store, "demo", note_id, &[target_id], EdgeRelation::Affects, true).unwrap();
        let second = connect_many(&store, "demo", note_id, &[target_id], EdgeRelation::Affects, true).unwrap();

        assert_eq!(first, ConnectSummary { added: 1, reinforced: 0 });
        assert_eq!(second, ConnectSummary { added: 0, reinforced: 1 }, "re-connecting the same target must reinforce it, not duplicate or silently no-op");

        let edges = store.edges_from("demo", note_id).unwrap();
        assert_eq!(edges.len(), 1, "still exactly one edge, not duplicated");
        assert_eq!(edges[0].weight, 1.5, "the second call's reinforcement must have bumped the weight");
    }

    #[test]
    fn ingest_vault_creates_typed_nodes_and_affects_edges_from_note_to_symbol() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        upsert_node(&store, node("demo", "auth.rs", "verify_token")).unwrap();

        let notes = vec![VaultNote {
            title: "token bug".into(),
            note_type: NoteType::Gotcha,
            tags: vec![],
            status: None,
            body: "verify_token has an off-by-one bug.".into(),
            source_path: PathBuf::from("gotchas/token.md"),
        }];

        let matcher = WordBoundaryMatcher::default();
        let summary = ingest_vault(&store, "demo", &notes, &matcher, true).unwrap();

        assert_eq!(summary.notes_written, 1);
        assert_eq!(summary.edges_written, 1);
        let gotchas = store.nodes_by_kind("demo", NodeKind::Gotcha).unwrap();
        assert_eq!(gotchas.len(), 1);
        assert_eq!(gotchas[0].name.as_deref(), Some("token bug"));

        // Direction contract agentops-docgen depends on: note -> symbol.
        let symbol_id = store.nodes_by_kind("demo", NodeKind::Symbol).unwrap()[0].id;
        let edges = store.edges_from("demo", gotchas[0].id).unwrap();
        assert!(edges.iter().any(|e| e.dst_id == symbol_id && e.relation == EdgeRelation::Affects));
    }

    #[test]
    fn re_ingesting_an_unchanged_vault_updates_in_place_instead_of_duplicating() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let notes = vec![VaultNote { title: "n".into(), note_type: NoteType::Knowledge, tags: vec![], status: None, body: "body".into(), source_path: PathBuf::from("knowledge/n.md") }];
        let matcher = WordBoundaryMatcher::default();

        ingest_vault(&store, "demo", &notes, &matcher, true).unwrap();
        ingest_vault(&store, "demo", &notes, &matcher, true).unwrap();

        assert_eq!(store.nodes_by_kind("demo", NodeKind::Note).unwrap().len(), 1, "re-ingesting the same vault must not duplicate notes");
    }

    #[test]
    fn a_kind_change_rewrites_or_adds_the_frontmatter_type() {
        assert_eq!(with_frontmatter_type("---\ntitle: \"T\"\ntype: knowledge\ntags: [a]\n---\n\nBody\n", "gotcha"), "---\ntitle: \"T\"\ntags: [a]\ntype: gotcha\n---\n\nBody\n");
        assert_eq!(with_frontmatter_type("---\ntitle: \"T\"\n---\n\nBody\n", "decision"), "---\ntitle: \"T\"\ntype: decision\n---\n\nBody\n");
        assert_eq!(with_frontmatter_title("---\ntitle: \"old-slug\"\ntype: knowledge\n---\n\nBody\n", "Say \"hi\": now"), "---\ntitle: \"Say \\\"hi\\\": now\"\ntype: knowledge\n---\n\nBody\n");
        assert_eq!(with_frontmatter_title("Body\n", "T"), "---\ntitle: \"T\"\n---\n\nBody\n");
        assert_eq!(with_frontmatter_type("Body\n", "gotcha"), "---\ntype: gotcha\n---\n\nBody\n");
    }
}
