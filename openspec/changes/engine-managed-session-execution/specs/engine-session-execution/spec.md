# Spec Delta

## Purpose

Define the engine-managed execution boundary and the lifecycle of each session-backed turn request, including recovery, isolation, event access, and cleanup.

## ADDED Requirements

### Requirement: Engine is the client execution entry point
Clients SHALL start turn requests, access their events, cancel execution, and observe execution completion through the engine. Session construction, handles, and workers MUST NOT be client-facing execution APIs.

#### Scenario: Start a turn
- **WHEN** a client starts a turn through the engine
- **THEN** the engine provides the session and submission identities needed to correlate its events without exposing a session object or handle

### Requirement: Each turn uses a temporary session
The engine SHALL prepare an internal session for each turn request and release its runtime resources after execution. Persisted session events MUST remain available for subsequent requests.

#### Scenario: Consecutive requests
- **WHEN** two turn requests use the same session and namespace sequentially
- **THEN** the second request restores the first request's persisted history and runs in a newly prepared session

### Requirement: Managed execution is exclusive
The engine SHALL acquire the session execution lease before replaying history or checking a caller-supplied turn ID. It MUST NOT run overlapping turns for the same namespaced session.

#### Scenario: Concurrent requests
- **WHEN** a request targets a session whose lease is held by another request
- **THEN** the new request fails with a conflict without starting a turn or appending events

#### Scenario: Duplicate turn ID
- **WHEN** the requested turn ID already exists in the same namespaced session
- **THEN** the request fails as a duplicate without starting another turn

### Requirement: Namespace isolates histories
The engine SHALL apply the caller-selected namespace consistently to lease acquisition, replay, writes, event subscription, and cancellation routing. Distinct namespaces MUST NOT share session history or execution ownership merely because their public session IDs match.

#### Scenario: Same public session in two namespaces
- **WHEN** two requests use the same session ID in different namespaces
- **THEN** each request sees only its own namespace's events and has independent execution ownership

### Requirement: Turn owns one agent execution
Each turn SHALL use a newly created agent for one `Agent::forward` invocation. Model and tool iterations within that invocation belong to the same turn.

#### Scenario: Tool use within a turn
- **WHEN** an agent makes a model call, executes a tool, and calls the model again
- **THEN** all resulting turn events have the same turn identity

### Requirement: Turn settings are request-scoped
Each turn request SHALL supply its own optional settings and profile. Unspecified settings SHALL resolve through engine defaults and built-in defaults, not through an earlier temporary session's settings.

#### Scenario: Settings do not leak
- **WHEN** one request supplies a session setting and the next request for the same session omits it
- **THEN** the second request does not inherit that setting from the first request

### Requirement: Configuration is snapshotted per turn
The engine SHALL resolve one effective resource and configuration snapshot per turn, with profile overriding engine defaults, which override request settings, which override built-in defaults. Updates MUST NOT change an already running turn.

#### Scenario: Configuration update between turns
- **WHEN** engine configuration changes while one turn is running and another turn starts afterward
- **THEN** the running turn retains its original snapshot and the later turn uses the updated configuration

### Requirement: Events are replayable and correlated
The engine SHALL make the event stream available without a gap between replay and live delivery, including when execution completes before a subscriber begins reading. Turn events MUST retain the initiating submission and turn identities.

#### Scenario: Fast turn and late reader
- **WHEN** a turn finishes before the client reads its event stream
- **THEN** the client can still read every event for that submission in log order, including its terminal event

#### Scenario: Resume from cursor
- **WHEN** a client subscribes after a stored log position
- **THEN** it receives later events in order, followed by new events without duplicates or gaps

### Requirement: Execution completion includes cleanup
The engine SHALL expose execution completion separately from delivery of a terminal event. Completion MUST NOT be reported until the worker has exited and the execution lease is released, including any lease references held by in-flight writes.

#### Scenario: Reuse after completion
- **WHEN** execution completion is reported for a turn
- **THEN** a subsequent request for the same namespaced session can acquire its lease, absent another concurrent owner

#### Scenario: Worker or append failure
- **WHEN** a worker exits unexpectedly or an event append fails
- **THEN** the engine reports failure rather than success and releases the lease when all in-flight writes finish

### Requirement: Engine controls cancellation and worker supervision
The engine SHALL provide execution cancellation and observe worker exit without exposing a session worker. Cancellation MUST NOT allow another writer to acquire the session lease while an earlier write is still in flight.

#### Scenario: Cancel during a write
- **WHEN** execution is cancelled while a persistent write is still running
- **THEN** the session lease remains held until that write has finished

#### Scenario: Existing transport disconnect behavior
- **WHEN** a native event stream disconnects or an A2A stream disconnects
- **THEN** the respective existing durable-native or cancellation-on-drop behavior is preserved

### Requirement: Child agents route through the engine
Child-agent execution SHALL use the engine with an explicit namespace and preserve the parent session and task identities. Child execution MUST NOT require public session construction.

#### Scenario: Child agent invocation
- **WHEN** a child agent is started with a namespace and a parent turn identity
- **THEN** its history is isolated by that namespace while its public session and task IDs match the parent identity
