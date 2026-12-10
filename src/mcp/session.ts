import { AsyncLocalStorage } from "node:async_hooks";
import { createHash } from "node:crypto";
import { basename } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { pathToFileURL } from "node:url";
import {
  McpAbortError, McpAuthRequiredError, McpClient, McpError, McpInitializeRejectedError,
  McpSessionExpiredError, McpTimeoutError, STATELESS_PROTOCOL_VERSION, StdioTransport, StreamableHttpTransport,
  type McpProtocolMode, type McpRequestOptions, type Tool,
} from "@earendil-works/pi-mcp";
import { McpOAuthAuthorizationRequiredError } from "@earendil-works/pi-mcp/oauth";
import { validateToolArguments, type JsonObject } from "@earendil-works/pi-ai";
import { VERSION, type ExtensionContext, type McpServerEntry } from "@earendil-works/pi-coding-agent";
import type { TSchema } from "typebox";
import { CatalogCache, emptyCatalog, type Catalog } from "./catalog.ts";
import { McpCredentials, createAuth } from "./auth.ts";
import { canonical, expandHome, resolveValues, serverCwd, type McpPolicy } from "./config.ts";

const RESTART_CONNECT_TIMEOUT_MS = 10_000;
const LISTEN_RETRY_DELAYS_MS = [1_000, 5_000, 30_000] as const;
const canonicalObjectCache = new WeakMap<object, string>();

function cachedCanonical(value: unknown): string {
  if (!value || typeof value !== "object") return canonical(value);
  let cached = canonicalObjectCache.get(value);
  if (cached === undefined) {
    cached = canonical(value);
    canonicalObjectCache.set(value, cached);
  }
  return cached;
}

function hashProcessEnv(hash: ReturnType<typeof createHash>): void {
  const keys = Object.keys(process.env).sort();
  for (const key of keys) {
    const val = process.env[key];
    if (val === undefined) continue;
    hash.update(key);
    hash.update("=");
    hash.update(val);
    hash.update("\0");
  }
}

export class McpServerSession {
  catalog: Catalog = emptyCatalog();
  cached = false;
  get closed() { return this.lifetime.signal.aborted; }
  scope = "";
  state = "disconnected";
  error?: string;
  private key?: string;
  private commandIdentity?: string;
  private client?: McpClient;
  private catalogEvents?: AbortController;
  private connecting?: McpClient;
  private opening?: Promise<McpClient>;
  private closing?: Promise<void>;
  private shutdownTask?: Promise<void>;
  private refreshTask?: Promise<void>;
  private readonly closes = new WeakMap<McpClient, Promise<void>>();
  private readonly retiring = new Set<McpClient>();
  private readonly uses = new Map<McpClient, number>();
  private readonly toolDispatch = new AsyncLocalStorage<() => void>();
  private discovery = 0;
  private catalogRevision = 0;
  private suspendEpoch = 0;
  private readonly lifetime = new AbortController();
  private active = 0;
  private timer?: ReturnType<typeof setTimeout>;
  private readonly credentials?: McpCredentials;
  private readonly auth?: ReturnType<typeof createAuth>;
  private lastFinished = Date.now();
  readonly entry: McpServerEntry;
  readonly cwd: string;
  private readonly policy: McpPolicy;
  private readonly cache: CatalogCache;
  private readonly context: () => ExtensionContext;
  private readonly changed: () => void;
  constructor(entry: McpServerEntry, cwd: string, agentDir: string,
    policy: McpPolicy, cache: CatalogCache,
    context: () => ExtensionContext, changed: () => void) {
    this.entry = entry; this.cwd = cwd; this.policy = policy; this.cache = cache;
    this.context = context; this.changed = changed;
    const config = entry.config;
    if ("url" in config && !config.auth && !Object.keys(config.headers ?? {}).some(key => key.toLowerCase() === "authorization")) {
      this.credentials = new McpCredentials(agentDir, entry);
      this.auth = createAuth(entry, this.credentials);
    }
  }
  private assertCurrent() {
    if (this.closed || this.context().cwd !== this.cwd ||
      (this.entry.scope === "project" && !this.context().isProjectTrusted())) throw new Error("MCP server is no longer active in this session");
  }
  private async identity(provider = true) {
    const config = this.entry.config;
    const authorization = this.credentials ? await this.credentials.load() :
      "url" in config && config.auth && provider ? await this.context().modelRegistry.getApiKeyForProvider(config.auth.provider) : undefined;
    let values: unknown;
    try { values = resolveValues("url" in config ? config.headers : config.env, false); }
    catch { values = "dynamic"; }
    const scopeHash = createHash("sha256")
      .update(canonical({ authorization, values, commandIdentity: this.commandIdentity }))
      .update("\0");
    hashProcessEnv(scopeHash);
    const scope = scopeHash.digest("hex");
    return { scope, key: this.cache.fingerprint(this.entry, this.cwd, this.context().isProjectTrusted(), authorization) };
  }
  async restore(): Promise<boolean> {
    const identity = await this.identity(false);
    this.assertCurrent();
    this.scope = identity.scope; this.key = identity.key;
    const catalog = this.cache.read(this.key);
    if (!catalog) return false;
    this.catalog = catalog; this.cached = true; this.changed();
    return true;
  }
  /** Before a model turn, remove directory data belonging to a previous OAuth login. */
  async authorizationChanged(): Promise<boolean> {
    if (!this.credentials) return false;
    const identity = await this.identity(false);
    this.assertCurrent();
    if (identity.scope === this.scope) return false;
    await this.suspend();
    this.assertCurrent();
    this.catalog = emptyCatalog(); this.scope = identity.scope; this.key = identity.key;
    this.cached = false; this.changed();
    return true;
  }
  private scheduleIdle() {
    clearTimeout(this.timer);
    if (this.closed || this.active || !this.client || this.policy.keepAliveServers.includes(this.entry.name)) return;
    const remaining = this.policy.idleTimeoutSeconds * 1000 - (Date.now() - this.lastFinished);
    this.timer = setTimeout(() => {
      if (this.active || this.closed) return;
      if (!this.context().isIdle()) { this.lastFinished = Date.now(); this.scheduleIdle(); return; }
      void this.suspend().catch(() => {});
    }, Math.max(1, remaining));
    this.timer.unref();
  }
  private async lease<T>(signal: AbortSignal | undefined, fn: (options: McpRequestOptions) => Promise<T>): Promise<T> {
    this.assertCurrent(); signal?.throwIfAborted();
    this.active++; clearTimeout(this.timer);
    const ownedSignal = signal ? AbortSignal.any([signal, this.lifetime.signal]) : this.lifetime.signal;
    try {
      const value = await fn({ signal: ownedSignal, timeoutMs: (this.entry.config.timeout ?? 60) * 1000 });
      this.assertCurrent(); ownedSignal.throwIfAborted(); return value;
    } finally {
      this.active--; this.lastFinished = Date.now(); this.scheduleIdle();
      if (!this.active) for (const client of this.retiring) void this.releaseRetired(client);
    }
  }
  private async getClient(): Promise<McpClient> {
    this.assertCurrent();
    await this.closing;
    this.assertCurrent();
    if (this.opening) return this.opening;
    const identity = await this.identity();
    this.assertCurrent();
    if (this.client && identity.scope !== this.scope) {
      if ((this.uses.get(this.client) ?? 0) > 0) {
        const old = this.client;
        this.detachClient(old);
        this.retiring.add(old);
      } else {
        await this.suspend();
      }
    }
    await this.closing;
    this.assertCurrent();
    if (this.opening) return this.opening;
    if (this.client?.connectionState === "connected") return this.client;
    const opening = this.open();
    this.opening = opening;
    try { return await opening; }
    finally { if (this.opening === opening) this.opening = undefined; }
  }
  private async open(): Promise<McpClient> {
    this.state = "connecting";
    const config = this.entry.config;
    try {
      try { return await this.connectOnce(config.protocol ?? "auto"); }
      catch (error) {
        // The SDK already tried discovery on the original connection and closed it.
        if (this.closed || "url" in config || config.protocol !== undefined || !(error instanceof McpInitializeRejectedError))
          throw error;
        const cause = error.discoverError;
        if (cause instanceof McpTimeoutError || cause instanceof McpAbortError) throw error;
        if (cause instanceof McpAuthRequiredError || cause instanceof McpOAuthAuthorizationRequiredError) throw cause;
        this.assertCurrent();
        try { return await this.connectOnce(STATELESS_PROTOCOL_VERSION, RESTART_CONNECT_TIMEOUT_MS); }
        catch { throw error; } // As in Pi, report the original rejection if the fallback also fails.
      }
    } catch (error) {
      this.state = this.closed
        ? "closed"
        : error instanceof McpAuthRequiredError || error instanceof McpOAuthAuthorizationRequiredError
          ? "needs-auth"
          : "failed";
      this.error =
        this.state === "needs-auth"
          ? `Sign in with pi mcp login ${this.entry.name}`
          : `MCP ${this.entry.name}: ${(error as Error).message}`;
      this.changed();
      throw new Error(this.error);
    }
  }
  private async connectOnce(protocol: McpProtocolMode, restartTimeoutMs?: number): Promise<McpClient> {
    const config = this.entry.config, requestTimeoutMs = (config.timeout ?? 60) * 1000;
    const client = new McpClient({
      name: "pi", version: VERSION, protocol, requestTimeoutMs,
      ...(restartTimeoutMs === undefined ? {} : { connectTimeoutMs: Math.min(restartTimeoutMs, requestTimeoutMs) }),
      roots: [{ uri: pathToFileURL(this.cwd).href, name: basename(this.cwd) }],
    });
    this.connecting = client;
    const events = new AbortController();
    let readyScope: string | undefined;
    let directoryChanged = false, refreshing = false;
    const drainChanges = () => {
      const scope = readyScope;
      if (scope === undefined || !directoryChanged || refreshing) return;
      refreshing = true;
      void (async () => {
        try {
          while (directoryChanged && !this.closed && this.client === client) {
            directoryChanged = false;
            await this.lease(events.signal, () => this.updateCatalog(client, { signal: events.signal, scope }));
          }
        } catch { /* Do not reconnect for a notification; the next request or notification can retry. */ }
        finally { refreshing = false; }
      })();
    };
    const refresh = () => {
      if (events.signal.aborted || (this.client !== client && this.connecting !== client)) return;
      directoryChanged = true;
      this.discovery++;
      drainChanges();
    };
    client.onNotification("notifications/tools/list_changed", refresh);
    client.onClose(() => {
      if (!this.detachClient(client)) return;
      this.cached = true;
      this.state = "disconnected";
      this.changed();
    });
    try {
      const configuredValues = "url" in config ? config.headers : config.env;
      const values = resolveValues(configuredValues);
      const nativeFetch = globalThis.fetch;
      this.commandIdentity = Object.values(configuredValues ?? {}).some(value => value.startsWith("!"))
        ? createHash("sha256").update(canonical(values)).digest("hex") : undefined;
      const transport =
        "url" in config
          ? new StreamableHttpTransport({
              url: config.url,
              headers: values,
              fetch: (input, init) => {
                const guard = this.toolDispatch.getStore();
                // Native headers/OAuth may await after callTool's first check. Only
                // recheck tool sends here; discovery, OAuth and cancellation still pass.
                if (guard && String(input) === new URL(config.url).href && init?.method === "POST" &&
                  typeof init.body === "string" && JSON.parse(init.body)?.method === "tools/call") guard();
                return nativeFetch(input, init);
              },
              authProvider:
                this.auth ??
                (config.auth
                  ? { token: () => this.context().modelRegistry.getApiKeyForProvider(config.auth!.provider) }
                  : undefined),
            })
          : new StdioTransport({
              command: expandHome(config.command),
              args: config.args?.map(expandHome),
              cwd: serverCwd(this.entry, this.cwd),
              env: values,
              stderr: "pipe",
            });
      const connectEpoch = this.suspendEpoch;
      const connectIdentity = await this.identity();
      this.assertCurrent();
      await client.connect(transport);
      this.assertCurrent();
      if (this.suspendEpoch !== connectEpoch)
        throw new Error("MCP connection superseded by suspend or authorization change");
      const postConnectIdentity = await this.identity();
      this.assertCurrent();
      if (postConnectIdentity.scope !== connectIdentity.scope)
        throw new Error("MCP authorization or environment changed during connect");
      this.client = client;
      this.catalogEvents = events;
      directoryChanged = false;
      let scope = await this.updateCatalog(client);
      if (directoryChanged) {
        directoryChanged = false;
        scope = await this.updateCatalog(client);
      }
      this.assertCurrent();
      if (this.suspendEpoch !== connectEpoch || scope !== connectIdentity.scope)
        throw new Error("MCP authorization or environment changed during connect");
      readyScope = scope;
      drainChanges();
      this.state = "connected";
      this.error = undefined;
      this.scheduleIdle();
      if (client.protocolVersion === STATELESS_PROTOCOL_VERSION && client.serverCapabilities?.tools?.listChanged)
        void this.watchToolChanges(client, events.signal, refresh);
      return client;
    } catch (error) {
      this.detachClient(client);
      await this.closeClient(client).catch(() => {});
      throw error;
    } finally {
      if (this.connecting === client) this.connecting = undefined;
    }
  }
  private async watchToolChanges(client: McpClient, signal: AbortSignal, refresh: () => void): Promise<void> {
    const current = () => !signal.aborted && this.client === client && client.connectionState === "connected";
    const stableMs = LISTEN_RETRY_DELAYS_MS.at(-1) ?? 0;
    let retry = 0;
    while (current()) {
      try { this.assertCurrent(); } catch { return; }
      let acknowledgedAt: number | undefined;
      try {
        const subscription = await client.listen({ toolsListChanged: true }, { signal });
        if (!subscription.notifications.toolsListChanged) {
          subscription.close();
          await subscription.closed.catch(() => {});
          return;
        }
        acknowledgedAt = performance.now();
        if (retry > 0) refresh(); // Every reopen has already consumed a retry delay.
        await subscription.closed;
      } catch { /* Reopen a failed stream with the same bounded backoff as an ended stream. */ }
      if (acknowledgedAt !== undefined && performance.now() - acknowledgedAt > stableMs) retry = 0;
      const wait = LISTEN_RETRY_DELAYS_MS[retry++];
      if (wait === undefined || !current()) return;
      await delay(wait, undefined, { signal, ref: false }).catch(() => {});
    }
  }
  private async updateCatalog(client: McpClient, notification?: { signal: AbortSignal; scope: string }) {
    const revision = ++this.discovery;
    const before = await this.identity();
    const signal = notification?.signal ?? this.lifetime.signal;
    signal.throwIfAborted();
    this.assertCurrent();
    if (this.client !== client) throw new Error("MCP connection changed while discovering tools");
    if (notification && before.scope !== notification.scope)
      throw new Error("MCP authorization or environment changed; refresh the directory");
    const observedAt = Date.now();
    const hasResources = client.serverCapabilities?.resources !== undefined;
    const tools = client.serverCapabilities?.tools ? await client.listTools({ signal }) : [];
    const identity = await this.identity();
    signal.throwIfAborted();
    this.assertCurrent();
    if (this.client !== client) throw new Error("MCP connection changed while discovering tools");
    if (before.scope !== identity.scope)
      throw new Error("MCP authorization or environment changed during discovery; refresh the directory");
    if (revision !== this.discovery) return identity.scope;
    this.catalog = { tools, resources: [], resourceTemplates: [], hasResources, instructions: client.instructions };
    this.catalogRevision = revision;
    this.scope = identity.scope;
    this.key = identity.key;
    this.cached = false;
    this.changed();
    await this.cache.write(
      this.key,
      this.catalog,
      observedAt,
      () => !signal.aborted && this.client === client && this.scope === identity.scope && this.discovery === revision,
    );
    return identity.scope;
  }
  async discover(suspend = false): Promise<void> {
    await this.lease(undefined, async () => {
      const hadClient = Boolean(this.client);
      const client = await this.getClient();
      if (hadClient) await this.updateCatalog(client);
    });
    if (suspend && !this.active && !this.policy.keepAliveServers.includes(this.entry.name)) await this.suspend();
  }
  refresh(): Promise<void> {
    return (this.refreshTask ??= this.refreshDirectory().finally(() => { this.refreshTask = undefined; }));
  }
  private async refreshDirectory(): Promise<void> {
    await this.opening?.catch(() => {});
    this.assertCurrent();
    const client = this.client;
    if (client) {
      this.detachClient(client);
      this.cached = true; this.state = "disconnected";
      this.retiring.add(client);
      this.changed();
      if (!this.active) await this.releaseRetired(client);
    }
    await this.discover(true);
  }
  private releaseRetired(client: McpClient): Promise<void> | undefined {
    if (!this.retiring.has(client) || this.uses.has(client)) return;
    return this.closeClient(client).catch(() => {}).finally(() => this.retiring.delete(client));
  }
  private async request<T>(options: McpRequestOptions, fn: (client: McpClient) => Promise<T>): Promise<T> {
    for (let attempt = 0; ; attempt++) {
      const client = await waitFor(this.getClient(), options.signal!);
      options.signal?.throwIfAborted();
      this.uses.set(client, (this.uses.get(client) ?? 0) + 1);
      try { return await fn(client); }
      catch (error) {
        if (error instanceof McpAuthRequiredError || error instanceof McpOAuthAuthorizationRequiredError) {
          await this.suspend();
          if (this.closed) throw new Error("MCP server is no longer active in this session");
          this.catalog = emptyCatalog(); this.cached = false; this.state = "needs-auth";
          this.error = `Sign in with pi mcp login ${this.entry.name}`; this.changed(); throw new Error(this.error);
        }
        if (!(error instanceof McpSessionExpiredError) || attempt > 0) throw error;
        this.detachClient(client);
        // Do not fail other requests sharing the expired session; close after their uses finish.
        this.retiring.add(client);
      } finally {
        const remaining = (this.uses.get(client) ?? 1) - 1;
        if (remaining) this.uses.set(client, remaining);
        else {
          this.uses.delete(client);
          void this.releaseRetired(client);
        }
      }
    }
  }
  async callTool(tool: Tool, scope: string, args: Record<string, unknown>, options: McpRequestOptions) {
    return this.lease(options.signal, (owned) =>
      this.request(owned, async (client) => {
        const currentTool = () => {
          this.assertCurrent(); owned.signal?.throwIfAborted();
          const live = this.catalog.tools.find((candidate) => candidate.name === tool.name);
          if (
            !live || this.client !== client || this.catalogRevision !== this.discovery ||
            scope !== this.scope ||
            (live.inputSchema !== tool.inputSchema && cachedCanonical(live.inputSchema) !== cachedCanonical(tool.inputSchema)) ||
            (live.annotations !== tool.annotations && cachedCanonical(live.annotations) !== cachedCanonical(tool.annotations))
          )
            throw new Error("MCP directory changed; use the updated tool definition and retry");
          return live;
        };
        const live = currentTool();
        const validated = validateToolArguments(
          { name: live.name, description: live.description ?? "", parameters: live.inputSchema as TSchema },
          { type: "toolCall", id: "mcp-validation", name: live.name, arguments: args as JsonObject },
        );
        return this.toolDispatch.run(currentTool, () =>
          client.callTool(live.name, validated, { ...owned, onProgress: options.onProgress }));
      }),
    );
  }
  async resource(
    method: "resources/list" | "resources/templates/list" | "resources/read",
    params: Record<string, unknown>,
    signal?: AbortSignal,
  ) {
    return this.lease(signal, (options) =>
      this.request<unknown>(options, (client) =>
        method === "resources/list"
          ? client.listResourcesPage(params.cursor as string | undefined, options)
          : method === "resources/templates/list"
            ? client.listResourceTemplatesPage(params.cursor as string | undefined, options).catch((error) => {
                if (error instanceof McpError && error.code === -32601) return { resourceTemplates: [] };
                throw error;
              })
            : client.readResource(params.uri as string, options),
      ),
    );
  }
  async suspend(): Promise<void> {
    this.suspendEpoch++;
    if (this.closing) return this.closing;
    clearTimeout(this.timer);
    const client = this.client;
    const connecting = this.connecting;
    if (client) this.detachClient(client);
    this.cached = true;
    if (!this.closed) this.state = "disconnected";
    this.changed();
    const pendingCloses: Promise<void>[] = [];
    if (client) pendingCloses.push(this.closeClient(client));
    if (connecting && connecting !== client) pendingCloses.push(this.closeClient(connecting).catch(() => {}));
    const close = pendingCloses.length ? Promise.allSettled(pendingCloses).then(() => {}) : Promise.resolve();
    this.closing = close;
    try {
      await close;
    } finally {
      if (this.closing === close) this.closing = undefined;
    }
  }
  private detachClient(client: McpClient): boolean {
    if (this.client !== client) return false;
    this.client = undefined;
    this.catalogEvents?.abort();
    this.catalogEvents = undefined;
    return true;
  }
  private closeClient(client: McpClient): Promise<void> {
    let close = this.closes.get(client);
    if (!close) {
      close = Promise.resolve().then(() => client.close());
      this.closes.set(client, close);
    }
    return close;
  }
  async logout(): Promise<boolean> {
    if (!this.credentials) return false;
    const cleared = await this.credentials.clear();
    await this.suspend();
    if (!this.closed) {
      this.catalog = emptyCatalog();
      this.cached = false;
      this.error = undefined;
      this.state = "disconnected";
      const identity = await this.identity(false).catch(() => undefined);
      if (identity) {
        this.scope = identity.scope;
        this.key = identity.key;
      }
      this.changed();
    }
    return cleared;
  }
  shutdown(): Promise<void> {
    return (this.shutdownTask ??= this.closeSession());
  }
  private async closeSession(): Promise<void> {
    clearTimeout(this.timer);
    this.lifetime.abort();
    const pending = this.opening;
    await Promise.allSettled([
      this.suspend(),
      this.connecting && this.closeClient(this.connecting),
      ...[...this.retiring].map((client) => this.closeClient(client)),
      this.auth?.settled(),
      pending,
    ]);
    this.retiring.clear();
    this.toolDispatch.disable();
    this.state = "closed";
  }
}
export async function waitFor<T>(promise: Promise<T>, signal?: AbortSignal): Promise<T> {
  if (!signal) return promise;
  signal.throwIfAborted();
  return new Promise((resolve, reject) => {
    const abort = () => reject(signal.reason);
    signal.addEventListener("abort", abort, { once: true });
    promise.then(resolve, reject).finally(() => signal.removeEventListener("abort", abort));
  });
}
