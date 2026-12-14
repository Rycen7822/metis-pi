import assert from "node:assert/strict";
import fs from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { fileURLToPath } from "node:url";
import test, { describe } from "node:test";
import { setTimeout as delay } from "node:timers/promises";
import { getBundledToolBinaryPath } from "../../src/execution/native/binary.ts";
import { createExecSessionManager } from "../../src/execution/exec/session-manager.ts";
import { createBridgeSessionRuntime } from "../../src/execution/exec/bridge-session.ts";
import { createEnhancedShellTool } from "../../src/execution/shell-tool.ts";
import { temporaryDirectory } from "../helpers/temp-dir.mjs";
import { captureBatch } from "../../src/condense/batch-capture.ts";
import { packToolResult } from "../../src/condense/packing.ts";
import { waitForExitOrInactivity } from "../../src/execution/exec/wait.ts";
import { trackExecSpools } from "../helpers/exec.mjs";
import { getShellConfig } from "@earendil-works/pi-coding-agent";

const Mi = 1024 * 1024;
const binary = process.env.METIS_TEST_EXEC_BRIDGE ?? getBundledToolBinaryPath("metis_exec_bridge") ?? "";
const nativeTest = ["linux", "win32"].includes(process.platform) && process.arch === "x64" && Boolean(binary) && fs.existsSync(binary);
const nativeShell = () => process.platform === "win32" ? getShellConfig().shell : "/bin/sh";

function nativeExec(t, options = {}) {
  const directories = trackExecSpools(t);
  const manager = createExecSessionManager({
    bridgeBinaryPath: () => binary,
    minNonInteractiveExecYieldTimeMs: 250,
    minEmptyWriteYieldTimeMs: 250,
    maxEmptyWriteYieldTimeMs: 500,
    ...options,
  });
  t.after(() => manager.shutdown());
  const exec = (script, options, signal, onUpdate) =>
    manager.exec(command(script, options), process.cwd(), signal, onUpdate);
  return { manager, directories, exec };
}

function command(script, options = {}) {
  const quote = (text) => `'${text.replaceAll("'", `'"'"'`)}'`;
  return { cmd: `${quote(process.platform === "win32" ? process.execPath.replaceAll("\\", "/") : process.execPath)} -e ${quote(script)}`, shell: nativeShell(), login: false, ...options };
}

test(
  "incremental byte decoding and TTY stdin continuation survive the buffer change",
  { timeout: 15_000, skip: !nativeTest },
  async (t) => {
    const { manager, exec } = nativeExec(t);
    const script = `process.stdout.write(Buffer.from([0xf0, 0x9f])); setTimeout(() => process.stdout.write(Buffer.from([0x99, 0x82])), 50)`;
    const decoded = await exec(script, { yield_time_ms: 10_000 });
    assert.equal(decoded.output, "🙂");
    const waiting = await manager.exec(
      {
        cmd: "read line; printf 'reply:%s\\n' \"$line\"",
        shell: nativeShell(),
        login: false,
        tty: true,
        yield_time_ms: 250,
      },
      process.cwd(),
    );
    assert.equal(typeof waiting.session_id, "number");
    const done = await manager.write({ session_id: waiting.session_id, chars: "hello\n", yield_time_ms: 1000 });
    assert.match(done.output, /reply:hello/);
    assert.equal(done.exit_code, 0);
  },
);



test("manager.kill terminates running session, flushes final output, and is idempotent", {
  timeout: 15_000, skip: !nativeTest,
}, async t => {
  const dir = temporaryDirectory(t);
  const { manager } = nativeExec(t);
  const started = await manager.exec(
    command(
      "process.stdout.write('tick\\n'); setInterval(() => process.stdout.write('tick\\n'), 50);",
      { yield_time_ms: 400, max_yield_time_ms: 400, exact_wait: true },
    ),
    dir,
  );
  assert.ok(started.session_id, "wall-clock exact_wait must yield even while stdout is chatty");
  assert.equal(started.exit_code, undefined);
  assert.match(started.output, /tick/);

  await assert.rejects(
    manager.write({ session_id: started.session_id, chars: "hello\n" }),
    /rerun with tty: true/,
  );

  const killed = await manager.kill({ session_id: started.session_id, grace_ms: 500 });
  assert.equal(killed.terminated, true);
  assert.equal(killed.session_id, undefined);
  assert.ok(killed.exit_code > 0, "killed exit_code must not leak -1");
  assert.equal(manager.hasSession(started.session_id), false);

  const replayed = await manager.write({ session_id: started.session_id });
  assert.equal(replayed.terminated, true, "completed replay preserves terminated flag");
  const again = await manager.kill({ session_id: started.session_id });
  assert.equal(again.terminated, true);
  assert.equal(again.exit_code, killed.exit_code);
  await assert.rejects(manager.kill({ session_id: 999 }), /Unknown session_id 999/);
  await manager.shutdown();
  await assert.rejects(manager.kill({ session_id: started.session_id }), /shut down/);
});

test("a failed snapshot rejects and releases its wait callback without declaring the process exited", async () => {
  const session = { exitCode: undefined, outputVersion: 0, listeners: new Set() };
  const result = waitForExitOrInactivity(session, 10_000, 10_000, undefined, () => {
    throw new Error("snapshot failed");
  });
  for (const wake of session.listeners) wake();
  await assert.rejects(result, /snapshot failed/);
  assert.equal(session.listeners.size, 0);
  assert.equal(session.exitCode, undefined);
});

describe("native exec session lifecycle", { skip: !nativeTest || process.platform !== "linux" }, () => {
  function retainedBridge(t, mode = "ready") {
    const directory = fs.mkdtempSync(join(tmpdir(), "metis-retained-bridge-"));
    const path = join(directory, "bridge.mjs");
    const readStarted = join(directory, "read-started"), outputReady = join(directory, "output-ready"),
      responsePath = join(directory, "read-response.json");
    fs.writeFileSync(path, `#!/usr/bin/env node
import { createInterface } from "node:readline";
import fs from "node:fs";
const mode = ${JSON.stringify(mode)};
const readStarted = ${JSON.stringify(readStarted)}, outputReady = ${JSON.stringify(outputReady)}, responsePath = ${JSON.stringify(responsePath)};
const chunks = [
  { seq: mode === "evicted" ? 3 : 1, stream: "stdout", chunk: Buffer.concat([
    Buffer.from(mode === "evicted" ? "retained-prefix-".repeat(64) : ""), Buffer.from([0xf0, 0x9f]),
  ]).toString("base64") },
  { seq: mode === "evicted" ? 4 : 2, stream: "stdout", chunk: Buffer.from([0x99, 0x82]).toString("base64") },
];
let available = mode === "arriving" ? chunks.slice(0, 1) : chunks;
let closed = mode === "evicted";
let archivePath = null;
let queue = Promise.resolve();
createInterface({ input: process.stdin }).on("line", line => {
  const request = JSON.parse(line);
  queue = queue.then(async () => {
    let result = {};
    if (request.op === "exec" && request.archive_path) {
      archivePath = request.archive_path;
      if (mode === "evicted") fs.writeFileSync(archivePath, "retained-prefix-".repeat(64) + "🙂");
    } else if (request.op === "archive") {
      const bytes = archivePath && fs.existsSync(archivePath) ? fs.statSync(archivePath).size : 0;
      result = archivePath
        ? { path: archivePath, bytes, complete: false, error: request.incomplete_reason ?? null }
        : { bytes: 0, complete: false, error: request.incomplete_reason ?? null };
    } else if (request.op === "read") {
      if (mode === "held") {
        fs.writeFileSync(readStarted, "waiting");
        const deadline = Date.now() + (request.wait_ms ?? 0);
        while (!fs.existsSync(outputReady) && Date.now() < deadline)
          await new Promise(resolve => setTimeout(resolve, 2));
      }
      const emitted = mode === "held" && !fs.existsSync(outputReady) ? [] : available;
      const selected = emitted.filter(chunk => chunk.seq > request.after_seq);
      await new Promise(resolve => setTimeout(resolve, selected.length ? 20 : request.wait_ms ?? 0));
      result = { chunks: selected, nextSeq: (emitted.at(-1)?.seq ?? 0) + 1, exited: closed, exitCode: closed ? 0 : undefined, closed,
        ...(mode === "evicted" && archivePath ? { nativeArchive: true } : {}),
        failure: mode === "evicted" ? "Earlier output was omitted because the output retention limit was exceeded." : null };
      fs.writeFileSync(responsePath, JSON.stringify({ sequences: selected.map(chunk => chunk.seq) }));
      if (mode === "arriving") { available = chunks; closed = true; }
    }
    process.stdout.write(JSON.stringify({ request_id: request.request_id, ok: true, result }) + "\\n",
      request.op === "shutdown" ? () => process.exit(0) : undefined);
  });
});
`, { mode: 0o700 });
    const runtime = createBridgeSessionRuntime(() => path);
    t.after(async () => { try { await runtime.shutdown(); } finally { fs.rmSync(directory, { recursive: true, force: true }); } });
    return { runtime, binaryPath: path, readStarted, outputReady, responsePath };
  }

  function retainedProcess(runtime, hooks) {
    return runtime.create({ processId: "fixture",
      input: { executionCommand: "fixture", executionEnv: {} },
      workdir: process.cwd(), shell: "/bin/sh", hooks });
  }

  test("reported native retention loss preserves received data and process status but marks the archive incomplete", async t => {
    const { binaryPath, responsePath } = retainedBridge(t, "evicted");
    const manager = createExecSessionManager({ bridgeBinaryPath: () => binaryPath });
    t.after(() => manager.shutdown());
    const result = await manager.exec({ cmd: "fixture", shell: "/bin/sh", login: false,
      yield_time_ms: 1000, max_output_tokens: 16, archiveDirectory: join(responsePath, "..") }, process.cwd());
    assert.equal(result.exit_code, 0, "capture incompleteness does not turn execution into failure");
    assert.equal(fs.readFileSync(result.fullOutputPath, "utf8"), "retained-prefix-".repeat(64) + "🙂");
    assert.equal(result.fullOutputComplete, false);
    assert.match(result.fullOutputError, /retention limit/);
    const replay = await manager.write({ session_id: 1 });
    assert.equal(replay.fullOutputComplete, false);
    assert.equal(replay.fullOutputError, result.fullOutputError);
  });

  test("background and foreground polls commit each retained byte sequence once", async t => {
    const { runtime } = retainedBridge(t);
    let owned = true, output = "";
    const hooks = { isOwned: () => owned, onOutput: text => { output += text; }, onExit() {} };
    const process = retainedProcess(runtime, hooks);
    await process.waitForStartup();
    await Promise.all([process.poll(), process.poll()]);
    assert.equal(output, "🙂", "retained replay must not reenter UTF-8 decoding");
    owned = false;
  });

  test("concurrent foreground polls decode arriving bytes before closed exit delivery", async t => {
    const { runtime } = retainedBridge(t, "arriving");
    let owned = false, output = "", exits = 0;
    const hooks = { isOwned: () => owned, onOutput: text => { output += text; }, onExit() { exits++; } };
    const process = retainedProcess(runtime, hooks);
    await process.waitForStartup();
    owned = true;
    await Promise.all([process.poll(), process.poll(), process.poll()]);
    assert.equal(output, "🙂", "two arriving sequences form one Unicode character");
    assert.equal(process.exitCode, 0, "closed full snapshots flush only after their final bytes");
    assert.equal(exits, 1, "queued polls do not repeat the final exit notification");
  });

  test("an in-flight read cannot deliver bytes after its process owner releases it", async t => {
    const { runtime, readStarted, outputReady, responsePath } = retainedBridge(t, "held");
    let owned = true, output = "";
    const hooks = { isOwned: () => owned, onOutput: text => { output += text; }, onExit() {} };
    const process = retainedProcess(runtime, hooks);
    await process.waitForStartup();
    const deadline = Date.now() + 5000;
    while (!fs.existsSync(readStarted) && Date.now() < deadline)
      await new Promise(resolve => setTimeout(resolve, 2));
    assert.ok(fs.existsSync(readStarted), "the owner releases an actual in-flight native read");
    owned = false;
    fs.writeFileSync(outputReady, "emit");
    // The fixture processes shutdown after its already-received read response.
    await runtime.shutdown();
    assert.deepEqual(JSON.parse(fs.readFileSync(responsePath, "utf8")).sequences, [1, 2], "late bytes actually reach the bridge client");
    assert.equal(output, "", "released managers never receive late decoded output");
  });

  test(
    "durable capture retains the entire decoded process stream before normalization and ring eviction",
    { timeout: 15000 },
    async (t) => {
      const directory = fs.mkdtempSync(join(tmpdir(), "metis-exec-archive-"));
      t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
      const { manager, exec } = nativeExec(t, { maxSessionBufferChars: 1024 });
      const expected = "FIRST\r\n" + "x".repeat(100000) + "\u001b[31mLAST\r\n";
      const result = await exec(`process.stdout.write(${JSON.stringify(expected)})`, {
        archiveDirectory: directory,
        yield_time_ms: 10_000,
        max_output_tokens: 64,
      });
      assert.equal(result.exit_code, 0);
      assert.ok(result.output.length <= 256);
      assert.equal(result.fullOutputComplete, true);
      assert.equal(result.fullOutputAppendOnly, true);
      assert.equal(result.fullOutputBytes, Buffer.byteLength(expected));
      assert.equal(fs.readFileSync(result.fullOutputPath, "utf8"), expected);
      await manager.shutdown();
      assert.equal(
        fs.readFileSync(result.fullOutputPath, "utf8"),
        expected,
        "session disposal does not remove durable output",
      );
    },
  );

  for (const smallerRing of [false, true])
    test(
      `durable capture follows ${smallerRing ? "ring eviction" : "a smaller polling budget"} and completed replay`,
      { timeout: 15000 },
      async (t) => {
        const directory = fs.mkdtempSync(join(tmpdir(), "metis-exec-budget-"));
        t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
        const { manager, exec } = nativeExec(t, smallerRing ? { maxSessionBufferChars: 1024 } : {});
        const expected = "FIRST\r\n" + "x".repeat(8000) + "LAST";
        let result, sessionId;
        if (smallerRing) {
          result = await exec(`process.stdout.write(${JSON.stringify(expected)})`, {
            archiveDirectory: directory,
            yield_time_ms: 10_000,
          });
          sessionId = 1;
        } else {
          const release = join(directory, "release");
          const first = await exec(
            "const fs=require('node:fs'); const timer=setInterval(()=>{ if(fs.existsSync(" +
              `${JSON.stringify(release)}` +
              ")){clearInterval(timer);process.stdout.write(" +
              `${JSON.stringify(expected)}` +
              ");} },25)",
            { archiveDirectory: directory, yield_time_ms: 250 },
          );
          sessionId = first.session_id;
          assert.ok(sessionId);
          fs.writeFileSync(release, "go");
          result = await manager.write({ session_id: sessionId, yield_time_ms: 2000, max_output_tokens: 64 });
        }
        assert.equal(result.exit_code, 0);
        assert.ok(result.output.length <= (smallerRing ? 1024 : 256));
        assert.ok(result.fullOutputPath, "every omitted range must have a durable original");
        assert.equal(fs.readFileSync(result.fullOutputPath, "utf8"), expected);
        const replay = await manager.write({ session_id: sessionId, max_output_tokens: 64 });
        assert.equal(
          replay.fullOutputPath,
          result.fullOutputPath,
          "completed replay must retain a late-created archive",
        );
        await manager.shutdown();
        assert.equal(fs.readFileSync(result.fullOutputPath, "utf8"), expected);
      },
    );

  test("deterministic exec packing requires an observed successful exit", { timeout: 15000 }, async (t) => {
    const directory = fs.mkdtempSync(join(tmpdir(), "metis-exec-status-"));
    t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
    const { manager } = nativeExec(t);
    const log = Array.from({ length: 100 }, (_, i) => `artifact ${i}: ` + "x".repeat(55)).join("\n");
    for (const status of [7, "running", 0]) {
      fs.writeFileSync(
        join(directory, "build.cjs"),
        `process.stdout.write(${JSON.stringify(log)});` +
          (status === "running" ? "setInterval(()=>{},1000)" : `process.exitCode=${status}`),
      );
      fs.writeFileSync(join(directory, "package.json"), JSON.stringify({ scripts: { build: "node build.cjs" } }));
      const tool = createEnhancedShellTool("bash", directory, manager, { toolSummaryEnabled: false });
      const args = { command: "npm run build", timeout: status === "running" ? 0.3 : 10 };
      const returned = await tool.execute(`status-${status}`, args, undefined, undefined, { cwd: directory, isProjectTrusted: () => true });
      assert.equal(returned.details.exit_code, status === "running" ? undefined : status);
      const batch = captureBatch(
        { content: [{ type: "toolCall", id: `status-${status}`, name: "bash", arguments: args }] },
        [{ ...returned, toolCallId: `status-${status}`, timestamp: 1 }],
        1,
        1,
      );
      const packed = packToolResult(batch.toolCalls[0]);
      if (status === 0) assert.ok(packed, "successful bash still takes the local packing path");
      else assert.equal(packed, undefined, `${status} bash must preserve its diagnostics`);
      if (returned.details.session_id) await manager.kill({ session_id: returned.details.session_id, grace_ms: 500 });
    }
    const small = await manager.exec(
      command("process.stdout.write('small')", { archiveDirectory: directory, yield_time_ms: 10_000 }),
      directory,
    );
    assert.equal(small.output, "small");
    assert.equal(small.fullOutputPath, undefined, "untruncated small results remain inline");
  });

  const text = "first\n" + "x".repeat(2 * Mi) + "🙂last\n";
  for (const scenario of [
    {
      name: "full output with a separate 64 Ki replay",
      options: {},
      delivered: text,
      replayTokens: Mi,
      replayed: "x".repeat(64 * 1024 - 7) + "🙂last\n",
    },
    {
      name: "configured retention and delivery truncation",
      options: { maxSessionBufferChars: Mi + 20 },
      delivered: "x".repeat(Mi + 13) + "🙂last\n",
      replayTokens: 80,
      replayed: "x".repeat(313) + "🙂last\n",
    },
  ])
    test(`exit observation: ${scenario.name}`, { timeout: 15_000 }, async (t) => {
      const { manager, directories, exec } = nativeExec(t, scenario.options);
      const result = await exec(`process.stdout.write("first\\n" + "x".repeat(${2 * Mi}) + "🙂last\\n")`, {
        yield_time_ms: 10_000,
        max_output_tokens: Mi,
      });
      assert.equal(result.exit_code, 0);
      assert.equal(result.session_id, undefined);
      assert.equal(result.output, scenario.delivered);
      assert.ok(directories.length > 0);
      assert.ok(
        directories.every((path) => !fs.existsSync(path)),
        "draining exit output removes spools immediately",
      );
      assert.equal(manager.hasSession(1), false);
      const replay = await manager.write({ session_id: 1, max_output_tokens: scenario.replayTokens });
      assert.equal(replay.output, scenario.replayed);
      assert.equal(replay.original_token_count, Math.ceil(text.length / 4));
      assert.equal(result.original_token_count, replay.original_token_count);
      await assert.rejects(manager.write({ session_id: 1, chars: "no" }), /already exited/);
    });

  for (const readFails of [false, true])
    test(
      `background exit ${readFails ? "read failure retains the failed session" : "drains unread output after a cancelled live poll"}`,
      { timeout: 15_000 },
      async (t) => {
        const { manager, directories, exec } = nativeExec(t, { maxEmptyWriteYieldTimeMs: 5000 });
        const exited = new Promise((resolve) => {
          const off = manager.onSessionChange(reason => {
            if (reason === "exit") { off(); resolve(); }
          });
        });
        const running = await exec(
          'process.stdout.write("start\\n"); setTimeout(() => ' +
            'process.stdout.write("y".repeat(' +
            `${2 * Mi}` +
            ') + "end\\n"), 500); setTimeout(() => {}, 1400)',
          {
            yield_time_ms: 250,
            max_output_tokens: Mi,
          },
        );
        assert.equal(running.output, "start\n");
        assert.equal(typeof running.session_id, "number");
        if (!readFails) {
          const controller = new AbortController();
          await assert.rejects(
            manager.write({ session_id: running.session_id, yield_time_ms: 5000 }, controller.signal, () => {
              if (directories.length) controller.abort();
            }),
            /Command aborted/,
          );
          assert.equal(manager.listSessions().length, 1, "cancelling the wait leaves the actual process running");
          assert.ok(directories.some((path) => fs.existsSync(path)));
        }
        await exited;
        assert.equal(manager.hasSession(running.session_id), true);
        assert.equal(manager.listSessions().length, 0);
        assert.ok(
          directories.some((path) => fs.existsSync(path)),
          "background exit keeps unread output",
        );
        const poll = () => manager.write({ session_id: running.session_id, max_output_tokens: Mi });
        if (readFails) {
          const read = t.mock.method(fs, "readSync", () => {
            throw new Error("read EIO injected");
          });
          await assert.rejects(poll(), /Cannot recover exec output/);
          read.mock.restore();
          await assert.rejects(poll(), /Cannot recover exec output/, "failure never publishes successful replay");
        } else {
          const done = await poll();
          assert.equal(done.output, "y".repeat(2 * Mi) + "end\n");
          assert.equal(done.exit_code, 0);
        }
        assert.equal(manager.hasSession(running.session_id), readFails);
        assert.ok(directories.every((path) => !fs.existsSync(path)));
      },
    );

  test(
    "a failed exit disposal removes the session without publishing completed replay",
    { timeout: 15_000 },
    async (t) => {
      const { manager, directories, exec } = nativeExec(t);
      const remove = fs.rmSync;
      let failed = false;
      t.mock.method(fs, "rmSync", (path, options) => {
        if (!failed && directories.includes(path)) {
          failed = true;
          throw new Error("cleanup EIO injected");
        }
        return remove(path, options);
      });
      t.after(() => {
        for (const path of directories) remove(path, { recursive: true, force: true });
      });
      await assert.rejects(
        exec(`process.stdout.write("x".repeat(${2 * Mi}))`, {
          yield_time_ms: 10_000,
        }),
        /cleanup EIO injected/,
      );
      assert.equal(failed, true);
      assert.equal(manager.hasSession(1), false);
      await assert.rejects(manager.write({ session_id: 1 }), /Unknown session_id 1/);
    },
  );

  test("exec cancellation and shutdown release large output spools", { timeout: 15_000 }, async (t) => {
    const { manager, directories, exec } = nativeExec(t);
    const controller = new AbortController();
    await assert.rejects(
      exec(
        `process.stdout.write("a".repeat(${2 * Mi})); setInterval(() => {}, 1000)`,
        {
          yield_time_ms: 10_000,
        },
        controller.signal,
        () => {
          if (directories.length) controller.abort(new Error("cancel test"));
        },
      ),
      /cancel test/,
    );
    assert.equal(manager.hasSession(1), false);
    assert.ok(directories.length > 0);
    assert.ok(directories.every((path) => !fs.existsSync(path)));
    const running = await exec(`process.stdout.write("b".repeat(${2 * Mi})); setInterval(() => {}, 1000)`, {
      yield_time_ms: 250,
    });
    assert.equal(typeof running.session_id, "number");
    const until = Date.now() + 5000;
    while (!directories.some((path) => fs.existsSync(path)) && Date.now() < until) {
      await new Promise((resolve) => setTimeout(resolve, 25));
    }
    assert.ok(directories.some((path) => fs.existsSync(path)));
    await manager.shutdown();
    await manager.shutdown();
    assert.ok(directories.every((path) => !fs.existsSync(path)));
    assert.equal(manager.hasSession(running.session_id), false);
    await assert.rejects(manager.write({ session_id: running.session_id }), /shut down/);
  });

  test("large archived pipe output preserves live cursors, raw receipts, delivery and bounded replay", { timeout: 15_000 }, async t => {
    const directory = temporaryDirectory(t);
    const firstGate = join(directory, "first"), secondGate = join(directory, "second");
    const cap = Mi + 17;
    const rightOfPair = cap - 1 - 257;
    const leftOfPair = 2 * Mi - rightOfPair;
    const { manager, exec } = nativeExec(t, { maxSessionBufferChars: cap });
    const script = `const fs = require('node:fs');
      const gates = ${JSON.stringify([firstGate, secondGate])};
      process.stdout.write('first\\r\\n');
      const timer = setInterval(() => {
        if (!fs.existsSync(gates[0])) return;
        if (gates.length === 2) {
          gates.shift();
          process.stdout.write('head' + 'x'.repeat(${leftOfPair}) + '💡' + 'x'.repeat(${rightOfPair})
            + '\\x1b[31m' + '🙂'.repeat(128) + '\\x1b[0mZ');
        } else {
          clearInterval(timer);
          process.stderr.write('é'.repeat(150000) + '🙂end\\r\\n');
        }
      }, 10);`;
    const first = await exec(script, { archiveDirectory: directory, yield_time_ms: 250, max_output_tokens: 64 });
    assert.equal(first.output, "first\n");
    assert.ok(first.session_id);
    fs.writeFileSync(firstGate, "");
    const deadline = Date.now() + 5000;
    while (manager.listSessions(1)[0]?.outputTail !== "Z" && Date.now() < deadline) await delay(10);
    const expectedLiveTail = "x".repeat(100_000 - 257) + "🙂".repeat(128) + "Z";
    assert.equal(manager.listSessions(100_000)[0]?.outputTail, expectedLiveTail);
    assert.equal(manager.listSessions(cap)[0]?.outputTail, "x".repeat(rightOfPair) + "🙂".repeat(128) + "Z",
      "the retention window skips a low surrogate at its start");
    const poll = (max_output_tokens) => manager.write({ session_id: first.session_id, max_output_tokens, yield_time_ms: 250 });
    const live = await poll(64);
    assert.equal(live.session_id, first.session_id);
    assert.equal(live.output, "🙂".repeat(127) + "Z", "do not cut a surrogate pair at the call's budget boundary");
    assert.equal(live.original_token_count, Math.ceil((4 + 2 * Mi + 2 + 257) / 4));
    assert.ok(live.fullOutputPath);
    assert.equal((await poll(64)).output, "", "an idle poll does not redeliver the previous range");
    fs.writeFileSync(secondGate, "");
    const done = await poll(80_000);
    assert.equal(done.exit_code, 0);
    assert.equal(done.output, "é".repeat(150000) + "🙂end\n");
    assert.equal(done.original_token_count, Math.ceil(done.output.length / 4));
    assert.equal(done.fullOutputPath, live.fullOutputPath);
    assert.equal(done.fullOutputComplete, true);
    const raw = "first\r\nhead" + "x".repeat(leftOfPair) + "💡" + "x".repeat(rightOfPair)
      + "\x1b[31m" + "🙂".repeat(128) + "\x1b[0mZ"
      + "é".repeat(150000) + "🙂end\r\n";
    assert.equal(done.fullOutputBytes, Buffer.byteLength(raw));
    assert.equal(fs.readFileSync(done.fullOutputPath, "utf8"), raw);
    const replay = await poll(80_000);
    assert.equal(replay.output, "é".repeat(64 * 1024 - 6) + "🙂end\n");
    assert.equal(replay.fullOutputPath, done.fullOutputPath);
    assert.equal(replay.original_token_count, done.original_token_count);
  });

  test("a failed native display spool preserves the latest output and the independent archive", { timeout: 15000 }, async t => {
    const directory = temporaryDirectory(t);
    const gate = join(directory, "spool-blocked");
    const initial = "A".repeat(Mi + Mi / 2) + "ready";
    const diagnostic = "final error 🙂\n";
    const rawDiagnostic = "\x1b[31mfinal error 🙂\x1b[0m\r\n";
    let spool;
    const mkdtemp = fs.mkdtempSync;
    t.mock.method(fs, "mkdtempSync", (prefix, ...args) => {
      const path = mkdtemp(prefix, ...args);
      if (String(prefix).endsWith("pi-exec-clean-")) spool = path;
      return path;
    });
    const manager = createExecSessionManager({ bridgeBinaryPath: () => binary });
    t.after(() => manager.shutdown());
    const script = `const fs = require("node:fs");
      process.stdout.write("A".repeat(${initial.length - 5}) + "ready");
      const timer = setInterval(() => {
        if (!fs.existsSync(${JSON.stringify(gate)})) return;
        clearInterval(timer);
        process.stdout.write("B".repeat(${2 * Mi}) + ${JSON.stringify(rawDiagnostic)});
        process.exitCode = 7;
      }, 10);`;
    const running = await manager.exec(command(script, { archiveDirectory: directory, yield_time_ms: 1000 }), directory);
    assert.ok(running.session_id);
    const deadline = Date.now() + 5000;
    while (manager.listSessions(5)[0]?.outputTail !== "ready" && Date.now() < deadline) await delay(10);
    assert.equal(manager.listSessions(5)[0]?.outputTail, "ready");
    assert.ok(spool && fs.existsSync(join(spool, "1")), "delivery already promoted to the segmented spool");
    if (!running.output.endsWith("ready")) {
      const live = await manager.write({ session_id: running.session_id, yield_time_ms: 250 });
      assert.ok(live.output.endsWith("ready"));
    }

    fs.mkdirSync(join(spool, "2")); // The next segment cannot be created; the raw archive stays writable.
    fs.writeFileSync(gate, "");
    const poll = () => manager.write({ session_id: running.session_id, max_output_tokens: 20_000, yield_time_ms: 1000 });
    const result = await poll();
    assert.equal(result.exit_code, 7);
    assert.ok(result.output.endsWith(diagnostic), "the final diagnostic survives the spool failure");
    const cleanedLength = 2 * Mi + diagnostic.length;
    const tailStart = initial.length + cleanedLength - result.output.length;
    assert.ok(result.output.length <= 64 * 1024);
    assert.ok(result.outputOmitted.includes(`[${initial.length}, ${tailStart})`));
    assert.equal(result.original_token_count, Math.ceil(cleanedLength / 4));
    assert.equal(result.fullOutputComplete, true);
    assert.equal(result.fullOutputError, undefined);
    assert.equal(fs.readFileSync(result.fullOutputPath, "utf8"), initial + "B".repeat(2 * Mi) + rawDiagnostic);
    const replay = await poll();
    assert.equal(replay.output, result.output);
    assert.equal(replay.outputOmitted, result.outputOmitted);
    assert.equal(replay.fullOutputComplete, true);
    assert.equal(fs.existsSync(spool), false);
  });

  test("post-exit idle cutoff retires dangling streams without flushing incomplete UTF-8", { timeout: 15000 }, async t => {
    const directory = fs.mkdtempSync(join(tmpdir(), "metis-exec-late-tail-"));
    const release = join(directory, "release"), emitted = join(directory, "emitted"), rootExit = join(directory, "root-exit");
    const prefix = "captured-prefix-".repeat(140_000);
    const { manager, exec } = nativeExec(t, { maxSessionBufferChars: 1024 });
    let exits = 0;
    manager.onSessionChange(reason => { if (reason === "exit") exits++; });
    const child = `
      const fs = require("node:fs");
      process.stdout.on("error", () => {});
      process.stdout.write('captured-prefix-'.repeat(140_000), () =>
        process.stdout.write(Buffer.from([0xf0, 0x9f]), () => process.send("ready")));
      const deadline = Date.now() + 5000;
      const timer = setInterval(() => {
        if (fs.existsSync(${JSON.stringify(release)})) {
          clearInterval(timer);
          process.stdout.write(Buffer.from([0x99, 0x82]), error =>
            fs.writeFileSync(${JSON.stringify(emitted)}, error ? error.code : "tail"));
        } else if (Date.now() >= deadline) {
          clearInterval(timer);
          fs.writeFileSync(${JSON.stringify(emitted)}, "timeout");
        }
      }, 10);
    `;
    const script = `const child = require("node:child_process").spawn(process.execPath, ["-e", ${JSON.stringify(child)}],
      { stdio: ["ignore", 1, 2, "ipc"] }); child.once("message", () => {
        setInterval(() => { if (require("node:fs").existsSync(${JSON.stringify(rootExit)})) process.exit(0); }, 10);
      });`;
    try {
      const running = await exec(script, { yield_time_ms: 250, max_output_tokens: 16, archiveDirectory: directory });
      assert.equal(typeof running.session_id, "number", "observe an exposed session before the root exits");
      assert.doesNotMatch(running.output, /\uFFFD/, "initial delivery preserves the unfinished character");
      fs.writeFileSync(rootExit, "exit");
      const result = await manager.write({ session_id: running.session_id, yield_time_ms: 1000, max_output_tokens: 16 });
      fs.writeFileSync(release, "emit");
      const deadline = Date.now() + 5000;
      while (!fs.existsSync(emitted) && Date.now() < deadline)
        await new Promise(resolve => setTimeout(resolve, 10));
      assert.equal(fs.readFileSync(emitted, "utf8"), "tail", "the descendant actually emits the late bytes through its inherited pipe");
      assert.equal(result.exit_code, 0, "the host retires the exited parent before the descendant is released");
      assert.doesNotMatch(result.output, /\uFFFD/, "host inactivity is not stream EOF and cannot flush a half character");
      assert.equal(fs.readFileSync(result.fullOutputPath, "utf8"), prefix, "the durable captured prefix excludes the actually emitted late bytes");
      assert.equal(result.fullOutputComplete, false, "an archive stopped before pipe closure cannot claim complete output");
      assert.match(result.fullOutputError, /output streams.*closed|later output/i);
      assert.equal(exits, 1);
      assert.equal(manager.hasSession(1), false);
      const replay = await manager.write({ session_id: 1 });
      assert.equal(replay.exit_code, 0);
      assert.doesNotMatch(replay.output, /\uFFFD/, "completed replay does not flush the unfinished character");
      assert.equal(replay.fullOutputComplete, false, "completed replay retains capture incompleteness");
      assert.equal(replay.fullOutputPath, result.fullOutputPath);
      assert.equal(fs.readFileSync(replay.fullOutputPath, "utf8"), prefix);
    } finally {
      fs.writeFileSync(rootExit, "exit");
      fs.writeFileSync(release, "emit");
      const deadline = Date.now() + 5000;
      while (!fs.existsSync(emitted) && Date.now() < deadline)
        await new Promise(resolve => setTimeout(resolve, 10));
      fs.rmSync(directory, { recursive: true, force: true });
    }
  });

  test(
    "one failed spool removal does not prevent other sessions from releasing resources",
    { timeout: 15_000 },
    async (t) => {
      const directories = trackExecSpools(t);
      const manager = createExecSessionManager({
        bridgeBinaryPath: () => binary,
        minNonInteractiveExecYieldTimeMs: 250,
      });
      t.after(async () => {
        await manager.shutdown().catch(() => {});
        for (const path of directories) fs.rmSync(path, { recursive: true, force: true });
      });
      const sessions = [];
      for (let i = 0; i < 2; i++) {
        const session = await manager.exec(
          command(`process.stdout.write("x".repeat(${2 * Mi})); setInterval(() => {}, 1000)`, { yield_time_ms: 250 }),
          process.cwd(),
        );
        assert.equal(typeof session.session_id, "number");
        sessions.push(session.session_id);
      }
      // The yield can return IDs before background output has spilled to disk.
      const deadline = performance.now() + 5_000;
      while (directories.length < sessions.length && performance.now() < deadline) await delay(20);
      assert.equal(directories.length, sessions.length, "both sessions must have a spool before shutdown");
      const remove = fs.rmSync;
      let failed = false;
      t.mock.method(fs, "rmSync", (path, options) => {
        if (!failed && path === directories[0]) {
          failed = true;
          throw new Error("cleanup EIO injected");
        }
        return remove(path, options);
      });
      await assert.rejects(
        manager.shutdown(),
        (error) =>
          error instanceof AggregateError &&
          error.errors.some((failure) => /cleanup EIO injected/.test(failure.message)),
      );
      assert.equal(fs.existsSync(directories[1]), false);
      for (const id of sessions) assert.equal(manager.hasSession(id), false);
    },
  );

  test(
    "live write_stdin truncation below launch archive threshold preserves full archive through exit",
    { timeout: 15_000 },
    async (t) => {
      const archiveDir = temporaryDirectory(t);
      const { manager } = nativeExec(t);
      const payload = "A".repeat(20_000) + "\n";
      const script = [
        "process.stdin.resume();",
        "process.stdin.on('data', (d) => {",
        "  const s = d.toString();",
        "  if (s.includes('go')) process.stdout.write('A'.repeat(20000) + '\\n');",
        "  if (s.includes('bye')) process.exit(0);",
        "});",
      ].join(" ");
      const started = await manager.exec(
        command(script, { tty: true, yield_time_ms: 250, max_output_tokens: 10_000, archiveDirectory: archiveDir }),
        process.cwd(),
      );
      assert.equal(typeof started.session_id, "number");
      const polled = await manager.write({
        session_id: started.session_id,
        chars: "go\n",
        yield_time_ms: 1_000,
        max_output_tokens: 100,
      });
      assert.ok(polled.output.length < payload.length, "live poll must truncate output");
      assert.ok(polled.fullOutputPath, "live truncated poll must return fullOutputPath");
      assert.equal(fs.existsSync(polled.fullOutputPath), true);
      const exited = await manager.write({
        session_id: started.session_id,
        chars: "bye\n",
        yield_time_ms: 2_000,
        max_output_tokens: 10_000,
      });
      assert.equal(exited.exit_code, 0);
      assert.equal(exited.fullOutputPath, polled.fullOutputPath);
      const archived = fs.readFileSync(exited.fullOutputPath, "utf8");
      assert.ok(archived.includes("A".repeat(20_000)), "archive must retain full omitted live output");
    },
  );

  test(
    "trailing stdout carriage return emits newline before interleaved stderr arrives",
    { timeout: 15_000 },
    async (t) => {
      const { manager } = nativeExec(t);
      const script = [
        "process.stdout.write('OUT\\r');",
        "setTimeout(() => {",
        "  process.stderr.write('ERR\\n');",
        "  setTimeout(() => process.exit(0), 150);",
        "}, 150);",
      ].join(" ");
      const result = await manager.exec(
        command(script, { tty: false, yield_time_ms: 5_000 }),
        process.cwd(),
      );
      assert.equal(result.exit_code, 0);
      assert.equal(result.output, "OUT\nERR\n");
    },
  );
});
