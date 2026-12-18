## Context
A2A task management is an outer projection; core events remain authoritative for execution.

## Decisions
- Persist admission and the A2A projection separately from the core event log.
- Own the task DB for one process at a time; reuse existing SQLite session leases and isolate A2A from native sessions by namespace.
- A safe checkpoint requires the last entire tool batch and its model-iteration completion. Recovery re-enters the stock ReAct model step without dispatching recorded tool calls. Unsafe boundaries require manual reconciliation.
- Keep the in-memory router constructor behavior. Prefer verified principals for durable routes exposed to multiple users.

## Trade-offs
- This does not persist arbitrary custom agent or middleware state, nor provide exactly-once semantics for remote side effects or repeated HTTP submissions.
- Terminal snapshots are retained and require storage planning.
