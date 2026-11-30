<span id="what-is-agent-code"></span>

# Agent Code documentation

<p class="doc-lead">Work on your repository from the terminal. Connect a model, ask a question about your code, and review the changes the agent proposes.</p>

## Start a session

With npm installed, run these commands in the repository you want to explore.

```sh
npm install -g @avala-ai/agent-code
agent
```

On first launch, choose your provider and follow the sign-in prompts. Ask **“Where are the tests in this project?”** to see the agent search your files.

<div class="doc-actions"><a href="quickstart.html">Follow the quickstart</a><a href="installation.html">Other install methods</a></div>

<span id="what-can-it-do"></span>

## Find a guide

<div class="doc-paths">
<a href="authentication.html"><strong>Connect a model</strong><span>Use a provider key, a supported subscription, or a local endpoint.</span></a>
<a href="concepts/permissions.html"><strong>Control tool access</strong><span>Choose which edits and commands require your approval.</span></a>
<a href="tutorials/mcp-integration.html"><strong>Connect a tool server</strong><span>Give the agent access to tools from an MCP server.</span></a>
<a href="extending/skills.html"><strong>Teach a workflow</strong><span>Package a repeatable project task as a skill.</span></a>
</div>

<span id="surfaces"></span>

## Choose an interface

| To do this | Start here |
| --- | --- |
| Work interactively in a terminal | Run `agent` and open the [keyboard shortcuts](keyboard-shortcuts.md). |
| Run one task from a script | Pass a prompt with `agent -p`. See [headless mode](headless.md). |
| Connect an editor | Run `agent acp` for the [editor bridge](extending/ide-bridge.md). |
| Embed the Rust engine | Use the [library API reference](api/agent_code_lib/index.html). |

<span id="key-features"></span>
<span id="how-it-works"></span>
<span id="where-to-go-next"></span>

For details on a particular option, look up [CLI flags](reference/cli-flags.md), [slash commands](reference/commands.md), or [configuration settings](configuration/settings.md). To see how a request moves through the engine, read [the agent loop](concepts/agent-loop.md).
