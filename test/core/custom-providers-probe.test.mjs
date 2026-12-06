import test from "node:test";
import assert from "node:assert/strict";
import http from "node:http";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { applyModelMetadata, diffStoredModel, markModelEdits } from "../../src/custom-providers/metadata.ts";
import { CustomProviderSyncManager } from "../../src/custom-providers/modelsdev-sync.ts";
import { fetchModelMetadata, probeDeveloperRole } from "../../src/custom-providers/probe/index.ts";
import { authedRequest, mayForwardCredentials } from "../../src/custom-providers/probe/http.ts";
import { clearModelsDevMemoryCache, fetchModelsDevProviders } from "../../src/custom-providers/probe/modelsdev.ts";
import { CustomProviderStore } from "../../src/custom-providers/store.ts";

function makeTempDir(t) {
  const dir = mkdtempSync(join(tmpdir(), "metis-custom-probe-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

function startServer(t, handler) {
  return new Promise((resolve) => {
    const server = http.createServer(handler);
    server.listen(0, "127.0.0.1", () => {
      const addr = server.address();
      const baseUrl = `http://127.0.0.1:${addr.port}`;
      t.after(() => new Promise((done) => server.close(() => done())));
      resolve(baseUrl);
    });
  });
}

test("gateway probe merges /models, LiteLLM /model/info, and local rules with provenance priority", async (t) => {
  const dir = makeTempDir(t);
  clearModelsDevMemoryCache();
  const baseUrl = await startServer(t, (req, res) => {
    res.setHeader("content-type", "application/json");
    if (req.url === "/v1/models") {
      res.end(
        JSON.stringify({
          data: [
            { id: "gpt-5.4", context_length: 900_000, max_output_tokens: 32_000 },
            { id: "deepseek-r1" },
          ],
        }),
      );
      return;
    }
    if (req.url === "/model/info") {
      res.end(
        JSON.stringify({
          data: [
            {
              model_name: "gpt-5.4",
              model_info: {
                supports_vision: true,
                input_cost_per_token: 0.0000025,
                output_cost_per_token: 0.00001,
              },
            },
          ],
        }),
      );
      return;
    }
    res.statusCode = 404;
    res.end("{}");
  });

  const result = await fetchModelMetadata(dir, [], {
    baseUrl: `${baseUrl}/v1`,
    api: "openai-completions",
    apiKey: "sk-test",
    catalogUrl: `${baseUrl}/missing-catalog.json`,
  });

  assert.deepEqual(result.ids, ["gpt-5.4", "deepseek-r1"]);
  const gpt = result.infoById.get("gpt-5.4");
  assert.equal(gpt.contextWindow, 900_000);
  assert.equal(gpt.maxTokens, 32_000);
  assert.equal(gpt.image, true);
  assert.equal(gpt.cost.input, 2.5);
  assert.equal(gpt.cost.output, 10);
  assert.equal(gpt.provenance.contextWindow.source, "gateway");

  const r1 = result.infoById.get("deepseek-r1");
  assert.equal(r1.contextWindow, 128_000);
  assert.equal(r1.reasoning, true);
  assert.equal(r1.provenance.contextWindow.source, "rule");
});

test("cross-origin redirects withhold API keys and developer-role probe classifies responses accurately", async (t) => {
  assert.equal(mayForwardCredentials(new URL("http://api.example.com/v1"), new URL("https://api.example.com/v1")), true);
  assert.equal(mayForwardCredentials(new URL("https://api.example.com/v1"), new URL("https://evil.example.com/v1")), false);
  assert.equal(mayForwardCredentials(new URL("https://api.example.com/v1"), new URL("http://api.example.com/v1")), false);

  let receivedAuth;
  const targetUrl = await startServer(t, (req, res) => {
    receivedAuth = req.headers.authorization;
    res.statusCode = 401;
    res.end("unauthorized");
  });
  const redirectUrl = await startServer(t, (_req, res) => {
    res.statusCode = 302;
    res.setHeader("location", `${targetUrl}/models`);
    res.end();
  });

  const redirected = await authedRequest(`${redirectUrl}/models`, "sk-secret-key");
  assert.equal(receivedAuth, undefined);
  assert.equal(redirected.credentialsWithheldFrom, targetUrl);

  let mode = "reject";
  const chatBase = await startServer(t, (req, res) => {
    let raw = "";
    req.on("data", (chunk) => {
      raw += chunk;
    });
    req.on("end", () => {
      res.setHeader("content-type", "application/json");
      if (mode === "reject") {
        res.statusCode = 400;
        res.end(JSON.stringify({ error: { message: "messages[0].role 'developer' is not allowed" } }));
      } else if (mode === "retry-limit" && raw.includes('"max_tokens"')) {
        res.statusCode = 400;
        res.end(JSON.stringify({ error: { message: "Unsupported parameter: max_tokens" } }));
      } else {
        res.end(JSON.stringify({ choices: [{ message: { role: "assistant", content: "ok" } }] }));
      }
    });
  });

  assert.equal(await probeDeveloperRole(chatBase, "sk-k", ["m1"]), false);
  mode = "retry-limit";
  assert.equal(await probeDeveloperRole(chatBase, "sk-k", ["m1"]), true);
});

test("models.dev sync adds/updates/removes owned models, respects suppressed and hand-added models, and protects custom fields", async (t) => {
  const dir = makeTempDir(t);
  clearModelsDevMemoryCache();
  const store = new CustomProviderStore(dir);

  let catalogPayload = {
    acme: {
      id: "acme",
      name: "Acme AI",
      api: "https://api.acme.test/v1",
      models: {
        "m-keep": {
          id: "m-keep",
          reasoning: true,
          modalities: { input: ["text", "image"] },
          limit: { context: 200_000, output: 16_000 },
          cost: { input: 1, output: 4 },
        },
        "m-new": {
          id: "m-new",
          reasoning: false,
          modalities: { input: ["text"] },
          limit: { context: 128_000, output: 8_000 },
        },
        "m-suppressed": {
          id: "m-suppressed",
          limit: { context: 64_000, output: 4_000 },
        },
      },
    },
  };

  const catalogServer = await startServer(t, (_req, res) => {
    res.setHeader("content-type", "application/json");
    res.end(JSON.stringify(catalogPayload));
  });
  const catalogUrl = `${catalogServer}/api.json`;

  const providers = await fetchModelsDevProviders(dir, { catalogUrl });
  assert.equal(providers.get("acme")?.name, "Acme AI");

  const customModel = {
    id: "m-keep",
    input: ["text"],
    contextWindow: 99_000,
    maxTokens: 4_000,
    reasoning: true,
  };
  markModelEdits(customModel, ["contextWindow"]);

  store.saveConfig({
    providers: {
      "custom.acme": {
        baseUrl: "https://api.acme.test/v1",
        api: "openai-completions",
        models: [
          customModel,
          { id: "m-dropped", input: ["text"], contextWindow: 32_000 },
          { id: "m-manual", input: ["text"], contextWindow: 64_000 },
        ],
      },
    },
  });

  const sync = new CustomProviderSyncManager(store, { catalogUrl });
  sync.markManaged("custom.acme", "acme", ["m-keep", "m-dropped"], ["m-keep", "m-dropped", "m-suppressed"]);

  const diffBefore = diffStoredModel(customModel, (await fetchModelMetadata(dir, ["m-keep"], { catalogProviderId: "acme", catalogUrl })).infoById.get("m-keep"));
  assert.ok(!diffBefore.some((d) => d.startsWith("ctx ")), "custom-locked contextWindow must not be overwritten");
  assert.ok(diffBefore.some((d) => d.startsWith("out ")));

  const res = await sync.syncProvider("custom.acme");
  assert.deepEqual(res, { added: 1, updated: 1, removed: 1 });

  const afterModels = store.loadConfig().providers["custom.acme"].models;
  const ids = afterModels.map((m) => (typeof m === "string" ? m : m.id));
  assert.deepEqual(ids.sort(), ["m-keep", "m-manual", "m-new"]);
  const kept = afterModels.find((m) => m.id === "m-keep");
  assert.equal(kept.contextWindow, 99_000);
  assert.equal(kept.maxTokens, 16_000);
  assert.deepEqual(kept.input, ["text", "image"]);

  // Authoritative applyModelMetadata sanity check
  const freshTarget = { id: "x", contextWindow: 1000 };
  assert.equal(applyModelMetadata(freshTarget, { contextWindow: 5000, provenance: { contextWindow: { source: "gateway", infer: false } } }), 1);
  assert.equal(freshTarget.contextWindow, 5000);
});
