// Configuration validation follows Pi 1.0.0 (MIT, Mario Zechner). See NOTICE.
import { existsSync, readFileSync } from "node:fs";
import { defaultMetisConfig, metisConfigPath, readMetisConfig } from "../configuration/store.ts";
import { execSync, spawnSync } from "node:child_process";
import { homedir } from "node:os";
import { join, resolve } from "node:path";
import {
  CONFIG_DIR_NAME,
  getShellConfig,
  SHELL_COMMAND_ENV_VAR,
  type McpExposure,
  type McpServerConfig,
  type McpServerEntry,
  type RegisteredMcpServer,
} from "@earendil-works/pi-coding-agent";
import type { validateMcpServerConfig as ValidateServerFields } from "@earendil-works/pi-mcp";
import { loadHostPackageSync } from "../lazy-extension.ts";
let cachedPiMcp: { validateMcpServerConfig: typeof ValidateServerFields } | undefined;
const loadPiMcp = () =>
  (cachedPiMcp ??= loadHostPackageSync<{ validateMcpServerConfig: typeof ValidateServerFields }>(
    import.meta.url,
    "@earendil-works/pi-mcp",
  ));
const validateServerFields: typeof ValidateServerFields = (...args) =>
  loadPiMcp().validateMcpServerConfig(...args);
const MCP_EXPOSURES: readonly string[] = ["codemode", "deferred", "direct", "hidden"];
const LOOPBACK_HOSTS = ["localhost", "127.0.0.1", "[::1]"];
export interface McpPolicy { enabled: boolean; idleTimeoutSeconds: number; keepAliveServers: string[] }
export interface McpConfiguration { servers: McpServerEntry[]; errors: string[]; autoEnableCodemode: boolean; policy: McpPolicy }
function readObject(path: string): Record<string, unknown> {
  if (!existsSync(path)) return {};
  // Match Pi's leading-BOM handling without rewriting the user's file.
  const text = readFileSync(path, "utf8");
  const value: unknown = JSON.parse(text.startsWith("\uFEFF") ? text.slice(1) : text);
  if (!isRecord(value)) throw new Error(`${path}: expected an object`);
  return value;
}
export function mcpEnabled(agentDir: string): boolean {
  const section = readMetisConfig(agentDir).config.mcp;
  return isRecord(section) && section.enabled === true;
}
export function readMcpConfiguration(agentDir: string, cwd: string, trusted: boolean, registered: RegisteredMcpServer[] = []): McpConfiguration {
  const result: McpConfiguration = { servers: [], errors: [], autoEnableCodemode: true,
    policy: defaultMetisConfig().mcp as McpPolicy };
  const servers = new Map<string, McpServerEntry>();
  const scopes: ("global" | "project")[] = trusted ? ["global", "project"] : ["global"];
  try {
    const section = readMetisConfig(agentDir).config.mcp;
    if (!isRecord(section)) throw new Error("mcp settings must be a table");
    if (typeof section.enabled !== "boolean") throw new Error("mcp.enabled must be a boolean");
    if (typeof section.idleTimeoutSeconds !== "number" || !Number.isFinite(section.idleTimeoutSeconds) || section.idleTimeoutSeconds <= 0)
      throw new Error("mcp.idleTimeoutSeconds must be positive seconds");
    if (!Array.isArray(section.keepAliveServers) || section.keepAliveServers.some(name => typeof name !== "string"))
      throw new Error("mcp.keepAliveServers must be an array of server names");
    result.policy = section as unknown as McpPolicy;
  } catch (error) { result.errors.push(`${metisConfigPath(agentDir)}: ${(error as Error).message}`); }
  for (const scope of scopes) {
    const dir = scope === "global" ? agentDir : join(cwd, CONFIG_DIR_NAME);
    const path = join(dir, "mcp.json");
    try {
      const raw = readObject(path);
      if (raw.autoEnableCodemode !== undefined) {
        if (typeof raw.autoEnableCodemode !== "boolean") result.errors.push(`${path}: autoEnableCodemode must be a boolean`);
        else result.autoEnableCodemode = raw.autoEnableCodemode;
      }
      if (raw.mcpServers !== undefined && !isRecord(raw.mcpServers)) throw new Error("mcpServers must be an object");
      for (const [name, value] of Object.entries(raw.mcpServers ?? {})) {
        const config = validateMcpServerConfig(name, value);
        if (typeof config === "string") { result.errors.push(`${path}: ${config}`); continue; }
        if (scope === "project" && "url" in config && config.auth) {
          result.errors.push(`${path}: server "${name}": auth is only allowed in global mcp.json`); continue;
        }
        const clash = [...servers.keys()].find(other => other !== name && mcpNamespace(other) === mcpNamespace(name));
        if (clash) { result.errors.push(`${path}: server "${name}" conflicts with "${clash}"`); continue; }
        servers.set(name, { name, config, source: path, scope });
      }
    } catch (error) { result.errors.push(`${path}: ${(error as Error).message}`); }
  }
  for (const entry of registered) {
    if ([...servers.keys()].some(name => mcpNamespace(name) === mcpNamespace(entry.name))) continue;
    servers.set(entry.name, { name: entry.name, config: entry.config, source: entry.extensionPath, scope: "extension" });
  }
  result.servers = [...servers.values()];
  return result;
}

export function resolveValue(value: string, field: string, commands = true): string {
  if (value.startsWith("!")) {
    if (!commands) throw new Error("Dynamic credentials require discovery");
    const command = value.slice(1);
    let result: string;
    try {
      if (process.platform === "win32") {
        const { shell, args, commandTransport = "argv" } = getShellConfig();
        const stdin = commandTransport === "stdin";
        const child = spawnSync(shell, commandTransport === "argv" ? [...args, command] : args, {
          input: stdin ? command : undefined,
          env: commandTransport === "env" ? { ...process.env, [SHELL_COMMAND_ENV_VAR]: command } : undefined,
          encoding: "utf8", timeout: 10_000,
          stdio: [stdin ? "pipe" : "ignore", "pipe", "ignore"], windowsHide: true,
        });
        if (child.error || child.status !== 0) throw new Error("command failed");
        result = child.stdout.trim();
      } else result = execSync(command, { encoding: "utf8", timeout: 10_000, stdio: ["ignore", "pipe", "ignore"] }).trim();
    } catch { throw new Error(`Cannot resolve ${field}; credential command failed`); }
    if (!result) throw new Error(`Cannot resolve ${field}; credential command returned no value`);
    return result;
  }
  return value.replace(/\$(\$|!|\{[A-Za-z_][A-Za-z0-9_]*\}|[A-Za-z_][A-Za-z0-9_]*)/g, (_, token: string) => {
    if (token === "$" || token === "!") return token;
    const name = token.startsWith("{") ? token.slice(1, -1) : token;
    const resolved = process.env[name];
    if (!resolved) throw new Error(`Cannot resolve ${field}; environment variable ${name} is missing`);
    return resolved;
  });
}
export const expandHome = (value: string): string =>
  value === "~" ? homedir() : /^~[/\\]/.test(value) ? join(homedir(), value.slice(2)) : value;
export const serverCwd = (entry: McpServerEntry, cwd: string): string =>
  "command" in entry.config ? resolve(cwd, expandHome(entry.config.cwd ?? ".")) : cwd;
export const resolveValues = (values: Record<string, string> = {}, commands = true): Record<string, string> =>
  Object.fromEntries(Object.entries(values).map(([name, value]) => [name, resolveValue(value, name, commands)]));
export function canonical(value: unknown): string {
  return JSON.stringify(value, (_key, item: unknown) =>
    isRecord(item)
      ? Object.fromEntries(
          Object.keys(item)
            .sort()
            .map((key) => [key, item[key]]),
        )
      : item,
  );
}
export function mcpNamespace(server: string): string {
	return `mcp__${server.replace(/-/g, "_")}`;
}

export function isRecord(value: unknown): value is Record<string, unknown> {
	return typeof value === "object" && value !== null && !Array.isArray(value);
}

// Public-client documents list only these native Pi loopback callback paths.
export function isClientMetadataDocumentCallback(callbackUrl: string | undefined): boolean {
  if (callbackUrl === undefined) return true;
  const url = new URL(callbackUrl);
  return url.hostname !== "[::1]" && url.pathname === "/callback";
}

function isExposure(value: unknown): value is McpExposure {
	return typeof value === "string" && MCP_EXPOSURES.includes(value);
}

function toolPatternRegExp(pattern: string): RegExp {
	const source = pattern
		.split("*")
		.map((part) => part.replace(/[.+?^${}()|[\]\\]/g, "\\$&"))
		.join(".*");
	return new RegExp(`^${source}$`);
}

export function getMcpToolExposure(config: McpServerConfig, toolName: string): McpExposure {
	const overrides = config.toolExposure ?? {};
	const exact = overrides[toolName];
	if (exact !== undefined) return exact;
	for (const [pattern, exposure] of Object.entries(overrides)) {
		if (pattern.includes("*") && toolPatternRegExp(pattern).test(toolName)) return exposure;
	}
	return config.exposure ?? "codemode";
}

export function validateMcpServerConfig(name: string, raw: unknown): McpServerConfig | string {
	const result = validateServerFields(name, raw, {
		checkMetadataDocumentCallback: callbackUrl => isClientMetadataDocumentCallback(callbackUrl)
			? undefined : 'oauth.clientRegistration "cimd" requires a native Pi loopback /callback URI',
	});
	if (result.kind === "invalid") return result.error;

	const { exposure, toolExposure, auth } = result.config;
	const exposures = MCP_EXPOSURES.map((value) => `"${value}"`).join(", ");
	if (exposure !== undefined && !isExposure(exposure)) {
		return `server "${name}": exposure must be one of ${exposures}`;
	}
	if (toolExposure !== undefined) {
		if (!isRecord(toolExposure)) return `server "${name}": toolExposure must map tool names to exposures`;
		for (const [tool, value] of Object.entries(toolExposure)) {
			if (!isExposure(value)) return `server "${name}": toolExposure "${tool}" must be one of ${exposures}`;
		}
	}
	if (result.kind === "http" && auth !== undefined) {
		if (!isRecord(auth) || typeof auth.provider !== "string" || !auth.provider) {
			return `server "${name}": auth.provider must be a provider name`;
		}
		const url = new URL(result.config.url);
		if (url.protocol !== "https:" && !LOOPBACK_HOSTS.includes(url.hostname)) {
			return `server "${name}": auth requires an https URL, or http on localhost, 127.0.0.1, or [::1]`;
		}
	}
	return result.config;
}
