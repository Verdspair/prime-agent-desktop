//! Multi-daemon management panel embedded in Settings General / Daemons page.
//! Implements `daemons.list` rendering, optimistic zero-freezing `Switching...` state on
//! `daemons.connect`, inline alias editing (`daemonLabels` via `desktop.prefs.set`), and
//! honest error/rollback reporting. No blocking I/O on the UI thread.

#![allow(dead_code)]

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::Sizable;
use gpui_kit::{
    div, prelude::*, px, AppContext, Context, Entity, FontWeight, SharedString,
};

use crate::icons::icon;
use crate::state::PrimeAgentApp;

use super::settings_real::{
    self, connect_daemon, request_daemons_list, set_daemon_alias,
    DaemonEntry, DaemonRowStatus, LoadState, RealColors,
};

thread_local! {
    static ALIAS_INPUTS: std::cell::RefCell<std::collections::HashMap<String, Entity<InputState>>> =
        std::cell::RefCell::new(std::collections::HashMap::new());
    static ALIAS_EDITING_SOCKET: std::cell::RefCell<Option<String>> =
        const { std::cell::RefCell::new(None) };
}

pub fn reset_daemon_panel_state_for_test() {
    ALIAS_INPUTS.with(|m| m.borrow_mut().clear());
    ALIAS_EDITING_SOCKET.with(|s| *s.borrow_mut() = None);
}

pub fn render_daemon_manager_panel(
    _app: &mut PrimeAgentApp,
    c: &RealColors,
    daemons_state: LoadState,
    switching: bool,
    cx: &mut Context<PrimeAgentApp>,
) -> gpui_kit::Div {
    let (daemons, active_socket, last_err) = settings_real::settings_store_snapshot(|st| {
        (
            st.daemons.clone(),
            st.active_socket.clone(),
            if st.daemons_state == LoadState::Error {
                st.global_error.clone()
            } else {
                None
            },
        )
    });

    let loading_or_switching_banner: Option<gpui_kit::AnyElement> = if switching {
        Some(
            div()
                .id("daemon-switching-banner")
                .debug_selector(|| "daemon-switching-banner".to_string())
                .w_full()
                .p_2()
                .rounded(px(4.))
                .border_1()
                .border_color(c.accent)
                .bg(c.accent_soft)
                .flex()
                .items_center()
                .gap_2()
                .child(icon("refresh", 12., c.accent))
                .child(
                    div()
                        .text_size(px(11.5))
                        .text_color(c.accent)
                        .child("Switching daemon... UI remains responsive while reconnecting."),
                )
                .into_any_element(),
        )
    } else if daemons_state.is_loading() && daemons.is_empty() {
        Some(
            div()
                .id("daemons-loading-banner")
                .debug_selector(|| "daemons-loading-banner".to_string())
                .w_full()
                .p_2()
                .text_size(px(11.))
                .text_color(c.text_muted)
                .child("Loading daemons via daemons.list...")
                .into_any_element(),
        )
    } else {
        None
    };

    let mut list = div().w_full().flex().flex_col().gap_2();
    if daemons.is_empty() && !daemons_state.is_loading() {
        list = list.child(
            div()
                .id("daemons-empty")
                .w_full()
                .p_2()
                .text_size(px(11.))
                .text_color(c.text_muted)
                .child("No daemons reported yet. Click Refresh to run daemons.list."),
        );
    }

    for (idx, d) in daemons.iter().enumerate() {
        list = list.child(render_daemon_row(idx, d, &active_socket, switching, c, cx));
    }

    let mut card = div()
        .w_full()
        .flex()
        .flex_col()
        .gap_2p5()
        .p_3()
        .rounded(px(6.))
        .border_1()
        .border_color(c.border_subtle)
        .bg(c.bg_card)
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(settings_real::section_title("Multi-daemon connections", c))
                .child(
                    div()
                        .id("daemon-manager-refresh")
                        .debug_selector(|| "daemon-manager-refresh".to_string())
                        .cursor_pointer()
                        .px_2p5()
                        .h(px(26.))
                        .rounded(px(4.))
                        .border_1()
                        .border_color(c.border_strong)
                        .bg(c.bg_base)
                        .flex()
                        .items_center()
                        .gap_1()
                        .text_size(px(11.))
                        .text_color(c.text_primary)
                        .on_click(cx.listener(|_this, _, _window, cx| {
                            request_daemons_list(true);
                            cx.notify();
                        }))
                        .child(icon("refresh", 11., c.text_secondary))
                        .child("Refresh"),
                ),
        )
        .child(
            div()
                .text_size(px(10.5))
                .text_color(c.text_muted)
                .child("Connect switches only the GUI bridge to the chosen daemon; other daemons keep running."),
        );

    if let Some(b) = loading_or_switching_banner {
        card = card.child(b);
    }
    if let Some(err) = last_err {
        card = card.child(
            div()
                .id("daemons-list-error")
                .debug_selector(|| "daemons-list-error".to_string())
                .text_size(px(11.))
                .text_color(c.error)
                .child(err),
        );
    }
    card.child(list)
}

fn render_daemon_row(
    idx: usize,
    d: &DaemonEntry,
    active_socket: &str,
    any_switching: bool,
    c: &RealColors,
    cx: &mut Context<PrimeAgentApp>,
) -> gpui_kit::Stateful<gpui_kit::Div> {
    let is_connected = d.status == DaemonRowStatus::Connected
        || (d.status != DaemonRowStatus::Switching && !active_socket.is_empty() && active_socket == d.socket_path);
    let row_status_label = if d.status.is_switching() {
        "Switching...".to_string()
    } else {
        d.status.badge_label("Switching...")
    };
    let badge_color = match &d.status {
        DaemonRowStatus::Connected => c.success,
        DaemonRowStatus::Switching => c.accent,
        DaemonRowStatus::Reachable => c.text_muted,
        DaemonRowStatus::Error(_) => c.error,
    };
    let badge_bg = match &d.status {
        DaemonRowStatus::Connected => c.accent_soft,
        _ => c.bg_base,
    };

    let socket_c = d.socket_path.clone();
    let label_c = d.alias.clone();
    let alias_input = ensure_alias_input(&d.socket_path, &d.alias, cx);

    let connect_disabled = d.status.is_switching() || any_switching || is_connected;
    let connect_text = if d.status.is_switching() {
        "Switching..."
    } else if is_connected {
        "Connected"
    } else {
        "Connect"
    };
    let connect_bg = if is_connected { c.accent_soft } else { c.bg_base };
    let connect_border = if connect_disabled { c.border_subtle } else { c.accent };
    let connect_txt_color = if is_connected { c.accent } else if connect_disabled { c.text_faint } else { c.accent };

    let status_id = format!("daemon-row-status-{}", idx);
    let row_id = format!("daemon-row-{}", idx);
    let btn_id = format!("daemon-connect-btn-{}", idx);

    let mut row = div()
        .id(SharedString::from(row_id.clone()))
        .debug_selector(|| row_id.clone())
        .w_full()
        .p_2p5()
        .rounded(px(5.))
        .border_1()
        .border_color(if is_connected { c.accent } else { c.border_subtle })
        .bg(c.bg_base)
        .flex()
        .flex_col()
        .gap_2()
        .child(
            div()
                .w_full()
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap_1()
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap_1p5()
                                .child(icon("link", 12., c.text_muted))
                                .child(
                                    div()
                                        .id(SharedString::from(format!("daemon-name-{}", idx)))
                                        .text_size(px(12.))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(c.text_primary)
                                        .child(d.display_name()),
                                )
                                .child(
                                    div()
                                        .id(SharedString::from(format!("daemon-status-badge-{}", idx)))
                                        .debug_selector(|| {
                                            let state_key = match &d.status {
                                                DaemonRowStatus::Connected => "connected",
                                                DaemonRowStatus::Switching => "switching",
                                                _ => "reachable",
                                            };
                                            format!("daemon-status-{}-{}", state_key, idx)
                                        })
                                        .px_1p5()
                                        .py_0p5()
                                        .rounded(px(3.))
                                        .bg(badge_bg)
                                        .text_size(px(10.))
                                        .text_color(badge_color)
                                        .child(row_status_label),
                                ),
                        )
                        .child(
                            div()
                                .text_size(px(10.))
                                .text_color(c.text_muted)
                                .child(format!(
                                    "{}{}",
                                    d.short_name,
                                    match (d.pid, d.session_count) {
                                        (Some(pid), Some(sc)) => format!("  |  PID {}  |  {} sessions", pid, sc),
                                        (Some(pid), None) => format!("  |  PID {}", pid),
                                        (None, Some(sc)) => format!("  |  {} sessions", sc),
                                        _ => String::new(),
                                    }
                                )),
                        ),
                )
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_1p5()
                        .child(
                            div()
                                .id(SharedString::from(format!("daemon-edit-alias-{}", idx)))
                                .debug_selector(|| format!("daemon-edit-alias-{}", idx))
                                .cursor_pointer()
                                .px_2()
                                .h(px(26.))
                                .rounded(px(4.))
                                .border_1()
                                .border_color(c.border_subtle)
                                .bg(c.bg_card)
                                .flex()
                                .items_center()
                                .text_size(px(10.5))
                                .text_color(c.text_secondary)
                                .on_click(cx.listener({
                                    let socket_c = socket_c.clone();
                                    move |_this, _, _window, cx| {
                                        let currently = ALIAS_EDITING_SOCKET.with(|s| s.borrow().clone());
                                        let next = if currently.as_deref() == Some(socket_c.as_str()) {
                                            None
                                        } else {
                                            Some(socket_c.clone())
                                        };
                                        ALIAS_EDITING_SOCKET.with(|s| *s.borrow_mut() = next);
                                        cx.notify();
                                    }
                                }))
                                .child(icon("pencil", 10., c.text_muted)),
                        )
                        .child(
                            div()
                                .id(SharedString::from(btn_id.clone()))
                                .debug_selector(|| btn_id.clone())
                                .cursor_pointer()
                                .px_3()
                                .h(px(28.))
                                .rounded(px(4.))
                                .border_1()
                                .border_color(connect_border)
                                .bg(connect_bg)
                                .flex()
                                .items_center()
                                .gap_1()
                                .text_size(px(11.))
                                .text_color(connect_txt_color)
                                .on_click(cx.listener(move |_this, _, _window, cx| {
                                    let socket_now = socket_c.clone();
                                    // Re-read current switching guard at click time to prevent double-click races.
                                    let is_row_switching = settings_real::settings_store_snapshot(|st| {
                                        st.find_daemon(&socket_now).map(|d| d.status.is_switching()).unwrap_or(false)
                                            || st.is_switching()
                                    });
                                    if !is_row_switching {
                                        let _ = connect_daemon(&socket_now, None);
                                    }
                                    // 0ms UI response: notify immediately without waiting for RPC.
                                    cx.notify();
                                }))
                                .child(if d.status.is_switching() { icon("refresh", 11., c.accent) } else { icon("link", 11., connect_txt_color) })
                                .child(connect_text.to_string()),
                        ),
                ),
        )
        .when(
            ALIAS_EDITING_SOCKET.with(|s| s.borrow().as_deref() == Some(d.socket_path.as_str())),
            |r| {
                let socket_save = d.socket_path.clone();
                let ent_save = alias_input.clone();
                r.child(
                    div()
                        .w_full()
                        .flex()
                        .flex_row()
                        .gap_1p5()
                        .child({
                            let mut d = div().flex_1().min_w_0();
                            if let Some(ent) = &alias_input {
                                d = d.child(Input::new(ent).small().w_full().appearance(true).bordered(true));
                            }
                            d
                        })
                        .child(
                            div()
                                .id(SharedString::from(format!("daemon-alias-save-{}", idx)))
                                .debug_selector(|| format!("daemon-alias-save-{}", idx))
                                .cursor_pointer()
                                .px_2p5()
                                .h(px(26.))
                                .rounded(px(4.))
                                .bg(c.accent_soft)
                                .border_1()
                                .border_color(c.accent)
                                .flex()
                                .items_center()
                                .text_size(px(11.))
                                .text_color(c.accent)
                                .on_click(cx.listener(move |_this, _, _window, cx| {
                                    let val = ent_save.as_ref().map(|e| e.read(cx).value().to_string().trim().to_string()).unwrap_or_default();
                                    set_daemon_alias(&socket_save, &val);
                                    ALIAS_EDITING_SOCKET.with(|s| *s.borrow_mut() = None);
                                    cx.notify();
                                }))
                                .child("Save"),
                        ),
                )
            },
        );
    let _ = (label_c, status_id);
    if let Some(err) = d.error.clone().filter(|e| !e.trim().is_empty()) {
        row = row.child(
            div()
                .id(SharedString::from(format!("daemon-error-{}", idx)))
                .debug_selector(|| format!("daemon-error-{}", idx))
                .text_size(px(10.5))
                .text_color(c.error)
                .child(format!("Connect error: {}", err)),
        );
    }
    row
}

fn ensure_alias_input(socket: &str, initial: &str, cx: &mut Context<PrimeAgentApp>) -> Option<Entity<InputState>> {
    if let Some(ent) = ALIAS_INPUTS.with(|m| m.borrow().get(socket).cloned()) {
        return Some(ent);
    }
    let socket_owned = socket.to_string();
    let init_owned = initial.to_string();
    cx.defer(move |app_cx| {
        if ALIAS_INPUTS.with(|m| m.borrow().contains_key(&socket_owned)) {
            return;
        }
        for h in app_cx.windows() {
            let sock_c = socket_owned.clone();
            let init_c = init_owned.clone();
            let res = h.update(app_cx, |_r, window, app_cx| {
                let ent = app_cx.new(|cx| InputState::new(window, cx).placeholder("Alias label...").default_value(init_c));
                window
                    .subscribe(&ent, app_cx, move |emitter, ev: &InputEvent, _w, app_cx| {
                        if matches!(ev, InputEvent::PressEnter { .. }) {
                            let val = emitter.read(app_cx).value().to_string().trim().to_string();
                            set_daemon_alias(&sock_c, &val);
                            ALIAS_EDITING_SOCKET.with(|s| *s.borrow_mut() = None);
                            app_cx.refresh_windows();
                        }
                    })
                    .detach();
                ALIAS_INPUTS.with(|m| m.borrow_mut().insert(socket_owned.clone(), ent));
            });
            if res.is_ok() {
                break;
            }
        }
    });
    None
}
