import { getAgentDir, type ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { isMetisConfigTable, readMetisConfig } from "../src/configuration/store.ts";
import { registerTextCompaction } from "../src/context-compaction/runtime.ts";
import { hasMetisHostSDK } from "../src/pi-sdk/host.ts";

export default function contextCompaction(pi: ExtensionAPI): void {
  if (!hasMetisHostSDK()) return;
  const section = readMetisConfig(getAgentDir()).config.ContextCompaction;
  if (!isMetisConfigTable(section) || typeof section.enabled !== "boolean") {
    throw new Error("ContextCompaction.enabled must be a boolean");
  }
  if (section.enabled) registerTextCompaction(pi);
}
