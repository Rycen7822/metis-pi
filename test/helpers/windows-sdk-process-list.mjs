import childProcess from "node:child_process";
import { syncBuiltinESMExports } from "node:module";
import path from "node:path";
import { promisify } from "node:util";

const isProcessListCommand = (file, args) =>
  path.basename(file).toLowerCase() === "powershell.exe" && args.at(-1)?.includes("Get-CimInstance Win32_Process");

function interceptWindowsSdkProcessList(handle) {
  const original = childProcess.execFile;
  const run = promisify(original);
  const replacement = (...args) => original(...args);
  replacement[promisify.custom] = (file, args, options) =>
    isProcessListCommand(file, args) ? handle(() => run(file, args, options)) : run(file, args, options);
  childProcess.execFile = replacement;
  syncBuiltinESMExports();
  return () => {
    childProcess.execFile = original;
    syncBuiltinESMExports();
  };
}

export function mockWindowsSdkProcessList(readProcesses) {
  return interceptWindowsSdkProcessList(() => Promise.resolve({ stdout: JSON.stringify(readProcesses()), stderr: "" }));
}

export function filterWindowsSdkProcessList(filterProcesses) {
  return interceptWindowsSdkProcessList(async runActual => {
    const result = await runActual();
    return { ...result, stdout: JSON.stringify(filterProcesses(JSON.parse(result.stdout))) };
  });
}

if (process.platform === "win32" && process.env.METIS_TEST_WINDOWS_SDK_PROCESS_LIST === "empty") {
  mockWindowsSdkProcessList(() => []);
}
