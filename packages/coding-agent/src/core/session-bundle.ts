import { createHash, randomUUID } from "node:crypto";
import { createReadStream, createWriteStream, existsSync, realpathSync, statSync } from "node:fs";
import { cp, lstat, mkdir, open, readdir, readFile, rename, rm, stat, writeFile } from "node:fs/promises";
import { homedir } from "node:os";
import { basename, dirname, join, resolve, sep } from "node:path";
import { finished } from "node:stream/promises";
import { createGunzip, createGzip } from "node:zlib";
import { expandTildePath, getAgentDir, VERSION } from "../config.js";
import { type RlmLedgerEdge, RlmSpawnLedger, rlmLedgerPath } from "../modes/daemon/rlm-ledger.js";
import type { RlmSubagentDisplayEntry } from "../modes/daemon/rlm-subagent-display.js";
import { SESSION_SCHEDULED_JOBS_FILENAME } from "./cron-jobs.js";
import { SEMANTIC_EDGES_LEDGER_FILENAME } from "./semantic-edges.js";
import { SessionImportFileNotFoundError } from "./session-import-errors.js";
import { canonicalSessionPath } from "./session-lease.js";
import {
	createSessionId,
	type FileEntry,
	getDefaultSessionDir,
	getSessionArtifactPath,
	getSessionArtifactPathForFile,
	type ModelChangeEntry,
	parseSessionEntries,
	type SessionHeader,
	type SessionInfoEntry,
	SessionManager,
	type SessionMessageEntry,
} from "./session-manager.js";

export const SESSION_BUNDLE_FORMAT_VERSION = 1 as const;
export const SESSION_BUNDLE_EXTENSION = ".prime-session";

export interface SessionBundleSubagentEdge {
	childId: string;
	parentSessionId: string;
	childSessionId: string;
	depth: number;
	name?: string;
	relativeDir: string;
	relativeFile: string;
}

export interface SessionBundleFileEntry {
	path: string;
	size: number;
	sha256: string;
}

export interface SessionBundleManifest {
	formatVersion: 1;
	exportedAt: string;
	appVersion: string;
	sourcePlatform: string;
	rootSessionId: string;
	sessionName?: string;
	originalCwd: string;
	lastModel?: { provider: string; modelId: string };
	includesKernelState: boolean;
	includesSubagents: boolean;
	subagentEdges: SessionBundleSubagentEdge[];
	files: SessionBundleFileEntry[];
}

export interface ExportSessionBundleOptions {
	sessionPath: string;
	outputPath?: string;
	/** Base directory used when outputPath is omitted (defaults to process.cwd()). */
	defaultOutputDir?: string;
	includeKernelState?: boolean;
	includeSubagents?: boolean;
}

export interface ExportSessionBundleResult {
	outputPath: string;
	rootSessionId: string;
	sessionName?: string;
	fileCount: number;
	totalBytes: number;
	subagentCount: number;
	includesKernelState: boolean;
	warnings: string[];
}

export interface ImportSessionBundleOptions {
	inputPath: string;
	agentDir?: string;
	sessionDir?: string;
	cwdOverride?: string;
	nameOverride?: string;
	idPolicy?: "remap" | "preserve";
	includeKernelState?: boolean;
}

export interface ImportSessionBundleResult {
	sessionId: string;
	sessionPath: string;
	cwd: string;
	sessionName?: string;
	subagentCount: number;
	restoredKernelState: boolean;
	warnings: string[];
}

export interface TarExtractLimits {
	maxEntries?: number;
	maxFileBytes?: number;
	maxTotalBytes?: number;
}

export interface TarWriteEntry {
	archivePath: string;
	content?: Buffer;
	sourcePath?: string;
	size?: number;
	expectedSha256?: string;
	mtime?: Date;
}

export interface ExtractedTarFile {
	path: string;
	size: number;
	sha256: string;
	diskPath: string;
}

const TAR_BLOCK_SIZE = 512;
const TAR_EOF_BLOCKS = Buffer.alloc(TAR_BLOCK_SIZE * 2);
const DEFAULT_MAX_ARCHIVE_ENTRIES = 10_000;
const DEFAULT_MAX_ARCHIVE_FILE_BYTES = 512 * 1024 * 1024;
const DEFAULT_MAX_ARCHIVE_TOTAL_BYTES = 1024 * 1024 * 1024;
const MAX_PAX_HEADER_BYTES = 1024 * 1024;
const MAX_CONSECUTIVE_PAX_HEADERS = 16;

const GZIP_MAGIC_0 = 0x1f;
const GZIP_MAGIC_1 = 0x8b;

const KERNEL_STATE_FILENAMES = new Set(["kernel-state.dill", "kernel-state.json"]);
const EXCLUDED_ARTIFACT_FILENAMES = new Set(["kernel-stderr.log", "rlm-subagents.jsonl"]);
const RLM_SUBAGENT_DISPLAY_FILENAME = "rlm-subagent.json";
const HARNESS_DIR_NAME = "harness";
const HARNESS_STATE_FILENAME = "harness_state.json";
const SAFE_ID_PATTERN = /^[A-Za-z0-9._-]+$/;

/**
 * Detect whether a file path is a session bundle archive rather than a raw JSONL transcript.
 */
export async function isSessionBundleFile(filePath: string): Promise<boolean> {
	const lower = filePath.toLowerCase();
	if (lower.endsWith(SESSION_BUNDLE_EXTENSION) || lower.endsWith(".tar.gz") || lower.endsWith(".tgz")) {
		return true;
	}
	let handle: Awaited<ReturnType<typeof open>> | undefined;
	try {
		handle = await open(filePath, "r");
		const header = Buffer.alloc(2);
		const { bytesRead } = await handle.read(header, 0, 2, 0);
		return bytesRead >= 2 && header[0] === GZIP_MAGIC_0 && header[1] === GZIP_MAGIC_1;
	} catch {
		return false;
	} finally {
		await handle?.close().catch(() => {});
	}
}

// =============================================================================
// POSIX USTAR + PAX Tar.Gz Implementation (Zero External Dependencies)
// =============================================================================

export function validateArchiveEntryPath(rawPath: string, isDirectory: boolean): string {
	if (typeof rawPath !== "string") {
		throw new Error("Invalid archive entry path: expected string");
	}
	if (/[\x00-\x1f\x7f]/.test(rawPath)) {
		throw new Error(`Unsafe archive entry path contains control characters: ${JSON.stringify(rawPath)}`);
	}
	if (rawPath.includes("\\")) {
		throw new Error(`Unsafe archive entry path contains backslash: ${rawPath}`);
	}
	if (/^[A-Za-z]:/.test(rawPath)) {
		throw new Error(`Unsafe archive entry path contains Windows drive prefix: ${rawPath}`);
	}
	if (rawPath.startsWith("/")) {
		throw new Error(`Unsafe archive entry path is absolute: ${rawPath}`);
	}

	let normalized = rawPath;
	if (isDirectory) {
		while (normalized.endsWith("/")) {
			normalized = normalized.slice(0, -1);
		}
		if (normalized === "" || normalized === ".") {
			return "";
		}
	} else {
		if (normalized === "" || normalized.endsWith("/")) {
			throw new Error(`Unsafe regular file archive path: ${rawPath}`);
		}
	}

	const segments = normalized.split("/");
	for (const segment of segments) {
		if (segment === "" || segment === "." || segment === "..") {
			throw new Error(`Unsafe archive entry path contains disallowed segment: ${rawPath}`);
		}
	}
	return segments.join("/");
}

function formatOctalField(value: number, width: number): string {
	const digits = width - 1;
	const octal = Math.max(0, Math.floor(value)).toString(8);
	if (octal.length > digits) {
		return "0".repeat(digits);
	}
	return octal.padStart(digits, "0");
}

function writeAsciiField(target: Buffer, offset: number, length: number, value: string): void {
	const bytes = Buffer.from(value, "ascii");
	bytes.copy(target, offset, 0, Math.min(bytes.length, length));
}

function formatPaxRecord(key: string, value: string): Buffer {
	const payload = Buffer.from(` ${key}=${value}\n`, "utf8");
	let totalLen = payload.length + 1;
	while (true) {
		const digits = String(totalLen).length;
		const nextLen = digits + payload.length;
		if (nextLen === totalLen) {
			return Buffer.concat([Buffer.from(String(totalLen), "ascii"), payload]);
		}
		totalLen = nextLen;
	}
}

function makeAsciiFallbackName(archivePath: string): string {
	const ascii = archivePath.replace(/[^\x20-\x7e]/g, "_").replace(/^\/+/, "");
	if (ascii.length <= 100) return ascii || "entry";
	const base = basename(ascii).slice(0, 60);
	const hash = createHash("sha256").update(archivePath).digest("hex").slice(0, 12);
	return `${hash}_${base}`.slice(0, 100);
}

function buildUstarHeader(options: {
	name: string;
	mode: number;
	size: number;
	mtimeSeconds: number;
	typeflag: string;
}): Buffer {
	const header = Buffer.alloc(TAR_BLOCK_SIZE, 0);
	writeAsciiField(header, 0, 100, options.name);
	writeAsciiField(header, 100, 8, `${formatOctalField(options.mode, 8)}\0`);
	writeAsciiField(header, 108, 8, "0000000\0");
	writeAsciiField(header, 116, 8, "0000000\0");
	const sizeOctal = options.size <= 0o77777777777 ? `${formatOctalField(options.size, 12)}\0` : "00000000000\0";
	writeAsciiField(header, 124, 12, sizeOctal);
	writeAsciiField(header, 136, 12, `${formatOctalField(options.mtimeSeconds, 12)}\0`);
	// Fill checksum field with spaces prior to calculating checksum
	header.fill(0x20, 148, 156);
	header[156] = options.typeflag.charCodeAt(0);
	writeAsciiField(header, 257, 6, "ustar\0");
	writeAsciiField(header, 263, 2, "00");
	writeAsciiField(header, 329, 8, "0000000\0");
	writeAsciiField(header, 337, 8, "0000000\0");

	let sum = 0;
	for (let i = 0; i < TAR_BLOCK_SIZE; i++) {
		sum += header[i]!;
	}
	const checksumStr = `${sum.toString(8).padStart(6, "0")}\0 `;
	writeAsciiField(header, 148, 8, checksumStr);
	return header;
}

function needsPaxHeader(archivePath: string, size: number): boolean {
	if (Buffer.byteLength(archivePath, "utf8") > 100) return true;
	if (/[^\x20-\x7e]/.test(archivePath)) return true;
	if (size > 0o77777777777) return true;
	return false;
}

async function writeChunkWithBackpressure(stream: NodeJS.WritableStream, chunk: Buffer): Promise<void> {
	if (chunk.length === 0) return;
	if (!stream.write(chunk)) {
		await new Promise<void>((resolveWrite, rejectWrite) => {
			const onDrain = () => {
				cleanup();
				resolveWrite();
			};
			const onError = (err: Error) => {
				cleanup();
				rejectWrite(err);
			};
			const onClose = () => {
				cleanup();
				rejectWrite(new Error("Archive output stream closed unexpectedly"));
			};
			const cleanup = () => {
				stream.off("drain", onDrain);
				stream.off("error", onError);
				stream.off("close", onClose);
			};
			stream.on("drain", onDrain);
			stream.on("error", onError);
			stream.on("close", onClose);
		});
	}
}

export async function createTarGzArchive(outputPath: string, entries: readonly TarWriteEntry[]): Promise<void> {
	const resolvedOutput = resolve(outputPath);
	await mkdir(dirname(resolvedOutput), { recursive: true });
	const tempPath = join(dirname(resolvedOutput), `.${basename(resolvedOutput)}.tmp-${randomUUID()}`);

	const gzip = createGzip({ level: 6 });
	const fileOut = createWriteStream(tempPath, { mode: 0o600 });
	fileOut.on("error", (err) => {
		gzip.destroy(err);
	});
	gzip.pipe(fileOut);

	const outFinished = finished(fileOut);
	outFinished.catch(() => {});
	const gzipError = new Promise<never>((_, reject) => {
		gzip.once("error", reject);
	});
	gzipError.catch(() => {});

	try {
		for (const entry of entries) {
			const validPath = validateArchiveEntryPath(entry.archivePath, false);
			const mtimeSeconds = Math.floor((entry.mtime?.getTime() ?? Date.now()) / 1000);
			let size: number;
			if (entry.content !== undefined) {
				size = entry.content.length;
			} else if (entry.sourcePath !== undefined) {
				size = entry.size ?? (await stat(entry.sourcePath)).size;
			} else {
				throw new Error(`Tar entry "${validPath}" must provide either content or sourcePath`);
			}

			const usePax = needsPaxHeader(validPath, size);
			if (usePax) {
				const paxRecords: Buffer[] = [formatPaxRecord("path", validPath)];
				if (size > 0o77777777777) {
					paxRecords.push(formatPaxRecord("size", String(size)));
				}
				const paxPayload = Buffer.concat(paxRecords);
				const paxFallback = `PaxHeaders.0/${makeAsciiFallbackName(validPath)}`.slice(0, 100);
				const paxHeader = buildUstarHeader({
					name: paxFallback,
					mode: 0o644,
					size: paxPayload.length,
					mtimeSeconds,
					typeflag: "x",
				});
				await writeChunkWithBackpressure(gzip, paxHeader);
				await writeChunkWithBackpressure(gzip, paxPayload);
				const paxPad = (TAR_BLOCK_SIZE - (paxPayload.length % TAR_BLOCK_SIZE)) % TAR_BLOCK_SIZE;
				if (paxPad > 0) {
					await writeChunkWithBackpressure(gzip, Buffer.alloc(paxPad, 0));
				}
			}

			const header = buildUstarHeader({
				name: usePax ? makeAsciiFallbackName(validPath) : validPath,
				mode: 0o644,
				size,
				mtimeSeconds,
				typeflag: "0",
			});
			await writeChunkWithBackpressure(gzip, header);

			if (entry.content !== undefined) {
				await writeChunkWithBackpressure(gzip, entry.content);
			} else if (entry.sourcePath !== undefined) {
				const hash = createHash("sha256");
				let bytesWritten = 0;
				const reader = createReadStream(entry.sourcePath);
				try {
					for await (const rawChunk of reader) {
						const buf = Buffer.isBuffer(rawChunk) ? rawChunk : Buffer.from(rawChunk);
						bytesWritten += buf.length;
						if (bytesWritten > size) {
							throw new Error(`Source file changed size during archive export: ${entry.sourcePath}`);
						}
						hash.update(buf);
						await writeChunkWithBackpressure(gzip, buf);
					}
				} finally {
					reader.destroy();
				}
				if (bytesWritten !== size) {
					throw new Error(
						`Source file changed size during archive export: ${entry.sourcePath} (expected ${size}, wrote ${bytesWritten})`,
					);
				}
				if (entry.expectedSha256 !== undefined) {
					const actualSha = hash.digest("hex");
					if (actualSha !== entry.expectedSha256) {
						throw new Error(`Source file changed content during archive export: ${entry.sourcePath}`);
					}
				}
			}

			const dataPad = (TAR_BLOCK_SIZE - (size % TAR_BLOCK_SIZE)) % TAR_BLOCK_SIZE;
			if (dataPad > 0) {
				await writeChunkWithBackpressure(gzip, Buffer.alloc(dataPad, 0));
			}
		}

		await writeChunkWithBackpressure(gzip, TAR_EOF_BLOCKS);
		gzip.end();
		await Promise.race([outFinished, gzipError]);
		await rename(tempPath, resolvedOutput);
	} catch (error) {
		gzip.destroy();
		fileOut.destroy();
		await outFinished.catch(() => {});
		await rm(tempPath, { force: true }).catch(() => {});
		throw error;
	}
}

function isAllZeroBlock(block: Buffer): boolean {
	for (let i = 0; i < block.length; i++) {
		if (block[i] !== 0) return false;
	}
	return true;
}

function readTarString(block: Buffer, offset: number, length: number): string {
	const slice = block.subarray(offset, offset + length);
	const nulIndex = slice.indexOf(0);
	const end = nulIndex === -1 ? slice.length : nulIndex;
	return slice.subarray(0, end).toString("utf8");
}

function parseTarNumericField(block: Buffer, offset: number, length: number): number {
	const firstByte = block[offset]!;
	if ((firstByte & 0x80) !== 0) {
		const negative = (firstByte & 0x40) !== 0;
		if (negative) {
			throw new Error("Invalid negative numeric field in tar header");
		}
		let value = firstByte & 0x7f;
		for (let i = 1; i < length; i++) {
			value = value * 256 + block[offset + i]!;
			if (!Number.isSafeInteger(value)) {
				throw new Error("Numeric field overflow in tar header");
			}
		}
		return value;
	}
	const raw = readTarString(block, offset, length).trim();
	if (!raw) return 0;
	if (!/^[0-7]+$/.test(raw)) {
		throw new Error(`Invalid octal field in tar header: ${JSON.stringify(raw)}`);
	}
	const parsed = Number.parseInt(raw, 8);
	if (!Number.isSafeInteger(parsed) || parsed < 0) {
		throw new Error(`Invalid numeric value in tar header: ${JSON.stringify(raw)}`);
	}
	return parsed;
}

function verifyTarHeaderChecksum(block: Buffer): void {
	const storedRaw = readTarString(block, 148, 8).trim();
	if (!/^[0-7]+$/.test(storedRaw)) {
		throw new Error("Invalid tar header checksum");
	}
	const stored = Number.parseInt(storedRaw, 8);
	let unsignedSum = 0;
	let signedSum = 0;
	for (let i = 0; i < TAR_BLOCK_SIZE; i++) {
		const byte = i >= 148 && i < 156 ? 0x20 : block[i]!;
		unsignedSum += byte;
		signedSum += byte > 127 ? byte - 256 : byte;
	}
	if (stored !== unsignedSum && stored !== signedSum) {
		throw new Error(`Tar header checksum mismatch (expected ${unsignedSum}, got ${stored})`);
	}
}

function parsePaxAttributes(payload: Buffer): Map<string, string> {
	const attrs = new Map<string, string>();
	let offset = 0;
	while (offset < payload.length) {
		const spaceIdx = payload.indexOf(0x20, offset);
		if (spaceIdx === -1) {
			throw new Error("Malformed PAX extended header: missing length delimiter");
		}
		const lenStr = payload.subarray(offset, spaceIdx).toString("ascii");
		if (!/^\d+$/.test(lenStr)) {
			throw new Error(`Malformed PAX extended header length: ${JSON.stringify(lenStr)}`);
		}
		const recordLen = Number.parseInt(lenStr, 10);
		if (
			!Number.isSafeInteger(recordLen) ||
			recordLen <= spaceIdx - offset + 1 ||
			offset + recordLen > payload.length
		) {
			throw new Error(`Malformed PAX extended header record length: ${recordLen}`);
		}
		const recordEnd = offset + recordLen;
		if (payload[recordEnd - 1] !== 0x0a) {
			throw new Error("Malformed PAX extended header: record missing trailing newline");
		}
		const body = payload.subarray(spaceIdx + 1, recordEnd - 1).toString("utf8");
		const eqIdx = body.indexOf("=");
		if (eqIdx <= 0) {
			throw new Error("Malformed PAX extended header: missing key=value separator");
		}
		const key = body.slice(0, eqIdx);
		const value = body.slice(eqIdx + 1);
		attrs.set(key, value);
		offset = recordEnd;
	}
	return attrs;
}

class ChunkQueue {
	private chunks: Buffer[] = [];
	private headOffset = 0;
	private totalLength = 0;

	get length(): number {
		return this.totalLength;
	}

	push(chunk: Buffer): void {
		if (chunk.length === 0) return;
		this.chunks.push(chunk);
		this.totalLength += chunk.length;
	}

	consumeExact(n: number): Buffer {
		if (n === 0) return Buffer.alloc(0);
		if (this.totalLength < n) {
			throw new Error(`Internal tar reader error: requested ${n} bytes with only ${this.totalLength} buffered`);
		}
		const first = this.chunks[0]!;
		const availableInFirst = first.length - this.headOffset;
		if (availableInFirst >= n) {
			const out = first.subarray(this.headOffset, this.headOffset + n);
			this.headOffset += n;
			this.totalLength -= n;
			if (this.headOffset === first.length) {
				this.chunks.shift();
				this.headOffset = 0;
			}
			return out;
		}
		const result = Buffer.allocUnsafe(n);
		let written = 0;
		while (written < n) {
			const head = this.chunks[0]!;
			const avail = head.length - this.headOffset;
			const take = Math.min(avail, n - written);
			head.copy(result, written, this.headOffset, this.headOffset + take);
			written += take;
			this.headOffset += take;
			this.totalLength -= take;
			if (this.headOffset === head.length) {
				this.chunks.shift();
				this.headOffset = 0;
			}
		}
		return result;
	}

	consumeUpTo(maxBytes: number): Buffer {
		const take = Math.min(maxBytes, this.totalLength);
		if (take <= 0) return Buffer.alloc(0);
		const head = this.chunks[0]!;
		const avail = head.length - this.headOffset;
		const sliceLen = Math.min(avail, take);
		const out = head.subarray(this.headOffset, this.headOffset + sliceLen);
		this.headOffset += sliceLen;
		this.totalLength -= sliceLen;
		if (this.headOffset === head.length) {
			this.chunks.shift();
			this.headOffset = 0;
		}
		return out;
	}
}

export async function extractTarGzArchive(
	inputPath: string,
	destDir: string,
	limits: TarExtractLimits = {},
): Promise<Map<string, ExtractedTarFile>> {
	const maxEntries = limits.maxEntries ?? DEFAULT_MAX_ARCHIVE_ENTRIES;
	const maxFileBytes = limits.maxFileBytes ?? DEFAULT_MAX_ARCHIVE_FILE_BYTES;
	const maxTotalBytes = limits.maxTotalBytes ?? DEFAULT_MAX_ARCHIVE_TOTAL_BYTES;

	await mkdir(destDir, { recursive: true, mode: 0o700 });
	const resolvedDest = resolve(destDir);
	const destPrefix = resolvedDest.endsWith(sep) ? resolvedDest : `${resolvedDest}${sep}`;
	const extractedFiles = new Map<string, ExtractedTarFile>();

	const readStream = createReadStream(inputPath);
	const gunzip = createGunzip();
	readStream.on("error", (err) => {
		gunzip.destroy(err);
	});
	readStream.pipe(gunzip);

	const queue = new ChunkQueue();
	let totalUncompressedBytes = 0;
	let totalExtractedFileBytes = 0;
	let entryCount = 0;
	let consecutiveZeroBlocks = 0;
	let reachedEof = false;

	let pendingPaxAttrs: Map<string, string> | undefined;
	let consecutivePaxHeaders = 0;

	type ParserState =
		| { mode: "header" }
		| { mode: "pax"; remaining: number; padRemaining: number; isGlobal: boolean; buffers: Buffer[] }
		| {
				mode: "file";
				path: string;
				diskPath: string;
				size: number;
				remaining: number;
				padRemaining: number;
				handle: Awaited<ReturnType<typeof open>>;
				hash: ReturnType<typeof createHash>;
		  }
		| { mode: "pad"; remaining: number };

	let state: ParserState = { mode: "header" };

	const closeActiveHandle = async (): Promise<void> => {
		if (state.mode === "file") {
			const handle = state.handle;
			state = { mode: "header" };
			await handle.close().catch(() => {});
		}
	};

	try {
		for await (const rawChunk of gunzip) {
			const chunk = Buffer.isBuffer(rawChunk) ? rawChunk : Buffer.from(rawChunk);
			totalUncompressedBytes += chunk.length;
			if (totalUncompressedBytes > maxTotalBytes) {
				throw new Error(`Archive exceeds maximum uncompressed size limit of ${maxTotalBytes} bytes`);
			}
			if (reachedEof) {
				continue;
			}
			queue.push(chunk);

			while (true) {
				if (state.mode === "header") {
					if (queue.length < TAR_BLOCK_SIZE) break;
					const headerBlock = queue.consumeExact(TAR_BLOCK_SIZE);
					if (isAllZeroBlock(headerBlock)) {
						consecutiveZeroBlocks++;
						if (consecutiveZeroBlocks >= 2) {
							reachedEof = true;
							break;
						}
						continue;
					}
					consecutiveZeroBlocks = 0;
					verifyTarHeaderChecksum(headerBlock);

					const typeByte = headerBlock[156]!;
					const typeflag = typeByte === 0 ? "0" : String.fromCharCode(typeByte);
					const headerSize = parseTarNumericField(headerBlock, 124, 12);

					if (typeflag === "x" || typeflag === "g") {
						consecutivePaxHeaders++;
						if (consecutivePaxHeaders > MAX_CONSECUTIVE_PAX_HEADERS) {
							throw new Error("Too many consecutive PAX headers in archive");
						}
						if (headerSize > MAX_PAX_HEADER_BYTES) {
							throw new Error(`PAX extended header exceeds limit (${headerSize} bytes)`);
						}
						const padRemaining = (TAR_BLOCK_SIZE - (headerSize % TAR_BLOCK_SIZE)) % TAR_BLOCK_SIZE;
						if (headerSize === 0) {
							if (typeflag === "x") pendingPaxAttrs = new Map();
							state = padRemaining > 0 ? { mode: "pad", remaining: padRemaining } : { mode: "header" };
						} else {
							state = {
								mode: "pax",
								remaining: headerSize,
								padRemaining,
								isGlobal: typeflag === "g",
								buffers: [],
							};
						}
						continue;
					}

					consecutivePaxHeaders = 0;

					if (typeflag !== "0" && typeflag !== "5") {
						throw new Error(`Unsupported or unsafe tar entry type "${typeflag}"`);
					}

					entryCount++;
					if (entryCount > maxEntries) {
						throw new Error(`Archive exceeds maximum entry count limit of ${maxEntries}`);
					}

					const pax = pendingPaxAttrs;
					pendingPaxAttrs = undefined;

					const nameField = readTarString(headerBlock, 0, 100);
					const prefixField = readTarString(headerBlock, 345, 155);
					const ustarPath = prefixField ? `${prefixField}/${nameField}` : nameField;
					const rawPath = pax?.get("path") ?? ustarPath;

					let entrySize = headerSize;
					const paxSize = pax?.get("size");
					if (paxSize !== undefined) {
						if (!/^\d+$/.test(paxSize)) {
							throw new Error(`Invalid PAX size attribute: ${JSON.stringify(paxSize)}`);
						}
						const parsedPaxSize = Number.parseInt(paxSize, 10);
						if (!Number.isSafeInteger(parsedPaxSize) || parsedPaxSize < 0) {
							throw new Error(`Invalid PAX size value: ${paxSize}`);
						}
						entrySize = parsedPaxSize;
					}

					const isDir = typeflag === "5";
					const validPath = validateArchiveEntryPath(rawPath, isDir);

					if (isDir) {
						if (entrySize !== 0) {
							throw new Error(`Directory tar entry "${validPath}" has non-zero size ${entrySize}`);
						}
						if (validPath !== "") {
							const dirDiskPath = resolve(resolvedDest, ...validPath.split("/"));
							if (!dirDiskPath.startsWith(destPrefix)) {
								throw new Error(`Archive directory path escapes destination: ${validPath}`);
							}
							await mkdir(dirDiskPath, { recursive: true, mode: 0o700 });
						}
						continue;
					}

					if (entrySize > maxFileBytes) {
						throw new Error(
							`Archive file "${validPath}" exceeds maximum single-file size limit of ${maxFileBytes} bytes`,
						);
					}
					totalExtractedFileBytes += entrySize;
					if (totalExtractedFileBytes > maxTotalBytes) {
						throw new Error(`Archive exceeds maximum total extracted size limit of ${maxTotalBytes} bytes`);
					}
					if (extractedFiles.has(validPath)) {
						throw new Error(`Duplicate archive entry path: ${validPath}`);
					}

					const fileDiskPath = resolve(resolvedDest, ...validPath.split("/"));
					if (!fileDiskPath.startsWith(destPrefix)) {
						throw new Error(`Archive file path escapes destination: ${validPath}`);
					}
					await mkdir(dirname(fileDiskPath), { recursive: true, mode: 0o700 });

					const handle = await open(fileDiskPath, "wx", 0o600);
					const hash = createHash("sha256");
					const padRemaining = (TAR_BLOCK_SIZE - (entrySize % TAR_BLOCK_SIZE)) % TAR_BLOCK_SIZE;

					if (entrySize === 0) {
						await handle.close();
						extractedFiles.set(validPath, {
							path: validPath,
							size: 0,
							sha256: hash.digest("hex"),
							diskPath: fileDiskPath,
						});
						state = padRemaining > 0 ? { mode: "pad", remaining: padRemaining } : { mode: "header" };
					} else {
						state = {
							mode: "file",
							path: validPath,
							diskPath: fileDiskPath,
							size: entrySize,
							remaining: entrySize,
							padRemaining,
							handle,
							hash,
						};
					}
					continue;
				}

				if (state.mode === "pax") {
					if (queue.length === 0) break;
					const piece = queue.consumeUpTo(state.remaining);
					state.buffers.push(piece);
					state.remaining -= piece.length;
					if (state.remaining === 0) {
						const paxAttrs = parsePaxAttributes(Buffer.concat(state.buffers));
						if (state.isGlobal) {
							if (paxAttrs.has("path") || paxAttrs.has("linkpath")) {
								throw new Error("Global PAX header may not override path or linkpath");
							}
						} else {
							pendingPaxAttrs = paxAttrs;
						}
						const pad: number = state.padRemaining;
						state = pad > 0 ? { mode: "pad", remaining: pad } : { mode: "header" };
					}
					continue;
				}

				if (state.mode === "file") {
					if (queue.length === 0) break;
					const piece = queue.consumeUpTo(state.remaining);
					state.hash.update(piece);
					let writeOffset = 0;
					while (writeOffset < piece.length) {
						const { bytesWritten } = await state.handle.write(piece, writeOffset, piece.length - writeOffset);
						if (bytesWritten <= 0) {
							throw new Error(`Short write extracting ${state.path}`);
						}
						writeOffset += bytesWritten;
					}
					state.remaining -= piece.length;
					if (state.remaining === 0) {
						const filePath: string = state.path;
						const diskPath: string = state.diskPath;
						const size: number = state.size;
						const hash = state.hash;
						const padRemaining: number = state.padRemaining;
						const handle = state.handle;
						state = padRemaining > 0 ? { mode: "pad", remaining: padRemaining } : { mode: "header" };
						await handle.close();
						extractedFiles.set(filePath, {
							path: filePath,
							size,
							sha256: hash.digest("hex"),
							diskPath,
						});
					}
					continue;
				}

				if (state.mode === "pad") {
					if (queue.length === 0) break;
					const skipped = queue.consumeUpTo(state.remaining);
					state.remaining -= skipped.length;
					if (state.remaining === 0) {
						state = { mode: "header" };
					}
				}
			}
		}

		if (state.mode !== "header") {
			throw new Error("Truncated tar archive: unexpected end of stream mid-entry");
		}
		if (!reachedEof && queue.length > 0) {
			throw new Error("Truncated tar archive: incomplete trailing header block");
		}
		if (pendingPaxAttrs !== undefined) {
			throw new Error("Truncated tar archive: dangling PAX header without target entry");
		}
		return extractedFiles;
	} finally {
		await closeActiveHandle();
		readStream.destroy();
		gunzip.destroy();
	}
}

// =============================================================================
// Session Bundle Export
// =============================================================================

async function computeFileDigestAndSize(filePath: string): Promise<{ size: number; sha256: string }> {
	const hash = createHash("sha256");
	let size = 0;
	const stream = createReadStream(filePath);
	try {
		for await (const rawChunk of stream) {
			const buf = Buffer.isBuffer(rawChunk) ? rawChunk : Buffer.from(rawChunk);
			size += buf.length;
			hash.update(buf);
		}
	} finally {
		stream.destroy();
	}
	return { size, sha256: hash.digest("hex") };
}

function sanitizeBundleFilename(raw: string): string {
	const sanitized = raw
		.replace(/[^A-Za-z0-9._-]+/g, "-")
		.replace(/-+/g, "-")
		.replace(/^[-.]+|[-.]+$/g, "")
		.slice(0, 64);
	return sanitized || "session";
}

function formatBundleTimestamp(date: Date): string {
	const pad = (n: number) => String(n).padStart(2, "0");
	return (
		`${date.getUTCFullYear()}${pad(date.getUTCMonth() + 1)}${pad(date.getUTCDate())}` +
		`-${pad(date.getUTCHours())}${pad(date.getUTCMinutes())}${pad(date.getUTCSeconds())}`
	);
}

export function buildDefaultSessionBundleFilename(nameOrId: string, now: Date = new Date()): string {
	return `${sanitizeBundleFilename(nameOrId)}-${formatBundleTimestamp(now)}${SESSION_BUNDLE_EXTENSION}`;
}

/**
 * Infer the root sessions directory (and parent agentDir when using the standard
 * `<agentDir>/sessions` layout) from any root or nested subagent session file path.
 */
export function inferRootSessionStorageFromFile(sessionFile: string | undefined): {
	sessionDir?: string;
	agentDir?: string;
} {
	if (!sessionFile) return {};
	const resolved = resolve(sessionFile);
	const parts = resolved.split(sep);
	const artifactIdx = parts.indexOf("session-artifacts");
	const sessionDir = artifactIdx > 0 ? parts.slice(0, artifactIdx).join(sep) || sep : dirname(resolved);
	const agentDir = basename(sessionDir) === "sessions" ? dirname(sessionDir) : undefined;
	return { sessionDir, ...(agentDir ? { agentDir } : {}) };
}

interface ParsedSessionMetadata {
	header: SessionHeader;
	sessionId: string;
	cwd: string;
	sessionName?: string;
	lastModel?: { provider: string; modelId: string };
}

function parseSessionMetadataFromEntries(entries: readonly FileEntry[], sourcePath: string): ParsedSessionMetadata {
	const header = entries.find((entry): entry is SessionHeader => entry.type === "session");
	if (!header || typeof header.id !== "string" || !header.id.trim()) {
		throw new Error(`Invalid session file (missing session header): ${sourcePath}`);
	}

	let sessionName: string | undefined;
	let lastModel: { provider: string; modelId: string } | undefined;

	for (const entry of entries) {
		if (entry.type === "session_info") {
			const name = (entry as SessionInfoEntry).name?.trim();
			sessionName = name || undefined;
		} else if (entry.type === "model_change") {
			const modelEntry = entry as ModelChangeEntry;
			if (typeof modelEntry.provider === "string" && typeof modelEntry.modelId === "string") {
				lastModel = { provider: modelEntry.provider, modelId: modelEntry.modelId };
			}
		} else if (entry.type === "message") {
			const message = (entry as SessionMessageEntry).message;
			if (message && message.role === "assistant") {
				const assistant = message as { provider?: unknown; model?: unknown };
				if (typeof assistant.provider === "string" && typeof assistant.model === "string") {
					lastModel = { provider: assistant.provider, modelId: assistant.model };
				}
			}
		}
	}

	return {
		header,
		sessionId: header.id,
		cwd: typeof header.cwd === "string" ? header.cwd : "",
		sessionName,
		lastModel,
	};
}

function isExcludedArtifactFileName(name: string): boolean {
	if (EXCLUDED_ARTIFACT_FILENAMES.has(name)) return true;
	if (name.endsWith(".tmp") || name.endsWith(".lock")) return true;
	return false;
}

function pathKey(filePath: string): string {
	const canonical = canonicalSessionPath(filePath);
	return process.platform === "win32" ? canonical.toLowerCase() : canonical;
}

interface SourceLedgerSnapshot {
	liveByChildPath: Map<string, RlmLedgerEdge>;
	tombstonedChildPaths: Set<string>;
}

async function readSourceLedgerEdges(sessionPath: string): Promise<SourceLedgerSnapshot> {
	const liveByChildPath = new Map<string, RlmLedgerEdge>();
	const tombstonedChildPaths = new Set<string>();
	const sessionsDir = dirname(sessionPath);
	const candidateAgentDirs = [dirname(sessionsDir), getAgentDir()];
	const seenLedgerPaths = new Set<string>();

	for (const candidateAgentDir of candidateAgentDirs) {
		const ledgerFile = rlmLedgerPath(candidateAgentDir, sessionsDir);
		if (seenLedgerPaths.has(ledgerFile)) continue;
		seenLedgerPaths.add(ledgerFile);
		if (!existsSync(ledgerFile)) continue;
		try {
			const ledger = new RlmSpawnLedger(candidateAgentDir, sessionsDir);
			const edges = await ledger.edges(true);
			for (const edge of edges) {
				const key = pathKey(edge.child);
				if (edge.deleted) {
					tombstonedChildPaths.add(key);
				} else {
					liveByChildPath.set(key, edge);
				}
			}
			for (const liveKey of liveByChildPath.keys()) {
				tombstonedChildPaths.delete(liveKey);
			}
			if (edges.length > 0) return { liveByChildPath, tombstonedChildPaths };
		} catch {
			// Best-effort metadata lookup from ledger; export can still traverse sub-* dirs.
		}
	}
	return { liveByChildPath, tombstonedChildPaths };
}

async function isRegularFileNoFollow(filePath: string): Promise<boolean> {
	try {
		const st = await lstat(filePath);
		return st.isFile() && !st.isSymbolicLink();
	} catch {
		return false;
	}
}

async function isDirectoryNoFollow(dirPath: string): Promise<boolean> {
	try {
		const st = await lstat(dirPath);
		return st.isDirectory() && !st.isSymbolicLink();
	} catch {
		return false;
	}
}

async function readSubagentDisplayMetadata(subDir: string): Promise<RlmSubagentDisplayEntry | undefined> {
	const displayPath = join(subDir, RLM_SUBAGENT_DISPLAY_FILENAME);
	if (!(await isRegularFileNoFollow(displayPath))) return undefined;
	try {
		const parsed = JSON.parse(await readFile(displayPath, "utf8")) as Partial<RlmSubagentDisplayEntry>;
		if (parsed && typeof parsed === "object" && parsed.type === "rlm_subagent") {
			return parsed as RlmSubagentDisplayEntry;
		}
	} catch {
		// Ignore malformed display metadata
	}
	return undefined;
}

async function findChildSessionFile(
	subDir: string,
	displayEntry: RlmSubagentDisplayEntry | undefined,
): Promise<{ filePath: string; metadata: ParsedSessionMetadata } | undefined> {
	const candidateNames: string[] = [];
	if (displayEntry?.sessionFile) {
		const preferred = basename(displayEntry.sessionFile);
		if (
			preferred.endsWith(".jsonl") &&
			!isExcludedArtifactFileName(preferred) &&
			preferred !== SEMANTIC_EDGES_LEDGER_FILENAME
		) {
			candidateNames.push(preferred);
		}
	}
	let dirEntries: string[];
	try {
		dirEntries = await readdir(subDir);
	} catch {
		return undefined;
	}
	for (const name of dirEntries.sort()) {
		if (!name.endsWith(".jsonl")) continue;
		if (name === SEMANTIC_EDGES_LEDGER_FILENAME || isExcludedArtifactFileName(name)) continue;
		if (!candidateNames.includes(name)) {
			candidateNames.push(name);
		}
	}

	for (const name of candidateNames) {
		const fullPath = join(subDir, name);
		if (!(await isRegularFileNoFollow(fullPath))) continue;
		try {
			const content = await readFile(fullPath, "utf8");
			const entries = parseSessionEntries(content);
			const metadata = parseSessionMetadataFromEntries(entries, fullPath);
			return { filePath: fullPath, metadata };
		} catch {
			// Try next .jsonl candidate
		}
	}
	return undefined;
}

interface ExportCollectorState {
	filesByArchivePath: Map<string, string>;
	subagentEdges: SessionBundleSubagentEdge[];
	includeKernelState: boolean;
	includedKernelStateFile: boolean;
	warnings: string[];
}

async function maybeAddArtifactFile(
	collector: ExportCollectorState,
	diskPath: string,
	archivePath: string,
): Promise<boolean> {
	if (!(await isRegularFileNoFollow(diskPath))) return false;
	const validPath = validateArchiveEntryPath(archivePath, false);
	if (!collector.filesByArchivePath.has(validPath)) {
		collector.filesByArchivePath.set(validPath, diskPath);
	}
	return true;
}

async function collectWhitelistedArtifactsInDir(
	collector: ExportCollectorState,
	dirPath: string,
	archivePrefix: string,
	includeOtherNonEphemeral: boolean,
): Promise<void> {
	if (!(await isDirectoryNoFollow(dirPath))) return;

	await maybeAddArtifactFile(
		collector,
		join(dirPath, HARNESS_DIR_NAME, HARNESS_STATE_FILENAME),
		`${archivePrefix}/${HARNESS_DIR_NAME}/${HARNESS_STATE_FILENAME}`,
	);
	await maybeAddArtifactFile(
		collector,
		join(dirPath, SEMANTIC_EDGES_LEDGER_FILENAME),
		`${archivePrefix}/${SEMANTIC_EDGES_LEDGER_FILENAME}`,
	);
	await maybeAddArtifactFile(
		collector,
		join(dirPath, SESSION_SCHEDULED_JOBS_FILENAME),
		`${archivePrefix}/${SESSION_SCHEDULED_JOBS_FILENAME}`,
	);

	if (collector.includeKernelState) {
		for (const kernelFile of KERNEL_STATE_FILENAMES) {
			const added = await maybeAddArtifactFile(
				collector,
				join(dirPath, kernelFile),
				`${archivePrefix}/${kernelFile}`,
			);
			if (added) {
				collector.includedKernelStateFile = true;
			}
		}
	}

	if (!includeOtherNonEphemeral) return;

	const walkExtra = async (currentDiskDir: string, currentArchivePrefix: string): Promise<void> => {
		let names: string[];
		try {
			names = (await readdir(currentDiskDir)).sort();
		} catch {
			return;
		}
		for (const name of names) {
			if (isExcludedArtifactFileName(name)) continue;
			if (KERNEL_STATE_FILENAMES.has(name)) continue;
			if (name.startsWith("sub-")) continue;
			const full = join(currentDiskDir, name);
			let st: Awaited<ReturnType<typeof lstat>>;
			try {
				st = await lstat(full);
			} catch {
				continue;
			}
			if (st.isSymbolicLink()) continue;
			const nextArchivePath = `${currentArchivePrefix}/${name}`;
			if (st.isDirectory()) {
				await walkExtra(full, nextArchivePath);
			} else if (st.isFile()) {
				await maybeAddArtifactFile(collector, full, nextArchivePath);
			}
		}
	};
	await walkExtra(dirPath, archivePrefix);
}

function toSafeChildId(value: unknown): string | undefined {
	if (typeof value !== "string" || !value || value === "." || value === ".." || !SAFE_ID_PATTERN.test(value)) {
		return undefined;
	}
	return value;
}

async function traverseSubagents(
	collector: ExportCollectorState,
	parentDir: string,
	parentArchivePrefix: string,
	parentSessionId: string,
	depth: number,
	sourceLedger: SourceLedgerSnapshot,
): Promise<void> {
	if (!(await isDirectoryNoFollow(parentDir))) return;
	let names: string[];
	try {
		names = (await readdir(parentDir)).sort();
	} catch {
		return;
	}

	for (const name of names) {
		if (!name.startsWith("sub-")) continue;
		const suffix = name.slice("sub-".length);
		if (!suffix || !SAFE_ID_PATTERN.test(name)) continue;
		const subDirPath = join(parentDir, name);
		if (!(await isDirectoryNoFollow(subDirPath))) continue;

		const displayEntry = await readSubagentDisplayMetadata(subDirPath);
		if (displayEntry?.status === "deleted") continue;
		const foundChild = await findChildSessionFile(subDirPath, displayEntry);
		if (!foundChild) continue;

		const { filePath: childSessionFile, metadata: childMeta } = foundChild;
		const childPathKey = pathKey(childSessionFile);
		if (sourceLedger.tombstonedChildPaths.has(childPathKey)) continue;
		const ledgerEdge = sourceLedger.liveByChildPath.get(childPathKey);
		const childId = toSafeChildId(ledgerEdge?.childId) ?? toSafeChildId(displayEntry?.childId) ?? name;
		const edgeDepth =
			ledgerEdge?.depth ??
			(typeof childMeta.header.rlmDepth === "number" &&
			Number.isSafeInteger(childMeta.header.rlmDepth) &&
			childMeta.header.rlmDepth >= 1
				? childMeta.header.rlmDepth
				: depth);
		const edgeName = ledgerEdge?.name?.trim() || displayEntry?.sessionName?.trim() || childMeta.sessionName;

		const relativeDir = `${parentArchivePrefix}/${name}`;
		const relativeFile = `${relativeDir}/${basename(childSessionFile)}`;

		collector.subagentEdges.push({
			childId,
			parentSessionId,
			childSessionId: childMeta.sessionId,
			depth: edgeDepth,
			...(edgeName ? { name: edgeName } : {}),
			relativeDir,
			relativeFile,
		});

		await maybeAddArtifactFile(collector, childSessionFile, relativeFile);
		await maybeAddArtifactFile(
			collector,
			join(subDirPath, RLM_SUBAGENT_DISPLAY_FILENAME),
			`${relativeDir}/${RLM_SUBAGENT_DISPLAY_FILENAME}`,
		);
		await collectWhitelistedArtifactsInDir(collector, subDirPath, relativeDir, false);

		// Nested child session-artifacts/<childUuid>/ directory (lives beside sub-<childId>/ inside parentDir)
		const nestedArtifactDir = getSessionArtifactPathForFile(childSessionFile, childMeta.sessionId);
		const expectedNestedDir = join(parentDir, "session-artifacts", childMeta.sessionId);
		if (resolve(nestedArtifactDir) === resolve(expectedNestedDir) && (await isDirectoryNoFollow(nestedArtifactDir))) {
			await collectWhitelistedArtifactsInDir(
				collector,
				nestedArtifactDir,
				`${parentArchivePrefix}/session-artifacts/${childMeta.sessionId}`,
				true,
			);
		}

		// Recurse into grandchildren
		await traverseSubagents(collector, subDirPath, relativeDir, childMeta.sessionId, edgeDepth + 1, sourceLedger);
	}
}

export async function exportSessionBundle(options: ExportSessionBundleOptions): Promise<ExportSessionBundleResult> {
	const resolvedSessionPath = resolve(expandTildePath(options.sessionPath));
	if (!existsSync(resolvedSessionPath)) {
		throw new Error(`Session file not found: ${resolvedSessionPath}`);
	}
	const sessionStat = await stat(resolvedSessionPath);
	if (!sessionStat.isFile()) {
		throw new Error(`Session path is not a file: ${resolvedSessionPath}`);
	}

	const rawContent = await readFile(resolvedSessionPath, "utf8");
	const parsedEntries = parseSessionEntries(rawContent);
	const rootMeta = parseSessionMetadataFromEntries(parsedEntries, resolvedSessionPath);

	const includeKernelState = options.includeKernelState === true;
	const includeSubagents = options.includeSubagents !== false;
	const warnings: string[] = [];

	if (includeKernelState) {
		warnings.push(
			"Bundle includes Python kernel state (dill pickle snapshots). Kernel snapshots are platform- and Python-version-specific and deserialize pickled objects; only import kernel state from trusted bundles.",
		);
	}

	const collector: ExportCollectorState = {
		filesByArchivePath: new Map([["session.jsonl", resolvedSessionPath]]),
		subagentEdges: [],
		includeKernelState,
		includedKernelStateFile: false,
		warnings,
	};

	const rootArtifactDir = getSessionArtifactPathForFile(resolvedSessionPath, rootMeta.sessionId);
	if (await isDirectoryNoFollow(rootArtifactDir)) {
		await collectWhitelistedArtifactsInDir(collector, rootArtifactDir, "artifacts", false);
		if (includeSubagents) {
			const sourceLedger = await readSourceLedgerEdges(resolvedSessionPath);
			await traverseSubagents(collector, rootArtifactDir, "artifacts", rootMeta.sessionId, 1, sourceLedger);
		}
	}

	collector.subagentEdges.sort(
		(left, right) => left.depth - right.depth || left.relativeDir.localeCompare(right.relativeDir),
	);

	const sortedArchivePaths = [...collector.filesByArchivePath.keys()].sort();
	const manifestFiles: SessionBundleFileEntry[] = [];
	const tarEntries: TarWriteEntry[] = [];

	for (const archivePath of sortedArchivePaths) {
		const diskPath = collector.filesByArchivePath.get(archivePath)!;
		const { size, sha256 } = await computeFileDigestAndSize(diskPath);
		const fileStat = await stat(diskPath);
		manifestFiles.push({ path: archivePath, size, sha256 });
		tarEntries.push({
			archivePath,
			sourcePath: diskPath,
			size,
			expectedSha256: sha256,
			mtime: fileStat.mtime,
		});
	}

	const now = new Date();
	const manifest: SessionBundleManifest = {
		formatVersion: SESSION_BUNDLE_FORMAT_VERSION,
		exportedAt: now.toISOString(),
		appVersion: VERSION,
		sourcePlatform: process.platform,
		rootSessionId: rootMeta.sessionId,
		...(rootMeta.sessionName ? { sessionName: rootMeta.sessionName } : {}),
		originalCwd: rootMeta.cwd,
		...(rootMeta.lastModel ? { lastModel: rootMeta.lastModel } : {}),
		includesKernelState: collector.includedKernelStateFile,
		includesSubagents: includeSubagents && collector.subagentEdges.length > 0,
		subagentEdges: collector.subagentEdges,
		files: manifestFiles,
	};

	const manifestBuffer = Buffer.from(`${JSON.stringify(manifest, null, 2)}\n`, "utf8");
	const allTarEntries: TarWriteEntry[] = [
		{ archivePath: "manifest.json", content: manifestBuffer, mtime: now },
		...tarEntries,
	];

	const defaultFilename = buildDefaultSessionBundleFilename(rootMeta.sessionName || rootMeta.sessionId, now);
	const outputPath = options.outputPath
		? resolve(expandTildePath(options.outputPath))
		: resolve(options.defaultOutputDir ? expandTildePath(options.defaultOutputDir) : process.cwd(), defaultFilename);

	await createTarGzArchive(outputPath, allTarEntries);
	const archiveStat = await stat(outputPath);

	return {
		outputPath,
		rootSessionId: rootMeta.sessionId,
		...(rootMeta.sessionName ? { sessionName: rootMeta.sessionName } : {}),
		fileCount: manifestFiles.length,
		totalBytes: archiveStat.size,
		subagentCount: collector.subagentEdges.length,
		includesKernelState: manifest.includesKernelState,
		warnings,
	};
}

// =============================================================================
// Session Bundle Import
// =============================================================================

function resolveFallbackCwd(): string {
	try {
		const current = process.cwd();
		if (existsSync(current) && statSync(current).isDirectory()) {
			return current;
		}
	} catch {
		// Fall through to homedir
	}
	return homedir();
}

function resolveImportCwd(cwdOverride: string | undefined, originalCwd: string, warnings: string[]): string {
	if (cwdOverride !== undefined) {
		const resolvedOverride = resolve(expandTildePath(cwdOverride));
		if (!existsSync(resolvedOverride) || !statSync(resolvedOverride).isDirectory()) {
			throw new Error(`Target working directory does not exist or is not a directory: ${resolvedOverride}`);
		}
		return resolvedOverride;
	}
	if (originalCwd && existsSync(originalCwd)) {
		try {
			if (statSync(originalCwd).isDirectory()) {
				return resolve(originalCwd);
			}
		} catch {
			// Fall back below
		}
	}
	const fallback = resolveFallbackCwd();
	warnings.push(
		originalCwd
			? `Original working directory "${originalCwd}" does not exist on this machine; remapped session cwd to "${fallback}".`
			: `Bundle did not specify a working directory; set session cwd to "${fallback}".`,
	);
	return fallback;
}

function canonicalizeDir(dirPath: string): string {
	const resolved = resolve(dirPath);
	try {
		return realpathSync(resolved);
	} catch {
		return resolved;
	}
}

function mintUniqueSessionId(targetSessionDir: string, usedIds: Set<string>): string {
	for (let i = 0; i < 100; i++) {
		const candidate = createSessionId();
		if (
			!usedIds.has(candidate) &&
			!existsSync(join(targetSessionDir, `${candidate}.jsonl`)) &&
			!existsSync(getSessionArtifactPath(targetSessionDir, candidate))
		) {
			usedIds.add(candidate);
			return candidate;
		}
	}
	throw new Error("Unable to generate a unique session ID for import");
}

function assertSafeIdentifier(value: unknown, label: string): string {
	if (typeof value !== "string" || !value || value === "." || value === ".." || !SAFE_ID_PATTERN.test(value)) {
		throw new Error(`Invalid ${label} in bundle manifest: ${JSON.stringify(value)}`);
	}
	return value;
}

async function listExistingRootSessionNames(targetSessionDir: string): Promise<Set<string>> {
	const names = new Set<string>();
	if (!existsSync(targetSessionDir)) return names;
	try {
		const sessions = await SessionManager.listAll(undefined, targetSessionDir);
		for (const session of sessions) {
			const trimmed = session.name?.trim();
			if (trimmed) names.add(trimmed);
		}
	} catch {
		// Best-effort collision scan
	}
	return names;
}

function disambiguateSessionName(
	desiredName: string | undefined,
	existingNames: ReadonlySet<string>,
): string | undefined {
	const trimmed = desiredName?.trim();
	if (!trimmed) return undefined;
	if (!existingNames.has(trimmed)) return trimmed;
	const firstCandidate = `${trimmed} (imported)`;
	if (!existingNames.has(firstCandidate)) return firstCandidate;
	let index = 2;
	while (existingNames.has(`${trimmed} (imported ${index})`)) {
		index++;
	}
	return `${trimmed} (imported ${index})`;
}

function generateEntryId(existingIds: ReadonlySet<string>): string {
	for (let i = 0; i < 100; i++) {
		const candidate = randomUUID().slice(0, 8);
		if (!existingIds.has(candidate)) return candidate;
	}
	return randomUUID();
}

function rewriteSessionJsonlContent(options: {
	rawContent: string;
	sourcePath: string;
	newSessionId: string;
	targetCwd: string;
	newParentSessionPath?: string;
	rlmDepth?: number;
	appendSessionName?: string;
}): string {
	const entries = parseSessionEntries(options.rawContent);
	const meta = parseSessionMetadataFromEntries(entries, options.sourcePath);

	const newHeader: SessionHeader = {
		...meta.header,
		type: "session",
		id: options.newSessionId,
		cwd: options.targetCwd,
	};
	if (options.newParentSessionPath !== undefined) {
		newHeader.parentSession = options.newParentSessionPath;
	} else {
		delete newHeader.parentSession;
	}
	if (options.rlmDepth !== undefined) {
		newHeader.rlmDepth = options.rlmDepth;
	}
	delete newHeader.git;

	// Strip stale git_state entries while re-linking children, matching SessionManager.forkFrom.
	const droppedParent = new Map<string, string | null>();
	for (const entry of entries) {
		if (entry.type === "git_state") {
			droppedParent.set(entry.id, entry.parentId);
		}
	}
	const liveParent = (parentId: string | null): string | null => {
		let current = parentId;
		const visited = new Set<string>();
		while (current !== null && droppedParent.has(current) && !visited.has(current)) {
			visited.add(current);
			current = droppedParent.get(current) ?? null;
		}
		return current;
	};

	const lines: string[] = [JSON.stringify(newHeader)];
	const seenIds = new Set<string>();
	let lastEntryId: string | null = null;

	for (const entry of entries) {
		if (entry.type === "session" || entry.type === "git_state") continue;
		const parentId = liveParent(entry.parentId);
		const out = parentId === entry.parentId ? entry : { ...entry, parentId };
		seenIds.add(out.id);
		lastEntryId = out.id;
		lines.push(JSON.stringify(out));
	}

	if (options.appendSessionName !== undefined) {
		const infoEntry: SessionInfoEntry = {
			type: "session_info",
			id: generateEntryId(seenIds),
			parentId: lastEntryId,
			timestamp: new Date().toISOString(),
			name: options.appendSessionName,
		};
		lines.push(JSON.stringify(infoEntry));
	}

	return `${lines.join("\n")}\n`;
}

function rewriteSemanticEdgesContent(rawContent: string, idMap: ReadonlyMap<string, string>): string {
	const outLines: string[] = [];
	for (const line of rawContent.split(/\r?\n/)) {
		const trimmed = line.trim();
		if (!trimmed) continue;
		try {
			const parsed = JSON.parse(trimmed) as Record<string, unknown>;
			if (parsed && typeof parsed === "object") {
				if (typeof parsed.session_id === "string" && idMap.has(parsed.session_id)) {
					parsed.session_id = idMap.get(parsed.session_id);
				}
				if (typeof parsed.parent_session_id === "string" && idMap.has(parsed.parent_session_id)) {
					parsed.parent_session_id = idMap.get(parsed.parent_session_id);
				}
				if (typeof parsed.child_session_id === "string" && idMap.has(parsed.child_session_id)) {
					parsed.child_session_id = idMap.get(parsed.child_session_id);
				}
				outLines.push(JSON.stringify(parsed));
				continue;
			}
		} catch {
			// Preserve unparseable lines verbatim
		}
		outLines.push(trimmed);
	}
	return outLines.length > 0 ? `${outLines.join("\n")}\n` : "";
}

function rewriteScheduledJobsContent(options: {
	rawContent: string;
	idMap: ReadonlyMap<string, string>;
	sessionFileByNewId: ReadonlyMap<string, string>;
	defaultSessionId: string;
	defaultSessionFile: string;
	targetCwd: string;
}): { content: string; pausedCount: number } {
	let pausedCount = 0;
	let parsed: unknown;
	try {
		parsed = JSON.parse(options.rawContent);
	} catch {
		return { content: options.rawContent, pausedCount: 0 };
	}
	if (!parsed || typeof parsed !== "object") {
		return { content: options.rawContent, pausedCount: 0 };
	}
	const doc = parsed as { jobs?: unknown; dispatches?: unknown };
	if (!Array.isArray(doc.jobs)) {
		return { content: options.rawContent, pausedCount: 0 };
	}

	const rewrittenJobs = doc.jobs.map((rawJob) => {
		if (!rawJob || typeof rawJob !== "object") return rawJob;
		const job = { ...(rawJob as Record<string, unknown>) };
		const oldSessionId = typeof job.sessionId === "string" ? job.sessionId : undefined;
		const newSessionId = (oldSessionId && options.idMap.get(oldSessionId)) ?? options.defaultSessionId;
		job.sessionId = newSessionId;

		const oldActiveId = typeof job.activeSessionId === "string" ? job.activeSessionId : undefined;
		job.activeSessionId = (oldActiveId && options.idMap.get(oldActiveId)) ?? newSessionId;
		job.sessionFile = options.sessionFileByNewId.get(newSessionId) ?? options.defaultSessionFile;
		job.cwd = options.targetCwd;

		if (job.status === "active") {
			job.status = "paused";
			delete job.nextRunAt;
			pausedCount++;
		}
		return job;
	});

	const updatedDoc = {
		...doc,
		jobs: rewrittenJobs,
		dispatches: [],
	};
	return { content: `${JSON.stringify(updatedDoc, null, 2)}\n`, pausedCount };
}

function validateManifest(
	rawManifest: unknown,
	extractedFiles: ReadonlyMap<string, ExtractedTarFile>,
): SessionBundleManifest {
	if (!rawManifest || typeof rawManifest !== "object") {
		throw new Error("Invalid session bundle: manifest.json must be a JSON object");
	}
	const m = rawManifest as Partial<SessionBundleManifest>;
	if (m.formatVersion !== SESSION_BUNDLE_FORMAT_VERSION) {
		throw new Error(
			`Unsupported session bundle formatVersion: ${String(m.formatVersion)} (expected ${SESSION_BUNDLE_FORMAT_VERSION})`,
		);
	}
	assertSafeIdentifier(m.rootSessionId, "rootSessionId");
	if (typeof m.originalCwd !== "string") {
		throw new Error("Invalid session bundle: manifest.originalCwd must be a string");
	}
	if (!Array.isArray(m.files)) {
		throw new Error("Invalid session bundle: manifest.files must be an array");
	}
	if (!Array.isArray(m.subagentEdges)) {
		throw new Error("Invalid session bundle: manifest.subagentEdges must be an array");
	}

	const listedPaths = new Set<string>();
	for (const entry of m.files) {
		if (
			!entry ||
			typeof entry !== "object" ||
			typeof entry.path !== "string" ||
			typeof entry.size !== "number" ||
			typeof entry.sha256 !== "string"
		) {
			throw new Error("Invalid session bundle: malformed entry in manifest.files");
		}
		const validPath = validateArchiveEntryPath(entry.path, false);
		if (validPath === "manifest.json") {
			throw new Error("Invalid session bundle: manifest.json must not list itself in manifest.files");
		}
		if (listedPaths.has(validPath)) {
			throw new Error(`Invalid session bundle: duplicate manifest.files entry "${validPath}"`);
		}
		listedPaths.add(validPath);

		const extracted = extractedFiles.get(validPath);
		if (!extracted) {
			throw new Error(`Invalid session bundle: file listed in manifest is missing from archive: ${validPath}`);
		}
		if (extracted.size !== entry.size) {
			throw new Error(
				`Invalid session bundle: size mismatch for "${validPath}" (manifest ${entry.size}, archive ${extracted.size})`,
			);
		}
		if (extracted.sha256.toLowerCase() !== entry.sha256.toLowerCase()) {
			throw new Error(
				`Invalid session bundle: SHA-256 checksum mismatch for "${validPath}" (expected ${entry.sha256}, got ${extracted.sha256})`,
			);
		}
	}

	if (!listedPaths.has("session.jsonl")) {
		throw new Error('Invalid session bundle: manifest.files is missing required "session.jsonl"');
	}

	for (const archivePath of extractedFiles.keys()) {
		if (archivePath === "manifest.json") continue;
		if (!listedPaths.has(archivePath)) {
			throw new Error(`Invalid session bundle: archive contains unlisted file "${archivePath}"`);
		}
	}

	for (const edge of m.subagentEdges) {
		if (!edge || typeof edge !== "object") {
			throw new Error("Invalid session bundle: malformed subagent edge");
		}
		assertSafeIdentifier(edge.childId, "subagentEdges[].childId");
		assertSafeIdentifier(edge.parentSessionId, "subagentEdges[].parentSessionId");
		assertSafeIdentifier(edge.childSessionId, "subagentEdges[].childSessionId");
		if (!Number.isSafeInteger(edge.depth) || edge.depth < 1) {
			throw new Error(`Invalid session bundle: invalid subagent depth ${String(edge.depth)}`);
		}
		const relDir = validateArchiveEntryPath(edge.relativeDir, false);
		const relFile = validateArchiveEntryPath(edge.relativeFile, false);
		if (!relDir.startsWith("artifacts/") || !relFile.startsWith(`${relDir}/`)) {
			throw new Error(`Invalid session bundle: subagent paths must reside under artifacts/: ${relFile}`);
		}
		if (!listedPaths.has(relFile)) {
			throw new Error(`Invalid session bundle: subagent session file missing from manifest.files: ${relFile}`);
		}
	}

	return m as SessionBundleManifest;
}

async function moveCrossDevice(sourcePath: string, destPath: string): Promise<void> {
	await mkdir(dirname(destPath), { recursive: true });
	try {
		await rename(sourcePath, destPath);
	} catch (error) {
		if ((error as NodeJS.ErrnoException)?.code !== "EXDEV") {
			throw error;
		}
		await cp(sourcePath, destPath, { recursive: true, force: false, errorOnExist: true });
		await rm(sourcePath, { recursive: true, force: true });
	}
}

async function importStandaloneJsonl(options: ImportSessionBundleOptions): Promise<ImportSessionBundleResult> {
	const resolvedInput = resolve(expandTildePath(options.inputPath));
	const rawContent = await readFile(resolvedInput, "utf8");
	const entries = parseSessionEntries(rawContent);
	const meta = parseSessionMetadataFromEntries(entries, resolvedInput);

	const warnings: string[] = [];
	const resolvedCwd = resolveImportCwd(options.cwdOverride, meta.cwd, warnings);
	const resolvedAgentDir = options.agentDir ? resolve(expandTildePath(options.agentDir)) : getAgentDir();
	const rawTargetSessionDir = options.sessionDir
		? resolve(expandTildePath(options.sessionDir))
		: getDefaultSessionDir(resolvedCwd, resolvedAgentDir);
	await mkdir(rawTargetSessionDir, { recursive: true });
	const targetSessionDir = canonicalizeDir(rawTargetSessionDir);

	const idPolicy = options.idPolicy ?? "remap";
	const usedIds = new Set<string>();
	let newRootId: string;
	if (idPolicy === "preserve") {
		newRootId = assertSafeIdentifier(meta.sessionId, "session header id");
		const existingFile = join(targetSessionDir, `${newRootId}.jsonl`);
		const existingArtifactDir = getSessionArtifactPath(targetSessionDir, newRootId);
		if (existsSync(existingFile) || existsSync(existingArtifactDir)) {
			throw new Error(
				`Cannot import with idPolicy "preserve": session "${newRootId}" already exists in ${targetSessionDir}`,
			);
		}
	} else {
		newRootId = mintUniqueSessionId(targetSessionDir, usedIds);
	}

	const existingNames = await listExistingRootSessionNames(targetSessionDir);
	const desiredName = options.nameOverride?.trim() || meta.sessionName;
	const finalName = disambiguateSessionName(desiredName, existingNames);
	const shouldAppendName = finalName !== undefined && finalName !== meta.sessionName;

	const rewritten = rewriteSessionJsonlContent({
		rawContent,
		sourcePath: resolvedInput,
		newSessionId: newRootId,
		targetCwd: resolvedCwd,
		appendSessionName: shouldAppendName ? finalName : undefined,
	});

	const targetSessionFile = join(targetSessionDir, `${newRootId}.jsonl`);
	const tempFile = join(targetSessionDir, `.${newRootId}.jsonl.tmp-${randomUUID()}`);
	try {
		await writeFile(tempFile, rewritten, { encoding: "utf8", mode: 0o600 });
		await rename(tempFile, targetSessionFile);
	} catch (error) {
		await rm(tempFile, { force: true }).catch(() => {});
		throw error;
	}

	return {
		sessionId: newRootId,
		sessionPath: targetSessionFile,
		cwd: resolvedCwd,
		...(finalName ? { sessionName: finalName } : {}),
		subagentCount: 0,
		restoredKernelState: false,
		warnings,
	};
}

function remapArtifactSegments(
	relSegments: readonly string[],
	idMap: ReadonlyMap<string, string>,
): { mappedSegments: string[]; ownerOldSessionId?: string } {
	const mapped = [...relSegments];
	let ownerOldSessionId: string | undefined;
	for (let i = 0; i < mapped.length - 1; i++) {
		if (mapped[i] === "session-artifacts") {
			const oldId = mapped[i + 1]!;
			if (idMap.has(oldId)) {
				ownerOldSessionId = oldId;
				mapped[i + 1] = idMap.get(oldId)!;
			}
		}
	}
	return { mappedSegments: mapped, ownerOldSessionId };
}

export async function importSessionBundle(options: ImportSessionBundleOptions): Promise<ImportSessionBundleResult> {
	const resolvedInput = resolve(expandTildePath(options.inputPath));
	if (!existsSync(resolvedInput)) {
		throw new SessionImportFileNotFoundError(resolvedInput);
	}
	const inputStat = await stat(resolvedInput);
	if (!inputStat.isFile()) {
		throw new Error(`Import path is not a file: ${resolvedInput}`);
	}

	if (!(await isSessionBundleFile(resolvedInput))) {
		return importStandaloneJsonl(options);
	}

	const resolvedAgentDir = options.agentDir ? resolve(expandTildePath(options.agentDir)) : getAgentDir();
	const stagingDir = join(resolvedAgentDir, "tmp", `import-${randomUUID()}`);
	const extractDir = join(stagingDir, "extracted");
	const outputStageDir = join(stagingDir, "prepared");
	const warnings: string[] = [];

	let committedSessionFile: string | undefined;
	let committedArtifactDir: string | undefined;

	try {
		const extractedFiles = await extractTarGzArchive(resolvedInput, extractDir);
		const manifestEntry = extractedFiles.get("manifest.json");
		if (!manifestEntry) {
			throw new Error("Invalid session bundle: missing manifest.json");
		}
		let parsedManifestJson: unknown;
		try {
			parsedManifestJson = JSON.parse(await readFile(manifestEntry.diskPath, "utf8"));
		} catch (error) {
			throw new Error(
				`Invalid session bundle: failed to parse manifest.json: ${error instanceof Error ? error.message : String(error)}`,
			);
		}
		const manifest = validateManifest(parsedManifestJson, extractedFiles);

		const resolvedCwd = resolveImportCwd(options.cwdOverride, manifest.originalCwd, warnings);
		const rawTargetSessionDir = options.sessionDir
			? resolve(expandTildePath(options.sessionDir))
			: getDefaultSessionDir(resolvedCwd, resolvedAgentDir);
		await mkdir(rawTargetSessionDir, { recursive: true });
		const targetSessionDir = canonicalizeDir(rawTargetSessionDir);

		const idPolicy = options.idPolicy ?? "remap";
		const idMap = new Map<string, string>();
		const usedIds = new Set<string>();

		let newRootId: string;
		if (idPolicy === "preserve") {
			newRootId = manifest.rootSessionId;
			const targetFile = join(targetSessionDir, `${newRootId}.jsonl`);
			const targetArtifacts = getSessionArtifactPath(targetSessionDir, newRootId);
			if (existsSync(targetFile) || existsSync(targetArtifacts)) {
				throw new Error(
					`Cannot import with idPolicy "preserve": session "${newRootId}" already exists in ${targetSessionDir}`,
				);
			}
			usedIds.add(newRootId);
		} else {
			newRootId = mintUniqueSessionId(targetSessionDir, usedIds);
		}
		idMap.set(manifest.rootSessionId, newRootId);

		const sortedEdges = [...manifest.subagentEdges].sort(
			(left, right) => left.depth - right.depth || left.relativeDir.localeCompare(right.relativeDir),
		);

		// Validate parent topology and allocate subagent session IDs
		const knownOldIds = new Set<string>([manifest.rootSessionId]);
		for (const edge of sortedEdges) {
			if (!knownOldIds.has(edge.parentSessionId)) {
				throw new Error(
					`Invalid session bundle: subagent "${edge.childId}" references unknown parentSessionId "${edge.parentSessionId}"`,
				);
			}
			if (knownOldIds.has(edge.childSessionId)) {
				throw new Error(`Invalid session bundle: duplicate childSessionId "${edge.childSessionId}"`);
			}
			const newChildId =
				idPolicy === "preserve" ? edge.childSessionId : mintUniqueSessionId(targetSessionDir, usedIds);
			usedIds.add(newChildId);
			idMap.set(edge.childSessionId, newChildId);
			knownOldIds.add(edge.childSessionId);
		}

		const targetSessionFile = join(targetSessionDir, `${newRootId}.jsonl`);
		const targetArtifactDir = getSessionArtifactPath(targetSessionDir, newRootId);

		const sessionFileByOldId = new Map<string, string>([[manifest.rootSessionId, targetSessionFile]]);
		const sessionFileByNewId = new Map<string, string>([[newRootId, targetSessionFile]]);
		const edgeByRelativeFile = new Map<string, SessionBundleSubagentEdge>();
		const edgeByRelativeDir = new Map<string, SessionBundleSubagentEdge>();
		const targetDirByEdge = new Map<SessionBundleSubagentEdge, string>();

		for (const edge of sortedEdges) {
			const relUnderArtifacts = edge.relativeDir.slice("artifacts/".length);
			const targetChildDir = join(targetArtifactDir, ...relUnderArtifacts.split("/"));
			const newChildId = idMap.get(edge.childSessionId)!;
			const targetChildFile = join(targetChildDir, `${newChildId}.jsonl`);
			sessionFileByOldId.set(edge.childSessionId, targetChildFile);
			sessionFileByNewId.set(newChildId, targetChildFile);
			edgeByRelativeFile.set(edge.relativeFile, edge);
			edgeByRelativeDir.set(edge.relativeDir, edge);
			targetDirByEdge.set(edge, targetChildDir);
		}

		// Disambiguate root session name against existing root sessions
		const rootSourceFile = extractedFiles.get("session.jsonl")!.diskPath;
		const rootRawContent = await readFile(rootSourceFile, "utf8");
		const rootEntries = parseSessionEntries(rootRawContent);
		const rootMeta = parseSessionMetadataFromEntries(rootEntries, rootSourceFile);

		const existingNames = await listExistingRootSessionNames(targetSessionDir);
		const desiredName = options.nameOverride?.trim() || manifest.sessionName?.trim() || rootMeta.sessionName;
		const finalRootName = disambiguateSessionName(desiredName, existingNames);
		const shouldAppendRootName = finalRootName !== undefined && finalRootName !== rootMeta.sessionName;

		await mkdir(outputStageDir, { recursive: true, mode: 0o700 });
		const stagedRootSessionFile = join(outputStageDir, `${newRootId}.jsonl`);
		const rewrittenRootContent = rewriteSessionJsonlContent({
			rawContent: rootRawContent,
			sourcePath: rootSourceFile,
			newSessionId: newRootId,
			targetCwd: resolvedCwd,
			appendSessionName: shouldAppendRootName ? finalRootName : undefined,
		});
		await writeFile(stagedRootSessionFile, rewrittenRootContent, { encoding: "utf8", mode: 0o600 });

		// Stage and transform artifacts
		const stagedArtifactsRoot = join(outputStageDir, "artifacts");
		let hasAnyStagedArtifact = false;
		let restoredKernelState = false;
		let skippedKernelState = false;
		let pausedScheduledJobsCount = 0;
		const allowKernelRestore = options.includeKernelState === true && manifest.includesKernelState === true;
		const effectiveChildIdByEdge = new Map<SessionBundleSubagentEdge, string>();

		for (const fileEntry of manifest.files) {
			if (fileEntry.path === "session.jsonl") continue;
			if (!fileEntry.path.startsWith("artifacts/")) continue;

			const extracted = extractedFiles.get(fileEntry.path)!;
			const base = basename(fileEntry.path);

			// Handle kernel state opt-in gating
			if (KERNEL_STATE_FILENAMES.has(base)) {
				if (!allowKernelRestore) {
					skippedKernelState = true;
					continue;
				}
				restoredKernelState = true;
			}

			const relUnderArtifacts = fileEntry.path.slice("artifacts/".length);
			const relSegments = relUnderArtifacts.split("/");

			// 1. Subagent transcript JSONL
			const subagentEdge = edgeByRelativeFile.get(fileEntry.path);
			if (subagentEdge) {
				const newChildId = idMap.get(subagentEdge.childSessionId)!;
				const parentTargetFile = sessionFileByOldId.get(subagentEdge.parentSessionId)!;
				const childRelDirSegments = subagentEdge.relativeDir.slice("artifacts/".length).split("/");
				const destPath = join(stagedArtifactsRoot, ...childRelDirSegments, `${newChildId}.jsonl`);
				await mkdir(dirname(destPath), { recursive: true, mode: 0o700 });
				const childRaw = await readFile(extracted.diskPath, "utf8");
				const rewrittenChild = rewriteSessionJsonlContent({
					rawContent: childRaw,
					sourcePath: extracted.diskPath,
					newSessionId: newChildId,
					targetCwd: resolvedCwd,
					newParentSessionPath: parentTargetFile,
					rlmDepth: subagentEdge.depth,
				});
				await writeFile(destPath, rewrittenChild, { encoding: "utf8", mode: 0o600 });
				hasAnyStagedArtifact = true;
				continue;
			}

			const { mappedSegments, ownerOldSessionId } = remapArtifactSegments(relSegments, idMap);
			const destPath = join(stagedArtifactsRoot, ...mappedSegments);
			await mkdir(dirname(destPath), { recursive: true, mode: 0o700 });

			// 2. rlm-subagent.json display metadata
			if (base === RLM_SUBAGENT_DISPLAY_FILENAME) {
				const parentArchiveDir = fileEntry.path.slice(0, -(base.length + 1));
				const dirEdge = edgeByRelativeDir.get(parentArchiveDir);
				const rawText = await readFile(extracted.diskPath, "utf8");
				if (dirEdge) {
					try {
						const parsedDisplay = JSON.parse(rawText) as Record<string, unknown>;
						if (parsedDisplay && typeof parsedDisplay === "object") {
							const targetChildDir = targetDirByEdge.get(dirEdge)!;
							const targetChildFile = sessionFileByOldId.get(dirEdge.childSessionId)!;
							const displayChildId = toSafeChildId(parsedDisplay.childId);
							// Legacy bundles exported before the childId fix stripped "sub-" in the manifest while
							// rlm-subagent.json retained runtime's "sub-<hex>" childId. Keep both sides aligned so
							// post-import daemon hydration matches display.childId === edge.childId.
							const effectiveChildId =
								displayChildId === `sub-${dirEdge.childId}` ? displayChildId : dirEdge.childId;
							effectiveChildIdByEdge.set(dirEdge, effectiveChildId);
							parsedDisplay.childId = effectiveChildId;
							parsedDisplay.sessionDir = targetChildDir;
							parsedDisplay.sessionFile = targetChildFile;
							if (dirEdge.name && typeof parsedDisplay.sessionName === "string") {
								parsedDisplay.sessionName = dirEdge.name;
							}
							await writeFile(destPath, `${JSON.stringify(parsedDisplay)}\n`, { encoding: "utf8", mode: 0o600 });
							hasAnyStagedArtifact = true;
							continue;
						}
					} catch {
						// Fall through to verbatim copy if malformed
					}
				}
				await cp(extracted.diskPath, destPath);
				hasAnyStagedArtifact = true;
				continue;
			}

			// 3. semantic-edges.jsonl (root and subagents)
			if (base === SEMANTIC_EDGES_LEDGER_FILENAME) {
				const rawEdges = await readFile(extracted.diskPath, "utf8");
				const rewrittenEdges = rewriteSemanticEdgesContent(rawEdges, idMap);
				await writeFile(destPath, rewrittenEdges, { encoding: "utf8", mode: 0o600 });
				hasAnyStagedArtifact = true;
				continue;
			}

			// 4. scheduled-jobs.json (root and subagents)
			if (base === SESSION_SCHEDULED_JOBS_FILENAME) {
				const parentArchiveDir = fileEntry.path.slice(0, -(base.length + 1));
				const dirEdge = edgeByRelativeDir.get(parentArchiveDir);
				const effectiveOldId = ownerOldSessionId ?? dirEdge?.childSessionId ?? manifest.rootSessionId;
				const effectiveNewId = idMap.get(effectiveOldId) ?? newRootId;
				const effectiveSessionFile = sessionFileByNewId.get(effectiveNewId) ?? targetSessionFile;

				const rawJobs = await readFile(extracted.diskPath, "utf8");
				const { content: rewrittenJobs, pausedCount } = rewriteScheduledJobsContent({
					rawContent: rawJobs,
					idMap,
					sessionFileByNewId,
					defaultSessionId: effectiveNewId,
					defaultSessionFile: effectiveSessionFile,
					targetCwd: resolvedCwd,
				});
				pausedScheduledJobsCount += pausedCount;
				await writeFile(destPath, rewrittenJobs, { encoding: "utf8", mode: 0o600 });
				hasAnyStagedArtifact = true;
				continue;
			}

			// 5. All other verified files (local harness_state.json, opted-in kernel state, safe subagent artifacts)
			await cp(extracted.diskPath, destPath);
			hasAnyStagedArtifact = true;
		}

		if (skippedKernelState) {
			warnings.push(
				"Skipped Python kernel state snapshot(s) in bundle; pass includeKernelState: true (--include-kernel) to restore them.",
			);
		}
		if (restoredKernelState && manifest.sourcePlatform && manifest.sourcePlatform !== process.platform) {
			warnings.push(
				`Restored Python kernel state exported on "${manifest.sourcePlatform}" onto "${process.platform}"; pickled objects may fail to deserialize across platforms or Python versions.`,
			);
		}
		if (pausedScheduledJobsCount > 0) {
			warnings.push(
				`Paused ${pausedScheduledJobsCount} active scheduled job(s) from the imported bundle to prevent unintended automatic execution.`,
			);
		}

		// Commit artifacts and root session cleanly (rollback on any failure)
		if (hasAnyStagedArtifact) {
			await moveCrossDevice(stagedArtifactsRoot, targetArtifactDir);
			committedArtifactDir = targetArtifactDir;
		}
		await moveCrossDevice(stagedRootSessionFile, targetSessionFile);
		committedSessionFile = targetSessionFile;

		if (sortedEdges.length > 0) {
			const ledger = new RlmSpawnLedger(resolvedAgentDir, targetSessionDir);
			for (const edge of sortedEdges) {
				const parentFile = sessionFileByOldId.get(edge.parentSessionId)!;
				const childFile = sessionFileByOldId.get(edge.childSessionId)!;
				const effectiveChildId = effectiveChildIdByEdge.get(edge) ?? edge.childId;
				await ledger.appendSpawn({
					childId: effectiveChildId,
					parent: parentFile,
					child: childFile,
					depth: edge.depth,
					name: edge.name || effectiveChildId,
				});
			}
			await ledger.flush();
		}

		return {
			sessionId: newRootId,
			sessionPath: targetSessionFile,
			cwd: resolvedCwd,
			...(finalRootName ? { sessionName: finalRootName } : {}),
			subagentCount: sortedEdges.length,
			restoredKernelState,
			warnings,
		};
	} catch (error) {
		if (committedSessionFile) {
			await rm(committedSessionFile, { force: true }).catch(() => {});
		}
		if (committedArtifactDir) {
			await rm(committedArtifactDir, { recursive: true, force: true }).catch(() => {});
		}
		throw error;
	} finally {
		await rm(stagingDir, { recursive: true, force: true }).catch(() => {});
	}
}

/**
 * Tight check for daemons that do not implement Rev-33 session bundle RPCs.
 * Intentionally excludes arbitrary errors containing "unsupported" (such as
 * archive security or format-version rejections) so validation failures never
 * fall back to local re-parsing.
 */
export function isUnsupportedSessionBundleCommand(
	error: unknown,
	command: "export_session_bundle" | "import_session_bundle",
): boolean {
	if (!(error instanceof Error)) return false;
	if (error.name === "DaemonCapabilityUnavailableError") {
		const typed = error as Error & { command?: unknown; capability?: unknown };
		if (typed.command === command || typed.capability === "session_bundle") {
			return true;
		}
	}
	return error.message.includes(`Unknown daemon command: ${command}`);
}
