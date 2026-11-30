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
两个模型都只存一个定长向量。Blink 用新模型标记写入 256 个 FP16 值，既不保留旧多窗口解码器，也不让旧代码索引被当成新索引。
Bekko 的磁盘表示不变。

### Blink INT8 的精确池化

[Blink 池化](../src/neural-search/semantic/src/models/blink/vnni.rs) 在 x86-64 加载模型时检测 AVX2 和 AVX‑VNNI。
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

### 暖查词频统计的内存上限

[Format08 暖查](../src/neural-search/semantic/src/index/lexical.rs) 可在一次记录解码中同时取向量和查询词频。
每条记录在连续的 `u16` 缓冲里记录文档长度和按词序排列的查询词频；`u16::MAX` 是标记，表示精确值保存在另一数组，
不是截断上限。两组值的总和分别不超过语料总词数，因此宽值个数最多为语料总词数除以 `u16::MAX` 向下取整后的两倍。
写入每行前校验累计文档长度不超出语料声明值，扫描完成后再确认与声明值相等。

两个数组、查询词和 DF/IDF 统计一起计入原有 **1 MiB** 临时预算，准入时算定容量再分配；
超出预算或读取 Format07 时仍走两遍扫描。不改变磁盘格式，也不省略记录校验或改变 BM25 累加顺序。

单遍路径仍解析并校验整张词频表；普通 JSON 键只借用当前记录的解码缓冲，只有转义键需要单独分配。
解码后相等的键仍以最后一个值为准。查询词频写入统计缓冲后不再保留词键；
需要保留词频的回退与增量复用路径使用原有的拥有型词键。

大范围 Blink 单遍暖查可[按记录分批并行](../src/neural-search/semantic/src/index/scan/parallel.rs)。
至少 2,048 条记录、1 MiB 词频预算内至少还容得下 64 条暂存结果，并且当前请求可用多个计算槽时，才尝试并行。
每批至多 512 条，复用现有的 8 MiB 存储数据和 1 MiB 解码元数据的准入条件；超出字节预算的单条记录仍走串行。
每路独立解码并评分，调用线程计入每请求最多四路的限制。所有任务结束后，调用线程按记录顺序写入词频和分数，再释放已消费的映射页。
暂存结果不是第二份完整的词频表，页释放不与 worker 读取并行。旧格式、超宽回退和 Bekko 的评分扫描不变。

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

## Recall Query 先保留会话首尾

会话超预算时，先给开头的设置和结尾的结果预留空间，再按问题匹配挑选中段。首尾预留让模型同时看到原始约束和最终决定，关键词排名负责中段选择。首尾较大的消息按预算截段，并标记截段和遗漏；最终请求再校验预算。

**实现与测试：** [`context.ts`](../src/pi-session-recall/context.ts)、[`session-recall.test.mts`](../test/io/session-recall.test.mts)。

## Bright Data 诊断文本与供应商回退

HTTP 状态由 `SearchHttpError.status` 提供，响应正文只用于展示。代理返回 HTTP 200 后，有效 JSON 且 envelope 成功才返回 SERP；其他响应进入失败路径，正文中的状态或配额文字不参与供应商切换。旧供应商抛出的普通 `Error` 继续按文本分类，包括配额错误。

Bright Data 的展示文本先脱敏，再裁剪和重写可能类似 HTTP 状态或配额信息的片段。先裁剪可把四位数字变为三位状态码，因此重写放在裁剪之后。长度上限适用于原始引用；重写后的文本按诊断结构调整。

V8 解析异常仅使用结构化错误信息；正文片段排除在诊断之外，因为凭据替换无法识别其前缀。传输诊断保留取消语义并脱敏。凭据解析可能执行命令，因此先验证 zone，再解析凭据。

**实现与测试：** [`brightdata.ts`](../src/pi-web-access/brightdata.ts)、[`search-router.ts`](../src/pi-web-access/search-router.ts)、[`brightdata-serp.test.mjs`](../src/pi-web-access/test/brightdata-serp.test.mjs)。
