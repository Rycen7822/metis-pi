import test from "node:test";
import assert from "node:assert/strict";
import http from "node:http";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { CustomProviderSyncManager } from "../../src/custom-providers/modelsdev-sync.ts";
import { clearModelsDevMemoryCache } from "../../src/custom-providers/probe/modelsdev.ts";
import { CustomProviderStore } from "../../src/custom-providers/store.ts";
import { CustomProvidersWorkbench } from "../../src/custom-providers/workbench-session.ts";

function makeTempDir(t) {
  const dir = mkdtempSync(join(tmpdir(), "metis-custom-wb-"));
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

test("workbench drives add wizard, draft edit/save, refresh rebase, reprobe review, rename, delete, and legacy migrate", async (t) => {
  const dir = makeTempDir(t);
  clearModelsDevMemoryCache();
  let modelList = [
    { id: "alpha-1", context_length: 128_000, max_output_tokens: 8_000 },
    { id: "beta-2", context_length: 256_000, max_output_tokens: 16_000 },
  ];
  const baseUrl = await startServer(t, (req, res) => {
    res.setHeader("content-type", "application/json");
    if (req.url === "/v1/models") {
      res.end(JSON.stringify({ data: modelList }));
      return;
    }
    if (req.url === "/v1/chat/completions") {
      res.end(JSON.stringify({ choices: [{ message: { role: "assistant", content: "ok" } }] }));
      return;
    }
    res.statusCode = 404;
    res.end("{}");
  });

  const store = new CustomProviderStore(dir);
  const sync = new CustomProviderSyncManager(store, { catalogUrl: `${baseUrl}/missing-catalog.json` });
  const wb = new CustomProvidersWorkbench({ store, sync, catalogUrl: `${baseUrl}/missing-catalog.json` });

  // 1. Add provider via custom endpoint wizard
  assert.equal(wb.getViewState().screen, "providers");
  await wb.dispatch({ kind: "action", actionId: "add" });
  assert.equal(wb.getViewState().screen, "add_source");
  await wb.dispatch({ kind: "select", value: "custom" });
  assert.equal(wb.getViewState().screen, "add_connection");

  await wb.dispatch({ kind: "edit_field", itemValue: "connection", fieldAction: "endpoint", value: `${baseUrl}/v1` });
  await wb.dispatch({ kind: "edit_field", itemValue: "connection", fieldAction: "providerId", value: "local-gw" });
  await wb.dispatch({ kind: "edit_field", itemValue: "connection", fieldAction: "apikey", value: "$LOCAL_GW_KEY" });
  await wb.dispatch({ kind: "action", actionId: "next_models" });
  assert.equal(wb.getViewState().screen, "add_models");
  assert.equal(wb.getViewState().items.length, 2);

  await wb.dispatch({ kind: "toggle", value: "alpha-1" });
  await wb.dispatch({ kind: "edit_field", itemValue: "alpha-1", fieldAction: "contextWindow", value: "200K" });
  await wb.dispatch({ kind: "action", actionId: "create_provider" });

  assert.equal(wb.getViewState().screen, "models");
  assert.equal(store.loadConfig().providers["custom.local-gw"].models.length, 1);
  assert.equal(store.loadConfig().providers["custom.local-gw"].models[0].contextWindow, 200_000);
  assert.equal(store.loadConfig().providers["custom.local-gw"].compat?.supportsDeveloperRole, true);
  assert.equal(store.storedApiKey("custom.local-gw"), "$LOCAL_GW_KEY");

  // 2. Edit draft, refresh model metadata (rebases draft), then save
  await wb.dispatch({ kind: "edit_field", itemValue: "alpha-1", fieldAction: "reasoning", value: "medium" });
  assert.equal(wb.getViewState().items[0].tag, "*");

  modelList[0].max_output_tokens = 32_000;
  await wb.dispatch({ kind: "action", actionId: "refresh", itemValue: "alpha-1" });
  assert.equal(store.loadConfig().providers["custom.local-gw"].models[0].maxTokens, 32_000);
  assert.equal(wb.getViewState().items[0].tag, "*", "pending draft survives refresh rebase");

  await wb.dispatch({ kind: "action", actionId: "save" });
  assert.equal(wb.getViewState().items[0].tag, undefined);
  assert.equal(store.loadConfig().providers["custom.local-gw"].models[0].thinkingLevelMap?.high, null);

  // 3. Reprobe review adds beta-2
  await wb.dispatch({ kind: "action", actionId: "probe" });
  assert.equal(wb.getViewState().screen, "review");
  await wb.dispatch({ kind: "toggle", value: "beta-2" });
  await wb.dispatch({ kind: "action", actionId: "apply_review" });
  assert.equal(wb.getViewState().screen, "models");
  assert.equal(store.loadConfig().providers["custom.local-gw"].models.length, 2);

  // 4. Settings -> rename -> delete
  await wb.dispatch({ kind: "action", actionId: "settings" });
  assert.equal(wb.getViewState().screen, "settings");
  await wb.dispatch({ kind: "action", actionId: "rename" });
  await wb.dispatch({ kind: "edit_field", itemValue: "rename", fieldAction: "name", value: "renamed-gw" });
  await wb.dispatch({ kind: "action", actionId: "apply_rename" });
  assert.ok(store.loadConfig().providers["custom.renamed-gw"]);
  assert.equal(store.storedApiKey("custom.renamed-gw"), "$LOCAL_GW_KEY");

  await wb.dispatch({ kind: "action", actionId: "delete" });
  assert.equal(wb.getViewState().screen, "confirm");
  await wb.dispatch({ kind: "action", actionId: "confirm_ok" });
  assert.equal(wb.getViewState().screen, "providers");
  assert.equal(Object.keys(store.loadConfig().providers).length, 0);

  // 5. Legacy import via migrate flow
  writeFileSync(
    store.paths.piModelsPath,
    JSON.stringify({ providers: { leg: { baseUrl: "https://leg.test/v1", models: [{ id: "m1" }] } } }),
  );
  await wb.dispatch({ kind: "action", actionId: "migrate" });
  assert.equal(wb.getViewState().screen, "migrate");
  await wb.dispatch({ kind: "toggle", value: "leg" });
  await wb.dispatch({ kind: "action", actionId: "apply_migrate" });
  assert.equal(wb.getViewState().screen, "confirm");
  await wb.dispatch({ kind: "action", actionId: "confirm_ok" });
  assert.ok(store.loadConfig().providers["custom.leg"]);
});
