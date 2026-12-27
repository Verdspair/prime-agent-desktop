use gpui_kit::{prelude::*, div, px, Context, Window, Render, KeyDownEvent};
use crate::state::PrimeAgentApp;
use crate::components::titlebar;
use crate::layout::render_node;

pub struct ComposerCallbacks {
    pub _private: (),
}

impl Render for PrimeAgentApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        crate::bridge_state::pump_bridge_events(self, cx);
        self.is_maximized = is_win_zoomed(_window);
        crate::components::titlebar::MAX_STATE.with(|m| m.set(self.is_maximized));
        let p = self.theme().clone();
        let mut tree = self.bundle.trees[self.preset_idx].clone();
        if let Some(zid) = &self.zoomed_leaf {
            if let Some(ln) = find_leaf_clone(&tree, zid) { tree = ln; }
        }
        let sidebar_open = self.sidebar_open;

        div()
            .size_full().overflow_hidden()
            .bg(p.c(&p.bg_window)).text_color(p.c(&p.text_primary)).font_family("Maple Mono NF CN")
            .relative()
            .flex().flex_col()
            .on_key_down(cx.listener(|this, ev: &KeyDownEvent, _window, cx| {
                let ks = &ev.keystroke;
                if ks.key.as_str() == "escape" {
                    this.handle_escape_real(cx);
                    cx.stop_propagation();
                    return;
                }
                if ks.modifiers.control && (ks.key == "," || ks.key.as_str() == ",") {
                    this.settings_open = !this.settings_open;
                    cx.notify();
                    return;
                }
                if ks.modifiers.alt {
                    match ks.key.as_str() {
                        "1" => { this.apply_preset(0, cx); return; }
                        "2" => { this.apply_preset(1, cx); return; }
                        "3" => { this.apply_preset(2, cx); return; }
                        "/" => { this.sidebar_open = !this.sidebar_open; cx.notify(); return; }
                        _ => {}
                    }
                }
            }))
            .child(crate::components::theme_canvas::render_theme_background_fill(&p))
            .child(titlebar::render_titlebar(&p, cx))
            .child(
                div().flex_1().w_full().min_w_0().min_h_0().overflow_hidden()
                    .flex().flex_row()
                    .when(sidebar_open, |d| {
                        d.child(
                            div()
                                .w(px(240.))
                                .h_full()
                                .flex_shrink_0()
                                .flex()
                                .flex_col()
                                .min_h_0()
                                .child(
                                    div()
                                        .flex_1()
                                        .min_h_0()
                                        .w_full()
                                        .overflow_hidden()
                                        .child(render_sidebar(self, cx).into_any_element())
                                )
                                .child(crate::layout::render_bridge_status_bar(self))
                        )
                    })
                    .child(
                        div().flex_1().h_full().min_w_0().p_2().overflow_hidden().flex().flex_col()
                            .child(render_node(self, &tree, cx))
                    )
            )
            .when(self.settings_open, |d| { let s_snap = self.settings.clone(); d.child(crate::components::settings::render_settings_modal(self, &s_snap, cx)) })
            .when(crate::components::image_view::OPEN_IMAGE_MODAL.with(|m| m.borrow().is_some()), |d| { if let Some(el) = crate::components::image_view::render_image_lightbox(self, cx) { d.child(el) } else { d } })
    }
}

fn render_sidebar(app: &PrimeAgentApp, cx: &mut Context<PrimeAgentApp>) -> impl IntoElement {
    crate::components::sidebar::render_sidebar(app, &app.sidebar_state, cx)
}

fn find_leaf_clone(n: &crate::state::TileNode, target: &str) -> Option<crate::state::TileNode> {
    match n {
        crate::state::TileNode::Leaf { id, .. } if id == target => Some(n.clone()),
        crate::state::TileNode::Split { first, second, .. } => find_leaf_clone(first, target).or_else(|| find_leaf_clone(second, target)),
        _ => None,
    }
}

fn is_win_zoomed(window: &gpui_kit::Window) -> bool {
    window.is_maximized()
}


