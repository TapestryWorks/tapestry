# Design

## Context

- `SessionBuilder` 只接收 `Arc<dyn Llm>` 和 `Arc<ToolRegistry>`；`AgentLoop` 持有固定的 `AgentDeps`，`run_turn` 每回合 `self.deps.clone()` 后再追加 `recall_history` 等框架工具。
- `SessionConfig::apply_settings(&SessionSettings)` 已实现“只覆盖 `Some` 字段”的局部合并。
- `AgentFactory = Arc<dyn Fn(AgentDeps, &SessionConfig) -> Box<dyn Agent>>`，`AgentLoop` 只保存一个。
- tapestry-server 每个回合都重新提交 `UpdateSettings(self.config.settings)`；tapestry-cli 用 `AgentConfig.allow_tools` 控制内置工具和 `load_skill`。

动机见 proposal.md，行为要求见 specs/agent-engine。

## Goals / Non-Goals

**Goals:**
- 一处声明资源与配置，CLI 和 server 都通过它创建会话。
- 配置按回合解析，支持热更新。
- 不改变事件顺序和协议线格式。

**Non-Goals:**
- 不支持热更新资源池（重新连接 MCP、重新加载 skill），需要时重建 engine。
- 不支持 profile 级的 LLM 实例切换（profile 只能改 model 名称这一配置项）。
- 不支持 profile 级的中间件子集。
- 不提供配置文件监听，热更新由调用方显式触发。

## Decisions

### 1. 模块与类型

```
tapestry-core/src/engine/
  mod.rs            pub use 出口
  agent_engine.rs   AgentEngine, AgentEngineBuilder, TurnResources
  engine_config.rs  EngineConfig, AgentProfile
  tool_filter.rs    ToolFilter（通配符匹配）
```

```rust
#[derive(Deserialize, Default, Clone)]
pub struct EngineConfig {
    #[serde(default)] pub defaults: SessionSettings,      // 复用协议的局部设置类型
    #[serde(default)] pub tools: ToolFilter,             // allow / deny
    #[serde(default)] pub agents: BTreeMap<String, AgentProfile>,
}
#[derive(Deserialize, Default, Clone)]
pub struct AgentProfile {
    #[serde(default)] pub kind: Option<String>,          // agent 实现名，缺省 "react"
    #[serde(default, flatten)] pub settings: SessionSettings,
    #[serde(default)] pub tools: Option<Vec<String>>,    // 模式列表；None = 全部
    #[serde(default)] pub skills: Option<Vec<String>>,   // 名称列表；None = 全部
}
```

**复用 `SessionSettings` 作为覆盖层。** 字段集合与 “所有配置项” 一致，可以直接沿用 `apply_settings`。备选方案是另外定义一份 `ConfigOverrides`，但两者会重复且容易漂移。

**`EngineConfig` 放在 core，不放 protocol。** 它是部署配置，不在线路上传输。它引用的 `SessionSettings` 仍来自 protocol，依赖方向不变。

### 2. 优先级通过连续 `apply_settings` 实现

```
SessionConfig::default()
  .apply(session.settings)        // 会话 UpdateSettings 的累积结果
  .apply(engine.defaults)
  .apply(profile.settings)
```

因此会话需要单独保存“自身设置的累积值”（`SessionSettings` 的逐次合并），不再直接修改 `SessionConfig`。生效配置每回合重新计算。

### 3. 热更新：`ArcSwap<EngineConfig>`

`engine.update_config(cfg) -> Result<()>` 先校验（profile 的 `kind` 已注册、memory compression 合法、名单模式合法），通过后原子替换。回合开始时 `load_full()` 拿到 `Arc<EngineConfig>` 快照并在整个回合内使用。备选的 `RwLock` 需要在回合中持锁或复制，`ArcSwap` 读取无锁且语义正好是快照。

### 4. 每回合解析：`engine.resolve(profile, &session_settings) -> TurnResources`

```
TurnResources { config: SessionConfig, deps: AgentDeps, factory: AgentFactory }
```

`deps` 中的工具表按以下步骤构造：

```
pool tools ──▶ 全局 ToolFilter ──▶ profile.tools 子集 ──▶ + load_skill(按 profile.skills 子集)
                                                       └▶ AgentLoop 再按功能追加 recall_history / extract_personal_memory
```

`AgentLoop::run_turn` 中的 `self.deps.clone()` 替换为 `resources.deps`，`agent_factory` 也来自 `resources`。构造新的 `ToolRegistry` 只是克隆 `Arc<dyn Tool>`，每回合开销可以忽略。

### 5. 名单匹配

只支持 `*`，用简单的回溯匹配实现，不引入 glob crate。白名单为空表示全部允许。框架工具名放在一个常量集合 `FRAMEWORK_TOOL_NAMES` 中：构建时禁止普通工具占用，过滤时跳过。

### 6. 会话与 engine 的关系

`SessionBuilder` 内部始终持有 `Arc<AgentEngine>` 和可选的 profile 名。`engine.session_builder(profile: Option<&str>) -> Result<SessionBuilder>` 在创建时校验 profile 是否存在。`TapestrySession::builder(llm, tools)` 和 `spawn*` 构造一个默认配置、无 skill 和 MCP 的 engine，因此现有测试无需改写。`AgentEngineBuilder` 新增 `agent_kind(name, factory)` 和 `middleware(..)`，与 `resolve()`/`forward()` 配合，按 spec 场景驱动回合。

> **实现偏差说明**：最初设想是把 `with_agent_factory`、`with_middleware(s)` 从 `AgentLoop` **迁移**到 `AgentEngineBuilder`（即从 `AgentLoop` 上移除）。实际实现改为**增量式并存**：`AgentLoop` 保留其全部现有构建方法和 `run_turn` 行为（抽取出共享的 `drive_turn` 辅助函数,供两条路径复用),不引入任何破坏性变更,现有 ~278 个 `agent_loop.rs`/`session.rs` 测试零改写。`AgentEngine::forward()` 在 `resolve()` 出 `TurnResources` 后调用同一个 `drive_turn`。`SessionBuilder` 内部新增 `Backend` 枚举（`Loop`/`Engine`）路由到对应路径。这一选择是出于爆炸半径考虑：字面统一会要求重写 `AgentLoop` 现有公开 API 及其所有调用方和测试。该偏差不影响本变更在 `specs/agent-engine/spec.md` 中列出的任何可观察行为场景——全部已通过 engine 路径的新测试覆盖。后续若需要清理遗留的 `AgentLoop` 独立入口，应作为单独的 change 提出。

### 7. `UpdateSettings` 和 `SessionConfigured`

`StartTurn` 之前仍必须有 `UpdateSettings`（保持现有门控和事件顺序）。第一次 `UpdateSettings` 时用当前 engine 快照解析生效 model，写入 `SessionConfigured`。server 不再需要在 `UpdateSettings` 中携带部署配置（这些配置移到 `EngineConfig.defaults`），只需发送空设置来完成门控。

### 8. CLI 与 server 迁移

- CLI：`config.yaml` 的 model 配置构造 LLM；`agents/<name>.yaml` 映射为 `AgentProfile`（`system_prompt` → `settings.system_prompt`，`allow_tools` → `tools`，`skills` 目录 → 用 `FileSkill` 注册进资源池，名称写入 profile 的 `skills`）；`-a name` 选择 profile。未指定 `-a` 时使用 `defaults.system_prompt = "You are a helpful assistant."`。
- server：`ServerState` 用 `Arc<AgentEngine>` 替代 `model`、`tools` 和 `config.settings`；命令行中的 system prompt 等写入 `EngineConfig.defaults`。

## Risks / Trade-offs

- [engine 覆盖会话设置，客户端通过 `UpdateSettings` 修改 prompt 可能“看似无效”] → 这是用户明确要求的语义，在 architecture.md 中写明，并用 spec 场景锁定。
- [热更新与进行中的回合并存，两个会话在同一时刻可能使用不同版本的配置] → 每回合快照保证单个回合内一致。跨会话一致性不在目标内。
- [profile 被删除后旧会话报错] → spec 明确要求产生 `Error` 事件且会话继续可用。
- [CLI 的 `allow_tools` 语义变化：`load_skill` 不再受它控制] → 作为 BREAKING 写进 proposal；CLI 测试改为通过 profile `skills` 控制。
- [新依赖 `arc-swap`] → 体积小、无传递依赖，在 `[workspace.dependencies]` 统一声明。

## Migration Plan

按 tasks 顺序实施。依赖前两个 change 完成。项目未上线，不需要灰度或回滚策略。
