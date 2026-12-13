# Design

## Context

Today `thread.rs` holds the public handle, builder, worker loop and a private `Session` struct, while `session.rs` holds restore/lease/replay logic and `store::port` already exposes `SessionLease`. `TurnIdentity.session_id` is typed `ThreadId`. See proposal.md for motivation. The project is unreleased, so wire and storage compatibility are not required.

## Goals / Non-Goals

**Goals:**
- One name, "session", for the entity (ID, handle, builder, settings, module).
- One `session` module owning handle, builder, worker and restore, with a clear boundary: engine (shared resources) → session (stateful entity) → turn.

**Non-Goals:**
- No behavior change: event order, settings precedence, serialized turns.
- No moving `clock`/`store` into the engine, no `TurnRequest` refactor; these are separate changes.
- No compatibility aliases or database migration.

## Decisions

1. **Rename mechanically, in a clean tree, in two commits.** Commit 1: move files and resolve collisions by hand. Commit 2: scripted word-boundary replacement, then fix compile errors. Alternative (hand edits of ~1250 sites) rejected as error-prone.
2. **Module layout:** `thread.rs` → `session/mod.rs` (handle, builder, worker); old `session.rs` → `session/restore.rs`. Public paths are re-exported from `lib.rs` (`TapestrySession`, `SessionBuilder`, `SessionHandle`, `TurnIdentity`).
3. **Collision handling first:** the worker's private `Session` becomes `SessionState` before the global rename, so `SessionId`/`session_id` replacements cannot clash with it. `PreparedSession`, `SessionHistory` and `SessionLease` keep their names. Duplicate local bindings (e.g. `session_id` plus a renamed `thread_id`, telemetry's `session` key-value) are resolved by compiler errors.
4. **Replacement scope:** identifiers `Thread*`/`thread_*`/`threadId` and the word "thread(s)" in comments, tests and docs. Excluded: `thread_local`, `thread_rng`, `pthread`, `SQLITE_*THREAD*`, tokio `multi_thread` and similar. AG-UI `threadId` and A2A `contextId` are external names: adapters read/write them but map from `SessionId`; AG-UI wire naming is kept only where the AG-UI 1.0 spec requires it.
5. **Storage:** SQLite column `thread_id` → `session_id` with no migration; old databases are unsupported.
6. **Specs:** the capability path `thread-events` stays (not renamed in place); its requirement text is updated. Historical openspec change documents are updated for terminology too, as requested.

## Risks / Trade-offs

- Blanket replace touches an external AG-UI field → verify against `tapestry-adapter-agui` tests and the AG-UI 1.0 field names before replacing there.
- Over-matching of "thread" (tokio, SQLite) → exclusion list plus a post-replace grep of remaining `thread` hits.
- Breaking wire/DB → acceptable as unreleased; call out in the proposal.
- Large diff hides logic changes → keep the move commit separate and run fmt, clippy and the full test suite.

## Migration Plan

None for data. Rollback is reverting the change; deployments must discard existing event logs and SQLite files.
