# Pi 1.9.0 SDK 补丁

唯一基线：[Pi v1.9.0](https://github.com/earendil-works/pi/tree/v1.9.0)，提交
`1a6ac0bd5f435e21e35f1f9314ac24765664820d`。不支持旧版、预发布版或未来版本。
上游 MIT 许可见 [LICENSE.upstream](LICENSE.upstream)。补丁随 Metis 的完整预编译 SDK 交付。

## 作用与边界

| 编号 | 作用 |
| --- | --- |
| `0000` | 正式 CLI bundler 解析实体 workspace，保留包 exports/subpath 条件，不依赖软链接。 |
| `0001` | 只复用上一帧可见行的合成结果；直接绘制的全宽行不查缓存。组件 render、布局、滚动、选区和复制仍由 Pi 执行。 |
| `0003` | 常驻历史元数据，JSONL 正文按需读取；同步迁移统计、恢复、选择、压缩等消费者。四类通知读取 `getNotices()`。 |
| `0004` | 树浏览用元数据和有界预览；搜索复用热缓存，不准入冷正文，旧来源回退保留读。复制、分页和取消保持原生语义。 |
| `0006` | 原生认证层区分登录归属与正常 token 刷新；重新登录、登出及外部凭据替换不继承归属。 |
| `0007` | 摘要通过 `getDisplayHeader(message)` 返回标题/副行，技能通过 `getDisplayName(skillBlock)` 返回显示名；两状态共用原生渲染，正文和 transformer 不受装饰影响。 |
| `0009` | 公开聊天及离屏渲染接口，按视口变化重绘依赖组件；滚动条按布局列定位，仅在真实终端输出时解析。 |
| `0010` | 投影/分支按有界热正文窗口读取；原生压缩按有效投影准备，完整事件分支首次访问才加载。协作读取支持取消，预览拒绝混读改写后的来源。 |
| `0011` | CLI codemode 分离在途准入、FIFO 执行与结果消费背压；有界预览保留总数/失败/未结算状态，终态不再更新，迟到结果不序列化，并在短描述附精简边界摘要。 |
| `0012` | Read 的 `format: page` 返回原文、行游标与完整性状态；保留流式预算和默认输出，回归覆盖 SDK 工具入口。 |
| `0013` | `pi update --models` 按包过滤和项目授权加载 Metis 模型目录入口；注册不触发后台恢复，由 CLI 等待一次强制同步。 |
| `0014` | 允许扩展为当前会话的自动压缩线设置上限；Pi 和 Condense 读取同一有效预留量。 |
| `0015` | 存在其它聊天内容分隔时，重绘保留各条状态通知的原文；仍合并相邻状态通知。 |
| `0016` | Codemode 按分支元数据定位持久状态，只读取 `codemode-store` 正文；冷读不写入正文缓存。 |
| `0018` | 向显式订阅的扩展发布前台请求的最终载荷，在所有扩展变换之后、协议特定传输处理之前。后台预热和维护请求不发布。 |
| `0019` | 会话投影按需加载消息来源与编辑，无草稿的轮次边界延迟读分支；可判定用量时仅估算尾部，保留完整视图和路由来源。 |
| `0020` | Codemode 顶层工具说明不嵌安装路径；单次工具差异比较复用 JSON 规范化，不跨请求缓存。 |
| `0021` | Models.complete* 只保留终态，继续转发观察事件；公开流仍可在 result() 后按序消费。 |
| `0023` | 恢复与首屏复用已读正文，跳过无渲染器的普通 `custom` 条目；投影读完才准入缓存，压缩后回收旧解码正文。回归覆盖旧会话的缺字段元数据。 |
| `0024` | 缺失工具定义时为折叠行生成有界文本预览；展开仍显示完整参数和结果。 |
| `0026` | HTML 导出保留字面量替换，最后插入会话载荷，避免再扫描已编码的大正文；格式不变。 |
| `0027` | `/resume` 和 `--resume` 列表只保留预览；按查询逐个读取会话，允许取消，保留全文匹配和排序。 |
| `0028` | 连续流式更新中，仅当 assistant 正文和内置 Mermaid 转换状态都未变时复用行缓存；不改变第三方转换器。 |
| `0029` | 将 Responses 参数结束事件传给当前工具卡片；保留整条响应结束和工具执行的原有条件。 |
| `0033` | 实时 cache-miss 通知从尾部查看元数据，不复制整份历史；统计和历史通知仍用完整扫描。 |
| `0035` | 全屏历史转录卡片离屏脱水为 `{ entryId, cachedHeight }` 轻量占位，滚动回视口或搜索时按需经 `getEntryForScan` 懒水合；保留最新活跃尾部与原交互契约。 |
| `0036` | 向扩展暴露 `releaseArchivedToolResults`，允许 `condense` 释放宿主 `Agent.state.messages` 中已持久归档的原始 `toolResult` 正文，不修改磁盘 JSONL。 |
| `0037` | 抽出无 `pi-tui` 依赖的 `cli/runtime-bootstrap.ts` 与 `modes/native-host/index.ts`，支持启动前交互与 `prepareSessionRestore(false)`。 |
| `0038` | 向 `SessionManager` / `SessionEntryStore` 提供有界历史分页只读视图、冷记录字节切片读与持久写入后的权威 `onEntryAppended` 通知。 |
| `0039` | 支持 `ExtensionMode = "native-ui"`，提供零 `pi-tui` 顶层导入的 `./headless` 与 `./native-host` 出口，并按需延迟加载互动渲染器。 |
| `0040` | 缓存 `SessionManager` 活动分支元数据，`SessionEntryStore` 扁平化记录位置、复用带空闲关闭的只读 fd，并在 `native-ui` 下惰性提取树预览与按需使用旁路增量索引。 |
| `0041` | 新增纯 Node `MTSX` v1.1 二进制会话索引读取器与热尾窗口 `SessionEntryStore`；按 `SparseSlot`/rollup 零冷扫描支持统计、system/custom/thinking/model 恢复，保留完整历史重写与旁路写入保护。 |
| `0042` | 为 `ExtensionRunner` 引入 30-bit SMI 事件位图与零订阅短路、`fastCloneMessages`、`message_update` 同步快路径、`SessionManager` 2-slot 投影缓存与 `sanitizeSurrogates` `isWellFormed()` 快路径。 |
| `0043` | 构建零 `pi-tui` 独立 `dist/bundle/headless.js` 并启用 `enableCompileCache()`，支持共享 `jiti` `moduleCache`（随缓存清理）、`pi.extensionBundle` 实体安全加载及 `pi.host-modules.v1` 桥接。 |
| `0044` | 实现冷模型目录（`ensureBuiltinProvider`/`ensureAllBuiltinsLoaded`，按需预热已配置/凭据/环境变量提供商及 `google-ai-ultra`，消除 3x 顶层目录加载），并将 `undici`/`yaml`/`diff`/`semver`/内置扩展与 `@earendil-works/pi-mcp` 改为惰性加载。 |
| `0045` | 为 `SessionEntryStore` 与 `SessionManager` 接入原生 Rust SQLite 会话存储后端（`session-sqlite-store.ts`），支持 `metis-pi.toml` `[sessionStorage]` 灰度切换 `.db`/`.jsonl`、双格式透明发现/直读、热路径外 `PASSIVE`/`TRUNCATE` checkpoint 与 `compaction` 后异步冷区封块。 |
| `0046` | 支持 `metis-pi.toml` `[toolSummary]` 开关控制的 `bash`/`codemode` 顶层必填 `toolSummary` 参数，在 QuickJS `codemode` 沙箱提供 `toolSummary(label, fn)` 多阶段分组（含并发隔离代理 `s.*`）与 `CodemodeCallTracker`/嵌套调用 `groupId` 实时与落盘追踪。 |

按编号顺序应用现有补丁；被上游覆盖或退役的编号留空（Pi 1.9.0 原生提供 `getAllTools().outputSchema` 与 `api(...)` 脚本内发现，原 `0008`/`0017` 退役）。
保留上游的会话目录及 cwd 恢复规则、model/thinking 分离记录、树切换后的 thinking 恢复及 clamp 判断；
warming 继续委托 pi-ai 的决策与请求选项，保留 idle/streaming/off 设置、费用格式和连续预热合并展示；
树选择器保留 SearchLine、IME 光标与 label 输入焦点传播，不恢复旧算法来迁就补丁。

- 正文 LRU 按序列化 UTF-8 字节计 16 MiB；普通读取复用至多 1 MiB Buffer。
  超预算单条完整读取但不缓存；树消息预览至多 200 个 UTF-16 单元，与原生搜索前缀一致。
  这是缓存预算，不是进程总内存限制；调用方持有的完整正文仍占内存。
  投影窗口按有效条目的分支顺序选择；默认保留所有条目，可显式请求消息来源和编辑而不读取普通状态正文。
  异步读取独占 fd/Buffer，重写或切分支时按原选区读取当前投影。
  单条解码仍不可中断；调用方跨 await 发布前仍须校验正文，不能用 leaf ID 代替。
  手动/自动压缩共用有效投影准备，旧 `branchEntries` 首次读取仍返回同轮完整数组，不是近期窗口或元数据。
  全量恢复可用 `getBranchAsync` 协作读取，连续记录复用同轮 1 MiB 字节预读，不扩大正文 LRU。
  来源失效或完整事件读取失败不得静默继续摘要。预览的冷正文仍依赖原文件，已捕获缓存保持旧值，不是长期脱离来源的完整副本。
- JSONL 扫描器按 1 MiB 块和 UTF-8 字节偏移逐个记录解码：单条大行按已读片段线性追加，
  不整段重扫，也不复制上游旧的字符串 `pending` 实现。压缩后的大尾部按迭代循环追加，
  不使用 `push(...path.slice(...))`；200k 条记录的顺序、保留条目和压缩摘要由
  `build-context.test.ts` 固定。
- 树搜索把正文提取统一交给一个 search-only reader：`SessionTreeSource.readEntryForScan` 可选，
  原生来源绑定同一 store 的 `getEntryForScan`，缺少该方法的三方来源回退到 `readEntry`。
  只影响搜索正文提取（Bash command、`custom_message`、分支摘要、context edit）；
  选中详情、复制、展开仍用保留读，普通消息预览继续走 `readMessagePreview`。
  命中复用缓存身份，冷正文只出现在本次扫描结果中，不进 16 MiB 热 LRU。
- 通知开关为四个独立键 `notices.cacheMisses/cacheWarming/compactionCosts/reasoningDrops`。
  旧 `showCacheMissNotices` 只在加载时补齐未显式设置的键，显式 `notices.*` 优先，升级后写回会删除旧键。
  历史 cache-miss 用消息 ID 查找，实时路径用会话元数据；查询通知状态不读取历史正文。
- 历史格式、迁移、context edit、默认图片和持久化失败回滚合同不变。
- CLI codemode 每次最多 128 在途、8 执行；输入 8 Mi/单结果 16 Mi/未确认传输 32 Mi，单位为 JSON 字符，不是进程堆上限。
  执行 slot 保持到 guest 消费；ready 队列不超过执行并发。累计调用不设 128/256 上限，独立库未配置 execute 和 deterministic start 不启用预算。
  原生与 Metis 预览有界；unfinished 表示外部结果未知，取消不回滚，不自动重做。忽略 abort 的宿主工具可跨脚本存活，本限制不是全局工具配额。
  prelude 变化会改变 durable 指纹，旧检查点不匹配应拒绝恢复。Read page 需正整数 limit，offset 默认 1；不提供跨页文件快照，图片和单行超预算明确拒绝。
- 消息视图不为模型加载普通 `custom` 状态正文；编辑、压缩检查点、模型与思考设置仍由同一分支选择规则决定。
  完整投影、虚拟路由需要的原始投影与持久格式不变。用量在未找到可用回执或遇到编辑、压缩等边界时仍走完整估算。
- 恢复选择器不保留所有会话的全文；输入查询后完整读取、匹配单个会话，再处理其余会话。
  查询会重读文件；取消作用于读取和会话之间，单次字符串匹配本身不可中断。公开列表默认仍返回全文。
  CLI 恢复只在分支不变时共享未编辑正文；持久写入、切换会话或首屏消费后不再保留准备数据。压缩回收只影响已解码磁盘缓存，旧记录仍可读取。
- OAuth 登录标识仅表达本机凭据存储中的 provider 级连续性。
  账户、路由、headers 与持久检查点范围仍由调用方验证；普通 API key 不获得 OAuth 豁免。
- ai/tui/codemode/coding-agent 的完整 dist、CLI bundle 和 codemode 文档必须作为一组交付；不局部替换已安装包。
  构建和测试工作区使用实体副本，不用软链接或硬链接拼装。

## 开发与CI依赖

`npm ci --ignore-scripts --bin-links=false` 只安装 npm 原版 SDK。运行依赖补丁接口的测试前，执行 `npm run prepare:pi-sdk`：
它先核对补丁集、归档和八个实体 1.9.0 包，再用随包预编译产物替换本项目 `node_modules` 中的四包 dist 和配套文档。
仅供开发/CI，不构建 SDK、不访问网络、不触碰受管安装或个人配置。要恢复原版依赖，重新运行 npm ci。

## 隔离重建

使用 Linux/WSL 和 Node.js 22.19.0 或更新版本。在独立目录中隔离 HOME、XDG、临时目录、npm 缓存、
Pi agent 与受管安装根；清除真实提供商凭据。将 `METIS` 指向包含目标补丁集和锁文件的候选工作树。
`SDK` 和 `SDK_DEPS` 必须是两个尚未建立的私有目录。

```bash
set -euo pipefail
METIS=/absolute/path/to/metis-pi
SDK=/absolute/path/to/isolated-pi-1.9.0
SDK_DEPS=/absolute/path/to/isolated-pi-1.9.0-deps
PATCHES="$METIS/sdk-patches/pi-1.9.0"
npm --prefix "$METIS" ci --ignore-scripts --bin-links=false --no-audit --no-fund
git clone --no-hardlinks --branch v1.9.0 https://github.com/earendil-works/pi.git "$SDK"
test "$(git -C "$SDK" rev-parse HEAD)" = 1a6ac0bd5f435e21e35f1f9314ac24765664820d
node "$PATCHES/prepare-build.mjs" "$SDK" "$SDK_DEPS"
for patch in "$PATCHES"/*.patch; do
  git -C "$SDK" apply --check "$patch"
  git -C "$SDK" apply "$patch"
done
npm --prefix "$METIS" run build:pi-sdk -- "$SDK"
npm --prefix "$METIS" run verify:pi-sdk
```

准备脚本根据目标源码 manifest、上游 lock 与 Metis lock 生成独立 npm manifest/lock，
使用 `npm ci --ignore-scripts --bin-links=false` 安装 SDK 构建与相关测试依赖，不安装上游 workspace 链接。
保留 `SDK_DEPS/package-lock.json` 可复查构建安装的确切依赖。脚本复制真实的 1.9.0 依赖、未重建的 workspace dist
及 AI 模型数据，并生成普通文件形式的工具入口；四个随包 dist 由正式构建生成。
准备不应用补丁，不改写跟踪的源码；上游的 `npm run check` 会先由 Biome 改写源码，不要在最终归档工作树中运行它。

发布前运行受影响的历史、树/IME、warming、OAuth、Codemode、导出与 TUI 原生回归，以及
[Metis 开发与验证](../../docs/development.md)所列验收。此准备环境不是上游其他应用、Chord 或 Durable 的全仓库开发环境。
`build:pi-sdk` 核对官方 SHA，严格重放全部补丁并逐路径比对源码，再构建四个 SDK 包；
归档包含 `coding-agent/docs/codemode.md` 与 `coding-agent/package.json`（暴露 `./headless` 与 `./native-host` 出口）。
输出 `assets/pi-sdk/pi-1.9.0.tgz` 与 `src/pi-sdk/distribution.json`，prepack 校验两者和补丁身份。

## 生效与撤回

安装只切换完整发行目录；已运行的进程需重启 Pi，`/reload` 不替换进程内 SDK。
补丁身份以当前发行目录的 `metis-sdk.json` 为准，`pi --version` 仍为 `1.9.0`。
官方 1.9.0 首次启动可准备补丁；依赖补丁接口的功能需重启后才注册，不维护第二套运行逻辑。
npm 脚本策略拦住 `postinstall` 时，会话入口仍会补装并提示重启；不自动修改 `allowScripts` 授权。

撤回前先排空子代理任务，暂停 Metis 安装/更新并禁用其 SDK 安装入口，避免自动重装。
撤回到同版官方 Pi 时，可将安装根目录的 `current-version` 指向保留的完整官方发行目录并重启。
`metis-sdk.json` 的 `previousRelease` 指向上一完整发行目录，通常不是跨版本回滚点。
跨版本回滚前应备份会话 JSONL 和同级 blobs，并恢复匹配的 Pi 与 Metis 整组；不要把 1.9.0 的新会话向后可读视为保证。
安装根通常为 `~/.pi/agent/install`，以 launcher 为准。安装器只清理能确认归属且可安全删除的更早 Metis 副本，
不清理官方 Pi、个人认证、设置、会话和 blobs。
