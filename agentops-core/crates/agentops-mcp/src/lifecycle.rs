//! A repo's lifecycle (H6): `active`, `sunset`, `deprecated` or `archived`,
//! changed only by the `set_repo_lifecycle` tool. `sunset` and
//! `deprecated` are labels; `archived` freezes the repo: nothing scans
//! into it (`persist_impl` refuses, and a hosted indexing job stops before
//! it clones). Recall is per repo, so archiving doesn't touch ranking; a
//! repo's portable knowledge outlives it by being copied into personal
//! memories after `review_repo`.

use std::path::Path;

use std::collections::HashMap;

use agentops_graph::{EdgeRelation, GraphStore, MemoryClass, NodeKind, RepoLifecycle};
use anyhow::Result;

/// The personal connection's repo (hosted): it can't be archived or
/// reviewed into itself.
pub fn is_personal(repo: &str) -> bool {
    repo == crate::hooks::PERSONAL_PATH || repo.starts_with("personal--")
}

/// What a refused scan of an archived repo says.
pub fn archived_refusal(repo: &str) -> String {
    format!("repo {repo} is archived; set_repo_lifecycle it back to active to scan")
}

/// Refuses a write into an archived repo.
pub fn ensure_writable(store: &dyn GraphStore, repo: &str) -> Result<()> {
    if store.repo_lifecycle(repo)?.is_some_and(|r| r.state == RepoLifecycle::Archived) {
        anyhow::bail!("{}", archived_refusal(repo));
    }
    Ok(())
}

/// Whether `repo` (checked out at `path`) is archived, opening a store only
/// where one already exists (Postgres, or a local graph on disk): a check
/// before a first clone writes nothing.
pub fn is_archived_at(path: &Path, repo: &str) -> Result<bool> {
    if std::env::var_os("AGENTOPS_DATABASE_URL").is_none() && !agentops_store_open::graph_db_path(path).exists() {
        return Ok(false);
    }
    Ok(crate::store::open_store(path)?.repo_lifecycle(repo)?.is_some_and(|r| r.state == RepoLifecycle::Archived))
}

/// Sets `repo`'s state. Setting `active` on a repo that already is one
/// dismisses its inactivity notice instead.
pub fn set(store: &dyn GraphStore, repo: &str, state: RepoLifecycle, reason: Option<&str>) -> Result<String> {
    anyhow::ensure!(!is_personal(repo), "the personal memories connection has no lifecycle");
    let current = store.repo_lifecycle(repo)?.map(|r| r.state).unwrap_or_default();
    if state == RepoLifecycle::Active && current == RepoLifecycle::Active {
        store.dismiss_inactive(repo)?;
        return Ok(format!("{repo} is active; its inactivity notice is dismissed until new activity and another {INACTIVE_DAYS} days without any."));
    }
    store.set_repo_lifecycle(repo, state, reason)?;
    let effect = match state {
        RepoLifecycle::Archived => " Scans into it are refused until it's set back to active.",
        RepoLifecycle::Active if current == RepoLifecycle::Archived => " Scans work again.",
        _ => "",
    };
    Ok(format!("{repo} is now {} (was {}).{effect}", state.as_db_str(), current.as_db_str()))
}

/// Days without a scan or a followed memory before `status` suggests
/// sunsetting an active repo.
pub const INACTIVE_DAYS: f64 = 90.0;

/// `status`'s lifecycle lines: the state when it isn't active.
pub fn status_lines(store: &dyn GraphStore, repo: &str) -> Result<String> {
    let Some(row) = store.repo_lifecycle(repo)? else { return Ok(String::new()) };
    if row.state == RepoLifecycle::Active {
        return Ok(String::new());
    }
    let reason = row.reason.map(|r| format!(": {r}")).unwrap_or_default();
    Ok(format!("\nlifecycle: {} since {}{reason}", row.state.as_db_str(), &row.changed_at[..row.changed_at.len().min(10)]))
}

/// The body line that marks a personal memory promoted from `repo`'s
/// memory `id` (tags don't reach the graph, gotcha 62450).
pub fn promoted_from_line(repo: &str, id: i64) -> String {
    format!("<!-- agentops:promoted-from {repo} {id} -->")
}

/// The personal memories repo of a hosted repo (`<connection>--<tenant>`).
fn personal_repo_of(repo: &str) -> Option<String> {
    repo.rsplit_once("--").map(|(_, tenant)| format!("personal--{tenant}"))
}

/// `review_repo`: a read-only report the agent works from before a repo is
/// archived. Its memories (durable first, oldest first, paged), which of
/// them are already promoted, and the symbols notes point at most (snippet
/// candidates for H7). It calls no LLM: the agent proposes which memories
/// are portable and you approve each copy.
pub fn review(store: &dyn GraphStore, repo: &str, root: Option<&Path>, offset: usize, limit: usize) -> Result<String> {
    anyhow::ensure!(!is_personal(repo), "review_repo reviews a project repo, not the personal memories connection");
    let state = store.repo_lifecycle(repo)?.map(|r| r.state).unwrap_or_default();
    let stack = root.filter(|r| r.exists()).map(agentops_agents_md::detect_stack).unwrap_or_else(|| "unknown".into());
    let last_scan = store.latest_scan(repo)?.map(|s| s.started_at).unwrap_or_else(|| "never".into());
    let last_follow = store.session_events_for_repo(repo, Some(crate::hooks::MEMORY_FOLLOWED))?.pop().map(|e| e.created_at).unwrap_or_else(|| "never".into());

    let class_rank = |c: MemoryClass| [MemoryClass::Durable, MemoryClass::Experimental, MemoryClass::Temporal, MemoryClass::Progress].iter().position(|x| *x == c).unwrap_or(4);
    let mut memories: Vec<_> = [NodeKind::Gotcha, NodeKind::Decision].iter().map(|k| store.nodes_by_kind(repo, *k)).collect::<Result<Vec<_>>>()?.into_iter().flatten().collect();
    memories.sort_by_key(|n| (class_rank(n.memory_class), n.id));
    let mut by_class: HashMap<&str, usize> = HashMap::new();
    for n in &memories {
        *by_class.entry(n.memory_class.as_db_str()).or_default() += 1;
    }
    let counts = ["durable", "experimental", "temporal", "progress"].iter().filter_map(|c| by_class.get(c).map(|n| format!("{n} {c}"))).collect::<Vec<_>>().join(", ");

    let promoted: Vec<String> = match personal_repo_of(repo) {
        Some(personal) => store.all_nodes(&personal)?.into_iter().filter_map(|n| n.content).collect(),
        None => Vec::new(),
    };
    let is_promoted = |id: i64| promoted.iter().any(|c| c.contains(&promoted_from_line(repo, id)));

    let mut out = format!("# Review of {repo}

State: {}. Project type: {stack}. Last scan: {last_scan}. Last followed memory: {last_follow}.
Memories: {} ({}).
", state.as_db_str(), memories.len(), if counts.is_empty() { "none".into() } else { counts });
    let page: Vec<_> = memories.iter().skip(offset).take(limit).collect();
    out += &format!("
## Memories {}-{} of {}
", offset + 1.min(page.len()), offset + page.len(), memories.len());
    for n in &page {
        let mark = if is_promoted(n.id) { " (already promoted)" } else { "" };
        out += &format!("
### {} {}: {}{mark}
{}
", n.kind.as_db_str(), n.id, n.name.as_deref().unwrap_or("(untitled)"), n.content.as_deref().unwrap_or("").trim());
    }
    if offset + page.len() < memories.len() {
        out += &format!("
{} more: call review_repo with offset {}.
", memories.len() - offset - page.len(), offset + page.len());
    }

    // Symbols with the most memory edges (`Affects`, note -> symbol).
    let memory_ids: std::collections::HashSet<i64> = memories.iter().map(|n| n.id).collect();
    let mut hits: HashMap<i64, usize> = HashMap::new();
    for e in store.all_edges(repo)?.into_iter().filter(|e| e.relation == EdgeRelation::Affects && memory_ids.contains(&e.src_id)) {
        *hits.entry(e.dst_id).or_default() += 1;
    }
    let mut ranked: Vec<_> = hits.into_iter().collect();
    ranked.sort_by_key(|(id, n)| (std::cmp::Reverse(*n), *id));
    out += "
## Snippet candidates (for the snippet library; nothing extracted)
";
    if ranked.is_empty() {
        out += "None: no memory points at a symbol.
";
    }
    for (id, n) in ranked.into_iter().take(10) {
        if let Some(s) = store.get_node(repo, id)? {
            out += &format!("- {} ({}:{}), {n} memories
", s.name.as_deref().unwrap_or("?"), s.path.as_deref().unwrap_or("?"), s.start_line.unwrap_or_default());
        }
    }

    out += &format!(
        "
## Promoting
Propose which memories are portable (true beyond this repo), each with a generalized title and body: no file paths, internal names or client details. For each one the user approves, call add_note with personal: true and end the body with `{}` (its id in place of N). Promotion copies; the memory stays here. Personal memories live on the hosted server: a local server refuses personal: true. Then set_repo_lifecycle archived when the user decides.
",
        promoted_from_line(repo, 0).replace(" 0 -->", " N -->")
    );
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentops_graph::SqliteGraphStore;

    #[test]
    fn only_set_changes_the_state_and_archiving_refuses_writes() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        assert!(ensure_writable(&store, "r").is_ok());
        let said = set(&store, "r", RepoLifecycle::Archived, Some("contract ended")).unwrap();
        assert!(said.contains("now archived (was active)") && said.contains("refused"), "{said}");
        assert_eq!(ensure_writable(&store, "r").unwrap_err().to_string(), "repo r is archived; set_repo_lifecycle it back to active to scan");
        assert!(status_lines(&store, "r").unwrap().contains("lifecycle: archived since") && status_lines(&store, "r").unwrap().contains("contract ended"));
        assert!(set(&store, "r", RepoLifecycle::Active, None).unwrap().contains("Scans work again"));
        assert!(ensure_writable(&store, "r").is_ok() && status_lines(&store, "r").unwrap().is_empty());
        let dismissed = set(&store, "r", RepoLifecycle::Active, None).unwrap();
        assert!(dismissed.contains("dismissed") && store.repo_lifecycle("r").unwrap().unwrap().dismissed_at.is_some(), "{dismissed}");
    }

    #[test]
    fn the_personal_connection_has_no_lifecycle() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        for repo in ["personal", "personal--u42"] {
            assert!(set(&store, repo, RepoLifecycle::Archived, None).is_err(), "{repo}");
        }
        assert!(!is_personal("personal-site--u42") && !is_personal("conn-1--u42"));
    }

    fn memory(store: &SqliteGraphStore, repo: &str, kind: NodeKind, name: &str, class: MemoryClass) -> i64 {
        let id = agentops_graph::upsert_node(store, agentops_graph::NewNode { kind, repo: repo.into(), path: Some(format!("vault:{name}")), name: Some(name.into()), container: None, start_line: None, end_line: None, content: Some(format!("{name} body")) }).unwrap();
        store.set_memory_class(repo, id, class, None).unwrap();
        id
    }

    #[test]
    fn a_review_lists_memories_marks_promoted_ones_names_snippet_candidates_and_writes_nothing() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let repo = "conn-1--u42";
        let old_progress = memory(&store, repo, NodeKind::Gotcha, "Shipped the importer", MemoryClass::Progress);
        let durable = memory(&store, repo, NodeKind::Gotcha, "SQLite rejects non-constant defaults", MemoryClass::Durable);
        let decision = memory(&store, repo, NodeKind::Decision, "Postgres for hosted", MemoryClass::Durable);
        let sym = |name: &str| agentops_graph::upsert_node(&store, agentops_graph::NewNode { kind: NodeKind::Symbol, repo: repo.into(), path: Some("src/db.rs".into()), name: Some(name.into()), container: None, start_line: Some(7), end_line: Some(9), content: None }).unwrap();
        let (open, migrate) = (sym("open_db"), sym("migrate"));
        for (src, dst) in [(durable, open), (decision, open), (durable, migrate)] {
            store.add_edge(repo, src, dst, EdgeRelation::Affects).unwrap();
        }
        agentops_graph::upsert_node(&store, agentops_graph::NewNode { kind: NodeKind::Gotcha, repo: "personal--u42".into(), path: Some("vault:generalized".into()), name: Some("Generalized".into()), container: None, start_line: None, end_line: None, content: Some(format!("Generalized body\n{}", promoted_from_line(repo, durable))) }).unwrap();

        let before = (store.all_nodes(repo).unwrap().len(), store.all_edges(repo).unwrap().len(), store.session_events_for_repo(repo, None).unwrap().len(), store.repo_lifecycle(repo).unwrap());
        let report = review(&store, repo, None, 0, 2).unwrap();
        assert_eq!(before, (store.all_nodes(repo).unwrap().len(), store.all_edges(repo).unwrap().len(), store.session_events_for_repo(repo, None).unwrap().len(), store.repo_lifecycle(repo).unwrap()), "a review writes nothing");

        assert!(report.contains("State: active. Project type: unknown.") && report.contains("Memories: 3 (2 durable, 1 progress)"), "{report}");
        let (a, b) = (report.find(&format!("gotcha {durable}:")).unwrap(), report.find(&format!("decision {decision}:")).unwrap());
        assert!(a < b && !report.contains(&format!("gotcha {old_progress}:")), "durable first, oldest first, two per page: {report}");
        assert!(report.contains(&format!("gotcha {durable}: SQLite rejects non-constant defaults (already promoted)")), "{report}");
        assert!(report.contains("1 more: call review_repo with offset 2."));
        assert!(report.find("- open_db (src/db.rs:7), 2 memories").unwrap() < report.find("- migrate (src/db.rs:7), 1 memories").unwrap(), "{report}");
        assert!(report.contains("<!-- agentops:promoted-from conn-1--u42 N -->") && report.contains("a local server refuses personal: true"));
        let page2 = review(&store, repo, None, 2, 2).unwrap();
        assert!(page2.contains(&format!("gotcha {old_progress}:")) && !page2.contains("more: call"), "{page2}");
        assert!(review(&store, "personal--u42", None, 0, 2).is_err(), "the personal connection isn't reviewed into itself");
    }

    #[test]
    fn checking_a_repo_with_no_graph_yet_writes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let fresh = dir.path().join("not-cloned-yet");
        if std::env::var_os("AGENTOPS_DATABASE_URL").is_none() {
            assert!(!is_archived_at(&fresh, "r").unwrap());
            assert!(!fresh.exists(), "no directory or graph was created");
        }
    }
}
