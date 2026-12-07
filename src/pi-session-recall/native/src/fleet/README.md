# `fleet_engine` · `fleet-reranker-19m` 原生 CPU 推理引擎

本目录存放内置于 `metis_session_recall` 的极轻 C 推理引擎（零 Python、零 OpenVINO、零 ONNX Runtime、零 `libgomp`），通过零拷贝 `mmap` 直接读取 64 字节对齐的 `scorer.fleetbin` 权重并在进程内完成 `fleet-reranker-19m`（`Ettin-32M` 10L/H384 + `r=128` 分解词嵌入，`19,186,689` 参数）重排。

## 文件与运行时三档分发

| 文件 | 职责 |
| :--- | :--- |
| `fleet_engine.h` | C FFI 接口（`fleet_load_tier` / `fleet_free` / `fleet_score_ragged` / `fleet_info` / `fleet_detect_tier`） |
| `fleet_engine.c` | `mmap` 加载与边界校验、CPUID/XGETBV 检测、持久化无锁 work-stealing 线程池、纯标量回退路径 |
| `fleet_kernels_impl.h` | 通过 GCC `__attribute__((target(...)))` 双次展开的 SIMD 微内核（保证全部热路径内联） |

整体按基线 `-march=x86-64` 编译（`glibc <= 2.39`），运行时自动选择三档内核：

1. **Tier 3 — Arrow Lake / Lunar Lake+**（`arrowlake-vnni-i8-neconv`）：`AVX2 + FMA + F16C + AVX-VNNI + AVX-VNNI-INT8 + AVX-NE-CONVERT`，`6×16` 零溢出微内核（`vpdpbssd`、`vpdpbusd`、`vcvtneeph2ps`/`vcvtneoph2ps`）+ 逐头 VNNI Attention + L0/L1 融合 `Wi+GeGLU(A&S 7.1.27)+Quant` + Layer 9 CLS-only 精确裁剪。
2. **Tier 2 — 通用 x86-64**（`avx2-fma-f16c`）：`AVX2 + FMA + F16C`，复用同一份 `scorer.fleetbin`，使用 `[-127, 127]` 零溢出 `vpabsb + vpsignb + vpmaddubsw + vpmaddwd` 位级等价 `dot4` 与精确 FP32 Attention。
3. **Tier 1 — 保底路径**（`scalar`）：纯标量 C 实现，零 SIMD 假设。

---

## 测试环境与硬件基线

- **CPU**：Intel Core Ultra 7 265K（Arrow Lake-S，20 物理核 = 8 Lion Cove P 核 + 12 Skymont E 核，无超线程，30 MiB L3），WSL2 Linux x86-64。
- **裸指令集算力实测**（`bench_isa`）：
  - 单 P 核：FP32 FMA `150.0 GF/s` vs `AVX-VNNI-INT8`（`vpdpbssd`）`559.9 GOPS/s`（`3.73×`）；
  - 8 线程：`1,162.8 GF/s` vs `3,855.2 GOPS/s`（`3.32×`）；
  - 20 线程：`2,107.6 GF/s` vs `4,850.1 GOPS/s`（`2.30×`）。
- **单 P 核实测内核利用率**：`Wqkv` 达 `533.1 GOPS/s`（硬件峰值 **95.2%**），`mlp.Wo` 达 `555.0 GOPS/s`（硬件峰值 **99.1%**）。
- **OpenVINO 对照基线**：OpenVINO `2025.4.1` + Python 3.12（`tokenizers 0.23.3`, `numpy 2.2.6`），运行 FP16 权重存储的 `scorer.onnx`（`37.78 MiB`，`fleet_reranker.eval.bench_cpu` 隔离进程基准）。
- **默认随包权重**：`scorer.fleetbin`（`VNNI-SQ-mwo64`，`26.09 MiB`，SHA-256 `cdfc9fbb8d82db147a78691a1cd7a5f8b6e8b3f42713848cc76666fe96055417`；仅用 `train_*` 240 对离线 SmoothQuant 折叠，零验证集泄漏）。

---

## 一、100% 全量验证集精度对比（30,608 对 / 1,713 查询）

在全部三个留出验证分片上评测：`val_memory`（913q / 14,608 对，均值 `119.4 tok`）、`val_code_k24`（400q / 9,600 对，均值 `273.9 tok`）、`val_extra`（400q / 6,400 对，均值 `34.5 tok`）。

| 权重方案 | 磁盘体积 | `val_memory` `nDCG@10` (`Δ`, `r`) | `val_code_k24` `nDCG@10` (`Δ`, `r`) | `val_extra` `nDCG@10` (`Δ`, `r`) | **三集 Macro `nDCG@10`** | 16t 吞吐 (`mem / code / ext`) |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: |
| Native `FP16-NE`（纯无损基线） | `36.90 MiB` | `0.58468` (基准) | `0.61600` (基准) | `0.66815` (基准) | **`0.62294`** | `413 / 167 / 1,318 p/s` |
| **Native `VNNI-SQ-mwo64`（随包默认）** | **`26.09 MiB`** | **`0.58583`** (`+0.00116`, `0.99985`) | **`0.61731`** (`+0.00131`, `0.99980`) | `0.66798` (`-0.00016`, `0.99977`) | **`0.62371` (`+0.00077`)** | `1,175 / 519 / 4,557 p/s` |
| Native `VNNI-SQ-Full`（全 K 极限档） | `25.99 MiB` | `0.58421` (`-0.00046`, `0.99982`) | `0.61331` (`-0.00269`, `0.99975`) | `0.67110` (`+0.00295`, `0.99970`) | `0.62287` (`-0.00007`) | `1,309 / 499 / 4,560 p/s` |

> **三档 ISA 运行时一致性**（`cargo test --release --test rerank`，同一份 `scorer.fleetbin`）：短序列（`<48 tok`）上 `AVX2` 与 `ArrowLake` 输出逐位一致（`[7.21182, 2.1082926]`），`Scalar` 为 `[7.2118216, 2.1004908]`；长序列（`>=48 tok`）上 `Scalar = 7.439715`、`AVX2 = 7.4259524`、`ArrowLake = 7.4027095`。

---

## 二、同口径 K16+K64 热态吞吐、延迟与内存对比（OpenVINO vs 原生引擎）

完全对齐 `fleet_reranker.eval.bench_cpu` 负载：60 请求（30 `memory_k16_k64` + 30 `code_k16_k64`，每请求 16 + 64 = 80 对，共 **4,800 对**，warmup = 6，**关闭候选去重**）。

| 引擎与配置 | 吞吐 (`pairs/s`) | 相对 OV BF16:8 | 全请求 `mean / p50 / p95` | `memory_k16_k64` `mean / p50 / p95` | `code_k16_k64` `mean / p50 / p95` | 加载 (`tok + model`) | 峰值 RSS |
| :--- | :---: | :---: | :---: | :---: | :---: | :---: | :---: |
| OpenVINO `fp32:8` (Python) | `56.5 p/s` | `0.71×` | `1416.2 / 1945.4 / 2604.8 ms` | `502.7 / 394.8 / 1285.0 ms` | `2329.7 / 2318.0 / 2744.9 ms` | `68.1 + 329.6 ms` | `1137.7 MB` |
| OpenVINO `bf16:8` (Python 默认) | `79.7 p/s` | `1.00×` | `1003.3 / 1274.0 / 1785.9 ms` | `419.6 / 338.3 / 1021.5 ms` | `1587.0 / 1574.7 / 1938.7 ms` | `81.5 + 373.6 ms` | `795.6 MB` |
| OpenVINO `bf16:16` (Python) | `102.3 p/s` | `1.28×` | `782.4 / 1011.5 / 1645.6 ms` | `308.5 / 247.4 / 651.4 ms` | `1256.3 / 1120.5 / 1820.5 ms` | `73.9 + 340.0 ms` | `766.4 MB` |
| Native `FP16-NE` (16t, 无损, 2-call) | `264.4–279.5 p/s` | `3.32×–3.51×` | `286.3–302.5 / 392.3–416.9 / 500.4–545.1 ms` | `114.3–119.0 / 109.8–117.8 / 157.6–161.7 ms` | `458.2–486.1 / 463.7–474.1 / 509.4–556.7 ms` | `55.3–61.5 + 1.0–1.3 ms` | `137.6 MB` |
| **Native `VNNI-SQ-mwo64` (8t, 同线程)** | **`581.6 p/s`** | **`7.29×`** | `137.6 / 180.1 / 253.6 ms` | `53.2 / 52.9 / 66.1 ms` | `221.9 / 222.7 / 262.3 ms` | `55.6 + 0.80 ms` | **`100.4 MB`** |
| **Native `VNNI-SQ-mwo64` (16t, 随包默认)** | **`715.8 p/s`** *(冷睿频 `790.9`)* | **`8.98×`** *(`9.92×`)* | `111.8 / 150.1 / 202.3 ms` *(冷睿频 `101.2 / 130.3 / 190.1`)* | `42.3 / 41.3 / 56.3 ms` | `181.3 / 179.7 / 225.2 ms` | `58.2 + 1.29 ms` | **`128.8 MB`** |
| **Native `VNNI-SQ-mwo64` (16t, 单批 80 对)** | **`818.0 p/s`** | **`10.26×`** | `97.8 / 132.1 / 181.2 ms` | `36.4 / 36.8 / 43.1 ms` | `159.2 / 159.9 / 187.6 ms` | `58.4 + 1.42 ms` | `130.5 MB` |
| Native `VNNI-SQ-Full` (8t, 2-call) | `594.7–607.1 p/s` | `7.46×–7.61×` | `131.8–134.5 / 178.3–180.9 / 241.9–247.6 ms` | `51.9–52.5 / 51.5–52.4 / 63.2–65.3 ms` | `211.6–216.5 / 211.7–212.7 / 244.7–260.3 ms` | `57.4–58.9 + 0.7–0.8 ms` | `100.4 MB` |
| Native `VNNI-SQ-Full` (16t, 2-call / 单批) | `777.8–808.7` / `788.3–817.5 p/s` | `9.75×–10.25×` | `97.9–102.9 / 129.2–140.5 / 184.9–192.1 ms` | `34.8–39.0 / 33.7–38.7 / 41.7–52.7 ms` | `159.8–166.9 / 156.5–169.8 / 188.6–209.3 ms` | `54.4–59.5 + 1.1–1.3 ms` | `128.0–130.5 MB` |

> 注：稳态成绩紧接 30,608 对连续 16 核高负载之后测得，冷睿频状态下吞吐高约 4%–10%；生产路径中 `metis_session_recall` 默认合并 `reference + wide` 为单批并对重复候选文本精确去重（与 OpenVINO 逐对评分数学等价）。

---

## 三、冷启动单次请求端到端对比（含进程拉起、加载、分词、评分、预算裁剪、退出）

在真实 Metis K16+K64 线协议负载下运行 3 次取中位数，全部配置均验证超 512 token 退出码一致且最终输出 `{"ids","tokens","cap"}` 与 OpenVINO FP32 **100% 完全一致**：

| 场景 | Python OpenVINO `fp32:8` | Python OpenVINO `bf16:8` | Native `FP16-NE` 16t | **Native `VNNI-SQ-mwo64` 16t** | Native `VNNI-SQ-Full` 16t |
| :--- | :---: | :---: | :---: | :---: | :---: |
| `memory_wire_k16_k64` | `1330.7 ms` | `1143.8 ms` | `116.2 ms` (`9.8×` vs BF16) | **`83.7 ms`（`13.7×` vs BF16 / `15.9×` vs FP32）** | `88.5 ms` (`12.9×` vs BF16) |
| `code_wire_k16_k64` | `3011.4 ms` | `2074.8 ms` | `230.4 ms` (`9.0×` vs BF16) | **`128.0 ms`（`16.2×` vs BF16 / `23.5×` vs FP32）** | `124.3 ms` (`16.7×` vs BF16) |

- **随包 `metis_session_recall --check-reranker` 冷启动端到端实测**：**`87.2 ms`**（含 `26.09 MiB` `scorer.fleetbin` + 元数据全文件 SHA-256 校验、Ettin 分词器加载、`mmap` 映射及 2 对冒烟评分，`threads=16`，`isaTier=arrowlake-vnni-i8-neconv`）。
- **构建与验证命令**：`npm run build:recall`（重新编译并校验证书/ABI/冒烟）、`cargo test --release --locked --manifest-path src/pi-session-recall/native/Cargo.toml`（含三档 ISA 一致性测试）。
