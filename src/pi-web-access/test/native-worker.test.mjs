import assert from "node:assert/strict";
import { spawn, spawnSync } from "node:child_process";
import { once } from "node:events";
import { mkdtemp, readdir, readFile, rm, writeFile } from "node:fs/promises";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { after, test } from "node:test";
import { stringify } from "smol-toml";
import { makePdf } from "./pdf-fixture.mjs";
import {
	checkSsrfIpWithNativeWorker,
	extractHtmlWithNativeWorker,
	extractPdfWithNativeWorker,
	fetchAndExtractWithNativeWorker,
	pingSharedWebWorker,
	resolveNativeWebWorkerBin,
	shutdownNativeWebWorker,
} from "../native-worker.ts";
import http from "node:http";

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

test("falls back lazily for HTML and reports unavailable worker for PDF when binary is missing", async () => {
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
					const article = "Lazy JS fallback preserves HTML extraction on unsupported platforms. ".repeat(14);
					const html = \`<!doctype html><html><head><title>Lazy Fallback</title></head>\`
						+ \`<body><article><h1>Lazy Fallback</h1><p>\${article}</p></article></body></html>\`;
					const htmlRes = await extractContent("https://example.com/fallback", undefined, {
						lookup: async () => [{ address: "93.184.216.34", family: 4 }],
						fetch: async () => new Response(html, { headers: { "content-type": "text/html" } }),
					});
					assert.equal(htmlRes.error, null);
					assert.equal(htmlRes.title, "Lazy Fallback");
					assert.match(htmlRes.content, /Lazy JS fallback preserves HTML extraction/);

					await assert.rejects(
						extractPDFToMarkdown(makePdf("Native PDF only"), "https://example.test/fb.pdf", {
							outputDir: ${JSON.stringify(join(root, "pdf-out"))},
						}),
						/metis_web_worker.*unavailable/i,
					);
				`,
			});
			assert.equal(child.status, 0, `binEnv=${binEnv}\n${child.stderr}`);
		}
	} finally {
		await rm(root, { recursive: true, force: true });
	}
});

test("native worker fetch_and_extract enforces SSRF, extracts HTML in Rust, and supports shared IPC", {
	skip: !nativeBin && "metis_web_worker binary not configured via METIS_WEB_WORKER_BIN",
}, async (t) => {
	const body = `<!doctype html><html><head><title>Rust HTTP</title></head><body><article><h1>Rust HTTP</h1><p>${
		"Direct ureq + rustls fetch and Markdown extraction in metis_web_worker. ".repeat(12)
	}</p></article></body></html>`;
	const server = http.createServer((_req, res) => {
		res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
		res.end(body);
	});
	await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
	t.after(() => server.close());
	const addr = server.address();
	const url = `http://127.0.0.1:${addr.port}/article`;

	await assert.rejects(
		fetchAndExtractWithNativeWorker({ url, timeoutMs: 3_000 }),
		/Blocked internal address/,
	);

	const ok = await fetchAndExtractWithNativeWorker({
		url,
		timeoutMs: 3_000,
		allowRanges: ["127.0.0.0/8"],
	});
	assert.equal(ok?.status, 200);
	assert.equal(ok?.kind, "html");
	assert.equal(ok?.title, "Rust HTTP");
	assert.equal(ok?.useful, true);
	assert.match(ok?.content ?? "", /Direct ureq \+ rustls/);

	const sockDir = await mkdtemp(join(tmpdir(), "pi-web-ipc-"));
	t.after(() => rm(sockDir, { recursive: true, force: true }));
	const endpoint = process.platform === "win32"
		? `\\\\.\\pipe\\metis-web-test-${process.pid}-${Date.now()}`
		: join(sockDir, "web.sock");
	const daemon = spawn(nativeBin, ["--serve-ipc", endpoint, "--idle-ms", "2000", "--notify-ready"], {
		stdio: ["ignore", "pipe", "ignore"],
	});
	t.after(() => { try { daemon.kill(); } catch {} });
	await new Promise((resolve, reject) => {
		let out = "";
		daemon.once("error", reject);
		daemon.stdout.on("data", (d) => {
			out += d.toString("utf8");
			if (out.includes("READY")) resolve();
		});
	});
	const ping1 = await pingSharedWebWorker(endpoint);
	const ping2 = await pingSharedWebWorker(endpoint);
	assert.ok(ping1 && ping2 && ping1.pid === ping2.pid);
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

test("extractContent uses native HTTP fetch when domainPolicy is empty and falls back to JS when rules are set", {
	skip: !nativeBin && "metis_web_worker binary not configured via METIS_WEB_WORKER_BIN",
}, async (t) => {
	const body = `<!doctype html><html><head><title>Default Native Route</title></head><body><article><h1>Default Native Route</h1><p>${
		"Native HTTP offload keeps response bodies out of Node heap when no domain policy rules apply. ".repeat(8)
	}</p></article></body></html>`;
	let serverHits = 0;
	const server = http.createServer((_req, res) => {
		serverHits += 1;
		res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
		res.end(body);
	});
	await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
	t.after(() => server.close());
	const url = `http://127.0.0.1:${server.address().port}/article`;

	const runCase = async (config) => {
		const root = await mkdtemp(join(tmpdir(), "pi-native-route-"));
		await writeFile(join(root, "metis-pi.toml"), stringify({ webAccess: config }));
		try {
			const cleanEnv = { ...process.env };
			for (const k of ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy", "ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy"]) {
				delete cleanEnv[k];
			}
			const child = spawn(process.execPath, ["--input-type=module"], {
				stdio: ["pipe", "pipe", "pipe"],
				env: {
					...cleanEnv,
					HOME: root,
					USERPROFILE: root,
					PI_CODING_AGENT_DIR: root,
					METIS_WEB_WORKER_BIN: nativeBin,
				},
			});
			let stdout = "";
			let stderr = "";
			child.stdout.on("data", (d) => { stdout += d.toString("utf8"); });
			child.stderr.on("data", (d) => { stderr += d.toString("utf8"); });
			child.stdin.end(`
				import dc from "node:diagnostics_channel";
				let undiciRequests = 0;
				dc.subscribe("undici:request:create", () => { undiciRequests += 1; });
				const { extractContent } = await import(${JSON.stringify(extractUrl)});
				const res = await extractContent(${JSON.stringify(url)});
				console.log(JSON.stringify({ title: res.title, error: res.error, undiciRequests }));
			`);
			const [status] = await once(child, "exit");
			return { status, stdout, stderr };
		} finally {
			await rm(root, { recursive: true, force: true });
		}
	};

	const openChild = await runCase({ ssrf: { allowRanges: ["127.0.0.0/8"] } });
	assert.equal(openChild.status, 0, openChild.stderr || openChild.stdout);
	const openOut = JSON.parse(openChild.stdout.trim().split("\n").pop());
	assert.equal(openOut.error, null);
	assert.equal(openOut.title, "Default Native Route");
	assert.equal(openOut.undiciRequests, 0, "default empty domainPolicy must offload HTTP fetch to metis_web_worker");
	assert.equal(serverHits, 1);

	const restrictedChild = await runCase({
		ssrf: { allowRanges: ["127.0.0.0/8"] },
		fetchContent: { domainPolicy: { allow: ["example.com"] } },
	});
	assert.equal(restrictedChild.status, 0, restrictedChild.stderr || restrictedChild.stdout);
	const restrictedOut = JSON.parse(restrictedChild.stdout.trim().split("\n").pop());
	assert.match(restrictedOut.error ?? "", /allowlist|domain|not allowed/i);
	assert.equal(serverHits, 1, "restricted domainPolicy must stay on JS path and block before contacting server");
});

test("extractContent avoids double GET for PDFs and images and keeps JS per-hop routing when env proxy is set", {
	skip: !nativeBin && "metis_web_worker binary not configured via METIS_WEB_WORKER_BIN",
}, async (t) => {
	const pdfBytes = Buffer.from(makePdf("Single-GET PDF from header"));
	// Minimal 1x1 PNG
	const pngBytes = Buffer.from(
		"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+X2dIAAAAASUVORK5CYII=",
		"base64",
	);
	const hits = { headerPdf: 0, urlPdf: 0, headerImg: 0, noProxy: 0 };
	const server = http.createServer((req, res) => {
		if (req.url === "/download") {
			hits.headerPdf += 1;
			res.writeHead(200, { "content-type": "application/pdf", "content-length": String(pdfBytes.length) });
			res.end(pdfBytes);
			return;
		}
		if (req.url === "/paper.pdf") {
			hits.urlPdf += 1;
			res.writeHead(200, { "content-type": "application/pdf", "content-length": String(pdfBytes.length) });
			res.end(pdfBytes);
			return;
		}
		if (req.url === "/photo") {
			hits.headerImg += 1;
			res.writeHead(200, { "content-type": "image/png", "content-length": String(pngBytes.length) });
			res.end(pngBytes);
			return;
		}
		hits.noProxy += 1;
		const html = `<!doctype html><html><head><title>Proxy Hop</title></head><body><article><p>${
			"Per-hop proxy selection stays on JS when env proxy and NO_PROXY are configured. ".repeat(8)
		}</p></article></body></html>`;
		res.writeHead(200, { "content-type": "text/html; charset=utf-8" });
		res.end(html);
	});
	await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
	t.after(() => server.close());
	const base = `http://127.0.0.1:${server.address().port}`;

	const runInChild = async (targetUrl, extraEnv = {}, extractOpts = {}) => {
		const root = await mkdtemp(join(tmpdir(), "pi-single-get-"));
		await writeFile(join(root, "metis-pi.toml"), stringify({
			webAccess: { ssrf: { allowRanges: ["127.0.0.0/8"] }, pdf: { provider: "unpdf" } },
		}));
		try {
			const cleanEnv = { ...process.env };
			for (const k of ["HTTP_PROXY", "HTTPS_PROXY", "http_proxy", "https_proxy", "ALL_PROXY", "all_proxy", "NO_PROXY", "no_proxy"]) {
				delete cleanEnv[k];
			}
			const child = spawn(process.execPath, ["--input-type=module"], {
				stdio: ["pipe", "pipe", "pipe"],
				env: {
					...cleanEnv,
					...extraEnv,
					HOME: root,
					USERPROFILE: root,
					PI_CODING_AGENT_DIR: root,
					METIS_WEB_WORKER_BIN: nativeBin,
				},
			});
			let stdout = "";
			let stderr = "";
			child.stdout.on("data", (d) => { stdout += d.toString("utf8"); });
			child.stderr.on("data", (d) => { stderr += d.toString("utf8"); });
			child.stdin.end(`
				import dc from "node:diagnostics_channel";
				let undiciRequests = 0;
				dc.subscribe("undici:request:create", () => { undiciRequests += 1; });
				const { extractContent } = await import(${JSON.stringify(extractUrl)});
				const res = await extractContent(${JSON.stringify(targetUrl)}, undefined, ${JSON.stringify(extractOpts)});
				console.log(JSON.stringify({
					title: res.title,
					content: res.content,
					error: res.error,
					mimeType: res.mimeType,
					undiciRequests,
				}));
			`);
			const [status] = await once(child, "exit");
			assert.equal(status, 0, stderr || stdout);
			return JSON.parse(stdout.trim().split("\n").pop());
		} finally {
			await rm(root, { recursive: true, force: true });
		}
	};

	const headerPdf = await runInChild(`${base}/download`, {}, { mode: "answer" });
	assert.equal(headerPdf.error, null);
	assert.match(headerPdf.content, /Single-GET PDF from header/);
	assert.equal(headerPdf.undiciRequests, 0, "header-determined PDF must spill from native worker without JS re-fetch");
	assert.equal(hits.headerPdf, 1, "header-determined PDF must issue exactly one GET");

	const urlPdf = await runInChild(`${base}/paper.pdf`, {}, { mode: "answer" });
	assert.equal(urlPdf.error, null);
	assert.match(urlPdf.content, /Single-GET PDF from header/);
	assert.equal(hits.urlPdf, 1, "URL-identifiable PDF must issue exactly one GET");

	const headerImg = await runInChild(`${base}/photo`, {}, { textOnly: { image: "Images disabled" } });
	assert.match(headerImg.error ?? "", /Images disabled/);
	assert.equal(headerImg.undiciRequests, 0, "gated image must return directly from native response without JS re-fetch");
	assert.equal(hits.headerImg, 1, "header-determined image must issue exactly one GET");

	const proxied = await runInChild(`${base}/page`, {
		HTTP_PROXY: "http://127.0.0.1:9",
		NO_PROXY: "127.0.0.1",
	});
	assert.equal(proxied.error, null);
	assert.equal(proxied.title, "Proxy Hop");
	assert.ok(proxied.undiciRequests >= 1, "env proxy + NO_PROXY must stay on JS per-hop proxy selection path");
	assert.equal(hits.noProxy, 1);
});

test("cancelled mid-stream native spill downloads leave no orphaned temp files (solo kill and concurrent discard)", {
	skip: !nativeBin && "metis_web_worker binary not configured via METIS_WEB_WORKER_BIN",
}, async (t) => {
	const chunk64k = Buffer.alloc(64 * 1024, 0x41);
	const pendingRes = [];
	const server = http.createServer((req, res) => {
		if (req.url === "/slow-solo") {
			res.writeHead(200, { "content-type": "image/png", "content-length": String(512 * 1024) });
			res.write(chunk64k);
			pendingRes.push(res);
			return;
		}
		if (req.url === "/slow-concurrent") {
			res.writeHead(200, { "content-type": "image/png", "content-length": String(128 * 1024) });
			res.write(chunk64k);
			setTimeout(() => {
				if (!res.destroyed) {
					res.write(chunk64k);
					res.end();
				}
			}, 250);
			return;
		}
		setTimeout(() => {
			res.writeHead(200, { "content-type": "text/plain" });
			res.end("concurrent sibling ok");
		}, 180);
	});
	await new Promise((resolve) => server.listen(0, "127.0.0.1", resolve));
	t.after(() => {
		for (const r of pendingRes) { try { r.destroy(); } catch {} }
		server.close();
	});
	const base = `http://127.0.0.1:${server.address().port}`;
	const spillTmp = await mkdtemp(join(tmpdir(), "pi-spill-cancel-"));
	t.after(() => rm(spillTmp, { recursive: true, force: true }));

	const child = spawn(process.execPath, ["--input-type=module"], {
		stdio: ["pipe", "pipe", "pipe"],
		env: {
			...process.env,
			TMPDIR: spillTmp,
			TEMP: spillTmp,
			TMP: spillTmp,
			METIS_WEB_WORKER_BIN: nativeBin,
		},
	});
	let stdout = "";
	let stderr = "";
	child.stdout.on("data", (d) => { stdout += d.toString("utf8"); });
	child.stderr.on("data", (d) => { stderr += d.toString("utf8"); });
	child.stdin.end(`
		import assert from "node:assert/strict";
		import { readdir } from "node:fs/promises";
		const {
			fetchAndExtractWithNativeWorker,
			getActiveNativeWebWorkerPid,
			shutdownNativeWebWorker,
		} = await import(${JSON.stringify(nativeWorkerUrl)});

		// Case 1: solo slow image download aborted mid-stream -> worker killed, spill deleted before reject settles.
		const c1 = new AbortController();
		const p1 = fetchAndExtractWithNativeWorker(
			{ url: ${JSON.stringify(`${base}/slow-solo`)}, allowRanges: ["127.0.0.0/8"], imageMaxBytes: 1024 * 1024 },
			{ signal: c1.signal },
		);
		await new Promise((r) => setTimeout(r, 120));
		c1.abort();
		await assert.rejects(p1, (e) => e?.name === "AbortError");
		const afterSolo = (await readdir(${JSON.stringify(spillTmp)})).filter((f) => f.startsWith("metis-web-"));
		assert.deepEqual(afterSolo, [], "solo cancel must not leave partial spill file");

		// Case 2: concurrent sibling keeps worker alive while slow download aborts -> late response spill cleaned up.
		const c2 = new AbortController();
		const pSlow = fetchAndExtractWithNativeWorker(
			{ url: ${JSON.stringify(`${base}/slow-concurrent`)}, allowRanges: ["127.0.0.0/8"], imageMaxBytes: 1024 * 1024 },
			{ signal: c2.signal },
		);
		const pSibling = fetchAndExtractWithNativeWorker(
			{ url: ${JSON.stringify(`${base}/sibling`)}, allowRanges: ["127.0.0.0/8"] },
		);
		const pidBefore = getActiveNativeWebWorkerPid();
		await new Promise((r) => setTimeout(r, 80));
		c2.abort();
		await assert.rejects(pSlow, (e) => e?.name === "AbortError");
		const sibRes = await pSibling;
		assert.equal(sibRes?.bodyText, "concurrent sibling ok");
		assert.equal(getActiveNativeWebWorkerPid(), pidBefore, "sibling must keep worker alive");
		// Wait past late response arrival (250ms) and verify discarded spill file is deleted.
		await new Promise((r) => setTimeout(r, 320));
		const afterConcurrent = (await readdir(${JSON.stringify(spillTmp)})).filter((f) => f.startsWith("metis-web-"));
		assert.deepEqual(afterConcurrent, [], "discarded concurrent response must clean up spill file");
		await shutdownNativeWebWorker();
	`);
	const [status] = await once(child, "exit");
	assert.equal(status, 0, stderr || stdout);
	const remaining = (await readdir(spillTmp)).filter((f) => f.startsWith("metis-web-"));
	assert.deepEqual(remaining, []);
});
