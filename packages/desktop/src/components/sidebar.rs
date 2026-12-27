//! Workspace-first sidebar navigation for Prime Agent.
//!
//! Mental model & visual language:
//! - Agents are first-class citizens. Workspaces (project directories) group
//!   agents at the top level, and spawn topology (`parent_idx`) structures
//!   sessions inside each workspace.
//! - The session tree is flattened into a `Vec<FlatRow>` and rendered through
//!   `gpui_kit::uniform_list` so 10,000+ sessions only instantiate visible rows.
//! - `+ New session` creates a session in the currently focused workspace project.
//! - Right-click context menus store window coordinates `(x, y)` in
//!   `PrimeAgentApp::sidebar_menu` as `Some((target_key, x, y))` and render in a
//!   window-level `deferred` layer with edge collision flip/clamp. Menus close on
//!   Esc, outside click, right-click elsewhere, or item activation.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::sync::Arc;

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::Sizable;
use gpui_kit::{
    anchored, canvas, deferred, div, point, prelude::*, px, quad, size, transparent_black, Anchor,
    AnchoredPositionMode, AnyElement, BorderStyle, Bounds, ClickEvent, Context, Corners, Edges,
    Entity, FocusHandle, FontWeight, Hsla, KeyDownEvent, ListSizingBehavior, MouseButton,
    MouseDownEvent, Pixels, SharedString, UniformListScrollHandle, WeakEntity, Window,
};
use gpui_kit::uniform_list;

use crate::icons::icon;
use crate::mock::{AgentRole, AgentStatus};
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

const FONT_MONO: &str = "Maple Mono NF CN";
const MENU_WIDTH: f32 = 264.0;
const MENU_ITEM_H: f32 = 28.0;
const MENU_HEADER_H: f32 = 34.0;
const MENU_PAD_Y: f32 = 10.0;
const MENU_MARGIN: f32 = 8.0;
const MENU_MIN_TOP: f32 = 38.0;
const ROW_H: f32 = 28.0;

#[cfg(test)]
thread_local! {
    static LAST_VIRTUAL_RENDERED_COUNT: Cell<usize> = const { Cell::new(0) };
    static LAST_FLAT_ROW_COUNT: Cell<usize> = const { Cell::new(0) };
}
const INDENT_STEP: f32 = 14.0;
const MAX_INDENT_DEPTH: usize = 8;
const MENU_PRIORITY: usize = 20;

// ---------------------------------------------------------------------------
// Public state + view-local transient state
// ---------------------------------------------------------------------------

/// Public sidebar state passed to [`render_sidebar`] as `&SidebarState`.
#[derive(Default, Debug)]
pub struct SidebarState {
    pub collapsed_projects: HashSet<String>,
}

impl SidebarState {
    pub fn new() -> Self {
        Self {
            collapsed_projects: HashSet::new(),
        }
    }
}

/// Internal view state that needs interior mutability from `&SidebarState` renders
/// and closures, without requiring any extra fields on `PrimeAgentApp`.
struct SidebarViewState {
    collapsed: HashSet<String>,
    collapsed_synced: bool,
    filter_input: Option<Entity<InputState>>,
    filter_open: bool,
    search_query: String,
    /// Workspace custom display label overrides keyed by normalized cwd key.
    workspace_labels: HashMap<String, String>,
    /// Inline rename target: `"agent"` (id = index string) or `"project"` (id = cwd key).
    rename_target: Option<(String, String)>,
    rename_input: Option<Entity<InputState>>,
    menu_focus: Option<FocusHandle>,
    list_scroll: UniformListScrollHandle,
    /// Flattened rows of the latest render; shared with uniform_list closures.
    flat_rows: Vec<FlatRow>,
    /// Status/context filter for crowded (>30 siblings) parent levels.
    status_filter_label: Option<String>,
}

thread_local! {
    static RENAME_CANCELLED: Cell<bool> = const { Cell::new(false) };
    static VIEW: RefCell<SidebarViewState> = RefCell::new(SidebarViewState {
        collapsed: HashSet::new(),
        collapsed_synced: false,
        filter_input: None,
        filter_open: false,
        search_query: String::new(),
        workspace_labels: HashMap::new(),
        rename_target: None,
        rename_input: None,
        menu_focus: None,
        list_scroll: UniformListScrollHandle::new(),
        flat_rows: Vec::new(),
        status_filter_label: None,
    });
}

fn with_view<R>(f: impl FnOnce(&mut SidebarViewState) -> R) -> R {
    VIEW.with(|v| f(&mut v.borrow_mut()))
}

fn read_view<R>(f: impl FnOnce(&SidebarViewState) -> R) -> R {
    VIEW.with(|v| f(&v.borrow()))
}

// ---------------------------------------------------------------------------
// Pure topology & workspace helpers
// ---------------------------------------------------------------------------

fn hidden_set(app: &PrimeAgentApp) -> HashSet<usize> {
    app.hidden_rail_agents.clone()
}

fn project_short_name(cwd: &str) -> String {
    let norm = cwd.replace('\\', "/");
    norm.trim_end_matches('/')
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("workspace")
        .to_string()
}

fn project_key_of(cwd: &str) -> String {
    cwd.replace('\\', "/").trim_end_matches('/').to_lowercase()
}

fn project_label(cwd: &str, labels: &HashMap<String, String>) -> String {
    let k = project_key_of(cwd);
    labels
        .get(&k)
        .filter(|s| !s.trim().is_empty())
        .cloned()
        .unwrap_or_else(|| project_short_name(cwd))
}

/// FNV-1a stable hash for element ids (never use raw names as element ids).
fn stable_hash(s: &str) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in s.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    h
}

/// Top-level agent sessions inside a given project directory.
fn project_root_agents(app: &PrimeAgentApp, cwd: &str, hidden: &HashSet<usize>) -> Vec<usize> {
    let cwd_key = project_key_of(cwd);
    let mut out = Vec::new();
    for (idx, s) in app.sessions.iter().enumerate() {
        if hidden.contains(&idx) || project_key_of(&s.cwd) != cwd_key {
            continue;
        }
        let is_top = match s.parent_idx {
            None => true,
            Some(pi) => {
                pi >= app.sessions.len()
                    || pi == idx
                    || hidden.contains(&pi)
                    || project_key_of(&app.sessions[pi].cwd) != cwd_key
            }
        };
        if is_top {
            out.push(idx);
        }
    }
    out
}

#[derive(Clone)]
struct ProjectInfo {
    key: String,
    label: String,
    cwd: String,
    root_idx: usize,
    roots: Vec<usize>,
    /// Total visible (non-hidden) sessions in this project.
    total_sessions: usize,
}

fn collect_projects(app: &PrimeAgentApp, labels: &HashMap<String, String>) -> Vec<ProjectInfo> {
    let hidden = hidden_set(app);
    let mut projects: Vec<ProjectInfo> = Vec::new();
    let mut index_by_key: HashMap<String, usize> = HashMap::new();

    for (idx, s) in app.sessions.iter().enumerate() {
        if hidden.contains(&idx) {
            continue;
        }
        let key = project_key_of(&s.cwd);
        if let Some(&pi) = index_by_key.get(&key) {
            projects[pi].total_sessions += 1;
        } else {
            let new_pi = projects.len();
            index_by_key.insert(key.clone(), new_pi);
            projects.push(ProjectInfo {
                label: project_label(&s.cwd, labels),
                key,
                cwd: s.cwd.clone(),
                root_idx: idx,
                roots: Vec::new(),
                total_sessions: 1,
            });
        }
    }

    for p in &mut projects {
        p.roots = project_root_agents(app, &p.cwd, &hidden);
        if !p.roots.contains(&p.root_idx) {
            if let Some(first) = p.roots.first().copied() {
                p.root_idx = first;
            }
        }
    }
    projects
}

fn matches_query(app: &PrimeAgentApp, idx: usize, q_lower: &str) -> bool {
    if q_lower.is_empty() {
        return true;
    }
    let s = &app.sessions[idx];
    s.name.to_lowercase().contains(q_lower)
        || s.cwd.to_lowercase().contains(q_lower)
        || s.model.to_lowercase().contains(q_lower)
}

/// Workspace root index for `+ New session`: project of the focused agent, else first project.
fn focused_project_root(app: &PrimeAgentApp, labels: &HashMap<String, String>) -> usize {
    if app.focus_agent_idx < app.sessions.len() {
        let focus_key = project_key_of(&app.sessions[app.focus_agent_idx].cwd);
        let projects = collect_projects(app, labels);
        if let Some(p) = projects.iter().find(|p| p.key == focus_key) {
            return p.root_idx;
        }
        return app.focus_agent_idx;
    }
    collect_projects(app, labels)
        .first()
        .map(|p| p.root_idx)
        .unwrap_or(0)
}

fn with_alpha(c: Hsla, a: f32) -> Hsla {
    gpui_kit::Rgba::from(c).alpha(a).into()
}

fn expand_project_in(app: &mut PrimeAgentApp, key: &str) {
    app.collapsed_projects.remove(key);
    with_view(|v| {
        v.collapsed.remove(key);
    });
}

pub(crate) fn tip_fn(label: String) -> impl Fn(&mut Window, &mut gpui_kit::App) -> gpui_kit::AnyView + 'static {
    let short = if label.chars().count() > 220 {
        label.chars().take(220).collect::<String>() + "…"
    } else {
        label
    };
    move |window, cx| Tooltip::new(short.clone()).build(window, cx)
}

// ---------------------------------------------------------------------------
// Flat row model (flattened once per render, virtualized via uniform_list)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum FlatRow {
    ProjectHeader {
        key: String,
        label: String,
        collapsed: bool,
        count_visible: usize,
        count_total: usize,
    },
    AgentRow {
        session_idx: usize,
        /// Display depth already clamped to `MAX_INDENT_DEPTH` so indent cannot explode.
        depth: usize,
        is_last_sibling: bool,
        /// Continuation flags (up to `MAX_INDENT_DEPTH` entries) for connector rails.
        ancestor_last_flags: Vec<bool>,
        show_elbow: bool,
        sibling_peer_count: usize,
    },
    /// Quick status/context filter strip shown when a level has > 30 children.
    FilterStrip {
        scope_key: String,
        label: String,
    },
    EmptyRow {
        message: String,
    },
}

fn status_tag(s: &AgentStatus) -> &'static str {
    match s {
        AgentStatus::Running => "running",
        AgentStatus::Idle => "idle",
        AgentStatus::Inactive => "inactive",
    }
}

/// Parse a status quick-filter tag stored in `SidebarViewState.status_filter_label`.
fn parse_status_filter(label: &Option<String>) -> Option<AgentStatus> {
    match label.as_deref() {
        Some("running") => Some(AgentStatus::Running),
        Some("idle") => Some(AgentStatus::Idle),
        Some("inactive") => Some(AgentStatus::Inactive),
        _ => None,
    }
}

struct TopologyIndex {
    n: usize,
    hidden: HashSet<usize>,
    children_map: Vec<Vec<usize>>,
    subtree_query_match: Vec<bool>,
    subtree_status_match: Vec<bool>,
    q_active: bool,
    status_active: bool,
}

impl TopologyIndex {
    fn build(app: &PrimeAgentApp, q_lower: &str, status_filter: &Option<AgentStatus>) -> Self {
        let q_active = !q_lower.is_empty();
        let status_active = status_filter.is_some();
        let n = app.sessions.len();
        let hidden = hidden_set(app);
        let cwd_keys: Vec<String> = app.sessions.iter().map(|s| project_key_of(&s.cwd)).collect();
        let mut children_map = vec![Vec::new(); n];
        for i in 0..n {
            if hidden.contains(&i) {
                continue;
            }
            if let Some(pi) = app.sessions[i].parent_idx {
                if pi < n && pi != i && !hidden.contains(&pi) && cwd_keys[pi] == cwd_keys[i] {
                    children_map[pi].push(i);
                }
            }
        }

        // Iterative post-order over every node (visits cycles at most once).
        let mut state = vec![0u8; n]; // 0=unvisited, 1=on stack, 2=done
        let mut subtree_query_match = vec![false; n];
        let mut subtree_status_match = vec![false; n];
        let self_query: Vec<bool> = (0..n)
            .map(|i| !hidden.contains(&i) && matches_query(app, i, q_lower))
            .collect();
        let self_status: Vec<bool> = (0..n)
            .map(|i| {
                !hidden.contains(&i)
                    && status_filter
                        .as_ref()
                        .map(|f| &app.sessions[i].status == f)
                        .unwrap_or(false)
            })
            .collect();

        for root in 0..n {
            if state[root] != 0 || hidden.contains(&root) {
                continue;
            }
            let mut stack = vec![(root, false)];
            while let Some((node, done)) = stack.pop() {
                if done {
                    let mut qm = self_query[node];
                    let mut sm = self_status[node];
                    for &c in &children_map[node] {
                        qm |= subtree_query_match[c];
                        sm |= subtree_status_match[c];
                    }
                    subtree_query_match[node] = qm;
                    subtree_status_match[node] = sm;
                    state[node] = 2;
                } else if state[node] == 0 {
                    state[node] = 1;
                    stack.push((node, true));
                    for &c in children_map[node].iter().rev() {
                        if state[c] == 0 {
                            stack.push((c, false));
                        }
                    }
                }
            }
        }

        Self {
            n,
            hidden,
            children_map,
            subtree_query_match,
            subtree_status_match,
            q_active,
            status_active,
        }
    }

    /// Iterative DFS of a visible subtree into `out` (no recursion -> deep trees safe).
    fn push_subtree(&self, out: &mut Vec<FlatRow>, root: usize, root_is_last: bool, peer_count: usize) {
        // Stack items: (idx, depth, anc_flags, is_last, show_elbow, peer_count, expanded)
        let mut emitted = vec![false; self.n];
        let mut stack = vec![(root, 0usize, Vec::new(), root_is_last, false, peer_count, false)];
        while let Some((idx, depth, anc, is_last, show_elbow, peers, expanded)) = stack.pop() {
            if idx >= self.n || self.hidden.contains(&idx) {
                continue;
            }
            if !expanded {
                // Cycle guard: a session index can only be emitted once.
                if emitted[idx] {
                    continue;
                }
                emitted[idx] = true;
                out.push(FlatRow::AgentRow {
                    session_idx: idx,
                    depth: depth.min(MAX_INDENT_DEPTH),
                    is_last_sibling: is_last,
                    ancestor_last_flags: anc.clone(),
                    show_elbow,
                    sibling_peer_count: peers,
                });
                stack.push((idx, depth, anc, is_last, show_elbow, peers, true));
                continue;
            }

            let children: Vec<usize> = self.children_map[idx]
                .iter()
                .copied()
                .filter(|&c| {
                    (!self.q_active || self.subtree_query_match[c])
                        && (!self.status_active || self.subtree_status_match[c])
                })
                .collect();
            let total = children.len();
            if children.len() > 30 {
                out.push(FlatRow::FilterStrip {
                    scope_key: format!("parent:{}", idx),
                    label: format!("{}", total),
                });
            }

            // Compute ancestor continuation flags for the child generation.
            let mut child_anc = anc.clone();
            if depth >= 1 {
                child_anc.push(!is_last);
            }
            while child_anc.len() > MAX_INDENT_DEPTH {
                child_anc.remove(0);
            }

            // Push in reverse so pop() yields left-to-right order.
            for (pos, ch) in children.into_iter().enumerate().rev() {
                stack.push((
                    ch,
                    depth + 1,
                    child_anc.clone(),
                    pos + 1 == total,
                    true,
                    total,
                    false,
                ));
            }
        }
    }
}

fn build_flat_rows(
    app: &PrimeAgentApp,
    labels: &HashMap<String, String>,
    query: &str,
    status_label: &Option<String>,
    v_collapsed: &HashSet<String>,
) -> Vec<FlatRow> {
    let projects = collect_projects(app, labels);
    let q_lower = query.trim().to_lowercase();
    let filtering = !q_lower.is_empty();
    let status_filter = parse_status_filter(status_label);
    let topo = TopologyIndex::build(app, &q_lower, &status_filter);
    let status_active = status_filter.is_some();

    let mut emitted_global = vec![false; app.sessions.len()];
    let mut out = Vec::new();
    if projects.is_empty() {
        out.push(FlatRow::EmptyRow {
            message: if app.sessions.is_empty() {
                "No sessions".into()
            } else {
                "All sessions hidden".into()
            },
        });
        return out;
    }

    let mut matched_any_project = false;
    for proj in &projects {
        let collapsed_now =
            v_collapsed.contains(&proj.key) || app.collapsed_projects.contains(&proj.key);
        // When searching, collapsed projects are ignored (auto-expanded).
        let effective_collapsed = collapsed_now && !filtering && !status_active;
        let filtered_roots: Vec<usize> = proj
            .roots
            .iter()
            .copied()
            .filter(|r| {
                (!filtering || topo.subtree_query_match[*r])
                    && (!status_active || topo.subtree_status_match[*r])
            })
            .collect();

        if (filtering || status_active) && filtered_roots.is_empty() {
            continue;
        }
        matched_any_project = true;

        // Compute visible row slice into a temp buffer so header count is exact.
        let mut body_rows: Vec<FlatRow> = Vec::new();
        if !effective_collapsed {
            let n_roots = filtered_roots.len();
            for (pos, r_idx) in filtered_roots.into_iter().enumerate() {
                let mut tmp = Vec::new();
                topo.push_subtree(&mut tmp, r_idx, pos + 1 == n_roots, n_roots);
                for row in tmp {
                    if let FlatRow::AgentRow { session_idx, .. } = &row {
                        if emitted_global[*session_idx] {
                            continue;
                        }
                        emitted_global[*session_idx] = true;
                    }
                    body_rows.push(row);
                }
            }
        }
        let agent_count = body_rows
            .iter()
            .filter(|r| matches!(r, FlatRow::AgentRow { .. }))
            .count();
        let total_count = if filtering || status_active {
            agent_count
        } else {
            proj.total_sessions
        };

        out.push(FlatRow::ProjectHeader {
            key: proj.key.clone(),
            label: proj.label.clone(),
            collapsed: effective_collapsed,
            count_visible: if effective_collapsed {
                topo_project_visible_count(app, proj, &topo.hidden)
            } else {
                agent_count
            },
            count_total: total_count,
        });
        out.extend(body_rows);
    }

    if !matched_any_project {
        out.push(FlatRow::EmptyRow {
            message: if filtering {
                format!("No sessions match \"{}\"", query.trim())
            } else if app.sessions.is_empty() {
                "No sessions yet".into()
            } else {
                "No visible sessions".into()
            },
        });
    }

    out
}

fn topo_project_visible_count(app: &PrimeAgentApp, proj: &ProjectInfo, hidden: &HashSet<usize>) -> usize {
    app.sessions
        .iter()
        .enumerate()
        .filter(|(i, s)| !hidden.contains(i) && project_key_of(&s.cwd) == proj.key)
        .count()
}

// ---------------------------------------------------------------------------
// Input entities & inline rename lifecycle
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Input entities & inline rename lifecycle
// ---------------------------------------------------------------------------

fn ensure_filter_input(cx: &mut Context<PrimeAgentApp>) -> Option<Entity<InputState>> {
    if let Some(e) = read_view(|v| v.filter_input.clone()) {
        return Some(e);
    }
    for h in cx.windows() {
        if let Ok(ent) = h.update(cx, |_v, window, cx_app| {
            cx_app.new(|cx| InputState::new(window, cx).placeholder("Filter sessions..."))
        }) {
            cx.subscribe(&ent, |_this, emitter, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let q = emitter.read(cx).value().to_string();
                    with_view(|v| v.search_query = q);
                    cx.notify();
                }
            })
            .detach();
            with_view(|v| v.filter_input = Some(ent.clone()));
            return Some(ent);
        }
    }
    None
}

fn begin_rename(
    target_kind: &str,
    target_id: String,
    initial_value: String,
    cx: &mut Context<PrimeAgentApp>,
) {
    RENAME_CANCELLED.with(|f| f.set(false));
    for h in cx.windows() {
        let created = h.update(cx, |_v, window, cx_app| {
            cx_app.new(|cx| {
                let mut s = InputState::new(window, cx).placeholder(if target_kind == "agent" {
                    "Rename session"
                } else {
                    "Rename workspace label"
                });
                s.set_value(initial_value.clone(), window, cx);
                s
            })
        });
        if let Ok(ent) = created {
            let kind_for_sub = target_kind.to_string();
            let id_for_sub = target_id.clone();
            cx.subscribe(&ent, move |this, emitter, event: &InputEvent, cx| {
                let is_target = with_view(|v| {
                    v.rename_target
                        .as_ref()
                        .map(|(k, id)| k == &kind_for_sub && id == &id_for_sub)
                        .unwrap_or(false)
                });
                if !is_target {
                    return;
                }
                match event {
                    InputEvent::PressEnter { .. } => {
                        let new_text = emitter.read(cx).value().to_string().trim().to_string();
                        let cancelled = RENAME_CANCELLED.with(|f| f.get());
                        RENAME_CANCELLED.with(|f| f.set(false));
                        with_view(|v| v.rename_target = None);
                        if !cancelled && !new_text.is_empty() {
                            commit_rename(this, &kind_for_sub, &id_for_sub, new_text, cx);
                        } else {
                            cx.notify();
                        }
                    }
                    InputEvent::Blur => {
                        let cancelled = RENAME_CANCELLED.with(|f| f.get());
                        let new_text = emitter.read(cx).value().to_string().trim().to_string();
                        with_view(|v| v.rename_target = None);
                        if !cancelled && !new_text.is_empty() {
                            commit_rename(this, &kind_for_sub, &id_for_sub, new_text, cx);
                        } else {
                            cx.notify();
                        }
                    }
                    _ => {}
                }
            })
            .detach();

            let focus_ent = ent.clone();
            let _ = h.update(cx, |_v, window, cx_app| {
                focus_ent.update(cx_app, |s, cx| {
                    s.focus(window, cx);
                    s.select_all(window, cx);
                });
            });
            with_view(|v| {
                v.rename_input = Some(ent);
                v.rename_target = Some((target_kind.to_string(), target_id));
            });
            cx.notify();
            return;
        }
    }
}

fn commit_rename(
    this: &mut PrimeAgentApp,
    kind: &str,
    id: &str,
    new_text: String,
    cx: &mut Context<PrimeAgentApp>,
) {
    if kind == "agent" {
        if let Ok(idx) = id.parse::<usize>() {
            this.rename_session(idx, new_text, cx);
        }
    } else {
        with_view(|v| {
            v.workspace_labels.insert(id.to_string(), new_text);
        });
        cx.notify();
    }
}

fn cancel_rename(cx: &mut Context<PrimeAgentApp>) {
    RENAME_CANCELLED.with(|f| f.set(true));
    with_view(|v| {
        v.rename_target = None;
    });
    cx.notify();
}

fn menu_divider_count(key: &str) -> usize {
    if key.starts_with("agent:") { 2 } else { 0 }
}

/// Estimate exact menu height in px from its item count and separators.
fn estimate_menu_height(item_count: usize, dividers: usize) -> f32 {
    MENU_HEADER_H
        + item_count as f32 * MENU_ITEM_H
        + dividers as f32 * 5.0 // my(2.) * 2 + h(1.)
        + MENU_PAD_Y
}

/// Pure edge-collision solver (window coordinates in, window coordinates out).
///
/// Default: top-left at `(mouse_x - 4, mouse_y - 4)`. If the right or bottom edge
/// would overflow `window - 8`, flips to the left/top of the cursor; if still
/// overflowing, clamps into `[8, window - menu_size - 8]` and `y >= max(38, min_top)`.
fn solve_menu_position(
    mouse_x: f32,
    mouse_y: f32,
    menu_w: f32,
    menu_h: f32,
    window_w: f32,
    window_h: f32,
) -> (f32, f32) {
    let win_w = window_w.max(1.0);
    let win_h = window_h.max(1.0);
    let top_limit = MENU_MIN_TOP.min(win_h);
    let bottom_limit = (win_h - MENU_MARGIN).max(top_limit);
    let right_limit = (win_w - MENU_MARGIN).max(MENU_MARGIN.min(win_w));

    // Default alignment: slightly up-left of cursor arrow tip.
    let mut x = mouse_x - 4.0;
    let mut y = mouse_y - 4.0;

    if x + menu_w > right_limit {
        let flipped_x = mouse_x - menu_w;
        x = if flipped_x >= MENU_MARGIN {
            flipped_x
        } else {
            (right_limit - menu_w).max(MENU_MARGIN)
        };
    }
    if x < MENU_MARGIN {
        x = MENU_MARGIN;
    }
    if x + menu_w > right_limit {
        x = (right_limit - menu_w).max(0.0);
    }

    if y + menu_h > bottom_limit {
        let flipped_y = mouse_y - menu_h - 4.0;
        y = if flipped_y >= top_limit {
            flipped_y
        } else {
            (bottom_limit - menu_h).max(top_limit)
        };
    }
    y = y.clamp(top_limit, (bottom_limit - menu_h).max(top_limit));
    (x, y)
}

fn open_context_menu(
    this: &mut PrimeAgentApp,
    key: String,
    ev: &MouseDownEvent,
    w: &mut Window,
    cx: &mut Context<PrimeAgentApp>,
) {
    let mx: f32 = f32::from(ev.position.x);
    let my: f32 = f32::from(ev.position.y);
    // Persist real mouse coordinates in the public contract field.
    this.sidebar_menu = Some((key, mx, my));
    if let Some(fh) = read_view(|v| v.menu_focus.clone()) {
        fh.focus(w, cx);
    }
}

// ---------------------------------------------------------------------------
// Header: New session + filter toggle + filter input row
// ---------------------------------------------------------------------------
fn render_header(
    _app: &PrimeAgentApp,
    p: &ThemePalette,
    filter_input: Option<Entity<InputState>>,
    filter_open: bool,
    cx: &mut Context<PrimeAgentApp>,
) -> gpui_kit::Div {
    let accent_fg = p.c(&p.accent);
    let text_primary = p.c(&p.text_primary);
    let text_muted = p.c(&p.text_muted);
    let border = p.c(&p.border_subtle);
    let hover_bg = p.c(&p.bg_hover);
    let input_bg = p.c(&p.bg_input);
    let query_nonempty = !read_view(|v| v.search_query.trim().is_empty());
    let search_active = filter_open || query_nonempty;

    let new_btn = div()
        .id("sb-new-session-btn")
        .flex_1()
        .min_w_0()
        .h(px(28.))
        .px(px(9.))
        .rounded(px(5.))
        .bg(with_alpha(accent_fg, 0.12))
        .border_1()
        .border_color(with_alpha(accent_fg, 0.26))
        .hover(move |s| s.bg(with_alpha(accent_fg, 0.2)))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(px(6.))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(|this, _ev, _w, cx| {
            let labels = read_view(|v| v.workspace_labels.clone());
            let root_idx = focused_project_root(this, &labels);
            if let Some(cwd) = this.sessions.get(root_idx).map(|s| project_key_of(&s.cwd)) {
                expand_project_in(this, &cwd);
            }
            this.sidebar_menu = None;
            this.create_session_in_project(root_idx, cx);
        }))
        .child(icon("plus", 13., accent_fg))
        .child(
            div()
                .text_size(px(12.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(text_primary)
                .child("New session"),
        );

    let search_btn = div()
        .id("sb-filter-toggle-btn")
        .w(px(28.))
        .h(px(28.))
        .rounded(px(5.))
        .bg(if search_active {
            with_alpha(accent_fg, 0.14)
        } else {
            transparent_black()
        })
        .hover(move |s| s.bg(hover_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |this, _ev, w, cx| {
            let now_open = with_view(|v| {
                v.filter_open = !v.filter_open;
                if !v.filter_open {
                    v.search_query.clear();
                }
                v.filter_open
            });
            if now_open {
                if let Some(ent) = ensure_filter_input(cx) {
                    ent.update(cx, |s, cx_in| {
                        s.focus(w, cx_in);
                    });
                }
            }
            this.sidebar_menu = None;
            cx.notify();
        }))
        .child(icon(
            "search",
            13.,
            if search_active { accent_fg } else { text_muted },
        ));

    let top_row = div()
        .w_full()
        .h(px(44.))
        .px(px(10.))
        .flex()
        .items_center()
        .gap(px(6.))
        .flex_shrink_0()
        .child(new_btn)
        .child(search_btn);

    let mut wrap = div()
        .w_full()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .border_b_1()
        .border_color(border)
        .child(top_row);

    if filter_open || query_nonempty {
        if let Some(ent) = filter_input {
            wrap = wrap.child(
                div().w_full().px(px(10.)).pb(px(9.)).flex_shrink_0().child(
                    Input::new(&ent)
                        .xsmall()
                        .h(px(26.))
                        .w_full()
                        .appearance(true)
                        .bordered(true)
                        .cleanable(true)
                        .bg(input_bg)
                        .text_size(px(11.))
                        .prefix(icon("search", 11., text_muted)),
                ),
            );
        }
    }

    wrap
}

// ---------------------------------------------------------------------------
// Row renderers (all rows fixed ROW_H height for uniform_list)
// ---------------------------------------------------------------------------

fn render_project_row(
    this: &Entity<PrimeAgentApp>,
    p: &ThemePalette,
    key: String,
    label: String,
    collapsed: bool,
    count_visible: usize,
    count_total: usize,
) -> AnyElement {
    let text_primary = p.c(&p.text_primary);
    let text_muted = p.c(&p.text_muted);
    let text_faint = p.c(&p.text_faint);
    let accent = p.c(&p.accent);
    let hover_bg = p.c(&p.bg_hover);

    let menu_target = format!("project:{}", key);
    let menu_open = MENU_KEY_SNAPSHOT.with(|m| m.borrow().as_ref().map(|k| k == &menu_target).unwrap_or(false));

    let renaming = read_view(|v| {
        v.rename_target
            .as_ref()
            .map(|(k, id)| k == "project" && id == &key)
            .unwrap_or(false)
    });
    let rename_ent = read_view(|v| v.rename_input.clone());

    let label_el: AnyElement = if renaming {
        if let Some(ent) = rename_ent {
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .child(
                    Input::new(&ent)
                        .xsmall()
                        .h(px(22.))
                        .w_full()
                        .appearance(true)
                        .bordered(true)
                        .cleanable(false)
                        .bg(p.c(&p.bg_input))
                        .text_size(px(11.)),
                )
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(11.5))
                .child(SharedString::from(label.clone()))
                .into_any_element()
        }
    } else {
        div()
            .flex_1()
            .min_w_0()
            .truncate()
            .text_size(px(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(text_primary)
            .child(SharedString::from(label.clone()))
            .into_any_element()
    };

    let count_str = if count_visible == count_total {
        format!("{}", count_total)
    } else {
        format!("{}/{}", count_visible, count_total)
    };

    let key_c = key.clone();
    let mut row = div()
        .id(SharedString::from(format!("sb-proj-{:016x}", stable_hash(&key))))
        .w_full()
        .h(px(ROW_H))
        .px(px(8.))
        .rounded(px(4.))
        .bg(if menu_open {
            hover_bg
        } else {
            transparent_black()
        })
        .hover(move |s| s.bg(hover_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(px(6.))
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_click(weak_listener(this, move |this, _ev: &ClickEvent, _w, cx| {
            let key = key_c.clone();
            let renaming_here = read_view(|v| {
                v.rename_target
                    .as_ref()
                    .map(|(k, id)| k == "project" && id == &key)
                    .unwrap_or(false)
            });
            this.sidebar_menu = None;
            if renaming_here {
                return;
            }
            let now_collapsed = with_view(|v| {
                if v.collapsed.contains(&key) {
                    v.collapsed.remove(&key);
                    false
                } else {
                    v.collapsed.insert(key.clone());
                    true
                }
            });
            if now_collapsed {
                this.collapsed_projects.insert(key.clone());
            } else {
                this.collapsed_projects.remove(&key);
            }
            cx.notify();
        }))
        .on_mouse_down(
            MouseButton::Right,
            weak_listener(this, move |this, ev: &MouseDownEvent, w: &mut Window, cx| {
                cx.stop_propagation();
                open_context_menu(this, format!("project:{}", key), ev, w, cx);
                cx.notify();
            }),
        )
        .child(icon(
            if collapsed { "chevron-right" } else { "chevron-down" },
            11.,
            text_muted,
        ))
        .child(icon("folder", 13., if collapsed { text_muted } else { accent }))
        .child(label_el)
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(10.))
                .text_color(text_faint)
                .child(count_str),
        );

    row = row.tooltip(tip_fn(format!("{} (click to {})", label, if collapsed { "expand" } else { "collapse" })));
    row.into_any_element()
}

/// Build an `Fn(&E, &mut Window, &mut App)` callback from a closure over `&mut PrimeAgentApp`.
fn weak_listener<E: 'static>(
    entity: &Entity<PrimeAgentApp>,
    f: impl Fn(&mut PrimeAgentApp, &E, &mut Window, &mut Context<PrimeAgentApp>) + 'static,
) -> impl Fn(&E, &mut Window, &mut gpui_kit::App) + 'static {
    let weak: WeakEntity<PrimeAgentApp> = entity.downgrade();
    move |ev: &E, window: &mut Window, cx: &mut gpui_kit::App| {
        let _ = weak.update(cx, |this, cx_app| f(this, ev, window, cx_app));
    }
}

thread_local! {
    static MENU_KEY_SNAPSHOT: RefCell<Option<String>> = RefCell::new(None);
}

fn paint_vline(window: &mut Window, x: f32, y: f32, h: f32, c: Hsla) {
    if h <= 0.0 {
        return;
    }
    window.paint_quad(quad(
        Bounds {
            origin: point(px(x), px(y)),
            size: size(px(1.0), px(h)),
        },
        Corners::all(px(0.)),
        c,
        Edges::all(px(0.)),
        transparent_black(),
        BorderStyle::Solid,
    ));
}

fn paint_hline(window: &mut Window, x: f32, y: f32, w: f32, c: Hsla) {
    if w <= 0.0 {
        return;
    }
    window.paint_quad(quad(
        Bounds {
            origin: point(px(x), px(y)),
            size: size(px(w), px(1.0)),
        },
        Corners::all(px(0.)),
        c,
        Edges::all(px(0.)),
        transparent_black(),
        BorderStyle::Solid,
    ));
}

fn build_gutter(
    depth: usize,
    anc_flags: Vec<bool>,
    is_last: bool,
    show_elbow: bool,
    line_color: Hsla,
    elbow_color: Hsla,
    row_h: f32,
) -> AnyElement {
    let d = depth.min(MAX_INDENT_DEPTH);
    // Ancestor levels are capped so deep nesting never explodes horizontally.
    let eff_anc: Vec<bool> = if anc_flags.len() > d {
        anc_flags[anc_flags.len() - d..].to_vec()
    } else {
        anc_flags
    };
    // Slot spacing: keep rails inside a compact gutter (14px per level).
    let width = 8.0 + d as f32 * INDENT_STEP;
    canvas(
        move |_, _, _| (),
        move |bounds: Bounds<Pixels>, _, window: &mut Window, _cx| {
            let ox = f32::from(bounds.origin.x);
            let oy = f32::from(bounds.origin.y);
            let h = f32::from(bounds.size.height);
            let mid_y = oy + row_h * 0.5;

            for (k, cont) in eff_anc.iter().enumerate() {
                if *cont {
                    let x = ox + 14.0 + k as f32 * INDENT_STEP;
                    paint_vline(window, x, oy, h, line_color);
                }
            }

            if show_elbow && d >= 1 {
                let elbow_x = ox + 14.0 + (d - 1) as f32 * INDENT_STEP;
                let v_h = if is_last { mid_y - oy } else { h };
                paint_vline(window, elbow_x, oy, v_h, elbow_color);
                paint_hline(window, elbow_x, mid_y - 0.5, (width - 2.0 - (d - 1) as f32 * INDENT_STEP - 8.0).max(3.0), elbow_color);
            }
        },
    )
    .w(px(width))
    .h(px(row_h))
    .flex_shrink_0()
    .into_any_element()
}

fn render_meta_agent_row(
    this: &Entity<PrimeAgentApp>,
    p: &ThemePalette,
    meta: &[SessionMeta],
    focus_idx: usize,
    idx: usize,
    depth: usize,
    is_last: bool,
    anc_flags: Vec<bool>,
    show_elbow: bool,
    peer_count: usize,
) -> AnyElement {
    let Some(s) = meta.get(idx) else {
        return div().w_full().h(px(ROW_H)).into_any_element();
    };
    let selected = focus_idx == idx;
    let accent = p.c(&p.accent);
    let text_primary = p.c(&p.text_primary);
    let text_secondary = p.c(&p.text_secondary);
    let text_muted = p.c(&p.text_muted);
    let hover_bg = p.c(&p.bg_hover);
    let selected_bg = p.c(&p.bg_selected);
    let line_color = with_alpha(p.c(&p.border_strong), 0.8);
    let elbow_color = if selected {
        with_alpha(accent, 0.85)
    } else if peer_count > 1 {
        with_alpha(p.c(&p.sibling), 0.65)
    } else {
        line_color
    };

    let menu_key = format!("agent:{}", idx);
    let menu_open = MENU_KEY_SNAPSHOT.with(|m| {
        m.borrow().as_ref().map(|k| k == &menu_key).unwrap_or(false)
    });

    let status_indicator = match s.status {
        AgentStatus::Running => div()
            .w(px(12.))
            .h(px(12.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(p.c(&p.running))),
        AgentStatus::Idle => div()
            .w(px(12.))
            .h(px(12.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(7.))
                    .h(px(7.))
                    .rounded_full()
                    .border_1()
                    .border_color(text_muted),
            ),
        AgentStatus::Inactive => div()
            .w(px(12.))
            .h(px(12.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .child(
                div()
                    .w(px(5.))
                    .h(px(5.))
                    .rounded_full()
                    .bg(p.c(&p.text_faint)),
            ),
    };

    let role_icon = if s.role == AgentRole::Sibling {
        Some(icon("sibling", 11., with_alpha(p.c(&p.sibling), 0.9)))
    } else {
        None
    };

    let renaming = read_view(|v| {
        v.rename_target
            .as_ref()
            .map(|(k, id)| k == "agent" && id == &idx.to_string())
            .unwrap_or(false)
    });
    let rename_ent = read_view(|v| v.rename_input.clone());

    let name_el: AnyElement = if renaming {
        if let Some(ent) = rename_ent {
            div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .child(
                    Input::new(&ent)
                        .xsmall()
                        .h(px(22.))
                        .w_full()
                        .appearance(true)
                        .bordered(true)
                        .cleanable(false)
                        .bg(p.c(&p.bg_input))
                        .text_size(px(11.)),
                )
                .into_any_element()
        } else {
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(12.))
                .child(SharedString::from(s.name.clone()))
                .into_any_element()
        }
    } else {
        div()
            .flex_1()
            .min_w_0()
            .overflow_hidden()
            .whitespace_nowrap()
            .text_ellipsis()
            .truncate()
            .text_size(px(12.))
            .font_weight(if selected {
                FontWeight::MEDIUM
            } else {
                FontWeight::NORMAL
            })
            .text_color(if selected {
                text_primary
            } else {
                text_secondary
            })
            .child(SharedString::from(s.name.clone()))
            .into_any_element()
    };

    let tip_text = format!(
        "{}\n{}  {}\n{}",
        s.name,
        status_tag(&s.status),
        s.model,
        s.cwd
    );

    let mut row = div()
        .id(SharedString::from(format!("sb-agent-row-{}", idx)))
        .relative()
        .w_full()
        .h(px(ROW_H))
        .pl(px(6.))
        .pr(px(8.))
        .rounded(px(4.))
        .bg(if selected {
            selected_bg
        } else if menu_open {
            hover_bg
        } else {
            transparent_black()
        })
        .hover(move |s| s.bg(hover_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(px(6.))
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_click(weak_listener(this, move |this, ev: &ClickEvent, _w, cx| {
            let renaming_this = read_view(|v| {
                v.rename_target
                    .as_ref()
                    .map(|(k, id)| k == "agent" && id == &idx.to_string())
                    .unwrap_or(false)
            });
            if renaming_this {
                return;
            }
            if this.sidebar_menu.is_some() {
                this.sidebar_menu = None;
            }
            let m = ev.modifiers();
            this.handle_sidebar_session_click(idx, m.control, m.shift, cx);
        }))
        .on_mouse_down(
            MouseButton::Right,
            weak_listener(this, move |this, ev: &MouseDownEvent, w: &mut Window, cx| {
                cx.stop_propagation();
                open_context_menu(this, format!("agent:{}", idx), ev, w, cx);
                cx.notify();
            }),
        )
        .child(build_gutter(depth, anc_flags, is_last, show_elbow, line_color, elbow_color, ROW_H));

    if selected {
        row = row.child(
            div()
                .absolute()
                .left(px(0.))
                .top(px(5.))
                .w(px(2.))
                .h(px(ROW_H - 10.0))
                .rounded_full()
                .bg(accent),
        );
    }

    row = row.child(status_indicator);
    if let Some(ri) = role_icon {
        row = row.child(ri);
    }
    row = row.child(name_el);
    if let Some(pct) = s.ctx_percent {
        row = row.child(
            div()
                .flex_shrink_0()
                .text_size(px(10.))
                .text_color(if selected { text_secondary } else { text_muted })
                .child(format!("{}%", pct)),
        );
    }

    row = row.tooltip(tip_fn(tip_text));
    row.into_any_element()
}

fn render_filter_strip_row(
    p: &ThemePalette,
    scope_key: String,
    label: String,
) -> AnyElement {
    let hover_bg = p.c(&p.bg_hover);
    let text_muted = p.c(&p.text_muted);
    let accent = p.c(&p.accent);
    let current = read_view(|v| v.status_filter_label.clone());
    let next_label = |cur: &Option<String>| -> Option<String> {
        match cur.as_deref() {
            None => Some("running".to_string()),
            Some("running") => Some("idle".to_string()),
            Some("idle") => Some("inactive".to_string()),
            Some(_) => None,
        }
    };
    let next = next_label(&current);
    let display = match next.as_deref() {
        None => label.clone(),
        Some(tag) => format!("{}: {}", label, tag),
    };
    let tip_label = match next.as_deref() {
        None => format!("{} subagents. Click to filter by status", label),
        Some(tag) => format!("Filter: {}. Click for next status or to clear", tag),
    };

    div()
        .id(SharedString::from(format!("sb-filter-strip-{:016x}", stable_hash(&scope_key))))
        .w_full()
        .h(px(ROW_H))
        .px(px(12.))
        .rounded(px(4.))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(px(6.))
        .overflow_hidden()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_click(move |_ev: &ClickEvent, _w, cx| {
            let next_val = next_label(&read_view(|v| v.status_filter_label.clone()));
            with_view(|v| v.status_filter_label = next_val);
            cx.refresh_windows();
        })
        .child(icon("sliders", 11., if current.is_some() { accent } else { text_muted }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(10.5))
                .text_color(if current.is_some() { accent } else { text_muted })
                .child(SharedString::from(display)),
        )
        .tooltip(tip_fn(tip_label))
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Context menus
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
enum MenuAction {
    NewSessionInProject(usize),
    RenameWorkspace(String, String),
    CopyText(String),
    CollapseProject(String),
    NewSibling(usize),
    ForkAgent(usize),
    RenameAgent(usize),
    OpenBeside(usize),
    HideAgent(usize),
}

struct MenuItemSpec {
    icon: &'static str,
    label: &'static str,
    shortcut: &'static str,
    disabled: bool,
    action: MenuAction,
}

fn menu_item_row(
    p: &ThemePalette,
    id: &str,
    spec: &MenuItemSpec,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let disabled = spec.disabled;
    let icon_c = p.c(if disabled { &p.text_faint } else { &p.text_secondary });
    let label_c = p.c(if disabled { &p.text_muted } else { &p.text_primary });
    let shortcut_c = p.c(&p.text_muted);
    let hover_bg = p.c(&p.bg_hover);
    let action = spec.action.clone();

    let row_el = div()
        .id(SharedString::from(format!("sb-mi-{}", id)))
        .w_full()
        .h(px(MENU_ITEM_H))
        .px(px(10.))
        .overflow_hidden()
        .rounded(px(4.))
        .when(!disabled, |d| d.hover(move |s| s.bg(hover_bg)).cursor_pointer())
        .flex()        .items_center()
        .gap(px(9.))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |this, _ev, _w, cx| {
            if disabled {
                return;
            }
            this.sidebar_menu = None;
            match &action {
                MenuAction::NewSessionInProject(root_idx) => {
                    let root_idx = *root_idx;
                    if let Some(cwd) = this.sessions.get(root_idx).map(|s| project_key_of(&s.cwd)) {
                        expand_project_in(this, &cwd);
                    }
                    this.create_session_in_project(root_idx, cx);
                }
                MenuAction::RenameWorkspace(key, _cwd) => {
                    let cwd_for_label = this
                        .sessions
                        .iter()
                        .find(|s| project_key_of(&s.cwd) == *key)
                        .map(|s| s.cwd.clone())
                        .unwrap_or_else(|| key.clone());
                    let initial = read_view(|v| v.workspace_labels.get(key).cloned())
                        .unwrap_or_else(|| project_short_name(&cwd_for_label));
                    begin_rename("project", key.clone(), initial, cx);
                }
                MenuAction::CopyText(text) => {
                    if !text.is_empty() {
                        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text.clone()));
                    }
                }
                MenuAction::CollapseProject(key) => {
                    with_view(|v| {
                        v.collapsed.insert(key.clone());
                    });
                    this.collapsed_projects.insert(key.clone());
                    cx.notify();
                }
                MenuAction::NewSibling(idx) => {
                    // Spawn a peer session in the same workspace as this agent.
                    if let Some(cwd) = this.sessions.get(*idx).map(|s| s.cwd.clone()) {
                        let hidden = hidden_set(this);
                        let root_idx = project_root_agents(this, &cwd, &hidden)
                            .first()
                            .copied()
                            .unwrap_or(*idx);
                        let key = project_key_of(&cwd);
                        expand_project_in(this, &key);
                        this.create_session_in_project(root_idx, cx);
                    } else {
                        this.create_session_in_project(0, cx);
                    }
                }
                MenuAction::ForkAgent(idx) => {
                    let key = this
                        .sessions
                        .get(*idx)
                        .map(|s| project_key_of(&s.cwd))
                        .unwrap_or_default();
                    expand_project_in(this, &key);
                    this.fork_session(*idx, cx);
                }
                MenuAction::RenameAgent(idx) => {
                    let cur = this
                        .sessions
                        .get(*idx)
                        .map(|s| s.name.clone())
                        .unwrap_or_else(|| "session".into());
                    begin_rename("agent", idx.to_string(), cur, cx);
                }
                MenuAction::OpenBeside(idx) => {
                    this.open_agent_beside(*idx, cx);
                    cx.notify();
                }
                MenuAction::HideAgent(idx) => {
                    this.hide_agent_from_rail(*idx, cx);
                    if this.focus_agent_idx == *idx {
                        if let Some(next) =
                            (0..this.sessions.len()).find(|i| !this.hidden_rail_agents.contains(i))
                        {
                            this.focus_agent(next, cx);
                        }
                    }
                    cx.notify();
                }
            }
            cx.notify();
        }))
        .child(icon(spec.icon, 13., icon_c))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .whitespace_nowrap()
                .text_ellipsis()
                .overflow_hidden()
                .text_size(px(12.))
                .text_color(label_c)
                .child(spec.label),
        )
        .when(!spec.shortcut.is_empty(), |d| {
            d.child(
                div()
                    .flex_shrink_0()
                    .text_size(px(10.))
                    .text_color(shortcut_c)
                    .child(spec.shortcut),
            )
        })
            .tooltip(tip_fn(spec.label.to_string()))
        .into_any_element();
    row_el
}


fn render_context_menu(
    app: &PrimeAgentApp,
    p: &ThemePalette,
    key: &str,
    mouse_x: f32,
    mouse_y: f32,
    cx: &mut Context<PrimeAgentApp>,
) -> Option<AnyElement> {
    let mut items: Vec<(String, MenuItemSpec)> = Vec::new();
    let header_label: String;

    if let Some(idx_str) = key.strip_prefix("agent:") {
        let idx: usize = idx_str.parse().ok()?;
        if idx >= app.sessions.len() {
            return None;
        }
        let s = &app.sessions[idx];
        header_label = s.name.clone();
        let sid = app.session_id_for_agent(idx);

        items.push((
            "new-sib".into(),
            MenuItemSpec {
                icon: "sibling",
                label: "New sibling session",
                shortcut: "",
                disabled: false,
                action: MenuAction::NewSibling(idx),
            },
        ));
        items.push((
            "fork".into(),
            MenuItemSpec {
                icon: "git-fork",
                label: "Fork session",
                shortcut: "",
                disabled: false,
                action: MenuAction::ForkAgent(idx),
            },
        ));
        items.push((
            "rename".into(),
            MenuItemSpec {
                icon: "pencil",
                label: "Rename",
                shortcut: "",
                disabled: false,
                action: MenuAction::RenameAgent(idx),
            },
        ));
        items.push((
            "copy-id".into(),
            MenuItemSpec {
                icon: "copy",
                label: "Copy session ID",
                shortcut: "",
                disabled: sid.is_none(),
                action: MenuAction::CopyText(sid.unwrap_or_default()),
            },
        ));
        items.push((
            "copy-cwd".into(),
            MenuItemSpec {
                icon: "folder",
                label: "Copy working directory",
                shortcut: "",
                disabled: false,
                action: MenuAction::CopyText(s.cwd.clone()),
            },
        ));
        items.push((
            "open-beside".into(),
            MenuItemSpec {
                icon: "panel-right-open",
                label: "Open in new pane",
                shortcut: "",
                disabled: false,
                action: MenuAction::OpenBeside(idx),
            },
        ));
        items.push((
            "hide".into(),
            MenuItemSpec {
                icon: "eye-off",
                label: "Hide from list",
                shortcut: "",
                disabled: false,
                action: MenuAction::HideAgent(idx),
            },
        ));
    } else if let Some(proj_key) = key.strip_prefix("project:") {
        let labels = read_view(|v| v.workspace_labels.clone());
        let projects = collect_projects(app, &labels);
        let proj = projects.iter().find(|pr| pr.key == proj_key)?;
        header_label = proj.label.clone();
        items.push((
            "p-new".into(),
            MenuItemSpec {
                icon: "plus",
                label: "New session in this workspace",
                shortcut: "Ctrl+N",
                disabled: false,
                action: MenuAction::NewSessionInProject(proj.root_idx),
            },
        ));
        items.push((
            "p-rename".into(),
            MenuItemSpec {
                icon: "pencil",
                label: "Rename workspace label",
                shortcut: "",
                disabled: false,
                action: MenuAction::RenameWorkspace(proj.key.clone(), proj.cwd.clone()),
            },
        ));
        items.push((
            "p-copy".into(),
            MenuItemSpec {
                icon: "copy",
                label: "Copy path",
                shortcut: "",
                disabled: false,
                action: MenuAction::CopyText(proj.cwd.clone()),
            },
        ));
        items.push((
            "p-collapse".into(),
            MenuItemSpec {
                icon: "collapse-all",
                label: "Collapse all",
                shortcut: "",
                disabled: false,
                action: MenuAction::CollapseProject(proj.key.clone()),
            },
        ));
    } else {
        return None;
    }

    // Build the panel first so `anchored` can measure its true height and position.
    let mut panel = div()
        .id("sb-context-menu-panel")
        .w(px(MENU_WIDTH))
        .max_w(px(280.))
        .p(px(5.))
        .rounded(px(7.))
        .bg(p.c(&p.bg_elevated))
        .border_1()
        .border_color(p.c(&p.border_strong))
        .shadow_lg()
        .flex()
        .flex_col()
        .gap(px(1.))
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_mouse_down(MouseButton::Right, |_ev, _w, cx| {
            cx.stop_propagation();
        });

    if let Some(fh) = read_view(|v| v.menu_focus.clone()) {
        panel = panel.track_focus(&fh).capture_key_down(cx.listener(
            |this, ev: &KeyDownEvent, _w, cx| {
                if ev.keystroke.key.as_str() == "escape" {
                    this.sidebar_menu = None;
                    cx.stop_propagation();
                    cx.notify();
                }
            },
        ));
    }

    // Header title: single-line, ellipsis truncated, full name in tooltip.
    panel = panel.child(
        div()
            .w_full()
            .min_w_0()
            .h(px(26.))
            .px(px(10.))
            .flex()
            .items_center()
            .overflow_hidden()
            .border_b_1()
            .border_color(p.c(&p.border_subtle))
            .mb(px(3.))
            .text_size(px(10.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(p.c(&p.text_muted))
            .whitespace_nowrap()
            .text_ellipsis()
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .child(SharedString::from(header_label.clone())),
            )
    );

    for (i, (item_id, spec)) in items.iter().enumerate() {
        panel = panel.child(menu_item_row(p, &format!("{}-{}", item_id, i), spec, cx));
        if item_id == "copy-cwd" || item_id == "open-beside" {
            panel = panel.child(
                div()
                    .w_full()
                    .h(px(1.))
                    .my(px(2.))
                    .bg(p.c(&p.border_subtle)),
            );
        }
    }

    // Window size: use viewport size directly; fall back to last_vp_* then safe defaults.
    let est_h = estimate_menu_height(items.len(), menu_divider_count(key));
    let (win_w, win_h) = MENU_WINDOW_GEOM.with(|g| g.get());
    let (win_w, win_h) = if win_w > 0.0 && win_h > 0.0 {
        (win_w, win_h)
    } else {
        (app.last_vp_w.max(1200.0), app.last_vp_h.max(720.0))
    };

    let (clamped_x, clamped_y) = solve_menu_position(mouse_x, mouse_y, MENU_WIDTH, est_h, win_w, win_h);
    MENU_LAST_POS.with(|pos| pos.set((clamped_x, clamped_y)));

    // Render in a zero-size flow root inside `deferred` (escapes parent width and
    // `.overflow_hidden()`, and never steals flex space from the list). Children use
    // window-mode `anchored()` which positions by exact window coordinates via
    // `window.with_element_offset`.
    let backdrop_anchored = anchored()
        .position_mode(AnchoredPositionMode::Window)
        .anchor(Anchor::TopLeft)
        .position(point(px(0.), px(0.)))
        .child(
            div()
                .id("sb-context-backdrop")
                .w(px(win_w))
                .h(px(win_h))
                .on_mouse_down(
                    MouseButton::Left,
                    cx.listener(|this, _ev, _w, cx| {
                        this.sidebar_menu = None;
                        cx.notify();
                        cx.stop_propagation();
                    }),
                )
                .on_mouse_down(
                    MouseButton::Right,
                    cx.listener(|this, _ev, _w, cx| {
                        this.sidebar_menu = None;
                        cx.notify();
                        cx.stop_propagation();
                    }),
                )
                .on_scroll(|_ev, _w, cx| {
                    cx.stop_propagation();
                }),
        );

    let panel_anchored = anchored()
        .position_mode(AnchoredPositionMode::Window)
        .anchor(Anchor::TopLeft)
        .position(point(px(clamped_x), px(clamped_y)))
        .snap_to_window_with_margin(px(MENU_MARGIN))
        .child(panel);

    let overlay_root = div()
        .w(px(0.))
        .h(px(0.))
        .child(backdrop_anchored)
        .child(panel_anchored);

    Some(deferred(overlay_root).with_priority(MENU_PRIORITY).into_any_element())
}

thread_local! {
    static MENU_LAST_POS: Cell<(f32, f32)> = const { Cell::new((0.0, 0.0)) };
    static MENU_WINDOW_GEOM: Cell<(f32, f32)> = const { Cell::new((1200.0, 720.0)) };
}


// ---------------------------------------------------------------------------
// Public entry point
// ---------------------------------------------------------------------------

/// Render the workspace-grouped sidebar with virtualized topology and context menus.
pub fn render_sidebar(
    app: &PrimeAgentApp,
    state: &SidebarState,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let p = app.theme().clone();

    with_view(|v| {
        if v.menu_focus.is_none() {
            v.menu_focus = Some(cx.focus_handle());
        }
        if !v.collapsed_synced {
            for k in &state.collapsed_projects {
                v.collapsed.insert(k.clone());
            }
            for k in &app.collapsed_projects {
                v.collapsed.insert(k.clone());
            }
            v.collapsed_synced = true;
        }
    });

    let labels = read_view(|v| v.workspace_labels.clone());
    let filter_input = ensure_filter_input(cx);
    let filter_open = read_view(|v| v.filter_open);
    let query = read_view(|v| v.search_query.clone());
    let status_label = read_view(|v| v.status_filter_label.clone());
    let v_collapsed = read_view(|v| v.collapsed.clone());

    let flat_rows = build_flat_rows(app, &labels, &query, &status_label, &v_collapsed);
    let item_count = flat_rows.len();
    MENU_KEY_SNAPSHOT.with(|m| m.borrow_mut().clone_from(&app.sidebar_menu.as_ref().map(|(k, _, _)| k.clone())));

    let entity = cx.entity();
    // Shared render context snapshot for uniform_list's `Fn(Range, &mut Window, &mut App)`.
    // Store a lightweight view-model snapshot of sessions to avoid cloning blocks/vars.
    let session_meta: Arc<Vec<SessionMeta>> = Arc::new(
        app.sessions
            .iter()
            .map(|s| SessionMeta {
                name: s.name.clone(),
                role: s.role.clone(),
                model: s.model.clone(),
                status: s.status.clone(),
                ctx_percent: s.ctx_percent,
                cwd: s.cwd.clone(),
            })
            .collect(),
    );
    let palette_arc = Arc::new(p.clone());
    let focus_idx = app.focus_agent_idx;
    let app_entity_for_rows = entity.clone();
    let rows_snapshot = Arc::new(flat_rows.clone());
    with_view(|v| {
        v.flat_rows = flat_rows.clone();
    });
    #[cfg(test)]
    {
        LAST_FLAT_ROW_COUNT.with(|c| c.set(item_count));
        LAST_VIRTUAL_RENDERED_COUNT.with(|c| c.set(0));
    }

    // Uniform-height virtual list: uniform_list only calls our closure for the visible range.
    let scroll_handle = read_view(|v| v.list_scroll.clone());
    let list_widget = uniform_list(
        "pa-sidebar-uniform-list",
        item_count,
        move |range: Range<usize>, _window: &mut Window, _app_cx: &mut gpui_kit::App| -> Vec<AnyElement> {
            let mut out = Vec::with_capacity(range.len());
            #[cfg(test)]
            LAST_VIRTUAL_RENDERED_COUNT.with(|c| c.set(c.get() + range.len().min(rows_snapshot.len().saturating_sub(range.start))));
            let rows = &rows_snapshot;
            let meta = &session_meta;
            let pal = &palette_arc;
            for ix in range {
                let Some(row) = rows.get(ix) else {
                    continue;
                };
                out.push(render_virtual_row(
                    &app_entity_for_rows,
                    pal,
                    meta,
                    focus_idx,
                    row,
                ));
            }
            out
        },
    )
    .track_scroll(&scroll_handle)
    .with_sizing_behavior(ListSizingBehavior::Auto)
    .overflow_x_hidden()
    .w_full()
    .flex_1()
    .min_h_0()
    .px(px(6.))
    .pt(px(4.))
    .pb(px(8.));

    // Active status filter banner (shown when a >30-children quick filter is active).
    let list_column = div()
        .relative()
        .flex_1()
        .w_full()
        .min_h_0()
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(list_widget)
        .child(Scrollbar::vertical(&scroll_handle).mode(ScrollbarMode::Always));

    let mut list_column = list_column;
    let hidden_count = app.hidden_rail_agents.len();
    if hidden_count > 0 {
        let border_c = p.c(&p.border_subtle);
        let hover_c = p.c(&p.bg_hover);
        let muted_c = p.c(&p.text_muted);
        let accent_c = p.c(&p.accent);
        list_column = list_column.child(
            div()
                .id("sb-show-hidden-btn")
                .w_full()
                .h(px(26.))
                .flex_shrink_0()
                .px(px(10.))
                .border_t_1()
                .border_color(border_c)
                .flex()
                .items_center()
                .justify_between()
                .cursor_pointer()
                .hover(move |s| s.bg(hover_c))
                .tooltip(tip_fn("Restore hidden sessions to the list".to_string()))
                .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(|this, _ev, _w, cx| {
                    this.hidden_rail_agents.clear();
                    cx.notify();
                }))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(6.))
                        .child(icon("eye", 12., accent_c))
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(muted_c)
                                .child(format!("Show hidden ({})", hidden_count)),
                        ),
                ),
        );
    }
    if let Some(tag) = &status_label {

        list_column = list_column.child(
            div()
                .id("sb-status-filter-banner")
                .absolute()
                .bottom(px(6.))
                .left(px(8.))
                .right(px(16.))
                .h(px(24.))
                .px(px(8.))
                .rounded(px(4.))
                .bg(p.c(&p.bg_elevated))
                .border_1()
                .border_color(p.c(&p.border_strong))
                .flex()
                .items_center()
                .justify_between()
                .text_size(px(10.))
                .text_color(p.c(&p.accent))
                .cursor_pointer()
                .child(SharedString::from(format!("Status filter: {}", tag)))
                .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
                    cx.stop_propagation();
                })
                .on_click(weak_listener(&entity, move |_, _ev, _w, cx| {
                    with_view(|v| v.status_filter_label = None);
                    cx.notify();
                })),
        );

    }

    let mut root = div()
        .id("pa-sidebar")
        .relative()
        .w(px(240.))
        .h_full()
        .min_h_0()
        .flex_shrink_0()
        .overflow_hidden()
        .bg(p.c(&p.bg_sidebar))
        .border_r_1()
        .border_color(p.c(&p.border_subtle))
        .font_family(FONT_MONO)
        .text_color(p.c(&p.text_primary))
        .flex()
        .flex_col()
        .capture_key_down(cx.listener(|this, ev: &KeyDownEvent, _w, cx| {
            let ks = &ev.keystroke;
            if ks.modifiers.control && ks.key.as_str() == "n" {
                let labels = read_view(|v| v.workspace_labels.clone());
                let root_idx = focused_project_root(this, &labels);
                if let Some(cwd) = this.sessions.get(root_idx).map(|s| project_key_of(&s.cwd)) {
                    expand_project_in(this, &cwd);
                }
                this.sidebar_menu = None;
                this.create_session_in_project(root_idx, cx);
                cx.stop_propagation();
                return;
            }
            if ev.keystroke.key.as_str() == "escape" {
                if this.sidebar_menu.is_some() {
                    this.sidebar_menu = None;
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if read_view(|v| v.rename_target.is_some()) {
                    cancel_rename(cx);
                    cx.stop_propagation();
                    return;
                }
                if read_view(|v| v.status_filter_label.is_some()) {
                    with_view(|v| v.status_filter_label = None);
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if !read_view(|v| v.search_query.is_empty()) {
                    let inp = read_view(|v| v.filter_input.clone());
                    with_view(|v| v.search_query.clear());
                    if let Some(ent) = inp {
                        for h in cx.windows() {
                            let e2 = ent.clone();
                            let _ = h.update(cx, |_v, window, cx_app| {
                                e2.update(cx_app, |s, cx| s.set_value("", window, cx));
                            });
                            break;
                        }
                    }
                    cx.notify();
                    cx.stop_propagation();
                }
            }
        }))
        .child(render_header(app, &p, filter_input, filter_open, cx))
        .child(list_column);

    // Context menu: rendered in a deferred window-coordinate overlay so it is NOT
    // clipped by the sidebar's 240px width or `.overflow_hidden()`.
    if let Some((key, mx, my)) = &app.sidebar_menu {
        // Viewport size for window-level backdrop & clamping bounds.
        for h in cx.windows() {
            let _ = h.update(cx, |_v, window, _cx| {
                let vp = window.viewport_size();
                MENU_WINDOW_GEOM.with(|g| g.set((f32::from(vp.width), f32::from(vp.height))));
            });
            break;
        }
        let geom = MENU_WINDOW_GEOM.with(|g| g.get());
        if geom.0 < 1.0 {
            MENU_WINDOW_GEOM.with(|g| g.set((app.last_vp_w.max(1200.0), app.last_vp_h.max(720.0))));
        }
        if let Some(menu_el) = render_context_menu(app, &p, key, *mx, *my, cx) {
            root = root.child(menu_el);
        }
    }

    root.into_any_element()
}

/// Lightweight session view data for uniform_list row construction (avoids
/// cloning heavy `blocks` / `vars` payloads every render).
#[derive(Clone)]
struct SessionMeta {
    name: String,
    role: AgentRole,
    model: String,
    status: AgentStatus,
    ctx_percent: Option<u32>,
    cwd: String,
}

fn render_virtual_row(
    entity: &Entity<PrimeAgentApp>,
    p: &ThemePalette,
    meta: &[SessionMeta],
    focus_idx: usize,
    row: &FlatRow,
) -> AnyElement {
    match row {
        FlatRow::ProjectHeader {
            key,
            label,
            collapsed,
            count_visible,
            count_total,
        } => render_project_row(entity, p, key.clone(), label.clone(), *collapsed, *count_visible, *count_total),
        FlatRow::AgentRow {
            session_idx,
            depth,
            is_last_sibling,
            ancestor_last_flags,
            show_elbow,
            sibling_peer_count,
        } => render_meta_agent_row(
            entity,
            p,
            meta,
            focus_idx,
            *session_idx,
            *depth,
            *is_last_sibling,
            ancestor_last_flags.clone(),
            *show_elbow,
            *sibling_peer_count,
        ),
        FlatRow::FilterStrip { scope_key, label } => {
            render_filter_strip_row(p, scope_key.clone(), label.clone())
        }
        FlatRow::EmptyRow { message } => div()
            .w_full()
            .h(px(ROW_H))
            .px(px(12.))
            .flex()
            .items_center()
            .overflow_hidden()
            .child(
                div()
                    .min_w_0()
                    .truncate()
                    .text_size(px(11.))
                    .text_color(p.c(&p.text_muted))
                    .child(SharedString::from(message.clone())),
            )
            .into_any_element(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui_kit::TestAppContext;

    fn setup_app(cx: &mut TestAppContext) {
        cx.update(|cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
        });
    }

    #[gpui_kit::test]
    fn sidebar_scale_and_menu_runtime(cx: &mut TestAppContext) {
        setup_app(cx);
        let (app_entity, win_cx) = cx.add_window_view(|window, cx| {
            crate::state::PrimeAgentApp::new(window, cx)
        });

        // 10,000 simulated session rows across 6 projects for pure UI layout virtualization test.
        app_entity.update(win_cx, |a, _cx| {
            let template = crate::mock::AgentSessionMock {
                name: "seed".into(),
                role: crate::mock::AgentRole::Root,
                parent_idx: None,
                model: "test-model".into(),
                status: crate::mock::AgentStatus::Idle,
                ctx_percent: None,
                ctx_label: "--%".into(),
                summary: String::new(),
                cwd: "/work/project-0".into(),
                blocks: Vec::new(),
                vars: Vec::new(),
            };
            let mut list = Vec::with_capacity(10_000);
            for p in 0..6 {
                let cwd = format!("/work/project-{}", p);
                let root_idx = list.len();
                let mut s = template.clone();
                s.name = format!("root-{}", p);
                s.cwd = cwd.clone();
                s.parent_idx = None;
                list.push(s);
                for k in 0..1000 {
                    let mut child = template.clone();
                    child.name = format!("child-{}-{}-{}", p, k, "verylongunbrokenstring_".repeat(8));
                    child.cwd = cwd.clone();
                    child.parent_idx = if k < 100 || p != 0 {
                        Some(root_idx)
                    } else {
                        Some(list.len() - 1)
                    };
                    list.push(child);
                }
            }
            while list.len() < 10_000 {
                let mut extra = template.clone();
                let i = list.len();
                extra.name = format!("extra-{}", i);
                extra.cwd = "/work/project-0".into();
                extra.parent_idx = Some(0);
                list.push(extra);
            }
            a.sessions = list;
        });

        // Verify pure flat row build directly.
        let rows = win_cx.update(|_, cx| {
            let app = app_entity.read(cx);
            build_flat_rows(app, &HashMap::new(), "", &None, &HashSet::new())
        });
        assert!(rows.len() >= 10_000, "expected >=10k rows, got {}", rows.len());
        let max_d = rows
            .iter()
            .filter_map(|r| match r {
                FlatRow::AgentRow { depth, .. } => Some(*depth),
                _ => None,
            })
            .max()
            .unwrap_or(0);
        assert_eq!(max_d, MAX_INDENT_DEPTH, "indent depth must be capped");

        // Render through full PrimeAgentApp Render pass (sidebar_open = true) at extreme corners.
        app_entity.update(win_cx, |a, cx| {
            a.sidebar_open = true;
            cx.notify();
        });
        // First render with no menu to measure virtualization row count.
        win_cx.update(|w, cx| crate::test_redraw(w, cx));
        win_cx.run_until_parked();
        win_cx.update(|w, cx| crate::test_redraw(w, cx));
        let (flat_total, drawn_rows) = win_cx.update(|_, _| {
            (
                LAST_FLAT_ROW_COUNT.with(|c| c.get()),
                LAST_VIRTUAL_RENDERED_COUNT.with(|c| c.get()),
            )
        });
        eprintln!("flat_total={} drawn_rows_in_last_frame={}", flat_total, drawn_rows);
        assert!(flat_total >= 10_000);
        assert!(drawn_rows > 0 && drawn_rows <= 60, "virtualization drew {} rows (expected <= 60)", drawn_rows);

        for (mx, my) in [(1355.0, 835.0), (2.0, 835.0), (2.0, 40.0), (1190.0, 400.0)] {
            app_entity.update(win_cx, |a, cx| {
                a.sidebar_menu = Some(("agent:9999".to_string(), mx, my));
                cx.notify();
            });
            for _ in 0..3 {
                win_cx.update(|w, cx| crate::test_redraw(w, cx));
                win_cx.run_until_parked();
            }
        }
        app_entity.update(win_cx, |a, cx| {
            a.sidebar_menu = None;
            cx.notify();
        });
        win_cx.update(|w, cx| crate::test_redraw(w, cx));
        win_cx.run_until_parked();
    }
}
