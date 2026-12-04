import { createRequire } from "node:module";
import { getSharedHelperClient } from "../native-helper/client.ts";

const require = createRequire(import.meta.url);
let o200kEncoderPath: string | undefined;

function getO200kEncoderPath(): string {
  o200kEncoderPath ??= require.resolve("tiktoken/encoders/o200k_base.json");
  return o200kEncoderPath;
}

export interface RewriteCandidateInput {
  id: string;
  beforeTexts: string[];
  afterTexts: string[];
  piBefore: number;
  piAfter: number;
}

export interface RewriteCandidatePlan {
  id: string;
  piDelta: number;
  proxyBefore: number;
  proxyAfter: number;
  proxyDelta: number;
  coldCost: number;
  forecastSavings: number;
  netSavings: number;
  admitted: boolean;
}

export async function planCondenseRewrite(params: {
  candidates: RewriteCandidateInput[];
  currentTokens: number;
  prefixTokens: number;
  prices: { input: number; cacheRead: number; cacheWrite?: number };
  forecastRequests?: number;
  minGainTokens?: number;
  minGainFraction?: number;
  signal?: AbortSignal;
}): Promise<RewriteCandidatePlan[] | null> {
  const client = getSharedHelperClient();
  if (!client) return null;
  try {
    const res = await client.request<{ plans: RewriteCandidatePlan[] }>(
      "condense_plan_rewrite",
      {
        encoderPath: getO200kEncoderPath(),
        candidates: params.candidates,
        currentTokens: params.currentTokens,
        prefixTokens: params.prefixTokens,
        prices: params.prices,
        ...(params.forecastRequests !== undefined ? { forecastRequests: params.forecastRequests } : {}),
        ...(params.minGainTokens !== undefined ? { minGainTokens: params.minGainTokens } : {}),
        ...(params.minGainFraction !== undefined ? { minGainFraction: params.minGainFraction } : {}),
      },
      params.signal,
    );
    return res?.plans ?? null;
  } catch {
    return null;
  }
}
