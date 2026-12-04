import { prepareQuestionArguments } from "../../ask-user-question/tool/normalize-params.ts";
import { buildQuestionnaireResponse, buildToolResult } from "../../ask-user-question/tool/response-envelope.ts";
import {
	type QuestionAnswer,
	type QuestionData,
	type QuestionnaireResult,
	type QuestionParams,
	QuestionParamsSchema,
} from "../../ask-user-question/tool/types.ts";
import { validateQuestionnaire } from "../../ask-user-question/tool/validate-questionnaire.ts";
import { QUESTIONNAIRE_TIMEOUT, waitForQuestionnaire } from "../../ask-user-question/tool/wait.ts";
import type { NativeExtensionUIContext } from "../native-ui-context.ts";
import type { DecisionField, DecisionOpenPayload, DecisionReplyPayload } from "../protocol-types.ts";
import type { MetisBridge, MetisBridgeHost } from "./types.ts";

export const QUESTIONNAIRE_BRIDGE_ID = "questionnaire";
export const QUESTIONNAIRE_SKIP_TIMEOUT_MS = 10 * 60 * 1000;
export const QUESTIONNAIRE_GLOBAL_NOTE_FIELD_ID = "global_note";

export { QuestionParamsSchema };

export function questionFieldId(index: number): string {
	return `q:${index}`;
}

export interface BuildQuestionnaireDecisionOptions {
	nowMs?: number;
	skipTimeoutMs?: number;
}

/**
 * Translates validated `ask_user_question` params into a declarative `decision.open` payload
 * (`kind: "questionnaire"`) for the native Rust UI without loading any `pi-tui` code.
 */
export function buildQuestionnaireDecisionPayload(
	params: QuestionParams,
	options: BuildQuestionnaireDecisionOptions = {},
): Omit<DecisionOpenPayload, "requestId"> {
	const now = options.nowMs ?? Date.now();
	const skipTimeoutMs = options.skipTimeoutMs ?? QUESTIONNAIRE_SKIP_TIMEOUT_MS;
	const deadlineMs = params.mode === "skip" ? now + skipTimeoutMs : undefined;

	const fields: DecisionField[] = params.questions.map((q, index) => ({
		id: questionFieldId(index),
		label: q.question,
		kind: q.multiSelect ? "multi_select" : "single_select",
		required: false,
		placeholder: "Type something.",
		defaultValue: {
			header: q.header,
			multiSelect: Boolean(q.multiSelect),
			allowCustom: true,
		},
		options: q.options.map((opt) => ({
			id: opt.label,
			label: opt.label,
			description: opt.description,
			...(typeof opt.preview === "string" && opt.preview.length > 0 ? { previewMarkdown: opt.preview } : {}),
		})),
	}));

	fields.push({
		id: QUESTIONNAIRE_GLOBAL_NOTE_FIELD_ID,
		label: "Global note",
		kind: "text",
		required: false,
		placeholder: "Optional note submitted with your answers",
	});

	const first = params.questions[0];
	const title = params.questions.length === 1 && first ? first.header || first.question : "Questions";
	const message =
		params.mode === "skip"
			? "Optional within 10 minutes (timeout is not approval)."
			: undefined;

	return {
		kind: "questionnaire",
		title,
		...(message ? { message } : {}),
		fields,
		...(deadlineMs !== undefined ? { deadlineMs } : {}),
		blockedKind: "question",
		cancellable: true,
	};
}

function cleanOptionalNote(value: unknown): string | undefined {
	if (typeof value !== "string") return undefined;
	return value.trim().length > 0 ? value : undefined;
}

function mapSingleQuestionAnswer(question: QuestionData, questionIndex: number, raw: unknown): QuestionAnswer | undefined {
	if (raw === undefined || raw === null) return undefined;

	const matchOption = (label: string) => question.options.find((opt) => opt.label === label);

	if (question.multiSelect) {
		const filterValidOptions = (items: readonly unknown[]): string[] => {
			const seen = new Set<string>();
			const out: string[] = [];
			for (const item of items) {
				if (typeof item !== "string" || item.length === 0 || seen.has(item)) continue;
				if (!matchOption(item)) continue;
				seen.add(item);
				out.push(item);
			}
			return out;
		};
		if (Array.isArray(raw)) {
			const selected = filterValidOptions(raw);
			if (selected.length === 0) return undefined;
			return {
				questionIndex,
				question: question.question,
				kind: "multi",
				answer: null,
				selected,
			};
		}
		if (typeof raw === "object") {
			const rec = raw as Record<string, unknown>;
			const selected = Array.isArray(rec.selected) ? filterValidOptions(rec.selected) : [];
			const custom = typeof rec.answer === "string" && rec.answer.length > 0 ? rec.answer : null;
			const notes = cleanOptionalNote(rec.notes);
			if (selected.length === 0 && custom === null) return undefined;
			return {
				questionIndex,
				question: question.question,
				kind: "multi",
				answer: custom,
				selected,
				...(notes ? { notes } : {}),
			};
		}
		if (typeof raw === "string" && raw.length > 0) {
			return {
				questionIndex,
				question: question.question,
				kind: "multi",
				answer: raw,
				selected: [],
			};
		}
		return undefined;
	}

	// Single-select question.
	if (typeof raw === "string") {
		if (raw.length === 0) return undefined;
		const matched = matchOption(raw);
		if (matched) {
			return {
				questionIndex,
				question: question.question,
				kind: "option",
				answer: matched.label,
				...(matched.preview ? { preview: matched.preview } : {}),
			};
		}
		return {
			questionIndex,
			question: question.question,
			kind: "custom",
			answer: raw,
		};
	}

	if (typeof raw === "object") {
		const rec = raw as Record<string, unknown>;
		const kind = rec.kind === "custom" ? "custom" : "option";
		const answerText = typeof rec.answer === "string" ? rec.answer : null;
		const notes = cleanOptionalNote(rec.notes);
		if (kind === "custom") {
			if (!answerText && !notes) return undefined;
			return {
				questionIndex,
				question: question.question,
				kind: "custom",
				answer: answerText,
				...(notes ? { notes } : {}),
			};
		}
		if (answerText) {
			const matched = matchOption(answerText);
			if (matched) {
				return {
					questionIndex,
					question: question.question,
					kind: "option",
					answer: matched.label,
					...(matched.preview ? { preview: matched.preview } : {}),
					...(notes ? { notes } : {}),
				};
			}
			// Non-matching string degrades cleanly to custom text without fabricating option preview.
			return {
				questionIndex,
				question: question.question,
				kind: "custom",
				answer: answerText,
				...(notes ? { notes } : {}),
			};
		}
	}
	return undefined;
}

/**
 * Maps a native `decision.reply` envelope back to the canonical `QuestionnaireResult`.
 * Fail-closed guarantee: `timedOut` or `cancelled` NEVER produces a non-cancelled approval result.
 */
export function mapDecisionReplyToQuestionnaireResult(
	params: QuestionParams,
	reply: DecisionReplyPayload | undefined,
): QuestionnaireResult {
	if (!reply) {
		return { answers: [], cancelled: true };
	}
	const values = reply.values && typeof reply.values === "object" ? reply.values : undefined;
	const answers: QuestionAnswer[] = [];

	for (let i = 0; i < params.questions.length; i++) {
		const q = params.questions[i]!;
		let raw: unknown = values ? values[questionFieldId(i)] : undefined;
		if (raw === undefined && params.questions.length === 1 && !values) {
			raw = reply.choiceId ?? reply.value;
		}
		const mapped = mapSingleQuestionAnswer(q, i, raw);
		if (mapped) answers.push(mapped);
	}

	const globalNote = cleanOptionalNote(values?.[QUESTIONNAIRE_GLOBAL_NOTE_FIELD_ID] ?? values?.globalNote);

	// Fail-closed: timeout NEVER equals user approval or a normal submission.
	if (reply.timedOut === true) {
		return {
			answers,
			cancelled: true,
			timedOut: true,
			...(globalNote ? { globalNote } : {}),
		};
	}

	if (reply.cancelled === true) {
		return {
			answers,
			cancelled: true,
			...(globalNote ? { globalNote } : {}),
		};
	}

	if (answers.length === 0 && !globalNote) {
		return { answers: [], cancelled: true };
	}

	return {
		answers,
		cancelled: false,
		...(globalNote ? { globalNote } : {}),
	};
}

/**
 * Runs a questionnaire directly against a `NativeExtensionUIContext` (using `decision.open`).
 * Respects `AbortSignal` and `wait.ts`'s `QUESTIONNAIRE_TIMEOUT` abort reason.
 */
export async function runNativeQuestionnaire(
	ui: Pick<NativeExtensionUIContext, "openDecision">,
	params: QuestionParams,
	signal?: AbortSignal,
	options: BuildQuestionnaireDecisionOptions = {},
): Promise<QuestionnaireResult> {
	signal?.throwIfAborted();
	const payload = buildQuestionnaireDecisionPayload(params, options);
	const timeoutMs =
		params.mode === "skip" && options.skipTimeoutMs !== undefined
			? options.skipTimeoutMs
			: undefined;
	const reply = await ui.openDecision(payload, {
		signal,
		blockedKind: "question",
		...(timeoutMs !== undefined ? { timeout: timeoutMs } : {}),
	});
	if (signal?.aborted) {
		if (signal.reason === QUESTIONNAIRE_TIMEOUT) {
			return { answers: [], cancelled: true, timedOut: true };
		}
		signal.throwIfAborted();
	}
	return mapDecisionReplyToQuestionnaireResult(params, reply);
}

/**
 * High-level AskUserQuestion bridge implementing full parameter normalization, validation,
 * shared 10-minute `skip` deadline (`wait.ts`), native `decision.open`, and canonical response building.
 */
export class QuestionnaireBridge implements MetisBridge {
	readonly id = QUESTIONNAIRE_BRIDGE_ID;
	private host: MetisBridgeHost | undefined;
	private readonly skipTimeoutMs?: number;

	constructor(options: { skipTimeoutMs?: number } = {}) {
		this.skipTimeoutMs = options.skipTimeoutMs;
	}

	attach(host: MetisBridgeHost): void {
		this.host = host;
	}

	async ask(rawParams: unknown, signal?: AbortSignal) {
		signal?.throwIfAborted();
		const typed = prepareQuestionArguments(rawParams);
		if (!this.host) {
			return buildToolResult("Error: UI not available (running in non-interactive mode)", {
				answers: [],
				cancelled: true,
				error: "no_ui",
			});
		}

		const validation = validateQuestionnaire(typed);
		if (!validation.ok) {
			return buildToolResult(validation.message, {
				answers: [],
				cancelled: true,
				error: validation.error,
			});
		}

		const host = this.host;
		const result = await waitForQuestionnaire(typed, signal, (waitingSignal) =>
			runNativeQuestionnaire(host.ui, typed, waitingSignal, {
				skipTimeoutMs: this.skipTimeoutMs,
			}),
		);
		if (!result) {
			return buildToolResult("Error: questionnaire UI is unavailable", {
				answers: [],
				cancelled: true,
				error: "no_custom_ui",
			});
		}
		return buildQuestionnaireResponse(result, typed);
	}

	dispose(): void {
		this.host = undefined;
	}
}
