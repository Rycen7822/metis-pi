import { execFileSync } from "node:child_process";
import { join } from "node:path";
import { stageWslDriveD, windowsPeAbi } from "../../scripts/lib/native-build.mjs";
import { runAddonAssets } from "./addon-assets.mjs";

const peAddonAbi = path => windowsPeAbi(path, { dll: true, extra: { napiVersion: 8 } });

function buildFromWslOnDriveD({ root, crateDir, target, rustFlags, artifactName, cargoArgs }) {
  return stageWslDriveD({
    root,
    prefix: "metis-addon-win",
    dirs: [
      crateDir,
      "native/core",
      "native/storage/crates/metis-session-idx",
      "native/storage/crates/metis-session-store",
    ],
    rustFlags,
    run({ stageWsl, stageWin, winCargo, wslEnv, rustc, cargo }) {
      const destWsl = join(stageWsl, crateDir);
      const manifestWin = `${stageWin}\\${crateDir.replaceAll("/", "\\")}\\Cargo.toml`;
      const winArgs = [
        "rustc", "--manifest-path", manifestWin, "--release", "--locked", "--target", target,
        "--lib", "--features", "napi", "--crate-type", "cdylib",
      ];
      execFileSync(winCargo, winArgs, { cwd: destWsl, stdio: ["ignore", "inherit", "inherit"], env: wslEnv });
      return {
        builtPath: join(stageWsl, "target", target, "release", artifactName),
        buildMeta: { commands: [["cargo", ...cargoArgs]], rustc, cargo, linker: "link.exe", rustFlags },
      };
    },
  });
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
