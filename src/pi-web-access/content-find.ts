export type FindMode = "exact" | "case-insensitive" | "fuzzy";

const CONTEXT_CHARS = 400;
const MAX_OUTPUT_CHARS = 20_000;
const MAX_DIRECT_MATCHES = 24;
const MAX_DIRECT_CONTEXT_CHARS = 32_768;

interface Range {
	start: number;
	end: number;
}
type Match = Range;

function normalize(value: string): string {
	return value.normalize("NFD").replace(/\p{Diacritic}/gu, "").toLocaleLowerCase();
}

function editDistanceWithin(left: string, right: string, maximum: number): boolean {
	if (left === right) return true;
	if (maximum === 0) return false;
	if (Math.abs(left.length - right.length) > maximum) return false;
	let previous = Array.from({ length: right.length + 1 }, (_, index) => index);
	for (let i = 1; i <= left.length; i++) {
		const current = [i];
		let rowMinimum = i;
		for (let j = 1; j <= right.length; j++) {
			const value = Math.min(
				previous[j] + 1,
				current[j - 1] + 1,
				previous[j - 1] + (left[i - 1] === right[j - 1] ? 0 : 1),
			);
			current[j] = value;
			rowMinimum = Math.min(rowMinimum, value);
		}
		if (rowMinimum > maximum) return false;
		previous = current;
	}
	return previous[right.length] <= maximum;
}

function isAscii(value: string): boolean {
	for (let i = 0; i < value.length; i++) {
		if (value.charCodeAt(i) > 0x7f) return false;
	}
	return true;
}

function literalMatches(text: string, query: string, caseInsensitive: boolean): Match[] {
	const ascii = caseInsensitive && isAscii(query);
	const haystack = !caseInsensitive ? text : ascii ? text.toLowerCase() : text.toLocaleLowerCase();
	const needle = !caseInsensitive ? query : ascii ? query.toLowerCase() : query.toLocaleLowerCase();
	const matches: Match[] = [];
	for (let start = haystack.indexOf(needle); start >= 0; start = haystack.indexOf(needle, start + Math.max(needle.length, 1))) {
		matches.push({ start, end: start + query.length });
	}
	return matches;
}

function fuzzyMatches(text: string, query: string): Match[] {
	const queryTokens = (normalize(query).match(/[\p{L}\p{N}]+/gu) ?? []).map(token => ({
		token,
		maximum: token.length >= 9 ? 2 : token.length >= 5 ? 1 : 0,
	}));
	if (queryTokens.length === 0) return [];
	const matches: Match[] = [];
	const required = Math.ceil(queryTokens.length * 0.6);
	const paragraphs = /[^\n]+(?:\n(?!\n)[^\n]+)*/g;
	for (const paragraph of text.matchAll(paragraphs)) {
		const pending = queryTokens.slice();
		let first: Match | undefined;
		for (const token of paragraph[0].matchAll(/[\p{L}\p{N}]+/gu)) {
			const normalized = normalize(token[0]);
			// Each query token can match independently, including duplicates.
			for (let index = pending.length - 1; index >= 0; index--) {
				const { token: needle, maximum } = pending[index];
				if (!editDistanceWithin(needle, normalized, maximum)) continue;
				pending.splice(index, 1);
				const start = paragraph.index + token.index;
				first ??= { start, end: start + token[0].length };
			}
			// Later tokens cannot change the first witness once this paragraph qualifies.
			if (queryTokens.length - pending.length >= required) break;
		}
		if (first && queryTokens.length - pending.length >= required) matches.push(first);
	}
	return matches;
}

function mergeRanges(ranges: Range[]): Range[] {
	const merged: Range[] = [];
	for (const range of [...ranges].sort((left, right) => left.start - right.start || left.end - right.end)) {
		const previous = merged.at(-1);
		if (previous && range.start <= previous.end) previous.end = Math.max(previous.end, range.end);
		else merged.push({ ...range });
	}
	return merged;
}

function contextRanges(textLength: number, matches: Match[]): Range[] {
	const ranges: Range[] = [];
	for (const match of matches) {
		ranges.push({
			start: Math.max(0, match.start - CONTEXT_CHARS),
			end: Math.min(textLength, match.end + CONTEXT_CHARS),
		});
	}
	return mergeRanges(ranges);
}

const matchStart = (hit: Match) => hit.start;
const matchEnd = (hit: Match) => hit.end;
const position = (offset: number) => offset;

/** First index whose position is greater than the limit. */
function upperBound<T>(items: readonly T[], limit: number, positionOf: (item: T) => number): number {
	let low = 0;
	let high = items.length;
	while (low < high) {
		const middle = (low + high) >>> 1;
		if (positionOf(items[middle]) <= limit) low = middle + 1;
		else high = middle;
	}
	return low;
}

function indexNormalizedLengths(text: string): (start: number, end: number) => number {
	const starts: number[] = [];
	const ends: number[] = [];
	const savings = [0];
	for (const run of text.matchAll(/\s+/g)) {
		starts.push(run.index);
		ends.push(run.index + run[0].length);
		savings.push(savings[savings.length - 1] + run[0].length - 1);
	}
	return (start, end) => {
		// Trim boundary whitespace. Only the runs in [first, last) collapse to one space.
		const first = upperBound(starts, start, position);
		if (first > 0 && ends[first - 1] > start) start = ends[first - 1];
		let last = upperBound(starts, end - 1, position);
		if (last > 0 && ends[last - 1] >= end) {
			last--;
			end = starts[last];
		}
		if (start >= end) return 0;
		return end - start - (savings[last] - savings[first]);
	};
}

export function findContent(
	text: string,
	queries: string[],
	mode: FindMode,
): { text: string; matchCount: number; returnedMatches: number; queryResults: Array<{ query: string; matchCount: number }> } {
	const normalizedQueries = [...new Set(queries.map(query => query.trim()).filter(Boolean))];
	const occurrences = normalizedQueries.map(query => {
		const matches = mode === "fuzzy" ? fuzzyMatches(text, query) : literalMatches(text, query, mode === "case-insensitive");
		return { query, matches };
	});
	const matches = occurrences.flatMap(result => result.matches);
	const queryResults = occurrences.map(result => ({ query: result.query, matchCount: result.matches.length }));

	const heading = matches.length > 0 ? `Text matches (${mode})` : `Text matches (${mode}): no matches`;
	const missing = queryResults.filter(result => result.matchCount === 0).map(result => `\"${result.query}\"`);
	const matchingQueries = occurrences.filter(result => result.matches.length > 0).map((result, index) => ({
		...result,
		id: `Q${index + 1}`,
	}));
	function rangeCounts(range: Range) {
		const counts: Array<{ query: string; id: string; count: number; firstStart: number }> = [];
		for (const { query, id, matches } of matchingQueries) {
			// Both endpoints are ordered: literals have fixed width, fuzzy hits lie in disjoint paragraphs.
			const first = upperBound(matches, range.start - 1, matchStart);
			const last = upperBound(matches, range.end, matchEnd);
			if (first < last) counts.push({ query, id, count: last - first, firstStart: matches[first].start });
		}
		// Stable sort retains query order for ties.
		return counts.sort((left, right) => left.firstStart - right.firstStart);
	}
	const legend = matchingQueries.length > 0
		? `Queries: ${matchingQueries.map(result => `${result.id} = \"${result.query}\"`).join(", ")}`
		: "";
	const missingNotice = missing.length > 0 ? `No matches: ${missing.join(", ")}` : "";
	let normalizedLength: ((start: number, end: number) => number) | undefined;
	function measure(ranges: Range[], overflow = false, omitted: string[] = []) {
		let length = heading.length;
		let returnedMatches = 0;
		if (overflow && legend) length += 2 + legend.length;
		for (const [index, range] of ranges.entries()) {
			const counts = rangeCounts(range);
			if (counts.length === 0) continue;
			const labelsLength = counts.reduce((total, result) => total
				+ (overflow ? result.id.length : result.query.length + 2)
				+ 2 + String(result.count).length, 2 * (counts.length - 1));
			normalizedLength ??= indexNormalizedLengths(text);
			const snippetLength = normalizedLength(range.start, range.end)
				+ (range.start > 0 ? 1 : 0) + (range.end < text.length ? 1 : 0);
			length += 2 + String(index + 1).length + 2 + labelsLength + 1 + snippetLength;
			returnedMatches += counts.reduce((total, result) => total + result.count, 0);
		}
		if (missingNotice) length += 2 + missingNotice.length;
		if (omitted.length > 0) length += 2 + `No representative excerpt: ${omitted.join(", ")}.`.length;
		if (returnedMatches < matches.length) length += 2 + `Showing ${returnedMatches} of ${matches.length} matches.`.length;
		return { length, returnedMatches };
	}
	function formatRanges(ranges: Range[], overflow = false, omitted: string[] = []) {
		const sections = [heading];
		let returnedMatches = 0;
		if (overflow && legend) sections.push(legend);
		for (const [index, range] of ranges.entries()) {
			const contained = rangeCounts(range);
			if (contained.length === 0) continue;
			const prefix = range.start > 0 ? "…" : "";
			const suffix = range.end < text.length ? "…" : "";
			const snippet = `${prefix}${text.slice(range.start, range.end).replace(/\s+/g, " ").trim()}${suffix}`;
			const counts = contained
				.map(result => `${overflow ? result.id : `\"${result.query}\"`} ×${result.count}`)
				.join(", ");
			sections.push(`${index + 1}. ${counts}\n${snippet}`);
			returnedMatches += contained.reduce((total, result) => total + result.count, 0);
		}
		if (missingNotice) sections.push(missingNotice);
		if (omitted.length > 0) sections.push(`No representative excerpt: ${omitted.join(", ")}.`);
		if (returnedMatches < matches.length) sections.push(`Showing ${returnedMatches} of ${matches.length} matches.`);
		return { text: sections.join("\n\n"), matchCount: matches.length, returnedMatches, queryResults };
	}

	const fullRanges = contextRanges(text.length, matches);
	if (matches.length <= MAX_DIRECT_MATCHES
		&& fullRanges.reduce((total, { start, end }) => total + Math.max(0, end - start), 0) <= MAX_DIRECT_CONTEXT_CHARS) {
		const direct = formatRanges(fullRanges);
		if (direct.returnedMatches === matches.length && direct.text.length <= MAX_OUTPUT_CHARS) return direct;
	}
	const full = measure(fullRanges);
	if (full.returnedMatches === matches.length && full.length <= MAX_OUTPUT_CHARS) return formatRanges(fullRanges);

	let ranges: Range[] = [];
	let omitted = matchingQueries.map(result => result.id);
	if (measure(ranges, true, omitted).length > MAX_OUTPUT_CHARS) {
		const text = `${heading}\n\nUnable to format bounded excerpts: query metadata exceeds ${MAX_OUTPUT_CHARS} characters.\n\nShowing 0 of ${matches.length} matches.`;
		return { text, matchCount: matches.length, returnedMatches: 0, queryResults };
	}
	const witnesses: Match[] = [];
	for (const { id, matches: queryMatches } of matchingQueries) {
		const proposedOmitted = omitted.filter(queryId => queryId !== id);
		let selected: { witness: Match; ranges: Range[]; length: number } | undefined;
		for (const witness of queryMatches) {
			const proposed = mergeRanges([...ranges, witness]);
			const { length } = measure(proposed, true, proposedOmitted);
			// Witnesses are in document order, so a tie keeps the earlier occurrence.
			if (length <= MAX_OUTPUT_CHARS && (!selected || length < selected.length)) {
				selected = { witness, ranges: proposed, length };
			}
		}
		if (selected) {
			ranges = selected.ranges;
			omitted = proposedOmitted;
			witnesses.push(selected.witness);
		}
	}
	for (const witness of witnesses) {
		const proposed = mergeRanges([...ranges, {
			start: Math.max(0, witness.start - CONTEXT_CHARS),
			end: Math.min(text.length, witness.end + CONTEXT_CHARS),
		}]);
		if (measure(proposed, true, omitted).length <= MAX_OUTPUT_CHARS) ranges = proposed;
	}
	const allOccurrences = mergeRanges([...ranges, ...matches]);
	if (measure(allOccurrences, true, omitted).length <= MAX_OUTPUT_CHARS) ranges = allOccurrences;
	return formatRanges(ranges, true, omitted);
}
