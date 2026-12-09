//! `agentops statusline` runs after every assistant message in every
//! directory Claude Code is opened in, so it must never create a graph or
//! reach for the configured Postgres the way `open_store` does.

use std::io::Write;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn statusline_creates_nothing_and_ignores_the_database_url() {
    let dir = tempfile::tempdir().unwrap();
    let started = Instant::now();
    let mut child = Command::new(env!("CARGO_BIN_EXE_agentops"))
        .arg("statusline")
        .current_dir(dir.path())
        // Unroutable: connecting would hang far past the bound below.
        .env("AGENTOPS_DATABASE_URL", "postgres://u:p@10.255.255.1:5432/db?connect_timeout=10")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let payload = format!(r#"{{"session_id":"s","workspace":{{"current_dir":"{0}","project_dir":"{0}"}}}}"#, dir.path().display());
    child.stdin.take().unwrap().write_all(payload.as_bytes()).unwrap();
    let out = child.wait_with_output().unwrap();

    assert!(out.status.success());
    assert!(out.stdout.is_empty(), "{}", String::from_utf8_lossy(&out.stdout));
    assert!(!dir.path().join(".context").exists());
    assert!(started.elapsed() < Duration::from_secs(5), "took {:?}", started.elapsed());
}
