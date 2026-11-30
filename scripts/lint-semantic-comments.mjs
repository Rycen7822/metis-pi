import { readFileSync } from "node:fs";

const rust = "src/neural-search/semantic/src";
const allowed = {
  [`${rust}/ranking/guarded.rs`]: [],
  [`${rust}/ranking/guarded/priors.rs`]: [
    "//! Query/path priors adapted from Semble (MIT); see ../../../notices/Semble-MIT.txt.",
  ],
  [`${rust}/ranking/guarded/source.rs`]: [],
  [`${rust}/semantic/blink.rs`]: [],
  [`${rust}/semantic/blink/wordpiece.rs`]: [],
  "scripts/prepare-semantic-blink.mjs": [],
  "scripts/build-semantic-assets.mjs": [
    "// The Linux CLI links to GLIBC_2.39; lowering this requires a rebuilt and qualified binary.",
  ],
};
const quoted = /"(?:\\.|[^"\\])*"|'(?:\\.|[^'\\])*'|`(?:\\.|[^`\\])*`/g;
for (const [file, baseline] of Object.entries(allowed)) {
  const pending = new Set(baseline);
  const lines = readFileSync(new URL(`../${file}`, import.meta.url), "utf8").split("\n");
  for (const [index, line] of lines.entries()) {
    if (pending.delete(line.trim())) continue;
    if (/(^|[^:\\])\/\/|\/\*/.test(line.replace(quoted, ""))) {
      console.error(`${file}:${index + 1}: new comment is outside the reviewed allowlist.`);
      process.exitCode = 1;
    }
  }
  if (pending.size) {
    console.error(`${file}: remove stale entries from the comment allowlist.`);
    process.exitCode = 1;
  }
}
