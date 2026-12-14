export interface CommandAutocompleteItem {
  value: string;
  label: string;
  description?: string;
}

export function commandChoices(source: readonly string[] | ((prefix: string) => readonly string[])) {
  return (input: string): CommandAutocompleteItem[] => {
    const prefix = input.trimStart();
    const values = typeof source === "function" ? source(prefix) : source;
    return values.filter(value => value.startsWith(prefix)).map(value => ({ value, label: value }));
  };
}
