import { hasMetisHostSDK } from "../src/pi-sdk/host.ts";
import { getAgentDir, type ExtensionAPI, type ExtensionContext, type ToolDefinition } from "@earendil-works/pi-coding-agent";
import { readFileSync } from "node:fs";
import { fileURLToPath } from "node:url";
import { isMetisConfigTable, readMetisConfig } from "../src/configuration/store.ts";
import type { RuntimePackage } from "../src/subagents/host/runtime-package.ts";
import type { SubagentSession } from "../src/subagents/host/session.ts";
import { OWNED_TOOL_SEARCH_ENTRY } from "../src/extension-paths.ts";
import { commandChoices } from "../src/command-completions.ts";
import { lazyModule } from "../src/lazy-extension.ts";
import { isNativeUiMode } from "../src/tui-host/metis-bridges/native-hook.ts";

type SubagentUiModules = {
  subagentAttentionRenderer: (typeof import("../src/subagents/ui/rendering.ts"))["subagentAttentionRenderer"];
  subagentToolRenderers: (typeof import("../src/subagents/ui/rendering.ts"))["subagentToolRenderers"];
  subagentWidget: (typeof import("../src/subagents/ui/widget.ts"))["subagentWidget"];
  WIDGET_FRAME_MS: (typeof import("../src/subagents/ui/widget.ts"))["WIDGET_FRAME_MS"];
  SubagentViewer: (typeof import("../src/subagents/ui/viewer.ts"))["SubagentViewer"];
};
type SubagentModules = {
  loadConfig: (typeof import("../src/appearance/config.ts"))["loadConfig"];
  runtimePackage: (typeof import("../src/subagents/host/runtime-package.ts"))["runtimePackage"];
  SubagentSession: (typeof import("../src/subagents/host/session.ts"))["SubagentSession"];
  METIS_EVENTS: (typeof import("../src/collaboration.ts"))["METIS_EVENTS"];
  isSubagentsStatusRequest: (typeof import("../src/collaboration.ts"))["isSubagentsStatusRequest"];
};

const loadSubagentUiModules = lazyModule<SubagentUiModules>(() =>
  Promise.all([
    import("../src/subagents/ui/rendering.ts"),
    import("../src/subagents/ui/widget.ts"),
    import("../src/subagents/ui/viewer.ts"),
  ]).then(([rendering, widget, viewer]) => ({
    subagentAttentionRenderer: rendering.subagentAttentionRenderer,
    subagentToolRenderers: rendering.subagentToolRenderers,
    subagentWidget: widget.subagentWidget,
    WIDGET_FRAME_MS: widget.WIDGET_FRAME_MS,
    SubagentViewer: viewer.SubagentViewer,
  })),
);

const loadSubagentModules = lazyModule<SubagentModules>(() =>
  Promise.all([
    import("../src/appearance/config.ts"),
    import("../src/subagents/host/runtime-package.ts"),
    import("../src/subagents/host/session.ts"),
    import("../src/collaboration.ts"),
  ]).then(([appearance, pkg, session, collaboration]) => ({
    loadConfig: appearance.loadConfig,
    runtimePackage: pkg.runtimePackage,
    SubagentSession: session.SubagentSession,
    METIS_EVENTS: collaboration.METIS_EVENTS,
    isSubagentsStatusRequest: collaboration.isSubagentsStatusRequest,
  })),
);

const namespace = {
  name: "subagents",
  description: "Create, observe, message, answer and interrupt persistent Pi subagents in this parent session.",
};
const searchGuidance = "If a subagents_<operation> tool is already active, call it directly (or tools.subagents_<operation>(args) in codemode) " +
  "without repeating tool_search. Use tool_search with namespace=subagents or action=describe for direct calls, or api('subagents') in codemode. ";
const lookupGuidance = "In codemode, if a subagents_<operation> tool is already active, call tools.subagents_<operation>(args) directly; " +
  "otherwise inspect it once with api('subagents') or api(name). ";
const guidance = "Use the subagent-delegation skill before spawning or assigning work. " +
  "Check result.isError and preserve IDs, request_id, errors, questions and not_consumed inputs in output. " +
  "Partial script success is not rolled back; do not blindly rerun mutations.";

export default function subagents(pi: ExtensionAPI) {
  if (!hasMetisHostSDK()) return;
  if (process.env.PI_AGENTS_MANAGED_CHILD === "1" || (process.platform !== "linux" && process.platform !== "win32")) return;
  const agentDir = getAgentDir();
  try {
    const section = readMetisConfig(agentDir).config["subagents"];
    const enabled = isMetisConfigTable(section) ? section["enabled"] : undefined;
    if (typeof enabled !== "boolean") throw new Error("subagents.enabled must be a boolean");
    if (!enabled) return;
  } catch (error) {
    pi.on("session_start", (_event, ctx) => { ctx.ui.notify(`Metis subagents unavailable: ${String(error)}`, "warning"); }); return;
  }
  let owner: SubagentSession | undefined, blocked = false;
  let offStatus: (() => void) | undefined;
  let runtime: RuntimePackage | undefined;
  let ownNames = new Set<string>();
  let definitions: ToolDefinition[] = [];
  let rendererRegistered = false;
  let active = false;
  let generation = 0;
  let warnedCodemode = false;
  const codemodeReady = (ctx: ExtensionContext, activate = false, allTools = pi.getAllTools()) => {
    const activeTools = pi.getActiveTools();
    const native = allTools.some(tool => tool.name === "codemode" && tool.sourceInfo.path === "builtin:codemode");
    if (native && activate && !activeTools.includes("codemode")) pi.setActiveTools([...activeTools, "codemode"]);
    const ready = native && (activate ? pi.getActiveTools() : activeTools).includes("codemode");
    if (!ready && !warnedCodemode) {
      ctx.ui.notify("Metis subagents use deferred tools and need native codemode. Enable builtin:codemode and allow the codemode tool.", "warning");
      warnedCodemode = true;
    }
    return ready;
  };
  const ownPath = fileURLToPath(import.meta.url);
  const hasTools = (allTools = pi.getAllTools()) =>
    allTools.some(tool => ownNames.has(tool.name) && tool.sourceInfo.path === ownPath && tool.exposure === "deferred");
  const conflict = (allTools = pi.getAllTools()) =>
    allTools.some(
      (tool) =>
        /(?:^|\/)pi-subagents(?:\/|$)/.test(tool.sourceInfo.path) ||
        ["Agent", "SubagentWorkflow", "subagent"].includes(tool.name) ||
        (ownNames.has(tool.name.replace(/^pi_/, "subagents_")) && tool.sourceInfo.path !== ownPath),
    );
  pi.on("session_start", async (_event, ctx) => {
    active = true;
    const epoch = ++generation;
    await owner?.close();
    owner = undefined;
    warnedCodemode = false;
    let mods: SubagentModules;
    let uiMods: SubagentUiModules | undefined;
    try {
      const nativeUi = isNativeUiMode(ctx);
      mods = await loadSubagentModules();
      if (!nativeUi) uiMods = await loadSubagentUiModules();
      if (!active || epoch !== generation) return;
      if (!runtime) {
        runtime = mods.runtimePackage();
        ownNames = new Set(runtime.tools.map(tool => tool.name));
        definitions = runtime.tools.map((tool) => ({
          name: tool.name,
          label: tool.name,
          description: tool.description,
          parameters: tool.inputSchema,
          outputSchema: tool.outputSchema,
          annotations: tool.annotations,
          namespace,
          exposure: "deferred",
          executionMode: "parallel",
          ...(uiMods ? uiMods.subagentToolRenderers(tool.name) : {}),
          execute: async (id, args, signal, _update, callCtx) => {
            if (blocked || conflict())
              throw new Error("Another subagent provider is enabled; choose one in pi config and reload");
            if (!owner) throw new Error("Subagent parent session is not attached");
            return owner.execute(tool.name, args as Record<string, unknown>, id, callCtx, signal);
          },
        }));
      }
      if (!rendererRegistered && uiMods) {
        pi.registerMessageRenderer("metis-subagent-attention", uiMods.subagentAttentionRenderer);
        rendererRegistered = true;
      }
    } catch (error) {
      if (active && epoch === generation) {
        ctx.ui.notify(`Metis subagents unavailable: ${String(error)}`, "warning");
      }
      return;
    }
    if (!active || epoch !== generation) return;
    // Appearance preferences are re-read per use, never cached at session start:
    // the next widget render or viewer open sees a mid-session config edit. An
    // absent or unreadable file still degrades to defaults inside loadConfig.
    const readAppearance = () =>
      mods.loadConfig(agentDir, (path) => {
        try {
          return readFileSync(path, "utf8");
        } catch {
          return undefined;
        }
      }).config;
    blocked = conflict();
    if (blocked) {
      for (const definition of definitions)
        if (pi.getAllTools().some((tool) => tool.name === definition.name && tool.sourceInfo.path === ownPath))
          pi.registerTool({ ...definition, exposure: "hidden" });
      ctx.ui.notify(
        "Metis subagents inactive: another provider is loaded. Choose one in pi config and reload.",
        "warning",
      );
      return;
    }
    for (const definition of definitions) pi.registerTool(definition);
    offStatus?.();
    offStatus = pi.events?.on(mods.METIS_EVENTS.subagentsStatus, request => {
      if (!mods.isSubagentsStatusRequest(request) || !owner || blocked) return;
      const summary = owner.activeSummary();
      request.activeCount += summary.count;
      request.activeIds.push(...summary.ids);
    });
    owner = new mods.SubagentSession(pi, runtime, ctx, agentDir, readAppearance, uiMods);
    if (hasTools()) codemodeReady(ctx, true);
  });
  pi.on("resources_discover", () => {
    if (owner && !conflict() && hasTools()) {
      return { skillPaths: [fileURLToPath(new URL("../skills/subagent-delegation/SKILL.md", import.meta.url))] };
    }
  });
  pi.on("session_shutdown", async () => {
    offStatus?.();
    offStatus = undefined;
    active = false;
    generation++;
    await owner?.close();
    owner = undefined;
  });
  pi.on("before_agent_start", async (event, ctx) => {
    delete event.systemPromptOptions.sections.metis_subagents;
    const allTools = pi.getAllTools();
    if (conflict(allTools)) {
      blocked = true;
      await owner?.close();
      owner = undefined;
      for (const definition of definitions)
        if (allTools.some((tool) => tool.name === definition.name && tool.sourceInfo.path === ownPath))
          pi.registerTool({ ...definition, exposure: "hidden" });
    }
    owner?.update(ctx);
    if (owner && hasTools(allTools) && codemodeReady(ctx, false, allTools)) {
      const unified = allTools.some(tool => tool.name === "tool_search" && tool.sourceInfo.path === OWNED_TOOL_SEARCH_ENTRY);
      event.systemPromptOptions.sections.metis_subagents = "Subagent tools are deferred in the subagents namespace. " +
        (unified ? searchGuidance : lookupGuidance) + guidance;
    }
  });
  pi.on("tool_result", (event) => owner?.result(event));
  pi.on("turn_end", (event, ctx) => owner?.boundary(event, ctx));
  pi.on("agent_before_settle", (event, ctx) => owner?.boundary(event, ctx));
  pi.on("agent_settled", async (_event, ctx) => {
    await owner?.settled(ctx, true);
  });
  pi.registerCommand("metis-subagents", {
    description: "Subagent status; stop, continue, answer, or confirm cleanup",
    getArgumentCompletions: commandChoices(prefix => {
      const actions = ["stop", "continue", "answer", "confirm-cleanup"];
      const [action] = prefix.split(" ");
      return prefix.includes(" ") && actions.includes(action)
        ? (owner?.getCommandTargets(action) ?? []).map(id => `${action} ${id}`)
        : actions;
    }),
    handler: async (args, ctx) => {
      if (!owner || blocked) {
        ctx.ui.notify("Metis subagents inactive; choose one provider in pi config and reload", "warning");
        return;
      }
      try {
        await owner.command(args, ctx);
      } catch (error) {
        ctx.ui.notify(String(error), "error");
      }
    },
  });
}
