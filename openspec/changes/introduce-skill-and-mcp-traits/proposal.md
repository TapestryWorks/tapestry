# Proposal

## Why

Skill 和 MCP 目前没有抽象：skill 只能从本地目录读取，MCP 只能通过 `ToolRegistry::register_mcp_server` 连接后直接展开进工具表。skill catalog 还以私有字段 `skill_catalog` 藏在 `ToolRegistry` 中，再由 `Agent::reasoning` 读出拼进 system prompt。即将引入的 `AgentEngine` 需要把 skill 和 MCP server 作为独立资源维护，并允许按 agent 选取子集，因此先为它们建立 trait，并拆开 catalog 与工具表的耦合。

## What Changes

- 新增 `trait Skill`，提供名称、描述和加载内容。新增基于 `SKILL.md` 目录的实现 `FileSkill`，校验规则与现在相同。允许使用方以纯内存方式实现 skill。
- 新增 skill 集合类型（`Skills`），负责名称校验与去重，并生成 `load_skill` 工具和 catalog 文本。
- 新增 `trait McpServer`，提供服务器名称和异步 `connect`，返回该服务器的工具。现有 stdio 和 Streamable HTTP 实现改为实现这个 trait。工具的限定名（`mcp__{server}__{tool}`）由框架统一施加，自定义实现无法绕过。
- **BREAKING** 删除 `ToolRegistry::register_skills`、`ToolRegistry::register_mcp_server` 和 `ToolRegistry.skill_catalog`。skill catalog 改由 agent 依赖（`AgentDeps`）中的 skill 集合提供。
- CLI 改为通过 `FileSkill` 与新 API 注册 skill。

## Capabilities

### New Capabilities

- `agent-skills`：skill 的定义、校验、catalog 注入和 `load_skill` 工具行为。
- `mcp-tools`：MCP server 的连接、工具发现、命名和调用结果映射。

### Modified Capabilities

（无）

## Impact

- `crates/tapestry-core/src/skills.rs`、`mcp.rs`、`tool.rs`、`agent/agent_trait.rs`、`session.rs`（builder 注入 skill 集合）、`lib.rs`
- `crates/tapestry-cli/src/config.rs`
- `docs/architecture.md`
- 是 `add-agent-engine` 的前置 change
