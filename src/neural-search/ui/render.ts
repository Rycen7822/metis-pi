import type { Theme, ToolRenderResultOptions } from "@earendil-works/pi-coding-agent";
import type { Component } from "@earendil-works/pi-tui";
import { loadHostPackageSync, loadSharedModuleSync } from "../../lazy-extension.ts";
import { safeText } from "../../presentation/terminal-text.ts";

type PiTuiSlice = Pick<typeof import("@earendil-works/pi-tui"), "truncateToWidth" | "visibleWidth">;
type ToolLayoutSlice = Pick<typeof import("../../presentation/components/tool-layout.ts"), "toolGutter" | "toolResultBody">;
let cachedPiTui: PiTuiSlice | undefined;
let cachedToolLayout: ToolLayoutSlice | undefined;
const loadPiTui = () =>
  (cachedPiTui ??= loadHostPackageSync<typeof import("@earendil-works/pi-tui")>(
    import.meta.url,
    "@earendil-works/pi-tui",
    typeof require === "function" ? require : undefined,
  ));
const loadToolLayout = () =>
  (cachedToolLayout ??= loadSharedModuleSync<ToolLayoutSlice>(
    "metis-pi.tool-layout.v1",
    import.meta.url,
    "../../presentation/components/tool-layout.ts",
    typeof require === "function" ? require : undefined,
  ));

export class CollapsedText implements Component {
  constructor(private readonly preview: string, private readonly suffix = "", private readonly marker = "...") {}
  render(width: number): string[] {
    const { truncateToWidth, visibleWidth } = loadPiTui();
    const available = Math.max(1, width);
    if (!this.suffix) return [truncateToWidth(this.preview, available, this.marker)];
    const suffixWidth = visibleWidth(this.suffix);
    if (suffixWidth >= available) return [truncateToWidth(this.suffix, available, "")];
    const head = truncateToWidth(this.preview, Math.max(0, available - suffixWidth - 1), this.marker);
    return [truncateToWidth(`${head} ${this.suffix}`, available, "")];
  }
  invalidate(): void {}
}

export function renderTextResult(
  result: { content?: { type: string; text?: string }[] },
  options: ToolRenderResultOptions,
  theme: Theme,
  context: { isError: boolean },
): Component {
  const { toolGutter, toolResultBody } = loadToolLayout();
  const output = safeText(result.content?.filter(item => item.type === "text").map(item => item.text ?? "").join("\n") ?? "");
  if (!output.trim()) return toolResultBody(theme.fg("muted", "No output"), theme);
  const color = context.isError ? "error" : "toolOutput";
  if (options.expanded) return toolResultBody(theme.fg(color, output), theme);
  const lines = output.split("\n");
  const preview = new CollapsedText(theme.fg(color, lines[0]!),
    lines.length > 1 ? theme.fg("muted", `... (${lines.length - 1} more lines)`) : "", theme.fg("muted", "..."));
  return toolGutter(preview, theme);
}
