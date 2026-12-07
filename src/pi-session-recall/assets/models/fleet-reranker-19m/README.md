# `models/fleet-reranker-19m/` · `fleet-reranker 19M` 模型包

本目录存放 **`fleet-reranker 19M`**（原训练代号 `ettin32-r128-codeboost03-1500`），是本仓库**唯一保存的重排模型**，由 `metis_session_recall` 原生引擎进程内直跑（零 Python、零 OpenVINO、零 ONNX Runtime）。

- **模型规模**：`19,186,689` 参数（`Ettin-32M` 10L/H384 主干 `12.69M` + `r=128` 分解词嵌入 `6.50M`）。
- **原生推理引擎**：零拷贝 `mmap` 加载 `scorer.fleetbin`，运行时 CPUID 三档自动分发：
  - **Arrow Lake / Lunar Lake+**：`AVX-VNNI-INT8`（`vpdpbssd`）+ `AVX-VNNI`（`vpdpbusd`）+ `AVX-NE-CONVERT`（`vcvtneeph2ps/vcvtneoph2ps`）；
  - **通用 x86-64**：`AVX2 + FMA + F16C`（`[-127, 127]` 零溢出位级等价点积回退）；
  - **保底路径**：纯标量 x86-64。
- **核心权重指纹**：`scorer.fleetbin` SHA-256 = `cdfc9fbb8d82db147a78691a1cd7a5f8b6e8b3f42713848cc76666fe96055417`（26.09 MiB，64 字节对齐；仅由训练集 240 对离线 SmoothQuant 折叠，`Wqkv`/`Wo`/`Wi` 全 K 分通道 INT8，`mlp.Wo` 64 维分组 INT8，词嵌入与 Layer 9 CLS-only 线性层保留 FP16）。
- **全量验证集精度（30,608 对 / 1,713 查询）**：`val_memory` `0.58583`（`+0.00116`, `r=0.99985`）、`val_code_k24` `0.61731`（`+0.00131`, `r=0.99980`）、`val_extra` `0.66798`（`-0.00016`, `r=0.99977`），三集 Macro `0.62371`（高于 FP16 无损基线 `+0.00077`）。

## Core Ultra 7 265K 性能对比（原生 `fleet_engine` vs OpenVINO）

- **K16+K64 同口径热态（60 请求 / 4,800 对，关闭去重）**：
  - OpenVINO `fp32:8`：`56.5 p/s`，`mean 1416.2 ms`（`mem p50 394.8 ms` / `code p50 2318.0 ms`），`model_load 329.6 ms`，`RSS 1137.7 MB`
  - OpenVINO `bf16:8`（原默认）：`79.7 p/s`，`mean 1003.3 ms`（`mem p50 338.3 ms` / `code p50 1574.7 ms`），`model_load 373.6 ms`，`RSS 795.6 MB`
  - OpenVINO `bf16:16`：`102.3 p/s`，`mean 782.4 ms`（`mem p50 247.4 ms` / `code p50 1120.5 ms`），`model_load 340.0 ms`，`RSS 766.4 MB`
  - **随包原生 `VNNI-SQ-mwo64`（8t / 16t / 单批 80 对）**：**`581.6` / `715.8`（冷睿频 `790.9`）/ `818.0 p/s`**（相对 OV BF16:8 提速 **`7.3×–10.3×`**），`mean 137.6 / 111.8 / 97.8 ms`（16t `mem p50 36.8–41.3 ms` / `code p50 159.9–179.7 ms`），`model_load 0.8–1.4 ms`，`RSS 100–131 MB`
- **冷启动单次 K16+K64 请求端到端（与 OpenVINO FP32 输出完全一致）**：
  - `memory`：OpenVINO `bf16:8` `1143.8 ms`（`fp32:8` `1330.7 ms`）→ 原生 `VNNI-SQ-mwo64` 16t **`83.7 ms`**（**`13.7×` / `15.9×`**）
  - `code`：OpenVINO `bf16:8` `2074.8 ms`（`fp32:8` `3011.4 ms`）→ 原生 `VNNI-SQ-mwo64` 16t **`128.0 ms`**（**`16.2×` / `23.5×`**）
- 完整微架构细节与三档 ISA 测试数据见原生引擎目录文档（`src/pi-session-recall/native/src/fleet/README.md`）。

## 文件清单

| 文件 | 说明 |
|---|---|
| `scorer.fleetbin` | 26.09 MiB 64 字节对齐零拷贝原生权重包（`FLTR19M` v1，SmoothQuant `VNNI-SQ-mwo64`） |
| `manifest.json` | 完整模型元数据与全文件 SHA-256 校验清单 |
| `parameters.json` | 68 个训练张量 1-to-1 绑定核验报告 |
| `config.json` / `tokenizer.json` / `tokenizer_config.json` | 固定 Ettin 分词器与模型配置 |
| `official_five_results.json` | 8,096 题五套官方基准 **5/5 ALL PASS** 完整回执 |
