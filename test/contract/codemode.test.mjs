import test from "node:test";
import assert from "node:assert/strict";
import { SessionManager, createCodemodeExtension } from "@earendil-works/pi-coding-agent";

test("native codemode restores the active branch store without reading unrelated bodies", async (t) => {
  let codemode;
  createCodemodeExtension()({
    registerTool: (tool) => { codemode = tool; },
    on() {},
    getAllTools: () => [],
    getActiveTools: () => [],
    getPendingNamespaces: () => [],
    getSettings: () => ({}),
    appendEntry() {},
  });
  const sessionManager = SessionManager.inMemory();
  const root = sessionManager.appendCustomEntry("codemode-store", { set: { count: 1, deleted: true }, delete: [] });
  const unrelated = sessionManager.appendCustomEntry("another-extension", { set: { count: 99 }, delete: [] });
  sessionManager.appendCustomEntry("codemode-store", { set: { count: 2 }, delete: ["deleted"] });
  sessionManager.appendCustomEntry("codemode-store", { set: { count: 99 } });

  t.mock.method(sessionManager, "getBranch", () => assert.fail("Codemode must not load the full branch"));
  for (const method of ["getEntry", "getEntryForScan"]) {
    const read = sessionManager[method].bind(sessionManager);
    t.mock.method(sessionManager, method, (id) => {
      assert.notEqual(id, unrelated, "Codemode must not load another extension's body");
      return read(id);
    });
  }
  const run = async () => {
    const result = await codemode.execute(
      "native-test",
      { code: 'text([load("count"), load("deleted")]);' },
      undefined,
      undefined,
      { tools: [], sessionManager, modelRegistry: {} },
    );
    assert.notEqual(result.isError, true);
    return JSON.parse(result.content.at(-1).text.trim());
  };
  assert.deepEqual(await run(), [2, null]);
  sessionManager.branch(root);
  assert.deepEqual(await run(), [1, true]);
});
