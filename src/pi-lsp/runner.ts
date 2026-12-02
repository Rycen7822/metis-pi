import { readFile, writeFile } from "node:fs/promises";
import path from "node:path";
import { pathToFileURL } from "node:url";
import { collectSupportedFilesAsync, resolveRoot, resolveSupportedFileAsync } from "./files.ts";
import { LspClient } from "./lsp-client.ts";
import { isCodeAction, selectCodeActions } from "./code-actions.ts";
import { applyTextEdits, collectWorkspaceEdits, hasOverlappingTextEdits } from "./text-edits.ts";
import type { DiagnosticEntry, DiagnosticSummary, LspServerAdapter, StatusContext } from "./types.ts";

export const DEFAULT_FILE_LIMIT = 50;

export async function runDiagnostics(
  adapter: LspServerAdapter,
  params: { root?: string; paths?: string[]; limit?: number; files?: string[] },
  timeoutMs: number,
  signal: AbortSignal | undefined,
  ctx: StatusContext,
  statusKey: string,
) {
  throwIfAborted(signal, adapter);
  const root = resolveRoot(params.root);
  const command = adapter.defaultCommand;
  const files = params.files ?? await collectSupportedFilesAsync(
    adapter,
    root,
    params.paths,
    params.limit ?? DEFAULT_FILE_LIMIT,
    signal,
  );
  if (files.length === 0) {
    return textResult(`${adapter.name} LSP found no supported files to check.`, {
      root,
      command,
      files: [],
      summary: { files: 0, diagnostics: 0 },
    });
  }

  return withLspClient(adapter, root, timeoutMs, signal, ctx, statusKey, "diagnostics", client =>
    withLspDocuments(client, adapter, signal, async open => {
      // Open every selected document before awaiting a server publication.
      const openedFiles: Array<{ file: string; uri: string }> = [];
      for (const file of files) {
        openedFiles.push({ file, uri: (await open(file)).uri });
      }
      const entries: DiagnosticEntry[] = await Promise.all(openedFiles.map(async ({ file, uri }) => ({
        path: path.relative(root, file) || file,
        uri,
        diagnostics: await client.diagnostics(uri),
      })));
      throwIfAborted(signal, adapter);
      const summary = summarize(entries);
      return textResult(formatDiagnostics(adapter, entries, summary), { root, command, files: entries, summary });
    }),
  );
}

export async function runFix(
  adapter: LspServerAdapter,
  params: { root?: string; path: string; kind?: string; write?: boolean },
  timeoutMs: number,
  signal: AbortSignal | undefined,
  ctx: StatusContext,
  statusKey: string,
) {
  const root = resolveRoot(params.root);
  const file = await resolveSupportedFileAsync(adapter, root, params.path);
  const actionKind = params.kind?.trim() || "source.fixAll";

  return withLspClient(adapter, root, timeoutMs, signal, ctx, statusKey, "fix", async (client) => {
    const { uri, text, newText, resolvedActions, selectedActions, edits } = await withLspDocuments(
      client, adapter, signal, async open => {
        const { uri, text } = await open(file);
        const diagnostics = await client.diagnostics(uri);
        throwIfAborted(signal, adapter);
        const actions = await client.codeActions(uri, text, diagnostics, actionKind);
        throwIfAborted(signal, adapter);
        const resolvedActions = await client.resolveActions(actions);
        throwIfAborted(signal, adapter);
        const selectedActions = selectCodeActions(resolvedActions, actionKind);
        const edits = selectedActions.flatMap(action => collectWorkspaceEdits(action.edit, uri));
        if (hasOverlappingTextEdits(text, edits)) {
          const relativePath = path.relative(root, file) || file;
          throw new Error(`${adapter.name} LSP returned overlapping code-action edits for ${relativePath}; use a narrower action kind.`);
        }
        return { uri, text, resolvedActions, selectedActions, edits, newText: applyTextEdits(text, edits) };
      },
    );
    const changed = newText !== text;

    throwIfAborted(signal, adapter);
    if (params.write && changed) await writeFile(file, newText);

    return textResult(formatEditSummary(adapter, root, file, changed, params.write, newText), {
      path: path.relative(root, file) || file,
      uri,
      changed,
      write: params.write ?? false,
      kind: actionKind,
      actions: resolvedActions.map(action => ({ title: action.title, kind: isCodeAction(action) ? action.kind : undefined })),
      appliedActions: selectedActions.map(({ title, kind }) => ({ title, kind })),
      edits,
      text: params.write ? undefined : newText,
    });
  });
}

/** Tracks only opened URIs; diagnostic scans do not retain every file's source text. */
async function withLspDocuments<T>(
  client: LspClient,
  adapter: LspServerAdapter,
  signal: AbortSignal | undefined,
  operation: (open: (file: string) => Promise<{ uri: string; text: string }>) => Promise<T>,
): Promise<T> {
  const openedUris: string[] = [];
  const open = async (file: string) => {
    throwIfAborted(signal, adapter);
    const uri = pathToFileURL(file).href;
    const text = await readFile(file, "utf8");
    throwIfAborted(signal, adapter);
    client.didOpen(uri, text, adapter.languageIdFor(file));
    openedUris.push(uri);
    return { uri, text };
  };
  try { return await operation(open); }
  finally { for (const uri of openedUris) client.didClose(uri); }
}

async function withLspClient<T>(
  adapter: LspServerAdapter,
  root: string,
  timeoutMs: number,
  signal: AbortSignal | undefined,
  ctx: StatusContext,
  statusKey: string,
  activity: "diagnostics" | "fix",
  operation: (client: LspClient) => Promise<T>,
): Promise<T> {
  throwIfAborted(signal, adapter);
  const client = new LspClient(adapter, root, timeoutMs);
  const abort = () => client.close();
  signal?.addEventListener("abort", abort, { once: true });
  let cleanupFailure: { error: unknown } | undefined;
  let result: T;
  try {
    ctx.ui.setStatus(statusKey, `${adapter.name} ${activity}`);
    throwIfAborted(signal, adapter);
    await client.start();
    throwIfAborted(signal, adapter);
    await client.initialize();
    throwIfAborted(signal, adapter);
    result = await operation(client);
  } finally {
    clearStatus(ctx, statusKey);
    try {
      await client.shutdown();
    } catch (error) {
      cleanupFailure = { error };
    } finally {
      signal?.removeEventListener("abort", abort);
    }
  }
  // An operation rejection already propagates through finally and remains primary.
  if (cleanupFailure) throw cleanupFailure.error;
  throwIfAborted(signal, adapter);
  return result;
}

export function clearStatus(ctx: StatusContext, statusKey: string) {
  try {
    ctx.ui.setStatus(statusKey, undefined);
  } catch {
    // UI may be unavailable during teardown; it must never bypass resource cleanup.
  }
}

function formatDiagnostics(adapter: LspServerAdapter, entries: DiagnosticEntry[], summary: DiagnosticSummary) {
  const lines = entries.flatMap((entry) => {
    if (entry.diagnostics.length === 0) return [`${entry.path}: no diagnostics`];

    return entry.diagnostics.map((diagnostic) => {
      const line = diagnostic.range.start.line + 1;
      const column = diagnostic.range.start.character + 1;
      const severity = severityName(diagnostic.severity);
      const source = diagnostic.source ?? adapter.name;
      const code = diagnostic.code === undefined ? "" : ` ${diagnostic.code}`;
      return `${entry.path}:${line}:${column}: ${severity} ${source}${code}: ${diagnostic.message}`;
    });
  });

  return [
    `${adapter.name} LSP diagnostics: ${summary.diagnostics} diagnostic(s) across ${summary.files} file(s).`,
    "",
    ...lines,
  ].join("\n");
}

function formatEditSummary(
  adapter: LspServerAdapter,
  root: string,
  file: string,
  changed: boolean,
  write: boolean | undefined,
  text: string,
) {
  const relativePath = path.relative(root, file) || file;
  const status = changed ? (write ? "updated" : "computed changes for") : "left unchanged";
  const summary = `${adapter.name} LSP fix ${status} ${relativePath}.`;
  if (write || !changed) return summary;
  return `${summary}\n\n${text}`;
}

function summarize(entries: DiagnosticEntry[]) {
  return {
    files: entries.length,
    diagnostics: entries.reduce((total, entry) => total + entry.diagnostics.length, 0),
  };
}

function severityName(severity: number | undefined) {
  if (severity === 1) return "error";
  if (severity === 2) return "warning";
  if (severity === 3) return "info";
  if (severity === 4) return "hint";
  return "diagnostic";
}

function throwIfAborted(signal: AbortSignal | undefined, adapter: LspServerAdapter) {
  if (signal?.aborted) throw new Error(`${adapter.name} LSP request aborted.`);
}

export function textResult(text: string, details: unknown) {
  return {
    content: [{ type: "text" as const, text }],
    details,
  };
}
