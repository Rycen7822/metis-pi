import { isIP } from "node:net";
import { redactCredential } from "./credential-source.ts";
import { normalizeDomain } from "./domain-filter-normalization.ts";
import { runMcpSearch } from "./mcp-search.ts";
import { createProviderCredential } from "./search-http.ts";
import { normalizeSearchResultCount } from "./search-result-count-normalization.ts";
import type { SearchOptions, SearchResponse } from "./search-types.ts";

const MCP_URL = "https://agent-toolkit.app.baizhi.cloud/mcp";
const SEARCH_TIMEOUT_MS = 60_000;

const credentials = createProviderCredential({
	provider: "Baizhi",
	configKey: "baizhiApiKey",
	envVar: "BAIZHI_API_KEY",
	cacheConfig: false,
});

export function isBaizhiAvailable(): boolean {
	return credentials.hasKey();
}

function searchArguments(query: string, options: SearchOptions): Record<string, unknown> {
	if (!query.trim()) throw new Error("Baizhi search query must not be empty");
	const domains: string[] = [];
	const excludeDomains: string[] = [];
	for (const raw of options.domainFilter ?? []) {
		const bare = raw.trim().replace(/^-/, "").trim();
		const domain = isIP(bare) ? bare : normalizeDomain(raw);
		if (!domain) throw new Error("Baizhi domain filter must contain a valid domain");
		const target = raw.trim().startsWith("-") ? excludeDomains : domains;
		if (!target.includes(domain)) target.push(domain);
	}
	return {
		query: query.trim(),
		count: normalizeSearchResultCount(options.numResults),
		need_summary: false,
		// The published discovery contract defaults to month, not unrestricted time.
		time_range: options.recencyFilter ?? "month",
		...(domains.length || excludeDomains.length ? { filter: {
			...(domains.length ? { domains } : {}),
			...(excludeDomains.length ? { exclude_domains: excludeDomains } : {}),
		} } : {}),
	};
}

export async function searchWithBaizhi(query: string, options: SearchOptions = {}): Promise<SearchResponse> {
	const args = searchArguments(query, options);
	return runMcpSearch({
		provider: "Baizhi",
		clientName: "pi-web-access-baizhi",
		mcpUrl: MCP_URL,
		query,
		timeoutMs: SEARCH_TIMEOUT_MS,
		signal: options.signal,
		async resolveApiKey(signal) {
			const apiKey = await credentials.resolveKey(signal);
			if (!apiKey) throw new Error("Baizhi API key not found. Set BAIZHI_API_KEY or baizhiApiKey in web-search.json. Get your own key at https://agent-toolkit.app.baizhi.cloud/");
			return apiKey;
		},
		httpErrorMessage: (code) => `Baizhi HTTP ${code} request failed; check your API key, account and service status`,
		defaultErrorMessage: "Baizhi MCP request failed; check your connection, API key and account status",
		passthroughErrorPattern: /^Baizhi (search tool returned an error|returned invalid response:)/,
		async run(client, { signal, timeout, apiKey }) {
			const result = await client.callTool({ name: "websearch_search", arguments: args }, undefined, { signal, timeout });
			if (result.isError) throw new Error("Baizhi search tool returned an error");
			// The public discovery snapshot documents inputs but no outputSchema.
			// Preserve the MCP payload instead of guessing result item field names.
			const parts: string[] = [];
			if (result.structuredContent !== undefined) parts.push(JSON.stringify(result.structuredContent, null, 2));
			for (const item of Array.isArray(result.content) ? result.content : []) {
				if (item.type === "text" && typeof item.text === "string" && item.text.trim()) parts.push(item.text);
			}
			if (!parts.length) throw new Error("Baizhi returned invalid response: no search text or structured content");
			const answer = redactCredential(redactCredential(parts.join("\n\n"), apiKey), JSON.stringify(apiKey).slice(1, -1));
			return { answer, results: [] };
		},
	});
}
