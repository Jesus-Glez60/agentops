//! `classify-origins` (H1): gives every memory that has no recorded origin
//! one, from the only evidence a store holds of how it was made. In order:
//!
//! 1. the `proposed-by:consolidation` tag: consolidation wrote it;
//! 2. the `imported:memory-md` tag: a MEMORY.md import wrote it;
//! 3. an `add_note` the PostToolUse hook saw (`memory_written`, whose
//!    tool is `add_note` -- reclassifying a memory logs the same event and
//!    isn't authorship, gotcha 460160): Claude Code wrote it, in the
//!    earliest such session;
//! 4. anything else: `legacy`, writer unknown.
//!
//! Most memories land in 4: hook events exist for few sessions (gotcha
//! 195365), which is the honest answer rather than a guess. Only NULL
//! origins are touched and `set_provenance` never overwrites, so a second
//! run changes nothing.

use std::collections::{BTreeMap, HashMap};

use agentops_graph::{GraphStore, Origin, Provenance};
use anyhow::Result;
use serde::Serialize;

use crate::hooks::{ADD_NOTE_TOOL, CLAUDE_CODE_AGENT, MEMORY_WRITTEN};

/// What a run found (and, with `apply`, wrote): how many memories each rule
/// matched, by rule name.
#[derive(Debug, Default, Serialize, PartialEq)]
pub struct ClassifyOriginsReport {
    pub already_recorded: usize,
    pub by_rule: BTreeMap<&'static str, usize>,
    pub applied: bool,
}

pub fn classify_origins(store: &dyn GraphStore, repo: &str, apply: bool) -> Result<ClassifyOriginsReport> {
    // The earliest session whose `add_note` the hook saw write each node.
    let mut first_writer: HashMap<i64, (String, String)> = HashMap::new();
    for e in store.session_events_for_repo(repo, Some(MEMORY_WRITTEN))?.into_iter().filter(|e| e.tool_name == ADD_NOTE_TOOL) {
        for id in crate::hooks::parse_injected(&e.description) {
            let entry = first_writer.entry(id).or_insert_with(|| (e.created_at.clone(), e.session_id.clone()));
            if e.created_at < entry.0 {
                *entry = (e.created_at.clone(), e.session_id.clone());
            }
        }
    }

    let mut report = ClassifyOriginsReport { applied: apply, ..Default::default() };
    for &kind in agentops_graph::similarity::MEMORY_KINDS {
        for node in store.nodes_by_kind(repo, kind)? {
            if node.provenance.origin.is_some() {
                report.already_recorded += 1;
                continue;
            }
            let tags = agentops_notes::tags_of(node.content.as_deref().unwrap_or_default());
            let (rule, provenance) = if tags.iter().any(|t| t == crate::proposals::PROPOSED_TAG) {
                ("consolidation tag", Provenance { agent: Some(crate::proposals::CONSOLIDATION_AGENT.into()), session: None, origin: Some(Origin::Consolidation) })
            } else if tags.iter().any(|t| t == crate::notes::IMPORTED_TAG) {
                ("import tag", Provenance { origin: Some(Origin::Import), ..Default::default() })
            } else if let Some((_, session)) = first_writer.get(&node.id) {
                ("add_note seen by the hook", Provenance { agent: Some(CLAUDE_CODE_AGENT.into()), session: Some(session.clone()), origin: Some(Origin::Agent) })
            } else {
                ("legacy", Provenance { origin: Some(Origin::Legacy), ..Default::default() })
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
        let written = memory(&store, "written", &[]);
        let reclassified = memory(&store, "reclassified", &[]);
        let old = memory(&store, "old", &[]);
        let recorded = memory(&store, "recorded", &[]);
        let by_codex = Provenance { agent: Some("codex".into()), session: None, origin: Some(Origin::Agent) };
        store.set_provenance("r", recorded, &by_codex).unwrap();
        store.record_session_event("r", "s1", ADD_NOTE_TOOL, &format!("ids {written}"), None, MEMORY_WRITTEN).unwrap();
        store.record_session_event("r", "s2", ADD_NOTE_TOOL, &format!("ids {written}"), None, MEMORY_WRITTEN).unwrap();
        store.record_session_event("r", "s1", "mcp__agentops__set_memory_class", &format!("ids {reclassified}"), None, MEMORY_WRITTEN).unwrap();

        let dry = classify_origins(&store, "r", false).unwrap();
        assert_eq!(dry.by_rule, BTreeMap::from([("consolidation tag", 1), ("import tag", 1), ("add_note seen by the hook", 1), ("legacy", 2)]));
        assert_eq!(dry.already_recorded, 1);
        assert_eq!(store.get_node("r", old).unwrap().unwrap().provenance, Provenance::default(), "a dry run writes nothing");

        classify_origins(&store, "r", true).unwrap();
        let provenance = |id: i64| store.get_node("r", id).unwrap().unwrap().provenance;
        assert_eq!(provenance(proposal).origin, Some(Origin::Consolidation));
        assert_eq!(provenance(imported), Provenance { origin: Some(Origin::Import), ..Default::default() });
        assert_eq!(provenance(written), Provenance { agent: Some(CLAUDE_CODE_AGENT.into()), session: Some("s1".into()), origin: Some(Origin::Agent) }, "the earliest session wrote it");
        assert_eq!(provenance(reclassified).origin, Some(Origin::Legacy), "a reclassification isn't authorship");
        assert_eq!(provenance(recorded), by_codex, "a recorded origin is never touched");

        let again = classify_origins(&store, "r", true).unwrap();
        assert_eq!((again.already_recorded, again.by_rule.len()), (6, 0));
    }
}
