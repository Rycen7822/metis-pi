import fs from "node:fs";
import path from "node:path";
import { createHash } from "node:crypto";
import { execFileSync } from "node:child_process";
import { isDeepStrictEqual, parseArgs } from "node:util";
import { fileURLToPath } from "node:url";
import { SEMANTIC_EXECUTABLE } from "../src/neural-search/runtime/catalog.mjs";

const { values } = parseArgs({ options: {
  runtime: { type: "string" }, release: { type: "string" }, output: { type: "string" },
} });
if (!values.runtime || !/^[a-zA-Z0-9][a-zA-Z0-9._-]+$/.test(values.release ?? "")) {
  throw new Error("Specify --runtime <prepared-directory> --release <immutable-release-tag> [--output <directory>].");
}
const root = fileURLToPath(new URL("../", import.meta.url));
const runtime = path.resolve(values.runtime);
const output = path.resolve(values.output ?? path.join(root, "external/semantic-release", values.release));
const activeManifest = path.join(root, "src/neural-search/runtime/distribution.json");
const stagedManifest = path.join(output, "distribution.json");
if (stagedManifest === activeManifest) throw new Error("The output must not overwrite the active semantic distribution.");
const previous = JSON.parse(fs.readFileSync(activeManifest, "utf8"));
const catalog = JSON.parse(fs.readFileSync(path.join(runtime, "assets.json"), "utf8"));
const env = { ...process.env, METIS_SEMANTIC_RUNTIME_DIR: runtime, HF_HUB_OFFLINE: "1" };
delete env.LD_LIBRARY_PATH;
delete env.LD_PRELOAD;
const modelNames = ["bekko128", "blink-code"];
const check = JSON.parse(execFileSync(path.join(runtime, SEMANTIC_EXECUTABLE), ["--check-runtime"], {
  env, encoding: "utf8", timeout: 120_000,
}));
if (check.runtime_check !== 1 || !Array.isArray(check.models) || !isDeepStrictEqual([...check.models].sort(), modelNames)) {
  throw new Error("Prepared runtime did not execute both Bekko128 and Blink INT8.");
}
fs.mkdirSync(output, { recursive: true });
const download = `https://github.com/Rycen7822/metis-pi/releases/download/${values.release}`;

function inventory(directory, names) {
  const files = {};
  function collect(name) {
    const file = path.join(directory, name);
    const stat = fs.lstatSync(file);
    if (stat.isDirectory()) for (const child of fs.readdirSync(file).sort()) collect(`${name}/${child}`);
    else if (stat.isFile()) files[name] = stat.size;
    else throw new Error(`Release payload must contain physical files: ${file}`);
  }
  for (const name of names) collect(name);
  return files;
}

async function archive(name, directory, files, notices = []) {
  const filename = `${name}.tar.gz`;
  const target = path.join(output, filename);
  execFileSync("tar", ["--sort=name", "--mtime=@0", "--owner=0", "--group=0", "--numeric-owner", "--format=ustar",
    "-czf", target, "-C", directory, ...Object.keys(files).sort(),
    ...(notices.length ? ["-C", runtime, ...notices] : [])], { stdio: "inherit" });
  const hash = createHash("sha256");
  for await (const chunk of fs.createReadStream(target)) hash.update(chunk);
  const sha256 = hash.digest("hex");
  return { id: `${name}-${sha256}`, url: `${download}/${filename}`, bytes: fs.statSync(target).size, sha256 };
}

const engineFiles = inventory(runtime, [SEMANTIC_EXECUTABLE, "parsers", "notices"]);
if (!Object.hasOwn(engineFiles, "notices/semantic-upstream-LICENSE")) {
  throw new Error("Stage the upstream license as notices/semantic-upstream-LICENSE.");
}
const engine = { ...await archive("engine-linux-x64", runtime, engineFiles), executable: SEMANTIC_EXECUTABLE, files: engineFiles };
const models = {};
for (const name of modelNames) {
  const { revision, files } = catalog.models[name];
  const approved = { revision, files };
  const old = previous?.models?.[name];
  if (old?.notices && isDeepStrictEqual(old.catalog, approved)) {
    models[name] = old;
    continue;
  }
  const directory = catalog.models[name].directory ?? path.join(runtime, "models", name);
  const sizes = inventory(directory, Object.keys(files));
  for (const [file, metadata] of Object.entries(files)) {
    if (sizes[file] !== metadata.bytes) throw new Error(`Model file size mismatch: ${name}/${file}`);
  }
  const notices = ["notices/Prepared-models-NOTICE.txt", ...(name === "bekko128"
    ? ["notices/Bekko-model-card.md", "notices/Bekko-MIT.txt"]
    : ["notices/Blink-model-card.md", "notices/Blink-MIT.txt"])];
  models[name] = { ...await archive(`model-${name}`, directory, sizes, notices), catalog: approved,
    notices: inventory(runtime, notices) };
}
// The Linux CLI links to GLIBC_2.39; lowering this requires a rebuilt and qualified binary.
const distribution = { format_version: 1, id: values.release, minimum_glibc: "2.39", engine, models };
fs.writeFileSync(stagedManifest, JSON.stringify(distribution, null, 2) + "\n");
console.log(`Release assets: ${output}\nStaged distribution: ${stagedManifest}`);
