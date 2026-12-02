import { getAgentDir, type ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { join } from "node:path";
import { commandChoices } from "../src/command-completions.ts";
import { lazyModule } from "../src/lazy-extension.ts";

const loadConfigStore = lazyModule(() => import("../src/configuration/store.ts"));

export default function config(pi: ExtensionAPI): void {
  pi.registerCommand("metis-config", {
    description: "Show global config; init creates default settings",
    getArgumentCompletions: commandChoices(["init"]),
    async handler(args, ctx) {
      const agentDir = getAgentDir(),
        action = args.trim();
      const { initializeMetisConfig, metisConfigPath, METIS_CONFIG_GUIDE } = await loadConfigStore();
      if (!action) {
        ctx.ui.notify(
          "Config: " +
            `${metisConfigPath(agentDir)}` +
            "\nGuide: " +
            `${join(agentDir, METIS_CONFIG_GUIDE)}` +
            "\nUse /metis-config init to create default global settings. Project metis settings are not used.",
          "info",
        );
        return;
      }
      if (action !== "init") {
        ctx.ui.notify("Usage: /metis-config [init]", "warning");
        return;
      }
      try {
        const result = initializeMetisConfig(agentDir);
        const message =
          `${result.created ? "Created" : "Kept existing"} ${result.path}` +
          `\nGuide: ${join(agentDir, METIS_CONFIG_GUIDE)}` +
          "\nReload/restart Pi to apply startup settings.";
        ctx.ui.notify(message, "info");
      } catch (error) {
        ctx.ui.notify(`Could not update metis config: ${(error as Error).message}`, "error");
      }
    },
  });
}
