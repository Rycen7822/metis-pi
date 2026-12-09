import type { UiMetrics } from "./ui-metrics.ts";

export interface AssistantStreamEventLike {
  type?: string;
  contentIndex?: number;
  delta?: string;
  toolCall?: { name?: unknown };
  partial?: { content?: Array<Record<string, unknown>> };
}

/** Route the current assistant stream event into UiMetrics activity phase. */
export function applyAssistantStreamPhase(
  metrics: Pick<UiMetrics, "thinkingStart" | "thinkingEnd" | "setPhase" | "writeStreaming">,
  eventType: string,
  streamEvent: AssistantStreamEventLike | undefined,
): void {
  switch (eventType) {
    case "thinking_start":
    case "thinking_delta":
      metrics.thinkingStart();
      break;
    case "thinking_end":
      metrics.thinkingEnd();
      break;
    case "text_start":
    case "text_delta":
    case "text_end":
      metrics.thinkingEnd();
      metrics.setPhase("working");
      break;
    case "toolcall_start":
    case "toolcall_delta":
    case "toolcall_end": {
      metrics.thinkingEnd();
      const idx = streamEvent?.contentIndex;
      const block = typeof idx === "number" ? streamEvent?.partial?.content?.[idx] : undefined;
      const rawToolName = streamEvent?.toolCall?.name;
      const toolName =
        typeof rawToolName === "string" && rawToolName.length > 0
          ? rawToolName
          : typeof block?.name === "string" && block.name.length > 0
            ? block.name
            : undefined;
      if (toolName === "write") metrics.writeStreaming();
      else metrics.setPhase("working");
      break;
    }
    default:
      break;
  }
}
