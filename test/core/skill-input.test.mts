import test from "node:test";
import assert from "node:assert/strict";
import { createSkillInput, matchSkillContext } from "../../src/skills/input.ts";

const alpha = '<skill name="alpha" location="/skills/alpha/SKILL.md">\nAlpha body.\n</skill>';
const beta = '<skill name="beta" location="/skills/beta/SKILL.md">\nBeta body.\n</skill>';

test("skill input preserves native commands and rewrites explicit requests without changing images", () => {
  const mux = createSkillInput((name) => ({ alpha, beta })[name as "alpha" | "beta"] ?? null);
  for (const input of ["hello world", "/skill:alpha hello", " /skill:alpha /skill:beta", "$alpha rest", "plain"]) {
    assert.equal(mux.onInput({ type: "input", source: "interactive", text: input }).action, "continue", input);
  }

  for (const images of [[{ type: "image" as const, data: "offline-image", mimeType: "image/png" }], undefined]) {
    const result = mux.onInput({ type: "input", source: "interactive", text: "/skill:alpha /skill:beta go", images });
    assert.ok(result.action === "transform");
    assert.equal(result.images, images);
    assert.ok(result.text.includes("go"));
  }

  assert.equal(mux.expand("￥alpha just do it"), `${alpha}\n\njust do it`);
});

test("matchSkillContext detects multi-skill and yen triggers while leaving first-token slash to host", () => {
  assert.deepEqual(matchSkillContext("￥al"), { partial: "￥al", trigger: "￥", needle: "al" });
  assert.deepEqual(matchSkillContext("/skill:alpha /ta"), { partial: "/ta", trigger: "/", needle: "ta" });
  assert.deepEqual(matchSkillContext("/skill:alpha /skill:be"), { partial: "/skill:be", trigger: "/", needle: "be" });
  assert.deepEqual(matchSkillContext("/skill:alpha ￥"), { partial: "￥", trigger: "￥", needle: "" });
  assert.deepEqual(matchSkillContext("￥alpha /"), { partial: "/", trigger: "/", needle: "" });
  for (const nonTrigger of ["/skill:a", "hello /", "/etc/", "plain text", "/skill:alpha "]) {
    assert.equal(matchSkillContext(nonTrigger), null, nonTrigger);
  }
});
