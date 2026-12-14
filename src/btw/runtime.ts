// Derived from mitsuhiko/agent-stuff extensions/btw.ts (Apache-2.0).
// Source revision and local maintenance scope are recorded in NOTICE.
import {
	createAgentSession, createExtensionRuntime, convertToLlm, ModelRuntime, SessionManager,
	type AgentSession, type ExtensionAPI, type ExtensionContext, type ResourceLoader,
} from "@earendil-works/pi-coding-agent";
import { type AssistantMessage, type ThinkingLevel as AiThinkingLevel } from "@earendil-works/pi-ai";
import type { AgentMessage } from "@earendil-works/pi-agent-core";
import { readHistoryEntries } from "../session-history.ts";
import { btwTools, loadBtwAccessGuard, type BtwAccess } from "./access.ts";
import { hasMetisHostSDK } from "../pi-sdk/host.ts";
import {
	BTW_BRIDGE_ID,
	BTW_ENTRY_TYPE,
	BTW_RESET_TYPE,
	BtwBridge,
	type BtwSideSession,
	type BtwSideSessionEvent,
	type BtwThreadItem,
} from "../tui-host/metis-bridges/btw.ts";
import { ensureNativeBridge as ensureRegisteredBridge, isNativeUiMode } from "../tui-host/metis-bridges/native-hook.ts";

const BTW_SYSTEM_PROMPT = [
	"You are BTW, a side-channel assistant embedded in the user's coding agent.",
	"You have access to the main conversation context — use it to give informed answers.",
	"Help with focused questions, planning, and quick explorations.",
	"The user controls tool access in the BTW header; never grant yourself permissions.",
	"Be direct and practical.",
].join(" ");

const BTW_SUMMARY_PROMPT =
	"Summarize this side conversation for handoff into the main conversation. "
	+ "Keep key decisions, findings, risks, and next actions. Output only the summary.";

type SessionThinkingLevel = "off" | AiThinkingLevel;

const ZERO_USAGE: AssistantMessage["usage"] = {
	input: 0, output: 0, cacheRead: 0, cacheWrite: 0, totalTokens: 0,
	cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 },
};

function stripDynamicSystemPromptFooter(systemPrompt: string): string {
	return systemPrompt
		.replace(/\nCurrent date and time:[^\n]*(?:\nCurrent working directory:[^\n]*)?$/u, "")
		.replace(/\nCurrent working directory:[^\n]*$/u, "")
		.trim();
}

function createBtwResourceLoader(ctx: ExtensionContext, appendSystemPrompt: string[] = [BTW_SYSTEM_PROMPT]): ResourceLoader {
	const extensionsResult = { extensions: [], errors: [], runtime: createExtensionRuntime() };
	const systemPrompt = stripDynamicSystemPromptFooter(ctx.getSystemPrompt());

	return {
		getExtensions: () => extensionsResult,
		getSkills: () => ({ skills: [], diagnostics: [] }),
		getPrompts: () => ({ prompts: [], diagnostics: [] }),
		getThemes: () => ({ themes: [], diagnostics: [] }),
		getAgentsFiles: () => ({ agentsFiles: [] }),
		getSystemPrompt: () => systemPrompt,
		getSystemPromptSource: () => undefined,
		getAppendSystemPrompt: () => appendSystemPrompt,
		getAppendSystemPromptSources: () => [],
		extendResources: () => {},
		reload: async () => {},
	};
}

function parentModelRuntime(ctx: ExtensionContext): ModelRuntime {
	// Pi 1.5 exposes a registry facade to extensions but requires its native
	// runtime for child sessions. Borrow that owner read-only; never copy auth
	// or silently fall back to a new runtime when this host contract changes.
	const runtime = Reflect.get(ctx.modelRegistry, "runtime");
	if (!(runtime instanceof ModelRuntime)) {
		throw new Error("BTW requires the Pi 1.5 model runtime.");
	}
	return runtime;
}

function extractText(parts: AssistantMessage["content"]): string {
	return parts
		.filter((part) => part.type === "text")
		.map((part) => part.text)
		.join("\n")
		.trim();
}

function getLastAssistantMessage(session: AgentSession): AssistantMessage | null {
	return session.state.messages.findLast((message) => message.role === "assistant") ?? null;
}

function threadMessages(ctx: ExtensionContext, thread: readonly BtwThreadItem[]): AgentMessage[] {
	const messages: AgentMessage[] = [];
	for (const item of thread) {
		messages.push(
			{ role: "user", content: [{ type: "text", text: item.question }], timestamp: item.timestamp },
			{
				role: "assistant", content: [{ type: "text", text: item.answer }],
				provider: item.provider, model: item.model, api: ctx.model?.api ?? "openai-responses",
				usage: ZERO_USAGE,
				stopReason: "stop", timestamp: item.timestamp,
			},
		);
	}
	return messages;
}

function buildSeedMessages(ctx: ExtensionContext, thread: readonly BtwThreadItem[]): AgentMessage[] {
	let messages: AgentMessage[] = [];
	try {
		messages = ctx.sessionManager.buildSessionProjection().messages;
	} catch {
		// Preserve the existing fallback when the host cannot project main context.
	}
	return [...messages, ...threadMessages(ctx, thread)];
}

function formatThread(thread: readonly BtwThreadItem[]): string {
	return thread
		.map((item) => `User: ${item.question.trim()}\nAssistant: ${item.answer.trim()}`)
		.join("\n\n---\n\n");
}

export default function (pi: ExtensionAPI) {
	if (!hasMetisHostSDK()) return;
	let nativeBridge: BtwBridge | undefined;

	function ensureNativeBridge(ctx: ExtensionContext): BtwBridge {
		const bridge =
			ensureRegisteredBridge(ctx.ui, BTW_BRIDGE_ID, () => nativeBridge ?? new BtwBridge()) ??
			(nativeBridge ??= new BtwBridge());
		nativeBridge = bridge;
		bridge.setBackend({
			getModelLabel: () => (ctx.model ? `${ctx.model.provider}/${ctx.model.id}` : undefined),
			appendEntry: (type, data) => pi.appendEntry(type, data),
			summarizeThread: (items) => summarizeThread(ctx, items),
			sendHandoffMessage: (message) => {
				if (ctx.isIdle()) pi.sendUserMessage(message);
				else pi.sendUserMessage(message, { deliverAs: "followUp" });
			},
			createSideSession: async ({ getAccess, seedThread }) => {
				if (!ctx.model) return null;
				const session = await createGuardedSideSession(ctx, getAccess, seedThread);
				if (!session) return null;
				session.setActiveToolsByName(btwTools(getAccess()));
				const adapter: BtwSideSession = {
					sessionId: session.sessionManager.getSessionId(),
					get model() {
						return session.model
							? { provider: session.model.provider, id: session.model.id, api: session.model.api }
							: undefined;
					},
					get thinkingLevel() {
						return session.thinkingLevel;
					},
					get isStreaming() {
						return session.isStreaming;
					},
					prompt: (text, opts) => session.prompt(text, opts as Parameters<AgentSession["prompt"]>[1]),
					abort: () => session.abort(),
					setActiveToolsByName: (names) => session.setActiveToolsByName(names),
					subscribe: (listener) =>
						session.subscribe((event) => listener(event as unknown as BtwSideSessionEvent)),
					dispose: () => session.dispose(),
				};
				return adapter;
			},
		});
		return bridge;
	}

	async function createGuardedSideSession(
		ctx: ExtensionContext,
		getAccess: () => BtwAccess,
		seedThread: readonly BtwThreadItem[],
	): Promise<AgentSession | null> {
		const guarded = await loadBtwAccessGuard(ctx.cwd, getAccess);
		const resources = createBtwResourceLoader(ctx);
		resources.getExtensions = () => guarded;
		// Pi command-context getters stay live across the resource load above.
		const model = ctx.model;
		if (!model) return null;
		const sessionManager = SessionManager.inMemory(ctx.cwd);
		for (const message of convertToLlm(buildSeedMessages(ctx, seedThread))) {
			sessionManager.appendMessage(message);
		}
		const { session } = await createAgentSession({
			cwd: ctx.cwd,
			sessionManager,
			model,
			modelRuntime: parentModelRuntime(ctx),
			thinkingLevel: pi.getThinkingLevel() as SessionThinkingLevel,
			tools: btwTools("write"),
			resourceLoader: resources,
		});
		return session;
	}

	async function selectBtwOpenMode(ctx: ExtensionContext, hasHistory: boolean): Promise<"continue" | "fresh" | undefined> {
		if (!hasHistory || !ctx.hasUI) return "fresh";
		const choice = await ctx.ui.select("BTW side chat:", ["Continue previous conversation", "Start fresh"]);
		if (choice === "Continue previous conversation") return "continue";
		if (choice === "Start fresh") return "fresh";
		return undefined;
	}

	function restoreThread(ctx: ExtensionContext): void {
		if (!isNativeUiMode(ctx)) return;
		const thread: BtwThreadItem[] = [];
		const branch = ctx.sessionManager.getBranchMetadata();
		const lastResetIndex = branch.findLastIndex((entry) => entry.type === "custom" && entry.customType === BTW_RESET_TYPE);
		const active = new Set(branch.slice(lastResetIndex + 1)
			.filter(entry => entry.type === "custom" && entry.customType === BTW_ENTRY_TYPE).map(entry => entry.id));

		for (const entry of readHistoryEntries(ctx.sessionManager, "branch", reference => active.has(reference.id), {
			cacheAdmission: "bypass",
		})) {
			if (entry.type !== "custom" || entry.customType !== BTW_ENTRY_TYPE) {
				continue;
			}
			const item = entry.data as Partial<BtwThreadItem> | undefined;
			if (!item?.question || !item.answer) {
				continue;
			}
			thread.push({
				question: item.question,
				answer: item.answer,
				timestamp: typeof item.timestamp === "number" ? item.timestamp : Date.now(),
				provider: item.provider ?? "unknown",
				model: item.model ?? "unknown",
				thinkingLevel: item.thinkingLevel || "off",
				...(typeof item.thinking === "string" && item.thinking ? { thinking: item.thinking } : {}),
				...(Array.isArray(item.tools) && item.tools.length > 0 ? { tools: item.tools } : {}),
				...(typeof item.error === "string" && item.error ? { error: item.error } : {}),
			});
		}

		ensureNativeBridge(ctx).restoreThread(thread);
	}

	async function summarizeThread(ctx: ExtensionContext, items: readonly BtwThreadItem[]): Promise<string> {
		const model = ctx.model;
		if (!model) {
			throw new Error("No active model selected.");
		}

		const auth = await ctx.modelRegistry.getApiKeyAndHeaders(model);
		if (auth.ok === false) {
			throw new Error(auth.error);
		}

		const { session } = await createAgentSession({
			cwd: ctx.cwd,
			sessionManager: SessionManager.inMemory(ctx.cwd),
			model,
			modelRuntime: parentModelRuntime(ctx),
			thinkingLevel: "off",
			tools: [],
			resourceLoader: createBtwResourceLoader(ctx, [BTW_SUMMARY_PROMPT]),
		});

		try {
			await session.prompt(formatThread(items), { source: "extension" });
			const response = getLastAssistantMessage(session);
			if (!response) {
				throw new Error("Summary finished without a response.");
			}
			if (response.stopReason === "aborted") {
				throw new Error("Summary request was aborted.");
			}
			if (response.stopReason === "error") {
				throw new Error(response.errorMessage || "Summary request failed.");
			}

			return extractText(response.content) || "(No summary generated)";
		} finally {
			try {
				await session.abort();
			} catch {
				// Ignore abort errors during temporary session teardown.
			}
			session.dispose();
		}
	}

	pi.registerCommand("btw", {
		description: "Open a simple BTW side-chat popover. `/btw <text>` asks immediately, `/btw` opens the side thread.",
		handler: async (args, ctx) => {
			if (!isNativeUiMode(ctx)) {
				if (ctx.hasUI) ctx.ui.notify("/btw requires Metis Native TUI.", "warning");
				return;
			}
			const question = args.trim();
			const bridge = ensureNativeBridge(ctx);
			if (!question) {
				const mode = await selectBtwOpenMode(ctx, bridge.getState().thread.length > 0);
				if (mode === "continue") await bridge.open();
				else if (mode === "fresh") await bridge.open({ reset: true });
				return;
			}
			await bridge.open({ question });
		},
	});

	pi.on("session_start", (_event, ctx) => {
		restoreThread(ctx);
	});

	pi.on("session_tree", (_event, ctx) => {
		restoreThread(ctx);
	});

	pi.on("session_shutdown", async () => {
		const bridge = nativeBridge;
		nativeBridge = undefined;
		await bridge?.close({ reason: "session_shutdown" });
		bridge?.setBackend(undefined);
	});
}
