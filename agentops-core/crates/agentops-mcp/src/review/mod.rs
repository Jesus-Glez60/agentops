//! Memory-grounded code review (R1): pipeline stages 1–5 and 8 with no model
//! call. A diff is mapped to the indexed symbols it touches, the decisions
//! and gotchas behind those symbols become `info` "attention" findings, and
//! an evidence pack is built for a judge — in R1 the Claude Code session
//! that called `review_changes`. The CLI hook and the MCP tool both call
//! `run_review`; see the requirements doc "AgentOps memory-grounded code
//! review — requirements" for the full pipeline.

pub mod checks;
pub mod diff;
pub mod finding;
pub mod impact;
pub mod pack;
pub mod recall;

use std::collections::{HashMap, HashSet};
use std::path::Path;

use agentops_embeddings::Embedder;
use agentops_graph::GraphStore;
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

pub use finding::{Evidence, Finding};

/// Review settings: these defaults, then the repo's `.agentops/review.toml`
/// (`[review]` table, every key optional), then CLI flags or MCP arguments.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct ReviewConfig {
    pub per_symbol_cap: usize,
    pub per_run_cap: usize,
    /// Also recall memories close in meaning to the added lines. Off by
    /// default: at 0.75 it was 67 of 103 findings on the first hosted
    /// measurement, mostly unrelated (gotcha 749723).
    pub similarity: bool,
    /// Cosine floor for memories reached by similarity. 0.6 admitted
    /// unrelated memories (gotcha 235643); at 0.75 most still were.
    pub similarity_floor: f32,
    /// Above this many added lines, only the summary runs.
    pub large_diff_lines: usize,
    pub ignore_paths: Vec<String>,
    pub pack_max_tokens: usize,
}

impl Default for ReviewConfig {
    fn default() -> Self {
        ReviewConfig { per_symbol_cap: 3, per_run_cap: 15, similarity: false, similarity_floor: 0.80, large_diff_lines: 2000, ignore_paths: vec!["**/generated/**".into(), "**/*.lock".into()], pack_max_tokens: 60_000 }
    }
}

#[derive(Deserialize)]
struct ConfigFile {
    review: Option<ReviewConfig>,
}

impl ReviewConfig {
    /// Defaults overlaid with `<root>/.agentops/review.toml` when it exists.
    pub fn load(root: &Path) -> Result<ReviewConfig> {
        let path = root.join(".agentops/review.toml");
        match std::fs::read_to_string(&path) {
            Ok(text) => Ok(toml::from_str::<ConfigFile>(&text).with_context(|| format!("reading {}", path.display()))?.review.unwrap_or_default()),
            Err(_) => Ok(ReviewConfig::default()),
        }
    }

    /// Rejects values no review should run with; an MCP caller's overrides
    /// pass through here (hosted `/mcp` validates only `path`, gotcha 54258).
    pub fn validate(&self) -> Result<()> {
        anyhow::ensure!((1..=20).contains(&self.per_symbol_cap), "per_symbol_cap must be 1..=20");
        anyhow::ensure!((1..=200).contains(&self.per_run_cap), "per_run_cap must be 1..=200");
        anyhow::ensure!((0.5..=1.0).contains(&self.similarity_floor), "similarity_floor must be 0.5..=1.0");
        anyhow::ensure!((1_000..=200_000).contains(&self.pack_max_tokens), "pack_max_tokens must be 1000..=200000");
        Ok(())
    }
}

/// What to review: a `git diff -U0`, and for each touched file its new-side
/// `outlines` (what `agentops review` sends) or its whole text in `files`
/// (outlined here). All data; nothing here reads a path from disk.
#[derive(Debug, Default, Clone, Serialize, Deserialize)]
pub struct ReviewInput {
    pub diff: String,
    #[serde(default)]
    pub files: HashMap<String, String>,
    #[serde(default)]
    pub outlines: HashMap<String, impact::Outline>,
    /// Replays only: cite only memories created before this UTC time
    /// (`YYYY-MM-DD HH:MM:SS`), so a past commit isn't reviewed against
    /// memories written after it (gotcha 749723).
    #[serde(default)]
    pub created_before: Option<String>,
    /// With `created_before`: also leave out memories whose creation time is
    /// unknown (everything from before `created_at` existed).
    #[serde(default)]
    pub strict_dates: bool,
}

/// Whether `t` is a `YYYY-MM-DD HH:MM:SS` time, the only form
/// `created_before` takes.
pub fn is_timestamp(t: &str) -> bool {
    t.len() == 19 && t.bytes().enumerate().all(|(i, b)| match i {
        4 | 7 => b == b'-',
        10 => b == b' ',
        13 | 16 => b == b':',
        _ => b.is_ascii_digit(),
    })
}

#[derive(Debug, Serialize)]
pub struct ReviewReport {
    pub findings: Vec<Finding>,
    /// Findings cut by the caps, counted.
    pub overflow: usize,
    /// Findings hidden because they were dismissed.
    pub hidden: usize,
    pub touched: Vec<String>,
    pub not_indexed: Vec<String>,
    /// Plain statements about what did not run, or why output is thin.
    pub notices: Vec<String>,
    pub last_scan: Option<String>,
    pub pack: serde_json::Value,
}

fn ignore_matcher(patterns: &[String]) -> Result<ignore::gitignore::Gitignore> {
    let mut builder = ignore::gitignore::GitignoreBuilder::new("");
    for p in patterns {
        builder.add_line(None, p)?;
    }
    Ok(builder.build()?)
}

/// Runs stages 1–5 and 8 for `input` against `repo`'s graph. Similarity
/// recall runs when `config.similarity` is on and an `embedder` is given,
/// never for test symbols; `dismissed` holds fingerprints to hide.
pub fn run_review(store: &dyn GraphStore, repo: &str, embedder: Option<&dyn Embedder>, input: &ReviewInput, config: &ReviewConfig, dismissed: &HashSet<String>) -> Result<ReviewReport> {
    if let Some(cut) = &input.created_before {
        anyhow::ensure!(is_timestamp(cut), "created_before must be YYYY-MM-DD HH:MM:SS (UTC), got {cut:?}");
    }
    let mut notices = Vec::new();
    let ignore = ignore_matcher(&config.ignore_paths)?;
    let files: Vec<diff::FileHunks> = diff::parse(&input.diff).into_iter().filter(|f| !ignore.matched_path_or_any_parents(&f.path, false).is_ignore()).collect();
    let added: usize = files.iter().map(|f| f.added.len()).sum();
    let last_scan = store.latest_scan(repo)?.map(|s| s.started_at);
    if last_scan.is_none() {
        notices.push("this repo has never been scanned: no symbols or memories to review against".into());
    }
    if added > config.large_diff_lines {
        notices.push(format!("{added} added lines is over large_diff_lines ({}): summary only", config.large_diff_lines));
        return Ok(ReviewReport { findings: vec![], overflow: 0, hidden: 0, touched: vec![], not_indexed: vec![], notices, last_scan, pack: serde_json::Value::Null });
    }

    let mut outlines = input.outlines.clone();
    for f in &files {
        if let (false, Some(content)) = (outlines.contains_key(&f.path), input.files.get(&f.path)) {
            outlines.extend(impact::outline(&f.path, content, &f.ranges).map(|o| (f.path.clone(), o)));
        }
    }
    let impact = impact::impact(store, repo, &files, &outlines)?;
    let today = agentops_graph::utc_today();
    let mut similarity_hits = 0;
    let mut unknown_dates: HashSet<i64> = HashSet::new();
    let mut touched = Vec::new();
    for t in impact.touched {
        let (memories, in_degree) = recall::affects(store, repo, &t.node, t.file_symbols, &today)?;
        let mut t = t;
        t.hub = checks::is_hub(in_degree, t.range);
        let mut hits: Vec<checks::Hit> = memories.into_iter().map(|m| checks::Hit { age_days: recall::age(store, &m), memory: m, via: "affects".into() }).collect();
        if let Some(embedder) = embedder.filter(|_| config.similarity && !t.test) {
            let path = t.node.path.as_deref().unwrap_or("");
            let lines: Vec<&str> = files.iter().filter(|f| f.path == path).flat_map(|f| f.added.iter()).filter(|(n, _)| (t.range.0..=t.range.1).contains(n)).map(|(_, l)| l.as_str()).collect();
            if let Some(query) = recall::content_query(&lines) {
                for (m, cosine) in recall::similar(store, repo, embedder, &query, config.similarity_floor, &today)? {
                    if !hits.iter().any(|h| h.memory.id == m.id) {
                        similarity_hits += 1;
                        hits.push(checks::Hit { age_days: recall::age(store, &m), memory: m, via: format!("similar {cosine:.2}") });
                    }
                }
            }
        }
        if let Some(cut) = &input.created_before {
            let created = store.created_at(repo, &hits.iter().map(|h| h.memory.id).collect::<Vec<_>>())?;
            hits.retain(|h| match created.get(&h.memory.id) {
                // Both stores return UTC `YYYY-MM-DD HH:MM:SS`.
                Some(at) => at.as_str() < cut.as_str(),
                None => {
                    if !input.strict_dates {
                        unknown_dates.insert(h.memory.id);
                    }
                    !input.strict_dates
                }
            });
        }
        touched.push((t, hits));
    }
    match embedder.filter(|_| config.similarity) {
        None => notices.push("similarity recall off: only memories linked to the touched symbols are used".into()),
        Some(_) if similarity_hits == 0 => notices.push(format!("similarity recall found nothing at cosine >= {} (the store may hold no memory vectors)", config.similarity_floor)),
        Some(_) => {}
    }
    if touched.is_empty() {
        notices.push("no indexed symbols touched".into());
    }
    if !unknown_dates.is_empty() {
        notices.push(format!("{} cited memories have no creation time, so they may postdate the change (strict_dates leaves them out)", unknown_dates.len()));
    }

    let (findings, overflow) = checks::attention(&touched, &checks::Caps { per_symbol: config.per_symbol_cap, per_run: config.per_run_cap });
    let (pack, allowed) = pack::build(&files, &touched, &impact.related, &findings, config.pack_max_tokens);
    let allowed: HashSet<String> = allowed.into_iter().collect();
    let before = findings.len();
    let findings: Vec<Finding> = finding::admit(findings, &allowed).into_iter().filter(|f| !dismissed.contains(&f.fingerprint)).collect();
    Ok(ReviewReport {
        hidden: before - findings.len(),
        findings,
        overflow,
        touched: touched.iter().map(|(t, _)| t.key.clone()).collect(),
        not_indexed: impact.not_indexed,
        notices,
        last_scan,
        pack,
    })
}

/// Fewer reactions than this and precision is "not meaningful".
pub const MIN_REACTIONS: usize = 30;

/// What people made of `repo`'s findings so far.
#[derive(Debug, Serialize, PartialEq)]
pub struct ReviewStats {
    /// `(category, state, count)`, sorted; `""` is a reaction recorded
    /// without its category.
    pub rows: Vec<(String, String, usize)>,
    pub accepted: usize,
    pub dismissed: usize,
    /// accepted / (accepted + dismissed), with `resolved` counted as
    /// accepted; `None` with no reactions.
    pub precision: Option<f64>,
    /// 95% Wilson interval around `precision`.
    pub interval: Option<(f64, f64)>,
    /// At least `MIN_REACTIONS` reactions.
    pub meaningful: bool,
}

/// `repo`'s reaction counts and precision, the R2 gate's input: precision
/// = accepted / (accepted + dismissed), `resolved` counted as accepted,
/// across every category.
pub fn stats(store: &dyn GraphStore, repo: &str) -> Result<ReviewStats> {
    let mut counts: std::collections::BTreeMap<(String, String), usize> = Default::default();
    for r in store.review_states(repo)? {
        *counts.entry((r.category, r.state)).or_default() += 1;
    }
    let count = |state: &str| counts.iter().filter(|((_, s), _)| s == state).map(|(_, n)| n).sum::<usize>();
    let (accepted, dismissed) = (count("accepted") + count("resolved"), count("dismissed"));
    let n = accepted + dismissed;
    let precision = (n > 0).then(|| accepted as f64 / n as f64);
    let interval = precision.map(|p| {
        let (n, z) = (n as f64, 1.96_f64);
        let denom = 1.0 + z * z / n;
        let center = (p + z * z / (2.0 * n)) / denom;
        let half = z * (p * (1.0 - p) / n + z * z / (4.0 * n * n)).sqrt() / denom;
        ((center - half).max(0.0), (center + half).min(1.0))
    });
    Ok(ReviewStats { rows: counts.into_iter().map(|((c, s), n)| (c, s, n)).collect(), accepted, dismissed, precision, interval, meaningful: n >= MIN_REACTIONS })
}

/// `stats` for a person: counts, then precision or why it isn't meaningful.
pub fn render_stats(s: &ReviewStats) -> String {
    let mut out = String::new();
    for (category, state, n) in &s.rows {
        out.push_str(&format!("  {:<12} {:<10} {n}\n", if category.is_empty() { "(none)" } else { category }, state));
    }
    let n = s.accepted + s.dismissed;
    let verdict = match (s.precision, s.interval) {
        (Some(p), Some((lo, hi))) if s.meaningful => format!("precision {:.0}% (95% interval {:.0}-{:.0}%) over {n} reactions", p * 100.0, lo * 100.0, hi * 100.0),
        (Some(p), Some((lo, hi))) => format!("precision {:.0}% over {n} reactions: not meaningful below {MIN_REACTIONS} (95% interval {:.0}-{:.0}%)", p * 100.0, lo * 100.0, hi * 100.0),
        _ => "no reactions recorded yet".to_string(),
    };
    format!("{out}{verdict}\n")
}

/// The fingerprints a person dismissed in `repo`.
pub fn dismissed(store: &dyn GraphStore, repo: &str) -> Result<HashSet<String>> {
    Ok(store.review_states(repo)?.into_iter().filter(|r| r.state == "dismissed").map(|r| r.fingerprint).collect())
}

/// Records a person's reaction to finding `fingerprint`: it takes effect
/// at once, so a dismissed finding is hidden in every entry point from the
/// next review on. The reason is redacted before it is stored.
pub fn record_feedback(store: &dyn GraphStore, repo: &str, fingerprint: &str, state: &str, reason: Option<&str>, category: Option<&str>) -> Result<String> {
    anyhow::ensure!(agentops_graph::REVIEW_STATES.contains(&state), "state {state:?}: expected accepted, dismissed or resolved");
    anyhow::ensure!(fingerprint.len() == 64 && fingerprint.bytes().all(|b| b.is_ascii_hexdigit()), "fingerprint must be the 64 hex characters a review reported");
    let reason = reason.map(|r| agentops_security::redact(r).text);
    store.set_review_state(repo, &agentops_graph::ReviewState { fingerprint: fingerprint.into(), category: category.unwrap_or("").into(), state: state.into(), reason, updated_at: None })?;
    Ok(match state {
        "dismissed" => format!("Dismissed {}: it stays hidden in every review of {repo}.", &fingerprint[..12]),
        _ => format!("Recorded {state} for {}.", &fingerprint[..12]),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentops_graph::{EdgeRelation, NewNode, NodeKind, SqliteGraphStore};

    fn seeded() -> (SqliteGraphStore, i64) {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let wrapper = store.add_node(NewNode { kind: NodeKind::Symbol, repo: "r".into(), path: Some("src/db.py".into()), name: Some("save".into()), container: None, start_line: Some(1), end_line: Some(4), content: Some("def save(x):\n    return write(x)\n".into()) }).unwrap();
        let decision = store.add_node(NewNode { kind: NodeKind::Decision, repo: "r".into(), path: None, name: Some("All writes go through with_retry".into()), container: None, start_line: None, end_line: None, content: Some("Call `save()` only through with_retry.".into()) }).unwrap();
        store.add_edge("r", decision, wrapper, EdgeRelation::Affects).unwrap();
        (store, decision)
    }

    fn input() -> ReviewInput {
        ReviewInput { diff: "diff --git a/src/db.py b/src/db.py\n--- a/src/db.py\n+++ b/src/db.py\n@@ -2 +2 @@\n-    return write(x)\n+    return raw_write(x)\n".into(), ..Default::default() }
    }

    #[test]
    fn a_change_to_a_symbol_a_decision_governs_cites_that_decision() {
        let (store, _) = seeded();
        let report = run_review(&store, "r", None, &input(), &ReviewConfig::default(), &HashSet::new()).unwrap();
        assert_eq!(report.findings.len(), 1);
        let f = &report.findings[0];
        assert_eq!((f.category.as_str(), f.symbol.as_str(), f.severity.as_str()), ("decision", "save", "info"));
        assert_eq!(f.evidence[0].key, "decision:all-writes-go-through-with-retry");
        assert!(f.evidence[0].age_days.is_some_and(|d| d < 1.0), "a just-written note is about 0 days old");
        assert!(report.pack["allowed_evidence_ids"].as_array().unwrap().iter().any(|v| v == "decision:all-writes-go-through-with-retry"));
    }

    #[test]
    fn a_dismissed_fingerprint_is_hidden_and_counted() {
        let (store, _) = seeded();
        let first = run_review(&store, "r", None, &input(), &ReviewConfig::default(), &HashSet::new()).unwrap();
        let dismissed: HashSet<String> = [first.findings[0].fingerprint.clone()].into();
        let second = run_review(&store, "r", None, &input(), &ReviewConfig::default(), &dismissed).unwrap();
        assert!(second.findings.is_empty());
        assert_eq!(second.hidden, 1);
    }

    #[test]
    fn feedback_dismissal_hides_the_finding_on_the_next_review() {
        let (store, _) = seeded();
        let fp = run_review(&store, "r", None, &input(), &ReviewConfig::default(), &HashSet::new()).unwrap().findings[0].fingerprint.clone();
        record_feedback(&store, "r", &fp, "dismissed", Some("fine here"), Some("decision")).unwrap();
        let again = run_review(&store, "r", None, &input(), &ReviewConfig::default(), &dismissed(&store, "r").unwrap()).unwrap();
        assert!(again.findings.is_empty());
        assert!(record_feedback(&store, "r", &fp, "open", None, None).is_err());
        assert!(record_feedback(&store, "r", "not-a-fingerprint", "dismissed", None, None).is_err());
    }

    #[test]
    fn stats_group_by_category_and_state_and_count_resolved_as_accepted() {
        let store = SqliteGraphStore::open_in_memory().unwrap();
        let fp = |i: u8| format!("{i:02x}").repeat(32);
        record_feedback(&store, "r", &fp(1), "accepted", None, Some("gotcha")).unwrap();
        record_feedback(&store, "r", &fp(2), "resolved", None, Some("gotcha")).unwrap();
        record_feedback(&store, "r", &fp(3), "dismissed", None, None).unwrap();
        let s = stats(&store, "r").unwrap();
        assert_eq!(s.rows, vec![("".into(), "dismissed".into(), 1), ("gotcha".into(), "accepted".into(), 1), ("gotcha".into(), "resolved".into(), 1)]);
        assert_eq!((s.accepted, s.dismissed, s.meaningful), (2, 1, false));
        assert!((s.precision.unwrap() - 2.0 / 3.0).abs() < 1e-9);
        let (lo, hi) = s.interval.unwrap();
        assert!(lo < 0.67 && hi > 0.67 && lo >= 0.0 && hi <= 1.0);
        assert!(render_stats(&s).contains("not meaningful below 30"));
        assert_eq!(render_stats(&stats(&store, "other").unwrap()), "no reactions recorded yet\n");
    }

    #[test]
    fn created_before_filters_and_strict_dates_excludes_unknown() {
        let (store, decision) = seeded();
        let at = |cut: &str, strict: bool| ReviewInput { created_before: Some(cut.into()), strict_dates: strict, ..input() };
        store.set_created_at("r", decision, Some("2026-06-01 12:00:00")).unwrap();
        assert_eq!(run_review(&store, "r", None, &at("2026-07-01 00:00:00", false), &ReviewConfig::default(), &HashSet::new()).unwrap().findings.len(), 1, "written before the change");
        assert!(run_review(&store, "r", None, &at("2026-05-01 00:00:00", false), &ReviewConfig::default(), &HashSet::new()).unwrap().findings.is_empty(), "written after the change");
        store.set_created_at("r", decision, None).unwrap();
        let loose = run_review(&store, "r", None, &at("2026-05-01 00:00:00", false), &ReviewConfig::default(), &HashSet::new()).unwrap();
        assert!(loose.findings.len() == 1 && loose.notices.iter().any(|n| n.contains("1 cited memories have no creation time")));
        assert!(run_review(&store, "r", None, &at("2026-05-01 00:00:00", true), &ReviewConfig::default(), &HashSet::new()).unwrap().findings.is_empty(), "strict drops unknown");
        assert!(run_review(&store, "r", None, &at("yesterday", false), &ReviewConfig::default(), &HashSet::new()).is_err());
    }

    #[test]
    fn a_needs_review_memory_is_not_cited() {
        let (store, decision) = seeded();
        store.set_curation("r", decision, agentops_graph::NodeProminence::NeedsReview, Some("unchecked")).unwrap();
        assert!(run_review(&store, "r", None, &input(), &ReviewConfig::default(), &HashSet::new()).unwrap().findings.is_empty());
    }

    #[test]
    fn ignored_paths_and_large_diffs_are_reported_not_reviewed() {
        let (store, _) = seeded();
        let config = ReviewConfig { ignore_paths: vec!["src/**".into()], ..ReviewConfig::default() };
        let report = run_review(&store, "r", None, &input(), &config, &HashSet::new()).unwrap();
        assert!(report.findings.is_empty() && report.notices.iter().any(|n| n == "no indexed symbols touched"));
        let config = ReviewConfig { large_diff_lines: 0, ..ReviewConfig::default() };
        assert!(run_review(&store, "r", None, &input(), &config, &HashSet::new()).unwrap().notices.iter().any(|n| n.contains("summary only")));
    }

    #[test]
    fn config_file_overrides_defaults_key_by_key() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".agentops")).unwrap();
        std::fs::write(dir.path().join(".agentops/review.toml"), "[review]\nper_run_cap = 5\n").unwrap();
        let config = ReviewConfig::load(dir.path()).unwrap();
        assert_eq!((config.per_run_cap, config.per_symbol_cap), (5, 3));
        assert!(ReviewConfig { similarity_floor: 0.1, ..config }.validate().is_err());
    }
}
