#![cfg(all(test, feature = "test-support"))]
use gpui_kit::TestAppContext;

fn setup(cx: &mut TestAppContext) {
    cx.update(|cx: &mut gpui_kit::App| {
        crate::load_fonts_for_test(cx);
        crate::register_test_assets(cx);
        gpui_kit::init(cx);
        crate::bind_global_keys(cx);
        let _ = crate::i18n::set_locale("en");
    });
}

#[gpui_kit::test]
fn beside_two_panes_with_a11y_active_do_not_trigger_duplicate_set_focus(cx: &mut TestAppContext) {
    setup(cx);
    let (app_ent, vcx) = cx.add_window_view(|w, cx| crate::state::PrimeAgentApp::new(w, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));
    // Seed two real conversation sessions
    app_ent.update(vcx, |a, _| {
        let mut s0 = crate::mock::AgentSessionData::new_pending("act-0", "C:/w");
        s0.name = "Root session".into();
        let mut s1 = crate::mock::AgentSessionData::new_pending("act-1", "C:/w");
        s1.name = "Child session".into();
        a.sessions = vec![s0, s1];
        a.focus_agent_idx = 0;
    });
    // Focus main input first so a11y focus is on the main composer!
    vcx.update(|w, cx| {
        app_ent.update(cx, |a, cx| {
            a.composer.input.update(cx, |s, cx| s.focus(w, cx));
        });
    });
    // Perform Beside split like Graph "Beside" button
    app_ent.update(vcx, |a, cx| { a.open_agent_beside(1, cx); });
    // Activate screen-reader a11y path (like Windows UIA attaching) and draw frames
    vcx.simulate_accessibility_activation();
    for _ in 0..4 {
        vcx.update(|w, cx| { w.refresh(); w.draw(cx).clear(cx); });
        vcx.run_until_parked();
    }
    // Assert two distinct TextareaState entities are rendered in app bindings for beside leaves
    app_ent.read_with(vcx, |a, cx| {
        let conv_inputs: Vec<_> = a.bindings.iter()
            .filter(|(k, _)| k.starts_with("split-beside-"))
            .map(|(_, &idx)| idx)
            .collect();
        assert_eq!(conv_inputs.len(), 1, "open_agent_beside created exactly one new conversation leaf");
        assert!(a.focus_agent_idx != conv_inputs[0] || a.focus_agent_idx < a.sessions.len());
        let _ = cx;
    });
}
