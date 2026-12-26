## Why
Native clients lose their SSE connection without cancelling work but cannot retrieve committed events without starting a new request. Provide a read-only reconnect primitive (part of #25).

## What Changes
- Add GET /sessions/{session_id}/events with exclusive cursor and bounded forward pages.
- Reuse native agent/principal namespaces, redact errors, and prevent caching.
- Poll to catch up after disconnect; no new task or continuous SSE subscription in this change.
