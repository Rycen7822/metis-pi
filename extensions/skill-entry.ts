// Install before transcript components (including replayed entries) are built.
// The SDK import aliases the live host class; this factory owns the leases and
// releases them on shutdown so reload/removal restores native behavior.
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { loadHostPackageSync } from "../src/lazy-extension.ts";
import { installSkillLabelNames } from "../src/skills/label.ts";
import { isNativeUiHostActive, isNativeUiMode } from "../src/tui-host/metis-bridges/native-hook.ts";

export default function installSkillEntry(pi: ExtensionAPI): void {
  if (isNativeUiMode(pi) || isNativeUiHostActive()) return;
  const hostRequire = typeof require === "function" ? require : undefined;
  const { SkillInvocationMessageComponent } = loadHostPackageSync<{
    SkillInvocationMessageComponent?: unknown;
  }>(import.meta.url, "@earendil-works/pi-coding-agent", hostRequire);
  const labels = installSkillLabelNames(SkillInvocationMessageComponent);
  pi.on("session_shutdown", () => labels.release());
}
