import { matchesDomainFilter, normalizeDomainFilters } from "./domain-filter-normalization.ts";
import { extractSnippetAround } from "./search-answer-formatting.ts";
import type { SearchResult } from "./search-types.ts";

type Citation = { url?: unknown; title?: unknown; start_index?: unknown; end_index?: unknown };

export function forEachCitationAnnotation(output: readonly unknown[], add: (citation: Citation, text: string) => void): void {
	for (const item of output) {
		if (!item || typeof item !== "object" || (item as { type?: unknown }).type !== "message") continue;
		const content = (item as { content?: unknown }).content;
		if (!Array.isArray(content)) continue;
		for (const part of content) {
			if (!part || typeof part !== "object") continue;
			const text = typeof (part as { text?: unknown }).text === "string" ? (part as { text: string }).text : "";
			const annotations = (part as { annotations?: unknown }).annotations;
			if (!Array.isArray(annotations)) continue;
			for (const annotation of annotations) {
				if (!annotation || typeof annotation !== "object" || (annotation as { type?: unknown }).type !== "url_citation") continue;
				add(annotation as Citation, text);
			}
		}
	}
}

export function forEachSearchCallSource(output: readonly unknown[], callTypes: readonly string[], add: (source: unknown) => void): void {
	for (const item of output) {
		if (!item || typeof item !== "object") continue;
		const type = (item as { type?: unknown }).type;
		if (typeof type !== "string" || !callTypes.includes(type)) continue;
		const value = item as { action?: unknown; sources?: unknown; results?: unknown };
		const actionSources = value.action && typeof value.action === "object"
			? (value.action as { sources?: unknown }).sources : undefined;
		for (const group of [actionSources, value.sources, value.results]) {
			if (Array.isArray(group)) for (const source of group) add(source);
		}
	}
}

export function appendResponsesResult(
	results: SearchResult[],
	seen: Set<string>,
	url: unknown,
	title: unknown,
	snippet = "",
	cleanUrl?: (url: string) => string,
): void {
	if (typeof url !== "string" || url.trim().length === 0) return;
	const normalized = cleanUrl ? cleanUrl(url) : url;
	if (seen.has(normalized)) return;
	seen.add(normalized);
	results.push({
		title: typeof title === "string" && title.trim().length > 0 ? title : normalized,
		url: normalized,
		snippet,
	});
}

export function extractResponsesSearchResults(
	output: readonly unknown[],
	options: {
		callTypes: readonly string[];
		numResults?: number;
		domainFilter?: string[];
		cleanUrl?: (url: string) => string;
		extraSources?: unknown;
		acceptStringSources?: boolean;
	},
): SearchResult[] {
	const results: SearchResult[] = [];
	const seen = new Set<string>();
	const filters = normalizeDomainFilters(options.domainFilter);
	const hasDomains = filters.include.length > 0 || filters.exclude.length > 0;
	const addResult = (url: unknown, title: unknown, snippet = ""): void =>
		appendResponsesResult(results, seen, url, title, snippet, options.cleanUrl);
	const addSource = (source: unknown): void => {
		if (options.acceptStringSources && typeof source === "string") {
			addResult(source, undefined);
			return;
		}
		if (!source || typeof source !== "object") return;
		const record = source as Record<string, unknown>;
		addResult(record.url ?? record.source_website_url, record.title ?? record.caption);
	};

	forEachCitationAnnotation(output, (citation, text) => {
		addResult(
			citation.url,
			citation.title,
			hasDomains ? "" : extractSnippetAround(text, citation.start_index, citation.end_index),
		);
	});
	forEachSearchCallSource(output, options.callTypes, addSource);
	if (Array.isArray(options.extraSources)) {
		for (const source of options.extraSources) addSource(source);
	}

	const filtered = hasDomains ? results.filter(result => matchesDomainFilter(result.url, filters)) : results;
	if (typeof options.numResults === "number" && Number.isFinite(options.numResults) && options.numResults > 0) {
		return filtered.slice(0, Math.min(Math.floor(options.numResults), 20));
	}
	return filtered;
}
