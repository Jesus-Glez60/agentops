//! `classify-origins` (H1): gives every memory that has no recorded origin
//! one, from the only evidence a store holds of how it was made. In order:
//!
//! 1. the `imported:memory-md` tag: a MEMORY.md import wrote it;
//! 2. the `proposed-by:consolidation` tag: consolidation wrote it;
//! 3. anything else: `legacy`, writer unknown.
//!
//! The tags are read with `origin_from_tags`, the rule `add_note` records
//! live. A `memory_written` event is no evidence of authorship: it is
//! logged for re-saves and reclassifications too (gotchas 460160, 479619),
//! and every write path since H1 records its origin when it creates a
//! memory. So most memories land in 3, which is the honest answer rather
//! than a guess. Only NULL origins are touched and `set_provenance` never
//! overwrites, so a second run changes nothing.

use std::collections::BTreeMap;

use agentops_graph::{GraphStore, Origin, Provenance};
use anyhow::Result;
use serde::Serialize;

/// What a run found (and, with `apply`, wrote): how many memories each rule
/// matched, by rule name.
#[derive(Debug, Default, Serialize, PartialEq)]
pub struct ClassifyOriginsReport {
    pub already_recorded: usize,
    pub by_rule: BTreeMap<&'static str, usize>,
    pub applied: bool,
}

pub fn classify_origins(store: &dyn GraphStore, repo: &str, apply: bool) -> Result<ClassifyOriginsReport> {
    let mut report = ClassifyOriginsReport { applied: apply, ..Default::default() };
    for &kind in agentops_graph::similarity::MEMORY_KINDS {
        for node in store.nodes_by_kind(repo, kind)? {
            if node.provenance.origin.is_some() {
                report.already_recorded += 1;
                continue;
            }
            let tags = agentops_notes::tags_of(node.content.as_deref().unwrap_or_default());
            let (rule, provenance) = match crate::notes::origin_from_tags(&tags) {
                Some(Origin::Consolidation) => ("consolidation tag", Provenance { agent: Some(crate::proposals::CONSOLIDATION_AGENT.into()), session: None, origin: Some(Origin::Consolidation) }),
                Some(origin) => ("import tag", Provenance { origin: Some(origin), ..Default::default() }),
                None => ("legacy", Provenance { origin: Some(Origin::Legacy), ..Default::default() }),
            };
            *report.by_rule.entry(rule).or_default() += 1;
            if apply {
                store.set_provenance(repo, node.id, &provenance)?;
            }
        }
    }
    Ok(report)
}

/// The report as a few lines for the terminal.
pub fn render(report: &ClassifyOriginsReport) -> String {
    let mut out = format!("{} memories already had an origin.\n", report.already_recorded);
    for (rule, n) in &report.by_rule {
        out += &format!("{rule}: {n}\n");
    }
    out += if report.applied { "Applied.\n" } else { "Dry run: nothing written. Run again with --apply to record these.\n" };
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::hooks::{ADD_NOTE_TOOL, MEMORY_WRITTEN};
    use agentops_graph::{upsert_node, NewNode, NodeKind, SqliteGraphStore};

    fn memory(store: &SqliteGraphStore, name: &str, tags: &[&str]) -> i64 {
        let tags: Vec<String> = tags.iter().map(|t| t.to_string()).collect();
        let content = agentops_notes::content_with_tags("body", &tags);
        upsert_node(store, NewNode { kind: NodeKind::Gotcha, repo: "r".into(), path: Some(format!("vault:{name}.md")), name: Some(name.into()), container: None, start_line: None, end_line: None, content: Some(content) }).unwrap()
    }

    #[test]
    fn each_rule_classifies_its_memories_a_dry_run_writes_nothing_and_a_second_apply_changes_nothing() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let proposal = memory(&store, "proposal", &[crate::proposals::PROPOSED_TAG]);
        let imported = memory(&store, "imported", &[crate::notes::IMPORTED_TAG]);
        let both = memory(&store, "both", &[crate::proposals::PROPOSED_TAG, crate::notes::IMPORTED_TAG]);
        let resaved = memory(&store, "resaved", &[]);
        let old = memory(&store, "old", &[]);
        let recorded = memory(&store, "recorded", &[]);
        let by_codex = Provenance { agent: Some("codex".into()), session: None, origin: Some(Origin::Agent) };
        store.set_provenance("r", recorded, &by_codex).unwrap();
        // The hook logs this for a re-save as well as a creation (gotcha 479619).
        store.record_session_event("r", "s1", ADD_NOTE_TOOL, &format!("ids {resaved}"), None, MEMORY_WRITTEN).unwrap();

        let dry = classify_origins(&store, "r", false).unwrap();
        assert_eq!(dry.by_rule, BTreeMap::from([("consolidation tag", 1), ("import tag", 2), ("legacy", 2)]));
        assert_eq!(dry.already_recorded, 1);
        assert_eq!(store.get_node("r", old).unwrap().unwrap().provenance, Provenance::default(), "a dry run writes nothing");

        classify_origins(&store, "r", true).unwrap();
        let provenance = |id: i64| store.get_node("r", id).unwrap().unwrap().provenance;
        assert_eq!(provenance(proposal).origin, Some(Origin::Consolidation));
        assert_eq!(provenance(imported), Provenance { origin: Some(Origin::Import), ..Default::default() });
        assert_eq!(provenance(both).origin, Some(Origin::Import), "the import tag wins, as it does live");
        assert_eq!(provenance(resaved), Provenance { origin: Some(Origin::Legacy), ..Default::default() }, "a re-save isn't authorship");
        assert_eq!(provenance(recorded), by_codex, "a recorded origin is never touched");

        let again = classify_origins(&store, "r", true).unwrap();
        assert_eq!((again.already_recorded, again.by_rule.len()), (6, 0));
    }
}
