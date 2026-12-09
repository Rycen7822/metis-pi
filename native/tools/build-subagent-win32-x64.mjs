import { join } from "node:path";
import { runNativeAssetTarget, windowsPeAbi, wslCargoOverride } from "../../scripts/lib/native-build.mjs";

const crateDir = "native/services/crates/metis-subagent-bridge";
const target = "x86_64-pc-windows-msvc";

runNativeAssetTarget({
  usage: "node native/tools/build-subagent-win32-x64.mjs",
  platform: "win32",
  target,
  manifestName: "subagent.json",
  manifestField: "asset",
  label: "subagent bridge",
  verificationNote: "Requires a source checkout; installed packages contain bridge bytes only.",
  rustDirs: [crateDir],
  buildInputs: [
    "scripts/lib/native-assets.mjs", "scripts/lib/native-build.mjs",
    "native/tools/build-subagent-linux-x64.mjs", "native/tools/build-subagent-win32-x64.mjs",
  ],
  targetDirectory: join(process.env.CARGO_TARGET_DIR ?? ".work/native-subagent-win-build", "win32-x64"),
  cargoInvocations: [{
    directory: crateDir,
    args: [
      "build", "--manifest-path", `${crateDir}/Cargo.toml`, "--release", "--locked", "--target", target,
      "--bin", "metis_subagent_bridge",
    ],
  }],
  outputs: [{ builtName: "metis_subagent_bridge.exe" }],
  inspectAbi: path => windowsPeAbi(path),
  buildOverride: wslCargoOverride({ prefix: "metis-subagent-win", dirs: [crateDir] }),
});
