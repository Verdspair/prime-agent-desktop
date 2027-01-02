import { realpathSync } from "node:fs";
import { basename, dirname, join, resolve } from "node:path";

/** Return the lexical socket identity without requiring the socket to exist. */
export function normalizeSocketPath(socketPath: string, baseDir?: string): string {
	if (process.platform === "win32") {
		return socketPath.toLowerCase();
	}
	return baseDir ? resolve(baseDir, socketPath) : resolve(socketPath);
}

/**
 * Resolve symlinks on a path even when the leaf (or trailing directories) do not exist yet,
 * by walking up to the nearest existing ancestor and re-appending the missing suffix.
 */
export function canonicalizePath(targetPath: string, baseDir?: string): string {
	const resolved = baseDir ? resolve(baseDir, targetPath) : resolve(targetPath);
	let existingAncestor = resolved;
	const missingSuffix: string[] = [];
	while (true) {
		try {
			const physicalAncestor = realpathSync.native(existingAncestor);
			const canonical = missingSuffix.length === 0 ? physicalAncestor : join(physicalAncestor, ...missingSuffix);
			return process.platform === "win32" ? canonical.toLowerCase() : canonical;
		} catch (error) {
			const code = (error as NodeJS.ErrnoException).code;
			if (code !== "ENOENT" && code !== "ENOTDIR") {
				return process.platform === "win32" ? resolved.toLowerCase() : resolved;
			}
			const parent = dirname(existingAncestor);
			if (parent === existingAncestor) {
				return process.platform === "win32" ? resolved.toLowerCase() : resolved;
			}
			missingSuffix.unshift(basename(existingAncestor));
			existingAncestor = parent;
		}
	}
}

/** Return the symlink-canonicalized socket identity without requiring the socket to exist. */
export function canonicalizeSocketPath(socketPath: string, baseDir?: string): string {
	if (process.platform === "win32") {
		return socketPath.toLowerCase();
	}
	return canonicalizePath(socketPath, baseDir);
}
