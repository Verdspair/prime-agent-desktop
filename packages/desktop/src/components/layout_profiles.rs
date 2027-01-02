//! User layout profiles (saved custom `TileNode` trees persisted to disk).
//!
//! Design notes:
//! - Built-in presets (Focus / Command / Debug) are starting templates, exposed
//!   only inside a small `Templates` strip. There is no top-level Restore button.
//! - Users save their current free-form tiled tree as a named `LayoutProfile`
//!   in the desktop config directory (`layout_profiles.json`). Saving or applying a profile only touches
//!   `TileNode` structure and `bindings`; it never kills or restarts an Agent.
//! - `TileNode` in `state.rs` only derives `Clone, Debug` (no `Serialize` /
//!   `Deserialize`). `SerializableNode` is a lossless pure-data mirror of it.
//!   It also accepts the external `presets.json` JSON schema (`type`, `direction`,
//!   `pane_type` with lowercase rename_all) on deserialize for hand-authored files.

use std::cell::RefCell;
use std::collections::HashSet;

use serde::{Deserialize, Serialize};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::Sizable;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{
    div, prelude::*, px, App, Context, Entity, FontWeight, Hsla, MouseButton, SharedString,
    WeakEntity, Window,
};

use crate::icons::icon;
use crate::state::{PaneType, TileNode};
use crate::theme::ThemePalette;

pub const PROFILES_FILENAME: &str = "layout_profiles.json";

// ---------------------------------------------------------------------------
// Pure serializable mirror of TileNode
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SerializableNode {
    #[serde(rename = "type")]
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_type: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_idx: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub horizontal: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ratio: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first: Option<Box<SerializableNode>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub second: Option<Box<SerializableNode>>,
    // Compatibility fields when importing preset-shaped JSON (`direction`, `children`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direction: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub children: Option<Vec<SerializableNode>>,
}

fn pane_type_to_str(p: &PaneType) -> &'static str {
    match p {
        PaneType::Conversation => "conversation",
        PaneType::Inspect => "inspect",
        PaneType::Trace => "trace",
        PaneType::Graph => "graph",
        PaneType::Widget => "widget",
    }
}

fn pane_type_from_str(s: &str) -> PaneType {
    match s.to_ascii_lowercase().as_str() {
        "inspect" => PaneType::Inspect,
        "trace" => PaneType::Trace,
        "graph" => PaneType::Graph,
        "widget" => PaneType::Widget,
        _ => PaneType::Conversation,
    }
}

pub fn to_serializable(tree: &TileNode) -> SerializableNode {
    match tree {
        TileNode::Leaf { id, pane_type, agent_idx } => SerializableNode {
            kind: "leaf".to_string(),
            id: Some(id.clone()),
            pane_type: Some(pane_type_to_str(pane_type).to_string()),
            agent_idx: Some(*agent_idx),
            horizontal: None,
            ratio: None,
            first: None,
            second: None,
            direction: None,
            children: None,
        },
        TileNode::Split { horizontal, ratio, first, second } => SerializableNode {
            kind: "split".to_string(),
            id: None,
            pane_type: None,
            agent_idx: None,
            horizontal: Some(*horizontal),
            ratio: Some(*ratio),
            first: Some(Box::new(to_serializable(first))),
            second: Some(Box::new(to_serializable(second))),
            direction: None,
            children: None,
        },
    }
}

pub fn from_serializable(s: &SerializableNode) -> Result<TileNode, String> {
    if s.kind.eq_ignore_ascii_case("split") {
        let horizontal = match (&s.horizontal, &s.direction) {
            (Some(h), _) => *h,
            (None, Some(d)) => d != "column",
            (None, None) => true,
        };
        let ratio = s.ratio.unwrap_or(0.5);
        if let (Some(first), Some(second)) = (&s.first, &s.second) {
            return Ok(TileNode::Split {
                horizontal,
                ratio,
                first: Box::new(from_serializable(first)?),
                second: Box::new(from_serializable(second)?),
            });
        }
        if let Some(ch) = &s.children {
            if ch.len() == 2 {
                return Ok(TileNode::Split {
                    horizontal,
                    ratio,
                    first: Box::new(from_serializable(&ch[0])?),
                    second: Box::new(from_serializable(&ch[1])?),
                });
            }
        }
        Err("Split node is missing two children".to_string())
    } else if s.kind.eq_ignore_ascii_case("leaf") {
        Ok(TileNode::Leaf {
            id: s.id.clone().unwrap_or_else(|| "profile-leaf".to_string()),
            pane_type: pane_type_from_str(s.pane_type.as_deref().unwrap_or("conversation")),
            agent_idx: s.agent_idx.unwrap_or(0),
        })
    } else {
        Err(format!("Unknown node kind: {}", s.kind))
    }
}

pub fn tree_from_value(v: &serde_json::Value) -> Result<TileNode, String> {
    if let Ok(t) = serde_json::from_value::<TileNodeMirrorOwned>(v.clone()).map(TileNode::from) {
        return Ok(t);
    }
    let s: SerializableNode = serde_json::from_value(v.clone()).map_err(|e| e.to_string())?;
    from_serializable(&s)
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
enum TileNodeMirrorOwned {
    Leaf { id: String, pane_type: PaneTypeSerde, agent_idx: usize },
    Split { horizontal: bool, ratio: f32, first: Box<TileNodeMirrorOwned>, second: Box<TileNodeMirrorOwned> },
}

impl From<TileNodeMirrorOwned> for TileNode {
    fn from(m: TileNodeMirrorOwned) -> Self {
        match m {
            TileNodeMirrorOwned::Leaf { id, pane_type, agent_idx } => TileNode::Leaf {
                id,
                pane_type: pane_type.into(),
                agent_idx,
            },
            TileNodeMirrorOwned::Split { horizontal, ratio, first, second } => TileNode::Split {
                horizontal,
                ratio: if ratio.is_finite() { ratio.clamp(0.12, 0.88) } else { 0.5 },
                first: Box::new(TileNode::from(*first)),
                second: Box::new(TileNode::from(*second)),
            },
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum PaneTypeSerde {
    Conversation,
    Inspect,
    Trace,
    Graph,
    Widget,
}

impl From<PaneTypeSerde> for PaneType {
    fn from(p: PaneTypeSerde) -> Self {
        match p {
            PaneTypeSerde::Conversation => PaneType::Conversation,
            PaneTypeSerde::Inspect => PaneType::Inspect,
            PaneTypeSerde::Trace => PaneType::Trace,
            PaneTypeSerde::Graph => PaneType::Graph,
            PaneTypeSerde::Widget => PaneType::Widget,
        }
    }
}

// ---------------------------------------------------------------------------
// Profile model and persistence
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LayoutProfile {
    pub id: String,
    pub name: String,
    pub tree: serde_json::Value,
}

impl LayoutProfile {
    pub fn tile_tree(&self) -> Result<TileNode, String> {
        tree_from_value(&self.tree)
    }
}

thread_local! {
    static PROFILE_CACHE: RefCell<Option<Vec<LayoutProfile>>> = const { RefCell::new(None) };
    static PROFILE_ACTIONS: RefCell<Vec<ProfileAction>> = const { RefCell::new(Vec::new()) };
}

fn parse_profiles_json(raw: &str) -> Option<Vec<LayoutProfile>> {
    let val = serde_json::from_str::<serde_json::Value>(raw).ok()?;
    let items = match &val {
        serde_json::Value::Array(arr) => arr.clone(),
        serde_json::Value::Object(map) => map
            .get("profiles")
            .and_then(|v| v.as_array())
            .cloned()
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let mut out = Vec::new();
    for item in items {
        let id = item.get("id").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let name = item.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let tree = item.get("tree").cloned().unwrap_or(serde_json::Value::Null);
        if id.is_empty() || name.trim().is_empty() {
            continue;
        }
        if tree_from_value(&tree).is_ok() {
            out.push(LayoutProfile { id, name, tree });
        }
    }
    Some(out)
}

fn read_profiles_from_disk() -> Vec<LayoutProfile> {
    for path in crate::platform::ui_pref_read_paths(PROFILES_FILENAME) {
        if path.is_file() {
            if let Ok(raw) = std::fs::read_to_string(&path) {
                if let Some(parsed) = parse_profiles_json(&raw) {
                    return parsed;
                }
            }
        }
    }
    Vec::new()
}

fn cached_profiles() -> Vec<LayoutProfile> {
    PROFILE_CACHE.with(|c| {
        if let Some(list) = c.borrow().as_ref() {
            return list.clone();
        }
        let loaded = read_profiles_from_disk();
        *c.borrow_mut() = Some(loaded.clone());
        loaded
    })
}

fn write_profiles_to_disk(list: &[LayoutProfile]) -> Result<(), String> {
    let path = crate::platform::ui_pref_write_path(PROFILES_FILENAME);
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| format!("Create directory failed: {e}"))?;
        }
    }
    let json = serde_json::to_string_pretty(list).map_err(|e| format!("Serialize failed: {e}"))?;
    let tmp_path = path.with_extension("json.tmp");
    std::fs::write(&tmp_path, &json).map_err(|e| format!("Write file failed: {e}"))?;
    if let Err(e) = std::fs::rename(&tmp_path, &path) {
        std::fs::write(&path, &json)
            .map_err(|e2| format!("Replace file failed ({e}; {e2})"))?;
        let _ = std::fs::remove_file(&tmp_path);
    }
    PROFILE_CACHE.with(|c| *c.borrow_mut() = Some(list.to_vec()));
    Ok(())
}

pub fn load_profiles() -> Vec<LayoutProfile> {
    cached_profiles()
}

fn now_millis() -> u128 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn next_profile_id() -> String {
    PROFILE_SERIAL.with(|s| {
        let n = s.get().wrapping_add(1);
        s.set(n);
        format!("prof-{}-{}", now_millis(), n)
    })
}

thread_local! {
    static PROFILE_SERIAL: std::cell::Cell<u64> = const { std::cell::Cell::new(1) };
}

pub fn save_current_layout_profile(name: &str, tree: &TileNode) -> Result<LayoutProfile, String> {
    let clean_name = name.trim();
    if clean_name.is_empty() {
        return Err("Profile name cannot be empty".to_string());
    }
    let serial = to_serializable(tree);
    let tree_value = serde_json::to_value(&serial).map_err(|e| format!("Serialize tree failed: {e}"))?;
    let mut list = cached_profiles();
    let profile = if let Some(existing) = list.iter_mut().find(|p| p.name.eq_ignore_ascii_case(clean_name)) {
        existing.name = clean_name.to_string();
        existing.tree = tree_value;
        existing.clone()
    } else {
        let created = LayoutProfile {
            id: next_profile_id(),
            name: clean_name.to_string(),
            tree: tree_value,
        };
        list.push(created.clone());
        created
    };
    write_profiles_to_disk(&list)?;
    Ok(profile)
}

pub fn delete_profile(id: &str) -> bool {
    let mut list = cached_profiles();
    let before = list.len();
    list.retain(|p| p.id != id);
    if list.len() == before {
        return false;
    }
    write_profiles_to_disk(&list).is_ok()
}

// ---------------------------------------------------------------------------
// Actions emitted by the settings section
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProfileAction {
    SaveAs(String),
    Apply(String),
    Delete(String),
}

pub fn take_profile_actions() -> Vec<ProfileAction> {
    PROFILE_ACTIONS.with(|q| std::mem::take(&mut *q.borrow_mut()))
}

fn push_action(action: ProfileAction) {
    PROFILE_ACTIONS.with(|q| q.borrow_mut().push(action));
}

// ---------------------------------------------------------------------------
// Tree helpers for applying a saved profile without killing Agents
// ---------------------------------------------------------------------------

pub fn collect_leaf_ids(node: &TileNode, out: &mut Vec<String>) {
    match node {
        TileNode::Leaf { id, .. } => out.push(id.clone()),
        TileNode::Split { first, second, .. } => {
            collect_leaf_ids(first, out);
            collect_leaf_ids(second, out);
        }
    }
}

/// Make every leaf id unique and non-empty. The first occurrence of an id keeps
/// its name (so `bindings` keyed by that id keep applying); any repeated leaf
/// occurrence of the same id receives a `-p<idx>` suffix (`-p1`, `-p2`, ...).
pub fn uniquify_leaf_ids(tree: &mut TileNode, start_idx: usize) -> Vec<(String, String)> {
    let mut seen = HashSet::new();
    let mut renames = Vec::new();
    let mut counter = start_idx;
    uniquify_inner(tree, &mut seen, &mut counter, &mut renames);
    renames
}

fn uniquify_inner(
    node: &mut TileNode,
    seen: &mut HashSet<String>,
    counter: &mut usize,
    renames: &mut Vec<(String, String)>,
) {
    match node {
        TileNode::Leaf { id, .. } => {
            let base = if id.trim().is_empty() { "leaf".to_string() } else { id.clone() };
            if id != &base || seen.contains(id) {
                loop {
                    let candidate = format!("{base}-p{}", *counter);
                    *counter += 1;
                    if !seen.contains(&candidate) {
                        renames.push((id.clone(), candidate.clone()));
                        *id = candidate.clone();
                        seen.insert(candidate);
                        break;
                    }
                }
            } else {
                seen.insert(base);
            }
        }
        TileNode::Split { first, second, .. } => {
            uniquify_inner(first, seen, counter, renames);
            uniquify_inner(second, seen, counter, renames);
        }
    }
}

/// Apply a saved profile tree to `app` by replacing the current preset slot's
/// tree in place while keeping existing `bindings` (Agent sessions untouched).
/// Returns the number of leaves in the applied tree.
pub fn apply_profile_to_app(
    app: &mut crate::state::PrimeAgentApp,
    profile: &LayoutProfile,
    cx: &mut Context<crate::state::PrimeAgentApp>,
) -> Result<usize, String> {
    let mut tree = profile.tile_tree()?;
    uniquify_leaf_ids(&mut tree, (now_millis() % 100_000) as usize);
    let mut ids = Vec::new();
    collect_leaf_ids(&tree, &mut ids);
    let count = ids.len();

    // Ensure bindings map references valid session indices for matching ids and
    // keeps non-conflicting bindings intact. Agents themselves are never restarted.
    // Preserve all existing bindings; only fill missing slots below.
    for (id, idx) in &profile_bindings_fallback(&tree) {
        app.bindings.entry(id.clone()).or_insert(*idx);
    }

    if let Some(slot) = app.bundle.trees.get_mut(app.preset_idx) {
        *slot = tree;
    }
    app.prune_orphaned_pane_local_state();
    if app.zoomed_leaf.as_ref().map(|z| !ids.contains(z)).unwrap_or(false) {
        app.zoomed_leaf = None;
    }
    let first_leaf = ids.first().cloned();
    if let Some(fid) = first_leaf {
        let bound = app.bindings.get(&fid).copied().unwrap_or(0);
        if bound < app.sessions.len() {
            app.focus_agent_idx = bound;
        }
    }
    cx.notify();
    Ok(count)
}

fn profile_bindings_fallback(tree: &TileNode) -> Vec<(String, usize)> {
    fn walk(n: &TileNode, out: &mut Vec<(String, usize)>) {
        match n {
            TileNode::Leaf { id, agent_idx, .. } => out.push((id.clone(), *agent_idx)),
            TileNode::Split { first, second, .. } => {
                walk(first, out);
                walk(second, out);
            }
        }
    }
    let mut out = Vec::new();
    walk(tree, &mut out);
    out
}

// ---------------------------------------------------------------------------
// UI helpers
// ---------------------------------------------------------------------------

fn tip(label: String) -> impl Fn(&mut gpui_kit::Window, &mut gpui_kit::App) -> gpui_kit::AnyView + 'static {
    move |window, cx| Tooltip::new(label.clone()).build(window, cx)
}

thread_local! {
    static PROFILE_NAME_INPUT: RefCell<Option<Entity<InputState>>> = const { RefCell::new(None) };
}

/// Drop cached window-bound profile name input (e.g. on macOS Dock reopen).
pub fn clear_window_input_caches() {
    PROFILE_NAME_INPUT.with(|i| *i.borrow_mut() = None);
}

fn submit_profile_save(
    input: &Entity<InputState>,
    window: &mut Window,
    cx: &mut App,
) -> bool {
    let name = input.read(cx).value().to_string().trim().to_string();
    if name.is_empty() {
        return false;
    }
    push_action(ProfileAction::SaveAs(name));
    input.update(cx, |s, c| s.set_value("", window, c));
    true
}

fn ensure_name_input_in_window(
    window: &mut Window,
    view: WeakEntity<crate::state::PrimeAgentApp>,
    cx: &mut App,
) -> Entity<InputState> {
    if let Some(ent) = PROFILE_NAME_INPUT.with(|i| i.borrow().clone()) {
        return ent;
    }
    let ent = cx.new(|c| InputState::new(window, c).placeholder("Profile name..."));
    let sub_ent = ent.clone();
    window
        .subscribe(&ent, cx, move |_emitter, event: &InputEvent, window, cx| {
            if matches!(event, InputEvent::PressEnter { .. })
                && submit_profile_save(&sub_ent, window, cx)
            {
                let _ = view.update(cx, |_this, c| c.notify());
            }
        })
        .detach();
    PROFILE_NAME_INPUT.with(|i| *i.borrow_mut() = Some(ent.clone()));
    ent
}

/// RenderOnce host that creates and renders the profile name `InputState` with the real
/// `&mut Window` during element render (never `cx.windows()` inside `render()`).
#[derive(gpui_kit::IntoElement)]
struct ProfileNameInputHost {
    bg_input: Hsla,
    border_subtle: Hsla,
    text_primary: Hsla,
    view: WeakEntity<crate::state::PrimeAgentApp>,
}

impl gpui_kit::RenderOnce for ProfileNameInputHost {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let ent = ensure_name_input_in_window(window, self.view, cx);
        div()
            .debug_selector(|| "lp-save-input-wrap".to_string())
            .flex_1()
            .min_w_0()
            .h(px(28.))
            .child(
                Input::new(&ent)
                    .small()
                    .w_full()
                    .h(px(28.))
                    .appearance(true)
                    .bordered(true)
                    .focus_bordered(true)
                    .cleanable(true)
                    .bg(self.bg_input)
                    .border_color(self.border_subtle)
                    .text_size(px(12.))
                    .text_color(self.text_primary),
            )
    }
}

/// Settings section body (`gpui_kit::Div` so it composes with settings.rs flex
/// columns; `AnyElement` conversion also works via `.into_any_element()`).
pub fn render_profiles_section(
    app: &crate::state::PrimeAgentApp,
    p: &ThemePalette,
    cx: &mut Context<crate::state::PrimeAgentApp>,
) -> gpui_kit::Div {
    let view_weak = cx.entity().downgrade();
    let profiles = load_profiles();

    let text_primary = p.c(&p.text_primary);
    let text_secondary = p.c(&p.text_secondary);
    let text_muted = p.c(&p.text_muted);
    let accent = p.c(&p.accent);
    let accent_soft = p.c(&p.accent_soft);
    let bg_card = p.card_bg();
    let bg_base = p.c(&p.bg_base);
    let bg_hover = p.c(&p.bg_hover);
    let bg_active = p.c(&p.bg_active);
    let border_subtle = p.c(&p.border_subtle);
    let border_strong = p.c(&p.border_strong);

    let confirm_btn = div()
        .id("lp-save-confirm-btn")
        .w(px(26.))
        .h(px(26.))
        .flex_shrink_0()
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .bg(accent_soft)
        .hover(move |s| s.bg(bg_active))
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .tooltip(tip("Save current layout as profile".to_string()))
        .on_click(cx.listener(|_this, _, window, cx| {
            cx.stop_propagation();
            if let Some(ent) = PROFILE_NAME_INPUT.with(|i| i.borrow().clone()) {
                if submit_profile_save(&ent, window, cx) {
                    cx.notify();
                }
            }
        }))
        .child(icon("check", 13., accent));

    let mut save_row = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .child(
            div()
                .id("lp-save-plus-badge")
                .w(px(26.))
                .h(px(26.))
                .flex_shrink_0()
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .bg(bg_hover)
                .tooltip(tip("Save current layout as profile".to_string()))
                .child(icon("plus", 13., text_muted)),
        );
    let input_box = ProfileNameInputHost {
        bg_input: p.c(&p.bg_input),
        border_subtle,
        text_primary,
        view: view_weak,
    };
    save_row = save_row.child(input_box).child(confirm_btn);

    let header = div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .items_center()
        .gap_2()
        .child(
            div()
                .flex_shrink_0()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.))
                .child(icon("layers", 14., accent))
                .child(
                    div()
                        .text_size(px(12.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(text_primary)
                        .child("Layout profiles"),
                )
                .when(!profiles.is_empty(), |d| {
                    d.child(
                        div()
                            .px(px(5.))
                            .py(px(1.))
                            .rounded(px(4.))
                            .bg(bg_hover)
                            .text_size(px(10.))
                            .text_color(text_muted)
                            .child(profiles.len().to_string()),
                    )
                }),
        )
        .child(
            div()
                .id("lp-header-desc")
                .flex_1()
                .min_w_0()
                .truncate()
                .text_size(px(10.5))
                .text_color(text_muted)
                .tooltip(tip("Saved layouts keep live Agent slots running.".to_string()))
                .child("Saved layouts keep live agents running."),
        );

    let mut list_col = div().w_full().flex().flex_col().gap(px(4.));
    if profiles.is_empty() {
        list_col = list_col.child(
            div()
                .id("lp-empty-hint")
                .w_full()
                .min_w_0()
                .overflow_hidden()
                .px_3()
                .py_2p5()
                .rounded(px(6.))
                .border_1()
                .border_color(border_subtle)
                .bg(bg_base)
                .text_size(px(11.))
                .text_color(text_muted)
                .truncate()
                .tooltip(tip("No saved profiles yet. Arrange panes freely, then save the layout above.".to_string()))
                .child("No saved profiles yet. Arrange panes freely, then save above."),
        );
    } else {
        for item in &profiles {
            let id_for_del = item.id.clone();
            let id_for_apply = item.id.clone();
            let id_for_apply_row = item.id.clone();
            let leaf_count = item
                .tile_tree()
                .ok()
                .map(|t| {
                    let mut v = Vec::new();
                    collect_leaf_ids(&t, &mut v);
                    v.len()
                })
                .unwrap_or(0);

            let apply_btn = div()
                .id(SharedString::from(format!("lp-apply-{}", item.id)))
                .h(px(22.))
                .px_2()
                .rounded(px(4.))
                .flex()
                .flex_shrink_0()
                .items_center()
                .gap(px(4.))
                .cursor_pointer()
                .text_size(px(10.5))
                .text_color(accent)
                .bg(accent_soft)
                .hover(move |s| s.bg(bg_active))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |_this, _, _, cx| {
                    cx.stop_propagation();
                    push_action(ProfileAction::Apply(id_for_apply.clone()));
                    cx.notify();
                }))
                .child("Apply");

            let delete_btn = div()
                .id(SharedString::from(format!("lp-del-{}", item.id)))
                .w(px(22.))
                .h(px(22.))
                .flex_shrink_0()
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(move |s| s.bg(bg_hover))
                .tooltip(tip("Delete profile".to_string()))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(move |_this, _, _, cx| {
                    cx.stop_propagation();
                    push_action(ProfileAction::Delete(id_for_del.clone()));
                    cx.notify();
                }))
                .child(icon("x", 11., text_muted));

            list_col = list_col.child(
                div()
                    .id(SharedString::from(format!("lp-row-{}", item.id)))
                    .w_full()
                    .min_w_0()
                    .overflow_hidden()
                    .min_h(px(36.))
                    .px_2p5()
                    .py_1p5()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(border_subtle)
                    .bg(bg_base)
                    .flex()
                    .flex_row()
                    .items_center()
                    .justify_between()
                    .gap_2()
                    .cursor_pointer()
                    .hover(move |s| s.bg(bg_hover).border_color(border_strong))
                    .on_click(cx.listener(move |_this, _, _, cx| {
                        push_action(ProfileAction::Apply(id_for_apply_row.clone()));
                        cx.notify();
                    }))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(icon("layers", 12., accent))
                            .child(
                                div()
                                    .flex_1()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .text_size(px(11.5))
                                    .text_color(text_primary)
                                    .child(item.name.clone()),
                            )
                            .child(
                                div()
                                    .text_size(px(10.))
                                    .text_color(text_muted)
                                    .child(format!("{leaf_count} panes")),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .flex_row()
                            .items_center()
                            .gap_1p5()
                            .child(apply_btn)
                            .child(delete_btn),
                    ),
            );
        }
    }

    // Built-in templates strip: templates only, not a top-level Restore action.
    let template_names = ["Focus", "Command", "Debug"];
    let template_subs = ["Single main line", "Multi-agent command", "Code and variables"];
    let mut tpl_row = div().w_full().min_w_0().flex().flex_row().gap_2();
    for (idx, name) in template_names.iter().enumerate() {
        let active = app.preset_idx == idx;
        let border_col = if active { accent } else { border_subtle };
        let bg_col = if active { accent_soft } else { bg_base };
        tpl_row = tpl_row.child(
            div()
                .id(SharedString::from(format!("lp-tpl-{idx}")))
                .flex_1()
                .min_w_0()
                .px_2p5()
                .py_2()
                .rounded(px(6.))
                .border_1()
                .border_color(border_col)
                .bg(bg_col)
                .cursor_pointer()
                .flex()
                .flex_col()
                .gap_0p5()
                .hover(move |s| s.bg(bg_hover))
                .on_click(cx.listener(move |this, _, _, cx| {
                    cx.stop_propagation();
                    this.apply_preset(idx, cx);
                }))
                .child(
                    div()
                        .w_full()
                        .truncate()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(if active { text_primary } else { text_secondary })
                        .child(*name),
                )
                .child(
                    div()
                        .w_full()
                        .truncate()
                        .text_size(px(10.))
                        .text_color(text_muted)
                        .child(template_subs[idx]),
                ),
        );
    }

    div()
        .w_full()
        .min_w_0()
        .overflow_hidden()
        .flex()
        .flex_col()
        .gap_3()
        .p_3()
        .rounded(px(8.))
        .border_1()
        .border_color(border_subtle)
        .bg(bg_card)
        .child(header)
        .child(save_row)
        .child(list_col)
        .child(
            div()
                .w_full()
                .pt_1()
                .flex()
                .flex_col()
                .gap_2()
                .child(
                    div()
                        .text_size(px(11.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(text_secondary)
                        .child("Templates"),
                )
                .child(tpl_row),
        )
}

/// Host event-pump consumer helper: drains queued actions and applies them.
pub fn drain_profile_actions(app: &mut crate::state::PrimeAgentApp, cx: &mut Context<crate::state::PrimeAgentApp>) -> bool {
    let actions = take_profile_actions();
    if actions.is_empty() {
        return false;
    }
    for action in actions {
        match action {
            ProfileAction::SaveAs(name) => {
                if let Some(tree) = app.bundle.trees.get(app.preset_idx).cloned() {
                    let _ = save_current_layout_profile(&name, &tree);
                }
            }
            ProfileAction::Apply(id) => {
                if let Some(p) = load_profiles().into_iter().find(|p| p.id == id) {
                    let _ = apply_profile_to_app(app, &p, cx);
                }
            }
            ProfileAction::Delete(id) => {
                delete_profile(&id);
            }
        }
    }
    cx.notify();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_tree() -> TileNode {
        TileNode::Split {
            horizontal: false,
            ratio: 0.37,
            first: Box::new(TileNode::Leaf {
                id: "focus-conv".to_string(),
                pane_type: PaneType::Conversation,
                agent_idx: 2,
            }),
            second: Box::new(TileNode::Split {
                horizontal: true,
                ratio: 0.64,
                first: Box::new(TileNode::Split {
                    horizontal: false,
                    ratio: 0.42,
                    first: Box::new(TileNode::Leaf {
                        id: "lp-inspect".to_string(),
                        pane_type: PaneType::Inspect,
                        agent_idx: 1,
                    }),
                    second: Box::new(TileNode::Leaf {
                        id: "lp-trace".to_string(),
                        pane_type: PaneType::Trace,
                        agent_idx: 3,
                    }),
                }),
                second: Box::new(TileNode::Leaf {
                    id: "lp-widget".to_string(),
                    pane_type: PaneType::Widget,
                    agent_idx: 0,
                }),
            }),
        }
    }

    fn assert_same(a: &TileNode, b: &TileNode) {
        match (a, b) {
            (
                TileNode::Leaf { id: ai, pane_type: ap, agent_idx: aa },
                TileNode::Leaf { id: bi, pane_type: bp, agent_idx: ba },
            ) => {
                assert_eq!(ai, bi);
                assert_eq!(format!("{:?}", ap), format!("{:?}", bp));
                assert_eq!(aa, ba);
            }
            (
                TileNode::Split { horizontal: ah, ratio: ar, first: af, second: as_ },
                TileNode::Split { horizontal: bh, ratio: br, first: bf, second: bs },
            ) => {
                assert_eq!(ah, bh);
                assert!((ar - br).abs() < f32::EPSILON);
                assert_same(af, bf);
                assert_same(as_, bs);
            }
            _ => panic!("Tree shapes differ"),
        }
    }

    #[test]
    fn serializable_roundtrip_is_lossless() {
        let orig = sample_tree();
        let ser = to_serializable(&orig);
        let json = serde_json::to_string(&ser).unwrap();
        let back: SerializableNode = serde_json::from_str(&json).unwrap();
        let restored = from_serializable(&back).unwrap();
        assert_same(&orig, &restored);
    }

    #[test]
    fn profile_json_roundtrip_is_lossless() {
        let orig = sample_tree();
        let prof = LayoutProfile {
            id: "prof-test-1".into(),
            name: "My Layout".into(),
            tree: serde_json::to_value(to_serializable(&orig)).unwrap(),
        };
        let encoded = serde_json::to_string(&vec![prof]).unwrap();
        let decoded: Vec<LayoutProfile> = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded.len(), 1);
        assert_eq!(decoded[0].name, "My Layout");
        let restored = decoded[0].tile_tree().unwrap();
        assert_same(&orig, &restored);
    }

    #[test]
    fn all_pane_types_map_back_correctly() {
        for p in [
            PaneType::Conversation,
            PaneType::Inspect,
            PaneType::Trace,
            PaneType::Graph,
            PaneType::Widget,
        ] {
            let leaf = TileNode::Leaf { id: "x".into(), pane_type: p.clone(), agent_idx: 4 };
            let back = from_serializable(&to_serializable(&leaf)).unwrap();
            assert_same(&leaf, &back);
        }
    }

    #[test]
    fn preset_shaped_json_deserializes() {
        let v = serde_json::json!({
            "type": "split",
            "direction": "row",
            "ratio": 0.7,
            "children": [
                { "type": "leaf", "id": "a", "pane_type": "conversation", "agent_role": "focus" },
                { "type": "leaf", "id": "b", "pane_type": "trace", "agent_role": "focus" }
            ]
        });
        let t = tree_from_value(&v).unwrap();
        assert_same(
            &t,
            &TileNode::Split {
                horizontal: true,
                ratio: 0.7,
                first: Box::new(TileNode::Leaf { id: "a".into(), pane_type: PaneType::Conversation, agent_idx: 0 }),
                second: Box::new(TileNode::Leaf { id: "b".into(), pane_type: PaneType::Trace, agent_idx: 0 }),
            },
        );
    }

    #[test]
    fn leaf_ids_are_unique_and_renames_reported() {
        let mut t = TileNode::Split {
            horizontal: true,
            ratio: 0.5,
            first: Box::new(TileNode::Leaf { id: "dup".into(), pane_type: PaneType::Conversation, agent_idx: 0 }),
            second: Box::new(TileNode::Leaf { id: "dup".into(), pane_type: PaneType::Inspect, agent_idx: 1 }),
        };
        let renames = uniquify_leaf_ids(&mut t, 1);
        assert_eq!(renames, vec![("dup".to_string(), "dup-p1".to_string())]);
        let mut ids = Vec::new();
        collect_leaf_ids(&t, &mut ids);
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        assert_eq!(ids[0], "dup");
        assert_eq!(ids[1], "dup-p1");
    }

    #[test]
    fn bad_json_payloads_are_rejected_cleanly() {
        assert!(tree_from_value(&serde_json::json!({"type": "split"})).is_err());
        assert!(tree_from_value(&serde_json::json!({"type": "mystery"})).is_err());
    }

    #[test]
    fn deserialized_split_ratio_is_clamped_to_valid_bounds() {
        let v = serde_json::json!({
            "kind": "split",
            "horizontal": true,
            "ratio": 9.5,
            "first": { "kind": "leaf", "id": "a", "pane_type": "conversation", "agent_idx": 0 },
            "second": { "kind": "leaf", "id": "b", "pane_type": "inspect", "agent_idx": 0 }
        });
        let tree = tree_from_value(&v).expect("valid split json");
        match tree {
            TileNode::Split { ratio, .. } => assert!((ratio - 0.88).abs() < 1e-6, "got {ratio}"),
            _ => panic!("expected split"),
        }
    }
}
