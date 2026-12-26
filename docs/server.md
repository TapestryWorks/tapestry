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
