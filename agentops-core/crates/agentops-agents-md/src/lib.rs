//! Generates a spec-compliant `AGENTS.md` — the vendor-neutral, open
//! standard read by 20+ coding agents. Deliberately plain Markdown: no
//! `@include` directives (a Claude-Code-specific mechanism other agents
//! don't resolve).
//!
//! Emits a structured `NOTES_PATH` marker — the confirmed missing link in
//! `main`'s design: the installed prompt pack's write-back instructions
//! already expected `AGENTS.md` to declare where new notes go, but this
//! generator never wrote it, so read (ingestion) and write (agent-authored
//! notes) never actually agreed on a location. The caller resolves the
//! path (via `agentops_notes::resolve_notes_path`, so this crate doesn't
//! need a dependency on `agentops-notes` just to emit a string) and passes
//! it in through `GenerateOptions`.

use std::path::Path;

/// Best-effort stack detection (package.json/pyproject.toml/go.mod/
/// Cargo.toml/pubspec.yaml/*.tf).
pub fn detect_stack(root: &Path) -> String {
    if let Ok(pkg) = std::fs::read_to_string(root.join("package.json")) {
        let framework = ["next", "nuxt", "remix", "react", "vue", "svelte", "express", "fastify", "nestjs", "react-native"].iter().find(|f| pkg.contains(&format!("\"{f}\""))).copied();
        return match framework {
            Some(f) => format!("Node.js, TypeScript/JavaScript ({f})"),
            None => "Node.js, TypeScript/JavaScript".to_string(),
        };
    }

    if let Ok(pyproject) = std::fs::read_to_string(root.join("pyproject.toml")) {
        let framework = ["fastapi", "django", "flask", "dbt", "airflow"].iter().find(|f| pyproject.to_lowercase().contains(*f)).copied();
        return match framework {
            Some(f) => format!("Python ({f})"),
            None => "Python".to_string(),
        };
    }
    if root.join("requirements.txt").exists() || root.join("setup.py").exists() {
        return "Python".to_string();
    }

    if root.join("go.mod").exists() {
        return "Go".to_string();
    }
    if root.join("Cargo.toml").exists() {
        return "Rust".to_string();
    }
    if root.join("pubspec.yaml").exists() {
        return "Flutter, Dart".to_string();
    }
    if has_extension(root, "tf") {
        return "Terraform".to_string();
    }

    "Unknown".to_string()
}

/// Folders a subfolder scan never treats as a project.
const NOT_PROJECTS: [&str; 5] = ["node_modules", "target", "vendor", "docs", "examples"];

/// The stack of the nearest directory from `start` up to `root` (both
/// included) that has one: a monorepo's file belongs to its own package.
/// "Unknown" when none does, or `start` isn't under `root`.
pub fn detect_stack_near(root: &Path, start: &Path) -> String {
    let mut dir = Some(start);
    while let Some(d) = dir.filter(|d| d.starts_with(root)) {
        let stack = detect_stack(d);
        if stack != "Unknown" {
            return stack;
        }
        dir = d.parent();
    }
    "Unknown".to_string()
}

/// `detect_stack` for a whole repo: the root's stack, or, with no manifest
/// at the root, each immediate subfolder's that has one, by folder name,
/// as `backend: Rust; web: Node.js, TypeScript/JavaScript`. Hidden folders
/// and `NOT_PROJECTS` are skipped. "Unknown" when nothing is found.
pub fn detect_stacks(root: &Path) -> String {
    let stack = detect_stack(root);
    if stack != "Unknown" {
        return stack;
    }
    let mut dirs: Vec<std::path::PathBuf> = std::fs::read_dir(root).into_iter().flatten().flatten().map(|e| e.path()).filter(|p| p.is_dir()).collect();
    dirs.sort();
    let found: Vec<String> = dirs
        .iter()
        .filter_map(|d| {
            let name = d.file_name()?.to_str()?;
            if name.starts_with('.') || NOT_PROJECTS.contains(&name) {
                return None;
            }
            let stack = detect_stack(d);
            (stack != "Unknown").then(|| format!("{name}: {stack}"))
        })
        .collect();
    if found.is_empty() { stack } else { found.join("; ") }
}

fn has_extension(root: &Path, ext: &str) -> bool {
    std::fs::read_dir(root).into_iter().flatten().flatten().any(|e| e.path().extension().and_then(|e| e.to_str()) == Some(ext))
}

fn build_test_commands(stack: &str) -> (&'static str, &'static str) {
    if stack.starts_with("Node.js") {
        ("npm install", "npm test")
    } else if stack.starts_with("Python") {
        ("pip install -r requirements.txt", "pytest")
    } else if stack == "Go" {
        ("go build ./...", "go test ./...")
    } else if stack == "Rust" {
        ("cargo build", "cargo test")
    } else if stack == "Flutter, Dart" {
        ("flutter pub get", "flutter test")
    } else {
        ("<none detected>", "<none detected>")
    }
}

/// Options controlling optional sections.
#[derive(Default)]
pub struct GenerateOptions {
    pub claude_code_installed: bool,
    pub repo_map_path: Option<String>,
    /// The resolved notes location (see `agentops_notes::resolve_notes_path`)
    /// — emitted verbatim as a `NOTES_PATH:` marker so the installed
    /// write-back prompt instructions can read it dynamically instead of
    /// assuming a hardcoded path.
    pub notes_path: Option<String>,
}

/// Generates AGENTS.md content for the repo at `root`.
pub fn generate(root: &Path, opts: &GenerateOptions) -> String {
    let stack = detect_stack(root);
    let (build_cmd, test_cmd) = build_test_commands(&stack);
    let repo_name = root.file_name().and_then(|n| n.to_str()).unwrap_or("this project");

    let mut out = String::new();
    out.push_str(&format!("# {repo_name}\n\n"));
    out.push_str("## Overview\n\n");
    out.push_str(&format!("Stack: {stack} (auto-detected — correct this if wrong).\n\n"));

    out.push_str("## Build & test commands\n\n");
    out.push_str(&format!("```\n{build_cmd}\n{test_cmd}\n```\n\n"));

    out.push_str("## Code style\n\n");
    out.push_str("Follow existing conventions in the codebase. No project-specific style guide detected yet.\n\n");
    out.push_str(
        "Before writing new code, check in order: does this need to exist at all? Is it \
         already in this codebase? Does the standard library cover it? Does a native platform \
         feature? Does an already-installed dependency? Is a one-line change enough? Only write \
         more than the minimum that works once all of those are ruled out.\n\n",
    );

    out.push_str("## Testing\n\n");
    out.push_str("Run the test command above before considering a change complete.\n\n");

    out.push_str("## Security\n\n");
    out.push_str(
        "Source content referenced by this project's context files has passed through a \
         secret-redaction gate (see SECURITY.md) — credential-shaped strings are replaced \
         with `[REDACTED:<rule>]` markers, not included verbatim.\n\n",
    );

    if let Some(notes_path) = &opts.notes_path {
        out.push_str("## Notes & Knowledge\n\n");
        out.push_str(&format!(
            "NOTES_PATH: {notes_path}\n\n\
             Before researching a bug, symbol, or design decision from scratch, check this \
             project's own recorded knowledge first — via MCP tools like `list_gotchas`, \
             `get_symbol`, and `related_context` if available, or by reading the Markdown files \
             directly at the path above otherwise. A past fix or decision recorded here answers \
             the question faster than rediscovering it through general code search. Scope the \
             check to the specific symbols, files, or libraries the current task touches, not \
             just a generic glance at what's recorded — do this even when the task looks simple \
             or unrelated to past work.\n\n\
             New gotchas, decisions, and other project knowledge learned while working here \
             should be recorded at the path above. First check whether `.context/agentops-remote.json` \
             exists in this repo: if it does, this repo is connected to a real AgentOps server and \
             the `add_note`/`ingest_notes` MCP tool is always reachable and always the correct way to \
             record a note — never write a Markdown file directly in that case, even if the MCP tool \
             isn't available to whatever agent/subagent is doing the recording (escalate to one that \
             has it, don't fall back to a file write). Only when `.context/agentops-remote.json` is \
             absent — no remote connection exists at all — should a new note be written as a Markdown \
             file with `title`/`type`/`tags` frontmatter directly in that folder. This applies whether \
             or not the folder already has anything in it.\n\n"
        ));
    }

    out.push_str("## Commit / PR guidelines\n\n");
    out.push_str("No project-specific convention detected yet — follow the existing commit history's style.\n\n");
    out.push_str("Do not include a `Co-Authored-By` trailer (or similar AI-attribution trailer) in commit messages.\n\n");

    out.push_str("## Deployment\n\n");
    out.push_str("No deployment process detected yet.\n\n");

    if let Some(repo_map) = &opts.repo_map_path {
        out.push_str("## Repository map\n\n");
        out.push_str(&format!("See [{repo_map}]({repo_map}) for a ranked overview of this codebase's structure.\n\n"));
    }

    if opts.claude_code_installed {
        out.push_str("## Claude Code\n\n");
        out.push_str(
            "This project has the Claude Code prompt pack installed — a set of skills, \
             invokable via `/session` (check recorded knowledge before starting), `/plan` \
             (design with reuse checked first), `/audit-plan` (fact-check a plan before \
             implementing it), `/ponytail-audit` (fact-check code just written), `/save-note` \
             (record a finding), or `/wrap` (end-of-session notes sweep + audit) — or invoked \
             automatically whenever one is relevant, without typing anything. Other connected \
             tools (Cursor, etc.) get the same skills too.\n\n",
        );
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn a_repo_without_a_root_manifest_lists_its_subfolders_stacks_in_order() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        assert_eq!(detect_stacks(root), "Unknown", "empty");
        for (sub, file, text) in [("web", "package.json", "{}"), ("backend", "Cargo.toml", "[package]"), ("docs", "package.json", "{}"), (".tools", "go.mod", "module x"), ("deep/inner", "go.mod", "module y")] {
            fs::create_dir_all(root.join(sub)).unwrap();
            fs::write(root.join(sub).join(file), text).unwrap();
        }
        assert_eq!(detect_stacks(root), "backend: Rust; web: Node.js, TypeScript/JavaScript", "sorted; docs, hidden and two-level folders skipped");
        assert_eq!(detect_stack(root), "Unknown", "detect_stack itself is unchanged");
        fs::write(root.join("Cargo.toml"), "[workspace]").unwrap();
        assert_eq!(detect_stacks(root), "Rust", "a root manifest still wins");
    }

    #[test]
    fn a_files_stack_is_its_nearest_packages() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::create_dir_all(root.join("backend/src/db")).unwrap();
        fs::write(root.join("backend/Cargo.toml"), "[package]").unwrap();
        assert_eq!(detect_stack_near(root, &root.join("backend/src/db")), "Rust");
        assert_eq!(detect_stack_near(root, &root.join("backend")), "Rust");
        fs::create_dir_all(root.join("scripts")).unwrap();
        assert_eq!(detect_stack_near(root, &root.join("scripts")), "Unknown", "nothing up to the root");
        fs::write(root.join("package.json"), "{}").unwrap();
        assert_eq!(detect_stack_near(root, &root.join("scripts")), "Node.js, TypeScript/JavaScript", "the root counts");
        assert_eq!(detect_stack_near(&root.join("backend"), root), "Unknown", "a start outside the root");
    }

    #[test]
    fn detects_nextjs_stack_from_package_json() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("package.json"), r#"{"dependencies": {"next": "16.0.0"}}"#).unwrap();

        let content = generate(dir.path(), &GenerateOptions::default());
        assert!(content.contains("Node.js, TypeScript/JavaScript (next)"));
        assert!(content.contains("npm install"));
    }

    #[test]
    fn detects_fastapi_stack_from_pyproject() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("pyproject.toml"), "[project]\ndependencies = [\"fastapi\"]\n").unwrap();

        let content = generate(dir.path(), &GenerateOptions::default());
        assert!(content.contains("Python (fastapi)"));
        assert!(content.contains("pytest"));
    }

    #[test]
    fn falls_back_to_unknown_stack() {
        let dir = tempfile::tempdir().unwrap();
        let content = generate(dir.path(), &GenerateOptions::default());
        assert!(content.contains("Stack: Unknown"));
    }

    #[test]
    fn does_not_reference_claude_slash_commands_unless_opted_in() {
        let dir = tempfile::tempdir().unwrap();
        let content = generate(dir.path(), &GenerateOptions::default());
        assert!(!content.contains("/session"));

        let opts = GenerateOptions { claude_code_installed: true, ..Default::default() };
        let content_with_claude = generate(dir.path(), &opts);
        assert!(content_with_claude.contains("/session"));
    }

    #[test]
    fn never_emits_include_directives() {
        let dir = tempfile::tempdir().unwrap();
        let content = generate(dir.path(), &GenerateOptions::default());
        assert!(!content.contains("@include"), "AGENTS.md must be vendor-neutral, no Claude-specific includes");
    }

    /// The actual point of this pass: confirms the missing link from
    /// `main`'s design is closed — a resolved notes path is now really
    /// emitted into the generated file.
    #[test]
    fn emits_notes_path_when_given_one_and_omits_the_section_otherwise() {
        let dir = tempfile::tempdir().unwrap();

        let without = generate(dir.path(), &GenerateOptions::default());
        assert!(!without.contains("NOTES_PATH"));

        let opts = GenerateOptions { notes_path: Some("/repo/.agentops/notes".to_string()), ..Default::default() };
        let with = generate(dir.path(), &opts);
        assert!(with.contains("NOTES_PATH: /repo/.agentops/notes"));
        assert!(with.contains("add_note"));
    }

    /// Confirms the fix for a real recurring bug: earlier wording said
    /// "via `add_note` if available, or a Markdown file... otherwise",
    /// which repeatedly led agents (especially subagents with no way to
    /// judge "availability" themselves) to write local Markdown files in
    /// repos that were actually connected to a real remote AgentOps
    /// server, where `add_note` was always reachable. The instruction must
    /// name the actual, checkable signal -- the `.context/agentops-remote.json`
    /// marker -- instead of the vague, agent-judgment-dependent "if
    /// available".
    #[test]
    fn write_back_instructions_key_off_the_remote_marker_not_vague_availability() {
        let dir = tempfile::tempdir().unwrap();
        let opts = GenerateOptions { notes_path: Some("/repo/.agentops/notes".to_string()), ..Default::default() };
        let content = generate(dir.path(), &opts);
        assert!(content.contains(".context/agentops-remote.json"), "must name the concrete, checkable remote-connection signal");
        assert!(!content.contains("add_note` MCP tool if available"), "must not reintroduce the vague 'if available' phrasing that caused the bug");
    }

    /// Phase 6b, Extension 3 (corrected design): AgentOps doesn't create
    /// git commits itself, so trailer hygiene has to be an instruction the
    /// coding agent reading this file follows — not a git-rewrite step
    /// AgentOps would have to own.
    #[test]
    fn commit_guidelines_instruct_against_a_co_authored_by_trailer() {
        let dir = tempfile::tempdir().unwrap();
        let content = generate(dir.path(), &GenerateOptions::default());
        assert!(content.contains("Co-Authored-By"), "must instruct coding agents not to add this trailer");
    }

    /// Ponytail-style decision ladder (github.com/DietrichGebert/ponytail):
    /// reuse/stdlib/platform/dependency checks before writing new code, in
    /// the file's existing plain-declarative tone rather than a new format.
    #[test]
    fn code_style_instructs_checking_for_reuse_before_writing_new_code() {
        let dir = tempfile::tempdir().unwrap();
        let content = generate(dir.path(), &GenerateOptions::default());
        assert!(content.contains("already in this codebase"), "must instruct agents to check for existing reuse before writing new code");
    }

    /// Knowledge-check ordering should point agents at AgentOps' own MCP
    /// read tools before general code search -- otherwise "record notes
    /// here" never translates into "check notes here first".
    #[test]
    fn notes_section_prioritizes_checking_existing_knowledge_before_researching() {
        let dir = tempfile::tempdir().unwrap();
        let opts = GenerateOptions { notes_path: Some("/repo/.agentops/notes".to_string()), ..Default::default() };
        let content = generate(dir.path(), &opts);
        assert!(content.contains("Before researching a bug"), "must instruct checking existing notes before re-researching from scratch");
        assert!(content.contains("list_gotchas"), "should name the actual MCP read tools to check first");
        assert!(content.contains("Scope the check to the specific symbols"), "must instruct task-scoped checking, not just a generic glance");
    }
}
