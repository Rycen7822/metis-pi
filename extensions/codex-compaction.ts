import { hasMetisHostSDK } from "../src/pi-sdk/host.ts";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { lazyModule } from "../src/lazy-extension.ts";

const loadRemoteCompaction = lazyModule(() => import("../src/remote-compaction/runtime.ts"));

export default function (pi: ExtensionAPI) {
  if (!hasMetisHostSDK()) return;
  let active = false;
  let generation = 0;
  let registered = false;

  pi.on("session_start", async () => {
    active = true;
    const epoch = ++generation;
    if (registered) return;
    const { registerCodexCompaction } = await loadRemoteCompaction();
    if (!active || epoch !== generation || registered) return;
    registered = true;
    registerCodexCompaction(pi);
  });
  pi.on("session_shutdown", () => {
    active = false;
    generation++;
  });
}
