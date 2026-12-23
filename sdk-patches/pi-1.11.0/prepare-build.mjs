#!/usr/bin/env node
// Prepare a private Linux/WSL build tree without applying patches or running npm lifecycle hooks.
import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import { cp, lstat, mkdir, readFile, readdir, writeFile } from "node:fs/promises";
import { resolve } from "node:path";
import { sdkPackageDir, sdkPackages, sdkRuntimePackages, sdkUpstreamCommit, sdkVersion } from "../../src/pi-sdk/artifact.mjs";

const [sourceArgument, stageArgument] = process.argv.slice(2);
if (!sourceArgument || !stageArgument || process.platform === "win32") {
  throw new Error("Usage (Linux/WSL): node prepare-build.mjs <pi-source-checkout> <new-dependency-stage>");
}
const source = resolve(sourceArgument);
const stage = resolve(stageArgument);
const target = resolve(source, "node_modules");
const readJson = async file => JSON.parse(await readFile(file, "utf8"));
const manifest = directory => readJson(resolve(directory, "package.json"));
const json = data => JSON.stringify(data, null, 2) + "\n";
const git = args => execFileSync("git", ["-C", source, ...args], { encoding: "utf8" }).trim();
assert.equal(git(["rev-parse", "HEAD"]), sdkUpstreamCommit, `Expected the official Pi ${sdkVersion} source checkout.`);

const project = await manifest(source);
const upstream = await readJson(resolve(source, "package-lock.json"));
const metis = await readJson(new URL("../../package-lock.json", import.meta.url));
const workspaceDirs = sdkRuntimePackages.map(name => name === "agent-core" ? "agent" : name);
const runtime = {};
function addPins(pins) {
  for (const [name, version] of Object.entries(pins ?? {})) {
    if (Object.hasOwn(runtime, name)) assert.equal(runtime[name], version, `Conflicting SDK build pins for ${name}`);
    runtime[name] = version;
  }
}
const rootTools = ["typescript", "@biomejs/biome", "@biomejs/wasm-nodejs", "esbuild", "@types/node", "yaml"];
for (const name of rootTools) {
  assert.ok(project.devDependencies[name], `Missing upstream build tool ${name}`);
  addPins({ [name]: project.devDependencies[name] });
}
for (const directory of workspaceDirs) {
  const workspace = await manifest(resolve(source, "packages", directory));
  assert.equal(workspace.version, sdkVersion, workspace.name);
  addPins({ [workspace.name]: sdkVersion });
  addPins(workspace.dependencies);
  // These workspace suites cover the CLI, providers, history, TUI, and Codemode. Schema only supplies its published dist.
  if (directory !== "schema") addPins(workspace.devDependencies);
}

// Seed a standalone lock from upstream's registry entries, not its workspace links.
// Runtime Pi packages use Metis's same-version registry tarballs instead of workspace links.
const packages = Object.fromEntries(Object.entries(upstream.packages).filter(([path, data]) =>
  path.startsWith("node_modules/") && data.integrity && data.resolved?.startsWith("https://registry.npmjs.org/")));
for (const [name, version] of Object.entries(runtime)) {
  const path = `node_modules/${name}`;
  const entry = name.startsWith("@earendil-works/pi-") ? metis.packages[path] :
    [packages[path], ...workspaceDirs.map(dir => upstream.packages[`packages/${dir}/${path}`])]
      .find(item => item?.version === version);
  assert.equal(entry?.version, version, `Missing locked tarball for ${name}@${version}`);
  assert.ok(entry.integrity && entry.resolved?.startsWith("https://registry.npmjs.org/"), `Not a registry tarball: ${name}`);
  packages[path] = entry;
}
const build = { name: "metis-pi-sdk-build", version: sdkVersion, private: true, dependencies: runtime, overrides: project.overrides };
await mkdir(stage);
await writeFile(resolve(stage, "package.json"), json(build));
await writeFile(resolve(stage, "package-lock.json"), json({
  name: build.name, version: build.version, lockfileVersion: 3, requires: true,
  packages: { "": { name: build.name, version: build.version, dependencies: runtime }, ...packages },
}));
const install = args => execFileSync("npm", [...args, "--ignore-scripts", "--bin-links=false", "--no-audit", "--no-fund"],
  { cwd: stage, stdio: "inherit" });
install(["install", "--package-lock-only", "--prefer-offline"]);
const integrityEntries = lock => Object.values(lock.packages).map(entry => entry.integrity).filter(Boolean);
const pinnedTarballs = new Set([...integrityEntries(upstream), ...integrityEntries(metis)]);
const stageLock = await readJson(resolve(stage, "package-lock.json"));
for (const [path, entry] of Object.entries(stageLock.packages)) {
  if (!path) continue;
  assert.ok(!entry.link && pinnedTarballs.has(entry.integrity), `SDK build lock introduced an unpinned tarball: ${path}`);
}
install(["ci"]);

async function rejectLinks(path) {
  const metadata = await lstat(path);
  if (metadata.isDirectory()) {
    for (const child of await readdir(path)) await rejectLinks(resolve(path, child));
  } else if (!metadata.isFile() || metadata.nlink !== 1) {
    throw new Error(`Expected a physical regular file: ${path}`);
  }
}
const installed = resolve(stage, "node_modules");
await rejectLinks(installed);
for (const [name, version] of Object.entries(runtime)) {
  const metadata = await manifest(resolve(installed, name));
  assert.equal(metadata.name, name);
  assert.equal(metadata.version, version, name);
}
await cp(installed, target, { recursive: true, errorOnExist: true, force: false });

// Build the three shipped payloads from source; supply the remaining five real dist inputs to the workspace bundler.
for (const [index, name] of sdkRuntimePackages.entries()) {
  if (sdkPackages.includes(name)) continue;
  await cp(resolve(sdkPackageDir(source, name), "dist"), resolve(source, "packages", workspaceDirs[index], "dist"),
    { recursive: true, errorOnExist: true, force: false });
}
await cp(resolve(sdkPackageDir(source, "ai"), "dist/providers/data"),
  resolve(source, "packages/ai/src/providers/data"), { recursive: true, errorOnExist: true, force: false });

// The prefix is physical and npm bin links are disabled. Only the actual tools used here need launchers.
await mkdir(resolve(target, ".bin"));
for (const name of ["typescript", "@biomejs/biome", "vitest"]) {
  const { bin } = await manifest(resolve(target, name));
  for (const [command, path] of Object.entries(typeof bin === "string" ? { [name.split("/").at(-1)]: bin } : bin)) {
    const body = '#!/bin/sh\nbasedir=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)\n' +
      `exec node "$basedir/../${name}/${path}" "$@"\n`;
    await writeFile(resolve(target, ".bin", command), body, { mode: 0o755, flag: "wx" });
  }
}
console.log(`Prepared physical Pi ${sdkVersion} build dependencies in ${source}; npm stage: ${stage}`);
