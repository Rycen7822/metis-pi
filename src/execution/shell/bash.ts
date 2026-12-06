import { fileURLToPath } from "node:url";
import type { Node, Parser, Tree } from "web-tree-sitter";
import { loadNativeAddon } from "../../native-helper/addon.ts";
import { execHelperSyncJson, resolveServeIpcBinary, toWellFormedUtf8 } from "../../native-helper/client.ts";

const allowedKinds = new Set([
	"program",
	"list",
	"pipeline",
	"command",
	"command_name",
	"word",
	"string",
	"string_content",
	"raw_string",
	"number",
	"concatenation",
]);
const allowedPunctuation = new Set(["&&", "||", ";", "|", '"', "'"]);
const MAX_BASH_PARSE_CACHE = 512;
const MAX_BASH_PARSE_SCRIPT_CHARS = 4_096;
const MAX_BASH_PARSE_SYNC_CHARS = 16_384;
const MAX_BASH_PARSE_CACHE_BYTES = 256 * 1024;
const SIMPLE_ASCII_TOKEN_RE = /^[A-Za-z0-9._/@:+-]+$/;
const SHELL_RESERVED_WORDS = new Set([
	"if", "then", "else", "elif", "fi", "for", "in", "do", "done",
	"while", "until", "case", "esac", "select", "function", "time", "coproc",
]);

let parser: Parser | undefined;
let parserPromise: Promise<void> | undefined;
const bashParseCache = new Map<string, { commands: string[][] | undefined; bytes: number }>();
let bashParseCacheBytes = 0;

function cloneCommands(commands: string[][] | undefined): string[][] | undefined {
	return commands?.map((command) => [...command]);
}

function estimateBashCacheEntryBytes(script: string, commands: string[][] | undefined): number {
	let bytes = script.length * 2;
	if (commands) {
		for (const cmd of commands) {
			for (const word of cmd) bytes += word.length * 2;
		}
	}
	return bytes;
}

function getCachedBashParse(script: string): { hit: true; value: string[][] | undefined } | { hit: false } {
	const cached = bashParseCache.get(script);
	if (!cached) return { hit: false };
	bashParseCache.delete(script);
	bashParseCache.set(script, cached);
	return { hit: true, value: cloneCommands(cached.commands) };
}

function setCachedBashParse(script: string, commands: string[][] | undefined): void {
	if (script.length > MAX_BASH_PARSE_SCRIPT_CHARS) return;
	const existing = bashParseCache.get(script);
	if (existing) {
		bashParseCache.delete(script);
		bashParseCacheBytes -= existing.bytes;
	}
	const cloned = cloneCommands(commands);
	const bytes = estimateBashCacheEntryBytes(script, cloned);
	if (bytes > MAX_BASH_PARSE_CACHE_BYTES) return;
	while (
		bashParseCache.size >= MAX_BASH_PARSE_CACHE ||
		(bashParseCache.size > 0 && bashParseCacheBytes + bytes > MAX_BASH_PARSE_CACHE_BYTES)
	) {
		const oldest = bashParseCache.keys().next().value;
		if (oldest === undefined) break;
		const evicted = bashParseCache.get(oldest);
		bashParseCache.delete(oldest);
		if (evicted) bashParseCacheBytes -= evicted.bytes;
	}
	bashParseCache.set(script, { commands: cloned, bytes });
	bashParseCacheBytes += bytes;
}

/** Fast path for trivial unquoted single commands (e.g. `git status -sb`) to avoid spawnSync on UI render. */
function tryParseSimpleAsciiCommand(script: string): string[][] | null {
	const trimmed = script.trim();
	if (trimmed.length === 0) return [];
	if (/[\r\n]/.test(trimmed)) return null;
	const tokens = trimmed.split(/[ \t]+/);
	const first = tokens[0];
	if (!first || SHELL_RESERVED_WORDS.has(first) || /^\d+$/.test(first)) return null;
	for (const token of tokens) {
		if (!SIMPLE_ASCII_TOKEN_RE.test(token)) return null;
	}
	return [tokens];
}

export function initializeBashParser(): void {
	if (resolveServeIpcBinary()) return;
	parserPromise ??= createBashParser().then((created) => {
		parser = created;
	});
}

export function extractBashCommand(command: string[]): [shell: string, script: string] | undefined {
	if (command.length !== 3) return undefined;
	const [shell, flag, script] = command as [string, string, string];
	if (flag !== "-lc" && flag !== "-c") return undefined;
	const shellName = shell.replace(/\\/g, "/").split("/").pop() ?? "";
	if (!/^(?:bash|zsh|sh)(?:\.exe)?$/i.test(shellName)) return undefined;
	return [shell, script];
}

export function tryParseShell(shellLcArg: string): Tree | undefined {
	if (!parser) initializeBashParser();
	return parser?.parse(shellLcArg) ?? undefined;
}

export function tryParseWordOnlyCommandsSequence(tree: Tree): string[][] | undefined {
	if (tree.rootNode.hasError) {
		return undefined;
	}

	const commandNodes: Node[] = [];
	const stack: Node[] = [tree.rootNode];
	while (stack.length > 0) {
		const node = stack.pop();
		if (!node) continue;
		if (node.isNamed) {
			if (!allowedKinds.has(node.type)) return undefined;
			if (node.type === "command") commandNodes.push(node);
		} else {
			if (!allowedPunctuation.has(node.type) && node.type.trim().length > 0) {
				return undefined;
			}
		}
		for (const child of node.children) {
			stack.push(child);
		}
	}

	commandNodes.sort((left, right) => left.startIndex - right.startIndex);
	const commands: string[][] = [];
	for (const node of commandNodes) {
		const parsed = parsePlainCommandFromNode(node);
		if (!parsed) return undefined;
		commands.push(parsed);
	}
	return commands;
}

export function parseBashPlainCommands(script: string): string[][] | undefined {
	if (script.length > MAX_BASH_PARSE_SYNC_CHARS) return undefined;
	const fast = tryParseSimpleAsciiCommand(script);
	if (fast !== null) return cloneCommands(fast);
	const cached = getCachedBashParse(script);
	if (cached.hit) return cached.value;
	const addon = loadNativeAddon();
	if (addon) {
		try {
			const raw = addon.parseBashPlainCommands(toWellFormedUtf8(script));
			const commands = raw === null ? undefined : (JSON.parse(raw) as string[][]);
			setCachedBashParse(script, commands);
			return cloneCommands(commands);
		} catch {}
	}
	const helperBin = resolveServeIpcBinary();
	if (helperBin) {
		const parsed = execHelperSyncJson<string[][] | null>(
			["--parse-bash"],
			toWellFormedUtf8(script),
			{ binaryPath: helperBin },
		);
		if (parsed.ok) {
			const commands = parsed.value ?? undefined;
			setCachedBashParse(script, commands);
			return cloneCommands(commands);
		}
	}
	const tree = tryParseShell(script);
	return tree ? tryParseWordOnlyCommandsSequence(tree) : undefined;
}

async function createBashParser(): Promise<Parser | undefined> {
	try {
		const { Language, Parser } = await import("web-tree-sitter");
		await Parser.init();
		const language = await Language.load(fileURLToPath(new URL("../../../vendor/tree-sitter-bash/tree-sitter-bash.wasm", import.meta.url)));
		const parser = new Parser();
		parser.setLanguage(language);
		return parser;
	} catch {
		return undefined;
	}
}

function parsePlainCommandFromNode(command: Node): string[] | undefined {
	if (command.type !== "command") return undefined;

	const words: string[] = [];
	for (const child of command.namedChildren) {
		switch (child.type) {
			case "command_name": {
				const wordNode = child.namedChild(0);
				if (!wordNode || wordNode.type !== "word") return undefined;
				words.push(wordNode.text);
				break;
			}
			case "word":
			case "number":
				words.push(child.text);
				break;
			case "string": {
				const parsed = parseDoubleQuotedString(child);
				if (parsed === undefined) return undefined;
				words.push(parsed);
				break;
			}
			case "raw_string": {
				const parsed = parseRawString(child);
				if (parsed === undefined) return undefined;
				words.push(parsed);
				break;
			}
			case "concatenation": {
				let concatenated = "";
				for (const part of child.namedChildren) {
					switch (part.type) {
						case "word":
						case "number":
							concatenated += part.text;
							break;
						case "string": {
							const parsed = parseDoubleQuotedString(part);
							if (parsed === undefined) return undefined;
							concatenated += parsed;
							break;
						}
						case "raw_string": {
							const parsed = parseRawString(part);
							if (parsed === undefined) return undefined;
							concatenated += parsed;
							break;
						}
						default:
							return undefined;
					}
				}
				if (concatenated.length === 0) return undefined;
				words.push(concatenated);
				break;
			}
			default:
				return undefined;
		}
	}

	return words;
}

function parseDoubleQuotedString(node: Node): string | undefined {
	if (node.type !== "string") return undefined;
	for (const part of node.namedChildren) {
		if (part.type !== "string_content") return undefined;
	}
	const raw = node.text;
	if (!raw.startsWith('"') || !raw.endsWith('"')) return undefined;
	return raw.slice(1, -1);
}

function parseRawString(node: Node): string | undefined {
	if (node.type !== "raw_string") return undefined;
	const raw = node.text;
	if (!raw.startsWith("'") || !raw.endsWith("'")) return undefined;
	return raw.slice(1, -1);
}
