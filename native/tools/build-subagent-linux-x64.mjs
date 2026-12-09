import { existsSync } from "node:fs";
import { join } from "node:path";
import { inspectStaticElfAbi, runNativeAssetTarget } from "../../scripts/lib/native-build.mjs";

const crateDir = "native/services/crates/metis-subagent-bridge";
const target = "x86_64-unknown-linux-musl";

runNativeAssetTarget({
  usage: "node native/tools/build-subagent-linux-x64.mjs",
  platform: "linux",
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
  targetDirectory: join(process.env.CARGO_TARGET_DIR ?? ".work/native-subagent-build", "linux-x64"),
  cargoInvocations: [{
    directory: crateDir,
    args: [
      "build", "--manifest-path", `${crateDir}/Cargo.toml`, "--release", "--locked", "--target", target,
      "--bin", "metis_subagent_bridge",
    ],
  }],
  outputs: [{ builtName: "metis_subagent_bridge" }],
  configure(environment) {
    const muslGcc = process.env.MUSL_GCC ?? "/usr/bin/musl-gcc";
    if (!existsSync(muslGcc)) throw new Error(`Missing musl linker (${muslGcc})`);
    environment.CC_x86_64_unknown_linux_musl = muslGcc;
    environment.AR_x86_64_unknown_linux_musl = "ar";
    return { linker: "rust-lld (musl self-contained)" };
  },
  inspectAbi(path) {
    inspectStaticElfAbi(path);
    return { format: "elf64-x86-64-static", libc: "musl", dynamicLoader: null, neededLibraries: [], glibcSymbols: false };
  },
});
