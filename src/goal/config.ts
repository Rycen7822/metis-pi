import { isMetisConfigTable, readMetisConfig, type ReadConfigFile } from "../configuration/store.ts";

export type JudgeThinkingSetting = "" | "off" | "minimal" | "low" | "medium" | "high" | "xhigh";

export interface GoalJudgeConfig {
  readonly enabled: boolean;
  readonly provider: string;
  readonly model: string;
  readonly thinking: JudgeThinkingSetting;
  readonly maxToolCalls: number;
  readonly timeoutMs: number;
  readonly maxParseFailures: number;
  readonly maxTransportFailures: number;
}

export interface GoalConfig {
  readonly autoCompactOnOpenAISafetyRefusal: boolean;
  readonly maxRounds: number;
  readonly judge: GoalJudgeConfig;
}

export const DEFAULT_GOAL_JUDGE_CONFIG: GoalJudgeConfig = {
  enabled: true,
  provider: "",
  model: "",
  thinking: "",
  maxToolCalls: 6,
  timeoutMs: 60_000,
  maxParseFailures: 3,
  maxTransportFailures: 5,
};

export const DEFAULT_GOAL_CONFIG: GoalConfig = {
  autoCompactOnOpenAISafetyRefusal: true,
  maxRounds: 50,
  judge: DEFAULT_GOAL_JUDGE_CONFIG,
};

const VALID_THINKING = new Set<string>(["", "off", "minimal", "low", "medium", "high", "xhigh"]);

function intAtLeast(value: unknown, min: number, fallback: number): number {
  return typeof value === "number" && Number.isInteger(value) && value >= min ? value : fallback;
}

function stringOrDefault(value: unknown, fallback: string): string {
  return typeof value === "string" ? value.trim() : fallback;
}

export function readGoalConfig(agentDir?: string, read?: ReadConfigFile): GoalConfig {
  if (!agentDir) return { ...DEFAULT_GOAL_CONFIG, judge: { ...DEFAULT_GOAL_JUDGE_CONFIG } };
  try {
    const goal = readMetisConfig(agentDir, read).config["goal"];
    if (!isMetisConfigTable(goal)) return { ...DEFAULT_GOAL_CONFIG, judge: { ...DEFAULT_GOAL_JUDGE_CONFIG } };
    const rawJudge = isMetisConfigTable(goal["judge"]) ? goal["judge"] : {};
    const thinkingRaw = stringOrDefault(rawJudge["thinking"], DEFAULT_GOAL_JUDGE_CONFIG.thinking);
    const thinking = (VALID_THINKING.has(thinkingRaw) ? thinkingRaw : DEFAULT_GOAL_JUDGE_CONFIG.thinking) as JudgeThinkingSetting;
    return {
      autoCompactOnOpenAISafetyRefusal: typeof goal["autoCompactOnOpenAISafetyRefusal"] === "boolean"
        ? goal["autoCompactOnOpenAISafetyRefusal"]
        : DEFAULT_GOAL_CONFIG.autoCompactOnOpenAISafetyRefusal,
      maxRounds: intAtLeast(goal["maxRounds"], 0, DEFAULT_GOAL_CONFIG.maxRounds),
      judge: {
        enabled: typeof rawJudge["enabled"] === "boolean" ? rawJudge["enabled"] : DEFAULT_GOAL_JUDGE_CONFIG.enabled,
        provider: stringOrDefault(rawJudge["provider"], DEFAULT_GOAL_JUDGE_CONFIG.provider),
        model: stringOrDefault(rawJudge["model"], DEFAULT_GOAL_JUDGE_CONFIG.model),
        thinking,
        maxToolCalls: intAtLeast(rawJudge["maxToolCalls"], 0, DEFAULT_GOAL_JUDGE_CONFIG.maxToolCalls),
        timeoutMs: intAtLeast(rawJudge["timeoutMs"], 1_000, DEFAULT_GOAL_JUDGE_CONFIG.timeoutMs),
        maxParseFailures: intAtLeast(rawJudge["maxParseFailures"], 1, DEFAULT_GOAL_JUDGE_CONFIG.maxParseFailures),
        maxTransportFailures: intAtLeast(rawJudge["maxTransportFailures"], 1, DEFAULT_GOAL_JUDGE_CONFIG.maxTransportFailures),
      },
    };
  } catch {
    return { ...DEFAULT_GOAL_CONFIG, judge: { ...DEFAULT_GOAL_JUDGE_CONFIG } };
  }
}
