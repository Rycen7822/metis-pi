import { redactCredential } from "./credential-source.ts";
import { matchesDomainFilter, normalizeDomainFilters, type DomainFilters } from "./domain-filter-normalization.ts";
import { formatSearchResultsAsAnswer, normalizeSearchText } from "./search-answer-formatting.ts";
import { createProviderCredential, fetchProviderJson, parseHttpUrl, recencyToStartDate } from "./search-http.ts";
import { normalizeSearchResultCount } from "./search-result-count-normalization.ts";
import type { SearchOptions, SearchResponse } from "./search-types.ts";

const KEENABLE_SEARCH_URL = "https://api.keenable.ai/v1/search";
// Without a key the request goes to the public endpoint, which identifies the caller
// by X-Keenable-Title instead of a credential and answers 400 when the header is missing.
const KEENABLE_PUBLIC_SEARCH_URL = "https://api.keenable.ai/v1/search/public";
const KEENABLE_CLIENT_TITLE = "pi-web-access";
const SEARCH_TIMEOUT_MS = 30_000;
const MAX_REQUEST_RESULTS = 50;
const MAX_SNIPPET_CHARS = 500;

interface KeenableResult {
	title?: unknown;
	url?: unknown;
	snippet?: unknown;
	description?: unknown;
}

const credentials = createProviderCredential({
	provider: "Keenable",
	configKey: "keenableApiKey",
	envVar: "KEENABLE_API_KEY",
});

// One domain uses the API's `site` field; the query syntax covers the rest, so no ranked
// window has to be filtered down locally to find in-domain pages.
function buildQuery(query: string, filters: DomainFilters, site: string | undefined): string {
	const parts = [query];
	if (!site && filters.include.length > 1) parts.push(`(${filters.include.map(domain => `site:${domain}`).join(" OR ")})`);
	for (const domain of filters.exclude) parts.push(`-site:${domain}`);
	return parts.join(" ");
}

function invalidResponse(message: string): Error {
	return new Error(`Keenable returned invalid response: ${message}`);
}

function parseResponse(value: unknown): KeenableResult[] {
	if (!value || typeof value !== "object" || Array.isArray(value)) throw invalidResponse("expected an object envelope");
	const envelope = value as Record<string, unknown>;
	if (!Array.isArray(envelope.results)) throw invalidResponse("expected results array");
	return envelope.results as KeenableResult[];
}

// The public endpoint needs no key, so the provider is always usable once selected.
export function isKeenableAvailable(): boolean {
	return true;
}

export async function searchWithKeenable(query: string, options: SearchOptions = {}): Promise<SearchResponse> {
	const apiKey = await credentials.resolveKey(options.signal);
	const numResults = normalizeSearchResultCount(options.numResults);
	const filters = normalizeDomainFilters(options.domainFilter);
	const site = filters.include.length === 1 ? filters.include[0] : undefined;
	// Results are reapplied to the domain filters locally, so leave a little headroom.
	const hasDomainClauses = filters.include.length > 1 || filters.exclude.length > 0;
	const publishedAfter = recencyToStartDate(options.recencyFilter);
	const entries = await fetchProviderJson({
		query,
		url: apiKey ? KEENABLE_SEARCH_URL : KEENABLE_PUBLIC_SEARCH_URL,
		init: {
			method: "POST",
			headers: {
				Accept: "application/json",
				"Content-Type": "application/json",
				"X-Keenable-Title": KEENABLE_CLIENT_TITLE,
				...(apiKey ? { "X-API-Key": apiKey } : {}),
			},
			body: JSON.stringify({
				query: buildQuery(query, filters, site),
				max_results: hasDomainClauses ? Math.min(MAX_REQUEST_RESULTS, numResults + 5) : numResults,
				snippet_max_length: MAX_SNIPPET_CHARS,
				...(site ? { site } : {}),
				...(publishedAfter ? { published_after: publishedAfter } : {}),
			}),
		},
		timeoutMs: SEARCH_TIMEOUT_MS,
		signal: options.signal,
		apiKey,
		errorLabel: "Keenable",
		timeoutMessage: `Keenable request timed out after ${Math.round(SEARCH_TIMEOUT_MS / 1000)}s`,
		credentialRedirects: { headers: ["X-API-Key"] },
		formatHttpError: (status, rawBody, key) => {
			const errorText = redactCredential(rawBody, key).slice(0, 300);
			const hint = status === 429 && !key
				? ` (keyless rate limit; set keenableApiKey or KEENABLE_API_KEY to raise it)`
				: "";
			return `Keenable error ${status}: ${errorText}${hint}`;
		},
		parse: parseResponse,
	});
	const results: SearchResponse["results"] = [];
	const seen = new Set<string>();
	for (const entry of entries) {
		if (!entry || typeof entry !== "object") continue;
		const resultUrl = parseHttpUrl(entry.url);
		if (!resultUrl || !matchesDomainFilter(resultUrl, filters) || seen.has(resultUrl.href)) continue;
		seen.add(resultUrl.href);
		// The page text lives in `snippet`; `description` is usually empty and only a fallback.
		const snippet = normalizeSearchText(entry.snippet) || normalizeSearchText(entry.description);
		results.push({
			title: normalizeSearchText(entry.title) || `Source ${results.length + 1}`,
			url: resultUrl.href,
			snippet: snippet.slice(0, MAX_SNIPPET_CHARS),
		});
		if (results.length >= numResults) break;
	}
	return { answer: formatSearchResultsAsAnswer(results), results };
}
