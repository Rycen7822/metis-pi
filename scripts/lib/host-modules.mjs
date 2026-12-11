import { existsSync, lstatSync, readdirSync, readFileSync, realpathSync } from "node:fs";
import { homedir } from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";

export const HOST_SPECIFIERS = new Set([
  "@earendil-works/pi-coding-agent",
  "@earendil-works/pi-coding-agent/headless",
  "@earendil-works/pi-tui",
  "@earendil-works/pi-agent-core",
  "@earendil-works/pi-ai",
  "@earendil-works/pi-ai/compat",
  "@earendil-works/pi-ai/models",
  "@earendil-works/pi-ai/oauth",
  "@earendil-works/pi-ai/providers/all",
  "typebox",
  "typebox/compile",
  "typebox/value",
]);

const VALID_RELEASE_RE = /^[a-zA-Z0-9][a-zA-Z0-9._+-]{0,127}$/;
const IMPORT_CALL_RE = /\bimport\(\s*(["'])([^"']+)\1\s*\)/g;

function resolveAgentDir(env = process.env) {
  const raw = env.PI_CODING_AGENT_DIR || path.join(homedir(), ".pi", "agent");
  if (raw === "~") return homedir();
  if (raw.startsWith("~/") || (process.platform === "win32" && raw.startsWith("~\\"))) {
    return path.join(homedir(), raw.slice(2));
  }
  return path.resolve(raw);
}

function hasHostPackages(nodeModulesDir) {
  return Boolean(
    nodeModulesDir &&
      existsSync(path.join(nodeModulesDir, "@earendil-works", "pi-coding-agent", "package.json")) &&
      existsSync(path.join(nodeModulesDir, "typebox", "package.json")),
  );
}

function ancestorNodeModules(startDir, maxDepth = 8) {
  const dirs = [];
  let cur = path.resolve(startDir);
  for (let depth = 0; depth < maxDepth; depth++) {
    dirs.push(path.basename(cur) === "node_modules" ? cur : path.join(cur, "node_modules"));
    const parent = path.dirname(cur);
    if (parent === cur) break;
    cur = parent;
  }
  return dirs;
}

function findPiOnPath(env = process.env) {
  const pathEnv = env.PATH ?? "";
  const names = process.platform === "win32" ? ["pi.cmd", "pi.exe", "pi"] : ["pi"];
  for (const dir of pathEnv.split(path.delimiter).filter(Boolean)) {
    const cleanDir = dir.replace(/^"|"$/g, "");
    for (const name of names) {
      const candidate = path.join(cleanDir, name);
      if (!existsSync(candidate)) continue;
      try {
        const found = ancestorNodeModules(path.dirname(realpathSync(candidate))).find(hasHostPackages);
        if (found) return found;
      } catch {}
    }
  }
  return undefined;
}

export function resolveManagedHostNodeModules(env = process.env, { root } = {}) {
  const override = env.METIS_HOST_NODE_MODULES?.trim();
  if (override && existsSync(override)) return path.resolve(override);

  const managedRoot = path.resolve(env.PI_MANAGED_INSTALL_ROOT || path.join(resolveAgentDir(env), "install"));
  const pointer = path.join(managedRoot, "current-version");
  if (existsSync(pointer)) {
    try {
      const stat = lstatSync(pointer);
      if (stat.isFile() && !stat.isSymbolicLink() && stat.size <= 129) {
        const release = readFileSync(pointer, "utf8").trim();
        if (VALID_RELEASE_RE.test(release)) {
          const nm = path.join(managedRoot, "releases", release, "node_modules");
          if (hasHostPackages(nm)) return nm;
        }
      }
    } catch {}
  }

  if (root) {
    const found = ancestorNodeModules(root).find(hasHostPackages);
    if (found) return found;
  }

  return findPiOnPath(env);
}

function parsePackageSpecifier(spec) {
  if (!spec || spec.startsWith(".") || spec.startsWith("/") || spec.startsWith("node:") || spec.startsWith("file:")) {
    return undefined;
  }
  const parts = spec.split("/");
  if (spec.startsWith("@")) {
    if (parts.length < 2) return undefined;
    const name = `${parts[0]}/${parts[1]}`;
    const subpath = parts.length > 2 ? `./${parts.slice(2).join("/")}` : ".";
    return { name, subpath };
  }
  const name = parts[0];
  const subpath = parts.length > 1 ? `./${parts.slice(1).join("/")}` : ".";
  return { name, subpath };
}

function selectExportTarget(entry) {
  if (typeof entry === "string") return entry;
  if (!entry || typeof entry !== "object") return undefined;
  if (Array.isArray(entry)) {
    for (const item of entry) {
      const picked = selectExportTarget(item);
      if (picked) return picked;
    }
    return undefined;
  }
  for (const key of ["node", "import", "default", "require"]) {
    if (Object.hasOwn(entry, key)) {
      const picked = selectExportTarget(entry[key]);
      if (picked) return picked;
    }
  }
  return undefined;
}

function resolvePackageInNodeModules(spec, nodeModulesDir) {
  const parsed = parsePackageSpecifier(spec);
  if (!parsed || !nodeModulesDir) return undefined;
  const pkgDir = path.join(nodeModulesDir, ...parsed.name.split("/"));
  const pkgJsonPath = path.join(pkgDir, "package.json");
  if (!existsSync(pkgJsonPath)) return undefined;
  try {
    const pkg = JSON.parse(readFileSync(pkgJsonPath, "utf8"));
    let target;
    if (pkg.exports && typeof pkg.exports === "object" && !Array.isArray(pkg.exports)) {
      if (Object.hasOwn(pkg.exports, parsed.subpath)) {
        target = selectExportTarget(pkg.exports[parsed.subpath]);
      } else if (parsed.subpath === "." && !Object.keys(pkg.exports).some((k) => k.startsWith("."))) {
        target = selectExportTarget(pkg.exports);
      }
    } else if (parsed.subpath === "." && typeof pkg.exports === "string") {
      target = pkg.exports;
    }
    if (!target && parsed.subpath === ".") {
      target = typeof pkg.module === "string" ? pkg.module : typeof pkg.main === "string" ? pkg.main : "./index.js";
    }
    if (!target && !pkg.exports) {
      target = parsed.subpath;
    }
    if (!target) return undefined;
    const candidate = path.resolve(pkgDir, target);
    if (existsSync(candidate) && lstatSync(candidate).isFile()) {
      return pathToFileURL(candidate).href;
    }
    for (const ext of [".mjs", ".js", ".cjs"]) {
      if (existsSync(`${candidate}${ext}`)) return pathToFileURL(`${candidate}${ext}`).href;
    }
  } catch {}
  return undefined;
}

export function resolveHostSpecifierUrl(spec, { root, hostNodeModules } = {}) {
  const dirs = [
    ...(root ? ancestorNodeModules(root) : []),
    ...(hostNodeModules ? [path.resolve(hostNodeModules)] : []),
  ];
  for (const nm of dirs) {
    const resolved = resolvePackageInNodeModules(spec, nm);
    if (resolved) return resolved;
  }
  return undefined;
}

export function walkSourceFiles(dir, out = []) {
  if (!existsSync(dir)) return out;
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = path.join(dir, entry.name);
    if (entry.isDirectory()) {
      if (entry.name === "dist" || entry.name === "node_modules" || entry.name === "target" || entry.name === "test") {
        continue;
      }
      walkSourceFiles(full, out);
    } else if (entry.isFile() && /\.(?:ts|tsx|mts|mjs|js)$/.test(entry.name)) {
      out.push(full);
    }
  }
  return out;
}

export function collectReferencedHostExports(files, specifiers = HOST_SPECIFIERS) {
  const map = new Map();
  for (const spec of specifiers) map.set(spec, new Set());
  const importRe = /import\s+(?:type\s+)?([\s\S]*?)\s+from\s+["']([^"']+)["']/g;
  const exportFromRe = /export\s+(?:type\s+)?\{([\s\S]*?)\}\s+from\s+["']([^"']+)["']/g;
  const addNamed = (spec, block) => {
    const set = map.get(spec);
    if (!set) return;
    for (const raw of block.split(",")) {
      const cleaned = raw.trim().replace(/^type\s+/, "");
      if (!cleaned) continue;
      const orig = cleaned.split(/\s+as\s+/)[0].trim();
      if (/^[A-Za-z_$][A-Za-z0-9_$]*$/.test(orig) && orig !== "default") {
        set.add(orig);
      }
    }
  };
  for (const file of files) {
    const src = readFileSync(file, "utf8");
    for (const m of src.matchAll(importRe)) {
      const spec = m[2];
      if (!map.has(spec)) continue;
      const clause = m[1];
      const braceMatch = clause.match(/\{([\s\S]*?)\}/);
      if (braceMatch) addNamed(spec, braceMatch[1]);
      const nsMatch = clause.match(/\*\s+as\s+([A-Za-z_$][A-Za-z0-9_$]*)/);
      if (nsMatch) {
        const alias = nsMatch[1];
        const propRe = new RegExp(`\\b${alias}\\.([A-Za-z_$][A-Za-z0-9_$]*)`, "g");
        const set = map.get(spec);
        for (const pm of src.matchAll(propRe)) {
          if (pm[1] !== "default") set.add(pm[1]);
        }
      }
    }
    for (const m of src.matchAll(exportFromRe)) {
      if (map.has(m[2])) addNamed(m[2], m[1]);
    }
  }
  return map;
}

export async function collectRuntimeHostExports({ root, hostNodeModules, specifiers = HOST_SPECIFIERS } = {}) {
  const cache = new Map();
  for (const spec of specifiers) {
    if (cache.has(spec)) continue;
    try {
      const resolvedUrl = resolveHostSpecifierUrl(spec, { root, hostNodeModules });
      const mod = resolvedUrl ? await import(resolvedUrl) : await import(spec);
      cache.set(
        spec,
        Object.keys(mod).filter((k) => k !== "default" && /^[A-Za-z_$][A-Za-z0-9_$]*$/.test(k)),
      );
    } catch {
      cache.set(spec, []);
    }
  }
  return cache;
}

export function isRuntimeImportMatch(src, match, offset) {
  const before = src.slice(Math.max(0, offset - 20), offset);
  if (/\btypeof\s+$/.test(before)) return false;
  const after = src.slice(offset + match.length, offset + match.length + 24);
  return !/^\s*\.(?!then\b|catch\b|finally\b)[A-Za-z_$]/.test(after);
}

export function rewriteHostDynamicImports(src, specifiers = HOST_SPECIFIERS) {
  if (!src.includes("import(")) return src;
  return src.replace(IMPORT_CALL_RE, (match, _quote, spec, offset) => {
    if (!specifiers.has(spec) || !isRuntimeImportMatch(src, match, offset)) return match;
    const specJson = JSON.stringify(spec);
    return `(Promise.resolve(globalThis[globalThis.Symbol.for("pi.host-modules.v1")]?.[${specJson}]).then((__m)=>__m??import(${specJson})))`;
  });
}

export function createHostBridgePlugin({
  referencedExports,
  runtimeExports,
  specifiers = HOST_SPECIFIERS,
  interceptDynamic = false,
} = {}) {
  return {
    name: "metis-host-modules-bridge",
    setup(b) {
      b.onResolve({ filter: /.*/ }, (args) => {
        if (args.namespace === "metis-host-mod") {
          return { path: args.path, external: true };
        }
        if (!interceptDynamic && args.kind === "dynamic-import") {
          return undefined;
        }
        return specifiers.has(args.path) ? { namespace: "metis-host-mod", path: args.path } : undefined;
      });
      b.onLoad({ filter: /.*/, namespace: "metis-host-mod" }, (args) => {
        const spec = args.path;
        const names = new Set([
          ...(referencedExports?.get(spec) ?? []),
          ...(runtimeExports?.get(spec) ?? []),
        ]);
        const isCodingAgentRoot = spec === "@earendil-works/pi-coding-agent";
        const specJson = JSON.stringify(spec);
        const loaderExpr = isCodingAgentRoot
          ? `await (async () => {
  const __map = globalThis[globalThis.Symbol.for("pi.host-modules.v1")];
  if (__map?.[${specJson}]) return __map[${specJson}];
  if ((globalThis[globalThis.Symbol.for("metis-pi.native-ui-host-active-count.v1")] ?? 0) > 0) {
    try { return await import("@earendil-works/pi-coding-agent/headless"); } catch {}
  }
  return await import("@earendil-works/pi-coding-agent");
})()`
          : `(globalThis[globalThis.Symbol.for("pi.host-modules.v1")]?.[${specJson}] ?? await import(${specJson}))`;
        const lines = [
          `const __m = ${loaderExpr};`,
          ...[...names].sort().map((k) => `export const ${k} = __m.${k};`),
          `export default __m.default ?? __m;`,
        ];
        return { contents: lines.join("\n"), loader: "js" };
      });
    },
  };
}
