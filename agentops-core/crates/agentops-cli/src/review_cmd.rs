//! `agentops review`: the memory-grounded review of a branch's changes
//! (R1). The diff and the new side of each touched file are read from git
//! here, redacted, and reviewed by `agentops_mcp::review::run_review` —
//! on the hosted server through `review_changes` when this repo has a
//! remote marker, else against the local graph.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use agentops_mcp::review::impact::outline;
use agentops_mcp::review::{diff, ReviewConfig, ReviewInput};
use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::remote_marker::read_remote_marker;

fn git(root: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git").args(args).current_dir(root).output().context("running git")?;
    anyhow::ensure!(out.status.success(), "git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn repo_root(path: &Path) -> Result<PathBuf> {
    Ok(PathBuf::from(git(path, &["rev-parse", "--show-toplevel"])?.trim()))
}

/// The `-U0` diff `base...head` and each touched file's outline at `head`
/// (its symbols, with source only for the touched ones: whole files overran
/// the server's request limit), all redacted before anything leaves this
/// machine (best effort: the redactor misses some unquoted secrets, gotcha
/// 657636).
pub(crate) fn review_input(root: &Path, base: &str, head: &str) -> Result<ReviewInput> {
    let raw = git(root, &["diff", "-U0", "--no-color", "--no-ext-diff", &format!("{base}...{head}")])?;
    let mut outlines = HashMap::new();
    for f in diff::parse(&raw) {
        if let Ok(text) = git(root, &["show", &format!("{head}:{}", f.path)]) {
            outlines.extend(outline(&f.path, &agentops_security::redact(&text).text, &f.ranges).map(|o| (f.path.clone(), o)));
        }
    }
    Ok(ReviewInput { diff: agentops_security::redact(&raw).text, outlines, ..Default::default() })
}

/// Runs the review where this repo's memory lives and returns the report
/// as JSON (`ReviewReport`'s shape).
pub(crate) fn review(path: &Path, input: &ReviewInput, timeout: Option<Duration>, local: bool) -> Result<Value> {
    if let Some(marker) = read_remote_marker(path).filter(|_| !local) {
        let text = crate::mcp_client::call_tool_within(&marker.server_url, &marker.api_key, "review_changes", json!({ "path": marker.connection_id, "diff": input.diff, "outlines": input.outlines }), timeout)?;
        let line = text.lines().rev().find_map(|l| l.strip_prefix("result: ")).context("review_changes returned no result line")?;
        return serde_json::from_str(line).context("parsing review_changes' report");
    }
    let store = agentops_mcp::open_store(path)?;
    let repo = agentops_mcp::repo_name(path);
    let config = ReviewConfig::load(&repo_root(path)?)?;
    let dismissed = agentops_mcp::review::dismissed(store.as_ref(), &repo)?;
    let report = agentops_mcp::review::run_review(store.as_ref(), &repo, None, input, &config, &dismissed)?;
    Ok(serde_json::to_value(report)?)
}

/// `agentops review dismiss|accept|resolve <fingerprint>`: recorded where
/// this repo's reviews run, so the hook and the MCP tool both honour it.
pub(crate) fn feedback(path: &Path, fingerprint: &str, state: &str, reason: Option<&str>) -> Result<()> {
    let message = match read_remote_marker(path) {
        Some(marker) => crate::mcp_client::call_tool(&marker.server_url, &marker.api_key, "review_feedback", json!({ "path": marker.connection_id, "fingerprint": fingerprint, "state": state, "reason": reason }))?,
        None => {
            let store = agentops_mcp::open_store(path)?;
            agentops_mcp::review::record_feedback(store.as_ref(), &agentops_mcp::repo_name(path), fingerprint, state, reason, None)?
        }
    };
    println!("{message}");
    Ok(())
}

/// The report for a terminal: findings first, then what was cut or off.
pub(crate) fn render(report: &Value) -> String {
    let mut out = String::new();
    let findings = report["findings"].as_array().cloned().unwrap_or_default();
    for f in &findings {
        let evidence = &f["evidence"][0];
        let age = evidence["age_days"].as_f64().map_or("age unknown".to_string(), |d| format!("{d:.0}d old"));
        out.push_str(&format!("  [{}] {}:{} {}\n      {} · {} · {}\n      agentops review dismiss {}\n", f["category"].as_str().unwrap_or(""), f["path"].as_str().unwrap_or(""), f["line"], f["message"].as_str().unwrap_or(""), evidence["prominence"].as_str().unwrap_or(""), age, evidence["key"].as_str().unwrap_or(""), f["fingerprint"].as_str().unwrap_or("")));
    }
    let header = format!("agentops review: {} finding(s) on {} touched symbol(s)", findings.len(), report["touched"].as_array().map_or(0, |a| a.len()));
    let mut tail = Vec::new();
    if let Some(n) = report["overflow"].as_u64().filter(|&n| n > 0) {
        tail.push(format!("{n} more cut by the caps"));
    }
    if let Some(n) = report["hidden"].as_u64().filter(|&n| n > 0) {
        tail.push(format!("{n} hidden (dismissed)"));
    }
    if let Some(n) = report["not_indexed"].as_array().map(|a| a.len()).filter(|&n| n > 0) {
        tail.push(format!("{n} changed symbol(s) not indexed yet"));
    }
    if let Some(at) = report["last_scan"].as_str() {
        tail.push(format!("graph last scanned {at}"));
    }
    for n in report["notices"].as_array().into_iter().flatten() {
        tail.push(n.as_str().unwrap_or("").to_string());
    }
    format!("{header}\n{out}{}", tail.iter().map(|t| format!("  - {t}\n")).collect::<String>())
}

pub(crate) fn run(path: &Path, base: Option<&str>, as_json: bool) -> Result<()> {
    let root = repo_root(path)?;
    let base = match base {
        Some(b) => b.to_string(),
        None => git(&root, &["rev-parse", "--abbrev-ref", "origin/HEAD"]).map(|s| s.trim().to_string()).unwrap_or_else(|_| "origin/main".into()),
    };
    let report = review(path, &review_input(&root, &base, "HEAD")?, None, false)?;
    if as_json {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        print!("{}", render(&report));
    }
    Ok(())
}

/// The measurement gate: replays the last `n` first-parent commits through
/// the review and writes, per commit, what came out and how long it took,
/// with an empty `relevant` column for a person to fill in. The first call
/// is timed apart from the rest (cold start).
pub(crate) fn measure(path: &Path, n: usize, local: bool) -> Result<()> {
    let root = repo_root(path)?;
    let commits: Vec<String> = git(&root, &["rev-list", "--first-parent", "--no-merges", &format!("-{n}"), "HEAD"])?.lines().map(String::from).collect();
    let dir = root.join(".context/review-measure");
    std::fs::create_dir_all(&dir)?;
    let stamp = agentops_graph::utc_today();
    let mut rows = Vec::new();
    let mut md = format!("# Review measurement {stamp}\n\nWhere: {}\n\n| commit | subject | added | touched | findings | cut | ms | relevant (fill in) |\n|---|---|---|---|---|---|---|---|\n", if read_remote_marker(path).is_some() && !local { "hosted" } else { "local graph" });
    let mut findings_md = String::new();
    for sha in &commits {
        let subject = git(&root, &["log", "-1", "--format=%s", sha])?.trim().to_string();
        let input = review_input(&root, &format!("{sha}^"), sha)?;
        let added: usize = diff::parse(&input.diff).iter().map(|f| f.added.len()).sum();
        let start = Instant::now();
        let report = review(path, &input, None, local);
        let ms = start.elapsed().as_millis();
        let (findings, touched, cut) = match &report {
            Ok(r) => (r["findings"].as_array().map_or(0, |a| a.len()), r["touched"].as_array().map_or(0, |a| a.len()), r["overflow"].as_u64().unwrap_or(0)),
            Err(_) => (0, 0, 0),
        };
        md.push_str(&format!("| {} | {} | {added} | {touched} | {findings} | {cut} | {ms} | |\n", &sha[..8], subject.replace('|', "/")));
        match &report {
            Ok(r) => {
                findings_md.push_str(&format!("\n## {} {subject}\n\n", &sha[..8]));
                for f in r["findings"].as_array().into_iter().flatten() {
                    findings_md.push_str(&format!("- [ ] relevant? `{}` {}\n", f["path"].as_str().unwrap_or(""), f["message"].as_str().unwrap_or("")));
                }
            }
            Err(e) => findings_md.push_str(&format!("\n## {} {subject}\n\nerror: {e:#}\n", &sha[..8])),
        }
        rows.push(json!({ "commit": sha, "subject": subject, "added": added, "ms": ms, "report": report.as_ref().ok(), "error": report.as_ref().err().map(|e| format!("{e:#}")) }));
        eprintln!("{} {findings} finding(s), {cut} cut, {ms} ms", &sha[..8]);
    }
    let base = dir.join(format!("{stamp}"));
    std::fs::write(base.with_extension("jsonl"), rows.iter().map(|r| r.to_string() + "\n").collect::<String>())?;
    std::fs::write(base.with_extension("md"), md + "\nThe first row's time includes cold start.\n" + &findings_md)?;
    println!("Wrote {} and .jsonl", base.with_extension("md").display());
    Ok(())
}
