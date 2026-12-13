# Tasks

## 1. Engine-owned execution and session lifetime

- [x] 1.1 Add engine turn-request and execution-result APIs for identities, per-request settings/profile, namespace/store, replayable events, cancellation, and completion; verify request validation and identity-correlation tests.
- [x] 1.2 Move managed lease acquisition, duplicate-turn validation, history replay, session startup, and worker supervision behind the engine; test consecutive restored turns, concurrent conflicts, duplicate IDs, startup failures, and cleanup.
- [x] 1.3 Add completion-aware lease/write tracking and test that cancellation or worker exit cannot release a lease during a detached persistent write; verify completion permits subsequent acquisition and reports worker/write failure.
- [x] 1.4 Apply one namespaced store consistently to replay, lease, writes, subscriptions, and cancellation; test same public session ID across namespaces and preservation of native principal/agent isolation.

## 2. Turn ownership and request configuration

- [x] 2.1 Replace the session-to-`engine.forward` callback with an injected shared resource resolver and direct Session → Turn → Agent execution; test a fresh agent and exactly one `forward` per turn, including multiple model/tool iterations.
- [x] 2.2 Resolve one per-turn snapshot after applying request settings and reuse it for the configuration event and the entire turn; test precedence, profile selection, concurrent hot updates, invalid settings, and no settings inheritance between requests.
- [x] 2.3 Preserve turn event order, submission/turn identity, configuration event correlation, middleware hooks, failed-turn history repair, and trace delivery; verify focused core regression tests for success and failure.
- [x] 2.4 Route child-agent execution through the engine with explicit namespace and inherited identity; test identity propagation, namespace isolation, and duplicate-task behavior.

## 3. Streams, cancellation, and clients

- [x] 3.1 Expose ordered replay/live event subscriptions and a distinct execution-completion result; test fast completion, late and slow readers, cursor resumption, stream retention, and terminal-event versus lease-release ordering.
- [x] 3.2 Migrate native and A2A server paths to engine execution and control; test native disconnect durability, A2A disconnect and task cancellation, worker failure, and namespace access.
- [x] 3.3 Migrate CLI multi-prompt execution to repeated engine requests with the same session/store and explicit settings; test cross-turn history, rendering, failure handling, and configuration-event filtering.
- [x] 3.4 Migrate examples and remaining callers, remove public SessionBuilder/SessionHandle/TapestrySession execution exports, retain needed identity exports, and verify workspace compilation plus child-agent and public-API tests.
- [x] 3.5 Update architecture and public API documentation for engine-only access, request-scoped settings, lease/completion semantics, and migration; verify examples match the new API.

## 4. Integration verification

- [x] 4.1 Run focused core, CLI, server, and protocol/adapter regression tests, including managed recovery, concurrency, cancellation, streaming, and existing wire serialization.
- [x] 4.2 Run `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings`, and `cargo test --workspace`; resolve regressions caused by the change.
