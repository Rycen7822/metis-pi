/** Observe the real SDK paths and literal Recall scope at each managed startup. */
import { mkdirSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import type { ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { getSessionsDir } from "../../src/pi-session-recall/session-recall.ts";
import { searchFiles } from "../../src/pi-session-recall/search.ts";

export default function (pi: ExtensionAPI) {
  pi.on("session_start", async (_event, ctx) => {
    const manager = ctx.sessionManager;
    const directory = manager.getSessionDir();
    const matches = await searchFiles("PRIVATE_RESUME_CANARY", getSessionsDir(ctx));
    mkdirSync(directory, { recursive: true });
    writeFileSync(join(directory, "storage-probe.json"), JSON.stringify({
      cwd: manager.getCwd(),
      sessionFile: manager.getSessionFile(),
      sessionDir: directory,
      matches: matches.map(match => match.path),
    }));
  });
}
