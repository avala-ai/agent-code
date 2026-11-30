# Your first session

Start in a Git repository you know. This walkthrough takes you from installing the CLI to getting an answer you can verify against your own files.

## Install

```sh
npm install -g @avala-ai/agent-code
agent --version
```

The second command prints `agent` and the installed version. For Homebrew, Cargo, standalone binaries, or Docker, see [Installation](installation.md).

<span id="set-your-api-key"></span>

## Start the agent

Launch the agent from a terminal in your repository.

```sh
agent
```

If you already configured a provider, the session opens with that configuration. Otherwise, follow setup to choose a provider and credentials. See [Authentication](authentication.md) for environment variables and supported sign-in methods.

## Try it out

Try this question in the session.

```text
Where are the tests in this project? Name two files and explain what each tests.
```

Look for the search or read operations in the transcript. Open one of the files in your editor and compare its contents with the answer.

To try an edit, describe a small change to a test you recognize. Review the proposed file or shell operation when prompted. Use [plan mode](plan-mode.md) to explore a change before editing.

## Slash commands

| Command | When to use it |
| --- | --- |
| `/help` | Browse commands available in the session. |
| `/model` | Inspect or change the model. |
| `/plan` | Plan a change with read-only exploration. |
| `/resume` | Return to a previous session. |

## One-shot mode

Use a single prompt when you want the agent to answer and exit.

```sh
agent -p "Which command runs this project's tests?"
```

## Next steps

Set [permission rules](concepts/permissions.md), try the [first project tutorial](tutorials/first-project.md), or see the [headless guide](headless.md) for scripting.
