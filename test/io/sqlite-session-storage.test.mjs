import assert from "node:assert/strict";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { SessionManager } from "@earendil-works/pi-coding-agent";
import { readSessionStorageSettings } from "../../src/configuration/session-storage.ts";
import { readSessionLines } from "../../src/pi-session-recall/session-file.ts";
import { registerGlobalSessionStoreBridge } from "../../src/session-store/index.ts";
import { collectUsageData } from "../../src/usage/collector.ts";

test("SQLite session storage round-trips through SessionManager, export, recall reader, and usage collector", async () => {
	const root = mkdtempSync(join(tmpdir(), "metis-sqlite-session-"));
	const prevStorage = process.env["METIS_SESSION_STORAGE"];
	const prevSync = process.env["METIS_SESSION_SQLITE_SYNC"];
	const prevAgentDir = process.env["PI_CODING_AGENT_DIR"];
	try {
		const agentDir = join(root, "agent");
		const sessionsDir = join(root, "sessions");
		const wsDir = join(root, "ws");
		const bridge = registerGlobalSessionStoreBridge();
		assert.ok(bridge, "native SQLite session bridge must load");

		process.env["PI_CODING_AGENT_DIR"] = agentDir;
		delete process.env["METIS_SESSION_STORAGE"];
		delete process.env["METIS_SESSION_SQLITE_SYNC"];
		assert.deepEqual(readSessionStorageSettings(agentDir), { format: "jsonl", synchronous: "normal" });

		process.env["METIS_SESSION_STORAGE"] = "sqlite";
		process.env["METIS_SESSION_SQLITE_SYNC"] = "normal";
		assert.deepEqual(readSessionStorageSettings(agentDir), { format: "sqlite", synchronous: "normal" });

		const sm = SessionManager.create(wsDir, sessionsDir);
		const dbFile = sm.getSessionFile();
		assert.ok(dbFile && dbFile.endsWith(".db"), `expected .db session file, got ${dbFile}`);

		sm.appendMessage({ role: "user", content: "Explain SQLite cold blocks", timestamp: Date.now() });
		sm.appendMessage({
			role: "assistant",
			api: "anthropic-messages",
			provider: "anthropic",
			model: "claude-sonnet-4",
			content: [{ type: "text", text: "Cold blocks pack 32 rows into 128 KiB Zstd chunks." }],
			usage: {
				input: 120,
				output: 40,
				cacheRead: 10,
				cacheWrite: 5,
				totalTokens: 175,
				cost: { input: 0.001, output: 0.002, cacheRead: 0.0001, cacheWrite: 0.0001, total: 0.0032 },
			},
			stopReason: "stop",
			timestamp: Date.now(),
		});
		sm.appendSessionInfo("SQLite Trial");
		assert.ok(existsSync(dbFile), ".db file must be flushed on first conversation message");

		sm.close();

		const exportedPath = join(root, "exported.jsonl");
		const expHandle = bridge.open({ path: dbFile, readOnly: true, skipQuickCheck: true });
		try {
			const count = bridge.exportJsonl(expHandle, exportedPath);
			assert.equal(count, 4);
		} finally {
			bridge.close(expHandle, false);
		}
		const exportedLines = readFileSync(exportedPath, "utf8").trim().split("\n");
		assert.equal(exportedLines.length, 4);
		assert.equal(JSON.parse(exportedLines[0]).type, "session");

		const legacyPath = join(sessionsDir, "2026-12-01T00-00-00-000Z_legacy-1.jsonl");
		writeFileSync(
			legacyPath,
			`${JSON.stringify({ type: "session", version: 3, id: "legacy-1", timestamp: "2026-12-01T00:00:00.000Z", cwd: wsDir })}\n` +
				`${JSON.stringify({ type: "message", id: "lu1", parentId: null, timestamp: "2026-12-01T00:00:01.000Z", message: { role: "user", content: "Legacy hello" } })}\n`,
			"utf8",
		);

		const listed = await SessionManager.list(wsDir, sessionsDir);
		assert.equal(listed.length, 2, "SessionManager.list must discover both .db and .jsonl");
		const dbListed = listed.find((s) => s.path === dbFile);
		assert.ok(dbListed);
		assert.equal(dbListed.name, "SQLite Trial");
		assert.equal(dbListed.firstMessage, "Explain SQLite cold blocks");

		const reopened = SessionManager.open(dbFile, sessionsDir);
		assert.equal(reopened.getSessionName(), "SQLite Trial");
		assert.equal(reopened.getEntries().length, 3);
		reopened.close();

		const streamedLines = [];
		for await (const line of readSessionLines(dbFile)) streamedLines.push(line);
		assert.equal(streamedLines.length, 4);

		const usage = await collectUsageData({
			sessionsDir,
			cachePath: join(root, "usage-cache.json"),
			agentDir,
		});
		assert.equal(usage.today.totals.messages, 1);
		assert.equal(usage.today.totals.tokens.input, 120);
		assert.equal(usage.today.totals.tokens.output, 40);
	} finally {
		if (prevStorage === undefined) delete process.env["METIS_SESSION_STORAGE"];
		else process.env["METIS_SESSION_STORAGE"] = prevStorage;
		if (prevSync === undefined) delete process.env["METIS_SESSION_SQLITE_SYNC"];
		else process.env["METIS_SESSION_SQLITE_SYNC"] = prevSync;
		if (prevAgentDir === undefined) delete process.env["PI_CODING_AGENT_DIR"];
		else process.env["PI_CODING_AGENT_DIR"] = prevAgentDir;
		rmSync(root, { recursive: true, force: true });
	}
});
