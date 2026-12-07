import test from "node:test";
import assert from "node:assert/strict";
import { appendFileSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { collectUsageData, parseSessionBuffer } from "../../src/usage/collector.ts";
import { buildGraphModel, UsageController } from "../../src/usage/controller.ts";
import { projectLabelFromCwd } from "../../src/usage/insights.ts";

function makeTempDir(t) {
  const dir = mkdtempSync(join(tmpdir(), "metis-usage-"));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

function jsonl(entries) {
  return `${entries.map((e) => JSON.stringify(e)).join("\n")}\n`;
}

test("usage collector parses JSONL, handles incremental byte-offset tail growth, and reconciles subagents & dedupe", async (t) => {
  const dir = makeTempDir(t);
  const sessionsDir = join(dir, "sessions");
  const cachePath = join(dir, "usage-cache.json");
  mkdirSync(sessionsDir, { recursive: true });

  const now = new Date("2026-06-15T12:00:00Z");
  const t1 = new Date("2026-06-15T10:00:00Z").getTime();
  const t2 = new Date("2026-06-15T10:10:00Z").getTime();
  const t3 = new Date("2026-06-15T10:12:00Z").getTime();

  const childFile = join(sessionsDir, "parent", "run-abc", "run-0", "session.jsonl");
  mkdirSync(join(sessionsDir, "parent", "run-abc", "run-0"), { recursive: true });
  writeFileSync(childFile, jsonl([
    { type: "session", id: "child-1", cwd: "/home/alice/work/app" },
    {
      type: "message",
      timestamp: t2,
      message: {
        role: "assistant",
        provider: "openai",
        model: "gpt-5-mini",
        timestamp: t2,
        usage: { input: 500, output: 100, cacheRead: 0, cacheWrite: 0, cost: { total: 0.25 } },
      },
    },
  ]));

  const parentFile = join(sessionsDir, "parent.jsonl");
  writeFileSync(parentFile, jsonl([
    { type: "session", id: "sess-1", cwd: "/home/alice/work/app/.worktrees/feat" },
    { type: "thinking_level_change", thinkingLevel: "high" },
    {
      type: "message",
      timestamp: t1,
      message: {
        role: "assistant",
        provider: "anthropic",
        model: "claude-sonnet",
        timestamp: t1,
        usage: { input: 1000, output: 400, cacheRead: 25_000, cacheWrite: 500, reasoning: 120, cost: { total: 2.0 } },
      },
    },
    {
      type: "message",
      id: "tool-1",
      timestamp: t2,
      message: {
        role: "toolResult",
        toolName: "subagent",
        timestamp: t2,
        details: { runId: "run-abc", results: [{ usage: { input: 500, output: 100, cost: 0.25 } }] },
        usage: { input: 500, output: 100, cost: { total: 0.25 } },
      },
    },
    {
      type: "message",
      timestamp: t1,
      message: {
        role: "assistant",
        provider: "faux-provider",
        model: "fake",
        timestamp: t1,
        usage: { input: 999, output: 999, cost: { total: 99 } },
      },
    },
  ]));

  const branchCopy = join(sessionsDir, "parent-branch.jsonl");
  writeFileSync(branchCopy, readFileSync(parentFile));

  const first = await collectUsageData({ sessionsDir, cachePath, now });
  assert.ok(first);
  assert.equal(first.today.totals.sessions, 2);
  assert.equal(first.today.totals.messages, 2);
  assert.ok(Math.abs(first.today.totals.cost - 2.25) < 1e-9);
  assert.equal(first.today.providers.has("Tools"), false);
  assert.equal(first.today.providers.has("faux-provider"), false);

  appendFileSync(parentFile, jsonl([
    { type: "thinking_level_change", thinkingLevel: "max" },
    {
      type: "message",
      timestamp: t3,
      message: {
        role: "assistant",
        provider: "anthropic",
        model: "claude-sonnet",
        timestamp: t3,
        usage: { input: 2000, output: 300, cacheRead: 0, cacheWrite: 0, cost: { total: 1.5 } },
      },
    },
  ]));

  const second = await collectUsageData({ sessionsDir, cachePath, now });
  assert.ok(second);
  assert.equal(second.today.totals.messages, 3);
  assert.ok(Math.abs(second.today.totals.cost - 3.75) < 1e-9);
  const ttlAlarm = second.today.insights.insights.find((i) => i.kind === "alarm" && i.headline.includes("after a break"));
  assert.ok(ttlAlarm);
});

test("parseSessionBuffer handles large toolResult fast byte scanner and projectLabelFromCwd normalizes paths", async () => {
  const padding = "x".repeat(70 * 1024);
  const line = JSON.stringify({
    type: "message",
    id: "tr-big",
    timestamp: 1_700_000_000_000,
    message: {
      role: "toolResult",
      toolName: "subagent",
      content: [{ type: "text", text: padding }],
      details: { runId: "r1", results: [{ sessionFile: "child.jsonl", usage: { input: 10, output: 5, cost: 0.01 } }] },
      usage: { input: 10, output: 5, cost: { total: 0.01 } },
      timestamp: 1_700_000_000_000,
    },
  });
  const parsed = await parseSessionBuffer(Buffer.from(`${line}\n`));
  assert.equal(parsed.toolUsages.length, 1);
  assert.equal(parsed.toolUsages[0]?.runId, "r1");
  assert.equal(parsed.toolUsages[0]?.children.length, 1);
  assert.equal(parsed.toolUsages[0]?.reportedUsage?.cost, 0.01);

  assert.equal(projectLabelFromCwd("/home/bob/proj/repo/.worktrees/w1/sub"), "~/proj/repo");
  assert.equal(projectLabelFromCwd("C:\\Users\\bob\\dev\\metis\\src"), "~/dev/metis");
  assert.equal(projectLabelFromCwd("D:\\work\\repo\\nested"), "work/repo");
});

test("buildGraphModel and UsageController filter, hide, memoize, and export CSV/JSON", async (t) => {
  const dir = makeTempDir(t);
  const sessionsDir = join(dir, "sessions");
  const exportDir = join(dir, "exports");
  mkdirSync(sessionsDir, { recursive: true });
  writeFileSync(join(dir, "metis-pi.toml"), `[usage]\nrememberView = true\nrememberPeriod = true\nexportDir = ${JSON.stringify(exportDir)}\n`);

  const now = new Date("2026-06-15T15:00:00Z");
  const h1 = new Date("2026-06-15T11:00:00Z").getTime();
  const h2 = new Date("2026-06-15T13:00:00Z").getTime();
  writeFileSync(join(sessionsDir, "s1.jsonl"), jsonl([
    { type: "session", id: "s1", cwd: "/home/u/a/b" },
    {
      type: "message",
      timestamp: h1,
      message: {
        role: "assistant",
        provider: "openai",
        model: "gpt-5",
        timestamp: h1,
        usage: { input: 1000, output: 500, cacheRead: 0, cacheWrite: 0, cost: { total: 1.0 } },
      },
    },
    {
      type: "message",
      timestamp: h2,
      message: {
        role: "assistant",
        provider: "anthropic",
        model: "claude-opus",
        timestamp: h2,
        usage: { input: 2000, output: 500, cacheRead: 0, cacheWrite: 0, cost: { total: 4.0 } },
      },
    },
  ]));

  const collected = await collectUsageData({ sessionsDir, cachePath: null, now });
  assert.ok(collected);

  const g = buildGraphModel(collected.hourly, {
    period: "today",
    metric: "cost",
    groupBy: "provider",
    cumulative: true,
    bounds: collected.bounds,
  });
  assert.equal(g.series[0]?.label, "Total");
  assert.equal(g.series.length, 3);
  assert.ok(Math.abs(g.yMax - 5.0) < 1e-9);

  const ctrl = new UsageController({
    agentDir: dir,
    collect: async () => collected,
  });
  await ctrl.start();
  let st = ctrl.getState();
  assert.equal(st.status, "ready");
  assert.equal(st.view, "graph");

  ctrl.handleAction("set_view", { view: "table" });
  ctrl.handleAction("set_period", { period: "today" });
  ctrl.handleAction("set_filter", { filter: "opus" });
  st = ctrl.getState();
  assert.equal(st.table?.rows.length, 1);
  assert.equal(st.table?.rows[0]?.provider, "anthropic");
  assert.equal(st.table?.sliced, true);

  ctrl.handleAction("export");
  st = ctrl.getState();
  assert.equal(st.noticeTone, "success");
  assert.match(st.notice, /Saved /);

  ctrl.handleAction("set_view", { view: "insights" });
  ctrl.handleAction("export");
  st = ctrl.getState();
  assert.equal(st.noticeTone, "success");
  ctrl.dispose();
});
