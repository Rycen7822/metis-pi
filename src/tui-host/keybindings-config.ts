import { existsSync, readFileSync } from "node:fs";
import os from "node:os";
import path from "node:path";

const LEGACY_ACTION_MAP: Record<string, string> = {
	cursorUp: "tui.editor.cursorUp",
	cursorDown: "tui.editor.cursorDown",
	cursorLeft: "tui.editor.cursorLeft",
	cursorRight: "tui.editor.cursorRight",
	cursorWordLeft: "tui.editor.cursorWordLeft",
	cursorWordRight: "tui.editor.cursorWordRight",
	cursorLineStart: "tui.editor.cursorLineStart",
	cursorLineEnd: "tui.editor.cursorLineEnd",
	jumpForward: "tui.editor.jumpForward",
	jumpBackward: "tui.editor.jumpBackward",
	pageUp: "tui.editor.pageUp",
	pageDown: "tui.editor.pageDown",
	deleteCharBackward: "tui.editor.deleteCharBackward",
	deleteCharForward: "tui.editor.deleteCharForward",
	deleteWordBackward: "tui.editor.deleteWordBackward",
	deleteWordForward: "tui.editor.deleteWordForward",
	deleteToLineStart: "tui.editor.deleteToLineStart",
	deleteToLineEnd: "tui.editor.deleteToLineEnd",
	yank: "tui.editor.yank",
	yankPop: "tui.editor.yankPop",
	undo: "tui.editor.undo",
	newLine: "tui.input.newLine",
	submit: "tui.input.submit",
	tab: "tui.input.tab",
	copy: "app.message.copy",
	selectUp: "tui.select.up",
	selectDown: "tui.select.down",
	selectPageUp: "tui.select.pageUp",
	selectPageDown: "tui.select.pageDown",
	selectConfirm: "tui.select.confirm",
	selectCancel: "tui.select.cancel",
	interrupt: "app.interrupt",
	clear: "app.clear",
	exit: "app.exit",
	suspend: "app.suspend",
	cycleThinkingLevel: "app.thinking.cycle",
	cycleModelForward: "app.model.cycleForward",
	cycleModelBackward: "app.model.cycleBackward",
	selectModel: "app.model.select",
	expandTools: "app.tools.expand",
	toggleThinking: "app.thinking.toggle",
	toggleSessionNamedFilter: "app.session.toggleNamedFilter",
	externalEditor: "app.editor.external",
	followUp: "app.message.followUp",
	dequeue: "app.message.dequeue",
	pasteImage: "app.clipboard.pasteImage",
	newSession: "app.session.new",
	tree: "app.session.tree",
	fork: "app.session.fork",
	resume: "app.session.resume",
	treeFoldOrUp: "app.tree.foldOrUp",
	treeUnfoldOrDown: "app.tree.unfoldOrDown",
	treeEditLabel: "app.tree.editLabel",
	treeToggleLabelTimestamp: "app.tree.toggleLabelTimestamp",
	toggleSessionPath: "app.session.togglePath",
	toggleSessionSort: "app.session.toggleSort",
	renameSession: "app.session.rename",
	deleteSession: "app.session.delete",
	deleteSessionNoninvasive: "app.session.deleteNoninvasive",
};

export function canonicalKeybindingAction(raw: string): string {
	return LEGACY_ACTION_MAP[raw] ?? raw;
}

export function normalizeKeyId(raw: string): string {
	const parts = raw
		.trim()
		.toLowerCase()
		.split("+")
		.filter(Boolean);
	if (parts.length === 0) return "";
	let shift = false;
	let ctrl = false;
	let alt = false;
	let sup = false;
	const keys: string[] = [];
	for (const p of parts) {
		if (p === "shift") shift = true;
		else if (p === "ctrl" || p === "control") ctrl = true;
		else if (p === "alt" || p === "meta" || p === "opt" || p === "option") alt = true;
		else if (p === "super" || p === "cmd" || p === "command") sup = true;
		else keys.push(p === "esc" ? "escape" : p === "return" ? "enter" : p);
	}
	const key = keys.join("+");
	const mods: string[] = [];
	if (shift) mods.push("shift");
	if (ctrl) mods.push("ctrl");
	if (alt) mods.push("alt");
	if (sup) mods.push("super");
	if (key) mods.push(key);
	return mods.join("+");
}

function useWindowsKeybindings(platform = process.platform, env = process.env): boolean {
	return platform === "win32" || (platform === "linux" && Boolean(env.WSL_DISTRO_NAME || env.WSL_INTEROP));
}

export function defaultPiKeybindings(platform = process.platform, env = process.env): Record<string, string[]> {
	const win = useWindowsKeybindings(platform, env);
	const isWin32 = platform === "win32";
	const isDarwin = platform === "darwin";
	return {
		"tui.editor.cursorUp": ["up"],
		"tui.editor.cursorDown": ["down"],
		"tui.editor.historyPrevious": [],
		"tui.editor.historyNext": [],
		"tui.editor.cursorLeft": ["left", "ctrl+b"],
		"tui.editor.cursorRight": ["right", "ctrl+f"],
		"tui.editor.cursorWordLeft": ["alt+left", "ctrl+left", "alt+b"],
		"tui.editor.cursorWordRight": ["alt+right", "ctrl+right", "alt+f"],
		"tui.editor.cursorLineStart": ["home", "ctrl+a"],
		"tui.editor.cursorLineEnd": ["end", "ctrl+e"],
		"tui.editor.jumpForward": ["ctrl+]"],
		"tui.editor.jumpBackward": ["ctrl+alt+]"],
		"tui.editor.pageUp": ["pageup", "ctrl+pageup"],
		"tui.editor.pageDown": ["pagedown", "ctrl+pagedown"],
		"tui.editor.deleteCharBackward": ["backspace"],
		"tui.editor.deleteCharForward": ["delete", "ctrl+d"],
		"tui.editor.deleteWordBackward": ["ctrl+w", "alt+backspace"],
		"tui.editor.deleteWordForward": ["alt+d", "alt+delete"],
		"tui.editor.deleteToLineStart": ["ctrl+u"],
		"tui.editor.deleteToLineEnd": ["ctrl+k"],
		"tui.editor.yank": ["ctrl+y"],
		"tui.editor.yankPop": ["alt+y"],
		"tui.editor.undo": isWin32 ? ["ctrl+z"] : win ? ["alt+z"] : ["ctrl+-"],
		"tui.input.newLine": ["shift+enter", "ctrl+j"],
		"tui.input.submit": ["enter"],
		"tui.input.tab": ["tab"],
		"tui.input.copy": ["ctrl+c"],
		"tui.select.up": ["up"],
		"tui.select.down": ["down"],
		"tui.select.pageUp": ["pageup"],
		"tui.select.pageDown": ["pagedown"],
		"tui.select.confirm": ["enter"],
		"tui.select.cancel": ["escape", "ctrl+c"],
		"tui.altScreen.pageUp": ["pageup"],
		"tui.altScreen.pageDown": ["pagedown"],
		"tui.altScreen.halfPageUp": [],
		"tui.altScreen.halfPageDown": [],
		"tui.altScreen.lineUp": [],
		"tui.altScreen.lineDown": [],
		"tui.altScreen.previousPrompt": win ? ["ctrl+up"] : ["ctrl+shift+up", "ctrl+up"],
		"tui.altScreen.nextPrompt": win ? ["ctrl+down"] : ["ctrl+shift+down", "ctrl+down"],
		"tui.altScreen.search": win ? ["ctrl+f"] : ["ctrl+shift+f"],
		"tui.altScreen.searchNext": ["enter", "ctrl+g"],
		"tui.altScreen.searchPrevious": ["shift+enter", "ctrl+shift+g"],
		"tui.altScreen.searchClose": ["escape"],
		"tui.altScreen.top": ["ctrl+home"],
		"tui.altScreen.bottom": ["ctrl+end"],
		"app.interrupt": ["escape"],
		"app.clear": ["ctrl+c"],
		"app.exit": ["ctrl+d"],
		"app.suspend": isWin32 ? [] : ["ctrl+z"],
		"app.thinking.cycle": ["shift+tab"],
		"app.thinking.save": ["ctrl+s"],
		"app.model.cycleForward": ["ctrl+p"],
		"app.model.cycleBackward": win ? ["alt+p"] : ["shift+ctrl+p"],
		"app.model.select": ["ctrl+l"],
		"app.tools.expand": ["ctrl+o"],
		"app.thinking.toggle": ["ctrl+t"],
		"app.session.toggleNamedFilter": ["ctrl+n"],
		"app.editor.external": ["ctrl+g"],
		"app.message.copy": ["ctrl+x"],
		"app.message.followUp": win ? ["ctrl+q", "alt+enter"] : ["alt+enter"],
		"app.message.dequeue": win ? ["alt+q", "alt+up"] : ["alt+up"],
		"app.clipboard.pasteImage": win ? ["alt+v", "ctrl+v"] : ["ctrl+v"],
		"app.session.new": [],
		"app.session.tree": [],
		"app.session.fork": [],
		"app.session.resume": [],
		"app.tree.foldOrUp": isDarwin ? ["alt+left", "ctrl+left"] : ["ctrl+left", "alt+left"],
		"app.tree.unfoldOrDown": isDarwin ? ["alt+right", "ctrl+right"] : ["ctrl+right", "alt+right"],
		"app.tree.editLabel": ["shift+l"],
		"app.tree.toggleLabelTimestamp": ["shift+t"],
		"app.session.togglePath": ["ctrl+p"],
		"app.session.toggleSort": ["ctrl+s"],
		"app.session.rename": ["ctrl+r"],
		"app.session.delete": ["ctrl+d"],
		"app.session.deleteNoninvasive": ["ctrl+backspace"],
		"app.models.save": ["ctrl+s"],
		"app.models.enableAll": ["ctrl+a"],
		"app.models.clearAll": ["ctrl+x"],
		"app.models.toggleProvider": ["ctrl+p"],
		"app.models.reorderUp": ["alt+up"],
		"app.models.reorderDown": ["alt+down"],
		"app.tree.filter.default": ["ctrl+d"],
		"app.tree.filter.noTools": ["ctrl+t"],
		"app.tree.filter.userOnly": ["ctrl+u"],
		"app.tree.filter.labeledOnly": ["ctrl+l"],
		"app.tree.filter.all": ["ctrl+a"],
		"app.tree.filter.cycleForward": ["ctrl+o"],
		"app.tree.filter.cycleBackward": ["shift+ctrl+o"],
	};
}

function parseBindingList(val: unknown): string[] | undefined {
	if (typeof val === "string") {
		const trimmed = val.trim().toLowerCase();
		return trimmed ? [trimmed] : [];
	}
	if (Array.isArray(val) && val.every((x) => typeof x === "string")) {
		const out: string[] = [];
		for (const item of val) {
			const trimmed = item.trim().toLowerCase();
			if (trimmed && !out.includes(trimmed)) out.push(trimmed);
		}
		return out;
	}
	return undefined;
}

export interface KeybindingsLoadResult {
	bindings: Record<string, string[]>;
	error?: string;
}

export function loadEffectivePiKeybindingsWithDiagnostic(agentDir?: string): KeybindingsLoadResult {
	const base = defaultPiKeybindings();
	const resolvedDir =
		agentDir ||
		(process.env.PI_CODING_AGENT_DIR?.trim() ? process.env.PI_CODING_AGENT_DIR.trim() : path.join(os.homedir(), ".pi", "agent"));
	const filePath = path.join(resolvedDir, "keybindings.json");
	if (!existsSync(filePath)) return { bindings: base };
	try {
		const raw = readFileSync(filePath, "utf8").replace(/^\uFEFF/, "");
		const parsed = JSON.parse(raw) as unknown;
		if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
			return { bindings: base, error: `Invalid keybindings file ${filePath}: expected a JSON object` };
		}
		const map = parsed as Record<string, unknown>;
		for (const [rawKey, val] of Object.entries(map)) {
			if (rawKey === "$schema") continue;
			const canonical = canonicalKeybindingAction(rawKey);
			if (canonical !== rawKey && Object.hasOwn(map, canonical)) continue;
			const list = parseBindingList(val);
			if (list !== undefined) base[canonical] = list;
		}
		return { bindings: base };
	} catch (error) {
		const message = error instanceof Error ? error.message : String(error);
		return { bindings: base, error: `Invalid keybindings file ${filePath}: ${message}` };
	}
}

export function loadEffectivePiKeybindings(agentDir?: string): Record<string, string[]> {
	return loadEffectivePiKeybindingsWithDiagnostic(agentDir).bindings;
}

export function matchVtDataToKeyId(data: string, keyId: string): boolean {
	const norm = normalizeKeyId(keyId);
	if (!norm) return false;
	if (norm === "escape") return data === "\x1b";
	if (norm === "enter") return data === "\r" || data === "\n";
	if (norm === "shift+enter") return data === "\x1b[13;2u";
	if (norm === "alt+enter") return data === "\x1b\r" || data === "\x1b\n";
	if (norm === "tab") return data === "\t";
	if (norm === "shift+tab") return data === "\x1b[Z" || data === "\x1b[1;2Z" || data === "\x1b[9;2u";
	if (norm === "backspace") return data === "\x7f" || data === "\x08";
	if (norm === "ctrl+backspace") return data === "\x08" || data === "\x1b[127;5u";
	if (norm === "alt+backspace") return data === "\x1b\x7f";
	if (norm === "delete") return data === "\x1b[3~";
	if (norm === "up") return data === "\x1b[A";
	if (norm === "down") return data === "\x1b[B";
	if (norm === "right") return data === "\x1b[C";
	if (norm === "left") return data === "\x1b[D";
	if (norm === "shift+up") return data === "\x1b[1;2A";
	if (norm === "shift+down") return data === "\x1b[1;2B";
	if (norm === "ctrl+left") return data === "\x1b[1;5D";
	if (norm === "ctrl+right") return data === "\x1b[1;5C";
	if (norm === "alt+left") return data === "\x1b[1;3D" || data === "\x1bb";
	if (norm === "alt+right") return data === "\x1b[1;3C" || data === "\x1bf";
	if (norm === "home") return data === "\x1b[H" || data === "\x1b[1~";
	if (norm === "end") return data === "\x1b[F" || data === "\x1b[4~";
	if (norm === "pageup") return data === "\x1b[5~";
	if (norm === "pagedown") return data === "\x1b[6~";
	if (norm === "space") return data === " ";
	if (norm === "ctrl+]") return data === "\x1d";
	if (norm.startsWith("ctrl+shift+") && norm.length === 12) {
		const code = norm.charCodeAt(11);
		if (code >= 97 && code <= 122) return data === `\x1b[${code};6u`;
	}
	if (norm.startsWith("ctrl+") && norm.length === 6) {
		const code = norm.charCodeAt(5);
		if (code >= 97 && code <= 122) return data === String.fromCharCode(code - 96);
	}
	if (norm.startsWith("alt+") && norm.length === 5) {
		return data === `\x1b${norm[4]}`;
	}
	if (norm.length === 1) return data === norm;
	return false;
}
