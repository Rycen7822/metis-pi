import { createHash } from "node:crypto";
import { readdirSync, readFileSync } from "node:fs";
import { join, relative, sep } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("../", import.meta.url));
const baselinePath = join(root, "config/lint/approved-tui-comments.json");
const baseline = JSON.parse(readFileSync(baselinePath, "utf8"));

const digest = (value) => createHash("sha256").update(value.replaceAll("\r\n", "\n").trim()).digest("hex");

function walkRustFiles(dir, out = []) {
  for (const entry of readdirSync(dir, { withFileTypes: true })) {
    const full = join(dir, entry.name);
    if (entry.isDirectory()) {
      if (entry.name === "target") continue;
      walkRustFiles(full, out);
    } else if (entry.isFile() && entry.name.endsWith(".rs")) {
      out.push(full);
    }
  }
  return out;
}

function isIdentContinue(ch) {
  return ch !== undefined && /[A-Za-z0-9_]/.test(ch);
}

function scanRustComments(src) {
  const comments = [];
  let i = 0;
  let line = 1;
  const n = src.length;

  while (i < n) {
    const ch = src[i];
    if (ch === "\n") {
      line++;
      i++;
      continue;
    }

    const prev = i > 0 ? src[i - 1] : "";
    if (!isIdentContinue(prev) && (ch === "r" || ((ch === "b" || ch === "c") && src[i + 1] === "r"))) {
      const rPos = ch === "r" ? i : i + 1;
      let j = rPos + 1;
      while (j < n && src[j] === "#") j++;
      if (src[j] === '"') {
        const endMark = `"${"#".repeat(j - (rPos + 1))}`;
        const end = src.indexOf(endMark, j + 1);
        const stop = end === -1 ? n : end + endMark.length;
        for (let k = i; k < stop; k++) if (src[k] === "\n") line++;
        i = stop;
        continue;
      }
    }

    if (ch === '"') {
      i++;
      while (i < n) {
        if (src[i] === "\\") {
          if (src[i + 1] === "\n") line++;
          i += 2;
        } else if (src[i] === '"') {
          i++;
          break;
        } else {
          if (src[i] === "\n") line++;
          i++;
        }
      }
      continue;
    }

    if (ch === "'") {
      if (src[i + 1] === "\\") {
        let j = i + 2;
        while (j < n && src[j] !== "'" && src[j] !== "\n") j++;
        if (src[j] === "'") {
          i = j + 1;
          continue;
        }
      } else if (i + 2 < n && src[i + 1] !== "\n" && src[i + 2] === "'") {
        i += 3;
        continue;
      }
      i++;
      continue;
    }

    if (ch === "/" && src[i + 1] === "/") {
      const startLine = line;
      let j = i + 2;
      while (j < n && src[j] !== "\n") j++;
      comments.push({ line: startLine, text: src.slice(i, j) });
      i = j;
      continue;
    }

    if (ch === "/" && src[i + 1] === "*") {
      const startLine = line;
      let depth = 1;
      let j = i + 2;
      while (j < n && depth > 0) {
        if (src[j] === "\n") line++;
        if (src[j] === "/" && src[j + 1] === "*") {
          depth++;
          j += 2;
        } else if (src[j] === "*" && src[j + 1] === "/") {
          depth--;
          j += 2;
        } else {
          j++;
        }
      }
      comments.push({ line: startLine, text: src.slice(i, j) });
      i = j;
      continue;
    }

    i++;
  }

  return comments;
}

const files = walkRustFiles(join(root, "native/tui/crates")).sort();
const seenPaths = new Set();

for (const full of files) {
  const rel = relative(root, full).split(sep).join("/");
  seenPaths.add(rel);
  const src = readFileSync(full, "utf8");
  const approved = [...(baseline[rel] ?? [])];
  for (const comment of scanRustComments(src)) {
    const hash = digest(comment.text);
    const idx = approved.indexOf(hash);
    if (idx >= 0) {
      approved.splice(idx, 1);
    } else {
      console.error(`${rel}:${comment.line}: unapproved comment (${hash}). Remove it or review it for the keep list.`);
      process.exitCode = 1;
    }
  }
  for (const stale of approved) {
    console.error(`${rel}: remove stale approval ${stale} from config/lint/approved-tui-comments.json.`);
    process.exitCode = 1;
  }
}

for (const rel of Object.keys(baseline)) {
  if (!seenPaths.has(rel)) {
    console.error(`${rel}: remove deleted file entry from config/lint/approved-tui-comments.json.`);
    process.exitCode = 1;
  }
}
