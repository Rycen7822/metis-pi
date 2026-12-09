import { execFileSync } from "node:child_process";
import { join } from "node:path";
import { stageWslDriveD, windowsPeAbi } from "../../scripts/lib/native-build.mjs";
import { runSubagentAssets } from "./subagent-assets.mjs";

const peAbi = path => windowsPeAbi(path);

function buildFromWslOnDriveD({ root, crateDir, target, rustFlags, binName, cargoArgs }) {
  return stageWslDriveD({
    root,
    prefix: "metis-subagent-win",
    dirs: [crateDir],
    rustFlags,
    run({ stageWsl, stageWin, winCargo, wslEnv, rustc, cargo }) {
      const destWsl = join(stageWsl, crateDir);
      const manifestWin = `${stageWin}\\${crateDir.replaceAll("/", "\\")}\\Cargo.toml`;
      const winArgs = [
        "build", "--manifest-path", manifestWin, "--release", "--locked", "--target", target,
        "--bin", "metis_subagent_bridge",
      ];
      execFileSync(winCargo, winArgs, { cwd: destWsl, stdio: ["ignore", "inherit", "inherit"], env: wslEnv });
      return {
        builtPath: join(stageWsl, "target", target, "release", binName),
        buildMeta: { commands: [["cargo", ...cargoArgs]], rustc, cargo, linker: "link.exe", rustFlags },
      };
    },
  });
}

runSubagentAssets({
  platform: "win32",
  target: "x86_64-pc-windows-msvc",
  targetDirectory: join(process.env.CARGO_TARGET_DIR ?? ".work/native-subagent-win-build", "win32-x64"),
  inspectAbi: peAbi,
  buildOverride: buildFromWslOnDriveD,
});
