// Maintained by metis-pi. Upstream: https://github.com/ogulcancelik/pi-extensions/tree/main/packages/pi-session-recall
// Source version: 1.0.7; commit: 92964e4c7023ae88788181bb2eeea4497a97de9d
// Local changes use Metis TOML and the host ModelRuntime. See METIS.md.


import { createRequire } from "node:module";
import type { Model, Api } from "@earendil-works/pi-ai";
import type { ExtensionAPI, ExtensionContext, ToolDefinition } from "@earendil-works/pi-coding-agent";
import {
	getAgentDir,
	convertToLlm,
} from "@earendil-works/pi-coding-agent";
import { Type, type TSchema } from "typebox";
import { existsSync } from "node:fs";
import { join, resolve } from "node:path";
import { homedir } from "node:os";
import { isMetisConfigTable, readMetisConfig } from "../configuration/store.ts";
import { createRecallRequest } from "./context.ts";
import { searchFiles, searchLines } from "./search.ts";
import { loadQueryHistory } from "./query-history.ts";
import { recallScope, searchRecall } from "./runtime.ts";
import { safeText } from "../presentation/terminal-text.ts";

let cachedRecallUi:
	| {
			getMarkdownTheme: (typeof import("@earendil-works/pi-coding-agent"))["getMarkdownTheme"];
			Container: (typeof import("@earendil-works/pi-tui"))["Container"];
			Markdown: (typeof import("@earendil-works/pi-tui"))["Markdown"];
			Spacer: (typeof import("@earendil-works/pi-tui"))["Spacer"];
			Text: (typeof import("@earendil-works/pi-tui"))["Text"];
			toolGutter: (typeof import("../presentation/components/tool-layout.ts"))["toolGutter"];
	  }
	| undefined;

function loadRecallUiSync() {
	if (!cachedRecallUi) {
		const req = createRequire(import.meta.url);
		const codingAgent = req("@earendil-works/pi-coding-agent") as typeof import("@earendil-works/pi-coding-agent");
		const tui = req("@earendil-works/pi-tui") as typeof import("@earendil-works/pi-tui");
		const layout = req("../presentation/components/tool-layout.ts") as typeof import("../presentation/components/tool-layout.ts");
		cachedRecallUi = {
			getMarkdownTheme: codingAgent.getMarkdownTheme,
			Container: tui.Container,
			Markdown: tui.Markdown,
			Spacer: tui.Spacer,
			Text: tui.Text,
			toolGutter: layout.toolGutter,
		};
	}
	return cachedRecallUi;
}


function resolveQueryModel(ctx: ExtensionContext): Model<Api> | undefined {
	const section = readMetisConfig(getAgentDir()).config["sessionRecall"];
	const identifier = isMetisConfigTable(section) ? section["queryModel"] : undefined;
	if (typeof identifier === "string" && identifier !== "default") {
		const slash = identifier.indexOf("/");
		if (slash > 0 && slash < identifier.length - 1) {
			const found = ctx.modelRegistry.find(identifier.slice(0, slash), identifier.slice(slash + 1));
			if (found) return found;
		}
	}
	return ctx.model;
}


const encodeProjectPath = (path: string) => path.replace(/^[/\\]/, "").replace(/[/\\:]/g, "-");

/** Preserve the native default tree; a custom session store is authoritative. */
export function getSessionsDir(ctx: ExtensionContext): string {
	const root = resolve(getAgentDir(), "sessions"), current = ctx.sessionManager.getSessionDir();
	const defaultDir = join(root, `--${encodeProjectPath(resolve(ctx.sessionManager.getCwd()))}--`);
	return current && current !== defaultDir ? current : root;
}

/**
 * Extract a readable project name from the encoded session directory path.
 * Session dirs are encoded as: --home-user-projects-myapp--
 * We strip the home directory prefix and convert dashes back to slashes.
 *
 * Uses the same encoding scheme as session-manager:
 *   cwd.replace(/^[/\\]/, "").replace(/[/\\:]/g, "-")
 * This handles both Unix (/) and Windows (\, C:\) paths.
 */
function projectFromPath(sessionPath: string): string {
	const match = sessionPath.match(/sessions[/\\](--.*?--)[/\\]/);
	if (!match || !match[1]) return "unknown project";

	let encoded = match[1].slice(2, -2);

	const homeEncoded = encodeProjectPath(homedir());

	if (encoded.startsWith(homeEncoded + "-")) {
		encoded = encoded.slice(homeEncoded.length + 1);
	} else if (encoded === homeEncoded) {
		return "~";
	}

	return encoded.replace(/-/g, "/") || "~";
}

function dateFromPath(sessionPath: string): string {
	const match = sessionPath.match(/(\d{4}-\d{2}-\d{2})T/);
	return match?.[1] ?? "unknown";
}

function extractMessageText(jsonLine: string): { role: string; text: string } | null {
	try {
		const entry = JSON.parse(jsonLine);
		if (entry.type !== "message") return null;
		const msg = entry.message as { role?: unknown; content?: unknown } | undefined;
		if (typeof msg?.role !== "string") return null;
		const role = msg.role;
		const texts = typeof msg.content === "string" ? msg.content : Array.isArray(msg.content)
			? msg.content.filter((block): block is { type: "text"; text: string } =>
				block?.type === "text" && typeof block.text === "string").map(block => block.text).join(" ")
			: "";
		if (!texts) return null;
		return { role, text: texts };
	} catch {
		return null;
	}
}

function snippetAround(text: string, keyword: string, radius = 100): string {
	const lower = text.toLowerCase();
	const idx = lower.indexOf(keyword.toLowerCase());
	if (idx === -1) return text.slice(0, radius * 2);
	const start = Math.max(0, idx - radius);
	const end = Math.min(text.length, idx + keyword.length + radius);
	const prefix = start > 0 ? "..." : "";
	const suffix = end < text.length ? "..." : "";
	return prefix + text.slice(start, end) + suffix;
}

const MAX_SEARCH_RESULTS = 10;
const MAX_SNIPPETS_PER_SESSION = 3;


export default function sessionRecallExtension(pi: ExtensionAPI, options: {
	registerTool?: <T extends TSchema, D = unknown>(action: string, tool: ToolDefinition<T, D>) => void;
	toolName?: string;
} = {}) {
	const registerTool = <T extends TSchema, D = unknown>(action: string, tool: ToolDefinition<T, D>) => {
		const result = tool.renderResult;
		if (result) tool.renderResult = (value, options, theme, context) => loadRecallUiSync().toolGutter(result(value, options, theme, context), theme);
		if (options.registerTool) options.registerTool(action, tool);
		else pi.registerTool(tool);
	};
	const searchName = options.toolName ? `${options.toolName} action=search` : "session_search";
	const queryName = options.toolName ? `${options.toolName} action=query` : "session_query";

	registerTool("search", {
		name: "session_search",
		label: "Session Search",
		description:
			"Find past sessions. Default literal mode matches exact phrase text in JSONL; mode=hybrid searches indexed history " +
			"with local BM25 and Bekko128. For deeper evidence search use explicit mode=enhanced if local models are configured. " +
			"Hybrid and enhanced modes support scope selection. In literal mode: " +
			"Use one exact token or phrase. Spaces are exact spaces in an exact phrase, " +
			"so only use spaces for wording you expect appeared in the session, such as an error message. " +
			"Good examples: `libc++abi`, `Cannot find module '@sinclair/typebox'`, `Blender VAT bake`. " +
			"Bad example: `build ci c lib dependency ghostty` because that searches for one exact phrase, not separate keywords. " +
			"Do not combine independent keywords into one search string. If you need multiple unrelated terms, call session_search multiple times. " +
			`Returns up to ${MAX_SEARCH_RESULTS} readable results and discloses omitted matches; refine the query if limited. ` +
			`After finding a likely session, use ${queryName} for semantic questions.`,
		renderResult: (result, options, theme) => {
			const { Container, Markdown, Spacer, Text, getMarkdownTheme } = loadRecallUiSync();
			const container = new Container();
			const text = result.content?.[0]?.type === "text" ? result.content[0].text : "";
			const details = result.details as { matchCount?: number; totalMatches?: number; query?: string; error?: boolean; mode?: string } | undefined;

			if (details?.error || !details?.matchCount) {
				container.addChild(new Text(theme.fg("toolOutput", text), 0, 0));
				return container;
			}

			const total = details.totalMatches ?? details.matchCount;
			const count = total > details.matchCount ? `Showing ${details.matchCount} of ${total} sessions` :
				`${details.matchCount} session${details.matchCount > 1 ? "s" : ""}`;
			const summary = details?.mode === "hybrid" || details?.mode === "enhanced" ? text.split("\n", 1)[0] : `${count} matching "${details.query}"`;
			container.addChild(new Text(theme.fg("toolOutput", summary), 0, 0));

			if (options.expanded) {
				container.addChild(new Spacer(1));
				const body = text.replace(/^[^\n]*\n\n/, "");
				container.addChild(
					new Markdown(body, 0, 0, getMarkdownTheme(), {
						color: (text: string) => theme.fg("toolOutput", text),
					}),
				);
			}

			return container;
		},
		parameters: Type.Object({
			query: Type.String({
				minLength: 1,
				description: "Exact token or phrase in literal mode; keywords or a natural-language description in hybrid or enhanced mode.",
			}),
			mode: Type.Optional(Type.Union([Type.Literal("literal"), Type.Literal("hybrid"), Type.Literal("enhanced")])),
			scope: Type.Optional(recallScope),
		}),

		async execute(_toolCallId, params, signal, _onUpdate, ctx) {
			const { query } = params;
			const sessionsDir = getSessionsDir(ctx);

			const errorResult = (text: string) => ({
				content: [{ type: "text" as const, text }],
				details: { error: true },
			});

			if (!existsSync(sessionsDir)) {
				return errorResult("No sessions directory found.");
			}

			try {
				signal?.throwIfAborted();
				if (params.mode === "hybrid" || params.mode === "enhanced") {
					const result = await searchRecall(
						getAgentDir(), sessionsDir, ctx.sessionManager.getCwd(), query, params.scope, signal, params.mode,
					);
					if (result.enhanced) {
						const { evidence, matchCount, outputTokens, outputCap } = result.enhanced;
						return {
							content: [{ type: "text" as const, text: `Enhanced Recall: ${matchCount} sessions\n\n${safeText(evidence)}` }],
							details: { mode: "enhanced", matchCount, outputTokens, outputCap },
						};
					}
					const matches = result.results?.sessions ?? [];
					const coverage = result.coverage.complete ? "complete" : "partial";
					const reasons = result.reason ? ` (${safeText(result.reason)})` : "";
					const counts = `${result.coverage.indexedSources} indexed, ${result.coverage.pendingSources} pending, ` +
						`${result.coverage.incompleteSources} incomplete`;
					const fallback = result.enhancedReason ? ` (enhanced fallback: ${safeText(result.enhancedReason)})` : "";
					const summary = `Hybrid Recall: ${matches.length} sessions · ${coverage} coverage${reasons} · ${counts}${fallback}`;
					const body = matches.map(session => {
						const snippets = session.hits.map(hit => `  [${hit.role} · ${safeText(hit.entryId)}] ${safeText(hit.text)}`);
						return [`Session: ${safeText(session.sessionPath)}`, ...snippets].join("\n");
					});
					if (coverage === "partial") body.push("Index coverage is incomplete. Use literal search for unindexed history.");
					return {
						content: [{ type: "text" as const, text: [summary, ...body].join("\n\n") }],
						details: {
							mode: "hybrid", matchCount: matches.length, coverage, reason: result.reason,
							indexedSources: result.coverage.indexedSources, pendingSources: result.coverage.pendingSources,
							incompleteSources: result.coverage.incompleteSources,
							engine: result.results?.engine, sessions: matches,
							...(result.enhancedReason ? { enhancedReason: result.enhancedReason } : {}),
						},
					};
				}
				if (params.scope) return errorResult("Scope selection requires mode=hybrid or mode=enhanced.");
				const allMatches = await searchFiles(query, sessionsDir, signal);

				if (allMatches.length === 0) {
					return {
						content: [
							{
								type: "text" as const,
								text:
									`No sessions found matching "${query}".\n\n` +
									"session_search is literal fixed-string search, not semantic search. " +
									"Retry with one exact distinctive token or phrase, such as a filename, package name, " +
									"error text, function name, issue id, or unique term.",
							},
						],
						details: { matchCount: 0, totalMatches: 0, truncated: false, query },
					};
				}

				const fileMatches = allMatches
					.sort((a, b) => b.count - a.count || b.path.localeCompare(a.path))
					.slice(0, MAX_SEARCH_RESULTS);

				const results: string[] = [];

				for (const { path: filePath, count } of fileMatches) {
					signal?.throwIfAborted();

					const project = projectFromPath(filePath);
					const date = dateFromPath(filePath);

					const matchLines = await searchLines(query, filePath, MAX_SNIPPETS_PER_SESSION, signal);
					if (matchLines.length === 0) continue;

					const snippets: string[] = [];
					for (const line of matchLines) {
						const msg = extractMessageText(line);
						if (!msg) continue;
						const snippet = snippetAround(msg.text, query);
						snippets.push(`  [${msg.role}] ${snippet}`);
					}

					if (snippets.length === 0) continue;

					results.push(
						`**${date}** · \`${project}\` · ${count} match${count > 1 ? "es" : ""}\n` +
							`Session: \`${filePath}\`\n` +
							snippets.join("\n"),
					);
				}

				const details = { matchCount: results.length, totalMatches: allMatches.length,
					truncated: allMatches.length > fileMatches.length, query };
				if (results.length === 0) {
					return {
						content: [
							{
								type: "text" as const,
								text:
									`No readable matches in the first ${fileMatches.length} of ${allMatches.length} matching session files for "${query}".\n\n` +
									"session_search is literal fixed-string search, not semantic search. " +
									"Retry with one exact distinctive token or phrase, such as a filename, package name, " +
									"error text, function name, issue id, or unique term.",
							},
						],
						details,
					};
				}

				const count = results.length < allMatches.length ? `Showing ${results.length} of ${allMatches.length} sessions` :
					`Found ${results.length} session${results.length > 1 ? "s" : ""}`;
				const output = `${count} matching "${query}"${details.truncated ? " (limited; refine the query)" : ""}:\n\n` +
					results.join("\n\n---\n\n");

				return {
					content: [{ type: "text" as const, text: output }],
					details,
				};
			} catch (error) {
				if (signal?.aborted) return { content: [{ type: "text" as const, text: "Search was cancelled." }], details: { cancelled: true } };
				return errorResult(`Error searching sessions: ${error}`);
			}
		},
	});


	registerTool("query", {
		name: "session_query",
		label: "Session Query",
		description:
			`Query a specific session file to get detailed information. Use after ${searchName} to dig into a particular session, ` +
			"or when you already have a session path (e.g., from a handoff). " +
			"Sends the conversation and tool calls, without assistant thinking or tool output, to an LLM for analysis.",
		renderResult: (result, options, theme) => {
			const { Container, Markdown, Spacer, Text, getMarkdownTheme } = loadRecallUiSync();
			const container = new Container();
			const text = result.content?.[0]?.type === "text" ? result.content[0].text : "";
			const match = text.match(/\*\*Query:\*\* (.+?)\n\n---\n\n([\s\S]+)/);

			if (!match) {
				container.addChild(new Text(theme.fg("toolOutput", text), 0, 0));
				return container;
			}

			const [, query, answer] = match;

			if (options.expanded) {
				container.addChild(new Text(theme.bold("Query: ") + theme.fg("accent", query), 0, 0));
				container.addChild(new Spacer(1));
				container.addChild(
					new Markdown(answer.trim(), 0, 0, getMarkdownTheme(), {
						color: (text: string) => theme.fg("toolOutput", text),
					}),
				);
			} else {
				const firstLine = answer
					.trim()
					.split("\n")
					.find((l) => l.trim().length > 0 && !l.startsWith("#") && !l.startsWith("---"))
					?.trim() ?? query;
				const summary = firstLine.length > 120 ? firstLine.slice(0, 120) + "..." : firstLine;
				container.addChild(new Text(theme.fg("toolOutput", summary), 0, 0));
			}

			return container;
		},
		parameters: Type.Object({
			sessionPath: Type.String({
				description:
					"Full path to the session file (e.g., /home/user/.pi/agent/sessions/.../session.jsonl)",
			}),
			question: Type.String({
				description:
					"What you want to know about that session (e.g., 'What files were modified?' or 'What approach was chosen?')",
			}),
		}),

		async execute(_toolCallId, params, signal, onUpdate, ctx) {
			const { sessionPath, question } = params;

			const errorResult = (text: string) => ({
				content: [{ type: "text" as const, text }],
				details: { error: true },
			});

			if (!sessionPath.endsWith(".jsonl")) {
				return errorResult(
					`Error: Invalid session path. Expected a .jsonl file, got: ${sessionPath}`,
				);
			}

			if (!existsSync(sessionPath)) {
				return errorResult(`Error: Session file not found: ${sessionPath}`);
			}

			onUpdate?.({
				content: [{ type: "text", text: `Query: ${question}` }],
				details: { status: "loading", question },
			});

			let projectHistory: Awaited<ReturnType<typeof loadQueryHistory>>;
			try {
				projectHistory = await loadQueryHistory(sessionPath, ctx.cwd, signal);
				signal?.throwIfAborted();
			} catch (err) {
				if (signal?.aborted) return { content: [{ type: "text" as const, text: "Query was cancelled." }], details: { cancelled: true } };
				return errorResult(`Error loading session: ${err}`);
			}

			// Recall reads the historical branch, including messages summarized by
			// compaction. The live request projection would discard that evidence.
			const history = projectHistory();
			if (history.messageCount === 0 && history.messages.length === 0) {
				return {
					content: [
						{ type: "text" as const, text: "Session is empty - no messages found." },
					],
					details: { empty: true },
				};
			}

			let queryModel: Model<Api> | undefined;
			try {
				queryModel = resolveQueryModel(ctx);
			} catch (err) {
				return errorResult(`Error reading session recall configuration: ${err}`);
			}
			if (!queryModel) {
				return errorResult(
					"Error: No model available to analyze the session. " +
					"Configure sessionRecall.queryModel in metis-pi.toml or set up API keys.",
				);
			}

			try {
				const { context, maxTokens, wasWindowed, inputTokenCounter } =
					await createRecallRequest(convertToLlm(history.messages), question, queryModel, signal);
				signal?.throwIfAborted();
				const response = await ctx.modelRegistry.streamSimple(queryModel, context, { signal, maxTokens }).result();
				signal?.throwIfAborted();

				if (response.stopReason === "aborted") {
					return {
						content: [
							{ type: "text" as const, text: "Query was cancelled." },
						],
						details: { cancelled: true },
					};
				}

				if (response.stopReason === "error") {
					const providerError =
						response.errorMessage?.trim() || "The provider returned an error without details.";
					return errorResult(
						`Error querying ${queryModel.provider}/${queryModel.id}: ${providerError}`,
					);
				}

				if (response.content.length === 0) {
					return errorResult(
						`Error querying ${queryModel.provider}/${queryModel.id}: LLM returned an empty response.`,
					);
				}

				const answer = response.content
					.filter(
						(c): c is { type: "text"; text: string } => c.type === "text",
					)
					.map((c) => c.text)
					.join("\n");

				const windowNote = wasWindowed ? ` · windowed` : "";
				return {
					content: [
						{
							type: "text" as const,
							text: `**Query:** ${question}\n\n---\n\n${answer}\n\n*Answered by ${queryModel.id} (${queryModel.provider})${windowNote}*`,
						},
					],
					details: {
						sessionPath,
						question,
						messageCount: history.messageCount,
						wasWindowed,
						inputTokenCounter,
					},
				};
			} catch (err) {
				if (signal?.aborted) return { content: [{ type: "text" as const, text: "Query was cancelled." }], details: { cancelled: true } };
				return errorResult(`Error querying session: ${err}`);
			}
		},
	});
}
