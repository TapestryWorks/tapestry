# Spec Delta

## Purpose

定义 agent 可用的 skill：如何声明和校验 skill，如何把 skill 目录告知模型，以及模型如何按名称加载 skill 指令。

## ADDED Requirements

### Requirement: Skill 由名称、描述和加载内容组成
每个 skill SHALL 提供名称、描述和加载内容。skill 可以来自本地 `SKILL.md` 目录，也可以由使用方直接在内存中提供；两种来源对模型的表现 MUST 相同。

#### Scenario: 内存 skill 与文件 skill 行为一致
- **WHEN** 一个内存 skill 与一个文件 skill 拥有相同的名称、描述和加载内容
- **THEN** 模型看到的目录条目和 `load_skill` 返回的内容相同

### Requirement: Skill 名称与描述校验
skill 名称 SHALL 先做首尾空白裁剪和 NFKC 规范化，然后 MUST 为 1–64 个字符，全部小写，只含字母、数字和连字符，不以连字符开头或结尾，且不含连续连字符。描述 MUST 为 1–1024 个非空白字符。不合法的 skill MUST 被拒绝。

#### Scenario: 非法名称被拒绝
- **WHEN** 注册名称为 `Code_Review` 的 skill
- **THEN** 注册失败并返回输入错误

#### Scenario: 描述为空被拒绝
- **WHEN** 注册描述只含空白的 skill
- **THEN** 注册失败并返回输入错误

### Requirement: Skill 集合整体校验
同一个 skill 集合中名称 MUST 唯一。任一 skill 校验失败或名称重复时，整个集合 MUST 注册失败，不得部分生效。

#### Scenario: 重复名称
- **WHEN** 同一集合中包含两个名称均为 `code-review` 的 skill
- **THEN** 注册失败，且没有任何 skill 生效

### Requirement: 文件 skill 的读取规则
文件 skill SHALL 从目录内的 `SKILL.md` 读取：文件必须是不超过 1 MiB 的普通 UTF-8 文件，带 YAML frontmatter（可有 BOM 和 CRLF），frontmatter 中的名称 MUST 与目录名在 NFKC 下一致。内容在读取时做快照，之后修改文件不影响已加载的 skill。

#### Scenario: 名称与目录不一致
- **WHEN** 目录 `review/` 下 `SKILL.md` 的 frontmatter 名称为 `code-review`
- **THEN** 读取失败并返回输入错误

#### Scenario: 文件超过上限
- **WHEN** `SKILL.md` 大于 1 MiB
- **THEN** 读取失败并返回输入错误

### Requirement: Skill 目录注入 system prompt
当一次模型请求允许使用工具，且当前 agent 至少有一个 skill 时，系统 SHALL 在 system prompt 末尾附加 skill 目录（每个 skill 的名称和描述），并提示模型先调用 `load_skill`。不允许工具的请求或没有 skill 时 MUST NOT 附加目录。

#### Scenario: 无工具请求不含目录
- **WHEN** 达到工具迭代上限后进行不提供工具的总结请求
- **THEN** 该请求的 system prompt 不包含 skill 目录

#### Scenario: 无 skill 时不注册工具
- **WHEN** agent 没有任何 skill
- **THEN** 请求的工具规格中没有 `load_skill`，system prompt 也不含目录

### Requirement: load_skill 工具
存在 skill 时系统 SHALL 提供名为 `load_skill` 的工具，其参数 `name` 枚举所有 skill 名称。调用时按规范化后的名称返回该 skill 的加载内容；缺少名称或名称未知时 MUST 返回 `failed` 工具结果，而不是中断回合。

#### Scenario: 加载已知 skill
- **WHEN** 模型以 `{"name": "code-review"}` 调用 `load_skill`
- **THEN** 工具结果为 `completed`，输出为该 skill 的加载内容

#### Scenario: 未知 skill
- **WHEN** 模型以不存在的名称调用 `load_skill`
- **THEN** 工具结果为 `failed`，回合继续
