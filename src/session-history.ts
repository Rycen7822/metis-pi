import type { ExtensionContext, SessionEntry, SessionEntryMetadata } from "@earendil-works/pi-coding-agent";

type HistoryReader = Pick<ExtensionContext["sessionManager"],
  "getLeafId" | "getEntry" | "getEntryForScan" | "getBranchMetadata" | "getEntriesMetadata" | "getEntryMetadata">
  & {
    hasCustomType?(customType: string): boolean;
    getBranchCustomMetadata?(customType: string): SessionEntryMetadata[];
  };

/** Selection facts only: load a complete entry before reading its body. */
export type SessionEntryReference = SessionEntryMetadata;

/** Stable source identity when the body can be evicted independently. */
export function sourceEntryReference(reader: Pick<HistoryReader, "getEntryMetadata">, entry: SessionEntry) {
  return reader.getEntryMetadata(entry.id) ?? entry;
}

/** Walk only as far as a reverse lookup needs. */
export function* reverseBranchEntryReferences(
  reader: Pick<HistoryReader, "getLeafId" | "getEntryMetadata"> & Partial<Pick<HistoryReader, "getBranchMetadata">>,
): IterableIterator<SessionEntryReference> {
  if (typeof reader.getLeafId === "function" && typeof reader.getEntryMetadata === "function") {
    let id = reader.getLeafId();
    while (id) {
      const entry = reader.getEntryMetadata(id);
      if (!entry) return;
      yield entry;
      id = entry.parentId;
    }
    return;
  }
  if (typeof reader.getBranchMetadata === "function") {
    const branch = reader.getBranchMetadata();
    for (let i = branch.length - 1; i >= 0; i--) {
      yield branch[i]!;
    }
  }
}

/** Filter before decoding bodies; one-pass scans can bypass cache admission without discarding cache hits. */
export function* readHistoryEntries(
  reader: HistoryReader,
  scope: "branch" | "session",
  select: (entry: SessionEntryReference) => boolean,
  options?: { cacheAdmission: "bypass" },
): IterableIterator<SessionEntry> {
  const references = scope === "branch" ? reader.getBranchMetadata() : reader.getEntriesMetadata();
  for (const reference of references) {
    if (!select(reference)) continue;
    const useScan = options?.cacheAdmission === "bypass" && typeof reader.getEntryForScan === "function";
    const entry = useScan ? reader.getEntryForScan(reference.id) : reader.getEntry(reference.id);
    if (!entry) throw new Error(`Session entry not found: ${reference.id}`);
    yield entry;
  }
}

function loadCustomEntry(
  reader: HistoryReader,
  id: string,
  customType: string,
  useScan: boolean,
): Extract<SessionEntry, { type: "custom" }> | undefined {
  const entry = useScan ? reader.getEntryForScan(id) : reader.getEntry(id);
  if (!entry) throw new Error(`Session entry not found: ${id}`);
  return entry.type === "custom" && entry.customType === customType ? entry : undefined;
}

export function* readBranchCustomEntries(
  reader: HistoryReader,
  customType: string,
  options?: { cacheAdmission: "bypass" },
): IterableIterator<Extract<SessionEntry, { type: "custom" }>> {
  if (typeof reader.hasCustomType === "function" && !reader.hasCustomType(customType)) return;
  const useScan = options?.cacheAdmission === "bypass" && typeof reader.getEntryForScan === "function";
  if (typeof reader.getBranchCustomMetadata === "function") {
    for (const reference of reader.getBranchCustomMetadata(customType)) {
      const entry = loadCustomEntry(reader, reference.id, customType, useScan);
      if (entry) yield entry;
    }
    return;
  }
  for (const entry of readHistoryEntries(reader, "branch", ref => ref.type === "custom" && ref.customType === customType, options)) {
    if (entry.type === "custom" && entry.customType === customType) yield entry;
  }
}

export function* reverseBranchCustomEntries(
  reader: HistoryReader,
  customType: string,
  options?: { cacheAdmission: "bypass" },
): IterableIterator<Extract<SessionEntry, { type: "custom" }>> {
  if (typeof reader.hasCustomType === "function" && !reader.hasCustomType(customType)) return;
  const useScan = options?.cacheAdmission === "bypass" && typeof reader.getEntryForScan === "function";
  if (typeof reader.getBranchCustomMetadata === "function") {
    const references = reader.getBranchCustomMetadata(customType);
    for (let i = references.length - 1; i >= 0; i--) {
      const entry = loadCustomEntry(reader, references[i]!.id, customType, useScan);
      if (entry) yield entry;
    }
    return;
  }
  for (const reference of reverseBranchEntryReferences(reader)) {
    if (reference.type !== "custom" || reference.customType !== customType) continue;
    const entry = loadCustomEntry(reader, reference.id, customType, useScan);
    if (entry) yield entry;
  }
}
