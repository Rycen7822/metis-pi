# metis-pi

[English](README.md) | **简体中文**

Pi 的 Codex 风格转录界面与工作流扩展。**Metis 0.25.0 仅适配 Pi 1.8.0**，需要 Node.js **22.19.0+**。

## 安装

```bash
pi install git:git@github.com:Rycen7822/metis-pi.git
# 本地开发：npm install 后执行 pi install .
```

安装或更新 Metis 前先使用 Pi 1.8.0；旧 SDK 不再支持。官方 managed 布局通过普通 Git/npm 安装或 `pi update --extensions`，会自动安装随包预编译的 [SDK 补丁](sdk-patches/pi-1.8.0/README.md)，并在 `pi` 入口同目录自动注册 `metis` 命令，更新后可直接运行 `metis` 启动原生 Rust TUI。Metis 切换到完整的新发行目录并保留上一版用于回退。重启 Pi 后生效，`/reload` 无法替换运行中的 SDK。其他 Pi 版本或非 managed 布局保持原样并提示。

重启 Pi 并选择 `metis-pi` 主题。先禁用同名独立提供者：`@howaboua/pi-codex-conversion`、`pi-web-access`、`pi-session-recall`、`@narumitw/pi-lsp`，以及 agent-stuff 的 BTW/commit/github/uv 资源；原文件和会话保留。详见[内置维护扩展](docs/features/managed-plugins.md)和 [LSP](docs/features/lsp.md)。

用 Pi 包入口过滤单独停用功能，例如在包配置中设 `"extensions": ["-extensions/goal.ts"]`；详见[功能手册](docs/README.md)。

## 功能

| 功能 | 行为 |
| --- | --- |
| [工具转录](docs/features/display.md) | 内建工具紧凑行、探索分组、流式 write 预览与 diff；第三方保留原生 renderer。 |
| [思考显示](docs/features/display.md#思考块) | 流式显示最新 6 行，结束折叠；左键切换窥视，右键切换全展开/关闭，Ctrl+T 沿用宿主。 |
| [输入与状态](docs/features/interface.md#输入区) | 灰色输入区、模型/上下文、Working 阶段、实时估算/校准速度、用量及未提交改动。 |
| [选区复制](docs/features/selection-copy.md) | fullscreen 应用选区还原逻辑原文，无法验证的内容回退原生提取。 |
| [长历史](docs/features/interface.md#全屏历史与留白) | 最多保留 5,000 显示行，按需翻页、释放派生缓存；原始记录完整保存。 |
| [goal](docs/features/goal.md) | `/goal` 管理持久目标、计时、预算及跨轮续跑。 |
| [BTW](docs/features/managed-plugins.md#btw-旁路对话) | 沿用当前 Pi 模型/认证的旁路对话，可将摘要送回主会话。 |
| [多 skill](docs/features/skills.md) | 一次展开多个 skill，在转录中合并折叠。 |
| [随包 skills](docs/features/skills.md#随包-skills) | `ast-grep`、`commit`、`github`、`uv`；外部 CLI 另装。 |
| [MCP](docs/configuration.md#mcp) | 默认关闭；缓存发现、懒连接、空闲回收，共用原生 CLI/OAuth 与权限。 |
| [Neural Search](docs/features/neural-search.md) | 经 `tool_search` 发现 deferred `neural_search`，提供原生路径/内容搜索及 CPU 语义搜索。 |
| [会话检索](docs/features/managed-plugins.md#会话检索) | deferred `session_recall`：字面 JSONL 搜索、本地 BM25 + Bekko128 混合检索，以及零配置增强重排（复用 Blink-code-16M + 随包原生 `fleet-reranker-19m`）。 |
| [LSP](docs/features/lsp.md) | direct `lsp` 诊断/修复，`write: true` 才写入；只读策略请同时检查 `action` 和 `write`。 |
| [子代理](docs/subagents/native.md) | 持久 Pi 子代理、deferred codemode 工具、问题与完成唤醒；需 Python 3.11+，只启用一个提供者。 |
| [执行工具](docs/execution.md) | deferred PTY 会话；图片用 Pi `read` + `image()`，provider 和登录归 Pi。 |
| [Dynamic agents](docs/features/dynamic-agents.md) | 按 provider/模型选择下一 run 的全局指令，保留项目规则与源文件。 |
| [Action Fusion](docs/features/action-fusion.md) | edit/write 成功后执行 `then_run`，分别保留状态、diff 和日志。 |
| [远端压缩](docs/features/codex-compaction.md) | OpenAI/Codex 加密检查点、持久化回放与跨模型恢复。 |
| [OpenAI 模型目录](docs/configuration.md#pi-152-模型与预热) | 按当前 ChatGPT 登录刷新 `openai` 和 `openai-codex` 的可用模型。 |
| [condense](docs/features/condense.md) | 整理工具历史，按引用回读原文；自动整理和空闲整段压缩默认关闭。 |

偏好统一存于全局 `~/.pi/agent/metis-pi.toml`（跟随 `PI_CODING_AGENT_DIR`），项目级覆盖不在支持范围内。`/metis-config init` 创建缺失默认配置及[参数说明](metis-pi-config.md)，已有 TOML 直接编辑，缺项采用[默认模板](metis-pi.toml)。旧 LSP JSON 须手工迁移，子代理后端变更后须安全重启 daemon。`[appearance] enabled = false` 只关显示；Pi 的模型/主题/packages/trust/MCP 凭据仍留原处。详见[配置参考](docs/configuration.md)。

## 恢复延迟实测（`metis -r` vs 原版无插件 Pi 1.8.0）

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

## 增强会话检索重排实测（原生 `fleet_engine` vs OpenVINO）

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

### 五套官方基准端到端检索效果（8,096 题 / 8,019 计分题）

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
- 精确复制依赖 fullscreen 应用选区；表格、未知 Markdown、图片和终端原生选区保留各自回退。
- 5,000 行限制显示窗口；超大组件可能完整排版一次，原生搜索只查已加载历史。
- editor/footer/Working 替换可能冲突；与 `pi-copy-soft-wrap` 只能启用其一。
- 随包 PTY/FFF 支持 Linux x64（FFF 要求 glibc ≥2.31）及 Windows 10/11 x64；Windows 需 Git Bash，semantic 另需准备 Linux x64 运行包。更新已加载原生资产前先退出 Pi。

[兼容性](docs/compatibility.md)列出契约与限制，插件组合请以实测为准。

## 开发

```bash
npm ci --ignore-scripts --bin-links=false --no-audit --no-fund
npm run verify
```

`npm run test:pty` 检查终端交互，`npm run preview` 生成静态预览。[开发说明](docs/development.md)涵盖检查/构建/发布，[架构](docs/architecture.md)列出所有权，[CHANGELOG](CHANGELOG.md)记录版本变更。

## 来源与许可

基于 `pi-codex-style-tools`（MIT）；goal、BTW、commit/github/uv 保留 Apache-2.0 来源，codex-conversion 与 LSP 保留 MIT 来源。详见 [NOTICE](NOTICE)、[LICENSE](LICENSE)、[LICENSE-APACHE-2.0](LICENSE-APACHE-2.0)。本项目与 OpenAI、Pi 上游无官方关联。
