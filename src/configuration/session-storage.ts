import { homedir } from "node:os";
import { join } from "node:path";
import { isMetisConfigTable, readMetisConfig } from "./store.ts";

export type SessionStorageFormat = "jsonl" | "sqlite";
export type SessionSqliteSyncMode = "normal" | "full";

export interface SessionStorageSettings {
  format: SessionStorageFormat;
  synchronous: SessionSqliteSyncMode;
}

export const DEFAULT_SESSION_STORAGE_SETTINGS: SessionStorageSettings = {
  format: "jsonl",
  synchronous: "normal",
};

function parseFormat(value: unknown): SessionStorageFormat | undefined {
  if (typeof value !== "string") return undefined;
  const v = value.trim().toLowerCase();
  if (v === "jsonl" || v === "sqlite") return v;
  return undefined;
}

function parseSync(value: unknown): SessionSqliteSyncMode | undefined {
  if (typeof value !== "string") return undefined;
  const v = value.trim().toLowerCase();
  if (v === "normal" || v === "full") return v;
  return undefined;
}

export function resolveAgentDirForStorage(): string {
  return process.env["PI_CODING_AGENT_DIR"] || join(homedir(), ".pi", "agent");
}

export function readSessionStorageSettings(agentDir = resolveAgentDirForStorage()): SessionStorageSettings {
  const envFormat = parseFormat(process.env["METIS_SESSION_STORAGE"]);
  const envSync = parseSync(process.env["METIS_SESSION_SQLITE_SYNC"]);
  let format: SessionStorageFormat = DEFAULT_SESSION_STORAGE_SETTINGS.format;
  let synchronous: SessionSqliteSyncMode = DEFAULT_SESSION_STORAGE_SETTINGS.synchronous;

  try {
    const { config } = readMetisConfig(agentDir);
    const section = config["sessionStorage"];
    if (isMetisConfigTable(section)) {
      format = parseFormat(section["format"]) ?? parseFormat(section["session_storage"]) ?? format;
      synchronous =
        parseSync(section["synchronous"]) ?? parseSync(section["session_sqlite_sync"]) ?? synchronous;
    }
    format = parseFormat(config["session_storage"]) ?? format;
    synchronous = parseSync(config["session_sqlite_sync"]) ?? synchronous;
  } catch {
    // Fall back to defaults on unreadable config; config diagnostics belong to the config command.
  }

  return {
    format: envFormat ?? format,
    synchronous: envSync ?? synchronous,
  };
}
