import { execFile } from "node:child_process";
import { readdir } from "node:fs/promises";
import { join } from "node:path";
import { promisify } from "node:util";
import { readSessionLines } from "./session-file.ts";

const run = promisify(execFile);

export interface FileMatchCount {
	path: string;
	/** Each matching JSONL line counts once, regardless of occurrences. */
	count: number;
}

function requireQuery(query: string): void {
	if (query.length === 0) {
		throw new Error("Search query must not be empty.");
	}
}

function deadline(signal: AbortSignal | undefined, ms: number): AbortSignal {
	return signal ? AbortSignal.any([signal, AbortSignal.timeout(ms)]) : AbortSignal.timeout(ms);
}

async function externalSearch(command: "rg" | "grep", args: string[], signal: AbortSignal): Promise<string | undefined> {
	signal.throwIfAborted();
	try {
		const { stdout } = await run(command, args, { encoding: "utf8", signal, maxBuffer: 8 * 1024 * 1024 });
		return stdout;
	} catch (error) {
		signal.throwIfAborted();
		if ((error as { code?: unknown }).code === 1) return "";
		// Missing or failed external search falls back to the same line contract.
		return undefined;
	}
}

async function* sessionFiles(dir: string, signal: AbortSignal, ext: ".jsonl" | ".db" | "both"): AsyncGenerator<string> {
	signal.throwIfAborted();
	let entries;
	try { entries = await readdir(dir, { withFileTypes: true }); }
	catch { signal.throwIfAborted(); return; }
	for (const entry of entries) {
		signal.throwIfAborted();
		const path = join(dir, entry.name);
		if (entry.isDirectory()) yield* sessionFiles(path, signal, ext);
		else if (entry.isFile()) {
			const match = ext === "both"
				? entry.name.endsWith(".jsonl") || entry.name.endsWith(".db")
				: entry.name.endsWith(ext);
			if (match) yield path;
		}
	}
}

function countsOf(output: string): FileMatchCount[] {
	return output.trim().split("\n").filter(Boolean).flatMap(line => {
		const colon = line.lastIndexOf(":");
		const count = Number(line.slice(colon + 1));
		return colon >= 0 && Number.isInteger(count) && count > 0 ? [{ path: line.slice(0, colon), count }] : [];
	});
}

/** A shared deadline covers external attempts and the streaming Node fallback. */
export async function searchFiles(query: string, dir: string, callerSignal?: AbortSignal): Promise<FileMatchCount[]> {
	requireQuery(query);
	callerSignal?.throwIfAborted();
	// JSONL records occupy one physical line. Do not let external tools turn a
	// literal newline into multiple independent search patterns.
	if (/[\r\n]/.test(query)) return [];
	const signal = deadline(callerSignal, 10_000);
	const needle = query.toLowerCase();
	const results: FileMatchCount[] = [];
	let externalMatched = false;
	for (const [command, args] of [
		["rg", ["-i", "-c", "-F", "--hidden", "--no-ignore", "--glob", "*.jsonl", "--", query, dir]],
		["grep", ["-r", "-i", "-c", "-F", "--include=*.jsonl", "--", query, dir]],
	] as const) {
		const output = await externalSearch(command, [...args], signal);
		if (output !== undefined) {
			results.push(...countsOf(output));
			externalMatched = true;
			break;
		}
	}
	for await (const path of sessionFiles(dir, signal, externalMatched ? ".db" : "both")) {
		let count = 0;
		try {
			for await (const line of readSessionLines(path, signal)) {
				if (line.toLowerCase().includes(needle)) count++;
			}
		} catch { signal.throwIfAborted(); continue; }
		if (count) results.push({ path, count });
	}
	signal.throwIfAborted();
	return results;
}

export async function searchLines(query: string, path: string, limit: number, callerSignal?: AbortSignal): Promise<string[]> {
	requireQuery(query);
	callerSignal?.throwIfAborted();
	if (/[\r\n]/.test(query)) return [];
	if (!Number.isInteger(limit) || limit < 1) throw new Error("Search line limit must be a positive integer.");
	const signal = deadline(callerSignal, 5_000);
	if (!path.toLowerCase().endsWith(".db")) {
		for (const command of ["rg", "grep"] as const) {
			const output = await externalSearch(command, ["-i", "-F", "-m", String(limit), "--", query, path], signal);
			if (output !== undefined) return output.trimEnd().split("\n").filter(Boolean);
		}
	}
	const matches: string[] = [];
	try {
		const needle = query.toLowerCase();
		for await (const line of readSessionLines(path, signal)) {
			if (line.toLowerCase().includes(needle)) matches.push(line);
			if (matches.length === limit) break;
		}
	} catch { signal.throwIfAborted(); }
	signal.throwIfAborted();
	return matches;
}
