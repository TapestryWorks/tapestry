## Why
Tapestry should select an external agent harness such as Codex without replacing its existing ReAct loop or treating the harness as an LLM.

## What Changes
- Register named external agent loops alongside internal agents, selected by profile; default remains react.
- Add optional tapestry-agent-codex crate, local stdio App Server, and opt-in CLI/server features.
- Preserve canonical message/action events and durable thread/turn routing, cooperative interruption, and fail-closed recovery.

## Non-goals
No automatic approval, workspace-write access, tool export, external checkpoint replay, account sharing, or switching a bound session between backends. A2A task cancellation is not yet equivalent to independently verified external cancellation; external execution is disallowed through A2A in v1.
