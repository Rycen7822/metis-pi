// skill-mux — pi extension entry. Lets one input carry MULTIPLE leading
// skill tokens: `/skill:a /skill:b the rest…` or `￥a ￥b the rest…` (both
// triggers may mix) expands every skill (host-format blocks) plus the
// trailing text. Single `/skill:` inputs, bare `￥`-less text, and everything
// else pass through untouched for the host's native handling.
// See src/skills/mux.ts for the mechanics and performance notes.

import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { createSkillMux } from "../src/skills/mux.ts";
import { COMPLETION_BRIDGE_ID, CompletionBridge } from "../src/tui-host/metis-bridges/completions.ts";
import { ensureNativeBridge, isNativeUiMode } from "../src/tui-host/metis-bridges/native-hook.ts";

export default function skillMuxExtension(pi: ExtensionAPI): void {
  const mux = createSkillMux(pi);
  pi.on("input", (event) => mux.onInput(event));
  pi.on("session_start", (_event, ctx) => {
    if (!isNativeUiMode(ctx)) return;
    ensureNativeBridge(ctx.ui, COMPLETION_BRIDGE_ID, () => new CompletionBridge())
      ?.setSkillSource(() => mux.listSkills());
  });
}
