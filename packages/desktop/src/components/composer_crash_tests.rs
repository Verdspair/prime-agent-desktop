#![cfg(feature = "test-support")]

use super::{
    cached_leaf_input, input_entity_for_leaf, render_composer, ComposerProps,
};
use crate::mock::{AgentRole, AgentSessionData, AgentStatus};
use crate::state::{PaneType, PrimeAgentApp, TileNode};
use gpui_kit::component::input::TextareaState;
use gpui_kit::{Entity, Focusable, TestAppContext};

fn setup(cx: &mut TestAppContext) {
    cx.update(|cx: &mut gpui_kit::App| {
        crate::load_fonts_for_test(cx);
        crate::register_test_assets(cx);
        gpui_kit::init(cx);
        crate::bind_global_keys(cx);
    });
}

fn fixture_session(name: &str, cwd: &str, model: &str, role: AgentRole) -> AgentSessionData {
    let mut s = AgentSessionData::new_pending(name, cwd);
    s.role = role;
    s.status = AgentStatus::Idle;
    s.model = model.to_string();
    s
}

fn seed_sessions(a: &mut PrimeAgentApp) {
    a.sessions = vec![
        fixture_session("root", "C:\\work", "test/model-a", AgentRole::Root),
        fixture_session("child", "C:\\work", "test/model-b", AgentRole::Child),
        fixture_session("child2", "C:\\work", "test/model-c", AgentRole::Child),
    ];
    if a.sessions[1].parent_idx.is_none() {
        a.sessions[1].parent_idx = Some(0);
        a.sessions[2].parent_idx = Some(0);
    }
    a.focus_agent_idx = 0;
}

fn count_conversation_leaves(node: &TileNode) -> usize {
    match node {
        TileNode::Leaf { pane_type, .. } => usize::from(matches!(pane_type, PaneType::Conversation)),
        TileNode::Split { first, second, .. } => count_conversation_leaves(first) + count_conversation_leaves(second),
    }
}

fn conversation_leaf_ids(node: &TileNode) -> Vec<String> {
    match node {
        TileNode::Leaf { id, pane_type, .. } if matches!(pane_type, PaneType::Conversation) => vec![id.clone()],
        TileNode::Leaf { .. } => Vec::new(),
        TileNode::Split { first, second, .. } => {
            let mut v = conversation_leaf_ids(first);
            v.extend(conversation_leaf_ids(second));
            v
        }
    }
}

fn make_props(leaf_id: &str, agent_idx: usize) -> ComposerProps {
    ComposerProps {
        leaf_id: leaf_id.to_string(),
        agent_idx,
        model_name: "test/model-a".into(),
        thinking_level: "high".into(),
        available_thinking_levels: crate::thinking_levels::LEGACY_FALLBACK_LEVELS
            .iter()
            .map(|s| (*s).to_string())
            .collect(),
        ctx_percent: Some(10),
        py_mode: false,
        is_running: false,
        attachments: Vec::new(),
        placeholder: "Message agent...".into(),
    }
}

/// 1. Two conversation panes (`beside-a` / `beside-b`) with `state.input` focused and `preset_idx = 1`
///    must never panic on redraw, and must render distinct `TextareaState` entities.
#[gpui_kit::test]
fn composer_beside_two_panes_never_share_focus_entity(cx: &mut TestAppContext) {
    setup(cx);
    let (app_entity, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));

    app_entity.update(cx, |a, _cx| {
        seed_sessions(a);
        a.preset_idx = 1;
        a.bundle.trees[1] = TileNode::Split {
            horizontal: true,
            ratio: 0.5,
            first: Box::new(TileNode::Leaf {
                id: "beside-a".into(),
                pane_type: PaneType::Conversation,
                agent_idx: 0,
            }),
            second: Box::new(TileNode::Leaf {
                id: "beside-b".into(),
                pane_type: PaneType::Conversation,
                agent_idx: 1,
            }),
        };
        a.bindings.insert("beside-a".into(), 0);
        a.bindings.insert("beside-b".into(), 1);
        a.focus_agent_idx = 0;
    });

    // Focus the main composer input BEFORE redrawing, matching the panic precondition.
    let main_input = cx.update(|_, cx| app_entity.read(cx).composer.input.clone());
    cx.update(|w, cx| {
        w.focus(&main_input.focus_handle(cx), cx);
        crate::test_redraw(w, cx);
    });
    for _ in 0..5 {
        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
    }

    // Assert the entities resolved for the two leaf ids are NOT the same entity.
    let (e_a, e_b, main_e) = app_entity.update(cx, |a, cx| {
        let ea = input_entity_for_leaf("beside-a", 0, &a.composer, cx);
        let eb = input_entity_for_leaf("beside-b", 1, &a.composer, cx);
        (ea, eb, a.composer.input.clone())
    });
    assert_eq!(e_a, main_e, "primary conversation leaf should keep using app.composer.input");
    assert_ne!(e_a, e_b, "two conversation panes must never share the same TextareaState entity");

    // Set drafts on each pane and verify no cross-contamination and no panic while both focused.
    let (val_a, val_b) = cx.update(|w, cx| {
        e_a.update(cx, |s, cx| s.set_value("draft for beside-a", w, cx));
        e_b.update(cx, |s, cx| s.set_value("draft for beside-b", w, cx));
        (e_a.read(cx).value().to_string(), e_b.read(cx).value().to_string())
    });
    assert_eq!(val_a, "draft for beside-a");
    assert_eq!(val_b, "draft for beside-b");

    for _ in 0..4 {
        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
    }

    // Also render both composers explicitly with the SAME `&app.composer` to simulate layout.rs.
    cx.update(|w, cx| {
        crate::test_redraw(w, cx);
    });
    // Direct render check of render_composer function entity isolation
    app_entity.update(cx, |a, cx| {
        let pa = make_props("beside-a", 0);
        let pb = make_props("beside-b", 1);
        let _el_a = render_composer(a.theme(), &pa, &a.composer, cx);
        let _el_b = render_composer(a.theme(), &pb, &a.composer, cx);
        assert_ne!(leaf_input_entity(&pa, a, cx), leaf_input_entity(&pb, a, cx));
    });

    // Non-primary leaf is in per-window cache and in app.composer_inputs
    cx.run_until_parked();
    let cached_b = app_entity.update(cx, |a, _cx| cached_leaf_input("beside-b").or_else(|| a.composer_inputs.get("beside-b").cloned()));
    assert!(cached_b.is_some(), "secondary leaf entity should be cached");
}

fn leaf_input_entity(props: &ComposerProps, a: &PrimeAgentApp, _cx: &mut gpui_kit::Context<PrimeAgentApp>) -> Entity<TextareaState> {
    if a.primary_conversation_leaf_id().as_deref() == Some(props.leaf_id.as_str()) {
        a.composer.input.clone()
    } else {
        cached_leaf_input(&props.leaf_id).expect("cached non-primary input")
    }
}

/// 2. `open_agent_beside` must split in place without changing preset_idx, without clearing bindings,
///    and produce two conversation leaves with distinct input entities and independent drafts.
#[gpui_kit::test]
fn composer_open_agent_beside_splits_in_place_and_isolates_drafts(cx: &mut TestAppContext) {
    setup(cx);
    let (app_entity, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_entity.downgrade()));

    app_entity.update(cx, |a, _cx| {
        seed_sessions(a);
        // Custom 2-leaf tree: 1 conversation + 1 tool pane (Trace), NOT preset 1's original shape.
        a.bundle.trees = vec![
            TileNode::Split {
                horizontal: true,
                ratio: 0.7,
                first: Box::new(TileNode::Leaf {
                    id: "conv-main".into(),
                    pane_type: PaneType::Conversation,
                    agent_idx: 0,
                }),
                second: Box::new(TileNode::Leaf {
                    id: "tool-trace".into(),
                    pane_type: PaneType::Trace,
                    agent_idx: 0,
                }),
            },
            a.bundle.trees[1].clone(),
        ];
        a.preset_idx = 0;
        a.bindings.clear();
        a.bindings.insert("conv-main".into(), 0);
        a.bindings.insert("tool-trace".into(), 0);
        a.focus_agent_idx = 0;
    });

    let (preset_before, binding_tool_before, conv_count_before) = cx.update(|_, cx| {
        let a = app_entity.read(cx);
        (
            a.preset_idx,
            a.bindings.get("tool-trace").copied(),
            count_conversation_leaves(&a.bundle.trees[0]),
        )
    });
    assert_eq!(conv_count_before, 1);

    // Call open_agent_beside(idx = 1)
    app_entity.update(cx, |a, cx| {
        a.open_agent_beside(1, cx);
    });

    let (preset_after, tool_binding_after, conv_ids, main_input_id) = cx.update(|_, cx| {
        let a = app_entity.read(cx);
        (
            a.preset_idx,
            a.bindings.get("tool-trace").copied(),
            conversation_leaf_ids(&a.bundle.trees[0]),
            a.composer.input.clone(),
        )
    });
    assert_eq!(preset_after, preset_before, "open_agent_beside must NOT change preset_idx");
    assert_eq!(tool_binding_after, binding_tool_before, "open_agent_beside must NOT clear existing bindings");
    assert_eq!(conv_ids.len(), 2, "tree should now have 2 conversation leaves");
    assert_ne!(conv_ids[0], conv_ids[1], "the two conversation leaf ids must differ");
    assert_eq!(conv_ids[0], "conv-main", "original conversation leaf must remain in tree");

    // Redraw twice so composer entities initialize, then check distinct entities.
    for _ in 0..4 {
        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
    }

    let new_leaf = conv_ids[1].clone();
    let (in_main, in_new) = app_entity.update(cx, |a, cx| {
        let i1 = input_entity_for_leaf(&conv_ids[0], 0, &a.composer, cx);
        let i2 = input_entity_for_leaf(&new_leaf, 1, &a.composer, cx);
        (i1, i2)
    });
    assert_ne!(in_main, in_new, "panes must use distinct TextareaState entities");
    assert_eq!(in_main, main_input_id);

    // Typing in one draft must not appear in the other.
    cx.update(|w, cx| {
        in_main.update(cx, |s, cx| s.set_value("alpha-only-draft", w, cx));
        in_new.update(cx, |s, cx| s.set_value("beta-only-draft", w, cx));
    });
    cx.run_until_parked();
    for _ in 0..3 {
        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
    }

    let (v_main, v_new) = cx.update(|_, cx| {
        (in_main.read(cx).value().to_string(), in_new.read(cx).value().to_string())
    });
    assert_eq!(v_main, "alpha-only-draft");
    assert_eq!(v_new, "beta-only-draft");

    // Calling open_agent_beside a second time must produce yet another unique leaf id.
    app_entity.update(cx, |a, cx| a.open_agent_beside(2, cx));
    let conv_ids2 = cx.update(|_, cx| conversation_leaf_ids(&app_entity.read(cx).bundle.trees[0]));
    assert_eq!(conv_ids2.len(), 3);
    assert_eq!(conv_ids2[0], "conv-main");
    assert_eq!(conv_ids2.iter().collect::<std::collections::HashSet<_>>().len(), 3, "all three conversation leaf ids must be unique: {:?}", conv_ids2);
    assert!(conv_ids2.contains(&conv_ids[1]), "first split's leaf must still exist in the tree");
}
