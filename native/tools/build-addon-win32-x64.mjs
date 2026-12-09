import { join } from "node:path";
import { runNativeAssetTarget, windowsPeAbi, wslCargoOverride } from "../../scripts/lib/native-build.mjs";

const crateDir = "native/services/crates/metis-helper";
const target = "x86_64-pc-windows-msvc";
const rustDirs = [
  crateDir,
  "native/core",
  "native/storage/crates/metis-session-idx",
  "native/storage/crates/metis-session-store",
];

runNativeAssetTarget({
  usage: "node native/tools/build-addon-win32-x64.mjs",
  platform: "win32",
  target,
  manifestName: "addon.json",
  manifestField: "asset",
  label: "native addon",
  verificationNote: "Requires a source checkout; installed packages contain addon bytes only.",
  rustDirs,
  buildInputs: [
    "scripts/lib/native-assets.mjs", "scripts/lib/native-build.mjs",
    "native/tools/build-addon-linux-x64.mjs", "native/tools/build-addon-win32-x64.mjs",
  ],
  targetDirectory: join(process.env.CARGO_TARGET_DIR ?? ".work/native-addon-win-build", "win32-x64"),
  cargoInvocations: [{
    directory: crateDir,
    args: [
      "rustc", "--manifest-path", `${crateDir}/Cargo.toml`, "--release", "--locked", "--target", target,
      "--lib", "--features", "napi", "--crate-type", "cdylib",
    ],
  }],
  outputs: [{ builtName: "metis_helper.dll", packagedName: "metis_native.node" }],
  checkExecutable: false,
  inspectAbi: path => windowsPeAbi(path, { dll: true, extra: { napiVersion: 8 } }),
  buildOverride: wslCargoOverride({ prefix: "metis-addon-win", dirs: rustDirs }),
});
