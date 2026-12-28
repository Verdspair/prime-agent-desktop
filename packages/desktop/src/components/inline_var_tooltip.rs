//! Non-clipped tooltip builder for inline variable tokens in Python code cells.
//! Uses GPUI native `Window::set_tooltip` (rendered in the window absolute overlay layer,
//! so it is never clipped by card `overflow_hidden` or content masks).

use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};
use gpui_kit::{AnyView, App, Window};
use gpui_kit::component::tooltip::Tooltip;

thread_local! {
    static VAR_TOOLTIP_VIEW_CACHE: RefCell<Option<(String, AnyView)>> = const { RefCell::new(None) };
    /// Key of hovered inline variable token: (card_key, line_idx, range_start, range_end, var_name).
    static ACTIVE_VAR_TOOLTIP_KEY: RefCell<Option<(String, usize, usize, usize, String)>> = const { RefCell::new(None) };
    static LAST_TOOLTIP_REDRAW_AT: RefCell<Option<Instant>> = const { RefCell::new(None) };
}

/// Format tooltip string from a resolved `VarSummary` (never empty).
pub fn format_var_tooltip_text(summary: &crate::components::code_vars::VarSummary, context_hint: Option<&str>) -> String {
    let s = summary.tooltip_text(context_hint);
    if s.trim().is_empty() {
        format!("{} (click to inspect live value)", summary.name)
    } else {
        s
    }
}

/// Build a GPUI Tooltip `AnyView` (cached by text so tooltip entity is not rebuilt on every frame).
pub fn build_var_tooltip_view(text: &str, window: &mut Window, cx: &mut App) -> AnyView {
    let text = if text.trim().is_empty() { "variable".to_string() } else { text.to_string() };
    VAR_TOOLTIP_VIEW_CACHE.with(|cache| {
        let mut c = cache.borrow_mut();
        if let Some((ref cached_text, ref cached_view)) = *c {
            if cached_text == &text {
                return cached_view.clone();
            }
        }
        let v = Tooltip::new(text.clone()).build(window, cx);
        *c = Some((text, v.clone()));
        v
    })
}

/// Publish an inline variable tooltip on `window` at the current mouse position.
/// Must be called from element `prepaint` (where `window.set_tooltip` is allowed).
pub fn set_inline_var_tooltip(
    card_key: String,
    line_idx: usize,
    range_start: usize,
    range_end: usize,
    var_name: String,
    tip_text: String,
    window: &mut Window,
    cx: &mut App,
) {
    let key = (card_key, line_idx, range_start, range_end, var_name);
    ACTIVE_VAR_TOOLTIP_KEY.with(|s| *s.borrow_mut() = Some(key.clone()));
    let view = build_var_tooltip_view(&tip_text, window, cx);
    let mouse_pos = window.mouse_position();
    window.set_tooltip(gpui_kit::AnyTooltip {
        view,
        mouse_position: mouse_pos,
        check_visible_and_update: Rc::new(move |_tip_bounds, _win, _cx| {
            ACTIVE_VAR_TOOLTIP_KEY.with(|s| s.borrow().as_ref() == Some(&key))
        }),
    });

    // Gentle keep-alive refresh while the tooltip is still active:
    // - only schedules a frame when ACTIVE_VAR_TOOLTIP_KEY is still non-empty (tooltip visible);
    // - throttled to >300ms (not 150ms), and each scheduled frame checks visibility before calling refresh,
    //   so moving the mouse away or hiding the tooltip cancels pending refreshes immediately.
    let need_tick = LAST_TOOLTIP_REDRAW_AT.with(|t| {
        let now = Instant::now();
        let last_opt = *t.borrow();
        match last_opt {
            Some(last) if now.duration_since(last) < Duration::from_millis(300) => false,
            _ => {
                *t.borrow_mut() = Some(now);
                true
            }
        }
    });
    if need_tick {
        window.on_next_frame(move |w, _cx| {
            let still_visible = ACTIVE_VAR_TOOLTIP_KEY.with(|s| s.borrow().is_some());
            if still_visible {
                w.refresh();
            }
        });
    }
}

/// Hide any active inline variable tooltip immediately on the next tooltip visibility check.
pub fn clear_inline_var_tooltip() {
    ACTIVE_VAR_TOOLTIP_KEY.with(|s| *s.borrow_mut() = None);
    LAST_TOOLTIP_REDRAW_AT.with(|t| *t.borrow_mut() = None);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_var_tooltip_text_never_empty() {
        let s = crate::components::code_vars::VarSummary {
            name: "cand_rvas".to_string(),
            type_label: "list".to_string(),
            repr_preview: "[1, 2]".to_string(),
        };
        assert_eq!(format_var_tooltip_text(&s, None), "cand_rvas: list = [1, 2]");
    }
}
