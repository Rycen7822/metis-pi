import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { existsSync, readFileSync, statSync } from "node:fs";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import { fileHash } from "./lib/native-assets.mjs";

const root = fileURLToPath(new URL("../", import.meta.url));
const rootPkg = JSON.parse(readFileSync(join(root, "package.json"), "utf8"));

for (const [platform, arch] of [["linux", "x64"], ["win32", "x64"]]) {
  const pkgName = `@rycen7822/metis-native-${platform}-${arch}`;
  const pkgPath = join(root, `packages/metis-native-${platform}-${arch}/package.json`);
  const pkg = JSON.parse(readFileSync(pkgPath, "utf8"));
  assert.equal(pkg.name, pkgName, `${pkgPath}: unexpected package name`);
  assert.equal(pkg.version, rootPkg.version, `${pkgPath}: version must match root package.json (${rootPkg.version})`);
  assert.equal(rootPkg.optionalDependencies?.[pkgName], rootPkg.version, `root optionalDependencies missing ${pkgName}`);
  assert.deepEqual(pkg.os, [platform], `${pkgPath}: os mismatch`);
  assert.deepEqual(pkg.cpu, [arch], `${pkgPath}: cpu mismatch`);
}

const rerankerDir = join(root, "src/pi-session-recall/assets/models/fleet-reranker-19m");
const rerankerManifest = JSON.parse(readFileSync(join(rerankerDir, "manifest.json"), "utf8"));
assert.equal(rerankerManifest.model_id, "fleet-reranker-19m");
for (const [rel, sha256] of Object.entries(rerankerManifest.artifact_sha256)) {
  assert.equal(fileHash(join(rerankerDir, rel)), sha256, `Bundled reranker artifact ${rel} differs from manifest.json`);
}

if (process.arch !== "x64" || !["linux", "win32"].includes(process.platform)) {
  console.log("Platform optional package metadata and bundled fleet-reranker-19m verified.");
  process.exit(0);
}

const pkgDir = join(root, `packages/metis-native-${process.platform}-x64`);
const allowMissing = process.argv.includes("--allow-missing-binaries");
if (!existsSync(join(pkgDir, "bin"))) {
  if (allowMissing) {
    console.log("No locally staged native binaries found; metadata and fleet-reranker-19m verified.");
    process.exit(0);
  }
  throw new Error(`Missing locally built binaries in packages/metis-native-${process.platform}-x64/bin; run npm run build:native.`);
}

const builders = [
  `native/tools/build-${process.platform}-x64.mjs`,
  `native/tools/build-addon-${process.platform}-x64.mjs`,
  `native/tools/build-subagent-${process.platform}-x64.mjs`,
  `native/tui/build-${process.platform}-x64.mjs`,
];
if (process.platform === "linux") builders.push("scripts/build-session-recall.mjs");

for (const script of builders) {
  const result = spawnSync(process.execPath, [script, "verify"], { cwd: root, stdio: "inherit" });
  if (result.error) throw result.error;
  if (result.status !== 0) process.exit(result.status ?? 1);
}

const unifiedManifestPath = join(pkgDir, "manifest.json");
if (existsSync(unifiedManifestPath)) {
  const manifest = JSON.parse(readFileSync(unifiedManifestPath, "utf8"));
  for (const [name, rec] of Object.entries(manifest.binaries ?? {})) {
    const file = join(pkgDir, "bin", name);
    assert.equal(statSync(file).size, rec.bytes, `${name}: byte count mismatch`);
    assert.equal(fileHash(file), rec.sha256, `${name}: sha256 mismatch`);
  }
}
console.log(`Platform optional packages, host ${process.platform}-x64 binaries, and fleet-reranker-19m verified.`);
