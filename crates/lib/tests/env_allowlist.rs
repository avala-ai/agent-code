//! `security.env_allowlist` for the commands the tools start.
//!
//! `CARGO_MANIFEST_DIR` stands in for a variable the user did not list:
//! cargo sets it for every test process, so no test has to change the
//! environment of the shared process.
#![cfg(unix)]

use std::sync::Arc;

use agent_code_lib::config::{SandboxConfig, SecurityConfig};
use agent_code_lib::permissions::PermissionChecker;
use agent_code_lib::sandbox::SandboxExecutor;
use agent_code_lib::services::background::{TaskManager, TaskStatus};
use agent_code_lib::tools::bash::BashTool;
use agent_code_lib::tools::plugin_exec::PluginExecTool;
use agent_code_lib::tools::repl_tool::ReplTool;
use agent_code_lib::tools::{Tool, ToolContext};
use tokio_util::sync::CancellationToken;

const UNLISTED: &str = "CARGO_MANIFEST_DIR";

fn context(cwd: &std::path::Path, allowlist: &[&str]) -> ToolContext {
    assert!(
        std::env::var_os(UNLISTED).is_some(),
        "run these tests through cargo"
    );
    ToolContext {
        cwd: cwd.to_path_buf(),
        cancel: CancellationToken::new(),
        permission_checker: Arc::new(PermissionChecker::allow_all()),
        verbose: false,
        plan_mode: false,
        file_cache: None,
        denial_tracker: None,
        task_manager: None,
        subagent_colors: None,
        session_allows: None,
        persistent_grants: None,
        permission_prompter: None,
        question_asker: None,
        agent_origin: None,
        sandbox: None,
        active_disk_output_style: None,
        agent_limiter: None,
        tool_events: None,
        active_call_id: None,
        subagent_api_defaults: None,
        live_plan_mode: None,
        security: Arc::new(SecurityConfig {
            env_allowlist: allowlist.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }),
        session_id: None,
    }
}

fn has(environment: &str, name: &str) -> bool {
    let prefix = format!("{name}=");
    environment.lines().any(|line| line.starts_with(&prefix))
}

async fn bash_env(ctx: &ToolContext) -> String {
    let result = BashTool
        .call(serde_json::json!({ "command": "env" }), ctx)
        .await
        .expect("env should run");
    assert!(!result.is_error, "{}", result.content);
    result.content
}

#[tokio::test]
async fn bash_receives_only_listed_variables() {
    let dir = tempfile::tempdir().unwrap();
    let env = bash_env(&context(dir.path(), &["PATH"])).await;
    assert!(has(&env, "PATH"), "a listed variable is missing");
    assert!(!has(&env, UNLISTED), "an unlisted variable was passed on");
}

#[tokio::test]
async fn an_empty_list_passes_everything() {
    let dir = tempfile::tempdir().unwrap();
    let env = bash_env(&context(dir.path(), &[])).await;
    assert!(has(&env, "PATH"));
    assert!(has(&env, UNLISTED));
}

/// The sandbox strategies rebuild the command, so the restriction has to
/// survive the wrapping.
#[tokio::test]
async fn sandboxed_bash_receives_only_listed_variables() {
    let dir = tempfile::tempdir().unwrap();
    for strategy in ["bwrap", "landlock", "seatbelt"] {
        let config = SandboxConfig {
            enabled: true,
            strategy: strategy.to_string(),
            allowed_write_paths: vec![],
            forbidden_paths: vec![],
            allow_network: false,
            fail_closed: true,
        };
        let sandbox = SandboxExecutor::from_config(&config, dir.path());
        if !sandbox.is_active() {
            continue;
        }
        let mut ctx = context(dir.path(), &["PATH"]);
        ctx.sandbox = Some(Arc::new(sandbox));
        let result = BashTool
            .call(serde_json::json!({ "command": "env" }), &ctx)
            .await
            .expect("bash should start");
        // An installed strategy can still be unusable, for example bwrap
        // inside a container without user namespaces.
        if result.is_error {
            eprintln!("skipping {strategy}: {}", result.content);
            continue;
        }
        assert!(has(&result.content, "PATH"), "{strategy}");
        assert!(
            !has(&result.content, UNLISTED),
            "{strategy}: an unlisted variable was passed on"
        );
    }
}

#[tokio::test]
async fn background_bash_receives_only_listed_variables() {
    let dir = tempfile::tempdir().unwrap();
    let tasks = Arc::new(TaskManager::new());
    let mut ctx = context(dir.path(), &["PATH"]);
    ctx.task_manager = Some(tasks.clone());
    BashTool
        .call(
            serde_json::json!({ "command": "env", "run_in_background": true }),
            &ctx,
        )
        .await
        .expect("background command should start");

    let task = loop {
        let task = tasks.list().await.remove(0);
        if task.status != TaskStatus::Running {
            break task;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    let env = std::fs::read_to_string(&task.output_file).unwrap();
    let _ = std::fs::remove_file(&task.output_file);
    assert!(has(&env, "PATH"), "a listed variable is missing: {env}");
    assert!(!has(&env, UNLISTED), "an unlisted variable was passed on");
}

#[tokio::test]
async fn repl_receives_only_listed_variables() {
    let dir = tempfile::tempdir().unwrap();
    let code = "import os\nfor name in os.environ: print(name + '=')";
    let result = ReplTool
        .call(
            serde_json::json!({ "language": "python", "code": code }),
            &context(dir.path(), &["PATH", "HOME"]),
        )
        .await;
    let Ok(result) = result else {
        eprintln!("skipping: python3 is not installed");
        return;
    };
    assert!(has(&result.content, "PATH"), "{}", result.content);
    assert!(
        !has(&result.content, UNLISTED),
        "an unlisted variable was passed on"
    );
}

#[tokio::test]
async fn plugin_executables_receive_only_listed_variables() {
    let dir = tempfile::tempdir().unwrap();
    let tool = PluginExecTool::new("env".into(), "env".into(), "/usr/bin/env".into());
    let result = tool
        .call(serde_json::json!({}), &context(dir.path(), &["PATH"]))
        .await
        .unwrap();
    assert!(has(&result.content, "PATH"), "{}", result.content);
    assert!(
        !has(&result.content, UNLISTED),
        "an unlisted variable was passed on"
    );
}

#[test]
fn shell_passthrough_receives_only_listed_variables() {
    let dir = tempfile::tempdir().unwrap();
    let list = ["PATH".to_string()];
    let output = agent_code_lib::services::shell_passthrough::run_and_capture(
        "env",
        dir.path(),
        &list,
        |_| {},
        |_| {},
    )
    .unwrap();
    assert!(has(&output.text, "PATH"), "{}", output.text);
    assert!(
        !has(&output.text, UNLISTED),
        "an unlisted variable was passed on"
    );
}
