# Optional external Codex agent loop

Tapestry's existing internal ReAct execution is unchanged. A Rust application
can register another turn-level backend through `ExternalAgentLoop`, then
select it through `AgentProfile.kind`. Codex App Server is the first implementation.

```text
AgentEngine -> selected profile
  react -> AgentFactory / ReactAgent -> local model + tools
  codex -> ExternalAgentLoop -> tapestry-agent-codex -> Codex App Server (stdio)
```

The latter is not an LLM provider. Codex runs its own reasoning, tools and
context. Tapestry owns the logical IDs, event journal, session lease, event
stream and cancellation boundary. It observes the remote actions, never
dispatches them again.

## SDK

Add `tapestry-agent-codex` explicitly to an application. Register a real local
LLM if both paths are needed; the offline example uses MockLlm for the local
path only. Register the backend before building:

```rust,ignore
let codex = CodexAgent::new("/absolute/path/to/codex", "/absolute/workspace", "my-local-account")?;
let engine = AgentEngine::builder(local_llm)
    .external_agent_kind("codex", Arc::new(codex))
    .config(EngineConfig {
        agents: [("coding".into(), AgentProfile {
            kind: Some("codex".into()), ..Default::default()
        })].into(),
        ..Default::default()
    })
    .build().await?;
let mut request = TurnRequest::new("Inspect the project", store.clone());
request.profile = Some("coding".into());
let mut execution = engine.start_turn(request).await?;
```

Keep the session ID and same event store (SQLite for process restarts), profile
and backend identity. Keep the same trusted account/CODEX_HOME. Do not reuse
an installation ID for different account/configuration state. Do not operate the
same external thread concurrently from another client; Codex does not expose
an atomic compare-and-start operation for this adapter. Do not reuse a
session across internal/external backends. The initial external routing
reservation is persisted during session configuration before the first
TurnStarted. If only this reservation survives a restart, the same backend
can start the first turn; switching backend is still rejected. The backend uses fresh owned child
processes and `thread/resume`, then verifies the last remote turn before
sending new input. An uncertain or failed turn blocks further submissions on
that session; inspect the external action outcome rather than blindly retry.

Use optional `.model("...")` and `.timeouts(...)` on CodexAgent; default model
is selected by the installed Codex configuration. Local model/prompt overrides,
explicit iteration cap, time-context overrides, memory, middleware, tracing
and explicit local tool/skill filters are not supported by the external path. Explicit overrides are rejected
to avoid silently applying different permissions. Keep internal-only settings
on a separate named ReAct profile, not global defaults. Local resources are not
exported to external Codex tools.

## Offline runnable example

Requires Python 3 on Unix for the deterministic mock executable. No auth,
network or model calls are needed:

```sh
cargo run -p tapestry-agent-codex --example external_loop
```

Expected: one external action and "assistant: marker" on the first turn, then
"assistant: marker" on the resumed turn, with each marked completed.

## Local CLI and server

Opt-in feature, no change to default builds:

```sh
cargo run -p tapestry-cli --features codex -- --codex-program /absolute/path/to/codex \
  --codex-installation local-account -p "Summarize this project"

cargo run -p tapestry-server --features codex -- --codex-program /absolute/path/to/codex \
  --codex-cwd /absolute/workspace --codex-installation local-account --protocol msg
```

These commands use the existing configured Codex login and may use model
quota. The CLI uses the current working directory. Optionally set
`--codex-model`. The server rejects explicit local `--model` and
`--system-prompt` flags when Codex is selected. Server backend is loopback native HTTP/SSE only; A2A execution
is intentionally rejected for external kinds until A2A cancellation and durable
external reconciliation are verified. SDK `EngineExecution::cancel` and
`wait` support cooperative interruption. A terminal event denotes the verified
remote status; a timeout or disconnect is an uncertain outcome, not successful
rollback. Native turn events remain in the configured event store; this version does not add a new SSE replay endpoint.

## Security and contract boundaries

The operator chooses the executable and workspace. The adapter verifies the
effective read-only/no-network shell policy and never-approve response. It
rejects every unsolicited server request instead of approving. This is NOT a
workspace-only read isolation boundary: Codex read-only shell policy may allow broader reads,
and Codex's configured MCP servers/plugins/skills are trusted by its operator
and are not constrained by the local shell sandbox. Use a dedicated trusted
Codex installation configured for your environment; do not expose the backend
to untrusted multi-user requests. The child inherits a small allowlist of
runtime/login/proxy environment variables, not the entire parent environment.

Implementation uses the verified 0.179.0 protocol shape (not a guarantee for
future versions). JSON-RPC is bounded to 8MiB frames and 128 early
notifications. Larger history snapshots fail closed. Thread/turn mismatches
are ignored for notifications; mismatched resumed/read threads are errors.
Command outputs retain shell text; other observed tool results retain the
structured provider item as JSON in the canonical result output. A completed
web search does not require a generic status field. Cancellation can leave
an unmatched tool call. An explicit interrupt RPC rejection can race a
terminal notification; protocol, transport and unsolicited-request errors
instead fail the turn closed. No fake tool success or model-request iterations. Cumulative token
totals are differenced against the previous verified total; unknown usage
omits TokenCount rather than pretending zero. New session binding events are
classified as Session, ignored by conversation projection and carried in the
native protocol; external IDs are not fed to internal models.


### Validation

On 2026-12-22 the actual Rust SDK example ran against local Codex CLI 0.179.0
with the operator's existing login, in a temporary directory with a single
synthetic marker file. It observed a completed commandExecution item, returned
`TAPESTRY_RUST_BRIDGE_VERIFIED`, and received a completed terminal turn.
No existing project or thread was modified. The separate earlier direct
protocol smoke confirmed resume across process restarts and interrupt of an
actively executing command. Rust fixture tests cover both paths, including
SQLite re-open and cancelled turns with incomplete tool items. No write-capable
or approval-forwarding execution was exercised.


Final local verification: workspace tests with all features = 428 passed,
0 failed, 2 ignored; strict Clippy with all targets/features and fmt check
passed. Offline Rust SDK example resumed two turns. Opt-in CLI fixture printed
the remote tool/result and both text responses; local native HTTP/SSE fixture
produced the binding, tool and confirmed terminal events without local model
iterations. OpenSpec strict validation passed.
