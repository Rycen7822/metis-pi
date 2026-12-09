#!/usr/bin/env node
import { createRequire as __metisCreateRequire } from "node:module"; const require = __metisCreateRequire(import.meta.url);

// src/tui-host/cli.ts
import { spawnSync } from "node:child_process";
import { randomUUID as randomUUID5 } from "node:crypto";
import { existsSync as existsSync5, readdirSync as readdirSync2, realpathSync } from "node:fs";
import { appendFile, readFile, unlink } from "node:fs/promises";
import os2 from "node:os";
import path5 from "node:path";
import { fileURLToPath as fileURLToPath2, pathToFileURL } from "node:url";

// src/skills/tokens.ts
var SKILL_TRIGGER = "(?:\\/skill:|\uFFE5)";
var SKILL_HEAD_TOKEN = new RegExp(`^${SKILL_TRIGGER}(\\S+)\\s+`);
var SKILL_TOKEN_EOL = new RegExp(`^${SKILL_TRIGGER}(\\S+)(\\s+|$)`);
function splitLeadingSkillHeads(text) {
  let count = 0;
  let rest = text;
  let match = SKILL_HEAD_TOKEN.exec(rest);
  while (match !== null) {
    count++;
    rest = rest.slice(match[0].length);
    match = SKILL_HEAD_TOKEN.exec(rest);
  }
  return { count, rest };
}

// src/skills/input.ts
function matchSkillContext(beforeCursor) {
  const { count: head, rest } = splitLeadingSkillHeads(beforeCursor);
  if (head === 0 && !rest.startsWith("\uFFE5")) return null;
  let trigger;
  let body;
  if (rest.startsWith("/")) {
    trigger = "/";
    body = rest.slice(1);
    if (body.includes("/")) return null;
  } else if (rest.startsWith("\uFFE5")) {
    trigger = "\uFFE5";
    body = rest.slice(1);
  } else {
    return null;
  }
  return { partial: rest, trigger, needle: body.startsWith("skill:") ? body.slice(6) : body };
}

// src/native-helper/addon.ts
import { existsSync } from "node:fs";
import { createRequire as createRequire2 } from "node:module";

// src/native-bin/resolve.mjs
import { accessSync, constants, statSync } from "node:fs";
import { createRequire } from "node:module";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
var SUPPORTED_PLATFORMS = /* @__PURE__ */ new Set(["linux-x64", "win32-x64"]);
function nativePlatformKey(platform = process.platform, arch = process.arch) {
  const key = `${platform}-${arch}`;
  return SUPPORTED_PLATFORMS.has(key) ? key : void 0;
}
function nativeExeName(stem, platform = process.platform) {
  if (stem.endsWith(".node") || stem.endsWith(".exe")) return stem;
  return platform === "win32" ? `${stem}.exe` : stem;
}
function isUsableFile(filePath, executable, platform) {
  try {
    if (!statSync(filePath).isFile()) return false;
    if (executable && platform !== "win32") accessSync(filePath, constants.X_OK);
    return true;
  } catch {
    return false;
  }
}
function ancestorDirs(startDir, maxLevels = 6) {
  const dirs = [];
  let cur = resolve(startDir);
  for (let i = 0; i < maxLevels; i++) {
    dirs.push(cur);
    const parent = dirname(cur);
    if (parent === cur) break;
    cur = parent;
  }
  return dirs;
}
function resolveNativeBinary(stemOrFile, {
  platform = process.platform,
  arch = process.arch,
  fromUrl = import.meta.url,
  executable = false
} = {}) {
  const fileName = nativeExeName(stemOrFile, platform);
  const envDir = process.env["METIS_NATIVE_BIN_DIR"]?.trim();
  if (envDir) {
    const candidate = join(resolve(envDir), fileName);
    if (isUsableFile(candidate, executable, platform)) return candidate;
  }
  const key = nativePlatformKey(platform, arch);
  if (!key) return void 0;
  const pkgName = `@rycen7822/metis-native-${key}`;
  try {
    const req = createRequire(fromUrl);
    const pkgDir = dirname(req.resolve(`${pkgName}/package.json`));
    const candidate = join(pkgDir, "bin", fileName);
    if (isUsableFile(candidate, executable, platform)) return candidate;
  } catch {
  }
  const startDir = dirname(fileURLToPath(fromUrl));
  const localSub = join("packages", `metis-native-${key}`, "bin", fileName);
  const nmSub = join("node_modules", "@rycen7822", `metis-native-${key}`, "bin", fileName);
  for (const base of ancestorDirs(startDir, 7)) {
    const nmCandidate = join(base, nmSub);
    if (isUsableFile(nmCandidate, executable, platform)) return nmCandidate;
    const localCandidate = join(base, localSub);
    if (isUsableFile(localCandidate, executable, platform)) return localCandidate;
  }
  return void 0;
}

// src/native-helper/addon.ts
var require2 = createRequire2(import.meta.url);
var cachedPath;
var cachedAddon = null;
var cachedEnvKey;
var cachedResolvedPath;
function resolveAddonPath() {
  if (process.env["METIS_DISABLE_NATIVE_ADDON"] === "1") return void 0;
  const override = process.env["METIS_NATIVE_ADDON_PATH"];
  const binDir = process.env["METIS_NATIVE_BIN_DIR"];
  const envKey = `${override ?? "__default__"}|${binDir ?? ""}`;
  if (cachedEnvKey === envKey) return cachedResolvedPath;
  cachedEnvKey = envKey;
  if (override !== void 0) {
    const trimmed = override.trim();
    cachedResolvedPath = trimmed && existsSync(trimmed) ? trimmed : void 0;
    return cachedResolvedPath;
  }
  cachedResolvedPath = resolveNativeBinary("metis_native.node", { fromUrl: import.meta.url });
  return cachedResolvedPath;
}
function loadNativeAddon(respectHelperOverride = true) {
  if (respectHelperOverride && process.env["METIS_SERVE_IPC_BIN"] !== void 0) return void 0;
  const path6 = resolveAddonPath();
  if (!path6) return void 0;
  if (cachedPath === path6) return cachedAddon ?? void 0;
  cachedPath = path6;
  try {
    const loaded = require2(path6);
    if (typeof loaded.parseBashPlainCommands === "function" && typeof loaded.jsonEscapedLength === "function") {
      cachedAddon = loaded;
      return cachedAddon;
    }
  } catch {
  }
  cachedAddon = null;
  return void 0;
}

// src/session-store/index.ts
var GLOBAL_SESSION_STORE_BRIDGE_KEY = "__metisSessionStoreBridgeV1";
function hasSessionStoreFns(addon) {
  return Boolean(
    addon && typeof addon.sessionStoreOpen === "function" && typeof addon.sessionStoreAppend === "function" && typeof addon.sessionStoreReadEntryBySeq === "function"
  );
}
var cachedBridge;
function getSessionStoreBridge() {
  if (cachedBridge !== void 0) return cachedBridge ?? void 0;
  const addon = loadNativeAddon(false);
  if (!hasSessionStoreFns(addon)) {
    cachedBridge = null;
    return void 0;
  }
  const bridge = {
    open: (options) => addon.sessionStoreOpen(JSON.stringify(options)),
    close: (handle, truncateCheckpoint = false) => {
      addon.sessionStoreClose(handle, truncateCheckpoint ? 1 : 0);
    },
    setHeader: (handle, headerLine) => {
      addon.sessionStoreSetHeader(handle, headerLine);
    },
    getHeader: (handle) => addon.sessionStoreGetHeader(handle),
    append: (handle, rawLine) => addon.sessionStoreAppend(handle, rawLine),
    appendBatch: (handle, rawLines) => JSON.parse(addon.sessionStoreAppendBatch(handle, JSON.stringify(rawLines))),
    rewrite: (handle, headerLine, rawLines) => JSON.parse(addon.sessionStoreRewrite(handle, headerLine, JSON.stringify(rawLines))),
    readMetaAll: (handle) => JSON.parse(addon.sessionStoreReadMetaAll(handle)),
    readEntryBySeq: (handle, seq, restoreAttachments = true) => addon.sessionStoreReadEntryBySeq(handle, seq, restoreAttachments ? 1 : 0),
    readEntryById: (handle, id, restoreAttachments = true) => addon.sessionStoreReadEntryById(handle, id, restoreAttachments ? 1 : 0),
    readEntriesBySeqs: (handle, seqs, restoreAttachments = true) => JSON.parse(addon.sessionStoreReadEntriesBySeqs(handle, JSON.stringify(seqs), restoreAttachments ? 1 : 0)),
    readTailVisible: (handle, limit, restoreAttachments = true) => JSON.parse(addon.sessionStoreReadTailVisible(handle, limit, restoreAttachments ? 1 : 0)),
    readActiveContext: (handle, leafId = "", restoreAttachments = true) => JSON.parse(addon.sessionStoreReadActiveContext(handle, leafId, restoreAttachments ? 1 : 0)),
    sealCold: (handle, maxBlocks = 10, ignoreCompaction = false) => JSON.parse(addon.sessionStoreSealCold(handle, maxBlocks, ignoreCompaction ? 1 : 0)),
    checkpoint: (handle, mode) => JSON.parse(addon.sessionStoreCheckpoint(handle, mode)),
    walBytes: (handle) => addon.sessionStoreWalBytes(handle),
    exportJsonl: (handle, outPath) => addon.sessionStoreExportJsonl(handle, outPath),
    quickCheckStatus: (handle) => addon.sessionStoreQuickCheckStatus(handle),
    summary: (dbPath) => {
      const raw = addon.sessionStoreSummary(dbPath);
      return raw ? JSON.parse(raw) : null;
    },
    readUsageLines: (dbPath, afterSeq) => JSON.parse(addon.sessionStoreReadUsageLines(dbPath, afterSeq)),
    migrateJsonl: (jsonlPath, dbPath, syncMode = "normal", keepBackup = true) => JSON.parse(addon.sessionStoreMigrateJsonl(jsonlPath, dbPath, syncMode, keepBackup ? 1 : 0))
  };
  cachedBridge = bridge;
  return bridge;
}
function registerGlobalSessionStoreBridge() {
  const bridge = getSessionStoreBridge();
  if (bridge) {
    globalThis[GLOBAL_SESSION_STORE_BRIDGE_KEY] = bridge;
  }
  return bridge;
}

// src/tui-host/auth-ops.ts
import { randomUUID } from "node:crypto";
function isInteractiveProvider(provider) {
  return Boolean(provider.auth?.oauth || typeof provider.auth?.apiKey?.login === "function");
}
function deliverStep(tx, step) {
  if (tx.waiter) {
    const wake = tx.waiter;
    tx.waiter = void 0;
    wake(step);
  } else {
    tx.queuedStep = step;
  }
}
function waitForNextStep(tx) {
  if (tx.queuedStep !== void 0) {
    const next = tx.queuedStep;
    tx.queuedStep = void 0;
    return next instanceof Error ? Promise.reject(next) : Promise.resolve(next);
  }
  return new Promise((resolve2, reject) => {
    tx.waiter = (step) => {
      if (step instanceof Error) reject(step);
      else resolve2(step);
    };
  });
}
var NativeAuthController = class {
  deps;
  pending = /* @__PURE__ */ new Map();
  constructor(deps) {
    this.deps = deps;
  }
  listProviders() {
    const runtime = this.deps.getModelRuntime();
    const all = runtime?.getProviders?.() ?? [];
    const providers = all.filter(isInteractiveProvider).map((p) => ({
      id: p.id,
      provider: p.id,
      name: p.name,
      hasOAuth: Boolean(p.auth?.oauth),
      hasApiKey: typeof p.auth?.apiKey?.login === "function",
      configured: Boolean(runtime?.hasConfiguredAuth?.(p.id))
    }));
    return { providers };
  }
  async listCredentials() {
    const runtime = this.deps.getModelRuntime();
    if (!runtime?.listCredentials) return { credentials: [] };
    const creds = await runtime.listCredentials({ signal: AbortSignal.timeout(15e3) });
    return {
      credentials: creds.map((c) => ({
        provider: c.providerId,
        kind: c.type,
        label: c.type === "oauth" ? "OAuth" : "API key"
      }))
    };
  }
  async logout(providerId) {
    const runtime = this.deps.getModelRuntime();
    if (!runtime?.logout) throw new Error("Provider logout is unavailable in this runtime");
    await runtime.logout(providerId, { signal: AbortSignal.timeout(15e3) });
    return { loggedOut: true, provider: providerId };
  }
  async loginBegin(providerArg) {
    const runtime = this.deps.getModelRuntime();
    if (!runtime?.login) throw new Error("Interactive login is unavailable in this runtime");
    const provider = this.findProvider(runtime, providerArg);
    if (!provider) throw new Error(`Unknown provider: ${providerArg}`);
    const hasOAuth = Boolean(provider.auth?.oauth);
    const hasApiKey = typeof provider.auth?.apiKey?.login === "function";
    if (!hasOAuth && !hasApiKey) {
      throw new Error(`${provider.name} is configured outside interactive login (use environment or config)`);
    }
    let authType = hasApiKey ? "api_key" : "oauth";
    const ui = this.deps.getUiContext();
    if (hasOAuth && hasApiKey && ui) {
      const oauthLabel = provider.auth?.oauth?.name || "OAuth";
      const apiKeyLabel = provider.auth?.apiKey?.name || "API key";
      const picked = await ui.select(`Log in to ${provider.name}`, [oauthLabel, apiKeyLabel]);
      if (!picked) return { done: true, cancelled: true, provider: provider.id };
      authType = picked === oauthLabel ? "oauth" : "api_key";
    }
    const loginId = `login-${randomUUID().slice(0, 8)}`;
    const abortController = new AbortController();
    const tx = {
      loginId,
      providerId: provider.id,
      providerName: provider.name,
      abortController,
      settled: false
    };
    this.pending.set(loginId, tx);
    const promptHandler = async (authPrompt) => {
      if (authPrompt.type === "select" && authPrompt.options && authPrompt.options.length > 0 && ui) {
        const labels = authPrompt.options.map((o) => o.label);
        const chosen = await ui.select(authPrompt.message, labels, { signal: abortController.signal });
        if (abortController.signal.aborted) throw new Error("Login cancelled");
        const match = chosen ? authPrompt.options.find((o) => o.label === chosen) : void 0;
        if (!match) throw new Error("Login cancelled");
        return match.id;
      }
      return new Promise((resolve2, reject) => {
        const onAbort = () => {
          tx.pendingPrompt = void 0;
          reject(new Error("Login cancelled"));
        };
        const cleanup = () => {
          authPrompt.signal?.removeEventListener("abort", onAbort);
          abortController.signal.removeEventListener("abort", onAbort);
        };
        if (authPrompt.signal?.aborted || abortController.signal.aborted) {
          reject(new Error("Login cancelled"));
          return;
        }
        authPrompt.signal?.addEventListener("abort", onAbort, { once: true });
        abortController.signal.addEventListener("abort", onAbort, { once: true });
        tx.pendingPrompt = {
          resolve: (val) => {
            cleanup();
            resolve2(val);
          },
          reject: (err) => {
            cleanup();
            reject(err);
          }
        };
        const isOAuthCode = authPrompt.type === "manual_code" || Boolean(tx.lastAuthUrl);
        deliverStep(tx, {
          done: false,
          loginId,
          provider: provider.id,
          mode: isOAuthCode ? "oauth" : "api_key",
          prompt: authPrompt.message,
          ...tx.lastAuthUrl ? { authUrl: tx.lastAuthUrl } : {},
          ...isOAuthCode ? { instructions: authPrompt.message } : {}
        });
      });
    };
    const notifyHandler = (event) => {
      if (event.type === "auth_url") {
        tx.lastAuthUrl = event.url;
        tx.lastInstructions = event.instructions;
        setTimeout(() => {
          if (!tx.settled && tx.waiter && !tx.pendingPrompt) {
            deliverStep(tx, {
              done: false,
              loginId,
              provider: provider.id,
              mode: "oauth",
              authUrl: event.url,
              instructions: event.instructions ?? "Complete login in your browser..."
            });
          }
        }, 25);
      } else if (event.type === "device_code") {
        deliverStep(tx, {
          done: false,
          loginId,
          provider: provider.id,
          mode: "device_code",
          userCode: event.userCode,
          verificationUrl: event.verificationUri,
          status: "Waiting for authorization..."
        });
      } else if (event.type === "info" || event.type === "progress") {
        ui?.notify(event.message, "info");
      }
    };
    void runtime.login(
      provider.id,
      authType,
      { signal: abortController.signal, prompt: promptHandler, notify: notifyHandler },
      this.deps.getDeviceId ? { getDeviceId: this.deps.getDeviceId } : void 0
    ).then(async () => {
      tx.settled = true;
      this.pending.delete(loginId);
      if (abortController.signal.aborted) {
        if (tx.waiter) {
          deliverStep(tx, { done: true, cancelled: true, provider: provider.id });
        }
        return;
      }
      const model = await this.deps.onAuthenticated?.(provider.id);
      if (abortController.signal.aborted) return;
      const finalStep = {
        done: true,
        provider: provider.id,
        ...model ? { model } : {}
      };
      if (tx.waiter) {
        deliverStep(tx, finalStep);
      } else if (this.deps.onAsyncFinish) {
        this.deps.onAsyncFinish(loginId, true, finalStep);
      } else {
        ui?.notify(`Logged in to ${provider.name}`, "info");
      }
    }).catch((error) => {
      tx.settled = true;
      this.pending.delete(loginId);
      const err = error instanceof Error ? error : new Error(String(error));
      if (tx.waiter) {
        deliverStep(tx, err);
      } else if (!abortController.signal.aborted) {
        if (this.deps.onAsyncFinish) {
          this.deps.onAsyncFinish(loginId, false, void 0, err.message);
        } else {
          ui?.notify(`Login failed for ${provider.name}: ${err.message}`, "error");
        }
      }
    });
    return waitForNextStep(tx);
  }
  async loginReply(loginId, value, cancelled) {
    const tx = this.pending.get(loginId);
    if (!tx) throw new Error(`No active login session: ${loginId}`);
    if (cancelled) {
      this.loginCancel(loginId);
      return { done: true, cancelled: true, provider: tx.providerId };
    }
    if (!tx.pendingPrompt) {
      throw new Error("Login session is not waiting for input");
    }
    const pendingPrompt = tx.pendingPrompt;
    tx.pendingPrompt = void 0;
    tx.queuedStep = void 0;
    const nextStep = waitForNextStep(tx);
    pendingPrompt.resolve(value ?? "");
    return nextStep;
  }
  loginCancel(loginId) {
    const tx = this.pending.get(loginId);
    if (!tx) return { cancelled: false };
    this.pending.delete(loginId);
    tx.settled = true;
    tx.abortController.abort();
    tx.pendingPrompt?.reject(new Error("Login cancelled"));
    tx.pendingPrompt = void 0;
    if (tx.waiter) {
      deliverStep(tx, { done: true, cancelled: true, provider: tx.providerId });
    }
    return { cancelled: true };
  }
  dispose() {
    for (const loginId of [...this.pending.keys()]) {
      this.loginCancel(loginId);
    }
  }
  findProvider(runtime, query) {
    const direct = runtime.getProvider?.(query);
    if (direct) return direct;
    const lower = query.trim().toLowerCase();
    const providers = runtime.getProviders?.() ?? [];
    return providers.find((p) => p.id.toLowerCase() === lower || p.name.toLowerCase() === lower) ?? providers.find((p) => p.id.toLowerCase().startsWith(lower) || p.name.toLowerCase().startsWith(lower)) ?? providers.find((p) => p.id.toLowerCase().includes(lower) || p.name.toLowerCase().includes(lower));
  }
};

// src/tui-host/ext-render.ts
import { randomUUID as randomUUID2 } from "node:crypto";
import { existsSync as existsSync3, readdirSync, readFileSync as readFileSync2 } from "node:fs";
import path2 from "node:path";

// src/tui-host/keybindings-config.ts
import { existsSync as existsSync2, readFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";
var LEGACY_ACTION_MAP = {
  cursorUp: "tui.editor.cursorUp",
  cursorDown: "tui.editor.cursorDown",
  cursorLeft: "tui.editor.cursorLeft",
  cursorRight: "tui.editor.cursorRight",
  cursorWordLeft: "tui.editor.cursorWordLeft",
  cursorWordRight: "tui.editor.cursorWordRight",
  cursorLineStart: "tui.editor.cursorLineStart",
  cursorLineEnd: "tui.editor.cursorLineEnd",
  jumpForward: "tui.editor.jumpForward",
  jumpBackward: "tui.editor.jumpBackward",
  pageUp: "tui.editor.pageUp",
  pageDown: "tui.editor.pageDown",
  deleteCharBackward: "tui.editor.deleteCharBackward",
  deleteCharForward: "tui.editor.deleteCharForward",
  deleteWordBackward: "tui.editor.deleteWordBackward",
  deleteWordForward: "tui.editor.deleteWordForward",
  deleteToLineStart: "tui.editor.deleteToLineStart",
  deleteToLineEnd: "tui.editor.deleteToLineEnd",
  yank: "tui.editor.yank",
  yankPop: "tui.editor.yankPop",
  undo: "tui.editor.undo",
  newLine: "tui.input.newLine",
  submit: "tui.input.submit",
  tab: "tui.input.tab",
  copy: "app.message.copy",
  selectUp: "tui.select.up",
  selectDown: "tui.select.down",
  selectPageUp: "tui.select.pageUp",
  selectPageDown: "tui.select.pageDown",
  selectConfirm: "tui.select.confirm",
  selectCancel: "tui.select.cancel",
  interrupt: "app.interrupt",
  clear: "app.clear",
  exit: "app.exit",
  suspend: "app.suspend",
  cycleThinkingLevel: "app.thinking.cycle",
  cycleModelForward: "app.model.cycleForward",
  cycleModelBackward: "app.model.cycleBackward",
  selectModel: "app.model.select",
  expandTools: "app.tools.expand",
  toggleThinking: "app.thinking.toggle",
  toggleSessionNamedFilter: "app.session.toggleNamedFilter",
  externalEditor: "app.editor.external",
  followUp: "app.message.followUp",
  dequeue: "app.message.dequeue",
  pasteImage: "app.clipboard.pasteImage",
  newSession: "app.session.new",
  tree: "app.session.tree",
  fork: "app.session.fork",
  resume: "app.session.resume",
  treeFoldOrUp: "app.tree.foldOrUp",
  treeUnfoldOrDown: "app.tree.unfoldOrDown",
  treeEditLabel: "app.tree.editLabel",
  treeToggleLabelTimestamp: "app.tree.toggleLabelTimestamp",
  toggleSessionPath: "app.session.togglePath",
  toggleSessionSort: "app.session.toggleSort",
  renameSession: "app.session.rename",
  deleteSession: "app.session.delete",
  deleteSessionNoninvasive: "app.session.deleteNoninvasive"
};
function canonicalKeybindingAction(raw) {
  return LEGACY_ACTION_MAP[raw] ?? raw;
}
function normalizeKeyId(raw) {
  const parts = raw.trim().toLowerCase().split("+").filter(Boolean);
  if (parts.length === 0) return "";
  let shift = false;
  let ctrl = false;
  let alt = false;
  let sup = false;
  const keys = [];
  for (const p of parts) {
    if (p === "shift") shift = true;
    else if (p === "ctrl" || p === "control") ctrl = true;
    else if (p === "alt" || p === "meta" || p === "opt" || p === "option") alt = true;
    else if (p === "super" || p === "cmd" || p === "command") sup = true;
    else keys.push(p === "esc" ? "escape" : p === "return" ? "enter" : p);
  }
  const key = keys.join("+");
  const mods = [];
  if (shift) mods.push("shift");
  if (ctrl) mods.push("ctrl");
  if (alt) mods.push("alt");
  if (sup) mods.push("super");
  if (key) mods.push(key);
  return mods.join("+");
}
function useWindowsKeybindings(platform = process.platform, env = process.env) {
  return platform === "win32" || platform === "linux" && Boolean(env.WSL_DISTRO_NAME || env.WSL_INTEROP);
}
function defaultPiKeybindings(platform = process.platform, env = process.env) {
  const win = useWindowsKeybindings(platform, env);
  const isWin32 = platform === "win32";
  const isDarwin = platform === "darwin";
  return {
    "tui.editor.cursorUp": ["up"],
    "tui.editor.cursorDown": ["down"],
    "tui.editor.historyPrevious": [],
    "tui.editor.historyNext": [],
    "tui.editor.cursorLeft": ["left", "ctrl+b"],
    "tui.editor.cursorRight": ["right", "ctrl+f"],
    "tui.editor.cursorWordLeft": ["alt+left", "ctrl+left", "alt+b"],
    "tui.editor.cursorWordRight": ["alt+right", "ctrl+right", "alt+f"],
    "tui.editor.cursorLineStart": ["home", "ctrl+a"],
    "tui.editor.cursorLineEnd": ["end", "ctrl+e"],
    "tui.editor.jumpForward": ["ctrl+]"],
    "tui.editor.jumpBackward": ["ctrl+alt+]"],
    "tui.editor.pageUp": ["pageup", "ctrl+pageup"],
    "tui.editor.pageDown": ["pagedown", "ctrl+pagedown"],
    "tui.editor.deleteCharBackward": ["backspace"],
    "tui.editor.deleteCharForward": ["delete", "ctrl+d"],
    "tui.editor.deleteWordBackward": ["ctrl+w", "alt+backspace"],
    "tui.editor.deleteWordForward": ["alt+d", "alt+delete"],
    "tui.editor.deleteToLineStart": ["ctrl+u"],
    "tui.editor.deleteToLineEnd": ["ctrl+k"],
    "tui.editor.yank": ["ctrl+y"],
    "tui.editor.yankPop": ["alt+y"],
    "tui.editor.undo": isWin32 ? ["ctrl+z"] : win ? ["alt+z"] : ["ctrl+-"],
    "tui.input.newLine": ["shift+enter", "ctrl+j"],
    "tui.input.submit": ["enter"],
    "tui.input.tab": ["tab"],
    "tui.input.copy": ["ctrl+c"],
    "tui.select.up": ["up"],
    "tui.select.down": ["down"],
    "tui.select.pageUp": ["pageup"],
    "tui.select.pageDown": ["pagedown"],
    "tui.select.confirm": ["enter"],
    "tui.select.cancel": ["escape", "ctrl+c"],
    "tui.altScreen.pageUp": ["pageup"],
    "tui.altScreen.pageDown": ["pagedown"],
    "tui.altScreen.halfPageUp": [],
    "tui.altScreen.halfPageDown": [],
    "tui.altScreen.lineUp": [],
    "tui.altScreen.lineDown": [],
    "tui.altScreen.previousPrompt": win ? ["ctrl+up"] : ["ctrl+shift+up", "ctrl+up"],
    "tui.altScreen.nextPrompt": win ? ["ctrl+down"] : ["ctrl+shift+down", "ctrl+down"],
    "tui.altScreen.search": win ? ["ctrl+f"] : ["ctrl+shift+f"],
    "tui.altScreen.searchNext": ["enter", "ctrl+g"],
    "tui.altScreen.searchPrevious": ["shift+enter", "ctrl+shift+g"],
    "tui.altScreen.searchClose": ["escape"],
    "tui.altScreen.top": ["ctrl+home"],
    "tui.altScreen.bottom": ["ctrl+end"],
    "app.interrupt": ["escape"],
    "app.clear": ["ctrl+c"],
    "app.exit": ["ctrl+d"],
    "app.suspend": isWin32 ? [] : ["ctrl+z"],
    "app.thinking.cycle": ["shift+tab"],
    "app.thinking.save": ["ctrl+s"],
    "app.model.cycleForward": ["ctrl+p"],
    "app.model.cycleBackward": win ? ["alt+p"] : ["shift+ctrl+p"],
    "app.model.select": ["ctrl+l"],
    "app.tools.expand": ["ctrl+o"],
    "app.thinking.toggle": ["ctrl+t"],
    "app.session.toggleNamedFilter": ["ctrl+n"],
    "app.editor.external": ["ctrl+g"],
    "app.message.copy": ["ctrl+x"],
    "app.message.followUp": win ? ["ctrl+q"] : ["alt+enter"],
    "app.message.dequeue": win ? ["alt+q"] : ["alt+up"],
    "app.clipboard.pasteImage": win ? ["alt+v", "ctrl+v"] : ["ctrl+v"],
    "app.session.new": [],
    "app.session.tree": [],
    "app.session.fork": [],
    "app.session.resume": [],
    "app.tree.foldOrUp": isDarwin ? ["alt+left", "ctrl+left"] : ["ctrl+left", "alt+left"],
    "app.tree.unfoldOrDown": isDarwin ? ["alt+right", "ctrl+right"] : ["ctrl+right", "alt+right"],
    "app.tree.editLabel": ["shift+l"],
    "app.tree.toggleLabelTimestamp": ["shift+t"],
    "app.session.togglePath": ["ctrl+p"],
    "app.session.toggleSort": ["ctrl+s"],
    "app.session.rename": ["ctrl+r"],
    "app.session.delete": ["ctrl+d"],
    "app.session.deleteNoninvasive": ["ctrl+backspace"],
    "app.models.save": ["ctrl+s"],
    "app.models.enableAll": ["ctrl+a"],
    "app.models.clearAll": ["ctrl+x"],
    "app.models.toggleProvider": ["ctrl+p"],
    "app.models.reorderUp": ["alt+up"],
    "app.models.reorderDown": ["alt+down"],
    "app.tree.filter.default": ["ctrl+d"],
    "app.tree.filter.noTools": ["ctrl+t"],
    "app.tree.filter.userOnly": ["ctrl+u"],
    "app.tree.filter.labeledOnly": ["ctrl+l"],
    "app.tree.filter.all": ["ctrl+a"],
    "app.tree.filter.cycleForward": ["ctrl+o"],
    "app.tree.filter.cycleBackward": ["shift+ctrl+o"]
  };
}
function parseBindingList(val) {
  if (typeof val === "string") {
    const trimmed = val.trim().toLowerCase();
    return trimmed ? [trimmed] : [];
  }
  if (Array.isArray(val) && val.every((x) => typeof x === "string")) {
    const out = [];
    for (const item of val) {
      const trimmed = item.trim().toLowerCase();
      if (trimmed && !out.includes(trimmed)) out.push(trimmed);
    }
    return out;
  }
  return void 0;
}
function loadEffectivePiKeybindings(agentDir) {
  const base = defaultPiKeybindings();
  const resolvedDir = agentDir || (process.env.PI_CODING_AGENT_DIR?.trim() ? process.env.PI_CODING_AGENT_DIR.trim() : path.join(os.homedir(), ".pi", "agent"));
  const filePath = path.join(resolvedDir, "keybindings.json");
  if (!existsSync2(filePath)) return base;
  try {
    const raw = readFileSync(filePath, "utf8").replace(/^\uFEFF/, "");
    const parsed = JSON.parse(raw);
    if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) return base;
    const map = parsed;
    for (const [rawKey, val] of Object.entries(map)) {
      if (rawKey === "$schema") continue;
      const canonical = canonicalKeybindingAction(rawKey);
      if (canonical !== rawKey && Object.hasOwn(map, canonical)) continue;
      const list = parseBindingList(val);
      if (list !== void 0) base[canonical] = list;
    }
  } catch {
  }
  return base;
}
function matchVtDataToKeyId(data, keyId) {
  const norm = normalizeKeyId(keyId);
  if (!norm) return false;
  if (norm === "escape") return data === "\x1B";
  if (norm === "enter") return data === "\r" || data === "\n";
  if (norm === "shift+enter") return data === "\x1B[13;2u" || data === "\x1B\r";
  if (norm === "alt+enter") return data === "\x1B\r" || data === "\x1B\n";
  if (norm === "tab") return data === "	";
  if (norm === "shift+tab") return data === "\x1B[Z" || data === "\x1B[1;2Z" || data === "\x1B[9;2u";
  if (norm === "backspace") return data === "\x7F" || data === "\b";
  if (norm === "delete") return data === "\x1B[3~";
  if (norm === "up") return data === "\x1B[A";
  if (norm === "down") return data === "\x1B[B";
  if (norm === "right") return data === "\x1B[C";
  if (norm === "left") return data === "\x1B[D";
  if (norm === "home") return data === "\x1B[H" || data === "\x1B[1~";
  if (norm === "end") return data === "\x1B[F" || data === "\x1B[4~";
  if (norm === "pageup") return data === "\x1B[5~";
  if (norm === "pagedown") return data === "\x1B[6~";
  if (norm === "space") return data === " ";
  if (norm.startsWith("ctrl+") && norm.length === 6) {
    const code = norm.charCodeAt(5);
    if (code >= 97 && code <= 122) return data === String.fromCharCode(code - 96);
  }
  if (norm.startsWith("alt+") && norm.length === 5) {
    return data === `\x1B${norm[4]}`;
  }
  if (norm.length === 1) return data === norm;
  return false;
}

// src/tui-host/ext-render.ts
var NATIVE_FAST_PATH_TOOLS = /* @__PURE__ */ new Set([
  "read",
  "edit",
  "write",
  "bash",
  "exec_command",
  "write_stdin",
  "find",
  "grep",
  "ls",
  "codemode"
]);
var DEFAULT_KEYBINDING_TEXT = {
  "app.tools.expand": "ctrl+o",
  "app.thinking.toggle": "ctrl+t",
  "app.interrupt": "esc",
  "tui.select.confirm": "enter",
  "tui.select.cancel": "esc",
  "tui.select.up": "up",
  "tui.select.down": "down"
};
var KEYBINDING_MATCH_SEQUENCES = {
  "tui.select.up": ["\x1B[A", ""],
  "tui.select.down": ["\x1B[B", ""],
  "tui.select.confirm": ["\r", "\n"],
  "tui.select.cancel": ["\x1B", ""],
  "tui.select.pageUp": ["\x1B[5~"],
  "tui.select.pageDown": ["\x1B[6~"],
  "tui.editor.submit": ["\r", "\n"],
  "tui.editor.newLine": ["\x1B\r", "\x1B\n"],
  "tui.editor.deleteCharBackward": ["\x7F", "\b"],
  "tui.editor.cursorLeft": ["\x1B[D", ""],
  "tui.editor.cursorRight": ["\x1B[C", ""],
  "tui.editor.cursorLineStart": ["", "\x1B[H"],
  "tui.editor.cursorLineEnd": ["", "\x1B[F"],
  "tui.input.tab": ["	"],
  "tui.input.shiftTab": ["\x1B[Z"],
  "app.interrupt": ["\x1B"],
  "app.tools.expand": [""],
  "app.thinking.toggle": [""]
};
var FALLBACK_DARK_COLORS = {
  accent: "okhsl(295 50% 67%)",
  border: "okhsl(231 57% 65%)",
  borderAccent: "okhsl(295 53% 64%)",
  borderMuted: "okhsl(229 8% 53%)",
  success: "okhsl(159 59% 67%)",
  error: "okhsl(20 72% 67%)",
  warning: "okhsl(83 88% 67%)",
  muted: "okhsl(229 6% 67%)",
  dim: "okhsl(229 8% 56%)",
  text: "okhsl(234 3% 89%)",
  thinkingText: "okhsl(226 7% 65%)",
  selectedBg: "okhsl(233 41% 24%)",
  userMessageBg: "okhsl(233 41% 24%)",
  userMessageText: "okhsl(234 3% 89%)",
  customMessageBg: "okhsl(295 42% 24%)",
  customMessageText: "okhsl(229 6% 67%)",
  customMessageLabel: "okhsl(295 50% 67%)",
  toolPendingBg: "okhsl(229 5% 24%)",
  toolSuccessBg: "okhsl(158 46% 25%)",
  toolErrorBg: "okhsl(19 54% 25%)",
  toolTitle: "okhsl(234 3% 89%)",
  toolOutput: "okhsl(229 6% 67%)",
  mdHeading: "okhsl(83 88% 67%)",
  mdLink: "okhsl(232 54% 67%)",
  mdLinkUrl: "okhsl(229 6% 67%)",
  mdCode: "okhsl(295 50% 67%)",
  mdCodeBlock: "okhsl(159 59% 67%)",
  mdCodeBlockBorder: "okhsl(229 6% 67%)",
  mdQuote: "okhsl(229 6% 67%)",
  mdQuoteBorder: "okhsl(229 6% 67%)",
  mdHr: "okhsl(229 6% 67%)",
  mdListBullet: "okhsl(295 50% 67%)",
  toolDiffAdded: "okhsl(159 59% 67%)",
  toolDiffRemoved: "okhsl(20 72% 67%)",
  toolDiffContext: "okhsl(229 6% 67%)",
  thinkingOff: "okhsl(229 8% 49%)",
  thinkingMinimal: "okhsl(232 20% 52%)",
  thinkingLow: "okhsl(232 45% 54%)",
  thinkingMedium: "okhsl(263 59% 56%)",
  thinkingHigh: "okhsl(295 73% 59%)",
  thinkingXhigh: "okhsl(337 81% 61%)",
  thinkingMax: "okhsl(20 99% 63%)",
  bashMode: "okhsl(159 64% 65%)"
};
var FALLBACK_LIGHT_COLORS = {
  accent: "okhsl(295 60% 46%)",
  border: "okhsl(231 67% 55%)",
  borderAccent: "okhsl(295 59% 55%)",
  borderMuted: "okhsl(235 7% 66%)",
  success: "okhsl(159 75% 46%)",
  error: "okhsl(20 91% 47%)",
  warning: "okhsl(83 99% 47%)",
  muted: "okhsl(229 8% 47%)",
  dim: "okhsl(229 7% 59%)",
  text: "okhsl(225 5% 27%)",
  thinkingText: "okhsl(234 8% 55%)",
  selectedBg: "okhsl(235 19% 91%)",
  userMessageBg: "okhsl(235 19% 91%)",
  userMessageText: "okhsl(225 5% 27%)",
  customMessageBg: "okhsl(295 25% 91%)",
  customMessageText: "okhsl(229 8% 47%)",
  customMessageLabel: "okhsl(295 60% 46%)",
  toolPendingBg: "okhsl(248 3% 91%)",
  toolSuccessBg: "okhsl(156 21% 91%)",
  toolErrorBg: "okhsl(24 23% 91%)",
  toolTitle: "okhsl(225 5% 27%)",
  toolOutput: "okhsl(229 8% 47%)",
  mdHeading: "okhsl(83 99% 47%)",
  mdLink: "okhsl(231 68% 47%)",
  mdLinkUrl: "okhsl(229 8% 47%)",
  mdCode: "okhsl(295 60% 46%)",
  mdCodeBlock: "okhsl(159 75% 46%)",
  mdCodeBlockBorder: "okhsl(229 8% 47%)",
  mdQuote: "okhsl(229 8% 47%)",
  mdQuoteBorder: "okhsl(229 8% 47%)",
  mdHr: "okhsl(229 8% 47%)",
  mdListBullet: "okhsl(295 60% 46%)",
  toolDiffAdded: "okhsl(159 75% 46%)",
  toolDiffRemoved: "okhsl(20 91% 47%)",
  toolDiffContext: "okhsl(229 8% 47%)",
  thinkingOff: "okhsl(223 5% 80%)",
  thinkingMinimal: "okhsl(229 14% 78%)",
  thinkingLow: "okhsl(232 33% 76%)",
  thinkingMedium: "okhsl(264 48% 74%)",
  thinkingHigh: "okhsl(295 62% 72%)",
  thinkingXhigh: "okhsl(337 74% 70%)",
  thinkingMax: "okhsl(20 98% 68%)",
  bashMode: "okhsl(159 74% 55%)"
};
function clamp01(v) {
  return v < 0 ? 0 : v > 1 ? 1 : v;
}
function srgbTransfer(c) {
  const v = clamp01(c);
  return v >= 31308e-7 ? 1.055 * Math.pow(v, 1 / 2.4) - 0.055 : 12.92 * v;
}
function oklabToRgb(L, a, b) {
  const l_ = L + 0.3963377774 * a + 0.2158037573 * b;
  const m_ = L - 0.1055613458 * a - 0.0638541728 * b;
  const s_ = L - 0.0894841775 * a - 1.291485548 * b;
  const l = l_ * l_ * l_;
  const m = m_ * m_ * m_;
  const s = s_ * s_ * s_;
  const r = 4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s;
  const g = -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s;
  const bl = -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s;
  return [
    Math.round(srgbTransfer(r) * 255),
    Math.round(srgbTransfer(g) * 255),
    Math.round(srgbTransfer(bl) * 255)
  ];
}
function toeInv(x) {
  const k1 = 0.206;
  const k2 = 0.03;
  const k3 = (1 + k1) / (1 + k2);
  return (x * x + k1 * x) / (k3 * (x + k2));
}
function computeMaxSaturation(a, b) {
  let k0, k1, k2, k3, k4, wl, wm, ws;
  if (-1.88170328 * a - 0.80936493 * b > 1) {
    k0 = 1.19086277;
    k1 = 1.76576728;
    k2 = 0.59662641;
    k3 = 0.75515197;
    k4 = 0.56771245;
    wl = 4.0767416621;
    wm = -3.3077115913;
    ws = 0.2309699292;
  } else if (1.81444104 * a - 1.19445276 * b > 1) {
    k0 = 0.73956515;
    k1 = -0.45954404;
    k2 = 0.08285427;
    k3 = 0.1254107;
    k4 = 0.14503204;
    wl = -1.2684380046;
    wm = 2.6097574011;
    ws = -0.3413193965;
  } else {
    k0 = 1.35733652;
    k1 = -915799e-8;
    k2 = -1.1513021;
    k3 = -0.50559606;
    k4 = 692167e-8;
    wl = -0.0041960863;
    wm = -0.7034186147;
    ws = 1.707614701;
  }
  let S = k0 + k1 * a + k2 * b + k3 * a * a + k4 * a * b;
  const kl = 0.3963377774 * a + 0.2158037573 * b;
  const km = -0.1055613458 * a - 0.0638541728 * b;
  const ks = -0.0894841775 * a - 1.291485548 * b;
  const l_ = 1 + S * kl, m_ = 1 + S * km, s_ = 1 + S * ks;
  const l = l_ * l_ * l_, m = m_ * m_ * m_, s = s_ * s_ * s_;
  const lds = 3 * kl * l_ * l_, mds = 3 * km * m_ * m_, sds = 3 * ks * s_ * s_;
  const lds2 = 6 * kl * kl * l_, mds2 = 6 * km * km * m_, sds2 = 6 * ks * ks * s_;
  const f = wl * l + wm * m + ws * s;
  const f1 = wl * lds + wm * mds + ws * sds;
  const f2 = wl * lds2 + wm * mds2 + ws * sds2;
  S -= f * f1 / (f1 * f1 - 0.5 * f * f2);
  return S;
}
function findCusp(a, b) {
  const S = computeMaxSaturation(a, b);
  const l_ = 1 + S * (0.3963377774 * a + 0.2158037573 * b);
  const m_ = 1 + S * (-0.1055613458 * a - 0.0638541728 * b);
  const s_ = 1 + S * (-0.0894841775 * a - 1.291485548 * b);
  const l = l_ * l_ * l_, m = m_ * m_ * m_, s = s_ * s_ * s_;
  const r = 4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s;
  const g = -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s;
  const bl = -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s;
  const L = Math.cbrt(1 / Math.max(r, g, bl));
  return [L, L * S];
}
function findGamutIntersection(a, b, L1, C1, L0, cusp) {
  const [cuspL, cuspC] = cusp;
  if ((L1 - L0) * cuspC - (cuspL - L0) * C1 <= 0) {
    return cuspC * L0 / (C1 * cuspL + cuspC * (L0 - L1));
  }
  let t = cuspC * (L0 - 1) / (C1 * (cuspL - 1) + cuspC * (L0 - L1));
  const dL = L1 - L0, dC = C1;
  const kl = 0.3963377774 * a + 0.2158037573 * b;
  const km = -0.1055613458 * a - 0.0638541728 * b;
  const ks = -0.0894841775 * a - 1.291485548 * b;
  const ldt = dL + dC * kl, mdt = dL + dC * km, sdt = dL + dC * ks;
  const L = L0 * (1 - t) + t * L1, C = t * C1;
  const l_ = L + C * kl, m_ = L + C * km, s_ = L + C * ks;
  const l = l_ * l_ * l_, m = m_ * m_ * m_, s = s_ * s_ * s_;
  const ldt1 = 3 * ldt * l_ * l_, mdt1 = 3 * mdt * m_ * m_, sdt1 = 3 * sdt * s_ * s_;
  const ldt2 = 6 * ldt * ldt * l_, mdt2 = 6 * mdt * mdt * m_, sdt2 = 6 * sdt * sdt * s_;
  const r = 4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s - 1;
  const r1 = 4.0767416621 * ldt1 - 3.3077115913 * mdt1 + 0.2309699292 * sdt1;
  const r2 = 4.0767416621 * ldt2 - 3.3077115913 * mdt2 + 0.2309699292 * sdt2;
  const ur = r1 / (r1 * r1 - 0.5 * r * r2), tr = r1 > 0 ? -r * ur : 1e6;
  const g = -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s - 1;
  const g1 = -1.2684380046 * ldt1 + 2.6097574011 * mdt1 - 0.3413193965 * sdt1;
  const g2 = -1.2684380046 * ldt2 + 2.6097574011 * mdt2 - 0.3413193965 * sdt2;
  const ug = g1 / (g1 * g1 - 0.5 * g * g2), tg = g1 > 0 ? -g * ug : 1e6;
  const bl = -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s - 1;
  const b1 = -0.0041960863 * ldt1 - 0.7034186147 * mdt1 + 1.707614701 * sdt1;
  const b2 = -0.0041960863 * ldt2 - 0.7034186147 * mdt2 + 1.707614701 * sdt2;
  const ub = b1 / (b1 * b1 - 0.5 * bl * b2), tb = b1 > 0 ? -bl * ub : 1e6;
  return t + Math.min(tr, tg, tb);
}
function okhslToRgb(hDeg, sPct, lPct) {
  const l = clamp01(lPct / 100);
  const s = clamp01(sPct / 100);
  if (l === 1) return [255, 255, 255];
  if (l === 0) return [0, 0, 0];
  const rad = (hDeg % 360 + 360) % 360 * (Math.PI / 180);
  const a_ = Math.cos(rad), b_ = Math.sin(rad);
  const L = toeInv(l);
  const cusp = findCusp(a_, b_);
  const STmax = [cusp[1] / cusp[0], cusp[1] / (1 - cusp[0])];
  const S0 = 0.5;
  const k = 1 - S0 / STmax[0];
  const C0 = L * STmax[0] / (1 - k * S0);
  const Cmid = 0.9 * (cusp[1] * Math.min(L / cusp[0], (1 - L) / (1 - cusp[0])));
  const Cmax = findGamutIntersection(a_, b_, L, 1, L, cusp);
  const mid = 0.8;
  let C;
  if (s < mid) {
    const t = s / mid;
    const k1 = mid * C0;
    const k2 = 1 - k1 / Math.max(1e-6, Cmid);
    C = t * k1 / (1 - k2 * t);
  } else {
    const t = (s - mid) / (1 - mid);
    const k0 = Cmid;
    const k1 = (1 - mid) * Cmid * Cmid * mid * C0 / Math.max(1e-6, C0 * (Cmid - mid * C0) || 1);
    const k2 = 1 - k1 / Math.max(1e-6, Cmax - Cmid);
    C = k0 + t * k1 / (1 - k2 * t);
  }
  return oklabToRgb(L, C * a_, C * b_);
}
function parseColorSpec(spec) {
  if (typeof spec === "number" && Number.isInteger(spec) && spec >= 0 && spec <= 255) {
    return `5;${spec}`;
  }
  if (typeof spec !== "string") return "";
  const trimmed = spec.trim();
  if (!trimmed) return "";
  const hex = /^#([0-9a-fA-F]{3}|[0-9a-fA-F]{6})$/.exec(trimmed);
  if (hex) {
    const h = hex[1];
    const full = h.length === 3 ? h.split("").map((c) => c + c).join("") : h;
    const r = Number.parseInt(full.slice(0, 2), 16);
    const g = Number.parseInt(full.slice(2, 4), 16);
    const b = Number.parseInt(full.slice(4, 6), 16);
    return `2;${r};${g};${b}`;
  }
  const okhsl = /^okhsl\(\s*([0-9.]+)(?:deg)?\s+([0-9.]+)%\s+([0-9.]+)%\s*\)$/i.exec(trimmed);
  if (okhsl) {
    const [r, g, b] = okhslToRgb(Number(okhsl[1]), Number(okhsl[2]), Number(okhsl[3]));
    return `2;${r};${g};${b}`;
  }
  return "";
}
function resolveColorMap(rawColors, vars) {
  const out = /* @__PURE__ */ new Map();
  const resolve2 = (val, depth = 0) => {
    if (depth > 8) return "";
    if (typeof val === "string" && Object.hasOwn(vars, val)) {
      return resolve2(vars[val], depth + 1);
    }
    return parseColorSpec(val);
  };
  for (const [key, val] of Object.entries(rawColors)) {
    const code = resolve2(val);
    if (code) out.set(key, code);
  }
  return out;
}
var HeadlessTheme = class {
  name;
  sourcePath;
  appearance;
  colorCodes;
  constructor(name, colorCodes, appearance, sourcePath) {
    this.name = name;
    this.colorCodes = colorCodes;
    this.appearance = appearance;
    this.sourcePath = sourcePath;
  }
  getColorMode() {
    return "truecolor";
  }
  getFgAnsi(color) {
    const code = this.colorCodes.get(color);
    return code ? `\x1B[38;${code}m` : "";
  }
  getBgAnsi(color) {
    const code = this.colorCodes.get(color);
    return code ? `\x1B[48;${code}m` : "";
  }
  fg(color, text) {
    const ansi = this.getFgAnsi(color);
    return ansi ? `${ansi}${text}\x1B[39m` : text;
  }
  bg(color, text) {
    const ansi = this.getBgAnsi(color);
    return ansi ? `${ansi}${text}\x1B[49m` : text;
  }
  bold(text) {
    return `\x1B[1m${text}\x1B[22m`;
  }
  italic(text) {
    return `\x1B[3m${text}\x1B[23m`;
  }
  underline(text) {
    return `\x1B[4m${text}\x1B[24m`;
  }
  inverse(text) {
    return `\x1B[7m${text}\x1B[27m`;
  }
  strikethrough(text) {
    return `\x1B[9m${text}\x1B[29m`;
  }
  getThinkingBorderColor(level) {
    const key = `thinking${level.charAt(0).toUpperCase()}${level.slice(1)}`;
    return (str) => this.fg(this.colorCodes.has(key) ? key : "thinkingMedium", str);
  }
  getBashModeBorderColor() {
    return (str) => this.fg("bashMode", str);
  }
};
function loadHeadlessTheme(themeName, searchDirs) {
  const requested = (themeName || "dark").trim() || "dark";
  for (const dir of searchDirs) {
    const candidate = path2.join(dir, `${requested}.json`);
    if (!existsSync3(candidate)) continue;
    try {
      const parsed = JSON.parse(readFileSync2(candidate, "utf8"));
      const appearance = parsed.appearance === "light" ? "light" : "dark";
      const baseColors = appearance === "light" ? FALLBACK_LIGHT_COLORS : FALLBACK_DARK_COLORS;
      const merged = { ...baseColors, ...parsed.colors ?? {} };
      return new HeadlessTheme(
        typeof parsed.name === "string" && parsed.name ? parsed.name : requested,
        resolveColorMap(merged, parsed.vars ?? {}),
        appearance,
        candidate
      );
    } catch {
    }
  }
  const isLight = requested.toLowerCase().includes("light");
  return new HeadlessTheme(
    requested,
    resolveColorMap(isLight ? FALLBACK_LIGHT_COLORS : FALLBACK_DARK_COLORS, {}),
    isLight ? "light" : "dark"
  );
}
function listAvailableThemeFiles(searchDirs) {
  const seen = /* @__PURE__ */ new Map([
    ["dark", void 0],
    ["light", void 0]
  ]);
  for (const dir of searchDirs) {
    if (!existsSync3(dir)) continue;
    try {
      for (const entry of readdirSync(dir)) {
        if (!entry.endsWith(".json")) continue;
        const name = entry.slice(0, -5);
        seen.set(name, path2.join(dir, entry));
      }
    } catch {
    }
  }
  return [...seen.entries()].map(([name, filePath]) => ({ name, path: filePath }));
}
var ANSI_STRIP_RE = /\x1b(?:\[[0-9:;?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])/g;
function charDisplayWidth(cp) {
  if (cp < 32 || cp === 127) return 0;
  if (cp >= 4352 && cp <= 4447 || cp >= 11904 && cp <= 12350 || cp >= 12353 && cp <= 13311 || cp >= 13312 && cp <= 19903 || cp >= 19968 && cp <= 40959 || cp >= 44032 && cp <= 55203 || cp >= 63744 && cp <= 64255 || cp >= 65040 && cp <= 65135 || cp >= 65281 && cp <= 65376 || cp >= 127744 && cp <= 129791) {
    return 2;
  }
  return 1;
}
function visibleWidth(text) {
  const clean = text.replace(ANSI_STRIP_RE, "");
  let w = 0;
  for (const ch of clean) {
    w += charDisplayWidth(ch.codePointAt(0) ?? 0);
  }
  return w;
}
function applyBgFill(line, width, padX, bgAnsi) {
  const padStr = " ".repeat(padX);
  const vis = visibleWidth(line);
  const trail = Math.max(0, width - padX - vis);
  const body = `${padStr}${line}${" ".repeat(trail)}`;
  if (!bgAnsi) return body;
  const patched = body.replaceAll("\x1B[49m", bgAnsi).replaceAll("\x1B[0m", `\x1B[0m${bgAnsi}`);
  return `${bgAnsi}${patched}\x1B[0m`;
}
function makeKeybindingsAdapter() {
  const effective = loadEffectivePiKeybindings();
  return {
    matches(data, keybinding) {
      const action = canonicalKeybindingAction(keybinding);
      const keys = effective[action];
      if (keys) {
        return keys.some((k) => matchVtDataToKeyId(data, k));
      }
      const seqs = KEYBINDING_MATCH_SEQUENCES[keybinding];
      return seqs ? seqs.includes(data) : false;
    },
    getKeys(keybinding) {
      const action = canonicalKeybindingAction(keybinding);
      if (Object.hasOwn(effective, action)) {
        return [...effective[action] ?? []];
      }
      const text = DEFAULT_KEYBINDING_TEXT[keybinding];
      return text ? [text] : [];
    },
    getEffectiveConfig() {
      return { ...effective };
    }
  };
}
var MAX_RENDER_CACHE = 256;
var MAX_TOOL_ARGS_CACHE = 512;
var MAX_COLLAPSED_LINES = 256;
var MAX_EXPANDED_LINES = 4096;
var ExtensionRenderHost = class {
  opts;
  theme;
  viewportWidth = 120;
  widgetWidth = 120;
  viewportHeight = 40;
  toolsExpanded = false;
  renderCache = /* @__PURE__ */ new Map();
  toolArgsById = /* @__PURE__ */ new Map();
  componentWidgets = /* @__PURE__ */ new Map();
  customOverlays = /* @__PURE__ */ new Map();
  autocompleteProvider = {
    getSuggestions: () => null,
    applyCompletion: (lines, cursorLine, cursorCol) => ({ lines, cursorLine, cursorCol })
  };
  autocompleteRegistered = false;
  unregisterRenderAction;
  unregisterLifecycleBridge;
  disposed = false;
  constructor(opts) {
    this.opts = opts;
    this.theme = loadHeadlessTheme(opts.getThemeName?.(), opts.themeSearchDirs);
    this.unregisterRenderAction = opts.bridges.registerActionHandler("ext_render", async (action) => {
      return this.handleRenderAction(action.kind, action.payload);
    });
    this.unregisterLifecycleBridge = opts.bridges.register({
      id: "ext_render_lifecycle",
      attach() {
      },
      onSessionTransition: () => {
        this.settleCustomOverlays();
      }
    });
  }
  get currentTheme() {
    return this.theme;
  }
  get currentWidth() {
    return this.viewportWidth;
  }
  get isToolsExpanded() {
    return this.toolsExpanded;
  }
  refreshTheme(themeName) {
    const nextName = themeName ?? this.opts.getThemeName?.();
    if (nextName && nextName === this.theme.name) return;
    this.theme = loadHeadlessTheme(nextName, this.opts.themeSearchDirs);
    this.renderCache.clear();
    this.rerenderAllComponentWidgets();
    this.rerenderAllCustomOverlays();
  }
  listThemes() {
    return listAvailableThemeFiles(this.opts.themeSearchDirs);
  }
  getThemeByName(name) {
    return loadHeadlessTheme(name, this.opts.themeSearchDirs);
  }
  recordToolArgs(toolCallId, toolName, args) {
    if (!toolCallId) return;
    this.toolArgsById.delete(toolCallId);
    this.toolArgsById.set(toolCallId, { toolName, args });
    if (this.toolArgsById.size > MAX_TOOL_ARGS_CACHE) {
      const oldest = this.toolArgsById.keys().next().value;
      if (oldest !== void 0) this.toolArgsById.delete(oldest);
    }
  }
  recordAssistantEntryToolCalls(entry) {
    if (!entry || typeof entry !== "object") return;
    const msg = entry.message;
    if (!msg || typeof msg !== "object") return;
    const content = msg.content;
    if (!Array.isArray(content)) return;
    for (const block of content) {
      if (!block || typeof block !== "object") continue;
      const rec = block;
      if (rec.type === "toolCall" && typeof rec.id === "string" && typeof rec.name === "string") {
        this.recordToolArgs(rec.id, rec.name, rec.arguments ?? {});
      }
    }
  }
  resolveCustomToolDef(toolName) {
    const runner = this.opts.getRunner();
    if (!runner) return void 0;
    const baseDef = runner.getToolDefinition?.(toolName);
    const isFastPath = NATIVE_FAST_PATH_TOOLS.has(toolName.toLowerCase());
    if (isFastPath) {
      const src = baseDef?.sourceInfo?.source;
      if (!src || src === "builtin") return void 0;
    }
    const resolved = runner.resolveToolRenderers ? runner.resolveToolRenderers(toolName, () => baseDef) : baseDef;
    if (!resolved || typeof resolved !== "object") return void 0;
    if (typeof resolved.renderCall !== "function" && typeof resolved.renderResult !== "function") {
      return void 0;
    }
    return resolved;
  }
  hasCustomToolRenderer(toolName) {
    return this.resolveCustomToolDef(toolName) !== void 0;
  }
  hasCustomMessageRenderer(customType) {
    const runner = this.opts.getRunner();
    return typeof runner?.getMessageRenderer?.(customType) === "function";
  }
  makeKeyText() {
    return (id) => DEFAULT_KEYBINDING_TEXT[id] ?? id;
  }
  makeKeyHint() {
    const kt = this.makeKeyText();
    return (id, desc) => `${this.theme.fg("dim", kt(id))} ${this.theme.fg("muted", desc)}`;
  }
  putCache(key, lines) {
    this.renderCache.delete(key);
    this.renderCache.set(key, lines);
    if (this.renderCache.size > MAX_RENDER_CACHE) {
      const oldest = this.renderCache.keys().next().value;
      if (oldest !== void 0) this.renderCache.delete(oldest);
    }
    return lines;
  }
  renderTool(input) {
    const def = this.resolveCustomToolDef(input.toolName);
    if (!def) return void 0;
    const width = Math.max(20, Math.floor(input.width ?? this.viewportWidth));
    const expanded = input.expanded ?? this.toolsExpanded;
    const cacheKey = !input.isPartial && input.cacheKey ? `tool|${input.cacheKey}|${width}|${expanded ? 1 : 0}|${this.theme.name}` : void 0;
    if (cacheKey) {
      const cached = this.renderCache.get(cacheKey);
      if (cached) return cached;
    }
    const recorded = this.toolArgsById.get(input.toolCallId);
    const args = input.args !== void 0 ? input.args : recorded?.args ?? this.opts.findToolArgs?.(input.toolCallId) ?? {};
    const outputPad = 1;
    const shell = def.renderShell ?? "default";
    const innerWidth = shell === "self" ? width : Math.max(1, width - outputPad * 2);
    const ctx = {
      args,
      toolCallId: input.toolCallId,
      invalidate: () => {
      },
      state: {},
      cwd: this.opts.getCwd(),
      executionStarted: true,
      argsComplete: !input.isPartial,
      argsReceived: true,
      isPartial: input.isPartial,
      expanded,
      showImages: false,
      isError: input.isError,
      durationMs: input.isPartial ? void 0 : input.durationMs,
      outputPad,
      keyText: this.makeKeyText(),
      keyHint: this.makeKeyHint()
    };
    const rawLines = [];
    try {
      if (typeof def.renderCall === "function") {
        const callComp = def.renderCall(args, this.theme, ctx);
        if (callComp && typeof callComp.render === "function") {
          const rendered = callComp.render(innerWidth);
          if (Array.isArray(rendered)) {
            for (const item of rendered) rawLines.push(...String(item).split(/\r?\n/));
          }
        }
      }
    } catch {
    }
    if (input.result) {
      try {
        if (typeof def.renderResult === "function") {
          const normalizedResult = {
            content: Array.isArray(input.result.content) ? input.result.content : [],
            details: input.result.details
          };
          const resComp = def.renderResult(normalizedResult, { expanded, isPartial: input.isPartial }, this.theme, ctx);
          if (resComp && typeof resComp.render === "function") {
            const rendered = resComp.render(innerWidth);
            if (Array.isArray(rendered)) {
              for (const item of rendered) rawLines.push(...String(item).split(/\r?\n/));
            }
          }
        }
      } catch {
      }
    }
    if (rawLines.length === 0) return void 0;
    const cap = expanded ? MAX_EXPANDED_LINES : MAX_COLLAPSED_LINES;
    const clipped = rawLines.length > cap ? rawLines.slice(0, cap) : rawLines;
    let finalLines;
    if (shell === "self") {
      finalLines = clipped;
    } else {
      const bgToken = input.isPartial ? "toolPendingBg" : input.isError ? "toolErrorBg" : "toolSuccessBg";
      const bgAnsi = this.theme.getBgAnsi(bgToken);
      const blank = applyBgFill("", width, outputPad, bgAnsi);
      finalLines = [blank, ...clipped.map((l) => applyBgFill(l, width, outputPad, bgAnsi)), blank];
    }
    return cacheKey ? this.putCache(cacheKey, finalLines) : finalLines;
  }
  renderCustomMessage(input) {
    const runner = this.opts.getRunner();
    const renderer = runner?.getMessageRenderer?.(input.customType);
    if (typeof renderer !== "function") return void 0;
    const width = Math.max(20, Math.floor(input.width ?? this.viewportWidth));
    const expanded = input.expanded ?? this.toolsExpanded;
    const cacheKey = `msg|${input.entryId}|${width}|${expanded ? 1 : 0}|${this.theme.name}`;
    const cached = this.renderCache.get(cacheKey);
    if (cached) return cached;
    const message = {
      role: "custom",
      customType: input.customType,
      content: input.content,
      display: true,
      details: input.details,
      timestamp: input.timestamp ? Date.parse(input.timestamp) || Date.now() : Date.now()
    };
    try {
      const comp = renderer(
        message,
        { expanded, outputPad: 1, keyText: this.makeKeyText(), keyHint: this.makeKeyHint() },
        this.theme
      );
      if (!comp || typeof comp.render !== "function") return void 0;
      const rendered = comp.render(width);
      if (!Array.isArray(rendered) || rendered.length === 0) return void 0;
      const cap = expanded ? MAX_EXPANDED_LINES : MAX_COLLAPSED_LINES;
      const flat = [];
      for (const item of rendered) {
        for (const part of String(item).split(/\r?\n/)) {
          flat.push(part);
          if (flat.length >= cap) break;
        }
        if (flat.length >= cap) break;
      }
      return this.putCache(cacheKey, flat);
    } catch {
      return void 0;
    }
  }
  enrichHistoryBody(entry, entryId, findToolArgs) {
    if (!entry || typeof entry !== "object") return { body: entry };
    const rec = entry;
    if (rec.type === "message") {
      const msg = rec.message;
      if (msg?.role === "assistant") {
        this.recordAssistantEntryToolCalls(entry);
        return { body: entry };
      }
      if (msg?.role === "toolResult" && typeof msg.toolName === "string") {
        const toolCallId = typeof msg.toolCallId === "string" ? msg.toolCallId : entryId;
        const scannedArgs = this.toolArgsById.has(toolCallId) ? void 0 : findToolArgs?.(toolCallId);
        if (scannedArgs !== void 0) {
          this.recordToolArgs(toolCallId, msg.toolName, scannedArgs);
        }
        const lines = this.renderTool({
          toolCallId,
          toolName: msg.toolName,
          ...scannedArgs !== void 0 ? { args: scannedArgs } : {},
          result: { content: msg.content, details: msg.details },
          isError: Boolean(msg.isError),
          isPartial: false,
          durationMs: typeof msg.durationMs === "number" ? msg.durationMs : void 0,
          cacheKey: entryId
        });
        if (lines && lines.length > 0) {
          return {
            body: { ...rec, __metisRenderedLines: lines, __metisRenderedWidth: this.viewportWidth },
            renderedLines: lines
          };
        }
      }
    } else if (rec.type === "custom_message" && typeof rec.customType === "string") {
      const lines = this.renderCustomMessage({
        entryId,
        customType: rec.customType,
        content: rec.content,
        details: rec.details,
        timestamp: typeof rec.timestamp === "string" ? rec.timestamp : void 0
      });
      if (lines && lines.length > 0) {
        return {
          body: { ...rec, __metisRenderedLines: lines, __metisRenderedWidth: this.viewportWidth },
          renderedLines: lines
        };
      }
    }
    return { body: entry };
  }
  setComponentWidget(key, factory, placement) {
    const prev = this.componentWidgets.get(key);
    if (prev) {
      if (prev.pendingTimer) clearTimeout(prev.pendingTimer);
      try {
        prev.component.dispose?.();
      } catch {
      }
      this.componentWidgets.delete(key);
    }
    if (!factory) {
      this.opts.uiBridge.sendWidget(key, null, placement);
      return;
    }
    const mounted = {
      key,
      placement,
      component: { render: () => [] }
    };
    const virtualTui = {
      requestRender: () => {
        if (mounted.pendingTimer) return;
        mounted.pendingTimer = setTimeout(() => {
          mounted.pendingTimer = void 0;
          this.pushComponentWidget(mounted);
        }, 16);
        mounted.pendingTimer.unref?.();
      },
      terminal: {
        get columns() {
          return selfWidth();
        },
        get rows() {
          return selfHeight();
        }
      }
    };
    const selfWidth = () => this.viewportWidth;
    const selfHeight = () => this.viewportHeight;
    try {
      const comp = factory(virtualTui, this.theme);
      if (!comp || typeof comp.render !== "function") {
        this.opts.uiBridge.sendWidget(key, null, placement);
        return;
      }
      mounted.component = comp;
      this.componentWidgets.set(key, mounted);
      this.pushComponentWidget(mounted);
    } catch (err) {
      this.opts.ui.notify(
        `Widget "${key}" failed: ${err instanceof Error ? err.message : String(err)}`,
        "warning"
      );
    }
  }
  pushComponentWidget(mounted) {
    try {
      const lines = mounted.component.render(this.widgetWidth);
      const normalized = [];
      if (Array.isArray(lines)) {
        for (const item of lines) {
          for (const part of String(item).split(/\r?\n/)) {
            normalized.push(part);
            if (normalized.length >= 32) break;
          }
          if (normalized.length >= 32) break;
        }
      }
      this.opts.uiBridge.sendWidget(mounted.key, normalized.length > 0 ? normalized : null, mounted.placement);
    } catch {
    }
  }
  rerenderAllComponentWidgets() {
    for (const mounted of this.componentWidgets.values()) {
      this.pushComponentWidget(mounted);
    }
  }
  computeOverlayWidth(overlay, overlayOptions) {
    const resolved = typeof overlayOptions === "function" ? overlayOptions() : overlayOptions;
    const rec = resolved && typeof resolved === "object" ? resolved : void 0;
    const spec = rec?.width;
    let w = overlay ? Math.min(this.viewportWidth, 84) : this.viewportWidth;
    if (typeof spec === "number" && Number.isFinite(spec)) {
      w = Math.floor(spec);
    } else if (typeof spec === "string" && spec.endsWith("%")) {
      const pct = Number.parseFloat(spec.slice(0, -1));
      if (Number.isFinite(pct) && pct > 0) w = Math.floor(this.viewportWidth * pct / 100);
    }
    return Math.max(20, Math.min(this.viewportWidth, w));
  }
  openCustomOverlay(factory, options) {
    const viewId = `ext-custom-${randomUUID2().slice(0, 8)}`;
    const overlay = Boolean(options?.overlay);
    return new Promise((resolve2, reject) => {
      let settled = false;
      const mounted = {
        viewId,
        title: "Extension",
        overlay,
        overlayOptions: options?.overlayOptions,
        hidden: false,
        width: this.computeOverlayWidth(overlay, options?.overlayOptions),
        finish: (value) => {
          if (settled) return;
          settled = true;
          if (mounted.pendingTimer) clearTimeout(mounted.pendingTimer);
          mounted.unregisterAction?.();
          this.customOverlays.delete(viewId);
          try {
            mounted.component?.dispose?.();
          } catch {
          }
          this.opts.ui.closeView(viewId, "done");
          resolve2(value);
        }
      };
      const renderNow = () => {
        if (settled || !mounted.component) return;
        mounted.width = this.computeOverlayWidth(mounted.overlay, mounted.overlayOptions);
        let lines = [];
        try {
          const raw = mounted.component.render(mounted.width);
          if (Array.isArray(raw)) lines = raw.slice(0, 256).map(String);
        } catch {
        }
        this.opts.ui.patchView(viewId, {
          lines,
          width: mounted.width,
          overlay: mounted.overlay,
          hidden: mounted.hidden
        });
      };
      const selfHost = this;
      const virtualTui = {
        requestRender: () => {
          if (settled || mounted.pendingTimer) return;
          mounted.pendingTimer = setTimeout(() => {
            mounted.pendingTimer = void 0;
            renderNow();
          }, 16);
          mounted.pendingTimer.unref?.();
        },
        terminal: {
          get columns() {
            return selfHost.viewportWidth;
          },
          get rows() {
            return selfHost.viewportHeight;
          }
        }
      };
      const done = (result) => mounted.finish(result);
      if (this.disposed) {
        mounted.finish(void 0);
        return;
      }
      this.customOverlays.set(viewId, mounted);
      Promise.resolve().then(() => factory(virtualTui, this.theme, makeKeybindingsAdapter(), done)).then((comp) => {
        if (settled || this.disposed) {
          comp?.dispose?.();
          return;
        }
        mounted.component = comp;
        let initialLines = [];
        try {
          const raw = comp.render(mounted.width);
          if (Array.isArray(raw)) initialLines = raw.slice(0, 256).map(String);
        } catch {
        }
        this.opts.ui.openView(
          "ext_custom",
          mounted.title,
          {
            lines: initialLines,
            width: mounted.width,
            overlay: mounted.overlay,
            hidden: mounted.hidden
          },
          viewId
        );
        mounted.unregisterAction = this.opts.bridges.registerActionHandler(viewId, (action) => {
          if (settled) return { ok: false };
          const p = action.payload ?? {};
          if (action.kind === "input" && typeof p.data === "string") {
            try {
              mounted.component?.handleInput?.(p.data);
            } catch {
            }
            if (!settled) renderNow();
            return { ok: true };
          }
          if (action.kind === "mouse") {
            try {
              mounted.component?.handleMouse?.(p);
            } catch {
            }
            if (!settled) renderNow();
            return { ok: true };
          }
          if (action.kind === "resize") {
            if (typeof p.width === "number" && p.width >= 20) {
              this.viewportWidth = Math.floor(p.width);
            }
            if (typeof p.height === "number" && p.height >= 8) {
              this.viewportHeight = Math.floor(p.height);
            }
            if (!settled) renderNow();
            return { ok: true };
          }
          if (action.kind === "close") {
            mounted.finish(void 0);
            return { ok: true };
          }
          return { ok: false };
        });
        options?.onHandle?.({
          hide: () => mounted.finish(void 0),
          setHidden: (h) => {
            mounted.hidden = Boolean(h);
            renderNow();
          },
          isHidden: () => mounted.hidden,
          focus: () => {
          },
          unfocus: () => {
          },
          isFocused: () => !mounted.hidden
        });
      }).catch((err) => {
        if (!settled) {
          settled = true;
          reject(err);
        }
      });
    });
  }
  rerenderAllCustomOverlays() {
    for (const mounted of this.customOverlays.values()) {
      if (!mounted.component) continue;
      mounted.width = this.computeOverlayWidth(mounted.overlay, mounted.overlayOptions);
      try {
        const raw = mounted.component.render(mounted.width);
        const lines = Array.isArray(raw) ? raw.slice(0, 256).map(String) : [];
        this.opts.ui.patchView(mounted.viewId, {
          lines,
          width: mounted.width,
          overlay: mounted.overlay,
          hidden: mounted.hidden
        });
      } catch {
      }
    }
  }
  addAutocompleteProvider(factory) {
    this.autocompleteProvider = factory(this.autocompleteProvider);
    if (this.autocompleteRegistered) return;
    this.autocompleteRegistered = true;
    this.opts.bridges.registerCompletionProvider({
      id: "ext-autocomplete",
      priority: 5,
      query: async (query, signal) => {
        const res = await this.autocompleteProvider.getSuggestions?.([query.lineText], 0, query.cursor, {
          signal
        });
        if (!res || !Array.isArray(res.items) || res.items.length === 0) {
          return {
            draftRev: query.draftRev,
            coordUnit: query.coordUnit,
            replaceStart: query.cursor,
            replaceEnd: query.cursor,
            items: []
          };
        }
        const prefixLen = typeof res.prefix === "string" ? res.prefix.length : query.prefix.length;
        const items = res.items.slice(0, query.limit || 50).map((it) => ({
          value: String(it.value),
          label: String(it.label ?? it.value),
          ...typeof it.description === "string" ? { description: it.description } : {}
        }));
        return {
          draftRev: query.draftRev,
          coordUnit: query.coordUnit,
          replaceStart: Math.max(0, query.cursor - prefixLen),
          replaceEnd: query.cursor,
          items
        };
      }
    });
  }
  setToolsExpanded(expanded) {
    this.toolsExpanded = expanded;
    this.opts.uiBridge.sendStatus("metis:tools-expanded", expanded ? "1" : "0");
  }
  handleRenderAction(name, payload) {
    const p = payload && typeof payload === "object" ? payload : {};
    if (name === "set_viewport") {
      const nextW = typeof p.width === "number" && p.width >= 20 ? Math.floor(p.width) : this.viewportWidth;
      const nextWidgetW = typeof p.widgetWidth === "number" && p.widgetWidth >= 20 ? Math.floor(p.widgetWidth) : nextW;
      const nextH = typeof p.height === "number" && p.height >= 8 ? Math.floor(p.height) : this.viewportHeight;
      const widthChanged = nextW !== this.viewportWidth || nextWidgetW !== this.widgetWidth;
      this.viewportWidth = nextW;
      this.widgetWidth = nextWidgetW;
      this.viewportHeight = nextH;
      if (typeof p.toolsExpanded === "boolean") {
        this.toolsExpanded = p.toolsExpanded;
      }
      if (widthChanged) {
        this.rerenderAllComponentWidgets();
        this.rerenderAllCustomOverlays();
      }
      return { width: this.viewportWidth, widgetWidth: this.widgetWidth, height: this.viewportHeight };
    }
    if (name === "render_entries") {
      const width = typeof p.width === "number" && p.width >= 20 ? Math.floor(p.width) : this.viewportWidth;
      const expanded = typeof p.expanded === "boolean" ? p.expanded : this.toolsExpanded;
      this.viewportWidth = width;
      this.toolsExpanded = expanded;
      const items = Array.isArray(p.items) ? p.items : [];
      const rendered = {};
      for (const item of items.slice(0, 64)) {
        const id = typeof item.id === "string" ? item.id : "";
        if (!id) continue;
        const entryId = typeof item.entryId === "string" ? item.entryId : id;
        const entry = this.opts.getEntryById?.(entryId);
        if (!entry) continue;
        if (entry.type === "message") {
          const msg = entry.message;
          if (msg?.role === "toolResult" && typeof msg.toolName === "string") {
            const toolCallId = typeof msg.toolCallId === "string" ? msg.toolCallId : entryId;
            const lines = this.renderTool({
              toolCallId,
              toolName: msg.toolName,
              result: { content: msg.content, details: msg.details },
              isError: Boolean(msg.isError),
              isPartial: false,
              durationMs: typeof msg.durationMs === "number" ? msg.durationMs : void 0,
              width,
              expanded,
              cacheKey: entryId
            });
            if (lines && lines.length > 0) rendered[id] = lines;
          }
        } else if (entry.type === "custom_message" && typeof entry.customType === "string") {
          const lines = this.renderCustomMessage({
            entryId,
            customType: entry.customType,
            content: entry.content,
            details: entry.details,
            timestamp: typeof entry.timestamp === "string" ? entry.timestamp : void 0,
            width,
            expanded
          });
          if (lines && lines.length > 0) rendered[id] = lines;
        }
      }
      return { rendered, width, expanded };
    }
    return {};
  }
  settleCustomOverlays() {
    for (const ov of [...this.customOverlays.values()]) {
      ov.finish(void 0);
    }
    this.customOverlays.clear();
  }
  dispose(reason = "dispose") {
    this.disposed = true;
    this.unregisterRenderAction?.();
    this.unregisterRenderAction = void 0;
    this.unregisterLifecycleBridge?.();
    this.unregisterLifecycleBridge = void 0;
    for (const w of this.componentWidgets.values()) {
      if (w.pendingTimer) clearTimeout(w.pendingTimer);
      try {
        w.component.dispose?.();
      } catch {
      }
    }
    this.componentWidgets.clear();
    this.settleCustomOverlays();
    this.renderCache.clear();
    void reason;
  }
};

// src/tui-host/stream-helpers.ts
var DEFAULT_MAX_TOOL_PREVIEW_CHARS = 4096;
var DEFAULT_MAX_TOOL_ARGS_SUMMARY_CHARS = 160;
var TOOL_ARG_SUMMARY_KEYS = [
  "command",
  "path",
  "file_path",
  "filePath",
  "pattern",
  "query",
  "url",
  "target",
  "action",
  "task",
  "name",
  "prompt"
];
function boundSingleLine(raw, maxChars) {
  const collapsed = raw.replace(/\s+/g, " ").trim();
  if (!collapsed) return void 0;
  return collapsed.length > maxChars ? `${collapsed.slice(0, Math.max(1, maxChars - 1))}\u2026` : collapsed;
}
function summarizeToolArgs(args, maxChars = DEFAULT_MAX_TOOL_ARGS_SUMMARY_CHARS) {
  if (typeof args === "string") return boundSingleLine(args, maxChars);
  if (!args || typeof args !== "object" || Array.isArray(args)) return void 0;
  const rec = args;
  for (const key of TOOL_ARG_SUMMARY_KEYS) {
    const val = rec[key];
    if (typeof val === "string") {
      const summary = boundSingleLine(val, maxChars);
      if (summary) return summary;
    }
  }
  try {
    const serialized = JSON.stringify(rec);
    if (!serialized || serialized === "{}") return void 0;
    return boundSingleLine(serialized, maxChars);
  } catch {
    return void 0;
  }
}
function formatReadRangeSuffix(offset, limit) {
  const start = typeof offset === "number" && Number.isFinite(offset) && offset > 0 ? Math.floor(offset) : void 0;
  const count = typeof limit === "number" && Number.isFinite(limit) && limit > 0 ? Math.floor(limit) : void 0;
  if (start !== void 0 && count !== void 0) return `:${start}-${start + count - 1}`;
  if (start !== void 0) return `:${start}`;
  if (count !== void 0) return `:1-${count}`;
  return "";
}
function summarizeToolArgsFor(toolName, args, maxChars = DEFAULT_MAX_TOOL_ARGS_SUMMARY_CHARS) {
  if (!args || typeof args !== "object" || Array.isArray(args)) {
    return summarizeToolArgs(args, maxChars);
  }
  const rec = args;
  const lower = toolName.trim().toLowerCase();
  if (lower === "codemode") {
    return void 0;
  }
  if (lower === "read") {
    const p = typeof rec.path === "string" ? rec.path : typeof rec.file_path === "string" ? rec.file_path : "";
    if (p) {
      const suffix = formatReadRangeSuffix(rec.offset, rec.limit);
      return boundSingleLine(`${p}${suffix}`, maxChars);
    }
  }
  if (lower === "bash" || lower === "powershell" || lower === "exec_command" || lower === "exec-command") {
    const rawCmd = typeof rec.command === "string" ? rec.command : typeof rec.cmd === "string" ? rec.cmd : "";
    const cmd = rawCmd.replace(/\r\n?/g, "\n").trim();
    if (cmd) {
      const cap = Math.max(maxChars, 600);
      return cmd.length > cap ? `${cmd.slice(0, cap - 1)}\u2026` : cmd;
    }
  }
  if (lower === "write_stdin") {
    const sid = rec.session_id ?? rec.sessionId;
    const chars = typeof rec.chars === "string" ? rec.chars : "";
    if (sid !== void 0) {
      return chars.length > 0 ? `#${sid} (input)` : `#${sid}`;
    }
  }
  if (lower.startsWith("subagents_") || lower.startsWith("pi_")) {
    const canonical = lower.replace(/^pi_/, "subagents_");
    const direct = typeof rec.name === "string" ? rec.name : typeof rec.agent_id === "string" ? rec.agent_id : typeof rec.run_id === "string" ? rec.run_id : canonical === "subagents_list_agents" && typeof rec.query === "string" ? rec.query : Array.isArray(rec.agent_ids) ? rec.agent_ids.map(String).join(", ") : Array.isArray(rec.run_ids) ? `${rec.run_ids.length} run(s)` : "";
    if (direct) return boundSingleLine(direct, maxChars);
    return void 0;
  }
  if (lower === "grep" || lower === "ffgrep") {
    const pat = typeof rec.pattern === "string" ? rec.pattern : "";
    const p = typeof rec.path === "string" ? rec.path : "";
    if (pat && p) return boundSingleLine(`${JSON.stringify(pat)} in ${p}`, maxChars);
    if (pat) return boundSingleLine(JSON.stringify(pat), maxChars);
  }
  if (lower === "neural_search" || lower === "neural-search") {
    const action = typeof rec.action === "string" ? rec.action.trim() : "";
    const params = rec.params && typeof rec.params === "object" ? rec.params : rec;
    const pat = typeof params.pattern === "string" ? params.pattern : typeof params.query === "string" ? params.query : Array.isArray(params.patterns) ? params.patterns.filter((x) => typeof x === "string").join(", ") : "";
    const p = typeof params.path === "string" ? params.path : "";
    const parts = [action, pat ? JSON.stringify(pat) : "", p ? `in ${p}` : ""].filter(Boolean);
    if (parts.length > 0) return boundSingleLine(parts.join(" "), maxChars);
  }
  if (lower === "tool_search" || lower === "tool-search") {
    const action = typeof rec.action === "string" ? rec.action.trim() : "";
    const target = typeof rec.query === "string" ? JSON.stringify(rec.query) : typeof rec.name === "string" ? rec.name : "";
    const ns = typeof rec.namespace === "string" ? `namespace=${rec.namespace}` : "";
    const parts = [action, target, ns].filter(Boolean);
    if (parts.length > 0) return boundSingleLine(parts.join(" "), maxChars);
  }
  if (lower === "web_access" || lower === "web-access" || lower === "web_search" || lower === "fetch_content" || lower === "get_search_content" || lower === "source_check") {
    const action = typeof rec.action === "string" ? rec.action.trim() : "";
    const params = rec.params && typeof rec.params === "object" ? rec.params : rec;
    const detail = Array.isArray(params.queries) && params.queries.length > 0 ? params.queries.filter((x) => typeof x === "string").join(", ") : typeof params.query === "string" ? params.query : Array.isArray(params.urls) && params.urls.length > 0 ? params.urls.filter((x) => typeof x === "string").join(", ") : typeof params.url === "string" ? params.url : typeof params.claim === "string" ? params.claim : typeof params.responseId === "string" ? params.responseId : "";
    const parts = [action, detail].filter(Boolean);
    if (parts.length > 0) return boundSingleLine(parts.join(" "), maxChars);
  }
  if (lower === "session_recall" || lower === "session-recall" || lower === "session_search" || lower === "session_query") {
    const action = typeof rec.action === "string" ? rec.action.trim() : "";
    const params = rec.params && typeof rec.params === "object" ? rec.params : rec;
    const detail = typeof params.query === "string" ? params.query : typeof params.question === "string" ? params.question : typeof params.sessionPath === "string" ? params.sessionPath : "";
    const parts = [action, detail].filter(Boolean);
    if (parts.length > 0) return boundSingleLine(parts.join(" "), maxChars);
  }
  return summarizeToolArgs(args, maxChars);
}
function formatMetisWriteDiff(raw) {
  if (!raw || typeof raw !== "object") return void 0;
  const rows = raw.rows;
  if (!Array.isArray(rows) || rows.length === 0) return void 0;
  const isAddedFile = raw.kind === "add" || raw.kind === "added";
  const hunks = [];
  let hunkLines = [];
  let hunkOldStart = 0;
  let hunkNewStart = 0;
  let hunkOldCount = 0;
  let hunkNewCount = 0;
  let prevOld = 0;
  let prevNew = 0;
  const flushHunk = () => {
    if (hunkLines.length === 0) return;
    const os3 = isAddedFile && hunkOldCount === 0 ? 0 : Math.max(1, hunkOldStart || 1);
    const ns = hunkNewCount === 0 ? 0 : Math.max(1, hunkNewStart || 1);
    hunks.push(`@@ -${os3},${hunkOldCount} +${ns},${hunkNewCount} @@
${hunkLines.join("\n")}`);
    hunkLines = [];
    hunkOldStart = 0;
    hunkNewStart = 0;
    hunkOldCount = 0;
    hunkNewCount = 0;
  };
  for (const entry of rows) {
    if (!entry || typeof entry !== "object") continue;
    const rec = entry;
    if (rec.kind === "separator") {
      flushHunk();
      continue;
    }
    if (rec.kind !== "add" && rec.kind !== "remove" && rec.kind !== "context") continue;
    const content = typeof rec.content === "string" ? rec.content : "";
    const oldNum = typeof rec.oldNumber === "number" ? rec.oldNumber : rec.kind !== "add" && typeof rec.lineNumber === "number" ? rec.lineNumber : void 0;
    const newNum = typeof rec.newNumber === "number" ? rec.newNumber : rec.kind !== "remove" && typeof rec.lineNumber === "number" ? rec.lineNumber : void 0;
    if (hunkLines.length > 0 && (oldNum !== void 0 && prevOld > 0 && oldNum > prevOld + 1 || newNum !== void 0 && prevNew > 0 && newNum > prevNew + 1)) {
      flushHunk();
    }
    if (hunkLines.length === 0) {
      hunkOldStart = oldNum ?? (isAddedFile ? 0 : 1);
      hunkNewStart = newNum ?? 1;
    }
    if (rec.kind === "add") {
      hunkNewCount += 1;
      if (newNum !== void 0) prevNew = newNum;
      hunkLines.push(`+${content}`);
    } else if (rec.kind === "remove") {
      hunkOldCount += 1;
      if (oldNum !== void 0) prevOld = oldNum;
      hunkLines.push(`-${content}`);
    } else {
      hunkOldCount += 1;
      hunkNewCount += 1;
      if (oldNum !== void 0) prevOld = oldNum;
      if (newNum !== void 0) prevNew = newNum;
      hunkLines.push(` ${content}`);
    }
  }
  flushHunk();
  return hunks.length > 0 ? hunks.join("\n") : void 0;
}
function extractBoundedToolDiff(value, maxChars = 65536) {
  if (!value || typeof value !== "object") return void 0;
  const details = value.details;
  if (!details || typeof details !== "object") return void 0;
  const d = details;
  const diff = typeof d.diff === "string" && d.diff.trim() ? d.diff : formatMetisWriteDiff(d.metisWriteDiff);
  if (!diff) return void 0;
  return diff.length > maxChars ? diff.slice(0, maxChars) : diff;
}
function extractToolLivePreview(toolName, args, maxChars = 16384) {
  if (!args || typeof args !== "object" || Array.isArray(args)) return void 0;
  const rec = args;
  const lower = toolName.trim().toLowerCase();
  if (lower === "write" && typeof rec.content === "string" && rec.content.length > 0) {
    return rec.content.length > maxChars ? rec.content.slice(rec.content.length - maxChars) : rec.content;
  }
  if (lower === "codemode" && typeof rec.code === "string" && rec.code.length > 0) {
    return rec.code.length > maxChars ? rec.code.slice(0, maxChars) : rec.code;
  }
  return void 0;
}
function summarizeBoundedPreview(value, explicitPreview, explicitBytes, maxChars = DEFAULT_MAX_TOOL_PREVIEW_CHARS) {
  if (explicitPreview !== void 0) {
    const truncated = explicitPreview.length > maxChars;
    const previewText = truncated ? explicitPreview.slice(0, maxChars) : explicitPreview;
    return {
      previewText,
      truncated,
      totalBytes: explicitBytes ?? Buffer.byteLength(explicitPreview, "utf8")
    };
  }
  if (typeof value === "string") {
    const totalBytes = explicitBytes ?? Buffer.byteLength(value, "utf8");
    const truncated = value.length > maxChars;
    return {
      previewText: truncated ? value.slice(0, maxChars) : value,
      truncated,
      totalBytes
    };
  }
  if (value && typeof value === "object" && "content" in value && Array.isArray(value.content)) {
    const blocks = value.content;
    let out = "";
    let totalBytes = 0;
    let truncated = false;
    for (const block of blocks) {
      if (!block || typeof block !== "object") continue;
      const text = block.text;
      if (typeof text !== "string") continue;
      totalBytes += Buffer.byteLength(text, "utf8");
      if (out.length < maxChars) {
        const room = maxChars - out.length;
        if (text.length > room) {
          out += text.slice(0, room);
          truncated = true;
        } else {
          out += text;
        }
      } else {
        truncated = true;
      }
    }
    return { previewText: out, truncated, totalBytes: explicitBytes ?? totalBytes };
  }
  return { previewText: "", truncated: false, totalBytes: explicitBytes ?? 0 };
}
var DEFAULT_MAX_TOOL_INLINE_IMAGE_BYTES = 192 * 1024;
function extractBoundedToolImages(value, maxTotalBase64Bytes = DEFAULT_MAX_TOOL_INLINE_IMAGE_BYTES) {
  if (!value || typeof value !== "object" || !("content" in value) || !Array.isArray(value.content)) {
    return { images: [], truncated: false, totalBase64Bytes: 0 };
  }
  const images = [];
  let usedBytes = 0;
  let totalBase64Bytes = 0;
  let truncated = false;
  for (const block of value.content) {
    if (!block || typeof block !== "object") continue;
    const rec = block;
    if (rec.type !== "image") continue;
    const mimeType = typeof rec.mimeType === "string" && rec.mimeType ? rec.mimeType : typeof rec.mime_type === "string" && rec.mime_type ? rec.mime_type : "image/png";
    const pathStr = typeof rec.path === "string" && rec.path ? rec.path : void 0;
    const dataStr = typeof rec.data === "string" && rec.data ? rec.data : void 0;
    if (dataStr) totalBase64Bytes += dataStr.length;
    if (dataStr && usedBytes + dataStr.length <= maxTotalBase64Bytes) {
      usedBytes += dataStr.length;
      images.push({ mimeType, data: dataStr, ...pathStr ? { path: pathStr } : {} });
    } else {
      if (dataStr) truncated = true;
      images.push({ mimeType, ...pathStr ? { path: pathStr } : {} });
    }
  }
  return { images, truncated, totalBase64Bytes };
}
var DeltaOffsetTracker = class {
  offsets = /* @__PURE__ */ new Map();
  advance(liveId, partId, delta) {
    const key = `${liveId}:${partId}`;
    const offset = this.offsets.get(key) ?? 0;
    const utf8Bytes = Buffer.byteLength(delta, "utf8");
    this.offsets.set(key, offset + utf8Bytes);
    return { offset, utf8Bytes };
  }
  nextOffset(liveId, partId, delta) {
    return this.advance(liveId, partId, delta).offset;
  }
  clear() {
    this.offsets.clear();
  }
};

// src/tui-host/host-server.ts
import { randomUUID as randomUUID4 } from "node:crypto";
import path3 from "node:path";

// src/tui-host/protocol-types.ts
var PROTOCOL_MAJOR = 1;
var PROTOCOL_MINOR = 0;
var DEFAULT_MAX_JSON_LINE_BYTES = 1024 * 1024;
var DEFAULT_MAX_BINARY_FRAME_BYTES = 16 * 1024 * 1024;
var DEFAULT_MAX_PAGE_ITEMS = 64;
var DEFAULT_MAX_PAGE_BYTES = 128 * 1024;
var DEFAULT_MAX_CONCURRENT_PAGES = 2;
var DEFAULT_CONTROL_CREDIT_BYTES = 256 * 1024;
var DEFAULT_DATA_CREDIT_BYTES = 512 * 1024;
var BINARY_FRAME_SENTINEL = 0;
var BINARY_HEADER_BYTES = 5;
var KNOWN_LANES = ["control", "data"];
var KNOWN_BOOT_DECISION_KINDS = [
  "trust",
  "resume",
  "missing_cwd",
  "cross_project_session"
];
var KNOWN_HISTORY_VIEW_KINDS = ["chat", "branch", "tree", "model_projection"];
var KNOWN_DURABILITIES = ["memory", "written", "synced"];
var KNOWN_COORD_UNITS = ["utf8_byte", "utf16_code_unit"];
var KNOWN_DECISION_KINDS = [
  "permission",
  "select",
  "confirm",
  "input",
  "editor",
  "form",
  "questionnaire"
];
var KNOWN_BLOCKED_KINDS = ["permission", "question", "login", "input"];
var KNOWN_NATIVE_VIEW_KINDS = ["btw", "agents", "goal", "bg_shell", "mcp", "custom_providers", "usage", "context_view"];
var KNOWN_INVALIDATION_REASONS = [
  "compaction",
  "context_edit",
  "branch_switch",
  "reload",
  "file_rewrite"
];
var KNOWN_RESET_REASONS = ["slow_consumer"];
var BINARY_BLOB_KIND = {
  IMAGE: 1,
  BLOCK_DELTA: 4
};
var BINARY_BLOCK_DELTA_CAPABILITY = "binary_block_delta";
function defaultWireLimits() {
  return {
    maxJsonLineBytes: DEFAULT_MAX_JSON_LINE_BYTES,
    maxBinaryFrameBytes: DEFAULT_MAX_BINARY_FRAME_BYTES,
    maxPageItems: DEFAULT_MAX_PAGE_ITEMS,
    maxPageBytes: DEFAULT_MAX_PAGE_BYTES,
    maxConcurrentPages: DEFAULT_MAX_CONCURRENT_PAGES,
    controlCreditBytes: DEFAULT_CONTROL_CREDIT_BYTES,
    dataCreditBytes: DEFAULT_DATA_CREDIT_BYTES
  };
}
var KNOWN_MESSAGE_TYPES = [
  "hello",
  "negotiated",
  "boot.decision",
  "boot.reply",
  "host.ready",
  "host.shutdown",
  "history.open",
  "history.before",
  "history.after",
  "history.page",
  "body.part",
  "body.part.result",
  "tree.children",
  "tree.children.result",
  "session.list",
  "session.rename",
  "session.delete",
  "session.new",
  "session.switch",
  "session.fork",
  "session.clone",
  "session.navigate_tree",
  "session.set_label",
  "session.import_jsonl",
  "session.export_html",
  "session.export_jsonl",
  "session.set_name",
  "session.reload",
  "session.stats",
  "session.context_usage",
  "session.cache_waste",
  "session.replaced",
  "turn.prompt",
  "turn.ack",
  "turn.steer",
  "turn.follow_up",
  "turn.clear_queue",
  "turn.abort",
  "turn.compact",
  "turn.abort_compaction",
  "turn.abort_retry",
  "bash",
  "abort_bash",
  "op.cancel",
  "models.list",
  "models.refresh",
  "model.set",
  "model.cycle",
  "thinking.set",
  "thinking.cycle",
  "scoped_models.get",
  "scoped_models.set",
  "auth.list_providers",
  "auth.list_credentials",
  "auth.login_begin",
  "auth.login_reply",
  "auth.login_cancel",
  "auth.logout",
  "settings.get",
  "settings.update",
  "trust.get",
  "trust.set",
  "completion.query",
  "completion.result",
  "shortcuts.list",
  "shortcut.invoke",
  "editor.read_text",
  "editor.read_text.reply",
  "editor.set_text",
  "decision.open",
  "decision.reply",
  "decision.dismiss",
  "view.open",
  "view.state_patch",
  "view.close",
  "action",
  "notify",
  "status",
  "widget",
  "working",
  "title",
  "run.started",
  "block.delta",
  "tool.started",
  "tool.preview",
  "tool.finished",
  "entry.link",
  "queue_update",
  "cache_notice",
  "view.invalidated",
  "run.settled",
  "credit",
  "ack",
  "reset_required",
  "response"
];
function isWireEnvelope(value) {
  if (typeof value !== "object" || value === null || Array.isArray(value)) return false;
  const candidate = value;
  return typeof candidate["v"] === "number" && Number.isInteger(candidate["v"]) && typeof candidate["lane"] === "string" && typeof candidate["type"] === "string" && (candidate["seq"] === void 0 || typeof candidate["seq"] === "number") && (candidate["id"] === void 0 || typeof candidate["id"] === "string");
}
var PROTOCOL_SCHEMA_MANIFEST = {
  major: PROTOCOL_MAJOR,
  minor: PROTOCOL_MINOR,
  binaryFrameSentinel: BINARY_FRAME_SENTINEL,
  binaryHeaderBytes: BINARY_HEADER_BYTES,
  defaultMaxJsonLineBytes: DEFAULT_MAX_JSON_LINE_BYTES,
  defaultMaxBinaryFrameBytes: DEFAULT_MAX_BINARY_FRAME_BYTES,
  defaultMaxPageItems: DEFAULT_MAX_PAGE_ITEMS,
  defaultMaxPageBytes: DEFAULT_MAX_PAGE_BYTES,
  messageTypes: [...KNOWN_MESSAGE_TYPES],
  lanes: [...KNOWN_LANES],
  bootDecisionKinds: [...KNOWN_BOOT_DECISION_KINDS],
  historyViewKinds: [...KNOWN_HISTORY_VIEW_KINDS],
  durabilities: [...KNOWN_DURABILITIES],
  coordUnits: [...KNOWN_COORD_UNITS],
  decisionKinds: [...KNOWN_DECISION_KINDS],
  blockedKinds: [...KNOWN_BLOCKED_KINDS],
  nativeViewKinds: [...KNOWN_NATIVE_VIEW_KINDS],
  invalidationReasons: [...KNOWN_INVALIDATION_REASONS],
  resetReasons: [...KNOWN_RESET_REASONS]
};

// src/tui-host/history-view.ts
var DEFAULT_MAX_WALK_STEPS = 2048;
var DEFAULT_MAX_INLINE_ENTRY_BYTES = 64 * 1024;
var DEFAULT_MAX_PREVIEW_CHARS = 2048;
var DEFAULT_MAX_TREE_PREVIEW_CHARS = 160;
function encodeCursor(cursor) {
  return Buffer.from(JSON.stringify(cursor), "utf8").toString("base64url");
}
function decodeCursor(token) {
  try {
    const raw = JSON.parse(Buffer.from(token, "base64url").toString("utf8"));
    if (typeof raw.s !== "string" || typeof raw.g !== "number" || typeof raw.e !== "number" || typeof raw.p !== "number" || typeof raw.v !== "string" || raw.l !== null && typeof raw.l !== "string" || typeof raw.anchorId !== "string" || typeof raw.idx !== "number") {
      return void 0;
    }
    return raw;
  } catch {
    return void 0;
  }
}
function selectCompactionAwareBranch(branch) {
  let compactionIdx = -1;
  for (let i = branch.length - 1; i >= 0; i--) {
    if (branch[i].type === "compaction") {
      compactionIdx = i;
      break;
    }
  }
  if (compactionIdx < 0) return [...branch];
  const compaction = branch[compactionIdx];
  const out = [compaction];
  let firstKeptIdx = -1;
  for (let i = compactionIdx - 1; i >= 0; i--) {
    if (branch[i].id === compaction.firstKeptEntryId) {
      firstKeptIdx = i;
      break;
    }
  }
  if (firstKeptIdx >= 0) {
    for (let i = firstKeptIdx; i < compactionIdx; i++) {
      const entry = branch[i];
      if (!(entry.type === "message" && entry.message?.role === "system")) {
        out.push(entry);
      }
    }
  }
  for (let i = compactionIdx + 1; i < branch.length; i++) {
    out.push(branch[i]);
  }
  return out;
}
function isChatVisibleMetadata(meta, index, isVisibleCustomType) {
  switch (meta.type) {
    case "message":
      return meta.message?.role !== "system";
    case "compaction":
      return index === 0;
    case "branch_summary":
      return true;
    case "custom_message":
      return meta.display !== false;
    case "custom":
      return meta.customType !== void 0 && isVisibleCustomType(meta.customType);
    default:
      return false;
  }
}
function jsonStringUtf8Bytes(text) {
  const len = text.length;
  let i = 0;
  while (i < len) {
    const c = text.charCodeAt(i);
    if (c < 32 || c > 127 || c === 34 || c === 92) break;
    i++;
  }
  if (i === len) return len + 2;
  let bytes = i + 2;
  for (; i < len; i++) {
    const c = text.charCodeAt(i);
    if (c >= 32 && c <= 127 && c !== 34 && c !== 92) {
      bytes += 1;
    } else if (c < 32) {
      bytes += c === 8 || c === 9 || c === 10 || c === 12 || c === 13 ? 2 : 6;
    } else if (c === 34 || c === 92) {
      bytes += 2;
    } else if (c <= 2047) {
      bytes += 2;
    } else if (c >= 55296 && c <= 56319) {
      if (i + 1 < len) {
        const next = text.charCodeAt(i + 1);
        if (next >= 56320 && next <= 57343) {
          bytes += 4;
          i++;
          continue;
        }
      }
      bytes += 3;
    } else {
      bytes += 3;
    }
  }
  return bytes;
}
function estimateJsonUtf8Bytes(value, depth = 0) {
  if (value === null || value === void 0) return 4;
  const t = typeof value;
  if (t === "string") return jsonStringUtf8Bytes(value);
  if (t === "boolean") return value ? 4 : 5;
  if (t === "number") return Number.isFinite(value) ? String(value).length : 4;
  if (t !== "object") return 4;
  if (depth > 48 || typeof value.toJSON === "function") {
    return Buffer.byteLength(JSON.stringify(value) ?? "null", "utf8");
  }
  if (Array.isArray(value)) {
    let total2 = 2;
    for (let i = 0; i < value.length; i++) {
      if (i > 0) total2 += 1;
      const item = value[i];
      if (item === void 0 || typeof item === "function" || typeof item === "symbol") {
        total2 += 4;
      } else {
        total2 += estimateJsonUtf8Bytes(item, depth + 1);
      }
    }
    return total2;
  }
  const rec = value;
  let total = 2;
  let count = 0;
  for (const key of Object.keys(rec)) {
    const item = rec[key];
    if (item === void 0 || typeof item === "function" || typeof item === "symbol") continue;
    if (count > 0) total += 1;
    total += jsonStringUtf8Bytes(key) + 1 + estimateJsonUtf8Bytes(item, depth + 1);
    count++;
  }
  return total;
}
function estimateUtf8Bytes(value) {
  return Buffer.byteLength(JSON.stringify(value), "utf8");
}
function trimIncompleteUtf8Tail(buf, rawEof) {
  if (rawEof || buf.length === 0) return buf;
  let i = buf.length - 1;
  let cont = 0;
  while (i >= 0 && (buf[i] & 192) === 128 && cont < 3) {
    i--;
    cont++;
  }
  if (i < 0) return buf;
  const lead = buf[i];
  let expectedLen = 1;
  if ((lead & 128) === 0) expectedLen = 1;
  else if ((lead & 224) === 192) expectedLen = 2;
  else if ((lead & 240) === 224) expectedLen = 3;
  else if ((lead & 248) === 240) expectedLen = 4;
  else return i > 0 ? buf.subarray(0, i) : buf;
  if (buf.length - i < expectedLen) {
    return i > 0 ? buf.subarray(0, i) : buf;
  }
  return buf;
}
function extractEntryPreview(entry, maxChars) {
  if (!entry || typeof entry !== "object") return { truncated: false };
  const record = entry;
  let rawText = "";
  let toolCallId;
  let parentToolCallId;
  let groupKey;
  if (record.type === "message" && record.message && typeof record.message === "object") {
    const msg = record.message;
    if (typeof msg.toolCallId === "string") toolCallId = msg.toolCallId;
    if (typeof msg.parentToolCallId === "string") parentToolCallId = msg.parentToolCallId;
    if (toolCallId) groupKey = parentToolCallId ?? toolCallId;
    if (msg.role === "bashExecution") {
      const cmd = typeof msg.command === "string" ? msg.command : "";
      const out = typeof msg.output === "string" ? msg.output : "";
      rawText = cmd ? out ? `$ ${cmd}
${out}` : `$ ${cmd}` : out;
    } else {
      const content = msg.content;
      if (typeof content === "string") {
        rawText = content;
      } else if (Array.isArray(content)) {
        const parts = [];
        for (const block of content) {
          if (!block || typeof block !== "object") continue;
          const b = block;
          if (b.type === "text" && typeof b.text === "string") parts.push(b.text);
          else if (b.type === "thinking" && typeof b.thinking === "string") parts.push(b.thinking);
          else if (b.type === "toolCall") {
            if (!toolCallId && typeof b.id === "string") {
              toolCallId = b.id;
              groupKey ??= b.id;
            }
            parts.push(`[tool:${String(b.name ?? "unknown")}]`);
          }
        }
        rawText = parts.join("\n");
      }
    }
  } else if (record.type === "compaction" || record.type === "branch_summary") {
    if (typeof record.summary === "string") rawText = record.summary;
  } else if (record.type === "custom_message") {
    if (typeof record.content === "string") {
      rawText = record.content;
    } else if (Array.isArray(record.content)) {
      const parts = [];
      for (const block of record.content) {
        if (block && typeof block === "object" && typeof block.text === "string") {
          parts.push(block.text);
        }
      }
      rawText = parts.join("\n");
    }
  }
  if (rawText.length > maxChars) {
    return {
      previewText: rawText.slice(0, maxChars),
      ...toolCallId ? { toolCallId } : {},
      ...parentToolCallId ? { parentToolCallId } : {},
      ...groupKey ? { groupKey } : {},
      truncated: true
    };
  }
  return {
    ...rawText.length > 0 ? { previewText: rawText } : {},
    ...toolCallId ? { toolCallId } : {},
    ...parentToolCallId ? { parentToolCallId } : {},
    ...groupKey ? { groupKey } : {},
    truncated: false
  };
}
function extractTreePreview(entry, maxChars) {
  if (!entry || typeof entry !== "object") return void 0;
  const record = entry;
  let rawText = "";
  if (record.type === "message" && record.message && typeof record.message === "object") {
    const msg = record.message;
    if (Array.isArray(msg.content)) {
      const texts = [];
      const tools = [];
      const thinking = [];
      for (const block of msg.content) {
        if (!block || typeof block !== "object") continue;
        const b = block;
        if (b.type === "text" && typeof b.text === "string" && b.text.trim()) texts.push(b.text);
        else if (b.type === "toolCall") tools.push(`[tool:${String(b.name ?? "unknown")}]`);
        else if (b.type === "thinking" && typeof b.thinking === "string" && b.thinking.trim()) {
          thinking.push(b.thinking);
        }
      }
      const errMsg = typeof msg.errorMessage === "string" && msg.errorMessage.trim() ? msg.errorMessage : "";
      rawText = texts.length > 0 ? texts.join(" ") : tools.length > 0 ? tools.join(" ") : errMsg || thinking.join(" ");
    } else {
      rawText = extractEntryPreview(entry, maxChars + 1).previewText ?? "";
    }
  } else {
    rawText = extractEntryPreview(entry, maxChars + 1).previewText ?? "";
  }
  const compact = rawText.replace(/\s+/g, " ").trim();
  if (!compact) return void 0;
  return compact.length > maxChars ? `${compact.slice(0, maxChars)}\u2026` : compact;
}
function extractBodyText(entry, blockId) {
  if (!entry || typeof entry !== "object") return "";
  const record = entry;
  if (blockId && record.type === "message" && record.message && typeof record.message === "object") {
    const content = record.message.content;
    if (Array.isArray(content)) {
      const idx = Number(blockId);
      if (Number.isInteger(idx) && idx >= 0 && idx < content.length) {
        const block = content[idx];
        if (block && typeof block.text === "string") return block.text;
        if (block && typeof block.thinking === "string") return block.thinking;
        return JSON.stringify(block);
      }
      for (const block of content) {
        if (block && typeof block === "object" && block.id === blockId) {
          return JSON.stringify(block);
        }
      }
    }
  }
  return JSON.stringify(entry);
}
var HistoryViewService = class {
  source;
  connectionId;
  maxWalkSteps;
  maxInlineEntryBytes;
  maxPreviewChars;
  isVisibleCustomType;
  getHighWaterSeq;
  getActiveRunIds;
  enrichHistoryItem;
  storeGeneration = 1;
  branchViewEpoch = 1;
  projectionRev = 1;
  cachedChatSnapshotKey;
  projectedCache = /* @__PURE__ */ new Map();
  treeIndex;
  constructor(source, options) {
    this.source = source;
    this.connectionId = options.connectionId;
    this.maxWalkSteps = options.maxWalkSteps ?? DEFAULT_MAX_WALK_STEPS;
    this.maxInlineEntryBytes = options.maxInlineEntryBytes ?? DEFAULT_MAX_INLINE_ENTRY_BYTES;
    this.maxPreviewChars = options.maxPreviewChars ?? DEFAULT_MAX_PREVIEW_CHARS;
    this.isVisibleCustomType = options.isVisibleCustomType ?? ((ct) => ct === "metis-pi:interaction-summary:v1" || ct === "metis-turn-summary");
    this.getHighWaterSeq = options.getHighWaterSeq ?? (() => 0);
    this.getActiveRunIds = options.getActiveRunIds ?? (() => []);
    this.enrichHistoryItem = options.enrichHistoryItem;
  }
  setEnrichHistoryItem(fn) {
    this.enrichHistoryItem = fn;
  }
  replaceSessionSource(source) {
    this.source = source;
    this.storeGeneration++;
    this.branchViewEpoch++;
    this.projectionRev++;
    this.projectedCache.clear();
    this.treeIndex = void 0;
    return this.currentSnapshotKey("chat");
  }
  bumpStoreGeneration() {
    this.storeGeneration++;
    this.projectedCache.clear();
    this.treeIndex = void 0;
  }
  bumpBranchViewEpoch() {
    this.branchViewEpoch++;
    this.projectedCache.clear();
  }
  bumpProjectionRev() {
    this.projectionRev++;
  }
  effectiveStoreGeneration() {
    return this.source.getStoreGeneration ? this.source.getStoreGeneration() + this.storeGeneration : this.storeGeneration;
  }
  effectiveBranchViewEpoch() {
    return this.source.getBranchViewEpoch ? this.source.getBranchViewEpoch() + this.branchViewEpoch : this.branchViewEpoch;
  }
  currentSnapshotKey(viewKind = "chat", leafOverride) {
    const sessionId = this.source.getSessionId();
    const storeGeneration = this.effectiveStoreGeneration();
    const branchViewEpoch = this.effectiveBranchViewEpoch();
    const snapshotLeafId = leafOverride !== void 0 ? leafOverride : this.source.getLeafId();
    const cacheable = viewKind === "chat" && leafOverride === void 0;
    const prev = cacheable ? this.cachedChatSnapshotKey : void 0;
    if (prev !== void 0 && prev.sessionId === sessionId && prev.storeGeneration === storeGeneration && prev.branchViewEpoch === branchViewEpoch && prev.snapshotLeafId === snapshotLeafId && prev.projectionRev === this.projectionRev) {
      return prev;
    }
    const key = {
      connectionId: this.connectionId,
      sessionId,
      storeGeneration,
      branchViewEpoch,
      snapshotLeafId,
      viewKind,
      projectionRev: this.projectionRev
    };
    if (cacheable) this.cachedChatSnapshotKey = key;
    return key;
  }
  /** Validates K; pure tail appends keep older frozen snapshotLeafIds valid on the same branch epoch. */
  isSnapshotValid(key) {
    if (key.connectionId !== this.connectionId) return false;
    if (key.sessionId !== this.source.getSessionId()) return false;
    if (key.storeGeneration !== this.effectiveStoreGeneration()) return false;
    if (key.branchViewEpoch !== this.effectiveBranchViewEpoch()) return false;
    if (key.projectionRev !== this.projectionRev) return false;
    if (key.snapshotLeafId !== null && !this.source.getEntryMetadata(key.snapshotLeafId)) return false;
    return true;
  }
  projectedSequence(viewKind, snapshotLeafId) {
    const cacheKey = [
      this.source.getSessionId(),
      this.effectiveStoreGeneration(),
      this.effectiveBranchViewEpoch(),
      viewKind,
      snapshotLeafId ?? ""
    ].join("\0");
    const cached = this.projectedCache.get(cacheKey);
    if (cached) return cached;
    let result;
    if (viewKind === "tree") {
      result = [...this.source.getEntriesMetadata()];
    } else if (viewKind === "branch") {
      result = [...this.source.getBranchMetadata(snapshotLeafId)];
    } else {
      const win = this.source.getActiveWindowBranch?.(snapshotLeafId ?? void 0);
      const branch = win ? win.path : this.source.getBranchMetadata(snapshotLeafId);
      result = selectCompactionAwareBranch(branch);
    }
    if (this.projectedCache.size >= 4) {
      const oldest = this.projectedCache.keys().next().value;
      if (oldest !== void 0) this.projectedCache.delete(oldest);
    }
    this.projectedCache.set(cacheKey, result);
    return result;
  }
  isVisibleInView(meta, index, viewKind) {
    if (viewKind === "branch" || viewKind === "tree") return true;
    if (viewKind === "model_projection") {
      return meta.type === "message" || meta.type === "custom_message" || meta.type === "branch_summary" || meta.type === "compaction" && index === 0;
    }
    return isChatVisibleMetadata(meta, index, this.isVisibleCustomType);
  }
  findToolArgsInSequence(sequence, fromIdx, toolCallId) {
    const lower = Math.max(0, fromIdx - 24);
    for (let i = fromIdx - 1; i >= lower; i--) {
      const candidate = sequence[i];
      if (!candidate || candidate.type !== "message" || candidate.message?.role !== "assistant") continue;
      const raw = this.source.getEntryForScan(candidate.id);
      const content = raw?.message?.content;
      if (!Array.isArray(content)) continue;
      for (const block of content) {
        if (block && typeof block === "object" && block.type === "toolCall" && block.id === toolCallId) {
          return block.arguments ?? {};
        }
      }
    }
    return void 0;
  }
  materializeItem(meta, sequence, seqIdx) {
    const rawBytes = this.source.getRawLineByteLength?.(meta.id);
    if (rawBytes !== void 0 && rawBytes > this.maxInlineEntryBytes) {
      const item2 = {
        entryId: meta.id,
        parentId: meta.parentId,
        entryType: meta.type,
        ...meta.message?.role ? { role: meta.message.role } : {},
        timestamp: meta.timestamp,
        ...meta.customType ? { customType: meta.customType } : {},
        truncated: true,
        oversized: true,
        rawBytes,
        bodyRef: { entryId: meta.id, totalBytes: rawBytes }
      };
      return { item: item2, itemBytes: estimateJsonUtf8Bytes(item2) };
    }
    const fullEntry = this.source.getEntryForScan(meta.id);
    let measuredBytes;
    let fullEntryJsonBytes;
    if (rawBytes !== void 0) {
      measuredBytes = rawBytes;
    } else {
      const est = estimateJsonUtf8Bytes(fullEntry);
      if (Math.abs(est - this.maxInlineEntryBytes) <= 1024) {
        fullEntryJsonBytes = estimateUtf8Bytes(fullEntry);
        measuredBytes = fullEntryJsonBytes;
      } else {
        fullEntryJsonBytes = est;
        measuredBytes = est;
      }
    }
    const preview = extractEntryPreview(fullEntry, this.maxPreviewChars);
    const oversized = measuredBytes > this.maxInlineEntryBytes;
    const includeFullBody = !oversized;
    const itemBase = {
      entryId: meta.id,
      parentId: meta.parentId,
      entryType: meta.type,
      ...meta.message?.role ? { role: meta.message.role } : {},
      timestamp: meta.timestamp,
      ...meta.customType ? { customType: meta.customType } : {},
      ...preview.toolCallId ? { toolCallId: preview.toolCallId } : {},
      ...preview.parentToolCallId ? { parentToolCallId: preview.parentToolCallId } : {},
      ...preview.groupKey ? { groupKey: preview.groupKey } : {},
      ...preview.previewText !== void 0 ? { previewText: preview.previewText } : {},
      truncated: preview.truncated || !includeFullBody,
      oversized,
      rawBytes: measuredBytes,
      ...!includeFullBody || preview.truncated ? { bodyRef: { entryId: meta.id, totalBytes: measuredBytes } } : {}
    };
    const baseBytes = estimateJsonUtf8Bytes(itemBase);
    if (!includeFullBody || fullEntry === void 0) {
      return { item: itemBase, itemBytes: baseBytes };
    }
    const enrichedBody = this.enrichHistoryItem && meta.type !== "compaction" ? this.enrichHistoryItem(
      fullEntry,
      meta.id,
      (tcId) => sequence && seqIdx !== void 0 ? this.findToolArgsInSequence(sequence, seqIdx, tcId) : void 0
    ) : fullEntry;
    const bodyBytes = enrichedBody === fullEntry ? fullEntryJsonBytes ?? estimateJsonUtf8Bytes(fullEntry) : estimateJsonUtf8Bytes(enrichedBody);
    const item = { ...itemBase, body: enrichedBody };
    return { item, itemBytes: baseBytes + 8 + bodyBytes };
  }
  buildPage(snapshot, viewportGeneration, fields = {}) {
    return {
      snapshot,
      items: fields.items ?? [],
      ...fields.olderCursor ? { olderCursor: fields.olderCursor } : {},
      ...fields.newerCursor ? { newerCursor: fields.newerCursor } : {},
      hasMoreOlder: fields.hasMoreOlder ?? false,
      hasMoreNewer: fields.hasMoreNewer ?? false,
      highWaterSeq: this.getHighWaterSeq(),
      activeRunIds: this.getActiveRunIds(),
      skippedHidden: fields.skippedHidden ?? 0,
      budgetExhausted: fields.budgetExhausted ?? false,
      stale: fields.stale ?? false,
      viewportGeneration
    };
  }
  encodePageCursor(snapshot, sequence, idx) {
    if (idx < 0 || idx >= sequence.length) return void 0;
    return encodeCursor({
      s: snapshot.sessionId,
      g: snapshot.storeGeneration,
      e: snapshot.branchViewEpoch,
      p: snapshot.projectionRev,
      v: snapshot.viewKind,
      l: snapshot.snapshotLeafId,
      anchorId: sequence[idx].id,
      idx
    });
  }
  resolveValidatedCursor(req) {
    if (!this.isSnapshotValid(req.snapshot)) return void 0;
    const decoded = decodeCursor(req.cursor);
    if (!decoded || decoded.s !== req.snapshot.sessionId || decoded.g !== req.snapshot.storeGeneration || decoded.e !== req.snapshot.branchViewEpoch || decoded.p !== req.snapshot.projectionRev || decoded.v !== req.snapshot.viewKind || decoded.l !== req.snapshot.snapshotLeafId) {
      return void 0;
    }
    const sequence = this.projectedSequence(req.snapshot.viewKind, req.snapshot.snapshotLeafId);
    if (decoded.idx < 0 || decoded.idx >= sequence.length || sequence[decoded.idx].id !== decoded.anchorId) {
      return void 0;
    }
    return { sequence, idx: decoded.idx };
  }
  readSlice(snapshot, sequence, startIdxInclusive, direction, maxItemsInput, maxBytesInput, viewportGeneration) {
    const maxItems = Math.min(Math.max(1, maxItemsInput || DEFAULT_MAX_PAGE_ITEMS), DEFAULT_MAX_PAGE_ITEMS);
    const maxBytes = Math.min(Math.max(1024, maxBytesInput || DEFAULT_MAX_PAGE_BYTES), DEFAULT_MAX_PAGE_BYTES);
    const items = [];
    let usedBytes = 0;
    let steps = 0;
    let skippedHidden = 0;
    let budgetExhausted = false;
    let cursorIdx = startIdxInclusive;
    let firstIncludedIdx;
    while (cursorIdx >= 0 && cursorIdx < sequence.length && items.length < maxItems) {
      if (steps >= this.maxWalkSteps) {
        budgetExhausted = true;
        break;
      }
      steps++;
      const meta = sequence[cursorIdx];
      if (!this.isVisibleInView(meta, cursorIdx, snapshot.viewKind)) {
        skippedHidden++;
        cursorIdx += direction;
        continue;
      }
      const { item, itemBytes } = this.materializeItem(meta, sequence, cursorIdx);
      if (items.length > 0 && usedBytes + itemBytes > maxBytes) break;
      items.push(item);
      usedBytes += itemBytes;
      firstIncludedIdx ??= cursorIdx;
      cursorIdx += direction;
      if (usedBytes >= maxBytes) break;
    }
    if (direction === -1) items.reverse();
    const edgeIdx = firstIncludedIdx ?? startIdxInclusive;
    const olderIdx = direction === -1 ? cursorIdx : edgeIdx - 1;
    const newerIdx = direction === -1 ? edgeIdx + 1 : cursorIdx;
    const hasMoreOlder = olderIdx >= 0;
    const hasMoreNewer = newerIdx < sequence.length;
    return this.buildPage(snapshot, viewportGeneration, {
      items,
      olderCursor: hasMoreOlder ? this.encodePageCursor(snapshot, sequence, olderIdx) : void 0,
      newerCursor: hasMoreNewer ? this.encodePageCursor(snapshot, sequence, newerIdx) : void 0,
      hasMoreOlder,
      hasMoreNewer,
      skippedHidden,
      budgetExhausted
    });
  }
  open(req) {
    const viewportGeneration = req.viewportGeneration ?? 0;
    const snapshot = this.currentSnapshotKey(req.viewKind);
    const sequence = this.projectedSequence(req.viewKind, snapshot.snapshotLeafId);
    if (sequence.length === 0) return this.buildPage(snapshot, viewportGeneration);
    let startIdx = sequence.length - 1;
    if (req.anchorEntryId) {
      const found = sequence.findIndex((entry) => entry.id === req.anchorEntryId);
      if (found >= 0) startIdx = found;
    }
    return this.readSlice(snapshot, sequence, startIdx, -1, req.maxItems, req.maxBytes, viewportGeneration);
  }
  before(req) {
    const viewportGeneration = req.viewportGeneration ?? 0;
    const resolved = this.resolveValidatedCursor(req);
    if (!resolved) return this.buildPage(req.snapshot, viewportGeneration, { stale: true });
    return this.readSlice(req.snapshot, resolved.sequence, resolved.idx, -1, req.maxItems, req.maxBytes, viewportGeneration);
  }
  after(req) {
    const viewportGeneration = req.viewportGeneration ?? 0;
    const resolved = this.resolveValidatedCursor(req);
    if (!resolved) return this.buildPage(req.snapshot, viewportGeneration, { stale: true });
    return this.readSlice(req.snapshot, resolved.sequence, resolved.idx, 1, req.maxItems, req.maxBytes, viewportGeneration);
  }
  readBodyPart(req) {
    if (!this.isSnapshotValid(req.snapshot)) {
      throw new Error("SnapshotKey is stale; re-open history view before reading body parts");
    }
    const maxBytes = Math.min(Math.max(4, Math.floor(req.maxBytes || DEFAULT_MAX_PAGE_BYTES)), DEFAULT_MAX_PAGE_BYTES);
    const byteOffset = Math.max(0, Math.floor(req.byteOffset));
    const rawBytes = this.source.getRawLineByteLength?.(req.entryId);
    if (!req.blockId && rawBytes !== void 0 && rawBytes > this.maxInlineEntryBytes && this.source.readRawLineSlice) {
      const slice = this.source.readRawLineSlice(req.entryId, byteOffset, maxBytes);
      if (slice) {
        const trimmed2 = trimIncompleteUtf8Tail(slice.bytes, slice.eof);
        const eof2 = byteOffset + trimmed2.length >= slice.totalBytes;
        return {
          entryId: req.entryId,
          byteOffset,
          totalBytes: slice.totalBytes,
          text: trimmed2.toString("utf8"),
          eof: eof2,
          truncated: !eof2
        };
      }
    }
    const entry = this.source.getEntryForScan(req.entryId);
    if (!entry) throw new Error(`Entry not found: ${req.entryId}`);
    const fullBuf = Buffer.from(extractBodyText(entry, req.blockId), "utf8");
    const totalBytes = fullBuf.length;
    const clampedOffset = Math.min(byteOffset, totalBytes);
    const rawEnd = Math.min(totalBytes, clampedOffset + maxBytes);
    const trimmed = trimIncompleteUtf8Tail(fullBuf.subarray(clampedOffset, rawEnd), rawEnd >= totalBytes);
    const text = trimmed.toString("utf8");
    const eof = clampedOffset + trimmed.length >= totalBytes;
    return {
      entryId: req.entryId,
      ...req.blockId !== void 0 ? { blockId: req.blockId } : {},
      byteOffset: clampedOffset,
      totalBytes,
      text,
      eof,
      truncated: !eof
    };
  }
  getTreeChildrenIndex() {
    const sessionId = this.source.getSessionId();
    const storeGeneration = this.effectiveStoreGeneration();
    const branchViewEpoch = this.effectiveBranchViewEpoch();
    const leafId = this.source.getLeafId();
    const idx = this.treeIndex;
    if (idx !== void 0 && idx.sessionId === sessionId && idx.storeGeneration === storeGeneration && idx.branchViewEpoch === branchViewEpoch && idx.leafId === leafId) {
      return idx.childrenByParent;
    }
    const all = this.source.getEntriesMetadata();
    if (idx !== void 0 && idx.sessionId === sessionId && idx.storeGeneration === storeGeneration && idx.indexedCount <= all.length && (idx.indexedCount === 0 || all[0]?.id === idx.firstId && all[idx.indexedCount - 1]?.id === idx.lastId)) {
      if (idx.indexedCount < all.length) {
        appendTreeChildren(idx.childrenByParent, all, idx.indexedCount);
        idx.indexedCount = all.length;
        idx.firstId = all[0]?.id;
        idx.lastId = all[all.length - 1]?.id;
      }
      idx.branchViewEpoch = branchViewEpoch;
      idx.leafId = leafId;
      return idx.childrenByParent;
    }
    const childrenByParent = /* @__PURE__ */ new Map();
    appendTreeChildren(childrenByParent, all, 0);
    this.treeIndex = {
      sessionId,
      storeGeneration,
      branchViewEpoch,
      leafId,
      indexedCount: all.length,
      firstId: all[0]?.id,
      lastId: all[all.length - 1]?.id,
      childrenByParent
    };
    return childrenByParent;
  }
  toTreeChildItem(meta, childrenByParent) {
    let preview;
    const rawBytes = this.source.getRawLineByteLength?.(meta.id);
    if (rawBytes === void 0 || rawBytes <= this.maxInlineEntryBytes) {
      preview = extractTreePreview(this.source.getEntryForScan(meta.id), DEFAULT_MAX_TREE_PREVIEW_CHARS);
    }
    const label = this.source.getLabel?.(meta.id);
    return {
      entryId: meta.id,
      parentId: meta.parentId,
      entryType: meta.type,
      ...meta.message?.role ? { role: meta.message.role } : {},
      timestamp: meta.timestamp,
      ...label ? { label } : {},
      ...preview ? { preview } : {},
      childCount: childrenByParent.get(meta.id)?.length ?? 0
    };
  }
  readTreeWindow(req, childrenByParent) {
    const limit = Math.min(Math.max(1, req.maxItems || DEFAULT_MAX_PAGE_ITEMS), 512);
    const branch = this.projectedSequence("branch", req.snapshot.snapshotLeafId);
    if (branch.length === 0) {
      const roots = (childrenByParent.get(null) ?? []).slice(0, limit);
      return {
        snapshot: req.snapshot,
        items: roots.map((m) => this.toTreeChildItem(m, childrenByParent)),
        hasMore: false,
        windowComplete: true
      };
    }
    const branchIds = new Set(branch.map((m) => m.id));
    const picked = /* @__PURE__ */ new Set();
    const tailBudget = Math.min(branch.length, Math.min(limit, Math.max(1, Math.floor(limit * 0.7))));
    const tailStart = branch.length - tailBudget;
    for (let i = tailStart; i < branch.length; i++) {
      picked.add(branch[i].id);
    }
    for (let i = branch.length - 1; i >= 0 && picked.size < limit; i--) {
      const meta = branch[i];
      const children = childrenByParent.get(meta.id);
      const isBranchPoint = children !== void 0 && children.length > 1;
      if (i < tailStart) {
        if (!isBranchPoint && this.source.getLabel?.(meta.id) === void 0) continue;
        picked.add(meta.id);
      }
      if (isBranchPoint) {
        for (const child of children) {
          if (picked.size >= limit) break;
          if (!branchIds.has(child.id)) picked.add(child.id);
        }
      }
    }
    if (picked.size < limit) picked.add(branch[0].id);
    const ordered = [];
    for (const meta of branch) {
      if (!picked.has(meta.id)) continue;
      ordered.push(meta);
      const children = childrenByParent.get(meta.id);
      if (!children || children.length <= 1) continue;
      for (const child of children) {
        if (!branchIds.has(child.id) && picked.has(child.id)) ordered.push(child);
      }
    }
    return {
      snapshot: req.snapshot,
      items: ordered.map((m) => this.toTreeChildItem(m, childrenByParent)),
      hasMore: false,
      windowComplete: true
    };
  }
  readTreeChildren(req) {
    if (!this.isSnapshotValid(req.snapshot)) {
      throw new Error("SnapshotKey is stale; re-open tree view");
    }
    const childrenByParent = this.getTreeChildrenIndex();
    if (req.window) {
      return this.readTreeWindow(req, childrenByParent);
    }
    const targetParent = req.parentId ?? null;
    const matching = childrenByParent.get(targetParent) ?? [];
    const startOffset = req.cursor ? Math.max(0, Number(req.cursor) || 0) : 0;
    const limit = Math.min(Math.max(1, req.maxItems || DEFAULT_MAX_PAGE_ITEMS), DEFAULT_MAX_PAGE_ITEMS);
    const slice = matching.slice(startOffset, startOffset + limit);
    const items = slice.map((meta) => this.toTreeChildItem(meta, childrenByParent));
    const nextOffset = startOffset + slice.length;
    const hasMore = nextOffset < matching.length;
    return {
      snapshot: req.snapshot,
      items,
      ...hasMore ? { nextCursor: String(nextOffset) } : {},
      hasMore
    };
  }
};
function appendTreeChildren(childrenByParent, entries, fromIndex) {
  for (let i = fromIndex; i < entries.length; i++) {
    const entry = entries[i];
    let list = childrenByParent.get(entry.parentId);
    if (!list) {
      list = [];
      childrenByParent.set(entry.parentId, list);
    }
    list.push(entry);
  }
}

// src/tui-host/metis-bridges/appearance.ts
var APPEARANCE_BRIDGE_ID = "appearance";

// src/tui-host/metis-bridges/bridge-helpers.ts
function registerInMap(map, key, value) {
  map.set(key, value);
  return () => {
    if (map.get(key) === value) map.delete(key);
  };
}
function emptyCompletionResult(query) {
  return {
    draftRev: query.draftRev,
    coordUnit: query.coordUnit,
    replaceStart: query.cursor,
    replaceEnd: query.cursor,
    items: []
  };
}

// src/tui-host/metis-bridges/native-hook.ts
var METIS_BRIDGE_REGISTRY_SYMBOL = /* @__PURE__ */ Symbol.for("metis-pi.native-bridge-registry.v1");
var NATIVE_UI_HOST_ACTIVE_COUNT_SYMBOL = /* @__PURE__ */ Symbol.for("metis-pi.native-ui-host-active-count.v1");
function acquireNativeUiHostLease() {
  const store = globalThis;
  const current = typeof store[NATIVE_UI_HOST_ACTIVE_COUNT_SYMBOL] === "number" ? store[NATIVE_UI_HOST_ACTIVE_COUNT_SYMBOL] : 0;
  store[NATIVE_UI_HOST_ACTIVE_COUNT_SYMBOL] = current + 1;
  let released = false;
  return () => {
    if (released) return;
    released = true;
    const count = typeof store[NATIVE_UI_HOST_ACTIVE_COUNT_SYMBOL] === "number" ? store[NATIVE_UI_HOST_ACTIVE_COUNT_SYMBOL] : 0;
    store[NATIVE_UI_HOST_ACTIVE_COUNT_SYMBOL] = Math.max(0, count - 1);
  };
}

// src/tui-host/metis-bridges/registry.ts
var StaleViewActionError = class extends Error {
  code = "STALE_GENERATION";
  constructor(target, received, expected) {
    super(`Stale action for "${target}": generation ${received} !== active ${expected}`);
    this.name = "StaleViewActionError";
  }
};
var MetisBridgeRegistry = class {
  bridges = /* @__PURE__ */ new Map();
  actionHandlers = /* @__PURE__ */ new Map();
  cancellableOps = /* @__PURE__ */ new Map();
  completionProviders = /* @__PURE__ */ new Map();
  host;
  constructor(options) {
    this.host = {
      ui: options.ui,
      openView: (kind, title, state, viewId) => options.ui.openView(kind, title, state, viewId),
      patchView: (viewId, patch) => options.ui.patchView(viewId, patch),
      closeView: (viewId, reason) => options.ui.closeView(viewId, reason),
      getViewGeneration: (viewId) => options.getViewGeneration(viewId),
      openDecision: (payload, opts) => options.ui.openDecision(payload, opts),
      setStatus: (key, text) => options.ui.setStatus(key, text),
      setWidget: (key, lines, placement) => options.ui.setWidget(key, lines, placement ? { placement } : void 0),
      setWorking: (visible, message, hiddenThinkingLabel) => options.setWorking(visible, message, hiddenThinkingLabel),
      notify: (level, message) => options.ui.notify(message, level),
      emitStreamStarted: (payload) => options.emitStreamStarted(payload),
      emitBlockDelta: (payload) => options.emitBlockDelta(payload),
      emitToolStarted: (payload) => options.emitToolStarted(payload),
      emitToolPreview: (payload) => options.emitToolPreview(payload),
      emitToolFinished: (payload) => options.emitToolFinished(payload),
      emitRunSettled: (payload) => options.emitRunSettled(payload),
      registerActionHandler: (target, handler) => this.registerActionHandler(target, handler),
      registerCancellableOp: (opId, onCancel) => this.registerCancellableOp(opId, onCancel),
      registerCompletionProvider: (provider) => this.registerCompletionProvider(provider),
      getSessionEpoch: () => options.getSessionEpoch()
    };
  }
  register(bridge) {
    const previous = this.bridges.get(bridge.id);
    if (previous && previous !== bridge) {
      void previous.dispose?.("replaced");
    }
    this.bridges.set(bridge.id, bridge);
    bridge.attach(this.host);
    return () => {
      if (this.bridges.get(bridge.id) === bridge) {
        this.bridges.delete(bridge.id);
        void bridge.dispose?.("unregistered");
      }
    };
  }
  get(id) {
    return this.bridges.get(id);
  }
  listBridgeIds() {
    return [...this.bridges.keys()];
  }
  registerActionHandler(target, handler) {
    return registerInMap(this.actionHandlers, target, handler);
  }
  registerCancellableOp(opId, onCancel) {
    return registerInMap(this.cancellableOps, opId, onCancel);
  }
  registerCompletionProvider(provider) {
    return registerInMap(this.completionProviders, provider.id, provider);
  }
  hasCompletionProviders() {
    return this.completionProviders.size > 0;
  }
  get activeCancellableOpIds() {
    return [...this.cancellableOps.keys()];
  }
  async dispatchAction(action, signal) {
    const handler = this.actionHandlers.get(action.target);
    if (!handler) return { handled: false };
    const currentGeneration = this.host.getViewGeneration(action.target);
    if (currentGeneration !== void 0 && action.generation > 0 && action.generation !== currentGeneration) {
      throw new StaleViewActionError(action.target, action.generation, currentGeneration);
    }
    const result = await handler(action, { signal, currentGeneration });
    return { handled: true, result };
  }
  async cancelOp(opId, reason = "cancelled") {
    const handler = this.cancellableOps.get(opId);
    if (!handler) return false;
    this.cancellableOps.delete(opId);
    await handler(reason);
    return true;
  }
  async queryCompletions(query, signal, fallback) {
    const providers = [...this.completionProviders.values()].sort((a, b) => (b.priority ?? 0) - (a.priority ?? 0));
    for (const provider of providers) {
      if (signal.aborted) break;
      const result = await provider.query(query, signal);
      if (signal.aborted) break;
      if (result && result.items.length > 0) return result;
    }
    if (!signal.aborted && fallback) {
      return fallback(query, signal);
    }
    return emptyCompletionResult(query);
  }
  async onSessionTransition(reason) {
    for (const [opId, handler] of [...this.cancellableOps.entries()]) {
      this.cancellableOps.delete(opId);
      try {
        await handler(reason);
      } catch {
      }
    }
    for (const bridge of this.bridges.values()) {
      try {
        await bridge.onSessionTransition?.(reason);
      } catch {
      }
    }
  }
  async dispose(reason) {
    await this.onSessionTransition(reason);
    for (const bridge of [...this.bridges.values()]) {
      try {
        await bridge.dispose?.(reason);
      } catch {
      }
    }
    this.bridges.clear();
    this.actionHandlers.clear();
    this.cancellableOps.clear();
    this.completionProviders.clear();
  }
};

// src/tui-host/native-ui-context.ts
import { randomUUID as randomUUID3 } from "node:crypto";
var NATIVE_UI_CAPABILITIES = ["dialogs", "forms", "actions", "completions", "views"];
var NativeUiUnsupportedError = class extends Error {
  code = "NATIVE_UI_UNSUPPORTED";
  mode = "native-ui";
  method;
  constructor(method, detail) {
    super(
      `Extension UI method "${method}" is not supported in mode "native-ui"` + (detail ? `: ${detail}` : "; use standard dialogs/widgets or run classic pi")
    );
    this.name = "NativeUiUnsupportedError";
    this.method = method;
  }
};
var NativeUiController = class {
  bridge;
  pendingDecisions = /* @__PURE__ */ new Map();
  pendingEditorReads = /* @__PURE__ */ new Map();
  viewGenerations = /* @__PURE__ */ new Map();
  nextViewGeneration = /* @__PURE__ */ new Map();
  workingVisible = true;
  workingMessage;
  hiddenThinkingLabel;
  toolsExpanded = false;
  uiGeneration = 0;
  trackedStatuses = /* @__PURE__ */ new Map();
  trackedWidgets = /* @__PURE__ */ new Map();
  extensionAdapter;
  context;
  constructor(bridge) {
    this.bridge = bridge;
    this.context = this.buildContext();
  }
  get uiBridge() {
    return this.bridge;
  }
  attachExtensionAdapter(adapter) {
    this.extensionAdapter = adapter;
  }
  handleDecisionReply(reply) {
    const pending = this.pendingDecisions.get(reply.requestId);
    if (!pending) return false;
    this.pendingDecisions.delete(reply.requestId);
    if (pending.timer) clearTimeout(pending.timer);
    pending.cleanup?.();
    pending.resolve(reply);
    return true;
  }
  handleEditorReadReply(reply) {
    const pending = this.pendingEditorReads.get(reply.requestId);
    if (!pending) return false;
    this.pendingEditorReads.delete(reply.requestId);
    pending.cleanup?.();
    pending.resolve(reply);
    return true;
  }
  cancelAllPending(reason) {
    const connected = this.bridge.isConnected();
    for (const [requestId, pending] of this.pendingDecisions) {
      if (pending.timer) clearTimeout(pending.timer);
      pending.cleanup?.();
      if (connected) {
        this.bridge.sendDecisionDismiss({ requestId, reason });
      }
      pending.resolve({ requestId, cancelled: true, confirmed: false });
    }
    this.pendingDecisions.clear();
    for (const [requestId, pending] of this.pendingEditorReads) {
      pending.cleanup?.();
      pending.resolve({ requestId, draftRev: 0, text: "", cancelled: true });
    }
    this.pendingEditorReads.clear();
    if (connected) {
      for (const viewId of this.viewGenerations.keys()) {
        this.bridge.sendViewClose(viewId, reason);
      }
    }
    this.viewGenerations.clear();
    this.workingVisible = false;
    this.workingMessage = void 0;
    this.hiddenThinkingLabel = void 0;
  }
  get pendingDecisionCount() {
    return this.pendingDecisions.size;
  }
  getViewGeneration(viewId) {
    return this.viewGenerations.get(viewId);
  }
  attachBridgeRegistry(symbol, registry) {
    Object.defineProperty(this.context, symbol, {
      value: registry,
      configurable: true,
      enumerable: true,
      writable: false
    });
  }
  markTransitionStart() {
    return ++this.uiGeneration;
  }
  clearTrackedUiBefore(gen) {
    const connected = this.bridge.isConnected();
    for (const [key, entry] of this.trackedStatuses) {
      if (entry.gen >= gen) continue;
      this.trackedStatuses.delete(key);
      if (connected) this.bridge.sendStatus(key, null);
    }
    for (const [key, entry] of this.trackedWidgets) {
      if (entry.gen >= gen) continue;
      this.trackedWidgets.delete(key);
      if (connected) this.bridge.sendWidget(key, null, entry.placement);
    }
  }
  replayTrackedUiSince(gen) {
    const connected = this.bridge.isConnected();
    for (const [key, entry] of this.trackedStatuses) {
      if (entry.gen < gen) {
        this.trackedStatuses.delete(key);
      } else if (connected) {
        this.bridge.sendStatus(key, entry.text);
      }
    }
    for (const [key, entry] of this.trackedWidgets) {
      if (entry.gen < gen) {
        this.trackedWidgets.delete(key);
      } else if (connected) {
        this.bridge.sendWidget(key, entry.lines, entry.placement);
      }
    }
  }
  setWorkingState(visible, message, hiddenThinkingLabel) {
    this.workingVisible = visible;
    this.workingMessage = message;
    this.hiddenThinkingLabel = hiddenThinkingLabel;
    this.bridge.sendWorking(this.workingVisible, this.workingMessage, this.hiddenThinkingLabel);
  }
  openDecisionInternal(spec, opts) {
    const requestId = `dec-${randomUUID3()}`;
    if (!this.bridge.isConnected() || opts?.signal?.aborted) {
      return Promise.resolve({ requestId, cancelled: true, confirmed: false });
    }
    const deadlineMs = opts?.timeout && opts.timeout > 0 ? Date.now() + opts.timeout : spec.deadlineMs;
    const payload = {
      ...spec,
      requestId,
      ...deadlineMs !== void 0 ? { deadlineMs } : {}
    };
    return new Promise((resolve2) => {
      const entry = { resolve: resolve2 };
      if (opts?.timeout && opts.timeout > 0) {
        entry.timer = setTimeout(() => {
          if (!this.pendingDecisions.delete(requestId)) return;
          entry.cleanup?.();
          if (this.bridge.isConnected()) {
            this.bridge.sendDecisionDismiss({ requestId, reason: "timeout" });
          }
          resolve2({ requestId, timedOut: true, cancelled: true, confirmed: false });
        }, opts.timeout);
      }
      if (opts?.signal) {
        const onAbort = () => {
          if (!this.pendingDecisions.delete(requestId)) return;
          if (entry.timer) clearTimeout(entry.timer);
          if (this.bridge.isConnected()) {
            this.bridge.sendDecisionDismiss({ requestId, reason: "aborted" });
          }
          resolve2({ requestId, cancelled: true, confirmed: false });
        };
        opts.signal.addEventListener("abort", onAbort, { once: true });
        entry.cleanup = () => opts.signal?.removeEventListener("abort", onAbort);
      }
      this.pendingDecisions.set(requestId, entry);
      this.bridge.sendDecisionOpen(payload);
    });
  }
  readEditorTextInternal(signal) {
    const requestId = `ed-${randomUUID3()}`;
    if (!this.bridge.isConnected() || signal?.aborted) {
      return Promise.resolve({ requestId, draftRev: 0, text: "", cancelled: true });
    }
    return new Promise((resolve2) => {
      const entry = { resolve: resolve2 };
      if (signal) {
        const onAbort = () => {
          if (!this.pendingEditorReads.delete(requestId)) return;
          resolve2({ requestId, draftRev: 0, text: "", cancelled: true });
        };
        signal.addEventListener("abort", onAbort, { once: true });
        entry.cleanup = () => signal.removeEventListener("abort", onAbort);
      }
      this.pendingEditorReads.set(requestId, entry);
      this.bridge.sendEditorReadText(requestId);
    });
  }
  buildContext() {
    const self = this;
    return {
      mode: "native-ui",
      capabilities: NATIVE_UI_CAPABILITIES,
      select: async (title, options, opts) => {
        const reply = await this.openDecisionInternal(
          {
            kind: "select",
            title,
            options: options.map((label, idx) => ({ id: String(idx), label })),
            blockedKind: opts?.blockedKind ?? "question",
            cancellable: true
          },
          opts
        );
        if (reply.cancelled || reply.timedOut) return void 0;
        if (reply.value !== void 0 && options.includes(reply.value)) return reply.value;
        if (reply.choiceId !== void 0) {
          const index = Number(reply.choiceId);
          if (Number.isInteger(index) && index >= 0 && index < options.length) return options[index];
          if (options.includes(reply.choiceId)) return reply.choiceId;
        }
        return void 0;
      },
      confirm: async (title, message, opts) => {
        const reply = await this.openDecisionInternal(
          {
            kind: "confirm",
            title,
            message,
            blockedKind: opts?.blockedKind ?? "permission",
            cancellable: true
          },
          opts
        );
        if (reply.cancelled || reply.timedOut) return false;
        return reply.confirmed === true;
      },
      input: async (title, placeholder, opts) => {
        const reply = await this.openDecisionInternal(
          {
            kind: "input",
            title,
            ...placeholder !== void 0 ? { placeholder } : {},
            blockedKind: opts?.blockedKind ?? "question",
            cancellable: true
          },
          opts
        );
        return reply.cancelled || reply.timedOut ? void 0 : reply.value;
      },
      editor: async (title, prefill, opts) => {
        const reply = await this.openDecisionInternal(
          {
            kind: "editor",
            title,
            ...prefill !== void 0 ? { prefill } : {},
            blockedKind: opts?.blockedKind ?? "input",
            cancellable: true
          },
          opts
        );
        return reply.cancelled || reply.timedOut ? void 0 : reply.value;
      },
      openDecision: (payload, opts) => this.openDecisionInternal(payload, opts),
      openView: (kind, title, state, customId) => {
        const viewId = customId ?? `view-${randomUUID3()}`;
        const generation = (this.nextViewGeneration.get(viewId) ?? 0) + 1;
        this.nextViewGeneration.set(viewId, generation);
        this.viewGenerations.set(viewId, generation);
        this.bridge.sendViewOpen(viewId, kind, title, generation, state);
        return { viewId, generation };
      },
      patchView: (viewId, patch) => {
        let generation = this.viewGenerations.get(viewId);
        if (generation === void 0) {
          generation = (this.nextViewGeneration.get(viewId) ?? 0) + 1;
          this.nextViewGeneration.set(viewId, generation);
          this.viewGenerations.set(viewId, generation);
        }
        this.bridge.sendViewStatePatch(viewId, generation, patch);
        return generation;
      },
      closeView: (viewId, reason) => {
        this.viewGenerations.delete(viewId);
        this.bridge.sendViewClose(viewId, reason);
      },
      notify: (message, type = "info") => {
        this.bridge.sendNotify(type, message);
      },
      setStatus: (key, text) => {
        if (!key.startsWith("metis:") && key !== "codex-summary") {
          if (text === void 0) this.trackedStatuses.delete(key);
          else this.trackedStatuses.set(key, { text, gen: this.uiGeneration });
        }
        this.bridge.sendStatus(key, text ?? null);
      },
      setWorkingMessage: (message) => {
        this.workingMessage = message;
        this.bridge.sendWorking(this.workingVisible, this.workingMessage, this.hiddenThinkingLabel);
      },
      setWorkingVisible: (visible) => {
        this.workingVisible = visible;
        this.bridge.sendWorking(this.workingVisible, this.workingMessage, this.hiddenThinkingLabel);
      },
      setWorkingIndicator: () => {
      },
      setHiddenThinkingLabel: (label) => {
        this.hiddenThinkingLabel = label;
        this.bridge.sendWorking(this.workingVisible, this.workingMessage, this.hiddenThinkingLabel);
      },
      setWidget: (key, content, options) => {
        const placement = options?.placement === "belowEditor" ? "below_editor" : "above_editor";
        if (typeof content === "function") {
          if (this.extensionAdapter) {
            this.extensionAdapter.setComponentWidget(key, content, placement);
            return;
          }
          throw new NativeUiUnsupportedError(
            "setWidget(component)",
            'only string[] widgets are supported in mode "native-ui"'
          );
        }
        if (content === void 0 && this.extensionAdapter) {
          this.trackedWidgets.delete(key);
          this.extensionAdapter.setComponentWidget(key, void 0, placement);
          return;
        }
        if (!content || content.length === 0) this.trackedWidgets.delete(key);
        else this.trackedWidgets.set(key, { lines: content, placement, gen: this.uiGeneration });
        this.bridge.sendWidget(key, content ?? null, placement);
      },
      setFooter: () => {
        throw new NativeUiUnsupportedError("setFooter");
      },
      setHeader: () => {
        throw new NativeUiUnsupportedError("setHeader");
      },
      setTitle: (title) => {
        this.bridge.sendTitle(title);
      },
      custom: (factory, options) => {
        if (this.extensionAdapter && typeof factory === "function") {
          return this.extensionAdapter.openCustomOverlay(
            factory,
            options
          );
        }
        return Promise.reject(new NativeUiUnsupportedError("custom"));
      },
      onTerminalInput: () => {
        throw new NativeUiUnsupportedError("onTerminalInput");
      },
      pasteToEditor: (text) => {
        this.bridge.sendEditorSetText(text, true);
      },
      setEditorText: (text) => {
        this.bridge.sendEditorSetText(text, false);
      },
      getEditorText: () => "",
      readEditorText: (signal) => this.readEditorTextInternal(signal),
      addAutocompleteProvider: (factory) => {
        if (this.extensionAdapter && typeof factory === "function") {
          this.extensionAdapter.addAutocompleteProvider(factory);
          return;
        }
        throw new NativeUiUnsupportedError("addAutocompleteProvider");
      },
      setEditorComponent: () => {
        throw new NativeUiUnsupportedError("setEditorComponent");
      },
      getEditorComponent: () => void 0,
      get theme() {
        return self.extensionAdapter?.getTheme();
      },
      getAllThemes: () => this.extensionAdapter?.listThemes() ?? [],
      getTheme: (name) => this.extensionAdapter?.getThemeByName(name),
      setTheme: () => ({ success: false, error: 'Theme rendering is owned by the native client in mode "native-ui"' }),
      getToolsExpanded: () => this.extensionAdapter?.getToolsExpanded?.() ?? this.toolsExpanded,
      setToolsExpanded: (expanded) => {
        this.toolsExpanded = expanded;
        this.extensionAdapter?.setToolsExpanded(expanded);
      }
    };
  }
};

// src/tui-host/host-server.ts
var NativeHostServer = class {
  connectionId;
  bootId;
  limits;
  uiController;
  bridges;
  release;
  transport;
  bootstrapFn;
  historyOptions;
  seq = 0;
  sessionEpoch = 0;
  negotiated = false;
  binaryBlockDeltaEnabled = false;
  disposed = false;
  readerAttached = false;
  bootstrapStarted = false;
  ackedSeqByLane = /* @__PURE__ */ new Map();
  activeRunId;
  activeRunAssistantSeq = 0;
  currentAssistantLiveId;
  lastStreamDeltaBlockKind;
  activeRunTurns = 0;
  activeRunMessages = 0;
  activeRunToolResults = 0;
  partByteOffsets = new DeltaOffsetTracker();
  inflightRequests = /* @__PURE__ */ new Map();
  pendingBootDecisions = /* @__PURE__ */ new Map();
  consumedBootRequestIds = /* @__PURE__ */ new Set();
  switchQueue = Promise.resolve();
  session;
  historyView;
  unsubscribeSession;
  unsubscribeEntryLink;
  controlledGcTimer;
  releaseNativeHostLease;
  constructor(options) {
    this.releaseNativeHostLease = acquireNativeUiHostLease();
    this.connectionId = `conn-${randomUUID4()}`;
    this.bootId = `boot-${randomUUID4()}`;
    this.release = options.release;
    this.transport = options.transport;
    this.bootstrapFn = options.bootstrap;
    this.limits = { ...defaultWireLimits(), ...options.limits ?? {} };
    this.historyOptions = {
      maxWalkSteps: options.maxWalkSteps,
      maxInlineEntryBytes: options.maxInlineEntryBytes,
      isVisibleCustomType: options.isVisibleCustomType
    };
    this.uiController = new NativeUiController({
      isConnected: () => this.transport.isConnected && !this.disposed,
      sendDecisionOpen: (payload) => this.emit("control", "decision.open", payload),
      sendDecisionDismiss: (payload) => this.emit("control", "decision.dismiss", payload),
      sendEditorReadText: (requestId) => this.emit("control", "editor.read_text", { requestId }),
      sendEditorSetText: (text, paste) => this.emit("control", "editor.set_text", { text, paste }),
      sendNotify: (level, message) => this.emit("control", "notify", { level, message }),
      sendStatus: (key, text) => this.emit("control", "status", { key, text }),
      sendWidget: (key, lines, placement) => this.emit("control", "widget", { key, lines, placement }),
      sendWorking: (visible, message, hiddenThinkingLabel) => this.emit("control", "working", {
        visible,
        ...message !== void 0 ? { message } : {},
        ...hiddenThinkingLabel !== void 0 ? { hiddenThinkingLabel } : {}
      }),
      sendTitle: (title) => this.emit("control", "title", { title }),
      sendViewOpen: (viewId, kind, title, generation, state) => this.emit("control", "view.open", { viewId, kind, title, generation, state }),
      sendViewStatePatch: (viewId, generation, patch) => this.emit("control", "view.state_patch", { viewId, generation, patch }),
      sendViewClose: (viewId, reason) => this.emit("control", "view.close", { viewId, ...reason !== void 0 ? { reason } : {} })
    });
    this.bridges = new MetisBridgeRegistry({
      ui: this.uiController.context,
      getViewGeneration: (viewId) => this.uiController.getViewGeneration(viewId),
      getSessionEpoch: () => this.sessionEpoch,
      setWorking: (visible, message, hiddenThinkingLabel) => this.uiController.setWorkingState(visible, message, hiddenThinkingLabel),
      emitStreamStarted: (payload) => this.emit("control", "run.started", payload),
      emitBlockDelta: (payload) => this.emitBlockDeltaFast(payload),
      emitToolStarted: (payload) => this.emit("data", "tool.started", payload),
      emitToolPreview: (payload) => this.emit("data", "tool.preview", payload),
      emitToolFinished: (payload) => this.emit("data", "tool.finished", payload),
      emitRunSettled: (payload) => this.emit("control", "run.settled", payload)
    });
    this.uiController.attachBridgeRegistry(METIS_BRIDGE_REGISTRY_SYMBOL, this.bridges);
    for (const bridge of options.bridges ?? []) {
      this.bridges.register(bridge);
    }
    this.attachTransport();
  }
  get isReaderAttached() {
    return this.readerAttached;
  }
  get currentHistoryView() {
    return this.historyView;
  }
  get currentSnapshot() {
    return this.historyView?.currentSnapshotKey("chat");
  }
  getAckedSeq(lane) {
    return this.ackedSeqByLane.get(lane) ?? 0;
  }
  hasBoundedSemiSpace() {
    const tokens = [];
    for (let i = 0; i < process.execArgv.length; i += 1) {
      const arg = process.execArgv[i];
      if (arg === "-e" || arg === "--eval" || arg === "-p" || arg === "--print") {
        i += 1;
        continue;
      }
      tokens.push(arg);
    }
    if (process.env.NODE_OPTIONS) {
      tokens.push(...process.env.NODE_OPTIONS.trim().split(/\s+/));
    }
    for (let i = 0; i < tokens.length; i += 1) {
      const tok = tokens[i];
      if (tok === "--optimize-for-size") return true;
      if (tok.startsWith("--max-semi-space-size=")) {
        const sizeMiB = Number(tok.slice("--max-semi-space-size=".length));
        if (Number.isFinite(sizeMiB) && sizeMiB > 0 && sizeMiB <= 16) return true;
      } else if (tok === "--max-semi-space-size" && i + 1 < tokens.length) {
        const sizeMiB = Number(tokens[i + 1]);
        if (Number.isFinite(sizeMiB) && sizeMiB > 0 && sizeMiB <= 16) return true;
      }
    }
    return false;
  }
  scheduleControlledGc(delayMs = 200) {
    if (this.disposed || process.env.METIS_CONTROLLED_GC !== "1") return;
    const gcFn = globalThis.gc;
    if (typeof gcFn !== "function") return;
    if (process.env.METIS_CONTROLLED_GC_FORCE !== "1" && !this.hasBoundedSemiSpace()) return;
    if (this.controlledGcTimer) clearTimeout(this.controlledGcTimer);
    this.controlledGcTimer = setTimeout(() => {
      this.controlledGcTimer = void 0;
      if (this.disposed || this.activeRunId) return;
      try {
        gcFn();
      } catch {
        return;
      }
    }, delayMs);
    this.controlledGcTimer.unref?.();
  }
  attachTransport() {
    if (this.readerAttached) return;
    this.readerAttached = true;
    this.transport.setCallbacks({
      onFrame: (frame) => this.handleIncomingFrame(frame),
      onProtocolError: () => {
        void this.shutdown("protocol_error");
      },
      onDisconnect: (reason) => {
        void this.shutdown(reason);
      }
    });
  }
  nextSeq() {
    this.seq += 1;
    return this.seq;
  }
  emit(lane, type, payload, id) {
    if (this.disposed) return;
    const env = {
      v: PROTOCOL_MAJOR,
      lane,
      seq: this.nextSeq(),
      ...id !== void 0 ? { id } : {},
      type,
      payload
    };
    this.transport.sendEnvelope(env, this.historyView?.currentSnapshotKey("chat"));
  }
  emitBlockDeltaFast(payload, utf8Bytes) {
    if (this.disposed) return;
    if (this.binaryBlockDeltaEnabled) {
      const bytes = utf8Bytes ?? Buffer.byteLength(payload.delta, "utf8");
      this.transport.sendBlockDelta(
        this.nextSeq(),
        payload.runId,
        payload.liveId,
        payload.partId,
        payload.blockKind,
        payload.offset,
        payload.delta,
        bytes,
        this.historyView?.currentSnapshotKey("chat")
      );
      return;
    }
    this.emit("data", "block.delta", payload);
  }
  sendResponse(requestId, ok, result, error) {
    this.emit("control", "response", {
      requestId,
      ok,
      ...result !== void 0 ? { result } : {},
      ...error !== void 0 ? { error } : {}
    });
  }
  /** Requests a pre-session bootstrap decision bound to canonical cwd + bootId + one-shot requestId. */
  requestBootDecision(req) {
    const requestId = `boot-dec-${randomUUID4()}`;
    const canonicalCwd = path3.resolve(req.cwd);
    if (this.disposed || !this.transport.isConnected) {
      return Promise.resolve({ accepted: false, cancelled: true, timedOut: false, reason: "disconnected" });
    }
    const deadlineMs = req.deadlineMs ?? (req.timeoutMs ? Date.now() + req.timeoutMs : void 0);
    return new Promise((resolve2) => {
      const entry = {
        requestId,
        bootId: this.bootId,
        kind: req.kind,
        canonicalCwd,
        allowedChoiceIds: new Set(req.options.map((opt) => opt.id)),
        resolve: resolve2
      };
      if (req.timeoutMs && req.timeoutMs > 0) {
        entry.timer = setTimeout(() => {
          if (!this.pendingBootDecisions.delete(requestId)) return;
          this.consumedBootRequestIds.add(requestId);
          resolve2({ accepted: false, cancelled: true, timedOut: true, reason: "timeout" });
        }, req.timeoutMs);
      }
      this.pendingBootDecisions.set(requestId, entry);
      this.emit("control", "boot.decision", {
        requestId,
        bootId: this.bootId,
        kind: req.kind,
        canonicalCwd,
        title: req.title,
        ...req.message !== void 0 ? { message: req.message } : {},
        options: req.options,
        ...deadlineMs !== void 0 ? { deadlineMs } : {},
        blockedKind: req.blockedKind ?? (req.kind === "trust" ? "permission" : "question")
      });
    });
  }
  handleBootReply(reply) {
    if (this.consumedBootRequestIds.has(reply.requestId)) return;
    const pending = this.pendingBootDecisions.get(reply.requestId);
    if (!pending) return;
    const replyCwd = path3.resolve(reply.canonicalCwd);
    if (reply.bootId !== pending.bootId || replyCwd !== pending.canonicalCwd) {
      this.pendingBootDecisions.delete(reply.requestId);
      this.consumedBootRequestIds.add(reply.requestId);
      if (pending.timer) clearTimeout(pending.timer);
      pending.resolve({ accepted: false, cancelled: true, timedOut: false, reason: "binding_mismatch" });
      return;
    }
    this.pendingBootDecisions.delete(reply.requestId);
    this.consumedBootRequestIds.add(reply.requestId);
    if (pending.timer) clearTimeout(pending.timer);
    if (reply.cancelled || !reply.choiceId) {
      pending.resolve({
        accepted: false,
        cancelled: true,
        timedOut: false,
        ...reply.reason ? { reason: reply.reason } : {}
      });
      return;
    }
    const resumeMetaAllowed = pending.kind === "resume" && (reply.choiceId === "__scope__:local" || reply.choiceId === "__scope__:all" || reply.choiceId.startsWith("__delete__:") && pending.allowedChoiceIds.has(reply.choiceId.slice("__delete__:".length)) || reply.choiceId.startsWith("__session__:") && pending.allowedChoiceIds.has("__prewarm_resume__"));
    if (!pending.allowedChoiceIds.has(reply.choiceId) && !resumeMetaAllowed) {
      pending.resolve({ accepted: false, cancelled: true, timedOut: false, reason: "invalid_choice" });
      return;
    }
    pending.resolve({ accepted: true, choiceId: reply.choiceId, cancelled: false, timedOut: false });
  }
  async handleIncomingFrame(frame) {
    if (this.disposed) return;
    if (frame.kind === "binary") return;
    const env = frame.envelope;
    switch (env.type) {
      case "credit": {
        const p = env.payload;
        this.transport.grantCredit(p.lane, p.bytes);
        return;
      }
      case "ack": {
        const ack = env.payload;
        const prev = this.ackedSeqByLane.get(ack.lane) ?? 0;
        if (ack.throughSeq > prev) this.ackedSeqByLane.set(ack.lane, ack.throughSeq);
        if (ack.lane === "data") this.transport.ackDataReset(ack.throughSeq);
        return;
      }
      case "boot.reply": {
        this.handleBootReply(env.payload);
        return;
      }
      case "decision.reply": {
        this.uiController.handleDecisionReply(env.payload);
        return;
      }
      case "editor.read_text.reply": {
        this.uiController.handleEditorReadReply(env.payload);
        return;
      }
      case "op.cancel": {
        const p = env.payload;
        const reason = p.reason ?? "cancelled";
        const controller2 = this.inflightRequests.get(p.targetRequestId);
        controller2?.abort(new Error(reason));
        const bridgeCancelled = await this.bridges.cancelOp(p.targetRequestId, reason);
        if (env.id) this.sendResponse(env.id, true, { cancelled: controller2 !== void 0 || bridgeCancelled });
        return;
      }
      case "turn.abort": {
        const p = env.payload;
        await this.session?.abort(p.targetRunId);
        if (env.id) this.sendResponse(env.id, true, { aborted: true });
        return;
      }
      case "hello": {
        await this.handleHello(env.id, env.payload);
        return;
      }
      default:
        break;
    }
    if (!this.negotiated) {
      if (env.id) {
        this.sendResponse(env.id, false, void 0, {
          code: "NOT_NEGOTIATED",
          message: "Handshake required before sending session requests"
        });
      }
      return;
    }
    if (!this.session || !this.historyView) {
      if (env.id) {
        this.sendResponse(env.id, false, void 0, {
          code: "HOST_NOT_READY",
          message: "Session bootstrap is still in progress",
          retryable: true
        });
      }
      return;
    }
    const requestId = env.id;
    const controller = new AbortController();
    if (requestId) this.inflightRequests.set(requestId, controller);
    try {
      await this.dispatchSessionRequest(env, controller.signal);
    } catch (error) {
      if (requestId) {
        const explicitCode = error && typeof error === "object" && "code" in error && typeof error.code === "string" ? error.code : void 0;
        this.sendResponse(requestId, false, void 0, {
          code: controller.signal.aborted ? "CANCELLED" : explicitCode ?? "HOST_ERROR",
          message: error instanceof Error ? error.message : String(error)
        });
      }
    } finally {
      if (requestId) this.inflightRequests.delete(requestId);
    }
  }
  async handleHello(requestId, payload) {
    if (payload.major !== PROTOCOL_MAJOR) {
      if (requestId) {
        this.sendResponse(requestId, false, void 0, {
          code: "PROTOCOL_VERSION_MISMATCH",
          message: `Unsupported protocol major ${payload.major}; expected ${PROTOCOL_MAJOR}`
        });
      }
      await this.shutdown("version_mismatch");
      return;
    }
    this.negotiated = true;
    const clientCaps = Array.isArray(payload.capabilities) ? payload.capabilities : [];
    this.binaryBlockDeltaEnabled = clientCaps.includes(BINARY_BLOCK_DELTA_CAPABILITY);
    const negotiatedCaps = this.binaryBlockDeltaEnabled ? [...NATIVE_UI_CAPABILITIES, BINARY_BLOCK_DELTA_CAPABILITY] : [...NATIVE_UI_CAPABILITIES];
    this.emit(
      "control",
      "negotiated",
      {
        major: PROTOCOL_MAJOR,
        minor: Math.min(PROTOCOL_MINOR, payload.minor ?? PROTOCOL_MINOR),
        release: this.release,
        connectionId: this.connectionId,
        mode: "native-ui",
        capabilities: negotiatedCaps,
        limits: this.limits
      },
      requestId
    );
    if (this.bootstrapStarted) return;
    this.bootstrapStarted = true;
    void this.runBootstrap();
  }
  async runBootstrap() {
    try {
      const session = await this.bootstrapFn({
        bootId: this.bootId,
        connectionId: this.connectionId,
        uiContext: this.uiController.context,
        uiController: this.uiController,
        bridges: this.bridges,
        requestBootDecision: (req) => this.requestBootDecision(req),
        sendAuthResult: (loginId, ok, result, error) => this.sendResponse(`auth-done:${loginId}`, ok, result, error)
      });
      if (this.disposed) {
        await session.dispose?.();
        return;
      }
      await this.bindSession(session);
      const snapshot = this.historyView.currentSnapshotKey("chat");
      const cwd = session.sessionManager.getCwd?.();
      this.emit("control", "host.ready", {
        snapshot,
        hasModel: session.hasModel,
        needsLogin: !session.hasModel,
        projectTrusted: session.projectTrusted,
        ...cwd ? { cwd } : {},
        diagnostics: session.diagnostics ?? []
      });
      this.scheduleControlledGc();
      if (!this.disposed) {
        void Promise.resolve(session.onReady?.()).catch((error) => {
          if (this.disposed) return;
          this.emit("control", "notify", {
            level: "error",
            message: error instanceof Error ? error.message : String(error)
          });
        });
      }
    } catch (error) {
      const code = error && typeof error === "object" && "code" in error && typeof error.code === "string" ? error.code : void 0;
      const msg = error instanceof Error ? error.message : String(error);
      if (code === "BOOT_CANCELLED") {
        await this.shutdown(`boot_cancelled:${msg}`);
        return;
      }
      this.emit("control", "notify", {
        level: "error",
        message: msg
      });
      await this.shutdown("bootstrap_failed");
    }
  }
  async bindSession(session) {
    this.unsubscribeSession?.();
    this.unsubscribeEntryLink?.();
    this.session = session;
    this.sessionEpoch += 1;
    this.activeRunId = void 0;
    this.activeRunAssistantSeq = 0;
    this.currentAssistantLiveId = void 0;
    this.lastStreamDeltaBlockKind = void 0;
    this.activeRunTurns = 0;
    this.activeRunMessages = 0;
    this.activeRunToolResults = 0;
    this.partByteOffsets.clear();
    if (!this.historyView) {
      this.historyView = new HistoryViewService(session.sessionManager, {
        connectionId: this.connectionId,
        ...this.historyOptions,
        getHighWaterSeq: () => this.seq,
        getActiveRunIds: () => this.activeRunId ? [this.activeRunId] : [],
        enrichHistoryItem: session.enrichHistoryItem
      });
    } else {
      this.historyView.replaceSessionSource(session.sessionManager);
      this.historyView.setEnrichHistoryItem(session.enrichHistoryItem);
    }
    this.unsubscribeEntryLink = session.sessionManager.onEntryAppended?.((info) => {
      this.handleEntryAppended(info);
    });
    this.unsubscribeSession = session.subscribe((event) => {
      this.handleSessionEvent(event);
    });
    await session.bindExtensions(this.uiController.context, "native-ui");
  }
  handleEntryAppended(info) {
    if (!this.historyView || this.disposed) return;
    if (info.entryType === "compaction" || info.entryType === "context_edit") {
      this.historyView.bumpBranchViewEpoch();
      this.emit("control", "view.invalidated", {
        snapshot: this.historyView.currentSnapshotKey("chat"),
        reason: info.entryType === "compaction" ? "compaction" : "context_edit"
      });
    }
    const payload = {
      ...info.liveId !== void 0 ? { liveId: info.liveId } : {},
      entryId: info.entryId,
      parentId: info.parentId,
      entryType: info.entryType,
      durability: info.durability,
      snapshotLeafId: this.session?.sessionManager.getLeafId() ?? null,
      storeGeneration: this.historyView.currentSnapshotKey("chat").storeGeneration
    };
    this.emit("data", "entry.link", payload);
  }
  ackOk(requestId, result) {
    if (requestId) this.sendResponse(requestId, true, result);
  }
  emitSessionReplaced(reason, previousSessionId) {
    if (!this.historyView || this.disposed) return;
    this.transport.clearQueuedData();
    const cwd = this.session?.sessionManager.getCwd?.();
    const projectTrusted = this.session?.projectTrusted;
    this.emit("control", "session.replaced", {
      snapshot: this.historyView.currentSnapshotKey("chat"),
      reason,
      ...previousSessionId ? { previousSessionId } : {},
      ...cwd ? { cwd } : {},
      ...typeof projectTrusted === "boolean" ? { projectTrusted } : {}
    });
  }
  async replaceSession(session, reason) {
    const transitionGen = this.uiController.markTransitionStart();
    const previousSessionId = this.session?.sessionManager.getSessionId();
    await this.bindSession(session);
    this.emitSessionReplaced(reason, previousSessionId);
    this.uiController.replayTrackedUiSince(transitionGen);
  }
  notifyViewInvalidated(reason) {
    if (!this.historyView || this.disposed) return;
    if (reason === "file_rewrite") this.historyView.bumpStoreGeneration();
    else if (reason === "reload") this.historyView.bumpProjectionRev();
    else this.historyView.bumpBranchViewEpoch();
    this.emit("control", "view.invalidated", {
      snapshot: this.historyView.currentSnapshotKey("chat"),
      reason
    });
  }
  handleSessionEvent(event) {
    if (this.disposed || !this.session) return;
    switch (event.type) {
      case "agent_start": {
        const incomingRunId = event.runId ?? `run-${randomUUID4()}`;
        if (this.activeRunId && this.activeRunId === incomingRunId) {
          this.currentAssistantLiveId = void 0;
          return;
        }
        this.activeRunId = incomingRunId;
        this.activeRunAssistantSeq = 0;
        this.currentAssistantLiveId = void 0;
        this.lastStreamDeltaBlockKind = void 0;
        this.activeRunTurns = 0;
        this.activeRunMessages = 0;
        this.activeRunToolResults = 0;
        this.partByteOffsets.clear();
        this.emit("control", "run.started", {
          runId: this.activeRunId,
          sessionId: this.session.sessionManager.getSessionId(),
          streamKind: "main"
        });
        return;
      }
      case "message_start": {
        if (event.role === "assistant") {
          const runId = event.runId ?? this.activeRunId ?? "run-unknown";
          this.activeRunAssistantSeq += 1;
          this.currentAssistantLiveId = event.liveId ?? `${runId}:msg:${this.activeRunAssistantSeq}`;
          this.lastStreamDeltaBlockKind = void 0;
        }
        return;
      }
      case "message_update": {
        if (typeof event.toolcallDeltaChars === "number" && event.toolcallDeltaChars > 0) {
          this.bridges.get(APPEARANCE_BRIDGE_ID)?.onStreamDelta("toolcall", event.toolcallDeltaChars);
          return;
        }
        const delta = event.delta ?? event.assistantMessageEvent?.delta;
        if (!delta) {
          if (event.assistantMessageEvent) {
            this.lastStreamDeltaBlockKind = void 0;
            this.bridges.get(APPEARANCE_BRIDGE_ID)?.onMessageUpdate({
              message: event.message,
              assistantMessageEvent: event.assistantMessageEvent
            });
          }
          return;
        }
        const runId = event.runId ?? this.activeRunId ?? "run-unknown";
        const liveId = event.liveId ?? this.currentAssistantLiveId ?? `${runId}:msg:1`;
        const partId = event.partId ?? String(event.assistantMessageEvent?.contentIndex ?? 0);
        const blockKind = event.blockKind ?? event.assistantMessageEvent?.type ?? "text";
        const appearanceBridge = this.bridges.get(APPEARANCE_BRIDGE_ID);
        if (blockKind !== this.lastStreamDeltaBlockKind) {
          this.lastStreamDeltaBlockKind = blockKind;
          appearanceBridge?.onStreamDeltaPhase(blockKind);
        }
        appearanceBridge?.onStreamDelta(blockKind, delta.length);
        const { offset, utf8Bytes } = this.partByteOffsets.advance(liveId, partId, delta);
        if (this.binaryBlockDeltaEnabled) {
          this.transport.sendBlockDelta(
            this.nextSeq(),
            runId,
            liveId,
            partId,
            blockKind,
            offset,
            delta,
            utf8Bytes,
            this.historyView?.currentSnapshotKey("chat")
          );
        } else {
          this.emit("data", "block.delta", { runId, liveId, partId, blockKind, offset, delta });
        }
        return;
      }
      case "tool_args_received": {
        this.emit("data", "tool.started", {
          runId: event.runId ?? this.activeRunId ?? "run-unknown",
          liveId: event.liveId ?? event.toolCallId,
          toolCallId: event.toolCallId,
          ...event.parentToolCallId ? { parentToolCallId: event.parentToolCallId } : {},
          toolName: event.toolName,
          phase: "args_received",
          ...event.argsSummary ? { argsSummary: event.argsSummary } : {}
        });
        return;
      }
      case "tool_execution_start": {
        const argsSummary = summarizeToolArgsFor(event.toolName, event.args);
        const customStart = this.session?.renderLiveTool?.({
          toolCallId: event.toolCallId,
          toolName: event.toolName,
          args: event.args,
          isError: false,
          isPartial: true
        });
        this.emit("data", "tool.started", {
          runId: event.runId ?? this.activeRunId ?? "run-unknown",
          liveId: event.liveId ?? event.toolCallId,
          toolCallId: event.toolCallId,
          ...event.parentToolCallId ? { parentToolCallId: event.parentToolCallId } : {},
          toolName: event.toolName,
          phase: "executing",
          ...argsSummary ? { argsSummary } : {},
          ...customStart ? { renderedLines: customStart.lines, renderedWidth: customStart.width } : {}
        });
        const livePreview = extractToolLivePreview(event.toolName, event.args);
        if (livePreview) {
          this.emit("data", "tool.preview", {
            runId: event.runId ?? this.activeRunId ?? "run-unknown",
            liveId: event.liveId ?? event.toolCallId,
            toolCallId: event.toolCallId,
            ...event.parentToolCallId ? { parentToolCallId: event.parentToolCallId } : {},
            replace: true,
            previewText: livePreview,
            truncated: false
          });
        }
        return;
      }
      case "tool_execution_update": {
        const preview = summarizeBoundedPreview(event.partialResult, event.previewText, event.totalBytes);
        const partialObj = event.partialResult && typeof event.partialResult === "object" ? event.partialResult : void 0;
        const customUpdate = event.toolName && partialObj ? this.session?.renderLiveTool?.({
          toolCallId: event.toolCallId,
          toolName: event.toolName,
          result: partialObj,
          isError: false,
          isPartial: true
        }) : void 0;
        this.emit("data", "tool.preview", {
          runId: event.runId ?? this.activeRunId ?? "run-unknown",
          liveId: event.liveId ?? event.toolCallId,
          toolCallId: event.toolCallId,
          ...event.parentToolCallId ? { parentToolCallId: event.parentToolCallId } : {},
          replace: true,
          previewText: preview.previewText,
          truncated: preview.truncated,
          ...preview.totalBytes > 0 ? { bodyRef: { entryId: event.toolCallId, totalBytes: preview.totalBytes } } : {},
          ...customUpdate ? { renderedLines: customUpdate.lines, renderedWidth: customUpdate.width } : {}
        });
        return;
      }
      case "tool_execution_end": {
        this.activeRunToolResults += 1;
        const runId = event.runId ?? this.activeRunId ?? "run-unknown";
        const fusionReceipt = event.result && typeof event.result === "object" && "details" in event.result ? event.result.details?.metisActionFusion : void 0;
        const fusionCmd = fusionReceipt && typeof fusionReceipt === "object" && fusionReceipt.command && typeof fusionReceipt.command === "object" ? fusionReceipt.command : void 0;
        const contentArr = event.result && typeof event.result === "object" && Array.isArray(event.result.content) ? event.result.content : void 0;
        const outBlockIdx = fusionCmd && typeof fusionCmd.outputBlock === "number" && fusionCmd.outputBlock >= 1 ? Math.floor(fusionCmd.outputBlock) - 1 : void 0;
        const mutationResult = fusionReceipt && contentArr && outBlockIdx !== void 0 ? { ...event.result, content: contentArr.slice(0, outBlockIdx) } : event.result;
        const mutationIsError = fusionReceipt ? fusionReceipt.mutationStatus !== "success" : Boolean(event.isError);
        const preview = summarizeBoundedPreview(mutationResult, event.previewText, event.totalBytes);
        const imgRes = extractBoundedToolImages(mutationResult);
        const diffText = extractBoundedToolDiff(event.result);
        const totalBytes = preview.totalBytes + imgRes.totalBase64Bytes;
        const resultObj = mutationResult && typeof mutationResult === "object" ? mutationResult : void 0;
        const customFinished = !fusionReceipt ? this.session?.renderLiveTool?.({
          toolCallId: event.toolCallId,
          toolName: event.toolName,
          result: resultObj,
          isError: mutationIsError,
          isPartial: false,
          durationMs: event.durationMs
        }) : void 0;
        this.emit("data", "tool.finished", {
          runId,
          liveId: event.liveId ?? event.toolCallId,
          toolCallId: event.toolCallId,
          ...event.parentToolCallId ? { parentToolCallId: event.parentToolCallId } : {},
          toolName: event.toolName,
          isError: mutationIsError,
          previewText: preview.previewText,
          truncated: preview.truncated || imgRes.truncated,
          ...totalBytes > 0 ? { bodyRef: { entryId: event.toolCallId, totalBytes } } : {},
          ...event.durationMs !== void 0 ? { durationMs: event.durationMs } : {},
          ...imgRes.images.length > 0 ? { images: imgRes.images } : {},
          ...diffText ? { diff: diffText } : {},
          ...customFinished ? { renderedLines: customFinished.lines, renderedWidth: customFinished.width } : {}
        });
        if (fusionCmd && typeof fusionCmd.command === "string" && fusionCmd.command.trim()) {
          const fusionId = `${event.toolCallId}::fusion`;
          const cmdBlockIdx = typeof fusionCmd.outputBlock === "number" && fusionCmd.outputBlock >= 0 ? Math.floor(fusionCmd.outputBlock) : void 0;
          const cmdContent = contentArr && cmdBlockIdx !== void 0 ? { content: contentArr.slice(cmdBlockIdx) } : "";
          const cmdPreview = summarizeBoundedPreview(cmdContent);
          const cmdFailed = fusionCmd.status !== "succeeded" && fusionCmd.status !== "running";
          this.emit("data", "tool.started", {
            runId,
            liveId: fusionId,
            toolCallId: fusionId,
            ...event.parentToolCallId ? { parentToolCallId: event.parentToolCallId } : {},
            toolName: "bash",
            phase: "executing",
            argsSummary: fusionCmd.command
          });
          this.emit("data", "tool.finished", {
            runId,
            liveId: fusionId,
            toolCallId: fusionId,
            ...event.parentToolCallId ? { parentToolCallId: event.parentToolCallId } : {},
            toolName: "bash",
            isError: cmdFailed,
            previewText: cmdPreview.previewText,
            truncated: cmdPreview.truncated
          });
        }
        return;
      }
      case "queue_update": {
        this.emit("control", "queue_update", {
          steering: event.steering,
          followUp: event.followUp
        });
        return;
      }
      case "cache_notice": {
        this.emit("data", "cache_notice", {
          kind: event.kind,
          message: event.message,
          ...event.savedTokens !== void 0 ? { savedTokens: event.savedTokens } : {},
          ...event.wastedTokens !== void 0 ? { wastedTokens: event.wastedTokens } : {}
        });
        return;
      }
      case "turn_end": {
        this.activeRunTurns += 1;
        if (Array.isArray(event.messages)) this.activeRunMessages += event.messages.length;
        if (Array.isArray(event.toolResults)) this.activeRunToolResults = Math.max(this.activeRunToolResults, event.toolResults.length);
        return;
      }
      case "agent_end": {
        if (Array.isArray(event.messages)) {
          this.activeRunMessages = Math.max(this.activeRunMessages, event.messages.length);
        }
        return;
      }
      case "agent_settled": {
        const runId = event.runId ?? this.activeRunId ?? "run-unknown";
        this.emit("control", "run.settled", {
          runId,
          aborted: event.aborted,
          willRetry: Boolean(event.willRetry),
          turnCount: this.activeRunTurns,
          messageCount: this.activeRunMessages,
          toolResultCount: this.activeRunToolResults,
          ...event.stopReason ? { stopReason: event.stopReason } : {},
          ...event.error ? { error: event.error } : {}
        });
        this.activeRunId = void 0;
        this.lastStreamDeltaBlockKind = void 0;
        this.partByteOffsets.clear();
        this.scheduleControlledGc();
        return;
      }
    }
  }
  async dispatchSessionRequest(env, signal) {
    const session = this.session;
    const history = this.historyView;
    switch (env.type) {
      case "history.open": {
        this.transport.clearDataReset();
        const page = history.open(env.payload);
        this.emit("data", "history.page", page, env.id);
        return;
      }
      case "history.before": {
        const page = history.before(env.payload);
        this.emit("data", "history.page", page, env.id);
        return;
      }
      case "history.after": {
        const page = history.after(env.payload);
        this.emit("data", "history.page", page, env.id);
        return;
      }
      case "body.part": {
        const part = history.readBodyPart(env.payload);
        this.emit("data", "body.part.result", part, env.id);
        return;
      }
      case "tree.children": {
        const tree = history.readTreeChildren(env.payload);
        this.emit("data", "tree.children.result", tree, env.id);
        return;
      }
      case "turn.prompt": {
        try {
          const ack = await session.prompt(env.payload, signal, env.id);
          this.emit("control", "turn.ack", ack, env.id);
        } catch (err) {
          const error = err instanceof Error ? err.message : String(err);
          this.emit("control", "turn.ack", { disposition: "error", error }, env.id);
        }
        return;
      }
      case "turn.steer":
        await session.steer?.(env.payload);
        this.ackOk(env.id);
        return;
      case "turn.follow_up":
        await session.followUp?.(env.payload);
        this.ackOk(env.id);
        return;
      case "turn.clear_queue": {
        const cleared = await session.clearQueue?.();
        this.ackOk(env.id, cleared ?? { steering: [], followUp: [] });
        return;
      }
      case "turn.compact":
        await session.compact?.(env.payload.customInstructions, signal);
        this.ackOk(env.id);
        this.scheduleControlledGc();
        return;
      case "turn.abort_compaction":
        await session.abortCompaction?.();
        this.ackOk(env.id);
        return;
      case "turn.abort_retry":
        await session.abortRetry?.();
        this.ackOk(env.id);
        return;
      case "bash": {
        const p = env.payload;
        this.ackOk(env.id, await session.runBash?.(p.command, Boolean(p.excludeFromContext), signal));
        return;
      }
      case "abort_bash":
        await session.abortBash?.();
        this.ackOk(env.id);
        return;
      case "completion.query": {
        const query = env.payload;
        if (query.sessionEpoch !== this.sessionEpoch) {
          this.emit("control", "completion.result", emptyCompletionResult(query), env.id);
          return;
        }
        const fallback = session.queryCompletions ? (q, sig) => session.queryCompletions(q, sig) : void 0;
        const result = this.bridges.hasCompletionProviders() ? await this.bridges.queryCompletions(query, signal, fallback) : await fallback?.(query, signal) ?? emptyCompletionResult(query);
        this.emit("control", "completion.result", result, env.id);
        return;
      }
      case "session.new":
      case "session.switch":
      case "session.fork":
      case "session.clone":
      case "session.import_jsonl":
      case "session.navigate_tree":
      case "session.reload": {
        await this.runSerializedSwitch(async () => {
          const transitionGen = this.uiController.markTransitionStart();
          const previousSessionId = session.sessionManager.getSessionId();
          this.uiController.cancelAllPending(`session_transition:${env.type}`);
          await this.bridges.onSessionTransition(`session_transition:${env.type}`);
          const result = await session.handleControlOp?.(env.type, env.payload, signal);
          const cancelled = Boolean(
            result && typeof result === "object" && result.cancelled === true
          );
          if (!cancelled && this.session === session) {
            const currentSessionId = session.sessionManager.getSessionId();
            const explicitlyReplaced = Boolean(
              result && typeof result === "object" && result.replaced === true
            );
            if (env.type !== "session.reload" && (currentSessionId !== previousSessionId || explicitlyReplaced)) {
              await this.bindSession(session);
              this.emitSessionReplaced(env.type, previousSessionId);
              this.uiController.replayTrackedUiSince(transitionGen);
            } else if (env.type === "session.reload" || env.type === "session.navigate_tree") {
              this.notifyViewInvalidated(env.type === "session.reload" ? "reload" : "branch_switch");
            }
          }
          this.ackOk(env.id, result);
        });
        return;
      }
      case "action": {
        const action = env.payload;
        const dispatched = await this.bridges.dispatchAction(action, signal);
        const result = dispatched.handled ? dispatched.result : await session.handleControlOp?.("action", action, signal);
        this.ackOk(env.id, result);
        return;
      }
      default: {
        if (session.handleControlOp) {
          this.ackOk(env.id, await session.handleControlOp(env.type, env.payload, signal));
          return;
        }
        if (env.id) {
          this.sendResponse(env.id, false, void 0, {
            code: "UNSUPPORTED_MESSAGE",
            message: `Unhandled message type "${env.type}"`
          });
        }
      }
    }
  }
  runSerializedSwitch(task) {
    const next = this.switchQueue.then(task, task);
    this.switchQueue = next.catch(() => {
    });
    return next;
  }
  async shutdown(reason = "shutdown") {
    if (this.disposed) return;
    this.disposed = true;
    if (this.controlledGcTimer) {
      clearTimeout(this.controlledGcTimer);
      this.controlledGcTimer = void 0;
    }
    for (const [requestId, pending] of this.pendingBootDecisions) {
      this.consumedBootRequestIds.add(requestId);
      if (pending.timer) clearTimeout(pending.timer);
      pending.resolve({ accepted: false, cancelled: true, timedOut: false, reason });
    }
    this.pendingBootDecisions.clear();
    this.uiController.cancelAllPending(reason);
    await this.bridges.dispose(reason);
    for (const controller of this.inflightRequests.values()) {
      controller.abort(new Error(reason));
    }
    this.inflightRequests.clear();
    this.unsubscribeSession?.();
    this.unsubscribeEntryLink?.();
    this.unsubscribeSession = void 0;
    this.unsubscribeEntryLink = void 0;
    if (this.transport.isConnected) {
      const env = {
        v: PROTOCOL_MAJOR,
        lane: "control",
        seq: this.nextSeq(),
        type: "host.shutdown",
        payload: { reason }
      };
      this.transport.sendEnvelope(env);
    }
    try {
      await this.session?.dispose?.();
    } finally {
      try {
        await this.transport.close(reason);
      } finally {
        this.releaseNativeHostLease();
      }
    }
  }
};

// src/tui-host/transport.ts
import { chmodSync, existsSync as existsSync4, mkdirSync, unlinkSync } from "node:fs";
import net from "node:net";
import path4 from "node:path";
var MULTIPLEX_BINARY_PREFIX_BYTES = 1 + BINARY_HEADER_BYTES;
var BINARY_BLOCK_DELTA_HEADER_BYTES = 23;
var BINARY_BLOCK_KIND_TEXT = 0;
var BINARY_BLOCK_KIND_THINKING = 1;
var BINARY_BLOCK_KIND_CUSTOM = 255;
var DEFAULT_BINARY_DELTA_COALESCE_MS = 16;
var DEFAULT_BINARY_DELTA_MAX_BYTES = 32 * 1024;
var UTF8_DECODER = new TextDecoder("utf-8", { fatal: true });
var WireFrameError = class extends Error {
  code;
  constructor(code, message) {
    super(message);
    this.name = "WireFrameError";
    this.code = code;
  }
};
var STR_IS_WELL_FORMED = String.prototype.isWellFormed;
var STR_TO_WELL_FORMED = String.prototype.toWellFormed;
var SURROGATE_RE = /[\uD800-\uDFFF]/;
function toWellFormedUtf8(text) {
  if (typeof STR_IS_WELL_FORMED === "function") {
    if (STR_IS_WELL_FORMED.call(text)) return text;
    return typeof STR_TO_WELL_FORMED === "function" ? STR_TO_WELL_FORMED.call(text) : Buffer.from(text, "utf8").toString("utf8");
  }
  if (!SURROGATE_RE.test(text)) return text;
  return typeof STR_TO_WELL_FORMED === "function" ? STR_TO_WELL_FORMED.call(text) : Buffer.from(text, "utf8").toString("utf8");
}
function sanitizeJsonValue(value) {
  if (typeof value === "string") return toWellFormedUtf8(value);
  if (Array.isArray(value)) {
    let cloned;
    for (let i = 0; i < value.length; i++) {
      const item = value[i];
      const safe = sanitizeJsonValue(item);
      if (cloned !== void 0) {
        cloned.push(safe);
      } else if (!Object.is(safe, item)) {
        cloned = value.slice(0, i);
        cloned.push(safe);
      }
    }
    return cloned ?? value;
  }
  if (value && typeof value === "object") {
    const rec = value;
    let cloned;
    for (const key in rec) {
      if (!Object.hasOwn(rec, key)) continue;
      const item = rec[key];
      const safeKey = toWellFormedUtf8(key);
      const safeItem = item === void 0 ? void 0 : sanitizeJsonValue(item);
      if (cloned !== void 0) {
        if (safeItem !== void 0) cloned[safeKey] = safeItem;
      } else if (safeKey !== key || !Object.is(safeItem, item)) {
        cloned = {};
        for (const prevKey in rec) {
          if (prevKey === key) break;
          if (!Object.hasOwn(rec, prevKey)) continue;
          const prevVal = rec[prevKey];
          if (prevVal !== void 0) cloned[prevKey] = prevVal;
        }
        if (safeItem !== void 0) cloned[safeKey] = safeItem;
      }
    }
    return cloned ?? value;
  }
  return value;
}
function encodeJsonLine(envelope, maxLineBytes = DEFAULT_MAX_JSON_LINE_BYTES) {
  const body = Buffer.from(JSON.stringify(sanitizeJsonValue(envelope)), "utf8");
  if (body.length > maxLineBytes) {
    throw new WireFrameError("LINE_TOO_LARGE", `JSONL frame exceeds limit (${body.length} > ${maxLineBytes})`);
  }
  const out = Buffer.allocUnsafe(body.length + 1);
  body.copy(out, 0);
  out[body.length] = 10;
  return out;
}
function decodeJsonLine(raw, maxLineBytes = DEFAULT_MAX_JSON_LINE_BYTES) {
  const end = raw.length > 0 && raw[raw.length - 1] === 10 ? raw.length - 1 : raw.length;
  if (end > maxLineBytes) {
    throw new WireFrameError("LINE_TOO_LARGE", `JSONL frame exceeds limit (${end} > ${maxLineBytes})`);
  }
  if (end === 0) throw new WireFrameError("EMPTY_LINE", "empty JSONL frame");
  if (raw[end - 1] === 13) {
    throw new WireFrameError("CR_NOT_ALLOWED", "strict-LF JSONL rejects CR (\\r)");
  }
  let text;
  try {
    text = UTF8_DECODER.decode(raw.subarray(0, end));
  } catch (error) {
    throw new WireFrameError("INVALID_UTF8", error instanceof Error ? error.message : String(error));
  }
  let parsed;
  try {
    parsed = JSON.parse(text);
  } catch (error) {
    throw new WireFrameError("INVALID_JSON", error instanceof Error ? error.message : String(error));
  }
  if (!isWireEnvelope(parsed)) {
    throw new WireFrameError("INVALID_JSON", "JSON frame does not match WireEnvelope shape");
  }
  return parsed;
}
function encodeBinaryFrame(frame, maxBinaryBytes = DEFAULT_MAX_BINARY_FRAME_BYTES) {
  const len = frame.payload.byteLength;
  if (len > maxBinaryBytes || len > 4294967295) {
    throw new WireFrameError("BINARY_TOO_LARGE", `binary frame exceeds limit (${len} > ${maxBinaryBytes})`);
  }
  const out = Buffer.allocUnsafe(BINARY_HEADER_BYTES + len);
  out.writeUInt32LE(len, 0);
  out[4] = frame.kind & 255;
  Buffer.from(frame.payload.buffer, frame.payload.byteOffset, len).copy(out, BINARY_HEADER_BYTES);
  return out;
}
function encodeWireFrame(frame, maxLineBytes = DEFAULT_MAX_JSON_LINE_BYTES, maxBinaryBytes = DEFAULT_MAX_BINARY_FRAME_BYTES) {
  if (frame.kind === "json") return encodeJsonLine(frame.envelope, maxLineBytes);
  const encoded = encodeBinaryFrame(frame.frame, maxBinaryBytes);
  const out = Buffer.allocUnsafe(1 + encoded.length);
  out[0] = BINARY_FRAME_SENTINEL;
  encoded.copy(out, 1);
  return out;
}
function encodeBinaryBlockDeltaWireFrame(seq, payload, maxBinaryBytes = DEFAULT_MAX_BINARY_FRAME_BYTES) {
  const safeRunId = toWellFormedUtf8(payload.runId);
  const safeLiveId = toWellFormedUtf8(payload.liveId);
  const safePartId = toWellFormedUtf8(payload.partId);
  const safeDelta = toWellFormedUtf8(payload.delta);
  const blockKindCode = payload.blockKind === "text" ? BINARY_BLOCK_KIND_TEXT : payload.blockKind === "thinking" ? BINARY_BLOCK_KIND_THINKING : BINARY_BLOCK_KIND_CUSTOM;
  const safeCustomKind = blockKindCode === BINARY_BLOCK_KIND_CUSTOM ? toWellFormedUtf8(payload.blockKind) : "";
  const runIdBytes = Buffer.byteLength(safeRunId, "utf8");
  const liveIdBytes = Buffer.byteLength(safeLiveId, "utf8");
  const partIdBytes = Buffer.byteLength(safePartId, "utf8");
  const customKindBytes = blockKindCode === BINARY_BLOCK_KIND_CUSTOM ? Buffer.byteLength(safeCustomKind, "utf8") : 0;
  const deltaBytes = Buffer.byteLength(safeDelta, "utf8");
  if (runIdBytes > 65535 || liveIdBytes > 65535 || partIdBytes > 65535 || customKindBytes > 65535) {
    throw new WireFrameError("BINARY_TOO_LARGE", "binary block.delta metadata exceeds u16 field limit");
  }
  const payloadLen = BINARY_BLOCK_DELTA_HEADER_BYTES + runIdBytes + liveIdBytes + partIdBytes + (blockKindCode === BINARY_BLOCK_KIND_CUSTOM ? 2 + customKindBytes : 0) + deltaBytes;
  if (payloadLen > maxBinaryBytes || payloadLen > 4294967295) {
    throw new WireFrameError("BINARY_TOO_LARGE", `binary frame exceeds limit (${payloadLen} > ${maxBinaryBytes})`);
  }
  const out = Buffer.allocUnsafe(MULTIPLEX_BINARY_PREFIX_BYTES + payloadLen);
  out[0] = BINARY_FRAME_SENTINEL;
  out.writeUInt32LE(payloadLen, 1);
  out[5] = BINARY_BLOB_KIND.BLOCK_DELTA;
  out.writeBigUInt64LE(BigInt(Math.max(0, Math.floor(seq))), 6);
  out.writeBigUInt64LE(BigInt(Math.max(0, Math.floor(payload.offset))), 14);
  out[22] = blockKindCode;
  out.writeUInt16LE(runIdBytes, 23);
  out.writeUInt16LE(liveIdBytes, 25);
  out.writeUInt16LE(partIdBytes, 27);
  let pos = 29;
  if (runIdBytes > 0) pos += out.write(safeRunId, pos, runIdBytes, "utf8");
  if (liveIdBytes > 0) pos += out.write(safeLiveId, pos, liveIdBytes, "utf8");
  if (partIdBytes > 0) pos += out.write(safePartId, pos, partIdBytes, "utf8");
  if (blockKindCode === BINARY_BLOCK_KIND_CUSTOM) {
    out.writeUInt16LE(customKindBytes, pos);
    pos += 2;
    if (customKindBytes > 0) pos += out.write(safeCustomKind, pos, customKindBytes, "utf8");
  }
  if (deltaBytes > 0) out.write(safeDelta, pos, deltaBytes, "utf8");
  return out;
}
var WireStreamDecoder = class {
  maxLineBytes;
  maxBinaryBytes;
  chunks = [];
  totalBytes = 0;
  binaryTotal = 0;
  constructor(maxLineBytes = DEFAULT_MAX_JSON_LINE_BYTES, maxBinaryBytes = DEFAULT_MAX_BINARY_FRAME_BYTES) {
    this.maxLineBytes = maxLineBytes;
    this.maxBinaryBytes = maxBinaryBytes;
  }
  get bufferedBytes() {
    return this.totalBytes;
  }
  resetBuffer() {
    this.chunks.length = 0;
    this.totalBytes = 0;
    this.binaryTotal = 0;
  }
  consumeJsonChunk(remaining, frames) {
    const nl = remaining.indexOf(10);
    if (nl !== -1) {
      const totalLen = this.totalBytes + nl;
      if (totalLen > this.maxLineBytes) {
        this.resetBuffer();
        throw new WireFrameError("LINE_TOO_LARGE", `JSONL line exceeds limit (${totalLen} > ${this.maxLineBytes})`);
      }
      let line;
      if (this.totalBytes === 0) {
        line = remaining.subarray(0, nl);
      } else {
        if (nl > 0) this.chunks.push(remaining.subarray(0, nl));
        line = Buffer.concat(this.chunks, totalLen);
        this.resetBuffer();
      }
      frames.push({ kind: "json", envelope: decodeJsonLine(line, this.maxLineBytes) });
      return nl + 1;
    }
    const nextLen = this.totalBytes + remaining.length;
    if (nextLen > this.maxLineBytes) {
      this.resetBuffer();
      throw new WireFrameError("LINE_TOO_LARGE", `JSONL line exceeds limit (${nextLen} > ${this.maxLineBytes})`);
    }
    if (remaining.length > 0) {
      this.chunks.push(Buffer.from(remaining));
      this.totalBytes = nextLen;
    }
    return remaining.length;
  }
  push(chunk) {
    const input = Buffer.isBuffer(chunk) ? chunk : Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength);
    const frames = [];
    let cursor = 0;
    while (cursor < input.length) {
      const remaining = input.subarray(cursor);
      if (this.totalBytes === 0) {
        const lead = remaining[0];
        if (lead === BINARY_FRAME_SENTINEL) {
          if (remaining.length >= MULTIPLEX_BINARY_PREFIX_BYTES) {
            const declared = remaining.readUInt32LE(1);
            if (declared > this.maxBinaryBytes) {
              throw new WireFrameError(
                "BINARY_TOO_LARGE",
                `binary frame exceeds limit (${declared} > ${this.maxBinaryBytes})`
              );
            }
            const total = MULTIPLEX_BINARY_PREFIX_BYTES + declared;
            if (remaining.length >= total) {
              const kind = remaining[5];
              const payload = Buffer.from(remaining.subarray(MULTIPLEX_BINARY_PREFIX_BYTES, total));
              frames.push({ kind: "binary", frame: { kind, payload } });
              cursor += total;
              continue;
            }
          }
          const take = Math.min(remaining.length, MULTIPLEX_BINARY_PREFIX_BYTES);
          this.chunks.push(Buffer.from(remaining.subarray(0, take)));
          this.totalBytes = take;
          cursor += take;
        } else if (lead === 123) {
          cursor += this.consumeJsonChunk(remaining, frames);
          continue;
        } else {
          throw new WireFrameError("UNEXPECTED_LEADING_BYTE", `unexpected leading wire byte 0x${lead.toString(16)}`);
        }
      } else if (this.chunks[0][0] === BINARY_FRAME_SENTINEL) {
        if (this.totalBytes < MULTIPLEX_BINARY_PREFIX_BYTES) {
          const headerNeed = MULTIPLEX_BINARY_PREFIX_BYTES - this.totalBytes;
          const take = Math.min(remaining.length, headerNeed);
          this.chunks.push(Buffer.from(remaining.subarray(0, take)));
          this.totalBytes += take;
          cursor += take;
        }
        if (this.totalBytes >= MULTIPLEX_BINARY_PREFIX_BYTES && this.binaryTotal === 0) {
          const hdr = this.chunks.length === 1 ? this.chunks[0] : Buffer.concat(this.chunks, this.totalBytes);
          if (this.chunks.length > 1) this.chunks = [hdr];
          const declared = hdr.readUInt32LE(1);
          if (declared > this.maxBinaryBytes) {
            this.resetBuffer();
            throw new WireFrameError(
              "BINARY_TOO_LARGE",
              `binary frame exceeds limit (${declared} > ${this.maxBinaryBytes})`
            );
          }
          this.binaryTotal = MULTIPLEX_BINARY_PREFIX_BYTES + declared;
        }
        if (this.binaryTotal > 0 && this.totalBytes < this.binaryTotal && cursor < input.length) {
          const rest = input.subarray(cursor);
          const bodyNeed = this.binaryTotal - this.totalBytes;
          const take = Math.min(rest.length, bodyNeed);
          this.chunks.push(Buffer.from(rest.subarray(0, take)));
          this.totalBytes += take;
          cursor += take;
        }
      } else {
        cursor += this.consumeJsonChunk(remaining, frames);
        continue;
      }
      if (this.binaryTotal > 0 && this.totalBytes >= this.binaryTotal) {
        const full = this.chunks.length === 1 ? this.chunks[0] : Buffer.concat(this.chunks, this.totalBytes);
        const kind = full[5];
        const payload = Buffer.from(full.subarray(MULTIPLEX_BINARY_PREFIX_BYTES, this.binaryTotal));
        this.resetBuffer();
        frames.push({ kind: "binary", frame: { kind, payload } });
      }
    }
    return frames;
  }
};
function measureDeltaBytes(text) {
  const len = text.length;
  let i = 0;
  while (i < len) {
    const c = text.charCodeAt(i);
    if (c < 32 || c > 127 || c === 34 || c === 92) break;
    i++;
  }
  if (i === len) {
    return { jsonBytes: len, utf8Bytes: len, endsWithHighSurrogate: false };
  }
  let jsonBytes = i;
  let utf8Bytes = i;
  for (; i < len; i++) {
    const c = text.charCodeAt(i);
    if (c >= 32 && c <= 127 && c !== 34 && c !== 92) {
      jsonBytes += 1;
      utf8Bytes += 1;
    } else if (c < 32) {
      utf8Bytes += 1;
      jsonBytes += c === 8 || c === 9 || c === 10 || c === 12 || c === 13 ? 2 : 6;
    } else if (c === 34 || c === 92) {
      utf8Bytes += 1;
      jsonBytes += 2;
    } else if (c <= 2047) {
      utf8Bytes += 2;
      jsonBytes += 2;
    } else if (c >= 55296 && c <= 56319) {
      if (i + 1 < len) {
        const next = text.charCodeAt(i + 1);
        if (next >= 56320 && next <= 57343) {
          utf8Bytes += 4;
          jsonBytes += 4;
          i++;
          continue;
        }
      }
      utf8Bytes += 3;
      jsonBytes += 3;
    } else {
      utf8Bytes += 3;
      jsonBytes += 3;
    }
  }
  const lastCode = len > 0 ? text.charCodeAt(len - 1) : 0;
  const endsWithHighSurrogate = lastCode >= 55296 && lastCode <= 56319;
  return { jsonBytes, utf8Bytes, endsWithHighSurrogate };
}
function jsonIntBytes(n) {
  if (Number.isInteger(n) && n >= 0) {
    if (n < 10) return 1;
    if (n < 100) return 2;
    if (n < 1e3) return 3;
    if (n < 1e4) return 4;
    if (n < 1e5) return 5;
    if (n < 1e6) return 6;
  }
  return String(n).length;
}
function hasOnlyStandardEnvelopeKeys(env) {
  for (const k in env) {
    if (k !== "v" && k !== "lane" && k !== "seq" && k !== "id" && k !== "type" && k !== "payload") {
      return false;
    }
  }
  return true;
}
function computeBlockDeltaShellBytes(envelope, payload) {
  const shell = {
    ...envelope,
    payload: { ...payload, delta: "" }
  };
  return Buffer.byteLength(JSON.stringify(sanitizeJsonValue(shell)), "utf8");
}
var DualLaneScheduler = class {
  controlCredit;
  maxControlCreditWindow;
  dataCredit;
  maxDataCreditWindow;
  maxDataQueueBytes;
  maxLineBytes;
  maxBinaryBytes;
  controlQueue = [];
  dataQueue = [];
  dataQueuedBytes = 0;
  dataInReset = false;
  resetDroppedSeq;
  pendingReset;
  constructor(options = {}) {
    this.controlCredit = options.controlCreditBytes ?? DEFAULT_CONTROL_CREDIT_BYTES;
    this.maxControlCreditWindow = this.controlCredit;
    this.dataCredit = options.dataCreditBytes ?? DEFAULT_DATA_CREDIT_BYTES;
    this.maxDataCreditWindow = this.dataCredit;
    this.maxDataQueueBytes = options.maxDataQueueBytes ?? DEFAULT_DATA_CREDIT_BYTES * 2;
    this.maxLineBytes = options.maxLineBytes ?? DEFAULT_MAX_JSON_LINE_BYTES;
    this.maxBinaryBytes = options.maxBinaryBytes ?? DEFAULT_MAX_BINARY_FRAME_BYTES;
  }
  grantCredit(lane, bytes) {
    if (!Number.isFinite(bytes) || bytes <= 0) return;
    const inc = Math.floor(bytes);
    if (lane === "control") {
      this.controlCredit += inc;
      if (this.controlCredit > this.maxControlCreditWindow) this.maxControlCreditWindow = this.controlCredit;
    } else if (lane === "data") {
      this.dataCredit += inc;
      if (this.dataCredit > this.maxDataCreditWindow) this.maxDataCreditWindow = this.dataCredit;
    }
  }
  availableCredit(lane) {
    if (lane === "control") return this.controlCredit;
    if (lane === "data") return this.dataCredit;
    return 0;
  }
  clearDataReset() {
    this.dataInReset = false;
    this.resetDroppedSeq = void 0;
    this.pendingReset = void 0;
  }
  clearQueuedData() {
    this.dataQueue.length = 0;
    this.dataQueuedBytes = 0;
  }
  ackDataReset(throughSeq) {
    if (!this.dataInReset) return false;
    if (this.resetDroppedSeq !== void 0 && throughSeq < this.resetDroppedSeq) return false;
    this.clearDataReset();
    return true;
  }
  get isDataInReset() {
    return this.dataInReset;
  }
  get lastResetDroppedSeq() {
    return this.resetDroppedSeq;
  }
  triggerDataReset(droppedThroughSeq, latestSnapshot) {
    this.dataQueue.length = 0;
    this.dataQueuedBytes = 0;
    if (!this.dataInReset) {
      this.dataInReset = true;
      this.resetDroppedSeq = droppedThroughSeq;
      this.pendingReset = {
        lane: "data",
        reason: "slow_consumer",
        ...latestSnapshot ? { latestSnapshot } : {},
        ...droppedThroughSeq !== void 0 ? { droppedThroughSeq } : {}
      };
    }
    return "reset_triggered";
  }
  enqueue(envelope, latestSnapshot) {
    if (envelope.lane === "control") {
      const encoded2 = encodeJsonLine(envelope, this.maxLineBytes);
      this.controlQueue.push({ kind: "json", envelope, encoded: encoded2, byteLength: encoded2.length });
      return "enqueued";
    }
    if (envelope.type === "block.delta") {
      const next = envelope.payload;
      const nextStats = measureDeltaBytes(next.delta);
      if (!this.dataInReset && this.dataQueue.length > 0) {
        const last = this.dataQueue[this.dataQueue.length - 1];
        if (last.kind === "json" && last.envelope?.type === "block.delta" && last.deltaParts !== void 0) {
          const prev = last.envelope.payload;
          const expectedOffset = prev.offset + last.deltaUtf8Bytes;
          if (prev.runId === next.runId && prev.liveId === next.liveId && prev.partId === next.partId && prev.blockKind === next.blockKind && next.offset === expectedOffset) {
            const lastEnv = last.envelope;
            const nextTopStandard = hasOnlyStandardEnvelopeKeys(envelope);
            const sameShape = last.standardTopKeys === true && nextTopStandard && envelope.v === lastEnv.v && envelope.lane === lastEnv.lane && envelope.type === lastEnv.type && envelope.id === lastEnv.id && typeof envelope.seq === "number" && typeof lastEnv.seq === "number";
            const newShellBytes = sameShape ? last.shellBytes + jsonIntBytes(envelope.seq) - jsonIntBytes(lastEnv.seq) : computeBlockDeltaShellBytes(envelope, prev);
            const pairFix = last.endsWithHighSurrogate === true && next.delta.length > 0 && next.delta.charCodeAt(0) >= 56320 && next.delta.charCodeAt(0) <= 57343 ? -2 : 0;
            const mergedDeltaJsonBytes = last.deltaJsonBytes + nextStats.jsonBytes + pairFix;
            const mergedBodyBytes = newShellBytes + mergedDeltaJsonBytes;
            const mergedLineBytes = mergedBodyBytes + 1;
            const maxCoalescedBytes = this.maxDataCreditWindow > 0 ? Math.min(this.maxLineBytes, this.maxDataCreditWindow) : this.maxLineBytes;
            if (mergedBodyBytes <= maxCoalescedBytes && (this.maxDataCreditWindow === 0 || mergedLineBytes <= this.maxDataCreditWindow)) {
              const nextBytes = this.dataQueuedBytes - last.byteLength + mergedLineBytes;
              if (nextBytes <= this.maxDataQueueBytes) {
                this.dataQueuedBytes = nextBytes;
                last.byteLength = mergedLineBytes;
                last.shellBytes = newShellBytes;
                last.deltaJsonBytes = mergedDeltaJsonBytes;
                last.deltaUtf8Bytes = last.deltaUtf8Bytes + nextStats.utf8Bytes + pairFix;
                last.deltaParts.push(next.delta);
                if (next.delta.length > 0) {
                  last.endsWithHighSurrogate = nextStats.endsWithHighSurrogate;
                }
                last.standardTopKeys = nextTopStandard;
                last.envelope = { ...envelope, payload: prev };
                return "enqueued";
              }
            }
          }
        }
      }
      const shellBytes = computeBlockDeltaShellBytes(envelope, next);
      const bodyBytes = shellBytes + nextStats.jsonBytes;
      if (bodyBytes > this.maxLineBytes) {
        throw new WireFrameError("LINE_TOO_LARGE", `JSONL frame exceeds limit (${bodyBytes} > ${this.maxLineBytes})`);
      }
      const lineBytes = bodyBytes + 1;
      if (this.dataInReset || this.maxDataCreditWindow > 0 && lineBytes > this.maxDataCreditWindow || this.dataQueuedBytes + lineBytes > this.maxDataQueueBytes) {
        const droppedThroughSeq = envelope.seq ?? this.dataQueue[this.dataQueue.length - 1]?.envelope?.seq;
        return this.triggerDataReset(droppedThroughSeq, latestSnapshot);
      }
      this.dataQueuedBytes += lineBytes;
      this.dataQueue.push({
        kind: "json",
        envelope,
        byteLength: lineBytes,
        deltaParts: [next.delta],
        deltaUtf8Bytes: nextStats.utf8Bytes,
        deltaJsonBytes: nextStats.jsonBytes,
        shellBytes,
        endsWithHighSurrogate: nextStats.endsWithHighSurrogate,
        standardTopKeys: hasOnlyStandardEnvelopeKeys(envelope)
      });
      return "enqueued";
    }
    const encoded = encodeJsonLine(envelope, this.maxLineBytes);
    if (this.dataInReset || this.maxDataCreditWindow > 0 && encoded.length > this.maxDataCreditWindow || this.dataQueuedBytes + encoded.length > this.maxDataQueueBytes) {
      const droppedThroughSeq = envelope.seq ?? this.dataQueue[this.dataQueue.length - 1]?.envelope?.seq;
      return this.triggerDataReset(droppedThroughSeq, latestSnapshot);
    }
    this.dataQueuedBytes += encoded.length;
    this.dataQueue.push({ kind: "json", envelope, encoded, byteLength: encoded.length });
    return "enqueued";
  }
  enqueueBinary(frame, latestSnapshot) {
    const encoded = encodeWireFrame({ kind: "binary", frame }, this.maxLineBytes, this.maxBinaryBytes);
    if (this.dataInReset || this.dataQueuedBytes + encoded.length > this.maxDataQueueBytes) {
      const lastItem = this.dataQueue[this.dataQueue.length - 1];
      const droppedThroughSeq = lastItem?.seq ?? lastItem?.envelope?.seq;
      return this.triggerDataReset(droppedThroughSeq, latestSnapshot);
    }
    this.dataQueuedBytes += encoded.length;
    this.dataQueue.push({ kind: "binary", binaryFrame: frame, encoded, byteLength: encoded.length });
    return "enqueued";
  }
  enqueuePreEncodedBinary(encoded, seq, latestSnapshot) {
    if (this.dataInReset || this.maxDataCreditWindow > 0 && encoded.length > this.maxDataCreditWindow || this.dataQueuedBytes + encoded.length > this.maxDataQueueBytes) {
      const lastItem = this.dataQueue[this.dataQueue.length - 1];
      const droppedThroughSeq = seq ?? lastItem?.seq ?? lastItem?.envelope?.seq;
      return this.triggerDataReset(droppedThroughSeq, latestSnapshot);
    }
    this.dataQueuedBytes += encoded.length;
    this.dataQueue.push({ kind: "binary", encoded, byteLength: encoded.length, seq });
    return "enqueued";
  }
  canSendWithCredit(byteLength, credit, maxWindow, allowOversized) {
    if (credit >= byteLength) return true;
    if (credit <= 0) return false;
    if (allowOversized && byteLength > maxWindow) return true;
    return byteLength <= maxWindow && credit + 64 * 1024 > maxWindow;
  }
  popNext() {
    const ctrl = this.controlQueue[0];
    if (ctrl && this.canSendWithCredit(ctrl.byteLength, this.controlCredit, this.maxControlCreditWindow, true)) {
      this.controlQueue.shift();
      this.controlCredit -= ctrl.byteLength;
      return { kind: ctrl.kind, envelope: ctrl.envelope, binaryFrame: ctrl.binaryFrame, encoded: ctrl.encoded };
    }
    if (this.pendingReset) {
      const resetEnv = {
        v: PROTOCOL_MAJOR,
        lane: "control",
        type: "reset_required",
        payload: this.pendingReset
      };
      const encoded = encodeJsonLine(resetEnv, this.maxLineBytes);
      this.pendingReset = void 0;
      return { kind: "json", envelope: resetEnv, encoded };
    }
    const data = this.dataQueue[0];
    if (data && this.canSendWithCredit(data.byteLength, this.dataCredit, this.maxDataCreditWindow, false)) {
      this.dataQueue.shift();
      this.dataCredit -= data.byteLength;
      this.dataQueuedBytes = Math.max(0, this.dataQueuedBytes - data.byteLength);
      if (!data.encoded) {
        const prev = data.envelope.payload;
        const fullDelta = data.deltaParts.length === 1 ? data.deltaParts[0] : data.deltaParts.join("");
        const envelope = {
          ...data.envelope,
          payload: { ...prev, delta: fullDelta }
        };
        const encoded = encodeJsonLine(envelope, this.maxLineBytes);
        return { kind: "json", envelope, encoded };
      }
      return { kind: data.kind, envelope: data.envelope, binaryFrame: data.binaryFrame, encoded: data.encoded };
    }
    return void 0;
  }
  get pendingControlCount() {
    return this.controlQueue.length;
  }
  get pendingDataCount() {
    return this.dataQueue.length;
  }
};
var NativeHostTransport = class {
  server;
  stream;
  socketPath;
  decoder;
  scheduler;
  maxBinaryBytes;
  binaryDeltaCoalesceMs;
  binaryDeltaMaxBytes;
  pendingBinaryDelta;
  binaryDeltaTimer;
  callbacks;
  leaseCleanup;
  closed = false;
  draining = false;
  constructor(options = {}) {
    const maxLine = options.maxLineBytes ?? DEFAULT_MAX_JSON_LINE_BYTES;
    const maxBinary = options.maxBinaryBytes ?? DEFAULT_MAX_BINARY_FRAME_BYTES;
    const dataCredit = options.dataCreditBytes ?? DEFAULT_DATA_CREDIT_BYTES;
    this.maxBinaryBytes = maxBinary;
    this.binaryDeltaCoalesceMs = options.binaryDeltaCoalesceMs ?? DEFAULT_BINARY_DELTA_COALESCE_MS;
    const capByWindow = Math.max(1024, Math.min(maxBinary, dataCredit) - 256);
    this.binaryDeltaMaxBytes = Math.min(options.binaryDeltaMaxBytes ?? DEFAULT_BINARY_DELTA_MAX_BYTES, capByWindow);
    this.decoder = new WireStreamDecoder(maxLine, maxBinary);
    this.scheduler = new DualLaneScheduler({ ...options, maxLineBytes: maxLine, maxBinaryBytes: maxBinary });
    if (options.stdinLease !== void 0 && options.stdinLease !== null) {
      this.attachStdinLease(options.stdinLease);
    }
  }
  attachStdinLease(stdinStream) {
    this.leaseCleanup?.();
    const onLeaseLost = () => {
      void this.close("stdin_eof_lease");
    };
    stdinStream.once("end", onLeaseLost);
    stdinStream.once("close", onLeaseLost);
    stdinStream.resume();
    this.leaseCleanup = () => {
      stdinStream.off("end", onLeaseLost);
      stdinStream.off("close", onLeaseLost);
    };
  }
  setCallbacks(callbacks) {
    this.callbacks = callbacks;
  }
  async listen(endpoint) {
    const isWinPipe = endpoint.startsWith("\\\\.\\pipe\\") || endpoint.startsWith("//./pipe/");
    if (!isWinPipe) {
      const dir = path4.dirname(endpoint);
      mkdirSync(dir, { recursive: true, mode: 448 });
      if (process.platform !== "win32") {
        try {
          chmodSync(dir, 448);
        } catch {
        }
      }
      if (existsSync4(endpoint)) unlinkSync(endpoint);
      this.socketPath = endpoint;
    }
    const server = net.createServer((socket) => {
      if (this.stream || this.closed) {
        socket.destroy();
        return;
      }
      this.attachStream(socket);
    });
    this.server = server;
    await new Promise((resolve2, reject) => {
      server.once("error", reject);
      server.listen(endpoint, () => {
        server.off("error", reject);
        resolve2();
      });
    });
    if (!isWinPipe && process.platform !== "win32") {
      chmodSync(endpoint, 384);
    }
    return endpoint;
  }
  attachStream(stream) {
    if (this.closed) {
      stream.destroy();
      return;
    }
    this.stream = stream;
    stream.on("data", (chunk) => {
      const bytes = typeof chunk === "string" ? Buffer.from(chunk, "utf8") : chunk;
      let frames;
      try {
        frames = this.decoder.push(bytes);
      } catch (error) {
        const frameErr = error instanceof WireFrameError ? error : new WireFrameError("INVALID_JSON", error instanceof Error ? error.message : String(error));
        this.callbacks?.onProtocolError?.(frameErr);
        void this.close(`protocol_error:${frameErr.code}`);
        return;
      }
      if (frames.length === 1) {
        const frame = frames[0];
        queueMicrotask(() => {
          void Promise.resolve(this.callbacks?.onFrame(frame)).catch(() => {
          });
        });
      } else if (frames.length > 1) {
        queueMicrotask(() => {
          for (const frame of frames) {
            try {
              void Promise.resolve(this.callbacks?.onFrame(frame)).catch(() => {
              });
            } catch {
            }
          }
        });
      }
    });
    stream.on("drain", () => {
      this.draining = false;
      this.flush();
    });
    stream.once("close", () => {
      if (!this.closed) void this.close("peer_closed");
    });
    stream.once("error", () => {
      if (!this.closed) void this.close("peer_error");
    });
    this.flush();
  }
  grantCredit(lane, bytes) {
    this.scheduler.grantCredit(lane, bytes);
    this.flush();
  }
  availableCredit(lane) {
    return this.scheduler.availableCredit(lane);
  }
  clearDataReset() {
    this.clearPendingBinaryDelta();
    this.scheduler.clearDataReset();
  }
  clearQueuedData() {
    this.clearPendingBinaryDelta();
    this.scheduler.clearQueuedData();
  }
  ackDataReset(throughSeq) {
    return this.scheduler.ackDataReset(throughSeq);
  }
  get isDataInReset() {
    return this.scheduler.isDataInReset;
  }
  clearPendingBinaryDelta() {
    if (this.binaryDeltaTimer !== void 0) {
      clearTimeout(this.binaryDeltaTimer);
      this.binaryDeltaTimer = void 0;
    }
    this.pendingBinaryDelta = void 0;
  }
  flushPendingBinaryDelta() {
    if (this.binaryDeltaTimer !== void 0) {
      clearTimeout(this.binaryDeltaTimer);
      this.binaryDeltaTimer = void 0;
    }
    const pending = this.pendingBinaryDelta;
    if (!pending) return "enqueued";
    this.pendingBinaryDelta = void 0;
    const delta = pending.parts.length === 1 ? pending.parts[0] : pending.parts.join("");
    const encoded = encodeBinaryBlockDeltaWireFrame(
      pending.seq,
      {
        runId: pending.runId,
        liveId: pending.liveId,
        partId: pending.partId,
        blockKind: pending.blockKind,
        offset: pending.offset,
        delta
      },
      this.maxBinaryBytes
    );
    const outcome = this.scheduler.enqueuePreEncodedBinary(encoded, pending.seq, pending.latestSnapshot);
    this.flush();
    return outcome;
  }
  sendBlockDelta(seq, runId, liveId, partId, blockKind, offset, delta, utf8Bytes, latestSnapshot) {
    if (this.closed) return "enqueued";
    if (this.scheduler.isDataInReset) {
      this.clearPendingBinaryDelta();
      return "reset_triggered";
    }
    const pending = this.pendingBinaryDelta;
    if (pending) {
      if (pending.runId === runId && pending.liveId === liveId && pending.partId === partId && pending.blockKind === blockKind && offset === pending.offset + pending.utf8Bytes && pending.utf8Bytes + utf8Bytes <= this.binaryDeltaMaxBytes) {
        pending.parts.push(delta);
        pending.utf8Bytes += utf8Bytes;
        pending.seq = seq;
        if (latestSnapshot !== void 0) pending.latestSnapshot = latestSnapshot;
        if (pending.utf8Bytes >= this.binaryDeltaMaxBytes) {
          return this.flushPendingBinaryDelta();
        }
        return "enqueued";
      }
      const flushed = this.flushPendingBinaryDelta();
      if (flushed === "reset_triggered") return flushed;
    }
    this.pendingBinaryDelta = {
      seq,
      runId,
      liveId,
      partId,
      blockKind,
      offset,
      parts: [delta],
      utf8Bytes,
      latestSnapshot
    };
    if (this.binaryDeltaCoalesceMs <= 0 || utf8Bytes >= this.binaryDeltaMaxBytes) {
      return this.flushPendingBinaryDelta();
    }
    this.binaryDeltaTimer = setTimeout(() => {
      this.binaryDeltaTimer = void 0;
      this.flushPendingBinaryDelta();
    }, this.binaryDeltaCoalesceMs);
    this.binaryDeltaTimer.unref?.();
    return "enqueued";
  }
  sendEnvelope(envelope, latestSnapshot) {
    if (this.pendingBinaryDelta !== void 0) {
      this.flushPendingBinaryDelta();
    }
    const outcome = this.scheduler.enqueue(envelope, latestSnapshot);
    this.flush();
    return outcome;
  }
  sendBinary(frame, latestSnapshot) {
    if (this.pendingBinaryDelta !== void 0) {
      this.flushPendingBinaryDelta();
    }
    const outcome = this.scheduler.enqueueBinary(frame, latestSnapshot);
    this.flush();
    return outcome;
  }
  flush() {
    if (this.closed || !this.stream || this.draining) return;
    while (!this.draining && !this.closed && this.stream) {
      const next = this.scheduler.popNext();
      if (!next) break;
      const ok = this.stream.write(next.encoded);
      if (!ok) {
        this.draining = true;
        break;
      }
    }
  }
  get isConnected() {
    return !this.closed && this.stream !== void 0;
  }
  async close(reason = "closed") {
    if (this.closed) return;
    this.closed = true;
    this.clearPendingBinaryDelta();
    this.leaseCleanup?.();
    this.leaseCleanup = void 0;
    const stream = this.stream;
    this.stream = void 0;
    if (stream && !stream.destroyed) {
      stream.destroy();
    }
    const server = this.server;
    this.server = void 0;
    if (server) {
      await new Promise((resolve2) => {
        server.close(() => resolve2());
      });
    }
    if (this.socketPath && existsSync4(this.socketPath)) {
      try {
        unlinkSync(this.socketPath);
      } catch {
      }
    }
    this.socketPath = void 0;
    this.callbacks?.onDisconnect?.(reason);
  }
};

// src/tui-host/launch.ts
function parseNativeHostArgs(argv) {
  let endpoint = "";
  let release = "0.0.0";
  let watchStdinLease = true;
  const piArgs = [];
  for (let i = 0; i < argv.length; i++) {
    const arg = argv[i];
    if (arg === "--") {
      piArgs.push(...argv.slice(i + 1));
      break;
    }
    if ((arg === "--socket" || arg === "--pipe" || arg === "--endpoint") && i + 1 < argv.length) {
      endpoint = argv[++i];
    } else if (arg === "--release" && i + 1 < argv.length) {
      release = argv[++i];
    } else if (arg === "--no-stdin-lease") {
      watchStdinLease = false;
    } else {
      piArgs.push(arg);
    }
  }
  if (!endpoint) {
    throw new Error("Native host requires --socket <path> or --pipe <name>");
  }
  return { endpoint, release, watchStdinLease, piArgs };
}
async function startNativeHost(cliArgs, bootstrap) {
  const transport = new NativeHostTransport({
    stdinLease: cliArgs.watchStdinLease ? process.stdin : null
  });
  const server = new NativeHostServer({
    release: cliArgs.release,
    transport,
    bootstrap
  });
  const endpoint = await transport.listen(cliArgs.endpoint);
  return { transport, server, endpoint };
}

// src/tui-host/metis-bridges/completions.ts
function utf8ByteOffsetToUtf16(text, byteOffset) {
  if (Number.isNaN(byteOffset) || byteOffset <= 0 || text.length === 0) return 0;
  let bytes = 0;
  let utf16 = 0;
  while (utf16 < text.length) {
    const cp = text.codePointAt(utf16);
    const charBytes = cp <= 127 ? 1 : cp <= 2047 ? 2 : cp <= 65535 ? 3 : 4;
    const charUnits = cp > 65535 ? 2 : 1;
    if (bytes + charBytes > byteOffset) break;
    bytes += charBytes;
    utf16 += charUnits;
    if (bytes === byteOffset) break;
  }
  return utf16;
}
function utf16ToUtf8ByteOffset(text, utf16Offset) {
  if (Number.isNaN(utf16Offset) || utf16Offset <= 0) return 0;
  const clamped = Math.max(0, Math.min(text.length, utf16Offset));
  return Buffer.byteLength(text.slice(0, clamped), "utf8");
}

// src/tui-host/cli.ts
var RESUME_PAGE_MAX_BYTES = 64 * 1024;
var RESUME_PAGE_MIN_BYTES = 4 * 1024;
var THINKING_LEVEL_SUFFIXES = /* @__PURE__ */ new Set(["off", "minimal", "low", "medium", "high", "xhigh", "max"]);
var THINKING_LEVEL_LIST = ["off", "minimal", "low", "medium", "high", "xhigh", "max"];
function stripSurroundingQuotes(raw) {
  const t = raw.trim();
  if (t.length >= 2 && (t.startsWith('"') && t.endsWith('"') || t.startsWith("'") && t.endsWith("'"))) {
    return t.slice(1, -1).trim();
  }
  return t;
}
var BUILTIN_SLASH_COMMAND_CATALOG = [
  { name: "settings", description: "Open settings menu" },
  { name: "model", description: "Select model (opens selector UI)", argumentHint: "<provider/model>" },
  { name: "tree", description: "Navigate session tree (switch branches)" },
  { name: "thinking", description: "Set thinking level", argumentHint: "<level>" },
  { name: "scoped-models", description: "Enable/disable models for Ctrl+P cycling" },
  { name: "export", description: "Export session (HTML default, or specify path: .html/.jsonl)" },
  { name: "import", description: "Import a JSONL session, preserving its ID and working directory" },
  { name: "share", description: "Share session info / export path" },
  { name: "bug", description: "Report an issue or inspect diagnostics", argumentHint: "<description>" },
  { name: "copy", description: "Copy last agent message to clipboard" },
  { name: "name", description: "Set session display name" },
  { name: "session", description: "Show session info and stats" },
  { name: "changelog", description: "Show changelog entries" },
  { name: "hotkeys", description: "Show all keyboard shortcuts" },
  { name: "fork", description: "Create a new fork from a previous user message" },
  { name: "clone", description: "Duplicate the current session at the current position" },
  { name: "trust", description: "Save project trust decision for future sessions" },
  { name: "login", description: "Configure provider authentication", argumentHint: "<provider>" },
  { name: "logout", description: "Remove provider authentication" },
  { name: "new", description: "Start a new session" },
  { name: "compact", description: "Manually compact the session context" },
  { name: "resume", description: "Resume another session" },
  { name: "reload", description: "Reload keybindings, extensions, skills, prompts, themes, and context files" },
  { name: "hibernate", description: "Hibernate Node backend (0 MiB idle RAM)" },
  { name: "debug", description: "Show native TUI and session diagnostics" },
  { name: "quit", description: "Quit metis" },
  { name: "exit", description: "Quit metis" }
];
function formatSlashDescription(description, argumentHint) {
  const desc = description?.trim() ?? "";
  const hint = argumentHint?.trim() ?? "";
  if (hint && desc) return `${hint} \u2014 ${desc}`;
  return hint || desc || void 0;
}
function fuzzyScoreQuery(needleLower, textLower) {
  if (needleLower.length === 0) return 0;
  if (needleLower.length > textLower.length) return null;
  const positions = [];
  let last = -1;
  for (let i = 0; i < needleLower.length; i += 1) {
    const idx = textLower.indexOf(needleLower[i], last + 1);
    if (idx === -1) return null;
    positions.push(idx);
    last = idx;
  }
  const scoreAt = (pos) => {
    let score = 0;
    let prev = -1;
    let run = 0;
    for (const p of pos) {
      if (prev === p - 1) {
        run += 1;
        score -= run * 5;
      } else {
        run = 0;
        if (prev >= 0) score += (p - prev - 1) * 2;
      }
      if (p === 0 || /[\s\-_./:]/.test(textLower[p - 1])) score -= 10;
      score += p * 0.1;
      prev = p;
    }
    return score;
  };
  let best = scoreAt(positions);
  for (let start = textLower.indexOf(needleLower); start !== -1; start = textLower.indexOf(needleLower, start + 1)) {
    const contig = positions.map((_, k) => start + k);
    best = Math.min(best, scoreAt(contig));
  }
  if (needleLower === textLower) best -= 100;
  return best;
}
function fuzzyFilterSlash(items, query, getText) {
  const tokens = query.trim().toLowerCase().split(/[\s/]+/).filter(Boolean);
  if (tokens.length === 0) return [...items];
  const scored = [];
  for (const item of items) {
    const textLower = getText(item).toLowerCase();
    let total = 0;
    let ok = true;
    for (const tok of tokens) {
      const s = fuzzyScoreQuery(tok, textLower);
      if (s === null) {
        ok = false;
        break;
      }
      total += s;
    }
    if (ok) scored.push({ item, score: total });
  }
  scored.sort((a, b) => a.score - b.score);
  return scored.map((entry) => entry.item);
}
function splitModelThinkingSuffix(pattern) {
  const idx = pattern.lastIndexOf(":");
  if (idx <= 0) return { base: pattern };
  const suffix = pattern.slice(idx + 1).trim();
  if (!THINKING_LEVEL_SUFFIXES.has(suffix)) return { base: pattern };
  return { base: pattern.slice(0, idx), thinkingLevel: suffix };
}
function globMatchesModel(value, pattern) {
  if (!pattern.includes("*") && !pattern.includes("?")) {
    return value.toLowerCase() === pattern.toLowerCase();
  }
  const escaped = pattern.replace(/[.+^${}()|[\]\\]/g, "\\$&").replace(/\*/g, ".*").replace(/\?/g, ".");
  return new RegExp(`^${escaped}$`, "i").test(value);
}
function resolveModelScopeFallback(patterns, available) {
  const resolved = [];
  const seen = /* @__PURE__ */ new Set();
  for (const pattern of patterns) {
    const { base, thinkingLevel } = splitModelThinkingSuffix(pattern.trim());
    if (!base) continue;
    for (const model of available) {
      const ref = `${model.provider}/${model.id}`;
      if (seen.has(ref)) continue;
      if (globMatchesModel(ref, base) || globMatchesModel(model.id, base)) {
        seen.add(ref);
        resolved.push({ model, ...thinkingLevel ? { thinkingLevel } : {} });
      }
    }
  }
  return resolved;
}
var UnsupportedControlOpError = class extends Error {
  code = "UNSUPPORTED_MESSAGE";
  constructor(op) {
    super(`Unsupported native-host control operation: "${op}"`);
    this.name = "UnsupportedControlOpError";
  }
};
function resolvePairedPiModuleUrl(relPath, baseUrl = import.meta.url) {
  const candidates = [
    new URL(`../@earendil-works/pi-coding-agent/dist/${relPath}`, baseUrl),
    new URL(`../../../node_modules/@earendil-works/pi-coding-agent/dist/${relPath}`, baseUrl)
  ];
  for (const url of candidates) {
    if (existsSync5(fileURLToPath2(url))) return url.href;
  }
  return void 0;
}
function resolvePairedPiNativeHostUrl(baseUrl = import.meta.url) {
  return resolvePairedPiModuleUrl("modes/native-host/index.js", baseUrl);
}
async function loadPiHeadlessModule() {
  const headlessUrl = resolvePairedPiModuleUrl("headless.js", import.meta.url);
  if (headlessUrl) {
    const mod2 = await import(headlessUrl);
    if (typeof mod2.bootstrapNativeHostRuntime === "function") return mod2;
  }
  try {
    const mod2 = await import("@earendil-works/pi-coding-agent/headless");
    if (typeof mod2.bootstrapNativeHostRuntime === "function") return mod2;
  } catch {
  }
  const pairedUrl = resolvePairedPiNativeHostUrl(import.meta.url);
  const specifier = pairedUrl ?? "@earendil-works/pi-coding-agent/native-host";
  const mod = await import(specifier);
  if (typeof mod.bootstrapNativeHostRuntime !== "function") {
    throw new Error(`Paired Pi native-host module missing bootstrapNativeHostRuntime: ${specifier}`);
  }
  return mod;
}
function firstLinePreview(text, maxChars) {
  if (!text) return "";
  const line = text.trim().split(/\r?\n/, 1)[0]?.trim() ?? "";
  if (line.length <= maxChars) return line;
  return `${line.slice(0, Math.max(1, maxChars - 1))}\u2026`;
}
function toEpochMs(value) {
  if (value instanceof Date) return value.getTime();
  if (typeof value === "number" && Number.isFinite(value)) return value;
  if (typeof value === "string") {
    const parsed = Date.parse(value);
    return Number.isFinite(parsed) ? parsed : 0;
  }
  return 0;
}
async function deleteSessionFileOnDisk(sessionPath) {
  const trashArgs = sessionPath.startsWith("-") ? ["--", sessionPath] : [sessionPath];
  const trashRes = spawnSync("trash", trashArgs, { encoding: "utf-8" });
  if (trashRes.status === 0 || !existsSync5(sessionPath)) return;
  await unlink(sessionPath);
}
async function renameSessionFileOnDisk(sessionPath, name) {
  let parentId = null;
  try {
    const raw = await readFile(sessionPath, "utf8");
    const lines = raw.trimEnd().split("\n");
    for (let i = lines.length - 1; i >= 0; i--) {
      const line = lines[i]?.trim();
      if (!line) continue;
      const parsed = JSON.parse(line);
      if (parsed.type !== "session" && typeof parsed.id === "string" && parsed.id.length > 0) {
        parentId = parsed.id;
        break;
      }
    }
  } catch {
  }
  const entry = {
    type: "session_info",
    id: randomUUID5().slice(0, 8),
    parentId,
    timestamp: (/* @__PURE__ */ new Date()).toISOString(),
    name: name.trim()
  };
  await appendFile(sessionPath, `${JSON.stringify(entry)}
`, "utf8");
}
function encodeBootResumeMeta(s, resolvedCwd) {
  const preview = firstLinePreview(s.firstMessage, 72);
  const payload = {
    m: s.messageCount,
    t: toEpochMs(s.modified),
    l: !s.cwd || path5.resolve(s.cwd) === resolvedCwd
  };
  if (s.name?.trim()) payload.n = s.name.trim();
  if (preview) payload.p = preview;
  if (s.cwd) payload.c = s.cwd;
  if (s.parentSessionPath) payload.r = s.parentSessionPath;
  return JSON.stringify(payload);
}
function createBootPrompter(ctx, listSessions, listAllSessions, onBootCancelled) {
  return {
    createProjectTrustContext({ cwd }) {
      return {
        cwd,
        mode: "native-ui",
        hasUI: true,
        ui: {
          select: async (title, options) => {
            const reply = await ctx.requestBootDecision({
              kind: "trust",
              cwd,
              title,
              blockedKind: "permission",
              options: options.map((label, idx) => ({ id: String(idx), label }))
            });
            if (!reply.accepted || reply.choiceId === void 0) return void 0;
            return options[Number(reply.choiceId)];
          },
          confirm: async (title, message) => {
            const reply = await ctx.requestBootDecision({
              kind: "trust",
              cwd,
              title,
              message,
              blockedKind: "permission",
              options: [
                { id: "allow", label: "Allow" },
                { id: "deny", label: "Deny" }
              ]
            });
            return reply.accepted && reply.choiceId === "allow";
          },
          input: async () => void 0,
          notify: (message, type) => {
            ctx.uiContext.notify(message, type ?? "info");
          }
        }
      };
    },
    confirmCrossProjectFork: async (sourceCwd, _sourcePath, currentCwd) => {
      const reply = await ctx.requestBootDecision({
        kind: "cross_project_session",
        cwd: currentCwd,
        title: `Fork session from ${sourceCwd}?`,
        options: [
          { id: "fork", label: "Fork into current directory" },
          { id: "cancel", label: "Cancel" }
        ]
      });
      return reply.accepted && reply.choiceId === "fork";
    },
    resolveMissingSessionCwd: async (issue) => {
      const reply = await ctx.requestBootDecision({
        kind: "missing_cwd",
        cwd: issue.fallbackCwd,
        title: `Session directory missing: ${issue.sessionCwd}`,
        options: [
          { id: "continue", label: `Continue in ${issue.fallbackCwd}` },
          { id: "fork", label: `Fork into ${issue.fallbackCwd}` },
          { id: "cancel", label: "Cancel" }
        ]
      });
      if (!reply.accepted) return void 0;
      if (reply.choiceId === "continue" || reply.choiceId === "fork") return reply.choiceId;
      return void 0;
    },
    selectResumeSession: async (cwd, sessionDir) => {
      const resolvedCwd = path5.resolve(cwd);
      let scope = "local";
      let localSessions = listSessions ? [...await listSessions(cwd, sessionDir)] : [];
      let allSessions;
      if (localSessions.length === 0 && !listAllSessions) {
        ctx.uiContext.notify("No sessions found to resume", "warning");
        onBootCancelled?.("No sessions found to resume");
        return void 0;
      }
      let pageStarts = [0];
      let pageIdx = 0;
      for (; ; ) {
        const sessions = scope === "all" ? allSessions ?? localSessions : localSessions;
        const start = pageStarts[pageIdx] ?? 0;
        const options = [];
        let usedBytes = 0;
        const budget = RESUME_PAGE_MAX_BYTES - 1024;
        if (pageIdx > 0) {
          const prevOpt = { id: `__prev__:${pageIdx - 1}`, label: "\u2190 Previous sessions" };
          options.push(prevOpt);
          usedBytes += Buffer.byteLength(JSON.stringify(prevOpt), "utf8") + 2;
        }
        let nextStart = start;
        while (nextStart < sessions.length) {
          const s = sessions[nextStart];
          const name = s.name?.trim();
          const preview = firstLinePreview(s.firstMessage, 72);
          const description = encodeBootResumeMeta(s, resolvedCwd);
          const opt = { id: s.path, label: name || preview || s.id, description };
          const itemBytes = Buffer.byteLength(JSON.stringify(opt), "utf8") + 2;
          if (nextStart > start && usedBytes + itemBytes > budget) break;
          options.push(opt);
          usedBytes += itemBytes;
          nextStart += 1;
        }
        if (nextStart < sessions.length) {
          options.push({
            id: `__more__:${nextStart}`,
            label: `More sessions (${sessions.length - nextStart} remaining) \u2192`,
            description: `Showing ${start + 1}-${nextStart} of ${sessions.length}`
          });
        }
        const reply = await ctx.requestBootDecision({
          kind: "resume",
          cwd,
          title: sessions.length > nextStart || pageIdx > 0 ? `Resume session (${start + 1}-${nextStart} of ${sessions.length})` : "Resume session",
          message: `scope:${scope}`,
          options
        });
        if (!reply.accepted || !reply.choiceId) {
          onBootCancelled?.("No session selected");
          return void 0;
        }
        if (reply.choiceId === "__scope__:all" && listAllSessions) {
          scope = "all";
          allSessions ??= [...await listAllSessions(cwd, sessionDir)];
          pageStarts = [0];
          pageIdx = 0;
          continue;
        }
        if (reply.choiceId === "__scope__:local") {
          scope = "local";
          pageStarts = [0];
          pageIdx = 0;
          continue;
        }
        if (reply.choiceId.startsWith("__delete__:")) {
          const targetPath = reply.choiceId.slice("__delete__:".length);
          try {
            await deleteSessionFileOnDisk(targetPath);
            localSessions = localSessions.filter((s) => s.path !== targetPath);
            if (allSessions) allSessions = allSessions.filter((s) => s.path !== targetPath);
          } catch (err) {
            ctx.uiContext.notify(err instanceof Error ? err.message : String(err), "error");
          }
          pageStarts = [0];
          pageIdx = 0;
          continue;
        }
        if (reply.choiceId.startsWith("__more__:")) {
          const nextOff = Number(reply.choiceId.slice("__more__:".length));
          if (!Number.isInteger(nextOff) || nextOff <= start || nextOff >= sessions.length) return void 0;
          pageIdx += 1;
          pageStarts[pageIdx] = nextOff;
          continue;
        }
        if (reply.choiceId.startsWith("__prev__:")) {
          const prevPage = Number(reply.choiceId.slice("__prev__:".length));
          if (!Number.isInteger(prevPage) || prevPage < 0 || prevPage >= pageIdx) return void 0;
          pageIdx = prevPage;
          continue;
        }
        return reply.choiceId;
      }
    }
  };
}
function adaptSessionManager(getSm, resolveLiveId) {
  return {
    getSessionId: () => getSm().getSessionId(),
    getLeafId: () => getSm().getLeafId(),
    getCwd: () => getSm().getCwd?.(),
    getEntryMetadata: (id) => getSm().getEntryMetadata(id),
    getEntriesMetadata: () => getSm().getEntriesMetadata(),
    getBranchMetadata: (fromId) => getSm().getBranchMetadata(fromId),
    getActiveWindowBranch: (fromId) => getSm().getActiveWindowBranch?.(fromId ?? void 0),
    getRawLineByteLength: (id) => getSm().getRawLineByteLength?.(id),
    readRawLineSlice: (id, off, max) => getSm().readRawLineSlice?.(id, off, max),
    getEntryForScan: (id) => getSm().getEntryForScan?.(id),
    getEntry: (id) => getSm().getEntry?.(id),
    getLabel: (id) => getSm().getLabel?.(id),
    getStoreGeneration: () => getSm().getStoreGeneration?.() ?? 0,
    getBranchViewEpoch: () => getSm().getBranchViewEpoch?.() ?? 0,
    onEntryAppended(listener) {
      const sm = getSm();
      if (!sm.onEntryAppended) return () => {
      };
      return sm.onEntryAppended((ev) => {
        const liveId = resolveLiveId?.(ev.entry, ev.clientSubmissionId);
        listener({
          entryId: ev.entry.id,
          parentId: ev.entry.parentId ?? null,
          entryType: ev.entry.type,
          durability: ev.durability,
          ...liveId !== void 0 ? { liveId } : {},
          message: ev.entry.message
        });
      });
    }
  };
}
async function loadPromptImages(req) {
  const extra = req;
  const refs = req.images ?? extra.attachments;
  if (!Array.isArray(refs) || refs.length === 0) return void 0;
  const validRefs = refs.filter((ref) => Boolean(ref?.path));
  if (validRefs.length === 0) return void 0;
  return Promise.all(
    validRefs.map(async (ref) => {
      const bytes = await readFile(ref.path);
      return {
        type: "image",
        data: bytes.toString("base64"),
        mimeType: ref.mimeType || "image/png"
      };
    })
  );
}
function extractOpParams(payload) {
  const data = payload ?? {};
  if (data.params && typeof data.params === "object") {
    return { ...data, ...data.params };
  }
  return data;
}
async function resolveAvailableModels(modelRuntime) {
  if (!modelRuntime) return [];
  await modelRuntime.ensureAllBuiltinsLoaded?.();
  if (typeof modelRuntime.getAvailable === "function") {
    try {
      return await modelRuntime.getAvailable();
    } catch {
      if (typeof modelRuntime.getAvailableSnapshot === "function") {
        return modelRuntime.getAvailableSnapshot();
      }
      return [];
    }
  }
  if (typeof modelRuntime.getAvailableSnapshot === "function") {
    return modelRuntime.getAvailableSnapshot();
  }
  if (typeof modelRuntime.getAllModels === "function") {
    return modelRuntime.getAllModels();
  }
  return [];
}
function readHostSettings(sm) {
  const out = {};
  const setIf = (key, val) => {
    if (typeof val === "boolean" || typeof val === "string" || typeof val === "number" && Number.isFinite(val)) {
      out[key] = val;
    }
  };
  setIf("compactionEnabled", sm.getCompactionEnabled?.());
  setIf("retryEnabled", sm.getRetryEnabled?.());
  setIf("hideThinkingBlock", sm.getHideThinkingBlock?.());
  setIf("showImages", sm.getShowImages?.());
  setIf("imageAutoResize", sm.getImageAutoResize?.());
  setIf("blockImages", sm.getBlockImages?.());
  setIf("enableSkillCommands", sm.getEnableSkillCommands?.());
  setIf("fullscreenCopyOnSelect", sm.getFullscreenCopyOnSelect?.());
  const explicitHwCursor = sm.getSettings?.()?.showHardwareCursor;
  if (typeof explicitHwCursor === "boolean") setIf("showHardwareCursor", explicitHwCursor);
  else if (process.env.PI_HARDWARE_CURSOR === "1" || !sm.getSettings && sm.getShowHardwareCursor?.()) {
    setIf("showHardwareCursor", true);
  }
  setIf("editorPaddingX", sm.getEditorPaddingX?.());
  setIf("autocompleteMaxVisible", sm.getAutocompleteMaxVisible?.());
  setIf("doubleEscapeAction", sm.getDoubleEscapeAction?.());
  setIf("theme", sm.getTheme?.());
  setIf("steeringMode", sm.getSteeringMode?.());
  setIf("followUpMode", sm.getFollowUpMode?.());
  setIf("externalEditor", sm.getExternalEditor?.());
  if (Object.keys(out).length === 0 && sm.getSettings) {
    for (const [k, v] of Object.entries(sm.getSettings())) setIf(k, v);
  }
  return out;
}
async function applyHostSettingsPatch(sm, patch) {
  for (const [key, val] of Object.entries(patch)) {
    if (key === "compactionEnabled" && typeof val === "boolean") sm.setCompactionEnabled?.(val);
    else if (key === "retryEnabled" && typeof val === "boolean") sm.setRetryEnabled?.(val);
    else if (key === "hideThinkingBlock" && typeof val === "boolean") sm.setHideThinkingBlock?.(val);
    else if (key === "showImages" && typeof val === "boolean") sm.setShowImages?.(val);
    else if (key === "imageAutoResize" && typeof val === "boolean") sm.setImageAutoResize?.(val);
    else if (key === "blockImages" && typeof val === "boolean") sm.setBlockImages?.(val);
    else if (key === "enableSkillCommands" && typeof val === "boolean") sm.setEnableSkillCommands?.(val);
    else if (key === "fullscreenCopyOnSelect" && typeof val === "boolean") sm.setFullscreenCopyOnSelect?.(val);
    else if (key === "showHardwareCursor" && typeof val === "boolean") sm.setShowHardwareCursor?.(val);
    else if (key === "editorPaddingX" && typeof val === "number") sm.setEditorPaddingX?.(val);
    else if (key === "autocompleteMaxVisible" && typeof val === "number") sm.setAutocompleteMaxVisible?.(val);
    else if (key === "doubleEscapeAction" && typeof val === "string") sm.setDoubleEscapeAction?.(val);
    else if (key === "theme" && typeof val === "string") sm.setTheme?.(val);
    else if (key === "steeringMode" && typeof val === "string") sm.setSteeringMode?.(val);
    else if (key === "followUpMode" && typeof val === "string") sm.setFollowUpMode?.(val);
    else if (key === "externalEditor" && typeof val === "string") sm.setExternalEditor?.(val);
    else if (key === "ui.thinkingMode" && typeof val === "string") sm.setHideThinkingBlock?.(val === "hidden");
    else if (key === "ui.scrollbar" && typeof val === "string") sm.setFullscreenScrollbar?.(val);
    else if (!key.startsWith("ui.") && !key.startsWith("footer.")) sm.applyOverrides?.({ [key]: val });
  }
  await sm.flush?.();
}
function serializeModelChoice(m, current) {
  const isCurrent = Boolean(current && current.provider === m.provider && current.id === m.id);
  return {
    provider: m.provider,
    modelId: m.id,
    displayName: m.name ?? m.id,
    ...typeof m.contextWindow === "number" ? { contextWindow: m.contextWindow } : {},
    ...typeof m.reasoning === "boolean" ? { reasoning: m.reasoning } : {},
    ...m.cost ? { cost: m.cost } : {},
    ...typeof m.cost?.input === "number" ? { inputCostPerM: m.cost.input } : {},
    ...typeof m.cost?.output === "number" ? { outputCostPerM: m.cost.output } : {},
    isCurrent
  };
}
function adaptRuntimeToAdapter(runtime, startupDiagnostics, options = {}) {
  const currentSession = () => runtime.session;
  let currentRunId;
  let runStartedEmittedForId;
  let assistantMsgSeq = 0;
  let currentAssistantLiveId;
  let boundUiContext;
  let compactionInFlight;
  let startupPromptConsumed = false;
  const clearCompactionIndicator = () => {
    boundUiContext?.setStatus("metis:compaction-active", void 0);
    if (currentRunId) {
      boundUiContext?.setWorkingMessage("Working");
      boundUiContext?.setWorkingVisible(true);
    } else {
      boundUiContext?.setWorkingMessage(void 0);
      boundUiContext?.setWorkingVisible(false);
    }
  };
  let retryCountdownTimer;
  const stopRetryTimer = () => {
    if (retryCountdownTimer) {
      clearInterval(retryCountdownTimer);
      retryCountdownTimer = void 0;
    }
  };
  const clearRetryIndicator = () => {
    stopRetryTimer();
    boundUiContext?.setStatus("metis:retry-active", void 0);
    if (currentRunId) {
      boundUiContext?.setWorkingMessage("Working");
      boundUiContext?.setWorkingVisible(true);
    } else {
      boundUiContext?.setWorkingMessage(void 0);
      boundUiContext?.setWorkingVisible(false);
    }
  };
  const startRetryCountdown = (prefix, delayMs) => {
    stopRetryTimer();
    let remainingSec = Math.max(1, Math.ceil(delayMs / 1e3));
    const push = () => {
      boundUiContext?.setStatus("metis:retry-active", "1");
      boundUiContext?.setWorkingMessage(`${prefix} in ${remainingSec}s\u2026`);
      boundUiContext?.setWorkingVisible(true);
    };
    push();
    retryCountdownTimer = setInterval(() => {
      remainingSec = Math.max(0, remainingSec - 1);
      if (remainingSec <= 0) {
        stopRetryTimer();
        return;
      }
      push();
    }, 1e3);
  };
  const pendingAssistantLiveIds = [];
  const pendingClientPrompts = [];
  const sessionPathById = /* @__PURE__ */ new Map();
  const cachedSessionLists = /* @__PURE__ */ new Map();
  let cachedSlashCommands;
  const invalidateSlashCommandCache = () => {
    cachedSlashCommands = void 0;
  };
  const getSlashCommands = (session) => {
    if (cachedSlashCommands && cachedSlashCommands.session === session && cachedSlashCommands.extRunner === session.extensionRunner && cachedSlashCommands.templates === session.promptTemplates && cachedSlashCommands.resourceLoader === session.resourceLoader) {
      return cachedSlashCommands;
    }
    const commands = /* @__PURE__ */ new Map();
    for (const builtin of BUILTIN_SLASH_COMMAND_CATALOG) {
      const desc = formatSlashDescription(builtin.description, builtin.argumentHint);
      commands.set(builtin.name, {
        name: builtin.name,
        lowerName: builtin.name.toLowerCase(),
        ...desc ? { description: desc } : {}
      });
    }
    for (const tpl of session.promptTemplates ?? []) {
      if (tpl.name && !commands.has(tpl.name)) {
        commands.set(tpl.name, {
          name: tpl.name,
          lowerName: tpl.name.toLowerCase(),
          ...tpl.description ? { description: tpl.description } : {}
        });
      }
    }
    for (const extCmd of session.extensionRunner?.getRegisteredCommands?.() ?? []) {
      const name = extCmd.invocationName || extCmd.name;
      if (!name) continue;
      const desc = formatSlashDescription(extCmd.description, extCmd.argumentHint);
      if (!commands.has(name)) {
        commands.set(name, {
          name,
          lowerName: name.toLowerCase(),
          ...desc ? { description: desc } : {},
          ...extCmd.getArgumentCompletions ? { getArgumentCompletions: extCmd.getArgumentCompletions } : {}
        });
      } else if (extCmd.getArgumentCompletions) {
        const existing = commands.get(name);
        existing.getArgumentCompletions = extCmd.getArgumentCompletions;
      }
    }
    for (const skill of session.resourceLoader?.getSkills?.().skills ?? []) {
      const name = `skill:${skill.name}`;
      if (skill.name && !commands.has(name)) {
        commands.set(name, {
          name,
          lowerName: name.toLowerCase(),
          ...skill.description ? { description: skill.description } : {}
        });
      }
    }
    cachedSlashCommands = {
      session,
      extRunner: session.extensionRunner,
      templates: session.promptTemplates,
      resourceLoader: session.resourceLoader,
      commands,
      list: [...commands.values()]
    };
    return cachedSlashCommands;
  };
  const invalidateSessionListCache = () => {
    cachedSessionLists.clear();
    pendingClientPrompts.length = 0;
    invalidateSlashCommandCache();
  };
  const extractUserText = (message) => {
    if (typeof message.content === "string") return message.content;
    if (Array.isArray(message.content)) {
      return message.content.filter((b) => Boolean(b && typeof b === "object")).filter((b) => b.type === "text" && typeof b.text === "string").map((b) => b.text).join("\n");
    }
    return "";
  };
  const removePendingPrompt = (liveId) => {
    if (!liveId) return;
    const idx = pendingClientPrompts.findIndex((p) => p.liveId === liveId);
    if (idx >= 0) pendingClientPrompts.splice(idx, 1);
  };
  const auth = new NativeAuthController({
    getModelRuntime: () => runtime.services.modelRuntime,
    getUiContext: () => boundUiContext,
    getDeviceId: runtime.services.settingsManager.getOrCreateDeviceId ? () => runtime.services.settingsManager.getOrCreateDeviceId() : void 0,
    onAuthenticated: async (providerId) => {
      const session = currentSession();
      const mr = runtime.services.modelRuntime;
      await mr?.refresh?.({ providers: [providerId], signal: AbortSignal.timeout(15e3) }).catch(() => {
      });
      if (!session.model && session.setModel) {
        const available = await resolveAvailableModels(mr);
        const first = available.find((m) => m.provider === providerId);
        if (first) {
          await session.setModel(first);
          return serializeModelChoice(first, first);
        }
      }
      return void 0;
    },
    onAsyncFinish: options.sendAuthResult ? (loginId, ok, result, error) => {
      options.sendAuthResult(
        loginId,
        ok,
        result,
        ok ? void 0 : { code: "AUTH_ERROR", message: error ?? "Authentication failed" }
      );
    } : void 0
  });
  const listAvailableSessions = async (scope, forceRefresh = false, signal) => {
    const lister = scope === "all" ? options.listAllSessions ?? options.listSessions : options.listSessions;
    if (!lister) return [];
    const sm = currentSession().sessionManager;
    const cwd = sm.getCwd?.() ?? process.cwd();
    const dir = sm.getCustomSessionDir ? sm.getCustomSessionDir() : options.sessionDir;
    const key = `${scope}\0${cwd}\0${dir ?? ""}`;
    const now = Date.now();
    const cached = cachedSessionLists.get(key);
    if (!forceRefresh && cached && cached.expiresAt > now) {
      return cached.sessions;
    }
    const sessions = await lister(cwd, dir, signal);
    cachedSessionLists.set(key, { expiresAt: now + 3e4, sessions });
    for (const s of sessions) {
      sessionPathById.set(s.id, s.path);
      sessionPathById.set(s.path, s.path);
    }
    return sessions;
  };
  let pendingPromptStarter;
  const startPromptRun = (text, images, expandTemplates, streamingBehavior, submitLiveId) => {
    const session = currentSession();
    const candidateRunId = `run-${randomUUID5().slice(0, 8)}`;
    let settled = false;
    let startedRun = false;
    if (submitLiveId) {
      pendingClientPrompts.push({ liveId: submitLiveId, text });
    }
    let resolveAck;
    const ack = new Promise((resolve2) => {
      resolveAck = resolve2;
    });
    const finishPreflight = (result) => {
      if (settled) return;
      settled = true;
      if (pendingPromptStarter === finishPreflight) pendingPromptStarter = void 0;
      if (result === "handled") {
        removePendingPrompt(submitLiveId);
        resolveAck({ disposition: result });
      } else if (result === "started") {
        startedRun = true;
        currentRunId = candidateRunId;
        resolveAck({ disposition: "started", runId: candidateRunId });
      } else {
        resolveAck({ disposition: result });
      }
    };
    pendingPromptStarter = finishPreflight;
    const promptOptions = {
      ...images && images.length > 0 ? { images } : {},
      ...expandTemplates !== void 0 ? { expandPromptTemplates: expandTemplates } : {},
      ...streamingBehavior ? { streamingBehavior } : {},
      ...submitLiveId ? { clientSubmissionId: submitLiveId } : {},
      preflightResult: finishPreflight
    };
    const done = Promise.resolve().then(() => session.prompt(text, promptOptions)).then(() => {
      if (!settled) {
        finishPreflight("started");
      }
    }).catch((error) => {
      const message = error instanceof Error ? error.message : String(error);
      if (!settled) {
        settled = true;
        if (pendingPromptStarter === finishPreflight) pendingPromptStarter = void 0;
        removePendingPrompt(submitLiveId);
        resolveAck({ disposition: "error", error: message });
        return;
      }
      if (!startedRun || currentRunId !== candidateRunId) return;
      currentRunId = void 0;
      runStartedEmittedForId = void 0;
      assistantMsgSeq = 0;
      currentAssistantLiveId = void 0;
      pendingAssistantLiveIds.length = 0;
      emitEvent({
        type: "agent_settled",
        runId: candidateRunId,
        aborted: false,
        error: message
      });
    });
    return { ack, done };
  };
  const allocateAssistantLiveId = () => {
    currentRunId = currentRunId ?? `run-${randomUUID5().slice(0, 8)}`;
    assistantMsgSeq += 1;
    const liveId = `${currentRunId}:msg:${assistantMsgSeq}`;
    currentAssistantLiveId = liveId;
    pendingAssistantLiveIds.push(liveId);
    return liveId;
  };
  const resolveLiveId = (entry, clientSubmissionId) => {
    if (clientSubmissionId) {
      removePendingPrompt(clientSubmissionId);
      return clientSubmissionId;
    }
    if (entry.type === "custom_message" && entry.display !== false) {
      const customType = typeof entry.customType === "string" && entry.customType ? entry.customType : "custom";
      return `external-custom:${customType}`;
    }
    if (entry.type !== "message" || !entry.message || typeof entry.message !== "object") return void 0;
    const msg = entry.message;
    if (msg.role === "user") {
      const entryText = extractUserText(msg).trim();
      let idx = pendingClientPrompts.findIndex((p) => {
        const raw = p.text.trim();
        return raw === entryText || raw.length > 0 && entryText.startsWith(`${raw}

`);
      });
      if (idx < 0 && entryText.length > 0) {
        idx = pendingClientPrompts.findIndex((p) => p.text.trimStart().startsWith("/"));
      }
      if (idx >= 0) {
        return pendingClientPrompts.splice(idx, 1)[0].liveId;
      }
      return `external-user:${entry.id}`;
    }
    if (msg.role === "assistant") {
      const liveId = pendingAssistantLiveIds.shift();
      if (liveId && currentAssistantLiveId === liveId) {
        currentAssistantLiveId = void 0;
      }
      return liveId;
    }
    if (msg.role === "toolResult" && typeof msg.toolCallId === "string" && msg.toolCallId.length > 0) {
      return msg.toolCallId;
    }
    return void 0;
  };
  const boundSessions = /* @__PURE__ */ new WeakSet();
  let lastScopedSnapshot;
  const resolveActiveScopedModels = async (session, available) => {
    const activeScoped = session.scopedModels ?? [];
    if (activeScoped.length > 0) return { hasScope: true, entries: activeScoped };
    const enabledPatterns = runtime.services.settingsManager.getEnabledModels?.();
    if (!enabledPatterns || enabledPatterns.length === 0) return { hasScope: false, entries: [] };
    if (options.resolveModelScope && runtime.services.modelRuntime) {
      const res = await options.resolveModelScope(enabledPatterns, runtime.services.modelRuntime);
      return { hasScope: true, entries: res.scopedModels };
    }
    return { hasScope: true, entries: resolveModelScopeFallback(enabledPatterns, available) };
  };
  const listeners = /* @__PURE__ */ new Set();
  const emitEvent = (event) => {
    for (const listener of listeners) listener(event);
  };
  const themeSearchDirs = [];
  if (options.agentDir) themeSearchDirs.push(path5.join(options.agentDir, "themes"));
  const piThemeUrl = resolvePairedPiModuleUrl("modes/interactive/theme/dark.json", import.meta.url);
  if (piThemeUrl) themeSearchDirs.push(path5.dirname(fileURLToPath2(piThemeUrl)));
  const findToolArgsFromSession = (toolCallId) => {
    const sm = currentSession().sessionManager;
    const branch = sm.getBranchMetadata?.() ?? sm.getEntriesMetadata?.() ?? [];
    for (let i = branch.length - 1; i >= 0 && i >= branch.length - 200; i--) {
      const meta = branch[i];
      if (!meta || meta.type !== "message" || meta.message?.role !== "assistant" || typeof meta.id !== "string") {
        continue;
      }
      const raw = sm.getEntryForScan?.(meta.id) ?? sm.getEntry?.(meta.id);
      const content = raw?.message?.content;
      if (!Array.isArray(content)) continue;
      for (const block of content) {
        if (block && typeof block === "object" && block.type === "toolCall" && block.id === toolCallId) {
          return block.arguments ?? {};
        }
      }
    }
    return void 0;
  };
  const extRender = options.uiController && options.bridges ? new ExtensionRenderHost({
    getRunner: () => currentSession().extensionRunner,
    getCwd: () => currentSession().sessionManager.getCwd?.() ?? process.cwd(),
    getThemeName: () => runtime.services.settingsManager.getTheme?.(),
    getEntryById: (entryId) => {
      const sm = currentSession().sessionManager;
      return sm.getEntryForScan?.(entryId) ?? sm.getEntry?.(entryId);
    },
    findToolArgs: findToolArgsFromSession,
    themeSearchDirs,
    ui: options.uiController.context,
    uiBridge: options.uiController.uiBridge,
    bridges: options.bridges
  }) : void 0;
  if (extRender && options.uiController) {
    options.uiController.attachExtensionAdapter({
      getTheme: () => extRender.currentTheme,
      getThemeByName: (name) => extRender.getThemeByName(name),
      listThemes: () => extRender.listThemes(),
      setComponentWidget: (key, factory, placement) => extRender.setComponentWidget(key, factory, placement),
      openCustomOverlay: (factory, opts) => extRender.openCustomOverlay(factory, opts),
      addAutocompleteProvider: (factory) => extRender.addAutocompleteProvider(factory),
      getToolsExpanded: () => extRender.isToolsExpanded,
      setToolsExpanded: (expanded) => extRender.setToolsExpanded(expanded)
    });
  }
  const reloadSession = async (target) => {
    const gen = options.uiController?.markTransitionStart();
    await target.reload?.({
      beforeSessionStart: () => {
        if (gen !== void 0) options.uiController?.clearTrackedUiBefore(gen);
      }
    });
  };
  const ensureBound = async (target, uiContext, mode, uiCapabilities) => {
    if (boundSessions.has(target)) return;
    boundSessions.add(target);
    await target.bindExtensions({ uiContext, mode, uiCapabilities });
  };
  return {
    sessionManager: adaptSessionManager(() => currentSession().sessionManager, resolveLiveId),
    get hasModel() {
      return Boolean(currentSession().model);
    },
    get projectTrusted() {
      return Boolean(runtime.services.settingsManager.isProjectTrusted?.() ?? true);
    },
    diagnostics: startupDiagnostics,
    subscribe(listener) {
      listeners.add(listener);
      let lastAssistantStopReason;
      let lastAssistantError;
      const toolStartTimes = /* @__PURE__ */ new Map();
      const nonEmptyString = (v) => typeof v === "string" && v ? v : void 0;
      const unsub = currentSession().subscribe((ev) => {
        const type = String(ev.type ?? "");
        if (type === "agent_start") {
          lastAssistantStopReason = void 0;
          lastAssistantError = void 0;
          if (!currentRunId) {
            if (pendingPromptStarter) {
              pendingPromptStarter("started");
            }
            currentRunId = currentRunId ?? `run-${randomUUID5().slice(0, 8)}`;
          }
          if (runStartedEmittedForId !== currentRunId) {
            runStartedEmittedForId = currentRunId;
            assistantMsgSeq = 0;
            currentAssistantLiveId = void 0;
            pendingAssistantLiveIds.length = 0;
            listener({ type: "agent_start", runId: currentRunId });
          } else {
            currentAssistantLiveId = void 0;
          }
        } else if (type === "message_start") {
          const msg = ev.message;
          if (msg?.role === "assistant") {
            lastAssistantStopReason = void 0;
            lastAssistantError = void 0;
            const liveId = allocateAssistantLiveId();
            listener({ type: "message_start", runId: currentRunId, liveId, role: "assistant" });
          }
        } else if (type === "message_end") {
          const msg = ev.message;
          if (msg?.role === "assistant") {
            const stopReason = typeof msg.stopReason === "string" && msg.stopReason ? msg.stopReason : void 0;
            const errorMessage = typeof msg.errorMessage === "string" && msg.errorMessage ? msg.errorMessage : void 0;
            lastAssistantStopReason = stopReason;
            lastAssistantError = stopReason === "error" || errorMessage && stopReason !== "aborted" ? errorMessage ?? "Assistant request failed" : void 0;
          }
        } else if (type === "message_update") {
          const ame = ev.assistantMessageEvent;
          const ameType = ame?.type;
          if (ame && (ameType === "text_delta" || ameType === "thinking_delta") && typeof ame.delta === "string") {
            const liveId = currentAssistantLiveId ?? allocateAssistantLiveId();
            listener({
              type: "message_update",
              runId: currentRunId,
              liveId,
              partId: String(ame.contentIndex ?? 0),
              blockKind: ameType === "thinking_delta" ? "thinking" : "text",
              delta: ame.delta
            });
          } else if (ame && ameType === "toolcall_delta") {
            if (typeof ame.delta === "string" && ame.delta.length > 0) {
              listener({
                type: "message_update",
                runId: currentRunId,
                liveId: currentAssistantLiveId,
                blockKind: "toolcall",
                toolcallDeltaChars: ame.delta.length
              });
            }
            const idx = typeof ame.contentIndex === "number" ? ame.contentIndex : -1;
            const tc = idx >= 0 ? ame.partial?.content?.[idx] : void 0;
            const tcName = typeof tc?.name === "string" ? tc.name : "";
            const tcId = typeof tc?.id === "string" && tc.id ? tc.id : idx >= 0 ? `tc-live-${idx}` : "";
            const lowerTc = tcName.toLowerCase();
            if (tcId && (lowerTc === "write" || lowerTc === "codemode")) {
              const args = tc?.arguments;
              const livePreview = extractToolLivePreview(tcName, args);
              const argsSummary = summarizeToolArgsFor(tcName, args);
              if (livePreview || argsSummary) {
                listener({
                  type: "tool_args_received",
                  runId: currentRunId,
                  toolCallId: tcId,
                  toolName: tcName,
                  ...argsSummary ? { argsSummary } : {}
                });
                if (livePreview) {
                  listener({
                    type: "tool_execution_update",
                    runId: currentRunId,
                    toolCallId: tcId,
                    toolName: tcName,
                    previewText: livePreview
                  });
                }
              }
            }
          } else if (ame && (ameType === "thinking_start" || ameType === "thinking_end" || ameType === "text_start" || ameType === "text_end" || ameType === "toolcall_start" || ameType === "toolcall_end")) {
            listener({
              type: "message_update",
              runId: currentRunId,
              liveId: currentAssistantLiveId,
              assistantMessageEvent: ame,
              message: ev.message
            });
          }
        } else if (type === "tool_execution_start") {
          const toolCallId = String(ev.toolCallId ?? "");
          const parentToolCallId = nonEmptyString(ev.parentToolCallId);
          if (toolCallId) toolStartTimes.set(toolCallId, Date.now());
          listener({
            type: "tool_execution_start",
            runId: currentRunId,
            toolCallId,
            ...parentToolCallId ? { parentToolCallId } : {},
            toolName: String(ev.toolName ?? ""),
            args: ev.args
          });
        } else if (type === "tool_execution_update") {
          const parentToolCallId = nonEmptyString(ev.parentToolCallId);
          const toolName = nonEmptyString(ev.toolName);
          listener({
            type: "tool_execution_update",
            runId: currentRunId,
            toolCallId: String(ev.toolCallId ?? ""),
            ...parentToolCallId ? { parentToolCallId } : {},
            ...toolName ? { toolName } : {},
            partialResult: ev.partialResult
          });
        } else if (type === "tool_execution_end") {
          const toolCallId = String(ev.toolCallId ?? "");
          const parentToolCallId = nonEmptyString(ev.parentToolCallId);
          const startedAt = toolCallId ? toolStartTimes.get(toolCallId) : void 0;
          if (toolCallId) toolStartTimes.delete(toolCallId);
          const durationMs = typeof ev.durationMs === "number" && Number.isFinite(ev.durationMs) ? Math.max(0, Math.round(ev.durationMs)) : startedAt !== void 0 ? Math.max(0, Date.now() - startedAt) : void 0;
          listener({
            type: "tool_execution_end",
            runId: currentRunId,
            toolCallId,
            ...parentToolCallId ? { parentToolCallId } : {},
            toolName: String(ev.toolName ?? ""),
            isError: Boolean(ev.isError),
            result: ev.result,
            ...durationMs !== void 0 ? { durationMs } : {}
          });
        } else if (type === "turn_end") {
          listener({
            type: "turn_end",
            messages: Array.isArray(ev.messages) ? ev.messages : void 0,
            toolResults: Array.isArray(ev.toolResults) ? ev.toolResults : void 0
          });
        } else if (type === "agent_end") {
          listener({
            type: "agent_end",
            messages: Array.isArray(ev.messages) ? ev.messages : void 0,
            willRetry: Boolean(ev.willRetry)
          });
        } else if (type === "queue_update") {
          listener({
            type: "queue_update",
            steering: Array.isArray(ev.steering) ? ev.steering.map(String) : [],
            followUp: Array.isArray(ev.followUp) ? ev.followUp.map(String) : []
          });
        } else if (type === "agent_settled") {
          const settledRunId = currentRunId;
          const aborted = Boolean(ev.aborted);
          const stopReason = typeof ev.stopReason === "string" ? ev.stopReason : lastAssistantStopReason;
          const error = typeof ev.error === "string" ? ev.error : !aborted && stopReason !== "aborted" ? lastAssistantError : void 0;
          currentRunId = void 0;
          runStartedEmittedForId = void 0;
          assistantMsgSeq = 0;
          toolStartTimes.clear();
          currentAssistantLiveId = void 0;
          pendingAssistantLiveIds.length = 0;
          lastAssistantStopReason = void 0;
          lastAssistantError = void 0;
          listener({
            type: "agent_settled",
            runId: settledRunId,
            aborted,
            willRetry: Boolean(ev.willRetry),
            ...stopReason ? { stopReason } : {},
            ...error ? { error } : {}
          });
        } else if (type === "compaction_start") {
          const reason = typeof ev.reason === "string" ? ev.reason : "manual";
          const label = reason === "overflow" ? "Context overflow detected, Auto-compacting\u2026" : reason === "manual" ? "Compacting context\u2026" : "Auto-compacting\u2026";
          boundUiContext?.setStatus("metis:compaction-active", "1");
          boundUiContext?.setWorkingMessage(label);
          boundUiContext?.setWorkingVisible(true);
        } else if (type === "compaction_end") {
          clearCompactionIndicator();
          const reason = typeof ev.reason === "string" ? ev.reason : "manual";
          if (ev.aborted) {
            boundUiContext?.notify(
              reason === "manual" ? "Compaction cancelled" : "Auto-compaction cancelled",
              "warning"
            );
          } else if (typeof ev.errorMessage === "string" && ev.errorMessage.trim().length > 0) {
            boundUiContext?.notify(ev.errorMessage, "error");
          } else if (ev.result && typeof ev.result === "object") {
            const resObj = ev.result;
            const usage = resObj.usage;
            if (usage && typeof usage === "object") {
              const total = (typeof usage.totalTokens === "number" ? usage.totalTokens : 0) || (typeof usage.input === "number" ? usage.input : 0) + (typeof usage.output === "number" ? usage.output : 0) + (typeof usage.cacheRead === "number" ? usage.cacheRead : 0) + (typeof usage.cacheWrite === "number" ? usage.cacheWrite : 0);
              const costObj = usage.cost;
              const costTotal = typeof costObj?.total === "number" ? costObj.total : 0;
              if (total > 0) {
                const costPart = costTotal > 0 ? ` (~$${costTotal.toFixed(4)})` : "";
                boundUiContext?.notify(
                  `Compaction: ${total.toLocaleString("en-US")} tokens billed${costPart}`,
                  "info"
                );
              }
            }
          }
        } else if (type === "auto_retry_start") {
          const attempt = typeof ev.attempt === "number" ? ev.attempt : 1;
          const maxAttempts = typeof ev.maxAttempts === "number" ? ev.maxAttempts : 3;
          const delayMs = typeof ev.delayMs === "number" ? ev.delayMs : 1e3;
          startRetryCountdown(`Retrying (${attempt}/${maxAttempts})`, delayMs);
        } else if (type === "auto_retry_end") {
          clearRetryIndicator();
          if (ev.success === false) {
            const attempts = typeof ev.attempt === "number" ? ev.attempt : 1;
            const errMsg = typeof ev.finalError === "string" && ev.finalError ? ev.finalError : "Unknown error";
            boundUiContext?.notify(`Retry failed after ${attempts} attempts: ${errMsg}`, "error");
          }
        } else if (type === "summarization_retry_scheduled") {
          const attempt = typeof ev.attempt === "number" ? ev.attempt : 1;
          const maxAttempts = typeof ev.maxAttempts === "number" ? ev.maxAttempts : 3;
          const delayMs = typeof ev.delayMs === "number" ? ev.delayMs : 1e3;
          const label = ev.operation === "branch_summary" ? "Retrying branch summary" : "Retrying compaction";
          startRetryCountdown(`${label} (${attempt}/${maxAttempts})`, delayMs);
        } else if (type === "summarization_retry_attempt_start") {
          const attempt = typeof ev.attempt === "number" ? ev.attempt : 1;
          const maxAttempts = typeof ev.maxAttempts === "number" ? ev.maxAttempts : 3;
          stopRetryTimer();
          const label = ev.operation === "branch_summary" ? `Summarizing branch\u2026 (attempt ${attempt}/${maxAttempts})` : `Compacting context\u2026 (attempt ${attempt}/${maxAttempts})`;
          boundUiContext?.setStatus("metis:compaction-active", "1");
          boundUiContext?.setWorkingMessage(label);
          boundUiContext?.setWorkingVisible(true);
        } else if (type === "summarization_retry_finished") {
          clearCompactionIndicator();
          clearRetryIndicator();
        }
      });
      return () => {
        listeners.delete(listener);
        unsub();
      };
    },
    async bindExtensions(uiContext, mode) {
      boundUiContext = uiContext;
      runtime.setRebindSession?.(async (nextSession) => {
        stopRetryTimer();
        compactionInFlight = void 0;
        currentRunId = void 0;
        runStartedEmittedForId = void 0;
        assistantMsgSeq = 0;
        currentAssistantLiveId = void 0;
        pendingAssistantLiveIds.length = 0;
        invalidateSlashCommandCache();
        await ensureBound(nextSession, uiContext, mode, uiContext.capabilities);
      });
      await ensureBound(currentSession(), uiContext, mode, uiContext.capabilities);
    },
    async onReady() {
      if (startupPromptConsumed || !options.initialPrompt) return;
      startupPromptConsumed = true;
      const runStartup = async (promptText, promptImages) => {
        const { ack, done } = startPromptRun(promptText, promptImages);
        const res = await ack;
        if (res.disposition === "error") {
          boundUiContext?.notify(res.error ?? "Failed to submit startup prompt", "error");
          return;
        }
        await done;
      };
      const { text, images, extraMessages } = options.initialPrompt;
      if (text && text.length > 0 || images && images.length > 0) {
        await runStartup(text ?? "", images);
      }
      for (const msg of extraMessages ?? []) {
        if (msg.length > 0) await runStartup(msg);
      }
    },
    async prompt(req, _signal, requestId) {
      const images = await loadPromptImages(req);
      const reqMode = req.mode;
      const streamingBehavior = reqMode === "steer" ? "steer" : "followUp";
      const submitLiveId = requestId ? `local-${requestId}` : void 0;
      const { ack, done } = startPromptRun(req.text, images, req.expandTemplates, streamingBehavior, submitLiveId);
      void done;
      return ack;
    },
    async steer(req) {
      const images = await loadPromptImages(req);
      const sess = currentSession();
      if (sess.prompt) {
        await sess.prompt(req.text, {
          images,
          streamingBehavior: "steer",
          ...req.expandTemplates !== void 0 ? { expandPromptTemplates: req.expandTemplates } : {}
        });
        return;
      }
      await sess.steer?.(req.text, images);
    },
    async followUp(req) {
      const images = await loadPromptImages(req);
      const sess = currentSession();
      if (sess.prompt) {
        await sess.prompt(req.text, {
          images,
          streamingBehavior: "followUp",
          ...req.expandTemplates !== void 0 ? { expandPromptTemplates: req.expandTemplates } : {}
        });
        return;
      }
      await sess.followUp?.(req.text, images);
    },
    async clearQueue() {
      const cleared = currentSession().clearQueue?.();
      return cleared ?? { steering: [], followUp: [] };
    },
    async abort() {
      await currentSession().abort();
      currentSession().abortCompaction?.();
      currentSession().abortRetry?.();
    },
    async abortCompaction() {
      currentSession().abortCompaction?.();
    },
    async abortRetry() {
      currentSession().abortRetry?.();
    },
    async compact(customInstructions) {
      const session = currentSession();
      if (compactionInFlight || session.isCompacting) {
        boundUiContext?.notify("Compaction is already in progress (press Esc to cancel)", "info");
        return { cancelled: true };
      }
      const task = Promise.resolve(session.compact?.(customInstructions));
      compactionInFlight = task;
      try {
        const res = await task;
        if (res && typeof res === "object" && res.aborted === true) {
          return { cancelled: true };
        }
        return res;
      } finally {
        if (compactionInFlight === task) compactionInFlight = void 0;
        clearCompactionIndicator();
      }
    },
    async runBash(command, excludeFromContext, signal) {
      const sess = currentSession();
      const userBashResult = await sess.extensionRunner?.emitUserBash?.({
        type: "user_bash",
        command,
        excludeFromContext,
        cwd: sess.sessionManager.getCwd?.() ?? process.cwd()
      });
      if (userBashResult?.result !== void 0) {
        return userBashResult.result;
      }
      return sess.executeBash?.(
        command,
        (chunk) => {
          if (chunk) boundUiContext?.setStatus("metis:bash-chunk", chunk.slice(-2048));
        },
        { excludeFromContext, signal }
      );
    },
    async abortBash() {
      currentSession().abortBash?.();
    },
    async handleControlOp(type, payload, signal) {
      const session = currentSession();
      const params = extractOpParams(payload);
      const listSerializedModels = async () => {
        const models = await resolveAvailableModels(runtime.services.modelRuntime);
        const scoped = await resolveActiveScopedModels(session, models);
        return {
          models: models.map((m) => serializeModelChoice(m, session.model)),
          ...scoped.hasScope ? { scopedModels: scoped.entries.map((e) => `${e.model.provider}/${e.model.id}`) } : {}
        };
      };
      const runReplaceOp = async (res) => ({
        ...res,
        replaced: !res.cancelled
      });
      switch (type) {
        case "models.list":
          return listSerializedModels();
        case "models.refresh":
          lastScopedSnapshot = void 0;
          await runtime.services.modelRuntime?.refresh?.();
          return listSerializedModels();
        case "model.set": {
          if (!session.setModel) throw new UnsupportedControlOpError(type);
          const provider = typeof params.provider === "string" ? params.provider : "";
          const modelId = typeof params.modelId === "string" ? params.modelId : "";
          const models = await resolveAvailableModels(runtime.services.modelRuntime);
          const found = models.find((m) => m.provider === provider && m.id === modelId) ?? runtime.services.modelRuntime?.getModel?.(provider, modelId);
          if (!found) throw new Error(`Model not found: ${provider}/${modelId}`);
          await session.setModel(found, params.persist === true ? { persist: true } : void 0);
          return serializeModelChoice(found, found);
        }
        case "model.cycle": {
          if (!session.cycleModel) throw new UnsupportedControlOpError(type);
          const dir = params.direction === "backward" ? "backward" : "forward";
          return await session.cycleModel(dir) ?? { unchanged: true };
        }
        case "thinking.set": {
          if (typeof params.level !== "string" || !session.setThinkingLevel) throw new UnsupportedControlOpError(type);
          session.setThinkingLevel(params.level, params.persist === true ? { persist: true } : void 0);
          const actual = session.getThinkingLevel?.() ?? session.thinkingLevel ?? params.level;
          return { level: actual };
        }
        case "scoped_models.get": {
          const available = await resolveAvailableModels(runtime.services.modelRuntime);
          const { hasScope, entries } = await resolveActiveScopedModels(session, available);
          const availableByRef = new Map(available.map((m) => [`${m.provider}/${m.id}`, m]));
          const orderedEnabledRefs = [];
          const enabledSet = /* @__PURE__ */ new Set();
          const thinkingByRef = /* @__PURE__ */ new Map();
          if (hasScope) {
            for (const entry of entries) {
              const ref = `${entry.model.provider}/${entry.model.id}`;
              if (!availableByRef.has(ref) || enabledSet.has(ref)) continue;
              enabledSet.add(ref);
              orderedEnabledRefs.push(ref);
              if (entry.thinkingLevel) thinkingByRef.set(ref, entry.thinkingLevel);
            }
          } else {
            for (const m of available) {
              const ref = `${m.provider}/${m.id}`;
              enabledSet.add(ref);
              orderedEnabledRefs.push(ref);
            }
          }
          lastScopedSnapshot = { orderedEnabledRefs: [...orderedEnabledRefs], thinkingByRef };
          const orderedModels = hasScope ? [
            ...orderedEnabledRefs.map((ref) => availableByRef.get(ref)),
            ...available.filter((m) => !enabledSet.has(`${m.provider}/${m.id}`))
          ] : available;
          return {
            models: orderedModels.map((m) => {
              const ref = `${m.provider}/${m.id}`;
              return {
                provider: m.provider,
                modelId: m.id,
                enabled: enabledSet.has(ref)
              };
            })
          };
        }
        case "scoped_models.set": {
          const rawModels = Array.isArray(params.models) ? params.models.filter((m) => typeof m === "string" && m.trim().length > 0) : [];
          const available = await resolveAvailableModels(runtime.services.modelRuntime);
          const modelByRef = /* @__PURE__ */ new Map();
          const modelById = /* @__PURE__ */ new Map();
          for (const m of available) {
            modelByRef.set(`${m.provider}/${m.id}`, m);
            if (!modelById.has(m.id)) modelById.set(m.id, m);
          }
          const nextRefs = /* @__PURE__ */ new Set();
          const explicitThinking = /* @__PURE__ */ new Map();
          const orderedTargets = [];
          for (const raw of rawModels) {
            const { base, thinkingLevel } = splitModelThinkingSuffix(raw.trim());
            const model = modelByRef.get(base) ?? modelById.get(base);
            const ref = model ? `${model.provider}/${model.id}` : base;
            if (nextRefs.has(ref)) continue;
            nextRefs.add(ref);
            if (thinkingLevel) explicitThinking.set(ref, thinkingLevel);
            orderedTargets.push({ ref, model, raw: raw.trim() });
          }
          const nextOrderedRefs = orderedTargets.map((item) => item.ref);
          const sameOrderAndThinking = lastScopedSnapshot !== void 0 && nextOrderedRefs.length === lastScopedSnapshot.orderedEnabledRefs.length && nextOrderedRefs.every((ref, idx) => ref === lastScopedSnapshot.orderedEnabledRefs[idx]) && [...explicitThinking.entries()].every(([ref, lvl]) => lastScopedSnapshot.thinkingByRef.get(ref) === lvl);
          if (sameOrderAndThinking) {
            return { models: rawModels, unchanged: true };
          }
          const thinkingByRef = new Map(lastScopedSnapshot?.thinkingByRef);
          if (thinkingByRef.size === 0) {
            const active = await resolveActiveScopedModels(session, available);
            for (const entry of active.entries) {
              if (entry.thinkingLevel) {
                thinkingByRef.set(`${entry.model.provider}/${entry.model.id}`, entry.thinkingLevel);
              }
            }
          }
          const persistedPatterns = [];
          const nextScoped = [];
          const nextThinkingByRef = /* @__PURE__ */ new Map();
          for (const item of orderedTargets) {
            const thinking = explicitThinking.get(item.ref) ?? thinkingByRef.get(item.ref);
            if (thinking) nextThinkingByRef.set(item.ref, thinking);
            persistedPatterns.push(thinking ? `${item.ref}:${thinking}` : item.ref);
            if (item.model) {
              nextScoped.push({ model: item.model, ...thinking ? { thinkingLevel: thinking } : {} });
            }
          }
          const allInDefaultOrder = available.length > 0 && nextOrderedRefs.length === available.length && available.every((m, idx) => nextOrderedRefs[idx] === `${m.provider}/${m.id}`) && nextThinkingByRef.size === 0;
          const smgr = runtime.services.settingsManager;
          const storedPatterns = persistedPatterns.length === 0 || allInDefaultOrder ? void 0 : persistedPatterns;
          smgr.setEnabledModels?.(storedPatterns);
          await smgr.flush?.();
          if (session.setScopedModels) {
            session.setScopedModels(storedPatterns ? nextScoped : []);
          }
          lastScopedSnapshot = {
            orderedEnabledRefs: storedPatterns ? nextOrderedRefs : available.map((m) => `${m.provider}/${m.id}`),
            thinkingByRef: nextThinkingByRef
          };
          return { models: storedPatterns ?? [] };
        }
        case "thinking.cycle": {
          if (!session.cycleThinkingLevel) throw new UnsupportedControlOpError(type);
          const level = session.cycleThinkingLevel();
          return { level: level ?? null, supported: level !== void 0 };
        }
        case "session.list": {
          const cwd = session.sessionManager.getCwd?.() ?? process.cwd();
          const resolvedCwd = path5.resolve(cwd);
          const scope = params.scope === "global" || params.scope === "all" ? "all" : "local";
          const rawCursor = typeof params.cursor === "string" ? Number(params.cursor) : Number(params.offset ?? 0);
          const start = Number.isInteger(rawCursor) && rawCursor >= 0 ? rawCursor : 0;
          const sessions = await listAvailableSessions(scope, start === 0, signal);
          const clampedStart = Math.min(start, sessions.length);
          const requestedBytes = typeof params.maxBytes === "number" ? Math.floor(params.maxBytes) : RESUME_PAGE_MAX_BYTES;
          const byteBudget = Math.min(Math.max(requestedBytes, RESUME_PAGE_MIN_BYTES), RESUME_PAGE_MAX_BYTES);
          const page = [];
          let usedBytes = 256;
          let next = clampedStart;
          while (next < sessions.length) {
            const s = sessions[next];
            const item = {
              sessionId: s.id,
              id: s.id,
              path: s.path,
              cwd: s.cwd,
              ...s.name ? { name: s.name } : {},
              ...s.parentSessionPath ? { parentSessionPath: s.parentSessionPath } : {},
              updatedAtMs: toEpochMs(s.modified),
              messageCount: s.messageCount,
              preview: firstLinePreview(s.firstMessage, 120) || s.id,
              isLocal: !s.cwd || path5.resolve(s.cwd) === resolvedCwd
            };
            const itemBytes = Buffer.byteLength(JSON.stringify(item), "utf8") + 2;
            if (page.length > 0 && usedBytes + itemBytes > byteBudget) break;
            page.push(item);
            usedBytes += itemBytes;
            next += 1;
          }
          const hasMore = next < sessions.length;
          return {
            scope: scope === "all" ? "global" : "local",
            sessions: page,
            total: sessions.length,
            hasMore,
            ...hasMore ? { nextCursor: String(next) } : {},
            currentSessionPath: session.sessionManager.getSessionFile?.(),
            capabilities: { rename: true, delete: true }
          };
        }
        case "session.rename":
        case "session.delete": {
          const targetId = typeof params.sessionId === "string" ? params.sessionId : "";
          let targetPath = typeof params.sessionPath === "string" && params.sessionPath ? params.sessionPath : void 0;
          if (!targetPath && targetId) targetPath = sessionPathById.get(targetId);
          const currentPath = session.sessionManager.getSessionFile?.();
          const isCurrent = Boolean(
            currentPath && (targetPath && path5.resolve(currentPath) === path5.resolve(targetPath) || targetId && targetId === session.sessionManager.getSessionId())
          );
          if (type === "session.rename") {
            const nextName = typeof params.name === "string" ? params.name.trim() : "";
            if (isCurrent) {
              session.sessionManager.appendSessionInfo?.(nextName);
            } else if (targetPath && existsSync5(targetPath)) {
              await renameSessionFileOnDisk(targetPath, nextName);
            } else {
              throw new Error(`Session not found: ${targetId}`);
            }
            invalidateSessionListCache();
            return { ok: true, name: nextName };
          }
          if (isCurrent) throw new Error("Cannot delete the currently active session");
          if (!targetPath || !existsSync5(targetPath)) throw new Error(`Session not found: ${targetId}`);
          await deleteSessionFileOnDisk(targetPath);
          invalidateSessionListCache();
          return { ok: true, deleted: targetPath };
        }
        case "session.new":
          if (!runtime.newSession) throw new UnsupportedControlOpError(type);
          lastScopedSnapshot = void 0;
          invalidateSessionListCache();
          return runReplaceOp(await runtime.newSession());
        case "session.switch": {
          if (!runtime.switchSession) throw new UnsupportedControlOpError(type);
          let targetPath = typeof params.sessionPath === "string" && params.sessionPath ? params.sessionPath : void 0;
          if (!targetPath && typeof params.sessionId === "string" && params.sessionId) {
            targetPath = sessionPathById.get(params.sessionId);
            if (!targetPath) {
              const listed = await listAvailableSessions("local", true, signal);
              targetPath = listed.find((s) => s.id === params.sessionId || s.path === params.sessionId)?.path;
            }
            if (!targetPath && options.listAllSessions) {
              const listedAll = await listAvailableSessions("all", true, signal);
              targetPath = listedAll.find((s) => s.id === params.sessionId || s.path === params.sessionId)?.path;
            }
          }
          if (!targetPath) throw new Error(`Session not found: ${String(params.sessionId ?? "")}`);
          lastScopedSnapshot = void 0;
          invalidateSessionListCache();
          return runReplaceOp(await runtime.switchSession(targetPath));
        }
        case "session.import_jsonl": {
          if (!runtime.importFromJsonl) throw new UnsupportedControlOpError(type);
          const inputPath = typeof params.path === "string" ? stripSurroundingQuotes(params.path) : "";
          if (!inputPath) throw new Error("Usage: /import <path.jsonl>");
          const cwdOverride = typeof params.cwd === "string" && params.cwd.trim() ? params.cwd.trim() : void 0;
          if (params.confirm === true && params.confirmed !== true && boundUiContext) {
            const existing = session.sessionManager.getEntriesMetadata?.() ?? [];
            if (existing.length > 0) {
              const proceed = await boundUiContext.confirm(
                "Import session",
                `Replace current session with ${path5.basename(inputPath)}?`
              );
              if (!proceed) return { cancelled: true, replaced: false };
            }
          }
          lastScopedSnapshot = void 0;
          invalidateSessionListCache();
          try {
            return runReplaceOp(await runtime.importFromJsonl(inputPath, cwdOverride));
          } catch (err) {
            const fallbackCwd = err && typeof err === "object" ? err.issue?.fallbackCwd : void 0;
            if (typeof fallbackCwd === "string" && fallbackCwd && !cwdOverride && boundUiContext) {
              const currentCwd = session.sessionManager.getCwd?.() || process.cwd();
              const optFallback = `Use fallback directory (${fallbackCwd})`;
              const optCurrent = `Use current directory (${currentCwd})`;
              const optionsList = fallbackCwd === currentCwd ? [optFallback, "Cancel"] : [optFallback, optCurrent, "Cancel"];
              const picked = await boundUiContext.select(
                "Imported session directory not found",
                optionsList
              );
              if (picked === optFallback) {
                return runReplaceOp(await runtime.importFromJsonl(inputPath, fallbackCwd));
              }
              if (picked === optCurrent) {
                return runReplaceOp(await runtime.importFromJsonl(inputPath, currentCwd));
              }
              return { cancelled: true, replaced: false };
            }
            throw err;
          }
        }
        case "session.fork": {
          if (!runtime.fork) throw new UnsupportedControlOpError(type);
          let entryId = typeof params.entryId === "string" && params.entryId ? params.entryId : void 0;
          if (!entryId) {
            const forkable = session.getUserMessagesForForking?.() ?? [];
            if (forkable.length === 0) throw new Error("No messages to fork from");
            if (!boundUiContext) throw new Error("session.fork requires entryId");
            const labels = forkable.map((m, idx2) => `${idx2 + 1}. ${firstLinePreview(m.text, 80) || m.entryId}`);
            const picked = await boundUiContext.select("Select message to fork from", labels);
            if (!picked) return { cancelled: true, replaced: false };
            const idx = labels.indexOf(picked);
            if (idx < 0) return { cancelled: true, replaced: false };
            entryId = forkable[idx].entryId;
          }
          const forked = await runtime.fork(entryId);
          if (!forked.cancelled && forked.selectedText && boundUiContext) {
            boundUiContext.setEditorText(forked.selectedText);
          }
          invalidateSessionListCache();
          return runReplaceOp(forked);
        }
        case "session.clone": {
          if (!runtime.fork) throw new UnsupportedControlOpError(type);
          const leafId = session.sessionManager.getLeafId();
          if (!leafId) throw new Error("Nothing to clone yet");
          invalidateSessionListCache();
          return runReplaceOp(await runtime.fork(leafId, { position: "at" }));
        }
        case "session.navigate_tree": {
          if (typeof params.targetId !== "string" || !session.navigateTree) throw new UnsupportedControlOpError(type);
          if (session.isStreaming) {
            await session.abort();
          }
          const navOpts = {};
          if (typeof params.summarize === "boolean") navOpts.summarize = params.summarize;
          if (typeof params.customInstructions === "string" && params.customInstructions.trim()) {
            navOpts.customInstructions = params.customInstructions.trim();
          }
          return Object.keys(navOpts).length > 0 ? session.navigateTree(params.targetId, navOpts) : session.navigateTree(params.targetId);
        }
        case "trust.get": {
          const activeCwd = session.sessionManager.getCwd?.();
          const cwd = activeCwd || (typeof params.cwd === "string" && params.cwd ? params.cwd : process.cwd());
          const trusted = Boolean(runtime.services.settingsManager.isProjectTrusted?.() ?? true);
          return { cwd, trusted };
        }
        case "trust.set": {
          const activeCwd = session.sessionManager.getCwd?.();
          const cwd = activeCwd || (typeof params.cwd === "string" && params.cwd ? params.cwd : process.cwd());
          const trusted = Boolean(params.trusted);
          const remember = params.remember !== false;
          if (options.setProjectTrust) {
            const currentTrusted2 = await options.setProjectTrust(cwd, trusted, remember);
            return { cwd, trusted: currentTrusted2 };
          }
          runtime.services.settingsManager.setProjectTrusted?.(trusted);
          if (remember) {
            options.persistProjectTrust?.(cwd, trusted);
          }
          await reloadSession(session);
          invalidateSlashCommandCache();
          const currentTrusted = Boolean(runtime.services.settingsManager.isProjectTrusted?.() ?? trusted);
          return { cwd, trusted: currentTrusted };
        }
        case "session.reload":
          if (!session.reload) throw new UnsupportedControlOpError(type);
          lastScopedSnapshot = void 0;
          invalidateSlashCommandCache();
          try {
            await reloadSession(session);
          } finally {
            invalidateSlashCommandCache();
          }
          return { reloaded: true };
        case "session.set_name":
          if (typeof params.name !== "string") throw new UnsupportedControlOpError(type);
          session.sessionManager.appendSessionInfo?.(params.name);
          return { name: params.name };
        case "session.set_label": {
          const entryId = typeof params.entryId === "string" ? params.entryId.trim() : "";
          if (!entryId || !session.sessionManager.appendLabelChange) throw new UnsupportedControlOpError(type);
          const rawLabel = typeof params.label === "string" ? params.label.trim() : "";
          const label = rawLabel.length > 0 ? rawLabel : void 0;
          session.sessionManager.appendLabelChange(entryId, label);
          return { entryId, label: label ?? null };
        }
        case "session.stats": {
          if (!session.getSessionStats) throw new UnsupportedControlOpError(type);
          const rawStats = session.getSessionStats();
          if (!rawStats || typeof rawStats !== "object") return rawStats;
          const base = { ...rawStats };
          const rawSm = session.sessionManager;
          if (Array.isArray(base.byModel) || rawSm.isHotTailOnly?.()) {
            return base;
          }
          const entries = rawSm.getEntriesMetadata?.() ?? rawSm.getEntries?.() ?? [];
          const byModelMap = /* @__PURE__ */ new Map();
          for (const rawEntry of entries) {
            const rec = rawEntry;
            if (rec?.type !== "message" || rec.message?.role !== "assistant") continue;
            const usage = rec.message.usage;
            if (!usage || typeof usage !== "object") continue;
            const modelName = typeof rec.message.responseModel === "string" && rec.message.responseModel || typeof rec.message.model === "string" && rec.message.model || session.model?.id || "unknown";
            const cur = byModelMap.get(modelName) ?? {
              model: modelName,
              input: 0,
              output: 0,
              cacheRead: 0,
              cacheWrite: 0,
              cost: 0
            };
            if (typeof usage.input === "number") cur.input += usage.input;
            if (typeof usage.output === "number") cur.output += usage.output;
            if (typeof usage.cacheRead === "number") cur.cacheRead += usage.cacheRead;
            if (typeof usage.cacheWrite === "number") cur.cacheWrite += usage.cacheWrite;
            if (typeof usage.cost?.total === "number") cur.cost += usage.cost.total;
            byModelMap.set(modelName, cur);
          }
          if (byModelMap.size > 0) {
            base.byModel = [...byModelMap.values()];
          }
          return base;
        }
        case "session.context_usage": {
          const usage = session.getContextUsage?.();
          if (usage && typeof usage === "object") return usage;
          return { tokens: 0, contextWindow: 0, percent: 0 };
        }
        case "session.cache_waste":
          return { breakdown: [], supported: false };
        case "session.export_html": {
          if (!session.exportToHtml) throw new UnsupportedControlOpError(type);
          const rawPath = typeof params.path === "string" ? stripSurroundingQuotes(params.path) : "";
          const outPath = rawPath || void 0;
          const themeName = runtime.services.settingsManager.getTheme?.();
          const written = await session.exportToHtml(outPath, themeName ? { themeName } : void 0);
          return { path: written };
        }
        case "session.export_jsonl": {
          if (!session.exportToJsonl) throw new UnsupportedControlOpError(type);
          const rawPath = typeof params.path === "string" ? stripSurroundingQuotes(params.path) : "";
          const outPath = rawPath || void 0;
          const written = session.exportToJsonl(outPath);
          return { path: written };
        }
        case "shortcuts.list": {
          const effectiveKeybindings = loadEffectivePiKeybindings();
          let rawShortcuts;
          try {
            rawShortcuts = session.extensionRunner?.getShortcuts?.(effectiveKeybindings);
          } catch {
          }
          const shortcuts = [];
          const add = (key, val) => {
            const k = key.trim().toLowerCase();
            if (!k) return;
            const desc = val && typeof val === "object" && typeof val.description === "string" ? String(val.description) : "Extension shortcut";
            shortcuts.push({ key: k, description: desc });
          };
          if (rawShortcuts instanceof Map) {
            for (const [k, v] of rawShortcuts.entries()) add(String(k), v);
          } else if (rawShortcuts && typeof rawShortcuts === "object") {
            for (const [k, v] of Object.entries(rawShortcuts)) add(k, v);
          }
          return { shortcuts, effectiveKeybindings };
        }
        case "shortcut.invoke": {
          const rawKey = typeof params.key === "string" ? normalizeKeyId(params.key) : "";
          if (!rawKey) return { handled: false };
          const effectiveKeybindings = loadEffectivePiKeybindings();
          let rawShortcuts;
          try {
            rawShortcuts = session.extensionRunner?.getShortcuts?.(effectiveKeybindings);
          } catch {
          }
          let entry;
          if (rawShortcuts instanceof Map) {
            for (const [k, v] of rawShortcuts.entries()) {
              if (normalizeKeyId(String(k)) === rawKey) {
                entry = v;
                break;
              }
            }
          } else if (rawShortcuts && typeof rawShortcuts === "object") {
            for (const [k, v] of Object.entries(rawShortcuts)) {
              if (normalizeKeyId(k) === rawKey) {
                entry = v;
                break;
              }
            }
          }
          if (!entry?.handler) return { handled: false };
          const ctx = session.extensionRunner?.createContext?.() ?? {
            ui: boundUiContext,
            mode: "native-ui",
            hasUI: Boolean(boundUiContext),
            cwd: session.sessionManager.getCwd?.() ?? process.cwd(),
            sessionManager: session.sessionManager,
            model: session.model,
            scopedModels: session.scopedModels ?? [],
            thinkingLevel: session.getThinkingLevel?.() ?? session.thinkingLevel ?? "off",
            isIdle: () => !session.isStreaming,
            isProjectTrusted: () => Boolean(runtime.services.settingsManager.isProjectTrusted?.() ?? true),
            hasPendingMessages: () => false,
            abort: () => {
              void session.abort?.();
            }
          };
          await entry.handler(ctx);
          return { handled: true };
        }
        case "settings.get": {
          const settings = readHostSettings(runtime.services.settingsManager);
          const effectiveKeybindings = loadEffectivePiKeybindings();
          let rawShortcuts;
          try {
            rawShortcuts = session.extensionRunner?.getShortcuts?.(effectiveKeybindings);
          } catch {
          }
          const extensionShortcuts = [];
          const collectShortcut = (key, val) => {
            const k = key.trim().toLowerCase();
            if (!k) return;
            const desc = val && typeof val === "object" && typeof val.description === "string" ? String(val.description) : "Extension shortcut";
            extensionShortcuts.push({ key: k, description: desc });
          };
          if (rawShortcuts instanceof Map) {
            for (const [k, v] of rawShortcuts.entries()) collectShortcut(String(k), v);
          } else if (rawShortcuts && typeof rawShortcuts === "object") {
            for (const [k, v] of Object.entries(rawShortcuts)) collectShortcut(k, v);
          }
          const availableThinkingLevels = typeof session.getAvailableThinkingLevels === "function" ? [...session.getAvailableThinkingLevels()] : session.model?.reasoning === false ? ["off"] : void 0;
          return {
            ...settings,
            effectiveKeybindings,
            ...extensionShortcuts.length > 0 ? { extensionShortcuts } : {},
            ...availableThinkingLevels && availableThinkingLevels.length > 0 ? { availableThinkingLevels } : {}
          };
        }
        case "settings.update": {
          const patch = params.patch && typeof params.patch === "object" ? params.patch : params;
          await applyHostSettingsPatch(runtime.services.settingsManager, patch);
          if (typeof patch.theme === "string") extRender?.refreshTheme(patch.theme);
          return { updated: true, settings: readHostSettings(runtime.services.settingsManager) };
        }
        case "auth.list_providers":
          return auth.listProviders();
        case "auth.list_credentials":
          return auth.listCredentials();
        case "auth.login_begin": {
          const provider = typeof params.provider === "string" ? params.provider.trim() : "";
          if (!provider) throw new Error("auth.login_begin requires a provider");
          return auth.loginBegin(provider);
        }
        case "auth.login_reply": {
          const loginId = typeof params.loginId === "string" ? params.loginId : "";
          if (!loginId) throw new Error("auth.login_reply requires loginId");
          const value = typeof params.value === "string" ? params.value : void 0;
          return auth.loginReply(loginId, value, Boolean(params.cancelled));
        }
        case "auth.login_cancel": {
          const loginId = typeof params.loginId === "string" ? params.loginId : "";
          return auth.loginCancel(loginId);
        }
        case "auth.logout": {
          const provider = typeof params.provider === "string" ? params.provider.trim() : "";
          if (!provider) throw new Error("auth.logout requires a provider");
          return auth.logout(provider);
        }
        default:
          throw new UnsupportedControlOpError(type);
      }
    },
    async queryCompletions(req, signal) {
      const rawLimit = req.limit ?? (req.trigger === "slash" || req.trigger === "argument" ? 200 : 20);
      const limit = Math.max(1, Math.min(500, rawLimit));
      const line = req.lineText ?? "";
      const cursorUtf16 = req.coordUnit === "utf8_byte" ? utf8ByteOffsetToUtf16(line, req.cursor) : Math.max(0, Math.min(line.length, req.cursor));
      const toWirePos = (utf16Pos) => req.coordUnit === "utf8_byte" ? utf16ToUtf8ByteOffset(line, utf16Pos) : utf16Pos;
      const empty = () => ({
        draftRev: req.draftRev,
        coordUnit: req.coordUnit,
        replaceStart: req.cursor,
        replaceEnd: req.cursor,
        items: []
      });
      if (signal.aborted) return empty();
      const beforeCursor = line.slice(0, cursorUtf16);
      const skillCtx = matchSkillContext(beforeCursor);
      if (skillCtx) {
        const skills = currentSession().resourceLoader?.getSkills?.().skills ?? [];
        const needle = skillCtx.needle.toLowerCase();
        const prefix = skillCtx.trigger === "/" ? "/skill:" : "\uFFE5";
        const items2 = skills.filter((s) => needle.length === 0 || s.name.toLowerCase().includes(needle)).slice(0, 20).map((s) => ({
          value: `${prefix}${s.name} `,
          label: `skill:${s.name}`,
          ...s.description ? { description: s.description } : {},
          kind: "skill"
        }));
        return {
          draftRev: req.draftRev,
          coordUnit: req.coordUnit,
          replaceStart: toWirePos(cursorUtf16 - skillCtx.partial.length),
          replaceEnd: toWirePos(cursorUtf16),
          items: items2
        };
      }
      const trimmedBefore = beforeCursor.trimStart();
      const leadingWs = beforeCursor.length - trimmedBefore.length;
      if (!trimmedBefore.startsWith("/")) {
        const quotedAt = /(?:^|[\s([{"'`])@"([^"]*)$/.exec(beforeCursor);
        const bareAt = quotedAt ? null : /(?:^|[\s([{"'`])@([^\s"'`)\]}]*)$/.exec(beforeCursor);
        const isPathTrigger = req.trigger === "path" || req.trigger === "manual";
        const pathMatch = !quotedAt && !bareAt && isPathTrigger ? /(?:^|[\s([{"'`])([^\s"'`)\]}]*)$/.exec(beforeCursor) : null;
        if (!quotedAt && !bareAt && !pathMatch) return empty();
        const isAt = Boolean(quotedAt || bareAt);
        const isQuoted = Boolean(quotedAt);
        const rawPrefix = (quotedAt?.[1] ?? bareAt?.[1] ?? pathMatch?.[1] ?? "").replace(/\\/g, "/");
        const tokenLen = isQuoted ? rawPrefix.length + 2 : isAt ? rawPrefix.length + 1 : rawPrefix.length;
        const tokenStart = Math.max(0, beforeCursor.length - tokenLen);
        const cwd = currentSession().sessionManager.getCwd?.() ?? process.cwd();
        const items2 = [];
        const hasDirSep = rawPrefix.includes("/") || rawPrefix.startsWith("~/") || rawPrefix.startsWith(".");
        if (hasDirSep) {
          const expandedPrefix = rawPrefix.startsWith("~/") ? path5.join(os2.homedir(), rawPrefix.slice(2)) : rawPrefix;
          const slashIdx = expandedPrefix.lastIndexOf("/");
          const dirPart = slashIdx >= 0 ? expandedPrefix.slice(0, slashIdx + 1) : "";
          const origSlashIdx = rawPrefix.lastIndexOf("/");
          const displayDir = origSlashIdx >= 0 ? rawPrefix.slice(0, origSlashIdx + 1) : "";
          const baseNeedle = (slashIdx >= 0 ? expandedPrefix.slice(slashIdx + 1) : expandedPrefix).toLowerCase();
          const scanDir = path5.isAbsolute(dirPart) ? dirPart : path5.resolve(cwd, dirPart || ".");
          try {
            for (const ent of readdirSync2(scanDir, { withFileTypes: true })) {
              if (ent.name.startsWith(".") && !baseNeedle.startsWith(".")) continue;
              if (baseNeedle && !ent.name.toLowerCase().includes(baseNeedle)) continue;
              const isDir = ent.isDirectory();
              const rel = `${displayDir}${ent.name}${isDir ? "/" : ""}`;
              const needsQuote = isQuoted || rel.includes(" ");
              const val = isAt ? needsQuote ? `@"${rel}${isDir ? "" : '" '}` : `@${rel}${isDir ? "" : " "}` : needsQuote ? `"${rel}${isDir ? "" : '" '}` : `${rel}${isDir ? "" : " "}`;
              items2.push({
                value: val,
                label: `${ent.name}${isDir ? "/" : ""}`,
                description: rel,
                kind: isDir ? "directory" : "file"
              });
              if (items2.length >= limit) break;
            }
          } catch {
          }
        } else {
          const needle = rawPrefix.toLowerCase();
          const skipDirs = /* @__PURE__ */ new Set([".git", "node_modules", "target", ".work", "dist", ".next", "__pycache__"]);
          const candidates = [];
          const queue = [{ abs: cwd, rel: "", depth: 0 }];
          let visited = 0;
          while (queue.length > 0 && visited < 2500) {
            const cur = queue.shift();
            let entries;
            try {
              entries = readdirSync2(cur.abs, { withFileTypes: true });
            } catch {
              continue;
            }
            for (const ent of entries) {
              visited += 1;
              if (ent.name.startsWith(".") && !needle.startsWith(".")) continue;
              const isDir = ent.isDirectory();
              if (isDir && skipDirs.has(ent.name)) continue;
              const rel = cur.rel ? `${cur.rel}/${ent.name}${isDir ? "/" : ""}` : `${ent.name}${isDir ? "/" : ""}`;
              const lowerName = ent.name.toLowerCase();
              const lowerRel = rel.toLowerCase();
              let score = -1;
              if (!needle) {
                score = cur.depth === 0 ? 100 : -1;
              } else if (lowerName.startsWith(needle)) {
                score = 300 - cur.depth * 10 - rel.length * 0.01;
              } else if (lowerName.includes(needle)) {
                score = 200 - cur.depth * 10 - rel.length * 0.01;
              } else if (lowerRel.includes(needle)) {
                score = 120 - cur.depth * 10 - rel.length * 0.01;
              }
              if (score >= 0) {
                candidates.push({ name: `${ent.name}${isDir ? "/" : ""}`, rel, isDir, score });
              }
              if (isDir && cur.depth < 4 && (needle.length > 0 || cur.depth < 1)) {
                queue.push({ abs: path5.join(cur.abs, ent.name), rel: cur.rel ? `${cur.rel}/${ent.name}` : ent.name, depth: cur.depth + 1 });
              }
            }
          }
          candidates.sort((a, b) => b.score - a.score || a.rel.localeCompare(b.rel));
          for (const c of candidates.slice(0, limit)) {
            const needsQuote = isQuoted || c.rel.includes(" ");
            const val = isAt ? needsQuote ? `@"${c.rel}${c.isDir ? "" : '" '}` : `@${c.rel}${c.isDir ? "" : " "}` : needsQuote ? `"${c.rel}${c.isDir ? "" : '" '}` : `${c.rel}${c.isDir ? "" : " "}`;
            items2.push({
              value: val,
              label: c.name,
              description: c.rel,
              kind: c.isDir ? "directory" : "file"
            });
          }
        }
        return {
          draftRev: req.draftRev,
          coordUnit: req.coordUnit,
          replaceStart: toWirePos(tokenStart),
          replaceEnd: toWirePos(cursorUtf16),
          items: items2
        };
      }
      const session = currentSession();
      const { commands, list } = getSlashCommands(session);
      const wsIdx = trimmedBefore.search(/\s/);
      if (wsIdx === -1) {
        const needle = trimmedBefore.slice(1);
        let matched;
        if (needle.length === 0) {
          matched = list;
        } else {
          const bareMatches = fuzzyFilterSlash(
            list,
            needle,
            (c) => c.name.startsWith("skill:") ? c.name.slice("skill:".length) : c.name
          );
          const bareSet = new Set(bareMatches);
          const fullOnly = fuzzyFilterSlash(
            list.filter((c) => c.name.startsWith("skill:") && !bareSet.has(c)),
            needle,
            (c) => c.name
          );
          matched = [...bareMatches, ...fullOnly];
        }
        const items2 = matched.slice(0, limit).map((c) => ({
          value: `/${c.name} `,
          label: `/${c.name}`,
          ...c.description ? { description: c.description } : {},
          kind: "command"
        }));
        return {
          draftRev: req.draftRev,
          coordUnit: req.coordUnit,
          replaceStart: toWirePos(leadingWs),
          replaceEnd: toWirePos(cursorUtf16),
          items: items2
        };
      }
      const cmdName = trimmedBefore.slice(1, wsIdx);
      const argStartUtf16 = leadingWs + wsIdx + 1;
      const argPrefix = beforeCursor.slice(argStartUtf16);
      let rawArgs = [];
      const cmd = commands.get(cmdName);
      if (cmd?.getArgumentCompletions) {
        const resolved = await cmd.getArgumentCompletions(argPrefix);
        if (signal.aborted) return empty();
        if (Array.isArray(resolved)) rawArgs = resolved;
      } else if (cmdName === "thinking") {
        const supported = session.getAvailableThinkingLevels?.();
        const levels = supported && supported.length > 0 ? supported : THINKING_LEVEL_LIST;
        rawArgs = fuzzyFilterSlash(levels, argPrefix, (lvl) => lvl).map((lvl) => ({
          value: lvl,
          label: lvl
        }));
      } else if (cmdName === "login") {
        const { providers } = auth.listProviders();
        rawArgs = fuzzyFilterSlash(providers, argPrefix, (p) => `${p.id} ${p.name}`).map((p) => ({
          value: p.id,
          label: p.id,
          description: p.name
        }));
      } else if (cmdName === "model") {
        const scoped = session.scopedModels ?? [];
        const models = scoped.length > 0 ? scoped.map((entry) => entry.model) : await resolveAvailableModels(runtime.services.modelRuntime);
        if (signal.aborted) return empty();
        rawArgs = fuzzyFilterSlash(
          models,
          argPrefix,
          (m) => `${m.id} ${m.provider} ${m.provider}/${m.id}${m.name ? ` ${m.name}` : ""}`
        ).map((m) => ({
          value: `${m.provider}/${m.id}`,
          label: m.id,
          description: m.provider
        }));
      }
      const items = rawArgs.slice(0, limit).map((item) => ({
        value: item.value,
        label: item.label ?? item.value,
        ...item.description ? { description: item.description } : {},
        kind: "argument"
      }));
      return {
        draftRev: req.draftRev,
        coordUnit: req.coordUnit,
        replaceStart: toWirePos(argStartUtf16),
        replaceEnd: toWirePos(cursorUtf16),
        items
      };
    },
    enrichHistoryItem(entry, entryId, findToolArgs) {
      if (!extRender) return entry;
      return extRender.enrichHistoryBody(entry, entryId, findToolArgs).body;
    },
    renderLiveTool(input) {
      if (!extRender) return void 0;
      if (input.args !== void 0) {
        extRender.recordToolArgs(input.toolCallId, input.toolName, input.args);
      }
      const lines = extRender.renderTool({
        toolCallId: input.toolCallId,
        toolName: input.toolName,
        args: input.args,
        result: input.result,
        isError: input.isError,
        isPartial: input.isPartial,
        durationMs: input.durationMs
      });
      return lines ? { lines, width: extRender.currentWidth } : void 0;
    },
    async dispose() {
      stopRetryTimer();
      compactionInFlight = void 0;
      extRender?.dispose("session_dispose");
      options.uiController?.attachExtensionAdapter(void 0);
      auth.dispose();
      runtime.setRebindSession?.(void 0);
      await runtime.dispose();
    }
  };
}
var extensionsBundlePreloaded = false;
function preloadExtensionsBundleBestEffort() {
  if (extensionsBundlePreloaded) return;
  extensionsBundlePreloaded = true;
  try {
    const here = path5.dirname(fileURLToPath2(import.meta.url));
    const candidates = [
      path5.resolve(here, "../../extensions-bundle/dist/metis-extensions.mjs"),
      path5.resolve(here, "../extensions-bundle/dist/metis-extensions.mjs")
    ];
    for (const candidate of candidates) {
      if (existsSync5(candidate)) {
        void import(pathToFileURL(candidate).href).catch(() => {
        });
        return;
      }
    }
  } catch {
  }
}
function createPiNativeHostBootstrap(cliArgs, options) {
  return async (ctx) => {
    registerGlobalSessionStoreBridge();
    const mod = await (options?.preloadedHeadless ?? loadPiHeadlessModule());
    const listLocalSessions = mod.SessionManager ? (cwd, sessionDir, signal) => mod.SessionManager.list(cwd, sessionDir, void 0, signal, { includeMessageText: false }) : void 0;
    const listAllSessions = mod.SessionManager ? (cwd, sessionDir, signal) => mod.SessionManager.listAll ? mod.SessionManager.listAll(sessionDir, void 0, signal, { includeMessageText: false }) : mod.SessionManager.list(cwd, sessionDir, void 0, signal, { includeMessageText: false }) : void 0;
    let effectivePiArgs = cliArgs.piArgs;
    if (effectivePiArgs.includes("--prewarm-resume")) {
      preloadExtensionsBundleBestEffort();
      const stripped = effectivePiArgs.filter((arg) => arg !== "--prewarm-resume" && arg !== "-r" && arg !== "--resume");
      const pick = await ctx.requestBootDecision({
        kind: "resume",
        cwd: process.cwd(),
        title: "__metis_prewarm_resume__",
        options: [{ id: "__prewarm_resume__", label: "Prewarm Resume" }]
      });
      if (!pick.accepted || pick.cancelled || !pick.choiceId?.startsWith("__session__:")) {
        const cancelledErr = new Error("Resume cancelled");
        cancelledErr.code = "BOOT_CANCELLED";
        throw cancelledErr;
      }
      const selectedPath = pick.choiceId.slice("__session__:".length);
      effectivePiArgs = [...stripped, "--session", selectedPath];
    }
    let bootCancelledMessage;
    let result;
    try {
      result = await mod.bootstrapNativeHostRuntime(effectivePiArgs, {
        cwd: process.cwd(),
        prompter: createBootPrompter(ctx, listLocalSessions, listAllSessions, (msg) => {
          bootCancelledMessage = msg;
        })
      });
    } catch (err) {
      if (bootCancelledMessage) {
        const cancelledErr = new Error(bootCancelledMessage);
        cancelledErr.code = "BOOT_CANCELLED";
        throw cancelledErr;
      }
      throw err;
    }
    const diagnostics = (result.startupDiagnostics ?? []).map((d) => ({
      level: d.type === "error" ? "error" : d.type === "warning" ? "warning" : "info",
      message: d.message
    }));
    let initialPrompt;
    const parsed = result.parsed;
    if (parsed && ((parsed.messages?.length ?? 0) > 0 || (parsed.fileArgs?.length ?? 0) > 0)) {
      const prepared = mod.prepareInitialMessage ? await mod.prepareInitialMessage(parsed) : { initialMessage: parsed.messages?.shift(), initialImages: void 0 };
      initialPrompt = {
        ...prepared.initialMessage !== void 0 ? { text: prepared.initialMessage } : {},
        ...prepared.initialImages ? { images: prepared.initialImages } : {},
        ...parsed.messages && parsed.messages.length > 0 ? { extraMessages: [...parsed.messages] } : {}
      };
    }
    const persistProjectTrust = mod.ProjectTrustStore ? (cwd, trusted) => {
      const store = new mod.ProjectTrustStore(mod.getAgentDir?.());
      if (store.set) store.set(cwd, trusted);
      else if (trusted && store.trust) store.trust(cwd);
      else if (!trusted && store.deny) store.deny(cwd);
      else if (!trusted && store.revoke) store.revoke(cwd);
    } : void 0;
    return adaptRuntimeToAdapter(result.runtime, diagnostics, {
      listSessions: listLocalSessions,
      listAllSessions,
      sessionDir: result.sessionDir,
      initialPrompt,
      sendAuthResult: ctx.sendAuthResult,
      persistProjectTrust,
      setProjectTrust: result.setProjectTrust,
      resolveModelScope: mod.resolveModelScopeWithDiagnostics,
      uiController: ctx.uiController,
      bridges: ctx.bridges,
      agentDir: mod.getAgentDir?.()
    });
  };
}
async function runNativeHostCli(argv = process.argv.slice(2)) {
  const cliArgs = parseNativeHostArgs(argv);
  const preloadedHeadless = loadPiHeadlessModule();
  preloadedHeadless.catch(() => {
  });
  if (cliArgs.piArgs.includes("--prewarm-resume")) {
    preloadExtensionsBundleBestEffort();
  }
  await startNativeHost(cliArgs, createPiNativeHostBootstrap(cliArgs, { preloadedHeadless }));
}
function isMainModule(entryArg, moduleUrl) {
  if (!entryArg) return false;
  const target = fileURLToPath2(moduleUrl);
  try {
    return realpathSync(entryArg) === realpathSync(target);
  } catch {
    return path5.resolve(entryArg) === path5.resolve(target);
  }
}
if (isMainModule(process.argv[1], import.meta.url)) {
  runNativeHostCli().catch((err) => {
    process.stderr.write(`metis-tui-host: ${err instanceof Error ? err.message : String(err)}
`);
    process.exitCode = 1;
  });
}
export {
  adaptRuntimeToAdapter,
  createBootPrompter,
  createPiNativeHostBootstrap,
  resolvePairedPiNativeHostUrl,
  runNativeHostCli
};
