//! Snippets (H7a): a reusable piece of code kept as a skill package in the
//! user's personal memories, so it travels to every repo they work in.
//!
//! A snippet is one personal `Note`. Its title is `<name>: <description>`,
//! and its body carries the whole package, each part machine-readable:
//! - `<!-- agentops:snippet <name> -->`, the identity marker;
//! - `<!-- agentops:snippet-lineage version=… repo=… … -->`, where it came
//!   from (values are JSON strings; unknown keys are ignored);
//! - the SKILL.md body: the five required sections;
//! - one `<!-- agentops:snippet-file "<path>" [exec] -->` per supporting
//!   file, followed by a fenced block longer than any backtick run in the
//!   file.
//!
//! [`lint`] runs on save and on install, so a snippet that breaks Claude
//! Code's skill rules or misses a section is never stored or installed.

use serde::{Deserialize, Serialize};

/// The curation reason prefix `record_snippet_check` writes for a failed
/// check, and the only `NeedsReview` a passing check clears.
pub const SNIPPET_CHECK_FAILED: &str = "snippet check failed";
/// The sections every snippet's SKILL.md body has, in this order.
pub const SECTIONS: [&str; 5] = ["What it does", "Inputs", "Minimal example", "Variants", "When not to use it"];
/// The snippet's own test, run by `agentops snippet check`.
pub const CHECK_SCRIPT: &str = "scripts/check";
/// Folders a supporting file may live in.
pub const FILE_DIRS: [&str; 4] = ["scripts", "templates", "references", "assets"];
/// Names a snippet can't take: the skills agentops installs itself, which
/// share `~/.claude/skills/` and its ownership marker (gotcha 53973).
pub const RESERVED_NAMES: [&str; 16] = [
    "audit-plan", "constraint-driven-development", "context-engineering", "find-skills", "idea-refine", "interview-me", "library-docs", "plan",
    "planning-and-task-breakdown", "ponytail-audit", "project-blueprint", "reverse-engineer", "save-note", "session", "spec-driven-development", "wrap",
];
/// The most text a snippet's files may hold in all.
pub const MAX_FILES_BYTES: usize = 256 * 1024;

const SNIPPET_MARKER: &str = "<!-- agentops:snippet ";
const LINEAGE_MARKER: &str = "<!-- agentops:snippet-lineage ";
const FILE_MARKER: &str = "<!-- agentops:snippet-file ";
const MARKER_END: &str = " -->";

/// One supporting file, relative to the skill's folder. Its content is
/// stored ending in exactly one newline.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SnippetFile {
    pub path: String,
    pub content: String,
    #[serde(default)]
    pub exec: bool,
}

/// Where a snippet came from. `commit` is the source checkout's HEAD when
/// it was saved: on the hosted server, the last indexed commit.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct Lineage {
    pub version: u32,
    pub repo: String,
    pub commit: String,
    pub project_type: String,
    pub path: String,
    pub symbol: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snippet {
    pub name: String,
    pub description: String,
    /// The SKILL.md body, without frontmatter.
    pub body: String,
    pub files: Vec<SnippetFile>,
    pub lineage: Lineage,
    /// The words a file must share with the snippet to be in its matching
    /// area (H7b, [`matching`]); stored in the lineage marker as `match`.
    #[serde(default)]
    pub match_words: Vec<String>,
}

impl Snippet {
    /// The note's title: the description's words stay searchable.
    pub fn title(&self) -> String {
        format!("{}: {}", self.name, self.description)
    }

    /// The note body that stores this snippet.
    pub fn to_note_body(&self) -> String {
        let l = &self.lineage;
        let mut out = format!("{SNIPPET_MARKER}{}{MARKER_END}\n", self.name);
        let fields = [("repo", &l.repo), ("commit", &l.commit), ("project_type", &l.project_type), ("path", &l.path), ("symbol", &l.symbol)];
        out.push_str(&format!("{LINEAGE_MARKER}version={}", l.version));
        for (key, value) in fields {
            out.push_str(&format!(" {key}={}", marker_string(value)));
        }
        if !self.match_words.is_empty() {
            out.push_str(&format!(" match={}", marker_string(&self.match_words.join(","))));
        }
        out.push_str(MARKER_END);
        out.push_str("\n\n");
        out.push_str(self.body.trim());
        out.push('\n');
        for file in &self.files {
            let content = normalized(&file.content);
            let fence = "`".repeat(longest_backtick_run(&content).max(2) + 1);
            out.push_str(&format!("\n{FILE_MARKER}{}{}{MARKER_END}\n{fence}\n{content}{fence}\n", marker_string(&file.path), if file.exec { " exec" } else { "" }));
        }
        out
    }

    /// Parses a stored snippet from its note's title and content; `None`
    /// when the content has no snippet marker.
    pub fn from_note(title: &str, content: &str) -> Option<Snippet> {
        let lines: Vec<&str> = content.lines().collect();
        let mut name = None;
        let mut lineage = Lineage::default();
        let mut match_words = Vec::new();
        let mut body = Vec::new();
        let mut files = Vec::new();
        let mut fence: Option<String> = None;
        let mut i = 0;
        while i < lines.len() {
            let line = lines[i];
            if let Some(open) = &fence {
                body.push(line);
                if line.trim_end() == open {
                    fence = None;
                }
                i += 1;
                continue;
            }
            if let Some(rest) = marker(line, SNIPPET_MARKER) {
                name.get_or_insert_with(|| rest.trim().to_string());
            } else if let Some(rest) = marker(line, LINEAGE_MARKER) {
                (lineage, match_words) = parse_lineage(rest);
            } else if let Some(rest) = marker(line, FILE_MARKER) {
                let (path, flags) = parse_marker_string(rest.trim())?;
                let open = lines.get(i + 1).map(|l| l.trim_end()).filter(|l| l.len() >= 3 && l.chars().all(|c| c == '`'))?;
                let end = (i + 2..lines.len()).find(|&j| lines[j].trim_end() == open)?;
                let mut text = lines[i + 2..end].join("\n");
                text.push('\n');
                files.push(SnippetFile { path, content: text, exec: flags.split_whitespace().any(|f| f == "exec") });
                i = end + 1;
                continue;
            } else if files.is_empty() && !line.trim_start().starts_with("<!-- agentops:") {
                if let Some(open) = fence_open(line) {
                    fence = Some(open);
                }
                body.push(line);
            }
            i += 1;
        }
        let name = name?;
        let description = title.strip_prefix(&format!("{name}: ")).unwrap_or(title).trim().to_string();
        Some(Snippet { name, description, body: body.join("\n").trim().to_string(), files, lineage, match_words })
    }

    /// The SKILL.md Claude Code loads: frontmatter, then the body. The
    /// description is quoted (gotcha 54074).
    pub fn skill_md(&self) -> String {
        format!("---\nname: {}\ndescription: {}\n---\n\n{}\n", self.name, marker_string(&self.description), self.body.trim())
    }
}

/// Every reason `snippet` can't be stored or installed; empty when it can.
pub fn lint(snippet: &Snippet) -> Vec<String> {
    let mut problems = lint_frontmatter(&snippet.name, &snippet.description);
    problems.extend(lint_body(&snippet.body));
    problems.extend(lint_files(&snippet.files));
    problems.extend(lint_match_words(&snippet.match_words));
    problems
}

/// Claude Code's rules for a skill's `name` and `description` (skills docs:
/// name ≤ 64 of lowercase letters, digits and hyphens, no "anthropic" or
/// "claude"; description non-empty, ≤ 1024, no XML tags), plus agentops's
/// own: one line, no `$ARGUMENTS` (gotcha 53961), not a reserved name.
pub fn lint_frontmatter(name: &str, description: &str) -> Vec<String> {
    let mut problems = Vec::new();
    if name.is_empty() || name.len() > 64 || !name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-') {
        problems.push(format!("name {name:?} must be 1-64 lowercase letters, digits or hyphens"));
    }
    if name.contains("anthropic") || name.contains("claude") {
        problems.push(format!("name {name:?} can't contain \"anthropic\" or \"claude\""));
    }
    if RESERVED_NAMES.contains(&name) {
        problems.push(format!("name {name:?} is an agentops skill's name"));
    }
    if description.trim().is_empty() {
        problems.push("description is empty".to_string());
    }
    if description.chars().count() > 1024 {
        problems.push("description is over 1024 characters".to_string());
    }
    if description.contains('\n') {
        problems.push("description must be one line".to_string());
    }
    if description.contains('<') || description.contains('>') {
        problems.push("description can't contain XML tags (< or >)".to_string());
    }
    if description.contains("$ARGUMENTS") {
        problems.push("description can't contain $ARGUMENTS: it shows as literal text in a skill".to_string());
    }
    problems
}

/// Words that sit in nearly every path, so a match on them says nothing.
pub const MATCH_STOPLIST: [&str; 11] = ["src", "lib", "rs", "crates", "core", "mod", "main", "test", "tests", "index", "agentops"];

fn lint_match_words(words: &[String]) -> Vec<String> {
    let mut problems = Vec::new();
    if !(3..=8).contains(&words.len()) {
        problems.push(format!("match words: give 3-8, not {}", words.len()));
    }
    let mut seen = std::collections::HashSet::new();
    for w in words {
        if w.len() < 3 || !w.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit()) {
            problems.push(format!("match word {w:?} must be 3+ lowercase letters or digits"));
        }
        if MATCH_STOPLIST.contains(&w.as_str()) {
            problems.push(format!("match word {w:?} is in nearly every path; pick a word about what the code does"));
        }
        if !seen.insert(w.as_str()) {
            problems.push(format!("match word {w:?} appears twice"));
        }
    }
    problems
}

fn lint_body(body: &str) -> Vec<String> {
    let mut problems = Vec::new();
    let headings: Vec<(usize, &str)> = body.lines().enumerate().filter_map(|(i, l)| l.strip_prefix("## ").map(|h| (i, h.trim()))).collect();
    let mut last = None;
    for section in SECTIONS {
        match headings.iter().find(|(_, h)| h.eq_ignore_ascii_case(section)) {
            None => problems.push(format!("missing section \"## {section}\"")),
            Some(&(at, _)) => {
                if last.is_some_and(|prev| at < prev) {
                    problems.push(format!("section \"## {section}\" is out of order (expected: {})", SECTIONS.join(", ")));
                }
                last = Some(at);
            }
        }
    }
    if let Some(&(start, _)) = headings.iter().find(|(_, h)| h.eq_ignore_ascii_case("Minimal example")) {
        let end = headings.iter().map(|&(i, _)| i).find(|&i| i > start).unwrap_or(usize::MAX);
        if !body.lines().enumerate().any(|(i, l)| i > start && i < end && fence_open(l).is_some()) {
            problems.push("section \"## Minimal example\" has no code block".to_string());
        }
    }
    if body.lines().any(|l| l.trim_start().starts_with("<!-- agentops:")) {
        problems.push("the body can't contain agentops markers".to_string());
    }
    problems
}

fn lint_files(files: &[SnippetFile]) -> Vec<String> {
    let mut problems = Vec::new();
    let mut seen = std::collections::HashSet::new();
    for file in files {
        if !allowed_path(&file.path) {
            problems.push(format!("file {:?} must be a relative path under {}", file.path, FILE_DIRS.join("/, ") + "/"));
        }
        if !seen.insert(file.path.as_str()) {
            problems.push(format!("file {:?} appears twice", file.path));
        }
        if file.exec && file.path != CHECK_SCRIPT {
            problems.push(format!("only {CHECK_SCRIPT} may be executable, not {:?}", file.path));
        }
        if file.content.contains('\0') {
            problems.push(format!("file {:?} isn't text", file.path));
        }
    }
    match files.iter().find(|f| f.path == CHECK_SCRIPT) {
        None => problems.push(format!("missing {CHECK_SCRIPT}, the snippet's own test")),
        Some(f) if !f.exec => problems.push(format!("{CHECK_SCRIPT} must be executable")),
        Some(_) => {}
    }
    if files.iter().map(|f| f.content.len()).sum::<usize>() > MAX_FILES_BYTES {
        problems.push(format!("files hold over {} KB", MAX_FILES_BYTES / 1024));
    }
    problems
}

fn allowed_path(path: &str) -> bool {
    let mut parts = std::path::Path::new(path).components();
    let first_ok = matches!(parts.next(), Some(std::path::Component::Normal(dir)) if FILE_DIRS.iter().any(|d| dir == *d));
    let rest: Vec<_> = parts.collect();
    first_ok && !rest.is_empty() && rest.iter().all(|c| matches!(c, std::path::Component::Normal(_))) && !path.contains('\\')
}

/// The SKILL.md frontmatter's `name` and `description`, for checking a
/// skill file this module didn't write.
pub fn skill_frontmatter(md: &str) -> Option<(String, String)> {
    let rest = md.strip_prefix("---\n")?;
    let yaml = &rest[..rest.find("\n---")?];
    let field = |key: &str| {
        yaml.lines().find_map(|l| l.strip_prefix(&format!("{key}:"))).map(|v| {
            let v = v.trim();
            serde_json::from_str::<String>(v).unwrap_or_else(|_| v.trim_matches('\'').to_string())
        })
    };
    Some((field("name")?, field("description")?))
}

fn normalized(content: &str) -> String {
    format!("{}\n", content.trim_end_matches(['\n', '\r']))
}

fn longest_backtick_run(text: &str) -> usize {
    text.split(|c| c != '`').map(str::len).max().unwrap_or(0)
}

/// A JSON string, with `>` escaped so it can't close the HTML comment.
fn marker_string(value: &str) -> String {
    serde_json::to_string(value).unwrap_or_default().replace('>', "\\u003e")
}

/// The JSON string at the start of `text`, and what follows it.
fn parse_marker_string(text: &str) -> Option<(String, &str)> {
    let mut de = serde_json::Deserializer::from_str(text).into_iter::<String>();
    let value = de.next()?.ok()?;
    Some((value, &text[de.byte_offset()..]))
}

fn marker<'a>(line: &'a str, prefix: &str) -> Option<&'a str> {
    line.trim().strip_prefix(prefix)?.strip_suffix(MARKER_END.trim_start()).map(str::trim)
}

fn parse_lineage(mut rest: &str) -> (Lineage, Vec<String>) {
    let mut lineage = Lineage::default();
    let mut words = Vec::new();
    while let Some((key, after)) = rest.trim_start().split_once('=') {
        let key = key.trim();
        let (value, next) = if after.starts_with('"') {
            match parse_marker_string(after) {
                Some(parsed) => parsed,
                None => break,
            }
        } else {
            let end = after.find(' ').unwrap_or(after.len());
            (after[..end].to_string(), &after[end..])
        };
        match key {
            "version" => lineage.version = value.parse().unwrap_or(0),
            "repo" => lineage.repo = value,
            "commit" => lineage.commit = value,
            "project_type" => lineage.project_type = value,
            "path" => lineage.path = value,
            "symbol" => lineage.symbol = value,
            "match" => words = value.split(',').map(str::trim).filter(|w| !w.is_empty()).map(String::from).collect(),
            _ => {}
        }
        rest = next;
    }
    (lineage, words)
}

/// The fence a line opens: three or more backticks at its start.
fn fence_open(line: &str) -> Option<String> {
    let ticks = line.trim_start().chars().take_while(|&c| c == '`').count();
    (ticks >= 3).then(|| "`".repeat(ticks))
}

/// What a snippet tool says outside the user's personal memories.
pub const NEEDS_PERSONAL: &str = "snippets live in personal memories, which need the hosted server (agentops connect --remote)";

/// A snippet as stored: its note, and the curation a check left on it.
#[derive(Debug, Clone)]
pub struct Stored {
    pub id: i64,
    pub snippet: Snippet,
    pub prominence: agentops_graph::NodeProminence,
    pub curation_reason: Option<String>,
}

/// The live snippets in `repo` (a personal repo), one per name: notes
/// carrying the snippet marker whose class is still recalled today (a
/// superseded version isn't), the highest version first if two survive.
pub fn live_snippets(store: &dyn agentops_graph::GraphStore, repo: &str) -> anyhow::Result<Vec<Stored>> {
    let today = agentops_graph::utc_today();
    let mut by_name: std::collections::BTreeMap<String, Stored> = std::collections::BTreeMap::new();
    for node in store.nodes_by_kind(repo, agentops_graph::NodeKind::Note)? {
        if !node.memory_class.recallable_at(&today, node.class_until.as_deref()) {
            continue;
        }
        let (Some(title), Some(content)) = (node.name.as_deref(), node.content.as_deref()) else { continue };
        let Some(snippet) = Snippet::from_note(title, content) else { continue };
        let stored = Stored { id: node.id, snippet, prominence: node.prominence, curation_reason: node.curation_reason };
        match by_name.get(&stored.snippet.name) {
            Some(kept) if kept.snippet.lineage.version >= stored.snippet.lineage.version => {}
            _ => {
                by_name.insert(stored.snippet.name.clone(), stored);
            }
        }
    }
    Ok(by_name.into_values().collect())
}

/// Where a snippet drafted from `symbol` in `file` of the checkout at
/// `checkout` (repo `repo`) comes from. Refuses what has no lineage to
/// record: the personal repo, a file outside the checkout, a symbol the
/// graph doesn't have there, or a directory that isn't a git checkout.
pub fn lineage_for(store: &dyn agentops_graph::GraphStore, repo: &str, checkout: &std::path::Path, symbol: &str, file: &str) -> anyhow::Result<Lineage> {
    anyhow::ensure!(!crate::lifecycle::is_personal(repo), "a snippet comes from a repo's code; the personal repo has none");
    let root = checkout.canonicalize().map_err(|e| anyhow::anyhow!("repo {repo} has no checkout on this server ({e}); a snippet needs one for its lineage"))?;
    let source = root.join(file).canonicalize().map_err(|_| anyhow::anyhow!("file {file:?} isn't in repo {repo}'s checkout"))?;
    anyhow::ensure!(source.starts_with(&root) && source.is_file(), "file {file:?} isn't in repo {repo}'s checkout");
    let rel = source.strip_prefix(&root)?.to_string_lossy().replace('\\', "/");
    let found = store.nodes_in_file(repo, &rel)?.into_iter().any(|n| n.kind == agentops_graph::NodeKind::Symbol && n.name.as_deref() == Some(symbol));
    anyhow::ensure!(found, "no symbol {symbol:?} in {rel} of repo {repo}; rescan it, or check the name");
    let out = std::process::Command::new("git").arg("-C").arg(&root).args(["rev-parse", "HEAD"]).output();
    let commit = match out {
        Ok(o) if o.status.success() => String::from_utf8_lossy(&o.stdout).trim().to_string(),
        _ => anyhow::bail!("repo {repo}'s checkout isn't a git checkout; a snippet records the commit it came from"),
    };
    Ok(Lineage { version: 0, repo: repo.to_string(), commit, project_type: agentops_agents_md::detect_stack_near(&root, source.parent().unwrap_or(&root)), path: rel, symbol: symbol.to_string() })
}

/// Stores `snippet` (its lineage already computed, version unset) in the
/// personal repo at `personal`, notes under `notes_dir`. Lints first,
/// refuses text the secret gate would change (the installed script would
/// differ from the drafted one) and a title another snippet's file name
/// already takes. Saving a name again bumps its version and supersedes
/// the old note. Always a durable knowledge note, whatever its words say.
pub fn save(personal: &std::path::Path, notes_dir: &std::path::Path, mut snippet: Snippet, with_embeddings: bool) -> anyhow::Result<(i64, Snippet)> {
    let problems = lint(&snippet);
    anyhow::ensure!(problems.is_empty(), "the snippet isn't valid:\n- {}", problems.join("\n- "));
    let store = crate::store::open_store(personal)?;
    let repo = crate::scan::repo_name(personal);
    let live = live_snippets(store.as_ref(), &repo)?;
    let previous = live.iter().find(|s| s.snippet.name == snippet.name);
    snippet.lineage.version = previous.map_or(1, |p| p.snippet.lineage.version + 1);
    let (title, body) = (snippet.title(), snippet.to_note_body());
    let slug = crate::notes::slug(&title);
    if let Some(other) = live.iter().find(|s| s.snippet.name != snippet.name && crate::notes::slug(&s.snippet.title()) == slug) {
        anyhow::bail!("snippet {:?} already uses the file name {slug}.md; change the description", other.snippet.name);
    }
    let redacted = agentops_security::redact(&title).redacted_count + agentops_security::redact(&body).redacted_count;
    anyhow::ensure!(redacted == 0, "{redacted} credential-shaped string(s) would be redacted, so the stored snippet would differ from this one; move them out of the snippet (read them from the environment instead)");
    let result = crate::notes::add_note_with(personal, &title, &body, Some(agentops_notes::NoteType::Knowledge), &["snippet".to_string()], Some(notes_dir), with_embeddings, crate::notes::AddMode::Write)?;
    let id = result.node_id.ok_or_else(|| anyhow::anyhow!("the snippet note wasn't written"))?;
    let supersedes: Vec<i64> = previous.map(|p| p.id).filter(|&old| old != id).into_iter().collect();
    crate::notes::apply_memory_class(personal, id, &title, Some((agentops_graph::MemoryClass::Durable, None)), &supersedes)?;
    store.record_snippet_use(&repo, &snippet.name, agentops_graph::SnippetUseKind::Saved)?;
    Ok((id, snippet))
}

/// Records a local `agentops snippet check` run on the live snippet
/// `name`: a failure marks it `NeedsReview`, out of recall, with the first
/// line of its output; a pass clears only a state a failed check set.
pub fn record_check(store: &dyn agentops_graph::GraphStore, repo: &str, name: &str, passed: bool, output: &str) -> anyhow::Result<String> {
    use agentops_graph::NodeProminence;
    let stored = live_snippets(store, repo)?.into_iter().find(|s| s.snippet.name == name).ok_or_else(|| anyhow::anyhow!("no snippet named {name:?}"))?;
    // A check is a use whether it passes or not (H8e).
    store.record_snippet_use(repo, name, agentops_graph::SnippetUseKind::Checked)?;
    if !passed {
        let first: String = output.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("no output").chars().take(200).collect();
        store.set_curation(repo, stored.id, NodeProminence::NeedsReview, Some(&format!("{SNIPPET_CHECK_FAILED}: {first}")))?;
        return Ok(format!("Snippet {name} is marked needs review (node {}): its check failed: {first}", stored.id));
    }
    let set_by_check = stored.prominence == NodeProminence::NeedsReview && stored.curation_reason.as_deref().is_some_and(|r| r.starts_with(SNIPPET_CHECK_FAILED));
    if set_by_check {
        store.set_curation(repo, stored.id, NodeProminence::Full, None)?;
        return Ok(format!("Snippet {name} passed its check and is recalled again (node {}).", stored.id));
    }
    Ok(format!("Snippet {name} passed its check (node {}).", stored.id))
}

/// Days without use after which a snippet is stale, then archived (H8e). 90
/// is also how long a repo may sit idle before H6 suggests a sunset.
pub const STALE_DAYS: f64 = 30.0;
pub const ARCHIVED_DAYS: f64 = 90.0;

/// Where a snippet is in its life (H8e), by use. Archived snippets stay
/// listable and installable; work-time recall stops offering them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UseState {
    Active,
    Stale,
    Archived,
}

/// A snippet's state and the reason, in words.
#[derive(Debug, Clone, PartialEq)]
pub struct Lifecycle {
    pub state: UseState,
    pub why: String,
}

/// The state of each of `snippets` (live snippets in the personal repo
/// `repo`), by name. Computed when read, with no LLM and nothing written:
/// - pinned, or last installed in a repo that is still active (H6): active;
/// - otherwise from the newest use, a `memory_followed` row on its note or
///   its last save, install or check: stale after `STALE_DAYS`, archived
///   after `ARCHIVED_DAYS`, and active again on any new use;
/// - no use recorded at all (saved before H8e recorded saves): active.
///
/// A date that doesn't parse is skipped, never read as old.
pub fn lifecycles(store: &dyn agentops_graph::GraphStore, repo: &str, snippets: &[Stored]) -> anyhow::Result<std::collections::HashMap<String, Lifecycle>> {
    let uses: std::collections::HashMap<String, agentops_graph::SnippetUse> = store.snippet_uses(repo)?.into_iter().map(|u| (u.name.clone(), u)).collect();
    let ids: std::collections::HashSet<i64> = snippets.iter().map(|s| s.id).collect();
    let mut followed: std::collections::HashMap<i64, f64> = std::collections::HashMap::new();
    for e in store.session_events_for_repo(repo, Some(crate::hooks::MEMORY_FOLLOWED))? {
        if let Some(id) = e.node_id.filter(|id| ids.contains(id)) {
            let days = agentops_graph::age_days(&e.created_at);
            let newest = followed.entry(id).or_insert(f64::MAX);
            *newest = newest.min(days);
        }
    }
    let mut out = std::collections::HashMap::new();
    for s in snippets {
        let u = uses.get(&s.snippet.name);
        let active = |why: String| Lifecycle { state: UseState::Active, why };
        if s.prominence == agentops_graph::NodeProminence::Pinned {
            out.insert(s.snippet.name.clone(), active("pinned".into()));
            continue;
        }
        if let Some(from) = u.and_then(|u| u.installed_from_repo.as_deref()) {
            let state = store.repo_lifecycle(from)?.map(|r| r.state).unwrap_or_default();
            if state == agentops_graph::RepoLifecycle::Active {
                out.insert(s.snippet.name.clone(), active(format!("installed in {from}, an active repo")));
                continue;
            }
        }
        let dated = |what: &'static str, at: Option<&String>| at.map(|t| (what, agentops_graph::age_days(t)));
        let newest = [
            followed.get(&s.id).map(|d| ("followed", *d)),
            u.and_then(|u| dated("saved", u.last_saved_at.as_ref())),
            u.and_then(|u| dated("installed", u.last_installed_at.as_ref())),
            u.and_then(|u| dated("checked", u.last_checked_at.as_ref())),
        ]
        .into_iter()
        .flatten()
        .filter(|(_, days)| *days < f64::MAX)
        .min_by(|a, b| a.1.total_cmp(&b.1));
        let lifecycle = match newest {
            None => active("no use recorded yet".into()),
            Some((what, days)) => {
                let state = if days >= ARCHIVED_DAYS {
                    UseState::Archived
                } else if days >= STALE_DAYS {
                    UseState::Stale
                } else {
                    UseState::Active
                };
                Lifecycle { state, why: format!("last {what} {} day(s) ago", days.floor() as i64) }
            }
        };
        out.insert(s.snippet.name.clone(), lifecycle);
    }
    Ok(out)
}

/// Records an `agentops snippet install` of the live snippet `name`, run
/// in the repo `from_repo` (H8e).
pub fn record_install(store: &dyn agentops_graph::GraphStore, repo: &str, name: &str, from_repo: &str) -> anyhow::Result<String> {
    let stored = live_snippets(store, repo)?.into_iter().find(|s| s.snippet.name == name).ok_or_else(|| anyhow::anyhow!("no snippet named {name:?}"))?;
    store.record_snippet_use(repo, name, agentops_graph::SnippetUseKind::Installed { from_repo })?;
    Ok(format!("Recorded the install of snippet {name} (node {}) from {from_repo}.", stored.id))
}

/// The lowercase words of `text`: split on anything that isn't a letter or
/// a digit, and at camelCase boundaries (`claimHookReply` → claim, hook,
/// reply; `HTTPServer` → http, server; `v2Api` → v2, api).
pub fn words_of(text: &str) -> Vec<String> {
    let mut words = Vec::new();
    for run in text.split(|c: char| !c.is_alphanumeric()).filter(|r| !r.is_empty()) {
        let chars: Vec<char> = run.chars().collect();
        let mut start = 0;
        for i in 1..chars.len() {
            let (prev, cur) = (chars[i - 1], chars[i]);
            let next_lower = chars.get(i + 1).is_some_and(|c| c.is_lowercase());
            if ((prev.is_lowercase() || prev.is_ascii_digit()) && cur.is_uppercase()) || (prev.is_uppercase() && cur.is_uppercase() && next_lower) {
                words.push(chars[start..i].iter().collect::<String>().to_lowercase());
                start = i;
            }
        }
        words.push(chars[start..].iter().collect::<String>().to_lowercase());
    }
    words
}

/// A file's tokens for matching: the words of its repo-relative path and of
/// its symbols' names.
pub fn file_tokens<'a>(path: &str, symbol_names: impl IntoIterator<Item = &'a str>) -> std::collections::HashSet<String> {
    let mut tokens: std::collections::HashSet<String> = words_of(path).into_iter().collect();
    for name in symbol_names {
        tokens.extend(words_of(name));
    }
    tokens
}

/// The snippets whose matching area holds a file with `tokens` (H7b): at
/// least 2 of a snippet's match words, and at least half of them, are among
/// the tokens (exact words: `claims` isn't `claim`). Best first: the share
/// matched, then the count, then the name. A needs-review snippet, or one
/// saved without match words, never matches.
pub fn matching<'a>(snippets: &'a [Stored], tokens: &std::collections::HashSet<String>) -> Vec<(&'a Stored, f64)> {
    let mut found: Vec<(&Stored, usize, f64)> = snippets
        .iter()
        .filter(|s| s.prominence.recallable() && !s.snippet.match_words.is_empty())
        .filter_map(|s| {
            let words = &s.snippet.match_words;
            let hits = words.iter().filter(|w| tokens.contains(w.as_str())).count();
            (hits >= 2 && 2 * hits >= words.len()).then(|| (s, hits, hits as f64 / words.len() as f64))
        })
        .collect();
    found.sort_by(|a, b| b.2.total_cmp(&a.2).then(b.1.cmp(&a.1)).then(a.0.snippet.name.cmp(&b.0.snippet.name)));
    found.into_iter().map(|(s, _, score)| (s, score)).collect()
}

/// The line a file cue shows for a matching snippet, within `room`
/// characters: the description is cut to fit, and `None` when even the
/// name doesn't.
pub fn cue_line(s: &Stored, room: usize) -> Option<String> {
    let line = |description: &str| format!("- [personal snippet] {}: {} (fetch_content path \"personal\" id {})", s.snippet.name, description, s.id);
    let full = line(&s.snippet.description);
    if full.chars().count() <= room {
        return Some(full);
    }
    let fixed = line("").chars().count() + 1;
    let keep = room.checked_sub(fixed)?;
    (keep >= 10).then(|| line(&format!("{}…", s.snippet.description.chars().take(keep).collect::<String>())))
}

/// One line per live snippet: name, version, description, check state and
/// lineage.
pub fn list_text(snippets: &[Stored], lifecycles: &std::collections::HashMap<String, Lifecycle>) -> String {
    if snippets.is_empty() {
        return "No snippets yet. Draft one from review_repo's candidates and save it with save_snippet.".to_string();
    }
    let mut out = format!("{} snippet(s):\n", snippets.len());
    for s in snippets {
        let l = &s.snippet.lineage;
        let mut state = match (&s.prominence, &s.curation_reason) {
            (agentops_graph::NodeProminence::NeedsReview, reason) => format!(" [needs review: {}]", reason.as_deref().unwrap_or("")),
            _ => String::new(),
        };
        if let Some(l) = lifecycles.get(&s.snippet.name) {
            let word = match l.state {
                UseState::Active => "active",
                UseState::Stale => "stale",
                UseState::Archived => "archived, not offered by work-time recall",
            };
            state.push_str(&format!(" [{word}: {}]", l.why));
        }
        out.push_str(&format!("- {} v{} (node {}): {}{state}. From {} {} at {}, {}.\n", s.snippet.name, l.version, s.id, s.snippet.description, l.repo, l.symbol, &l.commit[..l.commit.len().min(12)], l.project_type));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snippet() -> Snippet {
        Snippet {
            name: "atomic-claim".to_string(),
            description: "Claim a queued row with one UPDATE … WHERE status = 'queued'".to_string(),
            body: "## What it does\nClaims a row.\n\n## Inputs\nA table.\n\n## Minimal example\n```sql\nUPDATE jobs SET status = 'running' WHERE id = ? AND status = 'queued';\n```\n\n## Variants\nRETURNING.\n\n## When not to use it\nMulti-row claims.".to_string(),
            files: vec![
                SnippetFile { path: "scripts/check".to_string(), content: "#!/bin/sh\nsqlite3 :memory: < references/claim.sql\n".to_string(), exec: true },
                SnippetFile { path: "references/claim.sql".to_string(), content: "-- a fence inside: ```\nSELECT 1;\n".to_string(), exec: false },
            ],
            lineage: Lineage { version: 2, repo: "o--job-hunter--t".to_string(), commit: "abc123".to_string(), project_type: "Rust, Node.js".to_string(), path: "backend/src/db.rs".to_string(), symbol: "apply_to_application".to_string() },
            match_words: vec!["claim".into(), "queued".into(), "status".into()],
        }
    }

    #[test]
    fn a_snippet_round_trips_through_its_stored_form() {
        let s = snippet();
        assert!(lint(&s).is_empty(), "{:?}", lint(&s));
        let stored = s.to_note_body();
        // Storage trims the body and may append a tags marker.
        let content = format!("{}\n\n<!-- agentops:tags snippet -->", stored.trim());
        assert_eq!(Snippet::from_note(&s.title(), &content), Some(s));
    }

    #[test]
    fn a_marker_inside_a_fence_is_content() {
        let mut s = snippet();
        s.body = s.body.replace("Claims a row.", "Claims a row.\n```\n<!-- agentops:snippet-file \"scripts/x\" exec -->\n```");
        s.files[1].content = "<!-- agentops:snippet-file \"assets/y\" -->\n````\n".to_string();
        let parsed = Snippet::from_note(&s.title(), &s.to_note_body()).unwrap();
        assert_eq!(parsed.files.len(), 2);
        assert_eq!(parsed.files[1].content, s.files[1].content);
        assert!(parsed.body.contains("snippet-file \"scripts/x\""));
    }

    #[test]
    fn unknown_lineage_keys_are_ignored() {
        let (l, words) = parse_lineage("version=3 glob=\"*.rs\" repo=\"r\" commit=\"c\" match=\"claim,status,row\"");
        assert_eq!((l.version, l.repo.as_str(), l.commit.as_str()), (3, "r", "c"));
        assert_eq!(words, ["claim", "status", "row"]);
        // A marker from before match words had none.
        assert!(parse_lineage("version=1 repo=\"r\"").1.is_empty());
    }

    #[test]
    fn lint_rejects_each_rule() {
        let cases: Vec<(&str, Box<dyn Fn(&mut Snippet)>)> = vec![
            ("must be 1-64", Box::new(|s: &mut Snippet| s.name = "Atomic_Claim".into())),
            ("must be 1-64", Box::new(|s: &mut Snippet| s.name = "a".repeat(65))),
            ("\"anthropic\" or \"claude\"", Box::new(|s: &mut Snippet| s.name = "claude-helper".into())),
            ("agentops skill's name", Box::new(|s: &mut Snippet| s.name = "plan".into())),
            ("description is empty", Box::new(|s: &mut Snippet| s.description = " ".into())),
            ("over 1024", Box::new(|s: &mut Snippet| s.description = "x".repeat(1025))),
            ("one line", Box::new(|s: &mut Snippet| s.description = "a\nb".into())),
            ("XML tags", Box::new(|s: &mut Snippet| s.description = "use <b>this</b>".into())),
            ("$ARGUMENTS", Box::new(|s: &mut Snippet| s.description = "run with $ARGUMENTS".into())),
            ("missing section \"## Variants\"", Box::new(|s: &mut Snippet| s.body = s.body.replace("## Variants", "## Other"))),
            ("out of order", Box::new(|s: &mut Snippet| s.body = format!("## When not to use it\nx\n\n{}", s.body.replace("## When not to use it\nMulti-row claims.", "")))),
            ("has no code block", Box::new(|s: &mut Snippet| s.body = s.body.replace("```sql", "").replace("```", ""))),
            ("can't contain agentops markers", Box::new(|s: &mut Snippet| s.body.push_str("\n<!-- agentops:snippet x -->"))),
            ("must be a relative path", Box::new(|s: &mut Snippet| s.files[1].path = "../etc/passwd".into())),
            ("must be a relative path", Box::new(|s: &mut Snippet| s.files[1].path = "src/lib.rs".into())),
            ("must be a relative path", Box::new(|s: &mut Snippet| s.files[1].path = "/abs/scripts/x".into())),
            ("appears twice", Box::new(|s: &mut Snippet| s.files[1].path = "scripts/check".into())),
            ("may be executable", Box::new(|s: &mut Snippet| s.files[1].exec = true)),
            ("missing scripts/check", Box::new(|s: &mut Snippet| { s.files.remove(0); })),
            ("must be executable", Box::new(|s: &mut Snippet| s.files[0].exec = false)),
            ("isn't text", Box::new(|s: &mut Snippet| s.files[1].content = "a\0b".into())),
            ("files hold over", Box::new(|s: &mut Snippet| s.files[1].content = "x".repeat(MAX_FILES_BYTES + 1))),
            ("give 3-8, not 2", Box::new(|s: &mut Snippet| s.match_words.truncate(2))),
            ("give 3-8, not 0", Box::new(|s: &mut Snippet| s.match_words.clear())),
            ("give 3-8, not 9", Box::new(|s: &mut Snippet| s.match_words = (0..9).map(|i| format!("word{i}")).collect())),
            ("3+ lowercase", Box::new(|s: &mut Snippet| s.match_words[0] = "Claim".into())),
            ("3+ lowercase", Box::new(|s: &mut Snippet| s.match_words[0] = "ab".into())),
            ("in nearly every path", Box::new(|s: &mut Snippet| s.match_words[0] = "src".into())),
            ("appears twice", Box::new(|s: &mut Snippet| s.match_words[1] = "claim".into())),
        ];
        for (expected, mutate) in cases {
            let mut s = snippet();
            mutate(&mut s);
            let problems = lint(&s);
            assert!(problems.iter().any(|p| p.contains(expected)), "expected {expected:?} in {problems:?}");
        }
    }

    #[test]
    fn the_shipped_skills_pass_the_frontmatter_rules_and_are_reserved() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../prompts/skills");
        let mut names = Vec::new();
        for entry in std::fs::read_dir(&dir).unwrap() {
            let path = entry.unwrap().path();
            let md = std::fs::read_to_string(&path).unwrap();
            let (name, description) = skill_frontmatter(&md).unwrap_or_else(|| panic!("{} has no frontmatter", path.display()));
            assert_eq!(Some(name.as_str()), path.file_stem().and_then(|s| s.to_str()), "{}", path.display());
            // Reserved names are rejected for snippets; the shipped skills own them.
            let problems: Vec<String> = lint_frontmatter(&name, &description).into_iter().filter(|p| !p.contains("agentops skill's name")).collect();
            assert!(problems.is_empty(), "{}: {problems:?}", path.display());
            names.push(name);
        }
        names.sort();
        assert_eq!(names, RESERVED_NAMES.to_vec(), "RESERVED_NAMES must list every shipped skill");
    }

    /// A git checkout with one committed Rust file whose symbol `claim` is
    /// in the checkout's own graph.
    fn source_repo() -> (tempfile::TempDir, String) {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"src\"\n").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/db.rs"), "pub fn claim() {}\n").unwrap();
        let git = |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(root).args(args).output().unwrap().status.success(), "git {args:?}");
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-m", "init"]);
        let store = crate::store::open_store(root).unwrap();
        let repo = crate::scan::repo_name(root);
        let node = agentops_graph::NewNode { kind: agentops_graph::NodeKind::Symbol, repo: repo.clone(), path: Some("src/db.rs".into()), name: Some("claim".into()), container: None, start_line: Some(1), end_line: Some(1), content: Some("pub fn claim() {}".into()) };
        store.add_node(node).unwrap();
        (dir, repo)
    }

    fn saved(personal: &std::path::Path, notes: &std::path::Path, s: Snippet) -> anyhow::Result<(i64, Snippet)> {
        save(personal, notes, s, false)
    }

    #[test]
    fn a_saved_snippet_records_its_lineage_and_a_new_save_supersedes_it() {
        let (src, repo) = source_repo();
        let store = crate::store::open_store(src.path()).unwrap();
        let lineage = lineage_for(store.as_ref(), &repo, src.path(), "claim", "src/db.rs").unwrap();
        let head = std::process::Command::new("git").arg("-C").arg(src.path()).args(["rev-parse", "HEAD"]).output().unwrap();
        assert_eq!(lineage.commit, String::from_utf8_lossy(&head.stdout).trim());
        assert_eq!((lineage.repo.as_str(), lineage.path.as_str(), lineage.symbol.as_str(), lineage.project_type.as_str()), (repo.as_str(), "src/db.rs", "claim", "Rust"));

        let personal = tempfile::tempdir().unwrap();
        let notes = tempfile::tempdir().unwrap();
        // A progress word in the description must not hide the snippet.
        let mut s = snippet();
        s.description = "Implemented atomic claim of a queued row, shipped and complete".into();
        s.lineage = lineage.clone();
        let (first, v1) = saved(personal.path(), notes.path(), s.clone()).unwrap();
        assert_eq!(v1.lineage.version, 1);
        let pstore = crate::store::open_store(personal.path()).unwrap();
        let prepo = crate::scan::repo_name(personal.path());
        let node = pstore.get_node(&prepo, first).unwrap().unwrap();
        assert_eq!((node.kind, node.memory_class), (agentops_graph::NodeKind::Note, agentops_graph::MemoryClass::Durable));
        let live = live_snippets(pstore.as_ref(), &prepo).unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].snippet.lineage, Lineage { version: 1, ..lineage.clone() });

        // Same title: updated in place. New title: a new note, the old one superseded.
        let (same, v2) = saved(personal.path(), notes.path(), s.clone()).unwrap();
        assert_eq!((same, v2.lineage.version), (first, 2));
        s.description = "Claim one queued row atomically".into();
        let (second, v3) = saved(personal.path(), notes.path(), s).unwrap();
        assert_ne!(second, first);
        let live = live_snippets(pstore.as_ref(), &prepo).unwrap();
        assert_eq!((live.len(), live[0].id, v3.lineage.version), (1, second, 3));
    }

    #[test]
    fn lineage_records_the_source_files_own_package() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("backend/src")).unwrap();
        std::fs::write(root.join("backend/Cargo.toml"), "[package]\nname = \"b\"\n").unwrap();
        std::fs::write(root.join("backend/src/main.rs"), "fn apply() {}\n").unwrap();
        let git = |args: &[&str]| assert!(std::process::Command::new("git").arg("-C").arg(root).args(args).output().unwrap().status.success(), "git {args:?}");
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["-c", "user.email=t@t", "-c", "user.name=t", "commit", "-q", "-m", "init"]);
        let store = crate::store::open_store(root).unwrap();
        let repo = crate::scan::repo_name(root);
        store.add_node(agentops_graph::NewNode { kind: agentops_graph::NodeKind::Symbol, repo: repo.clone(), path: Some("backend/src/main.rs".into()), name: Some("apply".into()), container: None, start_line: Some(1), end_line: Some(1), content: None }).unwrap();
        let lineage = lineage_for(store.as_ref(), &repo, root, "apply", "backend/src/main.rs").unwrap();
        assert_eq!(lineage.project_type, "Rust", "no root manifest: the file's own package");
    }

    #[test]
    fn lineage_refuses_what_it_cant_record() {
        let (src, repo) = source_repo();
        let store = crate::store::open_store(src.path()).unwrap();
        let err = |r: anyhow::Result<Lineage>| format!("{:#}", r.unwrap_err());
        assert!(err(lineage_for(store.as_ref(), &repo, src.path(), "claim", "../outside.rs")).contains("isn't in repo"));
        assert!(err(lineage_for(store.as_ref(), &repo, src.path(), "missing", "src/db.rs")).contains("no symbol"));
        assert!(err(lineage_for(store.as_ref(), "personal--u1", src.path(), "claim", "src/db.rs")).contains("personal repo"));
        assert!(err(lineage_for(store.as_ref(), &repo, &src.path().join("nope"), "claim", "src/db.rs")).contains("no checkout"));
        std::fs::remove_dir_all(src.path().join(".git")).unwrap();
        assert!(err(lineage_for(store.as_ref(), &repo, src.path(), "claim", "src/db.rs")).contains("isn't a git checkout"));
    }

    #[test]
    fn save_refuses_an_invalid_a_redacted_or_a_colliding_snippet() {
        let personal = tempfile::tempdir().unwrap();
        let notes = tempfile::tempdir().unwrap();
        let mut missing = snippet();
        missing.body = missing.body.replace("## Inputs", "## Other");
        assert!(format!("{:#}", saved(personal.path(), notes.path(), missing).unwrap_err()).contains("missing section \"## Inputs\""));

        let mut secret = snippet();
        secret.files[0].content = "#!/bin/sh\napi_key = \"fixture_value_0123456789\"\n".into();
        assert!(format!("{:#}", saved(personal.path(), notes.path(), secret).unwrap_err()).contains("would be redacted"));

        saved(personal.path(), notes.path(), snippet()).unwrap();
        let mut other = snippet();
        other.name = "atomic".into();
        other.description = "claim: Claim a queued row with one UPDATE … WHERE status = 'queued'".into();
        assert!(format!("{:#}", saved(personal.path(), notes.path(), other).unwrap_err()).contains("already uses the file name"));
    }

    #[test]
    fn a_failed_check_takes_the_snippet_out_of_recall_and_only_a_pass_brings_it_back() {
        use agentops_graph::NodeProminence;
        let personal = tempfile::tempdir().unwrap();
        let notes = tempfile::tempdir().unwrap();
        let (id, _) = saved(personal.path(), notes.path(), snippet()).unwrap();
        let store = crate::store::open_store(personal.path()).unwrap();
        let repo = crate::scan::repo_name(personal.path());
        let recalled = || agentops_retrieval::recall_lexical_with(store.as_ref(), &repo, "atomic claim queued row", 5, &Default::default(), None).unwrap().iter().any(|(p, _)| p.node_id == id);
        assert!(recalled());

        record_check(store.as_ref(), &repo, "atomic-claim", false, "\n  FAIL: sqlite3 not found\nmore").unwrap();
        let node = store.get_node(&repo, id).unwrap().unwrap();
        assert_eq!(node.prominence, NodeProminence::NeedsReview);
        assert_eq!(node.curation_reason.as_deref(), Some("snippet check failed: FAIL: sqlite3 not found"));
        assert!(!recalled());

        record_check(store.as_ref(), &repo, "atomic-claim", true, "").unwrap();
        assert_eq!(store.get_node(&repo, id).unwrap().unwrap().prominence, NodeProminence::Full);
        assert!(recalled());

        // A needs-review someone else set stays.
        store.set_curation(&repo, id, NodeProminence::NeedsReview, Some("unsure it's still right")).unwrap();
        record_check(store.as_ref(), &repo, "atomic-claim", true, "").unwrap();
        assert_eq!(store.get_node(&repo, id).unwrap().unwrap().prominence, NodeProminence::NeedsReview);
        assert!(record_check(store.as_ref(), &repo, "nope", true, "").is_err());
    }

    #[test]
    fn the_snippet_tools_stay_in_personal_memories() {
        use crate::tools::{call_tool, AccessMode};
        let (src, _) = source_repo();
        let path = src.path().display().to_string();
        let args = serde_json::json!({ "path": path, "file": "src/db.rs", "symbol": "claim", "name": "atomic-claim", "description": "d", "body": "b", "files": [] });
        let local = call_tool(AccessMode::Full, "save_snippet", &args).unwrap();
        assert!(local.is_error && format!("{local:?}").contains("hosted server"), "{local:?}");
        assert!(call_tool(AccessMode::Advisor, "save_snippet", &args).unwrap().is_error);
        assert!(call_tool(AccessMode::Advisor, "record_snippet_check", &serde_json::json!({ "path": path, "name": "x", "passed": true })).unwrap().is_error);
        let listed = call_tool(AccessMode::Advisor, "list_snippets", &serde_json::json!({ "path": path })).unwrap();
        assert!(listed.is_error && format!("{listed:?}").contains("hosted server"), "{listed:?}");
    }

    fn stored(name: &str, words: &[&str]) -> Stored {
        let mut s = snippet();
        s.name = name.into();
        s.match_words = words.iter().map(|w| w.to_string()).collect();
        Stored { id: 7, snippet: s, prominence: agentops_graph::NodeProminence::Full, curation_reason: None }
    }

    #[test]
    fn file_words_split_paths_snake_and_camel_case() {
        assert_eq!(words_of("agentops-graph-pg/src/lib.rs"), ["agentops", "graph", "pg", "src", "lib", "rs"]);
        assert_eq!(words_of("claim_hook_reply claimHookReply HTTPServer v2Api"), ["claim", "hook", "reply", "claim", "hook", "reply", "http", "server", "v2", "api"]);
        let tokens = file_tokens("src/jobs.rs", ["claim_next_job", "JobStatus"]);
        assert!(["src", "jobs", "rs", "claim", "next", "job", "status"].iter().all(|w| tokens.contains(*w)), "{tokens:?}");
    }

    #[test]
    fn a_file_matches_with_at_least_two_words_and_at_least_half() {
        let tokens = file_tokens("src/jobs.rs", ["claim_next_job", "update_status"]);
        let snippets = vec![
            stored("half", &["claim", "status", "queued", "worker"]),
            stored("below-half", &["claim", "status", "queued", "worker", "atomic"]),
            stored("one-word", &["claim", "queued", "worker"]),
            stored("all", &["claim", "status", "job"]),
            stored("none", &[]),
        ];
        let found: Vec<(&str, f64)> = matching(&snippets, &tokens).into_iter().map(|(s, score)| (s.snippet.name.as_str(), score)).collect();
        assert_eq!(found, vec![("all", 1.0), ("half", 0.5)]);
        // Exact words only.
        assert!(matching(&snippets[3..4], &file_tokens("src/x.rs", ["claims_statuses_jobs"])).is_empty());
        let mut review = stored("all", &["claim", "status", "job"]);
        review.prominence = agentops_graph::NodeProminence::NeedsReview;
        assert!(matching(std::slice::from_ref(&review), &tokens).is_empty(), "a needs-review snippet never matches");
    }

    #[test]
    fn the_cue_line_fits_its_room() {
        let s = stored("sql-atomic-claim", &["claim", "status", "queued"]);
        let full = cue_line(&s, 800).unwrap();
        assert!(full.starts_with("- [personal snippet] sql-atomic-claim: Claim a queued row") && full.ends_with("(fetch_content path \"personal\" id 7)"), "{full}");
        let cut = cue_line(&s, 100).unwrap();
        assert!(cut.chars().count() <= 100 && cut.contains('…'), "{cut}");
        assert_eq!(cue_line(&s, 40), None);
    }

    #[test]
    fn save_snippet_requires_match_words() {
        let def = crate::tools::list_tools(crate::tools::AccessMode::Full).into_iter().find(|t| t.name == "save_snippet").unwrap();
        assert!(def.input_schema["required"].as_array().unwrap().iter().any(|v| v == "match_words"));
    }

    #[test]
    fn skill_md_quotes_the_description() {
        let s = snippet();
        let md = s.skill_md();
        assert_eq!(skill_frontmatter(&md), Some((s.name.clone(), s.description.clone())));
        assert!(md.contains("description: \"Claim a queued row"));
    }

    /// Exactly `n` days before now. A fixed time of day ("12:00:00") made
    /// "100 days ago" read as 99 whenever the tests ran before noon UTC.
    fn days_ago(n: i64) -> String {
        let t = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs() as i64 - n * 86_400;
        let s = t.rem_euclid(86_400);
        format!("{} {:02}:{:02}:{:02}", agentops_graph::civil_date(t.div_euclid(86_400)), s / 3600, s % 3600 / 60, s % 60)
    }

    fn stored_at(id: i64, name: &str) -> Stored {
        let mut s = snippet();
        s.name = name.into();
        Stored { id, snippet: s, prominence: agentops_graph::NodeProminence::Full, curation_reason: None }
    }

    /// H8e: the state follows the newest use; pins and installs in an
    /// active repo are exempt; nothing recorded, or a date that doesn't
    /// parse, never archives.
    #[test]
    fn a_snippets_state_follows_its_newest_use_and_its_exemptions() {
        use agentops_graph::{GraphStore, SnippetUse};
        let store = agentops_graph::SqliteGraphStore::open_in_memory().unwrap();
        let p = "personal--u1";
        let put = |name: &str, u: SnippetUse| store.restore_snippet_use(p, &SnippetUse { name: name.into(), ..u }).unwrap();
        put("fresh", SnippetUse { last_saved_at: Some(days_ago(3)), ..Default::default() });
        put("stale", SnippetUse { last_saved_at: Some(days_ago(40)), ..Default::default() });
        put("old", SnippetUse { last_saved_at: Some(days_ago(100)), ..Default::default() });
        put("old-but-checked", SnippetUse { last_saved_at: Some(days_ago(200)), last_checked_at: Some(days_ago(1)), ..Default::default() });
        put("old-but-followed", SnippetUse { last_saved_at: Some(days_ago(200)), ..Default::default() });
        put("pinned", SnippetUse { last_saved_at: Some(days_ago(200)), ..Default::default() });
        put("in-active-repo", SnippetUse { last_installed_at: Some(days_ago(200)), installed_from_repo: Some("job-hunter".into()), ..Default::default() });
        put("in-sunset-repo", SnippetUse { last_installed_at: Some(days_ago(200)), installed_from_repo: Some("old-client".into()), ..Default::default() });
        put("bad-date", SnippetUse { last_saved_at: Some("not a date".into()), ..Default::default() });
        store.set_repo_lifecycle("old-client", agentops_graph::RepoLifecycle::Sunset, None).unwrap();
        store.record_session_event(p, "s", "fetch_content", "id 4", Some(4), crate::hooks::MEMORY_FOLLOWED).unwrap();

        let names = ["fresh", "stale", "old", "old-but-checked", "old-but-followed", "pinned", "in-active-repo", "in-sunset-repo", "bad-date", "never-used"];
        let mut snippets: Vec<Stored> = names.iter().enumerate().map(|(i, n)| stored_at(i as i64, n)).collect();
        snippets[5].prominence = agentops_graph::NodeProminence::Pinned;
        let states = lifecycles(&store, p, &snippets).unwrap();
        let state = |n: &str| states[n].state;
        assert_eq!(state("fresh"), UseState::Active);
        assert_eq!(state("stale"), UseState::Stale);
        assert_eq!(state("old"), UseState::Archived);
        assert_eq!(states["old"].why, "last saved 100 day(s) ago");
        assert_eq!(state("old-but-checked"), UseState::Active, "any use brings it back");
        assert_eq!(state("old-but-followed"), UseState::Active, "a follow of its note (id 4, its index below) is use");
        assert_eq!(states["old-but-followed"].why, "last followed 0 day(s) ago");
        assert_eq!(state("pinned"), UseState::Active);
        assert_eq!(state("in-active-repo"), UseState::Active, "a repo with no lifecycle row is active");
        assert_eq!(state("in-sunset-repo"), UseState::Archived, "the exemption ends with the repo");
        assert_eq!(state("bad-date"), UseState::Active, "an unparseable date is skipped, not read as old");
        assert_eq!(states["never-used"].why, "no use recorded yet");
        assert!(list_text(&snippets[2..3], &states).contains("[archived, not offered by work-time recall: last saved 100 day(s) ago]"));
    }

    /// A check is use whether it passes or fails; an install names its repo.
    #[test]
    fn a_check_and_an_install_are_recorded_as_use() {
        use agentops_graph::GraphStore;
        let store = agentops_graph::SqliteGraphStore::open_in_memory().unwrap();
        let s = snippet();
        agentops_graph::upsert_node(&store, agentops_graph::NewNode { kind: agentops_graph::NodeKind::Note, repo: "personal--u1".into(), path: Some("vault:a.md".into()), name: Some(s.title()), container: None, start_line: None, end_line: None, content: Some(s.to_note_body()) }).unwrap();
        record_check(&store, "personal--u1", &s.name, false, "boom").unwrap();
        assert!(store.snippet_uses("personal--u1").unwrap()[0].last_checked_at.is_some(), "a failed check is use");
        record_install(&store, "personal--u1", &s.name, "job-hunter").unwrap();
        let u = store.snippet_uses("personal--u1").unwrap().remove(0);
        assert_eq!((u.last_installed_at.is_some(), u.installed_from_repo.as_deref()), (true, Some("job-hunter")));
        assert!(record_install(&store, "personal--u1", "nope", "job-hunter").is_err(), "an unknown snippet is refused");
    }
}
