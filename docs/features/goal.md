# 长任务目标

目标保存在当前会话分支的自定义记录中。目标处于 `active` 时，Pi 在每轮结束后经质量门槛、防打转护栏与只读监督 Judge 裁决后按需续跑。暂停在当前回复结束后生效；失败、中断或达到预算与轮次上限时停止自动续跑。

## 斜杠命令

| 命令 | 操作 |
| --- | --- |
| `/goal <objective>`、`/goal` | 创建或替换目标（支持内联契约前缀）；打开目标弹窗（非 TUI 输出摘要）。 |
| `/goal show` | 输出完整状态、契约、质量门槛、当前计划、轮次与最近一次 Judge 裁决。 |
| `/goal draft <描述>` | 调用只读 Judge 根据粗略描述起草结构化 `GoalContract`，确认后激活。 |
| `/goal edit`、`/goal pause`、`/goal resume`、`/goal clear` | 编辑、暂停、恢复或清除目标。`/goal resume` 会重置轮次与防打转计数。 |
| `/goal gate add [--every-turn] <cmd>` | 添加由用户管理的 shell 质量门槛；默认在终态候选时执行，加 `--every-turn` 每轮执行。 |
| `/goal gate list`、`/goal gate remove <n>`、`/goal gate clear` | 查看、按序号移除或清空当前目标的质量门槛。 |
| `/goal judge` | 打开只读 Judge 详情弹窗查看各轮裁决与工具轨迹。 |
| `/goal unwait` | 解除当前的等待屏障并立即续跑。 |
| `/goal agent-edit [修改要求]`、`/goal agent-edit off` | 授权一次模型编辑并可附带修改要求，或撤销未使用的授权。 |
| `/goal agent-resume <说明>`、`/goal agent-resume off` | 授予当前回合一次性的恢复授权，或撤销未使用的授权。 |

## 模型工具

### `goal`

| `action` | 行为与约束 |
| --- | --- |
| `get` | 只读；返回目标状态、契约、门槛、轮次、用量、剩余预算及可用的 `agentEditToken`、`agentResumeToken`。 |
| `create` | 仅在用户明确要求时创建；当前存在未完成目标时拒绝。`token_budget` 由用户显式指定。 |
| `edit` | 提交完整 `objective` 与匹配的 `edit_token`，仅修改当前 `active` 目标文本，不改预算、状态或用量。 |
| `resume` | 提交匹配的 `resume_token` 与可选 `reason`，将处于 `paused`、`blocked` 或 `usageLimited` 的目标恢复为 `active`。 |
| `update` | 只接受 `complete` 或 `blocked`（可附 `reason`）。在回合内调用时仅记录终态提议，由回合末的质量门槛与只读 Judge 最终裁决。 |

### `update_plan`

`update_plan` 由 Goal 扩展托管，用于在长任务中维护扁平步骤列表或单层阶段分组（`pending`、`in_progress`、`completed`），每次调用整表覆盖并写入会话分支。

- 普通非 Goal 会话中默认 `hidden`，对模型不可见。
- 仅在 Goal 处于 `active` 时动态暴露为 `direct`，并在每次模型请求的尾部非持久化附加当前计划。
- Goal 进入 `paused`、`blocked`、`usageLimited` 或 `budgetLimited` 时隐藏；Goal `complete` 或 `clear` 时在会话分支写入 `goal-plan` 归档记录、清空内存计划并隐藏工具。

## 契约与质量门槛

创建或编辑目标时，可在多行文本中使用以下内联前缀声明可选的 `GoalContract`，或通过 `/goal draft <描述>` 自动起草：

```text
Refactor authentication module
outcome: Token verification passes all unit and contract tests
verification: npm test
constraints: Keep public API compatible
boundaries: Do not change database schema
stop_when: All tests pass with zero warnings
```

质量门槛（Quality Gates）只能由用户通过 `/goal gate` 管理，模型不可修改或绕过：

- 默认 `on_done` 模式在 Judge 裁定 `done`（或禁用 Judge 且 Worker 提议 `complete`）时运行，全部通过才正式标记 `complete`；`blocked` 提议不触发 `on_done` 门槛。
- `--every-turn` 模式在每轮结束先于 Judge 运行，失败时直接短路 Judge。
- 单条门槛超时 60 秒，超时后终止进程组；失败时携带退出码与最多 3 KB 尾日志打回续跑。连续门槛失败累计 3 次后自动 `pause`，通过或执行 `/goal resume` 时归零。

## 只读监督 Judge 与防打转护栏

全局配置 `[goal]` 与 `[goal.judge]` 定义轮次上限与 Judge 行为，详见 [参数说明](../../metis-pi-config.md#goal-与-goaljudge)：

```toml
[goal]
autoCompactOnOpenAISafetyRefusal = true
maxRounds = 50

[goal.judge]
enabled = true
provider = ""
model = ""
thinking = ""
maxToolCalls = 6
timeoutMs = 60000
maxParseFailures = 3
maxTransportFailures = 5
```

Judge 在隔离的 Pi 内存会话中运行，仅开放 `read`、`grep`、`find`、`ls`，受 `maxToolCalls` 与 `timeoutMs` 硬控，不加载子扩展。`provider` 或 `model` 为空时回退当前会话模型；Judge 消耗的 token 计入目标用量与 `tokenBudget`。

Judge 对话流按目标与修订号保存在会话分支的 `goal-judge-turn` 与 `goal-judge-fold` 记录中，不依赖自由笔记。超过 24 轮或约 48K tokens 时，系统确定性折叠旧轮次为结构化表格（附带归档绝对路径），保留最近 6 轮原文。每轮完整事实包、只读工具轨迹与裁决同步追加至本地 JSONL 归档 `<agentDir>/metis/goal-judge/<sessionId>-<goalId>.jsonl`（权限 `0600`，记录含 `revision` 字段），Judge 可用 `read` 或 `grep` 按需检索。

每轮 Judge 产出 `continue`、`done`、`blocked`、`paused` 或 `wait`。当用户最新真实消息明确要求停止、暂停或切换话题时，Judge 可直接返回 `paused`。Judge 运行期间状态栏显示 `Judging goal…`；收到新用户输入会立即中止并丢弃过期裁决，按 `Esc` 会中止 Judge 并直接暂停目标。

偶发解析或传输错误时按 fail-open 续跑；连续 JSON 解析失败达到 `maxParseFailures`（默认 3）或传输失败达到 `maxTransportFailures`（默认 5）时自动 `pause`。

防打转护栏分两层生效。回合内同一工具调用或无效工具名连续重复 3 次时注入 1 次纠偏 `steer`，再犯则中止本轮。跨轮出现连续 2 轮同构活动、连续 3 轮空回复或仅失败 `exec`、连续 2 轮相同 Judge `reason` 时，先进入 1 次只读 Judge 破局模式；破局后仍停滞、非运行时无进展连续达到 3 轮，或达到 `maxRounds`（`0` 表示不限）时自动 `pause`。

存在 OCC 后台维护或本会话活跃直接子代理时，目标确定性停泊并跳过 Judge，待维护结束或子代理回报后自动唤醒。仅有后台 shell 运行时，运行中的命令列表会提供给 Judge，由 Judge 决定返回 `wait`（上限 30 分钟，可用 `/goal unwait` 提前解除）或 `continue`。

## 一次性授权

### 编辑授权（`/goal agent-edit`）

目标处于 `active` 时，执行 `/goal agent-edit 保留现有验收条件，再加一项 Windows 验证` 会创建一次性授权并发送修改要求；不带参数时仅创建授权。模型通过 `goal({ action: "get" })` 获取 `agentEditToken`，再调用 `goal({ action: "edit", objective, edit_token })` 提交 1 至 4,000 字符的完整目标文本。成功一次即消耗授权，无效调用会保留授权。手动替换或编辑、暂停或结束目标、切换分支、重载和关闭会话都会撤销授权。

### 单回合恢复授权（`/goal agent-resume`）

目标处于 `paused`、`blocked` 或 `usageLimited` 时，执行 `/goal agent-resume <自然语言说明>` 会授予当前回合一次性的恢复权限，并触发模型评估条件。模型通过 `goal({ action: "get" })` 获取 `agentResumeToken`，满足用户说明时调用 `goal({ action: "resume", resume_token, reason })` 恢复目标。若该回合结束时模型未调用恢复即停下，或用户发送新输入、切换分支、执行 `/goal agent-resume off`，授权立即作废，后续须由用户重新授权。

## 查看与弹窗

- 全屏点击目标状态栏或执行 `/goal` 打开目标弹窗：`Ctrl+E` 编辑，`Ctrl+S` 保存，`Esc` 放弃草稿或关闭；清除按钮仅在 `paused` 或 `complete` 时显示。
- Judge 每次裁决后在对话流渲染 1 行紧凑摘要，单击摘要行或执行 `/goal judge` 打开只读 `GoalJudgeViewer` 弹窗查看完整裁决、只读工具轨迹与证据摘录（硬上限 500 行，超出部分提示归档路径）。

## OpenAI 安全拦截后的恢复

默认开启 `[goal].autoCompactOnOpenAISafetyRefusal = true`。Goal 活跃时，如果 `openai` 或 `openai-codex` 的最终错误包含 `This content was flagged for possible cybersecurity risk.`，Metis 会压缩上下文，向 Agent 发送安全提示，然后继续当前 Goal。压缩摘要保留目标、已验证进展和后续所需证据，省略重复操作及规避拦截的指令。

每次恢复后的五个 `agent_start` 请求构成观察窗口，原生重试也计入。连续三次压缩恢复都在各自窗口内再次被拦截时，第四次命中会将 Goal 标记为 `blocked` 并停止恢复。窗口内五次请求均通过时结束观察，后续拦截开启新序列。计数随 Goal 写入会话分支；手动暂停、恢复、编辑、替换或清除会重置。

其他失败沿用 Goal 的常规处理。压缩或安全提示入队失败时，保留原错误并停止自动续跑。关闭配置后，这类错误按普通失败处理。修改配置后执行 `/reload`。

## 用量、续跑与缓存

用量归发起该轮的目标，优先采用非缓存输入与输出之和（含 Judge 消耗），缺少分项用量时采用总 token 数。计时仅覆盖在线运行。

每轮自动续跑只写入约 10 行精简指令，携带目标与 Judge 的 `reason` 和 `next_step`。当前 `update_plan`、契约与预算余量通过 `context` 钩子非持久化附加在请求尾部，避免改动历史前缀。Judge 证据窗锚定本地分支的 `evidenceCursor`，不受远端压缩覆盖。后台压缩与续跑的关系见 [Condense](condense.md)。
