# 工具发现

直接调用工具时使用 Metis `tool_search`（`model-only`）按需搜索并激活；在 Codemode JS 脚本内使用 Pi 1.10.0 原生 `await api(...)` 查询紧凑 TypeScript 签名。

- **脚本外（`tool_search`）**：
  - `search`（默认）按关键词列出候选，激活由 `describe` 完成。传 `namespace` 可缩小范围；只传 `namespace` 则列出该分组及其可用说明。结果有 `nextOffset` 时，用相同条件和 `offset` 继续。
  - `describe` 接受精确工具名，返回顶层参数和可用的 Codemode 签名（含返回类型）。如果工具可激活且参数名满足 provider 约束（`isMcpInputSchemaDeclarable`），仅激活精确匹配项供后续直接调用；参数名不合规范的工具保留仅从 Codemode 脚本调用；名称无匹配时返回错误。
- **脚本内（`api(...)`）**：

```js
return await api("subagents", "neural_search", { query: "search file contents", limit: 5 });
```

已经知道准确名称时可跳过搜索。多个操作共用一个工具名时，再向该工具查询操作参数，例如 `neural_search({ action: "describe", target: "grep" })`。工具发现只读取目录和参数定义；目标工具执行及权限检查由后续调用负责。

脚本可直接调用启动时绑定的工具；尚在连接中的命名空间（pending namespace）同样可在当前脚本内直接调用或由 `api()` 按需等待就绪，其他运行中新增的工具从下一个脚本开始绑定。`tool_search` 读取当前会话目录并管理直接调用的激活与裁剪；`api()` 与 `ALL_TOOLS` 描述当前脚本的绑定与连接中命名空间。

已声明或已通过网关查看过的工具，同名但参数改变时会提示重新 `describe`。参数变更提示针对这些已知工具，搜索候选保持惰性。

## 压缩边界工具保留

默认全局启用 `[toolRetention]`，覆盖普通会话与 Goal 会话中的全部 deferred 工具（含 MCP）。详见 [参数说明](../../metis-pi-config.md#toolretention)。

- 上下文压缩完成后，Metis 统计上轮压缩窗口内的直接工具调用、`codemode` 嵌套调用及 `tool_search(action="describe")` 记录，按顺序合并保留：末尾 `recencyTurns`（默认 2）轮内用过或 `describe` 过的工具优先，其次是窗口调用频次前 `topK`（默认 5）个工具。
- 使用 Metis 文本压缩时，摘要模型可额外在尾部输出 `<metis-keep-tools>` JSON 数组推荐最多 5 个工具名，经已注册 deferred 白名单校验后按模型顺序追加合并；合并后的 deferred 工具总上限为 `maxRetained`（默认 8）。所有非 `deferred` 基础工具、`tool_search`、`codemode` 及活跃 Goal 的 `update_plan` 豁免裁剪。
- 压后请求会在 `context_with_system` 投影层裁剪首条系统消息中已淘汰工具的 `toolsAdded` 声明，并紧随压缩摘要注入 1 行当前已激活的 deferred 工具清单与热子动作紧凑签名（上限 1.5 KB），供后续轮次直接调用而无需重复 `describe`。
