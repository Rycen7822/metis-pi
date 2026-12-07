import type { ContextViewController } from "../../context-view/controller.ts";
import type { ContextViewPanelState, ContextViewTab } from "../../context-view/types.ts";
import type { ActionPayload } from "../protocol-types.ts";
import { BridgeActionError, ManagedViewSlot, asPayloadRecord } from "./bridge-helpers.ts";
import type { MetisBridge, MetisBridgeHost } from "./types.ts";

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

export class ContextViewBridge implements MetisBridge {
  readonly id = CONTEXT_VIEW_BRIDGE_ID;

  private host?: MetisBridgeHost;
  private factory?: ContextViewBridgeController;
  private controller?: ContextViewController;
  private unregisterAction?: () => void;
  private readonly view = new ManagedViewSlot(CONTEXT_VIEW_ID, "context_view", "Context");

  constructor(factory?: ContextViewBridgeController) {
    this.factory = factory;
  }

  attach(host: MetisBridgeHost): void {
    this.host = host;
    this.unregisterAction?.();
    this.unregisterAction = host.registerActionHandler(CONTEXT_VIEW_ID, (action) => this.handleAction(action));
  }

  setController(factory?: ContextViewBridgeController): void {
    this.factory = factory;
  }

  open(initialTab?: ContextViewTab): ContextViewPanelState {
    if (!this.factory) throw new BridgeActionError("CONTEXT_VIEW_UNAVAILABLE", "Context view controller is unavailable");
    this.controller?.dispose();
    const ctrl = this.factory.createController({
      initialTab,
      onChange: (state) => this.view.patchIfOpen(this.host, () => state),
    });
    this.controller = ctrl;
    const initial = ctrl.getState();
    return this.view.openOrPatch(this.host, () => initial);
  }

  close(reason = "user_closed"): void {
    this.controller?.dispose();
    this.controller = undefined;
    this.view.close(this.host, reason);
  }

  onSessionTransition(reason: string): void {
    this.close(reason);
    this.factory = undefined;
  }

  dispose(reason: string): void {
    this.close(reason);
    this.unregisterAction?.();
    this.unregisterAction = undefined;
    this.host = undefined;
  }

  private handleAction(action: ActionPayload): unknown {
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
    if (!this.controller) return this.open();
    const res = this.controller.handleAction(action.kind, asPayloadRecord(action.payload));
    if (res.copyText) {
      const state = this.controller.getState();
      this.view.patchIfOpen(this.host, () => ({ ...state, copyText: res.copyText }));
    }
    return { ok: true };
  }
}
