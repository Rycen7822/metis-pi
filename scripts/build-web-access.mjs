#!/usr/bin/env node
// Builds the Web bundles with externals from the root dependency owner.
//
// Declared runtime dependencies stay external and resolve from node_modules.
// Pi host peerDependencies (typebox, @earendil-works/pi-*) are bridged through
// globalThis[Symbol.for("pi.host-modules.v1")] with native import() fallback
// so production git/npm installs without devDependencies work under native ESM.
//
// The standalone MCP bin (dist/mcp-cli.js) bundles typebox: it must run
// without Pi installed (resolving typebox from local or managed host during build).
import { chmodSync, readdirSync, readFileSync, rmSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import {
  collectReferencedHostExports,
  collectRuntimeHostExports,
  createHostBridgePlugin,
  resolveHostSpecifierUrl,
  resolveManagedHostNodeModules,
  rewriteHostDynamicImports,
  walkSourceFiles,
} from "./lib/host-modules.mjs";

const root = fileURLToPath(new URL("../", import.meta.url));
const webDir = path.join(root, "src/pi-web-access");
const pkg = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8"));
const hostNodeModules = resolveManagedHostNodeModules(process.env, { root });
const externals = [
  ...Object.keys(pkg.dependencies ?? {}),
  ...Object.keys(pkg.peerDependencies ?? {}),
  "@earendil-works/*",
];

// Native Node cannot load TS from node_modules. Bundle shared config into both
// dist/index.js and dist/mcp-cli.js while retaining its source origin for
// packaged TOML/guide resource URLs.
const standaloneConfig = {
  name: "metis-standalone-config",
  setup(b) {
    const source = fileURLToPath(new URL("../src/configuration/store.ts", import.meta.url));
    b.onLoad({ filter: /store\.ts$/ }, ({ path: filePath }) => {
      if (filePath !== source) return;
      return {
        contents: readFileSync(filePath, "utf8").replaceAll(
          "import.meta.url",
          'new URL("../../configuration/store.ts", import.meta.url).href',
        ),
        loader: "ts",
        resolveDir: fileURLToPath(new URL("../src/configuration/", import.meta.url)),
      };
    });
  },
};

const hostDynamicImports = {
  name: "metis-web-access-host-dynamic-imports",
  setup(b) {
    b.onLoad({ filter: /\.(?:ts|tsx|mts|mjs|js)$/ }, ({ path: filePath }) => {
      const full = path.resolve(filePath);
      if (!full.startsWith(webDir)) return undefined;
      const orig = readFileSync(full, "utf8");
      const rewritten = rewriteHostDynamicImports(orig);
      if (rewritten === orig) return undefined;
      const ext = path.extname(full);
      const loader = ext === ".ts" || ext === ".mts" ? "ts" : ext === ".tsx" ? "tsx" : "js";
      return { contents: rewritten, loader, resolveDir: path.dirname(full) };
    });
  },
};

const resolveHostTypebox = {
  name: "metis-host-typebox",
  setup(b) {
    b.onResolve({ filter: /^typebox(?:\/.*)?$/ }, (args) => {
      const resolvedUrl = resolveHostSpecifierUrl(args.path, { root, hostNodeModules });
      return resolvedUrl ? { path: fileURLToPath(resolvedUrl) } : undefined;
    });
  },
};

const webSourceFiles = walkSourceFiles(webDir);
const referencedHostExports = collectReferencedHostExports(webSourceFiles);
const runtimeHostExports = await collectRuntimeHostExports({ root, hostNodeModules });
const hostBridgePlugin = createHostBridgePlugin({
  referencedExports: referencedHostExports,
  runtimeExports: runtimeHostExports,
  interceptDynamic: false,
});

const options = {
  bundle: true,
  format: "esm",
  platform: "node",
  target: "node22.19",
  absWorkingDir: root,
  outdir: "src/pi-web-access/dist",
  outbase: "src/pi-web-access",
  logLevel: "info",
};
const dist = new URL(`../${options.outdir}/`, import.meta.url);
await build({
  ...options,
  plugins: [standaloneConfig, hostDynamicImports, hostBridgePlugin],
  entryPoints: ["src/pi-web-access/index.ts"],
  external: externals,
  splitting: false,
});
for (const name of readdirSync(dist)) {
  if (/^chunk-[A-Z0-9]{8}\.js$/.test(name)) rmSync(new URL(name, dist));
}
const builtIndex = readFileSync(new URL("index.js", dist), "utf8");
const forbiddenStatic = [
  /^\s*import\b[^;]*from\s+["'](?:typebox(?:\/[^"']*)?|@earendil-works\/pi-(?:coding-agent|ai|tui|agent-core)(?:\/[^"']*)?)["']/m,
  /^\s*import\b[^;]*from\s+["'][^"']+\.ts["']/m,
];
for (const pattern of forbiddenStatic) {
  const match = builtIndex.match(pattern);
  if (match) {
    throw new Error(`src/pi-web-access/dist/index.js leaked forbidden static import: ${match[0]}`);
  }
}

await build({
  ...options,
  plugins: [standaloneConfig, resolveHostTypebox],
  entryPoints: ["src/pi-web-access/mcp-cli.ts"],
  external: externals.filter((name) => name !== "typebox"),
});
chmodSync(new URL("../src/pi-web-access/dist/mcp-cli.js", import.meta.url), 0o755);
