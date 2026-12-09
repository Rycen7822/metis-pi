import { execFileSync } from "node:child_process";
import { join, resolve } from "node:path";
import { stageWslDriveD, windowsPeAbi } from "../../scripts/lib/native-build.mjs";
import {
	checkoutCommand,
	collectTuiInputs,
	parseMode,
	root,
	rustFlags,
	verifyTuiManifest,
	writeTuiManifestAndBinary,
} from "./tui-assets.mjs";

const platform = "win32";
const target = "x86_64-pc-windows-msvc";
const assetPath = "packages/metis-native-win32-x64/bin/metis.exe";
const manifestPath = join(root, "packages/metis-native-win32-x64/bin/.manifests/tui.json");

const peAbi = (binaryPath) => windowsPeAbi(binaryPath);

function buildNativeWindows(inputsBefore) {
	const targetDir = resolve(root, process.env.CARGO_TARGET_DIR ?? ".work/native-tui-win-build");
	const args = [
		"build",
		"--manifest-path",
		"native/tui/Cargo.toml",
		"--release",
		"--locked",
		"--target",
		target,
		"--bin",
		"metis",
	];
	const env = {
		...process.env,
		CARGO_TARGET_DIR: targetDir,
		CARGO_ENCODED_RUSTFLAGS: rustFlags.join("\x1f"),
	};
	execFileSync("cargo", args, { cwd: root, stdio: ["ignore", "inherit", "inherit"], env });
	const builtBinaryPath = join(targetDir, target, "release", "metis.exe");
	writeTuiManifestAndBinary({
		platform,
		target,
		assetPath,
		manifestPath,
		builtBinaryPath,
		inputsBefore,
		buildMeta: {
			commands: [["cargo", ...args]],
			rustc: checkoutCommand("rustc", ["--version"]),
			cargo: checkoutCommand("cargo", ["--version"]),
			linker: "link.exe",
			rustFlags,
		},
		inspectAbi: peAbi,
	});
}

function buildFromWslOnDriveD(inputsBefore) {
	const staged = stageWslDriveD({
		root,
		prefix: "metis-tui-win",
		dirs: ["native/tui", "native/core", "native/storage"],
		rustFlags,
		run({ stageWsl, stageWin, winCargo, wslEnv, rustc, cargo }) {
			const manifestWin = `${stageWin}\\native\\tui\\Cargo.toml`;
			const args = [
				"build",
				"--manifest-path",
				manifestWin,
				"--release",
				"--locked",
				"--target",
				target,
				"--bin",
				"metis",
			];
			execFileSync(winCargo, args, {
				cwd: join(stageWsl, "native/tui"),
				stdio: ["ignore", "inherit", "inherit"],
				env: wslEnv,
			});
			return {
				builtBinaryPath: join(stageWsl, "target", target, "release", "metis.exe"),
				buildMeta: {
					commands: [
						[
							"cargo",
							"build",
							"--manifest-path",
							"native/tui/Cargo.toml",
							"--release",
							"--locked",
							"--target",
							target,
							"--bin",
							"metis",
						],
					],
					rustc,
					cargo,
					linker: "link.exe",
					rustFlags,
				},
			};
		},
	});
	try {
		writeTuiManifestAndBinary({
			platform,
			target,
			assetPath,
			manifestPath,
			builtBinaryPath: staged.builtBinaryPath,
			inputsBefore,
			buildMeta: staged.buildMeta,
			inspectAbi: peAbi,
		});
	} finally {
		staged.cleanup();
	}
}

const mode = parseMode(platform);
if (mode === "verify") {
	verifyTuiManifest({ platform, target, assetPath, manifestPath, inspectAbi: peAbi });
} else {
	const inputsBefore = collectTuiInputs();
	if (process.platform === "win32") buildNativeWindows(inputsBefore);
	else if (process.platform === "linux" && process.arch === "x64") buildFromWslOnDriveD(inputsBefore);
	else throw new Error("Build Windows x64 metis on Windows x64 or WSL2 Linux x64.");
}
