# zvec-grep 四个检索套件的接入

上游锁定在 `08e93f17a517a6bfa2babfe41de86daf62e8a7e4`。题目、相关性标注和语料版本均来自 [zg-retrieval](../../references/zvec-grep/benchmarks/zg-retrieval/README.md)，不把 PR 机器人表格当作原始数据。

- [zvec.mjs](zvec.mjs) 调用上游 `loadSuite` / `loadPilot` 校验并加载题目和标注。输入导出时只把原始查询放入 queries 文件；执行适配器只收到对应 scope 和匿名请求号，不会收到标注或源位置。
- **SWE-QA20** 使用当期 PR 的 QA 诊断分，不混入另一套历史 files-v1 宏平均分。上游单次查询评分器保留完整行范围包含和单行边界的不确定性。 17 题可诊断评分，3 道争议题标为不可评分，无一题宣称是正式 Entity 总分。
- **Quarry、BEIR、DuRetrieval** 的 File 指标使用上游原始正例路径、原生排名和公开文件评分函数。Entity 指标使用已核实的证据片段；Quarry 是固定修改前提交中的函数，中文套件是答案证据，SciFact 是备选证据组。少一个字节不算完整；一次结果没有确定字节位置，若能影响分数则该指标为 null，而非自动命中或 miss。
- [vendor/zg-scorer.mjs](vendor/zg-scorer.mjs) 是上游 entities.mjs 的实体副本，只调整相对 import，额外导出上游已有的单次评分函数（[许可证](vendor/zvec-grep.LICENSE)）。这样可计算单次或用户指定的重复数，**不用伪造五次调用**。资格状态沿用上游：诊断不变正式；20 道 BEIR 的 File 都计分，其中 14 道有已建立的 Entity Gold。
- 文档实际物化调用上游校验下载哈希的准备程序，并核实有标注的源码/字节区间。不同 ArguAna 查询有彼此独立的语料，各自剔除自身文档。全文材料和标注不混装。Git 语料从固定 commit 对象导出。各产品二次发现、分块与排序仍是被测系统的一部分。
- 原协议是 Rust MCP、全文/向量/混合、每题每模式五次，另可记录索引和召回阶段。统一入口测**系统的最终 Top‑10 检索质量**，并不复刻固定模式顺序、stage trace 或 CI 时延。若要复现原 CI 的 stage trace，请直接用上游 runner。比较时只读同题同分母的一行，不跨题库比较绝对数值。

可运行的口径检查：`node benchmarks/unified-retrieval/verify-zvec.mjs`。
