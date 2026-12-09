import { activityMonitor } from "./activity.ts";
import { loadWebAccessConfig, webCredentialsPath } from "./config.ts";
import { hasCredentialSource, redactCredential, requireProviderCredential, resolveCredential } from "./credential-source.ts";
import { webFetch } from "./proxy-transport.ts";
import { errorMessage, redactSearchFailure } from "./search-error-redaction.ts";
import { SearchHttpError, type SearchOptions } from "./search-types.ts";
import { fetchWithCredentialRedirects } from "./utils.ts";

const RECENCY_DAYS: Record<NonNullable<SearchOptions["recencyFilter"]>, number> = {
	day: 1,
	week: 7,
	month: 30,
	year: 365,
};

export interface ProviderCredentialSpec {
	provider: string;
	configKey: string;
	envVar: string;
	keyInstructions?: string;
	cacheConfig?: boolean;
}

export interface ProviderCredentialHandle<TConfig extends Record<string, unknown> = Record<string, unknown>> {
	loadConfig(): TConfig;
	hasKey(): boolean;
	resolveKey(signal?: AbortSignal): Promise<string | null>;
	requireKey(signal?: AbortSignal): Promise<string>;
}

/** Per-provider config cache + credential lookup/requirement binding. */
export function createProviderCredential<TConfig extends Record<string, unknown> = Record<string, unknown>>(
	spec: ProviderCredentialSpec,
): ProviderCredentialHandle<TConfig> {
	let cachedConfig: TConfig | null = null;
	const configPath = webCredentialsPath();
	const loadConfig = (): TConfig => {
		if (spec.cacheConfig === false) return loadWebAccessConfig() as TConfig;
		return cachedConfig ??= loadWebAccessConfig() as TConfig;
	};
	const credentialOptions = (signal?: AbortSignal) => ({
		provider: spec.provider,
		configuredValue: loadConfig()[spec.configKey],
		environmentValue: process.env[spec.envVar],
		signal,
	});
	const resolveKey = (signal?: AbortSignal) => resolveCredential(credentialOptions(signal));
	return {
		loadConfig,
		hasKey: () => hasCredentialSource(credentialOptions()),
		resolveKey,
		async requireKey(signal?: AbortSignal): Promise<string> {
			return requireProviderCredential(await resolveKey(signal), {
				provider: spec.provider,
				configPath,
				configKey: spec.configKey,
				envVar: spec.envVar,
				keyInstructions: spec.keyInstructions ?? "",
			});
		},
	};
}

export function parseHttpUrl(raw: unknown): URL | null {
	if (typeof raw !== "string" || !raw) return null;
	let parsed: URL;
	try {
		parsed = new URL(raw);
	} catch {
		return null;
	}
	return parsed.protocol === "http:" || parsed.protocol === "https:" ? parsed : null;
}

export function recencyToStartDate(recency: SearchOptions["recencyFilter"]): string | undefined {
	if (!recency) return undefined;
	const days = RECENCY_DAYS[recency];
	return days ? new Date(Date.now() - days * 86_400_000).toISOString().slice(0, 10) : undefined;
}

export interface ProviderJsonRequestSpec<T> {
	query: string;
	url: string;
	init: Omit<RequestInit, "signal">;
	timeoutMs: number;
	signal?: AbortSignal;
	apiKey?: string | null;
	/** Label prefix for HTTP and invalid-JSON diagnostics (e.g. "Serper API", "SerpApi"). */
	errorLabel: string;
	/** When set, wraps provider-side timeouts as an Error with this message instead of rethrowing TimeoutError. */
	timeoutMessage?: string;
	/** When set, strips these headers/query params on cross-origin redirects via fetchWithCredentialRedirects. */
	credentialRedirects?: { headers?: readonly string[]; queryParameters?: readonly string[] };
	/** Custom HTTP error body formatter (defaults to redactCredential(text, apiKey).slice(0, 300)). */
	formatHttpError?: (status: number, rawBody: string, apiKey: string | null | undefined) => string;
	/** Custom invalid-JSON error factory (defaults to `${errorLabel} returned invalid JSON`). */
	invalidJsonError?: (err: unknown) => Error;
	/** Parse/validate the decoded JSON value inside the activity lifecycle. */
	parse: (rawData: unknown) => T;
	/** Log HTTP/parse errors using logError instead of logComplete(status). */
	logErrorsAsActivityError?: boolean;
	/** Also redact thrown parse errors (default false when logErrorsAsActivityError is false). */
	redactParseErrors?: boolean;
	/** Log HTTP errors as logComplete(status) even when catch-all error logging is enabled. */
	logHttpErrorAsComplete?: boolean;
	/** Also treat non-timeout AbortError as caller abort ("Aborted"). */
	treatNonTimeoutAbortAsAborted?: boolean;
}

/** Shared HTTP JSON search transport preserving per-provider timeout, redaction, redirect, and activity semantics. */
export async function fetchProviderJson<T>(spec: ProviderJsonRequestSpec<T>): Promise<T> {
	const activityId = activityMonitor.logStart({ type: "api", query: spec.query });
	const timeoutSignal = AbortSignal.timeout(spec.timeoutMs);
	const requestSignal = spec.signal ? AbortSignal.any([timeoutSignal, spec.signal]) : timeoutSignal;
	const requestInit: RequestInit = { ...spec.init, signal: requestSignal };
	const runFetch = () => spec.credentialRedirects
		? fetchWithCredentialRedirects(
			spec.url,
			requestInit,
			spec.credentialRedirects.headers ?? [],
			spec.credentialRedirects.queryParameters ?? [],
		)
		: webFetch(spec.url, requestInit);

	if (spec.timeoutMessage !== undefined) {
		let response: Response;
		let parsed: T;
		try {
			response = await runFetch();
			if (!response.ok) {
				const rawText = await response.text();
				const detail = spec.formatHttpError
					? spec.formatHttpError(response.status, rawText, spec.apiKey)
					: `${spec.errorLabel} error ${response.status}: ${redactCredential(rawText, spec.apiKey).slice(0, 300)}`;
				throw new SearchHttpError(response.status, detail);
			}
			let rawData: unknown;
			try {
				rawData = await response.json();
			} catch (err) {
				if (spec.signal?.aborted || (err instanceof Error && (err.name === "AbortError" || err.name === "TimeoutError"))) throw err;
				throw spec.invalidJsonError ? spec.invalidJsonError(err) : new Error(`${spec.errorLabel} returned invalid JSON`);
			}
			parsed = spec.parse(rawData);
		} catch (err) {
			if (
				spec.signal?.aborted
				|| (spec.treatNonTimeoutAbortAsAborted && err instanceof Error && err.name === "AbortError" && !timeoutSignal.aborted)
			) {
				activityMonitor.logComplete(activityId, 0);
				throw new Error("Aborted");
			}
			const providerTimeout = timeoutSignal.aborted || (err instanceof Error && err.name === "TimeoutError");
			const message = errorMessage(err);
			let outgoing: unknown;
			if (providerTimeout) {
				outgoing = new Error(spec.timeoutMessage);
			} else if (spec.treatNonTimeoutAbortAsAborted) {
				const safeMessage = redactCredential(message, spec.apiKey);
				outgoing = safeMessage === message && err instanceof Error ? err
					: err instanceof SearchHttpError ? new SearchHttpError(err.status, safeMessage)
					: err instanceof TypeError ? new TypeError(safeMessage) : new Error(safeMessage);
			} else {
				outgoing = redactSearchFailure(err instanceof Error ? err : new Error(message), spec.apiKey).error;
			}
			if (spec.logHttpErrorAsComplete && outgoing instanceof SearchHttpError) {
				activityMonitor.logComplete(activityId, outgoing.status);
			} else {
				activityMonitor.logError(activityId, redactCredential(errorMessage(outgoing), spec.apiKey));
			}
			throw outgoing;
		}
		activityMonitor.logComplete(activityId, response.status);
		return parsed;
	}

	let response: Response;
	try {
		response = await runFetch();
	} catch (err) {
		const failure = redactSearchFailure(err, spec.apiKey);
		if (failure.message.toLowerCase().includes("abort")) activityMonitor.logComplete(activityId, 0);
		else activityMonitor.logError(activityId, failure.message);
		throw failure.error;
	}
	if (!response.ok) {
		activityMonitor.logComplete(activityId, response.status);
		const rawText = await response.text();
		const detail = spec.formatHttpError
			? spec.formatHttpError(response.status, rawText, spec.apiKey)
			: `${spec.errorLabel} error ${response.status}: ${redactCredential(rawText, spec.apiKey).slice(0, 300)}`;
		throw new SearchHttpError(response.status, detail);
	}
	let rawData: unknown;
	try {
		rawData = await response.json();
	} catch (err) {
		activityMonitor.logComplete(activityId, response.status);
		if (err instanceof Error && (err.name === "AbortError" || err.name === "TimeoutError")) throw err;
		throw spec.invalidJsonError ? spec.invalidJsonError(err) : new Error(`${spec.errorLabel} returned invalid JSON`);
	}
	let parsed: T;
	try {
		parsed = spec.parse(rawData);
	} catch (err) {
		if (spec.redactParseErrors) {
			const failure = redactSearchFailure(err, spec.apiKey);
			activityMonitor.logError(activityId, failure.message);
			throw failure.error;
		}
		if (spec.logErrorsAsActivityError) activityMonitor.logError(activityId, errorMessage(err));
		else activityMonitor.logComplete(activityId, response.status);
		throw err;
	}
	activityMonitor.logComplete(activityId, response.status);
	return parsed;
}
