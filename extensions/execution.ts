import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import type { ExecSessionManager } from "../src/execution/exec/session-manager.ts";
import type { EnhancedShellKind } from "../src/execution/shell-tool.ts";
import { lazyModule } from "../src/lazy-extension.ts";

type ExecutionConfigModule = typeof import("../src/execution/config.ts");
type ToolSummaryConfigModule = typeof import("../src/configuration/tool-summary.ts");
type ExecutionModules = {
	readExecutionConfig: ExecutionConfigModule["readExecutionConfig"];
	executionConfigStamp: ExecutionConfigModule["executionConfigStamp"];
	readToolSummaryConfig: ToolSummaryConfigModule["readToolSummaryConfig"];
	createExecSessionManager: (typeof import("../src/execution/exec/session-manager.ts"))["createExecSessionManager"];
	getBundledToolBinaryPath: (typeof import("../src/execution/native/binary.ts"))["getBundledToolBinaryPath"];
	createEnhancedShellTool: (typeof import("../src/execution/shell-tool.ts"))["createEnhancedShellTool"];
	createAutoReasoning: (typeof import("../src/execution/auto-reasoning.ts"))["createAutoReasoning"];
	METIS_EVENTS: (typeof import("../src/collaboration.ts"))["METIS_EVENTS"];
	isExecutionStatusRequest: (typeof import("../src/collaboration.ts"))["isExecutionStatusRequest"];
	OWNED_EXECUTION_ENTRY: string;
};

const ENHANCED_SHELLS: readonly EnhancedShellKind[] = process.platform === "win32" ? ["bash", "powershell"] : ["bash"];
const loadExecutionConfig = lazyModule(() => import("../src/execution/config.ts"));
const loadExecutionModules = lazyModule<ExecutionModules>(() =>
	Promise.all([
		loadExecutionConfig(),
		import("../src/execution/exec/session-manager.ts"),
		import("../src/execution/native/binary.ts"),
		import("../src/execution/shell-tool.ts"),
		import("../src/execution/auto-reasoning.ts"),
		import("../src/collaboration.ts"),
		import("../src/configuration/tool-summary.ts"),
		import("../src/presentation/tool-source.mjs"),
	]).then(([config, manager, binary, shellTool, autoReasoning, collaboration, toolSummary, toolSource]) => ({
		readExecutionConfig: config.readExecutionConfig,
		executionConfigStamp: config.executionConfigStamp,
		readToolSummaryConfig: toolSummary.readToolSummaryConfig,
		createExecSessionManager: manager.createExecSessionManager,
		getBundledToolBinaryPath: binary.getBundledToolBinaryPath,
		createEnhancedShellTool: shellTool.createEnhancedShellTool,
		createAutoReasoning: autoReasoning.createAutoReasoning,
		METIS_EVENTS: collaboration.METIS_EVENTS,
		isExecutionStatusRequest: collaboration.isExecutionStatusRequest,
		OWNED_EXECUTION_ENTRY: toolSource.OWNED_EXECUTION_ENTRY,
	})),
);

interface ExecutionState {
	sessions: ExecSessionManager;
	reasoning: ReturnType<ExecutionModules["createAutoReasoning"]>;
	offBusy: (() => void) | undefined;
	refresh: (event: unknown, ctx: ExtensionContext, forceCore?: boolean) => void;
}

export default function execution(pi: ExtensionAPI): void {
	let state: ExecutionState | undefined;
	let active = false;
	let generation = 0;

	const createState = (mods: ExecutionModules): ExecutionState => {
		let config = mods.readExecutionConfig();
		const bridgePath = () => mods.getBundledToolBinaryPath("metis_exec_bridge", {}, config.tools.customRustBinariesDir);
		const sessions = mods.createExecSessionManager({ bridgeBinaryPath: bridgePath });
		const ownedShells = new Set<EnhancedShellKind>();
		let toolSummaryEnabled = mods.readToolSummaryConfig().enabled;
		const getSettings = typeof pi.getSettings === "function" ? () => pi.getSettings() : undefined;
		const registerShells = (cwd: string) => {
			const allTools = pi.getAllTools();
			for (const kind of ENHANCED_SHELLS) {
				const existing = allTools.find((tool) => tool.name === kind);
				const isBuiltin = existing?.sourceInfo?.source === "builtin" && existing.sourceInfo.path === `builtin:${kind}`;
				const isOwn = ownedShells.has(kind) && existing?.sourceInfo?.path === mods.OWNED_EXECUTION_ENTRY;
				if (!isBuiltin && !isOwn) {
					ownedShells.delete(kind);
					continue;
				}
				pi.registerTool(
					mods.createEnhancedShellTool(kind, cwd, sessions, {
						toolSummaryEnabled,
						hasBridgeBinary: () => Boolean(bridgePath()),
						getSettings,
					}),
				);
				ownedShells.add(kind);
			}
		};

		const reasoning = mods.createAutoReasoning(pi, () => config.tools.autoReasoning);
		pi.registerTool(reasoning.tool);

		const offBusy = pi.events?.on(mods.METIS_EVENTS.executionStatus, (request) => {
			if (!mods.isExecutionStatusRequest(request)) return;
			const running = sessions.listSessions(0).filter((session) => session.running);
			request.busy ||= running.length > 0;
			if (Array.isArray(request.sessions)) {
				for (const session of running) {
					request.sessions.push({ id: session.id, command: session.command, startedAt: session.startedAt });
				}
			}
		});

		let lastConfigStamp = mods.executionConfigStamp();
		let lastReasoningExposure: "deferred" | "hidden" | undefined;
		const refresh = (_event: unknown, ctx: ExtensionContext, forceCore = false) => {
			const nextStamp = mods.executionConfigStamp();
			if (forceCore || nextStamp !== lastConfigStamp) {
				const nextConfig = mods.readExecutionConfig();
				const nextToolSummary = mods.readToolSummaryConfig().enabled;
				const changed = JSON.stringify(nextConfig) !== JSON.stringify(config) || nextToolSummary !== toolSummaryEnabled;
				config = nextConfig;
				toolSummaryEnabled = nextToolSummary;
				lastConfigStamp = nextStamp;
				if (changed || forceCore) registerShells(ctx.cwd);
			}
			const nextExposure = config.tools.autoReasoning && ctx.model?.reasoning ? "deferred" : "hidden";
			if (forceCore || nextExposure !== lastReasoningExposure) {
				lastReasoningExposure = nextExposure;
				pi.registerTool({ ...reasoning.tool, exposure: nextExposure });
			}
		};
		return { sessions, reasoning, offBusy, refresh };
	};

	pi.on("session_start", async (event, ctx) => {
		active = true;
		const epoch = ++generation;
		if (!state) {
			const mods = await loadExecutionModules();
			if (!active || epoch !== generation) return;
			state ??= createState(mods);
		}
		state.refresh(event, ctx, true);
	});
	pi.on("model_select", (event, ctx) => state?.refresh(event, ctx));
	pi.on("session_tree", (event, ctx) => state?.refresh(event, ctx));
	pi.on("before_agent_start", (event, ctx) => {
		if (!state) return;
		state.refresh(event, ctx);
		state.reasoning.begin(ctx);
	});
	pi.on("agent_end", (_event, ctx) => state?.reasoning.settle(ctx));
	pi.on("session_shutdown", async (_event, ctx) => {
		active = false;
		generation++;
		const current = state;
		state = undefined;
		if (!current) return;
		current.reasoning.settle(ctx);
		current.offBusy?.();
		await current.sessions.shutdown();
	});
	pi.registerCommand("execution", {
		description: "Configure metis execution tools",
		async handler(args, ctx) {
			if (args.trim()) {
				ctx.ui.notify("Execution settings are global only. Use /execution without project arguments.", "warning");
				return;
			}
			if (!ctx.hasUI) {
				ctx.ui.notify("Edit [execution] in metis-pi.toml to configure execution tools", "info");
				return;
			}
			const { readExecutionConfig, writeExecutionConfig } = await loadExecutionConfig();
			const draft = readExecutionConfig();
			const keys = Object.keys(draft.tools) as Array<keyof typeof draft.tools>;
			const selected = await ctx.ui.select("Execution settings", keys.map((key) => `tools.${key}`));
			const key = keys.find((candidate) => `tools.${candidate}` === selected);
			if (!key) return;
			const current = draft.tools[key];
			const value = typeof current === "boolean" ? await ctx.ui.select(key, ["on", "off"]) : await ctx.ui.input(key, current);
			if (value === undefined) return;
			writeExecutionConfig({ tools: { [key]: typeof current === "boolean" ? value === "on" : value } });
			state?.refresh(undefined, ctx);
			ctx.ui.notify("Execution settings saved", "info");
		},
	});
}
