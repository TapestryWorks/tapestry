# Design

## Context

`model/mod.rs` 通过 `pub use chat_model::{ChatModel as ModelClient, MockChatModel as MockModelClient}` 提供别名；`ResponseModel` 只是把方法名 `complete` 换成了 `respond`，`AgentLoop` 无法使用它。动机见 proposal.md。

## Goals / Non-Goals

**Goals:**
- 只保留一个 LLM trait：`Llm`。
- 所有具体模型都可以 `Arc<dyn Llm>` 的形式注入。

**Non-Goals:**
- 不修改 `ModelRequest`、`ModelResponse`、`ModelStream` 的结构。
- 不修改 provider 映射或 token 统计逻辑。

## Decisions

1. **合并而不是改名后并存。** `ChatModel` 与 `ResponseModel` 的签名等价。如果保留两个 trait，再通过 blanket impl 桥接到 `Llm`，会触发孤儿/重叠实现冲突。直接合并最简单。具体类型名（`OpenAiChatModel`、`OpenAiResponseModel`）保留，它们代表不同的 provider 端点。
2. **文件布局。** 新建 `model/llm_trait.rs`，与 `agent/agent_trait.rs`、`formatter/formatter_trait.rs` 的命名风格一致。`chat_model/` 和 `response_model/` 目录只保留具体实现，删除各自的 `*_trait.rs`。
3. **合并 mock。** `MockChatModel` 与 `MockResponseModel` 合并为 `MockLlm`，行为与原 `MockChatModel` 一致。
4. **不保留别名。** 用户已确认项目未上线，可以直接破坏兼容。`compatibility_tests` 中针对旧路径的断言删除或改写为新路径。

## Risks / Trade-offs

- [机械改名波及面大] → 编译器会报出所有遗漏的位置。以 `cargo clippy --workspace --all-targets -- -D warnings` 通过作为完成标准。
- [`GenaiModelClient` 名称中仍有 “ModelClient”] → 它是具体类型，不是 trait，暂时保留，避免扩大范围。
