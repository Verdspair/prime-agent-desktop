//! Professional model selector popover: two-column provider/model browser,
//! global fuzzy search with match highlighting, real capability badges, native
//! GPUI wheel scrolling, and window-anchored positioning above the composer
//! model button.
//!
//! Visual language:
//! - Hairline 1px `border_strong` outline, elevated surface, immediate bg changes.
//! - Thin-stroke SVG icons only from `assets/icons/`; no emoji, no middle dots.
//! - All colors come from `ThemePalette` via `p.c(&p.xxx)`.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::ops::Range;

use gpui_kit::component::input::{
    Enter as InputEnter, Escape as InputEscape, Input, InputEvent, InputState,
    MoveDown as InputMoveDown, MoveUp as InputMoveUp,
};
use gpui_kit::component::Sizable;
use gpui_kit::component::scroll::{Scrollbar, ScrollbarMode};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{
    anchored, canvas, deferred, div, point, prelude::*, px, size,
    transparent_black, Anchor, AnchoredPositionMode, AnyElement, App, Bounds,
    Context, Entity, FocusHandle, KeyDownEvent, MouseButton, Pixels, ScrollHandle,
    Focusable, FontWeight, Hsla, SharedString, StyledText,
    Subscription, Window,
};

use crate::icons::icon;
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

pub const POPOVER_WIDTH: f32 = 640.0;
pub const MAX_H: f32 = 480.0;
pub const SEARCH_H: f32 = 40.0;
pub const LIST_H: f32 = 420.0;
pub const FOOTER_H: f32 = 20.0;
pub const ROW_H: f32 = 50.0;
pub const PROVIDER_COL_W: f32 = 180.0;
const PROVIDER_ROW_H: f32 = 30.0;
const OVERSCAN: usize = 6;
const ANCHOR_GAP: f32 = 6.0;

const FONT_MONO: &str = "Maple Mono NF CN";

// ---------------------------------------------------------------------------
// Public data structures & actions
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, Default)]
pub struct ModelOption {
    pub id: String,
    pub name: String,
    pub provider: String,
    pub context_window: Option<u64>,
    pub reasoning: bool,
    pub supported_thinking_levels: Option<Vec<String>>,
}

impl ModelOption {
    pub fn combined_id(&self) -> String {
        if self.provider.is_empty() {
            self.id.clone()
        } else if self.id.contains('/') {
            self.id.clone()
        } else {
            format!("{}/{}", self.provider, self.id)
        }
    }

    fn short_id(&self) -> &str {
        self.id.rsplit('/').next().unwrap_or(&self.id)
    }
}

#[derive(Clone, Debug)]
pub enum ModelSelectorAction {
    Select {
        id: String,
        provider: String,
        combined: String,
    },
    Closed,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SelectorFocusZone {
    Models,
    Providers,
}

thread_local! {
    static KEYBOARD_NAV_DIRTY: Cell<bool> = const { Cell::new(false) };
    static SELECTOR_OPEN: Cell<bool> = const { Cell::new(false) };
    static SELECTOR_ACTIONS: RefCell<Vec<ModelSelectorAction>> = const { RefCell::new(Vec::new()) };
    static MODEL_CATALOG: RefCell<Vec<ModelOption>> = const { RefCell::new(Vec::new()) };
    static IMAGE_CAPABILITIES: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
    static THINKING_CAPABILITIES: RefCell<HashMap<String, Vec<String>>> = RefCell::new(HashMap::new());
    static SEARCH_INPUT: RefCell<Option<Entity<InputState>>> = const { RefCell::new(None) };
    static SEARCH_SUB: RefCell<Option<Subscription>> = const { RefCell::new(None) };
    static SEARCH_FH: RefCell<Option<FocusHandle>> = const { RefCell::new(None) };
    static PROVIDER_LIST_FH: RefCell<Option<FocusHandle>> = const { RefCell::new(None) };
    static SELECTED_IDX: Cell<usize> = const { Cell::new(0) };
    static SELECTED_PROVIDER: RefCell<Option<String>> = const { RefCell::new(None) };
    static PROVIDER_IDX: Cell<usize> = const { Cell::new(0) };
    static FOCUS_ZONE: Cell<SelectorFocusZone> = const { Cell::new(SelectorFocusZone::Models) };
    static SCROLL_HANDLE: RefCell<ScrollHandle> = RefCell::new(ScrollHandle::new());
    static PROVIDER_SCROLL_HANDLE: RefCell<ScrollHandle> = RefCell::new(ScrollHandle::new());
    static LAST_QUERY: RefCell<String> = const { RefCell::new(String::new()) };
    static FOCUS_PENDING: Cell<bool> = const { Cell::new(false) };
    static CLEAR_INPUT_PENDING: Cell<bool> = const { Cell::new(false) };
    static MODEL_CONNECTED_HINT: Cell<bool> = const { Cell::new(false) };
    static CURRENT_MODEL_SNAPSHOT: RefCell<String> = const { RefCell::new(String::new()) };
    static TRIGGER_BOUNDS: RefCell<Option<Bounds<Pixels>>> = const { RefCell::new(None) };
    static TRIGGER_BOUNDS_BY_LEAF: RefCell<HashMap<String, Bounds<Pixels>>> = RefCell::new(HashMap::new());
    static LAST_VISIBLE_MODEL_IDS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
    static LAST_SELECT_COMBINED: RefCell<Option<String>> = const { RefCell::new(None) };
    static SELECT_SEQ: Cell<u64> = const { Cell::new(0) };
    static POPOVER_APP: RefCell<Option<gpui_kit::WeakEntity<PrimeAgentApp>>> = const { RefCell::new(None) };
    static PRIMARY_TEXTAREA_INPUT: RefCell<Option<Entity<gpui_kit::component::input::TextareaState>>> = const { RefCell::new(None) };
    static LAST_VP_SIZE: Cell<(f32, f32)> = const { Cell::new((1440.0, 900.0)) };
    static LAST_LIST_H: Cell<f32> = const { Cell::new(LIST_H) };
}

fn register_thinking_capability(
    map: &mut HashMap<String, Vec<String>>,
    provider: &str,
    id: &str,
    combined: &str,
    levels: &[String],
) {
    if levels.is_empty() {
        return;
    }
    let full_key = if !provider.is_empty() && !id.starts_with(&format!("{}/", provider)) {
        format!("{}/{}", provider, id)
    } else {
        id.to_string()
    };
    map.insert(full_key, levels.to_vec());
    if !combined.is_empty() {
        map.entry(combined.to_string()).or_insert_with(|| levels.to_vec());
    }
}

/// Look up cached supported thinking levels for a model reference (`provider/id`, `combined_id`, or unique bare `id`).
pub fn supported_thinking_levels_for_model(model_ref: &str) -> Option<Vec<String>> {
    let key = model_ref.trim();
    if key.is_empty() || key == "..." {
        return None;
    }
    THINKING_CAPABILITIES.with(|m| {
        let g = m.borrow();
        if let Some(levels) = g.get(key) {
            return Some(levels.clone());
        }
        let lower = key.to_ascii_lowercase();
        if let Some((_, levels)) = g.iter().find(|(k, _)| k.to_ascii_lowercase() == lower) {
            return Some(levels.clone());
        }
        if !key.contains('/') {
            let suffix = format!("/{}", lower);
            let mut matched: Option<&Vec<String>> = None;
            for (k, levels) in g.iter() {
                if k.to_ascii_lowercase().ends_with(&suffix) {
                    match matched {
                        None => matched = Some(levels),
                        Some(prev) if prev != levels => return None,
                        _ => {}
                    }
                }
            }
            return matched.cloned();
        }
        None
    })
}

#[cfg(all(test, feature = "test-support"))]
pub fn clear_thinking_capabilities() {
    THINKING_CAPABILITIES.with(|m| m.borrow_mut().clear());
}

pub fn set_models_catalog_cache(models: Vec<ModelOption>) {
    THINKING_CAPABILITIES.with(|m| {
        let mut g = m.borrow_mut();
        g.clear();
        for opt in &models {
            if let Some(levels) = opt.supported_thinking_levels.as_deref() {
                register_thinking_capability(&mut g, &opt.provider, &opt.id, &opt.combined_id(), levels);
            }
        }
    });
    MODEL_CATALOG.with(|c| {
        let mut cur = c.borrow_mut();
        let same = cur.len() == models.len()
            && cur.iter().zip(models.iter()).all(|(a, b)| {
                a.combined_id() == b.combined_id()
                    && a.name == b.name
                    && a.context_window == b.context_window
                    && a.reasoning == b.reasoning
                    && a.supported_thinking_levels == b.supported_thinking_levels
            });
        if !same {
            *cur = models;
        }
    });
}

pub fn models_catalog_cache() -> Vec<ModelOption> {
    MODEL_CATALOG.with(|c| c.borrow().clone())
}

pub fn set_model_selector_connected(connected: bool) {
    MODEL_CONNECTED_HINT.with(|c| c.set(connected));
}

pub fn set_trigger_bounds_for_leaf(leaf_id: &str, bounds: Bounds<Pixels>) {
    if bounds.size.width <= px(0.) || bounds.size.height <= px(0.) {
        return;
    }
    TRIGGER_BOUNDS_BY_LEAF.with(|m| {
        m.borrow_mut().insert(leaf_id.to_string(), bounds);
    });
    if crate::components::composer::model_dropdown_leaf().as_deref() == Some(leaf_id) {
        TRIGGER_BOUNDS.with(|t| *t.borrow_mut() = Some(bounds));
    }
}

pub fn trigger_bounds_for_leaf(leaf_id: &str) -> Option<Bounds<Pixels>> {
    TRIGGER_BOUNDS_BY_LEAF.with(|m| m.borrow().get(leaf_id).copied())
}

pub fn retain_trigger_bounds_for_leaves(live: &HashSet<String>) {
    TRIGGER_BOUNDS_BY_LEAF.with(|m| {
        m.borrow_mut().retain(|k, _| live.contains(k));
    });
}

/// Clear all window-bound entities/handles when the last window closes (macOS Dock reopen).
pub fn clear_window_input_caches() {
    SELECTOR_OPEN.with(|o| o.set(false));
    SELECTOR_ACTIONS.with(|a| a.borrow_mut().clear());
    SEARCH_INPUT.with(|i| *i.borrow_mut() = None);
    SEARCH_SUB.with(|s| *s.borrow_mut() = None);
    SEARCH_FH.with(|f| *f.borrow_mut() = None);
    PROVIDER_LIST_FH.with(|f| *f.borrow_mut() = None);
    POPOVER_FH.with(|f| *f.borrow_mut() = None);
    POPOVER_APP.with(|p| *p.borrow_mut() = None);
    PRIMARY_TEXTAREA_INPUT.with(|t| *t.borrow_mut() = None);
    TRIGGER_BOUNDS.with(|t| *t.borrow_mut() = None);
    TRIGGER_BOUNDS_BY_LEAF.with(|m| m.borrow_mut().clear());
    FOCUS_PENDING.with(|f| f.set(false));
    CLEAR_INPUT_PENDING.with(|f| f.set(false));
}

pub fn take_model_selector_actions() -> Vec<ModelSelectorAction> {
    SELECTOR_ACTIONS.with(|a| std::mem::take(&mut *a.borrow_mut()))
}

pub fn is_model_selector_open() -> bool {
    SELECTOR_OPEN.with(|o| o.get())
}

pub fn set_model_selector_open(open: bool) {
    let was_open = SELECTOR_OPEN.with(|o| o.replace(open));
    if open {
        // Discard any queued Closed action from an earlier close before the next render
        // so draining actions cannot clobber a freshly reopened selector.
        SELECTOR_ACTIONS.with(|a| {
            a.borrow_mut()
                .retain(|act| !matches!(act, ModelSelectorAction::Closed));
        });
    }
    if open && !was_open {
        SELECTED_IDX.with(|s| s.set(0));
        SELECTED_PROVIDER.with(|p| *p.borrow_mut() = None);
        PROVIDER_IDX.with(|i| i.set(0));
        FOCUS_ZONE.with(|z| z.set(SelectorFocusZone::Models));
        SCROLL_HANDLE.with(|s| s.borrow().set_offset(point(px(0.), px(0.))));
        PROVIDER_SCROLL_HANDLE.with(|s| s.borrow().set_offset(point(px(0.), px(0.))));
        LAST_QUERY.with(|q| q.borrow_mut().clear());
        FOCUS_PENDING.with(|f| f.set(true));
        CLEAR_INPUT_PENDING.with(|f| f.set(true));
    } else if !open && was_open {
        SELECTOR_ACTIONS.with(|a| a.borrow_mut().push(ModelSelectorAction::Closed));
    }
}

#[allow(dead_code)]
pub fn selected_model_index() -> usize {
    SELECTED_IDX.with(|s| s.get())
}

#[allow(dead_code)]
pub fn set_selected_model_index(idx: usize) {
    SELECTED_IDX.with(|s| s.set(idx));
}

/// Thread-local debug/inspection helpers for host integration and E2E tests.
#[allow(dead_code)]
pub fn model_selector_selected_provider() -> Option<String> {
    SELECTED_PROVIDER.with(|p| p.borrow().clone())
}

#[allow(dead_code)]
pub fn model_selector_visible_ids() -> Vec<String> {
    LAST_VISIBLE_MODEL_IDS.with(|v| v.borrow().clone())
}

pub fn model_selector_trigger_bounds() -> Option<Bounds<Pixels>> {
    TRIGGER_BOUNDS.with(|t| *t.borrow())
}

pub fn model_selector_search_focus_handle() -> Option<FocusHandle> {
    SEARCH_FH.with(|f| f.borrow().clone())
}

#[allow(dead_code)]
pub fn last_model_select_combined() -> Option<String> {
    LAST_SELECT_COMBINED.with(|c| c.borrow().clone())
}

#[allow(dead_code)]
pub fn model_select_sequence() -> u64 {
    SELECT_SEQ.with(|s| s.get())
}

pub fn close_model_selector() {
    set_model_selector_open(false);
    crate::components::composer::clear_model_dropdown_state();
}

/// Apply queued Select / Closed actions to the app. Called every frame from
/// `PrimeAgentApp::render`, and directly after user selection so switching is
/// immediate even before the next draw.
pub fn drain_model_selector_actions(app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) -> bool {
    PRIMARY_TEXTAREA_INPUT.with(|t| *t.borrow_mut() = Some(app.composer.input.clone()));
    if POPOVER_APP.with(|p| p.borrow().as_ref().and_then(|w| w.upgrade()).is_none()) {
        POPOVER_APP.with(|p| *p.borrow_mut() = Some(cx.entity().downgrade()));
    }
    // Keep SELECTOR_OPEN truthful if an external EscapeGlobal handler closed the
    // composer dropdown without calling set_model_selector_open(false).
    if SELECTOR_OPEN.with(|o| o.get())
        && !crate::components::composer::MODEL_DROPDOWN_OPEN.with(|o| o.get())
        && app.open_dropdown.as_deref() != Some("composer-model")
    {
        SELECTOR_OPEN.with(|o| o.set(false));
    }
    let actions = take_model_selector_actions();
    if actions.is_empty() {
        return false;
    }
    for action in actions {
        match action {
            ModelSelectorAction::Select { id, provider, combined } => {
                crate::components::composer::clear_model_dropdown_state();
                app.open_dropdown = None;
                let target = if combined.trim().is_empty() {
                    if provider.is_empty() || id.contains('/') {
                        id
                    } else {
                        format!("{}/{}", provider, id)
                    }
                } else {
                    combined
                };
                app.select_model_with_provider(target, (!provider.is_empty()).then_some(provider), cx);
            }
            ModelSelectorAction::Closed => {
                if !is_model_selector_open() {
                    crate::components::composer::clear_model_dropdown_state();
                    if app.open_dropdown.as_deref() == Some("composer-model") {
                        app.open_dropdown = None;
                    }
                    cx.notify();
                }
            }
        }
    }
    true
}
/// Parse a `models.list` RPC result: `{ "models": [...] }`, bare array, `data` /
/// `result` wrappers, or string entries such as `"provider/id"`.
pub fn parse_models_from_json(v: &serde_json::Value) -> Vec<ModelOption> {
    use serde_json::Value;
    let arr: Option<&Vec<Value>> = v
        .get("models")
        .and_then(Value::as_array)
        .or_else(|| v.get("data").and_then(|d| d.get("models")).and_then(Value::as_array))
        .or_else(|| v.get("result").and_then(|r| r.get("models")).and_then(Value::as_array))
        .or_else(|| v.get("data").and_then(Value::as_array))
        .or_else(|| v.get("result").and_then(Value::as_array))
        .or_else(|| v.as_array());

    let Some(items) = arr else {
        return Vec::new();
    };

    let mut out: Vec<ModelOption> = Vec::with_capacity(items.len());
    let mut seen: HashSet<String> = HashSet::new();
    for m in items {
        if let Some(s) = m.as_str() {
            let s = s.trim();
            if s.is_empty() {
                continue;
            }
            let (provider, id) = match s.split_once('/') {
                Some((p, i)) if !i.is_empty() => (p.to_string(), i.to_string()),
                _ => (String::new(), s.to_string()),
            };
            let key = if provider.is_empty() { id.clone() } else { format!("{}/{}", provider, id) };
            if seen.insert(key) {
                out.push(ModelOption {
                    name: id.rsplit('/').next().unwrap_or(&id).to_string(),
                    id,
                    provider,
                    context_window: None,
                    reasoning: false,
                    supported_thinking_levels: None,
                });
            }
            continue;
        }

        let Some(obj) = m.as_object() else { continue };
        let raw_id = obj
            .get("id")
            .and_then(Value::as_str)
            .or_else(|| obj.get("modelId").and_then(Value::as_str))
            .or_else(|| obj.get("model_id").and_then(Value::as_str))
            .unwrap_or("")
            .trim();
        let raw_name = obj
            .get("name")
            .and_then(Value::as_str)
            .or_else(|| obj.get("displayName").and_then(Value::as_str))
            .unwrap_or("")
            .trim();
        let provider = obj
            .get("provider")
            .and_then(Value::as_str)
            .or_else(|| obj.get("providerId").and_then(Value::as_str))
            .or_else(|| obj.get("provider_id").and_then(Value::as_str))
            .unwrap_or("")
            .trim()
            .to_string();

        if raw_id.is_empty() && raw_name.is_empty() {
            continue;
        }

        let full_id = if !raw_id.is_empty() { raw_id.to_string() } else { raw_name.to_string() };
        let (id_clean, provider_clean) = if provider.is_empty() {
            if let Some((p, rest)) = full_id.split_once('/') {
                (rest.to_string(), p.to_string())
            } else {
                (full_id.clone(), String::new())
            }
        } else if let Some((p, rest)) = full_id.split_once('/') {
            if p == provider { (rest.to_string(), p.to_string()) } else { (full_id.clone(), provider) }
        } else {
            (full_id.clone(), provider)
        };

        let name = if raw_name.is_empty() {
            id_clean.rsplit('/').next().unwrap_or(&id_clean).to_string()
        } else {
            raw_name.to_string()
        };

        let context_window = obj
            .get("contextWindow")
            .and_then(parse_u64)
            .or_else(|| obj.get("context_window").and_then(parse_u64))
            .or_else(|| obj.get("limit").and_then(|l| l.get("context")).and_then(parse_u64));

        let reasoning = obj
            .get("reasoning")
            .and_then(Value::as_bool)
            .or_else(|| obj.get("supportsReasoning").and_then(Value::as_bool))
            .or_else(|| obj.get("thinking").and_then(Value::as_bool))
            .or_else(|| obj.get("capabilities").and_then(|c| c.get("reasoning")).and_then(Value::as_bool))
            .or_else(|| obj.get("capabilities").and_then(|c| c.get("thinking")).and_then(Value::as_bool))
            .unwrap_or(false);

        if let Some(supports_img) = parse_image_capability(obj) {
            IMAGE_CAPABILITIES.with(|m| {
                m.borrow_mut().insert(key_for_image_map(&provider_clean, &id_clean), supports_img);
            });
        }

        let supported_thinking_levels = crate::thinking_levels::compute_supported_levels_from_model_json(m);

        let key = if provider_clean.is_empty() {
            id_clean.clone()
        } else {
            format!("{}/{}", provider_clean, id_clean)
        };
        if !id_clean.is_empty() && seen.insert(key) {
            let opt = ModelOption {
                id: id_clean,
                name,
                provider: provider_clean,
                context_window,
                reasoning,
                supported_thinking_levels,
            };
            if let Some(levels) = opt.supported_thinking_levels.as_deref() {
                let combined = opt.combined_id();
                THINKING_CAPABILITIES.with(|cap| {
                    register_thinking_capability(&mut cap.borrow_mut(), &opt.provider, &opt.id, &combined, levels);
                });
            }
            out.push(opt);
        }
    }
    out
}

fn parse_u64(v: &serde_json::Value) -> Option<u64> {
    if let Some(n) = v.as_u64() {
        return if n > 0 { Some(n) } else { None };
    }
    if let Some(f) = v.as_f64() {
        return if f > 0.0 && f.is_finite() { Some(f as u64) } else { None };
    }
    if let Some(s) = v.as_str() {
        let s = s.trim().to_lowercase();
        if let Some(num) = s.strip_suffix('k') {
            return num.trim().parse::<f64>().ok().map(|n| (n * 1_000.0) as u64).filter(|n| *n > 0);
        }
        if let Some(num) = s.strip_suffix('m') {
            return num.trim().parse::<f64>().ok().map(|n| (n * 1_000_000.0) as u64).filter(|n| *n > 0);
        }
        return s.parse::<u64>().ok().filter(|n| *n > 0);
    }
    None
}


fn key_for_image_map(provider: &str, id: &str) -> String {
    if provider.is_empty() || id.contains('/') {
        id.to_string()
    } else {
        format!("{}/{}", provider, id)
    }
}

fn value_mentions_image(v: &serde_json::Value) -> Option<bool> {
    if let Some(arr) = v.as_array() {
        return Some(arr.iter().any(|item| {
            item.as_str()
                .map(|s| s.eq_ignore_ascii_case("image"))
                .unwrap_or(false)
        }));
    }
    if let Some(s) = v.as_str() {
        return Some(s.eq_ignore_ascii_case("image"));
    }
    None
}

fn parse_image_capability(obj: &serde_json::Map<String, serde_json::Value>) -> Option<bool> {
    use serde_json::Value;
    if let Some(inp) = obj.get("input") {
        if let Some(b) = value_mentions_image(inp) {
            return Some(b);
        }
    }
    if let Some(mods) = obj.get("modalities") {
        if let Some(in_mods) = mods.get("input") {
            if let Some(b) = value_mentions_image(in_mods) {
                return Some(b);
            }
        }
        if let Some(b) = value_mentions_image(mods) {
            return Some(b);
        }
    }
    for key in ["supportsImages", "supports_images", "supportsVision", "vision"] {
        if let Some(b) = obj.get(key).and_then(Value::as_bool) {
            return Some(b);
        }
    }
    if let Some(img) = obj.get("image") {
        if let Some(b) = img.as_bool() {
            return Some(b);
        }
        if img.is_object() {
            if let Some(s) = img.get("supported").and_then(Value::as_bool) {
                return Some(s);
            }
        }
    }
    if let Some(caps) = obj.get("capabilities") {
        if let Some(b) = caps.get("image").and_then(Value::as_bool) {
            return Some(b);
        }
        if let Some(b) = caps.get("vision").and_then(Value::as_bool) {
            return Some(b);
        }
        if let Some(inp) = caps.get("input") {
            if let Some(b) = value_mentions_image(inp) {
                return Some(b);
            }
        }
    }
    None
}

pub fn model_supports_image(m: &ModelOption) -> bool {
    let k = m.combined_id();
    let clean = key_for_image_map(&m.provider, &m.id);
    IMAGE_CAPABILITIES.with(|c| {
        let map = c.borrow();
        map.get(&k).or_else(|| map.get(&clean)).copied().unwrap_or(false)
    })
}
/// Format context window tokens compactly: `1000000 -> "1M"`, `128000 -> "128k"`.
pub fn format_context_window(tokens: u64) -> String {
    const M: u64 = 1_000_000;
    const K: u64 = 1_000;
    if tokens >= M {
        if tokens % M == 0 {
            format!("{}M", tokens / M)
        } else {
            format!("{:.1}M", tokens as f64 / M as f64).replace(".0M", "M")
        }
    } else if tokens >= K {
        if tokens % K == 0 {
            format!("{}k", tokens / K)
        } else {
            format!("{:.1}k", tokens as f64 / K as f64)
        }
    } else {
        tokens.to_string()
    }
}

/// Lowercase and strip separators `[\s\-_.:/\\]` just like TUI `normalizeModelSearchText`.
pub fn normalize_model_search_text(value: &str) -> String {
    value
        .chars()
        .filter(|c| !matches!(c, ' ' | '\t' | '\n' | '\r' | '-' | '_' | '.' | '/' | ':' | '\\'))
        .flat_map(char::to_lowercase)
        .collect()
}

fn is_word_sep(ch: char) -> bool {
    matches!(ch, ' ' | '-' | '_' | '.' | '/' | '\\' | ':')
}

/// TUI `fuzzyMatch`: subsequence with consecutive-run bonus, word boundary bonus
/// (-10), gap penalty (2 per skipped char), position term (i * 0.1), exact-field
/// bonus (-100), plus letters/digits swap fallback (+5).
fn fuzzy_score_raw(query: &str, text: &str) -> Option<f64> {
    fn match_one(q: &str, t: &str) -> Option<f64> {
        let qc: Vec<char> = q.chars().collect();
        let tc: Vec<char> = t.chars().collect();
        if qc.is_empty() {
            return Some(0.0);
        }
        if qc.len() > tc.len() {
            return None;
        }
        let mut qi = 0usize;
        let mut score = 0.0f64;
        let mut last: isize = -1;
        let mut consec = 0u32;
        for (i, &ch) in tc.iter().enumerate() {
            if qi < qc.len() && ch == qc[qi] {
                let boundary = i == 0 || is_word_sep(tc[i - 1]);
                if last == i as isize - 1 {
                    consec += 1;
                    score -= (consec as f64) * 5.0;
                } else {
                    consec = 0;
                    if last >= 0 {
                        score += ((i as isize - last - 1) as f64) * 2.0;
                    }
                }
                if boundary {
                    score -= 10.0;
                }
                score += (i as f64) * 0.1;
                last = i as isize;
                qi += 1;
            }
        }
        if qi < qc.len() {
            return None;
        }
        if q == t {
            score -= 100.0;
        }
        Some(score)
    }

    let q_low = query.to_lowercase();
    let t_low = text.to_lowercase();
    if let Some(s) = match_one(&q_low, &t_low) {
        return Some(s);
    }

    let chars: Vec<char> = q_low.chars().collect();
    let letters_then_digits = chars.iter().take_while(|c| c.is_ascii_alphabetic()).count();
    let digits_then_letters = chars.iter().take_while(|c| c.is_ascii_digit()).count();
    let swap: Option<String> = if letters_then_digits > 0 && letters_then_digits < chars.len() {
        let first: String = chars[..letters_then_digits].iter().collect();
        let rest: String = chars[letters_then_digits..].iter().collect();
        if rest.chars().all(|c| c.is_ascii_digit()) {
            Some(format!("{}{}", rest, first))
        } else {
            None
        }
    } else if digits_then_letters > 0 && digits_then_letters < chars.len() {
        let first: String = chars[..digits_then_letters].iter().collect();
        let rest: String = chars[digits_then_letters..].iter().collect();
        if rest.chars().all(|c| c.is_ascii_alphabetic()) {
            Some(format!("{}{}", rest, first))
        } else {
            None
        }
    } else {
        None
    };

    if let Some(sq) = swap {
        if let Some(s) = match_one(&sq, &t_low) {
            return Some(s + 5.0);
        }
    }
    None
}

/// Score a model against a query. Returns `None` when not matched, lower is better.
///
/// Quality tiers (mirroring TUI `ModelSearchMatchQuality`):
/// - `0`: exact normalized short id (tier 0)
/// - `1000`: exact normalized `id` or `provider/id` (tier 1)
/// - `2000..5900`: every query token is a prefix of a field or field token (tier 2)
/// - `6000+`: fuzzy subsequence match across normalized fields (tier 3)
pub fn score_model_match(model: &ModelOption, query: &str) -> Option<i32> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return Some(0);
    }
    let norm_q = normalize_model_search_text(trimmed);
    if norm_q.is_empty() {
        return Some(0);
    }

    let short_id = model.short_id();
    let full_a = model.id.clone();
    let full_b = model.combined_id();

    let norm_short = normalize_model_search_text(short_id);
    if norm_short == norm_q {
        return Some(0);
    }
    if normalize_model_search_text(&full_a) == norm_q || normalize_model_search_text(&full_b) == norm_q {
        return Some(1_000);
    }

    let all_fields = [
        short_id.to_string(),
        full_a,
        full_b,
        model.name.clone(),
        model.provider.clone(),
    ];
    let norm_fields: Vec<String> = all_fields.iter().map(|f| normalize_model_search_text(f)).collect();

    let field_tokens: Vec<String> = all_fields
        .iter()
        .flat_map(|f| f.split(|c: char| matches!(c, ' ' | '/' | '_' | '-' | '.' | ':')))
        .map(normalize_model_search_text)
        .filter(|t| !t.is_empty())
        .collect();

    let norm_tokens: Vec<String> = trimmed
        .split_whitespace()
        .map(normalize_model_search_text)
        .filter(|t| !t.is_empty())
        .collect();
    if norm_tokens.is_empty() {
        return Some(0);
    }

    let mut total_fuzzy = 0.0f64;
    for tok in &norm_tokens {
        let best = norm_fields
            .iter()
            .filter_map(|nf| fuzzy_score_raw(tok, nf))
            .fold(f64::INFINITY, f64::min);
        if !best.is_finite() {
            return None;
        }
        total_fuzzy += best;
    }

    let is_prefix_or_token = norm_tokens.iter().all(|tok| {
        norm_fields.iter().any(|f| f.starts_with(tok.as_str()))
            || field_tokens.iter().any(|t| t.starts_with(tok.as_str()))
    });

    if is_prefix_or_token {
        Some((2_000.0 + total_fuzzy.clamp(-1_000.0, 3_900.0)) as i32)
    } else {
        Some((6_000.0 + total_fuzzy.clamp(-1_000.0, 90_000.0)) as i32)
    }
}

fn is_current_model(m: &ModelOption, current_model: &str) -> bool {
    let cur = current_model.trim();
    if cur.is_empty() || cur == "..." {
        return false;
    }
    let combined = m.combined_id();
    if cur.eq_ignore_ascii_case(&combined) || cur.eq_ignore_ascii_case(&m.id) {
        return true;
    }
    // If current_model is bare id or provider/id, compare provider + short id without double-counting nested slashes.
    let (cur_prov, cur_short) = match cur.split_once('/') {
        Some((p, rest)) => (Some(p), rest.rsplit('/').next().unwrap_or(rest)),
        None => (None, cur.rsplit('/').next().unwrap_or(cur)),
    };
    let m_short = m.short_id();
    if !cur_short.eq_ignore_ascii_case(m_short) {
        return false;
    }
    match cur_prov {
        Some(p) => p.eq_ignore_ascii_case(&m.provider) || cur.eq_ignore_ascii_case(&m.id),
        None => {
            // Bare short id match only counts when unambiguous enough for highlight;
            // rank_model_options keeps list order deterministic regardless.
            true
        }
    }
}

/// Filter and rank models: `current_model` match always first, then by score asc,
/// then case-insensitive `provider/id` (or `id`) lexicographical order.
pub fn rank_model_options(models: &[ModelOption], current_model: &str, query: &str) -> Vec<usize> {
    let mut matched: Vec<(usize, i32, bool, String)> = Vec::with_capacity(models.len());
    for (idx, m) in models.iter().enumerate() {
        if let Some(score) = score_model_match(m, query) {
            let sort_key = m.combined_id().to_lowercase();
            matched.push((idx, score, is_current_model(m, current_model), sort_key));
        }
    }
    matched.sort_by(|a, b| {
        b.2.cmp(&a.2)
            .then(a.1.cmp(&b.1))
            .then(a.3.cmp(&b.3))
            .then(a.0.cmp(&b.0))
    });
    matched.into_iter().map(|(i, _, _, _)| i).collect()
}

// ---------------------------------------------------------------------------
// Highlight helpers
// ---------------------------------------------------------------------------

fn highlight_ranges(label: &str, query: &str) -> Vec<Range<usize>> {
    let q = query.trim();
    if q.is_empty() || label.is_empty() {
        return Vec::new();
    }
    let low_label = label.to_lowercase();
    let low_q = q.to_lowercase();
    if let Some(pos) = low_label.find(&low_q) {
        let mut end = (pos + low_q.len()).min(label.len());
        while end > pos && !label.is_char_boundary(end) {
            end -= 1;
        }
        let mut start = pos;
        while start > 0 && !label.is_char_boundary(start) {
            start -= 1;
        }
        if end > start {
            return vec![start..end];
        }
    }

    let norm_chars: Vec<(char, usize)> = label
        .char_indices()
        .filter(|(_, c)| !matches!(c, ' ' | '-' | '_' | '.' | '/' | ':' | '\\'))
        .map(|(b, c)| (c.to_ascii_lowercase(), b))
        .collect();
    let q_norm = normalize_model_search_text(q);
    let q_chars: Vec<char> = q_norm.chars().collect();
    if q_chars.is_empty() || q_chars.len() > norm_chars.len() {
        return Vec::new();
    }
    let mut qi = 0usize;
    let mut byte_positions = Vec::new();
    for &(ch, bpos) in &norm_chars {
        if qi < q_chars.len() && ch == q_chars[qi] {
            byte_positions.push(bpos);
            qi += 1;
        }
    }
    if qi < q_chars.len() {
        return Vec::new();
    }
    byte_positions.sort_unstable();
    byte_positions.dedup();
    let mut out: Vec<Range<usize>> = Vec::new();
    for start in byte_positions {
        let ch = label[start..].chars().next().unwrap_or(' ');
        let end = start + ch.len_utf8();
        if let Some(last) = out.last_mut() {
            if last.end == start {
                last.end = end;
                continue;
            }
        }
        out.push(start..end);
    }
    out
}

fn highlighted_text(label: String, query: &str, accent: Hsla, bold: bool) -> StyledText {
    let highlights: Vec<(Range<usize>, gpui_kit::HighlightStyle)> = highlight_ranges(&label, query)
        .into_iter()
        .filter(|r| r.end <= label.len() && label.is_char_boundary(r.start) && label.is_char_boundary(r.end))
        .map(|r| {
            (
                r,
                gpui_kit::HighlightStyle {
                    color: Some(accent),
                    font_weight: if bold { Some(FontWeight::SEMIBOLD) } else { None },
                    ..Default::default()
                },
            )
        })
        .collect();
    StyledText::new(label).with_highlights(highlights)
}


// ---------------------------------------------------------------------------
// Search input lifecycle & actions
// ---------------------------------------------------------------------------

fn provider_key_for(m: &ModelOption) -> String {
    if m.provider.is_empty() {
        "default".to_string()
    } else {
        m.provider.clone()
    }
}

fn available_providers(catalog: &[ModelOption]) -> Vec<String> {
    let mut set: HashSet<String> = HashSet::new();
    for m in catalog {
        set.insert(provider_key_for(m));
    }
    let mut out: Vec<String> = set.into_iter().collect();
    out.sort_by_key(|s| s.to_lowercase());
    out
}

fn filtered_ranked_indices(
    catalog: &[ModelOption],
    current_model: &str,
    query: &str,
    selected_provider: Option<&str>,
) -> Vec<usize> {
    let ranked = rank_model_options(catalog, current_model, query);
    if !query.trim().is_empty() {
        // Non-empty search term always searches globally across all providers.
        return ranked;
    }
    let Some(p) = selected_provider else {
        return ranked;
    };
    ranked
        .into_iter()
        .filter(|&idx| provider_key_for(&catalog[idx]) == p)
        .collect()
}

fn select_current_ranked_and_close(cx: &mut App) {
    let catalog = models_catalog_cache();
    let query = SEARCH_INPUT
        .with(|i| i.borrow().clone())
        .map(|e| e.read(cx).value().to_string())
        .unwrap_or_else(|| LAST_QUERY.with(|q| q.borrow().clone()));
    let cur_model = CURRENT_MODEL_SNAPSHOT.with(|c| c.borrow().clone());
    let sel_prov = SELECTED_PROVIDER.with(|p| p.borrow().clone());
    let ranked = filtered_ranked_indices(&catalog, &cur_model, &query, sel_prov.as_deref());
    if ranked.is_empty() {
        return;
    }
    let cur = SELECTED_IDX.with(|s| s.get()).min(ranked.len() - 1);
    if let Some(&cat_idx) = ranked.get(cur) {
        let m = catalog[cat_idx].clone();
        SELECT_SEQ.with(|s| s.set(s.get() + 1));
        LAST_SELECT_COMBINED.with(|l| *l.borrow_mut() = Some(m.combined_id()));
        push_select(&m);
        { /* model selection already queued via push_select above; app render pump drains it safely without double-leasing */ }
    }
}


fn notify_app_redraw(cx: &mut App) {
    // Never re-borrow root `PrimeAgentApp` entity from inside action/mouse listeners (double-lease panic).
    cx.refresh_windows();
}

fn ensure_search_input_in_host(window: &mut Window, cx: &mut App) -> Entity<InputState> {
    if let Some(ent) = SEARCH_INPUT.with(|i| i.borrow().clone()) {
        SEARCH_FH.with(|f| *f.borrow_mut() = Some(ent.read(cx).focus_handle(cx)));
        return ent;
    }
    let ent = cx.new(|cx| InputState::new(window, cx).placeholder("Search models..."));
    let sub = cx.subscribe(&ent, move |emitter, event: &InputEvent, cx| {
        match event {
            InputEvent::Change => {
                let q = emitter.read(cx).value().to_string();
                LAST_QUERY.with(|l| *l.borrow_mut() = q);
                SELECTED_IDX.with(|s| s.set(0));
                SCROLL_HANDLE.with(|sh| sh.borrow().set_offset(point(px(0.), px(0.))));
                notify_app_redraw(cx);
            }
            InputEvent::PressEnter { .. } => {
                if is_model_selector_open() {
                    select_current_ranked_and_close(cx);
                    notify_app_redraw(cx);
                }
            }
            _ => {}
        }
    });
    SEARCH_SUB.with(|s| *s.borrow_mut() = Some(sub));
    SEARCH_FH.with(|f| *f.borrow_mut() = Some(ent.read(cx).focus_handle(cx)));
    SEARCH_INPUT.with(|i| *i.borrow_mut() = Some(ent.clone()));
    ent
}

/// RenderOnce host that creates/owns `InputState` with the REAL `&mut Window`
/// passed into render (never `cx.windows()`, which is empty during draw/dispatch).
#[derive(gpui_kit::IntoElement)]
struct ModelSearchHost {
    text_muted: gpui_kit::Hsla,
}

impl gpui_kit::RenderOnce for ModelSearchHost {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        let ent = ensure_search_input_in_host(window, cx);
        if CLEAR_INPUT_PENDING.with(|f| f.replace(false)) {
            if !ent.read(cx).value().is_empty() {
                ent.update(cx, |st, cx| st.set_value("", window, cx));
            }
            LAST_QUERY.with(|q| q.borrow_mut().clear());
        }

        if is_model_selector_open() && FOCUS_PENDING.with(|f| f.get()) {
            FOCUS_PENDING.with(|f| f.set(false));
            FOCUS_ZONE.with(|z| z.set(SelectorFocusZone::Models));
            let target = ent.clone();
            window.defer(cx, move |window, cx| {
                target.update(cx, |st, cx| st.focus(window, cx));
                cx.refresh_windows();
            });
        }

        let click_ent = ent.clone();
        div()
            .id("model-selector-search-input-host")
            .debug_selector(|| "model-selector-search-input".to_string())
            .flex_1()
            .min_w_0()
            .h(px(30.))
            .flex()
            .items_center()
            .on_mouse_down(MouseButton::Left, move |_ev, window, cx| {
                FOCUS_ZONE.with(|z| z.set(SelectorFocusZone::Models));
                click_ent.update(cx, |st, cx| st.focus(window, cx));
                cx.stop_propagation();
                cx.refresh_windows();
            })
            .child(
                Input::new(&ent)
                    .xsmall()
                    .h(px(28.))
                    .w_full()
                    .appearance(false)
                    .bordered(false)
                    .cleanable(true)
                    .bg(transparent_black())
                    .text_size(px(12.))
                    .prefix(icon("search", 13.0, self.text_muted)),
            )
    }
}

// ---------------------------------------------------------------------------
// Selection & keyboard navigation helpers
// ---------------------------------------------------------------------------

fn push_select(m: &ModelOption) {
    SELECTOR_ACTIONS.with(|a| {
        a.borrow_mut().push(ModelSelectorAction::Select {
            id: m.id.clone(),
            provider: m.provider.clone(),
            combined: m.combined_id(),
        });
    });
    SELECT_SEQ.with(|s| s.set(s.get() + 1));
    LAST_SELECT_COMBINED.with(|l| *l.borrow_mut() = Some(m.combined_id()));
    close_model_selector();
}

fn select_model_now(m: &ModelOption, app: &mut PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) {
    push_select(m);
    app.open_dropdown = None;
    crate::components::composer::clear_model_dropdown_state();
    drain_model_selector_actions(app, cx);
    cx.notify();
}

fn scroll_selected_into_view(sh: &ScrollHandle, idx: usize, total: usize, list_h: f32, row_h: f32) {
    if total == 0 {
        return;
    }
    let cur_off_y = sh.offset().y.to_f64() as f32;
    let top_row = (-cur_off_y / row_h).floor().max(0.0) as usize;
    let vis = ((list_h / row_h).floor() as usize).max(1);
    if idx < top_row {
        sh.set_offset(point(px(0.), px(-(idx as f32) * row_h)));
    } else if idx >= top_row + vis {
        let new_top = idx + 1 - vis;
        sh.set_offset(point(px(0.), px(-(new_top as f32) * row_h)));
    }
}

fn scroll_provider_into_view(sh: &ScrollHandle, idx: usize, total: usize) {
    let list_h = LAST_LIST_H.with(|h| h.get());
    scroll_selected_into_view(sh, idx, total, list_h, PROVIDER_ROW_H);
}

fn move_provider_selection(delta: isize, catalog: &[ModelOption]) {
    let providers = available_providers(catalog);
    let count = providers.len() + 1; // +1 for All providers
    let cur = PROVIDER_IDX.with(|i| i.get()).min(count - 1);
    let next = if delta < 0 {
        cur.saturating_sub(delta.unsigned_abs())
    } else {
        cur.saturating_add(delta as usize).min(count - 1)
    };
    PROVIDER_IDX.with(|i| i.set(next));
    SELECTED_IDX.with(|s| s.set(0));
    SCROLL_HANDLE.with(|sh| sh.borrow().set_offset(point(px(0.), px(0.))));
    if next == 0 {
        SELECTED_PROVIDER.with(|p| *p.borrow_mut() = None);
    } else {
        SELECTED_PROVIDER.with(|p| *p.borrow_mut() = Some(providers[next - 1].clone()));
    }
    scroll_provider_into_view(
        &PROVIDER_SCROLL_HANDLE.with(|s| s.borrow().clone()),
        next,
        count,
    );
}

fn current_query_for_popover(cx: &App) -> String {
    SEARCH_INPUT
        .with(|i| i.borrow().clone())
        .map(|e| e.read(cx).value().to_string())
        .unwrap_or_else(|| LAST_QUERY.with(|q| q.borrow().clone()))
}

fn handle_selector_key(
    key: &str,
    this: &mut PrimeAgentApp,
    window: &mut Window,
    cx: &mut Context<PrimeAgentApp>,
) -> bool {
    if !is_model_selector_open() {
        return false;
    }
    let catalog = models_catalog_cache();
    match key {
        "tab" => {
            handle_tab_zone(window, cx);
            true
        }
        "right" => {
            if FOCUS_ZONE.with(|z| z.get()) == SelectorFocusZone::Providers {
                FOCUS_ZONE.with(|z| z.set(SelectorFocusZone::Models));
                if let Some(fh) = model_selector_search_focus_handle() {
                    fh.focus(window, cx);
                }
                cx.notify();
                return true;
            }
            false
        }
        "up" | "down" | "pageup" | "pagedown" => {
            let zone = FOCUS_ZONE.with(|z| z.get());
            if zone == SelectorFocusZone::Providers {
                let delta = match key {
                    "up" => -1,
                    "down" => 1,
                    "pageup" => -8,
                    _ => 8,
                };
                move_provider_selection(delta, &catalog);
                cx.notify();
                return true;
            }
            let q_now = current_query_for_popover(cx);
            let cur_snap = CURRENT_MODEL_SNAPSHOT.with(|c| c.borrow().clone());
            let sel_prov = SELECTED_PROVIDER.with(|p| p.borrow().clone());
            let ranked = filtered_ranked_indices(&catalog, &cur_snap, &q_now, sel_prov.as_deref());
            let n = ranked.len();
            if n == 0 {
                return true;
            }
            let cur = SELECTED_IDX.with(|s| s.get()).min(n - 1);
            let next = match key {
                "up" => {
                    if cur == 0 {
                        n - 1
                    } else {
                        cur - 1
                    }
                }
                "down" => (cur + 1) % n,
                "pageup" => cur.saturating_sub(8),
                _ => (cur + 8).min(n - 1),
            };
            SELECTED_IDX.with(|s| s.set(next));
            KEYBOARD_NAV_DIRTY.with(|k| k.set(true));
            let sh = SCROLL_HANDLE.with(|s| s.borrow().clone());
            let list_h = LAST_LIST_H.with(|h| h.get());
            scroll_selected_into_view(&sh, next, n, list_h, ROW_H);
            cx.notify();
            true
        }
        "enter" => {
            // Confirming a highlighted provider switches focus into its filtered Models list
            // instead of abruptly selecting a model and closing the popover.
            if FOCUS_ZONE.with(|z| z.get()) == SelectorFocusZone::Providers {
                FOCUS_ZONE.with(|z| z.set(SelectorFocusZone::Models));
                if let Some(fh) = model_selector_search_focus_handle() {
                    fh.focus(window, cx);
                }
                cx.notify();
                return true;
            }
            let q_now = current_query_for_popover(cx);
            let cur_snap = CURRENT_MODEL_SNAPSHOT.with(|c| c.borrow().clone());
            let sel_prov = SELECTED_PROVIDER.with(|p| p.borrow().clone());
            let ranked = filtered_ranked_indices(&catalog, &cur_snap, &q_now, sel_prov.as_deref());
            if ranked.is_empty() {
                return true;
            }
            let cur = SELECTED_IDX.with(|s| s.get()).min(ranked.len() - 1);
            if let Some(&cat_idx) = ranked.get(cur) {
                select_model_now(&catalog[cat_idx], this, cx);
            }
            true
        }
        "escape" => {
            set_model_selector_open(false);
            this.open_dropdown = None;
            crate::components::composer::clear_model_dropdown_state();
            let _ = drain_model_selector_actions(this, cx);
            cx.notify();
            true
        }
        _ => false,
    }
}

fn handle_tab_zone(window: &mut Window, cx: &mut App) {
    if !is_model_selector_open() {
        return;
    }
    let next_zone = match FOCUS_ZONE.with(|z| z.get()) {
        SelectorFocusZone::Models => SelectorFocusZone::Providers,
        SelectorFocusZone::Providers => SelectorFocusZone::Models,
    };
    FOCUS_ZONE.with(|z| z.set(next_zone));
    let fh_opt = match next_zone {
        SelectorFocusZone::Models => model_selector_search_focus_handle(),
        SelectorFocusZone::Providers => PROVIDER_LIST_FH.with(|f| f.borrow().clone()),
    };
    if let Some(fh) = fh_opt {
        fh.focus(window, cx);
    }
    notify_app_redraw(cx);
}

// ---------------------------------------------------------------------------
// Popover rendering
// ---------------------------------------------------------------------------

fn trigger_bounds_from_textarea_ib(ib: Bounds<Pixels>) -> Option<Bounds<Pixels>> {
    if ib.size.width <= px(0.) || ib.size.height <= px(0.) {
        return None;
    }
    // Textarea inner TextElement `input_bounds` sits inside the composer input_row
    // (`pt=2px`, `pb=8px`) and multi-line editor padding (`top=8px`, `left=10px`).
    // Relative to the model button in the top toolbar (`h=22`, `left=card.left+11`):
    //   btn.left = input_bounds.left - 10
    //   btn.top  = input_bounds.top - 36 (empty draft baseline; refined with canvas
    //              wrapper geometry when attachments or multi-line drafts shift card)
    //   btn.h    = 22
    let left = f32::from(ib.origin.x) - 10.0;
    let top = f32::from(ib.origin.y) - 36.0;
    Some(Bounds::new(
        point(px(left), px(top)),
        size(px(132.0), px(22.0)),
    ))
}

#[allow(dead_code)]
pub fn render_model_selector_popover(
    anchor_width: f32,
    current_model: &str,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let owner = crate::components::composer::model_dropdown_leaf();
    render_model_selector_popover_for_leaf(owner.as_deref(), anchor_width, current_model, p, cx)
}

pub fn render_model_selector_popover_for_leaf(
    leaf_id: Option<&str>,
    anchor_width: f32,
    current_model: &str,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    if !is_model_selector_open() {
        return div().w(px(0.)).h(px(0.)).into_any_element();
    }
    POPOVER_APP.with(|slot| *slot.borrow_mut() = Some(cx.weak_entity()));
    // NEVER read `cx.entity()` or `MAIN_APP` here: this function runs inside
    // PrimeAgentApp's render lease, so `app.read(cx)` would panic with entity-map
    // reentrant borrow ("cannot read ... while it is already being updated").
    CURRENT_MODEL_SNAPSHOT.with(|c| *c.borrow_mut() = current_model.to_string());

    let resolved_leaf: Option<String> = leaf_id
        .map(|s| s.to_string())
        .or_else(crate::components::composer::model_dropdown_leaf)
        .or_else(crate::components::composer::primary_leaf_hint);

    // Prefer the clicked leaf's own cached TextareaState before PRIMARY_TEXTAREA_INPUT so
    // non-primary split panes never borrow Pane 0's anchor coordinates.
    let textarea_ent: Option<gpui_kit::Entity<gpui_kit::component::input::TextareaState>> =
        resolved_leaf
            .as_deref()
            .and_then(crate::components::composer::cached_leaf_input)
            .or_else(|| PRIMARY_TEXTAREA_INPUT.with(|t| t.borrow().clone()));


    let catalog = models_catalog_cache();
    let total_catalog = catalog.len();
    let providers = available_providers(&catalog);

    // `input` element is built inside ModelSearchHost with real `window`; the
    // cached Entity is created on the first frame and reused thereafter.
    let query = SEARCH_INPUT
        .with(|i| i.borrow().clone())
        .map(|e| e.read(cx).value().to_string())
        .unwrap_or_else(|| LAST_QUERY.with(|q| q.borrow().clone()));
    LAST_QUERY.with(|q| *q.borrow_mut() = query.clone());

    let sel_provider = SELECTED_PROVIDER.with(|p| p.borrow().clone());
    let filtered_indices = filtered_ranked_indices(&catalog, current_model, &query, sel_provider.as_deref());
    let total = filtered_indices.len();

    LAST_VISIBLE_MODEL_IDS.with(|v| {
        *v.borrow_mut() = filtered_indices
            .iter()
            .map(|&i| catalog[i].combined_id())
            .collect();
    });

    let sel_idx = SELECTED_IDX.with(|s| s.get()).min(total.saturating_sub(1));
    if total > 0 {
        SELECTED_IDX.with(|s| s.set(sel_idx));
    }
    let (vp_w, vp_h) = LAST_VP_SIZE.with(|s| s.get());
    let base_width = if anchor_width >= 560.0 { anchor_width.min(680.0) } else { POPOVER_WIDTH };
    let width = if vp_w > 100.0 {
        base_width.min((vp_w - 24.0).max(320.0))
    } else {
        base_width
    };
    let panel_h = if vp_h > 100.0 {
        MAX_H.min((vp_h * 0.72).max(260.0))
    } else {
        MAX_H
    };
    let list_h = (panel_h - SEARCH_H - FOOTER_H).max(160.0);
    let provider_col_w = if width < 480.0 { 136.0 } else { PROVIDER_COL_W };
    LAST_LIST_H.with(|h| h.set(list_h));

    let scroll_handle = SCROLL_HANDLE.with(|s| s.borrow().clone());
    if total > 0 && KEYBOARD_NAV_DIRTY.with(|k| k.replace(false)) {
        scroll_selected_into_view(&scroll_handle, sel_idx, total, list_h, ROW_H);
    }

    let bg_input = p.c(&p.bg_input);
    let bg_hover = p.c(&p.bg_hover);
    let bg_active = p.c(&p.bg_active);
    let border_subtle = p.c(&p.border_subtle);
    let text_primary = p.c(&p.text_primary);
    let text_secondary = p.c(&p.text_secondary);
    let text_muted = p.c(&p.text_muted);
    let text_faint = p.c(&p.text_faint);
    let accent = p.c(&p.accent);
    let prov_focused = FOCUS_ZONE.with(|z| z.get()) == SelectorFocusZone::Providers;

    // ---- 1. Global search header ----
    let search_row = div()
        .id("model-selector-search-row")
        .debug_selector(|| "model-selector-search-row".to_string())
        .w_full()
        .h(px(SEARCH_H))
        .px(px(10.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .bg(bg_input)
        .border_b_1()
        .border_color(if !prov_focused { accent.alpha(0.35) } else { border_subtle })
        .on_mouse_down(MouseButton::Left, |_ev, _w, _cx| {
            FOCUS_ZONE.with(|z| z.set(SelectorFocusZone::Models));
        })
        .child(
            ModelSearchHost {
                text_muted,
            },
        );

    // ---- 2. Left column: Providers ----
    let provider_list_fh = PROVIDER_LIST_FH.with(|f| {
        let mut b = f.borrow_mut();
        if b.is_none() {
            *b = Some(cx.focus_handle());
        }
        b.clone().unwrap()
    });
    let provider_sh = PROVIDER_SCROLL_HANDLE.with(|s| s.borrow().clone());

    let all_active = sel_provider.is_none();
    let all_row = div()
        .id("model-selector-provider-all")
        .debug_selector(|| "model-selector-provider-all".to_string())
        .w_full()
        .h(px(PROVIDER_ROW_H))
        .px(px(10.))
        .flex()
        .items_center()
        .justify_between()
        .cursor_pointer()
        .rounded(px(4.))
        .bg(if all_active { bg_active } else { transparent_black() })
        .border_1()
        .border_color(if all_active && prov_focused { accent.alpha(0.65) } else { transparent_black() })
        .hover(move |s| s.bg(bg_hover))
        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _ev, _w, cx| {
            SELECTED_PROVIDER.with(|p| *p.borrow_mut() = None);
            PROVIDER_IDX.with(|i| i.set(0));
            SELECTED_IDX.with(|s| s.set(0));
            FOCUS_ZONE.with(|z| z.set(SelectorFocusZone::Models));
            SCROLL_HANDLE.with(|sh| sh.borrow().set_offset(point(px(0.), px(0.))));
            this.open_dropdown = Some("composer-model".to_string());
            cx.stop_propagation();
            cx.notify();
        }))
        .child(div().text_size(px(11.5)).text_color(text_primary).child("All providers"))
        .child(
            div()
                .font_family(FONT_MONO)
                .text_size(px(10.))
                .text_color(text_faint)
                .child(format!("{}", total_catalog)),
        );

    let mut provider_items = div().w_full().flex().flex_col().gap(px(2.)).child(all_row);
    for (p_idx, prov) in providers.iter().enumerate() {
        let prov_name = prov.clone();
        let prov_for_click = prov.clone();
        let prov_label = prov.clone();
        let count = catalog.iter().filter(|m| provider_key_for(m) == *prov).count();
        let active = sel_provider.as_deref() == Some(prov_name.as_str());
        let row_idx = p_idx + 1;
        let row = div()
            .id(SharedString::from(format!("model-selector-provider-{}", row_idx)))
            .debug_selector(move || format!("model-selector-provider-{}", prov_name))
            .w_full()
            .h(px(PROVIDER_ROW_H))
            .px(px(10.))
            .flex()
            .items_center()
            .justify_between()
            .cursor_pointer()
            .rounded(px(4.))
            .bg(if active { bg_active } else { transparent_black() })
            .border_1()
            .border_color(if active && prov_focused { accent.alpha(0.65) } else { transparent_black() })
            .hover(move |s| s.bg(bg_hover))
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, _ev, _w, cx| {
                SELECTED_PROVIDER.with(|p| *p.borrow_mut() = Some(prov_for_click.clone()));
                PROVIDER_IDX.with(|i| i.set(row_idx));
                SELECTED_IDX.with(|s| s.set(0));
                FOCUS_ZONE.with(|z| z.set(SelectorFocusZone::Models));
                SCROLL_HANDLE.with(|sh| sh.borrow().set_offset(point(px(0.), px(0.))));
                this.open_dropdown = Some("composer-model".to_string());
                cx.stop_propagation();
                cx.notify();
            }))
            .child(
                div()
                    .min_w_0()
                    .flex_1()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .text_size(px(11.5))
                    .text_color(if active { text_primary } else { text_secondary })
                    .child(prov_label),
            )
            .child(
                div()
                    .font_family(FONT_MONO)
                    .text_size(px(10.))
                    .text_color(text_faint)
                    .child(format!("{}", count)),
            );
        provider_items = provider_items.child(row);
    }

    let provider_viewport = div()
        .id("model-selector-provider-list")
        .debug_selector(|| "model-selector-provider-list".to_string())
        .w(px(provider_col_w))
        .h_full()
        .p(px(4.))
        .overflow_y_scroll()
        .overflow_x_hidden()
        .track_scroll(&provider_sh)
        .track_focus(&provider_list_fh)
        .child(provider_items);

    let provider_col = div()
        .relative()
        .w(px(provider_col_w))
        .flex_shrink_0()
        .h_full()
        .bg(if prov_focused { accent.alpha(0.04) } else { transparent_black() })
        .border_r_1()
        .border_color(if prov_focused { accent.alpha(0.50) } else { border_subtle })
        .child(provider_viewport)
        .child(Scrollbar::vertical(&provider_sh).mode(ScrollbarMode::Hover));

    // ---- 3. Right column: models ----
    let offset_y = (-scroll_handle.offset().y.to_f64() as f32).max(0.0);
    let first_visible = ((offset_y / ROW_H).floor() as usize).min(total);
    let visible_span = (list_h / ROW_H).ceil() as usize + 1;
    let window_start = first_visible.saturating_sub(OVERSCAN);
    let window_end = (first_visible + visible_span + OVERSCAN).min(total);

    let list_viewport: AnyElement = if total == 0 {
        let msg = if total_catalog == 0 {
            if MODEL_CONNECTED_HINT.with(|c| c.get()) {
                "No models available"
            } else {
                "Connecting to model catalog..."
            }
        } else {
            "No matching models"
        };
        div()
            .id("model-selector-list-viewport")
            .debug_selector(|| "model-selector-list-viewport".to_string())
            .flex_1()
            .h_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap(px(8.))
            .child(icon(if total_catalog == 0 { "cpu" } else { "search" }, 16.0, text_faint))
            .child(div().text_size(px(12.)).text_color(text_muted).child(msg))
            .into_any_element()
    } else {
        let mut spacer = div()
            .w_full()
            .relative()
            .h(px((total as f32) * ROW_H));

        for display_idx in window_start..window_end {
            let model = catalog[filtered_indices[display_idx]].clone();
            let is_selected = display_idx == sel_idx;
            let is_cur_model = is_current_model(&model, current_model);
            let m_name = if model.name.is_empty() {
                model.short_id().to_string()
            } else {
                model.name.clone()
            };
            let m_secondary = if query.trim().is_empty() {
                // Model id secondary line; show provider/id when inside All or filtered.
                model.combined_id()
            } else {
                // Global search result: label owning provider prominently plus id.
                format!("{} ({})", model.provider_or_default(), model.combined_id())
            };
            let m_reasoning = model.reasoning;
            let m_image = model_supports_image(&model);
            let m_ctx = model.context_window;
            let model_for_click = model.clone();
            let slug = row_selector_slug(&model.combined_id());

            let title_label = div()
                .flex_1()
                .min_w_0()
                .overflow_hidden()
                .whitespace_nowrap()
                .text_ellipsis()
                .text_size(px(12.))
                .font_weight(if is_selected || is_cur_model { FontWeight::SEMIBOLD } else { FontWeight::MEDIUM })
                .text_color(if is_selected || is_cur_model { text_primary } else { text_secondary })
                .child(highlighted_text(m_name, &query, accent, is_selected || is_cur_model));

            let mut line1 = div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(6.))
                .child(title_label);

            if m_reasoning {
                line1 = line1.child(
                    div()
                        .id(SharedString::from(format!("model-reasoning-badge-{}", display_idx)))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .tooltip(tooltip_fn("Supports reasoning".to_string()))
                        .child(icon("zap", 10.0, accent))
                        .child(
                            div()
                                .font_family(FONT_MONO)
                                .text_size(px(9.))
                                .text_color(accent)
                                .child("reasoning"),
                        ),
                );
            }
            if m_image {
                line1 = line1.child(
                    div()
                        .id(SharedString::from(format!("model-image-badge-{}", display_idx)))
                        .flex_shrink_0()
                        .flex()
                        .items_center()
                        .tooltip(tooltip_fn("Supports image input".to_string()))
                        .child(icon("image", 11.0, text_muted)),
                );
            }

            let line2 = div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .text_size(px(10.))
                .text_color(text_muted)
                .overflow_hidden()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_color(text_muted)
                        .child(m_secondary),
                )
                .when_some(m_ctx, |d, cw| {
                    d.child(
                        div()
                            .flex_shrink_0()
                            .font_family(FONT_MONO)
                            .text_color(text_faint)
                            .child(format!("{} ctx", format_context_window(cw))),
                    )
                });

            let right_slot = if is_cur_model {
                div().flex_shrink_0().child(icon("check", 13.0, accent)).into_any_element()
            } else {
                div().w(px(13.)).h(px(13.)).flex_shrink_0().into_any_element()
            };

            let row = div()
                .id(SharedString::from(format!("model-sel-row-{}", display_idx)))
                .debug_selector(move || format!("model-selector-row-{}", slug))
                .absolute()
                .left(px(4.))
                .right(px(4.))
                .top(px(display_idx as f32 * ROW_H + 2.))
                .h(px(ROW_H - 4.))
                .px(px(8.))
                .rounded(px(5.))
                .bg(if is_selected { bg_active } else { transparent_black() })
                .hover(move |s| s.bg(bg_hover))
                .cursor_pointer()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(8.))
                .on_mouse_down(MouseButton::Left, cx.listener(move |this, _ev, _w, cx| {
                    cx.stop_propagation();
                    select_model_now(&model_for_click, this, cx);
                }))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .justify_center()
                        .gap(px(2.))
                        .child(line1)
                        .child(line2),
                )
                .child(right_slot);

            spacer = spacer.child(row);
        }

        div()
            .relative()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(
                div()
                    .id("model-selector-list-viewport")
                    .debug_selector(|| "model-selector-list-viewport".to_string())
                    .w_full()
                    .h_full()
                    .overflow_y_scroll()
                    .overflow_x_hidden()
                    .track_scroll(&scroll_handle)
                    .child(spacer),
            )
            .child(Scrollbar::vertical(&scroll_handle).mode(ScrollbarMode::Hover))
            .into_any_element()
    };

    let body = div()
        .w_full()
        .h(px(list_h))
        .flex()
        .flex_row()
        .child(provider_col)
        .child(list_viewport);

    let count_text = if total == total_catalog {
        format!("{} models", total_catalog)
    } else {
        format!("{} of {} models", total, total_catalog)
    };
    let mod_key = if cfg!(target_os = "macos") { "Cmd" } else { "Ctrl" };
    let hint_text = if width < 470.0 {
        "Up/Dn  Tab  Enter  Esc".to_string()
    } else if prov_focused {
        "Up/Dn providers  Enter/Right models  Tab  Esc".to_string()
    } else {
        format!("Up/Dn nav  Tab providers  Enter pick  {}+L / Esc", mod_key)
    };

    let footer = div()
        .w_full()
        .h(px(FOOTER_H))
        .px(px(10.))
        .gap(px(8.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .border_t_1()
        .border_color(border_subtle)
        .font_family(FONT_MONO)
        .text_size(px(9.5))
        .text_color(text_muted)
        .on_scroll(|_ev, _w, cx| cx.stop_propagation())
        .child(div().flex_shrink_0().whitespace_nowrap().child(count_text))
        .child(
            div()
                .min_w_0()
                .truncate()
                .whitespace_nowrap()
                .text_color(text_faint)
                .child(hint_text),
        );

    let tb_now = resolved_leaf
        .as_deref()
        .and_then(trigger_bounds_for_leaf)
        .or_else(|| {
            textarea_ent
                .as_ref()
                .and_then(|ent| trigger_bounds_from_textarea_ib(ent.read(cx).input_bounds()))
        });
    if let Some(tb) = tb_now {
        TRIGGER_BOUNDS.with(|t| *t.borrow_mut() = Some(tb));
    }
    let anchor_tb = tb_now.or_else(model_selector_trigger_bounds);
    let (pos_x, pos_y) = initial_panel_top_left(width, panel_h, anchor_tb);

    popover_box_from_parts(
        width,
        panel_h,
        p,
        popover_fh_for_popover(cx),
        cx,
        search_row,
        body,
        footer,
        pos_x,
        pos_y,
        resolved_leaf,
        anchor_tb,
        textarea_ent,
    )
}

fn tooltip_fn(label: String) -> impl Fn(&mut Window, &mut App) -> gpui_kit::AnyView + 'static {
    move |window, cx| Tooltip::new(label.clone()).build(window, cx)
}

impl ModelOption {
    fn provider_or_default(&self) -> String {
        provider_key_for(self)
    }
}

fn row_selector_slug(combined: &str) -> String {
    combined
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.' { c } else { '-' })
        .collect()
}

fn popover_fh_for_popover(cx: &mut Context<PrimeAgentApp>) -> FocusHandle {
    POPOVER_FH.with(|f| {
        let mut b = f.borrow_mut();
        if b.is_none() {
            *b = Some(cx.focus_handle());
        }
        b.clone().unwrap()
    })
}

thread_local! {
    static POPOVER_FH: RefCell<Option<FocusHandle>> = const { RefCell::new(None) };
}

fn popover_box_from_parts(
    width: f32,
    panel_h: f32,
    _p: &ThemePalette,
    panel_fh: FocusHandle,
    cx: &mut Context<PrimeAgentApp>,
    search_row: gpui_kit::Stateful<gpui_kit::Div>,
    body: gpui_kit::Div,
    footer: gpui_kit::Div,
    pos_x: f32,
    pos_y: f32,
    leaf_id: Option<String>,
    rendered_tb: Option<Bounds<Pixels>>,
    textarea_ent: Option<Entity<gpui_kit::component::input::TextareaState>>,
) -> AnyElement {
    let p = _p;
    let panel = div()
        .id("model-selector-popover")
        .debug_selector(|| "model-selector-popover".to_string())
        .occlude()
        .w(px(width))
        .h(px(panel_h))
        .rounded(px(7.))
        .bg(p.c(&p.bg_elevated))
        .border_1()
        .border_color(p.c(&p.border_strong))
        .shadow_lg()
        .flex()
        .flex_col()
        .overflow_hidden()
        .track_focus(&panel_fh)
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
        .on_scroll(|_ev, _w, cx| cx.stop_propagation())
        .on_action::<InputMoveUp>(cx.listener(|this, _ev: &InputMoveUp, window, cx| {
            if handle_selector_key("up", this, window, cx) {
                cx.stop_propagation();
            } else {
                cx.propagate();
            }
        }))
        .on_action::<InputMoveDown>(cx.listener(|this, _ev: &InputMoveDown, window, cx| {
            if handle_selector_key("down", this, window, cx) {
                cx.stop_propagation();
            } else {
                cx.propagate();
            }
        }))
        .on_action::<InputEnter>(cx.listener(|this, _ev: &InputEnter, window, cx| {
            if handle_selector_key("enter", this, window, cx) {
                cx.stop_propagation();
            } else {
                cx.propagate();
            }
        }))
        .on_action::<InputEscape>(cx.listener(|this, _ev: &InputEscape, window, cx| {
            if handle_selector_key("escape", this, window, cx) {
                cx.stop_propagation();
            } else {
                cx.propagate();
            }
        }))
        .on_action::<gpui_kit::component::input::IndentInline>(cx.listener(|_this, _ev, window, cx| {
            if is_model_selector_open() {
                handle_tab_zone(window, cx);
                cx.stop_propagation();
            } else {
                cx.propagate();
            }
        }))
        .on_action::<gpui_kit::component::input::OutdentInline>(cx.listener(|_this, _ev, window, cx| {
            if is_model_selector_open() {
                handle_tab_zone(window, cx);
                cx.stop_propagation();
            } else {
                cx.propagate();
            }
        }))
        .capture_key_down(cx.listener(move |this, ev: &KeyDownEvent, window, cx| {
            if !is_model_selector_open() {
                return;
            }
            let key = ev.keystroke.key.as_str();
            if key == "tab" {
                // Covers Tab / Shift+Tab when focus is outside the search Input (e.g. Providers column).
                handle_tab_zone(window, cx);
                cx.stop_propagation();
                return;
            }
            if key == "right" && FOCUS_ZONE.with(|z| z.get()) == SelectorFocusZone::Providers {
                if handle_selector_key("right", this, window, cx) {
                    cx.stop_propagation();
                }
                return;
            }
            if matches!(key, "up" | "down" | "enter" | "escape" | "pageup" | "pagedown") {
                // Handled by on_action above when keybindings dispatch them; this
                // covers the case where focus is on a non-Input element.
                if handle_selector_key(key, this, window, cx) {
                    cx.stop_propagation();
                }
            }
        }))
        .child(search_row)
        .child(body)
        .child(footer);


    // Backdrop covers the whole window, blocks clicks/scroll from reaching chat,
    // and closes the selector on outside click. Panel sits above backdrop and
    // uses `anchored().position_mode(Window)` for exact screen coordinates.
    let backdrop = anchored()
        .position_mode(AnchoredPositionMode::Window)
        .anchor(Anchor::TopLeft)
        .position(point(px(0.), px(0.)))
        .child(
            div()
                .id("model-selector-backdrop")
                .occlude()
                .w(px(20000.))
                .h(px(20000.))
                .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
                    // Never call `root.update(cx, ...)` from a mouse handler: the listener may
                    // already run inside a PrimeAgentApp lease (double-lease panic).
                    // `set_model_selector_open(false)` queues `ModelSelectorAction::Closed`,
                    // which the render pump drains to clear `open_dropdown` safely.
                    set_model_selector_open(false);
                    crate::components::composer::clear_model_dropdown_state();
                    cx.stop_propagation();
                    cx.refresh_windows();
                })
                .on_mouse_down(MouseButton::Right, |_ev, _w, cx| {
                    set_model_selector_open(false);
                    crate::components::composer::clear_model_dropdown_state();
                    cx.stop_propagation();
                    cx.refresh_windows();
                })
                .on_scroll(|_ev, _w, cx| cx.stop_propagation()),
        );

    let panel_anchored = anchored()
        .position_mode(AnchoredPositionMode::Window)
        .anchor(Anchor::TopLeft)
        .position(point(px(pos_x), px(pos_y)))
        .snap_to_window_with_margin(px(6.))
        .child(
            div()
                .w(px(width))
                .h(px(panel_h))
                .occlude()
                .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                .on_mouse_down(MouseButton::Right, |_ev, _w, cx| cx.stop_propagation())
                .on_scroll(|_ev, _w, cx| cx.stop_propagation())
                .child(panel),
        );

    // Tracker records the trigger bounds from the composer textarea's fresh
    // prepaint `input_bounds()` and live window viewport size during canvas prepaint
    // (window is available here directly; never call `cx.windows()`).
    let tracker = canvas(
        move |_b: Bounds<Pixels>, window: &mut Window, app_cx: &mut App| {
            let vp = window.viewport_size();
            let nw = f32::from(vp.width);
            let nh = f32::from(vp.height);
            if nw.is_finite() && nh.is_finite() && nw > 100.0 && nh > 100.0 {
                let (pw, ph) = LAST_VP_SIZE.with(|s| s.get());
                if (pw - nw).abs() > 4.0 || (ph - nh).abs() > 4.0 {
                    LAST_VP_SIZE.with(|s| s.set((nw, nh)));
                    window.on_next_frame(|w, _cx| w.refresh());
                }
            }
            let exact_tb = leaf_id.as_deref().and_then(trigger_bounds_for_leaf);
            let live_tb = exact_tb.or_else(|| {
                textarea_ent.as_ref().and_then(|ent| {
                    let ib = ent.read(app_cx).input_bounds();
                    trigger_bounds_from_textarea_ib(ib)
                })
            });
            if let Some(tb) = live_tb {
                TRIGGER_BOUNDS.with(|t| *t.borrow_mut() = Some(tb));
                let moved = match rendered_tb {
                    Some(prev) => {
                        (tb.origin.x - prev.origin.x).abs() > px(1.)
                            || (tb.origin.y - prev.origin.y).abs() > px(1.)
                    }
                    None => true,
                };
                if moved {
                    window.on_next_frame(|w, _cx| w.refresh());
                }
            }
        },
        |_b, _p, _w, _cx| {},
    )
    .absolute()
    .inset_0()
    .w_full()
    .h_full();

    // Keep position live across resize/move: anchor positioned from bounds
    // computed in render + refreshed from tracker on next frame.
    let overlay_root = div()
        .w(px(0.))
        .h(px(0.))
        .child(backdrop)
        .child(panel_anchored);

    gpui_kit::div()
        .w(px(0.))
        .h(px(0.))
        .child(tracker)
        .child(deferred(overlay_root).with_priority(50))
        .into_any_element()
}

fn initial_panel_top_left(width: f32, panel_h: f32, tb: Option<Bounds<Pixels>>) -> (f32, f32) {
    if let Some(tb) = tb {
        let x = f32::from(tb.origin.x);
        let bottom = f32::from(tb.origin.y) - ANCHOR_GAP;
        let top = bottom - panel_h;
        return (x, top);
    }
    let _ = width;
    (16.0, 120.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn json_parses_object_and_bare_array_and_strings() {
        let v = json!({
            "models": [
                {"id": "claude-sonnet-4.6", "name": "Claude Sonnet 4.6", "provider": "anthropic", "contextWindow": 200000, "reasoning": true},
                {"id": "kanglives/qoder-DeepSeek-Flash", "context_window": 128000},
                "openai/gpt-5",
                {"id": "claude-sonnet-4.6", "provider": "anthropic"}
            ]
        });
        let parsed = parse_models_from_json(&v);
        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].context_window, Some(200000));
        assert!(parsed[0].reasoning);
        assert_eq!(parsed[1].provider, "kanglives");
        assert_eq!(parsed[1].id, "qoder-DeepSeek-Flash");
        assert_eq!(parsed[1].context_window, Some(128000));

        let bare = parse_models_from_json(&json!(["a/b", "c"]));
        assert_eq!(bare.len(), 2);
        assert_eq!(bare[0].provider, "a");
        assert_eq!(bare[1].name, "c");
    }

    #[test]
    fn scoring_priority_matches_tui_tiers() {
        let m = ModelOption {
            id: "claude-sonnet-4.6".into(),
            name: "Claude Sonnet".into(),
            provider: "anthropic".into(),
            context_window: Some(200_000),
            reasoning: true,
            supported_thinking_levels: None,
        };
        let exact_short = score_model_match(&m, "claude-sonnet-4.6").unwrap();
        let exact_full = score_model_match(&m, "anthropic/claude-sonnet-4.6").unwrap();
        let prefix = score_model_match(&m, "claude").unwrap();
        let fuzzy = score_model_match(&m, "csn4").unwrap();
        assert_eq!(exact_short, 0);
        assert!(exact_short < exact_full);
        assert!(exact_full < prefix);
        assert!(prefix < fuzzy);
        assert!(score_model_match(&m, "zzzzzz").is_none());
        assert!(score_model_match(&m, "").is_some());
    }

    #[test]
    fn current_model_first_and_stable_order() {
        let models = vec![
            ModelOption { id: "b-model".into(), name: "b-model".into(), provider: "p2".into(), ..Default::default() },
            ModelOption { id: "a-model".into(), name: "a-model".into(), provider: "p1".into(), ..Default::default() },
        ];
        let ranked = rank_model_options(&models, "p2/b-model", "");
        assert_eq!(ranked, vec![0, 1]);
        let ranked_alpha = rank_model_options(&models, "", "");
        assert_eq!(ranked_alpha, vec![1, 0]);
        assert_eq!(format_context_window(1_000_000), "1M");
        assert_eq!(format_context_window(128_000), "128k");
    }
}

#[cfg(all(test, feature = "test-support"))]
#[path = "model_selector_tests.rs"]
mod model_selector_tests;
