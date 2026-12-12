import { tmpdir } from "node:os";
import { delimiter, join } from "node:path";
import { Type, type Static } from "typebox";
import {
	createBashToolDefinition,
	createPowerShellToolDefinition,
	getAgentDir,
	getPowerShellConfig,
	getShellConfig,
	SettingsManager,
	SHELL_COMMAND_ENV_VAR,
	type ExtensionAPI,
	type ExtensionContext,
	type ToolDefinition,
} from "@earendil-works/pi-coding-agent";
import { readToolSummaryConfig, TOOL_SUMMARY_DESCRIPTION } from "../configuration/tool-summary.ts";
import { getPiShellSettings, wrapPowerShellCommand } from "./runtime-shell.ts";
import { renderTerminalOutput } from "./exec/output.ts";
import type { ExecSessionManager, UnifiedExecResult } from "./exec/session-manager.ts";

export type EnhancedShellKind = "bash" | "powershell";

const MAX_TIMEOUT_MS = 2_147_483_647;
const DEFAULT_TTY_IDLE_MS = 2_000;
const DEFAULT_TTY_MAX_MS = 10_000;
const DEFAULT_STDIN_WAIT_MS = 2_000;

const SHARED_SHELL_PROPERTIES = {
	command: Type.Optional(Type.String({ description: "Shell command to execute (required unless session_id is set)" })),
	timeout: Type.Optional(
		Type.Number({
			description:
				"Wait budget in seconds. When exceeded, yields control with session_id while keeping the process running in the background",
		}),
	),
	tty: Type.Optional(Type.Boolean({ description: "Allocate a PTY and keep stdin open for interactive programs or Ctrl+C" })),
	session_id: Type.Optional(Type.Number({ description: "Existing background session ID to observe, send stdin to, or terminate" })),
	stdin: Type.Optional(Type.String({ description: "Input to send to a tty=true session (omit or empty to poll new output)" })),
	kill: Type.Optional(Type.Boolean({ description: "Terminate the background session and return its final output and exit status" })),
};

const SHELL_PARAMETERS = Type.Object(SHARED_SHELL_PROPERTIES);
const SHELL_PARAMETERS_WITH_SUMMARY = Type.Object({
	command: SHARED_SHELL_PROPERTIES.command,
	toolSummary: Type.String({ description: TOOL_SUMMARY_DESCRIPTION }),
	timeout: SHARED_SHELL_PROPERTIES.timeout,
	tty: SHARED_SHELL_PROPERTIES.tty,
	session_id: SHARED_SHELL_PROPERTIES.session_id,
	stdin: SHARED_SHELL_PROPERTIES.stdin,
	kill: SHARED_SHELL_PROPERTIES.kill,
});

export type EnhancedShellParams = Static<typeof SHELL_PARAMETERS> & { toolSummary?: string };

export const ENHANCED_SHELL_OUTPUT_SCHEMA = Type.Object({
	output: Type.String({ description: "Combined stdout and stderr, possibly truncated" }),
	truncated: Type.Boolean(),
	full_output_path: Type.Optional(Type.String({ description: "Full output, when truncated" })),
	full_output_error: Type.Optional(Type.String({ description: "Why the full output could not be saved, when truncated and saving failed" })),
	exit_code: Type.Optional(Type.Number({ description: "Exit code once the process exits" })),
	wall_time_seconds: Type.Number(),
	running: Type.Optional(Type.Boolean({ description: "True while the process continues running in the background" })),
	session_id: Type.Optional(Type.Number({ description: "Background session ID when still running or interacting" })),
	terminated: Type.Optional(Type.Boolean({ description: "True when terminated via kill: true" })),
});

export interface EnhancedShellToolOptions {
	toolSummaryEnabled?: boolean | undefined;
	hasBridgeBinary?: (() => boolean) | undefined;
	getSettings?: (() => { shellPath?: string | undefined; shellCommandPrefix?: string | undefined }) | undefined;
}

function resolveShellEnv(ctx?: ExtensionContext): NodeJS.ProcessEnv {
	const binDir = join(getAgentDir(), "bin");
	const pathKey = Object.keys(process.env).find((key) => key.toLowerCase() === "path") ?? "PATH";
	const currentPath = process.env[pathKey] ?? "";
	const hasBinDir = currentPath.split(delimiter).filter(Boolean).includes(binDir);
	const env: NodeJS.ProcessEnv = {
		...process.env,
		[pathKey]: hasBinDir ? currentPath : [binDir, currentPath].filter(Boolean).join(delimiter),
		PI_SESSION_ID: undefined,
		PI_SESSION_FILE: undefined,
		PI_PROVIDER: undefined,
		PI_MODEL: undefined,
		PI_REASONING_LEVEL: undefined,
	};
	if (ctx?.sessionManager) {
		env["PI_SESSION_ID"] = ctx.sessionManager.getSessionId();
		const sessionFile = ctx.sessionManager.getSessionFile();
		if (sessionFile) env["PI_SESSION_FILE"] = sessionFile;
	}
	if (ctx?.model) {
		env["PI_PROVIDER"] = ctx.model.provider;
		env["PI_MODEL"] = ctx.model.id;
	}
	const thinking = (ctx as { thinkingLevel?: string } | undefined)?.thinkingLevel;
	if (thinking) env["PI_REASONING_LEVEL"] = thinking;
	return env;
}

function validateShellParams(raw: unknown): EnhancedShellParams {
	if (!raw || typeof raw !== "object" || Array.isArray(raw)) throw new Error("Shell tool requires an object parameter");
	const p = raw as Record<string, unknown>;
	const command = typeof p["command"] === "string" ? p["command"] : undefined;
	const session_id = typeof p["session_id"] === "number" ? p["session_id"] : undefined;
	const timeout = typeof p["timeout"] === "number" ? p["timeout"] : undefined;
	const tty = typeof p["tty"] === "boolean" ? p["tty"] : undefined;
	const stdin = typeof p["stdin"] === "string" ? p["stdin"] : undefined;
	const kill = typeof p["kill"] === "boolean" ? p["kill"] : undefined;
	const toolSummary = typeof p["toolSummary"] === "string" ? p["toolSummary"] : undefined;

	if ((command !== undefined) === (session_id !== undefined)) {
		throw new Error("Specify either 'command' or 'session_id' (exactly one is required)");
	}
	if (timeout !== undefined && (!Number.isFinite(timeout) || timeout <= 0 || timeout * 1000 > MAX_TIMEOUT_MS)) {
		throw new Error(`Invalid timeout: must be a finite positive number up to ${MAX_TIMEOUT_MS / 1000} seconds`);
	}
	if (command !== undefined) {
		if (stdin !== undefined || kill !== undefined) throw new Error("'stdin' and 'kill' require 'session_id'");
	} else {
		if (!Number.isInteger(session_id) || session_id! <= 0) throw new Error("'session_id' must be a positive integer");
		if (tty !== undefined) throw new Error("'tty' is only valid when starting a new 'command'");
		if (kill === true && stdin !== undefined && stdin.length > 0) throw new Error("'kill' and non-empty 'stdin' cannot be combined");
	}
	return {
		...(command !== undefined ? { command } : {}),
		...(timeout !== undefined ? { timeout } : {}),
		...(tty !== undefined ? { tty } : {}),
		...(session_id !== undefined ? { session_id } : {}),
		...(stdin !== undefined ? { stdin } : {}),
		...(kill !== undefined ? { kill } : {}),
		...(toolSummary !== undefined ? { toolSummary } : {}),
	};
}

function formatEnhancedShellResult(kind: EnhancedShellKind, result: UnifiedExecResult, partial: boolean) {
	const output = renderTerminalOutput(result.output);
	const running = result.exit_code === undefined && result.session_id !== undefined;
	const truncated = Boolean(result.truncated || result.outputOmitted);
	const wallTimeSeconds = Math.round(result.wall_time_seconds * 10) / 10;
	const notes: string[] = [];
	if (result.outputOmitted) notes.push(`[${result.outputOmitted}]`);
	if (result.fullOutputPath) {
		const suffix = result.fullOutputComplete === false ? " (incomplete)" : "";
		notes.push(`[Full output: ${result.fullOutputPath}${suffix}]`);
	} else if (result.fullOutputError) {
		notes.push(`[${result.fullOutputError}]`);
	}
	if (running && !partial) {
		notes.push(
			`[Command still running in background (session_id: ${result.session_id}, elapsed ${wallTimeSeconds}s). ` +
				`Call ${kind}({ session_id: ${result.session_id} }) to observe output, ` +
				`${kind}({ session_id: ${result.session_id}, stdin: "..." }) to send input (tty only), ` +
				`or ${kind}({ session_id: ${result.session_id}, kill: true }) to terminate.]`,
		);
	} else if (result.terminated) {
		notes.push(`[Session terminated (exit code ${result.exit_code ?? 137})]`);
	} else if (!partial && result.exit_code !== undefined && result.exit_code !== 0) {
		notes.push(`Command exited with code ${result.exit_code}`);
	}

	const body = output || (partial || running ? "" : "(no output)");
	const text = notes.length > 0 ? (body ? `${body}\n\n${notes.join("\n")}` : notes.join("\n")) : body;
	const details = {
		...(result.fullOutputPath ? { fullOutputPath: result.fullOutputPath } : {}),
		...(result.fullOutputBytes !== undefined ? { fullOutputBytes: result.fullOutputBytes } : {}),
		...(result.fullOutputComplete !== undefined ? { fullOutputComplete: result.fullOutputComplete } : {}),
		...(result.fullOutputAppendOnly !== undefined ? { fullOutputAppendOnly: result.fullOutputAppendOnly } : {}),
		...(result.fullOutputError ? { fullOutputError: result.fullOutputError } : {}),
		...(result.session_id !== undefined ? { session_id: result.session_id } : {}),
		...(result.exit_code !== undefined ? { exit_code: result.exit_code } : {}),
		...(running ? { running: true } : {}),
		...(result.terminated ? { terminated: true } : {}),
		wall_time_seconds: wallTimeSeconds,
	};
	const structuredContent = {
		output,
		truncated,
		...(result.fullOutputPath ? { full_output_path: result.fullOutputPath } : {}),
		...(result.fullOutputError ? { full_output_error: result.fullOutputError } : {}),
		...(result.exit_code !== undefined ? { exit_code: result.exit_code } : {}),
		wall_time_seconds: wallTimeSeconds,
		...(running ? { running: true } : {}),
		...(result.session_id !== undefined ? { session_id: result.session_id } : {}),
		...(result.terminated ? { terminated: true } : {}),
	};
	const isError = !partial && !running && !result.terminated && result.exit_code !== undefined && result.exit_code !== 0;
	return { content: [{ type: "text" as const, text }], details, structuredContent, ...(isError ? { isError: true } : {}) };
}

function createNativeShellTool(kind: EnhancedShellKind, cwd: string, shellPath?: string, commandPrefix?: string): ToolDefinition {
	if (kind === "powershell") return createPowerShellToolDefinition(cwd) as unknown as ToolDefinition;
	return createBashToolDefinition(cwd, {
		...(shellPath ? { shellPath } : {}),
		...(commandPrefix ? { commandPrefix } : {}),
	}) as unknown as ToolDefinition;
}

export function createEnhancedShellTool(
	kind: EnhancedShellKind,
	cwd: string,
	sessions: ExecSessionManager,
	options: EnhancedShellToolOptions = {},
): Parameters<ExtensionAPI["registerTool"]>[0] {
	const withSummary = kind === "bash" && (options.toolSummaryEnabled ?? readToolSummaryConfig().enabled);
	const shellLabel = kind === "powershell" ? "PowerShell" : "bash";
	const baseSample = createNativeShellTool(kind, cwd);
	return {
		name: kind,
		label: kind,
		description:
			`Execute a ${shellLabel} command in the current working directory. ` +
			"With no timeout and tty=false, waits until completion. " +
			"Pass tty=true for interactive programs (PTY with open stdin), or timeout (seconds) to yield control with a session_id " +
			"while keeping the process running in the background. " +
			"Reuse session_id to observe output, write stdin (tty only), or stop with kill=true.",
		...(baseSample.promptSnippet ? { promptSnippet: baseSample.promptSnippet } : {}),
		...(baseSample.promptGuidelines ? { promptGuidelines: baseSample.promptGuidelines } : {}),
		parameters: withSummary ? SHELL_PARAMETERS_WITH_SUMMARY : SHELL_PARAMETERS,
		outputSchema: ENHANCED_SHELL_OUTPUT_SCHEMA,
		constrainedSampling: { type: "json_schema", strict: "prefer" },
		...(withSummary
			? {
					prepareArguments: (args: unknown) =>
						args && typeof args === "object" && !Array.isArray(args) && (args as Record<string, unknown>)["toolSummary"] == null
							? { ...(args as Record<string, unknown>), toolSummary: "" }
							: args,
				}
			: {}),
		async execute(toolCallId, rawParams, signal, onUpdate, ctx) {
			const params = validateShellParams(rawParams);
			const effectiveCwd = ctx?.cwd || cwd;
			const rawSettings = kind === "bash" && options.getSettings ? options.getSettings() : undefined;
			const settings = kind === "bash"
				? rawSettings
					? {
							shellPath: rawSettings.shellPath
								? SettingsManager.inMemory({ shellPath: rawSettings.shellPath }).getShellPath()
								: undefined,
							commandPrefix: rawSettings.shellCommandPrefix,
						}
					: typeof ctx?.isProjectTrusted === "function"
						? getPiShellSettings(ctx)
						: { shellPath: undefined, commandPrefix: undefined }
				: { shellPath: undefined, commandPrefix: undefined };

			// Fast path: plain non-interactive command without timeout stays on Pi's native shell tool.
			if (params.command !== undefined && params.tty !== true && params.timeout === undefined) {
				const native = createNativeShellTool(kind, effectiveCwd, settings.shellPath, settings.commandPrefix);
				const nativeArgs = withSummary ? { command: params.command, toolSummary: params.toolSummary ?? "" } : { command: params.command };
				return native.execute(toolCallId, nativeArgs, signal, onUpdate, ctx);
			}

			if (signal?.aborted) throw new Error("Command aborted");

			if (options.hasBridgeBinary && !options.hasBridgeBinary()) {
				throw new Error(
					`Interactive/background ${kind} requires metis_exec_bridge, which is unavailable on this platform. ` +
						`Omit tty, timeout, and session_id to run standard ${kind}.`,
				);
			}

			const emitPartial = onUpdate
				? (partial: UnifiedExecResult) => onUpdate(formatEnhancedShellResult(kind, partial, true))
				: undefined;

			if (params.session_id !== undefined) {
				if (params.kill === true) {
					const killed = await sessions.kill({ session_id: params.session_id }, signal);
					return formatEnhancedShellResult(kind, killed, false);
				}
				const chars = params.stdin ?? "";
				const yieldMs = params.timeout !== undefined
					? Math.round(params.timeout * 1000)
					: chars.length > 0 ? DEFAULT_STDIN_WAIT_MS : undefined;
				const polled = await sessions.write(
					{
						session_id: params.session_id,
						chars,
						...(yieldMs !== undefined
							? { yield_time_ms: yieldMs, exact_wait: true }
							: { idle_time_ms: DEFAULT_STDIN_WAIT_MS, yield_time_ms: DEFAULT_TTY_MAX_MS, exact_wait: true }),
					},
					signal,
					emitPartial,
				);
				return formatEnhancedShellResult(kind, polled, false);
			}

			const isTty = params.tty === true;
			const prefixed = kind === "bash" && settings.commandPrefix ? `${settings.commandPrefix}\n${params.command!}` : params.command!;
			const env = resolveShellEnv(ctx);
			let shell: string;
			let cmd: string;
			if (kind === "powershell") {
				shell = getPowerShellConfig().shell;
				cmd = wrapPowerShellCommand(shell, prefixed, isTty);
			} else {
				const shellConfig = getShellConfig(settings.shellPath);
				shell = shellConfig.shell;
				if (shellConfig.commandTransport === "env" && shellConfig.args.length >= 2) {
					env[SHELL_COMMAND_ENV_VAR] = prefixed;
					cmd = shellConfig.args[shellConfig.args.length - 1]!;
				} else {
					cmd = prefixed;
				}
			}
			const sessionDir = ctx?.sessionManager?.getSessionDir?.();
			const archiveDirectory = ctx && sessionDir
				? join(sessionDir, `${ctx.sessionManager.getSessionId()}-blobs`)
				: tmpdir();
			const maxMs = params.timeout !== undefined ? Math.round(params.timeout * 1000) : DEFAULT_TTY_MAX_MS;
			const idleMs = isTty ? Math.min(DEFAULT_TTY_IDLE_MS, maxMs) : maxMs;
			const result = await sessions.exec(
				{
					cmd,
					shell,
					defaultShell: shell,
					env,
					tty: isTty,
					login: false,
					yield_time_ms: maxMs,
					idle_time_ms: idleMs,
					max_yield_time_ms: maxMs,
					exact_wait: true,
					archiveDirectory,
				},
				effectiveCwd,
				signal,
				emitPartial,
			);
			return formatEnhancedShellResult(kind, result, false);
		},
		...(baseSample.renderCall
			? {
					renderCall: ((args, theme, ctx) => {
						const rec = args && typeof args === "object" && !Array.isArray(args) ? (args as Record<string, unknown>) : undefined;
						if (rec && !rec["command"] && typeof rec["session_id"] === "number") {
							const op = rec["kill"] === true ? "kill" : typeof rec["stdin"] === "string" && rec["stdin"].length > 0 ? "input" : "poll";
							return baseSample.renderCall!({ ...rec, command: `#${rec["session_id"]} (${op})` } as never, theme, ctx);
						}
						return baseSample.renderCall!(args as never, theme, ctx);
					}) as NonNullable<ToolDefinition["renderCall"]>,
				}
			: {}),
		...(baseSample.renderResult ? { renderResult: baseSample.renderResult } : {}),
	};
}
