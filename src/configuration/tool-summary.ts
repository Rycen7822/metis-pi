import { getAgentDir } from "@earendil-works/pi-coding-agent";
import {
  defaultMetisConfig,
  isMetisConfigTable,
  readMetisConfigSection,
} from "./store.ts";

export interface ToolSummaryConfig {
  enabled: boolean;
}

export const TOOL_SUMMARY_DESCRIPTION =
  "Concise purpose-oriented summary naming the concrete intent and target/module " +
  "(4-12 words or matching CJK phrase; avoid generic phrases like 'Run tests' or 'Check files').";

export const TOOL_SUMMARY_DEFAULTS: ToolSummaryConfig = {
  enabled: (defaultMetisConfig()["toolSummary"] as { enabled?: boolean } | undefined)?.enabled !== false,
};

export function readToolSummaryConfig(agentDir: string = getAgentDir()): ToolSummaryConfig {
  const env = process.env["METIS_TOOL_SUMMARY_ENABLED"]?.trim().toLowerCase();
  if (env === "0" || env === "false" || env === "off") return { enabled: false };
  if (env === "1" || env === "true" || env === "on") return { enabled: true };
  const section = readMetisConfigSection(agentDir, "toolSummary").value;
  const enabled = isMetisConfigTable(section) && typeof section["enabled"] === "boolean"
    ? section["enabled"]
    : TOOL_SUMMARY_DEFAULTS.enabled;
  return { enabled };
}
