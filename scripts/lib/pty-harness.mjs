import assert from "node:assert/strict";
import { execFileSync } from "node:child_process";
import http from "node:http";
import { setTimeout as delay } from "node:timers/promises";

export const toolCall = (id, name, args, index = 0) => ({
	index, id, type: "function", function: { name, arguments: JSON.stringify(args) },
});

export const messageText = (msg) =>
	typeof msg?.content === "string" ? msg.content : (msg?.content ?? []).map((p) => p?.text ?? "").join("\n");

export const sgrMouse = (button, x, y, release = false) => `\x1b[<${button};${x};${y}${release ? "m" : "M"}`;
export const hexBytes = (str) => [...Buffer.from(str, "utf8")].map((b) => b.toString(16).padStart(2, "0"));

export function createMockOpenAIServer({
	models,
	defaultModel,
	completionId,
	unexpectedMessage,
	stickyErrors = false,
	reasoningChunkSize = 64,
	reasoningIntervalMs = 40,
	reasoningPostDelayMs = 0,
	toolCallDelayMs = 100,
	streamedChunkSize = 4,
	streamedIntervalMs = 80,
	finishDelayMs = 80,
}) {
	let lastRequest;
	let retryResponse;
	const responses = [];
	const unexpectedRequests = [];

	const server = http.createServer((req, res) => {
		if (req.url?.startsWith("/v1/models")) {
			res.writeHead(200, { "content-type": "application/json" });
			res.end(JSON.stringify({
				object: "list",
				data: models.map((id) => ({ id, object: "model" })),
			}));
			return;
		}
		if (req.method !== "POST" || !req.url?.startsWith("/v1/chat/completions")) {
			res.writeHead(404).end("{}");
			return;
		}
		let body = "";
		req.on("data", (chunk) => { body += chunk; });
		req.on("end", async () => {
			let parsed = {};
			try { parsed = JSON.parse(body); } catch { }
			lastRequest = parsed;
			const planned = responses.shift() ?? (stickyErrors ? retryResponse : undefined);
			if (!planned) unexpectedRequests.push(parsed);
			if (!planned || planned.error) {
				if (stickyErrors) retryResponse = planned;
				res.writeHead(500, { "content-type": "application/json" });
				res.end(JSON.stringify({ error: { message: planned?.error ?? unexpectedMessage } }));
				return;
			}
			let closed = false;
			res.on("close", () => { if (!res.writableEnded) closed = true; });
			res.writeHead(200, { "content-type": "text/event-stream", "cache-control": "no-cache" });
			const base = {
				id: completionId, object: "chat.completion.chunk", created: 1,
				model: parsed.model || defaultModel,
			};
			const usage = {
				prompt_tokens: 1200, completion_tokens: 80, total_tokens: 1280,
				prompt_tokens_details: { cached_tokens: 1000 },
			};
			const send = (obj) => { if (!closed && !res.writableEnded) res.write(`data: ${JSON.stringify(obj)}\n\n`); };
			const chunk = (delta, finish_reason = null) => send({ ...base, choices: [{ index: 0, delta, finish_reason }] });
			const finish = (reason) => {
				if (closed || res.writableEnded) return;
				chunk({}, reason);
				send({ ...base, choices: [], usage });
				res.end("data: [DONE]\n\n");
			};
			const streamField = async (field, text, size, interval) => {
				for (let off = 0; off < text.length; off += size) {
					if (closed) return;
					if (interval > 0) await delay(interval);
					if (closed) return;
					chunk({ [field]: text.slice(off, off + size) });
				}
			};
			if (planned.reasoning) {
				await streamField("reasoning_content", planned.reasoning, planned.reasoningChunkSize ?? reasoningChunkSize, reasoningIntervalMs);
				if (reasoningPostDelayMs > 0) await delay(reasoningPostDelayMs);
			}
			if (planned.calls) {
				chunk({ role: "assistant", tool_calls: planned.calls });
				await delay(toolCallDelayMs);
				finish("tool_calls");
				return;
			}
			chunk({ role: "assistant", content: "" });
			const size = planned.chunkSize ?? (planned.streamed ? streamedChunkSize : Math.max(1, planned.text.length));
			const interval = planned.intervalMs ?? (planned.streamed ? streamedIntervalMs : 0);
			await streamField("content", planned.text, size, interval);
			await delay(finishDelayMs);
			finish("stop");
		});
	});

	return {
		server,
		responses,
		unexpectedRequests,
		getLastRequest: () => lastRequest,
		lastUserText: () => messageText(lastRequest?.messages?.findLast((m) => m?.role === "user")),
		clearRetryResponse: () => { retryResponse = undefined; },
		async listen() {
			await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
			return server.address().port;
		},
	};
}

export function createTmuxHarness({ session, env, scrollbackLines, defaultPollMs = 150, failSliceChars }) {
	let started = false;
	const tmux = (args, opts = {}) =>
		execFileSync("tmux", ["-L", session, ...args], env ? { env, ...opts } : opts);
	const capture = (styled = false) => {
		try {
			const args = ["capture-pane", "-p", ...(styled ? ["-e"] : []), "-t", session];
			if (scrollbackLines) args.push("-S", `-${scrollbackLines}`);
			return tmux(args, { encoding: "utf8" });
		} catch {
			return "";
		}
	};
	const sendKeys = (keys) => tmux(["send-keys", "-t", session, ...keys]);
	const type = (text) => sendKeys(["-l", text]);
	const sendRaw = (seq) => sendKeys(["-H", ...hexBytes(seq)]);
	const waitUntil = async (check, timeoutMs, label, intervalMs = defaultPollMs) => {
		const start = Date.now();
		for (;;) {
			const frame = capture();
			const found = check(frame);
			if (found !== undefined) return found;
			if (Date.now() - start > timeoutMs) {
				const tail = failSliceChars ? frame.slice(-failSliceChars) : frame;
				assert.fail(`timeout waiting for ${label}:\n${tail}`);
			}
			await delay(intervalMs);
		}
	};
	const waitFor = (pattern, timeoutMs, label) =>
		waitUntil((frame) => (pattern.test(frame) ? frame : undefined), timeoutMs, label);
	const startSession = (workspace, shellCommand) => {
		if (started) {
			try { tmux(["kill-session", "-t", session], { stdio: "pipe" }); } catch { }
		}
		const args = ["new-session", "-d", "-s", session, "-x", "120", "-y", "35", "-c", workspace];
		if (shellCommand) args.push(shellCommand);
		tmux(args);
		tmux(["set-option", "-s", "exit-empty", "off"]);
		tmux(["set-option", "-g", "mouse", "on"]);
		tmux(["set-option", "-g", "extended-keys", "on"]);
		tmux(["set-option", "-g", "set-clipboard", "off"]);
		tmux(["set-option", "-g", "allow-passthrough", "off"]);
		started = true;
	};
	return { tmux, capture, sendKeys, type, sendRaw, waitUntil, waitFor, startSession };
}
