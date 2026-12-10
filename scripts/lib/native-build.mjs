import assert from "node:assert/strict";
import { execFileSync, spawnSync } from "node:child_process";
import {
  chmodSync, copyFileSync, cpSync, existsSync, mkdirSync, readFileSync, renameSync, rmSync, statSync, writeFileSync,
} from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { fileHash, hash, peInfo, sourceInputs } from "./native-assets.mjs";

export const ROOT = fileURLToPath(new URL("../../", import.meta.url));
export const STATIC_RUST_FLAGS = ["-C", "target-feature=+crt-static", "-C", "target-cpu=x86-64"];

export function nativeBuilderScripts(platform) {
  const list = [
    `native/tools/build-${platform}-x64.mjs`,
    `native/tools/build-addon-${platform}-x64.mjs`,
    `native/tools/build-subagent-${platform}-x64.mjs`,
    `native/tui/build-${platform}-x64.mjs`,
  ];
  if (platform === "linux") list.push("scripts/build-session-recall.mjs");
  return list;
}

export function runNodeScript(script, extraArgs = []) {
  const res = spawnSync(process.execPath, [script, ...extraArgs], { cwd: ROOT, stdio: "inherit" });
  if (res.error) throw res.error;
  if (res.status !== 0) process.exit(res.status ?? 1);
}

export function verifyBundledReranker(directory = join(ROOT, "src/pi-session-recall/assets/models/fleet-reranker-19m")) {
  const manifest = JSON.parse(readFileSync(join(directory, "manifest.json"), "utf8"));
  assert.equal(manifest.model_id, "fleet-reranker-19m");
  const artifacts = manifest.artifact_sha256;
  assert.ok(artifacts && typeof artifacts === "object" && typeof artifacts["scorer.fleetbin"] === "string");
  for (const [rel, sha256] of Object.entries(artifacts)) {
    assert.equal(fileHash(join(directory, rel)), sha256, `Bundled reranker artifact ${rel} differs from manifest.json`);
  }
}

const SYSTEM_DLLS = [
  "KERNEL32", "NTDLL", "ADVAPI32", "WS2_32", "OLE32", "SECUR32", "SHELL32", "USER32",
  "CRYPT32", "BCRYPT", "BCRYPTPRIMITIVES", "api-ms-win-[a-z0-9-]+",
];
export const WINDOWS_SYSTEM_IMPORTS = new RegExp(`^(?:${SYSTEM_DLLS.join("|")})\\.dll$`, "i");

export function checkoutCommand(command, args, options = {}) {
  return execFileSync(command, args, {
    cwd: ROOT,
    encoding: "utf8",
    env: { ...process.env, LC_ALL: "C" },
    stdio: ["ignore", "pipe", "pipe"],
    ...options,
  }).trim();
}

export function publishAtomic(targetPath, write) {
  const temporary = `${targetPath}.tmp-${process.pid}`;
  try {
    write(temporary);
    renameSync(temporary, targetPath);
  } finally {
    rmSync(temporary, { force: true });
  }
}

export function windowsPeAbi(filePath, { dll = false, extra = {} } = {}) {
  const info = peInfo(filePath);
  if (info.machine !== "x86-64") throw new Error(`${filePath}: expected an x86-64 PE image`);
  if (dll && !info.dll) throw new Error(`${filePath}: expected a PE DLL (.node addon)`);
  if (!dll && info.dll) throw new Error(`${filePath}: expected an executable, not a DLL`);
  if (info.imports.some(name => !WINDOWS_SYSTEM_IMPORTS.test(name))) {
    throw new Error(`${filePath}: unexpected Windows imports: ${info.imports.join(", ")}`);
  }
  return dll
    ? { format: "pe-x86-64-cdylib", crt: "static", ...extra, imports: info.imports }
    : { machine: "x86-64", crt: "static", ...extra, imports: info.imports };
}

export function inspectStaticElfAbi(filePath, { requirePie = false } = {}) {
  const elf = checkoutCommand("readelf", ["-W", "-h", "-l", "-d", "-V", filePath]);
  if (!/Class:\s+ELF64/.test(elf) || !/Machine:\s+Advanced Micro Devices X86-64/.test(elf)) {
    throw new Error(`${filePath}: expected x86-64 ELF64`);
  }
  if (requirePie && !/Type:\s+DYN\b/.test(elf)) {
    throw new Error(`${filePath}: expected static-PIE (ET_DYN) ELF`);
  }
  if (/\bINTERP\b/.test(elf)) throw new Error(`${filePath}: dynamic interpreter is not allowed`);
  if (/\(NEEDED\)/.test(elf)) throw new Error(`${filePath}: shared-library dependency is not allowed`);
  if (/GLIBC_[\d.]+/.test(elf)) throw new Error(`${filePath}: GLIBC dependency is not allowed`);
  return requirePie
    ? { machine: "x86-64", type: "static-pie", interpreter: null, needed: [], glibcVersions: [] }
    : { machine: "x86-64", interpreter: null, needed: [], glibcVersions: [] };
}

export function inspectDynamicAddonElfAbi(filePath, { glibcMax = [2, 39], requiredExports = [] } = {}) {
  const header = checkoutCommand("readelf", ["-Wh", filePath]);
  if (
    !/Class:\s+ELF64/.test(header)
    || !/Machine:\s+Advanced Micro Devices X86-64/.test(header)
    || !/Type:\s+DYN/.test(header)
  ) {
    throw new Error(`${filePath}: expected an ELF64 x86-64 shared object`);
  }
  if (/\((RPATH|RUNPATH)\)/.test(checkoutCommand("readelf", ["-Wd", filePath]))) {
    throw new Error(`${filePath}: unexpected RPATH/RUNPATH in native addon`);
  }
  const [maxMajor, maxMinor] = glibcMax;
  const versions = [...checkoutCommand("readelf", ["-WV", filePath]).matchAll(/\bGLIBC_(\d+)\.(\d+)\b/g)];
  const maxSeen = versions.reduce((best, [, maj, min]) => {
    const a = Number(maj);
    const b = Number(min);
    if (a > maxMajor || (a === maxMajor && b > maxMinor)) {
      throw new Error(`${filePath}: exceeds GLIBC_${maxMajor}.${maxMinor} baseline (found GLIBC_${a}.${b})`);
    }
    return a > best[0] || (a === best[0] && b > best[1]) ? [a, b] : best;
  }, [0, 0]);
  if (requiredExports.length > 0) {
    const mod = { exports: {} };
    process.dlopen(mod, filePath);
    if (requiredExports.some(name => typeof mod.exports[name] !== "function")) {
      throw new Error(`${filePath}: missing expected N-API exports`);
    }
  }
  return { format: "elf64-x86-64-cdylib", maxGlibc: `${maxSeen[0]}.${maxSeen[1]}`, napiVersion: 8 };
}

export function resolveWslWindowsTool(envName, exeName) {
  if (process.env[envName]) return process.env[envName];
  try {
    const foundWin = execFileSync("cmd.exe", ["/c", "where", exeName], {
      encoding: "utf8",
      stdio: ["ignore", "pipe", "pipe"],
    }).split(/\r?\n/).map(line => line.trim()).find(Boolean);
    if (foundWin) {
      const wslPath = execFileSync("wslpath", ["-u", foundWin], {
        encoding: "utf8",
        stdio: ["ignore", "pipe", "pipe"],
      }).trim();
      if (wslPath && existsSync(wslPath)) return wslPath;
    }
  } catch {}
  return undefined;
}

export function collectRustInputs(root, dirs, extraFiles = []) {
  const include = name => name.endsWith(".rs") || name === "Cargo.toml" || name === "Cargo.lock";
  const merged = new Map();
  dirs.forEach((dir, index) => {
    const list = sourceInputs(root, join(root, dir), include, index === 0 ? extraFiles : []);
    for (const item of list) merged.set(item.path, item);
  });
  return [...merged.values()].sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0));
}

export function stageWslDriveD({ root = ROOT, prefix, dirs, rustFlags, optional = false, run }) {
  if (process.platform !== "linux" || process.arch !== "x64") return undefined;
  const winCargo = resolveWslWindowsTool("METIS_WIN_CARGO", "cargo.exe");
  const winRustc = resolveWslWindowsTool("METIS_WIN_RUSTC", "rustc.exe");
  if (!winCargo || !winRustc || !existsSync(winCargo) || !existsSync(winRustc)) {
    if (optional) return undefined;
    throw new Error("Windows toolchain not found; set METIS_WIN_CARGO and METIS_WIN_RUSTC or build on Windows x64.");
  }
  const tempRootWsl = process.env.METIS_WIN_STAGE_DIR ?? "/mnt/d/dev/temp";
  if (!existsSync(tempRootWsl)) {
    throw new Error(`WSL2 Windows build stage directory not found (${tempRootWsl}); set METIS_WIN_STAGE_DIR.`);
  }
  const tempRootWin = execFileSync("wslpath", ["-w", tempRootWsl], {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
  }).trim().replace(/[\\/]+$/, "");
  const stageName = `${prefix}-${process.pid}-${Date.now()}`;
  const stageWsl = join(tempRootWsl, stageName);
  const stageWin = `${tempRootWin}\\${stageName}`;
  const targetWin = `${stageWin}\\target`;
  const cleanup = () => {
    try {
      execFileSync("cmd.exe", ["/c", `if exist ${stageWin} rd /s /q ${stageWin}`], {
        stdio: ["ignore", "pipe", "pipe"],
      });
    } catch {}
  };
  try {
    for (const dir of dirs) {
      const destWsl = join(stageWsl, dir);
      mkdirSync(destWsl, { recursive: true });
      cpSync(join(root, dir), destWsl, {
        recursive: true,
        filter: src => !src.split("/").includes("target"),
      });
    }
    const wslEnv = {
      ...process.env,
      RUSTFLAGS: rustFlags.join(" "),
      CARGO_TARGET_DIR: targetWin,
      CARGO_TERM_COLOR: "never",
      WSLENV: "RUSTFLAGS:CARGO_TARGET_DIR:CARGO_TERM_COLOR",
    };
    const rustc = execFileSync(winRustc, ["--version"], { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] }).trim();
    const cargo = execFileSync(winCargo, ["--version"], { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] }).trim();
    const result = run({ stageWsl, stageWin, targetWin, winCargo, wslEnv, rustc, cargo });
    return { ...result, cleanup };
  } catch (error) {
    cleanup();
    throw error;
  }
}

export function wslCargoOverride({ prefix, dirs, optional = false, skipIf }) {
  return ({ target, rustFlags, cargoInvocations }) => {
    if (skipIf?.()) return undefined;
    return stageWslDriveD({
      root: ROOT,
      prefix,
      dirs,
      rustFlags,
      optional,
      run({ stageWsl, stageWin, winCargo, wslEnv, rustc, cargo }) {
        for (const { directory, args } of cargoInvocations) {
          const manifestWin = `${stageWin}\\${directory.replaceAll("/", "\\")}\\Cargo.toml`;
          const winArgs = args.map((arg, index) => (index > 0 && args[index - 1] === "--manifest-path" ? manifestWin : arg));
          execFileSync(winCargo, winArgs, {
            cwd: join(stageWsl, directory),
            stdio: ["ignore", "inherit", "inherit"],
            env: wslEnv,
          });
        }
        return {
          releaseDir: join(stageWsl, "target", target, "release"),
          buildMeta: {
            commands: cargoInvocations.map(({ args }) => ["cargo", ...args]),
            rustc,
            cargo,
            linker: "link.exe",
            rustFlags,
          },
        };
      },
    });
  };
}

export function runNativeAssetTarget({
  usage,
  platform,
  target,
  manifestName,
  sourceRoot = "native",
  label,
  verificationNote,
  manifestField = "assets",
  rustDirs,
  modifiedDirs = rustDirs,
  buildInputs,
  rustFlags = STATIC_RUST_FLAGS,
  targetDirectory,
  cleanupTargetDirectory = false,
  cargoInvocations,
  outputs,
  checkExecutable = platform === "linux",
  configure,
  inspectAbi,
  buildOverride,
}) {
  const mode = process.argv[2] ?? "build";
  if (process.argv.length > 3 || !["build", "verify"].includes(mode)) {
    throw new Error(`Usage: ${usage} [build|verify]`);
  }

  const pkgRel = `packages/metis-native-${platform}-x64`;
  const manifestPath = join(ROOT, `${pkgRel}/bin/.manifests/${manifestName}`);
  const resolvedOutputs = outputs.map(({ builtName, packagedName }) => ({
    builtName,
    path: `${pkgRel}/bin/${packagedName ?? builtName}`,
  }));
  const collectInputs = () => collectRustInputs(ROOT, rustDirs, buildInputs);
  const inputs = collectInputs();
  const sourceDigest = hash(JSON.stringify(inputs));

  const verify = manifest => {
    if (manifest.schemaVersion !== 1 || manifest.target !== target || manifest.source?.root !== sourceRoot) {
      throw new Error(`Unexpected ${label} manifest`);
    }
    if (JSON.stringify(inputs) !== JSON.stringify(manifest.source.inputs) || sourceDigest !== manifest.source.sha256) {
      throw new Error(`Checkout Rust/Cargo/build inputs differ from the packaged ${label} manifest; rebuild it`);
    }
    const entries = manifestField === "asset" ? (manifest.asset ? [manifest.asset] : []) : (manifest.assets ?? []);
    if (entries.length !== resolvedOutputs.length) throw new Error(`Unexpected ${label} asset count`);
    for (const item of resolvedOutputs) {
      const asset = entries.find(candidate => candidate.path === item.path);
      const file = join(ROOT, item.path);
      const stat = statSync(file);
      if (!asset || asset.bytes !== stat.size || asset.sha256 !== fileHash(file)) {
        throw new Error(`${item.path}: packaged bytes differ from the manifest`);
      }
      if (checkExecutable && !(stat.mode & 0o111)) {
        throw new Error(`${item.path}: executable permission is required`);
      }
      if (JSON.stringify(asset.abi) !== JSON.stringify(inspectAbi(file))) {
        throw new Error(`${item.path}: ABI differs from the manifest`);
      }
    }
    console.log(`Checkout sources and packaged ${target} ${label} verified.`);
  };

  if (mode === "verify") {
    verify(JSON.parse(readFileSync(manifestPath, "utf8")));
    return;
  }

  let releaseDir;
  let buildMeta;
  let cleanup = () => {};
  const override = buildOverride?.({ root: ROOT, target, rustFlags, cargoInvocations });
  if (override) {
    releaseDir = override.releaseDir;
    buildMeta = override.buildMeta;
    cleanup = override.cleanup ?? cleanup;
  } else {
    const outputDir = resolve(ROOT, targetDirectory);
    if (cleanupTargetDirectory) {
      cleanup = () => rmSync(outputDir, { recursive: true, force: true });
    }
    const environment = { ...process.env, CARGO_TARGET_DIR: outputDir, CARGO_ENCODED_RUSTFLAGS: rustFlags.join("\x1f") };
    const linkerInfo = configure?.(environment, rustFlags) ?? {};
    for (const { args } of cargoInvocations) {
      execFileSync("cargo", args, { cwd: ROOT, stdio: "inherit", env: environment });
    }
    releaseDir = join(outputDir, target, "release");
    buildMeta = {
      commands: cargoInvocations.map(({ args }) => ["cargo", ...args]),
      rustc: checkoutCommand("rustc", ["--version"]),
      cargo: checkoutCommand("cargo", ["--version"]),
      ...linkerInfo,
      rustFlags,
    };
  }

  try {
    if (JSON.stringify(collectInputs()) !== JSON.stringify(inputs)) {
      throw new Error(`${label} source changed while building`);
    }
    const builtAssets = resolvedOutputs.map(({ builtName, path }) => {
      const file = join(releaseDir, builtName);
      return { path, sha256: fileHash(file), bytes: statSync(file).size, abi: inspectAbi(file) };
    });
    const manifest = {
      schemaVersion: 1,
      target,
      source: {
        root: sourceRoot,
        baseRevision: checkoutCommand("git", ["rev-parse", "HEAD"]),
        baseRef: checkoutCommand("git", ["describe", "--tags", "--always", "HEAD"]),
        modified: Boolean(checkoutCommand("git", ["status", "--porcelain", "--", ...modifiedDirs])),
        verification: verificationNote,
        sha256: sourceDigest,
        inputs,
      },
      build: buildMeta,
      ...(manifestField === "asset" ? { asset: builtAssets[0] } : { assets: builtAssets }),
    };
    for (const { builtName, path } of resolvedOutputs) {
      const destination = join(ROOT, path);
      mkdirSync(dirname(destination), { recursive: true });
      publishAtomic(destination, file => {
        copyFileSync(join(releaseDir, builtName), file);
        if (platform === "linux") chmodSync(file, 0o755);
      });
    }
    mkdirSync(dirname(manifestPath), { recursive: true });
    publishAtomic(manifestPath, file => writeFileSync(file, `${JSON.stringify(manifest, null, 2)}\n`));
    verify(manifest);
  } finally {
    cleanup();
  }
}
