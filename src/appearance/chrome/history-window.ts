import {
  copySourceFor, sliceCopySource, publishRows, registerProduct, releaseCopyCache, type ChildPlacement,
} from "../../selection-copy/model.ts";
import { safeText } from "../../presentation/terminal-text.ts";

export const HISTORY_ROW_BUDGET = 5000;
const LAYOUT_NODE = Symbol.for("@earendil-works/pi-tui/layout-node");

interface Component {
  render(width: number): readonly string[];
  readonly viewportDependent?: boolean;
  invalidate?(): void;
  handleMouse?(event: Record<string, any>): unknown;
  children?: Component[];
  child?: Component;
  selfRenderContainer?: Component;
  hydratedComponent?: Component | undefined;
  ensureHydrated?(): Component | undefined;
  dehydrate?(): boolean;
  isStreaming?: boolean;
}
interface Scroll extends Component {
  primary: boolean;
  child: Component;
  scrollTop: number;
  viewportHeight: number;
  contentHeight: number;
  isFollowingEnd: boolean;
  scrollBy(lines: number): number;
  scrollTo(row: number, options?: { disableFollow?: boolean }): void;
  updateLayout(contentHeight: number, viewportHeight: number, requestRender?: () => void): void;
}
export interface HistoryWindowTui {
  hasActiveSelection?(): boolean;
  getSelectionBounds?(): unknown;
  clearTextSelection?(): void;
  addInputListener?(listener: (data: string) => void): () => void;
  requestRender?(): void;
}
export interface HistoryWindowHost {
  Container?: unknown;
  ScrollView?: unknown;
  VStack?: unknown;
  matchesKey?: (data: string, key: "enter") => boolean;
  UserMessageComponent?: unknown;
  SkillInvocationMessageComponent?: unknown;
  promptRow?: (summary: string, width: number) => string;
  promptTheme?: () => { fg(key: string, text: string): string; bg(key: string, text: string): string } | undefined;
}
type Edge = "start" | "end";
type Cursor = { component: Component; row: number };
type PageBoundary = Cursor & { direction: "backward" | "forward" };
type RowOrigin = Cursor & { height: number; index: number };
type CachedBlock = { rows?: readonly string[]; offset: number; height: number; unwatch: () => void };
type WindowPiece = { component: Component; rows: readonly string[]; index: number; offset: number; height: number; start: number; end: number };

function descendants(root: Component): Component[] {
  const result: Component[] = [];
  const seen = new Set<Component>();
  const visit = (node: Component) => {
    if (!node || seen.has(node)) return;
    seen.add(node); result.push(node);
    for (const child of node.children ?? []) visit(child);
    if (node.child) visit(node.child);
    if (node.selfRenderContainer) visit(node.selfRenderContainer);
    if (node.hydratedComponent) visit(node.hydratedComponent);
  };
  visit(root);
  return result;
}

function releaseBlock(root: Component): void {
  for (const node of descendants(root)) {
    // Leaf invalidate releases native Text/Markdown and our shell/diff caches.
    // Do not rebuild parent tool trees: their mouse geometry still describes
    // the currently committed frame, including a retained boundary fragment.
    if (!node.children?.length && !node.child && !node.selfRenderContainer) node.invalidate?.();
    releaseCopyCache(node);
  }
}

// Only undo our value. Foreign constraints may require retaining an inert wrapper.
function restoreMethod(target: object, key: PropertyKey, wrapper: unknown, descriptor?: PropertyDescriptor): void {
  const current = Object.getOwnPropertyDescriptor(target, key);
  if (!current || current.value !== wrapper) return;
  if (descriptor) Reflect.defineProperty(target, key, { ...current, value: descriptor.value });
  else if (current.configurable && current.writable && !current.enumerable) Reflect.deleteProperty(target, key);
}

function observe(component: object, methods: readonly string[], changed: () => void): () => void {
  const restores: (() => void)[] = [];
  for (const name of methods) {
    const original: unknown = Reflect.get(component, name);
    if (typeof original !== "function" || !Object.isExtensible(component)) continue;
    const descriptor = Object.getOwnPropertyDescriptor(component, name);
    if (descriptor && (!descriptor.configurable || !descriptor.writable)) continue;
    const wrapped = function (this: object, ...args: unknown[]) {
      try { return original.apply(this, args); } finally { changed(); }
    };
    Object.defineProperty(component, name, { value: wrapped, writable: true, configurable: true });
    restores.push(() => restoreMethod(component, name, wrapped, descriptor));
  }
  return () => { changed = () => {}; restores.forEach(restore => restore()); };
}

/** A bounded display window, not a second session store. Source components
 * remain owned by Pi; only derived rows and mirrors are evicted. */
export class HistoryWindow {
  readonly viewportDependent = true;
  #blocks = new Map<Component, CachedBlock>();
  #structureRestores: (() => void)[] = [];
  #structureChecks: (() => boolean)[] = [];
  #items: Component[] = [];
  #structureDirty = true;
  #dirty = true;
  #width = -1;
  #rows: string[] = [];
  #origins: (RowOrigin | undefined)[] = [];
  #prompts: { component: Component; index: number }[] = [];
  #promptRows: string[] = [""];
  #promptWidth = 1;
  #pinned: Component | undefined;
  #pressedPrompt: { component: Component; dragged: boolean; x: number; y: number } | undefined;
  #promptPreview: { component: Component; width: number; summary: string } | undefined;
  #boundary: PageBoundary | Edge | undefined;
  #scrollTarget: number | "end" | undefined;
  #older = false;
  #newer = false;
  #renderedBlocks = 0;
  #evictedBlocks = 0;
  readonly source: Component;
  readonly scroll: Scroll;
  readonly container: unknown;
  readonly holdSelection: () => boolean;
  readonly promptHost: HistoryWindowHost | undefined;
  readonly promptHeader: Component = {
    viewportDependent: true,
    render: width => {
      this.#promptWidth = width;
      this.#promptRows = [this.#pinned && this.#promptPreview ? this.#paintPrompt(this.#promptPreview.summary) : ""];
      return this.#promptRows;
    },
    invalidate: () => { this.#promptPreview = undefined; },
    handleMouse: event => this.#handlePromptMouse(event),
  };
  constructor(source: Component, scroll: Scroll, container: unknown, holdSelection: () => boolean = () => false, promptHost?: HistoryWindowHost) {
    this.source = source; this.scroll = scroll; this.container = container;
    this.holdSelection = holdSelection;
    this.promptHost = promptHost?.promptRow && typeof promptHost.UserMessageComponent === "function" ? promptHost : undefined;
    releaseBlock(source);
  }

  #refreshItems(): void {
    if (this.#structureChecks.some((unchanged) => !unchanged())) {
      this.#structureDirty = true;
      this.#dirty = true;
    }
    if (!this.#structureDirty) return;
    this.#structureRestores.forEach((restore) => restore());
    this.#structureRestores = [];
    this.#structureChecks = [];
    this.#items = [];
    this.#prompts = [];
    const promptTypes = [this.promptHost?.UserMessageComponent, this.promptHost?.SkillInvocationMessageComponent]
      .filter(Type => typeof Type === "function");
    const isTransparentContainer = (node: Component): boolean => {
      if (node.constructor === this.container) return true;
      return (
        typeof this.container === "function" &&
        node instanceof (this.container as new (...args: any[]) => Component) &&
        Array.isArray(node.children) &&
        node.viewportDependent === true
      );
    };
    const walk = (node: Component) => {
      if (!isTransparentContainer(node)) {
        if (promptTypes.some(Type => node instanceof Type)) this.#prompts.push({ component: node, index: this.#items.length });
        this.#items.push(node);
        return;
      }
      this.#structureRestores.push(
        observe(node, ["addChild", "removeChild", "clear", "invalidate"], () => {
          this.#structureDirty = true;
          this.#dirty = true;
        }),
      );
      const children = node.children,
        length = children?.length,
        head = children?.[0],
        tail = children?.at(-1);
      // Pi replaces its header by array-index assignment. Check container
      // boundaries and array identity without scanning every history entry.
      this.#structureChecks.push(
        () =>
          node.children === children &&
          children?.length === length &&
          children?.[0] === head &&
          children?.at(-1) === tail,
      );
      if (node.children)
        this.#structureRestores.push(
          observe(node.children, ["push", "pop", "shift", "unshift", "splice", "sort", "reverse"], () => {
            this.#structureDirty = true;
            this.#dirty = true;
          }),
        );
      for (const child of node.children ?? []) walk(child);
    };
    walk(this.source);
    this.#structureDirty = false;
    const present = new Set(this.#items);
    if (typeof this.#boundary === "object" && !present.has(this.#boundary.component)) {
      this.#boundary = undefined; this.#scrollTarget = undefined;
    }
    if (this.#promptPreview && !present.has(this.#promptPreview.component)) this.#promptPreview = undefined;
    for (const component of this.#blocks.keys()) if (!present.has(component)) this.#evict(component);
  }

  #evict(component: Component): void {
    const block = this.#blocks.get(component);
    if (!block) return;
    this.#blocks.delete(component);
    block.unwatch();
    releaseBlock(component);
    component.dehydrate?.();
    this.#evictedBlocks++;
  }

  #retainFragment(component: Component, rows: readonly string[], offset: number, height: number): void {
    this.#evict(component);
    Object.assign(this.#watch(component), { rows, offset, height });
  }

  #block(
    component: Component, width: number, remaining: number, cursor: number | undefined, forward: boolean,
  ): Omit<WindowPiece, "component" | "index"> {
    const range = (height: number) => {
      const edge = cursor === undefined ? forward ? 0 : height : Math.min(cursor, height);
      return { start: forward ? edge : Math.max(0, edge - remaining), end: forward ? Math.min(height, edge + remaining) : edge };
    };
    const cached = this.#blocks.get(component);
    if (cached?.rows) {
      const bounds = range(cached.height);
      if (bounds.start >= cached.offset && bounds.end <= cached.offset + cached.rows.length)
        return { rows: cached.rows, offset: cached.offset, height: cached.height, ...bounds };
    }
    cached?.unwatch();
    component.ensureHydrated?.();
    const rows = component.render(width);
    this.#renderedBlocks++;
    Object.assign(this.#watch(component), { rows, offset: 0, height: rows.length });
    return { rows, offset: 0, height: rows.length, ...range(rows.length) };
  }

  #watch(component: Component): CachedBlock {
    const block: CachedBlock = { offset: 0, height: 0, unwatch: () => {} };
    // Pi defers argument layout until render; invalidate cached rows when the input changes.
    const restores = descendants(component).map((node) => observe(node,
      ["invalidate", "updateArgs", "updateContent", "updateDisplay", "setText", "addChild", "removeChild", "clear"], () => {
        block.rows = undefined; this.#dirty = true;
        if (this.#promptPreview?.component === component) this.#promptPreview = undefined;
      }));
    block.unwatch = () => restores.forEach((restore) => restore());
    this.#blocks.set(component, block);
    return block;
  }

  invalidateStreaming(): void {
    // Selection freezes committed rows, not pending invalidation; release must catch up on its first frame.
    // Refresh time-driven labels without rebuilding native content or completed history.
    for (const [component, block] of this.#blocks) {
      if (component.isStreaming !== true || !block.rows?.length) continue;
      block.rows = undefined;
      this.#dirty = true;
    }
  }

  render(width: number): string[] {
    // Keep a selected committed window stable while new output arrives. A
    // resize is handled by Pi's normal selection reset and must still reflow.
    if (width === this.#width && this.#rows.length && this.holdSelection()) return this.#rows;
    if (width !== this.#width) {
      for (const component of this.#blocks.keys()) this.#evict(component);
      this.#width = width; this.#dirty = true;
    }
    this.#refreshItems();
    if (!this.#dirty) return this.#rows;
    const items = this.#items;
    let boundary = this.#boundary;
    // Resolve jumps against the current source, not the blocks present at input time.
    if (boundary === "start") {
      const first = items[0];
      boundary = first && { component: first, row: 0, direction: "forward" };
    } else if (boundary === "end" || this.#scrollTarget === "end" || (!this.#newer && this.scroll.isFollowingEnd)) {
      boundary = undefined;
    } else if (!boundary && !this.scroll.isFollowingEnd) {
      // Appended output must not evict the viewport's first row while reading.
      const tail = this.#origins.at(this.#newer ? -2 : -1);
      if (tail && items.includes(tail.component)) boundary = { component: tail.component, row: tail.row + 1, direction: "backward" };
    }
    this.#boundary = boundary;
    const anchor = this.#scrollTarget === undefined && !this.scroll.isFollowingEnd ? this.#origins[this.scroll.scrollTop] : undefined;
    let index = boundary ? items.indexOf(boundary.component) : items.length - 1;
    const forward = boundary?.direction === "forward";
    const pieces: WindowPiece[] = [];
    // Reserve both paging notices inside the hard limit, not outside it.
    let remaining = HISTORY_ROW_BUDGET - 2;
    let first = true;
    while (index >= 0 && index < items.length && remaining > 0) {
      const component = items[index]!;
      const piece = this.#block(component, width, remaining, first ? boundary?.row : undefined, forward);
      pieces.push({ component, index, ...piece });
      remaining -= piece.end - piece.start;
      first = false; index += forward ? 1 : -1;
    }
    if (!forward) pieces.reverse();
    const head = pieces[0], tail = pieces.at(-1);
    this.#older = !!head && (head.index > 0 || head.start > 0);
    this.#newer = !!tail && (tail.index < items.length - 1 || tail.end < tail.height);
    const rows: string[] = [];
    const placements: (ChildPlacement | undefined)[] = [];
    this.#origins = [];
    const notice = (text: string) => { rows.push(text.slice(0, Math.max(1, width))); placements.push(undefined); this.#origins.push(undefined); };
    if (this.#older) notice("[Earlier history: scroll up to load | 5000-row window]");
    for (const piece of pieces) {
      const from = piece.start - piece.offset, to = piece.end - piece.offset;
      const source = copySourceFor(piece.rows);
      const product = from === 0 && to === piece.rows.length ? source : sliceCopySource(source, from, to);
      for (let row = piece.start; row < piece.end; row++) {
        rows.push(piece.rows[row - piece.offset]!);
        this.#origins.push({ component: piece.component, row, height: piece.height, index: piece.index });
        placements.push(product ? { product, rowIndex: row - piece.start, colShift: 0 } : undefined);
      }
      if (piece.start !== 0 || piece.end !== piece.height) {
        // Keep only this window's fragment. Release full native/mirror caches,
        // but retain absolute geometry so append-only updates need no reflow.
        const fragment = piece.rows.slice(from, to);
        if (product) registerProduct(fragment, product);
        this.#retainFragment(piece.component, fragment, piece.start, piece.height);
      }
    }
    if (this.#newer) notice("[Later history: scroll down to load | 5000-row window]");
    const retained = new Set(pieces.map((piece) => piece.component));
    for (const component of [...this.#blocks.keys()]) {
      if (!retained.has(component)) {
        this.#evict(component);
        if (component === this.#pinned) this.#watch(component);
      }
    }
    this.#rows = rows; this.#dirty = false;
    if (anchor) {
      const next = this.#origins.findIndex((origin) => origin?.component === anchor.component && origin.row === anchor.row);
      if (next >= 0) this.#scrollTarget = next;
    }
    registerProduct(rows, { width, rows: [], children: placements });
    publishRows(this, rows);
    return rows;
  }

  commitScroll(): void {
    const target = this.#dirty ? undefined : this.#scrollTarget;
    if (target !== undefined) {
      this.#scrollTarget = undefined;
      // Native layout has measured the new page, but not yet positioned its child.
      const row = target === "end" ? Math.max(0, this.scroll.contentHeight - this.scroll.viewportHeight) : target;
      this.scroll.scrollTo(row, { disableFollow: target !== "end" });
    } else if (this.#newer && this.scroll.isFollowingEnd) {
      // Native follow means bottom of this page; keep Jump visible if there is more.
      this.scroll.scrollTo(this.scroll.scrollTop, { disableFollow: true });
    }
    if (!this.#dirty) this.#commitPrompt();
  }

  #commitPrompt(): void {
    if (!this.promptHost || this.holdSelection()) return;
    this.#promptRows[0] = "";
    const top = this.scroll.scrollTop;
    const origin = this.#origins.slice(top, top + this.scroll.viewportHeight).find(item => item !== undefined);
    // The last prompt at/before the first visible block owns this viewport.
    const index = origin?.index ?? -1;
    let low = 0, high = this.#prompts.length;
    while (low < high) {
      const mid = (low + high) >>> 1;
      if (this.#prompts[mid]!.index <= index) low = mid + 1;
      else high = mid;
    }
    const candidate = this.#prompts[low - 1]?.component;
    const target = candidate !== origin?.component ? candidate : undefined;
    if (this.#promptPreview?.component !== target) this.#promptPreview = undefined;
    if (this.#pinned && this.#pinned !== target && !this.#blocks.get(this.#pinned)?.rows) this.#evict(this.#pinned);
    this.#pinned = target;
    if (!target) return;
    if (!this.#promptPreview || this.#promptPreview.width !== this.#width) {
      // Reuse the native visible rendering, including Markdown transformers.
      // An off-window prompt may render once; never retain its full row cache.
      const block = this.#blocks.get(target);
      const cached = block?.offset === 0 ? block.rows : undefined;
      let summary = "";
      try {
        for (const row of cached ?? target.render(this.#width)) {
          const text = safeText(row).trim();
          if (text) summary += `${summary ? " " : ""}${text}`;
          if (summary.length > this.#width * 3) break;
        }
      } catch { /* An optional preview must not break an otherwise usable transcript. */ }
      finally {
        if (!cached) {
          if (block?.rows) this.#retainFragment(target, block.rows, block.offset, block.height);
          else if (this.#blocks.has(target)) this.#evict(target);
          else releaseBlock(target);
        }
      }
      this.#promptPreview = { component: target, width: this.#width, summary: summary || "[User input]" };
    }
    // Retain invalidation observers, never full rows, for an evicted pinned prompt.
    if (!this.#blocks.has(target)) this.#watch(target);
    // The fixed sibling has rendered but the native frame has not painted yet.
    // Update only THIS frame's row array, never scroll content or an old frame.
    this.#promptRows[0] = this.#paintPrompt(this.#promptPreview.summary);
  }

  #paintPrompt(summary: string): string {
    // Truncation adds ANSI resets around the ellipsis; theme only plain text.
    const row = safeText(this.promptHost!.promptRow!(summary, this.#promptWidth));
    try {
      const theme = this.promptHost!.promptTheme?.();
      return theme ? theme.bg("userMessageBg", theme.fg("userMessageText", row)) : row;
    } catch { return row; }
  }

  #handlePromptMouse(event: Record<string, any>): unknown {
    if (!["press", "release", "drag", "click"].includes(event.type)) return;
    const plainLeft = event.button === "left" && !event.shift && !event.alt && !event.ctrl;
    if (event.type === "press") {
      this.#pressedPrompt = plainLeft && this.#pinned
        ? { component: this.#pinned, dragged: false, x: event.screenX, y: event.screenY } : undefined;
      return this.#pressedPrompt ? { handled: true } : undefined;
    }
    const pressed = this.#pressedPrompt;
    if (!pressed) return;
    if (event.type === "drag") pressed.dragged = true;
    if (event.type === "click") {
      this.#pressedPrompt = undefined;
      if (plainLeft && !pressed.dragged) {
        this.#jumpToPrompt(pressed.component);
        return { handled: true, render: true };
      }
    }
    if (event.type === "release" && (pressed.dragged || event.screenX !== pressed.x || event.screenY !== pressed.y))
      this.#pressedPrompt = undefined;
    return { handled: true };
  }

  #jumpToPrompt(component: Component): void {
    this.#refreshItems();
    const index = this.#items.indexOf(component);
    if (index < 0) return;
    this.#readPage({ component, row: 0, direction: "forward" }, index > 0 ? 1 : 0); // Skip the Earlier history notice.
  }

  #readPage(boundary: PageBoundary, target: number): void {
    this.#boundary = boundary;
    this.#scrollTarget = target;
    this.#dirty = true;
    this.scroll.scrollTo(this.scroll.scrollTop, { disableFollow: true });
  }

  page(direction: "older" | "newer"): boolean {
    const older = direction === "older";
    if (older ? !this.#older : !this.#newer) return false;
    // Skip the two optional paging notices without copying the entire row map.
    const bodyStart = Number(this.#older), bodyEnd = this.#origins.length - Number(this.#newer);
    const overlap = Math.max(1, Math.min(this.scroll.viewportHeight, bodyEnd - bodyStart - 1));
    const origin = this.#origins[older ? bodyStart + overlap - 1 : bodyEnd - overlap];
    if (!origin) return false;
    this.#readPage({ component: origin.component, row: origin.row + Number(older), direction: older ? "backward" : "forward" },
      older ? Number.MAX_SAFE_INTEGER : 0);
    return true;
  }

  get hasNewer(): boolean { return this.#newer; }

  jump(edge: Edge): boolean {
    if (this.#boundary === edge) return false;
    this.#boundary = edge;
    this.#scrollTarget = edge === "start" ? 0 : "end";
    this.#dirty = true;
    return true;
  }
  invalidate(): void {
    this.#promptPreview = undefined;
    for (const component of this.#blocks.keys()) this.#evict(component);
    // Host invalidation also rebuilds theme-dependent tool component inputs.
    // Forward it to the source tree even though it is not the layout child.
    this.source.invalidate?.();
    this.#dirty = true;
  }
  handleMouse(event: Record<string, any>): unknown {
    const origin = this.#origins[event.y];
    return origin?.component.handleMouse?.({ ...event, y: origin.row, height: origin.height });
  }
  status() {
    return {
      rows: this.#rows.length,
      cachedBlocks: [...this.#blocks.values()].filter((block) => block.rows?.length === block.height && block.offset === 0).length,
      renderedBlocks: this.#renderedBlocks,
      evictedBlocks: this.#evictedBlocks,
      older: this.#older,
      newer: this.#newer,
      budget: HISTORY_ROW_BUDGET,
    };
  }
  dispose(): void {
    this.#boundary = undefined;
    this.#scrollTarget = undefined;
    this.#structureRestores.forEach((restore) => restore());
    this.#structureRestores = [];
    this.invalidate();
    this.#rows = [];
    this.#origins = [];
    this.#items = [];
    this.#prompts = [];
    this.#promptRows = [""];
    this.#pinned = undefined;
    this.#pressedPrompt = undefined;
    this.#promptPreview = undefined;
    this.#structureChecks = [];
    releaseCopyCache(this);
  }
}

export function createHistoryWindowSystem(host: HistoryWindowHost) {
  let installed:
    | {
        tui: HistoryWindowTui;
        scroll: Scroll;
        source: Component;
        scrollbarFollow: { installed: boolean; reason: string };
        window: HistoryWindow;
        restoreNavigation: () => void;
        removeInput?: () => void;
      }
    | undefined;
  let reason = "not installed";
  function unmount() {
    if (!installed) return;
    const { scroll, source, window, restoreNavigation, removeInput } = installed;
    removeInput?.();
    restoreNavigation();
    if (scroll.child === (window as unknown)) {
      scroll.child = source;
      scroll.children = [source];
    }
    window.dispose();
    installed = undefined;
    reason = "not installed";
  }
  function mount(tui: HistoryWindowTui, root: any) {
    if (!root || !host.Container || !host.ScrollView) {
      unmount();
      return;
    }
    const find = (node: any): Scroll | undefined => {
      if (!node) return;
      if (node instanceof (host.ScrollView as any) && node.primary) return node;
      const layout = node[LAYOUT_NODE]?.();
      for (const entry of layout?.entries ?? []) {
        const found = find(entry.component);
        if (found) return found;
      }
    };
    const scroll = find(root);
    if (!scroll) {
      unmount();
      reason = "primary ScrollView unavailable";
      return;
    }
    if (installed?.scroll === scroll && installed.tui === tui) return;
    unmount();
    const source = scroll.child;
    if (!(source instanceof (host.Container as any))) {
      reason = "unsupported transcript root";
      return;
    }
    const layoutDescriptor = Object.getOwnPropertyDescriptor(scroll, "updateLayout");
    const wheelDescriptor = Object.getOwnPropertyDescriptor(scroll, "scrollBy");
    if ([layoutDescriptor, wheelDescriptor].some(descriptor => descriptor && (!descriptor.configurable || !descriptor.writable))) {
      reason = "native scroll methods are locked";
      return;
    }
    const selected = () => (tui.getSelectionBounds ? !!tui.getSelectionBounds() : tui.hasActiveSelection?.() === true);
    const nativeNode = Reflect.get(scroll, LAYOUT_NODE);
    const promptDescriptor = Object.getOwnPropertyDescriptor(scroll, LAYOUT_NODE);
    const promptHost = typeof host.VStack === "function" && typeof nativeNode === "function"
      && Object.isExtensible(scroll) && (!promptDescriptor || promptDescriptor.configurable && promptDescriptor.writable) ? host : undefined;
    const window = new HistoryWindow(source, scroll, host.Container, selected, promptHost);
    let restorePrompt = () => {};
    if (window.promptHost) {
      // Keep the one-row chrome OUTSIDE scrollContentLines and copy provenance.
      // Its fixed slot avoids a visibility/viewport-height feedback loop.
      const descriptor = promptDescriptor;
      let active = true;
      const body = { render: (width: number) => scroll.render(width), invalidate: () => scroll.invalidate?.(),
        [LAYOUT_NODE]: () => nativeNode.call(scroll) };
      const Stack = host.VStack as new (children: unknown[]) => { [LAYOUT_NODE](): unknown };
      const stack = new Stack([
        { component: window.promptHeader, basis: 1, shrink: 0 },
        { component: body, basis: 0, grow: 1, shrink: 1, minSize: 0 },
      ]);
      const node = () => active ? stack[LAYOUT_NODE]() : nativeNode.call(scroll);
      Object.defineProperty(scroll, LAYOUT_NODE, { value: node, writable: true, configurable: true });
      restorePrompt = () => {
        active = false;
        restoreMethod(scroll, LAYOUT_NODE, node, descriptor);
      };
    }
    let navigationActive = true;
    const jump = (edge: Edge) => {
      if (!navigationActive || scroll.child !== window) return;
      // Moving to the real tail is an explicit exit from transcript selection.
      if (edge === "end" && selected()) tui.clearTextSelection?.();
      if (window.jump(edge)) tui.requestRender?.();
    };
    const restoreStart = observe(scroll, ["scrollToStart"], () => jump("start"));
    const restoreEnd = observe(scroll, ["scrollToEnd"], () => jump("end"));
    // Pi's private pointer helper supplies actual scrollbar provenance.
    // Generic scrollTo also serves prompt/search navigation and stays native.
    // An absent/locked helper disables only this optional enhancement.
    const pointerName = "scrollScrollbarToPointer";
    const scrollbarFollow = { installed: false, reason: "native scrollbar helper unavailable" };
    let restorePointer = () => {};
    try {
      const descriptor = Object.getOwnPropertyDescriptor(tui, pointerName);
      const pointer: unknown = Reflect.get(tui, pointerName);
      if (typeof pointer === "function") scrollbarFollow.reason = "native scrollbar helper not writable";
      if (typeof pointer === "function" && Object.isExtensible(tui)
        && (!descriptor || descriptor.configurable && descriptor.writable)) {
        const pointerWrapper = function (this: object, ...args: unknown[]) {
          const result = pointer.apply(this, args);
          if (navigationActive && args[0] === scroll && !selected() && scroll.isFollowingEnd && window.hasNewer) jump("end");
          return result;
        };
        Object.defineProperty(tui, pointerName, { value: pointerWrapper, writable: true, configurable: true });
        scrollbarFollow.installed = true;
        scrollbarFollow.reason = "installed";
        restorePointer = () => {
          restoreMethod(tui, pointerName, pointerWrapper, descriptor);
        };
      }
    } catch { scrollbarFollow.reason = "native scrollbar bridge unavailable"; }
    const updateLayout = scroll.updateLayout;
    const commitLayout: Scroll["updateLayout"] = function (this: Scroll, ...args) {
      updateLayout.apply(this, args);
      if (navigationActive) window.commitScroll();
    };
    Object.defineProperty(scroll, "updateLayout", { ...layoutDescriptor, value: commitLayout, writable: true, configurable: true });
    const removeInput = tui.addInputListener?.((data) => {
      if (host.matchesKey?.(data, "enter") && selected()) {
        tui.clearTextSelection?.(); tui.requestRender?.();
      }
    });
    const wheel = scroll.scrollBy;
    const wrapper = function (this: Scroll, delta: number): number {
      if (navigationActive && !selected()) {
        if (delta < 0 && this.scrollTop === 0 && window.page("older")) { tui.requestRender?.(); return 0; }
        if (delta > 0 && this.scrollTop >= this.contentHeight - this.viewportHeight && window.page("newer")) { tui.requestRender?.(); return 0; }
      }
      return wheel.call(this, delta);
    };
    scroll.child = window as unknown as Component; scroll.children = [scroll.child];
    Object.defineProperty(scroll, "scrollBy", { ...wheelDescriptor, value: wrapper, writable: true, configurable: true });
    installed = { tui, scroll, source, window, scrollbarFollow, restoreNavigation: () => {
      navigationActive = false;
      restorePointer(); restorePrompt(); restoreStart(); restoreEnd();
      restoreMethod(scroll, "updateLayout", commitLayout, layoutDescriptor);
      restoreMethod(scroll, "scrollBy", wrapper, wheelDescriptor);
    }, removeInput }; reason = "installed";
  }
  return {
    mount,
    invalidateStreaming: () => installed?.window.invalidateStreaming(),
    status() {
      return { installed: !!installed, reason, ...installed?.window.status(),
        scrollbarFollow: installed ? { ...installed.scrollbarFollow } : { installed: false, reason: "not installed" } };
    },
    dispose: unmount,
  };
}
