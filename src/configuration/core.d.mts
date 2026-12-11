export type MetisConfig = Record<string, unknown>;
export type ReadConfigFile = (path: string) => string | undefined;

export declare const METIS_CONFIG_FILE: "metis-pi.toml";
export declare const METIS_CONFIG_GUIDE: "metis-pi-config.md";

export declare function metisConfigPath(agentDir: string): string;
export declare function metisConfigBackupDir(agentDir: string): string;
export declare function isMetisConfigTable(value: unknown): value is MetisConfig;
export declare const readOptionalConfigFile: ReadConfigFile;

export declare class MetisConfigError extends Error {
  public readonly path: string;
  public readonly reason: string;
  constructor(path: string, reason: string);
}

export declare function parseMetisConfig(text: string, path?: string): MetisConfig;
export declare function defaultMetisConfig(): MetisConfig;
export declare function renderMetisConfig(config: MetisConfig): string;
export declare function mergeMetisConfig(base: MetisConfig, overrides: MetisConfig): MetisConfig;
export declare function readMetisConfigText(agentDir: string, read?: ReadConfigFile): string | undefined;
export declare function atomicWriteFile(path: string, text: string, exclusive?: boolean): boolean;
export declare function withConfigLock<T>(agentDir: string, write: () => T): T;
export declare function installConfigGuide(
  agentDir: string,
  options?: { overwrite?: boolean; onlyIfExists?: boolean },
): boolean;
export declare function findMissingMetisConfigKeys(
  defaults: MetisConfig,
  local: MetisConfig,
  prefix?: string,
  out?: string[],
): string[];

export interface SyncMetisConfigOptions {
  maxBackups?: number;
  now?: Date;
}

export interface SyncMetisConfigResult {
  status: "absent" | "current" | "updated";
  path: string;
  backupPath?: string;
  addedKeys: string[];
  guideUpdated: boolean;
}

export declare function syncMetisConfig(agentDir: string, options?: SyncMetisConfigOptions): SyncMetisConfigResult;
