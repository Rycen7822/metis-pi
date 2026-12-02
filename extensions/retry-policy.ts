import { AgentSession, type ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { lazyModule } from "../src/lazy-extension.ts";

const loadRetryPolicy = lazyModule(() => import("../src/retry-policy.ts"));

export default function retryPolicyExtension(pi: ExtensionAPI): void {
  let release: (() => void) | undefined;
  let active = false;
  let generation = 0;

  pi.on("session_start", async (_event, ctx) => {
    active = true;
    const epoch = ++generation;
    release?.();
    release = undefined;
    try {
      const { installGatewayRetry } = await loadRetryPolicy();
      if (!active || epoch !== generation) return;
      release = installGatewayRetry(AgentSession, ctx.sessionManager);
    } catch (error) {
      if (active && epoch === generation) ctx.ui.notify(String(error), "warning");
    }
  });
  pi.on("session_shutdown", () => {
    active = false;
    generation++;
    release?.();
    release = undefined;
  });
}
