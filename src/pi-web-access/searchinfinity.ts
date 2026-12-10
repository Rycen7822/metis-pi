import { SearchHttpError, type SearchOptions, type SearchResponse } from "./search-types.ts";
import { normalizeDomainFilters } from "./domain-filter-normalization.ts";
import { redactCredential } from "./credential-source.ts";
import { formatSearchResultsAsAnswer } from "./search-answer-formatting.ts";
import { normalizeSearchResultCount } from "./search-result-count-normalization.ts";
import { createProviderCredential, fetchProviderJson } from "./search-http.ts";

const SEARCHINFINITY_SEARCH_URL = "https://torchlight.byteintlapi.com/search_api/web_search";
// API Key authenticated requests time out server-side after 30 seconds.
const SEARCH_TIMEOUT_MS = 30_000;

interface SearchinfinityWebResult {
	Id?: string;
	SortId?: number;
	Title?: string | null;
	SiteName?: string | null;
	Url?: string | null;
	Snippet?: string | null;
	Summary?: string | null;
	PublishTime?: string | null;
	LogoUrl?: string | null;
}

interface SearchinfinitySearchResponse {
	ResponseMetadata?: {
		RequestId?: string;
		Error?: {
			CodeN?: number;
			Code?: string;
			Message?: string;
		} | null;
	};
	Result?: {
		ResultCount?: number;
		WebResults?: SearchinfinityWebResult[];
		SearchContext?: {
			OriginQuery?: string;
			SearchType?: string;
		};
		TimeCost?: number;
		LogId?: string;
	} | null;
}

interface SearchinfinitySearchOptions extends SearchOptions {
	includeContent?: boolean;
}

const credentials = createProviderCredential({
	provider: "Searchinfinity",
	configKey: "searchinfinityApiKey",
	envVar: "SEARCHINFINITY_API_KEY",
	keyInstructions: "Create a key at https://console.byteplus.com/search-infinity/api-key",
});

export function isSearchinfinityAvailable(): boolean {
	return credentials.hasKey();
}


function mapRecencyFilter(recency: SearchOptions["recencyFilter"]): string | undefined {
	if (recency === "day") return "OneDay";
	if (recency === "week") return "OneWeek";
	if (recency === "month") return "OneMonth";
	if (recency === "year") return "OneYear";
	return undefined;
}

function buildSearchBody(query: string, options: SearchinfinitySearchOptions): Record<string, unknown> {
	const domains = normalizeDomainFilters(options.domainFilter);
	const includeSites = domains.include.slice(0, 5);
	const blockHosts = domains.exclude.slice(0, 5);
	const filter: Record<string, unknown> = {};
	if (includeSites.length > 0) filter.Sites = includeSites.join("|");
	if (blockHosts.length > 0) filter.BlockHosts = blockHosts.join("|");

	const timeRange = mapRecencyFilter(options.recencyFilter);
	return {
		Query: query,
		Count: normalizeSearchResultCount(options.numResults),
		...(Object.keys(filter).length > 0 ? { Filter: filter } : {}),
		...(timeRange ? { TimeRange: timeRange } : {}),
	};
}

// Map Searchinfinity business error codes to the closest HTTP semantics so
// error classification (auth/quota/invalid-request/transient) keeps working.
// CodeN carries the numeric code (e.g. 700901); Code may be a slug (e.g.
// "invalid_api_key"), so match both.
function businessErrorStatus(codeN: number | undefined, code: string, message: string): number | undefined {
	if (codeN === 700901 || code === "invalid_api_key") return 401;
	if (codeN === 700429 || code === "700429") return 429;
	if (codeN === 10400 || code === "10400") return 400;
	if (codeN === 10500 || code === "10500") return 500;
	if (codeN === 10403 || code === "10403") return /quota|exhaust/i.test(message) ? 429 : 403;
	return undefined;
}

function parseSearchinfinityResponse(raw: unknown, apiKey: string): SearchResponse {
	const data = raw as SearchinfinitySearchResponse;
	const businessError = data.ResponseMetadata?.Error;
	if (businessError && (businessError.Code || businessError.Message || typeof businessError.CodeN === "number")) {
		const code = typeof businessError.Code === "string" && businessError.Code ? businessError.Code : "unknown";
		const message = typeof businessError.Message === "string" && businessError.Message ? businessError.Message : "unknown error";
		const status = businessErrorStatus(businessError.CodeN, code, message);
		const codeLabel = typeof businessError.CodeN === "number" ? `${businessError.CodeN} ${code}` : code;
		const detail = redactCredential(`Searchinfinity Search API error ${status ?? "unknown"}: ${message} (code ${codeLabel})`, apiKey);
		throw status === undefined ? new Error(detail) : new SearchHttpError(status, detail);
	}
	const results = mapSearchResults(data.Result?.WebResults);
	return { answer: formatSearchResultsAsAnswer(results), results };
}

function mapSearchResults(results: SearchinfinityWebResult[] | undefined): SearchResponse["results"] {
	if (!Array.isArray(results)) {
		throw new Error("Searchinfinity Search API returned an unexpected response shape");
	}
	return results.flatMap((item) => {
		if (!item || typeof item.Url !== "string" || item.Url.trim().length === 0) return [];
		const url = item.Url.trim();
		const summary = typeof item.Summary === "string" ? item.Summary.replace(/\s+/g, " ").trim() : "";
		const snippet = typeof item.Snippet === "string" ? item.Snippet.replace(/\s+/g, " ").trim() : "";
		return [{
			title: typeof item.Title === "string" && item.Title.trim() ? item.Title.trim() : url,
			url,
			snippet: summary || snippet,
		}];
	});
}

export async function searchWithSearchinfinity(
	query: string,
	options: SearchinfinitySearchOptions = {},
): Promise<SearchResponse> {
	const apiKey = await credentials.requireKey(options.signal);
	return fetchProviderJson({
		query,
		url: SEARCHINFINITY_SEARCH_URL,
		init: {
			method: "POST",
			headers: {
				Authorization: `Bearer ${apiKey}`,
				"Content-Type": "application/json",
			},
			body: JSON.stringify(buildSearchBody(query, options)),
		},
		timeoutMs: SEARCH_TIMEOUT_MS,
		signal: options.signal,
		apiKey,
		errorLabel: "Searchinfinity Search API",
		redactParseErrors: true,
		parse: (raw) => parseSearchinfinityResponse(raw, apiKey),
	});
}
