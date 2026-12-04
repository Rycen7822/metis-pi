import { createRequire } from "node:module";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

export type LazyHandler = (...args: unknown[]) => unknown;
export type CapturedCommand = { handler: (args: string, ctx: unknown) => Promise<void> | void };
export type CapturedShortcut = { handler: (ctx: unknown) => Promise<void> | void };

/** Cache a synchronous `createRequire(metaUrl)(specifier)` loader for lazy TUI-only modules. */
export function lazyRequireSync<T>(metaUrl: string, specifier: string): () => T {
  let cached: T | undefined;
  return () => (cached ??= createRequire(metaUrl)(specifier) as T);
}

/** Cache a dynamic import promise and clear it on rejection so subsequent calls can retry. */
export function lazyModule<T>(load: () => Promise<T>): () => Promise<T> {
  let pending: Promise<T> | undefined;
  return () => {
    if (!pending) {
      pending = load().catch((error) => {
        pending = undefined;
        throw error;
      });
    }
    return pending;
  };
}

/** Proxy `pi` so lazily hydrated modules register events locally instead of mutating host listeners mid-session. */
export function createEventProxy(
  pi: ExtensionAPI,
  overrides: Record<PropertyKey, unknown> = {},
): {
  pi: ExtensionAPI;
  run: (eventName: string, event: unknown, ctx: unknown) => Promise<unknown>;
  runSync: (eventName: string, event: unknown, ctx: unknown) => void;
} {
  const handlers = new Map<string, LazyHandler[]>();
  const proxyPi = new Proxy(pi, {
    get(target, prop) {
      if (prop === "on") {
        return (event: string, handler: LazyHandler) => {
          const list = handlers.get(event) ?? [];
          list.push(handler);
          handlers.set(event, list);
          return () => {
            const current = handlers.get(event);
            if (!current) return;
            const idx = current.indexOf(handler);
            if (idx >= 0) current.splice(idx, 1);
          };
        };
      }
      if (Object.prototype.hasOwnProperty.call(overrides, prop)) {
        return overrides[prop];
      }
      const value = Reflect.get(target, prop, target);
      return typeof value === "function" ? value.bind(target) : value;
    },
  });
  return {
    pi: proxyPi,
    async run(eventName: string, event: unknown, ctx: unknown): Promise<unknown> {
      let result: unknown;
      for (const handler of handlers.get(eventName) ?? []) {
        result = (await handler(event, ctx)) ?? result;
      }
      return result;
    },
    runSync(eventName: string, event: unknown, ctx: unknown): void {
      for (const handler of handlers.get(eventName) ?? []) {
        handler(event, ctx);
      }
    },
  };
}

const PLACEHOLDER_ACTION = Symbol.for("metis.placeholderAction");

export function isPlaceholderAction(value: unknown): boolean {
  return Boolean(value && typeof value === "object" && (value as Record<PropertyKey, unknown>)[PLACEHOLDER_ACTION]);
}

/** Placeholder action for deferred grouped tools hydrated on first execution. */
export function placeholderAction<T>(toolName: string, action: string): T {
  return {
    [PLACEHOLDER_ACTION]: true,
    name: action,
    label: action,
    description: "",
    parameters: { type: "object", properties: {} },
    async execute() {
      throw new Error(`${toolName} action "${action}" is unavailable`);
    },
  } as unknown as T;
}
