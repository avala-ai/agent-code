//! Which addresses WebFetch connects to. The only server involved listens
//! on loopback.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use agent_code_lib::config::SecurityConfig;
use agent_code_lib::permissions::PermissionChecker;
use agent_code_lib::tools::web_fetch::WebFetchTool;
use agent_code_lib::tools::{Tool, ToolContext};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

fn context(allow_local: bool) -> ToolContext {
    ToolContext {
        cwd: std::env::temp_dir(),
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
            web_fetch_allow_local: allow_local,
            ..Default::default()
        }),
        session_id: None,
    }
}

/// A server on 127.0.0.1 that counts connections. Returns its port.
async fn server() -> (u16, Arc<AtomicUsize>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let connections = Arc::new(AtomicUsize::new(0));
    let counter = connections.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            counter.fetch_add(1, Ordering::SeqCst);
            let mut request = [0u8; 2048];
            let _ = stream.read(&mut request).await;
            let _ = stream
                .write_all(
                    b"HTTP/1.1 200 OK\r\nContent-Length: 5\r\nConnection: close\r\n\r\nlocal",
                )
                .await;
        }
    });
    (port, connections)
}

#[tokio::test]
async fn local_servers_are_refused_by_default() {
    let (port, connections) = server().await;
    for host in [
        "127.0.0.1",
        "localhost",
        "[::ffff:127.0.0.1]",
        "2130706433",
        "0.0.0.0",
    ] {
        let url = format!("http://{host}:{port}/");
        let result = WebFetchTool
            .call(serde_json::json!({ "url": url }), &context(false))
            .await;
        assert_eq!(
            connections.load(Ordering::SeqCst),
            0,
            "WebFetch connected to {url}"
        );
        let error = result.expect_err(&url).to_string();
        assert!(
            error.contains("web_fetch_allow_local"),
            "the error should name the setting: {error}"
        );
    }
}

#[tokio::test]
async fn local_servers_are_reachable_when_allowed() {
    let (port, _) = server().await;
    for host in ["127.0.0.1", "localhost"] {
        let url = format!("http://{host}:{port}/");
        let result = WebFetchTool
            .call(serde_json::json!({ "url": url }), &context(true))
            .await
            .unwrap_or_else(|e| panic!("{url}: {e}"));
        assert!(result.content.contains("local"), "{}", result.content);
    }
}
