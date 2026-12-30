use gpui_kit::{div, prelude::*, px, FontWeight};
use crate::theme::ThemePalette;

/// Backward-compatible entry point used by existing call sites (`layout.rs` etc.).
pub fn render_session_loading_view(
    label: &str,
    error: Option<&str>,
    elapsed_secs: u64,
    p: &ThemePalette,
) -> gpui_kit::AnyElement {
    render_session_loading_view_ex(label, error, elapsed_secs, None, None, p)
}

/// Extended loading view with explicit stage text / loaded block count support.
/// `stage_hint` overrides the inferred stage label (e.g. `"Fetching history (120 blocks)"`).
/// `loaded_blocks` optionally reports how many history blocks have been rendered so far.
pub fn render_session_loading_view_ex(
    label: &str,
    error: Option<&str>,
    elapsed_secs: u64,
    stage_hint: Option<&str>,
    loaded_blocks: Option<usize>,
    p: &ThemePalette,
) -> gpui_kit::AnyElement {
    let accent = p.c(&p.accent);
    let muted = p.c(&p.text_muted);
    let secondary = p.c(&p.text_secondary);
    let primary = p.c(&p.text_primary);
    let err_col = p.c(&p.error);
    let warn_col = p.c(&p.warning);
    let card_bg = p.c(&p.bg_card);
    let subtle_border = p.c(&p.border_subtle);
    let is_err = error.is_some();

    // Three-phase progress model: Attach (0..4s) -> Fetching history (4..9s) -> Rendering (>=9s).
    // Explicit `loaded_blocks` > 0 implies we are already past attach into history/render.
    let active_step: usize = match loaded_blocks {
        Some(n) if n > 0 => 2,
        _ if elapsed_secs >= 9 => 2,
        _ if elapsed_secs >= 4 => 1,
        _ => 0,
    };
    let default_detail = match active_step {
        0 => "Attaching to daemon session and opening event stream",
        1 => "Fetching session history and pairing tool results",
        _ => "Reconciling live events and rendering transcript blocks",
    };
    let detail_text = stage_hint
        .map(str::to_string)
        .unwrap_or_else(|| {
            if let Some(n) = loaded_blocks.filter(|&n| n > 0) {
                format!("{} ({} blocks so far)", default_detail, n)
            } else {
                default_detail.to_string()
            }
        });

    let hover_bg = p.c(&p.bg_hover);
    let strong_border = p.c(&p.border_strong);
    let steps = ["Attach", "Load history", "Render"];
    let mut step_row = div()
        .flex()
        .flex_row()
        .flex_wrap()
        .items_center()
        .justify_center()
        .gap(px(6.));
    for (i, step_name) in steps.iter().enumerate() {
        let done = !is_err && i < active_step;
        let current = !is_err && i == active_step;
        let step_col = if is_err {
            muted
        } else if current {
            accent
        } else if done {
            p.c(&p.success)
        } else {
            muted
        };
        let mut pill = div()
            .px(px(9.))
            .py(px(3.))
            .rounded_full()
            .border_1()
            .border_color(if current { accent } else { subtle_border })
            .bg(if current { card_bg } else { p.c(&p.bg_elevated) })
            .flex()
            .flex_row()
            .items_center()
            .gap(px(4.))
            .text_size(px(10.5))
            .font_weight(if current { FontWeight::MEDIUM } else { FontWeight::NORMAL })
            .text_color(if current { primary } else { step_col });
        if done {
            pill = pill.child(crate::icons::icon("check", 10., step_col));
        }
        pill = pill.child(*step_name);
        step_row = step_row.child(pill);
        if i + 1 < steps.len() {
            step_row = step_row.child(crate::icons::icon("chevron-right", 10., muted));
        }
    }

    let make_retry_btn = |id_str: &'static str| {
        div()
            .id(id_str)
            .debug_selector(|| "session-loading-retry-btn".to_string())
            .mt(px(4.))
            .px(px(12.))
            .py(px(5.))
            .rounded(px(5.))
            .bg(card_bg)
            .border_1()
            .border_color(strong_border)
            .hover(move |s| s.bg(hover_bg).border_color(accent))
            .cursor_pointer()
            .flex()
            .flex_row()
            .items_center()
            .gap(px(6.))
            .text_size(px(11.5))
            .font_weight(FontWeight::MEDIUM)
            .text_color(primary)
            .on_click(move |_ev, _w, cx: &mut gpui_kit::App| {
                let handle = crate::MAIN_APP.with(|m| m.borrow().clone());
                if let Some(h) = handle {
                    let _ = h.update(cx, |this, acx| {
                        if let Some(notice) = crate::components::sidebar::optimistic_saved_open_notice() {
                            crate::components::sidebar::retry_open_saved_session(this, &notice.path, acx);
                        } else if let Some(ld) = this.session_loading.clone() {
                            if let Some(ref sp) = ld.session_path {
                                crate::components::sidebar::retry_open_saved_session(this, sp, acx);
                            } else {
                                crate::components::sidebar::click_session_optimistic_with(this, ld.agent_idx, false, acx);
                            }
                        }
                        acx.notify();
                    });
                }
                cx.stop_propagation();
            })
            .child(crate::icons::icon("refresh", 12., accent))
            .child("Retry")
    };

    let mut root = div()
        .id("session-loading-view")
        .debug_selector(|| "session-loading-view".to_string())
        .w_full().h_full()
        .flex().flex_col().items_center().justify_center().gap(px(12.))
        .px_6()
        .child(
            div()
                .w(px(40.)).h(px(40.)).rounded_full()
                .border_1().border_color(if is_err { err_col } else { accent })
                .flex().items_center().justify_center()
                .child(crate::icons::icon(if is_err { "x" } else { "refresh" }, 18., if is_err { err_col } else { accent }))
        )
        .child(
            div().text_size(px(13.)).font_weight(FontWeight::MEDIUM).text_color(secondary)
                .child(if is_err { format!("Could not wake {}", label) } else { format!("Waking {}...", label) })
        )
        .when_some(error.map(|e| e.to_string()), |d, msg| {
            d.child(
                div().max_w(px(440.)).text_size(px(11.)).text_color(err_col).text_center().child(msg)
            )
            .child(
                div().max_w(px(440.)).text_size(px(10.5)).text_color(muted).text_center()
                    .child("Background retries may still be running while the daemon hydrates this session.")
            )
            .child(make_retry_btn("session-loading-retry-err"))
        });

    if !is_err {
        root = root
            .child(step_row)
            .child(
                div().max_w(px(440.)).text_size(px(10.5)).text_color(muted).text_center()
                    .child(format!("{} ({}s)", detail_text, elapsed_secs))
            );
        if elapsed_secs >= 10 {
            root = root.child(
                div()
                    .max_w(px(460.))
                    .px_4().py_3()
                    .rounded(px(6.))
                    .bg(card_bg)
                    .border_1().border_color(subtle_border)
                    .flex().flex_col().items_center().gap_2()
                    .child(
                        div().flex().flex_row().items_center().gap_2()
                            .child(crate::icons::icon("clock", 13., warn_col))
                            .child(div().text_size(px(11.5)).font_weight(FontWeight::MEDIUM).text_color(warn_col)
                                .child(format!("Taking longer than expected ({}s)", elapsed_secs)))
                    )
                    .child(
                        div().text_size(px(11.)).text_color(secondary).text_center().child(
                            "The session may still be hydrating on the daemon, queued behind a busy Python kernel, or replaying a large transcript."
                        )
                    )
                    .child(make_retry_btn("session-loading-retry-stall"))
            );
        }
    }

    root.into_any_element()
}
