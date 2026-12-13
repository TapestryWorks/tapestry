# Tasks

## 1. 引入 Llm trait

- [x] 1.1 新建 `model/llm_trait.rs` 定义 `Llm`（`complete` + 默认 `stream`），迁移原 `ChatModel` 的默认 stream 单测，`cargo test -p tapestry-core model::llm_trait` 通过
- [x] 1.2 让 `GenaiModelClient`、`OpenAiChatModel`、`OpenAiResponseModel` 实现 `Llm`，删除 `chat_model_trait.rs`、`response_model_trait.rs`，`cargo check -p tapestry-core` 通过
- [x] 1.3 将 `MockChatModel`、`MockResponseModel` 合并为 `MockLlm`，原有 mock 行为测试改为针对 `MockLlm` 并通过

## 2. 迁移调用方

- [x] 2.1 将 `agent/**`、`session.rs`、`memory.rs`、`telemetry.rs`、`mcp.rs` 及其测试中的 `ModelClient`/`ChatModel` 全部替换为 `Llm`，`cargo test -p tapestry-core` 通过
- [x] 2.2 更新 `lib.rs` 的 re-export：删除 `ChatModel`、`ResponseModel`、`ModelClient`、`MockModelClient`、`MockChatModel`、`MockResponseModel`，导出 `Llm`、`MockLlm`，并改写 `compatibility_tests`，`cargo test -p tapestry-core compatibility_tests` 通过
- [x] 2.3 迁移 `examples/minimal_turn.rs`、`tests/history_boundaries.rs`、tapestry-cli、tapestry-server、两个 adapter 的集成测试，`cargo run -p tapestry-core --example minimal_turn` 和 `cargo test --workspace` 通过

## 3. 文档与整体检查

- [x] 3.1 更新 `docs/architecture.md` 和 `AGENTS.md` 中的 `ModelClient`/`ChatModel`/`MockModelClient` 为 `Llm`/`MockLlm`，`rg "ModelClient\b|ChatModel\b|ResponseModel\b" docs AGENTS.md crates` 只剩具体类型名
- [x] 3.2 `cargo fmt --all -- --check` 与 `cargo clippy --workspace --all-targets -- -D warnings` 通过
