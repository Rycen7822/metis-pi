import { execFileSync } from "node:child_process";
import { chmodSync, copyFileSync, mkdirSync, readFileSync, renameSync, rmSync, statSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { fileHash, hash } from "../../scripts/lib/native-assets.mjs";
import { collectRustInputs } from "../../scripts/lib/native-build.mjs";

export const root = fileURLToPath(new URL("../../", import.meta.url));
const crateDir = "native/services/crates/metis-helper";
const extraCrateDirs = [
  "native/core",
  "native/storage/crates/metis-session-idx",
  "native/storage/crates/metis-session-store",
];
const buildInputs = [
  "scripts/lib/native-assets.mjs",
  "scripts/lib/native-build.mjs",
  "native/tools/addon-assets.mjs",
  "native/tools/build-addon-linux-x64.mjs",
  "native/tools/build-addon-win32-x64.mjs",
];

export function checkoutCommand(command, args) {
  return execFileSync(command, args, { cwd: root, encoding: "utf8", env: { ...process.env, LC_ALL: "C" } }).trim();
}

export function collectAddonInputs() {
  return collectRustInputs(root, [crateDir, ...extraCrateDirs], buildInputs);
}

function publish(path, write) {
  const temporary = `${path}.tmp-${process.pid}`;
  try {
    write(temporary);
    renameSync(temporary, path);
  } finally {
    rmSync(temporary, { force: true });
  }
}

export function runAddonAssets({ platform, target, rustFlags, targetDirectory, artifactName, inspectAbi, buildOverride }) {
  const mode = process.argv[2] ?? "build";
  if (process.argv.length > 3 || !["build", "verify"].includes(mode)) {
    throw new Error(`Usage: node native/tools/build-addon-${platform}-x64.mjs [build|verify]`);
  }
  const pkgRel = `packages/metis-native-${platform}-x64`;
  const assetPath = `${pkgRel}/bin/metis_native.node`;
  const manifestPath = join(root, `${pkgRel}/bin/.manifests/addon.json`);
  const inputs = collectAddonInputs();
  const sourceDigest = hash(JSON.stringify(inputs));

  const verify = manifest => {
    if (manifest.schemaVersion !== 1 || manifest.target !== target || manifest.source.root !== "native") {
      throw new Error("Unexpected native addon manifest");
    }
    if (JSON.stringify(inputs) !== JSON.stringify(manifest.source.inputs) || sourceDigest !== manifest.source.sha256) {
      throw new Error("Checkout Rust/Cargo/build inputs differ from the packaged native addon manifest; rebuild the addon");
    }
    const file = join(root, assetPath);
    const stat = statSync(file);
    if (!manifest.asset || manifest.asset.path !== assetPath || manifest.asset.bytes !== stat.size || manifest.asset.sha256 !== fileHash(file)) {
      throw new Error(`${assetPath}: packaged bytes differ from the manifest`);
    }
    if (JSON.stringify(manifest.asset.abi) !== JSON.stringify(inspectAbi(file))) {
      throw new Error(`${assetPath}: ABI differs from the manifest`);
    }
    console.log(`Checkout sources and packaged ${target} addon verified.`);
  };

  if (mode === "verify") {
    verify(JSON.parse(readFileSync(manifestPath, "utf8")));
    return;
  }

  const cargoArgs = [
    "rustc", "--manifest-path", `${crateDir}/Cargo.toml`, "--release", "--locked", "--target", target,
    "--lib", "--features", "napi", "--crate-type", "cdylib",
  ];
  let builtPath;
  let buildMeta;
  let cleanup = () => {};
  const override = buildOverride?.({ root, crateDir, target, rustFlags, artifactName, cargoArgs });
  if (override) {
    builtPath = override.builtPath;
    buildMeta = override.buildMeta;
    cleanup = override.cleanup ?? cleanup;
  } else {
    const output = resolve(root, targetDirectory);
    const environment = { ...process.env, CARGO_TARGET_DIR: output, CARGO_ENCODED_RUSTFLAGS: rustFlags.join("\x1f") };
    execFileSync("cargo", cargoArgs, { cwd: root, stdio: "inherit", env: environment });
    builtPath = join(output, target, "release", artifactName);
    buildMeta = {
      commands: [["cargo", ...cargoArgs]],
      rustc: checkoutCommand("rustc", ["--version"]),
      cargo: checkoutCommand("cargo", ["--version"]),
      rustFlags,
    };
  }
  try {
    if (JSON.stringify(collectAddonInputs()) !== JSON.stringify(inputs)) {
      throw new Error("Native addon source changed while building");
    }
    const abi = inspectAbi(builtPath);
    const manifest = {
      schemaVersion: 1,
      target,
      source: {
        root: "native",
        baseRevision: checkoutCommand("git", ["rev-parse", "HEAD"]),
        baseRef: checkoutCommand("git", ["describe", "--tags", "--always", "HEAD"]),
        modified: Boolean(checkoutCommand("git", ["status", "--porcelain", "--", crateDir, ...extraCrateDirs])),
        verification: "Requires a source checkout; installed packages contain addon bytes only.",
        sha256: sourceDigest,
        inputs,
      },
      build: buildMeta,
      asset: { path: assetPath, sha256: fileHash(builtPath), bytes: statSync(builtPath).size, abi },
    };
    const destination = join(root, assetPath);
    mkdirSync(dirname(destination), { recursive: true });
    publish(destination, file => {
      copyFileSync(builtPath, file);
      if (platform === "linux") chmodSync(file, 0o755);
    });
    mkdirSync(dirname(manifestPath), { recursive: true });
    publish(manifestPath, file => writeFileSync(file, `${JSON.stringify(manifest, null, 2)}\n`));
    verify(manifest);
  } finally {
    cleanup();
  }
}
