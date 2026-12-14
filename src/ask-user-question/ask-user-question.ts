import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { isNativeUiMode } from "../tui-host/metis-bridges/native-hook.ts";
import { runNativeQuestionnaire } from "../tui-host/metis-bridges/questionnaire.ts";
import type { NativeExtensionUIContext } from "../tui-host/native-ui-context.ts";
import { loadConfig, type AskUserQuestionConfig } from "./config.ts";
import {
	ASK_USER_BLOCKED_EVENT,
	ASK_USER_PROMPT_EVENT,
	type AskUserBlockedEventPayload,
	type AskUserPromptEventPayload,
} from "./events.ts";
import { runRpcQuestionnaire } from "./rpc-fallback.ts";
import { prepareQuestionArguments } from "./tool/normalize-params.ts";
import { buildQuestionnaireResponse, buildToolResult } from "./tool/response-envelope.ts";
import {
	MAX_OPTIONS,
	MAX_QUESTIONS,
	MIN_OPTIONS,
	type QuestionnaireResult,
	type QuestionParams,
	QuestionParamsSchema,
} from "./tool/types.ts";
import { validateQuestionnaire } from "./tool/validate-questionnaire.ts";
import { waitForQuestionnaire } from "./tool/wait.ts";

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
	open: (signal: AbortSignal | undefined) => Promise<QuestionnaireResult>,
) {
	emitAskUserBlockedEvent(pi, true);
	try {
		emitTerminalAttention();
		const result = await waitForQuestionnaire(typed, signal, open);
		return buildQuestionnaireResponse(result, typed);
	} finally {
		emitAskUserBlockedEvent(pi, false);
	}
}

/** Canonical tool name — single source of truth shared with the reconcile module. */
export const ASK_USER_QUESTION_TOOL_NAME = "ask_user_question";

const ERROR_NO_UI = "Error: UI not available (running in non-interactive mode)";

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

			if (isNativeUiMode(ctx)) {
				const nativeUi = ctx.ui as unknown as NativeExtensionUIContext;
				return runQuestionnaireWait(pi, typed, signal, waitingSignal =>
					runNativeQuestionnaire(nativeUi, typed, waitingSignal),
				);
			}

			// Non-native UI hosts (RPC/ACP and plain `pi` CLI) use native select/input dialogs.
			return runQuestionnaireWait(pi, typed, signal, waitingSignal =>
				runRpcQuestionnaire(ctx.ui, typed, waitingSignal),
			);
		},
	});
}

export { buildQuestionnaireResponse, buildToolResult };
