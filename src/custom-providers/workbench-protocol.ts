import type { SelectItem } from "./types.ts";

export interface WorkbenchActionSpec {
  id: string;
  label: string;
  shortcut?: string;
  disabled?: boolean;
}

export interface WorkbenchViewState {
  screen: string;
  title: string;
  subtitle?: string;
  status?: string;
  busy?: string;
  error?: string;
  notice?: string;
  empty?: string;
  formMode?: boolean;
  selectable?: boolean;
  selectedValue?: string;
  items: SelectItem[];
  actions: WorkbenchActionSpec[];
  canGoBack?: boolean;
}

export type WorkbenchDispatchAction =
  | { kind: "select"; value: string }
  | { kind: "toggle"; value: string }
  | { kind: "toggle_all"; values?: string[] }
  | { kind: "edit_field"; itemValue: string; fieldAction: string; value: string }
  | { kind: "action"; actionId: string; itemValue?: string }
  | { kind: "back" }
  | { kind: "close" };

export interface WorkbenchDispatchResult {
  closed?: boolean;
  fieldError?: string;
  notice?: { level: "info" | "warning" | "error"; message: string };
  state: WorkbenchViewState;
}
