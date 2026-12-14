import { existsSync, lstatSync, rmSync } from "node:fs";
import path from "node:path";

const SAFE_SEGMENT_RE = /^[A-Za-z0-9_.-]{1,128}$/;

export function isSafeStorageSegment(raw: string): boolean {
  return SAFE_SEGMENT_RE.test(raw) && raw !== "." && raw !== ".." && !raw.includes("..");
}

export function sanitizeNoteSegment(raw: string): string {
  const cleaned = raw.replace(/[^A-Za-z0-9_.-]+/g, "_").replace(/\.{2,}/g, "_").slice(0, 96);
  return cleaned && cleaned !== "." && cleaned !== ".." ? cleaned : "unknown";
}

export function goalNotesRootDir(agentDir: string): string {
  return path.join(agentDir, "metis", "goal-notes");
}

export function goalNotesSessionDir(agentDir: string, sessionId: string): string {
  return path.join(goalNotesRootDir(agentDir), sanitizeNoteSegment(sessionId));
}

export function goalNoteMirrorPath(agentDir: string, sessionId: string, goalId: string): string {
  return path.join(goalNotesSessionDir(agentDir, sessionId), `${sanitizeNoteSegment(goalId)}.md`);
}

export function removeSessionGoalNotesDir(agentDir: string, sessionId: string | undefined): boolean {
  if (!sessionId || !isSafeStorageSegment(sessionId)) return false;
  const root = goalNotesRootDir(agentDir);
  const target = path.join(root, sessionId);
  if (path.dirname(target) !== root) return false;
  try {
    if (!existsSync(target)) return false;
    const st = lstatSync(target);
    if (st.isSymbolicLink() || !st.isDirectory()) return false;
    rmSync(target, { recursive: true, force: true });
    return true;
  } catch {
    return false;
  }
}
