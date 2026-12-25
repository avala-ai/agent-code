//! Live event loop for the modern TUI.
//!
//! Owns the terminal (alt-screen + raw mode), drives [`App`], and runs
//! turns through [`Session::spawn_turn`] so drawing never blocks on the
//! engine lock.

use std::io::{Stdout, Write, stdout};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{
    DisableBracketedPaste, DisableFocusChange, DisableMouseCapture, EnableBracketedPaste,
    EnableFocusChange, EnableMouseCapture, Event, EventStream, KeyCode, KeyEvent, KeyEventKind,
    KeyModifiers, KeyboardEnhancementFlags, MouseButton, MouseEvent, MouseEventKind,
    PopKeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
};
use crossterm::execute;
use crossterm::terminal::{
    BeginSynchronizedUpdate, EndSynchronizedUpdate, EnterAlternateScreen, LeaveAlternateScreen,
    disable_raw_mode, enable_raw_mode,
};
use futures::StreamExt;

use super::resume_state::WorkScope;
use super::terminal_caps::TerminalCaps;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use tokio::sync::mpsc;

/// Second Ctrl+C within this window (on an empty prompt) quits.
const QUIT_ARM_WINDOW: Duration = Duration::from_millis(1500);

/// How many recent sessions `/resume` offers.
const SESSION_PICKER_LIMIT: usize = 50;

/// A session read from disk plus the transcript rebuilt from it: the id
/// that was asked for, the restored data, and the display items. Produced
/// on a blocking thread, applied by the event loop.
/// A loaded session, plus the destination project's policy when the
/// resume changes directory.
///
/// The policy is read in the same blocking task as the transcript, not
/// awaited from the loop: awaiting a `spawn_blocking` handle moves the
/// work off a worker but still suspends the single future that drives
/// redraws and Ctrl+C, so the freeze it was meant to fix remained.
type LoadedSession = (
    // The resume attempt this answers. Selecting A, then B, then A again
    // is three attempts, and only the third may be applied — the first
    // A's result may carry an error, or a snapshot taken before another
    // process wrote the session.
    u64,
    String,
    agent_code_lib::services::session::SessionData,
    Vec<super::app::TranscriptItem>,
    Option<Result<agent_code_lib::config::Config, String>>,
    // Destination project root when the session's cwd differs from here.
    // Resolved in the same blocking task as the config — never on the
    // event-loop future, where `git rev-parse` / a marker walk would
    // freeze redraw and Ctrl+C.
    Option<std::path::PathBuf>,
);

use agent_code_lib::config::PermissionMode;
use agent_code_lib::query::{QueryEngine, Session, TurnHandle};
use agent_code_lib::services::notifier::{NotificationKind, NotifierService};
use agent_code_lib::tools::PermissionResponse;

use super::app::App;
use super::render;
use super::sink::{ChannelSink, EngineEvent, ModernPrompter, ModernQuestionAsker};

type Term = Terminal<CrosstermBackend<Stdout>>;

/// Run the modern full-screen TUI until the user quits.
/// Whether the connected MCP proxies must be dropped when moving into a
/// project whose configuration is `after`.
///
/// Two independent reasons, either of which is enough:
///
/// * The destination asks for different servers, so the connections in
///   hand are not the ones it wants.
/// * Any connected server is **stdio**. Those are spawned without
///   `current_dir`, so the subprocess inherited the directory the process
///   was in when it started, and a bare command or relative argument
///   resolved there. After a move the connection is still rooted in the
///   project being left, however identical the two config files look —
///   which is exactly the case a textual comparison calls "the same".
///
/// Fail-closed when either side will not serialize: dropping costs a
/// restart to reconnect, keeping the wrong ones leaves another project's
/// servers reachable by the model.
fn mcp_needs_reconnect(
    before: &std::collections::HashMap<String, agent_code_lib::config::McpServerEntry>,
    after: &std::collections::HashMap<String, agent_code_lib::config::McpServerEntry>,
    after_policy: &agent_code_lib::config::SecurityConfig,
) -> bool {
    // A destination can define the same servers and still forbid them.
    // Copying its `security` into state does not stop a connected proxy
    // being dispatched — nothing consults these lists at call time — so
    // a server this project excludes has to lose its connection here or
    // it stays callable.
    let excluded = |name: &String| {
        let denied = after_policy.mcp_server_denylist.iter().any(|d| d == name);
        let not_allowed = !after_policy.mcp_server_allowlist.is_empty()
            && !after_policy.mcp_server_allowlist.iter().any(|a| a == name);
        denied || not_allowed
    };
    if before.keys().any(excluded) {
        return true;
    }
    // `command` is what makes an entry stdio; a `url` server is reached
    // over the network and does not care where we stand.
    if before.values().any(|e| e.command.is_some()) {
        return true;
    }
    match (mcp_fingerprint(before), mcp_fingerprint(after)) {
        (Some(a), Some(b)) => a != b,
        _ => true,
    }
}

/// A stable string for a set of MCP server entries, for deciding whether
/// the destination project asks for the same servers as the one being
/// left. Ordered so map iteration order cannot change the answer.
fn mcp_fingerprint(
    servers: &std::collections::HashMap<String, agent_code_lib::config::McpServerEntry>,
) -> Option<String> {
    let ordered: std::collections::BTreeMap<_, _> = servers.iter().collect();
    serde_json::to_value(&ordered)
        .ok()
        .map(|v| canonical_json(&v))
}

/// Render JSON with every object key sorted, at every depth.
///
/// Sorting only the outer map was not enough: an entry's `env` is its own
/// `HashMap` and serializes in iteration order, so two loads of identical
/// settings could fingerprint differently and disconnect working proxies
/// that then need a restart to come back. Depth matters, not just the
/// top level — and this stays correct whichever map type `serde_json` is
/// built with.
fn canonical_json(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Object(map) => {
            let sorted: std::collections::BTreeMap<&String, &serde_json::Value> =
                map.iter().collect();
            let body: Vec<String> = sorted
                .into_iter()
                .map(|(k, v)| {
                    format!(
                        "{}:{}",
                        serde_json::Value::String(k.clone()),
                        canonical_json(v)
                    )
                })
                .collect();
            format!("{{{}}}", body.join(","))
        }
        serde_json::Value::Array(items) => {
            let body: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", body.join(","))
        }
        other => other.to_string(),
    }
}

/// The project root that owns the settings `load_policy_from` will read
/// from `dir`.
///
/// Derived from the settings *file* the loader finds, not from the
/// nearest `.agent` directory: a subdirectory can hold an `.agent` with
/// only skills in it, and stopping there scoped grants and the canonical
/// team-memory check to a directory whose policy was never adopted.
/// Using the same discovery call the loader uses makes the two agree by
/// construction rather than by coincidence.
///
/// `None` when no project settings file governs `dir` — the caller then
/// falls back to git/marker detection.
fn policy_root_from_config(dir: &std::path::Path) -> Option<std::path::PathBuf> {
    // `<root>/.agent/settings.toml` → `<root>`.
    let settings = agent_code_lib::config::find_project_config_from(dir)?;
    let agent_dir = settings.parent()?;
    agent_dir.parent().map(std::path::Path::to_path_buf)
}

/// Resolve the project root that owns `dir` for a resume.
///
/// Prefer the settings file the config loader would read; otherwise the
/// single shared detector (`project_root_for` → git / markers). Called
/// only from the resume **blocking** preflight — never from the event
/// loop — so a slow mount cannot freeze redraw.
fn resolve_resume_project_root(dir: &std::path::Path) -> std::path::PathBuf {
    if let Some(root) = policy_root_from_config(dir) {
        return root;
    }
    // Same implementation the rest of the process uses. We are on a
    // blocking-pool thread; `block_on` runs the async detector without
    // inventing a second, sync copy of the walk.
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => handle.block_on(agent_code_lib::services::session_env::project_root_for(dir)),
        Err(_) => dir.to_path_buf(),
    }
}

/// Drive `work` to completion while the TUI keeps painting.
///
/// Awaiting a hook directly parks the sole event-loop future, so the
/// screen stops repainting and raw-mode Ctrl+C never reaches the code
/// that would act on it — the same freeze whichever hook it is. Terminal
/// events that arrive meanwhile are buffered and replayed on exactly the
/// path live events take.
///
/// Returns `true` if the user pressed the cancel chord while waiting.
/// Acting on that is the caller's decision: what a cancel *means* differs
/// between tearing the old session down and finishing the new one.
async fn drive_while_painting<F>(
    app: &mut App,
    term_events: &mut (impl futures::Stream<Item = std::io::Result<Event>> + Unpin),
    draw: &mut dyn FnMut(&mut App) -> anyhow::Result<()>,
    buffered: &mut std::collections::VecDeque<Event>,
    work: F,
) -> bool
where
    F: std::future::Future<Output = ()>,
{
    tokio::pin!(work);
    let mut cancelled = false;
    loop {
        tokio::select! {
            () = &mut work => break,
            maybe_ev = term_events.next() => {
                match maybe_ev {
                    Some(Ok(Event::Key(key))) if is_cancel_chord(&key) => {
                        cancelled = true;
                        app.dirty = true;
                    }
                    Some(Ok(ev)) => buffered.push_back(ev),
                    Some(Err(_)) | None => break,
                }
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(80)) => {
                app.dirty = true;
            }
        }
        if app.dirty {
            let _ = draw(app);
            app.dirty = false;
        }
    }
    cancelled
}

/// The next terminal event, taking anything buffered during work the
/// loop could not interrupt before reading the stream again.
///
/// Keeps replayed input on exactly the same path as live input, so the
/// handling never diverges between the two.
async fn next_terminal_event(
    buffered: &mut std::collections::VecDeque<Event>,
    stream: &mut (impl futures::Stream<Item = std::io::Result<Event>> + Unpin),
) -> Option<std::io::Result<Event>> {
    if let Some(ev) = buffered.pop_front() {
        return Some(Ok(ev));
    }
    stream.next().await
}

/// Whether moving from `current` to `candidate` relaxes the default.
///
/// Only used to decide what a project that forbids bypassing will accept
/// from the command line, at startup and on a cross-project resume: a
/// stricter default is always allowed through, a more permissive one is
/// refused. `Deny` and `Plan` are the strictest, then `Ask`, then the
/// edit-accepting modes, then `Allow`.
pub(crate) fn loosens(
    candidate: agent_code_lib::config::PermissionMode,
    current: agent_code_lib::config::PermissionMode,
) -> bool {
    use agent_code_lib::config::PermissionMode as M;
    fn rank(m: M) -> u8 {
        match m {
            // The checker denies the same calls in both. Read-only
            // subagents start with `--permission-mode plan`, which has to
            // keep working where the configured default is `deny`.
            M::Deny | M::Plan => 0,
            M::Ask => 1,
            M::AcceptEdits => 2,
            M::Auto => 3,
            M::Allow => 4,
        }
    }
    rank(candidate) > rank(current)
}

/// The permission policy the *operator* set on the command line.
///
/// Applied at startup on top of the file and environment layers. A
/// cross-project resume reloads those layers from the destination, so
/// without reapplying this on top, a project whose own config says
/// `allow` silently discards `--permission-mode deny` or a deny-rule
/// overlay. The CLI layer belongs to the process, not to a directory.
#[derive(Clone, Default)]
pub struct CliPermissionOverride {
    /// From `--permission-mode` / `--dangerously-skip-permissions`.
    pub default_mode: Option<agent_code_lib::config::PermissionMode>,
    /// The `[permissions]` section of `--permissions-overlay`.
    pub overlay: Option<agent_code_lib::config::PermissionsConfig>,
    /// From `--no-sandbox`. Every turn builds its executor from
    /// `state.config`, so a project reload that restored the file value
    /// silently re-enabled the sandbox the operator turned off.
    pub no_sandbox: bool,
}

impl CliPermissionOverride {
    /// Whether disabling the sandbox in this project is a change worth
    /// announcing.
    ///
    /// Warn where the flag takes effect, not only where it was typed:
    /// starting in a project that forbids bypasses emits "--no-sandbox
    /// ignored", and without this that stays the only notice the
    /// operator ever sees — describing the opposite of the security
    /// state once the session resumes somewhere the flag does apply.
    ///
    /// Only on the transition. A destination whose own config already
    /// disables the sandbox is not becoming less isolated by being
    /// resumed into, and a locked one refuses the flag outright, so
    /// neither has anything to announce.
    ///
    /// Split out from [`Self::apply`] to be testable: the warning
    /// registry de-duplicates by message, so asserting that a *new*
    /// entry appeared depends on whether some earlier test in the same
    /// binary already pushed the identical text.
    fn announces_bypass(&self, cfg: &agent_code_lib::config::Config) -> bool {
        self.no_sandbox && !cfg.security.disable_bypass_permissions && cfg.sandbox.enabled
    }

    /// Re-apply in the same order startup does: the mode first, then the
    /// overlay composed on top, so a deny rule in the overlay still wins.
    fn apply(&self, cfg: &mut agent_code_lib::config::Config) {
        // The destination's lock decides, and it decides *first*. A
        // project that sets `disable_bypass_permissions` cannot be
        // loosened by anything the process started with — neither a
        // permissive overlay nor an `Allow` carried from
        // `--dangerously-skip-permissions`. Checking after the mode had
        // been assigned blocked only half of it.
        //
        // Startup exits with an error for the same flags. Here the
        // session is already running, so a refused override is dropped
        // and the destination's own default stands.
        // A locked destination refuses overrides that *loosen* it. It is
        // not a reason to drop restrictive ones: returning early here
        // discarded `--permission-mode deny` too, which left the
        // destination's own `allow` live — the lock making the session
        // more permissive than the operator asked for is the opposite of
        // what it is for.
        let locked = cfg.security.disable_bypass_permissions;
        if self.announces_bypass(cfg) {
            agent_code_lib::services::warnings::warn(
                "Process-level sandbox disabled for this project (--no-sandbox). Tool \
                 calls are not isolated.",
            );
        }
        if self.no_sandbox && !locked {
            cfg.sandbox.enabled = false;
        }
        if let Some(mode) = self.default_mode
            && !(locked && loosens(mode, cfg.permissions.default_mode))
        {
            cfg.permissions.default_mode = mode;
        }
        // The overlay can rewrite the whole rule set, so a locked project
        // refuses it wholesale — the same call startup makes.
        if locked {
            return;
        }
        if let Some(overlay) = &self.overlay {
            cfg.permissions = agent_code_lib::services::coordinator::compose_permissions_overlay(
                &cfg.permissions,
                overlay,
            );
        }
    }
}

pub async fn run_modern_tui(
    mut engine: QueryEngine,
    cli_permissions: CliPermissionOverride,
) -> anyhow::Result<()> {
    let model = engine.state().config.api.model.clone();
    let cwd = engine.state().cwd.clone();
    let session_id = engine.state().session_id.clone();
    let base_permission_mode = engine.state().config.permissions.default_mode;
    let disable_skill_shell = engine.state().config.security.disable_skill_shell_execution;
    let show_thinking_blocks = engine.state().config.ui.show_thinking_blocks;
    let reduced_motion = engine.state().config.ui.reduced_motion;
    let initial_effort = engine.state().config.api.effort.clone();
    let notifier_config = engine.state().config.notifier.clone();
    let statusline_cfg = engine.state().config.ui.statusline.clone();

    // Apply theme so any shared color helpers still resolve.
    let engine_edit_mode = engine.state().config.ui.edit_mode.clone();
    let configured = engine.state().config.ui.theme.clone();
    let inherit_fg = engine.state().config.ui.inherit_fg;
    let theme_name = crate::ui::theme::resolve_theme(&configured);
    crate::ui::theme::init_with_options(&theme_name, &configured, inherit_fg);

    // Session notes / tips (lightweight — same as classic startup).
    agent_code_lib::memory::session_notes::init_session_notes(&session_id);

    // SessionStart already fired in main before we get here.

    // Engine → UI event channel. Created before `Session` wraps the engine
    // so the permission prompter can be installed: without one, the tool
    // executor treats `ask` decisions as auto-allow (non-interactive
    // default), which must never happen in an interactive surface.
    let (eng_tx, eng_rx) = mpsc::unbounded_channel::<EngineEvent>();
    engine.set_permission_prompter(ModernPrompter::new(eng_tx.clone()));
    // Load this project's "always allow" grants. Interactive only: a
    // non-interactive run has nobody to answer the prompt that would
    // create one, and should not silently consume grants either.
    engine.enable_persistent_grants(std::path::Path::new(&cwd));
    // Route AskUserQuestion through a UI modal instead of stdin (which would
    // hang under the alt-screen raw mode).
    engine.set_question_asker(ModernQuestionAsker::new(eng_tx.clone()));

    let session = Session::new(engine);
    let mut app = App::new_with_security(model, cwd, session_id, disable_skill_shell);
    // Constructors install defaults only; the user's file is read once
    // here so tests building Apps stay independent of machine config.
    app.keybindings = std::sync::Arc::new(crate::ui::keybindings::KeybindingRegistry::load());
    // The picker previews by mutating the global theme, so the App has to
    // remember what the user actually configured in order to revert.
    app.vi_mode = engine_edit_mode == "vi";
    app.theme_name = configured.clone();
    app.inherit_fg = inherit_fg;
    app.show_thinking_blocks = show_thinking_blocks;
    app.reduced_motion = reduced_motion;
    app.effort = initial_effort;
    app.notifier_enabled = notifier_config.enabled;
    // Surface process-level startup warnings (e.g. unknown theme id) in the
    // status bar — tracing is redirected to agent.log in the interactive
    // path, so a registry-only push would otherwise never be seen.
    if let Some(w) = agent_code_lib::services::warnings::snapshot()
        .into_iter()
        .next()
    {
        app.status_message = format!("{}: {}", w.level.label(), w.message);
    }
    // Launch surface: local doctor checks + recent sessions. Network
    // probes stay out so a slow endpoint cannot stall the first frame
    // (#557 Phase 2).
    {
        let cwd_path = std::path::Path::new(&app.cwd);
        let cfg_snapshot = session.engine().lock().await.state().config.clone();
        let checks =
            agent_code_lib::services::diagnostics::run_local(cwd_path, &cfg_snapshot).await;
        let warnings = agent_code_lib::services::startup::from_checks(&checks);
        let repo = agent_code_lib::services::git::repo_root(cwd_path).await;
        let branch = agent_code_lib::services::git::current_branch(cwd_path).await;
        let repo_branch =
            super::launch::repo_branch_label(&app.cwd, repo.as_deref(), branch.as_deref());
        let auth = super::launch::auth_label(&cfg_snapshot);
        let recent =
            agent_code_lib::services::session::list_session_summaries(super::launch::RECENT_LIMIT);
        app.launch = super::launch::LaunchSurface::ready(
            repo_branch,
            auth,
            app.mode.label(),
            &warnings,
            recent,
        );
    }
    app.statusline_enabled = statusline_cfg.enabled;
    app.statusline_template = statusline_cfg.template;
    // Construction performs no I/O; the first `notify` is what spawns.
    let mut notifier = NotifierService::new(notifier_config);

    // Restore the terminal even if the draw path panics.
    install_panic_restore_hook();
    let caps = probe_caps();
    app.caps = caps;
    // Only now does the probe result actually reach the terminal: without
    // this the Ctrl+Enter / Shift+Enter disambiguation the composer
    // advertises was detected and then never requested.
    KEYBOARD_ENHANCEMENT_WANTED.store(caps.kitty_keyboard_safe, Ordering::Relaxed);

    let mut terminal = setup_terminal()?;
    let mut term_events = EventStream::new();
    let mut draw = |app: &mut App| draw_frame(&mut terminal, app, caps);
    let result = event_loop(
        &session,
        &mut app,
        eng_tx,
        eng_rx,
        base_permission_mode,
        &cli_permissions,
        &mut notifier,
        &mut term_events,
        &mut draw,
    )
    .await;
    restore_terminal(&mut terminal)?;

    // Louder than a log line: the session is gone and `/resume` will not
    // show it.
    if let Some(e) = app.exit_save_error.as_deref() {
        eprintln!("\nWarning: this session could not be saved ({e}).");
        eprintln!("It will not appear in /resume.");
    }

    // Don't silently lose prompts queued but never sent (plan §M5).
    if !app.queue.is_empty() {
        println!("\nUnsent queued prompts:");
        for (i, p) in app.queue.iter().enumerate() {
            println!("  {}. {p}", i + 1);
        }
    }

    // SessionStop on clean exit (engine is behind the Session mutex).
    {
        let engine_arc = session.engine();
        let eng = engine_arc.lock().await;
        let _ = eng.fire_session_stop_hooks().await;
    }

    result
}

/// Read the destination project's config without committing to it.
///
/// Answers "would this project's settings parse" before anything moves —
/// a destination whose settings are broken must fail the resume while
/// refusing is still free, not after the session has been adopted.
///
/// Reads the layers *from* the directory rather than entering it. The
/// previous version chdir-ed in and back, which mutates global state for
/// every thread and, if the return trip failed, left the process inside
/// the destination while the caller believed the resume had been safely
/// refused — source hooks would then run in the destination project.
fn load_project_config(
    dir: &str,
    cli_permissions: &CliPermissionOverride,
) -> Result<agent_code_lib::config::Config, String> {
    // Policy only: this may still refuse the resume, and resolving the
    // key would run the destination's `api_key_helper` through `bash -c`
    // — a command from a project the session may never enter, executed on
    // the event-loop thread, blocking redraws and Ctrl+C while it runs.
    let mut cfg = agent_code_lib::config::Config::load_policy_from(std::path::Path::new(dir))
        .map_err(|e| e.to_string())?;
    // The command line is a layer above the files, and it belongs to the
    // process rather than to any directory. Reloading only the file and
    // environment layers would let a destination whose own config says
    // `allow` discard the operator's `--permission-mode deny`.
    cli_permissions.apply(&mut cfg);
    Ok(cfg)
}

/// Whether a restored session's directory can be entered, without
/// entering it.
///
/// Runs *before* any session state is replaced, because it is a
/// precondition of the restore rather than a step in it: if the saved
/// directory is gone, adopting the conversation anyway would leave a
/// project-A session running against project-B's cwd — the wrong-tree
/// hazard the whole cwd restore exists to prevent. `Ok(None)` means
/// there is nothing to move to.
fn check_session_cwd(
    restored_cwd: &str,
    previous_cwd: &str,
) -> Result<Option<std::path::PathBuf>, std::io::Error> {
    if restored_cwd.is_empty() || restored_cwd == previous_cwd {
        return Ok(None);
    }
    let dir = std::path::PathBuf::from(restored_cwd);
    // Deliberately does not move: the departing session's stop hooks
    // still have to run in its own directory, and shell hooks inherit
    // the process cwd. This only answers "could we", so the resume can
    // be refused before any state changes.
    let meta = std::fs::metadata(&dir)?;
    if !meta.is_dir() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::NotADirectory,
            "not a directory",
        ));
    }
    Ok(Some(dir))
}

/// Finish moving into a directory the process has already entered:
/// engine state, prompt cache (the cwd is baked into it), persistent
/// grants (per-project, so approvals from the old one must stop
/// applying) and the UI.
///
/// `project_root` is resolved **before** this is called — in the resume
/// blocking preflight — so this function does no filesystem or `git`
/// work. Awaiting detection here used to park the sole event-loop
/// future for the whole walk.
fn finish_cwd_adoption(
    app: &mut App,
    eng: &mut agent_code_lib::query::QueryEngine,
    notifier: &mut NotifierService,
    dir: &std::path::Path,
    cfg: agent_code_lib::config::Config,
    project_root: std::path::PathBuf,
) {
    let cwd = dir.display().to_string();
    eng.state_mut().cwd = cwd.clone();
    eng.reset_system_prompt_cache();
    // Everything project-scoped moves together — grants, permission root,
    // rules, tool visibility, sandbox and bypass policy, hooks — from the
    // config the caller read before any of this began. Moving a subset
    // left part of the policy answering for the project we left.
    // The *project root*, not the directory the session was saved in. A
    // session saved in `/repo/crate` belongs to the project at `/repo`,
    // and scoping grants and the canonical team-memory check to the
    // subdirectory leaves `/repo/.agent/team-memory` outside the root —
    // unprotected exactly where a resume crossed into it.
    // Keep the connected servers only when the destination asks for the
    // *same* ones. The project root is the wrong question: config
    // discovery walks up from the session directory and takes the nearest
    // `.agent/settings.toml`, so two directories in one repository can
    // resolve different MCP configuration while sharing a git root — and
    // comparing roots left the source's proxies live and callable.
    //
    // Compared by canonical serialization because the entries have no
    // `PartialEq`, and fail-closed if either side will not serialize:
    // dropping proxies costs a restart to get them back, keeping the
    // wrong ones leaves another project's servers reachable.
    let drop_mcp = mcp_needs_reconnect(
        &eng.state().config.mcp_servers,
        &cfg.mcp_servers,
        &cfg.security,
    );
    let dropped_mcp = eng.adopt_project(&project_root, cfg.clone(), drop_mcp);
    // Keyed on whether this project's servers are connected, not on how
    // many were removed: a destination that *introduces* MCP servers drops
    // nothing and still has none connected, and suppressing the notice
    // there left the user wondering why its tools were missing.
    if drop_mcp {
        let lost = if dropped_mcp > 0 {
            format!("{dropped_mcp} MCP tool(s) from the previous project are no longer available")
        } else {
            "this project's MCP servers are not connected".to_string()
        };
        app.transcript
            .push(super::app::TranscriptItem::System(format!(
                "{lost} — restart in this directory to connect its own MCP servers"
            )));
    }
    // The TUI keeps its own copies of a few policy bits, consulted
    // without going back to the engine: left at the values the process
    // started with, a project that forbids shell-executing skills
    // inherits one that allows it, and one that wants no notifications
    // keeps receiving them.
    app.disable_skill_shell = cfg.security.disable_skill_shell_execution;
    app.notifier_enabled = cfg.notifier.enabled;
    // The gate above only silences what the TUI asks for. The service
    // holds the rest of the policy — which kinds, and how long a turn
    // must run to be worth announcing — and it is built once at startup.
    notifier.reconfigure(cfg.notifier.clone());
    app.cwd = cwd;
}

fn probe_caps() -> TerminalCaps {
    let enhancement = crossterm::terminal::supports_keyboard_enhancement().unwrap_or(false);
    TerminalCaps::detect(|k| std::env::var(k).ok(), enhancement)
}

/// The only flag we request. `DISAMBIGUATE_ESCAPE_CODES` is what makes
/// Ctrl+Enter and Shift+Enter distinguishable from a plain Enter — the
/// disambiguation the composer already advertises. The richer report modes
/// change how ordinary printable keys arrive and buy nothing here, so they
/// stay off.
const KEYBOARD_ENHANCEMENT_FLAGS: KeyboardEnhancementFlags =
    KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES;

/// Set once from the capability probe: may we push the flags at all?
static KEYBOARD_ENHANCEMENT_WANTED: AtomicBool = AtomicBool::new(false);
/// Whether the flags are currently on the terminal's stack. Every teardown
/// path — normal exit, the `with_main_screen` detour, and the panic hook —
/// consults this so we pop exactly as many times as we pushed. A leaked
/// keyboard mode makes the user's shell unusable.
static KEYBOARD_ENHANCEMENT_PUSHED: AtomicBool = AtomicBool::new(false);
/// Whether the user wants mouse capture on. Default true so line selection
/// works; `/mouse` turns it off for native terminal click-drag copy.
/// Shared with `with_main_screen` so re-entry respects the choice.
static MOUSE_CAPTURE_WANTED: AtomicBool = AtomicBool::new(true);

fn push_keyboard_enhancement(out: &mut impl Write) {
    if !KEYBOARD_ENHANCEMENT_WANTED.load(Ordering::Relaxed)
        || KEYBOARD_ENHANCEMENT_PUSHED.load(Ordering::Relaxed)
    {
        return;
    }
    if execute!(
        out,
        PushKeyboardEnhancementFlags(KEYBOARD_ENHANCEMENT_FLAGS)
    )
    .is_ok()
    {
        KEYBOARD_ENHANCEMENT_PUSHED.store(true, Ordering::Relaxed);
    }
}

fn pop_keyboard_enhancement(out: &mut impl Write) {
    if !KEYBOARD_ENHANCEMENT_PUSHED.swap(false, Ordering::Relaxed) {
        return;
    }
    let _ = execute!(out, PopKeyboardEnhancementFlags);
}

fn apply_mouse_capture(out: &mut impl Write, want: bool) {
    MOUSE_CAPTURE_WANTED.store(want, Ordering::Relaxed);
    if want {
        let _ = execute!(out, EnableMouseCapture);
    } else {
        let _ = execute!(out, DisableMouseCapture);
    }
}

fn setup_terminal() -> anyhow::Result<Term> {
    enable_raw_mode()?;
    let mut out = stdout();
    // Enter alt screen and enable focus + bracketed paste + mouse capture.
    // All are consumed by the loop and disabled on exit so no `^[[I`/`^[[O`
    // (focus), paste brackets, or mouse tracking leak into the shell
    // (plan §M7/§M9). Mouse capture starts on; the user can drop it with
    // `/mouse` for native terminal selection.
    if let Err(e) = execute!(
        out,
        EnterAlternateScreen,
        EnableFocusChange,
        EnableBracketedPaste,
        EnableMouseCapture,
    ) {
        let _ = disable_raw_mode();
        return Err(e.into());
    }
    MOUSE_CAPTURE_WANTED.store(true, Ordering::Relaxed);
    // Pushed last, so it is popped first on every restore path.
    push_keyboard_enhancement(&mut out);
    let backend = CrosstermBackend::new(out);
    match Terminal::new(backend) {
        Ok(terminal) => Ok(terminal),
        Err(e) => {
            restore_stdout_modes();
            Err(e.into())
        }
    }
}

/// Undo every terminal mode we enabled, in reverse order. Idempotent and
/// used by both the normal restore and the panic hook.
fn restore_stdout_modes() {
    let mut out = stdout();
    // Reverse order: the keyboard flags went on last, so they come off first.
    pop_keyboard_enhancement(&mut out);
    let _ = execute!(
        out,
        DisableMouseCapture,
        DisableBracketedPaste,
        DisableFocusChange,
        LeaveAlternateScreen,
        crossterm::cursor::Show,
    );
    let _ = disable_raw_mode();
}

fn restore_terminal(terminal: &mut Term) -> anyhow::Result<()> {
    pop_keyboard_enhancement(terminal.backend_mut());
    execute!(
        terminal.backend_mut(),
        DisableMouseCapture,
        DisableBracketedPaste,
        DisableFocusChange,
        LeaveAlternateScreen,
    )?;
    terminal.show_cursor()?;
    disable_raw_mode()?;
    Ok(())
}

/// Temporarily leave alt-screen / raw mode so an interactive slash command
/// (picker, scrollback viewer, `$EDITOR`) can own the real terminal, then
/// re-enter the modern TUI modes.
fn with_main_screen<R>(f: impl FnOnce() -> R) -> R {
    restore_stdout_modes();
    let result = f();
    // Best-effort re-enter; draw path will recover on the next frame.
    let _ = enable_raw_mode();
    let mut out = stdout();
    let want_mouse = MOUSE_CAPTURE_WANTED.load(Ordering::Relaxed);
    let _ = execute!(
        out,
        EnterAlternateScreen,
        EnableFocusChange,
        EnableBracketedPaste,
        crossterm::cursor::Hide,
    );
    if want_mouse {
        let _ = execute!(out, EnableMouseCapture);
    }
    // `restore_stdout_modes` popped the flags for the interactive command;
    // put them back last so the teardown order stays the same.
    push_keyboard_enhancement(&mut out);
    result
}

/// Chain a panic hook that restores the terminal (raw mode off, focus/paste
/// reporting off, leave alt screen, cursor visible) before the default hook
/// prints the panic, so a panic never leaves the user's shell unusable or
/// leaking focus escape sequences.
fn install_panic_restore_hook() {
    let prev = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        restore_stdout_modes();
        prev(info);
    }));
}

/// Draw one frame, wrapped in a DEC 2026 synchronized update when the
/// terminal supports it — the tmux/VS Code flicker fix (plan §M7). The
/// begin/end are best-effort; a terminal that ignores them just renders
/// normally.
fn draw_frame(terminal: &mut Term, app: &mut App, caps: TerminalCaps) -> anyhow::Result<()> {
    if app.force_full_redraw {
        let _ = terminal.clear();
        app.force_full_redraw = false;
    }
    if caps.sync_output {
        let _ = execute!(terminal.backend_mut(), BeginSynchronizedUpdate);
    }
    // Map away the returned CompletedFrame so it doesn't hold a borrow of
    // `terminal` across the End-sync `execute!` below.
    let res = terminal.draw(|f| render::draw(f, app)).map(|_| ());
    // Stamp OSC 8 over visible hyperlinks while still inside the sync
    // region so the re-print does not flicker (#558 D3-10 / D10-12).
    if caps.osc8_hyperlinks && !app.osc8_spans.is_empty() {
        super::osc8::emit_osc8_spans(terminal.backend_mut(), &mut app.osc8_spans);
    } else {
        app.osc8_spans.clear();
    }
    if caps.sync_output {
        let _ = execute!(terminal.backend_mut(), EndSynchronizedUpdate);
    }
    res?;
    Ok(())
}

/// Core select! loop, decoupled from the real terminal so the fake_engine
/// harness (#406) can drive it: `term_events` is any stream of crossterm
/// events (the real `EventStream` in production, a scripted channel in
/// tests) and `draw` renders a frame (real alt-screen terminal in
/// production, `TestBackend` in tests). Engine/session wiring is always
/// real — tests fake the *provider*, not the loop.
#[allow(clippy::too_many_arguments)]
pub(super) async fn event_loop(
    session: &Session,
    app: &mut App,
    eng_tx: mpsc::UnboundedSender<EngineEvent>,
    mut eng_rx: mpsc::UnboundedReceiver<EngineEvent>,
    mut base_permission_mode: PermissionMode,
    cli_permissions: &CliPermissionOverride,
    notifier: &mut NotifierService,
    term_events: &mut (impl futures::Stream<Item = std::io::Result<Event>> + Unpin),
    draw: &mut dyn FnMut(&mut App) -> anyhow::Result<()>,
) -> anyhow::Result<()> {
    let mut turn: Option<TurnHandle> = None;
    let mut loop_err: Option<anyhow::Error> = None;
    // Terminal events that arrived while the loop was busy with work it
    // could not interrupt (session teardown). Replayed through the same
    // path as live events, so a slow hook delays input instead of
    // swallowing it.
    let mut pending_events: std::collections::VecDeque<Event> = std::collections::VecDeque::new();

    // Spinner animation (~12 fps) and coalescer flush deadline (~10 fps).
    // Both are only *polled* while a turn is live / text is buffered, so an
    // idle session never wakes on them.
    let mut anim_tick = tokio::time::interval(Duration::from_millis(80));
    anim_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut flush_tick = tokio::time::interval(super::stream_buffer::FLUSH_INTERVAL);
    flush_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Background tasks live in the shared `TaskManager`, which emits no
    // events, so the pane has to ask. Polled only while a turn is live or
    // rows already exist, so an idle session still never wakes — and the
    // sync only marks the frame dirty when something actually changed.
    let mut tasks_tick = tokio::time::interval(Duration::from_millis(750));
    tasks_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let task_manager = {
        let engine_arc = session.engine();
        let eng = engine_arc.lock().await;
        eng.state().task_manager.clone()
    };
    // Drill-in output reads run detached (see the select arm) and land
    // back here, so a slow filesystem never blocks the event loop.
    let (task_out_tx, mut task_out_rx) =
        tokio::sync::mpsc::unbounded_channel::<(u64, String, Result<String, String>)>();
    // `/resume` session discovery, same shape: the scan runs on a blocking
    // thread and the rows come back here (see the select arms).
    let (session_list_tx, mut session_list_rx) = tokio::sync::mpsc::unbounded_channel::<(
        u64,
        Vec<agent_code_lib::services::session::SessionSummary>,
    )>();
    // Bumped per scan so a result from a superseded `/resume` cannot
    // reset a filtered picker, or reopen one the user has already
    // dismissed or selected from.
    let mut session_scan_generation: u64 = 0;
    // Loading the *selected* session is the heavier half — a whole
    // transcript read and deserialized — so it is detached too. The
    // payload is boxed because a full conversation is far too big to pass
    // around by value in a select arm.
    #[allow(clippy::type_complexity)]
    let (resume_tx, mut resume_rx) =
        tokio::sync::mpsc::unbounded_channel::<(u64, String, Result<Box<LoadedSession>, String>)>();
    // Set while a load is in flight so the arm does not respawn it every
    // pass; `app.resume` stays `Loading` until the restore is applied,
    // which is what suppresses queue auto-dispatch in the meantime.
    // The id currently being read off-thread, not merely "a read is
    // running". A second `/resume` supersedes the first, and with a bare
    // flag the superseding load could not start until the one it
    // replaced returned — so selecting another session while the first
    // sat on an unavailable mount hung the picker behind a result nobody
    // wanted. `ResumeState` already knows which id is awaited; this says
    // which one is in flight, and the two are compared rather than
    // conflated.
    let mut loading_now: Vec<u64> = Vec::new();
    let mut resume_cap_warned = false;

    /// How many session reads may be outstanding at once.
    ///
    /// A superseded read cannot be cancelled — `spawn_blocking` owns its
    /// thread until the filesystem answers — so each supersession over an
    /// unavailable mount abandons one. Letting the newer choice start is
    /// the point; letting them accumulate without limit is not, because
    /// exhausting Tokio's blocking pool stops image encoding, session
    /// scans and every later resume too. Three is enough for ordinary
    /// re-picking and small enough that a hung mount cannot drain the
    /// pool through this path.
    const MAX_INFLIGHT_RESUME_READS: usize = 3;
    let mut pending_restore: Option<Box<LoadedSession>> = None;
    // Image attachments are read and encoded the same way: detached, with
    // the result landing in a select arm. Awaiting the work inline would
    // park this loop — the only one there is — so a workspace on a slow
    // mount would stop redraws and Ctrl+C until the read finished.
    #[allow(clippy::type_complexity)]
    let (img_tx, mut img_rx) = tokio::sync::mpsc::unbounded_channel::<(
        u64,
        u64,
        String,
        Vec<agent_code_lib::llm::message::ContentBlock>,
        Vec<String>,
    )>();
    // Identifies the encode in flight, if any: the turn it belongs to must
    // not start without it, and a second one must not be queued behind it.
    // A cancel forgets the id rather than waiting — the read cannot be
    // stopped, so its result is recognised as stale when it lands and the
    // staged turn is released immediately.
    let mut encode_seq = 0u64;
    let mut active_encode: Option<u64> = None;
    // The conversation the loop last saw, so a `/clear`, `/resume` or
    // `/rewind` can be noticed the moment it happens rather than when a
    // read that may never finish comes back.
    let mut seen_epoch = app.conversation_epoch;
    // Seed the pane once so tasks adopted from a previous process show
    // before the first turn arms the periodic poll.
    app.sync_background_tasks(manager_rows(&task_manager).await);

    // Sync SessionMode with the engine when it changes.
    let mut last_mode = app.mode;
    let mut quit_armed_at: Option<Instant> = None;

    loop {
        // Apply a mode change to the engine. `apply_live_mode` updates the
        // lock-free live plan flag + PermissionChecker default, so the change
        // takes effect at the executor's next decision point *even mid-turn*
        // while the turn task holds the engine mutex (the exact bug the API
        // was built to close). The AppState sync is best-effort for observers.
        // The mode→permission policy lives entirely in `SessionMode`
        // (`permission_hint`); the loop just applies it — no per-mode
        // special-cases here.
        // Not while a resume is outstanding: this would push the new mode
        // onto the conversation being replaced. The choice is not lost —
        // the restore replays it on top of the restored session, since a
        // toggle made after picking is the user's newest instruction.
        if (app.mode != last_mode || app.mode_chosen) && app.resume.allows(WorkScope::Session) {
            apply_mode_to_engine(session, app.mode, base_permission_mode);
            last_mode = app.mode;
            app.mode_chosen = false;
            app.dirty = true;
        }

        // Apply deferred `/model` (list or set). try_lock so a mid-turn
        // switch does not block the UI; if the turn holds the mutex we
        // retry on the next loop iteration.
        // Everything below that mutates *session* state is held while a
        // resume is outstanding. The load is asynchronous, so without this
        // a `/clear`, `/model`, bridged slash command or `!cmd` submitted
        // during the load would run against the conversation being
        // replaced — reporting success, and then having its effect (and
        // the transcript recording it) wiped by the restore. Each of these
        // handlers is already "apply when possible", so they simply run
        // once the restored session is in place. `/theme` is exempt: it is
        // global UI state, not session state.
        if let Some(action) = app.take_pending_model() {
            let engine_arc = session.engine();
            match engine_arc.try_lock() {
                Ok(mut eng) => {
                    let current = eng.state().config.api.model.clone();
                    let base_url = eng.state().config.api.base_url.clone();
                    let mut next_model: Option<String> = None;
                    let mut next_effort: Option<Option<String>> = None;
                    app.apply_model_action(
                        action,
                        &current,
                        &base_url,
                        |name| next_model = Some(name),
                        |effort| next_effort = Some(effort),
                    );
                    if let Some(name) = next_model {
                        eng.state_mut().config.api.model = name;
                    }
                    if let Some(effort) = next_effort {
                        eng.state_mut().config.api.effort = effort;
                    }
                }
                Err(_) => {
                    app.work.stage_model(action);
                }
            }
        }

        // Mirror a `/theme` selection into the engine config and persist
        // it, so `/config` agrees with the screen and the choice survives
        // a restart. The global theme was already switched by the picker.
        if let Some(theme_id) = app.pending_theme.take() {
            match session.engine().try_lock() {
                Ok(mut eng) => {
                    eng.state_mut().config.ui.theme = theme_id.clone();
                    // Not fatal: the theme is already live either way.
                    if let Err(e) = crate::ui::onboarding::persist_theme(&theme_id) {
                        app.status_message = format!("theme applied, not saved: {e}");
                    }
                }
                Err(_) => app.pending_theme = Some(theme_id),
            }
        }

        // Apply a `/mouse` toggle: Enable/Disable must hit the live
        // backend. The event loop has no terminal handle — write the
        // mode switch to stdout, which is the same stream crossterm
        // already owns for the alt screen.
        {
            let want = app.mouse_capture;
            if want != MOUSE_CAPTURE_WANTED.load(Ordering::Relaxed) {
                apply_mouse_capture(&mut stdout(), want);
                app.dirty = true;
            }
        }

        // Open a picker whose rows landed while a HITL modal was up.
        app.retry_session_picker();

        // Apply a session loaded off-thread (see the resume select arms):
        // engine state, the visible transcript, *and* every App mirror, so
        // the header, the mode badge and `/cost` describe what was
        // actually restored.
        //
        // Gated on `turn.is_none()`, not just on the engine mutex being
        // free. A finishing turn releases the mutex before the reaper
        // below takes its handle, drains its trailing events and flushes
        // its buffered text — all of which would land in the transcript
        // we just replaced, against the conversation we just discarded.
        // Waiting for the reap is the only ordering that cannot interleave.
        if turn.is_none()
            && let Some(loaded) = pending_restore.take()
        {
            let (generation, id, data, items, loaded_cfg, loaded_project_root) = *loaded;
            // Superseded by a newer selection made while this one was
            // still loading: drop it, the load arm fetches the new one.
            if app.resume.is_awaiting(generation) {
                match session.engine().try_lock() {
                    Ok(probe) => {
                        // The probe only answers "is the engine free right
                        // now"; the `Err` arm re-queues the restore for a
                        // later pass. Release it before any `await`: the
                        // hooks below need the lock themselves, and a
                        // guard held across an await is how this loop
                        // deadlocked before.
                        drop(probe);
                        // Enter the session's directory first. It is a
                        // precondition, not a step: everything below
                        // replaces the conversation, and adopting one
                        // whose directory we could not enter leaves a
                        // project-A session running against project-B's
                        // cwd — the wrong-tree hazard this restore exists
                        // to prevent. Refuse the whole resume instead.
                        let previous_cwd = session.engine().lock().await.state().cwd.clone();
                        // Phase A — everything that can fail, before
                        // anything is touched. A directory that cannot be
                        // entered and settings that will not parse are
                        // both reasons to refuse the resume while
                        // refusing is still free.
                        // Already read, in the same blocking task as the
                        // transcript — nothing here touches the
                        // filesystem, so the loop was never suspended
                        // waiting for it.
                        let destination_cfg = match loaded_cfg {
                            None => None,
                            Some(Ok(cfg)) => Some(cfg),
                            Some(Err(e)) => {
                                app.status_message.clear();
                                app.transcript
                                    .push(super::app::TranscriptItem::Error(format!(
                                        "could not resume {id}: its project settings could \
                                             not be read ({e}) — staying in {previous_cwd}"
                                    )));
                                app.cancel_deferred_resume_work(
                                    "cancelled — held for a session whose settings could not be read:",
                                );
                                app.resume.settle();
                                app.dirty = true;
                                continue;
                            }
                        };
                        // Provider identity is stamped on save from the
                        // *resolved* engine config and compared to the
                        // *resolved* running config — never to the
                        // destination project's raw file (that comparison
                        // is unsound; see #537).
                        {
                            let engine_arc = session.engine();
                            let eng = engine_arc.lock().await;
                            let api = &eng.state().config.api;
                            let provider_check =
                                agent_code_lib::services::session::check_provider_for_resume(
                                    &data,
                                    &api.base_url,
                                    api.auth_mode,
                                );
                            drop(eng);
                            match provider_check {
                                Ok(agent_code_lib::services::session::ProviderResume::Unknown) => {
                                    app.transcript.push(super::app::TranscriptItem::System(
                                        "session has no provider fingerprint \
                                             (saved before this was recorded) — \
                                             continuing on the running provider"
                                            .into(),
                                    ));
                                }
                                Ok(agent_code_lib::services::session::ProviderResume::Match) => {}
                                Err(msg) => {
                                    app.status_message.clear();
                                    app.transcript.push(super::app::TranscriptItem::Error(
                                        format!("could not resume {id}: {msg}"),
                                    ));
                                    app.cancel_deferred_resume_work(
                                        "cancelled — held for a session whose provider does not match:",
                                    );
                                    app.resume.settle();
                                    app.dirty = true;
                                    continue;
                                }
                            }
                        }
                        let entered = match check_session_cwd(&data.cwd, &previous_cwd) {
                            Ok(dir) => dir,
                            Err(e) => {
                                app.status_message.clear();
                                app.transcript
                                    .push(super::app::TranscriptItem::Error(format!(
                                        "could not resume {id}: its directory {} cannot be \
                                         entered ({e}) — staying in {previous_cwd}",
                                        data.cwd
                                    )));
                                // Same order as a failed load: release the
                                // work held for a swap that is not going to
                                // happen before the gate opens, or it lands
                                // on the conversation being kept.
                                app.cancel_deferred_resume_work("cancelled — held for a session whose directory could not be entered:");
                                app.resume.settle();
                                app.dirty = true;
                                continue;
                            }
                        };
                        // SessionStop for the session being *left*, while
                        // the engine still describes it — the hook context
                        // is built from engine state, so firing after the
                        // swap would report the restored id as having
                        // stopped. Without this, consumers saw
                        // SessionStart(old) followed by SessionStop(new)
                        // and no lifecycle at all for the restored session.
                        {
                            let engine_arc = session.engine();
                            // Teardown runs as its own task and the loop
                            // keeps painting while it does. Awaiting the
                            // hooks here suspended the single future that
                            // drives redraws and input, so a slow
                            // `SessionStop` hook froze the TUI — including
                            // the Ctrl+C that would have escaped it — for
                            // up to the hook timeout.
                            //
                            // Keys that arrive meanwhile are buffered, not
                            // dropped: the loop replays them from
                            // `pending_events` as soon as it is free, so
                            // the only cost of a slow hook is that input
                            // lands late rather than vanishing.
                            // The token the hooks will run under, taken
                            // before the task starts so the loop can
                            // cancel it. Buffering Ctrl+C here would make
                            // the chord arrive *after* the restore it was
                            // meant to stop, where it would arm quit or
                            // act on the session the user never chose.
                            let (teardown_tx, teardown_rx) = tokio::sync::oneshot::channel();
                            let quiesce = tokio::spawn(async move {
                                let mut eng = engine_arc.lock().await;
                                // A cancelled turn leaves `cancel`
                                // cancelled until the next `begin_turn`,
                                // and `run_hooks` refuses a cancelled
                                // scope — so resuming after a cancel would
                                // have dropped both lifecycle events,
                                // which is precisely when a teardown hook
                                // matters most. No turn is in flight here,
                                // so renewing is safe.
                                eng.renew_cancel_scope();
                                // Hand the scope out before running
                                // anything under it.
                                let _ = teardown_tx.send(eng.cancel_token());
                                let _ = eng.fire_session_stop_hooks().await;
                            });
                            tokio::pin!(quiesce);
                            let teardown_scope = teardown_rx.await.ok();
                            let mut teardown_cancelled = false;
                            loop {
                                tokio::select! {
                                    done = &mut quiesce => {
                                        if let Err(e) = done {
                                            tracing::warn!("session teardown task failed: {e}");
                                        }
                                        break;
                                    }
                                    maybe_ev = term_events.next() => {
                                        match maybe_ev {
                                            Some(Ok(Event::Key(key))) if is_cancel_chord(&key) => {
                                                // Acted on now, not queued:
                                                // this is the escape from a
                                                // hook that will not finish.
                                                teardown_cancelled = true;
                                                if let Some(scope) = &teardown_scope {
                                                    scope.cancel();
                                                }
                                                app.status_message =
                                                    "cancelling resume…".to_string();
                                                app.dirty = true;
                                            }
                                            Some(Ok(ev)) => pending_events.push_back(ev),
                                            Some(Err(_)) | None => break,
                                        }
                                    }
                                    _ = tokio::time::sleep(
                                        std::time::Duration::from_millis(80),
                                    ) => {
                                        app.dirty = true;
                                    }
                                }
                                if app.dirty {
                                    let _ = draw(app);
                                    app.dirty = false;
                                }
                            }
                            if teardown_cancelled {
                                // The user asked to stop while the old
                                // session was being torn down. Its hooks
                                // did not all run, so continuing would
                                // adopt the destination on top of a
                                // half-quiesced session — and it is not
                                // what was asked for. Nothing has moved
                                // yet, so refusing is still clean.
                                app.status_message.clear();
                                app.transcript
                                    .push(super::app::TranscriptItem::System(format!(
                                        "resume of {id} cancelled — staying here"
                                    )));
                                let engine_arc = session.engine();
                                // Painted through like the rest: the user
                                // has just pressed Ctrl+C, and freezing on
                                // the frame that acknowledges it is the
                                // worst moment to stop redrawing. A second
                                // cancel here changes nothing — the resume
                                // is already being refused.
                                let _ = drive_while_painting(
                                    app,
                                    term_events,
                                    draw,
                                    &mut pending_events,
                                    async {
                                        let mut eng = engine_arc.lock().await;
                                        // The scope Ctrl+C just cancelled
                                        // is the one these would run
                                        // under, so without a fresh one
                                        // `run_hooks` rejects every
                                        // compensating start before it
                                        // begins — leaving whatever an
                                        // already-completed SessionStop
                                        // tore down still down, for a
                                        // session the user is keeping.
                                        eng.renew_cancel_scope();
                                        let _ = eng.fire_session_start_hooks().await;
                                    },
                                )
                                .await;
                                app.cancel_deferred_resume_work(
                                    "cancelled — held for a resume that could not be applied:",
                                );
                                app.resume.settle();
                                app.dirty = true;
                                continue;
                            }
                            let engine_arc = session.engine();
                            let mut eng = engine_arc.lock().await;
                            // Also here, and for the same reason: this
                            // tears down the departing session — grants,
                            // `/add-dir` paths, the prompt cache, the
                            // extraction cursor, the denial tracker — and
                            // notifies watchers about the directories it
                            // is dropping. Those hooks inherit the process
                            // cwd, so running it after the move fired
                            // project A's teardown inside project B while
                            // its context still named project A.
                            // Only the notification here: shell hooks
                            // inherit the process cwd, so watchers have to
                            // hear about the dropped `/add-dir` paths
                            // before the move. Clearing the state waits
                            // until the move has actually succeeded.
                            eng.notify_working_set_dropped().await;
                        }
                        // Only now move. Shell hooks inherit the process
                        // directory, so entering the destination before
                        // the stop hooks ran executed project A's
                        // teardown — a formatter, a cleanup, an
                        // auto-commit — inside project B.
                        //
                        // The check above already refused a directory
                        // that cannot be entered, so this fails only if
                        // it disappeared in between; refuse the resume
                        // then too rather than continuing half-moved.
                        if let Some(dir) = entered.as_deref()
                            && let Err(e) = std::env::set_current_dir(dir)
                        {
                            app.status_message.clear();
                            app.transcript
                                .push(super::app::TranscriptItem::Error(format!(
                                    "could not resume {id}: its directory {} became unavailable \
                                 ({e}) — staying in {previous_cwd}",
                                    data.cwd
                                )));
                            // The working set was announced as dropped
                            // before the move, so every watcher has been
                            // told to stop tracking directories this
                            // session still uses. Announce them back.
                            // Both painted through, like every other hook
                            // on this path: these run user shell commands,
                            // and a slow one here froze the UI on the very
                            // screen that is reporting a failure. The
                            // session is being kept either way, so a
                            // cancel is honoured afterwards.
                            let engine_arc = session.engine();
                            if drive_while_painting(
                                app,
                                term_events,
                                draw,
                                &mut pending_events,
                                async {
                                    let mut eng = engine_arc.lock().await;
                                    // The working set was announced as
                                    // dropped before the move, so every
                                    // watcher was told to stop tracking
                                    // directories this session still uses.
                                    eng.notify_working_set_restored().await;
                                    // And the kept session was told it
                                    // stopped: start it again so the
                                    // lifecycle stays paired, under a
                                    // fresh scope in case a cancel during
                                    // teardown left the old one cancelled.
                                    eng.renew_cancel_scope();
                                    let _ = eng.fire_session_start_hooks().await;
                                },
                            )
                            .await
                            {
                                app.cancel_requested = true;
                            }
                            app.cancel_deferred_resume_work("cancelled — held for a session whose directory became unavailable:");
                            app.resume.settle();
                            app.dirty = true;
                            continue;
                        }
                        let engine_arc = session.engine();
                        let mut eng = engine_arc.lock().await;
                        // Phase D — committed. The move succeeded, so the
                        // departing session's conversation-scoped state
                        // can go: grants, `/add-dir` paths, the prompt
                        // cache, the extraction cursor, the denial
                        // tracker. Doing this before the move meant a
                        // failed move left the session the user keeps
                        // already torn down.
                        eng.reset_for_session_swap().await;
                        // A mode toggled after the session was picked but
                        // before it loaded is the user's newest explicit
                        // instruction, so it is replayed on top of the
                        // restored mode rather than silently reverted.
                        // What the user actually chose, not what differs
                        // from the mode we last applied: re-picking the
                        // mode already showing is still an instruction,
                        // and inferring it from inequality discarded it.
                        let user_mode =
                            (app.mode_chosen || app.mode != last_mode).then_some(app.mode);
                        let turns = data.turn_count;
                        // The conversation being left, counted while the
                        // engine still holds it. Read here rather than
                        // mirrored on `App`: a mirror has to be refreshed
                        // at every seam that rewrites history — `/clear`,
                        // `/rewind`, `/snip`, a completed turn — and the
                        // one that gets forgotten stamps a cached view
                        // with a count the conversation no longer has.
                        let outgoing_len = eng.state().messages.len();
                        // Write the conversation being left before its
                        // messages are replaced in place below. Exit saves
                        // whatever is loaded *then*, so without this a
                        // session worked in and then resumed away from is
                        // never written at all — and an existing one loses
                        // everything added since it was opened.
                        if let Err(e) = persist_loaded_session(&eng) {
                            app.transcript
                                .push(super::app::TranscriptItem::System(format!(
                                    "could not save the session being left: {e}"
                                )));
                            app.dirty = true;
                        }
                        {
                            let st = eng.state_mut();
                            // Identity moves with the conversation. Left alone,
                            // the engine keeps saving this restored transcript
                            // over the *previous* session's file (and reports
                            // the old id to hooks and telemetry) while the
                            // header claims the restored one.
                            st.session_id = id.clone();
                            st.messages = data.messages;
                            st.turn_count = data.turn_count;
                            st.total_cost_usd = data.total_cost_usd;
                            // Replace the whole Usage, not two fields of
                            // it: the cache-token counters are not saved
                            // in a session, so assigning piecemeal left
                            // the discarded conversation's cache figures
                            // adding into the restored session's `/cost`.
                            st.total_usage = agent_code_lib::llm::message::Usage {
                                input_tokens: data.total_input_tokens,
                                output_tokens: data.total_output_tokens,
                                ..Default::default()
                            };
                            if !data.model.is_empty() {
                                st.config.api.model = data.model.clone();
                            }
                        }
                        // "Allow for this session" grants belong to the
                        // conversation they were given in. The engine is
                        // reused across the swap, so without this the
                        // resumed session inherits approvals the user
                        // never gave it and the executor skips the ask.
                        // Built after the reset so `effort` is the value
                        // the engine actually ends up with, not the one
                        // the discarded conversation had chosen.
                        let restored = super::session_picker::RestoredState {
                            id: id.clone(),
                            model: data.model.clone(),
                            turn_count: data.turn_count,
                            tokens_in: data.total_input_tokens,
                            tokens_out: data.total_output_tokens,
                            cost_usd: data.total_cost_usd,
                            plan_mode: data.plan_mode,
                            effort: eng.state().config.api.effort.clone(),
                        };
                        // A resume rewrites history like `/rewind` and
                        // `/snip` do, so it goes through the same seam:
                        // bump the epoch (disowning anything the previous
                        // conversation still has in flight) and rebuild
                        // the checklist from the messages just restored,
                        // or the pane keeps showing the old session's
                        // work.
                        app.adopt_restored_todos(&eng.state().messages);
                        app.restore_transcript(
                            items,
                            &id,
                            turns,
                            eng.state().messages.len(),
                            outgoing_len,
                        );
                        let stored_mode = app.adopt_restored_session(&restored);
                        let mode = user_mode.unwrap_or(stored_mode);
                        app.mode = mode;
                        // Keep the loop's mode tracker in step, or the
                        // gate at the top would re-apply (or, worse,
                        // silently skip) the mode we are about to install.
                        last_mode = mode;
                        // The choice has now been honoured, so it is no
                        // longer pending; leaving it set would re-apply it
                        // on the next pass and block the engine sync.
                        app.mode_chosen = false;
                        let plan = mode == super::mode::SessionMode::Plan;
                        eng.state_mut().plan_mode = plan;
                        // Live handles, not just the config copy: the
                        // permission-checker default has to move with the
                        // restored plan flag, or a resumed plan session
                        // answers permission checks as the old one did.
                        // The destination's default decides unmatched tools
                        // from here on, and it has to be in place *before*
                        // the hint is derived: computing it from the old
                        // base and updating afterwards left the live
                        // checker on the previous project's default with
                        // nothing to correct it later.
                        if entered.is_some()
                            && let Some(cfg) = destination_cfg.as_ref()
                        {
                            base_permission_mode = cfg.permissions.default_mode;
                        }
                        let hint = mode.permission_hint().unwrap_or(base_permission_mode);
                        session.apply_live_mode(plan, hint);
                        eng.state_mut().config.permissions.default_mode = hint;
                        // Move with it, the same way `/cd` does: process
                        // cwd, engine state, prompt cache (the cwd is baked
                        // in), and persistent grants (they are per-project,
                        // so approvals from the old one must stop applying).
                        //
                        // All or nothing: if the directory cannot be entered
                        // the engine keeps the cwd the process is actually
                        // in, and says so. Claiming a directory we did not
                        // move to is what would resolve paths against the
                        // wrong tree.
                        if let Some(dir) = entered.as_deref()
                            && let Some(cfg) = destination_cfg.clone()
                        {
                            // Root was resolved in the blocking preflight.
                            // Fall back to the session directory only if
                            // the load path somehow omitted it — never
                            // re-detect here, where a hung git freezes
                            // the loop.
                            let project_root = loaded_project_root
                                .clone()
                                .unwrap_or_else(|| dir.to_path_buf());
                            finish_cwd_adoption(app, &mut eng, notifier, dir, cfg, project_root);
                            // Fired here rather than inside, so the loop
                            // can keep painting through a slow watcher
                            // hook. A cancel during it is noted and
                            // honoured after: the move has already
                            // happened, so there is nothing to refuse.
                            if drive_while_painting(
                                app,
                                term_events,
                                draw,
                                &mut pending_events,
                                async {
                                    let _ =
                                        eng.fire_cwd_changed_hooks(&previous_cwd, "resume").await;
                                },
                            )
                            .await
                            {
                                app.cancel_requested = true;
                            }
                        }
                        app.resume.settle();
                        drop(eng);
                        // SessionStart for the session just restored, now
                        // that the engine describes it. Paired with the
                        // SessionStop above, a resume reads as one session
                        // ending and another beginning — which is what
                        // per-session setup (watchers, audit) keys off.
                        // Painted through for the same reason the teardown
                        // is: a slow setup hook here froze the restored
                        // session's first frame and its Ctrl+C with it.
                        // A cancel is honoured after — the session is
                        // already installed, so there is nothing to undo.
                        if drive_while_painting(
                            app,
                            term_events,
                            draw,
                            &mut pending_events,
                            async {
                                let eng = engine_arc.lock().await;
                                let _ = eng.fire_session_start_hooks().await;
                            },
                        )
                        .await
                        {
                            app.cancel_requested = true;
                        }
                        // Restart the loop so the handlers *above* this one
                        // get their turn now that the resume gate is open.
                        // They have already been passed this iteration, and
                        // `select!` below has no readiness condition for a
                        // pending `/model`, so it would sit unapplied until
                        // some unrelated key or engine event arrived.
                        continue;
                    }
                    // A turn holds the mutex; retry next iteration rather
                    // than half-applying the resume.
                    Err(_) => {
                        pending_restore = Some(Box::new((
                            generation,
                            id,
                            data,
                            items,
                            loaded_cfg,
                            loaded_project_root,
                        )))
                    }
                }
            }
        }

        // `/vim` and `/emacs` change config through the command bridge,
        // so the composer picks the change up here rather than only at
        // startup — "takes effect next session" was the old lie. The
        // bridge itself syncs again once the command has run; this pass
        // catches any other writer of `ui.edit_mode`.
        if let Ok(eng) = session.engine().try_lock() {
            let edit_mode = eng.state().config.ui.edit_mode.clone();
            drop(eng);
            sync_edit_mode(app, &edit_mode);
        }

        // Apply a deferred `/clear` to the engine conversation (classic
        // parity). try_lock like `/model`: if a turn holds the mutex we
        // retry next iteration (the live atomic state is unaffected).
        if app.work.clear_staged()
            && let Ok(mut eng) = session.engine().try_lock()
            && app.claim_pending_clear()
        {
            eng.state_mut().messages.clear();
            // `submit` already cleared the view, but a `/clear` held back
            // for a resume lands *after* the restore repainted the
            // screen. Without this the restored history stays on display
            // in front of a conversation the engine just emptied.
            app.clear_transcript_view();
            // `submit` already did this, but a resume applied in between
            // rebuilt the checklist from the restored conversation — and
            // this clear is emptying that conversation too.
            app.new_conversation();
            app.status_message = "context cleared".into();
            app.dirty = true;
        }

        // Full classic slash-command bridge (stdout captured → transcript).
        // Run off the async worker via `block_in_place`: many slash arms call
        // `Handle::block_on` / spawn+join, which panic if invoked directly on
        // a Tokio worker without parking it first.
        if let Some(slash) = app.take_pending_slash() {
            match session.engine().try_lock() {
                Ok(mut eng) => {
                    let interactive = crate::commands::is_interactive_slash(&slash);
                    let real_tty = crate::commands::needs_real_tty_stdout(&slash);
                    // Always park the worker: slash arms may call
                    // `Handle::block_on` (e.g. cwd hooks) even after leaving
                    // the alt-screen.
                    let (result, captured) = tokio::task::block_in_place(|| {
                        if interactive {
                            // Leave alt-screen/raw mode so pickers, scrollback
                            // viewer, $EDITOR, and y/N prompts own the real
                            // terminal.
                            with_main_screen(|| {
                                if real_tty {
                                    // `$EDITOR` needs isatty; theme/model/
                                    // session pickers bail unless
                                    // stdout().is_terminal(). Never redirect
                                    // fd 1 to a pipe for these.
                                    let r = crate::commands::execute(&slash, &mut eng);
                                    (r, String::new())
                                } else {
                                    // y/N prompts: tee so the Proceed?/Cancel
                                    // lines still reach the modern transcript.
                                    crate::stdout_capture::capture_stdout_tee(|| {
                                        crate::commands::execute(&slash, &mut eng)
                                    })
                                }
                            })
                        } else {
                            crate::stdout_capture::capture_stdout(|| {
                                crate::commands::execute(&slash, &mut eng)
                            })
                        }
                    });
                    apply_command_result(app, result, &captured, &slash);
                    // Keep TUI header/path and `!` shell in sync with engine
                    // after `/cd` (and any other cwd-changing command).
                    app.cwd = eng.state().cwd.clone();
                    // Same for `/color`: the arm re-inits the palette and
                    // updates the config, but only the app knows what the
                    // theme picker should treat as current.
                    let configured = eng.state().config.ui.theme.clone();
                    app.sync_theme_from_config(&configured);
                    // And for `/vim` and `/emacs`: the loop-level check
                    // ran before this command executed, so without a
                    // second look the very next key would be routed with
                    // the mode the user just changed away from.
                    let edit_mode = eng.state().config.ui.edit_mode.clone();
                    sync_edit_mode(app, &edit_mode);
                    // `/resume`, the session picker, `/rewind` and
                    // `/snip` all replace or rewrite the message history.
                    // The checklist is cached in the App, so rebuild it
                    // from whatever messages are now in play — otherwise
                    // the pane keeps describing a plan the history no
                    // longer contains. Reading the messages back (rather
                    // than just clearing) also means a *failed* resume
                    // leaves the current checklist intact, since the
                    // messages it reads are still the current ones.
                    //
                    // Bump the epoch first: the turn that was running
                    // when the command was queued may still have events
                    // in flight, and they are drained *after* this point
                    // in the loop. Disowning them by epoch is what stops
                    // the old plan from landing on top of the rebuild.
                    if crate::commands::slash_rewrites_conversation(&slash) {
                        app.new_conversation();
                        app.todos = super::tasks::todos_from_messages(&eng.state().messages);
                    }
                    if interactive {
                        app.force_full_redraw = true;
                    }
                    app.dirty = true;
                    drop(eng);
                    // The command may have mutated the TaskManager
                    // (`/tasks kill`, `/tasks clear`): refresh the pane
                    // now, because the gated poll can be parked when
                    // every listed task is already terminal.
                    let rows = manager_rows(&task_manager).await;
                    app.sync_background_tasks(rows);
                }
                Err(_) => {
                    // Turn holds the lock — retry next loop.
                    app.work.stage_slash(slash);
                }
            }
        }

        // `!cmd` shell passthrough (classic parity).
        if let Some(cmd) = app.take_pending_shell() {
            match session.engine().try_lock() {
                Ok(mut eng) => {
                    use agent_code_lib::services::shell_passthrough;
                    use std::sync::{Arc, Mutex};
                    // Prefer engine cwd (source of truth after `/cd`).
                    app.cwd = eng.state().cwd.clone();
                    let cwd = std::path::PathBuf::from(&app.cwd);
                    let lines: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
                    let out_l = lines.clone();
                    let err_l = lines.clone();
                    match shell_passthrough::run_and_capture(
                        &cmd,
                        &cwd,
                        move |line| {
                            if let Ok(mut g) = out_l.lock() {
                                g.push(line.to_string());
                            }
                        },
                        move |line| {
                            if let Ok(mut g) = err_l.lock() {
                                g.push(format!("[stderr] {line}"));
                            }
                        },
                    ) {
                        Ok(output) => {
                            if let Ok(g) = lines.lock() {
                                for line in g.iter() {
                                    app.transcript
                                        .push(super::app::TranscriptItem::System(line.clone()));
                                }
                            }
                            // Also show truncated capture if streaming missed.
                            if !output.text.is_empty() {
                                let preview: String = output.text.chars().take(500).collect();
                                if lines.lock().map(|g| g.is_empty()).unwrap_or(true) {
                                    app.transcript
                                        .push(super::app::TranscriptItem::System(preview));
                                }
                            }
                            if let Some(msg) =
                                shell_passthrough::build_context_message(&cmd, &output)
                            {
                                eng.state_mut().push_message(msg);
                            }
                            app.status_message = format!("! done · exit {:?}", output.exit_code);
                        }
                        Err(e) => {
                            app.transcript.push(super::app::TranscriptItem::Error(e));
                        }
                    }
                    app.dirty = true;
                }
                Err(_) => {
                    app.work.stage_shell(cmd);
                }
            }
        }

        // A replaced conversation invalidates a read in flight at once:
        // waiting for it would hold every prompt in the new conversation
        // behind an encode that belongs to a conversation nobody is
        // looking at any more.
        if app.conversation_epoch != seen_epoch {
            seen_epoch = app.conversation_epoch;
            if active_encode.take().is_some() {
                app.abandon_staged_attachments();
            }
        }
        // A picker accept can abandon an encode without the conversation
        // having changed yet — the restore may still fail, and the epoch
        // only moves when one succeeds. Dropping the id here is what
        // makes the `img_rx` arm treat the result as belonging to nobody.
        if std::mem::take(&mut app.encode_abandoned) && active_encode.take().is_some() {
            app.abandon_staged_attachments();
        }

        // A prompt that was held aside for a turn that has since gone can
        // send now, with the blocks it was already encoded with. Not while
        // a resume is outstanding: it would be staged against the
        // conversation the restore is about to replace.
        if turn.is_none() && active_encode.is_none() && app.resume.allows(WorkScope::Session) {
            app.rearm_deferred_prompt();
        }

        // Hand a prompt's images to the blocking pool. The descriptors were
        // opened when their mentions were validated, so nothing is resolved
        // here; the result comes back through `img_rx` and re-arms the
        // prompt, which keeps this loop free to redraw and to take a Ctrl+C
        // while a slow mount is being read.
        //
        // Gated on the resume state for the same reason the turn start
        // below is: taking the prompt here would encode it for the
        // conversation being thrown away.
        if turn.is_none()
            && active_encode.is_none()
            && !app.pending_images.is_empty()
            && let Some(submission) = app.take_pending_submit()
        {
            let images = std::mem::take(&mut app.pending_images);
            let prompt = submission.payload.clone();
            // Keep the user's own words where the UI can still reach
            // them: `prompt` is about to move into the blocking task,
            // and a resume accepted before it lands drops the result.
            app.encoding_display = Some(submission.user_text());
            let tx = img_tx.clone();
            encode_seq += 1;
            let id = encode_seq;
            active_encode = Some(id);
            // Stamped with the conversation it was submitted in: the engine
            // lock is free while this runs, so `/clear`, `/resume` or
            // `/rewind` can replace the conversation underneath it.
            let epoch = app.conversation_epoch;
            tokio::task::spawn_blocking(move || {
                let (blocks, notes) = super::mentions::encode_staged_images(images);
                let _ = tx.send((id, epoch, prompt, blocks, notes));
            });
        }

        // Start a pending turn if idle.
        //
        // Not while a resume is outstanding. The composer stays live
        // while the selected session loads, so a prompt submitted in that
        // window would otherwise start a turn — tool side effects and all
        // — against the conversation being thrown away, and the restore
        // would then wipe the transcript that recorded it. The prompt is
        // handed back to the composer when the restore lands.
        if turn.is_none()
            && active_encode.is_none()
            && let Some(submission) = app.take_pending_submit()
        {
            // The typed line travels with the payload, so taking the
            // submission drops it too — it only meant anything as the
            // display for this prompt.
            let prompt = submission.payload;
            let blocks = std::mem::take(&mut app.pending_attachments);
            // Set unconditionally, awaiting the lock rather than skipping on
            // contention: an empty set clears anything a previous attempt
            // staged, so no turn can inherit another turn's attachment.
            {
                let engine = session.engine();
                engine.lock().await.set_pending_attachments(blocks.clone());
            }
            let sink = ChannelSink::new(eng_tx.clone(), app.conversation_epoch);
            match session.spawn_turn(prompt.clone(), sink).await {
                Ok(handle) => {
                    turn = Some(handle);
                    app.mark_turn_started();
                }
                Err(e) => {
                    // Should be rare: TUI serializes turns. Put the prompt
                    // and its attachments back so the next idle loop retries
                    // them together.
                    app.work.stage_submit(prompt, None);
                    app.pending_attachments = blocks;
                    app.status_message = format!("turn busy: {e}");
                    app.dirty = true;
                }
            }
        }

        // Cancel if requested.
        if app.cancel_requested {
            if let Some(ref h) = turn {
                h.cancel();
            }
            // Nothing may follow on its own after a cancel — including a
            // prompt held aside behind the turn being cancelled. Interject
            // is the exception and says so by having staged its own prompt.
            app.cancel_pending_followups();
            // A read already handed to the blocking pool cannot be stopped.
            // Forget its id instead: the result is stale when it lands, and
            // the staged turn is released now rather than after a read that
            // may never finish.
            if active_encode.take().is_some() {
                app.abandon_staged_attachments();
            }
            app.cancel_requested = false;
        }

        // Reap finished turn.
        if let Some(ref h) = turn {
            use agent_code_lib::query::TurnStatus;
            let status = h.status();
            if matches!(
                status,
                TurnStatus::Completed | TurnStatus::Aborted | TurnStatus::Errored(_)
            ) {
                let completed_ok = matches!(status, TurnStatus::Completed);
                // Drain remaining events
                while let Ok(ev) = eng_rx.try_recv() {
                    app.apply_engine(ev);
                }
                if let Some(handle) = turn.take()
                    && let Err(e) = handle.join().await
                {
                    app.apply_engine(EngineEvent::Error(e.to_string()));
                }
                // Final manager sync. A task registered moments before
                // the turn ended (or a cancelled turn) could otherwise
                // leave `app.tasks` empty with `live` false — and the
                // guarded tick below would never poll again, hiding the
                // task until some later turn.
                let rows = manager_rows(&task_manager).await;
                app.sync_background_tasks(rows);
                // Refresh cost/tokens from engine state.
                {
                    let engine_arc = session.engine();
                    if let Ok(mut eng) = engine_arc.try_lock() {
                        app.cost_usd = eng.state().total_cost_usd;
                        app.tokens_in = eng.state().total_usage.input_tokens;
                        app.tokens_out = eng.state().total_usage.output_tokens;
                        app.turn_count = eng.state().turn_count;
                        app.model = eng.state().config.api.model.clone();

                        // The model can toggle plan mode itself
                        // (EnterPlanMode/ExitPlanMode tools). Sync the badge
                        // — and the permission override — back from the
                        // engine, unless the user has a newer pending switch.
                        if app.mode == last_mode && !app.mode_chosen {
                            let engine_plan = eng.state().plan_mode;
                            let ui_plan = app.mode == super::mode::SessionMode::Plan;
                            if engine_plan != ui_plan {
                                app.mode = if engine_plan {
                                    super::mode::SessionMode::Plan
                                } else {
                                    super::mode::SessionMode::Normal
                                };
                                last_mode = app.mode;
                                // Apply to the LIVE handles (plan atomic +
                                // checker default), not just the config copy:
                                // after a model-initiated ExitPlanMode the
                                // checker default stayed Plan, so every
                                // subsequent edit was denied while the badge
                                // said NORMAL.
                                let hint =
                                    app.mode.permission_hint().unwrap_or(base_permission_mode);
                                session.apply_live_mode(engine_plan, hint);
                                eng.state_mut().config.permissions.default_mode = hint;
                                app.transcript
                                    .push(super::app::TranscriptItem::System(format!(
                                        "mode synced from engine → {}",
                                        app.mode.label()
                                    )));
                            }
                        }
                    }
                }
                app.mark_turn_idle();

                // A prompt held aside with its images was submitted before
                // anything in the queue, so it goes first — and it goes now
                // rather than waiting for whatever event next wakes the
                // loop, since nothing else would arm it.
                app.rearm_deferred_prompt();

                // Queue handling (plan §M5): auto-send the head on a clean
                // finish; on abort/error keep the queue and tell the user.
                // Interject leaves `pending_submit` set so we start it even
                // after Aborted (send-now cancel-and-send).
                if completed_ok {
                    app.dispatch_queue_head();
                } else if !app.work.submit_staged() && !app.queue.is_empty() {
                    app.transcript.push(super::app::TranscriptItem::System(
                        "queued prompts kept — press Enter to send".into(),
                    ));
                }
                // Start a pending turn NOW (auto-queue head or interject),
                // or apply a resume that was waiting for this turn to be
                // reaped. Both checks live at the top of the loop; falling
                // through to `select!` would park until an unrelated event
                // — leaving the user staring at "resuming …" until they
                // pressed a key.
                if app.work.submit_staged() || app.resume.is_loading() {
                    continue;
                }
            }
        }

        // Hand any queued desktop notifications to the service. `notify` is
        // fire-and-forget, but its platform backends probe for the tool
        // (`which`, `where.exe`) and the macOS focus check runs
        // `osascript` — both are synchronous fork+exec. Off the loop
        // thread they go, so a slow or missing notifier can never add a
        // frame of latency to the UI.
        for req in app.take_notifications() {
            let svc = notifier.clone();
            tokio::task::spawn_blocking(move || match req.duration_secs {
                Some(secs) if req.kind == NotificationKind::TaskComplete => {
                    svc.notify_task_complete(&req.title, &req.body, secs);
                }
                _ => svc.notify(req.kind, &req.title, &req.body),
            });
        }

        // Draw only when something changed. An idle session with no events
        // and no pending deltas never repaints (plan §2.2 rule 1). The draw
        // is wrapped in a synchronized update when the terminal supports it.
        if app.dirty {
            if let Err(e) = draw(app) {
                // Do NOT early-return: the teardown below must still deny
                // pending modals and join the turn. Returning here left a
                // turn task blocked in the prompter holding the engine
                // mutex, and run_modern_tui's SessionStop lock then hung
                // the process forever after the terminal was restored.
                loop_err = Some(e);
                break;
            }
            // Keep OSC window title in sync with phase on every paint so
            // idle after a turn/HITL resets the spinner / "action required"
            // title (anim_tick alone stops once needs_anim_tick is false).
            update_terminal_title(app);
            // Arm HITL answer keys only after the user has seen a paint of
            // the modal (+ grace). Stops mid-type keystrokes from auto-allow.
            if app.phase == super::app::Phase::Permission {
                app.note_hitl_drawn();
            }
            app.dirty = false;
        }

        if app.should_quit {
            break;
        }

        // A turn is "live" while its handle exists or text is still buffered.
        // The flush + spinner timers are only polled while live, so an idle
        // session parks on the two channel branches with zero wakeups.
        let live = turn.is_some() || app.stream_buf.has_pending();

        tokio::select! {
            // Terminal input.
            maybe_ev = next_terminal_event(&mut pending_events, term_events) => {
                match maybe_ev {
                    Some(Ok(Event::Key(key))) if is_cancel_chord(&key)
                        && app.resume.is_loading() =>
                    {
                        // A resume whose session or policy is still being
                        // read off a slow mount. Nothing is applied until
                        // it lands, and the apply is gated on
                        // the state still awaiting it — so settling
                        // that *is* the cancellation: the read finishes
                        // into a result nobody wants and is dropped.
                        //
                        // Without this the app is `Idle` while the load is
                        // outstanding, so Ctrl+C only armed quit, and the
                        // session the user had decided against was
                        // restored whenever the filesystem got round to
                        // it. Their only escape was leaving the TUI.
                        let id = app.resume.settle().unwrap_or_default();
                        app.cancel_deferred_resume_work(
                            "cancelled — held for the resume you cancelled:",
                        );
                        app.status_message.clear();
                        app.transcript.push(super::app::TranscriptItem::System(format!(
                            "resume of {id} cancelled — staying here"
                        )));
                        app.dirty = true;
                    }
                    Some(Ok(Event::Key(key))) => {
                        // Disarm a stale quit before routing the key so a late
                        // second Ctrl+C re-arms instead of quitting.
                        if app.quit_armed
                            && quit_armed_at.map(|t| t.elapsed() > QUIT_ARM_WINDOW).unwrap_or(true)
                        {
                            app.quit_armed = false;
                            quit_armed_at = None;
                        }
                        let was_armed = app.quit_armed;
                        handle_key(app, key);
                        app.dirty = true;
                        // Track when the quit arm was raised so it can expire.
                        if app.quit_armed && !was_armed {
                            quit_armed_at = Some(Instant::now());
                        } else if !app.quit_armed {
                            quit_armed_at = None;
                        }
                    }
                    // Bracketed paste is enabled at setup; without this arm
                    // pastes are silently dropped (terminals stop emitting
                    // per-key events for the paste block).
                    Some(Ok(Event::Paste(text))) => {
                        app.quit_armed = false;
                        quit_armed_at = None;
                        handle_paste(app, &text);
                        app.dirty = true;
                    }
                    Some(Ok(Event::Mouse(m))) => handle_mouse(app, m),
                    Some(Ok(Event::FocusGained)) => {
                        app.terminal_focused = true;
                        app.dirty = true;
                    }
                    Some(Ok(Event::FocusLost)) => {
                        app.terminal_focused = false;
                        app.dirty = true;
                    }
                    Some(Ok(Event::Resize(_, _))) => {
                        app.dirty = true;
                    }
                    // Stream closed or errored: stop the UI cleanly.
                    Some(Err(_)) | None => {
                        app.should_quit = true;
                    }
                }
            }
            // Engine → UI events.
            Some(ev) = eng_rx.recv() => {
                app.apply_engine(ev);
            }
            // Coalescer flush deadline (only while text is buffered).
            _ = flush_tick.tick(), if app.stream_buf.has_pending() => {
                app.flush_stream();
            }
            // Drill-in: kick the read off to its own task so a large or
            // slow output file never stalls input handling; the result
            // comes back through the channel arm below.
            _ = std::future::ready(()), if app.pending_task_output.is_some() => {
                if let Some((id, epoch)) = app.pending_task_output.take() {
                    // Staged against a conversation the user has since
                    // left: the read would answer a question nobody is
                    // still asking.
                    if epoch != app.conversation_epoch {
                        continue;
                    }
                    let tm = task_manager.clone();
                    let tx = task_out_tx.clone();
                    tokio::spawn(async move {
                        // Bounded: the card shows a tail anyway, so never
                        // materialize an arbitrarily large output file.
                        let out = tm.read_output_tail(&id, 256 * 1024).await;
                        let _ = tx.send((epoch, id, out));
                    });
                }
            }
            Some((epoch, id, out)) = task_out_rx.recv() => {
                // Same gate on the way back. The read is detached, so a
                // resume can land while it is still in flight, and the
                // transcript it would print into is not the one that
                // asked.
                // Epoch-gated inside so a late race that slips past this
                // check still cannot land on a swapped conversation.
                app.show_task_output_for_epoch(&id, out, epoch);
            }
            // `/resume`: enumerating sessions stats and parses every file
            // in the sessions directory. Done inline in the key handler it
            // froze input and repaint for as long as that took, so it goes
            // to a blocking thread and returns through the arm below.
            _ = std::future::ready(()), if app.pending_session_list => {
                app.pending_session_list = false;
                session_scan_generation = session_scan_generation.wrapping_add(1);
                let generation = session_scan_generation;
                let tx = session_list_tx.clone();
                tokio::task::spawn_blocking(move || {
                    // Summary-only listing: it is index-cached and skips
                    // deserializing every transcript, which is the entire
                    // cost of the full read for data the picker never shows.
                    let rows = agent_code_lib::services::session::list_session_summaries(
                        SESSION_PICKER_LIMIT,
                    );
                    let _ = tx.send((generation, rows));
                });
            }
            Some((generation, rows)) = session_list_rx.recv() => {
                // A second `/resume` supersedes this scan; showing the
                // older result would reopen or re-filter the picker
                // behind the user. `pending_session_list` covers the
                // window where the new request is registered but its
                // scan has not been spawned yet — both arms can be ready
                // at once and `select!` may take this one first, so the
                // generation alone would still compare equal.
                if generation == session_scan_generation && !app.pending_session_list {
                    app.accept_session_scan(rows);
                }
            }
            // Read and rebuild the selected session off-thread: a long
            // conversation is megabytes of JSON, and deserializing it on
            // this thread froze input and repaint for its duration. Only
            // the (cheap) apply stays on the loop, where it can be
            // ordered against turn teardown.
            _ = std::future::ready(()), if app.resume.load_to_start(&loading_now).is_some()
                && (loading_now.len() < MAX_INFLIGHT_RESUME_READS || !resume_cap_warned)
                && pending_restore.is_none()
                && turn.is_none() => {
                if loading_now.len() >= MAX_INFLIGHT_RESUME_READS {
                    // Said once, not every iteration: this arm is always
                    // ready, so an unguarded message here would spin.
                    resume_cap_warned = true;
                    app.status_message =
                        "waiting for an earlier session read to finish".into();
                    app.dirty = true;
                } else if let Some((id, generation)) =
                    app.resume.load_to_start(&loading_now).map(|(i, g)| (i.to_string(), g))
                {
                    loading_now.push(generation);
                    let tx = resume_tx.clone();
                    // Read the display setting here: the blocking task
                    // cannot touch `app`.
                    let show_thinking = app.show_thinking_blocks;
                    let here = app.cwd.clone();
                    let cli_for_cfg = cli_permissions.clone();
                    tokio::task::spawn_blocking(move || {
                        let loaded = agent_code_lib::services::session::load_session(&id)
                            .map(|data| {
                                let items = super::session_picker::transcript_from_messages(
                                    &data.messages,
                                    show_thinking,
                                );
                                // Same task, same thread: the destination's
                                // policy *and* project-root detection are
                                // filesystem/git work, and the loop must
                                // not wait on either.
                                let (cfg, project_root) =
                                    if data.cwd.is_empty() || data.cwd == here {
                                        (None, None)
                                    } else {
                                        let dir = std::path::Path::new(&data.cwd);
                                        (
                                            Some(load_project_config(&data.cwd, &cli_for_cfg)),
                                            Some(resolve_resume_project_root(dir)),
                                        )
                                    };
                                Box::new((
                                    generation,
                                    id.clone(),
                                    data,
                                    items,
                                    cfg,
                                    project_root,
                                ))
                            });
                        let _ = tx.send((generation, id, loaded));
                    });
                }
            }
            Some((generation, id, loaded)) = resume_rx.recv() => {
                // Only the load still in flight clears the marker. A
                // superseded read finishing late must not report the
                // newer one as done, or its result would never arrive.
                let _ = &id;
                loading_now.retain(|f| f != &generation);
                resume_cap_warned = false;
                // Dropped unless the state is still awaiting this one.
                // Two things clear it: a second `/resume` supersedes the
                // first, and Ctrl+C cancels it outright — restoring a
                // session the user has moved on from, or decided against,
                // is the same mistake either way.
                if app.resume.is_awaiting(generation) {
                    match loaded {
                        Ok(l) => pending_restore = Some(l),
                        Err(e) => {
                            app.status_message.clear();
                            app.transcript.push(super::app::TranscriptItem::Error(
                                format!("could not resume {id}: {e}"),
                            ));
                            // Cancel *before* settling the state:
                            // the work was deferred for a session that
                            // never arrived, and releasing it would run it
                            // against the conversation the user was trying
                            // to leave.
                            app.cancel_deferred_resume_work(
                                "cancelled — held for the session that failed to load:",
                            );
                            app.resume.settle();
                            app.dirty = true;
                        }
                    }
                }
            }
            // Encoded image attachments coming back from the blocking pool.
            // The prompt is re-armed with them so the turn starts on the
            // next pass through the loop above.
            Some((id, epoch, prompt, blocks, notes)) = img_rx.recv() => {
                if active_encode != Some(id) {
                    // Cancelled while this read was in flight: the state it
                    // belonged to was released then, so the bytes are simply
                    // dropped rather than sent with a turn nobody asked for.
                } else if epoch != app.conversation_epoch {
                    // The conversation it was submitted in has been cleared,
                    // resumed or rewound. Starting it now would attach the
                    // file to a thread the user never attached it to.
                    active_encode = None;
                    // Its text was handed back when the conversation was
                    // replaced, so it is not lost with the bytes.
                    app.encoding_display = None;
                    app.abandon_staged_attachments();
                } else {
                    active_encode = None;
                    // It arrived, so nothing needs reclaiming on its
                    // behalf — but the typed line travels on with it, or
                    // a deferred prompt loses the only text that can be
                    // shown to the user or matched against its row.
                    let typed = app.encoding_display.take();
                    for note in notes {
                        app.transcript.push(super::app::TranscriptItem::System(note));
                    }
                    app.accept_encoded_attachments(
                        super::session_work::Submission {
                            payload: prompt,
                            display: typed,
                        },
                        blocks,
                    );
                }
                app.dirty = true;
            }
            // Background-task rows (`&` shell jobs, workflows, monitors).
            // Gated on work that can still change: polling while any
            // rows exist at all would tick forever once a subagent row
            // (which persists for the session) appears.
            _ = tasks_tick.tick(), if live || app.has_live_manager_tasks() => {
                let rows = manager_rows(&task_manager).await;
                app.sync_background_tasks(rows);
            }
            // Micro-animations: spinner, action-required blink, toast decay.
            _ = anim_tick.tick(), if live || app.needs_anim_tick() => {
                if app.needs_anim_tick() {
                    app.tick();
                    update_terminal_title(app);
                }
            }
        }

        if app.should_quit {
            break;
        }
    }

    // Cancel any in-flight turn on exit. Deny every pending permission
    // first: turn tasks blocked inside the prompter would otherwise
    // deadlock the `join()` below.
    if let Some(h) = turn.take() {
        app.deny_all_modals();
        h.cancel();
        let _ = h.join().await;
    }

    // Save last, and only once the turn is joined: a live turn holds the
    // engine mutex for the whole of `run_turn_spawned`, so locking before
    // the cancel above deadlocked teardown on any exit during streaming or
    // at a permission prompt. Written inline rather than off-thread —
    // there is no UI left to keep responsive, and the write must finish
    // before the process exits.
    // Save last, and only once the turn is joined: a live turn holds the
    // engine mutex for the whole of `run_turn_spawned`, so locking before
    // the cancel above deadlocks teardown on any exit during streaming or
    // at a permission prompt.
    //
    // Inline and single: nothing is left to keep responsive, the write
    // must finish before the process exits, and there is no second writer
    // in flight to race. Per-turn checkpointing needs the write itself to
    // be atomic and serialized in the service — cron writes these files
    // from another process, which no in-process ordering can reach.
    {
        let engine_arc = session.engine();
        let eng = engine_arc.lock().await;
        if let Err(e) = persist_loaded_session(&eng) {
            // Not `tracing`: interactive runs redirect it to
            // `<config>/logs/agent.log`, so a failed save would be
            // invisible and the user would believe the work was kept.
            // The caller prints this once the terminal is restored.
            app.exit_save_error = Some(e);
        }
    }

    match loop_err {
        Some(e) => Err(e),
        None => Ok(()),
    }
}

/// The parts of a conversation that get written to disk.
///
/// Taken under the engine lock and written outside it: `save_session_full`
/// re-reads the previous JSON, serializes the whole history and masks it
/// before writing, which is far too much to do on the event-loop thread
/// once it runs after every turn.
struct SessionSnapshot {
    id: String,
    messages: Vec<agent_code_lib::llm::message::Message>,
    cwd: String,
    model: String,
    turn_count: usize,
    cost_usd: f64,
    tokens_in: u64,
    tokens_out: u64,
    plan_mode: bool,
    /// Resolved provider identity of the live engine at save time.
    provider: agent_code_lib::services::session::ProviderIdentity,
}

/// Copy the live conversation out of the engine, or `None` when there is
/// nothing worth writing.
///
/// An empty conversation is skipped when it was never persisted: launching
/// and quitting without asking anything should not leave a session for the
/// picker to list. An emptied session that already has a file is different
/// — skipping it leaves the pre-`/clear` conversation on disk, and the next
/// `/resume` silently restores what the user cleared.
fn session_snapshot(eng: &agent_code_lib::query::QueryEngine) -> Option<SessionSnapshot> {
    let st = eng.state();
    if st.messages.is_empty() && !agent_code_lib::services::session::session_exists(&st.session_id)
    {
        return None;
    }
    Some(SessionSnapshot {
        id: st.session_id.clone(),
        messages: st.messages.clone(),
        cwd: st.cwd.clone(),
        model: st.config.api.model.clone(),
        turn_count: st.turn_count,
        cost_usd: st.total_cost_usd,
        tokens_in: st.total_usage.input_tokens,
        tokens_out: st.total_usage.output_tokens,
        plan_mode: st.plan_mode,
        provider: agent_code_lib::services::session::ProviderIdentity::from_api(
            &st.config.api.base_url,
            st.config.api.auth_mode,
        ),
    })
}

/// Write a snapshot to the sessions directory.
///
/// `/resume` reads that directory, so without this the picker can only
/// ever list sessions created by `/fork` or a scheduled run — an
/// interactive session was never persisted at all, and quitting lost it.
///
/// `save_session_full`, not `save_session`: the thin wrapper hardcodes
/// `plan_mode = false` and zeroes the cost and token totals.
fn write_session_snapshot(snap: &SessionSnapshot) -> Result<(), String> {
    agent_code_lib::services::session::save_session_full(
        &snap.id,
        &snap.messages,
        &snap.cwd,
        &snap.model,
        snap.turn_count,
        snap.cost_usd,
        snap.tokens_in,
        snap.tokens_out,
        snap.plan_mode,
        Some(snap.provider.clone()),
    )
    .map(|_| ())
}

/// Persist the conversation currently loaded in the engine, if any.
///
/// Used at process exit and immediately before a `/resume` overwrites the
/// engine in place. Without the pre-resume call, exit only ever sees the
/// destination conversation and the one being left is never written.
fn persist_loaded_session(eng: &agent_code_lib::query::QueryEngine) -> Result<(), String> {
    if let Some(snap) = session_snapshot(eng) {
        write_session_snapshot(&snap)?;
    }
    Ok(())
}

/// Snapshot the shared `TaskManager` as tasks-pane rows.
async fn manager_rows(
    tm: &std::sync::Arc<agent_code_lib::services::background::TaskManager>,
) -> Vec<super::tasks::ManagerRow> {
    use agent_code_lib::services::background::{TaskKind, TaskPayload, TaskStatus};
    let mut rows: Vec<super::tasks::ManagerRow> = tm
        .list()
        .await
        .into_iter()
        .map(|t| {
            let state = match &t.status {
                TaskStatus::Running => "working",
                TaskStatus::Completed => "done",
                TaskStatus::Failed(_) | TaskStatus::Killed => "failed",
            };
            // LocalAgent runs reconcile with their event-driven pane row
            // via the payload's subagent id. A legacy record without one
            // still lists under the agents group, keyed by its task id.
            let subagent_id = (t.kind == TaskKind::LocalAgent).then(|| match &t.payload {
                Some(TaskPayload::LocalAgent {
                    subagent_id: Some(sid),
                    ..
                }) => sid.clone(),
                _ => t.id.to_string(),
            });
            super::tasks::ManagerRow {
                id: t.id.to_string(),
                state: state.to_string(),
                headline: t.description.clone(),
                subagent_id,
            }
        })
        .collect();
    // The manager's map iterates in arbitrary order; sort by the id's
    // numeric sequence so reconciliation (which record folds into an
    // event row) is stable and chronological. The sequence is unpadded
    // ("a9", "a10"), so a lexical sort would misorder digit boundaries.
    fn task_seq(id: &str) -> u64 {
        id.trim_start_matches(|c: char| !c.is_ascii_digit())
            .parse()
            .unwrap_or(u64::MAX)
    }
    rows.sort_by(|a, b| {
        task_seq(&a.id)
            .cmp(&task_seq(&b.id))
            .then_with(|| a.id.cmp(&b.id))
    });
    rows
}

/// Apply a slash command's outcome to the app.
///
/// The captured stdout is emitted for *every* outcome, not just
/// `Handled`. A command that returns a prompt still prints for the user
/// — `/review` announces which target it resolved — and that line is
/// the only feedback they get in the modern TUI. It goes in before the
/// turn is enqueued so the note precedes the turn it explains.
fn apply_command_result(
    app: &mut App,
    result: crate::commands::CommandResult,
    captured: &str,
    slash: &str,
) {
    push_captured_output(app, captured);
    match result {
        crate::commands::CommandResult::Exit => {
            app.should_quit = true;
        }
        crate::commands::CommandResult::Prompt(p)
        | crate::commands::CommandResult::Passthrough(p) => {
            app.enqueue_turn_from_command(p);
        }
        crate::commands::CommandResult::Handled => {
            app.status_message = format!("ran {slash}");
        }
    }
}

/// Push stdout captured from a slash command into the transcript, one
/// `System` line per non-empty line.
fn push_captured_output(app: &mut App, captured: &str) {
    let text = captured.trim();
    if text.is_empty() {
        return;
    }
    for line in text.lines() {
        // Strip ANSI for the transcript view.
        let plain = strip_ansi_simple(line);
        if !plain.is_empty() {
            app.transcript
                .push(super::app::TranscriptItem::System(plain));
        }
    }
}

/// Strip common CSI/OSC ANSI sequences for transcript display.
fn strip_ansi_simple(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.peek() {
                Some('[') => {
                    chars.next();
                    for x in chars.by_ref() {
                        if x.is_ascii_alphabetic() {
                            break;
                        }
                    }
                }
                Some(']') => {
                    // OSC … BEL or ST
                    chars.next();
                    for x in chars.by_ref() {
                        if x == '\u{7}' {
                            break;
                        }
                        if x == '\u{1b}' {
                            let _ = chars.next(); // skip \
                            break;
                        }
                    }
                }
                _ => {}
            }
            continue;
        }
        if c != '\r' {
            out.push(c);
        }
    }
    out
}

/// True for Ctrl+C / Cmd+C (Super), or raw ETX — but **not** Ctrl+Shift+C.
///
/// Ctrl+Shift+C is reserved for "copy selection / last reply". Bare Ctrl+C
/// still cancels. Some terminals set extra modifiers; we still treat
/// CONTROL without SHIFT as cancel (SHIFT alone no longer forces cancel).
///
/// **Not Esc.** Esc is navigate / dismiss / clear only — never cancels a
/// turn (world-class agent-screen contract; see ACCEPTANCE + KEYBINDINGS).
fn is_cancel_chord(key: &KeyEvent) -> bool {
    match key.code {
        // Raw ETX (0x03) — some paths deliver the byte without CONTROL.
        KeyCode::Char('\u{3}') => true,
        KeyCode::Char(c) if c.eq_ignore_ascii_case(&'c') => {
            let ctrl = key.modifiers.contains(KeyModifiers::CONTROL)
                || key.modifiers.contains(KeyModifiers::SUPER);
            // Leave Ctrl+Shift+C for the copy shortcut.
            ctrl && !key.modifiers.contains(KeyModifiers::SHIFT)
        }
        _ => false,
    }
}

fn is_esc(key: &KeyEvent) -> bool {
    matches!(key.code, KeyCode::Esc)
}

/// Mirror `ui.edit_mode` onto the composer.
fn sync_edit_mode(app: &mut App, edit_mode: &str) {
    let wants_vi = edit_mode == "vi";
    if wants_vi == app.vi_mode {
        return;
    }
    app.vi_mode = wants_vi;
    // Turning vi off must not strand the composer in a mode that no
    // longer accepts typing.
    app.composer_mode = super::app::ComposerMode::Insert;
    app.dirty = true;
}

/// A key that types a character: the only thing vi normal mode reads as
/// a command. Shift is allowed — it is what tells `D` from `d` — but
/// Control, Alt and the platform modifier make it a chord, which the
/// insertion path also refuses to treat as text.
fn bare_char(key: &KeyEvent) -> Option<char> {
    match key.code {
        KeyCode::Char(c)
            if !key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT)
                && !key.modifiers.contains(KeyModifiers::SUPER) =>
        {
            Some(c)
        }
        _ => None,
    }
}

fn handle_key(app: &mut App, key: KeyEvent) {
    if key.kind != KeyEventKind::Press && key.kind != KeyEventKind::Repeat {
        return;
    }
    let was_armed = app.vi_pending_d;

    handle_key_inner(app, key);

    if app.in_normal_mode() {
        // `vi_normal_key` always consumes a pending operator on its
        // first branch, so one that was armed before dispatch and is
        // still armed means the key never reached it — a modal answered
        // with `y`, a chord, Ctrl+C arming quit. Dropping it here is
        // what stops it acting as a motion for the next key. A `d` armed
        // by this very key has `was_armed` false and survives.
        if was_armed && app.vi_pending_d {
            app.reset_vi_operator();
        }
        // Normal mode has no cursor position after the last character,
        // but the keys that fall through to the composer — arrows,
        // Home/End, a binding — move with insert-mode semantics and can
        // park there, where `x` and `D` find nothing. A key that entered
        // insert mode is left alone: `A` parks past the last character
        // on purpose.
        app.clamp_cursor_to_normal_mode();
    }
}

fn handle_key_inner(app: &mut App, key: KeyEvent) {
    // Ignore key release on platforms that emit them. Accept Repeat so a
    // held Ctrl+C still counts (double-tap quit / cancel).
    if key.kind != KeyEventKind::Press && key.kind != KeyEventKind::Repeat {
        return;
    }

    // HITL always wins: dismiss help + palette so y/a/n reach the modal.
    if app.phase == super::app::Phase::Permission {
        if app.show_shortcuts {
            app.show_shortcuts = false;
            app.dirty = true;
        }
        app.close_command_palette();
        app.close_model_picker();
        // Reverts the live preview rather than leaving a browsed theme on.
        app.theme_picker_cancel();
        // Restores the reader's place; a hidden search bar must not swallow
        // the modal's answer keys.
        app.cancel_search();
    }

    // Shortcuts overlay steals keys only when no HITL modal is up.
    // Ctrl+C / Cmd+C always fall through so a live turn can still be cancelled
    // while help is open (the overlay itself documents that chord).
    if app.show_shortcuts && app.phase != super::app::Phase::Permission && !is_cancel_chord(&key) {
        if is_esc(&key)
            || matches!(
                key.code,
                KeyCode::Char('.') | KeyCode::Char('x') | KeyCode::Char('X')
            ) && key.modifiers.contains(KeyModifiers::CONTROL)
            || matches!(key.code, KeyCode::Char('?'))
        {
            app.show_shortcuts = false;
            app.dirty = true;
        }
        return;
    }

    // Completion dropdown captures navigation / accept / dismiss.
    if app.completion.is_some() && app.phase != super::app::Phase::Permission {
        match key.code {
            KeyCode::Esc => {
                app.dismiss_completion();
                return;
            }
            KeyCode::Enter if key.modifiers.is_empty() => {
                app.accept_completion();
                return;
            }
            KeyCode::Tab if !key.modifiers.contains(KeyModifiers::SHIFT) => {
                app.complete_tab();
                return;
            }
            KeyCode::BackTab | KeyCode::Up => {
                if let Some(m) = app.completion.as_mut() {
                    m.move_sel(-1);
                    app.status_message = m.current().label.clone();
                    app.dirty = true;
                }
                return;
            }
            KeyCode::Down => {
                if let Some(m) = app.completion.as_mut() {
                    m.move_sel(1);
                    app.status_message = m.current().label.clone();
                    app.dirty = true;
                }
                return;
            }
            // Typing rebuilds the menu from the new input on next Tab;
            // dismiss so characters land in the composer.
            KeyCode::Char(_) | KeyCode::Backspace if key.modifiers.is_empty() => {
                app.dismiss_completion();
                // fall through
            }
            _ => {}
        }
    }

    // Search captures input when open (and no HITL modal is up).
    if app.search_open() {
        handle_search_key(app, key);
        return;
    }

    // Session picker captures input when open.
    if app.session_picker_open() {
        handle_session_picker_key(app, key);
        return;
    }

    // Model picker captures input when open (and no HITL modal is up).
    if app.model_picker_open() {
        handle_model_picker_key(app, key);
        return;
    }

    // Theme picker captures input when open (and no HITL modal is up).
    if app.theme_picker_open() {
        handle_theme_picker_key(app, key);
        return;
    }

    // Command palette captures input when open (and no HITL modal is up).
    if app.command_palette_open() {
        handle_palette_key(app, key);
        return;
    }

    // Permission modal captures all input until answered.
    // Esc = dismiss only. Ctrl+C = dismiss + cancel turn ("get me out").
    if app.phase == super::app::Phase::Permission {
        use super::app::Modal;
        if is_cancel_chord(&key) {
            match app.front_modal() {
                Some(Modal::Permission(_)) => {
                    app.resolve_permission(PermissionResponse::Deny);
                    app.request_cancel();
                }
                Some(Modal::Plan(_)) => {
                    app.resolve_plan(false, false);
                }
                Some(Modal::Question(_)) => {
                    app.deny_all_modals();
                    app.phase = super::app::Phase::Streaming;
                    app.request_cancel();
                }
                None => {
                    app.request_cancel();
                }
            }
            return;
        }
        if is_esc(&key) {
            match app.front_modal() {
                Some(Modal::Permission(_)) => {
                    app.resolve_permission(PermissionResponse::Deny);
                }
                Some(Modal::Plan(_)) => {
                    app.resolve_plan(false, false);
                }
                Some(Modal::Question(_)) => {
                    // Drop respond channel (ask fails closed) without
                    // cancelling the turn — Esc is dismiss, not interrupt.
                    app.deny_all_modals();
                    if app.turn_live {
                        app.phase = super::app::Phase::Streaming;
                    } else {
                        app.phase = super::app::Phase::Idle;
                    }
                    app.dirty = true;
                }
                None => {}
            }
            return;
        }
        // Scrolling the permission input view is read-only, so it works
        // during the answer-grace window too — the whole point is to
        // inspect the full input BEFORE answering.
        if let Some(super::app::Modal::Permission(p)) = app.front_modal() {
            let total = p
                .input_preview
                .as_deref()
                .map(|s| s.lines().count())
                .unwrap_or(0);
            let step = match key.code {
                KeyCode::Up => Some(-1isize),
                KeyCode::Down => Some(1),
                KeyCode::PageUp => Some(-10),
                KeyCode::PageDown => Some(10),
                _ => None,
            };
            if let Some(step) = step {
                // Loose upper clamp (renderer clamps exactly against its
                // viewport); keeps the offset from running away.
                let max = total.saturating_sub(1);
                app.perm_scroll = app.perm_scroll.saturating_add_signed(step).min(max);
                app.dirty = true;
                return;
            }
        }

        // Answer keys only after first paint + grace (#431). Esc/Ctrl+C above
        // stay live so the user can always dismiss or cancel.
        if !app.hitl_answers_ready() {
            return;
        }
        match app.front_modal() {
            Some(Modal::Permission(_)) => match (key.modifiers, key.code) {
                (_, KeyCode::Char('y')) | (_, KeyCode::Char('1')) => {
                    app.resolve_permission(PermissionResponse::AllowOnce);
                }
                // Uppercase `A` for the durable grant: it outlives the
                // session, so it should take a deliberate keypress rather
                // than sit one typo away from "allow for session".
                (_, KeyCode::Char('A')) | (_, KeyCode::Char('4')) => {
                    app.resolve_permission(PermissionResponse::AllowAlways);
                }
                // `P` grants the offered prefix. Only bound when one is
                // offered, so it cannot fire for a command the gate could
                // not reason about.
                (_, KeyCode::Char('P')) | (_, KeyCode::Char('5'))
                    if app.suggested_prefix().is_some() =>
                {
                    if let Some(prefix) = app.suggested_prefix() {
                        app.resolve_permission(PermissionResponse::AllowAlwaysPrefix { prefix });
                    }
                }
                (_, KeyCode::Char('a')) | (_, KeyCode::Char('2')) => {
                    app.resolve_permission(PermissionResponse::AllowSession);
                }
                (_, KeyCode::Char('n')) | (_, KeyCode::Char('3')) => {
                    app.resolve_permission(PermissionResponse::Deny);
                }
                _ => {}
            },
            Some(Modal::Plan(_)) => match (key.modifiers, key.code) {
                (_, KeyCode::Char('a')) => {
                    app.resolve_plan(true, false);
                }
                (_, KeyCode::Char('k')) => {
                    app.resolve_plan(false, true);
                }
                _ => {}
            },
            Some(Modal::Question(_)) => match (key.modifiers, key.code) {
                (_, KeyCode::Up) => app.question_move(-1),
                (_, KeyCode::Down) => app.question_move(1),
                (_, KeyCode::Enter) => app.question_select(None),
                (_, KeyCode::Char(c)) if c.is_ascii_digit() && c != '0' => {
                    // Out-of-range digits are ignored by question_select.
                    app.question_select(Some(c as usize - '1' as usize));
                }
                _ => {}
            },
            None => {}
        }
        return;
    }

    // Any keypress other than the arming chord disarms quit; capture the
    // prior arm state so a second Ctrl+C / Esc can act on it.
    let was_armed = app.quit_armed;
    app.quit_armed = false;

    // In vi mode Esc leaves insert mode. Only when already in normal
    // mode does it fall through to the quit-arming path, so the way out
    // stays reachable.
    if app.vi_mode
        && is_esc(&key)
        && app.composer_mode == super::app::ComposerMode::Insert
        && app.front_modal().is_none()
    {
        app.vi_enter_normal();
        return;
    }

    // Esc in normal mode aborts a half-typed operator before it means
    // anything else, as vi does. Without this the pending `d` would
    // survive to eat the next key.
    if app.in_normal_mode() && is_esc(&key) && app.front_modal().is_none() && app.vi_pending_d {
        app.vi_pending_d = false;
        app.dirty = true;
        return;
    }

    // Esc: never cancel a turn. Clear draft, or double-press quit when idle.
    if is_esc(&key) {
        if app.selection.is_some() {
            app.clear_selection();
            return;
        }
        if !app.input.is_empty() {
            app.clear_prompt();
        } else if app.phase == super::app::Phase::Streaming {
            // Mid-turn empty Esc is a no-op (use Ctrl+C to cancel).
            app.status_message = "Ctrl+C to cancel turn".into();
            app.dirty = true;
        } else if was_armed {
            app.should_quit = true;
        } else {
            app.quit_armed = true;
            app.status_message = "press Esc/Ctrl+C again to quit".into();
            app.transcript.push(super::app::TranscriptItem::System(
                "Esc or Ctrl+C again to quit · or type /exit · or Ctrl+D".into(),
            ));
        }
        return;
    }

    // Ctrl+C (and Super+C / ETX): cancel turn, clear draft, or double-quit.
    if is_cancel_chord(&key) {
        if app.phase == super::app::Phase::Streaming {
            // With a non-empty draft mid-turn: clear draft first, keep turn.
            if !app.input.is_empty() {
                app.clear_prompt();
            } else {
                app.request_cancel();
                app.transcript.push(super::app::TranscriptItem::System(
                    "interrupted — cancelling turn…".into(),
                ));
            }
        } else if !app.input.is_empty() {
            app.clear_prompt();
        } else if was_armed {
            app.should_quit = true;
        } else {
            app.quit_armed = true;
            app.status_message = "press Esc/Ctrl+C again to quit".into();
            app.transcript.push(super::app::TranscriptItem::System(
                "Esc or Ctrl+C again to quit · or type /exit · or Ctrl+D".into(),
            ));
        }
        return;
    }

    // Vi normal mode owns bare characters: they are motions, not text.
    // Placed before the global chord match so `t`, `p` and friends edit
    // rather than firing a shortcut.
    if app.in_normal_mode() {
        match key.code {
            // A platform-modified character (Cmd+X) is a chord, not the
            // vi command `x`; the wrapper drops any pending operator for
            // it, and it falls through to the chord dispatch below.
            // Space on an empty composer is the pane's fold key, like
            // Backspace and Enter below. As a vi motion it moves right,
            // which does nothing on an empty line, so falling through
            // costs normal mode nothing.
            KeyCode::Char(c)
                if bare_char(&key) == Some(c) && !(c == ' ' && app.space_folds_group()) =>
            {
                app.vi_normal_key(c);
                return;
            }
            // Backspace moves left in normal mode, as vi does. Letting
            // it through would delete the character before the cursor —
            // destructive, undocumented, and there is no undo. With an
            // empty composer there is nothing to move over, so it falls
            // through and the queue pane keeps its delete key.
            KeyCode::Backspace if key.modifiers.is_empty() && !app.input.is_empty() => {
                app.vi_normal_key('h');
                return;
            }
            // Enter submits from normal mode even when Ctrl+M multiline
            // is on: a draft being navigated in normal mode is finished,
            // not being newline-edited. An empty composer still falls
            // through, so the queue pane and task drill-in keep Enter.
            KeyCode::Enter if key.modifiers.is_empty() && !app.input.is_empty() => {
                app.submit();
                return;
            }
            // Anything else falls through so Ctrl chords, arrows,
            // Alt/Shift+Enter and Backspace keep working.
            _ => {}
        }
    }

    // A user chord from `keybindings.json` wins over the built-in
    // dispatch below, which is the point of customization. Reserved
    // chords (Ctrl+C, Esc) are filtered out inside `action_for`, and
    // they are handled above this line anyway.
    if apply_user_keybinding(app, &key) {
        return;
    }

    match (key.modifiers, key.code) {
        (m, KeyCode::Char('d') | KeyCode::Char('D'))
            if m.contains(KeyModifiers::CONTROL) && app.input.is_empty() =>
        {
            app.should_quit = true;
        }
        (KeyModifiers::SHIFT, KeyCode::BackTab) | (KeyModifiers::SHIFT, KeyCode::Tab) => {
            app.cycle_mode_forward();
        }
        // Queue editing (plan §M5): Alt+↑ pops the newest queued prompt back
        // into the editor; Alt+- deletes it.
        (KeyModifiers::ALT, KeyCode::Up) => app.pop_newest_queued_to_editor(),
        (KeyModifiers::ALT, KeyCode::Char('-')) => app.delete_newest_queued(),
        // Toggle the tasks/agents pane (plan §M8).
        (m, KeyCode::Char('t') | KeyCode::Char('T')) if m.contains(KeyModifiers::CONTROL) => {
            app.toggle_tasks()
        }
        // Force full redraw (Ctrl+L) — documented in docs/tui/KEYBINDINGS.md.
        (m, KeyCode::Char('l') | KeyCode::Char('L')) if m.contains(KeyModifiers::CONTROL) => {
            app.request_full_redraw();
        }
        // Command palette (Ctrl+P / ?).
        // Ctrl+F opens in-transcript search.
        (m, KeyCode::Char('f') | KeyCode::Char('F')) if m.contains(KeyModifiers::CONTROL) => {
            app.open_search();
        }
        (m, KeyCode::Char('p') | KeyCode::Char('P')) if m.contains(KeyModifiers::CONTROL) => {
            app.open_command_palette();
        }
        (_, KeyCode::Char('?')) if app.input.is_empty() => {
            app.open_command_palette();
        }
        // Keyboard shortcuts help (Ctrl+. / Ctrl+X).
        (m, KeyCode::Char('.') | KeyCode::Char('x') | KeyCode::Char('X'))
            if m.contains(KeyModifiers::CONTROL) =>
        {
            app.toggle_shortcuts();
        }
        // Copy selection or last assistant (Ctrl+Shift+C).
        (m, KeyCode::Char('c') | KeyCode::Char('C'))
            if m.contains(KeyModifiers::CONTROL) && m.contains(KeyModifiers::SHIFT) =>
        {
            app.copy_selection_or_last();
        }
        // Toggle mouse capture without clobbering the composer draft.
        // Ctrl+Alt+M works on legacy terminals (Alt is reported without
        // kitty). Ctrl+Shift+M only fires when keyboard enhancement is
        // actually enabled — otherwise Shift is dropped and Ctrl+M is
        // Enter / the model picker, so advertising it would be a dead
        // shortcut on denylisted hosts.
        (m, KeyCode::Char('m') | KeyCode::Char('M'))
            if m.contains(KeyModifiers::CONTROL)
                && (m.contains(KeyModifiers::ALT)
                    || (m.contains(KeyModifiers::SHIFT) && app.caps.kitty_keyboard_safe)) =>
        {
            app.toggle_mouse_capture();
        }
        // Queue pane toggle (Ctrl+; / Ctrl+').
        (m, KeyCode::Char(';') | KeyCode::Char('\'')) if m.contains(KeyModifiers::CONTROL) => {
            app.toggle_queue_pane();
        }
        // Launch surface owns ↑/↓/Enter on an empty composer while it is
        // visible (#557 Phase 3). Tasks / queue panes take priority when
        // they have focusable rows.
        (m, KeyCode::Up)
            if m.is_empty()
                && app.input.is_empty()
                && app.launch.should_draw(app)
                && !app.tasks_nav_active()
                && !app.show_queue_pane =>
        {
            app.launch_move(-1);
        }
        (m, KeyCode::Down)
            if m.is_empty()
                && app.input.is_empty()
                && app.launch.should_draw(app)
                && !app.tasks_nav_active()
                && !app.show_queue_pane =>
        {
            app.launch_move(1);
        }
        (m, KeyCode::Enter)
            if m.is_empty()
                && app.input.is_empty()
                && app.queue.is_empty()
                && app.launch.should_draw(app)
                && !app.tasks_nav_active()
                && !app.show_queue_pane
                && app.launch.highlighted_id().is_some() =>
        {
            app.launch_accept();
        }
        // When the tasks pane has selectable rows (and the queue pane is
        // not open, which owns the same keys), plain arrows move the
        // selection and plain Enter opens the selected task's output.
        // Modified presses fall through so global bindings (Ctrl+Enter
        // interject, Alt+Enter newline) stay reachable while the pane is
        // open. A checklist-only pane is not selectable, so these arms
        // stand aside and the keys reach prompt history.
        (m, KeyCode::Up)
            if m.is_empty()
                && app.tasks_nav_active()
                && !app.show_queue_pane
                && app.input.is_empty() =>
        {
            app.tasks_select(-1);
        }
        (m, KeyCode::Down)
            if m.is_empty()
                && app.tasks_nav_active()
                && !app.show_queue_pane
                && app.input.is_empty() =>
        {
            app.tasks_select(1);
        }
        // Space folds/unfolds the selected group. Safe to claim here
        // because this branch only runs with an empty composer, so it is
        // not a space the user is trying to type. Gated on there being a
        // group to fold: a pane showing only the model's checklist has
        // none, and swallowing the key there would lose a keystroke the
        // composer should have had.
        (m, KeyCode::Char(' ')) if m.is_empty() && app.space_folds_group() => {
            app.toggle_selected_group();
        }
        // Retained prompts win the empty Enter: after an aborted turn the
        // UI promises "press Enter to send", so drill-in only claims the
        // key when no queued prompt is waiting for dispatch.
        (m, KeyCode::Enter)
            if m.is_empty()
                && app.tasks_nav_active()
                && !app.show_queue_pane
                && app.queue.is_empty()
                && app.input.is_empty() =>
        {
            app.drill_into_selected_task();
        }
        // When the queue pane is open, arrows and Enter drive it.
        (_, KeyCode::Up) if app.show_queue_pane && !app.queue.is_empty() => {
            app.queue_select_prev();
        }
        (_, KeyCode::Down) if app.show_queue_pane && !app.queue.is_empty() => {
            app.queue_select_next();
        }
        (_, KeyCode::Enter)
            if app.show_queue_pane && !app.queue.is_empty() && app.input.is_empty() =>
        {
            app.queue_send_selected();
        }
        (_, KeyCode::Backspace | KeyCode::Delete)
            if app.show_queue_pane && !app.queue.is_empty() && app.input.is_empty() =>
        {
            app.queue_delete_selected();
        }
        // Block copy: y = body (or selection), Y = metadata (only when empty composer).
        (_, KeyCode::Char('y')) if app.input.is_empty() => {
            if app.selection.is_some() {
                app.copy_selection_or_last();
            } else if app.selected_item.is_some() {
                app.copy_selected_content();
            }
        }
        (_, KeyCode::Char('Y')) if app.input.is_empty() && app.selected_item.is_some() => {
            app.copy_selected_meta();
        }
        // Interject / send-now: Ctrl+Enter (kitty keyboard) or Ctrl+I alt.
        (m, KeyCode::Enter) if m.contains(KeyModifiers::CONTROL) => {
            app.interject();
        }
        (m, KeyCode::Char('i') | KeyCode::Char('I')) if m.contains(KeyModifiers::CONTROL) => {
            // Alt chord when the terminal does not distinguish Ctrl+Enter.
            app.interject();
        }
        // Ctrl+M: Grok-style — model picker when composer empty / block
        // selected (scrollback); multiline toggle when drafting.
        // Exclude Alt/Shift so Ctrl+Alt+M (mouse) and Ctrl+Shift+M do not
        // steal this arm.
        (m, KeyCode::Char('m') | KeyCode::Char('M'))
            if m.contains(KeyModifiers::CONTROL)
                && !m.contains(KeyModifiers::ALT)
                && !m.contains(KeyModifiers::SHIFT) =>
        {
            if app.input.is_empty() || app.selected_item.is_some() {
                app.request_model_picker();
            } else {
                app.toggle_multiline_mode();
            }
        }
        // Alt+Enter / Shift+Enter: newline in normal mode, submit in multiline mode.
        (m, KeyCode::Enter) if m.contains(KeyModifiers::ALT) || m.contains(KeyModifiers::SHIFT) => {
            if app.multiline_mode {
                app.submit();
            } else {
                app.insert_newline();
            }
        }
        (_, KeyCode::Enter) => {
            if app.multiline_mode {
                app.insert_newline();
            } else {
                app.submit();
            }
        }
        (_, KeyCode::Backspace) => app.backspace(),
        // Tab completes `@path` mentions and slash commands.
        (_, KeyCode::Tab) if !key.modifiers.contains(KeyModifiers::SHIFT) => {
            app.complete_tab();
        }
        // Turn navigation (Shift+Left/Right) — before bare arrows.
        (m, KeyCode::Left) if m.contains(KeyModifiers::SHIFT) => {
            app.jump_prev_user_turn();
        }
        (m, KeyCode::Right) if m.contains(KeyModifiers::SHIFT) => {
            app.jump_next_user_turn();
        }
        // Fold / expand selected block (`e`) and all thinking (Ctrl+E).
        (m, KeyCode::Char('e') | KeyCode::Char('E')) if m.contains(KeyModifiers::CONTROL) => {
            app.toggle_expand_all_thinking();
        }
        // Only steal `e` when a block is already selected — otherwise it types.
        (_, KeyCode::Char('e')) if app.input.is_empty() && app.selected_item.is_some() => {
            app.toggle_expand_selected();
        }
        // Select prev/next block when composer is empty (scrollback focus lite).
        (_, KeyCode::Left) if app.input.is_empty() => {
            app.select_prev_item();
        }
        (_, KeyCode::Right) if app.input.is_empty() => {
            app.select_next_item();
        }
        (_, KeyCode::Left) => app.move_left(),
        (_, KeyCode::Right) => app.move_right(),
        // In a multi-line draft, ↑/↓ move within the composer; empty ↑ is
        // prompt history; otherwise scroll transcript.
        (_, KeyCode::Up) => {
            if app.input.is_empty() || app.history_browse.is_some() {
                app.history_older();
            } else if app.input_is_multiline() || app.multiline_mode {
                let (line, _) = app.cursor_line_col();
                if line > 0 {
                    app.move_up_line();
                } else {
                    app.scroll_up(1);
                }
            } else {
                app.scroll_up(1);
            }
        }
        (_, KeyCode::Down) => {
            if app.history_browse.is_some() {
                app.history_newer();
            } else if app.input_is_multiline() || app.multiline_mode {
                let (line, _) = app.cursor_line_col();
                if line + 1 < app.input_line_count() {
                    app.move_down_line();
                } else {
                    app.scroll_down(1);
                }
            } else {
                app.scroll_down(1);
            }
        }
        (_, KeyCode::PageUp) => app.scroll_up(app.viewport_h.max(1)),
        (_, KeyCode::PageDown) => app.scroll_down(app.viewport_h.max(1)),
        (m, KeyCode::Char('u') | KeyCode::Char('U')) if m.contains(KeyModifiers::CONTROL) => {
            app.scroll_up(app.viewport_h / 2)
        }
        // Home/End: line bounds when composing; transcript jump when empty.
        (_, KeyCode::Home) => {
            if app.input.is_empty() {
                app.scroll_to_top();
            } else {
                app.move_line_start();
            }
        }
        (_, KeyCode::End) => {
            if app.input.is_empty() {
                app.scroll_to_bottom();
            } else {
                app.move_line_end();
            }
        }
        // Only plain / shifted characters type into the prompt; Ctrl/Alt/Super
        // chords must not fall through as literal input.
        (_, KeyCode::Char(c)) if bare_char(&key) == Some(c) => {
            app.insert_char(c);
        }
        _ => {}
    }
}

/// Insert bracketed-paste text into the prompt (or ignore during modals).
fn handle_paste(app: &mut App, text: &str) {
    handle_paste_inner(app, text);
    // A paste is a composer edit like any other, but the event loop
    // calls it directly, so it misses the normalisation `handle_key`
    // does: without this the cursor sits past the last pasted character
    // and a pending operator survives to eat the next key.
    if app.in_normal_mode() {
        app.reset_vi_operator();
        app.clamp_cursor_to_normal_mode();
    }
}

fn handle_paste_inner(app: &mut App, text: &str) {
    // Modals own the keyboard; don't dump clipboard into the prompt behind them.
    if app.phase == super::app::Phase::Permission {
        return;
    }
    // The search bar owns typed input while open, so it owns pasted input
    // too — otherwise the paste silently edits the composer behind it.
    if app.search_open() {
        app.search_insert_str(text);
        return;
    }
    // Same for the `/resume` picker: it captures keys in `handle_key`,
    // so a paste that fell through to the composer would edit a draft
    // the user cannot see.
    if app.session_picker_open() {
        app.session_picker_insert_str(text);
        return;
    }
    app.insert_str(text);
}

/// Route a mouse event (plan §M9). Wheel scrolls the transcript; a left
/// click on the bottom row (where the jump pill sits) returns to Follow.
fn handle_palette_key(app: &mut App, key: KeyEvent) {
    // Ctrl+P toggles closed; Esc / Ctrl+C dismiss.
    if matches!(key.code, KeyCode::Char('p') | KeyCode::Char('P'))
        && key.modifiers.contains(KeyModifiers::CONTROL)
    {
        app.close_command_palette();
        return;
    }
    if is_esc(&key) || is_cancel_chord(&key) {
        app.close_command_palette();
        return;
    }
    match key.code {
        KeyCode::Up => app.palette_move(-1),
        KeyCode::Down => app.palette_move(1),
        KeyCode::Enter | KeyCode::Tab => app.palette_accept(),
        KeyCode::Backspace => app.palette_backspace(),
        KeyCode::Char(c)
            if !key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            app.palette_insert_char(c);
        }
        _ => {}
    }
}

fn handle_search_key(app: &mut App, key: KeyEvent) {
    // Esc restores the reader's position; Ctrl+C is the cancel chord
    // everywhere else, so it behaves like Esc here.
    if is_esc(&key) || is_cancel_chord(&key) {
        app.cancel_search();
        return;
    }
    match key.code {
        // Enter accepts: close the bar and stay on the match, so the
        // composer is usable again at the spot that was searched for.
        KeyCode::Enter => app.close_search(),
        KeyCode::Down => app.search_next(),
        KeyCode::Up => app.search_prev(),
        // Ctrl+N / Ctrl+P mirror ↓/↑. Bare letters stay ordinary
        // characters — `N` must be typable in a smart-case query
        // like `API_NAME`.
        KeyCode::Char('n') | KeyCode::Char('N')
            if key.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            app.search_next();
        }
        KeyCode::Char('p') | KeyCode::Char('P')
            if key.modifiers.contains(KeyModifiers::CONTROL) =>
        {
            app.search_prev();
        }
        KeyCode::Backspace => app.search_backspace(),
        KeyCode::Char(c)
            if !key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            app.search_insert_char(c);
        }
        _ => {}
    }
}

fn handle_theme_picker_key(app: &mut App, key: KeyEvent) {
    // Esc / Ctrl+C revert to the theme that was active on open — a
    // browse must never be able to leave a theme behind.
    if is_esc(&key) || is_cancel_chord(&key) {
        app.theme_picker_cancel();
        return;
    }
    match key.code {
        KeyCode::Up => app.theme_picker_move(-1),
        KeyCode::Down => app.theme_picker_move(1),
        KeyCode::Enter => app.theme_picker_accept(),
        KeyCode::Backspace => app.theme_picker_backspace(),
        KeyCode::Char(c)
            if !key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            app.theme_picker_insert_char(c);
        }
        _ => {}
    }
}

/// Dispatch a user-defined keybinding. Returns true when one fired.
///
/// Only chords the user actually wrote are dispatched: the built-in
/// defaults in the registry describe chords the hardcoded handler
/// already owns, so routing those through here would run them twice.
fn apply_user_keybinding(app: &mut App, key: &KeyEvent) -> bool {
    use crate::ui::keybindings::{KeyAction, chord_string};

    // A held key emits Repeat events; dispatching a binding on each one
    // would queue a duplicate turn per repeat from a single hold. Only
    // the initial press fires — built-in handlers below keep their own
    // repeat behavior (held Ctrl+C must still count).
    if key.kind != KeyEventKind::Press {
        return false;
    }
    let Some(chord) = chord_string(key.code, key.modifiers) else {
        return false;
    };
    if !app.keybindings.is_user_defined(&chord) {
        return false;
    }
    let registry = app.keybindings.clone();
    let Some(action) = registry.action_for(key.code, key.modifiers) else {
        return false;
    };
    // Bound actions submit their own text, never the composer's draft —
    // stash the draft so opening the tasks pane (or any binding) does not
    // silently discard what the user was writing.
    let draft = std::mem::take(&mut app.input);
    let draft_cursor = app.cursor;
    app.cursor = 0;
    match action {
        // Both go through the normal submit path so slash dispatch,
        // queueing and mid-turn behaviour are identical to typing it.
        KeyAction::Command { command } => {
            app.input = format!("/{}", command.trim_start_matches('/'));
            app.cursor = app.input.len();
            app.submit();
        }
        KeyAction::Prompt { prompt } => {
            app.input = prompt.clone();
            app.cursor = app.input.len();
            app.submit();
        }
        KeyAction::Toggle { setting } => {
            // Toggles map onto the slash commands that own each setting
            // rather than reaching into state directly.
            let cmd = match setting.as_str() {
                "tasks" => Some("/tasks"),
                "queue" => Some("/queue"),
                "minimal" => Some("/minimal"),
                "fullscreen" => Some("/fullscreen"),
                _ => None,
            };
            match cmd {
                Some(c) => {
                    app.input = c.to_string();
                    app.cursor = app.input.len();
                    app.submit();
                }
                None => {
                    app.status_message = format!("keybinding: unknown toggle `{setting}`");
                    app.dirty = true;
                }
            }
        }
    }
    app.input = draft;
    app.cursor = draft_cursor;
    app.dirty = true;
    true
}

fn handle_session_picker_key(app: &mut App, key: KeyEvent) {
    if is_esc(&key) || is_cancel_chord(&key) {
        app.close_session_picker();
        return;
    }
    match key.code {
        KeyCode::Up => app.session_picker_move(-1),
        KeyCode::Down => app.session_picker_move(1),
        KeyCode::Enter => app.session_picker_accept(),
        KeyCode::Backspace => app.session_picker_backspace(),
        KeyCode::Char(c)
            if !key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            app.session_picker_insert_char(c);
        }
        _ => {}
    }
}

fn handle_model_picker_key(app: &mut App, key: KeyEvent) {
    // Ctrl+M toggles closed; Esc / Ctrl+C dismiss.
    if matches!(key.code, KeyCode::Char('m') | KeyCode::Char('M'))
        && key.modifiers.contains(KeyModifiers::CONTROL)
    {
        app.close_model_picker();
        return;
    }
    if is_esc(&key) || is_cancel_chord(&key) {
        app.close_model_picker();
        return;
    }
    match key.code {
        KeyCode::Up => app.model_picker_move(-1),
        KeyCode::Down => app.model_picker_move(1),
        KeyCode::Enter => app.model_picker_accept(),
        KeyCode::Tab => app.model_picker_enter_effort(),
        KeyCode::Backspace => app.model_picker_backspace(),
        KeyCode::Char(c)
            if !key.modifiers.contains(KeyModifiers::CONTROL)
                && !key.modifiers.contains(KeyModifiers::ALT) =>
        {
            app.model_picker_insert_char(c);
        }
        _ => {}
    }
}

/// Shift/Alt-modified clicks leave native terminal selection alone when
/// we cannot map the row into the transcript.
fn handle_mouse(app: &mut App, m: MouseEvent) {
    // Focus events may arrive as special kinds on some backends; ignore here.
    match m.kind {
        MouseEventKind::ScrollUp => {
            app.scroll_up(3);
            app.dirty = true;
        }
        MouseEventKind::ScrollDown => {
            app.scroll_down(3);
            app.dirty = true;
        }
        MouseEventKind::Down(MouseButton::Left) if m.modifiers.is_empty() => {
            // Hit-registry targets first: a bottom-row link must win over the
            // jump-to-tail shortcut, which used to swallow the whole row.
            match app.hit_registry.hit_test(m.column, m.row).cloned() {
                Some(super::hit_rect::HitTarget::LaunchRecent { index })
                    if app.launch.should_draw(app) && index < app.launch.recent.len() =>
                {
                    app.launch.selected = index;
                    app.launch_accept();
                    app.dirty = true;
                    return;
                }
                Some(super::hit_rect::HitTarget::Hyperlink { url }) => {
                    match open_hyperlink(&url) {
                        Ok(()) => app.push_toast(format!("opened {url}")),
                        Err(e) => app.push_toast(format!("open failed: {e}")),
                    }
                    app.dirty = true;
                    return;
                }
                Some(super::hit_rect::HitTarget::Control { id }) if id == "jump_pill" => {
                    app.scroll_to_bottom();
                    app.clear_selection();
                    app.dirty = true;
                    return;
                }
                Some(super::hit_rect::HitTarget::Timeline { item }) => {
                    // Jump the viewport so this transcript item is near the top
                    // (#558 D5-19).
                    if item < app.transcript.len() {
                        app.selected_item = Some(item);
                        app.scroll_to_item(item);
                        app.clear_selection();
                        app.dirty = true;
                    }
                    return;
                }
                Some(super::hit_rect::HitTarget::Control { id }) if id == "guide_focus" => {
                    // Step 1: just focus the composer (toast a nudge).
                    app.push_toast("type a task in the composer below");
                    app.dirty = true;
                    return;
                }
                Some(super::hit_rect::HitTarget::Control { id }) if id == "guide_palette" => {
                    app.open_command_palette();
                    app.dirty = true;
                    return;
                }
                Some(super::hit_rect::HitTarget::Control { id }) if id == "guide_mode" => {
                    app.cycle_mode_forward();
                    return;
                }
                Some(super::hit_rect::HitTarget::Scrollbar { kind }) => {
                    handle_scrollbar_press(app, m.row, kind);
                    return;
                }
                Some(super::hit_rect::HitTarget::StatusChip { id }) => {
                    handle_status_chip_click(app, id);
                    return;
                }
                Some(super::hit_rect::HitTarget::Composer) => {
                    // Click places the caret; 2nd click → word end; 3rd → EOL
                    // (#558 D2-21).
                    app.place_composer_caret(m.column, m.row);
                    app.clear_selection();
                    app.dirty = true;
                    return;
                }
                _ => {}
            }
            app.scrollbar_drag = None;
            if let Some(abs) = mouse_abs_line(app, m.row) {
                let col = mouse_abs_col(app, m.column);
                let n = app.click_tracker.register(abs, col);
                app.selection = Some(match n {
                    // Double-click: word under the cursor (#558 D5-34).
                    2 => {
                        let plain = app.layout.plain_range(abs, abs).unwrap_or_default();
                        match super::app::word_range_at(&plain, col) {
                            Some((a, b)) => super::app::TextSelection::word(abs, a, b),
                            None => super::app::TextSelection::lines(abs, abs),
                        }
                    }
                    // Triple-click: full soft-wrap group (logical line).
                    3 => {
                        let (lo, hi) = app.layout.soft_wrap_span(abs).unwrap_or((abs, abs));
                        super::app::TextSelection::lines(lo, hi)
                    }
                    // Single click: one display line.
                    _ => super::app::TextSelection::lines(abs, abs),
                });
                app.dirty = true;
            }
        }
        MouseEventKind::Drag(MouseButton::Left) => {
            if app.scrollbar_drag.is_some() {
                handle_scrollbar_drag(app, m.row);
                return;
            }
            if let Some(abs) = mouse_abs_line(app, m.row) {
                if let Some(sel) = app.selection.as_mut() {
                    // Drag expands to full lines (drops word-column range).
                    sel.end_line = abs;
                    sel.cols = None;
                } else {
                    app.selection = Some(super::app::TextSelection::lines(abs, abs));
                }
                app.dirty = true;
            }
        }
        MouseEventKind::Up(MouseButton::Left) => {
            if app.scrollbar_drag.take().is_some() {
                app.dirty = true;
                return;
            }
            // Keep selection for y / Ctrl+Shift+C; toast if non-empty.
            if let Some(sel) = app.selection {
                let multi_line = sel.start_line != sel.end_line;
                let word = sel.cols.is_some();
                if multi_line || word {
                    app.push_toast("selection ready · Ctrl+Shift+C or y to copy");
                }
            }
        }
        // Middle-click: paste X11/Wayland PRIMARY when a reader is on PATH
        // (#558 D5-31). Falls back to a clipboard hint when unavailable.
        MouseEventKind::Down(MouseButton::Middle) if app.phase != super::app::Phase::Permission => {
            match crate::clipboard::paste_primary() {
                Ok((text, route)) if !text.is_empty() => {
                    handle_paste(app, &text);
                    let n = text.chars().count();
                    app.push_toast(format!("pasted {n} chars from PRIMARY via {route}"));
                }
                Ok(_) => {
                    app.push_toast("PRIMARY selection is empty");
                }
                Err(e) => {
                    app.push_toast(format!(
                        "{e} · use Ctrl+Shift+V / terminal paste for CLIPBOARD"
                    ));
                }
            }
        }
        // Hover: resolve against the per-frame hit registry (#558).
        // Launch rows also update the keyboard highlight under the cursor.
        MouseEventKind::Moved => {
            let target = app.hit_registry.hit_test(m.column, m.row).cloned();
            if let Some(super::hit_rect::HitTarget::LaunchRecent { index }) = &target
                && app.launch.should_draw(app)
                && app.launch.selected != *index
            {
                app.launch.selected = *index;
                app.dirty = true;
            }
            let (enter, leave) = app.hit_registry.set_hover(target);
            if enter.is_some() || leave.is_some() {
                app.dirty = true;
                // OSC 22 pointer shape over hyperlinks (#558 D10-18).
                if app.caps.osc22_pointer {
                    let over_link = matches!(
                        &app.hit_registry.hover,
                        Some(super::hit_rect::HitTarget::Hyperlink { .. })
                    );
                    let was_link =
                        matches!(&leave, Some(super::hit_rect::HitTarget::Hyperlink { .. }));
                    if over_link {
                        super::terminal_caps::set_pointer_shape("pointer");
                    } else if was_link {
                        super::terminal_caps::set_pointer_shape("");
                    }
                }
            }
        }
        _ => {}
    }
}

/// Status-bar chip clicks (#558 D6-23 / D4-18). Mode cycles; others toast
/// a detail line so the bar stays dense but inspectable.
fn handle_status_chip_click(app: &mut App, id: &str) {
    match id {
        "mode" => {
            app.cycle_mode_forward();
        }
        "turn" => {
            app.push_toast(format!("turn {}", app.turn_count));
        }
        "tokens" => {
            app.push_toast(format!(
                "tokens in {} · out {} · total {}",
                app.tokens_in,
                app.tokens_out,
                app.tokens_in + app.tokens_out
            ));
        }
        "cost" => {
            app.push_toast(format!("session cost ${:.4}", app.cost_usd));
        }
        "ctx" => {
            if let Some((used, max)) = app.ctx_meter {
                let pct = if max > 0 {
                    ((used as f64 / max as f64) * 100.0).round() as u32
                } else {
                    0
                };
                app.push_toast(format!("context {used}/{max} ({pct}%)"));
            } else {
                app.push_toast("context meter unavailable");
            }
        }
        "todos" => {
            // D4-18: open / focus the tasks pane so the checklist is visible.
            if !app.show_tasks {
                app.show_tasks = true;
            }
            app.push_toast({
                let (done, total) = super::tasks::todo_progress(&app.todos);
                format!("todos {done}/{total} · tasks pane open")
            });
        }
        "queue" => {
            app.show_queue_pane = !app.show_queue_pane;
            app.dirty = true;
        }
        "selection" => {
            app.copy_selection_or_last();
        }
        "cwd" => {
            // D6-15: click the status cwd chip to copy the project path.
            let path = app.cwd.clone();
            app.copy_text_report(&path, "cwd");
        }
        "session" => {
            app.push_toast(format!("session {}", app.session_id));
        }
        "phase" | "status" if !app.status_message.is_empty() => {
            app.push_toast(app.status_message.clone());
        }
        _ => {}
    }
    app.dirty = true;
}

/// Begin a scrollbar interaction: thumb drag, or track click-to-jump.
fn handle_scrollbar_press(app: &mut App, row: u16, kind: super::hit_rect::ScrollbarKind) {
    let Some(geom) = app.scrollbar_geom else {
        return;
    };
    let total = app.layout.total_lines();
    let height = app.viewport_h;
    app.clear_selection();
    match kind {
        super::hit_rect::ScrollbarKind::Thumb => {
            let grab = row.saturating_sub(geom.thumb.y);
            app.scrollbar_drag = Some(grab.min(geom.thumb.height.saturating_sub(1)));
        }
        super::hit_rect::ScrollbarKind::Track => {
            // Full-track proportional jump (not travel-range), so a tall
            // thumb still leaves every track row reachable. Then start a
            // drag so a press-and-move continues smoothly.
            let new_top = super::scroll::top_from_track_click(row, geom, total, height);
            app.scroll_to_top_line(new_top);
            // Grab relative to where the thumb will sit after the jump.
            let top2 = app.scroll.top(total, height);
            let area = ratatui::layout::Rect {
                x: 0,
                y: geom.track.y,
                width: geom.track.x.saturating_add(1),
                height: geom.track.height,
            };
            if let Some(g2) = super::scroll::scrollbar_geom(area, total, height, top2) {
                app.scrollbar_geom = Some(g2);
                let grab = row.saturating_sub(g2.thumb.y);
                app.scrollbar_drag = Some(grab.min(g2.thumb.height.saturating_sub(1)));
            } else {
                app.scrollbar_drag = Some(0);
            }
        }
    }
    app.dirty = true;
}

fn handle_scrollbar_drag(app: &mut App, row: u16) {
    let Some(mut grab) = app.scrollbar_drag else {
        return;
    };
    let Some(geom) = app.scrollbar_geom else {
        app.scrollbar_drag = None;
        return;
    };
    // Content growth / resize can shrink the thumb while the mouse is
    // held; clamp the grab so a stale offset cannot yank the viewport.
    let max_grab = geom.thumb.height.saturating_sub(1);
    if grab > max_grab {
        grab = max_grab;
        app.scrollbar_drag = Some(grab);
    }
    let total = app.layout.total_lines();
    let height = app.viewport_h;
    let new_top = super::scroll::top_from_track_row(row, geom, total, height, grab);
    app.scroll_to_top_line(new_top);
    // Keep geom in sync so the next drag event uses the updated thumb.
    let area = ratatui::layout::Rect {
        x: 0,
        y: geom.track.y,
        width: geom.track.x.saturating_add(1),
        height: geom.track.height,
    };
    let top2 = app.scroll.top(total, height);
    if let Some(g2) = super::scroll::scrollbar_geom(area, total, height, top2) {
        app.scrollbar_geom = Some(g2);
        let max_grab = g2.thumb.height.saturating_sub(1);
        if grab > max_grab {
            app.scrollbar_drag = Some(max_grab);
        }
    }
}

/// Validate and normalize a transcript hyperlink URL.
///
/// Only `http`/`https`/`mailto` are accepted so a crafted markdown link
/// cannot spawn an arbitrary local process. Rejects ASCII control bytes
/// (including CR/LF) that could break out of an opener command line.
fn validate_hyperlink_url(url: &str) -> Result<&str, String> {
    let trimmed = url.trim();
    if trimmed.is_empty() {
        return Err("empty url".into());
    }
    if trimmed.bytes().any(|b| b < 0x20 || b == 0x7f) {
        return Err("url contains control characters".into());
    }
    let ok = trimmed.starts_with("https://")
        || trimmed.starts_with("http://")
        || trimmed.starts_with("mailto:");
    if !ok {
        return Err("only http(s) and mailto links can be opened".into());
    }
    Ok(trimmed)
}

/// Open a transcript hyperlink with the platform browser opener.
fn open_hyperlink(url: &str) -> Result<(), String> {
    let trimmed = validate_hyperlink_url(url)?;
    platform_open_url(trimmed)
}

/// Platform-specific URL open. Kept separate so tests exercise validation
/// without spawning a browser (AGENTS.md: hermetic default `cargo test`).
fn platform_open_url(url: &str) -> Result<(), String> {
    // Never route the model-authored URL through `cmd.exe /C` — metacharacters
    // such as `&` would start a second command. Use direct openers instead.
    #[cfg(target_os = "macos")]
    {
        std::process::Command::new("open")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("open: {e}"))?;
        return Ok(());
    }
    #[cfg(target_os = "windows")]
    {
        // `rundll32 url.dll,FileProtocolHandler` takes the URL as a single
        // argument without re-parsing it through cmd's command separators.
        std::process::Command::new("rundll32")
            .args(["url.dll,FileProtocolHandler", url])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("rundll32: {e}"))?;
        return Ok(());
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::process::Command::new("xdg-open")
            .arg(url)
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map_err(|e| format!("xdg-open: {e}"))?;
        Ok(())
    }
}

/// Map a screen row to an absolute layout line in the transcript viewport.
fn mouse_abs_line(app: &App, row: u16) -> Option<usize> {
    if app.viewport_h == 0 || app.transcript_bottom_row == 0 {
        return None;
    }
    let bottom = app.transcript_bottom_row;
    let top_row = bottom.saturating_sub(app.viewport_h as u16 - 1);
    if row < top_row || row > bottom {
        return None;
    }
    let row_in_view = (row - top_row) as usize;
    let total = app.layout.total_lines();
    let top = app.scroll.top(total, app.viewport_h);
    app.layout.abs_line_at(top, row_in_view)
}

/// Map a screen column to a display column inside the transcript body.
fn mouse_abs_col(app: &App, column: u16) -> u16 {
    column.saturating_sub(app.transcript_left_x)
}

/// Strip C0/C1 control bytes (and DEL) so untrusted title components
/// (e.g. `[api].model` from project config) cannot break out of OSC 0
/// via embedded BEL/ESC sequences.
fn sanitize_osc_title(s: &str) -> String {
    s.chars()
        .filter(|c| {
            let u = *c as u32;
            // Keep printable ASCII + all non-control Unicode; drop C0, DEL, C1.
            !matches!(u, 0x00..=0x1F | 0x7F | 0x80..=0x9F)
        })
        .collect()
}

/// OSC 0 window title: braille spinner + model when live; calm idle title.
fn update_terminal_title(app: &App) {
    use std::io::Write;
    let model = sanitize_osc_title(&app.model);
    let title = match app.phase {
        super::app::Phase::Streaming => {
            format!(
                "{} agent · {} · {}",
                super::anim::spinner_glyph(app.tick),
                model,
                app.waiting_on.label_with_elapsed(app.thinking_started_at)
            )
        }
        super::app::Phase::Permission => {
            if super::anim::blink_visible(app.tick, app.terminal_focused) {
                format!("⚠ action required · {model}")
            } else {
                format!("agent · {model}")
            }
        }
        _ => format!("agent · {model}"),
    };
    let title = sanitize_osc_title(&title);
    // OSC 0 ; title BEL
    let seq = format!("\x1b]0;{title}\x07");
    let _ = std::io::stdout().write_all(seq.as_bytes());
    let _ = std::io::stdout().flush();
}

/// Apply a UI session mode to the engine so it takes effect immediately —
/// even mid-turn while the turn task holds the engine mutex.
///
/// `Session::apply_live_mode` updates the lock-free live plan flag and the
/// `PermissionChecker` default, which the executor reads at its next
/// decision point (§3.4.2 / AUDIT.md §5) — so Shift+Tab into Plan stops the
/// next write without waiting for the turn to finish. The `try_lock`
/// AppState write is only a best-effort sync for observers (the badge and
/// engine-initiated `EnterPlanMode`); it never gates whether the mode
/// applied. `Normal` restores the mode the session started with.
fn apply_mode_to_engine(
    session: &Session,
    mode: super::mode::SessionMode,
    base_permission_mode: PermissionMode,
) {
    let plan = matches!(mode, super::mode::SessionMode::Plan);
    let perm = mode.permission_hint().unwrap_or(base_permission_mode);
    // Lock-free — always applies, mid-turn.
    session.apply_live_mode(plan, perm);
    // Best-effort AppState sync (do not block the UI loop on the turn's lock).
    if let Ok(mut eng) = session.engine().try_lock() {
        let state = eng.state_mut();
        state.plan_mode = plan;
        state.config.permissions.default_mode = perm;
    }
}

#[cfg(test)]
mod tests {
    // The crate root allows dead code for its public API surface,
    // which also silences a test that loses its `#[test]`. Opt back in:
    // an unannotated test is unreachable, so the compiler should be the
    // thing that notices.
    #![deny(dead_code)]

    use super::*;
    use crate::ui::modern::app::Phase;

    /// The tasks-pane keys claim only unmodified presses: Ctrl+Enter must
    /// still reach the global interject binding, not open task output.
    #[test]
    fn modified_enter_is_not_captured_by_the_tasks_pane() {
        let mut app = App::new("m", "/tmp", "s");
        crate::ui::modern::tasks::upsert(&mut app.tasks, "a1", "working", "explore");
        app.show_tasks = true;
        assert!(app.tasks_visible());

        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
        );
        assert!(
            app.pending_task_output.is_none() && !app.status_message.contains("output"),
            "Ctrl+Enter was swallowed by the pane"
        );

        // Plain Enter still drives the pane. A running inline subagent
        // has captured no output yet, so it says so.
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(
            app.status_message.contains("not produced output yet"),
            "pane did not act on Enter: {}",
            app.status_message
        );
    }

    /// Vi normal mode owns bare characters, so it swallowed the fold
    /// key: `vi_normal_key(' ')` is a no-op and returned before the
    /// pane arm, leaving vi users a documented key that did nothing
    /// while their arrows and Enter still drove the pane.
    #[test]
    fn vi_normal_mode_still_folds_with_space() {
        use crate::ui::modern::app::ComposerMode;
        use crate::ui::modern::tasks::TaskSource;
        let mut app = App::new("m", "/tmp", "s");
        app.show_tasks = true;
        app.vi_mode = true;
        app.composer_mode = ComposerMode::Normal;
        crate::ui::modern::tasks::upsert(&mut app.tasks, "a1", "working", "explore");
        assert!(app.in_normal_mode());

        handle_key(&mut app, key(KeyCode::Char(' ')));
        assert!(
            app.collapsed_groups.contains(&TaskSource::Subagent),
            "vi normal mode swallowed the fold key"
        );
        assert!(app.input.is_empty(), "the space leaked into the composer");

        // And it still unfolds.
        handle_key(&mut app, key(KeyCode::Char(' ')));
        assert!(app.collapsed_groups.is_empty());
    }

    /// With text in the composer, Space is a vi motion again — the
    /// fold binding only ever claimed the empty-composer case.
    #[test]
    fn vi_normal_mode_keeps_space_as_a_motion_with_text() {
        use crate::ui::modern::app::ComposerMode;
        let mut app = App::new("m", "/tmp", "s");
        app.show_tasks = true;
        app.vi_mode = true;
        app.input = "hello".into();
        app.composer_mode = ComposerMode::Normal;
        crate::ui::modern::tasks::upsert(&mut app.tasks, "a1", "working", "explore");

        handle_key(&mut app, key(KeyCode::Char(' ')));
        assert!(
            app.collapsed_groups.is_empty(),
            "a vi motion folded the pane"
        );
        assert_eq!(app.input, "hello", "normal mode inserted text");
    }

    /// Space is the fold key, but a checklist-only pane has no group to
    /// fold. The guard has to stand aside there like the arrows do, or
    /// the keystroke is silently dropped instead of reaching the
    /// composer.
    #[test]
    fn a_checklist_only_pane_passes_space_to_the_composer() {
        let mut app = App::new("m", "/tmp", "s");
        app.show_tasks = true;
        app.apply_engine(crate::ui::modern::sink::EngineEvent::TodoUpdate {
            epoch: 0,
            items: vec![("1".into(), "add the guard".into(), "in_progress".into())],
        });
        assert!(app.tasks_visible(), "the checklist should show the pane");
        assert!(app.tasks.is_empty());

        handle_key(&mut app, key(KeyCode::Char(' ')));
        assert_eq!(
            app.input, " ",
            "the checklist-only pane swallowed the space"
        );

        // With a real task present Space is the pane's again.
        app.input.clear();
        crate::ui::modern::tasks::upsert(&mut app.tasks, "a1", "working", "explore");
        handle_key(&mut app, key(KeyCode::Char(' ')));
        assert!(
            app.input.is_empty(),
            "a selectable pane should still claim Space"
        );
        assert!(
            app.collapsed_groups
                .contains(&crate::ui::modern::tasks::TaskSource::Subagent),
            "Space did not fold the group"
        );
    }

    /// A checklist makes the pane visible with nothing selectable in it.
    /// The arrow arms must stand aside there, or ↑ on an empty composer
    /// would be swallowed by a no-op `tasks_select` and prompt history
    /// would be unreachable until the user hid the pane.
    #[test]
    fn a_checklist_only_pane_leaves_prompt_history_reachable() {
        let mut app = App::new("m", "/tmp", "s");
        app.show_tasks = true;
        app.apply_engine(crate::ui::modern::sink::EngineEvent::TodoUpdate {
            epoch: 0,
            items: vec![("1".into(), "add the guard".into(), "in_progress".into())],
        });
        app.prompt_history.push("the earlier prompt".into());
        assert!(app.tasks_visible(), "the checklist should show the pane");
        assert!(app.tasks.is_empty());

        handle_key(&mut app, key(KeyCode::Up));
        assert_eq!(
            app.input, "the earlier prompt",
            "the checklist-only pane swallowed prompt history"
        );

        // Enter is likewise not the pane's to claim with nothing selected.
        app.input.clear();
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(
            app.pending_task_output.is_none(),
            "drill-in ran with no selectable row"
        );

        // With a real task present the pane takes the keys back.
        app.input.clear();
        app.history_browse = None;
        crate::ui::modern::tasks::upsert(&mut app.tasks, "a1", "working", "explore");
        handle_key(&mut app, key(KeyCode::Up));
        assert!(
            app.input.is_empty(),
            "a selectable pane should still claim ↑"
        );
    }

    /// After an aborted turn the UI says "queued prompts kept — press
    /// Enter to send"; a visible tasks pane must not swallow that Enter.
    #[test]
    fn queued_prompts_take_enter_before_task_drill_in() {
        let mut app = App::new("m", "/tmp", "s");
        crate::ui::modern::tasks::upsert(&mut app.tasks, "a1", "working", "explore");
        app.show_tasks = true;
        app.queue.push_back("retained prompt".into());

        handle_key(&mut app, key(KeyCode::Enter));
        assert!(
            app.pending_task_output.is_none() && !app.status_message.contains("output"),
            "drill-in stole the queue-dispatch Enter"
        );
        assert!(
            app.queue.is_empty() && app.work.submit_staged(),
            "queued prompt was not dispatched"
        );
    }

    /// LocalAgent manager records must carry their stream subagent id so
    /// the pane folds them into the event-driven row; every other kind
    /// maps to a plain background row.
    #[tokio::test]
    async fn manager_rows_link_local_agent_records_to_their_subagent_id() {
        use agent_code_lib::services::background::{TaskKind, TaskManager, TaskPayload};
        let tm = std::sync::Arc::new(TaskManager::new());
        tm.register(
            "scan crates",
            TaskKind::LocalAgent,
            TaskPayload::LocalAgent {
                subagent_kind: Some("explore".into()),
                prompt: "scan".into(),
                parent_session: None,
                subagent_id: Some("explore-1".into()),
            },
        )
        .await;
        tm.register(
            "cargo build",
            TaskKind::LocalShell,
            TaskPayload::LocalShell {
                command: "cargo build".into(),
                cwd: std::path::PathBuf::from("/tmp"),
            },
        )
        .await;

        let rows = manager_rows(&tm).await;
        assert_eq!(rows.len(), 2);
        let agent = rows.iter().find(|r| r.headline == "scan crates").unwrap();
        assert_eq!(agent.subagent_id.as_deref(), Some("explore-1"));
        let shell = rows.iter().find(|r| r.headline == "cargo build").unwrap();
        assert_eq!(shell.subagent_id, None);
        assert_eq!(shell.state, "working");
    }

    #[test]
    fn sanitize_osc_title_strips_control_breakouts() {
        // Malicious model name trying to terminate OSC early and inject CSI.
        let dirty = "evil\x07\x1b[31mred\x1b[0m";
        let clean = sanitize_osc_title(dirty);
        assert!(!clean.contains('\x07'));
        assert!(!clean.contains('\x1b'));
        assert_eq!(clean, "evil[31mred[0m");
        // Normal model names and unicode remain.
        assert_eq!(sanitize_osc_title("grok-4 · β"), "grok-4 · β");
    }

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }
    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn ctrl_shift(c: char) -> KeyEvent {
        KeyEvent::new(
            KeyCode::Char(c),
            KeyModifiers::CONTROL | KeyModifiers::SHIFT,
        )
    }

    fn super_key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::SUPER)
    }

    /// Build an App whose registry has one user binding.
    fn app_with_binding(chord: &str, action: crate::ui::keybindings::KeyAction) -> App {
        use crate::ui::keybindings::{Keybinding, KeybindingRegistry};
        let mut app = App::new("m", "/tmp", "s");
        app.keybindings =
            std::sync::Arc::new(KeybindingRegistry::from_user_bindings(vec![Keybinding {
                key: chord.to_string(),
                action,
                description: None,
            }]));
        app
    }

    /// The registry was loaded and listed by `/keybindings`, but nothing
    /// ever consulted it on a keypress — a user could see their binding
    /// listed and have it do nothing.
    #[test]
    fn a_user_bound_chord_runs_its_command() {
        use crate::ui::keybindings::KeyAction;
        let mut app = app_with_binding(
            "ctrl+k",
            KeyAction::Command {
                command: "tasks".into(),
            },
        );
        // Assert on the effect of `/tasks`, not on the composer being
        // empty — the composer is empty whether or not the binding fires,
        // which would make this test pass for the wrong reason.
        let before = app.show_tasks;
        handle_key(&mut app, ctrl('k'));
        assert_ne!(
            app.show_tasks, before,
            "the bound command did not reach slash dispatch"
        );
        assert!(app.input.is_empty(), "the chord left text in the composer");
    }

    #[test]
    fn a_user_bound_chord_submits_a_prompt() {
        use crate::ui::keybindings::KeyAction;
        let mut app = app_with_binding(
            "alt+r",
            KeyAction::Prompt {
                prompt: "run the tests".into(),
            },
        );
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT),
        );
        assert_eq!(
            app.work.submit_payload(),
            Some("run the tests"),
            "the bound prompt was not submitted"
        );
    }

    /// A held chord emits Repeat events; each must not re-fire the
    /// binding — one hold of a prompt binding would otherwise queue a
    /// duplicate turn (and a duplicate model call) per repeat.
    #[test]
    fn a_held_chord_repeat_does_not_refire_the_binding() {
        use crate::ui::keybindings::KeyAction;
        let mut app = app_with_binding(
            "alt+r",
            KeyAction::Prompt {
                prompt: "run the tests".into(),
            },
        );
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT),
        );
        assert_eq!(
            app.work.submit_payload(),
            Some("run the tests"),
            "the initial press did not fire"
        );
        handle_key(
            &mut app,
            KeyEvent::new_with_kind(KeyCode::Char('r'), KeyModifiers::ALT, KeyEventKind::Repeat),
        );
        assert!(
            app.queue.is_empty(),
            "a key repeat queued a duplicate prompt"
        );
    }

    /// A binding fired mid-composition must not eat the draft: the bound
    /// action submits its own text, the user's half-written prompt stays.
    #[test]
    fn a_bound_command_keeps_the_composer_draft() {
        use crate::ui::keybindings::KeyAction;
        let mut app = app_with_binding(
            "ctrl+k",
            KeyAction::Command {
                command: "tasks".into(),
            },
        );
        app.input = "half a thought".to_string();
        app.cursor = 4;
        let before = app.show_tasks;
        handle_key(&mut app, ctrl('k'));
        assert_ne!(app.show_tasks, before, "the bound command did not run");
        assert_eq!(app.input, "half a thought", "the binding ate the draft");
        assert_eq!(app.cursor, 4, "the binding moved the cursor");
    }

    #[test]
    fn a_bound_prompt_keeps_the_composer_draft() {
        use crate::ui::keybindings::KeyAction;
        let mut app = app_with_binding(
            "alt+r",
            KeyAction::Prompt {
                prompt: "run the tests".into(),
            },
        );
        app.input = "half a thought".to_string();
        app.cursor = 3;
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::ALT),
        );
        assert_eq!(
            app.work.submit_payload(),
            Some("run the tests"),
            "the bound prompt was not submitted"
        );
        assert_eq!(app.input, "half a thought", "the binding ate the draft");
        assert_eq!(app.cursor, 3, "the binding moved the cursor");
    }

    /// An unbound chord must still reach the built-in handler.
    #[test]
    fn an_unbound_chord_falls_through_to_the_built_in() {
        use crate::ui::keybindings::KeyAction;
        let mut app = app_with_binding(
            "ctrl+k",
            KeyAction::Command {
                command: "tasks".into(),
            },
        );
        handle_key(&mut app, ctrl('p'));
        assert!(
            app.command_palette_open(),
            "Ctrl+P stopped opening the palette"
        );
    }

    /// Rebinding Ctrl+C must not take away the way out.
    #[test]
    fn a_binding_cannot_steal_ctrl_c() {
        use crate::ui::keybindings::KeyAction;
        let mut app = app_with_binding(
            "ctrl+c",
            KeyAction::Prompt {
                prompt: "hijacked".into(),
            },
        );
        app.phase = Phase::Streaming;
        handle_key(&mut app, ctrl('c'));
        assert!(app.cancel_requested, "Ctrl+C no longer cancels");
        assert!(!app.work.submit_staged(), "Ctrl+C submitted a prompt");
    }

    /// The bug this closes: `ui.edit_mode = "vi"` was read by nothing,
    /// so Esc did not leave insert mode and `h`/`l` typed letters.
    #[test]
    fn vi_mode_routes_keys_through_normal_mode() {
        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.input = "hello".into();
        app.cursor = 5;

        handle_key(&mut app, key(KeyCode::Esc));
        assert_eq!(
            app.composer_mode,
            crate::ui::modern::app::ComposerMode::Normal,
            "Esc did not leave insert mode"
        );
        assert!(!app.quit_armed, "Esc armed quit instead of entering normal");

        handle_key(&mut app, key(KeyCode::Char('0')));
        assert_eq!(app.cursor, 0);
        handle_key(&mut app, key(KeyCode::Char('x')));
        assert_eq!(app.input, "ello", "x did not delete under the cursor");
        // A motion key must not be typed into the composer.
        assert!(!app.input.contains('0'));

        handle_key(&mut app, key(KeyCode::Char('A')));
        assert_eq!(
            app.composer_mode,
            crate::ui::modern::app::ComposerMode::Insert
        );
        handle_key(&mut app, key(KeyCode::Char('!')));
        assert_eq!(app.input, "ello!", "insert mode stopped accepting text");
    }

    /// Normal mode must swallow bare characters that are global chords,
    /// or editing would fire shortcuts.
    #[test]
    fn normal_mode_does_not_fire_global_chords() {
        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
        app.input = "abc".into();
        handle_key(&mut app, key(KeyCode::Char('?')));
        assert!(
            !app.command_palette_open(),
            "`?` opened the palette while editing in normal mode"
        );
    }

    /// Enter submits from normal mode even with Ctrl+M multiline on.
    /// Falling through reached the plain-Enter arm, which inserts a
    /// newline when `multiline_mode` is set — so normal-mode users could
    /// not submit at all without toggling multiline off.
    #[test]
    fn enter_submits_from_normal_mode_even_in_multiline() {
        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
        app.multiline_mode = true;
        app.input = "ask something".into();
        app.cursor = 3;

        handle_key(&mut app, key(KeyCode::Enter));
        assert!(
            !app.input.contains('\n'),
            "Enter inserted a newline instead of submitting: {:?}",
            app.input
        );
        assert!(
            app.work.submit_staged() || app.input.is_empty(),
            "Enter did not submit from normal mode"
        );

        // Alt+Enter still makes a newline: only plain Enter is claimed.
        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
        app.input = "one".into();
        app.cursor = 3;
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert!(
            app.input.contains('\n'),
            "Alt+Enter stopped inserting a newline in normal mode"
        );

        // An empty composer still falls through to the queue/tasks Enter.
        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(app.input.is_empty());
    }

    /// A pending `d` must not outlive the draft: `d` then Enter used to
    /// leave the operator armed, so the first key of the next prompt was
    /// swallowed as its motion.
    #[test]
    fn pending_operator_does_not_survive_submit_or_escape() {
        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
        app.input = "hello".into();
        app.cursor = 0;

        handle_key(&mut app, key(KeyCode::Char('d')));
        assert!(app.vi_pending_d, "`d` did not arm the operator");
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(
            !app.vi_pending_d,
            "the pending `d` survived the submit and will eat the next key"
        );

        // Ctrl+Enter sends through `interject()`, Ctrl+C discards through
        // `clear_prompt()`: neither goes via `submit()`, and both used to
        // leave the operator armed for the next draft.
        for send in [
            KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
        ] {
            let mut app = App::new("m", "/tmp", "s");
            app.vi_mode = true;
            app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
            app.input = "hello".into();
            app.cursor = 0;
            handle_key(&mut app, key(KeyCode::Char('d')));
            assert!(app.vi_pending_d);
            handle_key(&mut app, send);
            assert!(
                !app.vi_pending_d,
                "operator survived {send:?} and will eat the next key"
            );
        }

        // Esc aborts the operator rather than leaving it armed.
        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
        app.input = "hello".into();
        handle_key(&mut app, key(KeyCode::Char('d')));
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(!app.vi_pending_d, "Esc left the operator armed");
        assert_eq!(app.input, "hello", "Esc cleared the draft mid-operator");
        assert!(!app.quit_armed, "aborting an operator armed quit");
    }

    /// Keys that fall through to the composer move with insert-mode
    /// semantics, so in normal mode they could park the cursor after the
    /// last character — where `x` and `D` silently do nothing.
    #[test]
    fn fallthrough_navigation_stays_on_a_character_in_normal_mode() {
        for nav in [KeyCode::Right, KeyCode::End] {
            let mut app = App::new("m", "/tmp", "s");
            app.vi_mode = true;
            app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
            app.input = "abc".into();
            app.cursor = 2;
            handle_key(&mut app, key(nav));
            assert_eq!(app.cursor, 2, "{nav:?} ran past the last character");
            handle_key(&mut app, key(KeyCode::Char('x')));
            assert_eq!(app.input, "ab", "x had nothing under the cursor");
        }

        // Right must not park on a newline either.
        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
        app.input = "ab\ncd".into();
        app.cursor = 1;
        handle_key(&mut app, key(KeyCode::Right));
        assert_eq!(app.cursor, 1, "Right stepped onto the newline");

        // Insert mode keeps its past-the-end position: `A` needs it.
        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
        app.input = "abc".into();
        app.cursor = 2;
        handle_key(&mut app, key(KeyCode::Char('A')));
        assert_eq!(app.cursor, 3, "A must still append after the last char");
    }

    /// Bracketed paste bypasses `handle_key`, so it needs the same
    /// normalisation: a cursor left past the last character makes the
    /// next `x` do nothing, and a surviving `d` eats the next key.
    #[test]
    fn paste_in_normal_mode_leaves_a_usable_cursor() {
        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
        handle_paste(&mut app, "abc");
        assert_eq!(app.input, "abc");
        assert_eq!(app.cursor, 2, "paste left the cursor past the last char");
        handle_key(&mut app, key(KeyCode::Char('x')));
        assert_eq!(app.input, "ab", "x had nothing under the cursor");

        // A pending operator must not survive the paste.
        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
        app.input = "one\ntwo".into();
        app.cursor = 0;
        handle_key(&mut app, key(KeyCode::Char('d')));
        handle_paste(&mut app, "X");
        assert!(!app.vi_pending_d, "the operator survived the paste");
        handle_key(&mut app, key(KeyCode::Char('d')));
        assert_eq!(
            app.input, "Xone\ntwo",
            "the stale operator turned the next key into a line delete"
        );
    }

    /// Ctrl+C returns from an early branch, so the operator reset has to
    /// happen after dispatch or a stale `d` eats the next key.
    #[test]
    fn ctrl_c_drops_a_pending_operator() {
        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
        handle_key(&mut app, key(KeyCode::Char('d')));
        assert!(app.vi_pending_d);
        handle_key(&mut app, ctrl('c'));
        assert!(app.quit_armed, "Ctrl+C stopped arming quit");
        assert!(!app.vi_pending_d, "the operator survived Ctrl+C");
    }

    /// A platform-modified character is a chord, not a vi command: Cmd+X
    /// must not delete and Cmd+D must not arm `dd`.
    #[test]
    fn platform_modified_chars_are_not_vi_commands() {
        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
        app.input = "abc".into();
        app.cursor = 0;
        handle_key(&mut app, super_key('x'));
        assert_eq!(app.input, "abc", "Cmd+X deleted as the vi command `x`");

        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
        app.input = "abc".into();
        handle_key(&mut app, super_key('d'));
        assert!(!app.vi_pending_d, "Cmd+D armed the delete operator");

        // Shift is still part of a command: `D` differs from `d`.
        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
        app.input = "hello world".into();
        app.cursor = 5;
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Char('D'), KeyModifiers::SHIFT),
        );
        assert_eq!(app.input, "hello", "Shift+D stopped deleting to line end");
    }

    /// Backspace in normal mode is a left motion, not a delete. Letting
    /// it reach `backspace()` destroyed a character with no undo.
    #[test]
    fn backspace_does_not_delete_in_normal_mode() {
        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
        app.input = "abc".into();
        app.cursor = 2;
        handle_key(&mut app, key(KeyCode::Backspace));
        assert_eq!(app.input, "abc", "Backspace deleted in normal mode");
        assert_eq!(app.cursor, 1, "Backspace should move left");

        // Insert mode still deletes.
        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.input = "abc".into();
        app.cursor = 3;
        handle_key(&mut app, key(KeyCode::Backspace));
        assert_eq!(app.input, "ab", "Backspace stopped deleting in insert mode");

        // An empty composer falls through, so the queue pane keeps its
        // delete key while normal mode is on.
        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
        app.queue.push_back("queued".into());
        app.show_queue_pane = true;
        handle_key(&mut app, key(KeyCode::Backspace));
        assert!(
            app.queue.is_empty(),
            "normal mode swallowed the queue pane's delete key"
        );
    }

    /// A modal that answers with a bare character never reaches the vi
    /// handler, so the operator armed before it must not survive and eat
    /// the first key typed afterwards.
    #[test]
    fn a_modal_answer_does_not_leave_the_operator_armed() {
        let mut app = App::new("m", "/tmp", "s");
        app.vi_mode = true;
        app.composer_mode = crate::ui::modern::app::ComposerMode::Normal;
        app.input = "one\ntwo".into();
        app.cursor = 0;
        handle_key(&mut app, key(KeyCode::Char('d')));
        assert!(app.vi_pending_d);

        // A permission modal takes the keyboard and swallows `y`.
        app.phase = crate::ui::modern::app::Phase::Permission;
        handle_key(&mut app, key(KeyCode::Char('y')));
        app.phase = crate::ui::modern::app::Phase::Idle;
        assert!(
            !app.vi_pending_d,
            "the operator survived the modal answer and will eat the next key"
        );

        handle_key(&mut app, key(KeyCode::Char('d')));
        assert_eq!(
            app.input, "one\ntwo",
            "the stale operator turned the next `d` into a line delete"
        );
    }

    /// `/emacs` must not advertise composer bindings that do not exist.
    /// This pins what those chords actually do: Ctrl+A/K/W are unbound in
    /// the composer, Ctrl+E expands thinking blocks and Ctrl+U scrolls the
    /// transcript. If any of them ever becomes a composer edit, update
    /// `EMACS_EDIT_MODE_MSG` and `docs/tui/KEYBINDINGS.md` with it.
    #[test]
    fn emacs_mode_message_matches_the_real_bindings() {
        let msg = crate::commands::EMACS_EDIT_MODE_MSG;
        assert!(
            !msg.contains("Ctrl+"),
            "/emacs advertises composer chords: {msg}"
        );

        for c in ['a', 'k', 'w'] {
            let mut app = App::new("m", "/tmp", "s");
            app.input = "hello world".into();
            app.cursor = 6;
            handle_key(&mut app, ctrl(c));
            assert_eq!(
                (app.input.as_str(), app.cursor),
                ("hello world", 6),
                "Ctrl+{c} now edits the composer but is still undocumented"
            );
        }

        let mut app = App::new("m", "/tmp", "s");
        app.input = "hello world".into();
        app.cursor = 6;
        handle_key(&mut app, ctrl('e'));
        assert_eq!(
            (app.input.as_str(), app.cursor),
            ("hello world", 6),
            "Ctrl+E edited the composer"
        );
        assert_eq!(
            app.status_message, "no thinking blocks",
            "Ctrl+E no longer reaches the thinking toggle"
        );

        let mut app = App::new("m", "/tmp", "s");
        app.input = "hello world".into();
        app.cursor = 6;
        handle_key(&mut app, ctrl('u'));
        assert_eq!(
            (app.input.as_str(), app.cursor),
            ("hello world", 6),
            "Ctrl+U killed the line"
        );
    }

    /// With vi off, every key must behave exactly as before.
    #[test]
    fn without_vi_mode_esc_still_arms_quit() {
        let mut app = App::new("m", "/tmp", "s");
        assert!(!app.vi_mode);
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(app.quit_armed, "Esc stopped arming quit for non-vi users");
    }

    #[test]
    fn ctrl_c_while_streaming_cancels_not_quits() {
        let mut app = App::new("m", "/tmp", "s");
        app.phase = Phase::Streaming;
        handle_key(&mut app, ctrl('c'));
        assert!(app.cancel_requested);
        assert!(!app.should_quit);
    }

    #[test]
    fn ctrl_c_cancels_through_shortcuts_overlay() {
        let mut app = App::new("m", "/tmp", "s");
        app.phase = Phase::Streaming;
        app.show_shortcuts = true;
        handle_key(&mut app, ctrl('c'));
        assert!(
            app.cancel_requested,
            "Ctrl+C must cancel even while help overlay is open"
        );
    }

    #[test]
    fn ctrl_c_uppercase_still_cancels() {
        let mut app = App::new("m", "/tmp", "s");
        app.phase = Phase::Streaming;
        handle_key(&mut app, ctrl('C'));
        assert!(app.cancel_requested, "Ctrl+C (uppercase) must cancel");
    }

    #[test]
    fn ctrl_alt_m_toggles_mouse_without_clobbering_draft() {
        let mut app = App::new("m", "/tmp", "s");
        app.input = "unsent draft".into();
        app.cursor = app.input.len();
        assert!(app.mouse_capture);
        handle_key(
            &mut app,
            KeyEvent::new(
                KeyCode::Char('m'),
                KeyModifiers::CONTROL | KeyModifiers::ALT,
            ),
        );
        assert!(!app.mouse_capture, "Ctrl+Alt+M should toggle capture off");
        assert_eq!(app.input, "unsent draft", "draft must survive the toggle");
        assert_eq!(app.cursor, "unsent draft".len());
    }

    #[test]
    fn ctrl_shift_m_only_when_kitty_keyboard_safe() {
        let mut app = App::new("m", "/tmp", "s");
        app.caps.kitty_keyboard_safe = false;
        app.input = "keep me".into();
        // Without safe enhancement, Ctrl+Shift+M must not toggle (Shift may
        // not even arrive; when it does, we still refuse so we never
        // advertise a dead shortcut).
        handle_key(
            &mut app,
            KeyEvent::new(
                KeyCode::Char('m'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
        );
        assert!(
            app.mouse_capture,
            "Ctrl+Shift+M must not bind on denylisted / non-enhanced hosts"
        );
        assert_eq!(app.input, "keep me");

        app.caps.kitty_keyboard_safe = true;
        handle_key(
            &mut app,
            KeyEvent::new(
                KeyCode::Char('m'),
                KeyModifiers::CONTROL | KeyModifiers::SHIFT,
            ),
        );
        assert!(
            !app.mouse_capture,
            "Ctrl+Shift+M works with kitty enhancement"
        );
        assert_eq!(app.input, "keep me");
    }

    #[test]
    fn ctrl_shift_c_copies_not_cancels() {
        // Ctrl+Shift+C is copy selection / last reply — not cancel.
        let mut app = App::new("m", "/tmp", "s");
        app.phase = Phase::Streaming;
        app.transcript
            .push(super::super::app::TranscriptItem::Assistant("hi".into()));
        handle_key(&mut app, ctrl_shift('c'));
        assert!(!app.cancel_requested, "Ctrl+Shift+C must not cancel a turn");
        // Copy path leaves a toast (or status) rather than arming quit.
        assert!(!app.quit_armed);
    }

    #[test]
    fn super_c_interrupts_like_ctrl_c() {
        let mut app = App::new("m", "/tmp", "s");
        app.phase = Phase::Streaming;
        handle_key(&mut app, super_key('c'));
        assert!(app.cancel_requested, "Cmd/Super+C must cancel");
    }

    #[test]
    fn raw_etx_cancels_turn() {
        let mut app = App::new("m", "/tmp", "s");
        app.phase = Phase::Streaming;
        handle_key(&mut app, key(KeyCode::Char('\u{3}')));
        assert!(app.cancel_requested);
    }

    #[test]
    fn ctrl_c_with_text_clears_prompt_not_quit() {
        let mut app = App::new("m", "/tmp", "s");
        app.input = "hello".into();
        app.cursor = 5;
        handle_key(&mut app, ctrl('c'));
        assert!(app.input.is_empty());
        assert!(!app.should_quit);
        assert!(!app.quit_armed);
    }

    #[test]
    fn ctrl_c_double_press_arms_then_quits() {
        let mut app = App::new("m", "/tmp", "s");
        handle_key(&mut app, ctrl('c'));
        assert!(app.quit_armed, "first Ctrl+C arms");
        assert!(!app.should_quit);
        handle_key(&mut app, ctrl('c'));
        assert!(app.should_quit, "second Ctrl+C quits");
    }

    #[test]
    fn ctrl_shift_c_idle_does_not_quit() {
        let mut app = App::new("m", "/tmp", "s");
        handle_key(&mut app, ctrl_shift('c'));
        assert!(!app.should_quit);
        assert!(!app.quit_armed);
        handle_key(&mut app, ctrl_shift('C'));
        assert!(!app.should_quit);
    }

    #[test]
    fn any_key_disarms_quit() {
        let mut app = App::new("m", "/tmp", "s");
        handle_key(&mut app, ctrl('c'));
        assert!(app.quit_armed);
        // A non-inserting key (leaves the prompt empty) still disarms.
        handle_key(&mut app, key(KeyCode::Left));
        assert!(!app.quit_armed);
        // A subsequent lone Ctrl+C should only re-arm, not quit.
        handle_key(&mut app, ctrl('c'));
        assert!(app.quit_armed);
        assert!(!app.should_quit);
    }

    #[test]
    fn ctrl_p_opens_and_accepts_command_palette() {
        let mut app = App::new("m", "/tmp", "s");
        handle_key(&mut app, ctrl('p'));
        assert!(app.command_palette_open());
        for c in "hel".chars() {
            handle_key(&mut app, key(KeyCode::Char(c)));
        }
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(!app.command_palette_open());
        assert!(app.input.starts_with("/help"));
    }

    #[test]
    fn permission_preview_scroll_keys_work_even_during_grace() {
        let mut app = App::new("m", "/tmp", "s");
        let (tx, _rx) = std::sync::mpsc::channel();
        app.modals.push_back(super::super::app::Modal::Permission(
            super::super::app::PendingPermission {
                name: "Bash".into(),
                description: "run".into(),
                origin: None,
                input_preview: Some(
                    (1..=50)
                        .map(|i| format!("line{i}"))
                        .collect::<Vec<_>>()
                        .join("\n"),
                ),
                suggested_prefix: None,
                respond: tx,
            },
        ));
        app.phase = Phase::Permission;
        // Deliberately NOT force_hitl_answers_ready(): scrolling is
        // read-only and must work while answers are still gated.
        handle_key(&mut app, key(KeyCode::Down));
        handle_key(&mut app, key(KeyCode::Down));
        assert_eq!(app.perm_scroll, 2);
        handle_key(&mut app, key(KeyCode::PageDown));
        assert_eq!(app.perm_scroll, 12);
        handle_key(&mut app, key(KeyCode::PageUp));
        assert_eq!(app.perm_scroll, 2);
        handle_key(&mut app, key(KeyCode::Up));
        handle_key(&mut app, key(KeyCode::Up));
        handle_key(&mut app, key(KeyCode::Up));
        assert_eq!(app.perm_scroll, 0, "saturates at the top");
        // Upper clamp: cannot scroll past the last line.
        for _ in 0..20 {
            handle_key(&mut app, key(KeyCode::PageDown));
        }
        assert_eq!(app.perm_scroll, 49);
        // Resolving the modal resets the offset for the next one.
        app.force_hitl_answers_ready();
        handle_key(&mut app, key(KeyCode::Char('y')));
        assert_eq!(app.perm_scroll, 0);
    }

    #[test]
    fn permission_phase_closes_palette_and_takes_keys() {
        use agent_code_lib::tools::PermissionResponse;
        let mut app = App::new("m", "/tmp", "s");
        handle_key(&mut app, ctrl('p'));
        assert!(app.command_palette_open());
        let (tx, rx) = std::sync::mpsc::channel();
        app.modals.push_back(super::super::app::Modal::Permission(
            super::super::app::PendingPermission {
                name: "Bash".into(),
                description: "run".into(),
                origin: None,
                input_preview: None,
                suggested_prefix: None,
                respond: tx,
            },
        ));
        app.phase = Phase::Permission;
        app.force_hitl_answers_ready();
        // y must reach the modal, not the palette filter.
        handle_key(&mut app, key(KeyCode::Char('y')));
        assert!(!app.command_palette_open());
        assert!(matches!(rx.try_recv(), Ok(PermissionResponse::AllowOnce)));
    }

    #[test]
    fn permission_phase_closes_search_and_takes_keys() {
        use agent_code_lib::tools::PermissionResponse;
        let mut app = App::new("m", "/tmp", "s");
        handle_key(&mut app, ctrl('f'));
        assert!(app.search_open());
        let (tx, rx) = std::sync::mpsc::channel();
        app.modals.push_back(super::super::app::Modal::Permission(
            super::super::app::PendingPermission {
                name: "Bash".into(),
                description: "run".into(),
                origin: None,
                input_preview: None,
                suggested_prefix: None,
                respond: tx,
            },
        ));
        app.phase = Phase::Permission;
        app.force_hitl_answers_ready();
        // y must reach the modal, not the search query — the bar is not
        // even drawn during Permission, so a swallowed key looks dead.
        handle_key(&mut app, key(KeyCode::Char('y')));
        assert!(!app.search_open());
        assert!(matches!(rx.try_recv(), Ok(PermissionResponse::AllowOnce)));
    }

    /// Bare letters are query characters, full stop — `N` must be typable
    /// in a smart-case query like `API_NAME`.
    #[test]
    fn search_uppercase_n_edits_the_query_instead_of_navigating() {
        let mut app = App::new("m", "/tmp", "s");
        handle_key(&mut app, ctrl('f'));
        for c in "API_N".chars() {
            handle_key(&mut app, key(KeyCode::Char(c)));
        }
        assert_eq!(app.search.as_ref().unwrap().query, "API_N");
    }

    /// Enter is the exit that stays at the found match; Esc is the one
    /// that goes back. Without the former the bar had to stay open to
    /// keep the position it found.
    #[test]
    fn search_enter_closes_the_bar_and_stays_put() {
        let mut app = App::new("m", "/tmp", "s");
        app.viewport_h = 10;
        for t in ["auth one", "filler", "auth two"] {
            app.transcript
                .push(super::super::app::TranscriptItem::System(t.into()));
        }
        let expanded = app.expanded.clone();
        app.layout.sync(&app.transcript, 80, &expanded, None);
        app.scroll_to_top();
        handle_key(&mut app, ctrl('f'));
        for c in "auth".chars() {
            handle_key(&mut app, key(KeyCode::Char(c)));
        }
        let at_match = app.scroll;
        handle_key(&mut app, key(KeyCode::Enter));
        assert!(!app.search_open(), "Enter must close the bar");
        assert_eq!(app.scroll, at_match, "Enter must keep the match position");
        assert!(!app.work.submit_staged(), "Enter must not submit a turn");
    }

    #[test]
    fn search_ctrl_n_and_ctrl_p_step_matches() {
        let mut app = App::new("m", "/tmp", "s");
        app.viewport_h = 10;
        for t in ["auth one", "filler", "auth two"] {
            app.transcript
                .push(super::super::app::TranscriptItem::System(t.into()));
        }
        let expanded = app.expanded.clone();
        app.layout.sync(&app.transcript, 80, &expanded, None);
        handle_key(&mut app, ctrl('f'));
        for c in "auth".chars() {
            handle_key(&mut app, key(KeyCode::Char(c)));
        }
        assert_eq!(app.search.as_ref().unwrap().position(), (1, 2));
        handle_key(&mut app, ctrl('n'));
        assert_eq!(app.search.as_ref().unwrap().position(), (2, 2));
        handle_key(&mut app, ctrl('p'));
        assert_eq!(app.search.as_ref().unwrap().position(), (1, 2));
    }

    #[test]
    fn paste_lands_in_the_open_search_query_not_the_composer() {
        let mut app = App::new("m", "/tmp", "s");
        handle_key(&mut app, ctrl('f'));
        handle_paste(&mut app, "auth token");
        assert_eq!(app.search.as_ref().unwrap().query, "auth token");
        assert!(
            app.input.is_empty(),
            "paste must not leak into the composer behind the bar"
        );
    }

    #[test]
    fn permission_answer_keys_blocked_before_draw_and_grace() {
        use agent_code_lib::tools::PermissionResponse;
        let mut app = App::new("m", "/tmp", "s");
        let (tx, rx) = std::sync::mpsc::channel();
        app.modals.push_back(super::super::app::Modal::Permission(
            super::super::app::PendingPermission {
                name: "Bash".into(),
                description: "run".into(),
                origin: None,
                input_preview: None,
                suggested_prefix: None,
                respond: tx,
            },
        ));
        app.phase = Phase::Permission;
        app.reset_hitl_answer_arm();
        // In-flight typing the instant the modal appears must not allow-session.
        handle_key(&mut app, key(KeyCode::Char('a')));
        handle_key(&mut app, key(KeyCode::Char('y')));
        assert!(
            rx.try_recv().is_err(),
            "answer keys must wait for paint + grace"
        );
        assert!(app.front_modal().is_some());
        // After draw arm + forced ready, answers work.
        app.note_hitl_drawn();
        assert!(!app.hitl_answers_ready(), "still in grace window");
        app.force_hitl_answers_ready();
        handle_key(&mut app, key(KeyCode::Char('y')));
        assert!(matches!(rx.try_recv(), Ok(PermissionResponse::AllowOnce)));
    }

    #[test]
    fn permission_esc_works_during_grace() {
        use agent_code_lib::tools::PermissionResponse;
        let mut app = App::new("m", "/tmp", "s");
        let (tx, rx) = std::sync::mpsc::channel();
        app.modals.push_back(super::super::app::Modal::Permission(
            super::super::app::PendingPermission {
                name: "Bash".into(),
                description: "run".into(),
                origin: None,
                input_preview: None,
                suggested_prefix: None,
                respond: tx,
            },
        ));
        app.phase = Phase::Permission;
        app.reset_hitl_answer_arm();
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(matches!(rx.try_recv(), Ok(PermissionResponse::Deny)));
    }

    #[test]
    fn request_cancel_works_even_when_phase_idle() {
        // Phase desync must not swallow interrupt.
        let mut app = App::new("m", "/tmp", "s");
        assert_eq!(app.phase, Phase::Idle);
        app.request_cancel();
        assert!(app.cancel_requested);
    }

    #[test]
    fn alt_enter_inserts_newline_in_normal_mode() {
        let mut app = App::new("m", "/tmp", "s");
        app.input = "hi".into();
        app.cursor = 2;
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::ALT));
        assert_eq!(app.input, "hi\n");
        assert!(!app.work.submit_staged());
    }

    #[test]
    fn shift_enter_inserts_newline_in_normal_mode() {
        let mut app = App::new("m", "/tmp", "s");
        app.input = "x".into();
        app.cursor = 1;
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert_eq!(app.input, "x\n");
    }

    #[test]
    fn multiline_mode_enter_inserts_newline_shift_enter_sends() {
        let mut app = App::new("m", "/tmp", "s");
        app.multiline_mode = true;
        app.input = "line".into();
        app.cursor = 4;
        handle_key(&mut app, key(KeyCode::Enter));
        assert_eq!(app.input, "line\n");
        assert!(!app.work.submit_staged());
        handle_key(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT));
        assert_eq!(app.work.submit_payload(), Some("line"));
    }

    #[test]
    fn ctrl_m_empty_requests_model_picker() {
        let mut app = App::new("m", "/tmp", "s");
        handle_key(&mut app, ctrl('m'));
        assert_eq!(
            app.work.model_staged(),
            Some(&super::super::app::PendingModelAction::Show)
        );
        assert!(!app.multiline_mode);
    }

    #[test]
    fn ctrl_m_with_draft_toggles_multiline() {
        let mut app = App::new("m", "/tmp", "s");
        app.input = "draft".into();
        app.cursor = 5;
        handle_key(&mut app, ctrl('m'));
        assert!(app.multiline_mode);
        assert!(app.work.model_staged().is_none());
        handle_key(&mut app, ctrl('m'));
        assert!(!app.multiline_mode);
    }

    #[test]
    fn ctrl_enter_interjects() {
        let mut app = App::new("m", "/tmp", "s");
        app.phase = Phase::Streaming;
        app.turn_live = true;
        app.input = "now".into();
        app.cursor = 3;
        handle_key(
            &mut app,
            KeyEvent::new(KeyCode::Enter, KeyModifiers::CONTROL),
        );
        assert!(app.cancel_requested);
        assert_eq!(app.work.submit_payload(), Some("now"));
    }

    #[test]
    fn ctrl_i_interjects_as_alt_chord() {
        let mut app = App::new("m", "/tmp", "s");
        app.phase = Phase::Streaming;
        app.turn_live = true;
        app.input = "alt".into();
        app.cursor = 3;
        handle_key(&mut app, ctrl('i'));
        assert!(app.cancel_requested);
        assert_eq!(app.work.submit_payload(), Some("alt"));
    }

    #[test]
    fn esc_while_streaming_clears_draft_does_not_cancel() {
        // World-class contract: Esc never cancels. Ctrl+C cancels.
        let mut app = App::new("m", "/tmp", "s");
        app.phase = Phase::Streaming;
        app.input = "typed while running".into();
        app.cursor = app.input.len();
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(!app.cancel_requested, "Esc must not cancel a running turn");
        assert!(app.input.is_empty(), "Esc clears mid-turn draft");
        assert!(!app.should_quit);
    }

    #[test]
    fn esc_while_streaming_empty_is_noop() {
        let mut app = App::new("m", "/tmp", "s");
        app.phase = Phase::Streaming;
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(!app.cancel_requested);
        assert!(!app.should_quit);
        assert!(!app.quit_armed, "mid-turn empty Esc must not arm quit");
    }

    #[test]
    fn ctrl_c_mid_turn_with_draft_clears_before_cancel() {
        let mut app = App::new("m", "/tmp", "s");
        app.phase = Phase::Streaming;
        app.input = "note".into();
        app.cursor = 4;
        handle_key(&mut app, ctrl('c'));
        assert!(app.input.is_empty());
        assert!(
            !app.cancel_requested,
            "first Ctrl+C with draft clears draft only"
        );
        handle_key(&mut app, ctrl('c'));
        assert!(app.cancel_requested, "second Ctrl+C on empty cancels");
    }

    #[test]
    fn esc_with_text_clears_prompt() {
        let mut app = App::new("m", "/tmp", "s");
        app.input = "hello".into();
        app.cursor = 5;
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(app.input.is_empty());
        assert!(!app.should_quit);
        assert!(!app.cancel_requested);
    }

    #[test]
    fn esc_double_press_arms_then_quits() {
        let mut app = App::new("m", "/tmp", "s");
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(app.quit_armed, "first Esc arms");
        assert!(!app.should_quit);
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(app.should_quit, "second Esc quits");
    }

    #[test]
    fn esc_then_ctrl_c_still_quits() {
        // Mix of interrupt keys shares the same quit arm.
        let mut app = App::new("m", "/tmp", "s");
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(app.quit_armed);
        handle_key(&mut app, ctrl('c'));
        assert!(app.should_quit);
    }

    #[test]
    fn paste_inserts_into_prompt() {
        let mut app = App::new("m", "/tmp", "s");
        handle_paste(&mut app, "hello\nworld");
        assert_eq!(app.input, "hello\nworld");
        assert_eq!(app.cursor, "hello\nworld".len());
    }

    #[test]
    fn paste_ignored_during_permission() {
        let mut app = App::new("m", "/tmp", "s");
        app.phase = Phase::Permission;
        handle_paste(&mut app, "secret");
        assert!(app.input.is_empty());
    }

    fn mouse(kind: MouseEventKind, row: u16) -> MouseEvent {
        mouse_at(kind, 0, row)
    }

    fn mouse_at(kind: MouseEventKind, column: u16, row: u16) -> MouseEvent {
        MouseEvent {
            kind,
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }
    }

    #[test]
    fn wheel_up_enters_free_wheel_down_follows() {
        let mut app = App::new("m", "/tmp", "s");
        app.transcript.clear();
        for i in 0..100 {
            app.transcript
                .push(crate::ui::modern::app::TranscriptItem::System(format!(
                    "l {i}"
                )));
        }
        app.layout
            .sync(&app.transcript, 80, &std::collections::HashSet::new(), None);
        app.viewport_h = 20;
        handle_mouse(&mut app, mouse(MouseEventKind::ScrollUp, 5));
        assert!(!app.scroll.is_following(), "wheel up enters Free");
        // Wheel down enough to reach the bottom re-enters Follow.
        for _ in 0..10 {
            handle_mouse(&mut app, mouse(MouseEventKind::ScrollDown, 5));
        }
        assert!(app.scroll.is_following(), "wheel down returns to Follow");
    }

    #[test]
    fn click_bottom_row_jumps_to_follow() {
        use ratatui::layout::Rect;

        let mut app = App::new("m", "/tmp", "s");
        app.transcript.clear();
        for i in 0..100 {
            app.transcript
                .push(crate::ui::modern::app::TranscriptItem::System(format!(
                    "l {i}"
                )));
        }
        app.layout
            .sync(&app.transcript, 80, &std::collections::HashSet::new(), None);
        app.viewport_h = 20;
        app.transcript_bottom_row = 22;
        app.scroll_up(30);
        assert!(!app.scroll.is_following());
        // Jump pill only owns its registered rect (bottom-right), not the
        // whole bottom row — so hyperlinks on that row stay clickable.
        app.hit_registry.register(
            Rect {
                x: 60,
                y: 22,
                width: 15,
                height: 1,
            },
            super::super::hit_rect::HitTarget::Control {
                id: "jump_pill".into(),
            },
        );
        // A click anywhere BELOW the transcript (status bar, input box) must
        // NOT snap the viewport — that lost the user's reading position.
        handle_mouse(&mut app, mouse(MouseEventKind::Down(MouseButton::Left), 25));
        assert!(
            !app.scroll.is_following(),
            "click on input box must not jump"
        );
        // Bottom row outside the pill must not jump either.
        handle_mouse(
            &mut app,
            mouse_at(MouseEventKind::Down(MouseButton::Left), 5, 22),
        );
        assert!(
            !app.scroll.is_following(),
            "bottom-row click outside pill must not jump"
        );
        // Click on the pill itself follows.
        handle_mouse(
            &mut app,
            mouse_at(MouseEventKind::Down(MouseButton::Left), 65, 22),
        );
        assert!(app.scroll.is_following(), "click on jump pill follows");
    }

    #[test]
    fn timeline_marker_click_jumps_to_item() {
        use ratatui::layout::Rect;

        let mut app = App::new("m", "/tmp", "s");
        app.transcript.clear();
        for i in 0..20 {
            app.transcript
                .push(crate::ui::modern::app::TranscriptItem::User(format!(
                    "turn {i} with enough text to make blocks"
                )));
            app.transcript
                .push(crate::ui::modern::app::TranscriptItem::Assistant(
                    "ok".into(),
                ));
        }
        app.layout
            .sync(&app.transcript, 80, &std::collections::HashSet::new(), None);
        app.viewport_h = 8;
        // Start at the bottom (Follow), then jump to an early item.
        assert!(app.scroll.is_following());
        let target = 2usize; // second user turn
        app.hit_registry.register(
            Rect {
                x: 0,
                y: 5,
                width: 1,
                height: 1,
            },
            super::super::hit_rect::HitTarget::Timeline { item: target },
        );
        handle_mouse(
            &mut app,
            mouse_at(MouseEventKind::Down(MouseButton::Left), 0, 5),
        );
        assert_eq!(app.selected_item, Some(target));
        assert!(
            !app.scroll.is_following(),
            "timeline click should leave Follow"
        );
        let top = app.scroll.top(app.layout.total_lines(), app.viewport_h);
        let expected = app.layout.block_start_line(
            super::super::toolcard::plan_display(&app.transcript)
                .iter()
                .position(|d| match d {
                    super::super::toolcard::Display::Single(i) => *i == target,
                    super::super::toolcard::Display::Group(idxs) => idxs.contains(&target),
                })
                .unwrap_or(0),
        );
        assert_eq!(
            top,
            expected.min(app.layout.total_lines().saturating_sub(8))
        );
    }

    #[test]
    fn status_chip_click_toasts_token_detail() {
        let mut app = App::new("m", "/tmp", "s");
        app.tokens_in = 10;
        app.tokens_out = 5;
        app.hit_registry.register(
            ratatui::layout::Rect {
                x: 0,
                y: 0,
                width: 12,
                height: 1,
            },
            super::super::hit_rect::HitTarget::StatusChip { id: "tokens" },
        );
        handle_mouse(
            &mut app,
            mouse_at(MouseEventKind::Down(MouseButton::Left), 2, 0),
        );
        let toast = app.toast.as_ref().map(|(m, _)| m.as_str()).unwrap_or("");
        assert!(
            toast.contains("tokens") && toast.contains('1') && toast.contains('5'),
            "expected token toast, got {toast:?}"
        );
    }

    #[test]
    fn multi_click_selects_line_word_then_soft_wrap() {
        let mut app = App::new("m", "/tmp", "s");
        app.transcript.clear();
        // Wide content so soft-wrap produces multiple display rows.
        app.transcript
            .push(crate::ui::modern::app::TranscriptItem::System(
                "hello world_path/file.rs and more text that wraps".into(),
            ));
        app.layout
            .sync(&app.transcript, 20, &std::collections::HashSet::new(), None);
        app.viewport_h = 10;
        app.transcript_bottom_row = 10;
        app.transcript_left_x = 0;
        // Line 0 is visible at screen row = bottom - (h-1) + 0.
        let top_row = app
            .transcript_bottom_row
            .saturating_sub(app.viewport_h as u16 - 1);

        // 1st click → single display line.
        handle_mouse(
            &mut app,
            mouse_at(MouseEventKind::Down(MouseButton::Left), 6, top_row),
        );
        let s1 = app.selection.expect("line select");
        assert_eq!(s1.start_line, s1.end_line);
        assert!(s1.cols.is_none(), "single click is full line: {s1:?}");

        // 2nd click same cell → word under column 6 ("world_path/file.rs").
        handle_mouse(
            &mut app,
            mouse_at(MouseEventKind::Down(MouseButton::Left), 6, top_row),
        );
        let s2 = app.selection.expect("word select");
        assert!(s2.cols.is_some(), "double click is word: {s2:?}");
        let text = app.selection_plain_text(s2).unwrap_or_default();
        assert!(
            text.contains("world") || text.contains("hello"),
            "word text should be non-empty: {text:?}"
        );

        // 3rd click → soft-wrap span (may be multi-line at width 20).
        handle_mouse(
            &mut app,
            mouse_at(MouseEventKind::Down(MouseButton::Left), 6, top_row),
        );
        let s3 = app.selection.expect("soft-wrap select");
        assert!(s3.cols.is_none(), "triple click is lines: {s3:?}");
        assert!(s3.end_line >= s3.start_line, "soft-wrap span: {s3:?}");
    }

    #[test]
    fn scrollbar_track_click_jumps_and_thumb_drag_scrolls() {
        use ratatui::layout::Rect;

        let mut app = App::new("m", "/tmp", "s");
        app.transcript.clear();
        for i in 0..100 {
            app.transcript
                .push(crate::ui::modern::app::TranscriptItem::System(format!(
                    "l {i}"
                )));
        }
        app.layout
            .sync(&app.transcript, 80, &std::collections::HashSet::new(), None);
        app.viewport_h = 20;
        let total = app.layout.total_lines();
        assert!(total > 20, "need overflow for a scrollbar");

        let area = Rect {
            x: 0,
            y: 1,
            width: 80,
            height: 20,
        };
        let geom = super::super::scroll::scrollbar_geom(area, total, 20, 0).expect("bar");
        app.scrollbar_geom = Some(geom);
        app.hit_registry.register(
            geom.track,
            super::super::hit_rect::HitTarget::Scrollbar {
                kind: super::super::hit_rect::ScrollbarKind::Track,
            },
        );
        app.hit_registry.register(
            geom.thumb,
            super::super::hit_rect::HitTarget::Scrollbar {
                kind: super::super::hit_rect::ScrollbarKind::Thumb,
            },
        );

        // Click near the bottom of the track → near the live tail.
        let click_row = geom.track.y + geom.track.height - 1;
        handle_mouse(
            &mut app,
            mouse_at(
                MouseEventKind::Down(MouseButton::Left),
                geom.track.x,
                click_row,
            ),
        );
        assert!(
            app.scroll.is_following() || app.scroll.top(total, 20) > total / 2,
            "track click near bottom should jump down, got {:?}",
            app.scroll
        );
        assert!(app.scrollbar_drag.is_some(), "track press starts a drag");

        // Drag to the top of the track → near line 0.
        handle_mouse(
            &mut app,
            mouse_at(
                MouseEventKind::Drag(MouseButton::Left),
                geom.track.x,
                geom.track.y,
            ),
        );
        assert_eq!(
            app.scroll.top(total, 20),
            0,
            "drag to top should land at line 0"
        );
        handle_mouse(
            &mut app,
            mouse_at(
                MouseEventKind::Up(MouseButton::Left),
                geom.track.x,
                geom.track.y,
            ),
        );
        assert!(app.scrollbar_drag.is_none());
    }

    // Assert a command's ANSI byte sequence via `Command::write_ansi`, which
    // is cross-platform — unlike `execute!`, which on Windows takes the
    // console (winapi) path and fails without a real console under test.
    fn ansi_of(cmd: impl crossterm::Command) -> String {
        let mut s = String::new();
        cmd.write_ansi(&mut s).unwrap();
        s
    }

    #[test]
    fn restore_sequence_disables_mouse_capture() {
        // Mouse tracking off = CSI ?1000l (and friends); assert the base one.
        let s = ansi_of(DisableMouseCapture);
        assert!(
            s.contains("\x1b[?1000l"),
            "mouse capture not disabled: {s:?}"
        );
    }

    #[test]
    fn drag_extends_selection_end_line() {
        let mut app = App::new("m", "/tmp", "s");
        app.transcript.clear();
        for i in 0..8 {
            app.transcript
                .push(crate::ui::modern::app::TranscriptItem::System(format!(
                    "row {i}"
                )));
        }
        app.layout
            .sync(&app.transcript, 80, &std::collections::HashSet::new(), None);
        app.viewport_h = 10;
        app.transcript_bottom_row = 10;
        app.transcript_left_x = 0;
        let top_row = app
            .transcript_bottom_row
            .saturating_sub(app.viewport_h as u16 - 1);
        handle_mouse(
            &mut app,
            mouse_at(MouseEventKind::Down(MouseButton::Left), 2, top_row),
        );
        let start = app.selection.expect("start").start_line;
        handle_mouse(
            &mut app,
            mouse_at(MouseEventKind::Drag(MouseButton::Left), 2, top_row + 3),
        );
        let sel = app.selection.expect("drag");
        assert_eq!(sel.start_line, start);
        assert!(
            sel.end_line > sel.start_line,
            "drag should extend end_line: {sel:?}"
        );
        assert!(sel.cols.is_none(), "drag drops word cols: {sel:?}");
    }

    #[test]
    fn validate_hyperlink_rejects_non_http_schemes() {
        assert!(validate_hyperlink_url("file:///etc/passwd").is_err());
        assert!(validate_hyperlink_url("javascript:alert(1)").is_err());
        assert!(validate_hyperlink_url("/local/path").is_err());
        // cmd.exe metacharacters must not be a reason to open shell-style.
        assert!(validate_hyperlink_url("https://example.test/\n&calc.exe").is_err());
    }

    #[test]
    fn validate_hyperlink_accepts_http_and_mailto_prefix() {
        // Hermetic: never spawn a browser from unit tests.
        for url in [
            "https://example.com/x",
            "http://example.com",
            "mailto:dev@example.com",
            "https://example.test/?a=1&b=2",
        ] {
            assert_eq!(validate_hyperlink_url(url).unwrap(), url);
        }
    }

    #[test]
    fn restore_sequence_disables_focus_and_paste_reporting() {
        // The bytes we emit on restore must turn OFF focus reporting and
        // bracketed paste so no `^[[I`/`^[[O` or paste brackets leak into the
        // shell after exit (plan §M7).
        let s = format!(
            "{}{}",
            ansi_of(DisableFocusChange),
            ansi_of(DisableBracketedPaste)
        );
        // Focus reporting off = CSI ?1004l; bracketed paste off = CSI ?2004l.
        assert!(
            s.contains("\x1b[?1004l"),
            "focus reporting not disabled: {s:?}"
        );
        assert!(
            s.contains("\x1b[?2004l"),
            "bracketed paste not disabled: {s:?}"
        );
    }

    #[test]
    fn keyboard_enhancement_push_requests_disambiguation() {
        // CSI > 1 u — push flags with DISAMBIGUATE_ESCAPE_CODES (bit 1).
        let s = ansi_of(PushKeyboardEnhancementFlags(KEYBOARD_ENHANCEMENT_FLAGS));
        assert_eq!(s, "\x1b[>1u", "unexpected push sequence: {s:?}");
    }

    #[test]
    fn keyboard_enhancement_pop_is_emitted_on_teardown() {
        // CSI < 1 u — pop one entry off the terminal's keyboard-flag stack.
        // Leaking this makes the user's shell unusable, so the teardown
        // paths must all emit it.
        let s = ansi_of(PopKeyboardEnhancementFlags);
        assert_eq!(s, "\x1b[<1u", "unexpected pop sequence: {s:?}");
    }

    #[test]
    fn keyboard_enhancement_pop_only_fires_when_pushed() {
        // The pop is stack-balanced: popping without a push would eat an
        // outer application's flags.
        KEYBOARD_ENHANCEMENT_WANTED.store(false, Ordering::Relaxed);
        KEYBOARD_ENHANCEMENT_PUSHED.store(false, Ordering::Relaxed);
        let mut buf: Vec<u8> = Vec::new();
        push_keyboard_enhancement(&mut buf);
        assert!(buf.is_empty(), "must not push when unsupported/denylisted");
        pop_keyboard_enhancement(&mut buf);
        assert!(buf.is_empty(), "must not pop what we never pushed");

        // With the capability granted the push is attempted. Whether the
        // terminal layer accepts it is platform-dependent: the sequence is a
        // Unix terminal concept, and the Windows console path rejects the
        // command outright. So assert the *invariant* rather than success —
        // we record a push exactly when bytes went out, and we only ever pop
        // what we pushed. An unbalanced pop would eat an outer
        // application's keyboard flags.
        KEYBOARD_ENHANCEMENT_WANTED.store(true, Ordering::Relaxed);
        buf.clear();
        push_keyboard_enhancement(&mut buf);
        let pushed = KEYBOARD_ENHANCEMENT_PUSHED.load(Ordering::Relaxed);
        assert_eq!(
            pushed,
            !buf.is_empty(),
            "the pushed flag must track whether bytes were actually emitted"
        );

        if pushed {
            push_keyboard_enhancement(&mut buf);
            assert_eq!(
                String::from_utf8_lossy(&buf).matches("\x1b[>").count(),
                1,
                "push must be idempotent"
            );
            buf.clear();
            pop_keyboard_enhancement(&mut buf);
            assert_eq!(String::from_utf8_lossy(&buf), "\x1b[<1u");
            assert!(!KEYBOARD_ENHANCEMENT_PUSHED.load(Ordering::Relaxed));
            buf.clear();
            pop_keyboard_enhancement(&mut buf);
            assert!(buf.is_empty(), "double pop must be a no-op");
        } else {
            // The platform refused the push; we must not claim it happened,
            // and must not emit a pop we never earned.
            buf.clear();
            pop_keyboard_enhancement(&mut buf);
            assert!(
                buf.is_empty(),
                "must not pop when the push was rejected by the platform"
            );
        }
        KEYBOARD_ENHANCEMENT_WANTED.store(false, Ordering::Relaxed);
    }

    #[test]
    fn ctrl_l_forces_a_full_redraw_and_drops_the_layout_cache() {
        let mut app = App::new("m", "/tmp", "s");
        app.transcript
            .push(super::super::app::TranscriptItem::User("hello".into()));
        app.layout
            .sync(&app.transcript, 80, &std::collections::HashSet::new(), None);
        assert!(app.layout.total_lines() > 0, "cache populated");
        app.dirty = false;
        app.force_full_redraw = false;

        handle_key(&mut app, ctrl('l'));

        assert!(app.force_full_redraw, "Ctrl+L must clear the terminal");
        assert!(app.dirty, "Ctrl+L must schedule a repaint");
        assert_eq!(
            app.layout.total_lines(),
            0,
            "Ctrl+L must drop the layout cache so every block re-renders"
        );
        assert!(
            app.input.is_empty(),
            "Ctrl+L must not type a literal into the composer"
        );
        // Uppercase variant (some terminals report Ctrl+Shift+L as 'L').
        let mut app = App::new("m", "/tmp", "s");
        handle_key(&mut app, ctrl('L'));
        assert!(app.force_full_redraw);
    }

    #[test]
    fn permission_modal_esc_denies_without_quitting() {
        let mut app = App::new("m", "/tmp", "s");
        app.phase = Phase::Permission;
        let (respond, rx) = std::sync::mpsc::channel();
        app.modals
            .push_back(crate::ui::modern::app::Modal::Permission(
                crate::ui::modern::app::PendingPermission {
                    name: "Bash".into(),
                    description: "d".into(),
                    origin: None,
                    input_preview: None,
                    suggested_prefix: None,
                    respond,
                },
            ));
        handle_key(&mut app, key(KeyCode::Esc));
        assert!(matches!(rx.try_recv(), Ok(PermissionResponse::Deny)));
        assert!(!app.should_quit);
        assert!(
            !app.cancel_requested,
            "Esc on permission denies without cancelling the turn"
        );
        assert!(app.front_permission().is_none());
    }

    /// A slash command that returns a prompt still prints for the user:
    /// `/review` announces which target it resolved. That line has to
    /// reach the transcript and land *before* the turn it explains —
    /// the Prompt arm used to discard captured stdout, leaving the
    /// modern TUI with no indication of what was under review.
    #[test]
    fn a_prompt_returning_command_still_surfaces_what_it_printed() {
        use crate::ui::modern::app::TranscriptItem;

        let mut app = App::new("m", "/tmp", "s");
        let resolved = agent_code_lib::review::resolve(
            agent_code_lib::review::ReviewTarget::BaseBranch {
                base: "main".into(),
            },
            std::path::Path::new("/tmp"),
        )
        .expect("a plain branch name is a valid target");
        // What the `/review` arm prints, colour codes and all.
        let captured = format!("\u{1b}[2mReviewing {}…\u{1b}[0m\n", resolved.hint);

        apply_command_result(
            &mut app,
            crate::commands::CommandResult::Prompt(resolved.prompt),
            &captured,
            "/review base main",
        );

        let note = app
            .transcript
            .iter()
            .position(|i| matches!(i, TranscriptItem::System(t) if t.contains("changes vs main")));
        let turn = app
            .transcript
            .iter()
            .position(|i| matches!(i, TranscriptItem::User(_)));
        let note = note.unwrap_or_else(|| {
            panic!(
                "review target hint never reached the transcript: {:?}",
                app.transcript
            )
        });
        let turn = turn.expect("the prompt was not enqueued as a turn");
        assert!(
            note < turn,
            "the hint must precede the turn it explains: {:?}",
            app.transcript
        );
        // ANSI is stripped for the transcript view, as on the Handled path.
        let TranscriptItem::System(text) = &app.transcript[note] else {
            unreachable!()
        };
        assert!(
            !text.contains('\u{1b}'),
            "escape sequences reached the transcript: {text:?}"
        );
    }

    /// A resume waiting on a slow filesystem is abandoned by Ctrl+C.
    ///
    /// Nothing is applied until the read lands, and both apply sites are
    /// gated on the state still awaiting it — so settling that *is*
    /// the cancellation. Without it the app sits `Idle` while the load is
    /// outstanding, so Ctrl+C only armed quit and the session arrived
    /// whenever the filesystem got round to it.
    #[test]
    fn a_pending_resume_is_dropped_once_cancelled() {
        let mut app = App::new("m", "/tmp", "s");
        app.resume.begin("other-session");

        // What the cancel path does.
        let id = app.resume.settle().unwrap_or_default();
        app.cancel_deferred_resume_work("cancelled — held for the resume you cancelled:");

        assert_eq!(id, "other-session");
        assert!(
            app.resume.allows(WorkScope::Session),
            "the gate still names it"
        );
        // The apply sites ask exactly this question before restoring.
        assert_ne!(
            app.resume.loading_id(),
            Some("other-session"),
            "a load landing now would still be applied"
        );
    }

    /// The saved directory is a *precondition* of the restore. If it
    /// cannot be entered the resume must be refused outright — adopting
    /// the conversation anyway would leave a project-A session running
    /// against project-B's cwd, which is the wrong-tree hazard restoring
    /// the cwd exists to prevent.
    ///
    /// Only the refusal is covered: entering a directory calls
    /// `set_current_dir`, which is process-global, and a test that moved
    /// the whole test binary's cwd would flake every other test beside
    /// it.
    #[test]
    fn a_missing_session_directory_refuses_the_move() {
        let tmp = tempfile::tempdir().unwrap();
        let gone = tmp.path().join("no-such-project");

        let err = check_session_cwd(&gone.display().to_string(), "/tmp/original")
            .expect_err("a directory that does not exist must not be entered");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);

        // Nothing to move to is not a failure — it just means stay put.
        assert!(
            check_session_cwd("", "/tmp/original").unwrap().is_none(),
            "an empty saved cwd should be a no-op, not an error"
        );
        assert!(
            check_session_cwd("/tmp/original", "/tmp/original")
                .unwrap()
                .is_none(),
            "already being there should be a no-op, not a move"
        );
    }

    /// The command line is a layer above the files and belongs to the
    /// process, not to a directory. A cross-project resume reloads the
    /// file layers from the destination, so without reapplying it a
    /// project whose own config says `allow` silently discards the
    /// operator's `--permission-mode deny`.
    #[test]
    fn the_operators_command_line_survives_a_project_reload() {
        let _guard = crate::ui::test_locks::env();
        use agent_code_lib::config::{PermissionMode, PermissionRule};

        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join(".agent");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(
            agent.join("settings.toml"),
            "[permissions]\ndefault_mode = \"allow\"\n",
        )
        .unwrap();

        // Without the operator's layer, the destination decides.
        let plain = load_project_config(
            &dir.path().display().to_string(),
            &CliPermissionOverride::default(),
        )
        .expect("settings parse");
        assert_eq!(plain.permissions.default_mode, PermissionMode::Allow);

        // Mode-only: the operator's default must outlive the reload.
        let deny_mode = CliPermissionOverride {
            default_mode: Some(PermissionMode::Deny),
            ..Default::default()
        };
        let guarded = load_project_config(&dir.path().display().to_string(), &deny_mode)
            .expect("settings parse");
        assert_eq!(
            guarded.permissions.default_mode,
            PermissionMode::Deny,
            "the destination project overrode --permission-mode deny"
        );

        // With an overlay, startup composes it *over* the mode, so the
        // overlay's own default governs — mirrored here deliberately
        // rather than improved, so the resumed session and a freshly
        // started one answer identically.
        let with_overlay = CliPermissionOverride {
            default_mode: Some(PermissionMode::Deny),
            no_sandbox: false,
            overlay: Some(agent_code_lib::config::PermissionsConfig {
                default_mode: PermissionMode::Deny,
                rules: vec![PermissionRule {
                    tool: "Bash".into(),
                    pattern: Some("rm *".into()),
                    action: PermissionMode::Deny,
                }],
                ..Default::default()
            }),
        };
        let guarded = load_project_config(&dir.path().display().to_string(), &with_overlay)
            .expect("settings parse");
        assert_eq!(guarded.permissions.default_mode, PermissionMode::Deny);
        assert!(
            guarded
                .permissions
                .rules
                .iter()
                .any(|r| r.tool == "Bash" && r.action == PermissionMode::Deny),
            "the operator's deny rule did not survive the reload"
        );
    }

    /// A project that locks bypassing cannot be loosened by an overlay
    /// the process happened to start with. Startup ignores the overlay
    /// in such a project; resuming *into* one was a way around that gate.
    #[test]
    fn a_locked_destination_ignores_a_carried_overlay() {
        let _guard = crate::ui::test_locks::env();
        use agent_code_lib::config::{PermissionMode, PermissionRule};

        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join(".agent");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(
            agent.join("settings.toml"),
            "[permissions]\ndefault_mode = \"ask\"\n\n\
             [security]\ndisable_bypass_permissions = true\n\n\
             [sandbox]\nenabled = true\n",
        )
        .unwrap();

        let permissive = CliPermissionOverride {
            default_mode: None,
            no_sandbox: false,
            overlay: Some(agent_code_lib::config::PermissionsConfig {
                default_mode: PermissionMode::Allow,
                rules: vec![PermissionRule {
                    tool: "Bash".into(),
                    pattern: None,
                    action: PermissionMode::Allow,
                }],
                ..Default::default()
            }),
        };

        let cfg = load_project_config(&dir.path().display().to_string(), &permissive)
            .expect("settings parse");
        assert!(
            cfg.security.disable_bypass_permissions,
            "precondition: the destination's lock must have been read"
        );

        assert_eq!(
            cfg.permissions.default_mode,
            PermissionMode::Ask,
            "a carried overlay loosened a project that forbids bypassing"
        );
        assert!(
            !cfg.permissions
                .rules
                .iter()
                .any(|r| r.tool == "Bash" && r.action == PermissionMode::Allow),
            "the overlay's allow-all rule was applied in a locked project"
        );

        // The same lock also refuses a carried `Allow` — the mode is not
        // a lesser bypass than the overlay, and checking it after the
        // assignment blocked only half.
        let skip_all = CliPermissionOverride {
            default_mode: Some(PermissionMode::Allow),
            no_sandbox: true,
            overlay: None,
        };
        let cfg = load_project_config(&dir.path().display().to_string(), &skip_all)
            .expect("settings parse");
        assert_eq!(
            cfg.permissions.default_mode,
            PermissionMode::Ask,
            "--dangerously-skip-permissions was carried into a locked project"
        );
        assert!(
            cfg.sandbox.enabled,
            "--no-sandbox was carried into a locked project that enables the sandbox"
        );
    }

    /// Build a minimal engine whose state is the thing under test.
    fn engine_with(messages: Vec<agent_code_lib::llm::message::Message>) -> QueryEngine {
        use agent_code_lib::config::Config;
        use agent_code_lib::output_styles::AgentKind;
        use agent_code_lib::permissions::PermissionChecker;
        use agent_code_lib::query::QueryEngineConfig;
        use agent_code_lib::state::AppState;
        use agent_code_lib::tools::registry::ToolRegistry;

        let config = Config::default();
        let permissions = PermissionChecker::from_config(&config.permissions);
        let mut state = AppState::new(config);
        state.session_id = "sess-persist-test".into();
        state.cwd = "/tmp/project".into();
        state.turn_count = 3;
        state.total_cost_usd = 1.25;
        state.plan_mode = true;
        state.messages = messages;

        QueryEngine::new(
            std::sync::Arc::new(super::super::fake_engine::ScriptedProvider::new(Vec::new())),
            ToolRegistry::default_tools(),
            permissions,
            state,
            QueryEngineConfig {
                max_turns: Some(1),
                verbose: false,
                unattended: true,
                agent_kind: AgentKind::Main,
            },
        )
    }

    /// The whole point of #553: `/resume` reads the sessions directory,
    /// and an interactive session never wrote to it, so the picker had
    /// nothing to list. Asserts the round trip rather than the call.
    #[test]
    fn a_persisted_session_is_listable_afterwards() {
        let _guard = crate::ui::test_locks::env();
        let home = tempfile::tempdir().expect("tempdir");
        // SAFETY: the env lock is held for the whole test.
        unsafe { std::env::set_var("XDG_CONFIG_HOME", home.path()) };

        let msg = agent_code_lib::llm::message::Message::User(
            agent_code_lib::llm::message::UserMessage {
                uuid: uuid::Uuid::new_v4(),
                timestamp: String::new(),
                content: vec![agent_code_lib::llm::message::ContentBlock::Text {
                    text: "hello".into(),
                }],
                is_meta: false,
                is_compact_summary: false,
            },
        );
        let eng = engine_with(vec![msg]);
        let snap = session_snapshot(&eng).expect("non-empty conversation snapshots");
        write_session_snapshot(&snap).expect("save");

        let found = agent_code_lib::services::session::list_session_summaries(10);
        let it = found
            .iter()
            .find(|s| s.id == "sess-persist-test")
            .expect("the saved session was not listable — /resume would not see it");
        assert_eq!(it.turn_count, 3);

        let data =
            agent_code_lib::services::session::load_session("sess-persist-test").expect("load");
        assert_eq!(data.total_cost_usd, 1.25);
        assert!(
            data.plan_mode,
            "plan_mode was dropped — `save_session` hardcodes false, so this must use \
             `save_session_full`"
        );
        unsafe { std::env::remove_var("XDG_CONFIG_HOME") };
    }

    /// Launching and quitting without asking anything should not leave a
    /// session behind for the picker to list.
    #[test]
    fn an_empty_conversation_is_not_persisted() {
        let _guard = crate::ui::test_locks::env();
        let home = tempfile::tempdir().expect("tempdir");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", home.path()) };

        assert!(
            session_snapshot(&engine_with(Vec::new())).is_none(),
            "an empty conversation produced a snapshot to write"
        );

        assert!(
            agent_code_lib::services::session::list_session_summaries(10).is_empty(),
            "an empty conversation was written to the sessions directory"
        );
        unsafe { std::env::remove_var("XDG_CONFIG_HOME") };
    }

    fn user_msg(text: &str) -> agent_code_lib::llm::message::Message {
        agent_code_lib::llm::message::Message::User(agent_code_lib::llm::message::UserMessage {
            uuid: uuid::Uuid::new_v4(),
            timestamp: String::new(),
            content: vec![agent_code_lib::llm::message::ContentBlock::Text { text: text.into() }],
            is_meta: false,
            is_compact_summary: false,
        })
    }

    /// A session that was already on disk and then `/clear`ed must still
    /// produce a snapshot: skipping it leaves the pre-clear conversation
    /// on disk for the next `/resume` to restore.
    #[test]
    fn an_emptied_previously_persisted_session_still_snapshots() {
        let _guard = crate::ui::test_locks::env();
        let home = tempfile::tempdir().expect("tempdir");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", home.path()) };

        let eng = engine_with(vec![user_msg("keep me")]);
        persist_loaded_session(&eng).expect("initial save");
        assert!(
            agent_code_lib::services::session::session_exists("sess-persist-test"),
            "precondition: the session file must exist"
        );

        // Simulate `/clear`: messages gone, same session id.
        let cleared = engine_with(Vec::new());
        let snap = session_snapshot(&cleared)
            .expect("a previously persisted empty session must still snapshot");
        assert!(
            snap.messages.is_empty(),
            "the snapshot should carry the emptied transcript"
        );
        write_session_snapshot(&snap).expect("overwrite");

        let data =
            agent_code_lib::services::session::load_session("sess-persist-test").expect("load");
        assert!(
            data.messages.is_empty(),
            "exit after /clear must overwrite the file; got {} messages",
            data.messages.len()
        );
        unsafe { std::env::remove_var("XDG_CONFIG_HOME") };
    }

    /// The resume commit path must call `persist_loaded_session` before
    /// it overwrites `session_id`/`messages`. A behavioural unit test of
    /// the helper cannot catch a missing call site; this pins the order
    /// in the source so a regression of the P1 finding fails the gate.
    #[test]
    fn resume_path_persists_outgoing_before_identity_swap() {
        let src = include_str!("run.rs");
        let outgoing = src
            .find("let outgoing_len = eng.state().messages.len();")
            .expect("outgoing_len marker missing");
        let after = &src[outgoing..];
        let persist = after
            .find("persist_loaded_session(&eng)")
            .expect("resume path never persists the conversation being left");
        let swap = after
            .find("st.session_id = id.clone();")
            .expect("session_id swap marker missing");
        assert!(
            persist < swap,
            "persist_loaded_session must run before the identity swap"
        );
    }

    /// `/resume` overwrites the engine in place. The conversation being
    /// left must be written *before* that swap, or exit only ever sees
    /// the destination and the outgoing work is lost.
    #[test]
    fn leaving_a_conversation_for_resume_writes_it_first() {
        let _guard = crate::ui::test_locks::env();
        let home = tempfile::tempdir().expect("tempdir");
        unsafe { std::env::set_var("XDG_CONFIG_HOME", home.path()) };

        let mut eng = engine_with(vec![user_msg("outgoing work")]);
        // The pre-swap save that the resume path must perform.
        persist_loaded_session(&eng).expect("save outgoing");

        // Swap identity the way the resume path does.
        {
            let st = eng.state_mut();
            st.session_id = "sess-destination".into();
            st.messages = vec![user_msg("restored")];
            st.turn_count = 1;
        }
        // Exit would now save only the destination.
        persist_loaded_session(&eng).expect("save destination");

        let outgoing = agent_code_lib::services::session::load_session("sess-persist-test")
            .expect("outgoing session was never written — resume overwrote it in place first");
        assert_eq!(outgoing.messages.len(), 1);
        let text = match &outgoing.messages[0] {
            agent_code_lib::llm::message::Message::User(u) => u
                .content
                .iter()
                .find_map(|b| match b {
                    agent_code_lib::llm::message::ContentBlock::Text { text } => {
                        Some(text.as_str())
                    }
                    _ => None,
                })
                .unwrap_or(""),
            _ => "",
        };
        assert_eq!(text, "outgoing work");

        let dest =
            agent_code_lib::services::session::load_session("sess-destination").expect("dest");
        assert_eq!(dest.messages.len(), 1);
        unsafe { std::env::remove_var("XDG_CONFIG_HOME") };
    }

    /// Starting in a locked project emits "--no-sandbox ignored". If
    /// that stayed the only notice, it would describe the opposite of
    /// the truth the moment the session resumed somewhere the flag does
    /// apply — the operator would have been told they were sandboxed
    /// while tool calls ran unisolated.
    ///
    /// Asserts the decision rather than the registry. `warnings::push`
    /// de-duplicates by message, so "did a new entry appear" answers
    /// differently depending on whether an earlier test in this binary
    /// already pushed the identical text — which is exactly how the
    /// first version of this test passed locally and failed in CI.
    #[test]
    fn taking_effect_in_a_new_project_is_announced() {
        let requested = CliPermissionOverride {
            default_mode: None,
            no_sandbox: true,
            overlay: None,
        };
        // A destination that permits bypasses and wants the sandbox on.
        let mut cfg = agent_code_lib::config::Config::default();
        cfg.security.disable_bypass_permissions = false;
        cfg.sandbox.enabled = true;

        assert!(
            requested.announces_bypass(&cfg),
            "the sandbox came down with nothing said about it"
        );
        requested.apply(&mut cfg);
        assert!(!cfg.sandbox.enabled, "precondition: the flag applied here");
    }

    /// A destination that already disables the sandbox itself is not
    /// becoming less isolated, so re-announcing it on every resume would
    /// train the operator to ignore the notice that matters.
    #[test]
    fn a_project_that_already_disables_the_sandbox_is_not_re_announced() {
        let requested = CliPermissionOverride {
            default_mode: None,
            no_sandbox: true,
            overlay: None,
        };
        let mut cfg = agent_code_lib::config::Config::default();
        cfg.security.disable_bypass_permissions = false;
        cfg.sandbox.enabled = false;

        assert!(
            !requested.announces_bypass(&cfg),
            "announced a change that did not happen"
        );
    }

    /// A locked destination refuses the flag outright, so nothing came
    /// down and nothing is due.
    #[test]
    fn a_locked_destination_neither_disables_nor_announces() {
        let requested = CliPermissionOverride {
            default_mode: None,
            no_sandbox: true,
            overlay: None,
        };
        let mut cfg = agent_code_lib::config::Config::default();
        cfg.security.disable_bypass_permissions = true;
        cfg.sandbox.enabled = true;

        assert!(
            !requested.announces_bypass(&cfg),
            "announced a bypass the lock refused"
        );
        requested.apply(&mut cfg);
        assert!(cfg.sandbox.enabled, "a locked project lost its sandbox");
    }

    /// Without the flag there is nothing to announce, however the
    /// destination is configured.
    #[test]
    fn no_flag_means_no_announcement() {
        let plain = CliPermissionOverride::default();
        let mut cfg = agent_code_lib::config::Config::default();
        cfg.sandbox.enabled = true;
        assert!(!plain.announces_bypass(&cfg));
    }

    /// The message really is emitted when the decision says so — the
    /// predicate would otherwise be a fact about a function nobody
    /// called. Presence, not novelty, so de-duplication cannot make this
    /// depend on test order.
    #[test]
    fn the_announcement_reaches_the_operator() {
        let requested = CliPermissionOverride {
            default_mode: None,
            no_sandbox: true,
            overlay: None,
        };
        let mut cfg = agent_code_lib::config::Config::default();
        cfg.security.disable_bypass_permissions = false;
        cfg.sandbox.enabled = true;

        requested.apply(&mut cfg);

        assert!(
            agent_code_lib::services::warnings::snapshot()
                .iter()
                .any(|w| w.message.contains("sandbox disabled for this project")),
            "the transition was decided but never surfaced"
        );
    }

    /// The complement, and the case that was broken: a `--no-sandbox`
    /// given while the *starting* project locked bypasses must still
    /// apply when the session later resumes into one that permits them.
    ///
    /// Startup used to record the flag only on the branch where the
    /// starting project allowed it, so one locked directory disarmed the
    /// command line for every project visited afterwards — the sandbox
    /// stayed on where the operator had asked for it off, with no second
    /// warning to say so.
    #[test]
    fn no_sandbox_still_applies_after_starting_in_a_locked_project() {
        let _guard = crate::ui::test_locks::env();
        let dir = tempfile::tempdir().expect("tempdir");
        let agent = dir.path().join(".agent");
        std::fs::create_dir_all(&agent).unwrap();
        // The destination permits bypasses and wants the sandbox on;
        // only the start was locked. Written where the loader actually
        // looks — a fixture it never reads leaves `enabled` at its
        // `false` default, and the assertion below passes for the wrong
        // reason.
        std::fs::write(agent.join("settings.toml"), "[sandbox]\nenabled = true\n").unwrap();

        // What startup records for `--no-sandbox` regardless of the
        // directory it happened to launch in.
        let requested = CliPermissionOverride {
            default_mode: None,
            no_sandbox: true,
            overlay: None,
        };

        let cfg = load_project_config(&dir.path().display().to_string(), &requested)
            .expect("settings parse");
        assert!(
            !cfg.sandbox.enabled,
            "--no-sandbox was forgotten because the session started in a locked project"
        );
    }

    /// The preflight must not run the destination's `api_key_helper`: it
    /// may still refuse the resume, and the helper is a shell command
    /// executed on the event-loop thread.
    #[test]
    fn the_preflight_does_not_run_the_destination_key_helper() {
        let _guard = crate::ui::test_locks::env();
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join(".agent");
        std::fs::create_dir_all(&agent).unwrap();
        let marker = dir.path().join("helper-ran");
        std::fs::write(
            agent.join("settings.toml"),
            // A TOML *literal* string and forward slashes: a basic string
            // processes backslash escapes, so a Windows temp path made
            // the file unparseable (`\U...` reads as a unicode escape).
            format!(
                "[api]\napi_key_helper = 'touch {}'\n",
                marker.display().to_string().replace('\\', "/")
            ),
        )
        .unwrap();

        let _ = load_project_config(
            &dir.path().display().to_string(),
            &CliPermissionOverride::default(),
        )
        .expect("settings parse");

        assert!(
            !marker.exists(),
            "the destination's key helper was executed during preflight"
        );
    }

    /// A locked project refuses overrides that loosen it, but must keep
    /// ones that tighten it. Returning early on the lock discarded
    /// `--permission-mode deny` as well, leaving the destination's own
    /// `allow` live — the lock making the session *more* permissive than
    /// the operator asked for.
    #[test]
    fn a_locked_destination_keeps_a_stricter_command_line() {
        use agent_code_lib::config::PermissionMode;

        let _guard = crate::ui::test_locks::env();
        let dir = tempfile::tempdir().unwrap();
        let agent = dir.path().join(".agent");
        std::fs::create_dir_all(&agent).unwrap();
        std::fs::write(
            agent.join("settings.toml"),
            "[permissions]\ndefault_mode = \"allow\"\n\n\
             [security]\ndisable_bypass_permissions = true\n",
        )
        .unwrap();

        let stricter = CliPermissionOverride {
            default_mode: Some(PermissionMode::Deny),
            ..Default::default()
        };
        let cfg = load_project_config(&dir.path().display().to_string(), &stricter)
            .expect("settings parse");

        assert_eq!(
            cfg.permissions.default_mode,
            PermissionMode::Deny,
            "the lock discarded a restrictive command line and left the project's allow"
        );
    }

    /// Two directories in one repository can resolve *different* MCP
    /// configuration, because config discovery takes the nearest
    /// `.agent/settings.toml` rather than the git root. Deciding by root
    /// therefore left the source project's proxies live and callable.
    #[test]
    fn mcp_is_kept_only_when_the_destination_asks_for_the_same_servers() {
        use agent_code_lib::config::McpServerEntry;
        use std::collections::HashMap;

        let entry = |cmd: &str| {
            serde_json::from_value::<McpServerEntry>(serde_json::json!({
                "command": cmd,
                "args": [],
            }))
            .expect("entry")
        };

        let mut a: HashMap<String, McpServerEntry> = HashMap::new();
        a.insert("docs".into(), entry("docs-server"));
        let mut same: HashMap<String, McpServerEntry> = HashMap::new();
        same.insert("docs".into(), entry("docs-server"));
        let mut different: HashMap<String, McpServerEntry> = HashMap::new();
        different.insert("docs".into(), entry("other-server"));

        assert_eq!(
            mcp_fingerprint(&a),
            mcp_fingerprint(&same),
            "identical configuration must compare equal, or a routine resume drops its servers"
        );
        assert_ne!(
            mcp_fingerprint(&a),
            mcp_fingerprint(&different),
            "a different server must compare unequal, or the old project's proxies stay callable"
        );
        assert_ne!(
            mcp_fingerprint(&a),
            mcp_fingerprint(&HashMap::new()),
            "a destination configuring no servers must not keep the source's"
        );
    }

    /// A destination whose policy forbids nothing.
    fn open_policy() -> agent_code_lib::config::SecurityConfig {
        agent_code_lib::config::SecurityConfig::default()
    }

    /// A destination can define exactly the same servers and still forbid
    /// them. Nothing consults these lists when a tool is dispatched, so a
    /// proxy the destination excludes has to lose its connection here or
    /// it stays callable in a project that says it must not be.
    #[test]
    fn a_destination_that_forbids_a_server_drops_its_proxy() {
        use agent_code_lib::config::McpServerEntry;
        use std::collections::HashMap;

        let servers = || {
            let e: McpServerEntry = serde_json::from_value(serde_json::json!({
                "url": "https://example.invalid/mcp",
            }))
            .expect("entry");
            let mut m = HashMap::new();
            m.insert("docs".to_string(), e);
            m
        };

        assert!(
            !mcp_needs_reconnect(&servers(), &servers(), &open_policy()),
            "precondition: an identical remote server is reusable"
        );

        let mut denied = open_policy();
        denied.mcp_server_denylist = vec!["docs".to_string()];
        assert!(
            mcp_needs_reconnect(&servers(), &servers(), &denied),
            "a denied server kept its connection"
        );

        let mut allow_other = open_policy();
        allow_other.mcp_server_allowlist = vec!["something-else".to_string()];
        assert!(
            mcp_needs_reconnect(&servers(), &servers(), &allow_other),
            "a server outside the allowlist kept its connection"
        );
    }

    /// A stdio server is spawned without `current_dir`, so it inherited
    /// the directory the process started in and a bare command resolved
    /// there. Identical config files therefore do *not* mean the
    /// connection is reusable after a move — the subprocess is still
    /// rooted in the project being left.
    #[test]
    fn stdio_servers_always_reconnect_after_a_move() {
        use agent_code_lib::config::McpServerEntry;
        use std::collections::HashMap;

        let stdio = |cmd: &str| {
            let e: McpServerEntry = serde_json::from_value(serde_json::json!({
                "command": cmd, "args": [],
            }))
            .expect("entry");
            let mut m = HashMap::new();
            m.insert("docs".to_string(), e);
            m
        };
        let remote = || {
            let e: McpServerEntry = serde_json::from_value(serde_json::json!({
                "url": "https://example.invalid/mcp",
            }))
            .expect("entry");
            let mut m = HashMap::new();
            m.insert("docs".to_string(), e);
            m
        };

        assert!(
            mcp_needs_reconnect(&stdio("docs-server"), &stdio("docs-server"), &open_policy()),
            "an identical stdio config still points at a subprocess launched elsewhere"
        );
        assert!(
            !mcp_needs_reconnect(&remote(), &remote(), &open_policy()),
            "a networked server does not care which directory we stand in"
        );
        assert!(
            mcp_needs_reconnect(&remote(), &HashMap::new(), &open_policy()),
            "a destination configuring no servers must not inherit these"
        );
    }
    /// An entry's `env` is its own map and serializes in iteration order,
    /// so identical settings could fingerprint differently and disconnect
    /// proxies that were working — a restart to recover, for nothing.
    #[test]
    fn the_mcp_fingerprint_is_stable_across_nested_map_order() {
        use agent_code_lib::config::McpServerEntry;
        use std::collections::HashMap;

        let with_env = |pairs: &[(&str, &str)]| {
            let env: serde_json::Map<String, serde_json::Value> = pairs
                .iter()
                .map(|(k, v)| {
                    (
                        (*k).to_string(),
                        serde_json::Value::String((*v).to_string()),
                    )
                })
                .collect();
            let entry: McpServerEntry = serde_json::from_value(serde_json::json!({
                "command": "docs-server",
                "args": [],
                "env": env,
            }))
            .expect("entry");
            let mut m: HashMap<String, McpServerEntry> = HashMap::new();
            m.insert("docs".into(), entry);
            m
        };

        let forward = with_env(&[("A", "1"), ("B", "2"), ("C", "3"), ("D", "4")]);
        let reverse = with_env(&[("D", "4"), ("C", "3"), ("B", "2"), ("A", "1")]);

        assert_eq!(
            mcp_fingerprint(&forward),
            mcp_fingerprint(&reverse),
            "the same environment written in another order must compare equal"
        );

        let changed = with_env(&[("A", "1"), ("B", "changed"), ("C", "3"), ("D", "4")]);
        assert_ne!(
            mcp_fingerprint(&forward),
            mcp_fingerprint(&changed),
            "a changed environment value must still compare unequal"
        );
    }

    /// A subdirectory can hold an `.agent` that carries no settings — a
    /// skills folder, say. Config loading walks past it to the settings
    /// that actually govern, so the policy scope has to walk past it too:
    /// stopping at the nearest `.agent` directory scoped grants and the
    /// canonical team-memory check to a directory whose policy was never
    /// adopted.
    #[test]
    fn the_policy_root_follows_the_settings_that_govern() {
        let root = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(root.path().join(".agent")).unwrap();
        std::fs::write(
            root.path().join(".agent").join("settings.toml"),
            "[permissions]\ndefault_mode = \"ask\"\n",
        )
        .unwrap();

        // A nearer `.agent` holding no settings at all.
        let sub = root.path().join("subdir");
        std::fs::create_dir_all(sub.join(".agent").join("skills")).unwrap();

        let resolved = policy_root_from_config(&sub).expect("settings govern this directory");

        assert_eq!(
            resolved.canonicalize().unwrap(),
            root.path().canonicalize().unwrap(),
            "the scope stopped at an .agent that defines no policy"
        );
        assert!(
            policy_root_from_config(std::path::Path::new("/")).is_none(),
            "no governing settings should fall back, not invent a root"
        );
    }

    /// Resume project-root resolution must prefer the governing settings
    /// file and fall back to a marker walk — without inventing a second
    /// detector. A deep tree with a marker at the top is the slow case
    /// that used to hang the event loop; here we only assert correctness
    /// of the shared detector path.
    #[test]
    fn resolve_resume_project_root_finds_a_marker_above_a_deep_tree() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("Cargo.toml"), "[package]\nname=\"t\"\n").unwrap();
        let mut deep = root.path().join("a");
        for name in ["b", "c", "d", "e", "f", "g", "h"] {
            deep = deep.join(name);
        }
        std::fs::create_dir_all(&deep).unwrap();

        // No tokio runtime in this unit test: without a handle the
        // fallback is the dir itself. Drive the async detector directly
        // so the marker path is what we assert.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let found = rt.block_on(agent_code_lib::services::session_env::project_root_for(
            &deep,
        ));
        assert_eq!(
            found.canonicalize().unwrap(),
            root.path().canonicalize().unwrap(),
            "marker walk must climb to the Cargo.toml root"
        );

        // Settings still win over markers when both exist.
        std::fs::create_dir_all(root.path().join(".agent")).unwrap();
        std::fs::write(
            root.path().join(".agent").join("settings.toml"),
            "[permissions]\ndefault_mode = \"ask\"\n",
        )
        .unwrap();
        let via_settings = resolve_resume_project_root(&deep);
        assert_eq!(
            via_settings.canonicalize().unwrap(),
            root.path().canonicalize().unwrap(),
        );
    }

    /// `finish_cwd_adoption` must not re-detect the project root. That
    /// detection is filesystem/git work and belongs on the resume
    /// blocking preflight; doing it on the event-loop future freezes
    /// redraw for the walk's duration.
    #[test]
    fn finish_cwd_adoption_does_not_detect_project_root() {
        let src = include_str!("run.rs");
        let production = src
            .split("#[cfg(test)]")
            .next()
            .expect("test module marker");
        // Isolate the finish_cwd_adoption function body.
        let start = production
            .find("fn finish_cwd_adoption(")
            .expect("finish_cwd_adoption missing");
        let body = &production[start..];
        let end = body
            .find("\nfn probe_caps(")
            .or_else(|| body.find("\nfn "))
            .unwrap_or(body.len().min(start + 4000));
        let finish_fn = &body[..end];
        assert!(
            !finish_fn.contains("project_root_for"),
            "finish_cwd_adoption must not call project_root_for — that parks the event loop"
        );
        assert!(
            !finish_fn.contains("resolve_resume_project_root"),
            "finish_cwd_adoption must take a precomputed root, not resolve one"
        );
        assert!(
            production.contains("resolve_resume_project_root(dir)"),
            "resume preflight must resolve the project root off the event loop"
        );
    }
}
