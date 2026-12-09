import type { Client } from "@modelcontextprotocol/sdk/client/index.js";
import { activityMonitor } from "./activity.ts";
import { redactCredential } from "./credential-source.ts";
import { webFetch as fetch } from "./proxy-transport.ts";
import { SearchHttpError } from "./search-types.ts";

export interface McpSearchRunnerSpec<T> {
	provider: string;
	clientName: string;
	mcpUrl: string;
	query: string;
	timeoutMs: number;
	signal?: AbortSignal;
	resolveApiKey: (signal: AbortSignal) => Promise<string>;
	httpErrorMessage: (status: number) => string;
	defaultErrorMessage: string;
	passthroughErrorPattern: RegExp;
	redactErrorLog?: boolean;
	run: (client: Client, context: { signal: AbortSignal; timeout: number; apiKey: string }) => Promise<T>;
}

/** Fixed-origin, redirect-blocking StreamableHTTP MCP client runner with bounded cleanup and credential-safe errors. */
export async function runMcpSearch<T>(spec: McpSearchRunnerSpec<T>): Promise<T> {
	const timeoutSignal = AbortSignal.timeout(spec.timeoutMs);
	const signal = spec.signal ? AbortSignal.any([timeoutSignal, spec.signal]) : timeoutSignal;
	if (signal.aborted) throw new Error("Aborted");
	const apiKey = await spec.resolveApiKey(signal);
	let headers: Headers;
	try {
		headers = new Headers({ Authorization: `Bearer ${apiKey}` });
	} catch {
		throw new Error(`${spec.provider} credential resolution failed: invalid-header-value`);
	}
	const [{ Client: McpClient }, { StreamableHTTPClientTransport }] = await Promise.all([
		import("@modelcontextprotocol/sdk/client/index.js"),
		import("@modelcontextprotocol/sdk/client/streamableHttp.js"),
	]);
	let cleaningUp = false;
	const transport = new StreamableHTTPClientTransport(new URL(spec.mcpUrl), {
		requestInit: { headers },
		fetch: async (url, init) => {
			// Fixed endpoint, no redirects: neither credentials nor session IDs can
			// be forwarded to another origin (including MCP discovery redirects).
			if (String(url) !== spec.mcpUrl) throw new Error(`${spec.provider} endpoint changed unexpectedly`);
			const requestSignal = cleaningUp ? AbortSignal.timeout(1_500) : signal;
			return fetch(url, {
				...init,
				redirect: "error",
				signal: !cleaningUp && init?.signal ? AbortSignal.any([init.signal, requestSignal]) : requestSignal,
			});
		},
		reconnectionOptions: { maxRetries: 0, initialReconnectionDelay: 1_000, maxReconnectionDelay: 1_000, reconnectionDelayGrowFactor: 1 },
	});
	const client = new McpClient({ name: spec.clientName, version: "1.0.0" });
	const activityId = activityMonitor.logStart({ type: "api", query: spec.query });
	try {
		await client.connect(transport, { signal, timeout: spec.timeoutMs });
		const result = await spec.run(client, { signal, timeout: spec.timeoutMs, apiKey });
		activityMonitor.logComplete(activityId, 200);
		return result;
	} catch (err) {
		let message: string;
		let httpStatus: number | undefined;
		if (spec.signal?.aborted) message = "Aborted";
		else if (timeoutSignal.aborted) message = `${spec.provider} request timed out after ${Math.round(spec.timeoutMs / 1000)}s`;
		else {
			const code = err && typeof err === "object" && "code" in err ? err.code : undefined;
			if (typeof code === "number" && Number.isInteger(code) && code >= 400 && code <= 599) httpStatus = code;
			// Never expose remote HTTP/JSON-RPC bodies or nested SDK errors: they
			// can echo credentials in plain, encoded or transformed form.
			message = httpStatus !== undefined
				? spec.httpErrorMessage(httpStatus)
				: err instanceof TypeError ? `${spec.provider} network request failed`
				: err instanceof SyntaxError || code === -32700 || code === -32602 ? `${spec.provider} returned invalid response`
				: err instanceof Error && spec.passthroughErrorPattern.test(err.message) ? err.message
				: spec.defaultErrorMessage;
		}
		activityMonitor.logError(activityId, spec.redactErrorLog ? redactCredential(message, apiKey) : message);
		throw httpStatus === undefined ? new Error(message) : new SearchHttpError(httpStatus, message);
	} finally {
		cleaningUp = true;
		// Best effort, separately bounded DELETE; always close the local streams.
		try { await transport.terminateSession(); } catch { /* Server may not support DELETE. */ }
		await client.close();
	}
}
