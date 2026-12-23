# Changelog

仅保留版本差异摘要。当前行为见 [功能手册](docs/README.md)。此前的详细发布/排查记录可用 `git show 4b1319a:CHANGELOG.md` 查看。

## 1.1.3

### Pi 1.11.0 升级与路径/补全对齐

- 唯一基线升级至 Pi 1.11.0（7 个 [SDK 补丁](sdk-patches/pi-1.11.0/README.md) 全部重放至 `0000`–`0006`）。适配文件工具不再剥离前导 `@` 与 `stripAtPrefix`/`normalizeUnicodeSpaces` 移除：原生 TUI 与 `tui-host` 文件补全改为插入纯路径（保留真实 `@types` 等前导 `@`，处理空格引号与行首 `!`、`/...` 避让），`action-fusion` 写前路径解析同步采用字面量 `resolveToCwd` 语义。
- `SessionManager.getSessionName()` 在 `SessionEntryStore` 内维护 O(1) 增量缓存（含 MTSX 热尾 pre-tail 名称回退与回滚/重载失效）；冷目录 `warmConfiguredBuiltins` 贯通 lifetime signal 并在分作用域刷新时跳过全量快照推断。
- 原生 TUI 与宿主对齐上游体验：模型模糊搜索词首锚点对齐与换序优选（`opus55`/`55opus`/`opus5`），footer 展示 `(sub)`/`(payg)` 计费标签并联动 PAYG 告警，OAuth `select` 登录默认项置顶。

## 1.1.2

### 执行会话统一与 `bash`/`powershell` 增强

- 将交互式 PTY 与后台会话能力原地统一进内置 `bash` / `powershell`（支持 `tty: true`、`timeout`、`session_id`、`stdin`、`kill`，由 `metis_exec_bridge` 支撑），退役独立的 `exec_command` / `write_stdin` 与 BgShell UI；防止劫持第三方同名工具，并修复 Windows 下 `metis_exec_bridge` 关闭挂起与 Job 逃逸泄漏问题。

### 传统 Classic Pi TS TUI 全面退役与原生化收敛

- 全面移除传统 Classic Pi TS TUI 核心、扩展自定义 `pi-tui` 渲染器/弹窗与直接 `@earendil-works/pi-tui` 依赖，并退役 SDK 补丁 `0007`（精简为 `0000`–`0006` 共 7 个 [SDK 补丁](sdk-patches/pi-1.11.0/README.md)）；同步从 `metis-helper` 与 `metis-web-worker` 清理遗留 Classic TUI 操作及 `tree-sitter` 依赖。
- 将 Rust 原生 `write_diff` 接入 Action Fusion 写文件差异计算。

### 原生 Web 抓取统一、SSRF 简化与 N-API 归档写入

- 补齐 Rust `metis_web_worker` 的逐跳代理/SOCKS/`NO_PROXY`/DNS 固定 CONNECT、`domainPolicy`、`raw` 模式、`.pdf` URL 与同源重定向 `authCookies` 路径重算能力，统一 `web_access` HTTP 抓取走原生通道；用 Node 原生 `net.BlockList` 替换手写 IPv4/IPv6 CIDR 掩码逻辑。
- 通过 `metis_native.node` 新增 N-API `condenseWriteBlob` 导出以移除 4 MiB TS 绕过路径，并在归档导入时跳过未用预览计算；完成跨模块重复代码清理。

## 1.1.1

### Pi 1.10.0 升级与补丁精简整合

- 唯一基线升级至 Pi 1.10.0（要求 Node.js 22.19.0 或更新版本）。退役零引用的 `read` 分页补丁，并将原 36 个有效 SDK 补丁按领域整合为 8 个连续编号的 [SDK 补丁](sdk-patches/pi-1.11.0/README.md)（`0000`–`0007`）。
- MCP 扩展接入 Pi 1.10.0 原生 `registerPendingNamespace` 协议：延迟连接或刷新中的 MCP 服务自动向 Codemode 注册 pending 命名空间并精准传播连接/鉴权失败原因，避免并发刷新提前打断在途脚本调用。
- 模型目录同步补齐 `gpt-6.3-astra`（含 `272k` 分档计费与 `128k` 输出上限），`/context` 提示词分段新增 `<model>` 归属统计；原生 Rust TUI（`metis`）与子代理工作进程同步对齐 Pi 1.10.0。

## 1.1.0

### Pi 1.9.0 升级与交互对齐

- 仅支持 Pi 1.9.0，要求 Node.js 22.19.0 或更新版本。随包更新至 36 个 SDK 补丁（`sdk-patches/pi-1.9.0/README.md`，原 `0008`/`0017` 因上游原生提供 `getAllTools().outputSchema` 与脚本内 `api(...)` 而退役）。
- `tool_search`、Codemode 观察器与 MCP 适配对齐 Pi 1.9.0（脚本外 model-only `tool_search`、脚本内原生 `api()`、MCP `isMcpInputSchemaDeclarable` / `mcpServerSummary` / `getScriptReach`）。
- 原生 Rust TUI（`metis`）与无头宿主同步支持 Pi 1.9.0 模型 `label`/`rank`、OAuth `loginLabel`/`signedInLabel`、`/login` 冷加载目录以及损坏 `keybindings.json` 的启动告警。

### 原生 Rust SQLite 会话存储引擎与双格式支持

- 新增独立 Rust SQLite 会话存储引擎（`native/storage/crates/metis-session-store`，经 `metis_native.node` 与 SDK 补丁 `0045` 接入 `SessionEntryStore` / `SessionManager`），支持在 `metis-pi.toml` `[sessionStorage]` 下灰度切换 `.db` / `.jsonl` 后端并双格式透明发现与读取。
- 将 SQLite `PASSIVE`/`TRUNCATE` checkpoint 移出写入热路径，支持压缩后异步冷区 Zstd 合块压缩与二进制资产外置去 base64 落盘，并通过紧凑 `meta_extra` 列消除冷打开时的 payload 解码开销。

### Rust TUI（`metis`）与无头宿主稳定性加固

- 针对 `metis`、`metis-tui-host`、SQLite 存储、扩展桥接与启动器完成多轮深度审计与修复，解决多处并发竞态、panic、死锁、资源/桥接泄漏与非 CLI 会话切换/重载的清理缺口。
- 严格保持 `metis` 无头宿主零 `@earendil-works/pi-tui` 加载，同时继续保留传统 `pi` 前端与双模式共存。

### 平台原生包拆分、架构模块化与维护

- 将 Linux x64 / Windows x64 预编译原生二进制拆分至独立平台可选包（`@rycen7822/metis-native-linux-x64`、`@rycen7822/metis-native-win32-x64`），停止在仓库内跟踪构建生成的 JS `dist` 产物并改由 `prepack`、CI 与发版流水线按需生成。
- 抽出 `native/core`（统一跨平台系统原语与 Win32 重叠命名管道 IPC）与 `native/storage` 模块层级，全面重构并精简 Rust、TypeScript、Python 与构建脚本中的重复实现；同步优化双平台 CI 缓存与构建流水线。
- 补充 [README](README.md) / [中文 README](README.zh-CN.md) 原生 Rust TUI 使用指引与系统架构图。

## 1.0.0

### Pi 1.8.0 与 SDK 补丁

- 仅支持 Pi 1.8.0，要求 Node.js 22.19.0 或更新版本。随包提供 37 个 SDK 补丁（`sdk-patches/pi-1.8.0/README.md`），覆盖独立无头构建、二进制会话索引、热尾存储、模型目录按需加载与已归档工具正文释放。
- 受管安装和 `pi update --extensions` 会在 `pi` 同目录自动注册 `metis` 命令（Linux x64 与 Windows x64），整体切换到新发行目录并保留上一版供回滚。更新后须完全退出并重启运行中的 Pi、`metis` 和原生服务进程，因为 `/reload` 不会替换运行中的 SDK 与可执行文件。

### 原生 Rust TUI（`metis`）与无头宿主

- 随包新增 Linux x64 与 Windows x64 预编译终端客户端 `metis`（Windows 为 `metis.exe`），与传统 `pi` 前端并存。它连接无头 Node 宿主且不加载 `@earendil-works/pi-tui`，运行 `metis --version` 可同时查看 Metis 与 Pi 版本，其他平台继续使用传统 `pi` 前端。
- 打开大历史会话时先由本地 Rust 绘制界面，再在后台拉起 Node 宿主。首次打开缺少 `.v1.idx` 二进制索引的大历史时，先在本地后台建完索引再自动拉起宿主。
- `metis -r` 先由本地 Rust 直接列出项目会话，在用户浏览列表期间于后台预热 Node 宿主。
- `/hibernate` 可关闭后台 Node 宿主同时保留当前终端界面，下一次发送消息时自动恢复宿主连接。大历史冷打开、Pi 启动元数据记录与热尾会话下的 `/session` 统计不再解码整份历史正文。
- 输入区支持鼠标和键盘选区、复制与范围删除，以及斜杠命令与参数补全、Pi `keybindings.json` 和扩展快捷键。默认保留终端硬件光标，并将输入法光标定位与渲染光标分开处理。
- 对话区与状态栏对齐传统 `pi` 前端行为。思考块保留实时计时、自动折叠和左右键切换。压缩期间显示带计时与 `Esc` 取消的单行进度。Condense 状态收进页脚折叠三角，复制渲染后的 GFM 表格时还原为标准 Markdown 表格。

### 新增扩展与原生面板

- 新增自定义提供商工作台 `/providers`（配置段 `[customProviders]`），支持管理自定义 LLM 提供商、探测网关端点并从 `models.dev` 同步模型元数据。在 `metis` 中打开双栏面板，在传统 `pi` 前端输出当前配置摘要。
- 使用 `/usage`（配置段 `[usage]`）可增量扫描会话用量、统计费用分布并导出结果。在 `metis` 中显示点阵图表面板，在传统 `pi` 前端输出文本摘要。
- 运行 `/context`（配置段 `[contextView]`）可只读检查最近一次请求的 13 类 token 占比、网格分布和扩展注入来源，支持 `/context usage` 与 `/context injections`。在 `metis` 中显示双标签面板，在传统 `pi` 前端输出文本摘要。
- 新增默认关闭的本地文本压缩扩展（`extensions/context-compaction.ts`），在全局 `metis-pi.toml` 中开启 `[ContextCompaction].enabled` 后，为 OpenAI 与 Codex 远端压缩之外的路由提供结构化交接摘要。
- 压缩流程在全局压缩边界保留近期活跃工具定义，不限于本地文本压缩模式。

### Goal v2

- 重构 `/goal`，支持在目标正文中使用内联 `GoalContract` 字段或通过 `/goal draft` 起草契约，并新增只读监督 Judge（`/goal judge`，使用读搜工具独立复核每轮结果）、工具循环防打转护栏与等待屏障（`/goal unwait` 解除等待并立即续跑）。
- 用户可通过 `/goal gate add [--every-turn]`、`list`、`remove` 和 `clear` 管理 shell 质量门槛，默认在完成候选时执行，加 `--every-turn` 后每轮执行，模型无法修改或绕过。
- 新增由 Goal 托管的 `update_plan` 工具。该工具仅在目标处于 `active` 状态时对模型可见，目标暂停或结束后隐藏并归档计划。见 [长任务目标](docs/features/goal.md)。

### 原生服务与本地检索

- 以下六个随包原生进程统一采用 `metis_` 前缀，均同时提供 Linux x64 与 Windows x64 预编译二进制。会话独占的 `metis_condense` 持有归档索引，同用户共享的 `metis_serve_ipc` 处理 token 计数、diff 和归档读写，`metis_search_daemon` 在进程外运行路径与文本检索。`metis_web_worker` 负责网页与本地 PDF 提取，`metis_exec_bridge` 托管 PTY 执行，`metis_subagent_bridge` 负责子代理桥接与进程看管。见 [原生进程](docs/diagnostics.md#原生进程)。
- 新增 Node-API v8 原生插件 `metis_native.node`（Linux x64 与 Windows x64），加速 Bash 解析、BPE 分词、文件 diff 和 JSON 字节长度计算，其他平台自动回退现有实现。
- Linux x64 语义检索服务 `metis_semantic` 用 Blink-Code-16M INT8 替换旧代码模型并引入 Guarded A 重排，改用列式索引和常驻句柄缓存。安装或更新时自动准备 CPU 运行包并回收退役版本，首次查询按需构建索引，既有 Bekko 文本资产保持兼容。见 [本地搜索](docs/features/neural-search.md)。

### Condense、Session Recall 与运行表现

- Condense 将归档写入、哈希、索引和分页读取移入 `metis_condense`，启动时直接从 `.v1.idx` 二进制索引建表。TypeScript 侧改用热尾采集与 rollup 计数，归档查询改用流水线 IPC，并释放宿主内存中已归档的工具正文。
- 未打开 `/context` 时延迟物化完整上下文快照，仅在执行 `/context` 查看时按需生成。请求字节统计避免大字符串序列化，降低长会话内存占用。仓库新增可复现的 Condense 基准套件 `benchmarks/condense/`。
- Session Recall 改为采样前缀恢复、跳过不可见历史记录，并对包含图片的工具结果做有界读取。
- Session Recall 增强检索随包内置 `fleet-reranker-19m` 与原生三档 CPU 推理引擎 `fleet_engine`（零 Python / 零 OpenVINO，Arrow Lake `AVX-VNNI-INT8`+`AVX-NE-CONVERT` / 通用 `AVX2+FMA+F16C` / 标量回退），复用 Semantic Search 共享 `Blink-code-16M` 取代 Potion，统一 `metis-embedding-common` 零拷贝 `mmap` WordPiece 快路径与 `AVX2+F16C+FMA` 向量扫描并支持并发预热与单遍 FTS5 BM25 扫描；融合策略调优为 `25/50/25`、取消 `prefix=5` 锁定并在超 512 token 回退路径启用 `40/40/20` 三路融合，五套官方基准（8,096 题 / 8,019 计分题）Macro 达 `61.20%`（超过 `0.6B` Teacher `59.54%`）。
- 输出速度统计恢复生成过程中的 `gen≈(live)` 实时更新（覆盖跨轮次和工具参数增量期间），完成后仍展示校准速度。
- 可选 MCP 适配器增加无状态协议支持。

### 并发修复与稳定性

- 在 `test/formal/condense/` 下新增 11 个 TLA+ 形式化模型，覆盖二进制索引、TUI 控制面与工具状态对齐、Exec、Codemode、MCP、子代理、Web Access、Goal、BTW、压缩与 `/context`、服务 IPC 及 LSP，并修复模型检出的并发竞态。
- 修复 Windows 下 `metis_subagent_bridge` 的作业管理与 IPC 故障，以及 `metis_web_worker` 并发读取命名管道时的阻塞问题。
- 修复 Web Access 在代理重定向与 PDF 或图片抓取时的重复拉取问题。

### 打包与维护

- 扩展与 Web Access 产物通过懒加载拆分为粗粒度分包，减少启动阶段模块加载。
- 清理全仓死代码、未用依赖、已废弃内部开关与重复逻辑。`npm run lint:repo` 自动校验零软链接、代码行宽、文档相对链接与 `docs/architecture.md` 路径。

## 0.25.0

- 仅支持 Pi 1.7.0，随包提供 33 个 SDK 补丁。受管安装保留上一版供回滚；更新后须完全退出并重启 Pi。
- 修复 `/goal resume` 在普通请求、手动压缩或分支切换期间丢失续跑的问题。续跑使用最新目标状态，排队的用户请求优先，成功切换分支不会带走原目标。
- 子代理停止或崩溃后自动回收失效的工作区写锁，避免旧进程占用记录挡住后续任务。
- Condense 将共享 chain 的改写带入紧接着的模型请求，并用 TLA+ 覆盖相关时序；大型归档分页按需读取，减少索引和历史读取开销。
- 清理冗余注释并扩大注释 lint 覆盖范围；实时缓存提示不再扫描完整会话历史。

## 0.24.0

- 仅支持 Pi 1.6.1。随包提供 32 个 SDK 补丁，受管安装整体切换并保留上一版以便回滚。Windows 安装标记支持 UTF-8 BOM；从 WSL 或其他非 Windows 平台运行时，不更新或清理 Windows 发行目录。
- 降低长会话启动、恢复和压缩开销：按需读取边界上下文和检查点，`/tree` 全文搜索不再挤出常用正文缓存，Bash 回放保留完整输出保存失败的原因。
- Session Recall 新增随包本地 worker、SQLite 索引和可选的混合/增强检索，并改进中文选窗与模型输入预算。默认字面检索不变；增强模式需要另行配置本地模型和 CUDA。
- Condense 后台执行自动摘要，按费用评估可合并的后续 chain；改写保留跨重载的收益状态，并在发布后及时刷新上下文用量。
- Codemode 历史可预览已保存的文件改动；修正全屏滚动条、输入框词选区删除和斜杠命令参数提示。一次性 Goal 编辑可在 `/goal agent-edit` 中附带要求。
- Web Access 新增 DeepSeek 搜索选项，并延迟加载可选的提取和 Curator 代码。CI 将经过验证的问卷测试交给 Bun，其余仍由 Vitest 运行。

## 0.23.0

- 降低长会话恢复、切换和压缩的内存与重复读取开销。模型请求只加载必要的历史正文；恢复选择器按查询读取单个会话，保留全文匹配。长回复流式输出复用稳定的 Markdown 行，保持渲染、搜索和原始历史语义。
- Condense 按批次和闭合 chain 评估缓存重建与摘要成本，以正常主请求的用量校正估算；默认保护最近 32,768 个估算 token 和 4 轮有效工具工作，达到 Pi 有效自动压缩线的 90% 时让位，保留归档原文与分页回读。
- Goal 普通续跑使用简短提醒，在首次、定期及关键边界恢复完整审核清单；新增默认关闭的 `/cache-prefix` 请求前缀诊断，不输出会话正文或凭据。
- ChatGPT OAuth 支持按账号同步 OpenAI 模型目录，`pi update --models` 可强制刷新；正常 token 刷新保留同一登录的缓存。大窗口可单独限制 Pi 自动压缩线，不改变模型窗口或手动压缩。
- 统一直接调用与 Codemode 的 `tool_search`：精确 `describe` 返回签名并在适用时激活，网关可用时收起重复的原生查询助手。Codemode 增加有界并发与结果背压，`read` 支持结构化分页；修复 OpenAI 严格模式拒绝子代理 ID schema 的问题。
- BTW 新建或重载会话默认只读，支持点击权限标记或 Alt+P 手动授予写入；撤销时终止正在运行的旁路请求，主会话权限不变。BTW 复用主页面的原生渲染器与 Metis 消息/工具展示，保留独立状态和历史。
- 仍只支持 Pi 1.5.2；受管布局随包安装 28 个 SDK 补丁的完整快照，仅保留上一版 Metis 回滚快照，不清理官方 Pi 或个人数据。更新后需完全退出并重启 Pi。

## 0.22.0

- 仅支持 Pi 1.5.2：依赖、原生子代理门禁、CI 和 SDK 发行物保持同版，不保留旧版、预发布版或未来版本的强行兼容。
- 普通安装或更新自动交付八个 SDK 补丁，四包、CLI 和 codemode 文档作为完整快照原子切换；保留旧发行与用户数据。包含可见行复用、按需历史正文、树预览、扫描热缓存及显示标题接口；重启 Pi 后生效。
- 工具发现统一为 `tool_search`：直接、codemode 和内部调用共享实现；已加载工具可重复检索，参数按需读取当前定义，目录变化合并通知。网关可调用时收起原生 `searchTools()`，无网关时保留原生能力；发现不授予执行权限。
- OAuth 正常刷新保留原生登录归属，避免远端压缩误判认证变化；重新登录、外部 token 替换、账户及路由隔离仍受保护。MCP 刷新与文档登录沿用同一身份，保留旋转锁和授权隔离。
- 新增自有路径、内容和 CPU 语义检索，普通安装自动准备运行资源，更新复用既有模型；此应用版本沿用独立发布的 semantic CPU 资产，不重新发布模型或宣称完成新的数值质量认证。
- codemode 脚本和真实子调用支持流式、独立展开及发现结果摘要，保留历史失败状态、原始结果与回放；改进流式思考、工具参数刷新、输出速度及选区复制的显示一致性。
- 问卷支持默认阻塞和十分钟限时跳过；子代理技能统一到顶层 `skills`。取消回归改用确定性握手，PTY 区分预期内置替换与真实加载错误，保留只读权限及失败恢复保护。

## 0.21.0

- 完成全仓清理：删除失去用途的执行/原生封装及嵌套发布链，复用输出提取、provider 格式化与会话查询，合并重复测试；保留公开接口、持久化历史、失败恢复和安全保护。PR #7 净减少 7,878 行，其中手写代码净减少 1,958 行。
- 切换模型时保留压缩检查点，不再因为模型或路由变化展开整段原文；仍无法安全验证时保留历史并给出诊断。
- 扩大 footer 三角形的点击区域；后续模型请求期间保留上次完成的输出速度；将任务结束后重复的 prune 跳过通知汇总为有限条目。
- 优化 CI：避免已由 PR 覆盖的重复分支构建，并减少重复验证工作。

- 最低支持版本提升至 Pi 1.3.0，统一依赖、子代理 SDK 门禁与 CI；透传 inline API key 的模型解析标志，复用原生 read 行号格式化。删除旧宿主错误弹栈的问卷补偿，保留并发、焦点和取消保护。
- Web Access 摘要多路由匹配改为提示歧义并要求明确选择；复用全局 TOML 的 `[webAccess].summaryModel`，curator 保留可用模型列表，自动摘要不再默选路由或以其他模型掩盖歧义。

- 修正输出速度统计：改为完整 assistant 输出 / SDK 响应耗时，显示 `avg … tok/s` 并明确包含等待与推理；移除可见 delta/回调计时、实时估值和 300 ms 回退切换，生成中保留上次完成样本，无有效完成样本时隐藏，切换模型/上下文不沿用旧速度。主模型累计 I/O、cache 和本轮摘要排除工具自报的模型用量，与历史重建一致。

- 全屏新增可点击置顶输入条：原 prompt 完全滚出上方后显示当前阅读轮次的单行摘要，点击可跨历史窗口跳回原位置；保留主题、Markdown 脱敏、选区与正文复制。

- 内置维护 rpiv-ask-user-question 2.13.8 的问卷源码、语言资源与测试；ask_user_question 改为 deferred 按需发现，无 UI 时隐藏，不再逐轮自动激活。配置归全局 TOML 的 askUserQuestion，保留问卷/RPC/预览/备注与返回格式，补齐执行取消清理；旧同名插件加载时提示并保留原所有权。
- 精简问卷状态与视图装配：答案和自动跳转由 reducer 统一处理，移除组件注册表、单选转发层和无用 workflow helper。修复折叠输入误改草稿、外部编辑器取消清理与迟到结果、RPC fallback 提前释放、长输入光标及窄屏预览越界；配置故障恢复后可再次提示。

- codemode 支持按真实子调用独立展开：工具/命令区域、JS 源码、Script output 与较早调用列表分别切换，点击正文不再展开整组；流式更新保留局部选择及已打开的旧调用。保留全局展开快捷键、普通工具 renderer、选择复制、滚轮/链接与第三方鼠标处理，不改变执行或模型上下文。

- 修复远端检查点验证与恢复：认证暂时失败或身份连续性无法确认时保留检查点并取消当前请求，显示验证原因；目录重建保持 OAuth 刷新追踪，按原模型/路由/账号迁移旧绑定，历史竞态后的重试不再强制展开原文。恢复容量在 Condense 投影后检查，手动重建补齐有效摘要并按压缩输入窗口限制；目录仅重建 provider 包装对象时保留已返回的有效压缩结果。

- 将 npm FFF 的 `ffgrep` / `fffind` 接入 read 的探索显示（Search/Find），覆盖直接与 codemode 嵌套调用，保留展开、错误和独立 renderer overlay；统一探索名称分类。原生 bash 和 exec_command 的只读 ast-grep/rg 显示 Search、fd 显示 Find、bat/batcat 等已识别文件读取显示 Read；改写、fd exec、重定向和混合执行保留 Ran，保留 shell 输出预览与展开的原命令。

## 0.20.0

- 整理 LSP 协议与执行责任：发布诊断状态/定时器独立于 JSON-RPC 请求，统一文档清理和客户端命令/工作区来源，简化单文件适配器选择。正确区分 CodeAction 与旧式 Command，不解析/应用禁用动作或执行服务器命令，保留有效解析错误和取消/进程退出保证。

- 内置维护 `@narumitw/pi-lsp` 0.49.9 源码及 MIT 许可，以 `extensions/lsp.ts` 直接加载；诊断/修复合并为一个 direct `lsp` 工具（`action: diagnostics/fix`），精简声明并保留扁平参数、默认预览、服务器路由和会话清理。`/lsp` 保留，不注册 `lsp_diagnostics` / `lsp_fix` 别名；激活前需停用独立 npm 包，参数级权限策略才能区分只读和写入。

- LSP 配置归入唯一全局 TOML 的 `[lsp]`：默认 timeout 20000ms，省略 servers 使用内置 catalog，显式空 map 关闭路由，自定义 map 完整替换默认服务器。全局/项目 LSP JSON 不再读取，没有旧 JSON 兼容桥或专项初始化迁移；其他机器须手动复制原值，保留 argv/env/initialization/skip 与诊断等待选项。

- 将三个 Goal 工具聚合为 `goal`（`action: get/create/update`），精简重复描述；保留显式创建/预算授权、完成与阻塞审计、计账和 session 恢复，`/goal` 命令不变。续跑提示与调用方同步迁移，OCC 不将 `goal get` 计为工作。

- 移除 Metis `view_image`、原图/detail 请求覆盖、文本模型图片描述回退及图片专用 Rust helper；图片统一使用 Pi 原生 `read` 与 codemode `image()`。PTY、后台 shell 和通用图片显示保持不变；已有个人配置、会话和 blobs 不自动删除。

- Hide codemode scripts until expansion and reuse ordinary rendering for nested tools; preserve script output and fall back to summaries when session-local results are unavailable.
- Deliver subagent attention at completed thinking/commentary stream boundaries on Pi 1.0/1.1 by claiming the existing receipt and yielding only the current provider request; show question arrivals immediately, preserve user cancellation/provider errors, and never preempt or replay already-emitted tools.
- Park verified zero-work subagent daemons after a five-second grace and wake durable sessions on demand; keep passive watches quiet, preserve unread results and authenticated reconnect ownership, and pause failed automatic synchronization after one warning without hiding explicit errors.
- Preserve Pi 1.1 independent builtin tool-renderer overlays by proving call/result/shell ownership against the session's registered definition before display takeover; retain guarded lookup restoration and native fallback.
- Keep managed child explicit tool allowlists strict for MCP tools and resources on Pi 1.0/1.1, preserve explicit exclusions and MCP opt-ins, and reject ambiguous ordinary wildcard allowlists before service startup.
- Verify source, SDK contracts, and terminal journeys against both Pi 1.0.0 and 1.1.0 in CI.
- Delegate thought-label colors and UI signatures to Pi's public theme/types, preserving plain no-color labels; consolidate display patch leases into one ownership table.

- 补齐统一配置审计的遗漏：子代理后端容量/超时、profiles 和继承参数改读全局 `[subagents]`，包内 TOML 同时提供 Python/TS 默认值；native 启用开关可配置，state-home 不再选择另一份偏好文件。旧 conversion tools/ui、subagents 可映射并发上限及 backend TOML 可显式迁移；`/metis-config migrate` 先备份再补齐既有 TOML，保留个性化值并报告旧 provider 的不支持字段。更新后端须安全 drain/stop，不中断后台任务。

- 全局 TOML 模板改为功能分区、选项就近说明与独立高级预算，提供枚举/单位/特殊值和默认注释的示例；初始化及命令保存回填同一套说明，配置键和默认值保持不变。

- metis 自有偏好集中到全局 `metis-pi.toml`，包内默认模板作为唯一默认值来源，并提供同目录 `metis-pi-config.md` 参数说明；`/metis-config init` 导入旧全局 JSON，保留原文件且不覆盖已有 TOML。取消 metis 项目覆盖和显示层单独目录，Pi 自有配置/服务器/凭据保持原位；原有命令只写 TOML。condense 净收益、完整输出上限、软目标公式、压力 ceiling/增长余量及 OCC 文本目标现可配置。

- condense 自动付费摘要实际应用 70% 压力准入、300K ceiling 和可解析原生容量线前的 16K 增长余量；字符保护默认 5000。完整渲染摘要须满足至少 2048 / 40% 的本地 o200k 净收益和 6144 proxy 上限，包含占位符与恢复引用；预算不足保留 pending，frontier 不跨缺口。自动链整理不二次付费融合，手动融合相对机械拼接另行验预算；已报告的拒绝响应用量照常计入。OCC 请求 16K 文本软目标，Pi 普通原生路径及既有硬 cap 保持不变；proxy 不换算成 provider `maxTokens` 或账单保证。

- 新增默认关闭的 MCP 会话模块：沿用 Pi 1.0.0 的配置、CLI/OAuth 和协议包，独立注册工具供原生 codemode/延迟发现/直接暴露使用；增加身份绑定目录缓存、按需连接、空闲回收与普通资源回读，过滤 MCP Apps UI。切换与回滚见配置参考；最低 Pi 版本提高至 1.0.0。

- 移除 todo 工具、任务面板、`/todos`、`/todos-doctor` 及项目任务存储实现；清理专属测试和使用文档。已有用户数据不自动删除。

- Codex 实现迁入 `src/codex`，入口统一为 `src/codex/extension.ts`；第三方资源、Rust 源码和执行文件分别归入根 `vendor`、`native`、`assets/native-tools`。移除内层 manifest 和旧转导出，版本与更新提示统一到 metis-pi。旧入口过滤规则和外部导入需更新；用户配置与 host 缓存不变。

- Code Mode 安装与 Notebook 共用带 owner 的目录 lease，失败和超时时仅释放自身锁；历史消息重建与 condense 归档批次各统一一处实现，原生 write 前镜像按 Pi 路径规则解析。

- dynamic-agents 每次新 run 重新读取原生全局指令，支持全局/策略 Markdown 修改后免 reload 生效，并处理全局候选文件新增、删除及优先级变化；同一 run 内保持快照不变。

- 新增 dynamic-agents：外置 JSON 按 provider/模型正选、反选及跨 provider 模型简称匹配全局指令；下一次 agent run 生效，只替换请求上下文，保留源文件与历史记录；支持状态查询、回退和 Codex 预热协调。

- condense 统一摘要输入预算，保留关键首尾并约束大型参数；增加完整参数/历史 entry 分页回读、成功大写入组的确定性精简，以及完整投影净缩减检查。OCC 新保护结构展平并保留历史引用，收紧工作资格，补充拒绝原因；维持现有请求额度，并修复容量估算错误扣除保留的 system/工具定义开销。

- 主动 OCC 执行时显示独立的 `OCC: compacting…` 状态栏标识，结束后保留最近一次结果，并在 reload 后恢复；新增默认开启的 `showOccStatusLine` 开关，可通过 `/pruner settings` 即时切换。

- OCC 增加接近 auto-compact 阈值时的缓冲与滞回、压缩后整体容量余量检查；等待期间保留原文归档和 goal 正常续跑，关闭 auto-compact 时不让位。

- 修复容量压缩取消/早期失败后 OCC 立即重启，以及 condense 发布后旧 usage 引发紧接的阈值摘要；保留新用量高占用与真实 overflow 的容量救援。

- Action Fusion 使用统一扩展开关：排除 `extensions/action-fusion.ts` 同时关闭原生 edit/write、转换层 apply_patch 和 Code/Notebook 融合入口，保留普通工具；修正文档中的包内过滤路径。

- 增加可选受控 OCC：共享局部/全局缓冲与保持、目标和证据原文保护、有效投影校验及 goal 安全续跑；增加证据目录。修复失败状态丢失、分页读取被替换和输出去重混淆执行元数据。

- 固定完整的 Pi 开发类型依赖并提交去重后的 npm 锁文件；CI 与开发验证改用 `npm ci`，避免浮动 peer 版本及重复 TUI 实例导致构建和宿主检查失败。

- 增加 Action Fusion：Pi 原生 edit/write、普通 apply_patch 的可选 `then_run`，以及 Code/Notebook 的 `apply_patch_then_run`。保留修改与命令独立状态、命令前 diff、取消/超时及完整日志；嵌套回执独立于显示 trace 持久化，可由 condense 索引和分页恢复。

- condense 在最终回复边界先精简成功 build/test 输出，再按现有 `minBatchChars` 判断模型调用；程序保留恢复引用，停止自动二次链摘要。Codex 大输出在显示截断前写入会话归档，导入原生 bash 完整日志；预热共用压缩投影，goal 动态计数移出系统前缀。

- 内置 pi-condense 2.11.0，沿用现有 `contextPrune`、`/pruner`、归档兼容性；已有外部恢复工具时跳过内置实例并提示迁移。`context_tree_query` 增加 UTF-8 分页、总返回预算和显式归档缺失错误；摘要用量单列展示，不重复计入 footer 的标准会话 usage。

- 修复细竖线假光标遮住光标下方字符：改用终端真实竖线光标，去掉宿主字符上的反色但不替换字符；保留输入法定位、宽字符占位及草稿内容，卸载时恢复终端光标形状。
- 将模型 id、推理深度、provider 与上下文占用从输入框下沿的 metadata widget 移至 footer，与路径、会话 I/O、cache 按顺序排布；窄屏按字段换行，不再使用同底色 widget。
- 移除右侧 footer 的重复 Codex 额度及其独立 app-server 查询、轮询、配置和诊断入口；不再在非 Codex 模型下显示历史额度，左侧 Codex adapter 自带状态行不受影响。
- 后台 shell 面板支持左键单击展开、再次单击折叠（fullscreen 模式），与 `alt+w` 共用折叠状态；保留原有会话切换/关闭快捷键，拖动、滚轮和其他鼠标键不触发折叠。
- 内置 `exec_command` 的普通命令预览复用原生 `bash` 的宽度感知组件和 Codex 语法高亮：先换行再按屏幕行折叠，不再把单行 `&&` / `;` 命令链截成 100 字符。折叠/展开、窗口缩放与多行 heredoc 共用同一布局；探索分组、后台会话、退出状态及第三方工具不变。

- 修复原生 `edit` 多处修改时混合位数行号错位：正确解析 Pi 补空格的行号栏，保留正文缩进、开头数字及空行；真实宿主测试覆盖同一 diff 中一至四位行号。

- 修复正常 Git 安装（无本地 Pi peer 依赖）时，Pi 的独立扩展模块上下文各持一份 `apply_patch` 状态，导致 diff 回退为旧样式的问题。执行快照和 compact 控制器按实际模块 URL 共享，保留会话清理和不同安装目录隔离。

- TUI 运行期间精确过滤 pi-web-access 的已知动态工具兼容性回退警告，防止子代理加载扩展时污染输入框；保留其他警告、错误及正常通知，退出时恢复。
- 内置 `apply_patch` 的默认折叠预览与展开 diff 均接入与 `edit` 相同的 Codex 整行底色、行号和换行布局，修复仅展开生效的遗漏；折叠预算按换行后的屏幕行跨文件计算，三位及以上行号正确参与宽度计算。复用转换层唯一的执行前快照与摘要偏好，保留失败诊断和第三方工具所有权。
- footer 的 `+A -D` 改为当前工作树相对 HEAD 的未提交改动：暂存 + 未暂存从工作树侧计一次，另计未跟踪非忽略文本文件；启动时已存在的 WIP 立即显示，commit/撤销后数字随之下降，反复刷新不再累积。删除了旧的会话累计 churn、内容 blob 私有对象库、commit 折算与 observed 快照等机制；无 HEAD 仓库改与空树比较，已暂存新文件不再遗漏。
- 适配 Pi 0.87.0：开发依赖、CI 与真实宿主检查目标更新；运行期不静态导入 0.87 专有 API，旧宿主请求前缀与旧会话行为保留。
- vendored Codex 在重建压缩输入和回放片段前应用 `context_edit` 投影，并由同一 `inspectCheckpointWindow` 判定 checkpoint 边界与窗口可复用性：已吸收的编辑保持可复用，后续改写 kept 内容的编辑不会被旧窗口复活（普通回放显式失败、再次压缩从编辑后上下文重建）。无法解析的 `firstKeptEntryId`（字段缺失、显式 `undefined`、未知/后置 id）不再退化为空保留窗口：在任何摘要请求前就明确取消，native 与 portable 请求均不会发出；只有 0.87 的 checkpoint 自身 id 与 0.86 的 `null` 视为零保留。
- 外部 `agent-stuff` `/btw` 的 0.87 种子历史补丁保存在 `.work/pi087/btw-fix`（不属于本包发布内容，未改动已安装缓存）。
- vendor 维护脚本修正文件条目复制、从仓库根重放补丁并保留原生工具可执行位，`vendor:sync` 可在 pristine 3.0.34 上完整重放。
- 显示消息保留稳定身份，删除结束时的别名、状态复制和重复内容解析；goal 的状态、计时与用量交由独立核心管理，宿主入口负责 I/O。
- 自有/vendor 配置校验、15 个设置开关、todo 参数/更新状态与 Responses transcript 准备收拢为各自的单一契约；Notebook 捕获和载荷校验共用实现，清单与事务边界保留。
- DIM/背景共用 SGR 参数解析，修复 RGB/indexed/colon 颜色之后的复位遗漏和同一序列内的复位顺序；shell 物理行截断去掉冗余计数循环。
- 修正无效 `thinking.completed` 的回退提示；合并重复文档、删除已完成计划与独立审查报告，修正旧宿主/测试路径及失效的兼容性说明。

## 0.19.6

- 适配 Pi 0.86.1：Codex provider 同时接受旧式 Context 与 transcript；skill 标签适配 MouseRegion 嵌套；开发依赖与 marked 对齐宿主。
- 工具放置统一决策：删除/同名重声明使用完整当前工具表，纯新增保持就地锚点，新旧路径不重复声明或复活删除项。
- 压缩/回放共享模型能力和放置决策，切片保留中途 system 更新，tool-search ID 跨切片稳定；重建压缩请求同步顶层 tools。canonical 请求保留自身基线。
- 真实 provider 请求的协议、回放与最终压缩请求回归覆盖上述行为。维护说明见 [执行模块来源](docs/provenance/execution/README.md)。

## 0.19.0–0.19.5

| 版本 | 改动 |
| --- | --- |
| 0.19.5 | todo 对外编号改为层级路径，新列表从 `#1` 开始，内部身份与显示编号分离。 |
| 0.19.4 | 修正完成任务的 turn 信号，已完成列表后添加任务默认开启新列表。 |
| 0.19.3 | footer 改动统计改为会话观察到的 churn，修复已有 WIP 内改动与撤销漏计。 |
| 0.19.2 | 多 skill 折叠标签显示全部名字。 |
| 0.19.1 | 重启时隐藏历史上已全部完成的 todo 面板。 |
| 0.19.0 | skill 条目支持点击展开/折叠，并保留修饰键选择行为。 |

## 更早版本

| 版本范围 | 主要演进 |
| --- | --- |
| 0.18.0–0.18.3 | 完善多 skill 菜单触发、删除占位提示、将多个 skill 合并折叠。 |
| 0.17.x | vendored Codex 转换层、多 skill 输入，以及 todo 面板交互调整。 |
| 0.16.0 | 独立 codex-todo 子插件和多入口布局。 |
| 0.12.0–0.15.x | 思考窥视窗、字形呈现、布局和输出显示改进。 |
| 0.10.0–0.11.0 | 持久 goal 与状态刷新。 |
| 0.9.x | 精确选区复制、有界历史窗口、性能和宿主显示修复。 |
| 0.8.x | 独立主界面 chrome、真实宿主指标与结束摘要。 |
| 0.1.0–0.7.0 | 从工具重注册迁移到有守卫的显示适配层；早期 Zentui 协同方案后被替代。 |
