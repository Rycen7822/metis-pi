# SWE-bench Verified：Agent 端到端轨道

使用 sgrep 已发表研究中的 **50 个任务、12 个仓库**，不是官方 500 题排行榜。
每个配置每题两次，共 8 个配置 × 50 × 2 = 800 次；同一个 GPT‑6 Luna Agent 自行选择搜索查询，按任务配对，使用官方补丁/测试评分。
这里衡量的是修复任务的解题率与 API 成本，不是给定查询的 Hit@K。

```bash
b=benchmarks/unified-retrieval
node "$b/bench.mjs" sources
node "$b/bench.mjs" list --suite swe-verified
node "$b/bench.mjs" list --suite swe-verified --take 1 --queries
node "$b/bench.mjs" export --suite swe-verified --out my-agent-inputs
node "$b/bench.mjs" replay --suite swe-verified
node "$b/bench.mjs" prepare --suite swe-verified --out my-unique-study
```

- **导出**：`data/manifests/v2-swe-verified/` 只有任务 ID、仓库、基础提交、镜像、题面和难度。
  程序会校验固定提交、冻结文件哈希，并核对 Agent 和 evaluator 的 50 个任务身份。官方参考补丁、隐藏测试、评分脚本和 hints 不进入导出。
- **离线回放**：从上游 attempts/searches CSV 重算全 800 条的分母、官方已记录的 grading 结果、平均 API 成本、失败和超时，
  再与已发布汇总核对。Jevgrep 缺计费回执时按下界显示；两个 CK 配置的准备失败和 ColGrep agent 搜索超时不会从分母中删除。
  回放不包含原始 Agent 对话与补丁，不重新执行 grader；配对置信区间是已发布的结果，未重做 bootstrap。
- **准备复现**：调用上游冻结的 `prepare_run.py`，在私有目录 `workbench/swe-verified/<ID>/harness/` 写一份带新命名空间的本地副本（相对于 `data/`）。
  这是 evaluator 工作区，**不要作为 Agent 的 cwd 或上下文**。不会访问云、读取 API keys 或创建任何付费资源。
- **新运行**：只有按[上游运行说明](../../references/sgrep/benchmarks/README.md#swe-bench-verified-october-13)，
  显式配置独立 Modal/OpenAI/TypeSafe 资源、确认版本和预算、完成控制实验后，才在上述副本中运行官方历史 runner。
  统一入口的 `run --suite swe-verified` 明确拒绝启动付费实验。已发布的 E2E 使用 sgrep `b144e7b`，不是当前 reference HEAD。

[冻结评测协议](../../references/sgrep/benchmarks/swe-bench/harness/PROTOCOL.md) ·
[历史原生 runner](../../references/sgrep/benchmarks/swe-bench/harness/run_benchmark.py) ·
[原始发布汇总](../../references/sgrep/benchmarks/swe-bench/results/analysis.json)
