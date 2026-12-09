import { execFileSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync } from "node:fs";
import { join } from "node:path";
import { peInfo } from "../../scripts/lib/native-assets.mjs";
import { checkoutCommand, runHelperAssets } from "./helper-assets.mjs";

// Ship a static C runtime so a separate Visual C++ redistributable is not required.
const SYSTEM_IMPORTS = /^(?:KERNEL32|NTDLL|ADVAPI32|WS2_32|OLE32|SECUR32|SHELL32|USER32|CRYPT32|BCRYPT|BCRYPTPRIMITIVES|api-ms-win-[a-z0-9-]+)\.dll$/i;

function peAbi(path) {
  const info = peInfo(path);
  if (info.machine !== "x86-64") throw new Error(`${path}: expected an x86-64 PE image`);
  if (info.dll) throw new Error(`${path}: expected an executable, not a DLL`);
  if (info.imports.some(name => !SYSTEM_IMPORTS.test(name))) throw new Error(`${path}: unexpected Windows imports: ${info.imports.join(", ")}`);
  return { machine: "x86-64", crt: "static", imports: info.imports };
}

function resolveWslWindowsTool(envName, exeName) {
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

function buildFromWslOnDriveD({ root, crates, target, rustFlags, cargoOptions, builds }) {
  if (process.platform !== "linux" || process.arch !== "x64") return undefined;
  const { ZIG, WINDOWS_ZIGCC, WINDOWS_SDK_LIB, WINDOWS_MSVC_LIB } = process.env;
  if (ZIG && WINDOWS_ZIGCC && WINDOWS_SDK_LIB && WINDOWS_MSVC_LIB) return undefined;
  const winCargo = resolveWslWindowsTool("METIS_WIN_CARGO", "cargo.exe");
  const winRustc = resolveWslWindowsTool("METIS_WIN_RUSTC", "rustc.exe");
  if (!winCargo || !winRustc || !existsSync(winCargo) || !existsSync(winRustc)) return undefined;
  const tempRootWsl = process.env.METIS_WIN_STAGE_DIR ?? "/mnt/d/dev/temp";
  if (!existsSync(tempRootWsl)) {
    throw new Error(`WSL2 Windows build stage directory not found (${tempRootWsl}); set METIS_WIN_STAGE_DIR.`);
  }
  const tempRootWin = execFileSync("wslpath", ["-w", tempRootWsl], {
    encoding: "utf8",
    stdio: ["ignore", "pipe", "pipe"],
  }).trim().replace(/[\\/]+$/, "");
  const stageName = `metis-tools-win-${process.pid}-${Date.now()}`;
  const stageWsl = join(tempRootWsl, stageName);
  const stageWin = `${tempRootWin}\\${stageName}`;
  const targetWin = `${stageWin}\\target`;
  const cleanup = () => {
    try {
      execFileSync("cmd.exe", ["/c", `if exist ${stageWin} rd /s /q ${stageWin}`], { stdio: ["ignore", "pipe", "pipe"] });
    } catch {}
  };
  try {
    const wslEnv = {
      ...process.env,
      RUSTFLAGS: rustFlags.join(" "),
      CARGO_TARGET_DIR: targetWin,
      CARGO_TERM_COLOR: "never",
      WSLENV: "RUSTFLAGS:CARGO_TARGET_DIR:CARGO_TERM_COLOR",
    };
    const rustc = execFileSync(winRustc, ["--version"], { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] }).trim();
    const cargo = execFileSync(winCargo, ["--version"], { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] }).trim();
    const storageDestWsl = join(stageWsl, "native/storage/crates/metis-session-store");
    mkdirSync(storageDestWsl, { recursive: true });
    cpSync(join(root, "native/storage/crates/metis-session-store"), storageDestWsl, {
      recursive: true,
      filter: src => !src.split("/").includes("target"),
    });
    for (const { directory, bins } of crates) {
      const destWsl = join(stageWsl, directory);
      mkdirSync(destWsl, { recursive: true });
      cpSync(join(root, directory), destWsl, {
        recursive: true,
        filter: src => !src.split("/").includes("target"),
      });
      const manifestWin = `${stageWin}\\${directory.replaceAll("/", "\\")}\\Cargo.toml`;
      const args = [
        "build", "--manifest-path", manifestWin, "--release", "--locked", "--target", target, ...cargoOptions,
        ...bins.flatMap(bin => ["--bin", bin]),
      ];
      execFileSync(winCargo, args, { cwd: destWsl, stdio: ["ignore", "inherit", "inherit"], env: wslEnv });
    }
    return {
      releaseDir: join(stageWsl, "target", target, "release"),
      buildMeta: { commands: builds.map(args => ["cargo", ...args]), rustc, cargo, linker: "link.exe", rustFlags },
      cleanup,
    };
  } catch (error) {
    cleanup();
    throw error;
  }
}

function configureWindows(environment, rustFlags) {
  if (process.platform === "win32") return { linker: "link.exe" };
  if (process.platform !== "linux" || process.arch !== "x64") {
    throw new Error("Build Windows x64 assets on Windows x64 or cross-build from Linux x64.");
  }
  const { ZIG, WINDOWS_ZIGCC, WINDOWS_ZIGAR, WINDOWS_SDK_LIB, WINDOWS_MSVC_LIB, HOST_TRIPLE } = process.env;
  if (!ZIG || !WINDOWS_ZIGCC || !WINDOWS_SDK_LIB || !WINDOWS_MSVC_LIB) {
    throw new Error("Cross-building the Windows helpers requires ZIG, WINDOWS_ZIGCC, WINDOWS_SDK_LIB and WINDOWS_MSVC_LIB.");
  }
  const sysroot = checkoutCommand("rustc", ["--print", "sysroot"]);
  const host = HOST_TRIPLE ?? "x86_64-unknown-linux-gnu";
  Object.assign(environment, {
    CC_x86_64_pc_windows_msvc: WINDOWS_ZIGCC,
    AR_x86_64_pc_windows_msvc: WINDOWS_ZIGAR,
    CARGO_TARGET_X86_64_PC_WINDOWS_MSVC_LINKER: join(sysroot, "lib/rustlib", host, "bin/rust-lld"),
    CARGO_ENCODED_RUSTFLAGS: [...rustFlags, `-Lnative=${WINDOWS_SDK_LIB}/um/x64`,
      `-Lnative=${WINDOWS_SDK_LIB}/ucrt/x64`, `-Lnative=${WINDOWS_MSVC_LIB}`].join("\x1f"),
  });
  return { linker: "rust-lld" };
}

runHelperAssets({
  platform: "win32", target: "x86_64-pc-windows-msvc",
  targetDirectory: join(process.env.CARGO_TARGET_DIR ?? ".work/native-tools-win-build", "owned-rust1.94.0-win-x64"),
  configure: configureWindows, inspectAbi: peAbi, buildOverride: buildFromWslOnDriveD,
});
