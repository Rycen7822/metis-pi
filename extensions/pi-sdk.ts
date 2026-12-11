import { getAgentDir, getPackageDir, VERSION, type ExtensionAPI } from "@earendil-works/pi-coding-agent";
import { lazyModule } from "../src/lazy-extension.ts";
import { sdkVersion } from "../src/pi-sdk/artifact.mjs";

const loadInstaller = lazyModule(() => import("../src/pi-sdk/install.mjs"));
const loadConfigStore = lazyModule(() => import("../src/configuration/store.ts"));

export default function installPiSDK(pi: ExtensionAPI) {
  pi.on("session_start", async (_event, ctx) => {
    if (VERSION !== sdkVersion) {
      ctx.ui.notify(`Metis 需要 Pi ${sdkVersion}；当前运行 ${VERSION}。请先更新并重启 Pi。`, "warning");
      return;
    }
    try {
      const { ensureSDK } = await loadInstaller();
      const result = await ensureSDK({ runningPackageDir: getPackageDir() });
      if (result.status === "unmanaged") {
        ctx.ui.notify("Metis SDK 补丁需要 Pi managed 安装布局；当前宿主未修改。", "warning");
      } else {
        if (result.status === "installed") {
          try {
            const { syncMetisConfig } = await loadConfigStore();
            const synced = syncMetisConfig(getAgentDir());
            if (synced.status === "updated") {
              ctx.ui.notify(
                `Metis 已备份原配置至 ${synced.backupPath}，并补充 ${synced.addedKeys.length} 项新增默认配置。`,
                "info",
              );
            }
          } catch (error) {
            ctx.ui.notify(
              `Metis 配置自动同步已跳过（原文件未修改）：${error instanceof Error ? error.message : String(error)}`,
              "warning",
            );
          }
        }
        if (result.restartRequired) ctx.ui.notify("Metis 已安装全部 Pi SDK 补丁，请重启 Pi；/reload 无法替换当前 SDK。", "warning");
        if (result.launcherWarning) ctx.ui.notify(result.launcherWarning, "warning");
        if (result.cleanupWarning) ctx.ui.notify(result.cleanupWarning, "warning");
      }
    } catch (error) {
      ctx.ui.notify(`Metis SDK 安装异常：${error instanceof Error ? error.message : String(error)}`, "warning");
    }
  });
}
