/**
 * Wire protocol types for the Prime Agent GUI host bridge.
 *
 * Transport: newline-delimited JSON (NDJSON), UTF-8, over a Windows Named Pipe
 * or Unix domain socket. Clients send RpcRequest frames; the host replies with
 * exactly one RpcResponse per request id and may push RpcEvent frames at any time.
 */

export interface RpcRequest {
	id: string;
	method: string;
	params?: Record<string, unknown>;
}

export interface RpcErrorBody {
	code: string;
	message: string;
}

export interface RpcResponse {
	id: string;
	ok: boolean;
	result?: unknown;
	error?: RpcErrorBody;
}

export interface RpcEvent {
	event: string;
	sessionId?: string;
	data: unknown;
}

export interface ImageInput {
	mimeType: string;
	dataBase64: string;
}

export interface OutputImage {
	mimeType: string;
	dataBase64: string;
	path?: string;
}

export interface PythonExecParams {
	code: string;
	sessionId?: string;
	silent?: boolean;
	timeoutMs?: number;
}

export interface PythonExecResult {
	stdout: string;
	stderr: string;
	/** Text of the trailing expression value (from daemon UserPythonResult.result). */
	result?: string;
	resultRepr?: string;
	images?: OutputImage[];
	durationMs: number;
	error?: string;
	kernelSource?: "daemon" | "fallback-isolated";
}

export interface InspectVariableInfo {
	name: string;
	type: string;
	reprPreview: string;
	shape?: string;
	added?: boolean;
	modified?: boolean;
	kind?: "scalar" | "dataframe" | "image" | "other";
}

export interface InspectImagePayload {
	mimeType: "image/png";
	dataBase64: string;
}

export interface InspectDataFrameSample {
	columns: string[];
	rows: unknown[][];
	rowCount: number;
	colCount: number;
	totalRows: number;
	totalCols: number;
	truncated: boolean;
}

export interface InspectVariableDetail extends InspectVariableInfo {
	value?: unknown;
	image?: InspectImagePayload;
	dataframe?: InspectDataFrameSample;
}

export interface InspectTargetIds {
	sessionId?: string;
	activeSessionId?: string;
	agentId?: string;
}

export interface InspectListParams extends InspectTargetIds {}

export interface InspectEvalParams extends InspectTargetIds {
	name?: string;
	expr?: string;
}

export interface InspectAssignParams extends InspectTargetIds {
	name?: string;
	value?: unknown;
	code?: string;
}

export interface InspectDeleteParams extends InspectTargetIds {
	name?: string;
}

export type ExtensionUiResponseParams =
	| { requestId: string; sessionId?: string; value: string }
	| { requestId: string; sessionId?: string; confirmed: boolean }
	| { requestId: string; sessionId?: string; cancelled: true };

export type RpcEventSink = (event: RpcEvent) => void;

export class BridgeError extends Error {
	readonly code: string;

	constructor(code: string, message: string) {
		super(message);
		this.name = "BridgeError";
		this.code = code;
	}
}

export function isRecord(value: unknown): value is Record<string, unknown> {
	return typeof value === "object" && value !== null && !Array.isArray(value);
}

export function asString(value: unknown): string | undefined {
	return typeof value === "string" ? value : undefined;
}

export function requireString(value: unknown, name: string): string {
	if (typeof value !== "string") {
		throw new BridgeError("invalid_params", `Parameter "${name}" must be a string`);
	}
	return value;
}

export function toErrorBody(error: unknown): RpcErrorBody {
	if (error instanceof BridgeError) {
		return { code: error.code, message: error.message };
	}
	if (error instanceof Error) {
		const code = error.name && error.name !== "Error" ? error.name : "internal_error";
		return { code, message: error.message };
	}
	return { code: "internal_error", message: String(error) };
}
