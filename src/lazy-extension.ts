import { existsSync, readFileSync } from "node:fs";
import { createRequire } from "node:module";
import path from "node:path";
import { fileURLToPath } from "node:url";
import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";

export type LazyHandler = (...args: unknown[]) => unknown;
export type CapturedCommand = { handler: (args: string, ctx: unknown) => Promise<void> | void };
export type CapturedShortcut = { handler: (ctx: unknown) => Promise<void> | void };

function parsePackageSpecifier(specifier: string): { pkgName: string; subpath: string } | undefined {
  if (!specifier || specifier.startsWith(".") || specifier.startsWith("/") || specifier.startsWith("node:")) {
    return undefined;
  }
  const parts = specifier.split("/");
  if (specifier.startsWith("@")) {
    if (parts.length < 2) return undefined;
    const pkgName = `${parts[0]}/${parts[1]}`;
    const rest = parts.slice(2).join("/");
    return { pkgName, subpath: rest ? `./${rest}` : "." };
  }
  const pkgName = parts[0]!;
  const rest = parts.slice(1).join("/");
  return { pkgName, subpath: rest ? `./${rest}` : "." };
}

function pickEsmExportTarget(entry: unknown): string | undefined {
  if (typeof entry === "string") return entry;
  if (!entry || typeof entry !== "object") return undefined;
  const rec = entry as Record<string, unknown>;
  for (const key of ["import", "node", "default"]) {
    const target = pickEsmExportTarget(rec[key]);
    if (target) return target;
  }
  return undefined;
}

function resolveEsmExportPath(metaUrl: string, specifier: string): string | undefined {
  const parsed = parsePackageSpecifier(specifier);
  if (!parsed) return undefined;
  const searchDirs: string[] = [];
  try {
    let dir = path.dirname(metaUrl.startsWith("file:") ? fileURLToPath(metaUrl) : path.resolve(metaUrl));
    while (true) {
      searchDirs.push(path.join(dir, "node_modules"));
      const parent = path.dirname(dir);
      if (parent === dir) break;
      dir = parent;
    }
  } catch {
  }
  const nodePath = process.env["NODE_PATH"];
  if (nodePath) {
    for (const entry of nodePath.split(path.delimiter)) {
      if (entry) searchDirs.push(entry);
    }
  }
  for (const nmDir of searchDirs) {
    const pkgDir = path.join(nmDir, ...parsed.pkgName.split("/"));
    const pkgJsonPath = path.join(pkgDir, "package.json");
    if (!existsSync(pkgJsonPath)) continue;
    try {
      const pkg = JSON.parse(readFileSync(pkgJsonPath, "utf8")) as {
        exports?: unknown;
        main?: unknown;
      };
      let target: string | undefined;
      if (pkg.exports && typeof pkg.exports === "object" && !Array.isArray(pkg.exports)) {
        const exportsMap = pkg.exports as Record<string, unknown>;
        if (Object.hasOwn(exportsMap, parsed.subpath)) {
          target = pickEsmExportTarget(exportsMap[parsed.subpath]);
        } else if (parsed.subpath === ".") {
          target = pickEsmExportTarget(pkg.exports);
        }
      } else if (parsed.subpath === "." && typeof pkg.exports === "string") {
        target = pkg.exports;
      }
      if (!target && parsed.subpath === "." && typeof pkg.main === "string") {
        target = pkg.main;
      }
      if (target) {
        const resolved = path.resolve(pkgDir, target);
        if (existsSync(resolved)) return resolved;
      }
    } catch {
    }
  }
  return undefined;
}

function getHostModule<T>(specifier: string): T | undefined {
  const hostMap = (globalThis as Record<symbol, Record<string, unknown> | undefined>)[
    Symbol.for("pi.host-modules.v1")
  ];
  return hostMap?.[specifier] as T | undefined;
}

export function loadHostPackageSync<T>(
  metaUrl: string,
  specifier: string,
  hostRequire?: (id: string) => unknown,
): T {
  const fromHost = getHostModule<T>(specifier);
  if (fromHost !== undefined) return fromHost;
  const req = createRequire(metaUrl);
  try {
    return req(specifier) as T;
  } catch (error) {
    const code = error && typeof error === "object" ? (error as { code?: unknown }).code : undefined;
    if (code === "ERR_PACKAGE_PATH_NOT_EXPORTED") {
      try {
        return req(fileURLToPath(import.meta.resolve(specifier))) as T;
      } catch (resolveErr) {
        const directPath = resolveEsmExportPath(metaUrl, specifier);
        if (directPath) return req(directPath) as T;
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

export function loadSharedModuleSync<T>(
  symbolKey: string,
  metaUrl: string,
  specifier: string,
  hostRequire?: (id: string) => unknown,
): T {
  const shared = (globalThis as Record<symbol, T | undefined>)[Symbol.for(symbolKey)];
  if (shared !== undefined) return shared;
  return (hostRequire ?? createRequire(metaUrl))(specifier) as T;
}

export function lazyRequireSync<T>(
  metaUrl: string,
  specifier: string,
  hostRequire?: (id: string) => unknown,
): () => T {
  let cached: T | undefined;
  return () => {
    if (cached !== undefined) return cached;
    const fromHost = getHostModule<T>(specifier);
    if (fromHost !== undefined) {
      cached = fromHost;
      return cached;
    }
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

/** Register thin event forwarders that delegate to a lazy proxy only after initialization. */
export function forwardEvents(
  pi: ExtensionAPI,
  events: readonly string[],
  isReady: () => boolean,
  run: (eventName: string, event: unknown, ctx: unknown) => unknown,
): void {
  const host = pi as unknown as {
    on(event: string, handler: (event: unknown, ctx: unknown) => unknown): unknown;
  };
  for (const eventName of events) {
    host.on(eventName, (event, ctx) => (isReady() ? run(eventName, event, ctx) : undefined));
  }
}

function isThenable(value: unknown): value is PromiseLike<unknown> {
  return (typeof value === "object" || typeof value === "function") && value !== null && typeof (value as PromiseLike<unknown>).then === "function";
}

export interface LazySessionController {
  readonly isInitialized: () => boolean;
  readonly generation: () => number;
  readonly ensureInitialized: () => Promise<void>;
}

export interface LazySessionControllerOptions {
  readonly proxy: ReturnType<typeof createEventProxy>;
  readonly load: (startEpoch: number) => Promise<boolean | void>;
  readonly afterSessionReplay?: (startEpoch: number) => Promise<void> | void;
  readonly onBeforeSession?: (type: "session_start" | "session_tree", event: unknown, ctx: ExtensionContext) => void;
  readonly shouldInitOnSession?: (ctx: ExtensionContext) => boolean;
  readonly onShutdown?: () => void;
  readonly forwardShutdown?: boolean;
  readonly requireMatchingEpoch?: boolean;
}

/** Shared lazy-init + pending-session-replay lifecycle for deferred extensions. */
export function createLazySessionController(
  pi: ExtensionAPI,
  options: LazySessionControllerOptions,
): LazySessionController {
  let initialized = false;
  let initPromise: Promise<void> | undefined;
  let gen = 0;
  let pendingSession: { type: "session_start" | "session_tree"; event: unknown; ctx: ExtensionContext } | undefined;

  const ensureInitialized = async (): Promise<void> => {
    if (initialized) return;
    if (initPromise) return initPromise;
    const startEpoch = gen;
    const pending = options.load(startEpoch)
      .then(async (proceed) => {
        if (proceed === false) {
          if (initPromise === pending) initPromise = undefined;
          return;
        }
        try {
          if (pendingSession && gen === startEpoch) {
            const session = pendingSession;
            pendingSession = undefined;
            await options.proxy.run(session.type, session.event, session.ctx);
          }
          if (gen === startEpoch) await options.afterSessionReplay?.(startEpoch);
        } finally {
          if (!options.requireMatchingEpoch || gen === startEpoch) {
            initialized = true;
          } else if (initPromise === pending) {
            initPromise = undefined;
          }
        }
      })
      .catch((error) => {
        if (initPromise === pending) initPromise = undefined;
        throw error;
      });
    initPromise = pending;
    return pending;
  };

  const onSession = async (type: "session_start" | "session_tree", event: unknown, ctx: ExtensionContext): Promise<void> => {
    options.onBeforeSession?.(type, event, ctx);
    if (initPromise) await initPromise.catch(() => {});
    if (initialized) {
      await options.proxy.run(type, event, ctx);
      return;
    }
    pendingSession = { type, event, ctx };
    if (options.shouldInitOnSession?.(ctx)) await ensureInitialized();
  };

  pi.on("session_start", (event, ctx) => onSession("session_start", event, ctx));
  pi.on("session_tree", (event, ctx) => onSession("session_tree", event, ctx));
  pi.on("session_shutdown", async (event, ctx) => {
    gen++;
    pendingSession = undefined;
    options.onShutdown?.();
    if (options.forwardShutdown) {
      if (initPromise) await initPromise.catch(() => {});
      if (initialized) await options.proxy.run("session_shutdown", event, ctx);
    }
  });

  return {
    isInitialized: () => initialized,
    generation: () => gen,
    ensureInitialized,
  };
}

/** Register a one-shot async initializer on the first active `session_start`, fenced against `session_shutdown`. */
export function registerOnceOnSessionStart(
  pi: ExtensionAPI,
  loadAndRegister: () => Promise<() => void>,
): void {
  let active = false;
  let generation = 0;
  let registered = false;

  pi.on("session_start", async () => {
    active = true;
    const epoch = ++generation;
    if (registered) return;
    const register = await loadAndRegister();
    if (!active || epoch !== generation || registered) return;
    registered = true;
    register();
  });
  pi.on("session_shutdown", () => {
    active = false;
    generation++;
  });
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
