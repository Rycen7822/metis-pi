import { getAgentDir, type ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { join } from "node:path";
import { commandChoices } from "../src/command-completions.ts";
import { lazyModule } from "../src/lazy-extension.ts";

const loadConfigStore = lazyModule(() => import("../src/configuration/store.ts"));

export default function config(pi: ExtensionAPI): void {
  pi.registerCommand("metis-config", {
    description: "Show global config; init creates defaults; sync backs up and merges new defaults",
    getArgumentCompletions: commandChoices(["init", "sync"]),
    async handler(args, ctx) {
      const agentDir = getAgentDir(),
        action = args.trim();
      const { initializeMetisConfig, syncMetisConfig, metisConfigPath, METIS_CONFIG_GUIDE } = await loadConfigStore();
      if (!action) {
        ctx.ui.notify(
          "Config: " +
            `${metisConfigPath(agentDir)}` +
            "\nGuide: " +
            `${join(agentDir, METIS_CONFIG_GUIDE)}` +
            "\nUse /metis-config init to create defaults, or /metis-config sync to back up and merge new defaults.",
          "info",
        );
        return;
      }
      if (action !== "init" && action !== "sync") {
        ctx.ui.notify("Usage: /metis-config [init|sync]", "warning");
        return;
      }
      try {
        const guidePath = join(agentDir, METIS_CONFIG_GUIDE);
        if (action === "sync") {
          const result = syncMetisConfig(agentDir);
          if (result.status === "absent") {
            ctx.ui.notify(`No config found at ${result.path}. Use /metis-config init to create defaults.`, "info");
          } else if (result.status === "current") {
            const suffix = result.guideUpdated ? `\nUpdated guide: ${guidePath}` : "";
            ctx.ui.notify(`Already up to date: ${result.path}${suffix}`, "info");
          } else {
            ctx.ui.notify(
              `Backed up to ${result.backupPath}\n` +
                `Merged ${result.addedKeys.length} new default option(s) into ${result.path}\n` +
                `Guide: ${guidePath}\nReload/restart Pi to apply startup settings.`,
              "info",
            );
          }
          return;
        }
        const result = initializeMetisConfig(agentDir);
        ctx.ui.notify(
          `${result.created ? "Created" : "Kept existing"} ${result.path}\n` +
            `Guide: ${guidePath}\nReload/restart Pi to apply startup settings.`,
          "info",
        );
      } catch (error) {
        ctx.ui.notify(`Could not update metis config: ${(error as Error).message}`, "error");
      }
    },
  });
}
