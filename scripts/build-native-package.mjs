import { execFileSync, spawnSync } from "node:child_process";
import { chmodSync, copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileHash } from "./lib/native-assets.mjs";
import {
  ROOT, STATIC_RUST_FLAGS, nativeBuilderScripts, runNodeScript, windowsPeAbi, wslCargoOverride,
} from "./lib/native-build.mjs";

const args = process.argv.slice(2);
const platIdx = args.indexOf("--platform");
const platform = platIdx >= 0 ? args[platIdx + 1] : process.platform;
const groupsIdx = args.indexOf("--groups");
const groupsArg = groupsIdx >= 0 ? args[groupsIdx + 1] : undefined;
const withSearch = args.includes("--with-search");
const skipSearch = args.includes("--skip-search");
if (!["linux", "win32"].includes(platform)) {
  throw new Error(`Unsupported platform "${platform}"; expected linux or win32.`);
}
const allGroups = platform === "linux" ? ["core", "tui", "recall", "search"] : ["core", "tui", "search"];
const requestedGroups = (() => {
  if (groupsArg === undefined) return new Set(allGroups);
  const parsed = groupsArg.split(",").map(s => s.trim()).filter(Boolean);
  if (parsed.length === 1 && parsed[0] === "none") return new Set();
  for (const g of parsed) {
    if (!allGroups.includes(g)) throw new Error(`Unsupported build group "${g}"; expected ${allGroups.join(", ")} or none.`);
  }
  return new Set(parsed);
})();
const target = platform === "win32" ? "x86_64-pc-windows-msvc" : "x86_64-unknown-linux-musl";
const pkgDir = join(ROOT, `packages/metis-native-${platform}-x64`);
const binDir = join(pkgDir, "bin");
mkdirSync(binDir, { recursive: true });

function hasZig() {
  if (process.env.ZIG && existsSync(process.env.ZIG)) return true;
  const cmd = process.platform === "win32" ? "where" : "which";
  return spawnSync(cmd, ["zig"], { stdio: "ignore" }).status === 0;
}

function buildStandaloneCrate({
  crateDir,
  binStem,
  targetOverride,
  rustFlags = STATIC_RUST_FLAGS,
  extraStageDirs = [],
}) {
  const effectiveTarget = targetOverride ?? target;
  const exe = platform === "win32" ? `${binStem}.exe` : binStem;
  const dest = join(binDir, exe);
  const cargoArgs = [
    "build", "--manifest-path", `${crateDir}/Cargo.toml`, "--release", "--locked", "--target", effectiveTarget,
    "--bin", binStem,
  ];
  if (platform === "win32" && process.platform === "linux") {
    const staged = wslCargoOverride({ prefix: `metis-${binStem}-win`, dirs: [crateDir, ...extraStageDirs] })({
      target: effectiveTarget,
      rustFlags,
      cargoInvocations: [{ directory: crateDir, args: cargoArgs }],
    });
    try {
      const builtPath = join(staged.releaseDir, exe);
      windowsPeAbi(builtPath);
      copyFileSync(builtPath, dest);
    } finally {
      staged.cleanup();
    }
    return;
  }

  const targetDir = resolve(ROOT, process.env.CARGO_TARGET_DIR ?? ".work/cargo-target");
  const env = { ...process.env, CARGO_TARGET_DIR: targetDir, CARGO_ENCODED_RUSTFLAGS: rustFlags.join("\x1f") };
  if (effectiveTarget === "x86_64-unknown-linux-musl") {
    const muslGcc = process.env.MUSL_GCC ?? "musl-gcc";
    env.CC_x86_64_unknown_linux_musl = muslGcc;
    env.AR_x86_64_unknown_linux_musl = "ar";
  } else if (effectiveTarget === "x86_64-unknown-linux-gnu") {
    const existing = env.CFLAGS_x86_64_unknown_linux_gnu ?? "";
    env.CFLAGS_x86_64_unknown_linux_gnu = `${existing} -U_ISOC23_SOURCE -D__GLIBC_USE_ISOC23=0`.trim();
  }
  execFileSync("cargo", cargoArgs, { cwd: ROOT, stdio: "inherit", env });
  const built = join(targetDir, effectiveTarget, "release", exe);
  if (platform === "win32") windowsPeAbi(built);
  copyFileSync(built, dest);
  if (platform === "linux") chmodSync(dest, 0o755);
}

const scriptGroup = script => (
  script === "scripts/build-session-recall.mjs"
    ? "recall"
    : script.startsWith("native/tui/") ? "tui" : "core"
);

for (const script of nativeBuilderScripts(platform)) {
  if (!requestedGroups.has(scriptGroup(script))) continue;
  runNodeScript(script, script === "scripts/build-session-recall.mjs" ? [] : ["build"]);
}

if (requestedGroups.has("core")) {
  buildStandaloneCrate({
    crateDir: "native/services/crates/metis-web-worker",
    binStem: "metis_web_worker",
    extraStageDirs: ["native/core"],
  });
}

if (requestedGroups.has("search")) {
  if (!skipSearch && (withSearch || hasZig())) {
    buildStandaloneCrate({
      crateDir: "native/services/crates/metis-search-daemon",
      binStem: "metis_search_daemon",
      targetOverride: platform === "linux" ? "x86_64-unknown-linux-gnu" : undefined,
      rustFlags: platform === "linux" ? ["-Ctarget-cpu=x86-64"] : STATIC_RUST_FLAGS,
      extraStageDirs: ["native/core", "src/neural-search/engine"],
    });
  } else {
    const staleSearchExe = join(binDir, platform === "win32" ? "metis_search_daemon.exe" : "metis_search_daemon");
    if (existsSync(staleSearchExe)) {
      rmSync(staleSearchExe, { force: true });
    }
    if (!skipSearch) {
      console.log("Skipping metis_search_daemon (zig not found; pass --with-search after installing zig).");
    }
  }
}

const pkgJson = JSON.parse(readFileSync(join(pkgDir, "package.json"), "utf8"));
const binaries = {};
for (const name of readdirSync(binDir).sort()) {
  if (name.startsWith(".")) continue;
  const full = join(binDir, name);
  const stat = statSync(full);
  if (!stat.isFile()) continue;
  binaries[name] = { sha256: fileHash(full), bytes: stat.size };
}
const unifiedManifest = {
  schemaVersion: 2,
  package: pkgJson.name,
  version: pkgJson.version,
  platform,
  arch: "x64",
  binaries,
};
writeFileSync(join(pkgDir, "manifest.json"), `${JSON.stringify(unifiedManifest, null, 2)}\n`);
console.log(`Staged ${Object.keys(binaries).length} ${platform}-x64 binaries in packages/metis-native-${platform}-x64/bin/`);
