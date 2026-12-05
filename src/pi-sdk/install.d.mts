export type SDKInstallation =
  | { status: "unmanaged"; restartRequired: false }
  | {
      status: "installed" | "current";
      restartRequired: boolean;
      packageDir: string;
      metisBin: string;
      metisHostEntry: string;
      patches: number;
      cleanupWarning?: string;
    };
export function ensureSDK(options?: {
  managedRoot?: string;
  runningPackageDir?: string;
  platform?: string;
  arch?: string;
}): Promise<SDKInstallation>;
