import assert from "node:assert/strict";
import { existsSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import test from "node:test";
import { SessionManager } from "@earendil-works/pi-coding-agent";
import { readSessionStorageSettings } from "../../src/configuration/session-storage.ts";
import { readSessionLines } from "../../src/pi-session-recall/session-file.ts";
import { GLOBAL_SESSION_STORE_BRIDGE_KEY, registerGlobalSessionStoreBridge } from "../../src/session-store/index.ts";
import { renameSessionFileOnDisk } from "../../src/tui-host/boot-prompter.ts";
import { collectUsageData } from "../../src/usage/collector.ts";

test("SQLite session storage round-trips through SessionManager, export, recall reader, and usage collector", async () => {
	const root = mkdtempSync(join(tmpdir(), "metis-sqlite-session-"));
	const prevStorage = process.env["METIS_SESSION_STORAGE"];
	const prevSync = process.env["METIS_SESSION_SQLITE_SYNC"];
	const prevAgentDir = process.env["PI_CODING_AGENT_DIR"];
	const prevGlobalBridge = globalThis[GLOBAL_SESSION_STORE_BRIDGE_KEY];
	try {
		const agentDir = join(root, "agent");
		const sessionsDir = join(root, "sessions");
		const wsDir = join(root, "ws");
		delete globalThis[GLOBAL_SESSION_STORE_BRIDGE_KEY];

		process.env["PI_CODING_AGENT_DIR"] = agentDir;
		delete process.env["METIS_SESSION_STORAGE"];
		delete process.env["METIS_SESSION_SQLITE_SYNC"];
		assert.deepEqual(readSessionStorageSettings(agentDir), { format: "jsonl", synchronous: "normal" });

		// Verify inline-table TOML config + standalone SDK addon resolution (without global bridge injection).
		const fs = await import("node:fs");
		fs.mkdirSync(agentDir, { recursive: true });
		writeFileSync(join(agentDir, "metis-pi.toml"), 'sessionStorage = { format = "sqlite", synchronous = "normal" }\n', "utf8");
		assert.deepEqual(readSessionStorageSettings(agentDir), { format: "sqlite", synchronous: "normal" });

		const sm = SessionManager.create(wsDir, sessionsDir);
		const dbFile = sm.getSessionFile();
		assert.ok(dbFile && dbFile.endsWith(".db"), `expected .db session file via standalone SDK resolver, got ${dbFile}`);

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
		sm.appendCustomEntry("condense-meta", { archived: 1 });
		sm.appendCustomMessageEntry("notice", "Visible notice", true);
		sm.appendSessionInfo("SQLite Trial");
		assert.ok(existsSync(dbFile), ".db file must be flushed on first conversation message");

		// Collect usage while .db is STILL open (WAL active), then append another assistant message and verify cache invalidation.
		const cachePath = join(root, "usage-cache.json");
		const usageBeforeWalAppend = await collectUsageData({ sessionsDir, cachePath, agentDir });
		assert.equal(usageBeforeWalAppend.today.totals.messages, 1);
		assert.equal(usageBeforeWalAppend.today.totals.tokens.input, 120);

		sm.appendMessage({
			role: "assistant",
			api: "anthropic-messages",
			provider: "anthropic",
			model: "claude-sonnet-4",
			content: [{ type: "text", text: "Second turn still in WAL." }],
			usage: {
				input: 80,
				output: 20,
				cacheRead: 0,
				cacheWrite: 0,
				totalTokens: 100,
				cost: { input: 0.001, output: 0.001, cacheRead: 0, cacheWrite: 0, total: 0.002 },
			},
			stopReason: "stop",
			timestamp: Date.now(),
		});
		const usageAfterWalAppend = await collectUsageData({ sessionsDir, cachePath, agentDir });
		assert.equal(usageAfterWalAppend.today.totals.messages, 2, "usage cache must invalidate on WAL growth");
		assert.equal(usageAfterWalAppend.today.totals.tokens.input, 200);
		assert.equal(usageAfterWalAppend.today.totals.tokens.output, 60);

		sm.close();

		const bridge = registerGlobalSessionStoreBridge();
		assert.ok(bridge, "native SQLite session bridge must load");

		const exportedPath = join(root, "exported.jsonl");
		const expHandle = bridge.open({ path: dbFile, readOnly: true, skipQuickCheck: true });
		try {
			const count = bridge.exportJsonl(expHandle, exportedPath);
			assert.equal(count, 7);
		} finally {
			bridge.close(expHandle, false);
		}
		const exportedLines = readFileSync(exportedPath, "utf8").trim().split("\n");
		assert.equal(exportedLines.length, 7);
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
		assert.equal(dbListed.messageCount, 3, "messageCount must count type=message entries, not custom_message/branch_summary");

		const reopened = SessionManager.open(dbFile, sessionsDir);
		assert.equal(reopened.getSessionName(), "SQLite Trial");
		assert.equal(reopened.getEntries().length, 6);
		const allMeta = reopened.getEntriesMetadata();
		const customMeta = allMeta.find((e) => e.type === "custom");
		assert.equal(customMeta?.customType, "condense-meta");
		const customMsgMeta = allMeta.find((e) => e.type === "custom_message");
		assert.equal(customMsgMeta?.customType, "notice");
		assert.equal(customMsgMeta?.display, true);
		const assistantMetas = allMeta.filter((e) => e.type === "message" && e.message.role === "assistant");
		assert.equal(assistantMetas.length, 2);
		assert.equal(assistantMetas[0]?.message.provider, "anthropic");
		assert.equal(assistantMetas[0]?.message.model, "claude-sonnet-4");
		assert.equal(assistantMetas[0]?.message.usage?.input, 120);
		assert.equal(assistantMetas[0]?.message.stopReason, "stop");
		reopened.close();

		// Verify SessionManager.open hydrates rich metadata from entries.meta_extra with zero payload reads.
		const origReadEntriesBySeqs = bridge.readEntriesBySeqs;
		let payloadBatchCalls = 0;
		bridge.readEntriesBySeqs = (...args) => {
			payloadBatchCalls++;
			return origReadEntriesBySeqs(...args);
		};
		try {
			const fastReopen = SessionManager.open(dbFile, sessionsDir);
			assert.equal(payloadBatchCalls, 0, "opening v2 SQLite DB must not call readEntriesBySeqs");
			const meta = fastReopen.getEntriesMetadata();
			assert.equal(meta.length, 6);
			assert.equal(meta.find((e) => e.type === "custom")?.customType, "condense-meta");
			assert.equal(meta.find((e) => e.type === "session_info")?.name, "SQLite Trial");
			fastReopen.close();
		} finally {
			bridge.readEntriesBySeqs = origReadEntriesBySeqs;
		}

		await renameSessionFileOnDisk(dbFile, "Renamed SQLite Trial");
		const afterRename = SessionManager.open(dbFile, sessionsDir);
		assert.equal(afterRename.getSessionName(), "Renamed SQLite Trial");
		afterRename.close();

		const streamedLines = [];
		for await (const line of readSessionLines(dbFile)) streamedLines.push(line);
		assert.equal(streamedLines.length, 8);
	} finally {
		if (prevGlobalBridge === undefined) delete globalThis[GLOBAL_SESSION_STORE_BRIDGE_KEY];
		else globalThis[GLOBAL_SESSION_STORE_BRIDGE_KEY] = prevGlobalBridge;
		if (prevStorage === undefined) delete process.env["METIS_SESSION_STORAGE"];
		else process.env["METIS_SESSION_STORAGE"] = prevStorage;
		if (prevSync === undefined) delete process.env["METIS_SESSION_SQLITE_SYNC"];
		else process.env["METIS_SESSION_SQLITE_SYNC"] = prevSync;
		if (prevAgentDir === undefined) delete process.env["PI_CODING_AGENT_DIR"];
		else process.env["PI_CODING_AGENT_DIR"] = prevAgentDir;
		rmSync(root, { recursive: true, force: true });
	}
});
