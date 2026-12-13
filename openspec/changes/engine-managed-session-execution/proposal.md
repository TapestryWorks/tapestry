# Proposal

## Why

The client currently constructs and operates sessions directly, while a session calls back into `AgentEngine::forward` to execute each turn. This splits lifecycle responsibility across clients and reverses the intended execution hierarchy.

## What Changes

- Make `AgentEngine` the sole client-facing execution entry point. Move session creation, history restoration, namespace selection, event subscription, cancellation, and worker supervision behind it.
- **BREAKING**: Remove public session construction and execution APIs, including `TapestrySession`, `SessionBuilder`, and `SessionHandle`; migrate CLI, server, examples, and child-agent invocation to the engine.
- For each turn request, acquire the session lease, restore history, run a temporary internal session, and release its execution resources after the turn. Keep persisted events for later requests.
- Make the execution hierarchy `Engine → Session → Turn → Agent::forward`: a turn owns its agent, and one `forward` executes exactly one turn. Preserve the existing model/tool iteration loop and event semantics.
- Provide session settings with each turn request; they are not silently carried across restored session instances. Preserve per-turn configuration precedence and hot-update snapshot behavior.
- Preserve existing native and A2A stream-disconnection and cancellation behavior; do not introduce a new in-flight `Interrupt` protocol in this change.

## Capabilities

### New Capabilities

- `engine-session-execution`: Engine-owned request routing, per-request session lifetime, history, isolation, event access, cancellation, and completion.

### Modified Capabilities

- `thread-events`: Define settings as per-request inputs rather than persistent updates to a client-held session, while preserving their wire and optional-field behavior.

## Impact

- `tapestry-core` engine, session, turn, identity, recorder/store integration, public exports, and tests.
- `tapestry-cli`, `tapestry-server`, examples, child-agent callers, and architecture/API documentation.
- Public Rust session APIs and settings lifecycle change; event log and external protocol formats are not intentionally changed.
