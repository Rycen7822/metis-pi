# Benchmarks

| 工具 | 用途 |
|---|---|
| [Condense 性能基准](condense/README.md) | 覆盖 TS `condense` 管线、交互式 `context` + `context-view` 边界、Rust `metis_condense` 与 `metis_serve_ipc` BPE 的 RAM / CPU / 延迟可复现基准。 |
| [统一检索与 Agent benchmark](unified-retrieval/README.md) | 七套检索题（2,421 题）对照 Metis Semantic、Semble、sgrep、zvec-grep；另有 SWE-bench Verified 50 题的离线导出与回放。 |
| [Semantic 性能基准](semantic/README.md) | RepoQA、CoSQA 和 EverTrace 的独立整库构建、冷暖延迟与资源门槛，不混入多引擎统一检索成绩。 |
| [Session Recall `toolSummary` 基准](session-recall-tool-summary/README.md) | 535 会话（20,026 `bash` / 3,480 `codemode` bursts）的 `toolSummary` 标注数据集、标注管线与 4-Arm Hybrid/Enhanced 消融评测。 |

运行代码随 Git 分发。还原、运行所生成的真实数据和结果保存在本地，不随 Git 或 Pi 安装包分发。
