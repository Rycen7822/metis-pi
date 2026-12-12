# 开发与验证

从仓库根目录运行；版本与平台要求见 [兼容性](compatibility.md)，完整命令清单以根 `package.json` 为准。普通开发直接使用随包原生资产。

```bash
npm ci --ignore-scripts --bin-links=false --no-audit --no-fund
npm run prepare:pi-sdk
npm run prepare:subagents
```

`prepare:pi-sdk` 将随包 SDK 归档装入本项目 `node_modules`，不影响个人 Pi 安装。运行问卷测试、`npm test` 或 `npm run verify` 需把 Bun 1.4.0 加入 `PATH`（仍用 Node/npm 安装依赖）；Python 测试依赖见 `test/subagents/requirements.txt`，子代理运行时仅用标准库。

## 测试布局与运行要点

- **目录划分**：`test/core/`（纯逻辑/渲染）、`test/contract/`（真实宿主与扩展契约）、`test/io/`、`test/protocol/`、`test/resource/`、`test/lsp/`、`test/ask-user-question/`、`test/subagents/`、`test/formal/`；共享夹具在 `test/helpers/`，一次性实验与临时日志放 `.work/`。
- **Node / Bun / Vitest**：`scripts/test.mjs` 按套件筛选测试；问卷套件中经验证的用例在 [Bun 清单](../config/bun/ask-files.json) 中由 Bun 运行，依赖 Vitest mock/假时钟或 Unicode 差异的用例及新增文件留在 Vitest。CI 对根测试与 Web Access 使用 `--test-shard=1/2` / `2/2`（问卷套件只在根测试第 1 片执行）。
- **Web Access**：测试位于 `src/pi-web-access/test/` 并直接消费预构建产物；`src/pi-web-access/dist/` 不进 Git，修改 Web 源码后运行 `npm run build:web-access` 再 `npm run test:web-access`。
- **扩展分包与无头宿主**：`src/extensions-bundle/dist/` 与 `src/tui-host/dist/` 不进 Git（由 CI、`prepack` 与发版构建生成）；本地修改 `extensions/` 或 `src/tui-host/` 后分别运行 `npm run build:extensions`、`npm run build:tui-host`（构建自动拦截任何 `pi-tui` / `modes/interactive` 依赖）。
- **终端 PTY 与形式化**：`npm run test:pty:strict`（Classic Pi）与 `npm run test:pty:metis`（Native TUI）依赖 `tmux`、离线提供商与测试剪贴板；单场景可用 `npm run test:pty -- --journey=E3`。`npm run test:formal` 需 Java 与 TLC，见 [模型说明](../test/formal/README.md)。[Benchmarks](../benchmarks/README.md) 独立于产品测试。

## 静态检查与门禁

- **类型检查**：`npm run check` 与 `npm run check:test` 使用锁定的 `tsc-native`（TS 7 原生编译器）；单模块可定向跑 `npm run check:condense` 等。
- **类型感知 lint**：`npm run lint:types` 通过 `oxlint --type-aware` + `tsrs` 执行 [`.oxlintrc.types.jsonc`](../.oxlintrc.types.jsonc) 规则，支持传路径参数做定向检查（如 `npm run lint:types -- extensions/mcp.ts`）。
- **测试同步 lint**：`npm run lint:tests` 使用 [`.oxlintrc.jsonc`](../.oxlintrc.jsonc) 中的 Landmines 规则拦截无信号轮询与问卷固定休眠。
- **仓库结构 lint**：`npm run lint:repo`（`scripts/lint-repo.mjs`）强制 0 软链接、自有源码单行 ≤150 字符、文档相对链接有效及 `docs/architecture.md` 路径存在。
- **注释棘轮**：`npm run lint:comments` 覆盖三处基线——[`.oxlintrc.jsonc`](../.oxlintrc.jsonc) 指定的 TS/MJS 路径（基线 `config/lint/approved-comments.json`）、Semantic 模块（`scripts/lint-semantic-comments.mjs`）以及 `native/tui/crates/**/*.rs`（`scripts/lint-tui-comments.mjs`，基线 `config/lint/approved-tui-comments.json`）。只保留许可、工具指令、对外契约与可核实外部约束，删注释须同步清基线。

## 重建 Pi SDK 与原生资产

### Pi SDK

补丁源码与上游基线见 [SDK 补丁说明](../sdk-patches/pi-1.10.0/README.md)：

```bash
npm run build:pi-sdk -- "$SDK"
npm run verify:pi-sdk
npm run prepare:pi-sdk
```

`$SDK` 为按顺序打好补丁的隔离 Pi 源码目录；安装与重启验收应在隔离受管目录进行。

### 原生二进制与清单

| 组件 | 测试与构建命令 | 说明 |
| --- | --- | --- |
| Native TUI（`metis`） | `cargo test --manifest-path native/tui/Cargo.toml --workspace --locked --offline`<br>`node native/tui/build-linux-x64.mjs`<br>`node native/tui/build-win32-x64.mjs </dev/null` | 产出 `assets/native-tools/tui/{linux,win32}-x64/` 及清单；Win32 从 WSL 构建须重定向 `</dev/null` 且清理 `D:\dev\temp`。 |
| Exec / Helper 工具 | `cargo test --manifest-path native/tools/Cargo.toml --locked --workspace`<br>`cargo test --manifest-path native/services/crates/metis-helper/Cargo.toml --locked`<br>`node native/tools/build-linux-x64.mjs build`<br>`node native/tools/build-win32-x64.mjs build` | 产出 `metis_exec_bridge`、`metis_serve_ipc`、`metis_condense` 及清单；Linux 离线 musl 构建，Windows 用 MSVC。 |
| Recall Worker | `npm run build:recall` | Linux x64 / glibc 2.39 / Rust 1.94.0，更新 worker、清单与许可（含 `src/local-embedding/{common,bekko,blink}` 与随包 `fleet-reranker-19m` 校验）；Bekko128 与 Blink-code-16M 均由 Semantic 独立安装共享。 |
| Neural Engine | 见 [引擎构建说明](../src/neural-search/engine/README.md) | CI 校验重建产物与 `src/neural-search/assets/` 一致。 |

随二进制提交对应 `*-manifest.json`，禁止手改散列；用 `npm run verify:native-assets` 统一校验双平台源码散列、字节数与宿主 ABI。发布文件变更后用 `npm pack --dry-run --json --ignore-scripts` 与隔离 profile 核对打包与加载（`prepack` 串联全部构建与校验）。
