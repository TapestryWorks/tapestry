# Proposal

## Why

core 中有三个表示“模型”的名字：`ChatModel`（`AgentLoop` 实际调用的 trait）、它的别名 `ModelClient`，以及形状相同、却无法接入 `AgentLoop` 的 `ResponseModel`。即将引入的 `AgentEngine` 需要一个唯一、明确的 LLM 扩展点，因此先把它们统一为 `trait Llm`。项目尚未上线，不需要保留兼容别名。

## What Changes

- 新增 `tapestry_core::model::llm_trait::Llm`（crate 根导出 `Llm`），保持 `complete` 与默认包装 `complete` 的 `stream` 两个方法，语义与现有 `ChatModel` 相同。
- **BREAKING** 删除 `ChatModel`、`ResponseModel` 两个 trait，以及 `ModelClient`、`MockModelClient` 别名。
- `OpenAiChatModel`、`OpenAiResponseModel`、`GenaiModelClient` 及 mock 实现都直接实现 `Llm`。两个 mock 合并为 `MockLlm`，保留 `tool:echo` 等确定性行为。
- `AgentLoop`、`AgentDeps`、`SessionBuilder`、`TapestrySession::spawn*`、CLI、server、adapter 集成测试和示例全部改为使用 `Arc<dyn Llm>`。
- 更新 `docs/architecture.md` 与 `AGENTS.md` 中的相关名称。

## Capabilities

### New Capabilities

（无）

### Modified Capabilities

（无。这是纯重构，模型请求/响应的可观察行为不变，因此 `.openspec.yaml` 设置 `skip_specs: true`。）

## Impact

- `crates/tapestry-core/src/model/**`、`agent/**`、`session.rs`、`memory.rs`、`telemetry.rs`、`mcp.rs`、`lib.rs`、`examples/minimal_turn.rs`、`tests/history_boundaries.rs`
- `crates/tapestry-server`、`crates/tapestry-cli`、两个 adapter 的集成测试
- 公开 API 破坏性改名，线格式不变
- 是 `add-agent-engine` 的前置 change
