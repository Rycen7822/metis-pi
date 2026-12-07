# 架构决策

## Semantic 的资产身份与代码重排

模型的上游版本是资产数据，不是推理代码的常量。部署清单选定已发布的运行包，包内的资产清单描述已批准的权重文件；
Blink 的准备清单只供维护者制作运行包。Rust 在每次请求内复用同一份已验证的模型目录和模型清单，后者也用于索引匹配。
加载器仍独立校验表示与数值契约。打包只写暂存清单，不能把尚未发布的地址写成默认值；Bekko 资产未变时沿用原发布地址。

Guarded A 消费原生排序已经按文件和范围去除包含项的候选。它只改变前十的顺序和有限进位，长尾仍按原生顺序。
内部候选池超出结果内存预算时保留原生前缀，不让额外候选影响能正常返回的搜索。字节重叠需从原文件验证两个完整片段；
含 CRLF、替换字符或其他不匹配的片段不能据此换位。明确测试意图时在所有路径系数生效后撤销测试降权，以保留其它系数和原有浮点运算顺序。
RepoQA 的源码 token 截断是评测口径，生产接口仍使用原有输出上限。

Blink 加载一个已验证的 Safetensors 张量，表以外仅有文件头；直接在已读缓冲区使用表尾，避免复制权重。
每个片段只存一个定长向量：Blink 是 256 个 FP16 值，Bekko 是 128 个 FP16 值和一个逆范数。

### Blink INT8 的精确池化

[Blink 池化](../src/local-embedding/blink/src/vnni.rs) 在 x86-64 加载模型时检测 AVX2 和 AVX‑VNNI。
将四个 token 的同一坐标交错打包，使用 `VPDPBUSD` 与四个 1 求和并累加到 i32。不能直接对原表的一行做点积，
否则会把不同坐标合并。归一化仍按原顺序使用 f32；分词、FP16 写入和余弦计算不变。

- `MAX_EXACT_TOKENS` 由 `2^24 / 128 = 131,072` 推导：f32 能精确表示绝对值不超过 `2^24` 的整数，
  有符号 INT8 的最大绝对值为 128。此长度内每个坐标的任意部分和都精确且不会溢出 i32。
  这不是长度限制：更长输入或不支持指令集时，沿用原本逐 token 的 f32 累加。
- `BATCH_ROWS` 是 256 个行引用，在 x86-64 上占 2 KiB 栈空间，不复制权重表。
  `TILE_WIDTH` 是 64 个坐标，分两组 32 字节加载；交错后保留八个 256 位累加器。
  批尾不足四行用零补齐，不计入 token 数。索引无需迁移。

### Guarded A 定义匹配的工作上限

[定义匹配快路径](../src/neural-search/semantic/src/ranking/guarded/priors.rs) 只在提取到一个简单 ASCII 标识符时使用：先找原样字面量，
再检查定义关键字、可选限定符和结尾边界。这样普通符号查询不用每次编译一条动态正则。同一空白分隔的词只验一次，
避免 `Foo::Foo::…` 里每个命中都重扫同一段限定符。

| 常量 | 取值依据 |
| --- | --- |
| `MAX_FAST_DEFINITION_NAME_BYTES`（64 字节） | 保守的快路径适用范围：覆盖常见函数名和类型名，不替换长名、多个名字或限定查询已有的正则处理。 |
| `MAX_FAST_DEFINITION_EXCERPT_BYTES`（4 KiB） | [切块器](../src/neural-search/semantic/src/source/splitter.rs) 以 2,048 字符为目标；4 KiB 是典型 ASCII 片段目标的两倍。行范围扩展和 UTF-8 都可能使片段更大，所以单独按字节限制快路径开销。 |
| `FAST_DEFINITION_CHECKS_PER_QUERY`（96 次） | 一次重排最多处理 50 个候选，约留每个候选两次核验的空间，但额度全池共享，防止大量普通引用触发上千次结构核验。 |
| `DEFINITION_HEAD_WINDOW_BYTES` | 由固定语法推导，不是调参：`DEFINITIONS.len()` 保守覆盖最长定义关键字序列，再留一个前导空白；每个 Unicode 字符最多占 4 字节。用 `find_at` 保留真实文本开头，不把窗口起点当成 `\A`。 |

前三项是经验性的工作预算，不是搜索输入或返回上限。标识符不适用快路径时直接用原正则；
单个片段超过字节预算或检查次数耗尽时，用原正则重新检查当前片段，并在本次重排内复用它处理后续片段。
回退不截断输入、不跳过候选，也不改变加分、分数或同分顺序。若定义关键字语法引入可变长度匹配，须重新证明字节窗口的上界。

### 列式索引的暖查

[列式索引](../src/neural-search/semantic/src/index/format09.rs) 从倒排表取查询词频和文档长度，按排序后的词序累加 BM25，
不为所有候选解压正文。正文块只在读取排名结果或核对标识符边界时解压。
[向量扫描](../src/neural-search/semantic/src/index/scan.rs) 按计算额度评分，保留候选 ID 和计数；同一请求的候选直到源快照校验通过才可发布。

## Working 行与转录显示的所有权

Working 状态是 `ctx.ui.setWidget` 的 above-editor widget。Widget 安装成功后，Metis 隐藏 Pi 的原生 loader；安装失败或宿主缺少接口时，原生 loader 继续显示。常规 token 和缓存统计归元数据和 footer，Working 行的 token 展示可选。转录叶组件消费宿主注入的布局和颜色能力；Pi 组件安装、事件适配和可卸载的包装归 `appearance`，宿主类绑定限定在适配层。

Working 行的布局与动效参考 Codex 的 `status_indicator_widget.rs`。动画定时器与秒级计时分开，tick 只推进帧并请求渲染；会话用量和磁盘读取由其他所有者负责。每波扫过完整文字和拖尾后停顿；帧间隔与每帧移动距离分别控制刷新频率和扫动速度。颜色或动效受限时使用静态展示；settle 和 dispose 停止动画定时器。快照由 getter 提供，渲染组件复用该状态。

**实现与测试：** [`working.ts`](../src/appearance/chrome/working.ts)、[`install.ts`](../src/appearance/chrome/install.ts)、[`transcript-components.ts`](../src/presentation/components/transcript-components.ts)、[`working.test.mts`](../test/core/working.test.mts)。

## 工具行保留 Pi 的原生组件树

Pi 在工具行构造时根据 shell 选择子组件。Appearance 保留这一步的原生选择，等首次渲染时再切换到自绘；禁用或卸载就能回到原生渲染，不用重排子组件、鼠标区域或改写图片处理。

**实现与测试：** [`tool-host-adapter.ts`](../src/appearance/tool-host-adapter.ts)、[`adapter.test.mjs`](../test/contract/adapter.test.mjs)。

## 终端渲染共享颜色能力

Appearance 首次安装时解析并缓存终端颜色能力；编辑器边框、转录分隔线和思考提示共用同一结果。这样各渲染路径不会对同一终端做出不同选择，重绘也不会反复探测宿主。

**实现：** [`extensions/appearance.ts`](../extensions/appearance.ts)。

## 本地编码器共享基础设施、SIMD 扫描与 Recall 并发冷启

`metis_session_recall` 与 `metis_semantic` 均复用 `src/local-embedding/` 下的 `metis-bekko` 与 `metis-blink` 两个静态向量编码器，二者底层共用 [`metis-embedding-common`](../src/local-embedding/common/src/lib.rs)（零拷贝受限 `mmap`、严格白名单 [WordPiece 快路径](../src/local-embedding/common/src/wordpiece.rs) 与运行时分发 `AVX2 + F16C + FMA` [FP16 内核](../src/local-embedding/common/src/fp16.rs)）：

- `WordPieceTokenizer` 直接 `mmap` `tokenizer.json`，先剥离 `vocab` 主体校验完整管线白名单（`BertNormalizer` / `BertPreTokenizer` / `WordPiece` / 截断、`post_processor` 与 `added_tokens`），再以 8 字节紧凑槽位原地索引词表切片（避免 200k 次 `String` 堆分配），并提供零拼接分配的 `encode_pair(path, content)` 供 `metis_semantic` 代码分块使用。
- 快路径字符集限定为安全 ASCII（不含控制字符）、CJK 基本区与扩展 A–E 以及常用中文标点，**显式排除** `BertNormalizer(strip_accents=true)` 下会发生 NFD 规范分解的 CJK 兼容汉字区（`U+F900..=U+FAFF`、`U+2F800..=U+2FA1F`）；任何安全集外字符或非白名单 `tokenizer.json` 均通过 `OnceLock` 懒加载原 `TokenizerImpl<WordPiece, ...>` 兜底，经全 128 ASCII、全 27,584 汉字、4,860 条会话语料与 2,000 个真实代码分块对拍保持 100% 比特级等价。
- [Bekko128](../src/local-embedding/bekko/src/lib.rs) 与 [Blink-code-16M](../src/local-embedding/blink/src/lib.rs) 共用该公共层的 `mmap`、`WordPieceTokenizer` 与单遍/批量 `AVX2 + F16C + FMA` 内核（含 `0x7c00` 指数位掩码 NaN/Inf 校验，保留标量回退以及 `Document::score` / `TextScan` / `cached_cosine` 精确契约）；`metis_semantic` 由此移除了独立的 Blink 与仅 ASCII WordPiece 副本。
- [Recall worker](../src/pi-session-recall/native/src/main.rs) 仅在显式 `mode="enhanced"` 请求时并发预热 `Bekko128`、`Blink-code-16M` 与原生 `fleet-reranker-19m`（`FleetModel` 空闲线程阻塞于 `pthread_cond_wait`，无 CPU 自旋争抢），普通 `hybrid` 与 `refresh` 零额外线程开销。

## 增强会话检索权重、预算分配与三路回退

基于 67 组受控消融与五套官方基准（8,096 题 / 8,019 计分题，含 `LoCoMo-Conv` 与 `LongMemEval-M` 两套留出验证集）的无缓存端到端验证，增强会话检索采用三项极简且保持原 token 预算不变量的调优：

- **初检融合改用 `25/50/25` 并保留各路独占名额**：将 `enhanced` 阶段 `BM25 / Bekko128 / Blink-code-16M` 权重由 `25/60/15` 调为 `25/50/25`，放大 Blink-code-16M 在代码与跨会话语义上的信号，同时保留每路 `.take(2)` 独占名额，防止弱势单路在 64 候选中被挤出。SQLite 原生 FTS5 `bm25(1.2, 0.75)` 与 min-max 归一化经消融证明优于自定义 BM25+/BM25TP、停用词裁剪与 RRF，予以保留。
- **取消 `prefix=5` 会话锁定**：`fleet-reranker-19m` 精排排序显著优于初检，旧版强锁 K16 前五个会话反而挤占真实高分证据的预算；取消锁定后仍在同题 K16 渲染出的精确 token 上限 `cap`（`≤ 2,048`）内直接填充 K64 重排结果，全五集 `0` 条超预算，仅在渲染为空时回退 K16。
- **回退路径接入三路 `40/40/20` 融合**：超 512 token 触发 `reranker_input_limit`（如 `SWE-ContextBench` 过半长查询）时，若 `blink_v1` 已完整覆盖当前 scope，回退通过 `hybrid_with_blink()` 融合 `BM25 / Bekko128 / Blink-code-16M`（`40/40/20`），否则自动退回原 `25/75` 两路；纯 `hybrid` 模式不加载 Blink、零额外开销。
- **五套基准实测结果**：五集 Macro 由调优前 `59.48%` 提升至 **`61.20%`**（`+1.73 pp`），五集全面超越历史 `Potion + 19M`（`59.55%`，`+1.65 pp`，配对 `457` 胜 / `271` 负）与 `Old 16M`（`56.69%`，`+4.51 pp`），并整体超过 `0.6B` Teacher（`59.54%`，`+1.66 pp`）；其中 `SWE-ContextBench` 单集 `+4.03 pp`（`47.02% → 51.05%`），两套留出集 `LoCoMo-Conv` `+0.94 pp`、`LongMemEval-M` `+1.73 pp`。

**实现与测试：** [`enhanced.rs`](../src/pi-session-recall/native/src/index/enhanced.rs)、[`rerank.rs`](../src/pi-session-recall/native/src/rerank.rs)、[`hybrid.rs`](../src/pi-session-recall/native/src/index/hybrid.rs)、[`main.rs`](../src/pi-session-recall/native/src/main.rs)。

## Recall Query 先保留会话首尾

会话超预算时，先给开头的设置和结尾的结果预留空间，再按问题匹配挑选中段。首尾预留让模型同时看到原始约束和最终决定，关键词排名负责中段选择。首尾较大的消息按预算截段，并标记截段和遗漏；最终请求再校验预算。

**实现与测试：** [`context.ts`](../src/pi-session-recall/context.ts)、[`session-recall.test.mts`](../test/io/session-recall.test.mts)。

## Bright Data 诊断文本与供应商回退

HTTP 状态由 `SearchHttpError.status` 提供，响应正文只用于展示。代理返回 HTTP 200 后，有效 JSON 且 envelope 成功才返回 SERP；其他响应进入失败路径，正文中的状态或配额文字不参与供应商切换。旧供应商抛出的普通 `Error` 继续按文本分类，包括配额错误。

Bright Data 的展示文本先脱敏，再裁剪和重写可能类似 HTTP 状态或配额信息的片段。先裁剪可把四位数字变为三位状态码，因此重写放在裁剪之后。长度上限适用于原始引用；重写后的文本按诊断结构调整。

V8 解析异常仅使用结构化错误信息；正文片段排除在诊断之外，因为凭据替换无法识别其前缀。传输诊断保留取消语义并脱敏。凭据解析可能执行命令，因此先验证 zone，再解析凭据。

**实现与测试：** [`brightdata.ts`](../src/pi-web-access/brightdata.ts)、[`search-router.ts`](../src/pi-web-access/search-router.ts)、[`brightdata-serp.test.mjs`](../src/pi-web-access/test/brightdata-serp.test.mjs)。
