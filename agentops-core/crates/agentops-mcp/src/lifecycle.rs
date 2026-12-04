//! A repo's lifecycle (H6): `active`, `sunset`, `deprecated` or `archived`,
//! changed only by the `set_repo_lifecycle` tool. `sunset` and
//! `deprecated` are labels; `archived` freezes the repo: nothing scans
//! into it (`persist_impl` refuses, and a hosted indexing job stops before
//! it clones). Recall is per repo, so archiving doesn't touch ranking; a
//! repo's portable knowledge outlives it by being copied into personal
//! memories after `review_repo`.

use std::path::Path;

use agentops_graph::{GraphStore, RepoLifecycle};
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
