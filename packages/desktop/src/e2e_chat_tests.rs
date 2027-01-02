//! Framework-level E2E tests for chat text selection, copy, IBeam cursor, and Bottom button behavior.
//! Included via `#[path]` from `src/components/chat_interaction.rs`.

#![cfg(feature = "test-support")]

use super::{
    ensure_chat_interaction_hooks, last_cursor_style,
};
use crate::mock::{AgentRole, AgentSessionData, AgentStatus, Block};
use crate::state::PrimeAgentApp;
use gpui_kit::{
    div, point, px, App, Bounds, Context, CursorStyle, Modifiers, MouseButton, Pixels, ScrollDelta,
    ScrollEvent, ScrollSource, TestAppContext, TouchPhase, Window,
};
use gpui_kit::prelude::*;
use serde_json::json;

fn setup(cx: &mut TestAppContext) {
    cx.update(|cx: &mut App| {
        crate::load_fonts_for_test(cx);
        crate::register_test_assets(cx);
        gpui_kit::init(cx);
        crate::bind_global_keys(cx);
        ensure_chat_interaction_hooks(cx);
        crate::components::chat_search::ensure_chat_search_hotkeys(cx);
    });
}

fn session_with_blocks(name: &str, blocks: Vec<Block>) -> AgentSessionData {
    let mut s = AgentSessionData::new_pending(name, "C:\\test-work");
    s.role = AgentRole::Root;
    s.status = AgentStatus::Idle;
    s.model = "test/model-alpha".to_string();
    s.blocks = blocks;
    s
}

fn redraw_all(app_entity: &gpui_kit::Entity<PrimeAgentApp>, cx: &mut gpui_kit::VisualTestContext) {
    for _ in 0..3 {
        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
    }
    let _ = app_entity;
}

fn static_selector(key: String) -> &'static str {
    Box::leak(key.into_boxed_str())
}

fn b_center(b: Bounds<Pixels>) -> gpui_kit::Point<Pixels> {
    point(
        b.origin.x + b.size.width / 2.0,
        b.origin.y + b.size.height / 2.0,
    )
}

fn simulate_wheel_up_at(pos: gpui_kit::Point<Pixels>, amount_px: f32, cx: &mut gpui_kit::VisualTestContext) {
    cx.simulate_event(ScrollEvent {
        position: pos,
        delta: ScrollDelta::Pixels(point(px(0.), px(amount_px))),
        modifiers: Modifiers::default(),
        touch_phase: TouchPhase::Moved,
        source: ScrollSource::Pointer,
    });
    cx.run_until_parked();
}

fn simulate_wheel_down_at(pos: gpui_kit::Point<Pixels>, amount_px: f32, cx: &mut gpui_kit::VisualTestContext) {
    simulate_wheel_up_at(pos, -amount_px.abs(), cx);
}

fn open_focused_conversation_fixture(
    cx: &mut TestAppContext,
    blocks: Vec<Block>,
) -> (gpui_kit::Entity<PrimeAgentApp>, &mut gpui_kit::VisualTestContext) {
    let (app_entity, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
    redraw_all(&app_entity, cx);

    app_entity.update(cx, |a, _c| {
        a.sessions = vec![session_with_blocks("test-root", blocks)];
        a.focus_agent_idx = 0;
        a.preset_idx = 0;
        a.bridge_connected = false;
    });
    redraw_all(&app_entity, cx);
    (app_entity, cx)
}

#[gpui_kit::test]
fn chat_code_cross_line_select_and_ctrl_c_copy(cx: &mut TestAppContext) {
    setup(cx);
    let lines: Vec<String> = vec![
        "alpha_marker_line_one = 101".into(),
        "beta_marker_line_two = 202".into(),
        "gamma_marker_line_three = 303".into(),
        "delta_marker_line_four = 404".into(),
        "epsilon_marker_line_five = 505".into(),
    ];
    let code_full = lines.join("\n");
    let blocks = vec![
        Block::UserText { text: "Please run this cell".into(), time: "12:00".into() },
        Block::CodeCell {
            code: code_full.clone(),
            status: "ok".into(),
            duration: "0.01s".into(),
            stdout: String::new(),
            result: String::new(),
            stderr: String::new(),
            internal_tools: Vec::new(),
            persistent_vars: Vec::new(),
        },
    ];
    let (app_entity, cx) = open_focused_conversation_fixture(cx, blocks);
    // Card key for block index 1 in leaf "focus-conv":
    let card_key = "s0:focus-conv:1".to_string();
    app_entity.update(cx, |a, _c| {
        a.expanded_blocks.insert(card_key.clone());
    });
    redraw_all(&app_entity, cx);

    // Hover over line 2 and verify IBeam cursor style requested.
    let sel_l2 = static_selector(format!("code-line-sel-{}-{}", card_key, 2));
    let b2 = cx.debug_bounds(sel_l2).expect("line 2 bounds exist");
    assert!(b2.size.width > px(40.0), "line 2 width should be non-trivial: {:?}", b2);

    let p_line1 = point(b2.origin.x + px(3.0), b2.origin.y + b2.size.height / 2.0 - px(18.0));
    let b_line3 = cx.debug_bounds(static_selector(format!("code-line-sel-{}-{}", card_key, 4))).expect("line 4 bounds");
    let p_line4 = point(b2.origin.x + px(85.0), b_line3.origin.y + b_line3.size.height / 2.0);

    // Clear clipboard first with sentinel.
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("SENTINEL_EMPTY".to_string()));
    cx.simulate_mouse_move(p_line1, None, Modifiers::default());
    redraw_all(&app_entity, cx);
    assert_eq!(last_cursor_style(), Some(CursorStyle::IBeam), "hovering code text must request IBeam cursor");

    // Drag from line 1 (index 1 -> line index 1? line row indices start at 1 in code_cell_card!)
    // code_row_idx starts at 1 for first row. Let's locate bounds for rows 1, 2, 3 explicitly:
    let b_row1 = cx.debug_bounds(static_selector(format!("code-line-sel-{}-1", card_key))).expect("row 1 bounds");
    let b_row3 = cx.debug_bounds(static_selector(format!("code-line-sel-{}-3", card_key))).expect("row 3 bounds");
    let start_pos = point(b_row1.origin.x + px(2.0), b_row1.origin.y + b_row1.size.height / 2.0);
    let end_pos = point(b_row1.origin.x + px(70.0), b_row3.origin.y + b_row3.size.height / 2.0);
    let _ = (p_line1, p_line4, b_line3, sel_l2);

    cx.simulate_mouse_down(start_pos, MouseButton::Left, Modifiers::default());
    for step in 1..=8 {
        let t = step as f32 / 8.0;
        let x = start_pos.x + (end_pos.x - start_pos.x) * t;
        let y = start_pos.y + (end_pos.y - start_pos.y) * t;
        cx.simulate_mouse_move(point(x, y), MouseButton::Left, Modifiers::default());
    }
    cx.update(|w, cx| crate::test_redraw(w, cx));
    cx.simulate_mouse_up(end_pos, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();

    // Ctrl+C must write the selected multi-line code into the clipboard.
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("SENTINEL_BEFORE_CTRL_C".to_string()));
    cx.simulate_keystrokes("ctrl-c");
    cx.run_until_parked();
    let clip = cx.read_from_clipboard().expect("clipboard should contain text").text().unwrap_or_default();
    println!("CLIPBOARD_CODE_SELECTED: {:?}", clip);
    assert_ne!(clip, "SENTINEL_BEFORE_CTRL_C", "Ctrl+C must overwrite clipboard with selection");
    assert!(clip.contains("alpha_marker_line_one") || clip.contains("beta_marker_line_two"), "selection should include code text, got {:?}", clip);
    assert!(clip.contains('\n'), "selection must span multiple lines, got {:?}", clip);

    // Select exactly rows 1..=2 (two full lines) to assert exact cross-line string match.
    let s_full1 = point(b_row1.origin.x + px(0.5), b_row1.origin.y + b_row1.size.height / 2.0);
    let end_of_row2 = b_row1.origin.x + px(260.0);
    let row2_b = cx.debug_bounds(static_selector(format!("code-line-sel-{}-2", card_key))).unwrap();
    let e_full2 = point(end_of_row2, row2_b.origin.y + row2_b.size.height / 2.0);
    cx.simulate_mouse_down(s_full1, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(point(end_of_row2, px((f32::from(b_row1.origin.y) + f32::from(e_full2.y)) / 2.0)), MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_move(e_full2, MouseButton::Left, Modifiers::default());
    cx.simulate_mouse_up(e_full2, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("SENTINEL2".to_string()));
    cx.simulate_keystrokes("ctrl-c");
    cx.run_until_parked();
    let clip2 = cx.read_from_clipboard().unwrap().text().unwrap_or_default();
    println!("CLIPBOARD_CODE_EXACT: {:?}", clip2);
    assert!(clip2.contains("alpha_marker_line_one = 101"), "expected first full line in clipboard, got {:?}", clip2);
    assert!(clip2.contains("beta_marker_line_two = 202"), "expected second full line in clipboard, got {:?}", clip2);
    assert!(clip2.contains("101\nbeta_marker_line_two") || clip2.contains("\nbeta_marker_line_two"), "expected newline joining lines, got {:?}", clip2);

    // Copy button on UserText copies the full message and context menu Copy works.
    let copy_btn_sel = static_selector(format!("btn-copy-{}", "focus-conv:0"));
    if let Some(btn_b) = cx.debug_bounds(copy_btn_sel) {
        cx.simulate_click(b_center(btn_b), Modifiers::default());
        cx.run_until_parked();
        let user_clip = cx.read_from_clipboard().unwrap().text().unwrap_or_default();
        assert_eq!(user_clip, "Please run this cell");
    }

    // Reply button fills the composer with quoted text.
    let reply_btn_sel = static_selector(format!("btn-reply-{}", "focus-conv:0"));
    if let Some(rb) = cx.debug_bounds(reply_btn_sel) {
        cx.simulate_click(b_center(rb), Modifiers::default());
        cx.run_until_parked();
        cx.update(|w, c| w.refresh());
        redraw_all(&app_entity, cx);
        let input_val = app_entity.update(cx, |a, c| a.composer.input.read(c).value().to_string());
        assert!(input_val.contains("> Please run this cell"), "Reply button must insert quote into composer, got {:?}", input_val);
    }

    // Right-click on a code line opens the context menu, then clicking Copy text copies to clipboard.
    let rm_pos = point(b_row1.origin.x + px(40.0), b_row1.origin.y + b_row1.size.height / 2.0);
    cx.simulate_mouse_down(rm_pos, MouseButton::Right, Modifiers::default());
    cx.simulate_mouse_up(rm_pos, MouseButton::Right, Modifiers::default());
    cx.run_until_parked();
    redraw_all(&app_entity, cx);
    assert!(super::context_menu_is_open_for_tests(), "right-click must open chat context menu");
    // Press Escape to dismiss menu cleanly.
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert!(!super::context_menu_is_open_for_tests(), "Escape must dismiss context menu");

    // Programmatic open + click "Copy text" menu row via debug selector:
    super::open_context_menu_for_block(&card_key, &card_key, "cm_full_copy_target_text", f32::from(rm_pos.x), f32::from(rm_pos.y), 0, None);
    redraw_all(&app_entity, cx);
    // Menu row ids have debug_selector format!("debug-sel-{}", id). For !has_sel, Copy text row id is cm-copy-full-<block_key>.
    let panel_b = cx.debug_bounds(static_selector(format!("chat-context-menu-{}", card_key)));
    println!("CM PANEL BOUNDS: {:?}", panel_b);
    let cm_copy_row = cx.debug_bounds(static_selector(format!("debug-sel-cm-copy-full-{}", card_key))).or_else(|| cx.debug_bounds(static_selector(format!("debug-sel-cm-copy-{}", card_key))));
    println!("CM COPY ROW BOUNDS: {:?}", cm_copy_row);
    if let Some(row_b) = cm_copy_row {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("CM_SENTINEL".to_string()));
        cx.simulate_click(b_center(row_b), Modifiers::default());
        cx.run_until_parked();
        redraw_all(&app_entity, cx);
        let cm_clip = cx.read_from_clipboard().unwrap().text().unwrap_or_default();
        assert_eq!(cm_clip, "cm_full_copy_target_text", "context menu Copy text must write to clipboard");
        assert!(!super::context_menu_is_open_for_tests(), "context menu must close after Copy");
    } else {
        panic!("context menu Copy text row bounds should exist");
    }
}

#[gpui_kit::test]
fn chat_markdown_body_select_and_copy(cx: &mut TestAppContext) {
    setup(cx);
    let md_text = "First paragraph selectable alpha token with extra trailing words.\n\nSecond paragraph selectable beta token.";
    let blocks = vec![
        Block::AssistantText { text: md_text.to_string() },
    ];
    let (app_entity, cx) = open_focused_conversation_fixture(cx, blocks);

    let para1_key = "md-body-msg-s0:focus-conv:0-0";
    let pb1 = cx.debug_bounds(para1_key).expect("markdown paragraph 1 debug bounds should exist");
    let pb2 = cx.debug_bounds("md-body-msg-s0:focus-conv:0-1").expect("markdown paragraph 2 debug bounds should exist");
    assert!(pb1.size.height >= px(20.0), "paragraph bounds: {:?}", pb1);

    // Drag within paragraph 1 first
    let start = point(pb1.origin.x + px(2.0), pb1.origin.y + pb1.size.height / 2.0);
    let end = point(pb1.origin.x + pb1.size.width - px(10.0), pb1.origin.y + pb1.size.height / 2.0);
    cx.simulate_mouse_move(start, None, Modifiers::default());
    redraw_all(&app_entity, cx);
    assert_eq!(last_cursor_style(), Some(CursorStyle::IBeam), "hovering markdown body should show IBeam");

    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    for step in 1..=6 {
        let t = step as f32 / 6.0;
        let x = start.x + (end.x - start.x) * t;
        cx.simulate_mouse_move(point(x, start.y), MouseButton::Left, Modifiers::default());
    }
    cx.update(|w, cx| crate::test_redraw(w, cx));
    cx.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();

    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("MD_SENTINEL".to_string()));
    cx.simulate_keystrokes("ctrl-c");
    cx.run_until_parked();
    let clip = cx.read_from_clipboard().unwrap().text().unwrap_or_default();
    println!("CLIPBOARD_MARKDOWN_SELECTED: {:?}", clip);
    assert_ne!(clip, "MD_SENTINEL", "Ctrl+C should replace clipboard after markdown selection");
    assert!(clip.contains("selectable") || clip.contains("paragraph") || clip.contains("First"), "expected selected markdown words in clipboard, got {:?}", clip);

    // Cross-paragraph selection from paragraph 1 start into paragraph 2 end:
    let p2_end = point(pb2.origin.x + pb2.size.width - px(5.0), pb2.origin.y + pb2.size.height / 2.0);
    cx.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
    for step in 1..=10 {
        let t = step as f32 / 10.0;
        let p = point(start.x + (p2_end.x - start.x) * t, start.y + (p2_end.y - start.y) * t);
        cx.simulate_mouse_move(p, MouseButton::Left, Modifiers::default());
    }
    cx.simulate_mouse_up(p2_end, MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("MD_CROSS_SENTINEL".to_string()));
    cx.simulate_keystrokes("ctrl-c");
    cx.run_until_parked();
    let clip_cross = cx.read_from_clipboard().unwrap().text().unwrap_or_default();
    println!("CLIPBOARD_MARKDOWN_CROSS: {:?}", clip_cross);
    assert!(clip_cross.contains("First paragraph selectable alpha token"), "cross-paragraph selection must include paragraph 1: {:?}", clip_cross);
    assert!(clip_cross.contains("Second paragraph selectable beta token"), "cross-paragraph selection must include paragraph 2: {:?}", clip_cross);
}

#[gpui_kit::test]
fn bottom_button_visibility_and_click_e2e(cx: &mut TestAppContext) {
    setup(cx);
    // Long content exceeding viewport so conversation is scrollable.
    let mut blocks = Vec::new();
    for i in 0..40 {
        blocks.push(Block::AssistantText {
            text: format!("Message {} with enough words to occupy several wrapped lines in the conversation flow so that content exceeds the viewport height easily.", i),
        });
    }
    let (app_entity, cx) = open_focused_conversation_fixture(cx, blocks);
    // Scroll handle initially scrolled to bottom; ensure at bottom by clicking jump if needed or dispatching bottom.
    redraw_all(&app_entity, cx);

    let scroll_sel = "conv-scroll-focus-conv";
    let sb = cx.debug_bounds(scroll_sel).expect("conversation scroll container bounds");
    assert!(sb.size.height > px(150.0), "scroll container height: {:?}", sb);
    let center = b_center(sb);

    // At bottom initially: Bottom button must NOT be visible.
    let jump_b = cx.debug_bounds("jump-bottom-focus-conv");
    if jump_b.is_some() {
        // Force to bottom via scroll down
        for _ in 0..10 {
            simulate_wheel_down_at(center, 2000.0, cx);
        }
        redraw_all(&app_entity, cx);
    }
    assert!(cx.debug_bounds("jump-bottom-focus-conv").is_none(), "Bottom button should be hidden when at bottom");

    // Record initial position of last message block or scroll marker using a debug selector on col child? Use pane top of a known markdown body:
    let first_para_before = cx.debug_bounds("md-body-msg-s0:focus-conv:0-0").map(|b| b.origin.y);

    // Scroll UP with mouse wheel multiple times.
    for _ in 0..4 {
        simulate_wheel_up_at(center, 600.0, cx);
        redraw_all(&app_entity, cx);
    }
    // The Bottom button must now appear.
    let jb_after_up = cx.debug_bounds("jump-bottom-focus-conv");
    assert!(jb_after_up.is_some(), "Bottom button should appear after scrolling up");

    // Content should have shifted: paragraph 0 (above viewport) or any visible para moves down on screen.
    // Verify by scrolling back down via wheel: offset approaches bottom and button disappears.
    for _ in 0..12 {
        simulate_wheel_down_at(center, 1000.0, cx);
        redraw_all(&app_entity, cx);
    }
    assert!(cx.debug_bounds("jump-bottom-focus-conv").is_none(), "Bottom button should disappear after scrolling back down to bottom");
    let _ = first_para_before;

    // Scroll up again and click the Bottom button -> should scroll to bottom and hide the button.
    for _ in 0..4 {
        simulate_wheel_up_at(center, 600.0, cx);
        redraw_all(&app_entity, cx);
    }
    let jb2 = cx.debug_bounds("jump-bottom-focus-conv").expect("Bottom button visible before clicking");
    cx.simulate_click(b_center(jb2), Modifiers::default());
    cx.run_until_parked();
    redraw_all(&app_entity, cx);
    assert!(cx.debug_bounds("jump-bottom-focus-conv").is_none(), "Bottom button must disappear after clicking it");

    // Also verify custom scrollbar element is rendered: its hitbox overlays right edge; check scrollbar thumb moves? Just assert scroll handle offset changes when wheeling (covered by button show/hide).
}







#[gpui_kit::test]
fn selection_isolated_between_blocks_and_thinking_e2e(cx: &mut TestAppContext) {
    setup(cx);
    // Realistic multi-block session like user's screenshot: CodeCell, Thinking, Markdown replies, another CodeCell
    let code1 = "print(out[:3000])\nline_two_marker_aaa\nline_three_marker_bbb\nline_four_marker_ccc";
    let think_text = "Thinking segment alpha thinking words here.\n\nThinking segment beta second paragraph.\n\nThinking segment gamma third paragraph.";
    let md1 = "Found it: IDA Pro is installed at C:/Program Files/IDA.\n\nSecond paragraph of found-it message.\n\nThird paragraph of found-it message.";
    let md2 = "你好！需要我帮你启动刚才找到的 IDA 吗？这是一段独立的中文回复，包含足够的文字来区分选区范围。";
    let think2 = "User is confused question about selector range isolation test unique phrase.";
    let md3 = "Sorry - final response paragraph with unique ending token FINISH_RESPONSE_OK.";

    let blocks = vec![
        Block::CodeCell { code: code1.into(), status: "ok".into(), duration: "0.1s".into(), stdout: String::new(), result: String::new(), stderr: String::new(), internal_tools: Vec::new(), persistent_vars: Vec::new() },
        Block::Thinking { text: think_text.into() },
        Block::AssistantText { text: md1.into() },
        Block::AssistantText { text: md2.into() },
        Block::Thinking { text: think2.into() },
        Block::AssistantText { text: md3.into() },
    ];
    let (app_entity, cx) = open_focused_conversation_fixture(cx, blocks);
    // Expand both thinking blocks by setting expanded_blocks (or default verbosity open): find keys leaf_id = "focus-conv"
    app_entity.update(cx, |a, _c| {
        a.verbosity = crate::components::verbosity::Verbosity::All;
        a.expanded_blocks.insert("s0:focus-conv:1".to_string());
        a.expanded_blocks.insert("s0:focus-conv:4".to_string());
        for k in ["s0:focus-conv:0"] { a.expanded_blocks.insert(k.to_string()); }
    });
    for _ in 0..3 { redraw_all(&app_entity, cx); }

    // Locate first line of code1 (block 0, card_key = "s0:focus-conv:0", line row 1)
    let line1_b = cx.debug_bounds("code-line-sel-s0:focus-conv:0-1").expect("code1 line1 bounds");
    let line2_b = cx.debug_bounds("code-line-sel-s0:focus-conv:0-2").expect("code1 line2 bounds");
    let p_start = point(line1_b.origin.x + px(4.0), line1_b.origin.y + line1_b.size.height / 2.0);
    let p_end = point(line2_b.origin.x + line2_b.size.width - px(20.0), line2_b.origin.y + line2_b.size.height / 2.0);

    // Drag select inside code1 from line 1 to line 2
    cx.simulate_mouse_down(p_start, gpui_kit::MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    cx.simulate_mouse_move(point(p_start.x + px(15.0), p_start.y + px(3.0)), gpui_kit::MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    cx.simulate_mouse_move(p_end, gpui_kit::MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    cx.simulate_mouse_up(p_end, gpui_kit::MouseButton::Left, Modifiers::default());
    cx.run_until_parked();
    redraw_all(&app_entity, cx);

    cx.simulate_keystrokes("ctrl-c");
    cx.run_until_parked();
    let clip = cx.read_from_clipboard().and_then(|c| c.text()).unwrap_or_default();
    println!("selected clip from code1 = {:?}", clip);
    assert!(clip.contains("line_two_marker_aaa") || clip.contains("print(out[:3000])"), "selection inside code1 must capture code1 text, got {:?}", clip);

    // CRITICAL ASSERTION: Other blocks must have ZERO selection highlight and their selected_text_for_leaf / block must NOT leak!
    // Verify `selection_range_for_block` is None for non-selected blocks OR verify other group segments have no highlight via selection_text_for_block.
    let other_keys = ["s0:focus-conv:2", "s0:focus-conv:3", "thinking-md-s0:focus-conv:1", "thinking-md-s0:focus-conv:4"];
    for ok in other_keys {
        let r = crate::components::chat_interaction::selection_range_for_block(ok);
        assert!(r.is_none(), "unselected block {} must NOT report selection range, got {:?}", ok, r);
    }
}

#[gpui_kit::test]
fn bottom_button_never_shows_on_downward_scroll_e2e(cx: &mut TestAppContext) {
    setup(cx);
    let mut blocks = Vec::new();
    for i in 0..40 {
        blocks.push(Block::AssistantText {
            text: format!("Message {} with enough words to occupy several wrapped lines in the conversation flow so that content exceeds the viewport height easily.", i),
        });
    }
    let (app_entity, cx) = open_focused_conversation_fixture(cx, blocks);
    for _ in 0..3 { redraw_all(&app_entity, cx); }
    let sb = cx.debug_bounds("conv-scroll-focus-conv").unwrap();
    let center = b_center(sb);

    // Initially at bottom -> no Bottom button
    assert!(cx.debug_bounds("jump-bottom-focus-conv").is_none(), "no Bottom button at initial bottom");

    // Scroll UP 6 notches -> moves away from bottom -> Bottom button appears
    for _ in 0..6 { simulate_wheel_up_at(center, 400.0, cx); redraw_all(&app_entity, cx); }
    assert!(cx.debug_bounds("jump-bottom-focus-conv").is_some(), "Bottom button must appear after scrolling upward away from bottom");

    // Scroll DOWN one notch (still far from bottom) -> button must NOT be shown (must hide on downward scroll)
    simulate_wheel_down_at(center, 400.0, cx);
    redraw_all(&app_entity, cx);
    assert!(cx.debug_bounds("jump-bottom-focus-conv").is_none(), "Bottom button must disappear immediately on downward wheel scroll (not stay visible)");

    // Keep scrolling downward all the way to bottom -> button stays hidden the entire time
    for step in 0..20 {
        simulate_wheel_down_at(center, 400.0, cx);
        redraw_all(&app_entity, cx);
        assert!(cx.debug_bounds("jump-bottom-focus-conv").is_none(), "Bottom button must NOT appear during downward scroll step {}", step);
    }

    // At bottom now -> confirm no button, then scroll UP once -> appears again -> scroll DOWN once -> disappears again
    for _ in 0..3 { simulate_wheel_up_at(center, 400.0, cx); redraw_all(&app_entity, cx); }
    assert!(cx.debug_bounds("jump-bottom-focus-conv").is_some(), "Bottom button reappears on upward scroll");
    simulate_wheel_down_at(center, 200.0, cx);
    redraw_all(&app_entity, cx);
    assert!(cx.debug_bounds("jump-bottom-focus-conv").is_none(), "Bottom button disappears again on downward scroll");
}
