import {
	type BigIntStats, closeSync, constants, fchmodSync, fstatSync, fsyncSync, lstatSync, mkdirSync, openSync,
	readFileSync, readdirSync, renameSync, type Stats, unlinkSync, writeFileSync,
} from "node:fs";
import { randomBytes } from "node:crypto";
import { join, resolve } from "node:path";
import type { ExtensionContext } from "@earendil-works/pi-coding-agent";
import { readHistoryEntries } from "../session-history.ts";
import type { ExtractedContent } from "./content.ts";
import type { QueryResultData } from "./search-types.ts";
import { webAccessAgentDir } from "../configuration/web-access.ts";
import { loadWebAccessConfig } from "./config.ts";
import { isNativeWebWorkerAvailable, readFetchCachePageWithNativeWorker, type FetchCachePage } from "./native-worker.ts";

const CACHE_TTL_MS = 60 * 60 * 1000;
const FETCH_CACHE_DIR = "web-search-cache";
const FETCH_CACHE_VERSION = 1;
const CACHE_KEY_PATTERN = /^[A-Za-z0-9_-]+\.json$/;
const CACHE_TMP_PATTERN = /^[A-Za-z0-9_-]+\.json\.\d+\.\d+(?:\.[a-f0-9]{32})?\.tmp$/;
const CACHE_ID_PATTERN = /^[A-Za-z0-9_-]+$/;
const MAX_METADATA_TEXT = 8192;
const MAX_RAM_FETCH_RESULTS = 16;
const MAX_RAM_FETCH_BYTES = 8 * 1024 * 1024;
const DEFAULT_CACHE_LIMITS = { maxEntries: 128, maxBytes: 128 * 1024 * 1024 };
const MIN_NATIVE_PAGE_BODY_CHARS = 512 * 1024;
const MAX_NATIVE_PAGE_FILE_BYTES = 32 * 1024 * 1024;
const NATIVE_PAGE_TIMEOUT_MS = 500;
const O_DIRECTORY = process.platform === "win32" ? 0 : (constants.O_DIRECTORY ?? 0);
const O_NOFOLLOW = process.platform === "win32" ? 0 : (constants.O_NOFOLLOW ?? 0);

interface FetchCacheLimits {
	maxEntries: number;
	maxBytes: number;
}

interface CacheFile {
	name: string;
	size: number;
	mtimeMs: number;
	dev: number;
	ino: number;
}

interface FetchCacheRef {
	version: typeof FETCH_CACHE_VERSION;
	key: string;
	storedAt: number;
}

interface StoredFetchUrlMetadata {
	url: string;
	title: string;
	error: string | null;
	contentLength: number;
	mimeType?: string;
	status?: number;
	duration?: number;
}

export interface StoredSearchData {
	id: string;
	type: "search" | "fetch" | "research";
	timestamp: number;
	queries?: QueryResultData[];
	urls?: ExtractedContent[];
	artifact?: unknown;
	fetchCache?: FetchCacheRef;
	urlMetadata?: StoredFetchUrlMetadata[];
	fetchCacheError?: string;
}

const storedResults = new Map<string, StoredSearchData>();
/** How many live sessions hold each result. Sessions forked from one history hold the same ids. */
const resultHolders = new Map<string, number>();

export function generateId(): string {
	return Date.now().toString(36) + Math.random().toString(36).slice(2, 8);
}

export function getFetchCacheDir(): string {
	// Always append our own folder: pruning deletes stale *.json files, so the override must
	// never point pruning at a directory that holds user files.
	const configured = process.env.PI_WEB_ACCESS_CACHE_ROOT || loadWebAccessConfig().cacheRoot;
	if (configured !== undefined && (typeof configured !== "string" || !configured.trim())) {
		throw new Error("webAccess.cacheRoot must be a non-empty directory path");
	}
	return join(configured || webAccessAgentDir(), FETCH_CACHE_DIR);
}

function fetchCachePath(key: string): string | null {
	if (!CACHE_KEY_PATTERN.test(key)) return null;
	return join(getFetchCacheDir(), key);
}

function cacheKeyForId(id: string): string {
	if (!CACHE_ID_PATTERN.test(id)) {
		throw new Error(`Invalid fetched content cache id: ${id}`);
	}
	return `${id}.json`;
}

function truncateMetadataText(value: string | undefined): string {
	if (!value) return "";
	return value.length > MAX_METADATA_TEXT ? `${value.slice(0, MAX_METADATA_TEXT)}...` : value;
}

function metadataForUrls(urls: ExtractedContent[]): StoredFetchUrlMetadata[] {
	return urls.map((url) => ({
		url: truncateMetadataText(url.url),
		title: truncateMetadataText(url.title),
		error: url.error ? truncateMetadataText(url.error) : null,
		contentLength: url.content.length,
		...(url.mimeType ? { mimeType: truncateMetadataText(url.mimeType) } : {}),
		...(typeof url.status === "number" ? { status: url.status } : {}),
		...(typeof url.duration === "number" ? { duration: url.duration } : {}),
	}));
}

function isFetchCacheRef(value: unknown): value is FetchCacheRef {
	if (!value || typeof value !== "object" || Array.isArray(value)) return false;
	const ref = value as Record<string, unknown>;
	return ref.version === FETCH_CACHE_VERSION &&
		typeof ref.key === "string" && CACHE_KEY_PATTERN.test(ref.key) &&
		typeof ref.storedAt === "number" && Number.isFinite(ref.storedAt);
}

function isStoredFetchUrlMetadata(value: unknown): value is StoredFetchUrlMetadata {
	if (!value || typeof value !== "object" || Array.isArray(value)) return false;
	const meta = value as Record<string, unknown>;
	return typeof meta.url === "string" &&
		typeof meta.title === "string" &&
		(meta.error === null || typeof meta.error === "string") &&
		typeof meta.contentLength === "number" && Number.isFinite(meta.contentLength) && meta.contentLength >= 0 &&
		(meta.mimeType === undefined || typeof meta.mimeType === "string") &&
		(meta.status === undefined || typeof meta.status === "number") &&
		(meta.duration === undefined || typeof meta.duration === "number");
}

function isInlineFetchedUrl(value: unknown): value is ExtractedContent {
	if (!value || typeof value !== "object" || Array.isArray(value)) return false;
	const url = value as Record<string, unknown>;
	return typeof url.url === "string" &&
		typeof url.title === "string" &&
		typeof url.content === "string" &&
		(url.error === null || typeof url.error === "string");
}

function isInlineFetchData(data: StoredSearchData): data is StoredSearchData & { urls: ExtractedContent[] } {
	return data.type === "fetch" && Array.isArray(data.urls) && data.urls.every(isInlineFetchedUrl);
}

function cacheLimits(limits?: Partial<FetchCacheLimits>): FetchCacheLimits {
	const resolved = {
		maxEntries: limits?.maxEntries ?? DEFAULT_CACHE_LIMITS.maxEntries,
		maxBytes: limits?.maxBytes ?? DEFAULT_CACHE_LIMITS.maxBytes,
	};
	if (!Number.isFinite(resolved.maxEntries) || !Number.isInteger(resolved.maxEntries) || resolved.maxEntries <= 0 ||
		!Number.isFinite(resolved.maxBytes) || !Number.isInteger(resolved.maxBytes) || resolved.maxBytes <= 0) {
		throw new Error("Fetched content cache limits must be finite positive integers");
	}
	return resolved;
}

function enforceMode(fd: number, mode: number): void {
	try {
		fchmodSync(fd, mode);
	} catch (err) {
		if (process.platform !== "win32") throw err;
	}
}

function safeFetchCacheDir(create: true): string;
function safeFetchCacheDir(create: false): string | null;
function safeFetchCacheDir(create: boolean): string | null {
	const dir = getFetchCacheDir();
	if (create) mkdirSync(dir, { recursive: true, mode: 0o700 });
	let before: Stats;
	try {
		before = lstatSync(dir);
	} catch (err) {
		if (!create && (err as NodeJS.ErrnoException).code === "ENOENT") return null;
		throw err;
	}
	if (before.isSymbolicLink() || !before.isDirectory()) {
		throw new Error("Fetched content cache path is not a safe directory");
	}
	if (process.platform !== "win32") {
		const fd = openSync(dir, constants.O_RDONLY | O_DIRECTORY | O_NOFOLLOW);
		try {
			const opened = fstatSync(fd);
			if (!opened.isDirectory() || opened.dev !== before.dev || opened.ino !== before.ino) {
				throw new Error("Fetched content cache directory changed while opening");
			}
			enforceMode(fd, 0o700);
		} finally {
			closeSync(fd);
		}
	}
	const after = lstatSync(dir);
	if (after.isSymbolicLink() || !after.isDirectory() || after.dev !== before.dev || after.ino !== before.ino) {
		throw new Error("Fetched content cache directory changed while securing it");
	}
	return dir;
}

function openRegularFile(path: string): { fd: number; info: Stats } {
	const before = lstatSync(path);
	if (before.isSymbolicLink() || !before.isFile()) throw new Error("Fetched content cache entry is not a regular file");
	const fd = openSync(path, constants.O_RDONLY | O_NOFOLLOW | (constants.O_NONBLOCK ?? 0));
	try {
		const info = fstatSync(fd);
		if (!info.isFile() || info.dev !== before.dev || info.ino !== before.ino) {
			throw new Error("Fetched content cache entry changed while opening");
		}
		return { fd, info };
	} catch (err) {
		closeSync(fd);
		throw err;
	}
}

// True once the entry is gone; false when the directory or entry changed underneath us or could not be removed.
function unlinkCacheFile(dir: string, file: Pick<CacheFile, "name" | "dev" | "ino">): boolean {
	try {
		const root = lstatSync(dir);
		if (root.isSymbolicLink() || !root.isDirectory()) return false;
	} catch {
		return false;
	}
	try {
		const path = join(dir, file.name);
		const current = lstatSync(path);
		if (current.isSymbolicLink() || !current.isFile() || current.dev !== file.dev || current.ino !== file.ino) return false;
		unlinkSync(path);
		return true;
	} catch (err) {
		return (err as NodeJS.ErrnoException).code === "ENOENT";
	}
}

function pruneFetchCache(now: number, limits: FetchCacheLimits, preferredKey?: string, reservation?: { key: string; bytes: number }): boolean {
	let dir: string | null;
	try {
		dir = safeFetchCacheDir(false);
	} catch {
		return false;
	}
	if (!dir) return true;

	let entries: string[];
	try {
		entries = readdirSync(dir);
	} catch {
		return false;
	}

	const files: CacheFile[] = [];
	for (const entry of entries) {
		if (!CACHE_KEY_PATTERN.test(entry) && !CACHE_TMP_PATTERN.test(entry)) continue;
		let info: Stats;
		try {
			const opened = openRegularFile(join(dir, entry));
			info = opened.info;
			try {
				enforceMode(opened.fd, 0o600);
			} finally {
				closeSync(opened.fd);
			}
		} catch {
			continue;
		}
		const file = { name: entry, size: info.size, mtimeMs: info.mtimeMs, dev: info.dev, ino: info.ino };
		if (now - file.mtimeMs >= CACHE_TTL_MS) {
			if (!unlinkCacheFile(dir, file)) return false;
			continue;
		}
		if (CACHE_KEY_PATTERN.test(entry)) files.push(file);
	}

	files.sort((a, b) => a.mtimeMs - b.mtimeMs || a.name.localeCompare(b.name));
	const projectedUsage = () => {
		const replaced = reservation ? files.find((file) => file.name === reservation.key) : undefined;
		return {
			entries: files.length + (reservation && !replaced ? 1 : 0),
			bytes: files.reduce((total, file) => total + file.size, 0) + (reservation ? reservation.bytes - (replaced?.size ?? 0) : 0),
		};
	};
	const attempted = new Set<string>();
	let usage = projectedUsage();
	while (usage.entries > limits.maxEntries || usage.bytes > limits.maxBytes) {
		const index = files.findIndex((file) => file.name !== preferredKey && !attempted.has(file.name));
		if (index < 0) break;
		const file = files[index];
		attempted.add(file.name);
		if (unlinkCacheFile(dir, file)) files.splice(index, 1);
		usage = projectedUsage();
	}
	return usage.entries <= limits.maxEntries && usage.bytes <= limits.maxBytes;
}

function writeFetchCache(data: StoredSearchData & { urls: ExtractedContent[] }): FetchCacheRef {
	const limits = DEFAULT_CACHE_LIMITS;
	const serialized = JSON.stringify(data);
	const size = Buffer.byteLength(serialized);
	if (size > limits.maxBytes) throw new Error(`Fetched content cache entry exceeds ${limits.maxBytes} bytes`);

	const dir = safeFetchCacheDir(true);
	const key = cacheKeyForId(data.id);
	if (!pruneFetchCache(Date.now(), limits, key, { key, bytes: size })) {
		throw new Error("Fetched content cache could not reserve space for a new entry");
	}
	const finalPath = join(dir, key);
	const tmpName = `${key}.${process.pid}.${Date.now()}.${randomBytes(16).toString("hex")}.tmp`;
	const tmpPath = join(dir, tmpName);
	let fd: number | null = null;
	let tmpFile: Pick<CacheFile, "dev" | "ino"> | null = null;
	let renamed = false;
	try {
		fd = openSync(tmpPath, constants.O_CREAT | constants.O_EXCL | constants.O_WRONLY | O_NOFOLLOW, 0o600);
		const tmpInfo = fstatSync(fd);
		tmpFile = { dev: tmpInfo.dev, ino: tmpInfo.ino };
		enforceMode(fd, 0o600);
		writeFileSync(fd, serialized, "utf8");
		fsyncSync(fd);
		closeSync(fd);
		fd = null;
		safeFetchCacheDir(false);
		renameSync(tmpPath, finalPath);
		renamed = true;
		const written = lstatSync(finalPath);
		if (!written.isFile() || written.dev !== tmpFile.dev || written.ino !== tmpFile.ino) {
			throw new Error("Fetched content cache entry changed after writing");
		}
		if (!pruneFetchCache(Date.now(), limits, key)) {
			throw new Error("Fetched content cache could not meet its limits after writing");
		}
	} catch (err) {
		if (fd !== null) try { closeSync(fd); } catch {}
		if (tmpFile) unlinkCacheFile(dir, { ...tmpFile, name: renamed ? key : tmpName });
		throw err;
	}
	return { version: FETCH_CACHE_VERSION, key, storedAt: Date.now() };
}

function createFetchSessionData(
	data: StoredSearchData & { urls: ExtractedContent[] }, ref: FetchCacheRef | null, cacheError?: string,
): StoredSearchData {
	return {
		id: data.id,
		type: "fetch",
		timestamp: data.timestamp,
		urlMetadata: metadataForUrls(data.urls),
		...(ref ? { fetchCache: ref } : {}),
		...(cacheError ? { fetchCacheError: truncateMetadataText(cacheError) } : {}),
	};
}

function fetchUrlMetadata(data: StoredSearchData): StoredFetchUrlMetadata[] {
	if (data.urlMetadata) return data.urlMetadata;
	return isInlineFetchData(data) ? metadataForUrls(data.urls) : [];
}

function unavailableFetchData(data: StoredSearchData, reason: string): StoredSearchData {
	return {
		...data,
		urls: fetchUrlMetadata(data).map((meta) => ({
			url: meta.url,
			title: meta.title,
			content: "",
			error: reason,
			...(meta.mimeType ? { mimeType: meta.mimeType } : {}),
			...(typeof meta.status === "number" ? { status: meta.status } : {}),
			...(typeof meta.duration === "number" ? { duration: meta.duration } : {}),
		})),
	};
}

function readCachedFetchData(data: StoredSearchData): StoredSearchData {
	if (data.type !== "fetch") return data;
	if (Date.now() - data.timestamp >= CACHE_TTL_MS) {
		return unavailableFetchData(data, "Cached fetched content is missing or expired");
	}
	if (isInlineFetchData(data)) return data;
	if (!data.fetchCache) {
		return unavailableFetchData(data, data.fetchCacheError ?? "Cached fetched content is unavailable");
	}
	const path = fetchCachePath(data.fetchCache.key);
	if (!path) return unavailableFetchData(data, "Cached fetched content is missing or expired");
	let fd: number | null = null;
	try {
		if (!safeFetchCacheDir(false)) return unavailableFetchData(data, "Cached fetched content is missing or expired");
		const opened = openRegularFile(path);
		fd = opened.fd;
		enforceMode(fd, 0o600);
		const parsed: unknown = JSON.parse(readFileSync(fd, "utf8"));
		if (!isValidStoredData(parsed) || parsed.type !== "fetch" || parsed.id !== data.id || !isInlineFetchData(parsed)) {
			return unavailableFetchData(data, "Cached fetched content is invalid");
		}
		return { ...parsed, fetchCache: data.fetchCache, urlMetadata: data.urlMetadata };
	} catch (err) {
		if ((err as NodeJS.ErrnoException).code === "ENOENT") {
			return unavailableFetchData(data, "Cached fetched content is missing or expired");
		}
		const message = err instanceof Error ? err.message : String(err);
		return unavailableFetchData(data, `Cached fetched content could not be read: ${message}`);
	} finally {
		if (fd !== null) try { closeSync(fd); } catch {}
	}
}

function pruneExpiredFetchedResults(now: number): void {
	for (const [id, data] of storedResults) {
		if (data.type === "fetch" && now - data.timestamp >= CACHE_TTL_MS) {
			storedResults.set(id, unavailableFetchData(data, "Cached fetched content is missing or expired"));
		}
	}
}

export function pruneExpiredFetchCache(now = Date.now(), requestedLimits?: Partial<FetchCacheLimits>): void {
	const limits = cacheLimits(requestedLimits);
	pruneExpiredFetchedResults(now);
	try { pruneFetchCache(now, limits); } catch {}
}

function estimateInlineFetchBytes(data: StoredSearchData): number {
	if (data.type !== "fetch" || !Array.isArray(data.urls)) return 0;
	let bytes = 0;
	for (const url of data.urls) {
		bytes += (url.content.length + url.title.length + url.url.length + (url.error?.length ?? 0)) * 2;
	}
	return bytes;
}

/** Dehydrate oldest disk-backed fetch bodies so long sessions cannot pin unbounded HTML/PDF text in RAM. */
function enforceFetchRamBudget(protectedId?: string): void {
	const hotDiskBacked: Array<{ id: string; data: StoredSearchData; bytes: number }> = [];
	let totalBytes = 0;
	for (const [id, data] of storedResults) {
		if (data.type !== "fetch" || !data.fetchCache || !Array.isArray(data.urls)) continue;
		const bytes = estimateInlineFetchBytes(data);
		totalBytes += bytes;
		hotDiskBacked.push({ id, data, bytes });
	}
	if (hotDiskBacked.length <= MAX_RAM_FETCH_RESULTS && totalBytes <= MAX_RAM_FETCH_BYTES) return;

	let count = hotDiskBacked.length;
	for (const entry of hotDiskBacked) {
		if (count <= MAX_RAM_FETCH_RESULTS && totalBytes <= MAX_RAM_FETCH_BYTES) break;
		if (entry.id === protectedId) continue;
		const { urls: _dropped, ...dehydrated } = entry.data;
		storedResults.set(entry.id, dehydrated);
		count--;
		totalBytes -= entry.bytes;
	}
}

export function storeResult(id: string, data: StoredSearchData): void {
	storedResults.delete(id);
	storedResults.set(id, data);
}

export function storeFetchedContentResult(id: string, data: StoredSearchData & { type: "fetch"; urls: ExtractedContent[] }): StoredSearchData {
	pruneExpiredFetchedResults(Date.now());
	let ref: FetchCacheRef | null = null;
	let cacheError: string | undefined;
	try {
		ref = writeFetchCache(data);
	} catch (err) {
		cacheError = `Failed to write fetched content cache: ${err instanceof Error ? err.message : String(err)}`;
	}
	storedResults.delete(id);
	storedResults.set(id, ref ? { ...data, fetchCache: ref, urlMetadata: metadataForUrls(data.urls) } : { ...data, fetchCacheError: cacheError });
	enforceFetchRamBudget(id);
	return createFetchSessionData(data, ref, cacheError);
}

interface CachePageSelection {
	url?: string;
	urlIndex?: number;
	offset: number;
	limit: number;
}

function sameCacheFile(before: BigIntStats, after: BigIntStats): boolean {
	return after.isFile() && before.dev === after.dev && before.ino === after.ino
		&& before.size === after.size && before.mtimeNs === after.mtimeNs && before.ctimeNs === after.ctimeNs;
}

/** Only cold, large single-URL successes. A decline leaves the regular cache read responsible for all errors and legacy data. */
export function getLargeCachedFetchPage(
	id: string,
	selection: CachePageSelection,
	signal?: AbortSignal,
): Promise<FetchCachePage | null> | null {
	if (process.platform !== "linux") return null;
	const data = storedResults.get(id);
	if (!data || data.type !== "fetch" || data.urls || !isFetchCacheRef(data.fetchCache)
		|| !CACHE_ID_PATTERN.test(id) || data.fetchCache.key !== cacheKeyForId(id)
		|| Date.now() - data.timestamp >= CACHE_TTL_MS || data.urlMetadata?.length !== 1) return null;
	const [meta] = data.urlMetadata;
	if (meta.error !== null || meta.contentLength < MIN_NATIVE_PAGE_BODY_CHARS || selection.offset > meta.contentLength
		|| (selection.url !== undefined ? selection.url !== meta.url : selection.urlIndex !== undefined && selection.urlIndex !== 0)
		|| !isNativeWebWorkerAvailable()) return null;

	return readCachedFetchPage(data, data.fetchCache, meta, selection, signal);
}

async function readCachedFetchPage(
	data: StoredSearchData,
	ref: FetchCacheRef,
	meta: StoredFetchUrlMetadata,
	selection: CachePageSelection,
	signal?: AbortSignal,
): Promise<FetchCachePage | null> {
	signal?.throwIfAborted();
	let fd: number | undefined;
	try {
		const cacheDir = safeFetchCacheDir(false);
		if (!cacheDir) return null;
		const dir = resolve(cacheDir);
		const directory = lstatSync(dir, { bigint: true });
		if (!directory.isDirectory()) return null;
		const path = join(dir, ref.key);
		const opened = openRegularFile(path);
		fd = opened.fd;
		if (opened.info.size > MAX_NATIVE_PAGE_FILE_BYTES || opened.info.size < meta.contentLength) return null;
		if ((opened.info.mode & 0o777) !== 0o600) enforceMode(fd, 0o600);
		// Keep the checked inode alive across IPC; the worker must reopen that exact inode.
		const info = fstatSync(fd, { bigint: true });
		const page = await readFetchCachePageWithNativeWorker({
			path,
			resultId: data.id,
			timestamp: data.timestamp,
			dev: String(info.dev),
			ino: String(info.ino),
			size: Number(info.size),
			offset: selection.offset,
			limit: selection.limit,
		}, { signal, timeoutMs: NATIVE_PAGE_TIMEOUT_MS });
		signal?.throwIfAborted();

		if (!page || page.url !== meta.url || page.contentLength !== meta.contentLength
			|| Date.now() - data.timestamp >= CACHE_TTL_MS || storedResults.get(data.id) !== data
			|| resolve(getFetchCacheDir()) !== dir) return null;
		const currentDir = lstatSync(dir, { bigint: true });
		if (!currentDir.isDirectory() || currentDir.dev !== directory.dev || currentDir.ino !== directory.ino
			|| !sameCacheFile(info, lstatSync(path, { bigint: true }))) return null;
		// Do not hydrate the result into the RAM cache just to serve this page.
		return page;
	} catch {
		signal?.throwIfAborted();
		return null;
	} finally {
		if (fd !== undefined) closeSync(fd);
	}
}

export function getResult(id: string): StoredSearchData | null {
	const data = storedResults.get(id);
	if (!data) return null;
	const loaded = readCachedFetchData(data);
	storedResults.delete(id);
	storedResults.set(id, loaded);
	if (loaded !== data) enforceFetchRamBudget(id);
	return loaded;
}

export function getAllResults(): StoredSearchData[] {
	return Array.from(storedResults.values());
}

export function deleteResult(id: string): boolean {
	const data = storedResults.get(id);
	if (data?.fetchCache) {
		try {
			const dir = safeFetchCacheDir(false);
			const path = fetchCachePath(data.fetchCache.key);
			if (dir && path) {
				const info = lstatSync(path);
				if (!info.isSymbolicLink() && info.isFile()) {
					unlinkCacheFile(dir, { name: data.fetchCache.key, dev: info.dev, ino: info.ino });
				}
			}
		} catch {}
	}
	resultHolders.delete(id);
	return storedResults.delete(id);
}

export function clearResults(): void {
	storedResults.clear();
	resultHolders.clear();
}

export function holdResults(ids: Iterable<string>): void {
	for (const id of ids) resultHolders.set(id, (resultHolders.get(id) ?? 0) + 1);
}

/** Release one session's hold on each result, and drop a result from memory once no live
 * session holds it. Unlike deleteResult, the fetch cache files stay: the session journal
 * still references them, and a later restore reads them back. */
export function releaseResults(ids: Iterable<string>): void {
	for (const id of ids) {
		const holders = (resultHolders.get(id) ?? 0) - 1;
		if (holders > 0) {
			resultHolders.set(id, holders);
			continue;
		}
		resultHolders.delete(id);
		storedResults.delete(id);
	}
}

/** Delete a result for one session that holds it. Other live sessions holding the same
 * result keep it and its fetch cache file; the last holder deletes both. */
export function deleteHeldResult(id: string): void {
	if ((resultHolders.get(id) ?? 0) > 1) releaseResults([id]);
	else deleteResult(id);
}

function isValidStoredData(data: unknown): data is StoredSearchData {
	if (!data || typeof data !== "object") return false;
	const d = data as Record<string, unknown>;
	if (typeof d.id !== "string" || !d.id) return false;
	if (d.type !== "search" && d.type !== "fetch" && d.type !== "research") return false;
	if (typeof d.timestamp !== "number") return false;
	if (d.type === "search" && !Array.isArray(d.queries)) return false;
	if (d.type === "fetch") {
		if (Array.isArray(d.urls)) return d.urls.every(isInlineFetchedUrl);
		if (!Array.isArray(d.urlMetadata) || !d.urlMetadata.every(isStoredFetchUrlMetadata)) return false;
		return d.fetchCache === undefined ? d.fetchCacheError === undefined || typeof d.fetchCacheError === "string" : isFetchCacheRef(d.fetchCache);
	}
	if (d.type === "research" && (!d.artifact || typeof d.artifact !== "object")) return false;
	return true;
}

export function restoreFromSession(ctx: ExtensionContext): void {
	storedResults.clear();
	loadSessionResults(ctx);
}

/** Add one session's stored results to memory, leaving other sessions' results in place,
 * and return the results it loaded. A host that runs several sessions at once (one extension
 * instance per session) restores each with this, holds their ids with holdResults, and
 * releases them with releaseResults. */
export function loadSessionResults(ctx: ExtensionContext): StoredSearchData[] {
	const now = Date.now();
	pruneExpiredFetchCache(now);

	const loaded: StoredSearchData[] = [];
	for (const entry of readHistoryEntries(ctx.sessionManager, "branch", reference => reference.type === "custom"
		&& reference.customType === "web-search-results", { cacheAdmission: "bypass" })) {
		if (entry.type === "custom" && entry.customType === "web-search-results") {
			const data = entry.data;
			if (isValidStoredData(data) && now - data.timestamp < CACHE_TTL_MS) {
				// Another live session may hold this result with its fetched content in memory;
				// the journal copy only points at the disk cache, which can be pruned.
				const live = storedResults.get(data.id);
				if (live) {
					loaded.push(live);
					continue;
				}
				storedResults.set(data.id, data);
				loaded.push(data);
			}
		}
	}
	return loaded;
}
