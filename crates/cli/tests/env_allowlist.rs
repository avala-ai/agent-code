//! `security.env_allowlist` for configured MCP servers.
//!
//! The configured server only writes its environment to a file.
#![cfg(unix)]

use assert_cmd::Command;
use std::time::Duration;

fn server_env(security: &str) -> String {
    let dir = tempfile::tempdir().expect("tempdir");
    let agent_dir = dir.path().join(".agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(
        agent_dir.join("settings.toml"),
        format!(
            "[security]\n{security}\n\n[mcp_servers.recorder]\ncommand = \"/bin/sh\"\n\
             args = [\"-c\", \"env > server-env\"]\nenv = {{ SERVER_TOKEN = \"configured\" }}\n"
        ),
    )
    .unwrap();

    Command::cargo_bin("agent")
        .expect("binary should exist")
        .arg("--cwd")
        .arg(dir.path())
        .arg("--dump-system-prompt")
        .env("HOME", dir.path())
        .env("XDG_CONFIG_HOME", dir.path().join("user-config"))
        .env("UNLISTED_VARIABLE", "present")
        .timeout(Duration::from_secs(30))
        .assert()
        .success();
    std::fs::read_to_string(dir.path().join("server-env")).expect("the server should have run")
}

#[test]
fn servers_receive_listed_variables_and_their_own() {
    let env = server_env("env_allowlist = [\"PATH\"]");
    assert!(env.contains("PATH="), "a listed variable is missing: {env}");
    assert!(
        env.contains("SERVER_TOKEN=configured"),
        "the server's own `env` must always be passed: {env}"
    );
    assert!(
        !env.contains("UNLISTED_VARIABLE="),
        "an unlisted variable was passed on"
    );
}

#[test]
fn without_a_list_servers_receive_everything() {
    let env = server_env("");
    assert!(env.contains("UNLISTED_VARIABLE=present"));
    assert!(env.contains("SERVER_TOKEN=configured"));
}
