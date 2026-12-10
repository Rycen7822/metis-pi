import type { ActionPayload } from "../protocol-types.ts";
import { BridgeActionError, SingleViewBridge, asPayloadRecord } from "./bridge-helpers.ts";
import type { BridgeActionContext } from "./types.ts";

export const MCP_BRIDGE_ID = "mcp";
export const MCP_VIEW_ID = "mcp";

export type McpServerConnectionStatus =
	| "connected"
	| "connecting"
	| "disconnected"
	| "auth_required"
	| "error"
	| "disabled";

export interface McpServerPanelItem {
	name: string;
	transport: "stdio" | "http" | "unknown";
	status: McpServerConnectionStatus;
	enabled: boolean;
	toolsCount: number;
	resourceCount?: number;
	tools?: string[];
	cached?: boolean;
	error?: string;
	source?: string;
	supportsAuth?: boolean;
}

export interface McpPanelState {
	open: boolean;
	servers: McpServerPanelItem[];
	errors: string[];
	busyServer: string | null;
}

export interface McpPanelController {
	listServers(): Promise<McpServerPanelItem[]> | McpServerPanelItem[];
	getErrors?(): string[];
	reconnect?(serverName?: string, signal?: AbortSignal): Promise<void>;
	authenticate?(serverName: string, mode: "login" | "logout", signal?: AbortSignal): Promise<void>;
	toggle?(serverName: string, enabled: boolean): Promise<void>;
	reload?(signal?: AbortSignal): Promise<void>;
}

export class McpPanelBridge extends SingleViewBridge<McpPanelController, "mcp"> {
	private servers: McpServerPanelItem[] = [];
	private errors: string[] = [];
	private busyServer: string | null = null;

	constructor(controller?: McpPanelController) {
		super(MCP_BRIDGE_ID, MCP_VIEW_ID, "mcp", "MCP Servers", controller);
	}

	getState(): McpPanelState {
		return {
			open: this.view.isOpen,
			servers: this.servers.map((s) => ({ ...s })),
			errors: [...this.errors],
			busyServer: this.busyServer,
		};
	}

	async refresh(): Promise<McpPanelState> {
		if (this.controller) {
			this.servers = [...(await this.controller.listServers())];
			this.errors = [...(this.controller.getErrors?.() ?? [])];
		}
		this.view.patchIfOpen(this.host, () => this.getState());
		return this.getState();
	}

	async open(): Promise<McpPanelState> {
		await this.refresh();
		return this.view.openOrPatch(this.host, () => this.getState());
	}

	close(reason = "user_closed"): void {
		this.view.close(this.host, reason);
	}

	override onSessionTransition(reason: string): void {
		super.onSessionTransition(reason);
		this.servers = [];
		this.errors = [];
		this.busyServer = null;
	}

	private requireServer(name: string): McpServerPanelItem {
		const found = this.servers.find((s) => s.name === name);
		if (!found) {
			throw new BridgeActionError("UNKNOWN_MCP_SERVER", `Unknown MCP server "${name}"`);
		}
		return found;
	}

	private async withBusyServer(label: string, run: () => Promise<void> | void): Promise<McpPanelState> {
		this.busyServer = label;
		this.view.patchIfOpen(this.host, () => this.getState());
		try {
			await run();
		} finally {
			this.busyServer = null;
			await this.refresh();
		}
		return this.getState();
	}

	protected async handleAction(action: ActionPayload, ctx: BridgeActionContext): Promise<unknown> {
		const payload = asPayloadRecord(action.payload);
		switch (action.kind) {
			case "open":
				return this.open();
			case "refresh":
				return this.refresh();
			case "reconnect": {
				const server = typeof payload.server === "string" ? payload.server : undefined;
				if (server) this.requireServer(server);
				return this.withBusyServer(server ?? "*", () => this.controller?.reconnect?.(server, ctx.signal));
			}
			case "auth": {
				const server = typeof payload.server === "string" ? payload.server : "";
				const item = this.requireServer(server);
				const mode = payload.mode === "logout" ? "logout" : "login";
				if (item.supportsAuth === false) {
					throw new BridgeActionError("MCP_AUTH_UNSUPPORTED", `MCP server "${server}" does not support OAuth auth`);
				}
				if (!this.controller?.authenticate) {
					throw new BridgeActionError("MCP_AUTH_UNAVAILABLE", "MCP authentication handler is unavailable");
				}
				return this.withBusyServer(server, () => this.controller!.authenticate!(server, mode, ctx.signal));
			}
			case "toggle": {
				const server = typeof payload.server === "string" ? payload.server : "";
				const item = this.requireServer(server);
				const enabled = typeof payload.enabled === "boolean" ? payload.enabled : !item.enabled;
				if (!this.controller?.toggle) {
					throw new BridgeActionError("MCP_TOGGLE_UNAVAILABLE", "MCP toggle handler is unavailable");
				}
				return this.withBusyServer(server, () => this.controller!.toggle!(server, enabled));
			}
			case "reload":
				return this.withBusyServer("*", () => this.controller?.reload?.(ctx.signal));
			case "close":
				this.close(typeof payload.reason === "string" ? payload.reason : "user_closed");
				return { closed: true };
			default:
				throw new BridgeActionError("UNKNOWN_MCP_ACTION", `Unsupported MCP action "${action.kind}"`);
		}
	}
}
