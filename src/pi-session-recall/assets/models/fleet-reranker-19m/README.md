# `models/fleet-reranker-19m/` · `fleet-reranker 19M` 模型包

本目录存放 **`fleet-reranker 19M`**（原训练代号 `ettin32-r128-codeboost03-1500`），是本仓库**唯一保存的模型**。

- **模型规模**：`19,186,689` 参数（`Ettin-32M` 10L/H384 主干 `12.69M` + `r=128` 分解词嵌入 `6.50M`）。
- **默认推理配置**：OpenVINO **BF16 / 8 线程**（非 BF16 CPU 自动回退 **FP32 / 8 线程**；需要与 8,096 官方终验逐位一致时切 `--precision fp32`）。
- **核心权重指纹**：`scorer.onnx` SHA-256 = `3277552b5fb83bc4bcebf34f42bed0befb15810875219176c0adc295baae337e`（74.4 MB，opset-18 FP32 自包含图，已通过反折叠校验与 OpenVINO FP32 最大归一偏差 `< 6.8e-7` 核验）。

## 文件清单

| 文件 | 说明 |
|---|---|
| `scorer.onnx` | 19.19M `r=128` 自包含 ONNX 计算图（输入 `input_ids`, `attention_mask`；输出 `logits`） |
| `manifest.json` | 完整模型元数据与全文件 SHA-256 校验清单 |
| `parameters.json` | 68 个训练张量 1-to-1 绑定核验报告 |
| `config.json` / `tokenizer.json` / `tokenizer_config.json` | 固定 Ettin 分词器与模型配置 |
| `official_five_results.json` | 8,096 题五套官方基准 **5/5 ALL PASS** 完整回执 |
| `cpu_bench_265k.json` | Intel Core Ultra 7 265K 同场头对头 CPU 延迟/RSS 实测回执（BF16 `1.98×`） |
| `bf16_parity_receipt.json` | 25,780 对全量三面板 BF16 vs FP32 一致性回执（`pearson_r = 0.999955`） |
