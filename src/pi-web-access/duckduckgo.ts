import { SearchHttpError, SearchUnsupportedFilterError } from "./search-types.ts";
import { webFetch as fetch } from "./proxy-transport.ts";
import { normalizeDomainFilters, matchesDomainFilter } from "./domain-filter-normalization.ts";
import { formatSearchResultsAsAnswer } from "./search-answer-formatting.ts";
import { activityMonitor } from "./activity.ts";
import type { SearchOptions, SearchResult, SearchResponse } from "./search-types.ts";
import { normalizeSearchResultCount } from "./search-result-count-normalization.ts";

const SEARCH_URL = "https://html.duckduckgo.com/html/";
const SEARCH_TIMEOUT_MS = 30_000;

function decodeResultUrl(href: string): string | null {
	try {
		const link = new URL(href, SEARCH_URL);
		const destination = link.searchParams.get("uddg") ?? link.href;
		const url = new URL(destination);
		return url.protocol === "http:" || url.protocol === "https:" ? url.href : null;
	} catch {
		return null;
	}
}

export function isDuckDuckGoAvailable(): boolean {
	return true;
}

function decodeHtmlEntities(text: string): string {
	return text
		.replace(/&#x([0-9a-fA-F]+);/g, (_, hex: string) => String.fromCodePoint(Number.parseInt(hex, 16)))
		.replace(/&#(\d+);/g, (_, dec: string) => String.fromCodePoint(Number.parseInt(dec, 10)))
		.replace(/&quot;/g, '"')
		.replace(/&apos;|&#39;/g, "'")
		.replace(/&lt;/g, "<")
		.replace(/&gt;/g, ">")
		.replace(/&nbsp;/g, " ")
		.replace(/&amp;/g, "&");
}

function stripHtmlTags(html: string): string {
	return decodeHtmlEntities(html.replace(/<[^>]+>/g, "")).replace(/\s+/g, " ").trim();
}

function parseDuckDuckGoHtml(html: string): Array<{ title: string; href: string; snippet: string }> {
	const results: Array<{ title: string; href: string; snippet: string }> = [];
	const containerRe = /<div\b([^>]*\bclass\s*=\s*["'][^"']*\bresult\b[^"']*["'][^>]*)>/gi;
	const starts: Array<{ index: number; isAd: boolean }> = [];
	let m: RegExpExecArray | null;
	while ((m = containerRe.exec(html)) !== null) {
		const attrs = m[1] ?? "";
		const classMatch = /\bclass\s*=\s*["']([^"']*)["']/i.exec(attrs);
		const classes = (classMatch?.[1] ?? "").split(/\s+/);
		if (!classes.includes("result")) continue;
		starts.push({ index: m.index, isAd: classes.includes("result--ad") });
	}
	for (let i = 0; i < starts.length; i++) {
		if (starts[i]!.isAd) continue;
		const block = html.slice(starts[i]!.index, starts[i + 1]?.index ?? html.length);
		const anchorMatch =
			/<a\b([^>]*\bclass\s*=\s*["'][^"']*\bresult__a\b[^"']*["'][^>]*)>([\s\S]*?)<\/a>/i.exec(block);
		if (!anchorMatch) continue;
		const hrefMatch = /\bhref\s*=\s*(?:"([^"]*)"|'([^']*)'|([^\s>]+))/i.exec(anchorMatch[1] ?? "");
		const href = decodeHtmlEntities((hrefMatch?.[1] ?? hrefMatch?.[2] ?? hrefMatch?.[3] ?? "").trim());
		const title = stripHtmlTags(anchorMatch[2] ?? "");
		const snippetMatch =
			/<(?:a|div|span)\b[^>]*\bclass\s*=\s*["'][^"']*\bresult__snippet\b[^"']*["'][^>]*>([\s\S]*?)<\/(?:a|div|span)>/i.exec(
				block,
			);
		const snippet = snippetMatch ? stripHtmlTags(snippetMatch[1] ?? "") : "";
		results.push({ title, href, snippet });
	}
	return results;
}

export async function searchWithDuckDuckGo(query: string, options: SearchOptions = {}): Promise<SearchResponse> {
	if (options.recencyFilter) throw new SearchUnsupportedFilterError("DuckDuckGo HTML adapter does not support recencyFilter");
	const url = new URL(SEARCH_URL);
	url.searchParams.set("q", query);
	const activityId = activityMonitor.logStart({ type: "api", query });

	try {
		const response = await fetch(url, {
			method: "GET",
			headers: {
				Accept: "text/html",
				"User-Agent": "Mozilla/5.0 (compatible; pi-web-access/1.0; +https://github.com/nicobailon/pi-web-access)",
			},
			signal: options.signal
				? AbortSignal.any([AbortSignal.timeout(SEARCH_TIMEOUT_MS), options.signal])
				: AbortSignal.timeout(SEARCH_TIMEOUT_MS),
		});
		if (!response.ok) {
			const body = await response.text();
			throw new SearchHttpError(response.status, `DuckDuckGo search error ${response.status}: ${body.slice(0, 300)}`);
		}

		const parsed = parseDuckDuckGoHtml(await response.text());
		const filters = normalizeDomainFilters(options.domainFilter);
		const results: SearchResult[] = [];
		const numResults = normalizeSearchResultCount(options.numResults);
		let parseableResults = 0;
		for (const item of parsed) {
			const resultUrl = item.href ? decodeResultUrl(item.href) : null;
			if (!item.title || !resultUrl) continue;
			parseableResults++;
			if (!matchesDomainFilter(resultUrl, filters)) continue;
			results.push({ title: item.title, url: resultUrl, snippet: item.snippet });
			if (results.length >= numResults) break;
		}
		if (parseableResults === 0) {
			throw new Error("DuckDuckGo returned no parseable results (invalid response)");
		}

		activityMonitor.logComplete(activityId, response.status);
		const answer = formatSearchResultsAsAnswer(results);
		return { answer, results };
	} catch (err) {
		const message = err instanceof Error ? err.message : String(err);
		if (message.toLowerCase().includes("abort")) activityMonitor.logComplete(activityId, 0);
		else activityMonitor.logError(activityId, message);
		throw err;
	}
}
