import { buildSiteFilteredQuery, matchesDomainFilter, normalizeDomainFilters } from "./domain-filter-normalization.ts";
import { formatSearchResultsAsAnswer } from "./search-answer-formatting.ts";
import { createProviderCredential, fetchProviderJson } from "./search-http.ts";
import { normalizeSearchResultCount } from "./search-result-count-normalization.ts";
import type { SearchOptions, SearchResponse } from "./search-types.ts";
import { GOOGLE_RECENCY_TBS } from "./utils.ts";

const SERPBASE_API_URL = "https://api.serpbase.dev/google/search";
const SEARCH_TIMEOUT_MS = 60_000;

interface SerpBaseOrganicResult {
	title?: unknown;
	link?: unknown;
	url?: unknown;
	snippet?: unknown;
	description?: unknown;
}

interface SerpBaseResponse {
	organic_results?: SerpBaseOrganicResult[];
	organic?: SerpBaseOrganicResult[];
	results?: SerpBaseOrganicResult[];
	status?: unknown;
	error?: unknown;
	message?: unknown;
}

const credentials = createProviderCredential({
	provider: "SerpBase",
	configKey: "serpbaseApiKey",
	envVar: "SERPBASE_API_KEY",
	keyInstructions: "Get a key at https://serpbase.dev",
});

function invalidResponse(message: string): Error {
	return new Error(`SerpBase API returned invalid response: ${message}`);
}

function parseResponse(value: unknown): SerpBaseOrganicResult[] {
	if (!value || typeof value !== "object" || Array.isArray(value)) throw invalidResponse("expected an object envelope");
	const envelope = value as SerpBaseResponse;
	if (typeof envelope.error === "string" && envelope.error.trim()) {
		const suffix = typeof envelope.status === "number" || typeof envelope.status === "string" ? ` (status ${envelope.status})` : "";
		throw invalidResponse(`${envelope.error}${suffix}`);
	}
	const organic = envelope.organic_results ?? envelope.organic ?? envelope.results;
	if (!Array.isArray(organic)) throw invalidResponse("expected organic_results array");
	return organic;
}

export function isSerpBaseAvailable(): boolean {
	return credentials.hasKey();
}

export async function searchWithSerpBase(query: string, options: SearchOptions = {}): Promise<SearchResponse> {
	const apiKey = await credentials.requireKey(options.signal);
	const numResults = normalizeSearchResultCount(options.numResults);
	const filters = normalizeDomainFilters(options.domainFilter);
	const url = new URL(SERPBASE_API_URL);
	url.searchParams.set("q", buildSiteFilteredQuery(query, filters));
	// SerpBase's Google Search endpoint authenticates with an `api_key` query parameter.
	url.searchParams.set("api_key", apiKey);
	url.searchParams.set("num", String(numResults));
	if (options.recencyFilter && GOOGLE_RECENCY_TBS[options.recencyFilter]) url.searchParams.set("tbs", GOOGLE_RECENCY_TBS[options.recencyFilter]);
	const data = await fetchProviderJson({
		query,
		url: url.toString(),
		init: { headers: { Accept: "application/json" } },
		timeoutMs: SEARCH_TIMEOUT_MS,
		signal: options.signal,
		apiKey,
		errorLabel: "SerpBase API",
		timeoutMessage: "SerpBase request timed out after 60s",
		credentialRedirects: { queryParameters: ["api_key"] },
		logHttpErrorAsComplete: true,
		treatNonTimeoutAbortAsAborted: true,
		parse: parseResponse,
	});
	const results: SearchResponse["results"] = [];
	for (const item of data) {
		if (!item || typeof item !== "object") continue;
		const resultUrl = typeof item.link === "string" ? item.link : typeof item.url === "string" ? item.url : "";
		if (!resultUrl || !matchesDomainFilter(resultUrl, filters)) continue;
		results.push({
			title: typeof item.title === "string" && item.title.trim() ? item.title : `Source ${results.length + 1}`,
			url: resultUrl,
			snippet: typeof item.snippet === "string" ? item.snippet : typeof item.description === "string" ? item.description : "",
		});
		if (results.length >= numResults) break;
	}
	return { answer: formatSearchResultsAsAnswer(results), results };
}
