//! agent-code: An AI-powered coding agent for the terminal.
//!
//! Entry point for the `agent` binary. Handles CLI argument parsing,
//! configuration loading, and launches the interactive REPL or
//! one-shot execution mode.

// Many types exist for the public API surface but aren't used internally yet.
#![allow(dead_code)]

mod acp;
mod attach;
mod clipboard;
mod commands;
mod daemon;
mod harden;
mod output;
mod security_scan;
mod serve;
mod stdout_capture;
mod ui;
mod update;

/// Estimate cost for a single model's usage (used by /cost command).
fn estimate_model_cost(usage: &agent_code_lib::llm::message::Usage, model: &str) -> f64 {
    agent_code_lib::services::pricing::calculate_cost(
        model,
        usage.input_tokens,
        usage.output_tokens,
        usage.cache_read_input_tokens,
        usage.cache_creation_input_tokens,
    )
}

use clap::Parser;
use tracing_subscriber::EnvFilter;

use std::sync::Arc;

use agent_code_lib::config::{ApiAuthMode, Config};
use agent_code_lib::llm::provider::{ProviderKind, WireFormat, detect_provider};
use agent_code_lib::output_styles::AgentKind;
use agent_code_lib::permissions::PermissionChecker;
use agent_code_lib::query::QueryEngine;
use agent_code_lib::state::AppState;
use agent_code_lib::tools::registry::ToolRegistry;

/// Detect whether this process was spawned as a child by the parent's
/// `Agent` tool. The Agent tool sets `AGENT_CODE_SUBAGENT=1` in the
/// child's environment so the child knows to filter output styles whose
/// `applies_to` excludes the `subagent` role.
fn detect_agent_kind() -> AgentKind {
    match std::env::var("AGENT_CODE_SUBAGENT") {
        Ok(v) if !v.is_empty() && v != "0" => AgentKind::Subagent,
        _ => AgentKind::Main,
    }
}

/// AI-powered coding agent for the terminal.
#[derive(Parser, Debug)]
#[command(name = "agent", version, about)]
struct Cli {
    /// Execute a single prompt and exit (non-interactive mode).
    #[arg(short, long)]
    prompt: Option<String>,

    /// Output format for one-shot mode: text (default) or json (JSONL).
    /// In json mode, structured events go to stdout and status messages
    /// go to stderr.
    #[arg(long, default_value = "text")]
    output_format: String,

    /// API base URL override.
    #[arg(long, env = "AGENT_CODE_API_BASE_URL")]
    api_base_url: Option<String>,

    /// Model to use.
    #[arg(long, short, env = "AGENT_CODE_MODEL")]
    model: Option<String>,

    /// API key.
    #[arg(long, env = "AGENT_CODE_API_KEY", hide_env_values = true)]
    api_key: Option<String>,

    /// API auth mode: api_key, codex_chatgpt, or xai_oauth.
    #[arg(long, env = "AGENT_CODE_AUTH_MODE", value_name = "MODE")]
    auth_mode: Option<String>,

    /// Enable verbose output.
    #[arg(short, long)]
    verbose: bool,

    /// Working directory (defaults to current directory).
    #[arg(short = 'C', long)]
    cwd: Option<String>,

    /// Permission mode: ask, allow, deny, plan, accept_edits, auto.
    ///
    /// No default: when the flag is absent the configured
    /// `[permissions] default_mode` is kept. A default here would
    /// silently overwrite it on every run.
    ///
    /// Rejected when `security.disable_bypass_permissions` is set and the
    /// mode is more permissive than the configured default.
    #[arg(long)]
    permission_mode: Option<String>,

    /// Skip all permission checks. Equivalent to --permission-mode allow.
    /// Use only in trusted environments (CI, scripting). Rejected when
    /// `security.disable_bypass_permissions` is set.
    #[arg(long)]
    dangerously_skip_permissions: bool,

    /// Path to a TOML file containing a `[permissions]` section. When set,
    /// the file's permissions block *replaces* the effective permissions
    /// for this run (default mode + rules). Used by the parent process to
    /// hand a spawned subagent its own permission set without mutating
    /// global config. Ignored when `security.disable_bypass_permissions`
    /// is set.
    #[arg(long)]
    permissions_overlay: Option<String>,

    /// Disable process-level sandboxing for this session. Ignored when
    /// `security.disable_bypass_permissions = true` in config.
    #[arg(long)]
    no_sandbox: bool,

    /// LLM provider: anthropic, openai, xai (grok), or auto (default).
    #[arg(long, default_value = "auto")]
    provider: String,

    /// Print system prompt and exit.
    #[arg(long)]
    dump_system_prompt: bool,

    /// Maximum number of agent turns before stopping.
    #[arg(long)]
    max_turns: Option<usize>,

    /// Start as a headless HTTP API server instead of interactive REPL.
    #[arg(long)]
    serve: bool,

    /// Port for the HTTP server (default: 4096). Only used with --serve.
    #[arg(long, default_value = "4096")]
    port: u16,

    /// Attach to a running serve instance. Optionally pass a session ID
    /// prefix to connect to a specific instance. Discovers via bridge lock
    /// files or connects to the specified --port.
    #[arg(long, num_args = 0..=1, default_missing_value = "")]
    attach: Option<String>,

    /// Start ACP (Agent Client Protocol) stdio server for IDE integrations.
    /// IDEs spawn `agent acp` and communicate via stdin/stdout JSON-RPC 2.0.
    #[arg(long)]
    acp: bool,

    /// Subcommand (schedule, daemon).
    #[command(subcommand)]
    command: Option<SubCommand>,
}

#[derive(clap::Subcommand, Debug)]
enum SubCommand {
    /// Manage scheduled agent runs.
    Schedule {
        #[command(subcommand)]
        action: ScheduleAction,
    },
    /// Start the schedule daemon (cron loop + optional webhook server).
    Daemon {
        /// Port for the webhook trigger server.
        #[arg(long)]
        webhook_port: Option<u16>,
    },
    /// Whole-repo security scan via Agentic MapReduce (plan → shard → map → reduce).
    SecurityScan {
        /// Repository path to scan (default: current directory).
        #[arg(default_value = ".")]
        path: String,
        /// Scan profile to run.
        #[arg(long, default_value = "security")]
        profile: String,
        /// Output format: markdown (default) or json.
        #[arg(long, default_value = "markdown")]
        format: String,
        /// Model for MAP workers (defaults to the session model).
        #[arg(long)]
        map_model: Option<String>,
        /// Model for the REDUCE worker (defaults to the session model).
        #[arg(long)]
        reduce_model: Option<String>,
        /// Max signals per shard — the fan-out and cost lever.
        #[arg(long, default_value = "40")]
        batch_size: usize,
        /// Max concurrent MAP workers.
        #[arg(long, default_value = "6")]
        max_concurrency: usize,
        /// Severity gate for the process exit code: P0, P1, or P2.
        #[arg(long, default_value = "P1")]
        severity_threshold: String,
        /// Only scan files changed since the last scanned commit.
        #[arg(long)]
        incremental: bool,
        /// Write the report to a file instead of stdout.
        #[arg(long, short)]
        output: Option<String>,
    },
    /// Sign in with a provider subscription via the browser (OAuth).
    Login {
        /// Provider: `codex` (ChatGPT/Codex) or `xai` / `grok` (SuperGrok / X Premium).
        #[arg(default_value = "codex")]
        provider: String,
        /// Codex home to write `auth.json` to (default: `$CODEX_HOME` or `~/.codex`).
        #[arg(long)]
        codex_home: Option<String>,
    },
}

#[derive(clap::Subcommand, Debug)]
enum ScheduleAction {
    /// Add a new schedule.
    Add {
        /// Cron expression (5-field, e.g. "0 9 * * *").
        cron: String,
        /// Prompt to execute.
        #[arg(long)]
        prompt: String,
        /// Schedule name.
        #[arg(long)]
        name: String,
        /// Model override.
        #[arg(long)]
        model: Option<String>,
        /// Max cost per run (USD).
        #[arg(long)]
        max_cost: Option<f64>,
        /// Max agent turns per run.
        #[arg(long)]
        max_turns: Option<usize>,
        /// Generate a webhook secret for HTTP triggers.
        #[arg(long)]
        webhook: bool,
    },
    /// List all schedules.
    #[command(name = "list", alias = "ls")]
    List,
    /// Remove a schedule.
    #[command(alias = "rm")]
    Remove {
        /// Schedule name.
        name: String,
    },
    /// Run a schedule immediately.
    Run {
        /// Schedule name.
        name: String,
    },
    /// Enable a disabled schedule.
    Enable {
        /// Schedule name.
        name: String,
    },
    /// Disable a schedule without removing it.
    Disable {
        /// Schedule name.
        name: String,
    },
}

fn run_setup_wizard(cli_provider: &str) {
    if let Some(result) = ui::setup::run_setup(cli_provider) {
        // Subscription auth has no API key; only seed the env for key mode.
        if result.auth_mode == "api_key" && !result.api_key.is_empty() {
            // SAFETY: single-threaded, before async runtime work.
            unsafe { std::env::set_var("AGENT_CODE_API_KEY", &result.api_key) };
        }
    }
}

/// Open (append) the interactive-session tracing log, creating
/// `<config>/logs/` as needed. `None` falls back to stderr — better a
/// corrupted frame than silently dropped diagnostics.
fn open_tui_log_file() -> Option<std::fs::File> {
    let dir = agent_code_lib::config::agent_config_dir()?.join("logs");
    std::fs::create_dir_all(&dir).ok()?;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("agent.log"))
        .ok()
}

fn parse_api_auth_mode(value: &str) -> anyhow::Result<ApiAuthMode> {
    match value.trim().replace('-', "_").as_str() {
        "api_key" => Ok(ApiAuthMode::ApiKey),
        "codex_chatgpt" | "chatgpt" => Ok(ApiAuthMode::CodexChatgpt),
        "xai_oauth" | "grok_oauth" | "xai" | "grok" => Ok(ApiAuthMode::XaiOauth),
        other => {
            anyhow::bail!(
                "invalid auth mode `{other}`; expected `api_key`, `codex_chatgpt`, or `xai_oauth`"
            )
        }
    }
}

/// Parse a `--permission-mode` value.
///
/// Errors on anything unrecognised rather than defaulting, so a typo is
/// reported instead of silently downgrading the session to `ask`.
fn parse_permission_mode(value: &str) -> anyhow::Result<agent_code_lib::config::PermissionMode> {
    use agent_code_lib::config::PermissionMode;
    Ok(match value {
        "ask" => PermissionMode::Ask,
        "allow" => PermissionMode::Allow,
        "deny" => PermissionMode::Deny,
        "plan" => PermissionMode::Plan,
        "accept_edits" => PermissionMode::AcceptEdits,
        "auto" => PermissionMode::Auto,
        other => anyhow::bail!(
            "unknown --permission-mode `{other}` \
             (supported: ask, allow, deny, plan, accept_edits, auto)"
        ),
    })
}

/// The default permission mode the command line asks for, if any.
///
/// With `security.disable_bypass_permissions` set,
/// `--dangerously-skip-permissions` is an error, and so is a
/// `--permission-mode` more permissive than the configured default. A
/// stricter mode is always accepted.
fn requested_permission_mode(
    skip_permissions: bool,
    permission_mode: Option<&str>,
    config: &Config,
) -> anyhow::Result<Option<agent_code_lib::config::PermissionMode>> {
    let locked = config.security.disable_bypass_permissions;
    if skip_permissions {
        if locked {
            anyhow::bail!(
                "--dangerously-skip-permissions is not allowed: \
                 security.disable_bypass_permissions is set in config"
            );
        }
        return Ok(Some(agent_code_lib::config::PermissionMode::Allow));
    }
    let Some(value) = permission_mode else {
        return Ok(None);
    };
    // An unrecognised value used to fall through to `Ask`, so a typo
    // (`--permission-mode alow`) looked like it had been honoured.
    let mode = parse_permission_mode(value)?;
    if locked && ui::modern::loosens(mode, config.permissions.default_mode) {
        anyhow::bail!(
            "--permission-mode {value} is not allowed: it is more permissive than the \
             configured permissions.default_mode, and \
             security.disable_bypass_permissions is set in config"
        );
    }
    Ok(Some(mode))
}

fn main() -> anyhow::Result<()> {
    // Harden the process BEFORE the async runtime starts, while the process is
    // still single-threaded: hardening mutates the environment (unsound once
    // Tokio worker threads exist) and may re-exec into a clean environment to
    // escape an injected library that the loader already mapped in.
    harden::harden_process();

    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?
        .block_on(async_main())
}

async fn async_main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    let cli_auth_mode = cli
        .auth_mode
        .as_deref()
        .map(parse_api_auth_mode)
        .transpose()?;

    // Initialize tracing/logging.
    let filter = if cli.verbose {
        EnvFilter::new("debug")
    } else {
        EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("warn"))
    };
    // Logs go to stderr so stdout stays clean for machine-readable output
    // (`--output-format json`, `security-scan --format json`). The
    // interactive fullscreen TUI owns the whole terminal, though —
    // stderr writes land on the alt screen and get drawn over the UI
    // (tracing WARN lines rendered inside the composer box) — so
    // interactive sessions append tracing output to
    // `<config>/logs/agent.log` instead. Headless modes keep stderr.
    let interactive_tui = cli.prompt.is_none()
        && !cli.dump_system_prompt
        && !cli.serve
        && !cli.acp
        && cli.command.is_none();
    match interactive_tui.then(open_tui_log_file).flatten() {
        Some(log_file) => tracing_subscriber::fmt()
            .with_writer(std::sync::Arc::new(log_file))
            .with_ansi(false)
            .with_env_filter(filter)
            .init(),
        None => tracing_subscriber::fmt()
            .with_writer(std::io::stderr)
            .with_env_filter(filter)
            .init(),
    }

    // Validate output format early — fail fast on bad values before
    // touching config, API keys, or the setup wizard.
    let output_fmt: output::OutputFormat = cli
        .output_format
        .parse()
        .map_err(|e: String| anyhow::anyhow!(e))?;

    if output_fmt == output::OutputFormat::Json && cli.prompt.is_none() {
        anyhow::bail!("--output-format json requires --prompt (non-interactive mode)");
    }

    // Set working directory if specified.
    if let Some(ref cwd) = cli.cwd {
        std::env::set_current_dir(cwd)?;
    }

    // `agent login` runs a browser OAuth flow to create a subscription session.
    // It does not need an LLM provider (it is what produces the credentials).
    if let Some(SubCommand::Login {
        ref provider,
        ref codex_home,
    }) = cli.command
    {
        match provider.as_str() {
            "codex" | "chatgpt" | "openai" => {
                eprintln!("Starting ChatGPT / Codex sign-in…");
                eprintln!(
                    "(On headless/SSH hosts the browser may not open — a URL and \
                     port-forward hint will be printed.)"
                );
                let path = agent_code_lib::llm::codex_auth::browser_login(codex_home.as_deref())
                    .await
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                println!("Signed in. Codex session written to {}", path.display());
                println!(
                    "Run agent-code on your subscription with:\n  agent --auth-mode codex_chatgpt --model gpt-5.5"
                );
                return Ok(());
            }
            "xai" | "grok" | "supergrok" => {
                eprintln!("Starting SuperGrok / X Premium device sign-in…");
                eprintln!("(Works well on headless/SSH: open the printed URL on any browser.)");
                let path = agent_code_lib::llm::xai_auth::device_code_login(true)
                    .await
                    .map_err(|e| anyhow::anyhow!(e.to_string()))?;
                println!("Signed in. xAI OAuth session written to {}", path.display());
                println!(
                    "Run agent-code on your subscription with:\n  agent --auth-mode xai_oauth --model grok-build-0.1"
                );
                println!(
                    "(Also works if you already ran `grok login` — agent-code reuses ~/.grok/auth.json.)"
                );
                return Ok(());
            }
            other => {
                anyhow::bail!("unknown login provider `{other}` (supported: codex, xai)")
            }
        }
    }

    // Handle schedule subcommands that don't need an LLM provider.
    if let Some(SubCommand::Schedule { ref action }) = cli.command {
        match action {
            ScheduleAction::List => {
                return handle_schedule_list();
            }
            ScheduleAction::Remove { name } => {
                return handle_schedule_remove(name);
            }
            ScheduleAction::Enable { name } => {
                return handle_schedule_toggle(name, true);
            }
            ScheduleAction::Disable { name } => {
                return handle_schedule_toggle(name, false);
            }
            ScheduleAction::Add {
                cron,
                prompt,
                name,
                model,
                max_cost,
                max_turns,
                webhook,
            } => {
                return handle_schedule_add(
                    name,
                    cron,
                    prompt,
                    model.as_deref(),
                    *max_cost,
                    *max_turns,
                    *webhook,
                );
            }
            // Run and Daemon need the LLM — handled after provider setup.
            _ => {}
        }
    }

    // Attach mode: connect to a running serve instance (no local API key needed).
    if let Some(ref session_filter) = cli.attach {
        return attach::run_attach(cli.port, session_filter).await;
    }

    // Grok-style first launch: silent default config (no multi-step wizard).
    // Theme / permission defaults land on disk; credentials are handled
    // below only when still missing. `--api-key` carries no provider, so
    // persisting provider defaults here would pin whatever endpoint they
    // name before provider detection ever sees the key — skip the write
    // and let `ApiConfig::default()` / `detect_provider` resolve it.
    if cli.prompt.is_none()
        && !cli.dump_system_prompt
        && !cli.serve
        && !cli.acp
        && cli.command.is_none()
        && cli.api_key.is_none()
        && cli_auth_mode != Some(ApiAuthMode::CodexChatgpt)
        && cli_auth_mode != Some(ApiAuthMode::XaiOauth)
        && ui::setup::needs_setup()
    {
        ui::setup::ensure_default_config();
    }

    // Skip the separate welcome/theme onboarding picker — first launch
    // goes straight to the modern TUI (Grok Build product motion). Users
    // can still change themes later via `/theme`.
    if cli.prompt.is_none()
        && !cli.dump_system_prompt
        && !cli.serve
        && !cli.acp
        && cli.command.is_none()
        && !ui::onboarding::already_onboarded()
    {
        ui::onboarding::mark_onboarded();
    }

    // Detect session environment.
    let session_env = agent_code_lib::services::session_env::SessionEnvironment::detect().await;
    tracing::debug!(
        "Environment: {} on {}, git={}, shell={}",
        session_env.project_root.display(),
        session_env.platform,
        session_env.is_git_repo,
        session_env.shell,
    );

    // Memory consolidation check is deferred until after provider setup.

    // Load configuration (files + env + CLI overrides).
    let mut config = Config::load()?;
    if let Some(ref url) = cli.api_base_url {
        config.api.base_url = url.clone();
    }
    if let Some(ref model) = cli.model {
        config.api.model = model.clone();
    }
    if let Some(ref key) = cli.api_key {
        config.api.api_key = Some(key.clone());
    }
    if let Some(auth_mode) = cli_auth_mode {
        config.api.auth_mode = auth_mode;
    }

    // Captured as its own layer, not just folded into `config`: a
    // cross-project resume reloads the file and environment layers from
    // the destination, and the operator's command line has to be applied
    // on top of those too.
    let mut cli_permissions = ui::modern::CliPermissionOverride::default();
    // Apply --no-sandbox before permission-mode handling so the bypass
    // gate applies uniformly.
    if cli.no_sandbox {
        if record_no_sandbox(&mut config, &mut cli_permissions) {
            tracing::warn!("Process-level sandbox disabled for this session (--no-sandbox)");
            agent_code_lib::services::warnings::warn(
                "Process-level sandbox disabled for this session (--no-sandbox). Tool \
                 calls are not isolated.",
            );
        } else {
            tracing::warn!("--no-sandbox ignored: security.disable_bypass_permissions is set");
            agent_code_lib::services::warnings::warn(
                "--no-sandbox ignored: security.disable_bypass_permissions is set in config",
            );
        }
    }

    // Apply permission mode from CLI. Every start mode below (one-shot,
    // serve, ACP, schedules, the TUI and spawned subagents) runs on the
    // config this produces, so the lock is enforced here once.
    if let Some(mode) = requested_permission_mode(
        cli.dangerously_skip_permissions,
        cli.permission_mode.as_deref(),
        &config,
    )? {
        cli_permissions.default_mode = Some(mode);
        config.permissions.default_mode = mode;
    }
    if cli.dangerously_skip_permissions {
        tracing::warn!("All permission checks disabled (--dangerously-skip-permissions)");
        agent_code_lib::services::warnings::warn(
            "All permission checks disabled (--dangerously-skip-permissions). The agent \
             can run any tool without confirmation.",
        );
    }

    // Apply --permissions-overlay. Parsed as a TOML document whose
    // `[permissions]` section wholesale replaces `config.permissions`.
    // The overlay is gated by `security.disable_bypass_permissions` so a
    // locked-down host cannot be loosened by passing a file path.
    if let Some(ref overlay_path) = cli.permissions_overlay {
        if config.security.disable_bypass_permissions {
            tracing::warn!(
                "--permissions-overlay ignored: security.disable_bypass_permissions is set"
            );
        } else {
            match std::fs::read_to_string(overlay_path) {
                Ok(contents) => match toml::from_str::<toml::Value>(&contents) {
                    Ok(value) => {
                        if let Some(perms_value) = value.get("permissions") {
                            match perms_value
                                .clone()
                                .try_into::<agent_code_lib::config::PermissionsConfig>()
                            {
                                Ok(perms) => {
                                    cli_permissions.overlay = Some(perms.clone());
                                    // Compose with host permissions so project
                                    // rules survive typed-subagent visibility
                                    // overlays (do not wholesale replace).
                                    config.permissions =
                                        agent_code_lib::services::coordinator::compose_permissions_overlay(
                                            &config.permissions,
                                            &perms,
                                        );
                                    tracing::debug!(
                                        "Applied permissions overlay from {overlay_path}"
                                    );
                                }
                                Err(e) => tracing::warn!(
                                    "--permissions-overlay {overlay_path} has invalid \
                                     [permissions] section: {e}"
                                ),
                            }
                        } else {
                            tracing::warn!(
                                "--permissions-overlay {overlay_path} has no [permissions] section"
                            );
                        }
                    }
                    Err(e) => tracing::warn!(
                        "--permissions-overlay {overlay_path} is not valid TOML: {e}"
                    ),
                },
                Err(e) => {
                    tracing::warn!("Failed to read --permissions-overlay {overlay_path}: {e}")
                }
            }
        }
    }

    // Determine whether auth is ready: API key (CLI/env/config) or a
    // subscription mode (ChatGPT/Codex OAuth session). If nothing found and
    // interactive, run the setup wizard (which now offers both).
    let has_key = cli.api_key.is_some()
        || config.api.api_key.is_some()
        || config.api.auth_mode == ApiAuthMode::CodexChatgpt
        || config.api.auth_mode == ApiAuthMode::XaiOauth
        || std::env::var("AGENT_CODE_AUTH_MODE")
            .map(|v| {
                matches!(
                    v.as_str(),
                    "codex_chatgpt" | "chatgpt" | "xai_oauth" | "grok_oauth" | "xai" | "grok"
                )
            })
            .unwrap_or(false);

    // The setup wizard reads from stdin via arrow-key prompts. Run it
    // only when we're actually in an interactive REPL context — i.e.
    // no -p prompt, no --dump-system-prompt, no --serve, no --acp, AND
    // no schedule/daemon subcommand (those are headless by design and
    // hang indefinitely on Windows CI where stdin is not a TTY; see
    // the 15-minute Windows test timeout on every PR before this fix).
    let is_headless_subcommand = cli.command.is_some();

    if !has_key
        && cli.prompt.is_none()
        && !cli.dump_system_prompt
        && !cli.serve
        && !cli.acp
        && !is_headless_subcommand
    {
        // Env key or one-screen provider choice — never silent xAI pin.
        run_setup_wizard(&cli.provider);
        config = Config::load()?;
    }

    // CLI --api-key overrides everything.
    if let Some(ref key) = cli.api_key {
        config.api.api_key = Some(key.clone());
    }
    if let Some(auth_mode) = cli_auth_mode {
        config.api.auth_mode = auth_mode;
    }

    // `--dump-system-prompt` is a diagnostic that builds the prompt
    // from tools+state without contacting any LLM, so it must not
    // require an API key. CI environments and the e2e test in
    // `output_styles_subagent.rs` strip all key env vars precisely
    // because none should be necessary on this path. Fall through
    // with an empty placeholder so provider construction below still
    // type-checks; the provider is never used before the early
    // return at the `dump_system_prompt` branch.
    let api_key = if config.api.auth_mode == ApiAuthMode::ApiKey {
        if let Some(key) = config.api.api_key.as_deref() {
            Some(key)
        } else if cli.dump_system_prompt {
            Some("")
        } else {
            return Err(anyhow::anyhow!(
                "API key required. Set AGENT_CODE_API_KEY or pass --api-key."
            ));
        }
    } else {
        None
    };

    // Initialize LLM provider. If --model or --provider implies a different
    // provider than what's in the config, override the base URL to match.
    let provider_kind = match config.api.auth_mode {
        ApiAuthMode::CodexChatgpt => ProviderKind::OpenAi,
        ApiAuthMode::XaiOauth => ProviderKind::Xai,
        ApiAuthMode::ApiKey => match cli.provider.as_str() {
            "anthropic" => ProviderKind::Anthropic,
            "openai" => ProviderKind::OpenAi,
            "bedrock" | "aws" => ProviderKind::Bedrock,
            "vertex" | "gcp" => ProviderKind::Vertex,
            "xai" | "grok" => ProviderKind::Xai,
            "google" | "gemini" => ProviderKind::Google,
            "deepseek" => ProviderKind::DeepSeek,
            "groq" => ProviderKind::Groq,
            "mistral" => ProviderKind::Mistral,
            "together" => ProviderKind::Together,
            "zhipu" | "glm" | "z.ai" => ProviderKind::Zhipu,
            "azure" | "azure-openai" => ProviderKind::AzureOpenAi,
            _ => detect_provider(&config.api.model, &config.api.base_url),
        },
    };

    // Override base URL if the detected provider has a known default.
    if matches!(config.api.auth_mode, ApiAuthMode::ApiKey)
        && cli.api_base_url.is_none()
        && let Some(default_url) = provider_kind.default_base_url()
    {
        config.api.base_url = default_url.to_string();
    }
    if config.api.auth_mode == ApiAuthMode::CodexChatgpt && cli.api_base_url.is_none() {
        config.api.base_url = "https://chatgpt.com/backend-api/codex".to_string();
    }
    if config.api.auth_mode == ApiAuthMode::XaiOauth && cli.api_base_url.is_none() {
        config.api.base_url = "https://api.x.ai/v1".to_string();
    }

    let llm: Arc<dyn agent_code_lib::llm::provider::Provider> = match config.api.auth_mode {
        ApiAuthMode::CodexChatgpt => {
            let auth = agent_code_lib::llm::codex_auth::CodexChatGptAuth::load(
                config.api.codex_home.as_deref(),
            )
            .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            Arc::new(
                agent_code_lib::llm::openai::OpenAiProvider::new_responses_with_codex_auth(
                    &config.api.base_url,
                    auth,
                ),
            )
        }
        ApiAuthMode::XaiOauth => {
            let auth = agent_code_lib::llm::xai_auth::XaiOauthAuth::load(None)
                .map_err(|e| anyhow::anyhow!(e.to_string()))?;
            Arc::new(
                agent_code_lib::llm::openai::OpenAiProvider::new_with_xai_oauth(
                    &config.api.base_url,
                    auth,
                ),
            )
        }
        ApiAuthMode::ApiKey => {
            let api_key = api_key.expect("api_key is set for ApiAuthMode::ApiKey");
            match provider_kind {
                ProviderKind::AzureOpenAi => {
                    Arc::new(agent_code_lib::llm::azure_openai::AzureOpenAiProvider::new(
                        &config.api.base_url,
                        api_key,
                    ))
                }
                _ => match provider_kind.wire_format() {
                    WireFormat::Anthropic => {
                        Arc::new(agent_code_lib::llm::anthropic::AnthropicProvider::new(
                            &config.api.base_url,
                            api_key,
                        ))
                    }
                    WireFormat::OpenAiCompatible => {
                        Arc::new(agent_code_lib::llm::openai::OpenAiProvider::new(
                            &config.api.base_url,
                            api_key,
                        ))
                    }
                },
            }
        }
    };
    tracing::info!(
        "Using {:?} provider at {}",
        provider_kind,
        config.api.base_url
    );

    // Security scan (Agentic MapReduce) needs the provider but not the
    // interactive engine, MCP fan-out, or the REPL, so dispatch here and
    // return before that setup.
    if let Some(SubCommand::SecurityScan {
        path,
        profile,
        format,
        map_model,
        reduce_model,
        batch_size,
        max_concurrency,
        severity_threshold,
        incremental,
        output,
    }) = &cli.command
    {
        return security_scan::run(
            llm.clone(),
            config.clone(),
            security_scan::ScanArgs {
                path: path.clone(),
                profile: profile.clone(),
                format: format.clone(),
                map_model: map_model.clone(),
                reduce_model: reduce_model.clone(),
                batch_size: *batch_size,
                max_concurrency: *max_concurrency,
                severity_threshold: severity_threshold.clone(),
                incremental: *incremental,
                output: output.clone(),
            },
        )
        .await;
    }

    // Validate API key in background (non-blocking).
    // The old approach used a synchronous curl subprocess with 5s timeout,
    // blocking startup. Now we spawn it as a background task and only
    // interrupt if the key is actually invalid.
    let api_key_check_handle = if config.api.auth_mode == ApiAuthMode::ApiKey
        && !config.api.base_url.contains("localhost")
        && !config.api.base_url.contains("127.0.0.1")
        && cli.prompt.is_none()
        && !cli.dump_system_prompt
        && !cli.serve
        && !cli.acp
    {
        let check_url = format!("{}/models", config.api.base_url);
        let check_key = api_key
            .expect("api_key is set for ApiAuthMode::ApiKey")
            .to_string();
        Some(tokio::spawn(async move {
            tokio::process::Command::new("curl")
                .args([
                    "-s",
                    "-o",
                    "/dev/null",
                    "-w",
                    "%{http_code}",
                    "--max-time",
                    "3",
                    "-H",
                    &format!("Authorization: Bearer {check_key}"),
                    "-H",
                    &format!("x-api-key: {check_key}"),
                    &check_url,
                ])
                .output()
                .await
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .is_some_and(|code| code.trim() == "401" || code.trim() == "403")
        }))
    } else {
        None
    };

    let mut tool_registry = ToolRegistry::default_tools();
    // Install the schema-level visibility filter so tools the user
    // listed in `permissions.disallowed_tools` never reach the model.
    // Applies to built-ins and, after MCP discovery below, to MCP
    // proxy tools too — the registry re-filters on each schemas()
    // call so there's no ordering dependency.
    tool_registry.set_visibility(agent_code_lib::tools::registry::ToolVisibilityFilter::new(
        config.permissions.allowed_tools.clone(),
        config.permissions.disallowed_tools.clone(),
    ));
    let permission_checker = PermissionChecker::from_config(&config.permissions)
        .with_project_root(session_env.project_root.clone());
    let mut app_state = AppState::new(config.clone());

    // Subagents spawned by the parent's `Agent` tool inherit the
    // parent's active disk-loaded output style via
    // `AGENT_CODE_DISK_OUTPUT_STYLE`. Resolve the named style against
    // this child's own loaded registry. If the style is missing (e.g.
    // the parent had a project-level style but this subagent is in a
    // worktree without the file), log a warning and continue with no
    // override — never crash the child for a style mismatch.
    if let Ok(name) = std::env::var("AGENT_CODE_DISK_OUTPUT_STYLE") {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            let project_root = session_env.project_root.clone();
            let registry =
                agent_code_lib::output_styles::OutputStyleRegistry::load_all(Some(&project_root));
            match registry.find(trimmed) {
                Some(style) => {
                    app_state.disk_output_style = Some(style.clone());
                }
                None => {
                    tracing::warn!(
                        "AGENT_CODE_DISK_OUTPUT_STYLE='{trimmed}' is not a known output style; \
                         continuing with no override"
                    );
                }
            }
        }
    }

    // Connect configured MCP servers and register their tools.
    for name in config.mcp_servers.keys() {
        if !config.security.allows_mcp_server(name) {
            tracing::warn!("MCP server '{name}' not connected: blocked by [security] config");
        }
    }
    for (name, entry) in &config.permitted_mcp_servers() {
        let transport = if let Some(ref cmd) = entry.command {
            agent_code_lib::services::mcp::McpTransport::Stdio {
                command: cmd.clone(),
                args: entry.args.clone(),
            }
        } else if let Some(ref url) = entry.url {
            agent_code_lib::services::mcp::McpTransport::Sse { url: url.clone() }
        } else {
            tracing::warn!("MCP server '{name}': no command or url configured, skipping");
            continue;
        };

        let mcp_config = agent_code_lib::services::mcp::McpServerConfig {
            transport,
            name: name.clone(),
            env: entry.env.clone(),
            env_allowlist: config.security.env_allowlist.clone(),
        };

        // Captured before the config moves into the client: durable
        // grants key on it, so an approval for `mcp__{name}__*` stops
        // matching once this server name is repointed at a different
        // command, url or environment.
        //
        // The process cwd, not the project root: a stdio server is
        // spawned without `current_dir`, so that is the directory it
        // inherits and the one a bare command resolves against.
        let launch_cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let binding = agent_code_lib::tools::GrantBinding {
            digest: mcp_config.binding_fingerprint(&launch_cwd),
            cwd_sensitive: mcp_config.is_cwd_sensitive(),
        };

        let mut client = agent_code_lib::services::mcp::McpClient::new(mcp_config);
        match client.connect().await {
            Ok(()) => {
                let discovered = client.tools().to_vec();
                let client_arc = std::sync::Arc::new(tokio::sync::Mutex::new(client));
                let proxies = agent_code_lib::tools::mcp_proxy::create_proxy_tools(
                    name,
                    &discovered,
                    client_arc,
                    &binding,
                );
                let count = proxies.len();
                for proxy in proxies {
                    tool_registry.register(proxy);
                }
                tracing::info!("MCP '{name}': registered {count} tools");
            }
            Err(e) => {
                tracing::warn!("MCP '{name}': connection failed: {e}");
            }
        }
    }

    let agent_kind = detect_agent_kind();

    if cli.dump_system_prompt {
        let prompt =
            agent_code_lib::query::build_system_prompt(&tool_registry, &app_state, agent_kind);
        println!("{prompt}");
        return Ok(());
    }

    // Build the query engine (agent loop).
    let llm_for_schedule = llm.clone();
    let llm_for_consolidation = llm.clone();
    let mut engine = QueryEngine::new(
        llm,
        tool_registry,
        permission_checker,
        app_state,
        agent_code_lib::query::QueryEngineConfig {
            max_turns: cli.max_turns,
            verbose: cli.verbose,
            unattended: cli.prompt.is_some(),
            agent_kind,
        },
    );

    // Load hooks from config.
    engine.load_hooks(&config.hooks);

    // Fire the SessionStart event now that hooks are registered. Any
    // session_start hooks users have configured (audit log, warm-up,
    // environment capture) would otherwise never run.
    let _ = engine.fire_session_start_hooks().await;

    // Run memory consolidation in the background if due and feature enabled.
    if config.features.extract_memories
        && let Some(memory_dir) = agent_code_lib::memory::ensure_memory_dir()
        && agent_code_lib::memory::consolidation::should_consolidate(&memory_dir)
        && let Some(lock_path) =
            agent_code_lib::memory::consolidation::try_acquire_lock(&memory_dir)
    {
        let consolidation_llm = llm_for_consolidation;
        let consolidation_model = config.api.model.clone();
        tokio::spawn(async move {
            tracing::info!("Memory consolidation starting (background)");
            agent_code_lib::memory::consolidation::run_consolidation(
                &memory_dir,
                &lock_path,
                consolidation_llm,
                &consolidation_model,
            )
            .await;
        });
    }

    // Check background API key validation result before entering interactive mode.
    if let Some(handle) = api_key_check_handle
        && let Ok(Ok(true)) =
            tokio::time::timeout(std::time::Duration::from_millis(500), handle).await
    {
        eprintln!(
            "\nWarning: API key may be invalid (rejected by {}). \
             Run setup with `agent --api-key <key>` to update.\n",
            config.api.base_url
        );
    }

    // Install Ctrl+C handler for graceful cancellation.
    engine.install_signal_handler();

    // Handle schedule/daemon subcommands that need the LLM.
    if let Some(SubCommand::Schedule {
        action: ScheduleAction::Run { name },
    }) = &cli.command
    {
        return handle_schedule_run(name, &llm_for_schedule, &config).await;
    }
    if let Some(SubCommand::Daemon { webhook_port }) = &cli.command {
        return daemon::run_daemon(llm_for_schedule, config, *webhook_port).await;
    }

    // Serve mode: start HTTP API server.
    if cli.serve {
        return serve::run_server(engine, cli.port).await;
    }

    // ACP mode: start stdio JSON-RPC server for IDE integrations.
    if cli.acp {
        return acp::run_acp(engine).await;
    }

    // One-shot or interactive mode.
    match cli.prompt {
        Some(prompt) => {
            let exit_code = match output_fmt {
                output::OutputFormat::Json => {
                    // Structured JSONL mode: events on stdout, status on stderr.
                    let sink = output::JsonStreamSink::new(&config.api.model);
                    sink.emit_session_start(&engine.state().session_id);

                    let result = engine.run_turn_with_sink(&prompt, &sink).await;

                    let (code, cost) = match &result {
                        Ok(()) => (
                            output::ExitCode::Success as u8,
                            engine.state().total_cost_usd,
                        ),
                        Err(_) => (
                            output::ExitCode::LlmError as u8,
                            engine.state().total_cost_usd,
                        ),
                    };
                    sink.emit_session_end(cost, code);
                    code
                }
                output::OutputFormat::Text => {
                    struct StdoutSink;
                    impl agent_code_lib::query::StreamSink for StdoutSink {
                        fn on_text(&self, text: &str) {
                            print!("{text}");
                            let _ = std::io::Write::flush(&mut std::io::stdout());
                        }
                        fn on_tool_start(&self, name: &str, _: &serde_json::Value) {
                            eprintln!("[{name}]");
                        }
                        fn on_tool_result(
                            &self,
                            name: &str,
                            r: &agent_code_lib::tools::ToolResult,
                        ) {
                            if r.is_error {
                                eprintln!(
                                    "[{name} error: {}]",
                                    r.content.lines().next().unwrap_or("")
                                );
                            }
                        }
                        fn on_error(&self, e: &str) {
                            eprintln!("Error: {e}");
                        }
                    }
                    engine.run_turn_with_sink(&prompt, &StdoutSink).await?;
                    println!();
                    output::ExitCode::Success as u8
                }
            };

            // Fire SessionStop BEFORE the early exit so one-shot runs
            // that end with a non-zero code still invoke user hooks.
            let _ = engine.fire_session_stop_hooks().await;

            if exit_code != 0 {
                std::process::exit(exit_code as i32);
            }
        }
        None => {
            // The TUI owns the terminal; without a TTY on both ends
            // `enable_raw_mode()` fails with an opaque errno. Refuse up
            // front with the non-interactive alternatives instead.
            if let Some(reason) = ui::modern::non_interactive_reason_from_env() {
                anyhow::bail!(reason);
            }

            // Check for updates in the background (non-blocking).
            let update_handle = tokio::spawn(update::check_for_update());

            // Modern TUI takes ownership of the engine via Session and
            // fires SessionStop itself on clean exit.
            ui::modern::run_modern_tui(engine, cli_permissions.clone()).await?;

            // Show update notification after session ends.
            if let Ok(Some(check)) = update_handle.await {
                update::print_update_hint(&check);
            }
        }
    }

    Ok(())
}

// ---------------------------------------------------------------------------
// Schedule subcommand handlers
// ---------------------------------------------------------------------------

fn handle_schedule_list() -> anyhow::Result<()> {
    let store =
        agent_code_lib::schedule::ScheduleStore::open().map_err(|e| anyhow::anyhow!("{e}"))?;
    let schedules = store.list();

    if schedules.is_empty() {
        println!("No schedules configured.");
        println!("\nAdd one with:");
        println!("  agent schedule add \"0 9 * * *\" --prompt \"run tests\" --name daily-tests");
        return Ok(());
    }

    println!(
        "{:<20} {:<7} {:<20} {:<16} PROMPT",
        "NAME", "STATUS", "CRON", "LAST RUN"
    );
    println!("{}", "-".repeat(90));
    for s in &schedules {
        let status = if s.enabled { "active" } else { "paused" };
        let last = s
            .last_run_at
            .map(|t| t.format("%Y-%m-%d %H:%M").to_string())
            .unwrap_or_else(|| "never".into());
        let prompt = if s.prompt.len() > 30 {
            format!("{}...", &s.prompt[..27])
        } else {
            s.prompt.clone()
        };
        println!(
            "{:<20} {:<7} {:<20} {:<16} {}",
            s.name, status, s.cron, last, prompt
        );
    }
    println!("\n{} schedule(s)", schedules.len());
    Ok(())
}

fn handle_schedule_remove(name: &str) -> anyhow::Result<()> {
    let store =
        agent_code_lib::schedule::ScheduleStore::open().map_err(|e| anyhow::anyhow!("{e}"))?;
    store.remove(name).map_err(|e| anyhow::anyhow!("{e}"))?;
    println!("Removed schedule '{name}'");
    Ok(())
}

fn handle_schedule_toggle(name: &str, enabled: bool) -> anyhow::Result<()> {
    let store =
        agent_code_lib::schedule::ScheduleStore::open().map_err(|e| anyhow::anyhow!("{e}"))?;
    let mut sched = store.load(name).map_err(|e| anyhow::anyhow!("{e}"))?;
    sched.enabled = enabled;
    store.save(&sched).map_err(|e| anyhow::anyhow!("{e}"))?;
    let verb = if enabled { "enabled" } else { "disabled" };
    println!("Schedule '{name}' {verb}");
    Ok(())
}

fn handle_schedule_add(
    name: &str,
    cron: &str,
    prompt: &str,
    model: Option<&str>,
    max_cost: Option<f64>,
    max_turns: Option<usize>,
    webhook: bool,
) -> anyhow::Result<()> {
    // Validate cron expression.
    agent_code_lib::schedule::CronExpr::parse(cron)
        .map_err(|e| anyhow::anyhow!("Invalid cron expression: {e}"))?;

    let cwd = std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| ".".into());

    let webhook_secret = if webhook {
        Some(uuid::Uuid::new_v4().to_string().replace('-', ""))
    } else {
        None
    };

    let schedule = agent_code_lib::schedule::Schedule {
        name: name.to_string(),
        cron: cron.to_string(),
        prompt: prompt.to_string(),
        cwd,
        enabled: true,
        model: model.map(String::from),
        permission_mode: None,
        max_cost_usd: max_cost,
        max_turns,
        created_at: chrono::Utc::now(),
        last_run_at: None,
        last_result: None,
        webhook_secret: webhook_secret.clone(),
    };

    let store =
        agent_code_lib::schedule::ScheduleStore::open().map_err(|e| anyhow::anyhow!("{e}"))?;
    store.save(&schedule).map_err(|e| anyhow::anyhow!("{e}"))?;

    println!("Created schedule '{name}'");
    println!("  Cron: {cron}");
    println!("  Prompt: {prompt}");
    if let Some(ref secret) = webhook_secret {
        // Intentionally shown once at creation — this is the only time the
        // user sees the full secret, similar to API key provisioning flows.
        println!("  Webhook: POST /trigger?secret={secret}"); // codeql[cleartext-logging]: intentional one-time display
    }
    println!("\nStart the daemon to begin executing:");
    println!("  agent daemon");
    Ok(())
}

async fn handle_schedule_run(
    name: &str,
    llm: &Arc<dyn agent_code_lib::llm::provider::Provider>,
    config: &Config,
) -> anyhow::Result<()> {
    let store =
        agent_code_lib::schedule::ScheduleStore::open().map_err(|e| anyhow::anyhow!("{e}"))?;
    let schedule = store.load(name).map_err(|e| anyhow::anyhow!("{e}"))?;

    eprintln!("Running schedule '{name}'...\n");

    // Use a stdout sink so the user sees streaming output.
    struct StdoutSink;
    impl agent_code_lib::query::StreamSink for StdoutSink {
        fn on_text(&self, text: &str) {
            print!("{text}");
            let _ = std::io::Write::flush(&mut std::io::stdout());
        }
        fn on_tool_start(&self, name: &str, _: &serde_json::Value) {
            eprintln!("[{name}]");
        }
        fn on_tool_result(&self, name: &str, r: &agent_code_lib::tools::ToolResult) {
            if r.is_error {
                eprintln!("[{name} error: {}]", r.content.lines().next().unwrap_or(""));
            }
        }
        fn on_error(&self, e: &str) {
            eprintln!("Error: {e}");
        }
    }

    let executor = agent_code_lib::schedule::ScheduleExecutor::new(llm.clone(), config.clone());
    let outcome = executor
        .run_once(&schedule, &StdoutSink)
        .await
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    // Update last_run.
    let mut updated = schedule;
    updated.last_run_at = Some(chrono::Utc::now());
    updated.last_result = Some(agent_code_lib::schedule::storage::RunResult {
        started_at: chrono::Utc::now(),
        finished_at: chrono::Utc::now(),
        success: outcome.success,
        turns: outcome.turns,
        cost_usd: outcome.cost_usd,
        summary: outcome.response_summary.clone(),
        session_id: outcome.session_id.clone(),
    });
    let _ = store.save(&updated);

    println!();
    // Session ID is a non-secret UUID prefix shown for /resume.
    eprintln!(
        "\nDone: {} turns, ${:.4}, session {}",
        outcome.turns,
        outcome.cost_usd,
        outcome.session_id // codeql[cleartext-logging]: non-secret session ID for /resume
    );
    Ok(())
}

/// Fold `--no-sandbox` into the command-line override layer and the
/// starting project's config. Returns whether it took effect *here*.
///
/// The flag is recorded on the override layer unconditionally, and that
/// is the whole point of the split: `CliPermissionOverride` is the
/// command line, which outlives the directory the process launched in,
/// and a cross-project resume re-applies it against each destination's
/// own lock. Recording it only where the starting project permitted
/// bypasses let one locked directory disarm the operator's flag for
/// every project the session later visited — the sandbox stayed on
/// where they had asked for it off, with no second warning to say so.
///
/// The starting project's lock therefore decides only whether the
/// sandbox is disabled in *this* project, never whether the flag was
/// given.
fn record_no_sandbox(
    config: &mut agent_code_lib::config::Config,
    cli_permissions: &mut ui::modern::CliPermissionOverride,
) -> bool {
    cli_permissions.no_sandbox = true;
    if config.security.disable_bypass_permissions {
        return false;
    }
    config.sandbox.enabled = false;
    true
}

#[cfg(test)]
mod permission_mode_flag_tests {
    use super::{parse_permission_mode, record_no_sandbox};
    use agent_code_lib::config::PermissionMode;

    /// A project that forbids bypasses refuses `--no-sandbox` locally —
    /// but the flag still has to be remembered, because the session can
    /// resume into a project that permits it.
    #[test]
    fn a_locked_start_refuses_no_sandbox_without_forgetting_it() {
        let mut config = agent_code_lib::config::Config::default();
        config.security.disable_bypass_permissions = true;
        config.sandbox.enabled = true;
        let mut cli = crate::ui::modern::CliPermissionOverride::default();

        let applied = record_no_sandbox(&mut config, &mut cli);

        assert!(!applied, "a locked project let --no-sandbox take effect");
        assert!(
            config.sandbox.enabled,
            "the sandbox was disabled in a project that forbids bypasses"
        );
        assert!(
            cli.no_sandbox,
            "the operator's flag was forgotten, so every later project \
             silently keeps the sandbox on"
        );
    }

    /// The ordinary case: an unlocked start both records and applies.
    #[test]
    fn an_unlocked_start_applies_no_sandbox_and_records_it() {
        let mut config = agent_code_lib::config::Config::default();
        config.security.disable_bypass_permissions = false;
        config.sandbox.enabled = true;
        let mut cli = crate::ui::modern::CliPermissionOverride::default();

        assert!(record_no_sandbox(&mut config, &mut cli));
        assert!(!config.sandbox.enabled);
        assert!(cli.no_sandbox);
    }

    #[test]
    fn every_documented_value_parses() {
        // The help text lists these; a value that is advertised but does
        // not parse is worse than one that is simply missing.
        for (input, expected) in [
            ("ask", PermissionMode::Ask),
            ("allow", PermissionMode::Allow),
            ("deny", PermissionMode::Deny),
            ("plan", PermissionMode::Plan),
            ("accept_edits", PermissionMode::AcceptEdits),
            ("auto", PermissionMode::Auto),
        ] {
            assert_eq!(
                parse_permission_mode(input).unwrap(),
                expected,
                "value `{input}` did not parse"
            );
        }
    }

    #[test]
    fn auto_is_reachable_from_the_command_line() {
        // `auto` was absent from the match arms and fell through to the
        // catch-all, so the flag silently produced `Ask` and the mode was
        // reachable only via the TUI's Shift+Tab cycle.
        assert_eq!(parse_permission_mode("auto").unwrap(), PermissionMode::Auto);
    }

    #[test]
    fn a_typo_is_an_error_not_a_silent_downgrade() {
        let err = parse_permission_mode("alow").expect_err("typo must not be accepted");
        let msg = err.to_string();
        assert!(msg.contains("alow"), "error should quote the input: {msg}");
        assert!(
            msg.contains("accept_edits") && msg.contains("auto"),
            "error should list the supported values: {msg}"
        );
    }
}
