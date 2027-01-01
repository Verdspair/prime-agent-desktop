import { copyFile, mkdir } from "node:fs/promises";
import { basename, dirname, resolve } from "node:path";
import chalk from "chalk";
import { APP_NAME, expandTildePath } from "../config.js";
import { exportFromFile } from "../core/export-html/index.js";
import {
	type ExportSessionBundleResult,
	exportSessionBundle,
	type ImportSessionBundleResult,
	importSessionBundle,
} from "../core/session-bundle.js";
import { SessionManager } from "../core/session-manager.js";
import {
	looksLikeSessionPath,
	resolveSessionPath,
	SessionSelectorAmbiguousError,
	SessionSelectorNotFoundError,
} from "../core/session-resolver.js";

export type ExportSessionFormat = "bundle" | "html" | "jsonl";

export interface ExportCommandOptions {
	session: string;
	outputPath?: string;
	format: ExportSessionFormat;
	includeKernelState: boolean;
	includeSubagents: boolean;
	json: boolean;
	sessionDir?: string;
}

export interface ImportCommandOptions {
	inputPath: string;
	cwd?: string;
	name?: string;
	idPolicy: "remap" | "preserve";
	includeKernelState: boolean;
	open: boolean;
	json: boolean;
	sessionDir?: string;
	daemonSocket?: string;
	offline: boolean;
}

export function parseExportCommandArgs(args: readonly string[]): ExportCommandOptions {
	let format: ExportSessionFormat = "bundle";
	let includeKernelState = false;
	let includeSubagents = true;
	let json = false;
	let sessionDir: string | undefined;
	const positionals: string[] = [];
	let endOfOptions = false;

	for (let i = 0; i < args.length; i++) {
		const arg = args[i]!;
		if (endOfOptions) {
			positionals.push(arg);
			continue;
		}
		if (arg === "--") {
			endOfOptions = true;
			continue;
		}
		if (arg === "--format") {
			const next = args[++i];
			if (!next || next.startsWith("-")) {
				throw new Error("--format requires a value (bundle, html, or jsonl)");
			}
			format = parseExportFormat(next);
			continue;
		}
		if (arg.startsWith("--format=")) {
			format = parseExportFormat(arg.slice("--format=".length));
			continue;
		}
		if (arg === "--include-kernel") {
			includeKernelState = true;
			continue;
		}
		if (arg === "--no-subagents") {
			includeSubagents = false;
			continue;
		}
		if (arg === "--json") {
			json = true;
			continue;
		}
		if (arg === "--session-dir") {
			const next = args[++i];
			if (!next || next.startsWith("-")) {
				throw new Error("--session-dir requires a directory path");
			}
			sessionDir = expandTildePath(next);
			continue;
		}
		if (arg.startsWith("--session-dir=")) {
			const value = arg.slice("--session-dir=".length);
			if (!value) throw new Error("--session-dir requires a directory path");
			sessionDir = expandTildePath(value);
			continue;
		}
		if (arg === "--offline") {
			continue;
		}
		if (arg.startsWith("-")) {
			throw new Error(`Unknown option for export: ${arg}`);
		}
		positionals.push(arg);
	}

	if (positionals.length < 1 || positionals.length > 2) {
		throw new Error(
			`Usage: ${APP_NAME} export <session> [output] [--format bundle|html|jsonl] [--include-kernel] [--no-subagents] [--json]`,
		);
	}

	return {
		session: positionals[0]!,
		outputPath: positionals[1],
		format,
		includeKernelState,
		includeSubagents,
		json,
		sessionDir,
	};
}

function parseExportFormat(value: string): ExportSessionFormat {
	if (value === "bundle" || value === "html" || value === "jsonl") {
		return value;
	}
	throw new Error(`Invalid --format value "${value}". Expected one of: bundle, html, jsonl.`);
}

export function parseImportCommandArgs(args: readonly string[]): ImportCommandOptions {
	let cwd: string | undefined;
	let name: string | undefined;
	let idPolicy: "remap" | "preserve" = "remap";
	let includeKernelState = false;
	let open = false;
	let json = false;
	let sessionDir: string | undefined;
	let daemonSocket: string | undefined;
	let offline = false;
	const positionals: string[] = [];
	let endOfOptions = false;

	for (let i = 0; i < args.length; i++) {
		const arg = args[i]!;
		if (endOfOptions) {
			positionals.push(arg);
			continue;
		}
		if (arg === "--") {
			endOfOptions = true;
			continue;
		}
		if (arg === "--cwd") {
			const next = args[++i];
			if (!next || next.startsWith("-")) {
				throw new Error("--cwd requires a directory path");
			}
			cwd = next;
			continue;
		}
		if (arg.startsWith("--cwd=")) {
			const value = arg.slice("--cwd=".length);
			if (!value) throw new Error("--cwd requires a directory path");
			cwd = value;
			continue;
		}
		if (arg === "--name") {
			const next = args[++i];
			if (!next) {
				throw new Error("--name requires a session name");
			}
			name = next;
			continue;
		}
		if (arg.startsWith("--name=")) {
			const value = arg.slice("--name=".length);
			if (!value) throw new Error("--name requires a session name");
			name = value;
			continue;
		}
		if (arg === "--id-policy") {
			const next = args[++i];
			if (!next || next.startsWith("-")) {
				throw new Error("--id-policy requires a value (remap or preserve)");
			}
			idPolicy = parseIdPolicy(next);
			continue;
		}
		if (arg.startsWith("--id-policy=")) {
			idPolicy = parseIdPolicy(arg.slice("--id-policy=".length));
			continue;
		}
		if (arg === "--include-kernel") {
			includeKernelState = true;
			continue;
		}
		if (arg === "--open") {
			open = true;
			continue;
		}
		if (arg === "--json") {
			json = true;
			continue;
		}
		if (arg === "--session-dir") {
			const next = args[++i];
			if (!next || next.startsWith("-")) {
				throw new Error("--session-dir requires a directory path");
			}
			sessionDir = expandTildePath(next);
			continue;
		}
		if (arg.startsWith("--session-dir=")) {
			const value = arg.slice("--session-dir=".length);
			if (!value) throw new Error("--session-dir requires a directory path");
			sessionDir = expandTildePath(value);
			continue;
		}
		if (arg === "--daemon-socket") {
			const next = args[++i];
			if (!next || next.startsWith("-")) {
				throw new Error("--daemon-socket requires a path");
			}
			daemonSocket = next;
			continue;
		}
		if (arg.startsWith("--daemon-socket=")) {
			const value = arg.slice("--daemon-socket=".length);
			if (!value) throw new Error("--daemon-socket requires a path");
			daemonSocket = value;
			continue;
		}
		if (arg === "--offline") {
			offline = true;
			continue;
		}
		if (arg.startsWith("-")) {
			throw new Error(`Unknown option for import: ${arg}`);
		}
		positionals.push(arg);
	}

	if (positionals.length !== 1) {
		throw new Error(
			`Usage: ${APP_NAME} import <path> [--cwd <dir>] [--name <name>] [--id-policy remap|preserve] [--include-kernel] [--open] [--json]`,
		);
	}

	return {
		inputPath: positionals[0]!,
		cwd,
		name,
		idPolicy,
		includeKernelState,
		open,
		json,
		sessionDir,
		daemonSocket,
		offline,
	};
}

function parseIdPolicy(value: string): "remap" | "preserve" {
	if (value === "remap" || value === "preserve") {
		return value;
	}
	throw new Error(`Invalid --id-policy value "${value}". Expected one of: remap, preserve.`);
}

async function resolveExportTargetSessionPath(selector: string, sessionDir?: string): Promise<string> {
	try {
		const resolved = await resolveSessionPath(selector, process.cwd(), sessionDir);
		return resolved.path;
	} catch (error) {
		if (!(error instanceof SessionSelectorNotFoundError) || looksLikeSessionPath(selector)) {
			throw error;
		}
		const allSessions = await SessionManager.listAll(undefined, sessionDir);
		const nameMatches = allSessions.filter((session) => session.name?.trim() === selector);
		if (nameMatches.length === 1) {
			return nameMatches[0]!.path;
		}
		if (nameMatches.length > 1) {
			throw new SessionSelectorAmbiguousError(selector, nameMatches);
		}
		throw error;
	}
}

export async function runExportCommand(
	options: ExportCommandOptions,
): Promise<ExportSessionBundleResult | { outputPath: string; format: "html" | "jsonl" }> {
	const sessionPath = await resolveExportTargetSessionPath(options.session, options.sessionDir);

	if (options.format === "bundle") {
		const result = await exportSessionBundle({
			sessionPath,
			outputPath: options.outputPath,
			includeKernelState: options.includeKernelState,
			includeSubagents: options.includeSubagents,
		});
		if (options.json) {
			console.log(JSON.stringify(result, null, 2));
		} else {
			console.log(`Exported session bundle to: ${result.outputPath}`);
			console.log(`Session: ${result.rootSessionId}${result.sessionName ? ` (${result.sessionName})` : ""}`);
			console.log(
				`Files: ${result.fileCount}, Size: ${result.totalBytes} bytes, Subagents: ${result.subagentCount}`,
			);
			for (const warning of result.warnings) {
				console.error(chalk.yellow(`Warning: ${warning}`));
			}
		}
		return result;
	}

	if (options.format === "html") {
		const outputPath = await exportFromFile(sessionPath, options.outputPath);
		if (options.json) {
			console.log(JSON.stringify({ format: "html", sessionPath, outputPath }, null, 2));
		} else {
			console.log(`Exported to: ${outputPath}`);
		}
		return { outputPath, format: "html" };
	}

	// jsonl format: copy full raw JSONL preserving all branches and entries
	const resolvedSession = resolve(expandTildePath(sessionPath));
	const outputPath = options.outputPath
		? resolve(expandTildePath(options.outputPath))
		: resolve(process.cwd(), basename(resolvedSession));
	await mkdir(dirname(outputPath), { recursive: true });
	await copyFile(resolvedSession, outputPath);
	if (options.json) {
		console.log(JSON.stringify({ format: "jsonl", sessionPath: resolvedSession, outputPath }, null, 2));
	} else {
		console.log(`Exported to: ${outputPath}`);
	}
	return { outputPath, format: "jsonl" };
}

export async function runImportCommand(options: ImportCommandOptions): Promise<{
	result: ImportSessionBundleResult;
	openArgs?: string[];
}> {
	const result = await importSessionBundle({
		inputPath: options.inputPath,
		sessionDir: options.sessionDir,
		cwdOverride: options.cwd,
		nameOverride: options.name,
		idPolicy: options.idPolicy,
		includeKernelState: options.includeKernelState,
	});

	if (options.json) {
		console.log(JSON.stringify(result, null, 2));
		return { result };
	}

	console.log(`Imported session: ${result.sessionId}${result.sessionName ? ` (${result.sessionName})` : ""}`);
	console.log(`Path: ${result.sessionPath}`);
	console.log(`Working directory: ${result.cwd}`);
	if (result.subagentCount > 0) {
		console.log(`Subagents: ${result.subagentCount}`);
	}
	if (result.restoredKernelState) {
		console.log("Kernel state: restored");
	}
	for (const warning of result.warnings) {
		console.error(chalk.yellow(`Warning: ${warning}`));
	}

	if (options.open) {
		if (process.stdin.isTTY) {
			const openArgs = [
				"--resume",
				result.sessionPath,
				...(options.sessionDir ? ["--session-dir", options.sessionDir] : []),
				...(options.daemonSocket ? ["--daemon-socket", options.daemonSocket] : []),
				...(options.offline ? ["--offline"] : []),
			];
			return { result, openArgs };
		}
		console.log(`Open interactively with: ${APP_NAME} --resume ${result.sessionPath}`);
	}

	return { result };
}
