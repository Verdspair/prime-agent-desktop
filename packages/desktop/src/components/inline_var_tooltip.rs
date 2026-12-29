//! Non-clipped rich tooltip card for inline variable tokens in Python code cells.
//! Uses GPUI native `Window::set_tooltip` (rendered in the window absolute overlay layer,
//! so it is never clipped by card `overflow_hidden` or content masks), backed by the
//! standalone rich `VarHoverCardView` component instead of a plain-text `Tooltip`.
use std::cell::RefCell;
use std::rc::Rc;
use std::time::{Duration, Instant};
use gpui_kit::{prelude::*, AnyView, App, Window};
use crate::components::var_hover_card::{VarHoverCardView, VarHoverData};
use crate::theme::ThemePalette;
thread_local! {
    static VAR_TOOLTIP_VIEW_CACHE: RefCell<Option<(VarHoverData, String, AnyView)>> = const { RefCell::new(None) };
    /// Key of hovered inline variable token: (card_key, line_idx, range_start, range_end, var_name).
    static ACTIVE_VAR_TOOLTIP_KEY: RefCell<Option<(String, usize, usize, usize, String)>> = const { RefCell::new(None) };
    static LAST_TOOLTIP_REDRAW_AT: RefCell<Option<Instant>> = const { RefCell::new(None) };
}
/// Format tooltip string from a resolved `VarSummary` (never empty).
#[allow(dead_code)]
pub fn format_var_tooltip_text(summary: &crate::components::code_vars::VarSummary, context_hint: Option<&str>) -> String {
    let s = summary.tooltip_text(context_hint);
    if s.trim().is_empty() {
        format!("{} (click to inspect live value)", summary.name)
    } else {
        s
    }
}
/// Resolve the active theme palette from `MAIN_APP`, falling back to `ThemeRegistry` or bundled assets.
pub fn resolve_tooltip_palette(cx: &App) -> ThemePalette {
    let from_app = crate::MAIN_APP.with(|m| {
        let guard = m.borrow();
        let weak = guard.as_ref()?;
        let entity = weak.upgrade()?;
        Some(entity.read_with(cx, |app, _| app.theme().clone()))
    });
    if let Some(p) = from_app {
        return p;
    }
    if cx.has_global::<crate::ThemeRegistry>() {
        if let Some(p) = crate::ThemeRegistry::preset_list(cx).into_iter().next() {
            return p;
        }
    }
    for (key, content) in crate::bundled_assets_vec().iter() {
        if key.starts_with("themes/") && key.ends_with(".json") {
            if let Some(p) = crate::icons::load_theme_json(content) {
                return p;
            }
        }
    }
    // Last-resort minimal dark palette (only used in bare unit tests with no assets).
    crate::components::var_hover_card::default_test_palette(cx)
}
/// Build (or reuse from cache) the rich `VarHoverCardView` `AnyView`.
/// Cached by structured payload + theme name so repeated prepaints on the same variable
/// never rebuild the GPUI Entity every frame.
pub fn build_var_hover_card_view(data: &VarHoverData, _window: &mut Window, cx: &mut App) -> AnyView {
    let p = resolve_tooltip_palette(cx);
    VAR_TOOLTIP_VIEW_CACHE.with(|cache| {
        let mut c = cache.borrow_mut();
        if let Some((ref cached_data, ref cached_theme, ref cached_view)) = *c {
            if cached_data == data && cached_theme == &p.name {
                return cached_view.clone();
            }
        }
        let data_clone = data.clone();
        let v: AnyView = cx.new(|_| VarHoverCardView::new(data_clone, p.clone())).into();
        *c = Some((data.clone(), p.name, v.clone()));
        v
    })
}
/// Legacy plain-text builder signature kept for compatibility; now builds the rich card
/// parsed from `text` instead of a one-line `Tooltip::new`.
#[allow(dead_code)]
pub fn build_var_tooltip_view(text: &str, window: &mut Window, cx: &mut App) -> AnyView {
    let data = VarHoverData::from_tip_text(text);
    build_var_hover_card_view(&data, window, cx)
}
/// Rich entry point: accepts explicit structured fields so callers that already have
/// `name` / `type_label` / `repr_preview` do not rely on string splitting.
#[allow(dead_code)]
pub fn set_inline_var_tooltip_rich(
    card_key: String,
    line_idx: usize,
    range_start: usize,
    range_end: usize,
    data: VarHoverData,
    window: &mut Window,
    cx: &mut App,
) {
    let key = (card_key, line_idx, range_start, range_end, data.name.clone());
    show_card_tooltip(key, data, window, cx);
}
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
    let key = (card_key, line_idx, range_start, range_end, var_name.clone());
    let data = VarHoverData::from_tip_text_with_name(&tip_text, &var_name);
    show_card_tooltip(key, data, window, cx);
}
fn show_card_tooltip(
    key: (String, usize, usize, usize, String),
    data: VarHoverData,
    window: &mut Window,
    cx: &mut App,
) {
    ACTIVE_VAR_TOOLTIP_KEY.with(|s| *s.borrow_mut() = Some(key.clone()));
    let view = build_var_hover_card_view(&data, window, cx);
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
    // - throttled to >300ms, and each scheduled frame checks visibility before calling refresh,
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
    use crate::components::var_hover_card::{
        build_body_lines, display_cols, split_collection_items, wrap_line_cols, CARD_MAX_W,
        MAX_BODY_LINES,
    };
    use gpui_kit::Bounds;
    #[test]
    fn format_var_tooltip_text_never_empty() {
        let s = crate::components::code_vars::VarSummary {
            name: "cand_rvas".to_string(),
            type_label: "list".to_string(),
            repr_preview: "[1, 2]".to_string(),
        };
        assert_eq!(format_var_tooltip_text(&s, None), "cand_rvas: list = [1, 2]");
    }
    #[test]
    fn parses_standard_tip_text_and_source_hint() {
        let d = VarHoverData::from_tip_text("i2: int = 7967\nSource: cell 12");
        assert_eq!(d.name, "i2");
        assert_eq!(d.type_label, "int");
        assert_eq!(d.repr_preview, "7967");
        assert_eq!(d.context_hint.as_deref(), Some("cell 12"));
    }
    #[test]
    fn parses_dict_with_colon_and_equals_inside_values() {
        let d = VarHoverData::from_tip_text("cfg: dict = {'a': 'x = y', 'b': [1, 2]}");
        assert_eq!(d.name, "cfg");
        assert_eq!(d.type_label, "dict");
        assert_eq!(d.repr_preview, "{'a': 'x = y', 'b': [1, 2]}");
    }
    #[test]
    fn parses_loading_and_pipe_placeholders_with_fallback_name() {
        let d = VarHoverData::from_tip_text_with_name("foo_bar | click to inspect live value", "foo_bar");
        assert_eq!(d.name, "foo_bar");
        let d2 = VarHoverData::from_tip_text_with_name("g (value loading... click to inspect live value)", "g");
        assert_eq!(d2.name, "g");
        assert_eq!(d2.type_label, "object");
        assert!(d2.repr_preview.contains("value loading"));
    }
    #[test]
    fn wrap_never_breaks_utf8_and_respects_column_budget() {
        let inputs = [
            "a".repeat(5000),
            "变量名测试中文汉字".repeat(200),
            format!("prefix with spaces {} {}", "x".repeat(300), "y".repeat(200)),
            "a😀🚀漢字".repeat(120),
            "line1\n\n  indented continuation with trailing spaces   \nline3".to_string(),
        ];
        for input in inputs {
            let lines = wrap_line_cols(&input, 64);
            assert!(!lines.is_empty());
            for line in &lines {
                assert!(display_cols(line) <= 64, "line exceeds 64 cols: {}", line);
            }
            // Round-trip character preservation (ignoring inserted line breaks / trailing space trims)
            let non_space_orig: String = input.chars().filter(|c| !c.is_whitespace()).collect();
            let non_space_wrapped: String = lines.join("").chars().filter(|c| !c.is_whitespace()).collect();
            assert_eq!(non_space_orig, non_space_wrapped);
        }
    }
    #[test]
    fn splits_dict_and_list_into_readable_item_lines() {
        let dict = "{'alpha': 1, 'beta': [10, 20, 30], 'gamma': {'nested': True, 'x': 'a,b'}}";
        let items = split_collection_items(dict).expect("dict items");
        assert_eq!(items[0], "{");
        assert_eq!(items.last().map(String::as_str), Some("}"));
        assert_eq!(items.len(), 5); // open + 3 entries + close
        assert_eq!(items[1], "  'alpha': 1,");
        let short = "{'a': 1, 'b': 2}";
        let (short_lines, omitted) = build_body_lines(short, 96, MAX_BODY_LINES);
        assert_eq!(omitted, 0);
        assert_eq!(short_lines.len(), 1, "short dict stays inline");
        let huge_list = format!("[{}]", (0..500).map(|i| i.to_string()).collect::<Vec<_>>().join(", "));
        let (hl, omitted2) = build_body_lines(&huge_list, 96, MAX_BODY_LINES);
        assert!(hl.len() <= MAX_BODY_LINES);
        assert!(omitted2 > 0);
        for l in &hl {
            assert!(display_cols(l) <= 96);
        }
    }
    #[test]
    fn infers_len_hint_and_placeholder_types() {
        let d = VarHoverData::from_tip_text("nums: list = [1, 2, 3]");
        assert_eq!(crate::components::var_hover_card::structure_hint(&d.type_label, &d.repr_preview).as_deref(), Some("3 items"));
    }
    #[gpui_kit::test]
    fn rich_card_layout_never_exceeds_max_width_with_5000_char_token(cx: &mut gpui_kit::TestAppContext) {
        cx.update(|cx: &mut gpui_kit::App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
        });
        let huge_token = "ABCDEF0123456789".repeat(400); // 6400 unbroken ASCII chars
        let cjk_token = "超长中文字符串测试".repeat(200);
        let data = VarHoverData::new(
            "super_long_variable_name_without_breaks_0123456789abcdef",
            "DataFrame",
            huge_token.clone() + "\n" + &cjk_token + "\n" + "{'k': 'v'}",
            Some("cell 42 in very long context hint string that should not push width either".to_string()),
        );
        struct CardHost {
            data: VarHoverData,
        }
        impl gpui_kit::Render for CardHost {
            fn render(&mut self, _w: &mut gpui_kit::Window, cx: &mut gpui_kit::Context<Self>) -> impl gpui_kit::IntoElement {
                let p = crate::components::var_hover_card::default_test_palette(cx);
                gpui_kit::div()
                    .w(gpui_kit::px(800.))
                    .h(gpui_kit::px(700.))
                    .child(cx.new(|_| VarHoverCardView::new(self.data.clone(), p)))
            }
        }
        let (_view, vcx) = cx.add_window_view(|_w, _cx| CardHost { data });
        for _ in 0..4 {
            vcx.update(|w, cx| crate::test_redraw(w, cx));
            vcx.run_until_parked();
        }
        let b: Bounds<gpui_kit::Pixels> = vcx.debug_bounds("var-hover-card-root").expect("card root rendered");
        assert!(
            b.size.width.as_f32() <= CARD_MAX_W + 0.5,
            "card width {} exceeded max {}",
            b.size.width.as_f32(),
            CARD_MAX_W
        );
        assert!(b.size.height.as_f32() < 600.0, "card height {} too tall", b.size.height.as_f32());
        eprintln!("MEASURED_CARD_WIDTH={} HEIGHT={}", b.size.width.as_f32(), b.size.height.as_f32());
    }
}
