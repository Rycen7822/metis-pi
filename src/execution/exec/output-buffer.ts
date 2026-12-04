import type { ExecOutputArchive } from "./output-archive.ts";
import { NativeOutputDirectory, type NativeOutputView } from "./native-output.ts";
import fs from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const MAX_RESIDENT_CHARS = 1024 * 1024;
const MAX_FALLBACK_CHARS = 8 * MAX_RESIDENT_CHARS; // 16 MiB at two bytes per UTF-16 code unit.
const IO_CHUNK_CHARS = 64 * 1024;
let fallbackCharsInUse = 0;

const detach = (text: string) => Buffer.from(text, "utf16le").toString("utf16le");

/** A UTF-16 ring: retain the configured character budget without keeping it all on the heap. */
export class ExecOutputBuffer {
	startOffset = 0;
	endOffset = 0;
	private memory = "";
	private spool: { directory: string; fd: number } | undefined;
	private fallbackLength?: number;
	private fallbackOmitted = false;
	private failure: Error | undefined;
	private disposed = false;
	private readonly maxChars: number;
	private nativeView: Pick<NativeOutputView, "availableEndOffset" | "tail"> | undefined;
	readonly nativeDirectory: NativeOutputDirectory | undefined;

	readonly archive: ExecOutputArchive | undefined;
	constructor(maxChars: number, archive?: ExecOutputArchive, nativeDelivery = false) {
		this.archive = archive;
		this.maxChars = Math.max(1, Math.floor(maxChars));
		if (nativeDelivery) this.nativeDirectory = NativeOutputDirectory.create(this.maxChars);
	}

	get retainedEndOffset(): number {
		return this.nativeView?.availableEndOffset ?? this.endOffset;
	}

	get length(): number {
		return this.retainedEndOffset - this.startOffset;
	}

	adoptNativeView(view: NativeOutputView): void {
		const directory = this.nativeDirectory;
		if (!directory) throw new Error("Unexpected native exec output view");
		let { startOffset, availableEndOffset } = view;
		const { endOffset, tail } = view;
		if (
			![startOffset, availableEndOffset, endOffset].every(Number.isSafeInteger)
			|| startOffset < 0 || startOffset > availableEndOffset || availableEndOffset > endOffset
			|| endOffset < this.endOffset || availableEndOffset - startOffset > this.maxChars
			|| (tail !== undefined && (typeof tail !== "string" || tail.length !== endOffset - startOffset || availableEndOffset !== endOffset))
		) throw new Error("Invalid native exec output range");
		this.endOffset = endOffset;
		if (this.failure) return;
		this.nativeView = view;
		if (tail === undefined) {
			try {
				// The producer pins the segment containing the unaligned boundary.
				if (startOffset > 0 && startOffset < availableEndOffset && /[\uDC00-\uDFFF]/.test(directory.read(startOffset, startOffset + 1))) {
					startOffset++;
				}
				if (availableEndOffset < endOffset && startOffset < availableEndOffset
					&& /[\uD800-\uDBFF]/.test(directory.read(availableEndOffset - 1, availableEndOffset))) {
					availableEndOffset--;
				}
			} catch (error) {
				this.fail(error);
				return;
			}
			this.nativeView = { availableEndOffset };
		}
		this.closeSpool();
		this.setMemory("");
		this.fallbackOmitted = false;
		this.startOffset = startOffset;
	}

	get fallbackStartOffset(): number | undefined {
		return this.fallbackOmitted || this.nativeView?.tail !== undefined ? this.startOffset : undefined;
	}

	append(text: string): void {
		if (this.disposed || this.failure || this.nativeView || text.length === 0) return;
		const end = this.endOffset + text.length;
		const start = Math.max(this.startOffset, end - this.maxChars);
		if (!this.spool && this.fallbackLength === undefined && end - start > MAX_RESIDENT_CHARS) this.openSpool();
		if (!this.spool) { this.appendResident(text, start, end); return; }
		try {
			this.writeRing(text.slice(Math.max(0, start - this.endOffset)), Math.max(start, this.endOffset));
		} catch {
			this.fallbackLength = 0;
			try { this.appendResident(text, start, end); }
			finally { this.closeSpool(); }
			return;
		}
		this.startOffset = start;
		this.endOffset = end;
		if (start === 0) return;
		try { if (/[\uDC00-\uDFFF]/.test(this.readRange(start, start + 1))) this.startOffset++; }
		catch (error) { this.fail(error); }
	}

	private appendResident(text: string, diskStart: number, end: number): void {
		let start = diskStart;
		if (this.fallbackLength !== undefined) {
			const available = MAX_FALLBACK_CHARS - fallbackCharsInUse + this.fallbackLength;
			start = Math.max(start, end - Math.min(MAX_RESIDENT_CHARS, available));
		}
		let previous = "";
		if (start < this.endOffset) {
			// Even after a partial ring write, the bounded range above diskStart is intact.
			if (this.spool) {
				try { previous = this.readRange(start, this.endOffset); }
				catch { start = this.endOffset; }
			} else previous = this.memory.slice(start - this.startOffset);
		}
		let memory = previous + text.slice(Math.max(0, start - this.endOffset));
		if (start > 0 && /^[\uDC00-\uDFFF]/.test(memory)) { start++; memory = memory.slice(1); }
		this.fallbackOmitted ||= this.fallbackLength !== undefined && start > diskStart;
		this.setMemory(start > this.startOffset ? detach(memory) : memory);
		this.startOffset = start;
		this.endOffset = end;
	}

	private setMemory(text: string): void {
		if (this.fallbackLength !== undefined) {
			fallbackCharsInUse += text.length - this.fallbackLength;
			this.fallbackLength = text.length;
		}
		this.memory = text;
	}

	/** String.slice semantics, but only the requested range is materialized. */
	slice(start = 0, end = this.length): string {
		if (this.failure) throw this.failure;
		const relative = (offset: number) => {
			const integer = Math.trunc(offset) || 0;
			return integer < 0 ? Math.max(0, this.length + integer) : Math.min(this.length, integer);
		};
		const from = relative(start);
		const to = Math.max(from, relative(end));
		try {
			return this.readRange(this.startOffset + from, this.startOffset + to);
		} catch (error) {
			this.fail(error);
			throw this.failure;
		}
	}

	dispose(): void {
		this.disposed = true;
		this.archive?.close();
		this.nativeView = undefined;
		this.setMemory("");
		try { this.closeSpool(); }
		finally { this.nativeDirectory?.dispose(); }
	}

	private openSpool(): void {
		let directory: string | undefined;
		try {
			directory = fs.mkdtempSync(join(tmpdir(), "pi-exec-output-"));
			this.spool = { directory, fd: fs.openSync(join(directory, "output"), "wx+", 0o600) };
			this.writeRing(this.memory, this.startOffset);
			this.memory = "";
		} catch {
			if (this.spool) this.closeSpool();
			else if (directory) fs.rmSync(directory, { recursive: true, force: true });
			this.fallbackLength = 0;
		}
	}

	private writeRing(text: string, offset: number): void {
		const fd = this.spool!.fd;
		for (let written = 0; written < text.length;) {
			const position = (offset + written) % this.maxChars;
			const count = Math.min(text.length - written, this.maxChars - position, IO_CHUNK_CHARS);
			const bytes = Buffer.from(text.slice(written, written + count), "utf16le");
			for (let done = 0; done < bytes.length;) {
				const size = fs.writeSync(fd, bytes, done, bytes.length - done, position * 2 + done);
				if (size === 0) throw new Error("exec output spool write made no progress");
				done += size;
			}
			written += count;
		}
	}

	private readRange(start: number, end: number): string {
		const tail = this.nativeView?.tail;
		if (tail !== undefined) return detach(tail.slice(start - this.startOffset, end - this.startOffset));
		if (this.nativeView && this.nativeDirectory) return this.nativeDirectory.read(start, end);
		if (!this.spool) {
			const text = this.memory.slice(start - this.startOffset, end - this.startOffset);
			// Detach small results/replay tails from a potentially large backing string.
			return detach(text);
		}
		const bytes = Buffer.allocUnsafe((end - start) * 2);
		for (let read = 0; read < bytes.length;) {
			const position = (start * 2 + read) % (this.maxChars * 2);
			const count = Math.min(bytes.length - read, this.maxChars * 2 - position);
			const size = fs.readSync(this.spool.fd, bytes, read, count, position);
			if (size === 0) throw new Error("exec output spool ended unexpectedly");
			read += size;
		}
		return bytes.toString("utf16le");
	}

	private fail(error: unknown): void {
		this.failure ??= new Error("Cannot recover exec output from its temporary spool", { cause: error });
		this.setMemory("");
		this.closeSpool();
		if (this.nativeView) this.nativeDirectory?.dispose();
	}

	private closeSpool(): void {
		const spool = this.spool;
		if (!spool) return;
		this.spool = undefined;
		try {
			fs.closeSync(spool.fd);
		} finally {
			fs.rmSync(spool.directory, { recursive: true, force: true });
		}
	}
}
