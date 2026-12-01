import type { ExtensionAPI, ExtensionContext } from "@earendil-works/pi-coding-agent";
import { createEventProxy, lazyModule, type CapturedCommand } from "../src/lazy-extension.ts";
import { hasMetisHostSDK } from "../src/pi-sdk/host.ts";

const loadBtwModule = lazyModule(() => import("../src/btw/runtime.ts"));

export default function btw(pi: ExtensionAPI): void {
  if (!hasMetisHostSDK()) return;

  const innerCommands = new Map<string, CapturedCommand>();
  const proxy = createEventProxy(pi, {
    registerCommand: (name: string, options: CapturedCommand) => {
      innerCommands.set(name, options);
    },
  });
  let initialized = false;
  let initPromise: Promise<void> | undefined;
  let generation = 0;
  let pendingSession: { type: "session_start" | "session_tree"; event: unknown; ctx: ExtensionContext } | undefined;

  const ensureInitialized = async (): Promise<void> => {
    if (initialized) return;
    if (initPromise) return initPromise;
    const startEpoch = generation;
    initPromise = loadBtwModule()
      .then(async ({ default: initBtw }) => {
        initBtw(proxy.pi);
        initialized = true;
        if (pendingSession && generation === startEpoch) {
          const session = pendingSession;
          pendingSession = undefined;
          await proxy.run(session.type, session.event, session.ctx);
        }
      })
      .catch((error) => {
        initPromise = undefined;
        throw error;
      });
    return initPromise;
  };

  pi.registerCommand("btw", {
    description: "Open a simple BTW side-chat popover. `/btw <text>` asks immediately, `/btw` opens the side thread.",
    handler: async (args, ctx) => {
      const epoch = generation;
      await ensureInitialized();
      if (epoch !== generation) return;
      await innerCommands.get("btw")?.handler(args, ctx);
    },
  });

  pi.on("session_start", async (event, ctx) => {
    if (initPromise) await initPromise.catch(() => {});
    if (initialized) await proxy.run("session_start", event, ctx);
    else pendingSession = { type: "session_start", event, ctx };
  });

  pi.on("session_tree", async (event, ctx) => {
    if (initPromise) await initPromise.catch(() => {});
    if (initialized) await proxy.run("session_tree", event, ctx);
    else pendingSession = { type: "session_tree", event, ctx };
  });

  pi.on("session_shutdown", async (event, ctx) => {
    generation++;
    pendingSession = undefined;
    if (initPromise) await initPromise.catch(() => {});
    if (initialized) await proxy.run("session_shutdown", event, ctx);
  });
}
