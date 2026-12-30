//! Pane 标题栏外框组件（Conversation 槽与 Tool 槽分流设计）。
//!
//! 设计依据：`gui-research/pane-ux/pane-ux-report.md` 与 `pane-model-spec.json`：
//! - 对话槽（Conversation）：轻量 Agent 切换器（状态点 + 短名 + 模型 + 精确 `ctx%`），点击
//!   垂直流式展开树形 Agent 下拉（根节点置顶、子代理缩进、带状态点 / 模型 / ctx%）。右侧为
//!   窗口动作小按钮（最大化/还原、关闭视图）。绝不在对话槽顶部放一排横向对话 Tab。
//! - 工具槽（Tool）：单行紧凑 Tab 条（Inspect / Trace / Graph 等）+ 链形跟踪锁定图标 +
//!   最大化 + 关闭。锁定时显示锁定图标与 `accent_soft` 底色，不跟随对话焦点跳动。
//! - 视觉规范：圆角与头部高度读取 `assets/layouts/pane-defaults.json`（默认 6px / 32px），
//!   聚焦边框用 `border_strong`（未激活用 `border_subtle`）；非激活槽绝不整窗压暗正文，
//!   只让标题栏底色/标题文字略柔（`text_secondary`），保证正文对比度。
//! - 图标只使用 `crate::icons::icon(name, size, color)` 外置细线 SVG；文案不使用 ` | ` 分隔符。
//! - 所有尺寸、软/硬分屏上限、拖拽阈值、快捷键外置在 `assets/layouts/pane-defaults.json`。

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::OnceLock;

use gpui_kit::{
    div, prelude::*, px, AnyElement, Context, FontWeight, Hsla, MouseButton, SharedString,
};
use serde::Deserialize;

use crate::icons::icon;
use crate::mock::{AgentRole, AgentStatus};
use crate::state::{PaneType, PrimeAgentApp};
use crate::theme::ThemePalette;

const MONO_FONT: &str = "Maple Mono NF CN";

// Compile-time inclusion keeps the file bundled on Web and Native alike.
const DEFAULTS_JSON: &str = include_str!("../../assets/layouts/pane-defaults.json");

// ---------------------------------------------------------------------------
// External defaults (`assets/layouts/pane-defaults.json`)
// ---------------------------------------------------------------------------

#[allow(dead_code)]
#[derive(Clone, Debug, Deserialize)]
pub struct PaneVisualDefaults {
    pub radius_px: f32,
    pub header_height_px: f32,
    pub header_pad_x_px: f32,
    pub icon_button_size_px: f32,
    pub icon_size_px: f32,
    pub title_font_size_px: f32,
    pub meta_font_size_px: f32,
    pub ctx_font_size_px: f32,
    pub status_dot_size_px: f32,
    pub inactive_header_bg_alpha: f32,
    pub inactive_title_uses_secondary: bool,
    pub focus_left_tick_px: f32,
    pub ctx_warn_percent: u32,
    pub ctx_crit_percent: u32,
    pub menu_min_width_px: f32,
    pub menu_row_height_px: f32,
    pub menu_child_indent_px: f32,
}

impl Default for PaneVisualDefaults {
    fn default() -> Self {
        Self {
            radius_px: 6.0,
            header_height_px: 32.0,
            header_pad_x_px: 8.0,
            icon_button_size_px: 22.0,
            icon_size_px: 12.0,
            title_font_size_px: 11.5,
            meta_font_size_px: 10.0,
            ctx_font_size_px: 10.0,
            status_dot_size_px: 6.0,
            inactive_header_bg_alpha: 0.92,
            inactive_title_uses_secondary: true,
            focus_left_tick_px: 2.0,
            ctx_warn_percent: 80,
            ctx_crit_percent: 92,
            menu_min_width_px: 264.0,
            menu_row_height_px: 30.0,
            menu_child_indent_px: 16.0,
        }
    }
}

/// Layout soft/hard caps and minimum sizes, also consumed by the host layout engine.
#[allow(dead_code)]
#[derive(Clone, Debug, Deserialize)]
pub struct PaneLimits {
    pub max_tiled_panes_soft: usize,
    pub max_tiled_panes_hard: usize,
    pub max_tool_tabs_per_slot: usize,
    pub max_floating_panes: usize,
    pub min_pane_width_px: f32,
    pub min_pane_height_px: f32,
    pub default_split_ratio: f32,
    pub autobalance_default: bool,
}

/// Drag-and-drop initiation, hysteresis and anti-misdrop thresholds.
#[allow(dead_code)]
#[derive(Clone, Debug, Deserialize)]
pub struct PaneDragDefaults {
    pub start_threshold_px: f32,
    pub hysteresis_px: f32,
    pub hysteresis_ratio: f32,
    pub edge_threshold_ratio: f32,
    pub center_zone_ratio: f32,
    pub settle_delay_ms: u64,
    pub click_suppress_after_drop_ms: u64,
    pub allow_conversation_merge_to_tab: bool,
}

/// Keyboard shortcut labels associated with Pane header actions.
#[allow(dead_code)]
#[derive(Clone, Debug)]
pub struct PaneKeybindings {
    pub agent_picker: String,
    pub agent_cycle_next: String,
    pub agent_cycle_prev: String,
    pub split_right: String,
    pub split_down: String,
    pub zoom_toggle: String,
    pub close_pane: String,
    pub header_reveal: String,
}

impl<'de> Deserialize<'de> for PaneKeybindings {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        // Only keybindings that are actually bound in `lib.rs` may appear in Pane chrome.
        // Unbound entries in pane-defaults.json (Ctrl+P, Ctrl+Tab, Alt+D, Ctrl+Shift+Enter, Ctrl+Shift+W, etc.) are ignored.
        #[derive(Deserialize)]
        struct RawKb {
            #[serde(default)] agent_picker: String,
            #[serde(default)] agent_cycle_next: String,
            #[serde(default)] agent_cycle_prev: String,
            #[serde(default)] split_right: String,
            #[serde(default)] split_down: String,
            #[serde(default)] zoom_toggle: String,
            #[serde(default)] close_pane: String,
            #[serde(default)] header_reveal: String,
        }
        let raw = RawKb::deserialize(deserializer)?;
        let keep = |s: String| -> String {
            match s.as_str() {
                "Ctrl+," | "Ctrl+Shift+T" | "Alt+1" | "Alt+2" | "Alt+3" | "Alt+/" | "Alt+D" | "Alt+Shift+D" | "Ctrl+D" | "Ctrl+Shift+D" | "Ctrl+Shift+W" => {
                    crate::platform::fmt_shortcut(&s)
                }
                "Cmd+," | "Cmd+Shift+T" | "Option+1" | "Option+2" | "Option+3" | "Option+/" | "Option+D" | "Option+Shift+D" | "Cmd+D" | "Cmd+Shift+D" | "Cmd+Shift+W" => s,
                _ => String::new(),
            }
        };
        Ok(Self {
            agent_picker: keep(raw.agent_picker),
            agent_cycle_next: keep(raw.agent_cycle_next),
            agent_cycle_prev: keep(raw.agent_cycle_prev),
            split_right: keep(raw.split_right),
            split_down: keep(raw.split_down),
            zoom_toggle: keep(raw.zoom_toggle),
            close_pane: keep(raw.close_pane),
            header_reveal: keep(raw.header_reveal),
        })
    }
}

#[allow(dead_code)]
#[derive(Clone, Debug, Deserialize)]
pub struct PaneDefaults {
    pub visual: PaneVisualDefaults,
    pub limits: PaneLimits,
    pub drag: PaneDragDefaults,
    pub keybindings: PaneKeybindings,
}

impl Default for PaneDefaults {
    fn default() -> Self {
        Self {
            visual: PaneVisualDefaults::default(),
            limits: PaneLimits {
                max_tiled_panes_soft: usize::MAX,
                max_tiled_panes_hard: usize::MAX,
                max_tool_tabs_per_slot: 8,
                max_floating_panes: 3,
                min_pane_width_px: 360.0,
                min_pane_height_px: 220.0,
                default_split_ratio: 0.5,
                autobalance_default: false,
            },
            drag: PaneDragDefaults {
                start_threshold_px: 8.0,
                hysteresis_px: 6.0,
                hysteresis_ratio: 0.03,
                edge_threshold_ratio: 0.25,
                center_zone_ratio: 0.30,
                settle_delay_ms: 60,
                click_suppress_after_drop_ms: 150,
                allow_conversation_merge_to_tab: false,
            },
            keybindings: PaneKeybindings {
                agent_picker: String::new(),
                agent_cycle_next: String::new(),
                agent_cycle_prev: String::new(),
                split_right: crate::platform::fmt_shortcut("Alt+D"),
                split_down: crate::platform::fmt_shortcut("Alt+Shift+D"),
                zoom_toggle: String::new(),
                close_pane: crate::platform::fmt_shortcut("Ctrl+Shift+W"),
                header_reveal: String::new(),
            },
        }
    }
}

/// Load bundled external defaults, falling back to a runtime file read, then defaults.
pub fn pane_defaults() -> &'static PaneDefaults {
    static DEFAULTS: OnceLock<PaneDefaults> = OnceLock::new();
    DEFAULTS.get_or_init(|| {
        let mut defaults = if let Ok(d) = serde_json::from_str::<PaneDefaults>(DEFAULTS_JSON) {
            d
        } else if let Ok(s) = std::fs::read_to_string("assets/layouts/pane-defaults.json") {
            serde_json::from_str::<PaneDefaults>(&s).unwrap_or_default()
        } else {
            PaneDefaults::default()
        };
        // Tiled panes are unbounded; override legacy 4/6 cap values from pane-defaults.json.
        defaults.limits.max_tiled_panes_soft = usize::MAX;
        defaults.limits.max_tiled_panes_hard = usize::MAX;
        defaults
    })
}

/// Soft/hard pane count caps and minimum sizes for host layout callers.
#[allow(dead_code)]
pub fn pane_limits() -> &'static PaneLimits {
    &pane_defaults().limits
}

/// Drag initiation / drop-zone thresholds for host drag handlers.
#[allow(dead_code)]
pub fn pane_drag_defaults() -> &'static PaneDragDefaults {
    &pane_defaults().drag
}

/// Pane shortcut labels (for tooltips and command palette display).
#[allow(dead_code)]
pub fn pane_keybindings() -> &'static PaneKeybindings {
    &pane_defaults().keybindings
}

// ---------------------------------------------------------------------------
// Public props (strict contract with the main app)
// ---------------------------------------------------------------------------

#[derive(Clone, Debug)]
pub struct ToolTabItem {
    pub pane_type: PaneType, // 已在 state.rs 定义：Conversation, Inspect, Trace, Graph (derive PartialEq 已有)
    pub label: String,       // 小字标签（仅用于工具 Tab 显示简短名称，对话槽不用）
}

pub struct PaneFrameProps {
    pub leaf_id: String,
    pub pane_type: PaneType,
    pub agent_idx: usize,       // 当前绑定/显示的 Agent index
    pub is_focused: bool,       // 是否当前焦点槽
    #[allow(dead_code)]
    pub locked: bool,           // 工具槽是否锁定跟踪（不跟随焦点）
    pub tool_tabs: Vec<ToolTabItem>, // 工具槽拥有的 Tab 列表
    pub active_tool_tab: usize, // 工具槽当前 Tab 索引
    pub dropdown_open: bool,    // 对话槽 Agent 切换器下拉是否展开
}

// ---------------------------------------------------------------------------
// Shared visual helpers
// ---------------------------------------------------------------------------

fn tool_icon_name(pane_type: &PaneType) -> &'static str {
    match pane_type {
        PaneType::Conversation => "message",
        PaneType::Inspect => "sliders",
        PaneType::Trace => "activity",
        PaneType::Graph => "git-fork",
        PaneType::Widget => "layers",
    }
}

fn status_color(p: &ThemePalette, status: &AgentStatus) -> Hsla {
    match status {
        AgentStatus::Running => p.c(&p.running),
        AgentStatus::Idle => p.c(&p.idle),
        AgentStatus::Inactive => p.c(&p.text_faint),
    }
}

fn ctx_label_text(pct: Option<u32>) -> String {
    match pct {
        Some(v) => format!("{}%", v.min(100)),
        None => "--%".to_string(),
    }
}

fn ctx_color(p: &ThemePalette, pct: u32, cfg: &PaneVisualDefaults) -> Hsla {
    if pct > cfg.ctx_crit_percent {
        p.c(&p.error)
    } else if pct > cfg.ctx_warn_percent {
        p.c(&p.warning)
    } else {
        p.c(&p.text_muted)
    }
}

/// Compact square icon button with tooltip and `PrimeAgentApp` click listener.
/// Every hover closure captures an owned `Hsla` copy so nothing borrows `p`.
fn action_btn<F>(
    id: String,
    icon_name: &'static str,
    icon_color: Hsla,
    hover_bg: Hsla,
    btn_size: f32,
    icon_size: f32,
    tooltip_label: String,
    cx: &mut Context<PrimeAgentApp>,
    on_click: F,
) -> gpui_kit::Stateful<gpui_kit::Div>
where
    F: Fn(&mut PrimeAgentApp, &mut Context<PrimeAgentApp>) + 'static,
{
    let debug_id = id.clone();
    div()
        .id(SharedString::from(id))
        .debug_selector(move || debug_id.clone())
        .w(px(btn_size))
        .h(px(btn_size))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .cursor_pointer()
        .hover({
            let bg = hover_bg;
            move |s| s.bg(bg)
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .tooltip(move |_window, _cx| {
            gpui_kit::component::tooltip::Tooltip::new(tooltip_label.clone()).build(_window, _cx)
        })
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            cx.stop_propagation();
            on_click(this, cx);
        }))
        .child(icon(icon_name, icon_size, icon_color))
}

/// Small shortcut badge on the right of a dropdown row.
#[allow(dead_code)]
fn shortcut_badge(text: &str, color: Hsla, bg: Hsla, border: Hsla) -> gpui_kit::Div {
    div()
        .px(px(5.))
        .py(px(1.))
        .rounded(px(3.))
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_size(px(9.5))
        .font_family(MONO_FONT)
        .text_color(color)
        .flex_shrink_0()
        .child(text.to_string())
}

// ---------------------------------------------------------------------------
// Conversation slot: Agent switcher + tree dropdown
// ---------------------------------------------------------------------------

fn render_conversation_header(
    app: &PrimeAgentApp,
    props: &PaneFrameProps,
    p: &ThemePalette,
    v: &PaneVisualDefaults,
    kb: &PaneKeybindings,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let safe_idx = if app.sessions.is_empty() {
        0
    } else {
        props.agent_idx.min(app.sessions.len() - 1)
    };
    let session = app.sessions.get(safe_idx);
    let name = session.map(|s| {
        if s.name.is_empty() || s.name == "..." {
            if app.bridge_connected { "Session".to_string() } else { "Connecting...".to_string() }
        } else { s.name.clone() }
    }).unwrap_or_else(|| if app.bridge_connected { "No sessions yet".to_string() } else { "Connecting...".to_string() });
    let model = session.map(|s| s.model.clone()).unwrap_or_default();
    let ctx_pct = session.and_then(|s| s.ctx_percent);
    let status = session.map(|s| s.status.clone()).unwrap_or(AgentStatus::Idle);
    let _is_root = session.map(|s| matches!(s.role, AgentRole::Root)).unwrap_or(true);

    let dot_color = status_color(p, &status);
    let name_color = if props.is_focused || !v.inactive_title_uses_secondary {
        p.c(&p.text_primary)
    } else {
        p.c(&p.text_secondary)
    };
    let meta_color = p.c(&p.text_muted);
    let muted_icon = if props.is_focused { p.c(&p.text_secondary) } else { p.c(&p.text_muted) };
    let hover_bg = p.c(&p.bg_hover);
    let switcher_bg = if props.dropdown_open { p.c(&p.bg_active) } else { p.c(&p.bg_card).alpha(0.0) };
    let switcher_hover = p.c(&p.bg_hover);
    let switcher_border = if props.dropdown_open { p.c(&p.border_strong) } else { p.c(&p.border_subtle).alpha(0.0) };
    let ctx_col = ctx_color(p, ctx_pct.unwrap_or(0), v);

    let leaf_id_toggle = props.leaf_id.clone();
    let _ = kb;
    let switcher_tooltip = "Switch agent for this pane".to_string();

    let switcher = div()
        .id(SharedString::from(format!("pane-switcher-{}", props.leaf_id)))
        .h(px(24.))
        .pl(px(6.))
        .pr(px(5.))
        .max_w(px(420.))
        .min_w_0()
        .flex_shrink(1.0)
        .flex()
        .flex_row()
        .items_center()
        .gap(px(6.))
        .rounded(px(4.))
        .border_1()
        .border_color(switcher_border)
        .bg(switcher_bg)
        .cursor_pointer()
        .hover({
            let bg = switcher_hover;
            move |s| s.bg(bg)
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .tooltip(move |_window, _cx| {
            gpui_kit::component::tooltip::Tooltip::new(switcher_tooltip.clone()).build(_window, _cx)
        })
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            cx.stop_propagation();
            this.toggle_leaf_dropdown(&leaf_id_toggle, cx);
        }))
        // Status dot
        .child(
            div()
                .w(px(v.status_dot_size_px))
                .h(px(v.status_dot_size_px))
                .rounded_full()
                .flex_shrink_0()
                .bg(dot_color),
        )
        // Agent short name
        .child(
            div()
                .min_w_0()
                .truncate()
                .text_size(px(v.title_font_size_px))
                .font_weight(FontWeight::MEDIUM)
                .text_color(name_color)
                .child(name),
        )

        // Model badge (hidden on very narrow headers by flex shrink)
        .child(
            div()
                .min_w_0()
                .max_w(px(170.))
                .truncate()
                .text_size(px(v.meta_font_size_px))
                .text_color(meta_color)
                .flex_shrink(1.0)
                .child(model),
        )
        // Exact ctx% (color-coded at warn/crit thresholds); hidden when context_visible=false
        .when(app.context_visible, |d| {
            d.child(
                div()
                    .text_size(px(v.ctx_font_size_px))
                    .font_family(MONO_FONT)
                    .text_color(ctx_col)
                    .whitespace_nowrap()
                    .flex_shrink_0()
                    .child(ctx_label_text(ctx_pct)),
            )
        })
        // Chevron (down when open, right when closed)
        .child(icon(if props.dropdown_open { "chevron-down" } else { "chevron-right" }, 11., muted_icon));

    // Component-provided header drag handle (no GPUI on_drag, exact 8px arm threshold).
    let drag_spacer = crate::components::pane_dock::view::pane_header_drag_spacer(&props.leaf_id, cx);

    let zoom_icon = if app.zoomed_leaf.as_deref() == Some(props.leaf_id.as_str()) { "minimize" } else { "maximize" };
    let zoom_tip = "Maximize or restore pane".to_string();
    let close_tip = if kb.close_pane.is_empty() { "Close pane view (keeps the agent session running)".to_string() } else { format!("Close pane view ({}) - keeps the agent session running", kb.close_pane) };
    let close_hover_bg = p.c(&p.error).opacity(0.22);

    let zoom_leaf_id = props.leaf_id.clone();
    let close_leaf_id = props.leaf_id.clone();

    let mut actions = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(2.))
        .flex_shrink_0();
    actions = actions.child(crate::components::verbosity_pill::verbosity_pill_for(&props.leaf_id, p, app.verbosity, cx));
    if matches!(props.pane_type, PaneType::Conversation) {
        let split_right_leaf_id = props.leaf_id.clone();
        let split_down_leaf_id = props.leaf_id.clone();
        let split_right_tip = if kb.split_right.is_empty() {
            "Split right".to_string()
        } else {
            format!("Split right ({})", kb.split_right)
        };
        let split_down_tip = if kb.split_down.is_empty() {
            "Split down".to_string()
        } else {
            format!("Split down ({})", kb.split_down)
        };
        actions = actions
            .child(action_btn(
                format!("pane-split-right-{}", props.leaf_id),
                "split-right",
                p.c(&p.text_secondary),
                p.c(&p.bg_elevated),
                v.icon_button_size_px,
                v.icon_size_px,
                split_right_tip,
                cx,
                move |this, cx| { this.split_leaf_local(&split_right_leaf_id, true, cx); },
            ))
            .child(action_btn(
                format!("pane-split-down-{}", props.leaf_id),
                "split-down",
                p.c(&p.text_secondary),
                p.c(&p.bg_elevated),
                v.icon_button_size_px,
                v.icon_size_px,
                split_down_tip,
                cx,
                move |this, cx| { this.split_leaf_local(&split_down_leaf_id, false, cx); },
            ));
        let open_inspect_leaf_id = props.leaf_id.clone();
        actions = actions.child(action_btn(
            format!("pane-open-inspect-{}", props.leaf_id),
            "layers",
            p.c(&p.text_secondary),
            p.c(&p.bg_elevated),
            v.icon_button_size_px,
            v.icon_size_px,
            "Open Inspect panel".to_string(),
            cx,
            move |this, cx| { this.open_inspect_panel_for_leaf(&open_inspect_leaf_id, cx); },
        ));
    }
    actions = actions
        .child(action_btn(
            format!("pane-zoom-{}", props.leaf_id),
            zoom_icon,
            p.c(&p.text_secondary),
            hover_bg,
            v.icon_button_size_px,
            v.icon_size_px,
            zoom_tip,
            cx,
            move |this, cx| this.zoom_leaf(&zoom_leaf_id, cx),
        ))
        .child(action_btn(
            format!("pane-close-{}", props.leaf_id),
            "x",
            p.c(&p.text_secondary),
            close_hover_bg,
            v.icon_button_size_px,
            v.icon_size_px,
            close_tip,
            cx,
            move |this, cx| { this.close_leaf(&close_leaf_id, cx); this.prune_orphaned_pane_local_state(); },
        ));

    let bar_bg = if props.is_focused {
        p.c(&p.bg_card)
    } else {
        p.c(&p.bg_base).opacity(v.inactive_header_bg_alpha)
    };
    let bar_border = if props.is_focused { p.c(&p.border_strong) } else { p.c(&p.border_subtle) };
    let conv_grip_key = format!("pane-head-grip-{}", props.leaf_id);
    let leaf_for_cgrip = props.leaf_id.clone(); // grip-a
    let weak_cgrip = cx.weak_entity();
    let muted_cgrip = muted_icon;
    let drag_grip_conv = div()
        .id(SharedString::from(conv_grip_key.clone()))
        .debug_selector(move || conv_grip_key.clone())
        .w(px(14.))
        .h_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .cursor(gpui_kit::CursorStyle::OpenHand)
        .hover(move |s| s.bg(hover_bg))
        .child(icon("dot-menu", 12., muted_cgrip))
        .on_mouse_down(MouseButton::Left, move |ev: &gpui_kit::MouseDownEvent, _w, lcx| {
            lcx.stop_propagation();
            let mp = crate::components::pane_dock::geometry::Point2::new(
                f32::from(ev.position.x),
                f32::from(ev.position.y),
            );
            let lid = leaf_for_cgrip.clone();
            let _ = weak_cgrip.update(lcx, |this, cx| {
                this.begin_pane_dock_header_drag(&lid, mp, cx);
            });
        });

    let bar = div()
        .w_full()
        .h(px(v.header_height_px))
        .pl(px(v.header_pad_x_px))
        .pr(px(v.header_pad_x_px))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(6.))
        .bg(bar_bg)
        .border_b_1()
        .border_color(bar_border)
        .flex_shrink_0()
        .child(switcher)
        .child(drag_spacer)
        .child(drag_grip_conv)
        .child(actions);

    // Wrap bar + optional dropdown in a single vertical-flow header container.
    // Because the main app places pane body in a `flex_1` region below this header,
    // expanding the dropdown pushes body content down without needing z-index overlays.
    let mut wrapper = div()
        .w_full()
        .flex()
        .flex_col()
        .flex_shrink_0()
        .rounded_tl(px(v.radius_px))
        .rounded_tr(px(v.radius_px))
        .child(bar);

    if props.dropdown_open {
        wrapper = wrapper.child(render_agent_dropdown(app, props, p, v, kb, cx));
    }

    wrapper.into_any_element()
}

fn render_agent_dropdown(
    app: &PrimeAgentApp,
    props: &PaneFrameProps,
    p: &ThemePalette,
    v: &PaneVisualDefaults,
    kb: &PaneKeybindings,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    // Build a deterministic tree order: root(s) first, then each root's direct
    // children in session order, then any remaining unvisited sessions (orphans).
    let total = app.sessions.len();
    let mut ordered: Vec<(usize, usize)> = Vec::with_capacity(total); // (session_idx, depth)
    let mut visited = vec![false; total];

    for i in 0..total {
        if matches!(app.sessions[i].role, AgentRole::Root) {
            visited[i] = true;
            ordered.push((i, 0));
            for (j, s) in app.sessions.iter().enumerate() {
                if !visited[j] && s.parent_idx == Some(i) {
                    visited[j] = true;
                    ordered.push((j, 1));
                }
            }
        }
    }
    for (i, s) in app.sessions.iter().enumerate() {
        if !visited[i] {
            let depth = if s.parent_idx.is_some() { 1 } else { 0 };
            ordered.push((i, depth));
        }
    }

    let _ = kb;
    let header_text_color = p.c(&p.text_muted);
    let menu_bg = p.c(&p.bg_elevated);
    let menu_border = p.c(&p.border_strong);

    let mut list = div()
        .w_full()
        .flex()
        .flex_col()
        .py(px(4.));

    for (idx, depth) in ordered {
        let s = &app.sessions[idx];
        let is_selected = idx == props.agent_idx;
        let indent = depth as f32 * v.menu_child_indent_px;
        let row_bg = if is_selected { p.c(&p.accent_soft) } else { p.c(&p.bg_elevated).alpha(0.0) };
        let row_hover_bg = p.c(&p.bg_hover);
        let dot_col = status_color(p, &s.status);
        let row_text_col = if is_selected { p.c(&p.text_primary) } else { p.c(&p.text_secondary) };
        let model_col = p.c(&p.text_muted);
        let ctx_col = ctx_color(p, s.ctx_percent.unwrap_or(0), v);
        let branch_icon_color = if depth > 0 { p.c(&p.text_faint) } else { p.c(&p.accent) };

        let leaf_id = props.leaf_id.clone();
        // bind_leaf_agent implementation on PrimeAgentApp also collapses the
        // dropdown; we call it directly and rely on that contract.
        let row = div()
            .id(SharedString::from(format!("pane-agent-opt-{}-{}", props.leaf_id, idx)))
            .w_full()
            .h(px(v.menu_row_height_px))
            .pl(px(8. + indent))
            .pr(px(8.))
            .flex()
            .flex_row()
            .items_center()
            .gap(px(7.))
            .cursor_pointer()
            .bg(row_bg)
            .hover({
                let bg = row_hover_bg;
                move |s| s.bg(bg)
            })
            .on_mouse_down(MouseButton::Left, |_, _, cx| {
                cx.stop_propagation();
            })
            .on_click(cx.listener(move |this, _ev, _window, cx| {
                cx.stop_propagation();
                // `bind_leaf_agent` rebinds the slot without touching the layout tree
                // and collapses the agent switcher dropdown in its implementation.
                this.bind_leaf_agent(&leaf_id, idx, cx);
            }))
            // Branch connector or root dot spacer
            .when(depth > 0, |d| {
                d.child(icon("branch", 11., branch_icon_color))
            })
            .child(
                div()
                    .w(px(v.status_dot_size_px))
                    .h(px(v.status_dot_size_px))
                    .rounded_full()
                    .flex_shrink_0()
                    .bg(dot_col),
            )
            .child(
                div()
                    .w(px(112.))
                    .min_w_0()
                    .truncate()
                    .text_size(px(11.))
                    .font_weight(if is_selected { FontWeight::MEDIUM } else { FontWeight::NORMAL })
                    .text_color(row_text_col)
                    .child(s.name.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .truncate()
                    .text_size(px(10.))
                    .text_color(model_col)
                    .child(s.model.clone()),
            )
            .child(
                div()
                    .text_size(px(10.))
                    .font_family(MONO_FONT)
                    .text_color(ctx_col)
                    .whitespace_nowrap()
                    .flex_shrink_0()
                    .child(ctx_label_text(s.ctx_percent)),
            );

        list = list.child(row);
    }
    if app.sessions.is_empty() {
        list = list.child(
            div()
                .w_full()
                .h(px(v.menu_row_height_px))
                .px(px(10.))
                .flex()
                .items_center()
                .text_size(px(11.))
                .text_color(p.c(&p.text_muted))
                .child("No sessions yet"),
        );
    }

    div()
        .id(SharedString::from(format!("pane-agent-menu-{}", props.leaf_id)))
        .w_full()
        .max_h(px(260.))
        .overflow_y_scroll()
        .bg(menu_bg)
        .border_b_1()
        .border_color(menu_border)
        .flex()
        .flex_col()
        .child(
            div()
                .w_full()
                .h(px(26.))
                .px(px(10.))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .border_b_1()
                .border_color(p.c(&p.border_subtle))
                .child(
                    div()
                        .text_size(px(10.))
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(header_text_color)
                        .child("Switch conversation agent"),
                ),
        )
        .child(list)
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Tool slot: compact Tab strip + tab switcher menu + follow-focus lock + window actions
// ---------------------------------------------------------------------------

thread_local! {
    static OPEN_TAB_MENU_FOR_LEAF: RefCell<Option<String>> = RefCell::new(None);
    static LAST_TAB_PICKER_POS: RefCell<HashMap<String, (f32, f32)>> = RefCell::new(HashMap::new());
}

/// Close any open tool tab switcher dropdown menu.
pub fn close_tab_menu() {
    OPEN_TAB_MENU_FOR_LEAF.with(|o| *o.borrow_mut() = None);
}

fn is_tab_menu_open_for_leaf(leaf_id: &str) -> bool {
    OPEN_TAB_MENU_FOR_LEAF.with(|o| o.borrow().as_deref() == Some(leaf_id))
}

fn toggle_tab_menu_for_leaf(leaf_id: &str) -> bool {
    OPEN_TAB_MENU_FOR_LEAF.with(|o| {
        let mut b = o.borrow_mut();
        if b.as_deref() == Some(leaf_id) {
            *b = None;
            false
        } else {
            *b = Some(leaf_id.to_string());
            true
        }
    })
}

fn tab_menu_anchor_pos(leaf_id: &str) -> (f32, f32) {
    LAST_TAB_PICKER_POS.with(|m| {
        m.borrow()
            .get(leaf_id)
            .copied()
            .filter(|(x, y)| x.is_finite() && y.is_finite())
            .map(|(x, y)| (x.max(4.0), (y + 24.0).max(4.0)))
            .unwrap_or((40.0, 80.0))
    })
}

fn render_tool_tab_picker(
    props: &PaneFrameProps,
    p: &ThemePalette,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let leaf_id = props.leaf_id.clone();
    let is_open = is_tab_menu_open_for_leaf(&leaf_id);
    let hover_bg = p.c(&p.bg_hover);
    let btn_bg = if is_open {
        p.c(&p.bg_active)
    } else {
        p.c(&p.bg_card).alpha(0.0)
    };
    let icon_col = if is_open {
        p.c(&p.accent)
    } else {
        p.c(&p.text_muted)
    };
    let leaf_toggle = leaf_id.clone();

    let picker_btn = div()
        .id(SharedString::from(format!("pane-tab-picker-{}", leaf_id)))
        .w(px(18.))
        .h(px(22.))
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(4.))
        .bg(btn_bg)
        .cursor_pointer()
        .hover(move |s| s.bg(hover_bg))
        .tooltip(|w, cx| {
            gpui_kit::component::tooltip::Tooltip::new("Switch tool tab").build(w, cx)
        })
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| {
            cx.stop_propagation();
        })
        .on_click(cx.listener(move |_this, _ev, _w, cx| {
            crate::components::tool_link_badge::close_open_menu();
            toggle_tab_menu_for_leaf(&leaf_toggle);
            cx.stop_propagation();
            cx.notify();
        }))
        .child(icon("chevron-down", 10., icon_col));

    let anchor_leaf = leaf_id.clone();
    let picker_wrap = div()
        .relative()
        .flex_shrink_0()
        .child(
            div()
                .absolute()
                .left(px(0.))
                .top(px(0.))
                .w(px(1.))
                .h(px(1.))
                .child(
                    gpui_kit::canvas(
                        |b: gpui_kit::Bounds<gpui_kit::Pixels>, _w, _cx| {
                            (f32::from(b.origin.x), f32::from(b.origin.y))
                        },
                        move |_, (bx, by), _w, _cx| {
                            if bx.is_finite() && by.is_finite() {
                                LAST_TAB_PICKER_POS.with(|m| {
                                    m.borrow_mut().insert(anchor_leaf, (bx, by));
                                });
                            }
                        },
                    )
                    .w_full()
                    .h_full(),
                ),
        )
        .child(picker_btn);

    if !is_open {
        return picker_wrap.into_any_element();
    }

    let menu_pos = tab_menu_anchor_pos(&leaf_id);
    let mut menu = div()
        .id(SharedString::from(format!("pane-tab-menu-{}", leaf_id)))
        .w(px(156.))
        .rounded(px(6.))
        .bg(p.c(&p.bg_elevated))
        .border_1()
        .border_color(p.c(&p.border_strong))
        .p_1()
        .flex()
        .flex_col()
        .gap(px(1.))
        .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
        .on_click(|_, _w, cx| cx.stop_propagation());

    for (i, tab) in props.tool_tabs.iter().enumerate() {
        let active = i == props.active_tool_tab;
        let label = if tab.label.trim().is_empty() {
            default_tool_label(&tab.pane_type)
        } else {
            tab.label.clone()
        };
        let row_hover = p.c(&p.bg_hover);
        let row_bg = if active {
            p.c(&p.bg_active)
        } else {
            p.c(&p.bg_elevated)
        };
        let ic_col = if active {
            p.c(&p.accent)
        } else {
            p.c(&p.text_secondary)
        };
        let txt_col = if active {
            p.c(&p.text_primary)
        } else {
            p.c(&p.text_secondary)
        };
        let lid = leaf_id.clone();

        menu = menu.child(
            div()
                .id(SharedString::from(format!("pane-tab-menu-item-{}-{}", leaf_id, i)))
                .cursor_pointer()
                .w_full()
                .h(px(26.))
                .px_2()
                .rounded(px(4.))
                .bg(row_bg)
                .hover(move |s| s.bg(row_hover))
                .flex()
                .flex_row()
                .items_center()
                .justify_between()
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .min_w_0()
                        .child(icon(tool_icon_name(&tab.pane_type), 11., ic_col))
                        .child(
                            div()
                                .text_size(px(10.5))
                                .truncate()
                                .min_w_0()
                                .text_color(txt_col)
                                .child(label),
                        ),
                )
                .when(active, |d| d.child(icon("check", 10., p.c(&p.accent))))
                .on_mouse_down(MouseButton::Left, |_ev, _w, cx| cx.stop_propagation())
                .on_click(cx.listener(move |this, _ev, _w, cx| {
                    this.select_tool_tab(&lid, i, cx);
                    close_tab_menu();
                    cx.stop_propagation();
                    cx.notify();
                })),
        );
    }

    let overlay = div()
        .w(px(0.))
        .h(px(0.))
        .child(
            div()
                .absolute()
                .left(px(menu_pos.0))
                .top(px(menu_pos.1))
                .child(menu),
        );

    div()
        .flex_shrink_0()
        .child(picker_wrap)
        .child(gpui_kit::deferred(overlay).with_priority(36))
        .into_any_element()
}

fn render_tool_header(
    app: &PrimeAgentApp,
    props: &PaneFrameProps,
    p: &ThemePalette,
    v: &PaneVisualDefaults,
    kb: &PaneKeybindings,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let _ = kb;
    let tabs_bg = if props.is_focused { p.c(&p.bg_card) } else { p.c(&p.bg_base) };
    let strip_border = if props.is_focused { p.c(&p.border_strong) } else { p.c(&p.border_subtle) };

    let mut strip = div()
        .flex_shrink(1.0)
        .min_w_0()
        .h_full()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(2.))
        .overflow_x_hidden();

    // If `tool_tabs` is empty, fall back to the leaf's own `pane_type` so the
    // header never renders blank on first mount.
    if props.tool_tabs.is_empty() {
        let label = default_tool_label(&props.pane_type);
        let active_el = tool_tab_item(props, 0, &props.pane_type, &label, true, p, v, cx);
        strip = strip.child(active_el);
    } else {
        for (i, tab) in props.tool_tabs.iter().enumerate() {
            let active = i == props.active_tool_tab;
            strip = strip.child(tool_tab_item(props, i, &tab.pane_type, &tab.label, active, p, v, cx));
        }
    }

    let zoom_tip = "Maximize or restore pane".to_string();
    let close_tip = if kb.close_pane.is_empty() { "Close pane view (keeps agent sessions running)".to_string() } else { format!("Close pane view ({}) - keeps agent sessions running", kb.close_pane) };
    let close_hover_bg = p.c(&p.error).opacity(0.22);
    let zoom_leaf_id = props.leaf_id.clone();
    let close_leaf_id = props.leaf_id.clone();

    let mut right_actions = div()
        .flex()
        .flex_row()
        .items_center()
        .gap(px(2.))
        .flex_shrink(1.0)
        .min_w(px(v.icon_button_size_px * 2.0 + 44.0))
        .pl(px(4.))
        .child(crate::components::tool_link_badge::render_tool_link_badge(app, &props.leaf_id, p, cx));
    let tool_zoom_icon = if app.zoomed_leaf.as_deref() == Some(props.leaf_id.as_str()) { "minimize" } else { "maximize" };
    right_actions = right_actions.child(action_btn(
            format!("pane-zoom-{}", props.leaf_id),
            tool_zoom_icon,
            p.c(&p.text_secondary),
            p.c(&p.bg_hover),
            v.icon_button_size_px,
            v.icon_size_px,
            zoom_tip,
            cx,
            move |this, cx| this.zoom_leaf(&zoom_leaf_id, cx),
        ))
        .child(action_btn(
            format!("pane-close-{}", props.leaf_id),
            "x",
            p.c(&p.text_secondary),
            close_hover_bg,
            v.icon_button_size_px,
            v.icon_size_px,
            close_tip,
            cx,
            move |this, cx| { this.close_leaf(&close_leaf_id, cx); this.prune_orphaned_pane_local_state(); },
        ));

    // Drag handle area for every tool Pane type (Inspect, Trace, Graph, Widget, etc.):
    // 1) flexible blank spacer between tabs and action buttons;
    // 2) explicit grip icon handle so even a fully-packed tab strip always has a drag entry.
    let drag_spacer = crate::components::pane_dock::view::pane_header_drag_spacer(&props.leaf_id, cx);
    let grip_key = format!("pane-head-grip-{}", props.leaf_id);
    let leaf_for_grip = props.leaf_id.clone();
    let weak_grip = cx.weak_entity();
    let grip_color = p.c(&p.text_muted);
    let grip_hover_bg = p.c(&p.bg_hover);
    let drag_grip = div()
        .id(SharedString::from(grip_key.clone()))
        .debug_selector(move || grip_key.clone())
        .w(px(20.))
        .h_full()
        .flex_shrink_0()
        .flex()
        .items_center()
        .justify_center()
        .cursor(gpui_kit::CursorStyle::OpenHand)
        .hover(move |s| s.bg(grip_hover_bg))
        .child(icon("dot-menu", 12., grip_color))
        .on_mouse_down(MouseButton::Left, move |ev: &gpui_kit::MouseDownEvent, _w, lcx| {
            lcx.stop_propagation();
            let mp = crate::components::pane_dock::geometry::Point2::new(
                f32::from(ev.position.x),
                f32::from(ev.position.y),
            );
            let lid = leaf_for_grip.clone();
            let _ = weak_grip.update(lcx, |this, cx| {
                this.begin_pane_dock_header_drag(&lid, mp, cx);
            });
        });

    // Subtle bottom separator with strong/subtle border depending on focus.
    div()
        .w_full()
        .h(px(v.header_height_px))
        .pl(px(6.))
        .pr(px(v.header_pad_x_px))
        .flex()
        .flex_row()
        .items_center()
        .justify_between()
        .gap(px(4.))
        .overflow_hidden()
        .bg(tabs_bg)
        .border_b_1()
        .border_color(strip_border)
        .flex_shrink_0()
        .child(strip)
        .when(props.tool_tabs.len() > 1, |d| {
            d.child(render_tool_tab_picker(props, p, cx))
        })
        .child(drag_spacer)
        .child(drag_grip)
        .child(right_actions)
        .into_any_element()
}

fn default_tool_label(pane_type: &PaneType) -> String {
    match pane_type {
        PaneType::Conversation => "Chat".into(),
        PaneType::Inspect => "Inspect".into(),
        PaneType::Trace => "Trace".into(),
        PaneType::Graph => "Graph".into(),
        PaneType::Widget => "Widgets".into(),
    }
}

fn tool_tab_item(
    props: &PaneFrameProps,
    tab_idx: usize,
    pane_type: &PaneType,
    label: &str,
    active: bool,
    p: &ThemePalette,
    v: &PaneVisualDefaults,
    cx: &mut Context<PrimeAgentApp>,
) -> AnyElement {
    let active_bg = p.c(&p.bg_base);
    let hover_bg = if active { active_bg } else { p.c(&p.bg_hover) };
    let text_col = if active {
        p.c(&p.text_primary)
    } else if props.is_focused {
        p.c(&p.text_secondary)
    } else {
        p.c(&p.text_muted)
    };
    let icon_col = if active { p.c(&p.accent) } else { p.c(&p.text_muted) };
    let label_str = if label.trim().is_empty() {
        default_tool_label(pane_type)
    } else {
        label.to_string()
    };
    let tip = format!("Switch to {} tab", label_str);
    let leaf_id = props.leaf_id.clone();

    div()
        .id(SharedString::from(format!("pane-tab-{}-{}", props.leaf_id, tab_idx)))
        .h(px(v.header_height_px - 6.))
        .max_w(px(160.))
        .when(active, |d| {
            d.flex_shrink(1.0)
                .min_w(px(26.))
                .px(px(7.))
                .overflow_hidden()
        })
        .when(!active, |d| d.flex_shrink_0().px(px(5.)))
        .flex()
        .flex_row()
        .items_center()
        .gap(px(5.))
        .rounded(px(4.))
        .bg(if active { active_bg } else { p.c(&p.bg_base).alpha(0.0) })
        .cursor_pointer()
        .hover({
            let bg = hover_bg;
            move |s| s.bg(bg)
        })
        .on_mouse_down(MouseButton::Left, |_, _, cx| {
            cx.stop_propagation();
        })
        .tooltip(move |_window, _cx| {
            gpui_kit::component::tooltip::Tooltip::new(tip.clone()).build(_window, _cx)
        })
        .on_click(cx.listener(move |this, _ev, _window, cx| {
            cx.stop_propagation();
            close_tab_menu();
            crate::components::tool_link_badge::close_open_menu();
            this.select_tool_tab(&leaf_id, tab_idx, cx);
        }))
        .child(icon(tool_icon_name(pane_type), v.icon_size_px, icon_col))
        .when(active, |d| {
            let short_label = if label_str == "Widgets" { "UI".to_string() } else { label_str.clone() };
            d.child(
                div()
                    .min_w_0()
                    .flex_shrink(1.0)
                    .truncate()
                    .text_size(px(10.5))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(text_col)
                    .child(short_label),
            )
        })
        .when(active, |d| {
            d.child(
                div()
                    .w(px(3.))
                    .h(px(3.))
                    .rounded_full()
                    .flex_shrink_0()
                    .bg(p.c(&p.accent)),
            )
        })
        .into_any_element()
}

// ---------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------

/// Render the 32px Pane header (plus an optional in-flow Agent dropdown below it
/// when `props.dropdown_open` is true). The main app places Pane body below this
/// return value inside a `flex_1` region so the body is pushed down, never covered.
pub fn render_pane_header(
    app: &PrimeAgentApp,
    props: &PaneFrameProps,
    cx: &mut gpui_kit::Context<PrimeAgentApp>,
) -> gpui_kit::AnyElement {
    let p = app.theme();
    let defaults = pane_defaults();
    let v = &defaults.visual;

    match props.pane_type {
        PaneType::Conversation => render_conversation_header(app, props, p, v, &defaults.keybindings, cx),
        _ => {
            let bar = render_tool_header(app, props, p, v, &defaults.keybindings, cx);
            div()
                .w_full()
                .flex()
                .flex_col()
                .flex_shrink_0()
                .rounded_tl(px(v.radius_px))
                .rounded_tr(px(v.radius_px))
                .child(bar)
                .into_any_element()
        }
    }
}

/// Focus-aware 1px outer border color for the host Pane card (`border_strong`
/// when focused, `border_subtle` otherwise). Never dims Pane body content.
pub fn pane_border_color(p: &ThemePalette, is_focused: bool) -> Hsla {
    if is_focused {
        p.c(&p.border_strong)
    } else {
        p.c(&p.border_subtle)
    }
}

/// Corner radius (px) from external `pane-defaults.json` (default 6.0px).
pub fn pane_radius_px() -> f32 {
    pane_defaults().visual.radius_px
}

/// Header height (px) from external `pane-defaults.json` (default 32.0px).
#[allow(dead_code)]
pub fn pane_header_height_px() -> f32 {
    pane_defaults().visual.header_height_px
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn external_defaults_load_from_json() {
        let d = pane_defaults();
        assert!((d.visual.radius_px - 6.0).abs() < f32::EPSILON);
        assert!((d.visual.header_height_px - 32.0).abs() < f32::EPSILON);
        assert_eq!(d.limits.max_tiled_panes_soft, usize::MAX);
        assert_eq!(d.limits.max_tiled_panes_hard, usize::MAX);
        assert_eq!(d.limits.max_tool_tabs_per_slot, 8);
        assert!((d.drag.start_threshold_px - 8.0).abs() < f32::EPSILON);
        assert!(d.keybindings.zoom_toggle.is_empty());
        assert_eq!(d.keybindings.split_right, crate::platform::fmt_shortcut("Alt+D"));
        assert_eq!(d.keybindings.split_down, crate::platform::fmt_shortcut("Alt+Shift+D"));
        assert_eq!(d.keybindings.close_pane, crate::platform::fmt_shortcut("Ctrl+Shift+W"));
    }

    #[test]
    fn pane_keybindings_accepts_canonical_and_formatted_close_shortcut() {
        let def = PaneDefaults::default();
        assert_eq!(def.keybindings.close_pane, crate::platform::fmt_shortcut("Ctrl+Shift+W"));

        let canonical: PaneKeybindings = serde_json::from_str(r#"{"close_pane":"Ctrl+Shift+W","split_right":"Alt+D"}"#).unwrap();
        assert_eq!(canonical.close_pane, crate::platform::fmt_shortcut("Ctrl+Shift+W"));
        assert_eq!(canonical.split_right, crate::platform::fmt_shortcut("Alt+D"));

        let formatted: PaneKeybindings = serde_json::from_str(r#"{"close_pane":"Cmd+Shift+W","zoom_toggle":"Ctrl+P"}"#).unwrap();
        assert_eq!(formatted.close_pane, "Cmd+Shift+W");
        assert!(formatted.zoom_toggle.is_empty());
    }

    #[test]
    fn tool_tab_menu_toggle_and_close_helpers() {
        close_tab_menu();
        assert!(!is_tab_menu_open_for_leaf("tool-a"));

        assert!(toggle_tab_menu_for_leaf("tool-a"));
        assert!(is_tab_menu_open_for_leaf("tool-a"));
        assert!(!is_tab_menu_open_for_leaf("tool-b"));

        // Switching to another leaf moves the open menu cleanly.
        assert!(toggle_tab_menu_for_leaf("tool-b"));
        assert!(!is_tab_menu_open_for_leaf("tool-a"));
        assert!(is_tab_menu_open_for_leaf("tool-b"));

        // Toggling the same leaf closes it.
        assert!(!toggle_tab_menu_for_leaf("tool-b"));
        assert!(!is_tab_menu_open_for_leaf("tool-b"));

        // Explicit close clears open menu.
        assert!(toggle_tab_menu_for_leaf("tool-a"));
        close_tab_menu();
        assert!(!is_tab_menu_open_for_leaf("tool-a"));

        // Anchor position clamps negative/non-finite coords cleanly.
        LAST_TAB_PICKER_POS.with(|m| {
            let mut map = m.borrow_mut();
            map.insert("tool-neg".to_string(), (-12.0, 10.0));
            map.insert("tool-nan".to_string(), (f32::NAN, 10.0));
            map.insert("tool-ok".to_string(), (920.0, 36.0));
        });
        assert_eq!(tab_menu_anchor_pos("tool-neg"), (4.0, 34.0));
        assert_eq!(tab_menu_anchor_pos("tool-nan"), (40.0, 80.0));
        assert_eq!(tab_menu_anchor_pos("tool-ok"), (920.0, 60.0));
    }
}
