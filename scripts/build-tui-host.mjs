#!/usr/bin/env node
// Builds the standalone release-paired headless host bundle (`src/tui-host/dist/metis-tui-host.mjs`).
// Verifies via esbuild metafile that zero `@earendil-works/pi-tui` or `modes/interactive` modules enter the bundle.
import { chmodSync, mkdirSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";

const root = fileURLToPath(new URL("../", import.meta.url));
const outfile = resolve(root, "src/tui-host/dist/metis-tui-host.mjs");
mkdirSync(dirname(outfile), { recursive: true });

const result = await build({
	absWorkingDir: root,
	banner: {
		js: 'import { createRequire as __metisCreateRequire } from "node:module"; const require = __metisCreateRequire(import.meta.url);',
	},
	bundle: true,
	entryPoints: ["src/tui-host/cli.ts"],
	external: ["@earendil-works/*"],
	format: "esm",
	logLevel: "warning",
	metafile: true,
	outfile,
	platform: "node",
	target: "node22.19",
});

const forbidden = [];
for (const [inputPath, info] of Object.entries(result.metafile.inputs)) {
	if (inputPath.includes("pi-tui") || inputPath.includes("modes/interactive")) {
		forbidden.push(`input:${inputPath}`);
	}
	for (const imp of info.imports) {
		if (imp.path === "@earendil-works/pi-tui" || imp.path.startsWith("@earendil-works/pi-tui/") || imp.path.includes("modes/interactive")) {
			forbidden.push(`import:${inputPath} -> ${imp.path}`);
		}
	}
}
if (forbidden.length > 0) {
	throw new Error(`metis-tui-host bundle must not import pi-tui/interactive:\n${forbidden.join("\n")}`);
}

chmodSync(outfile, 0o755);
const bytes = Object.values(result.metafile.outputs).reduce((acc, out) => acc + out.bytes, 0);
console.log(`Built src/tui-host/dist/metis-tui-host.mjs (${(bytes / 1024).toFixed(1)} KiB, 0 pi-tui imports)`);
