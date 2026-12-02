import { getAgentDir, type ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { isMetisConfigTable, readMetisConfig } from "../src/configuration/store.ts";
import { lazyModule } from "../src/lazy-extension.ts";
import { hasMetisHostSDK } from "../src/pi-sdk/host.ts";

const loadContextCompaction = lazyModule(() => import("../src/context-compaction/runtime.ts"));

export default function contextCompaction(pi: ExtensionAPI): void {
  if (!hasMetisHostSDK()) return;
  const section = readMetisConfig(getAgentDir()).config.ContextCompaction;
  if (!isMetisConfigTable(section) || typeof section.enabled !== "boolean") {
    throw new Error("ContextCompaction.enabled must be a boolean");
  }
  if (!section.enabled) return;

  let active = false;
  let generation = 0;
  let registered = false;

  pi.on("session_start", async () => {
    active = true;
    const epoch = ++generation;
    if (registered) return;
    const { registerTextCompaction } = await loadContextCompaction();
    if (!active || epoch !== generation || registered) return;
    registered = true;
    registerTextCompaction(pi);
  });
  pi.on("session_shutdown", () => {
    active = false;
    generation++;
  });
}
