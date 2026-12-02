// Goal state derived from mitsuhiko/agent-stuff @122e299 (Apache-2.0).
// See LICENSE-APACHE-2.0 and NOTICE. Host events, messages and persistence live in src/goal/runtime.ts.

import { randomUUID } from "node:crypto";

export type GoalStatus = "active" | "paused" | "blocked" | "usageLimited" | "budgetLimited" | "complete";
export type GoalControlAction = "pause" | "resume" | "clear";
export type GoalGateMode = "on_done" | "every_turn";
export type GoalJudgeVerdict = "continue" | "done" | "blocked" | "paused" | "wait";

export interface GoalContract {
  outcome?: string;
  verification?: string;
  constraints?: string;
  boundaries?: string;
  stop_when?: string;
}

export interface GoalGate {
  readonly id: string;
  readonly command: string;
  readonly mode: GoalGateMode;
  readonly timeoutMs?: number;
}

export interface GoalWaitBarrier {
  readonly kind: "shell" | "timer";
  readonly reason: string;
  readonly untilMs: number;
  readonly createdAtMs: number;
  readonly sessionIds?: readonly number[];
}

export interface GoalPendingProposal {
  readonly status: "complete" | "blocked";
  readonly reason?: string;
  readonly turnId?: string;
}

export interface Goal {
  id: string;
  revision: number;
  cycle: number;
  objective: string;
  status: GoalStatus;
  contract?: GoalContract;
  gates?: GoalGate[];
  evidenceCursor?: string;
  tokenBudget?: number;
  tokensUsed: number;
  timeUsedSeconds: number;
  rounds: number;
  noProgressTurns: number;
  stallStreak: number;
  gateFailureStreak: number;
  everyTurnGateFailureStreak: number;
  onDoneGateFailureStreak: number;
  breakoutUsed: boolean;
  lastBlockedReason?: string;
  lastJudgeVerdict?: GoalJudgeVerdict;
  lastJudgeReason?: string;
  lastJudgeNextStep?: string;
  judgeParseFailures: number;
  judgeTransportFailures: number;
  waitBarrier?: GoalWaitBarrier;
  pendingProposal?: GoalPendingProposal;
  openAISafetyRecoveries?: number;
  openAISafetyRecoveryRequests?: number;
  createdAt: number;
  updatedAt: number;
}

const MAX_OBJECTIVE_CHARS = 4_000;
const MAX_CONTRACT_FIELD_CHARS = 1_500;
const MAX_GATES = 12;

export function formatElapsedSeconds(totalSeconds: number): string {
  const seconds = Math.max(0, Math.floor(totalSeconds));
  const days = Math.floor(seconds / 86_400);
  const hours = Math.floor((seconds % 86_400) / 3_600);
  const minutes = Math.floor((seconds % 3_600) / 60);
  const remainingSeconds = seconds % 60;
  if (days > 0) return `${days}d ${hours}h ${minutes}m`;
  if (hours > 0) return `${hours}h ${minutes}m`;
  if (minutes > 0) return `${minutes}m ${remainingSeconds}s`;
  return `${remainingSeconds}s`;
}

function nowSeconds(): number {
  return Math.floor(Date.now() / 1000);
}

function charCount(value: string): number {
  return [...value].length;
}

export function validateObjective(input: string): string {
  const objective = input.trim();
  if (!objective) {
    throw new Error("goal objective must not be empty");
  }
  if (charCount(objective) > MAX_OBJECTIVE_CHARS) {
    throw new Error(
      "Goal objective is too long: " +
        `${charCount(objective).toLocaleString()}` +
        " characters. Limit: " +
        `${MAX_OBJECTIVE_CHARS.toLocaleString()}` +
        " characters. Put longer instructions in a file and refer to that file in the " +
        "goal, for example: /goal follow the instructions in docs/goal.md.",
    );
  }
  return objective;
}

function validateTokenBudget(value: number | undefined): number | undefined {
  if (value === undefined) return undefined;
  if (!Number.isInteger(value) || value <= 0) {
    throw new Error("goal budgets must be positive integers when provided");
  }
  return value;
}

function cleanContractField(value: unknown): string | undefined {
  if (typeof value !== "string") return undefined;
  const trimmed = value.trim();
  if (!trimmed) return undefined;
  return trimmed.slice(0, MAX_CONTRACT_FIELD_CHARS);
}

export function normalizeContract(value: unknown): GoalContract | undefined {
  if (!value || typeof value !== "object" || Array.isArray(value)) return undefined;
  const raw = value as Record<string, unknown>;
  const contract: GoalContract = {};
  const outcome = cleanContractField(raw["outcome"]);
  const verification = cleanContractField(raw["verification"]);
  const constraints = cleanContractField(raw["constraints"]);
  const boundaries = cleanContractField(raw["boundaries"]);
  const stopWhen = cleanContractField(raw["stop_when"] ?? raw["stopWhen"]);
  if (outcome) contract.outcome = outcome;
  if (verification) contract.verification = verification;
  if (constraints) contract.constraints = constraints;
  if (boundaries) contract.boundaries = boundaries;
  if (stopWhen) contract.stop_when = stopWhen;
  return Object.keys(contract).length > 0 ? contract : undefined;
}

const CONTRACT_LINE_RE = /^(outcome|verification|constraints|boundaries|stop_when|stop when)\s*[:：]\s*(.+)$/i;

/** Parse optional inline contract prefixes from a `/goal` input while leaving plain objectives intact. */
export function parseInlineGoalContract(input: string): { objective: string; contract?: GoalContract } {
  const lines = input.split(/\r?\n/);
  const contract: GoalContract = {};
  const objectiveLines: string[] = [];
  for (const line of lines) {
    const match = line.trim().match(CONTRACT_LINE_RE);
    if (!match) { objectiveLines.push(line); continue; }
    const key = match[1]!.toLowerCase().replace(/\s+/g, "_") as keyof GoalContract;
    const val = match[2]!.trim();
    if (val) contract[key] = contract[key] ? `${contract[key]}; ${val}` : val;
  }
  const normalized = normalizeContract(contract);
  const rawObjective = objectiveLines.join("\n").trim();
  const objective = rawObjective || normalized?.outcome || input.trim();
  return { objective, ...(normalized ? { contract: normalized } : {}) };
}

export function formatGoalContract(contract: GoalContract | undefined): string {
  if (!contract) return "";
  const pairs: Array<[string, string | undefined]> = [
    ["Outcome", contract.outcome],
    ["Verification", contract.verification],
    ["Constraints", contract.constraints],
    ["Boundaries", contract.boundaries],
    ["Stop when", contract.stop_when],
  ];
  return pairs.filter(([, v]) => Boolean(v)).map(([k, v]) => `- ${k}: ${v}`).join("\n");
}

function normalizeGates(value: unknown): GoalGate[] | undefined {
  if (!Array.isArray(value)) return undefined;
  const gates: GoalGate[] = [];
  for (const item of value) {
    if (!item || typeof item !== "object" || Array.isArray(item)) continue;
    const raw = item as Record<string, unknown>;
    const command = typeof raw["command"] === "string" ? raw["command"].trim() : "";
    if (!command) continue;
    const mode: GoalGateMode = raw["mode"] === "every_turn" ? "every_turn" : "on_done";
    const id = typeof raw["id"] === "string" && raw["id"].trim() ? raw["id"].trim() : `gate-${gates.length + 1}`;
    const timeoutMs = typeof raw["timeoutMs"] === "number" && Number.isInteger(raw["timeoutMs"]) && raw["timeoutMs"] >= 1000
      ? raw["timeoutMs"]
      : undefined;
    gates.push({ id, command, mode, ...(timeoutMs !== undefined ? { timeoutMs } : {}) });
    if (gates.length >= MAX_GATES) break;
  }
  return gates.length > 0 ? gates : undefined;
}

function normalizeWaitBarrier(value: unknown): GoalWaitBarrier | undefined {
  if (!value || typeof value !== "object" || Array.isArray(value)) return undefined;
  const raw = value as Record<string, unknown>;
  const kind = raw["kind"] === "shell" || raw["kind"] === "timer" ? raw["kind"] : undefined;
  const reason = typeof raw["reason"] === "string" ? raw["reason"].trim() : "";
  const untilMs = typeof raw["untilMs"] === "number" && Number.isFinite(raw["untilMs"]) ? raw["untilMs"] : 0;
  const createdAtMs = typeof raw["createdAtMs"] === "number" && Number.isFinite(raw["createdAtMs"]) ? raw["createdAtMs"] : 0;
  if (!kind || !reason || untilMs <= 0) return undefined;
  const sessionIds = Array.isArray(raw["sessionIds"])
    ? raw["sessionIds"].filter((n): n is number => typeof n === "number" && Number.isInteger(n))
    : undefined;
  return { kind, reason, untilMs, createdAtMs, ...(sessionIds?.length ? { sessionIds } : {}) };
}

function normalizePendingProposal(value: unknown): GoalPendingProposal | undefined {
  if (!value || typeof value !== "object" || Array.isArray(value)) return undefined;
  const raw = value as Record<string, unknown>;
  if (raw["status"] !== "complete" && raw["status"] !== "blocked") return undefined;
  const reason = typeof raw["reason"] === "string" && raw["reason"].trim() ? raw["reason"].trim().slice(0, 1000) : undefined;
  const turnId = typeof raw["turnId"] === "string" && raw["turnId"].trim() ? raw["turnId"].trim() : undefined;
  return { status: raw["status"], ...(reason ? { reason } : {}), ...(turnId ? { turnId } : {}) };
}

function normalizeVerdict(value: unknown): GoalJudgeVerdict | undefined {
  return value === "continue" || value === "done" || value === "blocked" || value === "paused" || value === "wait"
    ? value
    : undefined;
}

function normalizeStatus(value: unknown): GoalStatus {
  switch (value) {
    case "active":
    case "paused":
    case "blocked":
    case "complete":
      return value;
    case "usageLimited":
    case "usage_limited":
      return "usageLimited";
    case "budgetLimited":
    case "budget_limited":
      return "budgetLimited";
    default:
      return "paused";
  }
}

function normalizeNonNegativeInteger(value: unknown, fallback = 0): number {
  if (typeof value !== "number" || !Number.isFinite(value)) return fallback;
  return Math.max(0, Math.floor(value));
}

function normalizeGoal(value: unknown): Goal | null {
  if (!value || typeof value !== "object") return null;
  const raw = value as Partial<Goal> & Record<string, unknown>;
  const objective = typeof raw.objective === "string" ? raw.objective : "";
  if (!objective.trim()) return null;
  let tokenBudget: number | undefined;
  try {
    tokenBudget = validateTokenBudget(raw.tokenBudget);
  } catch {
    return null;
  }
  const ts = nowSeconds();
  const contract = normalizeContract(raw.contract);
  const gates = normalizeGates(raw.gates);
  const waitBarrier = normalizeWaitBarrier(raw.waitBarrier);
  const pendingProposal = normalizePendingProposal(raw.pendingProposal);
  const lastJudgeVerdict = normalizeVerdict(raw.lastJudgeVerdict);
  const evidenceCursor = typeof raw.evidenceCursor === "string" && raw.evidenceCursor.trim()
    ? raw.evidenceCursor.trim() : undefined;
  const lastBlockedReason = typeof raw.lastBlockedReason === "string" && raw.lastBlockedReason.trim()
    ? raw.lastBlockedReason.trim() : undefined;
  const lastJudgeReason = typeof raw.lastJudgeReason === "string" && raw.lastJudgeReason.trim()
    ? raw.lastJudgeReason.trim() : undefined;
  const lastJudgeNextStep = typeof raw.lastJudgeNextStep === "string" && raw.lastJudgeNextStep.trim()
    ? raw.lastJudgeNextStep.trim() : undefined;
  const legacyGateStreak = normalizeNonNegativeInteger(raw.gateFailureStreak);
  const everyTurnGateFailureStreak = normalizeNonNegativeInteger(raw.everyTurnGateFailureStreak);
  const onDoneGateFailureStreak = normalizeNonNegativeInteger(raw.onDoneGateFailureStreak, legacyGateStreak);
  return {
    id: typeof raw.id === "string" && raw.id ? raw.id : randomUUID(),
    revision: Math.max(1, normalizeNonNegativeInteger(raw.revision, 1)),
    cycle: Math.max(1, normalizeNonNegativeInteger(raw.cycle, 1)),
    objective,
    status: normalizeStatus(raw.status),
    ...(contract ? { contract } : {}),
    ...(gates ? { gates } : {}),
    ...(evidenceCursor ? { evidenceCursor } : {}),
    tokenBudget,
    tokensUsed: normalizeNonNegativeInteger(raw.tokensUsed),
    timeUsedSeconds: normalizeNonNegativeInteger(raw.timeUsedSeconds),
    rounds: normalizeNonNegativeInteger(raw.rounds),
    noProgressTurns: normalizeNonNegativeInteger(raw.noProgressTurns),
    stallStreak: normalizeNonNegativeInteger(raw.stallStreak),
    gateFailureStreak: Math.max(everyTurnGateFailureStreak, onDoneGateFailureStreak),
    everyTurnGateFailureStreak,
    onDoneGateFailureStreak,
    breakoutUsed: raw.breakoutUsed === true,
    ...(lastBlockedReason ? { lastBlockedReason } : {}),
    ...(lastJudgeVerdict ? { lastJudgeVerdict } : {}),
    ...(lastJudgeReason ? { lastJudgeReason } : {}),
    ...(lastJudgeNextStep ? { lastJudgeNextStep } : {}),
    judgeParseFailures: normalizeNonNegativeInteger(raw.judgeParseFailures),
    judgeTransportFailures: normalizeNonNegativeInteger(raw.judgeTransportFailures),
    ...(waitBarrier ? { waitBarrier } : {}),
    ...(pendingProposal ? { pendingProposal } : {}),
    openAISafetyRecoveries: normalizeNonNegativeInteger(raw.openAISafetyRecoveries),
    openAISafetyRecoveryRequests: normalizeNonNegativeInteger(raw.openAISafetyRecoveryRequests),
    createdAt: normalizeNonNegativeInteger(raw.createdAt, ts),
    updatedAt: normalizeNonNegativeInteger(raw.updatedAt, ts),
  };
}

function assistantUsageTokens(messages: unknown[]): number {
  let total = 0;
  for (const message of messages) {
    if (!message || typeof message !== "object") continue;
    const msg = message as {
      role?: string;
      usage?: { input?: number; output?: number; cacheRead?: number; totalTokens?: number };
    };
    if (msg.role !== "assistant" || !msg.usage) continue;
    const input = Math.max(0, msg.usage.input ?? 0);
    const output = Math.max(0, msg.usage.output ?? 0);
    // Pi's input already excludes cacheRead. Only legacy usage without
    // measured fields may use totalTokens; a fully cached request costs zero.
    const measured = msg.usage.input !== undefined || msg.usage.output !== undefined;
    total += measured ? input + output : Math.max(0, msg.usage.totalTokens ?? 0);
  }
  return total;
}

/** Owns goal state, clocks and turn accounting. It performs no host I/O. */
export class GoalState {
  #goal: Goal | null = null;
  #activeSinceMs: number | null = null;
  #startedGoalId: string | null = null;
  continuationQueued = false;

  get current(): Readonly<Goal> | null { return this.#goal; }

  snapshot(): Goal | null {
    if (!this.#goal) return null;
    const snapshot: Goal = {
      ...this.#goal,
      ...(this.#goal.contract ? { contract: { ...this.#goal.contract } } : {}),
      ...(this.#goal.gates ? { gates: this.#goal.gates.map(gate => ({ ...gate })) } : {}),
      ...(this.#goal.waitBarrier ? { waitBarrier: { ...this.#goal.waitBarrier } } : {}),
      ...(this.#goal.pendingProposal ? { pendingProposal: { ...this.#goal.pendingProposal } } : {}),
    };
    if (snapshot.status === "active" && this.#activeSinceMs !== null) {
      snapshot.timeUsedSeconds += Math.max(0, Math.floor((Date.now() - this.#activeSinceMs) / 1000));
    }
    return snapshot;
  }

  #accountElapsed(): boolean {
    if (this.#goal?.status !== "active" || this.#activeSinceMs === null) return false;
    const seconds = Math.max(0, Math.floor((Date.now() - this.#activeSinceMs) / 1000));
    if (seconds <= 0) return false;
    this.#goal.timeUsedSeconds += seconds;
    this.#goal.updatedAt = nowSeconds();
    this.#activeSinceMs += seconds * 1000;
    return true;
  }

  create(
    objectiveInput: string,
    tokenBudgetInput?: number,
    options?: { contract?: GoalContract; evidenceCursor?: string; gates?: GoalGate[] },
  ): void {
    const objective = validateObjective(objectiveInput);
    const tokenBudget = validateTokenBudget(tokenBudgetInput);
    const contract = normalizeContract(options?.contract);
    const gates = normalizeGates(options?.gates);
    const ts = nowSeconds();
    this.#goal = {
      id: randomUUID(),
      revision: 1,
      cycle: 1,
      objective,
      status: "active",
      ...(contract ? { contract } : {}),
      ...(gates ? { gates } : {}),
      ...(options?.evidenceCursor ? { evidenceCursor: options.evidenceCursor } : {}),
      tokenBudget,
      tokensUsed: 0,
      timeUsedSeconds: 0,
      rounds: 0,
      noProgressTurns: 0,
      stallStreak: 0,
      gateFailureStreak: 0,
      everyTurnGateFailureStreak: 0,
      onDoneGateFailureStreak: 0,
      breakoutUsed: false,
      judgeParseFailures: 0,
      judgeTransportFailures: 0,
      createdAt: ts,
      updatedAt: ts,
    };
    this.#activeSinceMs = Date.now();
    this.continuationQueued = false;
  }

  edit(objectiveInput: string, options?: { contract?: GoalContract; evidenceCursor?: string }): void {
    if (!this.#goal) throw new Error("cannot edit goal because no goal exists");
    const objective = validateObjective(objectiveInput);
    this.#accountElapsed();
    const status = this.#goal.status;
    this.transition(status === "complete" || status === "budgetLimited" ? "active" : status);
    this.#goal.objective = objective;
    this.#goal.revision += 1;
    if (options && "contract" in options) {
      const normalized = normalizeContract(options.contract);
      if (normalized) this.#goal.contract = normalized;
      else delete this.#goal.contract;
    }
    if (options?.evidenceCursor) this.#goal.evidenceCursor = options.evidenceCursor;
    delete this.#goal.pendingProposal;
    delete this.#goal.waitBarrier;
    delete this.#goal.lastBlockedReason;
    this.#goal.noProgressTurns = 0;
    this.#goal.stallStreak = 0;
    this.#goal.gateFailureStreak = 0;
    this.#goal.everyTurnGateFailureStreak = 0;
    this.#goal.onDoneGateFailureStreak = 0;
    this.#goal.breakoutUsed = false;
    this.#goal.updatedAt = nowSeconds();
  }

  setContract(contract: GoalContract | undefined): void {
    if (!this.#goal) throw new Error("cannot set contract because no goal exists");
    const normalized = normalizeContract(contract);
    if (normalized) this.#goal.contract = normalized;
    else delete this.#goal.contract;
    this.#goal.revision += 1;
    this.#goal.updatedAt = nowSeconds();
  }

  addGate(commandInput: string, mode: GoalGateMode = "on_done", timeoutMs?: number): GoalGate {
    if (!this.#goal) throw new Error("cannot add quality gate because no goal exists");
    const command = commandInput.trim();
    if (!command) throw new Error("quality gate command must not be empty");
    const gates = [...(this.#goal.gates ?? [])];
    if (gates.length >= MAX_GATES) throw new Error(`quality gate limit (${MAX_GATES}) reached`);
    const gate: GoalGate = {
      id: `g${Date.now().toString(36)}-${gates.length + 1}`,
      command,
      mode,
      ...(timeoutMs !== undefined && Number.isInteger(timeoutMs) && timeoutMs >= 1000 ? { timeoutMs } : {}),
    };
    gates.push(gate);
    this.#goal.gates = gates;
    this.#goal.updatedAt = nowSeconds();
    return gate;
  }

  removeGate(indexOrId: number | string): GoalGate | null {
    if (!this.#goal?.gates?.length) return null;
    const gates = [...this.#goal.gates];
    let idx = -1;
    if (typeof indexOrId === "number") idx = indexOrId - 1;
    else idx = gates.findIndex(gate => gate.id === indexOrId);
    if (idx < 0 || idx >= gates.length) return null;
    const [removed] = gates.splice(idx, 1);
    if (gates.length > 0) this.#goal.gates = gates;
    else delete this.#goal.gates;
    this.#goal.updatedAt = nowSeconds();
    return removed ?? null;
  }

  clearGates(): number {
    if (!this.#goal?.gates?.length) return 0;
    const count = this.#goal.gates.length;
    delete this.#goal.gates;
    this.#goal.gateFailureStreak = 0;
    this.#goal.everyTurnGateFailureStreak = 0;
    this.#goal.onDoneGateFailureStreak = 0;
    this.#goal.updatedAt = nowSeconds();
    return count;
  }

  setEvidenceCursor(entryId: string | undefined): void {
    if (!this.#goal) return;
    if (entryId) this.#goal.evidenceCursor = entryId;
    else delete this.#goal.evidenceCursor;
    this.#goal.updatedAt = nowSeconds();
  }

  setPendingProposal(proposal: GoalPendingProposal | undefined): void {
    if (!this.#goal) return;
    if (proposal) this.#goal.pendingProposal = proposal;
    else delete this.#goal.pendingProposal;
    this.#goal.updatedAt = nowSeconds();
  }

  setWaitBarrier(barrier: GoalWaitBarrier | undefined): void {
    if (!this.#goal) return;
    if (barrier) this.#goal.waitBarrier = barrier;
    else delete this.#goal.waitBarrier;
    this.#goal.updatedAt = nowSeconds();
  }

  recordRound(): number {
    if (!this.#goal) return 0;
    this.#goal.rounds += 1;
    this.#goal.updatedAt = nowSeconds();
    return this.#goal.rounds;
  }

  updateGuards(patch: {
    noProgressTurns?: number;
    stallStreak?: number;
    gateFailureStreak?: number;
    breakoutUsed?: boolean;
    lastBlockedReason?: string | null;
  }): void {
    if (!this.#goal) return;
    if (patch.noProgressTurns !== undefined) this.#goal.noProgressTurns = Math.max(0, patch.noProgressTurns);
    if (patch.stallStreak !== undefined) this.#goal.stallStreak = Math.max(0, patch.stallStreak);
    if (patch.gateFailureStreak !== undefined) this.#goal.gateFailureStreak = Math.max(0, patch.gateFailureStreak);
    if (patch.breakoutUsed !== undefined) this.#goal.breakoutUsed = patch.breakoutUsed;
    if (patch.lastBlockedReason === null) delete this.#goal.lastBlockedReason;
    else if (patch.lastBlockedReason !== undefined) this.#goal.lastBlockedReason = patch.lastBlockedReason;
    this.#goal.updatedAt = nowSeconds();
  }

  recordJudgeOutcome(verdict: GoalJudgeVerdict, reason: string, nextStep?: string): void {
    if (!this.#goal) return;
    this.#goal.lastJudgeVerdict = verdict;
    this.#goal.lastJudgeReason = reason.trim().slice(0, 1000);
    if (nextStep?.trim()) this.#goal.lastJudgeNextStep = nextStep.trim().slice(0, 1000);
    else delete this.#goal.lastJudgeNextStep;
    this.#goal.judgeParseFailures = 0;
    this.#goal.judgeTransportFailures = 0;
    this.#goal.updatedAt = nowSeconds();
  }

  recordJudgeFailure(kind: "parse" | "transport"): number {
    if (!this.#goal) return 0;
    if (kind === "parse") {
      this.#goal.judgeParseFailures += 1;
      this.#goal.updatedAt = nowSeconds();
      return this.#goal.judgeParseFailures;
    }
    this.#goal.judgeTransportFailures += 1;
    this.#goal.updatedAt = nowSeconds();
    return this.#goal.judgeTransportFailures;
  }

  recordGateResult(mode: GoalGateMode, passed: boolean): number {
    if (!this.#goal) return 0;
    if (mode === "every_turn") {
      this.#goal.everyTurnGateFailureStreak = passed ? 0 : this.#goal.everyTurnGateFailureStreak + 1;
    } else {
      this.#goal.onDoneGateFailureStreak = passed ? 0 : this.#goal.onDoneGateFailureStreak + 1;
    }
    this.#goal.gateFailureStreak = Math.max(
      this.#goal.everyTurnGateFailureStreak,
      this.#goal.onDoneGateFailureStreak,
    );
    this.#goal.updatedAt = nowSeconds();
    return mode === "every_turn"
      ? this.#goal.everyTurnGateFailureStreak
      : this.#goal.onDoneGateFailureStreak;
  }

  resetCycleCounters(evidenceCursor?: string): void {
    if (!this.#goal) return;
    this.#goal.cycle += 1;
    this.#goal.rounds = 0;
    this.#goal.noProgressTurns = 0;
    this.#goal.stallStreak = 0;
    this.#goal.gateFailureStreak = 0;
    this.#goal.everyTurnGateFailureStreak = 0;
    this.#goal.onDoneGateFailureStreak = 0;
    this.#goal.breakoutUsed = false;
    this.#goal.judgeParseFailures = 0;
    this.#goal.judgeTransportFailures = 0;
    delete this.#goal.pendingProposal;
    delete this.#goal.waitBarrier;
    delete this.#goal.lastBlockedReason;
    if (evidenceCursor) this.#goal.evidenceCursor = evidenceCursor;
    this.#goal.updatedAt = nowSeconds();
  }

  transition(status: GoalStatus): void {
    if (!this.#goal) throw new Error("cannot update goal because no goal exists");
    const wasActive = this.#goal.status === "active";
    if (wasActive && status !== "active") {
      this.#accountElapsed();
      this.#activeSinceMs = null;
    }
    if (status === "active" && !wasActive) this.#activeSinceMs = Date.now();
    if (status !== "active" || !wasActive) this.continuationQueued = false;
    if (status !== "active") delete this.#goal.waitBarrier;
    this.#goal.status = status;
    this.#goal.updatedAt = nowSeconds();
  }

  clear(): boolean {
    const hadGoal = this.#goal !== null;
    this.#accountElapsed();
    this.restore([]);
    return hadGoal;
  }

  restore(entries: Iterable<{ type: string; customType?: string; data?: unknown }>): void {
    this.#goal = null;
    this.#activeSinceMs = null;
    this.#startedGoalId = null;
    this.continuationQueued = false;
    for (const entry of entries) {
      if (entry.type === "custom" && entry.customType === "goal") {
        this.#goal = normalizeGoal((entry.data as { goal?: unknown } | undefined)?.goal);
      }
    }
    if (this.#goal?.status === "active") this.#activeSinceMs = Date.now();
  }

  beginOpenAISafetyRecovery(): number {
    if (!this.#goal) throw new Error("cannot recover safety refusal because no goal exists");
    const recoveries = (this.#goal.openAISafetyRecoveries ?? 0) + 1;
    this.#goal.openAISafetyRecoveries = recoveries;
    this.#goal.openAISafetyRecoveryRequests = 0;
    this.#goal.updatedAt = nowSeconds();
    return recoveries;
  }

  advanceOpenAISafetyRecoveryRequest(maxRequests: number): boolean {
    if (!this.#goal?.openAISafetyRecoveries) return false;
    if ((this.#goal.openAISafetyRecoveryRequests ?? 0) >= maxRequests) {
      this.clearOpenAISafetyRecovery();
      return true;
    }
    this.#goal.openAISafetyRecoveryRequests = (this.#goal.openAISafetyRecoveryRequests ?? 0) + 1;
    this.#goal.updatedAt = nowSeconds();
    return true;
  }

  finishOpenAISafetyRecoveryWindow(maxRequests: number): boolean {
    if (!this.#goal?.openAISafetyRecoveries || (this.#goal.openAISafetyRecoveryRequests ?? 0) < maxRequests) return false;
    return this.clearOpenAISafetyRecovery();
  }

  clearOpenAISafetyRecovery(): boolean {
    if (!this.#goal?.openAISafetyRecoveries) return false;
    delete this.#goal.openAISafetyRecoveries;
    delete this.#goal.openAISafetyRecoveryRequests;
    this.#goal.updatedAt = nowSeconds();
    return true;
  }

  startTurn(): void {
    this.continuationQueued = false;
    this.#startedGoalId = this.#goal?.status === "active" ? this.#goal.id : null;
  }

  accountUsage(tokens: number): { changed: boolean; limited: boolean } {
    if (!this.#goal) return { changed: false, limited: false };
    const safeTokens = Number.isFinite(tokens) && tokens > 0 ? Math.floor(tokens) : 0;
    let changed = false;
    if (safeTokens > 0) {
      this.#goal.tokensUsed += safeTokens;
      this.#goal.updatedAt = nowSeconds();
      changed = true;
    }
    if (this.#accountElapsed()) changed = true;
    const limited = this.#goal.status === "active" && this.#goal.tokenBudget !== undefined
      && this.#goal.tokensUsed >= this.#goal.tokenBudget;
    if (limited) this.transition("budgetLimited");
    return { changed: changed || limited, limited };
  }

  accountTurn(messages: unknown[]): { changed: boolean; limited: boolean } {
    if (!this.#goal) return { changed: false, limited: false };
    const tokens = this.#startedGoalId === this.#goal.id ? assistantUsageTokens(messages) : 0;
    return this.accountUsage(tokens);
  }

  finishTurn(): void { this.#startedGoalId = null; }
}
