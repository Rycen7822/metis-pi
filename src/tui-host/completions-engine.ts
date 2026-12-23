import { readdirSync } from "node:fs";
import os from "node:os";
import path from "node:path";
import { matchSkillContext } from "../skills/input.ts";
import type { NativeAuthController } from "./auth-ops.ts";
import { resolveAvailableModels } from "./control-ops.ts";
import { emptyCompletionResult } from "./metis-bridges/bridge-helpers.ts";
import {
	buildCompletionResult,
	formatPathCompletionToken,
	formatSkillCompletionItems,
	toUtf16Cursor,
} from "./metis-bridges/completions.ts";
import type { PiAgentSessionLike, PiModelRuntimeLike, PiRegisteredCommandLike } from "./pi-runtime-types.ts";
import type { CompletionItem, CompletionQueryPayload, CompletionResultPayload } from "./protocol-types.ts";

export const THINKING_LEVEL_LIST = ["off", "minimal", "low", "medium", "high", "xhigh", "max"] as const;

const BUILTIN_SLASH_COMMAND_CATALOG: ReadonlyArray<{
	name: string;
	description: string;
	argumentHint?: string;
}> = [
	{ name: "settings", description: "Open settings menu" },
	{ name: "model", description: "Select model (opens selector UI)", argumentHint: "<provider/model>" },
	{ name: "tree", description: "Navigate session tree (switch branches)" },
	{ name: "thinking", description: "Set thinking level", argumentHint: "<level>" },
	{ name: "scoped-models", description: "Enable/disable models for Ctrl+P cycling" },
	{ name: "export", description: "Export session (HTML default, or specify path: .html/.jsonl)" },
	{ name: "import", description: "Import a JSONL session, preserving its ID and working directory" },
	{ name: "share", description: "Share session info / export path" },
	{ name: "bug", description: "Report an issue or inspect diagnostics", argumentHint: "<description>" },
	{ name: "copy", description: "Copy last agent message to clipboard" },
	{ name: "name", description: "Set session display name" },
	{ name: "session", description: "Show session info and stats" },
	{ name: "changelog", description: "Show changelog entries" },
	{ name: "hotkeys", description: "Show all keyboard shortcuts" },
	{ name: "fork", description: "Create a new fork from a previous user message" },
	{ name: "clone", description: "Duplicate the current session at the current position" },
	{ name: "trust", description: "Save project trust decision for future sessions" },
	{ name: "login", description: "Configure provider authentication", argumentHint: "<provider>" },
	{ name: "logout", description: "Remove provider authentication" },
	{ name: "new", description: "Start a new session" },
	{ name: "compact", description: "Manually compact the session context" },
	{ name: "resume", description: "Resume another session" },
	{ name: "reload", description: "Reload keybindings, extensions, skills, prompts, themes, and context files" },
	{ name: "hibernate", description: "Hibernate Node backend (0 MiB idle RAM)" },
	{ name: "debug", description: "Show native TUI and session diagnostics" },
	{ name: "quit", description: "Quit metis" },
	{ name: "exit", description: "Quit metis" },
];

const PATH_SKIP_DIRS = new Set([".git", "node_modules", "target", ".work", "dist", ".next", "__pycache__"]);

interface SlashCommandEntry {
	name: string;
	lowerName: string;
	description?: string;
	getArgumentCompletions?: PiRegisteredCommandLike["getArgumentCompletions"];
}

function formatSlashDescription(description?: string, argumentHint?: string): string | undefined {
	const desc = description?.trim() ?? "";
	const hint = argumentHint?.trim() ?? "";
	if (hint && desc) return `${hint} — ${desc}`;
	return hint || desc || undefined;
}

function matchFuzzyQuery(needleLower: string, textLower: string): number | null {
	if (needleLower.length === 0) return 0;
	if (needleLower.length > textLower.length) return null;
	const positions: number[] = [];
	const alignFrom = (start: number): boolean => {
		positions.length = 0;
		let next = start;
		for (const ch of needleLower) {
			const idx = textLower.indexOf(ch, next);
			if (idx === -1) return false;
			positions.push(idx);
			next = idx + 1;
		}
		return true;
	};
	if (!alignFrom(0)) return null;
	const scoreAt = (pos: readonly number[]) => {
		let score = 0;
		let prev = -1;
		let run = 0;
		for (const p of pos) {
			if (prev === p - 1) {
				run += 1;
				score -= run * 5;
			} else {
				run = 0;
				if (prev >= 0) score += (p - prev - 1) * 2;
			}
			if (p === 0 || /[\s\-_./:]/.test(textLower[p - 1]!)) score -= 10;
			score += p * 0.1;
			prev = p;
		}
		return score;
	};
	let best = scoreAt(positions);
	const anchor = needleLower.match(/^(?:[a-z]{2,}|[0-9]{2,})/)?.[0] ?? needleLower;
	for (let start = textLower.indexOf(anchor, positions[0]! + 1); start !== -1; start = textLower.indexOf(anchor, start + 1)) {
		if (!alignFrom(start)) break;
		best = Math.min(best, scoreAt(positions));
	}
	if (needleLower === textLower) best -= 100;
	return best;
}

function fuzzyScoreQuery(needleLower: string, textLower: string): number | null {
	const primary = matchFuzzyQuery(needleLower, textLower);
	const parts = /^([a-z]+)([0-9]+)$/.exec(needleLower) ?? /^([0-9]+)([a-z]+)$/.exec(needleLower);
	if (!parts) return primary;
	const swapped = matchFuzzyQuery(`${parts[2]}${parts[1]}`, textLower);
	if (swapped === null) return primary;
	const swappedScore = swapped + 5;
	return primary !== null && primary <= swappedScore ? primary : swappedScore;
}

const RANK_SEARCH_PENALTY = 5;

function fuzzyFilterSlash<T>(
	items: readonly T[],
	query: string,
	getText: (item: T) => string,
	getPenalty?: (item: T) => number,
): T[] {
	const tokens = query.trim().toLowerCase().split(/[\s/]+/).filter(Boolean);
	if (tokens.length === 0) return [...items];
	const scored: Array<{ item: T; score: number }> = [];
	for (const item of items) {
		const textLower = getText(item).toLowerCase();
		let total = 0;
		let ok = true;
		for (const tok of tokens) {
			const s = fuzzyScoreQuery(tok, textLower);
			if (s === null) {
				ok = false;
				break;
			}
			total += s;
		}
		if (ok) scored.push({ item, score: total + (getPenalty ? getPenalty(item) : 0) });
	}
	scored.sort((a, b) => a.score - b.score);
	return scored.map((entry) => entry.item);
}

function formatPathCompletionItem(
	rel: string,
	label: string,
	isDir: boolean,
	isAt: boolean,
	isQuoted: boolean,
): CompletionItem {
	const token = formatPathCompletionToken(rel, isAt, isQuoted);
	return {
		value: isDir ? token : `${token} `,
		label,
		description: rel,
		kind: isDir ? "directory" : "file",
	};
}

function completeFilePaths(
	cwd: string,
	rawPrefix: string,
	limit: number,
	isAt: boolean,
	isQuoted: boolean,
): CompletionItem[] {
	const items: CompletionItem[] = [];
	const hasDirSep = rawPrefix.includes("/") || rawPrefix.startsWith("~/") || rawPrefix.startsWith(".");
	if (hasDirSep) {
		const expandedPrefix = rawPrefix.startsWith("~/") ? path.join(os.homedir(), rawPrefix.slice(2)) : rawPrefix;
		const slashIdx = expandedPrefix.lastIndexOf("/");
		const dirPart = slashIdx >= 0 ? expandedPrefix.slice(0, slashIdx + 1) : "";
		const origSlashIdx = rawPrefix.lastIndexOf("/");
		const displayDir = origSlashIdx >= 0 ? rawPrefix.slice(0, origSlashIdx + 1) : "";
		const baseNeedle = (slashIdx >= 0 ? expandedPrefix.slice(slashIdx + 1) : expandedPrefix).toLowerCase();
		const scanDir = path.isAbsolute(dirPart) ? dirPart : path.resolve(cwd, dirPart || ".");
		try {
			for (const ent of readdirSync(scanDir, { withFileTypes: true })) {
				if (ent.name.startsWith(".") && !baseNeedle.startsWith(".")) continue;
				if (baseNeedle && !ent.name.toLowerCase().includes(baseNeedle)) continue;
				const isDir = ent.isDirectory();
				const label = `${ent.name}${isDir ? "/" : ""}`;
				items.push(formatPathCompletionItem(`${displayDir}${label}`, label, isDir, isAt, isQuoted));
				if (items.length >= limit) break;
			}
		} catch {}
		return items;
	}

	const needle = rawPrefix.toLowerCase();
	const candidates: Array<{ name: string; rel: string; isDir: boolean; score: number }> = [];
	const queue: Array<{ abs: string; rel: string; depth: number }> = [{ abs: cwd, rel: "", depth: 0 }];
	let visited = 0;
	while (queue.length > 0 && visited < 2500) {
		const cur = queue.shift()!;
		let entries;
		try {
			entries = readdirSync(cur.abs, { withFileTypes: true });
		} catch {
			continue;
		}
		for (const ent of entries) {
			visited += 1;
			if (ent.name.startsWith(".") && !needle.startsWith(".")) continue;
			const isDir = ent.isDirectory();
			if (isDir && PATH_SKIP_DIRS.has(ent.name)) continue;
			const label = `${ent.name}${isDir ? "/" : ""}`;
			const rel = cur.rel ? `${cur.rel}/${label}` : label;
			const lowerName = ent.name.toLowerCase();
			let score = -1;
			if (!needle) {
				score = cur.depth === 0 ? 100 : -1;
			} else if (lowerName.startsWith(needle)) {
				score = 300 - cur.depth * 10 - rel.length * 0.01;
			} else if (lowerName.includes(needle)) {
				score = 200 - cur.depth * 10 - rel.length * 0.01;
			} else if (rel.toLowerCase().includes(needle)) {
				score = 120 - cur.depth * 10 - rel.length * 0.01;
			}
			if (score >= 0) {
				candidates.push({ name: label, rel, isDir, score });
			}
			if (isDir && cur.depth < 4 && (needle.length > 0 || cur.depth < 1)) {
				queue.push({ abs: path.join(cur.abs, ent.name), rel: cur.rel ? `${cur.rel}/${ent.name}` : ent.name, depth: cur.depth + 1 });
			}
		}
	}
	candidates.sort((a, b) => b.score - a.score || a.rel.localeCompare(b.rel));
	return candidates.slice(0, limit).map((c) => formatPathCompletionItem(c.rel, c.name, c.isDir, isAt, isQuoted));
}

export class HostCompletionEngine {
	private cache:
		| {
				session: PiAgentSessionLike;
				extRunner: PiAgentSessionLike["extensionRunner"];
				templates: PiAgentSessionLike["promptTemplates"];
				resourceLoader: PiAgentSessionLike["resourceLoader"];
				commands: Map<string, SlashCommandEntry>;
				list: SlashCommandEntry[];
		  }
		| undefined;

	invalidate(): void {
		this.cache = undefined;
	}

	private getSlashCommands(session: PiAgentSessionLike) {
		if (
			this.cache &&
			this.cache.session === session &&
			this.cache.extRunner === session.extensionRunner &&
			this.cache.templates === session.promptTemplates &&
			this.cache.resourceLoader === session.resourceLoader
		) {
			return this.cache;
		}
		const commands = new Map<string, SlashCommandEntry>();
		for (const builtin of BUILTIN_SLASH_COMMAND_CATALOG) {
			const desc = formatSlashDescription(builtin.description, builtin.argumentHint);
			commands.set(builtin.name, {
				name: builtin.name,
				lowerName: builtin.name.toLowerCase(),
				...(desc ? { description: desc } : {}),
			});
		}
		for (const tpl of session.promptTemplates ?? []) {
			if (tpl.name && !commands.has(tpl.name)) {
				commands.set(tpl.name, {
					name: tpl.name,
					lowerName: tpl.name.toLowerCase(),
					...(tpl.description ? { description: tpl.description } : {}),
				});
			}
		}
		for (const extCmd of session.extensionRunner?.getRegisteredCommands?.() ?? []) {
			const name = extCmd.invocationName || extCmd.name;
			if (!name) continue;
			const desc = formatSlashDescription(extCmd.description, extCmd.argumentHint);
			const existing = commands.get(name);
			if (!existing) {
				commands.set(name, {
					name,
					lowerName: name.toLowerCase(),
					...(desc ? { description: desc } : {}),
					...(extCmd.getArgumentCompletions ? { getArgumentCompletions: extCmd.getArgumentCompletions } : {}),
				});
			} else if (extCmd.getArgumentCompletions) {
				existing.getArgumentCompletions = extCmd.getArgumentCompletions;
			}
		}
		for (const skill of session.resourceLoader?.getSkills?.().skills ?? []) {
			const name = `skill:${skill.name}`;
			if (skill.name && !commands.has(name)) {
				commands.set(name, {
					name,
					lowerName: name.toLowerCase(),
					...(skill.description ? { description: skill.description } : {}),
				});
			}
		}
		this.cache = {
			session,
			extRunner: session.extensionRunner,
			templates: session.promptTemplates,
			resourceLoader: session.resourceLoader,
			commands,
			list: [...commands.values()],
		};
		return this.cache;
	}

	async query(
		req: CompletionQueryPayload,
		signal: AbortSignal,
		session: PiAgentSessionLike,
		auth: NativeAuthController,
		modelRuntime: PiModelRuntimeLike | undefined,
	): Promise<CompletionResultPayload> {
		if (signal.aborted) return emptyCompletionResult(req);
		const rawLimit = req.limit ?? (req.trigger === "slash" || req.trigger === "argument" ? 200 : 20);
		const limit = Math.max(1, Math.min(500, rawLimit));
		const line = req.lineText ?? "";
		const cursorUtf16 = toUtf16Cursor(line, req.cursor, req.coordUnit);
		const buildResult = (startUtf16: number, items: CompletionItem[]): CompletionResultPayload =>
			buildCompletionResult(req, line, startUtf16, cursorUtf16, items);

		const beforeCursor = line.slice(0, cursorUtf16);
		const skillCtx = matchSkillContext(beforeCursor);
		if (skillCtx) {
			const skills = session.resourceLoader?.getSkills?.().skills ?? [];
			const items = formatSkillCompletionItems(skills, skillCtx.trigger, skillCtx.needle, 20);
			return buildResult(cursorUtf16 - skillCtx.partial.length, items);
		}

		const trimmedBefore = beforeCursor.trimStart();
		const leadingWs = beforeCursor.length - trimmedBefore.length;
		const quotedAt = /(?:^|[\s([{"'`])@"([^"]*)$/.exec(beforeCursor);
		const bareAt = quotedAt ? null : /(?:^|[\s([{"'`])@([^\s"'`)\]}]*)$/.exec(beforeCursor);
		if (!trimmedBefore.startsWith("/") || quotedAt || bareAt) {
			const isPathTrigger = req.trigger === "path" || req.trigger === "manual";
			const bareQuoted =
				!quotedAt && !bareAt && isPathTrigger ? /(?:^|[\s([{])"([^"]*)$/.exec(beforeCursor) : null;
			const pathMatch =
				!trimmedBefore.startsWith("/") && !quotedAt && !bareAt && !bareQuoted && isPathTrigger
					? /(?:^|[\s([{"'`])([^\s"'`)\]}]*)$/.exec(beforeCursor)
					: null;
			if (!quotedAt && !bareAt && !bareQuoted && !pathMatch) return emptyCompletionResult(req);

			const isAt = Boolean(quotedAt || bareAt);
			const isQuoted = Boolean(quotedAt || bareQuoted);
			const rawPrefix = (quotedAt?.[1] ?? bareAt?.[1] ?? bareQuoted?.[1] ?? pathMatch?.[1] ?? "").replace(/\\/g, "/");
			const tokenLen =
				isQuoted && !bareQuoted
					? rawPrefix.length + 2
					: isAt || bareQuoted
						? rawPrefix.length + 1
						: rawPrefix.length;
			const tokenStart = Math.max(0, beforeCursor.length - tokenLen);
			const cwd = session.sessionManager.getCwd?.() ?? process.cwd();
			return buildResult(tokenStart, completeFilePaths(cwd, rawPrefix, limit, isAt, isQuoted));
		}

		const { commands, list } = this.getSlashCommands(session);
		const wsIdx = trimmedBefore.search(/\s/);
		if (wsIdx === -1) {
			const needle = trimmedBefore.slice(1);
			let matched: SlashCommandEntry[];
			if (needle.length === 0) {
				matched = list;
			} else {
				const bareMatches = fuzzyFilterSlash(list, needle, (c) =>
					c.name.startsWith("skill:") ? c.name.slice("skill:".length) : c.name,
				);
				const bareSet = new Set(bareMatches);
				const fullOnly = fuzzyFilterSlash(
					list.filter((c) => c.name.startsWith("skill:") && !bareSet.has(c)),
					needle,
					(c) => c.name,
				);
				matched = [...bareMatches, ...fullOnly];
			}
			const items: CompletionItem[] = matched.slice(0, limit).map((c) => ({
				value: `/${c.name} `,
				label: `/${c.name}`,
				...(c.description ? { description: c.description } : {}),
				kind: "command",
			}));
			return buildResult(leadingWs, items);
		}

		const cmdName = trimmedBefore.slice(1, wsIdx);
		const argStartUtf16 = leadingWs + wsIdx + 1;
		const argPrefix = beforeCursor.slice(argStartUtf16);
		let rawArgs: Array<{ value: string; label?: string; description?: string }> = [];
		const cmd = commands.get(cmdName);
		if (cmd?.getArgumentCompletions) {
			const resolved = await cmd.getArgumentCompletions(argPrefix);
			if (signal.aborted) return emptyCompletionResult(req);
			if (Array.isArray(resolved)) rawArgs = resolved;
		} else if (cmdName === "thinking") {
			const supported = session.getAvailableThinkingLevels?.();
			const levels = supported && supported.length > 0 ? supported : THINKING_LEVEL_LIST;
			rawArgs = fuzzyFilterSlash(levels, argPrefix, (lvl) => lvl).map((lvl) => ({ value: lvl, label: lvl }));
		} else if (cmdName === "login") {
			const { providers } = await auth.listProviders();
			if (signal.aborted) return emptyCompletionResult(req);
			rawArgs = fuzzyFilterSlash(
				providers,
				argPrefix,
				(p) => `${p.id} ${p.name}${p.loginLabel ? ` ${p.loginLabel}` : ""}`,
			).map((p) => ({
				value: p.id,
				label: p.id,
				description: p.loginLabel ?? p.name,
			}));
		} else if (cmdName === "model") {
			const scoped = session.scopedModels ?? [];
			const models =
				scoped.length > 0 ? scoped.map((entry) => entry.model) : await resolveAvailableModels(modelRuntime);
			if (signal.aborted) return emptyCompletionResult(req);
			rawArgs = fuzzyFilterSlash(
				models,
				argPrefix,
				(m) => `${m.id} ${m.provider} ${m.provider}/${m.id}${m.name ? ` ${m.name}` : ""}${m.label ? ` ${m.label}` : ""}`,
				(m) => (m.rank ?? 0) * RANK_SEARCH_PENALTY,
			).map((m) => ({
				value: `${m.provider}/${m.id}`,
				label: m.id,
				description: m.label ? `${m.provider} · ${m.label}` : m.provider,
			}));
		}

		const items: CompletionItem[] = rawArgs.slice(0, limit).map((item) => ({
			value: item.value,
			label: item.label ?? item.value,
			...(item.description ? { description: item.description } : {}),
			kind: "argument",
		}));
		return buildResult(argStartUtf16, items);
	}
}
