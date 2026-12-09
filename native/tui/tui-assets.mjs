import { execFileSync } from "node:child_process";
import { chmodSync, copyFileSync, mkdirSync, readFileSync, renameSync, rmSync, statSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { fileHash, hash, sourceInputs } from "../../scripts/lib/native-assets.mjs";

export const root = fileURLToPath(new URL("../../", import.meta.url));
export const rustFlags = ["-C", "target-feature=+crt-static", "-C", "target-cpu=x86-64"];

const buildInputs = [
	"scripts/lib/native-assets.mjs",
	"native/tui/tui-assets.mjs",
	"native/tui/build-linux-x64.mjs",
	"native/tui/build-win32-x64.mjs",
];

export function checkoutCommand(command, args, options = {}) {
	return execFileSync(command, args, {
		cwd: root,
		encoding: "utf8",
		env: { ...process.env, LC_ALL: "C" },
		stdio: ["ignore", "pipe", "pipe"],
		...options,
	}).trim();
}

export function collectTuiInputs() {
	const include = (name) => name.endsWith(".rs") || name === "Cargo.toml" || name === "Cargo.lock";
	return [
		...sourceInputs(root, join(root, "native/tui"), include, buildInputs),
		...sourceInputs(root, join(root, "native/storage/crates/metis-session-store"), include),
	];
}

export function publishAtomic(targetPath, write) {
	const temporary = `${targetPath}.tmp-${process.pid}`;
	try {
		write(temporary);
		renameSync(temporary, targetPath);
	} finally {
		rmSync(temporary, { force: true });
	}
}

export function parseMode(platform) {
	const mode = process.argv[2] ?? "build";
	if (process.argv.length > 3 || !["build", "verify"].includes(mode)) {
		throw new Error(`Usage: node native/tui/build-${platform}-x64.mjs [build|verify]`);
	}
	return mode;
}

export function verifyTuiManifest({ platform, target, assetPath, manifestPath, inspectAbi }) {
	const manifest = JSON.parse(readFileSync(manifestPath, "utf8"));
	const inputs = collectTuiInputs();
	const sourceDigest = hash(JSON.stringify(inputs));
	if (manifest.schemaVersion !== 1 || manifest.target !== target || manifest.source?.root !== "native/tui") {
		throw new Error(`Unexpected native TUI manifest: ${manifestPath}`);
	}
	if (JSON.stringify(inputs) !== JSON.stringify(manifest.source.inputs) || sourceDigest !== manifest.source.sha256) {
		throw new Error("Checkout native/tui inputs differ from packaged manifest; rebuild metis");
	}
	if (!Array.isArray(manifest.assets) || manifest.assets.length !== 1) {
		throw new Error("Unexpected native TUI asset count");
	}
	const asset = manifest.assets[0];
	const file = join(root, assetPath);
	const stat = statSync(file);
	if (asset.path !== assetPath || asset.bytes !== stat.size || asset.sha256 !== fileHash(file)) {
		throw new Error(`${assetPath}: packaged bytes differ from manifest`);
	}
	if (platform === "linux" && !(stat.mode & 0o111)) {
		throw new Error(`${assetPath}: executable permission is required`);
	}
	const actualAbi = inspectAbi(file);
	if (JSON.stringify(asset.abi) !== JSON.stringify(actualAbi)) {
		throw new Error(`${assetPath}: ABI differs from manifest`);
	}
	console.log(`Checkout sources and packaged ${target} metis binary verified.`);
}

export function writeTuiManifestAndBinary({
	platform,
	target,
	assetPath,
	manifestPath,
	builtBinaryPath,
	inputsBefore,
	buildMeta,
	inspectAbi,
}) {
	const inputsAfter = collectTuiInputs();
	if (JSON.stringify(inputsAfter) !== JSON.stringify(inputsBefore)) {
		throw new Error("native/tui source changed while building");
	}
	const abi = inspectAbi(builtBinaryPath);
	const asset = {
		path: assetPath,
		sha256: fileHash(builtBinaryPath),
		bytes: statSync(builtBinaryPath).size,
		abi,
	};
	const manifest = {
		schemaVersion: 1,
		target,
		source: {
			root: "native/tui",
			baseRevision: checkoutCommand("git", ["rev-parse", "HEAD"]),
			baseRef: checkoutCommand("git", ["describe", "--tags", "--always", "HEAD"]),
			modified: Boolean(
				checkoutCommand("git", ["status", "--porcelain", "--", "native/tui", "native/storage/crates/metis-session-store"]),
			),
			verification: "Requires a source checkout; installed packages contain binary bytes only.",
			sha256: hash(JSON.stringify(inputsBefore)),
			inputs: inputsBefore,
		},
		build: buildMeta,
		assets: [asset],
	};
	const destination = join(root, assetPath);
	mkdirSync(dirname(destination), { recursive: true });
	publishAtomic(destination, (tmp) => {
		copyFileSync(builtBinaryPath, tmp);
		if (platform === "linux") chmodSync(tmp, 0o755);
	});
	mkdirSync(dirname(manifestPath), { recursive: true });
	publishAtomic(manifestPath, (tmp) => writeFileSync(tmp, `${JSON.stringify(manifest, null, 2)}\n`));
	verifyTuiManifest({ platform, target, assetPath, manifestPath, inspectAbi });
}
