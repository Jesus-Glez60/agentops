//! Stage 5: the evidence pack a judge reads — in R1 the Claude Code session
//! that called `review_changes`. Repo text is framed as data
//! (`wrap_repo_content`) and every excerpt is cut to a token budget.

use agentops_graph::Node;
use agentops_llm::{count_tokens, truncate_to_tokens};
use serde_json::{json, Value};

use super::checks::Hit;
use super::diff::FileHunks;
use super::finding::{memory_key, Finding};
use super::impact::Touched;

const EXCERPT_TOKENS: usize = 400;
const MEMORY_TOKENS: usize = 300;

fn cut(text: &str, tokens: usize) -> String {
    if count_tokens(text) <= tokens { text.to_string() } else { format!("{}\n… (cut)", truncate_to_tokens(text, tokens)) }
}

/// The JSON Schema a judge's findings must follow. `evidence_ids` must come
/// from the pack's `allowed_evidence_ids`, or the finding is dropped.
pub fn findings_schema() -> Value {
    json!({
        "type": "object",
        "required": ["findings"],
        "properties": {"findings": {"type": "array", "items": {
            "type": "object",
            "required": ["category", "severity", "symbol_key", "message", "evidence_ids"],
            "properties": {
                "category": {"enum": ["decision", "gotcha", "duplication", "logic", "drift"]},
                "severity": {"enum": ["info", "warning", "error"]},
                "symbol_key": {"type": "string"},
                "message": {"type": "string"},
                "evidence_ids": {"type": "array", "minItems": 1, "items": {"type": "string"}},
                "suggested_fix": {"type": "string"}
            }
        }}}
    })
}

/// The pack, and the evidence keys a finding may cite: the touched symbols'
/// `symbol:` keys and the memories' keys.
pub fn build(files: &[FileHunks], touched: &[(Touched, Vec<Hit>)], related: &[Node], findings: &[Finding], max_tokens: usize) -> (Value, Vec<String>) {
    let mut allowed: Vec<String> = Vec::new();
    let hunks: Vec<Value> = files.iter().map(|f| {
        let added = f.added.iter().map(|(n, l)| format!("{n}: {l}")).collect::<Vec<_>>().join("\n");
        json!({"path": f.path, "ranges": f.ranges, "added": agentops_security::wrap_repo_content(&f.path, &cut(&added, EXCERPT_TOKENS))})
    }).collect();
    let symbols: Vec<Value> = touched.iter().map(|(t, _)| {
        allowed.push(format!("symbol:{}", t.key));
        json!({"id": format!("symbol:{}", t.key), "path": t.node.path, "name": t.node.name, "container": t.node.container, "lines": [t.range.0, t.range.1], "source": agentops_security::wrap_repo_content(t.node.path.as_deref().unwrap_or(""), &cut(&t.source, EXCERPT_TOKENS))})
    }).collect();
    let mut memories: Vec<Value> = Vec::new();
    for (t, hits) in touched {
        for hit in hits {
            let title = hit.memory.name.clone().unwrap_or_default();
            let key = memory_key(hit.memory.kind.as_db_str(), &title);
            if allowed.contains(&key) {
                continue;
            }
            allowed.push(key.clone());
            memories.push(json!({"id": key, "kind": hit.memory.kind.as_db_str(), "title": title, "prominence": format!("{:?}", hit.memory.prominence), "age_days": hit.age_days.map(|d| d.round()), "age": if hit.age_days.is_none() { Some("age unknown") } else { None }, "reached_from": t.key, "via": hit.via, "body": cut(hit.memory.content.as_deref().unwrap_or(""), MEMORY_TOKENS)}));
        }
    }
    let mut related: Vec<Value> = related.iter().map(|n| json!({"path": n.path, "name": n.name, "source": agentops_security::wrap_repo_content(n.path.as_deref().unwrap_or(""), &cut(n.content.as_deref().unwrap_or(""), EXCERPT_TOKENS / 2))})).collect();

    let pack = |related: &[Value]| json!({
        "hunks": hunks, "symbols": symbols, "related_symbols_mostly_same_file": related, "memories": memories,
        "attention_findings": findings, "schema": findings_schema(), "allowed_evidence_ids": allowed,
    });
    // Over budget: related excerpts go first, from the end.
    let mut out = pack(&related);
    while count_tokens(&out.to_string()) > max_tokens && !related.is_empty() {
        related.pop();
        out = pack(&related);
    }
    (out, allowed.clone())
}
