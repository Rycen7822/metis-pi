import type { ContextViewController } from "../../context-view/controller.ts";
import type { ContextViewPanelState, ContextViewTab } from "../../context-view/types.ts";
import type { ActionPayload } from "../protocol-types.ts";
import { BridgeActionError, SingleViewBridge, asPayloadRecord } from "./bridge-helpers.ts";

export const CONTEXT_VIEW_BRIDGE_ID = "context_view";
export const CONTEXT_VIEW_ID = "context_view";

export interface ContextViewBridgeController {
  createController(callbacks: {
    initialTab?: ContextViewTab;
    onChange: (state: ContextViewPanelState) => void;
  }): ContextViewController;
}

const SUPPORTED_ACTIONS = new Set([
  "set_tab",
  "toggle_tab",
  "toggle_zoom",
  "toggle_pct",
  "cycle_icon_style",
  "open_category",
  "open_block",
  "usage_back",
  "set_usage_search",
  "set_inj_filter",
  "toggle_inj_filter_mode",
  "open_injection",
  "inj_back",
  "set_inj_search",
  "copy",
  "refresh",
]);

export class ContextViewBridge extends SingleViewBridge<ContextViewBridgeController, "context_view"> {
  private activeController?: ContextViewController;

  constructor(factory?: ContextViewBridgeController) {
    super(CONTEXT_VIEW_BRIDGE_ID, CONTEXT_VIEW_ID, "context_view", "Context", factory);
  }

  open(initialTab?: ContextViewTab): ContextViewPanelState {
    if (!this.controller) throw new BridgeActionError("CONTEXT_VIEW_UNAVAILABLE", "Context view controller is unavailable");
    this.activeController?.dispose();
    const ctrl = this.controller.createController({
      initialTab,
      onChange: (state) => this.view.patchIfOpen(this.host, () => state),
    });
    this.activeController = ctrl;
    const initial = ctrl.getState();
    return this.view.openOrPatch(this.host, () => initial);
  }

  close(reason = "user_closed"): void {
    this.activeController?.dispose();
    this.activeController = undefined;
    this.view.close(this.host, reason);
  }

  override onSessionTransition(reason: string): void {
    super.onSessionTransition(reason);
    this.controller = undefined;
  }

  protected handleAction(action: ActionPayload): unknown {
    if (action.kind === "open") {
      const p = asPayloadRecord(action.payload);
      const tab = p.tab === "injections" ? "injections" : p.tab === "usage" ? "usage" : undefined;
      return this.open(tab);
    }
    if (action.kind === "close") {
      this.close("user_closed");
      return { closed: true };
    }
    if (!SUPPORTED_ACTIONS.has(action.kind)) {
      throw new BridgeActionError("UNKNOWN_CONTEXT_VIEW_ACTION", `Unsupported context view action "${action.kind}"`);
    }
    if (!this.activeController) return this.open();
    const res = this.activeController.handleAction(action.kind, asPayloadRecord(action.payload));
    if (res.copyText) {
      const state = this.activeController.getState();
      this.view.patchIfOpen(this.host, () => ({ ...state, copyText: res.copyText }));
    }
    return { ok: true };
  }
}
