import { matchesDomainFilter, normalizeDomainFilters } from "./domain-filter-normalization.ts";
import { formatSearchResultsAsAnswer } from "./search-answer-formatting.ts";
import { createProviderCredential, fetchProviderJson } from "./search-http.ts";
import { normalizeSearchResultCount } from "./search-result-count-normalization.ts";
import type { SearchOptions, SearchResponse } from "./search-types.ts";
import { firstString } from "./utils.ts";

const BOCHA_SEARCH_URL = "https://api.bochaai.com/v1/web-search";
const SEARCH_TIMEOUT_MS = 60_000;

const credentials = createProviderCredential({
	provider: "Bocha",
	configKey: "bochaApiKey",
	envVar: "BOCHA_API_KEY",
	keyInstructions: "Create a key at https://open.bochaai.com/",
});

function mapFreshness(value: SearchOptions["recencyFilter"]): string {
	switch (value) {
		case "day": return "oneDay";
		case "week": return "oneWeek";
		case "month": return "oneMonth";
		case "year": return "oneYear";
		default: return "noLimit";
	}
}

function invalidResponse(message: string): Error {
	return new Error(`Bocha API returned invalid response: ${message}`);
}

function parseSearchResponse(value: unknown): { results: SearchResponse["results"] } {
	if (!value || typeof value !== "object" || Array.isArray(value)) throw invalidResponse("expected an object envelope");
	const envelope = value as Record<string, unknown>;
	if (envelope.code !== undefined && Number(envelope.code) !== 200) {
		throw invalidResponse(`code ${String(envelope.code)}: ${firstString(envelope.msg) ?? "unknown error"}`);
	}
	const data = envelope.data;
	const pages = (typeof data === "object" && data !== null && !Array.isArray(data))
		? (data as Record<string, unknown>).webPages
		: undefined;
	const items = (typeof pages === "object" && pages !== null && !Array.isArray(pages))
		? (pages as Record<string, unknown>).value
		: undefined;
	if (!Array.isArray(items)) throw invalidResponse("missing data.webPages.value array");
	const results: SearchResponse["results"] = [];
	for (const item of items) {
		if (!item || typeof item !== "object" || Array.isArray(item)) continue;
		const entry = item as Record<string, unknown>;
		const url = firstString(entry.url, entry.link, entry.href);
		if (!url) continue;
		const title = firstString(entry.title, entry.name) ?? url;
		const snippet = firstString(entry.summary, entry.snippet, entry.description, entry.content) ?? "";
		results.push({ title, url, snippet });
	}
	return { results };
}

export function isBochaAvailable(): boolean {
	return credentials.hasKey();
}

export async function searchWithBocha(query: string, options: SearchOptions = {}): Promise<SearchResponse> {
	const apiKey = await credentials.requireKey(options.signal);
	const numResults = normalizeSearchResultCount(options.numResults);
	const filters = normalizeDomainFilters(options.domainFilter);
	const parsed = await fetchProviderJson({
		query,
		url: BOCHA_SEARCH_URL,
		init: {
			method: "POST",
			headers: { Authorization: `Bearer ${apiKey}`, "Content-Type": "application/json", Accept: "application/json" },
			body: JSON.stringify({ query, count: numResults, freshness: mapFreshness(options.recencyFilter), summary: true }),
		},
		timeoutMs: SEARCH_TIMEOUT_MS,
		signal: options.signal,
		apiKey,
		errorLabel: "Bocha API",
		redactParseErrors: true,
		parse: parseSearchResponse,
	});
	const results = parsed.results.filter((result) => matchesDomainFilter(result.url, filters)).slice(0, numResults);
	return { answer: formatSearchResultsAsAnswer(results), results };
}
