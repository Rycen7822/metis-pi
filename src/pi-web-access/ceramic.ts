import { redactCredential } from "./credential-source.ts";
import { matchesDomainFilter, normalizeDomainFilters, type DomainFilters } from "./domain-filter-normalization.ts";
import { formatSearchResultsAsAnswer, normalizeSearchText } from "./search-answer-formatting.ts";
import { createProviderCredential, fetchProviderJson, parseHttpUrl } from "./search-http.ts";
import { normalizeSearchResultCount } from "./search-result-count-normalization.ts";
import { SearchUnsupportedFilterError, type SearchOptions, type SearchResponse } from "./search-types.ts";

const CERAMIC_SEARCH_URL = "https://api.ceramic.ai/search";
const SEARCH_TIMEOUT_MS = 30_000;
const MAX_REQUEST_RESULTS = 20;
// Descriptions default to 3,000 characters; 1,000 is the smallest the API accepts. Results
// are trimmed further so ten of them, shown twice (answer and list), fit the inline budget.
const REQUEST_DESCRIPTION_CHARS = 1_000;
const MAX_SNIPPET_CHARS = 500;

interface CeramicResult {
	title?: unknown;
	url?: unknown;
	description?: unknown;
}

const credentials = createProviderCredential({
	provider: "Ceramic",
	configKey: "ceramicApiKey",
	envVar: "CERAMIC_API_KEY",
	keyInstructions: "Get a key at https://platform.ceramic.ai/keys",
});

// Ceramic documents `site:`, uppercase `OR`, and parentheses, but not `-site:`, so
// excluded domains are only filtered out of the returned results.
function buildQuery(query: string, filters: DomainFilters): string {
	if (filters.include.length === 0) return query;
	const sites = filters.include.map(domain => `site:${domain}`);
	return `${query} ${sites.length === 1 ? sites[0] : `(${sites.join(" OR ")})`}`;
}

function invalidResponse(message: string): Error {
	return new Error(`Ceramic returned invalid response: ${message}`);
}

function parseResponse(value: unknown): CeramicResult[] {
	if (!value || typeof value !== "object" || Array.isArray(value)) throw invalidResponse("expected an object envelope");
	const result = (value as Record<string, unknown>).result;
	if (!result || typeof result !== "object" || Array.isArray(result)) throw invalidResponse("expected result object");
	const results = (result as Record<string, unknown>).results;
	if (!Array.isArray(results)) throw invalidResponse("expected result.results array");
	return results as CeramicResult[];
}

// Ceramic errors are `{ title, status, detail, requestId, code }`; show the readable part.
function describeError(body: string): string {
	try {
		const parsed = JSON.parse(body) as Record<string, unknown>;
		const parts = [normalizeSearchText(parsed.title), normalizeSearchText(parsed.detail)].filter(Boolean);
		if (parts.length > 0) return parts.join(": ");
	} catch {}
	return body;
}

export function isCeramicAvailable(): boolean {
	return credentials.hasKey();
}

// Ceramic has no date filter and returns no dates for a local date check.
export async function searchWithCeramic(query: string, options: SearchOptions = {}): Promise<SearchResponse> {
	if (options.recencyFilter) throw new SearchUnsupportedFilterError("Ceramic search adapter does not support recencyFilter");
	const apiKey = await credentials.requireKey(options.signal);
	const numResults = normalizeSearchResultCount(options.numResults);
	const filters = normalizeDomainFilters(options.domainFilter);
	// Results are reapplied to the domain filters locally, so leave a little headroom.
	const hasDomainFilters = filters.include.length > 0 || filters.exclude.length > 0;
	const entries = await fetchProviderJson({
		query,
		url: CERAMIC_SEARCH_URL,
		init: {
			method: "POST",
			headers: {
				Accept: "application/json",
				"Content-Type": "application/json",
				Authorization: `Bearer ${apiKey}`,
			},
			body: JSON.stringify({
				query: buildQuery(query, filters),
				maxResults: hasDomainFilters ? Math.min(MAX_REQUEST_RESULTS, numResults + 5) : numResults,
				maxDescriptionLength: REQUEST_DESCRIPTION_CHARS,
			}),
		},
		timeoutMs: SEARCH_TIMEOUT_MS,
		signal: options.signal,
		apiKey,
		errorLabel: "Ceramic",
		timeoutMessage: `Ceramic request timed out after ${Math.round(SEARCH_TIMEOUT_MS / 1000)}s`,
		credentialRedirects: { headers: ["Authorization"] },
		formatHttpError: (status, rawBody, key) => `Ceramic error ${status}: ${redactCredential(describeError(rawBody), key).slice(0, 300)}`,
		parse: parseResponse,
	});
	const results: SearchResponse["results"] = [];
	const seen = new Set<string>();
	for (const entry of entries) {
		if (!entry || typeof entry !== "object") continue;
		const resultUrl = parseHttpUrl(entry.url);
		if (!resultUrl || !matchesDomainFilter(resultUrl, filters) || seen.has(resultUrl.href)) continue;
		seen.add(resultUrl.href);
		results.push({
			title: normalizeSearchText(entry.title) || `Source ${results.length + 1}`,
			url: resultUrl.href,
			snippet: normalizeSearchText(entry.description).slice(0, MAX_SNIPPET_CHARS),
		});
		if (results.length >= numResults) break;
	}
	return { answer: formatSearchResultsAsAnswer(results), results };
}
