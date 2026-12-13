# Design

## Context

`SessionBuilder` currently prepares a managed session by leasing and replaying its event log. The server owns the resulting session and joins its worker; the worker calls `AgentEngine::forward`, which constructs a `Turn` and then an agent. The CLI instead keeps a session alive across prompts. `TurnIdentity::start_child` also depends on the public session builder.

Existing managed execution uses lease-owning writes so an aborted future cannot release exclusivity while a detached write is still running. Settings are not replayed from the event log. The native server intentionally keeps work alive on stream disconnect, while A2A retains cancellation-on-drop behavior.

## Goals / Non-Goals

**Goals:**
- Put execution and lifecycle control at the engine boundary without losing event replay, identity propagation, per-turn configuration snapshots, or transport behavior.
- Keep sessions private, temporary, and independently restored for each turn.

**Non-Goals:**
- Do not add a persistent session registry or a general session settings store.
- Do not redesign model/tool scheduling, event wire formats, or implement in-flight cancellation via the queued `Interrupt` command.
- Do not assume the default in-process lease provides cross-process exclusion for every backend; backends remain responsible for their documented lease guarantees.

## Decisions

### Engine execution API and ownership

The engine accepts a turn request containing an optional session ID, optional turn ID, profile, namespace, settings, user input, and the event store selection required by the caller. A missing session ID creates one; a supplied turn ID requires a supplied session ID as today. The engine returns the assigned identities, an event stream or cursor-based subscription route, cancellation control, and an independently awaitable execution-completion result. These are execution-scoped values, not public session handles.

The engine owns the worker and shutdown supervision. Dropping an observer is not inherently cancellation: callers explicitly choose the existing transport policy. The native server keeps execution alive after SSE disconnect; the A2A adapter cancels on drop and its task cancellation route uses the engine's execution control. Worker failure must be observable even when no terminal event could be appended. A returned terminal event alone is not proof of worker or lease cleanup.

Alternative: expose a session handle created by the engine. This leaves lifecycle and submission logic in clients and makes the engine merely a factory.

### One request, one leased session, one turn

```text
Engine
  ├─ choose namespace/store → lease → replay → validate duplicate turn
  ├─ start temporary Session with settings and shared resource resolver
  │     └─ resolve snapshot → create Turn → create Agent → forward
  └─ supervise completion → release worker, writes and lease
```

The session is internal and processes exactly one turn request; there is no long-lived session cache. It never calls `engine.forward`. Engine-owned shared resources and the hot-swappable configuration are supplied through an internal shared resource/resolver object, not a strong reference cycle to an engine-owned session registry. Resolve only once after request settings have been applied and immediately before the turn starts.

The turn owns its agent and executes the existing hook wrapper and `forward` exactly once; its agent is dropped afterward. Recorder ownership may be borrowed during execution, but its lifetime remains under the session. Model/tool iterations stay inside the turn. History is restored by replay and remains event-sourced; it is not copied into a separate durable session state.

Alternative: keep the current session → `engine.forward` callback, or retain an agent/session across turns. Both weaken the agreed ownership direction; the latter also complicates configuration changes and restart behavior.

### Settings, profile and initialization

Each request supplies a `SessionSettings` value; an omitted value is empty. Merge it with the current configuration snapshot in the existing order: built-in defaults < request settings < engine defaults < profile. Validate the selected profile and settings; do not carry request settings or a selected profile to a later request. Callers wanting stable settings, including the interactive CLI, resubmit them for each turn.

Preserve existing configuration-event behavior by performing the internal configuration step for each temporary session before the turn and correlating its `SessionConfigured` or configuration `Error` with its own submission, not the turn submission. Reuse the same resolved snapshot for the configuration event and the turn so a concurrent hot update cannot make them disagree. If configuration fails, report failure and do not start a turn. Consumers that currently observe one configuration event per long-lived CLI session can see one per request; the CLI must not mistake it for the turn's terminal event. No protocol fields are changed.

Alternative: persist settings in a new store or add events to reconstruct them. Neither exists today and both would expand the state model and wire contract.

### Lease, namespace and completion

Use the same namespaced store consistently for replay, duplicate-turn checks, recorder writes, subscriptions, and lease acquisition. Preserve the native server's authenticated principal and agent namespace mapping, and require an explicit child-agent namespace while carrying `TurnIdentity` session/task IDs. A conflicting lease or duplicate ID fails before turn execution and without appending turn events.

The engine completion result must not resolve until the worker has exited and all lease-owning writes have actually finished. Merely aborting or joining the worker is insufficient for detached SQLite writes; add a completion-aware lease/write tracking mechanism without releasing the underlying guard early. Preserve backend-specific exclusion guarantees. On cancellation, write failure, startup error, or worker panic, clean up and surface an error rather than reporting successful completion. A terminal event may be observed earlier; clients needing safe immediate reuse await execution completion.

Alternative: release after an abort request or the terminal event. Detached writes could then race a later request.

### Event stream and client migration

Prepare a cursor at replay, establish a replayable subscription before or atomically with execution, and expose submission identity for filtering. Use the store's ordered replay/live subscription so fast completion, slow readers, and late subscribers cannot lose events. Keep the store alive while the execution or stream needs it, including ephemeral A2A stores. Completion and event subscription have separate lifetimes.

Move session creation, namespacing, subscriptions, task abort and worker observation out of CLI/server code to the engine. Preserve CLI event rendering and multi-prompt history by reusing the same session ID and store across requests. Adapt `TurnIdentity::start_child` to call the engine with the namespace and inherited IDs. Remove session builder/handle exports and update examples, API documentation, architecture documentation, and tests.

## Risks / Trade-offs

- [Replay on every turn adds IO and projection cost] → Prefer correctness and bounded session lifetime; optimize only after measurement.
- [Worker join can finish before detached writes] → Track write completion separately and test cancellation with an in-flight persistent write.
- [Per-request settings and extra configuration events change CLI-visible lifecycle] → Resend settings explicitly and filter events by submission; document the Rust API break.
- [Cancellation and stream drops differ by transport] → Preserve each existing policy with native and A2A regression tests, rather than coupling cancellation to all observers.
- [Namespace or event-store mismatch leaks history or prevents replay] → Centralize selection at engine entry and test same public IDs across namespaces and stores.

## Migration Plan

Move internal session execution behind the engine first, migrate all workspace callers and tests, then remove the public session exports. Existing stored event logs need no migration; event and external wire formats stay unchanged. Callers must replace session-handle operations with engine turn requests and supply settings on each request. Rollback restores the prior Rust APIs; persisted logs remain readable.
