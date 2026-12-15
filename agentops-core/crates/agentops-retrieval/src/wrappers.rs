//! Programs that run another command after their own options (`sudo -u
//! root rm …`), shared by the approval gate (ADR 0059) and work recall's
//! command cues, so both see the same program behind a wrapper.

/// How a wrapper finds the command it runs, once its options are skipped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// The next word is the command.
    Plain,
    /// A duration comes first: `timeout 5 cmd`.
    DurationFirst,
    /// A lock file comes first: `flock /tmp/l cmd`, or a `-c` string.
    FileFirst,
    /// The next word is the program: `busybox rm …`.
    Applet,
    /// The command is a string run by a shell: `su -c '…'`, `watch cmd …`.
    ShellString,
}

/// Each wrapper, the options that take a value (attached or as the next
/// word), and how it runs its command. `env -S` runs a shell-like string;
/// `flock -c` runs a shell string.
pub const WRAPPERS: &[(&str, &[&str], Kind)] = &[
    ("command", &[], Kind::Plain),
    ("builtin", &[], Kind::Plain),
    ("exec", &["-a"], Kind::Plain),
    ("env", &["-u", "--unset", "-C", "--chdir"], Kind::Plain),
    ("nohup", &[], Kind::Plain),
    ("time", &[], Kind::Plain),
    ("sudo", &["-u", "--user", "-g", "--group", "-p", "--prompt", "-C", "--close-from", "-D", "--chdir", "-h", "--host", "-r", "--role", "-t", "--type", "-U", "--other-user"], Kind::Plain),
    ("doas", &["-u", "-C"], Kind::Plain),
    ("nice", &["-n", "--adjustment"], Kind::Plain),
    ("xargs", &["-I", "-n", "-P", "-L", "-s", "-d", "-E", "-a", "--replace", "--max-args", "--max-procs", "--max-lines", "--max-chars", "--delimiter", "--eof", "--arg-file"], Kind::Plain),
    ("parallel", &["-j", "-S", "--jobs", "--sshlogin"], Kind::Plain),
    ("stdbuf", &["-i", "-o", "-e", "--input", "--output", "--error"], Kind::Plain),
    ("caffeinate", &["-t", "-w"], Kind::Plain),
    ("setsid", &[], Kind::Plain),
    ("ionice", &["-c", "-n", "-p", "--class", "--classdata", "--pid"], Kind::Plain),
    ("timeout", &["-s", "-k", "--signal", "--kill-after"], Kind::DurationFirst),
    ("gtimeout", &["-s", "-k", "--signal", "--kill-after"], Kind::DurationFirst),
    ("flock", &["-w", "-E", "--timeout", "--wait", "--conflict-exit-code"], Kind::FileFirst),
    ("busybox", &[], Kind::Applet),
    ("su", &["-s", "--shell", "-g", "--group", "-G", "--supp-group"], Kind::ShellString),
    ("watch", &["-n", "--interval", "-q", "--equexit"], Kind::ShellString),
];

/// ssh options that take the next word as their value, so the host and
/// the remote command are found after them.
pub const SSH_VALUE_OPTIONS: &[&str] = &["-p", "-i", "-l", "-o", "-F", "-J", "-L", "-R", "-D", "-b", "-c", "-e", "-m", "-O", "-Q", "-S", "-w", "-W", "-E", "-B", "-I"];

/// Replaces leading wrappers in `words` (the program first, as typed) with
/// the command they run, repeatedly. A wrapper that runs a shell string
/// (`su -c`, `flock -c`, `env -S`, `watch`) becomes `sh -c '<string>'`, so
/// a caller that parses `sh -c` judges the string. A wrapper with nothing
/// after it stays. Leading `VAR=value` words are dropped.
pub fn unwrap(words: &mut Vec<String>) {
    for _ in 0..8 {
        while words.first().is_some_and(|w| is_assignment(w)) {
            words.remove(0);
        }
        let Some(first) = words.first() else {
            return;
        };
        let base = first.rsplit('/').next().unwrap_or(first).to_lowercase();
        let Some(&(_, values, kind)) = WRAPPERS.iter().find(|(name, _, _)| *name == base) else {
            return;
        };
        let args = &words[1..];
        if let Some(script) = shell_string(&base, values, args) {
            *words = vec!["sh".to_string(), "-c".to_string(), script];
            continue;
        }
        let mut i = skip_options(&base, values, args);
        match kind {
            Kind::DurationFirst | Kind::FileFirst => i += 1,
            // `su user`, with no `-c`, starts a login shell: nothing to judge.
            Kind::ShellString => return,
            Kind::Plain | Kind::Applet => {}
        }
        if i >= args.len() {
            return;
        }
        words.drain(..=i);
    }
}

/// `A=1`: an environment assignment, not a program.
fn is_assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| !name.is_empty() && !name.starts_with('-') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'))
}

/// The index in `args` of the first word after the wrapper's options.
fn skip_options(base: &str, values: &[&str], args: &[String]) -> usize {
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        if a == "--" {
            return i + 1;
        }
        if base == "env" && is_assignment(a) {
            i += 1;
        } else if values.contains(&a) {
            i += 2;
        } else if a.starts_with('-') && a.len() > 1 {
            // A flag, or an option with its value attached (`-c3`, `--user=root`).
            i += 1;
        } else {
            break;
        }
    }
    i
}

/// The shell string a wrapper runs, if it runs one: `su`/`flock`'s
/// `-c`/`--command` wherever it sits, `env`'s `-S`/`--split-string`, or
/// `watch`'s remaining words joined by spaces (as watch joins them).
fn shell_string(base: &str, values: &[&str], args: &[String]) -> Option<String> {
    let flagged = |short: &str, long: &str| {
        args.iter().enumerate().find_map(|(i, a)| {
            if a == short || a == long {
                args.get(i + 1).cloned()
            } else {
                a.strip_prefix(&format!("{long}=")).map(String::from)
            }
        })
    };
    match base {
        "su" | "flock" => flagged("-c", "--command"),
        "env" => flagged("-S", "--split-string"),
        "watch" => {
            let i = skip_options(base, values, args);
            (i < args.len()).then(|| args[i..].join(" "))
        }
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unwrapped(command: &str) -> Vec<String> {
        let mut words: Vec<String> = command.split_whitespace().map(String::from).collect();
        unwrap(&mut words);
        words
    }

    #[test]
    fn each_kind_unwraps_to_the_command_it_runs() {
        for (command, program) in [
            ("sudo -u root rm -rf x", "rm"),
            ("sudo --user root rm -rf x", "rm"),
            ("sudo --user=root rm -rf x", "rm"),
            ("doas rm -rf x", "rm"),
            ("env -u HOME rm -rf x", "rm"),
            ("env -C dir rm -rf x", "rm"),
            ("env -i A=1 rm -rf x", "rm"),
            ("A=1 B=2 rm -rf x", "rm"),
            ("exec -a foo rm -rf x", "rm"),
            ("nohup cargo run", "cargo"),
            ("time cargo test", "cargo"),
            ("xargs -n 1 rm -rf", "rm"),
            ("xargs -I {} rm {}", "rm"),
            ("setsid rm -rf x", "rm"),
            ("ionice -c3 rm -rf x", "rm"),
            ("ionice -c 3 rm -rf x", "rm"),
            ("timeout 5 rm -rf x", "rm"),
            ("gtimeout -s KILL 5 rm -rf x", "rm"),
            ("flock /tmp/l rm -rf x", "rm"),
            ("flock -w 5 /tmp/l rm -rf x", "rm"),
            ("busybox rm -rf x", "rm"),
            ("sudo -u root env A=1 timeout 5 rm -rf x", "rm"),
            ("stdbuf -oL cargo test", "cargo"),
        ] {
            assert_eq!(unwrapped(command).first().map(String::as_str), Some(program), "{command}");
        }
    }

    #[test]
    fn shell_string_wrappers_become_sh_c() {
        let sh = |s: &str| vec!["sh".to_string(), "-c".to_string(), s.to_string()];
        let words = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for (input, script) in [
            (words(&["su", "-c", "rm -rf x"]), "rm -rf x"),
            (words(&["su", "root", "-c", "kill 1"]), "kill 1"),
            (words(&["su", "-c", "rm -rf x", "root"]), "rm -rf x"),
            (words(&["su", "-l", "-s", "/bin/sh", "root", "--command=kill 1"]), "kill 1"),
            (words(&["flock", "/tmp/l", "-c", "rm -rf x"]), "rm -rf x"),
            (words(&["flock", "-c", "rm -rf x", "/tmp/l"]), "rm -rf x"),
            (words(&["env", "-S", "rm -rf x"]), "rm -rf x"),
            (words(&["watch", "-n1", "kill", "1"]), "kill 1"),
            (words(&["watch", "-n", "1", "kill", "1"]), "kill 1"),
            (words(&["watch", "-d", "rm", "-rf", "x"]), "rm -rf x"),
        ] {
            let mut w = input.clone();
            unwrap(&mut w);
            assert_eq!(w, sh(script), "{input:?}");
        }
    }

    #[test]
    fn a_wrapper_with_nothing_to_run_stays() {
        assert_eq!(unwrapped("su root"), vec!["su", "root"]);
        assert_eq!(unwrapped("env"), vec!["env"]);
        assert_eq!(unwrapped("sudo -u root"), vec!["sudo", "-u", "root"]);
        assert_eq!(unwrapped("cargo test"), vec!["cargo", "test"]);
    }
}
