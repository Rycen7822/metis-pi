import { createRequire } from "node:module";
import type { AgentToolResult, ToolDefinition } from "@earendil-works/pi-coding-agent";
import { loadHostPackageSync } from "../../lazy-extension.ts";

type AuxHostSdk = Pick<typeof import("@earendil-works/pi-coding-agent"), "keyHint" | "truncateToVisualLines">;
type AuxUi = typeof import("./auxiliary-tool-tui.ts") & AuxHostSdk;

let cachedAuxUi: AuxUi | undefined;

function loadAuxUiSync(): AuxUi {
	if (!cachedAuxUi) {
		const hostRequire = typeof require === "function" ? require : undefined;
		const req = hostRequire ?? createRequire(import.meta.url);
		const tui = req("./auxiliary-tool-tui.ts") as typeof import("./auxiliary-tool-tui.ts");
		const sdk = loadHostPackageSync<AuxHostSdk>(import.meta.url, "@earendil-works/pi-coding-agent", hostRequire);
		cachedAuxUi = { ...tui, keyHint: sdk.keyHint, truncateToVisualLines: sdk.truncateToVisualLines };
	}
	return cachedAuxUi;
}

interface AuxiliaryToolPresentation {
	active: string;
	complete: string;
	target?: string | undefined;
	summary?: string | undefined;
	body?: string | undefined;
	warning?: string | undefined;
}

/** Presentation only: never replace the tool's model-visible content or details. */
export function auxiliaryToolRenderers(
	failureTitle: string,
	present: (args: Record<string, unknown>, result?: AgentToolResult<unknown>) => AuxiliaryToolPresentation,
): Required<Pick<ToolDefinition, "renderCall" | "renderResult">> {
	return {
		renderCall(args, theme, context) {
			const { toolCall } = loadAuxUiSync();
			const view = present(displayRecord(args));
			const title = context.isError ? theme.fg("error", failureTitle) : context.isPartial ? view.active : view.complete;
			const target = inlineToolText(view.target);
			return toolCall(theme.fg("toolTitle", theme.bold(title)), target ? [theme.fg("accent", target)] : [], theme, context);
		},
		renderResult(result, { expanded, isPartial }, theme, context) {
			const { keyHint, truncateToVisualLines, Text, toolResultBody, renderTextWithImages } = loadAuxUiSync();
			if (isPartial) return new Text("", 0, 0);
			const view = present(displayRecord(context.args), result);
			const body = context.isError ? toolResultText(result) : view.body ?? toolResultText(result);
			const summary = context.isError ? undefined : view.summary;
			const warning = context.isError ? undefined : view.warning;
			const hint = keyHint("app.tools.expand", "to expand");
			return {
				render(width) {
					const lines: string[] = [];
					if (summary) lines.push(theme.fg("muted", summary));
					if (warning) lines.push(theme.fg("warning", warning));
					if (expanded || context.isError || (!summary && !warning)) {
						const preview = expanded ? undefined : truncateToVisualLines(body, 3, Math.max(1, width - 4), 0, context.isError ? "start" : "end");
						lines.push(theme.fg(context.isError ? "error" : "dim", preview ? preview.visualLines.join("\n") : body));
						if (preview && preview.skippedCount > 0) lines.push(theme.fg("muted", `… ${preview.skippedCount} more lines · ${hint}`));
					} else if (body && body !== summary) lines.push(theme.fg("dim", hint));
					const text = lines.filter(Boolean).join("\n");
					return renderTextWithImages(toolResultBody(text, theme), context.showImages ? result.content : [], theme).render(width);
				},
				invalidate() {},
			};
		},
	};
}

export function displayRecord(value: unknown): Record<string, unknown> {
	return value && typeof value === "object" && !Array.isArray(value) ? value as Record<string, unknown> : {};
}

export function inlineToolText(value: unknown): string | undefined {
	if (typeof value !== "string" || !value.trim()) return undefined;
	const { truncateToWidth } = loadAuxUiSync();
	return truncateToWidth(value.replace(/\s+/g, " ").trim(), 100, "…");
}

function toolResultText(result: AgentToolResult<unknown>): string {
	return result.content.filter((item) => item.type === "text").map((item) => item.text).join("\n");
}
