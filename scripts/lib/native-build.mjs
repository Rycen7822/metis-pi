import { execFileSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync } from "node:fs";
import { join } from "node:path";
import { peInfo, sourceInputs } from "./native-assets.mjs";

const SYSTEM_DLLS = [
  "KERNEL32", "NTDLL", "ADVAPI32", "WS2_32", "OLE32", "SECUR32", "SHELL32", "USER32",
  "CRYPT32", "BCRYPT", "BCRYPTPRIMITIVES", "api-ms-win-[a-z0-9-]+",
];
export const WINDOWS_SYSTEM_IMPORTS = new RegExp(`^(?:${SYSTEM_DLLS.join("|")})\\.dll$`, "i");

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

export function stageWslDriveD({ root, prefix, dirs, rustFlags, optional = false, run }) {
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
