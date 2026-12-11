import test from "node:test";
import assert from "node:assert/strict";
import { loadConfig, DEFAULT_CONFIG } from "../../src/appearance/config.ts";
import {
  readMetisConfig, updateMetisConfig, parseMetisConfig, defaultMetisConfig, renderMetisConfig,
  initializeMetisConfig, isMetisConfigTable, syncMetisConfig, metisConfigBackupDir, findMissingMetisConfigKeys,
} from "../../src/configuration/store.ts";
import { readWebAccessConfig, updateWebAccessConfig } from "../../src/configuration/web-access.ts";
import { writeFileSync, readFileSync, rmSync, readdirSync, existsSync, mkdirSync } from "node:fs";
import { join } from "node:path";
import { stringify } from "smol-toml";
import { createWorkDirectory } from "../helpers/temp-dir.mjs";

const tomlReader = (text: string) => (path: string) => path.endsWith("metis-pi.toml") ? text : undefined;
function table(value: unknown): Record<string, unknown> {
  assert.ok(isMetisConfigTable(value), "expected a configuration table");
  return value;
}

test("web credentials remain outside TOML and preference updates never rewrite them", (t) => {
  const dir = createWorkDirectory("web-config-");
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const jsonPath = join(dir, "web-search.json"), tomlPath = join(dir, "metis-pi.toml");
  const credentials = {
    openaiApiKey: "$METIS_TEST_OPENAI_KEY", tinyfishApiKey: "!printf synthetic-key",
    degoogHeaders: { Authorization: "Bearer synthetic-token" }, proxy: "http://user:synthetic-password@localhost:8080",
  };
  const original = JSON.stringify({ ...credentials, provider: "brave", workflow: "auto-summary", pdf: { enabled: false } });
  writeFileSync(jsonPath, original);
  assert.equal(initializeMetisConfig(dir).created, true);
  assert.equal(readFileSync(jsonPath, "utf8"), original);
  assert.equal(readWebAccessConfig(dir)["openaiApiKey"], credentials.openaiApiKey);
  assert.doesNotMatch(readFileSync(tomlPath, "utf8"), /METIS_TEST_OPENAI_KEY|synthetic-(key|token|password)|openaiApiKey|degoogHeaders/);
  updateMetisConfig(dir, { sessionRecall: { queryModel: "openai/recall" } });
  updateWebAccessConfig(dir, { provider: "exa", workflow: "none" });
  assert.equal(readWebAccessConfig(dir)["provider"], "exa");
  assert.equal(table(readMetisConfig(dir).config["sessionRecall"])["queryModel"], "openai/recall");
  assert.equal(readFileSync(jsonPath, "utf8"), original);
  assert.throws(() => updateWebAccessConfig(dir, { openaiApiKey: "synthetic-key" }), /web-search.json/);
  const mixed = JSON.stringify({ ...credentials, provider: "brave", workflow: "auto-summary" });
  writeFileSync(jsonPath, mixed);
  updateMetisConfig(dir, { appearance: { enabled: false } });
  assert.equal(readFileSync(jsonPath, "utf8"), mixed);
  assert.equal(readWebAccessConfig(dir)["provider"], "exa");
  assert.equal(readWebAccessConfig(dir)["workflow"], "none");
  writeFileSync(tomlPath, '[webAccess]\nopenaiApiKey="synthetic-key"\n');
  assert.throws(() => readWebAccessConfig(dir), /credentials belong in web-search.json/);
});

test("missing file yields defaults", () => {
  const { config, problems } = loadConfig(undefined, () => undefined);
  assert.deepEqual(config, DEFAULT_CONFIG);
  assert.equal(problems.length, 0);
});

test("footer disclosure TOML booleans default to folded and reject non-booleans", () => {
  const defaults = loadConfig(undefined).config.footer;
  assert.equal(defaults.locationExpanded, false);
  assert.equal(defaults.pruneExpanded, false);
  const loaded = loadConfig("/agent", path => path.endsWith("metis-pi.toml")
    ? '[appearance.footer]\nlocationExpanded=true\npruneExpanded="yes"\n' : undefined);
  assert.equal(loaded.config.footer.locationExpanded, true);
  assert.equal(loaded.config.footer.pruneExpanded, false);
  assert.deepEqual(loaded.problems, ["footer.pruneExpanded: expected boolean, got string — using false"]);
});

test("partial appearance settings merge over defaults", () => {
  const source = stringify({ appearance: { thinking: { rail: false } } });
  const { config, problems } = loadConfig("/agent", tomlReader(source));
  assert.equal(config.thinking.rail, false);
  assert.equal(config.thinking.completed, DEFAULT_CONFIG.thinking.completed);
  assert.deepEqual(problems, []);
});

test("malformed TOML is reported and defaults are used", () => {
  const { config, problems } = loadConfig("/agent", tomlReader("[broken"));
  assert.deepEqual(config, DEFAULT_CONFIG);
  assert.equal(problems.length, 1);
  assert.match(problems[0]!, /invalid TOML/);
});

test("numeric options preserve clamp versus reject boundaries", () => {
  for (const [section, key, min, max, clamps] of [
    ["thinking", "peekLines", 1, 40, true],
    ["working", "animationIntervalMs", 32, 1000, true],
    ["writePreview", "rows", 0, 64, false],
    ["fullscreen", "marginX", 0, 8, false],
    ["fullscreen", "minWidth", 40, 400, false],
  ] as const) {
    const fallback = (DEFAULT_CONFIG[section] as Record<string, unknown>)[key];
    for (const [value, expected, errors] of [
      [undefined, fallback, 0], ["3", fallback, 1],
      [min, min, 0], [max, max, 0], [min + 0.9, min, 0],
      [min - 1, clamps ? min : fallback, clamps ? 0 : 1],
      [max + 1, clamps ? max : fallback, clamps ? 0 : 1],
    ]) {
      const { config, problems } = loadConfig("/agent", tomlReader(stringify({ appearance: { [section]: { [key]: value } } })));
      assert.equal((config[section] as Record<string, unknown>)[key], expected, `${section}.${key}=${value}`);
      assert.equal(problems.length, errors);
    }
  }
});

test("invalid sections and fields report actual defaults without sharing mutable defaults", () => {
  const loaded = loadConfig("/agent", tomlReader(stringify({ appearance: {
    thinking: { completed: "invalid", rail: "false" },
    composer: false,
    footer: { enabled: false, unknown: true },
    glyphs: { include: ["★", "★", "😀", "ascii", 4] },
  } })));
  assert.equal(loaded.config.thinking.completed, "collapsed");
  assert.deepEqual(loaded.config.composer, DEFAULT_CONFIG.composer);
  assert.deepEqual(loaded.config.footer, { ...DEFAULT_CONFIG.footer, enabled: false });
  assert.deepEqual(loaded.config.glyphs.include, ["★", "😀"]);
  assert.equal(loaded.problems.length, 5);
  assert.match(loaded.problems[0]!, /using "collapsed"/);
  assert.match(loaded.problems[1]!, /thinking.rail: expected boolean/);
  loaded.config.glyphs.include.push("✓");
  assert.deepEqual(loadConfig(undefined).config.glyphs.include, []);
});

test("readable rendering retains default annotations without changing serialized values", () => {
  const config = defaultMetisConfig();
  table(table(config.appearance).thinking).peekLines = 17;
  table(config.dynamicAgents).groups = [{ id: "example", file: "AGENTS.md", include: ["p/*"], exclude: [] }];
  config.future = { text: '[appearance]\nenabled = false\n# not a config comment', "quoted.key": '"quoted" # value',
    mixed: [1, { nested: true }], date: parseMetisConfig("value = 2026-10-08").value };
  config["quoted table"] = { enabled: true };
  const rendered = renderMetisConfig(config);
  assert.deepEqual(parseMetisConfig(rendered), parseMetisConfig(stringify(config)));
  assert.match(rendered, /# 1\. 显示界面 \/ Appearance/);
  assert.match(rendered, /# 5a\. 高级摘要预算/);
  assert.match(rendered, /peek 窗口行数.*\nrail = true\npeekLines = 17/);
  assert.match(rendered, /\[\[dynamicAgents.groups\]\]/);
});

test("global saves retain defaults, annotations, unknown fields and other owners", t => {
  const dir = createWorkDirectory("metis-config-");
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const path = join(dir, "metis-pi.toml"), initialConfig = defaultMetisConfig();
  table(table(initialConfig.execution).tools).autoReasoning = true;
  writeFileSync(path, renderMetisConfig(initialConfig) + '\n[futureDate]\nday=2026-10-08\nclock=12:30:00\n');
  updateMetisConfig(dir, { future: { opaque: [1, 2] }, execution: { ui: { toolRenaming: false } } });
  updateMetisConfig(dir, { contextPrune: { minBatchChars: 1234 } });
  const config = readMetisConfig(dir).config;
  assert.deepEqual(table(config.future).opaque, [1, 2]);
  assert.equal(table(table(config.execution).ui).toolRenaming, false);
  assert.equal(table(table(config.execution).tools).autoReasoning, true);
  assert.equal(table(config.contextPrune).minBatchChars, 1234);
  assert.match(readFileSync(path, "utf8"), /# 5a\. 高级摘要预算/);
  assert.match(readFileSync(path, "utf8"), /day = 2026-10-08\n/);
  assert.match(readFileSync(path, "utf8"), /clock = 12:30:00(?:\.0+)?\n/);
  writeFileSync(path, "[broken");
  assert.throws(() => updateMetisConfig(dir, { appearance: { enabled: true } }), /invalid TOML/);
  assert.equal(readFileSync(path, "utf8"), "[broken");
});

test("initialization leaves existing TOML preferences unchanged", t => {
  const dir = createWorkDirectory("metis-recall-config-");
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const configPath = join(dir, "metis-pi.toml");
  assert.equal(readMetisConfig(dir).present, false);
  assert.equal(initializeMetisConfig(dir).created, true);
  assert.equal(readMetisConfig(dir).present, true);
  for (const selection of [undefined, "openai/current-choice", "default"]) {
    const original = selection === undefined ? "" : stringify({ sessionRecall: { queryModel: selection } });
    writeFileSync(configPath, original);
    assert.equal(table(readMetisConfig(dir).config.sessionRecall).queryModel, selection ?? "default");
    assert.equal(initializeMetisConfig(dir).created, false);
    assert.equal(table(readMetisConfig(dir).config.sessionRecall).queryModel, selection ?? "default");
    assert.equal(readFileSync(configPath, "utf8"), original);
  }
});

test("default config exposes [toolRetention] global defaults", () => {
  const retention = table(defaultMetisConfig().toolRetention);
  assert.equal(retention.enabled, true);
  assert.equal(retention.topK, 5);
  assert.equal(retention.recencyTurns, 2);
  assert.equal(retention.maxRetained, 8);
  const goal = table(defaultMetisConfig().goal);
  assert.equal(goal.maxRounds, 50);
  const judge = table(goal.judge);
  assert.equal(judge.enabled, true);
  assert.equal(judge.maxToolCalls, 6);
  assert.equal(judge.timeoutMs, 60000);
  assert.equal(judge.maxParseFailures, 3);
  assert.equal(judge.maxTransportFailures, 5);
});

test("syncMetisConfig backs up verbatim, forks local overrides onto new defaults, and is idempotent", (t) => {
  const dir = createWorkDirectory("metis-sync-");
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const configPath = join(dir, "metis-pi.toml");
  const guidePath = join(dir, "metis-pi-config.md");
  const backupDir = metisConfigBackupDir(dir);

  // Absent config stays absent and creates no backup.
  const absent = syncMetisConfig(dir);
  assert.equal(absent.status, "absent");
  assert.deepEqual(absent.addedKeys, []);
  assert.equal(existsSync(configPath), false);
  assert.equal(existsSync(backupDir), false);

  // Seed an older/partial config with user comments, overrides, custom tables, and TOML dates.
  const originalRaw = [
    "# my personal header note",
    "[appearance.thinking]",
    'streaming = "full"',
    "peekLines = 15",
    "",
    "[lsp.servers.typescript]",
    'command = ["typescript-language-server", "--stdio"]',
    'extensions = [".ts"]',
    "",
    "[subagents.profiles.custom]",
    'tools = ["read"]',
    "",
    "[webAccess.searchRouting]",
    'providers = ["exa"]',
    "",
    "[futureDate]",
    "day = 2026-10-08",
    "",
  ].join("\n");
  writeFileSync(configPath, originalRaw, "utf8");
  writeFileSync(guidePath, "stale-guide\n", "utf8");

  const updated = syncMetisConfig(dir, { now: new Date(2026, 11, 11, 13, 0, 5) });
  assert.equal(updated.status, "updated");
  assert.ok(updated.backupPath && existsSync(updated.backupPath));
  assert.equal(readFileSync(updated.backupPath, "utf8"), originalRaw, "backup must preserve exact raw original");
  assert.ok(updated.addedKeys.includes("toolSummary.enabled"));
  assert.ok(updated.addedKeys.includes("goal.maxRounds"));
  assert.ok(updated.addedKeys.includes("sessionStorage.format"));
  assert.equal(updated.guideUpdated, true);
  assert.notEqual(readFileSync(guidePath, "utf8"), "stale-guide\n");

  const synced = parseMetisConfig(readFileSync(configPath, "utf8"), configPath);
  assert.deepEqual(findMissingMetisConfigKeys(defaultMetisConfig(), synced), []);
  assert.equal(table(table(synced.appearance).thinking).streaming, "full");
  assert.equal(table(table(synced.appearance).thinking).peekLines, 15);
  assert.deepEqual(table(table(table(synced.lsp).servers).typescript).extensions, [".ts"]);
  assert.deepEqual(table(table(table(synced.subagents).profiles).custom).tools, ["read"]);
  assert.deepEqual(table(table(synced.webAccess).searchRouting).providers, ["exa"]);
  assert.equal(table(synced.toolSummary).enabled, true);
  assert.equal(table(synced.goal).maxRounds, 50);
  assert.match(readFileSync(configPath, "utf8"), /day = 2026-10-08/);

  // Re-running sync on an up-to-date config is a clean no-op with no additional backup.
  const beforeText = readFileSync(configPath, "utf8");
  const second = syncMetisConfig(dir, { now: new Date(2026, 11, 11, 13, 0, 6) });
  assert.equal(second.status, "current");
  assert.deepEqual(second.addedKeys, []);
  assert.equal(second.backupPath, undefined);
  assert.equal(second.guideUpdated, false);
  assert.equal(readFileSync(configPath, "utf8"), beforeText);
  assert.equal(readdirSync(backupDir).length, 1);
});

test("syncMetisConfig fails closed on invalid TOML and manages backup uniqueness and retention", (t) => {
  const dir = createWorkDirectory("metis-sync-safety-");
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const configPath = join(dir, "metis-pi.toml");
  const backupDir = metisConfigBackupDir(dir);

  writeFileSync(configPath, "[broken\n", "utf8");
  assert.throws(() => syncMetisConfig(dir), /invalid TOML/);
  assert.equal(readFileSync(configPath, "utf8"), "[broken\n");
  assert.equal(existsSync(backupDir), false);

  mkdirSync(backupDir, { recursive: true });
  writeFileSync(join(backupDir, "keep-manual-note.txt"), "do-not-delete\n", "utf8");

  const fixedTime = new Date(2026, 11, 11, 13, 1, 0);
  const backups: string[] = [];
  for (let i = 0; i < 3; i++) {
    writeFileSync(configPath, `[appearance]\nenabled = ${i % 2 === 0}\n`, "utf8");
    const result = syncMetisConfig(dir, { now: fixedTime, maxBackups: 2 });
    assert.equal(result.status, "updated");
    assert.ok(result.backupPath);
    backups.push(result.backupPath);
  }
  assert.equal(new Set(backups).size, 3, "same-second backups must allocate unique paths");
  const remaining = readdirSync(backupDir);
  assert.ok(remaining.includes("keep-manual-note.txt"), "unrelated files in backup dir must never be pruned");
  const managed = remaining.filter(name => name.endsWith(".toml"));
  assert.equal(managed.length, 2, "retention keeps only maxBackups managed backups");
});
