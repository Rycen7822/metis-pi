import { runNativeAssetTarget, windowsPeAbi, wslCargoOverride } from "../../scripts/lib/native-build.mjs";

const target = "x86_64-pc-windows-msvc";
const rustDirs = ["native/tui", "native/core", "native/storage"];

runNativeAssetTarget({
	usage: "node native/tui/build-win32-x64.mjs",
	platform: "win32",
	target,
	manifestName: "tui.json",
	sourceRoot: "native/tui",
	label: "metis binary",
	verificationNote: "Requires a source checkout; installed packages contain binary bytes only.",
	rustDirs,
	buildInputs: [
		"scripts/lib/native-assets.mjs",
		"scripts/lib/native-build.mjs",
		"native/tui/build-linux-x64.mjs",
		"native/tui/build-win32-x64.mjs",
	],
	targetDirectory: process.env.CARGO_TARGET_DIR ?? ".work/native-tui-win-build",
	cargoInvocations: [
		{
			directory: "native/tui",
			args: [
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
		},
	],
	outputs: [{ builtName: "metis.exe" }],
	configure() {
		if (process.platform !== "win32") {
			throw new Error("Build Windows x64 metis on Windows x64 or WSL2 Linux x64.");
		}
		return { linker: "link.exe" };
	},
	inspectAbi: (binaryPath) => windowsPeAbi(binaryPath),
	buildOverride: wslCargoOverride({ prefix: "metis-tui-win", dirs: rustDirs }),
});
