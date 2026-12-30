# trama

An agent harness in Rust built on AWS's [Strands Agents](https://strandsagents.com) SDK
(crate `strands` 0.1, developer preview). It works through **tools**, **skills** and **MCP**, and
the **model is configurable** by file, by command line and mid-session.

It takes one idea from each of three harnesses:

| From | What |
|---|---|
| **Pi** | A small core: four always-on tools (`read`, `write`, `edit`, `bash`), a short system prompt, everything else opt-in. Model switching mid-session. |
| **Claude Code** | Skills loaded on demand, MCP through `.mcp.json`, allow/deny permission rules with confirmation, hooks, subagents, slash commands, plan mode, session resume. |
| **OpenClaw** | An always-on gateway with Telegram, Slack and an HTTP API, a periodic heartbeat, one queue per conversation, memory in markdown files the agent updates itself. |

## Install

Needs Rust 1.96 or later.

```bash
cargo install --path .
trama init                       # creates ~/.trama with an example config and the workspace
export ANTHROPIC_API_KEY=...
trama check                      # shows what gets loaded, without using the network
trama                            # interactive session
```

The AWS providers pull in the AWS SDK and are optional:

```bash
cargo install --path . --features bedrock          # also: mantle
```

## Usage

```bash
trama                                  # REPL
trama -p "summarize the README"        # one prompt, then exit
trama -p - --json < prompt.txt         # prompt from stdin, answer as JSON
trama -c                               # resume the latest session of this directory
trama -r 20261230-101500-a1b2          # resume a session by id
trama -m openai/gpt-5.4                # model for this run
trama --plan                           # start read-only
trama gateway                          # Telegram, Slack, HTTP, heartbeat
```

In the REPL: `/help`, `/model [id]`, `/plan [on|off]`, `/new`, `/sessions`, `/resume <id>`,
`/tools`, `/skills`, `/status`, `/quit`. Ctrl-C stops the running turn.

## Models

A model is always `provider/model-id`.

```toml
[models]
default = "anthropic/claude-sonnet-5-6"
fallback = ["openai/gpt-5.4"]            # tried in order when the main model fails

[models.profiles]
subagent = "anthropic/claude-haiku-5-5"  # model for subagents
compact  = "anthropic/claude-haiku-5-5"  # model that summarizes the context

[providers.ollama]                       # any OpenAI-compatible endpoint
kind = "openai-chat"
base_url = "http://localhost:11434/v1"
```

Built-in providers: `anthropic`, `openai`, `bedrock`, `mantle`. Precedence: `/model` in the REPL,
then `--model`, then `TRAMA_MODEL`, then the project file, then the global file. API keys live
only in environment variables (`api_key_env` for extra providers).

Fallback uses Strands' `ModelRouter`. `/model` rebuilds the agent and keeps the conversation; the
`bash` session starts over.

## Tools

Always on: `read`, `write`, `edit`, `bash` (Strands' own). In `tools.extra`: `grep` and `glob`
(defined here, they respect `.gitignore`), `web_fetch`, `subagent`, `todo`.

## Permissions

```toml
[permissions]
allow = ["read", "grep", "glob", "bash(git status*)", "edit(src/*)", "github_get_*"]
deny  = ["read(*/.env)", "bash(rm -rf*)"]
default = "ask"        # ask | allow | deny
```

A rule is `tool` or `tool(pattern)`, with `*` as the only wildcard. The pattern is matched against
the command for `bash`, the path for file tools, the URL for web tools, and the JSON input for
everything else (MCP tools included). Order: plan mode, `deny`, `allow`, `default`.

- A shell command is split at `&&`, `||`, `;`, `|` and newlines: it is allowed only if every part
  is. `bash(git status*)` does not let `git status; rm -rf ~` through.
- Commands with `$(...)`, backticks or redirections are never approved automatically.
- A confirmation takes `y`, `n` or `a` (always, for this session).
- Where there is nobody to ask (`-p`, HTTP, heartbeat), what `allow` does not cover is denied. On
  Telegram the confirmation is asked in the chat.
- `--yolo` skips confirmations; `deny` rules still apply.
- The workspace folder is always writable: it is the agent's memory.

The rules are a filter on commands, not a sandbox: to run untrusted code, use a container.

## Skills

Folders with a `SKILL.md` (frontmatter `name` and `description`, then the instructions), in the
[Agent Skills](https://agentskills.io) format. Only name and description go into the prompt; the
body is loaded when needed. Folders read: `~/.trama/skills`, `<project>/.trama/skills` and, with
`claude_compat = true`, also `~/.claude/skills` and `<project>/.claude/skills`.

## MCP

Files in Claude Code's `mcpServers` format: `~/.trama/mcp.json` and `<project>/.mcp.json`.
Transports: stdio, streamable HTTP and SSE; `${VARIABLE}` works inside values. Tools are prefixed
with their server's name (`github_create_issue`). A server that fails to start costs only its own
tools.

## Trusted projects

An `.mcp.json` starts programs and a `.trama/config.toml` can widen permissions: coming from a
freshly cloned repository, they must not take effect on their own. Until you run `trama trust` in
the folder, only `AGENTS.md`, skills, commands and extra `deny` rules are read from the project.

## Memory and workspace

In `~/.trama/workspace` (movable with `workspace.dir`):

| File | Content |
|---|---|
| `SOUL.md` | The agent's identity and tone |
| `AGENTS.md` | Standing rules |
| `MEMORY.md` | Durable facts, curated by the agent |
| `memory/YYYY-MM-DD.md` | Daily notes, written by the agent |
| `HEARTBEAT.md` | What to check on every heartbeat |

They go into the system prompt together with today's and yesterday's notes and the `AGENTS.md`
(or `CLAUDE.md`) files found from the working directory upwards. Subagents do not get the
personal memory.

## Sessions

Each session is an append-only JSONL file in `~/.trama/sessions`. When the context reaches 75% of
the window, the oldest messages are summarized by the `compact` model; the file still keeps the
whole story, and a resume starts from the compacted state.

## Hooks and commands

```toml
[[hooks.pre_tool]]
match = "bash"
command = "~/.trama/hooks/check.sh"   # gets the event as JSON on stdin; exit 2 blocks

[[hooks.post_tool]]
match = "edit"
command = "cargo fmt --quiet || true"
```

A `review.md` file in `~/.trama/commands` or `<project>/.trama/commands` becomes `/review`;
`$ARGUMENTS` is replaced with whatever follows the command.

## Gateway

```toml
[gateway.telegram]
enabled = true
allowed_users = [123456789]      # user ids; anyone else is ignored

[gateway.http]
enabled = true                   # 127.0.0.1:8787; off loopback it needs token_env

[gateway.heartbeat]
enabled = true
every_minutes = 30
notify_chat_id = 123456789
```

```bash
export TELEGRAM_BOT_TOKEN=...
trama gateway

curl -s localhost:8787/v1/messages -H 'content-type: application/json' \
  -d '{"text": "what time is it?", "session": "script"}'
```

Each chat and each HTTP `session` has its own persistent session and its own queue: messages of
one conversation run one at a time, different conversations run in parallel. In a chat, `!new`
(or `/new` on Telegram) archives the session and starts a fresh one. A permission question is
asked in the chat and waits for `yes` or `no`. The heartbeat does not call the model while
`HEARTBEAT.md` holds only headings and comments, and forwards the answer only when there is
something to report.

Every chat channel answers direct messages only, and only from the users you list: with an empty
`allowed_users`, nobody can talk to the agent.

### Slack

Slack connects over Socket Mode: trama opens a WebSocket to Slack, so nothing has to be reachable
from the internet.

```toml
[gateway.slack]
enabled = true
allowed_users = ["U0123ABCD"]    # member ids: profile, three dots, "Copy member ID"
```

In the Slack app's settings:

1. Enable **Socket Mode** and create an app-level token with the `connections:write` scope:
   that is `SLACK_APP_TOKEN` (`xapp-...`).
2. Under **Event Subscriptions**, subscribe the bot to `message.im`.
3. Under **OAuth & Permissions**, give the bot the `im:history` and `chat:write` scopes and
   install the app: the bot token is `SLACK_BOT_TOKEN` (`xoxb-...`).
4. Under **App Home**, allow users to message the app.

### Adding a channel

A channel is a module under `src/gateway/` that does two things; `telegram.rs` is the shortest
example.

1. Receives messages from its service and decides who may talk to the agent.
2. Implements `Reply` (how to write back into a conversation) and calls
   `Chat::incoming(key, channel, text, reply)` with a stable key per conversation
   (`telegram-<chat id>`).

Sessions, queues, `!new`, permission questions, memory and compaction come with `Chat` and need no
changes. The channel also needs its config struct in `config.rs`, a variant in
`workspace::Channel` (it tells the model where it is talking) and one `tasks.spawn` in
`gateway::run`.

## Layout

```
src/
  config.rs        TOML configuration, global/project merge, trusted projects
  models.rs        provider/model-id, role profiles, fallback chain
  permissions.rs   allow/deny rules, confirmations, plan mode
  tools.rs         grep and glob
  workspace.rs     SOUL/AGENTS/MEMORY/HEARTBEAT and the system prompt
  session.rs       JSONL transcripts and resume
  hooks.rs         shell hooks around tools
  commands.rs      custom slash commands
  harness.rs       assembly of the Strands agent and the turn loop
  repl.rs          interactive terminal
  headless.rs      -p mode
  gateway/         per-conversation queues, Telegram, Slack, HTTP, heartbeat
examples-config/   sample mcp.json, skill and command
tests/             end-to-end tests on Strands' scripted model
```

## Tests

```bash
cargo test
```

The tests use no network and no keys: the model is Strands' `MockModel`, everything else is real
(tools, permissions, hooks, skills, transcripts, HTTP on loopback, a Python stdio MCP server).
Slack runs against a fake Web API and WebSocket.

What the tests do not cover:

- No test calls a real model. The path was run by hand against a local OpenAI-compatible server.
- No test talks to the real Slack or Telegram.
- The interactive terminal is checked by hand through a pseudo-terminal, not in the suite.
- Nothing measures behaviour under load.

## Known limits

- Strands for Rust is a 0.1 developer preview: the API may change in any 0.x release.
- Chat channels handle text only, in direct messages only: no files, no channels or group chats.
- Heartbeat alerts go to Telegram (`notify_chat_id`) or to the log; not yet to Slack.
- There are no jobs scheduled at fixed times; the heartbeat covers periodic checks.
- The gateway never unloads idle queues: it is meant for personal use, not multi-tenant.
