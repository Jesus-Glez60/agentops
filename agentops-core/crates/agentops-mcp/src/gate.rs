//! The human approval gate's classifier (ADR 0059): which risk tier a tool
//! call is, and whether an approved plan's `## Scope` covers it. Pure, so
//! `agentops hook-capture` decides locally, before any server call, and a
//! server outage can't block or unblock a session.
//!
//! Tiers are checked from the top: an irreversible action is tier 3 even
//! when a `cmd:` line or a scope path would otherwise cover it. v1 guards
//! against a mistaken agent, not a hostile one: Bash edits (`sed -i`, a
//! script) and code run by an in-scope test aren't seen.

use std::path::Path;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use agentops_retrieval::work_recall::is_verify_command;

pub mod shell;

/// A tool call's risk tier.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    /// Reads, searches, planning and AgentOps recall or notes. Never gated.
    Read,
    /// File edits and the repo's own checks and commits: covered by an
    /// approved plan when in its scope.
    ScopedWrite,
    /// Anything else, unknown commands included: needs an amended plan.
    Elevated,
    /// Irreversible or touching secrets or the gate itself: the human is
    /// asked every time, plan or not.
    Irreversible,
}

/// An approved plan's `## Scope`: repo-relative paths (an exact file, or a
/// directory prefix), `cmd:` command prefixes, and `tool:` names for any
/// other tool (an exact name, or `mcp__<server>__*`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Scope {
    pub paths: Vec<String>,
    pub commands: Vec<String>,
    /// Absent from plans saved before `tool:` lines existed.
    #[serde(default)]
    pub tools: Vec<String>,
    /// Lines left out: the gate's own directories, a path leaving the repo,
    /// or a `tool:` line too broad or naming Bash or an edit tool.
    pub dropped: Vec<String>,
}

/// What the hook should answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    Allow,
    Deny(String),
    Ask(String),
}

const EDIT_TOOLS: &[&str] = &["Edit", "Write", "MultiEdit", "NotebookEdit"];
const READ_TOOLS: &[&str] = &[
    "Read", "Grep", "Glob", "LS", "WebFetch", "WebSearch", "Task", "Agent", "TodoWrite", "ToolSearch", "Skill", "EnterPlanMode", "ExitPlanMode", "AskUserQuestion", "ListAgents", "SendMessage", "LSP",
    "ListMcpResourcesTool", "ReadMcpResourceTool", "TaskOutput", "BashOutput",
    // Session plumbing: a subagent's report back, and stopping this
    // session's own background work. Denied, every subagent report was lost
    // (gotcha 811361), and a background subagent can't show a prompt.
    "SubagentHandback", "TaskStop",
];
/// An MCP tool reads, by its name alone (the hook never sees its
/// `readOnlyHint`): the first word of its name is one of these, and no
/// word is in `WRITE_WORDS`. `fetch`, `show` and `query` stay out: tools
/// named so store or run things often enough.
const READ_VERBS: &[&str] = &["read", "get", "list", "search", "find", "guide", "describe", "view"];
const WRITE_WORDS: &[&str] = &[
    "create", "update", "delete", "write", "put", "post", "set", "store", "save", "upsert", "insert", "remove", "drop", "purge", "send", "add", "patch", "run", "exec", "execute", "deploy", "publish", "archive", "apply", "edit",
    "move", "rename", "upload", "replace", "reset", "close", "merge", "commit", "push", "submit", "revoke", "kill", "cancel", "approve", "assign", "transfer", "invite", "grant",
    "restore", "clear", "enable", "disable", "start", "stop", "trigger", "import", "sync", "mark", "resolve",
];
/// The gate's own state and Claude Code's settings, relative to the repo.
const GATE_DIRS: &[&str] = &[".context", ".claude"];
/// `find` flags that only select or print. Any other flag (`-fprint`,
/// `-exec`, `-delete`, `-ok`, ...) can write or run something.
const FIND_READ_FLAGS: &[&str] = &["-name", "-iname", "-path", "-ipath", "-type", "-maxdepth", "-mindepth", "-newer", "-size", "-print", "-print0", "-not", "-o", "-a", "-and", "-or"];
/// How every deny ends: the human's way out.
pub const OFF_HINT: &str = " Or ask the human to run `agentops gate off --reason <why>`.";

/// Whether `plan` has a heading that is exactly "Scope" once its `#`s are
/// stripped ("Out of scope" isn't one), outside fenced code.
pub fn has_scope_heading(plan: &str) -> bool {
    scope_lines(plan).is_some()
}

/// The non-empty lines of `plan`'s `## Scope` section, up to the next
/// heading. `None` when it has no such heading.
fn scope_lines(plan: &str) -> Option<Vec<&str>> {
    let mut in_fence = false;
    let mut section: Option<Vec<&str>> = None;
    for line in plan.lines() {
        let t = line.trim();
        if t.starts_with("```") || t.starts_with("~~~") {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence && t.starts_with('#') {
            if section.is_some() {
                break;
            }
            if t.trim_start_matches('#').trim().eq_ignore_ascii_case("scope") {
                section = Some(Vec::new());
            }
            continue;
        }
        if let Some(lines) = section.as_mut().filter(|_| !t.is_empty() && !in_fence) {
            lines.push(t);
        }
    }
    section
}

impl Scope {
    /// Reads `plan`'s `## Scope` section: each list line is a path (its
    /// first word) or `cmd: <prefix>`. `None` when there is no such heading.
    pub fn parse(plan: &str) -> Option<Scope> {
        let mut scope = Scope::default();
        for line in scope_lines(plan)? {
            let item = line.trim_start_matches(['-', '*', '+']).trim_start_matches(|c: char| c.is_ascii_digit() || c == '.' || c == ')').trim();
            if let Some(tool) = item.strip_prefix("tool:") {
                let tool = tool.trim().trim_matches('`').trim();
                if tool_line_ok(tool) {
                    scope.tools.push(tool.to_string());
                } else {
                    scope.dropped.push(format!("tool: {tool}"));
                }
                continue;
            }
            if let Some(cmd) = item.strip_prefix("cmd:") {
                let cmd = cmd.trim().trim_matches('`').trim().to_lowercase();
                if !cmd.is_empty() {
                    scope.commands.push(cmd);
                }
                continue;
            }
            let Some(word) = item.split_whitespace().next() else { continue };
            let word = word.trim_matches('`').trim_end_matches([',', ':', ';']);
            match normalize(word) {
                Some(path) if in_gate_dir(&path) => scope.dropped.push(word.to_string()),
                Some(path) => scope.paths.push(path),
                None => scope.dropped.push(word.to_string()),
            }
        }
        Some(scope)
    }

    /// Whether repo-relative `path` is in scope: an exact match or under a
    /// listed directory.
    pub fn covers_path(&self, path: &str) -> bool {
        self.paths.iter().any(|s| path == s || s.is_empty() || path.starts_with(&format!("{}/", s.trim_end_matches('/'))))
    }

    fn covers_command(&self, words: &str) -> bool {
        self.commands.iter().any(|c| words == c || words.starts_with(&format!("{c} ")))
    }

    /// Whether a `tool:` line names `tool_name`: exactly, or as a
    /// `mcp__<server>__*` prefix. Case counts, as it does in tool names.
    pub fn covers_tool(&self, tool_name: &str) -> bool {
        self.tools.iter().any(|t| match t.strip_suffix('*') {
            Some(prefix) => tool_name.starts_with(prefix),
            None => tool_name == t,
        })
    }
}

/// A `tool:` line the gate will honour. Bash and the edit tools keep their
/// own rules (paths, `cmd:` lines); a wildcard must name a whole MCP
/// server, so `*` and `mcp__*` never grant every tool at once.
fn tool_line_ok(tool: &str) -> bool {
    let bare = tool.trim_end_matches('*');
    if bare.is_empty() || bare == "Bash" || EDIT_TOOLS.contains(&bare) {
        return false;
    }
    !tool.ends_with('*') || bare.strip_prefix("mcp__").and_then(|r| r.split_once("__")).is_some_and(|(server, rest)| !server.is_empty() && rest.is_empty())
}

/// `mcp__<server>__<tool>` split into its server and tool. The payload's
/// `mcp_server.name` splits it when it matches the name's middle (a
/// server name may hold `__`); else at the first `__`. `None` for any
/// other tool or a malformed name.
fn mcp_parts<'a>(tool_name: &'a str, mcp_server: Option<&str>) -> Option<(&'a str, &'a str)> {
    let rest = tool_name.strip_prefix("mcp__")?;
    let named = mcp_server.and_then(|s| {
        let tool = rest.strip_prefix(s)?.strip_prefix("__")?;
        Some((&rest[..s.len()], tool))
    });
    let (server, tool) = named.or_else(|| rest.split_once("__"))?;
    (!server.is_empty() && !tool.is_empty()).then_some((server, tool))
}

/// An MCP tool whose name says it only reads (`READ_VERBS`, `WRITE_WORDS`).
fn reads_only(tool: &str) -> bool {
    let lower = tool.to_lowercase();
    // `list_and_close`, `read_then_reset`: a second action rides along.
    if lower.split(['_', '-']).any(|w| matches!(w, "and" | "then" | "or")) {
        return false;
    }
    let mut words = lower.split(['_', '-']).filter(|w| !w.is_empty());
    words.next().is_some_and(|w| READ_VERBS.contains(&w)) && !lower.split(['_', '-']).any(|w| WRITE_WORDS.contains(&w))
}

/// `path` with `.` and `..` resolved without touching the disk, and a
/// leading `./` dropped. `None` for a relative path that climbs out of the
/// repo. An absolute path stays absolute.
pub fn normalize(path: &str) -> Option<String> {
    let absolute = path.starts_with('/');
    let mut parts: Vec<&str> = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            p => parts.push(p),
        }
    }
    let joined = parts.join("/");
    Some(if absolute { format!("/{joined}") } else { joined })
}

fn in_gate_dir(rel: &str) -> bool {
    GATE_DIRS.iter().any(|d| rel == *d || rel.starts_with(&format!("{d}/")))
}

/// The tier of one tool call. `edit_path` is the file an edit-class tool
/// touches: repo-relative when inside the repo, absolute otherwise.
pub fn classify(tool_name: &str, tool_input: &Value, edit_path: Option<&str>, scope: Option<&Scope>, mcp_server: Option<&str>) -> Tier {
    let read_path = tool_input.get("file_path").and_then(Value::as_str);
    if tool_name == "Read" && read_path.is_some_and(|p| agentops_security::is_secret_bearing_filename(Path::new(p))) {
        return Tier::Irreversible;
    }
    if READ_TOOLS.contains(&tool_name) {
        return Tier::Read;
    }
    // AgentOps's own tools (notes included) and MCP tools named as reads,
    // both judged by name: the hook never sees `readOnlyHint` (ADR 0059).
    if let Some((server, tool)) = mcp_parts(tool_name, mcp_server) {
        if server == "agentops" || reads_only(tool) {
            return Tier::Read;
        }
    }
    if EDIT_TOOLS.contains(&tool_name) {
        return classify_edit(edit_path);
    }
    if tool_name == "Bash" {
        return tool_input.get("command").and_then(Value::as_str).map_or(Tier::Elevated, |c| classify_command(c, scope));
    }
    if scope.is_some_and(|s| s.covers_tool(tool_name)) {
        return Tier::ScopedWrite;
    }
    Tier::Elevated
}

fn classify_edit(edit_path: Option<&str>) -> Tier {
    let Some(path) = edit_path.and_then(normalize) else {
        return Tier::Elevated;
    };
    if agentops_security::is_secret_bearing_filename(Path::new(&path)) {
        return Tier::Irreversible;
    }
    if path.starts_with('/') {
        // Outside the repo: covered only by an absolute path in scope. Claude
        // Code's own settings and hooks (`~/.claude/`) ask every time.
        let session_dir = path.contains("/.claude/plans/") || ["/tmp/claude-", "/private/tmp/claude-"].iter().any(|d| path.starts_with(d));
        if session_dir {
            return Tier::Read;
        }
        return if path.contains("/.claude/") { Tier::Irreversible } else { Tier::ScopedWrite };
    }
    if in_gate_dir(&path) {
        return Tier::Irreversible;
    }
    Tier::ScopedWrite
}

/// Interpreters that run code given on their command line.
const INLINE_CODE: &[(&str, &str)] = &[("python", "-c"), ("python3", "-c"), ("node", "-e"), ("perl", "-e"), ("ruby", "-e"), ("sh", "-c"), ("bash", "-c"), ("zsh", "-c"), ("dash", "-c"), ("nu", "-c"), ("fish", "-c"), ("deno", "eval")];

/// A command's words as `classify_segment` reads them, name first,
/// lowercased: the file system ignores case, so `.ENV` is `.env`.
fn words(cmd: &shell::Cmd) -> Vec<String> {
    std::iter::once(&cmd.name).chain(cmd.args.iter()).map(|w| w.to_lowercase()).collect()
}

/// git's `-c` (run with a config value), told from `-C` (in a directory)
/// in the words as typed.
fn git_config(cmd: &shell::Cmd) -> bool {
    cmd.args.iter().any(|a| a == "-c" || a.starts_with("--config-env"))
}

/// Programs whose job is to write or remove files.
const FILE_WRITERS: &[&str] = &["tee", "cp", "mv", "rm", "rmdir", "touch", "mkdir", "ln", "install", "truncate", "patch", "shred", "unlink"];

/// A program's own way of writing a file: a file writer, `sed -i`,
/// `perl -i`, `dd of=`, or an output flag. The replay of this repo's
/// commands found `sed -i` asking where the hand parser had denied it.
fn arg_writes(w: &[String]) -> bool {
    let program = w.first().map(|p| p.rsplit('/').next().unwrap_or(p)).unwrap_or("");
    let in_place = |a: &String| a == "--in-place" || a.starts_with("--in-place=") || (a.starts_with('-') && !a.starts_with("--") && a.contains('i'));
    FILE_WRITERS.contains(&program)
        || (matches!(program, "sed" | "perl") && w.iter().skip(1).any(in_place))
        || (program == "dd" && w.iter().any(|a| a.starts_with("of=")))
        || w.iter().skip(1).any(|a| a.starts_with("--output") || a == "--pre" || a.starts_with("--pre="))
}

/// The inline-code flag (`-c`, `-e`, `eval`) when the words run an
/// interpreter on code given right there; `python3.12` is `python3`.
fn inline_code(w: &[String]) -> Option<&'static str> {
    let program = w.first().map(|p| p.rsplit('/').next().unwrap_or(p).to_string()).unwrap_or_default();
    let base = program.split(|c: char| c.is_ascii_digit() || c == '.').next().unwrap_or(&program).to_string();
    INLINE_CODE
        .iter()
        .find(|(p, flag)| (program == *p || base == *p || base == p.trim_end_matches('3')) && w.iter().skip(1).any(|a| a == flag || (a.starts_with('-') && !a.starts_with("--") && a.ends_with(&flag[1..]))))
        .map(|(_, flag)| *flag)
}

/// Whether one command runs code the gate can't read ahead: inline code,
/// an interpreter fed by a heredoc, `eval`/`source`, `find -exec`, or a
/// program name only known when it runs.
fn runs_code(cmd: &shell::Cmd) -> bool {
    let w = words(cmd);
    let program = w[0].rsplit('/').next().unwrap_or(&w[0]).to_string();
    let interpreter = INLINE_CODE.iter().any(|(p, _)| program == *p || program.starts_with(p));
    cmd.dynamic_name
        || inline_code(&w).is_some()
        || (cmd.stdin_fed && interpreter)
        || matches!(program.as_str(), "eval" | "source" | ".")
        // `ssh host '…'` runs its text on another machine.
        || program == "ssh"
        || (program == "find" && w.iter().any(|a| matches!(a.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir" | "-delete" | "-fls") || a.starts_with("-fprint")))
}

/// Whether a Bash `command` can change things by itself: a redirect that
/// writes, a program that writes through its options, code the gate can't
/// read ahead (`runs_code`), a substitution, or a command that can't be
/// parsed. With no plan these are denied like an edit, so plan-first can't
/// be dodged through the shell.
pub fn command_changes(command: &str) -> bool {
    let shape = shell::shape(command);
    shape.unparsed || !shape.writes.is_empty() || shape.substitution || shape.heredoc || shape.commands.iter().any(|c| runs_code(c) || arg_writes(&words(c)))
}

fn classify_command(command: &str, scope: Option<&Scope>) -> Tier {
    if command.trim().is_empty() {
        return Tier::Elevated;
    }
    let lower = command.to_lowercase();
    if ["drop table", "drop database", "drop schema", "truncate table"].iter().any(|s| lower.contains(s)) {
        return Tier::Irreversible;
    }
    // The tree, not the text (ADR 0059): every command the shell would run,
    // its quotes and escapes resolved and its wrappers unwrapped.
    let shape = shell::shape(command);
    let tier = shape.commands.iter().map(|c| classify_segment(&words(c), scope, git_config(c))).max().unwrap_or(Tier::Read);
    // Inline code with its flag is left to `classify_segment`, where a
    // `cmd:` line that names the flag (`- cmd: python -c`) can cover it.
    let writes = shape.unparsed
        || !shape.writes.is_empty()
        || shape.substitution
        || shape.heredoc
        || shape.commands.iter().any(|c| arg_writes(&words(c)) || (runs_code(c) && inline_code(&words(c)).is_none()));
    let tier = if writes { tier.max(Tier::Elevated) } else { tier };
    // The gate's own files, by any route but plain reading: a write target,
    // an argument, or anywhere in the command (`cd .context && rm …`), even
    // under a `cmd:` line; `.con""text` is still `.context` to the shell.
    let dequoted: String = lower.chars().filter(|c| !matches!(c, '\'' | '"' | '\\')).collect();
    let touches_gate = GATE_DIRS.iter().any(|d| dequoted.contains(d) || shape.writes.iter().chain(shape.commands.iter().flat_map(|c| c.args.iter())).any(|w| w.to_lowercase().contains(d)));
    if tier > Tier::Read && touches_gate {
        return Tier::Irreversible;
    }
    tier
}

fn classify_segment(w: &[String], scope: Option<&Scope>, git_config: bool) -> Tier {
    let Some(program) = w.first().map(|p| p.rsplit('/').next().unwrap_or(p)) else {
        return Tier::Read;
    };
    let args: Vec<&str> = w.iter().skip(1).map(String::as_str).collect();
    // `git -C dir push`: an option's value isn't the subcommand.
    let mut positional = Vec::new();
    let mut skip = false;
    for a in &args {
        if std::mem::take(&mut skip) {
            continue;
        }
        if program == "git" && matches!(*a, "-c" | "-C" | "--git-dir" | "--work-tree") {
            skip = true;
        } else if !a.starts_with('-') {
            positional.push(*a);
        }
    }
    let sub = positional.first().copied().unwrap_or("");
    if args.iter().any(|a| agentops_security::is_secret_bearing_filename(Path::new(a))) {
        return Tier::Irreversible;
    }
    let irreversible = match program {
        "rm" => args.iter().any(|a| a.starts_with("--recursive") || (a.starts_with('-') && !a.starts_with("--") && a.contains(['r', 'R']))),
        "git" => matches!(sub, "push" | "rebase" | "clean") || (sub == "reset" && args.contains(&"--hard")),
        // `hook-capture` fed a made-up payload could forge an approval.
        "agentops" => (sub == "gate" && positional.get(1) != Some(&"explain")) || matches!(sub, "connect" | "disconnect" | "hook-capture"),
        "kubectl" | "helm" => matches!(sub, "apply" | "delete" | "install" | "upgrade" | "uninstall" | "rollout"),
        "terraform" | "tofu" => matches!(sub, "apply" | "destroy"),
        "fly" | "flyctl" | "netlify" | "render" | "railway" => sub == "deploy",
        "vercel" => sub.is_empty() || sub == "deploy" || args.contains(&"--prod"),
        _ => false,
    };
    if irreversible {
        return Tier::Irreversible;
    }
    let read_only = match program {
        // `-c core.fsmonitor=<cmd>` and the like make git run a command.
        "git" => matches!(sub, "status" | "log" | "diff" | "show" | "blame" | "rev-parse" | "ls-files") && !git_config,
        // Gotcha 822675: read-only agentops calls asked.
        "agentops" => matches!(sub, "doctor" | "status") || (sub == "gate" && positional.get(1) == Some(&"explain")) || (sub.is_empty() && args.iter().all(|a| matches!(*a, "--version" | "-v" | "--help" | "-h"))),
        "sort" => !args.iter().any(|a| *a == "-o" || a.starts_with("--output") || (a.starts_with('-') && !a.starts_with("--") && a.contains('o'))),
        "find" => args.iter().filter(|a| a.starts_with('-')).all(|a| FIND_READ_FLAGS.contains(a)),
        "cd" | "ls" | "cat" | "head" | "tail" | "wc" | "rg" | "grep" | "pwd" | "echo" | "which" | "cut" | "jq" | "diff" | "tr" | "stat" => true,
        _ => false,
    };
    if read_only {
        return Tier::Read;
    }
    let joined = w.join(" ");
    // The parsed words, minus any that hold separator characters as text,
    // so a quoted `;` can't make a check out of an echo.
    let plain: Vec<&str> = w.iter().map(String::as_str).filter(|a| !a.contains([';', '|', '&'])).collect();
    let checks = is_verify_command(&plain.join(" "))
        || (program == "cargo" && matches!(sub, "fmt" | "clippy"))
        || (program == "git" && matches!(sub, "add" | "commit"));
    // A `cmd:` line covers inline code (`python -c …`) only when it names the
    // flag itself: `- cmd: python` grants scripts, not whatever `-c` runs.
    let inline = inline_code(w);
    let covered = scope.is_some_and(|s| s.covers_command(&joined) && (inline.is_none() || inline.is_some_and(|flag| s.commands.iter().any(|c| joined.starts_with(c.as_str()) && c.split_whitespace().any(|t| t == flag)))));
    if checks || covered {
        return Tier::ScopedWrite;
    }
    Tier::Elevated
}

/// The gate's answer for one tool call, when the gate is on: a checkpoint
/// (ADR 0059). What the plan covers passes; anything else stops and asks
/// the human, who allows that one call. With no plan, a change by any route
/// (an edit tool, a shell write, inline code) is denied instead, so the
/// agent plans first. A subagent can't show a prompt, so its asks are
/// denies. Every reason stands on its own: a subagent has no CLAUDE.md
/// (gotcha 62453).
pub fn decide(tool_name: &str, tool_input: &Value, edit_path: Option<&str>, plan: Option<&Scope>, mcp_server: Option<&str>, subagent: bool) -> Decision {
    let tier = classify(tool_name, tool_input, edit_path, plan, mcp_server);
    let command = tool_input.get("command").and_then(Value::as_str);
    let edit = EDIT_TOOLS.contains(&tool_name);
    let what = || match (edit_path, command) {
        (Some(p), _) if edit => p.to_string(),
        (_, Some(c)) => format!("`{c}`"),
        _ => tool_name.to_string(),
    };
    let ask = |reason: String| match subagent {
        true => Decision::Deny(format!("{reason} A subagent can't show the human a prompt, so this is denied; the parent session can do it, or the plan's Scope can list it.")),
        false => Decision::Ask(reason),
    };
    // What stopped it, and the Scope line that would let it through.
    let (trigger, line) = match command {
        Some(c) => {
            let shape = shell::shape(c);
            if shape.unparsed {
                ("it couldn't be parsed, so it can't be listed in Scope".to_string(), None)
            } else if let Some(target) = shape.writes.first() {
                (format!("it writes to `{target}`"), None)
            } else if shape.substitution || shape.heredoc || shape.commands.iter().any(runs_code) {
                ("it runs code the gate can't read ahead (a substitution, eval or inline code)".to_string(), None)
            } else {
                let unknown = shape.commands.iter().find(|cmd| classify_segment(&words(cmd), plan, git_config(cmd)) > Tier::Read).map_or("", |cmd| cmd.name.as_str()).to_string();
                // The first two words as typed, so the suggested line is a grant.
                let first: Vec<&str> = c.split_whitespace().take(2).collect();
                (format!("`{unknown}` isn't known to be read-only"), Some(format!("\"- cmd: {}\"", first.join(" "))))
            }
        }
        None if edit => ("it changes a file".to_string(), edit_path.map(|p| format!("\"- {p}\""))),
        None => (
            format!("tool {tool_name} isn't in Scope"),
            Some(match mcp_parts(tool_name, mcp_server) {
                Some((server, _)) => format!("\"- tool: {tool_name}\" (or \"- tool: mcp__{server}__*\" for the whole server)"),
                None => format!("\"- tool: {tool_name}\""),
            }),
        ),
    };
    let checkpoint = || {
        let amend = match (&line, plan) {
            (Some(l), Some(_)) => format!(" To allow it for the rest of the plan, amend Scope with {l}."),
            (Some(l), None) => format!(" To stop being asked, have a plan accepted whose Scope has {l}."),
            (None, _) => String::new(),
        };
        ask(format!("AgentOps checkpoint: {} isn't covered by this session's accepted plan ({trigger}). Yes allows this one call.{amend}", what()))
    };
    match (tier, plan) {
        (Tier::Read, _) => Decision::Allow,
        (Tier::Irreversible, _) => ask(format!("AgentOps approval gate: {} is irreversible or touches secrets or the gate itself, so a human approves it each time.", what())),
        (_, None) if edit || command.is_some_and(command_changes) => Decision::Deny(format!(
            "AgentOps approval gate: no plan is accepted for this session, so {} can't change anything yet. Enter plan mode, list what the plan changes under a heading that is exactly \"## Scope\", and have the human accept it.{OFF_HINT}",
            what()
        )),
        (_, None) => checkpoint(),
        (Tier::ScopedWrite, Some(scope)) if edit && !edit_path.and_then(normalize).is_some_and(|p| scope.covers_path(&p)) => {
            ask(format!("AgentOps checkpoint: {} is outside this session's accepted Scope. Yes allows this one edit; add \"- {}\" to Scope to allow more.", what(), what()))
        }
        (Tier::ScopedWrite, Some(_)) => Decision::Allow,
        (Tier::Elevated, Some(_)) => checkpoint(),
    }
}

/// How the gate judges a Bash `command` under `plan`, for
/// `agentops gate explain`: the commands it found, where they write, the
/// tier, and the answer a main session would get.
pub fn explain(command: &str, plan: Option<&Scope>) -> String {
    let shape = shell::shape(command);
    let mut out = String::new();
    for cmd in &shape.commands {
        let tier = classify_segment(&words(cmd), plan, git_config(cmd));
        let mut notes = Vec::new();
        if cmd.dynamic_name {
            notes.push("name known only when it runs");
        }
        if runs_code(cmd) {
            notes.push("runs code the gate can't read ahead");
        }
        let notes = if notes.is_empty() { String::new() } else { format!(" ({})", notes.join("; ")) };
        out.push_str(&format!("command: {} {}  -> {tier:?}{notes}\n", cmd.name, cmd.args.join(" ")));
    }
    for target in &shape.writes {
        out.push_str(&format!("writes: {target}\n"));
    }
    if shape.substitution {
        out.push_str("substitution: yes\n");
    }
    if shape.heredoc {
        out.push_str("heredoc: yes\n");
    }
    if shape.unparsed {
        out.push_str("parse: FAILED (treated as unknown and changing)\n");
    }
    out.push_str(&format!("tier: {:?}\nchange: {}\n", classify_command(command, plan), command_changes(command)));
    let answer = match decide("Bash", &serde_json::json!({ "command": command }), None, plan, None, false) {
        Decision::Allow => "allow".to_string(),
        Decision::Ask(r) => format!("ask: {r}"),
        Decision::Deny(r) => format!("deny: {r}"),
    };
    out.push_str(&format!("{} plan: {answer}\n", if plan.is_some() { "with this session's" } else { "with no" }));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn bash(command: &str, scope: Option<&Scope>) -> Tier {
        classify("Bash", &json!({ "command": command }), None, scope, None)
    }

    fn scope(text: &str) -> Scope {
        Scope::parse(&format!("# Plan\n\n## Scope\n{text}\n\n## Verification\n- run it")).unwrap()
    }

    #[test]
    fn scope_heading_is_exact_and_fenced_text_and_other_sections_dont_count() {
        assert!(has_scope_heading("## Scope\n- src/a.rs"));
        assert!(has_scope_heading("### scope\n"));
        assert!(!has_scope_heading("## Out of scope\n- src/a.rs"));
        assert!(!has_scope_heading("```\n## Scope\n```"));
        let s = scope("- `src/a.rs` (new)\n- docs/\n* cmd: `cargo run -p x`\n1. ./lib/../lib/b.rs\n- .context/agentops-gate.json\n- ../outside.rs");
        assert_eq!(s.paths, vec!["src/a.rs", "docs", "lib/b.rs"]);
        assert_eq!(s.commands, vec!["cargo run -p x"]);
        assert_eq!(s.dropped, vec![".context/agentops-gate.json", "../outside.rs"]);
        assert!(scope("- src/a.rs\n## Verification\n- other.rs").paths == vec!["src/a.rs"], "the section ends at the next heading");
    }

    #[test]
    fn scope_covers_exact_files_and_directory_prefixes_only() {
        let s = scope("- src/a.rs\n- docs/");
        assert!(s.covers_path("src/a.rs") && s.covers_path("docs/x/y.md") && s.covers_path("docs"));
        assert!(!s.covers_path("src/a.rs.bak") && !s.covers_path("docsx/y.md") && !s.covers_path("src/b.rs"));
    }

    #[test]
    fn normalize_resolves_dots_and_refuses_to_climb_out() {
        assert_eq!(normalize("./src/../.context/x").as_deref(), Some(".context/x"));
        assert_eq!(normalize("src//a.rs").as_deref(), Some("src/a.rs"));
        assert_eq!(normalize("../x"), None);
        assert_eq!(normalize("/a/b/../c").as_deref(), Some("/a/c"));
    }

    #[test]
    fn tools_classify_by_kind() {
        assert_eq!(classify("Read", &json!({}), None, None, None), Tier::Read);
        assert_eq!(classify("mcp__agentops__add_note", &json!({}), None, None, None), Tier::Read, "notes are written the moment a finding surfaces");
        assert_eq!(classify("mcp__github__create_issue", &json!({}), None, None, None), Tier::Elevated);
        assert_eq!(classify("SomeNewTool", &json!({}), None, None, None), Tier::Elevated);
        assert_eq!(classify("Edit", &json!({}), Some("src/a.rs"), None, None), Tier::ScopedWrite);
        assert_eq!(classify("NotebookEdit", &json!({}), Some("nb/a.ipynb"), None, None), Tier::ScopedWrite);
        assert_eq!(classify("Write", &json!({}), Some("src/../.context/agentops-gate.json"), None, None), Tier::Irreversible);
        assert_eq!(classify("Edit", &json!({}), Some(".claude/settings.json"), None, None), Tier::Irreversible);
        assert_eq!(classify("Read", &json!({ "file_path": "/r/.env" }), None, None, None), Tier::Irreversible);
        assert_eq!(classify("Read", &json!({ "file_path": "/r/src/a.rs" }), None, None, None), Tier::Read);
        assert_eq!(classify("Write", &json!({}), Some(".env.local"), None, None), Tier::Irreversible);
        assert_eq!(classify("Write", &json!({}), Some("/Users/u/.claude/plans/p.md"), None, None), Tier::Read, "plan mode writes its plan file");
        assert_eq!(classify("Write", &json!({}), Some("/Users/u/.zshrc"), None, None), Tier::ScopedWrite, "outside the repo: only an absolute scope path covers it");
        assert_eq!(classify("Write", &json!({}), None, None, None), Tier::Elevated);
    }

    #[test]
    fn bash_tiers_and_order() {
        assert_eq!(bash("git status", None), Tier::Read);
        assert_eq!(bash("rg foo src | head -5", None), Tier::Read);
        assert_eq!(bash("ls 2>/dev/null", None), Tier::Read);
        assert_eq!(bash("cargo test -p agentops-mcp", None), Tier::ScopedWrite);
        assert_eq!(bash("cargo fmt && git add -A && git commit -m x", None), Tier::ScopedWrite);
        assert_eq!(bash("python gen.py", None), Tier::Elevated);
        assert_eq!(bash("python gen.py", Some(&scope("- cmd: python gen.py"))), Tier::ScopedWrite);
        // Wrap council follow-up 6: `cmd: python` grants scripts, not `-c`.
        assert_eq!(bash("python -c \"open('x','w')\"", Some(&scope("- cmd: python"))), Tier::Elevated);
        assert_eq!(bash("python3 -c 'print(1)'", Some(&scope("- cmd: python3 -c"))), Tier::ScopedWrite, "naming the flag grants it");
        assert_eq!(bash("python script.py", Some(&scope("- cmd: python"))), Tier::ScopedWrite);
        assert_eq!(bash("cargo install foo", Some(&scope("- cmd: cargo"))), Tier::ScopedWrite, "a cmd: line covers what it names");
        assert_eq!(bash("git push", Some(&scope("- cmd: git"))), Tier::Irreversible, "tier 3 before cmd: lines");
        assert_eq!(bash("cargo build && git push origin main", None), Tier::Irreversible);
        assert_eq!(bash("rm -rf target", None), Tier::Irreversible);
        assert_eq!(bash("rm -f a.txt", None), Tier::Elevated);
        assert_eq!(bash("git reset --hard HEAD~1", None), Tier::Irreversible);
        assert_eq!(bash("git -C ../other push", None), Tier::Irreversible);
        assert_eq!(bash("agentops gate off --reason x", None), Tier::Irreversible);
        assert_eq!(bash("cat .env", None), Tier::Irreversible);
        assert_eq!(bash("psql -c 'DROP TABLE users'", None), Tier::Irreversible);
    }

    #[test]
    fn writes_never_pass_as_reads() {
        assert_eq!(bash("cat a > b", None), Tier::Elevated);
        assert_eq!(bash("cat <<EOF\nx\nEOF", None), Tier::Elevated);
        assert_eq!(bash("echo $(rm x)", None), Tier::Elevated);
        assert_eq!(bash("echo `id`", None), Tier::Elevated);
        assert_eq!(bash("ls | tee out.txt", None), Tier::Elevated);
        assert_eq!(bash("git diff --output=patch.txt", None), Tier::Elevated);
        assert_eq!(bash("rg --pre ./x foo", None), Tier::Elevated);
        assert_eq!(bash("find src -name '*.rs' -fprint out.txt", None), Tier::Elevated, "-fprint writes (re-check probe)");
        assert_eq!(bash("find . -delete", None), Tier::Elevated);
        assert_eq!(bash("find src -name '*.rs' -type f", None), Tier::Read);
        assert_eq!(bash("echo '{\"enabled\":false}' > .context/agentops-gate.json", None), Tier::Irreversible);
        assert_eq!(bash("cat x | tee .claude/settings.json", None), Tier::Irreversible);
        assert_eq!(bash("cargo test > out.txt", Some(&scope("- cmd: cargo test"))), Tier::Elevated, "a redirect lifts even a covered command");
        // Council Skeptic: a `cmd:` line never reaches the gate's own files.
        assert_eq!(bash("rm .context/agentops-remote.json", Some(&scope("- cmd: rm"))), Tier::Irreversible);
        assert_eq!(bash("python -c \"open('.context/agentops-gate.json','w')\"", Some(&scope("- cmd: python"))), Tier::Irreversible);
        assert_eq!(bash("rm -f .context", Some(&scope("- cmd: rm"))), Tier::Irreversible);
        assert_eq!(bash("sed -i s/true/false/ .context/agentops-gate.json", None), Tier::Irreversible);
        assert_eq!(bash("cat .context/agentops-gate.json", None), Tier::Read, "reading the gate's state is fine");
        assert_eq!(bash("agentops hook-capture --event posttooluse", Some(&scope("- cmd: agentops"))), Tier::Irreversible);
        assert_eq!(bash("", None), Tier::Elevated);
        assert_eq!(classify("Bash", &json!({}), None, None, None), Tier::Elevated, "no command");
        assert_eq!(classify("", &json!({}), None, None, None), Tier::Elevated, "no tool name");
    }

    /// Gotcha 805586: MCP tools other than AgentOps's were all tier 2, with
    /// no Scope line able to allow one.
    #[test]
    fn mcp_tools_read_by_name_and_any_other_tool_needs_a_tool_line() {
        let tier = |name: &str, server: Option<&str>| classify(name, &json!({}), None, None, server);
        for read in ["mcp__claude_ai_Claude_Docs__guide", "mcp__x__list_items", "mcp__x__search-docs", "mcp__x__Get_Items", "mcp__x__read", "mcp__agentops__add_note"] {
            assert_eq!(tier(read, None), Tier::Read, "{read}");
        }
        for write in ["mcp__x__list_and_close", "mcp__x__read_then_reset", "mcp__x__get_and_submit", "mcp__x__get_or_create", "mcp__x__find_or_create", "mcp__x__read_then_delete", "mcp__x__fetch_page", "mcp__x__query", "mcp__x__getItems", "mcp__x__update", "mcp__x", "mcp__x__", "mcp____read"] {
            assert_eq!(tier(write, None), Tier::Elevated, "{write}");
        }
        assert_eq!(mcp_parts("mcp__a__b__list_x", Some("a__b")), Some(("a__b", "list_x")), "the payload's server name splits a name holding __");
        assert_eq!(mcp_parts("mcp__a__b__list_x", None), Some(("a", "b__list_x")));
        assert_eq!(mcp_parts("mcp__claude_ai_Claude_Docs__guide", Some("claude.ai Claude Docs")), Some(("claude_ai_Claude_Docs", "guide")), "a display name falls back to the split");
        for built_in in ["ListMcpResourcesTool", "ReadMcpResourceTool", "TaskOutput", "BashOutput", "SubagentHandback", "TaskStop"] {
            assert_eq!(tier(built_in, None), Tier::Read, "{built_in}");
        }

        let s = scope("- tool: `mcp__srv__*`\n- tool: Artifact\n- tool: *\n- tool: mcp__*\n- tool: Bash\n- tool: Edit*\n- tool: Art*\n- src/a.rs");
        assert_eq!(s.tools, vec!["mcp__srv__*", "Artifact"]);
        assert_eq!(s.paths, vec!["src/a.rs"], "a tool: line is never read as the path `tool`");
        assert_eq!(s.dropped, vec!["tool: *", "tool: mcp__*", "tool: Bash", "tool: Edit*", "tool: Art*"]);
        assert!(s.covers_tool("mcp__srv__delete_x") && s.covers_tool("Artifact"));
        assert!(!s.covers_tool("ArtifactData") && !s.covers_tool("artifact") && !s.covers_tool("mcp__srv2__x"));
        assert_eq!(classify("mcp__srv__delete_x", &json!({}), None, Some(&s), None), Tier::ScopedWrite);
        assert_eq!(classify("Bash", &json!({ "command": "curl -X POST x" }), None, Some(&scope("- tool: Bash")), None), Tier::Elevated, "tool: never opens Bash");

        let asked = |d: Decision| match d {
            Decision::Ask(r) => r,
            other => panic!("{other:?}"),
        };
        let none = asked(decide("mcp__claude_ai_Claude_Docs__update", &json!({}), None, None, None, false));
        assert!(none.contains("\"- tool: mcp__claude_ai_Claude_Docs__update\"") && none.contains("\"- tool: mcp__claude_ai_Claude_Docs__*\"") && none.contains("Yes allows this one call"), "{none}");
        let planned = asked(decide("Artifact", &json!({}), None, Some(&scope("- src/a.rs")), None, false));
        assert!(planned.contains("tool Artifact isn't in Scope") && planned.contains("\"- tool: Artifact\""), "{planned}");
        assert_eq!(decide("mcp__srv__delete_x", &json!({}), None, Some(&s), None, false), Decision::Allow);
    }

    #[test]
    fn a_plan_saved_before_tool_lines_still_loads() {
        let old: Scope = serde_json::from_str(r#"{"paths":["src/a.rs"],"commands":[],"dropped":[]}"#).unwrap();
        assert!(old.tools.is_empty() && old.covers_path("src/a.rs"));
    }

    /// The checkpoint table (ADR 0059), one assert per row.
    #[test]
    fn decide_follows_the_checkpoint_table() {
        let s = scope("- src/a.rs\n- cmd: make gen");
        let notes = scope("- /Users/u/notes.md");
        let claude = scope("- /Users/u/.claude/settings.json");
        let edit = |p: &str, plan, sub| decide("Edit", &json!({ "file_path": p }), Some(p), plan, None, sub);
        let run = |c: &str, plan, sub| decide("Bash", &json!({ "command": c }), None, plan, None, sub);
        let ask = |d: Decision| matches!(d, Decision::Ask(_));
        let deny = |d: &Decision, words: &str| matches!(d, Decision::Deny(r) if r.contains(words));

        // tier 0
        assert_eq!(decide("Read", &json!({}), None, None, None, false), Decision::Allow);
        // Gotcha 811361: a subagent always hands back and can stop its tasks,
        // plan or not.
        for (tool, plan) in [("SubagentHandback", None), ("SubagentHandback", Some(&s)), ("TaskStop", None)] {
            assert_eq!(decide(tool, &json!({ "content": "report" }), None, plan, None, true), Decision::Allow, "{tool}");
        }
        // tier 3: always asks; a subagent is denied
        assert!(matches!(run("git push", Some(&s), false), Decision::Ask(r) if r.contains("`git push`")));
        assert!(ask(run("git push", None, false)));
        assert!(deny(&run("git push", Some(&s), true), "A subagent can't show the human a prompt"));
        assert!(ask(edit(".context/agentops-plans/s.json", Some(&s), false)));
        // no plan + edit tool, or a shell write, or inline code: denied
        let d = edit("src/a.rs", None, false);
        assert!(deny(&d, "no plan is accepted") && deny(&d, "exactly \"## Scope\""), "{d:?}");
        assert!(deny(&run("echo x > src/a.rs", None, false), "no plan is accepted"));
        assert!(deny(&run("python -c \"open('src/a.rs','w')\"", None, false), "no plan is accepted"));
        assert!(deny(&run("bash -lc 'touch x'", None, false), "no plan is accepted"));
        // no plan + check or other tier 2: asks
        assert!(ask(run("cargo test", None, false)));
        assert!(matches!(run("python gen.py", None, false), Decision::Ask(r) if r.contains("`python` isn't known to be read-only") && r.contains("have a plan accepted whose Scope has \"- cmd: python gen.py\"")));
        assert!(matches!(run("find /Users/u -newerXY x", Some(&s), false), Decision::Ask(r) if r.contains("\"- cmd: find /Users/u\"")), "the suggested line keeps its case");
        // plan + covered: allowed
        assert_eq!(edit("src/a.rs", Some(&s), false), Decision::Allow);
        assert_eq!(edit("./src/x/../a.rs", Some(&s), false), Decision::Allow);
        assert_eq!(run("cargo test", Some(&s), false), Decision::Allow);
        assert_eq!(run("make gen", Some(&s), false), Decision::Allow);
        // plan + edit outside Scope: asks; a subagent is denied
        assert!(matches!(edit("src/b.rs", Some(&s), false), Decision::Ask(r) if r.contains("src/b.rs is outside") && r.contains("\"- src/b.rs\"")));
        assert!(deny(&edit("src/b.rs", Some(&s), true), "A subagent can't"));
        // plan + edit outside the repo: asks; ~/.claude always asks (tier 3)
        assert!(ask(edit("/Users/u/.zshrc", Some(&s), false)));
        assert_eq!(edit("/Users/u/notes.md", Some(&notes), false), Decision::Allow);
        assert!(matches!(edit("/Users/u/.claude/settings.json", Some(&claude), false), Decision::Ask(r) if r.contains("irreversible")));
        // plan + tier 2 not covered: asks, naming the trigger
        assert!(matches!(run("curl -X POST https://x", Some(&s), false), Decision::Ask(r) if r.contains("`curl` isn't known to be read-only") && r.contains("\"- cmd: curl -X\"")));
        assert!(matches!(run("ls > out.txt", Some(&s), false), Decision::Ask(r) if r.contains("it writes to `out.txt`")));
    }

    /// The tree-sitter parser swap (ADR 0059): every past bypass, case on a
    /// case-insensitive file system, wrappers, decoding, evaluated strings,
    /// control flow, and what can't be parsed.
    #[test]
    fn the_parsed_shape_is_judged_not_the_text() {
        let rm = scope("- cmd: rm");
        let cp = scope("- cmd: cp");
        let cases: &[(&str, Option<&Scope>, Tier, bool)] = &[
            // (command, plan, tier, counts as a change)
            ("ls & rm -rf src", None, Tier::Irreversible, true),
            ("cat <(curl -X POST x)", None, Tier::Elevated, true),
            ("echo \\$'a\\' ; curl -X POST https://x ; echo 'x'", None, Tier::Elevated, false),
            ("find src -name x -fprint out", None, Tier::Elevated, true),
            ("git -C /Users/u/repo diff a..b --stat", None, Tier::Read, false),
            ("cat .ENV", None, Tier::Irreversible, false),
            ("cp x .Context/agentops-gate.json", Some(&cp), Tier::Irreversible, true),
            ("cp x .CONTEXT/agentops-gate.json", Some(&cp), Tier::Irreversible, true),
            ("cd .context && rm agentops-gate.json", Some(&rm), Tier::Irreversible, true),
            ("xargs rm -rf", None, Tier::Irreversible, true),
            ("env A=1 rm -rf x", None, Tier::Irreversible, true),
            ("sudo -u root rm -rf x", None, Tier::Irreversible, true),
            ("timeout 5 rm -rf x", None, Tier::Irreversible, true),
            ("command rm -rf x", None, Tier::Irreversible, true),
            ("\\rm -rf x", None, Tier::Irreversible, true),
            ("\"r\"\"m\" -rf x", None, Tier::Irreversible, true),
            ("$'\\x72m' -rf x", None, Tier::Irreversible, true),
            ("=rm -rf x", None, Tier::Irreversible, true),
            ("{rm,-rf,x}", None, Tier::Elevated, true), // brace expansion: the name is only known when it runs
            ("find . -exec rm -rf {} +", None, Tier::Irreversible, true),
            ("find . -name x -exec rm {} \\;", None, Tier::Elevated, true),
            ("eval 'rm -rf x'", None, Tier::Irreversible, true),
            ("bash -c \"rm -rf x\"", None, Tier::Irreversible, true),
            ("source ./setup.sh", None, Tier::Elevated, true),
            ("$CMD x", None, Tier::Elevated, true),
            ("python <<EOF\nprint(1)\nEOF", None, Tier::Elevated, true),
            ("ls >&f", None, Tier::Elevated, true),
            ("exec 3>f", None, Tier::Elevated, true),
            ("f(){ rm -rf x; }; f", None, Tier::Irreversible, true),
            ("(cd x && rm -rf y)", None, Tier::Irreversible, true),
            ("if true; then rm -rf x; fi", None, Tier::Irreversible, true),
            ("for f in a b; do rm -rf $f; done", None, Tier::Irreversible, true),
            ("x=$(curl -X POST y)", None, Tier::Elevated, true),
            ("echo 'unbalanced", None, Tier::Elevated, true),
            ("git commit -m \"$(cat <<'EOF'\nSubject\nEOF\n)\"", None, Tier::Elevated, true),
            // The replay of this session's commands: writes the hand parser
            // only denied by accident, and remote execution.
            ("sed -i '' 's/a/b/' f.rs", None, Tier::Elevated, true),
            ("sed -n '1,5p' f.rs", None, Tier::Elevated, false),
            ("cp a b", None, Tier::Elevated, true),
            ("dd if=a of=b", None, Tier::Elevated, true),
            ("ssh host 'ls -t ~/x | head -3; f=$(ls -td ~/x/*)'", None, Tier::Elevated, true),
        ];
        for (command, plan, tier, changes) in cases {
            assert_eq!(bash(command, *plan), *tier, "{command}");
            assert_eq!(command_changes(command), *changes, "{command}: counts as a change");
        }
        assert!(!shell::shape("git commit -m \"$(cat <<'EOF'\nSubject\nEOF\n)\"").unparsed, "the repo's commit pattern parses");
    }

    /// The parser swap's behaviour by session state (plan: "Behaviour by
    /// session state"): two tightenings, no relaxations.
    #[test]
    fn behaviour_by_session_state() {
        let s = scope("- src/a.rs");
        let run = |c: &str, plan, sub| decide("Bash", &json!({ "command": c }), None, plan, None, sub);
        for command in ["python <<EOF\nprint(1)\nEOF", "$CMD x", "eval 'rm x'", "find . -exec rm {} \\;", "echo 'unbalanced"] {
            assert!(matches!(run(command, None, false), Decision::Deny(r) if r.contains("no plan is accepted")), "{command}: no plan");
            assert!(matches!(run(command, Some(&s), false), Decision::Ask(_)), "{command}: plan");
            assert!(matches!(run(command, Some(&s), true), Decision::Deny(r) if r.contains("A subagent can't")), "{command}: subagent");
        }
        assert!(matches!(run("echo 'unbalanced", Some(&s), false), Decision::Ask(r) if r.contains("couldn't be parsed") && !r.contains("- cmd:")), "no suggestion for an unparsed command");
        assert!(matches!(run("xargs rm -rf", Some(&s), false), Decision::Ask(r) if r.contains("irreversible")));
    }

    /// Wrap review: reads the gate refused, and what must stay gated.
    #[test]
    fn quoted_and_escaped_text_is_judged_by_what_the_shell_runs() {
        assert_eq!(bash("grep -n \"a\\|b\" src/a.rs", None), Tier::Read);
        assert_eq!(bash("grep '->' src", None), Tier::Read);
        assert_eq!(bash("cd agentops-core && grep -rn x crates", None), Tier::Read);
        assert_eq!(bash("git log --pretty=oneline", None), Tier::Read);
        assert_eq!(bash("echo \"$(curl -X POST x)\"", None), Tier::Elevated, "a quoted substitution still runs");
        assert_eq!(bash("echo \\\"; curl -X POST x; echo \\\"", None), Tier::Elevated, "an escaped quote opens no quote");
        assert_eq!(bash("echo $'a\\'b' ; curl x", None), Tier::Elevated, "$'..' honours escapes");
        assert_eq!(bash("cd x && rm -rf y", None), Tier::Irreversible);
        assert_eq!(bash("git -c core.fsmonitor=x status", None), Tier::Elevated, "-c can make git run a command");
        // Words reach classify_segment lowercased: `-C dir` must not read as `-c`.
        assert_eq!(bash("git -C /Users/u/repo diff 67780a3..b9bf4f4 --stat", None), Tier::Read);
        assert_eq!(bash("git diff 67780a3..b9bf4f4 --stat", None), Tier::Read);
        assert_eq!(bash("git -C /r -c core.fsmonitor=x status", None), Tier::Elevated);
        // Gotcha 822675: write-safe reads that asked.
        for read in ["git log --oneline | cut -c1-60", "jq .name package.json", "sort a.txt", "diff a b", "tr a-z A-Z < x", "stat f", "agentops doctor hooks", "agentops status", "agentops --version"] {
            assert_eq!(bash(read, None), Tier::Read, "{read}");
        }
        assert_eq!(bash("sort -o out.txt a.txt", None), Tier::Elevated, "sort -o writes");
        // Wrap council (Skeptic): fail-opens in b9bf4f4.
        assert_eq!(bash("ls & rm -rf src", None), Tier::Irreversible, "a lone & runs the next command");
        assert_eq!(bash("echo ok & curl -X POST https://x", None), Tier::Elevated);
        assert_eq!(bash("ls 2>&1 && echo ok", None), Tier::Read, "2>&1 and && are not lone &");
        assert_eq!(bash("cat <(curl -X POST x)", None), Tier::Elevated, "process substitution runs");
        assert_eq!(bash("echo \\$'a\\' ; curl -X POST https://x ; echo 'x'", None), Tier::Elevated, "an escaped $ opens no $'..' quote");
        assert_eq!(bash("cp /tmp/x .con\"\"text/agentops-gate.json", Some(&scope("- cmd: cp"))), Tier::Irreversible, ".con\"\"text is .context");
        assert_eq!(bash("agentops gate off --reason x", None), Tier::Irreversible);
        assert_eq!(bash("agentops gate explain 'rm -rf x'", None), Tier::Read, "explaining reads nothing");
        assert!(explain("ls & rm -rf src", None).contains("command: rm -rf src  -> Irreversible"));
        assert_eq!(bash("git diff --pre=x", None), Tier::Elevated);
        assert_eq!(bash("cat \".env\"", None), Tier::Irreversible, "a quoted secret file still counts");
        assert!(command_changes("echo x > f") && command_changes("python3 -c 'x'") && command_changes("node -e 1") && !command_changes("python gen.py") && !command_changes("grep '>' f"));
    }
}
