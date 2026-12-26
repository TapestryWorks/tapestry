# Tapestry roadmap

Last updated: 2026-12-26. Baseline: v0.1.0 (`031275c`).

## Direction

Tapestry is a composable Rust Agent Kernel and increasingly a unified Agent Runtime: execute, observe, recover, evaluate and compose native or external harnesses. Preserve the event journal as the source of execution truth and keep optional capabilities outside the kernel where possible. Native ReAct must retain its default behavior. External harness permissions are not equivalent to local tool policies.

This is a prioritized plan, not a release promise. Issues track progress; a feature is done only after implementation, review, regression tests, runnable examples and required CI.

## Current baseline

- Nine workspace crates at v0.1.0; protected tag publishing workflow succeeded.
- Native ReAct, skills/MCP, session identity, SQLite event journal, history compression/recall/personal memory, trace exporters.
- Durable A2A admission and conservative checkpoint recovery; one task DB owner and no arbitrary exactly-once side effects.
- Optional Codex App Server adapter; native HTTP only; uncertain remote effects fail closed.
- Linux/Windows and protocol WASM checks passed; optional macOS CI has not passed at the baseline. GitHub release notes remain to be created.

## v0.1.1 — stabilization

- Verify macOS workspace and Seatbelt isolation; keep optional check status visible.
- Publish release notes and verify installation from crates.io.
- Reconcile outdated documentation and archive completed OpenSpec changes carefully; preserve specification history.

## v0.2.0 — durable runtime, tools and replay (P0)

| Order | Workstream | Tracking | Exit criteria |
| --- | --- | --- | --- |
| 1 | Unified durable task runtime | [#27](https://github.com/TapestryWorks/tapestry/issues/27) | Unified lifecycle/admission, configuration snapshots, lease safety, cancellation/reconciliation, restart tests; retain compatibility with native and A2A interfaces. |
| 2 | Native replay / reconnect | [#25](https://github.com/TapestryWorks/tapestry/issues/25) | Authenticated cursor-based read-only replay and reconnect, namespace isolation and no model/tool re-execution. Can start as a read-only foundation while runtime is designed. |
| 3 | Bounded parallel tools | [#26](https://github.com/TapestryWorks/tapestry/issues/26) | Opt-in concurrency for independent calls, serial default, deterministic projection, recoverable batch boundaries, tests for errors and cancellation. |
| 4 | Async tools | [#24](https://github.com/TapestryWorks/tapestry/issues/24) | Submit/poll/subscribe/cancel, deadlines, durable handles, capability-aware idempotency and reconciliation. |
| 5 | Deterministic replay | [#29](https://github.com/TapestryWorks/tapestry/issues/29) | Offline trajectory and fixture replay with no real tool side effects, deterministic projections and restart/failure coverage. |
| 6 | Agent evaluation | [#28](https://github.com/TapestryWorks/tapestry/issues/28) | Dataset and evaluator interfaces, deterministic metrics, baseline comparison and machine-readable reports. |

Progress: native replay/reconnect (#25) completed in #31/#34. Task runtime
lifecycle and SQLite admission foundations merged in #32/#33; macOS checks
also passed on those increments. The coordinator remains staged work under
#27; do not count the whole runtime as complete until adapter integration,
resolved snapshots and restart reconciliation pass their gates.

Dependencies: runtime contracts before parallel/async writes; read-only replay can be delivered independently; deterministic replay before evaluation. Existing APIs stay compatible unless an explicit breaking change is reviewed. Checkpoints may only resume verified boundaries; unknown effects require reconciliation, not blind retries. Avoid cross-process execution claims without a proven distributed lease.

## v0.3.0 — Context and Memory (P1)

- Typed Context Builder with token-aware layered budgets, provider-aware counting and projection from the event journal.
- Independent memory/retrieval contracts, session/user/reflection/shared memory, knowledge retrieval, optional backends.
- Preserve explicit scopes, deletion controls and provenance. Do not turn external retrieved content into trusted policy.

## v0.4.0 — Multi-agent and external runtimes (P1/P2)

- Agent-as-a-tool and explicit spawn/message/wait/cancel/result contracts over the task runtime.
- Logical identity propagation, artifacts, scoped permissions and resource limits.
- Backend capability negotiation, external-agent durable reconciliation and adapter contract tests before broadening backend support.
- Python / TypeScript protocol SDKs; prefer stable HTTP/events before FFI.

## v0.5.0 — platform (P2)

- Distributed task stores and workers, authenticated remote management, agent console and deployments.
- Multi-tenant isolation, quotas and observability; run load and failure-injection tests before claiming production readiness.

## Contribution and release gates

- Each behavior change gets OpenSpec proposal, design, spec, tasks, and a focused PR.
- Every new capability must include a runnable example in the owning crate, documented command and result, plus success/failure regression tests (see [AGENTS.md](../AGENTS.md)).
- Run cargo fmt, strict Clippy, workspace tests and the example. Test protocol mapping, namespace isolation, cancellation, replay and recovery where affected.
- Add no unchecked task to a release and do not mark implementation or validation done without evidence.
- Release all nine crates at a synchronized version using the protected tag workflow; review changes to release allowlists if adding crates.
