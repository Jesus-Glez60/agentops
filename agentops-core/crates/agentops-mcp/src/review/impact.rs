//! Stage 2: the indexed symbols a diff touches, plus their `References`
//! neighbours. The graph may lag the branch (the hook does not rescan), so
//! the new side of each file is parsed too: its symbols are matched to the
//! indexed ones by container and name, and the ones with no indexed match are
//! reported as not indexed yet.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use agentops_graph::{bounded_neighborhood, EdgeRelation, GraphStore, NeighborhoodQuery, Node, NodeKind, TraversalDirection};
use anyhow::Result;

use super::diff::FileHunks;
use super::finding::symbol_key;

/// An indexed symbol the diff touches.
#[derive(Debug, Clone)]
pub struct Touched {
    pub node: Node,
    pub key: String,
    /// The symbol's new-side source and inclusive line range when the file's
    /// new side was sent; otherwise the indexed content and lines.
    pub source: String,
    pub range: (i64, i64),
    /// How many indexed symbols its file holds.
    pub file_symbols: usize,
}

#[derive(Debug, Default)]
pub struct Impact {
    pub touched: Vec<Touched>,
    /// `path::name` of changed symbols with no indexed counterpart.
    pub not_indexed: Vec<String>,
    /// Neighbours over `References` (mostly same-file, gotcha 54261), not the
    /// touched symbols themselves.
    pub related: Vec<Node>,
}

const RELATED_CAP: usize = 30;

fn overlaps(range: (i64, i64), ranges: &[(i64, i64)]) -> bool {
    ranges.iter().any(|&(s, e)| range.0 <= e && s <= range.1)
}

/// Each item's ordinal among items with the same `(container, name)`, in
/// start-line order.
fn ordinals<'a>(items: impl Iterator<Item = (Option<&'a str>, &'a str, i64)>) -> Vec<usize> {
    let mut items: Vec<(usize, Option<&str>, &str, i64)> = items.enumerate().map(|(i, (c, n, l))| (i, c, n, l)).collect();
    let mut out = vec![0; items.len()];
    items.sort_by_key(|&(i, _, _, l)| (l, i));
    let mut seen: HashMap<(Option<&str>, &str), usize> = HashMap::new();
    for (i, c, n, _) in items {
        let next = seen.entry((c, n)).or_default();
        out[i] = *next;
        *next += 1;
    }
    out
}

pub fn impact(store: &dyn GraphStore, repo: &str, files: &[FileHunks], contents: &HashMap<String, String>) -> Result<Impact> {
    let mut out = Impact::default();
    let mut seen = HashSet::new();
    for file in files {
        let indexed: Vec<Node> = store.nodes_in_file(repo, &file.path)?.into_iter().filter(|n| n.kind == NodeKind::Symbol && n.name.is_some()).collect();
        let indexed_ordinals = ordinals(indexed.iter().map(|n| (n.container.as_deref(), n.name.as_deref().unwrap_or(""), n.start_line.unwrap_or(0))));
        let key_of = |i: usize| symbol_key(&file.path, indexed[i].container.as_deref(), indexed[i].name.as_deref().unwrap_or(""), indexed_ordinals[i]);
        let mut push = |i: usize, source: String, range: (i64, i64), out: &mut Impact| {
            if seen.insert(indexed[i].id) {
                out.touched.push(Touched { node: indexed[i].clone(), key: key_of(i), source, range, file_symbols: indexed.len() });
            }
        };

        let language = Path::new(&file.path).extension().and_then(|e| e.to_str()).and_then(agentops_scanner::Language::from_extension);
        match (contents.get(&file.path), language) {
            (Some(content), Some(language)) => {
                let (symbols, precise) = agentops_scanner::extract_symbols(language, content);
                let new_ordinals = ordinals(symbols.iter().map(|s| (s.container.as_deref(), s.name.as_str(), s.start_line as i64)));
                for (j, symbol) in symbols.iter().enumerate() {
                    let range = (symbol.start_line as i64, symbol.end_line as i64);
                    if !overlaps(range, &file.ranges) {
                        continue;
                    }
                    // The regex fallback has no container and loose ranges
                    // (`precise == false`): match it on the name alone.
                    let found = (0..indexed.len()).find(|&i| indexed[i].name.as_deref() == Some(symbol.name.as_str()) && (!precise || (indexed[i].container.as_deref() == symbol.container.as_deref() && indexed_ordinals[i] == new_ordinals[j])));
                    match found {
                        Some(i) => push(i, symbol.source.clone(), range, &mut out),
                        None => out.not_indexed.push(format!("{}::{}", file.path, symbol.name)),
                    }
                }
            }
            _ => {
                for i in 0..indexed.len() {
                    let range = (indexed[i].start_line.unwrap_or(0), indexed[i].end_line.unwrap_or(0));
                    if overlaps(range, &file.ranges) {
                        push(i, indexed[i].content.clone().unwrap_or_default(), range, &mut out);
                    }
                }
            }
        }
    }

    let seeds: Vec<i64> = out.touched.iter().map(|t| t.node.id).collect();
    if !seeds.is_empty() {
        let hood = bounded_neighborhood(store, repo, NeighborhoodQuery { seed_ids: &seeds, relations: &[EdgeRelation::References], direction: TraversalDirection::Both, max_depth: 1, kind_filter: &[NodeKind::Symbol], cap: RELATED_CAP + seeds.len() })?;
        out.related = hood.nodes.into_iter().filter(|(n, _)| !seen.contains(&n.id)).map(|(n, _)| n).take(RELATED_CAP).collect();
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentops_graph::{NewNode, SqliteGraphStore};

    fn symbol(store: &SqliteGraphStore, path: &str, container: Option<&str>, name: &str, lines: (i64, i64)) -> i64 {
        store.add_node(NewNode { kind: NodeKind::Symbol, repo: "r".into(), path: Some(path.into()), name: Some(name.into()), container: container.map(Into::into), start_line: Some(lines.0), end_line: Some(lines.1), content: Some(format!("fn {name}() {{}}")) }).unwrap()
    }

    fn hunks(path: &str, ranges: Vec<(i64, i64)>) -> Vec<FileHunks> {
        vec![FileHunks { path: path.into(), ranges, added: vec![] }]
    }

    #[test]
    fn without_new_side_content_the_indexed_lines_decide() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        symbol(&store, "a.py", None, "one", (1, 3));
        let two = symbol(&store, "a.py", None, "two", (5, 9));
        let got = impact(&store, "r", &hunks("a.py", vec![(6, 6)]), &HashMap::new()).unwrap();
        assert_eq!(got.touched.iter().map(|t| t.node.id).collect::<Vec<_>>(), vec![two]);
        assert_eq!(got.touched[0].key, "a.py||two|0");
    }

    #[test]
    fn the_new_side_is_matched_by_container_and_ordinal_and_new_symbols_are_reported() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let a_new = symbol(&store, "m.rs", Some("A"), "new", (2, 2));
        symbol(&store, "m.rs", Some("B"), "new", (5, 5));
        // The new side shifted everything down two lines and added `fresh`.
        let content = "\n\nimpl A {\n    fn new() {}\n}\nimpl B {\n    fn new() {}\n}\nfn fresh() {}\n";
        let contents = HashMap::from([("m.rs".to_string(), content.to_string())]);
        let got = impact(&store, "r", &hunks("m.rs", vec![(4, 4), (9, 9)]), &contents).unwrap();
        assert_eq!(got.touched.iter().map(|t| t.node.id).collect::<Vec<_>>(), vec![a_new]);
        assert_eq!(got.not_indexed, vec!["m.rs::fresh".to_string()]);
    }

    #[test]
    fn ordinals_count_per_container_and_name_by_line() {
        assert_eq!(ordinals([(None, "f", 9), (None, "f", 1), (Some("X"), "f", 5)].into_iter()), vec![1, 0, 0]);
    }
}
