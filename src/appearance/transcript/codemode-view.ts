import { CODEMODE_HELPERS, readCodemodeActions, type CodemodeAction } from "./codemode-actions.ts";
import { readStoredChanges } from "../codemode-stored-changes.ts";
import { isOwnedShellCall } from "./tool-presentation.ts";
import { asRecord } from "../../presentation/tool-names.ts";
import { safeText, shellTitle } from "../../presentation/terminal-text.ts";
import type { Component, DiffFactory, Highlight, Palette, Renderers, TextFactory, ViewContext, ViewOptions } from "../../presentation/contracts.ts";
import { MouseRegion, visibleWidth, wrapTextWithAnsi } from "@earendil-works/pi-tui";
import { createDiffComponent } from "../../presentation/components/tool-components.ts";
import { createHangingText } from "../../presentation/components/rows.ts";
import { diffStatsFromRows } from "../../presentation/diff.ts";
import { toolResultBody } from "../../presentation/components/tool-layout.ts";
import { stackComponents } from "../../selection-copy/stack.ts";
import { copySourceFor, deferCopyProduct, resolveCopyProduct, registerProduct, sliceCopySource } from "../../selection-copy/model.ts";
import { CODEMODE_ORANGE, detectColorLevel, foregroundAnsi, FG_DEFAULT, type ColorLevel } from "../../presentation/palette.ts";

interface CodemodeTimerState {
  startedAt?: number;
  endedAt?: number;
  interval?: ReturnType<typeof setInterval>;
}

function timerState(context: ViewContext): CodemodeTimerState | undefined {
  if (!context.state || typeof context.state !== "object") return;
  const state = context.state as { codemodeTimer?: CodemodeTimerState };
  return (state.codemodeTimer ??= {});
}

function formatToolDuration(ms: number): string {
  const seconds = ms / 1000;
  if (seconds < 60) return `${seconds.toFixed(1)}s`;
  const totalSeconds = Math.floor(seconds);
  const minutes = Math.floor(totalSeconds / 60), remainder = totalSeconds % 60;
  if (minutes < 60) return `${minutes}m ${remainder}s`;
  return `${Math.floor(minutes / 60)}h ${minutes % 60}m ${remainder}s`;
}

function toolTimerText(context: ViewContext, isPartial: boolean): string | undefined {
  const state = timerState(context);
  if (state?.startedAt !== undefined && isPartial && !context.isError && !state.interval && context.invalidate) {
    state.interval = setInterval(context.invalidate, 1000);
    state.interval.unref();
  }
  if (state && (!isPartial || context.isError)) {
    state.endedAt ??= Date.now();
    clearInterval(state.interval);
    state.interval = undefined;
  }
  if (!isPartial && context.durationMs !== undefined) return `Took ${formatToolDuration(context.durationMs)}`;
  if (state?.startedAt === undefined) return;
  return `${isPartial ? "Elapsed" : "Took"} ${formatToolDuration((state.endedAt ?? Date.now()) - state.startedAt)}`;
}

interface NestedView {
  name: string;
  order: number;
  args: unknown;
  result?: unknown;
  isError: boolean;
  isPartial: boolean;
  bytes: number;
}
interface NestedParent {
  calls: Map<string, NestedView>;
  nextOrder: number;
  history?: { value: unknown; bytes: number };
}
interface NestedEvent {
  toolCallId: string;
  toolName: string;
  parentToolCallId?: string;
  args?: unknown;
  result?: unknown;
  isError?: boolean;
}

// UI-only references to finalized lifecycle data, never tool_result intercepts.
// Refuse oversize results instead of cutting a diff or changing its evidence.
function sizeOf(value: unknown, seen = new Set<object>(), depth = 0): number {
  if (typeof value === "string") return value.length * 2;
  if (!value || typeof value !== "object" || seen.has(value)) return 0;
  if (seen.size >= 4096 || depth >= 32) return Infinity;
  seen.add(value);
  let bytes = 32;
  for (const [key, item] of Object.entries(value)) {
    bytes += key.length * 2 + 16 + sizeOf(item, seen, depth + 1);
    if (bytes > 4 * 1024 * 1024) return Infinity;
  }
  return bytes;
}

export class CodemodeViewStore {
  readonly #parents = new Map<string, NestedParent>();
  #bytes = 0;
  readonly #maxBytes: number;
  constructor(maxBytes = 4 * 1024 * 1024) { this.#maxBytes = maxBytes; }

  #makeRoom(bytes: number, keep?: NestedView): boolean {
    if (bytes > this.#maxBytes) return false;
    if (this.#bytes + bytes <= this.#maxBytes) return true;
    const evict: { parent: NestedParent; id?: string; bytes: number }[] = [];
    let freed = 0;
    parents: for (const parent of this.#parents.values()) {
      if (parent.history) {
        evict.push({ parent, bytes: parent.history.bytes });
        freed += parent.history.bytes;
        if (this.#bytes + bytes - freed <= this.#maxBytes) break;
      }
      for (const [id, view] of parent.calls) {
        if (view === keep || view.isPartial) continue;
        evict.push({ parent, id, bytes: view.bytes });
        freed += view.bytes;
        if (this.#bytes + bytes - freed <= this.#maxBytes) break parents;
      }
    }
    if (this.#bytes + bytes - freed > this.#maxBytes) return false;
    for (const entry of evict) {
      if (entry.id === undefined) entry.parent.history = undefined;
      else entry.parent.calls.delete(entry.id);
      this.#bytes -= entry.bytes;
    }
    return true;
  }

  start(event: NestedEvent, ownedCodemode = false): void {
    if (!event.parentToolCallId) {
      if (!ownedCodemode) return;
      if (!this.#parents.has(event.toolCallId)) this.#parents.set(event.toolCallId, { calls: new Map(), nextOrder: 0 });
      if (this.#parents.size > 64) {
        const oldest = this.#parents.keys().next().value!, parent = this.#parents.get(oldest)!;
        for (const view of parent.calls.values()) this.#bytes -= view.bytes;
        this.#bytes -= parent.history?.bytes ?? 0;
        this.#parents.delete(oldest);
      }
      return;
    }
    const parent = this.#parents.get(event.parentToolCallId);
    if (!parent || parent.calls.has(event.toolCallId)) return;
    // Count starts even when their payload cannot be admitted. A later live
    // call must not take an earlier /? slot just because its args were smaller.
    const order = parent.nextOrder++;
    const oldest = parent.calls.size >= 256 ? [...parent.calls].find(([, view]) => !view.isPartial) : undefined;
    if (parent.calls.size >= 256 && !oldest) return;
    const bytes = sizeOf(event.args);
    if (bytes > this.#maxBytes || !this.#makeRoom(Math.max(0, bytes - (oldest?.[1].bytes ?? 0)), oldest?.[1])) return;
    if (oldest) {
      parent.calls.delete(oldest[0]);
      this.#bytes -= oldest[1].bytes;
    }
    parent.calls.set(event.toolCallId, { name: event.toolName, order, args: event.args, isError: false, isPartial: true, bytes });
    this.#bytes += bytes;
  }

  finish(event: NestedEvent): void {
    const view = event.parentToolCallId && this.#parents.get(event.parentToolCallId)?.calls.get(event.toolCallId);
    if (!view) return;
    const argsBytes = sizeOf(view.args), resultBytes = sizeOf(event.result);
    this.#bytes -= view.bytes;
    view.result = this.#makeRoom(argsBytes + resultBytes, view) ? event.result : undefined;
    view.bytes = argsBytes + (view.result === undefined ? 0 : resultBytes);
    this.#bytes += view.bytes;
    view.isError = event.isError === true;
    view.isPartial = false;
  }

  recordMessage(message: unknown): void {
    const value = asRecord(message);
    if (value.role !== "toolResult" || value.toolName !== "codemode" || typeof value.toolCallId !== "string") return;
    const parent = this.#parents.get(value.toolCallId);
    if (!parent) return;
    // A replacement supersedes the old ledger even if admission fails: old
    // arguments may no longer describe this result. An unchanged repeat fits
    // its released reservation without eviction.
    this.#bytes -= parent.history?.bytes ?? 0;
    parent.history = undefined;
    // Pi's live row gets execution-end data before the saved argument ledger.
    // The bridge is an additional strong owner, so budget and evict it too.
    const history = value.nestedCalls, bytes = sizeOf(history);
    if (history === undefined || !this.#makeRoom(bytes)) return;
    parent.history = { value: history, bytes };
    this.#bytes += bytes;
  }

  history(parent: string): unknown { return this.#parents.get(parent)?.history?.value; }
  get(parent: string, id: string): NestedView | undefined { return this.#parents.get(parent)?.calls.get(id); }
  entries(parent: string): [string, NestedView][] { return [...(this.#parents.get(parent)?.calls.entries() ?? [])]; }
  clear(): void { this.#parents.clear(); this.#bytes = 0; }
}

export type NestedRendererLookup = (name: string, result: unknown) => Renderers | undefined;

// Ordinary extensions may also name tools models.*. Only native helper IDs
// identify model calls that do not emit nested tool lifecycle starts.
function isModelCall(call: Readonly<Record<string, unknown>>, parent: string): boolean {
  if (!parent || typeof call.id !== "string" || typeof call.name !== "string" || !call.name.startsWith("models.")) return false;
  const prefix = `${parent}/${call.name}/`;
  return call.id.startsWith(prefix) && /^[1-9]\d*$/.test(call.id.slice(prefix.length));
}

function resultSource(store: CodemodeViewStore, parent: string, id: string): NonNullable<ViewContext["resultSource"]> {
  return () => {
    const view = store.get(parent, id);
    if (view?.result === undefined) return;
    const result = asRecord(view.result);
    return { args: view.args, result: { content: result.content, details: result.details } };
  };
}

interface NestedSlot {
  state: object;
  call?: Component;
  result?: Component;
  expanded?: boolean;
}
interface ExpansionState {
  expanded: boolean;
  script?: boolean;
  output?: boolean;
  allCalls?: boolean;
  slots: Map<string, NestedSlot>;
  storedDiffOverrides?: Set<number>;
}

/** Own only codemode clicks; output selection, links and wheel input stay native. */
function clickRegion(component: Component, context: ViewContext, toggle?: () => void): Component {
  const invalidate = context.invalidate;
  return new MouseRegion(component, event => {
    if (event.type !== "click" || event.button !== "left") return;
    if (toggle && !event.shift && !event.alt && !event.ctrl) {
      toggle();
      invalidate?.();
    }
    // Never fall through to the host region that toggles the entire tool row.
    return { handled: true };
  });
}

const CALL_PREVIEW_COUNT = 8; // Keep Pi’s compact call-list limit, with an explicit control for earlier actions.
const SCRIPT_PREVIEW_ROWS = 12; // Follow the latest generated visual rows without filling the transcript with the whole script.

/** Frame streaming or explicitly opened source without copying the rail or a hidden preview prefix. */
function scriptBody(component: Component, glyph: string, preview: boolean): Component {
  let cache: { width: number; source: readonly string[]; rows: string[] } | undefined;
  return {
    render(width) {
      // Leave room for a wide glyph when the available width is very narrow.
      const shift = Math.min(2, Math.max(0, Math.floor(width) - 2));
      const inner = Math.max(1, Math.floor(width) - shift), all = component.render(inner);
      if (cache?.width === width && cache.source === all) return cache.rows;
      const startRow = preview ? Math.max(0, all.length - SCRIPT_PREVIEW_ROWS) : 0;
      const body = startRow ? all.slice(startRow) : all;
      let product = copySourceFor(all);
      if (startRow) {
        const fragment = sliceCopySource(product, startRow, all.length);
        product = fragment && deferCopyProduct(inner, () => {
          const copy = resolveCopyProduct(fragment);
          if (!copy || copy.children || !copy.rows[0]) return undefined;
          return { width: inner, rows: [{ ...copy.rows[0], breakBefore: "gap" }, ...copy.rows.slice(1)] };
        });
      }
      const prefix = shift ? `${glyph}${shift === 2 ? " " : ""}` : "";
      const rows = body.map(line => `${prefix}${line}`);
      if (product) registerProduct(rows, {
        width, rows: [], children: body.map((_, rowIndex) => ({ product, rowIndex, colShift: shift })),
      });
      cache = { width, source: all, rows };
      return rows;
    },
    invalidate() { cache = undefined; component.invalidate(); },
  };
}

/** Native progress can replace a row many times between frames. Only build the partial tree that will be painted.
 * Timers and terminal rows still settle at update time; execution events and their snapshots are never coalesced. */
function livePreviews(makeText: TextFactory, build: (
  result: unknown, options: ViewOptions, theme: Palette, context: ViewContext, timerText?: string,
) => Component): Renderers["renderResult"] {
  return (result, options, theme, context) => {
    const timer = toolTimerText(context, options.isPartial === true);
    if (!options.isPartial || context.isError) return build(result, options, theme, context, timer);
    // Pi passes the previous component in the context. Do not retain a chain of superseded snapshots.
    const current = { ...context, lastComponent: undefined };
    let prepare: (() => Component) | undefined = () => build(result, options, theme, current, timer);
    let body: Component | undefined;
    return {
      render(width) {
        if (prepare) {
          try { body = prepare(); }
          catch (error) { body = makeText("Live preview unavailable: " + safeText(error instanceof Error ? error.message : String(error))); }
          prepare = undefined;
        }
        return body?.render(width) ?? [];
      },
      invalidate() { body?.invalidate(); },
      handleMouse(event) { return body?.handleMouse?.(event); },
    };
  };
}

/** Preview source during generation, then show actions; completed source and output expand independently. */
export function makeCodemodeRenderers(input: {
  makeText: TextFactory;
  highlight?: Highlight;
  makeDiff?: DiffFactory;
  colorLevel?: ColorLevel;
  store: CodemodeViewStore;
  shell: Renderers;
  expandHint(): string;
  resolve: NestedRendererLookup;
}): Renderers {
  const states = new WeakMap<object, ExpansionState>();
  const expansion = (context: ViewContext, expanded = context.expanded === true): ExpansionState => {
    const owner = context.state && typeof context.state === "object" ? context.state : context;
    let view = states.get(owner);
    if (!view) {
      view = { expanded, slots: new Map() };
      states.set(owner, view);
    } else if (view.expanded !== expanded) {
      // The host/global shortcut is authoritative; clicks never change its flag.
      view.expanded = expanded;
      view.script = view.output = view.allCalls = undefined;
      view.storedDiffOverrides = undefined;
      for (const slot of view.slots.values()) slot.expanded = undefined;
    }
    return view;
  };
  const colorLevel = input.colorLevel ?? detectColorLevel();
  const labelColor = foregroundAnsi(CODEMODE_ORANGE, colorLevel);
  const label = (text: string) => labelColor ? `${labelColor}${text}${FG_DEFAULT}` : text;
  const scriptGlyph = colorLevel.kind === "none" ? "|" : label("│");
  const makeDiff: DiffFactory = input.makeDiff ?? (({ rows, filePath, options }) => createDiffComponent({
    rows, filePath, colorLevel, expanded: options.expanded === true, paint: input.highlight,
  }, { wrap: wrapTextWithAnsi, visibleWidth }));
  return {
    renderCall(args, theme, context) {
      const timer = timerState(context);
      if (timer && context.executionStarted && timer.startedAt === undefined) timer.startedAt = Date.now();
      const title = label(theme.bold("codemode")), view = expansion(context);
      const pending = !context.hasResult && !context.isError;
      const generating = pending && context.argsComplete === false && !context.executionStarted && context.isPartial !== false;
      const receiving = generating && !context.argsReceived;
      const code = asRecord(args).code;
      const expanded = view.script ?? view.expanded;
      // Automatic streaming visibility ends with generation, without resetting explicit expansion choices.
      const script = typeof code === "string" && (generating || expanded) && code ? safeText(code) : "";
      const invalid = typeof code !== "string" && !generating && !context.isError;
      let component: Component = input.makeText(invalid ? `${title} ${theme.fg("error", "[invalid arg]")}` : title);
      if (script) {
        let styled = script;
        if (generating) {
          if (colorLevel.kind !== "none") styled = theme.fg("muted", script);
        } else styled = input.highlight?.(script, "javascript") ?? script;
        component = stackComponents([
          component, scriptBody(input.makeText(styled), scriptGlyph, generating && !expanded),
        ]);
      }
      let phase: string | undefined;
      if (receiving) phase = "Receiving script from model (not running)";
      else if (generating) phase = "Script received; waiting for model response to finish (not running)";
      else if (pending && context.isPartial) {
        if (context.executionStarted) phase = "Running script";
        else if (context.argsComplete) phase = "Waiting to run script";
      }
      if (phase) component = stackComponents([component, input.makeText(theme.fg("dim", `• ${phase}`))]);
      return clickRegion(component, context, () => { view.script = !expanded; });
    },
    renderResult: livePreviews(input.makeText, (result, options, theme, context, timerText) => {
      const value = asRecord(result);
      // Pi gives pending rows a synthetic error result when the model stream fails.
      // A replayed toolResult has a toolCallId but no live execution-start signal.
      if (context.isError && context.executionStarted === false && context.durationMs === undefined
          && value.toolCallId === undefined && value.details === undefined) {
        const error = Array.isArray(value.content) ? value.content.map(asRecord).find(block => block.type === "text")?.text : undefined;
        const heading = theme.fg("error", "• Model response interrupted; script not run");
        return input.makeText(typeof error === "string" && error ? `${heading}\n${safeText(error)}` : heading);
      }
      const view = expansion(context, options.expanded === true), details = asRecord(value.details);
      const recorded = Array.isArray(details.calls) ? details.calls.map(asRecord) : [];
      const parent = context.toolCallId ?? "", previewId = `${parent}/?`;
      const history = asRecord(value.nestedCalls ?? input.store.history(parent));
      const historicalArgs = new Map((Array.isArray(history.calls) ? history.calls.map(asRecord) : []).map((call) => [call.id, call]));
      const live = input.store.entries(parent);
      const liveCalls = new Map(live.map(([id, view]) =>
        [id, { id, name: view.name, status: view.isPartial ? "running" : view.isError ? "error" : "ok" }] as const));
      const byOrder = new Map(live.map(([id, view]) => [view.order, liveCalls.get(id)!]));
      const exactIds = new Set(recorded.map(call => call.id).filter(id => id !== previewId));
      const calls: Readonly<Record<string, unknown>>[] = [], used = new Set<string>();
      let order = 0;
      for (const call of recorded) {
        const id = String(call.id), preview = id === previewId;
        if (!preview && used.has(id)) continue;
        const position = isModelCall(call, parent) ? undefined : typeof call.order === "number" ? call.order : order++;
        const candidate = preview && position !== undefined ? byOrder.get(position) : undefined;
        // Exact identity wins; positional inference needs matching names and
        // cannot borrow an execution reserved by a later exact record.
        const current = liveCalls.get(id)
          ?? (candidate && candidate.name === call.name && !exactIds.has(candidate.id) ? candidate : undefined);
        if (current && !used.has(current.id)) {
          calls.push(current.name === call.name
            ? { ...call, ...current, status: call.status === "unfinished" && current.status === "running" ? "unfinished" : current.status }
            : current);
          used.add(current.id);
        } else {
          calls.push(call);
          if (!preview) used.add(id);
        }
      }
      for (const [id, call] of liveCalls) if (!used.has(id)) calls.push(call);
      const actions = readCodemodeActions(details);
      const steps = commandSteps(calls, actions.calls);
      const stored = options.isPartial ? [] : readStoredChanges(details.metisStoredChanges);
      const retainedSlots = new Set(steps.map(step => step.call.id));
      for (const id of view.slots.keys()) if (!retainedSlots.has(id)) view.slots.delete(id);
      const allCalls = view.allCalls ?? view.expanded;
      // Keep explicitly opened older actions visible while new calls stream in.
      const shown = allCalls ? steps : steps.filter((step, index) => index >= steps.length - CALL_PREVIEW_COUNT
        || typeof step.call.id === "string" && view.slots.get(step.call.id)?.expanded === true);
      const parts: Component[] = [];
      if (shown.length < steps.length || allCalls && steps.length > CALL_PREVIEW_COUNT) {
        const notice = allCalls ? "Show fewer calls" : `… ${steps.length - shown.length} earlier calls (${input.expandHint()})`;
        parts.push(clickRegion(input.makeText(theme.fg("dim", notice)), context, () => { view.allCalls = !allCalls; }));
      }
      if (actions.omitted) parts.push(input.makeText(theme.fg("dim", `… ${actions.omitted} earlier helper actions not retained`)));
      const totals = asRecord(details.callSummary);
      if (typeof totals.omitted === "number" && totals.omitted > 0)
        parts.push(input.makeText(theme.fg("dim", `… ${totals.omitted} earlier call previews not retained ` +
          `(${totals.total} total, ${totals.error} failed)`)));
      if (typeof totals.unfinished === "number" && totals.unfinished > 0)
        parts.push(input.makeText(theme.fg("error", `${totals.unfinished} unfinished calls; external results unknown`)));
      if (!steps.length && !stored.length) {
        const title = context.isError ? "Script failed" : options.isPartial ? "Running script" : "Ran script";
        parts.push(input.makeText(`${theme.fg("dim", "•")} ${theme.fg("toolTitle", theme.bold(title))}`));
      }
      let missingResults = false;
      for (const step of shown) {
        if (step.kind === "helper") {
          const action = step.call;
          const expanded = view.slots.get(action.id)?.expanded ?? view.expanded;
          parts.push(clickRegion(helperSummary(action, theme, expanded), context, () => {
            const slot = view.slots.get(action.id) ?? { state: {} };
            slot.expanded = !expanded;
            view.slots.set(action.id, slot);
          }));
          continue;
        }
        const call = step.call;
        if (typeof call.id !== "string" || typeof call.name !== "string") continue;
        // Preview /? ids are not identities and must never share click state.
        const preview = call.id.endsWith("/?");
        let slot = preview ? undefined : view.slots.get(call.id);
        if (!slot) {
          slot = { state: {} };
          if (!preview) view.slots.set(call.id, slot);
        }
        const expanded = slot.expanded ?? view.expanded;
        const nestedOptions = { ...options, expanded };
        const captured = input.store.get(parent, call.id), modelCall = isModelCall(call, parent);
        const missingResult = call.status !== "running" && !modelCall && captured?.result === undefined;
        if (missingResult) missingResults = true;
        const saved = historicalArgs.get(call.id);
        let args = captured?.args;
        if (args === undefined && saved?.name === call.name) args = saved.arguments;
        if (args === undefined && typeof call.args === "string") {
          try {
            args = JSON.parse(call.args);
          } catch {
            /* Display summary, never guess truncated args. */
          }
        }
        const rawResult = asRecord(captured?.result);
        // Native callbacks receive content/details only; final event isError is authoritative.
        const viewResult =
          captured?.result === undefined ? undefined : { content: rawResult.content, details: rawResult.details };
        const renderers = call.name !== "codemode" && !preview ? input.resolve(call.name, viewResult) : undefined;
        const partial = captured?.isPartial ?? call.status === "running";
        const isError = captured?.isError ?? ["error", "cancelled", "unfinished"].includes(String(call.status));
        let callComponent: Component, resultComponent: Component | undefined;
        if (!renderers || args === undefined) {
          if (isOwnedShellCall(renderers?.renderCall, input.shell.renderCall)) {
            // The builtin owner/status is known, but a truncated command isn't.
            const isBackground = asRecord(asRecord(viewResult).details).running === true;
            const { bullet, title } = shellTitle({ isPartial: partial, isError, isBackground }, theme);
            callComponent = input.makeText(`${bullet} ${theme.fg("toolTitle", title)} ${theme.fg("dim", "[command unavailable]")}`);
            if (expanded && call.error)
              resultComponent = toolResultBody(theme.fg("error", safeText(String(call.error))), theme);
          } else callComponent = summary(call, theme, expanded);
        } else {
          const nestedContext: ViewContext = {
            ...context,
            args,
            toolCallId: call.id,
            state: slot.state,
            expanded,
            executionStarted: true,
            durationMs: typeof call.durationMs === "number" ? call.durationMs : undefined,
            argsComplete: true,
            isPartial: partial,
            isError,
            hasResult: !partial,
            lastComponent: slot.call,
          };
          try {
            slot.call = renderers.renderCall(args, theme, nestedContext);
            if (viewResult !== undefined) {
              slot.result = renderers.renderResult(viewResult, { ...nestedOptions, isPartial: partial }, theme, {
                ...nestedContext,
                lastComponent: slot.result,
                resultSource: resultSource(input.store, parent, call.id),
              });
            } else if (call.error) {
              slot.result = input.shell.renderResult(
                { content: [{ type: "text", text: String(call.error) }] },
                nestedOptions,
                theme,
                { ...nestedContext, lastComponent: undefined },
              );
            } else slot.result = undefined;
            callComponent = slot.call;
            resultComponent = slot.result;
          } catch {
            callComponent = summary(call, theme, expanded);
          }
        }
        const toggle = preview ? undefined : () => { slot.expanded = !expanded; };
        parts.push(clickRegion(callComponent, context, toggle));
        if (resultComponent) parts.push(clickRegion(resultComponent, context, toggle));
        if (expanded && !partial && !modelCall) {
          const unavailable = [
            args === undefined ? "Full arguments unavailable; expand codemode to inspect the script." : "",
            missingResult ? "Nested output was not retained; no saved diff/output to expand." : "",
          ].filter(Boolean).join("\n");
          if (unavailable) parts.push(clickRegion(toolResultBody(theme.fg("dim", unavailable), theme), context, toggle));
        }
      }
      if (missingResults)
        parts.push(input.makeText(theme.fg("dim", "Nested results unavailable (history or display cache limit)")));
      for (const [index, { path, rows }] of stored.entries()) {
        const overridden = view.storedDiffOverrides?.has(index) === true;
        const expanded = overridden ? !view.expanded : view.expanded;
        const title = theme.fg("toolTitle", theme.bold("Stored changes to be applied"));
        const stats = rows && diffStatsFromRows(rows);
        const counts = stats ? ` (${theme.fg("toolDiffAdded", `+${stats.added}`)} ${theme.fg("toolDiffRemoved", `-${stats.removed}`)})` : "";
        const heading = createHangingText(`${theme.fg("dim", "•")} ${title} ${theme.fg("toolTitle", path)}${counts}`);
        const body = rows
          ? makeDiff({ rows, filePath: path, theme, context, options: { expanded } })
          : input.makeText(theme.fg("dim", "Diff unavailable within preview limits."));
        parts.push(clickRegion(stackComponents([heading, body]), context, rows ? () => {
          const overrides = view.storedDiffOverrides ??= new Set();
          if (overridden) overrides.delete(index);
          else overrides.add(index);
        } : undefined));
      }
      // Script output may be a computed summary, not a duplicate of tool output.
      // Retain it and its archive path, but build the full body only when opened.
      let toggleOutput: (() => void) | undefined;
      if (!options.isPartial && Array.isArray(value.content)) {
        const content = value.content.filter((block, index) => index !== 0 || asRecord(block).type !== "text"
          || !/^Script (completed|failed)\nWall time [\d.]+ seconds\nOutput:\n$/.test(String(asRecord(block).text)));
        const hasText = content.some((block) => asRecord(block).type === "text" && asRecord(block).text);
        const expanded = view.output ?? view.expanded;
        if (hasText || typeof details.fullOutputPath === "string") toggleOutput = () => { view.output = !expanded; };
        if (toggleOutput && expanded) {
          const outputParts: Component[] = [input.makeText(theme.fg("dim", "Script output"))];
          if (hasText) outputParts.push(input.shell.renderResult({ ...value, content }, { ...options, expanded: true }, theme, {
            ...context,
            expanded: true,
            args: {},
            lastComponent: undefined,
          }));
          if (typeof details.fullOutputPath === "string")
            outputParts.push(input.makeText(theme.fg("dim", `Full output: ${safeText(details.fullOutputPath)}`)));
          parts.push(clickRegion(stackComponents(outputParts), context, toggleOutput));
        }
      }
      if (timerText || toggleOutput || context.isError) {
        const footer = label(timerText ?? "Took —");
        parts.push(clickRegion(input.makeText(context.isError ? `${footer} ${theme.fg("error", "[error]")}` : footer), context, toggleOutput));
      }
      return clickRegion(stackComponents(parts), context);
    }),
  };
}

type CommandStep = { kind: "tool"; call: Readonly<Record<string, unknown>> } | { kind: "helper"; call: CodemodeAction };

function commandSteps(calls: Readonly<Record<string, unknown>>[], helpers: CodemodeAction[]): CommandStep[] {
  const steps: CommandStep[] = [];
  let helper = 0;
  for (let index = 0; index <= calls.length; index++) {
    const position = typeof calls[index]?.sequence === "number" ? Number(calls[index]?.sequence) : index;
    while (helper < helpers.length && helpers[helper]!.beforeCall <= position)
      steps.push({ kind: "helper", call: helpers[helper++]! });
    if (index < calls.length) steps.push({ kind: "tool", call: calls[index]! });
  }
  for (; helper < helpers.length; helper++) steps.push({ kind: "helper", call: helpers[helper]! });
  return steps;
}

function summaryWithDetails(title: string, details: string[], theme: Palette): Component {
  const heading = createHangingText(title);
  return details.length ? stackComponents([heading, toolResultBody(details.join("\n"), theme)]) : heading;
}

function helperSummary(action: CodemodeAction, theme: Palette, expanded: boolean): Component {
  const failed = action.status === "error" || action.status === "cancelled";
  const icon = failed ? theme.fg("error", "✗") : theme.fg("dim", action.status === "running" ? "…" : "•");
  const target = safeText(action.arguments.join(" "));
  const previewLimit = 80; // Match the native compact argument preview; details stay independently expandable.
  const preview = !expanded && target.length > previewLimit ? `${target.slice(0, previewLimit - 1)}…` : target;
  const title = theme.fg("toolTitle", theme.bold(CODEMODE_HELPERS[action.name]));
  const discovery = action.discovery;
  const count = discovery ? theme.fg("dim", ` · ${discovery.count} ${discovery.count === 1 ? "tool" : "tools"}`) : "";
  const details = expanded ? [theme.fg("dim", `Status: ${action.status}`)] : [];
  if (expanded && discovery?.names.length) {
    let names = safeText(discovery.names.join(", "));
    const omitted = discovery.count - discovery.names.length;
    if (omitted) names += `, … ${omitted} more`;
    details.push(theme.fg("dim", `Tools: ${names}`));
  }
  if (expanded && action.error) details.push(theme.fg("error", safeText(action.error)));
  return summaryWithDetails(`${icon} ${title}${preview ? ` ${preview}` : ""}${count}`, details, theme);
}

function summary(call: Readonly<Record<string, unknown>>, theme: Palette, expanded: boolean): Component {
  const failed = ["error", "cancelled", "unfinished"].includes(String(call.status));
  const icon = call.status === "running" ? "…" : call.status === "unfinished" ? "?" : failed ? "✗" : "✓";
  const rawArgs = typeof call.args === "string" ? safeText(call.args) : "";
  const args = !expanded && rawArgs.length > 80 ? `${rawArgs.slice(0, 77)}…` : rawArgs;
  const cost = typeof call.cost === "number" && call.cost > 0 ? ` $${call.cost.toPrecision(2)}` : "";
  const duration = typeof call.durationMs === "number" ? ` ${(call.durationMs / 1000).toFixed(2)}s` : "";
  const details = expanded && call.error ? [theme.fg("error", safeText(String(call.error)))] : [];
  const title = (
    `${theme.fg(failed ? "error" : call.status === "running" ? "dim" : "success", icon)}` +
    " " +
    `${theme.fg("toolTitle", safeText(String(call.name)))}` +
    `${args ? ` ${args}` : ""}` +
    `${duration}` +
    `${cost}` +
    `${call.status === "unfinished" ? " (external result unknown)" : ""}`
  );
  return summaryWithDetails(title, details, theme);
}
