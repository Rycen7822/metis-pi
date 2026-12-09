import { execFileSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync } from "node:fs";
import { join, resolve } from "node:path";
import { peInfo } from "../../scripts/lib/native-assets.mjs";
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
const assetPath = "assets/native-tools/tui/win32-x64/metis.exe";
const manifestPath = join(root, "assets/native-tools/tui/win32-x64-manifest.json");

// Ship a static MSVC C runtime so no Visual C++ redistributable DLL is required.
const SYSTEM_IMPORTS =
	/^(?:KERNEL32|NTDLL|ADVAPI32|WS2_32|OLE32|SECUR32|SHELL32|USER32|CRYPT32|BCRYPT|BCRYPTPRIMITIVES|api-ms-win-[a-z0-9-]+)\.dll$/i;

function peAbi(binaryPath) {
	const info = peInfo(binaryPath);
	if (info.machine !== "x86-64") throw new Error(`${binaryPath}: expected an x86-64 PE image`);
	if (info.dll) throw new Error(`${binaryPath}: expected an executable, not a DLL`);
	if (info.imports.some((name) => !SYSTEM_IMPORTS.test(name))) {
		throw new Error(`${binaryPath}: unexpected Windows imports: ${info.imports.join(", ")}`);
	}
	return { machine: "x86-64", crt: "static", imports: info.imports };
}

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

function resolveWslWindowsTool(envName, exeName) {
	if (process.env[envName]) return process.env[envName];
	try {
		const foundWin = execFileSync("cmd.exe", ["/c", "where", exeName], {
			encoding: "utf8",
			stdio: ["ignore", "pipe", "pipe"],
		})
			.split(/\r?\n/)
			.map((line) => line.trim())
			.find(Boolean);
		if (foundWin) {
			const wslPath = execFileSync("wslpath", ["-u", foundWin], {
				encoding: "utf8",
				stdio: ["ignore", "pipe", "pipe"],
			}).trim();
			if (wslPath && existsSync(wslPath)) return wslPath;
		}
	} catch {
	}
	return undefined;
}

function buildFromWslOnDriveD(inputsBefore) {
	const winCargo = resolveWslWindowsTool("METIS_WIN_CARGO", "cargo.exe");
	const winRustc = resolveWslWindowsTool("METIS_WIN_RUSTC", "rustc.exe");
	if (!winCargo || !winRustc || !existsSync(winCargo) || !existsSync(winRustc)) {
		throw new Error("Windows toolchain not found; add cargo.exe/rustc.exe to PATH or set METIS_WIN_CARGO and METIS_WIN_RUSTC.");
	}
	const tempRootWsl = process.env.METIS_WIN_STAGE_DIR ?? "/mnt/d/dev/temp";
	if (!existsSync(tempRootWsl)) {
		throw new Error(`WSL2 Windows build stage directory not found (${tempRootWsl}); set METIS_WIN_STAGE_DIR (never write to C:\\).`);
	}
	const tempRootWin = execFileSync("wslpath", ["-w", tempRootWsl], {
		encoding: "utf8",
		stdio: ["ignore", "pipe", "pipe"],
	}).trim().replace(/[\\/]+$/, "");
	const stageName = `metis-tui-win-${process.pid}-${Date.now()}`;
	const stageWsl = join(tempRootWsl, stageName);
	const stageWin = `${tempRootWin}\\${stageName}`;
	const srcWsl = join(stageWsl, "native/tui");
	const storageWsl = join(stageWsl, "native/storage/crates/metis-session-store");
	const targetWin = `${stageWin}\\target`;
	const rustFlagsStr = rustFlags.join(" ");
	const wslEnv = {
		...process.env,
		RUSTFLAGS: rustFlagsStr,
		CARGO_TARGET_DIR: targetWin,
		CARGO_TERM_COLOR: "never",
		WSLENV: "RUSTFLAGS:CARGO_TARGET_DIR:CARGO_TERM_COLOR",
	};
	const cargoArgs = [
		"build",
		"--manifest-path",
		`${stageWin}\\native\\tui\\Cargo.toml`,
		"--release",
		"--locked",
		"--target",
		target,
		"--bin",
		"metis",
	];
	try {
		mkdirSync(srcWsl, { recursive: true });
		cpSync(join(root, "native/tui"), srcWsl, {
			recursive: true,
			filter: (src) => !src.split("/").includes("target"),
		});
		mkdirSync(storageWsl, { recursive: true });
		cpSync(join(root, "native/storage/crates/metis-session-store"), storageWsl, {
			recursive: true,
			filter: (src) => !src.split("/").includes("target"),
		});
		// Redirect stdin to /dev/null on every Windows executable invoked from WSL2.
		const rustcVersion = execFileSync(winRustc, ["--version"], {
			encoding: "utf8",
			stdio: ["ignore", "pipe", "pipe"],
		}).trim();
		const cargoVersion = execFileSync(winCargo, ["--version"], {
			encoding: "utf8",
			stdio: ["ignore", "pipe", "pipe"],
		}).trim();
		execFileSync(winCargo, cargoArgs, {
			cwd: srcWsl,
			stdio: ["ignore", "inherit", "inherit"],
			env: wslEnv,
		});
		const builtBinaryPath = join(stageWsl, "target", target, "release", "metis.exe");
		writeTuiManifestAndBinary({
			platform,
			target,
			assetPath,
			manifestPath,
			builtBinaryPath,
			inputsBefore,
			buildMeta: {
				commands: [["cargo", "build", "--manifest-path", "native/tui/Cargo.toml", "--release", "--locked", "--target", target, "--bin", "metis"]],
				rustc: rustcVersion,
				cargo: cargoVersion,
				linker: "link.exe",
				rustFlags,
			},
			inspectAbi: peAbi,
		});
	} finally {
		try {
			execFileSync("cmd.exe", ["/c", `if exist ${stageWin} rd /s /q ${stageWin}`], {
				stdio: ["ignore", "pipe", "pipe"],
			});
		} catch {
		}
	}
}

const mode = parseMode(platform);
if (mode === "verify") {
	verifyTuiManifest({ platform, target, assetPath, manifestPath, inspectAbi: peAbi });
} else {
	const inputsBefore = collectTuiInputs();
	if (process.platform === "win32") buildNativeWindows(inputsBefore);
	else if (process.platform === "linux" && process.arch === "x64") buildFromWslOnDriveD(inputsBefore);
	else throw new Error("Build Windows x64 metis assets on Windows x64 or WSL2 Linux x64.");
}
