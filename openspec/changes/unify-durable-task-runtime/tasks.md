## Planning
- [x] Document current execution and persistence boundaries, lifecycle, compatibility and recovery contract.
- [ ] Review canonical resolved-request/config fingerprint schema and SQLite migration plan.

## Implementation
- [x] Implement protocol-neutral pure lifecycle transition policy and regression tests.
- [x] Implement TaskKey, admission types, scoped fingerprint helper, async store port and revision CAS.
- [x] Implement in-memory store and deterministic concurrency/state-machine tests.
- [ ] Wire trusted resolved request canonicalization and durable lifecycle persistence.
- [x] Add opt-in single-owner coordinator over AgentEngine: first-dispatch claim, duplicate observation, cancel intent, committed completion, orphan quarantine and regression tests.
- [ ] Verify coordinator CI/example, pin resolved resources and persist terminal witness positions.
- [ ] Adapt A2A coordinator without changing wire behavior; add parity tests.
- [x] Add dedicated SQLite schema v1 admission/CAS, generation binding, bounded unfinished scan and reopen tests.
- [ ] Add existing A2A migration and event witness/recovery tests.
- [ ] Add native durable task admission/status/cancel/subscription; leave legacy POST /msg compatible.
- [ ] Implement confirmed cancellation and reconciliation; verify completion races and uncertain external outcomes.
- [x] Add offline lifecycle policy example and docs.
- [ ] Add coordinator runnable examples, docs and failure-injection coverage.
- [ ] Run fmt, strict Clippy, workspace tests and examples; review and merge before closing #27.
