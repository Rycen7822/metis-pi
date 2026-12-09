import { checkoutCommand, inspectStaticElfAbi, runNativeAssetTarget } from "../../scripts/lib/native-build.mjs";

if (process.platform !== "linux" || process.arch !== "x64") {
  throw new Error("This builder verifies Linux x64 assets on Linux x64");
}

const target = "x86_64-unknown-linux-musl";
const crates = [
  { directory: "native/tools", bins: ["metis_exec_bridge"] },
  { directory: "native/services/crates/metis-helper", bins: ["metis_serve_ipc", "metis_condense"] },
];

runNativeAssetTarget({
  usage: "node native/tools/build-linux-x64.mjs",
  platform: "linux",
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
  targetDirectory: process.env.CARGO_TARGET_DIR ?? ".work/native-tools-build",
  cargoInvocations: crates.map(({ directory, bins }) => ({
    directory,
    args: [
      "build", "--manifest-path", `${directory}/Cargo.toml`, "--release", "--locked", "--target", target,
      "--offline", ...bins.flatMap(bin => ["--bin", bin]),
    ],
  })),
  outputs: crates.flatMap(({ bins }) => bins.map(builtName => ({ builtName }))),
  inspectAbi: path => inspectStaticElfAbi(path),
  configure(environment) {
    environment.CC_x86_64_unknown_linux_musl = "musl-gcc";
    environment.CARGO_TARGET_X86_64_UNKNOWN_LINUX_MUSL_LINKER = "musl-gcc";
    return { linker: "musl-gcc", linkerVersion: checkoutCommand("musl-gcc", ["--version"]).split("\n")[0] };
  },
});
