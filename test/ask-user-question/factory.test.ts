import { createMockCtx, createMockPi } from "./support/index.ts";
import { describe, expect, it, vi } from "vitest";
import { Value } from "typebox/value";
import { registerAskUserQuestionTool } from "../../src/ask-user-question/ask-user-question.ts";
import { QuestionParamsSchema, type QuestionnaireResult, type QuestionParams } from "../../src/ask-user-question/tool/types.ts";

interface ToolResult {
	content: Array<{ type: string; text: string }>;
	details: QuestionnaireResult;
}

async function runNative(
	params: QuestionParams,
	reply: Record<string, unknown> | undefined,
): Promise<ToolResult> {
	const errors = [...Value.Errors(QuestionParamsSchema, params)]
		.map(({ instancePath, message }) => ({ instancePath, message }));
	expect(errors, "positive UI fixtures must satisfy the public tool schema").toEqual([]);
	const { pi, captured } = createMockPi();
	registerAskUserQuestionTool(pi);
	const openDecision = vi.fn(async () => reply);
	const ctx = createMockCtx({ hasUI: true, mode: "native-ui", ui: { openDecision } as never });
	return await captured.tools.get("ask_user_question")!.execute(
		"tc", params as never, undefined, undefined, ctx as never,
	) as ToolResult;
}

const mixedParams: QuestionParams = {
	questions: [
		{
			question: "Q1?",
			header: "H1",
			options: [
				{ label: "A", description: "Option A", preview: "## Preview A" },
				{ label: "B", description: "Option B" },
			],
		},
		{
			question: "Q2?",
			header: "H2",
			multiSelect: true,
			options: [
				{ label: "FE", description: "Frontend" },
				{ label: "BE", description: "Backend" },
				{ label: "DB", description: "Database" },
			],
		},
	],
};

describe("ask_user_question — native-ui decision flow", () => {
	it("submits single-select preview, multi-select with notes, and global note", async () => {
		const r = await runNative(mixedParams, {
			values: {
				"q:0": { kind: "option", answer: "A", notes: "prefer A" },
				"q:1": { selected: ["FE", "DB"], answer: "GraphQL", notes: "core stack" },
				global_note: "ship Friday",
			},
		});
		expect(r.details.cancelled).toBe(false);
		expect(r.details.answers).toEqual([
			{ questionIndex: 0, question: "Q1?", kind: "option", answer: "A", preview: "## Preview A", notes: "prefer A" },
			{ questionIndex: 1, question: "Q2?", kind: "multi", selected: ["FE", "DB"], answer: "GraphQL", notes: "core stack" },
		]);
		expect(r.details.globalNote).toBe("ship Friday");
		expect(r.content[0]?.text).toContain('"Q1?"="A". selected preview: ## Preview A. user notes: prefer A.');
		expect(r.content[0]?.text).toContain('"Q2?"="FE, DB, GraphQL". user notes: core stack.');
		expect(r.content[0]?.text).toContain("global note: ship Friday.");
	});

	it("supports custom single-select answers and partial submissions", async () => {
		const r = await runNative(mixedParams, {
			values: {
				"q:0": { kind: "custom", answer: "custom approach" },
			},
		});
		expect(r.details.cancelled).toBe(false);
		expect(r.details.answers).toEqual([
			{ questionIndex: 0, question: "Q1?", kind: "custom", answer: "custom approach" },
		]);
		expect(r.details.unanswered).toEqual([1]);
		expect(r.content[0]?.text).toContain('unanswered: "Q2?".');
	});

	it("returns decline envelope when cancelled or dismissed", async () => {
		const cancelled = await runNative(mixedParams, { cancelled: true, values: { "q:0": "A" } });
		expect(cancelled.details).toMatchObject({
			cancelled: true,
			answers: [{ questionIndex: 0, question: "Q1?", kind: "option", answer: "A" }],
		});
		expect(cancelled.content[0]?.text).toContain("declined");

		const dismissed = await runNative(mixedParams, undefined);
		expect(dismissed.details).toEqual({ answers: [], cancelled: true });
	});
});
