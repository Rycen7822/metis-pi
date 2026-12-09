import { execFileSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync } from "node:fs";
import { join } from "node:path";
import { peInfo } from "../../scripts/lib/native-assets.mjs";
import { runAddonAssets } from "./addon-assets.mjs";

const SYSTEM_IMPORTS = /^(?:KERNEL32|NTDLL|ADVAPI32|WS2_32|OLE32|SECUR32|SHELL32|USER32|CRYPT32|BCRYPT|BCRYPTPRIMITIVES|api-ms-win-[a-z0-9-]+)\.dll$/i;

function peAddonAbi(path) {
  const info = peInfo(path);
  if (info.machine !== "x86-64") throw new Error(`${path}: expected an x86-64 PE image`);
  if (!info.dll) throw new Error(`${path}: expected a PE DLL (.node addon)`);
  if (info.imports.some(name => !SYSTEM_IMPORTS.test(name))) {
    throw new Error(`${path}: unexpected Windows imports: ${info.imports.join(", ")}`);
  }
  return { format: "pe-x86-64-cdylib", crt: "static", napiVersion: 8, imports: info.imports };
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

function buildFromWslOnDriveD({ root, crateDir, target, rustFlags, artifactName, cargoArgs }) {
  if (process.platform !== "linux" || process.arch !== "x64") return undefined;
  const winCargo = resolveWslWindowsTool("METIS_WIN_CARGO", "cargo.exe");
  const winRustc = resolveWslWindowsTool("METIS_WIN_RUSTC", "rustc.exe");
  if (!winCargo || !winRustc || !existsSync(winCargo) || !existsSync(winRustc)) {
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
  const stageName = `metis-addon-win-${process.pid}-${Date.now()}`;
  const stageWsl = join(tempRootWsl, stageName);
  const stageWin = `${tempRootWin}\\${stageName}`;
  const targetWin = `${stageWin}\\target`;
  const cleanup = () => {
    try {
      execFileSync("cmd.exe", ["/c", `if exist ${stageWin} rd /s /q ${stageWin}`], { stdio: ["ignore", "pipe", "pipe"] });
    } catch {}
  };
  try {
    const destWsl = join(stageWsl, crateDir);
    mkdirSync(destWsl, { recursive: true });
    cpSync(join(root, crateDir), destWsl, {
      recursive: true,
      filter: src => !src.split("/").includes("target"),
    });
    const storageDestWsl = join(stageWsl, "native/storage/crates/metis-session-store");
    mkdirSync(storageDestWsl, { recursive: true });
    cpSync(join(root, "native/storage/crates/metis-session-store"), storageDestWsl, {
      recursive: true,
      filter: src => !src.split("/").includes("target"),
    });
    const wslEnv = {
      ...process.env,
      RUSTFLAGS: rustFlags.join(" "),
      CARGO_TARGET_DIR: targetWin,
      CARGO_TERM_COLOR: "never",
      WSLENV: "RUSTFLAGS:CARGO_TARGET_DIR:CARGO_TERM_COLOR",
    };
    const rustc = execFileSync(winRustc, ["--version"], { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] }).trim();
    const cargo = execFileSync(winCargo, ["--version"], { encoding: "utf8", stdio: ["ignore", "pipe", "pipe"] }).trim();
    const manifestWin = `${stageWin}\\${crateDir.replaceAll("/", "\\")}\\Cargo.toml`;
    const winArgs = [
      "rustc", "--manifest-path", manifestWin, "--release", "--locked", "--target", target,
      "--lib", "--features", "napi", "--crate-type", "cdylib",
    ];
    execFileSync(winCargo, winArgs, { cwd: destWsl, stdio: ["ignore", "inherit", "inherit"], env: wslEnv });
    return {
      builtPath: join(stageWsl, "target", target, "release", artifactName),
      buildMeta: { commands: [["cargo", ...cargoArgs]], rustc, cargo, linker: "link.exe", rustFlags },
      cleanup,
    };
  } catch (error) {
    cleanup();
    throw error;
  }
}

runAddonAssets({
  platform: "win32",
  target: "x86_64-pc-windows-msvc",
  rustFlags: ["-C", "target-feature=+crt-static", "-C", "target-cpu=x86-64"],
  targetDirectory: join(process.env.CARGO_TARGET_DIR ?? ".work/native-addon-win-build", "win32-x64"),
  artifactName: "metis_helper.dll",
  inspectAbi: peAddonAbi,
  buildOverride: buildFromWslOnDriveD,
});
