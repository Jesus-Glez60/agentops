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
    /// The command's own source text, as typed.
    pub raw: String,
    /// The program, after wrappers (`env`, `sudo`, `xargs`, …) are unwrapped,
    /// with quotes removed and static escapes decoded. Case is kept.
    pub name: String,
    pub args: Vec<String>,
    /// The name or an argument holds an expansion (`$X`, `${…}`, `$(…)`),
    /// so its value isn't known before it runs.
    pub dynamic_name: bool,
    pub dynamic_args: bool,
    /// Its input is a heredoc or herestring (`python <<EOF`).
    pub stdin_fed: bool,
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
}

/// Programs that run the command after their own options.
const WRAPPERS: &[&str] = &["command", "builtin", "exec", "env", "nohup", "time", "timeout", "sudo", "nice", "xargs", "parallel", "stdbuf", "caffeinate"];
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
    visit(root, source, depth, false, out);
}

fn text<'a>(node: Node, source: &'a str) -> &'a str {
    node.utf8_text(source.as_bytes()).unwrap_or("")
}

fn visit(node: Node, source: &str, depth: usize, stdin_fed: bool, out: &mut Shape) {
    match node.kind() {
        "command_substitution" | "process_substitution" => out.substitution = true,
        "heredoc_redirect" | "herestring_redirect" => out.heredoc = true,
        "file_redirect" => file_redirect(node, source, out),
        "redirected_statement" => {
            // A heredoc or herestring feeds the statement's command.
            let mut cursor = node.walk();
            let fed = node.children(&mut cursor).any(|c| matches!(c.kind(), "heredoc_redirect" | "herestring_redirect"));
            let mut cursor = node.walk();
            for child in node.children(&mut cursor) {
                visit(child, source, depth, stdin_fed || fed, out);
            }
            return;
        }
        "command" => command(node, source, depth, stdin_fed, out),
        "declaration_command" | "unset_command" => {
            // `export X=$(…)`: the builtin itself, plus whatever its values run.
            let words: Vec<String> = text(node, source).split_whitespace().map(String::from).collect();
            if let Some((name, args)) = words.split_first() {
                out.commands.push(Cmd { raw: text(node, source).to_string(), name: name.clone(), args: args.to_vec(), dynamic_name: false, dynamic_args: false, stdin_fed });
            }
        }
        _ => {}
    }
    let mut cursor = node.walk();
    for child in node.children(&mut cursor) {
        // A command's own words are decoded by `command`; their
        // substitutions and redirects still need visiting, so recurse.
        visit(child, source, depth, stdin_fed && node.kind() != "command_substitution", out);
    }
}

/// `> target`, `>> target`, `<> target`, `>&target`… A numeric or `-`
/// duplication (`2>&1`, `>&-`) and `/dev/null` write nothing.
fn file_redirect(node: Node, source: &str, out: &mut Shape) {
    let mut cursor = node.walk();
    let operator = node.children(&mut cursor).find(|c| !c.is_named()).map(|c| text(c, source).to_string()).unwrap_or_default();
    let destination = node.child_by_field_name("destination").map(|d| decode(d, source).0).unwrap_or_default();
    let writes = match operator.as_str() {
        ">" | ">>" | "&>" | "&>>" | ">|" | "<>" => true,
        ">&" | "&>|" => !(destination.chars().all(|c| c.is_ascii_digit()) || destination == "-"),
        _ => false,
    };
    if writes && destination != "/dev/null" {
        out.writes.push(destination);
    }
}

fn command(node: Node, source: &str, depth: usize, stdin_fed: bool, out: &mut Shape) {
    let Some(name_node) = node.child_by_field_name("name") else {
        // Only assignments (`X=1`): nothing runs, but their values may.
        return;
    };
    let (mut name, dynamic_name) = decode(name_node, source);
    let mut cursor = node.walk();
    let decoded: Vec<(String, bool)> = node.children_by_field_name("argument", &mut cursor).map(|a| decode(a, source)).collect();
    let dynamic_args = decoded.iter().any(|(_, d)| *d);
    let mut args: Vec<String> = decoded.into_iter().map(|(a, _)| a).collect();
    // zsh's `=rm` runs `rm`.
    if let Some(stripped) = name.strip_prefix('=') {
        name = stripped.to_string();
    }
    unwrap(&mut name, &mut args);
    let raw = text(node, source).to_string();
    let base = name.rsplit('/').next().unwrap_or(&name).to_string();
    // `find -exec cmd … ;` runs `cmd`.
    if base == "find" {
        if let Some(i) = args.iter().position(|a| matches!(a.as_str(), "-exec" | "-execdir" | "-ok" | "-okdir")) {
            let inner: Vec<String> = args[i + 1..].iter().take_while(|a| !matches!(a.as_str(), ";" | "+")).cloned().collect();
            if let Some((n, a)) = inner.split_first() {
                out.commands.push(Cmd { raw: raw.clone(), name: n.clone(), args: a.to_vec(), dynamic_name, dynamic_args, stdin_fed: false });
            }
        }
    }
    // `eval '…'` and `sh -c '…'` run their string as a command: parse it.
    if depth < MAX_DEPTH && !dynamic_args {
        let script = match base.as_str() {
            "eval" => Some(args.join(" ")),
            // `ssh host '<cmd>'` runs `<cmd>` on the other machine: judge it.
            "ssh" => ssh_remote(&args),
            b if SHELLS.contains(&b) => args.iter().position(|a| a == "-c" || (a.starts_with('-') && !a.starts_with("--") && a.ends_with('c'))).and_then(|i| args.get(i + 1)).cloned(),
            _ => None,
        };
        if let Some(script) = script {
            walk_source(&script, depth + 1, out);
        }
    }
    out.commands.push(Cmd { raw, name, args, dynamic_name, dynamic_args, stdin_fed });
}

/// The command `ssh` runs remotely: everything after the host, once its
/// options (and the ones that take a value) are skipped. `None` for a plain
/// login.
fn ssh_remote(args: &[String]) -> Option<String> {
    const TAKES_VALUE: &[&str] = &["-p", "-i", "-l", "-o", "-F", "-J", "-L", "-R", "-D", "-b", "-c", "-e", "-m", "-O", "-Q", "-S", "-w", "-W", "-E", "-B", "-I"];
    let mut i = 0;
    while i < args.len() && args[i].starts_with('-') {
        i += if TAKES_VALUE.contains(&args[i].as_str()) { 2 } else { 1 };
    }
    let rest = args.get(i + 1..)?;
    (!rest.is_empty()).then(|| rest.join(" "))
}

/// Replaces a wrapper (`sudo -u x env A=1 timeout 5 rm -rf y`) with the
/// command it runs, repeatedly. A wrapper with nothing after it stays.
fn unwrap(name: &mut String, args: &mut Vec<String>) {
    for _ in 0..8 {
        let base = name.rsplit('/').next().unwrap_or(name).to_string();
        if !WRAPPERS.contains(&base.as_str()) {
            return;
        }
        // Options that take the next word as their value.
        let takes_value: &[&str] = match base.as_str() {
            "sudo" => &["-u", "-g", "-p", "-C", "-D", "-h", "-r", "-t", "-U"],
            "xargs" => &["-I", "-n", "-P", "-L", "-s", "-d", "-E", "-a"],
            "nice" => &["-n"],
            "timeout" => &["-s", "-k", "--signal", "--kill-after"],
            "parallel" => &["-j", "-S", "--jobs"],
            _ => &[],
        };
        let mut i = 0;
        while i < args.len() {
            let a = &args[i];
            if takes_value.contains(&a.as_str()) {
                i += 2;
            } else if a.starts_with('-') || (base == "env" && a.contains('=')) {
                i += 1;
            } else {
                break;
            }
        }
        // `timeout 5 cmd`: the duration comes first.
        if base == "timeout" && i < args.len() {
            i += 1;
        }
        if i >= args.len() {
            return;
        }
        *name = args[i].clone();
        args.drain(..=i);
    }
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
