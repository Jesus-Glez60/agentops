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

/// A hosted review in the hook gives up after this; the push goes on.
pub(crate) const HOOK_TIMEOUT: Duration = Duration::from_secs(10);
/// What the installed hook runs, and how an existing hook is recognized.
const HOOK_LINE: &str = "agentops review --hook || true";
const ZERO_SHA: &str = "0000000000000000000000000000000000000000";

fn git(root: &Path, args: &[&str]) -> Result<String> {
    git_with(root, args, &[])
}

/// `git` with extra environment variables (`TZ=UTC` for dates).
fn git_with(root: &Path, args: &[&str], env: &[(&str, &str)]) -> Result<String> {
    let out = Command::new("git").args(args).envs(env.iter().copied()).current_dir(root).output().context("running git")?;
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
        let text = crate::mcp_client::call_tool_within(&marker.server_url, &marker.api_key, "review_changes", json!({ "path": marker.connection_id, "diff": input.diff, "outlines": input.outlines, "created_before": input.created_before, "strict_dates": input.strict_dates }), timeout)?;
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
pub(crate) fn feedback(path: &Path, fingerprint: &str, state: &str, reason: Option<&str>, category: Option<&str>) -> Result<()> {
    let message = match read_remote_marker(path) {
        Some(marker) => crate::mcp_client::call_tool(&marker.server_url, &marker.api_key, "review_feedback", json!({ "path": marker.connection_id, "fingerprint": fingerprint, "state": state, "reason": reason, "category": category }))?,
        None => {
            let store = agentops_mcp::open_store(path)?;
            agentops_mcp::review::record_feedback(store.as_ref(), &agentops_mcp::repo_name(path), fingerprint, state, reason, category)?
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
        out.push_str(&format!("  [{}] {}:{} {}\n      {} · {} · {}\n      agentops review dismiss {} --category {}\n", f["category"].as_str().unwrap_or(""), f["path"].as_str().unwrap_or(""), f["line"], f["message"].as_str().unwrap_or(""), evidence["prominence"].as_str().unwrap_or(""), age, evidence["key"].as_str().unwrap_or(""), f["fingerprint"].as_str().unwrap_or(""), f["category"].as_str().unwrap_or("")));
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
pub(crate) fn measure(path: &Path, n: usize, local: bool, strict_dates: bool) -> Result<()> {
    let root = repo_root(path)?;
    let commits: Vec<String> = git(&root, &["rev-list", "--first-parent", "--no-merges", &format!("-{n}"), "HEAD"])?.lines().map(String::from).collect();
    let dir = root.join(".context/review-measure");
    std::fs::create_dir_all(&dir)?;
    let stamp = agentops_graph::utc_today();
    let mut rows = Vec::new();
    let mut md = format!("# Review measurement {stamp}\n\nWhere: {}\nHEAD: {}\nDates: each commit sees only memories created before it{}\n\n| commit | subject | added | touched | findings | cut | ms | relevant (fill in) |\n|---|---|---|---|---|---|---|---|\n", if read_remote_marker(path).is_some() && !local { "hosted" } else { "local graph" }, git(&root, &["rev-parse", "--short", "HEAD"])?.trim(), if strict_dates { "; unknown-date memories left out" } else { "; unknown-date memories included (see each row's notices)" });
    let mut findings_md = String::new();
    for sha in &commits {
        let subject = git(&root, &["log", "-1", "--format=%s", sha])?.trim().to_string();
        let mut input = review_input(&root, &format!("{sha}^"), sha)?;
        // Review each commit against the memory as it stood then (gotcha 749723).
        input.created_before = Some(git_with(&root, &["log", "-1", "--format=%cd", "--date=format-local:%Y-%m-%d %H:%M:%S", sha], &[("TZ", "UTC")])?.trim().to_string());
        input.strict_dates = strict_dates;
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

/// `agentops review install-hook`: writes a pre-push hook that runs the
/// review on every push, in the hooks directory git uses here
/// (`core.hooksPath` included). An existing pre-push hook is left alone and
/// the line to add is printed instead.
pub(crate) fn install_hook(path: &Path) -> Result<()> {
    let root = repo_root(path)?;
    let dir = root.join(git(&root, &["rev-parse", "--git-path", "hooks"])?.trim());
    let hook = dir.join("pre-push");
    match std::fs::read_to_string(&hook) {
        Ok(text) if text.contains("agentops review --hook") => println!("{} already runs the review.", hook.display()),
        Ok(_) => println!("{} already exists, so it was left as it is. To review on push, add this line to it:\n\n    {HOOK_LINE}", hook.display()),
        Err(_) => {
            std::fs::create_dir_all(&dir)?;
            std::fs::write(&hook, format!("#!/bin/sh\n# AgentOps memory-grounded review: advisory, never blocks the push.\n# Skip it once with `git push --no-verify`.\n{HOOK_LINE}\n"))?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755))?;
            }
            println!("Installed {}. Every push now prints the recorded decisions and gotchas behind the code it changes; it never blocks.", hook.display());
        }
    }
    Ok(())
}

/// `agentops relink [--apply]`: the stale note-to-symbol links, listed or
/// deleted where this repo's memory lives.
pub(crate) fn relink(path: &Path, apply: bool) -> Result<()> {
    let text = match read_remote_marker(path) {
        Some(marker) => {
            let tool = if apply { "relink_apply" } else { "relink_report" };
            let text = crate::mcp_client::call_tool(&marker.server_url, &marker.api_key, tool, json!({ "path": marker.connection_id }))?;
            text.lines().take_while(|l| !l.starts_with("result: ")).map(|l| format!("{l}\n")).collect()
        }
        None => {
            let store = agentops_mcp::open_store(path)?;
            let stale = agentops_notes::relink(store.as_ref(), &agentops_mcp::repo_name(path), apply)?;
            let mut out = format!("{} link(s) {}.\n", stale.len(), if apply { "removed" } else { "would be removed" });
            for l in &stale {
                out.push_str(&format!("- \"{}\" -> {}\n", l.note, l.symbol));
            }
            out
        }
    };
    print!("{text}");
    if !apply {
        println!("Nothing was changed. Run `agentops relink --apply` to delete these.");
    }
    Ok(())
}

/// `agentops review stats`: reaction counts and precision, from where this
/// repo's reviews run.
pub(crate) fn stats(path: &Path) -> Result<()> {
    let text = match read_remote_marker(path) {
        Some(marker) => {
            let text = crate::mcp_client::call_tool(&marker.server_url, &marker.api_key, "review_stats", json!({ "path": marker.connection_id }))?;
            text.lines().take_while(|l| !l.starts_with("result: ")).map(|l| format!("{l}\n")).collect()
        }
        None => {
            let store = agentops_mcp::open_store(path)?;
            agentops_mcp::review::render_stats(&agentops_mcp::review::stats(store.as_ref(), &agentops_mcp::repo_name(path))?)
        }
    };
    print!("{text}");
    Ok(())
}

/// The base to review a pushed `local` sha against: what the remote has,
/// or for a new branch (all-zero remote sha, or one not here) its
/// merge-base with `origin/HEAD`.
fn push_base(root: &Path, local: &str, remote: &str) -> Option<String> {
    if remote != ZERO_SHA && git(root, &["cat-file", "-e", &format!("{remote}^{{commit}}")]).is_ok() {
        return Some(remote.to_string());
    }
    ["origin/HEAD", "origin/main", "origin/master"].iter().find_map(|r| git(root, &["merge-base", local, r]).ok().map(|s| s.trim().to_string()))
}

/// The ranges a pre-push hook's stdin names
/// (`<local ref> <local sha> <remote ref> <remote sha>` per line), as
/// `(base, head)`; deletions and ranges with no base are skipped.
fn pushed_ranges(root: &Path, stdin: &str) -> Vec<(String, String)> {
    stdin
        .lines()
        .filter_map(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            let (local, remote) = (*f.get(1)?, *f.get(3)?);
            if local == ZERO_SHA {
                return None;
            }
            push_base(root, local, remote).filter(|base| base != local).map(|base| (base, local.to_string()))
        })
        .collect()
}

/// The hook's review of what `stdin` (git's pre-push lines) pushes, as the
/// text to print.
fn hook_on(path: &Path, stdin: &str) -> Result<String> {
    let root = repo_root(path)?;
    let mut out = String::new();
    for (base, head) in pushed_ranges(&root, stdin) {
        out.push_str(&render(&review(path, &review_input(&root, &base, &head)?, Some(HOOK_TIMEOUT), false)?));
    }
    Ok(out)
}

/// `agentops review --hook`, run by the pre-push hook: reviews each pushed
/// range and prints the result to stderr. Fails open: any error, an
/// unreachable server or a timeout is a one-line warning, never a blocked
/// push, so it always returns Ok.
pub(crate) fn hook(path: &Path) -> Result<()> {
    let mut stdin = String::new();
    let result = std::io::Read::read_to_string(&mut std::io::stdin(), &mut stdin).map_err(anyhow::Error::from).and_then(|_| hook_on(path, &stdin));
    match result {
        Ok(text) => eprint!("{text}"),
        Err(e) => eprintln!("agentops review: skipped ({e:#}); the push goes on."),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo() -> (tempfile::TempDir, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let g = |args: &[&str]| {
            let out = Command::new("git").args(args).current_dir(dir.path()).env_clear().env("PATH", std::env::var("PATH").unwrap()).env("HOME", dir.path()).output().unwrap();
            assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
            String::from_utf8_lossy(&out.stdout).trim().to_string()
        };
        g(&["init", "-q", "-b", "main"]);
        g(&["-c", "user.email=a@b", "-c", "user.name=a", "commit", "-q", "--allow-empty", "-m", "one"]);
        let first = g(&["rev-parse", "HEAD"]);
        g(&["-c", "user.email=a@b", "-c", "user.name=a", "commit", "-q", "--allow-empty", "-m", "two"]);
        let second = g(&["rev-parse", "HEAD"]);
        (dir, first, second)
    }

    #[test]
    fn feedback_category_round_trips_through_the_cli() {
        let (dir, _, _) = repo();
        let fp = "ab".repeat(32);
        feedback(dir.path(), &fp, "dismissed", Some("fine"), Some("gotcha")).unwrap();
        let store = agentops_mcp::open_store(dir.path()).unwrap();
        let rows = store.review_states(&agentops_mcp::repo_name(dir.path())).unwrap();
        assert_eq!((rows[0].category.as_str(), rows[0].state.as_str()), ("gotcha", "dismissed"));
    }

    #[test]
    fn the_printed_dismiss_command_carries_the_category() {
        let report = json!({ "findings": [{ "category": "decision", "path": "a.rs", "line": 3, "message": "m", "fingerprint": "f".repeat(64), "evidence": [{ "key": "decision:x", "prominence": "Full", "age_days": null }] }], "touched": ["k"] });
        assert!(render(&report).contains(&format!("agentops review dismiss {} --category decision", "f".repeat(64))));
    }

    #[test]
    fn pushed_ranges_use_the_remote_sha_and_skip_deletions() {
        let (dir, first, second) = repo();
        let stdin = format!("refs/heads/main {second} refs/heads/main {first}\n(delete) {ZERO_SHA} refs/heads/old {first}\n");
        assert_eq!(pushed_ranges(dir.path(), &stdin), vec![(first, second)]);
    }

    #[test]
    fn a_new_branch_with_no_origin_has_no_base_and_is_skipped() {
        let (dir, _, second) = repo();
        assert!(pushed_ranges(dir.path(), &format!("refs/heads/x {second} refs/heads/x {ZERO_SHA}\n")).is_empty());
    }

    #[test]
    fn an_unreachable_server_fails_the_review_fast_so_the_hook_lets_the_push_go_on() {
        let (dir, first, second) = repo();
        std::fs::create_dir_all(dir.path().join(".context")).unwrap();
        crate::remote_marker::write_remote_marker_file(&dir.path().join(".context/agentops-remote.json"), r#"{"server_url":"http://127.0.0.1:1","connection_id":"c","api_key":"k"}"#).unwrap();
        let start = std::time::Instant::now();
        assert!(hook_on(dir.path(), &format!("refs/heads/main {second} refs/heads/main {first}\n")).is_err());
        assert!(start.elapsed() < HOOK_TIMEOUT);
    }

    #[test]
    fn install_writes_an_executable_hook_and_never_touches_an_existing_one() {
        let (dir, _, _) = repo();
        install_hook(dir.path()).unwrap();
        let hook = dir.path().join(".git/hooks/pre-push");
        let text = std::fs::read_to_string(&hook).unwrap();
        assert!(text.starts_with("#!/bin/sh") && text.contains(HOOK_LINE));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&hook).unwrap().permissions().mode() & 0o111, 0o111);
        }
        std::fs::write(&hook, "#!/bin/sh\nmy-own-check\n").unwrap();
        install_hook(dir.path()).unwrap();
        assert_eq!(std::fs::read_to_string(&hook).unwrap(), "#!/bin/sh\nmy-own-check\n");
    }
}
