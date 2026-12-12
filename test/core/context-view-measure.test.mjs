import test from "node:test";
import assert from "node:assert/strict";
import { buildDiffPreviewLines, buildInjectionsSnapshot, filterInjectionGroups } from "../../src/context-view/injections.ts";
import {
  analyzeSystemPrompt,
  buildSnapshotFromItems,
  charTokens,
  diffWords,
  findPromptSections,
  measureTokenDiff,
} from "../../src/context-view/measure.ts";
import { buildUsageMap, calculateFitMapScale, computeUsage, formatPreviewText } from "../../src/context-view/usage.ts";

test("analyzeSystemPrompt splits XML sections, ignores fenced tags, and avoids double-counting tool snippets", () => {
  const prompt = [
    "You are Pi.",
    "<tools>",
    "- read: Read a file",
    "- custom_search: Search workspace",
    "</tools>",
    "<rules>",
    "- Prefer targeted reads",
    "</rules>",
    "<docs>",
    "```xml\n<tools>\nfake\n</tools>\n```",
    "</docs>",
    "<project_context>",
    '<project_instructions path="/home/u/repo/AGENTS.md">\nFollow strict rules.\n</project_instructions>',
    "</project_context>",
    "<skills>",
    "<available_skills><skill><name>debug</name><description>Find bugs</description><location>/s/debug</location></skill></available_skills>",
    "</skills>",
    "<model>",
    "You are powered by the model mock-model.",
    "</model>",
    "<cwd>\n/home/u/repo\n</cwd>",
    "Extra prompt note from my-ext plugin",
  ].join("\n");

  const sections = findPromptSections(prompt);
  assert.deepEqual(sections.map((s) => s.name), ["tools", "rules", "docs", "project_context", "skills", "model", "cwd"]);

  const items = analyzeSystemPrompt(
    prompt,
    { homeDir: "/home/u" },
    [
      {
        name: "read",
        description: "Read file",
        parametersJson: "{}",
        snippet: "Read a file",
        guidelines: [],
        source: "builtin",
      },
      {
        name: "custom_search",
        description: "Search files",
        parametersJson: '{"q":"string"}',
        snippet: "Search workspace",
        guidelines: ["Prefer targeted reads"],
        source: "npm:my-ext",
      },
    ],
    [{ source: "npm:my-ext" }],
  );

  const sys = items.find((i) => i.id === "base-prompt");
  assert.ok(sys);
  const modelSection = sys.sections?.find((s) => s.label === "Model");
  assert.ok(modelSection);
  assert.match(modelSection.text, /mock-model/);
  const customTool = items.find((i) => i.label === "custom_search");
  assert.ok(customTool);
  const promptRefSections = (customTool.sections ?? []).filter((s) => s.countedInSystemPrompt);
  assert.equal(promptRefSections.length, 2);
  assert.equal(promptRefSections.reduce((s, x) => s + x.tokens, 0), 0);

  const ctxFiles = items.find((i) => i.id === "context-files");
  assert.ok(ctxFiles);
  assert.equal(ctxFiles.children?.[0]?.label, "~/repo/AGENTS.md");

  const skills = items.find((i) => i.id === "skills");
  assert.ok(skills);
  assert.equal(skills.children?.[0]?.label, "debug");

  const additions = sys.sections?.find((s) => s.label === "Extension Additions");
  assert.ok(additions);
  assert.equal(additions.injectedReferences?.[0]?.attribution, "guess");
  assert.equal(additions.injectedReferences?.[0]?.source.label, "my-ext");
});

test("computeUsage enforces thinking rules, drops excluded bash, and builds Window/Fit/overflow usage map", () => {
  const sysItems = analyzeSystemPrompt("System.", {}, []);
  const snapshot = buildSnapshotFromItems(sysItems);
  const targetModel = { provider: "anthropic", api: "anthropic-messages", id: "claude-opus" };

  const messages = [
    { role: "system", content: "Ignored in message classifier", timestamp: 1 },
    { role: "user", content: "Hello world", timestamp: 2 },
    {
      role: "assistant",
      provider: "anthropic",
      api: "anthropic-messages",
      model: "claude-opus",
      stopReason: "stop",
      timestamp: 3,
      usage: { input: 10, output: 20, cacheRead: 0, cacheWrite: 0, totalTokens: 30, reasoning: 120, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
      content: [
        { type: "thinking", thinking: "short", thinkingSignature: "sig1234567890" },
        { type: "text", text: "Answer text" },
      ],
    },
    {
      role: "assistant",
      provider: "openai",
      api: "openai-completions",
      model: "gpt-5",
      stopReason: "stop",
      timestamp: 4,
      usage: { input: 10, output: 20, cacheRead: 0, cacheWrite: 0, totalTokens: 30, reasoning: 500, cost: { input: 0, output: 0, cacheRead: 0, cacheWrite: 0, total: 0 } },
      content: [{ type: "thinking", thinking: "foreign model thinking should be dropped" }],
    },
    { role: "bashExecution", command: "ls", output: "file.ts", exitCode: 0, cancelled: false, truncated: false, timestamp: 5 },
    { role: "bashExecution", command: "secret", output: "ignored", exitCode: 0, cancelled: false, truncated: false, excludeFromContext: true, timestamp: 6 },
  ];

  const usage = computeUsage({
    snapshot,
    messages,
    nextRequestModel: targetModel,
    reported: { tokens: 500, contextWindow: 1000, percent: 50 },
    autoCompactReserveTokens: 200,
  });

  const thinkingCat = usage.categories.find((c) => c.id === "assistant-thinking");
  assert.ok(thinkingCat);
  assert.equal(thinkingCat.tokens, 120);
  const toolOut = usage.categories.find((c) => c.id === "tool-output");
  assert.ok(toolOut);
  assert.equal(toolOut.children?.length, 1);

  const fitScale = calculateFitMapScale({
    ...usage,
    reported: { tokens: 500, contextWindow: 200_000, percent: 0.25 },
  });
  assert.equal(fitScale, 10_000);

  const map = buildUsageMap(usage, 10, 2);
  assert.ok(map);
  assert.equal(map.cells.length, 20);
  assert.ok(map.cells.some((c) => c.fill === "buffer"));
  assert.equal(map.cells.some((c) => c.overflow), false);

  const overflowMap = buildUsageMap({
    ...usage,
    reported: { tokens: 1200, contextWindow: 100, percent: 1200 },
  }, 10, 2);
  assert.ok(overflowMap?.cells.some((c) => c.overflow));

  assert.equal(formatPreviewText('<skill name="foo">\nhello\n</skill>'), "[Skill: foo]\nhello");
});

test("measureTokenDiff reconciles exactly and injections filter & diff preview work", () => {
  const before = "Alpha beta gamma delta";
  const after = "Alpha beta EPSILON delta zeta";
  const diff = measureTokenDiff({ text: before, tokens: charTokens(before.length) }, { text: after, tokens: charTokens(after.length) });
  assert.ok(diff);
  assert.equal(charTokens(before.length) + diff.added - diff.removed, charTokens(after.length));
  assert.ok(diffWords(before, after).some((p) => p.type === "added" && p.text.includes("EPSILON")));

  const lines = buildDiffPreviewLines(before, after);
  assert.ok(lines.some((l) => l.kind === "added"));
  assert.ok(lines.some((l) => l.kind === "removed"));

  const snap = buildInjectionsSnapshot({
    systemPrompt: "Base prompt",
    options: {},
    allTools: [],
    activeToolNames: [],
    baselineMessages: [],
    roster: [],
    request: {
      id: 1,
      capturedAt: Date.now(),
      leafId: null,
      systemPrompt: "Forced prompt text",
      forcedPrompt: "Forced prompt text",
      hiddenTools: [],
      systemChanges: [],
      conversationChanges: [{
        change: "added",
        role: "custom",
        label: "custom:note",
        customType: "note",
        text: "Injected secret needle",
        tokens: 6,
      }],
      requestMessages: [],
    },
  });
  assert.equal(snap.groups.length, 2);
  const byName = filterInjectionGroups(snap.groups, "note", "name");
  assert.equal(byName.length, 1);
  const byContent = filterInjectionGroups(snap.groups, "needle", "content");
  assert.equal(byContent.length, 1);
});
