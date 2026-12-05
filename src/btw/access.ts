import {
  DefaultResourceLoader,
  getAgentDir,
  SettingsManager,
  type LoadExtensionsResult,
} from "@earendil-works/pi-coding-agent";
import { checkBtwToolAccess, type BtwAccess } from "./access-policy.ts";

export { btwTools, checkBtwToolAccess, isBtwAccess, isBtwToolAllowed, type BtwAccess } from "./access-policy.ts";

/** A dedicated native execution hook, not an instruction the model can override. */
export async function loadBtwAccessGuard(cwd: string, getAccess: () => BtwAccess): Promise<LoadExtensionsResult> {
  const loader = new DefaultResourceLoader({
    cwd,
    agentDir: getAgentDir(),
    settingsManager: SettingsManager.inMemory({ packages: [], extensions: [] }),
    noExtensions: true,
    noSkills: true,
    noThemes: true,
    noPromptTemplates: true,
    noContextFiles: true,
    systemPrompt: "",
    extensionFactories: [pi => {
      pi.on("tool_call", event => checkBtwToolAccess(getAccess(), event.toolName));
    }],
  });
  await loader.reload();
  const result = loader.getExtensions();
  if (result.errors.length) throw new Error(`BTW permission guard failed: ${result.errors[0].error}`);
  return result;
}
