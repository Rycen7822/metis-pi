import { randomUUID } from "node:crypto";
import { existsSync, readdirSync, readFileSync } from "node:fs";
import path from "node:path";
import {
	canonicalKeybindingAction,
	loadEffectivePiKeybindings,
	matchVtDataToKeyId,
} from "./keybindings-config.ts";
import type { MetisBridgeRegistry } from "./metis-bridges/registry.ts";
import type { NativeExtensionUIContext, NativeUiBridge } from "./native-ui-context.ts";
import type { CompletionItem, CompletionQueryPayload, CompletionResultPayload, WidgetPlacement } from "./protocol-types.ts";

export interface ExtensionComponentLike {
	render(width: number): string[];
	handleInput?(data: string): void;
	handleMouse?(event: unknown): unknown;
	invalidate?(): void;
	dispose?(): void;
}

export interface ToolRendererDefLike {
	renderCall?(args: unknown, theme: HeadlessTheme, context: Record<string, unknown>): ExtensionComponentLike | undefined;
	renderResult?(
		result: unknown,
		options: { expanded: boolean; isPartial: boolean },
		theme: HeadlessTheme,
		context: Record<string, unknown>,
	): ExtensionComponentLike | undefined;
	renderShell?: "default" | "self";
}

export type MessageRendererFnLike = (
	message: Record<string, unknown>,
	options: { expanded: boolean; outputPad: number; keyText: (id: string) => string; keyHint: (id: string, desc: string) => string },
	theme: HeadlessTheme,
) => ExtensionComponentLike | undefined;

export interface ExtensionRunnerLike {
	getToolDefinition?(toolName: string): (ToolRendererDefLike & { sourceInfo?: { source?: string } }) | undefined;
	resolveToolRenderers?(toolName: string, base: () => unknown): ToolRendererDefLike | undefined;
	getMessageRenderer?(customType: string): MessageRendererFnLike | undefined;
}

const NATIVE_FAST_PATH_TOOLS = new Set([
	"read",
	"edit",
	"write",
	"bash",
	"exec_command",
	"write_stdin",
	"find",
	"grep",
	"ls",
	"codemode",
]);

const DEFAULT_KEYBINDING_TEXT: Record<string, string> = {
	"app.tools.expand": "ctrl+o",
	"app.thinking.toggle": "ctrl+t",
	"app.interrupt": "esc",
	"tui.select.confirm": "enter",
	"tui.select.cancel": "esc",
	"tui.select.up": "up",
	"tui.select.down": "down",
};

const KEYBINDING_MATCH_SEQUENCES: Record<string, readonly string[]> = {
	"tui.select.up": ["\x1b[A", "\x10"],
	"tui.select.down": ["\x1b[B", "\x0e"],
	"tui.select.confirm": ["\r", "\n"],
	"tui.select.cancel": ["\x1b", "\x03"],
	"tui.select.pageUp": ["\x1b[5~"],
	"tui.select.pageDown": ["\x1b[6~"],
	"tui.editor.submit": ["\r", "\n"],
	"tui.editor.newLine": ["\x1b\r", "\x1b\n"],
	"tui.editor.deleteCharBackward": ["\x7f", "\x08"],
	"tui.editor.cursorLeft": ["\x1b[D", "\x02"],
	"tui.editor.cursorRight": ["\x1b[C", "\x06"],
	"tui.editor.cursorLineStart": ["\x01", "\x1b[H"],
	"tui.editor.cursorLineEnd": ["\x05", "\x1b[F"],
	"tui.input.tab": ["\t"],
	"tui.input.shiftTab": ["\x1b[Z"],
	"app.interrupt": ["\x1b"],
	"app.tools.expand": ["\x0f"],
	"app.thinking.toggle": ["\x14"],
};

const FALLBACK_DARK_COLORS: Record<string, string> = {
	accent: "okhsl(295 50% 67%)",
	border: "okhsl(231 57% 65%)",
	borderAccent: "okhsl(295 53% 64%)",
	borderMuted: "okhsl(229 8% 53%)",
	success: "okhsl(159 59% 67%)",
	error: "okhsl(20 72% 67%)",
	warning: "okhsl(83 88% 67%)",
	muted: "okhsl(229 6% 67%)",
	dim: "okhsl(229 8% 56%)",
	text: "okhsl(234 3% 89%)",
	thinkingText: "okhsl(226 7% 65%)",
	selectedBg: "okhsl(233 41% 24%)",
	userMessageBg: "okhsl(233 41% 24%)",
	userMessageText: "okhsl(234 3% 89%)",
	customMessageBg: "okhsl(295 42% 24%)",
	customMessageText: "okhsl(229 6% 67%)",
	customMessageLabel: "okhsl(295 50% 67%)",
	toolPendingBg: "okhsl(229 5% 24%)",
	toolSuccessBg: "okhsl(158 46% 25%)",
	toolErrorBg: "okhsl(19 54% 25%)",
	toolTitle: "okhsl(234 3% 89%)",
	toolOutput: "okhsl(229 6% 67%)",
	mdHeading: "okhsl(83 88% 67%)",
	mdLink: "okhsl(232 54% 67%)",
	mdLinkUrl: "okhsl(229 6% 67%)",
	mdCode: "okhsl(295 50% 67%)",
	mdCodeBlock: "okhsl(159 59% 67%)",
	mdCodeBlockBorder: "okhsl(229 6% 67%)",
	mdQuote: "okhsl(229 6% 67%)",
	mdQuoteBorder: "okhsl(229 6% 67%)",
	mdHr: "okhsl(229 6% 67%)",
	mdListBullet: "okhsl(295 50% 67%)",
	toolDiffAdded: "okhsl(159 59% 67%)",
	toolDiffRemoved: "okhsl(20 72% 67%)",
	toolDiffContext: "okhsl(229 6% 67%)",
	thinkingOff: "okhsl(229 8% 49%)",
	thinkingMinimal: "okhsl(232 20% 52%)",
	thinkingLow: "okhsl(232 45% 54%)",
	thinkingMedium: "okhsl(263 59% 56%)",
	thinkingHigh: "okhsl(295 73% 59%)",
	thinkingXhigh: "okhsl(337 81% 61%)",
	thinkingMax: "okhsl(20 99% 63%)",
	bashMode: "okhsl(159 64% 65%)",
};

const FALLBACK_LIGHT_COLORS: Record<string, string> = {
	accent: "okhsl(295 60% 46%)",
	border: "okhsl(231 67% 55%)",
	borderAccent: "okhsl(295 59% 55%)",
	borderMuted: "okhsl(235 7% 66%)",
	success: "okhsl(159 75% 46%)",
	error: "okhsl(20 91% 47%)",
	warning: "okhsl(83 99% 47%)",
	muted: "okhsl(229 8% 47%)",
	dim: "okhsl(229 7% 59%)",
	text: "okhsl(225 5% 27%)",
	thinkingText: "okhsl(234 8% 55%)",
	selectedBg: "okhsl(235 19% 91%)",
	userMessageBg: "okhsl(235 19% 91%)",
	userMessageText: "okhsl(225 5% 27%)",
	customMessageBg: "okhsl(295 25% 91%)",
	customMessageText: "okhsl(229 8% 47%)",
	customMessageLabel: "okhsl(295 60% 46%)",
	toolPendingBg: "okhsl(248 3% 91%)",
	toolSuccessBg: "okhsl(156 21% 91%)",
	toolErrorBg: "okhsl(24 23% 91%)",
	toolTitle: "okhsl(225 5% 27%)",
	toolOutput: "okhsl(229 8% 47%)",
	mdHeading: "okhsl(83 99% 47%)",
	mdLink: "okhsl(231 68% 47%)",
	mdLinkUrl: "okhsl(229 8% 47%)",
	mdCode: "okhsl(295 60% 46%)",
	mdCodeBlock: "okhsl(159 75% 46%)",
	mdCodeBlockBorder: "okhsl(229 8% 47%)",
	mdQuote: "okhsl(229 8% 47%)",
	mdQuoteBorder: "okhsl(229 8% 47%)",
	mdHr: "okhsl(229 8% 47%)",
	mdListBullet: "okhsl(295 60% 46%)",
	toolDiffAdded: "okhsl(159 75% 46%)",
	toolDiffRemoved: "okhsl(20 91% 47%)",
	toolDiffContext: "okhsl(229 8% 47%)",
	thinkingOff: "okhsl(223 5% 80%)",
	thinkingMinimal: "okhsl(229 14% 78%)",
	thinkingLow: "okhsl(232 33% 76%)",
	thinkingMedium: "okhsl(264 48% 74%)",
	thinkingHigh: "okhsl(295 62% 72%)",
	thinkingXhigh: "okhsl(337 74% 70%)",
	thinkingMax: "okhsl(20 98% 68%)",
	bashMode: "okhsl(159 74% 55%)",
};

function clamp01(v: number): number {
	return v < 0 ? 0 : v > 1 ? 1 : v;
}

function srgbTransfer(c: number): number {
	const v = clamp01(c);
	return v >= 0.0031308 ? 1.055 * Math.pow(v, 1 / 2.4) - 0.055 : 12.92 * v;
}

function oklabToRgb(L: number, a: number, b: number): [number, number, number] {
	const l_ = L + 0.3963377774 * a + 0.2158037573 * b;
	const m_ = L - 0.1055613458 * a - 0.0638541728 * b;
	const s_ = L - 0.0894841775 * a - 1.291485548 * b;
	const l = l_ * l_ * l_;
	const m = m_ * m_ * m_;
	const s = s_ * s_ * s_;
	const r = +4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s;
	const g = -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s;
	const bl = -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s;
	return [
		Math.round(srgbTransfer(r) * 255),
		Math.round(srgbTransfer(g) * 255),
		Math.round(srgbTransfer(bl) * 255),
	];
}

function toeInv(x: number): number {
	const k1 = 0.206;
	const k2 = 0.03;
	const k3 = (1 + k1) / (1 + k2);
	return (x * x + k1 * x) / (k3 * (x + k2));
}

function computeMaxSaturation(a: number, b: number): number {
	let k0: number, k1: number, k2: number, k3: number, k4: number, wl: number, wm: number, ws: number;
	if (-1.88170328 * a - 0.80936493 * b > 1) {
		k0 = +1.19086277; k1 = +1.76576728; k2 = +0.59662641; k3 = +0.75515197; k4 = +0.56771245;
		wl = +4.0767416621; wm = -3.3077115913; ws = +0.2309699292;
	} else if (1.81444104 * a - 1.19445276 * b > 1) {
		k0 = +0.73956515; k1 = -0.45954404; k2 = +0.08285427; k3 = +0.1254107; k4 = +0.14503204;
		wl = -1.2684380046; wm = +2.6097574011; ws = -0.3413193965;
	} else {
		k0 = +1.35733652; k1 = -0.00915799; k2 = -1.1513021; k3 = -0.50559606; k4 = +0.00692167;
		wl = -0.0041960863; wm = -0.7034186147; ws = +1.707614701;
	}
	let S = k0 + k1 * a + k2 * b + k3 * a * a + k4 * a * b;
	const kl = +0.3963377774 * a + 0.2158037573 * b;
	const km = -0.1055613458 * a - 0.0638541728 * b;
	const ks = -0.0894841775 * a - 1.291485548 * b;
	const l_ = 1 + S * kl, m_ = 1 + S * km, s_ = 1 + S * ks;
	const l = l_ * l_ * l_, m = m_ * m_ * m_, s = s_ * s_ * s_;
	const lds = 3 * kl * l_ * l_, mds = 3 * km * m_ * m_, sds = 3 * ks * s_ * s_;
	const lds2 = 6 * kl * kl * l_, mds2 = 6 * km * km * m_, sds2 = 6 * ks * ks * s_;
	const f = wl * l + wm * m + ws * s;
	const f1 = wl * lds + wm * mds + ws * sds;
	const f2 = wl * lds2 + wm * mds2 + ws * sds2;
	S -= (f * f1) / (f1 * f1 - 0.5 * f * f2);
	return S;
}

function findCusp(a: number, b: number): [number, number] {
	const S = computeMaxSaturation(a, b);
	const l_ = 1 + S * (+0.3963377774 * a + 0.2158037573 * b);
	const m_ = 1 + S * (-0.1055613458 * a - 0.0638541728 * b);
	const s_ = 1 + S * (-0.0894841775 * a - 1.291485548 * b);
	const l = l_ * l_ * l_, m = m_ * m_ * m_, s = s_ * s_ * s_;
	const r = +4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s;
	const g = -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s;
	const bl = -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s;
	const L = Math.cbrt(1 / Math.max(r, g, bl));
	return [L, L * S];
}

function findGamutIntersection(a: number, b: number, L1: number, C1: number, L0: number, cusp: [number, number]): number {
	const [cuspL, cuspC] = cusp;
	if ((L1 - L0) * cuspC - (cuspL - L0) * C1 <= 0) {
		return (cuspC * L0) / (C1 * cuspL + cuspC * (L0 - L1));
	}
	let t = (cuspC * (L0 - 1)) / (C1 * (cuspL - 1) + cuspC * (L0 - L1));
	const dL = L1 - L0, dC = C1;
	const kl = +0.3963377774 * a + 0.2158037573 * b;
	const km = -0.1055613458 * a - 0.0638541728 * b;
	const ks = -0.0894841775 * a - 1.291485548 * b;
	const ldt = dL + dC * kl, mdt = dL + dC * km, sdt = dL + dC * ks;
	const L = L0 * (1 - t) + t * L1, C = t * C1;
	const l_ = L + C * kl, m_ = L + C * km, s_ = L + C * ks;
	const l = l_ * l_ * l_, m = m_ * m_ * m_, s = s_ * s_ * s_;
	const ldt1 = 3 * ldt * l_ * l_, mdt1 = 3 * mdt * m_ * m_, sdt1 = 3 * sdt * s_ * s_;
	const ldt2 = 6 * ldt * ldt * l_, mdt2 = 6 * mdt * mdt * m_, sdt2 = 6 * sdt * sdt * s_;
	const r = 4.0767416621 * l - 3.3077115913 * m + 0.2309699292 * s - 1;
	const r1 = 4.0767416621 * ldt1 - 3.3077115913 * mdt1 + 0.2309699292 * sdt1;
	const r2 = 4.0767416621 * ldt2 - 3.3077115913 * mdt2 + 0.2309699292 * sdt2;
	const ur = r1 / (r1 * r1 - 0.5 * r * r2), tr = r1 > 0 ? -r * ur : 1e6;
	const g = -1.2684380046 * l + 2.6097574011 * m - 0.3413193965 * s - 1;
	const g1 = -1.2684380046 * ldt1 + 2.6097574011 * mdt1 - 0.3413193965 * sdt1;
	const g2 = -1.2684380046 * ldt2 + 2.6097574011 * mdt2 - 0.3413193965 * sdt2;
	const ug = g1 / (g1 * g1 - 0.5 * g * g2), tg = g1 > 0 ? -g * ug : 1e6;
	const bl = -0.0041960863 * l - 0.7034186147 * m + 1.707614701 * s - 1;
	const b1 = -0.0041960863 * ldt1 - 0.7034186147 * mdt1 + 1.707614701 * sdt1;
	const b2 = -0.0041960863 * ldt2 - 0.7034186147 * mdt2 + 1.707614701 * sdt2;
	const ub = b1 / (b1 * b1 - 0.5 * bl * b2), tb = b1 > 0 ? -bl * ub : 1e6;
	return t + Math.min(tr, tg, tb);
}

function okhslToRgb(hDeg: number, sPct: number, lPct: number): [number, number, number] {
	const l = clamp01(lPct / 100);
	const s = clamp01(sPct / 100);
	if (l === 1) return [255, 255, 255];
	if (l === 0) return [0, 0, 0];
	const rad = (((hDeg % 360) + 360) % 360) * (Math.PI / 180);
	const a_ = Math.cos(rad), b_ = Math.sin(rad);
	const L = toeInv(l);
	const cusp = findCusp(a_, b_);
	const STmax = [cusp[1] / cusp[0], cusp[1] / (1 - cusp[0])];
	const S0 = 0.5;
	const k = 1 - S0 / STmax[0];
	const C0 = L * STmax[0] / (1 - k * S0);
	const Cmid = 0.9 * (cusp[1] * Math.min(L / cusp[0], (1 - L) / (1 - cusp[0])));
	const Cmax = findGamutIntersection(a_, b_, L, 1, L, cusp);
	const mid = 0.8;
	let C: number;
	if (s < mid) {
		const t = s / mid;
		const k1 = mid * C0;
		const k2 = 1 - k1 / Math.max(1e-6, Cmid);
		C = (t * k1) / (1 - k2 * t);
	} else {
		const t = (s - mid) / (1 - mid);
		const k0 = Cmid;
		const k1 = ((1 - mid) * Cmid * Cmid * mid * C0) / Math.max(1e-6, C0 * (Cmid - mid * C0) || 1);
		const k2 = 1 - k1 / Math.max(1e-6, Cmax - Cmid);
		C = k0 + (t * k1) / (1 - k2 * t);
	}
	return oklabToRgb(L, C * a_, C * b_);
}

function parseColorSpec(spec: unknown): string {
	if (typeof spec === "number" && Number.isInteger(spec) && spec >= 0 && spec <= 255) {
		return `5;${spec}`;
	}
	if (typeof spec !== "string") return "";
	const trimmed = spec.trim();
	if (!trimmed) return "";
	const hex = /^#([0-9a-fA-F]{3}|[0-9a-fA-F]{6})$/.exec(trimmed);
	if (hex) {
		const h = hex[1]!;
		const full = h.length === 3 ? h.split("").map((c) => c + c).join("") : h;
		const r = Number.parseInt(full.slice(0, 2), 16);
		const g = Number.parseInt(full.slice(2, 4), 16);
		const b = Number.parseInt(full.slice(4, 6), 16);
		return `2;${r};${g};${b}`;
	}
	const okhsl = /^okhsl\(\s*([0-9.]+)(?:deg)?\s+([0-9.]+)%\s+([0-9.]+)%\s*\)$/i.exec(trimmed);
	if (okhsl) {
		const [r, g, b] = okhslToRgb(Number(okhsl[1]), Number(okhsl[2]), Number(okhsl[3]));
		return `2;${r};${g};${b}`;
	}
	return "";
}

function resolveColorMap(rawColors: Record<string, unknown>, vars: Record<string, unknown>): Map<string, string> {
	const out = new Map<string, string>();
	const resolve = (val: unknown, depth = 0): string => {
		if (depth > 8) return "";
		if (typeof val === "string" && Object.hasOwn(vars, val)) {
			return resolve(vars[val], depth + 1);
		}
		return parseColorSpec(val);
	};
	for (const [key, val] of Object.entries(rawColors)) {
		const code = resolve(val);
		if (code) out.set(key, code);
	}
	return out;
}

export class HeadlessTheme {
	readonly name: string;
	readonly sourcePath: string | undefined;
	readonly appearance: "dark" | "light";
	private readonly colorCodes: Map<string, string>;

	constructor(name: string, colorCodes: Map<string, string>, appearance: "dark" | "light", sourcePath?: string) {
		this.name = name;
		this.colorCodes = colorCodes;
		this.appearance = appearance;
		this.sourcePath = sourcePath;
	}

	getColorMode(): "truecolor" {
		return "truecolor";
	}

	getFgAnsi(color: string): string {
		const code = this.colorCodes.get(color);
		return code ? `\x1b[38;${code}m` : "";
	}

	getBgAnsi(color: string): string {
		const code = this.colorCodes.get(color);
		return code ? `\x1b[48;${code}m` : "";
	}

	fg(color: string, text: string): string {
		const ansi = this.getFgAnsi(color);
		return ansi ? `${ansi}${text}\x1b[39m` : text;
	}

	bg(color: string, text: string): string {
		const ansi = this.getBgAnsi(color);
		return ansi ? `${ansi}${text}\x1b[49m` : text;
	}

	bold(text: string): string {
		return `\x1b[1m${text}\x1b[22m`;
	}

	italic(text: string): string {
		return `\x1b[3m${text}\x1b[23m`;
	}

	underline(text: string): string {
		return `\x1b[4m${text}\x1b[24m`;
	}

	inverse(text: string): string {
		return `\x1b[7m${text}\x1b[27m`;
	}

	strikethrough(text: string): string {
		return `\x1b[9m${text}\x1b[29m`;
	}

	getThinkingBorderColor(level: string): (str: string) => string {
		const key = `thinking${level.charAt(0).toUpperCase()}${level.slice(1)}`;
		return (str: string) => this.fg(this.colorCodes.has(key) ? key : "thinkingMedium", str);
	}

	getBashModeBorderColor(): (str: string) => string {
		return (str: string) => this.fg("bashMode", str);
	}
}

export function loadHeadlessTheme(
	themeName: string | undefined,
	searchDirs: readonly string[],
): HeadlessTheme {
	const requested = (themeName || "dark").trim() || "dark";
	for (const dir of searchDirs) {
		const candidate = path.join(dir, `${requested}.json`);
		if (!existsSync(candidate)) continue;
		try {
			const parsed = JSON.parse(readFileSync(candidate, "utf8")) as {
				name?: string;
				appearance?: string;
				vars?: Record<string, unknown>;
				colors?: Record<string, unknown>;
			};
			const appearance: "dark" | "light" = parsed.appearance === "light" ? "light" : "dark";
			const baseColors = appearance === "light" ? FALLBACK_LIGHT_COLORS : FALLBACK_DARK_COLORS;
			const merged = { ...baseColors, ...(parsed.colors ?? {}) };
			return new HeadlessTheme(
				typeof parsed.name === "string" && parsed.name ? parsed.name : requested,
				resolveColorMap(merged, parsed.vars ?? {}),
				appearance,
				candidate,
			);
		} catch {}
	}
	const isLight = requested.toLowerCase().includes("light");
	return new HeadlessTheme(
		requested,
		resolveColorMap(isLight ? FALLBACK_LIGHT_COLORS : FALLBACK_DARK_COLORS, {}),
		isLight ? "light" : "dark",
	);
}

export function listAvailableThemeFiles(searchDirs: readonly string[]): { name: string; path: string | undefined }[] {
	const seen = new Map<string, string | undefined>([
		["dark", undefined],
		["light", undefined],
	]);
	for (const dir of searchDirs) {
		if (!existsSync(dir)) continue;
		try {
			for (const entry of readdirSync(dir)) {
				if (!entry.endsWith(".json")) continue;
				const name = entry.slice(0, -5);
				seen.set(name, path.join(dir, entry));
			}
		} catch {}
	}
	return [...seen.entries()].map(([name, filePath]) => ({ name, path: filePath }));
}

const ANSI_STRIP_RE = /\x1b(?:\[[0-9:;?]*[ -/]*[@-~]|\][^\x07\x1b]*(?:\x07|\x1b\\)|[@-Z\\-_])/g;

function charDisplayWidth(cp: number): number {
	if (cp < 0x20 || cp === 0x7f) return 0;
	if (
		(cp >= 0x1100 && cp <= 0x115f) ||
		(cp >= 0x2e80 && cp <= 0x303e) ||
		(cp >= 0x3041 && cp <= 0x33ff) ||
		(cp >= 0x3400 && cp <= 0x4dbf) ||
		(cp >= 0x4e00 && cp <= 0x9fff) ||
		(cp >= 0xac00 && cp <= 0xd7a3) ||
		(cp >= 0xf900 && cp <= 0xfaff) ||
		(cp >= 0xfe10 && cp <= 0xfe6f) ||
		(cp >= 0xff01 && cp <= 0xff60) ||
		(cp >= 0x1f300 && cp <= 0x1faff)
	) {
		return 2;
	}
	return 1;
}

function visibleWidth(text: string): number {
	const clean = text.replace(ANSI_STRIP_RE, "");
	let w = 0;
	for (const ch of clean) {
		w += charDisplayWidth(ch.codePointAt(0) ?? 0);
	}
	return w;
}

function applyBgFill(line: string, width: number, padX: number, bgAnsi: string): string {
	const padStr = " ".repeat(padX);
	const vis = visibleWidth(line);
	const trail = Math.max(0, width - padX - vis);
	const body = `${padStr}${line}${" ".repeat(trail)}`;
	if (!bgAnsi) return body;
	const patched = body.replaceAll("\x1b[49m", bgAnsi).replaceAll("\x1b[0m", `\x1b[0m${bgAnsi}`);
	return `${bgAnsi}${patched}\x1b[0m`;
}

function makeKeybindingsAdapter() {
	const effective = loadEffectivePiKeybindings();
	return {
		matches(data: string, keybinding: string): boolean {
			const action = canonicalKeybindingAction(keybinding);
			const keys = effective[action];
			if (keys) {
				return keys.some((k) => matchVtDataToKeyId(data, k));
			}
			const seqs = KEYBINDING_MATCH_SEQUENCES[keybinding];
			return seqs ? seqs.includes(data) : false;
		},
		getKeys(keybinding: string): string[] {
			const action = canonicalKeybindingAction(keybinding);
			if (Object.hasOwn(effective, action)) {
				return [...(effective[action] ?? [])];
			}
			const text = DEFAULT_KEYBINDING_TEXT[keybinding];
			return text ? [text] : [];
		},
		getEffectiveConfig(): Record<string, string[]> {
			return { ...effective };
		},
	};
}

interface MountedComponentWidget {
	key: string;
	placement: WidgetPlacement;
	component: ExtensionComponentLike;
	pendingTimer?: ReturnType<typeof setTimeout>;
}

interface MountedCustomOverlay {
	viewId: string;
	title: string;
	overlay: boolean;
	overlayOptions?: unknown;
	hidden: boolean;
	width: number;
	component?: ExtensionComponentLike;
	pendingTimer?: ReturnType<typeof setTimeout>;
	unregisterAction?: () => void;
	finish: (value: unknown) => void;
}

interface AutocompleteProviderLike {
	getSuggestions?(
		lines: string[],
		cursorLine: number,
		cursorCol: number,
		options?: { signal?: AbortSignal; force?: boolean },
	): Promise<{ items: Array<{ value: string; label?: string; description?: string }>; prefix?: string } | null> | {
		items: Array<{ value: string; label?: string; description?: string }>;
		prefix?: string;
	} | null;
	applyCompletion?: (...args: unknown[]) => unknown;
}

export interface ExtensionRenderHostOptions {
	getRunner: () => ExtensionRunnerLike | undefined;
	getCwd: () => string;
	getThemeName?: () => string | undefined;
	getEntryById?: (entryId: string) => unknown;
	findToolArgs?: (toolCallId: string) => unknown;
	themeSearchDirs: readonly string[];
	ui: NativeExtensionUIContext;
	uiBridge: NativeUiBridge;
	bridges: MetisBridgeRegistry;
}

const MAX_RENDER_CACHE = 256;
const MAX_TOOL_ARGS_CACHE = 512;
const MAX_COLLAPSED_LINES = 256;
const MAX_EXPANDED_LINES = 4096;

export class ExtensionRenderHost {
	private readonly opts: ExtensionRenderHostOptions;
	private theme: HeadlessTheme;
	private viewportWidth = 120;
	private widgetWidth = 120;
	private viewportHeight = 40;
	private toolsExpanded = false;
	private readonly renderCache = new Map<string, string[]>();
	private readonly toolArgsById = new Map<string, { toolName: string; args: unknown }>();
	private readonly componentWidgets = new Map<string, MountedComponentWidget>();
	private readonly customOverlays = new Map<string, MountedCustomOverlay>();
	private autocompleteProvider: AutocompleteProviderLike = {
		getSuggestions: () => null,
		applyCompletion: (lines, cursorLine, cursorCol) => ({ lines, cursorLine, cursorCol }),
	};
	private autocompleteRegistered = false;
	private unregisterRenderAction: (() => void) | undefined;
	private unregisterLifecycleBridge: (() => void) | undefined;
	private disposed = false;

	constructor(opts: ExtensionRenderHostOptions) {
		this.opts = opts;
		this.theme = loadHeadlessTheme(opts.getThemeName?.(), opts.themeSearchDirs);
		this.unregisterRenderAction = opts.bridges.registerActionHandler("ext_render", async (action) => {
			return this.handleRenderAction(action.kind, action.payload);
		});
		this.unregisterLifecycleBridge = opts.bridges.register({
			id: "ext_render_lifecycle",
			attach() {},
			onSessionTransition: () => {
				this.settleCustomOverlays();
			},
		});
	}

	get currentTheme(): HeadlessTheme {
		return this.theme;
	}

	get currentWidth(): number {
		return this.viewportWidth;
	}

	get isToolsExpanded(): boolean {
		return this.toolsExpanded;
	}

	refreshTheme(themeName?: string): void {
		const nextName = themeName ?? this.opts.getThemeName?.();
		if (nextName && nextName === this.theme.name) return;
		this.theme = loadHeadlessTheme(nextName, this.opts.themeSearchDirs);
		this.renderCache.clear();
		this.rerenderAllComponentWidgets();
		this.rerenderAllCustomOverlays();
	}

	listThemes(): { name: string; path: string | undefined }[] {
		return listAvailableThemeFiles(this.opts.themeSearchDirs);
	}

	getThemeByName(name: string): HeadlessTheme | undefined {
		return loadHeadlessTheme(name, this.opts.themeSearchDirs);
	}

	recordToolArgs(toolCallId: string, toolName: string, args: unknown): void {
		if (!toolCallId) return;
		this.toolArgsById.delete(toolCallId);
		this.toolArgsById.set(toolCallId, { toolName, args });
		if (this.toolArgsById.size > MAX_TOOL_ARGS_CACHE) {
			const oldest = this.toolArgsById.keys().next().value;
			if (oldest !== undefined) this.toolArgsById.delete(oldest);
		}
	}

	recordAssistantEntryToolCalls(entry: unknown): void {
		if (!entry || typeof entry !== "object") return;
		const msg = (entry as { message?: unknown }).message;
		if (!msg || typeof msg !== "object") return;
		const content = (msg as { content?: unknown }).content;
		if (!Array.isArray(content)) return;
		for (const block of content) {
			if (!block || typeof block !== "object") continue;
			const rec = block as { type?: unknown; id?: unknown; name?: unknown; arguments?: unknown };
			if (rec.type === "toolCall" && typeof rec.id === "string" && typeof rec.name === "string") {
				this.recordToolArgs(rec.id, rec.name, rec.arguments ?? {});
			}
		}
	}

	private resolveCustomToolDef(toolName: string): ToolRendererDefLike | undefined {
		const runner = this.opts.getRunner();
		if (!runner) return undefined;
		const baseDef = runner.getToolDefinition?.(toolName);
		const isFastPath = NATIVE_FAST_PATH_TOOLS.has(toolName.toLowerCase());
		if (isFastPath) {
			const src = baseDef?.sourceInfo?.source;
			if (!src || src === "builtin") return undefined;
		}
		const resolved = runner.resolveToolRenderers
			? runner.resolveToolRenderers(toolName, () => baseDef)
			: baseDef;
		if (!resolved || typeof resolved !== "object") return undefined;
		if (typeof resolved.renderCall !== "function" && typeof resolved.renderResult !== "function") {
			return undefined;
		}
		return resolved;
	}

	hasCustomToolRenderer(toolName: string): boolean {
		return this.resolveCustomToolDef(toolName) !== undefined;
	}

	hasCustomMessageRenderer(customType: string): boolean {
		const runner = this.opts.getRunner();
		return typeof runner?.getMessageRenderer?.(customType) === "function";
	}

	private makeKeyText(): (id: string) => string {
		return (id: string) => DEFAULT_KEYBINDING_TEXT[id] ?? id;
	}

	private makeKeyHint(): (id: string, desc: string) => string {
		const kt = this.makeKeyText();
		return (id: string, desc: string) => `${this.theme.fg("dim", kt(id))} ${this.theme.fg("muted", desc)}`;
	}

	private putCache(key: string, lines: string[]): string[] {
		this.renderCache.delete(key);
		this.renderCache.set(key, lines);
		if (this.renderCache.size > MAX_RENDER_CACHE) {
			const oldest = this.renderCache.keys().next().value;
			if (oldest !== undefined) this.renderCache.delete(oldest);
		}
		return lines;
	}

	renderTool(input: {
		toolCallId: string;
		toolName: string;
		args?: unknown;
		result?: { content?: unknown; details?: unknown };
		isError: boolean;
		isPartial: boolean;
		durationMs?: number;
		width?: number;
		expanded?: boolean;
		cacheKey?: string;
	}): string[] | undefined {
		const def = this.resolveCustomToolDef(input.toolName);
		if (!def) return undefined;
		const width = Math.max(20, Math.floor(input.width ?? this.viewportWidth));
		const expanded = input.expanded ?? this.toolsExpanded;
		const cacheKey =
			!input.isPartial && input.cacheKey
				? `tool|${input.cacheKey}|${width}|${expanded ? 1 : 0}|${this.theme.name}`
				: undefined;
		if (cacheKey) {
			const cached = this.renderCache.get(cacheKey);
			if (cached) return cached;
		}

		const recorded = this.toolArgsById.get(input.toolCallId);
		const args =
			input.args !== undefined
				? input.args
				: (recorded?.args ?? this.opts.findToolArgs?.(input.toolCallId) ?? {});
		const outputPad = 1;
		const shell = def.renderShell ?? "default";
		const innerWidth = shell === "self" ? width : Math.max(1, width - outputPad * 2);
		const ctx: Record<string, unknown> = {
			args,
			toolCallId: input.toolCallId,
			invalidate: () => {},
			state: {},
			cwd: this.opts.getCwd(),
			executionStarted: true,
			argsComplete: !input.isPartial,
			argsReceived: true,
			isPartial: input.isPartial,
			expanded,
			showImages: false,
			isError: input.isError,
			durationMs: input.isPartial ? undefined : input.durationMs,
			outputPad,
			keyText: this.makeKeyText(),
			keyHint: this.makeKeyHint(),
		};

		const rawLines: string[] = [];
		try {
			if (typeof def.renderCall === "function") {
				const callComp = def.renderCall(args, this.theme, ctx);
				if (callComp && typeof callComp.render === "function") {
					const rendered = callComp.render(innerWidth);
					if (Array.isArray(rendered)) {
						for (const item of rendered) rawLines.push(...String(item).split(/\r?\n/));
					}
				}
			}
		} catch {}

		if (input.result) {
			try {
				if (typeof def.renderResult === "function") {
					const normalizedResult = {
						content: Array.isArray(input.result.content) ? input.result.content : [],
						details: input.result.details,
					};
					const resComp = def.renderResult(normalizedResult, { expanded, isPartial: input.isPartial }, this.theme, ctx);
					if (resComp && typeof resComp.render === "function") {
						const rendered = resComp.render(innerWidth);
						if (Array.isArray(rendered)) {
							for (const item of rendered) rawLines.push(...String(item).split(/\r?\n/));
						}
					}
				}
			} catch {}
		}

		if (rawLines.length === 0) return undefined;
		const cap = expanded ? MAX_EXPANDED_LINES : MAX_COLLAPSED_LINES;
		const clipped = rawLines.length > cap ? rawLines.slice(0, cap) : rawLines;
		let finalLines: string[];
		if (shell === "self") {
			finalLines = clipped;
		} else {
			const bgToken = input.isPartial ? "toolPendingBg" : input.isError ? "toolErrorBg" : "toolSuccessBg";
			const bgAnsi = this.theme.getBgAnsi(bgToken);
			const blank = applyBgFill("", width, outputPad, bgAnsi);
			finalLines = [blank, ...clipped.map((l) => applyBgFill(l, width, outputPad, bgAnsi)), blank];
		}
		return cacheKey ? this.putCache(cacheKey, finalLines) : finalLines;
	}

	renderCustomMessage(input: {
		entryId: string;
		customType: string;
		content: unknown;
		details?: unknown;
		timestamp?: string;
		width?: number;
		expanded?: boolean;
	}): string[] | undefined {
		const runner = this.opts.getRunner();
		const renderer = runner?.getMessageRenderer?.(input.customType);
		if (typeof renderer !== "function") return undefined;
		const width = Math.max(20, Math.floor(input.width ?? this.viewportWidth));
		const expanded = input.expanded ?? this.toolsExpanded;
		const cacheKey = `msg|${input.entryId}|${width}|${expanded ? 1 : 0}|${this.theme.name}`;
		const cached = this.renderCache.get(cacheKey);
		if (cached) return cached;

		const message: Record<string, unknown> = {
			role: "custom",
			customType: input.customType,
			content: input.content,
			display: true,
			details: input.details,
			timestamp: input.timestamp ? Date.parse(input.timestamp) || Date.now() : Date.now(),
		};
		try {
			const comp = renderer(
				message,
				{ expanded, outputPad: 1, keyText: this.makeKeyText(), keyHint: this.makeKeyHint() },
				this.theme,
			);
			if (!comp || typeof comp.render !== "function") return undefined;
			const rendered = comp.render(width);
			if (!Array.isArray(rendered) || rendered.length === 0) return undefined;
			const cap = expanded ? MAX_EXPANDED_LINES : MAX_COLLAPSED_LINES;
			const flat: string[] = [];
			for (const item of rendered) {
				for (const part of String(item).split(/\r?\n/)) {
					flat.push(part);
					if (flat.length >= cap) break;
				}
				if (flat.length >= cap) break;
			}
			return this.putCache(cacheKey, flat);
		} catch {
			return undefined;
		}
	}

	enrichHistoryBody(
		entry: unknown,
		entryId: string,
		findToolArgs?: (toolCallId: string) => unknown,
	): { body: unknown; renderedLines?: string[] } {
		if (!entry || typeof entry !== "object") return { body: entry };
		const rec = entry as Record<string, unknown>;
		if (rec.type === "message") {
			const msg = rec.message as Record<string, unknown> | undefined;
			if (msg?.role === "assistant") {
				this.recordAssistantEntryToolCalls(entry);
				return { body: entry };
			}
			if (msg?.role === "toolResult" && typeof msg.toolName === "string") {
				const toolCallId = typeof msg.toolCallId === "string" ? msg.toolCallId : entryId;
				const scannedArgs = this.toolArgsById.has(toolCallId) ? undefined : findToolArgs?.(toolCallId);
				if (scannedArgs !== undefined) {
					this.recordToolArgs(toolCallId, msg.toolName, scannedArgs);
				}
				const lines = this.renderTool({
					toolCallId,
					toolName: msg.toolName,
					...(scannedArgs !== undefined ? { args: scannedArgs } : {}),
					result: { content: msg.content, details: msg.details },
					isError: Boolean(msg.isError),
					isPartial: false,
					durationMs: typeof msg.durationMs === "number" ? msg.durationMs : undefined,
					cacheKey: entryId,
				});
				if (lines && lines.length > 0) {
					return {
						body: { ...rec, __metisRenderedLines: lines, __metisRenderedWidth: this.viewportWidth },
						renderedLines: lines,
					};
				}
			}
		} else if (rec.type === "custom_message" && typeof rec.customType === "string") {
			const lines = this.renderCustomMessage({
				entryId,
				customType: rec.customType,
				content: rec.content,
				details: rec.details,
				timestamp: typeof rec.timestamp === "string" ? rec.timestamp : undefined,
			});
			if (lines && lines.length > 0) {
				return {
					body: { ...rec, __metisRenderedLines: lines, __metisRenderedWidth: this.viewportWidth },
					renderedLines: lines,
				};
			}
		}
		return { body: entry };
	}

	setComponentWidget(
		key: string,
		factory: ((tui: unknown, theme: HeadlessTheme) => ExtensionComponentLike) | undefined,
		placement: WidgetPlacement,
	): void {
		const prev = this.componentWidgets.get(key);
		if (prev) {
			if (prev.pendingTimer) clearTimeout(prev.pendingTimer);
			try {
				prev.component.dispose?.();
			} catch {}
			this.componentWidgets.delete(key);
		}
		if (!factory) {
			this.opts.uiBridge.sendWidget(key, null, placement);
			return;
		}
		const mounted: MountedComponentWidget = {
			key,
			placement,
			component: { render: () => [] },
		};
		const virtualTui = {
			requestRender: () => {
				if (mounted.pendingTimer) return;
				mounted.pendingTimer = setTimeout(() => {
					mounted.pendingTimer = undefined;
					this.pushComponentWidget(mounted);
				}, 16);
				mounted.pendingTimer.unref?.();
			},
			terminal: {
				get columns() {
					return selfWidth();
				},
				get rows() {
					return selfHeight();
				},
			},
		};
		const selfWidth = () => this.viewportWidth;
		const selfHeight = () => this.viewportHeight;
		try {
			const comp = factory(virtualTui, this.theme);
			if (!comp || typeof comp.render !== "function") {
				this.opts.uiBridge.sendWidget(key, null, placement);
				return;
			}
			mounted.component = comp;
			this.componentWidgets.set(key, mounted);
			this.pushComponentWidget(mounted);
		} catch (err) {
			this.opts.ui.notify(
				`Widget "${key}" failed: ${err instanceof Error ? err.message : String(err)}`,
				"warning",
			);
		}
	}

	private pushComponentWidget(mounted: MountedComponentWidget): void {
		try {
			const lines = mounted.component.render(this.widgetWidth);
			const normalized: string[] = [];
			if (Array.isArray(lines)) {
				for (const item of lines) {
					for (const part of String(item).split(/\r?\n/)) {
						normalized.push(part);
						if (normalized.length >= 32) break;
					}
					if (normalized.length >= 32) break;
				}
			}
			this.opts.uiBridge.sendWidget(mounted.key, normalized.length > 0 ? normalized : null, mounted.placement);
		} catch {}
	}

	private rerenderAllComponentWidgets(): void {
		for (const mounted of this.componentWidgets.values()) {
			this.pushComponentWidget(mounted);
		}
	}

	private computeOverlayWidth(overlay: boolean, overlayOptions: unknown): number {
		const resolved =
			typeof overlayOptions === "function" ? (overlayOptions as () => unknown)() : overlayOptions;
		const rec = resolved && typeof resolved === "object" ? (resolved as Record<string, unknown>) : undefined;
		const spec = rec?.width;
		let w = overlay ? Math.min(this.viewportWidth, 84) : this.viewportWidth;
		if (typeof spec === "number" && Number.isFinite(spec)) {
			w = Math.floor(spec);
		} else if (typeof spec === "string" && spec.endsWith("%")) {
			const pct = Number.parseFloat(spec.slice(0, -1));
			if (Number.isFinite(pct) && pct > 0) w = Math.floor((this.viewportWidth * pct) / 100);
		}
		return Math.max(20, Math.min(this.viewportWidth, w));
	}

	openCustomOverlay<T>(
		factory: (
			tui: unknown,
			theme: HeadlessTheme,
			keybindings: unknown,
			done: (result: T) => void,
		) => ExtensionComponentLike | Promise<ExtensionComponentLike>,
		options?: {
			overlay?: boolean;
			overlayOptions?: unknown;
			onHandle?: (handle: {
				hide(): void;
				setHidden(hidden: boolean): void;
				isHidden(): boolean;
				focus(): void;
				unfocus(): void;
				isFocused(): boolean;
			}) => void;
		},
	): Promise<T> {
		const viewId = `ext-custom-${randomUUID().slice(0, 8)}`;
		const overlay = Boolean(options?.overlay);
		return new Promise<T>((resolve, reject) => {
			let settled = false;
			const mounted: MountedCustomOverlay = {
				viewId,
				title: "Extension",
				overlay,
				overlayOptions: options?.overlayOptions,
				hidden: false,
				width: this.computeOverlayWidth(overlay, options?.overlayOptions),
				finish: (value: unknown) => {
					if (settled) return;
					settled = true;
					if (mounted.pendingTimer) clearTimeout(mounted.pendingTimer);
					mounted.unregisterAction?.();
					this.customOverlays.delete(viewId);
					try {
						mounted.component?.dispose?.();
					} catch {}
					this.opts.ui.closeView(viewId, "done");
					resolve(value as T);
				},
			};

			const renderNow = () => {
				if (settled || !mounted.component) return;
				mounted.width = this.computeOverlayWidth(mounted.overlay, mounted.overlayOptions);
				let lines: string[] = [];
				try {
					const raw = mounted.component.render(mounted.width);
					if (Array.isArray(raw)) lines = raw.slice(0, 256).map(String);
				} catch {}
				this.opts.ui.patchView(viewId, {
					lines,
					width: mounted.width,
					overlay: mounted.overlay,
					hidden: mounted.hidden,
				});
			};

			const selfHost = this;
			const virtualTui = {
				requestRender: () => {
					if (settled || mounted.pendingTimer) return;
					mounted.pendingTimer = setTimeout(() => {
						mounted.pendingTimer = undefined;
						renderNow();
					}, 16);
					mounted.pendingTimer.unref?.();
				},
				terminal: {
					get columns() {
						return selfHost.viewportWidth;
					},
					get rows() {
						return selfHost.viewportHeight;
					},
				},
			};

			const done = (result: T) => mounted.finish(result);
			if (this.disposed) {
				mounted.finish(undefined);
				return;
			}
			this.customOverlays.set(viewId, mounted);
			Promise.resolve()
				.then(() => factory(virtualTui, this.theme, makeKeybindingsAdapter(), done))
				.then((comp) => {
					if (settled || this.disposed) {
						comp?.dispose?.();
						return;
					}
					mounted.component = comp;
					let initialLines: string[] = [];
					try {
						const raw = comp.render(mounted.width);
						if (Array.isArray(raw)) initialLines = raw.slice(0, 256).map(String);
					} catch {}
					this.opts.ui.openView(
						"ext_custom",
						mounted.title,
						{
							lines: initialLines,
							width: mounted.width,
							overlay: mounted.overlay,
							hidden: mounted.hidden,
						},
						viewId,
					);
					mounted.unregisterAction = this.opts.bridges.registerActionHandler(viewId, (action) => {
						if (settled) return { ok: false };
						const p = (action.payload ?? {}) as Record<string, unknown>;
						if (action.kind === "input" && typeof p.data === "string") {
							try {
								mounted.component?.handleInput?.(p.data);
							} catch {}
							if (!settled) renderNow();
							return { ok: true };
						}
						if (action.kind === "mouse") {
							try {
								mounted.component?.handleMouse?.(p);
							} catch {}
							if (!settled) renderNow();
							return { ok: true };
						}
						if (action.kind === "resize") {
							if (typeof p.width === "number" && p.width >= 20) {
								this.viewportWidth = Math.floor(p.width);
							}
							if (typeof p.height === "number" && p.height >= 8) {
								this.viewportHeight = Math.floor(p.height);
							}
							if (!settled) renderNow();
							return { ok: true };
						}
						if (action.kind === "close") {
							mounted.finish(undefined);
							return { ok: true };
						}
						return { ok: false };
					});
					options?.onHandle?.({
						hide: () => mounted.finish(undefined),
						setHidden: (h: boolean) => {
							mounted.hidden = Boolean(h);
							renderNow();
						},
						isHidden: () => mounted.hidden,
						focus: () => {},
						unfocus: () => {},
						isFocused: () => !mounted.hidden,
					});
				})
				.catch((err) => {
					if (!settled) {
						settled = true;
						reject(err);
					}
				});
		});
	}

	private rerenderAllCustomOverlays(): void {
		for (const mounted of this.customOverlays.values()) {
			if (!mounted.component) continue;
			mounted.width = this.computeOverlayWidth(mounted.overlay, mounted.overlayOptions);
			try {
				const raw = mounted.component.render(mounted.width);
				const lines = Array.isArray(raw) ? raw.slice(0, 256).map(String) : [];
				this.opts.ui.patchView(mounted.viewId, {
					lines,
					width: mounted.width,
					overlay: mounted.overlay,
					hidden: mounted.hidden,
				});
			} catch {}
		}
	}

	addAutocompleteProvider(factory: (current: AutocompleteProviderLike) => AutocompleteProviderLike): void {
		this.autocompleteProvider = factory(this.autocompleteProvider);
		if (this.autocompleteRegistered) return;
		this.autocompleteRegistered = true;
		this.opts.bridges.registerCompletionProvider({
			id: "ext-autocomplete",
			priority: 5,
			query: async (query: CompletionQueryPayload, signal: AbortSignal): Promise<CompletionResultPayload> => {
				const res = await this.autocompleteProvider.getSuggestions?.([query.lineText], 0, query.cursor, {
					signal,
				});
				if (!res || !Array.isArray(res.items) || res.items.length === 0) {
					return {
						draftRev: query.draftRev,
						coordUnit: query.coordUnit,
						replaceStart: query.cursor,
						replaceEnd: query.cursor,
						items: [],
					};
				}
				const prefixLen = typeof res.prefix === "string" ? res.prefix.length : query.prefix.length;
				const items: CompletionItem[] = res.items.slice(0, query.limit || 50).map((it) => ({
					value: String(it.value),
					label: String(it.label ?? it.value),
					...(typeof it.description === "string" ? { description: it.description } : {}),
				}));
				return {
					draftRev: query.draftRev,
					coordUnit: query.coordUnit,
					replaceStart: Math.max(0, query.cursor - prefixLen),
					replaceEnd: query.cursor,
					items,
				};
			},
		});
	}

	setToolsExpanded(expanded: boolean): void {
		this.toolsExpanded = expanded;
		this.opts.uiBridge.sendStatus("metis:tools-expanded", expanded ? "1" : "0");
	}

	private handleRenderAction(name: string, payload: unknown): Record<string, unknown> {
		const p = payload && typeof payload === "object" ? (payload as Record<string, unknown>) : {};
		if (name === "set_viewport") {
			const nextW = typeof p.width === "number" && p.width >= 20 ? Math.floor(p.width) : this.viewportWidth;
			const nextWidgetW =
				typeof p.widgetWidth === "number" && p.widgetWidth >= 20 ? Math.floor(p.widgetWidth) : nextW;
			const nextH = typeof p.height === "number" && p.height >= 8 ? Math.floor(p.height) : this.viewportHeight;
			const widthChanged = nextW !== this.viewportWidth || nextWidgetW !== this.widgetWidth;
			this.viewportWidth = nextW;
			this.widgetWidth = nextWidgetW;
			this.viewportHeight = nextH;
			if (typeof p.toolsExpanded === "boolean") {
				this.toolsExpanded = p.toolsExpanded;
			}
			if (widthChanged) {
				this.rerenderAllComponentWidgets();
				this.rerenderAllCustomOverlays();
			}
			return { width: this.viewportWidth, widgetWidth: this.widgetWidth, height: this.viewportHeight };
		}
		if (name === "render_entries") {
			const width = typeof p.width === "number" && p.width >= 20 ? Math.floor(p.width) : this.viewportWidth;
			const expanded = typeof p.expanded === "boolean" ? p.expanded : this.toolsExpanded;
			this.viewportWidth = width;
			this.toolsExpanded = expanded;
			const items = Array.isArray(p.items) ? (p.items as Array<Record<string, unknown>>) : [];
			const rendered: Record<string, string[]> = {};
			for (const item of items.slice(0, 64)) {
				const id = typeof item.id === "string" ? item.id : "";
				if (!id) continue;
				const entryId = typeof item.entryId === "string" ? item.entryId : id;
				const entry = this.opts.getEntryById?.(entryId) as Record<string, unknown> | undefined;
				if (!entry) continue;
				if (entry.type === "message") {
					const msg = entry.message as Record<string, unknown> | undefined;
					if (msg?.role === "toolResult" && typeof msg.toolName === "string") {
						const toolCallId = typeof msg.toolCallId === "string" ? msg.toolCallId : entryId;
						const lines = this.renderTool({
							toolCallId,
							toolName: msg.toolName,
							result: { content: msg.content, details: msg.details },
							isError: Boolean(msg.isError),
							isPartial: false,
							durationMs: typeof msg.durationMs === "number" ? msg.durationMs : undefined,
							width,
							expanded,
							cacheKey: entryId,
						});
						if (lines && lines.length > 0) rendered[id] = lines;
					}
				} else if (entry.type === "custom_message" && typeof entry.customType === "string") {
					const lines = this.renderCustomMessage({
						entryId,
						customType: entry.customType,
						content: entry.content,
						details: entry.details,
						timestamp: typeof entry.timestamp === "string" ? entry.timestamp : undefined,
						width,
						expanded,
					});
					if (lines && lines.length > 0) rendered[id] = lines;
				}
			}
			return { rendered, width, expanded };
		}
		return {};
	}

	settleCustomOverlays(): void {
		for (const ov of [...this.customOverlays.values()]) {
			ov.finish(undefined);
		}
		this.customOverlays.clear();
	}

	dispose(reason = "dispose"): void {
		this.disposed = true;
		this.unregisterRenderAction?.();
		this.unregisterRenderAction = undefined;
		this.unregisterLifecycleBridge?.();
		this.unregisterLifecycleBridge = undefined;
		for (const w of this.componentWidgets.values()) {
			if (w.pendingTimer) clearTimeout(w.pendingTimer);
			try {
				w.component.dispose?.();
			} catch {}
		}
		this.componentWidgets.clear();
		this.settleCustomOverlays();
		this.renderCache.clear();
		void reason;
	}
}
