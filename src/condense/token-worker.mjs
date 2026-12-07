import { parentPort } from "node:worker_threads";
import { Tiktoken } from "tiktoken/lite";
import ranks from "tiktoken/encoders/o200k_base.json" with { type: "json" };
import { createHash } from "node:crypto";

const MAX_CACHE_ENTRIES = 4096;
const encoding = new Tiktoken(ranks.bpe_ranks, ranks.special_tokens, ranks.pat_str);
const cache = new Map();

function getCachedTokens(key, text) {
  let tokens = cache.get(key);
  if (tokens !== undefined) {
    cache.delete(key);
    cache.set(key, tokens);
    return tokens;
  }
  tokens = encoding.encode(text, [], []).length;
  cache.set(key, tokens);
  if (cache.size > MAX_CACHE_ENTRIES) {
    const oldest = cache.keys().next().value;
    if (oldest !== undefined) cache.delete(oldest);
  }
  return tokens;
}

function difference(before, after) {
  const remaining = new Map();
  for (const [messages, sign] of [[before, 1], [after, -1]]) for (const text of messages) {
    const key = createHash("sha256").update(text).digest("hex");
    const old = remaining.get(key);
    remaining.set(key, { text, copies: (old?.copies ?? 0) + sign });
  }
  let delta = 0;
  for (const [key, { text, copies }] of remaining) {
    if (!copies) continue; // Identical whole messages cancel exactly, including multiplicity.
    delta += copies * getCachedTokens(key, text);
  }
  return delta;
}

parentPort.on("message", ({ id, before, after, absolute }) => {
  try {
    const result = { id };
    if (absolute) {
      const count = messages => messages.reduce((sum, text) => {
        const key = createHash("sha256").update(text).digest("hex");
        return sum + getCachedTokens(key, text);
      }, 0);
      result.before = count(before);
      result.after = count(after);
      result.delta = result.before - result.after;
    } else result.delta = difference(before, after);
    parentPort.postMessage(result);
  } catch {
    parentPort.postMessage({ id, error: true });
  }
});
parentPort.on("close", () => encoding.free());
