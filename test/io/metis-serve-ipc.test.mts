import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { createRequire } from "node:module";
import { existsSync, unlinkSync, writeFileSync } from "node:fs";
import net from "node:net";
import { join } from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";
import { Worker } from "node:worker_threads";
import { Tiktoken } from "tiktoken/lite";
import {
	execHelperSyncJson,
	NativeHelperClient,
	resolveServeIpcBinary,
	toWellFormedUtf8,
	type SyncJsonResult,
} from "../../src/native-helper/client.ts";
import {
	parseBashPlainCommands,
	tryParseWordOnlyCommandsSequence,
} from "../../src/execution/shell/bash.ts";
import { queryInputBudget } from "../../src/pi-session-recall/input-budget.ts";
import {
	buildDiffRows,
	buildDiffRowsAsync,
	computeWriteDiff,
	computeWriteDiffFileAsync,
	snapshotFile,
} from "../../src/file-changes/diff.ts";
import { committedRepository, git, refreshAndExpectSample, trackedRepo } from "../helpers/git.mts";
import { temporaryDirectory } from "../helpers/temp-dir.mjs";

const require = createRequire(import.meta.url);

function helperBinaryOrSkip(t: test.TestContext): string | undefined {
	const bin = resolveServeIpcBinary();
	if (!bin) {
		t.skip("metis_serve_ipc binary not available (set METIS_SERVE_IPC_BIN to run differential tests)");
		return undefined;
	}
	return bin;
}

const TOKEN_CORPUS = [
	"",
	"hello world",
	"The quick brown fox jumps over the lazy dog. Don't, I'll, WE'VE, can't, O'Reilly's!",
	"   \n\n  \t  \r\n   ",
	"0 1 12 123 1234 1234567890 3.1415926535",
	"工具栏：切换前先通知雨燕组。日本語のテストと한국어 문자열입니다。",
	"Emoji & surrogate pairs: 𠮷 🙂 👨‍👩‍👧‍👦 🚀 ✨ 🇺🇸",
	"Lone surrogate: a\uD800b and \uDFFF end",
	"<|endoftext|> ordinary <|endofprompt|> <|fim_prefix|> <|fim_middle|> <|fim_suffix|>",
	JSON.stringify({
		role: "toolResult",
		toolCallId: "call_123",
		toolName: "bash",
		content: [{ type: "text", text: "fn main() { println!(\"hello\\nworld\"); }\n" }],
		isError: false,
	}),
	"export async function run(x: number): Promise<string[]> {\n\treturn [String(x ?? 0), `val=${x}`];\n}\n".repeat(40),
	("Mixed long document with ASCII, 中文, emoji 🙂, numbers 987654, and   spaces.\n").repeat(300),
];

for (const encoderName of ["o200k_base", "cl100k_base"] as const) {
	test(`metis_serve_ipc BPE matches tiktoken bit-for-bit for ${encoderName}`, async (t) => {
		const bin = helperBinaryOrSkip(t);
		if (!bin) return;

		const encoderPath = require.resolve(`tiktoken/encoders/${encoderName}.json`);
		const ranks = require(encoderPath) as {
			bpe_ranks: string;
			special_tokens: Record<string, number>;
			pat_str: string;
		};
		const ref = new Tiktoken(ranks.bpe_ranks, ranks.special_tokens, ranks.pat_str);
		const client = new NativeHelperClient({ binaryPath: bin });
		t.after(async () => {
			ref.free();
			await client.dispose();
		});

		const expectedCounts = TOKEN_CORPUS.map((text) => ref.encode(text, [], []).length);
		const expectedTotal = expectedCounts.reduce((a, b) => a + b, 0);

		const response = await client.request<{ total: number; counts: number[] }>("token_count", {
			encoder_path: encoderPath,
			texts: TOKEN_CORPUS.map(toWellFormedUtf8),
		});
		assert.deepEqual(response.counts, expectedCounts);
		assert.equal(response.total, expectedTotal);

		// One-shot --token-count CLI parity
		const cli = execHelperSyncJson<{ total: number; counts: number[] }>(
			["--token-count", encoderPath],
			JSON.stringify({ texts: TOKEN_CORPUS.slice(0, 8).map(toWellFormedUtf8) }),
			{ binaryPath: bin },
		);
		assert.equal(cli.ok, true);
		if (cli.ok) {
			assert.deepEqual(cli.value.counts, expectedCounts.slice(0, 8));
		}

		// stop_after stops early once cumulative total exceeds stop_after
		const stopAt = expectedCounts[0]! + expectedCounts[1]! + expectedCounts[2]!;
		const stopped = await client.request<{ total: number; counts: number[] }>("token_count", {
			encoder_path: encoderPath,
			texts: TOKEN_CORPUS.map(toWellFormedUtf8),
			stop_after: stopAt,
		});
		assert.ok(stopped.total > stopAt);
		assert.ok(stopped.counts.length < TOKEN_CORPUS.length);

		// MAX_BPE_RUN = 8192 UTF-8 byte upper-bound guard
		const giantRun = "界".repeat(9000);
		const bounded = await client.request<{ total: number; counts: number[] }>("token_count", {
			encoder_path: encoderPath,
			texts: [giantRun],
			max_bpe_run: 8192,
		});
		assert.equal(bounded.total, Buffer.byteLength(giantRun, "utf8"));

		// token_compare delta & absolute parity (including multiplicity cancellation)
		const before = [TOKEN_CORPUS[1]!, TOKEN_CORPUS[1]!, TOKEN_CORPUS[5]!, TOKEN_CORPUS[6]!];
		const after = [TOKEN_CORPUS[1]!, TOKEN_CORPUS[9]!];
		const expectedBefore = before.reduce((s, txt) => s + ref.encode(txt, [], []).length, 0);
		const expectedAfter = after.reduce((s, txt) => s + ref.encode(txt, [], []).length, 0);

		const diffOnly = await client.request<{ delta: number; before?: number; after?: number }>("token_compare", {
			encoder_path: encoderPath,
			before: before.map(toWellFormedUtf8),
			after: after.map(toWellFormedUtf8),
			absolute: false,
		});
		assert.equal(diffOnly.delta, expectedBefore - expectedAfter);
		assert.equal(diffOnly.before, undefined);
		assert.equal(diffOnly.after, undefined);

		const abs = await client.request<{ delta: number; before?: number; after?: number }>("token_compare", {
			encoder_path: encoderPath,
			before: before.map(toWellFormedUtf8),
			after: after.map(toWellFormedUtf8),
			absolute: true,
		});
		assert.equal(abs.before, expectedBefore);
		assert.equal(abs.after, expectedAfter);
		assert.equal(abs.delta, expectedBefore - expectedAfter);
	});
}

test("metis_serve_ipc bash parser matches web-tree-sitter WASM across accepted and rejected constructs", async (t) => {
	const bin = helperBinaryOrSkip(t);
	if (!bin) return;

	const { Language, Parser } = await import("web-tree-sitter");
	await Parser.init();
	const wasmPath = fileURLToPath(
		new URL("../../vendor/tree-sitter-bash/tree-sitter-bash.wasm", import.meta.url),
	);
	const language = await Language.load(wasmPath);
	const refParser = new Parser();
	refParser.setLanguage(language);

	const client = new NativeHelperClient({ binaryPath: bin });
	t.after(async () => {
		refParser.delete();
		await client.dispose();
	});

	const scripts = [
		// Accepted plain commands, connectors, quotes, numbers, concatenations
		"",
		"   \n  ",
		"ls -la",
		"git status -sb",
		"cd src && ls -la || echo 'fallback'; cat \"a b\" | head -n 20",
		"rg --glob='*.ts' \"foo\"bar/baz",
		"echo '' \"\" 'a'\"b\"c123",
		"printf '%s\\n' \"hello world\" 42",
		"rg \"a\\\"b\" 'c\\d' foo\\ bar",
		"sed -n '1,20p' src/main.ts | nl -ba",
		// Rejected constructs
		"echo hi > out.txt",
		"cat < in.txt",
		"cmd 2>&1",
		"cat <<'EOF'\nhello\nEOF",
		"echo $HOME",
		"echo ${PATH}",
		"echo \"hello $USER\"",
		"echo $(pwd)",
		"echo `pwd`",
		"(cd src && ls)",
		"{ echo a; echo b; }",
		"FOO=bar ls",
		"if true; then echo ok; fi",
		"for x in a b; do echo $x; done",
		"sleep 1 &",
		"\"ls\" -la",
		"'ls' -la",
		"echo 'unterminated",
		"ls &&",
	];

	for (const script of scripts) {
		const tree = refParser.parse(script);
		const expected = tree ? tryParseWordOnlyCommandsSequence(tree) : undefined;
		tree?.delete();

		const rpc = await client.request<{ commands: string[][] | null }>("parse_bash", { script });
		const fromRpc = rpc.commands ?? undefined;
		assert.deepEqual(fromRpc, expected, `NDJSON parse_bash mismatch for: ${JSON.stringify(script)}`);

		const cli: SyncJsonResult<string[][] | null> = execHelperSyncJson<string[][] | null>(
			["--parse-bash"],
			script,
			{ binaryPath: bin },
		);
		assert.equal(cli.ok, true, `--parse-bash failed for: ${JSON.stringify(script)}`);
		if (cli.ok) {
			assert.deepEqual(cli.value ?? undefined, expected, `CLI --parse-bash mismatch for: ${JSON.stringify(script)}`);
		}

		const cachedFirst = parseBashPlainCommands(script);
		assert.deepEqual(cachedFirst, expected, `parseBashPlainCommands mismatch for: ${JSON.stringify(script)}`);
		// Mutating returned array must not corrupt the LRU cache
		if (cachedFirst?.[0]) cachedFirst[0].push("MUTATED");
		assert.deepEqual(parseBashPlainCommands(script), expected, `LRU cache isolation failed for: ${JSON.stringify(script)}`);
	}
});

test("metis_serve_ipc git_exec matches git, enforces timeout/max_buffer, and never blocks tokenization", async (t) => {
	const bin = helperBinaryOrSkip(t);
	if (!bin) return;

	const client = new NativeHelperClient({ binaryPath: bin });
	t.after(() => client.dispose());

	// 1. Unborn repo -> exit code 1, empty stdout
	const unborn = temporaryDirectory(t, "metis-helper-unborn-");
	git(unborn, "init", "-q");
	const unbornHead = await client.request<{ ok: boolean; stdout: string; code: number | null }>("git_exec", {
		args: ["rev-parse", "--verify", "--quiet", "HEAD"],
		cwd: unborn,
		timeout_ms: 5_000,
		max_buffer: 1024 * 1024,
	});
	assert.deepEqual(unbornHead, { ok: false, stdout: "", code: 1 });

	// 2. Committed repo + diff + custom env
	const repo = committedRepository(t, { "a.txt": "one\ntwo\n" });
	writeFileSync(join(repo, "a.txt"), "one\ntwo\nthree\n");
	const rev = await client.request<{ ok: boolean; stdout: string; code: number | null }>("git_exec", {
		args: ["rev-parse", "--verify", "--quiet", "HEAD"],
		cwd: repo,
		timeout_ms: 5_000,
		max_buffer: 1024 * 1024,
	});
	assert.equal(rev.ok, true);
	assert.equal(rev.code, 0);
	assert.match(rev.stdout.trim(), /^[0-9a-f]{40}$/);

	const diff = await client.request<{ ok: boolean; stdout: string; code: number | null }>("git_exec", {
		args: ["diff", "--numstat", "-z", "--no-ext-diff", "--no-textconv", rev.stdout.trim()],
		cwd: repo,
		timeout_ms: 5_000,
		max_buffer: 1024 * 1024,
	});
	assert.equal(diff.ok, true);
	assert.equal(diff.stdout, "1\t0\ta.txt\0");

	// 3. max_buffer overflow kills command cleanly
	const overflow = await client.request<{ ok: boolean; stdout: string; code: number | null }>("git_exec", {
		args: ["--version"],
		cwd: repo,
		timeout_ms: 5_000,
		max_buffer: 4,
	});
	assert.deepEqual(overflow, { ok: false, stdout: "", code: null });

	// 4. Hard timeout kills sleeping git process
	const timeoutStart = Date.now();
	const timedOut = await client.request<{ ok: boolean; stdout: string; code: number | null }>("git_exec", {
		args: ["-c", "alias.hang=!sleep 5", "hang"],
		cwd: repo,
		timeout_ms: 150,
		max_buffer: 1024,
	});
	assert.deepEqual(timedOut, { ok: false, stdout: "", code: null });
	assert.ok(Date.now() - timeoutStart < 2_000, "timeout must kill git promptly");

	// 5. Slow git_exec runs on worker thread and does not block token_count
	const encoderPath = require.resolve("tiktoken/encoders/o200k_base.json");
	// Warm encoder first so timing reflects concurrency, not cold load
	await client.request("token_count", { encoder_path: encoderPath, texts: ["warm"] });

	const order: string[] = [];
	const slowGit = client.request<{ ok: boolean; stdout: string; code: number | null }>("git_exec", {
		args: ["-c", "alias.slow=!sleep 0.4", "slow"],
		cwd: repo,
		timeout_ms: 5_000,
		max_buffer: 1024,
	}).then((res) => {
		order.push("git");
		return res;
	});
	const fastToken = client.request<{ total: number; counts: number[] }>("token_count", {
		encoder_path: encoderPath,
		texts: ["concurrent token count must not wait for slow git"],
	}).then((res) => {
		order.push("token");
		return res;
	});

	const [tokRes, gitRes] = await Promise.all([fastToken, slowGit]);
	assert.ok(tokRes.total > 0);
	assert.equal(gitRes.ok, true);
	assert.deepEqual(order, ["token", "git"], "token_count must finish before slow git_exec");
});

test("git tracker and recall input-budget use metis_serve_ipc without spawning worker_threads", async (t) => {
	const bin = helperBinaryOrSkip(t);
	if (!bin) return;

	let workerMessages = 0;
	const origPost = Worker.prototype.postMessage;
	t.mock.method(Worker.prototype, "postMessage", function (this: Worker, ...args: unknown[]) {
		workerMessages += 1;
		return Reflect.apply(origPost, this, args);
	});

	const dir = committedRepository(t, { "a.txt": "one\n" });
	writeFileSync(join(dir, "a.txt"), "one\ntwo\n");
	const tracker = trackedRepo(t, dir);
	await refreshAndExpectSample(tracker, 1, 0, 1);
	await tracker.dispose();
	assert.equal(workerMessages, 0, "git tracker must use metis_serve_ipc instead of Worker");

	const budget = await queryInputBudget(
		{
			id: "gpt-4o-2024-08-06",
			name: "gpt-4o",
			provider: "openai",
			api: "openai-responses",
			baseUrl: "http://127.0.0.1:1",
			contextWindow: 4096,
			maxTokens: 1024,
			reasoning: false,
			input: ["text"],
			cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0 },
		},
		"You are helpful.",
		1000,
	);
	try {
		assert.equal(budget.name, "o200k_base");
		const measured = await budget.measure("[User]: hello\n\n[Assistant]: 工具栏切换");
		assert.ok(measured > 0 && measured < 100);
	} finally {
		await budget.close?.();
	}
	assert.equal(workerMessages, 0);
});

test("metis_serve_ipc shared IPC daemon serves multiple clients on one process and exits on idle", async (t) => {
	const bin = helperBinaryOrSkip(t);
	if (!bin) return;

	const dir = temporaryDirectory(t, "metis-helper-ipc-");
	const endpoint =
		process.platform === "win32"
			? `\\\\.\\pipe\\metis-helper-test-${process.pid}-${Date.now()}`
			: join(dir, "helper.sock");

	const clientA = new NativeHelperClient({ binaryPath: bin, ipcEndpoint: endpoint, daemonIdleMs: 300 });
	const clientB = new NativeHelperClient({ binaryPath: bin, ipcEndpoint: endpoint, daemonIdleMs: 300 });
	t.after(async () => {
		await clientA.dispose();
		await clientB.dispose();
	});

	const pingA = await clientA.request<{ ok: boolean; pid: number }>("ping");
	const pingB = await clientB.request<{ ok: boolean; pid: number }>("ping");
	assert.equal(pingA.ok, true);
	assert.equal(pingB.ok, true);
	assert.equal(pingA.pid, pingB.pid, "both clients must share the same daemon process");

	// Disposing clientA must keep the daemon alive for clientB.
	await clientA.dispose();
	const bashRes = await clientB.request<{ commands: string[][] | null }>("parse_bash", {
		script: "git status -sb",
	});
	assert.deepEqual(bashRes.commands, [["git", "status", "-sb"]]);

	// Disposing the last client lets the daemon exit cleanly after daemonIdleMs.
	await clientB.dispose();
	const deadline = Date.now() + 4_000;
	let exited = false;
	while (Date.now() < deadline) {
		try {
			process.kill(pingA.pid, 0);
		} catch {
			exited = true;
			break;
		}
		await new Promise((resolve) => setTimeout(resolve, 50));
	}
	assert.equal(exited, true, `shared IPC daemon pid=${pingA.pid} did not exit after idle timeout`);
	if (process.platform !== "win32") {
		assert.equal(existsSync(endpoint), false, "UDS socket file must be removed on idle shutdown");
	}
});

test("metis_serve_ipc write_diff matches JS Myers diff across edits, CRLF, separators, and files", async (t) => {
	const bin = helperBinaryOrSkip(t);
	if (!bin) return;

	const pairs: Array<[string, string]> = [
		["a\nb\nc\n", "a\nB\nc\n"],
		["1\r\n2\r\n3\r\n4\r\n5\r\n6\r\n7\r\n8\r\n9\r\n10\r\n", "1\nX\n3\n4\n5\n6\n7\n8\n9\nY\n"],
		["only-old-1\nonly-old-2\n", "only-new-1\nonly-new-2\nonly-new-3\n"],
		["same\n", "same\n"],
		["", "line1\nline2\n"],
	];
	for (const [before, after] of pairs) {
		const expected = buildDiffRows(before, after);
		const actual = await buildDiffRowsAsync(before, after);
		assert.deepEqual(actual, expected);
	}

	const dir = temporaryDirectory(t, "metis-helper-diff-");
	const filePath = join(dir, "sample.txt");
	writeFileSync(filePath, "alpha\nbeta\ngamma\n");
	const pre = snapshotFile(filePath);
	const nextContent = "alpha\nbeta-updated\ngamma\ndelta\n";
	writeFileSync(filePath, nextContent);
	const post = snapshotFile(filePath);
	const expectedDiff = computeWriteDiff(pre, post, nextContent);
	const actualDiff = await computeWriteDiffFileAsync(pre, filePath, nextContent, false);
	assert.deepEqual(actualDiff, expectedDiff);
});

test("metis_serve_ipc idle shutdown preserves a successor daemon's Unix socket (inode check)", async (t) => {
	if (process.platform === "win32") {
		t.skip("Unix domain socket inode check is Unix-only");
		return;
	}
	const bin = helperBinaryOrSkip(t);
	if (!bin) return;
	const dir = temporaryDirectory(t, "metis-helper-inode-");
	const sockPath = join(dir, "serve.sock");
	const d1 = spawn(bin, ["--listen", sockPath, "--idle-ms", "200", "--notify-ready"], {
		stdio: ["ignore", "pipe", "pipe"],
	});
	t.after(() => {
		try {
			d1.kill("SIGKILL");
		} catch {}
	});
	await new Promise<void>((resolve, reject) => {
		let buf = "";
		const timer = setTimeout(() => reject(new Error("d1 READY timeout")), 5_000);
		d1.stdout?.on("data", (chunk: Buffer) => {
			buf += chunk.toString();
			if (buf.includes("READY")) {
				clearTimeout(timer);
				resolve();
			}
		});
		d1.once("exit", (code) => {
			clearTimeout(timer);
			reject(new Error(`d1 exited early: ${code}`));
		});
	});
	unlinkSync(sockPath);
	const successor = net.createServer();
	t.after(() => {
		try {
			successor.close();
		} catch {}
	});
	await new Promise<void>((resolve, reject) => {
		successor.once("error", reject);
		successor.listen(sockPath, resolve);
	});
	await new Promise<void>((resolve) => d1.once("exit", () => resolve()));
	assert.equal(existsSync(sockPath), true, "exiting daemon must not unlink a newer socket with a different inode");
});
