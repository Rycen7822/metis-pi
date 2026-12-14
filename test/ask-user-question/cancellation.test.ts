import { createMockCtx, createMockPi } from "./support/index.ts";
import { describe, expect, it, vi } from "vitest";
import { registerAskUserQuestionTool } from "../../src/ask-user-question/ask-user-question.ts";
import { ASK_USER_BLOCKED_EVENT } from "../../src/ask-user-question/events.ts";

const args = {
	questions: [{
		question: "Which approach?",
		header: "Approach",
		options: [
			{ label: "First", description: "First approach" },
			{ label: "Second", description: "Second approach" },
		],
	}],
};

describe("tool execution cancellation", () => {
	it.each(["native-ui", "rpc", "tui"] as const)(
		"stays blocked until the last concurrent %s questionnaire closes",
		async (mode) => {
			const { pi, captured } = createMockPi();
			registerAskUserQuestionTool(pi);
			const tool = captured.tools.get("ask_user_question")!;
			const controllers = [new AbortController(), new AbortController()];
			let opened = 0;
			const openDecision = vi.fn((_payload: unknown, opts: { signal?: AbortSignal }) =>
				new Promise((resolve) => {
					opts.signal?.addEventListener("abort", () => resolve(undefined), { once: true });
					opened++;
				}),
			);
			const select = vi.fn((_title: string, _options: string[], opts: { signal: AbortSignal }) =>
				new Promise((_resolve, reject) => {
					opts.signal.addEventListener("abort", () => reject(opts.signal.reason), { once: true });
					opened++;
				}),
			);
			const ctx = createMockCtx({
				hasUI: true,
				mode,
				ui: { openDecision: openDecision as never, select: select as never, input: vi.fn(async () => undefined) } as never,
			});
			const running = controllers.map((controller) =>
				tool.execute("concurrent", args as never, controller.signal, undefined, ctx),
			);
			const settled = Promise.allSettled(running);
			try {
				await vi.waitFor(() => expect(opened).toBe(2));
				controllers[0]!.abort();
				await expect(running[0]).rejects.toThrow();
				expect(captured.eventsEmitted.get(ASK_USER_BLOCKED_EVENT)?.at(-1)).toEqual({ active: true });
				controllers[1]!.abort();
				await expect(running[1]).rejects.toThrow();
				expect(captured.eventsEmitted.get(ASK_USER_BLOCKED_EVENT)?.at(-1)).toEqual({ active: false });
			} finally {
				for (const controller of controllers) controller.abort();
				await settled;
			}
		},
	);

	it("does not mount any UI for a pre-aborted call", async () => {
		const { pi, captured } = createMockPi();
		registerAskUserQuestionTool(pi);
		const controller = new AbortController();
		controller.abort();
		const select = vi.fn();
		const openDecision = vi.fn();
		await expect(
			captured.tools.get("ask_user_question")!.execute(
				"abort",
				args as never,
				controller.signal,
				undefined,
				createMockCtx({ hasUI: true, mode: "native-ui", ui: { select, openDecision } as never }),
			),
		).rejects.toThrow();
		expect(select).not.toHaveBeenCalled();
		expect(openDecision).not.toHaveBeenCalled();
	});
});
