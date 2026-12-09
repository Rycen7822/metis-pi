import { inspectStaticElfAbi, runNativeAssetTarget } from "../../scripts/lib/native-build.mjs";

if (process.platform !== "linux" || process.arch !== "x64") {
	throw new Error("This builder builds/verifies Linux x64 metis assets on Linux x64");
}

const target = "x86_64-unknown-linux-musl";
const customTarget = process.env.CARGO_TARGET_DIR;

runNativeAssetTarget({
	usage: "node native/tui/build-linux-x64.mjs",
	platform: "linux",
	target,
	manifestName: "tui.json",
	sourceRoot: "native/tui",
	label: "metis binary",
	verificationNote: "Requires a source checkout; installed packages contain binary bytes only.",
	rustDirs: ["native/tui", "native/core", "native/storage"],
	buildInputs: [
		"scripts/lib/native-assets.mjs",
		"scripts/lib/native-build.mjs",
		"native/tui/build-linux-x64.mjs",
		"native/tui/build-win32-x64.mjs",
	],
	targetDirectory: customTarget ?? `.work/native-tui-linux-${process.pid}`,
	cleanupTargetDirectory: !customTarget,
	cargoInvocations: [
		{
			directory: "native/tui",
			args: [
				"build",
				"--manifest-path",
				"native/tui/Cargo.toml",
				"--release",
				"--locked",
				"--offline",
				"--target",
				target,
				"--bin",
				"metis",
			],
		},
	],
	outputs: [{ builtName: "metis" }],
	configure(environment) {
		environment.CC_x86_64_unknown_linux_musl = "musl-gcc";
		environment.AR_x86_64_unknown_linux_musl = "ar";
		return { linker: "rust-lld (musl self-contained)" };
	},
	inspectAbi: (binaryPath) => inspectStaticElfAbi(binaryPath, { requirePie: true }),
});
