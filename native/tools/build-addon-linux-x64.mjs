import { join } from "node:path";
import { inspectDynamicAddonElfAbi, runNativeAssetTarget } from "../../scripts/lib/native-build.mjs";

const crateDir = "native/services/crates/metis-helper";
const target = "x86_64-unknown-linux-gnu";

runNativeAssetTarget({
  usage: "node native/tools/build-addon-linux-x64.mjs",
  platform: "linux",
  target,
  manifestName: "addon.json",
  manifestField: "asset",
  label: "native addon",
  verificationNote: "Requires a source checkout; installed packages contain addon bytes only.",
  rustDirs: [crateDir, "native/core", "native/storage/crates/metis-session-idx", "native/storage/crates/metis-session-store"],
  buildInputs: [
    "scripts/lib/native-assets.mjs", "scripts/lib/native-build.mjs",
    "native/tools/build-addon-linux-x64.mjs", "native/tools/build-addon-win32-x64.mjs",
  ],
  rustFlags: ["-C", "target-cpu=x86-64", "-C", "link-arg=-Wl,--allow-shlib-undefined"],
  targetDirectory: join(process.env.CARGO_TARGET_DIR ?? ".work/native-addon-build", "linux-x64"),
  cargoInvocations: [{
    directory: crateDir,
    args: [
      "rustc", "--manifest-path", `${crateDir}/Cargo.toml`, "--release", "--locked", "--target", target,
      "--lib", "--features", "napi", "--crate-type", "cdylib",
    ],
  }],
  outputs: [{ builtName: "libmetis_helper.so", packagedName: "metis_native.node" }],
  checkExecutable: false,
  inspectAbi: path => inspectDynamicAddonElfAbi(path, {
    glibcMax: [2, 35],
    requiredExports: [
      "jsonEscapedLength",
      "countTokensJson",
      "compareTokensJson",
      "writeDiffFileJson",
      "condenseWriteBlob",
      "sessionStoreOpen",
    ],
  }),
});
