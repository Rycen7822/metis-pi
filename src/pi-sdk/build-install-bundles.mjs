import { execFileSync } from "node:child_process";
import { existsSync, lstatSync } from "node:fs";
import path from "node:path";
import { fileURLToPath, pathToFileURL } from "node:url";

const PRE_SDK_OUTPUTS = ["src/tui-host/dist/metis-tui-host.mjs"];
const POST_SDK_OUTPUTS = [
  "src/subagents/backend/tools.json",
  "src/pi-web-access/dist/index.js",
  "src/pi-web-access/dist/mcp-cli.js",
  "src/extensions-bundle/dist/metis-extensions.mjs",
];

const isTruthy = (value) => /^(1|true|yes|on)$/i.test((value ?? "").trim());

function isPhysicalFile(filePath) {
  try {
    const stat = lstatSync(filePath);
    return stat.isFile() && !stat.isSymbolicLink();
  } catch {
    return false;
  }
}

function hasOutputs(packageRoot, outputs) {
  return outputs.every((rel) => isPhysicalFile(path.join(packageRoot, rel)));
}

function hasBuildScripts(packageRoot, phase) {
  if (phase === "pre-sdk") {
    return existsSync(path.join(packageRoot, "scripts/build-tui-host.mjs"));
  }
  return (
    existsSync(path.join(packageRoot, "scripts/build-web-access.mjs")) &&
    existsSync(path.join(packageRoot, "scripts/build-extensions.mjs")) &&
    existsSync(path.join(packageRoot, "scripts/prepare-subagents.py")) &&
    existsSync(path.join(packageRoot, "scripts/python.mjs"))
  );
}

function runNode(packageRoot, args, env) {
  execFileSync(process.execPath, args, {
    cwd: packageRoot,
    env,
    stdio: "inherit",
    windowsHide: true,
  });
}

export function buildInstallBundles({
  packageRoot = fileURLToPath(new URL("../..", import.meta.url)),
  phase = "all",
  env = process.env,
  logger = console,
} = {}) {
  if (isTruthy(env.METIS_SKIP_LOCAL_BUILD)) {
    return { status: "skipped", phase, built: [] };
  }
  const phases = phase === "all" ? ["pre-sdk", "post-sdk"] : [phase];
  const built = [];

  for (const current of phases) {
    if (current !== "pre-sdk" && current !== "post-sdk") {
      throw new Error(`Unsupported build phase: ${current}`);
    }
    const outputs = current === "pre-sdk" ? PRE_SDK_OUTPUTS : POST_SDK_OUTPUTS;
    if (!hasBuildScripts(packageRoot, current)) {
      if (hasOutputs(packageRoot, outputs) || isTruthy(env.METIS_SKIP_RELEASE_HYDRATE)) {
        continue;
      }
      const missing = outputs.filter((rel) => !isPhysicalFile(path.join(packageRoot, rel)));
      throw new Error(`Missing prebuilt Metis JS bundles (${missing.join(", ")}) and local build scripts are absent.`);
    }

    if (current === "pre-sdk") {
      runNode(packageRoot, ["scripts/build-tui-host.mjs"], env);
      built.push("tui-host");
    } else {
      runNode(packageRoot, ["--experimental-strip-types", "scripts/python.mjs", "scripts/prepare-subagents.py"], env);
      runNode(packageRoot, ["scripts/build-web-access.mjs"], env);
      runNode(packageRoot, ["scripts/build-extensions.mjs"], env);
      built.push("subagents-schema", "web-access", "extensions-bundle");
    }

    const missingAfter = outputs.filter((rel) => !isPhysicalFile(path.join(packageRoot, rel)));
    if (missingAfter.length > 0) {
      throw new Error(`Local bundle build (${current}) did not produce: ${missingAfter.join(", ")}`);
    }
  }

  if (built.length === 0) {
    return { status: "present", phase, built };
  }
  logger?.log?.(`Metis install build (${phase}): built ${built.join(", ")}.`);
  return { status: "built", phase, built };
}

function parsePhaseArg(argv) {
  for (const arg of argv) {
    if (arg.startsWith("--phase=")) return arg.slice("--phase=".length);
  }
  return "all";
}

if (process.argv[1] && import.meta.url === pathToFileURL(path.resolve(process.argv[1])).href) {
  try {
    buildInstallBundles({ phase: parsePhaseArg(process.argv.slice(2)) });
  } catch (error) {
    console.error(`Metis local bundle build failed: ${error instanceof Error ? error.message : String(error)}`);
    process.exitCode = 1;
  }
}
