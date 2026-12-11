import { validateToolArguments, type JsonObject } from "@earendil-works/pi-ai";
import type { ToolDefinition } from "@earendil-works/pi-coding-agent";
import { isPlaceholderAction, loadSharedModuleSync } from "./lazy-extension.ts";
import { safeText } from "./presentation/terminal-text.ts";
import { Type } from "typebox";

type ToolLayout = Pick<typeof import("./presentation/components/tool-layout.ts"), "toolCall" | "toolResultBody">;
let cachedToolLayout: ToolLayout | undefined;
const loadToolLayoutSync = () =>
  (cachedToolLayout ??= loadSharedModuleSync<ToolLayout>(
    "metis-pi.tool-layout.v1",
    import.meta.url,
    "./presentation/components/tool-layout.ts",
    typeof require === "function" ? require : undefined,
  ));

export type ActionTool = ToolDefinition<any, any>;

interface ActionSignatureEntry {
  readonly line: string;
  readonly placeholder: boolean;
}

interface RegistrationSignatures {
  readonly name: string;
  readonly signatures: Map<string, ActionSignatureEntry>;
  hydrated: boolean;
}

export interface ToolParameterRef {
  readonly name: string;
  readonly parameters?: unknown;
}

const registeredActionSignatures = new Map<string, Map<string, ActionSignatureEntry>>();
const registrationByParameters = new WeakMap<object, RegistrationSignatures>();

function compactSchemaType(schema: unknown): string {
  if (!schema || typeof schema !== "object") return "any";
  const record = schema as Record<string, unknown>;
  if (typeof record.const === "string" || typeof record.const === "number" || typeof record.const === "boolean") {
    return String(record.const);
  }
  if (Array.isArray(record.enum) && record.enum.length > 0 && record.enum.length <= 4) {
    const vals = record.enum.filter(v => typeof v === "string" || typeof v === "number" || typeof v === "boolean");
    if (vals.length === record.enum.length) return vals.join("|");
  }
  if (Array.isArray(record.anyOf) && record.anyOf.length > 0) {
    const parts = record.anyOf.map(compactSchemaType).filter((v, i, arr) => arr.indexOf(v) === i);
    return parts.slice(0, 3).join("|");
  }
  if (record.type === "array") return `${compactSchemaType(record.items)}[]`;
  if (typeof record.type === "string") return record.type;
  return "any";
}

export function formatActionSignature(toolName: string, actionName: string, parameters: unknown): string {
  const schema = parameters && typeof parameters === "object" ? parameters as Record<string, unknown> : {};
  const properties = schema.properties && typeof schema.properties === "object"
    ? schema.properties as Record<string, unknown>
    : {};
  const required = new Set(Array.isArray(schema.required) ? schema.required.filter((v): v is string => typeof v === "string") : []);
  const fields = Object.entries(properties).slice(0, 10).map(([key, prop]) =>
    `${key}${required.has(key) ? "*" : "?"}:${compactSchemaType(prop)}`);
  const suffix = Object.keys(properties).length > 10 ? ", …" : "";
  return `- ${toolName}(action="${actionName}", params={${fields.join(", ")}${suffix}})`;
}

export function updateDeferredActionSignatures(
  name: string,
  actions: ReadonlyMap<string, ActionTool>,
  registrationParameters?: object,
): void {
  const globalNext = new Map<string, ActionSignatureEntry>(registeredActionSignatures.get(name));
  const candidate = registrationParameters ? registrationByParameters.get(registrationParameters) : undefined;
  const registration = candidate && candidate.name === name ? candidate : undefined;
  if (registration) registration.signatures.clear();
  let sawNonPlaceholder = false;
  for (const [actionName, definition] of actions) {
    const placeholder = isPlaceholderAction(definition);
    if (!placeholder) sawNonPlaceholder = true;
    const entry: ActionSignatureEntry = {
      line: formatActionSignature(name, actionName, definition.parameters),
      placeholder,
    };
    registration?.signatures.set(actionName, entry);
    const prevGlobal = globalNext.get(actionName);
    if (!placeholder || !prevGlobal || prevGlobal.placeholder) {
      globalNext.set(actionName, entry);
    }
  }
  if (registration && (sawNonPlaceholder || actions.size === 0)) {
    registration.hydrated = true;
  }
  registeredActionSignatures.set(name, globalNext);
}

export function formatDeferredActionSignatures(
  hotActions: ReadonlyMap<string, readonly string[]>,
  maxBytes = 1500,
  liveTools?: readonly ToolParameterRef[],
): string {
  if (maxBytes <= 0 || !hotActions.size) return "";
  const liveByName = liveTools ? new Map(liveTools.map(tool => [tool.name, tool.parameters])) : undefined;
  const lines: string[] = [];
  let bytes = 0;
  for (const [toolName, actions] of hotActions) {
    const globalCatalog = registeredActionSignatures.get(toolName);
    let registration: RegistrationSignatures | undefined;
    if (liveByName) {
      const params = liveByName.get(toolName);
      if (!params || typeof params !== "object") continue;
      registration = registrationByParameters.get(params);
      if (!registration || registration.name !== toolName) continue;
    } else if (!globalCatalog) {
      continue;
    }
    for (const action of actions) {
      const entry = registration ? registration.signatures.get(action) : globalCatalog?.get(action);
      if (!entry) continue;
      const cached = entry.placeholder && (!registration || !registration.hydrated)
        ? globalCatalog?.get(action)
        : undefined;
      const line = cached && !cached.placeholder ? cached.line : entry.line;
      const cost = Buffer.byteLength(line) + (lines.length ? 1 : 0);
      if (bytes + cost > maxBytes) return lines.join("\n");
      lines.push(line);
      bytes += cost;
    }
  }
  return lines.join("\n");
}

export function createDeferredActionTool(
  name: string,
  description: string,
  actions: ReadonlyMap<string, ActionTool>,
) {
  const names = [...actions.keys()];
  const parameters = Type.Object({
    action: Type.Unsafe<string>({ type: "string", enum: ["describe", ...names] }),
    target: Type.Optional(Type.Unsafe<string>({ type: "string", enum: names })),
    params: Type.Optional(Type.Record(Type.String(), Type.Unknown())),
  });
  registrationByParameters.set(parameters, { name, signatures: new Map(), hydrated: false });
  updateDeferredActionSignatures(name, actions, parameters);
  const tool: ToolDefinition<typeof parameters, Record<string, unknown>> = {
    name,
    label: name,
    description: `${description} Actions: ${names.join(", ")}. ` +
      "Use action=describe with target set to an action to read its exact parameters, then supply params.",
    parameters,
    outputSchema: Type.Unknown(),
    exposure: "deferred",
    renderShell: "self",
    async execute(id, input, signal, onUpdate, ctx) {
      const action = input.action === "describe" ? input.target : input.action;
      const definition = action ? actions.get(action) : undefined;
      if (!definition) throw new Error(`Choose an available action: ${[...actions.keys()].join(", ")}`);
      if (input.action === "describe") {
        const text = JSON.stringify({
          action, description: definition.description, parameters: definition.parameters,
          outputSchema: definition.outputSchema ?? Type.String(),
        });
        return {
          content: [{ type: "text", text }],
          structuredContent: JSON.parse(text),
          details: { metisAction: "describe", target: action },
        };
      }
      const params = input.params ?? {};
      const prepared = definition.prepareArguments ? definition.prepareArguments(params) : params;
      const args = validateToolArguments(definition, {
        type: "toolCall", id, name: definition.name, arguments: prepared as JsonObject,
      });
      const decorate = (result: Awaited<ReturnType<ToolDefinition["execute"]>>) => ({
        ...result,
        details: { ...(result.details && typeof result.details === "object" ? result.details : {}), metisAction: action },
      });
      const result = await definition.execute(id, args, signal, onUpdate && (update => onUpdate(decorate(update))), ctx);
      return {
        ...decorate(result),
        structuredContent: definition.outputSchema && result.structuredContent !== undefined
          ? result.structuredContent
          : result.content.filter(item => item.type === "text").map(item => item.text).join("\n"),
      };
    },
    renderCall(input, theme, ctx) {
      const definition = actions.get(input.action);
      if (definition?.renderCall) return definition.renderCall(input.params ?? {}, theme, ctx);
      const { toolCall } = loadToolLayoutSync();
      return toolCall(theme.fg("toolTitle", safeText(`${name} ${input.action ?? ""}`)),
        input.target ? [theme.fg("accent", safeText(input.target))] : [], theme, ctx);
    },
    renderResult(result, options, theme, ctx) {
      const action = result.details?.metisAction;
      const definition = typeof action === "string" ? actions.get(action) : undefined;
      if (definition?.renderResult) return definition.renderResult(result, options, theme, ctx);
      const target = result.details?.target ?? "";
      const text = action === "describe" && !options.expanded
        ? `${name}: ${target} parameters`
        : result.content.filter(item => item.type === "text").map(item => item.text).join("\n");
      const { toolResultBody } = loadToolLayoutSync();
      return toolResultBody(theme.fg(ctx?.isError ? "error" : "toolOutput", safeText(text)), theme);
    },
  };
  return tool;
}
