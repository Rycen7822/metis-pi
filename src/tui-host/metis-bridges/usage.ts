import type { UsageController } from "../../usage/controller.ts";
import type { UsagePanelState } from "../../usage/types.ts";
import type { ActionPayload } from "../protocol-types.ts";
import { BridgeActionError, SingleViewBridge, asPayloadRecord } from "./bridge-helpers.ts";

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

export class UsageBridge extends SingleViewBridge<UsageBridgeController, "usage"> {
  private activeController?: UsageController;

  constructor(factory?: UsageBridgeController) {
    super(USAGE_BRIDGE_ID, USAGE_VIEW_ID, "usage", "Usage", factory);
  }

  open(): UsagePanelState {
    if (!this.controller) throw new BridgeActionError("USAGE_UNAVAILABLE", "Usage controller is unavailable");
    this.activeController?.dispose();
    const ctrl = this.controller.createController({
      onChange: (state) => this.view.patchIfOpen(this.host, () => state),
    });
    this.activeController = ctrl;
    const initial = ctrl.getState();
    const opened = this.view.openOrPatch(this.host, () => initial);
    void ctrl.start();
    return opened;
  }

  close(reason = "user_closed"): void {
    this.activeController?.dispose();
    this.activeController = undefined;
    this.view.close(this.host, reason);
  }

  protected handleAction(action: ActionPayload): unknown {
    if (action.kind === "open") return this.open();
    if (action.kind === "close") {
      this.close("user_closed");
      return { closed: true };
    }
    if (!SUPPORTED_ACTIONS.has(action.kind)) {
      throw new BridgeActionError("UNKNOWN_USAGE_ACTION", `Unsupported usage action "${action.kind}"`);
    }
    if (!this.activeController) return this.open();
    this.activeController.handleAction(action.kind, asPayloadRecord(action.payload));
    return { ok: true };
  }
}
