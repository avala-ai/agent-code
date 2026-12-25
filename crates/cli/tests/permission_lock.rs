//! `security.disable_bypass_permissions` applies to the command line.
//!
//! `SECURITY.md` ("The `--dangerously-skip-permissions` Flag") states that
//! with the setting on, the flag is rejected with an error. These tests boot
//! the binary in each start mode and assert that contract, plus its
//! complement: a stricter `--permission-mode` is still accepted.

use assert_cmd::Command;
use std::path::Path;
use std::time::Duration;

const LOCK_ERROR: &str = "security.disable_bypass_permissions";

fn project(settings: &str) -> tempfile::TempDir {
    let dir = tempfile::tempdir().expect("tempdir");
    let agent_dir = dir.path().join(".agent");
    std::fs::create_dir_all(&agent_dir).unwrap();
    std::fs::write(agent_dir.join("settings.toml"), settings).unwrap();
    dir
}

fn locked(default_mode: &str) -> tempfile::TempDir {
    project(&format!(
        "[permissions]\ndefault_mode = \"{default_mode}\"\n\n\
         [security]\ndisable_bypass_permissions = true\n"
    ))
}

/// The binary, pointed at `project` and at an empty user config, with an
/// endpoint nothing listens on so no start mode can reach a network.
fn agent(project: &Path) -> Command {
    let mut cmd = Command::cargo_bin("agent").expect("binary should exist");
    cmd.arg("--cwd")
        .arg(project)
        .args(["--api-base-url", "http://127.0.0.1:9", "--api-key", "test"])
        .env("HOME", project)
        .env("XDG_CONFIG_HOME", project.join("user-config"))
        .env_remove("AGENT_CODE_SUBAGENT")
        .env_remove("AGENT_CODE_AUTH_MODE")
        .timeout(Duration::from_secs(30));
    cmd
}

fn assert_refused(mut cmd: Command, flag: &str) {
    let output = cmd.output().expect("failed to invoke binary");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(
        output.status.code(),
        Some(1),
        "a locked configuration accepted {flag}; stderr: {stderr}"
    );
    assert!(
        stderr.contains(flag) && stderr.contains(LOCK_ERROR),
        "the error must name the flag and the setting; stderr: {stderr}"
    );
}

#[test]
fn skip_permissions_is_rejected_in_every_start_mode() {
    let dir = locked("ask");
    let modes: [&[&str]; 7] = [
        // Interactive.
        &[],
        &["--dump-system-prompt"],
        &["--prompt", "hi"],
        &["--serve", "--port", "0"],
        &["--acp"],
        &["schedule", "run", "nightly"],
        &["daemon"],
    ];
    for mode in modes {
        let mut cmd = agent(dir.path());
        cmd.arg("--dangerously-skip-permissions").args(mode);
        assert_refused(cmd, "--dangerously-skip-permissions");
    }
}

/// The documented contract is about the flag, not its effect: it is refused
/// even where the configured default is already `allow`.
#[test]
fn skip_permissions_is_rejected_even_when_the_default_is_allow() {
    let dir = locked("allow");
    let mut cmd = agent(dir.path());
    cmd.args(["--dangerously-skip-permissions", "--dump-system-prompt"]);
    assert_refused(cmd, "--dangerously-skip-permissions");
}

#[test]
fn a_looser_permission_mode_is_rejected() {
    for (default_mode, requested) in [("ask", "allow"), ("ask", "accept_edits"), ("deny", "ask")] {
        let dir = locked(default_mode);
        let mut cmd = agent(dir.path());
        cmd.args(["--permission-mode", requested, "--dump-system-prompt"]);
        assert_refused(cmd, "--permission-mode");
    }
}

/// A spawned child is an ordinary run of this binary, so the same rule
/// covers it.
#[test]
fn a_subagent_start_is_covered() {
    let dir = locked("ask");
    let mut cmd = agent(dir.path());
    cmd.env("AGENT_CODE_SUBAGENT", "1")
        .args(["--permission-mode", "allow", "--prompt", "hi"]);
    assert_refused(cmd, "--permission-mode");
}

/// Read-only subagents are started with `--permission-mode plan`. Plan and
/// deny reach the same decisions, so that must keep working under either.
#[test]
fn equal_or_stricter_modes_are_accepted() {
    for (default_mode, requested) in [
        ("ask", "ask"),
        ("ask", "plan"),
        ("ask", "deny"),
        ("deny", "plan"),
        ("plan", "deny"),
        ("allow", "allow"),
    ] {
        let dir = locked(default_mode);
        agent(dir.path())
            .args(["--permission-mode", requested, "--dump-system-prompt"])
            .assert()
            .success();
    }
}

#[test]
fn an_unlocked_configuration_accepts_both_flags() {
    let dir = project("[permissions]\ndefault_mode = \"ask\"\n");
    for flags in [
        &["--dangerously-skip-permissions"][..],
        &["--permission-mode", "allow"][..],
    ] {
        agent(dir.path())
            .args(flags)
            .arg("--dump-system-prompt")
            .assert()
            .success();
    }
}
