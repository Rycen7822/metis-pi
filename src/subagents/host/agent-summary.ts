import { stripVTControlCharacters } from "node:util";

export interface WidgetAgent {
	id: string;
	name: string;
	state: string;
	cleanup?: string;
	started?: number;
	active_tools?: string[];
	tool_uses?: number;
	total_tokens?: number;
	thinking?: boolean;
}

export const cleanLabel = (text: string) =>
	stripVTControlCharacters(text)
		.replace(/[\u0000-\u001f\u007f-\u009f]/g, " ")
		.replace(/\s+/g, " ")
		.trim();

const ACTIVE = new Set(["starting", "running", "needs_input", "stopping"]);

const ACTIONS: Record<string, string> = {
	read: "reading",
	bash: "running command",
	powershell: "running command",
	exec_command: "running command",
	write_stdin: "waiting for command",
	edit: "editing",
	write: "writing",
	apply_patch: "applying patch",
	grep: "searching",
	find: "finding files",
	ls: "listing",
};

export const isActiveAgent = (agent: WidgetAgent): boolean => ACTIVE.has(agent.state);
export const activeAgents = (agents: WidgetAgent[]): WidgetAgent[] => agents.filter(isActiveAgent);

export function describeAgentActivity(agent: WidgetAgent): string {
	if (agent.state === "needs_input") return "waiting for input";
	const tools = [...new Set((agent.active_tools ?? []).filter((tool) => typeof tool === "string"))];
	if (tools.length > 0) {
		return `${tools.map((tool) => ACTIONS[tool] ?? cleanLabel(tool)).join(", ")}…`;
	}
	if (agent.state === "running") {
		return agent.thinking === true ? "thinking…" : "working…";
	}
	return agent.state;
}
