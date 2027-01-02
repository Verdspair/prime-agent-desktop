//! Structured card for `refinement_outcome` custom messages.
//!
//! Renders a compact, collapsible summary of an automatic or `/refine` memory/skill
//! refinement instead of flattening the raw notice into plain assistant text.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};

use gpui_kit::{div, prelude::*, px, AnyElement, Context, FontWeight, Hsla, MouseButton, SharedString};
use serde_json::Value;

use crate::icons::icon;
use crate::mock::Block;
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

thread_local! {
    /// Per-card explicit open/close overrides keyed by block `key` (default is open).
    static REFINEMENT_OPEN: RefCell<HashMap<String, bool>> = RefCell::new(HashMap::new());
    /// Cards whose edit list was expanded past the compact preview cap.
    static REFINEMENT_SHOW_ALL: RefCell<HashSet<String>> = RefCell::new(HashSet::new());
}

const COLLAPSED_ITEM_LIMIT: usize = 4;

/// Pure parser for a `refinement_outcome` custom message.
///
/// Recognizes `role == "custom"` with `customType == "refinement_outcome"`, or a
/// `"Refinement complete:"` content string carrying refinement `details`.
/// Returns `(summary, scope, edits, time)` where each edit is `(action, kind, title)`.
/// Never includes the long edit `content` bodies.
pub fn parse_refinement_message(msg: &Value, fallback_time: String) -> Option<Block> {
    let m = if msg.get("role").is_some() {
        msg
    } else if let Some(inner) = msg.get("message").filter(|v| v.get("role").is_some()) {
        inner
    } else {
        msg
    };
    let role = m.get("role").and_then(Value::as_str).unwrap_or("");
    let custom_type = m.get("customType").and_then(Value::as_str).unwrap_or("");
    let content_text = extract_text(&m.get("content").cloned().unwrap_or(Value::Null));
    let stripped_content = content_text.trim().strip_prefix("Refinement complete:").map(str::trim);
    let details = m.get("details").unwrap_or(&Value::Null);
    let has_refinement_details = details.get("refinementId").is_some() || details.get("edits").is_some();
    let is_refinement = (role == "custom" || role.is_empty())
        && (custom_type == "refinement_outcome"
            || (custom_type.is_empty() && stripped_content.is_some() && has_refinement_details));
    if !is_refinement {
        return None;
    }
    // Avoid swallowing plain prose from non-custom assistant turns that merely mentions the phrase.
    if role != "custom" && !(role.is_empty() && has_refinement_details) {
        return None;
    }

    let summary = details
        .get("summary")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .or_else(|| stripped_content.filter(|s| !s.is_empty()).map(str::to_string))
        .unwrap_or_else(|| "Harness refinement applied".to_string());

    let scope = details
        .get("scope")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("local")
        .to_string();

    let mut edits: Vec<(String, String, String)> = Vec::new();
    if let Some(arr) = details.get("edits").and_then(Value::as_array) {
        for e in arr {
            let action = e.get("action").and_then(Value::as_str).unwrap_or("update").trim().to_string();
            let kind = e.get("kind").and_then(Value::as_str).unwrap_or("memory").trim().to_string();
            let raw_title = e.get("title").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
            let id_fallback = e.get("id").and_then(Value::as_str).map(str::trim).filter(|s| !s.is_empty());
            let title = match (raw_title, id_fallback) {
                (Some(t), _) => t.to_string(),
                (None, Some(id)) => id.to_string(),
                (None, None) => summary.chars().take(60).collect(),
            };
            edits.push((action, kind, title));
        }
    }

    let time = m.get("timestamp").and_then(format_iso_hhmm).unwrap_or(fallback_time);
    Some(Block::Refinement { summary, scope, edits, time })
}

fn extract_text(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    if let Some(arr) = content.as_array() {
        return arr
            .iter()
            .filter_map(|c| c.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join("\n");
    }
    String::new()
}

fn format_iso_hhmm(ts: &Value) -> Option<String> {
    let s = ts.as_str()?;
    let (_, rest) = s.split_once('T')?;
    rest.get(..5).map(|hhmm| hhmm.to_string())
}

pub fn refinement_card_is_open(key: &str) -> bool {
    REFINEMENT_OPEN.with(|m| m.borrow().get(key).copied().unwrap_or(true))
}

pub fn set_refinement_card_open(key: &str, open: bool) {
    REFINEMENT_OPEN.with(|m| {
        m.borrow_mut().insert(key.to_string(), open);
    });
}

fn action_prefix(action: &str) -> (&'static str, &'static str) {
    match action {
        "create" | "created" | "add" => ("+", "created"),
        "delete" | "delete_all" | "remove" | "deleted" => ("x", "deleted"),
        _ => ("~", "updated"),
    }
}

#[allow(dead_code)]
fn action_badge_label(action: &str, kind: &str) -> String {
    let (_, verb) = action_prefix(action);
    if kind.is_empty() {
        verb.to_string()
    } else {
        format!("{} {}", verb, kind)
    }
}

/// Render the Refinement outcome card.
///
/// `items` is a slice of `(action, kind, title)` tuples (or legacy
/// `(action_label, kind_label, title)` strings).
pub fn refinement_card(
    p: &ThemePalette,
    key: &str,
    summary: &str,
    scope: &str,
    items: &[(String, String, String)],
    time: &str,
    cx: &mut Context<PrimeAgentApp>,
) -> impl IntoElement {
    refinement_card_any(p, key, summary, scope, items, time, cx)
}

pub fn refinement_card_any(
    p: &ThemePalette,
    key: &str,
    summary: &str,
    scope: &str,
    items: &[(String, String, String)],
    _time: &str,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let is_open = refinement_card_is_open(key);
    let accent: Hsla = p.c(&p.accent);
    let accent_soft: Hsla = p.c(&p.accent_soft);
    let bg_card: Hsla = p.c(&p.bg_card);
    let bg_elevated: Hsla = p.c(&p.bg_elevated);
    let bg_hover: Hsla = p.c(&p.bg_hover);
    let border_subtle: Hsla = p.c(&p.border_subtle);
    let text_primary: Hsla = p.c(&p.text_primary);
    let text_secondary: Hsla = p.c(&p.text_secondary);
    let text_muted: Hsla = p.c(&p.text_muted);
    let text_faint: Hsla = p.c(&p.text_faint);

    let count = items.len();
    let right_summary = if count == 0 {
        "harness note".to_string()
    } else if count == 1 {
        let kind = items[0].1.as_str();
        if kind.is_empty() { "1 edit".to_string() } else { format!("1 {} edited", kind) }
    } else {
        format!("{} edits", count)
    };

    let chevron = if is_open { "chevron-down" } else { "chevron-right" };
    let card_sel = format!("refinement-card-{}", key);
    let header_sel = format!("refinement-header-{}", key);
    let header_id = SharedString::from(format!("ref-hdr-{}", key));
    let copy_id = SharedString::from(format!("ref-copy-{}", key));
    let summary_owned = summary.to_string();
    let toggle_key = key.to_string();

    let scope_clean = if scope.trim().is_empty() { "local" } else { scope.trim() };
    let scope_badge = div()
        .flex_shrink_0()
        .px(px(6.))
        .py(px(1.))
        .rounded(px(4.))
        .bg(bg_elevated)
        .border_1()
        .border_color(if scope_clean == "global" { accent_soft } else { border_subtle })
        .text_size(px(10.))
        .line_height(px(13.))
        .text_color(if scope_clean == "global" { accent } else { text_secondary })
        .child(scope_clean.to_string());

    let copy_btn = div()
        .id(copy_id)
        .debug_selector({
            let s = format!("refinement-copy-{}", key);
            move || s.clone()
        })
        .w(px(22.))
        .h(px(22.))
        .rounded(px(4.))
        .flex()
        .items_center()
        .justify_center()
        .cursor_pointer()
        .hover(move |s| s.bg(bg_hover))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |_, _, _, cx| {
            cx.stop_propagation();
            cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(summary_owned.clone()));
        }))
        .child(icon("copy", 11., text_muted));

    let header = div()
        .debug_selector(move || header_sel)
        .id(header_id)
        .w_full()
        .h(px(34.))
        .min_w_0()
        .px(px(10.))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(7.))
        .cursor_pointer()
        .hover(move |s| s.bg(bg_hover))
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |_, _, _, cx| {
            cx.stop_propagation();
            let next = !refinement_card_is_open(&toggle_key);
            set_refinement_card_open(&toggle_key, next);
            cx.notify();
        }))
        .child(icon("sparkles", 13., accent))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(12.))
                .line_height(px(16.))
                .font_weight(FontWeight::MEDIUM)
                .text_color(text_primary)
                .child("Refinement complete"),
        )
        .child(scope_badge)
        .child(div().flex_1().min_w_0())
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(10.5))
                .line_height(px(14.))
                .text_color(text_muted)
                .child(right_summary),
        )
        .child(copy_btn)
        .child(icon(chevron, 12., text_muted));

    let mut card = div()
        .debug_selector(move || card_sel)
        .w_full()
        .max_w(px(760.))
        .min_w_0()
        .flex()
        .flex_col()
        .rounded(px(8.))
        .overflow_hidden()
        .bg(bg_card)
        .border_1()
        .border_color(border_subtle)
        .child(
            div()
                .w_full()
                .min_w_0()
                .flex()
                .flex_row()
                .items_stretch()
                .child(div().w(px(3.)).flex_shrink_0().bg(accent).opacity(0.75))
                .child(div().flex_1().min_w_0().flex().flex_col().child(header)),
        );

    // Summary row: always visible, wraps naturally.
    let summary_row = div()
        .w_full()
        .min_w_0()
        .pl(px(20.))
        .pr(px(12.))
        .pt(px(2.))
        .pb(if is_open && count > 0 { px(8.) } else { px(10.) })
        .text_size(px(12.))
        .line_height(px(17.))
        .whitespace_normal()
        .text_color(text_secondary)
        .child(summary.to_string());
    card = card.child(summary_row);

    if is_open && count > 0 {
        let show_all = REFINEMENT_SHOW_ALL.with(|m| m.borrow().contains(key));
        let visible_limit = if show_all { count } else { COLLAPSED_ITEM_LIMIT };
        let mut list_col = div()
            .w_full()
            .min_w_0()
            .mx(px(12.))
            .ml(px(20.))
            .mr(px(12.))
            .mb(px(9.))
            .px(px(8.))
            .py(px(5.))
            .rounded(px(6.))
            .bg(p.c(&p.bg_base))
            .border_1()
            .border_color(border_subtle)
            .flex()
            .flex_col()
            .gap(px(3.));

        for (idx, (action, kind, title)) in items.iter().take(visible_limit).enumerate() {
            let (sym, _) = action_prefix(action);
            let action_col = match action.as_str() {
                "create" | "created" | "add" => p.c(&p.success),
                "delete" | "delete_all" | "remove" | "deleted" => p.c(&p.error),
                _ => accent,
            };
            let kind_clean = if kind.trim().is_empty() { "memory" } else { kind.trim() };
            let row = div()
                .debug_selector({
                    let s = format!("refinement-item-{}-{}", key, idx);
                    move || s.clone()
                })
                .w_full()
                .min_w_0()
                .h(px(20.))
                .flex()
                .flex_row()
                .items_center()
                .gap(px(7.))
                .child(
                    div()
                        .w(px(12.))
                        .flex_shrink_0()
                        .text_size(px(11.))
                        .line_height(px(14.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(action_col)
                        .child(sym),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .px(px(5.))
                        .rounded(px(3.))
                        .bg(bg_elevated)
                        .text_size(px(9.5))
                        .line_height(px(15.))
                        .text_color(action_col)
                        .child(kind_clean.to_string()),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .text_size(px(10.))
                        .line_height(px(14.))
                        .text_color(text_faint)
                        .child(action_prefix(action).1),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .overflow_hidden()
                        .whitespace_nowrap()
                        .text_ellipsis()
                        .text_size(px(11.5))
                        .line_height(px(16.))
                        .text_color(text_primary)
                        .child(title.clone()),
                );
            list_col = list_col.child(row);
        }

        if count > COLLAPSED_ITEM_LIMIT {
            let more_key = key.to_string();
            let more_label = if show_all {
                "Show fewer".to_string()
            } else {
                format!("+ {} more edits", count - COLLAPSED_ITEM_LIMIT)
            };
            list_col = list_col.child(
                div()
                    .id(SharedString::from(format!("ref-more-btn-{}", key)))
                    .debug_selector({
                        let s = format!("refinement-more-{}", key);
                        move || s.clone()
                    })
                    .mt(px(2.))
                    .px(px(4.))
                    .h(px(18.))
                    .flex()
                    .items_center()
                    .cursor_pointer()
                    .text_size(px(10.5))
                    .text_color(accent)
                    .hover(move |s| s.bg(bg_hover))
                    .on_click(cx.listener(move |_, _, _, cx| {
                        cx.stop_propagation();
                        REFINEMENT_SHOW_ALL.with(|m| {
                            let mut g = m.borrow_mut();
                            if g.contains(&more_key) {
                                g.remove(&more_key);
                            } else {
                                g.insert(more_key.clone());
                            }
                        });
                        cx.notify();
                    }))
                    .child(more_label),
            );
        }
        card = card.child(list_col);
    }

    card.into_any_element()
}

#[cfg(all(test, feature = "test-support"))]
mod tests {
    use super::*;
    use gpui_kit::{size, TestAppContext};

    #[test]
    fn parse_refinement_extracts_summary_scope_and_compact_edits() {
        let msg = serde_json::json!({
            "type": "custom_message",
            "customType": "refinement_outcome",
            "role": "custom",
            "content": "Refinement complete: Update local deployment memory.",
            "display": true,
            "timestamp": "2026-10-13T09:19:27.086Z",
            "details": {
                "refinementId": "refine_20261013091841214",
                "summary": "Update local wallhaven-daily deployment memory.",
                "scope": "local",
                "edits": [
                    {
                        "action": "update",
                        "kind": "memory",
                        "id": "wallhaven",
                        "title": "wallhaven-daily deployment",
                        "content": "VERY_LONG_BODY_THAT_MUST_NOT_APPEAR_IN_CARD_ITEMS"
                    }
                ]
            }
        });
        let b = parse_refinement_message(&msg, "fallback".into()).expect("should parse");
        match b {
            Block::Refinement { summary, scope, edits, time } => {
                assert_eq!(summary, "Update local wallhaven-daily deployment memory.");
                assert_eq!(scope, "local");
                assert_eq!(edits.len(), 1);
                assert_eq!(edits[0].0, "update");
                assert_eq!(edits[0].1, "memory");
                assert_eq!(edits[0].2, "wallhaven-daily deployment");
                assert!(!format!("{:?}", edits).contains("VERY_LONG_BODY"));
                assert_eq!(time, "09:19");
            }
            _ => panic!("expected Block::Refinement"),
        }
    }

    #[test]
    fn parse_refinement_fallback_without_details() {
        let msg = serde_json::json!({
            "role": "custom",
            "customType": "refinement_outcome",
            "content": "Refinement complete: abc"
        });
        let b = parse_refinement_message(&msg, "12:05".into()).expect("fallback card");
        assert!(matches!(b, Block::Refinement { ref summary, ref scope, ref edits, ref time }
            if summary == "abc" && scope == "local" && edits.is_empty() && time == "12:05"));

        // Non-refinement custom messages stay untouched.
        let other = serde_json::json!({"role": "custom", "customType": "agent_message", "content": "hello"});
        assert!(parse_refinement_message(&other, String::new()).is_none());
    }

    struct RefProbe {
        app_ent: gpui_kit::Entity<PrimeAgentApp>,
        key: String,
        items: Vec<(String, String, String)>,
    }
    impl Render for RefProbe {
        fn render(&mut self, _: &mut gpui_kit::Window, cx: &mut Context<Self>) -> impl IntoElement {
            self.app_ent.update(cx, |app, acx| {
                let p = app.theme().clone();
                div()
                    .w(px(820.))
                    .p(px(12.))
                    .child(refinement_card(&p, &self.key, "Update deployment memory and skill docs", "local", &self.items, "09:19", acx))
                    .into_any_element()
            })
        }
    }

    #[gpui_kit::test]
    fn card_renders_and_header_click_toggles_open_state(cx: &mut TestAppContext) {
        cx.update(|cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
        });
        let (app_ent, _) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        let key = "test-ref-card-1".to_string();
        set_refinement_card_open(&key, true);
        let items = (0..6)
            .map(|i| ("update".to_string(), "memory".to_string(), format!("Memory entry title {}", i)))
            .collect::<Vec<_>>();
        let h = cx.add_window({
            let key = key.clone();
            move |_w, _cx| RefProbe { app_ent: app_ent.clone(), key: key.clone(), items }
        });
        let mut wcx = gpui_kit::VisualTestContext::from_window(h.into(), cx);
        wcx.simulate_resize(size(px(860.), px(640.)));
        wcx.run_until_parked();

        let s_card = format!("refinement-card-{}", key);
        let s_i3 = format!("refinement-item-{}-3", key);
        let s_i4 = format!("refinement-item-{}-4", key);
        let s_i5 = format!("refinement-item-{}-5", key);
        let s_more = format!("refinement-more-{}", key);
        let s_hdr = format!("refinement-header-{}", key);
        assert!(wcx.debug_bounds(Box::leak(s_card.clone().into_boxed_str())).is_some());
        assert!(wcx.debug_bounds(Box::leak(s_i3.clone().into_boxed_str())).is_some());
        // Compact preview caps at 4 visible items until "+ more" clicked.
        assert!(wcx.debug_bounds(Box::leak(s_i4.clone().into_boxed_str())).is_none());
        assert!(wcx.debug_bounds(Box::leak(s_more.clone().into_boxed_str())).is_some());

        let more_b = wcx.debug_bounds(Box::leak(s_more.clone().into_boxed_str())).unwrap();
        wcx.simulate_click(more_b.center(), gpui_kit::Modifiers::default());
        wcx.run_until_parked();
        assert!(wcx.debug_bounds(Box::leak(s_i5.clone().into_boxed_str())).is_some());

        let hdr_b = wcx.debug_bounds(Box::leak(s_hdr.clone().into_boxed_str())).expect("header bounds");
        wcx.simulate_click(hdr_b.center(), gpui_kit::Modifiers::default());
        wcx.run_until_parked();
        assert!(!refinement_card_is_open(&key));

        wcx.simulate_click(hdr_b.center(), gpui_kit::Modifiers::default());
        wcx.run_until_parked();
        assert!(refinement_card_is_open(&key));
    }

    #[gpui_kit::test]
    fn render_conversation_blocks_renders_refinement_card_and_toggles(cx: &mut TestAppContext) {
        cx.update(|app_cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(app_cx);
            crate::register_test_assets(app_cx);
            gpui_kit::init(app_cx);
        });
        let (app_ent, _) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));
        let leaf = "ref-virt-leaf";
        struct WrapConvRef {
            app: gpui_kit::Entity<PrimeAgentApp>,
        }
        impl gpui_kit::Render for WrapConvRef {
            fn render(&mut self, _w: &mut gpui_kit::Window, cx: &mut Context<Self>) -> impl gpui_kit::IntoElement {
                let inner: AnyElement = self.app.update(cx, |app, acx| {
                    crate::layout::render_conversation_blocks(app, "ref-virt-leaf", 0, acx).into_any_element()
                });
                div().w_full().h_full().p(px(8.)).child(inner)
            }
        }
        app_ent.update(cx, |a, acx| {
            let mut s = crate::mock::AgentSessionData::new_pending("ref-virt-sess", "C:/test");
            s.blocks.push(Block::Refinement {
                summary: "Update local wallhaven-daily deployment memory.".to_string(),
                scope: "local".to_string(),
                edits: vec![("update".into(), "memory".into(), "wallhaven-daily".into())],
                time: "09:19".to_string(),
            });
            a.sessions = vec![s];
            acx.notify();
        });
        let (view, wcx) = cx.add_window_view(|_w, _cx| WrapConvRef { app: app_ent.clone() });
        let _ = view;
        wcx.simulate_resize(size(px(900.), px(700.)));
        for _ in 0..3 {
            wcx.update(|w, acx| crate::test_redraw(w, acx));
            wcx.run_until_parked();
        }
        // `key` in layout is `<session_key>:<leaf_id>:0` and header selector is `refinement-header-<key>`.
        let rkey = crate::layout::block_ui_state_key("s0", leaf, 0);
        let hdr_sel = format!("refinement-header-{}", rkey);
        set_refinement_card_open(&rkey, true);
        wcx.update(|w, acx| crate::test_redraw(w, acx));
        wcx.run_until_parked();
        assert!(wcx.debug_bounds(Box::leak(hdr_sel.clone().into_boxed_str())).is_some(), "expected header {} in layout::render_conversation_blocks", hdr_sel);
        let hb = wcx.debug_bounds(Box::leak(hdr_sel.clone().into_boxed_str())).unwrap();
        wcx.simulate_click(hb.center(), gpui_kit::Modifiers::default());
        wcx.run_until_parked();
        assert!(!refinement_card_is_open(&rkey));
    }
}

#[cfg(test)]
mod format_hhmm_utf8_tests {
    use super::format_iso_hhmm;
    use serde_json::json;

    #[test]
    fn format_iso_hhmm_handles_valid_and_multibyte_utf8_without_panic() {
        assert_eq!(format_iso_hhmm(&json!("2026-12-29T23:05:12Z")), Some("23:05".to_string()));
        assert_eq!(format_iso_hhmm(&json!("2026T中文测试")), None);
        assert_eq!(format_iso_hhmm(&json!("2026T🚀🎉")), None);
        assert_eq!(format_iso_hhmm(&json!("2026T12:3")), None);
    }
}
