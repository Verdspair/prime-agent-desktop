//! Collapsible Thinking / Reasoning block component.
//!
//! Visual language follows the official TUI thinking behavior (quiet dim ink
//! when expanded, hidden when collapsed, Markdown-capable reasoning body)
//! combined with Rex-style hairline structure (2px soft-violet rail, small SVG
//! icon, character-count badge and chevron state icon, no text chatter).

use std::cell::RefCell;
use std::collections::HashMap;

use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::{div, prelude::*, px, AnyElement, Context, FontWeight, Hsla, MouseButton, SharedString};

use crate::icons::icon;
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

use super::markdown;

thread_local! {
    /// Explicit per-key open overrides for the current UI session.
    /// Mirrors `PrimeAgentApp.expanded_blocks` so `render()` never has to
    /// borrow/read the app entity (avoiding double-lease panics).
    static THINKING_OPEN: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
}

fn open_override(key: &str) -> Option<bool> {
    THINKING_OPEN.with(|m| m.borrow().get(key).copied())
}

/// Resolve the effective open state for a thinking block given a default.
pub fn thinking_block_is_open(key: &str, default_open: bool) -> bool {
    open_override(key).unwrap_or(default_open)
}

/// Reset all interactive open overrides (e.g. on session switch if desired).
#[allow(dead_code)]
pub fn clear_thinking_block_overrides() {
    THINKING_OPEN.with(|m| m.borrow_mut().clear());
}

/// Render a collapsible thinking block.
///
/// - `key`: stable identifier (include session/card identity for uniqueness).
/// - `text`: raw Markdown reasoning text.
/// - `default_open`: initial open state (normally `verbosity.thinking_default_open()`).
pub fn thinking_block(
    key: &str,
    text: &str,
    default_open: bool,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let char_count = text.chars().count();
    let is_open = thinking_block_is_open(key, default_open);

    let storage_key = format!("thinking:{}", key);
    let closed_key = format!("thinking-closed:{}", key);
    let override_key = key.to_string();

    let chevron = if is_open { "chevron-down" } else { "chevron-right" };
    let rail_col: Hsla = p.c(&p.sibling);
    let title_col: Hsla = if is_open {
        p.c(&p.text_secondary)
    } else {
        p.c(&p.text_muted)
    };
    let hover_bg: Hsla = p.c(&p.bg_hover);
    let header_id = SharedString::from(format!("thinking-hdr-{}", key));

    let dbg_sel = format!("thinking-header-{}", key);
    let mut header = div()
        .debug_selector(move || dbg_sel)
        .id(header_id)
        .w_full()
        .min_w_0()
        .min_h(px(26.))
        .px(px(6.))
        .py(px(3.))
        .rounded(px(4.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(7.))
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |this, _, _, cx| {
            cx.stop_propagation();
            let was_open = if this.expanded_blocks.contains(&closed_key) {
                false
            } else if this.expanded_blocks.contains(&storage_key) {
                true
            } else {
                default_open
            };
            let next_open = !was_open;
            if next_open {
                this.expanded_blocks.remove(&closed_key);
                this.expanded_blocks.insert(storage_key.clone());
            } else {
                this.expanded_blocks.remove(&storage_key);
                this.expanded_blocks.insert(closed_key.clone());
            }
            let k = override_key.clone();
            THINKING_OPEN.with(|m| {
                m.borrow_mut().insert(k, next_open);
            });
            cx.notify();
        }))
        .child(icon("sparkles", 13., rail_col))
        .child(
            div()
                .text_size(px(12.))
                .line_height(px(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(title_col)
                .child("Thinking"),
        )
        .child(
            div()
                .px(px(5.))
                .py(px(0.5))
                .rounded(px(3.))
                .bg(p.c(&p.bg_card))
                .border_1()
                .border_color(p.c(&p.border_subtle))
                .font_family("Maple Mono NF CN")
                .text_size(px(10.))
                .line_height(px(14.))
                .text_color(p.c(&p.text_muted))
                .child(format!("{} chars", char_count)),
        )
        .child(div().flex_1().min_w(px(4.)))
        .child(icon(chevron, 12., p.c(&p.text_muted)));

    if is_open {
        header = header.tooltip(move |window, cx| {
            Tooltip::new("Collapse thinking").build(window, cx)
        });
    } else {
        header = header.tooltip(move |window, cx| {
            Tooltip::new("Expand thinking").build(window, cx)
        });
    }

    let mut inner_col = div().flex_1().min_w_0().flex().flex_col().child(header);
    if is_open && !text.trim().is_empty() {
        let body_id = format!("thinking-md-{}", key);
        let body = div()
            .w_full()
            .min_w_0()
            .pl(px(26.))
            .pr(px(6.))
            .pt(px(3.))
            .pb(px(6.))
            .child(markdown::render_markdown_with_id(
                &body_id,
                text,
                Some("text_secondary"),
                p,
                cx,
            ));
        inner_col = inner_col.child(body);
    }

    div()
        .w_full()
        .min_w_0()
        .flex()
        .flex_row()
        .gap(px(10.))
        .child(
            div()
                .w(px(2.))
                .self_stretch()
                .flex_shrink_0()
                .rounded_full()
                .bg(rail_col)
                .opacity(if is_open { 0.75 } else { 0.4 }),
        )
        .child(inner_col)
        .into_any_element()
}

#[cfg(all(test, feature = "test-support"))]
mod thinking_click_tests {
    use super::*;
    use gpui_kit::{px, size, TestAppContext};

    struct ThinkProbe {
        app_ent: gpui_kit::Entity<PrimeAgentApp>,
    }
    impl Render for ThinkProbe {
        fn render(&mut self, _: &mut gpui_kit::Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.app_ent.update(cx, |app, acx| {
                let p = app.theme().clone();
                div()
                    .w(px(600.))
                    .p(px(12.))
                    .child(thinking_block("unit-click-key", "Reasoning **bold** body", false, &p, acx))
                    .into_any_element()
            })
        }
    }

    #[gpui_kit::test]
    fn header_click_toggles_expanded_blocks(cx: &mut TestAppContext) {
        cx.update(|cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
        });
        let (app_ent, _) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        let h = cx.add_window(|_w, _cx| ThinkProbe { app_ent: app_ent.clone() });
        let mut wcx = gpui_kit::VisualTestContext::from_window(h.into(), cx);
        wcx.simulate_resize(size(px(600.), px(400.)));
        wcx.run_until_parked();

        clear_thinking_block_overrides();
        let hdr_b = wcx
            .debug_bounds("thinking-header-unit-click-key")
            .expect("header bounds");
        assert!(!app_ent.read_with(&wcx, |a, _| a.expanded_blocks.contains("thinking:unit-click-key")));

        wcx.simulate_click(hdr_b.center(), gpui_kit::Modifiers::default());
        wcx.run_until_parked();
        assert!(app_ent.update(&mut wcx, |a, _| a.expanded_blocks.contains("thinking:unit-click-key")));
        assert!(thinking_block_is_open("unit-click-key", false));

        wcx.simulate_click(hdr_b.center(), gpui_kit::Modifiers::default());
        wcx.run_until_parked();
        assert!(!app_ent.update(&mut wcx, |a, _| a.expanded_blocks.contains("thinking:unit-click-key")));
        assert!(!thinking_block_is_open("unit-click-key", false));
    }
}

/// Alias of [`thinking_block`] with identical signature (explicit default-open
/// state for callers wiring `Verbosity::thinking_default_open()`).
#[allow(dead_code)]
pub fn thinking_block_with_state(
    key: &str,
    text: &str,
    default_open: bool,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    thinking_block(key, text, default_open, p, cx)
}

