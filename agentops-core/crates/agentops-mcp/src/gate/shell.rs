//! A Bash command's shape, from a tree-sitter-bash syntax tree (ADR 0059):
//! every command it runs, wherever it sits (substitutions, subshells,
//! control flow, function bodies, `eval` and `sh -c` strings), what each
//! one's name and arguments are once the shell has removed quotes and
//! escapes, and where it writes. The gate judges this, not the raw text,
//! so quoting tricks can't hide a command. The grammar is compiled into the
//! binary: nothing is loaded at runtime.

use tree_sitter::{Node, Parser};

/// One command the shell will run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cmd {
    /// The program, after wrappers (`env`, `sudo`, `xargs`, …) are unwrapped,
    /// with quotes removed and static escapes decoded. Case is kept.
    pub name: String,
    pub args: Vec<String>,
    /// The name holds an expansion (`$X`, `${…}`, `$(…)`), so the program
    /// isn't known before it runs.
    pub dynamic_name: bool,
    /// Its input is a heredoc or herestring (`python <<EOF`).
    pub stdin_fed: bool,
    /// An earlier command in a pipeline feeds it (`… | psql`).
    pub piped: bool,
}

/// Everything the gate needs to know about a Bash command.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shape {
    pub commands: Vec<Cmd>,
    /// Targets of redirects that write (`>`, `>>`, `&>`, `>|`, `<>`, `>&file`).
    pub writes: Vec<String>,
    /// A command, process or backtick substitution runs somewhere.
    pub substitution: bool,
    /// A heredoc or herestring: kept as a change, as before the tree
    /// (no relaxation in the parser swap).
    pub heredoc: bool,
    /// The grammar found an error or a missing token: the command can't be
    /// judged, so the gate treats it as unknown and changing.
    pub unparsed: bool,
    /// Shell code runs whose source the gate never read: a shell fed by a
    /// pipe or a process substitution (`curl … | sh`, `bash <(curl …)`), a
    /// placeholder `-c` string (`xargs sh -c '{}'`), a program name that is
    /// only an expansion (`$v -rf x`), or nesting past `MAX_DEPTH`.
    pub opaque: bool,
    /// Variables given values (`d=.claude`, `export D=…`), name and decoded
    /// value: a write through `$d` reaches whatever `d` names.
    pub assigned: Vec<(String, String)>,
    /// Files read through `<` (`psql < drop.sql`).
    pub inputs: Vec<String>,
}

/// What feeds a command's standard input.
#[derive(Debug, Clone, Copy, Default)]
struct Feed<'a> {
    /// A heredoc or herestring (`python <<EOF`).
    stdin_fed: bool,
    /// The heredoc's text, when the grammar gives it.
    body: Option<&'a str>,
    /// An earlier command in a pipeline (`… | sh`).
    piped: bool,
}

/// Shells whose `-c` string is parsed as a command too.
const SHELLS: &[&str] = &["sh", "bash", "zsh", "dash", "ksh"];

/// How deep `eval` and `sh -c` strings are followed.
const MAX_DEPTH: usize = 3;

/// The shape of `command`. A parser that can't start (it never should: the
/// grammar is static) yields an unparsed shape, which the gate fails closed on.
pub fn shape(command: &str) -> Shape {
    let mut out = Shape::default();
    walk_source(command, 0, &mut out);
    out
}

fn walk_source(source: &str, depth: usize, out: &mut Shape) {
    let mut parser = Parser::new();
    if parser.set_language(&tree_sitter_bash::LANGUAGE.into()).is_err() {
        out.unparsed = true;
        return;
    }
    let Some(tree) = parser.parse(source, None) else {
        out.unparsed = true;
        return;
    };
    let root = tree.root_node();
    if root.has_error() {
        out.unparsed = true;
    }
    visit(root, source, depth, Feed::default(), out);
}

fn text<'a>(node: Node, source: &'a str) -> &'a str {
    node.utf8_text(source.as_bytes()).unwrap_or("")
}

fn visit<'a>(node: Node, source: &'a str, depth: usize, feed: Feed<'a>, out: &mut Shape) {
    match node.kind() {
        "command_substitution" | "process_substitution" => out.substitution = true,
        "herestring_redirect" => out.heredoc = true,
        "heredoc_redirect" => {
            out.heredoc = true;
            // `cat <<EOF | sh`: the grammar puts the pipe inside the heredoc,
            // so every command in it reads what the heredoc's command wrote.
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                if child.kind() == "pipeline" {
                    let mut inner = child.walk();
                    for stage in child.named_children(&mut inner) {
                        visit(stage, source, depth, Feed { piped: true, ..Feed::default() }, out);
                    }
                } else {
                    visit(child, source, depth, Feed::default(), out);
                }
            }
            return;
        }
        "file_redirect" => file_redirect(node, source, out),
        "variable_assignment" => {
            if let (Some(name), Some(value)) = (node.child_by_field_name("name"), node.child_by_field_name("value")) {
                out.assigned.push((text(name, source).to_string(), decode(value, source).0));
            }
        }
        "pipeline" => {
            // Every stage after the first reads the one before it.
            let mut cursor = node.walk();
            for (i, stage) in node.named_children(&mut cursor).enumerate() {
                visit(stage, source, depth, Feed { piped: feed.piped || i > 0, ..feed }, out);
            }
            return;
        }
        "redirected_statement" => {
            // A heredoc or herestring feeds the statement's body.
            let mut cursor = node.walk();
            let redirect = node.children(&mut cursor).find(|c| matches!(c.kind(), "heredoc_redirect" | "herestring_redirect"));
            let body = redirect.and_then(|r| {
                let mut cursor = r.walk();
                let found = r.named_children(&mut cursor).find(|c| c.kind() == "heredoc_body");
                found.map(|b| text(b, source))
            });
            let fed = Feed { stdin_fed: feed.stdin_fed || redirect.is_some(), body: body.or(feed.body), ..feed };
            let target = node.child_by_field_name("body").map(|b| b.id());
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit(child, source, depth, if Some(child.id()) == target { fed } else { feed }, out);
            }
            return;
        }
        "command" => command(node, source, depth, feed, out),
        "declaration_command" | "unset_command" => {
            // `export X=$(…)`: the builtin itself, plus whatever its values run.
            let words: Vec<String> = text(node, source).split_whitespace().map(String::from).collect();
            if let Some((name, args)) = words.split_first() {
                out.commands.push(Cmd { name: name.clone(), args: args.to_vec(), dynamic_name: false, stdin_fed: feed.stdin_fed, piped: feed.piped });
            }
        }
        _ => {}
    }
    // What a substitution runs isn't fed by the outer command's input.
    let inner = if matches!(node.kind(), "command_substitution" | "process_substitution") { Feed::default() } else { feed };
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        // A command's own words are decoded by `command`; their
        // substitutions and redirects still need visiting, so recurse.
        visit(child, source, depth, inner, out);
    }
}

/// `> target`, `>> target`, `<> target`, `>&target`… A numeric or `-`
/// duplication (`2>&1`, `>&-`) and `/dev/null` write nothing.
fn file_redirect(node: Node, source: &str, out: &mut Shape) {
    let mut cursor = node.walk();
    let operator = node.children(&mut cursor).find(|c| !c.is_named()).map(|c| text(c, source).to_string()).unwrap_or_default();
    let destination = node.child_by_field_name("destination").map(|d| decode(d, source).0).unwrap_or_default();
    // `< /dev/null` reads nothing.
    if operator == "<" && destination != "/dev/null" {
        out.inputs.push(destination.clone());
    }
    let writes = match operator.as_str() {
        ">" | ">>" | "&>" | "&>>" | ">|" | "<>" => true,
        ">&" | "&>|" => !(destination.chars().all(|c| c.is_ascii_digit()) || destination == "-"),
        _ => false,
    };
    if writes && destination != "/dev/null" {
        out.writes.push(destination);
    }
}

fn command(node: Node, source: &str, depth: usize, feed: Feed, out: &mut Shape) {
    let Some(name_node) = node.child_by_field_name("name") else {
        // Only assignments (`X=1`): nothing runs, but their values may.
        return;
    };
    let (mut name, dynamic_name) = decode(name_node, source);
    // zsh's `=rm` runs `rm`.
    if let Some(stripped) = name.strip_prefix('=') {
        name = stripped.to_string();
    }
    let mut cursor = node.walk();
    let args: Vec<(String, bool)> = node.children_by_field_name("argument", &mut cursor).map(|a| decode(a, source)).collect();
    // A herestring hangs off the command itself: `sh <<< "…"`.
    let mut cursor = node.walk();
    let herestring = node.children_by_field_name("redirect", &mut cursor).find(|r| r.kind() == "herestring_redirect").and_then(|r| r.named_child(0)).map(|s| decode(s, source).0);
    let stdin_fed = feed.stdin_fed || herestring.is_some();
    let body = herestring.or_else(|| feed.body.map(String::from));
    let words = std::iter::once((name, dynamic_name)).chain(args).collect();
    push_command(words, stdin_fed, feed.piped, depth, body.as_deref(), out);
}

/// One command's words (each with whether it's only known when it runs),
/// judged the same way wherever they come from: the command itself, or what
/// `find -exec` runs (gotcha 874226). Wrappers (`sudo`, `env -u X`,
/// `su -c '…'` …) give way to what they run, keeping each word's flag, so
/// `sudo $CMD` is still a run-time name; a wrapper that runs a shell string
/// becomes `sh -c`, walked by `nested`.
fn push_command(words: Vec<(String, bool)>, stdin_fed: bool, piped: bool, depth: usize, body: Option<&str>, out: &mut Shape) {
    let original: Vec<String> = words.iter().map(|(w, _)| w.clone()).collect();
    let mut unwrapped = original.clone();
    agentops_retrieval::wrappers::unwrap(&mut unwrapped);
    // `unwrap` drops a prefix, or rewrites to `sh -c '…'`, a name of its own.
    let offset = original.len().checked_sub(unwrapped.len()).filter(|&o| original[o..] == unwrapped[..]);
    let flagged: Vec<(String, bool)> = match offset {
        Some(o) => words[o..].to_vec(),
        None => unwrapped.iter().map(|w| (w.clone(), false)).collect(),
    };
    let Some(((name, dynamic_name), args)) = flagged.split_first() else {
        return;
    };
    let (name, dynamic_name) = (name.clone(), *dynamic_name);
    let base = name.rsplit('/').next().unwrap_or(&name).to_string();
    // A name that is only an expansion (`$v`, `$(…)`) runs a program nobody
    // can name ahead; `$DIR/run.sh` is a script file.
    if dynamic_name && !name.contains('/') {
        out.opaque = true;
    }
    // `find -exec cmd … ;` runs `cmd`, judged like any command.
    if base == "find" {
        if let Some(i) = args.iter().position(|(a, _)| matches!(a.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir")) {
            let inner: Vec<(String, bool)> = args[i + 1..].iter().take_while(|(a, _)| !matches!(a.as_str(), ";" | "+")).cloned().collect();
            push_command(inner, false, false, depth, None, out);
        }
    }
    let args: Vec<String> = args.iter().map(|(a, _)| a.clone()).collect();
    nested(&base, &args, depth, piped, body, out);
    out.commands.push(Cmd { name, args, dynamic_name, stdin_fed, piped });
}

/// Shell code a command runs from somewhere other than its own words: an
/// `eval` or `-c` string, an ssh or `kubectl exec` remote command, a heredoc
/// or herestring fed to a shell. Parsed when the gate can read it (an
/// expansion inside stays as text: `rm -rf $DIR` is still `rm -rf`), opaque
/// when it can't.
fn nested(base: &str, args: &[String], depth: usize, piped: bool, body: Option<&str>, out: &mut Shape) {
    let shell = SHELLS.contains(&base);
    let short = |a: &String, letter: char| a.starts_with('-') && !a.starts_with("--") && a.contains(letter);
    // `-c`, alone or in a cluster (`bash -ce '…'`).
    let dash_c = if shell { args.iter().position(|a| a == "-c" || short(a, 'c')) } else { None };
    let script = match base {
        "eval" => Some(args.join(" ")),
        // `ssh host '<cmd>'` runs `<cmd>` on the other machine: judge it.
        "ssh" => ssh_remote(args),
        "kubectl" if args.iter().any(|a| a == "exec") => args.iter().position(|a| a == "--").map(|i| args[i + 1..].join(" ")).filter(|s| !s.is_empty()),
        _ => dash_c.and_then(|i| args.get(i + 1)).cloned(),
    };
    // A shell reading its script from stdin: `-s`, or no script file named.
    // `-o`/`+o` take an option name, not a file.
    let mut file = false;
    let mut skip = false;
    for a in args {
        if std::mem::take(&mut skip) {
            continue;
        }
        if a == "-o" || a == "+o" {
            skip = true;
        } else if !a.starts_with(['-', '+']) {
            file = true;
            break;
        }
    }
    let reads_stdin = shell && dash_c.is_none() && (args.iter().any(|a| short(a, 's')) || !file);
    // `ssh h bash -s <<EOF`: the remote shell reads the heredoc.
    let remote_shell = base == "ssh" && script.as_deref().and_then(|s| s.split_whitespace().next()).is_some_and(|w| SHELLS.contains(&w.rsplit('/').next().unwrap_or(w)));
    let substituted = (shell || matches!(base, "source" | ".")) && args.iter().any(|a| a.starts_with("<("));
    let placeholder = dash_c.and_then(|i| args.get(i + 1)).is_some_and(|s| {
        let s = s.trim();
        !s.contains(char::is_whitespace) && s.starts_with(['{', '%', '$'])
    });
    if substituted || placeholder || (piped && (reads_stdin || remote_shell || (matches!(base, "source" | ".") && args.iter().any(|a| a == "/dev/stdin")))) {
        out.opaque = true;
    }
    let fed = body.filter(|_| (reads_stdin || remote_shell) && !piped).map(String::from);
    for s in [script, fed].into_iter().flatten() {
        if depth < MAX_DEPTH {
            walk_source(&s, depth + 1, out);
        } else if !s.trim().is_empty() {
            out.opaque = true;
        }
    }
}

/// The command `ssh` runs remotely: everything after the host, once its
/// options (and the ones that take a value) are skipped. `None` for a plain
/// login.
fn ssh_remote(args: &[String]) -> Option<String> {
    let mut i = 0;
    while i < args.len() && args[i].starts_with('-') {
        i += if agentops_retrieval::wrappers::SSH_VALUE_OPTIONS.contains(&args[i].as_str()) { 2 } else { 1 };
    }
    let rest = args.get(i + 1..)?;
    (!rest.is_empty()).then(|| rest.join(" "))
}


/// A word's value once the shell has removed quotes and escapes, and
/// whether part of it is only known when it runs.
fn decode(node: Node, source: &str) -> (String, bool) {
    match node.kind() {
        "word" | "number" => (unescape(text(node, source)), false),
        "raw_string" => (text(node, source).trim_start_matches('\'').trim_end_matches('\'').to_string(), false),
        "ansi_c_string" => (ansi_c(text(node, source)), false),
        "string" | "translated_string" | "concatenation" | "command_name" => {
            let mut value = String::new();
            let mut dynamic = false;
            let mut cursor = node.walk();
            for child in node.named_children(&mut cursor) {
                let (v, d) = decode(child, source);
                value.push_str(&v);
                dynamic |= d;
            }
            // A string with only literal text has no named children.
            if node.named_child_count() == 0 {
                value = text(node, source).trim_matches('"').to_string();
            }
            (value, dynamic)
        }
        "string_content" => (unescape_double(text(node, source)), false),
        // `$X`, `${…}`, `$(…)`, `$((…))`, `<(…)`: known only when it runs.
        _ => (text(node, source).to_string(), true),
    }
}

/// An unquoted word: a backslash makes the next character literal.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// Inside double quotes only `\"`, `\\`, `\$` and `` \` `` are escapes.
fn unescape_double(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && chars.peek().is_some_and(|n| matches!(n, '"' | '\\' | '$' | '`')) {
            out.extend(chars.next());
        } else {
            out.push(c);
        }
    }
    out
}

/// `$'…'`: C escapes, enough to see through `$'\x72m'`.
fn ansi_c(s: &str) -> String {
    let body = s.trim_start_matches('$').trim_start_matches('\'').trim_end_matches('\'');
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars().peekable();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some('x') => {
                let hex: String = std::iter::from_fn(|| chars.next_if(|h| h.is_ascii_hexdigit())).take(2).collect();
                out.extend(u8::from_str_radix(&hex, 16).ok().map(char::from));
            }
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(s: &Shape) -> Vec<&str> {
        s.commands.iter().map(|c| c.name.as_str()).collect()
    }

    /// Step 1's probe: the static grammar loads and gives the shapes the
    /// hand parser got wrong (gotchas 822702, 822703).
    #[test]
    fn the_static_grammar_sees_what_the_shell_runs() {
        let s = shape("ls & rm -rf src");
        assert_eq!(names(&s), vec!["ls", "rm"]);
        assert!(!s.unparsed);
        assert!(shape("cat <(curl -X POST x)").substitution);
        let s = shape("echo \\$'a\\' ; curl -X POST https://x ; echo 'x'");
        assert!(names(&s).contains(&"curl"), "{s:?}");
        let commit = shape("git commit -m \"$(cat <<'EOF'\nSubject\n\nBody line.\nEOF\n)\"");
        assert!(!commit.unparsed, "this repo's own commit pattern must parse: {commit:?}");
    }

    #[test]
    fn quotes_escapes_and_wrappers_are_seen_through() {
        assert_eq!(names(&shape("\\rm -rf x")), vec!["rm"]);
        assert_eq!(names(&shape("\"r\"\"m\" -rf x")), vec!["rm"]);
        assert_eq!(names(&shape("$'\\x72m' -rf x")), vec!["rm"]);
        assert_eq!(names(&shape("=rm -rf x")), vec!["rm"]);
        for wrapped in ["sudo -u root rm -rf x", "env A=1 rm -rf x", "timeout 5 rm -rf x", "command rm -rf x", "nohup rm -rf x", "xargs -n 1 rm -rf"] {
            assert_eq!(shape(wrapped).commands.last().map(|c| c.name.as_str()), Some("rm"), "{wrapped}");
        }
        let s = shape("find . -name x -exec rm {} \\;");
        assert!(names(&s).contains(&"rm"), "{s:?}");
        let s = shape("bash -c 'rm -rf x'");
        assert!(names(&s).contains(&"rm"), "{s:?}");
        let s = shape("ssh -p 22 host 'docker rm x; journalctl -u y'");
        assert!(names(&s).contains(&"docker") && names(&s).contains(&"journalctl"), "{s:?}");
        let s = shape("eval 'rm -rf x'");
        assert!(names(&s).contains(&"rm"), "{s:?}");
        let s = shape("f(){ rm -rf x; }; f");
        assert!(names(&s).contains(&"rm"), "{s:?}");
        let s = shape("(cd x && rm -rf y)");
        assert!(names(&s).contains(&"rm"), "{s:?}");
        let s = shape("x=$(curl -X POST y)");
        assert!(s.substitution && names(&s).contains(&"curl"), "{s:?}");
        assert!(shape("$CMD x").commands[0].dynamic_name);
    }

    #[test]
    fn redirects_that_write_are_told_from_those_that_dont() {
        assert_eq!(shape("ls > out.txt").writes, vec!["out.txt"]);
        assert_eq!(shape("ls >> out.txt 2>&1").writes, vec!["out.txt"]);
        // The grammar has no `<>`: the parse fails, so the gate fails closed.
        assert!(shape("exec 3<> f").unparsed);
        assert_eq!(shape("ls >&f").writes, vec!["f"]);
        assert!(shape("ls 2>&1 >/dev/null").writes.is_empty());
        assert!(shape("ls >&2").writes.is_empty());
        assert!(shape("grep '>' f").writes.is_empty());
        assert!(shape("python <<EOF\nprint(1)\nEOF").commands[0].stdin_fed);
        assert!(shape("echo 'unbalanced").unparsed);
    }
}

/// Parse cost, measured by hand (`cargo test --release -- --ignored
/// parse_cost --nocapture`), never asserted in CI. ADR 0059 records it.
#[cfg(test)]
#[test]
#[ignore]
fn parse_cost() {
    let command = "sudo -u root env A=1 timeout 5 rm -rf build && git -C . diff --stat > /tmp/x";
    let start = std::time::Instant::now();
    for _ in 0..10_000 {
        std::hint::black_box(shape(command));
    }
    eprintln!("shape(): {:?} per call", start.elapsed() / 10_000);
}

