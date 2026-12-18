## ADDED Requirements

### Requirement: Persistent A2A task ownership and progress
The durable router SHALL store task identity and ownership before starting execution. Reconnect and restart SHALL preserve visibility for the same principal.

#### Scenario: Client disconnects
- **WHEN** the client disconnects from a durable task
- **THEN** execution keeps running unless explicitly canceled, and the task remains queryable by its ID

#### Scenario: Server reopens
- **WHEN** the server restarts with the same databases
- **THEN** task identity and available artifacts survive, and a different principal cannot retrieve the task

### Requirement: Safe checkpoint recovery
The built-in ReAct policy SHALL resume only when the event log proves a complete tool batch and model-iteration completion. Recovery SHALL NOT automatically repeat any recorded tool call.

#### Scenario: Completed tool batch
- **WHEN** execution was interrupted after the verified checkpoint
- **THEN** the next model step observes prior tool results using the original task identity

#### Scenario: Tool outcome unknown
- **WHEN** a started tool lacks a committed result
- **THEN** the task is marked failed with a reconciliation message and the tool is not dispatched again
