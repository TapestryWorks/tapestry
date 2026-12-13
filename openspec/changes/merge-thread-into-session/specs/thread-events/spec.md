# Spec Delta

## ADDED Requirements

### Requirement: 事件以会话标识归属
每个事件 SHALL 在信封中携带 `session_id` 标识其所属会话，线格式中 MUST NOT 再出现 `thread_id`；同一会话内事件的日志位置 SHALL 从 1 开始连续。

#### Scenario: 事件信封字段
- **WHEN** 序列化任一事件
- **THEN** 输出包含 `session_id`，不包含 `thread_id`

#### Scenario: 会话内日志位置连续
- **WHEN** 同一会话先后产生多个事件
- **THEN** 它们的日志位置从 1 开始逐一递增

### Requirement: 会话配置确认事件
首次设置更新成功后，系统 SHALL 发出 `SessionConfigured` 事件，其载荷携带 `session_id` 与所用模型。

#### Scenario: 首次设置
- **WHEN** 客户端在新会话上首次提交设置
- **THEN** 发出 `SessionConfigured`，其 `session_id` 与事件信封中的 `session_id` 一致

## MODIFIED Requirements

### Requirement: TurnAborted 使用枚举原因
`TurnAborted` SHALL 携带枚举 `reason`（当前取值 `interrupted`）及可选 `message`。

#### Scenario: Interrupt 产生 TurnAborted
- **WHEN** 会话处理 `Interrupt`
- **THEN** 发出 `reason` 为 `interrupted` 的 `TurnAborted`，线格式中 `reason` 为 snake_case 字符串

### Requirement: 提交的新增可选字段
`StartTurn` SHALL 支持可选 `name`，`SessionSettings` SHALL 支持可选 `agent_name` 与可选 `include_time_context`；为 `None` 时序列化 MUST 省略这些字段，缺失时 MUST 能反序列化为 `None`。`include_time_context` 缺失时会话 SHALL 视为开启。

#### Scenario: 旧格式提交可解析
- **WHEN** 反序列化不含 `name` 的 `StartTurn` JSON
- **THEN** 成功解析且 `name` 为 `None`

#### Scenario: agent_name 局部更新
- **WHEN** 后续 `SessionSettings` 仅包含 `agent_name`
- **THEN** 只更新 `agent_name`，其他配置保持不变

#### Scenario: include_time_context 局部更新
- **WHEN** 后续 `SessionSettings` 仅包含 `include_time_context: false`
- **THEN** 只更新该开关，其他配置保持不变

#### Scenario: 旧格式设置可解析
- **WHEN** 反序列化不含 `include_time_context` 的 `SessionSettings` JSON
- **THEN** 成功解析，字段为 `None`，会话按开启处理

#### Scenario: include_time_context 往返
- **WHEN** 序列化并反序列化 `include_time_context: Some(false)` 的 `SessionSettings`
- **THEN** 结果与原值相等
