export const SEMANTIC_RUNTIME_PATH: string;
export const SEMANTIC_EXECUTABLE: string;
export const readJSON: (file: string) => Promise<unknown>;
export function selectedRuntime(base: string): Promise<string | undefined>;
