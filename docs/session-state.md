# Managed native agent sessions

Native `POST /msg` accepts optional UUID `session_id` and `task_id`.
An omitted session creates a new session; an omitted task creates a new task.
A task (including the legacy `turn_id` alias) requires a session. If both
task fields are provided, they must match. Events retain the public IDs in
`session_id` and `turn_id`.

`AgentEngine::start_turn(TurnRequest)` is the managed execution API. It
acquires a namespaced session execution lease before restoring the event log
and validating a supplied task ID. Concurrent turns for the same namespaced
session return conflict. `EngineExecution::wait()` completes only after the
worker exits and outstanding SQLite appends release their lease references.
Native SSE disconnect does not cancel the turn; it finishes independently and
records events. A2A retains its existing cancellation-on-drop semantics.

Each request supplies its own settings and optional profile. The event log
persists conversation history and event positions, not configuration; callers
continuing a session must repeat any settings they want applied.

## Storage and deployment

SQLite uses stable, per-session advisory file locks in the sibling
`<database>.sessions` directory. Keep the directory with the database,
do not delete active lock files, and use the same canonical database path
and filesystem for all cooperating processes. This requires Rust 1.89+
and a filesystem supporting OS file locks. Remote database backends must
implement their own lease and detached-write safety. The default EventStore
lease only coordinates one process.

The native HTTP router isolates histories by stable agent ID and trusted
principal. Use `router_with_agent_store(..., agent_id, true)` with
authentication middleware that installs `NativeSessionPrincipal` from a
verified identity (include tenant and user in that identity if applicable).
Never set it from an unverified request header or JSON body. Missing
principals return 401 when required. The default router is for trusted
single-user deployments; the binary defaults to loopback and requires
explicit opt-in for unauthenticated remote native access.

Changing an agent's namespace changes the visible history. This PR introduces
namespaced native storage; experimental unscoped logs from earlier PR builds
are not automatically migrated.

## Child agents and retries

Use a distinct, stable namespace for each child sharing an EventStore.
`TurnIdentity::start_child` accepts the engine, store and explicit namespace,
and retains the parent session/task IDs. `TurnContext::identity()` and
`TurnIdentity::scope` allow explicit propagation to spawned work.
Application code must propagate the IDs over remote transports.

An already-recorded task ID in the same agent session is rejected (409 for
native HTTP), not executed twice. To intentionally start a new turn or retry
a failed operation, use a fresh task ID after checking any side effects.
This is at-most-once admission for recorded tasks, not exactly-once external
tool execution, result replay, or in-flight execution checkpointing.

Restoration folds persisted conversation events; it does not restore the
previous request configuration or resume an interrupted tool invocation.
Session construction and worker handles are internal; clients use the engine
for execution, replayable event access, cancellation and completion. Long
histories still require full replay.
