# Pi 1.11.0 SDK 补丁

唯一基线：[Pi v1.11.0](https://github.com/earendil-works/pi/tree/v1.11.0)，提交
`968e93846beaa5c881d32ed95dd8b7be072e323f`。不支持旧版、预发布版或未来版本。
上游 MIT 许可见 [LICENSE.upstream](LICENSE.upstream)。补丁随 Metis 的完整预编译 SDK 交付。

## 作用与边界

| 编号 | 作用 |
| --- | --- |
| `0000` | 会话懒加载存储、投影与搜索：常驻历史元数据，JSONL 正文按需读取（16 MiB LRU / 1 MiB 复读）；有界热正文窗口投影、协作异步读、活动分支元数据缓存、分页视图与权威 `onEntryAppended` 通知；树预览/搜索、`--resume`/`/resume` 按查询加载、HTML 末尾插载荷、实时 cache-miss 尾部元数据读取及恢复共享正文与压缩回收。 |
| `0001` | 会话存储加速与双后端：纯 Node `MTSX` v1.1 二进制会话索引读取器与热尾窗口 `SessionEntryStore`（`SparseSlot`/rollup 零冷扫描），以及原生 Rust SQLite 会话存储后端（`session-sqlite-store.ts`，支持 `metis-pi.toml` `[sessionStorage]` `.db`/`.jsonl` 透明发现/直读、热路径外 checkpoint 与压缩后异步冷区封块）。 |
| `0002` | AI 提供商认证与请求观测：原生 OAuth 区分登录归属与正常 token 刷新；`pi update --models` 支持按包加载 Metis 模型目录并同步刷新；向显式订阅扩展发布前台最终请求载荷（`observePreparedProviderRequest`）；`Models.complete*` 只保留终态而不缓冲事件。 |
| `0003` | 自动压缩线与上下文内存回收：允许扩展设置当前会话自动压缩预留上限（Pi 与 Condense 共用）；向扩展暴露 `releaseArchivedToolResults`/`restoreArchivedToolResults`，释放 `Agent.state.messages` 中已持久归档的原始 `toolResult` 正文而不改磁盘 JSONL。 |
| `0004` | 原生宿主、无头入口与实体打包：正式 CLI bundler 解析实体 workspace（零软链接）并构建零 `pi-tui` 独立 `dist/bundle/headless.js`（含 `enableCompileCache`、共享 `jiti` `moduleCache`、`pi.extensionBundle` 与 `pi.host-modules.v1`）；抽出无 `pi-tui` 的 `cli/runtime-bootstrap.ts`、`./headless` 与 `./native-host` 出口，支持 `ExtensionMode = "native-ui"` 与延迟加载互动渲染器。 |
| `0005` | 冷模型目录与运行时热路径：实现冷模型目录（`ensureBuiltinProvider`/`ensureAllBuiltinsLoaded`，按需预热提供商，消除 3x 顶层目录加载）及 `undici`/`yaml`/`diff`/`semver`/内置扩展/`pi-mcp` 惰性加载；为 `ExtensionRunner` 引入 30-bit SMI 事件位图与零订阅短路、`fastCloneMessages`、`message_update` 同步快路径、`SessionManager` 2-slot 投影缓存与 `sanitizeSurrogates` `isWellFormed()` 快路径。 |
| `0006` | Codemode 限流、稳定性与工具摘要：CLI codemode 分离在途准入（128）、FIFO 执行（8）与消费背压并有界预览；按分支元数据冷读 `codemode-store`；去除工具说明中的安装路径并规范化工具差异比较；支持 `[toolSummary]` 控制的 `bash`/`codemode` 必填 `toolSummary` 参数、QuickJS 沙箱 `toolSummary(label, fn)` 分组与嵌套调用 `groupId` 追踪。 |

按 `0000`–`0006` 顺序连续应用全部 7 个补丁。
Pi 1.11.0 对齐补充：`read`/`edit`/`write`/`ls`/`grep`/`find` 不剥离路径前导 `@`（原生 TUI 补全同步插入纯路径）；
`getSessionName()` 在 `SessionEntryStore` 内做增量缓存，兼容 MTSX 热尾 pre-tail 名称回退与回滚/重载失效；
冷目录 `warmConfiguredBuiltins` 在分作用域刷新时跳过全量快照推断并贯通 lifetime signal；
`native-host` 额外导出上游 `getBillingLabel` 供 Rust TUI 计费标签使用。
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
  prelude 变化会改变 durable 指纹，旧检查点不匹配应拒绝恢复。
- 消息视图不为模型加载普通 `custom` 状态正文；编辑、压缩检查点、模型与思考设置仍由同一分支选择规则决定。
  完整投影、虚拟路由需要的原始投影与持久格式不变。用量在未找到可用回执或遇到编辑、压缩等边界时仍走完整估算。
- 恢复选择器不保留所有会话的全文；输入查询后完整读取、匹配单个会话，再处理其余会话。
  查询会重读文件；取消作用于读取和会话之间，单次字符串匹配本身不可中断。公开列表默认仍返回全文。
  CLI 恢复只在分支不变时共享未编辑正文；持久写入、切换会话或首屏消费后不再保留准备数据。压缩回收只影响已解码磁盘缓存，旧记录仍可读取。
- OAuth 登录标识仅表达本机凭据存储中的 provider 级连续性。
  账户、路由、headers 与持久检查点范围仍由调用方验证；普通 API key 不获得 OAuth 豁免。
- ai/codemode/coding-agent 的完整 dist、CLI bundle 和 codemode 文档必须作为一组交付；不局部替换已安装包。
  构建和测试工作区使用实体副本，不用软链接或硬链接拼装。

## 开发与CI依赖

`npm ci --ignore-scripts --bin-links=false` 只安装 npm 原版 SDK。运行依赖补丁接口的测试前，执行 `npm run prepare:pi-sdk`：
它先核对补丁集、归档和八个实体 1.11.0 包，再用随包预编译产物替换本项目 `node_modules` 中的三包 dist 和配套文档。
仅供开发/CI，不构建 SDK、不访问网络、不触碰受管安装或个人配置。要恢复原版依赖，重新运行 npm ci。

## 隔离重建

使用 Linux/WSL 和 Node.js 22.19.0 或更新版本。在独立目录中隔离 HOME、XDG、临时目录、npm 缓存、
Pi agent 与受管安装根；清除真实提供商凭据。将 `METIS` 指向包含目标补丁集和锁文件的候选工作树。
`SDK` 和 `SDK_DEPS` 必须是两个尚未建立的私有目录。

```bash
set -euo pipefail
METIS=/absolute/path/to/metis-pi
SDK=/absolute/path/to/isolated-pi-1.11.0
SDK_DEPS=/absolute/path/to/isolated-pi-1.11.0-deps
PATCHES="$METIS/sdk-patches/pi-1.11.0"
npm --prefix "$METIS" ci --ignore-scripts --bin-links=false --no-audit --no-fund
git clone --no-hardlinks --branch v1.11.0 https://github.com/earendil-works/pi.git "$SDK"
test "$(git -C "$SDK" rev-parse HEAD)" = 968e93846beaa5c881d32ed95dd8b7be072e323f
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
保留 `SDK_DEPS/package-lock.json` 可复查构建安装的确切依赖。脚本复制真实的 1.11.0 依赖、未重建的 workspace dist
及 AI 模型数据，并生成普通文件形式的工具入口；三个随包 dist 由正式构建生成。
准备不应用补丁，不改写跟踪的源码；上游的 `npm run check` 会先由 Biome 改写源码，不要在最终归档工作树中运行它。

发布前运行受影响的历史、树/IME、warming、OAuth、Codemode、导出与 TUI 原生回归，以及
[Metis 开发与验证](../../docs/development.md)所列验收。此准备环境不是上游其他应用、Chord 或 Durable 的全仓库开发环境。
`build:pi-sdk` 核对官方 SHA，严格重放全部补丁并逐路径比对源码，再构建三个 SDK 包；
归档包含 `coding-agent/docs/codemode.md` 与 `coding-agent/package.json`（暴露 `./headless` 与 `./native-host` 出口）。
输出 `assets/pi-sdk/pi-1.11.0.tgz` 与 `src/pi-sdk/distribution.json`，prepack 校验两者和补丁身份。

## 生效与撤回

安装只切换完整发行目录；已运行的进程需重启 Pi，`/reload` 不替换进程内 SDK。
补丁身份以当前发行目录的 `metis-sdk.json` 为准，`pi --version` 仍为 `1.11.0`。
官方 1.11.0 首次启动可准备补丁；依赖补丁接口的功能需重启后才注册，不维护第二套运行逻辑。
npm 脚本策略拦住 `postinstall` 时，会话入口仍会补装并提示重启；不自动修改 `allowScripts` 授权。

撤回前先排空子代理任务，暂停 Metis 安装/更新并禁用其 SDK 安装入口，避免自动重装。
撤回到同版官方 Pi 时，可将安装根目录的 `current-version` 指向保留的完整官方发行目录并重启。
`metis-sdk.json` 的 `previousRelease` 指向上一完整发行目录，通常不是跨版本回滚点。
跨版本回滚前应备份会话 JSONL 和同级 blobs，并恢复匹配的 Pi 与 Metis 整组；不要把 1.11.0 的新会话向后可读视为保证。
安装根通常为 `~/.pi/agent/install`，以 launcher 为准。安装器只清理能确认归属且可安全删除的更早 Metis 副本，
不清理官方 Pi、个人认证、设置、会话和 blobs。
