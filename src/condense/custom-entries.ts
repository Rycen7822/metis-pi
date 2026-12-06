import type { ExtensionContext, SessionEntry } from "@earendil-works/pi-coding-agent";
import { readBranchCustomEntries, readHistoryEntries, reverseBranchCustomEntries } from "../session-history.ts";

export function* customEntries(source: Iterable<SessionEntry> | ExtensionContext["sessionManager"], customType?: string) {
  if ("getBranchMetadata" in source) {
    if (customType !== undefined) {
      yield* readBranchCustomEntries(source, customType);
      return;
    }
    for (const entry of readHistoryEntries(source, "branch", entry => entry.type === "custom")) {
      if (entry.type === "custom") yield entry;
    }
    return;
  }
  for (const entry of source) {
    if (entry.type === "custom" && (customType === undefined || entry.customType === customType)) yield entry;
  }
}

/** Newest snapshots first, without decoding older matching bodies. */
export function* reverseCustomEntries(manager: ExtensionContext["sessionManager"], customType: string) {
  yield* reverseBranchCustomEntries(manager, customType);
}

export function hasCustomEntryData(manager: ExtensionContext["sessionManager"], customType: string, data: unknown): boolean {
  const expected = JSON.stringify(data);
  for (const entry of reverseCustomEntries(manager, customType)) {
    if (JSON.stringify(entry.data) === expected) return true;
  }
  return false;
}
