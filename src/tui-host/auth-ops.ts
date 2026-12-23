import { randomUUID } from "node:crypto";
import type { NativeExtensionUIContext } from "./native-ui-context.ts";

export interface PiAuthPrompt {
	type: "text" | "secret" | "select" | "manual_code";
	message: string;
	placeholder?: string;
	options?: readonly { id: string; label: string; description?: string }[];
	default?: string;
	signal?: AbortSignal;
}

export type PiAuthEvent =
	| { type: "info"; message: string }
	| { type: "auth_url"; url: string; instructions?: string }
	| { type: "device_code"; userCode: string; verificationUri: string }
	| { type: "progress"; message: string };

export interface PiProviderLike {
	readonly id: string;
	readonly name: string;
	readonly auth?: {
		readonly apiKey?: { readonly name?: string; login?: unknown };
		readonly oauth?: { readonly name?: string; readonly loginLabel?: string; readonly signedInLabel?: string };
	};
}

export interface PiCredentialInfoLike {
	providerId: string;
	type: "api_key" | "oauth";
}

export interface PiAuthRuntimeLike {
	ensureAllBuiltinsLoaded?(): Promise<void>;
	getProviders?(): readonly PiProviderLike[];
	getProvider?(providerId: string): PiProviderLike | undefined;
	hasConfiguredAuth?(providerId: string): boolean;
	listCredentials?(options?: { signal?: AbortSignal }): Promise<readonly PiCredentialInfoLike[]>;
	login?(
		providerId: string,
		type: "api_key" | "oauth",
		interaction: {
			signal: AbortSignal;
			prompt(prompt: PiAuthPrompt): Promise<string>;
			notify(event: PiAuthEvent): void;
		},
		options?: { getDeviceId?: () => string },
	): Promise<unknown>;
	logout?(providerId: string, options?: { signal?: AbortSignal }): Promise<void>;
	refresh?(options?: { providers?: readonly string[]; signal?: AbortSignal }): Promise<unknown>;
	getAvailableSnapshot?(): readonly { provider: string; id: string; name?: string }[];
}

export interface AuthStepResult {
	done: boolean;
	cancelled?: boolean;
	loginId?: string;
	provider: string;
	mode?: "api_key" | "oauth" | "device_code";
	prompt?: string;
	authUrl?: string;
	instructions?: string;
	userCode?: string;
	verificationUrl?: string;
	status?: string;
	model?: unknown;
}

interface PendingPrompt {
	resolve(value: string): void;
	reject(error: Error): void;
}

interface PendingLoginTx {
	readonly loginId: string;
	readonly providerId: string;
	readonly providerName: string;
	readonly abortController: AbortController;
	pendingPrompt?: PendingPrompt;
	waiter?: (step: AuthStepResult | Error) => void;
	queuedStep?: AuthStepResult | Error;
	lastAuthUrl?: string;
	settled: boolean;
}

export interface NativeAuthControllerDeps {
	getModelRuntime: () => PiAuthRuntimeLike | undefined;
	getUiContext: () => NativeExtensionUIContext | undefined;
	getDeviceId?: () => string;
	onAuthenticated?: (providerId: string) => Promise<unknown>;
	onAsyncFinish?: (loginId: string, ok: boolean, result?: AuthStepResult, error?: string) => void;
}

function isInteractiveProvider(provider: PiProviderLike): boolean {
	return Boolean(provider.auth?.oauth || typeof provider.auth?.apiKey?.login === "function");
}

function deliverStep(tx: PendingLoginTx, step: AuthStepResult | Error): void {
	if (tx.waiter) {
		const wake = tx.waiter;
		tx.waiter = undefined;
		wake(step);
	} else {
		tx.queuedStep = step;
	}
}

function waitForNextStep(tx: PendingLoginTx): Promise<AuthStepResult> {
	if (tx.queuedStep !== undefined) {
		const next = tx.queuedStep;
		tx.queuedStep = undefined;
		return next instanceof Error ? Promise.reject(next) : Promise.resolve(next);
	}
	return new Promise<AuthStepResult>((resolve, reject) => {
		tx.waiter = (step) => {
			if (step instanceof Error) reject(step);
			else resolve(step);
		};
	});
}

export class NativeAuthController {
	private readonly deps: NativeAuthControllerDeps;
	private readonly pending = new Map<string, PendingLoginTx>();

	constructor(deps: NativeAuthControllerDeps) {
		this.deps = deps;
	}

	async listProviders(): Promise<{
		providers: Array<{
			id: string;
			provider: string;
			name: string;
			loginLabel?: string;
			signedInLabel?: string;
			hasOAuth: boolean;
			hasApiKey: boolean;
			configured: boolean;
		}>;
	}> {
		const runtime = this.deps.getModelRuntime();
		await runtime?.ensureAllBuiltinsLoaded?.();
		const all = runtime?.getProviders?.() ?? [];
		const providers = all.filter(isInteractiveProvider).map((p) => ({
			id: p.id,
			provider: p.id,
			name: p.name,
			...(p.auth?.oauth?.loginLabel ? { loginLabel: p.auth.oauth.loginLabel } : {}),
			...(p.auth?.oauth?.signedInLabel ? { signedInLabel: p.auth.oauth.signedInLabel } : {}),
			hasOAuth: Boolean(p.auth?.oauth),
			hasApiKey: typeof p.auth?.apiKey?.login === "function",
			configured: Boolean(runtime?.hasConfiguredAuth?.(p.id)),
		}));
		return { providers };
	}

	async listCredentials(): Promise<{ credentials: Array<{ provider: string; kind: string; label: string }> }> {
		const runtime = this.deps.getModelRuntime();
		if (!runtime?.listCredentials) return { credentials: [] };
		const creds = await runtime.listCredentials({ signal: AbortSignal.timeout(15_000) });
		return {
			credentials: creds.map((c) => ({
				provider: c.providerId,
				kind: c.type,
				label: c.type === "oauth" ? "OAuth" : "API key",
			})),
		};
	}

	async logout(providerId: string): Promise<{ loggedOut: true; provider: string }> {
		const runtime = this.deps.getModelRuntime();
		if (!runtime?.logout) throw new Error("Provider logout is unavailable in this runtime");
		await runtime.logout(providerId, { signal: AbortSignal.timeout(15_000) });
		return { loggedOut: true, provider: providerId };
	}

	async loginBegin(providerArg: string): Promise<AuthStepResult> {
		const runtime = this.deps.getModelRuntime();
		if (!runtime?.login) throw new Error("Interactive login is unavailable in this runtime");
		await runtime.ensureAllBuiltinsLoaded?.();
		const provider = this.findProvider(runtime, providerArg);
		if (!provider) throw new Error(`Unknown provider: ${providerArg}`);

		const hasOAuth = Boolean(provider.auth?.oauth);
		const hasApiKey = typeof provider.auth?.apiKey?.login === "function";
		if (!hasOAuth && !hasApiKey) {
			throw new Error(`${provider.name} is configured outside interactive login (use environment or config)`);
		}

		let authType: "api_key" | "oauth" = hasApiKey ? "api_key" : "oauth";
		const ui = this.deps.getUiContext();
		if (hasOAuth && hasApiKey && ui) {
			const oauthLabel = provider.auth?.oauth?.loginLabel || provider.auth?.oauth?.name || "OAuth";
			const apiKeyLabel = provider.auth?.apiKey?.name || "API key";
			const picked = await ui.select(`Log in to ${provider.name}`, [oauthLabel, apiKeyLabel]);
			if (!picked) return { done: true, cancelled: true, provider: provider.id };
			authType = picked === oauthLabel ? "oauth" : "api_key";
		}

		const loginId = `login-${randomUUID().slice(0, 8)}`;
		const abortController = new AbortController();
		const tx: PendingLoginTx = {
			loginId,
			providerId: provider.id,
			providerName: provider.name,
			abortController,
			settled: false,
		};
		this.pending.set(loginId, tx);

		const promptHandler = async (authPrompt: PiAuthPrompt): Promise<string> => {
			if (authPrompt.type === "select" && authPrompt.options && authPrompt.options.length > 0 && ui) {
				const options = authPrompt.default
					? [...authPrompt.options].sort((a, b) => (a.id === authPrompt.default ? -1 : b.id === authPrompt.default ? 1 : 0))
					: authPrompt.options;
				const labels = options.map((o) => o.label);
				const chosen = await ui.select(authPrompt.message, labels, { signal: abortController.signal });
				if (abortController.signal.aborted) throw new Error("Login cancelled");
				const match = chosen ? options.find((o) => o.label === chosen) : undefined;
				if (!match) throw new Error("Login cancelled");
				return match.id;
			}
			return new Promise<string>((resolve, reject) => {
				const onAbort = () => {
					tx.pendingPrompt = undefined;
					reject(new Error("Login cancelled"));
				};
				const cleanup = () => {
					authPrompt.signal?.removeEventListener("abort", onAbort);
					abortController.signal.removeEventListener("abort", onAbort);
				};
				if (authPrompt.signal?.aborted || abortController.signal.aborted) {
					reject(new Error("Login cancelled"));
					return;
				}
				authPrompt.signal?.addEventListener("abort", onAbort, { once: true });
				abortController.signal.addEventListener("abort", onAbort, { once: true });
				tx.pendingPrompt = {
					resolve: (val) => {
						cleanup();
						resolve(val);
					},
					reject: (err) => {
						cleanup();
						reject(err);
					},
				};
				const isOAuthCode = authPrompt.type === "manual_code" || Boolean(tx.lastAuthUrl);
				deliverStep(tx, {
					done: false,
					loginId,
					provider: provider.id,
					mode: isOAuthCode ? "oauth" : "api_key",
					prompt: authPrompt.message,
					...(tx.lastAuthUrl ? { authUrl: tx.lastAuthUrl } : {}),
					...(isOAuthCode ? { instructions: authPrompt.message } : {}),
				});
			});
		};

		const notifyHandler = (event: PiAuthEvent): void => {
			if (event.type === "auth_url") {
				tx.lastAuthUrl = event.url;
				setTimeout(() => {
					if (!tx.settled && tx.waiter && !tx.pendingPrompt) {
						deliverStep(tx, {
							done: false,
							loginId,
							provider: provider.id,
							mode: "oauth",
							authUrl: event.url,
							instructions: event.instructions ?? "Complete login in your browser...",
						});
					}
				}, 25);
			} else if (event.type === "device_code") {
				deliverStep(tx, {
					done: false,
					loginId,
					provider: provider.id,
					mode: "device_code",
					userCode: event.userCode,
					verificationUrl: event.verificationUri,
					status: "Waiting for authorization...",
				});
			} else if (event.type === "info" || event.type === "progress") {
				ui?.notify(event.message, "info");
			}
		};

		void runtime
			.login(
				provider.id,
				authType,
				{ signal: abortController.signal, prompt: promptHandler, notify: notifyHandler },
				this.deps.getDeviceId ? { getDeviceId: this.deps.getDeviceId } : undefined,
			)
			.then(async () => {
				tx.settled = true;
				this.pending.delete(loginId);
				if (abortController.signal.aborted) {
					if (tx.waiter) {
						deliverStep(tx, { done: true, cancelled: true, loginId, provider: provider.id });
					}
					return;
				}
				const model = await this.deps.onAuthenticated?.(provider.id);
				if (abortController.signal.aborted) return;
				const signedInMessage =
					authType === "oauth"
						? (provider.auth?.oauth?.signedInLabel ?? `Logged in to ${provider.name}`)
						: `Saved API key for ${provider.name}`;
				const finalStep: AuthStepResult = {
					done: true,
					loginId,
					provider: provider.id,
					status: signedInMessage,
					...(model ? { model } : {}),
				};
				if (tx.waiter) {
					deliverStep(tx, finalStep);
				} else if (this.deps.onAsyncFinish) {
					this.deps.onAsyncFinish(loginId, true, finalStep);
				} else {
					ui?.notify(signedInMessage, "info");
				}
			})
			.catch((error: unknown) => {
				tx.settled = true;
				this.pending.delete(loginId);
				const err = error instanceof Error ? error : new Error(String(error));
				if (tx.waiter) {
					deliverStep(tx, err);
				} else if (!abortController.signal.aborted) {
					if (this.deps.onAsyncFinish) {
						this.deps.onAsyncFinish(loginId, false, undefined, err.message);
					} else {
						ui?.notify(`Login failed for ${provider.name}: ${err.message}`, "error");
					}
				}
			});

		return waitForNextStep(tx);
	}

	async loginReply(loginId: string, value: string | undefined, cancelled: boolean): Promise<AuthStepResult> {
		const tx = this.pending.get(loginId);
		if (!tx) throw new Error(`No active login session: ${loginId}`);
		if (cancelled) {
			this.loginCancel(loginId);
			return { done: true, cancelled: true, loginId, provider: tx.providerId };
		}
		if (!tx.pendingPrompt) {
			throw new Error("Login session is not waiting for input");
		}
		const pendingPrompt = tx.pendingPrompt;
		tx.pendingPrompt = undefined;
		tx.queuedStep = undefined;
		const nextStep = waitForNextStep(tx);
		pendingPrompt.resolve(value ?? "");
		return nextStep;
	}

	loginCancel(loginId: string): { cancelled: boolean } {
		const tx = this.pending.get(loginId);
		if (!tx) return { cancelled: false };
		this.pending.delete(loginId);
		tx.settled = true;
		tx.abortController.abort();
		tx.pendingPrompt?.reject(new Error("Login cancelled"));
		tx.pendingPrompt = undefined;
		if (tx.waiter) {
			deliverStep(tx, { done: true, cancelled: true, loginId, provider: tx.providerId });
		}
		return { cancelled: true };
	}

	dispose(): void {
		for (const loginId of [...this.pending.keys()]) {
			this.loginCancel(loginId);
		}
	}

	private findProvider(runtime: PiAuthRuntimeLike, query: string): PiProviderLike | undefined {
		const direct = runtime.getProvider?.(query);
		if (direct) return direct;
		const lower = query.trim().toLowerCase();
		const providers = runtime.getProviders?.() ?? [];
		return (
			providers.find((p) => p.id.toLowerCase() === lower || p.name.toLowerCase() === lower) ??
			providers.find((p) => p.id.toLowerCase().startsWith(lower) || p.name.toLowerCase().startsWith(lower)) ??
			providers.find((p) => p.id.toLowerCase().includes(lower) || p.name.toLowerCase().includes(lower))
		);
	}
}
