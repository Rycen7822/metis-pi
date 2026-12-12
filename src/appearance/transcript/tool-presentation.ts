import type { Renderers } from "../../presentation/contracts.ts";
import { asRecord, isExplorationTool, TOOL_NAMES, type ToolName } from "../../presentation/tool-names.ts";
import type { ToolPresentation } from "../../presentation/tool-source.mjs";
import { fusionRenderers } from "./fusion-view.ts";

const ownedShellCallWrappers = new WeakSet<(...args: never[]) => unknown>();

export function isOwnedShellCall(renderCall: unknown, baseShellCall: unknown): boolean {
	return renderCall === baseShellCall || (typeof renderCall === "function" && ownedShellCallWrappers.has(renderCall as (...args: never[]) => unknown));
}

/** Ownership is established by the caller: live registration or readonly serialized source facts. */
export function selectToolPresentation(input: {
	name: string;
	kind: ToolPresentation | undefined;
	native?: { renderCall?: unknown; renderResult?: unknown };
	result(): unknown;
}, options: { renderers: Record<ToolName, Renderers>; codemode?: Renderers; lazy?: boolean }): Renderers | undefined {
	const { name, kind, native, result } = input;
	const { renderers, codemode } = options;
	if ((name === "edit" || name === "write") && kind === "fusion") {
		return fusionRenderers(renderers[name], renderers.bash, result);
	}
	if ((name === "bash" || name === "powershell") && kind === "builtin"
		&& (options.lazy || asRecord(asRecord(result()).details).running === true)) {
		const base = renderers[name];
		const renderCall: Renderers["renderCall"] = (args, theme, ctx) => {
			const isBackground = asRecord(asRecord(result()).details).running === true;
			return base.renderCall(args, theme, isBackground ? { ...ctx, isBackground: true } : ctx);
		};
		ownedShellCallWrappers.add(renderCall as (...args: never[]) => unknown);
		return { renderCall, renderResult: base.renderResult };
	}
	if ((name === "exec_command" || name === "write_stdin") && kind === undefined && !native?.renderCall && !native?.renderResult) {
		const base = renderers.bash;
		const renderCall: Renderers["renderCall"] = (args, theme, ctx) => {
			const rec = asRecord(args);
			const details = asRecord(asRecord(result()).details);
			const isBackground = details.running === true || (details.session_id !== undefined && details.exit_code === undefined);
			const mapped = name === "exec_command"
				? { ...rec, command: rec.cmd ?? rec.command }
				: { session_id: rec.session_id, ...(typeof rec.chars === "string" ? { stdin: rec.chars } : {}) };
			return base.renderCall(mapped, theme, isBackground ? { ...ctx, isBackground: true } : ctx);
		};
		ownedShellCallWrappers.add(renderCall as (...args: never[]) => unknown);
		return { renderCall, renderResult: base.renderResult };
	}
	if (name === "codemode" && kind === "builtin" && codemode) {
		return {
			renderCall: (args, theme, ctx) => codemode.renderCall(args, theme, { ...ctx, hasResult: result() !== undefined }),
			renderResult: (value, opts, theme, ctx) => {
				// Pi passes only content/details into renderResult, even for saved tool messages.
				const { nestedCalls, toolCallId } = asRecord(result());
				return codemode.renderResult({ ...asRecord(value), nestedCalls, toolCallId }, opts, theme, ctx);
			},
		};
	}
	const call = native?.renderCall;
	const renderResult = native?.renderResult;
	if (name === "neural_search") {
		if (kind !== "neural") return;
		const search = renderers.neural_search;
		if (typeof call !== "function" || typeof renderResult !== "function") return search;
		return {
			renderCall: (args, theme, ctx) => (isExplorationTool(name, args) ? search.renderCall(args, theme, ctx) : call(args, theme, ctx)),
			renderResult: (value, opts, theme, ctx) =>
				isExplorationTool(name, ctx.args) ? search.renderResult(value, opts, theme, ctx) : renderResult(value, opts, theme, ctx),
		};
	}
	if (TOOL_NAMES.includes(name as ToolName) && (kind === "builtin" || kind === "fff")) {
		const selected = renderers[name as ToolName];
		if ((name === "bash" || name === "powershell") && kind === "builtin") {
			ownedShellCallWrappers.add(selected.renderCall as (...args: never[]) => unknown);
		}
		return selected;
	}
}
