import { createRequire } from "node:module";
import type { ExtensionAPI, ExtensionContext, Theme } from "@earendil-works/pi-coding-agent";
import type { OverlayHandle, TUI } from "@earendil-works/pi-tui";
import {
	isNativeUiMode,
	runNativeQuestionnaire,
} from "../tui-host/metis-bridges/index.ts";
import type { NativeExtensionUIContext } from "../tui-host/native-ui-context.ts";
import {
	COLLAPSE_KEY_OFF,
	formatKeySpecForDisplay,
	loadConfig,
	resolveCollapseKey,
	type AskUserQuestionConfig,
} from "./config.ts";
import {
	ASK_USER_BLOCKED_EVENT,
	ASK_USER_PROMPT_EVENT,
	type AskUserBlockedEventPayload,
	type AskUserPromptEventPayload,
} from "./events.ts";
// Static import is fine — rpc-fallback pulls only types + the i18n bridge,
// none of the ~560ms TUI render graph that QuestionnaireSession lazy-loads.
import {
	mustYieldInlineSlot,
	OVERLAY_PRESENTATION,
	type Presentation,
	INLINE_PRESENTATION,
	rowBudgetForHost,
	YIELD_TO_OVERLAY,
} from "./presentation.ts";
import { runRpcQuestionnaire } from "./rpc-fallback.ts";
import { displayLabel, t } from "./state/i18n-bridge.ts";
import { sentinelsToAppend } from "./state/row-intent.ts";
import { prepareQuestionArguments } from "./tool/normalize-params.ts";
import { buildQuestionnaireResponse, buildToolResult } from "./tool/response-envelope.ts";
import {
	MAX_OPTIONS,
	MAX_QUESTIONS,
	MIN_OPTIONS,
	type QuestionData,
	type QuestionnaireError,
	type QuestionnaireResult,
	type QuestionParams,
	QuestionParamsSchema,
} from "./tool/types.ts";
import { validateQuestionnaire } from "./tool/validate-questionnaire.ts";
import { waitForQuestionnaire } from "./tool/wait.ts";
import type { QuestionRow } from "./state/row-intent.ts";

function emitAskUserPromptEvent(pi: ExtensionAPI, params: QuestionParams): void {
	const payload: AskUserPromptEventPayload = {
		questions: params.questions.map((q) => ({
			question: q.question,
			header: q.header,
			multiSelect: q.multiSelect ?? false,
			options: q.options.map((o) => ({
				label: o.label,
				description: o.description,
				hasPreview: typeof o.preview === "string" && o.preview.length > 0,
			})),
		})),
	};
	pi.events.emit(ASK_USER_PROMPT_EVENT, payload);
}

const activeQuestionnaires = new WeakMap<ExtensionAPI, number>();
function emitAskUserBlockedEvent(pi: ExtensionAPI, active: boolean): void {
	const count = (activeQuestionnaires.get(pi) ?? 0) + (active ? 1 : -1);
	if (count > 0) {
		activeQuestionnaires.set(pi, count);
		if (!active) return;
	} else {
		activeQuestionnaires.delete(pi);
	}
	const payload: AskUserBlockedEventPayload = { active };
	pi.events.emit(ASK_USER_BLOCKED_EVENT, payload);
}

/** Non-interactive host backstop (the reconciler normally strips the tool first). */
function rejectWithoutUi() {
	return buildToolResult(ERROR_NO_UI, { answers: [], cancelled: true, error: "no_ui" });
}

/** Both hosts share one deadline and blocked lifecycle; switching mounts does not restart either. */
async function runQuestionnaireWait(
	pi: ExtensionAPI,
	typed: QuestionParams,
	signal: AbortSignal | undefined,
	open: (signal: AbortSignal | undefined) => Promise<QuestionnaireResult | undefined>,
) {
	emitAskUserBlockedEvent(pi, true);
	try {
		emitTerminalAttention();
		const result = await waitForQuestionnaire(typed, signal, open);
		// No rendered UI is not a user decline; do not open another dialog.
		if (result === undefined) {
			return buildToolResult(ERROR_NO_CUSTOM_UI, { answers: [], cancelled: true, error: "no_custom_ui" });
		}
		return buildQuestionnaireResponse(result, typed);
	} finally {
		emitAskUserBlockedEvent(pi, false);
	}
}

/** Canonical tool name — single source of truth shared with the reconcile module. */
export const ASK_USER_QUESTION_TOOL_NAME = "ask_user_question";

const ERROR_NO_UI = "Error: UI not available (running in non-interactive mode)";

const ERROR_NO_CUSTOM_UI =
	"Error: this client cannot render the questionnaire (custom UI is unavailable, e.g. RPC/ACP hosts such as Zed or Paseo). The user never saw the questions — do NOT treat this as a decline. Ask the questions as plain chat text instead, without using this tool.";

const ERROR_SESSION_LOAD_FAILED =
	"Error: the questionnaire UI failed to load — the host's installed dependencies were likely replaced or removed on disk while Pi was running (e.g. a package-manager install touched the store). The user never saw the questions — do NOT treat this as a decline. Ask the questions as plain chat text instead, and tell the user that restoring this tool requires repairing the install if needed and restarting Pi.";

const ERROR_STALE_MODULE_CACHE =
	"Error: the questionnaire UI cannot load — the host's module cache went stale after an earlier failed load (typically dependencies replaced on disk mid-session). This is unrecoverable within the current Pi process. The user never saw the questions — do NOT treat this as a decline. Ask the questions as plain chat text instead, and tell the user to restart Pi to restore this tool.";

/** Standard terminal bell — same byte rpiv-warp exports as OSC_TERMINATOR. */
export const BEL = "\x07";

/**
 * Emit one portable terminal attention signal without touching redirected output.
 * Writes to stdout rather than rpiv-warp's `/dev/tty` transport: the `isTTY` gate
 * both proves an interactive terminal owns the coming wait and keeps the byte out
 * of piped RPC transports (VS Code pendant, Zed) — a `/dev/tty` write would ring
 * even when the questionnaire renders in a remote host's own UI.
 */
function emitTerminalAttention(): void {
	try {
		if (process.stdout.isTTY) process.stdout.write(BEL);
	} catch {
		// Terminal attention is best effort; the questionnaire must still proceed.
	}
}

/** Delay before the background session-graph pre-warm; mirrors rpiv-workflow's /wf prewarm. */
export const PREWARM_DELAY_MS = 2000;

type SessionModule = typeof import("./state/questionnaire-session.ts");

type SessionRef = { current: import("./state/questionnaire-session.ts").QuestionnaireSession | null };
type OverlayHandleRef = { current: OverlayHandle | undefined };

type SessionLoad =
	| { ok: true; module: SessionModule }
	| { ok: false; error: Extract<QuestionnaireError, "session_load_failed" | "stale_module_cache">; message: string };

/**
 * Lazy-load the ~560ms QuestionnaireSession view/TUI render graph, guarding
 * the two failure shapes of issue #107. Pi's jiti loader registers a module in
 * its graph cache BEFORE evaluating the body and does not evict it when
 * evaluation throws (jiti 2.7.0), so one failed load — e.g. `pnpm install
 * --force` replacing the store entry mid-session — leaves every later import
 * of this specifier resolving to a namespace without the class. That state is
 * unrecoverable in-process (cache-busting specifiers fail jiti resolution);
 * both branches therefore return an LLM-facing envelope that names the restart
 * requirement instead of leaking a bare "not a constructor" TypeError.
 */
export async function loadQuestionnaireSession(): Promise<SessionLoad> {
	let mod: SessionModule;
	try {
		mod = await import("./state/questionnaire-session.ts");
	} catch (e) {
		const cause = e instanceof Error ? e.message : String(e);
		return { ok: false, error: "session_load_failed", message: `${ERROR_SESSION_LOAD_FAILED} (cause: ${cause})` };
	}
	if (typeof mod.QuestionnaireSession !== "function") {
		const keys = JSON.stringify(Object.keys(mod));
		return {
			ok: false,
			error: "stale_module_cache",
			message: `${ERROR_STALE_MODULE_CACHE} (resolved namespace keys: ${keys})`,
		};
	}
	return { ok: true, module: mod };
}

let cachedPiTuiKeys:
	| Pick<typeof import("@earendil-works/pi-tui"), "isKeyRelease" | "isKeyRepeat" | "matchesKey">
	| undefined;
function loadPiTuiKeysSync() {
	if (!cachedPiTuiKeys) {
		cachedPiTuiKeys = createRequire(import.meta.url)("@earendil-works/pi-tui");
	}
	return cachedPiTuiKeys!;
}

const collapseOwners = new WeakMap<TUI, Array<(data: string) => boolean>>();

/**
 * Register the raw terminal listener that toggles collapse while the overlay is hidden.
 * Returns the remover, or undefined when the key is off / the host has no raw input hook —
 * callers derive `canReopenWhileHidden` from that.
 */
function registerCollapseKeyListener(
	ctx: ExtensionContext,
	tui: TUI,
	collapseKey: string,
	sessionRef: SessionRef,
	overlayHandleRef: OverlayHandleRef,
	keybindings: import("./state/questionnaire-session.ts").QuestionnaireSessionConfig["keybindings"],
): (() => void) | undefined {
	if (collapseKey === COLLAPSE_KEY_OFF || typeof ctx.ui.onTerminalInput !== "function") return undefined;
	const { isKeyRelease, isKeyRepeat, matchesKey } = loadPiTuiKeysSync();
	let hasAnnouncedHide = false;
	const owners = collapseOwners.get(tui) ?? [];
	const canHandle = (data: string) => {
		const handle = overlayHandleRef.current;
		if (!handle) return false;
		// Only act while the questionnaire is hidden (its handleInput is
		// unreachable) or actually focused. When some other overlay is on
		// top (e.g. `/btw`), leave the keystroke to that overlay instead of
		// toggling the questionnaire from underneath it.
		if (!handle.isHidden() && !handle.isFocused()) return false;
		if (
			keybindings.matches(data, "tui.select.cancel") || keybindings.matches(data, "tui.select.confirm") ||
			keybindings.matches(data, "tui.input.submit")
		) return false;
		return matchesKey(data, collapseKey as Parameters<typeof matchesKey>[1]);
	};
	const removeListener = ctx.ui.onTerminalInput((data) => {
		// Pi dispatches raw listeners oldest first; the newest eligible question owns
		// this shortcut, including reopening it above a focused lower question.
		let owner;
		for (const candidate of owners) if (candidate(data)) owner = candidate;
		if (owner !== canHandle) return undefined;
		const handle = overlayHandleRef.current!;
		// Kitty-protocol terminals report press, repeat, and release separately.
		// Toggle only on the initial press so a tap does not immediately reopen
		// the overlay and a held key does not toggle it repeatedly.
		if (isKeyRelease(data) || isKeyRepeat(data)) return { consume: true };
		sessionRef.current?.toggleCollapsedExternal();
		if (handle.isHidden() && !hasAnnouncedHide) {
			hasAnnouncedHide = true;
			ctx.ui.notify?.(`ask_user_question hidden — press ${formatKeySpecForDisplay(collapseKey)} to reopen`, "info");
		}
		return { consume: true };
	});
	if (typeof removeListener !== "function") return undefined;
	owners.push(canHandle);
	collapseOwners.set(tui, owners);
	return () => {
		const index = owners.indexOf(canHandle);
		if (index < 0) return;
		owners.splice(index, 1);
		if (owners.length === 0) collapseOwners.delete(tui);
		removeListener();
	};
}

/**
 * Build the `ctx.ui.custom` component factory: constructs the session (capturing it in
 * `sessionRef`) and exposes its component. `editInput` keeps its two dynamic imports —
 * they must stay lazy per-invocation.
 */
function makeSessionFactory(config: {
	ctx: ExtensionContext;
	typed: QuestionParams;
	itemsByTab: QuestionRow[][];
	collapseKey: string;
	canReopenWhileHidden: boolean;
	presentation: Presentation;
	sessionRef: SessionRef;
	Session: SessionModule["QuestionnaireSession"];
}) {
	const { ctx, typed, itemsByTab, collapseKey, canReopenWhileHidden, presentation, sessionRef, Session } = config;
	return (
		tui: TUI,
		theme: Theme,
		keybindings: import("./state/questionnaire-session.ts").QuestionnaireSessionConfig["keybindings"],
		done: (result: QuestionnaireResult) => void,
	): import("./state/questionnaire-session.ts").QuestionnaireSessionComponent => {
		// The factory runs at mount time — the first point the TUI is reachable — so this is
		// where an inline mount notices an overlay already on screen and gives the slot up.
		if (!presentation.overlay && mustYieldInlineSlot(tui)) {
			done(YIELD_TO_OVERLAY);
			return INERT_COMPONENT;
		}
		const session = new Session({
			tui,
			theme,
			params: typed,
			itemsByTab,
			done,
			keybindings,
			editInput: async (value, signal) => {
				try {
					signal.throwIfAborted();
					const [{ SettingsManager }, { editWithExternalEditor }] = await Promise.all([
						import("@earendil-works/pi-coding-agent"),
						import("./state/external-editor.ts"),
					]);
					signal.throwIfAborted();
					const editorCommand = SettingsManager.create(ctx.cwd, undefined, {
						projectTrusted: ctx.isProjectTrusted(),
					}).getExternalEditorCommand();
					if (!editorCommand) throw new Error("No external editor command is configured");
					return await editWithExternalEditor(tui, editorCommand, value, signal);
				} catch (error) {
					if (signal.aborted) throw error;
					const message = error instanceof Error ? error.message : String(error);
					ctx.ui.notify(`${t("editor.failed", "External editor failed")}: ${message}`, "error");
					return undefined;
				}
			},
			collapseKey,
			canReopenWhileHidden,
			rowBudget: rowBudgetForHost(tui.terminal, presentation.rowBudget),
		});
		sessionRef.current = session;
		return session.component;
	};
}

/** Stand-in returned by a mount that resolved before mounting (Pi discards it unmounted). */
const INERT_COMPONENT: import("./state/questionnaire-session.ts").QuestionnaireSessionComponent = {
	render: () => [],
	invalidate: () => {},
	handleInput: () => {},
};

/**
 * One `ctx.ui.custom` mount under `presentation`. The overlay additionally gets its handle
 * captured (so collapse can `setHidden()`) and a raw terminal listener for the collapse key,
 * which stays reachable while the overlay is hidden (pi-tui routes no input to a hidden
 * overlay's `component.handleInput`). Inline has no handle to hide and keeps focus while
 * collapsed, so it needs no listener.
 */
async function mountQuestionnaire(config: {
	ctx: ExtensionContext;
	typed: QuestionParams;
	itemsByTab: QuestionRow[][];
	collapseKey: string;
	presentation: Presentation;
	Session: SessionModule["QuestionnaireSession"];
	signal?: AbortSignal;
}): Promise<QuestionnaireResult | undefined> {
	const { ctx, collapseKey, presentation } = config;
	const sessionRef: SessionRef = { current: null };
	const overlayHandleRef: OverlayHandleRef = { current: undefined };
	let removeOverlayInputListener: (() => void) | undefined;
	let removeAbortListener: (() => void) | undefined;
	try {
		config.signal?.throwIfAborted();
		const result = await ctx.ui.custom<QuestionnaireResult>(
			(tui, theme, keys, done) => {
				let settled = false;
				const finish = (value: QuestionnaireResult) => {
					if (settled) return;
					settled = true;
					removeAbortListener?.();
					const closing = sessionRef.current?.close();
					if (closing) void closing.then(() => done(value));
					else done(value);
				};
				const abort = () => finish({ answers: [], cancelled: true });
				config.signal?.addEventListener("abort", abort, { once: true });
				removeAbortListener = () => config.signal?.removeEventListener("abort", abort);
				if (config.signal?.aborted) { abort(); return INERT_COMPONENT; }
				if (presentation.overlay) {
					removeOverlayInputListener = registerCollapseKeyListener(ctx, tui, collapseKey, sessionRef, overlayHandleRef, keys);
				}
				const factory = makeSessionFactory({
					...config, sessionRef,
					canReopenWhileHidden: removeOverlayInputListener !== undefined,
				});
				return factory(tui, theme, keys, finish);
			},
			presentation.overlay
				? {
						overlay: true,
						overlayOptions: {
							anchor: "bottom-center",
							width: "100%",
							maxHeight: "100%",
							margin: { left: 0, right: 0, bottom: 0 },
						},
						onHandle: (handle) => {
							overlayHandleRef.current = handle;
							sessionRef.current?.setOverlayHandle(handle);
						},
					}
				: { overlay: false },
		);
		config.signal?.throwIfAborted();
		return result;
	} finally {
		removeAbortListener?.();
		removeOverlayInputListener?.();
		await sessionRef.current?.close();
	}
}

/**
 * Pre-warm the lazy session graph once startup settles (#107). A graph
 * evaluated while the paths Pi resolved at boot still exist stays in memory
 * for the process lifetime, so later on-disk dependency churn (e.g. `pnpm
 * install --force` replacing the store mid-session) can no longer poison
 * jiti's graph cache. Swallowed failure is safe: the first real call
 * re-imports and surfaces it through loadQuestionnaireSession's structured
 * envelope. unref keeps the timer from holding a non-TUI embedder's process
 * open.
 */
const prewarmed = new WeakSet<ExtensionAPI>();
function prewarmSessionGraph(pi: ExtensionAPI): void {
	if (prewarmed.has(pi)) return;
	prewarmed.add(pi);
	const timer = setTimeout(() => void loadQuestionnaireSession().catch(() => undefined), PREWARM_DELAY_MS);
	timer.unref?.();
	pi.on("session_shutdown", () => clearTimeout(timer));
}

export function buildItemsForQuestion(question: QuestionData): QuestionRow[] {
	const items: QuestionRow[] = question.options.map((o) => ({
		kind: "option",
		label: o.label,
		description: o.description,
	}));
	for (const kind of sentinelsToAppend(question)) {
		items.push({ kind, label: displayLabel(kind) });
	}
	return items;
}

export const DEFAULT_PROMPT_SNIPPET = `Ask the user up to ${MAX_QUESTIONS} structured questions (${MIN_OPTIONS}-${MAX_OPTIONS} options each) when requirements are ambiguous`;
export const DEFAULT_PROMPT_GUIDELINES: string[] = [
	`Use ask_user_question whenever the user's request is underspecified and you cannot proceed without concrete decisions — you can ask up to ${MAX_QUESTIONS} questions per invocation.`,
	`Each question MUST have ${MIN_OPTIONS}-${MAX_OPTIONS} options. Every option requires a concise label (1-5 words) and a description explaining what the choice means or its trade-offs. The user can additionally type a custom answer via the automatically appended "Type something." row on every question, or press Esc to abandon the questionnaire. Do NOT author "Other" or "Type something." labels yourself — reserved labels are rejected at runtime.`,
	`Set multiSelect: true when multiple answers are valid. Provide an options[].preview markdown string when an option benefits from richer side-by-side context (mockups, code snippets, diagrams, configs) — single-select only. The "Type something." row is appended to every question; in preview mode it expands to the full pane width while typing so the custom answer is not cramped into the narrow options column. If you recommend a specific option, make that the first option and append "(Recommended)" to its label.`,
	'Choose mode: "blocking" (default) for required decisions; "skip" returns after 10 minutes without submission. Timeout is not approval.',
	"Do not stack multiple ask_user_question calls back-to-back — group all clarifying questions into one invocation.",
];

export const DEFAULT_TOOL_DESCRIPTION = `Ask the user one or more structured questions during execution. Use when you need to:
1. Gather user preferences or requirements
2. Clarify ambiguous instructions
3. Get decisions on implementation choices as you work
4. Offer choices to the user about what direction to take

Waiting modes:
- mode: "blocking" (default) waits until the user submits or cancels.
- mode: "skip" waits at most 10 minutes for the whole questionnaire, then closes it and returns timedOut so you can continue.
- Use blocking for required decisions or authorization. A timeout is not consent; continue only work that does not need the missing answer.

Usage notes:
- Users can type a custom answer via the automatically appended "Type something." row on every question or press Esc to abandon the questionnaire. Do NOT author "Other" or "Type something." labels yourself — reserved labels are rejected at runtime.
- Use multiSelect: true when multiple answers are valid. The "Type something." row is available on every question, including when options carry a \`preview\`; in preview mode it expands to the full pane width while typing so the custom answer is not cramped into the narrow options column.
- If you recommend a specific option, make that the first option in the list and add "(Recommended)" at the end of the label.

Preview feature:
Use the optional \`preview\` field on options when presenting concrete artifacts that users need to visually compare:
- ASCII mockups of UI layouts or components
- Code snippets showing different implementations
- Diagram variations
- Configuration examples

Preview content is rendered as markdown in a monospace box. Multi-line text with newlines is supported. When any option has a preview, the UI switches to a side-by-side layout with a vertical option list on the left and preview on the right. Do not use previews for simple preference questions where labels and descriptions suffice. Note: previews are only supported for single-select questions (not multiSelect).`;

export function registerAskUserQuestionTool(
	pi: ExtensionAPI,
	exposure: "deferred" | "hidden" = "deferred",
	config: AskUserQuestionConfig = loadConfig(),
	prewarm = true,
): void {
	const guidance = config.guidance ?? {};
	pi.registerTool({
		name: ASK_USER_QUESTION_TOOL_NAME,
		label: "Ask User Question",
		exposure,
		description: guidance.description ?? DEFAULT_TOOL_DESCRIPTION,
		promptSnippet: guidance.promptSnippet ?? DEFAULT_PROMPT_SNIPPET,
		promptGuidelines: guidance.promptGuidelines ?? DEFAULT_PROMPT_GUIDELINES,
		parameters: QuestionParamsSchema,
		// Undo double-encoded nested arguments before Pi validates them (#244).
		prepareArguments: prepareQuestionArguments,

		async execute(_toolCallId, params, signal, _onUpdate, ctx) {
			signal?.throwIfAborted();
			// Direct execute calls can bypass the SDK's prepareArguments hook.
			const typed = prepareQuestionArguments(params);
			if (!ctx.hasUI) return rejectWithoutUi();

			const validation = validateQuestionnaire(typed);
			if (!validation.ok) {
				return buildToolResult(validation.message, {
					answers: [],
					cancelled: true,
					error: validation.error,
				});
			}

			emitAskUserPromptEvent(pi, typed);

			// Pi's RPC UI supports native select/input, not custom TUI components.
			if (ctx.mode === "rpc") {
				return runQuestionnaireWait(pi, typed, signal, waitingSignal => runRpcQuestionnaire(ctx.ui, typed, waitingSignal));
			}

			// Native Rust UI renders structured `decision.open { kind: "questionnaire" }` without pi-tui.
			if (isNativeUiMode(ctx)) {
				const nativeUi = ctx.ui as unknown as NativeExtensionUIContext;
				return runQuestionnaireWait(pi, typed, signal, waitingSignal =>
					runNativeQuestionnaire(nativeUi, typed, waitingSignal),
				);
			}

			const itemsByTab: QuestionRow[][] = typed.questions.map((q) => buildItemsForQuestion(q));

			// Lazy — QuestionnaireSession pulls the ~560ms view/TUI render graph;
			// load it only when the tool runs, not at extension registration.
			const sessionLoad = await loadQuestionnaireSession();
			if (!sessionLoad.ok) {
				return buildToolResult(sessionLoad.message, { answers: [], cancelled: true, error: sessionLoad.error });
			}
			const { QuestionnaireSession } = sessionLoad.module;
			// Resolve the collapse/expand key spec from config. Default is `ctrl+]`; users
			// with non-US layouts (e.g. Latin American, where `]` is shifted) can override
			// via the `collapseKey` config field. `resolveCollapseKey` also accepts the
			// sentinel value `"off"` to disable the shortcut entirely.
			const collapseKey = resolveCollapseKey(loadConfig());
			return runQuestionnaireWait(pi, typed, signal, async waitingSignal => {
				const mount = (presentation: Presentation) => mountQuestionnaire({
					ctx, typed, itemsByTab, collapseKey, presentation, Session: QuestionnaireSession, signal: waitingSignal,
				});
				let result = await mount(INLINE_PRESENTATION);
				if (result === YIELD_TO_OVERLAY) {
					result = await mount(OVERLAY_PRESENTATION);
				}

				return result;
			});
		},
	});

	if (exposure === "deferred" && prewarm) prewarmSessionGraph(pi);
}

export { buildQuestionnaireResponse, buildToolResult };
