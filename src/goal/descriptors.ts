import { StringEnum } from "@earendil-works/pi-ai";
import { Type } from "typebox";

export const GOAL_CUSTOM_ENTRY_TYPES = new Set([
  "goal",
  "goal-plan",
  "goal-notebook",
  "goal-judge-turn",
  "goal-judge-fold",
]);

export const GOAL_PROJECTED_MESSAGE_TYPES = new Set([
  "goal-ui",
  "goal-judge-summary",
  "goal-live-context",
  "goal-agent-edit",
  "goal-agent-resume",
]);

export const NO_GOAL_SYSTEM_PROMPT =
  "Thread goal status: none. There is no active thread goal.\n"
  + "Earlier goal continuations are historical snapshots. Do not resume them unless a goal is explicitly activated again.\n"
  + "A later goal tool reply is authoritative about the current objective, status and usage.";

export const GoalParams = Type.Object({
  action: StringEnum(["get", "create", "edit", "update", "resume"] as const),
  objective: Type.Optional(Type.String({ description: "Required for create/edit. The full objective to pursue." })),
  edit_token: Type.Optional(Type.String({ description: "For edit: use agentEditToken from get after /goal agent-edit." })),
  resume_token: Type.Optional(Type.String({ description: "For resume: use agentResumeToken from get after /goal agent-resume." })),
  token_budget: Type.Optional(
    Type.Number({ description: "Positive integer token budget for create; set only when explicitly requested." }),
  ),
  status: Type.Optional(StringEnum(["complete", "blocked"] as const, { description: "Required for action=update." })),
  reason: Type.Optional(Type.String({ description: "Optional factual reason for action=update or action=resume." })),
});

export const GOAL_TOOL_DESCRIPTOR = {
  name: "goal",
  label: "Goal",
  description:
    "Manage the current thread goal. get reads status, contract, gates, usage and one-shot tokens. "
    + "create requires an explicit user request and fails if an unfinished goal exists. "
    + "edit requires /goal agent-edit authorization and edit_token; changes only objective. "
    + "resume requires one-turn /goal agent-resume authorization and resume_token; expires automatically if unused by turn end. "
    + "update accepts complete or blocked (with optional reason): proposes terminal status for "
    + "Quality Gates and read-only Judge ruling at turn end.",
  promptSnippet: "Read, create, edit/resume (with user authorization), or propose complete/blocked for a goal",
  promptGuidelines: [
    "Use goal action=edit only after /goal agent-edit; read agentEditToken via get and pass edit_token.",
    "Use goal action=resume only after /goal agent-resume; read agentResumeToken via get and pass resume_token before the turn ends.",
    "Use goal action=create only when the user explicitly requests a long-running goal.",
    "Use goal action=update with status=complete or blocked (and reason) only with verified evidence; final status is ruled at turn end.",
  ],
  parameters: GoalParams,
};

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

export const GoalNoteParameters = Type.Object({
  action: StringEnum(["get", "submit"] as const, {
    description: "get reads the active Goal's index; submit queues a proposal for Judge verification at turn end.",
  }),
  section: Type.Optional(StringEnum(["all", "docs", "facts"] as const, { description: "For action=get: optional section filter." })),
  kind: Type.Optional(StringEnum(["doc", "fact", "remove_doc", "remove_fact"] as const, {
    description: "Required for action=submit: proposal type.",
  })),
  id: Type.Optional(Type.String({ description: "Stable short entry ID (required for remove_*, optional for upsert)." })),
  path: Type.Optional(Type.String({ description: "For kind=doc: path to the actual workspace document." })),
  role: Type.Optional(StringEnum(["plan", "spec", "evidence", "metrics", "artifact", "note"] as const, {
    description: "For kind=doc: document role.",
  })),
  summary: Type.Optional(Type.String({ description: "For kind=doc: one-line summary (<=120 chars)." })),
  text: Type.Optional(Type.String({ description: "For kind=fact: concise verified finding (<=160 chars)." })),
  source_path: Type.Optional(Type.String({ description: "For kind=fact: optional supporting file path." })),
  reason: Type.Optional(Type.String({ description: "Optional short rationale for the Judge (<=200 chars)." })),
});

export const GOAL_COMMAND_COMPLETIONS = [
  { value: "show", label: "show", description: "show full goal status, contract, plan, gates, and last Judge" },
  { value: "draft", label: "draft", description: "draft a structured GoalContract from rough text" },
  { value: "clear", label: "clear", description: "clear the current goal and archive its plan" },
  { value: "edit", label: "edit", description: "edit the current goal objective" },
  { value: "agent-edit", label: "agent-edit", description: "authorize one agent edit; optionally add instructions" },
  { value: "agent-edit off", label: "agent-edit off", description: "revoke unused agent editing authorization" },
  { value: "agent-resume", label: "agent-resume", description: "authorize agent to resume a paused/blocked goal this turn" },
  { value: "agent-resume off", label: "agent-resume off", description: "revoke unused agent resume authorization" },
  { value: "gate add", label: "gate add", description: "add a quality gate (--every-turn optional) <command>" },
  { value: "gate list", label: "gate list", description: "list configured quality gates" },
  { value: "gate remove", label: "gate remove", description: "remove a quality gate by index" },
  { value: "gate clear", label: "gate clear", description: "remove all quality gates" },
  { value: "judge", label: "judge", description: "inspect Judge evaluations in popup viewer" },
  { value: "unwait", label: "unwait", description: "cancel active wait barrier and continue immediately" },
  { value: "pause", label: "pause", description: "pause the current goal" },
  { value: "resume", label: "resume", description: "resume the current goal" },
] as const;
