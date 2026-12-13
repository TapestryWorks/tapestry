# Tasks

## 1. 配置与名单

- [x] 1.1 在 `[workspace.dependencies]` 声明 `arc-swap` 并加到 tapestry-core，新建 `engine/` 模块骨架并在 `lib.rs` 导出，`cargo check --workspace` 通过
- [x] 1.2 实现 `ToolFilter`（`*` 通配、区分大小写、空白名单表示全部、deny 优先、忽略未匹配条目），单测覆盖 spec 中三个名单场景
- [x] 1.3 实现 `EngineConfig`、`AgentProfile` 的 serde 反序列化（YAML、缺省字段、flatten 的 settings）以及校验函数，单测覆盖 YAML 往返和非法 memory compression 被拒绝

## 2. AgentEngine 构建与解析

- [x] 2.1 实现 `AgentEngineBuilder`（llm、tool、skill、mcp_server、agent_kind、middleware、config）和异步 `build`：连接 MCP、校验 skill、检测工具重名和框架工具名占用，失败时整体返回错误；单测覆盖“工具名冲突”和“占用 load_skill”
- [x] 2.2 实现 `resolve(profile, &SessionSettings) -> TurnResources`：按 内置 < 会话 < engine 默认 < profile 的顺序合并，工具经全局名单和 profile 子集过滤，按 profile skill 子集生成 `load_skill` 和 catalog；单测覆盖 spec 的优先级、子集、框架工具豁免场景
- [x] 2.3 实现 `update_config`（先校验，再用 `ArcSwap` 替换，失败保留原值），单测覆盖“非法配置被拒绝”

## 3. 会话与回合接入

- [x] 3.1 会话改为保存累积的 `SessionSettings`，并持有 `Arc<AgentEngine>` 和 profile 名；`engine.session_builder(profile)` 校验 profile；`TapestrySession::builder/spawn*` 改为构造默认 engine；`cargo test -p tapestry-core session` 通过
- [x] 3.2 `AgentLoop::run_turn` 改为每回合调用 `resolve` 获取 config、deps 和 factory，并在其上追加 `recall_history`、`extract_personal_memory`；迁移 `with_agent_factory`、`with_middleware(s)` 到 engine builder；现有 agent_loop 和中间件测试通过
- [x] 3.3 第一次 `UpdateSettings` 用生效 model 记录 `SessionConfigured`；新增会话测试覆盖“engine 覆盖 model”“更新后下一回合生效”“profile 被移除产生 Error 且会话继续可用”“未知 profile 创建失败”
- [x] 3.4 新增端到端测试：同一 engine 的两个会话共享 LLM 和工具；自定义 agent 实现通过 profile `kind` 驱动回合

## 4. 应用迁移

- [x] 4.1 tapestry-cli：config.yaml 和 agents/*.yaml 映射为 `EngineConfig` 及资源池，`-a` 选择 profile，`load_skill` 不再受 `allow_tools` 控制；更新 CLI 测试和 CLI 使用说明，`cargo test -p tapestry-cli` 通过
- [x] 4.2 tapestry-server：`ServerState` 改为持有 `Arc<AgentEngine>`，部署配置写入 `EngineConfig.defaults`，回合前只发送空 `UpdateSettings`；`cargo test -p tapestry-server` 通过

## 5. 文档与整体检查

- [x] 5.1 更新 `docs/architecture.md`（engine 资源池、配置优先级、每回合解析、名单与框架工具、profile）和 `AGENTS.md` 架构段落，并更新 `examples/minimal_turn.rs` 演示 engine 用法，`cargo run -p tapestry-core --example minimal_turn` 正常运行
- [x] 5.2 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 通过
