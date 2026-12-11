//! Stage 4: "attention" findings, one per memory that governs code the diff
//! touches. Without a judge (R2) these can't say the change is wrong, only
//! which recorded decisions and gotchas it should be checked against, so they
//! are `info`.

use std::collections::HashSet;

use agentops_graph::{Node, NodeProminence};

use super::finding::{fingerprint, memory_key, Evidence, Finding};
use super::impact::Touched;

/// A memory reached from a touched symbol.
pub struct Hit {
    pub memory: Node,
    pub age_days: Option<f64>,
    /// `affects`, or `similar 0.81`.
    pub via: String,
}

pub struct Caps {
    pub per_symbol: usize,
    pub per_run: usize,
}

pub fn evidence_for(hit: &Hit) -> Evidence {
    let title = hit.memory.name.clone().unwrap_or_default();
    Evidence { key: memory_key(hit.memory.kind.as_db_str(), &title), title, prominence: format!("{:?}", hit.memory.prominence), age_days: hit.age_days, via: hit.via.clone() }
}

/// Pinned first, then reached by an edge before by similarity, then newest.
fn rank(hit: &Hit) -> (bool, bool, i64) {
    (hit.memory.prominence != NodeProminence::Pinned, !hit.via.starts_with("affects"), hit.age_days.map_or(i64::MAX, |d| d as i64))
}

/// Findings for `touched` (each paired with its hits), capped per symbol and
/// per run (test symbols last), plus how many were cut. A memory is cited once per run, on the
/// first symbol that reaches it: a hub file's notes otherwise repeat on
/// every symbol in it (gotcha 213157).
pub fn attention(touched: &[(Touched, Vec<Hit>)], caps: &Caps) -> (Vec<Finding>, usize) {
    let mut cited: HashSet<i64> = HashSet::new();
    let mut out = Vec::new();
    let mut overflow = 0;
    // Test symbols last, so the per-run cap cuts their findings first: a
    // memory about a test helper is rarely what a push needs to see.
    let mut order: Vec<&(Touched, Vec<Hit>)> = touched.iter().collect();
    order.sort_by_key(|(t, _)| t.test);
    for (symbol, hits) in order {
        let mut hits: Vec<&Hit> = hits.iter().filter(|h| !cited.contains(&h.memory.id)).collect();
        hits.sort_by_key(|h| rank(h));
        for (n, hit) in hits.into_iter().enumerate() {
            cited.insert(hit.memory.id);
            if n >= caps.per_symbol || out.len() >= caps.per_run {
                overflow += 1;
                continue;
            }
            let category = hit.memory.kind.as_db_str().to_string();
            let evidence = evidence_for(hit);
            let name = symbol.node.name.clone().unwrap_or_default();
            let message = format!("`{name}` is governed by {category} \"{}\" ({}): check the change against it.", evidence.title, hit.via);
            out.push(Finding {
                fingerprint: fingerprint(&category, "attention", &symbol.key, &[evidence.key.as_str()]),
                category,
                rule: "attention".into(),
                severity: "info".into(),
                symbol_key: symbol.key.clone(),
                symbol: name,
                path: symbol.node.path.clone().unwrap_or_default(),
                line: Some(symbol.range.0),
                message,
                evidence: vec![evidence],
            });
        }
    }
    (out, overflow)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentops_graph::{MemoryClass, NodeKind, Provenance};

    fn node(id: i64, kind: NodeKind, name: &str, prominence: NodeProminence) -> Node {
        Node { id, kind, repo: "r".into(), path: Some("a.rs".into()), name: Some(name.into()), container: None, start_line: Some(1), end_line: Some(5), content: None, curated: false, prominence, curation_reason: None, last_touched_at: None, memory_class: MemoryClass::Durable, class_until: None, applies_to: None, provenance: Provenance::default() }
    }

    fn touched(id: i64, name: &str) -> Touched {
        Touched { node: node(id, NodeKind::Symbol, name, NodeProminence::Full), key: format!("a.rs||{name}|0"), source: String::new(), range: (1, 5), file_symbols: 1, test: false }
    }

    fn hit(id: i64, prominence: NodeProminence, age: Option<f64>) -> Hit {
        Hit { memory: node(id, NodeKind::Gotcha, &format!("gotcha {id}"), prominence), age_days: age, via: "affects".into() }
    }

    #[test]
    fn caps_cut_and_count_and_pinned_comes_first() {
        let symbols = vec![(touched(1, "f"), vec![hit(10, NodeProminence::Full, Some(1.0)), hit(11, NodeProminence::Pinned, Some(90.0)), hit(12, NodeProminence::Full, None)]), (touched(2, "g"), vec![hit(13, NodeProminence::Full, Some(2.0))])];
        let (findings, overflow) = attention(&symbols, &Caps { per_symbol: 2, per_run: 2 });
        assert_eq!(findings.iter().map(|f| f.evidence[0].title.as_str()).collect::<Vec<_>>(), vec!["gotcha 11", "gotcha 10"]);
        assert_eq!(overflow, 2);
    }

    #[test]
    fn a_test_symbols_findings_are_cut_before_real_codes() {
        let mut test = touched(1, "helper");
        test.test = true;
        let symbols = vec![(test, vec![hit(10, NodeProminence::Pinned, None)]), (touched(2, "real"), vec![hit(11, NodeProminence::Full, None)])];
        let (findings, overflow) = attention(&symbols, &Caps { per_symbol: 3, per_run: 1 });
        assert_eq!((findings[0].symbol.as_str(), overflow), ("real", 1));
    }

    #[test]
    fn a_memory_on_several_touched_symbols_is_cited_once() {
        let symbols = vec![(touched(1, "f"), vec![hit(10, NodeProminence::Full, None)]), (touched(2, "g"), vec![hit(10, NodeProminence::Full, None)])];
        let (findings, overflow) = attention(&symbols, &Caps { per_symbol: 3, per_run: 15 });
        assert_eq!(findings.len(), 1);
        assert_eq!(overflow, 0);
    }
}
