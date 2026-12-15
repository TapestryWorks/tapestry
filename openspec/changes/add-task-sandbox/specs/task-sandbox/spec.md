## ADDED Requirements

### Requirement: Task-scoped execution boundary
The sandbox SHALL execute its provided tools under the same task-local
filesystem and network restrictions. A backend that cannot apply the
restrictions SHALL fail closed.

#### Scenario: Read-only review
- **WHEN** an agent runs shell and file tools with a read-only workspace and optional writable output mount
- **THEN** it can read the workspace and write to the output mount but cannot mutate the workspace or open network sockets

#### Scenario: Missing isolation backend
- **WHEN** the host cannot establish the sandbox
- **THEN** initialization or tool execution fails without running an unconfined tool

### Requirement: Exact file edits
The edit tool SHALL atomically replace a unique non-empty UTF-8 match inside a
writable task mount.

#### Scenario: Ambiguous replacement
- **WHEN** the old text is absent or occurs more than once
- **THEN** the tool fails and leaves the file unchanged
