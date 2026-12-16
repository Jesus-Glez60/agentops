//! `agentops doctor hooks` (H8b): compares the AgentOps hooks installed in
//! a repo with what this CLI would install. `connect` installs hooks once
//! and nothing checked them afterwards; an old CLI, a hand edit or the
//! pre-2026-10-09 hook format (gotcha 54240) left hooks that never fired.
//! It only reads: the fix is the `agentops connect` line it prints.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;

use crate::{hook_command, CLAUDE_HOOKS, CLAUDE_VERIFY_GATE, CODEX_HOOKS, CODEX_HOOKS_PATH, CODEX_VERIFY_GATE};

/// What is wrong with one event's hook.
#[derive(Debug, PartialEq)]
pub(crate) enum Finding {
    /// The event has no AgentOps hook.
    Missing { event: String },
    /// The event's AgentOps hook differs from what this CLI installs, or
    /// there is more than one.
    Stale { event: String, found: Vec<String>, expected: String },
    /// An AgentOps hook on an event this CLI doesn't install.
    Extra { event: String, command: String },
    /// A bare `{"command": ..}` object instead of a matcher-group array:
    /// the host never runs it (gotcha 54240).
    Legacy { event: String },
}

impl std::fmt::Display for Finding {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Finding::Missing { event } => write!(f, "missing: {event}"),
            Finding::Stale { event, found, expected } => write!(f, "stale: {event} runs {} (expected `{expected}`)", found.iter().map(|c| format!("`{c}`")).collect::<Vec<_>>().join(", ")),
            Finding::Extra { event, command } => write!(f, "extra: {event} runs `{command}`, which this CLI doesn't install"),
            Finding::Legacy { event } => write!(f, "old format: {event} is a bare object, which the host never runs"),
        }
    }
}

fn is_ours(command: &str) -> bool {
    command.starts_with(crate::AGENTOPS_HOOK_COMMAND)
}

/// One installed AgentOps handler: its command and timeout, shown as the
/// command with ` (timeout Ns)` when it has one, so a changed timeout
/// reads as stale too.
fn describe(handler: &Value) -> Option<String> {
    let command = handler.get("command")?.as_str().filter(|c| is_ours(c))?;
    Some(match handler.get("timeout").and_then(Value::as_u64) {
        Some(secs) => format!("{command} (timeout {secs}s)"),
        None => command.to_string(),
    })
}

/// Checks one hooks file's parsed contents against `table`. The
/// `--compress` choice is read from the file itself: a PreToolUse command
/// carrying it was installed with `--compress-commands` on purpose.
pub(crate) fn check(root: &Value, table: &[(&str, &str, Option<u64>)], codex: bool) -> Vec<Finding> {
    let hooks = root.get("hooks").and_then(Value::as_object);
    let mut installed: Vec<(String, Vec<String>)> = Vec::new();
    let mut findings = Vec::new();
    for (event, value) in hooks.into_iter().flatten() {
        match value {
            Value::Array(groups) => {
                let ours: Vec<String> = groups.iter().filter_map(|g| g.get("hooks").and_then(Value::as_array)).flatten().filter_map(describe).collect();
                if !ours.is_empty() {
                    installed.push((event.clone(), ours));
                }
            }
            other if describe(other).is_some() => findings.push(Finding::Legacy { event: event.clone() }),
            _ => {}
        }
    }
    let compress = installed.iter().flat_map(|(_, cmds)| cmds).any(|c| c.contains(" --compress"));
    // The verify gate is opt-in (H8c): expected when ours is on Stop.
    let gate = if codex { CODEX_VERIFY_GATE } else { CLAUDE_VERIFY_GATE };
    let mut table = table.to_vec();
    if installed.iter().any(|(e, _)| e == gate.0) {
        table.push(gate);
    }
    let table = &table[..];
    for (event, flag, timeout) in table {
        if findings.iter().any(|f| matches!(f, Finding::Legacy { event: e } if e == event)) {
            continue;
        }
        let expected = match timeout {
            Some(secs) => format!("{} (timeout {secs}s)", hook_command(event, flag, codex, compress)),
            None => hook_command(event, flag, codex, compress),
        };
        match installed.iter().find(|(e, _)| e == event) {
            None => findings.push(Finding::Missing { event: event.to_string() }),
            Some((_, found)) if found.len() == 1 && found[0] == expected => {}
            Some((_, found)) => findings.push(Finding::Stale { event: event.to_string(), found: found.clone(), expected }),
        }
    }
    for (event, cmds) in &installed {
        if !table.iter().any(|(e, _, _)| e == event) {
            findings.extend(cmds.iter().map(|c| Finding::Extra { event: event.clone(), command: c.clone() }));
        }
    }
    findings
}

fn read_json(path: &Path) -> Result<Option<Value>> {
    if !path.exists() {
        return Ok(None);
    }
    let raw = std::fs::read_to_string(path).with_context(|| format!("reading {}", path.display()))?;
    if raw.trim().is_empty() {
        return Ok(Some(Value::Object(Default::default())));
    }
    serde_json::from_str(&raw).map(Some).with_context(|| format!("{} isn't valid JSON", path.display()))
}

fn has_ours(root: &Value) -> bool {
    root.get("hooks").and_then(Value::as_object).is_some_and(|hooks| {
        hooks.values().any(|v| match v {
            Value::Array(groups) => groups.iter().filter_map(|g| g.get("hooks").and_then(Value::as_array)).flatten().any(|h| describe(h).is_some()),
            other => describe(other).is_some(),
        })
    })
}

/// Whether Codex trusts `repo`, from `[projects."<path>"].trust_level` in
/// `codex_config` (Codex's `config.toml`). Codex also asks for each project
/// hook to be reviewed in `/hooks`; that state isn't in the file, so it
/// can't be checked here.
pub(crate) fn codex_trust(codex_config: &str, repo: &Path) -> String {
    let Ok(config) = codex_config.parse::<toml::Table>() else { return "unknown (Codex's config.toml isn't valid TOML)".to_string() };
    let Some(projects) = config.get("projects").and_then(|p| p.as_table()) else { return "not trusted (no projects in Codex's config.toml)".to_string() };
    let level = |p: &Path| projects.get(&p.display().to_string()).and_then(|e| e.get("trust_level")).and_then(|l| l.as_str()).map(str::to_string);
    match level(repo) {
        Some(l) if l == "trusted" => "trusted".to_string(),
        Some(l) => format!("not trusted (trust_level = \"{l}\")"),
        None => match repo.ancestors().skip(1).find_map(|a| level(a).filter(|l| l == "trusted").map(|_| a.to_path_buf())) {
            Some(a) => format!("not listed; {} is trusted, and whether Codex applies that here is unverified", a.display()),
            None => "not trusted: open the project in Codex and trust it".to_string(),
        },
    }
}

/// The approval gate's state in `repo` (ADR 0059), on one line, with how
/// often it stopped a call in the last 7 days.
fn gate_line(repo: &Path) -> String {
    match crate::gate_cmd::read_gate(repo) {
        Ok(Some(g)) if g.enabled => {
            let s = crate::gate_cmd::stops_since(repo, crate::recall_eval::unix_secs().saturating_sub(7 * 86_400));
            // ADR 0059's target: at most one ask per 25 gated calls.
            let rate = if s.asks == 0 { String::new() } else { format!(", 1 ask per {} calls; target 1 per 25", s.calls / s.asks) };
            let top = if s.top_drift.is_empty() { String::new() } else { format!("; top drift: {}", s.top_drift.iter().map(|(k, n)| format!("{k} {n}")).collect::<Vec<_>>().join(", ")) };
            format!("approval gate: on (last 7 days: {} gated calls, {} asks, {} denies, {} drift outside the plan's Scope{rate}{top})", s.calls, s.asks, s.denies, s.drift)
        }
        Ok(Some(_)) => "approval gate: off (`agentops gate on` turns it on)".into(),
        Ok(None) => "approval gate: off (no file; `agentops gate on` turns it on)".into(),
        Err(e) => format!("approval gate: {e:#}; Claude Code edits here are blocked until it's fixed"),
    }
}

/// `agentops doctor hooks`.
pub(crate) fn hooks(path: &Path) -> Result<()> {
    let repo = path.canonicalize().with_context(|| format!("resolving {}", path.display()))?;
    let claude_dir = repo.join(".claude");
    // A guest connect writes the untracked settings.local.json instead
    // (guest_connect); check whichever holds our hooks.
    // `connect --global` puts the suite in the user's own files instead;
    // they count here too, after the repo's.
    let home = dirs::home_dir();
    let mut candidates: Vec<PathBuf> = ["settings.json", "settings.local.json"].iter().map(|f| claude_dir.join(f)).collect();
    candidates.extend(home.as_ref().map(|h| h.join(".claude").join("settings.json")));
    let mut claude = None;
    for file in &candidates {
        if let Some(root) = read_json(file)? {
            if has_ours(&root) {
                claude = Some((file.clone(), root));
                break;
            }
        }
    }
    let repo_codex_path = repo.join(CODEX_HOOKS_PATH);
    let repo_codex = read_json(&repo_codex_path)?.filter(has_ours);
    // With the suite at the user level, a repo's file holds at most the
    // verify gate (`install_repo_codex_hooks`), so the suite is checked
    // where it actually is.
    let user_codex_path = home.as_ref().map(|h| crate::codex_home(h).join("hooks.json"));
    let user_codex = match &user_codex_path {
        Some(path) => read_json(path)?.filter(has_ours),
        None => None,
    };
    let (codex_path, codex) = match (user_codex, &user_codex_path) {
        (Some(root), Some(path)) => (path.clone(), Some(root)),
        _ => (repo_codex_path.clone(), repo_codex.clone()),
    };
    let mut agents = Vec::new();
    let mut problems = 0;
    let mut compress = false;
    let mut work_recall_off = false;
    let mut verify_gate = false;
    let gate_installed = |root: &Value| root.get("hooks").and_then(|h| h.get("Stop")).is_some_and(|s| s.to_string().contains("agentops hook-capture"));
    match &claude {
        Some((file, root)) => {
            agents.push("claude");
            compress |= root.to_string().contains(" --compress");
            verify_gate |= gate_installed(root);
            work_recall_off = root.get("env").and_then(|e| e.get(agentops_mcp::hooks::WORK_RECALL_ENV)).and_then(Value::as_str) == Some("off");
            problems += report("claude", file, &check(root, CLAUDE_HOOKS, false));
        }
        None => println!("claude: no AgentOps hooks in {}, settings.local.json or your user settings", candidates[0].display()),
    }
    match &codex {
        Some(root) => {
            agents.push("codex");
            compress |= root.to_string().contains(" --compress");
            verify_gate |= gate_installed(root) || repo_codex.as_ref().is_some_and(gate_installed);
            problems += report("codex", &codex_path, &check(root, CODEX_HOOKS, true));
            let config = dirs::home_dir().map(|h| h.join(".codex").join("config.toml"));
            let trust = match config.as_deref().map(std::fs::read_to_string) {
                Some(Ok(text)) => codex_trust(&text, &repo),
                _ => "unknown (no ~/.codex/config.toml)".to_string(),
            };
            println!("  project trust: {trust}");
            println!("  hook review: not readable from a file; check /hooks in Codex");
        }
        None => println!("codex: no AgentOps hooks in {}", repo_codex_path.display()),
    }
    println!("CLI protocol: {} (the server warns at SessionStart when the CLI is behind it)", agentops_mcp::CLI_PROTOCOL);
    println!("{}", gate_line(&repo));
    if agents.is_empty() {
        println!("\nNo AgentOps hooks are installed here. To install them: agentops connect --path {} --agents claude", repo.display());
        return Ok(());
    }
    if problems == 0 {
        println!("\nAll AgentOps hooks match this CLI.");
        return Ok(());
    }
    let mut line = format!("agentops connect --path {} --agents {}", repo.display(), agents.join(","));
    if let Some(marker) = crate::remote_marker::read_remote_marker(&repo) {
        line.push_str(&format!(" --remote {}", marker.server_url));
    }
    if compress {
        line.push_str(" --compress-commands");
    }
    if work_recall_off {
        line.push_str(" --no-work-recall");
    }
    if verify_gate {
        line.push_str(" --verify-gate");
    }
    println!("\nTo reinstall them: {line}");
    anyhow::bail!("{problems} hook problem(s) found")
}

fn report(agent: &str, file: &Path, findings: &[Finding]) -> usize {
    if findings.is_empty() {
        println!("{agent}: {} matches this CLI", file.display());
    } else {
        println!("{agent}: {}", file.display());
        for f in findings {
            println!("  {f}");
        }
    }
    findings.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// The gate line names the top drift keys, and says nothing about
    /// drift keys when there are none.
    #[test]
    fn the_gate_line_names_the_top_drift_keys() {
        let dir = tempfile::tempdir().unwrap();
        crate::gate_cmd::write_gate(dir.path(), &crate::gate_cmd::GateState { enabled: true, reason: "t".into(), actor: "t".into(), set_at: 0 }).unwrap();
        assert!(!gate_line(dir.path()).contains("top drift"), "{}", gate_line(dir.path()));
        crate::gate_cmd::log_stop(dir.path(), "s1", "Bash", "drift", Some(("curl", "`curl x` isn't covered")));
        crate::gate_cmd::log_stop(dir.path(), "s1", "Edit", "drift", Some(("edit outside Scope", "b.rs is outside")));
        crate::gate_cmd::log_stop(dir.path(), "s1", "Bash", "drift", Some(("curl", "`curl y` isn't covered")));
        let line = gate_line(dir.path());
        assert!(line.contains("3 drift") && line.ends_with("; top drift: curl 2, edit outside Scope 1)"), "{line}");
    }

    fn installed(codex: bool, compress: bool) -> Value {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("hooks.json");
        if codex {
            crate::install_codex_hooks_at(&file, &["codex".to_string()], compress).unwrap();
        } else {
            crate::install_claude_hooks_at(&file, &["claude".to_string()], compress, false).unwrap();
        }
        serde_json::from_str(&std::fs::read_to_string(file).unwrap()).unwrap()
    }

    #[test]
    fn a_clean_install_has_no_findings_with_or_without_compress() {
        for compress in [false, true] {
            assert_eq!(check(&installed(false, compress), CLAUDE_HOOKS, false), vec![], "claude, compress {compress}");
            assert_eq!(check(&installed(true, compress), CODEX_HOOKS, true), vec![], "codex, compress {compress}");
        }
    }

    #[test]
    fn an_installed_verify_gate_is_expected_not_extra_and_removing_it_keeps_user_stop_hooks() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("settings.json");
        crate::install_claude_hooks_at(&file, &["claude".to_string()], false, false).unwrap();
        let mut root: Value = serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap();
        root["hooks"]["Stop"] = json!([{ "hooks": [{ "type": "command", "command": "say done" }] }]);
        std::fs::write(&file, root.to_string()).unwrap();
        let codex_file = dir.path().join("hooks.json");
        crate::set_verify_gates(&file, &codex_file, &["claude".to_string()], true).unwrap();
        let read = || -> Value { serde_json::from_str(&std::fs::read_to_string(&file).unwrap()).unwrap() };
        assert_eq!(check(&read(), CLAUDE_HOOKS, false), vec![], "{}", read());
        assert!(!codex_file.exists(), "codex isn't connected");
        crate::set_verify_gates(&file, &codex_file, &["claude".to_string()], false).unwrap();
        let stop = read()["hooks"]["Stop"].clone();
        assert_eq!(stop, json!([{ "hooks": [{ "type": "command", "command": "say done" }] }]), "only ours is removed");
        assert_eq!(check(&read(), CLAUDE_HOOKS, false), vec![]);
    }

    #[test]
    fn a_removed_hook_is_missing() {
        let mut root = installed(false, false);
        root["hooks"].as_object_mut().unwrap().remove("SessionStart");
        assert_eq!(check(&root, CLAUDE_HOOKS, false), vec![Finding::Missing { event: "SessionStart".into() }]);
    }

    #[test]
    fn a_changed_command_or_timeout_is_stale() {
        let mut root = installed(false, false);
        root["hooks"]["SessionEnd"][0]["hooks"][0]["command"] = json!("agentops hook-capture --event session-end-old");
        root["hooks"]["UserPromptSubmit"][0]["hooks"][0]["timeout"] = json!(30);
        let findings = check(&root, CLAUDE_HOOKS, false);
        assert_eq!(findings.len(), 2, "{findings:?}");
        assert!(findings.iter().all(|f| matches!(f, Finding::Stale { .. })), "{findings:?}");
    }

    #[test]
    fn a_codex_command_in_the_claude_file_is_stale() {
        let mut root = installed(false, false);
        root["hooks"]["PreToolUse"][0]["hooks"][0]["command"] = json!("agentops hook-capture --event tool.before --agent codex");
        assert!(matches!(&check(&root, CLAUDE_HOOKS, false)[..], [Finding::Stale { event, .. }] if event == "PreToolUse"));
    }

    #[test]
    fn the_old_bare_object_format_is_reported_once_not_also_as_missing() {
        let mut root = installed(false, false);
        root["hooks"]["SessionEnd"] = json!({ "command": "agentops hook-capture --event sessionend" });
        assert_eq!(check(&root, CLAUDE_HOOKS, false), vec![Finding::Legacy { event: "SessionEnd".into() }]);
    }

    #[test]
    fn an_agentops_hook_on_an_unknown_event_is_extra_and_user_hooks_are_ignored() {
        let mut root = installed(false, false);
        root["hooks"]["Notification"] = json!([{ "hooks": [{ "type": "command", "command": "agentops hook-capture --event notification" }] }]);
        root["hooks"]["Stop"] = json!([{ "hooks": [{ "type": "command", "command": "say done" }] }]);
        root["hooks"]["PostToolUse"].as_array_mut().unwrap().push(json!({ "matcher": "Bash", "hooks": [{ "type": "command", "command": "my-linter" }] }));
        assert_eq!(check(&root, CLAUDE_HOOKS, false), vec![Finding::Extra { event: "Notification".into(), command: "agentops hook-capture --event notification".into() }]);
    }

    #[test]
    fn two_agentops_hooks_on_one_event_are_stale() {
        let mut root = installed(false, false);
        let dup = root["hooks"]["SessionEnd"][0].clone();
        root["hooks"]["SessionEnd"].as_array_mut().unwrap().push(dup);
        assert!(matches!(&check(&root, CLAUDE_HOOKS, false)[..], [Finding::Stale { found, .. }] if found.len() == 2));
    }

    #[test]
    fn codex_trust_reads_the_projects_table() {
        let repo = Path::new("/r/agentops");
        assert_eq!(codex_trust("[projects.\"/r/agentops\"]\ntrust_level = \"trusted\"\n", repo), "trusted");
        assert!(codex_trust("[projects.\"/r/agentops\"]\ntrust_level = \"untrusted\"\n", repo).starts_with("not trusted"));
        assert!(codex_trust("[projects.\"/r\"]\ntrust_level = \"trusted\"\n", repo).contains("/r is trusted"));
        assert!(codex_trust("model = \"x\"\n", repo).starts_with("not trusted"));
        assert!(codex_trust("not = [toml", repo).starts_with("unknown"));
    }

    #[test]
    fn hooks_on_a_clean_repo_succeeds_and_a_broken_one_fails() {
        let dir = tempfile::tempdir().unwrap();
        crate::install_claude_hooks_at(&dir.path().join(".claude").join("settings.json"), &["claude".to_string()], false, false).unwrap();
        hooks(dir.path()).unwrap();
        let settings = dir.path().join(".claude").join("settings.json");
        let mut root: Value = serde_json::from_str(&std::fs::read_to_string(&settings).unwrap()).unwrap();
        root["hooks"].as_object_mut().unwrap().remove("SessionStart");
        std::fs::write(&settings, root.to_string()).unwrap();
        let before = std::fs::read_to_string(&settings).unwrap();
        assert!(hooks(dir.path()).is_err());
        assert_eq!(std::fs::read_to_string(&settings).unwrap(), before, "doctor must not write");
    }

    #[test]
    fn a_guest_install_in_settings_local_json_is_found() {
        let dir = tempfile::tempdir().unwrap();
        crate::install_claude_hooks_at(&dir.path().join(".claude").join("settings.local.json"), &["claude".to_string()], false, false).unwrap();
        hooks(dir.path()).unwrap();
    }
}
