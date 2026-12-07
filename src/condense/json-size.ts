import { loadNativeAddon } from "../native-helper/addon.ts";

// Cache only long strings' escaped lengths. The budget counts source UTF-16 code units,
// not JS heap bytes; it limits dynamic-text retention independently of entry count.
const MIN_CACHED_STRING_CHARS = 4096;
const MAX_CACHED_STRINGS = 4096;
const MAX_CACHED_SOURCE_CHARS = 8 * 1024 * 1024; // 16 MiB at two bytes per UTF-16 code unit.
const NATIVE_JSON_STRINGIFY = JSON.stringify;

function measureEscapedStringLength(text: string): number {
  if (JSON.stringify === NATIVE_JSON_STRINGIFY) {
    const addon = loadNativeAddon(false);
    if (addon) {
      try {
        return addon.jsonEscapedLength(text);
      } catch {}
    }
  }
  return JSON.stringify(text).length;
}

function serializedChars(value: unknown, stringChars: (text: string) => number): number {
  let adjustment = 0;
  const layout = JSON.stringify(value, (_key, part) => {
    if (typeof part !== "string" || part.length < MIN_CACHED_STRING_CHARS) return part;
    adjustment += stringChars(part) - 2;
    return "";
  });
  return layout.length + adjustment;
}

/** Exact sizes for mutable projections, plus weak numeric facts for immutable session sources. */
export function createJsonSizeMeasurer() {
  const lengths = new Map<string, number>();
  let retainedChars = 0;
  let sources = new WeakMap<object, number>();
  const measure = (value: unknown): number => serializedChars(value, part => {
    let length = lengths.get(part);
    if (length === undefined) {
      length = measureEscapedStringLength(part);
      // Keep the stable prefix instead of thrashing when projected text exceeds the budget.
      if (lengths.size < MAX_CACHED_STRINGS && retainedChars + part.length <= MAX_CACHED_SOURCE_CHARS) {
        lengths.set(part, length);
        retainedChars += part.length;
      }
    }
    return length;
  });
  // Use only immutable session-entry identities here; mutable projections must use measure().
  const measureSource = (source: object, value: unknown): number => {
    const cached = sources.get(source);
    if (cached !== undefined) return cached;
    const length = serializedChars(value, measureEscapedStringLength);
    sources.set(source, length);
    return length;
  };
  const measurePair = (before: readonly unknown[], after: readonly unknown[]) => {
    const seen = new Map<object, number>();
    const measureArray = (items: readonly unknown[]): number | undefined => {
      if (items.length === 0) return 2;
      let total = 2 + (items.length - 1);
      for (const item of items) {
        if (item === null || typeof item !== "object") return undefined;
        let len = seen.get(item);
        if (len === undefined) {
          len = measure(item);
          seen.set(item, len);
        }
        total += len;
      }
      return total;
    };
    const beforeChars = measureArray(before);
    const afterChars = beforeChars === undefined ? undefined : measureArray(after);
    if (beforeChars !== undefined && afterChars !== undefined) return { beforeChars, afterChars };
    return { beforeChars: measure(before), afterChars: measure(after) };
  };
  return {
    measure,
    measurePair,
    measureSource,
    clear() {
      lengths.clear();
      retainedChars = 0;
      sources = new WeakMap();
    },
  };
}
