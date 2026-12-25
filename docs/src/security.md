
agent-code executes shell commands and modifies files on your behalf. The security model ensures the agent only takes actions you've approved.

## Permission System

Every tool call passes through a permission check:

| Mode | Behavior |
|------|----------|
| `ask` (default) | Prompts before mutations, auto-allows reads |
| `allow` | Auto-approves everything |
| `deny` | Blocks all mutations |
| `plan` | Read-only tools only |
| `accept_edits` | Auto-approves file edits, asks for shell commands |
| `auto` | Auto-approves file edits and provably read-only shell commands; asks for anything that mutates outside the workspace, touches the network, or escalates privilege. Not a bypass mode — explicit `deny`/`ask` rules still win |

Configure per-tool rules:

```toml
[permissions]
default_mode = "ask"

[[permissions.rules]]
tool = "Bash"
pattern = "git *"
action = "allow"

[[permissions.rules]]
tool = "Bash"
pattern = "rm *"
action = "deny"
```

## Protected Directories

These directories are blocked from writes regardless of permission config:

- `.git/` — prevents repository corruption
- `.husky/` — prevents hook tampering
- `node_modules/` — prevents dependency modification

The check applies to the path as written and to where it leads after symbolic links and `..` are resolved.

Read access is unaffected.

## Bash Safety

The Bash tool detects destructive commands and warns before execution:

- `rm -rf`, `git reset --hard`, `DROP TABLE`
- `chmod -R 777`, `mkfs`, `dd`
- System paths (`/etc`, `/usr`, `/bin`, `/sbin`, `/boot`)

Large outputs are truncated and persisted to disk.

## Skill Safety

Skills from untrusted sources may contain embedded shell blocks. Disable them:

```toml
[security]
disable_skill_shell_execution = true
```

Shell blocks in skill templates are stripped, including PowerShell, `cmd` and console transcripts, with backtick or tilde fences. Non-shell code blocks are preserved.

## Web Fetch Safety

`WebFetch` accepts `http` and `https` URLs and by default connects only to public addresses. It checks the address each name resolves to, connects to that same address, and repeats the check for every redirect.

To fetch from a development server or a private network, turn local access on:

```toml
[security]
web_fetch_allow_local = true
```

- This also lets `WebFetch` use the system proxy (`HTTPS_PROXY`). Without it, `WebFetch` connects directly, because a proxy looks names up itself and the address could not be checked. Through a proxy, only addresses written in the URL are checked.
- By default only globally routable addresses are fetched. Link-local, instance metadata, documentation and reserved addresses are refused with either setting.
- The setting covers `WebFetch` only. Use the sandbox (`allow_network`) to limit network access for shell commands.

## MCP Server Security

- Servers run as local subprocesses (your permissions)
- Tools are namespaced per server
- Restrict with allowlist/denylist:

```toml
[security]
mcp_server_allowlist = ["github", "filesystem"]
```

## API Key Safety

- Keys resolved from environment variables only (never config files)
- Never logged or included in error messages
- Passed to subagents via environment only

## Data Privacy

- No telemetry collected or transmitted
- Sessions stored locally (`~/.config/agent-code/sessions/`)
- Code sent only to your configured LLM provider
- Use Ollama for fully local, air-gapped operation

## Bypass Prevention

The `--dangerously-skip-permissions` flag disables all checks. To block it:

```toml
[security]
disable_bypass_permissions = true
```

When set, the flag is rejected with an error. `--permission-mode` is also rejected if the requested mode is more permissive than `permissions.default_mode`; equal or stricter modes still work.

## Environment Variables

By default, the processes agent-code starts inherit its whole environment. Set `env_allowlist` to pass on only the variables you name:

```toml
[security]
env_allowlist = ["PATH", "HOME", "SHELL"]
```

- Applies to shell commands (including background commands and `!` commands), the REPL, language checks, plugin executables, shell hooks, and stdio MCP servers, with or without the sandbox.
- The list is used exactly as written. Include `PATH`, or programs outside the system default path are not found. On Windows, names are matched without regard to case, and you should also list `SystemRoot`, `PATHEXT` and `COMSPEC`: many programs do not start without them.
- Variables set in an MCP server's own `env`, and the `AGENT_CODE_HOOK_*` variables given to hooks, are always passed.
- Subagents and scheduled runs are agent-code processes that need your provider credentials. They keep the full environment and apply the list to the processes they start.
- The API key helper and agent-code's own `git`, search, editor, and browser calls are not restricted.

## Full Enterprise Config

```toml
[security]
disable_bypass_permissions = true
disable_skill_shell_execution = true
mcp_server_allowlist = ["github", "filesystem"]
env_allowlist = ["PATH", "HOME", "SHELL"]
additional_directories = ["/shared/docs"]
```

## Reporting Vulnerabilities

Email **security@avala.ai** — do not open public issues. See [SECURITY.md](https://github.com/avala-ai/agent-code/blob/main/SECURITY.md) for the full policy.
