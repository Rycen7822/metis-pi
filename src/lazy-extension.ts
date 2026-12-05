import { createRequire } from "node:module";
import { fileURLToPath } from "node:url";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";

export type LazyHandler = (...args: unknown[]) => unknown;
export type CapturedCommand = { handler: (args: string, ctx: unknown) => Promise<void> | void };
export type CapturedShortcut = { handler: (ctx: unknown) => Promise<void> | void };

export function loadHostPackageSync<T>(
  metaUrl: string,
  specifier: string,
  hostRequire?: (id: string) => unknown,
): T {
  const req = createRequire(metaUrl);
  try {
    return req(specifier) as T;
  } catch (error) {
    const code = error && typeof error === "object" ? (error as { code?: unknown }).code : undefined;
    if (code === "ERR_PACKAGE_PATH_NOT_EXPORTED") {
      try {
        return req(fileURLToPath(import.meta.resolve(specifier))) as T;
      } catch (resolveErr) {
        const resolveCode =
          resolveErr && typeof resolveErr === "object" ? (resolveErr as { code?: unknown }).code : undefined;
        if (hostRequire && (resolveCode === "ERR_MODULE_NOT_FOUND" || resolveCode === "MODULE_NOT_FOUND")) {
          return hostRequire(specifier) as T;
        }
        throw resolveErr;
      }
    }
    if (hostRequire && code === "MODULE_NOT_FOUND") {
      return hostRequire(specifier) as T;
    }
    throw error;
  }
}

export function lazyRequireSync<T>(
  metaUrl: string,
  specifier: string,
  hostRequire?: (id: string) => unknown,
): () => T {
  let cached: T | undefined;
  return () => {
    if (cached !== undefined) return cached;
    if (hostRequire) {
      try {
        cached = hostRequire(specifier) as T;
        return cached;
      } catch (error) {
        if (!error || typeof error !== "object" || (error as { code?: unknown }).code !== "MODULE_NOT_FOUND") {
          throw error;
        }
      }
    }
    cached = createRequire(metaUrl)(specifier) as T;
    return cached;
  };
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
  run: (eventName: string, event: unknown, ctx: unknown) => unknown;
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
    run(eventName: string, event: unknown, ctx: unknown): unknown {
      const list = handlers.get(eventName) ?? [];
      let result: unknown;
      for (let i = 0; i < list.length; i++) {
        const value = list[i]!(event, ctx);
        if (isThenable(value)) {
          return (async () => {
            let asyncResult = (await value) ?? result;
            for (let j = i + 1; j < list.length; j++) {
              const next = list[j]!(event, ctx);
              asyncResult = (isThenable(next) ? await next : next) ?? asyncResult;
            }
            return asyncResult;
          })();
        }
        if (value !== undefined) result = value;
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

function isThenable(value: unknown): value is PromiseLike<unknown> {
  return (typeof value === "object" || typeof value === "function") && value !== null && typeof (value as PromiseLike<unknown>).then === "function";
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
