# 架构

Metis 以 Pi 扩展包运行，交互终端由原生 Rust TUI 承担，非交互与子命令直通无头 Pi：

- **Native Rust TUI**：`metis`（`src/pi-sdk/metis-launcher.mjs` 启动 `native/tui/crates/metis-tui-app` 预编译二进制）通过本地协议托管无头 Node 宿主（`scripts/build-tui-host.mjs` 构建自 `src/tui-host/`）；宿主与扩展分包（`scripts/build-extensions.mjs` 构建自 `extensions/*.ts` 到 `src/extensions-bundle/` 下的 `dist/`）均严禁导入 `@earendil-works/pi-tui` 或 `modes/interactive`（构建与协议测试强制拦截）。
- **Headless / RPC / 子代理**：`-p`/`--print`、`--mode rpc|json`、常规子命令与子代理进程直通无头 Pi CLI 并复用同一套扩展逻辑。

Pi 负责模型、认证、会话、工具权限与 Codemode；缺少扩展接口的宿主集成由随包 [Pi SDK 补丁](../sdk-patches/pi-1.10.0/README.md) 与 `src/pi-sdk/` 提供。

## 模块边界

| 领域 | 入口与实现 |
| --- | --- |
| 原生基础设施（Rust） | `native/core/crates/`：`metis-ipc`（同用户 UDS + Windows Overlapped Named Pipe 守护进程框架、有界 NDJSON 行读、本地管道校验）、`metis-sys`（Agent 目录解析、ISO-8601 解析与私密文件原子写），零重依赖供所有原生组件复用。 |
| 会话存储与索引（Rust） | `native/storage/crates/`：`metis-session-store`（单文件 SQLite WAL + Zstd 字典 + 冷区合块 + 原始二进制附件存储引擎）、`metis-session-idx`（MTSX v1.1 二进制会话索引，`sqlite` 可选特性），供 Native TUI、Session Recall、Condense 与 Node N-API 桥共同消费。 |
| 原生 TUI（Rust） | `native/tui/crates/`：`metis-tui-app`（应用状态机/宿主监管）、`metis-tui-widgets`（卡片/面板/弹窗）、`metis-tui-render`（布局/Markdown/SGR/选区复制来源）、`metis-tui-visual`（LaTeX/Mermaid/Kitty/剪贴板）、`metis-tui-tty`（TTY/ConPTY/按键）、`metis-tui-protocol`（协议）。 |
| 无头宿主（TS） | `src/tui-host/`：`cli.ts` / `host-server.ts` 承载会话与 RPC；`native-ui-context.ts` 与 `ext-render.ts` 桥接扩展 UI/自定义渲染；`keybindings-config.ts` 同步 Pi 快捷键；`history-view.ts` 分页读取历史；`metis-bridges/` 对接原生面板。 |
| 扩展打包与装配 | `extensions/` 入口经 `scripts/build-extensions.mjs` 编为 `src/extensions-bundle/` 惰性分包；`src/lazy-extension.ts` 延迟加载重模块；`src/collaboration.ts` 定义跨扩展事件；`src/pi-sdk/` 管理随包 SDK 安装、补丁校验与 `metis` 启动器。 |
| 配置与模型策略 | `extensions/config.ts` 与 `src/configuration/` 读写全局 `metis-pi.toml`（各扩展自校验字段）；`extensions/custom-providers.ts` 与 `src/custom-providers/` 提供零外部依赖的自定义 Provider 探测、目录同步与 `/providers` 原生工作台；`src/model-catalog/` 接管账号模型目录；`src/cache-prefix.ts`、`src/retry-policy.ts`、`src/openai-safety.ts` 处理缓存前缀、重试与安全策略。 |
| 指标与共用辅助 | `src/appearance/activity/` 维护交互计时、结果、输出速度与会话用量账本供 Native TUI 桥消费；`src/presentation/` 提供工具来源归属、文本清洗与紧凑格式化；`src/native-helper/` 桥接 `native/services/crates/metis-helper`。 |
| 交互、目标与工具发现 | `src/goal/`（长任务契约/门槛/Judge）、`src/dynamic-agents/`（按模型切换全局指令）、`src/skills/`（技能入口与多技能展开）、`src/btw/`、[`src/ask-user-question/`](../src/ask-user-question/METIS.md)、`src/tool-discovery/`（`tool_search` 与压缩边界工具保留）。 |
| 执行与原生工具 | `src/execution/` 原地增强 Pi 内置 `bash`/`powershell`（`shell-tool.ts`、`exec/` PTY 与后台会话）及编辑后命令（Action Fusion）；原生进程桥位于 `native/tools/`（`exec` + `crates/codex-utils-pty`），归档与压缩辅助位于 `native/services/crates/metis-helper`（`metis_serve_ipc`、`metis_condense`）。 |
| 上下文与压缩 | `src/condense/` 管理工具原文归档与请求投影；`src/remote-compaction/` 管理远端检查点压缩；`src/context-compaction/` 与 `extensions/compaction-policy.ts` 配置压缩策略与上限；`extensions/usage.ts` 与 `src/usage/` 提供增量会话用量扫描、洞察与 `/usage` 原生仪表盘；`extensions/context-view.ts` 与 `src/context-view/` 提供只读上下文测量、注入归因与 `/context` 原生双标签透视面板。 |
| 搜索、LSP 与 MCP | [`src/neural-search/`](../src/neural-search/METIS.md) + `native/services/crates/metis-search-daemon`（`fff-core` 常驻检索）、本地 Semantic 引擎与共享本地向量编码器 `src/local-embedding/`（`metis-embedding-common` / `metis-bekko` / `metis-blink`）；[`src/pi-lsp/`](../src/pi-lsp/METIS.md) 路由语言服务器；`src/mcp/` 缓存目录并复用 Pi 认证与协议。 |
| 网页、回忆与子代理 | [`src/pi-web-access/`](../src/pi-web-access/METIS.md) + `native/services/crates/metis-web-worker`；[`src/pi-session-recall/`](../src/pi-session-recall/METIS.md)；`src/subagents/`（TS 宿主、Python 调度与账本、`native/services/crates/metis-subagent-bridge`）。 |

## 数据流与契约

- **工具与显示**：工具注册在 Pi 注册表，Codemode 共用同一注册表并传递父调用 ID。Native TUI 通过 `src/tui-host/ext-render.ts` 兜底第三方扩展的 `renderCall`/`renderResult`/`registerMessageRenderer`/`setWidget`/`ui.custom`；选区复制优先消费帧来源映射。
- **原文与投影**：`src/condense/` 将可恢复工具原文写入归档，再在请求投影层决定替换或摘要；每轮压缩由单一发布者提交。跨扩展事件统一定义在 [src/collaboration.ts](../src/collaboration.ts)。
- **关键取舍**：非显而易见的性能与边界决策见 [架构决策](decisions.md)。

## 持久化与交付

- 配置、会话归档、子代理账本与渲染缓存各自隔离；已接受的子代理任务在父端退出后继续运行，见 [生命周期](subagents/lifecycle.md)。
- 根目录 `package.json` 的 `files`、`optionalDependencies` 与 `pi` 字段定义发布清单（含扩展分包、主题、`skills/`、`assets/pi-sdk/`、`sdk-patches/` 与随包 `fleet-reranker-19m` 权重）；JS 运行包（`src/extensions-bundle/`、`src/tui-host/`、`src/pi-web-access/` 的 `dist/`）与各平台 Rust 预编译二进制（`packages/metis-native-{linux,win32}-x64`，`src/native-bin/resolve.mjs` 解析）均不进 Git，统一在构建/发版时生成分发；本地构建与验证见 [开发与验证](development.md)。
