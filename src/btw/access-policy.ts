export type BtwAccess = "read" | "write";

export const BTW_READ_TOOLS = ["read", "grep", "find", "ls"] as const;
export const BTW_WRITE_TOOLS = [...BTW_READ_TOOLS, "bash", "edit", "write"] as const;

export function btwTools(access: BtwAccess): string[] {
	return [...(access === "write" ? BTW_WRITE_TOOLS : BTW_READ_TOOLS)];
}

export function isBtwAccess(value: unknown): value is BtwAccess {
	return value === "read" || value === "write";
}

export function isBtwToolAllowed(access: BtwAccess, toolName: string): boolean {
	if (access === "write") return (BTW_WRITE_TOOLS as readonly string[]).includes(toolName);
	return (BTW_READ_TOOLS as readonly string[]).includes(toolName);
}

/** Shared read/write enforcement rule used by both `access.ts` and the native BTW bridge. */
export function checkBtwToolAccess(access: BtwAccess, toolName: string): { block: true; reason: string } | undefined {
	if (access === "read" && !(BTW_READ_TOOLS as readonly string[]).includes(toolName)) {
		return {
			block: true,
			reason: "BTW read mode: switch to write in the BTW page before using this tool.",
		};
	}
	return undefined;
}
