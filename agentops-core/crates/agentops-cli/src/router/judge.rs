//! Consolidation's model call as one agent turn on whichever agent has
//! quota (H5b2), instead of through an API key. The turn runs in an empty
//! directory with AgentOps's hooks off (`disableAllHooks`; not `--bare`,
//! which never reads the subscription login, gotcha 891743), so it isn't
//! recorded as a session, and its own end can't start another run.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::Value;

use super::drivers::Drivers;
use super::{pick_agents, run_with_fallback, Agent, Reading, TurnProfile};

/// A judgment is one short reply.
const JUDGE_TIMEOUT: Duration = Duration::from_secs(300);

/// Tokens a reply counts for when the agent reports none: the run's cap
/// spread over a session's proposals, so a run that can't count still
/// stops (fails closed).
const UNKNOWN_TOKENS: u64 = agentops_mcp::proposals::RUN_TOKEN_CAP / agentops_mcp::proposals::MAX_PROPOSALS_PER_SESSION as u64;

/// Claude Code's flags for a judgment against `schema`.
pub(crate) fn claude_judge_args(schema: &Value) -> Vec<String> {
    vec!["--json-schema".into(), schema.to_string(), "--settings".into(), r#"{"disableAllHooks": true}"#.into(), "--strict-mcp-config".into()]
}

/// Codex's flags: the schema is a file, and the session leaves no rollout.
pub(crate) fn codex_judge_args(schema_file: &Path) -> Vec<String> {
    vec!["--output-schema".into(), schema_file.display().to_string(), "--ephemeral".into(), "--skip-git-repo-check".into()]
}

pub(crate) struct AgentJudge {
    drivers: Drivers,
    preferred: Agent,
    /// Codex's reading before the run, from its newest rollout; Claude
    /// Code's is only known from a turn.
    known: HashMap<Agent, Reading>,
    dir: tempfile::TempDir,
}

impl AgentJudge {
    pub(crate) fn new(codex_model: Option<String>, preferred: Agent) -> Result<AgentJudge> {
        let dir = tempfile::tempdir().context("making the judgment's empty directory")?;
        let drivers = Drivers { root: dir.path().to_path_buf(), claude: "claude".into(), codex: "codex".into(), permission_mode: "default".into(), sandbox: "read-only".into(), codex_model, turn_timeout: JUDGE_TIMEOUT, interrupted: Arc::new(AtomicBool::new(false)), codex_sessions: None, raw_dir: None, stream: None };
        let now = crate::recall_eval::unix_secs() as i64;
        let known = super::rollout::latest_reading(true, now).map(|r| HashMap::from([(Agent::Codex, r)])).unwrap_or_default();
        Ok(AgentJudge { drivers, preferred, known, dir })
    }

    /// Whether any agent is worth trying now.
    pub(crate) fn any_agent(&self) -> bool {
        !pick_agents(self.preferred, &self.known, crate::recall_eval::unix_secs() as i64).is_empty()
    }

    /// One judgment: `proposals::Judge`'s shape.
    pub(crate) fn judge(&mut self, _operation: &str, prompt: &str, schema: &Value, _max_tokens: u32) -> Result<agentops_llm::LlmCallResult> {
        let schema_file = self.dir.path().join("schema.json");
        std::fs::write(&schema_file, schema.to_string())?;
        let order = pick_agents(self.preferred, &self.known, crate::recall_eval::unix_secs() as i64);
        let cwd: PathBuf = self.dir.path().to_path_buf();
        let profile = |agent: Agent| TurnProfile {
            cwd: Some(cwd.clone()),
            extra_args: match agent {
                Agent::ClaudeCode => claude_judge_args(schema),
                Agent::Codex => codex_judge_args(&schema_file),
            },
            no_hooks: true,
        };
        let started = std::time::Instant::now();
        let known = &mut self.known;
        let (agent, outcome) = run_with_fallback(&mut self.drivers, &order, prompt, &profile, &mut |agent, outcome| {
            if let Some(r) = &outcome.reading {
                known.insert(agent, r.clone());
            }
        })?;
        let text = match agent {
            Agent::ClaudeCode => outcome.structured.clone(),
            Agent::Codex => Some(outcome.last_message.clone()).filter(|m| !m.trim().is_empty()),
        };
        let text = text.with_context(|| format!("{} gave no structured reply (session {})", agent.as_str(), outcome.session_id))?;
        let (input_tokens, output_tokens, cache_tokens) = outcome.tokens.unwrap_or((UNKNOWN_TOKENS, 0, 0));
        let model = outcome.model.or_else(|| self.drivers.codex_model.clone().filter(|_| agent == Agent::Codex)).unwrap_or_else(|| "default".into());
        Ok(agentops_llm::LlmCallResult { text, input_tokens, output_tokens, cache_tokens, provider: agent.as_str().to_string(), model, latency_ms: started.elapsed().as_millis() as u64 })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_judge_turns_keep_hooks_off_without_bare_and_leave_no_codex_rollout() {
        let schema = serde_json::json!({ "type": "object" });
        let claude = claude_judge_args(&schema);
        assert!(claude.windows(2).any(|w| w[0] == "--settings" && w[1] == r#"{"disableAllHooks": true}"#), "{claude:?}");
        assert!(claude.windows(2).any(|w| w[0] == "--json-schema" && w[1] == r#"{"type":"object"}"#));
        assert!(!claude.iter().any(|a| a == "--bare"), "bare mode can't use the subscription login");
        let codex = codex_judge_args(Path::new("/tmp/s.json"));
        assert!(codex.contains(&"--ephemeral".to_string()) && codex.windows(2).any(|w| w[0] == "--output-schema" && w[1] == "/tmp/s.json"), "{codex:?}");
    }

    /// End to end with fake agents: Claude Code is at its limit, so Codex
    /// answers, in the judgment's own empty directory, with Codex's -m.
    #[test]
    fn a_judgment_falls_back_to_codex_and_returns_its_reply_and_tokens() {
        let bin = tempfile::tempdir().unwrap();
        let fake = |name: &str, body: &str| {
            let p = bin.path().join(name);
            std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
            std::process::Command::new("chmod").args(["+x", p.to_str().unwrap()]).status().unwrap();
            p
        };
        let claude = fake("claude", r#"printf '{"type":"system","subtype":"init","session_id":"c1","model":"opus"}\n{"type":"rate_limit_event","session_id":"c1","rate_limit_info":{"status":"rejected","resetsAt":4102444800}}\n{"type":"result","session_id":"c1","is_error":true,"result":"You have hit your limit","api_error_status":429}\n'"#);
        let codex = fake("codex", r#"printf '{"type":"thread.started","thread_id":"x1"}\n{"type":"item.completed","item":{"type":"agent_message","text":"{\\"worth\\":false,\\"kind\\":\\"gotcha\\",\\"title\\":\\"\\",\\"body\\":\\"%s %s\\"}"}}\n{"type":"turn.completed","usage":{"input_tokens":100,"cached_input_tokens":40,"output_tokens":7}}\n' "$(pwd -P)" "$*""#);
        let mut j = AgentJudge::new(Some("gpt-5.6-terra".into()), Agent::ClaudeCode).unwrap();
        j.known.clear();
        (j.drivers.claude, j.drivers.codex) = (claude, codex);
        let call = j.judge("consolidate_merge", "judge these", &serde_json::json!({ "type": "object" }), 4096).unwrap();
        assert_eq!((call.provider.as_str(), call.model.as_str(), call.input_tokens, call.output_tokens, call.cache_tokens), ("codex", "gpt-5.6-terra", 60, 7, 40));
        let reply: Value = serde_json::from_str(&call.text).unwrap();
        let body = reply["body"].as_str().unwrap();
        assert!(body.starts_with(&j.dir.path().canonicalize().unwrap().to_string_lossy().to_string()), "runs in its own empty dir: {body}");
        assert!(body.contains("--ephemeral") && body.contains("-m gpt-5.6-terra") && body.contains("--sandbox read-only"), "{body}");
        assert_eq!(j.known.get(&Agent::ClaudeCode).map(|r| r.status.as_str()), Some("rejected"), "remembered for the next judgment");
        assert!(!j.any_agent() || pick_agents(Agent::ClaudeCode, &j.known, 0).contains(&Agent::Codex));
    }

    #[test]
    fn an_empty_reply_is_an_error_never_an_empty_proposal() {
        let bin = tempfile::tempdir().unwrap();
        let p = bin.path().join("claude");
        std::fs::write(&p, "#!/bin/sh\nprintf '{\"type\":\"system\",\"subtype\":\"init\",\"session_id\":\"c1\"}\\n{\"type\":\"result\",\"session_id\":\"c1\",\"result\":\"no\"}\\n'\n").unwrap();
        std::process::Command::new("chmod").args(["+x", p.to_str().unwrap()]).status().unwrap();
        let mut j = AgentJudge::new(None, Agent::ClaudeCode).unwrap();
        j.known.clear();
        j.drivers.claude = p;
        let err = j.judge("consolidate_merge", "p", &serde_json::json!({}), 4096).unwrap_err().to_string();
        assert!(err.contains("no structured reply"), "{err}");
    }
}
