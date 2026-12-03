import { readFile, unlink } from "node:fs/promises";
import { errorMessage } from "./search-error-redaction.ts";
import { extractHeadingTitle, type ExtractedContent, type ExtractOptions, type RegisteredToolNames } from "./content.ts";
import {
	getActiveProxy,
	hasScopedProxyDecision,
	loadConfiguredProxy,
	normalizeProxyUrl,
	webFetch as fetch,
	type ProxiedRequestInit,
} from "./proxy-transport.ts";
import { extractMediaFrames } from "./media-frames.ts";
import { webCredentialsPath, loadWebAccessConfig, webPreferencesPath } from "./config.ts";
import pLimit from "p-limit";
import { activityMonitor } from "./activity.ts";
import { extractRSCContent } from "./rsc-extract.ts";
import { extractPDFToMarkdown, isPDF, loadPDFConfig } from "./pdf-extract.ts";
import { extractGitHub } from "./github-extract.ts";
import { extractGitHubIssuePr } from "./github-issue-pr.ts";
import { isYouTubeURL, isYouTubeEnabled, extractYouTube } from "./youtube-extract.ts";
import { CredentialResolutionError } from "./credential-source.ts";
import { extractWithUrlContext, extractWithGeminiWeb } from "./gemini-url-context.ts";
import { extractWithParallel, isParallelAvailable } from "./parallel.ts";
import { extractWithParallelMcp } from "./parallel-mcp.ts";
import { extractWithTinyFish, isTinyFishAvailable } from "./tinyfish.ts";
import { extractWithSearch1API, isSearch1APIAvailable } from "./search1api.ts";
import { extractWithQuerit, isQueritAvailable } from "./querit.ts";
import { extractWithKagi, isKagiExtractAvailable } from "./kagi.ts";
import { extractWithOllama, isOllamaFetchAvailable } from "./ollama.ts";
import { extractWithFirecrawl, isFirecrawlAvailable } from "./firecrawl.ts";
import { extractWithCrawl4ai, isCrawl4aiAvailable } from "./crawl4ai.ts";
import { extractWithBrightDataUnlocker, isBrightDataUnlockerAvailable } from "./brightdata-unlocker.ts";
import { isVideoFile, extractVideo } from "./video-extract.ts";
import { appendDeclaredWebLinks, discoverDeclaredWebLinks, type DeclaredWebLink } from "./declared-web-links.ts";
import { fetchRemoteUrl, loadFetchContentDomainPolicy, loadSsrfConfig, validateRemoteUrl, type DomainPolicy, type Lookup, type SsrfConfig } from "./ssrf-protection.ts";
import { isImageEnabled } from "./feature-config.ts";
import { assertAuthFetchUrl, authFetchRedirectGuard, type AuthFetchProfile } from "./auth-fetch.ts";
import { getBrowserCookiesForHosts } from "./chrome-cookies.ts";
import { sanitizeInlineDataUris } from "./data-uri-sanitize.ts";
import {
	extractHtmlWithNativeWorker,
	fetchAndExtractWithNativeWorker,
	isNativeWebWorkerAvailable,
} from "./native-worker.ts";

const DEFAULT_TIMEOUT_MS = 30000;
const MAX_CONFIGURED_TIMEOUT_MS = 2_147_483_647;
const CONCURRENT_LIMIT = 3;
const WEB_PREFERENCES_PATH = webPreferencesPath();

function loadFetchTimeoutMs(): number {
	const raw = loadWebAccessConfig();
	const fetchConfig = (raw as Record<string, unknown>).fetch;
	if (fetchConfig === undefined) return DEFAULT_TIMEOUT_MS;
	if (!fetchConfig || typeof fetchConfig !== "object" || Array.isArray(fetchConfig)) {
		throw new Error(`fetch in ${WEB_PREFERENCES_PATH} must be an object`);
	}

	const value = (fetchConfig as Record<string, unknown>).timeout;
	if (value === undefined) return DEFAULT_TIMEOUT_MS;
	if (typeof value !== "number" || !Number.isFinite(value) || value <= 0) {
		throw new Error(`Invalid fetch.timeout in ${WEB_PREFERENCES_PATH}: expected a positive finite number of seconds, got ${JSON.stringify(value)}`);
	}
	const timeoutMs = Math.ceil(value * 1000);
	if (!Number.isSafeInteger(timeoutMs) || timeoutMs < 1 || timeoutMs > MAX_CONFIGURED_TIMEOUT_MS) {
		throw new Error(`Invalid fetch.timeout in ${WEB_PREFERENCES_PATH}: converted timeout must be a finite safe integer `
			+ `from 1 through ${MAX_CONFIGURED_TIMEOUT_MS} milliseconds`);
	}
	return Math.max(1, timeoutMs);
}

const NON_RECOVERABLE_ERRORS = ["Unsupported content type", "Response too large", "PDF extraction is disabled", "Image fetching is disabled"];
const MIN_USEFUL_CONTENT = 500;
const SUPPORTED_IMAGE_TYPES = new Set(["image/png", "image/jpeg", "image/webp", "image/gif"]);
const FETCH_PROVIDERS = ["http", "firecrawl", "crawl4ai", "jina", "tinyfish", "search1api", "querit", "kagi", "ollama", "parallel", "parallel-mcp", "brightdata", "gemini"] as const;
type FetchProvider = typeof FETCH_PROVIDERS[number];
type FetchRouting = { providers: FetchProvider[]; allowRemoteHostedProviders: boolean };
const DEFAULT_FETCH_PROVIDER_ORDER: FetchProvider[] = ["http", "firecrawl", "crawl4ai", "jina", "tinyfish", "search1api", "querit", "kagi", "ollama", "parallel", "brightdata", "gemini"];
const REMOTE_HOSTED_FETCH_PROVIDERS = new Set<FetchProvider>(["jina", "tinyfish", "search1api", "querit", "kagi", "ollama", "parallel", "parallel-mcp", "brightdata", "gemini"]);

export { loadSsrfConfig } from "./ssrf-protection.ts";

export function loadSsrfAllowRanges(): string[] {
	return loadSsrfConfig().allowRanges;
}

function isConfigParseError(err: unknown): boolean {
	return errorMessage(err).startsWith("Failed to parse ");
}

function isAbortError(err: unknown): boolean {
	return errorMessage(err).toLowerCase().includes("abort");
}

function isAbortException(err: unknown): boolean {
	return err instanceof DOMException && (err.name === "AbortError" || err.name === "TimeoutError");
}

function isRedirectPolicyError(message: string): boolean {
	return message.startsWith("Authenticated fetch refused cross-origin redirect") ||
		message.startsWith("Blocked internal ") ||
		message.startsWith("Blocked hostname by fetch_content domain policy") ||
		message.startsWith("Hostname not allowed by fetch_content domain policy") ||
		message.startsWith("Too many redirects fetching ") ||
		message === "Only HTTP and HTTPS URLs can be fetched remotely" ||
		message === "URL must include a hostname" ||
		message.startsWith("Failed to resolve ");
}

// Errors that end routing: no other provider may be tried after them.
function isNonRecoverableHttpError(error: string | null): boolean {
	return !!error && (NON_RECOVERABLE_ERRORS.some(prefix => error.startsWith(prefix)) ||
		isRedirectPolicyError(error) || isConfigParseError(error));
}

function imageGateError(): string | null {
	try {
		return isImageEnabled() ? null : "Image fetching is disabled by image.enabled";
	} catch (err) {
		return errorMessage(err);
	}
}

async function resolveAuthCookieHeader(url: string | URL, profile: AuthFetchProfile): Promise<string> {
	const parsed = assertAuthFetchUrl(profile, url.toString());
	const result = await getBrowserCookiesForHosts({ hosts: [parsed.hostname], profile: profile.chromeProfile, requestUrl: parsed });
	if (result.ok === false) {
		throw new Error(`Authenticated fetch profile ${profile.name} could not read browser cookies: ${result.diagnostic.message}`);
	}
	if (result.cookieHeader) return result.cookieHeader;
	throw new Error(`Authenticated fetch profile ${profile.name} could not build a cookie header`);
}

async function fetchAuthenticatedRemoteUrl(
	url: string,
	init: RequestInit,
	validationOptions: { ssrf: SsrfConfig; domainPolicy: DomainPolicy; lookup?: Lookup; proxy?: string; fetch?: typeof globalThis.fetch },
	profile: AuthFetchProfile,
): Promise<Response> {
	return fetchRemoteUrl(url, init, {
		allowRanges: validationOptions.ssrf.allowRanges,
		trustEnvProxy: validationOptions.ssrf.trustEnvProxy,
		domainPolicy: validationOptions.domainPolicy,
		proxy: validationOptions.proxy,
		fetch: validationOptions.fetch,
		...(validationOptions.lookup ? { lookup: validationOptions.lookup } : {}),
		async beforeRequest(current, requestInit) {
			const headers = new Headers(requestInit.headers);
			headers.set("cookie", await resolveAuthCookieHeader(current, profile));
			return { ...requestInit, headers };
		},
		onRedirect({ from, to, init: nextInit }) {
			authFetchRedirectGuard(profile, from, to);
			return nextInit;
		},
	});
}

function loadFetchRouting(): FetchRouting {
	const raw = loadWebAccessConfig();
	if (!Object.hasOwn(raw, "fetchRouting")) {
		return { providers: DEFAULT_FETCH_PROVIDER_ORDER, allowRemoteHostedProviders: false };
	}
	const routing = raw.fetchRouting;
	if (!routing || typeof routing !== "object" || Array.isArray(routing)) {
		throw new Error(`fetchRouting in ${WEB_PREFERENCES_PATH} must be an object`);
	}

	const routingConfig = routing as Record<string, unknown>;
	const providersValue = routingConfig.providers;
	let providers = DEFAULT_FETCH_PROVIDER_ORDER;
	if (providersValue !== undefined) {
		if (!Array.isArray(providersValue) || providersValue.length === 0) {
			throw new Error(`fetchRouting.providers in ${WEB_PREFERENCES_PATH} must be a non-empty array`);
		}

		providers = [];
		for (const provider of providersValue) {
			const normalized = typeof provider === "string" ? provider.trim().toLowerCase() : "";
			if (!FETCH_PROVIDERS.includes(normalized as FetchProvider)) {
				throw new Error(`fetchRouting.providers in ${WEB_PREFERENCES_PATH} contains an invalid provider: ${String(provider)}`);
			}
			if (providers.includes(normalized as FetchProvider)) {
				throw new Error(`fetchRouting.providers in ${WEB_PREFERENCES_PATH} must not contain duplicates: ${normalized}`);
			}
			providers.push(normalized as FetchProvider);
		}
	}

	const allowRemoteHostedProvidersValue = routingConfig.allowRemoteHostedProviders;
	if (allowRemoteHostedProvidersValue !== undefined && typeof allowRemoteHostedProvidersValue !== "boolean") {
		throw new Error(`fetchRouting.allowRemoteHostedProviders in ${WEB_PREFERENCES_PATH} must be a boolean`);
	}

	return { providers, allowRemoteHostedProviders: allowRemoteHostedProvidersValue === true };
}

/** Guidance for definitive origin 404/410 responses: no extraction provider
 * can retrieve a page the origin says is gone, so point at the registered
 * search/fetch tools (when the caller knows them) instead of provider config. */
function notFoundGuidance(result: ExtractedContent, toolNames?: RegisteredToolNames): string {
	const lines = [
		result.error ?? `HTTP ${result.status}`,
		"",
		`The origin server says this page does not exist (HTTP ${result.status}), so extraction providers cannot retrieve it.`,
	];
	if (toolNames?.webSearch && toolNames.fetchContent) {
		lines.push(`The page may have moved or been renamed. Use ${toolNames.webSearch} to find the current URL, then retry ${toolNames.fetchContent} with it.`);
	} else if (toolNames?.webSearch) {
		lines.push(`The page may have moved or been renamed. Use ${toolNames.webSearch} to find the current URL.`);
	} else {
		lines.push("The page may have moved or been renamed. Find the current URL, then retry the fetch with it.");
	}
	return lines.join("\n");
}


/** Fallback-list hint for the keyless Jina Reader. Returns null when Jina
 * already ran for this fetch, and otherwise names only the config change still
 * missing, so users keep their existing or default provider order. */
function jinaReaderGuidance(routing: FetchRouting, providerOrder: FetchProvider[], needsRemoteOptIn: boolean): string | null {
	if (providerOrder.includes("jina")) return null;
	const privacy = "target URLs are fetched through Jina's infrastructure";
	const optInCaveat = "this also allows the other hosted providers in your fetch provider order";
	if (routing.providers.includes("jina")) {
		return `  • Enable the keyless Jina Reader fallback: set fetchRouting.allowRemoteHostedProviders to true in ${WEB_PREFERENCES_PATH} `
			+ `(Jina is already in your fetch provider order; ${optInCaveat}; ${privacy})`;
	}
	return needsRemoteOptIn
		? `  • Enable the keyless Jina Reader fallback: add "jina" to your existing fetchRouting.providers `
			+ `and set fetchRouting.allowRemoteHostedProviders to true in ${WEB_PREFERENCES_PATH} (${optInCaveat}; ${privacy})`
		: `  • Enable the keyless Jina Reader fallback: add "jina" to your existing fetchRouting.providers in ${WEB_PREFERENCES_PATH} (${privacy})`;
}
function abortedResult(url: string): ExtractedContent {
	return { url, title: "", content: "", error: "Aborted" };
}

function isUnpatchedGlobalFetch(): boolean {
	const src = Function.prototype.toString.call(globalThis.fetch);
	return src.includes("internal/deps/undici") || src.includes("[native code]");
}

function hasAnyEnvProxy(): boolean {
	for (const candidate of [
		process.env.HTTPS_PROXY, process.env.https_proxy,
		process.env.HTTP_PROXY, process.env.http_proxy,
		process.env.ALL_PROXY, process.env.all_proxy,
	]) {
		if (!candidate?.trim()) continue;
		try {
			if (normalizeProxyUrl(candidate, "proxy environment")) return true;
		} catch {
			continue;
		}
	}
	return false;
}

/** Native HTTP follows redirects inside one direct Rust agent; only use it when
 * every redirect hop is guaranteed to be direct without per-hop proxy selection. */
function canUseDirectNativeHttp(targetUrl: string, explicitProxy: string | undefined): boolean {
	try {
		const parsed = new URL(targetUrl);
		if (parsed.protocol !== "http:" && parsed.protocol !== "https:") return false;
	} catch {
		return false;
	}
	try {
		if (explicitProxy !== undefined) return normalizeProxyUrl(explicitProxy, "proxy") === null;
		if (hasScopedProxyDecision()) return getActiveProxy() === null;
		if (loadConfiguredProxy() !== null) return false;
	} catch {
		return false;
	}
	return !hasAnyEnvProxy();
}

function safeNativePdfMaxBytes(): number {
	try {
		const cfg = loadPDFConfig();
		return cfg.enabled ? cfg.maxSizeMB * 1024 * 1024 : 0;
	} catch {
		return 0;
	}
}

const fetchLimit = pLimit(CONCURRENT_LIMIT);

type HttpFailure = "pdf-size-limit" | "host-rejected";
type HttpExtractedContent = ExtractedContent & { declaredLinks?: DeclaredWebLink[]; failure?: HttpFailure };

class PDFSizeLimitError extends Error {
	readonly limitMB: number;
	constructor(limitMB: number) {
		super(`PDF exceeds configured pdf.maxSizeMB limit (${limitMB} MB)`);
		this.name = "PDFSizeLimitError";
		this.limitMB = limitMB;
	}
}

/** Resolve the direct HTTP/Jina fetch budget, with a per-call override taking precedence. */
export function resolveFetchTimeoutMs(options?: Pick<ExtractOptions, "timeoutMs">): number {
	return options?.timeoutMs ?? loadFetchTimeoutMs();
}

const JINA_READER_BASE = "https://r.jina.ai/";

async function extractWithJinaReader(
	url: string,
	timeoutMs: number,
	signal?: AbortSignal,
	lookup?: Lookup,
): Promise<ExtractedContent | null> {
	const jinaUrl = JINA_READER_BASE + url;

	const activityId = activityMonitor.logStart({ type: "api", query: `jina: ${url}` });

	try {
		const ssrf = loadSsrfConfig();
		const domainPolicy = loadFetchContentDomainPolicy();
		await validateRemoteUrl(url, {
			allowRanges: ssrf.allowRanges,
			trustEnvProxy: ssrf.trustEnvProxy,
			domainPolicy,
			...(lookup ? { lookup } : {}),
		});
		const res = await fetch(jinaUrl, {
			headers: {
				"Accept": "text/markdown",
				"X-No-Cache": "true",
			},
			signal: AbortSignal.any([
				AbortSignal.timeout(timeoutMs),
				...(signal ? [signal] : []),
			]),
		});

		if (!res.ok) {
			activityMonitor.logComplete(activityId, res.status);
			return null;
		}

		const content = await res.text();
		activityMonitor.logComplete(activityId, res.status);

		const contentStart = content.indexOf("Markdown Content:");
		if (contentStart < 0) {
			return null;
		}

		const markdownPart = content.slice(contentStart + 17).trim(); // 17 = "Markdown Content:".length

		if (markdownPart.length < 100 ||
			markdownPart.startsWith("Loading...") ||
			markdownPart.startsWith("Please enable JavaScript")) {
			return null;
		}

		const title = extractHeadingTitle(markdownPart) ?? (new URL(url).pathname.split("/").pop() || url);
		return { url, title, content: markdownPart, error: null };
	} catch (err) {
		const message = err instanceof Error ? err.message : String(err);
		if (message.toLowerCase().includes("abort")) {
			activityMonitor.logComplete(activityId, 0);
		} else {
			activityMonitor.logError(activityId, message);
		}
		return null;
	}
}

type LocalVideoInfoResult =
	| { status: "video"; info: NonNullable<ReturnType<typeof isVideoFile>> }
	| { status: "not-video" }
	| { status: "invalid"; error: string };

function safeVideoInfo(url: string): LocalVideoInfoResult {
	try {
		const info = isVideoFile(url);
		return info ? { status: "video", info } : { status: "not-video" };
	} catch (err) {
		return { status: "invalid", error: errorMessage(err) };
	}
}

export async function extractContent(
	url: string,
	signal?: AbortSignal,
	options?: ExtractOptions,
): Promise<ExtractedContent> {
	if (signal?.aborted) {
		return { url, title: "", content: "", error: "Aborted" };
	}

	let remoteUrl: URL | null = null;
	try {
		const parsed = new URL(url);
		if (parsed.protocol === "http:" || parsed.protocol === "https:") remoteUrl = parsed;
	} catch {
	}
	if (options?.textOnly) {
		if (!remoteUrl) return { url, title: "", content: "", error: options.textOnly.localFile };
		const wantsMediaAnalysis = options.frames || options.timestamp || (options.mode !== "raw" && isYouTubeURL(url).isYouTube);
		if (wantsMediaAnalysis) {
			return { url, title: "", content: "", error: options.textOnly.video };
		}
	}
	if (remoteUrl) {
		try {
			const ssrf = loadSsrfConfig();
			const domainPolicy = loadFetchContentDomainPolicy();
			await validateRemoteUrl(remoteUrl, {
				allowRanges: ssrf.allowRanges,
				trustEnvProxy: ssrf.trustEnvProxy,
				domainPolicy,
				proxy: options?.proxy,
				...(options?.lookup ? { lookup: options.lookup } : {}),
			});
		} catch (err) {
			return { url, title: "", content: "", error: errorMessage(err) };
		}
	}

	if (options?.authFetchProfile || options?.mode === "raw") {
		try {
			const { failure: _failure, declaredLinks: _links, ...result } = await extractViaHttp(url, resolveFetchTimeoutMs(options), signal, options);
			return result;
		} catch (err) {
			return { url, title: "", content: "", error: errorMessage(err) };
		}
	}

	if (options?.frames || options?.timestamp) {
		const disabled = imageGateError();
		if (disabled) return { url, title: "", content: "", error: disabled };
	}

	if (options?.frames || options?.timestamp) {
		return extractMediaFrames(url, options, signal);
	}

	const localVideo = safeVideoInfo(url);
	if (localVideo.status === "invalid") {
		return { url, title: "", content: "", error: localVideo.error };
	}
	if (localVideo.status === "video") {
		try {
			const result = await extractVideo(localVideo.info, signal, options);
			if (signal?.aborted) return abortedResult(url);
			return result ?? {
				url, title: "", content: "",
				error: "Video analysis requires Gemini access. Either:\n" +
					"  1. Sign into gemini.google.com in Chrome (free, uses cookies)\n" +
					`  2. Set geminiApiKey in ${webCredentialsPath()} or GEMINI_API_KEY`,
			};
		} catch (err) {
			if (isAbortError(err)) return abortedResult(url);
			return { url, title: "", content: "", error: errorMessage(err) };
		}
	}

	try {
		if (!remoteUrl) new URL(url);
	} catch (err) {
		return { url, title: "", content: "", error: errorMessage(err) };
	}

	try {
		const ghIssuePrResult = await extractGitHubIssuePr(url, signal, options);
		if (ghIssuePrResult) return ghIssuePrResult;
		if (signal?.aborted) return abortedResult(url);
	} catch (err) {
		const message = errorMessage(err);
		if (isAbortError(err)) return abortedResult(url);
		if (isConfigParseError(err)) {
			return { url, title: "", content: "", error: message };
		}
	}

	try {
		const ghResult = await extractGitHub(url, signal, options?.forceClone);
		if (ghResult) return ghResult;
		if (signal?.aborted) return abortedResult(url);
	} catch (err) {
		const message = errorMessage(err);
		if (isAbortError(err)) return abortedResult(url);
		if (isConfigParseError(err)) {
			return { url, title: "", content: "", error: message };
		}
	}

	const ytInfo = isYouTubeURL(url);
	let youtubeEnabled = false;
	try {
		youtubeEnabled = isYouTubeEnabled();
	} catch (err) {
		return { url, title: "", content: "", error: errorMessage(err) };
	}
	if (ytInfo.isYouTube && youtubeEnabled) {
		try {
			const ytResult = await extractYouTube(url, signal, options?.prompt, options?.model);
			if (ytResult) return ytResult;
			if (signal?.aborted) return abortedResult(url);
		} catch (err) {
			const message = errorMessage(err);
			if (isAbortError(err)) return abortedResult(url);
			return { url, title: "", content: "", error: message };
		}
		return {
			url,
			title: "",
			content: "",
			error: "Could not extract YouTube video content. Sign into Google in a supported Chromium browser for automatic access, or set GEMINI_API_KEY.",
		};
	}

	if (signal?.aborted) return abortedResult(url);

	let fetchTimeoutMs: number;
	try {
		fetchTimeoutMs = resolveFetchTimeoutMs(options);
	} catch (err) {
		return { url, title: "", content: "", error: errorMessage(err) };
	}

	let fetchRouting: FetchRouting;
	try {
		fetchRouting = loadFetchRouting();
	} catch (err) {
		return { url, title: "", content: "", error: errorMessage(err) };
	}
	const providerOrder = remoteUrl && !fetchRouting.allowRemoteHostedProviders
		? fetchRouting.providers.filter(provider => !REMOTE_HOSTED_FETCH_PROVIDERS.has(provider))
		: fetchRouting.providers;
	if (providerOrder.length === 0) {
		return {
			url,
			title: "",
			content: "",
			error: "Remote hosted fetch providers are disabled unless fetchRouting.allowRemoteHostedProviders is true",
		};
	}

	let httpResult: ExtractedContent | null = null;
	let httpFailure: HttpFailure | undefined;
	let declaredLinks: DeclaredWebLink[] = [];
	const withDeclaredLinks = (result: ExtractedContent): ExtractedContent => ({
		...result,
		content: appendDeclaredWebLinks(result.content, declaredLinks),
	});
	const parseErrorResult = (message: string): ExtractedContent => httpResult
		? { ...httpResult, error: message }
		: { url, title: "", content: "", error: message };
	const runHttpProvider = async (): Promise<ExtractedContent | null> => {
		// The origin safety gate and an explicit HTTP slot share this completed
		// attempt, including its format conversion and declared-link discovery.
		if (!httpResult) {
			const { declaredLinks: discoveredLinks = [], failure, ...result } = await extractViaHttp(url, fetchTimeoutMs, signal, options);
			httpResult = result;
			httpFailure = failure;
			declaredLinks = discoveredLinks;
		}
		if (signal?.aborted) return abortedResult(url);
		if (!httpResult.error) return httpResult;
		// PDF maxSizeMB bounds the direct download. Preserve the existing
		// downstream-provider policy using this fact, independent of its prose.
		if (httpFailure === "pdf-size-limit") return null;
		if (httpFailure === "host-rejected" || isNonRecoverableHttpError(httpResult.error)) {
			return httpResult;
		}
		return null;
	};

	let firecrawlError: string | null = null;
	let crawl4aiError: string | null = null;
	let tinyfishError: string | null = null;
	let search1apiError: string | null = null;
	let queritError: string | null = null;
	let kagiError: string | null = null;
	let ollamaError: string | null = null;
	let parallelError: string | null = null;
	let parallelMcpError: string | null = null;
	let brightdataError: string | null = null;

	if (remoteUrl && providerOrder[0] !== "http") {
		const httpGateResult = await runHttpProvider();
		if (httpGateResult) return httpGateResult;
	}

	for (const provider of providerOrder) {
		if (signal?.aborted) return abortedResult(url);

		if (provider === "http") {
			const result = await runHttpProvider();
			if (result) return result;
			continue;
		}

		if (provider === "firecrawl") {
			try {
				if (isFirecrawlAvailable()) {
					const ssrf = loadSsrfConfig();
					const firecrawlResult = await extractWithFirecrawl(url, signal, {
						timeoutMs: options?.timeoutMs,
						fetch: options?.fetch,
						...(options?.lookup ? { lookup: options.lookup } : {}),
						ssrf,
					});
					if (firecrawlResult) return withDeclaredLinks(firecrawlResult);
				}
			} catch (err) {
				if (isAbortError(err)) return abortedResult(url);
				firecrawlError = errorMessage(err);
				if (isConfigParseError(err)) return parseErrorResult(firecrawlError);
			}
			continue;
		}

		if (provider === "crawl4ai") {
			try {
				if (isCrawl4aiAvailable()) {
					const ssrf = loadSsrfConfig();
					const crawl4aiResult = await extractWithCrawl4ai(url, signal, {
						timeoutMs: options?.timeoutMs,
						fetch: options?.fetch,
						...(options?.lookup ? { lookup: options.lookup } : {}),
						ssrf,
					});
					if (crawl4aiResult) return withDeclaredLinks(crawl4aiResult);
				}
			} catch (err) {
				if (signal?.aborted || isAbortException(err)) return abortedResult(url);
				crawl4aiError = errorMessage(err);
				if (isConfigParseError(err)) return parseErrorResult(crawl4aiError);
			}
			continue;
		}

		if (provider === "jina") {
			const jinaResult = await extractWithJinaReader(url, fetchTimeoutMs, signal, options?.lookup);
			if (jinaResult) return withDeclaredLinks(jinaResult);
			continue;
		}

		if (provider === "tinyfish") {
			try {
				if (isTinyFishAvailable()) {
					const tinyfishResult = await extractWithTinyFish(url, signal, options);
					if (tinyfishResult) return withDeclaredLinks(tinyfishResult);
				}
			} catch (err) {
				if (isAbortError(err)) return abortedResult(url);
				tinyfishError = errorMessage(err);
				if (isConfigParseError(err)) return parseErrorResult(tinyfishError);
			}
			continue;
		}

		if (provider === "search1api") {
			try {
				if (isSearch1APIAvailable()) {
					const search1apiResult = await extractWithSearch1API(url, signal, options);
					if (search1apiResult) return withDeclaredLinks(search1apiResult);
				}
			} catch (err) {
				if (isAbortError(err)) return abortedResult(url);
				search1apiError = errorMessage(err);
				if (isConfigParseError(err)) return parseErrorResult(search1apiError);
			}
			continue;
		}

		if (provider === "querit") {
			try {
				if (isQueritAvailable()) {
					const queritResult = await extractWithQuerit(url, signal, options);
					if (queritResult) return withDeclaredLinks(queritResult);
				}
			} catch (err) {
				if (isAbortError(err)) return abortedResult(url);
				queritError = errorMessage(err);
				if (isConfigParseError(err)) return parseErrorResult(queritError);
			}
			continue;
		}

		if (provider === "kagi") {
			try {
				if (isKagiExtractAvailable()) {
					const ssrf = loadSsrfConfig();
					const kagiResult = await extractWithKagi(url, signal, {
						timeoutMs: options?.timeoutMs,
						fetch: options?.fetch,
						...(options?.lookup ? { lookup: options.lookup } : {}),
						ssrf,
					});
					if (kagiResult) return withDeclaredLinks(kagiResult);
				}
			} catch (err) {
				if (isAbortError(err)) return abortedResult(url);
				kagiError = errorMessage(err);
				if (isConfigParseError(err)) return parseErrorResult(kagiError);
			}
			continue;
		}

		if (provider === "ollama") {
			try {
				if (isOllamaFetchAvailable()) {
					const ssrf = loadSsrfConfig();
					const ollamaResult = await extractWithOllama(url, signal, {
						timeoutMs: options?.timeoutMs,
						fetch: options?.fetch,
						...(options?.lookup ? { lookup: options.lookup } : {}),
						ssrf,
					});
					if (ollamaResult) return withDeclaredLinks(ollamaResult);
				}
			} catch (err) {
				if (isAbortError(err)) return abortedResult(url);
				ollamaError = errorMessage(err);
				if (isConfigParseError(err)) return parseErrorResult(ollamaError);
			}
			continue;
		}

		if (provider === "parallel") {
			try {
				if (isParallelAvailable()) {
					const parallelResult = await extractWithParallel(url, signal, options);
					if (parallelResult) return withDeclaredLinks(parallelResult);
				}
			} catch (err) {
				if (isAbortError(err)) return abortedResult(url);
				parallelError = errorMessage(err);
				if (isConfigParseError(err)) return parseErrorResult(parallelError);
			}
			continue;
		}

		if (provider === "parallel-mcp") {
			try {
				const parallelMcpResult = await extractWithParallelMcp(url, signal, options);
				if (parallelMcpResult) return withDeclaredLinks(parallelMcpResult);
			} catch (err) {
				if (isAbortError(err)) return abortedResult(url);
				parallelMcpError = errorMessage(err);
				if (isConfigParseError(err)) return parseErrorResult(parallelMcpError);
			}
			continue;
		}

		if (provider === "brightdata") {
			try {
				if (isBrightDataUnlockerAvailable()) {
					const ssrf = loadSsrfConfig();
					const brightdataResult = await extractWithBrightDataUnlocker(url, signal, {
						timeoutMs: options?.timeoutMs,
						fetch: options?.fetch,
						...(options?.lookup ? { lookup: options.lookup } : {}),
						ssrf,
					});
					if (brightdataResult) return withDeclaredLinks(brightdataResult);
				}
			} catch (err) {
				if (isAbortError(err)) return abortedResult(url);
				brightdataError = errorMessage(err);
				if (isConfigParseError(err)) return parseErrorResult(brightdataError);
			}
			continue;
		}

		if (provider === "gemini") {
			let geminiResult: ExtractedContent | null = null;
			try {
				geminiResult = await extractWithUrlContext(url, signal)
					?? await extractWithGeminiWeb(url, signal);
			} catch (err) {
				if (isAbortError(err)) return abortedResult(url);
				if (err instanceof CredentialResolutionError || isConfigParseError(err)) {
					return parseErrorResult(errorMessage(err));
				}
			}
			if (geminiResult) return withDeclaredLinks(geminiResult);
		}
	}

	if (signal?.aborted) return abortedResult(url);
	const finalHttpResult = httpResult as ExtractedContent | null;
	if (finalHttpResult && declaredLinks.length > 0) return { ...finalHttpResult, error: null };

	// A definitive 404/410 from the origin means no extraction provider can
	// retrieve the page, so the provider-configuration checklist below would
	// send users down the wrong path. Point at search instead.
	if (finalHttpResult?.status === 404 || finalHttpResult?.status === 410) {
		return { ...finalHttpResult, error: notFoundGuidance(finalHttpResult, options?.toolNames) };
	}

	const searchToolName = options?.toolNames?.webSearch;
	const jinaHint = jinaReaderGuidance(fetchRouting, providerOrder, Boolean(remoteUrl) && !fetchRouting.allowRemoteHostedProviders);
	const guidance = [
		finalHttpResult?.error ?? "No fetch_content provider returned content",
		...(firecrawlError ? [`Firecrawl fallback failed: ${firecrawlError}`] : []),
		...(crawl4aiError ? [`Crawl4AI fallback failed: ${crawl4aiError}`] : []),
		...(tinyfishError ? [`TinyFish fallback failed: ${tinyfishError}`] : []),
		...(search1apiError ? [`Search1API fallback failed: ${search1apiError}`] : []),
		...(queritError ? [`Querit fallback failed: ${queritError}`] : []),
		...(kagiError ? [`Kagi fallback failed: ${kagiError}`] : []),
		...(ollamaError ? [`Ollama fallback failed: ${ollamaError}`] : []),
		...(parallelError ? [`Parallel fallback failed: ${parallelError}`] : []),
		...(parallelMcpError ? [`Parallel MCP fallback failed: ${parallelMcpError}`] : []),
		...(brightdataError ? [`Bright Data fallback failed: ${brightdataError}`] : []),
		"",
		"Fallback options:",
		...(jinaHint ? [jinaHint] : []),
		`  • Set firecrawlBaseUrl in ${WEB_PREFERENCES_PATH} to a self-hosted Firecrawl instance`,
		`  • Set crawl4aiBaseUrl in ${WEB_PREFERENCES_PATH} to a self-hosted Crawl4AI instance`,
		`  • Set tinyfishApiKey in ${webCredentialsPath()} or TINYFISH_API_KEY`,
		`  • Set search1apiApiKey in ${webCredentialsPath()} or SEARCH1API_KEY`,
		`  • Set queritApiKey in ${webCredentialsPath()} or QUERIT_API_KEY`,
		`  • Set kagiApiKey in ${webCredentialsPath()} or KAGI_API_KEY`,
		`  • Set ollamaApiKey in ${webCredentialsPath()} or OLLAMA_API_KEY`,
		`  • Set parallelApiKey in ${webCredentialsPath()} or PARALLEL_API_KEY`,
		`  • Set brightdataApiKey in ${webCredentialsPath()} and ` +
			`webAccess.brightdataUnlockerZone in ${WEB_PREFERENCES_PATH}, or BRIGHTDATA_API_KEY and BRIGHTDATA_UNLOCKER_ZONE`,
		`  • Set geminiApiKey in ${webCredentialsPath()} or GEMINI_API_KEY`,
		"  • Sign into gemini.google.com in Chrome",
		...(searchToolName ? [`  • Use ${searchToolName} to find content about this topic`] : []),
	].join("\n");
	return { ...(finalHttpResult ?? { url, title: "", content: "", error: null }), error: guidance };
}

// Cloudflare interstitials served with HTTP 200. The header is authoritative for
// any text response; the body check is HTML-only and needs both challenge-platform
// markers so a generic "Just a moment..." page never matches.
function isCloudflareChallenge(response: Response, text: string, isHTML: boolean): boolean {
	if (response.status !== 200) return false;
	if (response.headers.get("cf-mitigated") === "challenge") return true;
	return isHTML &&
		/<title>\s*Just a moment\.\.\.\s*<\/title>/i.test(text) &&
		text.includes("window._cf_chl_opt") &&
		text.includes("/cdn-cgi/challenge-platform/");
}

function isLikelyJSRendered(html: string): boolean {
	const bodyMatch = html.match(/<body[^>]*>([\s\S]*?)<\/body>/i);
	if (!bodyMatch) return false;

	const bodyHtml = bodyMatch[1];

	const textContent = bodyHtml
		.replace(/<script[\s\S]*?<\/script>/gi, "")
		.replace(/<style[\s\S]*?<\/style>/gi, "")
		.replace(/<[^>]+>/g, "")
		.replace(/\s+/g, " ")
		.trim();

	const scriptCount = (html.match(/<script/gi) || []).length;

	return textContent.length < 500 && scriptCount > 3;
}

export async function readPDFResponseBuffer(response: Response, maxSizeMB: number): Promise<ArrayBuffer> {
	const maxBytes = maxSizeMB * 1024 * 1024;
	return readResponseBufferWithLimit(response, maxBytes, () => new PDFSizeLimitError(maxSizeMB));
}

async function readTextResponseWithLimit(response: Response, maxBytes: number): Promise<string> {
	const buffer = await readResponseBufferWithLimit(response, maxBytes, () => responseSizeLimitError(maxBytes));
	const charset = response.headers.get("content-type")?.match(/charset\s*=\s*["']?([^;"'\s]+)/i)?.[1];
	try {
		return new TextDecoder(charset || "utf-8").decode(buffer);
	} catch {
		return new TextDecoder("utf-8").decode(buffer);
	}
}

function isTextContentType(contentType: string): boolean {
	const mimeType = contentType.split(";", 1)[0]?.trim().toLowerCase() ?? "";
	return mimeType.startsWith("text/") ||
		mimeType === "application/json" ||
		mimeType === "application/ld+json" ||
		mimeType === "application/xml" ||
		mimeType === "application/xhtml+xml" ||
		mimeType === "application/javascript" ||
		mimeType === "application/x-javascript" ||
		mimeType.endsWith("+json") ||
		mimeType.endsWith("+xml");
}

async function readResponseBufferWithLimit(
	response: Response,
	maxBytes: number,
	buildError: () => Error,
): Promise<ArrayBuffer> {
	const reader = response.body?.getReader();
	if (!reader) {
		const buffer = await response.arrayBuffer();
		if (buffer.byteLength > maxBytes) throw buildError();
		return buffer;
	}

	const chunks: Uint8Array[] = [];
	let totalBytes = 0;
	try {
		while (true) {
			const { done, value } = await reader.read();
			if (done) break;
			if (!value) continue;
			totalBytes += value.byteLength;
			if (totalBytes > maxBytes) {
				await reader.cancel();
				throw buildError();
			}
			chunks.push(value);
		}
	} finally {
		reader.releaseLock();
	}

	const combined = new Uint8Array(totalBytes);
	let offset = 0;
	for (const chunk of chunks) {
		combined.set(chunk, offset);
		offset += chunk.byteLength;
	}
	return combined.buffer;
}

function responseSizeLimitError(maxBytes: number): Error {
	return new Error(`Response too large (${Math.round(maxBytes / 1024 / 1024)}MB)`);
}

const BROWSER_ACCEPT = "text/html,application/xhtml+xml,application/xml;q=0.9,image/avif,image/webp,image/apng,*/*;q=0.8";
// Servers that support markdown content negotiation (Cloudflare Markdown for
// Agents, Mintlify, Vercel) return markdown directly; others see the same
// relative preferences as BROWSER_ACCEPT. Raw mode keeps BROWSER_ACCEPT so it
// returns the server's normal representation.
const MARKDOWN_FIRST_ACCEPT = "text/markdown,text/html;q=0.9,application/xhtml+xml;q=0.9,application/xml;q=0.8,image/avif;q=0.9,image/webp;q=0.9,image/apng;q=0.9,*/*;q=0.7";

async function extractHtmlWithoutNativeWorker(
	html: string,
	responseUrl: string,
	linkHeader: string | null,
): Promise<{ title: string; content: string; useful: boolean; declaredLinks: DeclaredWebLink[] } | null> {
	try {
		const [{ parseHTML }, { Readability }, { default: TurndownService }] = await Promise.all([
			import("linkedom"),
			import("@mozilla/readability"),
			import("turndown"),
		]);
		const { document } = parseHTML(html);
		const declaredLinks = discoverDeclaredWebLinks(document as unknown as Document, linkHeader, responseUrl);
		const title = document.title?.trim() || "";
		const article = new Readability(document as unknown as Document).parse();
		const turndown = new TurndownService({ headingStyle: "atx", codeBlockStyle: "fenced" });
		const bodyHtml = article?.content || document.querySelector("article, main")?.innerHTML || document.body?.innerHTML || "";
		const content = bodyHtml ? turndown.turndown(bodyHtml).trim() : "";
		return {
			title: article?.title?.trim() || title,
			content,
			useful: content.length >= MIN_USEFUL_CONTENT,
			declaredLinks,
		};
	} catch {
		return null;
	}
}

async function extractViaHttp(
	url: string,
	timeoutMs: number,
	signal?: AbortSignal,
	options?: ExtractOptions,
	preferMarkdown = options?.mode !== "raw",
): Promise<HttpExtractedContent> {
	const activityId = activityMonitor.logStart({ type: "fetch", url });

	const controller = new AbortController();
	const startedAt = Date.now();
	const timeoutId = setTimeout(() => controller.abort(), timeoutMs);

	const onAbort = () => controller.abort();
	signal?.addEventListener("abort", onAbort);

	try {
		const ssrf = loadSsrfConfig();
		const domainPolicy = loadFetchContentDomainPolicy();
		const authProfile = options?.authFetchProfile;
		const requestHeaders: Record<string, string> = {
			"User-Agent": "OpenAI File Downloader, XaiImageApiFetch/1.0",
			"Accept": preferMarkdown ? MARKDOWN_FIRST_ACCEPT : BROWSER_ACCEPT,
			"Accept-Language": "en-US,en;q=0.9",
			"Cache-Control": "no-cache",
			"Sec-Fetch-Dest": "document",
			"Sec-Fetch-Mode": "navigate",
			"Sec-Fetch-Site": "none",
			"Sec-Fetch-User": "?1",
			"Upgrade-Insecure-Requests": "1",
		};
		const hasDomainPolicy = domainPolicy.allow.length > 0 || domainPolicy.deny.length > 0;
		const useNativeHttp = !authProfile
			&& !options?.fetch
			&& !options?.lookup
			&& !hasDomainPolicy
			&& options?.mode !== "raw"
			&& !isPDF(url)
			&& isUnpatchedGlobalFetch()
			&& isNativeWebWorkerAvailable()
			&& canUseDirectNativeHttp(url, options?.proxy);
		if (useNativeHttp) {
			const hostImageRejection = options?.textOnly?.image;
			const imageRejection = hostImageRejection ?? imageGateError();
			const nativeFetch = await fetchAndExtractWithNativeWorker(
				{
					url,
					headers: requestHeaders,
					timeoutMs: Math.max(100, timeoutMs - (Date.now() - startedAt)),
					maxBytes: 5 * 1024 * 1024,
					allowRanges: ssrf.allowRanges,
					proxyUrl: null,
					extractHtml: true,
					extractPdf: false,
					pdfMaxBytes: safeNativePdfMaxBytes(),
					imageMaxBytes: imageRejection ? 0 : 5 * 1024 * 1024,
				},
				{ signal: controller.signal },
			);
			try {
				controller.signal.throwIfAborted();
				if (nativeFetch) {
					if (nativeFetch.status < 200 || nativeFetch.status >= 300) {
						activityMonitor.logComplete(activityId, nativeFetch.status);
						return {
							url,
							title: "",
							content: "",
							error: `HTTP ${nativeFetch.status}: ${nativeFetch.statusText}`,
							status: nativeFetch.status,
						};
					}
					if (nativeFetch.kind === "pdf") {
						const pdfConfig = loadPDFConfig();
						if (!pdfConfig.enabled) {
							activityMonitor.logComplete(activityId, nativeFetch.status);
							return {
								url,
								title: "",
								content: "",
								error: "PDF extraction is disabled by pdf.enabled",
								mimeType: nativeFetch.mimeType,
								status: nativeFetch.status,
							};
						}
						if (nativeFetch.failure === "pdf-size-limit") {
							activityMonitor.logComplete(activityId, nativeFetch.status);
							return {
								url,
								title: "",
								content: "",
								error: new PDFSizeLimitError(pdfConfig.maxSizeMB).message,
								failure: "pdf-size-limit",
							};
						}
						if (nativeFetch.bodyPath) {
							try {
								const fileBytes = await readFile(nativeFetch.bodyPath);
								if (signal?.aborted) return abortedResult(url);
								const buffer = fileBytes.buffer.slice(
									fileBytes.byteOffset,
									fileBytes.byteOffset + fileBytes.byteLength,
								);
								const result = await extractPDFToMarkdown(buffer, url, { signal });
								activityMonitor.logComplete(activityId, nativeFetch.status);
								return {
									url,
									title: result.title,
									content: options?.mode === "answer"
										? result.content
										: `PDF extracted and saved to: ${result.outputPath}\n\nPages: ${result.pages}\nCharacters: ${result.chars}`,
									error: null,
								};
							} catch (err) {
								const message = err instanceof Error ? err.message : String(err);
								activityMonitor.logError(activityId, message);
								if (err instanceof CredentialResolutionError || isConfigParseError(err)) {
									return { url, title: "", content: "", error: message };
								}
								return { url, title: "", content: "", error: `PDF extraction failed: ${message}` };
							}
						}
					}
					if (nativeFetch.kind === "image") {
						if (imageRejection) {
							activityMonitor.logComplete(activityId, nativeFetch.status);
							return {
								url,
								title: "",
								content: "",
								error: imageRejection,
								mimeType: nativeFetch.mimeType,
								status: nativeFetch.status,
								failure: hostImageRejection ? "host-rejected" : undefined,
							};
						}
						if (nativeFetch.bodyPath) {
							try {
								const fileBytes = await readFile(nativeFetch.bodyPath);
								const { resizeImage } = await import("@earendil-works/pi-coding-agent");
								const resized = await resizeImage(
									new Uint8Array(fileBytes.buffer, fileBytes.byteOffset, fileBytes.byteLength),
									nativeFetch.mimeType,
									{ maxWidth: 2000, maxHeight: 2000 },
								);
								activityMonitor.logComplete(activityId, nativeFetch.status);
								if (!resized) {
									return {
										url,
										title: "",
										content: "",
										error: `Could not decode image: ${nativeFetch.mimeType}`,
										mimeType: nativeFetch.mimeType,
										status: nativeFetch.status,
									};
								}
								const title = new URL(nativeFetch.finalUrl || url).pathname.split("/").pop() || url;
								return {
									url,
									title,
									content: `Image fetched (${resized.width}×${resized.height}, ${resized.mimeType})`,
									error: null,
									thumbnail: { data: resized.data, mimeType: resized.mimeType },
									mimeType: resized.mimeType,
									status: nativeFetch.status,
								};
							} catch (err) {
								const message = errorMessage(err);
								activityMonitor.logError(activityId, message);
								return { url, title: "", content: "", error: message, mimeType: nativeFetch.mimeType, status: nativeFetch.status };
							}
						}
					}
					if (nativeFetch.kind === "error") {
						activityMonitor.logComplete(activityId, nativeFetch.status);
						return {
							url,
							title: "",
							content: "",
							error: nativeFetch.error ?? "Native HTTP fetch failed",
						};
					}
					if (nativeFetch.kind === "unsupported") {
						activityMonitor.logComplete(activityId, nativeFetch.status);
						return {
							url,
							title: "",
							content: "",
							error: `Unsupported content type: ${nativeFetch.mimeType || nativeFetch.contentType}`,
						};
					}
					if (nativeFetch.isCloudflare) {
						activityMonitor.logComplete(activityId, nativeFetch.status);
						return {
							url,
							title: "",
							content: "",
							error: `HTTP ${nativeFetch.status}: Blocked by Cloudflare challenge page`,
							status: nativeFetch.status,
						};
					}
					if (nativeFetch.kind === "html") {
						const declaredLinks = nativeFetch.declaredLinks ?? [];
						const extractedContent = nativeFetch.content ?? "";
						const extractedTitle = nativeFetch.title ?? "";
						if (nativeFetch.useful && extractedContent.length >= MIN_USEFUL_CONTENT) {
							activityMonitor.logComplete(activityId, nativeFetch.status);
							return {
								url,
								title: extractedTitle,
								content: appendDeclaredWebLinks(extractedContent, declaredLinks),
								error: null,
								declaredLinks,
							};
						}
						if (nativeFetch.rscHtml) {
							const rscResult = extractRSCContent(nativeFetch.rscHtml);
							if (rscResult && rscResult.content.length >= MIN_USEFUL_CONTENT) {
								activityMonitor.logComplete(activityId, nativeFetch.status);
								return {
									url,
									title: rscResult.title || extractedTitle,
									content: appendDeclaredWebLinks(rscResult.content, declaredLinks),
									error: null,
									declaredLinks,
								};
							}
						}
						activityMonitor.logComplete(activityId, nativeFetch.status);
						return {
							url,
							title: extractedTitle,
							content: appendDeclaredWebLinks("", declaredLinks),
							error: nativeFetch.isJsRendered
								? "Page appears to be JavaScript-rendered (content loads dynamically)"
								: extractedContent
									? "Extracted content appears incomplete"
									: "Could not extract readable content from HTML structure",
							declaredLinks,
						};
					}
					if (nativeFetch.kind === "text" && nativeFetch.bodyText !== undefined) {
						activityMonitor.logComplete(activityId, nativeFetch.status);
						const text = nativeFetch.bodyText;
						const title = extractTextTitle(text, url);
						if (nativeFetch.mimeType !== "text/markdown" && nativeFetch.mimeType !== "text/x-markdown") {
							return { url, title, content: text, error: null };
						}
						const declaredLinks = discoverDeclaredWebLinks(
							null,
							nativeFetch.linkHeader ?? null,
							nativeFetch.finalUrl || url,
						);
						const markdown = {
							url,
							title,
							content: appendDeclaredWebLinks(text, declaredLinks),
							error: null,
							declaredLinks,
						};
						if (!preferMarkdown || text.trim().length >= MIN_USEFUL_CONTENT) return markdown;
						const normal = await extractViaHttp(
							url,
							Math.max(1, timeoutMs - (Date.now() - startedAt)),
							signal,
							options,
							false,
						);
						if (signal?.aborted || isNonRecoverableHttpError(normal.error)
							|| normal.status === 404 || normal.status === 410 || isAbortError(normal.error)) {
							return normal;
						}
						const normalHasBody = normal.content.trim()
							!== appendDeclaredWebLinks("", normal.declaredLinks ?? []).trim();
						if (normalHasBody || !markdown.content.trim()) return normal;
						return {
							...normal,
							...markdown,
							error: "Extracted content appears incomplete"
								+ (normal.error ? `\nBrowser retry failed: ${normal.error}` : ""),
						};
					}
				}
			} finally {
				if (nativeFetch?.bodyPath) {
					await unlink(nativeFetch.bodyPath).catch(() => {});
				}
			}
		}

		const requestInit: ProxiedRequestInit = {
			signal: controller.signal,
			__proxy: options?.proxy,
			headers: requestHeaders,
		};
		const response = authProfile
			? await fetchAuthenticatedRemoteUrl(url, requestInit, { ssrf, domainPolicy, proxy: options?.proxy, fetch: options?.fetch, ...(options?.lookup ? { lookup: options.lookup } : {}) }, authProfile)
			: await fetchRemoteUrl(
				url,
				requestInit,
				{
					allowRanges: ssrf.allowRanges,
					trustEnvProxy: ssrf.trustEnvProxy,
					domainPolicy,
					proxy: options?.proxy,
					fetch: options?.fetch,
					...(options?.lookup ? { lookup: options.lookup } : {}),
				},
			);

		if (!response.ok && options?.mode !== "raw") {
			activityMonitor.logComplete(activityId, response.status);
			return {
				url,
				title: "",
				content: "",
				error: `HTTP ${response.status}: ${response.statusText}`,
				status: response.status,
			};
		}

		const contentLengthHeader = response.headers.get("content-length");
		const contentType = response.headers.get("content-type") || "";
		const mimeType = contentType.split(";", 1)[0]?.trim().toLowerCase() ?? "";
		const isPDFContent = isPDF(url, contentType);
		const pdfConfig = isPDFContent ? loadPDFConfig() : null;
		if (isPDFContent && pdfConfig && !pdfConfig.enabled) {
			activityMonitor.logComplete(activityId, response.status);
			return { url, title: "", content: "", error: "PDF extraction is disabled by pdf.enabled", mimeType, status: response.status };
		}
		const maxResponseSize = (pdfConfig?.maxSizeMB ?? 5) * 1024 * 1024;
		if (contentLengthHeader) {
			const contentLength = Number.parseInt(contentLengthHeader, 10);
			if (Number.isFinite(contentLength) && contentLength > maxResponseSize) {
				activityMonitor.logComplete(activityId, response.status);
				return {
					url,
					title: "",
					content: "",
					error: pdfConfig
						? new PDFSizeLimitError(pdfConfig.maxSizeMB).message
						: `Response too large (${Math.round(contentLength / 1024 / 1024)}MB)`,
					failure: pdfConfig ? "pdf-size-limit" : undefined,
				};
			}
		}

		if (options?.mode === "raw") {
			if (!isTextContentType(contentType)) {
				activityMonitor.logComplete(activityId, response.status);
				return { url, title: "", content: "", error: `Unsupported content type in raw mode: ${mimeType || "missing"}`, mimeType, status: response.status };
			}
			const text = await readTextResponseWithLimit(response, maxResponseSize);
			activityMonitor.logComplete(activityId, response.status);
			return { url, title: extractTextTitle(text, url), content: text, error: null, mimeType, status: response.status };
		}

		if (SUPPORTED_IMAGE_TYPES.has(mimeType)) {
			const hostRejection = options?.textOnly?.image;
			const rejection = hostRejection ?? imageGateError();
			if (rejection) {
				activityMonitor.logComplete(activityId, response.status);
				return {
					url, title: "", content: "", error: rejection, mimeType, status: response.status,
					failure: hostRejection ? "host-rejected" : undefined,
				};
			}
			try {
				const buffer = await readResponseBufferWithLimit(response, maxResponseSize, () => responseSizeLimitError(maxResponseSize));
				const { resizeImage } = await import("@earendil-works/pi-coding-agent");
				const resized = await resizeImage(new Uint8Array(buffer), mimeType, { maxWidth: 2000, maxHeight: 2000 });
				activityMonitor.logComplete(activityId, response.status);
				if (!resized) return { url, title: "", content: "", error: `Could not decode image: ${mimeType}`, mimeType, status: response.status };
				const title = new URL(response.url || url).pathname.split("/").pop() || url;
				return {
					url,
					title,
					content: `Image fetched (${resized.width}×${resized.height}, ${resized.mimeType})`,
					error: null,
					thumbnail: { data: resized.data, mimeType: resized.mimeType },
					mimeType: resized.mimeType,
					status: response.status,
				};
			} catch (err) {
				const message = errorMessage(err);
				activityMonitor.logError(activityId, message);
				return { url, title: "", content: "", error: message, mimeType, status: response.status };
			}
		}

		if (isPDFContent && pdfConfig) {
			try {
				const buffer = await readPDFResponseBuffer(response, pdfConfig.maxSizeMB);
				if (signal?.aborted) return abortedResult(url);
				const result = await extractPDFToMarkdown(buffer, url, { signal });
				activityMonitor.logComplete(activityId, response.status);
				return {
					url,
					title: result.title,
					content: options?.mode === "answer"
						? result.content
						: `PDF extracted and saved to: ${result.outputPath}\n\nPages: ${result.pages}\nCharacters: ${result.chars}`,
					error: null,
				};
			} catch (err) {
				const message = err instanceof Error ? err.message : String(err);
				activityMonitor.logError(activityId, message);
				if (err instanceof PDFSizeLimitError) {
					return { url, title: "", content: "", error: message, failure: "pdf-size-limit" };
				}
				if (err instanceof CredentialResolutionError || isConfigParseError(err)) {
					return { url, title: "", content: "", error: message };
				}
				return { url, title: "", content: "", error: `PDF extraction failed: ${message}` };
			}
		}

		if (contentType.includes("application/octet-stream") ||
			contentType.includes("image/") ||
			contentType.includes("audio/") ||
			contentType.includes("video/") ||
			contentType.includes("application/zip")) {
			activityMonitor.logComplete(activityId, response.status);
			return {
				url,
				title: "",
				content: "",
				error: `Unsupported content type: ${contentType.split(";")[0]}`,
			};
		}

		const text = await readTextResponseWithLimit(response, maxResponseSize);
		const isHTML = contentType.includes("text/html") || contentType.includes("application/xhtml+xml");

		if (isCloudflareChallenge(response, text, isHTML)) {
			activityMonitor.logComplete(activityId, response.status);
			return { url, title: "", content: "", error: `HTTP ${response.status}: Blocked by Cloudflare challenge page`, status: response.status };
		}

		if (!isHTML) {
			activityMonitor.logComplete(activityId, response.status);
			const title = extractTextTitle(text, url);
			if (mimeType !== "text/markdown" && mimeType !== "text/x-markdown") return { url, title, content: text, error: null };
			const declaredLinks = discoverDeclaredWebLinks(null, response.headers.get("link"), response.url || url);
			const markdown = { url, title, content: appendDeclaredWebLinks(text, declaredLinks), error: null, declaredLinks };
			if (!preferMarkdown || text.trim().length >= MIN_USEFUL_CONTENT) return markdown;
			// Short negotiated markdown is re-requested with the browser Accept header.
			// That response stays authoritative for policy/config rejection, not-found
			// status, cancellation, and any content it has. This markdown only fills a
			// recoverable empty response, marked incomplete with its status and error.
			const normal = await extractViaHttp(url, Math.max(1, timeoutMs - (Date.now() - startedAt)), signal, options, false);
			if (signal?.aborted || isNonRecoverableHttpError(normal.error) ||
				normal.status === 404 || normal.status === 410 || isAbortError(normal.error)) return normal;
			const normalHasBody = normal.content.trim() !== appendDeclaredWebLinks("", normal.declaredLinks ?? []).trim();
			if (normalHasBody || !markdown.content.trim()) return normal;
			return {
				...normal,
				...markdown,
				error: "Extracted content appears incomplete" + (normal.error ? `\nBrowser retry failed: ${normal.error}` : ""),
			};
		}

		const responseUrl = response.url || url;
		const linkHeader = response.headers.get("link");
		const nativeResult =
			(await extractHtmlWithNativeWorker(text, responseUrl, {
				linkHeader,
				signal: controller.signal,
			})) ?? (await extractHtmlWithoutNativeWorker(text, responseUrl, linkHeader));
		controller.signal.throwIfAborted();
		if (!nativeResult) {
			activityMonitor.logComplete(activityId, response.status);
			return {
				url,
				title: "",
				content: "",
				error: "Native web worker (metis_web_worker) is unavailable for HTML extraction",
			};
		}
		const declaredLinks = nativeResult.declaredLinks;
		if (nativeResult.useful && nativeResult.content.length >= MIN_USEFUL_CONTENT) {
			activityMonitor.logComplete(activityId, response.status);
			return {
				url,
				title: nativeResult.title,
				content: appendDeclaredWebLinks(nativeResult.content, declaredLinks),
				error: null,
				declaredLinks,
			};
		}
		const rscResult = extractRSCContent(text);
		if (rscResult && rscResult.content.length >= MIN_USEFUL_CONTENT) {
			activityMonitor.logComplete(activityId, response.status);
			return {
				url,
				title: rscResult.title || nativeResult.title,
				content: appendDeclaredWebLinks(rscResult.content, declaredLinks),
				error: null,
				declaredLinks,
			};
		}
		activityMonitor.logComplete(activityId, response.status);
		return {
			url,
			title: nativeResult.title,
			content: appendDeclaredWebLinks("", declaredLinks),
			error: isLikelyJSRendered(text)
				? "Page appears to be JavaScript-rendered (content loads dynamically)"
				: nativeResult.content
					? "Extracted content appears incomplete"
					: "Could not extract readable content from HTML structure",
			declaredLinks,
		};

	} catch (err) {
		const message = err instanceof Error ? err.message : String(err);
		if (message.toLowerCase().includes("abort")) {
			activityMonitor.logComplete(activityId, 0);
		} else {
			activityMonitor.logError(activityId, message);
		}
		return { url, title: "", content: "", error: message };
	} finally {
		clearTimeout(timeoutId);
		signal?.removeEventListener("abort", onAbort);
		// Imports and CPU-bound processing need not observe the fetch signal, and
		// can finish before an expired timer gets a turn. Guard every exit, with
		// caller cancellation taking precedence over the internal deadline.
		if (signal?.aborted) return abortedResult(url);
		if (controller.signal.aborted || Date.now() - startedAt >= timeoutMs) {
			return { url, title: "", content: "", error: "The operation was aborted." };
		}
	}
}

function extractTextTitle(text: string, url: string): string {
	return extractHeadingTitle(text) ?? (new URL(url).pathname.split("/").pop() || url);
}

export async function fetchAllContent(
	urls: string[],
	signal?: AbortSignal,
	options?: ExtractOptions,
): Promise<ExtractedContent[]> {
	const results = await Promise.all(urls.map((url) => fetchLimit(() => extractContent(url, signal, options))));
	if (options?.mode === "raw") return results;
	// Inline data: URIs in extracted markdown would otherwise flow into tool
	// results and the fetch cache as opaque base64; typed thumbnail/frame image
	// blocks are deliberate outputs and are left untouched.
	return results.map((result, index) => {
		if (!result.content) return result;
		const sanitized = sanitizeInlineDataUris(result.content, `urls[${index}].content`);
		return sanitized.omissions.length > 0 ? { ...result, content: sanitized.text } : result;
	});
}
