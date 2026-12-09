import { execFileSync } from "node:child_process";
import { rmSync } from "node:fs";
import { join, resolve } from "node:path";
import {
	checkoutCommand,
	collectTuiInputs,
	parseMode,
	root,
	rustFlags,
	verifyTuiManifest,
	writeTuiManifestAndBinary,
} from "./tui-assets.mjs";

if (process.platform !== "linux" || process.arch !== "x64") {
	throw new Error("This builder builds/verifies Linux x64 metis assets on Linux x64");
}

const platform = "linux";
const target = "x86_64-unknown-linux-musl";
const assetPath = "packages/metis-native-linux-x64/bin/metis";
const manifestPath = join(root, "packages/metis-native-linux-x64/bin/.manifests/tui.json");

function staticPieAbi(binaryPath) {
	const elf = checkoutCommand("readelf", ["-W", "-h", "-l", "-d", "-V", binaryPath]);
	if (!/Class:\s+ELF64/.test(elf) || !/Machine:\s+Advanced Micro Devices X86-64/.test(elf)) {
		throw new Error(`${binaryPath}: expected x86-64 ELF64`);
	}
	if (!/Type:\s+DYN\b/.test(elf)) {
		throw new Error(`${binaryPath}: expected static-PIE (ET_DYN) ELF`);
	}
	if (/\bINTERP\b/.test(elf)) throw new Error(`${binaryPath}: dynamic interpreter is not allowed`);
	if (/\(NEEDED\)/.test(elf)) throw new Error(`${binaryPath}: shared-library dependency is not allowed`);
	if (/GLIBC_[\d.]+/.test(elf)) throw new Error(`${binaryPath}: GLIBC dependency is not allowed`);
	return { machine: "x86-64", type: "static-pie", interpreter: null, needed: [], glibcVersions: [] };
}

const mode = parseMode(platform);
if (mode === "verify") {
	verifyTuiManifest({ platform, target, assetPath, manifestPath, inspectAbi: staticPieAbi });
} else {
	const inputsBefore = collectTuiInputs();
	const customTarget = process.env.CARGO_TARGET_DIR;
	const targetDir = resolve(root, customTarget ?? `.work/native-tui-linux-${process.pid}`);
	const args = [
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
	];
	const env = {
		...process.env,
		CARGO_TARGET_DIR: targetDir,
		CARGO_ENCODED_RUSTFLAGS: rustFlags.join("\x1f"),
		CC_x86_64_unknown_linux_musl: "musl-gcc",
		AR_x86_64_unknown_linux_musl: "ar",
	};
	try {
		execFileSync("cargo", args, { cwd: root, stdio: "inherit", env });
		const builtBinaryPath = join(targetDir, target, "release", "metis");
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
				linker: "rust-lld (musl self-contained)",
				rustFlags,
			},
			inspectAbi: staticPieAbi,
		});
	} finally {
		if (!customTarget) rmSync(targetDir, { recursive: true, force: true });
	}
}
