## Planning
- [x] Document current execution and persistence boundaries, lifecycle, compatibility and recovery contract.
- [ ] Review storage API, exact request/config fingerprint representation and migration plan.

## Implementation
- [x] Implement protocol-neutral pure lifecycle transition policy and regression tests.
- [ ] Implement TaskKey, admission types, lifecycle persistence and store port.
- [ ] Implement in-memory store and deterministic concurrency/state-machine tests.
- [ ] Adapt A2A coordinator without changing wire behavior; add parity tests.
- [ ] Add SQLite versioned migration, admission CAS and witness/recovery tests.
- [ ] Add native durable task admission/status/cancel/subscription; leave legacy POST /msg compatible.
- [ ] Implement confirmed cancellation and reconciliation; verify completion races and uncertain external outcomes.
- [x] Add offline lifecycle policy example and docs.
- [ ] Add coordinator runnable examples, docs and failure-injection coverage.
- [ ] Run fmt, strict Clippy, workspace tests and examples; review and merge before closing #27.
