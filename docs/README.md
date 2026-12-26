# Tapestry user guides

Start with a mock model or local fixture. No model account is required for the
mock-based examples; the first Cargo build may need network access to download
dependencies. Run commands from the repository root unless a guide says otherwise.

| I want to… | Start here |
| --- | --- |
| Build an agent in Rust, register tools, or manage session history | [Rust SDK](sdk.md) |
| Run a single CLI turn or an interactive conversation | [CLI, sandbox and traces](cli.md) |
| Select an external Codex App Server loop | [External agent loop](external-agent-loop.md) |
| Serve native HTTP/SSE, or submit and retrieve durable A2A tasks | [HTTP and A2A](server.md) |
| Understand configuration, IDs, event ordering, and how components fit together | [Architecture](architecture.md) and [session state](session-state.md) |

The examples live in each crate’s `examples/` directory. Use these guides for
prerequisites and expected results. The [repository README](../README.md) has
additional configuration recipes for model providers, memory and telemetry.

- [Publishing releases to crates.io](release.md)

- [Roadmap and active P0 work](roadmap.md)
