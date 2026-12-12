# metis-pi

[English](README.md) | **简体中文**

基于 Pi 构建的全功能、高性能长程工程 Coding Agent。**Metis 1.1.1 仅适配 Pi 1.10.0**，需要 Node.js **22.19.0+**。

![Metis-Pi v1.1.1 系统架构](docs/assets/architecture.svg)

## 安装

```bash
pi install git:git@github.com:Rycen7822/metis-pi.git
# 本地开发：npm install 后执行 pi install .
```

安装或更新 Metis 前先安装 Pi 1.10.0；不支持更早 SDK。在官方受管 Pi 1.10.0 布局上，普通 Git/npm 安装或 `pi update --extensions` 会自动应用随包预编译的 [SDK 补丁](sdk-patches/pi-1.10.0/README.md)，并在 `pi` 同目录注册 `metis` 可执行文件（Linux x64 与 Windows x64）。更新后可直接运行 `metis` 启动原生 Rust TUI，也可继续使用传统 `pi` 前端（在传统 `pi` 中选择 `metis-pi` 主题）。

Metis 按完整发行目录原子切换，并保留上一版供回退。更新后须完全退出并重启运行中的 `pi`、`metis` 和原生服务进程——`/reload` 仅重载扩展，无法替换运行中的 SDK 与可执行文件。其他 Pi 版本或非受管布局保持原样并提示。

先禁用冲突的同名独立提供者：`@howaboua/pi-codex-conversion`、`pi-web-access`、`pi-session-recall`、`@narumitw/pi-lsp`，以及 agent-stuff 的 BTW/commit/github/uv 资源；原文件和会话均保留。详见[内置维护扩展](docs/features/managed-plugins.md)和 [LSP](docs/features/lsp.md)。单独停用某项功能可用 Pi 包入口过滤，例如 `"extensions": ["-extensions/goal.ts"]`；完整说明见[功能手册](docs/README.md)。

## 使用原生 Rust TUI（`metis`）

```bash
metis                        # 启动原生 Rust TUI 新建交互会话
metis -r                     # 零 Node 秒开本地会话选择列表（.v1.idx）
metis -c                     # 继续当前目录最近一次会话
metis --model <provider/id>  # 原样支持常规 Pi 启动参数
metis -p "解释这个仓库"      # 非交互参数自动直通底层 Pi CLI
```

- **与 `pi` CLI 无缝兼容**：在交互式终端中运行 `metis` 会启动预编译的原生 Rust 全屏界面（Linux x64 / Windows x64）并托管无头 Node 宿主；遇到非交互调用（`-p`/`--print`、`--mode rpc|json`、`--export`、`--list-models`、`-h`/`--help`、`install`/`update`/`auth`/`mcp`/`config` 等子命令或非 TTY 管道）会自动直通底层 `pi` CLI，不输出任何 TUI 控制码。
- **零 Node 启动与 `/hibernate`**：`metis -r` 基于本地 `.v1.idx` 毫秒级渲染历史列表并在后台预热 Node 宿主；对话空闲时执行 `/hibernate` 可关闭后台 Node 宿主（释放至 `0 MiB` Node 内存）同时保持终端界面与历史可浏览，发送下一条消息时自动唤醒重连。
- **原生面板与终端交互**：`/providers`、`/usage`、`/context`、`/goal`、`/btw`、`/mcp`、`/metis-subagents`、`/pruner settings` 与 `ask_user_question` 均提供原生 Rust 面板/弹窗（第三方 Pi 扩展继续通过 `ExtRenderHost` 兜底显示）；输入 `@` 直连 `metis_search_daemon` 模糊搜文件，并原生支持 LaTeX、Mermaid、Kitty 图片与全屏选区精确复制（含 GFM 表格还原）。
- **常用操作与传统前端回退**：`/hotkeys` 查看当前快捷键、`/tree` 切换分支、`/debug` 查看原生 TUI 与会话诊断（有选区时 `Ctrl+C` 直接复制，`Ctrl+O` / `Ctrl+T` / `Ctrl+End` 分别展开工具输出、切换思考块、跳到最新消息）。如需终端原生滚动缓冲区或使用传统前端，可运行 `metis --tui-mode regular` 或直接使用 `pi`（选择 `metis-pi` 主题）。

## 功能

### 原生 Rust TUI 与界面

| 功能 | 行为 |
| --- | --- |
| [原生 Rust TUI（`metis`）](docs/architecture.md) | 随包预编译的 Rust 终端客户端（Linux x64 / Windows x64）连接无头 Node 宿主，通过本地 `.v1.idx` 二进制索引秒开大历史，支持 `/hibernate` 关闭后台 Node 宿主同时保留界面并在下次发消息时自动恢复。 |
| [工具转录与思考块](docs/features/display.md) | 内建工具紧凑行、探索分组、流式 `write` 预览与 diff；[思考块](docs/features/display.md#思考块)带实时计时与自动折叠，左键窥视、右键全展开/关闭；第三方保留原生 renderer。 |
| [输入区与状态栏](docs/features/interface.md#输入区) | 斜杠命令与参数补全、鼠标/键盘选区与范围删除、模型/上下文状态、Working 阶段、实时估算/校准输出速度、用量及 Git 未提交改动。 |
| [选区复制](docs/features/selection-copy.md) | 全屏应用选区还原逻辑原文，复制渲染后的 GFM 表格时还原为标准 Markdown 表格；无法验证的内容回退原生提取。 |
| [长历史](docs/features/interface.md#全屏历史与留白) | 最多保留 5,000 显示行，按需翻页并释放派生缓存；原始 JSONL 记录完整保存。 |

### 长程任务与上下文管理

| 功能 | 行为 |
| --- | --- |
| [长任务目标（`/goal`）](docs/features/goal.md) | 持久目标与跨轮续跑，支持内联 `GoalContract` / `/goal draft`、计时与预算、模型不可绕过的 shell 质量门槛（`/goal gate`）、只读监督 Judge（`/goal judge`）、防打转护栏与仅激活态可见的 `update_plan`。 |
| [子代理](docs/subagents/native.md) | 持久原生 Pi 子代理、deferred codemode 工具、提问与完成唤醒；已接受任务在父端退出后继续运行。需 Python 3.11+ 且仅启用一个子代理提供者。 |
| [Condense（`/pruner`）](docs/features/condense.md) | 由 `metis_condense` 归档工具原文并在请求中投影摘要，按需通过 `context_tree_query` 回读原文；自动整理与空闲整段压缩默认关闭。 |
| [上下文压缩](docs/features/codex-compaction.md) | 支持 OpenAI/Codex 远端加密检查点与跨模型恢复、可选本地结构化压缩（`[ContextCompaction]`），并在压缩边界[保留近期活跃工具定义](docs/features/tool-discovery.md#压缩边界工具保留)。 |
| [BTW 与结构化提问](docs/features/managed-plugins.md#btw-旁路对话) | `/btw` 复用当前 Pi 模型/认证发起旁路对话并可选把摘要送回主会话；[`ask_user_question`](docs/features/ask-user-question.md) 提供交互式结构化问卷。 |
| [用量与上下文透视](docs/commands.md) | `/usage` 增量扫描会话用量与费用分布，`/context` 只读查看最近请求的 13 类 token 占比与扩展注入来源（`metis` 显示原生面板，`pi` 输出文本摘要）。 |

### 本地搜索与会话记忆

| 功能 | 行为 |
| --- | --- |
| [Neural Search](docs/features/neural-search.md) | 经 `tool_search` 发现 deferred `neural_search`：常驻 `fff-core` 路径/内容检索服务（`metis_search_daemon`）及 Linux x64 CPU 语义检索（`Blink-Code-16M` + `Bekko128` + Guarded A 重排）。 |
| [会话检索](docs/features/managed-plugins.md#会话检索) | deferred `session_recall`：字面 JSONL 搜索、本地 BM25 + `Bekko128` 混合检索，以及零 Python 增强重排（共享 `Blink-code-16M` + 随包原生 `fleet-reranker-19m`，`25/50/25` 融合，超 512 token 回退启用 `40/40/20` 三路融合）。 |

### 工程工具链与提供商

| 功能 | 行为 |
| --- | --- |
| [执行会话与 Action Fusion](docs/execution.md) | 原地增强内置 `bash` / `powershell`，支持交互式 PTY（`tty: true`）与后台会话（`timeout` / `session_id` / `stdin` / `kill`，由 `metis_exec_bridge` 支撑），以及 `edit`/`write` 的 [`then_run`](docs/features/action-fusion.md) 修改后命令（分别保留状态、diff 与日志）。 |
| [LSP、MCP 与网页访问](docs/features/lsp.md) | direct `lsp` 诊断/修复（`write: true` 才写入）；默认关闭的懒连接 [MCP](docs/configuration.md#mcp)（缓存发现、共用原生 CLI/OAuth）；由 `metis_web_worker` 支撑的 [`web_access`](docs/features/managed-plugins.md#网页访问)。 |
| [提供商与模型目录](docs/commands.md) | `/providers` 自定义 LLM 提供商工作台（网关探测与 `models.dev` 元数据同步），以及按当前登录账号[刷新 OpenAI / `openai-codex` 模型目录](docs/configuration.md#模型目录与预热)。 |
| [Skills 与动态指令](docs/features/skills.md) | 单次展开多 skill 并合并折叠、随包 `ast-grep`/`commit`/`github`/`uv` skills，以及[按 provider/模型切换全局指令](docs/features/dynamic-agents.md)。 |

偏好统一存于全局 `~/.pi/agent/metis-pi.toml`（跟随 `PI_CODING_AGENT_DIR`），不支持项目级覆盖。`/metis-config init` 创建缺失默认配置及[参数说明](metis-pi-config.md)，已有 TOML 直接编辑，缺项采用[默认模板](metis-pi.toml)。旧 LSP JSON 须手工迁移，子代理后端变更后须安全重启 daemon。`[appearance] enabled = false` 只关显示；Pi 的模型/主题/packages/trust/MCP 凭据仍留原处。详见[配置参考](docs/configuration.md)和[操作速查](docs/commands.md)。

## 性能与效果实测

### 恢复延迟（`metis -r` vs 原版无插件 Pi 1.8.0）

同机、同 `140×40` Linux PTY、同 `pi-node` 运行时、同项目会话目录（4 个会话共约 1.58 GB，含 1.15 GB / 48,201 条消息的超大历史与 23 MB / 926 条消息的常规历史；每组连续 3 次热态采样）。Metis 开启全套内置扩展；原版 Pi 1.8.0 使用 `--no-extensions --no-skills --no-prompt-templates --no-themes` 关闭所有扩展与资源。

| 阶段 | Metis（`metis -r`，全套扩展开启） | 原版 Pi 1.8.0（零扩展） | 对比 |
| --- | --- | --- | --- |
| 启动命令 → 首字节输出 | `1.2–1.8 ms` | `150–159 ms` | 快 ~100× |
| 启动命令 → 4 条完整会话列表出现 | **`3.2–4.3 ms`**（中位 ~3.6 ms） | **`6,218–6,617 ms`**（~6.3 s） | **快 ~1,700×** |
| 选中 **1.15 GB** 会话 → TUI 首屏出图 | **`140–150 ms`** | **`3,702–3,989 ms`**（~3.9 s） | **快 ~26×** |
| 选中 **1.15 GB** 会话 → 软件完全就绪（0s 秒选 / 停顿 1.5s） | **`486–488 ms`**（首次冷启 `855 ms`） / **`350–359 ms`** | **`3,702–3,989 ms`**（~3.9 s） | **快 8×–11×** |
| **端到端总耗时（1.15 GB 会话，不含人眼停顿）** | **`~0.49 s`**（冷启 `~0.86 s`） | **`~10.2 s`** | **快 ~21×** |
| 选中 **23 MB** 会话 → TUI 首屏出图 | `308–320 ms` | `334–354 ms` | 略快 |
| 选中 **23 MB** 会话 → 软件完全就绪（0s 秒选 / 停顿 1.5s） | `643–646 ms` / **`329–348 ms`** | `334–354 ms` | prewarm 后持平 |
| **端到端总耗时（23 MB 会话，不含人眼停顿）** | **`~0.65 s`** | **`~6.6 s`** | **快 ~10×** |

在 `-r` 列表界面停留选会话期间（如 1.5 秒），Metis 会在后台 prewarm Node 宿主，选中回车后本地 Rust 先出屏，约 10–210 ms 后完整宿主即就绪。

### 增强会话检索重排（原生 `fleet_engine` vs OpenVINO）

同机 Intel Core Ultra 7 265K（Arrow Lake-S，20 物理核，WSL2 Linux x64）、同一 `fleet-reranker-19m` 模型、完全同口径 K16+K64 负载（60 请求 / 4,800 对：30 memory + 30 code，warmup = 6，关闭候选去重）。随包原生 C/Rust 引擎（`scorer.fleetbin`，`26.09 MiB`，零 Python / 零 OpenVINO）按 CPUID 运行时自动分发 Arrow Lake（`AVX-VNNI-INT8` + `AVX-NE-CONVERT`）、通用 `AVX2+FMA+F16C` 与纯标量路径；在 100% 全量 30,608 对验证集上做到**零精度损失**（三集 Macro `nDCG@10 = 0.62371`，高于无损 FP16 基线 `0.62294` `+0.00077`，各分片相关性全部 `r ≥ 0.99977`）。完整数据见[原生引擎实测文档](src/pi-session-recall/native/src/fleet/README.md)。

| 指标 | 原生 `fleet_engine`（`VNNI-SQ-mwo64`） | OpenVINO `bf16:8`（原默认） | OpenVINO `fp32:8` | 相对 OV `bf16:8`（`fp32:8`）提升 |
| --- | --- | --- | --- | --- |
| 热态 K16+K64 吞吐（8t / 16t / 单批 80 对） | **`581.6` / `715.8`（冷睿频 `790.9`）/ `818.0 p/s`** | `79.7 p/s`（`16t`: `102.3 p/s`） | `56.5 p/s` | **快 7.3× / 9.0×–9.9× / 10.3×**（**10.3×–14.5×**） |
| 热态 K16+K64 平均延迟（16t，2-call / 单批） | **`111.8 ms`**（冷睿频 `101.2 ms`）/ **`97.8 ms`** | `1,003.3 ms` | `1,416.2 ms` | **快 9.0×–10.3×**（**12.7×–14.5×**） |
| 热态 `memory_k16_k64` p50 / `code_k16_k64` p50（16t） | **`36.8–41.3 ms`** / **`159.9–179.7 ms`** | `338.3 ms` / `1,574.7 ms` | `394.8 ms` / `2,318.0 ms` | **快 8.2×–9.2×** / **快 8.8×–9.8×** |
| 冷启动单次端到端（`memory` K16+K64，输出完全一致） | **`83.7 ms`** | `1,143.8 ms` | `1,330.7 ms` | **快 13.7×**（**快 15.9×**） |
| 冷启动单次端到端（`code` K16+K64，输出完全一致） | **`128.0 ms`** | `2,074.8 ms` | `3,011.4 ms` | **快 16.2×**（**快 23.5×**） |
| 模型加载（零拷贝 `mmap` vs OpenVINO 编译） | **`0.8–1.4 ms`** | `373.6 ms` | `329.6 ms` | **快 ~270×–460×** |
| 峰值 RSS 内存（8t / 16t） | **`100.4 MB` / `128.8 MB`** | `795.6 MB` | `1,137.7 MB` | **降 6.2×–7.9×**（**降 8.8×–11.3×**） |
| 随包模型磁盘体积 | **`26.09 MiB`**（`scorer.fleetbin`） | `37.78 MiB`（FP16 ONNX） | `74.36 MiB`（FP32 ONNX） | **减 31%**（**减 65%**） |

此外，`metis_session_recall` 共享的 `Bekko128` 与 `Blink-code-16M` 编码器采用零拷贝 `mmap` WordPiece 快路径（严格白名单 + `OnceLock` 兜底，100% 比特级等价）、单遍 `AVX2+F16C+FMA` 向量扫描，并在 `mode="enhanced"` 下并发预热三套模型：

- `Bekko128` 冷加载 `42.7 → 6.4 ms`（**6.6×**）、128 条真实文本单核编码+FP16 `4.21 → 0.12 ms`（**35.5×**）、万条文档余弦扫描 `3.16 → 0.069 ms`（**46.2×**）；`Blink-code-16M` 冷加载 `37.5 → 1.75 ms`（**~21×**）、万条余弦扫描 `1.35 → 0.18 ms`（**7.5×**）。
- 完整独立 worker 冷启端到端延迟（128 chunks）：`mode="hybrid"` 首次冷建 `90.3 → 40.0 ms`（**2.26×**）、热缓存查询 `74.3 → 37.5 ms`（**1.98×**）；`mode="enhanced"` 首次冷建+64 候选精排 `330.8 → 183.0 ms`（**1.81×**）。

### 会话检索五套官方基准端到端实测（8,096 题 / 8,019 计分题）

当前 `mode="enhanced"` 全链路无缓存实测（`BM25 / Bekko128 / Blink-code-16M` `25/50/25` 融合并保留各路独占名额、取消 `prefix=5` 锁定并在同题 K16 精确 token 上限 `cap` 内直接按 `fleet-reranker-19m` 排序填充原文、零超预算样本，以及超 512 token `reranker_input_limit` 回退启用 `40/40/20` 三路融合）。完整说明见[模型包实测文档](src/pi-session-recall/assets/models/fleet-reranker-19m/README.md)。

| 基准集（指标，计分 / 总题数） | **当前调优版（`Blink + 19M`）** | 调优前 `Blink + 19M` | 历史 `Potion + 19M` | 历史 `Old 16M` | `0.6B` Teacher | 配对 胜 / 平 / 负（vs `Potion + 19M`） |
| --- | :---: | :---: | :---: | :---: | :---: | :---: |
| `CodeMemo`（Turn Recall，153 / 153） | **`40.52%`** | `40.07%`（`+0.46 pp`） | `40.39%`（`+0.13 pp`） | `39.86%` | `39.01%`（`+1.51 pp`） | `7 / 142 / 4` |
| `LoCoMo-Conv`（Turn Recall，6,569 / 6,581） | **`50.62%`** | `49.68%`（`+0.94 pp`） | `49.39%`（`+1.23 pp`） | `45.97%` | `53.25%`（`-2.62 pp`） | `339 / 6,013 / 217` |
| `LongMemEval-S`（Turn Recall，470 / 500） | **`85.30%`** | `83.83%`（`+1.48 pp`） | `84.40%`（`+0.90 pp`） | `79.45%` | `83.03%`（`+2.27 pp`） | `23 / 438 / 9` |
| `LongMemEval-M`（Turn Recall，470 / 500） | **`78.51%`** | `76.78%`（`+1.73 pp`） | `77.47%`（`+1.04 pp`） | `73.11%` | `77.52%`（`+0.99 pp`） | `21 / 436 / 13` |
| `SWE-ContextBench`（Session MRR@10，357 / 362） | **`51.05%`** | `47.02%`（`+4.03 pp`） | `46.10%`（`+4.95 pp`） | `45.07%` | `44.92%`（`+6.13 pp`） | `67 / 262 / 28` |
| **五集 Macro**（**8,019 / 8,096**） | **`61.20%`** | `59.48%`（**`+1.73 pp`**） | `59.55%`（**`+1.65 pp`**） | `56.69%`（**`+4.51 pp`**） | `59.54%`（**`+1.66 pp`**） | **`457 / 7,291 / 271`** |

## 兼容边界

- 只接管来源明确的内建工具；陌生宿主、外来补丁或冻结原型走原生，`/codex-ui` 说明原因。
- 精确复制依赖 fullscreen 应用选区；无法验证的内容、图片和终端原生选区保留各自回退。
- 5,000 行限制显示窗口；超大组件可能完整排版一次，原生搜索只查已加载历史。
- 在传统 `pi` 前端中，editor/footer/Working 替换可能与其他 UI 扩展冲突；与 `pi-copy-soft-wrap` 只能启用其一。
- 随包原生二进制（`metis` Rust TUI、`metis_native.node`、`metis_exec_bridge`、`metis_condense`、`metis_serve_ipc`、`metis_search_daemon`、`metis_web_worker`、`metis_subagent_bridge`）支持 Linux x64（`metis_search_daemon` 要求 glibc ≥ 2.38）与 Windows 10/11 x64（需 Git Bash；ConPTY 要求 Windows 10 1809+）。语义搜索与 `metis_session_recall` 要求 Linux x64（glibc ≥ 2.39，零 Python/OpenVINO）。更新已加载原生资产前先退出运行中的 `pi`/`metis` 进程。

[兼容性](docs/compatibility.md)列出契约与限制，插件组合请以实测为准。

## 开发

```bash
npm ci --ignore-scripts --bin-links=false --no-audit --no-fund
npm run verify
```

`npm run test:pty` 检查终端交互，`npm run test:formal` 运行 TLA+ 并发验证，`npm run preview` 生成静态预览。[开发说明](docs/development.md)涵盖检查/构建/发布，[架构](docs/architecture.md)列出所有权，[CHANGELOG](CHANGELOG.md)记录版本变更。

## 来源与许可

基于 `pi-codex-style-tools`（MIT）；goal、BTW、commit/github/uv 保留 Apache-2.0 来源，codex-conversion 与 LSP 保留 MIT 来源。详见 [NOTICE](NOTICE)、[LICENSE](LICENSE)、[LICENSE-APACHE-2.0](LICENSE-APACHE-2.0)。本项目与 OpenAI、Pi 上游无官方关联。
