import type { WorkbenchDispatchAction, WorkbenchViewState } from "../../custom-providers/types.ts";
import type { CustomProvidersWorkbench } from "../../custom-providers/workbench.ts";
import type { ActionPayload } from "../protocol-types.ts";
import { BridgeActionError, ManagedViewSlot, asPayloadRecord } from "./bridge-helpers.ts";
import type { BridgeActionContext, MetisBridge, MetisBridgeHost } from "./types.ts";

export const CUSTOM_PROVIDERS_BRIDGE_ID = "custom_providers";
export const CUSTOM_PROVIDERS_VIEW_ID = "custom_providers";

export interface CustomProvidersController {
  createWorkbench(callbacks: {
    onStateChange: (state: WorkbenchViewState) => void;
    onNotify: (level: "info" | "warning" | "error", message: string) => void;
  }): CustomProvidersWorkbench;
}

const str = (rec: Record<string, unknown>, key: string): string => (typeof rec[key] === "string" ? (rec[key] as string) : "");

function parseAction(action: ActionPayload): WorkbenchDispatchAction {
  const p = asPayloadRecord(action.payload);
  switch (action.kind) {
    case "select":
      return { kind: "select", value: str(p, "value") };
    case "toggle":
      return { kind: "toggle", value: str(p, "value") };
    case "toggle_all":
      return { kind: "toggle_all", ...(Array.isArray(p.values) ? { values: p.values.filter((v): v is string => typeof v === "string") } : {}) };
    case "edit_field":
      return { kind: "edit_field", itemValue: str(p, "itemValue"), fieldAction: str(p, "fieldAction"), value: str(p, "value") };
    case "action":
      return { kind: "action", actionId: str(p, "actionId"), ...(typeof p.itemValue === "string" ? { itemValue: p.itemValue } : {}) };
    case "back":
      return { kind: "back" };
    case "close":
      return { kind: "close" };
    default:
      throw new BridgeActionError("UNKNOWN_CUSTOM_PROVIDERS_ACTION", `Unsupported action "${action.kind}"`);
  }
}

export class CustomProvidersBridge implements MetisBridge {
  readonly id = CUSTOM_PROVIDERS_BRIDGE_ID;

  private host?: MetisBridgeHost;
  private controller?: CustomProvidersController;
  private workbench?: CustomProvidersWorkbench;
  private unregisterAction?: () => void;
  private activeAbort?: AbortController;
  private readonly view = new ManagedViewSlot(CUSTOM_PROVIDERS_VIEW_ID, "custom_providers", "Custom providers");

  constructor(controller?: CustomProvidersController) {
    this.controller = controller;
  }

  attach(host: MetisBridgeHost): void {
    this.host = host;
    this.unregisterAction?.();
    this.unregisterAction = host.registerActionHandler(CUSTOM_PROVIDERS_VIEW_ID, (action, ctx) => this.handleAction(action, ctx));
  }

  setController(controller?: CustomProvidersController): void {
    this.controller = controller;
  }

  open(): WorkbenchViewState {
    if (!this.controller) throw new BridgeActionError("CUSTOM_PROVIDERS_UNAVAILABLE", "Custom providers controller is unavailable");
    this.cancelInFlight();
    const wb = this.controller.createWorkbench({
      onStateChange: (state) => {
        if (this.workbench !== wb) return;
        this.view.patchIfOpen(this.host, () => state);
      },
      onNotify: (level, message) => {
        if (this.workbench !== wb) return;
        this.host?.notify(level, message);
      },
    });
    this.workbench = wb;
    const initial = wb.getViewState();
    return this.view.openOrPatch(this.host, () => initial);
  }

  close(reason = "user_closed"): void {
    this.cancelInFlight();
    this.workbench = undefined;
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

  private cancelInFlight(): void {
    this.activeAbort?.abort();
    this.activeAbort = undefined;
  }

  private async handleAction(action: ActionPayload, ctx: BridgeActionContext): Promise<unknown> {
    if (action.kind === "open") return this.open();
    if (action.kind === "close") {
      this.close("user_closed");
      return { closed: true };
    }
    if (!this.workbench) return this.open();

    const wb = this.workbench;
    const parsed = parseAction(action);
    this.cancelInFlight();
    const ac = new AbortController();
    this.activeAbort = ac;
    const onAbort = () => ac.abort(ctx.signal.reason);
    ctx.signal.addEventListener("abort", onAbort, { once: true });
    try {
      const res = await wb.dispatch(parsed, ac.signal);
      if (ac.signal.aborted || this.activeAbort !== ac || this.workbench !== wb) {
        return { ok: false, cancelled: true };
      }
      if (res.closed) {
        this.close("user_closed");
        return { closed: true };
      }
      this.view.patchIfOpen(this.host, () => ({ ...res.state, ...(res.fieldError ? { fieldError: res.fieldError } : {}) }));
      return { ok: !res.fieldError, ...(res.fieldError ? { fieldError: res.fieldError } : {}) };
    } finally {
      ctx.signal.removeEventListener("abort", onAbort);
      if (this.activeAbort === ac) this.activeAbort = undefined;
    }
  }
}
