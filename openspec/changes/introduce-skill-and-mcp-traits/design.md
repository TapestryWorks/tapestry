# Design

## Context

- `skills.rs`：私有 `Skill` 结构体，`ToolRegistry::register_skills(dirs)` 会读取目录、注册 `LoadSkillTool`，并把 catalog 写进 `ToolRegistry.skill_catalog`。
- `agent_trait.rs` 中 `reasoning` 的默认实现从 `tools.skill_catalog` 读取 catalog 并拼进 system prompt。
- `mcp.rs`：`McpServerConfig { name, transport, lifecycle, timeout }` 加上 `ToolRegistry::register_mcp_server(config)`，连接后把 `McpTool` 摊平注册进工具表。

动机见 proposal.md。

## Goals / Non-Goals

**Goals:**
- `Skill` 和 `McpServer` 成为可由使用方实现的扩展点，`Arc<dyn ...>` 可共享。
- 工具表只管工具；catalog 不再藏在 `ToolRegistry` 中。
- 保持现有校验规则和模型可见行为不变（见 specs）。

**Non-Goals:**
- 不引入 engine、资源池、名单（属于 `add-agent-engine`）。
- 不支持 MCP 的 resources、prompts 或通知。
- 不支持运行中重新加载 skill。

## Decisions

1. **`trait Skill`（同步，快照语义）**
   ```rust
   pub trait Skill: Send + Sync {
       fn name(&self) -> &str;
       fn description(&self) -> &str;
       fn content(&self) -> String;   // load_skill 的输出
   }
   ```
   `FileSkill::read(dir)` 保留现有校验逻辑，`content()` 返回 `"Skill directory: …\n\n{instructions}"`，与现在一致。选择同步接口，因为现有语义本来就是注册时快照；如果以后需要远端 skill，可以由实现方在构造时异步拉取。

2. **`Skills` 集合承担名称校验。** 名称与描述规则对所有来源一致（spec 要求），所以放在集合层，自定义实现也会被校验。名称的规范化同样在集合层完成。`Skills` 提供 `load_skill_tool() -> Option<Arc<dyn Tool>>` 和 `catalog() -> Option<String>`。

3. **catalog 的位置：`AgentDeps` 持有 `Arc<Skills>`。** 备选方案有两个：(a) 继续放在 `ToolRegistry`，但这正是要消除的耦合；(b) 放进 `SessionConfig`，但 config 是纯数据，不应持有 trait 对象。`reasoning` 改为读取 `self.deps().skills().catalog()`，只在 `allow_tools` 且工具表中存在 `load_skill` 时附加。`load_skill` 工具仍注册在 `ToolRegistry` 中，由 builder 统一完成。

4. **`trait McpServer`（异步 connect）**
   ```rust
   #[async_trait]
   pub trait McpServer: Send + Sync {
       fn name(&self) -> &str;
       fn timeout(&self) -> Duration { Duration::from_secs(30) }
       async fn connect(&self) -> Result<Vec<Arc<dyn Tool>>, CoreError>;  // 远端原名
   }
   ```
   现有 `McpServerConfig` 改名为 `RmcpServer`（stdio 和 HTTP 两种传输）并实现该 trait，连接的生命周期由返回的工具持有的 `Arc<client>` 决定。由框架函数 `connect_mcp(server, &mut ToolRegistry)` 负责名称校验、超时、`mcp__{server}__` 限定（用包装 `Tool` 改写 `name` 和 `spec`）和整体失败。这样自定义实现无法绕过命名和冲突规则。

5. **`connect` 改为 `&self`。** stdio 传输的 `tokio::process::Command` 不可 Clone，所以 `RmcpServer` 内部保存可复用的启动参数（program、args、env、cwd），每次 connect 时重新构造 Command。这样 engine 将来重建连接时无需重新构造 server。

## Risks / Trade-offs

- [包装 MCP 工具后 `ToolResult.tool_name` 可能是远端原名] → 回合循环已经按原始调用修正 ID 和工具名（tool-execution spec），另外补一个测试覆盖。
- [`Skill` 同步接口限制远端实现] → 目前没有需求，等需要时再加异步构造。
- [CLI 行为回归] → CLI 的 skill 测试按原有方式断言 catalog 和 `load_skill` 输出。
