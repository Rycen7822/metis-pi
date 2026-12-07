# metis-pi

**English** | [简体中文](README.zh-CN.md)

Codex-style transcripts and workflow extensions for Pi. **Metis 0.25.0 targets Pi 1.8.0 only**; Node.js **22.19.0+** is required.

## Installation

```bash
pi install git:git@github.com:Rycen7822/metis-pi.git
# Local development: npm install, then pi install .
```

Use Pi 1.8.0 before installing or updating Metis; older SDKs are not supported. On a managed Pi 1.8.0 installation, normal Git/npm installation and `pi update --extensions` automatically install the [SDK patches](sdk-patches/pi-1.8.0/README.md) and register the `metis` command next to your managed `pi` launcher so you can launch the native Rust TUI directly with `metis`. Metis activates a complete new release and keeps the immediately previous release for rollback. Restart Pi to load it—`/reload` cannot replace a running SDK. Other Pi versions or non-managed layouts are not patched.

Restart Pi and select the `metis-pi` theme. Disable matching standalone providers first: `@howaboua/pi-codex-conversion`, `pi-web-access`, `pi-session-recall`, `@narumitw/pi-lsp`, and agent-stuff's BTW/commit/github/uv resources. Metis retains their original files and sessions; see [managed extensions](docs/features/managed-plugins.md) and [LSP](docs/features/lsp.md).

Use Pi package entry filters to disable features, for example `"extensions": ["-extensions/goal.ts"]` inside the package configuration. The [feature manual](docs/README.md) is currently in Chinese.

## Features

| Feature | Behavior |
| --- | --- |
| [Tool transcripts](docs/features/display.md) | Compact builtin tool rows, exploration groups, streaming write previews and diffs; third-party renderers remain native. |
| [Thinking](docs/features/display.md#思考块) | Latest 6 lines while streaming, folded on completion. Left-click toggles peek, right-click toggles full/closed; full ignores left-click. Ctrl+T stays native. |
| [Composer and status](docs/features/interface.md#输入区) | Gray composer, model/context, Working phases, live/calibrated output speed, usage and uncommitted changes. |
| [Selection copy](docs/features/selection-copy.md) | Fullscreen selections recover logical source text; unverifiable content falls back to native extraction. |
| [Long histories](docs/features/interface.md#全屏历史与留白) | Up to 5,000 retained display lines with paging and derived-cache release; original records remain intact. |
| [Goals](docs/features/goal.md) | `/goal` manages persistent objectives, timers, budgets and cross-turn continuation. |
| [BTW](docs/features/managed-plugins.md#btw-旁路对话) | Side conversation using the current Pi model/auth, with optional summary handoff. |
| [Multiple skills](docs/features/skills.md) | Expand multiple skills in one input and collapse them as one transcript entry. |
| [Bundled skills](docs/features/skills.md#随包-skills) | `ast-grep`, `commit`, `github`, `uv`; external CLIs are installed separately. |
| [MCP](docs/configuration.md#mcp) | Opt-in cached discovery, lazy connections and idle shutdown; native CLI/OAuth and permissions. |
| [Neural Search](docs/features/neural-search.md) | Deferred `neural_search`: native path/content search and CPU semantic search, discovered via `tool_search`. |
| [LSP](docs/features/lsp.md) | Direct `lsp` diagnostics/fix; fixes preview unless `write: true`. Read-only policies must inspect arguments, not just the tool name. |
| [Subagents](docs/subagents/native.md) | Durable native Pi children, deferred codemode tools, questions and completion wakeups. Requires Python 3.11+ and one active subagent provider. |
| [Execution](docs/execution.md) | Deferred PTY sessions; images use Pi `read` + `image()`. Pi owns providers and login. |
| [Dynamic agents](docs/features/dynamic-agents.md) | Next-run global instructions selected by provider/model; project rules and source files remain unchanged. |
| [Action Fusion](docs/features/action-fusion.md) | edit/write `then_run`: execute after successful mutation, retaining separate statuses, diffs and logs. |
| [Remote compaction](docs/features/codex-compaction.md) | Encrypted checkpoints for OpenAI/Codex, persistent replay and cross-model recovery. |
| [OpenAI model catalog](docs/configuration.md#pi-152-模型与预热) | Refresh the `openai` and `openai-codex` model lists for the signed-in ChatGPT account. |
| [Condense](docs/features/condense.md) | Summarize tool history and recall archived originals; automatic pruning and idle compaction are opt-in. |

Preferences live only in global `~/.pi/agent/metis-pi.toml` (or `PI_CODING_AGENT_DIR`), not project overrides. `/metis-config init` creates missing defaults and the [parameter guide](metis-pi-config.md), without importing or rewriting other settings. Edit existing TOML directly; omitted fields use [package defaults](metis-pi.toml). LSP JSON migration is manual; safely restart the subagent daemon after backend changes. `[appearance] enabled = false` disables display only. Pi keeps its model/theme/package/trust/MCP credential files. See [configuration](docs/configuration.md).

## Resume Latency (`metis -r` vs Stock Pi 1.8.0)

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

## Compatibility boundaries

- Only verified builtin tool origins are restyled. Unknown host shapes, foreign patches and immutable prototypes retain native behavior; `/codex-ui` reports why.
- Exact copy requires fullscreen application selections. Tables, unknown Markdown, images and terminal-native selections retain their documented fallbacks.
- The 5,000-line bound is a display-window limit, not a hard process-memory cap. Oversized components can still be laid out once; native search covers loaded history only.
- Editor/footer/Working replacements may conflict. Use one copy implementation rather than also enabling `pi-copy-soft-wrap`.
- Bundled PTY/FFF assets support Linux x64 (FFF: glibc ≥2.31) and Windows 10/11 x64; Windows needs Git Bash. Semantic search needs a separately prepared Linux x64 runtime. Exit Pi before updating loaded native assets.

See [compatibility](docs/compatibility.md) for contracts and limits; arbitrary plugin combinations are not guaranteed.

## Development

```bash
npm ci --ignore-scripts --bin-links=false --no-audit --no-fund
npm run verify
```

Use `npm run test:pty` for terminal journeys and `npm run preview` for static previews. [Development](docs/development.md) covers checks/build/release; [architecture](docs/architecture.md) maps owners; [CHANGELOG](CHANGELOG.md) records releases.

## Attribution and licenses

Derived from `pi-codex-style-tools` (MIT). Goal, BTW and commit/github/uv skills retain Apache-2.0 provenance; codex-conversion and LSP retain MIT provenance. See [NOTICE](NOTICE), [LICENSE](LICENSE) and [LICENSE-APACHE-2.0](LICENSE-APACHE-2.0). This project is not affiliated with OpenAI or the Pi upstream.
