import { execFileSync } from "node:child_process";
import { existsSync, lstatSync, readdirSync, readFileSync } from "node:fs";
import { dirname, join, relative, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../", import.meta.url));
const MAX_LINE_LEN = 150;
const SKIP_DIRS = new Set(["target", "node_modules", ".work", "__pycache__", ".git"]);
const SYMLINK_ROOTS = [
  "extensions", "src", "native", "packages", "scripts", "test", "assets", "skills", "themes", "docs", "config", "sdk-patches",
];
const LINE_LEN_ROOTS = [
  "extensions", "src", "native/core/crates", "native/storage/crates", "native/tui/crates", "native/services/crates", "scripts",
];
const LINE_LEN_EXT = /\.(?:ts|mts|js|mjs|rs|py)$/;
const LINE_LEN_SKIP = [
  /^src\/(?:pi-web-access|neural-search|ask-user-question)\//,
  /^src\/(?:tui-host|extensions-bundle)\/dist\//,
  /^scripts\/lib\/native-assets\.mjs$/,
  /^vendor\//,
];

const errors = [];
const toRel = (full) => relative(root, full).split(sep).join("/");

function walk(dir, onEntry) {
  if (!existsSync(dir)) return;
  for (const name of readdirSync(dir)) {
    if (SKIP_DIRS.has(name)) continue;
    const full = join(dir, name);
    const stat = lstatSync(full);
    onEntry(full, stat);
    if (stat.isDirectory()) walk(full, onEntry);
  }
}

for (const dir of SYMLINK_ROOTS) {
  walk(join(root, dir), (full, stat) => {
    if (stat.isSymbolicLink()) {
      errors.push(`${toRel(full)}: symlink forbidden; replace with a real file or directory copy.`);
    }
  });
}

if (existsSync(join(root, ".git"))) {
  const index = execFileSync("git", ["ls-files", "-s"], { cwd: root, encoding: "utf8" });
  for (const line of index.split("\n")) {
    if (line.startsWith("120000 ")) {
      const path = line.split("\t")[1] ?? line;
      errors.push(`${path}: tracked git symlink forbidden; replace with a real file or directory copy.`);
    }
  }
}

for (const dir of LINE_LEN_ROOTS) {
  walk(join(root, dir), (full, stat) => {
    if (!stat.isFile()) return;
    const rel = toRel(full);
    if (!LINE_LEN_EXT.test(rel) || LINE_LEN_SKIP.some((re) => re.test(rel))) return;
    const lines = readFileSync(full, "utf8").split(/\r?\n/);
    for (let i = 0; i < lines.length; i++) {
      if (lines[i].length > MAX_LINE_LEN) {
        errors.push(`${rel}:${i + 1}: line length ${lines[i].length} exceeds ${MAX_LINE_LEN}; wrap or simplify.`);
      }
    }
  });
}

const docFiles = ["README.md", "README.zh-CN.md"]
  .map((f) => join(root, f))
  .filter((f) => existsSync(f));
walk(join(root, "docs"), (full, stat) => {
  if (stat.isFile() && full.endsWith(".md")) docFiles.push(full);
});
walk(join(root, "src"), (full, stat) => {
  if (stat.isFile() && full.endsWith(`${sep}METIS.md`)) docFiles.push(full);
});

for (const full of docFiles) {
  const rel = toRel(full);
  const lines = readFileSync(full, "utf8").split(/\r?\n/);
  for (let i = 0; i < lines.length; i++) {
    for (const match of lines[i].matchAll(/\[[^\]]*\]\(([^)]+)\)/g)) {
      const raw = match[1].trim();
      if (/^(?:https?:|mailto:|#|\{\{)/.test(raw)) continue;
      const targetRel = raw.split("#")[0];
      if (!targetRel) continue;
      if (!existsSync(resolve(dirname(full), targetRel))) {
        errors.push(`${rel}:${i + 1}: broken relative link "${raw}" (target does not exist).`);
      }
    }
  }
}

const archFile = join(root, "docs/architecture.md");
if (existsSync(archFile)) {
  const text = readFileSync(archFile, "utf8");
  const pathRe = /`((?:extensions|src|native|scripts|assets|docs|sdk-patches|themes|skills|config|test)\/[^`\s*{}]+)`/g;
  for (const match of text.matchAll(pathRe)) {
    const ref = match[1].replace(/\/$/, "");
    if (!existsSync(join(root, ref))) {
      errors.push(`docs/architecture.md: referenced path "${match[1]}" does not exist; update docs/architecture.md.`);
    }
  }
}

if (errors.length > 0) {
  for (const error of errors) console.error(error);
  process.exitCode = 1;
} else {
  console.log("Repo invariants verified (0 symlinks, <=150-char owned lines, valid doc links & architecture paths).");
}
