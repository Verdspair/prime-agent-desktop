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
const SUBAGENT_DEFAULT_COLLAPSE_THRESHOLD: usize = 5;
const METRIC_MENU_WIDTH: f32 = 210.0;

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
    /// Explicit subagent expand/collapse choices keyed by stable sessionFile or name+cwd key.
    subagent_overrides: HashMap<String, bool>,
    /// Metric switcher popover open flag and anchor position.
    metric_menu_open: bool,
    metric_menu_pos: (f32, f32),
}

#[derive(Clone, Debug, PartialEq)]
struct SavedSessionItem {
    path: String,
    id: String,
    name: String,
    cwd: String,
    summary: String,
    model: String,
    parent_session_path: String,
    parent_session_id: String,
    created_ms: Option<i64>,
    modified_ms: Option<i64>,
    cost: Option<f64>,
    input_tokens: Option<u64>,
    context_percent: Option<u32>,
    message_count: Option<u64>,
    daemon_label: Option<String>,
    daemon_socket: Option<String>,
    has_explicit_name: bool,
    has_all_messages_text: bool,
    has_scheduled_jobs: bool,
    is_subagent: bool,
}

/// True when `text` is blank or the internal `"(no messages)"` sentinel emitted for
/// zero-message sessions by `SessionManager.listAll()`.
fn is_placeholder_session_text(text: &str) -> bool {
    let trimmed = text.trim();
    trimmed.is_empty() || trimmed.eq_ignore_ascii_case("(no messages)")
}

/// Collapse whitespace and strip empty/`"(no messages)"` sentinel text for tooltips and search.
fn sanitize_preview_subtitle(text: &str) -> String {
    if is_placeholder_session_text(text) {
        return String::new();
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Display title for a live sidebar session row and its hover tooltip.
fn display_live_session_title(name: &str, summary: &str) -> String {
    let trimmed = name.trim();
    if !is_placeholder_session_text(trimmed) {
        return trimmed.to_string();
    }
    let clean_summary = sanitize_preview_subtitle(summary);
    if !clean_summary.is_empty() {
        return clean_summary.chars().take(72).collect();
    }
    "New session".to_string()
}

/// Display title for an inactive saved sidebar session row and its hover tooltip.
fn display_saved_session_title(name: &str, summary: &str) -> String {
    let trimmed = name.trim();
    if !is_placeholder_session_text(trimmed) {
        return trimmed.to_string();
    }
    let clean_summary = sanitize_preview_subtitle(summary);
    if !clean_summary.is_empty() {
        return clean_summary.chars().take(72).collect();
    }
    "Empty session".to_string()
}

/// Whether an inactive saved session itself carries user content, explicit naming,
/// usage, scheduled jobs, or subagent status (parity with TUI `filterEmptyAgentsViewSessions`).
fn should_retain_saved_session_self(it: &SavedSessionItem) -> bool {
    if it.message_count.map(|n| n > 0).unwrap_or(false) {
        return true;
    }
    if it.has_explicit_name {
        return true;
    }
    if !sanitize_preview_subtitle(&it.summary).is_empty() || it.has_all_messages_text {
        return true;
    }
    if it.message_count.is_none()
        && !is_placeholder_session_text(&it.name)
        && !it.name.trim().eq_ignore_ascii_case("Empty session")
        && !it.name.trim().eq_ignore_ascii_case("Empty draft")
    {
        return true;
    }
    if it.cost.map(|c| c.is_finite() && c > 0.0).unwrap_or(false) {
        return true;
    }
    if it.input_tokens.map(|t| t > 0).unwrap_or(false) {
        return true;
    }
    if it.has_scheduled_jobs {
        return true;
    }
    if it.is_subagent
        || !it.parent_session_path.trim().is_empty()
        || !it.parent_session_id.trim().is_empty()
    {
        return true;
    }
    false
}

/// Pure merge of full saved history with active session identity.
/// - `active_paths_norm` and `active_ids` identify sessions already in `app.sessions`;
///   active rows always come from live `app.sessions`, never duplicated as saved rows.
/// - Abandoned empty saved sessions are filtered out while preserving ancestors of
///   retained saved sessions and live active sessions.
/// - `inactive` contains retained saved sessions not active, deduplicated by normalized path.
#[cfg(test)]
fn merge_inactive_saved_sessions(
    saved: &[SavedSessionItem],
    active_paths_norm: &HashSet<String>,
    active_ids: &HashSet<String>,
) -> Vec<SavedSessionItem> {
    merge_inactive_saved_sessions_with_preserved_parents(saved, active_paths_norm, active_ids, &[])
}

fn merge_inactive_saved_sessions_with_preserved_parents(
    saved: &[SavedSessionItem],
    active_paths_norm: &HashSet<String>,
    active_ids: &HashSet<String>,
    active_parent_refs: &[(String, String)],
) -> Vec<SavedSessionItem> {
    let mut candidates: Vec<SavedSessionItem> = Vec::new();
    let mut seen_paths: HashSet<String> = HashSet::new();
    let mut seen_ids: HashSet<String> = HashSet::new();
    let mut all_active_parent_refs: Vec<(String, String)> = active_parent_refs.to_vec();

    for it in saved {
        if it.path.trim().is_empty() {
            continue;
        }
        let np = norm_path_key(&it.path);
        let cp = canonical_path_key(&it.path);
        if HIDDEN_SAVED_PATHS.with(|h| {
            let set = h.borrow();
            set.contains(&np) || (!cp.is_empty() && set.contains(&cp))
        }) {
            continue;
        }
        let is_active = active_paths_norm.contains(&np)
            || (!cp.is_empty() && active_paths_norm.contains(&cp))
            || (!it.id.is_empty() && active_ids.contains(&it.id));
        if is_active {
            let ppath = it.parent_session_path.trim();
            let pid = it.parent_session_id.trim();
            if !ppath.is_empty() || !pid.is_empty() {
                all_active_parent_refs.push((ppath.to_string(), pid.to_string()));
            }
            continue;
        }
        if seen_paths.contains(&np) || (!cp.is_empty() && seen_paths.contains(&cp)) {
            continue;
        }
        if !it.id.is_empty() && seen_ids.contains(&it.id) {
            continue;
        }
        seen_paths.insert(np);
        if !cp.is_empty() {
            seen_paths.insert(cp);
        }
        if !it.id.is_empty() {
            seen_ids.insert(it.id.clone());
        }
        candidates.push(it.clone());
    }

    if candidates.is_empty() {
        return candidates;
    }

    let (by_path, by_id, by_unique_uuid) = build_saved_lookup_maps(&candidates);
    let saved_parent = build_saved_parent_links_with_maps(&candidates, &by_path, &by_id, &by_unique_uuid);
    let mut retained = vec![false; candidates.len()];

    let mark_with_ancestors = |start: usize, retained: &mut [bool]| {
        let mut cur = Some(start);
        while let Some(idx) = cur {
            if retained[idx] {
                break;
            }
            retained[idx] = true;
            cur = saved_parent[idx];
        }
    };

    for (i, it) in candidates.iter().enumerate() {
        if should_retain_saved_session_self(it) {
            mark_with_ancestors(i, &mut retained);
        }
    }
    for (ppath, pid) in &all_active_parent_refs {
        if let Some(pi) = resolve_parent_index(
            ppath.trim(),
            pid.trim(),
            &by_path,
            &by_id,
            &by_unique_uuid,
        ) {
            mark_with_ancestors(pi, &mut retained);
        }
    }

    let mut out: Vec<SavedSessionItem> = candidates
        .into_iter()
        .enumerate()
        .filter_map(|(i, it)| retained[i].then_some(it))
        .collect();
    // Most recently modified first so active-looking history floats up.
    out.sort_by(|a, b| b.modified_ms.unwrap_or(0).cmp(&a.modified_ms.unwrap_or(0)));
    out
}

fn is_windows_drive_path(path: &str) -> bool {
    let b = path.as_bytes();
    b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b.len() == 2 || b[2] == b'/')
}

fn norm_path_key(path: &str) -> String {
    let trimmed = path.trim().replace('\\', "/");
    let stripped = trimmed.strip_prefix("//?/").unwrap_or(&trimmed);
    let clean = stripped.trim_end_matches('/');
    if cfg!(windows) || is_windows_drive_path(clean) {
        clean.to_lowercase()
    } else {
        clean.to_string()
    }
}

fn resolve_canonical_path_uncached(raw: &str, lex: &str) -> String {
    let p = std::path::Path::new(raw);
    if !p.is_absolute() {
        return lex.to_string();
    }
    if let Ok(canon) = std::fs::canonicalize(p) {
        return norm_path_key(&canon.to_string_lossy());
    }
    // File may not exist yet (or may have been deleted); canonicalize the deepest existing ancestor.
    let mut cur = p;
    let mut missing_suffix: Vec<std::ffi::OsString> = Vec::new();
    for _ in 0..64 {
        let Some(name) = cur.file_name() else {
            break;
        };
        let Some(parent) = cur.parent() else {
            break;
        };
        if parent == cur || parent.as_os_str().is_empty() {
            break;
        }
        missing_suffix.push(name.to_os_string());
        cur = parent;
        if let Ok(mut canon) = std::fs::canonicalize(cur) {
            for seg in missing_suffix.into_iter().rev() {
                canon.push(seg);
            }
            return norm_path_key(&canon.to_string_lossy());
        }
    }
    lex.to_string()
}

/// Symlink-safe canonicalized path key with a bounded thread-local cache.
/// Resolves symlinks (e.g. `~/.prime` -> `~/.local/share/prime-agent/data/prime`) when the file
/// or an existing ancestor exists on disk, falling back to `norm_path_key`.
fn canonical_path_key(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let lex = norm_path_key(trimmed);
    if lex.is_empty() {
        return lex;
    }
    if !cfg!(windows) && is_windows_drive_path(&lex) {
        return lex;
    }
    CANONICAL_PATH_CACHE.with(|cache| {
        if let Some(hit) = cache.borrow().get(&lex) {
            return hit.clone();
        }
        let resolved = resolve_canonical_path_uncached(trimmed, &lex);
        let mut map = cache.borrow_mut();
        if map.len() >= 16_384 {
            map.clear();
        }
        map.insert(lex, resolved.clone());
        resolved
    })
}

fn path_keys_match(a: &str, b: &str) -> bool {
    let na = norm_path_key(a);
    let nb = norm_path_key(b);
    if na.is_empty() || nb.is_empty() {
        return false;
    }
    if na == nb {
        return true;
    }
    canonical_path_key(a) == canonical_path_key(b)
}

fn is_uuid_hex(s: &str) -> bool {
    let b = s.as_bytes();
    if b.len() != 36 {
        return false;
    }
    for (idx, &ch) in b.iter().enumerate() {
        let is_dash = matches!(idx, 8 | 13 | 18 | 23);
        if is_dash {
            if ch != b'-' {
                return false;
            }
        } else if !ch.is_ascii_hexdigit() {
            return false;
        }
    }
    true
}

/// Extract a trailing `<uuid>` from a session path ending in `<uuid>.jsonl` (or `<prefix>_<uuid>.jsonl`).
fn extract_uuid_from_session_path(path: &str) -> Option<String> {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return None;
    }
    let fname = trimmed.rsplit(['/', '\\']).next()?;
    if fname.len() <= 6 || !fname[fname.len() - 6..].eq_ignore_ascii_case(".jsonl") {
        return None;
    }
    let stem = &fname[..fname.len() - 6];
    if stem.len() == 36 && is_uuid_hex(stem) {
        return Some(stem.to_ascii_lowercase());
    }
    if stem.len() > 36 {
        let sep = stem.as_bytes()[stem.len() - 37];
        let tail = &stem[stem.len() - 36..];
        if (sep == b'_' || sep == b'-') && is_uuid_hex(tail) {
            return Some(tail.to_ascii_lowercase());
        }
    }
    None
}

/// Record a UUID -> session index candidate, marking collisions as `None` (ambiguous).
fn record_unique_uuid(map: &mut HashMap<String, Option<usize>>, uuid_raw: &str, idx: usize) {
    if !is_uuid_hex(uuid_raw) {
        return;
    }
    let key = uuid_raw.to_ascii_lowercase();
    match map.entry(key) {
        std::collections::hash_map::Entry::Vacant(e) => {
            e.insert(Some(idx));
        }
        std::collections::hash_map::Entry::Occupied(mut e) => {
            if *e.get() != Some(idx) {
                e.insert(None);
            }
        }
    }
}

/// Resolve a parent session index from `(parent_session_path, parent_session_id)` against
/// pre-indexed path, ID, and unique-UUID lookup tables:
/// 1. Canonicalized path -> lexical path
/// 2. Explicit `parent_session_id` (exact, lowercase UUID, or unique UUID fallback)
/// 3. Unique trailing `<uuid>.jsonl` filename ID when `parent_session_id` is empty (older daemons)
fn resolve_parent_index(
    ppath: &str,
    pid: &str,
    by_path: &HashMap<String, usize>,
    by_id: &HashMap<String, usize>,
    by_unique_uuid: &HashMap<String, Option<usize>>,
) -> Option<usize> {
    if !ppath.is_empty() {
        let cp = canonical_path_key(ppath);
        if let Some(pi) = by_path
            .get(&cp)
            .copied()
            .or_else(|| by_path.get(&norm_path_key(ppath)).copied())
        {
            return Some(pi);
        }
    }
    if !pid.is_empty() {
        if let Some(pi) = by_id.get(pid).copied() {
            return Some(pi);
        }
        if is_uuid_hex(pid) {
            let lower = pid.to_ascii_lowercase();
            if let Some(pi) = by_id
                .get(&lower)
                .copied()
                .or_else(|| by_unique_uuid.get(&lower).copied().flatten())
            {
                return Some(pi);
            }
        }
    } else if !ppath.is_empty() {
        if let Some(pi) = extract_uuid_from_session_path(ppath)
            .and_then(|u| by_unique_uuid.get(&u).copied().flatten())
        {
            return Some(pi);
        }
    }
    None
}

fn build_saved_lookup_maps(
    items: &[SavedSessionItem],
) -> (
    HashMap<String, usize>,
    HashMap<String, usize>,
    HashMap<String, Option<usize>>,
) {
    let n = items.len();
    let mut by_path: HashMap<String, usize> = HashMap::with_capacity(n * 2);
    let mut by_id: HashMap<String, usize> = HashMap::with_capacity(n);
    let mut by_unique_uuid: HashMap<String, Option<usize>> = HashMap::with_capacity(n);
    for (i, it) in items.iter().enumerate() {
        if !it.path.trim().is_empty() {
            let np = norm_path_key(&it.path);
            let cp = canonical_path_key(&it.path);
            by_path.insert(np, i);
            if !cp.is_empty() {
                by_path.insert(cp, i);
            }
            if let Some(u) = extract_uuid_from_session_path(&it.path) {
                record_unique_uuid(&mut by_unique_uuid, &u, i);
            }
        }
        let id = it.id.trim();
        if !id.is_empty() {
            by_id.insert(id.to_string(), i);
            if is_uuid_hex(id) {
                by_id.insert(id.to_ascii_lowercase(), i);
                record_unique_uuid(&mut by_unique_uuid, id, i);
            }
        }
    }
    (by_path, by_id, by_unique_uuid)
}

fn build_saved_parent_links_with_maps(
    items: &[SavedSessionItem],
    by_path: &HashMap<String, usize>,
    by_id: &HashMap<String, usize>,
    by_unique_uuid: &HashMap<String, Option<usize>>,
) -> Vec<Option<usize>> {
    let n = items.len();
    let mut parents = vec![None; n];
    for i in 0..n {
        let ppath = items[i].parent_session_path.trim();
        let pid = items[i].parent_session_id.trim();
        if let Some(pi) = resolve_parent_index(ppath, pid, by_path, by_id, by_unique_uuid) {
            if pi != i {
                parents[i] = Some(pi);
            }
        }
    }
    parents
}

/// Resolve each inactive saved session's direct parent index within `items` (if any),
/// matching by canonicalized path first, then lexical path, then explicit `parent_session_id`,
/// and finally by unique `<uuid>.jsonl` filename ID when `parent_session_id` is empty.
fn build_saved_parent_links(items: &[SavedSessionItem]) -> Vec<Option<usize>> {
    let (by_path, by_id, by_unique_uuid) = build_saved_lookup_maps(items);
    build_saved_parent_links_with_maps(items, &by_path, &by_id, &by_unique_uuid)
}

/// Build parent->children index for inactive saved sessions (by canonical path, session id, or unique filename UUID).
#[cfg(test)]
fn build_saved_children_map(items: &[SavedSessionItem]) -> Vec<Vec<usize>> {
    let parents = build_saved_parent_links(items);
    let mut map = vec![Vec::new(); items.len()];
    for (i, parent) in parents.into_iter().enumerate() {
        if let Some(pi) = parent {
            map[pi].push(i);
        }
    }
    map
}

/// Extend ancestor continuation flags for child rows, capped at `MAX_INDENT_DEPTH`.
fn extend_ancestor_flags(anc: &[bool], depth: usize, is_last: bool) -> Vec<bool> {
    let mut child_anc = anc.to_vec();
    if depth >= 1 {
        child_anc.push(!is_last);
    }
    if child_anc.len() > MAX_INDENT_DEPTH {
        let excess = child_anc.len() - MAX_INDENT_DEPTH;
        child_anc.drain(..excess);
    }
    child_anc
}

/// Stable key for subagent expand/collapse persistence across poll refreshes.
fn stable_subagent_key(session_file: &str, name: &str, cwd: &str, idx: usize, sessions_len: usize) -> String {
    if !session_file.is_empty() {
        return format!("sf:{}", norm_path_key(session_file));
    }
    if !name.trim().is_empty() || !cwd.trim().is_empty() {
        return format!("nc:{}:{}", norm_path_key(cwd), name.trim());
    }
    format!("idx:{}:{}", sessions_len, idx)
}

/// Pure subagent collapse rule: >5 subagents default collapsed, <=5 default expanded;
/// explicit user toggle overrides default; searching forces expansion.
fn is_subagent_group_expanded(explicit: Option<bool>, child_count: usize, force_expand: bool) -> bool {
    if force_expand {
        return true;
    }
    match explicit {
        Some(v) => v,
        None => child_count <= SUBAGENT_DEFAULT_COLLAPSE_THRESHOLD,
    }
}



struct SavedSessionsCache {
    items: Vec<SavedSessionItem>,
    last_fetch: Option<std::time::Instant>,
    fetching: bool,
    last_error: Option<String>,
}

thread_local! {
    static RENAME_CANCELLED: Cell<bool> = const { Cell::new(false) };
    static SAVED_SESSIONS_CACHE: RefCell<SavedSessionsCache> = RefCell::new(SavedSessionsCache {
        items: Vec::new(),
        last_fetch: None,
        fetching: false,
        last_error: None,
    });
    static SAVED_CACHE_DIRTY: Cell<bool> = const { Cell::new(false) };
    static HIDDEN_SAVED_PATHS: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
    static SAVED_POLL_STARTED: Cell<bool> = const { Cell::new(false) };
    static SAVED_POLL_GEN: Cell<u64> = const { Cell::new(0) };
    static CANONICAL_PATH_CACHE: RefCell<HashMap<String, String>> = RefCell::new(HashMap::new());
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
        subagent_overrides: HashMap::new(),
        metric_menu_open: false,
        metric_menu_pos: (8.0, 44.0),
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

fn workspace_key_of(cwd: &str) -> String {
    let clean = cwd.trim();
    if clean.is_empty() {
        "(default workspace)".to_string()
    } else {
        project_key_of(clean)
    }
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

/// Direct visible active parent for `idx` (independent of `cwd`, so cross-workspace
/// subagents always remain nested under their visible parent).
fn valid_active_parent(app: &PrimeAgentApp, idx: usize, hidden: &HashSet<usize>) -> Option<usize> {
    let n = app.sessions.len();
    if idx >= n || hidden.contains(&idx) {
        return None;
    }
    let pi = app.sessions[idx].parent_idx?;
    if pi < n && pi != idx && !hidden.contains(&pi) {
        Some(pi)
    } else {
        None
    }
}

/// Resolve each visible active session's top-level root ancestor in O(N) time.
/// Cycles among active sessions are broken deterministically at the minimum index on the cycle.
fn compute_active_roots(app: &PrimeAgentApp, hidden: &HashSet<usize>) -> (Vec<Option<usize>>, Vec<bool>) {
    let n = app.sessions.len();
    let mut root_of: Vec<Option<usize>> = vec![None; n];
    let mut is_root = vec![false; n];
    let mut state = vec![0u8; n]; // 0 = unvisited, 1 = on current path, 2 = resolved
    let mut path: Vec<usize> = Vec::new();
    for start in 0..n {
        if hidden.contains(&start) || state[start] == 2 {
            continue;
        }
        path.clear();
        let mut cur = start;
        let resolved_root = loop {
            if state[cur] == 2 {
                break root_of[cur].unwrap_or(cur);
            }
            if state[cur] == 1 {
                let cycle_start = path.iter().position(|&x| x == cur).unwrap_or(0);
                let rep = path[cycle_start..].iter().copied().min().unwrap_or(cur);
                is_root[rep] = true;
                break rep;
            }
            state[cur] = 1;
            path.push(cur);
            match valid_active_parent(app, cur, hidden) {
                Some(pi) => cur = pi,
                None => {
                    is_root[cur] = true;
                    break cur;
                }
            }
        };
        for &node in &path {
            root_of[node] = Some(resolved_root);
            state[node] = 2;
        }
    }
    (root_of, is_root)
}

/// Top-level agent sessions inside a given project directory.
/// Subagents with a valid visible parent remain nested in their parent's workspace
/// regardless of their own `cwd`.
fn project_root_agents(app: &PrimeAgentApp, cwd: &str, hidden: &HashSet<usize>) -> Vec<usize> {
    let cwd_key = workspace_key_of(cwd);
    let (_, is_root) = compute_active_roots(app, hidden);
    let mut out = Vec::new();
    for (idx, s) in app.sessions.iter().enumerate() {
        if hidden.contains(&idx) || !is_root[idx] {
            continue;
        }
        if workspace_key_of(&s.cwd) == cwd_key {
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
    /// Total visible (non-hidden) sessions owned by this project (including nested subagents).
    total_sessions: usize,
}

fn ensure_project_entry(
    projects: &mut Vec<ProjectInfo>,
    index_by_key: &mut HashMap<String, usize>,
    labels: &HashMap<String, String>,
    cwd: &str,
) -> usize {
    let clean = cwd.trim();
    let key = workspace_key_of(clean);
    if let Some(&pi) = index_by_key.get(&key) {
        return pi;
    }
    let label = if clean.is_empty() { "workspace".to_string() } else { project_label(clean, labels) };
    let new_pi = projects.len();
    index_by_key.insert(key.clone(), new_pi);
    projects.push(ProjectInfo {
        label,
        key,
        cwd: clean.to_string(),
        root_idx: 0,
        roots: Vec::new(),
        total_sessions: 0,
    });
    new_pi
}

/// Ownership resolution across inactive saved sessions:
/// - `attached_saved_children[active_idx]` lists direct saved children of active session `active_idx`.
/// - `attached_saved_root_active[i]` is `Some(active_root_idx)` for any saved session attached directly
///   or transitively under an active session.
/// - `saved_owner_root[i]` is `Some(saved_root_idx)` for every non-attached saved session, where
///   `saved_root_idx` is either a true standalone root or a deterministic disconnected-cycle representative.
/// - `is_saved_root[i]` marks standalone saved roots and cycle representatives.
/// - `is_saved_cycle_root[i]` marks only disconnected-cycle representatives (whose back-edge is broken).
struct SavedOwnership {
    attached_saved_children: Vec<Vec<usize>>,
    attached_saved_root_active: Vec<Option<usize>>,
    saved_owner_root: Vec<Option<usize>>,
    is_saved_root: Vec<bool>,
    is_saved_cycle_root: Vec<bool>,
}

fn compute_saved_ownership(
    n_inactive: usize,
    saved_parent: &[Option<usize>],
    direct_active_parent: &[Option<usize>],
    active_root_of: &[Option<usize>],
    n_active: usize,
) -> SavedOwnership {
    let mut attached_saved_children: Vec<Vec<usize>> = vec![Vec::new(); n_active];
    for i in 0..n_inactive {
        if saved_parent[i].is_none() {
            if let Some(pi) = direct_active_parent[i] {
                if pi < n_active {
                    attached_saved_children[pi].push(i);
                }
            }
        }
    }

    let mut attached_saved_root_active: Vec<Option<usize>> = vec![None; n_inactive];
    let mut saved_owner_root: Vec<Option<usize>> = vec![None; n_inactive];
    let mut is_saved_root = vec![false; n_inactive];
    let mut is_saved_cycle_root = vec![false; n_inactive];
    let mut state = vec![0u8; n_inactive]; // 0 = unvisited, 1 = on current path, 2 = resolved
    let mut path: Vec<usize> = Vec::new();

    for start in 0..n_inactive {
        if state[start] == 2 {
            continue;
        }
        path.clear();
        let mut cur = start;
        let (owner_active, owner_saved) = loop {
            if state[cur] == 2 {
                break (attached_saved_root_active[cur], saved_owner_root[cur]);
            }
            if state[cur] == 1 {
                // True disconnected cycle among saved sessions; pick the lowest index on the cycle.
                let cycle_start = path.iter().position(|&x| x == cur).unwrap_or(0);
                let rep = path[cycle_start..].iter().copied().min().unwrap_or(cur);
                is_saved_root[rep] = true;
                is_saved_cycle_root[rep] = true;
                break (None, Some(rep));
            }
            state[cur] = 1;
            path.push(cur);
            if let Some(pi) = saved_parent[cur] {
                if pi < n_inactive && pi != cur {
                    cur = pi;
                    continue;
                }
            }
            if let Some(active_pi) = direct_active_parent[cur] {
                if active_pi < n_active {
                    let root_active = active_root_of.get(active_pi).copied().flatten().unwrap_or(active_pi);
                    break (Some(root_active), None);
                }
            }
            is_saved_root[cur] = true;
            break (None, Some(cur));
        };
        for &node in &path {
            attached_saved_root_active[node] = owner_active;
            saved_owner_root[node] = owner_saved;
            state[node] = 2;
        }
    }

    SavedOwnership {
        attached_saved_children,
        attached_saved_root_active,
        saved_owner_root,
        is_saved_root,
        is_saved_cycle_root,
    }
}

#[allow(clippy::too_many_arguments)]
fn collect_projects_with_ownership(
    app: &PrimeAgentApp,
    labels: &HashMap<String, String>,
    inactive_saved: &[SavedSessionItem],
    placeholders: &[crate::workspace_placeholder::PendingWorkspacePlaceholder],
    hidden: &HashSet<usize>,
    active_root_of: &[Option<usize>],
    is_active_root: &[bool],
    attached_saved_root_active: &[Option<usize>],
    saved_owner_root: &[Option<usize>],
) -> Vec<ProjectInfo> {
    let mut projects: Vec<ProjectInfo> = Vec::new();
    let mut index_by_key: HashMap<String, usize> = HashMap::new();

    for (idx, sess) in app.sessions.iter().enumerate() {
        if hidden.contains(&idx) {
            continue;
        }
        let owner_cwd = active_root_of
            .get(idx)
            .copied()
            .flatten()
            .and_then(|r| app.sessions.get(r))
            .map(|s| s.cwd.as_str())
            .unwrap_or(sess.cwd.as_str());
        let pi = ensure_project_entry(&mut projects, &mut index_by_key, labels, owner_cwd);
        projects[pi].total_sessions += 1;
        if is_active_root.get(idx).copied().unwrap_or(false) {
            projects[pi].roots.push(idx);
        }
    }

    for (i, it) in inactive_saved.iter().enumerate() {
        let owner_cwd = if let Some(ar) = attached_saved_root_active.get(i).copied().flatten() {
            app.sessions.get(ar).map(|s| s.cwd.as_str()).unwrap_or(it.cwd.as_str())
        } else if let Some(sr) = saved_owner_root.get(i).copied().flatten() {
            inactive_saved.get(sr).map(|s| s.cwd.as_str()).unwrap_or(it.cwd.as_str())
        } else {
            it.cwd.as_str()
        };
        let pi = ensure_project_entry(&mut projects, &mut index_by_key, labels, owner_cwd);
        projects[pi].total_sessions += 1;
    }

    for ph in placeholders {
        if !ph.cwd.trim().is_empty() {
            ensure_project_entry(&mut projects, &mut index_by_key, labels, &ph.cwd);
        }
    }

    for p in &mut projects {
        p.root_idx = p.roots.first().copied().unwrap_or(usize::MAX);
    }
    projects
}

fn collect_projects(
    app: &PrimeAgentApp,
    labels: &HashMap<String, String>,
    inactive_saved: &[SavedSessionItem],
    placeholders: &[crate::workspace_placeholder::PendingWorkspacePlaceholder],
) -> Vec<ProjectInfo> {
    let hidden = hidden_set(app);
    let (active_root_of, is_active_root) = compute_active_roots(app, &hidden);
    let saved_parent = build_saved_parent_links(inactive_saved);
    let direct_active_parent = vec![None; inactive_saved.len()];
    let ownership = compute_saved_ownership(
        inactive_saved.len(),
        &saved_parent,
        &direct_active_parent,
        &active_root_of,
        app.sessions.len(),
    );
    collect_projects_with_ownership(
        app,
        labels,
        inactive_saved,
        placeholders,
        &hidden,
        &active_root_of,
        &is_active_root,
        &ownership.attached_saved_root_active,
        &ownership.saved_owner_root,
    )
}

fn matches_query(app: &PrimeAgentApp, idx: usize, q_lower: &str) -> bool {
    if q_lower.is_empty() {
        return true;
    }
    let s = &app.sessions[idx];
    display_live_session_title(&s.name, &s.summary)
        .to_lowercase()
        .contains(q_lower)
        || s.cwd.to_lowercase().contains(q_lower)
        || s.model.to_lowercase().contains(q_lower)
}

/// Workspace root index for `+ New session`: project of the focused agent (or its root parent), else first project.
fn focused_project_root(app: &PrimeAgentApp, labels: &HashMap<String, String>) -> usize {
    if app.focus_agent_idx < app.sessions.len() {
        let hidden = hidden_set(app);
        let (active_root_of, _) = compute_active_roots(app, &hidden);
        let owner_idx = active_root_of
            .get(app.focus_agent_idx)
            .copied()
            .flatten()
            .unwrap_or(app.focus_agent_idx);
        let focus_key = workspace_key_of(&app.sessions[owner_idx].cwd);
        let projects = collect_projects(app, labels, &[], &[]);
        if let Some(p) = projects.iter().find(|p| p.key == focus_key && p.root_idx != usize::MAX) {
            return p.root_idx;
        }
        return owner_idx;
    }
    if !app.sessions.is_empty() {
        collect_projects(app, labels, &[], &[])
            .into_iter()
            .find(|p| p.root_idx != usize::MAX)
            .map(|p| p.root_idx)
            .unwrap_or(0)
    } else {
        0
    }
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
    move |window, cx| Tooltip::new(label.clone()).build(window, cx)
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
        /// True when this session has visible subagent children.
        has_subagents: bool,
        /// Whether subagent children are currently expanded.
        subagents_expanded: bool,
        /// Number of children hidden by collapse (shown as `+N`).
        hidden_subagent_count: usize,
        /// Stable key for toggling subagent expansion.
        subagent_key: String,
    },
    SavedChildRow {
        node_key: String,
        item: SavedSessionItem,
        depth: usize,
        is_last_sibling: bool,
        ancestor_last_flags: Vec<bool>,
        show_elbow: bool,
        peer_count: usize,
        has_children: bool,
        children_expanded: bool,
        hidden_child_count: usize,
    },
    PlaceholderRow {
        key: String,
        cwd: String,
        label: String,
        context_label: String,
        failed: bool,
        failure_reason: Option<String>,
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
    /// Active session idx -> (subagent expansion override, visible filtered child count, stable key).
    subagent_state: HashMap<usize, (bool, usize, String)>,
}

enum ActiveWalkItem {
    Active {
        idx: usize,
        depth: usize,
        anc: Vec<bool>,
        is_last: bool,
        show_elbow: bool,
        peers: usize,
        expanded: bool,
    },
    Saved {
        saved_idx: usize,
        depth: usize,
        anc: Vec<bool>,
        is_last: bool,
        peers: usize,
    },
}

impl TopologyIndex {
    #[allow(clippy::too_many_arguments)]
    fn build(
        app: &PrimeAgentApp,
        q_lower: &str,
        status_filter: &Option<AgentStatus>,
        subagent_overrides: &HashMap<String, bool>,
        active_file_by_idx: &[String],
        is_active_root: &[bool],
        attached_saved_children: &[Vec<usize>],
        saved_subtree_query_match: &[bool],
        saved_matches_status: bool,
    ) -> Self {
        let q_active = !q_lower.is_empty();
        let status_active = status_filter.is_some();
        let n = app.sessions.len();
        let hidden = hidden_set(app);
        let mut children_map = vec![Vec::new(); n];
        for i in 0..n {
            if hidden.contains(&i) || is_active_root.get(i).copied().unwrap_or(false) {
                continue;
            }
            if let Some(pi) = valid_active_parent(app, i, &hidden) {
                children_map[pi].push(i);
            }
        }

        let mut subagent_state: HashMap<usize, (bool, usize, String)> = HashMap::new();
        for idx in 0..n {
            let saved_kids = attached_saved_children.get(idx).map(|v| v.as_slice()).unwrap_or(&[]);
            let total_direct = children_map[idx].len() + saved_kids.len();
            let mut direct_visible = children_map[idx]
                .iter()
                .filter(|&&c| (!q_active || matches_query(app, c, q_lower))
                    && (!status_active || status_filter.as_ref().map(|sf| &app.sessions[c].status == sf).unwrap_or(true)))
                .count()
                + saved_kids
                    .iter()
                    .filter(|&&si| saved_matches_status && (!q_active || saved_subtree_query_match.get(si).copied().unwrap_or(false)))
                    .count();
            if direct_visible == 0 {
                direct_visible = total_direct;
            }
            let sfile = active_file_by_idx.get(idx).cloned().unwrap_or_default();
            let skey = stable_subagent_key(&sfile, &app.sessions[idx].name, &app.sessions[idx].cwd, idx, n);
            let explicit = subagent_overrides.get(&skey).copied();
            let expanded = is_subagent_group_expanded(explicit, total_direct, q_active);
            if expanded {
                direct_visible = total_direct;
            }
            subagent_state.insert(idx, (expanded, direct_visible, skey));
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
                        .map(|st| &app.sessions[i].status == st)
                        .unwrap_or(true)
            })
            .collect();
        for root in 0..n {
            if state[root] == 2 || hidden.contains(&root) {
                continue;
            }
            let mut stack: Vec<(usize, bool)> = vec![(root, false)];
            while let Some((node, leaving)) = stack.pop() {
                if leaving {
                    let mut qm = self_query[node];
                    let mut sm = self_status[node];
                    for &c in &children_map[node] {
                        qm = qm || subtree_query_match[c];
                        sm = sm || subtree_status_match[c];
                    }
                    if let Some(saved_kids) = attached_saved_children.get(node) {
                        for &si in saved_kids {
                            if saved_subtree_query_match.get(si).copied().unwrap_or(false) {
                                qm = true;
                            }
                            if saved_matches_status {
                                sm = true;
                            }
                        }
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
            subagent_state,
        }
    }

    /// Iterative DFS of a visible active subtree (including completed/saved subagents
    /// attached directly beneath active parents) into `out`.
    #[allow(clippy::too_many_arguments)]
    fn push_active_subtree(
        &self,
        out: &mut Vec<FlatRow>,
        root: usize,
        root_is_last: bool,
        peer_count: usize,
        emitted: &mut [bool],
        filtering: bool,
        inactive_saved: &[SavedSessionItem],
        all_saved_children_map: &[Vec<usize>],
        saved_subtree_query_match: &[bool],
        attached_saved_children: &[Vec<usize>],
        subagent_overrides: &HashMap<String, bool>,
        visited_saved: &mut [bool],
    ) {
        let mut stack = vec![ActiveWalkItem::Active {
            idx: root,
            depth: 0,
            anc: Vec::new(),
            is_last: root_is_last,
            show_elbow: false,
            peers: peer_count,
            expanded: false,
        }];
        while let Some(item) = stack.pop() {
            match item {
                ActiveWalkItem::Saved { saved_idx, depth, anc, is_last, peers } => {
                    push_saved_subtree_filtered(
                        out,
                        inactive_saved,
                        all_saved_children_map,
                        saved_subtree_query_match,
                        saved_idx,
                        is_last,
                        peers,
                        depth,
                        anc,
                        true,
                        subagent_overrides,
                        filtering,
                        visited_saved,
                    );
                }
                ActiveWalkItem::Active { idx, depth, anc, is_last, show_elbow, peers, expanded } => {
                    if idx >= self.n || self.hidden.contains(&idx) {
                        continue;
                    }
                    let saved_kids_all = attached_saved_children.get(idx).map(|v| v.as_slice()).unwrap_or(&[]);
                    let total_direct = self.children_map[idx].len() + saved_kids_all.len();
                    let (children_expanded, _, ref skey) = self.subagent_state
                        .get(&idx)
                        .cloned()
                        .unwrap_or((true, total_direct, String::new()));

                    if !expanded {
                        if emitted[idx] {
                            continue;
                        }
                        emitted[idx] = true;
                        let visible_child_total = if children_expanded {
                            self.children_map[idx]
                                .iter()
                                .filter(|&&c| (!self.q_active || self.subtree_query_match[c]) && (!self.status_active || self.subtree_status_match[c]))
                                .count()
                                + saved_kids_all
                                    .iter()
                                    .filter(|&&si| !self.q_active || saved_subtree_query_match.get(si).copied().unwrap_or(false))
                                    .count()
                        } else {
                            total_direct
                        };
                        out.push(FlatRow::AgentRow {
                            session_idx: idx,
                            depth: depth.min(MAX_INDENT_DEPTH),
                            is_last_sibling: is_last,
                            ancestor_last_flags: anc.clone(),
                            show_elbow,
                            sibling_peer_count: peers,
                            has_subagents: total_direct > 0,
                            subagents_expanded: children_expanded,
                            hidden_subagent_count: if children_expanded { 0 } else { visible_child_total },
                            subagent_key: skey.clone(),
                        });
                        stack.push(ActiveWalkItem::Active {
                            idx,
                            depth,
                            anc,
                            is_last,
                            show_elbow,
                            peers,
                            expanded: true,
                        });
                        continue;
                    }

                    if !children_expanded {
                        self.mark_collapsed_active_descendants(
                            idx,
                            emitted,
                            all_saved_children_map,
                            attached_saved_children,
                            visited_saved,
                        );
                        continue;
                    }

                    let active_children: Vec<usize> = self.children_map[idx]
                        .iter()
                        .copied()
                        .filter(|&c| {
                            (!self.q_active || self.subtree_query_match[c])
                                && (!self.status_active || self.subtree_status_match[c])
                        })
                        .collect();
                    let saved_children: Vec<usize> = saved_kids_all
                        .iter()
                        .copied()
                        .filter(|&si| !self.q_active || saved_subtree_query_match.get(si).copied().unwrap_or(false))
                        .collect();
                    let total = active_children.len() + saved_children.len();
                    if total > 30 {
                        out.push(FlatRow::FilterStrip {
                            scope_key: format!("parent:{}", idx),
                            label: format!("{}", total),
                        });
                    }

                    let child_anc = extend_ancestor_flags(&anc, depth, is_last);
                    let n_active = active_children.len();

                    // Push saved children first (in reverse) so they render neatly after active siblings.
                    for (pos, si) in saved_children.into_iter().enumerate().rev() {
                        stack.push(ActiveWalkItem::Saved {
                            saved_idx: si,
                            depth: depth + 1,
                            anc: child_anc.clone(),
                            is_last: n_active + pos + 1 == total,
                            peers: total,
                        });
                    }
                    // Push active children second (in reverse) so they render first in order.
                    for (pos, ch) in active_children.into_iter().enumerate().rev() {
                        stack.push(ActiveWalkItem::Active {
                            idx: ch,
                            depth: depth + 1,
                            anc: child_anc.clone(),
                            is_last: pos + 1 == total,
                            show_elbow: true,
                            peers: total,
                            expanded: false,
                        });
                    }
                }
            }
        }
    }

    /// Mark all active and attached-saved descendants of a collapsed active parent as visited
    /// so they are never misclassified as unreachable cycles and flattened to root.
    fn mark_collapsed_active_descendants(
        &self,
        parent_idx: usize,
        emitted: &mut [bool],
        all_saved_children_map: &[Vec<usize>],
        attached_saved_children: &[Vec<usize>],
        visited_saved: &mut [bool],
    ) {
        if let Some(saved_kids) = attached_saved_children.get(parent_idx) {
            mark_saved_subtree_visited(saved_kids, all_saved_children_map, visited_saved);
        }
        let mut active_stack: Vec<usize> = self.children_map[parent_idx].clone();
        while let Some(cur) = active_stack.pop() {
            if cur >= self.n || emitted[cur] {
                continue;
            }
            emitted[cur] = true;
            if let Some(saved_kids) = attached_saved_children.get(cur) {
                mark_saved_subtree_visited(saved_kids, all_saved_children_map, visited_saved);
            }
            for &ch in &self.children_map[cur] {
                if ch < self.n && !emitted[ch] {
                    active_stack.push(ch);
                }
            }
        }
    }
}

fn json_str_field(v: &serde_json::Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(|x| x.as_str()) {
            if !s.trim().is_empty() {
                return s.trim().to_string();
            }
        }
    }
    String::new()
}

fn json_non_placeholder_str_field(v: &serde_json::Value, keys: &[&str]) -> String {
    for k in keys {
        if let Some(s) = v.get(*k).and_then(|x| x.as_str()) {
            let trimmed = s.trim();
            if !is_placeholder_session_text(trimmed) {
                return trimmed.to_string();
            }
        }
    }
    String::new()
}

fn parse_has_scheduled_jobs(item: &serde_json::Value) -> bool {
    let flag = |key: &str| item.get(key).and_then(|v| v.as_bool()).unwrap_or(false);
    if flag("hasActiveHeartbeat") || flag("hasRegisteredHeartbeat") || flag("hasRegisteredCronJob") {
        return true;
    }
    if let Some(hb) = item.get("heartbeat").and_then(|v| v.as_object()) {
        let active = hb.get("activeCount").and_then(|v| v.as_u64()).unwrap_or(0);
        let paused = hb.get("pausedCount").and_then(|v| v.as_u64()).unwrap_or(0);
        if active.saturating_add(paused) > 0 {
            return true;
        }
    }
    false
}

fn parse_is_subagent_field(
    item: &serde_json::Value,
    parent_session_path: &str,
    parent_session_id: &str,
) -> bool {
    if item.get("rlmDepth").and_then(|v| v.as_u64()).unwrap_or(0) > 0 {
        return true;
    }
    if item
        .get("runtimeKind")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().eq_ignore_ascii_case("subagent"))
        .unwrap_or(false)
    {
        return true;
    }
    !parent_session_path.trim().is_empty()
        || !parent_session_id.trim().is_empty()
        || !json_str_field(item, &["rlmChildId", "rlmParentNodeId"]).is_empty()
}

fn parse_cost_field(item: &serde_json::Value) -> Option<f64> {
    for path in ["/usage/cost", "/cost", "/costUsd", "/totalCost"] {
        if let Some(n) = item.pointer(path).and_then(|v| v.as_f64()) {
            if n.is_finite() && n >= 0.0 {
                return Some(n);
            }
        }
        if let Some(n) = item.pointer(path).and_then(|v| v.get("total")).and_then(|v| v.as_f64()) {
            if n.is_finite() && n >= 0.0 {
                return Some(n);
            }
        }
    }
    None
}

fn parse_tokens_field(item: &serde_json::Value) -> Option<u64> {
    for path in ["/usage/inputTokens", "/usage/input", "/tokens/input"] {
        if let Some(n) = item.pointer(path).and_then(|v| v.as_u64()) {
            return Some(n);
        }
    }
    None
}

fn parse_context_pct_field(item: &serde_json::Value) -> Option<u32> {
    if let Some(n) = item.get("contextPercent").and_then(|v| v.as_f64()) {
        if n.is_finite() {
            return Some(n.round().clamp(0.0, 100.0) as u32);
        }
    }
    None
}

fn parse_saved_sessions(val: &serde_json::Value) -> Vec<SavedSessionItem> {
    parse_saved_sessions_from_value(val)
}

fn parse_saved_sessions_from_value(val: &serde_json::Value) -> Vec<SavedSessionItem> {
    let arr = if let Some(a) = val.as_array() {
        Some(a.clone())
    } else if let Some(a) = val.get("sessions").and_then(|s| s.as_array()) {
        Some(a.clone())
    } else if let Some(a) = val.get("items").and_then(|s| s.as_array()) {
        Some(a.clone())
    } else if let Some(a) = val.pointer("/data/sessions").and_then(|s| s.as_array()) {
        Some(a.clone())
    } else {
        None
    };
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    if let Some(a) = arr {
        for item in &a {
            let path = json_str_field(item, &["path", "sessionPath", "sessionFile", "file"]);
            if path.is_empty() {
                continue;
            }
            let norm = norm_path_key(&path);
            let canon = canonical_path_key(&path);
            let dedup_key = if canon.is_empty() { norm } else { canon };
            if !seen.insert(dedup_key) {
                continue;
            }
            let id = json_str_field(item, &["id", "sessionId", "activeSessionId"]);
            let raw_name = json_non_placeholder_str_field(item, &["name", "sessionName"]);
            let has_explicit_name = !raw_name.is_empty();
            let raw_summary =
                json_non_placeholder_str_field(item, &["firstMessage", "summary", "allMessagesText"]);
            let summary = sanitize_preview_subtitle(&raw_summary);
            let has_all_messages_text =
                !json_non_placeholder_str_field(item, &["allMessagesText"]).is_empty();
            let name = display_saved_session_title(&raw_name, &summary);
            let cwd = json_str_field(item, &["cwd"]);
            let model = crate::mock::extract_model_label(item.get("model"))
                .filter(|m| !m.trim().is_empty())
                .or_else(|| item.get("modelId").and_then(|v| v.as_str()).map(str::to_string))
                .unwrap_or_default();
            let parent_session_path = json_str_field(item, &["parentSessionPath", "parentSessionFile"]);
            let parent_session_id = json_str_field(item, &["parentSessionId", "parentActiveSessionId", "parentId"]);
            let created_ms = item
                .get("created")
                .and_then(|v| v.as_str())
                .and_then(crate::components::sidebar_prefs::parse_iso_timestamp_ms)
                .or_else(|| item.get("createdAt").and_then(|v| v.as_i64()));
            let modified_ms = item
                .get("modified")
                .and_then(|v| v.as_str())
                .and_then(crate::components::sidebar_prefs::parse_iso_timestamp_ms)
                .or_else(|| item.get("modifiedAt").and_then(|v| v.as_i64()))
                .or_else(|| item.get("updatedAt").and_then(|v| v.as_i64()));
            let cost = parse_cost_field(item);
            let input_tokens = parse_tokens_field(item);
            let context_percent = parse_context_pct_field(item);
            let message_count = item.get("messageCount").and_then(|v| v.as_u64());
            let daemon_label = item.get("daemonLabel").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()).map(|s| s.to_string());
            let daemon_socket = item.get("daemonSocket").and_then(|v| v.as_str()).filter(|s| !s.trim().is_empty()).map(|s| s.to_string());
            let has_scheduled_jobs = parse_has_scheduled_jobs(item);
            let is_subagent = parse_is_subagent_field(item, &parent_session_path, &parent_session_id);
            out.push(SavedSessionItem {
                path,
                id,
                name,
                cwd,
                summary,
                model,
                parent_session_path,
                parent_session_id,
                created_ms,
                modified_ms,
                cost,
                input_tokens,
                context_percent,
                message_count,
                daemon_label,
                daemon_socket,
                has_explicit_name,
                has_all_messages_text,
                has_scheduled_jobs,
                is_subagent,
            });
        }
    }
    out
}

/// Result delivered from the background `sessions.saved` worker to the UI thread.
enum SavedFetchMsg {
    Done { result: Result<Vec<SavedSessionItem>, String> },
}

thread_local! {
    static SAVED_RESULT_RX: RefCell<Option<std::sync::mpsc::Receiver<SavedFetchMsg>>> = const { RefCell::new(None) };
    static SAVED_TX_GLOBAL: RefCell<Option<std::sync::mpsc::Sender<SavedFetchMsg>>> = const { RefCell::new(None) };
    static SAVED_CACHE_CONNECTED_ONLY: Cell<bool> = const { Cell::new(false) };
    static PENDING_OPENED_SESSION_PATHS: RefCell<Vec<(String, std::time::Instant)>> = const { RefCell::new(Vec::new()) };
}

/// Active session file paths + active session ids (from bridge cache and app.sessions).
fn active_session_identity(app: &PrimeAgentApp) -> (HashSet<String>, HashSet<String>) {
    let mut paths = HashSet::new();
    let mut ids = HashSet::new();
    let mut insert_path = |sf: &str| {
        let trimmed = sf.trim();
        if trimmed.is_empty() {
            return;
        }
        paths.insert(norm_path_key(trimmed));
        let cp = canonical_path_key(trimmed);
        if !cp.is_empty() {
            paths.insert(cp);
        }
    };
    if let Some(b) = app.bridge.as_ref() {
        if let Ok(m) = b.session_list_cache.lock() {
            for (k, v) in m.iter() {
                ids.insert(k.clone());
                if let Some(sf) = v.get("sessionFile").or_else(|| v.get("sessionPath")).and_then(|x| x.as_str()) {
                    insert_path(sf);
                }
                for field in ["sessionId", "activeSessionId", "id"] {
                    if let Some(sid) = v.get(field).and_then(|x| x.as_str()) {
                        if !sid.trim().is_empty() {
                            ids.insert(sid.trim().to_string());
                        }
                    }
                }
            }
        }
    }
    for i in 0..app.sessions.len() {
        if let Some(sid) = app.session_id_for_agent(i) {
            ids.insert(sid.clone());
            if let Some(b) = app.bridge.as_ref() {
                if let Some(sf) = b.session_file_for_id(&sid) {
                    insert_path(&sf);
                }
            }
        }
        for alias in app.session_id_aliases_for(i) {
            if !alias.trim().is_empty() {
                ids.insert(alias.clone());
                if alias.to_ascii_lowercase().ends_with(".jsonl") {
                    insert_path(&alias);
                }
                if let Some(b) = app.bridge.as_ref() {
                    if let Some(sf) = b.session_file_for_id(&alias) {
                        insert_path(&sf);
                    }
                }
            }
        }
    }
    (paths, ids)
}

/// Collect `(parent_session_path, parent_session_id)` references from live active sessions
/// (via bridge `session_list_cache`) so empty saved ancestors of live subagents are retained.
fn active_session_parent_refs(app: &PrimeAgentApp) -> Vec<(String, String)> {
    let mut refs = Vec::new();
    let Some(b) = app.bridge.as_ref() else {
        return refs;
    };
    let Ok(m) = b.session_list_cache.lock() else {
        return refs;
    };
    for v in m.values() {
        let ppath = json_str_field(v, &["parentSessionPath", "parentSessionFile"]);
        let pid = json_str_field(v, &["parentSessionId", "parentActiveSessionId", "parentId"]);
        if !ppath.is_empty() || !pid.is_empty() {
            refs.push((ppath, pid));
        }
    }
    refs
}

/// Invalidate the saved-sessions cache (e.g. on bridge disconnect) so reconnect immediately
/// fetches fresh saved sessions instead of waiting for the 15s TTL.
pub fn invalidate_saved_sessions_cache() {
    SAVED_SESSIONS_CACHE.with(|c| {
        let mut g = c.borrow_mut();
        g.last_fetch = None;
        g.fetching = false;
        g.last_error = None;
    });
    SAVED_CACHE_DIRTY.with(|d| d.set(true));
}

/// Reset window-bound sidebar state and poller liveness before reopening a window
/// (e.g. macOS Dock reopen after all windows were closed).
#[allow(dead_code)]
pub(crate) fn reset_for_reopen() {
    SAVED_POLL_GEN.with(|g| g.set(g.get().wrapping_add(1)));
    SAVED_POLL_STARTED.with(|s| s.set(false));
    CANONICAL_PATH_CACHE.with(|c| c.borrow_mut().clear());
    with_view(|v| {
        v.filter_input = None;
        v.rename_input = None;
        v.rename_target = None;
        v.menu_focus = None;
        v.metric_menu_open = false;
    });
}

/// Clear all daemon-scoped saved-session caches and pending-open tracking when switching daemons.
#[allow(dead_code)]
pub(crate) fn clear_for_daemon_switch() {
    SAVED_SESSIONS_CACHE.with(|c| {
        let mut g = c.borrow_mut();
        g.items.clear();
        g.last_fetch = None;
        g.fetching = false;
        g.last_error = None;
    });
    SAVED_CACHE_DIRTY.with(|d| d.set(true));
    HIDDEN_SAVED_PATHS.with(|h| h.borrow_mut().clear());
    PENDING_OPENED_SESSION_PATHS.with(|p| p.borrow_mut().clear());
    SAVED_OPEN_REFRESH_THROTTLE.with(|t| *t.borrow_mut() = None);
    OPTIMISTIC_SAVED_OPEN_NOTICE.with(|n| *n.borrow_mut() = None);
    CANONICAL_PATH_CACHE.with(|c| c.borrow_mut().clear());
    // Drop the previous channel so any late response from the prior daemon's worker thread is ignored.
    SAVED_TX_GLOBAL.with(|g| *g.borrow_mut() = None);
    SAVED_RESULT_RX.with(|r| *r.borrow_mut() = None);
}

#[cfg(test)]
pub(crate) fn mark_saved_sessions_cache_fresh_for_test() {
    SAVED_SESSIONS_CACHE.with(|c| {
        let mut g = c.borrow_mut();
        g.last_fetch = Some(std::time::Instant::now());
        g.fetching = false;
        g.last_error = None;
    });
    SAVED_CACHE_DIRTY.with(|d| d.set(false));
}

#[cfg(test)]
pub(crate) fn is_saved_sessions_cache_invalidated_for_test() -> bool {
    let last_none = SAVED_SESSIONS_CACHE.with(|c| c.borrow().last_fetch.is_none());
    let dirty = SAVED_CACHE_DIRTY.with(|d| d.get());
    last_none && dirty
}

/// Remove a path from pending saved-open tracking (e.g. when `sidebar.session.open` fails).
pub fn clear_pending_opened_session_path(path: &str) {
    PENDING_OPENED_SESSION_PATHS.with(|p| {
        p.borrow_mut().retain(|(entry, _)| !path_keys_match(entry, path));
    });
}

/// Kick off a background `sessions.saved` RPC fetch (`scope: "all"`, 25s timeout).
/// Uses a thread-safe mpsc channel so the worker thread never touches thread_local state.
fn maybe_fetch_saved_sessions(app: &PrimeAgentApp, force: bool) {
    if !app.bridge_connected && !app.bridge.as_ref().map(|b| b.current_state().is_connected()).unwrap_or(false) {
        SAVED_SESSIONS_CACHE.with(|c| c.borrow_mut().last_error = None);
        return;
    }
    SAVED_CACHE_CONNECTED_ONLY.with(|c| c.set(true));
    let Some(b) = app.bridge.as_ref() else { return };
    let Some(client) = b.get_client() else { return };

    ensure_saved_result_receiver();

    let should_start = SAVED_SESSIONS_CACHE.with(|c| {
        let mut cache = c.borrow_mut();
        if cache.fetching {
            return false;
        }
        if !force {
            if let Some(t) = cache.last_fetch {
                if t.elapsed() < std::time::Duration::from_secs(15) {
                    return false;
                }
            }
        } else if let Some(t) = cache.last_fetch {
            if t.elapsed() < std::time::Duration::from_millis(1500) {
                return false;
            }
        }
        cache.fetching = true;
        cache.last_fetch = Some(std::time::Instant::now());
        true
    });
    if !should_start {
        return;
    }
    let tx_for_worker = SAVED_TX_GLOBAL.with(|g| g.borrow().clone());
    std::thread::Builder::new()
        .name("pa-sidebar-saved-sessions".into())
        .spawn(move || {
            let res = client.call_blocking(
                "sessions.saved",
                serde_json::json!({ "scope": "all" }),
                std::time::Duration::from_secs(25),
            );
            let msg = match res {
                Ok(val) => SavedFetchMsg::Done { result: Ok(parse_saved_sessions(&val)) },
                Err(e) => SavedFetchMsg::Done { result: Err(e) },
            };
            if let Some(tx) = tx_for_worker {
                let _ = tx.send(msg);
            }
        })
        .ok();
}

fn ensure_saved_result_receiver() {
    let has_tx = SAVED_TX_GLOBAL.with(|g| g.borrow().is_some());
    if !has_tx {
        let (tx, rx) = std::sync::mpsc::channel();
        SAVED_TX_GLOBAL.with(|g| *g.borrow_mut() = Some(tx));
        SAVED_RESULT_RX.with(|r| *r.borrow_mut() = Some(rx));
    }
}

/// Keep a 500ms timer alive while the sidebar renders so background results refresh the UI.
fn ensure_saved_cache_poller(cx: &mut Context<PrimeAgentApp>) {
    let already = SAVED_POLL_STARTED.with(|s| s.replace(true));
    if already {
        return;
    }
    let my_gen = SAVED_POLL_GEN.with(|g| {
        let next = g.get().wrapping_add(1);
        g.set(next);
        next
    });
    ensure_saved_result_receiver();
    let weak = cx.entity().downgrade();
    cx.spawn(async move |_this, async_cx: &mut gpui_kit::AsyncApp| {
        loop {
            async_cx
                .background_executor()
                .timer(std::time::Duration::from_millis(500))
                .await;
            if SAVED_POLL_GEN.with(|g| g.get()) != my_gen {
                break;
            }
            if weak.upgrade().is_none() {
                if SAVED_POLL_GEN.with(|g| g.get()) == my_gen {
                    SAVED_POLL_STARTED.with(|s| s.set(false));
                }
                break;
            }
            let mut should_notify = SAVED_CACHE_DIRTY.with(|d| d.replace(false));
            // Drain receiver here and apply to cache; notify via weak entity on UI thread.
            ensure_saved_result_receiver();
            let mut drained_any = false;
            SAVED_RESULT_RX.with(|r| {
                if let Some(rx) = r.borrow().as_ref() {
                    while let Ok(SavedFetchMsg::Done { result }) = rx.try_recv() {
                        {
                            drained_any = true;
                            match result {
                                Ok(items) => SAVED_SESSIONS_CACHE.with(|c| {
                                    let mut cache = c.borrow_mut();
                                    cache.fetching = false;
                                    cache.items = items;
                                    cache.last_error = None;
                                }),
                                Err(err) => SAVED_SESSIONS_CACHE.with(|c| {
                                    let mut c = c.borrow_mut();
                                    c.fetching = false;
                                    c.last_error = Some(err);
                                }),
                            }
                        }
                    }
                }
            });
            if drained_any {
                // Rate-limit notifications to once per 500ms (timer cadence).
                should_notify = true;
            }

            // Follow-up session list refresh after opening an inactive saved session.
            let need_refresh_open = PENDING_OPENED_SESSION_PATHS.with(|p| {
                let mut list = p.borrow_mut();
                list.retain(|(_, at)| at.elapsed() < std::time::Duration::from_secs(12));
                if list.is_empty() {
                    false
                } else {
                    let last_ok = SAVED_OPEN_REFRESH_THROTTLE.with(|t| {
                        let mut guard = t.borrow_mut();
                        if guard.map(|prev| prev.elapsed() < std::time::Duration::from_millis(1500)).unwrap_or(false) {
                            return false;
                        }
                        *guard = Some(std::time::Instant::now());
                        true
                    });
                    last_ok
                }
            });

            let tick = weak.update(async_cx, |app, cx| {
                if should_notify || need_refresh_open {
                    if need_refresh_open {
                        if let Some(b) = app.bridge.as_ref() {
                            app.session_refresh_in_flight = false;
                            b.send_rpc_tracked("sessions.list", serde_json::json!({}), Some("sessions.list.refresh".into()));
                        }
                    }
                    cx.notify();
                }
            });
            if tick.is_err() {
                if SAVED_POLL_GEN.with(|g| g.get()) == my_gen {
                    SAVED_POLL_STARTED.with(|s| s.set(false));
                }
                break;
            }
        }
    })
    .detach();
}

thread_local! {
    static SAVED_OPEN_REFRESH_THROTTLE: RefCell<Option<std::time::Instant>> = const { RefCell::new(None) };
}
fn saved_item_matches_query(it: &SavedSessionItem, q_lower: &str) -> bool {
    if q_lower.is_empty() {
        return true;
    }
    let title = if is_placeholder_session_text(&it.name) {
        ""
    } else {
        it.name.as_str()
    };
    let summary = sanitize_preview_subtitle(&it.summary);
    let hay = format!(
        "{} {} {} {} {} {}",
        title, it.cwd, summary, it.path, it.id, it.model
    )
    .to_lowercase();
    hay.contains(q_lower)
}

/// Build lookup maps from canonical/normalized active session file paths, active session ids,
/// and unique UUID candidates -> active session index.
fn build_active_parent_maps(
    app: &PrimeAgentApp,
    active_file_by_idx: &[String],
    hidden: &HashSet<usize>,
) -> (HashMap<String, usize>, HashMap<String, usize>, HashMap<String, Option<usize>>) {
    let mut by_path: HashMap<String, usize> = HashMap::new();
    let mut by_id: HashMap<String, usize> = HashMap::new();
    let mut by_unique_uuid: HashMap<String, Option<usize>> = HashMap::new();

    let register_path = |path_raw: &str,
                         idx: usize,
                         by_path: &mut HashMap<String, usize>,
                         by_unique_uuid: &mut HashMap<String, Option<usize>>| {
        let trimmed = path_raw.trim();
        if trimmed.is_empty() {
            return;
        }
        by_path.entry(norm_path_key(trimmed)).or_insert(idx);
        let cp = canonical_path_key(trimmed);
        if !cp.is_empty() {
            by_path.entry(cp).or_insert(idx);
        }
        if let Some(u) = extract_uuid_from_session_path(trimmed) {
            record_unique_uuid(by_unique_uuid, &u, idx);
        }
    };

    let register_id = |id_raw: &str,
                       idx: usize,
                       by_id: &mut HashMap<String, usize>,
                       by_unique_uuid: &mut HashMap<String, Option<usize>>| {
        let trimmed = id_raw.trim();
        if trimmed.is_empty() {
            return;
        }
        by_id.entry(trimmed.to_string()).or_insert(idx);
        if is_uuid_hex(trimmed) {
            by_id.entry(trimmed.to_ascii_lowercase()).or_insert(idx);
            record_unique_uuid(by_unique_uuid, trimmed, idx);
        }
    };

    for i in 0..app.sessions.len() {
        if hidden.contains(&i) {
            continue;
        }
        if let Some(sf) = active_file_by_idx.get(i) {
            register_path(sf, i, &mut by_path, &mut by_unique_uuid);
        }
        let mut sids = app.session_id_aliases_for(i);
        if let Some(primary) = app.session_id_for_agent(i) {
            if !sids.iter().any(|s| s == &primary) {
                sids.push(primary);
            }
        }
        for sid in sids {
            let trimmed = sid.trim();
            if trimmed.is_empty() {
                continue;
            }
            register_id(trimmed, i, &mut by_id, &mut by_unique_uuid);
            if trimmed.to_ascii_lowercase().ends_with(".jsonl") {
                register_path(trimmed, i, &mut by_path, &mut by_unique_uuid);
            }
            if let Some(b) = app.bridge.as_ref() {
                if let Some(sf) = b.session_file_for_id(trimmed) {
                    register_path(&sf, i, &mut by_path, &mut by_unique_uuid);
                }
                if let Ok(m) = b.session_list_cache.lock() {
                    if let Some(v) = m.get(trimmed) {
                        for k in ["sessionId", "activeSessionId", "id"] {
                            if let Some(s) = v.get(k).and_then(|x| x.as_str()) {
                                register_id(s, i, &mut by_id, &mut by_unique_uuid);
                            }
                        }
                        for k in ["sessionFile", "sessionPath", "path"] {
                            if let Some(s) = v.get(k).and_then(|x| x.as_str()) {
                                register_path(s, i, &mut by_path, &mut by_unique_uuid);
                            }
                        }
                    }
                }
            }
        }
    }
    (by_path, by_id, by_unique_uuid)
}

/// Filter inactive saved sessions matching `query` (active sessions already match in the main tree).
#[allow(dead_code)]
fn matching_inactive_saved_items(inactive: &[SavedSessionItem], query: &str) -> Vec<SavedSessionItem> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return Vec::new();
    }
    inactive
        .iter()
        .filter(|it| saved_item_matches_query(it, &q))
        .cloned()
        .collect()
}

fn push_local_sidebar_toast(this: &mut PrimeAgentApp, message: String, level: &str) {
    this.gui_toasts.push(crate::agent_gui::GuiToast {
        id: format!("sb-toast-{}", crate::ui_orchestrator::now_ms()),
        message,
        level: level.to_string(),
        expires_at: std::time::Instant::now() + std::time::Duration::from_millis(5_000),
    });
    while this.gui_toasts.len() > 5 {
        this.gui_toasts.remove(0);
    }
}

fn find_agent_idx_by_session_file(app: &PrimeAgentApp, path: &str) -> Option<usize> {
    (0..app.sessions.len()).find(|&i| {
        app.session_id_for_agent(i)
            .and_then(|sid| app.bridge.as_ref().and_then(|b| b.session_file_for_id(&sid)))
            .map(|sf| path_keys_match(&sf, path))
            .unwrap_or(false)
    })
}

/// Locate a saved session's metadata snapshot by path from the cached saved list.
fn find_saved_item_by_path(path: &str) -> Option<SavedSessionItem> {
    SAVED_SESSIONS_CACHE.with(|c| c.borrow().items.iter().find(|it| path_keys_match(&it.path, path)).cloned())
}

/// Open a saved session in split (new pane) or main pane with immediate sidebar feedback.
fn open_saved_session_path_with_split(this: &mut PrimeAgentApp, path: &str, split: bool, cx: &mut Context<PrimeAgentApp>) {
    let path_trim = path.trim().to_string();
    if path_trim.is_empty() {
        return;
    }
    crate::components::session_manager_modal::set_optimistic_sidebar_selected(Some(path_trim.clone()));
    crate::components::session_manager_modal::set_optimistic_switch_agent(None);

    // If already present in app.sessions, bind pane immediately (0ms), else queue background session.open.
    if let Some(idx) = find_agent_idx_by_session_file(this, &path_trim) {
        crate::components::session_manager_modal::set_optimistic_switch_agent(Some(idx));
        if split {
            this.open_agent_beside(idx, cx);
        } else {
            this.open_session_in_main_pane(idx, cx);
        }
        if matches!(this.sessions.get(idx).map(|s| &s.status), Some(AgentStatus::Inactive)) {
            this.begin_session_loading(
                idx,
                display_live_session_title(&this.sessions[idx].name, &this.sessions[idx].summary),
                this.session_id_for_agent(idx),
                Some(path_trim.clone()),
            );
        }
    } else {
        // Clear any previous stale error screen before publishing a new optimistic loading notice.
        this.session_loading = None;
        // For not-yet-attached sessions, never mutate app.sessions (indices map to session_ids).
        // Record pending saved path + publish loading notice.
        OPTIMISTIC_SAVED_OPEN_NOTICE.with(|n| *n.borrow_mut() = Some(OptimisticSavedOpenNotice {
            path: path_trim.clone(),
            name: find_saved_item_by_path(&path_trim)
                .map(|it| display_saved_session_title(&it.name, &it.summary))
                .unwrap_or_else(|| "Saved session".to_string()),
            started_at: std::time::Instant::now(),
            error: None,
        }));
    }

    // Background wake RPC (never blocks UI thread).
    let mut track_pending = true;
    if let Some(b) = this.bridge.as_ref() {
        if b.current_state().is_connected() {
            let mut open_params = serde_json::json!({ "sessionPath": path_trim, "setPrimary": !split });
            if let Some(meta) = find_saved_item_by_path(&path_trim) {
                if !meta.cwd.trim().is_empty() {
                    open_params["cwd"] = serde_json::json!(meta.cwd);
                }
            }
            let sent = b.send_rpc_tracked(
                "session.open",
                open_params,
                Some("sidebar.session.open".to_string()),
            );
            if sent.is_none() {
                track_pending = false;
                let msg = "Failed to send session.open request to daemon.".to_string();
                let notice = take_optimistic_saved_open_notice();
                crate::components::session_manager_modal::set_optimistic_sidebar_selected(None);
                push_local_sidebar_toast(this, format!("Open session failed: {}", msg), "error");
                if let Some(l) = this.session_loading.as_mut() {
                    l.error = Some(msg);
                } else if let Some(n) = notice {
                    let target_idx = this.focus_agent_idx.min(this.sessions.len().saturating_sub(1));
                    this.begin_session_loading(target_idx, n.name, None, Some(n.path));
                    if let Some(l) = this.session_loading.as_mut() {
                        l.error = Some(msg);
                    }
                }
            }
        } else {
            push_local_sidebar_toast(this, "Daemon bridge is not connected yet; session open queued.".into(), "warning");
        }
    }
    if track_pending {
        PENDING_OPENED_SESSION_PATHS.with(|p| {
            p.borrow_mut().push((path_trim, std::time::Instant::now()));
        });
    }
    this.sidebar_menu = None;
    cx.notify();
    cx.refresh_windows();
}

#[derive(Clone, Debug)]
pub struct OptimisticSavedOpenNotice {
    pub path: String,
    pub name: String,
    pub started_at: std::time::Instant,
    pub error: Option<String>,
}

thread_local! {
    static OPTIMISTIC_SAVED_OPEN_NOTICE: RefCell<Option<OptimisticSavedOpenNotice>> = const { RefCell::new(None) };
    static SHOW_DAEMON_BADGES: Cell<bool> = const { Cell::new(false) };
}

/// Host pump hook: returns (and clears) the pending loading notice for a saved session that
/// is not yet present in `app.sessions`. Used to render a loading pane or overlay without blocking.
#[allow(dead_code)]
pub fn take_optimistic_saved_open_notice() -> Option<OptimisticSavedOpenNotice> {
    OPTIMISTIC_SAVED_OPEN_NOTICE.with(|n| n.borrow_mut().take())
}

/// Current (non-clearing) optimistic notice for UI rendering.
pub fn optimistic_saved_open_notice() -> Option<OptimisticSavedOpenNotice> {
    OPTIMISTIC_SAVED_OPEN_NOTICE.with(|n| n.borrow().clone())
}

pub fn clear_optimistic_saved_open_notice() {
    OPTIMISTIC_SAVED_OPEN_NOTICE.with(|n| *n.borrow_mut() = None);
}

fn open_saved_session_path(this: &mut PrimeAgentApp, path: &str, cx: &mut Context<PrimeAgentApp>) {
    open_saved_session_path_with_split(this, path, false, cx);
}

/// Retry waking a saved session from the loading view (clears any error and restarts open flow).
pub fn retry_open_saved_session(this: &mut PrimeAgentApp, path: &str, cx: &mut Context<PrimeAgentApp>) {
    if path.trim().is_empty() {
        return;
    }
    open_saved_session_path_with_split(this, path, false, cx);
}

/// Click handler for sessions already in `app.sessions` (active or inactive).
/// Same-frame optimistic highlight + main-pane switch + loading placeholder, async wake in background.
#[allow(dead_code)]
pub fn click_session_optimistic(app: &mut PrimeAgentApp, idx: usize, cx: &mut Context<PrimeAgentApp>) {
    click_session_optimistic_with(app, idx, false, cx);
}

pub fn click_session_optimistic_with(app: &mut PrimeAgentApp, idx: usize, split: bool, cx: &mut Context<PrimeAgentApp>) {
    if idx >= app.sessions.len() {
        return;
    }
    let name = display_live_session_title(&app.sessions[idx].name, &app.sessions[idx].summary);
    let status_inactive = matches!(app.sessions[idx].status, AgentStatus::Inactive);
    let sid = app.session_id_for_agent(idx);
    let session_file = sid.as_deref().and_then(|s| app.bridge.as_ref().and_then(|b| b.session_file_for_id(s)));

    // 0ms visual reaction: highlight row + bind main pane immediately.
    let sel_key = session_file.clone().or_else(|| sid.clone()).unwrap_or_else(|| format!("idx:{}", idx));
    crate::components::session_manager_modal::set_optimistic_sidebar_selected(Some(sel_key));
    crate::components::session_manager_modal::set_optimistic_switch_agent(Some(idx));
    clear_optimistic_saved_notice_internal();
    clear_optimistic_saved_notice_internal();

    if split {
        app.open_agent_beside(idx, cx);
    } else {
        app.open_session_in_main_pane(idx, cx);
    }
    // Show waking placeholder immediately for inactive sessions or sessions without loaded history yet.
    if status_inactive || app.sessions.get(idx).map(|s| s.blocks.is_empty()).unwrap_or(false) {
        app.begin_session_loading(idx, name, sid.clone(), session_file.clone());
    } else if app.session_loading.as_ref().map(|l| l.error.is_some()).unwrap_or(false) {
        // Navigating to an already-loaded active session clears any prior failed-open error overlay.
        app.session_loading = None;
    }

    // Background wake: send session.open when session is inactive or unsynced so daemon ensures session live.
    if status_inactive || app.sessions.get(idx).map(|s| s.blocks.is_empty()).unwrap_or(false) {
        if let Some(b) = app.bridge.as_ref().filter(|b| b.current_state().is_connected()) {
            let mut params = serde_json::json!({ "setPrimary": !split });
            if let Some(sf) = session_file.clone().filter(|s| !s.is_empty()) {
                params["sessionPath"] = serde_json::json!(sf);
                if let Some(meta) = find_saved_item_by_path(&sf) {
                    if !meta.cwd.trim().is_empty() {
                        params["cwd"] = serde_json::json!(meta.cwd);
                    }
                }
            }
            if let Some(sid_v) = sid.clone().filter(|s| !s.is_empty()) {
                params["activeSessionId"] = serde_json::json!(sid_v.clone());
                params["sessionId"] = serde_json::json!(sid_v.clone());
                // Also request history directly for this sid so existing attached child loads immediately.
                b.send_rpc_tracked("session.history", serde_json::json!({ "sessionId": sid_v }), Some(format!("history:{}", sid_v)));
            }
            b.send_rpc_tracked("session.open", params, Some("sidebar.session.open".to_string()));
            if let Some(sf) = session_file {
                PENDING_OPENED_SESSION_PATHS.with(|p| p.borrow_mut().push((sf, std::time::Instant::now())));
            }
        }
    }
    cx.notify();
    cx.refresh_windows();
}

fn clear_optimistic_saved_notice_internal() {
    OPTIMISTIC_SAVED_OPEN_NOTICE.with(|n| *n.borrow_mut() = None);
}

fn build_session_target_for_agent(app: &PrimeAgentApp, idx: usize) -> crate::components::session_manager_modal::SessionTargetInfo {
    let sid = app.session_id_for_agent(idx);
    let sp = sid.as_deref().and_then(|s| app.bridge.as_ref().and_then(|b| b.session_file_for_id(s)));
    let saved_meta = sp.as_deref().and_then(find_saved_item_by_path);
    let daemon_label = saved_meta.as_ref().and_then(|m| m.daemon_label.clone())
        .or_else(|| daemon_label_for_session_sid(app, &sid));
    crate::components::session_manager_modal::SessionTargetInfo {
        session_path: sp,
        session_id: sid,
        name: app
            .sessions
            .get(idx)
            .map(|s| display_live_session_title(&s.name, &s.summary))
            .unwrap_or_default(),
        cwd: app.sessions.get(idx).map(|s| s.cwd.clone()).unwrap_or_default(),
        model: app.sessions.get(idx).map(|s| s.model.clone()).unwrap_or_default(),
        daemon_label,
        is_active: app.sessions.get(idx).map(|s| !matches!(s.status, AgentStatus::Inactive)).unwrap_or(false),
        preview_message: app
            .sessions
            .get(idx)
            .map(|s| sanitize_preview_subtitle(&s.summary))
            .filter(|s| !s.is_empty()),
    }
}

fn daemon_label_for_session_sid(app: &PrimeAgentApp, sid: &Option<String>) -> Option<String> {
    let sid = sid.as_ref()?;
    let cache = app.bridge.as_ref()?.session_list_cache.lock().ok()?;
    let v = cache.get(sid)?;
    v.get("daemonLabel").and_then(|x| x.as_str()).map(|s| s.to_string())
}

fn open_session_manager_for_agent(
    app: &mut PrimeAgentApp,
    idx: usize,
    mode: crate::components::session_manager_modal::SessionManagerOpenMode,
    cx: &mut Context<PrimeAgentApp>,
) {
    let target = build_session_target_for_agent(app, idx);
    crate::components::session_manager_modal::open_session_manager(target, mode, cx);
    app.sidebar_menu = None;
    cx.notify();
    cx.refresh_windows();
}

fn open_session_manager_for_saved(
    app: &mut PrimeAgentApp,
    path: &str,
    mode: crate::components::session_manager_modal::SessionManagerOpenMode,
    cx: &mut Context<PrimeAgentApp>,
) {
    open_session_manager_for_path_only(path, mode, app, cx);
}

fn open_session_manager_for_path_only(
    path: &str,
    mode: crate::components::session_manager_modal::SessionManagerOpenMode,
    app: &mut PrimeAgentApp,
    cx: &mut Context<PrimeAgentApp>,
) {
    let saved = find_saved_item_by_path(path);
    let target = crate::components::session_manager_modal::SessionTargetInfo {
        session_path: Some(path.to_string()),
        session_id: saved.as_ref().map(|s| s.id.clone()).filter(|s| !s.is_empty()),
        name: saved
            .as_ref()
            .map(|s| display_saved_session_title(&s.name, &s.summary))
            .unwrap_or_else(|| "Saved session".to_string()),
        cwd: saved.as_ref().map(|s| s.cwd.clone()).unwrap_or_default(),
        model: saved.as_ref().map(|s| s.model.clone()).unwrap_or_default(),
        daemon_label: saved.as_ref().and_then(|s| s.daemon_label.clone()),
        is_active: false,
        preview_message: saved
            .as_ref()
            .map(|s| sanitize_preview_subtitle(&s.summary))
            .filter(|s| !s.is_empty()),
    };
    crate::components::session_manager_modal::open_session_manager(target, mode, cx);
    app.sidebar_menu = None;
    cx.notify();
    cx.refresh_windows();
}

/// Optimistically update a saved session's display name in the local cache so sidebar
/// rows reflect the rename immediately without waiting for the 15s saved-sessions TTL.
pub fn update_saved_session_name_optimistic(path: &str, name: &str) {
    if norm_path_key(path).is_empty() {
        return;
    }
    let mut updated = false;
    SAVED_SESSIONS_CACHE.with(|c| {
        let mut g = c.borrow_mut();
        for it in &mut g.items {
            if path_keys_match(&it.path, path) {
                let clean_name = display_saved_session_title(name, &it.summary);
                let explicit = !is_placeholder_session_text(name);
                if it.name != clean_name || it.has_explicit_name != explicit {
                    it.name = clean_name;
                    it.has_explicit_name = explicit;
                    updated = true;
                }
            }
        }
    });
    if updated {
        SAVED_CACHE_DIRTY.with(|d| d.set(true));
    }
}

/// Mark a saved session hidden/removed locally after optimistic delete confirmation.
pub fn mark_saved_session_deleted_optimistic(path: &str) {
    SAVED_SESSIONS_CACHE.with(|c| {
        let mut g = c.borrow_mut();
        g.items.retain(|it| !path_keys_match(&it.path, path));
    });
    SAVED_CACHE_DIRTY.with(|d| d.set(true));
    crate::components::session_manager_modal::set_optimistic_sidebar_selected(None);
}

/// Host pump helper to re-add a saved row if `session.delete_saved` RPC fails (rollback).
pub fn rollback_saved_session_delete(item_json: &serde_json::Value) {
    let restored = parse_saved_sessions_from_value(&serde_json::json!([item_json]));
    if !restored.is_empty() {
        SAVED_SESSIONS_CACHE.with(|c| {
            let mut g = c.borrow_mut();
            for it in restored {
                if !g.items.iter().any(|x| path_keys_match(&x.path, &it.path)) {
                    g.items.push(it);
                }
            }
        });
    }
}

/// Open the sidebar search box and focus its input (usable from global shortcuts).
pub fn open_and_focus_search(app: &mut PrimeAgentApp, window: &mut Window, cx: &mut Context<PrimeAgentApp>) {
    with_view(|v| v.filter_open = true);
    if !app.sidebar_open {
        app.sidebar_open = true;
    }
    let ent = ensure_filter_input_with_window(window, cx);
    ent.update(cx, |s, cx_in| {
        s.focus(window, cx_in);
    });
    window.refresh();
    cx.notify();
}

/// Whether the sidebar session filter box is expanded (test hook).
#[allow(dead_code)]
pub fn sidebar_filter_open_for_test() -> bool {
    read_view(|v| v.filter_open)
}

fn placeholders_for_view(
    app: &PrimeAgentApp,
) -> Vec<crate::workspace_placeholder::PendingWorkspacePlaceholder> {
    // Note: do NOT drop placeholders that share cwd with an older baseline session; the
    // orchestrator's reconcile_with_timeout (which tracks baseline session ids) owns removal.
    app.pending_workspaces.items.iter().cloned().map(|mut p| {
        if p.status != "creating" && p.status != "failed" {
            p.status = "creating".to_string();
        }
        p
    }).collect()
}

#[allow(dead_code)]
fn build_flat_rows(
    app: &PrimeAgentApp,
    labels: &HashMap<String, String>,
    query: &str,
    status_label: &Option<String>,
    v_collapsed: &HashSet<String>,
    subagent_overrides: &HashMap<String, bool>,
) -> Vec<FlatRow> {
    build_flat_rows_with_saved(app, labels, query, status_label, v_collapsed, subagent_overrides, None)
}

#[allow(clippy::too_many_arguments)]
fn build_flat_rows_with_saved(
    app: &PrimeAgentApp,
    labels: &HashMap<String, String>,
    query: &str,
    status_label: &Option<String>,
    v_collapsed: &HashSet<String>,
    subagent_overrides: &HashMap<String, bool>,
    cached_saved: Option<&[SavedSessionItem]>,
) -> Vec<FlatRow> {
    let (active_paths, active_ids) = active_session_identity(app);
    let owned_saved;
    let all_saved: &[SavedSessionItem] = match cached_saved {
        Some(slice) => slice,
        None => {
            owned_saved = SAVED_SESSIONS_CACHE.with(|c| c.borrow().items.clone());
            &owned_saved
        }
    };
    let q_lower = query.trim().to_lowercase();
    let filtering = !q_lower.is_empty();
    let status_filter = parse_status_filter(status_label);
    let status_active = status_filter.is_some();
    let saved_matches_status = !status_active || matches!(status_filter, Some(AgentStatus::Inactive));

    let active_parent_refs = active_session_parent_refs(app);
    let inactive_saved = if saved_matches_status {
        merge_inactive_saved_sessions_with_preserved_parents(
            all_saved,
            &active_paths,
            &active_ids,
            &active_parent_refs,
        )
    } else {
        Vec::new()
    };
    let placeholders = placeholders_for_view(app);

    let active_file_by_idx: Vec<String> = (0..app.sessions.len())
        .map(|i| {
            app.session_id_for_agent(i)
                .and_then(|sid| app.bridge.as_ref().and_then(|b| b.session_file_for_id(&sid)))
                .unwrap_or_default()
        })
        .collect();

    let hidden_active = hidden_set(app);
    let (active_root_of, is_active_root) = compute_active_roots(app, &hidden_active);
    let (active_by_path, active_by_id, active_by_unique_uuid) =
        build_active_parent_maps(app, &active_file_by_idx, &hidden_active);

    // Build global parent links across inactive saved sessions (canonical path -> lexical path ->
    // parent_session_id -> unique filename UUID), then resolve active attachment and cycle roots.
    let n_inactive = inactive_saved.len();
    let saved_parent = build_saved_parent_links(&inactive_saved);

    // S-01: Match saved sessions without a saved parent against active parents (symlink-safe + UUID fallback).
    let mut direct_active_parent: Vec<Option<usize>> = vec![None; n_inactive];
    for i in 0..n_inactive {
        if saved_parent[i].is_some() {
            continue;
        }
        let ppath = inactive_saved[i].parent_session_path.trim();
        let pid = inactive_saved[i].parent_session_id.trim();
        let parent_active_idx = resolve_parent_index(
            ppath,
            pid,
            &active_by_path,
            &active_by_id,
            &active_by_unique_uuid,
        );
        if let Some(pi) = parent_active_idx {
            if pi < app.sessions.len() && !hidden_active.contains(&pi) {
                direct_active_parent[i] = Some(pi);
            }
        }
    }

    let ownership = compute_saved_ownership(
        n_inactive,
        &saved_parent,
        &direct_active_parent,
        &active_root_of,
        app.sessions.len(),
    );
    let attached_saved_children = ownership.attached_saved_children;
    let attached_saved_root_active = ownership.attached_saved_root_active;
    let saved_owner_root = ownership.saved_owner_root;
    let is_saved_root = ownership.is_saved_root;
    let is_saved_cycle_root = ownership.is_saved_cycle_root;

    // Build acyclic parent -> children forest (breaking cycle back-edges into chosen cycle roots).
    let mut all_saved_children_map: Vec<Vec<usize>> = vec![Vec::new(); n_inactive];
    for (i, parent) in saved_parent.iter().enumerate() {
        if let Some(pi) = *parent {
            if !is_saved_cycle_root[i] {
                all_saved_children_map[pi].push(i);
            }
        }
    }

    let mut saved_subtree_query_match = vec![!filtering; n_inactive];
    if filtering && n_inactive > 0 {
        let self_q: Vec<bool> = inactive_saved
            .iter()
            .map(|it| saved_item_matches_query(it, &q_lower))
            .collect();
        let mut s_state = vec![0u8; n_inactive];
        // Start from true/cycle roots first so cycle representatives always receive full subtree matches.
        let mut visit_order: Vec<usize> = (0..n_inactive)
            .filter(|&i| is_saved_root[i] || direct_active_parent[i].is_some())
            .collect();
        for i in 0..n_inactive {
            if !is_saved_root[i] && direct_active_parent[i].is_none() {
                visit_order.push(i);
            }
        }
        for r in visit_order {
            if s_state[r] == 2 {
                continue;
            }
            let mut st: Vec<(usize, bool)> = vec![(r, false)];
            while let Some((node, leaving)) = st.pop() {
                if leaving {
                    let mut qm = self_q[node];
                    for &c in &all_saved_children_map[node] {
                        qm = qm || saved_subtree_query_match[c];
                    }
                    saved_subtree_query_match[node] = qm;
                    s_state[node] = 2;
                } else if s_state[node] == 0 {
                    s_state[node] = 1;
                    st.push((node, true));
                    for &c in all_saved_children_map[node].iter().rev() {
                        if s_state[c] == 0 {
                            st.push((c, false));
                        }
                    }
                }
            }
        }
    }

    let projects = collect_projects_with_ownership(
        app,
        labels,
        &inactive_saved,
        &placeholders,
        &hidden_active,
        &active_root_of,
        &is_active_root,
        &attached_saved_root_active,
        &saved_owner_root,
    );

    let topo = TopologyIndex::build(
        app,
        &q_lower,
        &status_filter,
        subagent_overrides,
        &active_file_by_idx,
        &is_active_root,
        &attached_saved_children,
        &saved_subtree_query_match,
        saved_matches_status,
    );

    let mut out = Vec::new();
    if projects.is_empty() {
        let msg = if app.sessions.is_empty() && inactive_saved.is_empty() {
            if app.bridge_connected || app.bridge.as_ref().map(|b| b.current_state().is_connected()).unwrap_or(false) {
                "Loading sessions..."
            } else {
                "No sessions yet"
            }
        } else {
            "All sessions hidden"
        };
        out.push(FlatRow::EmptyRow { message: msg.into() });
        return out;
    }

    let mut visited_saved_global = vec![false; n_inactive];
    let mut matched_any_project = false;
    for proj in &projects {
        // Standalone saved roots (and deterministic disconnected-cycle roots) owned by this project.
        // Saved children whose parent is in another workspace remain nested under their parent and
        // never appear here or create a phantom workspace.
        let proj_saved_roots: Vec<usize> = (0..n_inactive)
            .filter(|&i| {
                attached_saved_root_active[i].is_none()
                    && is_saved_root[i]
                    && workspace_key_of(&inactive_saved[i].cwd) == proj.key
                    && (!filtering || saved_subtree_query_match[i])
            })
            .collect();

        let proj_placeholders: Vec<_> = placeholders
            .iter()
            .filter(|ph| workspace_key_of(&ph.cwd) == proj.key)
            .cloned()
            .collect();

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

        if (filtering || status_active) && filtered_roots.is_empty() && proj_saved_roots.is_empty() {
            continue;
        }
        matched_any_project = true;

        let mut body_rows: Vec<FlatRow> = Vec::new();
        let mut emitted_global = vec![false; app.sessions.len()];
        if !effective_collapsed {
            // 1. Placeholder rows at the very top of the project group.
            for ph in &proj_placeholders {
                let reason = app.pending_workspaces.failure_reason(&ph.key).map(str::to_string);
                body_rows.push(FlatRow::PlaceholderRow {
                    key: ph.key.clone(),
                    cwd: ph.cwd.clone(),
                    label: ph.display_label().to_string(),
                    context_label: ph.context_label().to_string(),
                    failed: ph.is_failed(),
                    failure_reason: reason,
                });
            }

            // 2. Active session tree rows (with attached completed/saved subagents nested directly beneath them).
            let n_roots = filtered_roots.len();
            for (pos, r_idx) in filtered_roots.iter().copied().enumerate() {
                topo.push_active_subtree(
                    &mut body_rows,
                    r_idx,
                    pos + 1 == n_roots,
                    n_roots,
                    &mut emitted_global,
                    filtering,
                    &inactive_saved,
                    &all_saved_children_map,
                    &saved_subtree_query_match,
                    &attached_saved_children,
                    subagent_overrides,
                    &mut visited_saved_global,
                );
            }

            // 3. Standalone inactive historical saved sessions belonging to this project.
            if !proj_saved_roots.is_empty() {
                let n_sroots = proj_saved_roots.len();
                for (pos, r_i) in proj_saved_roots.iter().copied().enumerate() {
                    push_saved_subtree_filtered(
                        &mut body_rows,
                        &inactive_saved,
                        &all_saved_children_map,
                        &saved_subtree_query_match,
                        r_i,
                        pos + 1 == n_sroots,
                        n_sroots,
                        0,
                        Vec::new(),
                        false,
                        subagent_overrides,
                        filtering,
                        &mut visited_saved_global,
                    );
                }
            }

            // Defensive fallback: recover any unvisited node owned by this project that was not
            // hidden beneath a collapsed ancestor (collapsed descendants are marked visited).
            let leftover: Vec<usize> = (0..n_inactive)
                .filter(|&i| {
                    !visited_saved_global[i]
                        && attached_saved_root_active[i].is_none()
                        && saved_owner_root[i]
                            .map(|sr| workspace_key_of(&inactive_saved[sr].cwd) == proj.key)
                            .unwrap_or(false)
                        && (!filtering || saved_subtree_query_match[i])
                })
                .collect();
            let n_left = leftover.len();
            for (pos, li) in leftover.into_iter().enumerate() {
                push_saved_subtree_filtered(
                    &mut body_rows,
                    &inactive_saved,
                    &all_saved_children_map,
                    &saved_subtree_query_match,
                    li,
                    pos + 1 == n_left,
                    n_left,
                    0,
                    Vec::new(),
                    false,
                    subagent_overrides,
                    filtering,
                    &mut visited_saved_global,
                );
            }
        }

        let visible_session_rows = body_rows
            .iter()
            .filter(|r| matches!(r, FlatRow::AgentRow { .. } | FlatRow::SavedChildRow { .. }))
            .count();
        let total_in_proj = proj.total_sessions;
        let (count_visible, count_total) = if filtering || status_active {
            (visible_session_rows, total_in_proj.max(visible_session_rows))
        } else {
            (total_in_proj, total_in_proj)
        };

        out.push(FlatRow::ProjectHeader {
            key: proj.key.clone(),
            label: proj.label.clone(),
            collapsed: effective_collapsed,
            count_visible,
            count_total,
        });
        out.extend(body_rows);
    }

    if !matched_any_project {
        out.push(FlatRow::EmptyRow {
            message: if filtering {
                "No matching sessions".to_string()
            } else if app.sessions.is_empty() {
                "No sessions yet".into()
            } else {
                "No visible sessions".into()
            },
        });
    }

    out
}

/// Iteratively mark all reachable descendants of `start_children` in `visited` (cycle-safe).
/// Called when a parent node is collapsed so hidden descendants are never misclassified as
/// unreachable cycles and flattened to the project root.
fn mark_saved_subtree_visited(
    start_children: &[usize],
    children_map: &[Vec<usize>],
    visited: &mut [bool],
) {
    let mut stack: Vec<usize> = start_children.to_vec();
    while let Some(node) = stack.pop() {
        if node >= visited.len() || visited[node] {
            continue;
        }
        visited[node] = true;
        if let Some(kids) = children_map.get(node) {
            for &ch in kids {
                if ch < visited.len() && !visited[ch] {
                    stack.push(ch);
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn push_saved_subtree_filtered(
    out: &mut Vec<FlatRow>,
    items: &[SavedSessionItem],
    children_map: &[Vec<usize>],
    subtree_query_match: &[bool],
    idx: usize,
    is_last: bool,
    peer_count: usize,
    depth: usize,
    anc: Vec<bool>,
    show_elbow: bool,
    overrides: &HashMap<String, bool>,
    filtering: bool,
    visited: &mut [bool],
) {
    // Stack frame: (idx, depth, anc, is_last, peer_count, show_elbow)
    let mut stack = vec![(idx, depth, anc, is_last, peer_count, show_elbow)];
    while let Some((cur, d, anc_flags, last_sib, peers, elbow)) = stack.pop() {
        if cur >= items.len() || visited[cur] {
            continue;
        }
        if filtering && !subtree_query_match.get(cur).copied().unwrap_or(false) {
            continue;
        }
        visited[cur] = true;
        let item = &items[cur];
        let node_key = format!("saved:{}", norm_path_key(&item.path));
        let unvisited_children: Vec<usize> = children_map[cur]
            .iter()
            .copied()
            .filter(|&c| c < items.len() && !visited[c])
            .collect();
        let visible_children: Vec<usize> = unvisited_children
            .iter()
            .copied()
            .filter(|&c| !filtering || subtree_query_match.get(c).copied().unwrap_or(false))
            .collect();
        let all_child_count = unvisited_children.len();
        let vis_count = visible_children.len();
        let expanded = is_subagent_group_expanded(overrides.get(&node_key).copied(), all_child_count, filtering);
        out.push(FlatRow::SavedChildRow {
            node_key: node_key.clone(),
            item: item.clone(),
            depth: d.min(MAX_INDENT_DEPTH),
            is_last_sibling: last_sib,
            ancestor_last_flags: anc_flags.clone(),
            show_elbow: elbow,
            peer_count: peers,
            has_children: all_child_count > 0,
            children_expanded: expanded,
            hidden_child_count: if expanded { 0 } else { if filtering { vis_count } else { all_child_count } },
        });
        if !expanded {
            mark_saved_subtree_visited(&unvisited_children, children_map, visited);
            continue;
        }
        if vis_count == 0 {
            continue;
        }
        let child_anc = extend_ancestor_flags(&anc_flags, d, last_sib);
        let total = vis_count;
        for (pos, ch) in visible_children.into_iter().enumerate().rev() {
            stack.push((ch, d + 1, child_anc.clone(), pos + 1 == total, total, true));
        }
    }
}

// ---------------------------------------------------------------------------
// Input entities & inline rename lifecycle
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Input entities & inline rename lifecycle
// ---------------------------------------------------------------------------

fn build_filter_input_entity(window: &mut Window, cx: &mut gpui_kit::App) -> Entity<InputState> {
    let ent = cx.new(|cx| InputState::new(window, cx).placeholder("Filter sessions..."));
    cx.subscribe(&ent, |emitter, event: &InputEvent, cx| {
        if matches!(event, InputEvent::Change) {
            let q = emitter.read(cx).value().to_string();
            with_view(|v| v.search_query = q);
            cx.refresh_windows();
        }
    })
    .detach();
    with_view(|v| v.filter_input = Some(ent.clone()));
    ent
}

fn ensure_filter_input_with_window(window: &mut Window, cx: &mut gpui_kit::App) -> Entity<InputState> {
    if let Some(e) = read_view(|v| v.filter_input.clone()) {
        return e;
    }
    build_filter_input_entity(window, cx)
}

fn ensure_filter_input(cx: &mut Context<PrimeAgentApp>) -> Option<Entity<InputState>> {
    if let Some(e) = read_view(|v| v.filter_input.clone()) {
        return Some(e);
    }
    // Outside active window dispatch, cx.windows() is populated. Inside event handlers
    // use ensure_filter_input_with_window because GPUI temporarily removes the window
    // being updated from `App::windows()`.
    for h in cx.windows() {
        if let Ok(ent) = h.update(cx, |_v, window, cx_app| {
            build_filter_input_entity(window, cx_app)
        }) {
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

fn is_menu_separator_after(item_id: &str) -> bool {
    matches!(item_id, "open-beside" | "sm-details" | "s-open-split" | "s-details")
}

fn menu_divider_count(key: &str) -> usize {
    if key.starts_with("agent:") { 2 } else if key.starts_with("saved:") { 2 } else { 0 }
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
    let mouse_x = if mouse_x.is_finite() { mouse_x } else { MENU_MARGIN };
    let mouse_y = if mouse_y.is_finite() { mouse_y } else { MENU_MIN_TOP };
    let menu_w = if menu_w.is_finite() { menu_w.max(0.0) } else { 0.0 };
    let menu_h = if menu_h.is_finite() { menu_h.max(0.0) } else { 0.0 };
    let win_w = if window_w.is_finite() { window_w.max(1.0) } else { 1.0 };
    let win_h = if window_h.is_finite() { window_h.max(1.0) } else { 1.0 };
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

fn record_menu_viewport(w: &Window) {
    let vp = w.viewport_size();
    let (vw, vh) = (f32::from(vp.width), f32::from(vp.height));
    if vw > 1.0 && vh > 1.0 {
        MENU_WINDOW_GEOM.with(|g| g.set((vw, vh)));
    }
}

fn resolve_menu_viewport(app: &PrimeAgentApp) -> (f32, f32) {
    let (gw, gh) = MENU_WINDOW_GEOM.with(|g| g.get());
    if gw > 1.0 && gh > 1.0 {
        return (gw, gh);
    }
    if app.last_vp_w > 1.0 && app.last_vp_h > 1.0 {
        return (app.last_vp_w, app.last_vp_h);
    }
    (1440.0, 900.0)
}

fn open_context_menu(
    this: &mut PrimeAgentApp,
    key: String,
    ev: &MouseDownEvent,
    w: &mut Window,
    cx: &mut Context<PrimeAgentApp>,
) {
    record_menu_viewport(w);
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
        .debug_selector(|| "sb-new-session-btn".to_string())
        .flex_1()
        .w_full()
        .min_w_0()
        .h(px(30.))
        .px(px(9.))
        .rounded(px(5.))
        .bg(with_alpha(accent_fg, 0.12))
        .border_1()
        .border_color(with_alpha(accent_fg, 0.26))
        .hover(move |s| s.bg(with_alpha(accent_fg, 0.2)))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .gap_1p5()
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
                .text_size(px(11.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(text_primary)
                .whitespace_nowrap().child("New session"),
        );

    let filter_input_for_clear = filter_input.clone();
    let search_btn = div()
        .id("sb-filter-toggle-btn")
        .debug_selector(|| "sb-filter-toggle-btn".to_string())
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
        .on_click(cx.listener(move |this, _ev, w, cx| {
            // Do not stop propagation on mouse_down: GPUI's click recognizer registers
            // pending_mouse_down in a bubble-phase listener and never fires on_click if
            // propagation is stopped beforehand. Stop it on click instead.
            cx.stop_propagation();
            let now_open = with_view(|v| {
                v.filter_open = !v.filter_open;
                if !v.filter_open {
                    v.search_query.clear();
                }
                v.filter_open
            });
            if now_open {
                let ent = ensure_filter_input_with_window(w, cx);
                ent.update(cx, |s, cx_in| {
                    s.focus(w, cx_in);
                });
            } else if let Some(ent) = filter_input_for_clear.clone() {
                ent.update(cx, |s, cx_in| {
                    s.set_value("", w, cx_in);
                });
            }
            this.sidebar_menu = None;
            cx.notify();
        }))
        .tooltip(tip_fn("Filter sessions (Cmd/Ctrl+Shift+F)".to_string()))
        .child(icon(
            "search",
            13.,
            if search_active { accent_fg } else { text_muted },
        ));

    let ws_hover_bg = p.c(&p.bg_hover);
    let ws_text = p.c(&p.text_primary);
    let ws_btn = div()
        .id("sidebar-workspaces-btn")
        .debug_selector(|| "sidebar-workspaces-btn".to_string())
        .cursor_pointer()
        .flex_1()
        .w_full()
        .min_w_0()
        .h(px(30.))
        .px_2p5()
        .rounded(px(5.))
        .border_1().border_color(p.c(&p.border_strong))
        .bg(p.c(&p.bg_card))
        .hover(move |s| s.bg(ws_hover_bg))
        .flex().items_center().justify_center().gap_1p5()
        .tooltip(|w, cx| gpui_kit::component::tooltip::Tooltip::new("Workspaces (open, create, clone, recent)").build(w, cx))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| { cx.stop_propagation(); })
        .on_click(cx.listener(|_this, _ev, _w, cx| {
            crate::components::workspace_picker::toggle_workspace_picker(cx);
            cx.notify();
        }))
        .child(icon("folder", 12.5, accent_fg))
        .child(div().text_size(px(11.)).text_color(ws_text).whitespace_nowrap().truncate().child("Workspaces"));

    use crate::components::sidebar_prefs::{self, SidebarMetric};
    let cur_metric = sidebar_prefs::metric();
    let metric_menu_open_now = read_view(|v| v.metric_menu_open);
    let metric_btn = div()
        .id("sb-metric-switch-btn")
        .w(px(30.))
        .h(px(30.))
        .rounded(px(5.))
        .border_1()
        .border_color(if metric_menu_open_now { accent_fg } else { border })
        .bg(if metric_menu_open_now { with_alpha(accent_fg, 0.14) } else { p.c(&p.bg_card) })
        .hover(move |s| s.bg(hover_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .flex_shrink_0()
        .on_click(cx.listener(|this, _ev, w, cx| {
            cx.stop_propagation();
            record_menu_viewport(w);
            let next = sidebar_prefs::cycle_metric();
            with_view(|v| v.metric_menu_open = false);
            this.sidebar_menu = None;
            let _ = next;
            cx.notify();
            cx.refresh_windows();
        }))
        .on_mouse_down(MouseButton::Right, cx.listener(|this, ev: &MouseDownEvent, w, cx| {
            cx.stop_propagation();
            record_menu_viewport(w);
            let mx: f32 = f32::from(ev.position.x) - METRIC_MENU_WIDTH + 20.0;
            let my: f32 = f32::from(ev.position.y) + 8.0;
            with_view(|v| {
                v.metric_menu_open = !v.metric_menu_open;
                v.metric_menu_pos = (mx.max(4.0), my.max(38.0));
            });
            this.sidebar_menu = None;
            cx.notify();
        }))
        .child(icon(cur_metric.icon(), 12.5, if metric_menu_open_now { accent_fg } else { text_muted }))
        .tooltip(tip_fn(format!(
            "Metric: {} ({}) - {}. Click to cycle, right-click for menu",
            cur_metric.label(),
            cur_metric.short_label(),
            cur_metric.description()
        )));

    let _ = SidebarMetric::Context;
    // Compact two-row header: New session + search on row 1, Workspaces + interactive metric pill on row 2.
    let new_btn_row1 = div()
        .flex_1()
        .min_w_0()
        .child(new_btn);

    let row1 = div()
        .w_full()
        .px(px(10.))
        .pt(px(8.)).pb(px(4.))
        .flex().flex_row().items_center().gap(px(6.)).flex_shrink_0()
        .child(new_btn_row1)
        .child(search_btn);

    let row2 = div()
        .w_full().px(px(10.)).pb(px(6.)).flex().flex_row().items_center().gap(px(6.)).flex_shrink_0()
        .child(div().flex_1().min_w_0().flex().child(ws_btn))
        .child(metric_btn);

    let mut wrap = div()
        .w_full().flex().flex_col().flex_shrink_0()
        .border_b_1().border_color(border)
        .child(row1)
        .child(row2);

    if filter_open || query_nonempty {
        if let Some(ent) = filter_input {
            wrap = wrap.child(
                div()
                    .debug_selector(|| "sidebar-filter-input-box".to_string())
                    .w_full().px(px(10.)).pb(px(9.)).flex_shrink_0().child(
                    Input::new(&ent)
                        .xsmall().h(px(26.)).w_full().appearance(true).bordered(true).cleanable(true)
                        .bg(input_bg).text_size(px(11.))
                        .prefix(icon("search", 11., text_muted)),
                ),
            );
        }
    }

    wrap
}


fn render_metric_menu_overlay(app: &PrimeAgentApp, p: &ThemePalette, cx: &mut Context<PrimeAgentApp>) -> Option<AnyElement> {
    use crate::components::sidebar_prefs::{self, SidebarMetric};
    let (open, (mx, my)) = read_view(|v| (v.metric_menu_open, v.metric_menu_pos));
    if !open {
        return None;
    }
    let cur = sidebar_prefs::metric();
    let (win_w, win_h) = resolve_menu_viewport(app);
    let panel_h = 4.0 * (MENU_ITEM_H + 1.0) + 38.0 + 10.0;
    let cx_pos = mx.clamp(MENU_MARGIN, (win_w - METRIC_MENU_WIDTH - MENU_MARGIN).max(MENU_MARGIN));
    let cy_pos = my.clamp(MENU_MIN_TOP, (win_h - panel_h - MENU_MARGIN).max(MENU_MIN_TOP));

    let mut panel = div()
        .id("sb-metric-menu-panel")
        .w(px(METRIC_MENU_WIDTH))
        .p(px(5.))
        .rounded(px(7.))
        .bg(p.c(&p.bg_elevated))
        .border_1()
        .border_color(p.c(&p.border_strong))
        .shadow_lg()
        .flex()
        .flex_col()
        .gap(px(2.))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| { cx.stop_propagation(); })
        .on_mouse_down(MouseButton::Right, |_ev, _w, cx| { cx.stop_propagation(); })
        .child(
            div()
                .w_full()
                .h(px(28.))
                .px(px(8.))
                .flex()
                .items_center()
                .text_size(px(10.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(p.c(&p.text_muted))
                .child("Session row metric"),
        );

    for (i, m) in SidebarMetric::all().into_iter().enumerate() {
        let active = cur == m;
        let hover_bg = p.c(&p.bg_hover);
        let bg = if active { with_alpha(p.c(&p.accent), 0.12) } else { transparent_black() };
        let fg = if active { p.c(&p.accent) } else { p.c(&p.text_primary) };
        let m_copy = m;
        panel = panel.child(
            div()
                .id(SharedString::from(format!("sb-metric-menu-item-{}", i)))
                .w_full()
                .h(px(MENU_ITEM_H))
                .px(px(8.))
                .rounded(px(4.))
                .bg(bg)
                .hover(move |s| s.bg(hover_bg))
                .cursor_pointer()
                .flex()
                .items_center()
                .gap(px(8.))
                .on_mouse_down(MouseButton::Left, |_ev, _w, cx| { cx.stop_propagation(); })
                .tooltip(tip_fn(m.description().to_string()))
                .on_click(cx.listener(move |this, _ev, _w, cx| {
                    cx.stop_propagation();
                    sidebar_prefs::set_metric(m_copy);
                    with_view(|v| v.metric_menu_open = false);
                    this.sidebar_menu = None;
                    cx.notify();
                    cx.refresh_windows();
                }))
                .child(icon(m.icon(), 12., fg))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_size(px(11.5))
                        .text_color(fg)
                        .child(m.label()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(10.))
                        .text_color(p.c(&p.text_muted))
                        .child(match m {
                            SidebarMetric::Context => "34%",
                            SidebarMetric::Cost => "$0.12",
                            SidebarMetric::Age => "2h",
                            SidebarMetric::ModelShort => "model",
                        }),
                ),
        );
    }

    let backdrop = anchored()
        .position_mode(AnchoredPositionMode::Window)
        .anchor(Anchor::TopLeft)
        .position(point(px(0.), px(0.)))
        .child(
            div()
                .id("sb-metric-menu-backdrop")
                .w(px(win_w.max(20000.0)))
                .h(px(win_h.max(20000.0)))
                .on_mouse_down(MouseButton::Left, cx.listener(|_this, _ev, _w, cx| {
                    with_view(|v| v.metric_menu_open = false);
                    cx.notify();
                    cx.stop_propagation();
                }))
                .on_mouse_down(MouseButton::Right, cx.listener(|_this, _ev, _w, cx| {
                    with_view(|v| v.metric_menu_open = false);
                    cx.notify();
                    cx.stop_propagation();
                })),
        );
    let panel_anchored = anchored()
        .position_mode(AnchoredPositionMode::Window)
        .anchor(Anchor::TopLeft)
        .position(point(px(cx_pos), px(cy_pos)))
        .snap_to_window_with_margin(px(MENU_MARGIN))
        .child(panel);

    let overlay_root = div()
        .w(px(0.))
        .h(px(0.))
        .child(backdrop)
        .child(panel_anchored);
    Some(deferred(overlay_root).with_priority(MENU_PRIORITY + 2).into_any_element())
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
        .when(SHOW_DAEMON_BADGES.with(|b| b.get()), |d| {
            d.child(icon("layers", 10., text_faint).into_any_element())
        })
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
                let hline_w = (ox + width - elbow_x - 1.0).max(3.0);
                paint_hline(window, elbow_x, mid_y - 0.5, hline_w, elbow_color);
            }
        },
    )
    .w(px(width))
    .h(px(row_h))
    .flex_shrink_0()
    .into_any_element()
}


#[derive(Clone)]
struct RowPreviewInfo {
    title: String,
    subtitle: String,
    status_line: String,
    model_line: String,
    context_line: String,
    cwd: String,
    extra_line: String,
    inactive: bool,
}

fn rich_preview_tip_fn(info: RowPreviewInfo, p: &ThemePalette) -> impl Fn(&mut Window, &mut gpui_kit::App) -> gpui_kit::AnyView + 'static {
    let pal = p.clone();
    move |window, cx| {
        let bg = pal.c(&pal.bg_elevated);
        let border = pal.c(&pal.border_strong);
        let text_primary = pal.c(&pal.text_primary);
        let text_secondary = pal.c(&pal.text_secondary);
        let text_muted = pal.c(&pal.text_muted);
        let accent = pal.c(&pal.accent);
        let dot_color = if info.inactive { text_muted } else { accent };
        let info_c = info.clone();
        let pal_c = pal.clone();
        let build_card = move || -> gpui_kit::Div {
        div()
            .w(px(272.))
            .p(px(10.))
            .rounded(px(6.))
            .bg(bg)
            .border_1()
            .border_color(border)
            .flex()
            .flex_col()
            .gap(px(5.))
            .child(
                div()
                    .w_full()
                    .flex()
                    .items_start()
                    .gap(px(6.))
                    .child(
                        div()
                            .mt(px(5.))
                            .w(px(6.))
                            .h(px(6.))
                            .rounded_full()
                            .bg(dot_color)
                            .flex_shrink_0(),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_size(px(12.))
                            .font_weight(FontWeight::MEDIUM)
                            .text_color(text_primary)
                            .child(SharedString::from(info_c.title.clone())),
                    ),
            )
            .child(
                div()
                    .w_full()
                    .text_size(px(10.5))
                    .text_color(text_secondary)
                    .child(SharedString::from(info_c.status_line.clone())),
            )
            .child(
                div()
                    .w_full()
                    .text_size(px(10.5))
                    .text_color(text_secondary)
                    .child(SharedString::from(info_c.model_line.clone())),
            )
            .child(
                div()
                    .w_full()
                    .text_size(px(10.5))
                    .text_color(text_secondary)
                    .child(SharedString::from(info_c.context_line.clone())),
            )
            .when(!info_c.extra_line.is_empty(), |d| {
                d.child(
                    div()
                        .w_full()
                        .text_size(px(10.5))
                        .text_color(text_muted)
                        .child(SharedString::from(info_c.extra_line.clone())),
                )
            })
            .when(!info_c.subtitle.is_empty(), |d| {
                d.child(
                    div()
                        .w_full()
                        .max_h(px(64.))
                        .overflow_hidden()
                        .text_size(px(10.))
                        .text_color(text_muted)
                        .child(SharedString::from(info_c.subtitle.clone())),
                )
            })
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .pt(px(3.))
                    .border_t_1()
                    .border_color(pal_c.c(&pal_c.border_subtle))
                    .text_size(px(10.))
                    .text_color(text_muted)
                    .child(SharedString::from(info_c.cwd.clone())),
            )
        };
        Tooltip::element(move |_w, _cx| build_card()).build(window, cx)
    }
}

fn format_context_pct_metric(pct: Option<u32>) -> String {
    match pct {
        Some(v) => format!("{}%", v),
        None => "--%".to_string(),
    }
}

fn metric_label_for_active(s: &SessionMeta, m: crate::components::sidebar_prefs::SidebarMetric, focused_cost: Option<f64>) -> String {
    use crate::components::sidebar_prefs as prefs;
    match m {
        prefs::SidebarMetric::Context => format_context_pct_metric(s.ctx_percent),
        prefs::SidebarMetric::Cost => prefs::format_cost_label(s.cost.or(focused_cost)),
        prefs::SidebarMetric::Age => s.age_label.clone(),
        prefs::SidebarMetric::ModelShort => prefs::model_short_label(&s.model),
    }
}

fn metric_label_for_saved(item: &SavedSessionItem, m: crate::components::sidebar_prefs::SidebarMetric, _context_window_hint: Option<f64>) -> String {
    use crate::components::sidebar_prefs as prefs;
    match m {
        prefs::SidebarMetric::Context => format_context_pct_metric(item.context_percent),
        prefs::SidebarMetric::Cost => prefs::format_cost_label(item.cost),
        prefs::SidebarMetric::Age => prefs::age_label_from_timestamps(item.created_ms, item.modified_ms, false, prefs::now_epoch_ms()),
        prefs::SidebarMetric::ModelShort => prefs::model_short_label(&item.model),
    }
}

fn subagent_chevron_btn(
    parent_entity: &Entity<PrimeAgentApp>,
    key: String,
    expanded: bool,
    has_children: bool,
    p: &ThemePalette,
) -> AnyElement {
    let _ = parent_entity;
    if !has_children {
        return div().w(px(12.)).h(px(16.)).flex_shrink_0().into_any_element();
    }
    let accent = p.c(&p.accent);
    let muted = p.c(&p.text_muted);
    div()
        .id(SharedString::from(format!("sb-sub-toggle-{:016x}", stable_hash(&key))))
        .w(px(12.))
        .h(px(18.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(3.))
        .cursor_pointer()
        .hover(move |s| s.bg(with_alpha(accent, 0.18)))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| { cx.stop_propagation(); })
        .on_click(move |ev: &ClickEvent, _w: &mut Window, cx: &mut gpui_kit::App| {
            cx.stop_propagation();
            let is_double = match ev {
                ClickEvent::Mouse(m) => m.down.click_count >= 2,
                _ => false,
            };
            if is_double {
                return;
            }
            with_view(|v| {
                v.subagent_overrides.insert(key.clone(), !expanded);
            });
            cx.refresh_windows();
        })
        .child(icon(if expanded { "chevron-down" } else { "chevron-right" }, 10., if expanded { accent } else { muted }))
        .into_any_element()
}

fn plus_n_badge(hidden_count: usize, expanded: bool, key: String, p: &ThemePalette) -> AnyElement {
    if hidden_count == 0 || expanded {
        return div().into_any_element();
    }
    let hover_bg = p.c(&p.bg_hover);
    let accent = p.c(&p.accent);
    div()
        .id(SharedString::from(format!("sb-plusn-{:016x}", stable_hash(&key))))
        .px(px(4.))
        .h(px(16.))
        .rounded(px(4.))
        .bg(with_alpha(accent, 0.12))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .text_size(px(9.5))
        .font_weight(FontWeight::MEDIUM)
        .text_color(accent)
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| { cx.stop_propagation(); })
        .on_click(move |_ev: &ClickEvent, _w: &mut Window, cx: &mut gpui_kit::App| {
            cx.stop_propagation();
            with_view(|v| {
                v.subagent_overrides.insert(key.clone(), true);
            });
            cx.refresh_windows();
        })
        .child(format!("+{}", hidden_count))
        .into_any_element()
}

pub fn open_agent_session_optimistically(app: &mut PrimeAgentApp, idx: usize, cx: &mut Context<PrimeAgentApp>) {
    click_session_optimistic_with(app, idx, false, cx);
}

pub fn open_agent_session_optimistically_split(app: &mut PrimeAgentApp, idx: usize, cx: &mut Context<PrimeAgentApp>) {
    click_session_optimistic_with(app, idx, true, cx);
}

#[allow(clippy::too_many_arguments)]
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
    has_subagents: bool,
    subagents_expanded: bool,
    hidden_subagent_count: usize,
    subagent_key: String,
) -> AnyElement {
    use crate::components::sidebar_prefs::{self, SidebarMetric};
    let Some(s) = meta.get(idx) else {
        return div().w_full().h(px(ROW_H)).into_any_element();
    };
    let optimistic_key = crate::components::session_manager_modal::optimistic_sidebar_selected_for_test();
    let row_key = s.session_file.clone();
    let selected = optimistic_key
        .as_deref()
        .map(|k| !row_key.is_empty() && norm_path_key(&row_key) == norm_path_key(k))
        .unwrap_or(false)
        || (optimistic_key.is_none() && focus_idx == idx);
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

    let status_indicator = if s.recovering {
        div()
            .w(px(10.))
            .h(px(10.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(p.c(&p.warning)))
    } else {
        match s.status {
            AgentStatus::Running => div()
                .w(px(10.))
                .h(px(10.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .child(div().w(px(6.)).h(px(6.)).rounded_full().bg(p.c(&p.running))),
            AgentStatus::Idle => div()
                .w(px(10.))
                .h(px(10.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .child(div().w(px(6.)).h(px(6.)).rounded_full().border_1().border_color(text_muted)),
            AgentStatus::Inactive => div()
                .w(px(10.))
                .h(px(10.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .justify_center()
                .child(div().w(px(5.)).h(px(5.)).rounded_full().bg(p.c(&p.text_faint))),
        }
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

    let display_name = display_live_session_title(&s.name, &s.summary_preview);
    let tip_subtitle = sanitize_preview_subtitle(&s.summary_preview);

    let name_el: AnyElement = if renaming {
        if let Some(ent) = rename_ent {
            div()
                .flex_1()
                .min_w_0()
                .h(px(22.))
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
                .child(SharedString::from(display_name.clone()))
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
            .font_weight(if selected { FontWeight::MEDIUM } else { FontWeight::NORMAL })
            .text_color(if selected { text_primary } else { text_secondary })
            .child(SharedString::from(display_name.clone()))
            .into_any_element()
    };

    let cur_metric = sidebar_prefs::metric();
    // Focused session also has live context_card_data cost; pass via global cell set in render_sidebar.
    let focused_cost = FOCUSED_COST_SNAPSHOT.with(|c| c.get());
    let metric_text = metric_label_for_active(s, cur_metric, if selected { focused_cost } else { None });

    let status_text = if s.recovering { "recovering" } else { status_tag(&s.status) };
    let tip_info = RowPreviewInfo {
        title: display_name.clone(),
        subtitle: tip_subtitle,
        status_line: format!("Status: {}  |  Context: {}", status_text, s.ctx_percent.map(|p| format!("{}%", p)).unwrap_or_else(|| "--%".to_string())),
        model_line: format!("Model: {}", s.model),
        context_line: format!("Row metric ({}): {}", cur_metric.label(), metric_text),
        cwd: if s.cwd.is_empty() { s.session_file.clone() } else { s.cwd.clone() },
        extra_line: if !s.session_file.is_empty() {
            format!("Cost: {}  |  Age: {}", sidebar_prefs::format_cost_label(s.cost), s.age_label)
        } else {
            String::new()
        },
        inactive: false,
    };

    let name_for_dbl = display_name;
    let mut row = div()
        .id(SharedString::from(format!("sb-agent-row-{}", idx)))
        .debug_selector(move || format!("sidebar-agent-row-{}", idx))
        .relative()
        .w_full()
        .h(px(ROW_H))
        .pl(px(4.))
        .pr(px(6.))
        .rounded(px(4.))
        .bg(if selected {
            selected_bg
        } else if menu_open {
            hover_bg
        } else {
            transparent_black()
        })
        .hover(move |s| s.bg(if selected { selected_bg } else { hover_bg }))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(px(4.))
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_click(weak_listener(this, move |this, ev: &ClickEvent, _w, cx| {
            cx.stop_propagation();
            let renaming_this = read_view(|v| {
                v.rename_target
                    .as_ref()
                    .map(|(k, id)| k == "agent" && id == &idx.to_string())
                    .unwrap_or(false)
            });
            if renaming_this {
                return;
            }
            let is_double = match ev {
                ClickEvent::Mouse(m) => m.down.click_count >= 2,
                _ => false,
            };
            if is_double {
                let name = name_for_dbl.clone();
                let _ = name;
                open_session_manager_for_agent(
                    this,
                    idx,
                    crate::components::session_manager_modal::SessionManagerOpenMode::Rename,
                    cx,
                );
                return;
            }
            if this.sidebar_menu.is_some() {
                this.sidebar_menu = None;
            }
            let m = ev.modifiers();
            if m.secondary(cx) {
                this.handle_sidebar_session_click(idx, true, m.shift, cx);
            } else if m.shift {
                open_agent_session_optimistically_split(this, idx, cx);
            } else {
                open_agent_session_optimistically(this, idx, cx);
            }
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

    row = row.child(subagent_chevron_btn(this, subagent_key.clone(), subagents_expanded, has_subagents, p));
    row = row.child(status_indicator);
    if let Some(ri) = role_icon {
        row = row.child(ri);
    }
    row = row.child(name_el);
    if s.recovering {
        let warn_col = p.c(&p.warning);
        row = row.child(
            div()
                .px(px(4.))
                .h(px(15.))
                .rounded(px(4.))
                .bg(with_alpha(warn_col, 0.16))
                .flex_shrink_0()
                .flex()
                .items_center()
                .text_size(px(9.5))
                .font_weight(FontWeight::MEDIUM)
                .text_color(warn_col)
                .child("recovering"),
        );
    }
    row = row.child(plus_n_badge(hidden_subagent_count, subagents_expanded, subagent_key, p));
    if SHOW_DAEMON_BADGES.with(|b| b.get()) {
        row = row.child(icon("cpu", 10., text_muted));
    }
    row = row.child(
        div()
            .flex_shrink_0()
            .text_size(px(10.))
            .font_family(FONT_MONO)
            .text_color(if selected { text_secondary } else { text_muted })
            .child(SharedString::from(metric_text)),
    );

    row = row.tooltip(rich_preview_tip_fn(tip_info, p));
    let _ = SidebarMetric::Context;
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
    NewSessionInCwd(String),
    OpenSavedSession(String),
    HideSavedSession(String),
    RenameWorkspace(String, String),
    CopyText(String),
    CollapseProject(String),
    NewSibling(usize),
    ForkAgent(usize),
    RenameAgent(usize),
    OpenSavedInSplit(String),
    FocusAgentMain(usize),
    SessionDetailsSaved(String),
    SessionDetailsAgent(usize),
    RenameSavedSession(String),
    DeleteSavedSession(String),
    ExportSession { path: String, format: &'static str },
    ExportBundle { path: String, suggested_name: Option<String> },
    ImportSession,
    OpenBeside(usize),
    HideAgent(usize),
    OpenWorkspacePicker,
    NewWorkspaceFolder,
    CloneWorkspaceRepo,
    ShowHiddenAgents,
    FocusSidebarSearch,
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
    let danger = id.starts_with("del-") || id.starts_with("s-del");
    let icon_c = if danger && !disabled { p.c(&p.error) } else { p.c(if disabled { &p.text_faint } else { &p.text_secondary }) };
    let label_c = if danger && !disabled { p.c(&p.error) } else { p.c(if disabled { &p.text_muted } else { &p.text_primary }) };
    let shortcut_c = p.c(&p.text_muted);
    let hover_bg = p.c(&p.bg_hover);
    let action = spec.action.clone();

    let row_el = div()
        .id(SharedString::from(format!("sb-mi-{}", id)))
        .debug_selector({
            let dsel = format!("sb-mi-{}", id);
            move || dsel.clone()
        })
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
                    if root_idx != usize::MAX && root_idx < this.sessions.len() {
                        this.create_session_in_project(root_idx, cx);
                    } else {
                        this.create_real_session(String::new(), cx);
                    }
                }
                MenuAction::NewSessionInCwd(cwd) => {
                    let key = project_key_of(cwd);
                    expand_project_in(this, &key);
                    this.create_real_session(cwd.clone(), cx);
                }
                MenuAction::OpenSavedSession(path) => {
                    open_saved_session_path(this, path, cx);
                }
                MenuAction::HideSavedSession(path) => {
                    let cp = canonical_path_key(path);
                    let key = if cp.is_empty() { norm_path_key(path) } else { cp };
                    HIDDEN_SAVED_PATHS.with(|h| { h.borrow_mut().insert(key); });
                    SAVED_CACHE_DIRTY.with(|d| d.set(true));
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
                MenuAction::FocusAgentMain(idx) => {
                    open_agent_session_optimistically(this, *idx, cx);
                    this.sidebar_menu = None;
                    cx.notify();
                }
                MenuAction::RenameAgent(idx) => {
                    open_session_manager_for_agent(this, *idx, crate::components::session_manager_modal::SessionManagerOpenMode::Rename, cx);
                }
                MenuAction::OpenSavedInSplit(path) => {
                    open_saved_session_path_with_split(this, path, true, cx);
                }
                MenuAction::SessionDetailsSaved(path) => {
                    open_session_manager_for_saved(this, path, crate::components::session_manager_modal::SessionManagerOpenMode::Details, cx);
                }
                MenuAction::SessionDetailsAgent(idx) => {
                    open_session_manager_for_agent(this, *idx, crate::components::session_manager_modal::SessionManagerOpenMode::Details, cx);
                }
                MenuAction::RenameSavedSession(path) => {
                    open_session_manager_for_saved(this, path, crate::components::session_manager_modal::SessionManagerOpenMode::Rename, cx);
                }
                MenuAction::DeleteSavedSession(path) => {
                    open_session_manager_for_path_only(path, crate::components::session_manager_modal::SessionManagerOpenMode::ConfirmDelete, this, cx);
                }
                MenuAction::ExportSession { path, format } => {
                    if !path.trim().is_empty() {
                        crate::components::session_manager_modal::push_session_mgmt_action(
                            crate::components::session_manager_modal::SessionMgmtAction::Export {
                                session_path: path.clone(),
                                format: (*format).to_string(),
                            },
                            cx,
                        );
                        push_local_sidebar_toast(this, format!("Exporting session as {}...", format.to_uppercase()), "info");
                    }
                    cx.refresh_windows();
                }
                MenuAction::ExportBundle { path, suggested_name } => {
                    if !path.trim().is_empty() {
                        crate::components::session_manager_modal::push_session_mgmt_action(
                            crate::components::session_manager_modal::SessionMgmtAction::ExportBundlePrompt {
                                session_path: path.clone(),
                                suggested_name: suggested_name.clone(),
                            },
                            cx,
                        );
                    }
                    cx.refresh_windows();
                }
                MenuAction::ImportSession => {
                    crate::components::session_manager_modal::push_session_mgmt_action(
                        crate::components::session_manager_modal::SessionMgmtAction::ImportPrompt,
                        cx,
                    );
                    cx.refresh_windows();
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
                            MenuAction::OpenWorkspacePicker => {
                    crate::components::workspace_picker::toggle_workspace_picker(cx);
                }
                MenuAction::NewWorkspaceFolder => {
                    crate::components::workspace_picker::open_workspace_picker_on_tab(1, cx);
                }
                MenuAction::CloneWorkspaceRepo => {
                    crate::components::workspace_picker::open_workspace_picker_on_tab(2, cx);
                }
                MenuAction::ShowHiddenAgents => {
                    this.hidden_rail_agents.clear();
                    HIDDEN_SAVED_PATHS.with(|h| h.borrow_mut().clear());
                }
                MenuAction::FocusSidebarSearch => {
                    open_and_focus_search(this, _w, cx);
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
                    .child(crate::platform::fmt_shortcut(spec.shortcut)),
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
        let display_name = display_live_session_title(&s.name, &s.summary);
        header_label = display_name.clone();
        let sid = app.session_id_for_agent(idx);

        let session_file = sid
            .as_deref()
            .and_then(|sid| app.bridge.as_ref().and_then(|b| b.session_file_for_id(sid)))
            .unwrap_or_default();
        let has_sf = !session_file.is_empty();
        let mspec = |id: &str, icon_name: &'static str, label: &'static str, disabled: bool, action: MenuAction| {
            (id.to_string(), MenuItemSpec { icon: icon_name, label, shortcut: "", disabled, action })
        };
        items.push(mspec("open-main", "arrow-right", "Open", false, MenuAction::FocusAgentMain(idx)));
        items.push(mspec("open-beside", "panel-right-open", "Open in Split", false, MenuAction::OpenBeside(idx)));
        items.push(mspec("sm-details", "sliders", "Session Details & Manage", false, MenuAction::SessionDetailsAgent(idx)));
        items.push(mspec("rename", "pencil", "Rename", false, MenuAction::RenameAgent(idx)));
        items.push(mspec("export-bundle", "layers", "Export Bundle...", !has_sf, MenuAction::ExportBundle { path: session_file.clone(), suggested_name: Some(display_name) }));
        items.push(mspec("export-html", "download", "Export HTML", !has_sf, MenuAction::ExportSession { path: session_file.clone(), format: "html" }));
        items.push(mspec("export-jsonl", "file", "Export JSONL", !has_sf, MenuAction::ExportSession { path: session_file.clone(), format: "jsonl" }));
        items.push(mspec("fork", "git-fork", "Fork session", false, MenuAction::ForkAgent(idx)));
        items.push(mspec("copy-id", "copy", "Copy session ID", sid.is_none(), MenuAction::CopyText(sid.unwrap_or_default())));
        items.push(mspec("copy-cwd", "folder", "Copy working directory", false, MenuAction::CopyText(s.cwd.clone())));
        items.push(mspec("new-sib", "sibling", "New sibling session", false, MenuAction::NewSibling(idx)));
        items.push(mspec("hide", "eye-off", "Hide from list", false, MenuAction::HideAgent(idx)));
        if has_sf {
            items.push(mspec("del-agent", "x", "Delete Session...", false, MenuAction::DeleteSavedSession(session_file)));
        }
    } else if let Some(proj_key) = key.strip_prefix("project:") {
        let labels = read_view(|v| v.workspace_labels.clone());
        let projects = collect_projects(app, &labels, &[], &[]);
        let proj = projects.iter().find(|pr| pr.key == proj_key)?;
        header_label = proj.label.clone();
        items.push((
            "p-new".into(),
            MenuItemSpec {
                icon: "plus",
                label: "New session in this workspace",
                shortcut: "Ctrl+N",
                disabled: proj.cwd.trim().is_empty(),
                action: MenuAction::NewSessionInCwd(proj.cwd.clone()),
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
    } else if let Some(saved_path) = key.strip_prefix("saved:") {
        if saved_path.is_empty() {
            return None;
        }
        header_label = saved_path.to_string();
        let saved_item = SAVED_SESSIONS_CACHE.with(|c| {
            c.borrow().items.iter().find(|it| path_keys_match(&it.path, saved_path)).cloned()
        });
        let sid_opt = saved_item.as_ref().map(|it| it.id.clone()).filter(|i| !i.is_empty());
        let mspec = |id: &str, icon_name: &'static str, label: &'static str, disabled: bool, action: MenuAction| {
            (id.to_string(), MenuItemSpec { icon: icon_name, label, shortcut: "", disabled, action })
        };
        items.push(mspec("s-open", "folder", "Open", false, MenuAction::OpenSavedSession(saved_path.to_string())));
        items.push(mspec("s-open-split", "panel-right-open", "Open in Split", false, MenuAction::OpenSavedInSplit(saved_path.to_string())));
        items.push(mspec("s-details", "sliders", "Session Details & Manage", false, MenuAction::SessionDetailsSaved(saved_path.to_string())));
        items.push(mspec("s-rename", "pencil", "Rename", false, MenuAction::RenameSavedSession(saved_path.to_string())));
        let saved_name_opt = saved_item.as_ref().map(|it| display_saved_session_title(&it.name, &it.summary));
        items.push(mspec("s-export-bundle", "layers", "Export Bundle...", false, MenuAction::ExportBundle { path: saved_path.to_string(), suggested_name: saved_name_opt }));
        items.push(mspec("s-export-html", "download", "Export HTML", false, MenuAction::ExportSession { path: saved_path.to_string(), format: "html" }));
        items.push(mspec("s-export-jsonl", "file", "Export JSONL", false, MenuAction::ExportSession { path: saved_path.to_string(), format: "jsonl" }));
        items.push(mspec("s-copy-path", "copy", "Copy session path", false, MenuAction::CopyText(saved_path.to_string())));
        items.push(mspec("s-hide", "eye-off", "Hide from list", false, MenuAction::HideSavedSession(saved_path.to_string())));
        let _ = sid_opt;
        items.push(mspec("s-delete", "x", "Delete Session...", false, MenuAction::DeleteSavedSession(saved_path.to_string())));
    } else if key == "workspace" {
        header_label = "Workspace".to_string();
        items.push(("w-open".into(), MenuItemSpec { icon: "folder", label: "Open workspace folder...", shortcut: "", disabled: false, action: MenuAction::OpenWorkspacePicker }));
        items.push(("w-new-dir".into(), MenuItemSpec { icon: "plus", label: "New workspace folder", shortcut: "", disabled: false, action: MenuAction::NewWorkspaceFolder }));
        items.push(("w-clone".into(), MenuItemSpec { icon: "git-fork", label: "Clone repository", shortcut: "", disabled: false, action: MenuAction::CloneWorkspaceRepo }));
        items.push(("w-new-sess".into(), MenuItemSpec { icon: "sibling", label: "New session in focused workspace", shortcut: "", disabled: false, action: MenuAction::NewSessionInProject(app.focus_agent_idx) }));
        items.push(("w-import-session".into(), MenuItemSpec { icon: "download", label: "Import Session...", shortcut: "", disabled: false, action: MenuAction::ImportSession }));
        items.push(("w-search".into(), MenuItemSpec { icon: "search", label: "Search sessions (active and saved)", shortcut: "", disabled: false, action: MenuAction::FocusSidebarSearch }));
        if !app.hidden_rail_agents.is_empty() {
            items.push(("w-show-hidden".into(), MenuItemSpec { icon: "eye", label: "Show hidden sessions", shortcut: "", disabled: false, action: MenuAction::ShowHiddenAgents }));
        }
    } else {
        return None;
    }

    // Build the panel first so `anchored` can measure its true height and position.
    let mut panel = div()
        .id("sb-context-menu-panel")
        .debug_selector(|| "sb-context-menu-panel".to_string())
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
                if ev.keystroke.modifiers.secondary(cx) && ev.keystroke.modifiers.shift && ev.keystroke.key.as_str().eq_ignore_ascii_case("d") {
                let next = SHOW_DAEMON_BADGES.with(|b| !b.get());
                SHOW_DAEMON_BADGES.with(|b| b.set(next));
                cx.stop_propagation();
                cx.notify();
                cx.refresh_windows();
                return;
            }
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

    for (_i, (item_id, spec)) in items.iter().enumerate() {
        panel = panel.child(menu_item_row(p, item_id, spec, cx));
        if is_menu_separator_after(item_id) {
            panel = panel.child(
                div()
                    .w_full()
                    .h(px(1.))
                    .my(px(2.))
                    .bg(p.c(&p.border_subtle)),
            );
        }
    }

    // Window size: resolve real viewport captured on menu open (or app.last_vp_* fallback).
    let est_h = estimate_menu_height(items.len(), menu_divider_count(key));
    let (win_w, win_h) = resolve_menu_viewport(app);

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
                .w(px(win_w.max(20000.0)))
                .h(px(win_h.max(20000.0)))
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
    static MENU_WINDOW_GEOM: Cell<(f32, f32)> = const { Cell::new((0.0, 0.0)) };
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

    // Poll bridge-driven timers and background saved-session fetches whenever the sidebar is open.
    ensure_saved_cache_poller(cx);
    let bridge_ok = app.bridge_connected
        || app.bridge.as_ref().map(|b| b.current_state().is_connected()).unwrap_or(false);
    if bridge_ok {
        maybe_fetch_saved_sessions(app, false);
    }

    let saved_snapshot: Vec<SavedSessionItem> = SAVED_SESSIONS_CACHE.with(|c| c.borrow().items.clone());
    let status_label = read_view(|v| v.status_filter_label.clone());
    let v_collapsed = read_view(|v| v.collapsed.clone());
    let subagent_overrides = read_view(|v| v.subagent_overrides.clone());

    let flat_rows = build_flat_rows_with_saved(
        app,
        &labels,
        &query,
        &status_label,
        &v_collapsed,
        &subagent_overrides,
        Some(&saved_snapshot),
    );
    let item_count = flat_rows.len();
    MENU_KEY_SNAPSHOT.with(|m| m.borrow_mut().clone_from(&app.sidebar_menu.as_ref().map(|(k, _, _)| k.clone())));

    FOCUSED_COST_SNAPSHOT.with(|c| c.set(app.context_card_data.total_cost_usd));

    // Map saved sessions by canonical/normalized path and by id so active rows can reuse historical cost/timestamps.
    let mut saved_by_path: HashMap<String, &SavedSessionItem> = HashMap::new();
    let mut saved_by_id: HashMap<String, &SavedSessionItem> = HashMap::new();
    for it in &saved_snapshot {
        saved_by_path.insert(norm_path_key(&it.path), it);
        let cp = canonical_path_key(&it.path);
        if !cp.is_empty() {
            saved_by_path.insert(cp, it);
        }
        if !it.id.is_empty() {
            saved_by_id.entry(it.id.clone()).or_insert(it);
        }
    }
    let now_ms = crate::components::sidebar_prefs::now_epoch_ms();
    let mut path_by_idx: Vec<String> = Vec::with_capacity(app.sessions.len());
    let session_meta_vec: Vec<SessionMeta> = app
        .sessions
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let sid = app.session_id_for_agent(i);
            let sfile = sid
                .as_ref()
                .and_then(|s| app.bridge.as_ref().and_then(|b| b.session_file_for_id(s)))
                .unwrap_or_default();
            path_by_idx.push(sfile.clone());
            let matched_saved = if !sfile.is_empty() {
                saved_by_path
                    .get(&canonical_path_key(&sfile))
                    .copied()
                    .or_else(|| saved_by_path.get(&norm_path_key(&sfile)).copied())
            } else {
                None
            }
            .or_else(|| sid.as_ref().and_then(|sid| saved_by_id.get(sid).copied()));

            let cost = matched_saved.and_then(|m| m.cost).or(if i == app.focus_agent_idx {
                app.context_card_data.total_cost_usd
            } else {
                None
            });
            let created_ms = matched_saved
                .and_then(|m| m.created_ms)
                .or_else(|| sid.as_ref().and_then(|s| app.bridge.as_ref()?.session_list_cache.lock().ok()?.values().find_map(|v| {
                    let vsid = v.get("activeSessionId").or_else(|| v.get("sessionId")).and_then(|x| x.as_str())?;
                    if vsid == s {
                        v.get("created").and_then(|c| c.as_str()).and_then(crate::components::sidebar_prefs::parse_iso_timestamp_ms)
                    } else { None }
                })));
            let modified_ms = matched_saved.and_then(|m| m.modified_ms);
            let age_label = if created_ms.is_some() || modified_ms.is_some() {
                crate::components::sidebar_prefs::age_label_from_timestamps(created_ms, modified_ms, true, now_ms)
            } else {
                "--".to_string()
            };
            let recovering = sid
                .as_ref()
                .and_then(|s| app.bridge.as_ref().map(|b| b.is_session_recovering(s)))
                .unwrap_or(false);
            SessionMeta {
                name: display_live_session_title(&s.name, &s.summary),
                role: s.role.clone(),
                model: s.model.clone(),
                status: s.status.clone(),
                recovering,
                ctx_percent: s.ctx_percent,
                cwd: s.cwd.clone(),
                session_file: sfile,
                summary_preview: sanitize_preview_subtitle(&s.summary).chars().take(140).collect(),
                cost,
                age_label,
            }
        })
        .collect();
    let _ = path_by_idx;
    let session_meta: Arc<Vec<SessionMeta>> = Arc::new(session_meta_vec);
    let palette_arc = Arc::new(p.clone());
    let focus_idx = app.focus_agent_idx;
    let entity = cx.entity();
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
    .pl(px(6.))
    .pr(px(12.))
    .pt(px(4.))
    .pb(px(8.));

    let list_scroll_area = div()
        .relative()
        .flex_1()
        .w_full()
        .min_h_0()
        .on_scroll(|_ev, _w, cx| { cx.stop_propagation(); })
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(list_widget)
        .child(Scrollbar::vertical(&scroll_handle).mode(ScrollbarMode::Hover));

    let import_hover_bg = p.c(&p.bg_hover);
    let import_muted = p.c(&p.text_muted);
    let import_primary = p.c(&p.text_primary);
    let sessions_header_bar = div()
        .w_full()
        .h(px(24.))
        .px(px(10.))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .child(
            div()
                .text_size(px(10.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(import_muted)
                .child("SESSIONS"),
        )
        .child(
            div()
                .id("sb-btn-import-session")
                .debug_selector(|| "sb-btn-import-session".to_string())
                .h(px(20.))
                .px(px(6.))
                .rounded(px(4.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .cursor_pointer()
                .text_color(import_muted)
                .hover(move |s| s.bg(import_hover_bg).text_color(import_primary))
                .tooltip(tip_fn("Import Session (.prime-session / .jsonl)".to_string()))
                .on_click(cx.listener(|this, _ev, _w, cx| {
                    cx.stop_propagation();
                    this.sidebar_menu = None;
                    crate::components::session_manager_modal::push_session_mgmt_action(
                        crate::components::session_manager_modal::SessionMgmtAction::ImportPrompt,
                        cx,
                    );
                    cx.notify();
                }))
                .child(icon("download", 11., import_muted))
                .child(
                    div()
                        .text_size(px(10.5))
                        .font_weight(FontWeight::MEDIUM)
                        .child("Import"),
                ),
        );

    let mut list_column = div()
        .flex_1()
        .w_full()
        .min_h_0()
        .overflow_hidden()
        .flex()
        .flex_col()
        .child(sessions_header_bar)
        .child(list_scroll_area);
    let hidden_count = app.hidden_rail_agents.len() + HIDDEN_SAVED_PATHS.with(|h| h.borrow().len());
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
                    HIDDEN_SAVED_PATHS.with(|h| h.borrow_mut().clear());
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
        let banner_hover = p.c(&p.bg_hover);
        let accent_c = p.c(&p.accent);
        list_column = list_column.child(
            div()
                .id("sb-status-filter-banner")
                .w_full()
                .h(px(26.))
                .flex_shrink_0()
                .px(px(10.))
                .bg(p.c(&p.bg_elevated))
                .border_t_1()
                .border_color(p.c(&p.border_subtle))
                .hover(move |s| s.bg(banner_hover))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap(px(6.))
                .text_size(px(10.5))
                .text_color(accent_c)
                .cursor_pointer()
                .tooltip(tip_fn("Clear status filter".to_string()))
                .on_click(weak_listener(&entity, move |_, _ev, _w, cx| {
                    with_view(|v| v.status_filter_label = None);
                    cx.notify();
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .child(SharedString::from(format!("Filter: {}", tag))),
                )
                .child(icon("x", 11., accent_c)),
        );
    }

    let mut root = div()
        .id("pa-sidebar")
        .debug_selector(|| "pa-sidebar".to_string())
        .relative()
        .w(px(240.))
        .h_full()
        .min_h_0()
        .flex_shrink_0()
        .overflow_hidden()
        .bg(p.sidebar_bg())
        .border_r_1()
        .border_color(p.c(&p.border_subtle))
        .font_family(FONT_MONO)
        .text_color(p.c(&p.text_primary))
        .flex()
        .flex_col()
                .on_mouse_down(MouseButton::Right, cx.listener(|this, ev: &MouseDownEvent, w: &mut Window, cx| {
            open_context_menu(this, "workspace".to_string(), ev, w, cx);
            cx.stop_propagation();
        }))
.capture_key_down(cx.listener(|this, ev: &KeyDownEvent, window, cx| {
            let ks = &ev.keystroke;
            if ks.modifiers.secondary(cx) && ks.modifiers.shift && !ks.modifiers.alt && ks.key.as_str() == "f" {
                with_view(|v| v.filter_open = true);
                let ent = ensure_filter_input_with_window(window, cx);
                ent.update(cx, |s, cx_in| {
                    s.focus(window, cx_in);
                });
                this.sidebar_menu = None;
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if ks.modifiers.secondary(cx) && !ks.modifiers.shift && !ks.modifiers.alt && ks.key.as_str() == "n" {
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
                if read_view(|v| v.metric_menu_open) {
                    with_view(|v| v.metric_menu_open = false);
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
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
                let filter_open_now = read_view(|v| v.filter_open);
                if filter_open_now {
                    let had_query = !read_view(|v| v.search_query.is_empty());
                    let inp = read_view(|v| v.filter_input.clone());
                    with_view(|v| {
                        v.search_query.clear();
                        v.filter_open = false;
                    });
                    if had_query {
                        if let Some(ent) = inp {
                            ent.update(cx, |s, cx_in| {
                                s.set_value("", window, cx_in);
                            });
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
    // Note: real viewport bounds are captured in `open_context_menu` / `metric_btn` (avoiding re-entrant window update during render).
    if let Some((key, mx, my)) = &app.sidebar_menu {
        if let Some(menu_el) = render_context_menu(app, &p, key, *mx, *my, cx) {
            root = root.child(menu_el);
        }
    }

    if let Some(mm) = render_metric_menu_overlay(app, &p, cx) {
        root = root.child(mm);
    }


    root.into_any_element()
}

#[cfg(all(test, feature = "test-support"))]
mod sidebar_filter_e2e_tests {
    use super::*;
    use gpui_kit::{point, TestAppContext};

    fn setup(cx: &mut TestAppContext) {
        cx.update(|cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
        });
    }

    fn redraw(cx: &mut gpui_kit::VisualTestContext) {
        for _ in 0..4 {
            cx.update(|w, cx| crate::test_redraw(w, cx));
            cx.run_until_parked();
        }
    }

    #[gpui_kit::test]
    fn sidebar_search_button_toggles_filter_input_and_focuses_it(cx: &mut TestAppContext) {
        setup(cx);
        with_view(|v| v.filter_open = false);
        let (app_entity, cx) = cx.add_window_view(|window, cx| {
            crate::state::PrimeAgentApp::new(window, cx)
        });
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
        app_entity.update(cx, |a, app_cx| {
            a.sidebar_open = true;
            app_cx.notify();
        });
        redraw(cx);

        assert!(!sidebar_filter_open_for_test());
        assert!(cx.debug_bounds("sidebar-filter-input-box").is_none(), "filter input hidden before opening");

        let btn = cx.debug_bounds("sb-filter-toggle-btn").expect("sidebar search button rendered");
        let center = point(btn.origin.x + btn.size.width / 2.0, btn.origin.y + btn.size.height / 2.0);
        cx.simulate_click(center, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        redraw(cx);

        assert!(sidebar_filter_open_for_test(), "clicking sb-filter-toggle-btn must set filter_open = true");
        assert!(cx.debug_bounds("sidebar-filter-input-box").is_some(), "filter input must be rendered when filter_open");

        let focused_is_filter = cx.update(|window, app_cx| {
            let ent = read_view(|v| v.filter_input.clone()).expect("filter input entity exists");
            let fh = gpui_kit::Focusable::focus_handle(ent.read(app_cx), app_cx);
            fh.is_focused(window)
        });
        assert!(focused_is_filter, "filter input should be focused after toggling open");

        // Second click toggles closed again.
        cx.simulate_click(center, gpui_kit::Modifiers::default());
        cx.run_until_parked();
        redraw(cx);
        assert!(!sidebar_filter_open_for_test(), "second click must toggle filter_open back to false");
        assert!(cx.debug_bounds("sidebar-filter-input-box").is_none());
    }
}

/// Lightweight session view data for uniform_list row construction (avoids
/// cloning heavy `blocks` / `vars` payloads every render).
#[derive(Clone)]
struct SessionMeta {
    name: String,
    role: AgentRole,
    model: String,
    status: AgentStatus,
    recovering: bool,
    ctx_percent: Option<u32>,
    cwd: String,
    session_file: String,
    summary_preview: String,
    cost: Option<f64>,
    age_label: String,
}

thread_local! {
    static FOCUSED_COST_SNAPSHOT: Cell<Option<f64>> = const { Cell::new(None) };
}

#[allow(clippy::too_many_arguments)]
fn render_saved_child_row(
    p: &ThemePalette,
    entity: &Entity<PrimeAgentApp>,
    item: &SavedSessionItem,
    node_key: String,
    depth: usize,
    is_last: bool,
    anc_flags: Vec<bool>,
    show_elbow: bool,
    _peer_count: usize,
    has_children: bool,
    children_expanded: bool,
    hidden_child_count: usize,
) -> AnyElement {
    use crate::components::sidebar_prefs as prefs;
    let hover_bg = p.c(&p.bg_hover);
    let text_primary = p.c(&p.text_primary);
    let text_secondary = p.c(&p.text_secondary);
    let text_muted = p.c(&p.text_muted);
    let line_color = with_alpha(p.c(&p.border_strong), 0.8);

    let name = display_saved_session_title(&item.name, &item.summary);
    let tip_subtitle: String = sanitize_preview_subtitle(&item.summary).chars().take(140).collect();
    let metric_text = metric_label_for_saved(item, prefs::metric(), None);
    let path_for_click = item.path.clone();
    let path_for_ctx = item.path.clone();
    let node_key_for_badge = node_key.clone();
    let ent = entity.clone();
    let model_disp = if item.model.is_empty() { "unknown".to_string() } else { item.model.clone() };
    let extra_line = format!(
        "Cost: {}  |  Age: {}  |  Messages: {}",
        prefs::format_cost_label(item.cost),
        prefs::age_label_from_timestamps(item.created_ms, item.modified_ms, false, prefs::now_epoch_ms()),
        item.message_count.map(|n| n.to_string()).unwrap_or_else(|| "--".into())
    );
    let tip = RowPreviewInfo {
        title: name.clone(),
        subtitle: tip_subtitle,
        status_line: format!(
            "Inactive saved session - click to wake | Daemon: {}",
            item.daemon_label.clone().unwrap_or_else(|| "Desktop".to_string())
        ),
        model_line: format!("Model: {}", model_disp),
        context_line: format!("Row metric: {}", metric_text),
        cwd: if item.cwd.is_empty() { item.path.clone() } else { format!("{}  |  {}", item.cwd, item.path) },
        extra_line,
        inactive: true,
    };
    let _ = text_primary;

    let optimistic_key = crate::components::session_manager_modal::optimistic_sidebar_selected_for_test();
    let saved_selected = optimistic_key
        .as_deref()
        .map(|k| norm_path_key(k) == norm_path_key(&item.path))
        .unwrap_or(false);
    let selected_bg = p.c(&p.bg_selected);
    let nested_saved = depth >= 1;
    let label_color = if nested_saved { text_muted } else { text_secondary };
    let mut row = div()
        .id(SharedString::from(format!("sb-hist-{:016x}", stable_hash(&node_key))))
        .debug_selector({
            let sel_id = format!("sb-saved-row-{:016x}", stable_hash(&item.path));
            move || sel_id.clone()
        })
        .relative()
        .w_full()
        .h(px(ROW_H))
        .pl(px(4.))
        .pr(px(6.))
        .rounded(px(4.))
        .when(saved_selected, |d| d.bg(selected_bg))
        .hover(move |s| s.bg(if saved_selected { selected_bg } else { hover_bg }))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(px(4.))
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| { cx.stop_propagation(); })
        .on_click(weak_listener(&ent, move |this, ev: &ClickEvent, _w, cx| {
            cx.stop_propagation();
            let split = match ev {
                ClickEvent::Mouse(m) => m.down.modifiers.shift || m.down.modifiers.secondary(cx),
                _ => false,
            };
            open_saved_session_path_with_split(this, &path_for_click, split, cx);
        }))
        .on_mouse_down(
            MouseButton::Right,
            weak_listener(&ent, move |this, ev: &MouseDownEvent, w: &mut Window, cx| {
                cx.stop_propagation();
                open_context_menu(this, format!("saved:{}", path_for_ctx), ev, w, cx);
                cx.notify();
            }),
        )
        .child(build_gutter(depth, anc_flags, is_last, show_elbow, line_color, line_color, ROW_H));

    row = row.child(subagent_chevron_btn(entity, node_key_for_badge, children_expanded, has_children, p));
    row = row.child(
        div()
            .w(px(10.))
            .h(px(10.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center()
            .opacity(if nested_saved { 0.78 } else { 0.9 })
            .child(icon(if nested_saved { "check" } else { "clock" }, 9.5, text_muted)),
    );
    row = row.child(
        div()
            .flex_1()
            .min_w_0()
            .whitespace_nowrap()
            .truncate()
            .text_size(px(11.5))
            .text_color(label_color)
            .child(SharedString::from(name)),
    );
    row = row.child(plus_n_badge(hidden_child_count, children_expanded, node_key.clone(), p));
    if SHOW_DAEMON_BADGES.with(|b| b.get()) || item.daemon_label.is_some() {
        let _dl = item.daemon_label.clone().unwrap_or_else(|| "Desktop".to_string());
        row = row.child(
            div()
                .flex_shrink_0()
                .child(icon("layers", 10., text_muted)),
        );
    }
    row = row.child(
        div()
            .flex_shrink_0()
            .text_size(px(10.))
            .text_color(text_muted)
            .child(SharedString::from(metric_text)),
    );
    row.tooltip(rich_preview_tip_fn(tip, p)).into_any_element()
}

fn render_placeholder_row(
    p: &ThemePalette,
    entity: &Entity<PrimeAgentApp>,
    key: String,
    cwd: String,
    label: String,
    context_label: String,
    failed: bool,
    failure_reason: Option<String>,
) -> AnyElement {
    let hover_bg = p.c(&p.bg_hover);
    let text_muted = p.c(&p.text_muted);
    let error_c = p.c(&p.error);
    let border = p.c(&p.border_subtle);
    let reason_for_click = failure_reason.clone().unwrap_or_else(|| "Session creation failed".to_string());
    let cwd_for_retry = cwd.clone();
    let key_for_click = key.clone();
    let ent = entity.clone();

    let dot = if failed {
        div().w(px(7.)).h(px(7.)).rounded_full().bg(error_c).flex_shrink_0().into_any_element()
    } else {
        div().w(px(7.)).h(px(7.)).rounded_full().bg(text_muted).opacity(0.55).flex_shrink_0().into_any_element()
    };

    div()
        .id(SharedString::from(format!("sb-wp-ph-{:016x}", stable_hash(&key))))
        .w_full()
        .h(px(ROW_H))
        .px(px(8.))
        .pl(px(24.))
        .rounded(px(4.))
        .hover(move |s| s.bg(hover_bg))
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(px(6.))
        .overflow_hidden()
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| { cx.stop_propagation(); })
        .on_click(weak_listener(&ent, move |this, _ev, _w, cx| {
            cx.stop_propagation();
            if failed {
                // Dismiss failed placeholder and retry session creation in the same workspace cwd.
                this.dismiss_pending_workspace(&key_for_click, cx);
                this.create_real_session(cwd_for_retry.clone(), cx);
            } else {
                let _ = &reason_for_click;
            }
            cx.notify();
        }))
        .child(dot)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(11.5))
                .text_color(if failed { error_c } else { text_muted })
                .child(SharedString::from(label)),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(10.))
                .text_color(text_muted)
                .child(SharedString::from(context_label)),
        )
        .when(failed, |d| {
            d.child(
                div()
                    .id(SharedString::from(format!("sb-wp-dismiss-{:016x}", stable_hash(&key))))
                    .ml(px(2.))
                    .w(px(16.))
                    .h(px(16.))
                    .rounded(px(3.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .flex_shrink_0()
                    .hover(move |s| s.bg(p.c(&p.bg_hover)))
                    .border_1()
                    .border_color(border)
                    .on_mouse_down(MouseButton::Left, |_ev, _w, cx| { cx.stop_propagation(); })
                    .on_click(weak_listener(&ent, move |this, _ev: &ClickEvent, _w, cx| {
                        cx.stop_propagation();
                        this.dismiss_pending_workspace(&key, cx);
                        cx.notify();
                    }))
                    .child(icon("x", 9.5, text_muted)),
            )
        })
        .tooltip(tip_fn(if failed {
            format!("Failed to create session. Click row to retry, or x to dismiss. {}", failure_reason.unwrap_or_default())
        } else {
            "Creating session... (--%)".to_string()
        }))
        .into_any_element()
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
            has_subagents,
            subagents_expanded,
            hidden_subagent_count,
            subagent_key,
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
            *has_subagents,
            *subagents_expanded,
            *hidden_subagent_count,
            subagent_key.clone(),
        ),
        FlatRow::SavedChildRow {
            node_key,
            item,
            depth,
            is_last_sibling,
            ancestor_last_flags,
            show_elbow,
            peer_count,
            has_children,
            children_expanded,
            hidden_child_count,
        } => render_saved_child_row(
            p,
            entity,
            item,
            node_key.clone(),
            *depth,
            *is_last_sibling,
            ancestor_last_flags.clone(),
            *show_elbow,
            *peer_count,
            *has_children,
            *children_expanded,
            *hidden_child_count,
        ),
        FlatRow::PlaceholderRow { key, cwd, label, context_label, failed, failure_reason } => {
            render_placeholder_row(p, entity, key.clone(), cwd.clone(), label.clone(), context_label.clone(), *failed, failure_reason.clone())
        }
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

#[cfg(all(test, feature = "test-support"))]
mod runtime_tests {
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
                thinking_level: None,
                available_thinking_levels: None,
                status: crate::mock::AgentStatus::Idle,
                ctx_percent: None,
                ctx_window: None,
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

        // Verify pure flat row build directly (explicitly expand all subagent groups).
        let rows = win_cx.update(|_, cx| {
            let app = app_entity.read(cx);
            let mut overrides = HashMap::new();
            for (i, s) in app.sessions.iter().enumerate() {
                let sf = app.session_id_for_agent(i).and_then(|sid| app.bridge.as_ref().and_then(|b| b.session_file_for_id(&sid))).unwrap_or_default();
                overrides.insert(stable_subagent_key(&sf, &s.name, &s.cwd, i, app.sessions.len()), true);
            }
            build_flat_rows(app, &HashMap::new(), "", &None, &HashSet::new(), &overrides)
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

        // Default (>5 subagents collapsed) should collapse the tree to a small row count.
        let collapsed_rows = win_cx.update(|_, cx| {
            build_flat_rows(app_entity.read(cx), &HashMap::new(), "", &None, &HashSet::new(), &HashMap::new())
        });
        assert!(collapsed_rows.len() < 100, "expected default-collapsed tree to be compact, got {}", collapsed_rows.len());

        // Pre-populate view subagent_overrides to expand all so full 10k virtualization is exercised in Render pass.
        win_cx.update(|_, cx| {
            let app = app_entity.read(cx);
            with_view(|v| {
                for (i, s) in app.sessions.iter().enumerate() {
                    let sf = app.session_id_for_agent(i).and_then(|sid| app.bridge.as_ref().and_then(|b| b.session_file_for_id(&sid))).unwrap_or_default();
                    v.subagent_overrides.insert(stable_subagent_key(&sf, &s.name, &s.cwd, i, app.sessions.len()), true);
                }
            });
        });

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

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_saved(path: &str, id: &str, name: &str, cwd: &str, parent: &str, modified_ms: i64, cost: Option<f64>) -> SavedSessionItem {
        SavedSessionItem {
            path: path.to_string(),
            id: id.to_string(),
            name: name.to_string(),
            cwd: cwd.to_string(),
            summary: String::new(),
            model: "anthropic/claude-sonnet-4".to_string(),
            parent_session_path: parent.to_string(),
            parent_session_id: String::new(),
            created_ms: Some(modified_ms - 3_600_000),
            modified_ms: Some(modified_ms),
            cost,
            input_tokens: None,
            context_percent: None,
            message_count: Some(4),
            daemon_label: None,
            daemon_socket: None,
            has_explicit_name: !is_placeholder_session_text(name),
            has_all_messages_text: false,
            has_scheduled_jobs: false,
            is_subagent: !parent.trim().is_empty(),
        }
    }

    #[test]
    fn saved_sessions_parse_and_dedup_against_active_paths_and_ids() {
        let v = serde_json::json!({
            "sessions": [
                { "path": "C:\\Sessions\\A.jsonl", "id": "s-a", "cwd": "C:\\dev\\proj", "firstMessage": "Hello world task", "modified": "2026-12-27T10:00:00Z", "created": "2026-12-27T09:00:00Z", "usage": { "inputTokens": 1200, "outputTokens": 50, "cost": 0.123 }, "model": { "provider": "anthropic", "modelId": "claude-sonnet-4" }, "messageCount": 7 },
                { "sessionPath": "C:\\Sessions\\B.jsonl", "id": "s-b", "cwd": "C:\\dev\\proj", "name": "Child task", "parentSessionPath": "C:\\Sessions\\A.jsonl", "modified": "2026-12-27T11:00:00Z", "cost": 0.05 },
                { "sessionFile": "C:\\Sessions\\A.jsonl", "id": "s-a-dup", "cwd": "C:\\other" }
            ]
        });
        let parsed = parse_saved_sessions_from_value(&v);
        assert_eq!(parsed.len(), 2, "duplicate normalized path must be deduped");
        assert_eq!(parsed[0].cost, Some(0.123));
        assert_eq!(parsed[0].name, "Hello world task", "title falls back to firstMessage");
        assert_eq!(parsed[0].model, "anthropic/claude-sonnet-4");
        assert_eq!(parsed[1].parent_session_path, "C:\\Sessions\\A.jsonl");

        // Active dedup by path (case-insensitive, slash-normalized) and by id.
        let mut active_paths = HashSet::new();
        active_paths.insert(norm_path_key("c:/sessions/a.jsonl"));
        let mut active_ids = HashSet::new();
        active_ids.insert("s-b".to_string());
        let inactive = merge_inactive_saved_sessions(&parsed, &active_paths, &active_ids);
        assert!(inactive.is_empty(), "both active-matching sessions must be excluded: {:?}", inactive);

        // When B is not active, B remains in inactive list.
        active_ids.clear();
        let inactive2 = merge_inactive_saved_sessions(&parsed, &active_paths, &active_ids);
        assert_eq!(inactive2.len(), 1);
        assert_eq!(inactive2[0].id, "s-b");
    }

    #[test]
    fn subagent_default_collapse_and_stable_keys() {
        assert!(is_subagent_group_expanded(None, 1, false));
        assert!(is_subagent_group_expanded(None, 5, false));
        assert!(!is_subagent_group_expanded(None, 6, false), "more than 5 children default collapsed");
        assert!(!is_subagent_group_expanded(None, 100, false));
        assert!(is_subagent_group_expanded(Some(true), 100, false), "explicit expand overrides default");
        assert!(!is_subagent_group_expanded(Some(false), 2, false), "explicit collapse overrides default");
        assert!(is_subagent_group_expanded(None, 50, true), "searching force-expands");

        assert_eq!(stable_subagent_key("C:\\A\\1.jsonl", "x", "C:\\w", 0, 10), "sf:c:/a/1.jsonl");
        assert_eq!(stable_subagent_key("", "my agent", "C:\\Work\\Proj\\", 0, 10), "nc:c:/work/proj:my agent");
        assert_eq!(stable_subagent_key("", "", "", 3, 10), "idx:10:3");
    }

    #[test]
    fn saved_children_map_links_by_parent_session_path() {
        let items = vec![
            mk_saved("C:/s/root.jsonl", "r", "root", "C:/w", "", 200, None),
            mk_saved("C:/s/c1.jsonl", "c1", "c1", "C:/w", "C:/s/root.jsonl", 100, None),
            mk_saved("C:/s/c2.jsonl", "c2", "c2", "C:/w", "C:/s/root.jsonl", 50, None),
            mk_saved("C:/s/c3.jsonl", "c3", "c3", "C:/w", "C:/missing.jsonl", 10, None),
        ];
        let map = build_saved_children_map(&items);
        assert_eq!(map[0], vec![1, 2]);
        assert!(map[1].is_empty());
        assert!(map[3].is_empty(), "unknown parent stays top-level (not lost)");
    }

    #[test]
    fn solve_menu_position_guards_nan_and_ancestor_flags_cap_depth() {
        let (x, y) = solve_menu_position(f32::NAN, f32::INFINITY, f32::NAN, 120.0, f32::NAN, 0.0);
        assert!(x.is_finite() && y.is_finite());

        let mut anc = Vec::new();
        for d in 1..=(MAX_INDENT_DEPTH + 4) {
            anc = extend_ancestor_flags(&anc, d, false);
        }
        assert_eq!(anc.len(), MAX_INDENT_DEPTH);
    }

    #[test]
    fn invalidate_saved_sessions_cache_clears_fetch_cooldown_and_error() {
        SAVED_SESSIONS_CACHE.with(|c| {
            let mut g = c.borrow_mut();
            g.last_fetch = Some(std::time::Instant::now());
            g.fetching = true;
            g.last_error = Some("stale error".into());
        });
        SAVED_CACHE_DIRTY.with(|d| d.set(false));

        invalidate_saved_sessions_cache();

        SAVED_SESSIONS_CACHE.with(|c| {
            let g = c.borrow();
            assert!(g.last_fetch.is_none(), "last_fetch must clear so reconnect refreshes immediately");
            assert!(!g.fetching, "fetching flag must clear on disconnect invalidation");
            assert!(g.last_error.is_none(), "stale error must clear on invalidation");
        });
        assert!(SAVED_CACHE_DIRTY.with(|d| d.get()));
    }

    #[test]
    fn clear_pending_opened_session_path_removes_matching_normalized_entry() {
        PENDING_OPENED_SESSION_PATHS.with(|p| {
            let mut v = p.borrow_mut();
            v.clear();
            v.push((r"C:\Work\SessionA.jsonl".into(), std::time::Instant::now()));
            v.push((r"C:\Work\SessionB.jsonl".into(), std::time::Instant::now()));
        });
        clear_pending_opened_session_path("c:/work/sessiona.jsonl");
        PENDING_OPENED_SESSION_PATHS.with(|p| {
            let v = p.borrow();
            assert_eq!(v.len(), 1);
            assert!(v[0].0.contains("SessionB"));
        });
    }

    #[test]
    fn update_saved_session_name_optimistic_matches_normalized_windows_paths() {
        SAVED_SESSIONS_CACHE.with(|c| {
            let mut g = c.borrow_mut();
            g.items.retain(|it| norm_path_key(&it.path) != norm_path_key(r"C:\Work\RenameTarget.jsonl"));
            g.items.push(SavedSessionItem {
                path: r"C:\Work\RenameTarget.jsonl".into(),
                id: "sid-rename-target".into(),
                name: "Old Saved Name".into(),
                cwd: r"C:\Work".into(),
                summary: String::new(),
                model: String::new(),
                parent_session_path: String::new(),
                parent_session_id: String::new(),
                created_ms: None,
                modified_ms: None,
                cost: None,
                input_tokens: None,
                context_percent: None,
                message_count: None,
                daemon_label: None,
                daemon_socket: None,
                has_explicit_name: true,
                has_all_messages_text: false,
                has_scheduled_jobs: false,
                is_subagent: false,
            });
        });
        SAVED_CACHE_DIRTY.with(|d| d.set(false));

        update_saved_session_name_optimistic("c:/work/renametarget.jsonl", "New Saved Name");
        assert!(SAVED_CACHE_DIRTY.with(|d| d.get()));
        let found = find_saved_item_by_path(r"C:\Work\RenameTarget.jsonl").expect("saved item");
        assert_eq!(found.name, "New Saved Name");

        // Re-applying identical name must not re-dirty the cache.
        SAVED_CACHE_DIRTY.with(|d| d.set(false));
        update_saved_session_name_optimistic("c:/work/renametarget.jsonl", "New Saved Name");
        assert!(!SAVED_CACHE_DIRTY.with(|d| d.get()));
    }

    struct TempDirGuard(std::path::PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Self {
            static COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
            let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let dir = std::env::temp_dir().join(format!(
                "pa-sidebar-b1e-{}-{}-{}",
                prefix,
                std::process::id(),
                seq
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create temp dir");
            Self(dir)
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn setup_test_gpui(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
        });
    }

    fn mk_active_session(name: &str, cwd: &str, parent_idx: Option<usize>) -> crate::mock::AgentSessionData {
        let mut s = crate::mock::AgentSessionData::new_pending(name, cwd);
        s.role = if parent_idx.is_some() {
            crate::mock::AgentRole::Child
        } else {
            crate::mock::AgentRole::Root
        };
        s.parent_idx = parent_idx;
        s.status = AgentStatus::Idle;
        s
    }

    fn register_active_session_file(
        ctrl: &crate::bridge_state::BridgeController,
        app: &mut PrimeAgentApp,
        idx: usize,
        active_sid: &str,
        persistent_sid: &str,
        session_file: &str,
    ) {
        app.session_id_to_index.insert(active_sid.to_string(), idx);
        if let Ok(mut ids) = ctrl.session_ids.lock() {
            ids.insert(idx, active_sid.to_string());
        }
        if let Ok(mut cache) = ctrl.session_list_cache.lock() {
            cache.insert(
                active_sid.to_string(),
                serde_json::json!({
                    "id": active_sid,
                    "activeSessionId": active_sid,
                    "sessionId": persistent_sid,
                    "sessionFile": session_file,
                }),
            );
        }
    }

    fn mk_saved_with_pid(
        path: &str,
        id: &str,
        name: &str,
        cwd: &str,
        parent_path: &str,
        parent_id: &str,
        modified_ms: i64,
    ) -> SavedSessionItem {
        let mut item = mk_saved(path, id, name, cwd, parent_path, modified_ms, None);
        item.parent_session_id = parent_id.to_string();
        item
    }

    #[gpui_kit::test]
    fn symlink_path_mismatch_and_uuid_fallback_attach_saved_children(cx: &mut gpui_kit::TestAppContext) {
        clear_for_daemon_switch();
        reset_for_reopen();
        setup_test_gpui(cx);

        let (app_entity, win_cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        let ctrl = std::sync::Arc::new(crate::bridge_state::BridgeController::new());

        let tmp = TempDirGuard::new("symlink");
        let real_prime = tmp.0.join("local-share").join("prime-agent").join("data").join("prime");
        let real_sessions = real_prime.join("agent").join("sessions");
        let real_artifacts = real_prime.join("agent").join("session-artifacts").join("sub");
        std::fs::create_dir_all(&real_sessions).unwrap();
        std::fs::create_dir_all(&real_artifacts).unwrap();

        #[cfg(unix)]
        let symlink_prime = {
            let link = tmp.0.join("dot-prime");
            std::os::unix::fs::symlink(&real_prime, &link).expect("create symlink");
            link
        };
        #[cfg(not(unix))]
        let symlink_prime = real_prime.clone();

        let active_uuid = "01a2d11f-a4f9-771d-a917-c1e0991e37cf";
        let active_real = real_sessions.join(format!("2026-05-01T10-00-00-000Z_{}.jsonl", active_uuid));
        let active_sym = symlink_prime
            .join("agent")
            .join("sessions")
            .join(format!("2026-05-01T10-00-00-000Z_{}.jsonl", active_uuid));
        let saved_child_of_active = real_artifacts.join("01a2d55d-4868-750a-99cc-36fdb23acf24.jsonl");

        let saved_parent_real = real_sessions.join("2026-05-01T09-00-00-000Z_11111111-2222-3333-4444-555555555555.jsonl");
        let saved_parent_sym = symlink_prime
            .join("agent")
            .join("sessions")
            .join("2026-05-01T09-00-00-000Z_11111111-2222-3333-4444-555555555555.jsonl");
        let saved_child_of_saved = real_artifacts.join("22222222-3333-4444-5555-666666666666.jsonl");

        for f in [&active_real, &saved_child_of_active, &saved_parent_real, &saved_child_of_saved] {
            std::fs::write(f, "{}\n").unwrap();
        }

        // Also test older-daemon fallback when paths do not exist on disk (e.g. remote host)
        // using explicit parent_session_id and unique trailing <uuid>.jsonl matching.
        let remote_uuid = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
        let remote_parent_path = format!("/remote-a/sessions/2026-05-01_{}.jsonl", remote_uuid);
        let remote_child_parent_path_mismatch = format!("/remote-b/sessions/2026-05-01_{}.jsonl", remote_uuid);
        let remote_child_path = "/remote-b/artifacts/child-uuid-fallback.jsonl".to_string();
        let remote_child_by_pid_path = "/remote-b/artifacts/child-pid.jsonl".to_string();

        // Ambiguous UUID across two distinct saved sessions must NOT falsely attach.
        let dup_uuid = "99999999-8888-7777-6666-555555555555";
        let dup_a = format!("/nonexistent-a/{}.jsonl", dup_uuid);
        let dup_b = format!("/nonexistent-b/{}.jsonl", dup_uuid);
        let dup_child = "/nonexistent-c/ambig-child.jsonl".to_string();
        let dup_parent_ref = format!("/nonexistent-other/{}.jsonl", dup_uuid);

        let saved_items = vec![
            // Duplicate of the active parent via realpath (active uses symlink): must dedup!
            mk_saved_with_pid(
                &active_real.to_string_lossy(),
                active_uuid,
                "active-root-dup",
                "/Users/dev/ws",
                "",
                "",
                900,
            ),
            // Child of active parent: parent_session_path is realpath, parent_session_id is EMPTY (old daemon)
            mk_saved_with_pid(
                &saved_child_of_active.to_string_lossy(),
                "01a2d55d-4868-750a-99cc-36fdb23acf24",
                "child-of-active-via-symlink",
                "/Users/dev/ws",
                &active_real.to_string_lossy(),
                "",
                850,
            ),
            // Saved parent via symlink path
            mk_saved_with_pid(
                &saved_parent_sym.to_string_lossy(),
                "11111111-2222-3333-4444-555555555555",
                "saved-parent-symlink",
                "/Users/dev/ws",
                "",
                "",
                800,
            ),
            // Child of saved parent via realpath and empty parent_session_id
            mk_saved_with_pid(
                &saved_child_of_saved.to_string_lossy(),
                "22222222-3333-4444-5555-666666666666",
                "child-of-saved-via-symlink",
                "/Users/dev/ws",
                &saved_parent_real.to_string_lossy(),
                "",
                750,
            ),
            // Remote saved parent + 2 children (one via unique filename UUID, one via parent_session_id)
            mk_saved_with_pid(
                &remote_parent_path,
                remote_uuid,
                "remote-saved-parent",
                "/Users/dev/ws",
                "",
                "",
                700,
            ),
            mk_saved_with_pid(
                &remote_child_path,
                "sid-remote-child-uuid",
                "child-via-filename-uuid",
                "/Users/dev/ws",
                &remote_child_parent_path_mismatch,
                "",
                650,
            ),
            mk_saved_with_pid(
                &remote_child_by_pid_path,
                "sid-remote-child-pid",
                "child-via-parent-id",
                "/Users/dev/ws",
                "/completely-different/unresolvable.jsonl",
                remote_uuid,
                640,
            ),
            // Ambiguous UUID test entries
            mk_saved_with_pid(&dup_a, "sid-dup-a", "dup-a", "/Users/dev/ws", "", "", 500),
            mk_saved_with_pid(&dup_b, "sid-dup-b", "dup-b", "/Users/dev/ws", "", "", 490),
            mk_saved_with_pid(&dup_child, "sid-dup-child", "ambig-child", "/Users/dev/ws", &dup_parent_ref, "", 480),
        ];

        let rows = app_entity.update(win_cx, |app, _cx| {
            app.sessions = vec![mk_active_session("active-root", "/Users/dev/ws", None)];
            app.bridge = Some(ctrl.clone());
            register_active_session_file(
                &ctrl,
                app,
                0,
                "act-root-0",
                active_uuid,
                &active_sym.to_string_lossy(),
            );
            build_flat_rows_with_saved(
                app,
                &HashMap::new(),
                "",
                &None,
                &HashSet::new(),
                &HashMap::new(),
                Some(&saved_items),
            )
        });

        // Active parent must NOT be duplicated as a SavedChildRow.
        assert!(
            !rows.iter().any(|r| matches!(r, FlatRow::SavedChildRow { item, .. } if item.name == "active-root-dup")),
            "active session opened via symlink must dedup against saved session via realpath"
        );

        // Verify child-of-active-via-symlink is nested at depth 1 right after active-root (AgentRow 0).
        let active_pos = rows
            .iter()
            .position(|r| matches!(r, FlatRow::AgentRow { session_idx: 0, depth: 0, has_subagents: true, .. }))
            .expect("active-root row with subagent");
        match &rows[active_pos + 1] {
            FlatRow::SavedChildRow { item, depth, show_elbow, .. } => {
                assert_eq!(item.name, "child-of-active-via-symlink");
                assert_eq!(*depth, 1);
                assert!(*show_elbow);
            }
            other => panic!("expected saved child nested beneath active parent, got {:?}", other),
        }

        // Verify child-of-saved-via-symlink is nested at depth 1 right after saved-parent-symlink.
        let sp_pos = rows
            .iter()
            .position(|r| matches!(r, FlatRow::SavedChildRow { item, depth: 0, has_children: true, .. } if item.name == "saved-parent-symlink"))
            .expect("saved-parent-symlink row");
        match &rows[sp_pos + 1] {
            FlatRow::SavedChildRow { item, depth, show_elbow, .. } => {
                assert_eq!(item.name, "child-of-saved-via-symlink");
                assert_eq!(*depth, 1);
                assert!(*show_elbow);
            }
            other => panic!("expected saved child nested beneath symlink saved parent, got {:?}", other),
        }

        // Verify both remote fallback children (unique filename UUID + explicit parent_session_id) attach at depth 1.
        let rp_pos = rows
            .iter()
            .position(|r| matches!(r, FlatRow::SavedChildRow { item, depth: 0, has_children: true, .. } if item.name == "remote-saved-parent"))
            .expect("remote-saved-parent row");
        let remote_children: Vec<(&str, usize)> = rows[rp_pos + 1..rp_pos + 3]
            .iter()
            .map(|r| match r {
                FlatRow::SavedChildRow { item, depth, .. } => (item.name.as_str(), *depth),
                other => panic!("expected remote child row, got {:?}", other),
            })
            .collect();
        assert_eq!(
            remote_children,
            vec![("child-via-filename-uuid", 1), ("child-via-parent-id", 1)]
        );

        // Verify ambiguous UUID stays top-level (depth 0) instead of falsely attaching.
        let ambig = rows
            .iter()
            .find(|r| matches!(r, FlatRow::SavedChildRow { item, .. } if item.name == "ambig-child"))
            .expect("ambig-child row");
        match ambig {
            FlatRow::SavedChildRow { depth, show_elbow, .. } => {
                assert_eq!(*depth, 0, "ambiguous UUID must stay top-level");
                assert!(!*show_elbow);
            }
            _ => unreachable!(),
        }
    }

    #[gpui_kit::test]
    fn cross_workspace_cwd_subagents_stay_nested_without_phantom_workspace(cx: &mut gpui_kit::TestAppContext) {
        clear_for_daemon_switch();
        reset_for_reopen();
        setup_test_gpui(cx);

        let (app_entity, win_cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        let ctrl = std::sync::Arc::new(crate::bridge_state::BridgeController::new());

        let saved_items = vec![
            // Saved child attached to active parent, but with a different cwd (/tmp/...)
            mk_saved_with_pid(
                "/sessions/saved-child-of-active.jsonl",
                "sid-saved-child-active",
                "saved-child-in-tmp",
                "/tmp/subagent-scratch",
                "/sessions/active-root.jsonl",
                "sid-active-root",
                900,
            ),
            // Standalone saved root in /Users/dev/project-alpha
            mk_saved_with_pid(
                "/sessions/saved-root.jsonl",
                "sid-saved-root",
                "saved-root",
                "/Users/dev/project-alpha",
                "",
                "",
                800,
            ),
            // Saved child of saved-root, also in /tmp/...
            mk_saved_with_pid(
                "/sessions/saved-child-of-saved.jsonl",
                "sid-saved-child-saved",
                "saved-child-of-saved-in-tmp",
                "/tmp/another-scratch",
                "/sessions/saved-root.jsonl",
                "sid-saved-root",
                700,
            ),
        ];

        let (rows, collapsed_rows) = app_entity.update(win_cx, |app, _cx| {
            app.sessions = vec![
                mk_active_session("active-root", "/Users/dev/project-alpha", None),
                mk_active_session("active-child-in-tmp", "/tmp/worktree-child", Some(0)),
                mk_active_session("active-grandchild-in-var", "/var/tmp/grandchild", Some(1)),
            ];
            app.bridge = Some(ctrl.clone());
            register_active_session_file(&ctrl, app, 0, "act-0", "sid-active-root", "/sessions/active-root.jsonl");
            register_active_session_file(&ctrl, app, 1, "act-1", "sid-active-child", "/sessions/active-child.jsonl");
            register_active_session_file(&ctrl, app, 2, "act-2", "sid-active-grand", "/sessions/active-grand.jsonl");

            let expanded = build_flat_rows_with_saved(
                app,
                &HashMap::new(),
                "",
                &None,
                &HashSet::new(),
                &HashMap::new(),
                Some(&saved_items),
            );
            let mut collapsed = HashSet::new();
            collapsed.insert("/users/dev/project-alpha".to_string());
            let coll = build_flat_rows_with_saved(
                app,
                &HashMap::new(),
                "",
                &None,
                &collapsed,
                &HashMap::new(),
                Some(&saved_items),
            );
            (expanded, coll)
        });

        let headers: Vec<(&str, usize, usize)> = rows
            .iter()
            .filter_map(|r| match r {
                FlatRow::ProjectHeader { key, count_visible, count_total, .. } => {
                    Some((key.as_str(), *count_visible, *count_total))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            headers,
            vec![("/users/dev/project-alpha", 6, 6)],
            "must NOT create phantom /tmp or /var/tmp workspace and must count all 6 sessions without double-counting"
        );

        // Verify exact tree nesting depths.
        let tree_shape: Vec<(String, usize, bool)> = rows
            .iter()
            .filter_map(|r| match r {
                FlatRow::AgentRow { session_idx, depth, show_elbow, .. } => {
                    Some((format!("agent:{}", session_idx), *depth, *show_elbow))
                }
                FlatRow::SavedChildRow { item, depth, show_elbow, .. } => {
                    Some((format!("saved:{}", item.name), *depth, *show_elbow))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            tree_shape,
            vec![
                ("agent:0".to_string(), 0, false),
                ("agent:1".to_string(), 1, true),
                ("agent:2".to_string(), 2, true),
                ("saved:saved-child-in-tmp".to_string(), 1, true),
                ("saved:saved-root".to_string(), 0, false),
                ("saved:saved-child-of-saved-in-tmp".to_string(), 1, true),
            ]
        );

        // When project is collapsed, count_visible & count_total still equal 6 and no child rows emit.
        assert_eq!(collapsed_rows.len(), 1);
        match &collapsed_rows[0] {
            FlatRow::ProjectHeader { key, collapsed, count_visible, count_total, .. } => {
                assert_eq!(key, "/users/dev/project-alpha");
                assert!(*collapsed);
                assert_eq!((*count_visible, *count_total), (6, 6));
            }
            other => panic!("expected collapsed ProjectHeader, got {:?}", other),
        }
    }

    #[gpui_kit::test]
    fn collapsed_saved_and_active_parents_never_flatten_children_and_expand_on_toggle(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        clear_for_daemon_switch();
        reset_for_reopen();
        setup_test_gpui(cx);

        let (app_entity, win_cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        let ctrl = std::sync::Arc::new(crate::bridge_state::BridgeController::new());

        let parent_path = "/sessions/audit-backend.jsonl";
        let mut saved_items = vec![mk_saved_with_pid(
            parent_path,
            "sid-audit-root",
            "audit-backend",
            "/Users/dev/backend",
            "",
            "",
            1000,
        )];
        for i in 1..=6 {
            saved_items.push(mk_saved_with_pid(
                &format!("/sessions/audit-child-{}.jsonl", i),
                &format!("sid-audit-child-{}", i),
                &format!("audit-child-{}", i),
                if i % 2 == 0 { "/tmp/sub-cwd" } else { "/Users/dev/backend" },
                parent_path,
                "sid-audit-root",
                900 - i as i64,
            ));
        }
        // Grandchild beneath child-1: also must NOT flatten when audit-backend is collapsed.
        saved_items.push(mk_saved_with_pid(
            "/sessions/audit-grandchild-1.jsonl",
            "sid-audit-grand-1",
            "audit-grandchild-1",
            "/tmp/grand-cwd",
            "/sessions/audit-child-1.jsonl",
            "sid-audit-child-1",
            800,
        ));

        // 1. Default collapsed (>5 children) on saved root.
        let (rows_collapsed, rows_expanded) = app_entity.update(win_cx, |app, _cx| {
            app.sessions.clear();
            let collapsed = build_flat_rows_with_saved(
                app,
                &HashMap::new(),
                "",
                &None,
                &HashSet::new(),
                &HashMap::new(),
                Some(&saved_items),
            );
            let mut overrides = HashMap::new();
            overrides.insert(format!("saved:{}", norm_path_key(parent_path)), true);
            let expanded = build_flat_rows_with_saved(
                app,
                &HashMap::new(),
                "",
                &None,
                &HashSet::new(),
                &overrides,
                Some(&saved_items),
            );
            (collapsed, expanded)
        });

        // Collapsed: ONLY ProjectHeader + 1 SavedChildRow (audit-backend, hidden_child_count = 6).
        let saved_rows_collapsed: Vec<&FlatRow> = rows_collapsed
            .iter()
            .filter(|r| matches!(r, FlatRow::SavedChildRow { .. }))
            .collect();
        assert_eq!(
            saved_rows_collapsed.len(),
            1,
            "collapsed saved children must NEVER be flattened to root: {:?}",
            saved_rows_collapsed
        );
        match saved_rows_collapsed[0] {
            FlatRow::SavedChildRow {
                item,
                depth,
                has_children,
                children_expanded,
                hidden_child_count,
                ..
            } => {
                assert_eq!(item.name, "audit-backend");
                assert_eq!(*depth, 0);
                assert!(*has_children);
                assert!(!*children_expanded);
                assert_eq!(*hidden_child_count, 6);
            }
            _ => unreachable!(),
        }
        match &rows_collapsed[0] {
            FlatRow::ProjectHeader { key, count_visible, count_total, .. } => {
                assert_eq!(key, "/users/dev/backend");
                assert_eq!((*count_visible, *count_total), (8, 8));
            }
            other => panic!("expected ProjectHeader, got {:?}", other),
        }

        // Expanded: root at depth 0, all 6 children at depth 1, grandchild at depth 2.
        let expanded_items: Vec<(&str, usize)> = rows_expanded
            .iter()
            .filter_map(|r| match r {
                FlatRow::SavedChildRow { item, depth, .. } => Some((item.name.as_str(), *depth)),
                _ => None,
            })
            .collect();
        assert_eq!(expanded_items.len(), 8);
        assert_eq!(expanded_items[0], ("audit-backend", 0));
        let depth1_count = expanded_items.iter().filter(|(_, d)| *d == 1).count();
        let depth2_count = expanded_items.iter().filter(|(_, d)| *d == 2).count();
        assert_eq!(depth1_count, 6, "all 6 children must appear nested at depth 1");
        assert_eq!(depth2_count, 1, "grandchild must appear nested at depth 2");

        // 2. Active parent with 6 attached saved children (default collapsed) + toggle expanded.
        let mut active_attached_saved = Vec::new();
        for i in 1..=6 {
            active_attached_saved.push(mk_saved_with_pid(
                &format!("/sessions/active-sub-{}.jsonl", i),
                &format!("sid-active-sub-{}", i),
                &format!("active-sub-{}", i),
                "/tmp/active-sub-cwd",
                "/sessions/active-parent.jsonl",
                "sid-active-parent",
                700 - i as i64,
            ));
        }

        let (act_collapsed, act_expanded) = app_entity.update(win_cx, |app, _cx| {
            app.sessions = vec![mk_active_session("active-parent", "/Users/dev/backend", None)];
            app.bridge = Some(ctrl.clone());
            register_active_session_file(
                &ctrl,
                app,
                0,
                "act-parent",
                "sid-active-parent",
                "/sessions/active-parent.jsonl",
            );
            let coll = build_flat_rows_with_saved(
                app,
                &HashMap::new(),
                "",
                &None,
                &HashSet::new(),
                &HashMap::new(),
                Some(&active_attached_saved),
            );
            let active_key = coll
                .iter()
                .find_map(|r| match r {
                    FlatRow::AgentRow { subagent_key, .. } => Some(subagent_key.clone()),
                    _ => None,
                })
                .expect("active parent row");
            let mut overrides = HashMap::new();
            overrides.insert(active_key, true);
            let exp = build_flat_rows_with_saved(
                app,
                &HashMap::new(),
                "",
                &None,
                &HashSet::new(),
                &overrides,
                Some(&active_attached_saved),
            );
            (coll, exp)
        });

        assert!(
            !act_collapsed.iter().any(|r| matches!(r, FlatRow::SavedChildRow { .. })),
            "collapsed active parent must NOT flatten its 6 attached saved children"
        );
        match act_collapsed.iter().find(|r| matches!(r, FlatRow::AgentRow { .. })).unwrap() {
            FlatRow::AgentRow {
                has_subagents,
                subagents_expanded,
                hidden_subagent_count,
                ..
            } => {
                assert!(*has_subagents);
                assert!(!*subagents_expanded);
                assert_eq!(*hidden_subagent_count, 6);
            }
            _ => unreachable!(),
        }
        let exp_saved_depths: Vec<usize> = act_expanded
            .iter()
            .filter_map(|r| match r {
                FlatRow::SavedChildRow { depth, .. } => Some(*depth),
                _ => None,
            })
            .collect();
        assert_eq!(exp_saved_depths, vec![1, 1, 1, 1, 1, 1]);
    }

    #[gpui_kit::test]
    fn disconnected_saved_and_active_cycles_recover_safely_without_losing_sessions(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        clear_for_daemon_switch();
        reset_for_reopen();
        setup_test_gpui(cx);

        let (app_entity, win_cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));

        // Disconnected saved cycle A <-> B plus tail C -> B, with mixed cwds.
        let saved_cycle = vec![
            mk_saved_with_pid(
                "/sessions/cycle-a.jsonl",
                "sid-cycle-a",
                "cycle-a",
                "/Users/dev/cycle-ws",
                "/sessions/cycle-b.jsonl",
                "sid-cycle-b",
                300,
            ),
            mk_saved_with_pid(
                "/sessions/cycle-b.jsonl",
                "sid-cycle-b",
                "cycle-b-needle",
                "/tmp/cycle-other-cwd",
                "/sessions/cycle-a.jsonl",
                "sid-cycle-a",
                200,
            ),
            mk_saved_with_pid(
                "/sessions/cycle-c.jsonl",
                "sid-cycle-c",
                "cycle-c-tail",
                "/tmp/cycle-tail-cwd",
                "/sessions/cycle-b.jsonl",
                "sid-cycle-b",
                100,
            ),
        ];

        let (rows, filtered_rows) = app_entity.update(win_cx, |app, _cx| {
            // Also include an active 2-cycle (0 <-> 1)
            app.sessions = vec![
                mk_active_session("act-cycle-0", "/Users/dev/cycle-ws", Some(1)),
                mk_active_session("act-cycle-1", "/tmp/act-cycle-other", Some(0)),
            ];
            let all = build_flat_rows_with_saved(
                app,
                &HashMap::new(),
                "",
                &None,
                &HashSet::new(),
                &HashMap::new(),
                Some(&saved_cycle),
            );
            let filt = build_flat_rows_with_saved(
                app,
                &HashMap::new(),
                "needle",
                &None,
                &HashSet::new(),
                &HashMap::new(),
                Some(&saved_cycle),
            );
            (all, filt)
        });

        let project_keys: Vec<&str> = rows
            .iter()
            .filter_map(|r| match r {
                FlatRow::ProjectHeader { key, .. } => Some(key.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(project_keys, vec!["/users/dev/cycle-ws"]);

        let emitted_active: Vec<usize> = rows
            .iter()
            .filter_map(|r| match r {
                FlatRow::AgentRow { session_idx, .. } => Some(*session_idx),
                _ => None,
            })
            .collect();
        assert_eq!(emitted_active, vec![0, 1], "both active cycle nodes must emit once");

        let emitted_saved: Vec<&str> = rows
            .iter()
            .filter_map(|r| match r {
                FlatRow::SavedChildRow { item, .. } => Some(item.name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            emitted_saved,
            vec!["cycle-a", "cycle-b-needle", "cycle-c-tail"],
            "all saved cycle and tail nodes must emit once with zero loss"
        );

        let filtered_saved: Vec<&str> = filtered_rows
            .iter()
            .filter_map(|r| match r {
                FlatRow::SavedChildRow { item, .. } => Some(item.name.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(
            filtered_saved,
            vec!["cycle-a", "cycle-b-needle"],
            "search query matching non-root cycle node must preserve cycle root context"
        );
    }

    #[gpui_kit::test]
    fn reset_for_reopen_and_clear_for_daemon_switch_reset_state(cx: &mut gpui_kit::TestAppContext) {
        setup_test_gpui(cx);
        let (_app_entity, win_cx) = cx.add_window_view(|window, cx| {
            let filter_ent = cx.new(|cx| InputState::new(window, cx));
            let rename_ent = cx.new(|cx| InputState::new(window, cx));
            let focus = cx.focus_handle();
            with_view(|v| {
                v.filter_input = Some(filter_ent);
                v.rename_input = Some(rename_ent);
                v.rename_target = Some(("agent".into(), "0".into()));
                v.menu_focus = Some(focus);
                v.metric_menu_open = true;
            });
            PrimeAgentApp::new(window, cx)
        });
        let _ = win_cx;

        SAVED_POLL_STARTED.with(|s| s.set(true));
        let gen_before = SAVED_POLL_GEN.with(|g| g.get());
        CANONICAL_PATH_CACHE.with(|c| {
            c.borrow_mut().insert("/a".into(), "/b".into());
        });

        reset_for_reopen();

        assert!(!SAVED_POLL_STARTED.with(|s| s.get()), "reset_for_reopen must reset SAVED_POLL_STARTED");
        assert_ne!(SAVED_POLL_GEN.with(|g| g.get()), gen_before, "reset_for_reopen must bump SAVED_POLL_GEN");
        assert!(CANONICAL_PATH_CACHE.with(|c| c.borrow().is_empty()));
        read_view(|v| {
            assert!(v.filter_input.is_none());
            assert!(v.rename_input.is_none());
            assert!(v.rename_target.is_none());
            assert!(v.menu_focus.is_none());
            assert!(!v.metric_menu_open);
        });

        // Now populate daemon-scoped state and test clear_for_daemon_switch().
        ensure_saved_result_receiver();
        let old_tx = SAVED_TX_GLOBAL.with(|g| g.borrow().clone()).expect("saved tx");
        SAVED_SESSIONS_CACHE.with(|c| {
            let mut g = c.borrow_mut();
            g.items.push(mk_saved("/sessions/old.jsonl", "old", "old", "/tmp", "", 100, None));
            g.last_fetch = Some(std::time::Instant::now());
            g.fetching = true;
            g.last_error = Some("old daemon err".into());
        });
        SAVED_CACHE_DIRTY.with(|d| d.set(false));
        HIDDEN_SAVED_PATHS.with(|h| {
            h.borrow_mut().insert("/sessions/hidden.jsonl".into());
        });
        PENDING_OPENED_SESSION_PATHS.with(|p| {
            p.borrow_mut().push(("/sessions/pending.jsonl".into(), std::time::Instant::now()));
        });
        SAVED_OPEN_REFRESH_THROTTLE.with(|t| *t.borrow_mut() = Some(std::time::Instant::now()));
        OPTIMISTIC_SAVED_OPEN_NOTICE.with(|n| {
            *n.borrow_mut() = Some(OptimisticSavedOpenNotice {
                path: "/sessions/pending.jsonl".into(),
                name: "pending".into(),
                started_at: std::time::Instant::now(),
                error: None,
            });
        });
        CANONICAL_PATH_CACHE.with(|c| {
            c.borrow_mut().insert("/x".into(), "/y".into());
        });

        clear_for_daemon_switch();

        SAVED_SESSIONS_CACHE.with(|c| {
            let g = c.borrow();
            assert!(g.items.is_empty());
            assert!(g.last_fetch.is_none());
            assert!(!g.fetching);
            assert!(g.last_error.is_none());
        });
        assert!(SAVED_CACHE_DIRTY.with(|d| d.get()));
        assert!(HIDDEN_SAVED_PATHS.with(|h| h.borrow().is_empty()));
        assert!(PENDING_OPENED_SESSION_PATHS.with(|p| p.borrow().is_empty()));
        assert!(SAVED_OPEN_REFRESH_THROTTLE.with(|t| t.borrow().is_none()));
        assert!(OPTIMISTIC_SAVED_OPEN_NOTICE.with(|n| n.borrow().is_none()));
        assert!(CANONICAL_PATH_CACHE.with(|c| c.borrow().is_empty()));
        assert!(
            old_tx.send(SavedFetchMsg::Done { result: Ok(Vec::new()) }).is_err(),
            "prior daemon worker channel must be dropped on daemon switch"
        );
    }

    #[test]
    fn parse_saved_sessions_strips_no_messages_placeholder_from_name_and_summary() {
        let v = serde_json::json!({
            "sessions": [
                {
                    "path": "/sessions/empty-1.jsonl",
                    "id": "empty-1",
                    "cwd": "/repo",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "allMessagesText": ""
                },
                {
                    "path": "/sessions/fallback-summary.jsonl",
                    "id": "fallback-summary",
                    "cwd": "/repo",
                    "name": "  (No Messages)  ",
                    "firstMessage": "(no messages)",
                    "summary": "  Real   summary
from assistant  ",
                    "messageCount": 1
                },
                {
                    "path": "/sessions/named-empty.jsonl",
                    "id": "named-empty",
                    "cwd": "/repo",
                    "sessionName": "Pinned Empty Scratchpad",
                    "firstMessage": "(no messages)",
                    "messageCount": 0
                }
            ]
        });
        let parsed = parse_saved_sessions_from_value(&v);
        assert_eq!(parsed.len(), 3);

        assert_eq!(parsed[0].name, "Empty session");
        assert_eq!(parsed[0].summary, "");
        assert!(!parsed[0].has_explicit_name);

        assert_eq!(parsed[1].name, "Real summary from assistant");
        assert_eq!(parsed[1].summary, "Real summary from assistant");
        assert!(!parsed[1].has_explicit_name);

        assert_eq!(parsed[2].name, "Pinned Empty Scratchpad");
        assert_eq!(parsed[2].summary, "");
        assert!(parsed[2].has_explicit_name);
    }

    #[test]
    fn merge_filters_abandoned_empty_saved_sessions_and_retains_meaningful_ones() {
        let v = serde_json::json!({
            "sessions": [
                {
                    "path": "/s/abandoned-a.jsonl",
                    "id": "abandoned-a",
                    "cwd": "/repo",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "allMessagesText": "",
                    "usage": { "cost": 0.0, "inputTokens": 0 },
                    "modifiedAt": 900
                },
                {
                    "path": "/s/abandoned-null-count.jsonl",
                    "id": "abandoned-null-count",
                    "cwd": "/repo",
                    "firstMessage": "(no messages)",
                    "modifiedAt": 850
                },
                {
                    "path": "/s/with-messages.jsonl",
                    "id": "with-messages",
                    "cwd": "/repo",
                    "messageCount": 2,
                    "firstMessage": "(no messages)",
                    "modifiedAt": 100
                },
                {
                    "path": "/s/with-name.jsonl",
                    "id": "with-name",
                    "cwd": "/repo",
                    "name": "Named draft",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "modifiedAt": 200
                },
                {
                    "path": "/s/with-first-msg.jsonl",
                    "id": "with-first-msg",
                    "cwd": "/repo",
                    "messageCount": 0,
                    "firstMessage": "Investigate memory leak",
                    "modifiedAt": 300
                },
                {
                    "path": "/s/with-all-text.jsonl",
                    "id": "with-all-text",
                    "cwd": "/repo",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "allMessagesText": "Tool output transcript",
                    "modifiedAt": 350
                },
                {
                    "path": "/s/with-cost.jsonl",
                    "id": "with-cost",
                    "cwd": "/repo",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "usage": { "cost": 0.002 },
                    "modifiedAt": 400
                },
                {
                    "path": "/s/with-tokens.jsonl",
                    "id": "with-tokens",
                    "cwd": "/repo",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "usage": { "inputTokens": 42 },
                    "modifiedAt": 450
                },
                {
                    "path": "/s/with-active-hb.jsonl",
                    "id": "with-active-hb",
                    "cwd": "/repo",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "hasActiveHeartbeat": true,
                    "modifiedAt": 500
                },
                {
                    "path": "/s/with-reg-hb.jsonl",
                    "id": "with-reg-hb",
                    "cwd": "/repo",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "hasRegisteredHeartbeat": true,
                    "modifiedAt": 520
                },
                {
                    "path": "/s/with-cron.jsonl",
                    "id": "with-cron",
                    "cwd": "/repo",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "hasRegisteredCronJob": true,
                    "modifiedAt": 540
                },
                {
                    "path": "/s/with-paused-hb.jsonl",
                    "id": "with-paused-hb",
                    "cwd": "/repo",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "heartbeat": { "activeCount": 0, "pausedCount": 1 },
                    "modifiedAt": 560
                },
                {
                    "path": "/s/with-rlm-depth.jsonl",
                    "id": "with-rlm-depth",
                    "cwd": "/repo",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "rlmDepth": 1,
                    "modifiedAt": 580
                },
                {
                    "path": "/s/with-runtime-subagent.jsonl",
                    "id": "with-runtime-subagent",
                    "cwd": "/repo",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "runtimeKind": "subagent",
                    "modifiedAt": 600
                },
                {
                    "path": "/s/legacy-no-count.jsonl",
                    "id": "legacy-no-count",
                    "cwd": "/repo",
                    "summary": "Legacy summary without messageCount",
                    "modifiedAt": 620
                }
            ]
        });

        let parsed = parse_saved_sessions_from_value(&v);
        let inactive = merge_inactive_saved_sessions(&parsed, &HashSet::new(), &HashSet::new());
        let ids: Vec<&str> = inactive.iter().map(|it| it.id.as_str()).collect();

        assert!(!ids.contains(&"abandoned-a"), "abandoned zero-message session must be filtered out");
        assert!(
            !ids.contains(&"abandoned-null-count"),
            "empty session without messageCount or real title must be filtered out"
        );
        assert_eq!(
            ids,
            vec![
                "legacy-no-count",
                "with-runtime-subagent",
                "with-rlm-depth",
                "with-paused-hb",
                "with-cron",
                "with-reg-hb",
                "with-active-hb",
                "with-tokens",
                "with-cost",
                "with-all-text",
                "with-first-msg",
                "with-name",
                "with-messages",
            ],
            "all meaningful saved sessions must be retained and sorted most-recently-modified first"
        );
    }

    #[test]
    fn empty_saved_ancestors_are_retained_for_saved_and_live_subagents() {
        let v = serde_json::json!({
            "sessions": [
                {
                    "path": "/s/abandoned-orphan.jsonl",
                    "id": "abandoned-orphan",
                    "cwd": "/repo",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "modifiedAt": 900
                },
                {
                    "path": "/s/empty-grandparent.jsonl",
                    "id": "empty-grandparent",
                    "cwd": "/repo",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "modifiedAt": 100
                },
                {
                    "path": "/s/empty-parent.jsonl",
                    "id": "empty-parent",
                    "cwd": "/repo",
                    "parentSessionPath": "/s/empty-grandparent.jsonl",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "modifiedAt": 200
                },
                {
                    "path": "/s/saved-leaf.jsonl",
                    "id": "saved-leaf",
                    "cwd": "/repo",
                    "parentSessionPath": "/s/empty-parent.jsonl",
                    "messageCount": 3,
                    "firstMessage": "Leaf work",
                    "modifiedAt": 300
                },
                {
                    "path": "/s/empty-live-parent.jsonl",
                    "id": "empty-live-parent",
                    "cwd": "/repo",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "modifiedAt": 400
                },
                {
                    "path": "/s/live-child.jsonl",
                    "id": "live-child",
                    "cwd": "/repo",
                    "parentSessionPath": "/s/empty-live-parent.jsonl",
                    "messageCount": 1,
                    "firstMessage": "Live subagent",
                    "modifiedAt": 500
                },
                {
                    "path": "/s/empty-cache-live-parent.jsonl",
                    "id": "empty-cache-live-parent",
                    "cwd": "/repo",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "modifiedAt": 450
                }
            ]
        });

        let parsed = parse_saved_sessions_from_value(&v);
        let mut active_paths = HashSet::new();
        active_paths.insert(norm_path_key("/s/live-child.jsonl"));
        let active_parent_refs = vec![(
            "/s/empty-cache-live-parent.jsonl".to_string(),
            String::new(),
        )];

        let inactive = merge_inactive_saved_sessions_with_preserved_parents(
            &parsed,
            &active_paths,
            &HashSet::new(),
            &active_parent_refs,
        );
        let by_id: HashMap<&str, &SavedSessionItem> =
            inactive.iter().map(|it| (it.id.as_str(), it)).collect();

        assert!(!by_id.contains_key("abandoned-orphan"));
        assert!(!by_id.contains_key("live-child"), "live child must not duplicate in inactive list");
        assert!(by_id.contains_key("saved-leaf"));
        assert!(by_id.contains_key("empty-parent"));
        assert!(by_id.contains_key("empty-grandparent"));
        assert!(by_id.contains_key("empty-live-parent"));
        assert!(by_id.contains_key("empty-cache-live-parent"));

        for ancestor_id in ["empty-grandparent", "empty-parent", "empty-live-parent", "empty-cache-live-parent"] {
            let item = by_id[ancestor_id];
            assert_eq!(
                display_saved_session_title(&item.name, &item.summary),
                "Empty session",
                "retained empty ancestor {ancestor_id} must display clean fallback, never (no messages)"
            );
            assert_eq!(sanitize_preview_subtitle(&item.summary), "");
        }
    }

    #[gpui_kit::test]
    fn live_subagent_in_bridge_cache_preserves_empty_saved_ancestor_in_flat_rows(
        cx: &mut gpui_kit::TestAppContext,
    ) {
        clear_for_daemon_switch();
        reset_for_reopen();
        setup_test_gpui(cx);

        let (app_entity, win_cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        let ctrl = std::sync::Arc::new(crate::bridge_state::BridgeController::new());

        if let Ok(mut cache) = ctrl.session_list_cache.lock() {
            cache.insert(
                "act-sub".into(),
                serde_json::json!({
                    "activeSessionId": "act-sub",
                    "sessionId": "sid-sub",
                    "sessionFile": "/repo/.sessions/live-sub.jsonl",
                    "parentSessionPath": "/repo/.sessions/empty-root.jsonl",
                    "parentSessionId": "sid-empty-root",
                    "cwd": "/repo",
                    "runtimeKind": "subagent",
                    "rlmDepth": 1
                }),
            );
        }

        let saved_json = serde_json::json!({
            "sessions": [
                {
                    "path": "/repo/.sessions/empty-root.jsonl",
                    "id": "sid-empty-root",
                    "cwd": "/repo",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "modifiedAt": 200
                },
                {
                    "path": "/repo/.sessions/abandoned-empty.jsonl",
                    "id": "sid-abandoned",
                    "cwd": "/abandoned-workspace",
                    "messageCount": 0,
                    "firstMessage": "(no messages)",
                    "modifiedAt": 300
                }
            ]
        });
        let parsed = parse_saved_sessions_from_value(&saved_json);

        win_cx.update(|_w, cx| {
            app_entity.update(cx, |app, _cx| {
                app.bridge = Some(ctrl.clone());
                let mut live = crate::mock::AgentSessionData::new_pending("(no messages)", "/repo");
                live.status = AgentStatus::Idle;
                live.summary = "(no messages)".into();
                app.sessions = vec![live];
                app.session_id_to_index.insert("act-sub".into(), 0);
                if let Ok(mut ids) = ctrl.session_ids.lock() {
                    ids.insert(0, "act-sub".into());
                }

                let rows = build_flat_rows_with_saved(
                    app,
                    &HashMap::new(),
                    "",
                    &None,
                    &HashSet::new(),
                    &HashMap::new(),
                    Some(&parsed),
                );

                let saved_ids: Vec<&str> = rows
                    .iter()
                    .filter_map(|r| match r {
                        FlatRow::SavedChildRow { item, .. } => Some(item.id.as_str()),
                        _ => None,
                    })
                    .collect();
                assert!(
                    saved_ids.contains(&"sid-empty-root"),
                    "empty saved parent of live subagent must remain visible: {:?}",
                    saved_ids
                );
                assert!(
                    !saved_ids.contains(&"sid-abandoned"),
                    "unrelated abandoned empty saved session must be hidden: {:?}",
                    saved_ids
                );

                let project_keys: Vec<&str> = rows
                    .iter()
                    .filter_map(|r| match r {
                        FlatRow::ProjectHeader { key, .. } => Some(key.as_str()),
                        _ => None,
                    })
                    .collect();
                assert!(
                    !project_keys.iter().any(|k| k.contains("abandoned-workspace")),
                    "abandoned empty saved session must not create a phantom workspace group: {:?}",
                    project_keys
                );

                // Searching "no messages" must not match the live or saved placeholder rows.
                assert!(!matches_query(app, 0, "no messages"));
            });
        });
    }

    #[test]
    fn live_and_saved_title_and_tooltip_helpers_sanitize_placeholders() {
        assert_eq!(display_live_session_title("", ""), "New session");
        assert_eq!(display_live_session_title("   ", "(no messages)"), "New session");
        assert_eq!(display_live_session_title("(no messages)", ""), "New session");
        assert_eq!(display_live_session_title("  (NO MESSAGES) ", " (no messages) "), "New session");
        assert_eq!(
            display_live_session_title("(no messages)", "  Investigate   timeout  "),
            "Investigate timeout"
        );
        assert_eq!(
            display_live_session_title("Fix sidebar flicker", "(no messages)"),
            "Fix sidebar flicker"
        );

        assert_eq!(display_saved_session_title("", ""), "Empty session");
        assert_eq!(display_saved_session_title("(no messages)", "(no messages)"), "Empty session");
        assert_eq!(
            display_saved_session_title("", "  First prompt line  "),
            "First prompt line"
        );
        assert_eq!(
            display_saved_session_title("Saved work", "Summary"),
            "Saved work"
        );

        assert_eq!(sanitize_preview_subtitle(""), "");
        assert_eq!(sanitize_preview_subtitle("   "), "");
        assert_eq!(sanitize_preview_subtitle("(no messages)"), "");
        assert_eq!(sanitize_preview_subtitle("  (No Messages)
"), "");
        assert_eq!(sanitize_preview_subtitle("  hello   world
again "), "hello world again");
    }

    #[test]
    fn search_query_no_messages_does_not_match_placeholder_sessions() {
        let mut raw_placeholder = mk_saved(
            "/s/empty.jsonl",
            "empty-1",
            "(no messages)",
            "/repo",
            "",
            100,
            None,
        );
        raw_placeholder.summary = "(no messages)".to_string();
        raw_placeholder.message_count = Some(0);
        raw_placeholder.has_explicit_name = false;

        let parsed_empty = &parse_saved_sessions_from_value(&serde_json::json!({
            "sessions": [{
                "path": "/s/parsed-empty.jsonl",
                "id": "empty-2",
                "cwd": "/repo",
                "messageCount": 0,
                "firstMessage": "(no messages)"
            }]
        }))[0];

        let real_item = &parse_saved_sessions_from_value(&serde_json::json!({
            "sessions": [{
                "path": "/s/real.jsonl",
                "id": "real-1",
                "cwd": "/repo",
                "messageCount": 2,
                "firstMessage": "Debug no messages bug in sidebar"
            }]
        }))[0];

        assert!(!saved_item_matches_query(&raw_placeholder, "no messages"));
        assert!(!saved_item_matches_query(parsed_empty, "no messages"));
        assert!(saved_item_matches_query(real_item, "no messages"));
    }
}

#[cfg(all(test, feature = "test-support"))]
pub(crate) fn test_seed_saved_session_for_test(path: &str, name: &str) {
    SAVED_SESSIONS_CACHE.with(|c| {
        let mut g = c.borrow_mut();
        g.items.retain(|it| norm_path_key(&it.path) != norm_path_key(path));
        g.items.push(SavedSessionItem {
            path: path.to_string(),
            id: format!("sid-{:016x}", stable_hash(path)),
            name: name.to_string(),
            cwd: "C:\\test\\ws".to_string(),
            summary: "Saved summary".to_string(),
            model: "anthropic/claude-sonnet-4".to_string(),
            parent_session_path: String::new(),
            parent_session_id: String::new(),
            created_ms: None,
            modified_ms: None,
            cost: None,
            input_tokens: None,
            context_percent: None,
            message_count: Some(5),
            daemon_label: Some("Desktop".to_string()),
            daemon_socket: None,
            has_explicit_name: !is_placeholder_session_text(name),
            has_all_messages_text: false,
            has_scheduled_jobs: false,
            is_subagent: false,
        });
    });
}

#[cfg(all(test, feature = "test-support"))]
pub(crate) fn open_saved_session_path_for_test(app: &mut PrimeAgentApp, path: &str, cx: &mut Context<PrimeAgentApp>) {
    open_saved_session_path(app, path, cx);
}

/// Snapshot cached saved session entry as JSON for optimistic-delete rollback.
pub fn find_saved_item_json_for_test_pub(path: &str) -> Option<serde_json::Value> {
    find_saved_item_by_path(path).map(|it| {
        serde_json::json!({
            "path": it.path,
            "sessionPath": it.path,
            "id": it.id,
            "sessionId": it.id,
            "name": if it.has_explicit_name { it.name.as_str() } else { "" },
            "sessionName": if it.has_explicit_name { it.name.as_str() } else { "" },
            "summary": it.summary,
            "cwd": it.cwd,
            "model": it.model,
            "parentSessionPath": it.parent_session_path,
            "parentSessionId": it.parent_session_id,
            "cost": it.cost,
            "messageCount": it.message_count,
            "hasRegisteredHeartbeat": it.has_scheduled_jobs,
            "runtimeKind": if it.is_subagent { serde_json::Value::String("subagent".into()) } else { serde_json::Value::Null },
            "daemonLabel": it.daemon_label,
        })
    })
}
