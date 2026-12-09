import { buildSiteFilteredQuery, matchesDomainFilter, normalizeDomainFilters } from "./domain-filter-normalization.ts";
import { formatSearchResultsAsAnswer } from "./search-answer-formatting.ts";
import { createProviderCredential, fetchProviderJson } from "./search-http.ts";
import { normalizeSearchResultCount } from "./search-result-count-normalization.ts";
import type { SearchOptions, SearchResponse } from "./search-types.ts";
import { GOOGLE_RECENCY_TBS } from "./utils.ts";

const SERPER_SEARCH_URL = "https://google.serper.dev/search";
const SEARCH_TIMEOUT_MS = 60_000;

interface SerperResult {
	title?: unknown;
	link?: unknown;
	snippet?: unknown;
}

const credentials = createProviderCredential({
	provider: "Serper",
	configKey: "serperApiKey",
	envVar: "SERPER_API_KEY",
	keyInstructions: "Get a key at https://serper.dev",
});

function invalidResponse(message: string): Error {
	return new Error(`Serper API returned invalid response: ${message}`);
}

function parseResponse(value: unknown): SerperResult[] {
	if (!value || typeof value !== "object" || Array.isArray(value)) throw invalidResponse("expected an object envelope");
	const envelope = value as Record<string, unknown>;
	if (!Array.isArray(envelope.organic)) throw invalidResponse("expected organic array");
	return envelope.organic as SerperResult[];
}

export function isSerperAvailable(): boolean {
	return credentials.hasKey();
}

export async function searchWithSerper(query: string, options: SearchOptions = {}): Promise<SearchResponse> {
	const apiKey = await credentials.requireKey(options.signal);
	const numResults = normalizeSearchResultCount(options.numResults);
	const filters = normalizeDomainFilters(options.domainFilter);
	const requestCount = options.domainFilter?.length ? Math.min(20, numResults + 5) : numResults;
	const entries = await fetchProviderJson({
		query,
		url: SERPER_SEARCH_URL,
		init: {
			method: "POST",
			headers: { "X-API-KEY": apiKey, "Content-Type": "application/json", Accept: "application/json" },
			body: JSON.stringify({
				q: buildSiteFilteredQuery(query, filters),
				num: requestCount,
				...(options.recencyFilter ? { tbs: GOOGLE_RECENCY_TBS[options.recencyFilter] } : {}),
			}),
		},
		timeoutMs: SEARCH_TIMEOUT_MS,
		signal: options.signal,
		apiKey,
		errorLabel: "Serper API",
		credentialRedirects: { headers: ["X-API-KEY"] },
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
