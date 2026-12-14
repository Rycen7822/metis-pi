import { spawnSync } from "node:child_process";
import { randomUUID } from "node:crypto";
import { existsSync } from "node:fs";
import { appendFile, open, readFile, unlink } from "node:fs/promises";
import path from "node:path";
import { removeSessionGoalNotesDir } from "../goal/note-paths.ts";
import { getSessionStoreBridge, isSqliteSessionPath } from "../session-store/index.ts";
import type { HostBootstrapContext } from "./host-server.ts";
import type { PiSessionInfoLike, PiSessionLister } from "./pi-runtime-types.ts";

export const RESUME_PAGE_MAX_BYTES = 64 * 1024;
export const RESUME_PAGE_MIN_BYTES = 4 * 1024;

export function firstLinePreview(text: string | undefined, maxChars: number): string {
	if (!text) return "";
	const line = text.trim().split(/\r?\n/, 1)[0]?.trim() ?? "";
	if (line.length <= maxChars) return line;
	return `${line.slice(0, Math.max(1, maxChars - 1))}…`;
}

export function toEpochMs(value: Date | string | number | undefined): number {
	if (value instanceof Date) return value.getTime();
	if (typeof value === "number" && Number.isFinite(value)) return value;
	if (typeof value === "string") {
		const parsed = Date.parse(value);
		return Number.isFinite(parsed) ? parsed : 0;
	}
	return 0;
}

function inferAgentDirFromSessionPath(sessionPath: string): string | undefined {
	const parent = path.dirname(sessionPath);
	const grand = path.dirname(parent);
	if (path.basename(grand) === "sessions") return path.dirname(grand);
	if (path.basename(parent) === "sessions") return grand;
	return undefined;
}

function fallbackSessionIdFromFilename(sessionPath: string): string | undefined {
	const stem = path.basename(sessionPath).replace(/\.(?:jsonl|db)$/i, "");
	const sep = stem.lastIndexOf("_");
	return sep >= 0 && sep + 1 < stem.length ? stem.slice(sep + 1) : stem || undefined;
}

function parseSessionHeaderId(raw: string | undefined): string | undefined {
	const trimmed = raw?.trim();
	if (!trimmed) return undefined;
	const parsed = JSON.parse(trimmed) as { id?: unknown };
	return typeof parsed.id === "string" && parsed.id.trim() ? parsed.id.trim() : undefined;
}

async function readSessionIdBeforeDelete(sessionPath: string): Promise<string | undefined> {
	try {
		if (isSqliteSessionPath(sessionPath)) {
			const bridge = getSessionStoreBridge();
			if (bridge) {
				const handle = bridge.open({ path: sessionPath, create: false, readOnly: true, skipQuickCheck: true });
				try {
					const id = parseSessionHeaderId(bridge.getHeader(handle) ?? undefined);
					if (id) return id;
				} finally {
					bridge.close(handle);
				}
			}
		} else {
			const fh = await open(sessionPath, "r");
			try {
				const buf = Buffer.alloc(4096);
				const { bytesRead } = await fh.read(buf, 0, buf.length, 0);
				if (bytesRead > 0) {
					const id = parseSessionHeaderId(buf.subarray(0, bytesRead).toString("utf8").split(/\r?\n/, 1)[0]);
					if (id) return id;
				}
			} finally {
				await fh.close();
			}
		}
	} catch {
	}
	return fallbackSessionIdFromFilename(sessionPath);
}

export async function deleteSessionFileOnDisk(sessionPath: string, agentDir?: string): Promise<void> {
	const sessionId = await readSessionIdBeforeDelete(sessionPath);
	const resolvedAgentDir = agentDir ?? inferAgentDirFromSessionPath(sessionPath);
	const trashArgs = sessionPath.startsWith("-") ? ["--", sessionPath] : [sessionPath];
	const trashRes = spawnSync("trash", trashArgs, { encoding: "utf-8" });
	if (trashRes.status !== 0 && existsSync(sessionPath)) {
		await unlink(sessionPath);
	}
	if (isSqliteSessionPath(sessionPath)) {
		for (const suffix of ["-wal", "-shm"]) {
			const sidecar = `${sessionPath}${suffix}`;
			if (existsSync(sidecar)) {
				await unlink(sidecar).catch(() => {});
			}
		}
	}
	if (resolvedAgentDir && sessionId) {
		removeSessionGoalNotesDir(resolvedAgentDir, sessionId);
	}
}

export async function renameSessionFileOnDisk(sessionPath: string, name: string): Promise<void> {
	const trimmed = name.trim();
	if (isSqliteSessionPath(sessionPath)) {
		const bridge = getSessionStoreBridge();
		if (!bridge) {
			throw new Error(`Native SQLite session bridge unavailable for ${sessionPath}`);
		}
		const handle = bridge.open({ path: sessionPath, create: false, readOnly: false, skipQuickCheck: true });
		try {
			const rows = bridge.readMetaAll(handle);
			const lastRow = rows.length > 0 ? rows[rows.length - 1] : undefined;
			const entry = {
				type: "session_info",
				id: randomUUID().slice(0, 8),
				parentId: lastRow?.id || null,
				timestamp: new Date().toISOString(),
				name: trimmed,
			};
			bridge.append(handle, JSON.stringify(entry));
			bridge.checkpoint(handle, "TRUNCATE");
		} finally {
			bridge.close(handle, false);
		}
		return;
	}

	let parentId: string | null = null;
	let needsLeadingNewline = false;
	try {
		const raw = await readFile(sessionPath, "utf8");
		needsLeadingNewline = raw.length > 0 && !raw.endsWith("\n");
		const lines = raw.trimEnd().split("\n");
		for (let i = lines.length - 1; i >= 0; i--) {
			const line = lines[i]?.trim();
			if (!line) continue;
			const parsed = JSON.parse(line) as { type?: unknown; id?: unknown };
			if (parsed.type !== "session" && typeof parsed.id === "string" && parsed.id.length > 0) {
				parentId = parsed.id;
				break;
			}
		}
	} catch {}
	const entry = {
		type: "session_info",
		id: randomUUID().slice(0, 8),
		parentId,
		timestamp: new Date().toISOString(),
		name: trimmed,
	};
	const prefix = needsLeadingNewline ? "\n" : "";
	await appendFile(sessionPath, `${prefix}${JSON.stringify(entry)}\n`, "utf8");
}

function encodeBootResumeMeta(s: PiSessionInfoLike, resolvedCwd: string): string {
	const preview = firstLinePreview(s.firstMessage, 72);
	const payload: Record<string, unknown> = {
		m: s.messageCount,
		t: toEpochMs(s.modified),
		l: !s.cwd || path.resolve(s.cwd) === resolvedCwd,
	};
	if (s.name?.trim()) payload.n = s.name.trim();
	if (preview) payload.p = preview;
	if (s.cwd) payload.c = s.cwd;
	if (s.parentSessionPath) payload.r = s.parentSessionPath;
	return JSON.stringify(payload);
}

function normalizeBootTitle(raw: string): string {
	return raw
		.replace(/\s*\r?\n\s*/g, " ")
		.replace(/([?!])(?=\S)/g, "$1 ")
		.replace(/\s+/g, " ")
		.trim();
}

export function createBootPrompter(
	ctx: HostBootstrapContext,
	listSessions?: PiSessionLister,
	listAllSessions?: PiSessionLister,
	onBootCancelled?: (message: string) => void,
) {
	return {
		createProjectTrustContext({ cwd }: { cwd: string }) {
			return {
				cwd,
				mode: "native-ui" as const,
				hasUI: true,
				ui: {
					select: async (title: string, options: string[]) => {
						const reply = await ctx.requestBootDecision({
							kind: "trust",
							cwd,
							title: normalizeBootTitle(title),
							blockedKind: "permission",
							options: options.map((label, idx) => ({ id: String(idx), label })),
						});
						if (!reply.accepted || reply.choiceId === undefined) return undefined;
						return options[Number(reply.choiceId)];
					},
					confirm: async (title: string, message: string) => {
						const reply = await ctx.requestBootDecision({
							kind: "trust",
							cwd,
							title: normalizeBootTitle(title),
							message,
							blockedKind: "permission",
							options: [
								{ id: "allow", label: "Allow" },
								{ id: "deny", label: "Deny" },
							],
						});
						return reply.accepted && reply.choiceId === "allow";
					},
					input: async () => undefined,
					notify: (message: string, type?: "info" | "warning" | "error") => {
						ctx.uiContext.notify(message, type ?? "info");
					},
				},
			};
		},
		confirmCrossProjectFork: async (sourceCwd: string, _sourcePath: string, currentCwd: string) => {
			const reply = await ctx.requestBootDecision({
				kind: "cross_project_session",
				cwd: currentCwd,
				title: `Fork session from ${sourceCwd}?`,
				options: [
					{ id: "fork", label: "Fork into current directory" },
					{ id: "cancel", label: "Cancel" },
				],
			});
			return reply.accepted && reply.choiceId === "fork";
		},
		resolveMissingSessionCwd: async (issue: { sessionCwd: string; fallbackCwd: string }) => {
			const reply = await ctx.requestBootDecision({
				kind: "missing_cwd",
				cwd: issue.fallbackCwd,
				title: `Session directory missing: ${issue.sessionCwd}`,
				options: [
					{ id: "continue", label: `Continue in ${issue.fallbackCwd}` },
					{ id: "fork", label: `Fork into ${issue.fallbackCwd}` },
					{ id: "cancel", label: "Cancel" },
				],
			});
			if (!reply.accepted) return undefined;
			if (reply.choiceId === "continue" || reply.choiceId === "fork") return reply.choiceId;
			return undefined;
		},
		selectResumeSession: async (cwd: string, sessionDir?: string) => {
			const resolvedCwd = path.resolve(cwd);
			let scope: "local" | "all" = "local";
			let localSessions: PiSessionInfoLike[] = listSessions ? [...(await listSessions(cwd, sessionDir))] : [];
			let allSessions: PiSessionInfoLike[] | undefined;
			if (localSessions.length === 0 && !listAllSessions) {
				ctx.uiContext.notify("No sessions found to resume", "warning");
				onBootCancelled?.("No sessions found to resume");
				return undefined;
			}
			let pageStarts: number[] = [0];
			let pageIdx = 0;
			for (;;) {
				const sessions = scope === "all" ? (allSessions ?? localSessions) : localSessions;
				const start = pageStarts[pageIdx] ?? 0;
				const options: Array<{ id: string; label: string; description?: string }> = [];
				let usedBytes = 0;
				const budget = RESUME_PAGE_MAX_BYTES - 1024;
				if (pageIdx > 0) {
					const prevOpt = { id: `__prev__:${pageIdx - 1}`, label: "← Previous sessions" };
					options.push(prevOpt);
					usedBytes += Buffer.byteLength(JSON.stringify(prevOpt), "utf8") + 2;
				}
				let nextStart = start;
				while (nextStart < sessions.length) {
					const s = sessions[nextStart]!;
					const name = s.name?.trim();
					const preview = firstLinePreview(s.firstMessage, 72);
					const description = encodeBootResumeMeta(s, resolvedCwd);
					const opt = { id: s.path, label: name || preview || s.id, description };
					const itemBytes = Buffer.byteLength(JSON.stringify(opt), "utf8") + 2;
					if (nextStart > start && usedBytes + itemBytes > budget) break;
					options.push(opt);
					usedBytes += itemBytes;
					nextStart += 1;
				}
				if (nextStart < sessions.length) {
					options.push({
						id: `__more__:${nextStart}`,
						label: `More sessions (${sessions.length - nextStart} remaining) →`,
						description: `Showing ${start + 1}-${nextStart} of ${sessions.length}`,
					});
				}
				const reply = await ctx.requestBootDecision({
					kind: "resume",
					cwd,
					title:
						sessions.length > nextStart || pageIdx > 0
							? `Resume session (${start + 1}-${nextStart} of ${sessions.length})`
							: "Resume session",
					message: `scope:${scope}`,
					options,
				});
				if (!reply.accepted || !reply.choiceId) {
					onBootCancelled?.("No session selected");
					return undefined;
				}
				if (reply.choiceId === "__scope__:all" && listAllSessions) {
					scope = "all";
					allSessions ??= [...(await listAllSessions(cwd, sessionDir))];
					pageStarts = [0];
					pageIdx = 0;
					continue;
				}
				if (reply.choiceId === "__scope__:local") {
					scope = "local";
					pageStarts = [0];
					pageIdx = 0;
					continue;
				}
				if (reply.choiceId.startsWith("__delete__:")) {
					const targetPath = reply.choiceId.slice("__delete__:".length);
					try {
						await deleteSessionFileOnDisk(targetPath);
						localSessions = localSessions.filter((s) => s.path !== targetPath);
						if (allSessions) allSessions = allSessions.filter((s) => s.path !== targetPath);
					} catch (err) {
						ctx.uiContext.notify(err instanceof Error ? err.message : String(err), "error");
					}
					pageStarts = [0];
					pageIdx = 0;
					continue;
				}
				if (reply.choiceId.startsWith("__more__:")) {
					const nextOff = Number(reply.choiceId.slice("__more__:".length));
					if (!Number.isInteger(nextOff) || nextOff <= start || nextOff >= sessions.length) return undefined;
					pageIdx += 1;
					pageStarts[pageIdx] = nextOff;
					continue;
				}
				if (reply.choiceId.startsWith("__prev__:")) {
					const prevPage = Number(reply.choiceId.slice("__prev__:".length));
					if (!Number.isInteger(prevPage) || prevPage < 0 || prevPage >= pageIdx) return undefined;
					pageIdx = prevPage;
					continue;
				}
				return reply.choiceId;
			}
		},
	};
}
