# 统一检索与 Agent benchmark

七套检索题共 **2,421 道、162 个范围**。各引擎检索同一份固定语料，按各套件原生指标评分，不拼跨题库总分。
[SWE-bench Verified](SWE-VERIFIED.md) 的 50 道 Agent 任务独立统计解题率、成本和错误；默认不运行模型 Agent。

## 查看已有数据

从仓库根目录：

```sh
b=benchmarks/unified-retrieval
node "$b/bench.mjs" list
node "$b/bench.mjs" report semantic-blink-only-release
node "$b/bench.mjs" compare semantic-guarded-a-release-live semantic-blink-only-release
node "$b/bench.mjs" replay --suite swe-verified
```

语料、原始发布数据、冻结题目、运行包和历史结果在本地忽略的 `data/`，包括：
`manifests/v2/`（查询和 Gold）、`corpora/<suite>/…/source/`（只含可搜索文件）、
`runs/<名称>/`（身份清单、原始 JSONL、逐题评分和汇总）、`engines/`（本地运行包）。
历史采集、模型对照和重排实验保留在 `data/` 下各实验目录，不是新测量入口。
最新正式版是 `data/runs/semantic-blink-only-release/`，旧多引擎矩阵见 `data/campaign/results.txt`。
新 checkout 不带这些结果；执行 `report` 需要相应 run 的实体数据和下述固定来源，不能凭结果名重造历史分数。

| `--suite` | 题数 | 主口径 |
|---|---:|---|
| `semble` | 1,251 | 63 个仓库，Top‑10 以源路径及行范围判断，先按仓内平均、再按仓等权平均 |
| `sweqa` | 20 | 文件和实体；17 题的实体有可用诊断标注 |
| `quarry` | 20 | 改动前的文件和函数实体 |
| `beir` | 20 | SciFact、NFCorpus、ArguAna、FiQA 的文档与证据；14 题可计实体分 |
| `duretrieval` | 10 | 固定 100,001 篇文档子集的文件检索，不是整个榜单 |
| `repoqa` | 600 | 文件命中及 2k/8k o200k token 内的函数覆盖，最多取 50 段 |
| `cosqa` | 500 | 6,267 个固定 Python 片段的去重排名，最多取 100 段 |

详见 [RepoQA / CoSQA](REPOQA-COSQA.md) 和 [SWE-QA / Quarry / BEIR / DuRetrieval](ZVEC.md)。

## 从固定上游准备数据

需要 Linux、Git、Node 22+、curl、uv 和 Python 3.12。新环境需访问 GitHub 和固定数据镜像。
默认 Python 是 `/usr/bin/python3.12`；用 `BENCH_PYTHON` 切换时，Python 依赖必须与所选 ABI 匹配。
`UNIFIED_BENCH_DATA` 可设为另一个本地数据目录；下面的依赖命令使用默认位置。

```sh
b=benchmarks/unified-retrieval
node "$b/bench.mjs" sources
node "$b/bench.mjs" fetch-datasets
node "$b/bench.mjs" list
node "$b/bench.mjs" export --suite all --out v2
node "$b/bench.mjs" export --suite swe-verified --out v2-swe-verified
node "$b/bench.mjs" prepare --suite semble --scope flask --fetch
```

- `sources` 根据 [sources.json](sources.json) 拉取缺失的固定 Semble、zvec-grep、sgrep 仓库，不重置已有 checkout。
- `fetch-datasets` 下载并校验 RepoQA 和 CoCLR/CoSQA 发布资产、重建小目录表；在存在正确下载件时不再下载。
- `prepare --suite all --fetch` 生成 162 个固定物理快照；已有语料只验证，不重复生成。
  Git 的源码从指定提交提取，不包含工作树改动、链接或 Git 元数据。BEIR/DuRetrieval 的上游物化脚本用 PATH 上的
  `python3` 和 `pyarrow`。可用 `uv pip install --python "$(command -v python3)" --link-mode copy
  --target "$b/data/vendor/doc-py" pyarrow==25.0.1` 单独安装；
  为物化命令设置 `PYTHONPATH="$PWD/$b/data/vendor/doc-py"`。
- RepoQA 运行评分前准备 [o200k 词表与 tiktoken](REPOQA-COSQA.md#repoqa-上下文口径)，历史报告的复算不需要 tokenizer。
- 若已有本地数据，不用重跑上述步骤。导出和新 run 必须用未占用的名字。

## 运行与对照

```sh
node "$b/bench.mjs" run --suite semble --scope flask --take 3 --engine metis --out sample-metis
node "$b/bench.mjs" run --suite semble --scope flask --take 3 --engine semble --out sample-semble
node "$b/bench.mjs" compare sample-metis sample-semble
```

移除 `--scope`、`--take` 并使用 `--suite all` 跑全部检索题；也可用 `--id` 精确选题。
`--repeat 1..5` 为每题重复次数。记录正常拒绝和执行错误，不能把执行错误当作未命中；
只有输入、语料、重复次数、计分协议一致且没有执行错误，才能配对比较。某指标的可评分题不同则不出差值。
已有 v1/v2 冻结 run 以原协议验真后复算；修改计分口径或输入协议时要改版本，不能覆盖历史记录。
不同引擎的冷暖、进程、索引方式不同，`ms` 用于当次诊断，不是跨系统速度排行。

| 引擎 | 运行环境和资产 |
|---|---|
| `metis` | 默认用 `data/engines/metis/` 的正式语义运行包，也可设 `METIS_RUNTIME=/绝对路径`；`METIS_BIN` 仅用于显式指定配套 CLI。按 suite 选 Blink 代码或 Bekko 文本，每个 scope 隔离服务。构建见 [Semantic runtime](../../src/neural-search/semantic/README.md)。 |
| `semble` | `bash "$b/setup-semble.sh"` 从上游锁文件安装 Python 依赖到忽略区。默认模型放在 `data/engines/semble/`，或用 `SEMBLE_MODEL_DIR` 指定 [Blink INT8](https://huggingface.co/minishlab/blink-code-16M-int8) 的实体快照。 |
| `sgrep` | 默认复用迁入的上游原生包和模型/解析器资产。在新环境按[上游说明](../../references/sgrep/README.md#development)构建，设置 `BENCH_SGREP_BIN` 和 `BENCH_SGREP_ASSETS`（该目录包含 `hub/` 和解析器缓存）；benchmark 离线运行。 |
| `zvec` | 默认复用上游 Rust `zg` 与模型缓存。新环境可设 `ZG_BIN`（带配套动态库）、`ZG_MODEL_CACHE` 和 `ZG_MODE`（hybrid、fts、vector）；参见 [zvec-grep](../../references/zvec-grep/README.md)。先在实体副本建索引，不改共享语料。 |

### 自定义引擎

用 `--engine external --adapter /绝对路径/可执行程序 --label 版本-模型-模式`。每 scope 调用一次，stdin 单个 JSON：

```json
{"suite":"semble","scope":"flask","root":"/absolute/source","limit":10,"queries":[{"id":"0","query":"..."}]}
```

stdout 每题一行 `{"id":"0","hits":[{"path":"app.py","start":12,"end":23,"startByte":180,"endByte":522}]}`，或同 ID 的一条 `error` / `rejected`。
行号 1 起始、两端含；UTF‑8 字节 0 起始、尾部不含。无法确定字节范围就省略，不扩写源码。结果不得超出请求深度。
适配器是受信任的本地程序，并非沙箱；调用不传标注。诊断写 stderr。

### 旧实验

`data/` 内的归档脚本不是现行代码。它们的冻结候选按旧请求的绝对语料路径查找，旧回执不重写。
历史分析确实需要原路径时，可用 Linux Bubblewrap 只读挂回旧位置，不创建软链接，也不复制语料。例如在原 checkout：

```sh
mkdir -p .work/unified-retrieval
bwrap --unshare-net --die-with-parent --ro-bind / / --dev /dev --proc /proc \
  --ro-bind "$PWD/$b/data" "$PWD/.work/unified-retrieval" --tmpfs /tmp --chdir "$PWD" \
  node .work/unified-retrieval/bench.mjs report semantic-blink-only-release
```

日常回放用本文件开头的新入口即可。验证原生评分边界可运行 `node "$b/verify.mjs"`、
`node "$b/verify-zvec.mjs"`、`node "$b/verify-repoqa-cosqa.mjs"`；
使用 `node "$b/verify.mjs" .work/semantic-blink-ab` 还可与两份本地历史 Semble 归档逐题对照。
