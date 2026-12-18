# Tapestry

A composable Rust framework for building cross-platform AI agents and applications.

## Status

This repository contains the first-version agent kernel inspired by [OpenAI Codex](https://github.com/openai/codex) (`codex-core` / `codex-protocol`). See [`docs/architecture.md`](docs/architecture.md) for the Codex ↔ Tapestry module mapping.

## Crates

| Crate | Description |
|-------|-------------|
| [`tapestry-protocol`](crates/tapestry-protocol) | SQ/EQ protocol types (`Submission`, `Command`, `Event`, `EventMsg`) |
| [`tapestry-core`](crates/tapestry-core) | Session lifecycle, agent loop, model + tool interfaces |
| [`tapestry-sandbox`](crates/tapestry-sandbox) | Task-scoped sandboxed shell and file tools (optional Linux backend) |
| [`tapestry-adapter-agui`](crates/tapestry-adapter-agui) | Tapestry event stream to AG-UI 1.0 events |
| [`tapestry-adapter-a2a`](crates/tapestry-adapter-a2a) | Tapestry event stream to A2A 1.0 streaming responses |
| [`tapestry-cli`](crates/tapestry-cli) | Run an agent in the terminal with single-turn or interactive input |
| [`tapestry-server`](crates/tapestry-server) | Serve an agent over native Tapestry HTTP/SSE or A2A 1.0 HTTP+JSON |

## Pre-commit formatting

This repository uses [pre-commit](https://pre-commit.com/) to run
`cargo fmt --all` before commits containing Rust files.

Install once per clone (requires Rust/Cargo and Python/pip):

```bash
python3 -m pip install pre-commit
pre-commit install
```

When formatting changes a file, pre-commit stops the commit so you can review
the diff, stage the formatted files, and commit again. This avoids automatically
staging unrelated edits. Run `pre-commit run --all-files` to check manually,
or `pre-commit uninstall` to remove the hook.

If you previously installed the custom hook from an earlier revision of this PR,
run `git config --local --unset core.hooksPath` before `pre-commit install`.

## Quick start

```bash
cargo test --workspace
cargo test -p tapestry-core
```

### Serve an agent over HTTP

Start both protocols with the mock model to try the API without credentials.

```sh
cargo run -p tapestry-server -- --mock --protocol msg,a2a
```

The server defaults to `127.0.0.1:8000` and the `msg` protocol. Pass
`--protocol a2a` for A2A only. Use `--bind` to select a listener and
`--base-url` to advertise a public A2A URL when running behind a reverse proxy.
For a real model, omit `--mock`, set the provider API-key environment variable
(e.g. `OPENAI_API_KEY`), and pass `--model` if you want a model other than
`gpt-4o-mini`. Use `--model-endpoint` for an OpenAI-compatible base URL and
`--system-prompt` to configure the agent's instructions.

| Protocol | Route | Response |
|----------|-------|----------|
| Always available | `GET /healthz` | JSON liveness check |
| `msg` | `POST /msg` | SSE containing native `Event` objects for a `start_turn` command |
| `a2a` | `GET /.well-known/agent-card.json` | A2A Agent Card |
| `a2a` | `POST /message:stream` | SSE containing A2A `StreamResponse` objects |
| `a2a` | `POST /message:send` | Returns the final task, or the initial task with `configuration.returnImmediately` |
| `a2a` | `GET /tasks/{id}` | Returns the current task state and artifacts |
| `a2a` | `GET /tasks` | Lists the authenticated caller's tasks with pagination |
| `a2a` | `POST /tasks/{id}:cancel` | Cancels a running task |
| `a2a` | `POST /tasks/{id}:subscribe` | Streams updates for an existing running task |

Native Tapestry request:

```sh
curl -N http://127.0.0.1:8000/msg \
  -H 'Content-Type: application/json' \
  -d '{"type":"start_turn","content":"Hello"}'
```

A2A 1.0 request:

```sh
curl -N http://127.0.0.1:8000/message:stream \
  -H 'Content-Type: application/a2a+json' \
  -H 'A2A-Version: 1.0' \
  -d '{"message":{"messageId":"request-1","role":"ROLE_USER","parts":[{"text":"Hello"}]}}'
```

Each message starts an independent text turn in a new context. Use
`A2A-Version: 1.0` or the `A2A-Version=1.0` query parameter.
With the standalone server or `tapestry_server::durable_router`, A2A execution
is independent of the client connection. Use `returnImmediately` to obtain the
task ID before the response is ready, then poll or subscribe with that ID.

The durable runtime stores admission, ownership, task state and the A2A
artifact projection in `--a2a-task-db` (default: `EVENT_DB.a2a`), and turn
events in `--event-db`. Keep both SQLite databases and the same agent ID and
agent configuration across restarts. One running process may own a task DB.
The task DB requires SQLite DELETE journal mode and is bound to the agent
and the event DB generation; it fails closed if the event file is replaced.
Back up both databases together while stopped. It retains terminal tasks;
allow for database growth. The 256-task limit
applies to concurrently active tasks in durable mode.

The default ReAct policy can resume after a fully recorded tool batch and
model-iteration completion. Recovery replays the original events as context,
not as actions. If a tool may have run without a durable result, or another
safe boundary cannot be identified, the task is marked failed with a message
to reconcile prior effects before retrying. This is not an exactly-once
delivery protocol for arbitrary external tools. Repeating an A2A submit is
not a retry of the original task; retain and query its ID rather than reposting.

The binary binds to loopback by default and starts with an empty tool registry.
Anonymous callers can retrieve tasks by ID but cannot list them. For a shared
deployment, enable `require_principal` on `durable_router` and use trusted Axum
authentication middleware that inserts `A2aTaskPrincipal` for each verified
caller. The older embedded router constructors keep the in-memory behavior
and A2A stream cancellation on disconnect.

### Run an agent from the command line

Create `.tapestry/config.yaml` in your working directory or home directory
with your OpenAI-compatible Chat Completions settings. Use the API base URL,
such as `https://api.openai.com/v1`, and keep your API key private.

```yaml
base_url: https://api.openai.com/v1
api_key: "replace-with-your-api-key"
model: gpt-4o-mini
```

Optionally, create `.tapestry/agents/reviewer.yaml` or `.agents/reviewer.yaml`
with the system prompt for the `reviewer` agent. Without `-a`, the CLI uses the
built-in system prompt `You are a helpful assistant.`

```yaml
system_prompt: |
  You are a code reviewer. Describe any correctness issues you find.
allow_tools: [read_file]
```

`allow_tools` is an optional list of tool names in the selected agent template.
Omitting it enables the three built-in tools (`read_file`, `write_file`, `shell`);
`load_skill` is a framework tool and is always reachable when the agent has
configured skills, regardless of `allow_tools`. An explicit empty list
(`allow_tools: []`) disables all non-framework tools. A nonempty list enables
only those tools; duplicates are ignored. Unknown names, null, and non-list
values fail configuration loading. Excluded tools are not advertised to the
model or registered for execution, even if the model requests them.

Internally the CLI maps each agent template to an `AgentProfile` (`allow_tools`
becomes the profile's `tools` subset) and runs it through an `AgentEngine`; see
[Build an agent with `AgentEngine`](#build-an-agent-with-agentengine) and
[`docs/architecture.md`](docs/architecture.md#agent-engine) for the full
resource-pool, priority, and tool-filtering model this builds on.

The CLI checks configuration files in this order: working-directory
`.tapestry`, working-directory `.agents`, home-directory `.tapestry`, then
home-directory `.agents`. Model settings use `config.yaml` in either directory;
agent settings use `agents/<name>.yaml` in `.tapestry` and `<name>.yaml` in
`.agents`. Agent names use ASCII letters, digits, hyphens, and underscores.

```bash
cargo run -p tapestry-cli -- -a reviewer -p "What should I check in a code review?"
cargo run -p tapestry-cli -- -p "Hello"
```

From another project, install the binary with `cargo install --path crates/tapestry-cli`
from this repository, then use `tapestry-cli -a reviewer -p "Your instruction"`
from that project's directory. Each run prints tool calls
(`tool call: name(args)`), tool results (`tool result: name: output`) and the
assistant's final text to stdout. Failures produce a nonzero exit status and a
diagnostic on stderr.

### Continue a conversation with memory compression

Use `--interactive` (or `-i`) to send one question per line to the same
session. Press Ctrl-D or close stdin to end the session. An optional `-p`
supplies the first question. A failed turn prints its error to stderr and the
session continues accepting questions.

```bash
cargo run -p tapestry-cli -- --interactive --memory-compression llm \
  --memory-trigger-bytes 48000 --memory-target-bytes 24000
```

Both modes start compressing when completed conversation history grows strictly
beyond `memory-trigger-bytes`. After compaction, retained history is strictly
smaller than `memory-target-bytes`. Set both to positive values with the target
below the trigger. The budgets count the UTF-8 JSON size of normalized user and
assistant messages, tool results, and the summary. The current turn, model
system prompt, tool definitions, environment context, and reminders are separate
from this history budget.

- `truncate` keeps the longest recent sequence of whole turns that fits.
- `llm` keeps recent whole turns and uses the configured model to summarize
  older turns along with any previous summary. Compaction prioritizes recent
  whole turns. If summarization fails, it keeps the newest whole turns that fit
  and uses any remaining room to retain the previous summary.

Compression is opt-in. For library callers, configure
`SessionSettings::memory_compression` in `Command::UpdateSettings` and submit
each `StartTurn` to the same `SessionHandle`. Compaction checkpoints are
persisted in the event log, so `SessionBuilder::resume` restores the last model
window. Submit settings again after resuming to apply the policy to new turns.

### Automatically extract personal memory

```bash
cargo run -p tapestry-cli -- --interactive --personal-memory
```

With personal memory enabled, the agent automatically extracts durable user
facts, interests, preferences, goals, ongoing projects, and constraints. For
example, “Please use British English from now on” can create a reply-language
preference. A later correction updates the same memory key. The next reply can
use the updated memory, including after history compaction.

Enable it in the Rust API with `SessionSettings { personal_memory: Some(true),
..Default::default() }` in `Command::UpdateSettings`. The feature is off by
default. Each eligible turn makes one extra request to the configured,
tool-capable model. New memory values are verbatim excerpts from the user
message. The default formatter includes up to 4 KiB of personal-memory text
per conversation request, independently of the history compression budget.

Memory belongs to one session and speaker name. To recover it after a process
restart, use a durable `EventStore`, resume the same session, and reapply the
setting. The interactive CLI uses the default in-memory store. The HTTP server
creates a fresh session per request, so cross-turn personal memory is available
through the interactive CLI and the Rust session API.

### Load Agent Skills

An agent template can opt into local skill directories. Relative paths are
resolved from the template's directory. For example, in `.agents/reviewer.yaml`:

```yaml
system_prompt: Review code changes.
skills: [skills/code-review]
allow_tools: [load_skill, read_file]
```

Create `.agents/skills/code-review/SKILL.md`:

```markdown
---
name: code-review
description: Review code changes for correctness and missing tests.
---
Check edge cases and report each issue with its file and line.
```

The model sees the skill's name and description in the system prompt when
`load_skill` is available. Calling `load_skill` by name returns the Markdown
instructions and the skill directory for resolving references. With an explicit
`allow_tools` list, include `load_skill` to enable configured skills. Skill
files are read at registration, and changes take effect on the next run.
Each `SKILL.md` may be up to 1 MiB.
Any further file reads or script execution use the tools enabled for the agent.

Library consumers register skills on an `AgentEngineBuilder` (see below);
`build` validates them through `Skills`, the single validation point for both
file-backed and in-memory skills:

```rust
use std::sync::Arc;
use tapestry_core::{AgentEngineBuilder, CoreError, FileSkill};

fn with_skills(engine: AgentEngineBuilder) -> Result<AgentEngineBuilder, CoreError> {
    let review = FileSkill::read(".agents/skills/code-review")?;
    Ok(engine.skill(Arc::new(review)))
}
```

See the [Agent Skills specification](https://agentskills.io/specification)
for the `SKILL.md` format.

### Build an agent with `AgentEngine`

`AgentEngine` is the recommended way to assemble an agent from Rust: a
process-level resource pool holding one LLM, a tool registry (including
connected MCP servers), a skill collection, named agent implementations
(`"react"` by default) and a hot-reloadable `EngineConfig` (global defaults,
a tool allow/deny list, and named `AgentProfile`s). Sessions created from the
same engine share its resources; `EngineConfig` can be swapped at runtime with
`AgentEngine::update_config`, taking effect from each session's next turn. See
[`docs/architecture.md`](docs/architecture.md#agent-engine) for the full
config-priority, tool-filtering and profile model.

```rust
use std::sync::Arc;
use tapestry_core::{AgentEngine, AgentProfile, EchoTool, EngineConfig, MockLlm};
use tapestry_protocol::SessionSettings;

async fn build_engine() -> Arc<AgentEngine> {
    AgentEngine::builder(Arc::new(MockLlm))
        .tool(Arc::new(EchoTool))
        .config(EngineConfig {
            defaults: AgentProfile {
                model: Some("mock-model".into()),
                system_prompt: Some("You are Tapestry.".into()),
                ..Default::default()
            },
            ..Default::default()
        })
        .build()
        .await
        .expect("build agent engine")
}

async fn spawn_default_session(engine: &Arc<AgentEngine>) {
    // `None` uses the engine's whole tool/skill pool and global defaults.
    let (_session, _handle) = engine
        .session_builder(None)
        .expect("session builder")
        .spawn();
}
```

Named profiles (`EngineConfig.agents`) narrow the shared pool and override
settings per agent; select one with `engine.session_builder(Some("name"))`,
which fails immediately if that profile doesn't exist. Run
`cargo run -p tapestry-core --example minimal_turn` for a complete,
runnable version of this example, including configuring the session and
reading its event log.

`AgentEngine` is the only turn driver. `TapestrySession::spawn(model, tools)`/
`TapestrySession::builder` remain as shortcuts for a minimal engine over that
model and `Tools` (default config, `"react"`, no skills, middleware or
MCP). Skills, history recall (`with_history_recall`), tracing
(`trace_reporter`), middleware (`middleware(s)`) and custom agent
implementations (`agent_kind`) are configured on `AgentEngineBuilder`.

### Register MCP tools

Register each MCP server either with an `AgentEngineBuilder` (recommended,
connected during `AgentEngineBuilder::build`) or directly on a `Tools`
with `connect_mcp` for the `TapestrySession::builder(model, tools)` shortcut. Use a
distinct name for each server.

```rust
use std::sync::Arc;
use tapestry_core::{connect_mcp, CoreError, McpServer, RmcpServer, McpTransport, Tools};
use tokio::process::Command;

async fn setup_tools() -> Result<Tools, CoreError> {
    let mut tools = Tools::new();

    let local = RmcpServer::new("local", McpTransport::Stdio(Command::new("my-mcp-server")));
    connect_mcp(&local, &mut tools).await?;

    let remote = RmcpServer::new(
        "remote",
        McpTransport::StreamableHttp {
            url: "https://example.com/mcp".into(),
            bearer_token: std::env::var("MCP_BEARER_TOKEN").ok(),
        },
    );
    connect_mcp(&remote, &mut tools).await?;

    Ok(tools)
}

// Or, for an `AgentEngine`'s shared pool:
fn engine_servers() -> Vec<Arc<dyn McpServer>> {
    vec![Arc::new(RmcpServer::new(
        "local",
        McpTransport::Stdio(Command::new("my-mcp-server")),
    ))]
}
```

Pass each of `engine_servers()`'s entries to `AgentEngineBuilder::mcp_server`
instead of calling `connect_mcp` yourself; the builder connects them during
`build()` and fails the whole engine if any connection fails.

Discovery follows pagination and returns the sorted registry names. For example,
a tool named `math.echo` on server `remote` appears as
`mcp__remote__math_echo`. Names use ASCII letters, digits, hyphens and underscores,
are limited to 64 characters, and are checked for collisions before registration.
Core preserves each server's input schema and sends the original tool name to
the server. Plain-text results use the existing tool output string. Structured
or non-text results are serialized as JSON in that same field.


Core probes with `server/discover` and falls back to `initialize` for older
servers. Set `McpServerConfig::lifecycle` to select either handshake explicitly.
The default deadline is 30 seconds for initialization and discovery together
and 30 seconds per tool call. Set `McpServerConfig::timeout` to change both.
Tool discovery occurs during registration, and the tools share the connection
until their last handle is dropped. Configure MCP servers through this Core API.
Bearer authentication requires HTTPS. For legacy Streamable HTTP servers, Core
reinitializes expired sessions. Requests rejected with a session-expired HTTP
404 can be retried once. Calls whose response streams were interrupted fail
without being replayed.

### Multi-provider models (genai)

`tapestry-core` includes a unified genai adapter for OpenAI, Anthropic, Gemini,
xAI, Groq, DeepSeek, Ollama, and other providers supported by
[`genai`](https://crates.io/crates/genai) 0.6.

Build:

```bash
cargo build -p tapestry-core
```

**Model naming** — either form works:

- Simple name (adapter inferred): `gpt-4o-mini`, `claude-sonnet-4-20250514`
- Namespaced: `openai::gpt-4o-mini`, `ollama::llama3.2`, `groq::llama-3.3-70b-versatile`

**Configuration** — genai reads standard provider env vars by default (for example
`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GROQ_API_KEY`). Local Ollama needs no key;
optionally set `OLLAMA_HOST` (default `http://127.0.0.1:11434`).

Explicit configuration (no hard-coded secrets):

```rust
use tapestry_core::{GenaiChatService, GenaiProviderConfig, GenaiModelClient};

let service = GenaiChatService::from_config(
    &GenaiProviderConfig::new("gpt-4o-mini")
        .with_api_key_env("OPENAI_API_KEY"), // or .with_api_key(...) for tests
)?;
let turn = service.chat_simple(Some("You are helpful."), "Hello!").await?;

// Or plug into the agent loop via ModelClient:
let model = GenaiModelClient::from_model("ollama::llama3.2")?;
```

For explicit OpenAI endpoints, use `OpenAiChatModel::from_model("gpt-4o-mini")`
for Chat Completions, or `OpenAiResponseModel::from_model("gpt-5-mini")` for the
Responses API. Both support streaming and use `OPENAI_API_KEY` by default.
`OpenAiResponseModel` sends a local event snapshot on every call rather than
chaining server-side response IDs. `ModelRequest.events` is the ordered log
snapshot; model clients turn it into provider messages with their formatter.

Formatter behavior can be selected when creating either OpenAI model:

```rust
use std::sync::Arc;
use tapestry_core::{CoreError, OpenAiChatModel, OpenAiFormatter};

fn build_model() -> Result<OpenAiChatModel, CoreError> {
    Ok(OpenAiChatModel::from_model("gpt-4o-mini")?
        .with_formatter(Arc::new(OpenAiFormatter)))
}
```

Direct model clients also construct `ModelRequest` with `events: Vec<Event>`
rather than a pre-projected `history`; each request owns a stable copy of the
session log up to the call:

```rust
use tapestry_protocol::{Event, ModelRequest};

fn make_request(events: Vec<Event>) -> ModelRequest {
    ModelRequest {
        system_prompt: None,
        events,
        tools: Vec::new(),
        iteration: 0,
    }
}
```

Run the multi-provider example (skips providers whose env vars are missing):

```bash
cargo run -p tapestry-core --example genai_multi_provider
```

Minimal programmatic usage with the lower-level, fixed-configuration
`TapestrySession::spawn` path (see
[Build an agent with `AgentEngine`](#build-an-agent-with-agentengine) above
for the recommended, resource-pool path):

```rust
use std::sync::Arc;
use tapestry_core::{EchoTool, MockLlm, TapestrySession, Tools};
use tapestry_protocol::{Command, EventMsg, SessionSettings};

#[tokio::main]
async fn main() {
    let mut tools = Tools::new();
    tools.register(Arc::new(EchoTool));

    let (_session, handle) = TapestrySession::spawn(
        Arc::new(MockLlm),
        Arc::new(tools),
    );

    let config_id = handle
        .submit(Command::UpdateSettings {
            settings: SessionSettings {
                model: Some("mock-model".into()),
                ..Default::default()
            },
        })
        .await
        .unwrap();
    // Read the session's event log from the beginning.
    let mut events = handle.subscribe(0).await.unwrap();
    events.collect_events_for(config_id).await.unwrap();

    let turn_id = handle
        .submit(Command::StartTurn {
            content: "hello".into(),
            name: None,
            turn_id: None,
        })
        .await
        .unwrap();

    for event in events.collect_events_for(turn_id).await.unwrap() {
        if let EventMsg::AssistantMessage(msg) = event.msg {
            println!("{}", msg.content.unwrap_or_default());
        }
    }
}
```

### Protocol adapters

The adapter crates consume ordered events from `EventSubscription` and convert each
event into zero or more protocol outputs. Call `finish()` when the subscription
ends so an adapter can close incomplete messages or tasks. `EventFilter` lets
consumers opt into categories emitted as AG-UI `CUSTOM`; the A2A adapter ignores
events without a task-level mapping.

```rust
use std::error::Error;

use tapestry_adapter_agui::AguiAdapter;
use tapestry_core::SessionHandle;
use tapestry_protocol::{EventAdapter, EventFilter, SubmissionId};

async fn consume(
    session_handle: &SessionHandle,
    turn_id: SubmissionId,
) -> Result<(), Box<dyn Error>> {
    let mut adapter = AguiAdapter::new(EventFilter::none());
    let mut events = session_handle.subscribe(0).await?;
    for event in events.collect_events_for(turn_id).await? {
        for output in adapter.adapt(&event) {
            println!("{}", serde_json::to_string(&output)?);
        }
    }
    for output in adapter.finish() {
        println!("{}", serde_json::to_string(&output)?);
    }
    Ok(())
}
```

When adding an `EventMsg` variant, assign its `EventCategory` and update each
protocol adapter's mapping and tests.

## Development

### Runnable examples for new features

Every new feature must add or update a runnable example under the owning crate’s `examples/` directory in the same PR. Demonstrate the new behavior through its public entry point. Document the command, prerequisites, and expected outcome; prefer mocks or local data where possible. Run the example and include its path, command, and result in the PR description. Examples complement, rather than replace, tests. See [AGENTS.md](AGENTS.md) for the full maintenance requirements.

```bash
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

## License

Apache-2.0 — see [LICENSE](LICENSE).

Architecture reference: [OpenAI Codex](https://github.com/openai/codex) (`codex-rs/core`, `codex-rs/protocol`).

## Built-in local tools

`tapestry-cli` enables `read_file`, `write_file`, and `shell` by default, using
its current working directory, unless the selected agent template restricts
them with `allow_tools`. Tool calls and results use the existing agent
loop and event stream.

| Tool | Arguments | Behavior |
| --- | --- | --- |
| `read_file` | `path` | Read a UTF-8 file, up to 1 MiB; larger or non-UTF-8 files fail. |
| `write_file` | `path`, `content` | Create or overwrite a UTF-8 file; parent directories must exist. |
| `shell` | `command`, optional `timeout_ms` | Run `sh -c` (Unix) or `cmd /D /S /C` (Windows); default 30 seconds, range 1–300,000 ms. |

The registry also adds the standard `description` argument explaining why a tool
is called. Shell output is JSON with `stdout`, `stderr`, `exit_code`,
`stdout_truncated`, and `stderr_truncated`; each stream retains at most 1 MiB.
Nonzero exits, invalid arguments, IO errors, and timeouts return failed tool
results so the model can respond to them. Standard input is closed.

Library users retain an empty `Tools::new()` by default. Enable only the
needed capabilities, or use `BuiltinToolsConfig::all(working_directory)`:

```rust
use tapestry_core::{BuiltinToolsConfig, Tools};

let mut tools = Tools::new();
BuiltinToolsConfig {
    working_directory: std::env::current_dir().expect("working directory"),
    read_file: true,
    write_file: false,
    shell: false,
}.register(&mut tools);
```

`ReadFileTool`, `WriteFileTool`, and `ShellTool` are also exported for individual
registration with `Arc::new(ToolType::new(working_directory))` alongside custom
tools. File tools accept only regular files (including symlinks to regular files);
directories, named pipes, sockets, and devices are rejected.
Relative file paths are resolved against that directory; absolute paths
and parent traversal are supported. The working directory is not a sandbox:
these tools use the host process's permissions. Shell timeout/cancellation kills
the direct child, but does not guarantee termination of descendant processes.

## Task-scoped sandbox tools

On Linux x86-64 or AArch64, install modern Bubblewrap (`/usr/bin/bwrap` with
`--disable-userns`), enable unprivileged user namespaces according to the
host's policy, and install `/usr/bin/python3`. For Git review, use a dedicated
clone with its own `.git` directory. A linked worktree stores its Git metadata
outside the mounted checkout. For file-only tasks, a prepared copy is enough.
This example assumes the clone has the review base at `origin/main`.

```bash
out=$(mktemp -d)
tapestry-cli --sandbox --sandbox-config-dir "$HOME/.tapestry" --sandbox-output "$out" \
  -p "Review git diff origin/main...HEAD and write /output/review.md"
```

`--sandbox-config-dir` is required in sandbox mode. Use a trusted absolute
directory separate from the workspace and output, with `config.yaml` and
optional `agents/<name>.yaml` files. Keep any skills used by those agents in
the same trusted directory. Use `git --no-optional-locks status` to inspect
status in a read-only checkout.

`--sandbox` **replaces** the CLI's host tools with `shell`, `read_file`,
`write_file`, and `edit_file`. It makes `/workspace` read-only by default;
`--sandbox-write` explicitly enables workspace writes. `/output`, when
set, is an existing, separate writable directory. File paths are relative to
`/workspace` or absolute under `/workspace` and `/output`. File tools
reject symlinks and use UTF-8 (1 MiB cap); `edit_file` requires one exact
match. The runtime denies socket creation, strips inherited environment
variables, limits command duration and captured output, and fails closed
if it cannot start. The CLI's pre-existing behavior is unchanged without
`--sandbox`. An explicit agent YAML allowlist must include `edit_file` if that agent should edit files in sandbox mode.

Rust applications can use
`Sandbox::bubblewrap(&worktree, Some(&output), WorkspaceAccess::ReadOnly).await?`
and pass `sandbox.tools()` to `AgentEngineBuilder::tools`. Register the
sandbox tools **instead of**, not alongside, equivalent host tools.
Only mount task data the agent may read: use a dedicated, host-controlled
checkout or prepared copy and an empty output directory; do not mount secrets,
nested mounts, host service sockets, or directories populated with links to
sensitive data. Assign each writable directory tree to one sandbox for the
lifetime of its tools. A directory lock rejects a second sandbox writer on
the same mount root. Keep host editors and other processes out of the writable
trees during that time, and avoid overlapping writable mounts. Restrict other
tools separately. The wrapper does not sandbox
MCP servers, model/API traffic, or the Tapestry server. Text read by the agent
can still be sent to its configured model. This is not a resource-quota or multi-tenant isolation system. macOS and Windows currently
reject sandbox mode; use a Linux execution host instead.

## Agent trace export

With tracing enabled, Tapestry exports one OpenTelemetry trace per agent turn.
The root span contains the session, turn and submission IDs, finish reason and
total token count when available. Each model request and tool call gets a
child span with its duration and outcome. The zero-based
`tapestry.iteration` attribute associates tool calls with their model request.
Model spans carry token usage, and turn warnings appear as span events.
The payload contains execution metadata only. Prompts, responses, tool
arguments and results, and error text stay in the application.

The CLI enables export with `--trace langfuse` or `--trace mlflow`. Repeat
the flag to send the same trace to both destinations.

| Destination | Environment variables |
| --- | --- |
| [Langfuse](https://langfuse.com/integrations/native/opentelemetry) | `LANGFUSE_HOST` (deployment or regional base URL), `LANGFUSE_PUBLIC_KEY`, `LANGFUSE_SECRET_KEY` |
| [MLflow 3.6+ with SQL-backed storage](https://mlflow.org/docs/latest/genai/tracing/opentelemetry/ingest/) | `MLFLOW_TRACKING_URI` (tracking server base URL), `MLFLOW_EXPERIMENT_ID`, `MLFLOW_TRACKING_TOKEN` (optional bearer token) |

```sh
cargo run -p tapestry-cli -- --trace langfuse --trace mlflow -p "Investigate the build failure"
```

Authenticated export requires HTTPS for remote endpoints. HTTP is supported
for loopback endpoints and unauthenticated MLflow.

Library users can build destinations with `TraceDestination::langfuse` and
`TraceDestination::mlflow`, create a `TraceReporter`, and install it with
`SessionBuilder::trace_reporter` (legacy path) or `AgentEngineBuilder::trace_reporter`
(recommended, for sessions created through an `AgentEngine`). Exports run in the
background with an independent concurrency limit per destination. Request
failures and capacity drops emit `tracing` warnings while the agent continues.
The CLI waits for pending exports on exit. Library users can call
`TraceReporter::flush().await` after their producers have finished to drain
pending exports before stopping the runtime.
