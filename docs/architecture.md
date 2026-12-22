# Tapestry Architecture

Tapestry is a composable Rust framework for building cross-platform AI agents. This document maps the first-version core layout to [OpenAI Codex](https://github.com/openai/codex) (`codex-rs/`), which informed the design.

> **Attribution:** SQ/EQ communication, turn lifecycle, and event taxonomy follow patterns from Codex `codex-protocol` and `codex-core`. Tapestry reimplements them idiomatically for this framework; it is not a fork.

## Workspace layout

| Crate | Codex analogue | Responsibility |
|-------|----------------|----------------|
| `tapestry-protocol` | `codex-protocol` | Submission Queue / Event Queue types (`Submission`, `Command`, `Event`, `EventMsg`), IDs, session settings |
| `tapestry-core` | `codex-core` | Engine-managed request/session lifecycle, agent loop, model client trait, tool dispatch, process-level `AgentEngine` resource pool |
| `tapestry-sandbox` | sandbox crates | Optional outer Tool adapter for Linux Bubblewrap or macOS Seatbelt task-scoped shell, read, write and edit |
| `tapestry-adapter-agui` | — | Maps Tapestry events to the AG-UI 1.0 event schema |
| `tapestry-adapter-a2a` | — | Maps Tapestry events to the A2A 1.0 streaming response schema |
| `tapestry-adapter-cli` | — | Filters and renders Tapestry events as human-readable command-line text (tool calls, tool results and assistant messages only) |
| `tapestry-cli` | `codex-cli` | Loads model settings and an optional agent from YAML (default system prompt `You are a helpful assistant.`), submits turns from a prompt or interactive stdin, and prints tool calls, tool results and assistant messages as text lines (via `tapestry-adapter-cli`) |
| `tapestry-server` | — | Axum HTTP entry point for native event streams and A2A 1.0 text-message routes. Starts one Core session per message and projects A2A tasks from turn events; the durable router stores admission and the task projection in SQLite. |

Future crates (not in scope for ALGO-14):

| Planned crate | Codex analogue | Notes |
|---------------|----------------|-------|
| `tapestry-app-server` | `codex-app-server` | JSON-RPC long process for IDE/SDK integration |

## Core dependency direction

Apply the onion rule to behavior, not just directories: provider, database and
delivery code may depend on core rules and ports; core rules must not import
those implementations. Keep boundaries at module level until a separate crate
has a concrete benefit, such as optional dependencies or independent reuse.

| Boundary | Current example | Rule |
|----------|-----------------|------|
| Contracts and rules | `tapestry-protocol`, `core::projection` | Projection is a pure event fold over protocol types, with no genai, Tokio or database imports. |
| Application and ports | `core::recorder`, `core::session`, `core::store::store_trait` | Recording and managed-session preparation only use `EventStore`; the shared interface does not import any backend. |
| Adapters | `core::formatter`, `core::store::backends` | The formatter applies application history rules before mapping to provider types; stores implement the application port. |
| Composition | `AgentEngine`, CLI and server | Choose concrete implementations here, not inside projection or recording policy. |

`core::store` and the crate-root exports remain public facades, not dependency
targets for persistence policy. The older formatter paths for
`ConversationProjection` and `event_to_item` remain compatibility re-exports.
The projection, event schema, SQLite format and runtime defaults are unchanged.

`AgentEngine::start_turn` is the client execution boundary. For each request it
chooses the optional namespace, acquires the session lease before replay and
duplicate-turn validation, restores the event projection, and subscribes from
the replay cursor before writing new events. The engine resolves one effective
resource snapshot for the request, records a separately correlated
`SessionConfigured`, and then owns a temporary session/turn/agent execution.
The returned `EngineExecution` exposes assigned identities, ordered
replay/live events, cancellation, and a separate completion signal. Completion
follows worker exit and release of any lease clones retained by detached writes;
a terminal event alone does not guarantee that the session can be reused.

Settings and profile are request-scoped. Callers that want stable configuration
across turns must provide it again. Reusing the same public session ID and
event store restores history, but does not restore settings. The engine is the
only client-facing execution entry point; internal session machinery is not
exported as a session builder or handle API.

## Architecture evolution direction

Tapestry combines two complementary structures:

- **Microkernel** defines module boundaries, the small set of framework-owned
  extension points, and how the application assembles capabilities.
- **Onion architecture** defines dependency direction inside and between those
  boundaries: outer I/O and adapters depend inward on rules and contracts.

They are orthogonal: use the microkernel to decide *what* can be extended and
where composition happens; use the onion rule to decide *what may depend on
what*. `AgentEngineBuilder` is the current composition root.

### Participants and observers

Classify a capability by whether it can affect the model's view or the primary
event log:

- **Participants** include `Llm`, `Tool`, agent strategies, middleware, skills,
  MCP integrations and memory. They may change execution or model context and
  therefore enter through framework-defined, typed extension points. Their
  observable effects are recorded through core event semantics.
- **Observers** include AG-UI/A2A/CLI adapters, tracing, metrics and
  persistence synchronization. They consume the ordered event stream and
  must not change model input, execution policy or the primary event log.
  Keep these at the outside of the execution boundary.

Do not let plugins depend directly on one another. A capability may use an
inner core contract or observe events instead. The event log remains the
single source of truth: plugin-owned state that must survive a request must be
represented by events and reconstructible by projection, not maintained as a
second authoritative store.

### Kernel and dependency direction

Keep the kernel focused on `tapestry-protocol`, the pure conversation
projection, `Recorder`/`EventStore` contracts, the shared turn driver and the
typed `Agent`/`Llm`/`Tool` and hook contracts. Runtime concerns such as thread
management and Tokio scheduling sit around those rules; concrete persistence
backends and delivery adapters sit farther out.

For capabilities that need separation, keep dependencies pointing inward:

```text
I/O adapters (for example RmcpServer, FileSkill)
    -> capability rules (MCP naming/collision rules, Skills validation)
    -> core ports and turn contracts
    -> tapestry-protocol
```

Enforce these boundaries with crate dependencies and `Cargo.toml`, not only
conventions. Skills, MCP, memory and engine currently live in `tapestry-core`;
extract them incrementally when an independent crate provides a concrete
benefit such as optional dependencies or reuse. Small capabilities do not need
artificial layers—split I/O from rules when they become mixed or independently
useful.

Do not add general hooks that can arbitrarily rewrite model requests or
responses. Extend behavior with a typed core contract when new semantics are
needed; `HookCtx::remind` remains the controlled way hooks affect future model
context, and `EventMsg` remains closed to plugin-defined events.

## Communication model

Clients send commands through a bounded submission channel and read results from the session's append-only **event log**:

```text
 Client                              AgentEngine
   |                                        |
   |  Submission (SQ)                       |
   |--------------------------------------->|
   |                                        | process Command
   |  Event (EQ)                            |
   |<---------------------------------------|
```

- **Submission Queue (SQ):** client → agent requests (`Command`)
- **Event log (EQ):** agent → client updates (`EventMsg`), persisted in an `EventStore` and read through subscriptions

Each `Submission` carries a correlating `SubmissionId`; every `Event` echoes that id so clients can match responses to requests.

## Event sourcing

The event log is the single source of truth for a session. Conversation history is not stored separately; it is a projection folded from the log.

```text
 AgentEngine / temporary session
        | record(msg)
        v
    Recorder --append--> EventStore (per-session log, positions 1, 2, 3, ...)
        |                     |
        | apply (on success)  +--subscribe(after_log_position)--> EventSubscription (any number)
        v
 projection::ConversationProjection --messages()--> model-facing formatter view
 EventStore --read_after(session, 0)--> ModelRequest.events (ordered immutable snapshot)
```

### Envelope

`Event { id, log_position, session_id, turn_id, timestamp_ms, msg }`:

- `id` — the `SubmissionId` that caused the event.
- `log_position` — assigned by the store; starts at 1 per session with no gaps.
- `turn_id` — set on every event inside a turn (and on an `Error` raised in one); omitted otherwise. Payloads never repeat it.
- `timestamp_ms` — Unix milliseconds from the session's `Clock::unix_millis()`.

### Recorder

`tapestry-core::recorder::Recorder` is the only writer. `record(msg)` appends a `NewEvent` (stamped with the current submission, turn and time) and, only after the append succeeds, applies the stored event to its live `projection::ConversationProjection`. The engine correlates the configuration event with its own submission, then stamps the turn submission and `turn_id` before `TurnStarted`.

### EventStore and subscriptions

`EventStore` (`tapestry-core::store`, `async_trait`, `Send + Sync`) provides atomic appends, ordered replay, and live subscriptions per session. `InMemoryEventStore` is the default. `SqliteEventStore` stores complete event envelopes in a local database file and commits each append with its per-session log position. It supports replay and live follow across independently opened handles to the same file.

A database adapter such as MySQL can implement `EventStore` and inject it through `TurnRequest::event_store`. It should allocate the log position and insert the event in one transaction, return events in ascending position for `read_after`, and replay then follow without losing entries for `subscribe`. Implementations can override `read_before` to query a limited page in descending log position order. The default implementation works with existing backends.

- `EventSubscription::next()` replays stored events after the cursor, then waits for new ones; it never drops events however slow the consumer is, and any number of subscribers can read the same session. It ends (`None`) when the store is gone.
- `EventSubscription::collect_events_for(id)` reads until a terminal event for that submission (`TurnComplete`, `TurnAborted`, `Error`, `SessionConfigured`). The result may include other submissions' events, so correlate by `Event.id`.
- A store failure ends the current submission. The session attempts to record an `Error` with the original submission id; if the store rejects that append too, the session logs the failure and continues.

### History projection

`ConversationProjection::apply` maps events to `ConversationItem`s: `UserMessage` → `User`, `AssistantMessage` → `Assistant`, `ToolCallEnd` → `ToolResult`, `EnvironmentContextUpdated` → `EnvironmentContext`. `SystemReminder` events are held apart as pending reminders: the first following `ModelRequestCompleted` consumes them and a `TurnStarted` discards any unconsumed ones, so the position of a reminder in the log never decides whether it is delivered. `messages()` returns the items followed by the pending reminders in record order, so reminders always come last and never sit between a tool call and its result. `AssistantMessageStart` and `AssistantMessageDelta` are ignored: only the final `AssistantMessage` produces an entry, so the partial text of a message whose turn failed mid-stream never reaches the conversation.

Repair happens only in the projection (no compensating events): when a turn is closed by `TurnAborted`, by an `Error` carrying a `turn_id`, by the next `TurnStarted`, or by the end of `fold`, every unanswered tool call of that turn receives a synthetic `failed` result. Synthetic results are inserted before still-valid trailing reminders. `fold` over the same log always produces the same history.

### Resume

To continue a conversation, call `AgentEngine::start_turn` with the same
`session_id` and `event_store`. The engine replays the event log and continues
its positions for the new request. Session configuration is not persisted, so
each request must supply its own settings and profile.

### Disk storage and history recall

```rust,ignore
use std::sync::Arc;
use tapestry_core::{AgentEngine, SqliteEventStore, TurnRequest};

let store = Arc::new(SqliteEventStore::open("events.sqlite").await?);
let engine = AgentEngine::builder(model)
    .tool(tool)
    .with_history_recall()
    .build()
    .await?;
let mut request = TurnRequest::new("hello", store.clone());
request.settings = settings;
let mut execution = engine.start_turn(request).await?;
let session_id = execution.session_id; // Keep this ID to continue after restart.
let submission_id = execution.submission_id;
let events = execution.events().collect_events_for(submission_id).await?;
execution.wait().await?;
```

On restart, reopen the same file and pass the retained `session_id` and current
settings in another `TurnRequest`. The engine serializes same-session requests
with a lease, so callers do not start or supervise session workers. Pass a
filesystem path to `SqliteEventStore::open`. On Unix, new files grant access
only to their owner. Reopening an existing file preserves its permissions.

`with_history_recall()` exposes the built-in `recall_history` tool. It searches the active session's event store up to the start of the current turn, including events outside the compacted model window. It matches literal text case-insensitively in user and final assistant messages, tool names and arguments, and tool result output. Prior recall calls and results are skipped to avoid rediscovering cached copies. Results contain the role, an excerpt around the match, the log position, turn ID and timestamp. They are returned newest first. The optional `limit` defaults to 10 and accepts 1–50.

## Module mapping (Codex → Tapestry)

| Codex (`codex-core` / `codex-protocol`) | Tapestry | Notes |
|-------------------------------------------|----------|-------|
| `protocol.rs` — `Submission`, `Op`, `Event`, `EventMsg` | `tapestry-protocol::{submission, event}` | `Command` replaces `Op`; reduced command/event set for v1 |
| `codex_session.rs` — session lifecycle | internal `tapestry-core::session` | Temporary per-request session machinery, owned and supervised by `AgentEngine` |
| rollout recording | `tapestry-core::{store, recorder}` | `EventStore`, `InMemoryEventStore`, `EventSubscription`, `Recorder` |
| `agent/` — turn policy | `tapestry-core::agent` | `Agent` trait (`reasoning`/`acting`/`forward` + `*_with_hooks`; `ReactAgent` by default) + per-turn agent strategy |
| (new in Tapestry) | `tapestry-core::turn` | `Turn`, `TurnContext`, scheduler/output types and resolved `TurnResources`; owns one turn's lifecycle |
| conversation history | `tapestry-protocol::model` (`ConversationItem`), `tapestry-core::formatter::formatter_trait` | `ConversationProjection` folds events and repairs unfinished turns |
| model invocation | `tapestry-protocol::model` (types), `tapestry-core::model` (behavior) | `Llm` (`complete`, `stream`), shared `ModelStream`, and `MockLlm` |
| provider integrations | `tapestry-core::model::genai` | Provider configuration, request/response mapping, and the genai-backed `GenaiModelClient` |
| prompt rendering | `tapestry-core::formatter::utils` | `render_user`, `render_environment_context`, `render_system_reminder` |
| config / session settings | `tapestry-core::config` + `SessionSettings` | Sparse overrides |
| tool execution | `tapestry-core::tool` (incl. `tool::builtin_tools`), `tapestry-protocol::tool` | `Tool` trait, `Tools`; `ToolSpec`, `ToolCall`, `ToolResult` (protocol) |
| agent skills | `tapestry-core::skill` | `Skill` trait, `FileSkill`, `Skills` collection, `load_skill` tool |
| MCP tool servers | `tapestry-core::mcp` | `McpServer` trait, `RmcpServer`, `connect_mcp` |
| (new in Tapestry) | `tapestry-core::engine` | `AgentEngine`, `AgentEngineBuilder`, `EngineConfig`, `AgentProfile`, `ToolFilter` — process-level resource pool and per-turn resource resolution |

`formatter::Formatter` provides default event-stream folding (`events_to_items`) into `ConversationItem`s via `ConversationProjection`, then default conversion into `genai::chat::ChatMessage`s; `format` invokes the two stages in order. Implementors can override either stage. The default message view maps every projected item in order, with no position-based reminder filtering. Unfinished tool calls are repaired when a turn ends; the synthetic results are appended to the items, ahead of the pending reminders. `OpenAiFormatter` uses these defaults. Shared text rendering helpers live in `formatter::utils`; `formatter::prompt` remains a compatibility re-export. `ModelRequest.events` is an ordered snapshot of the model window read from the event store after `ModelRequestStarted` and every reminder queued for this request have been appended. `GenaiModelClient` owns an `Arc<dyn Formatter>` and uses it for both streaming and non-streaming requests; OpenAI Chat and Responses models expose `with_formatter` and default to `OpenAiFormatter`. The public `model_request_to_chat_request` helper uses that default strategy. `model::chat_model` and `model::response_model` each group a concrete OpenAI client that implements `Llm`; `model::chat_model` also holds `MockLlm`. `OpenAiChatModel` pins Chat Completions; `OpenAiResponseModel` pins the Responses API and sends the local event snapshot on each request. Both share the normalized protocol types and `ModelStream`. `AgentEngine` uses `Llm`.

### Protocol layers

`tapestry-protocol` owns Tapestry's protocol types and groups them by layer; external wire types and mappings live in their own adapter crates. `tapestry-core` keeps runtime behavior (traits, state machine, IO, policy, rendering).

```text
common (incl. ids, context) <- tool <- model (incl. ConversationItem)
submission, event -> { common, tool }
adapter -> event
```

| Layer | Contents |
|-------|----------|
| `common` | `TokenUsage`, `FinishReason`; `common::ids`: `SubmissionId`, `TurnId`, `SessionId` (UUID), `ToolCallId` (opaque string); `common::context`: `EnvironmentContext`, `SystemReminder` |
| `tool` | `ToolSpec`, `ToolCall`, `ToolCallStatus`, `ToolResult` |
| `model` | `ModelRequest`, `ModelResponse`, `ConversationItem` (backend-neutral model protocol) |
| `submission` | `Submission`, `Command`, `SessionSettings` |
| `event` | `Event`, `EventMsg` and the event payloads |
| `adapter` | Protocol-independent event categories, filters and the `EventAdapter` conversion contract; depends on `event`, not on core or a target protocol |

`TurnStep` is an internal driver-policy type in `tapestry-core::turn`, not a protocol type.

- `ToolCallId` is the provider's original call id; it is generated (`call_` + UUID) only when the provider gives none. Treat it as opaque.
- Event adapters live in separate protocol-specific crates. They consume one session's events in sequence and may map each input event to zero or more outputs; `EventAdapter::finish` flushes terminal output when a subscription ends. `EventFilter` selects intrinsic event categories consistently across adapters. `tapestry-adapter-cli`'s `CliEventAdapter` emits a `CliOutput` only for `ToolCallBegin`, `ToolCallEnd` and `AssistantMessage` with text, and drops everything else; its `Display` renders `tool call: name(args)`, `tool result: name: output` (with `(failed)`/`(not found)` after the name when not completed) and the assistant content as-is. `CliAdapterOptions::include_deltas` additionally emits raw `AssistantMessageDelta` text. `tapestry-cli` uses the default options and still detects submission completion from the unfiltered events, reporting `Error`/`TurnAborted` details on stderr with a failing exit status.
- `ToolResult { call_id, tool_name, output, status }` is the single result type: tools return it, `ToolCallEnd` carries it, and the projection stores it in history. After a tool runs, the core turn driver overwrites `call_id`/`tool_name` with those of the call.
- `TokenUsage { input_tokens, output_tokens, cache_read_tokens, cache_write_tokens }` (`u64`). `input_tokens` excludes cache reads/writes (genai's total prompt tokens are split accordingly); `output_tokens` includes reasoning. `total_tokens` is derived: written on serialization, ignored on deserialization.

## Turn execution

### State machine and driver

`Agent` is an async, per-turn execution interface (`Send + Sync`). Implementors provide four required accessors — `model()`, `tools()`, `middlewares()`, `skills()` — typically backed by their own fields (`ReactAgent::new(model, tools, middlewares, skills)`). The default methods implement the standard ReAct driver and can be overridden at three levels:

- `reasoning(ctx, request: ModelRequest)` is the single model execution point. Its default implementation consumes `Llm::stream`, records text deltas, and returns a `ReasoningOutput`. It does not expose a `Recorder` to the model implementation.
- `acting(call: &ToolCall)` is the single-tool execution point. Its default implementation calls the matching registered tool and returns `NotFound` for unknown tools.
- `forward(ctx) -> TurnOutcome` is the unified default scheduler for the closed `TurnStep::{CallModel, CallTool, Done}` set. `CallTool` consumes the pending tool calls stored in `TurnContext`; it cannot be repeated or fabricated. A custom `forward` can define a different flow while keeping the standard `forward_with_hooks` wrapper.

The standard path is `AgentEngine::start_turn` -> `turn::Turn::run` -> `Agent::forward_with_hooks` -> `Agent::forward`. `Turn` owns the lifecycle prologue, trace handling and resolved resources; `forward_with_hooks` applies `before_turn`, calls the overridable `self.forward`, then applies `after_turn` and records exactly one `TokenCount`/`TurnComplete`. The default `forward` itself uses the hooked model and tool steps, so calling `forward` does not disable middleware. It returns an outcome and does not record turn completion.

`TurnContext` is per-turn state: it carries the `Recorder`, `AgentConfig`, `TurnId`, iteration, accumulated usage, initial plan, `pending_tool_calls`, whether a model iteration has started, and a reminder queue. `remind(reminder)` queues a `SystemReminder`; `flush_reminders()` records the queued reminders in order, one `SystemReminder` event each. A model iteration stays started while its pending tool calls execute; `ModelRequestCompleted(i)` is emitted only after the scheduling decision for those calls. Model calls are capped at `max_tool_iterations + 1`; the last default call has tools disabled and follows a `ToolLimitReached` reminder.

A custom `forward` is responsible for preserving the same observable event and budget contracts for work it performs. `TurnContext::begin_model_iteration` and `finish_model_iteration` provide the shared model-boundary operations; `finish_model_iteration` records `ModelRequestCompleted` and adds that call's usage to the turn total. Pending tool calls likewise have explicit set/take methods.

The model step records `ModelRequestStarted`, flushes queued reminders, reads the event snapshot, runs the read-only `before_model` hooks, flushes again and appends those reminders to the snapshot, calls `self.reasoning(ctx, request)`, then runs the read-only `after_model` hooks. The tool-call wrapper calls `before_tool`, records `ToolCallBegin`, invokes `self.acting(call)` (or uses a `Skip` result), runs `after_tool`, re-keys the result to the original call and records `ToolCallEnd` for each call in order. A failure stops the remaining calls; a failed/not-found/skipped result by itself does not.

After each successful model step and each execution of the pending tool calls, the scheduler computes a default next step and runs `after_step` with a read-only `StepOutput` and that mutable plan. Later middleware can replace a nonterminal plan. `Done` is locked when it is the default or first selected; later middleware still observes it but cannot change the termination or its outcome. Invalid transitions are runtime errors. If the selected model step does not execute its returned tool calls, the complete assistant message omits those calls, preserves text and records a warning with the ignored count. This avoids dangling calls in history.

`AgentEngine::start_turn` resolves `TurnResources` once and creates a `turn::Turn`. The turn driver records `TurnStarted`, the optional environment context and the user message, creates a fresh agent with the resolved `AgentFactory` (`Fn(Arc<dyn Llm>, Arc<Tools>, Vec<Arc<dyn Middleware>>, Arc<Skills>, &AgentConfig) -> Box<dyn Agent>`, receiving the resolved model, tools, middleware and skills) and runs `forward_with_hooks`. Install custom agents with `AgentEngineBuilder::agent_kind` (registering under `REACT_AGENT_KIND` replaces the default) and select them per profile with `kind`.

### Middleware hooks

Middleware is passed to the `AgentFactory`; `AgentEngineBuilder::middleware` /
`middlewares`
bind it to every agent the engine creates, and engines default to none.
All hooks run in middleware registration order, including `after_turn`,
`after_model`, `after_tool` and `after_step`. `HookCtx` provides the session id,
turn id, optional model/tool iteration and read-only session configuration.
Middleware cannot access the `Recorder`. The only way a hook affects the model
context is `HookCtx::remind(reminder)`, which queues a system reminder that core
records as a `SystemReminder` event at a safe point: never between an assistant
message's start and final events, nor between one tool's `ToolCallBegin` and
`ToolCallEnd`. Reminders from `before_turn`, `before_model` and the default
scheduler are recorded before the next request's snapshot, so that request
delivers them. Reminders written while a request is open (`after_model`, tool
hooks, `after_step`) are recorded right after its `ModelRequestCompleted`
(otherwise that event would consume them) and reach the next request; if the
turn ends first they are recorded before `TokenCount` and expire at the next
`TurnStarted`. `after_turn` reminders are also recorded before `TokenCount`.

- `before_turn` runs after `TurnStarted`, optional environment context and
  `UserMessage`, and can change the initial step. Selecting `Done` skips model
  and tool work; `after_turn` still runs before completion events.
- `before_model(&HookCtx, &[Event])` runs after the request snapshot is
  assembled and before `self.reasoning`; `after_model(&HookCtx, &ModelResponse)`
  runs after the final response, before the default plan is computed. Both are
  read-only: they cannot rewrite the request, system prompt, tool specs or
  response, and cannot add tool calls. Content review belongs in the model
  implementation or a `reasoning` override.
- `before_tool` runs before `ToolCallBegin`. It may rewrite arguments or return
  `ToolDecision::Skip(result)` to bypass execution and the remaining
  `before_tool` hooks for that call. The original call id and name are restored
  before recording and invoking `self.acting`. `after_tool` runs before
  `ToolCallEnd`, including for skipped and unknown tools; result id and name are
  restored from the original call afterward.
- `after_step` runs once after a successful model response or complete tool
  batch, with the post-data-hook result and default next step. It can normally
  end after the batch, but cannot interrupt a batch or reopen `Done`.
- Any hook error stops the turn and propagates to the session worker, which
  records the submission-scoped `Error`. `after_turn` is not called after a
  prior hook or runtime error.

Migration from rewriting model hooks: use `HookCtx::remind` to influence the
next request, `after_step` to change scheduling, and a `reasoning` override or
the model implementation for output review.

Migration from the former synchronous `next_step`/`on_model_output`/
`on_tool_results` policy is to override `forward` for a genuinely custom flow,
or use `after_step` to adjust the standard scheduler. Override `reasoning` for
model behavior and `acting` for one tool call; their `*_with_hooks` wrappers
continue to run. The old reverse order for post-hooks is replaced by
registration order.

Middleware-owned state is retained by the middleware instance (for example
through atomics or a mutex), is not stored in the event log, and is not restored
when resuming a session.

### Streaming model output

`AgentEngine` turns always call `Llm::stream`, which returns a `ModelStream` of `ModelStreamItem`s: zero or more `TextDelta { text }`, then exactly one `Completed { response }` carrying the full text, tool calls and usage. The default `stream` wraps `complete`, so non-streaming clients need no changes. `MockLlm` streams text word by word; `model::genai::GenaiModelClient` uses genai's `exec_chat_stream` with content, tool-call and usage capture (text chunks become deltas, the end event becomes `Completed`; a stream ending without it is a model error).

- Each assistant message gets a core-generated `MessageId`, shared by its `AssistantMessageStart`, `AssistantMessageDelta`s and final `AssistantMessage`; every model output uses a new id.
- `AssistantMessageStart` is recorded at the first non-empty delta, or just before the final message when there were no deltas. An output with no text, no tool calls and no deltas records none of these events.
- The final text comes from the `Completed` response; only when it has none are the deltas concatenated. Consumers must not validate the final text against the deltas.
- If the stream fails after deltas, no `AssistantMessage` is recorded and the turn ends with `Error`.
- Tool-call argument deltas and reasoning deltas are not streamed.

- A model output without tool calls ends the turn with `finish_reason: completed`.
- Tool calls are executed in order and their results fed back; unknown tools (`not_found`) and failures (`failed`) are results, not errors, and the loop continues.
- The default `ReactAgent` runs tools for up to `max_tool_iterations` model calls, then makes one more call with no tools after queuing a `SystemReminder::ToolLimitReached`, recorded before that request's snapshot and formatted at the end of its messages. The completed request consumes the reminder; it stays only in the log. The turn ends with `finish_reason: exceed_max_iters`; tool calls in that final output are ignored and a `Warning` is emitted. Custom policies may choose different turn flows but cannot exceed `max_tool_iterations + 1` model calls.
- On model failure the turn returns an error (the session records `Error` with the turn's `turn_id`), and the projection gives every unanswered tool call a `failed` result so later requests stay valid. On an event-store failure, the session attempts to record the submission error; an unavailable store may reject that error append too, and the open turn is repaired when the next turn starts or the log is folded.

### History and names

History (`User{name}`, `Assistant{content, tool_calls}`, `ToolResult`, `EnvironmentContext`, `SystemReminder`) is the `ConversationProjection` of the event log and persists across turns; unconsumed reminders are appended last. `ModelRequest` carries `system_prompt`, the ordered model-window `events` snapshot, `tools` (empty when tools are disallowed) and `iteration`.

- `Command::StartTurn.name` becomes `User.name`; it must be non-empty and contain no line breaks, otherwise the session emits `Error` and history is unchanged.
- Adapters render user messages with `prompt::render_user` as `"{name}: {content}"` (a text prefix, not a provider `name` field); consecutive user messages are not merged.
- Assistant items never carry a name. The agent's own name (`SessionSettings.agent_name`) is appended to the system prompt as `Your name is {name}.`
- Known limit: user content can imitate the `name:` prefix.

### Time context

Models have no clock, so the turn driver records an `EnvironmentContextUpdated` event (projected to `ConversationItem::EnvironmentContext`) before the turn's user message when the date or time zone differs from the baseline (design follows Codex `<environment_context>`):

- `EnvironmentContext` is `Available{date, timezone}` or `Unavailable`; every entry is a complete snapshot, and `prompt::render_environment_context` renders it as `<environment_context>` text for the model. The baseline is the last such entry in history (none means nothing sent), so no session state is kept. Same-day turns send nothing; detection happens once per turn, not per model call.
- Time comes from an injected `Arc<dyn Clock>` (`SystemClock` by default: local date plus IANA zone, falling back to a UTC offset; `FixedClock` for tests).
- `SessionSettings.include_time_context` (default on) disables it. Disabling after a send, or a clock failure, appends `<current_date status="unavailable" />` once; a clock failure never fails the turn. Recovery re-sends the full context.
- It differs from `SystemReminder`: both are projected from events, but time context is a baseline snapshot while reminders are consumed by the next completed model request.
- History rewrites (compaction, rollback, restore) need no reset: the baseline follows whatever history remains, so a rewrite that drops the entries re-sends in full and one that keeps them does not.
- Timestamps live on the event envelope (`timestamp_ms`), not on items. Never derive the baseline from envelope timestamps.

### Event order

```text
TurnStarted
[EnvironmentContextUpdated]
UserMessage
  ModelRequestStarted(i)
    [SystemReminder]*                -- queued reminders; recorded before the request snapshot, or after the previous ModelRequestCompleted
    [AssistantMessageStart
      AssistantMessageDelta*         -- streamed text, same message_id
      AssistantMessage]              -- omitted entirely for an empty output
    [Warning]
    [ToolCallBegin, ToolCallEnd]*   -- paired per call, in call order
  ModelRequestCompleted(i)
  ... repeated for each model call ...
TokenCount
TurnComplete { finish_reason, last_agent_message }
```

All events carry the triggering `SubmissionId`, and turn events carry the `turn_id` on the envelope. `ToolCallEnd` carries the `ToolResult` (with `status`: `completed`, `failed`, `not_found`) and `duration_ms`; `ModelRequestCompleted` and `TokenCount` carry `TokenUsage` (the latter summed over the turn).

```mermaid
sequenceDiagram
    participant Client
    participant Engine as AgentEngine
    participant Session as internal session
    participant Agent
    participant Model as Llm
    participant Tools as Tools
    participant MW as Middleware

    Client->>Engine: start_turn(TurnRequest)
    Engine-->>Client: identities, replayable events, completion control
    Engine->>Session: lease, replay, configure, run one turn
    Session-->>Client: SessionConfigured
    Session-->>Client: TurnStarted, UserMessage
    Session->>Agent: create per-turn Agent and TurnContext
    Agent->>MW: before_turn(initial_step)
    loop until Done
        alt CallModel
            Agent->>MW: before_model(events)
            Agent->>Model: reasoning(ModelRequest)
            Agent->>MW: after_model(response)
            Agent->>MW: after_step(Model response, next_step)
            Agent-->>Client: AssistantMessageStart / AssistantMessageDelta* / AssistantMessage
        else CallTool
            loop each call in complete ordered batch
                Agent->>MW: before_tool
                Loop-->>Client: ToolCallBegin
                Agent->>Tools: acting(single call)
                Agent->>MW: after_tool
                Loop-->>Client: ToolCallEnd
            end
            Agent->>MW: after_step(complete tool results, next_step)
        end
    end
    Note over Agent,Loop: ModelRequestCompleted(i) closes after the model's tool calls and its step hook
    Agent->>MW: after_turn
    Loop-->>Client: TokenCount
    Loop-->>Client: TurnComplete
```

### Current limits and next phases

- The genai mapping drops provider metadata such as Gemini `thought_signatures`, which may break multi-call tool use with thinking models; the model protocol needs a provider-metadata field.
- Turns are serial: `Interrupt` is queued and only handled after the running turn ends; in-turn cancellation is a later phase.
- Only an in-memory event store ships; history is unbounded (no compaction).
- Not yet: tool-argument and reasoning deltas, parallel tools, approvals, multi-agent messaging.

## Agent engine

`tapestry-core::engine` (`AgentEngine`, `AgentEngineBuilder`, `EngineConfig`,
`AgentProfile`, `ToolFilter`) is both the process-level resource pool and the
client-facing execution boundary. `AgentEngine::start_turn(TurnRequest)`
validates and leases the namespaced session, replays its event history, resolves
one configuration/resource snapshot, records configuration, and runs a
temporary session → turn → agent hierarchy. Each turn creates a fresh agent
and invokes `Agent::forward_with_hooks` once; model/tool iterations remain
inside that invocation. `EngineExecution` provides submission/turn/session
identities, an ordered replay/live event subscription, cancellation, and a
separate cleanup-aware completion result. `tapestry-cli` and
`tapestry-server` use this API; `crates/tapestry-core/examples/minimal_turn.rs`
demonstrates it with `MockLlm`.

The internal session worker and the former `TapestrySession`,
`SessionBuilder` and `SessionHandle` execution APIs are not public. Child
agents use `TurnIdentity::start_child` with an explicit namespace and inherited
session/task IDs.

### Resource pool

`AgentEngine` holds, for the lifetime of the process:

- one `Arc<dyn Llm>`
- a shared `Arc<Tools>` built from every `AgentEngineBuilder::tool`/
  `tools` call plus every tool discovered from each `AgentEngineBuilder::mcp_server`
  (connected once, during `build()`)
- a shared `Arc<Skills>` built from every `AgentEngineBuilder::skill`/`skills` call
- a `BTreeMap<String, AgentFactory>` of named agent implementations, seeded
  with `"react"` (`REACT_AGENT_KIND`) -> `ReactAgent::new`; `agent_kind(name, factory)`
  registers more, or replaces `"react"`
- a fixed list of `Middleware`, applied to every session the engine creates
- a hot-swappable `ArcSwap<EngineConfig>` configuration snapshot

`AgentEngineBuilder::build()` is async and fails the whole engine atomically:
connecting any MCP server, validating the skill set, a duplicate tool name, or
a tool registered under a name in `FRAMEWORK_TOOL_NAMES` (`load_skill`,
`recall_history`, `extract_personal_memory` — see below) each abort
construction with no partially-usable engine returned. It also validates the
initial `EngineConfig` against the registered agent-kind names before
returning.

Requests created from the same engine share its `Llm`, tool/skill pools,
middleware and agent factories. Each request resolves its own profile-filtered
view from one configuration snapshot.

### Config priority

Each turn's effective `AgentConfig` is built by applying four layers of
settings (an `AgentProfile` contributes its flattened settings fields) in increasing priority, each only overriding fields it sets
(`AgentConfig::apply_settings`, unchanged from the pre-engine session path):

```text
built-in defaults  <  request SessionSettings  <  engine EngineConfig.defaults  <  selected AgentProfile
```

`AgentConfig` lives in `agent::agent_config` and is what agents, `turn::TurnContext`
and middleware hooks consume. `AgentProfile` (in `engine::engine_config`) stays a
flat YAML map but has two field groups: engine fields (`kind`, `tool_filters`,
`skill_filters`) used only by the engine to pick the agent implementation and
filter the resource pool, and agent fields (the rest) passed on as a partial
`SessionSettings` update to `AgentConfig::apply_settings`.

Given this order, the engine's own configuration outranks the request's
settings; a profile can in turn override the engine's global defaults (for
example pinning a different `model` or `system_prompt`). `SessionConfigured`
reports the resolved, post-priority model and is correlated independently from
the turn submission.

### Per-turn resolution and hot reload

`AgentEngine::resolve(profile_name, &request_settings) -> Result<TurnResources, CoreError>`
is called once per request and is the mechanism behind hot reload: it reads one
`Arc<EngineConfig>` snapshot via `ArcSwap::load_full()` and uses it for both
the configuration event and the entire turn, so an `update_config` racing with
an in-flight turn never changes that turn's view. `TurnResources { config, model, tools, middlewares, skills, factory }`
bundles the merged `AgentConfig`, a fresh set of resources (model, filtered
`Tools`, skill subset, middleware), and the `AgentFactory` for the
profile's agent `kind` (`"react"` when unset).

`AgentEngine::update_config(config)` validates the whole incoming
`EngineConfig` (every profile's `kind` must be a registered agent
implementation; `SessionSettings::memory_compression`, if set anywhere, must be
a valid policy) before atomically swapping it in; a rejected update leaves the
previous configuration untouched and never changes the resource pool itself
(no reconnecting MCP servers or reloading skills — rebuild the engine for
that). Because resolution happens fresh on every request, an update made between two
turns of the same session takes effect on the next request with no session
restart required.

### Tool allow/deny lists and framework tools

`AgentProfile.tool_filters: ToolFilter { allow: Vec<String>, deny: Vec<String> }` is a
list matched against tool names with `*` wildcards (matching any run of
characters, including none; every other character matches literally and
case-sensitively). An empty `allow` list means every tool is allowed; `deny`
always wins when both lists match the same name; an entry that matches no
tool the engine actually registers is silently inert rather than rejected.
`resolve` merges two layers — `EngineConfig.defaults.tool_filters` (the
engine-wide filter) and the selected profile's `tool_filters` — by concatenating the allow lists and concatenating
the deny lists (`ToolFilter::merged`). Deny still wins and an empty combined
allow list allows everything, so any layer's `deny` is final while allow
entries accumulate. To select nothing, use `deny: ["*"]`. `skill_filters`
(`SkillFilter` = `ToolFilter`) work the same way on skill names.

`FRAMEWORK_TOOL_NAMES` (`load_skill`, `recall_history`, `extract_personal_memory`)
are reserved: `AgentEngineBuilder::build` rejects a registered tool using one of
these names, and `resolve`/`drive_turn` never gate their presence by the engine-wide
or profile tool lists. Each appears only when its own functional condition
holds instead: `load_skill` when the resolved skill subset is non-empty
(`Skills::load_skill_tool()`), `recall_history` when the engine has `with_history_recall()` set,
and `extract_personal_memory` when `SessionSettings::personal_memory` is
enabled for the turn.

### Agent profiles

`EngineConfig.agents: BTreeMap<String, AgentProfile>` names zero or more
profiles; `AgentProfile { kind, model, system_prompt, max_tool_iterations, agent_name,
include_time_context, memory_compression, personal_memory, tool_filters,
skill_filters }` (all optional, `deny_unknown_fields`) is deserializable from
YAML. `EngineConfig.defaults` is also an `AgentProfile`; an unset profile field
falls back to it. `kind` selects a registered agent implementation (`"react"`
when unset); the settings fields form this profile's layer in the priority
chain above; `tool_filters`/`skill_filters` are `ToolFilter`s merged
with the defaults filters (skills are selected via `Skills::filtered`). A request using an unknown profile fails before execution; if a later
`update_config` removes a profile, the next request using it is rejected and
does not append turn events.

### Request-scoped execution

`TurnRequest` carries optional session/turn IDs, profile, namespace, per-request
settings, prompt/name and the event store. A missing session or turn ID is
generated by the engine; a supplied turn ID requires a supplied session ID.
The engine acquires the namespaced lease before replay and duplicate-turn
validation, then subscribes from the replay cursor before appending the
configuration event. This closes the replay/live gap and allows late readers
to recover fast turns.

The turn's terminal event and `EngineExecution::wait()` have different
meanings. The terminal event signals protocol completion; `wait()` resolves
only after the worker exits and all lease-owning writes finish. A caller may
cancel explicitly; dropping its event observer alone does not cancel engine
work. Native server requests remain durable across SSE disconnects. Durable
A2A routes also detach request lifetimes from execution; legacy embedded A2A
routes still cancel on drop. SQLite A2A admission precedes dispatch. Recovery
rebuilds the task projection from the namespaced core event log. The stock
ReAct scheduler re-enters the next model step only at a verified complete
tool batch with a committed model-iteration completion; an interrupted or
missing tool result requires reconciliation, never replay of a side effect.

## v1 protocol surface

### Commands (`Command`)

- `UpdateSettings` remains part of the wire command enum for compatibility, but clients execute through `AgentEngine::start_turn` and supply `SessionSettings` on each request. The engine emits `SessionConfigured` before the turn, on a distinct correlated submission.
- `StartTurn` — run one user turn (`content`, optional `name`, optional `turn_id`)
- `Interrupt` — abort the in-flight turn (`TurnAborted` with reason `interrupted`)

### Events (`EventMsg`)

- `SessionConfigured`, `TurnStarted`, `UserMessage`, `AssistantMessageStart`, `AssistantMessageDelta`, `AssistantMessage` (one complete assistant message: `message_id`, optional text and tool calls)
- `EnvironmentContextUpdated`, `SystemReminder`
- `ModelRequestStarted`, `ModelRequestCompleted`, `Warning`
- `ToolCallBegin`, `ToolCallEnd`
- `TokenCount`, `TurnComplete`, `TurnAborted`, `Error`

## Cross-platform rules

- `tapestry-protocol` and `tapestry-core` must not depend on crates that build on only one OS or download platform binaries at build time; isolate such code behind a feature or separate crate.
- `tapestry-protocol` must build for `wasm32-unknown-unknown`; `uuid` uses its `js` feature on that target for randomness (`getrandom` version follows `uuid`).
- CI checks the workspace on Linux, macOS and Windows, checks `tapestry-protocol` on wasm32, and keeps fmt, clippy and tests on Linux.

## Testing strategy

- **Protocol:** serde round-trip unit tests for every public request/event type
- **Core:** `turn::TurnContext` tests cover per-turn state and single-use pending tool calls; `turn::driver` tests cover overridden reasoning/tool/forward methods, middleware registration order, `after_step` scheduling and early finish, tool-budget and event invariants, and scripted model streams; `InMemoryEventStore` and `ConversationProjection` have their own unit tests (ordering, replay, repair); `MockLlm` drives deterministic paths (echo + tool loop, streamed word by word)
- **Integration:** engine-managed end-to-end tests via `TurnRequest`, `EngineExecution` and `EventSubscription`, including replay from a stored log, namespace isolation and completion/lease ordering

Run locally:

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
```

### Built-in local tools

`tapestry-core::tool::builtin_tools` implements `ReadFileTool`, `WriteFileTool`, and
`ShellTool` through the existing `Tool` contract. `BuiltinToolsConfig` selects
individual tools; its default enables none and `all(directory)` enables all
three. The CLI registers all three against its working directory by default.
An agent template can supply `allow_tools` to register only the named tools;
an empty list registers none. Unknown names and invalid list values are rejected
at configuration load time. Only registered tools are advertised and executable.
Library registries remain empty unless the caller registers tools. No protocol,
event ordering, or agent scheduling changes are required. Local tools use host
permissions rather than a sandbox. File tools validate regular-file metadata
before opening and on the opened handle, and truncate only after validation.
Unix opens use `O_NONBLOCK` to prevent FIFO replacement races from blocking.
Shell captures bounded stdout/stderr and
applies a timeout, with direct-child kill-on-drop. Descendant process isolation
is not provided.

### Skill abstraction

`tapestry-core::skill` defines `trait Skill` (`name`, `description`, `content`,
all synchronous) as the extension point for agent instructions loaded on
demand. `FileSkill::read(directory)` is the built-in file-backed implementation:
it loads `SKILL.md` from a directory, enforcing UTF-8 without a BOM, LF line
endings, a 1 MiB size limit, YAML frontmatter with `name`/`description`, and
that the frontmatter name matches the directory name under NFKC
normalization. The `Skills` collection is the single validation and lookup
point shared by both file-backed and in-memory skills: `Skills::new` trims and
NFKC-normalizes each name, validates name format (1-64 lowercase
alphanumeric-or-hyphen characters, no leading/trailing/double hyphens) and
description length (1-1024 non-blank characters), rejects duplicate normalized
names, and fails atomically so no partial registration is possible.
`Skills::catalog()` renders a system-prompt listing of name and description
pairs (`None` when empty); `Skills::load_skill_tool()` returns the `load_skill`
tool that resolves a skill by name to its full `content()` (`None` when
empty). The `AgentFactory` receives `Arc<Skills>`; `reasoning_with_hooks` appends
the catalog to the system prompt only when `allow_tools` is true for that
request. `AgentEngineBuilder::skill`/`skills` validate the collection at `build`;
`AgentEngine::resolve` filters it per turn and registers `load_skill` for a
non-empty subset, for every agent implementation alike.

### MCP abstraction

`tapestry-core::mcp` defines `trait McpServer` (`name()`, `timeout()` with a
30s default, async `connect(&self) -> Result<Vec<Arc<dyn Tool>>, CoreError>`
returning tools under their original, unqualified remote names). `RmcpServer`
is the built-in implementation backed by the `rmcp` client over stdio or
streamable HTTP; for stdio it decomposes the launch `Command` into reusable
parameters at construction time (via `tokio::process::Command::as_std()`
getters) and rebuilds a fresh `Command` on every `connect()` call, so the
server can be reconnected. The framework function `connect_mcp(server,
registry)` is the only place that applies `mcp__{server}__{tool}` qualified
naming (via an internal `QualifiedTool` wrapper that delegates `execute()` and
`requires_call_description()` to the inner tool), so custom `McpServer`
implementations cannot bypass naming or collision rules. It validates the
server name and timeout before connecting, wraps `server.connect()` with the
configured timeout, and detects name collisions atomically: if any qualified
name collides with an already-registered tool, none of the server's tools are
registered. Tool-call events and history always carry the qualified name, even
though the server returns the unqualified remote name.

### Model history compaction

`tapestry_core::memory::Memory` is the model-context projection contract.
The default formatter applies `HistoryMemory` followed by
`PersonalContextMemory` to the conversation projection; their independent
compaction and extraction lifecycles continue to record events in core.

The session stores complete turns in the event log. With `MemoryCompression`
configured, the agent measures completed turns and any previous summary at a
model request boundary. When the trigger is exceeded, it chooses a suffix of
whole completed turns and records a `HistoryCompacted` context event. The
checkpoint contains the retained log position, an optional rolling summary,
and the most recent environment snapshot that was evicted. LLM compaction
processes older history in order, with up to 16 KiB of message text per
request and a shared 30-second deadline for model calls. Large items may
span multiple batches. Each batch uses the running summary from the prior
batch and exposes no tools. If a batch fails, the checkpoint keeps recent
whole turns and any previous checkpoint summary that fits.

The model middleware hooks observe each summary batch.
`HookCtx::is_memory_compaction()` identifies these calls. Hook reminders
queued during compaction reach the next conversation request. Summary
batches have separate `agent.memory.summarize` trace spans and do not
advance the conversation's tool iteration counter.

Later model snapshots start at the checkpoint's retained log position.
The default formatter puts the summary and environment baseline before the
retained events. The current turn and pending reminders follow the usual
projection rules. Raw event replay continues to include the original turns.

### Personal memory extraction

`SessionSettings::personal_memory` enables an auxiliary model call after the
before-turn hooks and before the first conversational model call. The request
contains only the current user message, the same speaker's existing personal
memory, and the built-in `extract_personal_memory` tool. The model chooses a
key, category, and verbatim excerpt for each entry. Core validates the tool
payload and accepts a value only if the value itself occurs in the source
message. The 8-second model deadline and invalid model responses leave the
prior profile available to the turn. Blank messages and messages over 16 KiB
skip extraction. The model middleware hooks observe extraction through
`HookCtx::is_personal_memory_extraction()`, and usage counts toward the
turn total. Extraction uses its own `agent.memory.extract` trace span.

Core writes a `PersonalMemoryUpdated` context event only when the active
snapshot changes. A repeated key updates the entry, unchanged entries keep
their original source position, and each snapshot holds up to 24 entries.
The event stores the source message's log position per entry. The default
formatter presents the current speaker's latest snapshot as background data,
including when its event predates the retained history window. It takes the
longest prefix of the newest-first entries that fits within 4 KiB of rendered
UTF-8 text, including the introductory text and the escaped JSON array. This
limit is independent of the retained-history budget and leaves the stored
snapshot intact. Replay restores the snapshots through the same projection as
live appends. Disabling the setting stops extraction and injection. Prior
events remain in the log. Speaker names come from client input and scope the
projection within a session.

The native event feed carries the snapshot. AG-UI exposes it as a CUSTOM event
when the Context filter is selected. A2A and the CLI leave it out of their
rendered output.


## Optional external Agent Loop

An external harness is a turn-level backend, not a model adapter. The core
`ExternalAgentLoop` port is independently registered via
`AgentEngineBuilder::external_agent_kind` and selected with the same
`AgentProfile.kind` as internal factories. Default ReAct remains unchanged.
The optional `tapestry-agent-codex` crate implements App Server stdio.
Session leases protect the backend/thread/turn binding event and its
observations. The first backend reservation is a configuration event recorded
before TurnStarted; an unstarted reservation can resume only on the same
backend. Cancellation is cooperative for external turns, delivered by
a proxy using the existing execution AbortHandle. ReAct checkpoint recovery
never applies to external turns. See [usage and limitations](external-agent-loop.md).
