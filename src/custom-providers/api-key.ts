import { exec } from "node:child_process";
import type { ApiKeyMode, ApiKeySpec, CustomProviderEntry, ProviderStyle } from "./types.ts";

const SHELL_KEY_TIMEOUT_MS = 5_000;

export function resolveApiKeyForProbe(
  mode: ApiKeyMode,
  storedValue?: string,
  signal?: AbortSignal,
): Promise<string | undefined> {
  if (!storedValue || mode === "none") return Promise.resolve(undefined);
  if (mode === "literal") return Promise.resolve(storedValue);
  if (mode === "env") return Promise.resolve(process.env[storedValue]?.trim() || undefined);
  return new Promise((resolve) => {
    const child = exec(
      storedValue,
      { encoding: "utf8", timeout: SHELL_KEY_TIMEOUT_MS, maxBuffer: 64 * 1024, signal },
      (error, stdout) => {
        if (error) {
          resolve(undefined);
          return;
        }
        resolve(stdout.trim() || undefined);
      },
    );
    child.stdin?.end();
  });
}

export function serializeApiKey(mode: ApiKeyMode, value?: string, style?: ProviderStyle): string | undefined {
  if (mode === "none") return style === "ollama" ? "ollama" : "dummy";
  if (!value) return undefined;
  if (mode === "shell") return value.startsWith("!") ? value : `!${value}`;
  if (mode === "env") return value.startsWith("$") ? value : `$${value}`;
  return value;
}

export function parseApiKeyInput(input: string): ApiKeySpec {
  const trimmed = input.trim();
  if (!trimmed) return { mode: "none" };
  if (trimmed.startsWith("!") && trimmed.length > 1) return { mode: "shell", value: trimmed.slice(1).trim() };
  if (/^\$[A-Za-z_][A-Za-z0-9_]*$/.test(trimmed)) return { mode: "env", value: trimmed.slice(1) };
  return { mode: "literal", value: trimmed };
}

export function describeApiKey(key: ApiKeySpec): string {
  if (key.mode === "none" || !key.value) return "none";
  if (key.mode === "env") return `$${key.value}`;
  if (key.mode === "shell") return `!${key.value}`;
  return key.value.length > 8 ? `…${key.value.slice(-4)}` : "set";
}

export function parseStoredApiKey(raw: string | undefined): ApiKeySpec {
  if (!raw || raw === "dummy" || raw === "ollama") return { mode: "none" };
  if (raw.startsWith("!")) return { mode: "shell", value: raw.slice(1) };
  if (raw.startsWith("$")) return { mode: "env", value: raw.slice(1) };
  return { mode: "literal", value: raw };
}

export function providerStyleOf(provider: CustomProviderEntry | undefined): ProviderStyle {
  if (!provider) return "openai";
  if (provider.api === "anthropic-messages") return "anthropic";
  if (provider.api === "google-generative-ai") return "gemini";
  if (provider.api === "openai-responses") return "openai-responses";
  if (
    provider.compat?.supportsDeveloperRole === false &&
    provider.compat?.supportsReasoningEffort === false
  ) {
    return "ollama";
  }
  return "openai";
}
