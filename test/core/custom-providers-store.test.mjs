import test from "node:test";
import assert from "node:assert/strict";
import { mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describeApiKey, parseApiKeyInput, resolveApiKeyForProbe, serializeApiKey } from "../../src/custom-providers/api-key.ts";
import { readCustomProvidersSettings } from "../../src/custom-providers/config.ts";
import { applyReasoning, buildModelEntry, normalizeModelLimits, readModelOptions } from "../../src/custom-providers/model-entry.ts";
import { CustomProviderRegistrar } from "../../src/custom-providers/registration.ts";
import { CustomProviderStore, ensureCustomId } from "../../src/custom-providers/store.ts";
import { normalizeBaseUrl, suggestProviderId } from "../../src/custom-providers/url.ts";

function makeTempDir(t) {
  const dir = mkdtempSync(join(tmpdir(), "metis-custom-providers-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

test("store normalizes legacy custom- ids, strips inline apiKey to 0600 auth file, and imports legacy models.json selectively", (t) => {
  const dir = makeTempDir(t);
  const store = new CustomProviderStore(dir);

  assert.equal(ensureCustomId("relay"), "custom.relay");
  assert.equal(ensureCustomId("custom-relay"), "custom.relay");
  assert.equal(ensureCustomId("custom.relay"), "custom.relay");

  writeFileSync(
    store.paths.storePath,
    JSON.stringify({
      providers: {
        "custom-old": { baseUrl: "https://old.example/v1", api: "openai-completions", models: [{ id: "m1" }] },
      },
    }),
  );
  writeFileSync(store.paths.authPath, JSON.stringify({ "custom-old": { type: "api_key", key: "sk-old-123456789" } }));
  assert.equal(store.normalizeStoreIds(), true);
  assert.ok(store.loadConfig().providers["custom.old"]);
  assert.equal(store.storedApiKey("custom.old"), "sk-old-123456789");

  const config = store.loadConfig();
  config.providers["custom.inline"] = {
    baseUrl: "https://inline.example/v1",
    api: "openai-completions",
    apiKey: "sk-inline-secret-9999",
    models: [{ id: "gpt-test" }],
  };
  store.saveConfig(config);
  assert.equal(store.loadConfig().providers["custom.inline"].apiKey, undefined);
  assert.equal(store.storedApiKey("custom.inline"), "sk-inline-secret-9999");
  if (process.platform !== "win32") {
    assert.equal(statSync(store.paths.authPath).mode & 0o777, 0o600);
  }

  writeFileSync(
    store.paths.piModelsPath,
    JSON.stringify({
      providers: {
        old: { baseUrl: "https://dup.example/v1", models: [{ id: "dup" }] },
        keepme: { baseUrl: "https://keep.example/v1", models: [{ id: "k1" }] },
        moveme: { baseUrl: "https://move.example/v1", api: "anthropic-messages", models: [{ id: "c1" }] },
      },
    }),
  );
  writeFileSync(
    store.paths.piAuthPath,
    JSON.stringify({
      moveme: { type: "api_key", key: "$MOVE_KEY" },
      keepme: { type: "api_key", key: "$KEEP_KEY" },
    }),
  );

  const imported = store.importLegacyProviders(["old", "moveme"]);
  assert.deepEqual(imported, { imported: ["custom.moveme"], skipped: ["old"] });
  assert.equal(store.storedApiKey("custom.moveme"), "$MOVE_KEY");
  const piModelsAfter = JSON.parse(readFileSync(store.paths.piModelsPath, "utf8"));
  assert.ok(piModelsAfter.providers.keepme);
  assert.ok(piModelsAfter.providers.old);
  assert.equal(piModelsAfter.providers.moveme, undefined);
  const piAuthAfter = JSON.parse(readFileSync(store.paths.piAuthPath, "utf8"));
  assert.ok(piAuthAfter.keepme);
  assert.equal(piAuthAfter.moveme, undefined);
});

test("registrar pushes live Pi 1.8.0 registrations and unregisters deleted providers", (t) => {
  const dir = makeTempDir(t);
  const store = new CustomProviderStore(dir);
  const registered = new Map();
  const unregistered = [];
  const registrar = new CustomProviderRegistrar(store, {
    registerProvider(nameOrProvider, config) {
      if (typeof nameOrProvider === "string") registered.set(nameOrProvider, config);
    },
    unregisterProvider(name) {
      unregistered.push(name);
      registered.delete(name);
    },
  });

  store.saveConfig({
    providers: {
      "custom.demo": {
        baseUrl: "https://api.demo.test/v1",
        api: "openai-responses",
        compat: { supportsDeveloperRole: true },
        models: [buildModelEntry("m-think", { reasoning: "xhigh", image: true, contextWindow: 256_000, maxTokens: 32_000 })],
      },
    },
  });
  store.saveProviderApiKey("custom.demo", "$DEMO_KEY");

  const entry = registered.get("custom.demo");
  assert.ok(entry);
  assert.equal(entry.apiKey, "$DEMO_KEY");
  assert.equal(entry.models[0].contextWindow, 256_000);
  assert.equal(entry.models[0].maxTokens, 32_000);
  assert.deepEqual(entry.models[0].input, ["text", "image"]);
  assert.equal(entry.models[0].compat?.supportsDeveloperRole, true);

  store.saveConfig({ providers: {} });
  assert.deepEqual(unregistered, ["custom.demo"]);
  assert.equal(registered.size, 0);
  registrar.dispose();
});

test("url normalization, reasoning ceilings, api-key parsing, and metis-pi.toml settings work accurately", async (t) => {
  const dir = makeTempDir(t);
  assert.equal(normalizeBaseUrl("localhost:11434/v1/chat/completions"), "http://localhost:11434/v1");
  assert.equal(normalizeBaseUrl("api.example.com/v1/models"), "https://api.example.com/v1");
  assert.equal(suggestProviderId("https://api.deepseek.com/v1"), "deepseek-com");

  const entry = { id: "m1" };
  applyReasoning(entry, "medium");
  assert.equal(readModelOptions(entry).reasoning, "medium");
  assert.equal(entry.thinkingLevelMap?.high, null);
  applyReasoning(entry, "max");
  assert.equal(readModelOptions(entry).reasoning, "max");
  assert.equal(entry.thinkingLevelMap?.max, "max");
  applyReasoning(entry, "off");
  assert.equal(readModelOptions(entry).reasoning, "off");
  assert.equal(entry.reasoning, undefined);

  assert.deepEqual(normalizeModelLimits(undefined, undefined, "anthropic-messages"), { contextWindow: 200_000, maxTokens: 16_384 });
  assert.deepEqual(normalizeModelLimits(8192, 32768, "openai-completions"), { contextWindow: 8192, maxTokens: 8192 });

  assert.deepEqual(parseApiKeyInput("$OPENAI_API_KEY"), { mode: "env", value: "OPENAI_API_KEY" });
  assert.deepEqual(parseApiKeyInput("!echo secret"), { mode: "shell", value: "echo secret" });
  assert.equal(describeApiKey({ mode: "literal", value: "sk-1234567890" }), "…7890");
  assert.equal(serializeApiKey("none", undefined, "ollama"), "ollama");
  assert.equal(await resolveApiKeyForProbe("shell", "printf hello-key"), "hello-key");

  assert.deepEqual(readCustomProvidersSettings(dir), { enabled: true, autoSync: true });
  writeFileSync(join(dir, "metis-pi.toml"), "[customProviders]\nenabled = false\nautoSync = false\n");
  assert.deepEqual(readCustomProvidersSettings(dir), { enabled: false, autoSync: false });
});
