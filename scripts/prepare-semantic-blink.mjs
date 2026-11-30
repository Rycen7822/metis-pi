import fs from "node:fs";
import path from "node:path";
import { createHash } from "node:crypto";
import { parseArgs } from "node:util";

const { values: { source, runtime } } = parseArgs({ options: {
  source: { type: "string" }, runtime: { type: "string" },
} });
if (!source || !runtime) throw new Error("Specify --source <pinned Blink snapshot> --runtime <staged Linux bundle>.");

const assetsFile = path.join(runtime, "assets.json");
const catalog = JSON.parse(fs.readFileSync(assetsFile, "utf8"));
if (catalog.format_version !== 2 || !catalog.models.bekko128) {
  throw new Error("Staging requires the prepared v2 Bekko asset catalog.");
}
const definition = new URL("../src/neural-search/semantic/manifests/blink-code.json", import.meta.url);
const { manifest, files } = JSON.parse(fs.readFileSync(definition, "utf8"));
const describe = data => ({ bytes: data.length, sha256: createHash("sha256").update(data).digest("hex") });
const payload = new Map();
for (const [file, approved] of Object.entries(files)) {
  const data = fs.readFileSync(path.join(source, file));
  const actual = describe(data);
  if (actual.bytes !== approved.bytes || actual.sha256 !== approved.sha256) {
    throw new Error(`Blink artifact does not match the asset manifest: ${file}`);
  }
  payload.set(file, data);
}
const modelCard = fs.readFileSync(path.join(source, "README.md"));
const preparedManifest = Buffer.from(JSON.stringify(manifest, null, 2) + "\n");
payload.set("manifest.json", preparedManifest);

const directory = path.join(runtime, "models/blink-code");
const notices = path.join(runtime, "notices");
fs.mkdirSync(path.dirname(directory), { recursive: true });
fs.mkdirSync(directory);
fs.mkdirSync(notices, { recursive: true });
for (const [file, data] of payload) fs.writeFileSync(path.join(directory, file), data, { flag: "wx" });
fs.writeFileSync(path.join(notices, "Blink-model-card.md"), modelCard);
for (const file of ["Blink-MIT.txt", "Semble-MIT.txt", "Prepared-models-NOTICE.txt"]) {
  fs.copyFileSync(new URL(`../src/neural-search/semantic/notices/${file}`, import.meta.url), path.join(notices, file));
}
fs.writeFileSync(assetsFile, JSON.stringify({
  format_version: 2,
  models: {
    bekko128: catalog.models.bekko128,
    "blink-code": { revision: manifest.revision, files: { ...files, "manifest.json": describe(preparedManifest) } },
  },
}, null, 2) + "\n");
