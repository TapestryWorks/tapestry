# Tasks

## 1. Skill 抽象

- [x] 1.1 在 `skills.rs` 定义 `trait Skill` 与 `FileSkill::read`，迁移现有文件校验，现有 `SKILL.md` 校验单测（BOM/CRLF、1 MiB、名称与目录一致）改为针对 `FileSkill` 并通过
- [x] 1.2 实现 `Skills` 集合（规范化、名称和描述校验、去重、整体失败、`load_skill_tool()`、`catalog()`），新增内存 skill 与文件 skill 行为一致、重复名称、非法名称的测试并通过
- [x] 1.3 `AgentDeps` 增加 `skills`，`reasoning` 改为从 skill 集合读取 catalog，删除 `ToolRegistry.skill_catalog` 与 `register_skills`；测试覆盖“无工具请求不含目录”和“无 skill 时没有 `load_skill`”，`cargo test -p tapestry-core` 通过
- [x] 1.4 `SessionBuilder` 提供注入 skill 集合的入口，负责注册 `load_skill` 并传给 `AgentDeps`；新增会话级测试，验证请求中 catalog 与工具规格一致

## 2. MCP 抽象

- [x] 2.1 定义 `trait McpServer`；`McpServerConfig` 重构为实现该 trait 的 `RmcpServer`，保存可复用的 stdio 启动参数；现有 stdio、HTTP 测试迁移后通过
- [x] 2.2 实现框架级 `connect_mcp`（名称和超时校验、限定命名包装、冲突时整体失败），删除 `ToolRegistry::register_mcp_server`；新增“自定义 McpServer 的工具被限定”和“截断后重名整体失败”的测试
- [x] 2.3 新增测试：包装后的 MCP 工具返回远端原名时，事件与 history 中的工具名仍为限定名

## 3. 迁移与文档

- [x] 3.1 tapestry-cli 改用 `FileSkill` 和 `Skills`，原有 skill 相关 CLI 测试通过
- [x] 3.2 更新 `lib.rs` re-export（`Skill`、`FileSkill`、`Skills`、`McpServer`、`RmcpServer`、`connect_mcp`），`docs/architecture.md` 增加 skill 和 MCP 抽象说明，`AGENTS.md` 同步
- [x] 3.3 `cargo fmt --all -- --check`、`cargo clippy --workspace --all-targets -- -D warnings`、`cargo test --workspace` 通过
