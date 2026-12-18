## Context
A2A task management is an outer projection; core events remain authoritative for execution.

## Decisions
- Persist admission and the A2A projection separately from the core event log.
- Hold SQLite exclusive ownership of the actual task database. Reuse session leases and isolate A2A from native sessions by namespace.
- Bind to the event database identity and store a per-session sequence and hash-chain witness in the task database before an appended execution event is acknowledged. Recovery validates the complete history before updating a saved projection. A crash between core append and witness can conservatively require reconciliation.
- A safe checkpoint requires the last entire tool batch and its model-iteration completion. Recovery re-enters the stock ReAct model step without dispatching recorded tool calls. Unsafe boundaries require manual reconciliation.
- Keep the in-memory router constructor behavior. Prefer verified principals for durable routes exposed to multiple users.

## Trade-offs
- This does not persist arbitrary custom agent or middleware state, nor provide exactly-once semantics for remote side effects or repeated HTTP submissions.
- Terminal snapshots are retained and require storage planning.
