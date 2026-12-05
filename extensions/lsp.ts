// Metis-maintained pi-lsp 0.49.9; provenance and local changes: src/pi-lsp/METIS.md.
import { defineTool, getAgentDir, type ExtensionAPI, type ExtensionContext, type ToolDefinition } from "@earendil-works/pi-coding-agent";
import { StringEnum } from "@earendil-works/pi-ai";
import { Type } from "typebox";
import { metisConfigPath, parseMetisConfig, readMetisConfigText } from "../src/configuration/store.ts";
import { createEventProxy, lazyModule } from "../src/lazy-extension.ts";

type CapturedCommand = { handler: (args: string, ctx: ExtensionContext) => Promise<void> | void };

const loadLspModule = lazyModule(() => import("../src/pi-lsp/pi-lsp.ts"));
const loadLspAdapters = lazyModule(() => import("../src/pi-lsp/adapters.ts"));

function formatError(error: unknown): string {
  return error instanceof Error ? error.message : String(error);
}

function clearLspStatus(ctx: ExtensionContext): void {
  try {
    ctx.ui?.setStatus?.("lsp", undefined);
  } catch {
  }
}

const LSP_PARAMETERS = Type.Object({
  action: StringEnum(["diagnostics", "fix"] as const),
  paths: Type.Optional(Type.Array(Type.String(), { description: "Diagnostics: files/directories; defaults to root." })),
  root: Type.Optional(Type.String({ description: "Workspace root; defaults to cwd." })),
  limit: Type.Optional(Type.Number({ description: "Diagnostics: maximum files per server." })),
  server: Type.Optional(Type.Union([Type.String(), Type.Array(Type.String())], {
    description: "Configured server(s); fix accepts one. Defaults to extension routing.",
  })),
  path: Type.Optional(Type.String({ description: "Fix: required file path." })),
  write: Type.Optional(Type.Boolean({ description: "Fix: write changes; default false (preview)." })),
  kind: Type.Optional(Type.String({ description: "Fix: source action; default source.fixAll." })),
});

interface LoadedLspRuntime {
  tool: ToolDefinition;
  command: CapturedCommand;
  run: (eventName: string, event: unknown, ctx: unknown) => unknown;
}

export default function lsp(pi: ExtensionAPI) {
  let runtime: LoadedLspRuntime | undefined;
  let runtimePromise: Promise<LoadedLspRuntime> | undefined;

  const sessions = new WeakMap<object, { generation: number; pending: Set<AbortController> }>();
  const sessionState = (key: object) => {
    let state = sessions.get(key);
    if (!state) {
      state = { generation: 0, pending: new Set() };
      sessions.set(key, state);
    }
    return state;
  };
  const abortPending = (state: { pending: Set<AbortController> }) => {
    for (const controller of state.pending) controller.abort();
    state.pending.clear();
  };

  const ensureRuntime = async (): Promise<LoadedLspRuntime> => {
    if (runtime) return runtime;
    if (runtimePromise) return runtimePromise;
    runtimePromise = loadLspModule()
      .then(({ default: initLsp }) => {
        let capturedTool: ToolDefinition | undefined;
        let capturedCommand: CapturedCommand | undefined;
        const proxy = createEventProxy(pi, {
          registerTool: (tool: ToolDefinition) => { capturedTool = tool; },
          registerCommand: (_name: string, command: CapturedCommand) => { capturedCommand = command; },
        });
        initLsp(proxy.pi);
        if (!capturedTool || !capturedCommand) {
          throw new Error("LSP runtime failed to register tool and command");
        }
        const loaded: LoadedLspRuntime = { tool: capturedTool, command: capturedCommand, run: proxy.run };
        runtime = loaded;
        return loaded;
      })
      .catch((error) => {
        runtimePromise = undefined;
        throw error;
      });
    return runtimePromise;
  };

  const runRuntimeHandlers = async (loaded: LoadedLspRuntime, eventName: string, event: unknown, ctx: ExtensionContext): Promise<void> => {
    await Promise.resolve(loaded.run(eventName, event, ctx));
  };

  const lspTool = defineTool({
    name: "lsp",
    label: "LSP",
    description: "Use configured LSP servers: diagnostics checks files; fix applies source fixes or organizes imports (preview unless write=true).",
    promptSnippet: "Get LSP diagnostics or preview/apply source actions",
    promptGuidelines: [
      "Use lsp action=diagnostics for configured-server diagnostics, or action=fix for supported source actions; "
        + "set kind for actions such as source.organizeImports.",
      "Set server only for a user-requested server or ambiguous routing. Diagnostics accepts multiple servers; fix accepts one.",
      "If a configured command is missing, report it and suggest installing it or updating metis-pi.toml [lsp].",
    ],
    parameters: LSP_PARAMETERS,
    async execute(id, params, signal, onUpdate, ctx) {
      const state = sessionState(ctx.sessionManager);
      const startGeneration = state.generation;
      const bootController = new AbortController();
      state.pending.add(bootController);
      try {
        const loaded = await ensureRuntime();
        if (bootController.signal.aborted || state.generation !== startGeneration) {
          throw new Error("LSP request cancelled");
        }
        signal?.throwIfAborted();
        return await loaded.tool.execute(id, params, signal, onUpdate, ctx);
      } finally {
        state.pending.delete(bootController);
      }
    },
  });

  pi.registerTool(lspTool);
  pi.registerCommand("lsp", {
    description: "Show LSP commands configured in metis-pi.toml [lsp]",
    handler: async (args, ctx) => {
      const loaded = await ensureRuntime();
      await loaded.command.handler(args, ctx);
    },
  });
  pi.on("session_start", async (event, ctx) => {
    const state = sessionState(ctx.sessionManager);
    const epoch = ++state.generation;
    abortPending(state);
    if (runtime) {
      await runRuntimeHandlers(runtime, "session_start", event, ctx);
      return;
    }
    clearLspStatus(ctx);
    const agentDir = getAgentDir();
    try {
      const text = readMetisConfigText(agentDir);
      if (text === undefined) return;
      const parsed = parseMetisConfig(text, metisConfigPath(agentDir));
      if (!Object.hasOwn(parsed, "lsp")) return;
      const { loadRuntime } = await loadLspAdapters();
      if (epoch !== state.generation) return;
      loadRuntime();
    } catch (error) {
      if (epoch === state.generation) {
        ctx.ui.notify(`LSP config invalid: ${formatError(error)}`, "warning");
      }
    }
  });
  pi.on("session_shutdown", async (event, ctx) => {
    const state = sessionState(ctx.sessionManager);
    state.generation++;
    abortPending(state);
    if (runtimePromise) await runtimePromise.catch(() => {});
    if (runtime) {
      await runRuntimeHandlers(runtime, "session_shutdown", event, ctx);
      return;
    }
    clearLspStatus(ctx);
  });
}
