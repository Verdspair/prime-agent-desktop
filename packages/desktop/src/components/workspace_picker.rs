//! Workspace hub modal: open folder, recent project directories, create folder, git clone,
//! and a compact view of sessions belonging to the selected or recent workspace `cwd`.
//!
//! Conceptual model (aligned with `ui-design-notes.md` section 7 and Prime Agent's session model):
//! - A workspace is a project directory (`cwd` or git root) that groups sessions and their agents.
//! - Switching or opening a workspace is a navigation / `cwd` context operation. It never kills
//!   running agents or disposes kernels. Sessions inside that project can be opened in place.
//! - All side-effecting work (native folder dialog, filesystem `create_dir_all`, `git clone`, recent
//!   list persistence, resuming a saved session) is delegated through `PENDING_WORKSPACE_ACTIONS`
//!   so the main program drains and executes actions on its own timer pump without blocking the UI.

use std::cell::{Cell, RefCell};

use gpui_kit::component::input::{Enter, Input, InputEvent, InputState, MoveDown, MoveUp};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{
    deferred, div, prelude::*, px, relative, AnyElement, AnyView, App, Context, Entity, FontWeight,
    Hsla, MouseButton, SharedString, Window,
};

use crate::icons::icon;
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

const MODAL_WIDTH: f32 = 580.0;
const MONO_FONT: &str = "Maple Mono NF CN";

/// Actions emitted by the workspace hub for the host application to execute.
///
/// Every variant is self-contained so the component never needs to call unwritten
/// `PrimeAgentApp` methods or spawn processes itself.
#[derive(Clone, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum WorkspaceAction {
    /// Open the native OS folder picker for opening an existing workspace.
    PickFolderDialog,
    /// Open the native OS folder picker and fill the parent directory for a new folder.
    PickFolderForNewWorkspace,
    /// Open the native OS folder picker and fill the local parent directory for git clone.
    PickFolderForCloneTarget,
    /// Open an existing directory as a workspace (switch `cwd` context / create session in it).
    OpenFolderPath(String),
    /// Remove a path from the recent-workspaces list (never deletes files on disk).
    RemoveRecent(String),
    /// Create `name` inside `parent` (via `create_dir_all`) and open it as a workspace.
    CreateFolderIn { parent: String, name: String },
    /// Run `git clone <url>` inside `parent_dir` in a background thread and open the clone.
    CloneRepo { url: String, parent_dir: String },
    /// Create a fresh session in the current working directory (`OpenExistingCwd` action).
    OpenExistingCwd,
    /// Focus an already-running session of `PrimeAgentApp` by index (in-place slot rebind).
    FocusSessionIndex(usize),
    /// Close the workspace hub without executing a workspace operation.
    Close,
}

/// Identifies one of the text fields in the workspace hub.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[allow(dead_code)]
pub enum WorkspaceInputTarget {
    NewFolderParent,
    NewFolderName,
    CloneUrl,
    CloneTargetDir,
    OpenPath,
}

/// Public UI state for the workspace hub.
///
/// Hosts may construct `WorkspacePickerState { tab, path_input: None }` (or `Default::default()`)
/// and call `render_workspace_picker` whenever `is_workspace_picker_open()` is true.
#[derive(Clone, Debug, Default)]
pub struct WorkspacePickerState {
    /// 0 = Open / Recent, 1 = New folder, 2 = Clone repo.
    pub tab: usize,
    pub path_input: Option<Entity<InputState>>,
}

/// One saved session summary supplied optionally by the host for a workspace's resume list.
/// Matches `SessionInfo` in `core/session-manager.ts` (`id`, `cwd`, `name`, `sessionPath`, `modified`).
#[derive(Clone, Debug)]
pub struct WorkspaceSessionSummary {
    #[allow(dead_code)]
    pub id: String,
    pub name: String,
    pub session_path: String,
    pub cwd: String,
    /// Preformatted relative time or short date string (e.g. `"2h"` or `"12-26"`).
    pub modified_label: String,
}

thread_local! {
    static WORKSPACE_PICKER_OPEN: Cell<bool> = const { Cell::new(false) };
    static WORKSPACE_PICKER_TAB: Cell<usize> = const { Cell::new(0) };
    static PENDING_WORKSPACE_ACTIONS: RefCell<Vec<WorkspaceAction>> = const { RefCell::new(Vec::new()) };

    static WS_PARENT_INPUT: RefCell<Option<Entity<InputState>>> = const { RefCell::new(None) };
    static WS_NAME_INPUT: RefCell<Option<Entity<InputState>>> = const { RefCell::new(None) };
    static WS_CLONE_URL_INPUT: RefCell<Option<Entity<InputState>>> = const { RefCell::new(None) };
    static WS_CLONE_DIR_INPUT: RefCell<Option<Entity<InputState>>> = const { RefCell::new(None) };
    static WS_PATH_INPUT: RefCell<Option<Entity<InputState>>> = const { RefCell::new(None) };

    static LAST_CLONE_PARENT: RefCell<Option<String>> = const { RefCell::new(None) };
    static AUTO_FOCUS_TAB: Cell<Option<usize>> = const { Cell::new(None) };
    static WS_JUST_OPENED: Cell<bool> = const { Cell::new(false) };
    static LAST_RENDERED_TAB: Cell<usize> = const { Cell::new(0) };
    static WS_RECENT_SELECTED: Cell<Option<usize>> = const { Cell::new(None) };

    // Optional host-supplied saved-session cache grouped by cwd for resume rows.
    static SAVED_SESSIONS_BY_CWD: RefCell<Vec<WorkspaceSessionSummary>> = const { RefCell::new(Vec::new()) };
    static LAST_SUBSCRIBED_INPUT_IDS: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

/// Feed saved-session summaries (from `sessions.saved` RPC or `SessionManager.listAll`) into the
/// hub so expanding a workspace group also shows its recent saved sessions to resume.
#[allow(dead_code)]
pub fn set_workspace_saved_sessions(sessions: Vec<WorkspaceSessionSummary>) {
    SAVED_SESSIONS_BY_CWD.with(|s| *s.borrow_mut() = sessions);
}

/// Returns whether the workspace hub modal is currently open.
pub fn is_workspace_picker_open() -> bool {
    WORKSPACE_PICKER_OPEN.with(|o| o.get())
}

/// Open or close the workspace hub modal.
pub fn set_workspace_picker_open(open: bool, cx: &mut Context<PrimeAgentApp>) {
    let prev = WORKSPACE_PICKER_OPEN.with(|o| o.replace(open));
    if open && !prev {
        WS_JUST_OPENED.with(|f| f.set(true));
        WS_RECENT_SELECTED.with(|s| s.set(None));
        AUTO_FOCUS_TAB.with(|t| t.set(Some(WORKSPACE_PICKER_TAB.with(|t| t.get()))));
    } else if !open {
        WS_RECENT_SELECTED.with(|s| s.set(None));
    }
    cx.notify();
}

/// Toggle the workspace hub modal from a keybinding or button.
pub fn toggle_workspace_picker(cx: &mut Context<PrimeAgentApp>) {
    let next = !is_workspace_picker_open();
    set_workspace_picker_open(next, cx);
}

/// Close entry point for keyboard shortcuts or app-level handlers.
pub fn close_workspace_picker_action(_this: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    WORKSPACE_PICKER_OPEN.with(|o| o.set(false));
    cx.notify();
}

/// Open the hub directly on a specific tab (0 = Open, 1 = New folder, 2 = Clone repo).
pub fn current_workspace_picker_tab() -> usize {
    WORKSPACE_PICKER_TAB.with(|t| t.get())
}

pub fn switch_picker_tab_by_shortcut(tab: usize, cx: &mut gpui_kit::App) {
    if tab >= 3 || !is_workspace_picker_open() { return; }
    WORKSPACE_PICKER_TAB.with(|t| t.set(tab));
    LAST_RENDERED_TAB.with(|l| l.set(tab));
    AUTO_FOCUS_TAB.with(|a| a.set(Some(tab)));
    cx.refresh_windows();
}

pub fn open_workspace_picker_on_tab(tab: usize, cx: &mut Context<PrimeAgentApp>) {
    let t = tab.min(2);
    WORKSPACE_PICKER_TAB.with(|slot| slot.set(t));
    WORKSPACE_PICKER_OPEN.with(|o| o.set(true));
    AUTO_FOCUS_TAB.with(|a| a.set(Some(t)));
    WS_JUST_OPENED.with(|f| f.set(true));
    WS_RECENT_SELECTED.with(|s| s.set(None));
    cx.notify();
}

/// Drain queued workspace actions for the host timer pump to execute.
pub fn drain_pending_workspace_actions() -> Vec<WorkspaceAction> {
    PENDING_WORKSPACE_ACTIONS.with(|q| q.borrow_mut().drain(..).collect())
}

/// Non-draining count of queued actions.
#[allow(dead_code)]
pub fn pending_workspace_action_count() -> usize {
    PENDING_WORKSPACE_ACTIONS.with(|q| q.borrow().len())
}

/// Write a path chosen via the native OS dialog back into one of the input fields
/// and focus it. Safe to call from the host's `cx.prompt_for_paths` callback.
pub fn set_workspace_input_value(
    kind: WorkspaceInputTarget,
    value: &str,
    cx: &mut Context<PrimeAgentApp>,
) {
    let slot = match kind {
        WorkspaceInputTarget::NewFolderParent => &WS_PARENT_INPUT,
        WorkspaceInputTarget::NewFolderName => &WS_NAME_INPUT,
        WorkspaceInputTarget::CloneUrl => &WS_CLONE_URL_INPUT,
        WorkspaceInputTarget::CloneTargetDir => &WS_CLONE_DIR_INPUT,
        WorkspaceInputTarget::OpenPath => &WS_PATH_INPUT,
    };
    let ent = slot.with(|s| s.borrow().clone());
    if let Some(ent) = ent {
        for h in cx.windows() {
            let v = value.trim().to_string();
            let ok = h.update(cx, |_v, window, app| {
                ent.update(app, |st, cx_inner| {
                    st.set_value(v.clone(), window, cx_inner);
                    st.focus(window, cx_inner);
                });
            });
            if ok.is_ok() {
                break;
            }
        }
        if kind == WorkspaceInputTarget::NewFolderParent {
            LAST_CLONE_PARENT.with(|b| *b.borrow_mut() = Some(value.trim().to_string()));
        } else if kind == WorkspaceInputTarget::CloneTargetDir {
            LAST_CLONE_PARENT.with(|b| *b.borrow_mut() = Some(value.trim().to_string()));
        }
    }
    cx.notify();
}

fn enqueue(action: WorkspaceAction) {
    PENDING_WORKSPACE_ACTIONS.with(|q| q.borrow_mut().push(action));
}

fn with_alpha(mut c: Hsla, a: f32) -> Hsla {
    c.a = a;
    c
}

fn tip(label: &str) -> impl Fn(&mut Window, &mut App) -> AnyView + 'static {
    let s = label.to_string();
    move |window, cx| Tooltip::new(s.clone()).build(window, cx)
}

fn normalize_for_path(path: &str) -> String {
    let trimmed = path.trim().trim_matches('"').replace('/', "\\");
    if trimmed.len() > 3 {
        trimmed.trim_end_matches('\\').to_string()
    } else {
        trimmed
    }
}

/// Project folder short name from a full path (`/home/user/auth-service` -> `auth-service`).
pub fn workspace_display_name(path: &str) -> String {
    let trimmed = path.trim().trim_end_matches(['\\', '/']);
    if trimmed.is_empty() {
        return "Workspace".to_string();
    }
    let tail = trimmed.rsplit(['\\', '/']).next().unwrap_or(trimmed).trim();
    if tail.is_empty() || tail.ends_with(':') {
        return trimmed.to_string();
    }
    tail.to_string()
}

/// Validate a new folder leaf name. Spaces and CJK characters are allowed;
/// reserved Windows/POSIX characters, `.`, `..`, control chars and trailing dots are rejected.
pub fn validate_folder_name(name: &str) -> bool {
    let n = name.trim();
    if n.is_empty() || n == "." || n == ".." || n.len() > 240 {
        return false;
    }
    if n.ends_with('.') || n.ends_with(' ') {
        return false;
    }
    !n.chars().any(|c| {
        matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || (c as u32) < 32
    })
}

/// Derive repository directory name from a git URL.
pub fn repo_name_from_url(url: &str) -> String {
    let t = url.trim().trim_end_matches('/');
    let last = t.rsplit(['/', ':']).next().unwrap_or(t);
    let stem = last.strip_suffix(".git").unwrap_or(last).trim();
    if stem.is_empty() {
        "repo".to_string()
    } else {
        stem.to_string()
    }
}

/// Synchronously ensure cached input entities exist, creating them with `window` when needed.
/// Must only be called outside `Render::render` (e.g. from a deferred `App` callback or `toggle`).
fn ensure_inputs_with_window(
    window: &mut Window,
    app: &mut App,
) -> (
    Entity<InputState>,
    Entity<InputState>,
    Entity<InputState>,
    Entity<InputState>,
    Entity<InputState>,
) {
    fn make(
        slot: &'static std::thread::LocalKey<RefCell<Option<Entity<InputState>>>>,
        placeholder: &'static str,
        window: &mut Window,
        app: &mut App,
    ) -> Entity<InputState> {
        if let Some(e) = slot.with(|s| s.borrow().clone()) {
            return e;
        }
        let e = app.new(|cx| InputState::new(window, cx).placeholder(placeholder));
        slot.with(|s| *s.borrow_mut() = Some(e.clone()));
        e
    }
    let parent = make(&WS_PARENT_INPUT, "Parent directory (e.g. C:\\Projects)", window, app);
    let name = make(&WS_NAME_INPUT, "project-name", window, app);
    let url = make(&WS_CLONE_URL_INPUT, "https://github.com/owner/repo.git", window, app);
    let dir = make(&WS_CLONE_DIR_INPUT, "Local parent directory for clone", window, app);
    let path = make(&WS_PATH_INPUT, "Enter or paste a folder path...", window, app);
    (parent, name, url, dir, path)
}

/// Called from a deferred app callback after inputs are created: subscribe once to PressEnter
/// and Escape so keyboard submission works from inside any field.
fn subscribe_inputs_once(app: &mut App) {
    let mut all: Vec<Entity<InputState>> = Vec::new();
    for slot in [&WS_PARENT_INPUT, &WS_NAME_INPUT, &WS_CLONE_URL_INPUT, &WS_CLONE_DIR_INPUT, &WS_PATH_INPUT] {
        if let Some(e) = slot.with(|s| s.borrow().clone()) {
            all.push(e);
        }
    }
    app.subscribe_to_inputs(&all);
}

trait SubscribeInputsOnceExt {
    fn subscribe_to_inputs(&mut self, ents: &[Entity<InputState>]);
}

impl SubscribeInputsOnceExt for App {
    fn subscribe_to_inputs(&mut self, ents: &[Entity<InputState>]) {
        for ent in ents {
            let already = LAST_SUBSCRIBED_INPUT_IDS.with(|v| {
                let ids = v.borrow();
                ids.iter().any(|raw| *raw == ent.entity_id().as_u64() as usize)
            });
            if already {
                continue;
            }
            LAST_SUBSCRIBED_INPUT_IDS.with(|v| v.borrow_mut().push(ent_raw_key(ent)));
            let weak_ent = ent.downgrade();
            self.subscribe(ent, move |_emitter, event: &InputEvent, cx: &mut App| {
                match event {
                    InputEvent::PressEnter { .. } => {
                        submit_form_for_entity(weak_ent.upgrade(), cx);
                    }
                    InputEvent::Change => {
                        // Live auto-fill of clone target directory when empty.
                        if let Some(cur) = weak_ent.upgrade() {
                            if WS_PATH_INPUT.with(|s| s.borrow().as_ref().map(|e| e.entity_id() == cur.entity_id()).unwrap_or(false)) {
                                WS_RECENT_SELECTED.with(|sel| sel.set(None));
                            }
                            auto_fill_clone_dir_for(&cur, cx);
                        }
                        cx.refresh_windows();
                    }
                    _ => {}
                }
            })
            .detach();
        }
    }
}

/// Stable identifier for an Entity across its lifetime (entity_id maps to u64).
fn ent_raw_key(ent: &Entity<InputState>) -> usize {
    ent.entity_id().as_u64() as usize
}

fn auto_fill_clone_dir_for(source: &Entity<InputState>, app: &mut App) {
    let is_url = WS_CLONE_URL_INPUT.with(|s| s.borrow().as_ref().map(|e| e.entity_id() == source.entity_id()).unwrap_or(false));
    if !is_url {
        return;
    }
    let url_str: String = source.read_with(app, |st, _| st.value().to_string());
    let dir_ent = WS_CLONE_DIR_INPUT.with(|s| s.borrow().clone());
    if let Some(d_ent) = dir_ent {
        let dir_val = d_ent.read_with(app, |st, _| st.value().to_string());
        let url_parent = LAST_CLONE_PARENT.with(|b| b.borrow().clone()).unwrap_or_default();
        // Only auto-fill when the directory box is empty (never overwrite user's manual entry).
        if dir_val.trim().is_empty() && !url_str.trim().is_empty() {
            let repo = repo_name_from_url(&url_str);
            let target = if url_parent.is_empty() { repo } else { format!("{}\\{}", url_parent.trim_end_matches(['\\', '/']), repo) };
            // set_value requires window; schedule in next window update
            for h in app.windows() {
                let t = target.clone();
                let d = d_ent.clone();
                let ok = h.update(app, |_v, window, app_inner| {
                    d.update(app_inner, |st, c| st.set_value(t, window, c));
                });
                if ok.is_ok() {
                    break;
                }
            }
        }
    }
}

fn submit_form_for_entity(entity: Option<Entity<InputState>>, cx: &mut App) {
    let Some(ent) = entity else { return; };
    let parent_id = WS_PARENT_INPUT.with(|s| s.borrow().as_ref().map(|e| e.entity_id()));
    let name_id = WS_NAME_INPUT.with(|s| s.borrow().as_ref().map(|e| e.entity_id()));
    let url_id = WS_CLONE_URL_INPUT.with(|s| s.borrow().as_ref().map(|e| e.entity_id()));
    let dir_id = WS_CLONE_DIR_INPUT.with(|s| s.borrow().as_ref().map(|e| e.entity_id()));
    let path_id = WS_PATH_INPUT.with(|s| s.borrow().as_ref().map(|e| e.entity_id()));
    let id = Some(ent.entity_id());
    if id == parent_id || id == name_id {
        submit_new_folder_app(cx);
    } else if id == url_id || id == dir_id {
        submit_clone_repo_app(cx);
    } else if id == path_id {
        let raw = WS_PATH_INPUT.with(|s| s.borrow().as_ref().map(|e| e.read_with(cx, |st, _| st.value().to_string())).unwrap_or_default());
        let p = normalize_for_path(&raw);
        if !p.is_empty() {
            enqueue(WorkspaceAction::OpenFolderPath(p));
            WORKSPACE_PICKER_OPEN.with(|o| o.set(false));
            cx.refresh_windows();
        }
    }
}

fn submit_new_folder_app(cx: &mut App) {
    let parent = WS_PARENT_INPUT
        .with(|s| s.borrow().as_ref().map(|e| e.read_with(cx, |st, _| st.value().to_string())))
        .unwrap_or_default();
    let name = WS_NAME_INPUT
        .with(|s| s.borrow().as_ref().map(|e| e.read_with(cx, |st, _| st.value().to_string())))
        .unwrap_or_default();
    let parent_clean = normalize_for_path(&parent);
    let name_clean = name.trim().to_string();
    if parent_clean.is_empty() || !validate_folder_name(&name_clean) {
        cx.refresh_windows();
        return;
    }
    enqueue(WorkspaceAction::CreateFolderIn { parent: parent_clean, name: name_clean });
    WORKSPACE_PICKER_OPEN.with(|o| o.set(false));
    cx.refresh_windows();
}

fn submit_clone_repo_app(cx: &mut App) {
    let url = WS_CLONE_URL_INPUT
        .with(|s| s.borrow().as_ref().map(|e| e.read_with(cx, |st, _| st.value().to_string())))
        .unwrap_or_default();
    let dir = WS_CLONE_DIR_INPUT
        .with(|s| s.borrow().as_ref().map(|e| e.read_with(cx, |st, _| st.value().to_string())))
        .unwrap_or_default();
    let url_clean = url.trim().to_string();
    let dir_clean = normalize_for_path(&dir);
    if url_clean.is_empty() || dir_clean.is_empty() {
        cx.refresh_windows();
        return;
    }
    enqueue(WorkspaceAction::CloneRepo { url: url_clean, parent_dir: dir_clean });
    WORKSPACE_PICKER_OPEN.with(|o| o.set(false));
    cx.refresh_windows();
}

fn schedule_focus_input(ent: &Entity<InputState>, cx: &mut Context<PrimeAgentApp>) {
    let target = ent.clone();
    let handles = cx.windows();
    cx.defer(move |app: &mut App| {
        let Some(h) = handles.into_iter().next() else { return; };
        let _ = h.update(app, |_view, window, app_inner| {
            if WORKSPACE_PICKER_OPEN.with(|o| o.get()) {
                target.update(app_inner, |st, c| st.focus(window, c));
            }
        });
    });
}

fn ensure_inputs_deferred(cx: &mut Context<PrimeAgentApp>) {
    let handles = cx.windows();
    cx.defer(move |app: &mut App| {
        let Some(h) = handles.into_iter().next() else { return; };
        let _ = h.update(app, |_view, window, app_inner| {
            ensure_inputs_with_window(window, app_inner);
            subscribe_inputs_once(app_inner);
        });
    });
}

// ---------------------------------------------------------------------------
// Shared visual primitives (colors strictly from ThemePalette)
// ---------------------------------------------------------------------------

fn icon_text_button<F>(
    id: &str,
    icon_name: &'static str,
    label: &str,
    fg: Hsla,
    bg: Hsla,
    hover_bg: Hsla,
    border: Hsla,
    tooltip_label: &str,
    cx: &mut Context<PrimeAgentApp>,
    on_click: F,
) -> gpui_kit::Stateful<gpui_kit::Div>
where
    F: Fn(&mut PrimeAgentApp, &mut Context<PrimeAgentApp>) + 'static,
{
    let sel = id.to_string();
    div()
        .id(SharedString::from(id.to_string()))
        .debug_selector(move || sel.clone())
        .h(px(30.))
        .px(px(10.))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .rounded(px(5.))
        .bg(bg)
        .border_1()
        .border_color(border)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .tooltip(tip(tooltip_label))
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            cx.stop_propagation();
            on_click(this, cx);
        }))
        .child(icon(icon_name, 13., fg))
        .child(
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(fg)
                .whitespace_nowrap()
                .child(label.to_string()),
        )
}

fn primary_button<F>(
    id: &str,
    icon_name: &'static str,
    label: &str,
    p: &ThemePalette,
    enabled: bool,
    cx: &mut Context<PrimeAgentApp>,
    on_click: F,
) -> gpui_kit::Stateful<gpui_kit::Div>
where
    F: Fn(&mut PrimeAgentApp, &mut Context<PrimeAgentApp>) + 'static,
{
    let accent = p.c(&p.accent);
    let base_bg = p.c(&p.bg_base);
    let muted_bg = with_alpha(accent, 0.12);
    let bg = if enabled { accent } else { muted_bg };
    let fg = if enabled { base_bg } else { with_alpha(p.c(&p.text_muted), 0.75) };
    let border = if enabled { accent } else { with_alpha(accent, 0.30) };

    let sel = id.to_string();
    let mut d = div()
        .id(SharedString::from(id.to_string()))
        .debug_selector(move || sel.clone())
        .h(px(32.))
        .px(px(13.))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(6.))
        .rounded(px(5.))
        .bg(bg)
        .border_1()
        .border_color(border)
        .cursor_pointer()
        .child(icon(icon_name, 13., fg))
        .child(
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(fg)
                .whitespace_nowrap()
                .child(label.to_string()),
        );
    if enabled {
        d = d.hover(move |s| s.opacity(0.90)).on_click(cx.listener(move |this, _ev, _window, cx| {
            cx.stop_propagation();
            on_click(this, cx);
        }));
    } else {
        d = d.opacity(0.65).on_click(cx.listener(|_this, _ev, _window, cx| {
            cx.stop_propagation();
        }));
    }
    d
}

fn field_label(text: &str, trailing_hint: &str, p: &ThemePalette) -> gpui_kit::Div {
    let mut row = div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.c(&p.text_secondary))
                .child(text.to_string()),
        );
    if !trailing_hint.is_empty() {
        row = row.child(
            div()
                .text_size(px(10.5))
                .text_color(p.c(&p.text_faint))
                .child(trailing_hint.to_string()),
        );
    }
    row
}

fn text_input_box(
    ent: &Entity<InputState>,
    icon_name: &'static str,
    p: &ThemePalette,
    cleanable: bool,
    _cx: &mut Context<PrimeAgentApp>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let text_primary = p.c(&p.text_primary);
    let bg_input = p.c(&p.bg_input);
    let muted = p.c(&p.text_muted);
    let mut input_el = Input::new(ent)
        .w_full()
        .h(px(32.))
        .appearance(true)
        .bordered(true)
        .cleanable(cleanable)
        .bg(bg_input)
        .text_size(px(12.5))
        .text_color(text_primary)
        .prefix(icon(icon_name, 13., muted));
    if !cleanable {
        input_el = input_el.focus_bordered(true);
    }

    div()
        .id(SharedString::from(format!(
            "ws-input-wrap-{}",
            ent.entity_id().as_u64()
        )))
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .child(input_el)
}

/// Path row builder used by recent lists (pure helper).
fn path_basename_short(path: &str) -> String {
    let t = path.trim().trim_end_matches(['\\', '/']);
    if t.is_empty() {
        return String::new();
    }
    t.rsplit(['\\', '/']).next().unwrap_or(t).to_string()
}

// ---------------------------------------------------------------------------
// Main renderer
// ---------------------------------------------------------------------------

/// Render the workspace hub modal as a centered card over a translucent backdrop.
///
/// Mount this element inside the root `Render` view when `is_workspace_picker_open()` is true
/// (or unconditionally; it only renders when mounted by the caller).
/// Clicking outside the card or pressing `Esc` closes the modal via `WORKSPACE_PICKER_OPEN`.
pub fn render_workspace_picker(
    state: &WorkspacePickerState,
    recent_workspaces: &[String],
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    // Host can drive tab through `WorkspacePickerState.tab`. Internal tab clicks update
    // `WORKSPACE_PICKER_TAB` and only update from `state.tab` when it changed externally.
    // Sync from host `state.tab` only when the host actually changed its provided value since
    // last frame (some hosts pass `tab: 0` placeholder every render; without this, every host
    // re-render would snap the internal tab back to 0 after a click or Alt+1/2/3).
    thread_local! {
        static LAST_HOST_PROVIDED_TAB: Cell<usize> = const { Cell::new(0) };
    }
    let prev_host_tab = LAST_HOST_PROVIDED_TAB.with(|h| h.replace(state.tab));
    if state.tab <= 2 && state.tab != prev_host_tab {
        WORKSPACE_PICKER_TAB.with(|t| t.set(state.tab));
        AUTO_FOCUS_TAB.with(|a| a.set(Some(state.tab)));
    }

    let tab = WORKSPACE_PICKER_TAB.with(|t| t.get()).min(2);
    LAST_RENDERED_TAB.with(|l| l.set(tab));

    let have_inputs = WS_PARENT_INPUT.with(|s| s.borrow().is_some())
        && WS_NAME_INPUT.with(|s| s.borrow().is_some())
        && WS_CLONE_URL_INPUT.with(|s| s.borrow().is_some())
        && WS_CLONE_DIR_INPUT.with(|s| s.borrow().is_some())
        && WS_PATH_INPUT.with(|s| s.borrow().is_some());

    if !have_inputs {
        ensure_inputs_deferred(cx);
    }

    let focus_idx = AUTO_FOCUS_TAB.with(|a| a.take()).or_else(|| {
        if WS_JUST_OPENED.with(|j| j.get()) {
            WS_JUST_OPENED.with(|j| j.set(false));
            Some(tab)
        } else {
            None
        }
    });
    if let Some(idx) = focus_idx {
        let target = match idx {
            1 => WS_NAME_INPUT.with(|s| s.borrow().clone()),
            2 => WS_CLONE_URL_INPUT.with(|s| s.borrow().clone()),
            _ => WS_PATH_INPUT.with(|s| s.borrow().clone()),
        };
        if let Some(ent) = target {
            schedule_focus_input(&ent, cx);
        }
    }

    let bg_elevated = p.c(&p.bg_elevated);
    let bg_card = p.c(&p.bg_card);
    let bg_hover = p.c(&p.bg_hover);
    let bg_active = p.c(&p.bg_active);
    let border_subtle = p.c(&p.border_subtle);
    let border_strong = p.c(&p.border_strong);
    let text_primary = p.c(&p.text_primary);
    let text_secondary = p.c(&p.text_secondary);
    let text_muted = p.c(&p.text_muted);
    let accent = p.c(&p.accent);

    // ---- Header ----
    let close_btn = div()
        .id("ws-picker-close-btn")
        .w(px(28.))
        .h(px(28.))
        .rounded(px(4.))
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(bg_hover))
        .tooltip(crate::i18n_gpui::tr_tooltip("workspace.close_tip"))
        .on_click(cx.listener(|this, _ev, _window, cx| {
            close_workspace_picker_action(this, cx);
        }))
        .child(icon("x", 14., text_secondary));

    let titlebar = div()
        .w_full()
        .h(px(46.))
        .px(px(16.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .flex_shrink_0()
        .border_b_1()
        .border_color(border_subtle)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(icon("folder", 15., accent))
                .child(
                    div()
                        .text_size(px(13.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(text_primary)
                        .child("Workspace"),
                ),
        )
        .child(close_btn);

    // ---- Tab strip ----
    let tab_defs: [(usize, &str, &str); 3] = [
        (0, crate::i18n::tr("common.open"), "folder"),
        (1, "New folder", "plus"),
        (2, "Clone repo", "git-fork"),
    ];
    let mut tabs_row = div()
        .w_full()
        .h(px(38.))
        .px(px(16.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .border_b_1()
        .border_color(border_subtle)
        .flex_shrink_0();

    for (idx, label, ico) in tab_defs {
        let selected = tab == idx;
        let tab_bg = if selected { bg_active } else { bg_card };
        let fg = if selected { text_primary } else { text_secondary };
        let ico_col = if selected { accent } else { text_muted };
        let bcol = if selected { border_strong } else { with_alpha(border_subtle, 0.0) };
        tabs_row = tabs_row.child(
            div()
                .id(SharedString::from(format!("ws-picker-tab-{}", idx)))
                .debug_selector(move || format!("ws-picker-tab-{}", idx))
                .h(px(27.))
                .px(px(10.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .rounded(px(5.))
                .bg(tab_bg)
                .border_1()
                .border_color(bcol)
                .cursor_pointer()
                .hover(move |s| s.bg(bg_hover))
                .on_click(cx.listener(move |_this, _ev, _window, cx| {
                    WORKSPACE_PICKER_TAB.with(|t| t.set(idx));
                    LAST_RENDERED_TAB.with(|l| l.set(idx));
                    AUTO_FOCUS_TAB.with(|a| a.set(Some(idx)));
                    WS_RECENT_SELECTED.with(|s| s.set(None));
                    cx.notify();
                }))
                .child(icon(ico, 13., ico_col))
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(if selected { FontWeight::SEMIBOLD } else { FontWeight::NORMAL })
                        .text_color(fg)
                        .child(label),
                ),
        );
    }

    let recent_clean: Vec<String> = recent_workspaces
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    if let Some(sel) = WS_RECENT_SELECTED.with(|s| s.get()) {
        if recent_clean.is_empty() {
            WS_RECENT_SELECTED.with(|s| s.set(None));
        } else if sel >= recent_clean.len() {
            WS_RECENT_SELECTED.with(|s| s.set(Some(recent_clean.len() - 1)));
        }
    }

    // ---- Body content ----
    let body = match tab {
        1 => render_new_folder_tab(p, cx).into_any_element(),
        2 => render_clone_tab(p, cx).into_any_element(),
        _ => render_open_tab(state, recent_workspaces, p, cx).into_any_element(),
    };

    let recent_len_down = recent_clean.len();
    let recent_len_up = recent_clean.len();
    let recent_for_enter = recent_clean.clone();

    let modal = div()
        .id("ws-picker-modal").debug_selector(|| "ws-picker-modal".to_string())
        .occlude()
        .w(px(MODAL_WIDTH))
        .max_w(relative(0.92))
        .max_h(relative(0.88))
        .rounded(px(8.))
        .bg(bg_elevated)
        .border_1()
        .border_color(border_strong)
        .shadow_lg()
        .flex()
        .flex_col()
        .overflow_hidden()
        .capture_action(cx.listener(move |_this, _: &MoveDown, _w, cx| {
            if WORKSPACE_PICKER_TAB.with(|t| t.get()) == 0 && recent_len_down > 0 {
                let next = WS_RECENT_SELECTED.with(|s| {
                    let cur = s.get();
                    let next = match cur {
                        None => 0,
                        Some(i) => (i + 1) % recent_len_down,
                    };
                    s.set(Some(next));
                    next
                });
                let _ = next;
                cx.stop_propagation();
                cx.notify();
            }
        }))
        .capture_action(cx.listener(move |_this, _: &MoveUp, _w, cx| {
            if WORKSPACE_PICKER_TAB.with(|t| t.get()) == 0 && recent_len_up > 0 {
                WS_RECENT_SELECTED.with(|s| {
                    let next = match s.get() {
                        None => recent_len_up - 1,
                        Some(i) => (i + recent_len_up - 1) % recent_len_up,
                    };
                    s.set(Some(next));
                });
                cx.stop_propagation();
                cx.notify();
            }
        }))
        .capture_action(cx.listener(move |_this, _: &Enter, _w, cx| {
            if WORKSPACE_PICKER_TAB.with(|t| t.get()) == 0 {
                let typed_empty = WS_PATH_INPUT
                    .with(|s| s.borrow().clone())
                    .map(|e| e.read(cx).value().trim().is_empty())
                    .unwrap_or(true);
                if typed_empty {
                    if let Some(sel) = WS_RECENT_SELECTED.with(|s| s.get()) {
                        if let Some(path) = recent_for_enter.get(sel) {
                            enqueue(WorkspaceAction::OpenFolderPath(path.clone()));
                            WORKSPACE_PICKER_OPEN.with(|o| o.set(false));
                            WS_RECENT_SELECTED.with(|s| s.set(None));
                            cx.stop_propagation();
                            cx.notify();
                        }
                    }
                }
            }
        }))
        .capture_action(cx.listener(|this, _: &gpui_kit::component::input::Escape, _w, cx| {
            cx.stop_propagation();
            close_workspace_picker_action(this, cx);
        }))
        .capture_key_down(cx.listener(|this, ev: &gpui_kit::KeyDownEvent, _w, cx| {
            let ks = &ev.keystroke;
            if ks.key.as_str() == "escape" {
                cx.stop_propagation();
                close_workspace_picker_action(this, cx);
            } else if (ks.modifiers.alt || ks.modifiers.secondary(cx)) && !ks.modifiers.shift {
                match ks.key.as_str() {
                    "1" => {
                        cx.stop_propagation();
                        WORKSPACE_PICKER_TAB.with(|t| t.set(0));
                        LAST_RENDERED_TAB.with(|l| l.set(0));
                        AUTO_FOCUS_TAB.with(|a| a.set(Some(0)));
                        WS_RECENT_SELECTED.with(|s| s.set(None));
                        cx.refresh_windows();
                    }
                    "2" => {
                        cx.stop_propagation();
                        WORKSPACE_PICKER_TAB.with(|t| t.set(1));
                        LAST_RENDERED_TAB.with(|l| l.set(1));
                        AUTO_FOCUS_TAB.with(|a| a.set(Some(1)));
                        WS_RECENT_SELECTED.with(|s| s.set(None));
                        cx.refresh_windows();
                    }
                    "3" => {
                        cx.stop_propagation();
                        WORKSPACE_PICKER_TAB.with(|t| t.set(2));
                        LAST_RENDERED_TAB.with(|l| l.set(2));
                        AUTO_FOCUS_TAB.with(|a| a.set(Some(2)));
                        WS_RECENT_SELECTED.with(|s| s.set(None));
                        cx.refresh_windows();
                    }
                    _ => {}
                }
            }
        }))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
        .on_scroll(|_ev, _w, cx| cx.stop_propagation())
        .child(titlebar)
        .child(tabs_row)
        .child(
            div()
                .id("ws-picker-body")
                .debug_selector(|| "ws-picker-body".to_string())
                .w_full()
                .max_h(px(430.))
                .overflow_y_scroll()
                .on_scroll(|_ev, _w, cx| cx.stop_propagation())
                .child(body),
        );

    let mut scrim_c = p.c(&p.bg_window);
    scrim_c.a = 0.68;

    deferred(
        div()
            .id("ws-picker-backdrop").debug_selector(|| "ws-picker-backdrop".to_string())
            .absolute()
            .inset_0()
            .p(px(16.))
            .bg(scrim_c)
            .flex()
            .items_center()
            .justify_center()
            .occlude()
            .on_mouse_down(MouseButton::Left, |_ev, _window, cx: &mut App| {
                WORKSPACE_PICKER_OPEN.with(|o| o.set(false));
                WS_RECENT_SELECTED.with(|s| s.set(None));
                cx.stop_propagation();
                cx.refresh_windows();
            })
            .on_scroll(|_ev, _window, cx: &mut App| cx.stop_propagation())
            .child(modal),
    )
    .with_priority(114)
    .into_any_element()
}

fn render_open_tab(
    state: &WorkspacePickerState,
    recent_workspaces: &[String],
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> gpui_kit::Div {
    let bg_hover = p.c(&p.bg_hover);
    let bg_active = p.c(&p.bg_active);
    let bg_input = p.c(&p.bg_input);
    let border_subtle = p.c(&p.border_subtle);
    let text_primary = p.c(&p.text_primary);
    let text_secondary = p.c(&p.text_secondary);
    let text_muted = p.c(&p.text_muted);
    let text_faint = p.c(&p.text_faint);
    let accent = p.c(&p.accent);

    let open_folder_card = div()
        .id("ws-open-folder-btn")
        .debug_selector(|| "ws-open-folder-btn".to_string())
        .flex_1()
        .min_w_0()
        .h(px(56.))
        .px(px(12.))
        .rounded(px(6.))
        .bg(bg_input)
        .border_1()
        .border_color(border_subtle)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(10.))
        .cursor_pointer()
        .hover(move |s| s.bg(bg_hover))
        .on_click(cx.listener(|_this, _ev, _w, cx| {
            enqueue(WorkspaceAction::PickFolderDialog);
            cx.notify();
        }))
        .child(
            div()
                .w(px(34.))
                .h(px(34.))
                .flex_shrink_0()
                .rounded(px(6.))
                .bg(p.c(&p.accent_soft))
                .flex()
                .items_center()
                .justify_center()
                .child(icon("folder", 18., accent)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(
                    div()
                        .text_size(px(12.5))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(text_primary)
                        .child(crate::i18n::tr("workspace.open_folder")),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(text_muted)
                        .child(crate::i18n::tr("workspace.subtitle")),
                ),
        )
        .child(icon("chevron-right", 14., text_muted));

    let use_cwd_btn = div()
        .id("ws-open-cwd-btn")
        .debug_selector(|| "ws-open-cwd-btn".to_string())
        .w(px(146.))
        .h(px(56.))
        .flex_shrink_0()
        .px(px(11.))
        .rounded(px(6.))
        .bg(bg_input)
        .border_1()
        .border_color(border_subtle)
        .flex()
        .flex_col()
        .items_start()
        .justify_center()
        .gap(px(4.))
        .cursor_pointer()
        .hover(move |s| s.bg(bg_hover))
        .tooltip(tip("Start a new session in the current working directory"))
        .on_click(cx.listener(|_this, _ev, _w, cx| {
            enqueue(WorkspaceAction::OpenExistingCwd);
            WORKSPACE_PICKER_OPEN.with(|o| o.set(false));
            cx.notify();
        }))
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(5.))
                .child(icon("corner-down-left", 12., text_secondary))
                .child(
                    div()
                        .text_size(px(11.5))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(text_primary)
                        .child(crate::i18n::tr("workspace.current_cwd")),
                ),
        )
        .child(
            div()
                .text_size(px(10.))
                .text_color(text_muted)
                .child(crate::i18n::tr("workspace.new_here")),
        );

    let mut outer = div()
        .w_full()
        .p(px(16.))
        .flex()
        .flex_col()
        .gap(px(12.))
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .gap(px(8.))
                .child(open_folder_card)
                .child(use_cwd_btn),
        );

    // Direct path bar (using host-supplied `state.path_input` when given, else internal field).
    let path_ent = state
        .path_input
        .clone()
        .or_else(|| WS_PATH_INPUT.with(|s| s.borrow().clone()));
    if let Some(ent_ref) = path_ent.clone() {
        let path_box = Input::new(&ent_ref)
            .w_full()
            .h(px(30.))
            .appearance(true)
            .bordered(true)
            .cleanable(true)
            .bg(bg_input)
            .text_size(px(12.))
            .text_color(text_primary)
            .prefix(icon("arrow-right", 12., text_muted));
        outer = outer.child(
            div()
                .id("ws-direct-path-row")
                .debug_selector(|| "ws-direct-path-row".to_string())
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(div().id("ws-open-path-input").debug_selector(|| "ws-open-path-input".to_string()).flex_1().min_w_0().child(path_box))
                .child(icon_text_button(
                    "ws-direct-open-btn",
                    "chevron-right",
                    crate::i18n::tr("common.open"),
                    p.c(&p.text_primary),
                    p.c(&p.bg_input),
                    bg_hover,
                    p.c(&p.border_strong),
                    "Open typed folder path",
                    cx,
                    move |_this, cx| {
                        let raw = ent_ref.read_with(cx, |st, _| st.value().to_string());
                        let clean = normalize_for_path(&raw);
                        if !clean.is_empty() {
                            enqueue(WorkspaceAction::OpenFolderPath(clean));
                            WORKSPACE_PICKER_OPEN.with(|o| o.set(false));
                        }
                        cx.notify();
                    },
                )),
        );
    }

    let header = div()
        .w_full()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .text_size(px(11.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(text_secondary)
                .child(crate::i18n::tr("workspace.recent")),
        )
        .child(
            div()
                .text_size(px(10.5))
                .text_color(text_faint)
                .child(format!("{}", recent_workspaces.len())),
        );
    outer = outer.child(header);

    if recent_workspaces.is_empty() {
        outer = outer.child(
            div()
                .w_full()
                .py(px(20.))
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(8.))
                .rounded(px(6.))
                .border_1()
                .border_color(border_subtle)
                .child(icon("clock", 18., text_faint))
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(text_muted)
                        .child(crate::i18n::tr("workspace.no_recent")),
                ),
        );
    } else {
        let mut list = div().w_full().flex().flex_col().gap(px(3.));
        let selected_recent = WS_RECENT_SELECTED.with(|s| s.get());
        let mut clean_idx = 0usize;
        for (i, raw_path) in recent_workspaces.iter().enumerate() {
            let path = raw_path.trim().to_string();
            if path.is_empty() {
                continue;
            }
            let is_sel = selected_recent == Some(clean_idx);
            clean_idx += 1;
            let name = workspace_display_name(&path);
            let remove_path = path.clone();
            let open_path = path.clone();

            let remove_btn = div()
                .id(SharedString::from(format!("ws-recent-remove-{}", i)))
                .w(px(26.))
                .h(px(26.))
                .flex_shrink_0()
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| s.bg(bg_active))
                .tooltip(crate::i18n_gpui::tr_tooltip("workspace.remove_recent_tip"))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |_this, _ev, _w, cx| {
                    cx.stop_propagation();
                    enqueue(WorkspaceAction::RemoveRecent(remove_path.clone()));
                    cx.notify();
                }))
                .child(icon("x", 12., text_faint));

            let row = div()
                .id(SharedString::from(format!("ws-recent-row-{}", i)))
                .w_full()
                .min_w_0()
                .h(px(46.))
                .px(px(9.))
                .rounded(px(5.))
                .when(is_sel, |d| d.bg(bg_active))
                .border_1()
                .border_color(if is_sel { accent } else { with_alpha(border_subtle, 0.7) })
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.))
                .cursor_pointer()
                .hover(move |s| s.bg(bg_hover))
                .on_click(cx.listener(move |_this, _ev, _w, cx| {
                    enqueue(WorkspaceAction::OpenFolderPath(open_path.clone()));
                    WORKSPACE_PICKER_OPEN.with(|o| o.set(false));
                    cx.notify();
                }))
                .child(icon("folder", 15., accent))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .w_full()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(12.))
                                .font_weight(FontWeight::SEMIBOLD)
                                .text_color(text_primary)
                                .child(name),
                        )
                        .child(
                            div()
                                .w_full()
                                .overflow_hidden()
                                .whitespace_nowrap()
                                .text_ellipsis()
                                .text_size(px(10.5))
                                .font_family(MONO_FONT)
                                .text_color(text_muted)
                                .child(path.clone()),
                        ),
                )
                .child(remove_btn);
            list = list.child(row);
        }
        outer = outer.child(list);
    }

    // Optional active sessions inside open workspaces: one-click in-place focus (never kills agents).
    // Host does not pass `app` reference, so host can also enqueue FocusSessionIndex via palette;
    // saved sessions supplied through `set_workspace_saved_sessions` are rendered as resume rows.
    let saved = SAVED_SESSIONS_BY_CWD.with(|s| s.borrow().clone());
    if !saved.is_empty() {
        outer = outer.child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .pt(px(4.))
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(text_secondary)
                        .child(crate::i18n::tr("workspace.saved_sessions")),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(text_faint)
                        .child(format!("{}", saved.len())),
                ),
        );
        let mut s_list = div().w_full().flex().flex_col().gap(px(2.));
        for (idx, sess) in saved.iter().take(12).enumerate() {
            let sp = sess.session_path.clone();
            let cwd_short = path_basename_short(&sess.cwd);
            s_list = s_list.child(
                div()
                    .id(SharedString::from(format!("ws-saved-session-{}", idx)))
                    .w_full()
                    .h(px(28.))
                    .px(px(9.))
                    .rounded(px(4.))
                    .flex()
                    .flex_row()
                    .items_center()
                    .gap(px(8.))
                    .cursor_pointer()
                    .hover(move |s| s.bg(bg_hover))
                    .tooltip(crate::i18n_gpui::tr_tooltip("workspace.open_saved_tip"))
                    .on_click(cx.listener(move |_this, _ev, _w, cx| {
                        // Encode session.open payload as OpenFolderPath? No: use dedicated host drain hook.
                        enqueue_session_resume(sp.clone(), cx);
                    }))
                    .child(icon("message", 12., text_muted))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(11.5))
                            .text_color(text_primary)
                            .child(sess.name.clone()),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .text_size(px(10.5))
                            .text_color(text_faint)
                            .child(format!("{} {}", cwd_short, sess.modified_label)),
                    ),
            );
        }
        outer = outer.child(s_list);
    }

    outer
}

fn enqueue_session_resume(session_path: String, cx: &mut Context<PrimeAgentApp>) {
    // Store pending session.open path in a dedicated thread-local queue so host can call bridge session.open.
    PENDING_SESSION_OPEN_PATH.with(|q| q.borrow_mut().push(session_path));
    WORKSPACE_PICKER_OPEN.with(|o| o.set(false));
    cx.notify();
}

thread_local! {
    static PENDING_SESSION_OPEN_PATH: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
}

/// Drain session resume requests (`sessions.open` / `session.open` RPC with `sessionPath`).
pub fn drain_pending_session_open_paths() -> Vec<String> {
    PENDING_SESSION_OPEN_PATH.with(|q| q.borrow_mut().drain(..).collect())
}

fn render_new_folder_tab(p: &ThemePalette, cx: &mut Context<PrimeAgentApp>) -> gpui_kit::Div {
    let parent_ent = WS_PARENT_INPUT.with(|s| s.borrow().clone());
    let name_ent = WS_NAME_INPUT.with(|s| s.borrow().clone());
    let parent_val = parent_ent
        .as_ref()
        .map(|e| e.read_with(cx, |st, _| st.value().to_string()))
        .unwrap_or_default();
    let name_val = name_ent
        .as_ref()
        .map(|e| e.read_with(cx, |st, _| st.value().to_string()))
        .unwrap_or_default();

    let name_ok = validate_folder_name(&name_val);
    let name_nonempty = !name_val.trim().is_empty();
    let valid = !parent_val.trim().is_empty() && name_ok;
    let preview_path = if valid {
        format!("{}\\{}", normalize_for_path(&parent_val), name_val.trim())
    } else {
        String::new()
    };

    let mut parent_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.));
    if let Some(ent) = &parent_ent {
        parent_row = parent_row.child(
            div().id("ws-new-parent-input").debug_selector(|| "ws-new-parent-input".to_string()).flex_1().min_w_0().child(text_input_box(ent, "folder", p, true, cx)),
        );
    }
    parent_row = parent_row.child(icon_text_button(
        "ws-new-browse-btn",
        "folder",
        "Browse",
        p.c(&p.text_secondary),
        p.c(&p.bg_input),
        p.c(&p.bg_hover),
        p.c(&p.border_strong),
        "Browse for parent directory",
        cx,
        |_this, cx| {
            enqueue(WorkspaceAction::PickFolderForNewWorkspace);
            cx.notify();
        },
    ));

    let mut col = div()
        .w_full()
        .p(px(16.))
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(field_label(
                    "Parent directory",
                    &format!("{} / 2 / 3 switch tabs", crate::platform::fmt_shortcut("Alt+1")),
                    p,
                ))
                .child(parent_row),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(field_label(
                    "New folder name",
                    if name_nonempty && !name_ok { "Invalid name" } else { "" },
                    p,
                ))
                .child(if let Some(ent) = &name_ent {
                    div().w_full().id("ws-new-name-input").debug_selector(|| "ws-new-name-input".to_string()).child(text_input_box(ent, "pencil", p, true, cx)).into_any_element()
                } else {
                    div().into_any_element()
                }),
        );

    if !preview_path.is_empty() {
        col = col.child(
            div()
                .w_full()
                .px(px(10.))
                .py(px(7.))
                .rounded(px(5.))
                .bg(p.c(&p.bg_input))
                .border_1()
                .border_color(p.c(&p.border_subtle))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(icon("arrow-right", 12., p.c(&p.accent)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .font_family(MONO_FONT)
                        .text_size(px(11.))
                        .text_color(p.c(&p.text_secondary))
                        .child(preview_path),
                ),
        );
    } else {
        col = col.child(
            div()
                .w_full()
                .text_size(px(10.5))
                .text_color(p.c(&p.text_muted))
                .child(crate::i18n::tr("workspace.new_folder_hint")),
        );
    }

    col.child(
        div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(px(8.))
            .child(icon_text_button(
                "ws-new-cancel-btn",
                "x",
                crate::i18n::tr("common.cancel"),
                p.c(&p.text_secondary),
                p.c(&p.bg_input),
                p.c(&p.bg_hover),
                p.c(&p.border_subtle),
                "Close without creating",
                cx,
                |this, cx| close_workspace_picker_action(this, cx),
            ))
            .child(primary_button(
                "ws-new-create-btn",
                "plus",
                "Create and open",
                p,
                valid,
                cx,
                |_this, cx| {
                    submit_new_folder_app(cx);
                },
            )),
    )
}

fn render_clone_tab(p: &ThemePalette, cx: &mut Context<PrimeAgentApp>) -> gpui_kit::Div {
    let url_ent = WS_CLONE_URL_INPUT.with(|s| s.borrow().clone());
    let dir_ent = WS_CLONE_DIR_INPUT.with(|s| s.borrow().clone());
    let url_val = url_ent
        .as_ref()
        .map(|e| e.read_with(cx, |st, _| st.value().to_string()))
        .unwrap_or_default();
    let dir_val = dir_ent
        .as_ref()
        .map(|e| e.read_with(cx, |st, _| st.value().to_string()))
        .unwrap_or_default();
    let valid = !url_val.trim().is_empty() && !dir_val.trim().is_empty();

    let parent_dir_val = normalize_for_path(&dir_val);
    let repo_name = repo_name_from_url(&url_val);
    let preview_target = if !parent_dir_val.is_empty() {
        format!("{}\\{}", parent_dir_val, repo_name)
    } else {
        String::new()
    };

    let mut dir_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(8.));
    if let Some(ent) = &dir_ent {
        dir_row = dir_row.child(
            div().id("ws-new-parent-input").debug_selector(|| "ws-new-parent-input".to_string()).flex_1().min_w_0().child(text_input_box(ent, "folder", p, true, cx)),
        );
    }
    dir_row = dir_row.child(icon_text_button(
        "ws-clone-browse-parent-btn",
        "folder",
        "Parent dir",
        p.c(&p.text_secondary),
        p.c(&p.bg_input),
        p.c(&p.bg_hover),
        p.c(&p.border_strong),
        "Pick the parent directory where git clone will run",
        cx,
        |_this, cx| {
            enqueue(WorkspaceAction::PickFolderForCloneTarget);
            cx.notify();
        },
    ));

    let mut col = div()
        .w_full()
        .p(px(16.))
        .flex()
        .flex_col()
        .gap(px(14.))
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(field_label("Git repository URL", "https or SSH", p))
                .child(if let Some(ent) = &url_ent {
                    text_input_box(ent, "link", p, true, cx).into_any_element()
                } else {
                    div().into_any_element()
                }),
        )
        .child(
            div()
                .w_full()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(field_label("Target parent directory", "Runs off UI thread", p))
                .child(dir_row),
        );

    if !preview_target.is_empty() {
        col = col.child(
            div()
                .w_full()
                .px(px(10.))
                .py(px(7.))
                .rounded(px(5.))
                .bg(p.c(&p.bg_input))
                .border_1()
                .border_color(p.c(&p.border_subtle))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .child(icon("branch", 12., p.c(&p.accent)))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .font_family(MONO_FONT)
                        .text_size(px(11.))
                        .text_color(p.c(&p.text_secondary))
                        .child(preview_target),
                ),
        );
    } else {
        col = col.child(
            div()
                .w_full()
                .text_size(px(10.5))
                .text_color(p.c(&p.text_muted))
                .child(crate::i18n::tr("workspace.clone_hint")),
        );
    }

    col.child(
        div()
            .w_full()
            .flex()
            .flex_row()
            .items_center()
            .justify_end()
            .gap(px(8.))
            .child(icon_text_button(
                "ws-clone-cancel-btn",
                "x",
                crate::i18n::tr("common.cancel"),
                p.c(&p.text_secondary),
                p.c(&p.bg_input),
                p.c(&p.bg_hover),
                p.c(&p.border_subtle),
                "Close without cloning",
                cx,
                |this, cx| close_workspace_picker_action(this, cx),
            ))
            .child(primary_button(
                "ws-clone-submit-btn",
                "git-fork",
                "Clone",
                p,
                valid,
                cx,
                |_this, cx| {
                    submit_clone_repo_app(cx);
                },
            )),
    )
}

#[cfg(all(test, feature = "test-support"))]
mod gpui_tests {
    use super::*;
    use gpui_kit::{Modifiers, TestAppContext, VisualTestContext, point, size};

    fn redraw(wcx: &mut VisualTestContext) {
        for _ in 0..4 {
            wcx.update(|w, cx| crate::test_redraw(w, cx));
            wcx.run_until_parked();
        }
    }

    #[gpui_kit::test]
    fn workspace_modal_inner_click_keeps_open_backdrop_click_closes(cx: &mut TestAppContext) {
        cx.update(|cx: &mut App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
        });
        let (app_ent, wcx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));
        wcx.simulate_resize(size(px(1280.), px(900.)));
        app_ent.update(wcx, |_a, cx| {
            open_workspace_picker_on_tab(0, cx);
            cx.notify();
        });
        redraw(wcx);

        assert!(is_workspace_picker_open(), "workspace picker initially open");
        let backdrop = wcx
            .debug_bounds("ws-picker-backdrop")
            .expect("ws-picker-backdrop rendered");
        let modal = wcx
            .debug_bounds("ws-picker-modal")
            .expect("ws-picker-modal rendered");

        // Click an inner button inside the modal (close button is in the titlebar);
        // use the New folder tab button as an ordinary inner control.
        let tab_btn = wcx.debug_bounds("ws-picker-tab-1").expect("tab 1 button");
        assert!(modal.contains(&tab_btn.center()));
        wcx.simulate_click(tab_btn.center(), Modifiers::default());
        wcx.run_until_parked();
        redraw(wcx);
        assert!(
            is_workspace_picker_open(),
            "clicking a button inside the modal must not close it"
        );

        // Re-read modal bounds because switching tabs changes card height.
        let modal = wcx
            .debug_bounds("ws-picker-modal")
            .expect("ws-picker-modal rendered after tab switch");
        // Click plain padding inside the modal card (near its bottom-left corner).
        let inner_pad = point(
            modal.origin.x + px(6.),
            modal.origin.y + modal.size.height - px(6.),
        );
        assert!(modal.contains(&inner_pad));
        assert!(backdrop.contains(&inner_pad));
        wcx.simulate_click(inner_pad, Modifiers::default());
        wcx.run_until_parked();
        redraw(wcx);
        assert!(
            is_workspace_picker_open(),
            "clicking modal padding must not bubble to backdrop close"
        );

        // Click well outside the modal card on the backdrop: closes the modal.
        let outside = point(px(20.), px(20.));
        assert!(backdrop.contains(&outside) && !modal.contains(&outside));
        wcx.simulate_click(outside, Modifiers::default());
        wcx.run_until_parked();
        redraw(wcx);
        assert!(
            !is_workspace_picker_open(),
            "clicking the backdrop closes the workspace modal"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folder_name_validation_handles_cjk_spaces_and_reserved_chars() {
        assert!(validate_folder_name("auth service"));
        assert!(validate_folder_name("项目 甲"));
        assert!(!validate_folder_name(""));
        assert!(!validate_folder_name("   "));
        assert!(!validate_folder_name(".."));
        assert!(!validate_folder_name("a/b"));
        assert!(!validate_folder_name("a:b"));
        assert!(!validate_folder_name("trailing."));
    }

    #[test]
    fn path_display_and_repo_name_helpers() {
        assert_eq!(workspace_display_name(r"C:\Users\nkanf\prime-agent\"), "prime-agent");
        assert_eq!(workspace_display_name("/home/dev/auth-service"), "auth-service");
        assert_eq!(repo_name_from_url("https://github.com/owner/repo.git"), "repo");
        assert_eq!(repo_name_from_url("git@github.com:org/name.git"), "name");
    }
}
