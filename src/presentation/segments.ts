// Shared terminal-cell layout for chrome metadata and tool rows. Segment
// helpers lay out plain text before painting; hard wrapping tracks ANSI state
// without splitting escape sequences or terminal graphemes.

import { visibleWidth as cellWidth, sliceByColumn } from "@earendil-works/pi-tui";
import { AnsiTracker, styledParts } from "../selection-copy/wrap.ts";
export { cellWidth };

export type SegmentTone = "normal" | "dim" | "accent" | "warning" | "add" | "del";
export interface Segment {
  text: string;
  tone: SegmentTone;
}

export const SEG_SEP: Segment = { text: " · ", tone: "dim" };

export function rowWidth(row: Segment[]): number {
  let w = 0;
  for (const seg of row) w += cellWidth(seg.text);
  return w;
}

/** Hard clip plain text without splitting a terminal grapheme. */
export function clipLine(line: string, width: number): string {
  if (cellWidth(line) <= width) return line;
  return sliceByColumn(line, 0, Math.max(0, width), true);
}

/** Hard-wrap one logical line without consuming spaces or splitting ANSI/graphemes.
 * Continuation indentation is display-only and leaves room for a wide character. */
export function wrapStyledContent(text: string, width: number, continuationIndent = 0): string[] {
  const usable = Math.max(1, Math.floor(width));
  const indent = " ".repeat(Math.max(0, Math.min(continuationIndent, usable - 2)));
  const lines: string[] = [];
  const tracker = new AnsiTracker();
  let line = "";
  let cells = 0;
  for (const part of styledParts(text)) {
    if (part.ansi !== undefined) {
      line += part.ansi;
      tracker.process(part.ansi);
      continue;
    }
    const grapheme = part.grapheme!;
    const graphemeWidth = cellWidth(grapheme);
    if (cells > 0 && cells + graphemeWidth > usable) {
      lines.push(line + tracker.getLineEndReset());
      line = indent + tracker.getActiveCodes();
      cells = indent.length;
    }
    line += grapheme;
    cells += graphemeWidth;
  }
  lines.push(line);
  return lines;
}

/** Cell-level truncation on plain text (paint afterwards). */
export function truncateSegments(row: Segment[], width: number): Segment[] {
  if (rowWidth(row) <= width) return row;
  const out: Segment[] = [];
  let used = 0;
  for (const seg of row) {
    const sw = cellWidth(seg.text);
    if (used + sw <= width) {
      out.push(seg);
      used += sw;
      continue;
    }
    const budget = width - used;
    if (budget >= 2) {
      const text = clipLine(seg.text, budget - 1);
      if (text) out.push({ text: `${text}…`, tone: seg.tone });
    }
    break;
  }
  return out;
}

export { formatCount, formatExactCount, formatPct, formatDuration, formatTokensCompact } from "./format.ts";
