import { homedir } from "node:os";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { syncMetisConfig } from "./core.mjs";

const isTruthy = (value) => /^(1|true|yes|on)$/i.test((value ?? "").trim());

export function resolveAgentDir(env = process.env) {
  const configured = env.PI_CODING_AGENT_DIR;
  if (!configured) return path.join(homedir(), ".pi", "agent");
  const expanded = configured.replace(/^~(?=$|[\\/])/, () => homedir());
  return path.resolve(expanded);
}

export function formatAddedKeysSummary(keys, limit = 5) {
  if (keys.length <= limit) return keys.join(", ");
  return `${keys.slice(0, limit).join(", ")}, +${keys.length - limit} more`;
}

export function runConfigSync({ agentDir, env = process.env, logger = console } = {}) {
  if (isTruthy(env.METIS_SKIP_CONFIG_SYNC)) {
    return { status: "skipped", path: "", addedKeys: [], guideUpdated: false };
  }
  const dir = agentDir ?? resolveAgentDir(env);
  try {
    const result = syncMetisConfig(dir);
    if (result.status === "updated") {
      const preview = formatAddedKeysSummary(result.addedKeys);
      logger?.log?.(
        `Metis config: backed up ${result.backupPath} and added ` +
          `${result.addedKeys.length} new default option(s) to ${result.path} (${preview}).`,
      );
    } else if (result.guideUpdated) {
      logger?.log?.(`Metis config: updated parameter guide in ${dir}.`);
    }
    return result;
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    logger?.warn?.(`Metis config: skipped automatic sync (${message}); existing file left untouched.`);
    return { status: "error", path: dir, addedKeys: [], guideUpdated: false, error: message };
  }
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  runConfigSync();
}
