import { fileURLToPath } from "node:url";
import {
  getAgentDir,
  type ExtensionAPI,
  type ExtensionCommandContext,
  type ExtensionContext,
  type ExtensionFactory,
  type ToolDefinition,
} from "@earendil-works/pi-coding-agent";
import { isMetisConfigTable, readMetisConfigSection } from "../configuration/store.ts";
import { loadConfig as loadNeuralSearchConfig } from "../neural-search/config.ts";
import { hasMetisHostSDK } from "../pi-sdk/host.ts";
import { reverseBranchEntryReferences } from "../session-history.ts";

export interface StaticCompletionItem {
  value: string;
  label: string;
  description?: string;
}

export interface LazyToolDescriptor {
  name: string;
  label: string;
  description: string;
  promptSnippet?: string;
  promptGuidelines?: string[];
  exposure?: ToolDefinition["exposure"];
  executionMode?: ToolDefinition["executionMode"];
  namespace?: ToolDefinition["namespace"];
  annotations?: ToolDefinition["annotations"];
  outputSchema?: ToolDefinition["outputSchema"];
  parameters: ToolDefinition["parameters"];
}

export interface LazyCommandDescriptor {
  name: string;
  description: string;
  hasCompletions: boolean;
  staticCompletions: StaticCompletionItem[] | null;
}

export interface LazyExtensionDescriptor {
  rel: string;
  tools: LazyToolDescriptor[];
  commands: LazyCommandDescriptor[];
  shortcuts: string[];
  messageRenderers: string[];
  handlers: Record<string, number>;
}

export interface LazyFacadeEventInfo {
  eventName: string;
  event: unknown;
  ctx: ExtensionContext;
  descriptor: LazyExtensionDescriptor;
}

export interface LazyFacadeStartInfo {
  pi: ExtensionAPI;
  descriptor: LazyExtensionDescriptor;
  event: unknown;
  ctx: ExtensionContext;
  ensureHydrated: () => Promise<void>;
  registerFacadeTools: () => void;
}

export interface LazyFacadeOptions {
  deferToolsUntilSessionStart?: boolean;
  onLightSessionStart?: (info: LazyFacadeStartInfo) => void | Promise<void>;
  shouldHydrateOnEvent?: (info: LazyFacadeEventInfo) => boolean;
  handleUnhydratedEvent?: (info: LazyFacadeEventInfo & { pi: ExtensionAPI }) => unknown;
}

type DynamicExtensionModule = { default: ExtensionFactory };
type RegisteredHandler = (event: unknown, ctx: ExtensionContext) => unknown;
type RegisteredCommand = Parameters<ExtensionAPI["registerCommand"]>[1];
type RegisteredShortcut = Parameters<ExtensionAPI["registerShortcut"]>[1];

function isOwnToolPath(toolPath: string | undefined, rel: string): boolean {
  if (!toolPath) return false;
  const normalized = toolPath.replaceAll("\\", "/");
  return normalized === rel || normalized.endsWith(`/${rel}`);
}

export function isCondenseConfigActive(ctx: ExtensionContext | undefined): boolean {
  if (process.env.METIS_CONDENSE_FORCE_HYDRATE === "1") return true;
  try {
    const section = readMetisConfigSection(getAgentDir(), "contextPrune").value;
    if (!isMetisConfigTable(section)) return true;
    if (section.enabled === true || section.opportunisticCompaction === true) return true;
    const sm = ctx?.sessionManager;
    if (sm && typeof sm.getLeafId === "function" && typeof sm.getEntryMetadata === "function") {
      for (const entry of reverseBranchEntryReferences(sm)) {
        if (entry.type === "custom" && typeof entry.customType === "string" && entry.customType.startsWith("context-prune")) {
          return true;
        }
        if (entry.type === "compaction") break;
      }
    }
    return false;
  } catch {
    return true;
  }
}

export function createLazyExtensionFacade(
  descriptor: LazyExtensionDescriptor,
  loadRealModule: () => Promise<DynamicExtensionModule>,
  options: LazyFacadeOptions = {},
): ExtensionFactory {
  const {
    deferToolsUntilSessionStart = false,
    onLightSessionStart,
    shouldHydrateOnEvent,
    handleUnhydratedEvent,
  } = options;

  return function lazyFacadeFactory(pi: ExtensionAPI): void {
    let hydrated = false;
    let hydratePromise: Promise<void> | undefined;
    let generation = 0;
    let pendingSessionStart: { event: unknown; ctx: ExtensionContext } | undefined;
    let facadeToolsRegistered = false;

    const facadeToolNames = new Set(descriptor.tools.map((tool) => tool.name));
    const facadeCommandNames = new Set(descriptor.commands.map((cmd) => cmd.name));
    const facadeShortcutKeys = new Set(descriptor.shortcuts);
    const realTools = new Map<string, ToolDefinition>();
    const realCommands = new Map<string, RegisteredCommand>();
    const realShortcuts = new Map<string, RegisteredShortcut>();
    const realHandlers = new Map<string, RegisteredHandler[]>();

    const makeProxyPi = (): ExtensionAPI =>
      new Proxy(pi, {
        get(target, prop) {
          if (prop === "getAllTools") {
            return () =>
              target.getAllTools().filter(
                (tool) =>
                  !(
                    facadeToolNames.has(tool.name) &&
                    !realTools.has(tool.name) &&
                    isOwnToolPath(tool.sourceInfo?.path, descriptor.rel)
                  ),
              );
          }
          if (prop === "on") {
            return (event: string, handler: RegisteredHandler) => {
              let list = realHandlers.get(event);
              if (!list) {
                list = [];
                realHandlers.set(event, list);
              }
              list.push(handler);
              return () => {
                const current = realHandlers.get(event);
                if (!current) return;
                const index = current.indexOf(handler);
                if (index >= 0) current.splice(index, 1);
              };
            };
          }
          if (prop === "registerTool") {
            return (tool: ToolDefinition) => {
              realTools.set(tool.name, tool);
              target.registerTool(tool);
            };
          }
          if (prop === "registerCommand") {
            return (name: string, opts: RegisteredCommand) => {
              realCommands.set(name, opts);
              if (!facadeCommandNames.has(name)) {
                target.registerCommand(name, opts);
              }
            };
          }
          if (prop === "registerShortcut") {
            return (key: Parameters<ExtensionAPI["registerShortcut"]>[0], opts: RegisteredShortcut) => {
              realShortcuts.set(String(key), opts);
              if (!facadeShortcutKeys.has(String(key))) {
                target.registerShortcut(key, opts);
              }
            };
          }
          const value = Reflect.get(target, prop, target);
          return typeof value === "function" ? value.bind(target) : value;
        },
      });

    const runRealHandlers = async (eventName: string, event: unknown, ctx: ExtensionContext): Promise<unknown> => {
      const list = realHandlers.get(eventName);
      if (!list || list.length === 0) return undefined;
      let output: unknown;
      for (const handler of list.slice()) {
        const result = await handler(event, ctx);
        if (result !== undefined) output = result;
      }
      return output;
    };

    const ensureHydrated = async (): Promise<void> => {
      if (hydrated) return;
      if (hydratePromise) return hydratePromise;
      const startGen = generation;
      hydratePromise = (async () => {
        const mod = await loadRealModule();
        await mod.default(makeProxyPi());
        hydrated = true;
        if (pendingSessionStart && generation === startGen) {
          const replay = pendingSessionStart;
          pendingSessionStart = undefined;
          await runRealHandlers("session_start", replay.event, replay.ctx);
        }
      })().catch((error: unknown) => {
        hydratePromise = undefined;
        throw error;
      });
      return hydratePromise;
    };

    const registerFacadeTools = (): void => {
      if (facadeToolsRegistered || hydrated) return;
      facadeToolsRegistered = true;
      for (const toolDesc of descriptor.tools) {
        const facadeTool: ToolDefinition = {
          name: toolDesc.name,
          label: toolDesc.label,
          description: toolDesc.description,
          ...(toolDesc.promptSnippet ? { promptSnippet: toolDesc.promptSnippet } : {}),
          ...(toolDesc.promptGuidelines ? { promptGuidelines: toolDesc.promptGuidelines } : {}),
          ...(toolDesc.exposure ? { exposure: toolDesc.exposure } : {}),
          ...(toolDesc.executionMode ? { executionMode: toolDesc.executionMode } : {}),
          ...(toolDesc.namespace ? { namespace: toolDesc.namespace } : {}),
          ...(toolDesc.annotations ? { annotations: toolDesc.annotations } : {}),
          ...(toolDesc.outputSchema ? { outputSchema: toolDesc.outputSchema } : {}),
          parameters: toolDesc.parameters,
          async execute(id, params, signal, onUpdate, ctx) {
            await ensureHydrated();
            const real = realTools.get(toolDesc.name);
            if (!real) throw new Error(`Lazy tool "${toolDesc.name}" unavailable after hydration`);
            return real.execute(id, params, signal, onUpdate, ctx);
          },
        };
        Object.defineProperties(facadeTool, {
          renderCall: {
            enumerable: true,
            configurable: true,
            get: () => (realTools.get(toolDesc.name) as { renderCall?: unknown } | undefined)?.renderCall,
          },
          renderResult: {
            enumerable: true,
            configurable: true,
            get: () => (realTools.get(toolDesc.name) as { renderResult?: unknown } | undefined)?.renderResult,
          },
          renderShell: {
            enumerable: true,
            configurable: true,
            get: () => (realTools.get(toolDesc.name) as { renderShell?: unknown } | undefined)?.renderShell,
          },
        });
        pi.registerTool(facadeTool);
      }
    };

    if (!deferToolsUntilSessionStart) {
      registerFacadeTools();
    }

    for (const cmdDesc of descriptor.commands) {
      const cmdObj: RegisteredCommand = {
        description: cmdDesc.description,
        handler: async (args: string, ctx: ExtensionCommandContext) => {
          await ensureHydrated();
          const real = realCommands.get(cmdDesc.name);
          if (real?.handler) return real.handler(args, ctx);
        },
      };
      if (cmdDesc.hasCompletions) {
        const staticItems = Array.isArray(cmdDesc.staticCompletions) ? cmdDesc.staticCompletions : null;
        cmdObj.getArgumentCompletions = (prefix: string) => {
          if (hydrated) {
            const real = realCommands.get(cmdDesc.name);
            if (typeof real?.getArgumentCompletions === "function") {
              return real.getArgumentCompletions(prefix);
            }
          }
          if (!staticItems) return null;
          const needle = String(prefix ?? "").trim().toLowerCase();
          const matched = staticItems.filter(
            (item) => !needle || String(item.value).toLowerCase().startsWith(needle),
          );
          return matched.length > 0 ? matched : null;
        };
      }
      pi.registerCommand(cmdDesc.name, cmdObj);
    }

    for (const key of descriptor.shortcuts) {
      pi.registerShortcut(key as Parameters<ExtensionAPI["registerShortcut"]>[0], {
        description: `Lazy shortcut (${descriptor.rel})`,
        handler: async (ctx) => {
          await ensureHydrated();
          const real = realShortcuts.get(key);
          if (real?.handler) return real.handler(ctx);
        },
      });
    }

    for (const customType of descriptor.messageRenderers) {
      pi.registerMessageRenderer(customType, () => {
        void ensureHydrated();
        return undefined;
      });
    }

    for (const [eventName, count] of Object.entries(descriptor.handlers)) {
      for (let index = 0; index < count; index++) {
        if (eventName === "session_start") {
          pi.on("session_start", async (event, ctx) => {
            if (index > 0) return;
            generation++;
            if (hydrated) {
              await runRealHandlers("session_start", event, ctx);
              return;
            }
            pendingSessionStart = { event, ctx };
            await onLightSessionStart?.({ pi, descriptor, event, ctx, ensureHydrated, registerFacadeTools });
          });
        } else if (eventName === "session_shutdown") {
          pi.on("session_shutdown", async (event, ctx) => {
            if (index > 0) return;
            generation++;
            pendingSessionStart = undefined;
            if (hydrated) {
              await runRealHandlers("session_shutdown", event, ctx);
            }
          });
        } else {
          const onAny = pi.on as (
            event: string,
            handler: (event: unknown, ctx: ExtensionContext) => Promise<unknown>,
          ) => unknown;
          onAny(eventName, async (event: unknown, ctx: ExtensionContext) => {
            if (index > 0) return undefined;
            if (!hydrated && shouldHydrateOnEvent && !shouldHydrateOnEvent({ eventName, event, ctx, descriptor })) {
              return handleUnhydratedEvent?.({ pi, eventName, event, ctx, descriptor });
            }
            await ensureHydrated();
            return runRealHandlers(eventName, event, ctx);
          });
        }
      }
    }
  };
}

export function createCondenseLazyFacade(
  descriptor: LazyExtensionDescriptor,
  loadRealModule: () => Promise<DynamicExtensionModule>,
): ExtensionFactory {
  return function condenseLazyEntry(pi: ExtensionAPI): void | Promise<void> {
    if (!hasMetisHostSDK()) return;
    let externalOwnerBlocked = false;
    const facade = createLazyExtensionFacade(descriptor, loadRealModule, {
      deferToolsUntilSessionStart: true,
      onLightSessionStart: async ({ pi: hostPi, ctx, ensureHydrated, registerFacadeTools }) => {
        const hasExternal = hostPi
          .getAllTools()
          .some((tool) => tool.name === "context_tree_query" && !isOwnToolPath(tool.sourceInfo?.path, descriptor.rel));
        if (hasExternal) {
          externalOwnerBlocked = true;
          ctx.ui.notify(
            "metis-pi: external context_tree_query detected; built-in condense is inactive. " +
              "Remove the separate pi-condense installation and reload to use the built-in " +
              "version. Existing configuration and archives are preserved.",
            "warning",
          );
          return;
        }
        externalOwnerBlocked = false;
        if (isCondenseConfigActive(ctx)) {
          await ensureHydrated();
          return;
        }
        registerFacadeTools();
      },
      shouldHydrateOnEvent: ({ eventName, ctx }) =>
        !externalOwnerBlocked && (eventName === "session_before_compact" || isCondenseConfigActive(ctx)),
    });
    return facade(pi);
  };
}

export function createSubagentsLazyFacade(
  descriptor: LazyExtensionDescriptor,
  loadRealModule: () => Promise<DynamicExtensionModule>,
): ExtensionFactory {
  return function subagentsLazyEntry(pi: ExtensionAPI): void | Promise<void> {
    if (!hasMetisHostSDK()) return;
    if (process.env.PI_AGENTS_MANAGED_CHILD === "1" || (process.platform !== "linux" && process.platform !== "win32")) {
      return;
    }
    const agentDir = getAgentDir();
    try {
      const section = readMetisConfigSection(agentDir, "subagents").value;
      const enabled = isMetisConfigTable(section) ? section.enabled : undefined;
      if (typeof enabled !== "boolean") throw new Error("subagents.enabled must be a boolean");
      if (!enabled) return;
    } catch (error) {
      pi.on("session_start", (_event, ctx) => {
        ctx.ui.notify(`Metis subagents unavailable: ${String(error)}`, "warning");
      });
      return;
    }
    const subagentSkillPath = fileURLToPath(new URL("../../skills/subagent-delegation/SKILL.md", import.meta.url));
    const ownNames = new Set(descriptor.tools.map((tool) => tool.name));
    const hasConflict = (allTools: ReturnType<ExtensionAPI["getAllTools"]>) =>
      allTools.some(
        (tool) =>
          /(?:^|\/)pi-subagents(?:\/|$)/.test(tool.sourceInfo?.path ?? "") ||
          ["Agent", "SubagentWorkflow", "subagent"].includes(tool.name) ||
          (ownNames.has(tool.name.replace(/^pi_/, "subagents_")) && !isOwnToolPath(tool.sourceInfo?.path, descriptor.rel)),
      );
    const hasOwnTools = (allTools: ReturnType<ExtensionAPI["getAllTools"]>) =>
      allTools.some(
        (tool) =>
          ownNames.has(tool.name) &&
          tool.exposure === "deferred" &&
          isOwnToolPath(tool.sourceInfo?.path, descriptor.rel),
      );
    const facade = createLazyExtensionFacade(descriptor, loadRealModule, {
      deferToolsUntilSessionStart: true,
      onLightSessionStart: ({ pi: hostPi, ctx, registerFacadeTools }) => {
        if (hasConflict(hostPi.getAllTools())) {
          ctx.ui.notify(
            "Metis subagents inactive: another provider is loaded. Choose one in pi config and reload.",
            "warning",
          );
          return;
        }
        registerFacadeTools();
        const afterTools = hostPi.getAllTools();
        if (!hasOwnTools(afterTools)) return;
        const active = hostPi.getActiveTools();
        if (
          !active.includes("codemode") &&
          afterTools.some((tool) => tool.name === "codemode" && tool.sourceInfo?.path === "builtin:codemode")
        ) {
          hostPi.setActiveTools([...active, "codemode"]);
        }
      },
      shouldHydrateOnEvent: ({ eventName }) => eventName !== "resources_discover",
      handleUnhydratedEvent: ({ pi: hostPi, eventName }) => {
        if (eventName !== "resources_discover") return undefined;
        const allTools = hostPi.getAllTools();
        if (hasConflict(allTools)) return undefined;
        return hasOwnTools(allTools) ? { skillPaths: [subagentSkillPath] } : undefined;
      },
    });
    return facade(pi);
  };
}

export function createNeuralSearchLazyFacade(
  descriptor: LazyExtensionDescriptor,
  loadRealModule: () => Promise<DynamicExtensionModule>,
): ExtensionFactory {
  return function neuralSearchLazyEntry(pi: ExtensionAPI): void | Promise<void> {
    if (!loadNeuralSearchConfig().enabled) return;
    const facade = createLazyExtensionFacade(descriptor, loadRealModule, {
      onLightSessionStart: ({ pi: hostPi }) => {
        if (process.env.PI_AGENTS_MANAGED_CHILD === "1") return;
        const active = hostPi.getActiveTools();
        if (!active.includes("tool_search") && hostPi.getAllTools().some((tool) => tool.name === "tool_search")) {
          hostPi.setActiveTools([...active, "tool_search"]);
        }
      },
    });
    return facade(pi);
  };
}
