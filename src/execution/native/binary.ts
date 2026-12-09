import { existsSync } from "node:fs";
import { resolve } from "node:path";
import { resolveNativeBinary } from "../../native-bin/resolve.mjs";

export function getBundledToolBinaryPath(
  toolName: string,
  target: { platform?: NodeJS.Platform; arch?: string } = {},
  customDir?: string | undefined,
): string | undefined {
  const platform = target.platform ?? process.platform;
  const arch = target.arch ?? process.arch;
  const exe = platform === "win32" ? `${toolName}.exe` : toolName;
  const custom = customDir?.trim();
  if (custom) {
    const customBinary = resolve(custom, exe);
    if (existsSync(customBinary)) return customBinary;
  }
  return resolveNativeBinary(toolName, { platform, arch, fromUrl: import.meta.url });
}
