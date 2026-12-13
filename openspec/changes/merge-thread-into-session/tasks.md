# Tasks

## 1. Module restructuring and collisions

- [x] 1.1 Rename the worker's private `Session` struct to `SessionState` in `thread.rs`; verify with `cargo check -p tapestry-core`.
- [x] 1.2 Move `thread.rs` → `session/mod.rs` and `session.rs` → `session/restore.rs` with `git mv`; update `lib.rs` `mod`/re-exports and `engine/agent_engine.rs` paths; verify with `cargo check --workspace`.

## 2. Scripted rename

- [x] 2.1 Replace `Thread*`/`thread_*`/`threadId` identifiers and the word "thread(s)" across `crates/`, excluding `thread_local`, `thread_rng`, `pthread`, `SQLITE_*THREAD*` and tokio `multi_thread`; verify by `grep -rniw thread crates` showing only intended exclusions.
- [x] 2.2 Fix duplicate bindings and name collisions (`TurnIdentity`, telemetry, session restore functions); verify with `cargo check --workspace --all-targets`.
- [x] 2.3 Rename the SQLite column `thread_id` → `session_id` in schema and queries; verify with the sqlite store tests.
- [x] 2.4 Check AG-UI `threadId` and A2A `contextId` mappings against their specs; verify with the adapter integration tests.

## 3. Docs and specs

- [x] 3.1 Update `docs/architecture.md`, `docs/session-state.md`, `README.md`, `AGENTS.md` to session terminology; verify with `grep -niw thread` on those files.
- [x] 3.2 Update `openspec/specs/thread-events/spec.md` and historical `openspec/changes/*` for terminology; verify with `openspec validate --all`.

## 4. Verification

- [x] 4.1 Run `cargo fmt --all -- --check`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace`; all pass.
- [x] 4.2 Run `cargo run -p tapestry-core --example minimal_turn`; it completes with expected output.
