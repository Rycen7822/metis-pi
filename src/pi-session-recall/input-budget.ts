import { createRequire } from "node:module";
import type { Api, Model } from "@earendil-works/pi-ai";
import { estimateTokens } from "@earendil-works/pi-coding-agent";
import modelEncodings from "tiktoken/model_to_encoding.json" with { type: "json" };
import { loadNativeAddon } from "../native-helper/addon.ts";
import { getSharedHelperClient, resolveServeIpcBinary, toWellFormedUtf8 } from "../native-helper/client.ts";

const encodings = new Map(Object.entries(modelEncodings));
const MAX_BPE_RUN = 8192;
// A BPE piece cannot be split at arbitrary UTF-16 offsets without changing its token count.
const MAX_HELPER_BATCH_UNITS = 32 * 1024;
const require = createRequire(import.meta.url);
type CounterName = "cl100k_base" | "o200k_base" | "pi-estimate";

export interface QueryInputBudget {
	name: CounterName;
	limit: number;
	unitsPerToken: number;
	/** Exact size in this counter's units, or a partial sum already above stopAfter. */
	measure(text: string, stopAfter?: number): Promise<number>;
	close?(): Promise<void> | void;
}

/** Budget Recall's single system and user messages. No tools, provider wrappers or billable usage. */
export async function queryInputBudget(model: Model<Api>, system: string, inputTokens: number, signal?: AbortSignal): Promise<QueryInputBudget> {
	const isOpenAI = model.provider === "openai" && (model.api === "openai-completions" || model.api === "openai-responses");
	const chatModel = /^(gpt-|chatgpt-|o[134]\b)/.test(model.id) && !model.id.includes("-instruct");
	const name = isOpenAI && chatModel ? encodings.get(model.id) : undefined;
	if (name !== "cl100k_base" && name !== "o200k_base") {
		const fixed = estimateTokens({ role: "system", content: system, timestamp: 0 });
		// Pi rounds each message's UTF-16 length up to a whole token at 4 units per token.
		return { name: "pi-estimate", limit: 4 * (inputTokens - fixed), unitsPerToken: 4, measure: async text => text.length };
	}

	// Plain chat framing reference, not a server usage receipt.
	const perMessage = model.id === "gpt-3.5-turbo-0301" ? 4 : 3;
	// Neither pre-tokenizer can join a newline to a following '[' or '#'. Keep trailing newlines on the left.
	const splitPieces = (text: string) => text.split(/(?<=\n\n)(?=\[|#)/u);
	const addon = loadNativeAddon();
	if (addon) {
		const encoderPath = require.resolve(`tiktoken/encoders/${name}.json`);
		const countSync = (texts: string[], stopAfter: number): number => {
			signal?.throwIfAborted();
			const raw = addon.countTokensJson(JSON.stringify({
				encoder_path: encoderPath,
				texts: texts.map(toWellFormedUtf8),
				...(Number.isFinite(stopAfter) ? { stop_after: stopAfter } : {}),
				max_bpe_run: MAX_BPE_RUN,
			}));
			return (JSON.parse(raw) as { total: number }).total;
		};
		try {
			const fixed = 3 + 2 * perMessage + countSync(["system", "user", system], Infinity);
			return {
				name,
				limit: inputTokens - fixed,
				unitsPerToken: 1,
				async measure(text, stopAfter = Infinity) {
					const pieces = splitPieces(text);
					if (text.length <= MAX_HELPER_BATCH_UNITS || pieces.length === 1) return countSync(pieces, stopAfter);
					let total = 0;
					let batch: string[] = [];
					let units = 0;
					for (const piece of pieces) {
						signal?.throwIfAborted();
						if (batch.length && units + piece.length > MAX_HELPER_BATCH_UNITS) {
							total += countSync(batch, stopAfter - total);
							if (total > stopAfter) return total;
							batch = [];
							units = 0;
						}
						batch.push(piece);
						units += piece.length;
					}
					return batch.length ? total + countSync(batch, stopAfter - total) : total;
				},
			};
		} catch {
			signal?.throwIfAborted();
		}
	}
	const helperBin = resolveServeIpcBinary();
	const sharedClient = helperBin ? getSharedHelperClient(helperBin) : undefined;
	if (sharedClient) {
		const encoderPath = require.resolve(`tiktoken/encoders/${name}.json`);
		const countBatch = async (texts: string[], stopAfter: number): Promise<number> => {
			const client = getSharedHelperClient(helperBin) ?? sharedClient;
			const response = await client.request<{ total: number }>("token_count", {
				encoder_path: encoderPath,
				texts: texts.map(toWellFormedUtf8),
				...(Number.isFinite(stopAfter) ? { stop_after: stopAfter } : {}),
				max_bpe_run: MAX_BPE_RUN,
			}, signal);
			return response.total;
		};
		try {
			const fixed = 3 + 2 * perMessage + await countBatch(["system", "user", system], Infinity);
			return {
				name,
				limit: inputTokens - fixed,
				unitsPerToken: 1,
				async measure(text, stopAfter = Infinity) {
					const pieces = splitPieces(text);
					if (text.length <= MAX_HELPER_BATCH_UNITS || pieces.length === 1) return countBatch(pieces, stopAfter);
					let total = 0;
					let batch: string[] = [];
					let units = 0;
					for (const piece of pieces) {
						signal?.throwIfAborted();
						if (batch.length && units + piece.length > MAX_HELPER_BATCH_UNITS) {
							total += await countBatch(batch, stopAfter - total);
							if (total > stopAfter) return total;
							batch = [];
							units = 0;
						}
						batch.push(piece);
						units += piece.length;
					}
					return batch.length ? total + await countBatch(batch, stopAfter - total) : total;
				},
			};
		} catch {
			signal?.throwIfAborted();
		}
	}

	const { get_encoding } = await import("tiktoken");
	const encoder = get_encoding(name);
	const length = (text: string) => {
		// WASM BPE on one giant run can take quadratic time on the host thread. UTF-8 bytes
		// upper-bound ordinary BPE tokens, so the exceptional case can underfill but never overfill.
		if (text.length > MAX_BPE_RUN) {
			for (const [run] of text.matchAll(/\S+|\s+/gu)) {
				if (run.length > MAX_BPE_RUN) return Buffer.byteLength(text, "utf8");
			}
		}
		return encoder.encode_ordinary(text).length;
	};
	const fixed = 3 + 2 * perMessage + length("system") + length("user") + length(system);
	return {
		name,
		limit: inputTokens - fixed,
		unitsPerToken: 1,
		async measure(text, stopAfter = Infinity) {
			let tokens = 0;
			for (const piece of splitPieces(text)) {
				signal?.throwIfAborted();
				tokens += length(piece);
				if (tokens > stopAfter) break;
			}
			return tokens;
		},
		close: () => encoder.free(),
	};
}
