// Live display-only preview of the write args the model is still generating:
// never writes to disk, never executes, never parses unfinished JSON (the host
// hands already-parsed args), never mutates the args.

import type { Palette } from "./contracts.ts";
import type { ColorLevel } from "./palette.ts";
import type { DiffLayoutOps } from "./contracts.ts";
import type { CopyRow } from "../selection-copy/model.ts";

/** Live write-call stage. The preview component mounts only while the call has
 * no final result, so the completed/failed states belong to the call title. */
export type WriteStage =
  | "receiving-arguments"  // streaming args; content may be partially present
  | "arguments-ready"      // argsComplete=true, execution not started
  | "executing";           // markExecutionStarted happened

export function resolveWriteStage(argsComplete: boolean, executionStarted: boolean): WriteStage {
  if (executionStarted) return "executing";
  return argsComplete ? "arguments-ready" : "receiving-arguments";
}

export const WRITE_PREVIEW_MAX_ROWS = 12;

export function stageLabel(stage: WriteStage): string {
  switch (stage) {
    case "receiving-arguments":
      return "Receiving content · preview, not yet committed";
    case "arguments-ready":
      return "Content ready · preview, not yet committed";
    case "executing":
      return "Writing file…";
  }
}

function tailLogicalLines(normalized: string, maxLines: number): { totalLines: number; startIndex: number; lines: string[] } {
  if (!normalized) return { totalLines: 0, startIndex: 0, lines: [] };
  let totalLines = 1;
  for (let pos = normalized.indexOf("\n"); pos >= 0; pos = normalized.indexOf("\n", pos + 1)) totalLines += 1;
  const keep = Math.min(totalLines, Math.max(0, maxLines));
  const startIndex = totalLines - keep;
  if (keep === 0) return { totalLines, startIndex, lines: [] };
  let cut = normalized.length;
  for (let count = 0; count < keep; count++) {
    const nl = normalized.lastIndexOf("\n", cut - 1);
    if (nl < 0) { cut = -1; break; }
    cut = nl;
  }
  const slice = cut < 0 ? normalized : normalized.slice(cut + 1);
  return { totalLines, startIndex, lines: slice.split("\n").map((line) => (line.endsWith("\r") ? line.slice(0, -1) : line)) };
}
export function safePrefix(text: string): string {
  if (!text) return "";
  const last = text.charCodeAt(text.length - 1);
  if (last >= 0xd800 && last <= 0xdbff) return text.slice(0, -1);
  return text;
}

/**
 * Live preview: stage line + PHYSICAL-ROW tail budget (terminal screen rows,
 * not logical lines). Lines wrap FIRST (gutter + line-number column deducted
 * from body width), then the newest physical rows are kept — an early long
 * logical line cannot freeze the tail and the newest character stays visible.
 */
export function renderWritePreview(
  contentPrefix: string,
  options: {
    width: number;
    stage: WriteStage;
    expanded: boolean;
    theme: Palette;
    colorLevel: ColorLevel;
    layout: DiffLayoutOps;
    gutter: string;
    /** Explicit physical-row budget for the stage line, body and hint
     * (default: WRITE_PREVIEW_MAX_ROWS). A caller that renders its own header
     * above this body deducts that header before calling. */
    maxRows?: number;
    /** Selection-copy provenance: one CopyRow per emitted row. */
    copyOut?: CopyRow[];
  },
): string[] {
  const { width, stage, expanded, theme, colorLevel, gutter } = options;
  const totalBudget = Math.max(0, options.maxRows ?? WRITE_PREVIEW_MAX_ROWS);
  // A renderer must never take the host process down — degrade to ASCII layout ops when missing.
  const layout: DiffLayoutOps = options.layout ?? {
    wrap: (text: string) => [text],
    visibleWidth: (text: string) => text.replace(/\x1b\[[0-9;]*m/g, "").length,
  };
  // Full deduction: gutter + line-number column + one separator space.
  const gutterWidth = Math.max(0, layout.visibleWidth(gutter));
  // The stage line is inside the same budget; 0 leaves the stage line only.
  const bodyBudget = Math.max(0, totalBudget - 1);
  const maxNumber = Number.MAX_SAFE_INTEGER.toString().length;
  // Number width from the ACTUAL last line number, not the total — they differ once truncation starts.
  const raw = safePrefix(contentPrefix);
  const normalized = raw ? (raw.endsWith("\n") ? raw.slice(0, -1) : raw) : "";
  const { totalLines, startIndex, lines: tailLines } = totalBudget > 0 && normalized
    ? tailLogicalLines(normalized, bodyBudget * 4)
    : { totalLines: 0, startIndex: 0, lines: [] };
  const numberWidth = Math.min(maxNumber, Math.max(1, String(totalLines).length));
  const bodyWidth = Math.max(1, width - gutterWidth - numberWidth - 1);

  const dim = colorLevel.kind === "none" ? "" : "\x1b[2m";
  const dimOff = colorLevel.kind === "none" ? "" : "\x1b[22m";
  const stageText = !normalized && stage === "receiving-arguments" ? "Receiving arguments…" : stageLabel(stage);
  const stageRow = `${dim}${gutter}${stageText}${dimOff}`;
  const copy = options.copyOut;
  const copyStart = copy?.length ?? 0;
  const prefixWidth = gutterWidth + numberWidth + 1;

  if (!totalLines) {
    copy?.push({ spans: [{ colStart: 0, colEnd: width, kind: "decoration" }], breakBefore: "hard" });
    return [stageRow];
  }

  // Walk BACKWARDS wrapping until the budget is filled. One physical row per
  // logical line is only a lower bound; a single long line can consume the whole budget.
  const wrapOne = (text: string): string[] => {
    const wrapped = layout.wrap(text, bodyWidth);
    return wrapped.length ? wrapped : [""];
  };

  interface RenderedLogical { number: number; segments: string[] }
  const rendered: RenderedLogical[] = [];
  let used = 0;
  for (let i = tailLines.length - 1; i >= 0 && used < bodyBudget; i--) {
    const segments = wrapOne(tailLines[i]!);
    rendered.unshift({ number: startIndex + i + 1, segments });
    used += segments.length;
  }
  const truncated = startIndex > 0 || totalLines > bodyBudget;

  // Keep only the LAST bodyBudget physical rows — the newest content (open tail line, latest chars) is always included.
  const rows: string[] = [];
  const copyRows: CopyRow[] = [];
  const pad = " ".repeat(numberWidth);
  for (const logical of rendered) {
    const number = String(logical.number).padStart(numberWidth);
    logical.segments.forEach((segment, i) => {
      const prefix = i === 0 ? `${gutter}${number} ` : `${gutter}${pad} `;
      rows.push(`${theme.fg("toolTitle", prefix)}${theme.fg("toolOutput", segment)}`);
      copyRows.push({
        spans: [
          { colStart: 0, colEnd: prefixWidth, kind: "decoration" },
          { colStart: prefixWidth, colEnd: prefixWidth + layout.visibleWidth(segment), kind: "content", text: segment },
        ],
        breakBefore: i === 0 ? "hard" : "soft",
      });
    });
  }
  const visibleRows = expanded ? rows : rows.slice(-bodyBudget);
  // Only the window's first row lost its predecessor; soft joins among kept rows stay valid.
  const visibleCopy = expanded
    ? copyRows
    : copyRows.slice(-bodyBudget).map((row, index) => (index === 0 ? { ...row, breakBefore: "hard" as const } : row));

  const out: string[] = [stageRow, ...visibleRows];
  copy?.push({ spans: [{ colStart: 0, colEnd: width, kind: "decoration" }], breakBefore: "hard" });
  copy?.push(...visibleCopy);
  if (truncated && !expanded) {
    const firstShown = rendered.length ? rendered[0]!.number : 1;
    const hiddenLogical = firstShown - 1;
    if (hiddenLogical > 0) {
      // The hint consumes body budget: drop the OLDEST rendered row to keep the newest content within the total bound.
      if (out.length >= totalBudget) {
        out.splice(1, 1);
        copy?.splice(copyStart + 1, 1);
        // The drop may expose a soft continuation as the new window head.
        const head = copy?.[copyStart + 1];
        if (copy && head) copy[copyStart + 1] = { ...head, breakBefore: "hard" };
      }
      const hint = `${dim}${gutter}… earlier output (${hiddenLogical} logical line${hiddenLogical === 1 ? "" : "s"}, physical rows elided)${dimOff}`;
      out.push(hint);
      copy?.push({
        spans: [{ colStart: 0, colEnd: width, kind: "semantic", text: hint.replace(/\x1b\[[0-9;]*m/g, "") }],
        breakBefore: "gap",
      });
    }
  }
  return out;
}
