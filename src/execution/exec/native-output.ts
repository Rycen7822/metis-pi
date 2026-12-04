import fs from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

// Matches delivery.rs. Absolute UTF-16 offsets within a segment are immutable.
const SEGMENT_CHARS = 1024 * 1024;

export interface NativeOutputView {
	startOffset: number;
	availableEndOffset: number;
	endOffset: number;
	/** In-memory tail after a disk failure, covering exactly the published range. */
	tail?: string;
}

export class NativeOutputDirectory {
	readonly directory: string;
	readonly max_chars: number;

	private constructor(directory: string, maxChars: number) {
		this.directory = directory;
		this.max_chars = maxChars;
	}

	static create(maxChars: number): NativeOutputDirectory | undefined {
		if (process.platform !== "linux" || !Number.isSafeInteger(maxChars)) return undefined;
		try {
			return new NativeOutputDirectory(fs.mkdtempSync(join(tmpdir(), "pi-exec-clean-")), maxChars);
		} catch (error) {
			// No native view has been published. The old chunk route can still capture output.
			if (error instanceof Error && "code" in error) return undefined;
			throw error;
		}
	}

	read(start: number, end: number): string {
		const bytes = Buffer.allocUnsafe((end - start) * 2);
		let read = 0;
		while (read < bytes.length) {
			const index = Math.floor(start / SEGMENT_CHARS);
			const offset = start % SEGMENT_CHARS;
			const count = Math.min((SEGMENT_CHARS - offset) * 2, bytes.length - read);
			const fd = fs.openSync(join(this.directory, String(index)), "r");
			try {
				for (let done = 0; done < count;) {
					const size = fs.readSync(fd, bytes, read + done, count - done, offset * 2 + done);
					if (size === 0) throw new Error("native exec output segment ended unexpectedly");
					done += size;
				}
			} finally {
				fs.closeSync(fd);
			}
			read += count;
			start += count / 2;
		}
		return bytes.toString("utf16le");
	}

	dispose(): void {
		fs.rmSync(this.directory, { recursive: true, force: true });
	}
}
