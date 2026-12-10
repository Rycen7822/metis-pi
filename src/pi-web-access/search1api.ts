import { normalizeDomainFilters } from "./domain-filter-normalization.ts";
import { webCredentialsPath } from "./config.ts";
import type { ExtractedContent, ExtractOptions } from "./content.ts";
import type { SearchOptions, SearchResponse } from "./search-types.ts";
import { formatSearchResultsAsAnswer } from "./search-answer-formatting.ts";
import { normalizeSearchResultCount } from "./search-result-count-normalization.ts";
import { createProviderCredential, fetchProviderJson } from "./search-http.ts";

const SEARCH1API_SEARCH_URL = "https://api.search1api.com/search";
const SEARCH1API_CRAWL_URL = "https://api.search1api.com/crawl";
const CONFIG_PATH = webCredentialsPath();
const SEARCH_TIMEOUT_MS = 60_000;
const CRAWL_TIMEOUT_MS = 60_000;

interface Search1APISearchResult {
	title?: string | null;
	link?: string | null;
	snippet?: string | null;
	content?: string | null;
}

interface Search1APISearchResponse {
	searchParameters?: Record<string, unknown>;
	results?: Search1APISearchResult[];
}

interface Search1APICrawlResult {
	title?: string | null;
	link?: string | null;
	content?: string | null;
	metadata?: Record<string, unknown>;
}

interface Search1APICrawlResponse {
	crawlParameters?: { url?: string };
	results?: Search1APICrawlResult;
}

interface Search1APISearchOptions extends SearchOptions {
	includeContent?: boolean;
}

const credentials = createProviderCredential({
	provider: "Search1API",
	configKey: "search1apiApiKey",
	envVar: "SEARCH1API_KEY",
});

async function getApiKey(signal?: AbortSignal): Promise<string> {
	const key = await credentials.resolveKey(signal);
	if (!key) {
		throw new Error(
			"Search1API key not found. Either:\n" +
			`  1. Create ${CONFIG_PATH} with { "search1apiApiKey": "your-key" }\n` +
			"  2. Set SEARCH1API_KEY environment variable\n" +
			"Create a key at https://dashboard.search1api.com",
		);
	}
	return key;
}

export function isSearch1APIAvailable(): boolean {
	return credentials.hasKey();
}


function buildSearchBody(query: string, options: Search1APISearchOptions): Record<string, unknown> {
	const numResults = normalizeSearchResultCount(options.numResults);
	const { include: includeSites, exclude: excludeSites } = normalizeDomainFilters(options.domainFilter);
	return {
		query,
		max_results: numResults,
		crawl_results: options.includeContent ? numResults : 0,
		...(includeSites.length > 0 ? { include_sites: includeSites } : {}),
		...(excludeSites.length > 0 ? { exclude_sites: excludeSites } : {}),
		...(options.recencyFilter ? { time_range: options.recencyFilter } : {}),
	};
}

function search1APIRequest<T>(
	label: "Search" | "Crawl",
	activity: { type: "api"; query: string } | { type: "fetch"; url: string },
	url: string,
	apiKey: string,
	body: Record<string, unknown>,
	timeoutMs: number,
	signal: AbortSignal | undefined,
	parse: (raw: unknown) => T,
): Promise<T> {
	return fetchProviderJson({
		activity,
		url,
		init: {
			method: "POST",
			headers: {
				Authorization: `Bearer ${apiKey}`,
				"Content-Type": "application/json",
			},
			body: JSON.stringify(body),
		},
		timeoutMs,
		signal,
		apiKey,
		errorLabel: `Search1API ${label} API`,
		redactParseErrors: true,
		parse,
	});
}

function mapSearchResults(results: Search1APISearchResult[] | undefined): SearchResponse["results"] {
	if (!Array.isArray(results)) {
		throw new Error("Search1API Search API returned an unexpected response shape");
	}
	return results.flatMap((item) => {
		if (!item || typeof item.link !== "string" || item.link.trim().length === 0) return [];
		const url = item.link.trim();
		return [{
			title: typeof item.title === "string" && item.title.trim() ? item.title.trim() : url,
			url,
			snippet: typeof item.snippet === "string" ? item.snippet.replace(/\s+/g, " ").trim() : "",
		}];
	});
}

function mapInlineContent(results: Search1APISearchResult[] | undefined): ExtractedContent[] {
	if (!Array.isArray(results)) return [];
	return results.flatMap((item) => {
		if (!item || typeof item.link !== "string" || item.link.trim().length === 0) return [];
		if (typeof item.content !== "string" || item.content.trim().length === 0) return [];
		return [{
			url: item.link.trim(),
			title: typeof item.title === "string" ? item.title.trim() : "",
			content: item.content,
			error: null,
		}];
	});
}

export async function searchWithSearch1API(
	query: string,
	options: Search1APISearchOptions = {},
): Promise<SearchResponse> {
	const apiKey = await getApiKey(options.signal);
	return search1APIRequest(
		"Search",
		{ type: "api", query },
		SEARCH1API_SEARCH_URL,
		apiKey,
		buildSearchBody(query, options),
		SEARCH_TIMEOUT_MS,
		options.signal,
		(raw) => {
			const data = raw as Search1APISearchResponse;
			const results = mapSearchResults(data.results);
			const response: SearchResponse = { answer: formatSearchResultsAsAnswer(results), results };
			if (options.includeContent) {
				const inlineContent = mapInlineContent(data.results);
				if (inlineContent.length > 0) response.inlineContent = inlineContent;
			}
			return response;
		},
	);
}

export async function extractWithSearch1API(
	url: string,
	signal?: AbortSignal,
	options: ExtractOptions = {},
): Promise<ExtractedContent | null> {
	const apiKey = await getApiKey(signal);
	const timeoutMs = typeof options.timeoutMs === "number" && Number.isFinite(options.timeoutMs)
		? Math.max(1, Math.floor(options.timeoutMs))
		: CRAWL_TIMEOUT_MS;
	return search1APIRequest(
		"Crawl",
		{ type: "fetch", url },
		SEARCH1API_CRAWL_URL,
		apiKey,
		{ url },
		timeoutMs,
		signal,
		(raw) => {
			const result = (raw as Search1APICrawlResponse).results;
			if (!result || typeof result !== "object") {
				throw new Error("Search1API Crawl API returned an unexpected response shape");
			}
			const content = typeof result.content === "string" ? result.content.trim() : "";
			if (!content) return null;
			return {
				url,
				title: typeof result.title === "string" ? result.title.trim() : "",
				content,
				error: null,
			};
		},
	);
}
