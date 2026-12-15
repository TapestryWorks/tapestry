## Context
The framework's tool allowlist decides which tools are exposed. It does not
restrict filesystem and network effects of an exposed shell command.

## Goals / Non-Goals
Use one task scope for shell and filesystem operations, default to read-only,
and do not depend on prompt instructions. Do not add a dependency from core
to the platform-specific adapter. Do not implement remote workers, quotas,
approvals, or isolation for separately registered tools in this change.

## Decisions
- Linux Bubblewrap with dedicated mounts, namespaces, stripped environment,
  no inherited capabilities, a socket-denying seccomp filter, and wall-clock
  and output bounds. Unsupported targets fail closed.
- File tools use a fixed helper in the same jail. Writes are atomic; editing
  requires a unique old-text match and rejects links at the file tool surface.
- CLI selects either host or sandbox tools, never both. Trusted embedder
  supplies dedicated mounts. Existing application and MCP tools remain outside
  this adapter and must be independently controlled.
