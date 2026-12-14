import type { InputEvent, InputEventResult } from "@earendil-works/pi-coding-agent";
import { SKILL_TOKEN_EOL, splitLeadingSkillHeads } from "./tokens.ts";

export interface SkillSummary {
  name: string;
  description: string;
}

export interface SkillInput {
  onInput(event: InputEvent): InputEventResult;
  /** Expand a text for tests; null means "no transform" (host handles it). */
  expand(text: string): string | null;
}

const opensWithSkill = (text: string): boolean => {
  const first = text.charCodeAt(0);
  return (first === 0x2f && text.startsWith("/skill:")) || first === 0xffe5;
};

export function createSkillInput(resolveBlock: (name: string) => string | null): SkillInput {
  const BLOCK_CLOSE = "</skill>";

  /**
   * Fold several expanded blocks into ONE host-parsable block.
   *
   * The host parses exactly one leading skill block per user message
   * (parseSkillBlock: anchored, non-greedy up to the first `</skill>`) and hands
   * everything after that closing tag to a plain-text user-message component.
   * Sibling blocks therefore printed every skill after the first as expanded
   * raw text in the transcript (the first one folded, the rest not). Nesting
   * each later block inside the previous one's content keeps the whole
   * expansion within that single parsed block — the transcript shows one
   * collapsible `[skill] …` entry — while the model still receives every
   * `<skill name="…">` body verbatim, in order, with balanced tags.
   */
  const nestBlocks = (parts: string[]): string => {
    let nested = parts[parts.length - 1]!;
    for (let index = parts.length - 2; index >= 0; index -= 1) {
      const part = parts[index]!;
      nested = part.endsWith(BLOCK_CLOSE)
        ? `${part.slice(0, -BLOCK_CLOSE.length)}\n\n${nested}\n${BLOCK_CLOSE}`
        : `${part}\n\n${nested}`;
    }
    return nested;
  };

  const expand = (text: string): string | null => {
    if (!opensWithSkill(text)) return null; // O(1) fast path
    const tokens: { name: string; raw: string; native: boolean }[] = [];
    let rest = text;
    let match: RegExpExecArray | null;
    while ((match = SKILL_TOKEN_EOL.exec(rest)) !== null) {
      tokens.push({ name: match[1], raw: match[0].trimEnd(), native: match[0].startsWith("/skill:") });
      rest = rest.slice(match[0].length);
    }
    if (tokens.length === 0) return null;
    // A lone `/skill:x …` keeps its native host expansion; anything else is
    // ours (the host would swallow a second token or send `￥x` literally).
    if (tokens.length === 1 && tokens[0].native) return null;
    const parts: string[] = [];
    let expanded = 0;
    for (const token of tokens) {
      const block = resolveBlock(token.name);
      // Unknown/unreadable skill stays as its ORIGINAL literal token (host
      // semantics for /skill:; plain preservation for ￥).
      parts.push(block ?? token.raw);
      if (block) expanded += 1;
    }
    // Nothing resolved: pass the text through untouched so the host applies
    // its own native semantics (and we never re-shape literal user text).
    if (expanded === 0) return null;
    const tail = rest.trim();
    const body = parts.length > 1 ? nestBlocks(parts) : parts[0]!;
    return tail ? `${body}\n\n${tail}` : body;
  };

  return {
    expand,
    onInput(event) {
      const text = expand(event.text);
      if (text === null) return { action: "continue" };
      const images = event.images;
      return images && images.length > 0 ? { action: "transform", text, images } : { action: "transform", text };
    },
  };
}

export interface SkillContext {
  /** The exact partial token text before the cursor (this is the replace prefix). */
  partial: string;
  trigger: "/" | "￥";
  /** Lowercase-free name needle for filtering (trigger and `skill:` stripped). */
  needle: string;
}

/**
 * Detect the multi-skill completion context in the text before the cursor:
 * one or more COMPLETE skill tokens, then a partial token that opens a new
 * skill trigger. A `/`-triggered FIRST token is deliberately NOT ours — the
 * host's built-in provider owns first-token `/` menus; we only fill the gap
 * after the first token (and own the ￥ form outright).
 */
export function matchSkillContext(beforeCursor: string): SkillContext | null {
  const { count: head, rest } = splitLeadingSkillHeads(beforeCursor);
  if (head === 0 && !rest.startsWith("￥")) return null;
  let trigger: "/" | "￥";
  let body: string;
  if (rest.startsWith("/")) {
    trigger = "/";
    body = rest.slice(1);
    if (body.includes("/")) return null; // not a fresh trigger token
  } else if (rest.startsWith("￥")) {
    trigger = "￥";
    body = rest.slice(1);
  } else {
    return null; // cursor sits after a space with no new trigger typed yet
  }
  return { partial: rest, trigger, needle: body.startsWith("skill:") ? body.slice(6) : body };
}
