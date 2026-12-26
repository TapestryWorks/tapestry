## Why

Native HTTP and A2A already share AgentEngine, but their task ownership, admission, cancellation, durable recovery and client reconnection are managed separately. A2A persists a protocol-specific projection and witnesses event writes; native persists events, not durable task admission. P0 #27 introduces a shared runtime contract without bypassing the existing session lease.

## What changes

- A protocol-neutral task identity, admission record, resolved execution configuration reference, and lifecycle/status projection.
- A TaskRuntime coordinator over the existing AgentEngine, and storage port with in-memory and SQLite implementations.
- A2A and native adapters map to the shared runtime; retain existing wire compatibility, namespaces, and conservative recovery.
- Native submit/status/cancel/subscribe APIs delivered incrementally, with cursor pages from #25.
- Separate confirmed terminal state from cancellation intent and unknown external side effects.

## Non-goals

Distributed workers, arbitrary exactly-once effects, migrating in-progress external agent turns, replacing the EventStore, universal middleware checkpointing, new harness integrations.
