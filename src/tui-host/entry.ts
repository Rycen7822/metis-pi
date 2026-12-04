import { NativeHostServer, type NativeHostServerOptions } from "./host-server.ts";
import { NativeHostTransport } from "./transport.ts";

export * from "./history-view.ts";
export * from "./host-server.ts";
export * from "./metis-bridges/index.ts";
export * from "./native-ui-context.ts";
export * from "./protocol-types.ts";
export * from "./transport.ts";

export interface NativeHostCliArgs {
	endpoint: string;
	release: string;
	watchStdinLease: boolean;
	piArgs: string[];
}

export function parseNativeHostArgs(argv: readonly string[]): NativeHostCliArgs {
	let endpoint = "";
	let release = "0.0.0";
	let watchStdinLease = true;
	const piArgs: string[] = [];

	for (let i = 0; i < argv.length; i++) {
		const arg = argv[i]!;
		if (arg === "--") {
			piArgs.push(...argv.slice(i + 1));
			break;
		}
		if ((arg === "--socket" || arg === "--pipe" || arg === "--endpoint") && i + 1 < argv.length) {
			endpoint = argv[++i]!;
		} else if (arg === "--release" && i + 1 < argv.length) {
			release = argv[++i]!;
		} else if (arg === "--no-stdin-lease") {
			watchStdinLease = false;
		} else {
			piArgs.push(arg);
		}
	}

	if (!endpoint) {
		throw new Error("Native host requires --socket <path> or --pipe <name>");
	}
	return { endpoint, release, watchStdinLease, piArgs };
}

export async function startNativeHost(
	cliArgs: NativeHostCliArgs,
	bootstrap: NativeHostServerOptions["bootstrap"],
): Promise<{ transport: NativeHostTransport; server: NativeHostServer; endpoint: string }> {
	const transport = new NativeHostTransport({
		stdinLease: cliArgs.watchStdinLease ? process.stdin : null,
	});
	const server = new NativeHostServer({
		release: cliArgs.release,
		transport,
		bootstrap,
	});
	const endpoint = await transport.listen(cliArgs.endpoint);
	return { transport, server, endpoint };
}
