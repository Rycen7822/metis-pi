import type { Theme } from "@earendil-works/pi-coding-agent";
import { getSelectListTheme } from "@earendil-works/pi-coding-agent";
import {
  CURSOR_MARKER, Editor, ScrollView, Text, getCapabilities, matchesKey, truncateToWidth, visibleWidth,
  type Component, type Focusable, type TUI, type TuiMouseEvent,
} from "@earendil-works/pi-tui";
import {
  formatElapsedSeconds, formatGoalContract, type Goal, type GoalControlAction, type GoalStatus,
} from "./state.ts";
import type { JudgeTurnRecord } from "./judge.ts";
import { safeText } from "../presentation/terminal-text.ts";
import {
  backgroundAnsi, CODEMODE_ORANGE, DARK_SURFACE_BG, FG_DEFAULT, foregroundAnsi, resolveColorContext,
} from "../presentation/palette.ts";
import { paintSurfaceBackground } from "../presentation/sgr.ts";

// Native Editor wrapping needs room for a wide grapheme plus its two padding cells.
const EDITOR_MIN_WIDTH = 4;
export const MAX_JUDGE_VIEWER_LINES = 500;

type Action = "edit" | "cancel" | "save" | "close" | GoalControlAction;
interface GoalPopupOptions {
  save: (objective: string, original: string) => void;
  control: (action: GoalControlAction) => void;
  done: () => void;
  signal: AbortSignal;
}
const STATUS: Record<GoalStatus, string> = {
  active: "Pursuing", paused: "Paused", blocked: "Blocked", complete: "Completed",
  usageLimited: "Usage limited", budgetLimited: "Budget limited",
};

/** UI controls are narrower than slash commands: clearing requires an explicit pause or completion. */
export function goalPopupControls(status: GoalStatus): GoalControlAction[] {
  if (status === "active") return ["pause"];
  if (status === "paused") return ["resume", "clear"];
  if (status === "complete") return ["clear"];
  return ["pause", "resume"];
}

function createSurfaceChrome(): { readonly rail: string; readonly background: string } {
  const colorLevel = resolveColorContext({ terminalTrueColor: getCapabilities().trueColor });
  const orange = foregroundAnsi(CODEMODE_ORANGE, colorLevel);
  return {
    rail: orange ? `${orange}▏${FG_DEFAULT}` : "▏",
    background: backgroundAnsi(DARK_SURFACE_BG, colorLevel),
  };
}

function paintOverlayRows(
  lines: readonly string[],
  height: number,
  width: number,
  chrome: { readonly rail: string; readonly background: string },
): string[] {
  const framed = width >= 5;
  const contentWidth = framed ? width - 4 : width;
  const headerWidth = framed ? width - 3 : width;
  return lines.slice(0, height).map((line, index) => {
    const text = truncateToWidth(line, index === 0 ? headerWidth : contentWidth, "");
    const framedRow = framed ? `${chrome.rail} ${text}${" ".repeat(headerWidth - visibleWidth(text))} ` : text;
    return paintSurfaceBackground(framedRow + " ".repeat(Math.max(0, width - visibleWidth(framedRow))), chrome.background);
  });
}

function buildGoalBodyText(goal: Goal): string {
  const parts: string[] = [safeText(goal.objective)];
  const contract = formatGoalContract(goal.contract);
  if (contract) parts.push("", "Contract:", safeText(contract));
  if (goal.gates?.length) {
    parts.push("", "Quality Gates:");
    goal.gates.forEach((gate, i) => parts.push(`${i + 1}. [${gate.mode}] ${safeText(gate.command)}`));
  }
  if (goal.lastJudgeVerdict) {
    const next = goal.lastJudgeNextStep ? ` → ${safeText(goal.lastJudgeNextStep)}` : "";
    parts.push("", `Last Judge: [${goal.lastJudgeVerdict}] ${safeText(goal.lastJudgeReason ?? "")}${next}`);
  }
  if (goal.waitBarrier) {
    const remainingSec = Math.max(0, Math.ceil((goal.waitBarrier.untilMs - Date.now()) / 1000));
    parts.push("", `Waiting (${goal.waitBarrier.kind}, ~${remainingSec}s left): ${safeText(goal.waitBarrier.reason)}`);
  }
  return parts.join("\n");
}

abstract class ScrollableGoalOverlay implements Component, Focusable {
  protected readonly tui: TUI;
  protected readonly theme: Theme;
  protected readonly reader: ScrollView;
  protected readonly chrome: { readonly rail: string; readonly background: string };
  protected disposed = false;
  protected hasFocus = false;
  protected bodyTop = 0;
  protected bodyHeight = 0;
  protected pageSize = 1;
  protected contentLeft = 0;
  protected contentWidth = 1;
  protected readonly requestRender: () => void;
  protected readonly onAbort: () => void;
  private readonly doneCb: () => void;
  private readonly abortSignal: AbortSignal;

  protected constructor(tui: TUI, theme: Theme, reader: ScrollView, done: () => void, signal: AbortSignal) {
    this.tui = tui;
    this.theme = theme;
    this.reader = reader;
    this.chrome = createSurfaceChrome();
    this.doneCb = done;
    this.abortSignal = signal;
    this.requestRender = () => this.tui.requestRender();
    this.onAbort = () => this.close();
  }

  protected bindAbort(): void {
    this.abortSignal.addEventListener("abort", this.onAbort, { once: true });
    if (this.abortSignal.aborted) this.close();
  }

  protected handleScrollKey(data: string): boolean {
    if (matchesKey(data, "home")) { this.reader.scrollToStart(); return true; }
    if (matchesKey(data, "end")) { this.reader.scrollToEnd(); return true; }
    if (matchesKey(data, "up")) { this.reader.scrollBy(-1); return true; }
    if (matchesKey(data, "down")) { this.reader.scrollBy(1); return true; }
    if (matchesKey(data, "pageUp")) { this.reader.scrollBy(-this.pageSize); return true; }
    if (matchesKey(data, "pageDown")) { this.reader.scrollBy(this.pageSize); return true; }
    return false;
  }

  protected buildHeaderRow(titleText: string, width: number): {
    row: string;
    closeTarget: { x: number; y: number; width: number };
  } {
    const framed = width >= 5;
    this.contentLeft = framed ? 2 : 0;
    this.contentWidth = framed ? width - 4 : width;
    const headerWidth = framed ? width - 3 : width;
    const close = truncateToWidth("[X]", headerWidth, "");
    const title = truncateToWidth(titleText, Math.max(0, headerWidth - visibleWidth(close) - 1), "");
    const x = headerWidth - visibleWidth(close);
    return {
      row: this.theme.fg("accent", title) + " ".repeat(Math.max(0, x - visibleWidth(title))) + this.theme.fg("accent", close),
      closeTarget: { x: x + this.contentLeft, y: 0, width: visibleWidth(close) },
    };
  }

  get focused(): boolean { return this.hasFocus; }
  set focused(value: boolean) { this.hasFocus = value; }

  protected finishScrollFrame(lines: string[], width: number, body: readonly string[], offset: number, footer: string): string[] {
    const height = Math.max(1, Math.floor(this.tui.terminal.rows * 0.7));
    const visible = body.slice(offset, offset + this.pageSize);
    this.bodyHeight = visible.length;
    while (visible.length < this.pageSize) visible.push("");
    lines.push(...visible, footer);
    return paintOverlayRows(lines, height, width, this.chrome);
  }

  abstract render(width: number): string[];
  invalidate(): void { this.reader.invalidate(); }
  protected close(): void { if (!this.disposed) { this.dispose(); this.doneCb(); } }
  protected onDispose(): void {}
  dispose(): void {
    if (this.disposed) return;
    this.disposed = true;
    this.bodyHeight = 0;
    this.onDispose();
    this.abortSignal.removeEventListener("abort", this.onAbort);
  }
}

export class GoalPopup extends ScrollableGoalOverlay {
  private goal: Goal;
  private options: GoalPopupOptions;
  private editor: Editor;
  private text: Text;
  private original?: string;
  private error?: string;
  private editorClip = 0;
  private editorHeight = 0;
  private targets: Array<{ action: Action; x: number; y: number; width: number }> = [];

  constructor(tui: TUI, theme: Theme, goal: Goal, options: GoalPopupOptions) {
    const text = new Text(buildGoalBodyText(goal), 0, 0);
    super(tui, theme, new ScrollView(text, { scrollbar: "hidden" }), options.done, options.signal);
    this.goal = goal; this.options = options; this.text = text;
    this.editor = new Editor(tui, {
      borderColor: t => theme.fg("border", t), selectList: getSelectListTheme(),
    }, { paddingX: 1 });
    this.editor.disableSubmit = true;
    this.bindAbort();
  }

  private get editing() { return this.original !== undefined; }
  private get actions(): Action[] {
    return this.editing ? ["edit", "cancel", "save"] : ["edit", ...goalPopupControls(this.goal.status)];
  }

  override get focused() { return this.hasFocus; }
  override set focused(value: boolean) {
    this.hasFocus = value;
    this.editor.focused = value && this.editing;
  }

  update(goal: Goal | null): void {
    if (this.disposed) return;
    if (!goal || goal.id !== this.goal.id) { this.close(); return; }
    this.goal = goal;
    this.text.setText(buildGoalBodyText(goal));
    this.requestRender();
  }

  private activate(action: Action): void {
    if (this.disposed) return;
    if (action === "close") { this.close(); return; }
    if (!this.actions.includes(action)) return;
    if (action === "pause" || action === "resume" || action === "clear") {
      try { this.error = undefined; this.options.control(action); }
      catch (error) { this.error = error instanceof Error ? error.message : String(error); }
      if (!this.disposed) this.requestRender();
      return;
    }
    if (action === "edit") {
      if (!this.editing) {
        this.original = this.goal.objective;
        this.editor.setText(safeText(this.original));
        this.error = undefined;
      }
    } else {
      if (action === "save") {
        try { this.options.save(this.editor.getExpandedText(), this.original!); }
        catch (error) {
          this.error = error instanceof Error ? error.message : String(error);
          this.requestRender();
          return;
        }
      }
      this.original = undefined;
      this.error = undefined;
    }
    this.tui.setFocus(this);
    this.requestRender();
  }

  handleInput(data: string): void {
    if (this.disposed) return;
    if (matchesKey(data, "escape")) this.activate(this.editing ? "cancel" : "close");
    else if (matchesKey(data, "ctrl+c")) this.close();
    else if (!this.editing && matchesKey(data, "ctrl+e")) this.activate("edit");
    else if (this.editing) {
      if (matchesKey(data, "ctrl+s")) this.activate("save");
      else if (matchesKey(data, "enter")) this.editor.insertTextAtCursor("\n");
      else this.editor.handleInput(data);
    } else this.handleScrollKey(data);
    this.requestRender();
  }

  handleMouse(event: TuiMouseEvent) {
    if (this.disposed) return;
    const target = this.targets.find(t => event.y === t.y && event.x >= t.x && event.x < t.x + t.width);
    if (target && event.button === "left") {
      if (event.type === "click") this.activate(target.action);
      if (event.type === "press" || event.type === "release" || event.type === "click") return { handled: true };
    }
    const y = event.y - this.bodyTop;
    if (y < 0 || y >= this.bodyHeight) return;
    if (this.editing) {
      const x = event.x - this.contentLeft;
      if (x < 0 || x >= this.contentWidth) return;
      return this.editor.handleMouse({ ...event, x, y: y + this.editorClip,
        width: Math.max(EDITOR_MIN_WIDTH, this.contentWidth), height: this.editorHeight });
    }
    if (event.type === "wheel") {
      this.reader.scrollBy(event.wheelDelta ?? 0);
      return { handled: true };
    }
  }

  render(width: number): string[] {
    this.targets = []; this.bodyHeight = 0;
    if (this.disposed || width <= 0) return [];
    const { row: headerRow, closeTarget } = this.buildHeaderRow("Goal", width);
    const subtitleParts = [
      STATUS[this.goal.status],
      `Elapsed: ${formatElapsedSeconds(this.goal.timeUsedSeconds)}`,
      ...(this.goal.rounds > 0 ? [`Round ${this.goal.rounds}`] : []),
      ...(this.goal.lastJudgeVerdict ? [`Judge: ${this.goal.lastJudgeVerdict}`] : []),
    ];
    const lines = [headerRow, truncateToWidth(subtitleParts.join(" · "), this.contentWidth, "…")];
    this.targets.push({ action: "close", ...closeTarget });
    let row = "";
    for (const action of this.actions) {
      const name = action === "edit" && this.editing ? "Editing" : action.charAt(0).toUpperCase() + action.slice(1);
      const label = `[${name}]`;
      if (row && visibleWidth(row) + label.length + 1 > this.contentWidth) { lines.push(row); row = ""; }
      const tx = visibleWidth(row) + (row ? 1 : 0);
      const text = truncateToWidth(label, Math.max(0, this.contentWidth - tx), "");
      this.targets.push({ action, x: tx + this.contentLeft, y: lines.length, width: visibleWidth(text) });
      row += (row ? " " : "") + this.theme.fg("accent", text);
    }
    lines.push(row, "");
    const height = Math.max(1, Math.floor(this.tui.terminal.rows * 0.7));
    this.bodyTop = lines.length;
    this.pageSize = Math.max(0, height - this.bodyTop - 1);
    const body = this.editing ? this.editor.render(Math.max(EDITOR_MIN_WIDTH, this.contentWidth)) : this.reader.render(this.contentWidth);
    if (!this.editing) this.reader.updateLayout(body.length, this.pageSize, this.requestRender);
    this.editorHeight = body.length;
    const cursor = this.editing ? body.findIndex(line => line.includes(CURSOR_MARKER)) : -1;
    this.editorClip = Math.max(0, cursor - this.pageSize + 1);
    const footer = this.theme.fg(this.error ? "error" : "dim", safeText(this.error ??
      (this.editing ? "Ctrl+S Save · Esc Cancel" : "Ctrl+E Edit · Esc Close")));
    const output = this.finishScrollFrame(lines, width, body, this.editing ? this.editorClip : this.reader.scrollTop, footer);
    this.targets = this.targets.filter(target => target.y < output.length);
    return output;
  }

  override invalidate(): void { super.invalidate(); this.editor.invalidate(); }
  protected override onDispose(): void { this.editor.focused = false; this.targets = []; }
}

export function formatJudgeViewerLines(
  turns: readonly JudgeTurnRecord[],
  selectedTurnId: string | undefined,
  archivePath: string | undefined,
  maxLines = MAX_JUDGE_VIEWER_LINES,
): string[] {
  const ordered = [...turns].reverse();
  if (selectedTurnId) {
    const idx = ordered.findIndex(turn => turn.id === selectedTurnId);
    if (idx > 0) {
      const [picked] = ordered.splice(idx, 1);
      ordered.unshift(picked!);
    }
  }
  const lines: string[] = [];
  if (archivePath) lines.push(`Archive: ${safeText(archivePath)}`, "");
  if (ordered.length === 0) {
    lines.push("No Judge evaluations recorded for this Goal yet.");
    return lines;
  }
  for (const turn of ordered) {
    const dur = turn.durationMs >= 1000 ? `${(turn.durationMs / 1000).toFixed(1)}s` : `${turn.durationMs}ms`;
    const triggers = turn.triggers?.length ? ` · triggers: ${turn.triggers.join(", ")}` : "";
    lines.push(
      `=== Round ${turn.round} · ${turn.mode} · verdict=${turn.verdict.verdict} (${dur}, ${turn.tokensUsed} tok, ${turn.modelId})${triggers} ===`,
      `Reason: ${safeText(turn.verdict.reason)}`,
    );
    if (turn.verdict.next_step) lines.push(`Next step: ${safeText(turn.verdict.next_step)}`);
    if (turn.verdict.wait_seconds !== undefined) lines.push(`Wait: ${turn.verdict.wait_seconds}s`);
    if (turn.toolTrace.length > 0) {
      lines.push(`Read-only tools (${turn.toolTrace.length}):`);
      for (const call of turn.toolTrace) {
        const flag = call.blocked ? ` [BLOCKED: ${call.error ?? "policy"}]` : call.error ? ` [ERROR: ${call.error}]` : "";
        lines.push(`  - ${safeText(call.toolName)}(${safeText(call.argsPreview)})${safeText(flag)}`);
      }
    } else {
      lines.push("Read-only tools: none (0 calls)");
    }
    const packetLines = safeText(turn.packet).split("\n").slice(0, 40);
    lines.push("Evidence packet:", ...packetLines.map(l => `  ${l}`), "");
    if (lines.length > maxLines) break;
  }
  if (lines.length <= maxLines) return lines;
  const capped = lines.slice(0, Math.max(1, maxLines - 1));
  capped.push(`… truncated at ${maxLines} lines${archivePath ? `; full archive: ${safeText(archivePath)}` : ""}`);
  return capped;
}

export interface GoalJudgeViewerOptions {
  readonly turns: readonly JudgeTurnRecord[];
  readonly selectedTurnId?: string;
  readonly archivePath?: string;
  readonly done: () => void;
  readonly signal: AbortSignal;
}

/** Read-only Judge detail overlay styled like SubagentViewer, hard-capped at 500 lines. */
export class GoalJudgeViewer extends ScrollableGoalOverlay {
  private readonly turnCount: number;
  private closeTarget?: { x: number; y: number; width: number };

  constructor(tui: TUI, theme: Theme, options: GoalJudgeViewerOptions) {
    const lines = formatJudgeViewerLines(options.turns, options.selectedTurnId, options.archivePath, MAX_JUDGE_VIEWER_LINES);
    super(tui, theme, new ScrollView(new Text(lines.join("\n"), 0, 0), { scrollbar: "hidden" }), options.done, options.signal);
    this.turnCount = options.turns.length;
    this.bindAbort();
  }

  handleInput(data: string): void {
    if (this.disposed) return;
    if (matchesKey(data, "escape") || matchesKey(data, "ctrl+c")) { this.close(); return; }
    this.handleScrollKey(data);
    this.requestRender();
  }

  handleMouse(event: TuiMouseEvent) {
    if (this.disposed) return;
    const close = this.closeTarget;
    if (close && event.button === "left" && event.y === close.y && event.x >= close.x && event.x < close.x + close.width) {
      if (event.type === "click") this.close();
      if (event.type === "press" || event.type === "release" || event.type === "click") return { handled: true };
    }
    const y = event.y - this.bodyTop;
    if (y >= 0 && y < this.bodyHeight && event.type === "wheel") {
      this.reader.scrollBy(event.wheelDelta ?? 0);
      return { handled: true };
    }
  }

  render(width: number): string[] {
    this.closeTarget = undefined; this.bodyHeight = 0;
    if (this.disposed || width <= 0) return [];
    const { row: headerRow, closeTarget } = this.buildHeaderRow("Goal Judge", width);
    this.closeTarget = closeTarget;
    const subtitle = `${this.turnCount} evaluation(s) · read-only · cap ${MAX_JUDGE_VIEWER_LINES} lines`;
    const lines = [headerRow, this.theme.fg("dim", truncateToWidth(subtitle, this.contentWidth, "…")), ""];
    const height = Math.max(1, Math.floor(this.tui.terminal.rows * 0.7));
    this.bodyTop = lines.length;
    this.pageSize = Math.max(0, height - this.bodyTop - 1);
    const body = this.reader.render(this.contentWidth);
    this.reader.updateLayout(body.length, this.pageSize, this.requestRender);
    return this.finishScrollFrame(lines, width, body, this.reader.scrollTop, this.theme.fg("dim", "Up/Down/PgUp/PgDn Scroll · Esc Close"));
  }

  protected override onDispose(): void { this.closeTarget = undefined; }
}

export class ClickableJudgeSummary implements Component {
  private readonly text: string;
  private readonly pad: number;
  private readonly onOpen: () => void;

  constructor(text: string, pad: number, onOpen: () => void) {
    this.text = text;
    this.pad = pad;
    this.onOpen = onOpen;
  }

  render(width: number): string[] {
    if (width <= 0) return [];
    const prefix = " ".repeat(Math.max(0, this.pad));
    return [prefix + truncateToWidth(this.text, Math.max(0, width - this.pad), "…")];
  }

  handleMouse(event: TuiMouseEvent) {
    if (event.button === "left" && event.type === "click") {
      this.onOpen();
      return { handled: true };
    }
    if (event.button === "left" && (event.type === "press" || event.type === "release")) {
      return { handled: true };
    }
  }

  invalidate(): void {}
}
