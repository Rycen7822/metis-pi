import type { ToolDefinition } from "@earendil-works/pi-coding-agent";
import { Type, type Static } from "typebox";

export const GOAL_PLAN_ENTRY = "goal-plan";
export const UPDATE_PLAN_TOOL_NAME = "update_plan";
const MAX_TOTAL_STEPS = 60;
const MAX_STEP_CHARS = 300;
const MAX_PHASE_NAME_CHARS = 120;

export type PlanStepStatus = "pending" | "in_progress" | "completed";

export interface PlanStep {
  readonly id?: string;
  readonly step: string;
  readonly status: PlanStepStatus;
}

export interface PlanPhase {
  readonly name: string;
  readonly steps: readonly PlanStep[];
}

export interface GoalPlan {
  readonly goalId: string;
  readonly explanation?: string;
  readonly steps?: readonly PlanStep[];
  readonly phases?: readonly PlanPhase[];
  readonly updatedAt: number;
}

export interface GoalPlanJournalEntry {
  readonly version: 1;
  readonly action: "set" | "clear" | "archive";
  readonly goalId?: string;
  readonly plan?: GoalPlan;
}

const StepStatusSchema = Type.Union([
  Type.Literal("pending"),
  Type.Literal("in_progress"),
  Type.Literal("completed"),
]);

const StepSchema = Type.Object({
  id: Type.Optional(Type.String({ description: "Optional short step identifier" })),
  step: Type.String({ description: "Concise step description" }),
  status: StepStatusSchema,
});

const PhaseSchema = Type.Object({
  name: Type.String({ description: "Phase title (1-level grouping only)" }),
  steps: Type.Array(StepSchema),
});

export const UpdatePlanParameters = Type.Object({
  explanation: Type.Optional(Type.String({ description: "Optional short explanation for why the plan changed" })),
  steps: Type.Optional(Type.Array(StepSchema, { description: "Flat ordered step list (mutually exclusive with phases)" })),
  phases: Type.Optional(Type.Array(PhaseSchema, { description: "1-level phase groups (mutually exclusive with steps)" })),
});

export type UpdatePlanInput = Static<typeof UpdatePlanParameters>;

function isValidStatus(value: unknown): value is PlanStepStatus {
  return value === "pending" || value === "in_progress" || value === "completed";
}

function normalizeSteps(raw: unknown): PlanStep[] {
  if (!Array.isArray(raw)) throw new Error("plan steps must be an array");
  const out: PlanStep[] = [];
  for (const item of raw) {
    if (!item || typeof item !== "object" || Array.isArray(item)) throw new Error("each plan step must be an object");
    const rec = item as Record<string, unknown>;
    const step = typeof rec["step"] === "string" ? rec["step"].trim() : "";
    if (!step) throw new Error("each plan step must have non-empty text");
    if (step.length > MAX_STEP_CHARS) throw new Error(`plan step exceeds ${MAX_STEP_CHARS} characters`);
    if (!isValidStatus(rec["status"])) throw new Error("plan step status must be pending, in_progress, or completed");
    const id = typeof rec["id"] === "string" && rec["id"].trim() ? rec["id"].trim().slice(0, 40) : undefined;
    out.push({ ...(id ? { id } : {}), step, status: rec["status"] });
  }
  return out;
}

export function normalizePlanInput(goalId: string, input: UpdatePlanInput, now = Date.now()): GoalPlan {
  const hasSteps = Array.isArray(input.steps) && input.steps.length > 0;
  const hasPhases = Array.isArray(input.phases) && input.phases.length > 0;
  if (hasSteps && hasPhases) throw new Error("provide either steps or phases, not both");
  if (!hasSteps && !hasPhases) throw new Error("plan must include at least one step or phase");
  const explanation = typeof input.explanation === "string" && input.explanation.trim()
    ? input.explanation.trim().slice(0, 400)
    : undefined;

  if (hasSteps) {
    const steps = normalizeSteps(input.steps);
    if (steps.length > MAX_TOTAL_STEPS) throw new Error(`plan cannot exceed ${MAX_TOTAL_STEPS} steps`);
    return { goalId, ...(explanation ? { explanation } : {}), steps, updatedAt: now };
  }

  const phases: PlanPhase[] = [];
  let total = 0;
  for (const item of input.phases ?? []) {
    if (!item || typeof item !== "object" || Array.isArray(item)) throw new Error("each phase must be an object");
    const name = typeof item.name === "string" ? item.name.trim() : "";
    if (!name) throw new Error("each phase must have a non-empty name");
    if (name.length > MAX_PHASE_NAME_CHARS) throw new Error(`phase name exceeds ${MAX_PHASE_NAME_CHARS} characters`);
    const steps = normalizeSteps(item.steps);
    if (steps.length === 0) throw new Error(`phase "${name}" must contain at least one step`);
    total += steps.length;
    if (total > MAX_TOTAL_STEPS) throw new Error(`plan cannot exceed ${MAX_TOTAL_STEPS} total steps`);
    phases.push({ name, steps });
  }
  return { goalId, ...(explanation ? { explanation } : {}), phases, updatedAt: now };
}

export function planProgress(plan: GoalPlan): { completed: number; inProgress: number; pending: number; total: number } {
  const allSteps = plan.steps ?? (plan.phases?.flatMap(phase => phase.steps) ?? []);
  let completed = 0, inProgress = 0, pending = 0;
  for (const step of allSteps) {
    if (step.status === "completed") completed++;
    else if (step.status === "in_progress") inProgress++;
    else pending++;
  }
  return { completed, inProgress, pending, total: allSteps.length };
}

function marker(status: PlanStepStatus): string {
  return status === "completed" ? "[x]" : status === "in_progress" ? "[>]" : "[ ]";
}

export function renderGoalPlan(plan: GoalPlan): string {
  const counts = planProgress(plan);
  const lines: string[] = [`Goal plan (${counts.completed}/${counts.total} completed):`];
  if (plan.explanation) lines.push(`Note: ${plan.explanation}`);
  if (plan.steps) {
    for (const step of plan.steps) {
      const prefix = step.id ? `${step.id}: ` : "";
      lines.push(`- ${marker(step.status)} ${prefix}${step.step}`);
    }
  } else if (plan.phases) {
    for (const phase of plan.phases) {
      const done = phase.steps.filter(s => s.status === "completed").length;
      lines.push(`Phase: ${phase.name} (${done}/${phase.steps.length})`);
      for (const step of phase.steps) {
        const prefix = step.id ? `${step.id}: ` : "";
        lines.push(`  - ${marker(step.status)} ${prefix}${step.step}`);
      }
    }
  }
  return lines.join("\n");
}

function normalizeStoredPlan(value: unknown): GoalPlan | null {
  if (!value || typeof value !== "object" || Array.isArray(value)) return null;
  const raw = value as Record<string, unknown>;
  if (typeof raw["goalId"] !== "string" || !raw["goalId"]) return null;
  try {
    return normalizePlanInput(
      raw["goalId"],
      {
        explanation: typeof raw["explanation"] === "string" ? raw["explanation"] : undefined,
        steps: raw["steps"] as UpdatePlanInput["steps"],
        phases: raw["phases"] as UpdatePlanInput["phases"],
      },
      typeof raw["updatedAt"] === "number" && Number.isFinite(raw["updatedAt"]) ? raw["updatedAt"] : 0,
    );
  } catch {
    return null;
  }
}

export class GoalPlanStore {
  #plan: GoalPlan | null = null;

  current(goalId?: string): GoalPlan | null {
    if (!this.#plan) return null;
    if (goalId && this.#plan.goalId !== goalId) return null;
    return this.#plan;
  }

  set(goalId: string, input: UpdatePlanInput, now = Date.now()): GoalPlan {
    this.#plan = normalizePlanInput(goalId, input, now);
    return this.#plan;
  }

  clear(): boolean {
    const had = this.#plan !== null;
    this.#plan = null;
    return had;
  }

  restore(entries: Iterable<{ type: string; customType?: string; data?: unknown }>, goalId?: string): void {
    this.#plan = null;
    for (const entry of entries) {
      if (entry.type !== "custom" || entry.customType !== GOAL_PLAN_ENTRY) continue;
      const data = entry.data as Partial<GoalPlanJournalEntry> | undefined;
      if (data?.action === "clear" || data?.action === "archive") {
        if (!data.goalId || !this.#plan || this.#plan.goalId === data.goalId) this.#plan = null;
      } else if (data?.action === "set") {
        const parsed = normalizeStoredPlan(data.plan);
        if (parsed) this.#plan = parsed;
      }
    }
    if (goalId && this.#plan && this.#plan.goalId !== goalId) this.#plan = null;
  }
}

export function createUpdatePlanTool(options: {
  readonly getActiveGoalId: () => string | null;
  readonly onUpdate: (goalId: string, input: UpdatePlanInput) => GoalPlan;
  readonly exposure?: "hidden" | "direct";
}): ToolDefinition<typeof UpdatePlanParameters, Record<string, unknown>> {
  return {
    name: UPDATE_PLAN_TOOL_NAME,
    label: "Update Plan",
    description: "Replace the current active Goal's lightweight execution plan (flat steps or 1-level phases). "
      + "Available only while a Goal is active; automatically archived when the Goal completes or clears.",
    parameters: UpdatePlanParameters,
    exposure: options.exposure ?? "hidden",
    async execute(_toolCallId, params) {
      const goalId = options.getActiveGoalId();
      if (!goalId) {
        return {
          content: [{ type: "text", text: "update_plan is only available while a Goal is active." }],
          details: { error: "no_active_goal" },
          isError: true,
        };
      }
      const plan = options.onUpdate(goalId, params);
      const rendered = renderGoalPlan(plan);
      return {
        content: [{ type: "text", text: `Updated goal plan.\n${rendered}` }],
        details: { plan, progress: planProgress(plan) },
      };
    },
  };
}
