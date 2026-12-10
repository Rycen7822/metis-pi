# Session Recall `toolSummary` Annotation & Ablation Benchmark

Reproducible offline annotation pipeline, full annotated `toolSummary` dataset (`535` sessions / `20,026` bash calls / `3,480` codemode bursts), and 4-arm `metis_session_recall` evaluation harness covering both **Hybrid (Bekko128 + FTS5)** and **Enhanced (Bekko128 + Blink + FTS5 + Fleet-Reranker-19M)**.

---

## 1. Directory Layout

```
benchmarks/session-recall-tool-summary/
├── data/
│   ├── annotations-bash.jsonl.gz      # Mode A: 20,026 purpose-oriented bash toolSummary annotations (517 sessions)
│   ├── annotations-codemode.jsonl.gz  # Mode B: 3,480 codemode bursts + 10,349 semantic phase groups (535 sessions)
│   └── manifest.json                  # SHA-256 checksums, counts, schema, annotator metadata
├── results/
│   ├── baseline-phase1-hybrid.json    # Phase 1 baseline (2-col FTS5 1.0:1.0)
│   ├── exp-pure-bm25.json             # Pure BM25 ablation (0.5:0.5 & 1.0:1.0, zero vectors/reranker/denoise)
│   ├── exp-hybrid-sweep.json          # 11-config Hybrid causal ablation
│   ├── exp-hybrid-finetune.json       # 4-config Hybrid fine-tune
│   └── exp-enhanced-verify.json       # 3-config Fleet-Reranker-19M end-to-end verification
└── scripts/
    ├── labeler_prompts.py             # Metis-compliant Mode A / Mode B prompts & anti-generic/outcome-leak validators
    ├── prepare_sessions.py            # Causal timeline builder (zero access to questions/evidence; strips original Bash.description)
    ├── annotate_summaries.py          # <=4 concurrency Pi CLI annotator with full causal history + rolling milestone brief + atomic resume
    ├── audit_annotations.py           # Coverage, anti-generic, outcome-leak, length & sample audit
    ├── build_pi_snapshots.py          # 4-arm Pi v3 JSONL snapshot builder (reads packed data/annotations-*.jsonl.gz by default)
    └── run_recall_ablation.py         # 4-arm metis_session_recall Hybrid & Enhanced evaluator
```

Raw third-party transcripts (`CodeMemo` and `nebius/SWE-rebench-openhands-trajectories`) are **not** bundled here; only our newly created `toolSummary` annotations (`1.94 MB` compressed) and reproducible scripts are checked into Git.

---

## 2. Quick Reproduction (Reusing Checked-In Annotations)

### Prerequisites
- Python 3.11+ (`pyarrow` required only if preparing the `dev-audit` parquet suite)
- Built `metis_session_recall` binary:
  ```bash
  CARGO_TARGET_DIR="$PWD/.work/cargo-target" cargo build --release \
    --manifest-path src/pi-session-recall/native/Cargo.toml
  ```
- Local semantic models (`BEKKO_DIR`, plus `BLINK_DIR` for `enhanced` mode; `fleet-reranker-19m` is already in `src/pi-session-recall/assets/models/fleet-reranker-19m/`)
- External source datasets:
  - `CODEMEMO_DIR`: path to `laynepro/codememo-benchmark` (`project_01_cli_tool`, `project_02_multi_repo_tool`, `project_03_memory_system`)
  - Optional `dev-audit`: `NEBIUS_PARQUET` (`trajectories.parquet`), `DEV_AUDIT_QUERIES` (`queries.jsonl`), `DEV_AUDIT_EVIDENCE` (`evidence.jsonl`)

### Step 1 — Prepare causal timelines (writes to `.work/session-recall-tool-summary/`)
```bash
python3 benchmarks/session-recall-tool-summary/scripts/prepare_sessions.py \
  --scope full \
  --codememo-dir "$CODEMEMO_DIR" \
  --nebius-parquet "$NEBIUS_PARQUET" \
  --dev-audit-queries "$DEV_AUDIT_QUERIES"
```
*(Pass `--suites codememo` if you only want to run `CodeMemo` without `pyarrow` / SWE-rebench.)*

### Step 2 — Audit checked-in annotations against prepared sessions
```bash
python3 benchmarks/session-recall-tool-summary/scripts/audit_annotations.py --scope full
```

### Step 3 — Build the 4-arm Pi v3 JSONL snapshots
```bash
python3 benchmarks/session-recall-tool-summary/scripts/build_pi_snapshots.py --scope full
```
Generates 4 arms under `.work/session-recall-tool-summary/snapshots/full/`:
1. `baseline_text_only` — plain user/assistant prose only
2. `commands_only` — prose + raw `toolCall` commands without `toolSummary`
3. `summary_plus_command` — prose + Mode A `toolSummary` + raw commands
4. `codemode_grouped` — prose + Mode B synthesized `codemode` scripts (`toolSummary` + inner `await toolSummary(...)` phase groups)

### Step 4 — Run the 4-arm Recall ablation (`BM25` / `Hybrid` / `Enhanced`)
```bash
python3 benchmarks/session-recall-tool-summary/scripts/run_recall_ablation.py \
  --scope full \
  --mode all \
  --bm25-weights 1.0,0.5,0.5 \
  --workers 4 \
  --codememo-dir "$CODEMEMO_DIR" \
  --dev-audit-queries "$DEV_AUDIT_QUERIES" \
  --dev-audit-evidence "$DEV_AUDIT_EVIDENCE" \
  --bekko-dir "$BEKKO_DIR" \
  --blink-dir "$BLINK_DIR"
```
*(Pass `--mode bm25` to run pure lexical BM25 only, `--mode hybrid` for Bekko+FTS5, or `--mode enhanced` for full Fleet-Reranker-19M.)*

---

## 3. Re-Running LLM Annotation From Scratch (Optional)

To regenerate annotations from scratch using Pi CLI (strict `<= 4` concurrency, full causal preceding history, automatic retry/bisection, atomic resume ledgers):

```bash
python3 benchmarks/session-recall-tool-summary/scripts/annotate_summaries.py \
  --scope full \
  --modes bash,codemode \
  --provider opencode-go \
  --model deepseek-v4.1-flash \
  --thinking high \
  --concurrency 4 \
  --bash-batch-size 30 \
  --codemode-batch-size 8 \
  --timeout 300
```

Then pass `--annotations-dir .work/session-recall-tool-summary/annotations` to `audit_annotations.py` and `build_pi_snapshots.py`.

---

## 4. Reference Results (Production Phase 2 Engine)

Production engine settings validated by this benchmark and shipped in `src/pi-session-recall/native/`:
- **3-column FTS5** (`prose_terms=1.0`, `summary_terms=0.70`, `command_terms=0.30`) + `chunks.is_tool` (`CACHE_SCHEMA = 8`)
- **Shell command denoising** (strip leading `cd ... &&`, heredocs, redirections, `| head/tail`, opaque `>=48`-char tokens) + **`codemode` sub-call distillation**
- **`TOOL_CHUNK_PRIOR = 0.80`** on tool chunks in Hybrid `fuse()` and Enhanced `shortlist()`
- **Adaptive single-session Hybrid cap** (`SINGLE_SESSION_HITS = 10`, `SINGLE_SESSION_LANE = 32`); `Enhanced` keeps `PER_SESSION_LANE = 8`

### End-to-End `Enhanced` (Bekko128 + Blink + FTS5 + Fleet-Reranker-19M, `enh_rate = 1.0`)

| Arm | CodeMemo `s@1` | CodeMemo `s@3` | CodeMemo `t@5` | CodeMemo `t@10` | CodeMemo `m_cov` | `dev-audit` `a@3` | `dev-audit` `m_a@3` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `baseline_text_only` (zero regression) | 0.7059 | 0.9020 | 0.4967 | 0.5294 | 0.4134 | 0.1736 | 0.1736 |
| `commands_only` | 0.6993 | **0.9085** | **0.5033** | **0.5425** | 0.4265 | **0.2039** | 0.2039 |
| `summary_plus_command` | 0.6928 | 0.9020 | **0.5033** | 0.5294 | 0.4150 | 0.1928 | 0.1928 |
| `codemode_grouped` | **0.7190** | 0.9020 | **0.5033** | 0.5229 | **0.4303** | 0.1680 | **0.4573** |

### Pure BM25 Control (`prose=1.0, summary=0.5, command=0.5`, zero vectors / reranker / denoise / `tool_prior`, `hits=3 / lane=8`)

| Arm | CodeMemo `s@1` | CodeMemo `s@3` | CodeMemo `t@5` | CodeMemo `t@10` | CodeMemo `t@all` | CodeMemo `m_cov` | `dev-audit` `a@3` | `dev-audit` `m_a@3` |
|---|---:|---:|---:|---:|---:|---:|---:|---:|
| `baseline_text_only` | 0.5948 | **0.8954** | **0.4118** | **0.4967** | **0.5229** | 0.4182 | 0.1543 | 0.1543 |
| `commands_only` | 0.5752 | 0.8758 | 0.3987 | 0.4706 | 0.5098 | 0.4106 | 0.1928 | 0.1928 |
| `summary_plus_command` | 0.5817 | 0.8562 | 0.3987 | 0.4641 | 0.4967 | 0.4008 | **0.1983** | 0.1983 |
| `codemode_grouped` | **0.6078** | 0.8693 | **0.4118** | **0.4967** | 0.5163 (`m=0.5229`) | **0.4225** | 0.1212 | **0.3719** |

### Hybrid (`PER_SESSION_HITS=3 / LANE=8` multi-session; `SINGLE_SESSION_HITS=10 / LANE=32` single-session)

| Arm | CodeMemo `t@5` | CodeMemo `t@10` | CodeMemo `t@all` | CodeMemo `m_cov` | `dev-audit` `a@3` | `dev-audit` `a@all` (`hits=10`) | `dev-audit` `m_a@all` |
|---|---:|---:|---:|---:|---:|---:|---:|
| `baseline_text_only` | 0.4183 | 0.4510 | 0.5098 | 0.4111 | 0.1625 | 0.4711 | 0.4711 |
| `commands_only` | 0.4183 | **0.4575** | 0.5098 | 0.4046 | **0.1901** | 0.3994 | 0.3994 |
| `summary_plus_command` | **0.4248** | **0.4575** | 0.5098 | 0.4068 | **0.1901** | 0.3719 | 0.3719 |
| `codemode_grouped` | 0.4183 | 0.4510 | 0.5098 | **0.4187** | 0.1488 | 0.4463 | **0.8815** |
