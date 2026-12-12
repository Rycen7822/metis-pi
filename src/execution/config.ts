import { getAgentDir } from "@earendil-works/pi-coding-agent";
import {
	defaultMetisConfig,
	isMetisConfigTable,
	metisConfigPath,
	readMetisConfigSection,
	readMetisConfigStamp,
	updateMetisConfig,
} from "../configuration/store.ts";

export type ExecutionConfig = {
	tools: { autoReasoning: boolean; customRustBinariesDir: string };
};
export const EXECUTION_DEFAULTS = defaultMetisConfig()["execution"] as ExecutionConfig;
export const executionConfigPath = () => metisConfigPath(getAgentDir());
export const executionConfigStamp = () => readMetisConfigStamp(getAgentDir());
export function readExecutionConfig(): ExecutionConfig {
	const config: ExecutionConfig = { tools: { ...EXECUTION_DEFAULTS.tools } };
	const section = readMetisConfigSection(getAgentDir(), "execution").value;
	const source = isMetisConfigTable(section) ? section["tools"] : undefined;
	const target = config.tools as Record<string, unknown>;
	for (const key of Object.keys(config.tools)) {
		const value = isMetisConfigTable(source) ? source[key] : undefined;
		if (typeof value === typeof target[key]) target[key] = value;
	}
	return config;
}
export function writeExecutionConfig(config: { tools?: Partial<ExecutionConfig["tools"]> }): void {
	updateMetisConfig(getAgentDir(), { execution: config });
}
