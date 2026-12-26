## Context

AgentEngine::start_turn owns validation, session lease, event restore and resource resolution. EngineExecution yields ordered events and cancellation/completion; a terminal event is not proof all lease-owning writes finished. A2A TaskStore owns admission, snapshots and cancellation state; TaskDb witnesses EventStore writes and binds its data to event DB generation. Native uses namespaced history and is independent of SSE lifetime. Do not create a second execution loop.

## Architecture

Protocol frontends -> TaskRuntime -> AgentEngine -> native/external loop.
TaskRuntime owns admission, active execution handles and lifecycle coordination.
TaskStore port persists immutable admission, cancellation intent and lifecycle projection. Recorder/EventStore remain authoritative for observed execution; persisted task metadata is a control-plane record, not a duplicate authoritative event journal.
A2A-specific artifacts/status projection is an outer observer and must not leak into core.

## Identity and admission

- TaskKey = trusted agent namespace + trusted principal namespace + SessionId + TurnId. Namespaces preserve existing native/A2A isolation and public IDs. Do not accept asserted principals from request payloads.
- Admit by atomically inserting key and stable request fingerprint (canonical versioned representation of immutable request data). New keys start once; identical retries in the new runtime return the same task state; same key and different fingerprint is a conflict. Do not silently change legacy POST /msg duplicate behavior.
- Persist resolved configuration snapshot/reference before dispatch. Include profile, selected kind, model, effective non-secret settings, resource/config revision and policy identifiers. Secret values stay in operator-managed provider configuration and never enter snapshots. When a restart cannot verify compatibility, transition to reconciliation rather than use current defaults.
- Use existing namespaced session lease for execution admission; do not interpret server task existence as proof an engine execution is active. Preserve single active turn per session.

## Lifecycle and cancellation

Proposed states: Admitted, Running, CancelRequested, Completed, Failed, Canceled, ReconciliationRequired. Persist transitions under compare-and-set transaction/version. Terminal states are immutable; no automatic retry of the same task after unknown side effects.
- Admitted -> Running only when execution can be started under the session lease.
- Running -> Completed/Failed from committed terminal evidence and engine cleanup; retain terminal event position. If cleanup not confirmed, status must not imply reusable session.
- CancelRequested is durable intent; signal the real execution handle and await confirmation. An actual completed event may win the cancellation race. Unknown effects go to ReconciliationRequired, not synthetic success or rollback.
- Repeated cancel is idempotent. Existing A2A status mapping remains compatible, but new runtime API distinguishes intent, confirmed result and unknown effects.
- Crash during admission before dispatch: do not re-dispatch without proof no execution started. Restart validates event journal generation and witness/cursor. Stock ReAct can continue only at a verified complete tool/model checkpoint. External loop reconciliation is gated by backend capability.

## Storage and migration

- Introduce a protocol-neutral store port with compare-and-set admission/transitions and index by trusted namespace. Provide deterministic in-memory tests and SQLite migration tests.
- Preserve existing SQLite TaskDb owner and event-generation/witness constraints. A2A artifacts remain a projection from verified events. Design a versioned migration for existing task DBs; never overwrite old files or silently adopt mismatched event databases; retain backup instructions.
- Single-process registry of active handles is not a distributed lease. No multi-worker claim in v0.2.0.
- Native event replay (#25) is read-only and can ship independently. Add a paged task/event retrieval interface before live subscriptions; define separate task-retention policy and event cursor semantics.

## Implementation sequence

1. Introduce lifecycle and transitions, admission fingerprint and storage contracts; deterministic unit tests for conflicts, races and restart decisions.
2. Extract shared coordinator around AgentEngine; retain A2A adapters and compare legacy outputs against existing tests.
3. Add native admission/status/cancel/subscribe paths behind an opt-in durable runtime; keep legacy /msg behavior.
4. Migrate SQLite carefully, add failure injection for witness gaps, config drift, restart at every verified boundary, cancellation and side-effect uncertainty.
5. Adapt tool batch checkpoint design (#26/#24) only after lifecycle and admission semantics pass contract tests.

## Trade-offs

Publishing task state and committing a tool effect across arbitrary providers is not atomic. Conservative reconciliation may leave a task requiring operator attention; this is preferable to automatic duplicate side effects. Use snapshots only after deterministic event-projection equivalence is proven. Existing public core API should remain source-compatible where possible; any breaking change requires separate review.

### Dedicated admission store increment

SQLite schema v1 is a separate file with generation identity and scoped immutable admission rows, phase and revision. Immediate transactions serialize admission and CAS across connections; FULL synchronization and blocking workers avoid blocking the async scheduler. Unrelated schemas and mismatched generations fail closed. Bounded unfinished scans are candidates only; neither a row nor an empty journal authorizes resume. Existing A2A TaskDb files and execution routes remain unchanged until a separately reviewed migration and coordinator are integrated.

### Opt-in coordinator increment

The single-owner SDK coordinator detaches the admission/dispatch operation
from the caller, serializes startup and cancel intent against its active handle
registry, claims Running with CAS before entering AgentEngine and only starts
new admissions. Running is a dispatch claim, not proof of a running worker.
It accepts internal engine loops only; completion is checked independently
of the event subscription, then matched by session, turn and submission in
the committed log. Successful cleanup and TurnComplete are necessary for
Completed. All uncertain failures and aborts are quarantined. The operator
can quarantine an inactive task under the session lease, never re-execute it.
The request fingerprint includes the supplied settings, selected profile,
content, name and revision; revision stability is the trusted host's duty
until resolved resource snapshot persistence is implemented. Terminal witness
positions, automatic restart reconciliation, legacy adapter integration and
multi-owner coordination remain out of scope for this increment.
