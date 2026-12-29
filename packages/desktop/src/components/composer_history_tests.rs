#![cfg(feature = "test-support")]

use crate::mock::{AgentRole, AgentSessionData, AgentStatus, Block};
use crate::state::PrimeAgentApp;
use gpui_kit::{Focusable, TestAppContext};

fn setup(cx: &mut TestAppContext) {
    cx.update(|cx: &mut gpui_kit::App| {
        crate::load_fonts_for_test(cx);
        crate::register_test_assets(cx);
        gpui_kit::init(cx);
        crate::bind_global_keys(cx);
        crate::components::composer_history::clear_history_browse("primary");
    });
}

fn session_with_prompts(prompts: &[&str]) -> AgentSessionData {
    let mut s = AgentSessionData::new_pending("root", "C:\\work");
    s.role = AgentRole::Root;
    s.status = AgentStatus::Idle;
    s.model = "test/model-a".into();
    s.blocks = prompts.iter().map(|p| Block::UserText {
        text: p.to_string(),
        time: "12:00".to_string(),
    }).collect();
    s
}

#[gpui_kit::test]
fn composer_up_down_navigates_prompt_history_and_restores_draft(cx: &mut TestAppContext) {
    setup(cx);
    let (app_entity, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
    for _ in 0..3 {
        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
    }

    let leaf_id = cx.update(|_, cx| app_entity.read(cx).primary_conversation_leaf_id()).unwrap_or_else(|| "history-e2e".to_string());
    crate::components::composer_history::clear_history_browse(&leaf_id);

    app_entity.update(cx, |a, _cx| {
        a.sessions = vec![session_with_prompts(&["first question", "second question", "third question"])];
        a.focus_agent_idx = 0;
    });

    let input_e = cx.update(|_, cx| app_entity.read(cx).composer.input.clone());
    cx.update(|w, cx| {
        let fh = input_e.read(cx).focus_handle(cx);
        w.focus(&fh, cx);
        crate::test_redraw(w, cx);
    });

    // Type a draft first (before entering history).
    cx.simulate_input("my draft note");
    cx.run_until_parked();

    // Press Up -> newest entry ("third question")
    cx.simulate_keystrokes("up");
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| input_e.read(cx).value().to_string()), "third question");

    // Press Up -> "second question"
    cx.simulate_keystrokes("up");
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| input_e.read(cx).value().to_string()), "second question");

    // Press Up -> oldest "first question", next Up clamps at oldest
    cx.simulate_keystrokes("up");
    cx.simulate_keystrokes("up");
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| input_e.read(cx).value().to_string()), "first question");

    // Press Down twice -> back to newest, third Down restores draft
    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| input_e.read(cx).value().to_string()), "second question");
    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| input_e.read(cx).value().to_string()), "third question");
    cx.simulate_keystrokes("down");
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| input_e.read(cx).value().to_string()), "my draft note", "Down past newest restores original draft");

    // Enter history again, then Escape restores draft
    cx.simulate_keystrokes("up");
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| input_e.read(cx).value().to_string()), "third question");
    cx.simulate_keystrokes("escape");
    cx.run_until_parked();
    assert_eq!(cx.update(|_, cx| input_e.read(cx).value().to_string()), "my draft note", "Escape during history restores draft");

    crate::components::composer_history::clear_history_browse(&leaf_id);
}

#[gpui_kit::test]
fn composer_multiline_up_moves_cursor_and_slash_menu_takes_precedence(cx: &mut TestAppContext) {
    setup(cx);
    let (app_entity, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));
    for _ in 0..3 {
        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
    }
    let leaf_id = cx.update(|_, cx| app_entity.read(cx).primary_conversation_leaf_id()).unwrap_or_else(|| "primary".to_string());
    crate::components::composer_history::clear_history_browse(&leaf_id);

    app_entity.update(cx, |a, _cx| {
        a.sessions = vec![session_with_prompts(&["prev question one", "prev question two"])];
        a.focus_agent_idx = 0;
    });
    let input_e = cx.update(|_, cx| app_entity.read(cx).composer.input.clone());
    cx.update(|w, cx| {
        w.focus(&input_e.read(cx).focus_handle(cx), cx);
        crate::test_redraw(w, cx);
    });

    // Multi-line draft: cursor at end (line 2), Up moves to line 1, NOT prompt history.
    cx.update(|w, cx| {
        input_e.update(cx, |s, cx| {
            s.set_value("alpha line\nbeta line".to_string(), w, cx);
            let len = "alpha line\nbeta line".len();
            s.set_selected_range(len..len, cx);
        });
    });
    cx.simulate_keystrokes("up");
    cx.run_until_parked();
    let (val, off) = cx.update(|_, cx| {
        let s = input_e.read(cx);
        (s.value().to_string(), s.cursor())
    });
    assert_eq!(val, "alpha line\nbeta line", "Up in multiline body must not replace draft with history");
    assert!(off < 10, "cursor should have moved up to line 1 (offset < 10), got {}", off);

    // Escape clears browsing if any, reset input, test slash command menu priority on Up/Down
    cx.update(|w, cx| input_e.update(cx, |s, cx| s.set_value("/".to_string(), w, cx)));
    cx.simulate_keystrokes("up");
    cx.simulate_keystrokes("up");
    cx.run_until_parked();
    assert_eq!(
        cx.update(|_, cx| input_e.read(cx).value().to_string()),
        "/",
        "Up while slash menu is open must select menu item rather than overwrite with history"
    );

    crate::components::composer_history::clear_history_browse(&leaf_id);
}
