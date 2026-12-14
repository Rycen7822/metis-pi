import { Type, type TProperties, type TObject, type Static } from "typebox";
import {
  createEditToolDefinition,
  createWriteToolDefinition,
  defineTool,
  type ExtensionAPI,
  type ToolDefinition,
} from "@earendil-works/pi-coding-agent";
import { resolveNativeMutationPath } from "../src/file-changes/path.ts";
export { resolveNativeMutationPath } from "../src/file-changes/path.ts";
import { lazyModule } from "../src/lazy-extension.ts";

const loadActionFusion = lazyModule(() => import("../src/execution/action-fusion.ts"));
const loadActionFusionCommand = lazyModule(() => import("../src/execution/action-fusion-command.ts"));
const loadFileDiff = lazyModule(() => import("../src/file-changes/diff.ts"));

const THEN_RUN_SCHEMA = Type.Optional(
  Type.Object(
    {
      command: Type.String({ description: "Already-chosen command to run after the entire mutation succeeds" }),
      timeout: Type.Optional(Type.Number({ description: "Execution timeout in seconds; no default timeout" })),
    },
    {
      additionalProperties: false,
      description:
        "Fuse a known follow-up command. Failure keeps the mutation. Omit when the next command requires inspecting the mutation result.",
    },
  ),
);

function wrapNative<P extends TProperties, D, S>(base: ToolDefinition<TObject<P>, D, S>) {
  const { renderCall: _rc, renderResult: _rr, ...rest } = base;
  const parameters = Type.Object({ ...base.parameters.properties, then_run: THEN_RUN_SCHEMA });
  return defineTool({
    ...rest,
    parameters,
    prepareArguments(args) {
      const prepared = base.prepareArguments?.(args) ?? args;
      const raw = args && typeof args === "object" ? args as Record<string, unknown> : {};
      return { ...(prepared as object), ...(Object.hasOwn(raw, "then_run") ? { then_run: raw.then_run } : {}) } as Static<typeof parameters>;
    },
    async execute(id, params, signal, onUpdate, ctx) {
      const raw = params as Record<string, unknown>;
      if (typeof raw.path !== "string") throw new Error("Mutation requires a path");
      const path = resolveNativeMutationPath(ctx.cwd, raw.path);
      const { executeFusion } = await loadActionFusion();
      return executeFusion({
        paths: [path],
        thenRun: raw.then_run,
        signal,
        async mutate() {
          const diff = base.name === "write" ? await loadFileDiff() : undefined;
          const before = diff ? diff.snapshotFile(path) : undefined;
          const result = await base.execute(
            id,
            params as Static<TObject<P>>,
            signal,
            raw.then_run === undefined ? onUpdate : undefined,
            ctx,
          );
          if (!before || !diff || typeof raw.content !== "string") return result;
          const oversizedExpected = Buffer.byteLength(raw.content, "utf8") > diff.MAX_SNAPSHOT_BYTES;
          const metisWriteDiff = await diff.computeWriteDiffFileAsync(
            before,
            path,
            oversizedExpected ? undefined : raw.content,
            oversizedExpected,
          );
          return {
            ...result,
            details: {
              ...(result.details && typeof result.details === "object" ? result.details : {}),
              metisWriteDiff,
            },
          };
        },
        run: async (input, abort, update) => {
          const { runNativeFusionCommand } = await loadActionFusionCommand();
          return runNativeFusionCommand(input, ctx, abort, update);
        },
        onUpdate,
      });
    },
  } satisfies ToolDefinition<typeof parameters, unknown, S>);
}

export function createNativeFusionTool(name: "edit" | "write", cwd: string) {
  return name === "write" ? wrapNative(createWriteToolDefinition(cwd)) : wrapNative(createEditToolDefinition(cwd));
}

export default function actionFusion(pi: ExtensionAPI): void {
  const owned = new Set<string>();
  const active = new Set<AbortController>();
  pi.on("session_start", (_event, ctx) => {
    for (const name of ["edit", "write"] as const) {
      if (owned.has(name)) continue;
      const tool = pi.getAllTools().find(tool => tool.name === name);
      if (tool?.sourceInfo?.source !== "builtin" || tool.sourceInfo.path !== `builtin:${name}`) continue;
      const definition = createNativeFusionTool(name, ctx.cwd);
      pi.registerTool({ ...definition, async execute(id, input, signal, update, context) {
        const controller = new AbortController();
        const abort = () => controller.abort();
        if (signal?.aborted) abort();
        signal?.addEventListener("abort", abort, { once: true });
        active.add(controller);
        try { return await definition.execute(id, input, controller.signal, update, context); }
        finally { active.delete(controller); signal?.removeEventListener("abort", abort); }
      } });
      owned.add(name);
    }
  });
  pi.on("tool_result", async event => {
    if (!owned.has(event.toolName) || !event.details || typeof event.details !== "object" || !("metisActionFusion" in event.details)) {
      return undefined;
    }
    const { fusionFailed } = await loadActionFusion();
    if (fusionFailed(event.details)) return { isError: true };
    return undefined;
  });
  pi.on("session_shutdown", () => { for (const controller of active) controller.abort(); });
}
