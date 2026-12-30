import { chmodSync, closeSync, fstatSync, fsyncSync, mkdirSync, openSync, readSync, writeSync } from "node:fs";
import { dirname } from "node:path";
import { writeFileAtomicSync } from "../../utils/atomic-file.js";
import type { DaemonClientId, DaemonCommandId, DaemonResponse } from "./daemon-protocol.js";

interface ReceivedRecord {
	version: 1;
	type: "received";
	key: string;
	clientId: DaemonClientId;
	commandId: DaemonCommandId;
	commandType: string;
	recordedAt: string;
}

interface ResultRecord {
	version: 1;
	type: "result";
	key: string;
	response: DaemonResponse;
	recordedAt: string;
}

interface AcknowledgedRecord {
	version: 1;
	type: "acknowledged";
	key: string;
	recordedAt: string;
}

type JournalRecord = ReceivedRecord | ResultRecord | AcknowledgedRecord;

interface JournalEntry {
	received: ReceivedRecord;
	receivedAtMs: number;
	response?: DaemonResponse;
	responseRecordedAtMs?: number;
	responsePersisted?: boolean;
	loadedFromDisk: boolean;
}

export type CommandJournalBeginResult =
	| { status: "new" }
	| { status: "pending" }
	| { status: "complete"; response: DaemonResponse };

export interface CommandRecoveryJournalOptions {
	compactAfterRecords?: number;
	compactAfterBytes?: number;
	unackedEntryTtlMs?: number;
	maxResponseBytes?: number;
	maxLineBytes?: number;
	now?: () => number;
}

export const COMPACT_AFTER_RECORDS = 4096;
export const COMPACT_AFTER_BYTES = 4 * 1024 * 1024;
export const UNACKED_ENTRY_TTL_MS = 30 * 60 * 1000;
export const MAX_JOURNAL_RESPONSE_BYTES = 2 * 1024 * 1024;
const MAX_JOURNAL_LINE_BYTES = 16 * 1024 * 1024;
const JOURNAL_READ_CHUNK_BYTES = 64 * 1024;

export function createCommandIdempotencyKey(clientId: DaemonClientId, commandId: DaemonCommandId): string {
	return JSON.stringify([clientId, commandId]);
}

function parseTimestampMs(timestamp: unknown, fallbackMs: number): number {
	if (typeof timestamp !== "string") {
		return fallbackMs;
	}
	const parsed = Date.parse(timestamp);
	return Number.isFinite(parsed) ? parsed : fallbackMs;
}

/**
 * Append-only command journal used at the supervisor boundary. A received
 * record is durable before a mutating command is dispatched; a missing result
 * after a crash is therefore treated as uncertain and is never replayed.
 */
export class CommandRecoveryJournal {
	private readonly entries = new Map<string, JournalEntry>();
	private readonly compactAfterRecords: number;
	private readonly compactAfterBytes: number;
	private readonly unackedEntryTtlMs: number;
	private readonly maxResponseBytes: number;
	private readonly maxLineBytes: number;
	private readonly now: () => number;
	private recordCount = 0;
	private fileBytes = 0;

	constructor(
		private readonly path: string,
		options: CommandRecoveryJournalOptions = {},
	) {
		this.compactAfterRecords = options.compactAfterRecords ?? COMPACT_AFTER_RECORDS;
		this.compactAfterBytes = options.compactAfterBytes ?? COMPACT_AFTER_BYTES;
		this.unackedEntryTtlMs = options.unackedEntryTtlMs ?? UNACKED_ENTRY_TTL_MS;
		this.maxResponseBytes = options.maxResponseBytes ?? MAX_JOURNAL_RESPONSE_BYTES;
		this.maxLineBytes = options.maxLineBytes ?? MAX_JOURNAL_LINE_BYTES;
		this.now = options.now ?? (() => Date.now());
		mkdirSync(dirname(path), { recursive: true, mode: 0o700 });
		this.load();
	}

	lookup(
		clientId: DaemonClientId,
		commandId: DaemonCommandId,
	): Exclude<CommandJournalBeginResult, { status: "new" }> | undefined {
		this.pruneExpiredEntries();
		const existing = this.entries.get(createCommandIdempotencyKey(clientId, commandId));
		if (existing?.response) {
			return { status: "complete", response: existing.response };
		}
		return existing ? { status: "pending" } : undefined;
	}

	begin(clientId: DaemonClientId, commandId: DaemonCommandId, commandType: string): CommandJournalBeginResult {
		const key = createCommandIdempotencyKey(clientId, commandId);
		const existing = this.lookup(clientId, commandId);
		if (existing) return existing;
		const recordedAtMs = this.now();
		const received: ReceivedRecord = {
			version: 1,
			type: "received",
			key,
			clientId,
			commandId,
			commandType,
			recordedAt: new Date(recordedAtMs).toISOString(),
		};
		this.append(received);
		this.entries.set(key, { received, receivedAtMs: recordedAtMs, loadedFromDisk: false });
		return { status: "new" };
	}

	recordResult(clientId: DaemonClientId, commandId: DaemonCommandId, response: DaemonResponse): void {
		const key = createCommandIdempotencyKey(clientId, commandId);
		const entry = this.entries.get(key);
		if (!entry) {
			throw new Error(`Cannot record a result before command receipt: ${key}`);
		}
		const recordedAtMs = this.now();
		const record: ResultRecord = {
			version: 1,
			type: "result",
			key,
			response,
			recordedAt: new Date(recordedAtMs).toISOString(),
		};
		const serialized = `${JSON.stringify(record)}\n`;
		const serializedBytes = Buffer.byteLength(serialized, "utf8");
		entry.response = response;
		entry.responseRecordedAtMs = recordedAtMs;
		if (serializedBytes <= this.maxResponseBytes) {
			this.appendSerialized(serialized, serializedBytes);
			entry.responsePersisted = true;
		} else {
			// Keep the response in memory for in-process duplicate retries without bloating the journal on disk;
			// after a crash the missing on-disk result keeps the command safely uncertain (never replayed).
			entry.responsePersisted = false;
		}
		const expired = this.pruneExpiredEntries();
		if (expired || this.shouldCompact()) {
			this.compact();
		}
	}

	acknowledge(clientId: DaemonClientId, commandId: DaemonCommandId): void {
		const key = createCommandIdempotencyKey(clientId, commandId);
		if (!this.entries.has(key)) {
			return;
		}
		this.append({
			version: 1,
			type: "acknowledged",
			key,
			recordedAt: new Date(this.now()).toISOString(),
		});
		this.entries.delete(key);
		const expired = this.pruneExpiredEntries();
		if (this.entries.size === 0 || expired || this.shouldCompact()) {
			this.compact();
		}
	}

	private shouldCompact(): boolean {
		return this.recordCount >= this.compactAfterRecords || this.fileBytes >= this.compactAfterBytes;
	}

	private pruneExpiredEntries(): boolean {
		const now = this.now();
		let pruned = false;
		for (const [key, entry] of this.entries) {
			if (entry.response !== undefined) {
				const completedAt = entry.responseRecordedAtMs ?? entry.receivedAtMs;
				if (now - completedAt >= this.unackedEntryTtlMs) {
					this.entries.delete(key);
					pruned = true;
				}
				continue;
			}
			// Only expire orphaned pending records loaded from disk (prior crashed process).
			// Live in-process pending commands may run for hours and must never be dropped mid-flight.
			if (entry.loadedFromDisk && now - entry.receivedAtMs >= this.unackedEntryTtlMs) {
				this.entries.delete(key);
				pruned = true;
			}
		}
		return pruned;
	}

	private load(): void {
		let descriptor: number;
		try {
			descriptor = openSync(this.path, "r");
		} catch (error) {
			if ((error as NodeJS.ErrnoException).code === "ENOENT") {
				return;
			}
			throw error;
		}

		let hadDeadOrInvalidRecords = false;
		const fallbackNow = this.now();
		const processLine = (line: string) => {
			if (!line) {
				return;
			}
			let record: JournalRecord;
			try {
				record = JSON.parse(line) as JournalRecord;
			} catch {
				// A crash may leave a truncated final append or corrupt line.
				hadDeadOrInvalidRecords = true;
				return;
			}
			if (record.version !== 1 || typeof record.key !== "string") {
				hadDeadOrInvalidRecords = true;
				return;
			}
			this.recordCount++;
			if (record.type === "received") {
				if (
					typeof record.clientId === "string" &&
					typeof record.commandId === "string" &&
					typeof record.commandType === "string"
				) {
					this.entries.set(record.key, {
						received: record,
						receivedAtMs: parseTimestampMs(record.recordedAt, fallbackNow),
						loadedFromDisk: true,
					});
				} else {
					hadDeadOrInvalidRecords = true;
				}
				return;
			}
			if (record.type === "acknowledged") {
				this.entries.delete(record.key);
				hadDeadOrInvalidRecords = true;
				return;
			}
			const entry = this.entries.get(record.key);
			if (entry && record.response?.type === "response") {
				entry.response = record.response;
				entry.responseRecordedAtMs = parseTimestampMs(record.recordedAt, entry.receivedAtMs);
				entry.responsePersisted = true;
			} else {
				hadDeadOrInvalidRecords = true;
			}
		};

		try {
			this.fileBytes = fstatSync(descriptor).size;
			const chunk = Buffer.allocUnsafe(JOURNAL_READ_CHUNK_BYTES);
			let lineChunks: Buffer[] = [];
			let lineBytes = 0;
			let skippingOversizedLine = false;

			while (true) {
				const bytesRead = readSync(descriptor, chunk, 0, chunk.length, null);
				if (bytesRead === 0) {
					break;
				}
				let start = 0;
				while (start < bytesRead) {
					const newlineIndex = chunk.indexOf(0x0a, start);
					const sliceEnd = newlineIndex !== -1 && newlineIndex < bytesRead ? newlineIndex : bytesRead;
					const sliceLen = sliceEnd - start;
					if (!skippingOversizedLine && sliceLen > 0) {
						if (lineBytes + sliceLen > this.maxLineBytes) {
							lineChunks = [];
							lineBytes = 0;
							skippingOversizedLine = true;
							hadDeadOrInvalidRecords = true;
						} else {
							lineChunks.push(Buffer.from(chunk.subarray(start, sliceEnd)));
							lineBytes += sliceLen;
						}
					}
					if (newlineIndex !== -1 && newlineIndex < bytesRead) {
						if (!skippingOversizedLine && lineBytes > 0) {
							const raw = lineChunks.length === 1 ? lineChunks[0]! : Buffer.concat(lineChunks, lineBytes);
							processLine(raw.toString("utf8").replace(/\r$/, ""));
						}
						lineChunks = [];
						lineBytes = 0;
						skippingOversizedLine = false;
						start = newlineIndex + 1;
					} else {
						start = bytesRead;
					}
				}
			}
			if (!skippingOversizedLine && lineBytes > 0) {
				const raw = lineChunks.length === 1 ? lineChunks[0]! : Buffer.concat(lineChunks, lineBytes);
				processLine(raw.toString("utf8").replace(/\r$/, ""));
			}
		} finally {
			closeSync(descriptor);
		}

		const expiredAny = this.pruneExpiredEntries();
		if (hadDeadOrInvalidRecords || expiredAny || this.shouldCompact()) {
			this.compact();
		}
	}

	private append(record: JournalRecord): void {
		const serialized = `${JSON.stringify(record)}\n`;
		this.appendSerialized(serialized, Buffer.byteLength(serialized, "utf8"));
	}

	private appendSerialized(serialized: string, byteLength: number): void {
		const descriptor = openSync(this.path, "a", 0o600);
		try {
			writeSync(descriptor, serialized);
			fsyncSync(descriptor);
		} finally {
			closeSync(descriptor);
		}
		chmodSync(this.path, 0o600);
		this.recordCount++;
		this.fileBytes += byteLength;
	}

	private compact(): void {
		this.pruneExpiredEntries();
		const records: JournalRecord[] = [];
		for (const [key, entry] of this.entries) {
			records.push(entry.received);
			if (entry.response && entry.responsePersisted !== false) {
				records.push({
					version: 1,
					type: "result",
					key,
					response: entry.response,
					recordedAt: new Date(entry.responseRecordedAtMs ?? this.now()).toISOString(),
				});
			}
		}
		const serialized = records.length > 0 ? `${records.map((record) => JSON.stringify(record)).join("\n")}\n` : "";
		writeFileAtomicSync(this.path, serialized, {
			mode: 0o600,
			fsync: true,
			fsyncDir: true,
		});
		this.recordCount = records.length;
		this.fileBytes = Buffer.byteLength(serialized, "utf8");
	}
}
