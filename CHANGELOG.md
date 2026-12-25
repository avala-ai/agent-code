# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Fixed

- **`security.disable_bypass_permissions` now takes effect for command-line permission flags** — with the setting on, `--dangerously-skip-permissions` exits with an error, as `SECURITY.md` describes, and so does a `--permission-mode` more permissive than the configured `permissions.default_mode`. Equal or stricter modes are still accepted. This covers every start mode: interactive, `--prompt`, `--serve`, `--acp`, schedules, and subagents.
- **`security.mcp_server_allowlist` and `security.mcp_server_denylist` now take effect at startup** — servers they exclude are no longer started or contacted, are left out of the system prompt, and are shown as blocked in `/mcp` and `/doctor`. Previously the lists were applied only when a resumed session moved to another project.
- **`security.disable_skill_shell_execution` now takes effect for every way a skill is loaded** — shell blocks are stripped when the model loads a skill through the `Skill` tool and when a skill runs as a slash command, not only in the TUI composer and workflows.
- **Protected directories are now enforced on the resolved path** — `FileWrite`, `FileEdit`, `MultiEdit`, `NotebookEdit`, and `ApplyPatch` follow symbolic links and `..` before deciding, so a path that leads into `.git/`, `.husky/`, or `node_modules/` is blocked however it is written. The `.git` file of a linked worktree is covered too.
- **`security.disable_skill_shell_execution` recognizes every way to write a shell block** — tilde fences, longer fences, a space before the language, uppercase names, attributes, fences in lists and block quotes, and blocks that are never closed. PowerShell, `cmd`, fish, other shells, and console transcripts now count as shell. A block is removed up to its own closing fence, and other code blocks are unchanged.
- **`security.env_allowlist` now takes effect** — when the list is set, shell commands, the REPL, language checks, plugin executables, hooks, and stdio MCP servers inherit only the listed variables. An MCP server's own `env` and the `AGENT_CODE_HOOK_*` variables are always passed. The list is used exactly as written, so include `PATH` (on Windows also `SystemRoot`, `PATHEXT` and `COMSPEC`; names there are matched without regard to case). An empty list still passes everything.

### Changed

- **Library:** `Skill::expand` is no longer public; use `Skill::expand_safe`, which takes the shell setting explicitly. `ToolContext` has a new `security` field.
- **`WebFetch` connects only to public addresses by default** — it accepts only `http` and `https` URLs, checks the address every name resolves to, connects to that same address, and repeats the check for each redirect. To fetch from servers on your machine or private network, or through a system proxy (`HTTPS_PROXY`), set `web_fetch_allow_local = true` under `[security]`. Link-local and instance metadata addresses are refused with either setting.
- **Library:** `ToolContext` has a new `security` field.
- **Library API** — `TaskManager::spawn_shell`, `shell_passthrough::run_and_capture`, `HookRegistry::run_hooks`, and `McpTransportConnection::connect_stdio` take the environment allowlist, and `McpServerConfig`, `TaskContext`, and `ToolContext` carry the matching settings.

## [0.31.1] - 2026-11-29

### Fixed

- Background tasks now use unique IDs so concurrent sessions preserve their output and recovery journals (#669). Existing task IDs remain readable.
- Grep ignores empty optional filters and reports search errors, preserving partial matches when available (#668).
- ApplyPatch rejects ambiguous edits when matching context overlaps (#667).
- ApplyPatch can edit the last line of a file that lacks a final newline and remove SQL comments beginning with `-- `. Thanks to Jeetu SK for reporting both bugs and suggesting the fixes.
- **`Glob` with an empty `path` no longer walks the whole filesystem** — an empty or blank `path` was joined with the pattern as `/<pattern>`, so a project search became a walk from `/` that looked like a hang. Empty now means the working directory, and relative paths in `Glob` and `Grep` resolve against the session's working directory.
- **Eval harness gives each agent run a time limit** — a run that never exits now fails that attempt after 5 minutes instead of holding the suite until the CI job is cancelled; the agent's stdin is closed.

## [0.31.0] - 2026-11-16

### Added

- **Clickable transcript links** — markdown hyperlinks open on click through the hit registry (#584), highlight on hover (#591), switch the pointer shape via OSC 22 (#601), and are emitted as OSC 8 hyperlinks when the terminal supports them, with a scheme allowlist and control characters stripped (#603).
- **Mouse-driven scrolling and navigation** — the scrollbar track is clickable and the thumb draggable (#586). A timeline rail on the left edge of long transcripts marks user turns, tool activity, and errors, shows a preview on hover, and jumps on click (#598).
- **Mouse selection and composer editing** — multi-click selects words and lines in the transcript (#588) and in the composer (#594), a click places the composer caret (#589), and middle-click pastes the X11/Wayland PRIMARY selection (#596).
- **Interactive status bar** — chips fill on hover (#592); the working-directory chip (#595) and todo progress chip (#602) are clickable; the context chip swaps to used/max token counts on hover without shifting its neighbors (#600).
- **Clickable empty-conversation guidance** (#597) — the suggested next steps start on click.
- **Desktop client chat surface** (#608) — streamed markdown renders in settled segments, tool activity collapses into a timeline, and the composer stays live during a turn so a running agent can be steered. `serve` gains a `skills` JSON-RPC method (names and descriptions only) for the composer's `/` picker.

### Fixed

- **Desktop client streaming** (#608) — the transcript no longer freezes for the length of a streaming turn, status refreshes after a turn, switching sessions keeps the transcript, and tool input/output are no longer discarded.
- **Hyperlink hit testing follows real wrap breakpoints** (#585).
- **Scrollbar drag clamps when the thumb shrinks mid-drag** (#587).
- **Span styles outside a word selection are preserved** (#590).
- **Timeline marker previews are bounded and scrubbed** (#599).
- **Eval harness launches the agent with flags that exist** (#652) — the rig passed `--print` and `--permission-mode auto-approve`, so every eval attempt exited with a usage error.
- **Release health check reaches crates.io** (#652) — the version lookup now sends a User-Agent instead of failing with HTTP 403.
- **Clippy-clean on Rust 1.100** (#654) — `base64_encode` iterates with `as_chunks`, which the release E2E suite's newer Clippy requires; the client Playwright job is pinned to an image its Playwright release supports.

### Changed

- **tree-sitter 0.26 → 0.27.1** (#618, #623, #626, #638), with the now-redundant index casts removed (#652); **dirs 6 → 7** (#631).
- Routine dependency updates: tokio 1.54.1, tokio-util 0.7.20, rustls 0.23.46, serde_json 1.0.154, toml 1.1.8, uuid 1.29.0, clap 4.6.7, similar 3.2.1, pulldown-cmark 0.13.5, sha2 0.11.1, libc 0.2.191, termimad 0.35.5, thiserror 2.0.21, futures 0.3.34, ignore 0.4.33, async-trait 0.1.92, tokio-test 0.4.6.
- **Docs** — the TUI guide covers multi-click, the scrollbar, links, and status chips (#593); `SHIP.md` describes how to split work into parallel, reviewable changes (#609, #610).
- The CLI crate's `authors` metadata no longer includes an email address (#652).

## [0.30.0] - 2026-07-29

### Added

- **First-run and launch experience** (#557 epic) — first-time setup asks which provider instead of silently pinning xAI (#577). Interactive sessions open a launch surface with branding, `repo:branch · version`, auth/mode, a single startup-warning slot (from local `/doctor` checks), recent sessions, and type-to-start (#579). Resume a recent session with ↑/↓ + Enter or a click (#580, #582). Brand shimmer is gated by `[ui] reduced_motion` (#582). Empty conversations show three concrete next steps (#578).
- **Interactive sessions persist for `/resume`** (#556) — modern TUI sessions are written so the picker and launch recent list are not empty after a chat.
- **Completion dropdown** (#576) — slash and `@path` completions show a dropdown menu above the composer (fuzzy ranking via #573).
- **Per-frame mouse hit-rect registry** (#574) — renderers register hit targets; hover/click resolve centrally (#558 foundation).
- **Mouse capture toggle** (#570) — `/mouse` and `Ctrl+Alt+M` release capture for native terminal selection without clobbering the composer draft; `Ctrl+Shift+M` only when kitty enhancement is safe.
- **Statusline template wiring** (#571) — `[ui.statusline]` template is rendered into the modern status bar.
- **Fuzzy command palette ranking** (#573) — subsequence matcher for Ctrl+P; canonical names rank above aliases.

### Fixed

- **Session write atomicity** (#564) — all session writers take a per-session lock and write via temp+rename; prune removes lock sidecars.
- **Provider identity on resume** (#566) — sessions stamp provider fingerprint and refuse a mismatched resume so a transcript is not sent to the wrong endpoint/account.
- **Resume project root off the event loop** (#565) — cross-project resume no longer blocks TUI redraw while resolving the destination root.
- **WebFetch permission patterns match `url` only** (#563) — tool-subject fields are selected per tool so a prompt field cannot satisfy a URL allow rule under default-deny.
- **Conversation-scoped state reset seam** (#572) — a single path clears epoch-scoped tasks/todos/pending output when the conversation is swapped.
- **Unknown theme id warns in the TUI** (#569) — misspelled `[ui].theme` surfaces on the status bar (not only in `agent.log`).
- **Streaming highlight cache resets on theme polarity change** (#575) and is freed on `/clear`.

### Changed

- **Oversized diffs short-circuit rich highlight** (#567) — collapsed large diffs no longer pay full materialization cost before the line cap.
- **crates.io publish via OIDC trusted publishing** (#555); release health workflow opens issues on publish drift and pin `GH_REPO` for `gh issue` (#568).

## [0.29.0] - 2026-07-28

### Added

- **In-TUI session picker for `/resume`** (#518) — `/resume` opens a filterable list of recent sessions instead of requiring an id. The conversation is read and rebuilt off-thread, so a multi-megabyte session no longer freezes input and repaint while it loads, and the picker can be cancelled with Ctrl+C mid-load. Resuming carries the whole project across: permissions, sandbox and bypass policy, hooks, tool visibility, MCP servers, `[features]` and `[notifier]` all move to the destination's settings rather than the ones the process started in. A destination whose directory cannot be entered, or whose settings will not parse, is refused before anything moves. Work staged against the conversation being left — a queued prompt, `/clear`, `/model`, a `!cmd`, a submitted prompt with its images — is reported back verbatim rather than run against the session that arrives, and each session keeps its scroll position and expansions when you switch away and back.
- **Images mentioned in the prompt are attached** (#521) — `@shot.png` stages the file as an image block, encoded off-thread with the descriptors it was staged with, so the bytes sent are the ones the prompt referred to.
- **vi editing mode for the composer** (#522) — opt-in modal editing with normal/insert modes and the usual motions and operators.
- **Persistent permission grants** (#507, #530) — "allow always" survives a restart, scoped per project, and prefix-scoped grants let one approval cover a command and its arguments (`git status`, not `git statusx`).
- **Inline subagent output in the tasks pane** (#526, #519, #527) — subagent results are captured for drill-in, the model's own checklist appears alongside background work, and groups collapse.
- **Review targets and a rubric** (#529) — `ReviewTarget` resolution for uncommitted work, a base branch, a commit or custom instructions, with merge-base resolution that prefers the tracked upstream.

### Fixed

- **Quoted destructive commands are no longer missed** (#506) — tokens are unquoted before the destructive-command scan, so `rm -rf "$HOME"` and its quoted variants reach the guard.
- **Documented theme aliases work** (#523) — `dark` and `light` resolve as advertised instead of falling through.
- **Chrome colours route through the palette** (#520) — hard-coded ANSI in the frame chrome is replaced by theme slots, so custom and accessibility palettes apply everywhere.

### Changed

- **CI runs on stacked pull requests** (#533) — the `pull_request` trigger no longer filters to `main`, so a PR targeting a feature branch runs the full gate instead of silently reporting no checks.
- Test-infrastructure hardening: the mention tag's path separator is pinned on every platform (#535), frame snapshots no longer depend on the crate version (#525), and plan-mode tests that share process-wide pointers are serialized (#528).

### Dependencies

- Bumped `anyhow` 1.0.104, `clap` 4.6.4, `glob` 0.3.4, `landlock` 0.4.7, `libc` 0.2.189, `regex` 1.13.1, `tokio-stream` 0.1.19, `tokio-util` 0.7.19, `uuid` 1.24.0 (#540–#548).

## [0.28.0] - 2026-07-25

### Added

- **Auto permission mode** (#494) — a new stop between AcceptEdits and Allow in the Shift+Tab cycle: provably-harmless operations (read-only tools, allowlisted read-only shell commands) run without prompting while everything else still asks. Protected-path and destructive-command guards run first, unchanged.
- **Tool events on `serve` carry input and output** (#488) — `tool_start` now includes the tool's arguments and `tool_result` its content (capped at 64 KiB), so SSE/WebSocket consumers can render the bash command, the edited file, or the unified diff. Both fields are additive; existing consumers are unaffected.
- **Live session dashboard in the Flutter client** (#486) — the session list shows per-session activity (working / needs input / idle) derived from each session's own event stream, with a summary header across sessions.
- **`@path` file mentions restored in the TUI** (#493, #499) — gitignore-aware Tab completion under the cursor, contents inlined on submit (transcript keeps the literal line), directories expand to a one-level listing; queued and interjected prompts expand too. This had regressed out with the classic REPL removal. The `<file path="…">` labels serialize with forward slashes on every platform (#499), so the model-facing tag no longer differs on Windows.
- **User turns are tinted in the transcript** (#492) — your own input renders with a subtle background derived from the active theme, so long transcripts scan at a glance; the already-derived-but-unused theme slots for user/bash/error backgrounds are now honored.

### Fixed

- **Shell classification follows arguments, not binary names** (#495) — the dangerous-command guard and the read-only classifier now evaluate the parsed invocation (wrappers like `env`/`nice`, quoting, and subshells no longer disguise a mutating command as read-only), closing a bypass of the destructive-command warning.
- **Accessibility themes restored** (#489) — the colorblind (Okabe-Ito) and 16-color ANSI palettes dropped by the v0.27.0 theme rewrite are back, the first-run config no longer writes a dead theme id, and guard tests pin every documented theme id to a real palette.
- **Unreachable TUI features wired up** (#490) — Ctrl+L full repaint, the kitty keyboard protocol push/pop that Ctrl+Enter disambiguation depends on, and desktop notifications when a modal or turn completion arrives while the terminal is unfocused; each pinned with tests.
- **Release pipeline: npm publish job pinned to node 24 + npm ^12** (#487) — the v0.27.0 npm publish died before publishing when `npm@latest` (npm 12) refused the job's node 20; the majors are now pinned together.

### Changed

- **Plan-pointer tests no longer race on the shared pid pointer** (#491) — test hygiene for the session-scoped active-plan pointer introduced in 0.27.0.

## [0.27.0] - 2026-07-24

### Removed

- **Classic rustyline REPL** (#444) — interactive sessions always use the modern fullscreen TUI. Removed `--tui`, `AGENT_CODE_TUI`, `[ui] tui`, and the classic `ui/repl.rs` path. Headless (`-p`), `--serve`, and ACP are unchanged.

### Added

- **Subagent endpoint/auth overrides** (#475) — `[api] subagent_model` / `subagent_base_url` / `subagent_auth_mode` plus `base_url:` / `auth_mode:` in agent-definition frontmatter (resolution: per-call > definition > config > inherit), so one session can fan out across providers — e.g. main loop on an API key while agent types use a subscription session or a local endpoint. Per-call override stays model-only so tool input can never redirect credentials.
- **Data-driven theme system** (#478) — built-in and user-defined themes.
- **Modern TUI agent-screen parity** (#444, #445, #449) — multiline composer, prompt history, fold/expand, queue pane, interject (Ctrl+Enter), full slash-command bridge with Tab complete and stdout capture (including interactive slash suspend for pickers/`$EDITOR`), `!` shell passthrough, y/Y block copy, shared clipboard (native → tmux → OSC 52), and setup hero polish.
- **Ctrl+P command palette** (#446) — filterable slash-command picker (Enter fills `/cmd `); Tab complete stays name-only so aliases do not pollute completions.
- **Modern TUI visual polish** (#447) — braille spinner + blinking action-required status (focus-aware), OSC window-title spinner (control-char sanitized), fenced **code snippet cards** (language pill, line numbers, copy hint), mouse drag text selection with highlight, copy toast (no sticky status), `Ctrl+Shift+C` / `y` selection copy, `Ctrl+.` shortcuts overlay; Ctrl+C still cancels through the help overlay.
- **Live tool output + turn outcomes** (#455 / #430) — bash stdout/stderr tails onto running tool cards; turn `error` / `cancelled` / `max_turns` outcomes surface in status and transcript.
- **Markdown tables + heading styles** (#457 / #432) — tables render as separate rows with `│` separators; headings use bold/accent styling.

### Changed

- **Provider-aware API-key resolution** (#481) — with several provider keys exported, `Config::load` prefers the key belonging to the effective provider (from `base_url`/`model`) over the fixed priority order, so a session pointed at provider B never sends provider A's key there. `AGENT_CODE_API_KEY` keeps its top rank as an explicit override; custom/OpenAI-compatible and cloud endpoints keep the old order; single-key setups are unaffected.
- **Calmer default theme** (#448) — midnight/daybreak accents move from loud purple to restrained steel-blue; selection and message backgrounds stay neutral slate; header brand is text accent instead of a filled purple pill; mode badges are text-only.
- **Permissions overlay merge is deny-first** (#452 / #426) — host Deny, then overlay Deny, then non-Deny rules so a project-wide Allow cannot defeat a confined subagent's Deny.
- **WebFetch uses full permission check** (#451 / #429) — network fetch is not treated as a pure filesystem read under AcceptEdits/Ask/Deny.

### Fixed

- **First-run defaults no longer pin the xAI endpoint over existing credentials** (#459) — env/CLI keys pick the persisted provider section; the env-candidate table mirrors the loader's key priority (`config::API_KEY_ENV_VARS`).
- **Selector Ctrl+C** (#473) — Ctrl+C (and Ctrl+D / Super+C) in arrow-key menus (`/session`, `/model` fallback, tutorial, setup wizard) aborts the menu instead of being read as the letter `c` hotkey or ignored; other Ctrl/Alt chords are no longer hotkeys.
- **Windows stdout capture** (#472) — restoring stdout after slash-command capture no longer installs an already-closed handle; fixes the intermittent `Access is denied` failures that killed the whole Windows test harness.
- **Compaction never splits a tool_use/tool_result pair** (#475) — the cut moves to a safe boundary, and request normalization drops orphan/out-of-order/duplicate tool_results and sanitizes non-object tool inputs, eliminating a class of 400s from strict OpenAI-compatible and local backends.
- **TUI logging and turn numbering** (#477) — tracing output goes to `<config>/logs/agent.log` in interactive sessions instead of being drawn over the alt screen; turn events carry the session-cumulative number so the footer and status messages agree.
- **Subagent provider-key scoping** (#479) — a child whose endpoint override pins a dedicated provider receives only that provider's key env var, so multiple exported keys cannot cross-wire.
- **HITL answer-key grace** (#450 / #431) — y/a/n (and plan/question answers) wait until the modal is painted plus ~250 ms so mid-stream typing cannot auto-allow a permission ask.
- **Streaming tool path validation and denial audit** (#451 / #429) — streaming read-only tools run `validate_input`; Deny records to the denial tracker; Ask defers to the serial executor (HITL prompter).
- **Concurrent `Session::spawn_turn` rejected** (#453 / #425) — a second spawn while status is `Running` fails instead of hijacking cancel/status.
- **Hook hang bound** (#454 / #427) — shell/HTTP hooks timeout at 30s, honor the turn cancel token, and use `kill_on_drop` on hook children.
- **Subagent tasks-pane correlation** (#456 / #424) — start/result use a stable `subagent_id` (explicit field or description prefix) instead of scanning result prose.
- **Interactive slash + cwd sync** (#449) — pickers/editor leave alt-screen; `/cd` refreshes `app.cwd` for `!` shell and the header.

## [0.26.0] - 2026-07-10

### Added

- **Modern full-screen TUI is now the default** (#415, #419): interactive sessions open a ratatui alt-screen UI (virtualized transcript, stream coalescing, permission/question/plan modals, queue chips, tasks pane, classic theme accent). Opt into the classic rustyline REPL with `--tui classic`, `AGENT_CODE_TUI=classic`, or `[ui] tui = "classic"`.
- **TUI engine surface** (#416): `StreamSink` / `Session::spawn_turn` / live mode + HITL permission and question prompters, `ApplyPatch` tool, and plan-mode tools that stream plan events without holding the UI on the engine lock.
- **SuperGrok / X Premium subscription login** (#415): `agent login xai` (device-code OAuth), `--auth-mode xai_oauth`, first-run setup subscription rows, and reuse of an existing official `grok login` session at `~/.grok/auth.json`. ChatGPT/Codex subscription login remains available via `agent login codex` / setup.
- **Mintlify docs site config** (#417): `docs/docs.json` for agent-code.org (replaces `mint.json`).

### Fixed

- **Modern TUI dogfood polish** (#419): skill slash expansion (honors `disable_skill_shell_execution`), `/model` list and switch without a broken stdin selector, Ctrl+C / Esc interrupt and double-press quit, bracketed paste, sticky permission key hints (`[y]` / `[a]` / `[n]`), and classic purple accent highlight color.

## [0.25.3] - 2026-07-07

### Security

- **`ask` permission mode now actually prompts** (#383): with `[permissions] default_mode = "ask"`, mutating tools (`FileWrite`, `Bash`, …) previously executed with no prompt because the interactive CLI never installed a permission prompter, so the engine's `Ask` decision fell through to auto-allow. The interactive TUI now shows the permission modal before a mutating tool runs; dismissing it with `Esc`/`q` denies (rather than falling through to the highlighted default). One-shot/`-p` runs are unchanged.

### Fixed

- **One-shot `agent -p` exits non-zero on total API failure** (#383): LLM retries no longer consume `--max-turns` slots, so a persistently failing provider now returns an error (non-zero exit) instead of silently exhausting the turn budget and exiting 0 with empty output. The retry warning now logs the actual error/status, the OpenAI-compatible provider honors the `Retry-After` header on 429, and unattended capacity-retries stay bounded by `max_turns` instead of looping forever.

### Changed

- **Commits authored by the agent no longer carry AI co-author trailers by default** (#416, disclosed late — see #435): the built-in system prompt now instructs the model not to add `Co-Authored-By` / "Generated with …" trailers to commits it creates unless the user or project rules explicitly request them. Previously the agent added an attribution trailer by default. Add a rule to your project instructions if you want trailers back.
- **`schedule_run_no_api_key` test is now hermetic** (#383): it strips every inherited `*_API_KEY` rather than three hardcoded names, so it no longer makes a real request (and spuriously passes/fails) on a machine with e.g. `OPENROUTER_API_KEY` exported. Development tooling; not part of the shipped binary.

## [0.25.2] - 2026-07-07

### Fixed

- **Streamed replies no longer lose their leading characters** (#381): the activity spinner cleared its line from a background task after a 400ms delay, overwriting text that had already streamed onto that row. `stop()` now clears synchronously before the first delta is written.
- **The input prompt survives terminal resize** (#381): after a resize the `❯` prompt was wiped and typed characters rendered bare at column 0 until `Ctrl+L`. A `SIGWINCH` watcher (Unix) now repaints the prompt on resize.
- **Text typed while a turn is streaming is no longer discarded** (#381): keystrokes entered mid-turn are carried over and pre-filled into the next prompt instead of being dropped when the turn ends.
- **The session turn counter is now cumulative** (#381): the footer, `/cost`, the exit summary, and the saved session previously showed `turn 1` every exchange while tokens and cost were session totals. The counter now accumulates across the session; the per-query `max_turns` budget is unchanged.
- **Empty submissions no longer restack the status divider** (#381): pressing `Enter` on an empty line or toggling `?` redraws the divider only when the turn counter advances.

## [0.25.1] - 2026-07-07

### Changed

- **Bumped `ignore` from 0.4.26 to 0.4.27** (#378).
- **Bumped `indicatif` from 0.18.5 to 0.18.6** (#379).

## [0.25.0] - 2026-07-03

### Added

- **`agent login`: sign in with your ChatGPT/Codex subscription in the browser** (#340). Runs the "Sign in with ChatGPT" OAuth flow (PKCE, loopback `localhost:1455/auth/callback`) and writes the session to `~/.codex/auth.json` — the same file the `codex` CLI uses, so the two share one session and no `codex` install is required. Mirrors `codex login`: exchanges the id_token for an `OPENAI_API_KEY` (best-effort) and records `auth_mode`. Then run agent-code on the subscription with `agent --auth-mode codex_chatgpt --model gpt-5.5`. The generic `services::oauth` service gained fixed-loopback-port, extra-authorize-param, and `id_token` support to drive it.
- **Broader `security-scan` language and vulnerability coverage** (#374): the deterministic selectors now span C#, Scala, Kotlin, Swift, Dart, and Elixir in addition to Python/JS/TS/Go/Rust/Ruby/Java/PHP/C/C++, and cover more vulnerability classes — prototype pollution, ReDoS, memory-safety (Rust `unsafe`, C unbounded buffer ops), integer narrowing, XXE, unescaped-output XSS, and per-language path-traversal / SSRF / command-injection / deserialization sinks. Vulnerable files in more languages now reach a MAP worker instead of being dropped before analysis.
- **CVE-recall benchmark for the security scanner** (#366): a new `crates/eval` benchmark (`--bench`) that measures scan recall against 50 real, git-verified post-cutoff CVEs across 16 languages, with a deterministic grader and an LLM-judge grader. Development tooling; not part of the shipped binary.
- **Whitespace-tolerant `FileEdit` fallback** (#373): when an exact match fails, `FileEdit` retries with a whitespace-tolerant match so edits are more robust to indentation differences.
- **Structured compaction summaries** (#371): context compaction now uses a structured template for its summaries.
- **Startup process hardening** (#369): the process applies additional hardening at startup.

### Changed

- **Faster session listing** (#372): session listing is backed by a rebuildable index.

### Fixed

- **Streaming usage and cost captured for OpenAI-compatible providers** (#375): token usage that rides on the finish chunk (as OpenRouter and some others send it) is now recorded, so token counts and the derived cost are no longer reported as zero. Cached prompt tokens are no longer double-counted against input.
- **`FileEdit` preserves the file's original line endings** (#370).
- **Sandbox fails closed when an enabled sandbox is unavailable** (#368) and **masks forbidden paths inside the Linux sandbox** (#367).
- **Installer claims the `agent` name and hardens directory handling** (#339).

## [0.24.0] - 2026-07-02

### Added

- **`agent security-scan`: whole-repo security scanning via Agentic MapReduce** (#335): a new subcommand that hunts exploitable vulnerabilities across an *entire* repository, built on a general-purpose Agentic MapReduce engine (`plan → shard → batch → map → reduce → gate`). Deterministic *selectors* (lexical patterns plus tree-sitter AST queries for Python and JavaScript) run over the whole tree with no model in the loop and drop files that produce no signals; parallel, strictly read-only MAP workers — confined by a permission read-scope to the scan target so a scan can neither modify the repository nor read outside it — investigate each shard and clear a false-positive gate; a reduce worker deduplicates, composes cross-shard attack chains, and prioritizes. Findings carry severity, confidence, and preconditions; output is JSON or Markdown; the process exit code gates CI on `--severity-threshold`, and reports *incomplete coverage* rather than a false clean when a worker fails. Diff-aware via an incremental cache (`--incremental`), provider-agnostic, and shipped with a docs guide and a hermetic test suite. Security scanning is the first *profile* on a task-agnostic engine.

- **`/help` now lists the input prefixes**: the in-REPL `/help` output has a new "Input prefixes" section documenting `! <cmd>` (shell), `& <prompt>` (background subagent), and `&/<skill>` (background workflow) — so these non-slash features are discoverable alongside the commands and skills.

- **Tab-completion for `/resume <id>`**: pressing Tab after `/resume ` lists your recent sessions (most recent first) with each session's label — so you can pick one to resume without recalling its UUID.

- **Provider-aware tab-completion for `/model <name>`**: pressing Tab after `/model ` completes the models for your *current* provider (Anthropic, OpenAI, xAI, Google, …), and tracks a provider switched mid-session. The model catalog is extracted to a shared `llm::provider::models_for_provider`, so the `/model` picker and its completion stay in sync.
- **Tab-completion for `/output-style <name>`** (and its `/style` alias): completes the installed style names — built-in plus any project/user styles — loaded fresh from the registry.
- **Tab-completion for `/color <theme>`**: pressing Tab after `/color ` completes the accepted theme names. The list is now shared between the command and the completer, so a suggested completion always validates.

- **Finished-task toast shows how to read the output**: when a background task (`bash … &`, a subagent, or `&/skill`) finishes, the completion toast now appends `/tasks output <id>` — so the task id is visible and you can copy the command straight to the prompt instead of running `/tasks` to find it.
- **Tab-completion for `/tasks` subcommands**: typing `/tasks ` and pressing Tab now completes the management subcommands (`list`, `output`, `kill`, `clear`) with short descriptions, so the task-management surface is discoverable from the keyboard.

## [0.23.0] - 2026-06-30

### Added

- **`/tasks clear` prunes finished tasks**: a new `/tasks clear` (aliases `clean`/`prune`) removes every finished (non-running) task from the list and deletes its journal + output files, so the background-task list no longer accumulates completed entries indefinitely. Running tasks are left untouched. New `TaskManager::clear_finished`.
- **`/` completion now includes skills**: typing `/` and pressing Tab completes matching skill names alongside built-in commands (commands first, then skills, deduplicated) — so user/project/bundled skills invocable as `/name` are discoverable the same way commands are, not just the hard-coded command list.
- **Tab-completion for `&/skill`**: typing `&/` and pressing Tab now completes skill/workflow names (project + user + bundled), scored against what you've typed — so the background-skills feature is discoverable from the keyboard instead of requiring you to remember slugs.
- **`&/skill` runs a skill as a background task**: prefixing a skill invocation with `&` (e.g. `&/review src/`) now resolves the named skill/workflow, expands its template with the given args, and runs it as a non-blocking background task — the first production trigger for the `LocalWorkflow` kind. It shares the `&`-prefix's subprocess runner, concurrency limiter, and completion surfacing, shows up as a `LocalWorkflow` in `/tasks`, and honors `security.disable_skill_shell_execution` (fenced shell blocks are stripped before the prompt reaches the subagent). Unknown/empty slugs report a clear error instead of launching an empty agent. Reuses #319's `resolve_workflow_prompt`; new `spawn_background_workflow`.
- **Interactive background-task management from `/tasks`**: the `/tasks` slash command now manages tasks, not just lists them. `/tasks output <id>` (aliases `out`/`log`/`logs`) prints a task's captured output and `/tasks kill <id>` (aliases `stop`/`cancel`) terminates a running one — both straight from the in-process `TaskManager`, with no LLM turn burned. Previously the only way to read or cancel a background task interactively was to ask the agent to call `TaskOutput`/`TaskStop`, costing a round-trip and tokens for information already held locally.
- **`LocalWorkflow` task executor**: the `LocalWorkflow` task kind now resolves a skill slug, expands its template (substituting `{{arg}}` from the task args), and runs it as a background subagent through the same path as `LocalAgent` — instead of returning `NotImplemented`. Unknown / empty / empty-expansion slugs surface a clear error, fenced shell blocks are stripped when `security.disable_skill_shell_execution` is set, and the subagent's output is persisted so completion surfacing and `TaskOutput` show real content. New `resolve_workflow_prompt` (unit-tested without spawning) and `TaskManager::write_output`.
- **`TaskCompleted` hook + hooks now receive their context**: a new `task_completed` hook event fires when a background task (a `bash … &` job or a spawned subagent) finishes and is surfaced, so automation can chain a follow-up, post to chat, or kick CI without polling `/tasks`. More broadly, **all** hooks now actually receive their event context — previously the documented context was built but never delivered. Shell hooks get it as a JSON line on **stdin** (the convention hook-based agents use) plus `AGENT_CODE_HOOK_CONTEXT` / `AGENT_CODE_HOOK_EVENT` / `AGENT_CODE_HOOK_TOOL` env vars; HTTP hooks get it as the request body (POST). This makes agent-code's hooks genuinely scriptable/open where the closed agents aren't.
- **Subagent concurrency cap**: background subagents (the `Agent` tool's `run_in_background` path and the `&`-prefix) are now bounded by a shared `AgentExecutionLimiter` (default 4) so a lead agent can't fan out an unbounded number of subprocesses and exhaust the machine. Spawns past the cap queue and start as running ones finish (the task is registered and visible to `/tasks` while it waits). `TaskManager::spawn_command` takes an optional limiter; `AppState`/`ToolContext` carry the shared instance. Killing a task while it is still queued behind the cap discards it without ever starting its process, and subagents adopted across a restart reserve a slot (released when their process exits) so new spawns can't exceed the cap on top of survivors.
- **Turn steering — inject input into a running turn**: typing during an in-flight turn and pressing Enter now queues that text as steered input; the agent loop drains it at the next iteration boundary and injects it as a user message before the following model call (so it reads as new user input, not a split tool-use/result pair). New `QueryEngine::steer_sender()` + a per-turn steering channel, and `TurnHandle::steer(...)` so a spawned/background turn can be steered without the engine lock. The interactive REPL's in-turn key watcher buffers typed input and confirms “steering queued” on Enter (Esc/Ctrl-C still cancel).
- **Spawnable turns with observable status** (engine groundwork for promotion/steering): the query engine now publishes a coalesced `TurnStatus` (`Idle` → `Running` → `Completed`/`Aborted`/`Errored`) on a `watch` channel from a single point in `run_turn_with_sink`, without changing the turn internals. A new `query::Session` wraps the engine in a shared async mutex and runs turns via `spawn_turn`, returning a `TurnHandle` that can be polled for status, awaited, or cancelled — even while the turn owns the engine lock (cancellation goes through a lock-free shared handle). Foreground behavior is unchanged; `StreamSink` remains the rendering path.
- **Durable background tasks with adopt-on-restart**: background tasks are now journaled to `~/.cache/agent-code/tasks/<id>.json` on every transition, recording the task's status and OS pid. On interactive startup the REPL adopts any tasks left by a previous session — a task whose process is gone is reclassified `Failed` ("interrupted by restart"), one whose process is still alive stays `Running` so it can be inspected and killed, and an unfinished completion surfaces exactly once. Previously all task state was lost when the process exited. New `TaskManager::with_persistence` / `adopt`, and a `pid` field on `TaskInfo`.
- **`&`-prefix background prompts and Agent `run_in_background`**: prefixing a REPL prompt with `&` now spawns it as a tracked background subagent task and returns to the prompt immediately, instead of running synchronously (the prior behavior was a stub). The Agent tool's long-declared `run_in_background` parameter is now honored — it registers a `LocalAgent` task and returns a handle right away rather than blocking. Both share a new `TaskManager::spawn_command` runner (captures output, killable process group) and a shared `build_subagent_command` helper; results surface automatically via the completion path below.
- **Background task completion surfacing**: the interactive REPL now reports background tasks (e.g. `bash … &`, subagent runs) as they finish, instead of leaving them invisible until `/tasks` is run. Each completion prints a one-line toast, fires a desktop notification, and injects a synthetic `is_meta` result message so the agent can reference the output on its next turn. A new `services::task_surface` module renders the injected `<task …>` envelope. Completions are de-duplicated by a new `notified` flag on `TaskInfo` so each surfaces exactly once.

### Fixed

- **Adopted background tasks could be orphaned or overwritten after restart**: two follow-ups to durable task adoption. (1) `TaskManager::kill` now falls back to signalling the recorded process group by pid when a task has no in-process cancellation handle — so a task *adopted* across a restart (whose original spawner is gone) is actually terminated instead of just marked `Killed` while its process keeps running. (2) `adopt()` now advances the task-id counter past every recovered id, so a newly allocated same-prefix task can no longer reuse an adopted id and overwrite its record, journal, and output.
- **Killing a background task left the process running**: `TaskManager::kill` previously only flipped a status field, orphaning the underlying process (and its children). Shell tasks now register a cancellation handle; `kill` terminates the live process — on Unix the entire process group, so descendants are not orphaned — and a status-only `Killed` is preserved against a racing natural exit.

### Changed

- **npm releases now publish via OIDC trusted publishing with provenance**: the `@avala-ai/agent-code` npm package is published through a GitHub Actions trusted publisher (OpenID Connect) instead of a long-lived `NPM_TOKEN`, and ships a signed build-provenance attestation (`npm publish --provenance`). No release secret to leak, and installers can verify the package was built from this repo's tagged release workflow.

## [0.22.1] - 2026-06-01

### Fixed

- **Setup wizard silently corrupted API keys with special characters** (#288): the first-run wizard wrote `config.toml` by hand-formatting the TOML, so a pasted key containing `\` was mangled (`\b` decoded to a backspace) and a key containing `"` made the file unparseable. Either way the key was effectively "forgotten" on the next launch even though setup appeared to succeed — common on OpenAI-compatible "Other" endpoints with non-standard tokens. The wizard now serializes through the `toml` crate (correct escaping), writes atomically with owner-only (`0600`) permissions since the file holds a secret, and surfaces save failures instead of swallowing them.

### Changed

- **Bumped `tokio` from 1.52.2 to 1.52.3** (#287).
- **Bumped `tree-sitter` from 0.26.8 to 0.26.9** (#289).
- **Bumped `assert_cmd` from 2.2.1 to 2.2.2** (#286).

## [0.22.0] - 2026-05-05

### Added

#### Service layer (Phase 8.12)

- **OAuth 2.0 + PKCE service** (#277): provider-agnostic auth flow with loopback redirect handler, mandatory state-parameter binding (rejects callbacks missing `state`), HTTPS endpoint enforcement (loopback exception only when explicitly opted in), transient-vs-terminal classification of refresh failures (only `invalid_grant`/`invalid_client`/401-no-body delete cached creds; `429`/`503`/`408` and unparseable bodies are transient), browser launcher waits on the opener's exit status, file-backed `CredentialStore` with `Debug` redaction. RFC 4231 HMAC vectors covered in tests.
- **Policy / rate-limit service** (#278): central admission control over per-minute / per-hour / per-day request and token caps plus a configurable concurrency cap, all opt-in via `[limits.<provider>]` settings. The semaphore permit is now acquired before the sliding-window record so that a future cancelled while queued releases without consuming quota.
- **Cross-platform desktop notifier** (#280): per-platform paths via `osascript` (macOS), `notify-send` (Linux), and `New-BurntToastNotification` (Windows). Spawn-only with one-shot reapers (no zombies, no call-site latency); guards against missing Tokio runtime by falling back to a std-thread reaper. Recording test mode for assertions.
- **Rotating tips surface** (#281): 15 bundled markdown tips embedded via `include_str!`, frequency-controlled (1 per 5 sessions, 30-day per-id repeat window with exhaustion reset), `show_after_session` gating for first-run quietness. New `/tips`, `/tips dismiss <id>`, `/tips off`, `/tips on` slash commands. Persisted state at `<agent-config>/tips_state.json` via the existing atomic-write helper.
- **Opt-in settings-sync service** (#279): backup/restore settings under a passphrase. Pluggable `SyncBackend` trait with a `LocalFsBackend` (atomic writes + path-traversal rejection) and a stubbed HTTP backend. HMAC-SHA-256 (RFC 2104) integrity tag and verifier — replaces the original SHA-256 length-extension-vulnerable construction. Per-snapshot random salt mixed from two UUIDv4 draws + monotonic nanos. Frame magic `agscv2` so v1 frames are rejected. Encryption is gated behind `encryption_enabled` (default off) until an AEAD primitive lands; a `tracing::warn!` fires every push/pull while plaintext.

#### Subagent UX (Phase 8.10 — first slice)

- **`SubagentColorManager`** (#282): assigns each spawned subagent one of 8 stable theme slots (`subagent_red`, `_blue`, `_green`, `_yellow`, `_purple`, `_orange`, `_pink`, `_cyan`) deterministically by insertion order, wraps after 8, idempotent per id. Threaded through `AppState` → `ToolContext` → `TaskContext` so the Agent tool and `LocalAgentExecutor` share one allocation table. Subagent id and color propagated to children via `AGENT_CODE_SUBAGENT_ID` / `AGENT_CODE_SUBAGENT_COLOR` env vars. `/tasks` paints `LocalAgent` rows with the assigned color.

### Changed

- **Bumped `tokio` from 1.52.1 to 1.52.2** (#284).

### Fixed

- **CI Format gate**: a multi-line `tracing::debug!` in `services::notifier` was inlined to a single-arg form per rustfmt's width preference (#283).

### Security

- **OAuth state-parameter mandatory** (#277): callbacks missing `state` are rejected with HTTP 400, preventing CSRF-style code injection.
- **OAuth credentials preserved on transient refresh failure** (#277): `429`/`503`/`408` and unparseable non-401 bodies no longer trigger credential deletion. Only `invalid_grant`/`invalid_client`/401-no-body are terminal.
- **OAuth HTTPS enforcement** (#277): authorization and token endpoints must use `https://` unless `allow_insecure_local` is set AND the host is loopback. Validated at `OAuthProviderConfig` construction; `OAuthService::new` returns `Result`.
- **OAuth browser launcher exit-status** (#277): non-zero exit from the opener now surfaces as `BrowserLaunchFailed` with the exit code, instead of timing out on the loopback after 5 minutes with a misleading error.
- **Settings-sync HMAC**: replaced `SHA-256(secret || msg)` (vulnerable to length-extension forgery) with HMAC-SHA-256 per RFC 2104 (#279).
- **Settings-sync passphrase wipe**: the heap bytes that backed the original passphrase `String` are zeroed in place before consuming the config (#279).
- **Policy-quota leak on cancellation** (#278): the concurrency permit is now acquired before recording in the sliding windows, so a future cancelled while queued does not consume request/token quota.
- **TUI bridge handles `AnsiValue`** (#274): the 256-color downgrade path's `Color::AnsiValue(n)` output now maps to `ratatui::style::Color::Indexed(n)` instead of falling through to `Color::Reset`. Restores accent / muted / success / error / warning rendering on terminals that take the downgrade path (Apple Terminal, screen/tmux-256color, `NO_COLOR` users).

## [0.21.1] - 2026-05-04

### Fixed

- **Version sync** (#270): the v0.21.0 tag was applied before the workspace version bump landed in `main`, so `crates/{lib,cli,eval}/Cargo.toml`, `Dockerfile`, and `npm/package.json` continued to read `0.20.0`. v0.21.1 corrects the drift; source-equivalent to v0.21.0.

## [0.21.0] - 2026-05-04

### Added

#### New model-callable tools

- **Cron and remote-trigger tools** (#254): `CronCreate`, `CronList`, `CronDelete`, and `RemoteTrigger` expose the existing `crates/lib/src/schedule/` storage and executor as model-callable surfaces. Routine names are validated at the store layer (defense-in-depth, not just at the tool boundary); `RemoteTrigger` runs in its own process group via `setsid` so grandchildren get reaped on timeout/cancel; writes go through `O_NOFOLLOW`-style atomic rename so a pre-planted symlink can't redirect writes outside the schedules dir.
- **Brief, Config, McpAuth tools** (#259): `Brief` files structured research handoffs with attachment-path canonicalization (rejects `..` traversal, symlink escape, bidi/zero-width/BOM/format codepoints in title/question/context). `Config` reads/writes a deliberately narrow allow-list of user-tunable settings via `crates/lib/src/config/supported_settings.rs`; security-sensitive sections (`permissions.*`, `security.*`, `sandbox.*`, `hooks.*`, `mcp_servers.*`, `*api_key*`) are rejected with separator-aware lowercase normalization. `McpAuth` re-triggers the auth flow for a configured MCP server, fail-closed on `McpAuthKind::Unknown`.

#### First-run onboarding and theme system

- **First-run onboarding** (#265): welcome banner with an ASCII monogram, 7-option theme picker (`Auto` + dark/light × `{default, colorblind, ANSI-only}`), and a live diff preview that re-renders in the highlighted theme's colors as the cursor moves. First-run sentinel at `~/.config/agent-code/.onboarding-complete`. Skips automatically when stdin/stdout aren't both TTYs (`--prompt`, `--serve`, `--acp`, subcommands). `/theme` reuses the same picker mid-session.
- **Accessibility-friendly themes**: `dark-colorblind`/`light-colorblind` on the Okabe-Ito palette safe for protanopia/deuteranopia/tritanopia, and `dark-ansi`/`light-ansi` restricted to the 16 standard ANSI codes for terminals without truecolor.
- **OSC 11 terminal theme detection** (#268): `Auto` mode queries the terminal background via `OSC 11 ?` and classifies dark vs light using the BT.709 relative-luminance formula (`L = 0.2126·r + 0.7152·g + 0.0722·b`, threshold > 0.5). Eliminates the silent fallback to dark on terminals (Ghostty, kitty, Alacritty, recent iTerm2) that don't set `COLORFGBG`. DA1-sentinel (`CSI c`) pattern terminates the OSC query batch without arbitrary timeouts. `is_tty()` gate prevents poisoning headless surfaces.

#### Plugin marketplace and extensibility

- **Plugin marketplace MVP** (#262): native `plugin.toml` loader, plus adapters for two adjacent plugin formats — claude-style (`.claude-plugin/plugin.json` with sibling `commands/`, `agents/`, `skills/`, `hooks/` dirs and `.mcp.json`) and codex-style (`config.toml` with `[mcp_servers.*]` entries plus `prompts/*.md`). New `/plugin {list, install, enable, disable, remove}` commands. Built-in plugin slot (currently empty). Per-project enable/disable persists to `<project>/.agent/plugin-settings.toml` via the new atomic-write helper.
- **Disk-loaded output styles** (#256): markdown style files at `<project>/.agent/output-styles/*.md` and `~/.config/agent-code/output-styles/*.md`. Frontmatter schema: `name`, `description`, optional `applies_to`. Disk styles override built-ins on id collision; `applies_to: [main|subagent]` filters at apply time; subagent style propagation via `AGENT_CODE_DISK_OUTPUT_STYLE` env var. Prompt cache key includes a 12-byte SHA-256 prefix of style content so in-session edits invalidate correctly.
- **Team-memory layer** (#257): version-controlled `<project>/.agent/team-memory/` directory, read-only to the model and writable only via the explicit `/team-remember` slash command. The "read but not silently write" invariant is enforced through `PermissionChecker` (which now carries `project_root`), blocking `FileWrite`/`FileEdit`/`MultiEdit`/`NotebookEdit` and Bash redirections from team-memory paths. `MEMORY.md` link targets are validated against traversal and symlink leaves; `rebuild_index` produces byte-stable output.

#### Configuration and infrastructure

- **Settings migrations framework** (#255): forward-migration runner with numbered migrations (`crates/lib/src/config/migrations/`), wired into `Config::load_inner` for every layer (user, project, project-local). Atomic writes via `tempfile::NamedTempFile` with mode preservation (0600 secrets stay 0600), parent-dir fsync on POSIX, `MoveFileExW`-backed atomic replace on Windows. Profile loader (`services/profiles.rs`) routes through migrations. Seeded with `v0→v1` (stamp version) and `v1→v2` (consolidate `api.token` into `api.api_key`).
- **`Tool::validate_input` trait method** (#259): runs before `PreToolUse` hooks and `check_permissions`, so disallowed tool inputs short-circuit before any audit log entry or permission prompt fires. `ConfigTool` overrides it for the allow-list preflight; `BriefTool` overrides it for control + invisible-format codepoint rejection.
- **`config::atomic::atomic_write_secret`** (#259): shared mode-preserving atomic-write helper used by ConfigTool, plugin settings, the onboarding sentinel, and other secret-bearing files.
- **`config::agent_config_dir()`** (#267): cross-platform helper that honors `XDG_CONFIG_HOME` on every platform (falling back to `dirs::config_dir().join("agent-code")`). All 15 call sites of `dirs::config_dir()` rerouted through it; fixes Windows behavior where `dirs::config_dir()` ignores `XDG_CONFIG_HOME`.

#### Task model

- **Task model variants** (#263): `TaskKind` enum (`LocalShell | LocalAgent | LocalWorkflow | MonitorMcp | RemoteAgent | Dream`), tagged `TaskPayload`, per-kind `TaskExecutor` trait + registry. `LocalShellExecutor` wraps the existing path; `LocalAgentExecutor` delegates to `AgentTool` (no duplication); `RemoteAgentExecutor` stubs to `RemoteTrigger`; `LocalWorkflow`/`MonitorMcp`/`Dream` are `NotImplemented` with TODOs. Surfaced in `/tasks`, `TaskList`, `TaskGet`.

#### Roadmap

- **Phase 8** (#253, #260, #266): "Extensibility, Surfaces, and Orchestration" added to `ROADMAP.md` covering plugin marketplace, output styles, bundled skills, settings migrations, cron tools, multi-surface host, swarm mode, additional model-callable tools, bash tool hardening, fork/resume, team-memory, service fill-in, task variants, cloud-runtime mode, and the new 8.15 theme-detection follow-ups (8.15.1 OSC 11 detection landed; 8.15.2-5 still open).

### Changed

- **Bash tool: unified protected-path enforcement** (#258): split safety logic into named modules (`bash_security`, `command_semantics`, `read_only_validation`, `sandbox_decision`, `sed_edit_parser`, `sed_validation`) and added `bash/protected_paths.rs` — a single destination-operand checker covering writers (`cp`, `mv`, `tee`, `dd`, `install`, `ln`, `rsync`, `truncate`), all redirection forms (`>`, `>>`, `&>`, `2>`, etc.), recursive shells (`bash -c`, `sh -c`, `eval`) up to depth 3, and an interpreter heuristic (`python -c`, `node -e`, `perl -e`, `ruby -e`). Closes the gap where non-sed writers could bypass the FileEdit permission gate.
- **`dangerouslyDisableSandbox`** (#258): no longer skips destructive-pattern or protected-path validation. The flag now affects only whether the command runs inside the sandbox vs outside, not whether validation runs.
- **Read-only validation handles redirections** (#258): output redirections (`>`, `>>`, heredoc-to-file, process substitution) now classify as `Mutating` regardless of the base command.
- **Sed parser handles attached and clustered forms** (#258): `sed --in-place=.bak`, `sed --expression=ARG`, `sed -eSCRIPT`, `sed -fFILE`, and clustered short flags (`-Ei`, `-nEi`, `-Eie`) all route through the FileEdit permission path.
- **Concurrent config writes serialized** (#259): read-modify-write critical sections take an exclusive `fs2`-backed lock on a sibling `settings.toml.lock` so racing writers can't lose updates.
- **Test environment isolation** (#259): shared `EnvGuard` / `ENV_LOCK` in `crates/lib/src/test_support.rs` for any test that mutates `HOME`, `XDG_CONFIG_HOME`, or other env vars; replaces ad-hoc local locks across tests.

### Fixed

- **Windows compile**: `child_pid` binding is now cross-platform (#261); `backup_rotation_does_not_run_when_atomic_write_fails` is `#[cfg(unix)]`-gated (#264).
- **Windows runtime tests** (#267): profile loader test uses shared `EnvGuard`; sed-validation deny-substring uses platform-appropriate path separators; brief attachments test uses `C:\Windows\System32\drivers\etc\hosts` instead of `/etc/hostname`; `XDG_CONFIG_HOME` honored on Windows via the new `agent_config_dir()` helper.
- **Symlink TOCTOU in atomic config writes** (#259): unguessable temp file names via `tempfile::NamedTempFile::new_in` defeat planted-symlink attacks against deterministic `.tmp` paths.
- **File mode leak** (#255, #259): config rewrites preserve the original file mode (or default to `0o600` for new secret-bearing files), so a `0o600` settings file can't become world-readable on rewrite.
- **Missing parent-dir fsync** (#255, #259): atomic writes now `fsync` the parent directory after `rename` for crash-durable replacements on POSIX.
- **Non-deterministic memory merge** (#257): `merge_scoped_files` replaced `HashMap::into_values()` with `BTreeMap` plus an explicit `(scope_priority, path)` sort, so the resulting `memory_files` Vec is byte-stable across loads.
- **Path traversal in cron tools** (#254): `cron_delete`, `remote_trigger`, and the underlying `ScheduleStore::path_for` validate routine ids; `validate_schedule_name` is the single source of truth at the store layer.
- **Path traversal in team-memory delete** (#257): `delete_team_memory` validates the filename and runs `ensure_path_within` (canonicalize + prefix check) before any fs op.
- **`MEMORY.md` link traversal** (#257): `load_referenced_files` rejects `..` segments, absolute paths, and symlink leaves so a poisoned team-memory index can't read files outside the memory dir.
- **Profile loader bypassed migrations** (#255): `services::profiles::load_profile` now routes through `migrations::load_and_migrate_toml`, so old `<config_dir>/agent-code/profiles/<name>.toml` snapshots with `api.token` are upgraded and rewritten on disk.
- **Output styles**:
  - **Resolution order** (#256): `/output-style` checks the disk registry before built-in aliases, so a project `default.md` actually overrides the built-in.
  - **`applies_to` enforcement** (#256): a style with `applies_to: [subagent]` no longer leaks into main-agent prompts.
  - **Cache busts on edit** (#256): prompt cache key includes a content hash, so in-session edits to the active style file are picked up by `/reload`.
  - **Subagent propagation** (#256): `Agent`-tool spawned children inherit the active disk style via `AGENT_CODE_DISK_OUTPUT_STYLE`; previously the subagent half of `applies_to` was dead at the subprocess boundary.

### Security

- **Team-memory read-only invariant enforced** (#257): the predicate was previously cosmetic — `is_team_memory_path` was only consulted in the background extraction skip path, while `FileWrite`, `FileEdit`, `MultiEdit`, `NotebookEdit`, and Bash redirections could all silently write to `<project>/.agent/team-memory/`. Now blocked at the permission layer.
- **Bash bypasses for protected dirs** (#258): non-sed writers (`cp`, `mv`, `tee`, `dd`, etc.), shell redirections, recursive shells, and inline interpreter source can no longer reach `.git/`, `.husky/`, `node_modules/`, or system paths.
- **`McpAuthKind::Unknown` fails closed** (#259): a future auth marker that's parsed but unsupported now returns `ToolResult::error`, not a non-error result the model could be tricked into trusting.
- **Pre-validation runs before audit hooks** (#259): inputs that fail `Tool::validate_input` are rejected before `PreToolUse` hooks see them, so audit pipelines no longer log disallowed `Config` keys or attachment-traversal attempts.
- **Broader Unicode rejection in user-facing inputs** (#259): bidi controls (`U+202A`–`U+202E`), zero-width chars (`U+200B`–`U+200F`), BOM (`U+FEFF`), and Unicode format codepoints rejected in `Brief` title/question/context to prevent rendered-output spoofing.

### Removed

- *(none)*

## [0.20.0] - 2026-04-27

### Added

- **Codex ChatGPT auth** (#248): new `auth_mode = "codex_chatgpt"` / `--auth-mode codex_chatgpt` path that reuses an existing `codex login` session from `$CODEX_HOME/auth.json` or `~/.codex/auth.json` instead of requiring an `OPENAI_API_KEY`. The provider refreshes Codex OAuth tokens while preserving unknown auth-file fields and routes this mode through the ChatGPT Codex Responses backend.

### Changed

- **Dependency refresh** (#247): bumped `rustls-webpki` from 0.103.10 to 0.103.13.

## [0.19.0] - 2026-04-24

### Added

#### Hook system — lifecycle surface expansion

- **`pre_tool_use` veto** (#243): a pre-tool-use hook that exits non-zero now blocks the tool call. The model receives a synthetic error carrying the hook's stderr as the reason, and the denial is recorded on the existing `DenialTracker` so audit pipelines pick it up uniformly. `HookResult` gains a dedicated `stderr` field so block reasons stay separate from stdout.
- **`error` event** (#241): fires when a turn exits unrecoverably (e.g. LLM call failure after retry + compaction). Context carries `session_id`, `turn`, `stage`, `message` — pagers and failover automation can listen without grepping stderr.
- **`permission_denied` event** (#242): fires per blocked tool call, whether blocked by a configured rule or the interactive user prompt. Context carries `tool`, `tool_use_id`, `reason`, `input_summary`, `timestamp`. Batched once per turn, respects `tool_name` hook scoping, and the engine tracks a high-water mark so eviction in the 100-record ring buffer can't cause double-fires.

#### Configuration surface

- **`api_key_helper`** (#236): a shell command whose trimmed stdout becomes the session API key. Runs only when no static key was resolved from file or env — intended for short-lived tokens from vault / 1Password / `aws sts`. Helper errors are categorized (`SpawnFailed` / `NonZeroExit` / `InvalidUtf8`) and only the category string is logged, so subprocess output (which might carry the key) never leaks into diagnostics.
- **`.agent/settings.local.toml`** (#234): new gitignored overlay layer that sits on top of the shared `settings.toml`. Intended for machine-specific or developer-local overrides without mutating the committed file. Walks independently from `settings.toml` so a repo-root shared config and a crate-local overlay can live at different ancestor levels.
- **Hierarchical `AGENTS.md` discovery** (#233): the memory loader now walks from the session cwd up to the repo root (nearest `.git` ancestor), loading every `AGENTS.md` / `.agent/AGENTS.md` / `CLAUDE.md` / `.claude/CLAUDE.md` along the way in outermost→innermost order. In a monorepo a sub-package's `AGENTS.md` now composes with the repo-root one instead of the loader only seeing the cwd-level file.
- **`[session] cleanup_period_days`** (#239): opt-in pruning of session JSON files under `~/.config/agent-code/sessions/`. Files whose `updated_at` is older than N days are deleted at REPL startup. Strictly-less-than boundary, unparseable timestamps are kept, `Some(0)` is a deliberate no-op sentinel, non-JSON files are skipped entirely.
- **`[ui.statusline]`** (#238): customizable between-turn status divider. `enabled = false` suppresses it; `template` swaps the built-in layout with a `{model}`/`{turn}`/`{tokens}`/`{cost}`/`{cwd}`/`{session_id}` format string. Unknown placeholders pass through verbatim so forward-compat templates degrade gracefully.

#### CLI commands

- **`/tasks`** (#240): now lists in-process background tasks directly from the local `TaskManager` instead of bouncing through an LLM turn. Runtime math is factored into a pure `format_task_list(tasks, now)` helper so the table rendering is unit-testable without a tokio runtime.
- **`/tools`** (#231): lists every tool available in the current session (built-ins + MCP + subagents).

#### MCP

- **`McpClient::reconnect_with_backoff`** (#235): exponential-backoff reconnect (1s → 2s → 4s → 8s → 16s → 30s cap, clamped against `u32::MAX` attempt counts). A transient subprocess exit or network hiccup no longer tears down the whole agent loop.

#### Diagnostics

- **`/doctor` deeper config validation** (#237): uses the same ancestor walk the loader uses (so a sub-crate session in a monorepo sees the repo-root `settings.toml`); reports `settings.local.toml` overlay; runs a per-file TOML parse so syntax errors surface immediately; detects unknown top-level sections against an allow-list (catches typos like `[permisions]` that `#[serde(default)]` would otherwise silently ignore); warns when multiple provider API-key env vars are set.

### Changed

- **`HookResult` extended with `stderr`** (#243): shell hooks now capture subprocess stderr into a dedicated field. Existing consumers continue to work — the struct is `Default + Clone`.

## [0.18.0] - 2026-04-23

### Added

#### Session navigation commands

- **`/history`** (#209): shows recent user prompts in the current session with turn numbers. `/history 20` expands the window; default is 10.
- **`/redo`** (alias `/again`, #210): resubmits the most recent real user prompt as a new turn. Skips tool results and compact summaries so the resubmitted text is always something the user actually typed.
- **`/rewind N`** (alias `/undo`, #213): undoes the last N turns (default 1). Replaced the ad-hoc pop loop with a per-turn truncation algorithm that defines a turn as *the most recent real user prompt + everything after it*. Tool results and compact summaries are no longer treated as prompt boundaries, so a session whose tail is a tool result can't be mis-truncated and a compacted session can't be rewound past its summary.
- **`/info`** (#211): one-page snapshot of session state — session id prefix, cwd, additional tracked dirs, model (+ fast model if configured), base URL, turn count, token totals, cost, message count, mode flags (plan/brief/style/fast/sandbox), OS/arch/shell, MCP server count, hook count.
- **`/search <substring>`** (alias `/find`, #212): greps the entire session (text, thinking, tool use, tool results) for a case-insensitive substring and prints up to 20 matches with ±40-char snippets. Character-boundary-aware so multi-byte glyphs don't panic.
- **`/files`** (#201): shows files the session has touched.
- **`/session`** (#204): interactive picker to resume a saved session.
- **`/open <path>`** (#208): opens an existing file in `$VISUAL` or `$EDITOR` without leaving the REPL.
- **`/debug-tool-call`** (aliases `/dtc`, `/last-tool`, #205): inspects the last tool call (or all of them with `list`) — name, input JSON, result text, error state.
- **`/transcript`** (#199): alias for `/scroll` with in-viewer substring search.

#### REPL productivity

- **`/fast`** (#200): toggles between the main model and a configured cheaper/faster model for the rest of the session.
- **`/sandbox on|off|toggle`** (#202): changes the process-level sandbox state at runtime without restarting.
- **`/brief`** (#188): terse-response mode — injects a top-of-prompt directive capping assistant replies.
- **`/output-style`** (#192): swaps preset response voices (concise, explanatory, learning).
- **`/copy`** (#190): copies the last assistant reply to the system clipboard.
- **`/editor`** (#194): composes a prompt in `$EDITOR` / `$VISUAL` — useful for multi-line prompts.
- **`/reload`** (#189): rescans on-disk extensions (skills, rules, agents, hooks, MCP) and drops the cached system prompt so the next turn picks them up.
- **`/tag`** (#180): multi-label filtering for saved sessions.
- **`/keybindings`** (#183): lists REPL shortcuts and points at the override file path.
- **`/ctxviz`** (#191): per-category context breakdown (system prompt, history, tool defs, etc.).
- **`/tokens`** (#174): estimates token count for an arbitrary string.
- **`/install-github-app`** (#181): walks the user through installing and authenticating the `gh` CLI so PR-related commands work.
- **`/thinkback-play`** (#182): replays extended-thinking blocks in sequence from a recent assistant turn.
- **`/skill validate`** (#175): lint-only pass on a skill file — catches malformed YAML frontmatter, missing fields, invalid invocation patterns.
- **Fuzzy command completer** (#195): alias + substring matching in the tab-completion menu.
- **`@path` tab-completion** in REPL input (#198).
- **Richer `?` help panel** with current-session context (#197).
- **User-facing warning registry + startup banner** (#196): surfaces config warnings users would otherwise never notice.

#### Hook system

- **`pre_compact` event** (#206): fires before `/compact` or auto-compaction mutates history, with message count + estimated tokens to be freed. Hooks can archive or snapshot before older messages are replaced.
- **`post_compact` event** (#218): fires after compaction finishes with the *realized* outcome (messages before/after, actual tokens freed). Audit hooks can now pair the estimate with the ground truth across all three compaction paths (microcompact, LLM, context collapse).
- **`session_start`, `session_stop`, `user_prompt_submit`** wired (#214): these events were declared in the schema, listed by `/hooks`, and documented — but never actually fired from the agent loop. Wired in the CLI one-shot path (including before `std::process::exit`), the REPL path, and the scheduled-task executor.
- **`pre_turn`, `post_turn`** events (#185, roadmap 7.28).
- **`/hooks preview <event>`** (#216): lists which configured hooks would fire for a given event. Catches misspelled event names in `settings.toml` — a misspelled event silently deserializes as a hook that never matches anything at runtime. Accepts both canonical `snake_case` and hyphenated/mixed-case forms.

#### Structured JSONL output

- **`turn_start` event** (#217): bookend matching `turn_complete`. Consumers can now render real-time turn progress without racing the first `text_delta` or `tool_call`.
- **`warning`, `compact` events** (#215): previously only stderr plain text — now also emitted as structured JSONL on stdout so automation doesn't lose signal on budget warnings, rate-limit backoffs, and autocompaction.
- **`permission_denied` event** (#219): first-class envelope for policy-blocked tool calls. Detects both shapes emitted by the executor (policy Deny with reason, user Deny at interactive prompt) so consumers no longer have to grep `tool_result.output` for a literal string to distinguish policy violations from genuine tool errors.

#### Tools, agents, rules

- **Monitor tool** (#184): polls background tasks (logs, progress, status) without busy-waiting.
- **Project rules** from `.agent/rules/*.md` (#186): per-project behavioral rules auto-loaded into the system prompt.
- **Per-subagent permission sets** (#187): subagents can be spawned with a scoped permission overlay instead of inheriting the parent's full permissions.

#### Bundled skills

- **`/passes`** (#203): multi-pass planning loop.
- **`loop` skill** (#177): idiomatic iterate-until-done recipe.
- **`verify` skill** (#176): run-the-lint-and-test-gate recipe.
- **`ultrareview` skill** (#178): multi-agent cloud review of the current branch.
- **`commit-push-pr` skill** (#173): safe commit + push + PR-create workflow.

### Changed

- **Compatibility matrix added** (#179, roadmap 1.10): explicit matrix of supported platforms, Rust versions, and feature flags in the docs reference.

### Fixed

- **Windows CI Test job** (#193): unblocked on every PR — previously failed intermittently due to a platform-specific issue.

## [0.17.0] - 2026-04-22

### Added

- **`/pentest` bundled skill** (#137): five-phase white-box penetration test workflow (recon → slice → vuln analysis → exploit-or-discard → report) with a proof-of-concept gating policy — findings without a reproducible PoC are demoted to INFO or dropped. Runs entirely in-session against a target directory and writes a severity-grouped markdown report.
- **`/effort` command** (#150): rates task complexity XS/S/M/L/XL with a one-line justification and top 2 risks. No-arg form rates the task currently being discussed; `/effort <task>` rates a supplied description.
- **`/break-cache` command** (#151): forces the next outgoing request to skip the prompt cache so the cache prefix is rebuilt. One-shot flag on `AppState`, consumed after the next request. Useful for mid-session config changes or debugging cache behavior.
- **`/heapdump` command** (#152, hidden from `/help`): writes a best-effort process memory snapshot (VmRSS / VmSize / VmPeak / per-segment on Linux; `ps -o rss,vsz` on macOS) to a timestamped file under the data directory.
- **`/btw` command** (#153): quick-capture note to user memory without going through the model. Writes a timestamped markdown file with slugified filename and updates `MEMORY.md` index.
- **`/rename` command** (#154): attaches a human-readable label to the current session. Surfaced in `/sessions` listings; empty arg clears the label. New `label: Option<String>` on `SessionData`, serde-defaulted for backward compat.
- **`/add-dir` command** (#155): tracks additional directories alongside cwd in the session's working set. Injected into the system prompt under `# Environment`. Paths are canonicalized on add. Forms: list, add, `--remove <path>`, `--clear`. Session-scoped (not persisted).
- **`remember` bundled skill** (#156): saves an insight to user memory using the two-step write discipline (file + MEMORY.md index) with correct type classification.
- **`stuck` bundled skill** (#157): forces the agent to name the shared assumption behind failed attempts, propose two different approaches, and take one concrete step without retrying what already failed.
- **`simplify` bundled skill** (#158): review-then-simplify pass on the current diff — flags dead weight (unused imports, premature abstractions, speculative error handling, defensive copies, comments restating code).
- **`/thinkback` command** (#159): surfaces the model's extended-thinking blocks from a recent assistant turn. `/thinkback` shows the latest; `/thinkback <n>` walks back N turns (1 = latest).
- **`/usage` command** (#160): per-turn token timeline table (model, input, output, cache read, cache write) plus a cache-hit-rate hint. Complements `/cost` which aggregates.
- **`batch` bundled skill** (#162): applies the same change across multiple git worktrees — one worktree per target, test+lint gate per target, first failure stops the run.
- **`skillify` bundled skill** (#163): extracts the productive workflow from the current session into a reusable `.agent/skills/<name>.md` file with YAML frontmatter and imperative numbered steps.
- **`/pr-comments` command** (#164): fetches inline + issue comments on a PR via `gh`, groups them into (unresolved / action-requested / resolved), and produces a triage list with file:line, author quote, and suggested response or fix per item.
- **`/autofix-pr` command** (#165): checks out a PR in an isolated worktree, detects the toolchain, runs the lint + test gate, applies minimal fixes with re-verification after each, commits, and pushes back. Never force-pushes, never skips hooks, never modifies tests to make them pass.
- **`/perf-issue` command** (#166): report-only performance regression audit on the current diff (or named target). Looks for N+1 queries, missing indexes, sync I/O on hot paths, allocation hotspots, quadratic algorithms, cache invalidation bugs, unbounded growth, and sync-in-async patterns.
- **`/env` command** (#168): lists the environment variables agent-code actually reads — config overrides, 12 provider-native API keys, runtime/logging, shell context. Secrets (`*_API_KEY` / `*_TOKEN` / `*_SECRET`) displayed as `(N chars, ends in …xxxx)` so the user can confirm the right key is set without leaking it in a screenshare.
- **`backport` bundled skill** (#169): cherry-picks a commit or PR onto one or more release branches, each in an isolated worktree. Mechanical conflict resolution only; anything requiring judgment stops on that branch. Pushes to `backport/<source>-onto-<target>` and opens linked PRs.
- **`/issue` command** (#170): drafts a GitHub issue from session context — symptom, reproduction, expected/actual, environment, investigation findings — and opens it via `gh issue create` after user approval. Strips credentials from log excerpts before submission.
- **Configuration profiles** (#171): new `services::profiles` module plus `/profile save|load|list|delete|help` command. Profiles are full `Config` snapshots stored as `<config_dir>/agent-code/profiles/<name>.toml`; loading replaces the runtime config wholesale (no merge). Name validation rejects path escapes, shell metachars, and oversize names so a malicious name can't write outside the profiles dir.

### Changed

- **Docs synced** (#167): README command count 52 → 65 and bundled skill count 18 → 25 (after all Wave 1-3 additions). `ROADMAP.md` §2.1 expanded with 5 new skills; new §3.6 Productivity Commands and §3.7 PR-Workflow Commands sections marked Done. `docs/reference/commands.mdx` (+ mdBook mirror) gained rows for 11 new commands across Session / Context / Git / Diagnostics / Memory sections. `docs/extending/skills.mdx` (+ mdBook mirror) updated with the full 25-skill table.

### Fixed

- **Tarpaulin coverage flake** (#161): switched `cargo tarpaulin` to `--engine llvm` in CI. The default ptrace engine raced with tokio's child-process reaper on cancellation tests, producing spurious ECHILD / multi-terabyte allocation failures. LLVM engine uses source-based coverage with no ptrace.

## [0.16.1] - 2026-04-18

### Fixed

- **Release binary segfault on systems with glibc < 2.39** (#134): pinned Linux release builders from `ubuntu-latest` to `ubuntu-22.04` (glibc 2.35) so the published binaries don't pick up weak `pidfd_spawnp`/`pidfd_getpid` symbols from GLIBC_2.39 that resolve to NULL and segfault when tokio spawns a subprocess on Ubuntu 22.04, Debian 12, RHEL 9, and similar distros.

## [0.14.0] - 2026-04-06

### Added

- **Cross-platform Flutter client** with WebSocket JSON-RPC backend: desktop app (macOS, Linux), web WASM build, bidirectional permission prompting, heartbeat-based dead client detection, auto-update checker. Shared Dart client library at `packages/agent_code_client/`
- **Behavioral evaluation framework**: `crates/eval/` with `eval_test!` macro, `TestRig` with workspace setup and tool log capture, best-of-4 retry logic for LLM non-determinism, two policy tiers (`AlwaysPasses` / `UsuallyPasses`), breakpoint mechanism for model steering tests. Ships with 10 seed evals
- **Shell passthrough context injection**: `!` prefix now streams output in real-time (piped subprocess instead of `.output()`) and injects captured output into conversation history as `is_meta` message. Agent can reference shell output in subsequent turns without copy-pasting. 50KB truncation prevents context bloat
- **Prompt caching for tool definitions**: `cache_control: { type: "ephemeral" }` on the last tool in the tools array, caching the full prefix (system prompt + 32 tools). New `features.prompt_caching` config toggle (default: true)
- **Scheduled agents**: `agent cron add` for recurring agent execution, `agent trigger --listen` for webhook-triggered runs, background daemon for unattended operation
- **`/powerup` interactive tutorials**: 5 step-by-step lessons teaching core features. Arrow-key lesson picker with persistent progress tracking. Aliases: `/tutorial`, `/learn`
- **Homebrew tap auto-update**: release workflow automatically updates `avala-ai/homebrew-tap` formula with new version and SHA256 checksums on every tagged release
- **Shell passthrough test suite**: 40 tests across 3 layers (25 unit, 11 integration, 4 E2E bash). Extracted capture logic into `services/shell_passthrough.rs` for testability
- **Detailed v1.1/v1.2 roadmap**: 15 feature specifications with architecture diagrams, config schemas, and implementation checklists

### Changed

- **Shell passthrough refactored**: `!` handler in `repl.rs` reduced from 92 lines to 19 lines by extracting into `services/shell_passthrough.rs` library module
- **Prompt caching wired to config**: `enable_caching` in query loop now reads `features.prompt_caching` instead of hardcoded `true`

### Fixed

- **E2E D10 coding task**: made resilient to context overflow during long agent sessions

## [0.13.1] - 2026-04-05

### Fixed

- **E2E C2 test**: `jq -e` treats JSON `false` and `0` as falsy — switched to `has()` for boolean/numeric status fields

### Added

- **Coding task E2E tests** (D9, D10): agent writes Python fizzbuzz and bash arithmetic scripts, tests verify the generated code actually runs and produces correct output

## [0.13.0] - 2026-04-05

### Added

- **Azure OpenAI provider**: first-class support with `api-key` header auth, Azure AD token fallback (`AZURE_OPENAI_AD_TOKEN`), configurable API version — 16 providers total
- **SSE event stream**: `GET /events` endpoint on serve mode with 10 real-time event types (text_delta, tool_start, tool_result, thinking, turn_complete, usage, error, compact, warning, done)
- **ACP (Agent Client Protocol)**: `agent --acp` starts a stdio JSON-RPC 2.0 server for IDE integrations (VS Code, Zed, JetBrains) with initialize, message, status, cancel, and shutdown methods
- **Remote skill discovery**: `/skill search`, `/skill install <name>`, `/skill remove <name>`, `/skill installed` with configurable index URL and offline cache fallback
- **`--attach [session-id]`**: connect to a specific serve instance by session ID prefix, with interactive selection when multiple instances are running
- **Provider health check in `/doctor`**: detects active provider, uses provider-specific auth headers for connectivity test, warns on missing env vars
- **Rustdoc via CI**: `cargo doc` builds alongside mdBook and deploys to GitHub Pages at `/api/`
- **Rustdoc comments**: `///` docs on all remaining public types in the llm module
- **E2E test expansion**: 31 → 60+ tests covering ACP protocol, SSE endpoint, CLI flags, protected directories, custom skills, config variants, and edge cases

### Fixed

- **E2E C3 flake**: POST /message uses 240s timeout with automatic retry for LLM cold-start latency

## [0.12.0] - 2026-04-05

### Added

- **Cohere provider**: Command R+, Command R, Command Light (`COHERE_API_KEY`)
- **Perplexity provider**: Sonar Pro, Sonar, Sonar Deep Research with web search (`PERPLEXITY_API_KEY`) — 15 providers total
- **`agent --attach`**: connect to a running `--serve` instance from another terminal with auto-discovery via bridge lock files
- **`/uninstall` command**: shows platform-specific removal instructions with paths
- **Rustdoc comments**: enriched `///` docs on 15 key public types (Message, Config, AppState, QueryEngine, Tool, Skill, etc.)
- **Multi-agent orchestration runtime**: `Coordinator` with `spawn_agent()`, `run_team()`, `send_message()`, team management
- **Headless HTTP server**: `agent --serve` with POST /message, GET /status, /messages, /health endpoints

### Fixed

- **API key priority**: environment variables now correctly override stale keys in config files
- **Serve mode crash**: skip interactive setup wizard when running headless without TTY

## [0.11.1] - 2026-04-05

### Added

- **Release E2E test suite**: 31 automated tests covering CLI flags, serve mode HTTP API, tool verification (FileRead/FileWrite/FileEdit/Grep/Glob/Bash), permission system, skills, config, and edge cases
- **`scripts/e2e-tests.sh`**: standalone bash test harness runnable locally or in CI
- **`release-e2e.yml`** workflow: runs on tag push and manual dispatch via OpenRouter (~$0.03/run)

## [0.11.0] - 2026-04-05

### Added

- **OpenRouter provider**: access any model through a single API key (`OPENROUTER_API_KEY`)
- **npm wrapper package**: `npm install -g agent-code` downloads the correct prebuilt binary
- **Plugin executable support**: plugins can ship executables in `bin/` registered as callable tools
- **Self-update check**: background check on startup + `/update` command, throttled to 24h
- **Rustdoc**: top-level library documentation with module table, examples, and custom Tool guide
- **4 tutorials**: first project, custom skills, MCP integration, multi-provider setup
- **4 architecture deep-dives**: context compaction, tool execution, provider abstraction, MCP protocol
- **Performance tuning guide**: model selection, context management, cost control, benchmarking
- **Security documentation**: expanded SECURITY.md + new docs page with enterprise config
- **FAQ page**: 18 questions across 6 categories
- **Criterion benchmarks**: compaction and token estimation performance suites
- **Coverage reporting**: cargo-tarpaulin + Codecov in CI with README badge

## [0.10.0] - 2026-04-05

### Added

### Added

- **4 new bundled skills**: `/security-review` (OWASP vulnerability scan), `/advisor` (architecture analysis), `/bughunter` (systematic bug search), `/plan` (implementation planning) — total now 12
- **4 new commands**: `/release-notes`, `/summary`, `/feedback`, `/share` — total now 42
- **Per-model cost breakdown** in `/cost` command with cache hit rate percentages
- **`disable_skill_shell_execution`** security setting — strips shell blocks from skill templates when enabled
- **Protected directories**: writes to `.git/`, `.husky/`, and `node_modules/` are blocked regardless of permission settings
- **Windows support**: CI tests and release builds for `x86_64-pc-windows-msvc`, packaged as `.zip`
- **Docker image**: multi-stage Dockerfile with GHCR publish workflow (`ghcr.io/avala-ai/agent-code`)
- **Troubleshooting guide**: 7 categories covering API, permissions, context, tools, MCP, installation, sessions
- **FAQ page**: 18 questions across 6 categories
- **Integration tests**: 11 new tests for skills and config systems
- **Smoke tests**: end-to-end binary invocation tests
- `CHANGELOG.md` with full release history
- `ROADMAP.md` with phased v1.0 improvement plan

## [0.9.7] - 2026-03-31

Initial public release.

### Added

- **Agent loop** with streaming responses, automatic compaction, and error recovery
- **32 built-in tools**: file operations (read, write, edit, multi-edit), search (grep, glob), shell (bash, powershell), web (fetch, search), LSP diagnostics, MCP proxy, agent spawning, task management, notebooks, plan mode, worktrees
- **32 slash commands**: session management (/resume, /sessions, /export, /clear), context (/cost, /context, /compact, /model), git (/diff, /status, /commit, /review, /branch, /log), agent control (/plan, /permissions, /agents, /tasks), configuration (/init, /doctor, /mcp, /hooks, /plugins, /memory, /skills, /config)
- **8 bundled skills**: /commit, /review, /test, /explain, /debug, /pr, /refactor, /init
- **12 LLM providers**: Anthropic, OpenAI, xAI, Google, DeepSeek, Groq, Mistral, Together, Zhipu, Ollama, AWS Bedrock, Google Vertex — plus any OpenAI-compatible endpoint
- **Permission system** with configurable rules per tool and pattern, 5 modes (ask, allow, deny, plan, accept_edits), and destructive command detection
- **MCP client** with stdio and SSE transports, tool proxying, and resource access
- **Memory system** with project-level (AGENTS.md) and user-level (~/.config/agent-code/memory/) persistent context
- **Session persistence** with auto-save, resume by ID, and markdown export
- **Context management** with three compaction strategies: microcompact, LLM summary, and context collapse
- **Plugin system** loading skills and hooks from plugin directories
- **Hooks** for lifecycle events: session start/stop, pre/post tool use, user prompt submit
- **TOML configuration** with three-layer merge: user config, project config, CLI flags/env
- **Extended thinking** support for models that provide it
- **Token budget** enforcement with cost tracking and auto-compact thresholds
- **Retry logic** with exponential backoff, rate limit handling, and fallback model support
- **Streaming tool execution** during LLM response for faster turns
- **IDE bridge** protocol with lock file discovery for editor integrations
- **Subagent spawning** with optional git worktree isolation
- **Inter-agent messaging** via SendMessage tool
- **Setup wizard** for first-launch configuration
- **Cross-platform support**: Linux (x86_64, aarch64) and macOS (x86_64, Apple Silicon)
- **Installation methods**: cargo install, Homebrew tap, curl script, prebuilt binaries

[Unreleased]: https://github.com/avala-ai/agent-code/compare/v0.31.1...HEAD
[0.31.1]: https://github.com/avala-ai/agent-code/compare/v0.31.0...v0.31.1
[0.31.0]: https://github.com/avala-ai/agent-code/compare/v0.30.0...v0.31.0
[0.30.0]: https://github.com/avala-ai/agent-code/compare/v0.29.0...v0.30.0
[0.29.0]: https://github.com/avala-ai/agent-code/compare/v0.28.0...v0.29.0
[0.28.0]: https://github.com/avala-ai/agent-code/compare/v0.27.0...v0.28.0
[0.27.0]: https://github.com/avala-ai/agent-code/compare/v0.26.0...v0.27.0
[0.26.0]: https://github.com/avala-ai/agent-code/compare/v0.25.3...v0.26.0
[0.25.3]: https://github.com/avala-ai/agent-code/compare/v0.25.2...v0.25.3
[0.25.2]: https://github.com/avala-ai/agent-code/compare/v0.25.1...v0.25.2
[0.25.1]: https://github.com/avala-ai/agent-code/compare/v0.25.0...v0.25.1
[0.25.0]: https://github.com/avala-ai/agent-code/compare/v0.24.0...v0.25.0
[0.24.0]: https://github.com/avala-ai/agent-code/compare/v0.23.0...v0.24.0
[0.23.0]: https://github.com/avala-ai/agent-code/compare/v0.22.1...v0.23.0
[0.22.1]: https://github.com/avala-ai/agent-code/compare/v0.22.0...v0.22.1
[0.22.0]: https://github.com/avala-ai/agent-code/compare/v0.21.1...v0.22.0
[0.21.1]: https://github.com/avala-ai/agent-code/compare/v0.21.0...v0.21.1
[0.21.0]: https://github.com/avala-ai/agent-code/compare/v0.20.0...v0.21.0
[0.20.0]: https://github.com/avala-ai/agent-code/compare/v0.19.0...v0.20.0
[0.19.0]: https://github.com/avala-ai/agent-code/compare/v0.18.0...v0.19.0
[0.18.0]: https://github.com/avala-ai/agent-code/compare/v0.17.0...v0.18.0
[0.17.0]: https://github.com/avala-ai/agent-code/compare/v0.16.1...v0.17.0
[0.16.1]: https://github.com/avala-ai/agent-code/compare/v0.16.0...v0.16.1
[0.13.1]: https://github.com/avala-ai/agent-code/compare/v0.13.0...v0.13.1
[0.13.0]: https://github.com/avala-ai/agent-code/compare/v0.12.0...v0.13.0
[0.12.0]: https://github.com/avala-ai/agent-code/compare/v0.11.1...v0.12.0
[0.11.1]: https://github.com/avala-ai/agent-code/compare/v0.11.0...v0.11.1
[0.11.0]: https://github.com/avala-ai/agent-code/compare/v0.10.0...v0.11.0
[0.10.0]: https://github.com/avala-ai/agent-code/compare/v0.9.7...v0.10.0
[0.9.7]: https://github.com/avala-ai/agent-code/releases/tag/v0.9.7
