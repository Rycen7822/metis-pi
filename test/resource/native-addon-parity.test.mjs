import assert from "node:assert/strict";
import { writeFileSync } from "node:fs";
import { createRequire } from "node:module";
import { join } from "node:path";
import test from "node:test";
import { TokenEstimator } from "../../src/condense/token-estimator.ts";
import { snapshotFile } from "../../src/file-changes/diff.ts";
import { loadNativeAddon } from "../../src/native-helper/addon.ts";
import { NativeHelperClient, resolveServeIpcBinary } from "../../src/native-helper/client.ts";
import { temporaryDirectory } from "../helpers/temp-dir.mjs";

const require = createRequire(import.meta.url);
const O200K_PATH = require.resolve("tiktoken/encoders/o200k_base.json");

function withEnv(t, overrides) {
  const prev = new Map();
  for (const [k, v] of Object.entries(overrides)) {
    prev.set(k, process.env[k]);
    if (v === undefined) delete process.env[k];
    else process.env[k] = v;
  }
  t.after(() => {
    for (const [k, v] of prev.entries()) {
      if (v === undefined) delete process.env[k];
      else process.env[k] = v;
    }
  });
}

test("metis_native.node matches metis_serve_ipc on active exports and drops removed ones", async t => {
  const addon = loadNativeAddon(false);
  const serveBin = resolveServeIpcBinary();
  assert.ok(addon, "bundled metis_native.node must load on supported platform");
  assert.ok(serveBin, "bundled metis_serve_ipc must exist on supported platform");
  assert.equal(typeof addon.sessionStoreOpen, "function");
  assert.equal("parseBashPlainCommands" in addon, false);
  assert.equal("hashToolResult" in addon, false);
  assert.equal("writeDiffRowsJson" in addon, false);

  const samples = [
    "",
    "plain ascii 1234567890",
    "quotes \" and backslash \\ and controls \n\r\t\b\f\u0000\u001f",
    "emoji 🙂🚀 and CJK 中文测试",
    "lone surrogates \uD800 mid \uDC00 end \uD83D",
    "ab".repeat(1500) + " " + "cd".repeat(1500),
  ];
  for (const s of samples) {
    assert.equal(addon.jsonEscapedLength(s), JSON.stringify(s).length, `jsonEscapedLength mismatch for len=${s.length}`);
  }

  const client = new NativeHelperClient({ binaryPath: serveBin, ipc: false });
  t.after(() => client.dispose());

  const countTexts = [
    "Hello world! Function foo(bar) { return 42; }",
    "中文与 Emoji 🙂 混合测试\n多行输出",
    "ab".repeat(500),
    "x".repeat(9000),
  ];
  const addonCount = JSON.parse(
    addon.countTokensJson(JSON.stringify({ encoder_path: O200K_PATH, texts: countTexts, max_bpe_run: 8192 })),
  );
  const ipcCount = await client.request("token_count", {
    encoder_path: O200K_PATH,
    texts: countTexts,
    max_bpe_run: 8192,
  });
  assert.deepEqual(addonCount, ipcCount);

  const addonStopped = JSON.parse(
    addon.countTokensJson(JSON.stringify({ encoder_path: O200K_PATH, texts: countTexts, stop_after: 5 })),
  );
  const ipcStopped = await client.request("token_count", {
    encoder_path: O200K_PATH,
    texts: countTexts,
    stop_after: 5,
  });
  assert.deepEqual(addonStopped, ipcStopped);

  const before = [
    JSON.stringify({ role: "user", content: "Inspect the codebase and summarize." }),
    JSON.stringify({ role: "assistant", content: [{ type: "text", text: "Result: " + "alpha beta ".repeat(80) }] }),
  ];
  const after = [
    before[0],
    JSON.stringify({ role: "assistant", content: [{ type: "text", text: "Compact summary." }] }),
  ];
  for (const absolute of [true, false]) {
    const addonCmp = JSON.parse(
      addon.compareTokensJson(JSON.stringify({ encoder_path: O200K_PATH, before, after, absolute })),
    );
    const ipcCmp = await client.request("token_compare", { encoder_path: O200K_PATH, before, after, absolute });
    assert.deepEqual(addonCmp, ipcCmp, `compareTokensJson mismatch for absolute=${absolute}`);
  }

  const diffDir = temporaryDirectory(t, "metis-addon-diff-");
  const diffPath = join(diffDir, "sample.txt");
  writeFileSync(diffPath, "alpha\nbeta\ngamma\n");
  const pre = snapshotFile(diffPath);
  const nextContent = "alpha\nbeta-updated\ngamma\ndelta\n";
  writeFileSync(diffPath, nextContent);
  const diffPayload = {
    preExisted: pre.existed,
    preContent: pre.content,
    preBinary: pre.binary,
    preTruncated: pre.truncated,
    path: diffPath,
    expectedContent: nextContent,
    oversizedExpected: false,
  };
  const addonDiff = JSON.parse(addon.writeDiffFileJson(JSON.stringify(diffPayload)));
  const ipcDiff = await client.request("write_diff_file", diffPayload);
  assert.deepEqual(addonDiff, ipcDiff, "writeDiffFileJson must match write_diff_file IPC");
});

test("token-worker.mjs fallback matches metis_native.node when native addon and serve-ipc are disabled", { timeout: 20_000 }, async t => {
  const addon = loadNativeAddon(false);
  assert.ok(addon, "bundled metis_native.node must load");

  const before = [
    { role: "user", content: "Compare worker fallback parity with native addon.", timestamp: 1 },
    { role: "assistant", content: [{ type: "text", text: "Detailed output: " + "segment ".repeat(60) }], timestamp: 2 },
  ];
  const after = [
    before[0],
    { role: "assistant", content: [{ type: "text", text: "Shortened output." }], timestamp: 2 },
  ];

  const nativeEst = new TokenEstimator();
  const nativeAbs = await nativeEst.measure(before, after);
  const nativeDelta = await nativeEst.compare(before, after);
  nativeEst.clear();
  assert.ok(nativeAbs && nativeDelta);

  withEnv(t, { METIS_DISABLE_NATIVE_ADDON: "1", METIS_SERVE_IPC_BIN: "0" });
  const workerEst = new TokenEstimator();
  t.after(() => workerEst.clear());
  const workerAbs = await workerEst.measure(before, after);
  const workerDelta = await workerEst.compare(before, after);
  assert.deepEqual(workerAbs, nativeAbs);
  assert.deepEqual(workerDelta, nativeDelta);
});
