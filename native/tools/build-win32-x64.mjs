import { execFileSync } from "node:child_process";
import { join } from "node:path";
import { stageWslDriveD, windowsPeAbi } from "../../scripts/lib/native-build.mjs";
import { checkoutCommand, runHelperAssets } from "./helper-assets.mjs";

// Ship a static C runtime so a separate Visual C++ redistributable is not required.
const peAbi = path => windowsPeAbi(path);

function buildFromWslOnDriveD({ root, crates, target, rustFlags, cargoOptions, builds }) {
  const { ZIG, WINDOWS_ZIGCC, WINDOWS_SDK_LIB, WINDOWS_MSVC_LIB } = process.env;
  if (ZIG && WINDOWS_ZIGCC && WINDOWS_SDK_LIB && WINDOWS_MSVC_LIB) return undefined;
  return stageWslDriveD({
    root,
    prefix: "metis-tools-win",
    dirs: [
      "native/core",
      "native/storage/crates/metis-session-idx",
      "native/storage/crates/metis-session-store",
      ...crates.map(c => c.directory),
    ],
    rustFlags,
    optional: true,
    run({ stageWsl, stageWin, winCargo, wslEnv, rustc, cargo }) {
      for (const { directory, bins } of crates) {
        const destWsl = join(stageWsl, directory);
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
      };
    },
  });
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
