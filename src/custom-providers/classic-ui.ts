import { Input, Key, matchesKey, truncateToWidth, visibleWidth, type KeyId } from "@earendil-works/pi-tui";
import type { ExtensionCommandContext } from "@earendil-works/pi-coding-agent";
import type { DetailField, SelectItem } from "./types.ts";
import type { WorkbenchActionSpec, WorkbenchDispatchAction, WorkbenchViewState } from "./workbench-protocol.ts";
import type { CustomProvidersWorkbench } from "./workbench-session.ts";

type FocusPane = "list" | "details" | "actions";
type ActiveEditor = {
  itemValue: string;
  fieldAction: string;
  kind: "text" | "choice";
  input?: Input;
  choices?: Array<{ value: string; label: string }>;
  choiceIdx: number;
  error?: string;
};

const clean = (s: string) => s.replace(/[\x00-\x1f\x7f-\x9f]/g, " ");
const fit = (s: string, w: number) => truncateToWidth(s, Math.max(1, w));
const pad = (s: string, w: number) => {
  const c = fit(s, w);
  return c + " ".repeat(Math.max(0, w - visibleWidth(c)));
};

function shortcutMatches(data: string, shortcut: string | undefined): boolean {
  if (!shortcut) return false;
  const ch = shortcut.replace(/^ctrl\+/i, "").toLowerCase();
  if (ch.length !== 1 || !shortcut.toLowerCase().startsWith("ctrl+")) return false;
  return matchesKey(data, Key.ctrl(ch as "a") as KeyId);
}

export async function runClassicProvidersWorkbench(
  ctx: ExtensionCommandContext,
  workbench: CustomProvidersWorkbench,
): Promise<void> {
  await ctx.ui.custom<void>((tui, theme, _kb, done) => {
    let state: WorkbenchViewState = workbench.getViewState();
    let focus: FocusPane = state.formMode ? "details" : "list";
    let query = "";
    let selectedRow = 0;
    let selectedField = 0;
    let selectedAction = 0;
    let editor: ActiveEditor | undefined;
    let pending = false;

    const visibleItems = (): SelectItem[] => {
      if (state.formMode || !query.trim()) return state.items;
      const terms = query.toLowerCase().trim().split(/\s+/).filter(Boolean);
      return state.items.filter((item) => {
        const hay = `${item.label} ${item.value} ${item.description ?? ""} ${item.tag ?? ""} ${item.searchText ?? ""}`.toLowerCase();
        return terms.every((t) => hay.includes(t));
      });
    };

    const currentItem = (): SelectItem | undefined => {
      const vis = visibleItems();
      return vis[selectedRow] ?? vis[0];
    };

    const currentFields = (): DetailField[] =>
      currentItem()?.details?.flatMap((sec) => sec.fields ?? []) ?? [];

    const syncAfterState = (next: WorkbenchViewState, fieldError?: string) => {
      const screenChanged = next.screen !== state.screen;
      const prevVal = currentItem()?.value;
      state = next;
      if (fieldError && editor) {
        editor.error = fieldError;
        tui.requestRender();
        return;
      }
      editor = undefined;
      if (screenChanged) {
        query = "";
        selectedRow = 0;
        selectedField = 0;
        selectedAction = 0;
        focus = state.formMode ? "details" : "list";
      }
      const vis = visibleItems();
      const target = state.selectedValue ?? prevVal;
      const idx = target ? vis.findIndex((i) => i.value === target) : -1;
      selectedRow = idx >= 0 ? idx : Math.min(selectedRow, Math.max(0, vis.length - 1));
      selectedField = Math.min(selectedField, Math.max(0, currentFields().length - 1));
      selectedAction = Math.min(selectedAction, Math.max(0, state.actions.length - 1));
      if (state.formMode && focus === "list") focus = "details";
      tui.requestRender();
    };

    const send = (action: WorkbenchDispatchAction) => {
      if (pending) return;
      pending = true;
      void workbench
        .dispatch(action)
        .then((res) => {
          pending = false;
          if (res.notice) ctx.ui.notify(res.notice.message, res.notice.level);
          if (res.closed) {
            done(undefined);
            return;
          }
          syncAfterState(res.state, res.fieldError);
        })
        .catch((error: unknown) => {
          pending = false;
          ctx.ui.notify(`Action failed: ${error instanceof Error ? error.message : String(error)}`, "error");
          tui.requestRender();
        });
    };

    const beginEdit = () => {
      const item = currentItem();
      const field = currentFields()[selectedField];
      if (!item || !field?.action || !field.editor) return false;
      if (field.editor.kind === "text") {
        const input = new Input();
        input.setValue(field.editor.value);
        input.focused = true;
        editor = {
          itemValue: item.value,
          fieldAction: field.action,
          kind: "text",
          input,
          choiceIdx: 0,
        };
      } else {
        const idx = Math.max(0, field.editor.choices.findIndex((c) => c.value === field.editor!.value));
        editor = {
          itemValue: item.value,
          fieldAction: field.action,
          kind: "choice",
          choices: field.editor.choices,
          choiceIdx: idx,
        };
      }
      tui.requestRender();
      return true;
    };

    const cycleFocus = (delta: number) => {
      const panes: FocusPane[] = [
        ...(state.formMode ? [] : (["list"] as const)),
        ...(currentFields().length > 0 || state.formMode ? (["details"] as const) : []),
        ...(state.actions.length > 0 ? (["actions"] as const) : []),
      ];
      if (panes.length === 0) return;
      const cur = Math.max(0, panes.indexOf(focus));
      focus = panes[(cur + delta + panes.length) % panes.length]!;
      tui.requestRender();
    };

    const handleInput = (data: string) => {
      if (editor) {
        if (matchesKey(data, Key.escape)) {
          editor = undefined;
          tui.requestRender();
          return;
        }
        if (editor.kind === "text" && editor.input) {
          if (matchesKey(data, Key.enter)) {
            send({
              kind: "edit_field",
              itemValue: editor.itemValue,
              fieldAction: editor.fieldAction,
              value: editor.input.getValue(),
            });
            return;
          }
          editor.input.handleInput(data);
          tui.requestRender();
          return;
        }
        if (editor.kind === "choice" && editor.choices && editor.choices.length > 0) {
          if (matchesKey(data, Key.up) || matchesKey(data, Key.left)) {
            editor.choiceIdx = (editor.choiceIdx - 1 + editor.choices.length) % editor.choices.length;
            tui.requestRender();
            return;
          }
          if (matchesKey(data, Key.down) || matchesKey(data, Key.right) || matchesKey(data, Key.tab)) {
            editor.choiceIdx = (editor.choiceIdx + 1) % editor.choices.length;
            tui.requestRender();
            return;
          }
          if (matchesKey(data, Key.enter)) {
            send({
              kind: "edit_field",
              itemValue: editor.itemValue,
              fieldAction: editor.fieldAction,
              value: editor.choices[editor.choiceIdx]!.value,
            });
            return;
          }
        }
        return;
      }

      if (matchesKey(data, Key.escape)) {
        if (focus === "list" && query) {
          query = "";
          selectedRow = 0;
          tui.requestRender();
          return;
        }
        send(state.canGoBack ? { kind: "back" } : { kind: "close" });
        return;
      }

      const shortcutHit = state.actions.find((a: WorkbenchActionSpec) => !a.disabled && shortcutMatches(data, a.shortcut));
      if (shortcutHit) {
        send({ kind: "action", actionId: shortcutHit.id, itemValue: currentItem()?.value });
        return;
      }

      if (state.selectable && matchesKey(data, Key.ctrl("a"))) {
        send({ kind: "toggle_all", values: visibleItems().map((i) => i.value) });
        return;
      }

      if (matchesKey(data, Key.tab)) {
        cycleFocus(1);
        return;
      }
      if (matchesKey(data, Key.shift("tab"))) {
        cycleFocus(-1);
        return;
      }

      if (focus === "list") {
        const vis = visibleItems();
        if (matchesKey(data, Key.up) && vis.length > 0) {
          selectedRow = (selectedRow - 1 + vis.length) % vis.length;
          selectedField = 0;
          tui.requestRender();
        } else if (matchesKey(data, Key.down) && vis.length > 0) {
          selectedRow = (selectedRow + 1) % vis.length;
          selectedField = 0;
          tui.requestRender();
        } else if (matchesKey(data, Key.right) && currentFields().length > 0) {
          focus = "details";
          tui.requestRender();
        } else if (data === " " && state.selectable && currentItem()) {
          send({ kind: "toggle", value: currentItem()!.value });
        } else if (matchesKey(data, Key.enter)) {
          if (state.selectable) {
            const primary = state.actions.find((a) => !a.disabled);
            if (primary) send({ kind: "action", actionId: primary.id, itemValue: currentItem()?.value });
          } else if (state.screen === "models" && currentFields().length > 0) {
            focus = "details";
            tui.requestRender();
          } else if (currentItem()) {
            send({ kind: "select", value: currentItem()!.value });
          }
        } else if (matchesKey(data, Key.backspace)) {
          query = query.slice(0, -1);
          selectedRow = 0;
          tui.requestRender();
        } else if (data.length === 1 && data >= " " && data <= "~") {
          query += data;
          selectedRow = 0;
          tui.requestRender();
        }
      } else if (focus === "details") {
        const fields = currentFields();
        if (matchesKey(data, Key.up) && fields.length > 0) {
          selectedField = (selectedField - 1 + fields.length) % fields.length;
          tui.requestRender();
        } else if (matchesKey(data, Key.down) && fields.length > 0) {
          selectedField = (selectedField + 1) % fields.length;
          tui.requestRender();
        } else if (matchesKey(data, Key.left) && !state.formMode) {
          focus = "list";
          tui.requestRender();
        } else if (matchesKey(data, Key.enter)) {
          if (!beginEdit() && state.formMode) {
            const primary = state.actions.find((a) => !a.disabled);
            if (primary) send({ kind: "action", actionId: primary.id, itemValue: currentItem()?.value });
          }
        }
      } else if (focus === "actions" && state.actions.length > 0) {
        if (matchesKey(data, Key.left) || matchesKey(data, Key.up)) {
          selectedAction = (selectedAction - 1 + state.actions.length) % state.actions.length;
          tui.requestRender();
        } else if (matchesKey(data, Key.right) || matchesKey(data, Key.down)) {
          selectedAction = (selectedAction + 1) % state.actions.length;
          tui.requestRender();
        } else if (matchesKey(data, Key.enter) || data === " ") {
          const act = state.actions[selectedAction];
          if (act && !act.disabled) send({ kind: "action", actionId: act.id, itemValue: currentItem()?.value });
        }
      }
    };

    const render = (width: number): string[] => {
      const w = Math.max(32, width);
      const out: string[] = [];
      out.push(theme.fg("accent", theme.bold(fit(clean(state.title), w))));
      if (state.busy) out.push(theme.fg("warning", fit(`⟳ ${clean(state.busy)}`, w)));
      else if (editor?.error || state.error) out.push(theme.fg("error", fit(`! ${clean(editor?.error ?? state.error ?? "")}`, w)));
      else if (state.subtitle) out.push(theme.fg("muted", fit(clean(state.subtitle), w)));
      if (!state.formMode) {
        const filterLine = query ? `Filter: ${clean(query)}` : "Filter: (type to search)";
        out.push(theme.fg("dim", fit(`${filterLine}${state.status ? `   ${state.status}` : ""}`, w)));
      } else if (state.status) {
        out.push(theme.fg("accent", fit(clean(state.status), w)));
      }
      out.push(theme.fg("borderMuted", "─".repeat(w)));

      const bodyRows = 12;
      const vis = visibleItems();
      const item = currentItem();
      const detailLines: string[] = [];
      let fieldIdx = 0;
      for (const sec of item?.details ?? []) {
        if (sec.title) detailLines.push(theme.fg("accent", clean(sec.title)));
        for (const l of sec.lines ?? []) detailLines.push(theme.fg("muted", `  ${clean(l)}`));
        for (const f of sec.fields ?? []) {
          const idx = fieldIdx++;
          const isSel = focus === "details" && idx === selectedField;
          const isEd = Boolean(editor && isSel && editor.fieldAction === f.action);
          let val = f.value;
          if (isEd && editor) {
            val =
              editor.kind === "text"
                ? `[${editor.input?.getValue() ?? ""}|]`
                : `◀ ${editor.choices?.[editor.choiceIdx]?.label ?? ""} ▶`;
          }
          const line = `${isSel ? "▸ " : "  "}${clean(f.label)}: ${clean(val)}${f.source ? ` (${f.source})` : ""}`;
          detailLines.push(isEd ? theme.fg("accent", line) : isSel ? theme.fg("text", theme.bold(line)) : theme.fg("text", line));
        }
      }

      if (state.formMode) {
        for (let r = 0; r < Math.max(bodyRows, detailLines.length); r++) {
          out.push(fit(detailLines[r] ?? "", w));
        }
      } else {
        const leftW = Math.max(20, Math.floor(w * 0.42));
        const rightW = Math.max(10, w - leftW - 3);
        const listLines: string[] = [];
        if (vis.length === 0) {
          listLines.push(theme.fg("muted", state.empty ?? "No matching items."));
        } else {
          for (let i = 0; i < vis.length; i++) {
            const row = vis[i]!;
            const isSel = i === selectedRow;
            const head = `${row.mark ? `${row.mark} ` : ""}${clean(row.label)}${row.tag ? ` [${row.tag}]` : ""}`;
            listLines.push(isSel ? theme.fg("accent", theme.bold(`▸ ${head}`)) : theme.fg("text", `  ${head}`));
            if (row.description) listLines.push(theme.fg("dim", `    ${clean(row.description)}`));
          }
        }
        for (let r = 0; r < bodyRows; r++) {
          out.push(`${pad(listLines[r] ?? "", leftW)} │ ${fit(detailLines[r] ?? "", rightW)}`);
        }
      }

      out.push(theme.fg("borderMuted", "─".repeat(w)));
      const actionBar = state.actions
        .map((a, i) => {
          const txt = `[${a.label}${a.shortcut ? ` ${a.shortcut}` : ""}]`;
          if (a.disabled) return theme.fg("dim", txt);
          if (focus === "actions" && i === selectedAction) return theme.fg("accent", theme.bold(txt));
          return theme.fg("accent", txt);
        })
        .join("  ");
      out.push(fit(actionBar, w));
      out.push(theme.fg("dim", fit("Tab switch pane · Enter open/edit · Space toggle · Esc back", w)));
      return out;
    };

    return {
      render,
      handleInput,
      invalidate: () => {},
    };
  });
}
