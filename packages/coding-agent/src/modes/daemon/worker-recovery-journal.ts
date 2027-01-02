import { chmodSync, closeSync, fsyncSync, mkdirSync, openSync, readFileSync, writeSync } from "node:fs";
import { dirname } from "node:path";
import { writeFileAtomicSync } from "../../utils/atomic-file.js";

export interface WorkerRecoveryRecord {
	version: 1;
	activeSessionId: string;
	sessionId: string;
	sessionFile?: string;
	busy: boolean;
	operation: string;
	recordedAt: string;
}

function isClosedRecoveryOperation(operation: string): boolean {
	return operation.startsWith("closed:");
}

function parseRecords(path: string): Map<string, WorkerRecoveryRecord> {
	const latest = new Map<string, WorkerRecoveryRecord>();
	let contents: string;
	try {
		contents = readFileSync(path, "utf8");
	} catch (error) {
		if ((error as NodeJS.ErrnoException).code === "ENOENT") {
			return latest;
		}
		throw error;
	}
	for (const line of contents.split("\n")) {
		if (!line) {
			continue;
		}
		let parsed: unknown;
		try {
			parsed = JSON.parse(line);
		} catch {
			continue;
		}
		if (!parsed || typeof parsed !== "object" || Array.isArray(parsed)) {
			continue;
		}
		const record = parsed as Partial<WorkerRecoveryRecord>;
		if (
			record.version === 1 &&
			typeof record.activeSessionId === "string" &&
			typeof record.sessionId === "string" &&
			(record.sessionFile === undefined || typeof record.sessionFile === "string") &&
			typeof record.busy === "boolean" &&
			typeof record.operation === "string"
		) {
			if (!record.busy && isClosedRecoveryOperation(record.operation)) {
				latest.delete(record.activeSessionId);
			} else {
				latest.set(record.activeSessionId, record as WorkerRecoveryRecord);
			}
		}
	}
	return latest;
}

export class WorkerRecoveryJournal {
	private readonly latest: Map<string, WorkerRecoveryRecord>;

	constructor(private readonly path: string) {
		mkdirSync(dirname(path), { recursive: true, mode: 0o700 });
		this.latest = parseRecords(path);
	}

	record(input: Omit<WorkerRecoveryRecord, "version" | "recordedAt">): void {
		const previous = this.latest.get(input.activeSessionId);
		const closed = !input.busy && isClosedRecoveryOperation(input.operation);
		if (closed) {
			if (!previous) {
				return;
			}
		} else if (
			previous?.sessionId === input.sessionId &&
			previous.busy === input.busy &&
			previous.operation === input.operation &&
			previous.sessionFile === input.sessionFile
		) {
			return;
		}
		const record: WorkerRecoveryRecord = {
			version: 1,
			...input,
			recordedAt: new Date().toISOString(),
		};
		if (closed) {
			this.latest.delete(input.activeSessionId);
		} else {
			this.latest.set(record.activeSessionId, record);
		}
		try {
			if (this.allIdle()) {
				this.compact();
			} else {
				this.append(record);
			}
		} catch (error) {
			if (previous) {
				this.latest.set(input.activeSessionId, previous);
			} else {
				this.latest.delete(input.activeSessionId);
			}
			throw error;
		}
	}

	delete(activeSessionId: string): boolean {
		const existing = this.latest.get(activeSessionId);
		if (!existing) {
			return false;
		}
		this.record({
			activeSessionId: existing.activeSessionId,
			sessionId: existing.sessionId,
			...(existing.sessionFile !== undefined ? { sessionFile: existing.sessionFile } : {}),
			busy: false,
			operation: "closed:pruned",
		});
		return true;
	}

	getLatest(): WorkerRecoveryRecord[] {
		return [...this.latest.values()];
	}

	static readLatest(path: string): WorkerRecoveryRecord[] {
		return [...parseRecords(path).values()];
	}

	private allIdle(): boolean {
		for (const entry of this.latest.values()) {
			if (entry.busy) {
				return false;
			}
		}
		return true;
	}

	private append(record: WorkerRecoveryRecord): void {
		const descriptor = openSync(this.path, "a", 0o600);
		try {
			writeSync(descriptor, `${JSON.stringify(record)}\n`);
			fsyncSync(descriptor);
		} finally {
			closeSync(descriptor);
		}
		chmodSync(this.path, 0o600);
	}

	private compact(): void {
		const serialized =
			this.latest.size === 0
				? ""
				: `${[...this.latest.values()].map((record) => JSON.stringify(record)).join("\n")}\n`;
		writeFileAtomicSync(this.path, serialized, { mode: 0o600, fsync: true, fsyncDir: true });
	}
}
