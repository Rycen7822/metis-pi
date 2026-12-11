import { execFileSync, spawnSync } from "node:child_process";
import { createHash } from "node:crypto";
import { existsSync, lstatSync, mkdirSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import path from "node:path";
import { nativeExeName, nativePlatformKey } from "../native-bin/resolve.mjs";

const SKIP_DIRS = new Set(["target", "node_modules", ".work", ".git", "__pycache__"]);
const SHARED_BUILD_SCRIPTS = ["scripts/lib/native-assets.mjs", "scripts/lib/native-build.mjs"];

const GROUP_SPECS = {
  core: {
    paths: [
      "native/tools",
      "native/core",
      "native/storage",
      "native/services/crates/metis-helper",
      "native/services/crates/metis-subagent-bridge",
      "native/services/crates/metis-web-worker",
      "scripts/build-native-package.mjs",
      ...SHARED_BUILD_SCRIPTS,
    ],
    binaries: [
      "metis_exec_bridge",
      "metis_serve_ipc",
      "metis_condense",
      "metis_native.node",
      "metis_subagent_bridge",
      "metis_web_worker",
    ],
  },
  tui: {
    paths: ["native/tui", "native/core", "native/storage", ...SHARED_BUILD_SCRIPTS],
    binaries: ["metis"],
  },
  recall: {
    paths: [
      "src/pi-session-recall/native",
      "src/local-embedding",
      "native/core/crates/metis-sys",
      "native/storage/crates/metis-session-store",
      "src/pi-session-recall/assets/models/fleet-reranker-19m/manifest.json",
      "scripts/build-session-recall.mjs",
      ...SHARED_BUILD_SCRIPTS,
    ],
    binaries: ["metis_session_recall"],
  },
  search: {
    paths: [
      "native/services/crates/metis-search-daemon",
      "native/core",
      "src/neural-search/engine",
      "scripts/build-native-package.mjs",
      ...SHARED_BUILD_SCRIPTS,
    ],
    binaries: ["metis_search_daemon"],
  },
};

export function parseLocalNativeBuildMode(env = process.env) {
  const raw = (env.METIS_BUILD_NATIVE ?? "").trim().toLowerCase();
  if (!raw || /^(0|false|no|off)$/.test(raw)) return "off";
  if (raw === "auto") return "auto";
  if (/^(1|true|yes|on|force)$/.test(raw)) return "force";
  throw new Error(`Invalid METIS_BUILD_NATIVE="${env.METIS_BUILD_NATIVE}"; expected off, auto, or 1.`);
}

function hashPathRecursive(root, relPath, hash) {
  const full = path.join(root, relPath);
  if (!existsSync(full)) return;
  const stat = lstatSync(full);
  if (stat.isSymbolicLink()) return;
  if (stat.isFile()) {
    hash.update(`F:${relPath}\0`);
    hash.update(readFileSync(full));
    hash.update("\0");
    return;
  }
  if (!stat.isDirectory()) return;
  const entries = readdirSync(full).sort();
  for (const name of entries) {
    if (SKIP_DIRS.has(name)) continue;
    hashPathRecursive(root, `${relPath}/${name}`, hash);
  }
}

export function platformGroups(platform) {
  return platform === "linux" ? ["core", "tui", "recall", "search"] : ["core", "tui", "search"];
}

export function computeGroupFingerprints(packageRoot, platform) {
  const result = {};
  for (const group of platformGroups(platform)) {
    const hash = createHash("sha256");
    hash.update(`group:${group}:${platform}\0`);
    for (const rel of GROUP_SPECS[group].paths) {
      hashPathRecursive(packageRoot, rel, hash);
    }
    result[group] = hash.digest("hex");
  }
  return result;
}

export function nativeSourcesMatch(remote, local) {
  if (!remote || typeof remote !== "object" || !local) return false;
  const groups = Object.keys(local);
  return groups.length === Object.keys(remote).length && groups.every((group) => remote[group] === local[group]);
}

function groupStampPath(packageRoot, platformKey) {
  return path.join(packageRoot, "packages", `metis-native-${platformKey}`, "bin", ".manifests", "local-groups.json");
}

function readRecordedGroups(packageRoot, platformKey) {
  try {
    const parsed = JSON.parse(readFileSync(groupStampPath(packageRoot, platformKey), "utf8"));
    return parsed?.groups && typeof parsed.groups === "object" ? parsed.groups : {};
  } catch {
    return {};
  }
}

function groupBinariesPresent(packageRoot, platformKey, platform, group) {
  const binDir = path.join(packageRoot, "packages", `metis-native-${platformKey}`, "bin");
  return GROUP_SPECS[group].binaries.every((stem) => {
    const full = path.join(binDir, nativeExeName(stem, platform));
    try {
      const stat = lstatSync(full);
      return stat.isFile() && !stat.isSymbolicLink();
    } catch {
      return false;
    }
  });
}

export function selectChangedGroups({ packageRoot, platform, arch }) {
  const platformKey = nativePlatformKey(platform, arch);
  if (!platformKey) return { changedGroups: [], fingerprints: {} };
  const fingerprints = computeGroupFingerprints(packageRoot, platform);
  const recorded = readRecordedGroups(packageRoot, platformKey);
  const changedGroups = platformGroups(platform).filter(
    (group) =>
      recorded[group] !== fingerprints[group] || !groupBinariesPresent(packageRoot, platformKey, platform, group),
  );
  return { changedGroups, fingerprints };
}

const RECALL_RUSTC_VERSION = "1.94.0";

function hasCommand(cmd, env) {
  if (!cmd) return false;
  if (path.isAbsolute(cmd) || cmd.includes(path.sep)) return existsSync(cmd);
  const probe = process.platform === "win32" ? "where" : "which";
  return spawnSync(probe, [cmd], { env, stdio: "ignore", windowsHide: true }).status === 0;
}

function readRustcVersion(env) {
  const res = spawnSync("rustc", ["--version"], { env, encoding: "utf8", windowsHide: true });
  return res.status === 0 ? (res.stdout ?? "").trim() : undefined;
}

export function findMissingToolchains({
  platform,
  groups,
  env = process.env,
  hasCommandFn = hasCommand,
  rustcVersionFn = readRustcVersion,
}) {
  if (groups.length === 0) return [];
  const missing = [];
  if (!hasCommandFn("cargo", env)) missing.push("cargo");
  if (!hasCommandFn("rustc", env)) {
    missing.push("rustc");
  } else if (platform === "linux" && groups.includes("recall")) {
    const version = (rustcVersionFn(env) ?? "").trim();
    if (!version.startsWith(`rustc ${RECALL_RUSTC_VERSION} `) && version !== `rustc ${RECALL_RUSTC_VERSION}`) {
      missing.push(version ? `rustc ${RECALL_RUSTC_VERSION} (found ${version})` : `rustc ${RECALL_RUSTC_VERSION}`);
    }
  }
  if (platform === "linux" && (groups.includes("core") || groups.includes("tui"))) {
    const muslGcc = env.MUSL_GCC?.trim() || "musl-gcc";
    if (!hasCommandFn(muslGcc, env)) missing.push(muslGcc);
  }
  if (groups.includes("search")) {
    const zig = env.ZIG?.trim() || "zig";
    if (!hasCommandFn(zig, env)) missing.push(zig);
  }
  return missing;
}

export function buildLocalNativeGroups({
  packageRoot,
  platform = process.platform,
  arch = process.arch,
  mode = "auto",
  agentDir,
  env = process.env,
  logger = console,
  hasCommandFn = hasCommand,
  rustcVersionFn = readRustcVersion,
  runBuildFn,
} = {}) {
  const platformKey = nativePlatformKey(platform, arch);
  if (!platformKey) return { status: "unsupported", builtGroups: [] };
  if (!existsSync(path.join(packageRoot, "scripts/build-native-package.mjs"))) {
    return { status: "unavailable", builtGroups: [] };
  }
  const { changedGroups, fingerprints } = selectChangedGroups({ packageRoot, platform, arch });
  if (changedGroups.length === 0) {
    return { status: "present", builtGroups: [] };
  }
  const missing = findMissingToolchains({ platform, groups: changedGroups, env, hasCommandFn, rustcVersionFn });
  if (missing.length > 0) {
    const reason = `Missing native build toolchain (${missing.join(", ")}) for groups [${changedGroups.join(", ")}]`;
    if (mode === "auto") {
      logger?.log?.(`Metis native build: ${reason}; falling back to prebuilt release download.`);
      return { status: "fallback", builtGroups: [], missing };
    }
    throw new Error(`${reason}. Install required tools or unset METIS_BUILD_NATIVE.`);
  }

  const targetDir = env.CARGO_TARGET_DIR?.trim() || path.join(agentDir, "cache", "metis-cargo-target");
  const args = [
    "scripts/build-native-package.mjs",
    "--platform",
    platform,
    "--with-search",
    "--groups",
    changedGroups.join(","),
  ];
  const buildEnv = { ...env, CARGO_TARGET_DIR: targetDir };
  if (runBuildFn) {
    runBuildFn({ packageRoot, args, env: buildEnv, changedGroups });
  } else {
    execFileSync(process.execPath, args, {
      cwd: packageRoot,
      env: buildEnv,
      stdio: "inherit",
      windowsHide: true,
    });
  }

  const stampPath = groupStampPath(packageRoot, platformKey);
  mkdirSync(path.dirname(stampPath), { recursive: true });
  writeFileSync(stampPath, JSON.stringify({ schemaVersion: 1, groups: fingerprints }, null, 2) + "\n");
  logger?.log?.(`Metis native build: compiled ${platformKey} groups [${changedGroups.join(", ")}] locally.`);
  return { status: "built", builtGroups: changedGroups };
}
