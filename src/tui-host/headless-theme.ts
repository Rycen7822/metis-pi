import { existsSync, readdirSync, readFileSync } from "node:fs";
import path from "node:path";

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

function findGamutIntersection(
	a: number,
	b: number,
	L1: number,
	C1: number,
	L0: number,
	cusp: [number, number],
): number {
	const [cuspL, cuspC] = cusp;
	if ((L1 - L0) * cuspC - (cuspL - L0) * C1 <= 0) {
		return (cuspC * L0) / (C1 * cuspL + cuspC * (L0 - L1));
	}
	const t = (cuspC * (L0 - 1)) / (C1 * (cuspL - 1) + cuspC * (L0 - L1));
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
	const C0 = (L * STmax[0]) / (1 - k * S0);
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
	const okhsl = /^okhsl\(\s*([0-9.]+)(?:deg)?\s+([0-9.]+)(%)?\s+([0-9.]+)(%)?\s*\)$/i.exec(trimmed);
	if (okhsl) {
		const h = Number(okhsl[1]);
		const sPct = okhsl[3] ? Number(okhsl[2]) : Number(okhsl[2]) * 100;
		const lPct = okhsl[5] ? Number(okhsl[4]) : Number(okhsl[4]) * 100;
		const [r, g, b] = okhslToRgb(h, sPct, lPct);
		return `2;${r};${g};${b}`;
	}
	const oklch = /^oklch\(\s*([0-9.]+)(%)?\s+([0-9.]+)\s+([0-9.]+)(?:deg)?\s*\)$/i.exec(trimmed);
	if (oklch) {
		const L = oklch[2] ? clamp01(Number(oklch[1]) / 100) : clamp01(Number(oklch[1]));
		const C = Number(oklch[3]);
		const rad = (((Number(oklch[4]) % 360) + 360) % 360) * (Math.PI / 180);
		const [r, g, b] = oklabToRgb(L, C * Math.cos(rad), C * Math.sin(rad));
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
