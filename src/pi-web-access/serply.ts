import { buildSiteFilteredQuery, matchesDomainFilter, normalizeDomainFilters } from "./domain-filter-normalization.ts";
import { formatSearchResultsAsAnswer } from "./search-answer-formatting.ts";
import { createProviderCredential, fetchProviderJson, parseHttpUrl } from "./search-http.ts";
import { normalizeSearchResultCount } from "./search-result-count-normalization.ts";
import type { SearchOptions, SearchResponse } from "./search-types.ts";
import { GOOGLE_RECENCY_TBS } from "./utils.ts";

const SERPLY_SEARCH_URL = "https://api.serply.io/v1/search";
const SEARCH_TIMEOUT_MS = 60_000;

interface SerplyOrganicResult {
	title?: unknown;
	link?: unknown;
	description?: unknown;
}

const credentials = createProviderCredential({
	provider: "Serply",
	configKey: "serplyApiKey",
	envVar: "SERPLY_API_KEY",
	keyInstructions: "Get a key at https://serply.io",
});

function invalidResponse(message: string): Error {
	return new Error(`Serply returned invalid response: ${message}`);
}

function parseResponse(value: unknown): SerplyOrganicResult[] {
	if (!value || typeof value !== "object" || Array.isArray(value)) throw invalidResponse("expected an object envelope");
	const envelope = value as Record<string, unknown>;
	if (typeof envelope.detail === "string" && envelope.detail.trim()) throw invalidResponse(envelope.detail.trim());
	if (!Array.isArray(envelope.results)) throw invalidResponse("expected results array");
	return envelope.results as SerplyOrganicResult[];
}

export function isSerplyAvailable(): boolean {
	return credentials.hasKey();
}

export async function searchWithSerply(query: string, options: SearchOptions = {}): Promise<SearchResponse> {
	const apiKey = await credentials.requireKey(options.signal);
	const numResults = normalizeSearchResultCount(options.numResults);
	const filters = normalizeDomainFilters(options.domainFilter);
	const requestCount = options.domainFilter?.length ? Math.min(20, numResults + 5) : numResults;
	const url = new URL(SERPLY_SEARCH_URL);
	url.searchParams.set("q", buildSiteFilteredQuery(query, filters));
	url.searchParams.set("num", String(requestCount));
	if (options.recencyFilter) url.searchParams.set("tbs", GOOGLE_RECENCY_TBS[options.recencyFilter]);
	const entries = await fetchProviderJson({
		query,
		url: String(url),
		init: { headers: { Accept: "application/json", "X-Api-Key": apiKey } },
		timeoutMs: SEARCH_TIMEOUT_MS,
		signal: options.signal,
		apiKey,
		errorLabel: "Serply",
		timeoutMessage: `Serply request timed out after ${Math.round(SEARCH_TIMEOUT_MS / 1000)}s`,
		credentialRedirects: { headers: ["X-Api-Key"] },
		parse: parseResponse,
	});
	const results: SearchResponse["results"] = [];
	for (const entry of entries) {
		if (!entry || typeof entry !== "object") continue;
		const resultUrl = parseHttpUrl(entry.link);
		if (!resultUrl || !matchesDomainFilter(resultUrl, filters)) continue;
		results.push({
			title: typeof entry.title === "string" && entry.title.trim() ? entry.title.trim() : `Source ${results.length + 1}`,
			url: resultUrl.href,
			snippet: typeof entry.description === "string" ? entry.description : "",
		});
		if (results.length >= numResults) break;
	}
	return { answer: formatSearchResultsAsAnswer(results), results };
}
