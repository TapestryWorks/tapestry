## Why
A working directory and tool allowlist are not an execution boundary. Agents
need local tools that cannot act outside the authority of the task.

## What Changes
- Add an optional tapestry-sandbox crate that implements the core Tool port.
- Provide sandboxed shell, UTF-8 read/write, and exact-match edit tools.
- Add an opt-in CLI mode that replaces the entire host tool set.
- Ship an initial Linux Bubblewrap backend; unsupported or broken backends
  fail closed. No server, MCP, or platform-wide authorization changes.
