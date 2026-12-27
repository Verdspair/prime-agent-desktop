import { homedir } from "node:os";
import { join, resolve } from "node:path";
import { getAgentDir, getSessionDirEnvOverride } from "../../coding-agent/src/config.js";

export function isDesktopDaemonMode(): boolean {
	const socket = process.env.PA_DAEMON_SOCKET ?? "";
	if (socket.includes("prime-agent-desktop")) return true;
	return process.env.PA_DESKTOP_MODE === "1";
}

export function resolveDesktopAgentDir(): string {
	const override = process.env.PA_DESKTOP_AGENT_DIR;
	if (override && override.trim()) {
		return resolve(override.trim());
	}
	if (isDesktopDaemonMode()) {
		return join(homedir(), ".local", "share", "prime-agent-desktop", "agent-home");
	}
	return getAgentDir();
}

export function resolveDesktopSessionDir(): string {
	const override = process.env.PA_DESKTOP_SESSION_DIR;
	if (override && override.trim()) {
		return resolve(override.trim());
	}
	if (isDesktopDaemonMode()) {
		return join(resolveDesktopAgentDir(), "sessions");
	}
	return getSessionDirEnvOverride() ?? join(getAgentDir(), "sessions");
}
