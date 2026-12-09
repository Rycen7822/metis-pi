import { execFileSync } from "node:child_process";
import { chmodSync, copyFileSync, mkdirSync, readFileSync, renameSync, rmSync, statSync, writeFileSync } from "node:fs";
import { dirname, join, resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { fileHash, hash } from "../../scripts/lib/native-assets.mjs";
import { collectRustInputs } from "../../scripts/lib/native-build.mjs";

const root = fileURLToPath(new URL("../../", import.meta.url));
const crates = [
  { directory: "native/tools", folder: "exec", bins: ["metis_exec_bridge"] },
  { directory: "native/services/crates/metis-helper", folder: "helper", bins: ["metis_serve_ipc", "metis_condense"] },
];
const sharedDirs = [
  "native/core",
  "native/storage/crates/metis-session-idx",
];
const buildInputs = [
  "scripts/lib/native-assets.mjs", "scripts/lib/native-build.mjs",
  "native/tools/helper-assets.mjs",
  "native/tools/build-linux-x64.mjs", "native/tools/build-win32-x64.mjs",
];
const rustFlags = ["-C", "target-feature=+crt-static", "-C", "target-cpu=x86-64"];

export function checkoutCommand(command, args) {
  return execFileSync(command, args, { cwd: root, encoding: "utf8", env: { ...process.env, LC_ALL: "C" } }).trim();
}

function collectInputs() {
  return collectRustInputs(root, [...crates.map(c => c.directory), ...sharedDirs], buildInputs);
}

function publish(path, write) {
  const temporary = `${path}.tmp-${process.pid}`;
  try {
    write(temporary);
    renameSync(temporary, path);
  } finally { rmSync(temporary, { force: true }); }
}

// The manifest and installation rules are shared. Each entry point owns its toolchain and ABI policy.
export function runHelperAssets({ platform, target, targetDirectory, cargoOptions = [], configure, inspectAbi, buildOverride }) {
  const mode = process.argv[2] ?? "build";
  if (process.argv.length > 3 || !["build", "verify"].includes(mode)) {
    throw new Error(`Usage: node native/tools/build-${platform}-x64.mjs [build|verify]`);
  }
  const pkgRel = `packages/metis-native-${platform}-x64`;
  const manifestPath = join(root, `${pkgRel}/bin/.manifests/helper.json`);
  const helpers = crates.flatMap(({ bins }) => bins.map(bin => {
    const name = platform === "win32" ? `${bin}.exe` : bin;
    return { name, path: `${pkgRel}/bin/${name}` };
  }));
  const inputs = collectInputs();
  const sourceDigest = hash(JSON.stringify(inputs));
  const verify = manifest => {
    if (manifest.schemaVersion !== 1 || manifest.target !== target || manifest.source.root !== "native") {
      throw new Error("Unexpected native helper manifest");
    }
    if (JSON.stringify(inputs) !== JSON.stringify(manifest.source.inputs) || sourceDigest !== manifest.source.sha256) {
      throw new Error("Checkout Rust/Cargo/build inputs differ from the packaged native helper manifest; rebuild the helpers");
    }
    if (manifest.assets.length !== helpers.length) throw new Error("Unexpected native helper asset count");
    for (const helper of helpers) {
      const asset = manifest.assets.find(candidate => candidate.path === helper.path);
      const file = join(root, helper.path);
      const stat = statSync(file);
      if (!asset || asset.bytes !== stat.size || asset.sha256 !== fileHash(file)) {
        throw new Error(`${helper.path}: packaged bytes differ from the manifest`);
      }
      if (platform === "linux" && !(stat.mode & 0o111)) throw new Error(`${helper.path}: executable permission is required`);
      if (JSON.stringify(asset.abi) !== JSON.stringify(inspectAbi(file))) throw new Error(`${helper.path}: ABI differs from the manifest`);
    }
    console.log(`Checkout sources and packaged ${target} helpers verified.`);
  };
  if (mode === "verify") {
    verify(JSON.parse(readFileSync(manifestPath, "utf8")));
    return;
  }

  const builds = crates.map(({ directory, bins }) => [
    "build", "--manifest-path", `${directory}/Cargo.toml`, "--release", "--locked", "--target", target, ...cargoOptions,
    ...bins.flatMap(bin => ["--bin", bin]),
  ]);
  let release;
  let buildMeta;
  let cleanup = () => {};
  const override = buildOverride?.({ root, crates, target, rustFlags, cargoOptions, builds });
  if (override) {
    release = override.releaseDir;
    buildMeta = override.buildMeta;
    cleanup = override.cleanup ?? cleanup;
  } else {
    const output = resolve(root, targetDirectory);
    const environment = { ...process.env, CARGO_TARGET_DIR: output, CARGO_ENCODED_RUSTFLAGS: rustFlags.join("\x1f") };
    const linkerInfo = configure(environment, rustFlags);
    for (const args of builds) execFileSync("cargo", args, { cwd: root, stdio: "inherit", env: environment });
    release = join(output, target, "release");
    buildMeta = {
      commands: builds.map(args => ["cargo", ...args]),
      rustc: checkoutCommand("rustc", ["--version"]), cargo: checkoutCommand("cargo", ["--version"]), ...linkerInfo, rustFlags,
    };
  }
  try {
    if (JSON.stringify(collectInputs()) !== JSON.stringify(inputs)) throw new Error("Native source changed while building");
    const assets = helpers.map(({ name, path }) => {
      const file = join(release, name);
      return { path, sha256: fileHash(file), bytes: statSync(file).size, abi: inspectAbi(file) };
    });
    const manifest = {
      schemaVersion: 1, target,
      source: { root: "native", baseRevision: checkoutCommand("git", ["rev-parse", "HEAD"]),
        baseRef: checkoutCommand("git", ["describe", "--tags", "--always", "HEAD"]),
        modified: Boolean(checkoutCommand("git", ["status", "--porcelain", "--", ...crates.map(crate => crate.directory)])),
        verification: "Requires a source checkout; installed packages contain helper bytes only.",
        sha256: sourceDigest, inputs },
      build: buildMeta,
      assets,
    };
    for (const { path, name } of helpers) {
      const destination = join(root, path);
      mkdirSync(dirname(destination), { recursive: true });
      publish(destination, file => {
        copyFileSync(join(release, name), file);
        if (platform === "linux") chmodSync(file, 0o755);
      });
    }
    mkdirSync(dirname(manifestPath), { recursive: true });
    publish(manifestPath, file => writeFileSync(file, `${JSON.stringify(manifest, null, 2)}\n`));
    verify(manifest);
  } finally {
    cleanup();
  }
}
