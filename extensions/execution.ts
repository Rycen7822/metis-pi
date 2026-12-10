import type { ExtensionAPI, ExtensionContext, ToolDefinition } from "@earendil-works/pi-coding-agent";
import type { ExecutionRuntime } from "../src/execution/runtime.ts";
import { createEventProxy, lazyModule } from "../src/lazy-extension.ts";
import { BG_SHELL_BRIDGE_ID, BgShellBridge } from "../src/tui-host/metis-bridges/bg-shell.ts";
import { ensureNativeBridge, isNativeUiMode } from "../src/tui-host/metis-bridges/native-hook.ts";

type ExecutionConfigModule = typeof import("../src/execution/config.ts");
type ToolSummaryConfigModule = typeof import("../src/configuration/tool-summary.ts");
type ExecutionModules = {
  readExecutionConfig: ExecutionConfigModule["readExecutionConfig"];
  executionConfigStamp: ExecutionConfigModule["executionConfigStamp"];
  readToolSummaryConfig: ToolSummaryConfigModule["readToolSummaryConfig"];
  createExecSessionManager: (typeof import("../src/execution/exec/session-manager.ts"))["createExecSessionManager"];
  getBundledToolBinaryPath: (typeof import("../src/execution/native/binary.ts"))["getBundledToolBinaryPath"];
  createExecCommandTool: (typeof import("../src/execution/exec/command-tool.ts"))["createExecCommandTool"];
  createWriteStdinTool: (typeof import("../src/execution/exec/write-stdin-tool.ts"))["createWriteStdinTool"];
  createAutoReasoning: (typeof import("../src/execution/auto-reasoning.ts"))["createAutoReasoning"];
  METIS_EVENTS: (typeof import("../src/collaboration.ts"))["METIS_EVENTS"];
  isExecutionStatusRequest: (typeof import("../src/collaboration.ts"))["isExecutionStatusRequest"];
};

const loadExecutionConfig = lazyModule(() => import("../src/execution/config.ts"));
const loadBackgroundShellUi = lazyModule(() => import("../src/execution/ui/background-shell.ts"));
const loadExecutionModules = lazyModule<ExecutionModules>(() =>
  Promise.all([
    loadExecutionConfig(),
    import("../src/execution/exec/session-manager.ts"),
    import("../src/execution/native/binary.ts"),
    import("../src/execution/exec/command-tool.ts"),
    import("../src/execution/exec/write-stdin-tool.ts"),
    import("../src/execution/auto-reasoning.ts"),
    import("../src/collaboration.ts"),
    import("../src/configuration/tool-summary.ts"),
  ]).then(([config, manager, binary, commandTool, writeStdinTool, autoReasoning, collaboration, toolSummary]) => ({
    readExecutionConfig: config.readExecutionConfig,
    executionConfigStamp: config.executionConfigStamp,
    readToolSummaryConfig: toolSummary.readToolSummaryConfig,
    createExecSessionManager: manager.createExecSessionManager,
    getBundledToolBinaryPath: binary.getBundledToolBinaryPath,
    createExecCommandTool: commandTool.createExecCommandTool,
    createWriteStdinTool: writeStdinTool.createWriteStdinTool,
    createAutoReasoning: autoReasoning.createAutoReasoning,
    METIS_EVENTS: collaboration.METIS_EVENTS,
    isExecutionStatusRequest: collaboration.isExecutionStatusRequest,
  })),
);

interface ExecutionState {
  runtime: ExecutionRuntime;
  reasoning: ReturnType<ExecutionModules["createAutoReasoning"]>;
  offBusy: (() => void) | undefined;
  widget: { shutdown(): void };
  refresh: (event: unknown, ctx: ExtensionContext, forceCore?: boolean) => void;
  runWidget: (eventName: string, event: unknown, ctx: ExtensionContext) => void;
}

export default function execution(pi: ExtensionAPI): void {
  let state: ExecutionState | undefined;
  let active = false;
  let generation = 0;

  const createState = (
    mods: ExecutionModules,
    nativeUi: boolean,
    registerBackgroundShellUi?: (typeof import("../src/execution/ui/background-shell.ts"))["registerBackgroundShellUi"],
  ): ExecutionState => {
    const runtime: ExecutionRuntime = {
      config: mods.readExecutionConfig(),
      sessions: mods.createExecSessionManager({
        bridgeBinaryPath: () => mods.getBundledToolBinaryPath("metis_exec_bridge", {}, runtime.config.tools.customRustBinariesDir),
      }),
    };
    const register = (tool: ToolDefinition) => pi.registerTool({ ...tool, exposure: "deferred" });
    let toolSummaryEnabled = mods.readToolSummaryConfig().enabled;
    const registerCore = () => {
      const config = runtime.config;
      const customRendering = !nativeUi && config.ui.toolRenaming;
      register(mods.createExecCommandTool(runtime.sessions, { customRendering, toolSummaryEnabled }));
      register(mods.createWriteStdinTool(runtime.sessions, { customRendering }));
    };
    registerCore();
    const reasoning = mods.createAutoReasoning(pi, () => runtime.config.tools.autoReasoning);
    pi.registerTool(reasoning.tool);

    const offBusy = pi.events?.on(mods.METIS_EVENTS.executionStatus, (request) => {
      if (!mods.isExecutionStatusRequest(request)) return;
      const running = runtime.sessions.listSessions(0).filter((session) => session.running);
      request.busy ||= running.length > 0;
      if (Array.isArray(request.sessions)) {
        for (const session of running) {
          request.sessions.push({ id: session.id, command: session.command, startedAt: session.startedAt });
        }
      }
    });
    let lastConfigStamp = mods.executionConfigStamp();
    let lastReasoningExposure: "deferred" | "hidden" | undefined;
    const refresh = (_event: unknown, ctx: ExtensionContext, forceCore = false) => {
      const nextStamp = mods.executionConfigStamp();
      if (forceCore || nextStamp !== lastConfigStamp) {
        const config = mods.readExecutionConfig();
        const nextToolSummary = mods.readToolSummaryConfig().enabled;
        const changed = JSON.stringify(config) !== JSON.stringify(runtime.config) || nextToolSummary !== toolSummaryEnabled;
        runtime.config = config;
        toolSummaryEnabled = nextToolSummary;
        lastConfigStamp = nextStamp;
        if (changed || forceCore) registerCore();
      }
      const nextExposure = runtime.config.tools.autoReasoning && ctx.model?.reasoning ? "deferred" : "hidden";
      if (forceCore || nextExposure !== lastReasoningExposure) {
        lastReasoningExposure = nextExposure;
        pi.registerTool({ ...reasoning.tool, exposure: nextExposure });
      }
    };
    if (nativeUi) {
      let nativeBridge: BgShellBridge | undefined;
      let keysRegistered = false;
      const bindNativeBridge = (ctx: ExtensionContext) => {
        const isEnabled = () => runtime.config.ui.backgroundShellWidget;
        const bridge =
          ensureNativeBridge(ctx.ui, BG_SHELL_BRIDGE_ID, () => nativeBridge ?? new BgShellBridge(runtime.sessions, isEnabled)) ??
          (nativeBridge ??= new BgShellBridge(runtime.sessions, isEnabled));
        bridge.setSource(runtime.sessions, isEnabled);
        nativeBridge = bridge;
        if (!keysRegistered) {
          keysRegistered = true;
          const uiCfg = runtime.config.ui;
          pi.registerShortcut(uiCfg.backgroundShellToggleShortcut as "alt+w", {
            description: "Fold or open Background shell panel",
            handler: () => { nativeBridge?.dispatchLocalAction("toggle"); },
          });
          pi.registerShortcut(uiCfg.backgroundShellPrevShortcut as "alt+q", {
            description: "Previous Background shell",
            handler: () => { nativeBridge?.dispatchLocalAction("prev"); },
          });
          pi.registerShortcut(uiCfg.backgroundShellNextShortcut as "alt+e", {
            description: "Next Background shell",
            handler: () => { nativeBridge?.dispatchLocalAction("next"); },
          });
          pi.registerShortcut(uiCfg.backgroundShellCloseShortcut as "alt+r", {
            description: "Close active Background shell",
            handler: () => { nativeBridge?.dispatchLocalAction("close"); },
          });
        }
        bridge.sync();
      };
      return {
        runtime,
        reasoning,
        offBusy,
        widget: {
          shutdown() {
            nativeBridge?.onSessionTransition("session_shutdown");
            nativeBridge = undefined;
          },
        },
        refresh,
        runWidget: (_eventName, _event, ctx) => bindNativeBridge(ctx),
      };
    }
    const widgetProxy = createEventProxy(pi);
    const widget = registerBackgroundShellUi!(widgetProxy.pi, runtime);
    return { runtime, reasoning, offBusy, widget, refresh, runWidget: widgetProxy.runSync };
  };

  pi.on("session_start", async (event, ctx) => {
    active = true;
    const epoch = ++generation;
    if (!state) {
      const nativeUi = isNativeUiMode(ctx);
      const [mods, bgUi] = await Promise.all([
        loadExecutionModules(),
        nativeUi ? Promise.resolve(undefined) : loadBackgroundShellUi(),
      ]);
      if (!active || epoch !== generation) return;
      state ??= createState(mods, nativeUi, bgUi?.registerBackgroundShellUi);
    }
    state.refresh(event, ctx, true);
    state.runWidget("session_start", event, ctx);
  });
  pi.on("model_select", (event, ctx) => state?.refresh(event, ctx));
  pi.on("session_tree", (event, ctx) => {
    if (!state) return;
    state.refresh(event, ctx);
    state.runWidget("session_tree", event, ctx);
  });
  pi.on("before_agent_start", (event, ctx) => {
    if (!state) return;
    state.refresh(event, ctx);
    state.reasoning.begin(ctx);
    state.runWidget("before_agent_start", event, ctx);
  });
  pi.on("agent_end", (_event, ctx) => state?.reasoning.settle(ctx));
  pi.on("session_shutdown", async (_event, ctx) => {
    active = false;
    generation++;
    const current = state;
    state = undefined;
    if (!current) return;
    current.reasoning.settle(ctx);
    current.widget.shutdown();
    current.offBusy?.();
    await current.runtime.sessions.shutdown();
  });
  pi.registerCommand("execution", { description: "Configure metis execution tools", async handler(args, ctx) {
    if (args.trim()) { ctx.ui.notify("Execution settings are global only. Use /execution without project arguments.", "warning"); return; }
    if (!ctx.hasUI) { ctx.ui.notify("Edit [execution] in metis-pi.toml to configure execution tools", "info"); return; }
    const { readExecutionConfig, writeExecutionConfig } = await loadExecutionConfig();
    const draft = readExecutionConfig();
    const fields = Object.entries(draft).flatMap(([group, values]) => Object.keys(values).map(key => ({ group, key })));
    const selected = await ctx.ui.select("Execution settings", fields.map(({ group, key }) => `${group}.${key}`));
    const field = fields.find(({ group, key }) => `${group}.${key}` === selected);
    if (!field) return;
    const values = draft[field.group as keyof typeof draft] as Record<string, any>, current = values[field.key];
    const value = typeof current === "boolean" ? await ctx.ui.select(field.key, ["on", "off"]) : await ctx.ui.input(field.key, current);
    if (value === undefined) return;
    values[field.key] = typeof current === "boolean" ? value === "on" : value;
    writeExecutionConfig({ [field.group]: { [field.key]: values[field.key] } });
    state?.refresh(undefined, ctx);
    state?.runWidget("config_change", undefined, ctx);
    ctx.ui.notify(field.key.endsWith("Shortcut") ? "Saved; restart Pi to apply shortcut changes" : "Execution settings saved", "info");
  } });
}
