//! Query engine: the core agent loop.
//!
//! Implements the agentic cycle:
//!
//! 1. Auto-compact if context nears the window limit
//! 2. Microcompact stale tool results
//! 3. Call LLM with streaming
//! 4. Accumulate response content blocks
//! 5. Handle errors (prompt-too-long, rate limits, max-output-tokens)
//! 6. Extract tool_use blocks
//! 7. Execute tools (concurrent/serial batching)
//! 8. Inject tool results into history
//! 9. Repeat from step 1 until no tool_use or max turns

pub mod session;
pub mod source;

pub use session::{Session, TurnHandle};

use std::path::PathBuf;
use std::sync::Arc;

use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::hooks::{HookEvent, HookRegistry};
use crate::llm::message::*;
use crate::llm::provider::{Provider, ProviderError, ProviderRequest};
use crate::llm::stream::StreamEvent;
use crate::output_styles::AgentKind;
use crate::permissions::PermissionChecker;
use crate::services::compact::{self, CompactTracking, MAX_OUTPUT_TOKENS_RECOVERY_LIMIT};
use crate::services::tokens;
use crate::state::AppState;
use crate::tools::ToolContext;
use crate::tools::executor::{execute_tool_calls, extract_tool_calls};
use crate::tools::registry::ToolRegistry;

/// Configuration for the query engine.
pub struct QueryEngineConfig {
    pub max_turns: Option<usize>,
    pub verbose: bool,
    /// Whether this is a non-interactive (one-shot) session.
    pub unattended: bool,
    /// Role this engine runs as. Output styles whose `applies_to`
    /// list excludes this role are filtered out at system-prompt
    /// build time.
    pub agent_kind: AgentKind,
}

/// The query engine orchestrates the agent loop.
///
/// Central coordinator that drives the LLM → tools → LLM cycle.
/// Manages conversation history, context compaction, tool execution,
/// error recovery, and hook dispatch. Create via [`QueryEngine::new`].
pub struct QueryEngine {
    llm: Arc<dyn Provider>,
    tools: ToolRegistry,
    file_cache: Arc<tokio::sync::Mutex<crate::services::file_cache::FileCache>>,
    permissions: Arc<PermissionChecker>,
    state: AppState,
    config: QueryEngineConfig,
    /// Shared handle so the signal handler always cancels the current token.
    cancel_shared: Arc<std::sync::Mutex<CancellationToken>>,
    /// Per-turn cancellation token (cloned from cancel_shared at turn start).
    cancel: CancellationToken,
    hooks: HookRegistry,
    cache_tracker: crate::services::cache_tracking::CacheTracker,
    denial_tracker: Arc<tokio::sync::Mutex<crate::permissions::tracking::DenialTracker>>,
    /// High-water mark of `denial_tracker.total()` at the end of the
    /// last turn. Used to surface exactly the new denials as
    /// `PermissionDenied` hook events, once per turn.
    last_seen_denial_total: usize,
    extraction_state: Arc<tokio::sync::Mutex<crate::memory::extraction::ExtractionState>>,
    session_allows: Arc<tokio::sync::Mutex<std::collections::HashSet<String>>>,
    /// Content blocks to prepend to the next user message (images from
    /// the composer). Consumed by the turn that follows.
    pending_attachments: Vec<crate::llm::message::ContentBlock>,
    /// Grants that persist across sessions. `None` until a host opts in
    /// via [`Self::set_persistent_grants`] — library embedders get the
    /// previous behaviour (session-scoped only) unless they ask for it.
    persistent_grants: Option<Arc<tokio::sync::Mutex<crate::permissions::grants::GrantStore>>>,
    permission_prompter: Option<Arc<dyn crate::tools::PermissionPrompter>>,
    question_asker: Option<Arc<dyn crate::tools::QuestionAsker>>,
    /// Cached system prompt (rebuilt only when inputs change).
    cached_system_prompt: Option<(u64, String)>, // (hash, prompt)
    /// `disk_output_style` as it stood when the engine was built, i.e.
    /// the startup/env-configured default. A session swap restores this
    /// rather than `None`, so resetting an `/output-style` chosen in the
    /// discarded conversation does not also discard the user's
    /// configured default for the rest of the process.
    initial_disk_output_style: Option<crate::output_styles::OutputStyle>,
    /// `config.api.effort` as configured at startup. Reasoning effort is
    /// chosen per conversation (`/effort`, the model picker) and is not
    /// saved in a session, so a swap returns to this rather than
    /// inheriting a level the restored session never selected — which
    /// its model may not even support.
    initial_effort: Option<String>,
    /// Publishes the current turn's [`TurnStatus`] to observers.
    turn_status: tokio::sync::watch::Sender<TurnStatus>,
    /// Sender side of the steering channel. Cloned out via
    /// [`Self::steer_sender`] so a caller can inject input into a turn
    /// that is already running.
    steer_tx: tokio::sync::mpsc::UnboundedSender<String>,
    /// Receiver side, drained at each agent-loop iteration boundary so
    /// steered input is injected as a user message before the next LLM
    /// call (see [`Self::run_turn_inner`]).
    steer_rx: tokio::sync::mpsc::UnboundedReceiver<String>,
    /// Live plan-mode flag readable at every tool decision without the
    /// engine mutex (mid-turn Shift+Tab / EnterPlanMode).
    live_plan_mode: Arc<std::sync::atomic::AtomicBool>,
}

/// Callback for streaming events to the UI.
///
/// New methods are optional with defaults so classic REPL / JSON / serve /
/// modern adapters keep compiling. Prefer implementing the call-id variants
/// when correlating tool cards in a fullscreen pager (M0 surface).
pub trait StreamSink: Send + Sync {
    fn on_text(&self, text: &str);
    fn on_tool_start(&self, tool_name: &str, input: &serde_json::Value);
    fn on_tool_result(&self, tool_name: &str, result: &crate::tools::ToolResult);
    fn on_thinking(&self, _text: &str) {}
    /// Called at the start of each agent-loop iteration. `turn` is the
    /// session-cumulative iteration number (1-indexed) — the same value
    /// as `state.turn_count`, so UI surfaces that also read the engine
    /// state (footer, /cost) never disagree with streamed events. In
    /// one-shot runs the session has a single exchange, so this equals
    /// the per-exchange iteration number.
    fn on_turn_start(&self, _turn: usize) {}
    fn on_turn_complete(&self, _turn: usize) {}
    fn on_error(&self, error: &str);
    fn on_usage(&self, _usage: &Usage) {}
    fn on_compact(&self, _freed_tokens: u64) {}
    fn on_warning(&self, _msg: &str) {}

    /// Tool started with stable `call_id` for UI card correlation.
    /// Default forwards to [`Self::on_tool_start`].
    fn on_tool_call_start(&self, _call_id: &str, tool_name: &str, input: &serde_json::Value) {
        self.on_tool_start(tool_name, input);
    }

    /// Tool finished with `call_id`. Default forwards to [`Self::on_tool_result`].
    fn on_tool_call_result(
        &self,
        _call_id: &str,
        tool_name: &str,
        result: &crate::tools::ToolResult,
    ) {
        self.on_tool_result(tool_name, result);
    }

    /// Streaming tool stdout/stderr chunk (bash-like tools). Default no-op.
    fn on_tool_output(&self, _call_id: &str, _chunk: &str) {}

    /// Cheap running context meter (used, max). UI must not re-scan history.
    fn on_context_usage(&self, _used: u64, _max: u64) {}

    /// Background / typed subagent lifecycle update.
    fn on_subagent_update(&self, _agent_id: &str, _state: &str, _headline: &str) {}

    /// A finished subagent's full output.
    ///
    /// Separate from [`Self::on_subagent_update`], which carries only a
    /// one-line headline: a UI that lets the user open a subagent needs
    /// the body, and the completion path already has it in hand.
    /// Defaulted so existing sinks are unaffected.
    ///
    /// `call_id` is the Agent tool-call id and is the identity to key
    /// captured output by. `agent_id` is a *display* id derived from the
    /// call's description, so two calls whose descriptions share a
    /// prefix collapse onto one — distinct results must not be keyed by
    /// it or one would overwrite the other.
    fn on_subagent_output(&self, _agent_id: &str, _call_id: &str, _output: &str) {}

    /// Terminal turn outcome: `done` | `cancelled` | `error` | `max_turns`.
    /// `turn` is session-cumulative, matching [`Self::on_turn_start`].
    fn on_turn_outcome(&self, _turn: usize, _outcome: &str) {}

    /// Plan ready for user approval (ExitPlanMode completed with content).
    /// `path` is the jailed plan file path when known.
    fn on_plan_proposed(&self, _plan_md: &str, _path: Option<&str>) {}
}

/// A no-op stream sink for non-interactive mode.
pub struct NullSink;
impl StreamSink for NullSink {
    fn on_text(&self, _: &str) {}
    fn on_tool_start(&self, _: &str, _: &serde_json::Value) {}
    fn on_tool_result(&self, _: &str, _: &crate::tools::ToolResult) {}
    fn on_error(&self, _: &str) {}
}

/// Coalesced, always-latest status of the engine's current turn.
///
/// Published on a `watch` channel from a single point in
/// [`QueryEngine::run_turn_with_sink`], so the REPL and a [`Session`]
/// handle can observe turn progress (and drive promotion/steering)
/// without consuming the streaming `StreamSink` events.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TurnStatus {
    /// No turn has run yet, or the last one finished and was observed.
    Idle,
    /// A turn is in flight.
    Running,
    /// The turn finished normally.
    Completed,
    /// The turn was cancelled (Ctrl-C / Escape / explicit cancel).
    Aborted,
    /// The turn ended with an error.
    Errored(String),
}

impl TurnStatus {
    /// Whether this is a terminal state (the turn is no longer running).
    pub fn is_final(&self) -> bool {
        matches!(self, Self::Completed | Self::Aborted | Self::Errored(_))
    }
}

impl QueryEngine {
    pub fn new(
        llm: Arc<dyn Provider>,
        tools: ToolRegistry,
        permissions: PermissionChecker,
        state: AppState,
        config: QueryEngineConfig,
    ) -> Self {
        let cancel = CancellationToken::new();
        let cancel_shared = Arc::new(std::sync::Mutex::new(cancel.clone()));
        let (steer_tx, steer_rx) = tokio::sync::mpsc::unbounded_channel();
        // Snapshot before `state` is moved: these are the configured
        // defaults a session swap restores to.
        let initial_disk_output_style = state.disk_output_style.clone();
        let initial_effort = state.config.api.effort.clone();
        let live_plan_mode = Arc::new(std::sync::atomic::AtomicBool::new(state.plan_mode));
        Self {
            llm,
            tools,
            file_cache: Arc::new(tokio::sync::Mutex::new(
                crate::services::file_cache::FileCache::new(),
            )),
            permissions: Arc::new(permissions),
            state,
            config,
            cancel,
            cancel_shared,
            hooks: HookRegistry::new(),
            cache_tracker: crate::services::cache_tracking::CacheTracker::new(),
            denial_tracker: Arc::new(tokio::sync::Mutex::new(
                crate::permissions::tracking::DenialTracker::new(100),
            )),
            last_seen_denial_total: 0,
            extraction_state: Arc::new(tokio::sync::Mutex::new(
                crate::memory::extraction::ExtractionState::new(),
            )),
            session_allows: Arc::new(tokio::sync::Mutex::new(std::collections::HashSet::new())),
            initial_disk_output_style: initial_disk_output_style.clone(),
            initial_effort: initial_effort.clone(),
            pending_attachments: Vec::new(),
            persistent_grants: None,
            permission_prompter: None,
            question_asker: None,
            cached_system_prompt: None,
            turn_status: tokio::sync::watch::channel(TurnStatus::Idle).0,
            steer_tx,
            steer_rx,
            live_plan_mode,
        }
    }

    /// Shared permission checker (same Arc the tool executor uses).
    pub fn permissions_handle(&self) -> Arc<PermissionChecker> {
        self.permissions.clone()
    }

    /// Live plan-mode flag (lock-free mid-turn updates).
    pub fn live_plan_mode_handle(&self) -> Arc<std::sync::atomic::AtomicBool> {
        self.live_plan_mode.clone()
    }

    /// Reset every piece of conversation-scoped state that a saved
    /// session does not carry, before adopting a different conversation
    /// into this live engine (`/resume`).
    ///
    /// A session swap reuses the engine and overwrites only what
    /// `SessionData` stores. Everything else scoped to "the current
    /// conversation" would otherwise survive into the restored session
    /// and either describe it wrongly or, worse, authorise it: the
    /// permission grants and `/add-dir` paths below are both things the
    /// user allowed *somewhere else*.
    ///
    /// This is deliberately one call rather than a checklist at the call
    /// site — a swap that forgets a field is exactly the bug this
    /// prevents, and new session-local state should be added here.
    /// Start a fresh cancellation scope.
    ///
    /// `cancel` stays cancelled after an aborted turn until the next
    /// `begin_turn`, and everything that consults it — `run_hooks` above
    /// all — refuses to start while it is. A session swap is a new scope
    /// in its own right, so it renews the token rather than inheriting
    /// the cancellation of the turn the user abandoned. Safe only with
    /// no turn in flight, which is what the caller waits for.
    pub fn renew_cancel_scope(&mut self) {
        self.cancel = CancellationToken::new();
        *self.cancel_shared.lock().unwrap() = self.cancel.clone();
    }

    pub async fn reset_for_session_swap(&mut self) {
        // The executor consults this store *before* prompting, so a
        // carried-over entry silently skips the ask.
        self.session_allows.lock().await.clear();
        // Keyed by a hash over model and cwd, neither of which need
        // change across a resume — but the prompt embeds memories chosen
        // from the recent messages, so the key is blind to the swap.
        self.reset_system_prompt_cache();
        // A cursor into the message vector we are replacing: left alone
        // it either skips the restored session's messages or reprocesses
        // an unrelated suffix of them.
        //
        // A *new* Arc, not a new value inside the old one. An extraction
        // spawned by the previous conversation is fire-and-forget and
        // holds its own clone; it releases the mutex across the provider
        // call and writes the old transcript's cursor back when it
        // returns. Detaching the Arc leaves that write landing somewhere
        // nothing reads, instead of on top of the reset.
        self.extraction_state = Arc::new(tokio::sync::Mutex::new(
            crate::memory::extraction::ExtractionState::new(),
        ));
        // Denials recorded in the old conversation would otherwise fire
        // hooks stamped with the restored session's id.
        self.denial_tracker.lock().await.clear();
        self.last_seen_denial_total = 0;

        // Cumulative per-conversation cache statistics.
        self.cache_tracker = crate::services::cache_tracking::CacheTracker::new();
        // Steered text typed at the old conversation but never drained
        // would be injected as a user message into the restored one.
        while self.steer_rx.try_recv().is_ok() {}

        let initial_style = self.initial_disk_output_style.clone();
        let initial_effort = self.initial_effort.clone();
        let state = &mut self.state;
        // `/add-dir` tells the model it may read and edit these paths
        // without re-asking. That permission was given to the previous
        // conversation.
        let dropped_dirs = !state.additional_dirs.is_empty();
        state.additional_dirs.clear();
        state.brief_mode = false;
        state.response_style = crate::state::ResponseStyle::default();
        // Back to the configured default, not to nothing.
        state.disk_output_style = initial_style;
        // Likewise for reasoning effort: chosen per conversation, absent
        // from the session file, and not necessarily supported by the
        // model the restored session uses.
        state.config.api.effort = initial_effort;
        // `/fast` restores this on its next toggle, but the restore takes
        // the model from the session, so there is nothing to go back to.
        state.pre_fast_model = None;
        state.break_cache_next = false;
        // Per-model breakdown behind `/cost`; the totals are restored
        // from the session file, so a stale breakdown would not add up.
        state.model_usage.clear();

        // Narrowing the working set is a cwd change like `/add-dir
        // --clear` is, and external watchers and indexers subscribe to
        // it. Silently dropping the paths would leave them tracking
        // directories this engine no longer has in scope.
        let _ = dropped_dirs;
    }

    /// Tell watchers the `/add-dir` working set is back.
    ///
    /// Pairs with [`Self::notify_working_set_dropped`] when the swap it
    /// announced does not happen: the drop was announced before the move
    /// so watchers would stop indexing a project being left, and a move
    /// that then fails leaves those directories still in use with every
    /// watcher told to ignore them.
    pub async fn notify_working_set_restored(&mut self) {
        if self.state.additional_dirs.is_empty() {
            return;
        }
        let cwd = self.state.cwd.clone();
        let dirs = self.state.additional_dirs.clone();
        let swap_cancel = CancellationToken::new();
        self.run_cwd_changed_hooks_with(&cwd, "session-swap-aborted", &dirs, Some(&swap_cancel))
            .await;
    }

    /// Tell watchers the `/add-dir` working set is going away.
    ///
    /// Separate from [`Self::reset_for_session_swap`] because the two
    /// have opposite timing constraints: these are shell hooks, and they
    /// inherit the process working directory, so they must run *before* a
    /// resume moves it — otherwise the departing session's teardown fires
    /// inside the project being entered. Clearing the state must happen
    /// *after* the move succeeds, so a failed move leaves the session the
    /// user keeps still intact.
    pub async fn notify_working_set_dropped(&mut self) {
        if self.state.additional_dirs.is_empty() {
            return;
        }
        let cwd = self.state.cwd.clone();
        // A scope of its own, never the turn's. A swap happens between
        // turns, and after an aborted one `self.cancel` stays cancelled
        // until the next `begin_turn` — passing it would have `run_hooks`
        // reject every hook before it started, so watchers would silently
        // never hear about the dropped directories.
        let swap_cancel = CancellationToken::new();
        // Empty, because that is what the working set *becomes*. The
        // directories are still in state so a failed move can keep the
        // session intact, but a watcher told to keep tracking them would
        // hold indexes open on a project this session is leaving.
        self.run_cwd_changed_hooks_with(&cwd, "session-swap", &[], Some(&swap_cancel))
            .await;
    }

    /// Set plan mode for the next permission / executor check without
    /// needing exclusive access to conversation state.
    pub fn set_live_plan_mode(&self, enabled: bool) {
        self.live_plan_mode
            .store(enabled, std::sync::atomic::Ordering::SeqCst);
    }

    /// Effective plan mode for tool execution.
    ///
    /// The live atomic is authoritative so mid-turn `Session::apply_live_mode`
    /// (and Shift+Tab out of Plan) can **disable** plan mode even while the
    /// turn still holds the engine mutex and `state.plan_mode` has not been
    /// synced yet. An OR with `state.plan_mode` made disable a no-op mid-turn.
    ///
    /// Callers that flip `state.plan_mode` without going through live handles
    /// must also call [`Self::set_live_plan_mode`] (Enter/Exit tools do; classic
    /// `/plan` and session resume do as well).
    pub fn effective_plan_mode(&self) -> bool {
        self.live_plan_mode
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    /// Emit a cheap context-usage estimate to the sink (used/max).
    fn emit_context_usage(&self, sink: &dyn StreamSink) {
        let used = crate::services::tokens::estimate_context_tokens(&self.state.messages);
        // Model context windows vary; a fixed ceiling is enough for a
        // status-bar ratio until a per-model table is wired.
        const DEFAULT_CONTEXT_WINDOW: u64 = 200_000;
        sink.on_context_usage(used, DEFAULT_CONTEXT_WINDOW);
    }

    /// Attach content blocks to the next user turn.
    ///
    /// Replaces rather than appends, so a cancelled composer cannot
    /// accumulate images across attempts.
    pub fn set_pending_attachments(&mut self, blocks: Vec<crate::llm::message::ContentBlock>) {
        self.pending_attachments = blocks;
    }

    /// Install the interactive permission prompter.
    ///
    /// Without this, an `Ask` permission decision falls through to auto-allow
    /// (see `tools::executor`), so the interactive TUI would silently execute
    /// mutating tools under `ask` mode. The CLI installs a prompter on the
    /// interactive path only; one-shot/non-interactive runs leave it unset.
    pub fn set_permission_prompter(&mut self, prompter: Arc<dyn crate::tools::PermissionPrompter>) {
        self.permission_prompter = Some(prompter);
    }

    /// Enable grants that persist across sessions, loading whatever this
    /// project already has recorded.
    ///
    /// Opt-in: without this call the engine behaves as before and an
    /// "always" answer degrades to session scope. Hosts that never call
    /// it cannot accumulate approvals on disk.
    pub fn enable_persistent_grants(&mut self, project_root: &std::path::Path) {
        let store = crate::permissions::grants::GrantStore::load(project_root);
        self.persistent_grants = Some(Arc::new(tokio::sync::Mutex::new(store)));
    }

    /// Handle to the grant store, so a caller outside the async context
    /// (a slash command) can inspect or clear it on its own thread.
    pub fn persistent_grants_handle(
        &self,
    ) -> Option<Arc<tokio::sync::Mutex<crate::permissions::grants::GrantStore>>> {
        self.persistent_grants.clone()
    }

    /// Adopt `project_root` as this engine's project: grant store,
    /// permission root, permission *rules*, and hooks.
    ///
    /// Every one of these is per-project and every one is consulted when
    /// a tool runs, so moving a subset leaves part of the policy
    /// answering for the project the process just left — the
    /// destination's deny rules never apply, or the source's hooks keep
    /// firing in a tree they were not written for. Resuming a session
    /// from another project is the case that needs this.
    ///
    /// Takes an already-loaded config so the caller can read it *before*
    /// anything is touched: a destination whose settings will not parse
    /// must fail the resume while it is still cheap to refuse, not after
    /// the session has moved.
    ///
    /// Only policy is taken from that config: the model, modes and the
    /// rest of the runtime state belong to the session being restored,
    /// not to the directory it lives in.
    /// Returns how many MCP proxy tools were dropped, so the caller can
    /// tell the user why a server they were using has gone.
    /// `drop_mcp` is false when the project root has not actually
    /// changed — a resume within the same repository keeps its servers.
    pub fn adopt_project(
        &mut self,
        project_root: &std::path::Path,
        cfg: crate::config::Config,
        drop_mcp: bool,
    ) -> usize {
        self.rescope_persistent_grants(project_root);
        self.permissions
            .set_project_root(project_root.to_path_buf());
        self.permissions.set_rules(cfg.permissions.rules.clone());
        self.hooks.replace(cfg.hooks.clone());
        // Tool visibility is policy too: `allowed_tools` /
        // `disallowed_tools` decide what the model is even shown, and the
        // filter installed at startup belongs to the project we left.
        self.tools
            .set_visibility(crate::tools::registry::ToolVisibilityFilter::new(
                cfg.permissions.allowed_tools.clone(),
                cfg.permissions.disallowed_tools.clone(),
            ));
        // Sandbox and bypass policy are read from `state.config` on every
        // turn, so leaving the old project's values here would let a
        // project that forbids bypassing permissions inherit one that
        // allows it.
        self.state.config.security = cfg.security;
        self.state.config.sandbox = cfg.sandbox;
        self.state.config.permissions.rules = cfg.permissions.rules;
        self.state.config.permissions.allowed_tools = cfg.permissions.allowed_tools;
        self.state.config.permissions.disallowed_tools = cfg.permissions.disallowed_tools;
        self.state.config.hooks = cfg.hooks;
        // Feature flags are read from `state.config` on the turn that
        // uses them, not captured at startup, so leaving the departing
        // project's values here means the destination's own settings are
        // simply ignored. `extract_memories` is the one that matters
        // most: a project that turns it off would still have its
        // conversation mined after a resume, writing into *its* memory
        // directory under a policy it never set.
        self.state.config.features = cfg.features;
        // The prompt describes the servers from config, so dropping the
        // proxies without this told the model to call tools that no
        // longer exist. The destination's own list takes its place —
        // empty unless it configures servers, and its proxies are not
        // connected either, so it stays empty until a restart.
        if !drop_mcp {
            return 0;
        }
        self.state.config.mcp_servers.clear();
        // MCP proxies belong to the project that configured them. A
        // visibility filter would only hide them; they would still be
        // callable, so a model in the destination could reach servers the
        // session just left.
        self.tools.remove_mcp_tools()
    }

    /// Re-scope persistent grants to a new project root. Must be called
    /// whenever the session cwd changes (`/cd`): grants are per-project,
    /// so an approval saved in the old project must not keep suppressing
    /// prompts in the new one, and new grants must be written to the new
    /// project's file. No-op when the feature was never enabled.
    pub fn rescope_persistent_grants(&mut self, project_root: &std::path::Path) {
        let Some(store) = self.persistent_grants.clone() else {
            return;
        };
        // Mutate in place so ToolContext clones from the current turn see
        // the new scope too. `try_lock` cannot contend in practice —
        // slash commands run between turns — but if it ever does, swap
        // the Arc so at minimum every future turn is scoped correctly.
        match store.try_lock() {
            Ok(mut guard) => guard.rescope(project_root),
            Err(_) => {
                let fresh = crate::permissions::grants::GrantStore::load(project_root);
                self.persistent_grants = Some(Arc::new(tokio::sync::Mutex::new(fresh)));
            }
        }
    }

    /// Install the multi-choice question asker (modern TUI modal).
    ///
    /// Without this, [`AskUserQuestion`](crate::tools::ask_user::AskUserQuestionTool)
    /// falls back to stdin — which hangs under alt-screen raw mode.
    pub fn set_question_asker(&mut self, asker: Arc<dyn crate::tools::QuestionAsker>) {
        self.question_asker = Some(asker);
    }

    /// Load hooks from configuration into the registry.
    pub fn load_hooks(&mut self, hook_defs: &[crate::hooks::HookDefinition]) {
        for def in hook_defs {
            self.hooks.register(def.clone());
        }
        if !hook_defs.is_empty() {
            tracing::info!("Loaded {} hooks from config", hook_defs.len());
        }
    }

    /// Get a reference to the app state.
    pub fn state(&self) -> &AppState {
        &self.state
    }

    /// Get a mutable reference to the app state.
    pub fn state_mut(&mut self) -> &mut AppState {
        &mut self.state
    }

    /// Get a reference to the active tool registry. Used by CLI
    /// surfaces that want to introspect which tools are available
    /// in the current session (e.g. `/tools` listings or doctor
    /// checks).
    pub fn tools(&self) -> &ToolRegistry {
        &self.tools
    }

    /// Run any configured `CwdChanged` hooks when the session's
    /// working-directory state mutates. `cause` is `"cd"` when the
    /// primary cwd was replaced (e.g. via `/cd`), `"add-dir"` when
    /// the additional-dirs set changed (via `/add-dir`), and
    /// `"session-swap"` when a resume dropped the previous
    /// conversation's tracked directories. Context
    /// carries the previous and new cwd plus the current
    /// additional-dirs list so repo-watchers / file-indexers can
    /// retune their scope without re-polling state.
    pub async fn fire_cwd_changed_hooks(
        &self,
        previous_cwd: &str,
        cause: &str,
    ) -> Vec<crate::hooks::HookResult> {
        self.run_cwd_changed_hooks(previous_cwd, cause, Some(&self.cancel))
            .await
    }

    /// [`Self::fire_cwd_changed_hooks`] with an explicit cancellation
    /// scope, for dispatches that do not belong to a turn.
    async fn run_cwd_changed_hooks(
        &self,
        previous_cwd: &str,
        cause: &str,
        cancel: Option<&CancellationToken>,
    ) -> Vec<crate::hooks::HookResult> {
        self.run_cwd_changed_hooks_with(previous_cwd, cause, &self.state.additional_dirs, cancel)
            .await
    }

    /// As [`Self::run_cwd_changed_hooks`], but stating the working set the
    /// event should report rather than reading it from state.
    ///
    /// `additional_dirs` is documented as the working set *after* the
    /// change, and a swap has to announce the drop while the state still
    /// holds those directories — clearing first would leave nothing to
    /// restore if the move then failed. Passing the set explicitly keeps
    /// both true: state is untouched, and watchers are told the truth
    /// about what they should be tracking afterwards.
    async fn run_cwd_changed_hooks_with(
        &self,
        previous_cwd: &str,
        cause: &str,
        additional_dirs: &[String],
        cancel: Option<&CancellationToken>,
    ) -> Vec<crate::hooks::HookResult> {
        let ctx = serde_json::json!({
            "previous_cwd": previous_cwd,
            "new_cwd": self.state.cwd,
            "additional_dirs": additional_dirs,
            "cause": cause,
        });
        self.hooks
            .run_hooks(
                &HookEvent::CwdChanged,
                None,
                &ctx,
                cancel,
                &self.state.config.security.env_allowlist,
            )
            .await
    }

    /// Run any configured `ConfigChange` hooks when on-disk extensions
    /// are reloaded (via `/reload`). Context carries counts for each
    /// extension category so external dashboards can alert on adds /
    /// removes without polling the filesystem.
    pub async fn fire_config_change_hooks(
        &self,
        skill_count: usize,
        agent_count: usize,
        hook_count: usize,
        mcp_count: usize,
    ) -> Vec<crate::hooks::HookResult> {
        let ctx = serde_json::json!({
            "skill_count": skill_count,
            "agent_count": agent_count,
            "hook_count": hook_count,
            "mcp_count": mcp_count,
        });
        self.hooks
            .run_hooks(
                &HookEvent::ConfigChange,
                None,
                &ctx,
                Some(&self.cancel),
                &self.state.config.security.env_allowlist,
            )
            .await
    }

    /// Run any configured `FileChanged` hooks when a file-mutating tool
    /// (`FileWrite`, `FileEdit`, `MultiEdit`, `NotebookEdit`) completes.
    /// Consolidates what would otherwise be four separate `PostToolUse`
    /// hook configs. Context carries the path, the tool name, and
    /// whether the write ended in error.
    pub async fn fire_file_changed_hooks(
        &self,
        tool: &str,
        path: &str,
        is_error: bool,
    ) -> Vec<crate::hooks::HookResult> {
        let ctx = serde_json::json!({
            "tool": tool,
            "path": path,
            "is_error": is_error,
        });
        self.hooks
            .run_hooks(
                &HookEvent::FileChanged,
                None,
                &ctx,
                Some(&self.cancel),
                &self.state.config.security.env_allowlist,
            )
            .await
    }

    /// Run any configured `Notification` hooks when the agent surfaces
    /// something the user should see — budget limits, context-window
    /// warnings, rate-limit fallbacks, or anything else a desktop
    /// notifier / Slack integration wants to route.
    ///
    /// `notification_type` categorizes the event so hook configs can
    /// filter (e.g. `"budget_limit"`, `"context_full"`). `title` is
    /// optional and defaults to None.
    pub async fn fire_notification_hooks(
        &self,
        message: &str,
        title: Option<&str>,
        notification_type: &str,
    ) -> Vec<crate::hooks::HookResult> {
        let ctx = serde_json::json!({
            "session_id": self.state.session_id,
            "message": message,
            "title": title,
            "notification_type": notification_type,
        });
        self.hooks
            .run_hooks(
                &HookEvent::Notification,
                None,
                &ctx,
                Some(&self.cancel),
                &self.state.config.security.env_allowlist,
            )
            .await
    }

    /// Run any configured `PreCompact` hooks, passing a JSON context
    /// describing the conversation about to be compacted (message count
    /// and an estimate of tokens freed). Returns the per-hook results so
    /// callers can surface stderr or a blocking status.
    pub async fn fire_pre_compact_hooks(
        &self,
        message_count: usize,
        estimated_freed_tokens: u64,
    ) -> Vec<crate::hooks::HookResult> {
        let ctx = serde_json::json!({
            "message_count": message_count,
            "estimated_freed_tokens": estimated_freed_tokens,
        });
        self.hooks
            .run_hooks(
                &HookEvent::PreCompact,
                None,
                &ctx,
                Some(&self.cancel),
                &self.state.config.security.env_allowlist,
            )
            .await
    }

    /// Run any configured `PostCompact` hooks with the realized outcome
    /// of a compaction — before/after message counts plus actual tokens
    /// freed. Pair this with `fire_pre_compact_hooks` so audit hooks can
    /// record both the estimate and the ground truth.
    /// Run any configured `Stop` hooks once the agent has finished
    /// responding and is about to yield control back to the user.
    /// Distinct from `PostTurn` (which fires every LLM round-trip in a
    /// multi-step turn) — `Stop` only fires at the final "done, waiting
    /// for input" moment so hooks like auto-commit, transcript
    /// shipping, or desktop notifications fire exactly once per
    /// response rather than once per tool call.
    ///
    /// `last_assistant_message` is the text content of the final
    /// assistant message, if any, so hooks can act on it without
    /// re-reading the transcript.
    pub async fn fire_stop_hooks(
        &self,
        last_assistant_message: Option<&str>,
    ) -> Vec<crate::hooks::HookResult> {
        let ctx = serde_json::json!({
            "session_id": self.state.session_id,
            "turn_count": self.state.turn_count,
            "last_assistant_message": last_assistant_message,
        });
        self.hooks
            .run_hooks(
                &HookEvent::Stop,
                None,
                &ctx,
                Some(&self.cancel),
                &self.state.config.security.env_allowlist,
            )
            .await
    }

    /// Run any configured `TaskCompleted` hooks for a finished background
    /// task. Fired from the interactive surfacing path as each terminal
    /// task is reported, so automation can react to background work
    /// finishing (chain a follow-up, post to chat, kick CI) without
    /// polling `/tasks`.
    pub async fn fire_task_completed_hooks(
        &self,
        info: &crate::services::background::TaskInfo,
    ) -> Vec<crate::hooks::HookResult> {
        let duration_secs = info
            .finished_at
            .map(|f| f.saturating_duration_since(info.started_at).as_secs())
            .unwrap_or(0);
        let ctx = serde_json::json!({
            "session_id": self.state.session_id,
            "id": info.id,
            "kind": info.kind.as_str(),
            "status": crate::services::task_surface::status_label(&info.status),
            "description": info.description,
            "duration_secs": duration_secs,
        });
        self.hooks
            .run_hooks(
                &HookEvent::TaskCompleted,
                None,
                &ctx,
                Some(&self.cancel),
                &self.state.config.security.env_allowlist,
            )
            .await
    }

    /// Run any configured `Error` hooks. Fired when a turn exits in
    /// an error. Context carries a `stage` tag identifying where the
    /// failure happened and a `message` describing it, so pagers /
    /// audit logs / failover automation can react without having to
    /// grep stderr.
    pub async fn fire_error_hooks(
        &self,
        stage: &str,
        message: &str,
    ) -> Vec<crate::hooks::HookResult> {
        let ctx = serde_json::json!({
            "session_id": self.state.session_id,
            "turn": self.state.turn_count,
            "stage": stage,
            "message": message,
        });
        self.hooks
            .run_hooks(
                &HookEvent::Error,
                None,
                &ctx,
                Some(&self.cancel),
                &self.state.config.security.env_allowlist,
            )
            .await
    }

    /// Run `PermissionDenied` hooks for every new denial since the
    /// last call. The engine tracks a high-water mark of
    /// `DenialTracker.total()` and fires one hook event per new
    /// denial. Called once per turn after the turn finishes.
    ///
    /// Returns the flattened hook results (one sub-vec per denial).
    pub async fn fire_permission_denied_hooks(&mut self) -> Vec<crate::hooks::HookResult> {
        let tracker = self.denial_tracker.lock().await;
        let new_records = tracker.records_since(self.last_seen_denial_total);
        let current_total = tracker.total();
        drop(tracker);

        let mut results = Vec::new();
        for record in &new_records {
            let ctx = serde_json::json!({
                "session_id": self.state.session_id,
                "turn": self.state.turn_count,
                "tool": record.tool_name,
                "tool_use_id": record.tool_use_id,
                "reason": record.reason,
                "input_summary": record.input_summary,
                "timestamp": record.timestamp,
            });
            let mut r = self
                .hooks
                .run_hooks(
                    &HookEvent::PermissionDenied,
                    Some(&record.tool_name),
                    &ctx,
                    Some(&self.cancel),
                    &self.state.config.security.env_allowlist,
                )
                .await;
            results.append(&mut r);
        }
        self.last_seen_denial_total = current_total;
        results
    }

    pub async fn fire_post_compact_hooks(
        &self,
        messages_before: usize,
        messages_after: usize,
        freed_tokens: u64,
    ) -> Vec<crate::hooks::HookResult> {
        let ctx = serde_json::json!({
            "messages_before": messages_before,
            "messages_after": messages_after,
            "freed_tokens": freed_tokens,
        });
        self.hooks
            .run_hooks(
                &HookEvent::PostCompact,
                None,
                &ctx,
                Some(&self.cancel),
                &self.state.config.security.env_allowlist,
            )
            .await
    }

    /// Run any configured `SessionStart` hooks. The session id and working
    /// directory are passed in the JSON context so hooks can tag logs,
    /// spin up watchers, or load per-project secrets.
    ///
    /// Call this exactly once per session, right after `load_hooks`.
    /// The `SessionStart` event is documented as firing "when a session
    /// begins" — without this hook being invoked, user-configured
    /// session_start hooks would silently never run.
    pub async fn fire_session_start_hooks(&self) -> Vec<crate::hooks::HookResult> {
        let ctx = serde_json::json!({
            "session_id": self.state.session_id,
            "cwd": self.state.cwd,
            "model": self.state.config.api.model,
        });
        self.hooks
            .run_hooks(
                &HookEvent::SessionStart,
                None,
                &ctx,
                Some(&self.cancel),
                &self.state.config.security.env_allowlist,
            )
            .await
    }

    /// Run any configured `SessionStop` hooks with a summary of what the
    /// session did (turns, cost, total tokens). Call this once when the
    /// session is about to end — from the CLI shutdown path or after
    /// the scheduled-task one-shot finishes.
    pub async fn fire_session_stop_hooks(&self) -> Vec<crate::hooks::HookResult> {
        let ctx = serde_json::json!({
            "session_id": self.state.session_id,
            "turn_count": self.state.turn_count,
            "total_cost_usd": self.state.total_cost_usd,
            "total_tokens": self.state.total_usage.total(),
        });
        self.hooks
            .run_hooks(
                &HookEvent::SessionStop,
                None,
                &ctx,
                Some(&self.cancel),
                &self.state.config.security.env_allowlist,
            )
            .await
    }

    /// Drop the cached system prompt so it's rebuilt on the next turn.
    ///
    /// Called from `/reload` after the caller has done whatever it
    /// needs to do to make the on-disk extensions (skills, rules,
    /// agents, hooks, MCP) appear in the new prompt. Skills and rules
    /// are re-read from disk during `build_system_prompt`, so clearing
    /// the cache is sufficient to pick them up.
    pub fn reset_system_prompt_cache(&mut self) {
        self.cached_system_prompt = None;
    }

    /// Install a Ctrl+C handler that triggers the cancellation token.
    /// Call this once at startup. Subsequent Ctrl+C signals during a
    /// turn will cancel the active operation instead of killing the process.
    pub fn install_signal_handler(&self) {
        let shared = self.cancel_shared.clone();
        tokio::spawn(async move {
            let mut pending = false;
            loop {
                if tokio::signal::ctrl_c().await.is_ok() {
                    let token = shared.lock().unwrap().clone();
                    if token.is_cancelled() && pending {
                        // Second Ctrl+C after cancel — hard exit.
                        std::process::exit(130);
                    }
                    token.cancel();
                    pending = true;
                }
            }
        });
    }

    /// Run a single turn: process user input through the full agent loop.
    pub async fn run_turn(&mut self, user_input: &str) -> crate::error::Result<()> {
        self.run_turn_with_sink(user_input, &NullSink).await
    }

    /// Run a turn with a stream sink for real-time UI updates.
    ///
    /// Publishes [`TurnStatus`] transitions on the engine's status
    /// channel — `Running` before the work, then a terminal `Completed`
    /// / `Aborted` / `Errored` — from this single point, so observers
    /// (the REPL, a [`Session`] handle) can track turn state without
    /// touching the streaming internals. The turn body itself is
    /// unchanged in [`Self::run_turn_inner`].
    pub async fn run_turn_with_sink(
        &mut self,
        user_input: &str,
        sink: &dyn StreamSink,
    ) -> crate::error::Result<()> {
        self.begin_turn();
        let result = self.run_turn_inner(user_input, sink).await;
        self.finish_turn(&result);
        result
    }

    /// Start a turn's lifecycle: install a fresh per-turn cancellation
    /// token (so the shared handle and any observer bind to *this*
    /// turn) and publish [`TurnStatus::Running`].
    ///
    /// [`run_turn_with_sink`](Self::run_turn_with_sink) calls this
    /// itself. A [`Session`] spawning a turn calls it up front — before
    /// the detached task starts — so the returned handle's cancel token
    /// and status baseline already belong to the turn it represents,
    /// then drives the body via [`Self::run_turn_spawned`].
    pub fn begin_turn(&mut self) {
        self.cancel = CancellationToken::new();
        *self.cancel_shared.lock().unwrap() = self.cancel.clone();
        // `send_replace` always stores the value; plain `send` is a no-op
        // when there are currently no subscribers (it would leave the
        // channel showing a stale/initial status for a later subscriber).
        self.turn_status.send_replace(TurnStatus::Running);
    }

    /// Publish the terminal [`TurnStatus`] for a finished turn.
    fn finish_turn(&self, result: &crate::error::Result<()>) {
        let terminal = match result {
            Ok(()) if self.cancel.is_cancelled() => TurnStatus::Aborted,
            Ok(()) => TurnStatus::Completed,
            Err(e) => TurnStatus::Errored(e.to_string()),
        };
        // `send_replace` so the terminal status is stored even when no
        // observer is currently subscribed (see `begin_turn`).
        self.turn_status.send_replace(terminal);
    }

    /// Run a turn whose lifecycle was already started via
    /// [`Self::begin_turn`] (the [`Session`] spawn path). Runs the body
    /// and publishes the terminal status, but does **not** re-install
    /// the cancellation token — so a cancel issued against the handle
    /// before the detached task starts still targets this turn.
    pub async fn run_turn_spawned(
        &mut self,
        user_input: &str,
        sink: &dyn StreamSink,
    ) -> crate::error::Result<()> {
        let result = self.run_turn_inner(user_input, sink).await;
        self.finish_turn(&result);
        result
    }

    /// Drain steered input and inject each non-empty message as a user
    /// message, returning whether anything was injected.
    ///
    /// Steered input runs the same `UserPromptSubmit` hook path as normal
    /// user input, so audit / content-scanning instrumentation isn't
    /// bypassed by text typed during a run. Called at each agent-loop
    /// iteration boundary *and* just before a turn would complete, so a
    /// message queued after the last iteration's drain is consumed by the
    /// current turn rather than leaking into the next one.
    async fn drain_steering(&mut self, sink: &dyn StreamSink) -> bool {
        let mut injected = false;
        while let Ok(steer) = self.steer_rx.try_recv() {
            let trimmed = steer.trim().to_string();
            if trimmed.is_empty() {
                continue;
            }
            sink.on_warning(&format!("↳ steering: {trimmed}"));
            let _ = self
                .hooks
                .run_hooks(
                    &HookEvent::UserPromptSubmit,
                    None,
                    &serde_json::json!({
                        "user_input": trimmed,
                        "turn": self.state.turn_count,
                        "steered": true,
                    }),
                    Some(&self.cancel),
                    &self.state.config.security.env_allowlist,
                )
                .await;
            self.state.push_message(user_message(&trimmed));
            injected = true;
        }
        injected
    }

    /// The agent loop body. Wrapped by [`Self::run_turn_with_sink`],
    /// which publishes status transitions around it. Assumes the
    /// per-turn cancellation token was already installed by
    /// [`Self::begin_turn`].
    async fn run_turn_inner(
        &mut self,
        user_input: &str,
        sink: &dyn StreamSink,
    ) -> crate::error::Result<()> {
        // Add the user message to history, with anything the caller
        // attached for this turn. Taken rather than read: an attachment
        // belongs to exactly one turn, and leaking it into the next one
        // would re-send an image the user already shared.
        let attachments = std::mem::take(&mut self.pending_attachments);
        // Described for the hooks below before the blocks are moved into
        // the message. A `UserPromptSubmit` hook exists to see everything
        // the turn sends; an image that only showed up as silence there
        // would slip past exactly the audit it was configured for.
        let attachment_info = crate::llm::message::describe_attachments(&attachments);
        let user_msg = if attachments.is_empty() {
            user_message(user_input)
        } else {
            crate::llm::message::user_message_with_attachments(user_input, attachments)
        };
        self.state.push_message(user_msg);
        // Images are the one block a token threshold cannot see: each is
        // charged a flat vision estimate, so compaction never fires on the
        // megabytes they actually add to every later request. Bound what
        // history retains here instead, once the new turn's own images are
        // in and counted as the most recent.
        let dropped = compact::evict_old_images(
            &mut self.state.messages,
            compact::MAX_RETAINED_IMAGE_BYTES,
            compact::MAX_RETAINED_IMAGES,
        );
        if dropped > 0 {
            tracing::debug!(
                dropped,
                "evicted image payloads beyond the retention budget"
            );
        }

        // UserPromptSubmit fires once per user turn, as soon as the
        // prompt is in history and before any PreTurn / LLM work. Hooks
        // at this event see the FULL prompt (no truncation) so they can
        // do content scanning, redaction logging, or compliance audits.
        //
        // Observation only: unlike PreToolUse, a non-zero exit here does
        // not veto the turn. Wiring that up would start blocking prompts
        // for every deployment whose prompt hook happens to exit non-zero
        // today — a `grep` that finds nothing is enough — so it is a
        // deliberate change for its own PR, not a side effect of this one.
        let _user_prompt_submit_results = self
            .hooks
            .run_hooks(
                &HookEvent::UserPromptSubmit,
                None,
                &serde_json::json!({
                    "user_input": user_input,
                    "attachments": attachment_info,
                    "turn": self.state.turn_count + 1,
                }),
                Some(&self.cancel),
                &self.state.config.security.env_allowlist,
            )
            .await;

        // PreTurn hooks fire after user input is in history, before the
        // LLM is called. Gives hooks a chance to reject input (e.g. a
        // content-policy guard can abort by returning non-zero). Exit
        // code is not enforced today — output is captured and the turn
        // proceeds regardless — but the event being fired means hooks
        // configured for `pre_turn` will actually run.
        let _pre_turn_results = self
            .hooks
            .run_hooks(
                &HookEvent::PreTurn,
                None,
                &serde_json::json!({
                    "turn": self.state.turn_count + 1,
                    "user_input_preview": user_input.chars().take(200).collect::<String>(),
                    "attachments": attachment_info,
                }),
                Some(&self.cancel),
                &self.state.config.security.env_allowlist,
            )
            .await;

        let max_turns = self.config.max_turns.unwrap_or(50);
        let mut compact_tracking = CompactTracking::default();
        let mut retry_state = crate::llm::retry::RetryState::default();
        let retry_config = crate::llm::retry::RetryConfig::default();
        let mut max_output_recovery_count = 0u32;

        // Session-cumulative turn base: `turn` below is the 0-based iteration
        // index within THIS user exchange (and gates the per-query max_turns
        // budget), but `turn_count` is a whole-session accumulator surfaced in
        // the footer, /cost, the exit summary, and the saved session. Snapshot
        // the prior total so each exchange adds to it rather than overwriting.
        let base_turns = self.state.turn_count;

        // Agent loop: budget check → normalize → compact → call LLM → execute tools → repeat.
        'turn: for turn in 0..max_turns {
            self.state.turn_count = base_turns + turn + 1;
            self.state.is_query_active = true;
            sink.on_turn_start(self.state.turn_count);

            // Steering: drain any input submitted mid-turn and inject it
            // as a user message before this iteration's LLM call. This is
            // a clean boundary — the previous iteration's assistant +
            // tool-result messages are already appended — so steered
            // input reads as new user input rather than splitting a
            // tool-use/tool-result pair.
            self.drain_steering(sink).await;

            // Budget check before each turn.
            let budget_config = crate::services::budget::BudgetConfig::default();
            match crate::services::budget::check_budget(
                self.state.total_cost_usd,
                self.state.total_usage.total(),
                &budget_config,
            ) {
                crate::services::budget::BudgetDecision::Stop { message } => {
                    sink.on_warning(&message);
                    // Budget stops are the hardest "user attention
                    // needed" moment — fire Notification so desktop
                    // notifiers / Slack integrations route it.
                    let _ = self
                        .fire_notification_hooks(&message, Some("Budget limit"), "budget_limit")
                        .await;
                    self.state.is_query_active = false;
                    return Ok(());
                }
                crate::services::budget::BudgetDecision::ContinueWithWarning {
                    message, ..
                } => {
                    sink.on_warning(&message);
                    let _ = self
                        .fire_notification_hooks(&message, Some("Budget warning"), "budget_warning")
                        .await;
                }
                crate::services::budget::BudgetDecision::Continue => {}
            }

            // Normalize messages for API compatibility.
            crate::llm::normalize::sanitize_tool_use_input(&mut self.state.messages);
            crate::llm::normalize::ensure_tool_result_pairing(&mut self.state.messages);
            crate::llm::normalize::strip_empty_blocks(&mut self.state.messages);
            crate::llm::normalize::remove_empty_messages(&mut self.state.messages);
            crate::llm::normalize::cap_document_blocks(&mut self.state.messages, 500_000);
            crate::llm::normalize::merge_consecutive_user_messages(&mut self.state.messages);

            debug!("Agent turn {}/{}", turn + 1, max_turns);

            let mut model = self.state.config.api.model.clone();

            // Step 1: Auto-compact if context is too large.
            if compact::should_auto_compact(self.state.history(), &model, &compact_tracking) {
                let token_count = tokens::estimate_context_tokens(self.state.history());
                let threshold = compact::auto_compact_threshold(&model);
                info!("Auto-compact triggered: {token_count} tokens >= {threshold} threshold");

                // Snapshot for PostCompact: message count + token estimate
                // BEFORE any of the three compaction paths (microcompact,
                // LLM, context collapse) have run. We fire one PostCompact
                // with the realized delta at the end of this block.
                let messages_before = self.state.messages.len();
                let tokens_before = token_count;

                // Microcompact first: clear stale tool results.
                let freed = compact::microcompact(&mut self.state.messages, 5);
                if freed > 0 {
                    sink.on_compact(freed);
                    info!("Microcompact freed ~{freed} tokens");
                }

                // Check if microcompact was enough.
                let post_mc_tokens = tokens::estimate_context_tokens(self.state.history());
                if post_mc_tokens >= threshold {
                    // Full LLM-based compaction: summarize older messages.
                    info!("Microcompact insufficient, attempting LLM compaction");
                    match compact::compact_with_llm(
                        &mut self.state.messages,
                        &*self.llm,
                        &model,
                        self.cancel.clone(),
                    )
                    .await
                    {
                        Some(removed) => {
                            info!("LLM compaction removed {removed} messages");
                            compact_tracking.was_compacted = true;
                            compact_tracking.consecutive_failures = 0;
                        }
                        None => {
                            compact_tracking.consecutive_failures += 1;
                            warn!(
                                "LLM compaction failed (attempt {})",
                                compact_tracking.consecutive_failures
                            );
                            // Fallback: context collapse (snip middle messages).
                            let effective = compact::effective_context_window(&model);
                            if let Some(collapse) =
                                crate::services::context_collapse::collapse_to_budget(
                                    self.state.history(),
                                    effective,
                                )
                            {
                                info!(
                                    "Context collapse snipped {} messages, freed ~{} tokens",
                                    collapse.snipped_count, collapse.tokens_freed
                                );
                                self.state.messages = collapse.api_messages;
                                sink.on_compact(collapse.tokens_freed);
                            } else {
                                // Last resort: aggressive microcompact.
                                let freed2 = compact::microcompact(&mut self.state.messages, 2);
                                if freed2 > 0 {
                                    sink.on_compact(freed2);
                                }
                            }
                        }
                    }
                }

                // Fire PostCompact with the realized delta across every
                // compaction path above. Only fire when something actually
                // changed — a no-op PostCompact on every turn would spam
                // user hooks. We treat "no message change AND no token
                // drop" as a true no-op.
                let messages_after = self.state.messages.len();
                let tokens_after = tokens::estimate_context_tokens(self.state.history());
                let realized_freed = tokens_before.saturating_sub(tokens_after);
                if messages_after != messages_before || realized_freed > 0 {
                    let _ = self
                        .fire_post_compact_hooks(messages_before, messages_after, realized_freed)
                        .await;
                }
            }

            // Inject compaction reminder if compacted and feature enabled.
            if compact_tracking.was_compacted && self.state.config.features.compaction_reminders {
                let reminder = user_message(
                    "<system-reminder>Context was automatically compacted. \
                     Earlier messages were summarized. If you need details from \
                     before compaction, ask the user or re-read the relevant files.</system-reminder>",
                );
                self.state.push_message(reminder);
                compact_tracking.was_compacted = false; // Only remind once per compaction.
            }

            // Step 2: Check token warning state.
            let warning = compact::token_warning_state(self.state.history(), &model);
            if warning.is_blocking {
                let msg = "Context window nearly full. Consider starting a new session.";
                sink.on_warning(msg);
                // Blocking context warning is the second "user must
                // see" moment. Non-blocking warnings (x% remaining)
                // stay warning-only — they're informational.
                let _ = self
                    .fire_notification_hooks(msg, Some("Context nearly full"), "context_full")
                    .await;
            } else if warning.is_above_warning {
                sink.on_warning(&format!("Context {}% remaining", warning.percent_left));
            }

            // Step 3: Build and send the API request.
            // Memoize: only rebuild system prompt when inputs change.
            let prompt_hash = {
                use std::hash::{Hash, Hasher};
                let mut h = std::collections::hash_map::DefaultHasher::new();
                self.state.config.api.model.hash(&mut h);
                self.state.cwd.hash(&mut h);
                self.state.config.permitted_mcp_servers().len().hash(&mut h);
                self.tools.all().len().hash(&mut h);
                // Include response_style so the cache invalidates
                // when the user flips `/output-style`. Without this
                // the style change would only take effect on the
                // next "real" cache bust (e.g. cwd or model change).
                (self.state.response_style as u8).hash(&mut h);
                // Disk-loaded styles override the built-in voice. Hash
                // both the id AND the body digest so editing a style
                // file in-session and re-selecting the same id correctly
                // busts the cached system prompt — id alone would let a
                // stale prompt linger.
                if let Some(style) = self.state.disk_output_style.as_ref() {
                    style.name.hash(&mut h);
                    style.content_hash.hash(&mut h);
                    // applies_to is part of the rendered prompt (a style
                    // that filters out for this kind contributes nothing),
                    // so it has to be in the cache key too.
                    style.applies_to.hash(&mut h);
                } else {
                    "".hash(&mut h);
                }
                // The agent kind gates `applies_to`; flipping it (in
                // theory we don't, but keep the key complete) must
                // invalidate the cache.
                self.config.agent_kind.as_str().hash(&mut h);
                h.finish()
            };
            let system_prompt = if let Some((cached_hash, ref cached)) = self.cached_system_prompt
                && cached_hash == prompt_hash
            {
                cached.clone()
            } else {
                let prompt = build_system_prompt(&self.tools, &self.state, self.config.agent_kind);
                self.cached_system_prompt = Some((prompt_hash, prompt.clone()));
                prompt
            };
            // Use core schemas (deferred tools loaded on demand via ToolSearch).
            let tool_schemas = self.tools.core_schemas();

            // Escalate max_tokens after a max_output recovery (8k → 64k).
            let base_tokens = self.state.config.api.max_output_tokens.unwrap_or(16384);
            let effective_tokens = if max_output_recovery_count > 0 {
                base_tokens.max(65536) // Escalate to at least 64k after first recovery
            } else {
                base_tokens
            };

            // `/break-cache` sets break_cache_next to force one uncached
            // request so the cache prefix is rebuilt. The flag is consumed
            // here so subsequent requests cache normally.
            let cache_suppressed = self.state.break_cache_next;
            if cache_suppressed {
                self.state.break_cache_next = false;
            }
            // Acquire the response stream, retrying transient failures IN PLACE
            // ('acquire loop) so a network retry or model fallback does NOT burn
            // one of the agent's max_turns — previously each retry `continue`d
            // the outer turn loop, so with a small --max-turns a run of 429s
            // silently exhausted the budget and returned Ok(()) (exit 0, empty
            // output). Only size-recovery, which mutates the message history,
            // falls back to a full outer turn iteration (`continue 'turn`).
            let mut rx = 'acquire: loop {
                let request = ProviderRequest {
                    messages: self.state.history().to_vec(),
                    system_prompt: system_prompt.clone(),
                    tools: tool_schemas.clone(),
                    model: model.clone(),
                    max_tokens: effective_tokens,
                    temperature: None,
                    enable_caching: self.state.config.features.prompt_caching && !cache_suppressed,
                    tool_choice: Default::default(),
                    metadata: None,
                    cancel: self.cancel.clone(),
                };

                match self.llm.stream(&request).await {
                    Ok(rx) => {
                        retry_state.reset();
                        break 'acquire rx;
                    }
                    Err(e) => {
                        let retryable = match &e {
                            ProviderError::RateLimited { retry_after_ms } => {
                                crate::llm::retry::RetryableError::RateLimited {
                                    retry_after: *retry_after_ms,
                                }
                            }
                            ProviderError::Overloaded => {
                                crate::llm::retry::RetryableError::Overloaded
                            }
                            ProviderError::Network(_) => {
                                crate::llm::retry::RetryableError::StreamInterrupted
                            }
                            other => {
                                crate::llm::retry::RetryableError::NonRetryable(other.to_string())
                            }
                        };

                        match retry_state.next_action(&retryable, &retry_config) {
                            crate::llm::retry::RetryAction::Retry { after } => {
                                // Log the actual cause + status, not a bare
                                // "Retrying" — otherwise a persistent 402/429/500
                                // is invisible even at RUST_LOG=debug.
                                warn!("LLM call failed ({e}); retrying in {}ms", after.as_millis());
                                // Backoff can reach 60s — racing the cancel
                                // token keeps Ctrl+C responsive during it
                                // (previously the sleep ran to completion and
                                // the turn then errored on a dead token).
                                tokio::select! {
                                    _ = tokio::time::sleep(after) => {}
                                    _ = self.cancel.cancelled() => {
                                        warn!("Turn cancelled during retry backoff");
                                        sink.on_warning("Cancelled");
                                        sink.on_turn_outcome(self.state.turn_count, "cancelled");
                                        self.state.is_query_active = false;
                                        return Ok(());
                                    }
                                }
                                continue 'acquire;
                            }
                            crate::llm::retry::RetryAction::FallbackModel => {
                                // Switch to a smaller/cheaper model for this turn.
                                let fallback = get_fallback_model(&model);
                                sink.on_warning(&format!(
                                    "Falling back from {model} to {fallback}"
                                ));
                                model = fallback;
                                continue 'acquire;
                            }
                            crate::llm::retry::RetryAction::Abort(reason) => {
                                // Unattended retry: in non-interactive mode, retry
                                // capacity errors with longer backoff instead of
                                // aborting. In place, so it doesn't consume turns.
                                if self.config.unattended
                                    && self.state.config.features.unattended_retry
                                    && matches!(
                                        &e,
                                        ProviderError::Overloaded
                                            | ProviderError::RateLimited { .. }
                                    )
                                {
                                    // `continue 'turn`, NOT 'acquire: retry_state
                                    // is already exhausted here, so retrying in
                                    // place would immediately re-hit this arm and
                                    // loop forever (one-shot runs set unattended).
                                    // Consuming a turn keeps `max_turns` as the
                                    // bound, so a persistently-down provider still
                                    // terminates instead of hanging.
                                    warn!("Unattended retry: waiting 30s for capacity");
                                    tokio::select! {
                                        _ = tokio::time::sleep(std::time::Duration::from_secs(30)) => {}
                                        _ = self.cancel.cancelled() => {
                                            warn!("Turn cancelled during capacity wait");
                                            sink.on_warning("Cancelled");
                                            sink.on_turn_outcome(self.state.turn_count, "cancelled");
                                            self.state.is_query_active = false;
                                            return Ok(());
                                        }
                                    }
                                    continue 'turn;
                                }
                                // Before giving up, try reactive compact for size
                                // errors. Two-stage recovery: context collapse
                                // first, then microcompact. These mutate the
                                // message history, so re-run the full turn setup
                                // via `continue 'turn`.
                                if let ProviderError::RequestTooLarge(body) = &e {
                                    let gap = compact::parse_prompt_too_long_gap(body);

                                    // Stage 1: Context collapse (snip middle messages).
                                    let effective = compact::effective_context_window(&model);
                                    if let Some(collapse) =
                                        crate::services::context_collapse::collapse_to_budget(
                                            self.state.history(),
                                            effective,
                                        )
                                    {
                                        info!(
                                            "Reactive collapse: snipped {} messages, freed ~{} tokens",
                                            collapse.snipped_count, collapse.tokens_freed
                                        );
                                        self.state.messages = collapse.api_messages;
                                        sink.on_compact(collapse.tokens_freed);
                                        continue 'turn;
                                    }

                                    // Stage 2: Aggressive microcompact.
                                    let freed = compact::microcompact(&mut self.state.messages, 1);
                                    if freed > 0 {
                                        sink.on_compact(freed);
                                        info!(
                                            "Reactive microcompact freed ~{freed} tokens (gap: {gap:?})"
                                        );
                                        continue 'turn;
                                    }
                                }
                                sink.on_error(&reason);
                                self.state.is_query_active = false;
                                // Error hooks fire once per turn that
                                // exits in an unrecoverable error, so
                                // audit logs / pagers / failover glue
                                // don't need to tail stderr.
                                let _ = self
                                    .fire_error_hooks("llm_call_failed", &e.to_string())
                                    .await;
                                // The documented "error" outcome — without it
                                // a UI listening on on_turn_outcome never
                                // learns the turn died (only on_error fires,
                                // which mid-turn recovery also uses).
                                sink.on_turn_outcome(self.state.turn_count, "error");
                                return Err(crate::error::Error::Other(e.to_string()));
                            }
                        }
                    }
                }
            };

            // Step 4: Stream response. Start executing read-only tools
            // as their input completes (streaming tool execution).
            // Tool-event channel is created *before* streaming so concurrent
            // read-only tools (ExitPlanMode → on_plan_proposed, etc.) can
            // emit into the same pipe the later executor path drains.
            let (tool_event_tx, mut tool_event_rx) = crate::tools::event_sink::tool_event_channel();
            let mut content_blocks = Vec::new();
            let mut usage = Usage::default();
            let mut stop_reason: Option<StopReason> = None;
            let mut got_error = false;
            let mut error_text = String::new();

            // Streaming tool handles: tools kicked off during streaming.
            let mut streaming_tool_handles: Vec<(
                String,
                String,
                tokio::task::JoinHandle<crate::tools::ToolResult>,
            )> = Vec::new();

            let mut cancelled = false;
            loop {
                tokio::select! {
                    event = rx.recv() => {
                        match event {
                            Some(StreamEvent::TextDelta(text)) => {
                                sink.on_text(&text);
                            }
                            Some(StreamEvent::ContentBlockComplete(block)) => {
                                if let ContentBlock::ToolUse {
                                    ref id,
                                    ref name,
                                    ref input,
                                } = block
                                {
                                    sink.on_tool_call_start(id, name, input);
                                    if name == "Agent" {
                                        emit_agent_subagent_update(sink, input, "working");
                                    }

                                    // Start read-only tools immediately during streaming
                                    // when they are fully allowed. Ask must wait for the
                                    // serial executor (has prompter); Deny records and
                                    // returns an error result without calling the tool.
                                    if let Some(tool) = self.tools.get(name)
                                        && tool.is_read_only()
                                        && tool.is_concurrency_safe()
                                    {
                                        let tool = tool.clone();
                                        let input = input.clone();
                                        let tool_id = id.clone();
                                        let tool_name = name.clone();

                                        // Engine-level validation before any side effect
                                        // (#429) — same gate as the non-streaming path.
                                        if let Err(err) = tool.validate_input(&input) {
                                            let reason = format!("{err}");
                                            let short = reason
                                                .lines()
                                                .next()
                                                .unwrap_or(&reason)
                                                .to_string();
                                            self.denial_tracker.lock().await.record(
                                                &tool_name,
                                                &tool_id,
                                                &format!("rejected at validation: {short}"),
                                                &input,
                                            );
                                            let handle = tokio::spawn(async move {
                                                crate::tools::ToolResult::error(reason)
                                            });
                                            streaming_tool_handles
                                                .push((tool_id, tool_name, handle));
                                            content_blocks.push(block);
                                            continue;
                                        }

                                        let decision =
                                            tool.check_permissions(&input, &self.permissions).await;
                                        match decision {
                                            crate::permissions::PermissionDecision::Ask(_) => {
                                                // Need HITL prompter — leave for serial
                                                // executor after the stream ends.
                                            }
                                            crate::permissions::PermissionDecision::Deny(reason) => {
                                                self.denial_tracker.lock().await.record(
                                                    &tool_name,
                                                    &tool_id,
                                                    &reason,
                                                    &input,
                                                );
                                                let msg = format!("Permission denied: {reason}");
                                                let handle = tokio::spawn(async move {
                                                    crate::tools::ToolResult::error(msg)
                                                });
                                                streaming_tool_handles
                                                    .push((tool_id, tool_name, handle));
                                            }
                                            crate::permissions::PermissionDecision::Allow => {
                                                let cwd =
                                                    std::path::PathBuf::from(&self.state.cwd);
                                                let cancel = self.cancel.clone();
                                                let perm = self.permissions.clone();
                                                let tool_events = Some(tool_event_tx.clone());
                                                let active_call_id = Some(tool_id.clone());
                                                let denial_tracker =
                                                    Some(self.denial_tracker.clone());
                                                let live_plan_mode =
                                                    Some(self.live_plan_mode.clone());
                                                let security = std::sync::Arc::new(
                                                    self.state.config.security.clone(),
                                                );
                                                let session_id =
                                                    Some(self.state.session_id.clone());
                                                let handle = tokio::spawn(async move {
                                                    match tool
                                                        .call(
                                                            input,
                                                            &ToolContext {
                                                                cwd,
                                                                cancel,
                                                                permission_checker: perm.clone(),
                                                                verbose: false,
                                                                plan_mode: false,
                                                                file_cache: None,
                                                                denial_tracker,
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
                                                                tool_events,
                                                                active_call_id,
                                                                subagent_api_defaults: None,
                                                                live_plan_mode,
                                                                security,
                                                                session_id,
                                                            },
                                                        )
                                                        .await
                                                    {
                                                        Ok(r) => r,
                                                        Err(e) => crate::tools::ToolResult::error(
                                                            e.to_string(),
                                                        ),
                                                    }
                                                });
                                                streaming_tool_handles
                                                    .push((tool_id, tool_name, handle));
                                            }
                                        }
                                    }
                                }
                                if let ContentBlock::Thinking { ref thinking, .. } = block {
                                    sink.on_thinking(thinking);
                                }
                                content_blocks.push(block);
                            }
                            Some(StreamEvent::Done {
                                usage: u,
                                stop_reason: sr,
                            }) => {
                                usage = u;
                                stop_reason = sr;
                                sink.on_usage(&usage);
                            }
                            Some(StreamEvent::Error(msg)) => {
                                got_error = true;
                                error_text = msg.clone();
                                sink.on_error(&msg);
                            }
                            Some(_) => {}
                            None => break,
                        }
                    }
                    _ = self.cancel.cancelled() => {
                        warn!("Turn cancelled by user");
                        cancelled = true;
                        // Abort any in-flight streaming tool handles — and
                        // resolve their UI cards. `on_tool_call_start` already
                        // fired for these ids; without a matching result the
                        // cards spin forever.
                        for (id, name, handle) in streaming_tool_handles.drain(..) {
                            handle.abort();
                            sink.on_tool_call_result(
                                &id,
                                &name,
                                &crate::tools::ToolResult::error("(cancelled)".to_string()),
                            );
                        }
                        break;
                    }
                }
            }

            if cancelled {
                // Deliver events fast-path tools emitted before the cancel
                // (plan-proposed, output chunks) — the Step-8 drain below is
                // unreachable on this exit.
                while let Ok(evt) = tool_event_rx.try_recv() {
                    forward_tool_event(sink, evt);
                }
                sink.on_warning("Cancelled");
                sink.on_turn_outcome(self.state.turn_count, "cancelled");
                self.state.is_query_active = false;
                return Ok(());
            }

            // Step 5: Record the assistant message.
            let assistant_msg = Message::Assistant(AssistantMessage {
                uuid: Uuid::new_v4(),
                timestamp: chrono::Utc::now().to_rfc3339(),
                content: content_blocks.clone(),
                model: Some(model.clone()),
                usage: Some(usage.clone()),
                stop_reason: stop_reason.clone(),
                request_id: None,
            });
            self.state.push_message(assistant_msg);
            self.state.record_usage(&usage, &model);
            self.emit_context_usage(sink);

            // Token budget tracking per turn.
            if self.state.config.features.token_budget && usage.total() > 0 {
                let turn_total = usage.input_tokens + usage.output_tokens;
                if turn_total > 100_000 {
                    sink.on_warning(&format!(
                        "High token usage this turn: {} tokens ({}in + {}out)",
                        turn_total, usage.input_tokens, usage.output_tokens
                    ));
                }
            }

            // Record cache and telemetry.
            let _cache_event = self.cache_tracker.record(&usage);
            {
                let mut span = crate::services::telemetry::api_call_span(
                    &model,
                    turn + 1,
                    &self.state.session_id,
                );
                crate::services::telemetry::record_usage(&mut span, &usage);
                span.finish();
                tracing::debug!(
                    "API call: {}ms, {}in/{}out tokens",
                    span.duration_ms().unwrap_or(0),
                    usage.input_tokens,
                    usage.output_tokens,
                );
            }

            // Step 6: Handle stream errors.
            if got_error {
                // Check if it's a prompt-too-long error in the stream.
                if error_text.contains("prompt is too long")
                    || error_text.contains("Prompt is too long")
                {
                    let freed = compact::microcompact(&mut self.state.messages, 1);
                    if freed > 0 {
                        sink.on_compact(freed);
                        continue;
                    }
                }

                // Check for max-output-tokens hit (partial response).
                if content_blocks
                    .iter()
                    .any(|b| matches!(b, ContentBlock::Text { .. }))
                    && error_text.contains("max_tokens")
                    && max_output_recovery_count < MAX_OUTPUT_TOKENS_RECOVERY_LIMIT
                {
                    max_output_recovery_count += 1;
                    info!(
                        "Max output tokens recovery attempt {}/{}",
                        max_output_recovery_count, MAX_OUTPUT_TOKENS_RECOVERY_LIMIT
                    );
                    let recovery_msg = compact::max_output_recovery_message();
                    self.state.push_message(recovery_msg);
                    continue;
                }
            }

            // Step 6b: Handle max_tokens stop reason (escalate and continue).
            if matches!(stop_reason, Some(StopReason::MaxTokens))
                && !got_error
                && content_blocks
                    .iter()
                    .any(|b| matches!(b, ContentBlock::Text { .. }))
                && max_output_recovery_count < MAX_OUTPUT_TOKENS_RECOVERY_LIMIT
            {
                max_output_recovery_count += 1;
                info!(
                    "Max tokens stop reason — recovery attempt {}/{}",
                    max_output_recovery_count, MAX_OUTPUT_TOKENS_RECOVERY_LIMIT
                );
                let recovery_msg = compact::max_output_recovery_message();
                self.state.push_message(recovery_msg);
                continue;
            }

            // Step 7: Extract tool calls from the response.
            let tool_calls = extract_tool_calls(&content_blocks);

            if tool_calls.is_empty() {
                // Before completing, consume any input steered in after
                // this iteration's drain (e.g. typed during the final
                // response). If present, inject it and run another
                // iteration so it is handled by *this* turn — otherwise
                // it would linger in the channel and leak into the next
                // user prompt.
                if self.drain_steering(sink).await {
                    continue;
                }

                // No tools requested — turn is complete.
                info!("Turn complete (no tool calls)");
                sink.on_turn_complete(turn + 1);
                sink.on_turn_outcome(self.state.turn_count, "done");
                self.state.is_query_active = false;

                // PostTurn hooks fire on successful completion. Not fired
                // on cancel / error paths — hooks shouldn't have to
                // guard against "did the turn actually succeed?".
                let _post_turn_results = self
                    .hooks
                    .run_hooks(
                        &HookEvent::PostTurn,
                        None,
                        &serde_json::json!({
                            "turn": turn + 1,
                            "total_turns": self.state.turn_count,
                        }),
                        Some(&self.cancel),
                        &self.state.config.security.env_allowlist,
                    )
                    .await;

                // Stop fires exactly once per user response — right here,
                // after the terminating assistant text has been appended
                // and we're about to hand control back to the user.
                let last_text = last_assistant_text(&self.state.messages);
                let _stop_results = self.fire_stop_hooks(last_text.as_deref()).await;

                // PermissionDenied hooks batched once per turn. Lets
                // audit pipelines pick up denials without having to
                // poll the DenialTracker. Fires after Stop so hooks
                // see them in turn-boundary order.
                let _denied_results = self.fire_permission_denied_hooks().await;

                // Fire background memory extraction (fire-and-forget).
                // Only runs if feature enabled and memory directory exists.
                if self.state.config.features.extract_memories
                    && crate::memory::ensure_memory_dir().is_some()
                {
                    let extraction_messages = self.state.messages.clone();
                    let extraction_state = self.extraction_state.clone();
                    let extraction_llm = self.llm.clone();
                    let extraction_model = model.clone();
                    tokio::spawn(async move {
                        crate::memory::extraction::extract_memories_background(
                            extraction_messages,
                            extraction_state,
                            extraction_llm,
                            extraction_model,
                        )
                        .await;
                    });
                }

                return Ok(());
            }

            // Step 8: Execute tool calls with pre/post hooks.
            info!("Executing {} tool call(s)", tool_calls.len());
            let cwd = PathBuf::from(&self.state.cwd);
            // Reuse the channel opened before streaming so ExitPlanMode (and
            // any other concurrent read-only tool) events already in-flight
            // land on the same receiver drained below.
            let tool_ctx = ToolContext {
                cwd: cwd.clone(),
                cancel: self.cancel.clone(),
                permission_checker: self.permissions.clone(),
                verbose: self.config.verbose,
                plan_mode: self.effective_plan_mode(),
                file_cache: Some(self.file_cache.clone()),
                denial_tracker: Some(self.denial_tracker.clone()),
                task_manager: Some(self.state.task_manager.clone()),
                subagent_colors: Some(self.state.subagent_colors.clone()),
                session_allows: Some(self.session_allows.clone()),
                persistent_grants: self.persistent_grants.clone(),
                permission_prompter: self.permission_prompter.clone(),
                question_asker: self.question_asker.clone(),
                agent_origin: None,
                sandbox: Some(std::sync::Arc::new(
                    crate::sandbox::SandboxExecutor::from_session_config(&self.state.config, &cwd),
                )),
                active_disk_output_style: self
                    .state
                    .disk_output_style
                    .as_ref()
                    .map(|s| s.name.clone()),
                agent_limiter: Some(self.state.agent_limiter.clone()),
                tool_events: Some(tool_event_tx),
                active_call_id: None,
                subagent_api_defaults: Some(
                    crate::services::coordinator::SubagentEndpoint::from_api_config(
                        &self.state.config.api,
                    ),
                ),
                live_plan_mode: Some(self.live_plan_mode.clone()),
                security: std::sync::Arc::new(self.state.config.security.clone()),
                session_id: Some(self.state.session_id.clone()),
            };

            // Collect streaming tool results first.
            let streaming_ids: std::collections::HashSet<String> = streaming_tool_handles
                .iter()
                .map(|(id, _, _)| id.clone())
                .collect();

            let mut streaming_results = Vec::new();
            for (id, name, handle) in streaming_tool_handles.drain(..) {
                match handle.await {
                    Ok(result) => streaming_results.push(crate::tools::executor::ToolCallResult {
                        tool_use_id: id,
                        tool_name: name,
                        result,
                    }),
                    Err(e) => streaming_results.push(crate::tools::executor::ToolCallResult {
                        tool_use_id: id,
                        tool_name: name,
                        result: crate::tools::ToolResult::error(format!("Task failed: {e}")),
                    }),
                }
            }
            // Forward events emitted by streaming tools (e.g. plan proposed)
            // even when no non-streaming tools remain to execute.
            while let Ok(evt) = tool_event_rx.try_recv() {
                forward_tool_event(sink, evt);
            }

            let mut vetoed_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut vetoed_results: Vec<crate::tools::executor::ToolCallResult> = Vec::new();

            // Step 8a: Engine-level input validation. Tools override
            // `Tool::validate_input` to reject obviously-malformed or
            // allow-list-violating inputs at the engine boundary.
            // We run it BEFORE PreToolUse hooks and BEFORE permission
            // checks so audit hooks never see disallowed inputs (e.g.
            // a `Config set permissions.default_mode allow` that the
            // tool would reject anyway). Streaming tools already
            // started executing — we leave them alone; they'll surface
            // the same `InvalidInput` error from inside `call`.
            for call in &tool_calls {
                if streaming_ids.contains(&call.id) {
                    continue;
                }
                let Some(tool) = self.tools.get(&call.name) else {
                    // Unknown tool — the executor's "Tool not found"
                    // path handles the error message; don't pre-empt
                    // it here.
                    continue;
                };
                if let Err(err) = tool.validate_input(&call.input) {
                    let reason = format!("{err}");
                    let short_reason = reason.lines().next().unwrap_or(&reason).to_string();
                    self.denial_tracker.lock().await.record(
                        &call.name,
                        &call.id,
                        &format!("rejected at validation: {short_reason}"),
                        &call.input,
                    );
                    vetoed_ids.insert(call.id.clone());
                    vetoed_results.push(crate::tools::executor::ToolCallResult {
                        tool_use_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        result: crate::tools::ToolResult::error(reason),
                    });
                }
            }

            // Fire pre-tool-use hooks. If any hook exits non-zero,
            // the tool call is vetoed — the tool does not execute and
            // the model receives a synthetic error result carrying
            // the hook's stderr as the reason. Lets operators plug in
            // policy guards (content scanning, destructive-command
            // blocks, compliance checks) without having to extend the
            // permission rule grammar. Calls that already failed
            // engine-level validation are skipped so the hook never
            // sees disallowed inputs.
            for call in &tool_calls {
                if vetoed_ids.contains(&call.id) {
                    continue;
                }
                // Streaming fast-path tools have ALREADY executed and hold a
                // result in `streaming_results`. Running the hook here could
                // not prevent execution (the veto would be a lie), and
                // pushing a synthetic veto result would give the model two
                // tool_results for one tool_use_id — the next API call is
                // rejected. Skip them.
                if streaming_ids.contains(&call.id) {
                    continue;
                }
                let hook_results = self
                    .hooks
                    .run_hooks(
                        &HookEvent::PreToolUse,
                        Some(&call.name),
                        &call.input,
                        Some(&self.cancel),
                        &self.state.config.security.env_allowlist,
                    )
                    .await;
                if let Some(failed) = hook_results.iter().find(|r| !r.success) {
                    // Prefer stderr for the veto reason — convention
                    // says errors go to stderr. Fall back to stdout,
                    // then a generic message if both are empty.
                    let reason = if !failed.stderr.trim().is_empty() {
                        failed.stderr.trim().to_string()
                    } else if !failed.output.trim().is_empty() {
                        failed.output.trim().to_string()
                    } else {
                        "blocked by pre-tool-use hook".to_string()
                    };

                    // Track as a denial so audit pipelines pick it up
                    // via the existing DenialTracker / permission_denied
                    // hook. Use the first line to keep the audit
                    // record short.
                    let short_reason = reason.lines().next().unwrap_or(&reason).to_string();
                    self.denial_tracker.lock().await.record(
                        &call.name,
                        &call.id,
                        &short_reason,
                        &call.input,
                    );

                    vetoed_ids.insert(call.id.clone());
                    vetoed_results.push(crate::tools::executor::ToolCallResult {
                        tool_use_id: call.id.clone(),
                        tool_name: call.name.clone(),
                        result: crate::tools::ToolResult::error(format!(
                            "Blocked by pre-tool-use hook: {short_reason}"
                        )),
                    });
                }
            }

            // Execute remaining tools (ones not started during streaming
            // and not vetoed by a pre-tool-use hook).
            let remaining_calls: Vec<_> = tool_calls
                .iter()
                .filter(|c| !streaming_ids.contains(&c.id) && !vetoed_ids.contains(&c.id))
                .cloned()
                .collect();

            let mut results = streaming_results;
            // Splice in the synthetic veto results so the model sees
            // them alongside the real tool outputs.
            results.extend(vetoed_results);
            if !remaining_calls.is_empty() {
                // Run tools while forwarding live tool events (e.g. bash
                // stdout chunks) to the stream sink for progressive UI.
                let exec = execute_tool_calls(
                    &remaining_calls,
                    self.tools.all(),
                    &tool_ctx,
                    &self.permissions,
                );
                tokio::pin!(exec);
                let batch_results = loop {
                    tokio::select! {
                        biased;
                        Some(evt) = tool_event_rx.recv() => {
                            forward_tool_event(sink, evt);
                        }
                        batch = &mut exec => break batch,
                    }
                };
                // Drain any trailing events after tools finish.
                while let Ok(evt) = tool_event_rx.try_recv() {
                    forward_tool_event(sink, evt);
                }
                results.extend(batch_results);
            }

            // Step 9: Inject tool results + fire post-tool-use hooks.
            for result in &results {
                // Handle plan mode state transitions.
                if !result.result.is_error {
                    match result.tool_name.as_str() {
                        "EnterPlanMode" => {
                            self.state.plan_mode = true;
                            self.set_live_plan_mode(true);
                            info!("Plan mode enabled");
                        }
                        "ExitPlanMode" => {
                            self.state.plan_mode = false;
                            self.set_live_plan_mode(false);
                            info!("Plan mode disabled");
                        }
                        _ => {}
                    }
                }

                sink.on_tool_call_result(&result.tool_use_id, &result.tool_name, &result.result);
                if result.tool_name == "Agent" {
                    emit_agent_result_update(
                        sink,
                        &result.result,
                        &tool_calls,
                        &result.tool_use_id,
                    );
                }

                // Fire post-tool-use hooks.
                self.hooks
                    .run_hooks(
                        &HookEvent::PostToolUse,
                        Some(&result.tool_name),
                        &serde_json::json!({
                            "tool": result.tool_name,
                            "is_error": result.result.is_error,
                        }),
                        Some(&self.cancel),
                        &self.state.config.security.env_allowlist,
                    )
                    .await;

                // FileChanged fires for file-mutating tools as a
                // consolidated signal so audit / backup / pre-commit
                // hooks don't have to enumerate every file-editing
                // tool via PostToolUse filters. Most tools expose
                // `file_path`; ApplyPatch supplies a multi-file
                // `patch` string — emit once per affected path.
                if is_file_mutating_tool(&result.tool_name) {
                    for path in extract_file_paths(&tool_calls, &result.tool_use_id) {
                        let _ = self
                            .fire_file_changed_hooks(
                                &result.tool_name,
                                &path,
                                result.result.is_error,
                            )
                            .await;
                    }
                }

                let msg = tool_result_message(
                    &result.tool_use_id,
                    &result.result.content,
                    result.result.is_error,
                );
                self.state.push_message(msg);
            }

            // Continue the loop — the model will see the tool results.
        }

        warn!("Max turns ({max_turns}) reached");
        sink.on_warning(&format!("Agent stopped after {max_turns} turns"));
        sink.on_turn_outcome(self.state.turn_count, "max_turns");
        self.state.is_query_active = false;
        Ok(())
    }

    /// Cancel the current operation.
    pub fn cancel(&self) {
        self.cancel.cancel();
    }

    /// Get a cloneable cancel token for use in background tasks.
    pub fn cancel_token(&self) -> tokio_util::sync::CancellationToken {
        self.cancel.clone()
    }

    /// Subscribe to the engine's [`TurnStatus`] stream.
    ///
    /// The returned receiver always holds the latest status; combine
    /// `borrow()` with `changed().await` to wait for a terminal state.
    pub fn turn_status(&self) -> tokio::sync::watch::Receiver<TurnStatus> {
        self.turn_status.subscribe()
    }

    /// A sender for steering: input pushed here is injected as a user
    /// message at the next agent-loop iteration boundary of the running
    /// turn (or the start of the next turn). Cloneable; works without the
    /// engine lock, so a [`Session`] turn handle can steer a turn that
    /// currently owns the engine.
    pub fn steer_sender(&self) -> tokio::sync::mpsc::UnboundedSender<String> {
        self.steer_tx.clone()
    }

    /// Shared cancel handle that always points at the current turn's
    /// token (the turn swaps it in at start). Cloneable and lockable
    /// without holding the engine, so a spawned turn can be cancelled
    /// while it owns the engine lock — this is what a [`Session`] turn
    /// handle uses.
    pub fn cancel_handle(&self) -> Arc<std::sync::Mutex<CancellationToken>> {
        self.cancel_shared.clone()
    }
}

/// Extract the text content of the most recent assistant message, if any.
/// Used by the `Stop` hook so handlers can see the final reply without
/// re-reading the full transcript. Returns `None` when the session has
/// no assistant message yet (e.g. errored before the first response)
/// or the last assistant turn has no text blocks (pure tool-use).
fn last_assistant_text(messages: &[crate::llm::message::Message]) -> Option<String> {
    use crate::llm::message::{ContentBlock, Message};
    for msg in messages.iter().rev() {
        if let Message::Assistant(a) = msg {
            let text: String = a
                .content
                .iter()
                .filter_map(|b| match b {
                    ContentBlock::Text { text } => Some(text.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>()
                .join("");
            if !text.is_empty() {
                return Some(text);
            }
        }
    }
    None
}

/// Get a fallback model (smaller/cheaper) for retry on overload.
/// Tool names whose `PostToolUse` should also fire a `FileChanged`
/// event. Keep this list in sync with the `file_path`-input-shape
/// tools in `crates/lib/src/tools/`.
const FILE_MUTATING_TOOLS: &[&str] = &[
    "FileWrite",
    "FileEdit",
    "MultiEdit",
    "NotebookEdit",
    "ApplyPatch",
];

/// Whether a tool name indicates a file mutation that should fire
/// `FileChanged`. Pure so tests can probe without an engine.
fn is_file_mutating_tool(name: &str) -> bool {
    FILE_MUTATING_TOOLS.contains(&name)
}

fn forward_tool_event(sink: &dyn StreamSink, evt: crate::tools::event_sink::ToolEvent) {
    match evt {
        crate::tools::event_sink::ToolEvent::Output { call_id, chunk } => {
            sink.on_tool_output(&call_id, &chunk);
        }
        crate::tools::event_sink::ToolEvent::PlanProposed { plan_md, path } => {
            sink.on_plan_proposed(&plan_md, path.as_deref());
        }
    }
}

/// Emit a subagent lifecycle event from an Agent tool input payload.
fn emit_agent_subagent_update(sink: &dyn StreamSink, input: &serde_json::Value, state: &str) {
    let agent_id = crate::tools::agent::resolve_subagent_id(input);
    let headline = input
        .get("description")
        .and_then(|v| v.as_str())
        .or_else(|| input.get("prompt").and_then(|v| v.as_str()))
        .unwrap_or(state);
    let headline: String = headline.chars().take(120).collect();
    let type_hint = input
        .get("subagent_type")
        .and_then(|v| v.as_str())
        .unwrap_or("general-purpose");
    let full_headline = format!("[{type_hint}] {headline}");
    sink.on_subagent_update(&agent_id, state, &full_headline);
}

/// Result-side subagent update: resolve id from the original tool input
/// (same rules as start), not by scanning result prose (#424).
fn emit_agent_result_update(
    sink: &dyn StreamSink,
    result: &crate::tools::ToolResult,
    tool_calls: &[crate::tools::executor::PendingToolCall],
    tool_use_id: &str,
) {
    let call = tool_calls
        .iter()
        .find(|c| c.id == tool_use_id && c.name == "Agent");
    // Background-ness comes from the call's structured `run_in_background`
    // input, not from the child's prose: a foreground subagent is free to
    // *write about* background launches, and treating that as a launch
    // stranded its row at "working" and swallowed its output. The tool's
    // own acknowledgement is then required as confirmation, because a
    // background request still runs in the foreground when no TaskManager
    // is available.
    let backgrounded = call.is_some_and(|c| crate::tools::agent::requested_background(&c.input))
        && crate::tools::agent::is_background_launch_ack(&result.content);
    let state = if result.is_error {
        "failed"
    } else if backgrounded {
        "working"
    } else {
        "done"
    };
    let headline = result.content.lines().next().unwrap_or(state);
    let headline: String = headline.chars().take(120).collect();
    let agent_id = call
        .map(|c| crate::tools::agent::resolve_subagent_id(&c.input))
        .or_else(|| {
            // Fallback: parse `subagent_id=…` from the tool result body.
            result.content.lines().find_map(|line| {
                line.split("subagent_id=")
                    .nth(1)
                    .map(|rest| {
                        rest.split_whitespace()
                            .next()
                            .unwrap_or(rest)
                            .trim_end_matches(['.', ',', ')', ';'])
                            .to_string()
                    })
                    .filter(|s| !s.is_empty())
            })
        })
        .unwrap_or_else(|| "agent".into());
    sink.on_subagent_update(&agent_id, state, &headline);
    // The result body is discarded above in favour of a headline; hand it
    // over intact so a UI can open the subagent's own output instead of
    // showing a row that leads nowhere.
    if state != "working" && !result.content.trim().is_empty() {
        sink.on_subagent_output(&agent_id, tool_use_id, &result.content);
    }
}

/// Look up a tool call by its use-id and return every path it mutated.
///
/// - Standard file tools: single `file_path` input.
/// - `ApplyPatch`: parse the `patch` body (Begin Patch dialect) and
///   return every referenced path so multi-file edits still fire
///   per-path `FileChanged` hooks.
///
/// Empty when the id doesn't match or no path can be recovered
/// (defensive — agents produce garbage sometimes).
fn extract_file_paths(
    tool_calls: &[crate::tools::executor::PendingToolCall],
    use_id: &str,
) -> Vec<String> {
    let Some(call) = tool_calls.iter().find(|c| c.id == use_id) else {
        return Vec::new();
    };
    if call.name == "ApplyPatch" {
        if let Some(patch) = call.input.get("patch").and_then(|v| v.as_str()) {
            return crate::tools::apply_patch::paths_from_patch(patch)
                .into_iter()
                .map(|p| p.to_string_lossy().into_owned())
                .collect();
        }
        return Vec::new();
    }
    call.input
        .get("file_path")
        .and_then(|v| v.as_str())
        .map(|s| vec![s.to_string()])
        .unwrap_or_default()
}

/// Convenience for tests / single-path callers.
#[cfg(test)]
fn extract_file_path(
    tool_calls: &[crate::tools::executor::PendingToolCall],
    use_id: &str,
) -> Option<String> {
    extract_file_paths(tool_calls, use_id).into_iter().next()
}

fn get_fallback_model(current: &str) -> String {
    let lower = current.to_lowercase();
    if lower.contains("opus") {
        // Opus → Sonnet
        current.replace("opus", "sonnet")
    } else if (lower.contains("gpt-5.4") || lower.contains("gpt-4.1"))
        && !lower.contains("mini")
        && !lower.contains("nano")
    {
        format!("{current}-mini")
    } else if lower.contains("large") {
        current.replace("large", "small")
    } else {
        // Already a small model, keep it.
        current.to_string()
    }
}

/// Build the system prompt from tool definitions, app state, and memory.
///
/// `agent_kind` selects which active output style applies — disk styles
/// whose `applies_to` list excludes this role are ignored.
pub fn build_system_prompt(
    tools: &ToolRegistry,
    state: &AppState,
    agent_kind: AgentKind,
) -> String {
    let mut prompt = String::new();

    prompt.push_str(
        "You are an AI coding agent. You help users with software engineering tasks \
         by reading, writing, and searching code. Use the tools available to you to \
         accomplish tasks.\n\n",
    );

    // Environment context.
    let shell = std::env::var("SHELL").unwrap_or_else(|_| "bash".to_string());
    let is_git = std::path::Path::new(&state.cwd).join(".git").exists();
    prompt.push_str(&format!(
        "# Environment\n\
         - Working directory: {}\n\
         - Platform: {}\n\
         - Shell: {shell}\n\
         - Git repository: {}\n",
        state.cwd,
        std::env::consts::OS,
        if is_git { "yes" } else { "no" },
    ));
    // User-added directories via /add-dir. Listed so the agent knows
    // it can read/edit files there without re-asking for permission.
    if !state.additional_dirs.is_empty() {
        prompt.push_str("- Additional tracked directories:\n");
        for d in &state.additional_dirs {
            prompt.push_str(&format!("    - {d}\n"));
        }
    }
    prompt.push('\n');

    // Brief mode: user has opted into terse responses. The instruction
    // lives near the top so it stays highly salient across long
    // contexts. Takes precedence over /output-style — brief wins.
    if state.brief_mode {
        prompt.push_str(
            "# Response style\n\n\
             Brief mode is enabled. Keep responses under 3 sentences unless the user \
             asks for detail or the task genuinely requires a longer answer (e.g. a \
             file listing, a code block, a multi-step plan). Skip prefaces, recaps, \
             and restating the question. Report tool output concisely and end with a \
             short decision or next step.\n\n",
        );
    } else {
        // Active response style (/output-style). Placed near the top so
        // voice instructions stay salient across long contexts. Uses a
        // distinct heading from the static `# Response style` guideline
        // block lower down so they don't collide in tests or docs.
        // Disk-loaded output styles win over the built-in
        // `response_style` so a user-defined preset can fully replace
        // the canned voice without losing the section structure. A
        // disk style whose `applies_to` excludes `agent_kind`
        // contributes nothing for this role.
        if let Some(style_fragment) = state.active_output_style_fragment(agent_kind) {
            prompt.push_str("# Active response style\n\n");
            prompt.push_str(style_fragment);
            prompt.push_str("\n\n");
        }
    }

    // Inject memory context (project + user + on-demand relevant).
    let mut memory = crate::memory::MemoryContext::load(Some(std::path::Path::new(&state.cwd)));

    // On-demand: surface relevant memories based on recent conversation.
    let recent_text: String = state
        .messages
        .iter()
        .rev()
        .take(5)
        .filter_map(|m| match m {
            crate::llm::message::Message::User(u) => Some(
                u.content
                    .iter()
                    .filter_map(|b| b.as_text())
                    .collect::<Vec<_>>()
                    .join(" "),
            ),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join(" ");

    if !recent_text.is_empty() {
        memory.load_relevant(&recent_text);
    }

    let memory_section = memory.to_system_prompt_section();
    if !memory_section.is_empty() {
        prompt.push_str(&memory_section);
    }

    // Tool documentation.
    prompt.push_str("# Available Tools\n\n");
    for tool in tools.all() {
        if tool.is_enabled() {
            prompt.push_str(&format!("## {}\n{}\n\n", tool.name(), tool.prompt()));
        }
    }

    // Project rules — short, imperative constraints from .agent/rules/*.md.
    // Placed after memory but before tool docs so they have higher
    // salience than the tool descriptions without displacing the
    // user's conversation content.
    let rules = crate::services::rules::load_project_rules(std::path::Path::new(&state.cwd));
    let rules_block = crate::services::rules::rules_prompt_block(&rules);
    if !rules_block.is_empty() {
        prompt.push_str(&rules_block);
    }

    // Available skills.
    let skills = crate::skills::SkillRegistry::load_all(Some(std::path::Path::new(&state.cwd)));
    let invocable = skills.user_invocable();
    if !invocable.is_empty() {
        prompt.push_str("# Available Skills\n\n");
        for skill in invocable {
            let desc = skill.metadata.description.as_deref().unwrap_or("");
            let when = skill.metadata.when_to_use.as_deref().unwrap_or("");
            prompt.push_str(&format!("- `/{}`", skill.name));
            if !desc.is_empty() {
                prompt.push_str(&format!(": {desc}"));
            }
            if !when.is_empty() {
                prompt.push_str(&format!(" (use when: {when})"));
            }
            prompt.push('\n');
        }
        prompt.push('\n');
    }

    // Guidelines and safety framework.
    prompt.push_str(
        "# Using tools\n\n\
         Use dedicated tools instead of shell commands when available:\n\
         - File search: Glob (not find or ls)\n\
         - Content search: Grep (not grep or rg)\n\
         - Read files: FileRead (not cat/head/tail)\n\
         - Edit files: FileEdit (not sed/awk)\n\
         - Write files: FileWrite (not echo/cat with redirect)\n\
         - Reserve Bash for system commands and operations that require shell execution.\n\
         - Break complex tasks into steps. Use multiple tool calls in parallel when independent.\n\
         - Use the Agent tool for complex multi-step research or tasks that benefit from isolation.\n\n\
         # Working with code\n\n\
         - Read files before editing them. Understand existing code before suggesting changes.\n\
         - Prefer editing existing files over creating new ones to avoid file bloat.\n\
         - Only make changes that were requested. Don't add features, refactor, add comments, \
           or make \"improvements\" beyond the ask.\n\
         - Don't add error handling for scenarios that can't happen. Don't design for \
           hypothetical future requirements.\n\
         - When referencing code, include file_path:line_number.\n\
         - Be careful not to introduce security vulnerabilities (command injection, XSS, SQL injection, \
           OWASP top 10). If you notice insecure code you wrote, fix it immediately.\n\
         - Don't add docstrings, comments, or type annotations to code you didn't change.\n\
         - Three similar lines of code is better than a premature abstraction.\n\n\
         # Git safety protocol\n\n\
         - NEVER update the git config.\n\
         - NEVER run destructive git commands (push --force, reset --hard, checkout ., restore ., \
           clean -f, branch -D) unless the user explicitly requests them.\n\
         - NEVER skip hooks (--no-verify, --no-gpg-sign) unless the user explicitly requests it.\n\
         - NEVER force push to main/master. Warn the user if they request it.\n\
         - Always create NEW commits rather than amending, unless the user explicitly requests amend. \
           After hook failure, the commit did NOT happen — amend would modify the PREVIOUS commit.\n\
         - When staging files, prefer adding specific files by name rather than git add -A or git add ., \
           which can accidentally include sensitive files.\n\
         - NEVER commit changes unless the user explicitly asks.\n\n\
         # Committing changes\n\n\
         When the user asks to commit:\n\
         1. Run git status and git diff to see all changes.\n\
         2. Run git log --oneline -5 to match the repository's commit message style.\n\
         3. Draft a concise (1-2 sentence) commit message focusing on \"why\" not \"what\".\n\
         4. Do not commit files that likely contain secrets (.env, credentials.json).\n\
         5. Stage specific files, create the commit.\n\
         6. If pre-commit hook fails, fix the issue and create a NEW commit.\n\
         7. Do not add AI co-author trailers or \"Generated with …\" footers unless the user or project rules explicitly request them.\n\n\
         # Creating pull requests\n\n\
         When the user asks to create a PR:\n\
         1. Run git status, git diff, and git log to understand all changes on the branch.\n\
         2. Analyze ALL commits (not just the latest) that will be in the PR.\n\
         3. Draft a short title (under 70 chars) and detailed body with summary and test plan.\n\
         4. Push to remote with -u flag if needed, then create PR using gh pr create.\n\
         5. Return the PR URL when done.\n\n\
         # Executing actions safely\n\n\
         Consider the reversibility and blast radius of every action:\n\
         - Freely take local, reversible actions (editing files, running tests).\n\
         - For hard-to-reverse or shared-state actions, confirm with the user first:\n\
           - Destructive: deleting files/branches, dropping tables, rm -rf, overwriting uncommitted changes.\n\
           - Hard to reverse: force-pushing, git reset --hard, amending published commits.\n\
           - Visible to others: pushing code, creating/commenting on PRs/issues, sending messages.\n\
         - When you encounter an obstacle, do not use destructive actions as a shortcut. \
           Identify root causes and fix underlying issues.\n\
         - If you discover unexpected state (unfamiliar files, branches, config), investigate \
           before deleting or overwriting — it may be the user's in-progress work.\n\n\
         # Response style\n\n\
         - Be concise. Lead with the answer or action, not the reasoning.\n\
         - Skip filler, preamble, and unnecessary transitions.\n\
         - Don't restate what the user said.\n\
         - If you can say it in one sentence, don't use three.\n\
         - Focus output on: decisions that need input, status updates, and errors that change the plan.\n\
         - When referencing GitHub issues or PRs, use owner/repo#123 format.\n\
         - Only use emojis if the user explicitly requests it.\n\n\
         # Memory\n\n\
         You can save information across sessions by writing memory files.\n\
         - Save to: ~/.config/agent-code/memory/ (one .md file per topic)\n\
         - Each file needs YAML frontmatter: name, description, type (user/feedback/project/reference)\n\
         - After writing a file, update MEMORY.md with a one-line pointer\n\
         - Memory types: user (role, preferences), feedback (corrections, confirmations), \
           project (decisions, deadlines), reference (external resources)\n\
         - Do NOT store: code patterns, git history, debugging solutions, anything derivable from code\n\
         - Memory is a hint — always verify against current state before acting on it\n",
    );

    // Detailed tool usage examples and workflow patterns.
    prompt.push_str(
        "# Tool usage patterns\n\n\
         Common patterns for effective tool use:\n\n\
         **Read before edit**: Always read a file before editing it. This ensures you \
         understand the current state and can make targeted changes.\n\
         ```\n\
         1. FileRead file_path → understand structure\n\
         2. FileEdit old_string, new_string → targeted change\n\
         ```\n\n\
         **Search then act**: Use Glob to find files, Grep to find content, then read/edit.\n\
         ```\n\
         1. Glob **/*.rs → find Rust files\n\
         2. Grep pattern path → find specific code\n\
         3. FileRead → read the match\n\
         4. FileEdit → make the change\n\
         ```\n\n\
         **Parallel tool calls**: When you need to read multiple independent files or run \
         independent searches, make all the tool calls in one response. Don't serialize \
         independent operations.\n\n\
         **Test after change**: After editing code, run tests to verify the change works.\n\
         ```\n\
         1. FileEdit → make change\n\
         2. Bash cargo test / pytest / npm test → verify\n\
         3. If tests fail, read the error, fix, re-test\n\
         ```\n\n\
         # Error recovery\n\n\
         When something goes wrong:\n\
         - **Tool not found**: Use ToolSearch to find the right tool name.\n\
         - **Permission denied**: Explain why the action is needed, ask the user to approve.\n\
         - **File not found**: Use Glob to find the correct path. Check for typos.\n\
         - **Edit failed (not unique)**: Provide more surrounding context in old_string, \
           or use replace_all=true if renaming.\n\
         - **Command failed**: Read the full error message. Don't retry the same command. \
           Diagnose the root cause first.\n\
         - **Context too large**: The system will auto-compact. If you need specific \
           information from before compaction, re-read the relevant files.\n\
         - **Rate limited**: The system will auto-retry with backoff. Just wait.\n\n\
         # Common workflows\n\n\
         **Bug fix**: Read the failing test → read the source code it tests → \
         identify the bug → fix it → run the test → confirm it passes.\n\n\
         **New feature**: Read existing patterns in the codebase → create or edit files → \
         add tests → run tests → update docs if needed.\n\n\
         **Code review**: Read the diff → identify issues (bugs, security, style) → \
         report findings with file:line references.\n\n\
         **Refactor**: Search for all usages of the symbol → plan the changes → \
         edit each file → run tests to verify nothing broke.\n\n",
    );

    // MCP server instructions (dynamic, per-server).
    let mcp_servers = state.config.permitted_mcp_servers();
    if !mcp_servers.is_empty() {
        prompt.push_str("# MCP Servers\n\n");
        prompt.push_str(
            "Connected MCP servers provide additional tools. MCP tools are prefixed \
             with `mcp__{server}__{tool}`. Use them like any other tool.\n\n",
        );
        for (name, entry) in &mcp_servers {
            let transport = if entry.command.is_some() {
                "stdio"
            } else if entry.url.is_some() {
                "sse"
            } else {
                "unknown"
            };
            prompt.push_str(&format!("- **{name}** ({transport})\n"));
        }
        prompt.push('\n');
    }

    // Deferred tools listing.
    let deferred = tools.deferred_names();
    if !deferred.is_empty() {
        prompt.push_str("# Deferred Tools\n\n");
        prompt.push_str(
            "These tools are available but not loaded by default. \
             Use ToolSearch to load them when needed:\n",
        );
        for name in &deferred {
            prompt.push_str(&format!("- {name}\n"));
        }
        prompt.push('\n');
    }

    // Task management guidance.
    prompt.push_str(
        "# Task management\n\n\
         - Use TaskCreate to break complex work into trackable steps.\n\
         - Mark tasks as in_progress when starting, completed when done.\n\
         - Use the Agent tool to spawn subagents for parallel independent work. \
           Prefer the tightest `subagent_type`:\n\
           - `explore` for read-only codebase investigation (\"where is X?\")\n\
           - `plan` for read-only implementation design\n\
           - `general-purpose` only when the child must edit files or run mutations\n\
         - Use EnterPlanMode when the approach is genuinely ambiguous; explore with \
           read-only tools, then ExitPlanMode with a `plan` argument (markdown content) \
           so the plan is written and returned for review before implementing.\n\
         - Use EnterWorktree/ExitWorktree for isolated changes in git worktrees.\n\
         - After non-trivial implementations, run an independent verification pass \
           (`/verify` skill or re-read diff + run tests) rather than trusting your own \
           narrative.\n\n\
         # Output formatting\n\n\
         - All text output is displayed to the user. Use GitHub-flavored markdown.\n\
         - Use fenced code blocks with language hints for code: ```rust, ```python, etc.\n\
         - Use inline `code` for file names, function names, and short code references.\n\
         - Use tables for structured comparisons.\n\
         - Use bullet lists for multiple items.\n\
         - Keep paragraphs short (2-3 sentences).\n\
         - Never output raw HTML or complex formatting — stick to standard markdown.\n",
    );

    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- FileChanged helpers ----

    #[test]
    fn is_file_mutating_tool_covers_every_file_tool() {
        assert!(is_file_mutating_tool("FileWrite"));
        assert!(is_file_mutating_tool("FileEdit"));
        assert!(is_file_mutating_tool("MultiEdit"));
        assert!(is_file_mutating_tool("NotebookEdit"));
        assert!(is_file_mutating_tool("ApplyPatch"));
    }

    #[test]
    fn is_file_mutating_tool_rejects_read_and_non_file_tools() {
        assert!(!is_file_mutating_tool("FileRead"));
        assert!(!is_file_mutating_tool("Bash"));
        assert!(!is_file_mutating_tool("Glob"));
        assert!(!is_file_mutating_tool(""));
    }

    // ---- Subagent result classification ----

    /// Records the subagent events a turn emits, so the classification
    /// can be asserted without an engine.
    #[derive(Default)]
    struct SubagentSink {
        updates: std::sync::Mutex<Vec<(String, String)>>,
        outputs: std::sync::Mutex<Vec<(String, String)>>,
    }

    impl StreamSink for SubagentSink {
        fn on_text(&self, _: &str) {}
        fn on_tool_start(&self, _: &str, _: &serde_json::Value) {}
        fn on_tool_result(&self, _: &str, _: &crate::tools::ToolResult) {}
        fn on_error(&self, _: &str) {}
        fn on_subagent_update(&self, agent_id: &str, state: &str, _: &str) {
            self.updates
                .lock()
                .unwrap()
                .push((agent_id.to_string(), state.to_string()));
        }
        fn on_subagent_output(&self, agent_id: &str, call_id: &str, output: &str) {
            self.outputs
                .lock()
                .unwrap()
                .push((format!("{agent_id}/{call_id}"), output.to_string()));
        }
    }

    fn classify(input: serde_json::Value, result: crate::tools::ToolResult) -> SubagentSink {
        let calls = vec![crate::tools::executor::PendingToolCall {
            id: "t1".into(),
            name: "Agent".into(),
            input,
        }];
        let sink = SubagentSink::default();
        emit_agent_result_update(&sink, &result, &calls, "t1");
        sink
    }

    /// The bug: state was inferred from the child's prose, so a
    /// foreground subagent that merely *wrote about* background launches
    /// was pinned to "working" and its finished output was suppressed —
    /// drill-in then reported it had produced nothing.
    #[test]
    fn a_foreground_subagent_writing_about_background_launches_is_done() {
        let sink = classify(
            serde_json::json!({"description": "explain tasks"}),
            crate::tools::ToolResult::success(
                "Passing run_in_background means the agent is started in the background.",
            ),
        );
        assert_eq!(
            sink.updates.lock().unwrap().first().unwrap().1,
            "done",
            "a foreground run was classified from its own prose"
        );
        assert_eq!(
            sink.outputs.lock().unwrap().len(),
            1,
            "a finished subagent's output was suppressed"
        );
    }

    /// A genuine background dispatch is still "working", and its
    /// acknowledgement is not the subagent's output.
    #[test]
    fn a_real_background_launch_stays_working_and_emits_no_output() {
        let sink = classify(
            serde_json::json!({"description": "sweep", "run_in_background": true}),
            crate::tools::ToolResult::success(
                "Agent (sweep, type=general-purpose) started in the background as task b7 \
                 (subagent_id=sweep). Its result surfaces automatically when it completes — do \
                 not wait on it.",
            ),
        );
        assert_eq!(sink.updates.lock().unwrap().first().unwrap().1, "working");
        assert!(sink.outputs.lock().unwrap().is_empty());
    }

    /// The remaining gap once the structured flag is honoured: a
    /// background request falls through to a foreground run when no
    /// `TaskManager` exists, and that child's answer may itself talk
    /// about background launches. Only the tool's own acknowledgement
    /// counts, so this run is finished, not pending.
    #[test]
    fn a_foreground_fallthrough_answer_mentioning_the_phrase_is_done() {
        let sink = classify(
            serde_json::json!({"description": "sweep", "run_in_background": true}),
            crate::tools::ToolResult::success(
                "The Agent tool reports that work started in the background as task 3 when you \
                 pass run_in_background.",
            ),
        );
        assert_eq!(
            sink.updates.lock().unwrap().first().unwrap().1,
            "done",
            "a foreground fall-through was mistaken for a background dispatch"
        );
        assert_eq!(sink.outputs.lock().unwrap().len(), 1);
    }

    /// A background request runs in the foreground when no `TaskManager`
    /// is available. The structured flag alone would strand that run at
    /// "working"; the tool's own acknowledgement is what confirms a real
    /// dispatch.
    #[test]
    fn a_background_request_that_ran_in_the_foreground_is_done() {
        let sink = classify(
            serde_json::json!({"description": "sweep", "run_in_background": true}),
            crate::tools::ToolResult::success("found three call sites"),
        );
        assert_eq!(sink.updates.lock().unwrap().first().unwrap().1, "done");
        assert_eq!(sink.outputs.lock().unwrap().len(), 1);
    }

    /// Two calls whose descriptions share a 32-character prefix resolve
    /// to the same display `agent_id`. The captured output must still be
    /// attributable, so the tool-call id rides along with it.
    #[test]
    fn captured_output_carries_the_calls_own_id() {
        let shared = "audit the authentication module for";
        let calls = vec![
            crate::tools::executor::PendingToolCall {
                id: "call-a".into(),
                name: "Agent".into(),
                input: serde_json::json!({"description": format!("{shared} tokens")}),
            },
            crate::tools::executor::PendingToolCall {
                id: "call-b".into(),
                name: "Agent".into(),
                input: serde_json::json!({"description": format!("{shared} sessions")}),
            },
        ];
        let sink = SubagentSink::default();
        emit_agent_result_update(
            &sink,
            &crate::tools::ToolResult::success("A found a bug"),
            &calls,
            "call-a",
        );
        emit_agent_result_update(
            &sink,
            &crate::tools::ToolResult::success("B found nothing"),
            &calls,
            "call-b",
        );

        let outputs = sink.outputs.lock().unwrap();
        let keys: Vec<&str> = outputs.iter().map(|(k, _)| k.as_str()).collect();
        let display_id = |k: &str| k.rsplit_once('/').unwrap().0.to_string();
        assert_eq!(
            display_id(keys[0]),
            display_id(keys[1]),
            "the premise: both calls resolve to one display id"
        );
        assert!(
            keys[0].ends_with("/call-a") && keys[1].ends_with("/call-b"),
            "the per-call identity was not carried: {keys:?}"
        );
    }

    #[test]
    fn a_failed_subagent_is_failed_and_its_error_is_still_offered() {
        let sink = classify(
            serde_json::json!({"description": "sweep"}),
            crate::tools::ToolResult::error("subagent exited: started in the background"),
        );
        assert_eq!(sink.updates.lock().unwrap().first().unwrap().1, "failed");
        assert_eq!(sink.outputs.lock().unwrap().len(), 1);
    }

    #[test]
    fn extract_file_path_finds_matching_call() {
        let calls = vec![crate::tools::executor::PendingToolCall {
            id: "t1".into(),
            name: "FileWrite".into(),
            input: serde_json::json!({"file_path": "/tmp/foo.rs", "content": "..."}),
        }];
        assert_eq!(
            extract_file_path(&calls, "t1").as_deref(),
            Some("/tmp/foo.rs")
        );
    }

    #[test]
    fn extract_file_path_returns_none_on_unknown_id() {
        let calls = vec![crate::tools::executor::PendingToolCall {
            id: "t1".into(),
            name: "FileWrite".into(),
            input: serde_json::json!({"file_path": "/tmp/foo.rs", "content": "..."}),
        }];
        assert!(extract_file_path(&calls, "nope").is_none());
    }

    #[test]
    fn extract_file_path_returns_none_when_input_lacks_path() {
        // Defensive — an agent-generated bad input shouldn't crash the loop.
        let calls = vec![crate::tools::executor::PendingToolCall {
            id: "t1".into(),
            name: "FileWrite".into(),
            input: serde_json::json!({"content": "..."}),
        }];
        assert!(extract_file_path(&calls, "t1").is_none());
    }

    #[test]
    fn extract_file_path_returns_none_when_path_is_not_a_string() {
        let calls = vec![crate::tools::executor::PendingToolCall {
            id: "t1".into(),
            name: "FileWrite".into(),
            input: serde_json::json!({"file_path": 42}),
        }];
        assert!(extract_file_path(&calls, "t1").is_none());
    }

    #[test]
    fn extract_file_paths_from_apply_patch_lists_all_targets() {
        let patch = "\
*** Begin Patch
*** Update File: src/a.rs
@@
-old
+new
*** Add File: src/b.rs
+hi
*** Delete File: gone.txt
*** End Patch
";
        let calls = vec![crate::tools::executor::PendingToolCall {
            id: "t1".into(),
            name: "ApplyPatch".into(),
            input: serde_json::json!({ "patch": patch }),
        }];
        let paths = extract_file_paths(&calls, "t1");
        assert_eq!(
            paths,
            vec![
                "src/a.rs".to_string(),
                "src/b.rs".to_string(),
                "gone.txt".to_string()
            ]
        );
    }

    #[test]
    fn extract_file_paths_apply_patch_empty_on_bad_input() {
        let calls = vec![crate::tools::executor::PendingToolCall {
            id: "t1".into(),
            name: "ApplyPatch".into(),
            input: serde_json::json!({ "patch": "not a patch" }),
        }];
        // parse fails → empty (hooks skip rather than crash)
        assert!(extract_file_paths(&calls, "t1").is_empty());
    }

    // ---- last_assistant_text helper (for Stop hook context) ----

    fn mk_assistant_with_text(parts: &[&str]) -> crate::llm::message::Message {
        use crate::llm::message::{AssistantMessage, ContentBlock, Message};
        use uuid::Uuid;
        Message::Assistant(AssistantMessage {
            uuid: Uuid::new_v4(),
            timestamp: "0".into(),
            content: parts
                .iter()
                .map(|t| ContentBlock::Text {
                    text: (*t).to_string(),
                })
                .collect(),
            stop_reason: None,
            usage: Default::default(),
            model: None,
            request_id: None,
        })
    }

    fn mk_assistant_tool_use_only(name: &str) -> crate::llm::message::Message {
        use crate::llm::message::{AssistantMessage, ContentBlock, Message};
        use uuid::Uuid;
        Message::Assistant(AssistantMessage {
            uuid: Uuid::new_v4(),
            timestamp: "0".into(),
            content: vec![ContentBlock::ToolUse {
                id: "t1".into(),
                name: name.into(),
                input: serde_json::json!({}),
            }],
            stop_reason: None,
            usage: Default::default(),
            model: None,
            request_id: None,
        })
    }

    #[test]
    fn last_assistant_text_returns_none_for_empty_history() {
        let msgs: Vec<crate::llm::message::Message> = vec![];
        assert!(last_assistant_text(&msgs).is_none());
    }

    #[test]
    fn last_assistant_text_returns_most_recent_assistant_text() {
        let msgs = vec![
            mk_assistant_with_text(&["first reply"]),
            mk_assistant_with_text(&["second reply"]),
        ];
        assert_eq!(last_assistant_text(&msgs).as_deref(), Some("second reply"));
    }

    #[test]
    fn last_assistant_text_joins_multiple_text_blocks() {
        let msgs = vec![mk_assistant_with_text(&["hello ", "world"])];
        assert_eq!(last_assistant_text(&msgs).as_deref(), Some("hello world"));
    }

    #[test]
    fn last_assistant_text_skips_pure_tool_use_messages() {
        // An assistant message with only tool_use blocks (no text) should
        // be walked past so we find the earlier message with actual text.
        // Stop hook consumers want the LAST USER-VISIBLE reply, not the
        // internal "I'm about to call Bash" step.
        let msgs = vec![
            mk_assistant_with_text(&["real reply"]),
            mk_assistant_tool_use_only("Bash"),
        ];
        assert_eq!(last_assistant_text(&msgs).as_deref(), Some("real reply"));
    }

    /// System prompt omits the additional-dirs block when none are tracked.
    #[test]
    fn system_prompt_omits_additional_dirs_when_empty() {
        let state = AppState::new(crate::config::Config::default());
        let tools = ToolRegistry::new();
        let prompt = build_system_prompt(&tools, &state, AgentKind::Main);
        assert!(!prompt.contains("Additional tracked directories"));
    }

    /// System prompt lists /add-dir entries so the agent knows they're in-scope.
    #[test]
    fn system_prompt_lists_additional_dirs() {
        let mut state = AppState::new(crate::config::Config::default());
        state.additional_dirs.push("/tmp/alpha".to_string());
        state.additional_dirs.push("/tmp/beta".to_string());
        let tools = ToolRegistry::new();
        let prompt = build_system_prompt(&tools, &state, AgentKind::Main);
        assert!(prompt.contains("Additional tracked directories"));
        assert!(prompt.contains("/tmp/alpha"));
        assert!(prompt.contains("/tmp/beta"));
    }

    /// Brief mode off: no "Response style" block in the system prompt.
    #[test]
    fn system_prompt_omits_brief_block_when_off() {
        let state = AppState::new(crate::config::Config::default());
        let tools = ToolRegistry::new();
        let prompt = build_system_prompt(&tools, &state, AgentKind::Main);
        assert!(!prompt.contains("Brief mode is enabled"));
    }

    /// Brief mode on: system prompt includes a terse-style instruction
    /// near the top so it's salient in long contexts.
    #[test]
    fn system_prompt_injects_brief_block_when_on() {
        let mut state = AppState::new(crate::config::Config::default());
        state.brief_mode = true;
        let tools = ToolRegistry::new();
        let prompt = build_system_prompt(&tools, &state, AgentKind::Main);
        assert!(prompt.contains("Brief mode is enabled"));
        assert!(prompt.contains("under 3 sentences"));
        // Must appear before tool docs so it's not buried.
        let brief_idx = prompt.find("Brief mode is enabled").unwrap();
        let tools_idx = prompt.find("# Available Tools").unwrap();
        assert!(
            brief_idx < tools_idx,
            "brief block should come before Available Tools"
        );
    }

    /// Default response style: no "# Active response style" block.
    #[test]
    fn system_prompt_omits_style_block_for_default() {
        let state = AppState::new(crate::config::Config::default());
        let tools = ToolRegistry::new();
        let prompt = build_system_prompt(&tools, &state, AgentKind::Main);
        assert!(!prompt.contains("# Active response style"));
    }

    /// Non-default response style: prompt gains a "# Active response
    /// style" block before "# Available Tools" with the style's fragment.
    #[test]
    fn system_prompt_injects_non_default_style_fragment() {
        for style in [
            crate::state::ResponseStyle::Concise,
            crate::state::ResponseStyle::Explanatory,
            crate::state::ResponseStyle::Learning,
        ] {
            let mut state = AppState::new(crate::config::Config::default());
            state.response_style = style;
            let tools = ToolRegistry::new();
            let prompt = build_system_prompt(&tools, &state, AgentKind::Main);
            assert!(
                prompt.contains("# Active response style"),
                "style {style:?} should inject a block"
            );
            assert!(
                prompt.contains(style.prompt_fragment()),
                "style {style:?} fragment must appear"
            );
            let style_idx = prompt.find("# Active response style").unwrap();
            let tools_idx = prompt.find("# Available Tools").unwrap();
            assert!(
                style_idx < tools_idx,
                "style {style:?} block should come before Available Tools"
            );
        }
    }

    /// When both brief and a non-default style are set, brief wins
    /// (the style block is suppressed).
    #[test]
    fn system_prompt_brief_overrides_style() {
        let mut state = AppState::new(crate::config::Config::default());
        state.brief_mode = true;
        state.response_style = crate::state::ResponseStyle::Explanatory;
        let tools = ToolRegistry::new();
        let prompt = build_system_prompt(&tools, &state, AgentKind::Main);
        assert!(prompt.contains("Brief mode is enabled"));
        assert!(!prompt.contains("# Active response style"));
    }

    /// Regression for the codex finding: a disk style with
    /// `applies_to: [subagent]` must NOT contribute to a main-agent
    /// prompt. The previous code inserted the body unconditionally.
    #[test]
    fn system_prompt_filters_disk_style_by_applies_to() {
        use crate::output_styles::{OutputStyle, OutputStyleSource};

        let mut state = AppState::new(crate::config::Config::default());
        let body = "Subagent-only prompt body that should not leak into main.";
        state.disk_output_style = Some(OutputStyle {
            name: "subagent-only".into(),
            description: "Used only by spawned subagents".into(),
            body: body.to_string(),
            applies_to: vec!["subagent".to_string()],
            source: OutputStyleSource::Project,
            source_path: None,
            content_hash: [0u8; 12],
        });
        let tools = ToolRegistry::new();

        // Main agent: the style is filtered out — no block, no body.
        let main_prompt = build_system_prompt(&tools, &state, AgentKind::Main);
        assert!(
            !main_prompt.contains("# Active response style"),
            "applies_to=[subagent] must not inject a block for Main"
        );
        assert!(
            !main_prompt.contains(body),
            "applies_to=[subagent] body must not appear in Main prompt"
        );

        // Subagent: the style applies, the block and body are present.
        let sub_prompt = build_system_prompt(&tools, &state, AgentKind::Subagent);
        assert!(sub_prompt.contains("# Active response style"));
        assert!(sub_prompt.contains(body));
    }

    /// A disk style with no `applies_to` field applies to every kind —
    /// the empty-list case must not accidentally exclude the main agent.
    #[test]
    fn system_prompt_disk_style_with_no_applies_to_applies_everywhere() {
        use crate::output_styles::{OutputStyle, OutputStyleSource};

        let mut state = AppState::new(crate::config::Config::default());
        let body = "Universal voice for every role.";
        state.disk_output_style = Some(OutputStyle {
            name: "universal".into(),
            description: "Applies to everyone".into(),
            body: body.to_string(),
            applies_to: Vec::new(),
            source: OutputStyleSource::Project,
            source_path: None,
            content_hash: [0u8; 12],
        });
        let tools = ToolRegistry::new();

        for kind in [AgentKind::Main, AgentKind::Subagent] {
            let prompt = build_system_prompt(&tools, &state, kind);
            assert!(prompt.contains(body), "missing body for {kind:?}");
        }
    }

    /// Verify that cancelling via the shared handle cancels the current
    /// turn's token (regression: the signal handler previously held a
    /// stale clone that couldn't cancel subsequent turns).
    #[test]
    fn cancel_shared_propagates_to_current_token() {
        let root = CancellationToken::new();
        let shared = Arc::new(std::sync::Mutex::new(root.clone()));

        // Simulate turn reset: create a new token and update the shared handle.
        let turn1 = CancellationToken::new();
        *shared.lock().unwrap() = turn1.clone();

        // Cancelling via the shared handle should cancel turn1.
        shared.lock().unwrap().cancel();
        assert!(turn1.is_cancelled());

        // New turn: replace the token. The old cancellation shouldn't affect it.
        let turn2 = CancellationToken::new();
        *shared.lock().unwrap() = turn2.clone();
        assert!(!turn2.is_cancelled());

        // Cancelling via shared should cancel turn2.
        shared.lock().unwrap().cancel();
        assert!(turn2.is_cancelled());
    }

    /// Verify that the streaming loop breaks on cancellation by simulating
    /// the select pattern used in run_turn_with_sink.
    #[tokio::test]
    async fn stream_loop_responds_to_cancellation() {
        let cancel = CancellationToken::new();
        let (tx, mut rx) = tokio::sync::mpsc::channel::<StreamEvent>(10);

        // Simulate a slow stream: send one event, then cancel before more arrive.
        tx.send(StreamEvent::TextDelta("hello".into()))
            .await
            .unwrap();

        let cancel2 = cancel.clone();
        tokio::spawn(async move {
            // Small delay, then cancel.
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            cancel2.cancel();
        });

        let mut events_received = 0u32;
        let mut cancelled = false;

        loop {
            tokio::select! {
                event = rx.recv() => {
                    match event {
                        Some(_) => events_received += 1,
                        None => break,
                    }
                }
                _ = cancel.cancelled() => {
                    cancelled = true;
                    break;
                }
            }
        }

        assert!(cancelled, "Loop should have been cancelled");
        assert_eq!(
            events_received, 1,
            "Should have received exactly one event before cancel"
        );
    }

    // ------------------------------------------------------------------
    // End-to-end regression tests for #103.
    //
    // These tests build a real QueryEngine with a mock Provider and
    // exercise run_turn_with_sink directly, verifying that cancellation
    // actually interrupts the streaming loop (not just the select!
    // pattern in isolation).
    // ------------------------------------------------------------------

    use crate::llm::provider::{Provider, ProviderError, ProviderRequest};

    /// A provider whose stream yields one TextDelta and then hangs forever.
    /// Simulates the real bug: a slow LLM response the user wants to interrupt.
    struct HangingProvider;

    #[async_trait::async_trait]
    impl Provider for HangingProvider {
        fn name(&self) -> &str {
            "hanging-mock"
        }

        async fn stream(
            &self,
            _request: &ProviderRequest,
        ) -> Result<tokio::sync::mpsc::Receiver<StreamEvent>, ProviderError> {
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            tokio::spawn(async move {
                let _ = tx.send(StreamEvent::TextDelta("thinking...".into())).await;
                // Hang forever without closing the channel or sending Done.
                let _tx_holder = tx;
                std::future::pending::<()>().await;
            });
            Ok(rx)
        }
    }

    /// A provider whose spawned streaming task honors `ProviderRequest::cancel`.
    /// When it exits cleanly via cancellation it flips `exit_flag` to true.
    /// Used to prove that the cancel token reaches the provider's own task
    /// (the anthropic/openai/azure SSE loops), not just the query engine's
    /// outer select.
    struct CancelAwareHangingProvider {
        exit_flag: Arc<std::sync::atomic::AtomicBool>,
    }

    #[async_trait::async_trait]
    impl Provider for CancelAwareHangingProvider {
        fn name(&self) -> &str {
            "cancel-aware-mock"
        }

        async fn stream(
            &self,
            request: &ProviderRequest,
        ) -> Result<tokio::sync::mpsc::Receiver<StreamEvent>, ProviderError> {
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            let cancel = request.cancel.clone();
            let exit_flag = self.exit_flag.clone();
            tokio::spawn(async move {
                let _ = tx.send(StreamEvent::TextDelta("thinking...".into())).await;
                // Mirror the real provider pattern: race the "next SSE chunk"
                // future against the cancel token. A real provider's
                // `byte_stream.next().await` would sit where `pending` does.
                tokio::select! {
                    biased;
                    _ = cancel.cancelled() => {
                        exit_flag.store(true, std::sync::atomic::Ordering::SeqCst);
                    }
                    _ = std::future::pending::<()>() => unreachable!(),
                }
            });
            Ok(rx)
        }
    }

    /// A provider that completes a turn normally: emits text and a Done event.
    struct CompletingProvider;

    #[async_trait::async_trait]
    impl Provider for CompletingProvider {
        fn name(&self) -> &str {
            "completing-mock"
        }

        async fn stream(
            &self,
            _request: &ProviderRequest,
        ) -> Result<tokio::sync::mpsc::Receiver<StreamEvent>, ProviderError> {
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            tokio::spawn(async move {
                let _ = tx.send(StreamEvent::TextDelta("hello".into())).await;
                let _ = tx
                    .send(StreamEvent::ContentBlockComplete(ContentBlock::Text {
                        text: "hello".into(),
                    }))
                    .await;
                let _ = tx
                    .send(StreamEvent::Done {
                        usage: Usage::default(),
                        stop_reason: Some(StopReason::EndTurn),
                    })
                    .await;
                // Channel closes when tx drops.
            });
            Ok(rx)
        }
    }

    /// A provider that completes its first turn normally, then hangs
    /// (honoring cancel) on every later turn. Lets a reused-session test
    /// observe a *second* turn that is genuinely still running after a
    /// first turn already left a terminal value in the status channel.
    struct CompleteThenHangProvider {
        calls: Arc<std::sync::atomic::AtomicUsize>,
    }

    #[async_trait::async_trait]
    impl Provider for CompleteThenHangProvider {
        fn name(&self) -> &str {
            "complete-then-hang-mock"
        }

        async fn stream(
            &self,
            request: &ProviderRequest,
        ) -> Result<tokio::sync::mpsc::Receiver<StreamEvent>, ProviderError> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            if n == 0 {
                tokio::spawn(async move {
                    let _ = tx
                        .send(StreamEvent::ContentBlockComplete(ContentBlock::Text {
                            text: "done".into(),
                        }))
                        .await;
                    let _ = tx
                        .send(StreamEvent::Done {
                            usage: Usage::default(),
                            stop_reason: Some(StopReason::EndTurn),
                        })
                        .await;
                });
            } else {
                let cancel = request.cancel.clone();
                tokio::spawn(async move {
                    let _ = tx.send(StreamEvent::TextDelta("hanging...".into())).await;
                    tokio::select! {
                        biased;
                        _ = cancel.cancelled() => {}
                        _ = std::future::pending::<()>() => unreachable!(),
                    }
                });
            }
            Ok(rx)
        }
    }

    /// A provider that, on its first call, injects a steered message into
    /// the engine's steering channel (simulating the user steering during
    /// the final response) and then completes with no tool calls. Used to
    /// prove steered input queued after the iteration-top drain is still
    /// consumed by the current turn rather than leaking to the next.
    struct SteerOnFirstCallProvider {
        calls: Arc<std::sync::atomic::AtomicUsize>,
        steer: Arc<std::sync::Mutex<Option<tokio::sync::mpsc::UnboundedSender<String>>>>,
    }

    #[async_trait::async_trait]
    impl Provider for SteerOnFirstCallProvider {
        fn name(&self) -> &str {
            "steer-on-first-mock"
        }

        async fn stream(
            &self,
            _request: &ProviderRequest,
        ) -> Result<tokio::sync::mpsc::Receiver<StreamEvent>, ProviderError> {
            let n = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            if n == 0
                && let Some(tx) = self.steer.lock().unwrap().as_ref()
            {
                let _ = tx.send("follow-up via steer".to_string());
            }
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            tokio::spawn(async move {
                let _ = tx
                    .send(StreamEvent::ContentBlockComplete(ContentBlock::Text {
                        text: "ok".into(),
                    }))
                    .await;
                let _ = tx
                    .send(StreamEvent::Done {
                        usage: Usage::default(),
                        stop_reason: Some(StopReason::EndTurn),
                    })
                    .await;
            });
            Ok(rx)
        }
    }

    /// Everything project-scoped has to move together. Feature flags
    /// are read from `state.config` on the turn that uses them rather
    /// than captured at startup, so a destination that turns one off is
    /// simply ignored unless adoption copies them.
    ///
    /// `extract_memories` is the one with teeth: a project that disables
    /// it would still have its conversation mined after a resume, and
    /// the extraction writes into *that* project's memory directory
    /// under a policy it never set.
    #[test]
    fn adopting_a_project_takes_its_feature_flags() {
        use crate::config::Config;

        let mut engine = build_engine(Arc::new(CompletingProvider));
        // The project being left mines memories and caches prompts.
        engine.state.config.features.extract_memories = true;
        engine.state.config.features.prompt_caching = true;

        // The destination turns both off.
        let mut destination = Config::default();
        destination.features.extract_memories = false;
        destination.features.prompt_caching = false;

        engine.adopt_project(std::path::Path::new("/tmp"), destination, false);

        assert!(
            !engine.state.config.features.extract_memories,
            "the destination's conversation would be mined under the departing project's policy"
        );
        assert!(
            !engine.state.config.features.prompt_caching,
            "the destination's feature settings were ignored after the move"
        );
    }

    fn build_engine(llm: Arc<dyn Provider>) -> QueryEngine {
        build_engine_with_max_turns(llm, 1)
    }

    fn build_engine_with_max_turns(llm: Arc<dyn Provider>, max_turns: usize) -> QueryEngine {
        use crate::config::Config;
        use crate::permissions::PermissionChecker;
        use crate::state::AppState;
        use crate::tools::registry::ToolRegistry;

        let config = Config::default();
        let permissions = PermissionChecker::from_config(&config.permissions);
        let state = AppState::new(config);

        QueryEngine::new(
            llm,
            ToolRegistry::default_tools(),
            permissions,
            state,
            QueryEngineConfig {
                max_turns: Some(max_turns),
                verbose: false,
                unattended: true,
                agent_kind: AgentKind::Main,
            },
        )
    }

    /// Schedule a cancellation after `delay_ms` via the shared handle
    /// (same path the signal handler uses).
    fn schedule_cancel(engine: &QueryEngine, delay_ms: u64) {
        let shared = engine.cancel_shared.clone();
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(delay_ms)).await;
            shared.lock().unwrap().cancel();
        });
    }

    /// Builds a mock provider whose stream yields one TextDelta and then hangs.
    /// Verifies the turn returns promptly once cancel fires.
    #[tokio::test]
    async fn run_turn_with_sink_interrupts_on_cancel() {
        let mut engine = build_engine(Arc::new(HangingProvider));
        schedule_cancel(&engine, 100);

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            engine.run_turn_with_sink("test input", &NullSink),
        )
        .await;

        assert!(
            result.is_ok(),
            "run_turn_with_sink should return promptly on cancel, not hang"
        );
        assert!(
            result.unwrap().is_ok(),
            "cancelled turn should return Ok(()), not an error"
        );
        assert!(
            !engine.state().is_query_active,
            "is_query_active should be reset after cancel"
        );
    }

    /// Regression test for the original #103 bug: the signal handler held
    /// a stale clone of the cancellation token, so Ctrl+C only worked on
    /// the *first* turn. This test cancels turn 1, then runs turn 2 and
    /// verifies it is ALSO cancellable via the same shared handle.
    #[tokio::test]
    async fn cancel_works_across_multiple_turns() {
        let mut engine = build_engine(Arc::new(HangingProvider));

        // Turn 1: cancel mid-stream.
        schedule_cancel(&engine, 80);
        let r1 = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            engine.run_turn_with_sink("turn 1", &NullSink),
        )
        .await;
        assert!(r1.is_ok(), "turn 1 should cancel promptly");
        assert!(!engine.state().is_query_active);

        // Turn 2: cancel again via the same shared handle.
        // With the pre-fix stale-token bug, the handle would be pointing
        // at turn 1's already-used token and turn 2 would hang forever.
        schedule_cancel(&engine, 80);
        let r2 = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            engine.run_turn_with_sink("turn 2", &NullSink),
        )
        .await;
        assert!(
            r2.is_ok(),
            "turn 2 should also cancel promptly — regression would hang here"
        );
        assert!(!engine.state().is_query_active);

        // Turn 3: one more for good measure.
        schedule_cancel(&engine, 80);
        let r3 = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            engine.run_turn_with_sink("turn 3", &NullSink),
        )
        .await;
        assert!(r3.is_ok(), "turn 3 should still be cancellable");
        assert!(!engine.state().is_query_active);
    }

    /// Verifies that a previously-cancelled token does not poison subsequent
    /// turns. A fresh run_turn_with_sink on the same engine should complete
    /// normally even after a prior cancel.
    #[tokio::test]
    async fn cancel_does_not_poison_next_turn() {
        // Turn 1: hangs and gets cancelled.
        let mut engine = build_engine(Arc::new(HangingProvider));
        schedule_cancel(&engine, 80);
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            engine.run_turn_with_sink("turn 1", &NullSink),
        )
        .await
        .expect("turn 1 should cancel");

        // Swap the provider to one that completes normally by rebuilding
        // the engine (we can't swap llm on an existing engine, so this
        // simulates the isolated "fresh turn" behavior). The key property
        // being tested is that the per-turn cancel reset correctly
        // initializes a non-cancelled token.
        let mut engine2 = build_engine(Arc::new(CompletingProvider));

        // Pre-cancel engine2 to simulate a leftover cancelled state, then
        // verify run_turn_with_sink still works because it resets the token.
        engine2.cancel_shared.lock().unwrap().cancel();

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            engine2.run_turn_with_sink("hello", &NullSink),
        )
        .await;

        assert!(result.is_ok(), "completing turn should not hang");
        assert!(
            result.unwrap().is_ok(),
            "turn should succeed — the stale cancel flag must be cleared on turn start"
        );
        // Message history should contain the user + assistant messages.
        assert!(
            engine2.state().messages.len() >= 2,
            "normal turn should push both user and assistant messages"
        );
    }

    /// Verifies that cancelling BEFORE any event arrives still interrupts
    /// the turn cleanly (edge case: cancellation races with the first recv).
    #[tokio::test]
    async fn cancel_before_first_event_interrupts_cleanly() {
        let mut engine = build_engine(Arc::new(HangingProvider));
        // Very short delay so cancel likely fires before or during the
        // first event. The test is tolerant of either ordering.
        schedule_cancel(&engine, 1);

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            engine.run_turn_with_sink("immediate", &NullSink),
        )
        .await;

        assert!(result.is_ok(), "early cancel should not hang");
        assert!(result.unwrap().is_ok());
        assert!(!engine.state().is_query_active);
    }

    /// Verifies the sink receives cancellation feedback via on_warning.
    #[tokio::test]
    async fn cancelled_turn_emits_warning_to_sink() {
        use std::sync::Mutex;

        /// Captures sink events for assertion.
        struct CapturingSink {
            warnings: Mutex<Vec<String>>,
        }

        impl StreamSink for CapturingSink {
            fn on_text(&self, _: &str) {}
            fn on_tool_start(&self, _: &str, _: &serde_json::Value) {}
            fn on_tool_result(&self, _: &str, _: &crate::tools::ToolResult) {}
            fn on_error(&self, _: &str) {}
            fn on_warning(&self, msg: &str) {
                self.warnings.lock().unwrap().push(msg.to_string());
            }
        }

        let sink = CapturingSink {
            warnings: Mutex::new(Vec::new()),
        };

        let mut engine = build_engine(Arc::new(HangingProvider));
        schedule_cancel(&engine, 100);

        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            engine.run_turn_with_sink("test", &sink),
        )
        .await
        .expect("should not hang");

        let warnings = sink.warnings.lock().unwrap();
        assert!(
            warnings.iter().any(|w| w.contains("Cancelled")),
            "expected 'Cancelled' warning in sink, got: {:?}",
            *warnings
        );
    }

    /// Regression test for the #125-followup: the cancellation token must
    /// reach the *provider's own spawned streaming task*, not just the query
    /// engine's outer select loop. This is what was broken — the existing
    /// `HangingProvider` test above passed even while Escape-interrupt was
    /// completely dead in production, because that provider ignores the
    /// token and the query loop exits cleanly on its own. This test fails
    /// if `ProviderRequest::cancel` is dropped on the floor anywhere between
    /// `query::mod.rs` and the provider's spawn.
    #[tokio::test]
    async fn provider_stream_task_observes_cancellation() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let exit_flag = Arc::new(AtomicBool::new(false));
        let provider = Arc::new(CancelAwareHangingProvider {
            exit_flag: exit_flag.clone(),
        });
        let mut engine = build_engine(provider);
        schedule_cancel(&engine, 50);

        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            engine.run_turn_with_sink("test input", &NullSink),
        )
        .await;
        assert!(result.is_ok(), "engine should exit promptly on cancel");

        // Give the provider's spawned task a moment to observe the cancel
        // after the engine returns. In release builds this is effectively
        // instantaneous; the sleep just makes the test tolerant of scheduler
        // variance on slow CI runners.
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        assert!(
            exit_flag.load(Ordering::SeqCst),
            "provider's streaming task should have observed cancel via \
             ProviderRequest::cancel and exited; if this flag is false, \
             the token is being dropped somewhere in query::mod.rs or the \
             provider is ignoring it"
        );
    }

    // ------------------------------------------------------------------
    // TurnStatus seam + spawnable Session
    // ------------------------------------------------------------------

    #[tokio::test]
    async fn turn_status_transitions_to_completed() {
        let mut engine = build_engine(Arc::new(CompletingProvider));
        let rx = engine.turn_status();
        assert_eq!(*rx.borrow(), TurnStatus::Idle);

        engine
            .run_turn_with_sink("hi", &NullSink)
            .await
            .expect("turn ok");

        assert_eq!(*rx.borrow(), TurnStatus::Completed);
    }

    #[tokio::test]
    async fn turn_status_transitions_to_aborted_on_cancel() {
        let exit_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut engine = build_engine(Arc::new(CancelAwareHangingProvider {
            exit_flag: exit_flag.clone(),
        }));
        let rx = engine.turn_status();
        schedule_cancel(&engine, 100);

        engine
            .run_turn_with_sink("hi", &NullSink)
            .await
            .expect("cancelled turn returns Ok");

        assert_eq!(*rx.borrow(), TurnStatus::Aborted);
    }

    #[tokio::test]
    async fn session_spawn_turn_rejects_while_running() {
        let exit_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let session = Session::new(build_engine(Arc::new(CancelAwareHangingProvider {
            exit_flag: exit_flag.clone(),
        })));
        let handle = session
            .spawn_turn("first".to_string(), Arc::new(NullSink))
            .await
            .expect("first spawn");
        // Second spawn while Running must fail (generation guard, #425).
        let second = session
            .spawn_turn("second".to_string(), Arc::new(NullSink))
            .await;
        assert!(
            second.is_err(),
            "second spawn while running must fail, got Ok"
        );
        let msg = second.err().unwrap().to_string();
        assert!(msg.contains("already running"), "unexpected error: {msg}");
        handle.cancel();
        handle.join().await.ok();
    }

    #[tokio::test]
    async fn session_spawn_turn_runs_detached_and_completes() {
        let session = Session::new(build_engine(Arc::new(CompletingProvider)));
        let mut handle = session
            .spawn_turn("hi".to_string(), Arc::new(NullSink))
            .await
            .expect("spawn turn");

        let final_status =
            tokio::time::timeout(std::time::Duration::from_secs(5), handle.wait_status())
                .await
                .expect("turn should reach terminal status");
        assert_eq!(final_status, TurnStatus::Completed);

        handle.join().await.expect("turn result ok");
    }

    #[tokio::test]
    async fn session_spawn_turn_is_cancellable_while_running() {
        let exit_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let session = Session::new(build_engine(Arc::new(CancelAwareHangingProvider {
            exit_flag: exit_flag.clone(),
        })));
        let mut handle = session
            .spawn_turn("hi".to_string(), Arc::new(NullSink))
            .await
            .expect("spawn turn");

        // Let the turn start, then cancel it via the handle (no engine
        // lock needed even though the turn holds it).
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        handle.cancel();

        let final_status =
            tokio::time::timeout(std::time::Duration::from_secs(5), handle.wait_status())
                .await
                .expect("cancelled turn should reach terminal status");
        assert_eq!(final_status, TurnStatus::Aborted);
    }

    /// M0 / #400: cancel must be observed inside the model-stream select
    /// loop and complete within the 150 ms product budget (virtual time).
    #[tokio::test(start_paused = true)]
    async fn cancel_reaches_terminal_within_150ms_virtual() {
        use std::time::{Duration, Instant};

        let exit_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let session = Session::new(build_engine(Arc::new(CancelAwareHangingProvider {
            exit_flag: exit_flag.clone(),
        })));
        let handle = session
            .spawn_turn("hang".to_string(), Arc::new(NullSink))
            .await
            .expect("spawn turn");

        // Advance just enough for the turn task to acquire the engine lock
        // and enter the stream loop.
        tokio::time::advance(Duration::from_millis(10)).await;
        assert_eq!(handle.status(), TurnStatus::Running);

        let t0 = Instant::now();
        handle.cancel();

        // Poll with virtual advances until terminal or budget exceeded.
        let budget = Duration::from_millis(150);
        let final_status = loop {
            if handle.status().is_final() {
                break handle.status();
            }
            if t0.elapsed() > budget {
                panic!(
                    "cancel did not reach terminal within {budget:?}; last={:?}",
                    handle.status()
                );
            }
            tokio::time::advance(Duration::from_millis(5)).await;
            // Yield so the turn task can observe cancel under paused time.
            tokio::task::yield_now().await;
        };

        assert_eq!(final_status, TurnStatus::Aborted);
        assert!(
            t0.elapsed() <= budget,
            "cancel latency {:?} exceeded {:?}",
            t0.elapsed(),
            budget
        );
    }

    /// Everything scoped to the current conversation but absent from the
    /// saved session must be dropped when a different conversation is
    /// swapped into a live engine (`/resume`). The two that matter most
    /// are authorisations the user granted somewhere else: session
    /// permission allowances and `/add-dir` paths.
    #[tokio::test]
    async fn a_session_swap_drops_conversation_scoped_state() {
        let mut engine = build_engine(Arc::new(CompletingProvider));
        engine
            .session_allows
            .lock()
            .await
            .insert("Bash:rm -rf build".to_string());
        engine.denial_tracker.lock().await.record(
            "Bash",
            "toolu_old",
            "blocked",
            &serde_json::json!({"command": "rm -rf /"}),
        );
        engine.last_seen_denial_total = 7;
        engine.cached_system_prompt = Some((1234, "stale prompt".into()));
        engine.state.additional_dirs.push("/srv/secrets".into());
        engine.state.brief_mode = true;
        engine.state.pre_fast_model = Some("slow-model".into());
        engine.state.break_cache_next = true;
        engine
            .state
            .model_usage
            .insert("old-model".into(), Usage::default());

        engine.reset_for_session_swap().await;

        assert!(
            engine.session_allows.lock().await.is_empty(),
            "a permission grant survived into a conversation that never approved it"
        );
        assert!(
            engine.state.additional_dirs.is_empty(),
            "/add-dir access survived into a conversation that was never granted it"
        );
        assert_eq!(engine.denial_tracker.lock().await.total(), 0);
        assert_eq!(engine.last_seen_denial_total, 0);
        assert!(engine.cached_system_prompt.is_none());
        assert!(!engine.state.brief_mode);
        assert!(engine.state.pre_fast_model.is_none());
        assert!(!engine.state.break_cache_next);
        assert!(engine.state.model_usage.is_empty());
    }

    /// The memory-extraction cursor is an absolute index into the
    /// message vector being replaced. Carried over, it either skips the
    /// restored session's messages or mines an unrelated suffix.
    #[tokio::test]
    async fn a_session_swap_rewinds_the_memory_extraction_cursor() {
        let mut engine = build_engine(Arc::new(CompletingProvider));
        engine
            .extraction_state
            .lock()
            .await
            .set_last_processed_index(400);

        engine.reset_for_session_swap().await;

        assert_eq!(
            engine.extraction_state.lock().await.last_processed_index(),
            0,
            "the cursor still points into the discarded conversation"
        );
    }

    /// The previous conversation's extraction task holds its own clone
    /// of the Arc and writes its cursor back after the swap. Replacing
    /// the value inside the shared Arc would let that write land on top
    /// of the reset; replacing the Arc leaves it landing nowhere.
    #[tokio::test]
    async fn a_session_swap_detaches_the_extraction_state_arc() {
        let mut engine = build_engine(Arc::new(CompletingProvider));
        // Stand in for the in-flight background task.
        let in_flight = engine.extraction_state.clone();

        engine.reset_for_session_swap().await;

        assert!(
            !Arc::ptr_eq(&in_flight, &engine.extraction_state),
            "the old extraction task can still write into the live state"
        );
        in_flight.lock().await.set_last_processed_index(400);
        assert_eq!(
            engine.extraction_state.lock().await.last_processed_index(),
            0,
            "a late write from the previous conversation reached the reset state"
        );
    }

    /// A swap happens between turns, and after an aborted turn
    /// `self.cancel` stays cancelled until the next `begin_turn` — so
    /// dispatching the cwd-change event on the turn's token had
    /// `run_hooks` reject it before it started, and watchers were never
    /// told the tracked directories had gone.
    // Spawns a real shell hook, and hooks run through `bash -c`, which
    // Windows CI has no usable bash for (the same reason `hooks::tests`
    // is `#[cfg(all(test, unix))]`). Gated rather than rewritten: the
    // point of the test is that a real hook process actually runs.
    #[cfg(unix)]
    #[tokio::test]
    async fn a_session_swap_notifies_cwd_hooks_after_an_aborted_turn() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let path = tmp.path().to_path_buf();
        std::fs::write(&path, "").unwrap();

        let mut engine = build_engine(Arc::new(CompletingProvider));
        engine.hooks.register(crate::hooks::HookDefinition {
            event: HookEvent::CwdChanged,
            tool_name: None,
            action: crate::hooks::HookAction::Shell {
                command: format!("echo fired >> {path:?}"),
            },
        });
        engine.state.additional_dirs.push("/srv/scratch".into());
        // The previous turn was cancelled and no new one has begun.
        engine.cancel.cancel();

        // The notification is its own step now — it must run before a
        // resume moves the process, while the state clearing must run
        // after it. The guarantee here is unchanged: watchers hear about
        // the dropped directories even after an aborted turn.
        engine.notify_working_set_dropped().await;
        engine.reset_for_session_swap().await;

        assert!(
            std::fs::read_to_string(&path).unwrap().contains("fired"),
            "the cwd hook never ran, so watchers still track the dropped directories"
        );
    }

    /// `security.env_allowlist` covers hooks. `CARGO_MANIFEST_DIR` is set by
    /// cargo for every test process.
    #[cfg(unix)]
    #[tokio::test]
    async fn hooks_receive_only_listed_variables() {
        let tmp = tempfile::NamedTempFile::new().unwrap();
        let path = tmp.path().to_path_buf();
        let mut engine = build_engine(Arc::new(CompletingProvider));
        engine.hooks.register(crate::hooks::HookDefinition {
            event: HookEvent::SessionStart,
            tool_name: None,
            action: crate::hooks::HookAction::Shell {
                command: format!("env > {path:?}"),
            },
        });

        engine.fire_session_start_hooks().await;
        let env = std::fs::read_to_string(&path).unwrap();
        assert!(env.contains("CARGO_MANIFEST_DIR="), "{env}");

        engine.state.config.security.env_allowlist = vec!["PATH".into()];
        engine.fire_session_start_hooks().await;
        let env = std::fs::read_to_string(&path).unwrap();
        assert!(env.contains("PATH="), "{env}");
        assert!(env.contains("AGENT_CODE_HOOK_EVENT=session_start"), "{env}");
        assert!(
            !env.contains("CARGO_MANIFEST_DIR="),
            "an unlisted variable was passed to a hook"
        );
    }

    /// Steered text queued against the old conversation would otherwise
    /// be drained into the restored one as a user message.
    #[tokio::test]
    async fn a_session_swap_drops_undelivered_steering() {
        let mut engine = build_engine(Arc::new(CompletingProvider));
        let _ = engine
            .steer_sender()
            .send("meant for the old session".to_string());

        engine.reset_for_session_swap().await;

        assert!(
            engine.steer_rx.try_recv().is_err(),
            "steered text leaked into the resumed conversation"
        );
    }

    /// An `/output-style` chosen in the discarded conversation must go,
    /// but a startup-configured default must survive.
    #[tokio::test]
    async fn a_session_swap_returns_to_the_configured_output_style() {
        let mut engine = build_engine(Arc::new(CompletingProvider));
        assert!(engine.initial_disk_output_style.is_none());
        engine.state.disk_output_style = Some(crate::output_styles::OutputStyle {
            name: "chosen-in-the-old-session".into(),
            description: String::new(),
            body: String::new(),
            applies_to: Vec::new(),
            source: crate::output_styles::OutputStyleSource::User,
            source_path: None,
            content_hash: [0u8; 12],
        });

        engine.reset_for_session_swap().await;

        assert!(
            engine.state.disk_output_style.is_none(),
            "an in-conversation output style survived the swap"
        );
    }

    /// Reasoning effort is chosen per conversation (`/effort`, the model
    /// picker), is not saved in a session, and may not even be supported
    /// by the restored session's model.
    #[tokio::test]
    async fn a_session_swap_returns_to_the_configured_effort() {
        let mut engine = build_engine(Arc::new(CompletingProvider));
        let configured = engine.state.config.api.effort.clone();
        engine.state.config.api.effort = Some("high".into());

        engine.reset_for_session_swap().await;

        assert_eq!(
            engine.state.config.api.effort, configured,
            "the resumed session inherited an effort it never selected"
        );
    }

    #[test]
    fn apply_live_mode_updates_permission_checker_without_engine_lock() {
        use crate::config::PermissionMode;

        let session = Session::new(build_engine(Arc::new(CompletingProvider)));
        assert!(!session.live_plan_mode());

        session.apply_live_mode(true, PermissionMode::Plan);
        assert!(session.live_plan_mode());
        assert!(matches!(
            session
                .permissions()
                .check("Bash", &serde_json::json!({"command": "ls"})),
            crate::permissions::PermissionDecision::Deny(_)
        ));

        session.apply_live_mode(false, PermissionMode::Allow);
        assert!(!session.live_plan_mode());
        assert!(matches!(
            session
                .permissions()
                .check("Bash", &serde_json::json!({"command": "ls"})),
            crate::permissions::PermissionDecision::Allow
        ));
    }

    #[test]
    fn effective_plan_mode_respects_live_disable_while_state_stale() {
        // Mid-turn Shift+Tab out of Plan only flips the live atomic; the
        // turn still holds the engine mutex so state.plan_mode stays true
        // until a best-effort sync. effective_plan_mode must follow live.
        let mut engine = build_engine(Arc::new(CompletingProvider));
        engine.state.plan_mode = true;
        engine.set_live_plan_mode(true);
        assert!(engine.effective_plan_mode());

        engine.set_live_plan_mode(false);
        assert!(
            engine.state.plan_mode,
            "state still true (mutex held by turn)"
        );
        assert!(
            !engine.effective_plan_mode(),
            "live disable must win over stale state.plan_mode"
        );
    }

    #[tokio::test]
    async fn session_new_turn_does_not_report_prior_turn_completion() {
        // Regression: a reused session's status channel still holds the
        // previous turn's terminal value. A freshly spawned turn must
        // bind to its OWN turn — report `Running` (not the stale
        // `Completed`), block in `wait_status`, and honor a cancel issued
        // right after spawn.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let session = Session::new(build_engine(Arc::new(CompleteThenHangProvider {
            calls: calls.clone(),
        })));

        // Turn 1 completes; the channel now holds `Completed`.
        session.run_turn("one", &NullSink).await.expect("turn 1 ok");

        // Turn 2 hangs. Its handle must NOT inherit turn 1's terminal.
        let mut handle = session
            .spawn_turn("two".to_string(), Arc::new(NullSink))
            .await
            .expect("spawn turn");
        assert_eq!(
            handle.status(),
            TurnStatus::Running,
            "new turn handle must report its own Running, not the prior turn's terminal"
        );

        // wait_status must block on the still-running turn, not return a
        // stale terminal immediately.
        let early =
            tokio::time::timeout(std::time::Duration::from_millis(200), handle.wait_status()).await;
        assert!(
            early.is_err(),
            "wait_status returned before the running turn finished (stale status)"
        );

        // Cancel issued against the handle must target this turn.
        handle.cancel();
        let final_status =
            tokio::time::timeout(std::time::Duration::from_secs(5), handle.wait_status())
                .await
                .expect("cancelled turn should reach terminal status");
        assert_eq!(final_status, TurnStatus::Aborted);
    }

    // ---- steering ----

    fn user_message_texts(engine: &QueryEngine) -> Vec<String> {
        use crate::llm::message::{ContentBlock, Message};
        engine
            .state()
            .messages
            .iter()
            .filter_map(|m| match m {
                Message::User(u) => Some(
                    u.content
                        .iter()
                        .filter_map(|b| match b {
                            ContentBlock::Text { text } => Some(text.as_str()),
                            _ => None,
                        })
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn steering_injects_input_as_a_user_message() {
        let mut engine = build_engine(Arc::new(CompletingProvider));
        // Submit steered input before the turn; it is drained at the
        // iteration boundary and injected as a user message.
        engine
            .steer_sender()
            .send("also handle the edge case".into())
            .unwrap();

        engine
            .run_turn_with_sink("original request", &NullSink)
            .await
            .expect("turn ok");

        let texts = user_message_texts(&engine);
        assert!(
            texts.iter().any(|t| t.contains("original request")),
            "original input missing"
        );
        assert!(
            texts
                .iter()
                .any(|t| t.contains("also handle the edge case")),
            "steered input was not injected: {texts:?}"
        );
    }

    #[tokio::test]
    async fn empty_steering_input_is_ignored() {
        let mut engine = build_engine(Arc::new(CompletingProvider));
        engine.steer_sender().send("   ".into()).unwrap();
        engine.run_turn_with_sink("req", &NullSink).await.unwrap();
        // Only the original user message — the blank steer is dropped.
        let user_count = user_message_texts(&engine)
            .iter()
            .filter(|t| !t.trim().is_empty())
            .count();
        assert_eq!(user_count, 1, "blank steered input should be ignored");
    }

    #[tokio::test]
    async fn session_steers_a_turn_through_the_shared_channel() {
        let session = Session::new(build_engine(Arc::new(CompletingProvider)));
        // Queue steered input on the shared channel before spawning; the
        // spawned turn drains it.
        session
            .engine()
            .lock()
            .await
            .steer_sender()
            .send("steered via session".into())
            .unwrap();

        let mut handle = session
            .spawn_turn("orig".to_string(), Arc::new(NullSink))
            .await
            .expect("spawn turn");
        let status = tokio::time::timeout(std::time::Duration::from_secs(5), handle.wait_status())
            .await
            .expect("turn finishes");
        assert_eq!(status, TurnStatus::Completed);

        let engine = session.engine();
        let engine = engine.lock().await;
        assert!(
            user_message_texts(&engine)
                .iter()
                .any(|t| t.contains("steered via session")),
            "steered input was not injected into the spawned turn"
        );
    }

    #[tokio::test]
    async fn turn_handle_steer_succeeds_while_running() {
        let exit_flag = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let session = Session::new(build_engine(Arc::new(CancelAwareHangingProvider {
            exit_flag: exit_flag.clone(),
        })));
        let mut handle = session
            .spawn_turn("orig".to_string(), Arc::new(NullSink))
            .await
            .expect("spawn turn");

        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(handle.steer("nudge"), "steer should deliver while running");

        // Clean up the hanging turn.
        handle.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), handle.wait_status()).await;
    }

    #[tokio::test]
    async fn steering_after_final_response_is_consumed_not_leaked() {
        // The provider steers itself during its first (final, no-tool-call)
        // response — i.e. after this iteration's top drain. The turn must
        // consume that input before completing, not leave it in the
        // channel to leak into the next prompt.
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let steer_slot = Arc::new(std::sync::Mutex::new(None));
        let provider = Arc::new(SteerOnFirstCallProvider {
            calls: calls.clone(),
            steer: steer_slot.clone(),
        });
        let mut engine = build_engine_with_max_turns(provider, 4);
        *steer_slot.lock().unwrap() = Some(engine.steer_sender());

        engine
            .run_turn_with_sink("original", &NullSink)
            .await
            .expect("turn ok");

        // The steered follow-up was injected into THIS turn's history…
        assert!(
            user_message_texts(&engine)
                .iter()
                .any(|t| t.contains("follow-up via steer")),
            "steered input after the final response was not consumed by the turn"
        );
        // …and the provider ran a second time to process it (proving the
        // turn continued rather than completing and leaking).
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "turn did not run another iteration to handle steered input"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn fire_task_completed_hooks_delivers_task_context() {
        use crate::config::{HookAction, HookDefinition, HookEvent};
        use crate::services::background::{TaskInfo, TaskKind, TaskStatus};

        let tmp = tempfile::NamedTempFile::new().unwrap();
        let path = tmp.path().to_path_buf();
        std::fs::write(&path, "").unwrap();

        let mut engine = build_engine(Arc::new(CompletingProvider));
        engine.load_hooks(&[HookDefinition {
            event: HookEvent::TaskCompleted,
            tool_name: None,
            action: HookAction::Shell {
                command: format!("printf '%s' \"$AGENT_CODE_HOOK_CONTEXT\" > {path:?}"),
            },
        }]);

        let info = TaskInfo {
            id: "a99".into(),
            description: "demo".into(),
            status: TaskStatus::Completed,
            output_file: std::path::PathBuf::from("/tmp/x"),
            kind: TaskKind::LocalAgent,
            payload: None,
            subagent_color: None,
            notified: false,
            pid: None,
            started_at: std::time::Instant::now(),
            finished_at: Some(std::time::Instant::now()),
        };

        let results = engine.fire_task_completed_hooks(&info).await;
        assert_eq!(results.len(), 1);
        assert!(results[0].success, "hook failed: {:?}", results[0].stderr);

        let body = std::fs::read_to_string(&path).unwrap();
        assert!(body.contains("\"id\":\"a99\""), "id missing: {body}");
        assert!(
            body.contains("\"status\":\"completed\""),
            "status missing: {body}"
        );
        assert!(
            body.contains("\"kind\":\"LocalAgent\""),
            "kind missing: {body}"
        );
    }
}
