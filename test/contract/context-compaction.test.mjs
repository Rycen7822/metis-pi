import assert from "node:assert/strict";
import test from "node:test";
import { ModelRegistry } from "@earendil-works/pi-coding-agent";
import { contentText } from "@earendil-works/pi-ai";
import { getBuiltinModels } from "@earendil-works/pi-ai/providers/all";
import {
  assistant, compactions, completed, createCompactionHost as host, key, model, responsesModel, sse, user,
} from "../helpers/codex-compaction.mjs";

function replies(text) {
  const part = { type: "output_text", text, annotations: [] };
  const item = { type: "message", id: "summary", role: "assistant", status: "completed", content: [part] };
  return sse([
    { type: "response.created", response: { id: "r", status: "in_progress" } },
    { type: "response.output_item.added", output_index: 0, item: { ...item, content: [] } },
    { type: "response.content_part.added", output_index: 0, content_index: 0, part: { ...part, text: "" } },
    { type: "response.output_text.delta", output_index: 0, content_index: 0, delta: text },
    { type: "response.output_item.done", output_index: 0, item },
    completed([item]),
  ]);
}
const legacy = paths => "\n\n<read-files>\n" + paths.join("\n") + "\n</read-files>";
const joinSplit = "\n\n---\n\n**Turn Context (split turn):**\n\n";
const body = (h, index = -1) => JSON.stringify(h.bodies.at(index));
const handoff = progress => [
  "## Goal\nComplete the current task.",
  `## Progress and decisions\n${progress}`,
  "## Constraints\nKeep the user's exact requirements.",
  "## Next steps\nVerify the remaining work.",
  "## Critical references\nNone.",
].join("\n\n");

test("opt-in text compaction removes proven old paths from the first request and its next handoff", async t => {
  const summary = handoff("Keep the tests and preserve the current constraint.");
  const selected = Array.from({ length: 19 }, (_, n) => `src/active-${n}.ts`);
  const huge = Array.from({ length: 10_000 }, (_, n) => `retired/历史-directory-${n}/payload.log`);
  const h = await host(t, {
    textCompaction: true, remoteCompaction: false, oauth: false, routeModel: responsesModel,
    normalResponse: ({ body }) => JSON.stringify(body).includes("Write a concise handoff")
      ? replies(summary + "\n<metis-key-files>" + JSON.stringify(["invented/fake.ts", ...selected]) + "</metis-key-files>")
      : replies("continue"),
  });
  const focused = h.sm.appendMessage(user("Keep the exact constraint; use " + selected.join(", ")));
  const detail = { readFiles: huge, modifiedFiles: [] };
  const original = "Original constraint survived." + legacy(huge);
  const first = h.sm.appendCompaction(original, focused, 120_000, detail);
  h.sm.appendMessage(assistant("Detailed intervening work, " + "verified material ".repeat(300)));
  const second = h.sm.appendCompaction(original + joinSplit + "Current work remains." + legacy(huge), focused, 130_000, detail);
  await h.session.prompt("Continue without a directory inventory");
  assert.match(body(h), /Original constraint survived|Current work remains/);
  assert.doesNotMatch(body(h), /retired\/|<read-files>/);
  await h.session.compact("Preserve important tests");
  assert.match(body(h), /Current work remains|Original constraint survived/);
  assert.doesNotMatch(body(h), /retired\/|<read-files>/);
  const newEntry = compactions(h).at(-1);
  assert.equal(newEntry.summary, summary);
  assert.equal(newEntry.details.keyFiles.length, 15);
  assert.deepEqual(newEntry.details.keyFiles, selected.slice(0, 15));
  assert.deepEqual(newEntry.details.readFiles, []);
  assert.equal(h.sm.getEntry(first).summary, original);
  assert.equal(h.sm.getEntry(second).details.readFiles.length, huge.length);
  await h.session.prompt("Use the current handoff");
  assert.match(body(h), /## Key files/);
  assert.match(body(h), /src\/active-14.ts/);
  assert.doesNotMatch(body(h), /invented\/fake|retired\/|metis-key-files/);
});

test("old OCC checkpoints lose only the proven mechanical footer", async t => {
  const h = await host(t, { textCompaction: true, remoteCompaction: false, oauth: false, routeModel: responsesModel });
  const tail = h.sm.appendMessage(user("Keep the required evidence"));
  const text = "[Program-retained sources]\n{}\n[Derived summary; non-authoritative]\nDo not deploy";
  const paths = ["old/archive-file.txt"];
  const entry = h.sm.appendCompaction(text + legacy(paths), tail, 800,
    { metisOcc: { source: "test-legacy-source" }, readFiles: paths, modifiedFiles: [] }, true);
  await h.session.prompt("Continue the work");
  assert.match(body(h), /Do not deploy/);
  assert.doesNotMatch(body(h), /archive-file/);
  assert.equal(h.sm.getEntry(entry).summary, text + legacy(paths));
});

test("Pi's automatic trigger dispatches to the text plugin and keeps pending user input", async t => {
  const summary = handoff("Reviewed the earlier work.");
  const h = await host(t, {
    auto: true, textCompaction: true, remoteCompaction: false, routeModel: model,
    normalResponse: ({ body }) => JSON.stringify(body).includes("Write a concise handoff") ? replies(summary) : replies("continue normally"),
  });
  await h.session.prompt("The current input must be sent verbatim");
  assert.equal(compactions(h).at(-1).summary, summary);
  assert.equal(h.bodies.length, 2);
  assert.match(body(h, 0), /## Goal.*## Progress and decisions.*## Constraints.*## Next steps.*## Critical references/);
  assert.doesNotMatch(body(h, 0), /current input must be sent verbatim/);
  assert.match(body(h), /current input must be sent verbatim/);
});

test("a metadata-only boundary entry remains a safe manual compaction cut", async t => {
  const summary = handoff("Work in progress.");
  const h = await host(t, {
    textCompaction: true, remoteCompaction: false, oauth: false, routeModel: responsesModel,
    normalResponse: () => replies(summary),
  });
  h.sm.appendMessage(user("Summarize the work so far"));
  h.sm.appendMessage(assistant("Work in progress"));
  const boundary = h.sm.appendCustomEntry("boundary", { note: "kept metadata" });
  h.sm.appendMessage(user("Keep the newest input"));
  await h.session.compact();
  const entry = compactions(h).at(-1);
  assert.equal(entry.summary, summary);
  assert.equal(entry.firstKeptEntryId, boundary);
});

test("manual compaction sends the session ID required by OpenCode Go", async t => {
  const routeModel = getBuiltinModels("opencode-go").find(candidate => candidate.id === "deepseek-v4.1-flash");
  assert.ok(routeModel, "expected the built-in OpenCode Go model");
  const summary = handoff("Continue the current work.");
  const h = await host(t, {
    textCompaction: true, remoteCompaction: false, oauth: false, routeModel,
    normalResponse: ({ headers }) => headers.has("x-opencode-session")
      ? sse([{ id: "summary", choices: [{ index: 0, delta: { content: summary }, finish_reason: "stop" }] }])
      : Response.json({ error: { type: "MissingSessionID", message: "Session ID is required" } }, { status: 400 }),
  });
  await h.session.compact();
  assert.equal(h.headers[0].get("x-opencode-session"), h.sm.getSessionId());
  assert.equal(compactions(h).at(-1).summary, summary);
});

test("unstructured text replies never replace the working context", async t => {
  const cases = [
    ["tool call as plain text", '<codemode code="list files"></codemode>'],
    ["free-form prose", "Inspection is complete. Next, verify the tests."],
    ["empty section", "## Goal\nPreserve the work.\n\n## Progress and decisions\n\n## Constraints\nKeep evidence."
      + "\n\n## Next steps\nVerify tests.\n\n## Critical references\nNone."],
  ];
  for (const [name, summary] of cases) await t.test(name, async t => {
    const h = await host(t, {
      textCompaction: true, remoteCompaction: false, oauth: false, routeModel: responsesModel,
      normalResponse: () => replies(summary),
    });
    const leaf = h.sm.getLeafId();
    await assert.rejects(h.session.compact(), /cancel/i);
    assert.equal(compactions(h).length, 0);
    assert.equal(h.sm.getLeafId(), leaf);
    assert.equal(h.bodies.length, 1, "do not retry via another summarizer");
    assert.match(h.notices.join("\n"), /incomplete handoff structure/);
  });
});

test("OpenAI remote ownership wins; one request creates an opaque checkpoint", async t => {
  const h = await host(t, { textCompaction: true, oauth: false, routeModel: responsesModel });
  await h.session.compact();
  assert.equal(h.urls.length, 1);
  assert.match(h.urls[0], /\/responses\/compact$/);
  assert.ok(compactions(h).at(-1).details[key]);
  assert.doesNotMatch(body(h), /Write a concise handoff/);
});

test("leaving a remote route compacts its verified portable text, never the marker or raw prefix", async t => {
  const h = await host(t, {
    textCompaction: true, oauth: false, routeModel: responsesModel, other: true,
    normalResponse: ({ body }) => JSON.stringify(body).includes("Write a concise handoff")
      ? replies(handoff("Restored the portable state.")) : replies("PORTABLE STATE"),
  });
  await h.session.compact();
  const remote = compactions(h).at(-1);
  await h.session.setModel(new ModelRegistry(h.runtime).find("other-codex", "other"));
  h.sm.appendMessage(assistant("Additional verified detail. ".repeat(100)));
  h.sm.appendMessage(user("Keep this on the new route"));
  const calls = h.bodies.length;
  await h.session.compact();
  assert.equal(h.bodies.length, calls + 2, "the original route materializes once before the local summary");
  assert.ok(h.bodies.at(-2).input.some(item => item.type === "compaction"));
  assert.match(body(h), /PORTABLE STATE/);
  assert.doesNotMatch(body(h), /opaque-1|old work|Metis Codex remote checkpoint/);
  assert.equal(compactions(h).at(-1).details[key], undefined);
  assert.equal(h.sm.getEntry(remote.id).summary, remote.summary);
});

test("a remote error does not fall through to a local summary", async t => {
  const h = await host(t, {
    textCompaction: true, oauth: false, routeModel: responsesModel,
    compactResponse: () => Response.json({ error: { message: "The remote compactor refused", type: "invalid_request_error" } }, { status: 400 }),
  });
  await assert.rejects(h.session.compact(), /cancel/i);
  assert.equal(h.urls.length, 1);
  assert.match(h.urls[0], /\/responses\/compact$/);
  assert.equal(compactions(h).length, 0);
});

test("plugin disabled leaves Pi's original legacy projection intact", async t => {
  const h = await host(t, { textCompaction: false, remoteCompaction: false, oauth: false, routeModel: responsesModel });
  const tail = h.sm.appendMessage(user("Keep working"));
  h.sm.appendCompaction("Old note" + legacy(["old/example.ts"]), tail, 500, { readFiles: ["old/example.ts"], modifiedFiles: [] });
  await h.session.prompt("No opt-in");
  assert.match(body(h), /<read-files>.*old\/example.ts/);
});

test("a changed source during text summary generation cannot publish the old cut", async t => {
  let h;
  h = await host(t, {
    textCompaction: true, remoteCompaction: false, oauth: false, routeModel: responsesModel,
    normalResponse: () => {
      h.sm.appendMessage(user("EDITED WHILE SUMMARIZING"));
      return replies(handoff("Reviewed a snapshot that is now stale."));
    },
  });
  await assert.rejects(h.session.compact(), /cancel/i);
  assert.equal(h.bodies.length, 1);
  assert.equal(compactions(h).length, 0);
  assert.match(h.notices.join("\n"), /changed while summarizing/);
});

test("a handoff that would enlarge the context is not published", async t => {
  const h = await host(t, {
    textCompaction: true, remoteCompaction: false, oauth: false, routeModel: responsesModel,
    normalResponse: () => replies(handoff("No reduction in working context. ".repeat(160))),
  });
  await assert.rejects(h.session.compact(), /cancel/i);
  assert.equal(h.bodies.length, 1);
  assert.equal(compactions(h).length, 0);
  assert.match(h.notices.join("\n"), /does not make enough room/);
});

test("a new input that overfills the post-compaction request is not sent or truncated", async t => {
  const h = await host(t, {
    textCompaction: true, remoteCompaction: false, oauth: false,
    routeModel: { ...responsesModel, contextWindow: 12_000, maxTokens: 4_096 },
    normalResponse: () => replies(handoff("Reviewed the existing context.")),
  });
  await h.session.compact();
  const checkpoint = compactions(h).at(-1);
  const prompt = "Keep all of this input verbatim. ".repeat(1_800).trimEnd();
  await h.session.prompt(prompt);
  assert.equal(h.bodies.length, 1, "no provider request may send a partial or oversized first continuation");
  assert.match(h.notices.join("\n"), /next request exceeds the estimated context budget/);
  assert.equal(compactions(h).at(-1).id, checkpoint.id);
  assert.ok(h.sm.getBranch().some(entry => entry.type === "message" && entry.message.role === "user"
    && contentText(entry.message.content) === prompt));
});

test("branch handoff does not erase third-party summary labels", async t => {
  const summary = handoff("Reviewed the evidence from the branch being left.");
  const h = await host(t, {
    textCompaction: true, remoteCompaction: false, oauth: false, routeModel: responsesModel,
    normalResponse: ({ body }) => JSON.stringify(body).includes("Write a concise handoff") ? replies(summary) : replies("continue"),
  });
  const original = h.sm.getBranch().find(entry => entry.type === "message");
  const label = legacy(["plugin/meaningful.md"]);
  const tail = h.sm.appendMessage(user("Continue here"));
  h.sm.appendCompaction("Extension-created note" + label, tail, 800,
    { readFiles: ["plugin/meaningful.md"], modifiedFiles: [] }, true);
  h.sm.appendMessage(assistant("Useful branch evidence"));
  h.sm.appendCompaction("Native branch evidence" + legacy(["generated/obsolete.txt"]), tail, 900,
    { readFiles: ["generated/obsolete.txt"], modifiedFiles: [] });
  const result = await h.session.navigateTree(original.id, { summarize: true });
  assert.equal(result.cancelled, false);
  assert.match(body(h), /<read-files>.*plugin\/meaningful.md/);
  assert.match(body(h), /Native branch evidence/);
  assert.doesNotMatch(body(h), /generated\/obsolete.txt/);
  const entry = h.sm.getBranch().find(e => e.type === "branch_summary");
  assert.equal(entry.summary, summary);
  assert.deepEqual(entry.details.readFiles, []);
});

test("text compaction extracts optional <metis-keep-tools> and ignores malformed blocks", async t => {
  const summary = handoff("Keep working on tests.");
  const emitted = [];
  const h = await host(t, {
    textCompaction: true, remoteCompaction: false, oauth: false, routeModel: responsesModel,
    normalResponse: ({ body }) => JSON.stringify(body).includes("Write a concise handoff")
      ? replies(summary + '\n<metis-keep-tools>["exec_command","neural_search","bad tool name"]</metis-keep-tools>')
      : replies("continue"),
  });
  t.after(h.eventBus.on("metis:compaction-tool-retention", req => emitted.push(req)));
  await h.session.compact();
  assert.equal(compactions(h).at(-1).summary, summary);
  assert.equal(emitted.length, 1);
  assert.deepEqual(emitted[0].keepTools, ["exec_command", "neural_search"]);

  const hInvalid = await host(t, {
    textCompaction: true, remoteCompaction: false, oauth: false, routeModel: responsesModel,
    normalResponse: () => replies(summary + "\n<metis-keep-tools>{not-json</metis-keep-tools>"),
  });
  const invalidEmitted = [];
  t.after(hInvalid.eventBus.on("metis:compaction-tool-retention", req => invalidEmitted.push(req)));
  await hInvalid.session.compact();
  assert.equal(compactions(hInvalid).at(-1).summary, summary);
  assert.deepEqual(invalidEmitted, []);
});
