import { getAgentDir, type ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { isMetisConfigTable, readMetisConfig } from "../src/configuration/store.ts";
import { lazyModule, registerOnceOnSessionStart } from "../src/lazy-extension.ts";
import { hasMetisHostSDK } from "../src/pi-sdk/host.ts";

const loadContextCompaction = lazyModule(() => import("../src/context-compaction/runtime.ts"));

export default function contextCompaction(pi: ExtensionAPI): void {
  if (!hasMetisHostSDK()) return;
  const section = readMetisConfig(getAgentDir()).config.ContextCompaction;
  if (!isMetisConfigTable(section) || typeof section.enabled !== "boolean") {
    throw new Error("ContextCompaction.enabled must be a boolean");
  }
  if (!section.enabled) return;

  registerOnceOnSessionStart(pi, async () => {
    const { registerTextCompaction } = await loadContextCompaction();
    return () => registerTextCompaction(pi);
  });
}
