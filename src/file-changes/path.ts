import { homedir } from "node:os";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";

/** Match Pi's native write path resolution (resolveToCwd) before filesystem access. */
export function resolveNativeMutationPath(cwd: string, path: string): string {
  let value = path;
  if (process.platform === "win32" && value.startsWith("/") && !value.startsWith("//") && !value.includes("\\")) {
    value = value.replace(
      /^\/(?:mnt\/|cygdrive\/)?([a-z])(?:\/(.*))?$/i,
      (_, drive: string, rest = "") => `${drive.toUpperCase()}:\\${rest.replaceAll("/", "\\")}`,
    );
  }
  if (value === "~") return homedir();
  if (value.startsWith("~/") || (process.platform === "win32" && value.startsWith("~\\"))) return resolve(homedir(), value.slice(2));
  if (value.startsWith("file://")) value = fileURLToPath(value);
  return resolve(cwd, value);
}
