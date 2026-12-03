import { randomBytes } from "node:crypto";
import type { ExecOutputBuffer } from "./output-buffer.ts";

const DEFAULT_MAX_OUTPUT_TOKENS = 10_000;

export interface ExecOutputDelivery {
  output: string;
  original_token_count?: number | undefined;
  outputOmitted?: string | undefined;
}

export interface ExecOutputSessionState {
	buffer: ExecOutputBuffer;
	emittedOffset: number;
}

function maxCharsForTokens(maxOutputTokens = DEFAULT_MAX_OUTPUT_TOKENS): number {
	return Math.max(256, maxOutputTokens * 4);
}

function stripTerminalControlSequences(text: string): string {
	const withoutOscAndDcs = text
		.replace(/\u001B\][^\u0007\u001B]*(?:\u0007|\u001B\\)/g, "")
		.replace(/\u001B[P_X^][\s\S]*?\u001B\\/g, "");
	return withoutOscAndDcs
		.replace(/\u001B\[[0-?]*[ -/]*[@-~]/g, "")
		.replace(/\u001B[@-_]/g, "")
		.replaceAll("\u001B", "");
}

const DISALLOWED_OUTPUT_CHARS = /[\x00-\x08\x0b\x0c\x0e-\x1f\ufff9-\ufffb]/g;

function sanitizeBinaryOutput(text: string): string {
	return text.replace(DISALLOWED_OUTPUT_CHARS, "");
}

export function normalizePipeOutput(text: string): string {
	return sanitizeBinaryOutput(stripTerminalControlSequences(text)).replace(/\r\n/g, "\n").replace(/\r/g, "\n");
}

export function renderTerminalOutput(text: string): string {
	let committed = "";
	let line: string[] = [];
	let cursor = 0;

	for (const char of stripTerminalControlSequences(text)) {
		const code = char.codePointAt(0);
		if (code === undefined || (code < 0x20 && char !== "\t" && char !== "\n" && char !== "\r" && char !== "\b") || (code >= 0x7f && code <= 0x9f))
			continue;
		if (char === "\r") {
			cursor = 0;
			continue;
		}
		if (char === "\n") {
			committed += `${line.join("")}\n`;
			line = [];
			cursor = 0;
			continue;
		}
		if (char === "\b") {
			cursor = Math.max(0, cursor - 1);
			continue;
		}
		line[cursor] = char;
		cursor += 1;
	}

	return committed + line.join("");
}

export function truncateToTail(text: string, maxChars: number): { output: string; removed: number } {
	let start = Math.max(0, text.length - maxChars);
	if (start > 0 && start < text.length && /[\uDC00-\uDFFF]/.test(text[start]!)) start += 1;
	return { output: text.slice(start), removed: start };
}

export function generateChunkId(): string {
	return randomBytes(3).toString("hex");
}

export function truncateOutput(
  text: string,
  maxOutputTokens?: number,
  originalCharCount = text.length,
): { output: string; original_token_count?: number | undefined } {
  if (text.length === 0 && originalCharCount === 0) return { output: "" };
  const maxChars = maxCharsForTokens(maxOutputTokens);
  const originalTokenCount = Math.ceil(Math.max(text.length, originalCharCount) / 4);
  if (text.length <= maxChars) return { output: text, original_token_count: originalTokenCount };
  return { output: truncateToTail(text, maxChars).output, original_token_count: originalTokenCount };
}

function outputSince(
  session: ExecOutputSessionState,
  offset: number,
  maxOutputTokens?: number,
): ExecOutputDelivery {
  const endOffset = session.buffer.endOffset;
  const retainedStart = Math.max(offset, session.buffer.startOffset);
  // Include one extra code unit so truncateOutput preserves its surrogate boundary rule.
  const startOffset = Math.max(retainedStart, session.buffer.retainedEndOffset - maxCharsForTokens(maxOutputTokens) - 1);
  const text = session.buffer.slice(startOffset - session.buffer.startOffset);
  const result: ExecOutputDelivery = truncateOutput(text, maxOutputTokens, Math.max(0, endOffset - offset));
  const fallbackStart = session.buffer.fallbackStartOffset;
  if (fallbackStart !== undefined && fallbackStart > offset) {
    result.outputOmitted = `Output spool unavailable; UTF-16 offsets [${offset}, ${fallbackStart}) omitted from the retained tail`;
  }
  const unavailableTail = Math.max(offset, session.buffer.retainedEndOffset);
  if (unavailableTail < endOffset) {
    result.outputOmitted = `Cleaned output spool incomplete; UTF-16 offsets [${unavailableTail}, ${endOffset}) omitted`;
  }
  return result;
}

export function consumeOutput(
  session: ExecOutputSessionState,
  maxOutputTokens?: number,
): ExecOutputDelivery {
  const output = outputSince(session, session.emittedOffset, maxOutputTokens);
  session.emittedOffset = session.buffer.endOffset;
  return output;
}

export function peekUnconsumedOutput(
  session: ExecOutputSessionState,
  maxOutputTokens?: number,
): ExecOutputDelivery {
  return outputSince(session, session.emittedOffset, maxOutputTokens);
}

export function peekOutputSince(
  session: ExecOutputSessionState,
  baselineOffset: number,
  maxOutputTokens?: number,
): ExecOutputDelivery {
  return outputSince(session, baselineOffset, maxOutputTokens);
}
