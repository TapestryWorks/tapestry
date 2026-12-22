## 1. Core
- [x] Add external loop port, named registration, durable binding, canonical observation and cooperative cancel.
- [x] Keep stock ReAct default and checkpoint recovery separate; reject ambiguous backend switching and unsupported internal settings.
## 2. Codex
- [x] Implement bounded stdio JSON-RPC, create/resume/thread-read, stream, usage and interrupt.
- [x] Verify effective policy and fail closed on unexpected requests, stream failure and foreign events.
- [x] Compose optional CLI and native loopback HTTP server features; reject A2A external execution.
## 3. Verification
- [x] Add offline subprocess fixture, SQLite restart, cancel, failure and policy tests.
- [x] Complete final workspace tests (428 passed, 2 ignored), strict Clippy and runnable SDK/CLI/native HTTP examples.
- [x] Record actual Rust adapter real CLI validation (local v0.179.0, synthetic read-only marker; completed).
