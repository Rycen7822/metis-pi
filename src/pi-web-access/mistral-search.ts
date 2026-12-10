import { errorMessage } from "./search-error-redaction.ts";
import { webPreferencesPath } from "./config.ts";
import { normalizeDomainFilters, matchesDomainFilter } from "./domain-filter-normalization.ts";
import { filterSearchResponseByDomain } from "./search-response-policy.ts";
import { type SearchOptions, type SearchResponse, type SearchResult } from "./search-types.ts";
import { normalizeSearchResultCount } from "./search-result-count-normalization.ts";
import { createProviderCredential, fetchProviderJson, parseHttpUrl } from "./search-http.ts";

const MISTRAL_CONVERSATIONS_URL = "https://api.mistral.ai/v1/conversations";
const SEARCH_TIMEOUT_MS = 60_000;
const DEFAULT_SEARCH_MODEL = "mistral-small-latest";
const DEFAULT_SEARCH_TOOL = "web_search";

type MistralSearchTool = "web_search" | "web_search_premium";

interface WebSearchConfig {
	[key: string]: unknown;
	mistralApiKey?: unknown;
	mistralSearchModel?: unknown;
	mistralSearchTool?: unknown;
}

const credentials = createProviderCredential<WebSearchConfig>({
	provider: "Mistral",
	configKey: "mistralApiKey",
	envVar: "MISTRAL_API_KEY",
	keyInstructions: "Get a key at https://console.mistral.ai/api-keys",
});

function resolveSearchModel(value: unknown): string {
	if (value === undefined) return DEFAULT_SEARCH_MODEL;
	if (typeof value !== "string" || value.trim().length === 0) {
		throw new Error(`mistralSearchModel in ${webPreferencesPath()} must be a non-empty string`);
	}
	return value.trim();
}

function resolveSearchTool(value: unknown): MistralSearchTool {
	if (value === undefined) return DEFAULT_SEARCH_TOOL;
	if (value !== "web_search" && value !== "web_search_premium") {
		throw new Error(`mistralSearchTool in ${webPreferencesPath()} must be either web_search or web_search_premium`);
	}
	return value;
}

function normalizeResultUrl(value: unknown): string | null {
	const trimmed = typeof value === "string" ? value.trim() : "";
	return parseHttpUrl(trimmed) ? trimmed : null;
}

function buildSearchPrompt(query: string, options: SearchOptions, numResults: number): string {
	const lines: string[] = [];
	if (options.recencyFilter) {
		const labels: Record<string, string> = {
			day: "past 24 hours",
			week: "past week",
			month: "past month",
			year: "past year",
		};
		lines.push(`Prefer sources from the ${labels[options.recencyFilter] ?? options.recencyFilter}.`);
	}
	if (typeof options.numResults === "number" && Number.isFinite(options.numResults) && options.numResults > 0) {
		lines.push(`Prefer up to ${numResults} distinct sources.`);
	}

	const filters = normalizeDomainFilters(options.domainFilter);
	if (filters.include.length > 0) lines.push(`Only use sources from: ${filters.include.slice(0, 100).join(", ")}.`);
	if (filters.exclude.length > 0) lines.push(`Do not use sources from: ${filters.exclude.slice(0, 100).join(", ")}.`);
	return lines.length > 0 ? `${lines.join(" ")}\n\n${query}` : query;
}

function invalidResponse(message: string): Error {
	return new Error(`Mistral API returned invalid response: ${message}`);
}

function parseConversationResponse(value: unknown, options: SearchOptions, numResults: number): SearchResponse {
	if (!value || typeof value !== "object" || Array.isArray(value)) {
		throw invalidResponse("expected an object envelope");
	}
	const outputs = (value as Record<string, unknown>).outputs;
	if (!Array.isArray(outputs)) throw invalidResponse("outputs must be an array");

	const answerParts: string[] = [];
	const results: SearchResult[] = [];
	const seenUrls = new Set<string>();
	const domainFilters = normalizeDomainFilters(options.domainFilter);

	for (const output of outputs) {
		if (!output || typeof output !== "object" || Array.isArray(output)) continue;
		const entry = output as Record<string, unknown>;
		if (entry.type !== "message.output") continue;
		const content = entry.content;
		if (typeof content === "string") {
			if (content.trim()) answerParts.push(content.trim());
			continue;
		}
		if (!Array.isArray(content)) continue;

		for (const chunk of content) {
			if (!chunk || typeof chunk !== "object" || Array.isArray(chunk)) continue;
			const part = chunk as Record<string, unknown>;
			if (part.type === "text") {
				if (typeof part.text === "string" && part.text.trim()) answerParts.push(part.text.trim());
				continue;
			}
			if (part.type !== "tool_reference" || results.length >= numResults) continue;

			const url = normalizeResultUrl(part.url);
			if (!url || !matchesDomainFilter(url, domainFilters) || seenUrls.has(url)) continue;
			seenUrls.add(url);
			const title = typeof part.title === "string" && part.title.trim() ? part.title.trim() : url;
			const snippet = typeof part.description === "string" ? part.description : "";
			results.push({ title, url, snippet });
		}
	}

	const answer = answerParts.join("\n").trim();
	if (!answer && results.length === 0) throw invalidResponse("no answer or sources");
	return filterSearchResponseByDomain({ answer, results }, options.domainFilter);
}

export function isMistralAvailable(): boolean {
	try {
		const config = credentials.loadConfig();
		resolveSearchModel(config.mistralSearchModel);
		resolveSearchTool(config.mistralSearchTool);
		return credentials.hasKey();
	} catch {
		return false;
	}
}

export async function searchWithMistral(query: string, options: SearchOptions = {}): Promise<SearchResponse> {
	const config = credentials.loadConfig();
	const model = resolveSearchModel(config.mistralSearchModel);
	const tool = resolveSearchTool(config.mistralSearchTool);
	const numResults = normalizeSearchResultCount(options.numResults);
	const apiKey = await credentials.requireKey(options.signal);

	return fetchProviderJson({
		query,
		url: MISTRAL_CONVERSATIONS_URL,
		init: {
			method: "POST",
			headers: {
				Authorization: `Bearer ${apiKey}`,
				"Content-Type": "application/json",
			},
			body: JSON.stringify({
				inputs: [{ role: "user", content: buildSearchPrompt(query, options, numResults) }],
				stream: false,
				model,
				tools: [{ type: tool }],
			}),
		},
		timeoutMs: SEARCH_TIMEOUT_MS,
		signal: options.signal,
		apiKey,
		errorLabel: "Mistral API",
		invalidJsonError: (err) => new Error(`Mistral API returned invalid JSON: ${errorMessage(err)}`),
		redactParseErrors: true,
		parse: (raw) => parseConversationResponse(raw, options, numResults),
	});
}
