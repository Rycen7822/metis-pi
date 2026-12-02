import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";
import { stringify } from "smol-toml";
import { makePdf } from "./pdf-fixture.mjs";
import {
	checkSsrfIpWithNativeWorker,
	extractHtmlWithNativeWorker,
	extractPdfWithNativeWorker,
	resolveNativeWebWorkerBin,
	shutdownNativeWebWorker,
} from "../native-worker.ts";

const nativeBin = resolveNativeWebWorkerBin();
const extractUrl = new URL("../extract.ts", import.meta.url).href;
const pdfExtractUrl = new URL("../pdf-extract.ts", import.meta.url).href;
const nativeWorkerUrl = new URL("../native-worker.ts", import.meta.url).href;
const pdfFixtureUrl = new URL("./pdf-fixture.mjs", import.meta.url).href;

after(async () => {
	await shutdownNativeWebWorker();
});

test("native worker extracts HTML readability Markdown and declared links without loading JS DOM parsers", {
	skip: !nativeBin && "metis_web_worker binary not configured via METIS_WEB_WORKER_BIN",
}, () => {
	const blockDomLoader = `
		const BLOCKED = new Set(["linkedom", "@mozilla/readability", "defuddle", "defuddle/node", "turndown"]);
		export function resolve(specifier, context, nextResolve) {
			if (BLOCKED.has(specifier)) {
				throw new Error("Forbidden JS DOM parser loaded: " + specifier);
			}
			return nextResolve(specifier, context);
		}
	`;

	const child = spawnSync(process.execPath, ["--input-type=module"], {
		encoding: "utf8",
		timeout: 15_000,
		env: { ...process.env, METIS_WEB_WORKER_BIN: nativeBin },
		input: `
			import assert from "node:assert/strict";
			import { register } from "node:module";
			register("data:text/javascript," + encodeURIComponent(${JSON.stringify(blockDomLoader)}), import.meta.url);
			const { extractContent } = await import(${JSON.stringify(extractUrl)});
			const body = "Out-of-process Rust readability keeps heavy DOM parsers out of Pi's V8 heap. ".repeat(14);
			const html = \`<!doctype html><html><head>
				<title>Rust Offload &amp; Benchmarks</title>
				<link rel="service-doc" href="/docs/api" type="text/html">
			</head><body>
				<nav><a href="/">Home</a></nav>
				<aside><p>Sidebar promo</p></aside>
				<main><article>
					<h1>Rust Offload Overview</h1>
					<p>\${body}</p>
					<p>See <a href="/guide/setup">setup guide</a> and <code>metis_web_worker</code>.</p>
					<pre><code class="language-rust">fn run() {}</code></pre>
					<table><thead><tr><th>Metric</th><th>Value</th></tr></thead><tbody><tr><td>Heap</td><td>Low</td></tr></tbody></table>
				</article></main>
				<footer>Copyright 2026</footer>
			</body></html>\`;
			const result = await extractContent("https://example.com/blog/offload", undefined, {
				lookup: async () => [{ address: "93.184.216.34", family: 4 }],
				fetch: async () => new Response(html, {
					status: 200,
					headers: {
						"content-type": "text/html; charset=utf-8",
						link: '</openapi.json>; rel="service-desc"; type="application/json"',
					},
				}),
			});
			assert.equal(result.error, null);
			assert.equal(result.title, "Rust Offload & Benchmarks");
			assert.match(result.content, /# Rust Offload Overview/);
			assert.match(result.content, /\\[setup guide\\]\\(https:\\/\\/example\\.com\\/guide\\/setup\\)/);
			assert.match(result.content, /\`\`\`rust\\nfn run\\(\\) \\{\\}\\n\`\`\`/);
			assert.match(result.content, /\\| Metric \\| Value \\|/);
			assert.match(result.content, /https:\\/\\/example\\.com\\/openapi\\.json/);
			assert.match(result.content, /https:\\/\\/example\\.com\\/docs\\/api/);
			assert.doesNotMatch(result.content, /Sidebar promo/);
			assert.doesNotMatch(result.content, /Copyright 2026/);
		`,
	});

	assert.equal(child.status, 0, child.stderr || child.stdout);
});

test("native worker extracts local PDFs without loading unpdf or pdf.js", {
	skip: !nativeBin && "metis_web_worker binary not configured via METIS_WEB_WORKER_BIN",
}, async () => {
	const root = await mkdtemp(join(tmpdir(), "pi-native-pdf-"));
	await writeFile(join(root, "metis-pi.toml"), stringify({ webAccess: { pdf: { provider: "unpdf" } } }));
	const blockUnpdfLoader = `
		export function resolve(specifier, context, nextResolve) {
			if (specifier === "unpdf" || specifier === "unpdf/pdfjs") {
				throw new Error("Forbidden unpdf loaded: " + specifier);
			}
			return nextResolve(specifier, context);
		}
	`;

	try {
		const child = spawnSync(process.execPath, ["--input-type=module"], {
			encoding: "utf8",
			timeout: 15_000,
			env: {
				...process.env,
				HOME: root,
				USERPROFILE: root,
				PI_CODING_AGENT_DIR: root,
				METIS_WEB_WORKER_BIN: nativeBin,
			},
			input: `
				import assert from "node:assert/strict";
				import { readFile } from "node:fs/promises";
				import { join } from "node:path";
				import { register } from "node:module";
				register("data:text/javascript," + encodeURIComponent(${JSON.stringify(blockUnpdfLoader)}), import.meta.url);
				const { makePdf } = await import(${JSON.stringify(pdfFixtureUrl)});
				const { extractPDFToMarkdown } = await import(${JSON.stringify(pdfExtractUrl)});
				const outputDir = join(${JSON.stringify(root)}, "out");
				const result = await extractPDFToMarkdown(
					makePdf("Rust PDF Worker\\nLine two (escaped)"),
					"https://example.test/paper.pdf",
					{ outputDir },
				);
				assert.equal(result.pages, 1);
				assert.match(result.content, /Rust PDF Worker/);
				assert.match(result.content, /Line two \\(escaped\\)/);
				assert.equal(await readFile(result.outputPath, "utf8"), result.content);
			`,
		});
		assert.equal(child.status, 0, child.stderr || child.stdout);
	} finally {
		await rm(root, { recursive: true, force: true });
	}
});

test("native worker checks SSRF IPs and marks unsupported PDFs cleanly for fallback", {
	skip: !nativeBin && "metis_web_worker binary not configured via METIS_WEB_WORKER_BIN",
}, async () => {
	const blocked = await checkSsrfIpWithNativeWorker("198.18.0.5");
	assert.equal(blocked?.allowed, false);
	assert.equal(blocked?.fakeIpHint, true);

	const allowed = await checkSsrfIpWithNativeWorker("198.18.0.5", ["198.18.0.0/15"]);
	assert.equal(allowed?.allowed, true);

	const publicV6 = await checkSsrfIpWithNativeWorker("[2606:2800:220:1:248:1893:25c8:1946]");
	assert.equal(publicV6?.allowed, true);
	assert.equal(publicV6?.family, 6);

	const encryptedPdf = new TextEncoder().encode(
		"%PDF-1.4\n1 0 obj\n<< /Type /Catalog >>\nendobj\ntrailer\n<< /Root 1 0 R /Encrypt << /V 2 >> >>\n%%EOF\n",
	).buffer;
	const pdfRes = await extractPdfWithNativeWorker(encryptedPdf, 10);
	assert.equal(pdfRes?.supported, false);

	const shortHtml = await extractHtmlWithNativeWorker(
		"<html><head><title>Stub</title></head><body><p>Loading...</p></body></html>",
		"https://example.com/stub",
	);
	assert.equal(shortHtml?.useful, false);
});

test("native worker exits cleanly on idle timeout and does not keep parent Node process alive", {
	skip: !nativeBin && "metis_web_worker binary not configured via METIS_WEB_WORKER_BIN",
}, async () => {
	// 1. Direct worker --idle-ms auto-exit with stdin kept open (event-driven, zero polling).
	const worker = spawn(nativeBin, ["--idle-ms", "120"], { stdio: ["pipe", "pipe", "pipe"] });
	let stdout = "";
	const firstLine = new Promise((resolve, reject) => {
		worker.once("error", reject);
		worker.stdout.on("data", (chunk) => {
			stdout += chunk.toString("utf8");
			const nl = stdout.indexOf("\n");
			if (nl >= 0) resolve(stdout.slice(0, nl));
		});
	});
	worker.stdin.write(`${JSON.stringify({ id: 1, op: "ping" })}\n`);
	const pong = JSON.parse(await firstLine);
	assert.equal(pong.ok, true);
	assert.equal(pong.result.pong, true);

	const [code] = await once(worker, "exit");
	assert.equal(code, 0);

	// 2. Parent Node exits promptly even with default 60s idle timeout because handles are unref'd.
	const startedAt = Date.now();
	const child = spawnSync(process.execPath, ["--input-type=module"], {
		encoding: "utf8",
		timeout: 5_000,
		env: { ...process.env, METIS_WEB_WORKER_BIN: nativeBin },
		input: `
			import assert from "node:assert/strict";
			const { extractHtmlWithNativeWorker } = await import(${JSON.stringify(nativeWorkerUrl)});
			const res = await extractHtmlWithNativeWorker(
				"<html><head><title>Fast exit</title></head><body><article>" + "Word ".repeat(200) + "</article></body></html>",
				"https://example.com/fast-exit",
			);
			assert.equal(res?.useful, true);
		`,
	});
	assert.equal(child.status, 0, child.stderr);
	assert.ok(Date.now() - startedAt < 4_500, "parent hung waiting for idle worker");
});

test("falls back cleanly to JS extraction when worker binary is unavailable or fails", async () => {
	const root = await mkdtemp(join(tmpdir(), "pi-native-fallback-"));
	const brokenBin = join(root, "broken-worker");
	await writeFile(brokenBin, "#!/bin/sh\necho 'not-json'\nexit 1\n", { mode: 0o755 });

	try {
		for (const binEnv of ["", join(root, "missing-worker"), brokenBin]) {
			const child = spawnSync(process.execPath, ["--input-type=module"], {
				encoding: "utf8",
				timeout: 15_000,
				env: {
					...process.env,
					HOME: root,
					USERPROFILE: root,
					PI_CODING_AGENT_DIR: root,
					METIS_WEB_WORKER_BIN: binEnv,
				},
				input: `
					import assert from "node:assert/strict";
					const { extractContent } = await import(${JSON.stringify(extractUrl)});
					const { extractPDFToMarkdown } = await import(${JSON.stringify(pdfExtractUrl)});
					const { makePdf } = await import(${JSON.stringify(pdfFixtureUrl)});
					const article = "Fallback JavaScript extraction continues to work seamlessly when native worker is absent. ".repeat(14);
					const html = \`<!doctype html><html><head><title>Fallback HTML</title></head>\`
						+ \`<body><article><h1>Fallback HTML</h1><p>\${article}</p></article></body></html>\`;
					const htmlRes = await extractContent("https://example.com/fallback", undefined, {
						lookup: async () => [{ address: "93.184.216.34", family: 4 }],
						fetch: async () => new Response(html, { headers: { "content-type": "text/html" } }),
					});
					assert.equal(htmlRes.error, null);
					assert.match(htmlRes.content, /Fallback JavaScript extraction/);

					const pdfRes = await extractPDFToMarkdown(makePdf("Fallback PDF text"), "https://example.test/fb.pdf", {
						outputDir: ${JSON.stringify(join(root, "pdf-out"))},
					});
					assert.match(pdfRes.content, /Fallback PDF text/);
				`,
			});
			assert.equal(child.status, 0, `binEnv=${binEnv}\n${child.stderr}`);
		}
	} finally {
		await rm(root, { recursive: true, force: true });
	}
});

test("AbortSignal cancels stalled native worker requests cleanly", {
	skip: process.platform === "win32",
}, async () => {
	const root = await mkdtemp(join(tmpdir(), "pi-native-abort-"));
	const hangBin = join(root, "hang-worker");
	// Reads stdin line and intentionally never responds until killed/EOF.
	await writeFile(
		hangBin,
		`#!${process.execPath}\nprocess.stdin.resume();\nsetInterval(() => {}, 60_000);\n`,
		{ mode: 0o755 },
	);

	try {
		const child = spawnSync(process.execPath, ["--input-type=module"], {
			encoding: "utf8",
			timeout: 10_000,
			env: { ...process.env, METIS_WEB_WORKER_BIN: hangBin },
			input: `
				import assert from "node:assert/strict";
				const { extractHtmlWithNativeWorker } = await import(${JSON.stringify(nativeWorkerUrl)});
				const controller = new AbortController();
				setTimeout(() => controller.abort(), 50);
				await assert.rejects(
					extractHtmlWithNativeWorker("<html><body><p>slow</p></body></html>", "https://example.com/slow", {
						signal: controller.signal,
					}),
					(err) => err?.name === "AbortError",
				);
			`,
		});
		assert.equal(child.status, 0, child.stderr);
	} finally {
		await rm(root, { recursive: true, force: true });
	}
});
