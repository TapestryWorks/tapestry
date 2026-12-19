# Build an agent with the Rust SDK

Use `AgentEngine::builder` to register the model, tools, skills, MCP servers,
and optional middleware or trace reporter. Build one engine and share it
across sessions. Create a `TurnRequest` and call `AgentEngine::start_turn`
to submit work through the public Rust API.

## Start with deterministic examples

Run these from the repository root. They need Rust stable and a working
native build environment; they do not need model credentials.

| Command | What to look for |
| --- | --- |
| `cargo run -p tapestry-core --example minimal_turn` | Text deltas, final assistant text, and a terminal event from `AgentEngine::start_turn`. |
| `cargo run -p tapestry-core --example tools_skills_mcp` | An in-process `EchoTool` call, a file-backed `load_skill` call, and `mcp__fixture__greet` served by a local stdio subprocess. |
| `cargo run -p tapestry-core --example sqlite_resume` | Two replies on the same session before and after reopening SQLite, with a later event cursor. |

All three use local fixtures. The third is about continuing a conversation,
not resuming an interrupted tool call. The separate [HTTP/A2A guide](server.md)
describes the managed task recovery boundary.

## Use your own tools, skills and model

- Add custom `Tool` implementations using `AgentEngineBuilder::tool`. Tool
  names must match their declared schema; names reserved for framework tools
  cannot be registered as regular tools. Tool filters control registration,
  not process/filesystem isolation. If you need isolation, see
  [the sandbox guide](cli.md#run-host-tools-in-a-sandbox).
- Load a skill with `FileSkill::read("path/to/skill")` and register it using
  `AgentEngineBuilder::skill`. The directory name must match the `name`
  frontmatter; give it a nonempty `description`. The configured model gets a
  catalog and can invoke `load_skill` to read instructions. Loading a
  skill does not itself run its scripts.
- Register a local MCP command with
  `RmcpServer::new("name", McpTransport::Stdio(command))` and pass it to
  `AgentEngineBuilder::mcp_server`. The builder connects and discovers tools
  during `build().await`. MCP names are qualified as
  `mcp__{server}__{tool}`; use those names in filters. If setup fails, verify
  the command path and environment, that stdout is reserved for MCP frames,
  and that tool names do not collide. For external servers, read the
  [MCP transport and authentication notes](../README.md#register-mcp-tools).
- Replace the mock with a supported provider using
  [the multi-provider configuration](../README.md#multi-provider-models-genai).
  `cargo run -p tapestry-core --example genai_multi_provider` is a live-provider
  example, not part of the offline smoke path. Set provider credentials in
  your environment, not in source.

## Persist a session

Use `SqliteEventStore` to keep the event history. Save the logical
`SessionId` and the last consumed event position in your caller. On restart,
reopen the same database and set `TurnRequest::session_id` to the saved ID
before calling `AgentEngine::start_turn` with the desired turn settings.
The engine reconstructs context from the log and subscribes the new execution
after the existing cursor. To replay previously unseen stored events independently,
call `EventStore::read_after(session_id, cursor)`. Match events by submission ID
and check the terminal event. See [Session State](session-state.md) for IDs.

Interactive state in the default in-memory store is lost on exit. Core
supports opt-in compression, recall, and personal memory; those do not
automatically become shared state across different sessions. Where required,
enable them explicitly and resume the same persisted session.

## Render outbound AG-UI events

```sh
cargo run -p tapestry-adapter-agui --example mock_turn_jsonl
```

The example adapts a real mock turn and writes one JSON event per line.
The first event is `RUN_STARTED`, the last is `RUN_FINISHED`, and the text
events in between carry the response. The adapter transforms events; it does
not host an AG-UI server, handle incoming messages, or synchronize client
state. Use one adapter per session, feed it ordered events, and finalize
it when the stream ends.
