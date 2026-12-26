# Serve a Tapestry agent over HTTP and A2A

## Run a local smoke example

Requires Rust stable, a working C compiler (for SQLite), and Python 3. This
uses the compiled Tapestry binary, a mock model, and only loopback traffic. It
allocates a free port, creates both databases in a temporary directory, and
stops both server processes when finished.

```sh
cargo build -p tapestry-server
python3 crates/tapestry-server/examples/http_durable.py target/debug/tapestry-server
```

On Windows, pass `target/debug/tapestry-server.exe` instead. If Cargo uses a
custom target directory, pass the binary from that directory.

Expected output:

```text
Native SSE: turn_complete
A2A SSE: TASK_STATE_COMPLETED
Native replay after process restart: identical turn events
Native SSE reconnect after restart: terminal event replayed
A2A after process restart: Echo: durable demo (same task ID and artifacts)
```

This checks persistence of a **completed** task across two server processes.
It does not simulate a power loss or claim that an arbitrary in-flight tool
can be safely repeated. Recovery at tool boundaries is covered by the
`durable_a2a_restart_preserves_id_and_never_repeats_tools` server regression test.

## Try individual HTTP calls

In a dedicated unused terminal, run this with a new scratch database path:

```sh
scratch=$(mktemp -d)
cargo run -p tapestry-server -- --mock --protocol msg,a2a \
  --event-db "$scratch/events.sqlite" --a2a-task-db "$scratch/tasks.sqlite"
```

In a second terminal:

```sh
base=http://127.0.0.1:8000
curl -fsS "$base/healthz"
curl -fsS "$base/.well-known/agent-card.json"
curl -fsSN "$base/msg" -H 'Content-Type: application/json' \
  --data '{"type":"start_turn","content":"Hello"}'
curl -fsS "$base/message:send" \
  -H 'Content-Type: application/a2a+json' -H 'A2A-Version: 1.0' \
  --data '{"message":{"messageId":"demo-1","role":"ROLE_USER","parts":[{"text":"Hello"}]},"configuration":{"returnImmediately":true}}'
# Replace TASK_ID with task.id from the preceding response.
curl -fsS "$base/tasks/TASK_ID" -H 'A2A-Version: 1.0'
```

Native SSE emits ordered Tapestry events and ends with `turn_complete` on
success. A2A can return `TASK_STATE_WORKING` before completion; poll the same
ID until a terminal status. For live updates, use `POST /message:stream`
when submitting or `POST /tasks/{id}:subscribe` while the task is active.
Stop the server with Ctrl-C. Restart it with the same paths and agent ID
before querying a saved task. Delete the scratch directory only after the
server has stopped and you no longer need its data.

## Persistence and troubleshooting

- Keep both SQLite databases together, and back them up while stopped. One
  process owns a durable task database. Do not replace just the event log:
  the task database checks its identity and fails closed if it changes.
- A lost connection does not cancel a durable A2A task. Store the returned
  task ID; a new submit is a new task, not a retry. If an interrupted tool may
  already have run, reconcile its external effects before retrying. Automatic
  continuation is limited to a verified checkpoint in the stock ReAct policy.
- A2A uses `A2A-Version: 1.0` (or the `A2A-Version=1.0` query parameter).
  If the card or A2A route is missing, check that `--protocol` includes `a2a`.
  If port 8000 is already used, choose a different loopback address with
  `--bind`. Behind a reverse proxy, set `--base-url` to the advertised URL.
- The standalone binary is a local demo by default. Anonymous clients can
  get a task by ID but cannot list tasks. For shared service use, embed
  `durable_router` with `require_principal` and trusted authentication
  middleware supplying `A2aTaskPrincipal`. The older embedded in-memory
  routers do not provide durable task recovery.

## Reconnect to a native session

After disconnecting, do not resubmit the same task. Keep the logical session
ID and last processed log position from native SSE. Retrieve committed events:

```sh
curl -fsS "$base/sessions/SESSION_ID/events?after=0&limit=100"
```

The JSON response contains `events` (ascending by log position),
`next_after`, `head` (the committed position at the start of this page), and
`has_more`. Default limit is 100, maximum 200. Use `next_after` in the
next request until caught up; poll the same cursor for later events. A
caught-up page is empty; a cursor beyond the head returns 400. Session
configuration events may be present; correlate turn events by turn ID.
An unknown session (including another principal's or agent's session)
returns 404. With trusted authentication required, missing principal is
401. Error messages are sanitized and responses are marked no-store.

The endpoint is read-only and does not restart execution or claim a task
will recover after a process crash. The page endpoint is bounded polling. For a live session stream, connect to
`GET /sessions/{session_id}/events/stream?after=POSITION` instead. Each frame
carries an SSE id equal to the committed event log position. On reconnect,
`Last-Event-ID` overrides the query cursor (the browser reuses the original
URL). The stream replays committed events then follows new appends, including
subsequent turns. Close the observer when done; it never cancels or starts
execution. Unknown sessions or out-of-range cursors fail as on the page API.
The current event stores retain their append-only logs; no pruning or cursor
expiration policy is introduced here.

## Task lifecycle policy (development foundation)

The protocol-neutral lifecycle transition policy is available as
`tapestry_server::TaskPhase` and `TaskSignal`. It is a pure rule, not a
persistent task manager. Existing native and A2A execution routes retain their
current behavior. The coordinator must verify evidence and persist transitions
before exposing them.

```sh
cargo run -p tapestry-server --example task_lifecycle
```

Expected: cancel requested; verified completion wins (Completed); unknown
effect requires reconciliation and cannot be restarted (ReconciliationRequired).

The same example exercises the async `TaskAdmissionStore` port and its in-memory
reference implementation: only one Created result for a scoped key, identical
retries return Existing, and stale lifecycle revisions are rejected. The
caller supplies deterministic canonical non-secret request bytes and a
configuration revision. The store is not durable and does not dispatch work.

## Dedicated SQLite admission store (development foundation)

`SqliteTaskAdmissionStore::open(path, event_generation)` offers the same
atomic admission and revision CAS interface as the in-memory store. Open a
**separate** database file; use an actual stable event-store generation from
the trusted coordinator, not an arbitrary default. Schema version 1 binds the
file to that generation and refuses unrelated databases. It does not migrate
the existing A2A TaskDb, verify event witnesses, dispatch work or resume
tasks. `unfinished(namespace, after, limit)` pages recovery candidates only;
a coordinator must validate evidence before acting. Cancel intent and existing
admissions survive reopen. A lost acknowledgement is not permission to dispatch
again: an identical retry returns Existing.

```sh
cargo run -p tapestry-server --example sqlite_task_admission
```

Expected: the reopened task remains CancelRequested, an identical retry
returns the existing record, and a deliberately unknown outcome moves to
ReconciliationRequired without executing anything.

## Opt-in task coordinator (SDK foundation)

A trusted host can share one `Arc<TaskCoordinator>` over an AgentEngine and
one admission/event-store pair. `CoordinatedTaskRequest` hashes the fixed
request fields (content, name, profile, settings and deployment revision);
never put credentials in those fields. The caller must supply trusted scope
and revision, and keep the engine configuration stable for this deployment.
This is request compatibility, not yet an atomically persisted resolved
resource snapshot. The engine retains its existing session lease and loop.

`start` claims Running before dispatch, so it means dispatch claimed, not
proof the worker is active. Identical retries only observe the existing row.
The caller can drop its future without aborting the admitted execution.
`status` reads the row; `cancel` persists intent before signaling the engine.
Only committed matching TurnComplete with successful cleanup yields Completed.
Aborts, errors, failed starts and missing/ambiguous events require
reconciliation, not synthetic cancellation or automatic retry.
`reconcile_inactive` quarantines an inactive row under the session lease;
call it only during startup or operator reconciliation by the sole owner.
It does not verify old event witnesses or redispatch work.

Use a single coordinator per database pair, bind store generation explicitly,
and do not share ownership across processes. The legacy /msg and A2A routes
are unchanged; external execution, resolved config pinning, verified restart
recovery, durable terminal witness positions and migration remain future work.

```sh
cargo run -p tapestry-server --example task_coordinator
```

Expected: a mock engine turn completes once with SQLite events and admission;
a duplicate returns the same Completed record without dispatching work.
