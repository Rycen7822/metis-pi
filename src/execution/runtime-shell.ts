import { win32 } from "node:path";
import { getAgentDir, getShellConfig, SettingsManager, type ExtensionContext } from "@earendil-works/pi-coding-agent";

export const CODEX_FALLBACK_SHELL = "/bin/bash";
const POWERSHELL_UTF8_PREFIX = "try { [Console]::OutputEncoding=[System.Text.Encoding]::UTF8 } catch {}\n";
const WINDOWS_POWERSHELL_EXIT_SUFFIX =
	'\n;\nif ($?) { exit 0 }\nif (($LASTEXITCODE -eq 0) -and ("$($Error[0].FullyQualifiedErrorId)" -like "NativeCommandError*")) { exit 0 }\nexit 1';

export function isFishShell(shell: string | undefined): boolean {
	const name = shell?.replace(/\\/g, "/").split("/").pop()?.toLowerCase();
	return name === "fish";
}

export function getCodexRuntimeShell(shell: string | undefined): string {
	if (!shell) {
		return CODEX_FALLBACK_SHELL;
	}
	if (!isFishShell(shell)) return shell;
	return process.platform === "win32" ? getShellConfig().shell : CODEX_FALLBACK_SHELL;
}

function getShellName(shell: string): string {
	return shell.replace(/\\/g, "/").split("/").pop()?.toLowerCase() ?? shell.toLowerCase();
}

export function wrapPowerShellCommand(shell: string, command: string, tty: boolean): string {
	const suffix = !tty && win32.basename(shell).toLowerCase() === "powershell.exe" && !command.endsWith("`")
		? WINDOWS_POWERSHELL_EXIT_SUFFIX
		: "";
	return `${POWERSHELL_UTF8_PREFIX}${command}${suffix}`;
}

export function getCodexShellArgs(shell: string, command: string, login: boolean, tty = false): string[] {
	const name = getShellName(shell);
	if (name === "cmd" || name === "cmd.exe") {
		return ["/d", "/s", "/c", command];
	}
	if (name === "powershell" || name === "powershell.exe" || name === "pwsh" || name === "pwsh.exe") {
		return tty
			? ["-NoLogo", "-NoProfile", "-ExecutionPolicy", "Bypass", "-Command", command]
			: ["-NoLogo", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-Command", command];
	}
	return login ? ["-lc", command] : ["-c", command];
}

export function getDefaultCodexRuntimeShell(configuredShellPath?: string): string {
	if (configuredShellPath) {
		return getCodexRuntimeShell(getShellConfig(configuredShellPath).shell);
	}
	if (process.platform === "win32") {
		return getShellConfig().shell;
	}
	return getCodexRuntimeShell(process.env["SHELL"]);
}

export function getPiShellSettings(
	ctx: Pick<ExtensionContext, "cwd" | "isProjectTrusted">,
	agentDir: string = getAgentDir(),
): { shellPath: string | undefined; commandPrefix: string | undefined } {
	const settings = SettingsManager.create(ctx.cwd, agentDir, {
		projectTrusted: ctx.isProjectTrusted(),
	});
	return {
		shellPath: settings.getShellPath(),
		commandPrefix: settings.getShellCommandPrefix(),
	};
}

export function getPiConfiguredShellPath(
	ctx: Pick<ExtensionContext, "cwd" | "isProjectTrusted">,
	agentDir: string = getAgentDir(),
): string | undefined {
	return getPiShellSettings(ctx, agentDir).shellPath;
}
