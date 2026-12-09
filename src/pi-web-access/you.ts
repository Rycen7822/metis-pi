import { normalizeDomainFilters } from "./domain-filter-normalization.ts";
import { formatSearchResultsAsAnswer } from "./search-answer-formatting.ts";
import { createProviderCredential, fetchProviderJson, parseHttpUrl } from "./search-http.ts";
import { normalizeSearchResultCount } from "./search-result-count-normalization.ts";
import type { SearchOptions, SearchResponse } from "./search-types.ts";

const YOU_SEARCH_URL = "https://ydc-index.io/v1/search";
const SEARCH_TIMEOUT_MS = 60_000;

const credentials = createProviderCredential({
	provider: "You.com",
	configKey: "youApiKey",
	envVar: "YDC_API_KEY",
	keyInstructions: "Get a key at https://you.com/platform/api-keys",
});

function mapDomainFilter(domainFilter: string[] | undefined): { include_domains?: string[]; exclude_domains?: string[] } {
	const { include: include_domains, exclude: exclude_domains } = normalizeDomainFilters(domainFilter);
	return {
		...(include_domains.length > 0 ? { include_domains } : {}),
		...(exclude_domains.length > 0 ? { exclude_domains } : {}),
	};
}

function parseWebResults(value: unknown): unknown[] {
	const results = value && typeof value === "object" ? (value as { results?: unknown }).results : undefined;
	const web = results && typeof results === "object" ? (results as { web?: unknown }).web : undefined;
	if (!Array.isArray(web)) throw new Error("You.com returned invalid response: expected results.web array");
	return web;
}

export function isYouAvailable(): boolean {
	return credentials.hasKey();
}

export async function searchWithYou(query: string, options: SearchOptions = {}): Promise<SearchResponse> {
	const apiKey = await credentials.requireKey(options.signal);
	const numResults = normalizeSearchResultCount(options.numResults);
	const entries = await fetchProviderJson({
		query,
		url: YOU_SEARCH_URL,
		init: {
			method: "POST",
			headers: { Accept: "application/json", "Content-Type": "application/json", "X-API-Key": apiKey },
			body: JSON.stringify({
				query,
				count: numResults,
				...(options.recencyFilter ? { freshness: options.recencyFilter } : {}),
				...mapDomainFilter(options.domainFilter),
			}),
		},
		timeoutMs: SEARCH_TIMEOUT_MS,
		signal: options.signal,
		apiKey,
		errorLabel: "You.com",
		timeoutMessage: `You.com request timed out after ${Math.round(SEARCH_TIMEOUT_MS / 1000)}s`,
		credentialRedirects: { headers: ["X-API-Key"] },
		parse: parseWebResults,
	});
	const results: SearchResponse["results"] = [];
	for (const entry of entries) {
		if (!entry || typeof entry !== "object") continue;
		const { url, title, description, snippets } = entry as Record<string, unknown>;
		const resultUrl = parseHttpUrl(url);
		if (!resultUrl) continue;
		const snippet = typeof description === "string" && description.trim()
			? description
			: Array.isArray(snippets) && typeof snippets[0] === "string" ? snippets[0] : "";
		results.push({
			title: typeof title === "string" && title.trim() ? title.trim() : `Source ${results.length + 1}`,
			url: resultUrl.href,
			snippet,
		});
		if (results.length >= numResults) break;
	}
	return { answer: formatSearchResultsAsAnswer(results), results };
}
