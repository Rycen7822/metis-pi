# Condense 性能基准

覆盖 `condense` TypeScript 管线、交互式 `context` + `context-view` 边界、Rust `metis_condense` 索引进程、以及 `metis_serve_ipc` / `BpeService` 的 RAM、CPU 与延迟回归基准。

## 运行方式

```bash
node --experimental-strip-types benchmarks/condense/bench.mjs
```

支持参数：

- `--json <path>`：将本次完整指标写入 JSON 文件（如 `.work/condense-bench-baseline.json`）。
- `--compare <path>`：与历史基线 JSON 对比并打印变化百分比。
- `--scale <small|default|large>`：切换规模（默认 `default`，约 5–15 秒跑完）。

## 基准维度

| 套件 | 覆盖路径 | 核心指标 |
| --- | --- | --- |
| **B1** | 交互式 `context` + `context-view` 热路径（50 轮 & 600 轮 + 大工具输出） | 单轮 p50/p95 延迟、CPU 时间、`SnapshotStore` 留存 `baseText` 字节与堆增量 |
| **B2** | `ToolCallIndexer` + `metis_condense`（同步、非索引追加后查询、`getRecordGroups`、`children`、`directoryPage`、`select()` 切分支、>4 MiB `readRecord`） | 各操作 p50/总耗时、`metis_condense` `VmRSS` |
| **B3** | `metis_serve_ipc` 4 MiB `condense_write_blob` + 双会话并发 `token_compare` / `token_count`（含 `L=2000` 长段） | 写 blob 吞吐/耗时、并发 BPE 延迟与 `VmRSS` |
| **B4** | TS 管线微基准（`applyChainCompressions`、`extractChainRecords`、`groupBatchesByMode`、`headPreview`、`jsonSizes.measure`、`projectArguments`、`projectionFingerprint`） | CPU/耗时、大对象分配开销 |
