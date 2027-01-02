//! Global Command Palette (`Ctrl+K` / `Ctrl+Shift+P`): fuzzy-ranked command, session,
//! model, slash, theme, and workspace launcher inspired by VS Code and Rex.
//!
//! Design notes from research:
//! - Uses the TUI's fuzzy scoring philosophy (word-boundary bonus, consecutive-run bonus,
//!   exact-match bonus, gap penalties) adapted from `packages/tui/src/fuzzy.ts` and pi-gui's
//!   fzf-style alignment so `p` matches `py` before scattered letters.
//! - Matching characters in the label are highlighted with `accent` and `SEMIBOLD` via
//!   `StyledText` runs (never inline hex colors), so users see *why* a row ranked.
//! - Client-only slash commands (e.g. `/settings`, `/model`, `/tree`) must never be forwarded
//!   raw to the LLM. `builtin_palette_items` therefore surfaces those as `Action` items and
//!   keeps only session-routed slash commands in `Slash` items.

use std::cell::{Cell, RefCell};
use std::ops::Range;
use std::sync::Arc;

use gpui_kit::component::input::{Enter, Escape, Input, InputState, MoveDown, MoveUp};
use gpui_kit::{
    deferred, div, prelude::*, point, px, relative, AnyElement, App, Context, Entity, Focusable, FontWeight,
    HighlightStyle, Hsla, MouseButton, ScrollHandle, SharedString, StyledText, Window,
};

use crate::icons::icon;
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

const PALETTE_WIDTH: f32 = 620.0;
const INPUT_HEIGHT: f32 = 44.0;
const ROW_HEIGHT: f32 = 32.0;
const MAX_VISIBLE_ROWS: usize = 10;

/// Category of a command palette entry. Visualized via a line SVG icon, never a text badge.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PaletteItemKind {
    Action,
    Session,
    Model,
    Slash,
    Theme,
    Workspace,
}

impl PaletteItemKind {
    fn icon_name(self) -> &'static str {
        match self {
            Self::Action => "zap",
            Self::Session => "message",
            Self::Model => "cpu",
            Self::Slash => "code",
            Self::Theme => "palette",
            Self::Workspace => "folder",
        }
    }

    fn index(self) -> usize {
        match self {
            Self::Action => 0,
            Self::Session => 1,
            Self::Model => 2,
            Self::Slash => 3,
            Self::Theme => 4,
            Self::Workspace => 5,
        }
    }

    fn from_index(i: usize) -> Self {
        match i {
            0 => Self::Action,
            1 => Self::Session,
            2 => Self::Model,
            3 => Self::Slash,
            4 => Self::Theme,
            _ => Self::Workspace,
        }
    }

    fn tooltip_key(self) -> &'static str {
        match self {
            Self::Action => "palette.filter.actions",
            Self::Session => "palette.filter.sessions",
            Self::Model => "palette.filter.models",
            Self::Slash => "palette.filter.slash",
            Self::Theme => "palette.filter.themes",
            Self::Workspace => "palette.filter.workspaces",
        }
    }
}

/// One selectable entry in the command palette.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PaletteItem {
    pub id: String,
    pub label: String,
    pub hint: String,
    pub kind: PaletteItemKind,
    pub payload: String,
}

thread_local! {
    static PALETTE_OPEN: Cell<bool> = const { Cell::new(false) };
    static PENDING_PALETTE_CHOICE: RefCell<Option<PaletteItem>> = const { RefCell::new(None) };
    static SELECTED_IDX: Cell<usize> = const { Cell::new(0) };
    static LAST_EXTERNAL_IDX: Cell<usize> = const { Cell::new(usize::MAX) };
    static LAST_QUERY_SNAPSHOT: RefCell<String> = const { RefCell::new(String::new()) };
    static KIND_FILTER: Cell<Option<usize>> = const { Cell::new(None) };
    static PALETTE_SCROLL: RefCell<ScrollHandle> = RefCell::new(ScrollHandle::new());
    static PALETTE_ITEMS_ARC_CACHE: RefCell<Option<(u64, Arc<Vec<PaletteItem>>)>> = RefCell::new(None);
    static PALETTE_RANK_CACHE: RefCell<Option<(u64, String, Option<usize>, Arc<Vec<(usize, Vec<usize>)>>)>> =
        const { RefCell::new(None) };
    #[cfg(test)]
    static PALETTE_LAST_RENDERED_ROWS: Cell<usize> = const { Cell::new(0) };
    #[cfg(test)]
    static PALETTE_LAST_TOTAL: Cell<usize> = const { Cell::new(0) };
    static PREVIOUS_QUERY_LEN: Cell<usize> = const { Cell::new(0) };
}

/// Whether the command palette overlay is open.
pub fn command_palette_is_open() -> bool {
    PALETTE_OPEN.with(|o| o.get())
}

/// Open or close the command palette. Opening resets selection and scroll to top.
pub fn set_command_palette_open(open: bool) {
    let prev = PALETTE_OPEN.with(|o| o.replace(open));
    if open && !prev {
        SELECTED_IDX.with(|s| s.set(0));
        KIND_FILTER.with(|k| k.set(None));
        PALETTE_SCROLL.with(|s| s.borrow().set_offset(point(px(0.), px(0.))));
    }
}

/// Toggle the command palette and notify GPUI so the window redraws immediately.
pub fn toggle_command_palette(cx: &mut Context<PrimeAgentApp>) {
    let next = !command_palette_is_open();
    set_command_palette_open(next);
    cx.notify();
}

/// Focus the palette input entity after the current render/dispatch completes.
pub fn focus_command_palette_input(input: &Entity<InputState>, cx: &mut Context<PrimeAgentApp>) {
    let target = input.clone();
    let view = cx.entity().downgrade();
    cx.defer(move |app_cx: &mut gpui_kit::App| {
        if let Some(h) = app_cx.active_window().or_else(|| app_cx.windows().into_iter().next()) {
            let _ = h.update(app_cx, |_v, window, app| {
                if command_palette_is_open() {
                    target.update(app, |st, c| st.focus(window, c));
                }
                let _ = view.update(app, |_this, c| c.notify());
            });
        }
    });
}

/// Take the item selected by click or Enter. Returns `None` once consumed.
pub fn take_pending_palette_choice() -> Option<PaletteItem> {
    PENDING_PALETTE_CHOICE.with(|p| p.borrow_mut().take())
}

/// Current keyboard selection index within the filtered list.
pub fn palette_selected_index() -> usize {
    SELECTED_IDX.with(|s| s.get())
}

/// Set the keyboard selection index from the host (e.g. external arrow handling).
#[allow(dead_code)]
pub fn set_palette_selected_index(idx: usize) {
    SELECTED_IDX.with(|s| s.set(idx));
    LAST_EXTERNAL_IDX.with(|l| l.set(idx));
}

fn enqueue_choice(item: PaletteItem, cx: &mut Context<PrimeAgentApp>) {
    PENDING_PALETTE_CHOICE.with(|p| *p.borrow_mut() = Some(item));
    set_command_palette_open(false);
    cx.notify();
}

// ---------------------------------------------------------------------------
// Fuzzy matching (aligned with TUI `fuzzy.ts` scoring conventions)
// ---------------------------------------------------------------------------

fn is_word_sep(ch: char) -> bool {
    matches!(ch, ' ' | '-' | '_' | '.' | '/' | '\\' | ':')
}

/// Score a single query token against a single text field.
/// Returns `(score, matched_char_indices)` where lower score is better.
/// Exact and prefix matches win, then word boundaries, then consecutive runs.
pub fn fuzzy_score_token(query: &str, text: &str) -> Option<(f64, Vec<usize>)> {
    if query.is_empty() {
        return Some((0.0, Vec::new()));
    }

    // 1. Exact match shortcut.
    if query.eq_ignore_ascii_case(text) {
        return Some((-1000.0, (0..query.chars().count()).collect()));
    }

    // Build lowercased text while preserving an exact char-index map back to `text`.
    // Characters such as Turkish `İ` (U+0130: 2->3 bytes, 1->2 chars), Kelvin `K` (3->1 bytes),
    // and `Ⱦ` (2->3 bytes) change UTF-8 byte length or char count under `.to_lowercase()`, so
    // slicing `text` with byte offsets from `t_low` or indexing `t_orig_chars` with `t_low`
    // char indices can panic.
    let q_low = query.to_lowercase();
    let t_orig_chars: Vec<char> = text.chars().collect();
    let mut t_low = String::with_capacity(text.len());
    let mut t_chars: Vec<char> = Vec::with_capacity(t_orig_chars.len());
    let mut low_char_to_orig: Vec<usize> = Vec::with_capacity(t_orig_chars.len());
    for (orig_idx, ch) in t_orig_chars.iter().copied().enumerate() {
        for lc in ch.to_lowercase() {
            t_low.push(lc);
            t_chars.push(lc);
            low_char_to_orig.push(orig_idx);
        }
    }

    // 2. Direct substring match gets top priority (VS Code behavior: contiguous > scattered).
    if let Some(pos) = t_low.find(&q_low) {
        let low_start = t_low[..pos].chars().count();
        let low_len = q_low.chars().count();
        let low_end = (low_start + low_len).min(low_char_to_orig.len());
        let mut positions: Vec<usize> = low_char_to_orig[low_start..low_end].to_vec();
        positions.sort_unstable();
        positions.dedup();
        let char_start = positions.first().copied().unwrap_or(0);
        let boundary_bonus = if char_start == 0 {
            -80.0
        } else {
            let prev_char = t_orig_chars.get(char_start - 1).copied().unwrap_or(' ');
            if is_word_sep(prev_char) || prev_char == '/' || prev_char == '\\' {
                -60.0
            } else {
                -20.0
            }
        };
        let score = -220.0 + boundary_bonus + (char_start as f64 * 0.5) + (text.len() as f64 * 0.15);
        return Some((score, positions));
    }

    // 3. Subsequence alignment with DP-lite greedy best boundary + consecutive bonus.
    // Use character vectors for Unicode-safe matching (Chinese/CJK labels work too).
    let q_chars: Vec<char> = q_low.chars().collect();
    if q_chars.len() > t_chars.len() || q_chars.is_empty() {
        return None;
    }

    // Dynamic programming over (query_idx, text_idx) to find true best alignment.
    // n_q is usually <= 32; cap work gracefully for pathological input.
    let nq = q_chars.len();
    let nt = t_chars.len();
    const INF: f64 = f64::INFINITY;
    let mut prev = vec![INF; nt];
    let mut cur = vec![INF; nt];
    let mut back: Vec<Vec<usize>> = vec![vec![usize::MAX; nt]; nq];

    // Precompute boundary bonus per lowercased text char using original char mapping.
    let mut bonus = vec![0.0f64; nt];
    for j in 0..nt {
        let orig_j = low_char_to_orig[j];
        let b = if orig_j == 0 {
            -18.0
        } else {
            let prev_c = t_orig_chars[orig_j - 1];
            let curr_c = t_orig_chars[orig_j];
            if is_word_sep(prev_c) {
                -14.0
            } else if prev_c.is_lowercase() && curr_c.is_uppercase() {
                -10.0
            } else {
                0.0
            }
        };
        bonus[j] = b;
    }

    for j in 0..nt {
        if t_chars[j] == q_chars[0] {
            prev[j] = bonus[j] + (j as f64 * 0.25);
        }
    }

    for qi in 1..nq {
        cur.fill(INF);
        // Track best j' < j of prev[j'] - penalty for gap
        let mut best_idx = usize::MAX;
        let mut best_pen = INF;
        for j in 0..nt {
            if j > 0 {
                // Update running best for non-consecutive transitions from rows < j-1
                if j >= 2 {
                    let cand_idx = j - 2;
                    let cand_pen = prev[cand_idx] + 2.0 * (j - cand_idx - 1) as f64;
                    if cand_pen < best_pen {
                        best_pen = cand_pen;
                        best_idx = cand_idx;
                    }
                }
                // Allow update when j-1 eligible (will be picked via gap=1 case below)
            }
            let mut best_for_j = INF;
            let mut best_from = usize::MAX;

            // Non-consecutive from best_idx
            if best_for_j > best_pen && best_idx != usize::MAX {
                best_for_j = best_pen;
                best_from = best_idx;
            }

            // Consecutive from j-1
            if j >= 1 && prev[j - 1] < INF {
                let consec_score = prev[j - 1] - 5.0 + (j as f64 * 0.08);
                if consec_score < best_for_j {
                    best_for_j = consec_score;
                    best_from = j - 1;
                }
            }

            if t_chars[j] == q_chars[qi] && best_for_j < INF {
                cur[j] = best_for_j + bonus[j] + (j as f64 * 0.1);
                back[qi][j] = best_from;
            }
        }
        std::mem::swap(&mut prev, &mut cur);
    }

    let mut best_last = usize::MAX;
    let mut best_final = INF;
    for j in 0..nt {
        if prev[j] < best_final {
            best_final = prev[j];
            best_last = j;
        }
    }
    if best_last == usize::MAX || !best_final.is_finite() {
        return None;
    }
    let mut positions = Vec::with_capacity(nq);
    let mut cur_idx = best_last;
    for qi in (0..nq).rev() {
        if let Some(&orig_idx) = low_char_to_orig.get(cur_idx) {
            positions.push(orig_idx);
        }
        if qi > 0 {
            let from = back[qi][cur_idx];
            if from == usize::MAX {
                return None;
            }
            cur_idx = from;
        }
    }
    positions.reverse();
    positions.dedup();

    // Length tie-breaker: shorter field names win (exact concept from pi-gui).
    Some((best_final + (nt as f64 * 0.35), positions))
}

/// Multi-field, space-tokenized fuzzy match. All whitespace-separated tokens must match
/// somewhere across label or hint fields. Label matches score better than hint-only matches.
fn score_item(query: &str, item: &PaletteItem) -> Option<(f64, Vec<usize>)> {
    let tokens: Vec<&str> = query.split_whitespace().filter(|t| !t.is_empty()).collect();
    if tokens.is_empty() {
        return Some((0.0, Vec::new()));
    }
    let mut total = 0.0;
    let mut positions: Vec<usize> = Vec::new();
    for token in tokens {
        let label_hit = fuzzy_score_token(token, &item.label);
        let hint_hit = if item.hint.is_empty() {
            None
        } else {
            fuzzy_score_token(token, &item.hint).map(|(s, p)| (s + 140.0, p))
        };
        let payload_hit = if item.payload.is_empty() {
            None
        } else {
            fuzzy_score_token(token, &item.payload).map(|(s, p)| (s + 260.0, p))
        };
        let chosen = [label_hit, hint_hit, payload_hit]
            .into_iter()
            .flatten()
            .min_by(|a, b| a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal));
        match chosen {
            Some((s, p)) => {
                total += s;
                if p.iter().all(|x| *x < item.label.chars().count()) {
                    positions.extend(p);
                }
            }
            None => return None,
        }
    }
    positions.sort_unstable();
    positions.dedup();
    // Exact/prefix boost when query (without spaces) is a prefix of label without spaces.
    let compact_q: String = query.chars().filter(|c| !c.is_whitespace()).collect();
    let compact_label: String = item.label.chars().filter(|c| !c.is_whitespace()).collect();
    if compact_label.to_lowercase().starts_with(&compact_q.to_lowercase()) {
        total -= 40.0;
    }
    Some((total, positions))
}

fn items_fingerprint(items: &[PaletteItem]) -> u64 {
    let mut h: u64 = 0xcbf29ce484222325;
    for it in items {
        h ^= it.id.len() as u64;
        h = h.wrapping_mul(0x100000001b3);
        h ^= it.label.len() as u64;
        h = h.wrapping_mul(0x100000001b3);
        h ^= it.hint.len() as u64;
        h = h.wrapping_mul(0x100000001b3);
        h ^= it.kind as u64 + 1;
        h = h.wrapping_mul(0x100000001b3);
        // First & last chars catch in-place same-length label mutations cheaply.
        for ch in it.label.chars().take(2).chain(it.label.chars().rev().take(2)) {
            h ^= ch as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
    }
    h
}

fn palette_items_arc(items: &[PaletteItem]) -> Arc<Vec<PaletteItem>> {
    let fp = items_fingerprint(items);
    if let Some((f, arc)) = PALETTE_ITEMS_ARC_CACHE.with(|c| c.borrow().clone()) {
        if f == fp {
            return arc;
        }
    }
    let arc = Arc::new(items.to_vec());
    PALETTE_ITEMS_ARC_CACHE.with(|c| *c.borrow_mut() = Some((fp, arc.clone())));
    arc
}

fn rank_items_cached(items: &[PaletteItem], query: &str, kind_filter: Option<usize>) -> Arc<Vec<(usize, Vec<usize>)>> {
    let fp = items_fingerprint(items);
    if let Some((f, q, kf, ranked)) = PALETTE_RANK_CACHE.with(|c| c.borrow().clone()) {
        if f == fp && q == query && kf == kind_filter {
            return ranked;
        }
    }
    let ranked = Arc::new(rank_items_uncached(items, query, kind_filter));
    PALETTE_RANK_CACHE.with(|c| {
        *c.borrow_mut() = Some((fp, query.to_string(), kind_filter, ranked.clone()));
    });
    ranked
}

#[cfg(test)]
fn rank_items(items: &[PaletteItem], query: &str, kind_filter: Option<usize>) -> Vec<(usize, Vec<usize>)> {
    rank_items_uncached(items, query, kind_filter)
}

fn rank_items_uncached(items: &[PaletteItem], query: &str, kind_filter: Option<usize>) -> Vec<(usize, Vec<usize>)> {
    let mut scored: Vec<(usize, f64, usize, Vec<usize>)> = Vec::with_capacity(items.len());
    let has_query = !query.trim().is_empty();
    for (idx, item) in items.iter().enumerate() {
        if let Some(kf) = kind_filter {
            if item.kind.index() != kf {
                continue;
            }
        }
        if let Some((score, pos)) = score_item(query, item) {
            scored.push((idx, score, item.kind.index(), pos));
        }
    }
    if has_query {
        // Sort by score, then preserve original input order (stable MRU ordering from caller).
        scored.sort_by(|a, b| {
            a.1.partial_cmp(&b.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });
    } else {
        scored.sort_by_key(|entry| entry.0);
    }
    scored.into_iter().map(|(i, _, _, pos)| (i, pos)).collect()
}

fn highlight_ranges_for_chars(label: &str, positions: &[usize]) -> Vec<Range<usize>> {
    let mut byte_pos: Vec<usize> = Vec::with_capacity(positions.len());
    let char_count = label.chars().count();
    for &p in positions {
        if p >= char_count {
            continue;
        }
        // Convert char index to byte offset
        if let Some((byte_off, _)) = label.char_indices().nth(p) {
            byte_pos.push(byte_off);
        }
    }
    byte_pos.sort_unstable();
    byte_pos.dedup();
    let mut out: Vec<Range<usize>> = Vec::new();
    for start in byte_pos {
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

// ---------------------------------------------------------------------------
// Built-in catalog builder (optional convenience for main integration)
// ---------------------------------------------------------------------------

thread_local! {
    static BUILTIN_ITEMS_CACHE: RefCell<Option<(String, Vec<PaletteItem>)>> = const { RefCell::new(None) };
}

fn builtin_inputs_key(app: &PrimeAgentApp, recent_workspaces: &[String]) -> String {
    let mut s = String::new();
    s.push_str(&format!("{}|{}|{}|{}|{}|{}", crate::i18n::locale(), app.sessions.len(), app.available_models.len(), app.themes.len(), app.model_name, app.theme_idx));
    for sess in &app.sessions {
        s.push('|');
        s.push_str(&sess.name);
        s.push(':');
        s.push_str(&sess.model);
        s.push(':');
        s.push_str(&sess.cwd);
    }
    for m in &app.available_models {
        s.push('|');
        s.push_str(m);
    }
    for t in &app.themes {
        s.push('|');
        s.push_str(&t.name);
    }
    for w in recent_workspaces {
        s.push('|');
        s.push_str(w);
    }
    s
}

/// Build a rich, truthful default item catalog from live `PrimeAgentApp` fields.
///
/// Payload conventions for `PaletteItemKind::Action`:
/// `new_session`, `open_workspace`, `new_folder_workspace`, `clone_repo`, `open_settings`,
/// `toggle_sidebar`, `cycle_theme`, `split_right`, `split_down`, `close_pane`, `undo_close_pane`,
/// `abort_agent`, `fork_session`, `switch_model`, `switch_theme`, `cycle_thinking`.
///
/// `PaletteItemKind::Slash` payloads are raw `/cmd` strings safe to route via session prompt
/// (or host slash dispatcher). Client-only TUI commands are emitted as `Action` items instead.
pub fn builtin_palette_items(app: &PrimeAgentApp, recent_workspaces: &[String]) -> Vec<PaletteItem> {
    let key = builtin_inputs_key(app, recent_workspaces);
    if let Some((k, items)) = BUILTIN_ITEMS_CACHE.with(|c| c.borrow().clone()) {
        if k == key {
            return items;
        }
    }
    let built = builtin_palette_items_uncached(app, recent_workspaces);
    BUILTIN_ITEMS_CACHE.with(|c| {
        *c.borrow_mut() = Some((key, built.clone()));
    });
    built
}

fn builtin_palette_items_uncached(app: &PrimeAgentApp, recent_workspaces: &[String]) -> Vec<PaletteItem> {
    let mut out: Vec<PaletteItem> = Vec::new();

    let fmt_k = crate::platform::fmt_shortcut;
    let tr = crate::i18n::tr;
    let actions: [(&str, &str, String); 18] = [
        ("new_session", tr("palette.action.new_session"), fmt_k("Ctrl+N")),
        ("import_session", tr("palette.action.import_session"), "Session".to_string()),
        ("open_workspace", tr("palette.action.open_workspace"), "Workspace".to_string()),
        ("new_folder_workspace", tr("palette.action.new_folder_workspace"), "Workspace".to_string()),
        ("clone_repo", tr("palette.action.clone_repo"), "Workspace".to_string()),
        ("open_settings", tr("palette.action.open_settings"), fmt_k("Ctrl+,")),
        ("toggle_sidebar", tr("palette.action.toggle_sidebar"), fmt_k("Alt+/")),
        ("switch_model", tr("palette.action.switch_model"), app.model_name.clone()),
        (
            "cycle_thinking",
            tr("palette.action.cycle_thinking"),
            {
                let (avail, auth) = app.resolved_thinking_capabilities_for_agent(app.focus_agent_idx);
                if auth && !crate::thinking_levels::supports_thinking(&avail) {
                    "unsupported".to_string()
                } else {
                    app.resolved_thinking_level_for_agent(app.focus_agent_idx)
                }
            },
        ),
        ("abort_agent", tr("palette.action.abort_agent"), "Esc".to_string()),
        ("fork_session", tr("palette.action.fork_session"), "/fork".to_string()),
        ("compact_context", tr("palette.action.compact_context"), "/compact".to_string()),
        ("switch_theme", tr("palette.action.switch_theme"), fmt_k("Ctrl+Shift+T")),
        ("split_right", tr("palette.action.split_right"), fmt_k("Alt+D")),
        ("split_down", tr("palette.action.split_down"), fmt_k("Alt+Shift+D")),
        ("close_pane", tr("palette.action.close_pane"), fmt_k("Ctrl+Shift+W")),
        ("undo_close_pane", tr("palette.action.undo_close_pane"), fmt_k("Ctrl+Alt+Z")),
        ("clear_palette_filter", tr("palette.action.clear_filter"), "Esc".to_string()),
    ];
    for (payload, label, hint) in actions {
        out.push(PaletteItem {
            id: format!("action:{}", payload),
            label: label.to_string(),
            hint,
            kind: PaletteItemKind::Action,
            payload: payload.to_string(),
        });
    }

    // Session-routed slash commands from official BUILTIN_SLASH_COMMANDS.
    // Client-only slash commands are already mapped to GUI Actions above, never sent raw to LLM.
    let session_slashes: [(&str, &str, &str); 16] = [
        ("compact", "Compact context with optional focus instructions", "session"),
        ("refine", "Refine continual harness notes, skills, memory", "session"),
        ("goal", "Set or view persistent goal", "session"),
        ("autonomous", "Configure autonomous budget and loop", "session"),
        ("py", "Execute Python directly in the shared IPython kernel", "kernel"),
        ("effort", "Set reasoning effort level", "thinking"),
        ("thinking", "Set reasoning effort level (alias)", "thinking"),
        ("export", "Export session to HTML or JSONL", "session"),
        ("name", "Set or show session display name", "session"),
        ("tree", "Navigate session branch tree", "session"),
        ("clone", "Duplicate session at current position", "session"),
        ("context", "Show token, cost, and context usage", "session"),
        ("heartbeat", "Set or view persistent heartbeat schedule", "session"),
        ("heartbeats", "View and manage heartbeats", "session"),
        ("btw", "Ask a side question outside the main context", "session"),
        ("system-prompt", "Show exact system prompt sent to model", "session"),
    ];
    for (cmd, desc, tag) in session_slashes {
        let localized_desc = crate::i18n::slash_description(cmd, desc);
        out.push(PaletteItem {
            id: format!("slash:{}", cmd),
            label: format!("/{}", cmd),
            hint: if cmd == "compact" || cmd == "refine" || cmd == "goal" || cmd == "autonomous" {
                localized_desc.into_owned()
            } else {
                format!("{} | {}", localized_desc, tag)
            },
            kind: PaletteItemKind::Slash,
            payload: format!("/{}", cmd),
        });
    }

    // Active sessions (MRU order supplied by `app.sessions` iteration order).
    for (idx, s) in app.sessions.iter().enumerate() {
        let cwd_name = last_path_component(&s.cwd);
        let mut hint = String::new();
        if let Some(ctx) = s.ctx_percent {
            hint.push_str(&format!("{}%", ctx));
        } else {
            hint.push_str("--%");
        }
        if !cwd_name.is_empty() {
            hint.push_str(&format!(" | {}", cwd_name));
        }
        out.push(PaletteItem {
            id: format!("session:{}", idx),
            label: s.name.clone(),
            hint,
            kind: PaletteItemKind::Session,
            payload: format!("{}", idx),
        });
    }

    // Models from available_models.
    for m in &app.available_models {
        let is_current = m == &app.model_name;
        out.push(PaletteItem {
            id: format!("model:{}", m),
            label: m.clone(),
            hint: if is_current { "current".to_string() } else { String::new() },
            kind: PaletteItemKind::Model,
            payload: m.clone(),
        });
    }

    // Themes.
    for (i, theme) in app.themes.iter().enumerate() {
        let current = i == app.theme_idx % app.themes.len().max(1);
        out.push(PaletteItem {
            id: format!("theme:{}", i),
            label: theme.name.clone(),
            hint: if current { "active".to_string() } else { String::new() },
            kind: PaletteItemKind::Theme,
            payload: format!("{}", i),
        });
    }

    // Recent workspace cwd paths.
    for path in recent_workspaces {
        let p = path.trim();
        if p.is_empty() {
            continue;
        }
        out.push(PaletteItem {
            id: format!("workspace:{}", p),
            label: last_path_component(p),
            hint: p.to_string(),
            kind: PaletteItemKind::Workspace,
            payload: p.to_string(),
        });
    }

    out
}

fn last_path_component(path: &str) -> String {
    let t = path.trim().trim_end_matches(['\\', '/']);
    if t.is_empty() {
        return "Workspace".to_string();
    }
    t.rsplit(['\\', '/']).next().unwrap_or(t).to_string()
}

#[derive(gpui_kit::IntoElement)]
struct PaletteInputHost {
    input: Entity<InputState>,
    bg_input: Hsla,
    text_primary: Hsla,
    text_muted: Hsla,
}

impl RenderOnce for PaletteInputHost {
    fn render(self, window: &mut Window, cx: &mut App) -> impl IntoElement {
        crate::i18n_gpui::sync_input_placeholder(&self.input, "palette.placeholder", window, cx);
        Input::new(&self.input)
            .w_full()
            .h(px(INPUT_HEIGHT - 2.))
            .appearance(true)
            .bordered(false)
            .cleanable(true)
            .bg(self.bg_input)
            .text_size(px(13.5))
            .text_color(self.text_primary)
            .prefix(icon("search", 15., self.text_muted))
    }
}

fn with_alpha(mut c: Hsla, a: f32) -> Hsla {
    c.a = a;
    c
}

// ---------------------------------------------------------------------------
// Main renderer
// ---------------------------------------------------------------------------

// Render the VS Code-style top-center floating command palette.
///
/// `selected_idx` is synced with the internal keyboard cursor whenever the host changes it;
/// arrow keys handled inside the overlay update the internal cursor and call `cx.notify()`.
/// Pressing `Enter` pushes the highlighted item into `PENDING_PALETTE_CHOICE` and closes.
pub fn render_command_palette(
    query_input: &Entity<InputState>,
    items: &[PaletteItem],
    selected_idx: usize,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    // Sync selection with external index changes, and reset to 0 when query changes.
    let query = query_input.read(cx).value().to_string();
    let prev_query = LAST_QUERY_SNAPSHOT.with(|q| q.borrow().clone());
    if prev_query != query {
        LAST_QUERY_SNAPSHOT.with(|q| *q.borrow_mut() = query.clone());
        SELECTED_IDX.with(|s| s.set(0));
        LAST_EXTERNAL_IDX.with(|l| l.set(0));
    } else if selected_idx != LAST_EXTERNAL_IDX.with(|l| l.get()) {
        SELECTED_IDX.with(|s| s.set(selected_idx));
        LAST_EXTERNAL_IDX.with(|l| l.set(selected_idx));
    }

    let kind_filter = KIND_FILTER.with(|k| k.get());
    let ranked = rank_items_cached(items, &query, kind_filter);
    let total = ranked.len();
    let cur_sel = SELECTED_IDX.with(|s| s.get());
    let cur_sel = if total == 0 { 0 } else { cur_sel.min(total - 1) };
    SELECTED_IDX.with(|s| s.set(cur_sel));

    // Keep selection visible inside the 10-row scroll window using pure ScrollHandle offset math
    // (avoids calling scroll_to_item during render with stale child indices).
    if total > 0 {
        let sh = PALETTE_SCROLL.with(|s| s.borrow().clone());
        let row_step_px = ROW_HEIGHT;
        let cur_off_y = sh.offset().y.to_f64() as f32;
        let top_row = (-cur_off_y / row_step_px).floor().max(0.0) as usize;
        let visible_rows = MAX_VISIBLE_ROWS.min(total.max(1));
        let new_off_y: Option<f32> = if cur_sel < top_row {
            Some(-(cur_sel as f32) * row_step_px)
        } else if cur_sel >= top_row + visible_rows {
            Some(-((cur_sel + 1 - visible_rows) as f32) * row_step_px)
        } else {
            None
        };
        if let Some(y) = new_off_y {
            sh.set_offset(point(px(0.), px(y)));
        }
    }

    let bg_elevated = p.c(&p.bg_elevated);
    let bg_input = p.c(&p.bg_input);
    let bg_hover = p.c(&p.bg_hover);
    let bg_active = p.c(&p.bg_active);
    let border_subtle = p.c(&p.border_subtle);
    let border_strong = p.c(&p.border_strong);
    let text_primary = p.c(&p.text_primary);
    let text_secondary = p.c(&p.text_secondary);
    let text_muted = p.c(&p.text_muted);
    let text_faint = p.c(&p.text_faint);
    let accent = p.c(&p.accent);

    // Filter pills (icon-only, 6 kind icons + optional All reset via active icon click).
    let mut filter_bar = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(2.))
        .flex_shrink_0();

    for k in 0..6usize {
        let kind = PaletteItemKind::from_index(k);
        let active = kind_filter == Some(k);
        let fg = if active { accent } else { text_faint };
        let bg = if active { p.c(&p.accent_soft) } else { bg_elevated };
        let bg_hover = bg_hover;
        filter_bar = filter_bar.child(
            div()
                .id(SharedString::from(format!("palette-kind-filter-{}", k)))
                .w(px(24.))
                .h(px(24.))
                .rounded(px(4.))
                .flex()
                .items_center()
                .justify_center()
                .bg(bg)
                .cursor_pointer()
                .hover(move |s| s.bg(bg_hover))
                .tooltip(crate::i18n_gpui::tr_tooltip(kind.tooltip_key()))
                .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                .on_click(cx.listener(move |_this, _ev, _w, cx| {
                    KIND_FILTER.with(|kf| {
                        let next = if kf.get() == Some(k) { None } else { Some(k) };
                        kf.set(next);
                    });
                    SELECTED_IDX.with(|s| s.set(0));
                    PALETTE_SCROLL.with(|s| s.borrow().set_offset(point(px(0.), px(0.))));
                    cx.notify();
                }))
                .child(icon(kind.icon_name(), 12., fg)),
        );
    }

    // Search input row: 44px height, clean 1px border, no heavy inner input chrome.
    let input_inner = PaletteInputHost {
        input: query_input.clone(),
        bg_input,
        text_primary,
        text_muted,
    };

    let search_row = div()
        .id("palette-search-row")
        .w_full()
        .h(px(INPUT_HEIGHT))
        .px(px(12.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(10.))
        .bg(bg_input)
        .border_b_1()
        .border_color(border_subtle)
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_row()
                .items_center()
                .child(input_inner),
        )
        .child(filter_bar);

    // Results list: fixed 32px rows, virtualized to the visible window (+ overscan) inside a
    // full-height spacer. Every ranked item remains reachable by keyboard and offset scrolling.
    let list_height = (total.min(MAX_VISIBLE_ROWS).max(1) as f32) * ROW_HEIGHT + 8.0;
    let palette_scroll_handle = PALETTE_SCROLL.with(|s| s.borrow().clone());
    let viewport_h = f32::from(palette_scroll_handle.bounds().size.height);
    let effective_vp_h = if viewport_h > 1.0 { viewport_h } else { list_height - 8.0 };
    let cur_off_y = (-f32::from(palette_scroll_handle.offset().y)).max(0.0);
    let vtl = crate::components::trace_panel::trace_list_virtual::visible_range;
    let (win_start, win_end) = vtl(cur_off_y, effective_vp_h, ROW_HEIGHT, total, 8);
    #[cfg(test)]
    {
        PALETTE_LAST_RENDERED_ROWS.with(|c| c.set(win_end.saturating_sub(win_start)));
        PALETTE_LAST_TOTAL.with(|c| c.set(total));
    }

    let results_inner = div()
        .w_full()
        .h(px((total.max(1) as f32) * ROW_HEIGHT))
        .relative();

    let results_scroll = div()
        .id("palette-results-scroll")
        .debug_selector(|| "palette-results-viewport".to_string())
        .w_full()
        .h(px(list_height))
        .overflow_y_scroll()
        .overflow_x_hidden()
        .track_scroll(&palette_scroll_handle)
        .on_scroll(|_ev, _w, cx| cx.stop_propagation());

    let results = if total == 0 {
        results_scroll.child(
            div()
                .w_full()
                .h(px(ROW_HEIGHT * 1.5))
                .flex()
                .items_center()
                .justify_center()
                .text_size(px(12.))
                .text_color(text_muted)
                .child(crate::i18n::tr("palette.empty")),
        )
    } else {
        let mut spacer = results_inner.p(px(0.));
        for display_idx in win_start..win_end {
            let (item_idx, positions) = &ranked[display_idx];
            let item = &items[*item_idx];
            let selected = display_idx == cur_sel;
            let row_bg = if selected { bg_active } else { bg_elevated };
            let label_color = if selected { text_primary } else { text_secondary };
            let icon_color = if selected { accent } else { text_muted };
            let label_str = item.label.clone();
            let hint_str = item.hint.clone();
            let item_clone = item.clone();
            let kind_icon = item.kind.icon_name();

            // Highlight matched characters in accent + semibold.
            let ranges = highlight_ranges_for_chars(&label_str, positions);
            let highlights: Vec<(Range<usize>, HighlightStyle)> = ranges
                .into_iter()
                .map(|r| {
                    (
                        r,
                        HighlightStyle {
                            color: Some(accent),
                            font_weight: Some(FontWeight::SEMIBOLD),
                            ..Default::default()
                        },
                    )
                })
                .collect();

            // Left selected indicator: 2px accent bar via border-left on a wrapper or thin rail div.
            let row = div()
                .id(SharedString::from(format!("palette-row-{}", display_idx)))
                .w_full()
                .h(px(ROW_HEIGHT))
                .debug_selector(move || format!("palette-row-bounds-{}", display_idx))
                .flex_shrink_0()
                .px(px(8.))
                .rounded(px(5.))
                .bg(row_bg)
                .flex()
                .flex_row()
                .items_center()
                .gap(px(9.))
                .cursor_pointer()
                .hover(move |s| s.bg(bg_hover))
                .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                .on_click(cx.listener(move |_this, _ev, _w, cx| {
                    enqueue_choice(item_clone.clone(), cx);
                }))
                .child(
                    div()
                        .w(px(3.))
                        .h(px(14.))
                        .rounded(px(1.5))
                        .bg(if selected { accent } else { with_alpha(accent, 0.0) })
                        .flex_shrink_0(),
                )
                .child(icon(kind_icon, 14., icon_color))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_size(px(12.5))
                        .font_weight(if selected { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                        .text_color(label_color)
                        .child(StyledText::new(label_str).with_highlights(highlights)),
                )
                .when(!hint_str.is_empty(), |d| {
                    d.child(
                        div()
                            .flex_shrink_0()
                            .max_w(px(260.))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_ellipsis()
                            .text_size(px(11.))
                            .text_color(text_faint)
                            .child(hint_str),
                    )
                })
                .child(icon("corner-down-left", 11., if selected { accent } else { with_alpha(accent, 0.0) }));

            spacer = spacer.child(row);
        }
        results_scroll.p(px(4.)).child(spacer)
    };

    let kbd_chip = |text: &str| {
        div()
            .h(px(17.))
            .px(px(4.))
            .rounded(px(3.))
            .bg(bg_input)
            .border_1()
            .border_color(border_subtle)
            .flex()
            .items_center()
            .justify_center()
            .text_size(px(10.))
            .text_color(text_secondary)
            .child(text.to_string())
    };

    let footer = div()
        .w_full()
        .h(px(26.))
        .px(px(12.))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .border_t_1()
        .border_color(border_subtle)
        .child(
            div()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .child(kbd_chip("Up/Down"))
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(text_faint)
                                .child(crate::i18n::tr("palette.select")),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap(px(4.))
                        .child(kbd_chip("Enter"))
                        .child(icon("corner-down-left", 10., text_faint)),
                )
                .child(kbd_chip("Esc")),
        )
        .child(
            div()
                .text_size(px(10.))
                .text_color(text_faint)
                .child(format!("{}/{}", total, items.len())),
        );

    let _input_fh = query_input.read(cx).focus_handle(cx).clone();

    let card = div()
        .id("command-palette-card").debug_selector(|| "command-palette-card".to_string())
        .w(px(PALETTE_WIDTH))
        .max_w(relative(0.92))
        .max_h(relative(0.84))
        .rounded(px(8.))
        .bg(bg_elevated)
        .border_1()
        .border_color(border_strong)
        .shadow_lg()
        .flex()
        .flex_col()
        .overflow_hidden()
        
        .capture_action(cx.listener({
            let items: Arc<Vec<PaletteItem>> = palette_items_arc(items);
            move |this, _: &MoveDown, _window, cx| {
                cx.stop_propagation();
                let q = LAST_QUERY_SNAPSHOT.with(|q| q.borrow().clone());
                let kf = KIND_FILTER.with(|k| k.get());
                let n = rank_items_cached(&items, &q, kf).len();
                if n > 0 {
                    let cur = SELECTED_IDX.with(|s| s.get()).min(n - 1);
                    let next = (cur + 1) % n;
                    SELECTED_IDX.with(|s| s.set(next));

                    cx.notify();
                }
                let _ = this;
            }
        }))
        .capture_action(cx.listener({
            let items: Arc<Vec<PaletteItem>> = palette_items_arc(items);
            move |this, _: &MoveUp, _window, cx| {
                cx.stop_propagation();
                let q = LAST_QUERY_SNAPSHOT.with(|q| q.borrow().clone());
                let kf = KIND_FILTER.with(|k| k.get());
                let n = rank_items_cached(&items, &q, kf).len();
                if n > 0 {
                    let cur = SELECTED_IDX.with(|s| s.get()).min(n - 1);
                    let next = (cur + n - 1) % n;
                    SELECTED_IDX.with(|s| s.set(next));

                    cx.notify();
                }
                let _ = this;
            }
        }))
        .capture_action(cx.listener({
            let items: Arc<Vec<PaletteItem>> = palette_items_arc(items);
            move |_this, _: &Enter, _window, cx| {
                let q = LAST_QUERY_SNAPSHOT.with(|q| q.borrow().clone());
                let kf = KIND_FILTER.with(|k| k.get());
                let ranked_now = rank_items_cached(&items, &q, kf);
                let cur = SELECTED_IDX.with(|s| s.get()).min(ranked_now.len().saturating_sub(1));
                if let Some(chosen) = ranked_now.get(cur).and_then(|(item_idx, _)| items.get(*item_idx)).cloned() {
                    enqueue_choice(chosen, cx);
                } else {
                    set_command_palette_open(false);
                    cx.notify();
                }
                cx.stop_propagation();
            }
        }))
        .capture_action(cx.listener(|_this, _: &Escape, _window, cx| {
            if KIND_FILTER.with(|k| k.get()).is_some() {
                KIND_FILTER.with(|k| k.set(None));
                SELECTED_IDX.with(|s| s.set(0));
            } else {
                set_command_palette_open(false);
            }
            cx.stop_propagation();
            cx.notify();
        }))
        .capture_key_down(cx.listener({
            let items: Arc<Vec<PaletteItem>> = palette_items_arc(items);
            move |_this, ev: &gpui_kit::KeyDownEvent, _w, cx| {
                let ks = &ev.keystroke;
                // Support VS Code / Emacs-style Ctrl+n / Ctrl+p and PageUp/PageDown.
                let is_ctrl_n = ks.modifiers.control && !ks.modifiers.platform && !ks.modifiers.alt && ks.key.as_str() == "n";
                let is_ctrl_p = ks.modifiers.control && !ks.modifiers.platform && !ks.modifiers.alt && ks.key.as_str() == "p";
                if is_ctrl_n || ks.key.as_str() == "pagedown" {
                    cx.stop_propagation();
                    let q = LAST_QUERY_SNAPSHOT.with(|q| q.borrow().clone());
                    let kf = KIND_FILTER.with(|k| k.get());
                    let n = rank_items_cached(&items, &q, kf).len();
                    if n > 0 {
                        let step = if is_ctrl_n { 1 } else { 8 };
                        let cur = SELECTED_IDX.with(|s| s.get()).min(n - 1);
                        let next = cur.saturating_add(step).min(n - 1);
                        SELECTED_IDX.with(|s| s.set(next));
    
                        cx.notify();
                    }
                } else if is_ctrl_p || ks.key.as_str() == "pageup" {
                    cx.stop_propagation();
                    let q = LAST_QUERY_SNAPSHOT.with(|q| q.borrow().clone());
                    let kf = KIND_FILTER.with(|k| k.get());
                    let n = rank_items_cached(&items, &q, kf).len();
                    if n > 0 {
                        let step = if is_ctrl_p { 1 } else { 8 };
                        let cur = SELECTED_IDX.with(|s| s.get()).min(n - 1);
                        let next = cur.saturating_sub(step);
                        SELECTED_IDX.with(|s| s.set(next));
    
                        cx.notify();
                    }
                }
            }
        }))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
        .child(search_row)
        .child(results)
        .child(footer);

    // VS Code / pi-gui placement: horizontally centered, `min(14vh, 120px)` from top.
    // Use `mt` on a flex container aligned to top-center with ~12% top margin via top offset.
    let mut scrim = p.c(&p.bg_window);
    scrim.a = 0.42;

    deferred(
        div()
            .id("command-palette-backdrop")
            .occlude()
            .on_scroll(|_ev, _window, cx: &mut App| cx.stop_propagation())
            .absolute()
            .inset_0()
            .bg(scrim)
            .flex()
            .flex_col()
            .items_center()
            .px(px(16.))
            .pt(px(96.))
            .pb(px(24.))
            .on_click(|_ev, _window, cx: &mut App| {
                set_command_palette_open(false);
                cx.refresh_windows();
            })
            .child(card),
    )
    .with_priority(120)
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fuzzy_substring_beats_scattered_and_matches_unicode() {
        let exact = fuzzy_score_token("model", "model.set").unwrap().0;
        let scattered = fuzzy_score_token("model", "m-o-d-e-l picker").unwrap().0;
        assert!(exact < scattered);
        assert!(fuzzy_score_token("pale", "Command palette").is_some());
        assert!(fuzzy_score_token("工作", "切换工作区").is_some());
        assert!(fuzzy_score_token("xyz", "abc").is_none());
        // Positions are ascending and valid char indices
        let (_, pos) = fuzzy_score_token("ct", "compact").unwrap();
        assert!(!pos.is_empty());
        assert!(pos.windows(2).all(|w| w[0] < w[1]));
    }

    #[test]
    fn ranked_items_filter_by_kind_and_query() {
        let items = vec![
            PaletteItem { id: "a".into(), label: "Open Settings".into(), hint: "Ctrl+,".into(), kind: PaletteItemKind::Action, payload: "open_settings".into() },
            PaletteItem { id: "m".into(), label: "gpt-5".into(), hint: "current".into(), kind: PaletteItemKind::Model, payload: "gpt-5".into() },
        ];
        let r1 = rank_items(&items, "set", None);
        assert_eq!(r1.len(), 1);
        assert_eq!(r1[0].0, 0);
        let r2 = rank_items(&items, "", Some(PaletteItemKind::Model.index()));
        assert_eq!(r2.len(), 1);
        assert_eq!(r2[0].0, 1);
    }

    #[test]
    fn command_palette_includes_import_session_action() {
        crate::i18n::set_locale("en");
        let label = crate::i18n::tr("palette.action.import_session");
        assert_eq!(label, "Import Session...");
        let items = vec![
            PaletteItem {
                id: "action:import_session".into(),
                label: label.into(),
                hint: "Session".into(),
                kind: PaletteItemKind::Action,
                payload: "import_session".into(),
            },
            PaletteItem {
                id: "action:new_session".into(),
                label: crate::i18n::tr("palette.action.new_session").into(),
                hint: "Ctrl+N".into(),
                kind: PaletteItemKind::Action,
                payload: "new_session".into(),
            },
        ];
        let ranked = rank_items(&items, "import", Some(PaletteItemKind::Action.index()));
        assert_eq!(ranked.len(), 1);
        assert_eq!(items[ranked[0].0].payload, "import_session");
    }

    #[test]
    fn fuzzy_score_token_handles_unicode_case_length_changes_without_panic() {
        // Turkish İ (U+0130: 1->2 chars, 2->3 bytes), Kelvin K (3->1 bytes), Ⱦ (2->3 bytes)
        for (query, text) in [
            ("istanbul", "İstanbul Session"),
            ("i\u{307}st", "İstanbul Session"),
            ("sess", "İstanbul Session"),
            ("kelvin", "Kelvin Scale"),
            ("scale", "Kelvin Scale"),
            ("ⱦest", "Ⱦest Command"),
            ("est", "Ⱦest Command"),
            ("cmd", "İstanbul K Ⱦ Command"),
        ] {
            let res = fuzzy_score_token(query, text);
            assert!(res.is_some(), "expected match for query={query:?} in text={text:?}");
            let (_score, positions) = res.unwrap();
            let char_len = text.chars().count();
            assert!(!positions.is_empty());
            for pos in positions {
                assert!(pos < char_len, "char index {pos} out of bounds for {text:?} (len={char_len})");
            }
        }
    }
}

pub fn clear_palette_kind_filter(cx: &mut gpui_kit::Context<crate::state::PrimeAgentApp>) {
    KIND_FILTER.with(|k| k.set(None));
    SELECTED_IDX.with(|s| s.set(0));
    cx.notify();
}

#[cfg(all(test, feature = "test-support"))]
mod palette_perf_tests {
    use super::*;
    use gpui_kit::{Render, TestAppContext};

    struct PaletteTestHost {
        app_entity: Entity<PrimeAgentApp>,
        input: Entity<InputState>,
        items: Arc<Vec<PaletteItem>>,
        p: ThemePalette,
    }

    impl Render for PaletteTestHost {
        fn render(&mut self, _w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            let el = self.app_entity.update(cx, |_, acx| {
                render_command_palette(&self.input, &self.items, palette_selected_index(), &self.p, acx)
            });
            div().w(px(900.)).h(px(700.)).child(el)
        }
    }

    #[gpui_kit::test]
    fn command_palette_virtualized_large_items_keyboard_and_enter(cx: &mut TestAppContext) {
        cx.update(|app_cx| {
            crate::load_fonts_for_test(app_cx);
            crate::register_test_assets(app_cx);
            gpui_kit::init(app_cx);
            crate::bind_global_keys(app_cx);
            if !app_cx.has_global::<crate::ThemeRegistry>() {
                let themes: Vec<crate::theme::ThemePalette> = crate::bundled_assets_vec()
                    .iter()
                    .filter(|(k, _)| k.contains("themes/") && k.ends_with(".json"))
                    .filter_map(|(_, v)| serde_json::from_str(v).ok())
                    .collect();
                app_cx.set_global(crate::ThemeRegistry(themes));
            }
        });
        set_command_palette_open(true);
        PENDING_PALETTE_CHOICE.with(|p| *p.borrow_mut() = None);
        SELECTED_IDX.with(|s| s.set(0));
        LAST_EXTERNAL_IDX.with(|s| s.set(0));
        KIND_FILTER.with(|k| k.set(None));
        LAST_QUERY_SNAPSHOT.with(|q| *q.borrow_mut() = String::new());
        PALETTE_RANK_CACHE.with(|c| *c.borrow_mut() = None);
        PALETTE_ITEMS_ARC_CACHE.with(|c| *c.borrow_mut() = None);
        PALETTE_SCROLL.with(|s| s.borrow().set_offset(point(px(0.), px(0.))));

        let items: Arc<Vec<PaletteItem>> = Arc::new((0..400)
            .map(|i| PaletteItem {
                id: format!("cmd-{}", i),
                label: format!("Command item {}", i),
                hint: String::new(),
                kind: PaletteItemKind::Action,
                payload: format!("payload-{}", i),
            })
            .collect());
        let p = cx.update(|acx| crate::ThemeRegistry::preset_list(acx).into_iter().next().unwrap());
        let input_slot: std::rc::Rc<RefCell<Option<Entity<InputState>>>> = Default::default();

        let (_host, wcx) = cx.add_window_view({
            let items = items.clone();
            let p = p.clone();
            let input_slot = input_slot.clone();
            move |w, cx_app| {
                let app_entity = cx_app.new(|acx| PrimeAgentApp::new(w, acx));
                crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
                let input = cx_app.new(|c| InputState::new(w, c));
                *input_slot.borrow_mut() = Some(input.clone());
                PaletteTestHost { app_entity, input, items: items.clone(), p: p.clone() }
            }
        });
        wcx.simulate_resize(gpui_kit::size(px(900.), px(700.)));
        for _ in 0..4 {
            wcx.update(|w, acx| crate::test_redraw(w, acx));
            wcx.run_until_parked();
        }

        let initial_total = PALETTE_LAST_TOTAL.with(|c| c.get());
        let rendered_initial = PALETTE_LAST_RENDERED_ROWS.with(|c| c.get());
        assert_eq!(initial_total, 400, "expected 400 ranked items, got {}", initial_total);
        assert!(rendered_initial > 0 && rendered_initial <= 30, "400 commands must render <=30 rows initially, got {}", rendered_initial);
        assert!(wcx.debug_bounds("palette-row-bounds-0").is_some());
        assert!(wcx.debug_bounds("palette-row-bounds-399").is_none());

        let input_ent = input_slot.borrow().clone().unwrap();
        let fh = input_ent.read_with(wcx, |st, acx| st.focus_handle(acx));
        wcx.update(|w, acx| fh.focus(w, acx));
        for _ in 0..3 {
            wcx.update(|w, acx| crate::test_redraw(w, acx));
            wcx.run_until_parked();
        }

        // Press Down 165 times via direct MoveDown action dispatch (same action Input dispatches for Down).
        for _ in 0..165 {
            wcx.update(|w, acx| {
                fh.dispatch_action(&MoveDown, w, acx);
            });
        }
        wcx.run_until_parked();
        for _ in 0..4 {
            wcx.update(|w, acx| crate::test_redraw(w, acx));
            wcx.run_until_parked();
        }
        let sel = palette_selected_index();
        assert_eq!(sel, 165, "165 MoveDown actions must select index 165");
        assert!(wcx.debug_bounds("palette-row-bounds-165").is_some(), "row 165 must be rendered in window");
        assert!(wcx.debug_bounds("palette-row-bounds-0").is_none(), "row 0 scrolled out of virtual window");
        let rendered_mid = PALETTE_LAST_RENDERED_ROWS.with(|c| c.get());
        assert!(rendered_mid <= 40, "window stays bounded at index 165, got {}", rendered_mid);

        // Wrap-around Up from 0 to 399 and PageDown/ctrl+n already covered by MoveDown path; now dispatch Enter action.
        wcx.update(|w, acx| {
            fh.dispatch_action(&Enter { secondary: false, shift: false }, w, acx);
        });
        wcx.run_until_parked();
        let choice = take_pending_palette_choice();
        assert!(choice.is_some(), "Enter action must enqueue the selected palette item");
        assert_eq!(choice.unwrap().payload, "payload-165");

        set_command_palette_open(false);
    }

    #[gpui_kit::test]
    fn command_palette_import_session_builtin_and_dispatch(cx: &mut TestAppContext) {
        cx.update(|app_cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(app_cx);
            crate::register_test_assets(app_cx);
            gpui_kit::init(app_cx);
            crate::bind_global_keys(app_cx);
            crate::i18n::set_locale("en");
            let _ = crate::components::session_manager_modal::drain_session_mgmt_actions();
        });
        let (app_entity, wcx) = cx.add_window_view(|w, c| PrimeAgentApp::new(w, c));
        app_entity.update(wcx, |app, c| {
            let items = builtin_palette_items(app, &[]);
            let import_item = items
                .iter()
                .find(|it| it.id == "action:import_session")
                .expect("builtin_palette_items must include action:import_session")
                .clone();
            assert_eq!(import_item.payload, "import_session");
            assert_eq!(import_item.label, "Import Session...");
            assert_eq!(import_item.kind, PaletteItemKind::Action);

            PENDING_PALETTE_CHOICE.with(|p| *p.borrow_mut() = Some(import_item));
            crate::ui_orchestrator::tick_ui_orchestrator(app, c);
        });
        let actions = crate::components::session_manager_modal::drain_session_mgmt_actions();
        assert_eq!(
            actions,
            vec![crate::components::session_manager_modal::SessionMgmtAction::ImportPrompt]
        );
    }
}
