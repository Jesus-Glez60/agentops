//! Stage 3: the decisions and gotchas behind the touched symbols — their
//! `Affects` edges first, then (when the store holds memory vectors) memories
//! close in meaning to the added lines.

use agentops_embeddings::Embedder;
use agentops_graph::{EdgeRelation, GraphStore, Node, NodeKind, NodeProminence};
use anyhow::Result;

/// Memories a review may cite. Unlike work recall's `recallable`, pinned
/// ones count: a pinned decision is exactly what a change should be checked
/// against.
pub fn eligible(node: &Node, today: &str) -> bool {
    matches!(node.kind, NodeKind::Gotcha | NodeKind::Decision) && matches!(node.prominence, NodeProminence::Full | NodeProminence::Pinned) && node.memory_class.recallable_at(today, node.class_until.as_deref())
}

/// The eligible memories with an `Affects` edge to `symbol` that name it
/// specifically (`names_specifically`), and how many `Affects` edges reach
/// it at all (a hub symbol has many). `file_symbols` is how many symbols
/// its file holds.
pub fn affects(store: &dyn GraphStore, repo: &str, symbol: &Node, file_symbols: usize, today: &str) -> Result<(Vec<Node>, usize)> {
    let mut out: Vec<Node> = Vec::new();
    let mut in_degree = 0;
    for edge in store.edges_to(repo, symbol.id)? {
        if edge.relation != EdgeRelation::Affects {
            continue;
        }
        in_degree += 1;
        if out.iter().any(|n| n.id == edge.src_id) {
            continue;
        }
        if let Some(note) = store.get_node(repo, edge.src_id)? {
            let text = format!("{}\n{}", note.name.as_deref().unwrap_or(""), note.content.as_deref().unwrap_or(""));
            if eligible(&note, today) && names_specifically(&text, symbol, file_symbols) {
                out.push(note);
            }
        }
    }
    Ok((out, in_degree))
}

/// A name a bare-word match can be trusted for: `snake_case` or with a
/// second capital (`ReviewConfig`). `Command`, `connect` or `proxy` are
/// also English words.
fn distinctive(name: &str) -> bool {
    name.contains('_') || name.chars().skip(1).any(|c| c.is_uppercase())
}

/// Files with at most this many symbols are named for their symbols: a note
/// on `proxy.ts` is about `proxy`, one on `main.rs` is not about every enum
/// in it.
const SMALL_FILE_SYMBOLS: usize = 3;

/// A name shorter than this that isn't distinctive (`repo`, `hook`, `run`)
/// is everyday vocabulary in notes, even in backticks: in backticks it
/// counts only when the note also names the symbol's file.
const SHORT_NAME: usize = 5;

fn is_source_ext(ext: &str) -> bool {
    matches!(ext, "rs" | "ts" | "tsx" | "mts" | "cts" | "js" | "jsx" | "mjs" | "cjs" | "py" | "go" | "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" | "cs")
}

/// The source files `text` names, by file name (`apps/web/vitest.setup.mts`
/// gives `vitest.setup.mts`).
fn files_named(text: &str) -> std::collections::HashSet<&str> {
    text.split(|c: char| c.is_whitespace() || "`'\"()[]<>,;".contains(c))
        .map(|token| token.trim_end_matches(['.', '\'', '!', '?', ':']))
        .filter(|token| token.rsplit_once('.').is_some_and(|(stem, ext)| !stem.is_empty() && is_source_ext(ext)))
        .map(|token| token.rsplit(['/', ':']).next().unwrap_or(token))
        .collect()
}

/// Whether `text` means `symbol` rather than merely containing its name as
/// a word, which is all an `Affects` edge proves (`WordBoundaryMatcher`).
/// A distinctive name is enough. Otherwise a note that names source files,
/// none of them the symbol's, is about other code; else any of: the name qualified by its own container; the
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
    let qualified = symbol.container.as_deref().is_some_and(|c| text.contains(&format!("{c}::{name}")) || text.contains(&format!("{c}.{name}")));
    let called = unqualified(text).into_iter().any(|i| text[i + name.len()..].starts_with('('));
    let file = !own_file.is_empty() && file_symbols <= SMALL_FILE_SYMBOLS && named.contains(own_file);
    in_backticks || qualified || called || file
}

/// Lines that say nothing about behaviour on their own: blank, imports,
/// comments, lone braces.
fn is_filler(line: &str) -> bool {
    let t = line.trim();
    t.is_empty() || t.len() <= 2 || ["use ", "import ", "from ", "#include", "using ", "//", "#", "/*", "*", "--", "mod ", "pub mod ", "pub use "].iter().any(|p| t.starts_with(p))
}

pub const MIN_CONTENT_LINES: usize = 3;

/// The added lines worth embedding, or `None` when fewer than
/// `MIN_CONTENT_LINES` remain: near-empty text matches unrelated memories
/// at a cosine near 0.56 (gotcha 213156).
pub fn content_query(lines: &[&str]) -> Option<String> {
    let kept: Vec<&str> = lines.iter().copied().filter(|l| !is_filler(l)).collect();
    (kept.len() >= MIN_CONTENT_LINES).then(|| kept.join("\n"))
}

/// Eligible gotchas and decisions whose cosine to `query` is at least
/// `floor`, best first. Scored by `similar_memories`, which computes cosine
/// from the vectors: `search_similar`'s distance is L2 on SQLite but cosine
/// distance on Postgres, so converting it scored unrelated memories ~0.95 on
/// hosted (gotcha: search_similar's distance means different things).
pub fn similar(store: &dyn GraphStore, repo: &str, embedder: &dyn Embedder, query: &str, floor: f32, today: &str) -> Result<Vec<(Node, f32)>> {
    let embedding = embedder.embed(query)?;
    Ok(agentops_graph::similarity::similar_memories(store, repo, &embedding, None, 10)?.into_iter().filter(|(node, cosine)| *cosine >= floor && eligible(node, today)).collect())
}

/// Days since the memory was created, else since its first recorded
/// version, else since it was last touched; `None` when none is known
/// (memories from before `created_at` on Postgres), never `age_days`' "very
/// old" `f64::MAX`.
pub fn age(store: &dyn GraphStore, node: &Node) -> Option<f64> {
    let created = store.created_at(&node.repo, &[node.id]).ok().and_then(|m| m.get(&node.id).cloned());
    let first = created.or_else(|| store.node_history(node.id).ok().and_then(|h| h.last().map(|v| v.valid_from.clone())));
    let days = agentops_graph::age_days(first.as_deref().or(node.last_touched_at.as_deref())?);
    (days < f64::MAX).then_some(days)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn imports_comments_and_blank_lines_do_not_make_a_query() {
        assert_eq!(content_query(&["use std::fmt;", "", "// note", "}", "let a = 1;"]), None);
        assert_eq!(content_query(&["use x;", "let a = load();", "a.save()?;", "Ok(a)"]).as_deref(), Some("let a = load();\na.save()?;\nOk(a)"));
    }

    fn symbol(path: &str, container: Option<&str>, name: &str) -> Node {
        Node { id: 1, kind: NodeKind::Symbol, repo: "r".into(), path: Some(path.into()), name: Some(name.into()), container: container.map(Into::into), start_line: None, end_line: None, content: None, curated: false, prominence: NodeProminence::Full, curation_reason: None, last_touched_at: None, memory_class: Default::default(), class_until: None, applies_to: None, provenance: Default::default() }
    }

    #[test]
    fn a_common_word_in_prose_or_another_languages_symbol_does_not_name_it() {
        let command = symbol("src/main.rs", None, "Command");
        assert!(!names_specifically("$ARGUMENTS is a Claude Code Command-only templating variable", &command, 400));
        assert!(!names_specifically("the `CommandDialog` needs a polyfill", &command, 400));
        assert!(!names_specifically("Rendering `Command` (cmdk) throws; stubbed in `apps/web/vitest.setup.mts`", &command, 400));
        assert!(names_specifically("add the variant to the `Command` enum in main.rs", &command, 400));
        assert!(names_specifically("clap's `Command::Review` arm", &command, 400));
        assert!(!names_specifically("main.rs dispatches every subcommand", &command, 400), "a hub file's name says nothing about one symbol");
    }

    #[test]
    fn qualified_called_and_distinctive_names_count() {
        let connect = symbol("src/cli.rs", Some("Client"), "connect");
        assert!(names_specifically("Client::connect retries once", &connect, 50));
        assert!(names_specifically("calling connect(url) twice deadlocks", &connect, 50));
        assert!(!names_specifically("every `connect()` replays the schema, see `tools.rs`", &connect, 50), "names only another file");
        assert!(names_specifically("`connect()` in `src/cli.rs` must not retry", &connect, 50));
        assert!(!names_specifically("reconnect(url) is different", &connect, 50));
        assert!(!names_specifically("the server could not connect to Postgres", &connect, 50));
        assert!(!names_specifically("this is `PostgresGraphStore::connect()`'s schema replay", &connect, 50), "another container's connect");
        assert!(names_specifically("distribute_via_ruler skips Gemini", &symbol("src/cli.rs", None, "distribute_via_ruler"), 50));
        assert!(names_specifically("proxy.ts's matcher must allowlist routes", &symbol("apps/web/src/proxy.ts", None, "proxy"), 1));
    }

    #[test]
    fn a_name_inside_a_command_or_path_or_a_short_common_name_in_backticks_does_not_count() {
        let hook = symbol("src/review_cmd.rs", None, "hook");
        assert!(!names_specifically("`hook-capture` opened stray graphs", &hook, 50));
        assert!(!names_specifically("the `hook` field is ignored", &hook, 50), "short and common");
        assert!(names_specifically("`hook` in review_cmd.rs reads stdin once", &hook, 50), "short, but its file is named");
        assert!(names_specifically("calling hook(path) twice prints twice", &hook, 50));
        let render = symbol("src/review_cmd.rs", None, "render");
        assert!(names_specifically("`render` drops the overflow line", &render, 50));
        assert!(!names_specifically("see `render-docs/index.md`", &render, 50));
    }

    #[test]
    fn no_history_and_no_touch_time_is_age_unknown_not_very_old() {
        let store = agentops_graph::SqliteGraphStore::open_in_memory().unwrap();
        let node = Node { id: 999, kind: NodeKind::Gotcha, repo: "r".into(), path: None, name: Some("g".into()), container: None, start_line: None, end_line: None, content: None, curated: false, prominence: NodeProminence::Full, curation_reason: None, last_touched_at: None, memory_class: Default::default(), class_until: None, applies_to: None, provenance: Default::default() };
        assert_eq!(age(&store, &node), None);
        assert_eq!(age(&store, &Node { last_touched_at: Some("garbage".into()), ..node }), None);
    }
}
