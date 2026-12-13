# Spec Delta

## MODIFIED Requirements

### Requirement: 提交的新增可选字段
`StartTurn` SHALL 支持可选 `name`，`SessionSettings` SHALL 支持可选 `agent_name` 与可选 `include_time_context`；为 `None` 时序列化 MUST 省略这些字段，缺失时 MUST 能反序列化为 `None`。`include_time_context` 缺失且未被 engine 配置覆盖时 SHALL 视为开启。设置随每个 engine 回合请求提供，不从之前的临时会话继承。

#### Scenario: 旧格式提交可解析
- **WHEN** 反序列化不含 `name` 的 `StartTurn` JSON
- **THEN** 成功解析且 `name` 为 `None`

#### Scenario: agent_name 局部更新
- **WHEN** 当前请求的 `SessionSettings` 仅包含 `agent_name`
- **THEN** 该值只参与 `agent_name` 的解析，其他配置从 engine 配置和内置默认值解析

#### Scenario: include_time_context 局部更新
- **WHEN** 当前请求的 `SessionSettings` 仅包含 `include_time_context: false`
- **THEN** 该值只参与此开关的解析，其他配置从 engine 配置和内置默认值解析

#### Scenario: 旧格式设置可解析
- **WHEN** 反序列化不含 `include_time_context` 的 `SessionSettings` JSON
- **THEN** 成功解析，字段为 `None`，未被 engine 配置覆盖时按开启处理

#### Scenario: include_time_context 往返
- **WHEN** 序列化并反序列化 `include_time_context: Some(false)` 的 `SessionSettings`
- **THEN** 结果与原值相等

#### Scenario: 后续请求不继承设置
- **WHEN** 前一回合设置了 `agent_name` 而后一回合省略它
- **THEN** 后一回合不继承前一回合的请求设置
