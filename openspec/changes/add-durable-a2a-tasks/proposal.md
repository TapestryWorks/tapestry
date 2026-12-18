## Why
A2A tasks must remain queryable after closing a client or restarting the server.

## What Changes
- Add a SQLite-backed A2A server mode and enable it in the standalone binary.
- Rebuild running task state from the existing event log after restart.
- Resume the built-in policy only from a proven checkpoint; do not replay tools.
