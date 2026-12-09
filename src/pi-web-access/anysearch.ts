import type { ExtractedContent } from "./content.ts";
import { matchesDomainFilter, normalizeDomainFilters } from "./domain-filter-normalization.ts";
import { formatSearchResultsAsAnswer } from "./search-answer-formatting.ts";
import { createProviderCredential, fetchProviderJson } from "./search-http.ts";
import { normalizeSearchResultCount } from "./search-result-count-normalization.ts";
import { SearchUnsupportedFilterError, type SearchOptions, type SearchResponse } from "./search-types.ts";

const ANYSEARCH_API_URL = "https://api.anysearch.com/v1/search";
const SEARCH_TIMEOUT_MS = 30_000;

interface AnySearchResult {
	title: string;
	url: string;
	snippet: string;
	content: string;
}

interface AnySearchSearchOptions extends SearchOptions {
	includeContent?: boolean;
}

const credentials = createProviderCredential({
	provider: "AnySearch",
	configKey: "anysearchApiKey",
	envVar: "ANYSEARCH_API_KEY",
});

function invalidResponse(message: string): Error {
	return new Error(`AnySearch API returned invalid response: ${message}`);
}

function parseResponse(value: unknown): AnySearchResult[] {
	if (!value || typeof value !== "object" || Array.isArray(value)) {
		throw invalidResponse("expected an object envelope");
	}
	const envelope = value as Record<string, unknown>;
	if (envelope.code !== 0) throw invalidResponse("expected code 0");
	if (!envelope.data || typeof envelope.data !== "object" || Array.isArray(envelope.data)) {
		throw invalidResponse("expected data object");
	}
	const data = envelope.data as Record<string, unknown>;
	if (!Array.isArray(data.results)) throw invalidResponse("expected data.results array");
	if (!data.metadata || typeof data.metadata !== "object" || Array.isArray(data.metadata)) {
		throw invalidResponse("expected data.metadata object");
	}

	const results: AnySearchResult[] = [];
	for (const [index, value] of data.results.entries()) {
		if (!value || typeof value !== "object" || Array.isArray(value)) {
			throw invalidResponse(`expected data.results[${index}] object`);
		}
		const result = value as Record<string, unknown>;
		const { title, url, snippet, content } = result;
		if (typeof title !== "string") throw invalidResponse(`expected data.results[${index}].title string`);
		if (typeof url !== "string") throw invalidResponse(`expected data.results[${index}].url string`);
		if (typeof snippet !== "string") throw invalidResponse(`expected data.results[${index}].snippet string`);
		if (content !== undefined && content !== null && typeof content !== "string") {
			throw invalidResponse(`expected data.results[${index}].content string`);
		}
		if (!url) throw invalidResponse(`expected data.results[${index}].url to be non-empty`);
		results.push({ title, url, snippet, content: typeof content === "string" ? content : "" });
	}

	return results;
}

export function isAnySearchAvailable(): boolean {
	return true;
}

export async function searchWithAnySearch(query: string, options: AnySearchSearchOptions = {}): Promise<SearchResponse> {
	if (options.recencyFilter) throw new SearchUnsupportedFilterError("AnySearch search adapter does not support recencyFilter");
	const apiKey = await credentials.resolveKey(options.signal);
	const numResults = normalizeSearchResultCount(options.numResults);
	const filters = normalizeDomainFilters(options.domainFilter);
	const hasDomains = filters.include.length > 0 || filters.exclude.length > 0;
	const data = await fetchProviderJson({
		query,
		url: ANYSEARCH_API_URL,
		init: {
			method: "POST",
			headers: {
				...(apiKey ? { Authorization: `Bearer ${apiKey}` } : {}),
				"Content-Type": "application/json",
			},
			body: JSON.stringify({ query, max_results: hasDomains ? 20 : numResults }),
		},
		timeoutMs: SEARCH_TIMEOUT_MS,
		signal: options.signal,
		apiKey,
		errorLabel: "AnySearch API",
		parse: parseResponse,
	});
	const retained = data.filter(result => matchesDomainFilter(result.url, filters)).slice(0, numResults);
	const results = retained.map((result) => ({
		title: result.title,
		url: result.url,
		snippet: result.snippet,
	}));
	const mapped: SearchResponse = { answer: formatSearchResultsAsAnswer(results), results };
	if (options.includeContent) {
		const inlineContent: ExtractedContent[] = retained
			.filter(result => result.content.length > 0)
			.map(result => ({ url: result.url, title: result.title, content: result.content, error: null }));
		if (inlineContent.length > 0) mapped.inlineContent = inlineContent;
	}
	return mapped;
}
