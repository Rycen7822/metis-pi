import type { CustomProvidersWorkbench } from "../../custom-providers/workbench-session.ts";
import type { WorkbenchDispatchAction, WorkbenchViewState } from "../../custom-providers/workbench-protocol.ts";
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

export class CustomProvidersBridge implements MetisBridge {
  readonly id = CUSTOM_PROVIDERS_BRIDGE_ID;

  private host: MetisBridgeHost | undefined;
  private controller: CustomProvidersController | undefined;
  private workbench: CustomProvidersWorkbench | undefined;
  private unregisterAction: (() => void) | undefined;
  private activeAbort: AbortController | undefined;
  private readonly view = new ManagedViewSlot(CUSTOM_PROVIDERS_VIEW_ID, "custom_providers", "Custom providers");

  constructor(controller?: CustomProvidersController) {
    this.controller = controller;
  }

  attach(host: MetisBridgeHost): void {
    this.host = host;
    this.unregisterAction?.();
    this.unregisterAction = host.registerActionHandler(CUSTOM_PROVIDERS_VIEW_ID, (action, ctx) =>
      this.handleAction(action, ctx),
    );
  }

  setController(controller: CustomProvidersController | undefined): void {
    this.controller = controller;
  }

  open(): WorkbenchViewState {
    if (!this.controller) {
      throw new BridgeActionError("CUSTOM_PROVIDERS_UNAVAILABLE", "Custom providers controller is unavailable");
    }
    this.cancelInFlight();
    this.workbench = this.controller.createWorkbench({
      onStateChange: (state) => {
        this.view.patchIfOpen(this.host, () => state);
      },
      onNotify: (level, message) => {
        this.host?.notify(level, message);
      },
    });
    const initial = this.workbench.getViewState();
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
    this.onSessionTransition(reason);
    this.unregisterAction?.();
    this.unregisterAction = undefined;
    this.host = undefined;
  }

  private cancelInFlight(): void {
    this.activeAbort?.abort();
    this.activeAbort = undefined;
  }

  private parseAction(action: ActionPayload): WorkbenchDispatchAction {
    const payload = asPayloadRecord(action.payload);
    switch (action.kind) {
      case "select":
        return { kind: "select", value: typeof payload.value === "string" ? payload.value : "" };
      case "toggle":
        return { kind: "toggle", value: typeof payload.value === "string" ? payload.value : "" };
      case "toggle_all":
        return {
          kind: "toggle_all",
          ...(Array.isArray(payload.values)
            ? { values: payload.values.filter((v): v is string => typeof v === "string") }
            : {}),
        };
      case "edit_field":
        return {
          kind: "edit_field",
          itemValue: typeof payload.itemValue === "string" ? payload.itemValue : "",
          fieldAction: typeof payload.fieldAction === "string" ? payload.fieldAction : "",
          value: typeof payload.value === "string" ? payload.value : "",
        };
      case "action":
        return {
          kind: "action",
          actionId: typeof payload.actionId === "string" ? payload.actionId : "",
          ...(typeof payload.itemValue === "string" ? { itemValue: payload.itemValue } : {}),
        };
      case "back":
        return { kind: "back" };
      case "close":
        return { kind: "close" };
      default:
        throw new BridgeActionError("UNKNOWN_CUSTOM_PROVIDERS_ACTION", `Unsupported action "${action.kind}"`);
    }
  }

  private async handleAction(action: ActionPayload, ctx: BridgeActionContext): Promise<unknown> {
    if (action.kind === "open") return this.open();
    if (action.kind === "close") {
      this.close("user_closed");
      return { closed: true };
    }
    if (!this.workbench) return this.open();

    const parsed = this.parseAction(action);
    this.cancelInFlight();
    const ac = new AbortController();
    this.activeAbort = ac;
    const onParentAbort = () => ac.abort(ctx.signal.reason);
    ctx.signal.addEventListener("abort", onParentAbort, { once: true });

    try {
      const res = await this.workbench.dispatch(parsed, ac.signal);
      if (res.closed) {
        this.close("user_closed");
        return { closed: true };
      }
      this.view.patchIfOpen(this.host, () => ({
        ...res.state,
        ...(res.fieldError ? { fieldError: res.fieldError } : {}),
      }));
      return {
        ok: !res.fieldError,
        ...(res.fieldError ? { fieldError: res.fieldError } : {}),
      };
    } finally {
      ctx.signal.removeEventListener("abort", onParentAbort);
      if (this.activeAbort === ac) this.activeAbort = undefined;
    }
  }
}
