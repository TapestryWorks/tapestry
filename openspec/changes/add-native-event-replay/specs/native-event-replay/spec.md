## ADDED Requirements

### Requirement: Read-only native event replay
The server SHALL expose ascending pages of committed native session events after an exclusive log-position cursor, with a default limit of 100 and maximum 200. It SHALL return the visible head, next cursor, and whether more committed events remain, without starting or changing execution.

#### Scenario: Reconnect after disconnect
- **WHEN** a client requests pages using the last processed log position
- **THEN** it receives committed events in order without duplicates or re-execution, and can poll again when caught up

#### Scenario: Unknown session or invalid cursor
- **WHEN** a session is missing or a cursor is beyond the visible head
- **THEN** the server returns 404 or 400 respectively, rather than opening a new session

### Requirement: Replay isolation
Replay SHALL use the same trusted agent/principal namespace as submission, require the configured principal, sanitize error messages, and mark successful pages no-store.

#### Scenario: Cross-principal access
- **WHEN** another principal requests an existing session ID
- **THEN** it receives 404 without session events; missing required identity receives 401

### Requirement: Live native event reconnect
The native server SHALL provide a read-only SSE session stream after an exclusive committed event position. Each data frame SHALL carry its log position as SSE id. Last-Event-ID overrides the initial query cursor. The stream SHALL follow appends after replay without gaps or duplicate positions and SHALL NOT start or cancel a turn.

#### Scenario: Reconnect and follow another turn
- **WHEN** an authorized client opens the stream with a previously processed cursor
- **THEN** it receives subsequent committed events in position order, including newly appended events, without dispatching a turn
- **AND** closing the observer does not affect execution
