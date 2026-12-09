import { buildSiteFilteredQuery, matchesDomainFilter, normalizeDomainFilters } from "./domain-filter-normalization.ts";
import { formatSearchResultsAsAnswer } from "./search-answer-formatting.ts";
import { createProviderCredential, fetchProviderJson } from "./search-http.ts";
import { normalizeSearchResultCount } from "./search-result-count-normalization.ts";
import type { SearchOptions, SearchResponse } from "./search-types.ts";
import { GOOGLE_RECENCY_TBS } from "./utils.ts";

const SERPAPI_SEARCH_URL = "https://serpapi.com/search.json";
const SEARCH_TIMEOUT_MS = 60_000;

interface SerpApiOrganicResult {
	title?: unknown;
	link?: unknown;
	snippet?: unknown;
}

const credentials = createProviderCredential({
	provider: "SerpApi",
	configKey: "serpapiApiKey",
	envVar: "SERPAPI_KEY",
	keyInstructions: "Get a key at https://serpapi.com/manage-api-key",
});

function invalidResponse(message: string): Error {
	return new Error(`SerpApi returned invalid response: ${message}`);
}

function parseResponse(value: unknown): SerpApiOrganicResult[] {
	if (!value || typeof value !== "object" || Array.isArray(value)) throw invalidResponse("expected an object envelope");
	const envelope = value as Record<string, unknown>;
	if (typeof envelope.error === "string" && envelope.error.trim()) throw invalidResponse(envelope.error.trim());
	if (!Array.isArray(envelope.organic_results)) throw invalidResponse("expected organic_results array");
	return envelope.organic_results as SerpApiOrganicResult[];
}

export function isSerpApiAvailable(): boolean {
	return credentials.hasKey();
}

export async function searchWithSerpApi(query: string, options: SearchOptions = {}): Promise<SearchResponse> {
	const apiKey = await credentials.requireKey(options.signal);
	const numResults = normalizeSearchResultCount(options.numResults);
	const filters = normalizeDomainFilters(options.domainFilter);
	const requestCount = options.domainFilter?.length ? Math.min(20, numResults + 5) : numResults;
	const url = new URL(SERPAPI_SEARCH_URL);
	url.searchParams.set("engine", "google");
	url.searchParams.set("q", buildSiteFilteredQuery(query, filters));
	url.searchParams.set("api_key", apiKey);
	url.searchParams.set("num", String(requestCount));
	if (options.recencyFilter) url.searchParams.set("tbs", GOOGLE_RECENCY_TBS[options.recencyFilter]);
	const entries = await fetchProviderJson({
		query,
		url: url.toString(),
		init: { headers: { Accept: "application/json" } },
		timeoutMs: SEARCH_TIMEOUT_MS,
		signal: options.signal,
		apiKey,
		errorLabel: "SerpApi",
		timeoutMessage: `SerpApi request timed out after ${Math.round(SEARCH_TIMEOUT_MS / 1000)}s`,
		credentialRedirects: { queryParameters: ["api_key"] },
		parse: parseResponse,
	});
	const results: SearchResponse["results"] = [];
	for (const entry of entries) {
		if (!entry || typeof entry !== "object") continue;
		if (typeof entry.link !== "string" || !entry.link) continue;
		if (!matchesDomainFilter(entry.link, filters)) continue;
		results.push({
			title: typeof entry.title === "string" && entry.title.trim() ? entry.title.trim() : `Source ${results.length + 1}`,
			url: entry.link,
			snippet: typeof entry.snippet === "string" ? entry.snippet : "",
		});
		if (results.length >= numResults) break;
	}
	return { answer: formatSearchResultsAsAnswer(results), results };
}
