//! Chat text selection, clipboard copy, Reply/quote in composer, block action buttons,

//! and right-click context menu for conversation blocks.



use std::cell::{Cell, RefCell};

use std::collections::HashMap;

use std::ops::Range;

use std::time::{Duration, Instant};



use gpui_kit::{

    anchored, deferred, div, point, px, Anchor, AnchoredPositionMode, AnyElement, App,

    Bounds, Context, CursorStyle, DispatchPhase, Element, FocusHandle, GlobalElementId, Hsla,

    HighlightStyle, Hitbox, HitboxBehavior, InspectorElementId, LayoutId, MouseButton,

    ElementId, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, SharedString,

    Stateful, Styled, StyledText, TextLayout, Window,

};

use gpui_kit::component::tooltip::Tooltip;

use gpui_kit::prelude::*;



use crate::icons::icon;

use crate::state::PrimeAgentApp;

use crate::theme::ThemePalette;



#[derive(Clone, Debug, PartialEq, Eq)]

pub struct TextSelection {

    pub leaf_id: String,

    pub block_key: String,

    pub start_byte: usize,

    pub end_byte: usize,

    pub selected_text: String,

}



#[derive(Clone)]

struct SegmentEntry {

    seg_id: String,

    group_key: String,

    block_key: String,

    leaf_id: String,

    ord: usize,

    text: String,

    layout: TextLayout,

    bounds: Bounds<Pixels>,

    agent_idx: usize,

    peer_agent_idx: Option<usize>,

    paint_seq: u64,

}



struct ActiveDrag {

    group_key: String,

    start_x: f32,

    start_y: f32,

    leaf_id: String,

    block_key: String,

    anchor_seg: String,

    anchor_ord: usize,

    anchor_byte: usize,

    focus_seg: String,

    focus_ord: usize,

    focus_byte: usize,

    moved: bool,

    agent_idx: usize,

    peer_agent_idx: Option<usize>,

}



#[derive(Clone)]

struct SelEndpoints {

    group_key: String,

    start_seg: String,

    start_ord: usize,

    start_byte: usize,

    end_seg: String,

    end_ord: usize,

    end_byte: usize,

}



#[derive(Clone)]

struct ChatMenuState {

    x: f32,

    y: f32,

    leaf_id: String,

    block_key: String,

    text: String,

    selected_text: String,

    #[allow(dead_code)]
    agent_idx: usize,

    peer_agent_idx: Option<usize>,

    /// Plain read-only text mode: Copy Selection / Copy All / Copy as Plain Text (no chat Reply row).
    plain_mode: bool,

}



thread_local! {

    static ACTIVE_SELECTION: RefCell<Option<TextSelection>> = const { RefCell::new(None) };

    static SEL_ENDPOINTS: RefCell<Option<SelEndpoints>> = const { RefCell::new(None) };

    static ACTIVE_DRAG: RefCell<Option<ActiveDrag>> = const { RefCell::new(None) };

    static SEGMENTS: RefCell<HashMap<String, SegmentEntry>> = RefCell::new(HashMap::new());

    static PAINT_SEQ: Cell<u64> = const { Cell::new(0) };

    static CHAT_MENU: RefCell<Option<ChatMenuState>> = const { RefCell::new(None) };

    static COPIED_AT: RefCell<HashMap<String, Instant>> = RefCell::new(HashMap::new());

    static HOOKS_INSTALLED: Cell<bool> = const { Cell::new(false) };

    static LAST_SET_CURSOR: Cell<Option<CursorStyle>> = const { Cell::new(None) };

}



fn next_paint_seq() -> u64 {

    PAINT_SEQ.with(|c| {

        let n = c.get() + 1;

        c.set(n);

        n

    })

}



/// Cursor style most recently requested by selectable chat text (used by E2E cursor assertions).

#[allow(dead_code)]
pub fn last_cursor_style() -> Option<CursorStyle> {

    LAST_SET_CURSOR.with(|c| c.get())

}



/// Returns whether the chat context menu is currently open (used by tests).

#[allow(dead_code)]
pub fn context_menu_is_open_for_tests() -> bool {

    CHAT_MENU.with(|m| m.borrow().is_some())

}





pub fn clear_selection_public() {

    clear_selection();

}



fn clear_selection() {

    ACTIVE_SELECTION.with(|s| *s.borrow_mut() = None);

    SEL_ENDPOINTS.with(|e| *e.borrow_mut() = None);

}



pub fn active_selection_text() -> Option<String> {

    ACTIVE_SELECTION.with(|s| {

        s.borrow()

            .as_ref()

            .map(|sel| sel.selected_text.clone())

            .filter(|t| !t.is_empty())

    })

}



fn snap_char_boundary(text: &str, idx: usize) -> usize {

    let mut i = idx.min(text.len());

    while i > 0 && !text.is_char_boundary(i) {

        i -= 1;

    }

    i

}



fn index_at(layout: &TextLayout, text: &str, pos: Point<Pixels>) -> usize {

    let raw = match layout.index_for_position(pos) {

        Ok(i) | Err(i) => i,

    };

    snap_char_boundary(text, raw.min(text.len()))

}



/// Install app-level hooks for chat text copy and context menu dismissal.

pub fn ensure_chat_interaction_hooks(cx: &mut App) {

    let already = HOOKS_INSTALLED.with(|f| f.replace(true));

    if already {

        return;

    }



    // Intercept secondary+C (including modal-scoped SelectableText selections) and Escape when not in a text input.
    cx.intercept_keystrokes(move |ev, window, cx| {
        let modal_open = crate::ui_orchestrator::any_modal_overlay_open(cx);
        let ks = &ev.keystroke;
        let key = ks.key.as_str();
        let in_text_input = window.context_stack().iter().any(|kc| {
            kc.contains("Input") || kc.contains("TextInput") || kc.contains("NumberInput")
        });
        if ks.modifiers.secondary(cx) && !ks.modifiers.shift && !ks.modifiers.alt && key == "c" {
            if !in_text_input {
                let text_opt = if modal_open {
                    ACTIVE_SELECTION.with(|s| {
                        s.borrow()
                            .as_ref()
                            .filter(|sel| sel.leaf_id.starts_with("modal:") && !sel.selected_text.is_empty())
                            .map(|sel| sel.selected_text.clone())
                    })
                } else {
                    active_selection_text()
                };
                if let Some(text) = text_opt {
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text));
                    cx.stop_propagation();
                    window.refresh();
                    return;
                }
            }
        }
        if modal_open {
            if key == "escape" {
                let had_modal_menu = CHAT_MENU.with(|m| {
                    let is_modal = m
                        .borrow()
                        .as_ref()
                        .map(|st| st.leaf_id.starts_with("modal:"))
                        .unwrap_or(false);
                    if is_modal {
                        *m.borrow_mut() = None;
                    }
                    is_modal
                });
                if had_modal_menu {
                    window.refresh();
                    cx.stop_propagation();
                }
            }
            return;
        }
        if key == "escape" {
            let had_menu = CHAT_MENU.with(|m| m.borrow_mut().take().is_some());
            let had_sel = if !in_text_input {
                ACTIVE_SELECTION.with(|s| s.borrow().is_some())
            } else {
                false
            };
            if had_sel {
                clear_selection();
            }
            if had_menu || had_sel {
                window.refresh();
                cx.stop_propagation();
            }
        }
    })
    .detach();
}



pub(crate) fn clear_active_selection() {
    clear_selection();
}

/// Clear active selection / drag / context menu only when it belongs to the specified `leaf_id`
/// (for example `"modal:session-manager"`), leaving unrelated chat selections untouched.
pub fn clear_selection_if_leaf(leaf_id: &str) {
    let matches_sel = ACTIVE_SELECTION.with(|s| {
        s.borrow().as_ref().map(|sel| sel.leaf_id == leaf_id).unwrap_or(false)
    });
    let matches_drag = ACTIVE_DRAG.with(|d| {
        d.borrow().as_ref().map(|drag| drag.leaf_id == leaf_id).unwrap_or(false)
    });
    if matches_sel {
        clear_selection();
    }
    if matches_drag {
        ACTIVE_DRAG.with(|d| *d.borrow_mut() = None);
    }
    CHAT_MENU.with(|m| {
        if m.borrow().as_ref().map(|st| st.leaf_id == leaf_id).unwrap_or(false) {
            *m.borrow_mut() = None;
        }
    });
}

pub fn selected_text_for_block(block_key: &str) -> Option<String> {

    ACTIVE_SELECTION.with(|s| {

        s.borrow()

            .as_ref()

            .filter(|sel| sel.block_key == block_key && !sel.selected_text.is_empty())

            .map(|sel| sel.selected_text.clone())

    })

}



#[allow(dead_code)]
pub fn selected_text_for_leaf(leaf_id: &str) -> Option<String> {

    ACTIVE_SELECTION.with(|s| {

        s.borrow()

            .as_ref()

            .filter(|sel| sel.leaf_id == leaf_id && !sel.selected_text.is_empty())

            .map(|sel| sel.selected_text.clone())

    })

}



#[allow(dead_code)]
pub fn selection_range_for_block(block_key: &str) -> Option<Range<usize>> {

    ACTIVE_SELECTION.with(|s| {

        s.borrow().as_ref().and_then(|sel| {

            if sel.block_key == block_key && sel.end_byte > sel.start_byte {

                Some(sel.start_byte..sel.end_byte)

            } else {

                None

            }

        })

    })

}



fn compute_segment_range(seg_id: &str) -> Option<Range<usize>> {

    let (seg_ord, seg_len, seg_group) = SEGMENTS.with(|reg| {

        let r = reg.try_borrow().ok()?;

        r.get(seg_id).map(|e| (e.ord, e.text.len(), e.group_key.clone()))

    })?;

    SEL_ENDPOINTS.with(|ep| {

        let ep = ep.try_borrow().ok()?;

        let ep = ep.as_ref()?;

        // Never bleed selection into segments belonging to another group (different blocks/messages)!

        if ep.group_key != seg_group {

            return None;

        }

        let endpoints_valid = SEGMENTS.with(|reg| {

            let Ok(r) = reg.try_borrow() else { return false; };

            r.get(&ep.start_seg).map(|e| e.group_key == ep.group_key).unwrap_or(false)

                && r.get(&ep.end_seg).map(|e| e.group_key == ep.group_key).unwrap_or(false)

        });

        if !endpoints_valid {

            return None;

        }

        let my_ord = seg_ord;

        if my_ord < ep.start_ord || my_ord > ep.end_ord {

            return None;

        }

        let s = if my_ord == ep.start_ord { ep.start_byte } else { 0 };

        let e = if my_ord == ep.end_ord { ep.end_byte } else { seg_len };

        if e > s { Some(s..e) } else { None }

    })

}



/// Merge layered highlight intervals into sorted, non-overlapping ranges.

pub fn merge_highlight_layers(layers: Vec<Vec<(Range<usize>, HighlightStyle)>>) -> Vec<(Range<usize>, HighlightStyle)> {

    let mut points = Vec::new();

    for layer in &layers {

        for (r, _) in layer {

            if r.end > r.start {

                points.push(r.start);

                points.push(r.end);

            }

        }

    }

    points.sort_unstable();

    points.dedup();

    let mut out: Vec<(Range<usize>, HighlightStyle)> = Vec::new();

    for pair in points.windows(2) {

        let (s, e) = (pair[0], pair[1]);

        if e <= s {

            continue;

        }

        let mut chosen: Option<HighlightStyle> = None;

        for layer in &layers {

            for (r, st) in layer {

                if r.start <= s && r.end >= e {

                    chosen = Some(*st);

                }

            }

        }

        if let Some(st) = chosen {

            if let Some(last) = out.last_mut() {

                if last.0.end == s && last.1 == st {

                    last.0.end = e;

                    continue;

                }

            }

            out.push((s..e, st));

        }

    }

    out

}



fn sel_hsla_to_style(bg: Hsla) -> HighlightStyle {

    HighlightStyle {

        background_color: Some(bg),

        ..Default::default()

    }

}



#[cfg(all(test, feature = "test-support"))]

pub(crate) fn search_highlight_styles_for_test(text: &str, block_key: &str) -> (usize, usize) {

    let (n, s) = crate::components::chat_search::search_highlights_for_text(

        text, block_key, block_key, gpui_kit::hsla(0.6, 0.8, 0.5, 0.22), gpui_kit::hsla(0.6, 0.8, 0.5, 0.62),

    );

    (n.len(), s.len())

}



fn clone_entry(e: &SegmentEntry) -> SegmentEntry {

    SegmentEntry {

        seg_id: e.seg_id.clone(),

        group_key: e.group_key.clone(),

        block_key: e.block_key.clone(),

        leaf_id: e.leaf_id.clone(),

        ord: e.ord,

        text: e.text.clone(),

        layout: e.layout.clone(),

        bounds: e.bounds,

        agent_idx: e.agent_idx,

        peer_agent_idx: e.peer_agent_idx,

        paint_seq: e.paint_seq,

    }

}



fn ordered_group_segments(group_key: &str, max_seq_age: u64) -> Vec<SegmentEntry> {

    let now_seq = PAINT_SEQ.with(|c| c.get());

    let mut list: Vec<SegmentEntry> = Vec::new();

    SEGMENTS.with(|reg| {

        for e in reg.borrow().values() {

            if e.group_key == group_key && now_seq.saturating_sub(e.paint_seq) <= max_seq_age {

                list.push(clone_entry(e));

            }

        }

    });

    list.sort_by_key(|e| e.ord);

    list

}



/// Reconstruct the full logical text of a selectable group (joining painted segments with `\n`).
pub fn group_logical_text(group_key: &str) -> Option<String> {
    let segs = ordered_group_segments(group_key, 1200);
    if segs.is_empty() {
        return None;
    }
    let parts: Vec<&str> = segs.iter().map(|e| e.text.as_str()).collect();
    Some(parts.join("\n"))
}

/// Strip ANSI CSI/OSC escape sequences and normalize line endings to `\n` for plain-text copy.
pub fn to_plain_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    while let Some(next_c) = chars.next() {
                        if ('@'..='~').contains(&next_c) {
                            break;
                        }
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(next_c) = chars.next() {
                        if next_c == '\u{7}' {
                            break;
                        }
                        if next_c == '\u{1b}' {
                            if chars.peek().copied() == Some('\\') {
                                chars.next();
                            }
                            break;
                        }
                    }
                }
                Some('(') | Some(')') => {
                    chars.next();
                    chars.next();
                }
                _ => {
                    chars.next();
                }
            }
            continue;
        }
        if c == '\r' {
            if chars.peek().copied() == Some('\n') {
                chars.next();
            }
            out.push('\n');
        } else {
            out.push(c);
        }
    }
    out
}

/// Open the plain read-only text right-click menu (Copy Selection / Copy All / Copy as Plain Text).
pub fn open_plain_text_menu(
    leaf_id: &str,
    block_key: &str,
    text: &str,
    x: f32,
    y: f32,
) {
    let sel = ACTIVE_SELECTION.with(|s| {
        s.borrow()
            .as_ref()
            .filter(|s| (s.block_key == block_key || s.leaf_id == leaf_id) && !s.selected_text.is_empty())
            .map(|s| s.selected_text.clone())
    }).unwrap_or_else(|| selected_text_for_group(block_key));
    let full = if text.is_empty() {
        group_logical_text(block_key).unwrap_or_default()
    } else {
        text.to_string()
    };
    CHAT_MENU.with(|m| {
        *m.borrow_mut() = Some(ChatMenuState {
            x,
            y,
            leaf_id: leaf_id.to_string(),
            block_key: block_key.to_string(),
            text: full,
            selected_text: sel,
            agent_idx: 0,
            peer_agent_idx: None,
            plain_mode: true,
        });
    });
}

fn selected_text_for_group(group_key: &str) -> String {
    // Selection from any segment in this group uses drag.block_key (the block key passed to SelectableText::new).
    selected_text_for_block(group_key).unwrap_or_default()
}

fn hit_test_group(group_key: &str, pos: Point<Pixels>, preferred_seg: Option<&str>) -> Option<(SegmentEntry, usize)> {

    let segs = ordered_group_segments(group_key, 400);

    if segs.is_empty() {

        return None;

    }

    for e in &segs {

        if e.bounds.contains(&pos) {

            let idx = index_at(&e.layout, &e.text, pos);

            return Some((clone_entry(e), idx));

        }

    }

    if let Some(pid) = preferred_seg {

        if let Some(pe) = segs.iter().find(|e| e.seg_id == pid) {

            let idx = index_at(&pe.layout, &pe.text, pos);

            return Some((clone_entry(pe), idx));

        }

    }

    let mut best: Option<(&SegmentEntry, f32)> = None;

    for e in &segs {

        let top = f32::from(e.bounds.top());

        let bot = f32::from(e.bounds.bottom());

        let py = f32::from(pos.y);

        let dy = if py < top { top - py } else if py > bot { py - bot } else { 0.0 };

        if best.map(|(_, d)| dy < d).unwrap_or(true) {

            best = Some((e, dy));

        }

    }

    best.map(|(e, _)| {

        let idx = index_at(&e.layout, &e.text, pos);

        (clone_entry(e), idx)

    })

}



fn word_bounds_at(text: &str, byte_idx: usize) -> (usize, usize) {
    if text.is_empty() {
        return (0, 0);
    }
    let idx = snap_char_boundary(text, byte_idx.min(text.len()));
    let chars: Vec<(usize, char)> = text.char_indices().collect();
    if chars.is_empty() {
        return (0, 0);
    }
    let pos = match chars.binary_search_by_key(&idx, |&(b, _)| b) {
        Ok(p) => p.min(chars.len() - 1),
        Err(p) => p.saturating_sub(1),
    };
    let is_word = |c: char| c.is_alphanumeric() || c == '_';
    let target = chars[pos].1;
    let classify = |c: char| -> u8 {
        if c.is_whitespace() { 0 } else if is_word(c) { 1 } else { 2 }
    };
    let kind = classify(target);
    let mut start_i = pos;
    while start_i > 0 && classify(chars[start_i - 1].1) == kind {
        start_i -= 1;
    }
    let mut end_i = pos + 1;
    while end_i < chars.len() && classify(chars[end_i].1) == kind {
        end_i += 1;
    }
    let start_b = chars[start_i].0;
    let end_b = if end_i < chars.len() { chars[end_i].0 } else { text.len() };
    (start_b, end_b)
}

fn apply_drag_selection(drag: &mut ActiveDrag, focus_seg: &SegmentEntry, focus_byte: usize) {

    drag.focus_seg = focus_seg.seg_id.clone();

    drag.focus_ord = focus_seg.ord;

    drag.focus_byte = focus_byte;



    let a_seg_ord = drag.anchor_ord;

    let a_ord = a_seg_ord;

    let f_ord = focus_seg.ord;

    let (s_ord, s_seg_id, s_byte, e_ord, e_seg_id, e_byte) = if (a_ord, drag.anchor_byte) <= (f_ord, focus_byte) {

        (a_ord, drag.anchor_seg.clone(), drag.anchor_byte, f_ord, focus_seg.seg_id.clone(), focus_byte)

    } else {

        (f_ord, focus_seg.seg_id.clone(), focus_byte, a_ord, drag.anchor_seg.clone(), drag.anchor_byte)

    };



    let segs = ordered_group_segments(&drag.group_key, 400);

    let mut parts: Vec<String> = Vec::new();

    for e in &segs {

        if e.ord < s_ord || e.ord > e_ord {

            continue;

        }

        let s = if e.ord == s_ord { s_byte.min(e.text.len()) } else { 0 };

        let en = if e.ord == e_ord { e_byte.min(e.text.len()) } else { e.text.len() };

        let s = snap_char_boundary(&e.text, s);

        let en = snap_char_boundary(&e.text, en);

        if en >= s && (e.ord != s_ord || en > s) || (s_ord < e_ord && e.ord > s_ord && e.ord < e_ord) {

            parts.push(e.text[s..en].to_string());

        }

    }

    let joined = parts.join("\n");

    let endpoints = SelEndpoints {

        group_key: drag.group_key.clone(),

        start_seg: s_seg_id,

        start_ord: s_ord,

        start_byte: s_byte,

        end_seg: e_seg_id,

        end_ord: e_ord,

        end_byte: e_byte,

    };

    SEL_ENDPOINTS.with(|ep| *ep.borrow_mut() = Some(endpoints));

    ACTIVE_SELECTION.with(|s| {

        *s.borrow_mut() = Some(TextSelection {

            leaf_id: drag.leaf_id.clone(),

            block_key: drag.block_key.clone(),

            start_byte: s_byte,

            end_byte: e_byte,

            selected_text: joined,

        });

    });

}



/// Custom selectable text element built on GPUI `StyledText`.

/// Segments sharing `group_key` participate in continuous cross-segment mouse selection.

pub struct SelectableText {

    display_text: SharedString,

    logical_text: String,

    block_key: String,

    group_key: String,

    seg_id: String,

    ord: usize,

    leaf_id: String,

    agent_idx: usize,

    peer_agent_idx: Option<usize>,

    selection_bg: Hsla,

    lower_highlights: Vec<(Range<usize>, HighlightStyle)>,

    font_overrides: Vec<(Range<usize>, SharedString)>,

    plain_menu: bool,

    right_menu_passthrough: bool,

    focus_on_select: Option<FocusHandle>,

}



impl SelectableText {

    pub fn new(

        text: &str,

        block_key: &str,

        leaf_id: &str,

        agent_idx: usize,

        peer_agent_idx: Option<usize>,

        selection_bg: Hsla,

        lower_highlights: Vec<(Range<usize>, HighlightStyle)>,

    ) -> Self {

        Self {

            display_text: SharedString::from(text.to_string()),

            logical_text: text.to_string(),

            block_key: block_key.to_string(),

            group_key: block_key.to_string(),

            seg_id: format!("seg:{}", block_key),

            ord: 0,

            leaf_id: leaf_id.to_string(),

            agent_idx,

            peer_agent_idx,

            selection_bg,

            lower_highlights,

            font_overrides: Vec::new(),

            plain_menu: false,

            right_menu_passthrough: false,

            focus_on_select: None,

        }

    }



    pub fn with_group_key(mut self, group_key: impl Into<String>) -> Self {

        self.group_key = group_key.into();

        self

    }



    pub fn with_segment_id(mut self, seg_id: impl Into<String>, ord: usize) -> Self {

        self.seg_id = seg_id.into();

        self.ord = ord;

        self

    }



    /// Display text may be `" "` for blank lines while logical text is `""` (keeps newline joining clean).

    /// Mark this selectable segment as plain read-only output text (Copy Selection / Copy All / Copy as Plain Text).
    pub fn with_plain_menu(mut self, plain: bool) -> Self {
        self.plain_menu = plain;
        self
    }

    /// Let right-click bubble to the parent container's menu handler (e.g. RichValue node menu).
    pub fn with_right_menu_passthrough(mut self) -> Self {
        self.right_menu_passthrough = true;
        self
    }

    /// Focus a non-input container handle (e.g. a modal backdrop) instead of blurring the whole
    /// window when selecting text, so modal Escape and Cmd/Ctrl+C shortcuts keep working.
    pub fn with_focus_on_select(mut self, focus_handle: FocusHandle) -> Self {
        self.focus_on_select = Some(focus_handle);
        self
    }

    pub fn with_logical_text(mut self, logical: &str) -> Self {

        self.logical_text = logical.to_string();

        self

    }



    pub fn with_font_family_overrides(mut self, overrides: Vec<(Range<usize>, SharedString)>) -> Self {

        self.font_overrides = overrides;

        self

    }



    fn compute_highlights(&self) -> Vec<(Range<usize>, HighlightStyle)> {
        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.compute_highlights_inner()))
            .unwrap_or_default()
    }

    fn compute_highlights_inner(&self) -> Vec<(Range<usize>, HighlightStyle)> {

        let text = &self.logical_text;

        let sel_range = compute_segment_range(&self.seg_id);

        let sel_layer: Vec<(Range<usize>, HighlightStyle)> = match sel_range {

            Some(r) => {

                let s = snap_char_boundary(text, r.start);

                let e = snap_char_boundary(text, r.end);

                if e > s {

                    vec![(s..e, sel_hsla_to_style(self.selection_bg))]

                } else {

                    Vec::new()

                }

            }

            None => Vec::new(),

        };

        let cleaned_lower: Vec<(Range<usize>, HighlightStyle)> = self.lower_highlights

            .iter()

            .filter_map(|(r, st)| {

                let s = snap_char_boundary(text, r.start);

                let e = snap_char_boundary(text, r.end);

                if e > s { Some((s..e, *st)) } else { None }

            })

            .collect();

        let accent_bg = self.selection_bg;

        let (normal_search, selected_search) = crate::components::chat_search::search_highlights_for_text(

            text,

            &self.block_key,

            &self.group_key,

            accent_bg.alpha(0.22),

            accent_bg.alpha(0.62),

        );

        merge_highlight_layers(vec![cleaned_lower, normal_search, selected_search, sel_layer])

    }



    fn build_styled(&self) -> StyledText {

        let mut st = StyledText::new(self.display_text.clone()).with_highlights(self.compute_highlights());

        if !self.font_overrides.is_empty() {

            st = st.with_font_family_overrides(self.font_overrides.clone());

        }

        st

    }

}



pub struct SelectablePrepaint {

    hitbox: Hitbox,

    layout: TextLayout,

    visible_bounds: Bounds<Pixels>,

}



impl Element for SelectableText {

    type RequestLayoutState = StyledText;

    type PrepaintState = SelectablePrepaint;



    fn id(&self) -> Option<ElementId> {

        None

    }



    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {

        None

    }



    fn request_layout(

        &mut self,

        _id: Option<&GlobalElementId>,

        inspector_id: Option<&InspectorElementId>,

        window: &mut Window,

        cx: &mut App,

    ) -> (LayoutId, Self::RequestLayoutState) {

        let styled_opt = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| self.build_styled())).ok();
        if let Some(mut styled) = styled_opt {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| styled.request_layout(None, inspector_id, window, cx)));
            if let Ok((layout_id, ())) = res {
                return (layout_id, styled);
            }
        }
        let mut fallback = StyledText::new(SharedString::from(" "));
        let (layout_id, ()) = fallback.request_layout(None, inspector_id, window, cx);
        (layout_id, fallback)

    }



    fn prepaint(

        &mut self,

        _id: Option<&GlobalElementId>,

        inspector_id: Option<&InspectorElementId>,

        bounds: Bounds<Pixels>,

        state: &mut Self::RequestLayoutState,

        window: &mut Window,

        cx: &mut App,

    ) -> SelectablePrepaint {

        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            state.prepaint(None, inspector_id, bounds, &mut (), window, cx);
            let content_mask = window.content_mask();
            let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
            let layout = state.layout().clone();
            let vb = bounds.intersect(&content_mask.bounds);
            SelectablePrepaint { hitbox, layout, visible_bounds: vb }
        }));
        match r {
            Ok(p) => p,
            Err(_) => {
                // Minimal safe fallback: skip text prepaint, still return valid hitbox + layout.
                let content_mask = window.content_mask();
                let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
                let layout = state.layout().clone();
                let vb = bounds.intersect(&content_mask.bounds);
                SelectablePrepaint { hitbox, layout, visible_bounds: vb }
            }
        }

    }



    fn paint(

        &mut self,

        _id: Option<&GlobalElementId>,

        _inspector_id: Option<&InspectorElementId>,

        bounds: Bounds<Pixels>,

        state: &mut Self::RequestLayoutState,

        prepaint: &mut SelectablePrepaint,

        window: &mut Window,

        cx: &mut App,

    ) {

        if std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            state.paint(None, None, bounds, &mut (), &mut (), window, cx);
        })).is_err() {
            return;
        }



        let seg_id = self.seg_id.clone();

        let vb = prepaint.visible_bounds;

        SEGMENTS.with(|reg| {

            let seq = next_paint_seq();

            if let Ok(mut map) = reg.try_borrow_mut() {
            if map.len() > 2048 {
                map.retain(|_, e| seq.saturating_sub(e.paint_seq) <= 2048);
            }
            map.insert(seg_id.clone(), SegmentEntry {

                seg_id: seg_id.clone(),

                group_key: self.group_key.clone(),

                block_key: self.block_key.clone(),

                leaf_id: self.leaf_id.clone(),

                ord: self.ord,

                text: self.logical_text.clone(),

                layout: prepaint.layout.clone(),

                bounds: vb,

                agent_idx: self.agent_idx,

                peer_agent_idx: self.peer_agent_idx,

                paint_seq: seq,

            });
            }

        });



        // Text cursor on hover and while dragging.

        window.set_cursor_style(CursorStyle::IBeam, &prepaint.hitbox);

        let drag_here = ACTIVE_DRAG.with(|d| d.try_borrow().ok().and_then(|a| a.as_ref().map(|x| x.group_key == self.group_key)).unwrap_or(false));

        if drag_here {

            window.set_window_cursor_style(CursorStyle::IBeam);

        }

        if vb.contains(&window.mouse_position()) || drag_here {

            LAST_SET_CURSOR.with(|c| c.set(Some(CursorStyle::IBeam)));

        }



        // Left button press starts selection; right button opens context menu.

        {

            let text = self.logical_text.clone();

            let group_key = self.group_key.clone();

            let block_key = self.block_key.clone();

            let leaf_id = self.leaf_id.clone();

            let full_text = self.logical_text.to_string();

            let plain_menu_flag = self.plain_menu;

            let right_menu_passthrough = self.right_menu_passthrough;

            let focus_on_select = self.focus_on_select.clone();

            let agent_idx = self.agent_idx;

            let peer_agent_idx = self.peer_agent_idx;

            let layout = prepaint.layout.clone();

            let hitbox = prepaint.hitbox.clone();

            let seg_id_down = self.seg_id.clone();

            let seg_ord_down = self.ord;

            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
window.on_mouse_event(move |event: &MouseDownEvent, phase, window, cx: &mut App| {

                if phase != DispatchPhase::Bubble || !hitbox.is_hovered(window) {

                    return;

                }

                match event.button {

                    MouseButton::Left => {
                        if !vb.is_empty() && !vb.contains(&event.position) {
                            return;
                        }
                        // Unfocus any text input (e.g. composer) so subsequent Cmd/Ctrl+C targets selection.
                        // When inside a modal, move focus to the modal container so Escape / Cmd/Ctrl+C keep working.
                        if let Some(ref fh) = focus_on_select {
                            fh.focus(window, cx);
                        } else {
                            window.blur(cx);
                        }
                        let idx = index_at(&layout, &text, event.position);
                        CHAT_MENU.with(|m| *m.borrow_mut() = None);
                        if event.click_count >= 2 && !text.is_empty() {
                            let (sel_start, sel_end) = if event.click_count == 2 {
                                word_bounds_at(&text, idx)
                            } else {
                                (0, text.len())
                            };
                            ACTIVE_DRAG.with(|d| *d.borrow_mut() = None);
                            if sel_end > sel_start {
                                let selected_slice = text[sel_start..sel_end].to_string();
                                SEL_ENDPOINTS.with(|ep| {
                                    *ep.borrow_mut() = Some(SelEndpoints {
                                        group_key: group_key.clone(),
                                        start_seg: seg_id_down.clone(),
                                        start_ord: seg_ord_down,
                                        start_byte: sel_start,
                                        end_seg: seg_id_down.clone(),
                                        end_ord: seg_ord_down,
                                        end_byte: sel_end,
                                    });
                                });
                                ACTIVE_SELECTION.with(|s| {
                                    *s.borrow_mut() = Some(TextSelection {
                                        leaf_id: leaf_id.clone(),
                                        block_key: block_key.clone(),
                                        start_byte: sel_start,
                                        end_byte: sel_end,
                                        selected_text: selected_slice,
                                    });
                                });
                            } else {
                                clear_selection();
                            }
                            window.refresh();
                            cx.stop_propagation();
                            return;
                        }
                        clear_selection();
                        ACTIVE_DRAG.with(|d| {
                            *d.borrow_mut() = Some(ActiveDrag {
                                group_key: group_key.clone(),
                                start_x: f32::from(event.position.x),
                                start_y: f32::from(event.position.y),
                                leaf_id: leaf_id.clone(),
                                block_key: block_key.clone(),
                                anchor_seg: seg_id_down.clone(),
                                anchor_ord: seg_ord_down,
                                anchor_byte: idx,
                                focus_seg: seg_id_down.clone(),
                                focus_ord: seg_ord_down,
                                focus_byte: idx,
                                moved: false,
                                agent_idx,
                                peer_agent_idx,
                            });
                        });
                        window.capture_pointer(hitbox.id);
                        window.refresh();
                        cx.stop_propagation();
                    }
                    MouseButton::Right => {

                        if right_menu_passthrough {
                            return;
                        }

                        let sel = ACTIVE_SELECTION

                            .with(|s| s.borrow().as_ref().filter(|s| s.block_key == block_key || s.leaf_id == leaf_id).filter(|s| !s.selected_text.is_empty()).map(|s| s.selected_text.clone()))

                            .unwrap_or_default();

                        let menu_text = if plain_menu_flag { group_logical_text(&group_key).unwrap_or_else(|| full_text.clone()) } else { full_text.clone() };

                        CHAT_MENU.with(|m| {

                            *m.borrow_mut() = Some(ChatMenuState {

                                x: f32::from(event.position.x),

                                y: f32::from(event.position.y),

                                leaf_id: leaf_id.clone(),

                                block_key: block_key.clone(),

                                text: menu_text,

                                selected_text: sel,

                                agent_idx,

                                peer_agent_idx,

                                plain_mode: plain_menu_flag,

                            });

                        });

                        window.refresh();

                        cx.stop_propagation();

                    }

                    _ => {}

                }

            });
            }));

        }



        // Drag move tracked anywhere in the window once started in this group.

        {

            let group_key = self.group_key.clone();

            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
window.on_mouse_event(move |event: &MouseMoveEvent, phase, window, cx: &mut App| {

                if phase != DispatchPhase::Bubble || event.pressed_button != Some(MouseButton::Left) {

                    return;

                }

                let mut updated = false;
                // Take a snapshot of the active drag so no ACTIVE_DRAG RefCell borrow is held while
                // hit-testing SEGMENTS or updating SEL_ENDPOINTS / ACTIVE_SELECTION.
                let snapshot = ACTIVE_DRAG.with(|d| {
                    d.try_borrow().ok().and_then(|b| b.as_ref().filter(|a| a.group_key == group_key).map(|a| ActiveDrag {
                        group_key: a.group_key.clone(),
                        start_x: a.start_x,
                        start_y: a.start_y,
                        leaf_id: a.leaf_id.clone(),
                        block_key: a.block_key.clone(),
                        anchor_seg: a.anchor_seg.clone(),
                        anchor_ord: a.anchor_ord,
                        anchor_byte: a.anchor_byte,
                        focus_seg: a.focus_seg.clone(),
                        focus_ord: a.focus_ord,
                        focus_byte: a.focus_byte,
                        moved: a.moved,
                        agent_idx: a.agent_idx,
                        peer_agent_idx: a.peer_agent_idx,
                    }))
                });

                if let Some(mut a) = snapshot {
                    let pos = event.position;
                    let dx = f32::from(pos.x) - a.start_x;
                    let dy = f32::from(pos.y) - a.start_y;
                    if !a.moved && (dx * dx + dy * dy) < 16.0 {
                        return;
                    }
                    if let Some((focus_seg, idx)) = hit_test_group(&group_key, pos, Some(&a.focus_seg)) {
                        a.moved = true;
                        apply_drag_selection(&mut a, &focus_seg, idx);
                        ACTIVE_DRAG.with(|d| {
                            if let Ok(mut b) = d.try_borrow_mut() {
                                *b = Some(a);
                            }
                        });
                        updated = true;
                    }
                }

                if updated {

                    LAST_SET_CURSOR.with(|c| c.set(Some(CursorStyle::IBeam)));

                    window.refresh();

                    cx.stop_propagation();

                }

            });
            }));

        }



        // Mouse release anywhere finishes the drag without overwriting the system clipboard.
        // Users copy explicitly via Cmd/Ctrl+C or the context menu Copy action.
        {
            let group_key = self.group_key.clone();
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                window.on_mouse_event(move |event: &MouseUpEvent, phase, window, cx: &mut App| {
                    if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                        return;
                    }
                    let ended = ACTIVE_DRAG.with(|d| {
                        let mut b = d.borrow_mut();
                        if b.as_ref().map(|a| a.group_key == group_key).unwrap_or(false) {
                            b.take()
                        } else {
                            None
                        }
                    });
                    if let Some(drag) = ended {
                        window.release_pointer();
                        if !drag.moved || (drag.anchor_ord == drag.focus_ord && drag.anchor_byte == drag.focus_byte) {
                            clear_selection();
                        }
                        window.refresh();
                        cx.stop_propagation();
                    }

            });
            }));

        }

    }

}





pub fn format_quote_block(source: &str, is_selection: bool) -> String {

    let clean = source.trim();

    let taken: String = if is_selection {

        clean.chars().take(600).collect()

    } else {

        clean.chars().take(120).collect()

    };

    let truncated = (!is_selection && clean.chars().count() > 120) || (is_selection && clean.chars().count() > 600);

    let mut body = taken.replace("\r\n", "\n");

    if truncated {

        body.push_str("...");

    }

    let mut out = String::new();

    for line in body.lines() {

        out.push_str("> ");

        out.push_str(line);

        out.push('\n');

    }

    if body.is_empty() {

        out.push_str("> \n");

    }

    out.push('\n');

    out

}



/// Compute cursor Position (line, utf16 character) at the end of `text`.

pub fn end_cursor_position(text: &str) -> gpui_kit::base::input::Position {

    let line = text.matches('\n').count() as u32;

    let after_last_nl = text.rsplit('\n').next().unwrap_or("");

    let character = after_last_nl.encode_utf16().count() as u32;

    gpui_kit::base::input::Position { line, character }

}



/// Extract the conversation `leaf_id` from a block key such as:
/// - `"{session_key}:{leaf_id}:{b_idx}"` -> `"{leaf_id}"`
/// - `"msg-{session_key}:{leaf_id}:{b_idx}"` -> `"{leaf_id}"`
/// - `"thinking-md-{session_key}:{leaf_id}:{b_idx}"` -> `"{leaf_id}"`
/// - `"{leaf_id}:{b_idx}"` -> `"{leaf_id}"`
pub(crate) fn extract_leaf_id_from_block_key(block_key: &str) -> &str {
    let trimmed = block_key
        .strip_prefix("msg-")
        .or_else(|| block_key.strip_prefix("thinking-md-"))
        .unwrap_or(block_key);
    let stem = trimmed.split("-seg-").next().unwrap_or(trimmed);
    if let Some((prefix, tail)) = stem.rsplit_once(':') {
        if !tail.is_empty() && tail.bytes().all(|b| b.is_ascii_digit()) {
            if let Some((_, leaf)) = prefix.rsplit_once(':') {
                if !leaf.is_empty() {
                    return leaf;
                }
            }
            if !prefix.is_empty() {
                return prefix;
            }
        }
    }
    stem
}

fn find_conversation_leaf_for_agent(app: &PrimeAgentApp, target_idx: usize) -> Option<String> {
    fn collect(n: &crate::state::TileNode, out: &mut Vec<(String, usize)>) {
        match n {
            crate::state::TileNode::Leaf { id, pane_type: crate::state::PaneType::Conversation, agent_idx } => {
                out.push((id.clone(), *agent_idx));
            }
            crate::state::TileNode::Split { first, second, .. } => {
                collect(first, out);
                collect(second, out);
            }
            _ => {}
        }
    }
    let tree = app.bundle.trees.get(app.preset_idx)?;
    let mut leaves = Vec::new();
    collect(tree, &mut leaves);
    leaves
        .into_iter()
        .find(|(id, def_idx)| app.bound_agent(id, *def_idx) == target_idx)
        .map(|(id, _)| id)
}

fn is_live_conversation_leaf(app: &PrimeAgentApp, leaf_id: &str) -> bool {
    if leaf_id.is_empty() {
        return false;
    }
    fn has_leaf(n: &crate::state::TileNode, target: &str) -> bool {
        match n {
            crate::state::TileNode::Leaf { id, pane_type: crate::state::PaneType::Conversation, .. } => id == target,
            crate::state::TileNode::Split { first, second, .. } => has_leaf(first, target) || has_leaf(second, target),
            _ => false,
        }
    }
    app.bundle
        .trees
        .get(app.preset_idx)
        .map(|t| has_leaf(t, leaf_id))
        .unwrap_or(false)
}

#[allow(dead_code)]
pub fn apply_selection_reply(
    app: &mut PrimeAgentApp,
    window: &mut Window,
    selected: Option<String>,
    fallback_text: &str,
    peer_agent_idx: Option<usize>,
    cx: &mut Context<PrimeAgentApp>,
) {
    apply_selection_reply_for_leaf(app, window, None, selected, fallback_text, peer_agent_idx, cx);
}

pub fn apply_selection_reply_for_leaf(
    app: &mut PrimeAgentApp,
    window: &mut Window,
    origin_leaf_id: Option<&str>,
    selected: Option<String>,
    fallback_text: &str,
    peer_agent_idx: Option<usize>,
    cx: &mut Context<PrimeAgentApp>,
) {
    let (source, is_sel) = match selected {
        Some(s) if !s.trim().is_empty() => (s, true),
        _ => (fallback_text.to_string(), false),
    };
    let quote = format_quote_block(&source, is_sel);
    if let Some(idx) = peer_agent_idx {
        if idx < app.sessions.len() {
            app.reply_to_agent(idx, cx);
        }
    }

    // When replying to a peer/subagent card (`peer_agent_idx = Some(idx)`), route to a pane bound
    // to that peer agent first; otherwise route into the originating split pane's composer.
    let target_leaf = peer_agent_idx
        .and_then(|idx| find_conversation_leaf_for_agent(app, idx))
        .or_else(|| {
            origin_leaf_id
                .map(extract_leaf_id_from_block_key)
                .filter(|lid| is_live_conversation_leaf(app, lid))
                .map(str::to_string)
        })
        .unwrap_or_else(|| app.active_conversation_leaf_id());

    let target_input = app.ensure_composer_input_for_leaf(&target_leaf, window, cx);
    let cur = target_input.read(cx).value().to_string();
    let new_text = if cur.trim().is_empty() {
        quote.clone()
    } else {
        format!("{}{}", quote, cur.trim_start_matches('\n'))
    };
    let pos = end_cursor_position(&new_text);
    target_input.update(cx, |st, sc| {
        st.set_value(new_text.clone(), window, sc);
        st.set_cursor_position(pos, window, sc);
        st.focus(window, sc);
    });
    if !target_leaf.is_empty() {
        crate::layout::set_focused_leaf_state(&target_leaf, app.focus_agent_idx);
        app.composer_drafts.insert(target_leaf, new_text);
    }
    cx.notify();
}







fn thin_action_btn(

    id: String,

    icon_name: &'static str,

    icon_color: Hsla,

    hover_bg: Hsla,

    tooltip: &'static str,

    cx: &mut Context<PrimeAgentApp>,

    on_click: impl Fn(&mut PrimeAgentApp, &mut Window, &mut Context<PrimeAgentApp>) + 'static,

) -> Stateful<gpui_kit::Div> {

    let btn_id_clone = id.clone();

    div()

        .debug_selector(move || format!("btn-{}", btn_id_clone))

        .id(SharedString::from(id))

        .w(px(22.))

        .h(px(20.))

        .flex_shrink_0()

        .flex()

        .items_center()

        .justify_center()

        .rounded(px(4.))

        .cursor_pointer()

        .hover(move |s| s.bg(hover_bg))

        .tooltip(move |w, cx| Tooltip::new(tooltip).build(w, cx))

        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _ev, window, cx| {

            on_click(this, window, cx);

            cx.stop_propagation();

        }))

        .on_mouse_down(MouseButton::Right, |_, _, cx| {

            cx.stop_propagation();

        })

        .child(icon(icon_name, 11.5, icon_color))

}



#[allow(dead_code)]
pub fn copy_block_button(
    block_key: &str,
    text_to_copy: &str,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> Stateful<gpui_kit::Div> {
    copy_block_button_scoped(block_key, block_key, text_to_copy, p, cx)
}

pub fn copy_block_button_scoped(
    btn_key_id: &str,
    state_key: &str,
    text_to_copy: &str,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> Stateful<gpui_kit::Div> {
    let recently_copied = COPIED_AT.with(|m| {
        m.borrow()
            .get(state_key)
            .map(|t| t.elapsed() < Duration::from_millis(1500))
            .unwrap_or(false)
    });
    let icon_name = if recently_copied { "check" } else { "copy" };
    let icon_color = if recently_copied {
        p.c(&p.success)
    } else {
        p.c(&p.text_muted).opacity(0.8)
    };
    let hover_bg = p.c(&p.bg_hover);
    let tip = if recently_copied { "Copied" } else { "Copy text" };
    let copy_id = format!("copy-{}", btn_key_id);
    let dbg_id = copy_id.clone();
    let btn_key = state_key.to_string();
    let text_owned = text_to_copy.to_string();
    let mut btn = div()
        .debug_selector(move || format!("btn-{}", dbg_id))
        .id(SharedString::from(copy_id))
        .h(px(20.))
        .flex_shrink_0()
        .flex()
        .flex_row()
        .items_center()
        .justify_center()
        .gap(px(3.))
        .rounded(px(4.))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .tooltip(move |w, cx| Tooltip::new(tip).build(w, cx))
        .on_mouse_down(MouseButton::Left, cx.listener(move |_this, _ev, _window, cx| {
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(text_owned.clone()));
            COPIED_AT.with(|m| m.borrow_mut().insert(btn_key.clone(), Instant::now()));
            let task_key = btn_key.clone();
            cx.spawn(async move |_weak, async_cx| {
                async_cx.background_executor().timer(Duration::from_millis(1550)).await;
                async_cx.update(|app_cx: &mut App| {
                    COPIED_AT.with(|m| m.borrow_mut().remove(&task_key));
                    app_cx.refresh_windows();
                });
            })
            .detach();
            cx.notify();
            cx.stop_propagation();
        }))
        .on_mouse_down(MouseButton::Right, |_, _, cx| {
            cx.stop_propagation();
        })
        .child(icon(icon_name, 11.5, icon_color));
    if recently_copied {
        btn = btn
            .px(px(6.))
            .bg(p.c(&p.success).alpha(0.12))
            .child(
                div()
                    .text_size(px(10.))
                    .font_weight(gpui_kit::FontWeight::MEDIUM)
                    .text_color(icon_color)
                    .child("Copied"),
            );
    } else {
        btn = btn.w(px(22.));
    }
    btn
}

#[allow(dead_code)]
pub fn reply_block_button(
    block_key: &str,
    text_to_quote: &str,
    peer_agent_idx: Option<usize>,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> Stateful<gpui_kit::Div> {
    reply_block_button_scoped(block_key, block_key, text_to_quote, peer_agent_idx, p, cx)
}

pub fn reply_block_button_scoped(
    btn_key_id: &str,
    selection_key: &str,
    text_to_quote: &str,
    peer_agent_idx: Option<usize>,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> Stateful<gpui_kit::Div> {
    let tip = "Reply / quote in composer";
    let text_owned = text_to_quote.to_string();
    let sel_key_owned = selection_key.to_string();
    let btn_key_owned = btn_key_id.to_string();
    thin_action_btn(
        format!("reply-{}", btn_key_id),
        "corner-down-left",
        p.c(&p.text_muted).opacity(0.8),
        p.c(&p.bg_hover),
        tip,
        cx,
        move |this, w, cx| {
            let selection = selected_text_for_block(&sel_key_owned)
                .or_else(|| selected_text_for_block(&btn_key_owned));
            let origin_leaf = extract_leaf_id_from_block_key(&sel_key_owned).to_string();
            apply_selection_reply_for_leaf(
                this,
                w,
                Some(origin_leaf.as_str()),
                selection,
                &text_owned,
                peer_agent_idx,
                cx,
            );
        },
    )
}



fn menu_action_row(

    id: String,

    icon_name: &'static str,

    label: &str,

    p: &ThemePalette,

    cx: &mut Context<PrimeAgentApp>,

    action: impl Fn(&mut PrimeAgentApp, &mut Window, &mut Context<PrimeAgentApp>) + 'static,

) -> Stateful<gpui_kit::Div> {

    let label_owned = label.to_string();

    let id_clone = id.clone();

    div()

        .debug_selector(move || format!("debug-sel-{}", id_clone))

        .id(SharedString::from(id))

        .w_full()

        .h(px(28.))

        .px(px(10.))

        .rounded(px(4.))

        .flex()

        .items_center()

        .gap(px(8.))

        .cursor_pointer()

        .hover(move |s| s.bg(p.c(&p.bg_hover)))

        .on_mouse_down(MouseButton::Left, cx.listener(move |this, _ev, window, cx| {

            CHAT_MENU.with(|m| *m.borrow_mut() = None);

            action(this, window, cx);

            cx.stop_propagation();

            cx.notify();

        }))

        .child(icon(icon_name, 12., p.c(&p.text_secondary)))

        .child(div().text_size(px(11.5)).text_color(p.c(&p.text_primary)).child(label_owned))

}





/// Open the chat right-click context menu programmatically (used by Markdown / card wrappers).

pub fn open_context_menu_for_block(

    leaf_id: &str,

    block_key: &str,

    text: &str,

    x: f32,

    y: f32,

    agent_idx: usize,

    peer_agent_idx: Option<usize>,

) {

    let sel = selected_text_for_block(block_key).unwrap_or_default();

    CHAT_MENU.with(|m| {

        *m.borrow_mut() = Some(ChatMenuState {

            x,

            y,

            leaf_id: leaf_id.to_string(),

            block_key: block_key.to_string(),

            text: text.to_string(),

            selected_text: sel,

            agent_idx,

            peer_agent_idx,

            plain_mode: false,

        });

    });

}



/// Render the right-click Copy / Reply context menu (window-anchored deferred overlay).

pub fn render_chat_context_menu(

    app: &PrimeAgentApp,

    leaf_id: &str,

    p: &ThemePalette,

    cx: &mut Context<PrimeAgentApp>,

) -> Option<AnyElement> {

    let menu = CHAT_MENU.with(|m| m.borrow().clone())?;

    if !leaf_id.is_empty() && menu.leaf_id != leaf_id {

        return None;

    }

    let win_w = if app.last_vp_w > 1.0 { app.last_vp_w } else { 1920.0 };

    let win_h = if app.last_vp_h > 1.0 { app.last_vp_h } else { 1080.0 };

    let width = if menu.plain_mode { 232.0 } else { 216.0 };

    let row_count = if menu.plain_mode {
        if !menu.selected_text.is_empty() { 3 } else { 2 }
    } else if !menu.selected_text.is_empty() {
        3
    } else {
        2
    };

    let height = (row_count as f32 * 28.0) + 12.0;

    let x = menu.x.min(win_w - width - 8.0).max(4.0);

    let y = menu.y.min(win_h - height - 8.0).max(4.0);



    let has_sel = !menu.selected_text.is_empty();

    let menu_sel_id = menu.block_key.clone();

    let mut panel = div()
        .debug_selector(move || format!("chat-context-menu-{}", menu_sel_id))
        .w(px(width))
        .p(px(4.))
        .rounded(px(8.))
        .bg(p.c(&p.bg_elevated))
        .border_1()
        .border_color(p.c(&p.border_strong))
        .shadow_lg()
        .flex()
        .flex_col()
        .gap(px(2.));



    if menu.plain_mode {
        if has_sel {
            let sel_text = menu.selected_text.clone();
            panel = panel.child(menu_action_row(
                format!("cm-copy-sel-{}", menu.block_key),
                "copy",
                "Copy selection",
                p,
                cx,
                move |_this, _w, cx| {
                    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(sel_text.clone()));
                },
            ));
        }
        let all_text = menu.text.clone();
        let all_text_plain = menu.text.clone();
        panel = panel.child(menu_action_row(
            format!("cm-copy-all-{}", menu.block_key),
            "copy",
            "Copy all",
            p,
            cx,
            move |_this, _w, cx| {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(all_text.clone()));
            },
        ));
        panel = panel.child(menu_action_row(
            format!("cm-copy-plain-{}", menu.block_key),
            "code",
            "Copy as plain text",
            p,
            cx,
            move |_this, _w, cx| {
                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(to_plain_text(&all_text_plain)));
            },
        ));
    } else if has_sel {

        let sel_text = menu.selected_text.clone();

        let sel_text_quote = sel_text.clone();

        panel = panel.child(menu_action_row(

            format!("cm-copy-sel-{}", menu.block_key),

            "copy",

            "Copy selection",

            p,

            cx,

            move |_this, _w, cx| {

                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(sel_text.clone()));

            },

        ));

        let full_text = menu.text.clone();

        panel = panel.child(menu_action_row(

            format!("cm-copy-full-{}", menu.block_key),

            "copy",

            "Copy full text",

            p,

            cx,

            move |_this, _w, cx| {

                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(full_text.clone()));

            },

        ));

        let sel_reply = Some(sel_text_quote);
        let fallback = menu.text.clone();
        let peer = menu.peer_agent_idx;
        let reply_leaf = if !menu.leaf_id.is_empty() {
            extract_leaf_id_from_block_key(&menu.leaf_id).to_string()
        } else {
            extract_leaf_id_from_block_key(&menu.block_key).to_string()
        };
        panel = panel.child(menu_action_row(
            format!("cm-reply-sel-{}", menu.block_key),
            "corner-down-left",
            "Reply / quote selection",
            p,
            cx,
            move |this, w, cx| {
                apply_selection_reply_for_leaf(
                    this,
                    w,
                    Some(reply_leaf.as_str()),
                    sel_reply.clone(),
                    &fallback,
                    peer,
                    cx,
                );
            },
        ));

    } else {

        let full_text = menu.text.clone();

        panel = panel.child(menu_action_row(

            format!("cm-copy-{}", menu.block_key),

            "copy",

            "Copy text",

            p,

            cx,

            move |_this, _w, cx| {

                cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(full_text.clone()));

            },

        ));

        let fallback = menu.text.clone();
        let peer = menu.peer_agent_idx;
        let reply_leaf = if !menu.leaf_id.is_empty() {
            extract_leaf_id_from_block_key(&menu.leaf_id).to_string()
        } else {
            extract_leaf_id_from_block_key(&menu.block_key).to_string()
        };
        panel = panel.child(menu_action_row(
            format!("cm-reply-{}", menu.block_key),
            "corner-down-left",
            "Reply / quote in composer",
            p,
            cx,
            move |this, w, cx| {
                apply_selection_reply_for_leaf(
                    this,
                    w,
                    Some(reply_leaf.as_str()),
                    None,
                    &fallback,
                    peer,
                    cx,
                );
            },
        ));

    }



    let backdrop = anchored()

        .position_mode(AnchoredPositionMode::Window)

        .anchor(Anchor::TopLeft)

        .position(point(px(0.), px(0.)))

        .child(

            div()

                .id(SharedString::from(format!("cm-backdrop-{}", leaf_id)))
                .w(px(win_w.max(20000.0)))
                .h(px(win_h.max(20000.0)))

                .on_mouse_down(MouseButton::Left, |_, _, cx| {

                    CHAT_MENU.with(|m| *m.borrow_mut() = None);

                    cx.refresh_windows();

                    cx.stop_propagation();

                })

                .on_mouse_down(MouseButton::Right, |_, _, cx| {

                    CHAT_MENU.with(|m| *m.borrow_mut() = None);

                    cx.refresh_windows();

                    cx.stop_propagation();

                })

                .on_scroll(|_ev, _w, cx| {

                    cx.stop_propagation();

                }),

        );



    let panel_anchored = anchored()
        .position_mode(AnchoredPositionMode::Window)
        .anchor(Anchor::TopLeft)
        .position(point(px(x), px(y)))
        .snap_to_window_with_margin(px(8.))
        .child(div().w(px(width)).child(panel));

    let root = div()

        .w(px(0.))

        .h(px(0.))

        .child(backdrop)

        .child(panel_anchored);



    let menu_priority = if menu.leaf_id.starts_with("modal:") { 150 } else { 30 };
    Some(deferred(root).with_priority(menu_priority).into_any_element())

}





/// Unified read-only selectable text block (default text component spec for read-only output/value text).
///
/// - Drag-selects across multiple lines (shares one `group_key` and monotonically ordered segments).
/// - Supports Ctrl+C copy (via `ensure_chat_interaction_hooks`) and automatic clipboard write on drag end.
/// - Right-click opens the plain text menu: Copy Selection (when a selection exists), Copy All, Copy as Plain Text.
/// - Does NOT bind left-click handlers, so parent expand/collapse buttons and text selection never fight
///   on mouse-up: `SelectableText` consumes left mouse-up when a drag was active.
pub fn selectable_text_block(
    text: &str,
    block_key: &str,
    session_idx: usize,
    font_mono: bool,
    text_size: f32,
    line_height: f32,
    text_color: Hsla,
    sel_bg: Hsla,
    max_lines: usize,
) -> gpui_kit::Div {
    let body = text.trim_end_matches(['\r', '\n']);
    let total_lines = if body.is_empty() { 0 } else { body.split('\n').count() };
    let mut col = div()
        .debug_selector({
            let bk = block_key.to_string();
            move || format!("stb-debug-{}", bk)
        })
        .w_full()
        .min_w_0()
        .flex()
        .flex_col()
        .text_size(px(text_size))
        .line_height(px(line_height))
        .text_color(text_color)
        .cursor_text();
    if font_mono {
        col = col.font_family("Maple Mono NF CN");
    }

    for (li, raw_line) in body.split('\n').take(max_lines).enumerate() {
        let line = raw_line.trim_end_matches('\r');
        let display = if line.is_empty() { " " } else { line };
        let seg_id = format!("stb-seg:{}:{}", block_key, li);
        let seg = SelectableText::new(display, block_key, block_key, session_idx, None, sel_bg, Vec::new())
            .with_plain_menu(true)
            .with_group_key(block_key.to_string())
            .with_segment_id(seg_id, li)
            .with_logical_text(line);
        col = col.child(
            div()
                .w_full()
                .min_w_0()
                .h_auto()
                .min_h(px(line_height))
                .whitespace_normal()
                .cursor_text()
                .child(seg),
        );
    }

    if total_lines > max_lines {
        col = col.child(
            div()
                .w_full()
                .min_h(px(line_height))
                .font_family("Maple Mono NF CN")
                .text_size(px(text_size))
                .text_color(text_color)
                .child(format!("... (showing first {} of {} lines; right-click Copy All for full text)", max_lines, total_lines)),
        );
    }

    let bk_ctx = block_key.to_string();
    let lid_ctx = block_key.to_string();
    let full_ctx = text.to_string();
    col.on_mouse_down(gpui_kit::MouseButton::Right, move |ev: &gpui_kit::MouseDownEvent, _w, cx| {
        let t = group_logical_text(&bk_ctx).unwrap_or_else(|| full_ctx.clone());
        open_plain_text_menu(&lid_ctx, &bk_ctx, &t, f32::from(ev.position.x), f32::from(ev.position.y));
        window_refresh_and_stop(cx);
    })
}

fn window_refresh_and_stop(cx: &mut App) {
    cx.refresh_windows();
    cx.stop_propagation();
}

/// Compute line-syntax + variable highlights for a Python code line (mirrors code_vars highlights)

/// and return a selectable line element sharing the given code-block group.

#[allow(dead_code)]
pub fn python_code_line_selectable(

    line: &str,

    persistent_vars: &[String],

    session_idx: usize,

    card_key: &str,

    line_idx: usize,

    selection_bg: Hsla,

    search_query: &str,

    colors: (Hsla, Hsla, Hsla, Hsla, Hsla),

    p: &ThemePalette,

) -> SelectableText {

    let (kw_col, str_col, num_col, comment_col, fn_col) = colors;

    let var_col = p.c(&p.agent_msg);

    let line_text = if line.is_empty() { " ".to_string() } else { line.to_string() };

    let keywords = ["def", "return", "for", "in", "if", "else", "elif", "import", "from", "as", "with", "try", "except", "finally", "raise", "class", "while", "and", "or", "not", "None", "True", "False", "lambda", "yield", "pass", "break", "continue", "await", "async"];

    let mut out: Vec<(Range<usize>, HighlightStyle)> = Vec::new();

    let bytes = line_text.as_bytes();

    let mut i = 0usize;

    while i < bytes.len() {

        let ch = bytes[i] as char;

        if ch == '#' {

            out.push((i..bytes.len(), HighlightStyle { color: Some(comment_col), ..Default::default() }));

            break;

        }

        if ch == '"' || ch == '\'' {

            let q = ch; let s = i; i += 1;

            while i < bytes.len() {

                if bytes[i] == b'\\' {
                    let next_len = line_text
                        .get(i + 1..)
                        .and_then(|rest| rest.chars().next())
                        .map(|c| c.len_utf8())
                        .unwrap_or(1);
                    i = (i + 1 + next_len).min(bytes.len());
                    continue;
                }

                if bytes[i] == q as u8 && line_text.is_char_boundary(i) { i += 1; break; }

                i += 1;

            }

            let end = snap_char_boundary(&line_text, i.min(bytes.len()));
            if end > s {
                out.push((s..end, HighlightStyle { color: Some(str_col), ..Default::default() }));
            }

            continue;

        }

        if ch.is_ascii_alphabetic() || ch == '_' {

            let s = i;

            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') { i += 1; }

            let w = &line_text[s..i];

            if keywords.contains(&w) {

                out.push((s..i, HighlightStyle { color: Some(kw_col), ..Default::default() }));

            } else if i < bytes.len() && bytes[i] as char == '(' {

                out.push((s..i, HighlightStyle { color: Some(fn_col), ..Default::default() }));

            } else if persistent_vars.iter().any(|v| v == w) {

                out.push((s..i, HighlightStyle {

                    color: Some(var_col),

                    underline: Some(gpui_kit::UnderlineStyle { color: Some(var_col), thickness: px(1.), wavy: false }),

                    ..Default::default()

                }));

            }

            continue;

        }

        if ch.is_ascii_digit() {

            let s = i;

            while i < bytes.len() && ((bytes[i] as char).is_ascii_digit() || bytes[i] == b'.') { i += 1; }

            out.push((s..i, HighlightStyle { color: Some(num_col), ..Default::default() }));

            continue;

        }

        i += 1;

    }

    if !search_query.is_empty() {

        for r in crate::components::chat_search::find_text_match_ranges(&line_text, search_query) {

            out.push((r, HighlightStyle { background_color: Some(p.c(&p.accent).alpha(0.3)), ..Default::default() }));

        }

    }

    out.sort_by_key(|(r, _)| r.start);

    let mut clean: Vec<(Range<usize>, HighlightStyle)> = Vec::new();

    let mut cur = 0usize;

    for (r, st) in out {

        let s = r.start.max(cur);

        if r.end > s { clean.push((s..r.end, st)); cur = r.end; }

    }

    let seg_id = format!("code-line:{}:{}", card_key, line_idx);

    SelectableText::new(&line_text, card_key, card_key, session_idx, None, selection_bg, clean)

        .with_group_key(card_key.to_string())

        .with_segment_id(seg_id, line_idx)

        .with_logical_text(line)

}





#[cfg(test)]

mod unit_tests {

    use super::*;

    // Hsla imported via super::*



    #[test]

    fn merge_highlight_layers_prefers_top_layer() {

        let bg1 = gpui_kit::red().alpha(0.3);

        let bg2 = gpui_kit::red().alpha(0.8);

        let l1 = vec![(0..10, sel_hsla_to_style(bg1))];

        let l2 = vec![(3..6, sel_hsla_to_style(bg2))];

        let m = merge_highlight_layers(vec![l1, l2]);

        assert_eq!(m.len(), 3);

        assert_eq!(m[0].0, 0..3);

        assert_eq!(m[1].0, 3..6);

        assert_eq!(m[2].0, 6..10);

    }



    #[test]

    fn quote_block_formats_lines() {

        let q = format_quote_block("line one\nline two", true);

        assert!(q.starts_with("> line one\n> line two\n"));

    }

}




#[cfg(test)]
mod selectable_stress_tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn selectable_text_highlight_1000_lines_under_budget() {
        // 1000 lines of realistic assistant text, each ~120 bytes (Chinese + ASCII)
        let line = "模型流式输出一行中文内容，包含 alpha beta gamma needle 关键词以及更多 token 片段。";
        let blocks: Vec<String> = (0..1000).map(|i| format!("{} line-{}", line, i)).collect();
        let sel_bg = gpui_kit::hsla(0.6, 0.8, 0.5, 0.3);
        let lower = vec![(0..10usize, sel_hsla_to_style(sel_bg.alpha(0.2)))];

        // Enable chat search CS_UI state so search_highlights_for_text computes real highlights
        // without needing a Window (thread_local CS_UI works on any test thread).
        crate::components::chat_search::open_chat_search_in_window_for_stress_test("sel-perf-leaf", "needle");

        let start = Instant::now();
        let mut total_ranges = 0usize;
        for (i, txt) in blocks.iter().enumerate() {
            let st = SelectableText::new(txt, &format!("sel-perf-leaf:{}", i), "sel-perf-leaf", 0, None, sel_bg, lower.clone())
                .with_logical_text(txt);
            let h = st.compute_highlights();
            total_ranges += h.len();
            // Verify all highlight boundaries are valid UTF-8 char boundaries and non-overlapping sorted
            let mut prev_end = 0usize;
            for (r, _) in &h {
                assert!(r.start >= prev_end && r.end > r.start && r.end <= st.logical_text.len());
                assert!(st.logical_text.is_char_boundary(r.start) && st.logical_text.is_char_boundary(r.end));
                prev_end = r.end;
            }
        }
        let dt = start.elapsed();
        println!("SelectableText compute_highlights 1000 lines: {:?} ({} merged runs)", dt, total_ranges);
        assert!(total_ranges >= 1000, "every line has needle highlight");
        assert!(dt.as_millis() < 50, "1000-line highlight compute took {:?} (target < 50ms)", dt);

        crate::components::chat_search::close_chat_search_for_stress_test();
    }

    #[test]
    fn compute_highlights_catches_panics_and_survives_reentrant_cs_borrow() {
        let txt = "hello needle world";
        let st = SelectableText::new(txt, "reent:0", "reent", 0, None, gpui_kit::red(), Vec::new());
        // Force SEL_ENDPOINTS + SEGMENTS consistent reentrant borrow state: hold SEL_ENDPOINTS mutable borrow,
        // compute_segment_range uses try_borrow so it returns None instead of panicking.
        SEL_ENDPOINTS.with(|ep| {
            let _guard = ep.borrow_mut();
            let h = st.compute_highlights();
            assert!(h.is_empty());
        });
    }
}


#[cfg(test)]
mod selectable_block_tests {
    use super::*;
    use gpui_kit::{point, px, size, Modifiers, MouseButton, TestAppContext};

    #[test]
    fn plain_text_copy_strips_ansi_and_crlf() {
        let raw = "\u{1b}[31mError:\u{1b}[0m bad line\r\nline two\r\n\u{1b}]0;title\u{7}done";
        let plain = to_plain_text(raw);
        assert_eq!(plain, "Error: bad line\nline two\ndone");
    }

    fn test_palette(cx: &mut gpui_kit::App) -> ThemePalette {
        let themes: Vec<ThemePalette> = crate::bundled_assets_vec()
            .iter()
            .filter(|(k, _)| k.contains("themes/") && k.ends_with(".json"))
            .filter_map(|(_, v)| serde_json::from_str(v).ok())
            .collect();
        if !cx.has_global::<crate::ThemeRegistry>() && !themes.is_empty() {
            cx.set_global(crate::ThemeRegistry(themes.clone()));
        }
        cx.global::<crate::ThemeRegistry>().0.first().cloned().unwrap()
    }

    struct Probe {
        app: gpui_kit::Entity<PrimeAgentApp>,
        pal: ThemePalette,
        body: String,
        key: String,
    }
    impl gpui_kit::Render for Probe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let bk = self.key.clone();
            let pal = self.pal.clone();
            let body = self.body.clone();
            let app = self.app.clone();
            div()
                .w_full()
                .h_full()
                .p(px(16.))
                .child(selectable_text_block(
                    &body, &bk, 0, true, 12., 18.,
                    pal.c(&pal.text_primary), pal.c(&pal.accent).alpha(0.38), 2000,
                ))
                .children(app.update(cx, |a, acx| render_chat_context_menu(a, "", &pal, acx)))
                .into_any_element()
        }
    }

    #[gpui_kit::test]
    fn selectable_text_block_drag_copy_and_right_click_menu(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            ensure_chat_interaction_hooks(cx);
        });
        let pal = cx.update(|cx| test_palette(cx));

        let body = "alpha first line\n\u{1b}[32mbeta second\u{1b}[0m line\ngamma third line".to_string();
        let bk = "test:plain-block:menu".to_string();

        let (app_ent, _awcx) = cx.add_window_view(|w, cx| {
            w.activate_window();
            PrimeAgentApp::new(w, cx)
        });
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

        let (_probe_ent, pcx) = cx.add_window_view(|_w, _cx| Probe {
            app: app_ent.clone(), pal: pal.clone(), body: body.clone(), key: bk.clone(),
        });
        pcx.simulate_resize(size(px(900.), px(600.)));
        for _ in 0..4 {
            pcx.update(|w, cx| crate::test_redraw(w, cx));
            pcx.run_until_parked();
        }

        // Drag from line 1 into line 2.
        let b1 = pcx.debug_bounds(Box::leak(format!("stb-debug-{}", bk).into_boxed_str())).expect("block bounds");
        let x_start = b1.origin.x + px(6.0);
        let y1 = b1.origin.y + px(9.0);
        let y2 = b1.origin.y + px(27.0);
        pcx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("BEFORE_DRAG".into()));
        pcx.simulate_mouse_move(point(x_start, y1), None, Modifiers::default());
        pcx.simulate_mouse_down(point(x_start, y1), MouseButton::Left, Modifiers::default());
        pcx.simulate_mouse_move(point(x_start + px(40.), y1), MouseButton::Left, Modifiers::default());
        pcx.simulate_mouse_move(point(x_start + px(200.), y2), MouseButton::Left, Modifiers::default());
        pcx.simulate_mouse_up(point(x_start + px(200.), y2), MouseButton::Left, Modifiers::default());
        pcx.run_until_parked();

        let sel = active_selection_text().unwrap_or_default();
        assert!(sel.contains("alpha first line"), "drag selection must contain line 1, got {:?}", sel);
        assert!(sel.contains("beta"), "cross-line drag must reach line 2, got {:?}", sel);
        let clip_after_drag = pcx.read_from_clipboard().and_then(|c| c.text()).unwrap_or_default();
        assert_eq!(clip_after_drag, "BEFORE_DRAG", "drag end must not overwrite system clipboard");

        // Ctrl+C writes active selection to clipboard via hooks.
        pcx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("CLEARED".into()));
        pcx.simulate_keystrokes("secondary-c");
        pcx.run_until_parked();
        let clip_ctrl_c = pcx.read_from_clipboard().and_then(|c| c.text()).unwrap_or_default();
        assert_eq!(clip_ctrl_c, sel, "Ctrl+C copies selected text");

        // Right-click on the text opens the plain menu with Copy Selection + Copy All + Copy as Plain Text.
        pcx.simulate_mouse_down(point(x_start, y1), MouseButton::Right, Modifiers::default());
        pcx.simulate_mouse_up(point(x_start, y1), MouseButton::Right, Modifiers::default());
        pcx.run_until_parked();
        for _ in 0..3 {
            pcx.update(|w, cx| crate::test_redraw(w, cx));
            pcx.run_until_parked();
        }
        assert!(context_menu_is_open_for_tests(), "right-click on block must open menu");

        // Click "Copy All".
        let all_row = pcx.debug_bounds(Box::leak(format!("debug-sel-cm-copy-all-{}", bk).into_boxed_str())).expect("Copy All row bounds");
        pcx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("SENTINEL".into()));
        pcx.simulate_click(point(all_row.origin.x + px(30.), all_row.origin.y + px(14.)), Modifiers::default());
        pcx.run_until_parked();
        let clip_all = pcx.read_from_clipboard().and_then(|c| c.text()).unwrap_or_default();
        assert!(clip_all.contains("alpha first line") && clip_all.contains("gamma third line"), "Copy All copies full block text: {:?}", clip_all);
        assert!(!context_menu_is_open_for_tests(), "menu closes after action");

        // Reopen with no selection -> Copy as Plain Text strips ANSI escape sequences.
        clear_selection_public();
        open_plain_text_menu(&bk, &bk, &body, 120.0, 120.0);
        for _ in 0..3 {
            pcx.update(|w, cx| crate::test_redraw(w, cx));
            pcx.run_until_parked();
        }
        let plain_row = pcx.debug_bounds(Box::leak(format!("debug-sel-cm-copy-plain-{}", bk).into_boxed_str())).expect("Copy as Plain Text row bounds");
        pcx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("SENTINEL2".into()));
        pcx.simulate_click(point(plain_row.origin.x + px(30.), plain_row.origin.y + px(14.)), Modifiers::default());
        pcx.run_until_parked();
        let clip_plain = pcx.read_from_clipboard().and_then(|c| c.text()).unwrap_or_default();
        assert!(clip_plain.contains("beta second") && !clip_plain.contains('\u{1b}'), "Copy as Plain Text strips ANSI: {:?}", clip_plain);
        CHAT_MENU.with(|m| *m.borrow_mut() = None);
        clear_selection_public();
    }

    #[gpui_kit::test]
    fn code_card_stdout_stderr_result_all_selectable_and_copyable(cx: &mut TestAppContext) {
        cx.update(|cx| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            ensure_chat_interaction_hooks(cx);
        });
        let (app_ent, wcx) = cx.add_window_view(|w, cx| {
            w.activate_window();
            PrimeAgentApp::new(w, cx)
        });
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

        wcx.update(|_w, cx| {
            app_ent.update(cx, |a, cx| {
                let mut s = crate::mock::AgentSessionData::new_pending("root", "C:/qa-sel");
                fn first_conv(n: &crate::state::TileNode) -> String {
                    match n {
                        crate::state::TileNode::Leaf { id, pane_type: crate::state::PaneType::Conversation, .. } => id.clone(),
                        crate::state::TileNode::Leaf { .. } => String::new(),
                        crate::state::TileNode::Split { first, second, .. } => {
                            let l = first_conv(first);
                            if !l.is_empty() { l } else { first_conv(second) }
                        }
                    }
                }
                let bkey = crate::layout::block_ui_state_key("s0", &first_conv(&a.bundle.trees[0]), 0);
                s.blocks = vec![crate::mock::Block::CodeCell {
                    code: "print('hi')".to_string(),
                    status: "error".to_string(),
                    duration: "0.02s".to_string(),
                    result: "plain_result_marker".to_string(),
                    stdout: "stdout_line_one\nstdout_line_two".to_string(),
                    stderr: "stderr_traceback_line_one\nstderr_traceback_line_two".to_string(),
                    internal_tools: Vec::new(),
                    persistent_vars: Vec::new(),
                }];
                s.status = crate::mock::AgentStatus::Idle;
                a.sessions = vec![s];
                a.focus_agent_idx = 0;
                a.verbosity = crate::components::verbosity::Verbosity::Details;
                a.expanded_blocks.insert(bkey.clone());
                cx.notify();
            });
        });
        for _ in 0..6 {
            wcx.update(|w, cx| crate::test_redraw(w, cx));
            wcx.run_until_parked();
        }
        wcx.simulate_resize(size(px(1100.), px(900.)));
        for _ in 0..4 {
            wcx.update(|w, cx| crate::test_redraw(w, cx));
            wcx.run_until_parked();
        }

        let stderr_key = {
            let bk: String = app_ent.read_with(wcx, |a, _| {
                fn first_conv(n: &crate::state::TileNode) -> String {
                    match n {
                        crate::state::TileNode::Leaf { id, pane_type: crate::state::PaneType::Conversation, .. } => id.clone(),
                        crate::state::TileNode::Leaf { .. } => String::new(),
                        crate::state::TileNode::Split { first, second, .. } => {
                            let l = first_conv(first);
                            if !l.is_empty() { l } else { first_conv(second) }
                        }
                    }
                }
                format!("{}:stderr", crate::layout::block_ui_state_key("s0", &first_conv(&a.bundle.trees[0]), 0))
            });
            bk
        };
        let sel_key = stderr_key.clone();
        let b_stderr = wcx.debug_bounds(Box::leak(format!("stdout-selectable-block-{}", sel_key).into_boxed_str()))
            .expect("stderr selectable text block must be rendered in code card output");

        let x0 = b_stderr.origin.x + px(6.0);
        let y0 = b_stderr.origin.y + px(8.0);
        let y1 = b_stderr.origin.y + px(25.0);
        wcx.simulate_mouse_move(point(x0, y0), None, Modifiers::default());
        wcx.simulate_mouse_down(point(x0, y0), MouseButton::Left, Modifiers::default());
        wcx.simulate_mouse_move(point(x0 + px(60.0), y1), MouseButton::Left, Modifiers::default());
        wcx.simulate_mouse_up(point(x0 + px(60.0), y1), MouseButton::Left, Modifiers::default());
        wcx.run_until_parked();

        let sel = active_selection_text().unwrap_or_default();
        assert!(sel.contains("stderr_traceback_line_one"), "stderr drag selection works: {:?}", sel);

        // Card must NOT collapse from selecting stderr text: block must still exist after click/drag.
        wcx.simulate_mouse_down(point(x0, y0), MouseButton::Left, Modifiers::default());
        wcx.simulate_mouse_up(point(x0, y0), MouseButton::Left, Modifiers::default());
        wcx.run_until_parked();
        for _ in 0..3 {
            wcx.update(|w, cx| crate::test_redraw(w, cx));
            wcx.run_until_parked();
        }
        assert!(wcx.debug_bounds(Box::leak(format!("stdout-selectable-block-{}", sel_key).into_boxed_str())).is_some(),
            "clicking/dragging inside stderr output must not collapse the card output pane");

        clear_selection_public();
        CHAT_MENU.with(|m| *m.borrow_mut() = None);
    }
}
