# Proposal

## Why

运行 agent 所需的组件（LLM、工具、skill、MCP server、agent 实现和配置）目前由 tapestry-cli 和 tapestry-server 各自手工组装：`SessionBuilder` 只接收 model 和 tools，system prompt 等配置则另外通过 `UpdateSettings` 发送。没有一个统一的地方能声明“这个进程有哪些资源、每个 agent 能用哪些、生效配置是什么”，也没有全局的工具黑白名单。

## What Changes

- 新增 `tapestry_core::engine` 模块，核心是 `engine/agent_engine.rs` 中的 `AgentEngine`。它在进程级维护一个共享资源池：一个 `Llm`、一组 `Tool`、一组 `Skill`、一组 `McpServer`（构建时连接）、一组按名称注册的 agent 实现（`Agent` 工厂，内置 `react`）和全局中间件。
- 新增 `EngineConfig`（可从 YAML 反序列化），包含所有配置项：全局默认值（与 `SessionSettings` 字段相同，如 model、system prompt、max_tool_iterations）、全局工具白名单和黑名单，以及按名称定义的 agent 配置（profile）。
- 配置优先级：内置默认值 < 会话 `UpdateSettings` < engine 全局默认值 < agent profile。**engine 配置权限最高。** `UpdateSettings` 保留，但只能补充 engine 未设置的字段。
- 会话每次开始回合时，从 engine 读取当前配置快照来解析生效配置和工具视图。`EngineConfig` 支持热更新，在下一个回合生效；资源池在构建后不可变。
- 全局工具名单支持 `*` 通配符，deny 优先，空白名单表示全部允许，未匹配的名字忽略。框架工具（`load_skill`、`recall_history`、`extract_personal_memory`）不受名单控制。
- agent profile 可以覆盖配置项，并从全局（已过滤的）资源中选取工具和 skill 子集；未指定子集时共享整个资源池，不能越过全局名单。
- 会话在创建时选择 profile（可选，缺省使用全局资源池和 `react`）。
- **BREAKING** tapestry-cli 和 tapestry-server 改为通过 `AgentEngine` 创建会话；CLI 的 `allow_tools` 不再控制 `load_skill`。
- `TapestrySession::builder(llm, tools)` 保留为便捷入口，内部构造一个使用默认配置的最小 engine。

## Capabilities

### New Capabilities

- `agent-engine`：进程级资源池、配置解析与优先级、热更新、工具名单和 agent profile。

### Modified Capabilities

（无。会话事件顺序、`UpdateSettings` 和 `SessionConfigured` 的协议形状不变。）

## Impact

- 新增 `crates/tapestry-core/src/engine/{mod.rs, agent_engine.rs, engine_config.rs, tool_filter.rs}`
- 修改 `agent/agent_loop.rs`（每回合解析资源）、`session.rs`（会话持有 engine 和 profile 名）、`config.rs`、`lib.rs`
- tapestry-cli（config.yaml 和 agents/*.yaml 映射为 `EngineConfig`）、tapestry-server（`ServerState` 持有 `Arc<AgentEngine>`）
- 新增依赖：`arc-swap`（用于热更新配置快照）
- `docs/architecture.md`、`AGENTS.md`
- 依赖 `unify-model-traits-as-llm` 和 `introduce-skill-and-mcp-traits`
