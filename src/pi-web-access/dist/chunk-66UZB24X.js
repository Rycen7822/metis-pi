// src/pi-web-access/native-worker.ts
import { spawn } from "node:child_process";
import { createHash, randomBytes } from "node:crypto";
import { accessSync, constants as fsConstants, existsSync, statSync, unlinkSync } from "node:fs";
import { unlink, writeFile } from "node:fs/promises";
import net from "node:net";
import { tmpdir, userInfo } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
var DEFAULT_IDLE_MS = 6e4;
var MIN_IDLE_MS = 25;
var MAX_IDLE_MS = 6e5;
var MAX_RESPONSE_LINE_BYTES = 32 * 1024 * 1024;
var MAX_STDERR_BYTES = 4096;
var PDF_INLINE_MAX_BYTES = 8 * 1024 * 1024;
var DISABLED_ENV_VALUES = /* @__PURE__ */ new Set(["", "0", "false", "off", "none", "disabled"]);
var activeWorker = null;
var nextRequestId = 1;
var exitHookRegistered = false;
function isExecutableFile(path) {
  if (!existsSync(path)) return false;
  if (process.platform === "win32") return true;
  try {
    accessSync(path, fsConstants.X_OK);
    return true;
  } catch {
    return false;
  }
}
function bundledBinaryCandidates() {
  const platformDir = `${process.platform}-${process.arch}`;
  const binName = process.platform === "win32" ? "metis_web_worker.exe" : "metis_web_worker";
  const rel = `assets/native-tools/web/${platformDir}/${binName}`;
  return [
    fileURLToPath(new URL(`../../${rel}`, import.meta.url)),
    fileURLToPath(new URL(`../../../${rel}`, import.meta.url))
  ];
}
function resolveNativeWebWorkerBin() {
  const envValue = process.env.METIS_WEB_WORKER_BIN;
  if (envValue !== void 0) {
    const trimmed = envValue.trim();
    if (DISABLED_ENV_VALUES.has(trimmed.toLowerCase())) return null;
    return isExecutableFile(trimmed) ? trimmed : null;
  }
  for (const candidate of bundledBinaryCandidates()) {
    if (isExecutableFile(candidate)) return candidate;
  }
  return null;
}
function isNativeWebWorkerAvailable() {
  return resolveNativeWebWorkerBin() !== null;
}
function resolveIdleMs() {
  const raw = process.env.METIS_WEB_WORKER_IDLE_MS;
  if (raw === void 0 || !raw.trim()) return DEFAULT_IDLE_MS;
  const parsed = Number(raw);
  if (!Number.isFinite(parsed) || parsed <= 0) return DEFAULT_IDLE_MS;
  return Math.min(MAX_IDLE_MS, Math.max(MIN_IDLE_MS, Math.floor(parsed)));
}
function createAbortError(message = "Aborted") {
  return new DOMException(message, "AbortError");
}
function isAbortErr(err) {
  return err instanceof DOMException && (err.name === "AbortError" || err.name === "TimeoutError") || err instanceof Error && err.name === "AbortError";
}
function setHandleRef(handle, active) {
  if (!handle || typeof handle !== "object") return;
  const method = active ? "ref" : "unref";
  const fn = handle[method];
  if (typeof fn === "function") fn.call(handle);
}
function updateWorkerRefs(worker) {
  const active = worker.pending.size > 0;
  setHandleRef(worker.child, active);
  setHandleRef(worker.child.stdin, active);
  setHandleRef(worker.child.stdout, active);
  setHandleRef(worker.child.stderr, active);
}
function clearIdleTimer(worker) {
  if (worker.idleTimer !== null) {
    clearTimeout(worker.idleTimer);
    worker.idleTimer = null;
  }
}
function scheduleIdleShutdown(worker) {
  clearIdleTimer(worker);
  if (worker.closed || worker.pending.size > 0) return;
  worker.idleTimer = setTimeout(() => {
    worker.idleTimer = null;
    if (!worker.closed && worker.pending.size === 0) {
      terminateWorker(worker, false);
    }
  }, worker.idleMs);
  worker.idleTimer.unref();
}
async function sweepDiscardedSpillPaths(worker) {
  if (worker.discardedSpillPaths.size === 0) return;
  const paths = [...new Set(worker.discardedSpillPaths.values())];
  worker.discardedSpillPaths.clear();
  await Promise.all(paths.map((p) => unlink(p).catch(() => {
  })));
}
function waitWorkerExitBounded(worker, timeoutMs) {
  return new Promise((resolve) => {
    let done = false;
    setHandleRef(worker.child, true);
    const finish = () => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      setHandleRef(worker.child, false);
      resolve();
    };
    const timer = setTimeout(finish, timeoutMs);
    void worker.exitPromise.then(finish, finish);
  });
}
function failAllPending(worker, err) {
  const entries = [...worker.pending.entries()];
  worker.pending.clear();
  for (const [id, entry] of entries) {
    if (entry.spillPath) worker.discardedSpillPaths.set(id, entry.spillPath);
    entry.cleanup();
    entry.reject(err);
  }
}
function terminateWorker(worker, forceKill, reason) {
  if (worker.closed) return;
  worker.closed = true;
  clearIdleTimer(worker);
  if (activeWorker === worker) activeWorker = null;
  failAllPending(worker, reason ?? new Error("Native web worker closed"));
  updateWorkerRefs(worker);
  try {
    if (!worker.child.stdin.destroyed) worker.child.stdin.end();
  } catch {
  }
  if (forceKill) {
    try {
      worker.child.kill("SIGKILL");
    } catch {
    }
    return;
  }
  const killTimer = setTimeout(() => {
    try {
      if (worker.child.exitCode === null && worker.child.signalCode === null) {
        worker.child.kill("SIGKILL");
      }
    } catch {
    }
  }, 1e3);
  killTimer.unref();
}
function ensureExitHook() {
  if (exitHookRegistered) return;
  exitHookRegistered = true;
  process.once("exit", () => {
    if (activeWorker) {
      if (!activeWorker.closed) {
        try {
          activeWorker.child.kill("SIGKILL");
        } catch {
        }
      }
      for (const p of activeWorker.discardedSpillPaths.values()) {
        try {
          unlinkSync(p);
        } catch {
        }
      }
      for (const entry of activeWorker.pending.values()) {
        if (entry.spillPath) {
          try {
            unlinkSync(entry.spillPath);
          } catch {
          }
        }
      }
    }
  });
}
function handleStdoutData(worker, chunk) {
  if (worker.closed) return;
  let offset = 0;
  while (offset < chunk.length) {
    const nlIndex = chunk.indexOf(10, offset);
    if (nlIndex === -1) {
      const tail = offset === 0 ? chunk : chunk.subarray(offset);
      worker.stdoutBytes += tail.length;
      if (worker.stdoutBytes > MAX_RESPONSE_LINE_BYTES) {
        terminateWorker(
          worker,
          true,
          new Error(`Native web worker response exceeded ${MAX_RESPONSE_LINE_BYTES} bytes`)
        );
        return;
      }
      worker.stdoutChunks.push(tail);
      return;
    }
    const part = chunk.subarray(offset, nlIndex);
    worker.stdoutBytes += part.length;
    if (worker.stdoutBytes > MAX_RESPONSE_LINE_BYTES) {
      terminateWorker(
        worker,
        true,
        new Error(`Native web worker response exceeded ${MAX_RESPONSE_LINE_BYTES} bytes`)
      );
      return;
    }
    worker.stdoutChunks.push(part);
    const lineBuf = worker.stdoutChunks.length === 1 ? worker.stdoutChunks[0] : Buffer.concat(worker.stdoutChunks, worker.stdoutBytes);
    worker.stdoutChunks = [];
    worker.stdoutBytes = 0;
    offset = nlIndex + 1;
    processResponseLine(worker, lineBuf.toString("utf8").trim());
  }
}
function processResponseLine(worker, line) {
  if (!line) return;
  let parsed;
  try {
    parsed = JSON.parse(line);
  } catch (err) {
    terminateWorker(
      worker,
      true,
      new Error(`Native web worker returned malformed JSON: ${err instanceof Error ? err.message : String(err)}`)
    );
    return;
  }
  if (typeof parsed.id !== "number") return;
  const pending = worker.pending.get(parsed.id);
  if (!pending) {
    const paths = /* @__PURE__ */ new Set();
    const tracked = worker.discardedSpillPaths.get(parsed.id);
    if (tracked) {
      worker.discardedSpillPaths.delete(parsed.id);
      paths.add(tracked);
    }
    if (parsed.ok && parsed.result && typeof parsed.result === "object") {
      const bodyPath = parsed.result.bodyPath;
      if (typeof bodyPath === "string") paths.add(bodyPath);
    }
    for (const p of paths) void unlink(p).catch(() => {
    });
    return;
  }
  worker.pending.delete(parsed.id);
  worker.discardedSpillPaths.delete(parsed.id);
  pending.cleanup();
  updateWorkerRefs(worker);
  if (worker.pending.size === 0) scheduleIdleShutdown(worker);
  if (parsed.ok) {
    pending.resolve(parsed.result);
  } else {
    pending.reject(new Error(parsed.error || "Native web worker operation failed"));
  }
}
function spawnWorker(binPath, idleMs) {
  ensureExitHook();
  const child = spawn(binPath, ["--idle-ms", String(idleMs)], {
    stdio: ["pipe", "pipe", "pipe"],
    windowsHide: true
  });
  let resolveExit;
  const exitPromise = new Promise((resolve) => {
    resolveExit = resolve;
  });
  const worker = {
    binPath,
    idleMs,
    child,
    pending: /* @__PURE__ */ new Map(),
    discardedSpillPaths: /* @__PURE__ */ new Map(),
    exitPromise,
    stdoutChunks: [],
    stdoutBytes: 0,
    stderrTail: "",
    idleTimer: null,
    closed: false
  };
  child.stdout.on("data", (chunk) => {
    handleStdoutData(worker, chunk);
  });
  child.stderr.on("data", (chunk) => {
    const combined = worker.stderrTail + chunk.toString("utf8");
    worker.stderrTail = combined.length > MAX_STDERR_BYTES ? combined.slice(-MAX_STDERR_BYTES) : combined;
  });
  child.stdin.on("error", (err) => {
    terminateWorker(worker, true, new Error(`Native web worker stdin error: ${err.message}`));
  });
  child.on("error", (err) => {
    terminateWorker(worker, true, new Error(`Native web worker spawn error: ${err.message}`));
    void sweepDiscardedSpillPaths(worker).finally(resolveExit);
  });
  child.on("exit", (code, sig) => {
    const detail = worker.stderrTail.trim();
    const msg = `Native web worker exited (code=${code ?? "null"}, signal=${sig ?? "null"})${detail ? `: ${detail}` : ""}`;
    terminateWorker(worker, false, new Error(msg));
    void sweepDiscardedSpillPaths(worker).finally(resolveExit);
  });
  updateWorkerRefs(worker);
  return worker;
}
function getOrSpawnWorker() {
  const binPath = resolveNativeWebWorkerBin();
  if (!binPath) {
    if (activeWorker) terminateWorker(activeWorker, false);
    return null;
  }
  const idleMs = resolveIdleMs();
  if (activeWorker && !activeWorker.closed) {
    if (activeWorker.binPath === binPath && activeWorker.idleMs === idleMs) {
      return activeWorker;
    }
    terminateWorker(activeWorker, false);
  }
  activeWorker = spawnWorker(binPath, idleMs);
  return activeWorker;
}
async function sendWorkerRequest(op, payload, options) {
  const signal = options?.signal;
  if (signal?.aborted) throw createAbortError();
  const worker = getOrSpawnWorker();
  if (!worker) return null;
  const id = nextRequestId++;
  const spillPath = options?.spillPath;
  const serialized = `${JSON.stringify(
    { id, op, ...payload },
    (_key, value) => typeof value === "string" && /[\uD800-\uDFFF]/.test(value) ? Buffer.from(value, "utf8").toString("utf8") : value
  )}
`;
  return await new Promise((resolve, reject) => {
    let settled = false;
    let timeoutTimer = null;
    const cleanup = () => {
      if (timeoutTimer !== null) {
        clearTimeout(timeoutTimer);
        timeoutTimer = null;
      }
      signal?.removeEventListener("abort", onAbort);
    };
    const abandonPending = (err) => {
      if (settled) return;
      settled = true;
      worker.pending.delete(id);
      cleanup();
      if (spillPath) worker.discardedSpillPaths.set(id, spillPath);
      if (worker.pending.size === 0) {
        terminateWorker(worker, true, err);
        if (spillPath) {
          void waitWorkerExitBounded(worker, 500).then(async () => {
            worker.discardedSpillPaths.delete(id);
            await unlink(spillPath).catch(() => {
            });
          }).finally(() => reject(err));
          return;
        }
      } else {
        updateWorkerRefs(worker);
      }
      reject(err);
    };
    const onAbort = () => abandonPending(createAbortError());
    if (signal) {
      signal.addEventListener("abort", onAbort, { once: true });
    }
    if (options?.timeoutMs !== void 0 && Number.isFinite(options.timeoutMs) && options.timeoutMs > 0) {
      timeoutTimer = setTimeout(() => {
        abandonPending(new Error("Native web worker request timed out"));
      }, Math.ceil(options.timeoutMs));
      timeoutTimer.unref();
    }
    clearIdleTimer(worker);
    worker.pending.set(id, {
      resolve: (val) => {
        if (settled) return;
        settled = true;
        resolve(val);
      },
      reject: (err) => {
        if (settled) return;
        settled = true;
        reject(err);
      },
      cleanup,
      ...spillPath ? { spillPath } : {}
    });
    updateWorkerRefs(worker);
    try {
      worker.child.stdin.write(serialized, "utf8", (err) => {
        if (err && !settled) {
          settled = true;
          worker.pending.delete(id);
          cleanup();
          updateWorkerRefs(worker);
          if (spillPath) void unlink(spillPath).catch(() => {
          });
          reject(err);
        }
      });
    } catch (err) {
      if (!settled) {
        settled = true;
        worker.pending.delete(id);
        cleanup();
        updateWorkerRefs(worker);
        if (spillPath) void unlink(spillPath).catch(() => {
        });
        reject(err instanceof Error ? err : new Error(String(err)));
      }
    }
  });
}
async function readFetchCachePageWithNativeWorker(request, options) {
  try {
    const raw = await sendWorkerRequest("read_fetch_cache_page", { ...request }, options);
    if (!raw || typeof raw !== "object") return null;
    const { url, title, contentLength, text, utf16Le } = raw;
    if (typeof url !== "string" || url.length > 8192 || typeof title !== "string" || title.length > 8192 || typeof contentLength !== "number" || !Number.isSafeInteger(contentLength) || contentLength < request.offset || contentLength > request.size) return null;
    const length = Math.min(request.limit, contentLength - request.offset);
    if (typeof text === "string" && text.length === length) return { url, title, contentLength, text };
    if (typeof utf16Le !== "string" || utf16Le.length !== 4 * Math.ceil(length * 2 / 3)) return null;
    const bytes = Buffer.from(utf16Le, "base64");
    if (bytes.length !== length * 2) return null;
    return { url, title, contentLength, text: bytes.toString("utf16le") };
  } catch {
    options.signal?.throwIfAborted();
    return null;
  }
}
function isValidDeclaredLinks(value) {
  if (!Array.isArray(value)) return false;
  return value.every((entry) => {
    if (!entry || typeof entry !== "object") return false;
    const e = entry;
    return typeof e.url === "string" && Array.isArray(e.relations) && e.relations.every((r) => typeof r === "string") && (e.type === void 0 || typeof e.type === "string");
  });
}
async function extractHtmlWithNativeWorker(html, url, options) {
  if (options?.signal?.aborted) throw createAbortError();
  try {
    const payload = { html, url };
    if (options?.linkHeader) payload.link_header = options.linkHeader;
    const raw = await sendWorkerRequest("extract_html", payload, options);
    if (!raw || typeof raw !== "object") return null;
    const obj = raw;
    if (typeof obj.title !== "string" || typeof obj.content !== "string" || typeof obj.useful !== "boolean") {
      return null;
    }
    return {
      title: obj.title,
      content: obj.content,
      declaredLinks: isValidDeclaredLinks(obj.declaredLinks) ? obj.declaredLinks : [],
      useful: obj.useful
    };
  } catch (err) {
    if (options?.signal?.aborted || isAbortErr(err)) throw err;
    return null;
  }
}
async function extractPdfWithNativeWorker(buffer, maxPages, options) {
  if (options?.signal?.aborted) throw createAbortError();
  if (!isNativeWebWorkerAvailable()) return null;
  let tempPath = null;
  try {
    const payload = {
      max_pages: Math.max(1, Math.floor(maxPages))
    };
    if (buffer.byteLength <= PDF_INLINE_MAX_BYTES) {
      payload.bytes_base64 = Buffer.from(buffer).toString("base64");
    } else {
      tempPath = join(tmpdir(), `metis-pdf-${process.pid}-${randomBytes(12).toString("hex")}.pdf`);
      await writeFile(tempPath, new Uint8Array(buffer), { mode: 384 });
      if (options?.signal?.aborted) throw createAbortError();
      payload.path = tempPath;
    }
    const raw = await sendWorkerRequest("extract_pdf", payload, options);
    if (!raw || typeof raw !== "object") return null;
    const obj = raw;
    if (typeof obj.supported !== "boolean" || typeof obj.text !== "string" || typeof obj.totalPages !== "number") {
      return null;
    }
    return {
      text: obj.text,
      pages: Array.isArray(obj.pages) ? obj.pages : [],
      pagesExtracted: typeof obj.pagesExtracted === "number" ? obj.pagesExtracted : 0,
      totalPages: obj.totalPages,
      ...typeof obj.title === "string" ? { title: obj.title } : {},
      ...typeof obj.author === "string" ? { author: obj.author } : {},
      supported: obj.supported
    };
  } catch (err) {
    if (options?.signal?.aborted || isAbortErr(err)) throw err;
    return null;
  } finally {
    if (tempPath) {
      await unlink(tempPath).catch(() => {
      });
    }
  }
}
async function checkSsrfIpWithNativeWorker(ip, allowRanges, options) {
  if (options?.signal?.aborted) throw createAbortError();
  try {
    const raw = await sendWorkerRequest(
      "check_ssrf_ip",
      { ip, ...allowRanges ? { allow_ranges: allowRanges } : {} },
      options
    );
    if (!raw || typeof raw !== "object") return null;
    const obj = raw;
    if (typeof obj.allowed !== "boolean" || typeof obj.normalizedIp !== "string") return null;
    return {
      allowed: obj.allowed,
      normalizedIp: obj.normalizedIp,
      family: obj.family === 6 ? 6 : 4,
      ...typeof obj.reason === "string" ? { reason: obj.reason } : {},
      ...obj.fakeIpHint === true ? { fakeIpHint: true } : {}
    };
  } catch (err) {
    if (options?.signal?.aborted || isAbortErr(err)) throw err;
    return null;
  }
}
async function fetchAndExtractWithNativeWorker(params, options) {
  if (options?.signal?.aborted) throw createAbortError();
  const wantsSpill = (params.pdfMaxBytes ?? 0) > 0 || (params.imageMaxBytes ?? 0) > 0;
  const spillPath = wantsSpill ? join(tmpdir(), `metis-web-spill-${process.pid}-${randomBytes(12).toString("hex")}.bin`) : void 0;
  try {
    const payload = {
      url: params.url,
      ...params.headers ? { headers: params.headers } : {},
      ...params.timeoutMs !== void 0 ? { timeout_ms: Math.ceil(params.timeoutMs) } : {},
      ...params.maxBytes !== void 0 ? { max_bytes: Math.floor(params.maxBytes) } : {},
      ...params.maxRedirects !== void 0 ? { max_redirects: params.maxRedirects } : {},
      ...params.allowRanges ? { allow_ranges: params.allowRanges } : {},
      ...params.proxyUrl ? { proxy_url: params.proxyUrl } : {},
      ...params.extractHtml !== void 0 ? { extract_html: params.extractHtml } : {},
      ...params.extractPdf !== void 0 ? { extract_pdf: params.extractPdf } : {},
      ...params.maxPdfPages !== void 0 ? { max_pdf_pages: params.maxPdfPages } : {},
      ...params.pdfMaxBytes !== void 0 ? { pdf_max_bytes: Math.max(0, Math.floor(params.pdfMaxBytes)) } : {},
      ...params.imageMaxBytes !== void 0 ? { image_max_bytes: Math.max(0, Math.floor(params.imageMaxBytes)) } : {},
      ...spillPath ? { spill_path: spillPath } : {}
    };
    const raw = await sendWorkerRequest(
      "fetch_and_extract",
      payload,
      spillPath ? { ...options, spillPath } : options
    );
    if (!raw || typeof raw !== "object") {
      if (spillPath) await unlink(spillPath).catch(() => {
      });
      return null;
    }
    const obj = raw;
    const bodyPath = typeof obj.bodyPath === "string" ? obj.bodyPath : void 0;
    if (options?.signal?.aborted) {
      if (bodyPath) await unlink(bodyPath).catch(() => {
      });
      if (spillPath && spillPath !== bodyPath) await unlink(spillPath).catch(() => {
      });
      throw createAbortError();
    }
    if (typeof obj.status !== "number" || typeof obj.kind !== "string") {
      if (bodyPath) await unlink(bodyPath).catch(() => {
      });
      if (spillPath && spillPath !== bodyPath) await unlink(spillPath).catch(() => {
      });
      return null;
    }
    return {
      status: obj.status,
      statusText: typeof obj.statusText === "string" ? obj.statusText : "",
      finalUrl: typeof obj.finalUrl === "string" ? obj.finalUrl : params.url,
      contentType: typeof obj.contentType === "string" ? obj.contentType : "",
      mimeType: typeof obj.mimeType === "string" ? obj.mimeType : "",
      ...typeof obj.linkHeader === "string" ? { linkHeader: obj.linkHeader } : {},
      kind: obj.kind,
      ...typeof obj.title === "string" ? { title: obj.title } : {},
      ...typeof obj.content === "string" ? { content: obj.content } : {},
      ...isValidDeclaredLinks(obj.declaredLinks) ? { declaredLinks: obj.declaredLinks } : {},
      ...typeof obj.useful === "boolean" ? { useful: obj.useful } : {},
      ...obj.isCloudflare === true ? { isCloudflare: true } : {},
      ...obj.isJsRendered === true ? { isJsRendered: true } : {},
      ...typeof obj.rscHtml === "string" ? { rscHtml: obj.rscHtml } : {},
      ...obj.pdf && typeof obj.pdf === "object" ? { pdf: obj.pdf } : {},
      ...typeof obj.bodyText === "string" ? { bodyText: obj.bodyText } : {},
      ...bodyPath ? { bodyPath } : {},
      ...typeof obj.error === "string" ? { error: obj.error } : {},
      ...typeof obj.failure === "string" ? { failure: obj.failure } : {}
    };
  } catch (err) {
    if (options?.signal?.aborted || isAbortErr(err)) throw err;
    if (err instanceof Error && err.message.startsWith("Blocked internal ")) throw err;
    return null;
  }
}
function resolveSharedWebWorkerEndpoint(binPath) {
  let fingerprint = binPath;
  try {
    const st = statSync(binPath);
    fingerprint = `${binPath}:${st.size}:${Math.trunc(st.mtimeMs)}`;
  } catch {
  }
  const hash = createHash("sha256").update(fingerprint).digest("hex").slice(0, 12);
  if (process.platform === "win32") {
    const user = (process.env.USERNAME || "user").replace(/[^a-zA-Z0-9_-]/g, "_").slice(0, 24);
    return `\\\\.\\pipe\\metis-web-${user}-${hash}`;
  }
  const uid = typeof process.getuid === "function" ? String(process.getuid()) : userInfo().username;
  return join(tmpdir(), `metis-web-${uid}`, `worker-${hash}.sock`);
}
async function pingSharedWebWorker(endpoint, timeoutMs = 1500) {
  return await new Promise((resolve) => {
    const socket = net.createConnection(endpoint);
    let buf = "";
    let done = false;
    const finish = (val) => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      socket.destroy();
      resolve(val);
    };
    const timer = setTimeout(() => finish(null), timeoutMs);
    timer.unref();
    socket.on("connect", () => {
      socket.write('{"id":1,"op":"ping"}\n');
    });
    socket.on("data", (chunk) => {
      buf += chunk.toString("utf8");
      const nl = buf.indexOf("\n");
      if (nl < 0) return;
      try {
        const parsed = JSON.parse(buf.slice(0, nl));
        const pid = parsed.result?.pid;
        finish(parsed.ok && typeof pid === "number" ? { pid } : null);
      } catch {
        finish(null);
      }
    });
    socket.on("error", () => finish(null));
  });
}
function getActiveNativeWebWorkerPid() {
  if (!activeWorker || activeWorker.closed) return null;
  return activeWorker.child.pid ?? null;
}
async function shutdownNativeWebWorker() {
  const worker = activeWorker;
  if (!worker || worker.closed) return;
  terminateWorker(worker, false);
  setHandleRef(worker.child, true);
  try {
    await worker.exitPromise;
  } finally {
    setHandleRef(worker.child, false);
  }
}

export {
  resolveNativeWebWorkerBin,
  isNativeWebWorkerAvailable,
  readFetchCachePageWithNativeWorker,
  extractHtmlWithNativeWorker,
  extractPdfWithNativeWorker,
  checkSsrfIpWithNativeWorker,
  fetchAndExtractWithNativeWorker,
  resolveSharedWebWorkerEndpoint,
  pingSharedWebWorker,
  getActiveNativeWebWorkerPid,
  shutdownNativeWebWorker
};
