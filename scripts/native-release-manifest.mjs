#!/usr/bin/env node
// Writes and compares metis-native.json, which binds native release archives to the native source fingerprints
// that src/pi-sdk/hydrate-release-assets.mjs verifies before installing rolling binaries into a git checkout.
import { createHash } from "node:crypto";
import { appendFileSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";
import { parseArgs } from "node:util";
import { computeGroupFingerprints, nativeSourcesMatch } from "../src/pi-sdk/local-native-build.mjs";

const ROOT = fileURLToPath(new URL("..", import.meta.url));
const PLATFORMS = { "linux-x64": "linux", "win32-x64": "win32" };

export function nativeSourceFingerprints(root = ROOT) {
  return Object.fromEntries(
    Object.entries(PLATFORMS).map(([key, platform]) => [key, computeGroupFingerprints(root, platform)]),
  );
}

export function nativeSourcesChanged(previous, root = ROOT) {
  const current = nativeSourceFingerprints(root);
  return !Object.entries(current).every(([key, groups]) => nativeSourcesMatch(previous?.platforms?.[key]?.sources, groups));
}

export function buildNativeManifest({ root = ROOT, dir, commit }) {
  const sources = nativeSourceFingerprints(root);
  const names = readdirSync(dir);
  const platforms = {};
  for (const key of Object.keys(PLATFORMS)) {
    const archives = names.filter((name) => name.startsWith(`rycen7822-metis-native-${key}-`) && name.endsWith(".tgz"));
    if (archives.length !== 1) {
      throw new Error(`Expected exactly one ${key} native archive in ${dir}, found ${archives.length}`);
    }
    const [archive] = archives;
    const sha256 = createHash("sha256").update(readFileSync(path.join(dir, archive))).digest("hex");
    platforms[key] = { archive, sha256, sources: sources[key] };
  }
  return { schemaVersion: 1, ...(commit ? { commit } : {}), platforms };
}

function readJson(file) {
  try {
    return JSON.parse(readFileSync(file, "utf8"));
  } catch {
    return undefined;
  }
}

function main() {
  const { positionals, values } = parseArgs({
    allowPositionals: true,
    options: { previous: { type: "string" }, dir: { type: "string" }, out: { type: "string" }, commit: { type: "string" } },
  });
  const [command] = positionals;
  if (command === "plan") {
    const publish = nativeSourcesChanged(values.previous ? readJson(values.previous) : undefined);
    console.log(publish ? "Native sources changed since the last publish." : "Native sources unchanged; nothing to publish.");
    if (process.env.GITHUB_OUTPUT) appendFileSync(process.env.GITHUB_OUTPUT, `publish=${publish}\n`);
    return;
  }
  if (command === "write" && values.dir && values.out) {
    const manifest = buildNativeManifest({ dir: values.dir, commit: values.commit });
    writeFileSync(values.out, JSON.stringify(manifest, null, 2) + "\n");
    console.log(JSON.stringify(manifest, null, 2));
    return;
  }
  throw new Error("Usage: native-release-manifest.mjs plan [--previous file] | write --dir dir --out file [--commit sha]");
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  main();
}
