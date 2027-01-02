import assert from "node:assert";
import { mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { describe, it } from "node:test";
import type { TerminalStopOptions } from "../src/terminal.js";
import { type Component, TUI } from "../src/tui.js";
import { stripAnsi, visibleWidth } from "../src/utils.js";
import { VirtualTerminal } from "./virtual-terminal.js";

class MutableComponent implements Component {
	lines: string[] = [];
	renderError: Error | undefined;

	render(_width: number): string[] {
		if (this.renderError) {
			throw this.renderError;
		}
		return this.lines;
	}

	invalidate(): void {}
}

class TrackingVirtualTerminal extends VirtualTerminal {
	readonly calls: string[] = [];
	readonly writes: string[] = [];
	lastStopOptions: TerminalStopOptions | undefined;

	override write(data: string): void {
		this.writes.push(data);
		super.write(data);
	}

	override enterAltScreen(): void {
		this.calls.push("enterAltScreen");
		super.enterAltScreen();
	}

	override leaveAltScreen(): void {
		this.calls.push("leaveAltScreen");
		super.leaveAltScreen();
	}

	override showCursor(): void {
		this.calls.push("showCursor");
		super.showCursor();
	}

	override hideCursor(): void {
		this.calls.push("hideCursor");
		super.hideCursor();
	}

	override stop(options?: TerminalStopOptions): void {
		this.calls.push("stop");
		this.lastStopOptions = options;
		super.stop(options);
	}
}

async function flushNextTick(): Promise<void> {
	await new Promise<void>((resolve) => process.nextTick(resolve));
}

describe("TUI stop() & exitFullscreen() reliability", () => {
	it("clamps fullscreen-accepted overwide lines during stop() flush instead of crashing", async () => {
		const width = 20;
		const terminal = new TrackingVirtualTerminal(width, 10);
		const tui = new TUI(terminal);
		const chat = new MutableComponent();
		const dock = new MutableComponent();
		chat.lines = ["initial inline line"];
		dock.lines = ["> prompt"];
		tui.addChild(chat);
		tui.addChild(dock);

		// Render inline first so inlineState.previousLines is non-empty and exitFullscreen hits differential render.
		tui.start();
		tui.requestRender(true);
		await flushNextTick();
		tui.enterFullscreen({ scroll: [chat], dock });

		// Fullscreen clamps overwide lines cleanly during the session.
		chat.lines = ["x".repeat(width + 25)];
		tui.requestRender(true);
		await flushNextTick();

		// Exiting cleanly must flush with clamping and restore terminal state without throwing.
		assert.doesNotThrow(() => tui.stop());
		assert.strictEqual(tui.isFullscreen(), false);
		assert.strictEqual(terminal.altScreenActive, false);
		assert.ok(terminal.calls.includes("leaveAltScreen"));
		assert.ok(terminal.calls.includes("showCursor"));
		assert.ok(terminal.calls.includes("stop"));
		assert.deepStrictEqual(terminal.lastStopOptions, { preserveAltScreen: false });

		// Verify the flushed output contains the clamped line (<= width), not the full overwide string.
		const combined = stripAnsi(terminal.writes.join(""));
		assert.ok(combined.includes("x".repeat(width)));
		assert.ok(!combined.includes("x".repeat(width + 1)));
	});

	it("clamps overwide lines on direct exitFullscreen({ flush: true }) without throwing", async () => {
		const width = 16;
		const terminal = new TrackingVirtualTerminal(width, 8);
		const tui = new TUI(terminal);
		const chat = new MutableComponent();
		const dock = new MutableComponent();
		chat.lines = ["short"];
		dock.lines = ["dock"];
		tui.addChild(chat);
		tui.addChild(dock);

		tui.start();
		tui.requestRender(true);
		await flushNextTick();
		tui.enterFullscreen({ scroll: [chat], dock });
		chat.lines = [`\x1b[32m${"w".repeat(width + 15)}\x1b[0m`];

		assert.doesNotThrow(() => tui.exitFullscreen({ flush: true }));
		assert.strictEqual(tui.isFullscreen(), false);
		assert.strictEqual(terminal.altScreenActive, false);

		const plainOutput = stripAnsi(terminal.writes.join(""));
		assert.ok(plainOutput.includes("w".repeat(width)));
		assert.ok(!plainOutput.includes("w".repeat(width + 1)));
		assert.ok(visibleWidth("w".repeat(width)) <= width);

		tui.stop();
	});

	it("always restores cursor, leaves alt screen, and calls terminal.stop() even when render() throws in stop()", () => {
		const terminal = new TrackingVirtualTerminal(40, 10);
		const tui = new TUI(terminal);
		const chat = new MutableComponent();
		const dock = new MutableComponent();
		chat.lines = ["ok"];
		dock.lines = ["> prompt"];
		tui.addChild(chat);
		tui.addChild(dock);

		tui.start();
		tui.enterFullscreen({ scroll: [chat], dock });

		chat.renderError = new Error("component exploded during exit flush");

		assert.throws(() => tui.stop(), /component exploded during exit flush/);
		assert.strictEqual(tui.isFullscreen(), false);
		assert.strictEqual(terminal.altScreenActive, false);
		assert.ok(terminal.calls.includes("leaveAltScreen"), "must leave alternate screen on error");
		assert.ok(terminal.calls.includes("showCursor"), "must restore cursor visibility on error");
		assert.ok(terminal.calls.includes("stop"), "must call terminal.stop() on error");
		assert.deepStrictEqual(terminal.lastStopOptions, { preserveAltScreen: false });
	});

	it("still stops and restores the terminal on inline width overflow when crash log path is unwritable", async () => {
		const width = 12;
		const terminal = new TrackingVirtualTerminal(width, 8);
		const tui = new TUI(terminal);
		const chat = new MutableComponent();
		chat.lines = ["fit"];
		tui.addChild(chat);
		tui.start();
		tui.requestRender(true);
		await flushNextTick();

		const tempDir = mkdtempSync(join(tmpdir(), "pa-tui-unwritable-home-"));
		const blockerFile = join(tempDir, "not-a-directory");
		writeFileSync(blockerFile, "file", "utf-8");

		const prevHome = process.env.HOME;
		const prevUserProfile = process.env.USERPROFILE;
		process.env.HOME = blockerFile;
		process.env.USERPROFILE = blockerFile;

		try {
			chat.lines = ["z".repeat(width + 10)];
			assert.throws(() => (tui as unknown as { doRender: () => void }).doRender(), /exceeds terminal width/);
			assert.ok(terminal.calls.includes("showCursor"), "must restore cursor before throwing width error");
			assert.ok(terminal.calls.includes("stop"), "must call terminal.stop() even when crash log cannot be written");
		} finally {
			if (prevHome === undefined) delete process.env.HOME;
			else process.env.HOME = prevHome;
			if (prevUserProfile === undefined) delete process.env.USERPROFILE;
			else process.env.USERPROFILE = prevUserProfile;
			rmSync(tempDir, { recursive: true, force: true });
		}
	});
});
