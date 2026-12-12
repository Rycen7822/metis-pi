# metis-pi

**English** | [简体中文](README.zh-CN.md)

A full-featured, high-performance coding agent built for long-horizon engineering — based on Pi. **Metis 1.1.1 targets Pi 1.10.0 only**; Node.js **22.19.0+** is required.

![Metis-Pi v1.1.1 System Architecture](docs/assets/architecture.svg)

## Installation

```bash
pi install git:git@github.com:Rycen7822/metis-pi.git
# Local development: npm install, then pi install .
```

Install or update Pi 1.10.0 before installing Metis; older SDKs are not supported. On a managed Pi 1.10.0 installation, normal Git/npm installation and `pi update --extensions` apply the bundled [SDK patches](sdk-patches/pi-1.10.0/README.md) and register the `metis` binary next to `pi` (Linux x64 and Windows x64). Run `metis` to launch the native Rust TUI, or continue using `pi` with the `metis-pi` theme for the classic frontend.

Metis switches releases atomically and keeps the immediately previous release for rollback. Exit and restart running `pi`, `metis`, and native helper processes after an update — `/reload` reloads extensions only and cannot replace the SDK or executables. Unmanaged layouts and other Pi versions are left untouched.

Disable conflicting standalone providers first: `@howaboua/pi-codex-conversion`, `pi-web-access`, `pi-session-recall`, `@narumitw/pi-lsp`, and agent-stuff's BTW/commit/github/uv resources. Original files and sessions are retained; see [managed extensions](docs/features/managed-plugins.md) and [LSP](docs/features/lsp.md). Individual entries can be disabled via Pi package filters, e.g. `"extensions": ["-extensions/goal.ts"]`. The [feature manual](docs/README.md) is currently in Chinese.

## Usage (`metis` Native Rust TUI)

```bash
metis                        # Start a new interactive session in the Rust TUI
metis -r                     # Open the instant local session picker (.v1.idx)
metis -c                     # Continue the most recent session in this directory
metis --model <provider/id>  # Pass standard Pi flags directly
metis -p "explain this repo" # Non-interactive flags pass through to Pi CLI
```

- **Drop-in `pi` CLI routing**: Interactive TTY launches open the prebuilt Rust fullscreen TUI (`Linux x64` / `Windows x64`) over a headless Node host. Non-interactive invocations (`-p`/`--print`, `--mode rpc|json`, `--export`, `--list-models`, `-h`/`--help`, subcommands such as `install`/`update`/`auth`/`mcp`/`config`, or piped stdio) pass directly through to the paired `pi` CLI with zero TUI escape sequences.
- **Zero-Node boot & `/hibernate`**: `metis -r` opens the local session picker in milliseconds without waiting for Node and prewarms the host in the background. Run `/hibernate` anytime to shut down the Node host (`0 MiB` idle Node RAM) while keeping the terminal UI and history open; your next message wakes and reconnects automatically.
- **Native panels & rich terminal UX**: Built-in Rust panels power `/providers`, `/usage`, `/context`, `/goal`, `/btw`, `/mcp`, `/metis-subagents`, `/pruner settings`, and `ask_user_question` modals (third-party Pi extensions stay supported via `ExtRenderHost`). Type `@` for local fuzzy file search via `metis_search_daemon`; LaTeX, Mermaid, Kitty graphics, and exact logical-text selection copy (restoring GFM tables as Markdown) work out of the box.
- **Shortcuts & classic fallback**: Run `/hotkeys` to view active bindings, `/tree` to switch branches, and `/debug` for native TUI/session diagnostics (`Ctrl+C` copies when a selection is active; `Ctrl+O` / `Ctrl+T` / `Ctrl+End` toggle tool output, thinking, and jump to latest). Use `metis --tui-mode regular` or run `pi` directly (with the `metis-pi` theme) if you need native terminal scrollback or the classic frontend.

## Features

### Native Rust TUI & Interface

| Feature | Behavior |
| --- | --- |
| [Native Rust TUI (`metis`)](docs/architecture.md) | Prebuilt Rust terminal client over a headless Node host (Linux x64 / Windows x64), local `.v1.idx` binary session index for large histories, and `/hibernate` to stop the Node host while keeping the terminal UI open. |
| [Tool transcripts & thinking](docs/features/display.md) | Compact builtin tool rows, exploration groups, streaming `write` previews/diffs, and [auto-folded thinking blocks](docs/features/display.md#思考块) with live timers and left/right-click peek/expand; third-party renderers stay native. |
| [Composer & status](docs/features/interface.md#输入区) | Slash/arg completion, mouse/keyboard selection and range delete, model/context bar, Working phases, live/calibrated output speed, usage, and uncommitted Git status. |
| [Selection copy](docs/features/selection-copy.md) | Fullscreen application selections recover logical source text and copy rendered GFM tables as Markdown tables; unverifiable content falls back to native extraction. |
| [Long histories](docs/features/interface.md#全屏历史与留白) | Up to 5,000 retained display lines with paging and derived-cache release; original JSONL records remain intact. |

### Long-Horizon Autonomy & Context

| Feature | Behavior |
| --- | --- |
| [Goals (`/goal`)](docs/features/goal.md) | Persistent objectives with inline `GoalContract` / `/goal draft`, cross-turn continuation, timers/budgets, unbypassable shell quality gates (`/goal gate`), read-only supervisor Judge (`/goal judge`), loop guards, and active-only `update_plan`. |
| [Subagents](docs/subagents/native.md) | Durable native Pi child agents with deferred codemode tools, questions, and completion wakeups; accepted tasks survive parent exit. Requires Python 3.11+ and one active subagent provider. |
| [Condense (`/pruner`)](docs/features/condense.md) | Archives original tool output in `metis_condense`, projects summaries into requests, and recalls originals via `context_tree_query`; automatic pruning and idle compaction are opt-in. |
| [Compaction](docs/features/codex-compaction.md) | Encrypted remote checkpoints for OpenAI/Codex with cross-model recovery, opt-in local structured handoff (`[ContextCompaction]`), and [active-tool preservation](docs/features/tool-discovery.md#压缩边界工具保留) across compaction boundaries. |
| [BTW & questionnaires](docs/features/managed-plugins.md#btw-旁路对话) | `/btw` side conversations reusing current Pi model/auth with optional summary handoff, plus interactive [`ask_user_question`](docs/features/ask-user-question.md) questionnaires. |
| [Usage & context panels](docs/commands.md) | `/usage` incremental usage/cost breakdown and `/context` read-only 13-category token breakdown with extension injection attribution (native panels in `metis`, text summaries in `pi`). |

### Local Search & Session Memory

| Feature | Behavior |
| --- | --- |
| [Neural Search](docs/features/neural-search.md) | Deferred `neural_search` via `tool_search`: out-of-process `fff-core` path/content daemon (`metis_search_daemon`) and Linux x64 CPU semantic search (`Blink-Code-16M` + `Bekko128` + Guarded A rerank). |
| [Session Recall](docs/features/managed-plugins.md#会话检索) | Deferred `session_recall`: literal JSONL search, local BM25 + `Bekko128` hybrid search, and zero-Python enhanced reranking (shared `Blink-code-16M` + bundled native `fleet-reranker-19m`, `25/50/25` fusion, `40/40/20` 3-lane fallback on `>512`-token queries). |

### Engineering Toolchain & Providers

| Feature | Behavior |
| --- | --- |
| [Execution & Action Fusion](docs/execution.md) | In-place enhanced `bash` / `powershell` with interactive PTY (`tty: true`) and background sessions (`timeout` / `session_id` / `stdin` / `kill`, backed by `metis_exec_bridge`), plus `edit`/`write` [`then_run`](docs/features/action-fusion.md) post-mutation commands retaining separate statuses, diffs, and logs. |
| [LSP, MCP & Web Access](docs/features/lsp.md) | Direct `lsp` diagnostics/fix (`write: true` to apply), opt-in lazy [MCP](docs/configuration.md#mcp) with cached discovery and native OAuth/CLI, and [`web_access`](docs/features/managed-plugins.md#网页访问) backed by `metis_web_worker`. |
| [Providers & model catalog](docs/commands.md) | `/providers` custom LLM provider workbench with endpoint probing and `models.dev` metadata sync, plus [OpenAI / `openai-codex` catalog refresh](docs/configuration.md#模型目录与预热). |
| [Skills & dynamic agents](docs/features/skills.md) | Multi-skill expansion, bundled `ast-grep`/`commit`/`github`/`uv` skills, and [provider/model-scoped global instructions](docs/features/dynamic-agents.md). |

Preferences live in global `~/.pi/agent/metis-pi.toml` (or `PI_CODING_AGENT_DIR`); project-level overrides are not supported. `/metis-config init` writes missing defaults and the [parameter guide](metis-pi-config.md) without rewriting existing settings. Edit existing TOML directly; omitted fields use [package defaults](metis-pi.toml). LSP JSON migration is manual; restart the subagent daemon after backend changes. `[appearance] enabled = false` disables display only. Pi keeps its model/theme/package/trust/MCP credential files. See [configuration](docs/configuration.md) and [command reference](docs/commands.md).

## Benchmarks

### Resume Latency (`metis -r` vs Stock Pi 1.8.0)

Measured in the same `140×40` Linux PTY with the same Node runtime and the same 4-session directory (~1.58 GB total, including a 1.15 GB / 48,201-message session and a 23 MB / 926-message session; 3 warm runs per case). Metis ran with its full extension suite enabled; stock upstream Pi 1.8.0 ran with `--no-extensions --no-skills --no-prompt-templates --no-themes`.

| Stage | Metis (`metis -r`, full extensions) | Stock Pi 1.8.0 (zero extensions) | Speedup |
| --- | --- | --- | --- |
| Command launch → first byte | `1.2–1.8 ms` | `150–159 ms` | ~100× |
| Command launch → full 4-session list visible | **`3.2–4.3 ms`** (~3.6 ms) | **`6,218–6,617 ms`** (~6.3 s) | **~1,700×** |
| Select **1.15 GB** session → first TUI frame | **`140–150 ms`** | **`3,702–3,989 ms`** (~3.9 s) | **~26×** |
| Select **1.15 GB** session → fully ready (0s / 1.5s picker pause) | **`486–488 ms`** (cold `855 ms`) / **`350–359 ms`** | **`3,702–3,989 ms`** (~3.9 s) | **8×–11×** |
| **End-to-end (1.15 GB session, excluding human pause)** | **`~0.49 s`** (cold `~0.86 s`) | **`~10.2 s`** | **~21×** |
| Select **23 MB** session → first TUI frame | `308–320 ms` | `334–354 ms` | ~1.1× |
| Select **23 MB** session → fully ready (0s / 1.5s picker pause) | `643–646 ms` / **`329–348 ms`** | `334–354 ms` | ~1× after prewarm |
| **End-to-end (23 MB session, excluding human pause)** | **`~0.65 s`** | **`~6.6 s`** | **~10×** |

During a normal pause on the `-r` picker (e.g. 1.5s while choosing a session), Metis prewarms the Node host in the background so full readiness completes ~10–210 ms after the local Rust frame renders.

### Session Recall Reranker (`fleet_engine` Native vs OpenVINO)

Measured on the same Intel Core Ultra 7 265K (Arrow Lake-S, 20 physical cores, WSL2 Linux x64) running `fleet-reranker-19m` on the identical K16+K64 workload (60 requests / 4,800 pairs: 30 memory + 30 code, warmup = 6, deduplication disabled). The bundled native C/Rust engine (`scorer.fleetbin`, `26.09 MiB`, zero Python/OpenVINO) dispatches at runtime across Arrow Lake (`AVX-VNNI-INT8` + `AVX-NE-CONVERT`), universal `AVX2+FMA+F16C`, and scalar fallback, with **zero ranking loss** across all 30,608 held-out validation pairs (`nDCG@10` macro `0.62371` vs lossless FP16 `0.62294`, `+0.00077`; `r ≥ 0.99977` on every split). See [engine benchmarks](src/pi-session-recall/native/src/fleet/README.md) for full tables.

| Metric | Native `fleet_engine` (`VNNI-SQ-mwo64`) | OpenVINO `bf16:8` (default) | OpenVINO `fp32:8` | Speedup / Reduction vs OV `bf16:8` (`fp32:8`) |
| --- | --- | --- | --- | --- |
| Hot K16+K64 throughput (8t / 16t / single-batch 80) | **`581.6` / `715.8` (cold turbo `790.9`) / `818.0 p/s`** | `79.7 p/s` (`16t`: `102.3 p/s`) | `56.5 p/s` | **7.3× / 9.0×–9.9× / 10.3×** (**10.3×–14.5×**) |
| Hot K16+K64 mean latency (16t, 2-call / single-batch) | **`111.8 ms`** (cold turbo `101.2 ms`) / **`97.8 ms`** | `1,003.3 ms` | `1,416.2 ms` | **9.0×–10.3×** (**12.7×–14.5×**) |
| Hot `memory_k16_k64` p50 / `code_k16_k64` p50 (16t) | **`36.8–41.3 ms`** / **`159.9–179.7 ms`** | `338.3 ms` / `1,574.7 ms` | `394.8 ms` / `2,318.0 ms` | **8.2×–9.2×** / **8.8×–9.8×** |
| Cold CLI end-to-end (`memory` K16+K64, exact output match) | **`83.7 ms`** | `1,143.8 ms` | `1,330.7 ms` | **13.7×** (**15.9×**) |
| Cold CLI end-to-end (`code` K16+K64, exact output match) | **`128.0 ms`** | `2,074.8 ms` | `3,011.4 ms` | **16.2×** (**23.5×**) |
| Model load (`mmap` vs OpenVINO compile) | **`0.8–1.4 ms`** | `373.6 ms` | `329.6 ms` | **~270×–460× faster** |
| Peak RSS (8t / 16t) | **`100.4 MB` / `128.8 MB`** | `795.6 MB` | `1,137.7 MB` | **6.2×–7.9× lower** (**8.8×–11.3× lower**) |
| Bundled weight size on disk | **`26.09 MiB`** (`scorer.fleetbin`) | `37.78 MiB` (FP16 ONNX) | `74.36 MiB` (FP32 ONNX) | **-31%** (**-65%**) |

In addition, `metis_session_recall`'s shared `Bekko128` + `Blink-code-16M` encoders use a zero-copy `mmap` WordPiece fast path (bit-exact with lazy HuggingFace fallback), single-pass `AVX2+F16C+FMA` vector scoring, and parallel model startup on `mode="enhanced"`:

- `Bekko128` cold open `42.7 → 6.4 ms` (**6.6×**), single-thread encode+FP16 (128 chunks) `4.21 → 0.12 ms` (**35.5×**), 10k-doc cosine scan `3.16 → 0.069 ms` (**46.2×**); `Blink-code-16M` cold open `37.5 → 1.75 ms` (**~21×**), 10k-doc cosine scan `1.35 → 0.18 ms` (**7.5×**).
- End-to-end fresh worker process latency (128 chunks): `mode="hybrid"` cold index `90.3 → 40.0 ms` (**2.26×**), warm-cache query `74.3 → 37.5 ms` (**1.98×**); `mode="enhanced"` first cold build + 64-candidate rerank `330.8 → 183.0 ms` (**1.81×**).

### Session Recall 5-Suite Retrieval Benchmark (8,096 queries / 8,019 scored)

Full uncached evaluation of the current `mode="enhanced"` pipeline (`BM25 / Bekko128 / Blink-code-16M` `25/50/25` fusion with per-lane exclusive quotas, direct `fleet-reranker-19m` allocation within the exact K16 token `cap` with `0` over-cap rows, and `40/40/20` 3-lane BM25/Bekko/Blink fallback on `>512`-token `reranker_input_limit` queries). See [model package benchmarks](src/pi-session-recall/assets/models/fleet-reranker-19m/README.md) for full details.

| Benchmark (metric, scored / total) | **Current Tuned (`Blink + 19M`)** | Pre-Tuning `Blink + 19M` | Legacy `Potion + 19M` | Legacy `Old 16M` | `0.6B` Teacher | Paired W / T / L (vs `Potion + 19M`) |
| --- | :---: | :---: | :---: | :---: | :---: | :---: |
| `CodeMemo` (Turn Recall, 153 / 153) | **`40.52%`** | `40.07%` (`+0.46 pp`) | `40.39%` (`+0.13 pp`) | `39.86%` | `39.01%` (`+1.51 pp`) | `7 / 142 / 4` |
| `LoCoMo-Conv` (Turn Recall, 6,569 / 6,581) | **`50.62%`** | `49.68%` (`+0.94 pp`) | `49.39%` (`+1.23 pp`) | `45.97%` | `53.25%` (`-2.62 pp`) | `339 / 6,013 / 217` |
| `LongMemEval-S` (Turn Recall, 470 / 500) | **`85.30%`** | `83.83%` (`+1.48 pp`) | `84.40%` (`+0.90 pp`) | `79.45%` | `83.03%` (`+2.27 pp`) | `23 / 438 / 9` |
| `LongMemEval-M` (Turn Recall, 470 / 500) | **`78.51%`** | `76.78%` (`+1.73 pp`) | `77.47%` (`+1.04 pp`) | `73.11%` | `77.52%` (`+0.99 pp`) | `21 / 436 / 13` |
| `SWE-ContextBench` (Session MRR@10, 357 / 362) | **`51.05%`** | `47.02%` (`+4.03 pp`) | `46.10%` (`+4.95 pp`) | `45.07%` | `44.92%` (`+6.13 pp`) | `67 / 262 / 28` |
| **5-Suite Macro** (**8,019 / 8,096**) | **`61.20%`** | `59.48%` (**`+1.73 pp`**) | `59.55%` (**`+1.65 pp`**) | `56.69%` (**`+4.51 pp`**) | `59.54%` (**`+1.66 pp`**) | **`457 / 7,291 / 271`** |

## Compatibility boundaries

- Only verified builtin tool origins are restyled. Unknown host shapes, foreign patches, and immutable prototypes retain native behavior; `/codex-ui` reports why.
- Exact copy requires fullscreen application selections. Unverifiable content, images, and terminal-native selections retain their documented fallbacks.
- The 5,000-line bound is a display-window limit, not a hard process-memory cap. Oversized components can still be laid out once; native search covers loaded history only.
- In the classic `pi` frontend, editor/footer/Working replacements may conflict with other UI extensions; do not enable `pi-copy-soft-wrap` alongside Metis copy.
- Bundled native binaries (`metis` Rust TUI, `metis_native.node`, `metis_exec_bridge`, `metis_condense`, `metis_serve_ipc`, `metis_search_daemon`, `metis_web_worker`, `metis_subagent_bridge`) support Linux x64 (`metis_search_daemon`: glibc ≥ 2.38) and Windows 10/11 x64 (Git Bash; Windows 10 1809+ for ConPTY). Semantic search and `metis_session_recall` require Linux x64 (glibc ≥ 2.39, zero Python/OpenVINO). Exit running `pi`/`metis` processes before updating loaded native assets.

See [compatibility](docs/compatibility.md) for contracts and limits; arbitrary plugin combinations are not guaranteed.

## Development

```bash
npm ci --ignore-scripts --bin-links=false --no-audit --no-fund
npm run verify
```

Use `npm run test:pty` for terminal journeys, `npm run test:formal` for TLA+ concurrency checks, and `npm run preview` for static previews. [Development](docs/development.md) covers checks/build/release; [architecture](docs/architecture.md) maps owners; [CHANGELOG](CHANGELOG.md) records releases.

## Attribution and licenses

Derived from `pi-codex-style-tools` (MIT). Goal, BTW, and commit/github/uv skills retain Apache-2.0 provenance; codex-conversion and LSP retain MIT provenance. See [NOTICE](NOTICE), [LICENSE](LICENSE), and [LICENSE-APACHE-2.0](LICENSE-APACHE-2.0). This project is not affiliated with OpenAI or the Pi upstream.
