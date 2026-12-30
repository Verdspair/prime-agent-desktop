---
name: prime-gui
description: Inspect and control the Prime Agent Desktop GUI (focus agents, switch layout presets, split/move/close panes, themes, verbosity, toasts, and mount persistent interactive cards) from Python through the local gui-host Named Pipe. Use when the user asks to rearrange the desktop window, focus an agent pane, switch theme or layout, or display a live metrics/card widget in the GUI.
---

# prime-gui

Control the running Prime Agent Desktop window from Python. `import gui` and `import prime_gui` refer to the same zero-dependency module. It talks directly to `prime-agent-gui-host` on its Named Pipe (`\\.\pipe\prime-agent-gui-desktop` by default, or `PA_GUI_PIPE`).

Commands execute through the same desktop command registry and `layout_history` undo stack as mouse clicks and keyboard shortcuts.

## Quick reference

- `gui.list_agents()` / `gui.list_panes()` / `gui.state()`: inspect current state first before mutating layout.
- `gui.focus_agent(target)`: focus an agent by fuzzy name, integer index, or session_id prefix.
- `gui.layout("focus" | "command" | "debug")`: switch layout preset (undoable, returns `undo_token` when supported).
- `gui.split(direction="right", agent=None)` / `gui.move_pane(src, dst, edge)` / `gui.close_pane(pane_id)`: arrange panes.
- `gui.undo(token=...)` or `gui.undo()`: undo an agent layout operation precisely or step back.
- `gui.theme()` / `gui.theme("Trans Kawaii")`: query or switch theme.
- `gui.verbosity("compact" | "normal" | "detailed" | "full")`: set transcript detail.
- `gui.open_session(id_or_path)` / `gui.new_session(cwd=None)`: open or create sessions.
- `gui.toast("message")`: non-blocking toast in the window.
- `gui.show_card({...})` / `gui.mount_widget("metrics", {...})` / `gui.update_card(cid, ...)` / `gui.close_card(cid)`: mount and update persistent interactive cards in the Widget surface.

## Rules

- Call `gui.list_panes()` before splitting or closing panes; tiled pane count is unbounded, so match the layout to the user's screen and task without unnecessary pane spam.
- Prefer `gui.focus_agent` over opening a new pane when the agent is already visible.
- `gui.show_card` takes a declarative JSON card (title + body items such as `metric`, `text`, `markdown`, `progress`, `table`, `button`). Never pass raw code to execute in the GUI process.
- If a call raises `GuiError` with `code == "method_not_found"`, the running `gui-host` has not enabled the `gui.command` bridge handler yet. Tell the user instead of retrying in a loop.
