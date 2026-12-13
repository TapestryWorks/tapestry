# Proposal

## Why

"Thread" and "session" currently name two faces of the same entity. `thread::Session` is the worker's mutable state, `session.rs` holds restore/lease/replay logic, `TurnIdentity.session_id` is actually a `ThreadId`, and the API mixes `start_session`/`prepare_session` with `TapestryThread`/`ThreadBuilder`. Two names blur the engine → thread → turn layering. The project is unreleased, so we can unify on one name, **session**, without a compatibility layer.

## What Changes

- Rename the concept **thread → session** everywhere: `ThreadId` → `SessionId`, `thread_id` → `session_id` (wire format, event envelope, `SessionConfigured`), `TapestryThread` → `TapestrySession`, `ThreadHandle` → `SessionHandle`, `ThreadBuilder` → `SessionBuilder`, `ThreadSettings` → `SessionSettings`, `AgentEngine::thread_builder` → `session_builder`.
- Fold the worker's private `Session` struct into `SessionState`, and restructure modules: `thread.rs` → `session/mod.rs`, old `session.rs` → `session/restore.rs`, so one module owns handle, builder, worker and restore.
- `TurnIdentity.session_id` becomes a real `SessionId`; telemetry and adapters map `SessionId` to external fields (AG-UI `threadId`, A2A `contextId`) only at the adapter boundary.
- SQLite store column `thread_id` → `session_id`, with no migration.
- Update docs, README, AGENTS.md and existing specs/changes to the new terminology.
- **BREAKING**: serde field names, public Rust types/functions and the SQLite schema change. Existing event logs and databases are not readable.

## Capabilities

### New Capabilities

None.

### Modified Capabilities

- `thread-events`: the only existing spec that mentions threads. Requirements and scenarios move to session terminology (`session_id` on the event envelope, session-scoped log positions, session configuration and turn lifecycle). The capability path stays `thread-events` (capabilities are not renamed in place); only the requirement text changes.

## Impact

- Crates: `tapestry-protocol`, `tapestry-core`, `tapestry-adapter-agui`, `tapestry-adapter-a2a`, `tapestry-adapter-cli`, `tapestry-cli`, `tapestry-server` (~1250 occurrences).
- Wire/storage: JSON `thread_id` → `session_id`; SQLite schema; AG-UI/A2A mappings keep their external field names.
- Docs: `docs/architecture.md`, `docs/session-state.md`, `README.md`, `AGENTS.md`, `openspec/`.
- Behavior (event order, settings precedence, turn serialization) is unchanged.
