// Metis-owned rpiv-ask-user-question 2.13.8; provenance: src/ask-user-question/METIS.md.
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { createEventProxy, lazyModule } from "../src/lazy-extension.ts";

const loadAskModule = lazyModule(() => import("../src/ask-user-question/index.ts"));

export default function askUserQuestion(pi: ExtensionAPI): void {
  const proxy = createEventProxy(pi);
  let initialized = false;
  let active = false;
  let generation = 0;

  const ensureLoaded = async (bumpGeneration: boolean): Promise<boolean> => {
    active = true;
    const epoch = bumpGeneration ? ++generation : generation;
    if (initialized) return true;
    const { default: register } = await loadAskModule();
    if (!active || epoch !== generation) return false;
    if (!initialized) {
      register(proxy.pi);
      initialized = true;
    }
    return true;
  };

  pi.on("session_start", async (event, ctx) => {
    if (await ensureLoaded(true)) await proxy.run("session_start", event, ctx);
  });

  pi.on("before_agent_start", async (event, ctx) => {
    if (await ensureLoaded(false)) await proxy.run("before_agent_start", event, ctx);
  });

  pi.on("session_shutdown", async (event, ctx) => {
    active = false;
    generation++;
    if (initialized) await proxy.run("session_shutdown", event, ctx);
  });
}
