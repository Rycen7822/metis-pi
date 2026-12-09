import { webCredentialsPath } from "./config.ts";
import { redactCredential } from "./credential-source.ts";
import { matchesDomainFilter, normalizeDomainFilters } from "./domain-filter-normalization.ts";
import { formatSearchResultsAsAnswer } from "./search-answer-formatting.ts";
import { createProviderCredential, fetchProviderJson } from "./search-http.ts";
import { normalizeSearchResultCount } from "./search-result-count-normalization.ts";
import type { SearchOptions, SearchResponse } from "./search-types.ts";

const XCRAWL_API_URL = "https://run.xcrawl.com/v1/serp";
const CONFIG_PATH = webCredentialsPath();
// The SERP API is usually fast (a few seconds, cached responses are quicker),
// but leave generous headroom before treating a slow job as a provider failure.
const SEARCH_TIMEOUT_MS = 60_000;

interface XCrawlSerpResult {
	title?: unknown;
	link?: unknown;
	snippet?: unknown;
}

interface XCrawlSerpResponse {
	search_metadata?: unknown;
	organic_results?: unknown;
}

const credentials = createProviderCredential({
	provider: "XCrawl",
	configKey: "xcrawlApiKey",
	envVar: "XCRAWL_API_KEY",
});

export function isXcrawlAvailable(): boolean {
	return credentials.hasKey();
}

function invalidResponse(message: string): Error {
	return new Error(`XCrawl API returned invalid response: ${message}`);
}

// XCrawl's Google SERP results can carry links relative to the API origin
// (e.g. "/goto?url=..." redirect stubs) instead of the documented absolute
// URLs. Resolve those against the API origin so callers always receive a
// well-formed absolute URL; absolute http(s) links pass through unchanged.
function absolutizeLink(link: string): string {
	if (/^https?:\/\//i.test(link)) return link;
	try {
		return new URL(link, XCRAWL_API_URL).href;
	} catch {
		return link;
	}
}

// XCrawl's SERP API has no server-side domain filter, so apply the shared
// include/exclude domainFilter locally instead of returning off-domain results.

function parseResponse(value: unknown): SearchResponse["results"] {
	if (!value || typeof value !== "object" || Array.isArray(value)) {
		throw invalidResponse("expected an object envelope");
	}
	const envelope = value as XCrawlSerpResponse;
	const metadata = envelope.search_metadata;
	if (!metadata || typeof metadata !== "object" || Array.isArray(metadata)) {
		throw invalidResponse("expected search_metadata object");
	}
	const status = (metadata as Record<string, unknown>).status;
	if (status !== undefined && status !== "completed") {
		throw invalidResponse(`expected search_metadata.status \"completed\", got ${JSON.stringify(status)}`);
	}
	if (!Array.isArray(envelope.organic_results)) throw invalidResponse("expected organic_results array");

	const results: SearchResponse["results"] = [];
	for (const [index, value] of (envelope.organic_results as unknown[]).entries()) {
		if (!value || typeof value !== "object" || Array.isArray(value)) {
			throw invalidResponse(`expected organic_results[${index}] object`);
		}
		const result = value as XCrawlSerpResult;
		const { title, link, snippet } = result;
		if (typeof link !== "string" || !link.trim()) throw invalidResponse(`expected organic_results[${index}].link to be a non-empty string`);
		if (title !== null && title !== undefined && typeof title !== "string") {
			throw invalidResponse(`expected organic_results[${index}].title to be a string or null`);
		}
		if (snippet !== undefined && snippet !== null && typeof snippet !== "string") {
			throw invalidResponse(`expected organic_results[${index}].snippet to be a string or null`);
		}
		const resolved = absolutizeLink(link.trim());
		results.push({
			title: typeof title === "string" && title.trim().length > 0 ? title : resolved,
			url: resolved,
			snippet: typeof snippet === "string" ? snippet : "",
		});
	}

	return results;
}

export async function searchWithXCrawl(query: string, options: SearchOptions = {}): Promise<SearchResponse> {
	const apiKey = await credentials.resolveKey(options.signal);
	const numResults = normalizeSearchResultCount(options.numResults);
	const filters = normalizeDomainFilters(options.domainFilter);
	if (!apiKey) {
		throw new Error(
			"XCrawl search requires an API key. Set xcrawlApiKey in " + CONFIG_PATH +
			" or export XCRAWL_API_KEY. Get one at https://dash.xcrawl.com/",
		);
	}
	const results = await fetchProviderJson({
		query,
		url: XCRAWL_API_URL,
		init: {
			method: "POST",
			headers: {
				Authorization: `Bearer ${apiKey}`,
				"Content-Type": "application/json",
			},
			body: JSON.stringify({ engine: "google_search", q: query }),
		},
		timeoutMs: SEARCH_TIMEOUT_MS,
		signal: options.signal,
		apiKey,
		errorLabel: "XCrawl API",
		timeoutMessage: `XCrawl search request timed out after ${Math.round(SEARCH_TIMEOUT_MS / 1000)}s`,
		logHttpErrorAsComplete: true,
		formatHttpError: (status, rawBody, key) => {
			const errorText = redactCredential(rawBody, key);
			let detail = errorText.slice(0, 300);
			try {
				const parsed = JSON.parse(errorText) as { message?: unknown; error?: unknown };
				if (typeof parsed.message === "string") detail = parsed.message.slice(0, 300);
				else if (typeof parsed.error === "string") detail = parsed.error.slice(0, 300);
			} catch {}
			return `XCrawl API error (${status}): ${detail}`;
		},
		invalidJsonError: () => invalidResponse("response body is not valid JSON"),
		parse: parseResponse,
	});
	const filtered = results.filter(result => matchesDomainFilter(result.url, filters)).slice(0, numResults);

	return {
		answer: formatSearchResultsAsAnswer(filtered),
		results: filtered,
	};
}
