import type { UsageController } from "../../usage/controller.ts";
import type { UsagePanelState } from "../../usage/types.ts";
import type { ActionPayload } from "../protocol-types.ts";
import { BridgeActionError, ManagedViewSlot, asPayloadRecord } from "./bridge-helpers.ts";
import type { MetisBridge, MetisBridgeHost } from "./types.ts";

export const USAGE_BRIDGE_ID = "usage";
export const USAGE_VIEW_ID = "usage";

export interface UsageBridgeController {
  createController(callbacks: { onChange: (state: UsagePanelState) => void }): UsageController;
}

const SUPPORTED_ACTIONS = new Set([
  "set_view",
  "cycle_view",
  "set_period",
  "step_period",
  "cycle_metric",
  "cycle_group",
  "toggle_cumulative",
  "toggle_series",
  "show_all_series",
  "toggle_provider",
  "set_filter",
  "hide_provider",
  "reset_table",
  "export",
  "refresh",
]);

export class UsageBridge implements MetisBridge {
  readonly id = USAGE_BRIDGE_ID;

  private host?: MetisBridgeHost;
  private factory?: UsageBridgeController;
  private controller?: UsageController;
  private unregisterAction?: () => void;
  private readonly view = new ManagedViewSlot(USAGE_VIEW_ID, "usage", "Usage");

  constructor(factory?: UsageBridgeController) {
    this.factory = factory;
  }

  attach(host: MetisBridgeHost): void {
    this.host = host;
    this.unregisterAction?.();
    this.unregisterAction = host.registerActionHandler(USAGE_VIEW_ID, (action) => this.handleAction(action));
  }

  setController(factory?: UsageBridgeController): void {
    this.factory = factory;
  }

  open(): UsagePanelState {
    if (!this.factory) throw new BridgeActionError("USAGE_UNAVAILABLE", "Usage controller is unavailable");
    this.controller?.dispose();
    const ctrl = this.factory.createController({
      onChange: (state) => this.view.patchIfOpen(this.host, () => state),
    });
    this.controller = ctrl;
    const initial = ctrl.getState();
    const opened = this.view.openOrPatch(this.host, () => initial);
    void ctrl.start();
    return opened;
  }

  close(reason = "user_closed"): void {
    this.controller?.dispose();
    this.controller = undefined;
    this.view.close(this.host, reason);
  }

  onSessionTransition(reason: string): void {
    this.close(reason);
  }

  dispose(reason: string): void {
    this.close(reason);
    this.unregisterAction?.();
    this.unregisterAction = undefined;
    this.host = undefined;
  }

  private handleAction(action: ActionPayload): unknown {
    if (action.kind === "open") return this.open();
    if (action.kind === "close") {
      this.close("user_closed");
      return { closed: true };
    }
    if (!SUPPORTED_ACTIONS.has(action.kind)) {
      throw new BridgeActionError("UNKNOWN_USAGE_ACTION", `Unsupported usage action "${action.kind}"`);
    }
    if (!this.controller) return this.open();
    this.controller.handleAction(action.kind, asPayloadRecord(action.payload));
    return { ok: true };
  }
}
