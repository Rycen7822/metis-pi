import { loadWebAccessConfig, webPreferencesPath } from "./config.ts";
import { normalizeHostname } from "./hostname.ts";
import { resolveWebProxy, webFetch, type ProxiedRequestInit } from "./proxy-transport.ts";
import { lookup as dnsLookup } from "node:dns/promises";
import net from "node:net";

const DEFAULT_MAX_REDIRECTS = 5;
const REDIRECT_STATUSES = new Set([301, 302, 303, 307, 308]);
const LOOPBACK_ALLOW_RANGES = ["127.0.0.0/8", "::1", "::ffff:127.0.0.0/104"];

export type LookupAddress = { address: string; family: number };
export type Lookup = (hostname: string) => Promise<LookupAddress[]>;
type Fetch = typeof fetch;

const WEB_PREFERENCES_PATH = webPreferencesPath();

export interface SsrfConfig {
	allowRanges: string[];
	trustEnvProxy: boolean;
}

export interface DomainPolicy {
	allow: string[];
	deny: string[];
}

const DEFAULT_DOMAIN_POLICY: DomainPolicy = { allow: [], deny: [] };

export function loadFetchContentDomainPolicy(): DomainPolicy {
	const parsed = loadWebAccessConfig();
	const fetchContent = parsed.fetchContent;
	if (fetchContent === undefined || fetchContent === null) return { ...DEFAULT_DOMAIN_POLICY };
	if (typeof fetchContent !== "object" || Array.isArray(fetchContent)) {
		throw new Error(`fetchContent in ${WEB_PREFERENCES_PATH} must be an object`);
	}
	const policy = (fetchContent as { domainPolicy?: unknown }).domainPolicy;
	if (policy === undefined || policy === null) return { ...DEFAULT_DOMAIN_POLICY };
	if (typeof policy !== "object" || Array.isArray(policy)) {
		throw new Error(`fetchContent.domainPolicy in ${WEB_PREFERENCES_PATH} must be an object`);
	}
	const config = policy as { allow?: unknown; deny?: unknown };
	return {
		allow: parseDomainEntries(config.allow, "allow"),
		deny: parseDomainEntries(config.deny, "deny"),
	};
}

function parseDomainEntries(value: unknown, field: "allow" | "deny"): string[] {
	if (value === undefined || value === null) return [];
	if (!Array.isArray(value)) {
		throw new Error(`fetchContent.domainPolicy.${field} in ${WEB_PREFERENCES_PATH} must be an array of hostnames`);
	}
	return value.map((entry, index) => {
		if (typeof entry !== "string") {
			throw new Error(`fetchContent.domainPolicy.${field} in ${WEB_PREFERENCES_PATH} must contain only hostnames; `
				+ `entry ${index + 1} is ${typeof entry}`);
		}
		const hostname = normalizeDomainEntry(entry);
		if (!hostname) {
			throw new Error(`fetchContent.domainPolicy.${field} in ${WEB_PREFERENCES_PATH} contains an invalid hostname: ${JSON.stringify(entry)}`);
		}
		return hostname;
	});
}

function normalizeDomainEntry(entry: string): string | null {
	const hostname = normalizeHostname(entry.trim());
	if (!hostname || /\s|[\\/?:#@]/.test(hostname)) return null;
	if (net.isIP(hostname)) return hostname;
	if (hostname.length > 253 || !/^(?:[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?\.)*[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/i.test(hostname)) return null;
	return hostname;
}

export function loadSsrfConfig(): SsrfConfig {
	const parsed = loadWebAccessConfig();
	const ssrf = parsed.ssrf;
	if (ssrf === undefined || ssrf === null) return { allowRanges: [], trustEnvProxy: false };
	if (typeof ssrf !== "object" || Array.isArray(ssrf)) {
		throw new Error(`ssrf in ${WEB_PREFERENCES_PATH} must be an object`);
	}
	const config = ssrf as { allowRanges?: unknown; trustEnvProxy?: unknown };
	if (config.allowRanges !== undefined && config.allowRanges !== null && !Array.isArray(config.allowRanges)) {
		throw new Error(`ssrf.allowRanges in ${WEB_PREFERENCES_PATH} must be an array of CIDR strings`);
	}
	if (config.trustEnvProxy !== undefined && typeof config.trustEnvProxy !== "boolean") {
		throw new Error(`ssrf.trustEnvProxy in ${WEB_PREFERENCES_PATH} must be a boolean`);
	}
	const allowRangesValue: unknown[] = Array.isArray(config.allowRanges) ? config.allowRanges : [];
	const allowRanges = allowRangesValue.map((entry, index) => {
		if (typeof entry !== "string") {
			throw new Error(`ssrf.allowRanges in ${WEB_PREFERENCES_PATH} must contain only CIDR strings; entry ${index + 1} is ${typeof entry}`);
		}
		return entry.trim();
	}).filter(Boolean);
	parseAllowRanges(allowRanges);
	return { allowRanges, trustEnvProxy: config.trustEnvProxy === true };
}

interface ValidationOptions {
	lookup?: Lookup;
	/** Optional hostname policy for fetch_content target URLs. */
	domainPolicy?: DomainPolicy;
	/**
	 * CIDR ranges (e.g. "198.18.0.0/15") to exempt from the SSRF guard.
	 * Useful when a host runs a TUN/fake-IP proxy (Surge, Clash, Mihomo, ...)
	 * that resolves public domains into a reserved range. Entries are validated
	 * strictly; an invalid entry throws so misconfiguration is not silent.
	 */
	allowRanges?: string[];
	/**
	 * When true, let the proxy carrying the request resolve hostnames instead of
	 * performing local DNS lookups: an HTTP(S) proxy from the environment, or the
	 * `proxy` configured in webAccess. A different per-call proxy never
	 * qualifies. Literal IPs and localhost remain blocked, and NO_PROXY hosts still
	 * use the local SSRF preflight. This does not configure proxy transport.
	 */
	trustEnvProxy?: boolean;
	/** Proxy pinned on the request via `__proxy`; defaults to the scoped proxy, like the transport. */
	proxy?: string;
	/** Allow loopback URLs for explicit provider base endpoints, not fetched targets. */
	allowLoopback?: boolean;
}

/** Same-family allowlists built on Node's native `net.BlockList`. */
interface AllowRangeLists {
	v4: net.BlockList | null;
	v6: net.BlockList | null;
}

const BLOCKED_NETS = (() => {
	const list = new net.BlockList();
	for (const [addr, prefix] of [
		["0.0.0.0", 8], ["10.0.0.0", 8], ["100.64.0.0", 10], ["127.0.0.0", 8],
		["169.254.0.0", 16], ["172.16.0.0", 12], ["192.168.0.0", 16], ["198.18.0.0", 15], ["224.0.0.0", 3],
	] as const) {
		list.addSubnet(addr, prefix, "ipv4");
	}
	for (const [addr, prefix] of [["::", 128], ["::1", 128], ["fc00::", 7], ["fe80::", 10], ["ff00::", 8]] as const) {
		list.addSubnet(addr, prefix, "ipv6");
	}
	return list;
})();

const FAKE_IP_NET = (() => {
	const list = new net.BlockList();
	list.addSubnet("198.18.0.0", 15, "ipv4");
	return list;
})();

interface RedirectRequestInitArgs {
	from: URL;
	to: URL;
	init: RequestInit;
	response: Response;
}

interface FetchRemoteOptions extends ValidationOptions {
	fetch?: Fetch;
	maxRedirects?: number;
	onRedirect?: (args: RedirectRequestInitArgs) => RequestInit;
	/** Authenticated origin fetch refreshes path-specific cookies after each validated redirect. */
	beforeRequest?: (url: URL, init: RequestInit) => Promise<RequestInit>;
}

async function defaultLookup(hostname: string): Promise<LookupAddress[]> {
	return dnsLookup(hostname, { all: true, verbatim: true });
}

export async function validateRemoteUrl(rawUrl: string | URL, options: ValidationOptions = {}): Promise<URL> {
	return (await resolveRemoteUrl(rawUrl, options)).url;
}

async function resolveRemoteUrl(rawUrl: string | URL, options: ValidationOptions = {}) {
	const url = new URL(rawUrl.toString());
	if (url.protocol !== "http:" && url.protocol !== "https:") {
		throw new Error("Only HTTP and HTTPS URLs can be fetched remotely");
	}

	const hostname = normalizeHostname(url.hostname);
	if (!hostname) throw new Error("URL must include a hostname");
	const route = resolveWebProxy(url, options.proxy);
	if (hostname === "localhost") {
		if (options.allowLoopback === true) return { url, proxy: route.proxy,
			addresses: [{ address: "127.0.0.1", family: 4 }, { address: "::1", family: 6 }] };
		throw new Error(`Blocked internal hostname: ${hostname}`);
	}
	if (hostname.endsWith(".localhost")) {
		throw new Error(`Blocked internal hostname: ${hostname}`);
	}

	const allowRanges = parseAllowRanges(options.allowRanges);
	assertDomainPolicy(hostname, options.domainPolicy);

	if (net.isIP(hostname)) {
		const addressAllowRanges = options.allowLoopback === true
			? parseAllowRanges([...(options.allowRanges ?? []), ...LOOPBACK_ALLOW_RANGES])
			: allowRanges;
		assertPublicAddress(hostname, hostname, addressAllowRanges);
		return { url, proxy: route.proxy, addresses: [{ address: hostname, family: net.isIP(hostname) }] };
	}

	const trustProxy = options.trustEnvProxy === true && route.operatorControlled && route.remoteDns;
	if (trustProxy) return { url, proxy: route.proxy, addresses: undefined };

	let addresses: LookupAddress[];
	try {
		addresses = await (options.lookup ?? defaultLookup)(hostname);
	} catch (err) {
		const message = err instanceof Error ? err.message : String(err);
		const hint = route.proxy && route.operatorControlled && route.remoteDns
			? ". If your configured proxy resolves hostnames, set webAccess.ssrf.trustEnvProxy to true in metis-pi.toml."
			: "";
		throw new Error(`Failed to resolve ${hostname}: ${message}${hint}`);
	}

	if (addresses.length === 0) throw new Error(`Failed to resolve ${hostname}: no addresses returned`);
	for (const { address } of addresses) {
		assertPublicAddress(address, hostname, allowRanges);
	}
	return { url, proxy: route.proxy, addresses: addresses.map(({ address }) =>
		({ address: normalizeHostname(address), family: net.isIP(normalizeHostname(address)) })) };
}

export async function fetchRemoteUrl(
	url: string | URL,
	init: RequestInit = {},
	options: FetchRemoteOptions = {},
): Promise<Response> {
	const maxRedirects = options.maxRedirects ?? DEFAULT_MAX_REDIRECTS;
	const validationOptions = { ...options, proxy: options.proxy ?? (init as ProxiedRequestInit).__proxy };
	let resolved = await resolveRemoteUrl(url, validationOptions);
	const { Agent, fetch: undiciFetch } = await import("undici");
	const configuredOrigin = resolved.url.origin;
	let requestInit = init;

	for (let redirects = 0; redirects <= maxRedirects; redirects++) {
		const current = resolved.url;
		if (options.beforeRequest) requestInit = await options.beforeRequest(new URL(current.toString()), requestInit);
		const addresses = resolved.addresses;
		const checkedHostname = normalizeHostname(current.hostname);
		const dispatcher = resolved.proxy === null && addresses?.length ? new Agent({ connect: {
			lookup(hostname, lookupOptions, callback) {
				if (normalizeHostname(hostname) !== checkedHostname) {
					callback(new Error("Unexpected hostname for validated DNS route"), "", 4);
				} else if (lookupOptions.all) callback(null, addresses);
				else callback(null, addresses[0].address, addresses[0].family);
			},
		} }) : undefined;
		const pinnedInit: ProxiedRequestInit = { ...requestInit, redirect: "manual",
			__validated: { url: current.toString(), proxy: resolved.proxy, addresses },
			...(dispatcher ? { dispatcher } : {}),
		};
		let response: Response;
		try { response = await (options.fetch
			? options.fetch(current, pinnedInit)
			: webFetch(current, pinnedInit, undiciFetch as unknown as typeof globalThis.fetch)); }
		catch (error) { await dispatcher?.destroy(); throw error; }
		// Graceful close waits for this response body; ownership stays with its caller.
		if (dispatcher) void dispatcher.close().catch(() => {});
		if (!REDIRECT_STATUSES.has(response.status)) return response;

		const location = response.headers.get("location");
		if (!location) return response;
		if (redirects === maxRedirects) throw new Error(`Too many redirects fetching ${current.toString()}`);

		const from = current;
		const next = new URL(location, current);
		await response.body?.cancel();
		// allowLoopback exempts an explicitly configured endpoint, never a redirect target: a loopback
		// base must not be able to pivot the request onto a different loopback origin.
		resolved = await resolveRemoteUrl(next, next.origin === configuredOrigin ? validationOptions : { ...validationOptions, allowLoopback: false });
		if (response.status === 303 || ((response.status === 301 || response.status === 302) && requestInit.method?.toUpperCase() === "POST")) {
			const { body: _body, ...nextInit } = requestInit;
			requestInit = { ...nextInit, method: "GET" };
		}
		if (options.onRedirect) requestInit = options.onRedirect({ from, to: resolved.url, init: requestInit, response });
	}

	throw new Error(`Too many redirects fetching ${resolved.url.toString()}`);
}

function assertDomainPolicy(hostname: string, policy?: DomainPolicy): void {
	if (!policy) return;
	if (policy.deny.some((entry) => domainMatches(hostname, entry))) {
		throw new Error(`Blocked hostname by fetch_content domain policy: ${hostname}`);
	}
	if (policy.allow.length > 0 && !policy.allow.some((entry) => domainMatches(hostname, entry))) {
		throw new Error(`Hostname not allowed by fetch_content domain policy: ${hostname}`);
	}
}

function domainMatches(hostname: string, entry: string): boolean {
	return hostname === entry || hostname.endsWith(`.${entry}`);
}

function assertPublicAddress(address: string, hostname: string, allowRanges: AllowRangeLists = { v4: null, v6: null }): void {
	const normalized = normalizeHostname(address);
	const ipVersion = net.isIP(normalized);
	if (ipVersion === 0) throw new Error(`Resolved non-IP address for ${hostname}: ${address}`);
	const type = ipVersion === 4 ? "ipv4" : "ipv6";
	const familyAllow = ipVersion === 4 ? allowRanges.v4 : allowRanges.v6;
	if (familyAllow?.check(normalized, type)) return;
	if (BLOCKED_NETS.check(normalized, type)) {
		const hint = ipVersion === 4 && FAKE_IP_NET.check(normalized, "ipv4")
			? '. This address is in 198.18.0.0/15, commonly used by TUN/fake-IP proxies. If that matches your setup, configure webAccess.ssrf.allowRanges with ["198.18.0.0/15"] in metis-pi.toml.'
			: "";
		throw new Error(`Blocked internal address for ${hostname}: ${normalized}${hint}`);
	}
}

/** Parse `allowRanges` config value into validated same-family `net.BlockList` rules. Throws on malformed entries. */
function parseAllowRanges(input: unknown): AllowRangeLists {
	if (input === undefined || input === null) return { v4: null, v6: null };
	if (!Array.isArray(input)) {
		throw new Error("ssrf.allowRanges must be an array of CIDR strings");
	}
	let v4: net.BlockList | null = null;
	let v6: net.BlockList | null = null;
	for (const entry of input) {
		if (typeof entry !== "string") {
			throw new Error(`ssrf.allowRanges entries must be strings, got ${typeof entry}`);
		}
		const raw = entry.trim();
		const slash = raw.lastIndexOf("/");
		const addrPart = slash >= 0 ? raw.slice(0, slash) : raw;
		const prefixPart = slash >= 0 ? raw.slice(slash + 1) : null;
		const version = raw && (prefixPart === null || /^\d+$/.test(prefixPart)) ? net.isIP(addrPart) : 0;
		const maxPrefix = version === 4 ? 32 : version === 6 ? 128 : 0;
		const prefix = prefixPart === null ? maxPrefix : Number(prefixPart);
		if (!maxPrefix || !Number.isInteger(prefix) || prefix < 1 || prefix > maxPrefix) {
			throw new Error(`Invalid CIDR notation in ssrf.allowRanges: "${entry}"`);
		}
		if (version === 4) {
			v4 ??= new net.BlockList();
			v4.addSubnet(addrPart, prefix, "ipv4");
		} else {
			v6 ??= new net.BlockList();
			v6.addSubnet(addrPart, prefix, "ipv6");
		}
	}
	return { v4, v6 };
}
