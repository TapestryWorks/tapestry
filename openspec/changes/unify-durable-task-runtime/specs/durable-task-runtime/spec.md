## ADDED Requirements

### Requirement: Scoped durable admission

The runtime SHALL atomically persist a task's scoped identity, versioned request fingerprint and non-secret resolved execution compatibility record before dispatch. A repeated identical new-runtime request SHALL return the existing task; a different request for the same scoped key SHALL fail with conflict. Legacy wire behavior SHALL be preserved.

#### Scenario: Duplicate submission after restart
- **WHEN** an authorized caller retries the same new-runtime task key and fingerprint after a process restart
- **THEN** the runtime returns its recorded task without dispatching another model or tool call

#### Scenario: Different principal
- **WHEN** an unrelated caller queries a task in another namespace
- **THEN** the runtime does not expose the task or its history

### Requirement: Event-backed lifecycle and confirmed cancellation

The runtime SHALL derive execution outcome from committed events and confirmed execution cleanup. Cancellation intent SHALL be durable and distinguished from verified terminal outcomes. An unknown side effect or incompatible recovery configuration SHALL require reconciliation, never synthetic success or blind retry.

#### Scenario: Cancellation races completion
- **WHEN** the cancel intent is persisted while a worker completes
- **THEN** the coordinator resolves the race from verified terminal evidence without claiming a canceled effect that actually completed

#### Scenario: Tool result not committed at crash
- **WHEN** an external effect may have occurred without a durable result
- **THEN** recovery requires reconciliation and never automatically repeats the tool

#### Scenario: Known complete checkpoint
- **WHEN** the journal, witness, lease and pinned configuration prove a stock ReAct checkpoint is recoverable
- **THEN** the runtime may continue the same logical task from the verified boundary

### Requirement: Protocol-independent coordinator

The runtime SHALL coordinate execution through AgentEngine and keep protocol-specific A2A projections outside the shared lifecycle contract. The SQLite migration SHALL retain existing task identities and reject mismatched event-store generations.

#### Scenario: Reconnect
- **WHEN** the client disconnects from an accepted durable task
- **THEN** execution is not canceled solely by disconnect and its authorized client can query committed progress without dispatching it again
