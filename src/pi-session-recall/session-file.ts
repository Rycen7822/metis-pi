import { createReadStream } from "node:fs";
import { getSessionStoreBridge, isSqliteSessionPath } from "../session-store/index.ts";

/** Streams JSONL records without repeatedly flattening a growing long-line string. */
export async function* readSessionLines(path: string, signal?: AbortSignal): AsyncGenerator<string> {
	signal?.throwIfAborted();
	if (isSqliteSessionPath(path)) {
		const bridge = getSessionStoreBridge();
		if (!bridge) throw new Error(`Native SQLite session bridge unavailable for ${path}`);
		const handle = bridge.open({ path, readOnly: true, skipQuickCheck: true });
		try {
			const header = bridge.getHeader(handle);
			if (header) yield header;
			const rows = bridge.readMetaAll(handle);
			const batchSize = 256;
			for (let i = 0; i < rows.length; i += batchSize) {
				signal?.throwIfAborted();
				const seqs = rows.slice(i, i + batchSize).map(r => r.seq);
				for (const line of bridge.readEntriesBySeqs(handle, seqs, false)) {
					if (line) yield line;
				}
			}
			signal?.throwIfAborted();
		} finally {
			bridge.close(handle, false);
		}
		return;
	}
	const stream = createReadStream(path, { encoding: "utf8", signal });
	const closed = new Promise<void>(resolve => stream.once("close", resolve));
	let parts: string[] = [];
	try {
		for await (const chunk of stream) {
			signal?.throwIfAborted();
			let start = 0;
			let end = chunk.indexOf("\n");
			while (end >= 0) {
				signal?.throwIfAborted();
				parts.push(chunk.slice(start, end));
				yield parts.join("").replace(/\r$/, "");
				parts = [];
				start = end + 1;
				end = chunk.indexOf("\n", start);
			}
			if (start < chunk.length) parts.push(chunk.slice(start));
		}
		if (parts.length) yield parts.join("").replace(/\r$/, "");
		signal?.throwIfAborted();
	} finally {
		stream.destroy();
		await closed;
	}
}
