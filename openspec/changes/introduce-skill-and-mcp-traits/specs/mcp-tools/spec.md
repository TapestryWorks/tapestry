# Spec Delta

## Purpose

定义如何把 MCP server 的工具接入 agent：服务器的命名与连接、工具发现和限定命名，以及工具调用结果如何映射为统一的工具结果。

## ADDED Requirements

### Requirement: MCP server 命名与超时
每个 MCP server SHALL 有 1–32 个 ASCII 字符的名称，只含字母、数字、连字符或下划线，并有一个正的超时时间。不满足时连接 MUST 以输入错误失败。

#### Scenario: 非法服务器名称
- **WHEN** 注册名称为 `my server` 的 MCP server
- **THEN** 注册失败并返回输入错误，不发起连接

### Requirement: 连接与工具发现
系统 SHALL 在超时时间内完成 MCP 初始化和工具发现。服务器未声明工具能力时视为没有工具。连接、初始化或发现失败以及超时 MUST 以工具错误报告，并带上服务器名称。

#### Scenario: 连接超时
- **WHEN** 服务器在超时时间内未完成初始化
- **THEN** 注册失败，错误信息包含服务器名称和 `timed out`

### Requirement: 工具限定命名由框架统一施加
无论 MCP server 由内置传输还是自定义实现提供，暴露给模型的工具名 MUST 为 `mcp__{server}__{tool}`：非法字符替换为 `_`，总长度截断到 64 个字符。调用时 MUST 使用服务器原始的工具名。

#### Scenario: 自定义实现的工具被限定
- **WHEN** 自定义 MCP server `docs` 返回名为 `search` 的工具
- **THEN** 模型看到的工具名为 `mcp__docs__search`

#### Scenario: 非法字符被替换
- **WHEN** 服务器 `fs` 暴露名为 `read.file` 的工具
- **THEN** 模型看到的工具名为 `mcp__fs__read_file`

### Requirement: 工具名冲突整体失败
如果限定后的工具名彼此重复，或与已注册工具重复，该服务器的注册 MUST 整体失败，且不得注册该服务器的任何工具。

#### Scenario: 截断后重名
- **WHEN** 两个远端工具名截断到 64 个字符后相同
- **THEN** 注册失败，已注册的工具集合保持不变

### Requirement: MCP 工具调用结果映射
MCP 工具 SHALL 只接受 JSON 对象或空参数，否则返回 `failed`。调用超时或传输错误 MUST 返回 `failed`。结果只含文本块且没有结构化内容时，输出为以换行连接的文本，否则输出为完整结果的 JSON。服务器标记 `isError` 时状态为 `failed`。

#### Scenario: 服务器报告错误
- **WHEN** MCP 工具返回 `isError: true` 和文本 `boom`
- **THEN** 工具结果状态为 `failed`，输出为 `boom`

#### Scenario: 参数不是对象
- **WHEN** 模型以数组参数调用 MCP 工具
- **THEN** 工具结果为 `failed`，不发起远端调用

### Requirement: Streamable HTTP 端点约束
HTTP 传输的端点 MUST 是不含用户信息和片段的 HTTP(S) URL。配置 bearer token 时端点 MUST 使用 HTTPS，且客户端只允许 HTTPS 连接。

#### Scenario: 明文 HTTP 携带令牌
- **WHEN** 以 `http://` 端点并配置 bearer token 注册服务器
- **THEN** 注册失败，不发送令牌
