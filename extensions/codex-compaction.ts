import { hasMetisHostSDK } from "../src/pi-sdk/host.ts";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { lazyModule, registerOnceOnSessionStart } from "../src/lazy-extension.ts";

const loadRemoteCompaction = lazyModule(() => import("../src/remote-compaction/runtime.ts"));

export default function (pi: ExtensionAPI) {
  if (!hasMetisHostSDK()) return;
  registerOnceOnSessionStart(pi, async () => {
    const { registerCodexCompaction } = await loadRemoteCompaction();
    return () => registerCodexCompaction(pi);
  });
}
