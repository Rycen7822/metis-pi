export interface NativeResolveOptions {
	platform?: NodeJS.Platform | undefined;
	arch?: string | undefined;
	fromUrl?: string | URL | undefined;
	executable?: boolean | undefined;
}

export function nativePlatformKey(platform?: NodeJS.Platform, arch?: string): string | undefined;
export function nativePackageName(platform?: NodeJS.Platform, arch?: string): string | undefined;
export function nativeExeName(stem: string, platform?: NodeJS.Platform): string;
export function resolveNativePackageRoot(options?: Omit<NativeResolveOptions, "executable">): string | undefined;
export function resolveNativeBinary(stemOrFile: string, options?: NativeResolveOptions): string | undefined;
export function resolveNativeManifestPath(options?: Omit<NativeResolveOptions, "executable">): string | undefined;
