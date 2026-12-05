import type { ExtensionContext, SessionEntry, SessionEntryMetadata } from "@earendil-works/pi-coding-agent";

type HistoryReader = Pick<ExtensionContext["sessionManager"],
  "getLeafId" | "getEntry" | "getEntryForScan" | "getBranchMetadata" | "getEntriesMetadata" | "getEntryMetadata">;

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
