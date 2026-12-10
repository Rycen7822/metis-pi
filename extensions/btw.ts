import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import {
  createEventProxy, createLazySessionController, lazyModule, type CapturedCommand,
} from "../src/lazy-extension.ts";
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
  const lazy = createLazySessionController(pi, {
    proxy,
    forwardShutdown: true,
    load: async () => {
      const { default: initBtw } = await loadBtwModule();
      initBtw(proxy.pi);
    },
  });

  pi.registerCommand("btw", {
    description: "Open a simple BTW side-chat popover. `/btw <text>` asks immediately, `/btw` opens the side thread.",
    handler: async (args, ctx) => {
      const epoch = lazy.generation();
      await lazy.ensureInitialized();
      if (epoch !== lazy.generation()) return;
      await innerCommands.get("btw")?.handler(args, ctx);
    },
  });
}
