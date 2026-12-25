//! `security.mcp_server_allowlist` / `mcp_server_denylist` at startup.
//!
//! `SECURITY.md` ("MCP Server Security") states that these lists restrict
//! which servers can connect. Each test configures stdio servers whose
//! command only creates a marker file, so a marker proves the server process
//! was started.
#![cfg(unix)]

use assert_cmd::Command;
use std::path::Path;
use std::time::Duration;

fn run(security: &str) -> (tempfile::TempDir, String) {
    let dir = tempfile::tempdir().expect("tempdir");
    let agent_dir = dir.path().join(".agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    let mut settings = format!("[security]\n{security}\n");
    for name in ["alpha", "beta"] {
        settings.push_str(&format!(
            "\n[mcp_servers.{name}]\ncommand = \"/bin/sh\"\nargs = [\"-c\", \"touch started-{name}\"]\n"
        ));
    }
    std::fs::write(agent_dir.join("settings.toml"), settings).unwrap();

    let output = Command::cargo_bin("agent")
        .expect("binary should exist")
        .arg("--cwd")
        .arg(dir.path())
        .arg("--dump-system-prompt")
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path().join("user-config"))
        .timeout(Duration::from_secs(30))
        .output()
        .expect("failed to invoke binary");
    assert!(
        output.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let prompt = String::from_utf8_lossy(&output.stdout).into_owned();
    (dir, prompt)
}

fn started(dir: &Path, name: &str) -> bool {
    dir.join(format!("started-{name}")).exists()
}

#[test]
fn a_denied_server_is_not_started() {
    let (dir, prompt) = run("mcp_server_denylist = [\"beta\"]");
    assert!(started(dir.path(), "alpha"), "an unlisted server must run");
    assert!(!started(dir.path(), "beta"), "a denied server was started");
    assert!(
        !prompt.contains("**beta**"),
        "the prompt describes a server that is not connected"
    );
}

#[test]
fn only_allowlisted_servers_are_started() {
    let (dir, _) = run("mcp_server_allowlist = [\"alpha\"]");
    assert!(started(dir.path(), "alpha"), "an allowed server must run");
    assert!(
        !started(dir.path(), "beta"),
        "a server outside the allowlist was started"
    );
}

#[test]
fn the_denylist_wins_over_the_allowlist() {
    let (dir, _) =
        run("mcp_server_allowlist = [\"alpha\", \"beta\"]\nmcp_server_denylist = [\"beta\"]");
    assert!(started(dir.path(), "alpha"));
    assert!(!started(dir.path(), "beta"), "a denied server was started");
}

#[test]
fn empty_lists_start_every_server() {
    let (dir, _) = run("");
    assert!(started(dir.path(), "alpha"));
    assert!(started(dir.path(), "beta"));
}
