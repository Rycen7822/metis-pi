import type { ExtractedContent } from "./content.ts";
import { matchesDomainFilter, normalizeDomainFilters } from "./domain-filter-normalization.ts";
import { formatSearchResultsAsAnswer, normalizeSearchText } from "./search-answer-formatting.ts";
import { createProviderCredential, fetchProviderJson, recencyToStartDate } from "./search-http.ts";
import { normalizeSearchResultCount } from "./search-result-count-normalization.ts";
import type { SearchOptions, SearchResponse } from "./search-types.ts";

const VALYU_SEARCH_URL = "https://api.valyu.ai/v1/search";
const SEARCH_TIMEOUT_MS = 60_000;
const MAX_SNIPPET_CHARS = 2_500;
const MAX_CONTENT_CHARS = 4_000;

interface ValyuResult {
	title?: unknown;
	url?: unknown;
	description?: unknown;
	content?: unknown;
}

const credentials = createProviderCredential({
	provider: "Valyu",
	configKey: "valyuApiKey",
	envVar: "VALYU_API_KEY",
	keyInstructions: "Get a key at https://platform.valyu.ai",
});

function mapDomainFilter(domains: ReturnType<typeof normalizeDomainFilters>): { included_sources?: string[]; excluded_sources?: string[] } {
	const { include: included_sources, exclude: excluded_sources } = domains;
	return {
		...(included_sources.length > 0 ? { included_sources } : {}),
		...(excluded_sources.length > 0 ? { excluded_sources } : {}),
	};
}

function invalidResponse(message: string): Error {
	return new Error(`Valyu API returned invalid response: ${message}`);
}

function parseResponse(value: unknown): ValyuResult[] {
	if (!value || typeof value !== "object" || Array.isArray(value)) throw invalidResponse("expected an object envelope");
	const envelope = value as Record<string, unknown>;
	if (envelope.success !== true) throw invalidResponse("expected success true");
	if (!Array.isArray(envelope.results)) throw invalidResponse("expected results array");
	return envelope.results as ValyuResult[];
}

export function isValyuAvailable(): boolean {
	return credentials.hasKey();
}

export async function searchWithValyu(query: string, options: SearchOptions & { includeContent?: boolean } = {}): Promise<SearchResponse> {
	const apiKey = await credentials.requireKey(options.signal);
	const numResults = normalizeSearchResultCount(options.numResults);
	const domains = normalizeDomainFilters(options.domainFilter);
	const startDate = recencyToStartDate(options.recencyFilter);
	const entries = await fetchProviderJson({
		query,
		url: VALYU_SEARCH_URL,
		init: {
			method: "POST",
			headers: { "x-api-key": apiKey, "Content-Type": "application/json", Accept: "application/json" },
			body: JSON.stringify({ query, max_num_results: numResults, ...mapDomainFilter(domains), ...(startDate ? { start_date: startDate } : {}) }),
		},
		timeoutMs: SEARCH_TIMEOUT_MS,
		signal: options.signal,
		apiKey,
		errorLabel: "Valyu API",
		credentialRedirects: { headers: ["x-api-key"] },
		parse: parseResponse,
	});
	const results: SearchResponse["results"] = [];
	const inlineContent: ExtractedContent[] = [];
	for (const entry of entries) {
		if (!entry || typeof entry !== "object") continue;
		const url = normalizeSearchText(entry.url);
		if (!url || !matchesDomainFilter(url, domains)) continue;
		const title = normalizeSearchText(entry.title) || `Source ${results.length + 1}`;
		const content = normalizeSearchText(entry.content).slice(0, MAX_CONTENT_CHARS);
		const description = normalizeSearchText(entry.description).slice(0, MAX_SNIPPET_CHARS);
		results.push({ title, url, snippet: (content || description).slice(0, MAX_SNIPPET_CHARS) });
		if (options.includeContent && content) inlineContent.push({ url, title, content, error: null });
		if (results.length >= numResults) break;
	}
	return { answer: formatSearchResultsAsAnswer(results), results, ...(inlineContent.length > 0 ? { inlineContent } : {}) };
}
