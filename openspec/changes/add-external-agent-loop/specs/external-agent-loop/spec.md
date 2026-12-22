## ADDED Requirements
### Requirement: Selectable turn-level external loop
The engine SHALL support explicitly registered external kinds, selected through the existing profile kind. ReAct remains the default. External execution SHALL NOT invoke the local model or dispatch observed remote tool calls.
#### Scenario: Default profile
- **WHEN** the caller does not select an external backend
- **THEN** the existing internal loop behaves unchanged
#### Scenario: External agent selected
- **WHEN** a registered external kind is selected
- **THEN** the backend drives the turn and canonical events are emitted

### Requirement: Durable binding
The engine SHALL persist backend/thread/turn identity under the session lease and reject switching a bound session between backends.
#### Scenario: Follow-up after restart
- **WHEN** a previous external turn is verified terminal and the same backend is selected
- **THEN** the adapter resumes the saved external thread and submits only the new user message

### Requirement: Fail closed on uncertain outcomes
The adapter SHALL validate RPC responses and scope, reject unsupported security policy, and not replay an uncertain external turn.
#### Scenario: Unexpected server approval
- **WHEN** an external backend requests client approval in v1
- **THEN** it is denied and the turn does not automatically continue

### Requirement: Cooperative interrupt
Cancel SHALL request external interruption after there is evidence the remote turn started and wait for the verified terminal state or report uncertainty.
#### Scenario: Cancel an executing remote command
- **WHEN** the caller cancels an ongoing external turn
- **THEN** a terminal interrupted status is projected as TurnAborted without inventing successful tool results
