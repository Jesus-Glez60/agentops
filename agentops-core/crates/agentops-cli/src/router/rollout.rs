//! Codex's usage, read from its rollout file: `codex exec --json` reports
//! no limits, but every turn's `token_count` event carries `rate_limits`
//! there (`$CODEX_HOME/sessions/YYYY/MM/DD/rollout-…-<thread>.jsonl`; a
//! resumed thread appends to its first file).
//!
//! A hit, as 11 recorded turns show it (note 589361): the last `codex`
//! reading is at 100% with a reset still ahead, and the turn ends with no
//! agent message. 100% alone isn't one (a turn can finish at exactly 100%),
//! nor is an empty turn alone, nor a full window whose reset has passed.
//! The null-window readings around a hit are a different bucket
//! (`limit_id: premium`) and are skipped.

use std::path::{Path, PathBuf};

use serde_json::Value;

use super::Reading;

#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Window {
    pub(crate) used_percent: f64,
    pub(crate) resets_at: Option<i64>,
}

/// What a rollout says about usage: the last `codex` reading's windows,
/// and the model of its last turn.
#[derive(Debug, Clone, PartialEq, Default)]
pub(crate) struct Digest {
    pub(crate) windows: Vec<Window>,
    pub(crate) model: Option<String>,
}

/// `$CODEX_HOME/sessions`, else `~/.codex/sessions`.
pub(crate) fn sessions_root() -> Option<PathBuf> {
    dirs::home_dir().map(|h| crate::codex_home(&h).join("sessions"))
}

/// The rollout of `thread_id` under `root` (`YYYY/MM/DD/rollout-…-<thread>.jsonl`).
pub(crate) fn find(root: &Path, thread_id: &str) -> Option<PathBuf> {
    newest(root, &format!("-{thread_id}.jsonl"))
}

/// The newest rollout under `root`, for the usage Codex had before this
/// run started.
pub(crate) fn latest(root: &Path) -> Option<PathBuf> {
    newest(root, ".jsonl")
}

/// Codex's usage now, from its newest rollout. `as_empty_turn` reads a
/// full window whose reset is ahead as refused (to decide whether to use
/// Codex); else it's only the fullest window's use (for display).
pub(crate) fn latest_reading(as_empty_turn: bool, now: i64) -> Option<Reading> {
    let path = latest(&sessions_root()?)?;
    reading(&digest(&std::fs::read_to_string(path).ok()?), as_empty_turn, now)
}

/// The newest `rollout-…<suffix>` under `root`; names sort by time.
fn newest(root: &Path, suffix: &str) -> Option<PathBuf> {
    let entries = |dir: &Path, dirs: bool| -> Vec<PathBuf> {
        let mut out: Vec<PathBuf> = std::fs::read_dir(dir).into_iter().flatten().filter_map(|e| e.ok()).map(|e| e.path()).filter(|p| p.is_dir() == dirs).collect();
        // Newest first: a router thread is usually from today.
        out.sort_by(|a, b| b.cmp(a));
        out
    };
    for year in entries(root, true) {
        for month in entries(&year, true) {
            for day in entries(&month, true) {
                let hit = entries(&day, false).into_iter().find(|p| p.file_name().and_then(|n| n.to_str()).is_some_and(|n| n.starts_with("rollout-") && n.ends_with(suffix)));
                if hit.is_some() {
                    return hit;
                }
            }
        }
    }
    None
}

/// Folds a rollout's lines; a line that doesn't parse is skipped (the last
/// one may be half-written).
pub(crate) fn digest(text: &str) -> Digest {
    let mut d = Digest::default();
    for v in text.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        let p = &v["payload"];
        match (v["type"].as_str(), p["type"].as_str()) {
            (Some("turn_context"), _) => {
                if let Some(m) = p["model"].as_str() {
                    d.model = Some(m.to_string());
                }
            }
            (Some("event_msg"), Some("token_count")) => {
                let limits = &p["rate_limits"];
                // An older reading has no limit_id; it's the codex bucket.
                if limits.is_object() && limits["limit_id"].as_str().unwrap_or("codex") == "codex" {
                    d.windows = ["primary", "secondary"].iter().filter_map(|w| limits[*w].as_object()).map(|w| Window { used_percent: w.get("used_percent").and_then(Value::as_f64).unwrap_or_default(), resets_at: w.get("resets_at").and_then(Value::as_i64) }).collect();
                }
            }
            _ => {}
        }
    }
    d
}

/// The turn's reading: the fullest window's use, and `rejected` when a
/// full window's reset is still ahead of `now` and the turn said nothing.
pub(crate) fn reading(d: &Digest, turn_empty: bool, now: i64) -> Option<Reading> {
    if d.windows.is_empty() {
        return None;
    }
    let fullest = d.windows.iter().map(|w| w.used_percent).fold(0.0, f64::max);
    let blocked_until = d.windows.iter().filter(|w| w.used_percent >= 100.0).filter_map(|w| w.resets_at).filter(|t| *t > now).max();
    let rejected = turn_empty && blocked_until.is_some();
    Some(Reading { utilization: Some(fullest / 100.0), status: if rejected { "rejected" } else { "allowed" }.into(), blocked_until: blocked_until.filter(|_| rejected) })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/router").join(name);
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
    }

    /// A moment inside the recorded hits' windows (2026-07-08).
    const JULY: i64 = 1_783_500_000;

    #[test]
    fn the_recorded_hits_read_as_rejected_until_the_full_window_resets() {
        for name in ["codex-rollout-hit-2026-07-02.jsonl", "codex-rollout-hit-2026-07-03.jsonl", "codex-rollout-hit-2026-07-08.jsonl"] {
            let d = digest(&fixture(name));
            let now = d.windows.iter().filter_map(|w| w.resets_at).min().unwrap() - 3600;
            let r = reading(&d, true, now).unwrap_or_else(|| panic!("{name}: no reading"));
            assert_eq!(r.status, "rejected", "{name}: {d:?}");
            assert!(r.blocked_until.unwrap() > now, "{name}");
            assert_eq!(super::super::classify(&super::super::TurnOutcome { reading: Some(r.clone()), ..Default::default() }), Some(super::super::FailureClass::Quota { blocked_until: r.blocked_until }), "{name}");
        }
    }

    #[test]
    fn a_turn_that_finishes_at_100_a_stale_full_window_and_a_premium_null_are_no_hits() {
        let done = digest(&fixture("codex-rollout-done-at-100.jsonl"));
        let r = reading(&done, false, JULY - 86_400 * 6).unwrap();
        assert_eq!((r.status.as_str(), r.utilization), ("allowed", Some(1.0)), "a full turn with a message is no hit");

        let stale = digest(&fixture("codex-rollout-hit-2026-07-02.jsonl"));
        let past = stale.windows.iter().filter_map(|w| w.resets_at).max().unwrap() + 1;
        assert_eq!(reading(&stale, true, past).unwrap().status, "allowed", "a full window whose reset passed is no hit");

        let premium = digest(&fixture("codex-rollout-premium-null-only.jsonl"));
        assert!(premium.windows.is_empty() && reading(&premium, true, JULY).is_none(), "{premium:?}");
    }

    #[test]
    fn todays_rollout_gives_the_usage_and_the_model_and_a_torn_line_is_skipped() {
        let mut text = fixture("codex-rollout-ok.jsonl");
        text.push_str("{\"type\":\"event_msg\",\"payload\":{\"type\":\"token_c");
        let d = digest(&text);
        assert_eq!(d.model.as_deref(), Some("gpt-5.6-terra"));
        let r = reading(&d, false, 1_796_316_186).unwrap();
        assert_eq!((r.status.as_str(), r.utilization), ("allowed", Some(0.25)));
    }

    #[test]
    fn a_rollout_is_found_by_thread_across_date_directories() {
        let root = tempfile::tempdir().unwrap();
        for (day, thread) in [("2026/11/30", "aaa"), ("2026/12/02", "bbb")] {
            let dir = root.path().join(day);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join(format!("rollout-2026-12-02T18-49-33-{thread}.jsonl")), "").unwrap();
        }
        assert!(find(root.path(), "aaa").unwrap().ends_with("2026/11/30/rollout-2026-12-02T18-49-33-aaa.jsonl"));
        assert!(find(root.path(), "bbb").is_some());
        assert_eq!(find(root.path(), "ccc"), None);
        assert_eq!(find(&root.path().join("missing"), "aaa"), None);
    }
}
