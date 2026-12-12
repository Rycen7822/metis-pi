import { getAgentDir, type ExtensionAPI, type ExtensionContext, type ToolDefinition } from "@earendil-works/pi-coding-agent";
import { mcpEnabled, mcpNamespace, readMcpConfiguration, type McpConfiguration } from "../src/mcp/config.ts";
import type { McpServerSession } from "../src/mcp/session.ts";
import { commandChoices } from "../src/command-completions.ts";
import {
  MCP_BRIDGE_ID,
  McpPanelBridge,
  type McpServerConnectionStatus,
  type McpServerPanelItem,
} from "../src/tui-host/metis-bridges/mcp-panel.ts";
import { ensureNativeBridge, isNativeUiMode } from "../src/tui-host/metis-bridges/native-hook.ts";

export default function mcp(pi: ExtensionAPI) {
  const agentDir = getAgentDir();
  try {
    if (!mcpEnabled(agentDir)) return;
  } catch {
    pi.on("session_start", (_event, ctx) =>
      ctx.ui.notify("Metis MCP disabled: invalid global metis configuration", "warning"),
    );
    return;
  }
  const owned = new Map<string, ToolDefinition>();
  let servers = new Map<string, McpServerSession>();
  let ready = new Map<string, Promise<void>>();
  type PendingEntry = {
    server: McpServerSession;
    epoch: number;
    activeCount: number;
    settle: (reportFailure: boolean, error?: unknown) => void;
  };
  const pendingEntries = new Map<string, PendingEntry>();
  let current: ExtensionContext;
  let generation = 0,
    trusted = false,
    resetting = false;
  let config: McpConfiguration | undefined;
  const enabledOverrides = new Map<string, boolean>();
  const warnings = new Set<string>();
  let runtime: Awaited<ReturnType<typeof load>>;
  let nativeMcpBridge: McpPanelBridge | undefined;

  function toPanelStatus(server: McpServerSession): McpServerConnectionStatus {
    const raw = String(server.state);
    if (raw === "connected" || raw === "ready") return "connected";
    if (raw === "connecting" || raw === "discovering") return "connecting";
    if (raw === "auth-required" || raw === "auth_required" || raw === "needs-auth") return "auth_required";
    if (raw === "error" || raw === "failed" || server.error) return "error";
    return "disconnected";
  }

  function isServerEnabled(entry: McpConfiguration["servers"][number]): boolean {
    const override = enabledOverrides.get(entry.name);
    return override !== undefined ? override : entry.config.enabled !== false;
  }

  function toPanelItem(
    entry: McpConfiguration["servers"][number],
    active: McpServerSession | undefined,
    enabled: boolean,
  ): McpServerPanelItem {
    return {
      name: entry.name,
      transport: "url" in entry.config ? "http" : "stdio",
      status: !enabled ? "disabled" : active ? toPanelStatus(active) : "disconnected",
      enabled,
      toolsCount: active ? active.catalog.tools.length : 0,
      resourceCount: active ? active.catalog.resources.length : 0,
      tools: active ? active.catalog.tools.map((t) => t.name) : [],
      cached: active?.cached ?? false,
      ...(active?.error ? { error: active.error } : {}),
      supportsAuth: "url" in entry.config,
    };
  }

  function listPanelServers(): McpServerPanelItem[] {
    if (config?.servers.length) {
      return config.servers.map((entry) => toPanelItem(entry, servers.get(entry.name), isServerEnabled(entry)));
    }
    return [...servers.values()].map((server) => toPanelItem(server.entry, server, server.entry.config.enabled !== false));
  }

  function createServerSession(
    entry: McpConfiguration["servers"][number],
    cwd: string,
    epoch: number,
    cache: InstanceType<NonNullable<typeof runtime>["CatalogCache"]>,
  ): McpServerSession {
    const server = new runtime!.McpServerSession(
      entry,
      cwd,
      agentDir,
      config!.policy,
      cache,
      () => current,
      () => {
        if (generation === epoch && servers.get(entry.name) === server) sync();
      },
    );
    const prev = servers.get(entry.name);
    if (prev) void prev.shutdown().catch(() => {});
    servers.set(entry.name, server);
    return server;
  }

  function syncAndRefreshPanel(ctx: ExtensionContext): void {
    sync();
    if (isNativeUiMode(ctx)) {
      void ensureNativeMcpBridge(ctx)?.refresh();
    }
  }

  const isIndirectExposure = (exposure: string | undefined) => exposure === "codemode" || exposure === "deferred";

  function hasIndirectTools(entry: McpConfiguration["servers"][number]): boolean {
    return (
      isIndirectExposure(entry.config.exposure ?? "codemode") ||
      Object.values(entry.config.toolExposure ?? {}).some(isIndirectExposure)
    );
  }

  function pendingFailureReason(server: McpServerSession, caughtError?: unknown): string | undefined {
    if (server.state === "needs-auth") return server.error ?? `Sign in with pi mcp login ${server.entry.name}`;
    if (server.state === "failed" || server.error) {
      return server.error ?? `MCP server "${server.entry.name}" failed to connect`;
    }
    if (caughtError !== undefined && !server.closed) {
      return caughtError instanceof Error ? caughtError.message : String(caughtError);
    }
    return undefined;
  }

  function settleAllPending(): void {
    for (const entry of [...pendingEntries.values()]) entry.settle(false);
  }

  const isCurrentServer = (server: McpServerSession, epoch: number) =>
    generation === epoch && !server.closed && servers.get(server.entry.name) === server;

  const catchError = (promise: Promise<unknown>): Promise<unknown> => promise.then(() => undefined, (err) => err);

  function makePendingReleaser(entry: PendingEntry): (reportFailure: boolean, error?: unknown) => void {
    let released = false;
    return (reportFailure: boolean, error?: unknown) => {
      if (released) return;
      released = true;
      if (entry.activeCount > 1) {
        entry.activeCount--;
        return;
      }
      entry.settle(reportFailure, error);
    };
  }

  function registerPending(
    server: McpServerSession,
    epoch: number,
  ): ((reportFailure: boolean, error?: unknown) => void) | undefined {
    const name = server.entry.name;
    if (!runtime || !hasIndirectTools(server.entry) || !isCurrentServer(server, epoch)) return undefined;
    const existing = pendingEntries.get(name);
    if (existing) {
      if (existing.server === server && existing.epoch === epoch) {
        existing.activeCount++;
        return makePendingReleaser(existing);
      }
      existing.settle(false);
    }
    const { promise, resolve, reject } = Promise.withResolvers<void>();
    pi.registerPendingNamespace(runtime.serverNamespace(server.entry), promise);
    let settled = false;
    const entry: PendingEntry = {
      server,
      epoch,
      activeCount: 1,
      settle: (reportFailure: boolean, error?: unknown) => {
        if (settled) return;
        settled = true;
        if (pendingEntries.get(name) === entry) pendingEntries.delete(name);
        if (generation === epoch && servers.get(name) === server) sync();
        const reason = reportFailure ? pendingFailureReason(server, error) : undefined;
        if (reason) reject(new Error(reason));
        else resolve();
      },
    };
    pendingEntries.set(name, entry);
    return makePendingReleaser(entry);
  }

  async function runWithPending(
    server: McpServerSession,
    run: () => Promise<unknown>,
    epoch = generation,
  ): Promise<void> {
    const finish = server.catalog.tools.length === 0 ? registerPending(server, epoch) : undefined;
    const caught = await catchError(Promise.resolve().then(run));
    finish?.(true, caught);
  }

  async function toggleServer(serverName: string, enabled: boolean): Promise<void> {
    const entry = config?.servers.find((item) => item.name === serverName);
    enabledOverrides.set(serverName, enabled);
    if (!enabled) {
      const existing = servers.get(serverName);
      servers.delete(serverName);
      ready.delete(serverName);
      pendingEntries.get(serverName)?.settle(false);
      sync();
      if (existing) await existing.shutdown().catch(() => {});
      return;
    }
    if (!entry || !config?.policy.enabled || resetting || servers.has(serverName)) {
      sync();
      return;
    }
    const epoch = generation;
    runtime ??= await load();
    if (generation !== epoch || resetting || enabledOverrides.get(serverName) !== true || servers.has(serverName)) {
      sync();
      return;
    }
    const cache = new runtime.CatalogCache(agentDir);
    const activeEntry = { ...entry, config: { ...entry.config, enabled: true } };
    const server = createServerSession(activeEntry, current.cwd, epoch, cache);
    const { promise, resolve: done } = Promise.withResolvers<void>();
    ready.set(entry.name, promise);
    sync();
    try {
      const restored = await server.restore().catch(() => false);
      if (!restored && isCurrentServer(server, epoch)) {
        await runWithPending(server, () => server.discover(true), epoch);
      }
    } finally {
      if (generation === epoch && servers.get(entry.name) === server) sync();
      done();
    }
  }

  function ensureNativeMcpBridge(ctx: ExtensionContext): McpPanelBridge | undefined {
    if (!isNativeUiMode(ctx)) return undefined;
    const bridge =
      ensureNativeBridge(ctx.ui, MCP_BRIDGE_ID, () => nativeMcpBridge ?? new McpPanelBridge()) ??
      (nativeMcpBridge ??= new McpPanelBridge());
    nativeMcpBridge = bridge;
    bridge.setController({
      listServers: () => listPanelServers(),
      getErrors: () => config?.errors ?? [],
      reconnect: async (serverName) => {
        const selected = [...servers.values()].filter((s) => !serverName || s.entry.name === serverName);
        await Promise.all(selected.map((s) => runWithPending(s, () => s.refresh())));
      },
      authenticate: async (serverName, mode) => {
        const target = servers.get(serverName);
        if (mode === "logout") {
          let cleared = false;
          if (target) {
            cleared = await target.logout();
          } else {
            const entry = config?.servers.find((item) => item.name === serverName);
            if (entry && "url" in entry.config) {
              const { McpCredentials } = await import("../src/mcp/auth.ts");
              cleared = await new McpCredentials(agentDir, entry).clear();
            }
          }
          sync();
          current?.ui.notify(
            cleared
              ? `Signed out of MCP server "${serverName}".`
              : `No saved OAuth credentials found for "${serverName}".`,
            "info",
          );
          return;
        }
        const epoch = generation;
        if (target && (await target.authorizationChanged().catch(() => false))) {
          if (!isCurrentServer(target, epoch)) return;
          await runWithPending(target, () => target.discover(true), epoch);
          if (!isCurrentServer(target, epoch)) return;
          sync();
          current?.ui.notify(`Refreshed OAuth authorization for "${serverName}".`, "info");
          return;
        }
        current?.ui.notify(
          `Run \`pi mcp login ${serverName}\` in a terminal to sign in to ${serverName}, then press r to refresh.`,
          "info",
        );
      },
      toggle: async (serverName, enabled) => {
        await toggleServer(serverName, enabled);
      },
      reload: async () => {
        enabledOverrides.clear();
        await reset(current);
      },
    });
    return bridge;
  }
  async function load() {
    const [session, catalog, tools] = await Promise.all([
      import("../src/mcp/session.ts"),
      import("../src/mcp/catalog.ts"),
      import("../src/mcp/tools.ts"),
    ]);
    return { ...session, ...catalog, ...tools };
  }
  function sync() {
    if (!runtime) return;
    const { demoted } = runtime.syncTools(pi, servers.values(), owned);
    const exposures = config?.policy.enabled
      ? config.servers
          .filter((entry) => isServerEnabled(entry))
          .flatMap((entry) => [entry.config.exposure ?? "codemode", ...Object.values(entry.config.toolExposure ?? {})])
      : [];
    const all = pi.getAllTools(),
      active = pi.getActiveTools();
    const activate = (name: string) => {
      if (active.includes(name)) return;
      if (all.some((tool) => tool.name === name && (name === "codemode" || tool.reachesTools))) active.push(name);
      else if (!warnings.has(name)) {
        warnings.add(name);
        current.ui.notify(
          `Metis MCP needs ${name}. Enable its discovery extension, then reload.`,
          "warning",
        );
      }
    };
    if (config?.autoEnableCodemode && (exposures.includes("codemode") || demoted.length > 0)) activate("codemode");
    if (exposures.includes("deferred")) activate("tool_search");
    if (demoted.length > 0) {
      const key = `demoted:${demoted.map((item) => `${item.server}/${item.tool}`).sort().join(",")}`;
      if (!warnings.has(key)) {
        warnings.add(key);
        const list = demoted.map((item) => `${item.server}/${item.tool}`).join(", ");
        current.ui.notify(
          `Metis MCP demoted ${list} to codemode (parameter names providers reject).`,
          "warning",
        );
      }
    }
    pi.setActiveTools(active);
    void nativeMcpBridge?.refresh();
  }
  async function reset(ctx: ExtensionContext) {
    const epoch = ++generation;
    resetting = true;
    try {
      current = ctx;
      trusted = ctx.isProjectTrusted();
      warnings.clear();
      settleAllPending();
      const old = [...servers.values()];
      servers = new Map();
      ready = new Map();
      sync();
      await Promise.allSettled(old.map((server) => server.shutdown()));
      if (epoch !== generation) return;
      config = readMcpConfiguration(agentDir, ctx.cwd, trusted, pi.getMcpServers());
      if (config.errors.length) ctx.ui.notify(config.errors.join("\n"), "warning");
      if (!config.policy.enabled) {
        syncAndRefreshPanel(ctx);
        return;
      }
      const hasActive = (entry: McpConfiguration["servers"][number]) =>
        isServerEnabled(entry) &&
        !(
          entry.config.exposure === "hidden" &&
          !Object.values(entry.config.toolExposure ?? {}).some((exposure) => exposure !== "hidden")
        );
      if (!config.servers.some(hasActive)) {
        syncAndRefreshPanel(ctx);
        return;
      }
      runtime ??= await load();
      if (epoch !== generation) return;
      const activeEntries = config.servers.filter(hasActive);
      if (activeEntries.length === 0) {
        syncAndRefreshPanel(ctx);
        return;
      }
      const cache = new runtime.CatalogCache(agentDir);
      for (const entry of activeEntries) {
        createServerSession(entry, ctx.cwd, epoch, cache);
      }
      syncAndRefreshPanel(ctx);
    } finally {
      if (epoch === generation) resetting = false;
    }
    const pending = [...servers.values()].map(server => {
      const { promise, resolve: done } = Promise.withResolvers<void>();
      ready.set(server.entry.name, promise);
      return { server, done };
    });
    const missing: typeof pending = [];
    await Promise.all(pending.map(async task => {
      const restored = await task.server.restore().catch(() => false);
      if (restored || task.server.closed || epoch !== generation) task.done();
      else missing.push(task);
    }));
    const activeMissing: typeof pending = [];
    for (const task of missing) {
      if (isCurrentServer(task.server, epoch)) activeMissing.push(task);
      else task.done();
    }
    if (activeMissing.length === 0) return;
    const queued = activeMissing.map((task) => ({ ...task, finishPending: registerPending(task.server, epoch) }));
    void (async () => {
      let index = 0;
      await Promise.all([0, 1].map(async () => {
        while (index < queued.length && epoch === generation) {
          const task = queued[index++];
          const caught = task.server.closed ? undefined : await catchError(task.server.discover(true));
          if (task.finishPending) task.finishPending(true, caught);
          else if (generation === epoch && servers.get(task.server.entry.name) === task.server) sync();
          task.done();
        }
      }));
      // A reload/shutdown also releases callers waiting for queued servers that never opened.
      for (const task of queued) {
        task.finishPending?.(false);
        task.done();
      }
    })();
  }
  pi.on("session_start", (_event, ctx) => reset(ctx));
  pi.on("mcp_servers_change", (_event, ctx) => reset(ctx));
  pi.on("tool_call", async (event, ctx) => {
    const tool = pi.getAllTools().find(candidate => candidate.name === event.toolName);
    const reach = tool?.reachesTools?.(event.input);
    if (!runtime || reach === undefined) return;
    const names = [...servers.keys()];
    const targets = reach === "all" ? names : [...new Set(reach.flatMap(word => {
      const normalized = word.replace(/^tools__/i, "");
      const namespace = owned.get(word)?.namespace ?? owned.get(normalized)?.namespace;
      if (namespace) return names.filter(name => namespace.name === mcpNamespace(name) || namespace.aliases?.includes(name));
      const lower = normalized.toLowerCase();
      const exact = names.filter(name => word === name || lower === name.toLowerCase() || lower === mcpNamespace(name).toLowerCase());
      if (exact.length) return exact;
      // An unregistered literal tool still names its namespace. Prefer the most specific
      // namespace when server names themselves contain the tool separator.
      return names.filter(name => lower.startsWith(`${mcpNamespace(name).toLowerCase()}__`))
        .sort((left, right) => mcpNamespace(right).length - mcpNamespace(left).length).slice(0, 1);
    }))];
    const pending = targets.map(name => ready.get(name)).filter(promise => promise !== undefined);
    if (pending.length === 0) return;
    await runtime.waitFor(Promise.all(pending), ctx.signal);
    sync();
  });
  pi.on("before_agent_start", async (_event, ctx) => {
    current = ctx;
    if (trusted !== ctx.isProjectTrusted()) await reset(ctx);
    else
      for (const server of [...servers.values()]) {
        if (await server.authorizationChanged().catch(() => false)) await server.discover(true).catch(() => {});
      }
  });
  pi.on("session_shutdown", async () => {
    generation++;
    settleAllPending();
    enabledOverrides.clear();
    nativeMcpBridge?.onSessionTransition("session_shutdown");
    nativeMcpBridge = undefined;
    const active = [...servers.values()];
    servers.clear();
    ready.clear();
    await Promise.allSettled(active.map((server) => server.shutdown()));
  });
  pi.registerCommand("mcp", {
    description: "Metis MCP status; reload config or refresh [server] directory",
    getArgumentCompletions: commandChoices(prefix => prefix.startsWith("refresh ")
      ? Array.from(servers.keys(), name => `refresh ${name}`)
      : ["reload", "refresh"]),
    async handler(args, ctx) {
      current = ctx;
      const [action, name] = args.trim().split(/\s+/);
      if (!action && isNativeUiMode(ctx)) {
        await ensureNativeMcpBridge(ctx)?.open();
        return;
      }
      if (action === "reload") {
        enabledOverrides.clear();
        await reset(ctx);
      }
      else if (action === "refresh") {
        const selected = [...servers.values()].filter((server) => !name || server.entry.name === name);
        if (!selected.length) {
          ctx.ui.notify("No matching MCP server", "warning");
          return;
        }
        await Promise.all(selected.map((server) => runWithPending(server, () => server.refresh())));
      } else if (action) {
        ctx.ui.notify("Usage: /mcp [reload | refresh [server]]. Add/login/logout: pi mcp ...", "info");
        return;
      }
      const lines = [...servers.values()].map(
        (server) =>
          `${server.entry.name}` +
          ": " +
          `${server.state}` +
          ", " +
          `${server.catalog.tools.length}` +
          " tools" +
          `${server.cached ? " (cached directory)" : ""}` +
          `${server.error ? `; ${server.error}` : ""}`,
      );
      ctx.ui.notify(
        [
          ...lines,
          ...(config?.errors ?? []),
          ...(!lines.length ? ["No enabled MCP servers. Configure mcp.json; login with pi mcp login <server>."] : []),
        ].join("\n"),
        "info",
      );
    },
  });
}
