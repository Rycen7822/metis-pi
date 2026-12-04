# RepoQA / CoSQA 检索题库

来源：[sgrep full retrieval benchmark](../../references/sgrep/benchmarks/README.md#full-retrieval-benchmark-october-9-2026)。
检出版本固定为 `dec6122c05be553c5a60bd647d1350b221b7b9c3`；其中归档的质量评测使用的是 sgrep `0fbe8e5`。
这里新增的是可以交给任一现有引擎执行的两套原题，不是把 sgrep 的公开排名当成当前引擎跑分。

| 套件 | 输入和返回深度 | 计分 |
|---|---|---|
| `repoqa` | RepoQA `release2024-06-23`，60 个原始源码快照，每个 10 题，保留原始多行查询；每题最多 50 个片段。 | File 为首个正确文件的去重排名（Hit@1/5/10/100、MRR@10）。Context 分开报告 2k/8k token 下至少半个函数、以及 8k 下完整函数覆盖。 |
| `cosqa` | CoCLR `14ebcacf9e9bc3e7109102632bc63047876f27d2` 的 test 500；全部 6,267 个 Python 片段。每题最多 100 个结果。 | 以官方 `retrieval_idx` 标注的唯一片段为正例，按不同片段的首个排名计 Hit@1/5/10/100 和 MRR@10。多个查询可指向同一片段。 |

RepoQA 的 60 份源码内容哈希逐一和上游延迟记录核对；600 个 Gold 的 UTF‑8 字节区间和行号相互核对。CoSQA 原始 snippets 原文逐字节写出，
以 `snippet-<四位 ID>.py` 作确定性文件名；历史私有证据包中实际用的文件命名和格式未公开，不把这个目录哈希说成历史哈希。
两套全部 1,100 个题目 ID 和已公开的 120 个查询哈希均核对过。无需下载 60 个 Git 仓库，也不会将标注写进可检索语料。

## RepoQA 上下文口径

函数覆盖按目标文件原始行计。评测器把适配器返回的**实际 UTF‑8 摘录字节范围**与固定源码对照，由 `tiktoken==0.13.0` 的 `o200k_base` 计量。
按结果顺序拼接源码，重叠的源文件行只取第一次；对整个去重文本编码，在 2,000/8,000 token 处截断，再计入预算内完整返回的目标行（不加文件头开销）。
只给行号而未能定位摘录、且无法确定前缀预算时，不补全代码或算零分，而是将该档记为不可评分。截断位置和经过验证的完整行记录在
`raw.jsonl`，重新出表无需重跑 tokenizer。
这是公开规则下的可执行口径；历史私有评分脚本和逐题原始命中不在 checkout 内，不能保证每个边界与旧报告完全相同。

## 运行

从 metis-pi 根目录运行：

```bash
b=benchmarks/unified-retrieval
node "$b/bench.mjs" prepare --suite repoqa --scope python-psf__black --fetch
node "$b/bench.mjs" run --suite repoqa --scope python-psf__black --take 2 --engine semble --out my-repoqa
node "$b/bench.mjs" prepare --suite cosqa --fetch
node "$b/bench.mjs" run --suite cosqa --take 3 --engine semble --out my-cosqa
node "$b/bench.mjs" report my-repoqa
```

新环境先用 `node "$b/bench.mjs" sources` 和 `node "$b/bench.mjs" fetch-datasets` 恢复输入。
RepoQA 计分依赖 `tiktoken==0.13.0` 和固定 o200k 词表；CoSQA 不需要。默认目录准备方式：

```sh
d="$PWD/$b/data"
mkdir -p "$d/vendor/tiktoken"
UV_CACHE_DIR="$d/vendor/uv-cache" uv pip install --python "${BENCH_PYTHON:-/usr/bin/python3.12}" \
  --link-mode copy --target "$d/vendor/scoring-py312" tiktoken==0.13.0
curl --fail --location https://openaipublic.blob.core.windows.net/encodings/o200k_base.tiktoken \
  --output "$d/vendor/tiktoken/fb374d419588a4632f3f557e76b4b70aebbca790"
```

评分时固定校验词表校验和，不临时联网。
- `node "$b/verify-repoqa-cosqa.mjs"` 检查去重、预算边界、截断和未知位置等语义。
  上游 `benchmarks/full-suite/verify.py` 可复算两套旧归档；仅复算已评分记录，不会重放历史搜索。

[SWE-bench Verified](SWE-VERIFIED.md) 使用独立的 Agent 端到端验证、成本统计和复现入口。
