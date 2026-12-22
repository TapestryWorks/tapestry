# Tapestry 智能体协作说明

## 构建、测试与检查

所有命令均在工作区根目录运行。

```bash
# 检查整个工作区能否构建
cargo check --workspace

# 运行全部测试
cargo test --workspace

# 运行单个 crate 的测试
cargo test -p tapestry-core
cargo test -p tapestry-protocol

# 运行单个测试；完整路径可避免匹配到名称相似的测试
cargo test -p tapestry-core session::tests::session_configure_and_turn -- --exact

# 运行使用模拟模型的端到端示例
cargo run -p tapestry-core --example minimal_turn

# 应用格式化；CI 使用仅检查模式
cargo fmt --all
cargo fmt --all -- --check

# 与 CI 完全一致的 lint 命令
cargo clippy --workspace --all-targets -- -D warnings
```

CI 会在向 `main` 分支推送以及创建拉取请求时，使用 Rust stable 依次执行格式检查、将警告视为错误的 Clippy 检查，以及整个工作区的测试。仓库没有固定 Rust 工具链版本的配置文件。`.gitignore` 会忽略 `Cargo.lock`。

## 架构

Tapestry 是一个采用 Codex SQ/EQ 设计的异步智能体内核：

- `tapestry-protocol` 是依赖较少的内部协议层，维护 Tapestry 数据契约，并按层划分模块：`common`（含 `common::ids`、`common::context`）← `tool` ← `model`（含 `ConversationItem`），`submission`（`Submission`、`Command`、`SessionSettings`）和 `event`（`Event`、`EventMsg`）位于 crate 根部，只依赖 `common`、`tool`，不得依赖 `model`。`adapter` 依赖 `event`，提供通用类别、过滤和 `EventAdapter` 转换契约。外部协议线类型和映射各自放在独立 crate：`tapestry-adapter-agui`、`tapestry-adapter-a2a`、`tapestry-adapter-cli`（命令行输出）；不得让协议 crate 依赖这些 adapter。内部回合 API `Agent`（含 `reasoning`/`acting`/`forward` 及 `*_with_hooks` 默认实现）、`TurnContext`、`TurnStep`、`AgentFactory` 和默认实现 `ReactAgent` 属于 `tapestry-core::agent`，不是协议类型。数据契约和 serde 行为放在协议层；`tapestry-core` 只保留行为（trait、状态机、IO、策略、渲染）。协议和 adapter crate 均不得依赖 `tapestry-core`（测试 dev-dependency 除外）。
- `tapestry-core` 负责运行时行为。`TapestrySession::spawn`（或 `TapestrySession::builder`，可注入 `Clock`、`EventStore`，并支持 `resume`）会创建有界的 Tokio 提交通道以及长期运行的工作任务。事件日志是唯一事实来源：所有事件经 `Recorder` 追加到 `EventStore`（默认 `InMemoryEventStore`），会话（`ConversationProjection::messages()`）是事件日志的投影，不单独保存。`SessionHandle` 用于提交操作，并通过 `subscribe(after_log_position)` 获取 `EventSubscription` 消费事件。
- 会话工作任务保存会话配置，并按顺序处理提交。执行 `Command::StartTurn` 前，会话必须先收到 `Command::UpdateSettings`（唯一的配置入口）。运行时错误统一在会话工作任务边界转换为与原始提交关联的 `EventMsg::Error`。
- `AgentEngine::forward` 是唯一的异步回合驱动器：每回合 `resolve` 出 `TurnResources`，再由 crate 内部的 `engine::turn::drive_turn` 记录回合序言并通过解析出的 `AgentFactory` 创建 agent（默认 `ReactAgent`）。默认 `Agent::forward` 使用封闭的 `CallModel` / `CallTool` / `Done` 步骤循环；`after_step` 可根据模型结果或完整工具批次调整后续步骤。模型/工具单步方法可覆盖，批次包装和事件记录由 core 独占；未执行的模型工具调用会从助手消息中移除并发出警告。回合最多执行 `max_tool_iterations + 1` 次模型调用。
- `AgentEngineBuilder` 可通过 `middleware` / `middlewares` 注册中间件（默认无中间件）。`before_turn` 在 `TurnStarted`、可选上下文和用户消息均已记录后运行，并可调整初始步骤；`before_model` 在请求快照组装后、`reasoning` 前；`after_model` 在最终响应后、调度前；`before_tool` 在 `ToolCallBegin` 前；`after_tool` 在 `ToolCallEnd` 前；`after_step` 在成功模型步骤或完整工具批次后；`after_turn` 在 `TokenCount` 前。所有钩子按注册顺序运行。`Done` 不可撤销；钩子上下文不提供 `Recorder`。`before_model(&HookCtx, &[Event])` 和 `after_model(&HookCtx, &ModelResponse)` 只读，不能改写请求、响应或追加工具调用；所有钩子唯一能影响模型上下文的方式是 `HookCtx::remind` 把 `SystemReminder` 加入提醒队列，由 core 在安全点记录为事件（不会落在助手消息的 Start 与最终事件之间，也不会落在同一工具的 `ToolCallBegin` 与 `ToolCallEnd` 之间）。`before_turn`、`before_model` 和默认调度写入的提醒在下一次请求快照前记录，由该请求送达；请求进行中（`after_model`、工具钩子、`after_step`）写入的提醒在该请求的 `ModelRequestCompleted` 之后记录并在下一次请求送达，若回合先结束则在 `TokenCount` 之前记录。`before_tool` 可返回 `Skip` 跳过执行。钩子错误沿用会话边界的提交关联 `Error` 处理；中间件自有状态随实例生命周期存在，不写入事件日志。
- `Llm` 和 `Tool` 是异步、满足 `Send + Sync` 的扩展点。回合驱动只调用 `Llm::stream`（文本增量 + 一个最终 `Completed`），其默认实现包装 `complete`，因此只支持一次性调用的客户端只需实现 `complete`。二者均以 `Arc<dyn ...>` 保存。模型请求携带请求开始时从事件存储读取的完整有序 `events` 快照；工具名称必须与 `Tools` 键名一致。
- `MockLlm` 和 `EchoTool` 为本地开发及测试提供确定性行为。用户消息中的 `tool:echo` 等标记可以触发“模型/工具/模型”路径。
- `tapestry-core::skill` 定义同步的 `trait Skill`（`name`/`description`/`content`）；`FileSkill::read` 是内置的文件实现，负责 `SKILL.md` 的 BOM/CRLF、1 MiB 限制、frontmatter 解析及目录名与 frontmatter 名称的 NFKC 一致性校验。`Skills` 集合是名称/描述校验和去重的唯一入口（规范化为 NFKC、名称 1-64 位小写字母数字加连字符、描述 1-1024 非空字符），对文件 skill 和内存 skill 一视同仁，整体失败不做部分注册；提供 `catalog()`（系统提示文本，为空时为 `None`）和 `load_skill_tool()`（`load_skill` 工具，为空时为 `None`）。Agent 通过必须实现的 `skills()` 访问器暴露目录；`AgentFactory` 直接接收 `Arc<Skills>`；`reasoning_with_hooks` 仅在 `allow_tools` 为真时才把目录追加到系统提示。skill 只能通过 `AgentEngineBuilder::skill`/`skills` 注册，`build` 时统一校验；`AgentEngine::resolve` 按回合过滤并在子集非空时注册 `load_skill`，对所有 agent 实现一视同仁。
- `tapestry-core::mcp` 定义 `trait McpServer`（`name()`、默认 30 秒的 `timeout()`、`async connect(&self)` 返回使用远端原始未限定名称的工具）。`RmcpServer` 是基于 `rmcp` 的内置实现（stdio 或可流式 HTTP）；stdio 场景下构造时把 `Command` 拆成可复用的启动参数，每次 `connect()` 重新构建。框架函数 `connect_mcp(server, registry)` 是唯一应用 `mcp__{server}__{tool}` 限定命名的地方（通过内部 `QualifiedTool` 包装器），因此自定义 `McpServer` 无法绕过命名或冲突规则；它校验服务器名称和超时、用配置的超时包装 `connect()`、并在命名冲突时整体失败（不做部分注册）。工具调用事件和 history 中始终是限定名，即便服务器返回的是未限定名。
- Workspace adapters convert the ordered event log into AG-UI 1.0, A2A 1.0 or command-line outputs (`CliEventAdapter` renders only `ToolCallBegin`, `ToolCallEnd` and text `AssistantMessage` as `tool call:`/`tool result:` lines and unprefixed assistant text; `include_deltas` adds raw delta text); one adapter instance handles one session. Use `EventFilter` to opt into AG-UI `CUSTOM` payloads and call `EventAdapter::finish` when the event stream ends.
- `tapestry-core::engine` 新增进程级 `AgentEngine`：它是**唯一的回合驱动器**（原 `AgentLoop` 已并入）。它持有共享的 `Arc<dyn Llm>`、`Arc<Tools>`（含构建时连接的 MCP 工具）、`Arc<Skills>`、一个按名称注册的 `AgentFactory` 集合（内置 `"react"` -> `REACT_AGENT_KIND`）、固定的中间件列表，以及一个可热更新的 `ArcSwap<EngineConfig>`。`EngineConfig { defaults: AgentProfile, agents: BTreeMap<String, AgentProfile> }`；`ToolFilter { allow, deny }` 支持 `*` 通配、区分大小写，空白名单表示全部允许，deny 优先于 allow，未匹配的条目被忽略；`AgentProfile { kind, model, system_prompt, max_tool_iterations, agent_name, include_time_context, memory_compression, personal_memory, tool_filters: ToolFilter, skill_filters: SkillFilter }`（全部可选、`deny_unknown_fields`；`EngineConfig.defaults` 同为 `AgentProfile`，profile 未设置的字段回落到它）。`SkillFilter` 即 `ToolFilter`；`defaults`（即全局）与 profile 两层的 `tool_filters`/`skill_filters`按 `ToolFilter::merged` 合并：白名单取并集、黑名单取并集，deny 仍优先，合并后白名单为空表示全部允许；要“什么都不选”须写 `deny: ["*"]`。设置字段的优先级由外到内（外层优先）：所选 profile > `EngineConfig.defaults` > 会话 `UpdateSettings` > 内置默认值。`AgentEngine::resolve(profile, &SessionSettings) -> TurnResources` 每个回合调用一次（而非每会话一次），读取一次 `ArcSwap` 快照并在整个回合内使用，这正是热更新语义的来源：`update_config` 校验通过后原子替换，从下一个回合开始生效，不影响进行中的回合，也绝不增删资源池里的 LLM/工具/skill/MCP server。框架工具 `FRAMEWORK_TOOL_NAMES`（`load_skill`、`recall_history`、`extract_personal_memory`）永不受`defaults`/profile 过滤器，只由各自功能条件决定是否出现；普通工具占用这些名字会导致 `AgentEngineBuilder::build` 整体失败。`AgentEngine::session_builder(profile)` 校验 profile 存在后返回一个预先接好 engine 的 `SessionBuilder`（通过 crate 内部的 `SessionBuilder::from_engine`）；`SessionBuilder` 只负责时钟、事件存储、命名空间和会话生命周期。skills、history recall、trace、中间件和 agent 实现（`agent_kind`，以 `REACT_AGENT_KIND` 注册可替换默认实现）只能在 `AgentEngineBuilder` 上配置；`tool_registry` 可批量加入现有 `Tools`。`TapestrySession::builder(model, tools)`/`TapestrySession::spawn` 是基于 crate 内部 `AgentEngine::minimal` 的最小 engine 快捷方式（默认配置、`"react"`、无 skill/中间件/MCP，保留“后注册覆盖”语义且不做保留名校验）。首次 `UpdateSettings` 的设置只有在 `SessionConfigured` 成功记录后才提交。`tapestry-cli` 和 `tapestry-server` 均已改为通过 `AgentEngine` 构建会话。

`docs/architecture.md` 是架构总览及 Codex 与 Tapestry 模块映射的权威文档。其中提到的 app server 尚处于规划阶段。tapestry-sandbox 是可选外层 Tool adapter，依赖 core；Linux Bubblewrap 模式需显式启用，不能回退到宿主工具。`tapestry-cli` 是单轮命令行客户端，通过提交接口运行 agent（`-a` 可选，省略时使用内置系统提示词 `You are a helpful assistant.`），并将订阅到的事件经 `CliEventAdapter` 渲染后输出为文本行（`tool call: name(args)`、`tool result: name: output`、助手消息原文；失败信息写到 stderr）。

- 依赖向内：历史投影在 `tapestry_core::projection`，只依赖协议类型，不得引入模型供应商、异步运行时或数据库依赖；事件存储契约在 `store::port`，不得依赖 `store::backends`。格式化层和存储实现依赖内层规则与契约。保留已有的 `store`、crate 根和 formatter 公开路径。

## 架构演进方向（现阶段思路）

整体采用微内核，模块内部采用洋葱分层：微内核决定模块怎么划分、由谁组装，洋葱决定单个模块内部的依赖方向，两者正交、可以共存。新增或重构模块时遵循以下约定：

- 区分参与者和观察者。会改变模型所见内容或事件日志的能力（Llm、Tool、Agent 策略、中间件、skills、MCP、memory）是参与者，只能通过内核提供的有类型、封闭的扩展点接入，其影响必须记录为事件；只读能力（AG-UI/A2A/CLI adapter、trace、指标、持久化同步）是观察者，只订阅事件，位于最外层。
- 内核保持最小：`tapestry-protocol`、projection、`Recorder`/`EventStore` 端口、`drive_turn`、钩子以及 `Agent`/`Llm`/`Tool` 等 trait，再往外是 session/Tokio 运行时，最外层是 store backends。skills、MCP、memory、engine 等能力逐步拆成独立 crate，只依赖内核契约，并由 `AgentEngineBuilder` 统一组装。
- 依赖一律向内：插件外层（IO，如 `RmcpServer`、`FileSkill`）→ 插件内层（纯规则，如 MCP 命名与冲突规则、`Skills` 校验）→ 内核端口（trait）→ `tapestry-protocol`。依赖方向通过 crate 边界和 `Cargo.toml` 固定，不只依赖约定。
- 插件之间不得直接依赖，只能通过内核契约或事件交互。事件日志始终是唯一事实来源；插件不另建事实来源，需要持久化的插件状态必须能从事件投影得到。
- 不提供可任意改写请求或响应的通用钩子，`HookCtx::remind` 仍是钩子影响模型上下文的唯一方式。确需新语义时扩展内核的有类型扩展点；`EventMsg` 保持封闭，插件不得自定义事件。
- 小插件不必强行分层，出现 IO 与规则混杂时再拆分。拆分 crate 属于渐进演进，不追求一次完成。

## 协议与事件约定

- `SubmissionId` 用于将每个事件与触发它的请求关联；`TurnId` 标识逻辑回合；`ToolCallId` 配对工具调用的开始和结束事件；它是模型提供方给出的不透明字符串（仅在提供方未给出时用 `ToolCallId::generate()` 兜底），任何逻辑都不得解析它；`MessageId` 由 core 为每次模型输出生成，关联同一条助手消息的 `AssistantMessageStart`、`AssistantMessageDelta` 和 `AssistantMessage`。新增操作或事件时必须保持这些 ID 的职责分离。
- 协议枚举使用内部标签的 serde 表示：`#[serde(tag = "type", rename_all = "snake_case")]`。可选的请求和设置字段使用 serde 默认值，并在值为 `None` 时省略。修改公开协议时应保持线格式兼容，并增加 serde 往返测试。
- 每个 `EventMsg` 必须在 `EventMsg::category()` 中归入唯一 `EventCategory`；新增事件时同步更新类别过滤测试和每个外部协议 adapter 的映射/测试（AG-UI 1.0、A2A 1.0、CLI）。
- 新增 UUID 类型的 ID 时使用 `common/ids.rs` 中私有的 `id_type!` 模式，使其保持为透明 UUID newtype，并具备一致的创建、解析、显示、哈希和 serde 行为；`ToolCallId` 是字符串 newtype，不使用该宏。
- `Event` 信封包含 `id`（`SubmissionId`）、`log_position`（由 store 分配，每个会话从 1 开始且连续）、`session_id`、可选的 `turn_id`（只放在信封上，载荷中不重复）和 `timestamp_ms`。`ConversationItem` 除 `User`、`Assistant`、`ToolResult` 外，还有结构化条目 `EnvironmentContext`（每条为完整快照，最后一条是时间上下文基线）和 `SystemReminder`。`SystemReminder` 事件只携带提醒内容（无迭代序号），投影中只保留有效提醒：其后第一个 `ModelRequestCompleted` 消费它，`TurnStarted` 使未消费的提醒失效，有效提醒在 `messages()` 中始终位于末尾，默认 formatter 不做位置过滤。未完成回合的修复（为缺少结果的工具调用补 `failed` 结果）只在投影中进行，合成结果位于有效提醒之前，且不发补偿事件。模型请求使用从事件日志读取的不可变事件快照，发给模型的文本统一由 formatter/prompt 渲染，不要在条目里存渲染后的字符串。工具结果统一为 `ToolResult`，token 用量统一为 `TokenUsage`。
- 新命令（`Command`）的分发逻辑放在 `session::process_submission`；回合策略在 `Agent`，回合驱动放在 `AgentEngine`/`engine::turn`。所有事件都通过 `Recorder::record` 记录（先追加，成功后再投影）；追加失败为 `CoreError::EventStore`，会结束当前提交；提交通道关闭映射为 `CoreError::ChannelClosed`。
- `SessionSettings` 是局部更新：`AgentConfig::apply_settings` 只更新值为 `Some` 的字段。第一次 `UpdateSettings` 会完成会话配置并发送 `SessionConfigured`；后续设置更新目前不会发送确认事件。
- `EventSubscription::collect_events_for` 会持续读取事件日志，直到收到匹配提交的终止事件（`TurnComplete`、`TurnAborted`、`Error` 或 `SessionConfigured`）。返回结果可能包含其他提交的中间事件，因此消费者必须使用 `Event.id` 进行关联。
- 会话工作任务会在提交循环内等待 `AgentEngine::forward` 完成，因此操作是串行执行的。如果尚未修改取消机制，不要假设排队的 `Interrupt` 能与正在执行的回合并发运行。

## 代码与测试约定

### 新增功能必须有可运行示例

- 每个新增功能必须在同一个 PR 中，在对应 crate 的 `examples/` 下新增或更新至少一个可运行的示例，展示该功能通过公开入口的主要用法。不强制每个功能单独建文件；更新已有示例时，必须明确展示新增行为。
- 示例应给出运行命令、必要前置条件和预期结果。能离线演示时优先用 mock 或本地数据；确实依赖外部服务时说明配置，不提交凭据。
- 提交前运行对应示例，并在 PR 描述中注明示例路径、运行命令和验证结果。README 片段或单元测试不能替代示例代码；示例也不能替代行为测试。

### 测试与实现

- 编写或修改代码时，必须同时编写覆盖对应行为的测试用例。新增功能应覆盖主要成功路径及关键边界情况；修复缺陷时必须添加能够复现该问题的回归测试。不得仅修改实现而不提供对应测试。
- 共享依赖版本统一声明在根目录的 `[workspace.dependencies]` 中；成员 crate 使用 `{ workspace = true }` 引用。保持 `tapestry-core` -> `tapestry-protocol` 的单向依赖关系。
- 各 crate 的公开 API 通过其 `lib.rs` 重新导出。新增需要公开的类型时同步更新 re-export。
- 领域错误使用 `thiserror` 枚举（`ProtocolError`、`CoreError`），并通过 `Result` 传播。模型或工具实现不应自行转换协议错误事件；该转换应保留在会话边界。
- 测试放在源码文件内的 `#[cfg(test)] mod tests` 模块中。异步测试使用 `#[tokio::test]`；协议测试验证序列化结构或往返相等性；核心测试使用 `MockLlm`、内存通道和 `Tools`。
- 事件顺序属于可观察行为：成功回合以 `TurnStarted` 开始，每条助手消息依次为 `AssistantMessageStart`、零或多个 `AssistantMessageDelta`、`AssistantMessage`（文本以最终响应为准，增量不进入 history；空输出不发这些事件），每次工具调用由匹配的 `ToolCallBegin`/`ToolCallEnd` 包围，最后发送汇总的 `TokenCount` 和 `TurnComplete`。修改生命周期语义或公开操作/事件分类时，应同步更新测试和 `docs/architecture.md`。


## 外部 Agent Loop
- 默认 ReAct 不得受外部 backend 影响。通过 `ExternalAgentLoop` 和 `AgentEngineBuilder::external_agent_kind` 扩展，不把完整外部 harness 伪装成 LLM。
- 外部 thread/turn 绑定由 Recorder 追加事件，session lease 下核验。不得重放未确认结果的外部动作；外部取消必须等待真实终态或报未知，不伪造成功。外部工具事件仅观察，不重新执行。
- 外部后端的安全能力与内部工具规则不能默认等价；未支持能力必须明确拒绝。新增实现需提供可运行示例、离线 subprocess fixture 测试及文档。

## Release maintenance
- Release all nine crates at one shared version and update exact internal workspace dependency versions together. Keep the release allowlist, verification tests and docs/release.md synchronized. Publish only using the protected version-tag workflow.
