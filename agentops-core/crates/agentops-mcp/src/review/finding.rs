//! Stage 8's identity and evidence rule: a finding's fingerprint is built
//! from what it is about, never where it sits or how it is worded, so a
//! reaction to it carries across runs, entry points and stores.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};

/// One piece of evidence a finding cites.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Evidence {
    /// Store-independent: `<kind>:<title slug>` for a memory, `symbol:<symbol key>`
    /// for code. Never a row id, which differs between `graph.db` and Postgres
    /// (gotcha 450304).
    pub key: String,
    pub title: String,
    /// `Pinned` or `Full` for a memory; empty for a symbol.
    pub prominence: String,
    /// `None` is "age unknown": no history and no `last_touched_at`, which is
    /// always the case on Postgres today.
    pub age_days: Option<f64>,
    /// How the memory was reached: `affects` (an `Affects` edge to the symbol)
    /// or `similar 0.81`.
    pub via: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Finding {
    pub fingerprint: String,
    /// `decision` or `gotcha` in R1.
    pub category: String,
    pub rule: String,
    pub severity: String,
    pub symbol_key: String,
    pub symbol: String,
    pub path: String,
    pub line: Option<i64>,
    pub message: String,
    pub evidence: Vec<Evidence>,
}

/// `path|container|name|ordinal`: `ordinal` is the symbol's place among the
/// file's symbols with the same container and name, by start line, so two
/// `forward`s in different impl blocks of one file differ (gotcha 54079).
pub fn symbol_key(path: &str, container: Option<&str>, name: &str, ordinal: usize) -> String {
    format!("{path}|{}|{name}|{ordinal}", container.unwrap_or(""))
}

pub fn memory_key(kind: &str, title: &str) -> String {
    format!("{kind}:{}", crate::notes::slug(title))
}

/// SHA-256 of the category, rule, symbol key and sorted evidence keys.
pub fn fingerprint(category: &str, rule: &str, symbol_key: &str, evidence_keys: &[&str]) -> String {
    let mut keys = evidence_keys.to_vec();
    keys.sort_unstable();
    keys.dedup();
    let text = format!("{category}\n{rule}\n{symbol_key}\n{}", keys.join("\n"));
    agentops_security::api_key::sha256_hex(text.as_bytes())
}

/// The evidence rule: a finding citing nothing, or citing a key outside
/// `allowed`, is dropped; the rest are kept once per fingerprint (one
/// batch must not upsert a key twice, gotcha 54078). Every path that
/// produces findings ends here.
pub fn admit(findings: Vec<Finding>, allowed: &HashSet<String>) -> Vec<Finding> {
    let mut seen = HashSet::new();
    findings.into_iter().filter(|f| !f.evidence.is_empty() && f.evidence.iter().all(|e| allowed.contains(&e.key)) && seen.insert(f.fingerprint.clone())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn evidence(key: &str) -> Evidence {
        Evidence { key: key.to_string(), title: key.to_string(), prominence: "Full".into(), age_days: None, via: "affects".into() }
    }

    fn finding(fp: &str, evidence: Vec<Evidence>) -> Finding {
        Finding { fingerprint: fp.into(), category: "gotcha".into(), rule: "attention".into(), severity: "info".into(), symbol_key: "a|b|c|0".into(), symbol: "c".into(), path: "a".into(), line: Some(1), message: "m".into(), evidence }
    }

    #[test]
    fn fingerprint_ignores_evidence_order_and_duplicates() {
        assert_eq!(fingerprint("gotcha", "attention", "k", &["b", "a"]), fingerprint("gotcha", "attention", "k", &["a", "b", "a"]));
    }

    #[test]
    fn same_named_methods_in_two_impl_blocks_get_different_fingerprints() {
        let first = symbol_key("lora.rs", Some("LoraAdapter"), "forward", 0);
        let second = symbol_key("lora.rs", Some("LoraAdapter"), "forward", 1);
        assert_ne!(fingerprint("gotcha", "attention", &first, &["gotcha:x"]), fingerprint("gotcha", "attention", &second, &["gotcha:x"]));
    }

    #[test]
    fn memory_keys_use_the_title_slug_not_a_row_id() {
        assert_eq!(memory_key("decision", "Use the Wrapper!"), "decision:use-the-wrapper");
    }

    #[test]
    fn a_finding_with_no_evidence_or_unknown_evidence_is_dropped() {
        let allowed: HashSet<String> = ["gotcha:known".to_string()].into();
        let kept = admit(vec![finding("1", vec![]), finding("2", vec![evidence("gotcha:unknown")]), finding("3", vec![evidence("gotcha:known")]), finding("3", vec![evidence("gotcha:known")])], &allowed);
        assert_eq!(kept.iter().map(|f| f.fingerprint.as_str()).collect::<Vec<_>>(), vec!["3"]);
    }
}
