import { webPreferencesPath } from "./config.ts";
import { hasCredentialSource, resolveCredential } from "./credential-source.ts";
import { matchesDomainFilter, normalizeDomain } from "./domain-filter-normalization.ts";
import { runMcpSearch } from "./mcp-search.ts";
import { formatSearchResultsAsAnswer } from "./search-answer-formatting.ts";
import { createProviderCredential, parseHttpUrl } from "./search-http.ts";
import { normalizeSearchResultCount } from "./search-result-count-normalization.ts";
import type { SearchOptions, SearchResponse } from "./search-types.ts";

// GLM Coding Plan keys are issued per site, so the user picks the matching endpoint.
const MCP_URLS = {
	global: "https://api.z.ai/api/mcp/web_search_prime/mcp",
	china: "https://open.bigmodel.cn/api/mcp/web_search_prime/mcp",
} as const;
const RECENCY = { day: "oneDay", week: "oneWeek", month: "oneMonth", year: "oneYear" } as const;
const SEARCH_TIMEOUT_MS = 60_000;

const credentials = createProviderCredential({
	provider: "Z.ai",
	configKey: "zaiApiKey",
	envVar: "ZAI_API_KEY",
	cacheConfig: false,
});

function endpointUrl(config: Record<string, unknown>): string {
	const endpoint = config.zaiEndpoint ?? "global";
	if (endpoint !== "global" && endpoint !== "china") {
		throw new Error(`zaiEndpoint in ${webPreferencesPath()} must be "global" or "china"`);
	}
	return MCP_URLS[endpoint];
}

export function isZaiAvailable(): boolean {
	return hasCredentialSource({ provider: "Z.ai", configuredValue: credentials.loadConfig().zaiApiKey, environmentValue: process.env.ZAI_API_KEY });
}

function searchArguments(query: string, options: SearchOptions): Record<string, unknown> {
	if (!query.trim()) throw new Error("Z.ai search query must not be empty");
	const domains = (options.domainFilter ?? []).map((raw) => raw.trim()).filter(Boolean);
	if (domains.length > 1 || domains.some((raw) => raw.startsWith("-"))) {
		throw new Error("Z.ai domainFilter supports a single included domain");
	}
	const domain = domains[0] === undefined ? undefined : normalizeDomain(domains[0]);
	if (domain === null) throw new Error("Z.ai domain filter must contain a valid domain");
	return {
		search_query: query.trim(),
		...(options.recencyFilter ? { search_recency_filter: RECENCY[options.recencyFilter] } : {}),
		...(domain ? { search_domain_filter: domain } : {}),
	};
}

/** The tool returns its result list as JSON text, sometimes encoded twice. */
function parseResults(text: string, limit: number, domain: string | undefined): SearchResponse["results"] {
	let value: unknown = JSON.parse(text);
	if (typeof value === "string") value = JSON.parse(value);
	if (!Array.isArray(value)) throw new Error("Z.ai returned invalid response: expected a result list");
	const results: SearchResponse["results"] = [];
	const filters = { include: domain ? [domain] : [], exclude: [] };
	for (const entry of value) {
		if (!entry || typeof entry !== "object") continue;
		const { link, title, content } = entry as Record<string, unknown>;
		const url = parseHttpUrl(link);
		// The remote filter is undocumented, so enforce it locally too.
		if (!url || !matchesDomainFilter(url, filters)) continue;
		results.push({
			title: typeof title === "string" && title.trim() ? title.trim() : `Source ${results.length + 1}`,
			url: url.href,
			snippet: typeof content === "string" ? content : "",
		});
		if (results.length >= limit) break;
	}
	return results;
}

export async function searchWithZai(query: string, options: SearchOptions = {}): Promise<SearchResponse> {
	const config = credentials.loadConfig();
	const mcpUrl = endpointUrl(config);
	const args = searchArguments(query, options);
	const limit = normalizeSearchResultCount(options.numResults);
	return runMcpSearch({
		provider: "Z.ai",
		clientName: "pi-web-access-zai",
		mcpUrl,
		query,
		timeoutMs: SEARCH_TIMEOUT_MS,
		signal: options.signal,
		redactErrorLog: true,
		async resolveApiKey(signal) {
			const apiKey = await resolveCredential({ provider: "Z.ai", configuredValue: config.zaiApiKey, environmentValue: process.env.ZAI_API_KEY, signal });
			if (!apiKey) throw new Error("Z.ai API key not found. Set ZAI_API_KEY or zaiApiKey in web-search.json with a GLM Coding Plan key.");
			return apiKey;
		},
		httpErrorMessage: (code) => `Z.ai HTTP ${code} request failed; check your GLM Coding Plan key, zaiEndpoint and plan quota`,
		defaultErrorMessage: "Z.ai MCP request failed; check your connection and GLM Coding Plan key",
		passthroughErrorPattern: /^Z\.ai (search tool returned an error|returned invalid response:)/,
		async run(client, { signal, timeout }) {
			// The live China server lists `web_search_prime` while both sites document
			// `webSearchPrime`, so call whichever name this server exposes.
			const { tools } = await client.listTools(undefined, { signal, timeout });
			const toolName = tools.find((tool) => tool.name === "web_search_prime" || tool.name === "webSearchPrime")?.name;
			if (!toolName) throw new Error("Z.ai returned invalid response: web search tool not listed");
			const result = await client.callTool({ name: toolName, arguments: args }, undefined, { signal, timeout });
			if (result.isError) throw new Error("Z.ai search tool returned an error");
			const text = (Array.isArray(result.content) ? result.content : []).find((item) => item.type === "text" && typeof item.text === "string");
			if (!text) throw new Error("Z.ai returned invalid response: no search text");
			const results = parseResults(text.text as string, limit, args.search_domain_filter as string | undefined);
			return { answer: formatSearchResultsAsAnswer(results), results };
		},
	});
}
