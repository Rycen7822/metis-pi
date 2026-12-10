import { join } from "node:path";
import { checkoutCommand, runNativeAssetTarget, windowsPeAbi, wslCargoOverride } from "../../scripts/lib/native-build.mjs";

const target = "x86_64-pc-windows-msvc";
const crates = [
  { directory: "native/tools", bins: ["metis_exec_bridge"] },
  { directory: "native/services/crates/metis-helper", bins: ["metis_serve_ipc", "metis_condense"] },
];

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
    CARGO_ENCODED_RUSTFLAGS: [
      ...rustFlags,
      `-Lnative=${WINDOWS_SDK_LIB}/um/x64`,
      `-Lnative=${WINDOWS_SDK_LIB}/ucrt/x64`,
      `-Lnative=${WINDOWS_MSVC_LIB}`,
    ].join("\x1f"),
  });
  return { linker: "rust-lld" };
}

runNativeAssetTarget({
  usage: "node native/tools/build-win32-x64.mjs",
  platform: "win32",
  target,
  manifestName: "helper.json",
  label: "native helpers",
  verificationNote: "Requires a source checkout; installed packages contain helper bytes only.",
  rustDirs: [...crates.map(c => c.directory), "native/core", "native/storage/crates/metis-session-idx"],
  modifiedDirs: crates.map(c => c.directory),
  buildInputs: [
    "scripts/lib/native-assets.mjs", "scripts/lib/native-build.mjs",
    "native/tools/build-linux-x64.mjs", "native/tools/build-win32-x64.mjs",
  ],
  targetDirectory: process.platform === "win32" && process.env.CARGO_TARGET_DIR
    ? process.env.CARGO_TARGET_DIR
    : join(process.env.CARGO_TARGET_DIR ?? ".work/native-tools-win-build", "owned-rust1.94.0-win-x64"),
  cargoInvocations: crates.map(({ directory, bins }) => ({
    directory,
    args: [
      "build", "--manifest-path", `${directory}/Cargo.toml`, "--release", "--locked", "--target", target,
      ...bins.flatMap(bin => ["--bin", bin]),
    ],
  })),
  outputs: crates.flatMap(({ bins }) => bins.map(bin => ({ builtName: `${bin}.exe` }))),
  inspectAbi: path => windowsPeAbi(path),
  configure: configureWindows,
  buildOverride: wslCargoOverride({
    prefix: "metis-tools-win",
    dirs: [
      "native/core",
      "native/storage/crates/metis-session-idx",
      "native/storage/crates/metis-session-store",
      ...crates.map(c => c.directory),
    ],
    optional: true,
    skipIf: () => Boolean(
      process.env.ZIG && process.env.WINDOWS_ZIGCC && process.env.WINDOWS_SDK_LIB && process.env.WINDOWS_MSVC_LIB,
    ),
  }),
});
