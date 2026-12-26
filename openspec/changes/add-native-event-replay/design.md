## Decisions
Use the existing namespaced EventStore and its indexed read_before operation. Capture the visible head and use contiguous positions to calculate a bounded ascending page; reject inconsistent pages. Reuse the same namespace helper as submission. No execution lease, task admission, model or tool invocation is needed. Preserve the native protocol and A2A routes. SQLite and in-memory backends implement indexed/bounded reads; custom stores may use the trait fallback.

## Trade-offs
Count-bounded pages do not cap individual event payload size. The client polls for later events; live SSE reconnect and retention/compaction are separate work. Unknown sessions and other principals' sessions are indistinguishable. Session log projection includes configuration events; clients correlate by turn ID.
