import { createMockCtx, createMockPi } from "./support/index.ts";
import { describe, expect, it, vi } from "vitest";
import { registerAskUserQuestionTool } from "../../src/ask-user-question/ask-user-question.ts";

function register() {
	const { pi, captured } = createMockPi();
	registerAskUserQuestionTool(pi);
	return { tool: captured.tools.get("ask_user_question")!, captured };
}

/** The issue's reproduction: bare CRs inside every user-facing string field. */
const CR_PARAMS = {
	questions: [
		{
			question: "Which\r option\r is best?",
			header: "Pick\r",
			options: [
				{ label: "Option\rA\r (Recommended)", description: "choice with\r\r stray CR" },
				{ label: "GEMBA\r_LOG\r_FILE", description: "crlf\r\nline", preview: "a\r\nb" },
			],
		},
	],
};

describe("ask_user_question — bare CR in model-supplied text (#192)", () => {
	it("passes normalized question, header, labels, descriptions, and preview to native-ui", async () => {
		const { tool } = register();
		const openDecision = vi.fn(async () => ({ values: { "q:0": "OptionA (Recommended)" } }));
		const ctx = createMockCtx({ hasUI: true, mode: "native-ui", ui: { openDecision } as never });

		const r = await tool.execute("tc", CR_PARAMS as never, undefined, undefined, ctx as never);

		expect(openDecision).toHaveBeenCalledTimes(1);
		const [payload] = openDecision.mock.calls[0] as unknown as [{ title: string; fields: Array<{ label: string; options?: unknown[] }> }];
		expect(payload.title).toBe("Pick");
		expect(payload.fields[0]?.label).toBe("Which option is best?");
		expect(JSON.stringify(payload)).not.toContain("\\r");
		expect(r?.content[0]).toMatchObject({
			text: expect.stringContaining('"Which option is best?"="OptionA (Recommended)"'),
		});
	});

	it("emits the prompt event with normalized text", async () => {
		const { tool, captured } = register();
		const select = vi.fn(async (_title: string, options: string[]) => options[0]);
		const ctx = createMockCtx({ hasUI: true, ui: { select } as never });

		await tool.execute("tc", CR_PARAMS as never, undefined, undefined, ctx as never);

		expect(captured.eventsEmitted.get("rpiv:ask-user:prompt")![0]).toEqual({
			questions: [
				{
					question: "Which option is best?",
					header: "Pick",
					multiSelect: false,
					options: [
						{ label: "OptionA (Recommended)", description: "choice with stray CR", hasPreview: false },
						{ label: "GEMBA_LOG_FILE", description: "crlf\nline", hasPreview: true },
					],
				},
			],
		});
	});

	it("shows the RPC host normalized titles and option lines", async () => {
		const { tool } = register();
		const select = vi.fn(async (_title: string, options: string[]) => options[0]);
		const ctx = createMockCtx({
			hasUI: true,
			mode: "rpc",
			ui: { select: select as never, input: vi.fn(async () => "") as never } as never,
		});

		const r = await tool.execute("tc", CR_PARAMS as never, undefined, undefined, ctx as never);

		const [title, options] = select.mock.calls[0]!;
		expect(title).toContain("[Pick] Which option is best?");
		expect(title).toContain("--- 2. GEMBA_LOG_FILE preview ---\na\nb");
		expect(options).toEqual([
			"1. OptionA (Recommended) — choice with stray CR",
			"2. GEMBA_LOG_FILE — crlf\nline",
			"3. Type something.",
		]);
		expect(title).not.toContain("\r");
		expect(options.join("")).not.toContain("\r");
		expect(r?.content[0]).toMatchObject({
			text: expect.stringContaining('"Which option is best?"="OptionA (Recommended)"'),
		});
	});

	it("rejects a reserved label that only differed by a trailing CR", async () => {
		const { tool } = register();
		const select = vi.fn(async () => undefined);
		const ctx = createMockCtx({ hasUI: true, ui: { select } as never });
		const params = {
			questions: [
				{
					question: "Q?",
					header: "H",
					options: [
						{ label: "Other\r", description: "d" },
						{ label: "B", description: "d" },
					],
				},
			],
		};

		const r = await tool.execute("tc", params as never, undefined, undefined, ctx as never);

		expect(r?.details).toMatchObject({ cancelled: true, error: "reserved_label" });
		expect(select).not.toHaveBeenCalled();
	});

	it("rejects duplicate labels that only differed by a CR", async () => {
		const { tool } = register();
		const select = vi.fn(async () => undefined);
		const ctx = createMockCtx({ hasUI: true, ui: { select } as never });
		const params = {
			questions: [
				{
					question: "Q?",
					header: "H",
					options: [
						{ label: "A\r", description: "d" },
						{ label: "A", description: "d" },
					],
				},
			],
		};

		const r = await tool.execute("tc", params as never, undefined, undefined, ctx as never);

		expect(r?.details).toMatchObject({ cancelled: true, error: "duplicate_option_label" });
		expect(select).not.toHaveBeenCalled();
	});
});
