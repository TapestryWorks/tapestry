# Spec Delta

## Purpose

定义进程级 agent engine：它维护运行 agent 所需的共享资源池和统一配置，并决定每个回合的生效配置与可用工具。

## ADDED Requirements

### Requirement: 共享资源池
engine SHALL 维护一个 LLM、一组工具、一组 skill、一组 MCP server 和一组按名称注册的 agent 实现（内置 `react`），并在构建时连接所有 MCP server。由同一 engine 创建的线程 MUST 共享这些资源。

#### Scenario: 线程共享资源
- **WHEN** 同一 engine 创建两个线程，且两者都未选择 profile
- **THEN** 两个线程的模型请求使用同一个 LLM，并看到相同的工具规格

### Requirement: 构建整体失败
engine 构建时，任一 MCP server 连接失败、skill 校验失败、工具名重复，或注册工具占用了框架工具名时，构建 MUST 整体失败并返回错误，不得产生部分可用的 engine。

#### Scenario: 工具名冲突
- **WHEN** 两个注册的工具同名，或注册了名为 `load_skill` 的普通工具
- **THEN** 构建失败

### Requirement: 配置优先级
每个回合的生效配置 SHALL 按以下顺序逐字段覆盖得出：内置默认值、线程 `UpdateSettings`、engine 全局默认值、所选 agent profile。只有设置了值的字段才会覆盖，engine 配置 MUST 拥有最高优先级。

#### Scenario: engine 覆盖线程设置
- **WHEN** engine 全局默认 system prompt 为 `A`，线程通过 `UpdateSettings` 设置为 `B`
- **THEN** 模型请求的 system prompt 基于 `A`

#### Scenario: 线程设置补充未设置字段
- **WHEN** engine 未设置 `max_tool_iterations`，线程设置为 `2`
- **THEN** 回合最多执行 3 次模型调用

#### Scenario: profile 覆盖全局默认值
- **WHEN** 全局默认 model 为 `m1`，所选 profile 设置为 `m2`
- **THEN** 生效 model 为 `m2`

### Requirement: 每回合解析与热更新
线程 SHALL 在每个回合开始时读取 engine 当前配置快照，并在整个回合内使用该快照。engine 配置更新 MUST 从下一个开始的回合生效，不影响进行中的回合。

#### Scenario: 更新后下一回合生效
- **WHEN** 第一回合完成后把全局 system prompt 从 `A` 更新为 `C`，再开始第二回合
- **THEN** 第一回合的请求基于 `A`，第二回合的请求基于 `C`

### Requirement: 热更新校验
配置更新 MUST 先完整校验（如 memory compression 参数合法、profile 引用的 agent 实现已注册），校验失败时 MUST 拒绝更新并保留原配置。热更新 MUST NOT 增删资源池中的 LLM、工具、skill 或 MCP server。

#### Scenario: 非法配置被拒绝
- **WHEN** 提交的配置中某个 profile 引用了未注册的 agent 实现
- **THEN** 更新返回错误，后续回合仍使用原配置

### Requirement: 全局工具名单
engine 配置 SHALL 支持全局工具白名单和黑名单，匹配对象为模型可见的工具名，`*` 匹配任意长度字符串，其他字符按字面区分大小写匹配。白名单为空表示全部允许；同时命中两者时 deny 优先；不匹配任何工具的条目 MUST 被忽略。

#### Scenario: 通配符拒绝 MCP 工具
- **WHEN** 黑名单为 `mcp__github__*`
- **THEN** 该 MCP server 的所有工具都不出现在模型请求的工具规格中

#### Scenario: deny 优先
- **WHEN** 白名单为 `*`，黑名单为 `shell`
- **THEN** `shell` 不可用，其他工具可用

#### Scenario: 未匹配条目被忽略
- **WHEN** 白名单为 `read_file` 和 `nonexistent`
- **THEN** 构建和更新均成功，只有 `read_file` 可用

### Requirement: 框架工具不受名单控制
框架工具 `load_skill`、`recall_history` 和 `extract_personal_memory` MUST NOT 受全局名单或 profile 工具子集影响，它们是否出现只由各自的功能条件决定（存在 skill、启用历史召回、启用个人记忆）。

#### Scenario: 白名单不含 load_skill
- **WHEN** 白名单只有 `read_file`，且 agent 有可用 skill
- **THEN** 工具规格包含 `read_file` 和 `load_skill`

### Requirement: Agent profile 选取子集
agent profile SHALL 可以指定工具名模式列表和 skill 名称列表，从全局资源中选取子集；未指定时使用全部全局资源。工具子集 MUST 只在全局名单过滤后的工具中选取；未匹配的条目被忽略。

#### Scenario: profile 不能越过全局黑名单
- **WHEN** 全局黑名单为 `shell`，profile 的工具列表包含 `shell`
- **THEN** 该 profile 的回合中 `shell` 不可用

#### Scenario: profile 选择部分 skill
- **WHEN** 资源池有 skill `a` 和 `b`，profile 的 skill 列表为 `a`
- **THEN** skill 目录和 `load_skill` 只包含 `a`

#### Scenario: skill 列表为空
- **WHEN** profile 的 skill 列表显式为空
- **THEN** 该 profile 的请求中没有 `load_skill`，system prompt 也不含 skill 目录

### Requirement: Agent profile 选择 agent 实现
agent profile SHALL 可以按名称选择已注册的 agent 实现，未指定时使用 `react`。

#### Scenario: 自定义 agent 实现
- **WHEN** engine 注册了名为 `planner` 的 agent 实现，profile 选择 `planner`
- **THEN** 使用该 profile 的回合由 `planner` 实现驱动

### Requirement: 线程选择 profile
线程 SHALL 在创建时可选地指定 profile 名称，未指定时使用全局资源和全局默认值。创建时指定不存在的 profile MUST 失败。如果热更新删除了线程所用的 profile，该线程之后的 `StartTurn` MUST 以关联该提交的 `Error` 事件结束。

#### Scenario: 未知 profile
- **WHEN** 以不存在的 profile 名创建线程
- **THEN** 创建失败并返回输入错误

#### Scenario: profile 被移除
- **WHEN** 线程使用 profile `coder`，之后热更新移除了 `coder`，再提交 `StartTurn`
- **THEN** 该提交产生 `Error` 事件，线程仍可处理后续提交

### Requirement: SessionConfigured 报告生效模型
第一次 `UpdateSettings` 产生的 `SessionConfigured` 事件中的 model SHALL 为当时按配置优先级解析出的生效 model。

#### Scenario: engine 覆盖 model
- **WHEN** engine 全局默认 model 为 `m1`，线程以 model `m2` 发送第一次 `UpdateSettings`
- **THEN** `SessionConfigured` 中的 model 为 `m1`
