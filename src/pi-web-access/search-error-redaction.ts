import { redactCredential } from "./credential-source.ts";
import { SearchHttpError } from "./search-types.ts";

export function errorMessage(err: unknown): string {
	return err instanceof Error ? err.message : String(err);
}

export function redactSearchFailure(
	error: unknown,
	credential: string | null | undefined | readonly (string | null | undefined)[],
): { message: string; error: unknown } {
	const message = errorMessage(error);
	const redacted = typeof credential === "string" || credential == null
		? redactCredential(message, credential)
		: credential.reduce<string>((msg, secret) => redactCredential(msg, secret), message);
	// Keep the original thrown value unless its diagnostic exposes the credential.
	if (redacted === message) return { message, error };
	const safeError = error instanceof SearchHttpError
		? new SearchHttpError(error.status, redacted)
		: error instanceof TypeError
			? new TypeError(redacted)
			: new Error(redacted);
	if (error instanceof Error) safeError.name = error.name;
	return { message: redacted, error: safeError };
}
