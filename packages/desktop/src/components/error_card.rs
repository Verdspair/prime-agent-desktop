//! Dedicated, unified Error Card (`Block::ErrorCard`) for the Desktop GPUI app.
//!
//! Single source of truth for:
//! - TUI-parity error normalization (ANSI stripping, CRLF normalization, stack-trace summarization,
//!   collapsible multi-line detection, inline `/login` recovery formatting).
//! - Converting assistant `stopReason` / `errorMessage` and daemon/local notices into `Block::ErrorCard`
//!   or `MessageBlock::ErrorCard` so live streaming and session history replay never diverge.
//! - Rendering a compact, theme-aware, collapsible card with copy feedback and contextual Settings/Login recovery.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use gpui_kit::base::TestTextExt;
use gpui_kit::{div, prelude::*, px, AnyElement, Context, FontWeight, MouseButton, SharedString};

use crate::components::chat_interaction::{
    copy_block_button_scoped, extract_leaf_id_from_block_key, selectable_text_block,
};
use crate::components::scroll_scope::{scroll_id_2, ScopedScrollableElement};
use crate::icons::icon;
use crate::mock::Block;
use crate::protocol::MessageBlock;
use crate::state::PrimeAgentApp;
use crate::theme::{ThemePalette, RADIUS_MD};

pub const LOGIN_RECOVERY_MESSAGE: &str = "Run /login to update credentials.";
const LOGIN_RECOVERY_SUFFIX: &str = "\n\nRun /login to update credentials.";
const MAX_ERROR_OPEN_ENTRIES: usize = 512;
const SCROLL_THRESHOLD_LINES: usize = 24;
const MAX_RENDERED_DETAIL_LINES: usize = 400;

thread_local! {
    /// Bounded per-card explicit expand/collapse overrides keyed by session-scoped `block_ui_state_key`.
    /// Default (when absent) falls back to `global_expanded` (normally `false`, matching TUI).
    static ERROR_CARD_OPEN: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
}

// ============================================================================
// Pure error parsing, normalization, and TUI-parity constructors
// ============================================================================

/// Strip ANSI CSI (`\x1b[...`), OSC (`\x1b]...BEL|ST`), and 2-byte ESC sequences without external crates.
pub fn strip_ansi_codes(input: &str) -> String {
    if !input.as_bytes().contains(&0x1b) {
        return input.to_string();
    }
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut seg_start = 0usize;

    while i < len {
        if bytes[i] != 0x1b {
            i += 1;
            continue;
        }
        if seg_start < i {
            out.push_str(&input[seg_start..i]);
        }
        i += 1; // skip ESC
        if i >= len {
            seg_start = i;
            break;
        }
        match bytes[i] {
            // CSI: ESC [ params intermediate final
            b'[' => {
                i += 1;
                while i < len && (0x20..=0x3f).contains(&bytes[i]) {
                    i += 1;
                }
                if i < len && (0x40..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
            }
            // OSC: ESC ] ... (BEL | ESC \)
            b']' => {
                i += 1;
                while i < len {
                    if bytes[i] == 0x07 {
                        i += 1;
                        break;
                    }
                    if bytes[i] == 0x1b && i + 1 < len && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            // DCS / SOS / PM / APC string terminated by ST (ESC \)
            b'P' | b'X' | b'^' | b'_' => {
                i += 1;
                while i < len {
                    if bytes[i] == 0x1b && i + 1 < len && bytes[i + 1] == b'\\' {
                        i += 2;
                        break;
                    }
                    i += 1;
                }
            }
            // Charset designation / nF sequences: ESC ( X, ESC ) X, etc.
            0x20..=0x2f => {
                i += 1;
                while i < len && (0x20..=0x2f).contains(&bytes[i]) {
                    i += 1;
                }
                if i < len && (0x30..=0x7e).contains(&bytes[i]) {
                    i += 1;
                }
            }
            // Standard 2-byte ESC sequence
            0x30..=0x7e => {
                i += 1;
            }
            _ => {}
        }
        seg_start = i;
    }

    if seg_start < len {
        out.push_str(&input[seg_start..]);
    }
    out
}

/// Normalize error text: strip ANSI escape sequences, convert `\r\n` and `\r` to `\n`, trim trailing whitespace.
pub fn normalize_error_details(text: &str) -> String {
    strip_ansi_codes(text)
        .replace("\r\n", "\n")
        .replace('\r', "\n")
        .trim_end()
        .to_string()
}

fn starts_stack_context(trimmed: &str) -> bool {
    trimmed.starts_with("Traceback ")
        || (trimmed.starts_with("File ") && trimmed.contains(", line "))
        || (trimmed.starts_with("Cell In[") && trimmed.contains(", line "))
        || trimmed.starts_with("---->")
}

fn is_stack_context_line(raw: &str, trimmed: &str) -> bool {
    starts_stack_context(trimmed) || raw.starts_with(' ') || raw.starts_with('\t')
}

/// Extract a concise single-line summary matching TUI `summarizeErrorDetails`.
/// For Python/IPython tracebacks, walks backwards for the final non-context exception line.
pub fn summarize_error_details(text: &str) -> String {
    let normalized = normalize_error_details(text);
    let lines: Vec<(&str, &str)> = normalized
        .split('\n')
        .map(|raw| (raw, raw.trim()))
        .filter(|(_, trimmed)| !trimmed.is_empty())
        .collect();
    if lines.is_empty() {
        return "Error".to_string();
    }
    if lines.len() > 1 && starts_stack_context(lines[0].1) {
        for &(raw, trimmed) in lines.iter().rev() {
            if !is_stack_context_line(raw, trimmed) {
                return trimmed.to_string();
            }
        }
        return "Error".to_string();
    }
    lines[0].1.to_string()
}

/// Whether the normalized error text spans more than one line (exact TUI `shouldCollapseErrorDetails` parity).
pub fn should_collapse_error_details(text: &str) -> bool {
    normalize_error_details(text).split('\n').count() > 1
}

/// Exact TUI `formatInlineLoginRecoveryMessage` parity:
/// If normalized message ends with `"\n\nRun /login to update credentials."` and the base message
/// before that suffix is non-empty and single-line, format it inline without collapsing.
pub fn format_inline_login_recovery(message: &str) -> Option<String> {
    let normalized = normalize_error_details(message);
    let prefix = normalized.strip_suffix(LOGIN_RECOVERY_SUFFIX)?;
    let base = prefix.trim_end();
    if base.is_empty() || should_collapse_error_details(base) {
        return None;
    }
    Some(format!("{} · {}", base, LOGIN_RECOVERY_MESSAGE))
}

fn contains_ascii_word(haystack_lower: &str, needle: &str) -> bool {
    let bytes = haystack_lower.as_bytes();
    let nlen = needle.len();
    if nlen == 0 || bytes.len() < nlen {
        return false;
    }
    let mut start = 0usize;
    while let Some(pos) = haystack_lower[start..].find(needle) {
        let abs = start + pos;
        let left_ok = abs == 0 || !bytes[abs - 1].is_ascii_alphanumeric();
        let right_idx = abs + nlen;
        let right_ok = right_idx >= bytes.len() || !bytes[right_idx].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = abs + 1;
    }
    false
}

/// Detect whether an error text carries `/login` recovery guidance or looks like an authentication error
/// (aligned with `packages/coding-agent/src/core/auth-guidance.ts`).
pub fn is_login_recovery_error(text: &str) -> bool {
    let normalized = normalize_error_details(text);
    if normalized.is_empty() {
        return false;
    }
    if normalized.contains(LOGIN_RECOVERY_MESSAGE) {
        return true;
    }
    let lower = normalized.to_ascii_lowercase();
    if lower.contains("/login") {
        let mut idx = 0usize;
        while let Some(pos) = lower[idx..].find("/login") {
            let abs = idx + pos;
            let after = abs + "/login".len();
            let boundary_after = after >= lower.len() || !lower.as_bytes()[after].is_ascii_alphanumeric();
            if boundary_after {
                return true;
            }
            idx = abs + 1;
        }
    }
    if contains_ascii_word(&lower, "401") || contains_ascii_word(&lower, "403") {
        return true;
    }
    const AUTH_PHRASES: &[&str] = &[
        "unauthorized",
        "forbidden",
        "invalid api key",
        "invalid_api_key",
        "invalid-api-key",
        "invalidapikey",
        "authentication failed",
        "invalid authentication",
        "missing authentication",
        "expired token",
        "invalid token",
        "token expired",
        "access denied",
        "permission denied",
        "no api key found",
        "no models available",
    ];
    if AUTH_PHRASES.iter().any(|p| lower.contains(p)) {
        return true;
    }
    // Also catch "api key ... invalid" (matches TUI `/api key.*invalid/i`).
    if let Some(pos) = lower.find("api key") {
        if lower[pos + 7..].contains("invalid") {
            return true;
        }
    }
    false
}

/// Normalized display model derived from `Block::ErrorCard` fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ErrorCardDisplay {
    pub kind: String,
    pub title: String,
    pub summary: String,
    pub full_text: String,
    pub copy_text: String,
    pub collapsible: bool,
    pub has_login_recovery: bool,
    pub line_count: usize,
}

fn default_title_for_kind(kind: &str, has_login: bool) -> &'static str {
    match kind {
        "aborted" => "Aborted",
        "warning" => "Warning",
        _ => {
            if has_login {
                "Auth required"
            } else {
                "Error"
            }
        }
    }
}

/// Derive a consistent, normalized display model for any `ErrorCard` payload.
pub fn prepare_error_card_display(kind: &str, title: &str, message: &str, detail: &str) -> ErrorCardDisplay {
    let norm_kind = match kind.trim().to_ascii_lowercase().as_str() {
        "aborted" => "aborted".to_string(),
        "warning" | "warn" => "warning".to_string(),
        _ => "error".to_string(),
    };
    let norm_msg = normalize_error_details(message);
    let norm_detail = normalize_error_details(detail);
    let raw_full = if !norm_detail.is_empty() {
        norm_detail
    } else {
        norm_msg.clone()
    };

    let inline_login = format_inline_login_recovery(&raw_full);
    let has_login_recovery = inline_login.is_some() || is_login_recovery_error(&raw_full);

    let (summary, full_text, collapsible) = if let Some(inline) = inline_login {
        (inline.clone(), inline, false)
    } else if should_collapse_error_details(&raw_full) {
        let sum = if !norm_msg.is_empty()
            && !should_collapse_error_details(&norm_msg)
            && norm_msg != raw_full
        {
            norm_msg
        } else {
            summarize_error_details(&raw_full)
        };
        (sum, raw_full, true)
    } else {
        let single = if raw_full.is_empty() {
            if norm_kind == "aborted" {
                "Operation aborted".to_string()
            } else {
                "Unknown error".to_string()
            }
        } else {
            raw_full
        };
        (single.clone(), single, false)
    };

    let clean_title = title.trim();
    let final_title = if clean_title.is_empty() {
        default_title_for_kind(&norm_kind, has_login_recovery).to_string()
    } else {
        clean_title.to_string()
    };

    let line_count = if full_text.is_empty() {
        1
    } else {
        full_text.split('\n').count()
    };
    let copy_text = if full_text.is_empty() {
        summary.clone()
    } else {
        full_text.clone()
    };

    ErrorCardDisplay {
        kind: norm_kind,
        title: final_title,
        summary,
        full_text,
        copy_text,
        collapsible,
        has_login_recovery,
        line_count,
    }
}

fn build_error_card_block(kind: &str, title: Option<&str>, raw_message: &str, time: String) -> Block {
    let display = prepare_error_card_display(kind, title.unwrap_or(""), raw_message, "");
    let detail = if display.collapsible {
        display.full_text
    } else {
        String::new()
    };
    Block::ErrorCard {
        kind: display.kind,
        title: display.title,
        message: display.summary,
        detail,
        time,
    }
}

/// Single Source of Truth for converting an assistant message's terminal error/abort state into `Block::ErrorCard`.
///
/// Matches TUI `assistant-message.ts` semantics:
/// - `stopReason == "aborted"`: ALWAYS emits an error card (even when partial text, thinking, or tool calls exist).
///   Message is `errorMessage` if non-empty and not `"Request was aborted"`, otherwise `"Operation aborted"`.
/// - `!has_tool_calls && stopReason == "error"`: emits an error card with `errorMessage` or `"Unknown error"`.
/// - `!has_tool_calls && stopReason.is_empty() && !errorMessage.is_empty()`: defensive fallback for legacy payloads.
pub fn error_block_from_assistant_message(
    stop_reason: &str,
    error_message: &str,
    has_tool_calls: bool,
    time: String,
) -> Option<Block> {
    let stop = stop_reason.trim();
    let trimmed_err = error_message.trim();
    if stop == "aborted" {
        let msg = if !trimmed_err.is_empty() && trimmed_err != "Request was aborted" {
            error_message
        } else {
            "Operation aborted"
        };
        return Some(build_error_card_block("aborted", Some("Aborted"), msg, time));
    }
    if !has_tool_calls && stop == "error" {
        let msg = if !trimmed_err.is_empty() {
            error_message
        } else {
            "Unknown error"
        };
        return Some(build_error_card_block("error", None, msg, time));
    }
    if !has_tool_calls && stop.is_empty() && !trimmed_err.is_empty() {
        return Some(build_error_card_block("error", None, error_message, time));
    }
    None
}

/// Wire-compatible `MessageBlock::ErrorCard` equivalent of `error_block_from_assistant_message`.
pub fn message_block_from_assistant_message(
    stop_reason: &str,
    error_message: &str,
    has_tool_calls: bool,
    time: String,
) -> Option<MessageBlock> {
    match error_block_from_assistant_message(stop_reason, error_message, has_tool_calls, time)? {
        Block::ErrorCard { kind, title, message, detail, time } => {
            Some(MessageBlock::ErrorCard { kind, title, message, detail, time })
        }
        _ => None,
    }
}

/// Single Source of Truth for converting error/warning/abort notices into `Block::ErrorCard`.
/// Returns `None` for non-error levels (such as `"info"`) or empty messages.
pub fn error_block_from_notice(
    level: &str,
    title: Option<&str>,
    message: &str,
    time: String,
) -> Option<Block> {
    let norm_level = level.trim().to_ascii_lowercase();
    let kind = match norm_level.as_str() {
        "error" | "err" => "error",
        "warning" | "warn" => "warning",
        "aborted" => "aborted",
        _ => return None,
    };
    let normalized = normalize_error_details(message);
    if normalized.is_empty() {
        return None;
    }
    Some(build_error_card_block(kind, title, &normalized, time))
}

/// Wire-compatible `MessageBlock::ErrorCard` equivalent of `error_block_from_notice`.
pub fn message_block_from_notice(
    level: &str,
    title: Option<&str>,
    message: &str,
    time: String,
) -> Option<MessageBlock> {
    match error_block_from_notice(level, title, message, time)? {
        Block::ErrorCard { kind, title, message, detail, time } => {
            Some(MessageBlock::ErrorCard { kind, title, message, detail, time })
        }
        _ => None,
    }
}

/// Push a `Block::ErrorCard` onto `blocks`, suppressing an adjacent identical duplicate error card
/// (e.g. if live streaming and replay/retry emit the exact same error back-to-back).
pub fn push_error_card_dedup(blocks: &mut Vec<Block>, block: Block) {
    if let Block::ErrorCard {
        ref kind,
        ref title,
        ref message,
        ref detail,
        ..
    } = block
    {
        if let Some(Block::ErrorCard {
            kind: prev_kind,
            title: prev_title,
            message: prev_message,
            detail: prev_detail,
            ..
        }) = blocks.last()
        {
            let cur_disp = prepare_error_card_display(kind, title, message, detail);
            let prev_disp = prepare_error_card_display(prev_kind, prev_title, prev_message, prev_detail);
            if cur_disp.kind == prev_disp.kind && cur_disp.full_text == prev_disp.full_text {
                return;
            }
        }
    }
    blocks.push(block);
}

/// Estimate vertical height in pixels for virtualizer layout (collapsed or expanded).
pub fn estimate_error_card_height(
    kind: &str,
    title: &str,
    message: &str,
    detail: &str,
    expanded: bool,
) -> f32 {
    let display = prepare_error_card_display(kind, title, message, detail);
    let header_h = 34.0;
    if display.collapsible && expanded {
        let vis_lines = display.line_count.min(SCROLL_THRESHOLD_LINES) as f32;
        header_h + (vis_lines * 16.0).min(360.0) + 28.0
    } else {
        let wrapped_lines = ((display.summary.chars().count() as f32) / 76.0).ceil().clamp(1.0, 4.0);
        header_h + wrapped_lines * 18.0 + 14.0
    }
}

// ============================================================================
// Bounded per-card expand/collapse state
// ============================================================================

pub fn error_card_is_expanded(key: &str, global_expanded: bool) -> bool {
    ERROR_CARD_OPEN.with(|m| m.borrow().get(key).copied().unwrap_or(global_expanded))
}

pub fn set_error_card_expanded(key: &str, expanded: bool) {
    ERROR_CARD_OPEN.with(|m| {
        let mut map = m.borrow_mut();
        if map.len() >= MAX_ERROR_OPEN_ENTRIES && !map.contains_key(key) {
            // Bounded eviction: clear oldest/excess entries to guarantee upper bound.
            let drop_count = map.len() / 2;
            let keys: Vec<String> = map.keys().take(drop_count).cloned().collect();
            for k in keys {
                map.remove(&k);
            }
        }
        map.insert(key.to_string(), expanded);
    });
}

pub fn toggle_error_card_expanded(key: &str, global_expanded: bool) -> bool {
    let next = !error_card_is_expanded(key, global_expanded);
    set_error_card_expanded(key, next);
    next
}

/// Remove expand/collapse entries for closed split panes (`leaf_id`s no longer present).
pub fn retain_live_leaves(live_leaves: &HashSet<String>) {
    ERROR_CARD_OPEN.with(|m| {
        m.borrow_mut().retain(|k, _| {
            let leaf = extract_leaf_id_from_block_key(k);
            live_leaves.contains(leaf)
        });
    });
}

#[cfg(test)]
pub fn clear_error_card_state_for_tests() {
    ERROR_CARD_OPEN.with(|m| m.borrow_mut().clear());
}

// ============================================================================
// GPUI Error Card Component
// ============================================================================

#[allow(clippy::too_many_arguments)]
pub fn error_card(
    p: &ThemePalette,
    key: &str,
    session_idx: usize,
    kind: &str,
    title: &str,
    message: &str,
    detail: &str,
    time: &str,
    global_expanded: bool,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let display = prepare_error_card_display(kind, title, message, detail);
    let is_expanded = display.collapsible && error_card_is_expanded(key, global_expanded);

    let (accent, icon_name, tint_alpha) = match display.kind.as_str() {
        "aborted" => (p.c(&p.warning), "square", 0.055),
        "warning" => (p.c(&p.warning), "shield", 0.065),
        _ => (
            p.c(&p.error),
            if display.has_login_recovery { "lock" } else { "x" },
            0.065,
        ),
    };

    let bg_card = p.c(&p.bg_card);
    let bg_hover = p.c(&p.bg_hover);
    let border_tint = accent.alpha(0.30);
    let surface_tint = accent.alpha(tint_alpha);
    let badge_bg = accent.alpha(0.14);
    let text_primary = p.c(&p.text_primary);
    let text_secondary = p.c(&p.text_secondary);
    let text_muted = p.c(&p.text_muted);
    let text_faint = p.c(&p.text_faint);
    let code_bg = p.c(&p.code_bg);
    let border_subtle = p.c(&p.border_subtle);
    let sel_bg = p.c(&p.bg_selected);

    let card_sel = format!("error-card-{}", key);
    let header_sel = format!("error-card-header-{}", key);
    let body_sel = format!("error-card-body-{}", key);
    let header_id = SharedString::from(format!("err-hdr-{}", key));

    let copy_btn_key = format!("err-{}", key);
    let copy_btn = copy_block_button_scoped(&copy_btn_key, &copy_btn_key, &display.copy_text, p, cx);

    let mut header = div()
        .id(header_id)
        .debug_selector(move || header_sel)
        .w_full()
        .min_h(px(32.))
        .min_w_0()
        .px(px(10.))
        .py(px(5.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(7.));

    if display.collapsible {
        let toggle_key = key.to_string();
        header = header
            .cursor_pointer()
            .hover(move |s| s.bg(bg_hover))
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.stop_propagation();
                toggle_error_card_expanded(&toggle_key, global_expanded);
                cx.notify();
            }));
    }

    // Left: semantic icon badge + title + optional time
    header = header
        .child(
            div()
                .w(px(18.))
                .h(px(18.))
                .flex_shrink_0()
                .rounded(px(4.))
                .bg(badge_bg)
                .flex()
                .items_center()
                .justify_center()
                .child(icon(icon_name, 10.5, accent)),
        )
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(11.5))
                .line_height(px(16.))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(accent)
                .child(display.title.clone())
                .test_text(display.title.clone()),
        );

    if !time.trim().is_empty() {
        header = header.child(
            div()
                .flex_shrink_0()
                .text_size(px(10.))
                .line_height(px(14.))
                .text_color(text_faint)
                .child(time.trim().to_string()),
        );
    }

    header = header.child(div().flex_1().min_w_0());

    // Contextual Settings / Login recovery action when auth guidance is detected
    if display.has_login_recovery {
        let login_sel = format!("error-card-login-{}", key);
        let login_id = SharedString::from(format!("err-login-{}", key));
        let login_bg = accent.alpha(0.12);
        let login_hover = accent.alpha(0.22);
        let login_border = accent.alpha(0.34);
        header = header.child(
            div()
                .id(login_id)
                .debug_selector(move || login_sel)
                .h(px(20.))
                .px(px(7.))
                .flex_shrink_0()
                .rounded(px(4.))
                .bg(login_bg)
                .border_1()
                .border_color(login_border)
                .hover(move |s| s.bg(login_hover))
                .cursor_pointer()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(|this, _, _, cx| {
                    cx.stop_propagation();
                    this.settings_open = true;
                    this.settings.open_tab = 2;
                    cx.notify();
                }))
                .child(icon("sliders", 10., accent))
                .child(
                    div()
                        .text_size(px(10.5))
                        .line_height(px(14.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(accent)
                        .whitespace_nowrap()
                        .child("Settings / Login"),
                ),
        );
    }

    header = header.child(copy_btn);

    if display.collapsible {
        let toggle_sel = format!("error-card-toggle-{}", key);
        let toggle_id = SharedString::from(format!("err-toggle-{}", key));
        let toggle_key = key.to_string();
        let chevron = if is_expanded { "chevron-down" } else { "chevron-right" };
        let hint_label = if is_expanded {
            "Hide details".to_string()
        } else {
            format!("{} lines", display.line_count)
        };
        header = header.child(
            div()
                .id(toggle_id)
                .debug_selector(move || toggle_sel)
                .h(px(20.))
                .px(px(6.))
                .flex_shrink_0()
                .rounded(px(4.))
                .hover(move |s| s.bg(bg_hover))
                .cursor_pointer()
                .flex()
                .flex_row()
                .items_center()
                .gap(px(4.))
                .on_mouse_down(MouseButton::Left, |_, _, cx| {
                    cx.stop_propagation();
                })
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.stop_propagation();
                    toggle_error_card_expanded(&toggle_key, global_expanded);
                    cx.notify();
                }))
                .child(
                    div()
                        .text_size(px(10.))
                        .line_height(px(14.))
                        .text_color(text_muted)
                        .whitespace_nowrap()
                        .child(hint_label),
                )
                .child(icon(chevron, 11.5, text_muted)),
        );
    }

    // Body section: full single-line text, collapsed 1-line summary, or expanded detail container
    let body: AnyElement = if display.collapsible && is_expanded {
        let selectable = selectable_text_block(
            &display.full_text,
            key,
            session_idx,
            true,
            11.0,
            16.0,
            text_secondary,
            sel_bg,
            MAX_RENDERED_DETAIL_LINES,
        );
        let detail_box = div()
            .w_full()
            .min_w_0()
            .overflow_x_hidden()
            .px(px(9.))
            .py(px(7.))
            .rounded(px(4.))
            .bg(code_bg)
            .border_1()
            .border_color(border_subtle)
            .child(selectable);

        let wrapped_detail: AnyElement = if display.line_count > SCROLL_THRESHOLD_LINES {
            detail_box
                .max_h(px(360.))
                .overflow_y_scrollbar_id(scroll_id_2("err-detail-scroll", session_idx, key))
                .into_any_element()
        } else {
            detail_box.into_any_element()
        };

        div()
            .debug_selector(move || body_sel)
            .w_full()
            .min_w_0()
            .overflow_x_hidden()
            .px(px(10.))
            .pb(px(9.))
            .flex()
            .flex_col()
            .gap(px(4.))
            .child(wrapped_detail)
            .test_text(display.full_text.clone())
            .into_any_element()
    } else if display.collapsible {
        let summary_sel = body_sel;
        let toggle_key = key.to_string();
        div()
            .id(SharedString::from(format!("err-summary-{}", key)))
            .debug_selector(move || summary_sel)
            .w_full()
            .min_w_0()
            .overflow_x_hidden()
            .px(px(10.))
            .pt(px(1.))
            .pb(px(9.))
            .cursor_pointer()
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |_, _, _, cx| {
                cx.stop_propagation();
                toggle_error_card_expanded(&toggle_key, global_expanded);
                cx.notify();
            }))
            .text_size(px(12.))
            .line_height(px(17.5))
            .whitespace_normal()
            .text_color(text_primary)
            .child(display.summary.clone())
            .test_text(display.summary.clone())
            .into_any_element()
    } else {
        let selectable = selectable_text_block(
            &display.summary,
            key,
            session_idx,
            false,
            12.0,
            17.5,
            text_primary,
            sel_bg,
            8,
        );
        div()
            .debug_selector(move || body_sel)
            .w_full()
            .min_w_0()
            .overflow_x_hidden()
            .px(px(10.))
            .pt(px(1.))
            .pb(px(9.))
            .child(selectable)
            .test_text(display.summary.clone())
            .into_any_element()
    };

    let content_col = div()
        .flex_1()
        .min_w_0()
        .flex()
        .flex_col()
        .bg(surface_tint)
        .child(header)
        .child(body);

    div()
        .debug_selector(move || card_sel)
        .w_full()
        .max_w(px(760.))
        .min_w_0()
        .flex()
        .flex_row()
        .items_stretch()
        .rounded(px(RADIUS_MD))
        .overflow_hidden()
        .bg(bg_card)
        .border_1()
        .border_color(border_tint)
        .child(div().w(px(3.)).flex_shrink_0().bg(accent).opacity(0.8))
        .child(content_col)
        .into_any_element()
}


#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge_state::{convert_history_blocks, convert_history_message};
    use crate::components::activity_status::{self, ActivityPhase};
    use crate::protocol::{convert_session_event_for, MessageBlock, ProtocolUpdate};
    use serde_json::json;
    use std::time::Duration;

    #[test]
    fn strip_ansi_and_normalize_error_details_handles_csi_osc_crlf() {
        let raw = "\x1b[31mError:\x1b[0m failed\r\n\x1b]8;;https://example.com\x07see docs\x1b]8;;\x07\rline3   \n\n";
        assert_eq!(strip_ansi_codes(raw), "Error: failed\r\nsee docs\rline3   \n\n");
        assert_eq!(normalize_error_details(raw), "Error: failed\nsee docs\nline3");
    }

    #[test]
    fn summarize_and_collapse_python_and_ipython_tracebacks() {
        let py_tb = concat!(
            "\x1b[31mTraceback (most recent call last):\x1b[0m\n",
            "  File \"/app/main.py\", line 42, in run\n",
            "    process(data)\n",
            "  File \"/app/worker.py\", line 10, in process\n",
            "    raise ValueError(\"bad payload\")\n",
            "ValueError: bad payload\n"
        );
        assert!(should_collapse_error_details(py_tb));
        assert_eq!(summarize_error_details(py_tb), "ValueError: bad payload");

        let ipython_tb = concat!(
            "Cell In[3], line 12\n",
            "----> 12 result = 1 / 0\n",
            "      13 print(result)\n",
            "ZeroDivisionError: division by zero\n"
        );
        assert!(should_collapse_error_details(ipython_tb));
        assert_eq!(summarize_error_details(ipython_tb), "ZeroDivisionError: division by zero");

        // Generic multi-line error (does not start with stack context) takes first non-empty trimmed line.
        let generic_multi = "\n  Request failed with status 502\nUpstream proxy closed connection\n";
        assert!(should_collapse_error_details(generic_multi));
        assert_eq!(summarize_error_details(generic_multi), "Request failed with status 502");

        // Single-line (even with trailing newlines) is NOT collapsible.
        assert!(!should_collapse_error_details("Rate limit exceeded\n\n"));
        assert_eq!(summarize_error_details("   \n\t  "), "Error");
    }

    #[test]
    fn inline_login_recovery_and_auth_detection_match_tui() {
        let single_auth = format!("HTTP 401: Invalid API key\n\n{}", LOGIN_RECOVERY_MESSAGE);
        assert_eq!(
            format_inline_login_recovery(&single_auth).as_deref(),
            Some("HTTP 401: Invalid API key · Run /login to update credentials.")
        );
        let disp = prepare_error_card_display("error", "", &single_auth, "");
        assert!(!disp.collapsible, "single-line base + login recovery must stay inline and non-collapsible");
        assert!(disp.has_login_recovery);
        assert_eq!(disp.title, "Auth required");
        assert_eq!(disp.summary, "HTTP 401: Invalid API key · Run /login to update credentials.");

        // Multi-line base before login suffix stays collapsible while still flagging login recovery.
        let multi_auth = format!("Line 1\nLine 2\n\n{}", LOGIN_RECOVERY_MESSAGE);
        assert!(format_inline_login_recovery(&multi_auth).is_none());
        let disp_multi = prepare_error_card_display("error", "", &multi_auth, "");
        assert!(disp_multi.collapsible);
        assert!(disp_multi.has_login_recovery);

        // Auth detection word boundaries and phrases.
        assert!(is_login_recovery_error("Error 401 unauthorized"));
        assert!(is_login_recovery_error("HTTP 403 Forbidden"));
        assert!(is_login_recovery_error("Your API key appears invalid"));
        assert!(is_login_recovery_error("Run /login to reconnect"));
        assert!(!is_login_recovery_error("Socket error on port 4010"));
        assert!(!is_login_recovery_error("Connection timed out after 4030ms"));
    }

    #[test]
    fn assistant_message_error_and_abort_tui_parity_live_and_history() {
        // 1. stopReason == "aborted" with empty errorMessage -> "Operation aborted"
        let b1 = error_block_from_assistant_message("aborted", "", false, "12:00".into()).unwrap();
        match &b1 {
            Block::ErrorCard { kind, title, message, detail, .. } => {
                assert_eq!(kind, "aborted");
                assert_eq!(title, "Aborted");
                assert_eq!(message, "Operation aborted");
                assert!(detail.is_empty());
            }
            other => panic!("expected ErrorCard, got {:?}", other),
        }

        // 2. stopReason == "aborted" with "Request was aborted" -> normalized to "Operation aborted"
        let b2 = error_block_from_assistant_message("aborted", "Request was aborted", true, "12:01".into()).unwrap();
        assert!(matches!(b2, Block::ErrorCard { ref kind, ref message, .. } if kind == "aborted" && message == "Operation aborted"));

        // 3. stopReason == "aborted" with custom errorMessage -> preserved even when tool calls exist
        let b3 = error_block_from_assistant_message("aborted", "Cancelled by user", true, "12:02".into()).unwrap();
        assert!(matches!(b3, Block::ErrorCard { ref kind, ref message, .. } if kind == "aborted" && message == "Cancelled by user"));

        // 4. stopReason == "error" with empty errorMessage & no tool calls -> "Unknown error"
        let b4 = error_block_from_assistant_message("error", "", false, "12:03".into()).unwrap();
        assert!(matches!(b4, Block::ErrorCard { ref kind, ref message, .. } if kind == "error" && message == "Unknown error"));

        // 5. stopReason == "error" WITH tool calls -> does NOT emit duplicate assistant ErrorCard
        assert!(error_block_from_assistant_message("error", "tool failed", true, "12:04".into()).is_none());

        // 6. Live protocol `message_end` parity for aborted with partial text + tool call
        let ev_abort = json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "stopReason": "aborted",
                "errorMessage": "Request was aborted",
                "content": [
                    { "type": "text", "text": "Partial answer before abort" },
                    { "type": "toolCall", "id": "tc-abort-1", "name": "bash", "arguments": { "command": "sleep 9" } }
                ]
            }
        });
        let updates = convert_session_event_for(&ev_abort, Some("sess-parity-abort"));
        assert!(updates.iter().any(|u| matches!(
            u,
            ProtocolUpdate::AppendBlock {
                block: MessageBlock::ErrorCard { kind, message, .. }
            } if kind == "aborted" && message == "Operation aborted"
        )), "live aborted message_end must emit ErrorCard even with text & tool calls: {:?}", updates);

        // 7. Live protocol `message_end` parity for error with empty errorMessage & no tool calls
        let ev_err_empty = json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "stopReason": "error",
                "content": []
            }
        });
        let updates_err = convert_session_event_for(&ev_err_empty, Some("sess-parity-err-empty"));
        assert!(updates_err.iter().any(|u| matches!(
            u,
            ProtocolUpdate::AppendBlock {
                block: MessageBlock::ErrorCard { kind, message, .. }
            } if kind == "error" && message == "Unknown error"
        )));

        // 8. Live protocol `message_end` parity for error WITH tool calls -> no top-level assistant ErrorCard
        let ev_err_tc = json!({
            "type": "message_end",
            "message": {
                "role": "assistant",
                "stopReason": "error",
                "errorMessage": "stream interrupted",
                "content": [
                    { "type": "toolCall", "id": "tc-err-1", "name": "ipython", "arguments": { "code": "1+1" } }
                ]
            }
        });
        let updates_tc = convert_session_event_for(&ev_err_tc, Some("sess-parity-err-tc"));
        assert!(!updates_tc.iter().any(|u| matches!(
            u,
            ProtocolUpdate::AppendBlock { block: MessageBlock::ErrorCard { .. } }
        )));
    }

    #[test]
    fn history_replay_regression_preserves_errors_after_prior_turns_and_partial_text() {
        // Regression test for bridge_state.rs:1802 bug (`if all_blocks.is_empty()`),
        // where ANY error/abort after an earlier message was silently dropped!
        let history = json!({
            "messages": [
                { "role": "user", "content": "Hello", "timestamp": "2027-01-02T12:00:00Z" },
                { "role": "assistant", "stopReason": "stop", "content": [{ "type": "text", "text": "Hi there!" }] },
                { "role": "user", "content": "Run something heavy" },
                {
                    "role": "assistant",
                    "stopReason": "error",
                    "errorMessage": "503 Overloaded\nupstream timeout",
                    "content": [{ "type": "text", "text": "Starting response..." }]
                },
                { "role": "user", "content": "Try again" },
                {
                    "role": "assistant",
                    "stopReason": "aborted",
                    "errorMessage": "Request was aborted",
                    "content": [{ "type": "text", "text": "Halfway through..." }]
                }
            ]
        });
        let blocks = convert_history_blocks(&history);
        let err_cards: Vec<_> = blocks.iter().filter(|b| matches!(b, Block::ErrorCard { .. })).collect();
        assert_eq!(err_cards.len(), 2, "both later-turn error and abort must become ErrorCard blocks: {:?}", blocks);
        assert!(matches!(
            err_cards[0],
            Block::ErrorCard { kind, message, detail, .. }
            if kind == "error" && message == "503 Overloaded" && detail.contains("upstream timeout")
        ));
        assert!(matches!(
            err_cards[1],
            Block::ErrorCard { kind, message, .. }
            if kind == "aborted" && message == "Operation aborted"
        ));

        // Single-message history converter (`convert_history_message`) must also preserve partial text + error.
        let single_msg = json!({
            "role": "assistant",
            "stopReason": "error",
            "errorMessage": "Provider returned 500",
            "content": [{ "type": "text", "text": "Partial output" }]
        });
        let single_blocks = convert_history_message(&single_msg);
        assert!(single_blocks.iter().any(|b| matches!(b, Block::AssistantText { text } if text == "Partial output")));
        assert!(single_blocks.iter().any(|b| matches!(b, Block::ErrorCard { kind, message, .. } if kind == "error" && message == "Provider returned 500")));
    }

    #[test]
    fn compaction_retry_refine_bash_and_prompt_error_events() {
        // Manual compaction aborted -> ErrorCard
        let u1 = convert_session_event_for(&json!({
            "type": "compaction_end", "aborted": true, "reason": "manual"
        }), Some("s-ev"));
        assert!(u1.iter().any(|u| matches!(
            u,
            ProtocolUpdate::AppendBlock { block: MessageBlock::ErrorCard { kind, title, message, .. } }
            if kind == "error" && title == "Compaction" && message == "Compaction cancelled"
        )));

        // Auto-compaction aborted -> silent (no ErrorCard)
        let u2 = convert_session_event_for(&json!({
            "type": "compaction_end", "aborted": true, "reason": "threshold"
        }), Some("s-ev"));
        assert!(!u2.iter().any(|u| matches!(u, ProtocolUpdate::AppendBlock { block: MessageBlock::ErrorCard { .. } })));

        // Manual compaction warning -> warning ErrorCard
        let u3 = convert_session_event_for(&json!({
            "type": "compaction_end", "aborted": false, "result": null,
            "reason": "manual", "errorSeverity": "warning", "errorMessage": "Nothing to compact"
        }), Some("s-ev"));
        assert!(u3.iter().any(|u| matches!(
            u,
            ProtocolUpdate::AppendBlock { block: MessageBlock::ErrorCard { kind, message, .. } }
            if kind == "warning" && message == "Nothing to compact"
        )));

        // Manual compaction error -> error ErrorCard
        let u4 = convert_session_event_for(&json!({
            "type": "compaction_end", "aborted": false, "result": null,
            "reason": "manual", "errorSeverity": "error", "errorMessage": "Summarizer failed"
        }), Some("s-ev"));
        assert!(u4.iter().any(|u| matches!(
            u,
            ProtocolUpdate::AppendBlock { block: MessageBlock::ErrorCard { kind, message, .. } }
            if kind == "error" && message == "Summarizer failed"
        )));

        // Auto-compaction error -> silent
        let u5 = convert_session_event_for(&json!({
            "type": "compaction_end", "aborted": false, "result": null,
            "reason": "overflow", "errorMessage": "auto failed"
        }), Some("s-ev"));
        assert!(!u5.iter().any(|u| matches!(u, ProtocolUpdate::AppendBlock { block: MessageBlock::ErrorCard { .. } })));

        // auto_retry_start -> ActivityPhase::Retrying with TUI-parity labels + countdown
        activity_status::clear_all_activities();
        activity_status::on_session_activity_event(7, "auto_retry_start", &json!({
            "attempt": 2, "maxAttempts": 5, "delayMs": 4200, "reason": "usage"
        }));
        let info = activity_status::activity_for_agent(7).expect("retrying activity present");
        assert!(matches!(info.phase, ActivityPhase::Retrying { attempt: 2, max_attempts: 5, .. }));
        assert_eq!(
            info.phase.label(),
            "Waiting for provider usage to recover (2/5), next check in 5s..."
        );
        assert_eq!(
            info.phase.label_for_elapsed(Duration::from_millis(2500)),
            "Waiting for provider usage to recover (2/5), next check in 2s..."
        );

        activity_status::on_session_activity_event(7, "auto_retry_start", &json!({
            "attempt": 1, "maxAttempts": 2, "delayMs": 0, "reason": "backup",
            "backupModel": "anthropic/claude-sonnet", "errorMessage": "503 overloaded"
        }));
        let backup_info = activity_status::activity_for_agent(7).unwrap();
        assert_eq!(
            backup_info.phase.label(),
            "Primary model unavailable (503 overloaded) — retrying on backup model anthropic/claude-sonnet..."
        );

        // auto_retry_end success -> no ErrorCard
        let u_retry_ok = convert_session_event_for(&json!({
            "type": "auto_retry_end", "success": true, "attempt": 2
        }), Some("s-ev"));
        assert!(u_retry_ok.is_empty());

        // auto_retry_end failure -> ErrorCard + clears streaming + clears activity strip
        activity_status::on_session_activity_event(7, "auto_retry_end", &json!({
            "success": false, "attempt": 3, "finalError": "503 Service Unavailable"
        }));
        assert!(activity_status::activity_for_agent(7).is_none());
        let u_retry_fail = convert_session_event_for(&json!({
            "type": "auto_retry_end", "success": false, "attempt": 3, "finalError": "503 Service Unavailable"
        }), Some("s-ev"));
        assert!(u_retry_fail.iter().any(|u| matches!(
            u,
            ProtocolUpdate::UpdateStats { is_streaming: Some(false), .. }
        )));
        assert!(u_retry_fail.iter().any(|u| matches!(
            u,
            ProtocolUpdate::AppendBlock { block: MessageBlock::ErrorCard { kind, title, message, .. } }
            if kind == "error" && title == "Retry failed" && message == "Retry failed after 3 attempts: 503 Service Unavailable"
        )));

        // refine_failed -> ErrorCard
        let u_ref = convert_session_event_for(&json!({
            "type": "refine_failed", "error": "schema mismatch"
        }), Some("s-ev"));
        assert!(u_ref.iter().any(|u| matches!(
            u,
            ProtocolUpdate::AppendBlock { block: MessageBlock::ErrorCard { title, message, .. } }
            if title == "Refinement failed" && message == "Refinement failed: schema mismatch"
        )));

        // bash_end non-transient error -> ErrorCard; transient -> silent
        let u_bash = convert_session_event_for(&json!({
            "type": "bash_end", "errorMessage": "command exited 127", "transient": false
        }), Some("s-ev"));
        assert!(u_bash.iter().any(|u| matches!(
            u,
            ProtocolUpdate::AppendBlock { block: MessageBlock::ErrorCard { title, message, .. } }
            if title == "Bash failed" && message == "Bash command failed: command exited 127"
        )));
        let u_bash_t = convert_session_event_for(&json!({
            "type": "bash_end", "errorMessage": "transient err", "transient": true
        }), Some("s-ev"));
        assert!(u_bash_t.is_empty());

        // Notice levels: info -> None, warning -> warning ErrorCard
        assert!(error_block_from_notice("info", None, "Compacting context...", String::new()).is_none());
        assert!(matches!(
            error_block_from_notice("warning", None, "Rate limit near cap", String::new()),
            Some(Block::ErrorCard { kind, .. }) if kind == "warning"
        ));
    }

    #[test]
    fn dedup_and_bounded_expand_state_and_leaf_pruning() {
        clear_error_card_state_for_tests();
        let mut blocks = Vec::new();
        let c1 = error_block_from_notice("error", None, "Connection reset", "12:00".into()).unwrap();
        let c2 = error_block_from_notice("error", None, "Connection reset", "12:01".into()).unwrap();
        let c3 = error_block_from_notice("error", None, "Different error", "12:02".into()).unwrap();
        push_error_card_dedup(&mut blocks, c1);
        push_error_card_dedup(&mut blocks, c2);
        push_error_card_dedup(&mut blocks, c3);
        assert_eq!(blocks.len(), 2, "adjacent identical error cards must deduplicate");

        let k_keep = crate::layout::block_ui_state_key("sess-1", "leaf-keep", 0);
        let k_drop = crate::layout::block_ui_state_key("sess-1", "leaf-drop", 0);
        set_error_card_expanded(&k_keep, true);
        set_error_card_expanded(&k_drop, true);
        let mut live = HashSet::new();
        live.insert("leaf-keep".to_string());
        retain_live_leaves(&live);
        assert!(error_card_is_expanded(&k_keep, false));
        assert!(!error_card_is_expanded(&k_drop, false));
        clear_error_card_state_for_tests();
    }
}

#[cfg(all(test, feature = "test-support"))]
mod e2e_tests {
    use super::*;
    use crate::components::chat_search::{
        active_search_query_for_leaf, close_chat_search_for_stress_test, compute_matches_for_leaf,
        ensure_chat_search_hotkeys,
    };
    use crate::components::pane_local_state;
    use crate::components::verbosity::Verbosity;
    use crate::state::TileNode;
    use gpui_kit::{Modifiers, TestAppContext};

    fn setup(cx: &mut TestAppContext) {
        clear_error_card_state_for_tests();
        cx.update(|cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
            crate::components::chat_interaction::ensure_chat_interaction_hooks(cx);
            ensure_chat_search_hotkeys(cx);
        });
    }

    fn redraw(cx: &mut gpui_kit::VisualTestContext) {
        for _ in 0..4 {
            cx.update(|w, cx| crate::test_redraw(w, cx));
            cx.run_until_parked();
        }
    }

    fn first_conv_leaf(tree: &TileNode) -> String {
        fn walk(n: &TileNode) -> Option<String> {
            match n {
                TileNode::Leaf { id, pane_type: crate::state::PaneType::Conversation, .. } => Some(id.clone()),
                TileNode::Split { first, second, .. } => walk(first).or_else(|| walk(second)),
                _ => None,
            }
        }
        walk(tree).expect("conversation leaf in layout tree")
    }

    fn leak_sel(s: String) -> &'static str {
        Box::leak(s.into_boxed_str())
    }

    #[gpui_kit::test]
    fn single_and_multiline_error_cards_toggle_and_copy(cx: &mut TestAppContext) {
        setup(cx);
        let (app_entity, cx) = cx.add_window_view(|window, cx| crate::state::PrimeAgentApp::new(window, cx));
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));

        let traceback = "Traceback (most recent call last):\n  File \"app.py\", line 9, in main\n    boom()\nRuntimeError: kaboom";
        app_entity.update(cx, |a, app_cx| {
            let mut s = crate::mock::AgentSessionData::new_pending("err-e2e-root", "/tmp");
            s.blocks = vec![
                error_block_from_notice("error", None, "Single-line provider error", "12:00".into()).unwrap(),
                error_block_from_notice("error", None, traceback, "12:01".into()).unwrap(),
            ];
            a.sessions = vec![s];
            a.focus_agent_idx = 0;
            a.preset_idx = 0;
            app_cx.notify();
        });
        redraw(cx);

        let leaf = first_conv_leaf(&app_entity.read_with(cx, |a, _| a.bundle.trees[0].clone()));
        let k0 = crate::layout::block_ui_state_key("s0", &leaf, 0);
        let k1 = crate::layout::block_ui_state_key("s0", &leaf, 1);

        // Single-line card renders full text without collapse toggle.
        assert!(cx.debug_bounds(leak_sel(format!("error-card-{}", k0))).is_some());
        assert!(cx.debug_bounds(leak_sel(format!("error-card-body-{}", k0))).is_some());
        assert!(
            cx.debug_bounds(leak_sel(format!("error-card-toggle-{}", k0))).is_none(),
            "single-line error card must NOT show collapse toggle"
        );

        // Multi-line card starts collapsed with toggle button visible.
        assert!(cx.debug_bounds(leak_sel(format!("error-card-{}", k1))).is_some());
        assert!(!error_card_is_expanded(&k1, false));
        let toggle_b = cx
            .debug_bounds(leak_sel(format!("error-card-toggle-{}", k1)))
            .expect("multi-line error card must render toggle");
        assert!(
            cx.debug_bounds(leak_sel(format!("stb-debug-{}", k1))).is_none(),
            "detail selectable text block hidden while collapsed"
        );

        // Copy button copies full traceback to clipboard without toggling expand state.
        let copy_b = cx
            .debug_bounds(leak_sel(format!("btn-copy-err-{}", k1)))
            .expect("copy button bounds");
        cx.simulate_click(copy_b.center(), Modifiers::default());
        cx.run_until_parked();
        redraw(cx);
        let clip = cx.read_from_clipboard().and_then(|c| c.text()).unwrap_or_default();
        assert_eq!(clip, traceback, "copy button must copy full normalized error text");
        assert!(!error_card_is_expanded(&k1, false), "clicking copy must not toggle card open");

        // Clicking toggle expands multi-line card and reveals full selectable details.
        cx.simulate_click(toggle_b.center(), Modifiers::default());
        cx.run_until_parked();
        redraw(cx);
        assert!(error_card_is_expanded(&k1, false), "clicking toggle must expand multi-line error card");
        assert!(
            cx.debug_bounds(leak_sel(format!("stb-debug-{}", k1))).is_some(),
            "expanded error card must render selectable detail block"
        );

        // Clicking toggle again collapses it back cleanly.
        let toggle_b2 = cx
            .debug_bounds(leak_sel(format!("error-card-toggle-{}", k1)))
            .expect("toggle button still visible when expanded");
        cx.simulate_click(toggle_b2.center(), Modifiers::default());
        cx.run_until_parked();
        redraw(cx);
        assert!(!error_card_is_expanded(&k1, false), "second click must collapse error card");
    }

    #[gpui_kit::test]
    fn auth_error_card_login_button_opens_settings_providers_tab(cx: &mut TestAppContext) {
        setup(cx);
        let (app_entity, cx) = cx.add_window_view(|window, cx| crate::state::PrimeAgentApp::new(window, cx));
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));

        let auth_err = format!("HTTP 401 Unauthorized\n\n{}", LOGIN_RECOVERY_MESSAGE);
        app_entity.update(cx, |a, app_cx| {
            let mut s = crate::mock::AgentSessionData::new_pending("err-auth-root", "/tmp");
            s.blocks = vec![error_block_from_notice("error", None, &auth_err, "12:05".into()).unwrap()];
            a.sessions = vec![s];
            a.focus_agent_idx = 0;
            a.preset_idx = 0;
            a.settings_open = false;
            a.settings.open_tab = 0;
            app_cx.notify();
        });
        redraw(cx);

        let leaf = first_conv_leaf(&app_entity.read_with(cx, |a, _| a.bundle.trees[0].clone()));
        let k0 = crate::layout::block_ui_state_key("s0", &leaf, 0);
        assert!(
            cx.debug_bounds(leak_sel(format!("error-card-toggle-{}", k0))).is_none(),
            "inline login recovery stays non-collapsible"
        );
        let login_b = cx
            .debug_bounds(leak_sel(format!("error-card-login-{}", k0)))
            .expect("auth error card must render Settings / Login button");

        cx.simulate_click(login_b.center(), Modifiers::default());
        cx.run_until_parked();
        redraw(cx);

        let (open, tab) = app_entity.read_with(cx, |a, _| (a.settings_open, a.settings.open_tab));
        assert!(open, "clicking Settings / Login must open Settings");
        assert_eq!(tab, 2, "clicking Settings / Login must open Model/Providers tab (tab 2)");
    }

    #[gpui_kit::test]
    fn error_card_visible_under_all_verbosities_and_searchable_via_ctrl_f(cx: &mut TestAppContext) {
        setup(cx);
        close_chat_search_for_stress_test();
        let (app_entity, cx) = cx.add_window_view(|window, cx| crate::state::PrimeAgentApp::new(window, cx));
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));

        app_entity.update(cx, |a, app_cx| {
            let mut s = crate::mock::AgentSessionData::new_pending("err-verb-root", "/tmp");
            s.blocks = vec![
                Block::Thinking { text: "internal reasoning".into() },
                Block::UserText { text: "run job".into(), time: "12:10".into() },
            ];
            a.sessions = vec![s];
            crate::state::push_prompt_error_notice(a, 0, "unique_needle_err_503\nstack detail line");
            a.focus_agent_idx = 0;
            a.preset_idx = 0;
            app_cx.notify();
        });
        redraw(cx);

        let leaf = first_conv_leaf(&app_entity.read_with(cx, |a, _| a.bundle.trees[0].clone()));
        let err_key = crate::layout::block_ui_state_key("s0", &leaf, 2);

        // Verify prompt rejection created a real Block::ErrorCard (not AssistantText).
        let is_err_card = app_entity.read_with(cx, |a, _| {
            matches!(a.sessions[0].blocks.get(2), Some(Block::ErrorCard { title, .. }) if title == "Prompt rejected")
        });
        assert!(is_err_card, "push_prompt_error_notice must push Block::ErrorCard");

        // ErrorCard must stay visible under Overview, Details, and All verbosities.
        for verb in Verbosity::ALL {
            pane_local_state::set_verbosity_for_leaf(&leaf, verb);
            app_entity.update(cx, |a, app_cx| {
                a.verbosity = verb;
                app_cx.notify();
            });
            redraw(cx);
            assert!(
                cx.debug_bounds(leak_sel(format!("error-card-{}", err_key))).is_some(),
                "ErrorCard must remain visible under {:?}",
                verb
            );
        }

        // Ctrl+F chat search must match text inside Block::ErrorCard (both summary & detail).
        cx.simulate_keystrokes("secondary-f");
        cx.run_until_parked();
        redraw(cx);
        cx.simulate_input("unique_needle_err_503");
        cx.run_until_parked();
        redraw(cx);
        assert_eq!(active_search_query_for_leaf(&leaf), "unique_needle_err_503");
        let blocks = app_entity.read_with(cx, |a, _| a.sessions[0].blocks.clone());
        let matches = compute_matches_for_leaf(&leaf, &blocks);
        assert_eq!(matches, vec![2], "Ctrl+F search must match Block::ErrorCard at index 2");
        close_chat_search_for_stress_test();
    }
}
