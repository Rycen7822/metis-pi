import { execFileSync, spawnSync } from "node:child_process";
import { chmodSync, copyFileSync, existsSync, mkdirSync, readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { fileHash } from "./lib/native-assets.mjs";
import { stageWslDriveD, windowsPeAbi } from "./lib/native-build.mjs";

const root = fileURLToPath(new URL("../", import.meta.url));
const args = process.argv.slice(2);
const platIdx = args.indexOf("--platform");
const platform = platIdx >= 0 ? args[platIdx + 1] : process.platform;
const withSearch = args.includes("--with-search");
const skipSearch = args.includes("--skip-search");
if (!["linux", "win32"].includes(platform)) {
  throw new Error(`Unsupported platform "${platform}"; expected linux or win32.`);
}
const target = platform === "win32" ? "x86_64-pc-windows-msvc" : "x86_64-unknown-linux-musl";
const pkgDir = join(root, `packages/metis-native-${platform}-x64`);
const binDir = join(pkgDir, "bin");
mkdirSync(binDir, { recursive: true });

function runNode(script, extraArgs = []) {
  const res = spawnSync(process.execPath, [script, ...extraArgs], { cwd: root, stdio: "inherit" });
  if (res.error) throw res.error;
  if (res.status !== 0) process.exit(res.status ?? 1);
}

function hasZig() {
  if (process.env.ZIG && existsSync(process.env.ZIG)) return true;
  const cmd = process.platform === "win32" ? "where" : "which";
  return spawnSync(cmd, ["zig"], { stdio: "ignore" }).status === 0;
}

function buildStandaloneCrate({ crateDir, binStem, rustFlags, extraStageDirs = [] }) {
  const exe = platform === "win32" ? `${binStem}.exe` : binStem;
  const dest = join(binDir, exe);
  if (platform === "win32" && process.platform === "linux") {
    const staged = stageWslDriveD({
      root,
      prefix: `metis-${binStem}-win`,
      dirs: [crateDir, ...extraStageDirs],
      rustFlags,
      run({ stageWsl, stageWin, winCargo, wslEnv }) {
        const manifestWin = `${stageWin}\\${crateDir.replaceAll("/", "\\")}\\Cargo.toml`;
        execFileSync(
          winCargo,
          ["build", "--manifest-path", manifestWin, "--release", "--locked", "--target", target, "--bin", binStem],
          { cwd: join(stageWsl, crateDir), stdio: ["ignore", "inherit", "inherit"], env: wslEnv },
        );
        return { builtPath: join(stageWsl, "target", target, "release", exe) };
      },
    });
    try {
      windowsPeAbi(staged.builtPath);
      copyFileSync(staged.builtPath, dest);
    } finally {
      staged.cleanup();
    }
    return;
  }

  const targetDir = resolve(root, process.env.CARGO_TARGET_DIR ?? ".work/cargo-target");
  const env = {
    ...process.env,
    CARGO_TARGET_DIR: targetDir,
    CARGO_ENCODED_RUSTFLAGS: rustFlags.join("\x1f"),
  };
  if (platform === "linux") {
    env.CC_x86_64_unknown_linux_musl = process.env.MUSL_GCC ?? "musl-gcc";
    env.CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = process.env.MUSL_GCC ?? "musl-gcc";
  }
  execFileSync(
    "cargo",
    ["build", "--manifest-path", `${crateDir}/Cargo.toml`, "--release", "--locked", "--target", target, "--bin", binStem],
    { cwd: root, stdio: "inherit", env },
  );
  const built = join(targetDir, target, "release", exe);
  if (platform === "win32") windowsPeAbi(built);
  copyFileSync(built, dest);
  if (platform === "linux") chmodSync(dest, 0o755);
}

const staticFlags = ["-C", "target-feature=+crt-static", "-C", "target-cpu=x86-64"];
for (const script of [
  `native/tools/build-${platform}-x64.mjs`,
  `native/tools/build-addon-${platform}-x64.mjs`,
  `native/tools/build-subagent-${platform}-x64.mjs`,
  `native/tui/build-${platform}-x64.mjs`,
]) {
  runNode(script, ["build"]);
}
if (platform === "linux") {
  runNode("scripts/build-session-recall.mjs");
}

buildStandaloneCrate({
  crateDir: "native/services/crates/metis-web-worker",
  binStem: "metis_web_worker",
  rustFlags: staticFlags,
  extraStageDirs: ["native/core"],
});

if (!skipSearch && (withSearch || hasZig())) {
  buildStandaloneCrate({
    crateDir: "native/services/crates/metis-search-daemon",
    binStem: "metis_search_daemon",
    rustFlags: staticFlags,
    extraStageDirs: ["native/core", "src/neural-search/engine"],
  });
} else if (!skipSearch) {
  console.log("Skipping metis_search_daemon (zig not found; pass --with-search after installing zig).");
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
