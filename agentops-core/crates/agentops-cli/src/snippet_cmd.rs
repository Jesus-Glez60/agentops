//! `agentops snippet install` and `agentops snippet check` (H7a): a snippet
//! from the user's personal memories becomes a Claude Code skill in
//! `~/.claude/skills/<name>/`, and its own test runs here, never on the
//! server. Both show what they will write or run and ask first, unless
//! `--yes`. A passing check is the snippet's own test, written with it:
//! a regression signal, not a safety review.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use agentops_mcp::snippet::{self, Snippet, CHECK_SCRIPT};
use anyhow::{Context, Result};
use serde_json::{json, Value};

use crate::remote_marker::{read_remote_marker, RemoteMcpMarker};

/// How long `check` lets a snippet's test run.
pub(crate) const CHECK_TIMEOUT: Duration = Duration::from_secs(120);
/// The most of a check's output kept, and sent to the server.
const OUTPUT_MAX: usize = 4 * 1024;
/// The `PATH` a check runs with: system tools and the usual package
/// managers' bins, nothing from the user's shell.
const CHECK_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";

fn marker(path: &Path) -> Result<RemoteMcpMarker> {
    read_remote_marker(path).with_context(|| format!("{}: {}", path.display(), snippet::NEEDS_PERSONAL))
}

/// The live snippet `name`, as `list_snippets` returns it.
fn fetch(marker: &RemoteMcpMarker, name: &str) -> Result<Snippet> {
    let text = crate::mcp_client::call_tool(&marker.server_url, &marker.api_key, "list_snippets", json!({ "path": "personal", "name": name }))?;
    let line = text.lines().rev().find_map(|l| l.strip_prefix("result: ")).context("list_snippets returned no result line")?;
    let value: Value = serde_json::from_str(line).context("parsing list_snippets' result")?;
    serde_json::from_value(value["snippet"].clone()).context("reading the snippet")
}

/// Writes the skill folder for `s` under `dir`: SKILL.md and its files,
/// with `scripts/check` executable.
pub(crate) fn render(s: &Snippet, dir: &Path) -> Result<PathBuf> {
    let problems = snippet::lint(s);
    anyhow::ensure!(problems.is_empty(), "snippet {} isn't valid, so it isn't installed:\n- {}", s.name, problems.join("\n- "));
    let root = dir.join(&s.name);
    std::fs::create_dir_all(&root)?;
    std::fs::write(root.join("SKILL.md"), s.skill_md())?;
    for file in &s.files {
        let path = root.join(&file.path);
        std::fs::create_dir_all(path.parent().context("file without a folder")?)?;
        std::fs::write(&path, &file.content)?;
        #[cfg(unix)]
        if file.exec {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
        }
    }
    Ok(root)
}

fn global_skills_dir() -> Result<PathBuf> {
    Ok(dirs::home_dir().context("no home directory")?.join(".claude").join("skills"))
}

/// Asks before a write or a run; `--yes` answers for a script.
fn confirm(yes: bool, question: &str) -> Result<bool> {
    if yes {
        return Ok(true);
    }
    use std::io::{BufRead, IsTerminal, Write};
    anyhow::ensure!(std::io::stdin().is_terminal(), "{question} needs a yes: run it in a terminal, or pass --yes");
    print!("{question} [y/N] ");
    std::io::stdout().flush()?;
    let mut answer = String::new();
    std::io::stdin().lock().read_line(&mut answer)?;
    Ok(matches!(answer.trim(), "y" | "Y" | "yes"))
}

/// Shows a snippet the way it will land: SKILL.md, then each file.
fn show(s: &Snippet) {
    println!("{}", s.skill_md());
    for f in &s.files {
        println!("--- {}{} ---\n{}", f.path, if f.exec { " (executable)" } else { "" }, f.content);
    }
    let l = &s.lineage;
    println!("From {} ({}) at commit {}, version {}.", l.repo, l.symbol, l.commit, l.version);
}

pub(crate) fn install(path: &Path, name: &str, yes: bool) -> Result<()> {
    let marker = marker(path)?;
    let s = fetch(&marker, name)?;
    install_into(&s, &global_skills_dir()?, yes)?;
    // The install counts as use, and names this repo (H8e). It is done
    // either way: a failed report only leaves the use unrecorded.
    let report = crate::mcp_client::call_tool(&marker.server_url, &marker.api_key, "record_snippet_install", json!({ "path": marker.connection_id, "name": name }));
    if let Err(e) = report {
        eprintln!("warning: the install wasn't recorded on the server, so it doesn't count as use yet: {e:#}");
    }
    Ok(())
}

/// Installs `s` into `skills_dir` (its own folder there, with the
/// agentops ownership marker); refuses a folder the user made themselves.
pub(crate) fn install_into(s: &Snippet, skills_dir: &Path, yes: bool) -> Result<()> {
    let staged = tempfile::tempdir()?;
    render(s, staged.path())?;
    show(s);
    let dest = skills_dir.join(&s.name);
    println!("This writes {}. Claude Code loads it in every repo; it can run the scripts above.", dest.display());
    if !confirm(yes, &format!("Install snippet {}?", s.name))? {
        anyhow::bail!("not installed");
    }
    let written = crate::merge_global_skills(staged.path(), skills_dir)?;
    anyhow::ensure!(written == 1, "{} is your own skill (no agentops marker), so it was left alone; remove or rename it to install snippet {}", dest.display(), s.name);
    println!("Installed {} v{} to {}.", s.name, s.lineage.version, dest.display());
    Ok(())
}

/// The outcome of one run of a snippet's `scripts/check`.
#[derive(Debug)]
pub(crate) struct CheckRun {
    pub passed: bool,
    pub output: String,
}

/// Runs `scripts/check` from a copy of `installed` in a temp folder, with
/// `HOME` there and only `CHECK_PATH`, in its own process group so a
/// timeout stops everything it started.
pub(crate) fn run_check(installed: &Path, timeout: Duration) -> Result<CheckRun> {
    let work = tempfile::tempdir()?;
    crate::copy_dir_recursive(installed, work.path())?;
    let log_path = work.path().join(".check-output");
    let log = std::fs::File::create(&log_path)?;
    let mut command = Command::new(work.path().join(CHECK_SCRIPT));
    command.current_dir(work.path()).env_clear().env("HOME", work.path()).env("PATH", CHECK_PATH).stdin(Stdio::null()).stdout(log.try_clone()?).stderr(log);
    #[cfg(unix)]
    std::os::unix::process::CommandExt::process_group(&mut command, 0);
    let mut child = command.spawn().with_context(|| format!("starting {CHECK_SCRIPT}"))?;
    let deadline = Instant::now() + timeout;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if Instant::now() >= deadline {
            crate::router::drivers::stop(&mut child);
            break None;
        }
        std::thread::sleep(Duration::from_millis(100));
    };
    let mut output = String::from_utf8_lossy(&std::fs::read(&log_path)?).into_owned();
    if output.len() > OUTPUT_MAX {
        let cut = (0..=OUTPUT_MAX).rev().find(|&i| output.is_char_boundary(i)).unwrap_or(0);
        output.truncate(cut);
        output.push_str("\n[output cut]");
    }
    Ok(match status {
        Some(status) => CheckRun { passed: status.success(), output: if status.success() { output } else { format!("{}\n{status}", output.trim_end()) } },
        None => CheckRun { passed: false, output: format!("timed out after {} s\n{output}", timeout.as_secs()) },
    })
}

/// Whether the installed folder holds exactly what `s` renders to.
fn matches_live(s: &Snippet, installed: &Path) -> Result<bool> {
    let staged = tempfile::tempdir()?;
    let fresh = render(s, staged.path())?;
    Ok(files_under(&fresh, &fresh)? == files_under(installed, installed)?)
}

/// Every file under `dir` but the ownership marker, relative to `root`,
/// with its bytes, sorted.
fn files_under(root: &Path, dir: &Path) -> Result<Vec<(PathBuf, Vec<u8>)>> {
    let mut out = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            out.extend(files_under(root, &path)?);
        } else {
            let rel = path.strip_prefix(root)?.to_path_buf();
            if rel != Path::new(crate::GLOBAL_SKILL_MARKER) {
                out.push((rel, std::fs::read(&path)?));
            }
        }
    }
    out.sort();
    Ok(out)
}

pub(crate) fn check(path: &Path, name: &str, yes: bool) -> Result<()> {
    let marker = marker(path)?;
    let installed = global_skills_dir()?.join(name);
    anyhow::ensure!(installed.join(crate::GLOBAL_SKILL_MARKER).exists(), "snippet {name} isn't installed by agentops; run `agentops snippet install {name}` first");
    let live = fetch(&marker, name)?;
    if !matches_live(&live, &installed)? {
        println!("WARNING: the installed copy differs from your saved snippet {name} v{}; run `agentops snippet install {name}` to update it. Checking the installed copy.", live.lineage.version);
    }
    let script = std::fs::read_to_string(installed.join(CHECK_SCRIPT)).with_context(|| format!("reading {}", installed.join(CHECK_SCRIPT).display()))?;
    println!("--- {CHECK_SCRIPT} ---\n{script}");
    println!("It runs from a temp copy, with HOME there and PATH={CHECK_PATH}, for up to {} s; only pass or fail and its first line go to the server.", CHECK_TIMEOUT.as_secs());
    if !confirm(yes, &format!("Run snippet {name}'s check?"))? {
        anyhow::bail!("not run");
    }
    let run = run_check(&installed, CHECK_TIMEOUT)?;
    println!("{}", run.output.trim_end());
    let first = run.output.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("").to_string();
    let reply = crate::mcp_client::call_tool(&marker.server_url, &marker.api_key, "record_snippet_check", json!({ "path": "personal", "name": name, "passed": run.passed, "output": first }))?;
    println!("{reply}");
    if !run.passed {
        anyhow::bail!("snippet {name}'s check failed. The installed skill at {} is still active in Claude Code; remove that folder until it passes", installed.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use agentops_mcp::snippet::{Lineage, SnippetFile};

    fn snippet(check: &str) -> Snippet {
        Snippet {
            name: "atomic-claim".into(),
            description: "Claim one queued row atomically".into(),
            body: "## What it does\nx\n\n## Inputs\nx\n\n## Minimal example\n```sh\nx\n```\n\n## Variants\nx\n\n## When not to use it\nx".into(),
            files: vec![SnippetFile { path: CHECK_SCRIPT.into(), content: check.into(), exec: true }, SnippetFile { path: "references/x.txt".into(), content: "ref\n".into(), exec: false }],
            lineage: Lineage { version: 1, ..Default::default() },
            match_words: vec!["claim".into(), "queued".into(), "status".into()],
        }
    }

    #[test]
    fn install_writes_the_skill_with_its_marker_and_refuses_a_folder_the_user_owns() {
        let skills = tempfile::tempdir().unwrap();
        install_into(&snippet("#!/bin/sh\ntrue\n"), skills.path(), true).unwrap();
        let dir = skills.path().join("atomic-claim");
        assert!(dir.join(crate::GLOBAL_SKILL_MARKER).exists());
        assert!(std::fs::read_to_string(dir.join("SKILL.md")).unwrap().starts_with("---\nname: atomic-claim\n"));
        assert_eq!(std::fs::read_to_string(dir.join("references/x.txt")).unwrap(), "ref\n");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(dir.join(CHECK_SCRIPT)).unwrap().permissions().mode() & 0o111, 0o111);
            assert_eq!(std::fs::metadata(dir.join("references/x.txt")).unwrap().permissions().mode() & 0o111, 0);
        }
        assert!(matches_live(&snippet("#!/bin/sh\ntrue\n"), &dir).unwrap());
        assert!(!matches_live(&snippet("#!/bin/sh\nfalse\n"), &dir).unwrap());

        let mine = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(mine.path().join("atomic-claim")).unwrap();
        std::fs::write(mine.path().join("atomic-claim/SKILL.md"), "mine").unwrap();
        assert!(format!("{:#}", install_into(&snippet("#!/bin/sh\ntrue\n"), mine.path(), true).unwrap_err()).contains("your own skill"));
        assert_eq!(std::fs::read_to_string(mine.path().join("atomic-claim/SKILL.md")).unwrap(), "mine");
    }

    #[test]
    fn install_and_check_need_a_yes_outside_a_terminal() {
        // Test runs have no terminal on stdin.
        let skills = tempfile::tempdir().unwrap();
        let err = install_into(&snippet("#!/bin/sh\ntrue\n"), skills.path(), false).unwrap_err();
        assert!(format!("{err:#}").contains("pass --yes"), "{err:#}");
        assert!(!skills.path().join("atomic-claim").exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_check_runs_scrubbed_and_reports_pass_fail_and_timeouts() {
        let run = |check: &str, timeout: Duration| {
            let skills = tempfile::tempdir().unwrap();
            let dir = render(&snippet(check), skills.path()).unwrap();
            run_check(&dir, timeout).unwrap()
        };
        // `cargo test` sets CARGO; the check must not inherit it.
        assert!(std::env::var_os("CARGO").is_some());
        let ok = run("#!/bin/sh\necho \"home=$HOME path=$PATH secret=${CARGO:-none}\"\ncat references/x.txt\n", CHECK_TIMEOUT);
        assert!(ok.passed, "{ok:?}");
        assert!(ok.output.contains(&format!("path={CHECK_PATH} secret=none")), "{ok:?}");
        assert!(!ok.output.contains(&format!("home={}", std::env::var("HOME").unwrap_or_default())), "{ok:?}");
        assert!(ok.output.contains("ref"), "{ok:?}");

        let failed = run("#!/bin/sh\necho 'FAIL: expected 1'\nexit 3\n", CHECK_TIMEOUT);
        // The script's own message comes first: its first line is what the server keeps.
        assert!(!failed.passed && failed.output.starts_with("FAIL: expected 1\n") && failed.output.contains("exit status: 3"), "{failed:?}");

        let big = run("#!/bin/sh\nhead -c 20000 /dev/zero | tr '\\0' 'a'\n", CHECK_TIMEOUT);
        assert!(big.passed && big.output.len() < OUTPUT_MAX + 32 && big.output.ends_with("[output cut]"), "{}", big.output.len());

        // The child it starts is stopped with it: the marker file is never written.
        let skills = tempfile::tempdir().unwrap();
        let marker = skills.path().join("child-survived");
        let script = format!("#!/bin/sh\n(sleep 3; touch {}) &\nsleep 30\n", marker.display());
        let dir = render(&snippet(&script), skills.path()).unwrap();
        let started = Instant::now();
        let timed_out = run_check(&dir, Duration::from_secs(1)).unwrap();
        assert!(!timed_out.passed && timed_out.output.starts_with("timed out after 1 s"), "{timed_out:?}");
        assert!(started.elapsed() < Duration::from_secs(15));
        std::thread::sleep(Duration::from_secs(4));
        assert!(!marker.exists(), "the check's background child outlived the timeout");
    }
}
