// Install before transcript components (including replayed entries) are built.
// The SDK import aliases the live host class; this factory owns the leases and
// releases them on shutdown so reload/removal restores native behavior.
import { createRequire } from "node:module";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { installSkillLabelNames } from "../src/skills/label.ts";
import { isNativeUiHostActive, isNativeUiMode } from "../src/tui-host/metis-bridges/native-hook.ts";

export default function installSkillEntry(pi: ExtensionAPI): void {
  if (isNativeUiMode(pi) || isNativeUiHostActive()) return;
  const { SkillInvocationMessageComponent } = createRequire(import.meta.url)("../src/skills/host-component.ts") as {
    SkillInvocationMessageComponent?: unknown;
  };
  const labels = installSkillLabelNames(SkillInvocationMessageComponent);
  pi.on("session_shutdown", () => labels.release());
}
