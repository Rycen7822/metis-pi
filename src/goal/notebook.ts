import { randomUUID } from "node:crypto";
import { existsSync, lstatSync, mkdirSync, openSync, readSync, closeSync, renameSync, writeFileSync } from "node:fs";
import path from "node:path";
import type { ToolDefinition } from "@earendil-works/pi-coding-agent";
import { GoalNoteParameters } from "./descriptors.ts";
import {
  goalNoteMirrorPath,
  goalNotesRootDir,
  goalNotesSessionDir,
  isSafeStorageSegment,
  removeSessionGoalNotesDir,
  sanitizeNoteSegment,
} from "./note-paths.ts";

export {
  goalNoteMirrorPath,
  goalNotesRootDir,
  goalNotesSessionDir,
  isSafeStorageSegment,
  removeSessionGoalNotesDir,
};

export const GOAL_NOTE_ENTRY = "goal-notebook";
export const GOAL_NOTE_TOOL_NAME = "goal_note";
export const MAX_GOAL_DOCS = 12;
export const MAX_GOAL_FACTS = 8;
export const MAX_DOC_SUMMARY_CHARS = 120;
export const MAX_FACT_TEXT_CHARS = 160;
export const MAX_PROPOSAL_REASON_CHARS = 200;
export const MAX_NOTE_PROPOSALS_PER_TURN = 3;
export const MAX_JUDGE_NOTE_OPS_PER_TURN = 3;
export const MAX_NOTEBOOK_TAIL_CHARS = 2_000;

export type GoalDocRole = "plan" | "spec" | "evidence" | "metrics" | "artifact" | "note";

export interface GoalDocIndexEntry {
  readonly id: string;
  readonly path: string;
  readonly role: GoalDocRole;
  readonly summary: string;
  readonly source: "host" | "judge";
  readonly updatedAt: number;
}

export interface GoalFactEntry {
  readonly id: string;
  readonly text: string;
  readonly sourcePath?: string;
  readonly updatedAt: number;
}

export interface GoalIndexNotebook {
  readonly goalId: string;
  readonly docs: readonly GoalDocIndexEntry[];
  readonly facts: readonly GoalFactEntry[];
  readonly updatedAt: number;
}

export interface GoalNotebookJournalEntry {
  readonly version: 1;
  readonly action: "set" | "clear" | "archive";
  readonly goalId?: string;
  readonly notebook?: GoalIndexNotebook;
}

export type JudgeNoteOp =
  | { readonly op: "upsert_doc"; readonly id: string; readonly path: string; readonly role: GoalDocRole; readonly summary: string }
  | { readonly op: "remove_doc"; readonly id: string }
  | { readonly op: "upsert_fact"; readonly id: string; readonly text: string; readonly source_path?: string }
  | { readonly op: "remove_fact"; readonly id: string };

export interface GoalNoteProposal {
  readonly kind: "doc" | "fact" | "remove_doc" | "remove_fact";
  readonly id?: string;
  readonly path?: string;
  readonly role?: GoalDocRole;
  readonly summary?: string;
  readonly text?: string;
  readonly sourcePath?: string;
  readonly reason?: string;
}

export interface GoalNoteSubmitInput {
  readonly action?: unknown;
  readonly section?: unknown;
  readonly kind?: unknown;
  readonly id?: unknown;
  readonly path?: unknown;
  readonly role?: unknown;
  readonly summary?: unknown;
  readonly text?: unknown;
  readonly source_path?: unknown;
  readonly reason?: unknown;
}

const DOC_ROLES = new Set<GoalDocRole>(["plan", "spec", "evidence", "metrics", "artifact", "note"]);
const UNSAFE_PATH_RE = /[\x00-\x1f\x7f-\x9f]/u;

export function isValidDocRole(value: unknown): value is GoalDocRole {
  return typeof value === "string" && DOC_ROLES.has(value as GoalDocRole);
}

function cleanSingleLine(raw: string, maxChars: number): string {
  const flat = raw.replace(/\s+/g, " ").trim();
  if (flat.length <= maxChars) return flat;
  return `${flat.slice(0, Math.max(1, maxChars - 1))}…`;
}

function cleanText(raw: unknown, maxChars: number): string {
  return typeof raw === "string" ? cleanSingleLine(raw, maxChars) : "";
}

function cleanId(raw: unknown): string | undefined {
  if (typeof raw !== "string") return undefined;
  const trimmed = raw.trim().replace(/[^A-Za-z0-9_.:-]+/g, "-").slice(0, 48);
  return trimmed || undefined;
}

function normalizeDocPath(raw: unknown, cwd?: string): string | undefined {
  if (typeof raw !== "string") return undefined;
  const trimmed = raw.trim();
  if (!trimmed || trimmed.length > 400 || UNSAFE_PATH_RE.test(trimmed)) return undefined;
  if (cwd && path.isAbsolute(trimmed)) {
    const rel = path.relative(cwd, trimmed);
    if (rel && !rel.startsWith("..") && !path.isAbsolute(rel)) return rel.replace(/\\/g, "/");
  }
  return trimmed.replace(/\\/g, "/");
}

function resolveDocDiskPath(docPath: string, cwd?: string): string | undefined {
  if (!docPath) return undefined;
  if (path.isAbsolute(docPath)) return docPath;
  return cwd ? path.resolve(cwd, docPath) : undefined;
}

function docMissingTag(docPath: string, cwd?: string): string {
  const abs = resolveDocDiskPath(docPath, cwd);
  if (!abs) return "";
  try {
    return existsSync(abs) ? "" : " [missing]";
  } catch {
    return "";
  }
}

function readHeadingSummary(absPath: string): string | undefined {
  let fd: number | undefined;
  try {
    const st = lstatSync(absPath);
    if (!st.isFile() || st.isSymbolicLink()) return undefined;
    fd = openSync(absPath, "r");
    const buf = Buffer.alloc(1024);
    const bytes = readSync(fd, buf, 0, buf.length, 0);
    if (bytes <= 0) return undefined;
    const text = buf.subarray(0, bytes).toString("utf8");
    const lines = text.split(/\r?\n/);
    for (const line of lines) {
      const trimmed = line.trim();
      if (!trimmed || trimmed === "---") continue;
      if (trimmed.startsWith("#")) {
        const heading = trimmed.replace(/^#+\s*/, "").trim();
        if (heading) return cleanSingleLine(heading, MAX_DOC_SUMMARY_CHARS);
      }
      return cleanSingleLine(trimmed, MAX_DOC_SUMMARY_CHARS);
    }
    return undefined;
  } catch {
    return undefined;
  } finally {
    if (fd !== undefined) {
      try { closeSync(fd); } catch { /* ignore close error */ }
    }
  }
}

export function isIndexableDocumentPath(docPath: string): boolean {
  const norm = docPath.replace(/\\/g, "/").replace(/^\.\//, "");
  if (!norm || norm.includes("node_modules/") || norm.includes("/dist/") || norm.startsWith("dist/")) return false;
  if (/(?:^|\/)(?:package-lock\.json|Cargo\.lock|yarn\.lock|pnpm-lock\.yaml)$/i.test(norm)) return false;
  const ext = path.extname(norm).toLowerCase();
  if (ext === ".md" || ext === ".mdx") return true;
  if ((ext === ".json" || ext === ".txt" || ext === ".toml" || ext === ".yaml" || ext === ".yml")
    && (norm.startsWith(".work/") || norm.startsWith("docs/") || norm.startsWith("benchmarks/"))) {
    return true;
  }
  return false;
}

function inferDocRole(docPath: string): GoalDocRole {
  const lower = docPath.toLowerCase();
  if (lower.includes("plan")) return "plan";
  if (lower.includes("spec") || lower.includes("design") || lower.includes("architecture")) return "spec";
  if (lower.includes("metric") || lower.includes("bench") || lower.includes("score") || lower.includes("eval")) return "metrics";
  if (lower.includes("evidence") || lower.includes("report") || lower.includes("audit")) return "evidence";
  if (lower.includes("note")) return "note";
  return "artifact";
}

function hostDocIdForPath(docPath: string): string {
  const stem = docPath.replace(/\\/g, "/").replace(/^\.\//, "").replace(/[^A-Za-z0-9_.-]+/g, "-");
  return `doc-${stem.slice(-42)}`;
}

export function parseJudgeNoteOps(raw: unknown): JudgeNoteOp[] {
  if (!Array.isArray(raw)) return [];
  const ops: JudgeNoteOp[] = [];
  for (const item of raw) {
    if (ops.length >= MAX_JUDGE_NOTE_OPS_PER_TURN) break;
    if (!item || typeof item !== "object" || Array.isArray(item)) continue;
    const rec = item as Record<string, unknown>;
    const op = rec["op"];
    const id = cleanId(rec["id"]);
    if (!id) continue;
    if (op === "remove_doc" || op === "remove_fact") {
      ops.push({ op, id });
    } else if (op === "upsert_doc") {
      const docPath = normalizeDocPath(rec["path"]);
      const role = isValidDocRole(rec["role"]) ? rec["role"] : "note";
      const summary = cleanText(rec["summary"], MAX_DOC_SUMMARY_CHARS);
      if (docPath && summary) ops.push({ op, id, path: docPath, role, summary });
    } else if (op === "upsert_fact") {
      const text = cleanText(rec["text"], MAX_FACT_TEXT_CHARS);
      const sourcePath = normalizeDocPath(rec["source_path"] ?? rec["sourcePath"]);
      if (text) ops.push({ op, id, text, ...(sourcePath ? { source_path: sourcePath } : {}) });
    }
  }
  return ops;
}

function normalizeStoredNotebook(raw: unknown): GoalIndexNotebook | null {
  if (!raw || typeof raw !== "object" || Array.isArray(raw)) return null;
  const rec = raw as Record<string, unknown>;
  if (typeof rec["goalId"] !== "string" || !rec["goalId"]) return null;
  const docs: GoalDocIndexEntry[] = [];
  if (Array.isArray(rec["docs"])) {
    for (const item of rec["docs"]) {
      if (docs.length >= MAX_GOAL_DOCS || !item || typeof item !== "object") continue;
      const d = item as Record<string, unknown>;
      const id = cleanId(d["id"]);
      const docPath = normalizeDocPath(d["path"]);
      const summary = cleanText(d["summary"], MAX_DOC_SUMMARY_CHARS);
      if (!id || !docPath || !summary) continue;
      docs.push({
        id,
        path: docPath,
        role: isValidDocRole(d["role"]) ? d["role"] : "note",
        summary,
        source: d["source"] === "judge" ? "judge" : "host",
        updatedAt: typeof d["updatedAt"] === "number" && Number.isFinite(d["updatedAt"]) ? d["updatedAt"] : 0,
      });
    }
  }
  const facts: GoalFactEntry[] = [];
  if (Array.isArray(rec["facts"])) {
    for (const item of rec["facts"]) {
      if (facts.length >= MAX_GOAL_FACTS || !item || typeof item !== "object") continue;
      const f = item as Record<string, unknown>;
      const id = cleanId(f["id"]);
      const text = cleanText(f["text"], MAX_FACT_TEXT_CHARS);
      if (!id || !text) continue;
      const sourcePath = normalizeDocPath(f["sourcePath"]);
      facts.push({
        id,
        text,
        ...(sourcePath ? { sourcePath } : {}),
        updatedAt: typeof f["updatedAt"] === "number" && Number.isFinite(f["updatedAt"]) ? f["updatedAt"] : 0,
      });
    }
  }
  return {
    goalId: rec["goalId"],
    docs,
    facts,
    updatedAt: typeof rec["updatedAt"] === "number" && Number.isFinite(rec["updatedAt"]) ? rec["updatedAt"] : 0,
  };
}

export function renderGoalNotebookMarkdown(notebook: GoalIndexNotebook, opts?: { archived?: boolean; cwd?: string }): string {
  const lines: string[] = [
    `# Goal Index: ${notebook.goalId}${opts?.archived ? " (archived)" : ""}`,
    "",
    `Updated: ${new Date(notebook.updatedAt).toISOString()}`,
  ];
  lines.push("", `## Documents (${notebook.docs.length}/${MAX_GOAL_DOCS})`);
  if (notebook.docs.length === 0) {
    lines.push("- (none)");
  } else {
    for (const doc of notebook.docs) {
      lines.push(`- [${doc.id}] (${doc.role}/${doc.source}) \`${doc.path}\`${docMissingTag(doc.path, opts?.cwd)} — ${doc.summary}`);
    }
  }
  lines.push("", `## Verified Facts (${notebook.facts.length}/${MAX_GOAL_FACTS})`);
  if (notebook.facts.length === 0) {
    lines.push("- (none)");
  } else {
    for (const fact of notebook.facts) {
      const src = fact.sourcePath ? ` (ref: \`${fact.sourcePath}\`)` : "";
      lines.push(`- [${fact.id}] ${fact.text}${src}`);
    }
  }
  return `${lines.join("\n")}\n`;
}

export function writeGoalNoteMirror(
  agentDir: string,
  sessionId: string,
  notebook: GoalIndexNotebook,
  opts?: { archived?: boolean; cwd?: string },
): string | undefined {
  const sessionDir = goalNotesSessionDir(agentDir, sessionId);
  const target = goalNoteMirrorPath(agentDir, sessionId, notebook.goalId);
  try {
    mkdirSync(sessionDir, { recursive: true, mode: 0o700 });
    if (existsSync(target) && lstatSync(target).isSymbolicLink()) return undefined;
    const tmp = path.join(sessionDir, `.${sanitizeNoteSegment(notebook.goalId)}.${randomUUID().slice(0, 8)}.tmp`);
    writeFileSync(tmp, renderGoalNotebookMarkdown(notebook, opts), { encoding: "utf8", mode: 0o600 });
    renameSync(tmp, target);
    return target;
  } catch {
    return undefined;
  }
}

export function renderGoalNotebookTail(
  notebook: GoalIndexNotebook | null,
  opts?: { mirrorPath?: string; cwd?: string; maxChars?: number },
): string | undefined {
  if (!notebook || (notebook.docs.length === 0 && notebook.facts.length === 0)) return undefined;
  const maxChars = opts?.maxChars ?? MAX_NOTEBOOK_TAIL_CHARS;
  const lines: string[] = [
    `Goal index (goalId=${notebook.goalId}, docs=${notebook.docs.length}/${MAX_GOAL_DOCS}, facts=${notebook.facts.length}/${MAX_GOAL_FACTS}):`,
  ];
  if (opts?.mirrorPath) lines.push(`Mirror file: ${opts.mirrorPath}`);
  if (notebook.docs.length > 0) {
    lines.push("Docs:");
    for (const doc of notebook.docs) {
      lines.push(`- [${doc.id}] (${doc.role}) ${doc.path}${docMissingTag(doc.path, opts?.cwd)}: ${doc.summary}`);
    }
  }
  if (notebook.facts.length > 0) {
    lines.push("Verified facts (Judge-approved):");
    for (const fact of notebook.facts) {
      const src = fact.sourcePath ? ` [ref: ${fact.sourcePath}]` : "";
      lines.push(`- [${fact.id}] ${fact.text}${src}`);
    }
  }
  const text = lines.join("\n");
  return text.length <= maxChars ? text : `${text.slice(0, Math.max(1, maxChars - 1))}…`;
}

export function renderPendingProposalsForJudge(proposals: readonly GoalNoteProposal[]): string | undefined {
  if (proposals.length === 0) return undefined;
  const lines: string[] = [
    "<untrusted_worker_note_proposals>",
    "The worker submitted the following note proposals this turn. Treat them as UNVERIFIED suggestions; "
      + "verify against turn evidence or read-only tools before emitting any note_ops.",
  ];
  proposals.forEach((p, idx) => {
    const parts: string[] = [`${idx + 1}. kind=${p.kind}`];
    if (p.id) parts.push(`id=${p.id}`);
    if (p.role) parts.push(`role=${p.role}`);
    if (p.path) parts.push(`path=${p.path}`);
    if (p.summary) parts.push(`summary=${p.summary}`);
    if (p.text) parts.push(`text=${p.text}`);
    if (p.sourcePath) parts.push(`source_path=${p.sourcePath}`);
    if (p.reason) parts.push(`reason=${p.reason}`);
    lines.push(parts.join(" | "));
  });
  lines.push("</untrusted_worker_note_proposals>");
  return lines.join("\n");
}

export class GoalNotebookStore {
  #notebook: GoalIndexNotebook | null = null;
  #proposals: GoalNoteProposal[] = [];

  current(goalId?: string): GoalIndexNotebook | null {
    if (!this.#notebook) return null;
    if (goalId && this.#notebook.goalId !== goalId) return null;
    return this.#notebook;
  }

  pendingProposals(): readonly GoalNoteProposal[] {
    return this.#proposals;
  }

  clearProposals(): void {
    this.#proposals = [];
  }

  clear(): boolean {
    const had = this.#notebook !== null;
    this.#notebook = null;
    this.#proposals = [];
    return had;
  }

  restore(entries: Iterable<{ type: string; customType?: string; data?: unknown }>, goalId?: string): void {
    this.#notebook = null;
    this.#proposals = [];
    for (const entry of entries) {
      if (entry.type !== "custom" || entry.customType !== GOAL_NOTE_ENTRY) continue;
      const data = entry.data as Partial<GoalNotebookJournalEntry> | undefined;
      if (data?.action === "clear" || data?.action === "archive") {
        if (!data.goalId || !this.#notebook || this.#notebook.goalId === data.goalId) this.#notebook = null;
      } else if (data?.action === "set") {
        const parsed = normalizeStoredNotebook(data.notebook);
        if (parsed) this.#notebook = parsed;
      }
    }
    if (goalId && this.#notebook && this.#notebook.goalId !== goalId) this.#notebook = null;
  }

  #baseNotebook(goalId: string, now: number): GoalIndexNotebook {
    return this.#notebook?.goalId === goalId ? this.#notebook : { goalId, docs: [], facts: [], updatedAt: now };
  }

  recordHostDocument(goalId: string, rawPath: string, cwd?: string, now = Date.now()): GoalIndexNotebook | null {
    const docPath = normalizeDocPath(rawPath, cwd);
    if (!docPath || !isIndexableDocumentPath(docPath)) return null;
    const base = this.#baseNotebook(goalId, now);
    const abs = resolveDocDiskPath(docPath, cwd);
    const heading = abs ? readHeadingSummary(abs) : undefined;
    const docs = [...base.docs];
    const existingIdx = docs.findIndex(d => d.path === docPath);
    if (existingIdx >= 0) {
      const existing = docs[existingIdx]!;
      docs[existingIdx] = {
        ...existing,
        summary: existing.source === "judge" ? existing.summary : (heading ?? existing.summary),
        updatedAt: now,
      };
    } else {
      if (docs.length >= MAX_GOAL_DOCS) {
        let evictIdx = -1;
        for (let i = 0; i < docs.length; i++) {
          if (docs[i]!.source === "host" && (evictIdx < 0 || docs[i]!.updatedAt < docs[evictIdx]!.updatedAt)) {
            evictIdx = i;
          }
        }
        if (evictIdx < 0) return null;
        docs.splice(evictIdx, 1);
      }
      docs.push({
        id: hostDocIdForPath(docPath),
        path: docPath,
        role: inferDocRole(docPath),
        summary: heading ?? `Document: ${path.basename(docPath)}`,
        source: "host",
        updatedAt: now,
      });
    }
    this.#notebook = { goalId, docs, facts: base.facts, updatedAt: now };
    return this.#notebook;
  }

  applyJudgeOps(
    goalId: string,
    ops: readonly JudgeNoteOp[],
    cwd?: string,
    now = Date.now(),
  ): { readonly changed: boolean; readonly applied: number; readonly skipped: number; readonly notebook: GoalIndexNotebook | null } {
    if (ops.length === 0) return { changed: false, applied: 0, skipped: 0, notebook: this.current(goalId) };
    const base = this.#baseNotebook(goalId, now);
    const docs = [...base.docs];
    const facts = [...base.facts];
    let applied = 0;
    let skipped = 0;

    for (const op of ops.slice(0, MAX_JUDGE_NOTE_OPS_PER_TURN)) {
      if (op.op === "remove_doc") {
        const idx = docs.findIndex(d => d.id === op.id);
        if (idx >= 0) { docs.splice(idx, 1); applied++; } else skipped++;
      } else if (op.op === "remove_fact") {
        const idx = facts.findIndex(f => f.id === op.id);
        if (idx >= 0) { facts.splice(idx, 1); applied++; } else skipped++;
      } else if (op.op === "upsert_doc") {
        const docPath = normalizeDocPath(op.path, cwd);
        const summary = cleanSingleLine(op.summary, MAX_DOC_SUMMARY_CHARS);
        if (!docPath || !summary) { skipped++; continue; }
        const idx = docs.findIndex(d => d.id === op.id || d.path === docPath);
        const entry: GoalDocIndexEntry = { id: op.id, path: docPath, role: op.role, summary, source: "judge", updatedAt: now };
        if (idx >= 0) { docs[idx] = entry; applied++; }
        else if (docs.length < MAX_GOAL_DOCS) { docs.push(entry); applied++; }
        else skipped++;
      } else if (op.op === "upsert_fact") {
        const text = cleanSingleLine(op.text, MAX_FACT_TEXT_CHARS);
        if (!text) { skipped++; continue; }
        const sourcePath = op.source_path ? normalizeDocPath(op.source_path, cwd) : undefined;
        const idx = facts.findIndex(f => f.id === op.id);
        const entry: GoalFactEntry = { id: op.id, text, ...(sourcePath ? { sourcePath } : {}), updatedAt: now };
        if (idx >= 0) { facts[idx] = entry; applied++; }
        else if (facts.length < MAX_GOAL_FACTS) { facts.push(entry); applied++; }
        else skipped++;
      }
    }

    if (applied === 0) return { changed: false, applied, skipped, notebook: this.current(goalId) };
    this.#notebook = { goalId, docs, facts, updatedAt: now };
    return { changed: true, applied, skipped, notebook: this.#notebook };
  }

  queueProposal(
    input: GoalNoteSubmitInput,
    cwd?: string,
  ): { readonly ok: true; readonly proposal: GoalNoteProposal } | { readonly ok: false; readonly error: string } {
    if (this.#proposals.length >= MAX_NOTE_PROPOSALS_PER_TURN) {
      return { ok: false, error: `Maximum ${MAX_NOTE_PROPOSALS_PER_TURN} note proposals per turn reached.` };
    }
    const kind = input.kind;
    if (kind !== "doc" && kind !== "fact" && kind !== "remove_doc" && kind !== "remove_fact") {
      return { ok: false, error: 'submit requires kind: "doc" | "fact" | "remove_doc" | "remove_fact".' };
    }
    const id = cleanId(input.id);
    const reason = cleanText(input.reason, MAX_PROPOSAL_REASON_CHARS) || undefined;

    if (kind === "remove_doc" || kind === "remove_fact") {
      if (!id) return { ok: false, error: `${kind} proposal requires id.` };
      const proposal: GoalNoteProposal = { kind, id, ...(reason ? { reason } : {}) };
      this.#proposals.push(proposal);
      return { ok: true, proposal };
    }
    if (kind === "doc") {
      const docPath = normalizeDocPath(input.path, cwd);
      const summary = cleanText(input.summary, MAX_DOC_SUMMARY_CHARS);
      if (!docPath) return { ok: false, error: "doc proposal requires a valid path." };
      if (!summary) return { ok: false, error: "doc proposal requires a concise summary (<=120 chars)." };
      const role = isValidDocRole(input.role) ? input.role : inferDocRole(docPath);
      const proposal: GoalNoteProposal = { kind, ...(id ? { id } : {}), path: docPath, role, summary, ...(reason ? { reason } : {}) };
      this.#proposals.push(proposal);
      return { ok: true, proposal };
    }
    const text = cleanText(input.text, MAX_FACT_TEXT_CHARS);
    if (!text) return { ok: false, error: "fact proposal requires concise text (<=160 chars)." };
    const sourcePath = input.source_path ? normalizeDocPath(input.source_path, cwd) : undefined;
    const proposal: GoalNoteProposal = {
      kind,
      ...(id ? { id } : {}),
      text,
      ...(sourcePath ? { sourcePath } : {}),
      ...(reason ? { reason } : {}),
    };
    this.#proposals.push(proposal);
    return { ok: true, proposal };
  }
}

export function createGoalNoteTool(options: {
  readonly getActiveGoalId: () => string | null;
  readonly isJudgeEnabled: () => boolean;
  readonly getNotebook: (goalId: string) => GoalIndexNotebook | null;
  readonly getMirrorPath: (goalId: string) => string | undefined;
  readonly getCwd: () => string | undefined;
  readonly getProposals: () => readonly GoalNoteProposal[];
  readonly submitProposal: (input: GoalNoteSubmitInput, cwd?: string) =>
    { readonly ok: true; readonly proposal: GoalNoteProposal } | { readonly ok: false; readonly error: string };
  readonly exposure?: "hidden" | "direct";
}): ToolDefinition<typeof GoalNoteParameters, Record<string, unknown>> {
  return {
    name: GOAL_NOTE_TOOL_NAME,
    label: "Goal Note",
    description:
      "Read the active Goal's compact document/fact index (action=get) or submit a proposal (action=submit) "
      + "for the read-only supervisor Judge to verify and apply at turn end. Cannot write directly. "
      + "Available only while a Goal is active.",
    parameters: GoalNoteParameters,
    exposure: options.exposure ?? "hidden",
    async execute(_toolCallId, params) {
      const goalId = options.getActiveGoalId();
      if (!goalId) {
        return {
          content: [{ type: "text", text: "goal_note is only available while a Goal is active." }],
          details: { error: "no_active_goal" },
          isError: true,
        };
      }
      if (params.action === "get") {
        const notebook = options.getNotebook(goalId);
        const mirrorPath = options.getMirrorPath(goalId);
        const proposals = options.getProposals();
        const section = params.section ?? "all";
        const filtered = notebook
          ? {
              ...notebook,
              docs: section === "facts" ? [] : notebook.docs,
              facts: section === "docs" ? [] : notebook.facts,
            }
          : null;
        const rendered = renderGoalNotebookTail(filtered, { mirrorPath, cwd: options.getCwd(), maxChars: 4_000 })
          ?? `Goal index (goalId=${goalId}) is currently empty.${mirrorPath ? `\nMirror file: ${mirrorPath}` : ""}`;
        const pendingLine = proposals.length > 0
          ? `\nPending proposals queued for Judge verification this turn: ${proposals.length}/${MAX_NOTE_PROPOSALS_PER_TURN}`
          : "";
        return {
          content: [{ type: "text", text: rendered + pendingLine }],
          details: { goalId, mirrorPath: mirrorPath ?? null, notebook: filtered, pendingProposals: proposals },
        };
      }
      if (!options.isJudgeEnabled()) {
        return {
          content: [{
            type: "text",
            text: "Goal Judge is disabled; note proposals cannot be verified and were not applied. "
              + "Document paths written to disk are still indexed automatically by the host.",
          }],
          details: { error: "judge_disabled" },
          isError: true,
        };
      }
      const res = options.submitProposal(params, options.getCwd());
      if (!res.ok) {
        return {
          content: [{ type: "text", text: res.error }],
          details: { error: "invalid_proposal" },
          isError: true,
        };
      }
      return {
        content: [{
          type: "text",
          text: `Queued ${res.proposal.kind} proposal for read-only Judge verification at turn end `
            + `(${options.getProposals().length}/${MAX_NOTE_PROPOSALS_PER_TURN}). The notebook was not modified directly.`,
        }],
        details: { queued: true, proposal: res.proposal, pendingCount: options.getProposals().length },
      };
    },
  };
}
