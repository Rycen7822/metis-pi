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
  configure: configureWindows, inspectAbi: peAbi,
});
