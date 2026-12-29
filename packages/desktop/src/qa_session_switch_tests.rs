//! GPUI E2E tests for session switching correctness, multi-pane binding consistency,
//! agent topology switching and Graph interactions.
//!
//! Mounted centrally in `src/lib.rs` by the main agent (do not add a second `mod` mount).
//! Run with: `cargo test --lib --features test-support qa_session_switch_tests`

#![cfg(all(test, feature = "test-support"))]

use std::time::{Duration, Instant};

use gpui_kit::{point, px, App, Bounds, Modifiers, Pixels, TestAppContext};
use serde_json::{json, Value};

use crate::bridge_state::{apply_sessions_list_result, BridgeConnectionState, BridgeController};
use crate::mock::{AgentRole, AgentSessionData, AgentStatus, Block};
use crate::state::{PaneType, PrimeAgentApp, TileNode};

const ROOT_MARKER: &str = "ROOT_ONLY_MESSAGE_MARKER";
const CHILD_A_MARKER: &str = "CHILD_COMBOS_UNIQUE_TEXT";
const CHILD_B_MARKER: &str = "CHILD_PROTEIN_UNIQUE_TEXT";

fn setup(cx: &mut TestAppContext) {
    cx.update(|cx: &mut App| {
        crate::load_fonts_for_test(cx);
        crate::register_test_assets(cx);
        gpui_kit::init(cx);
        crate::bind_global_keys(cx);
        crate::components::chat_interaction::ensure_chat_interaction_hooks(cx);
        crate::components::interaction_prefs::set_sidebar_click_action(
            crate::components::interaction_prefs::SidebarClickAction::MainPane,
        );
    });
}

fn redraw(cx: &mut gpui_kit::VisualTestContext) {
    for _ in 0..3 {
        cx.update(|w, cx| crate::test_redraw(w, cx));
        cx.run_until_parked();
    }
}

fn static_selector(key: String) -> &'static str {
    Box::leak(key.into_boxed_str())
}

fn center(b: Bounds<Pixels>) -> gpui_kit::Point<Pixels> {
    point(b.origin.x + b.size.width / 2.0, b.origin.y + b.size.height / 2.0)
}

fn block_texts(blocks: &[Block]) -> Vec<String> {
    blocks
        .iter()
        .filter_map(|b| match b {
            Block::UserText { text, .. } => Some(text.clone()),
            Block::AssistantText { text } => Some(text.clone()),
            Block::Thinking { text } => Some(text.clone()),
            _ => None,
        })
        .collect()
}

fn click_selector(cx: &mut gpui_kit::VisualTestContext, sel: &str) -> bool {
    let Some(b) = cx.debug_bounds(static_selector(sel.to_string())) else {
        return false;
    };
    cx.simulate_click(center(b), Modifiers::default());
    cx.run_until_parked();
    true
}

/// Read the text of rendered conversation blocks in `leaf_id` by clicking their real
/// per-block "copy" buttons (`btn-copy-<leaf>:<block_idx>`) and reading the clipboard.
/// This verifies the actual body DOM rendered on screen (not just `app.sessions` fields).
fn rendered_body_texts(leaf_id: &str, max_blocks: usize, cx: &mut gpui_kit::VisualTestContext) -> Vec<String> {
    let mut out = Vec::new();
    for idx in 0..max_blocks {
        let sel = format!("btn-copy-{}:{}", leaf_id, idx);
        let Some(b) = cx.debug_bounds(static_selector(sel.clone())) else { break; };
        cx.update(|_, app_cx| {
            app_cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string("__CLIPBOARD_SENTINEL__".into()))
        });
        cx.simulate_click(center(b), Modifiers::default());
        cx.run_until_parked();
        let txt = cx
            .update(|_, app_cx| app_cx.read_from_clipboard().and_then(|item| item.text()))
            .unwrap_or_default();
        assert_ne!(txt, "__CLIPBOARD_SENTINEL__", "copy button {} must write text to clipboard", &sel);
        out.push(txt);
    }
    out
}

fn make_session(name: &str, role: AgentRole, parent: Option<usize>, status: AgentStatus, marker: &str, model: &str) -> AgentSessionData {
    let mut s = AgentSessionData::new_pending(name, "C:\\work\\repo");
    s.role = role;
    s.parent_idx = parent;
    s.status = status;
    s.model = model.to_string();
    s.ctx_percent = Some(3);
    s.ctx_label = "3%".into();
    s.blocks = vec![Block::AssistantText { text: marker.to_string() }];
    s
}

/// Required fixture: slot 0 root (`main-root`), slot 1 child A (`subway-combos-2`),
/// slot 2 child B (`subway-protein-2`), all with unique marker texts in `blocks`.
fn seed_three_agents(app: &mut PrimeAgentApp) {
    app.sessions = vec![
        make_session("main-root", AgentRole::Root, None, AgentStatus::Idle, ROOT_MARKER, "test/root-model"),
        make_session("subway-combos-2", AgentRole::Child, Some(0), AgentStatus::Idle, CHILD_A_MARKER, "test/combos-model"),
        make_session("subway-protein-2", AgentRole::Child, Some(0), AgentStatus::Idle, CHILD_B_MARKER, "test/protein-model"),
    ];
    app.focus_agent_idx = 0;
    app.active_session_id = Some("act-root".into());
    app.session_id_to_index.clear();
    app.session_id_to_index.insert("act-root".into(), 0);
    app.session_id_to_index.insert("act-child-a".into(), 1);
    app.session_id_to_index.insert("act-child-b".into(), 2);
    app.bindings.clear();
    app.session_loading = None;
    app.pending_focus_sid = None;
    app.leaf_locked_agents.clear();
    app.locked_leaves.clear();
}

fn main_conv_bound_idx(app: &PrimeAgentApp) -> (String, usize) {
    let leaf = app.primary_conversation_leaf_id().unwrap_or_default();
    let idx = app.bound_agent(&leaf, app.focus_agent_idx);
    (leaf, idx)
}

// ---------------------------------------------------------------------------
// 1. Core reproduction: sidebar click child -> header title & body both child
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn repro_sidebar_child_click_title_and_body_both_switch_to_child(cx: &mut TestAppContext) {
    setup(cx);
    let (app_ent, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

    app_ent.update(cx, |app, cx| {
        seed_three_agents(app);
        cx.notify();
    });
    redraw(cx);

    let initial_leaf = cx.update(|_, app_cx| main_conv_bound_idx(app_ent.read(app_cx)).0);
    let root_body = rendered_body_texts(&initial_leaf, 4, cx);
    assert_eq!(root_body.join("\n"), ROOT_MARKER, "initial main pane shows root body");

    // Click `sidebar-agent-row-1` which is session index 1 = subway-combos-2.
    assert!(cx.debug_bounds("sidebar-agent-row-1").is_some(), "child A sidebar row visible");
    assert!(click_selector(cx, "sidebar-agent-row-1"), "click child A row");
    redraw(cx);

    // Header reads `props.agent_idx` == `bound_agent(leaf)`; verify model/name/ctx come from child A.
    let (bound_idx, focus_idx, header_name, header_model, header_ctx, model_bar, leaf) =
        cx.update(|_, app_cx| {
            let a = app_ent.read(app_cx);
            let (leaf, bi) = main_conv_bound_idx(a);
            let s = &a.sessions[bi];
            (bi, a.focus_agent_idx, s.name.clone(), s.model.clone(), s.ctx_percent, a.model_name.clone(), leaf)
        });
    assert_eq!(header_name, "subway-combos-2", "pane header title must be subway-combos-2");
    assert_eq!(header_model, "test/combos-model");
    assert_eq!(header_ctx, Some(3));
    assert_eq!(model_bar, "test/combos-model");
    assert_eq!(focus_idx, 1, "child A must become focused agent");
    assert_eq!(bound_idx, 1);

    let body = rendered_body_texts(&leaf, 6, cx);
    let joined = body.join("\n");
    assert!(joined.contains(CHILD_A_MARKER), "main pane body must render child A text, got: {joined:?}");
    assert!(!joined.contains(ROOT_MARKER), "main pane body must NOT still render root reply text: {joined:?}");

    // Click child B (`subway-protein-2`) -> pane switches again cleanly.
    assert!(click_selector(cx, "sidebar-agent-row-2"), "click child B row");
    redraw(cx);
    let body_b = rendered_body_texts(&leaf, 6, cx);
    assert!(body_b.join("\n").contains(CHILD_B_MARKER), "body switches to child B, got: {body_b:?}");
    assert!(!body_b.join("\n").contains(ROOT_MARKER) && !body_b.join("\n").contains(CHILD_A_MARKER));
}

// ---------------------------------------------------------------------------
// 2. sessions.list reorder / poll stability: bindings by sid, no focus hijack
// ---------------------------------------------------------------------------

fn sessions_list_payload(order: &[(&str, &str, &str, &str)]) -> Value {
    let items: Vec<Value> = order
        .iter()
        .map(|(sid, asid, name, parent_asid)| {
            json!({
                "id": asid,
                "sessionId": sid,
                "activeSessionId": asid,
                "sessionName": name,
                "name": name,
                "parentSessionId": if parent_asid.is_empty() { Value::Null } else { json!(parent_asid) },
                "parentActiveSessionId": if parent_asid.is_empty() { Value::Null } else { json!(parent_asid) },
                "cwd": "C:\\work\\repo",
                "isStreaming": false,
                "messageCount": 1,
            })
        })
        .collect();
    json!({ "activeSessionId": "act-root", "sessions": items })
}

#[gpui_kit::test]
fn pane_bindings_follow_sid_across_sessions_list_reorder(cx: &mut TestAppContext) {
    setup(cx);
    let (app_ent, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

    app_ent.update(cx, |app, cx| {
        seed_three_agents(app);
        // Add second conversation leaf and bind it to child B (slot 2).
        let conv2 = TileNode::Leaf { id: "second-conv".into(), pane_type: PaneType::Conversation, agent_idx: 2 };
        let conv1 = TileNode::Leaf { id: "first-conv".into(), pane_type: PaneType::Conversation, agent_idx: 0 };
        app.bundle.trees[app.preset_idx] = TileNode::Split {
            horizontal: true,
            ratio: 0.5,
            first: Box::new(conv1),
            second: Box::new(conv2),
        };
        app.bindings.insert("first-conv".into(), 1); // child A
        app.bindings.insert("second-conv".into(), 2); // child B
        app.focus_agent_idx = 1;
        app.active_session_id = Some("act-child-a".into());
        app.pending_focus_sid = None;
        cx.notify();
    });
    redraw(cx);

    // Reorder sessions.list: [root, child B, child A]
    app_ent.update(cx, |app, cx| {
        let payload = sessions_list_payload(&[
            ("sess-root", "act-root", "main-root", ""),
            ("sess-b", "act-child-b", "subway-protein-2", "act-root"),
            ("sess-a", "act-child-a", "subway-combos-2", "act-root"),
        ]);
        apply_sessions_list_result(app, &payload, cx);
        cx.notify();
    });
    redraw(cx);

    cx.update(|_, app_cx| {
        let a = app_ent.read(app_cx);
        let b1 = a.bound_agent("first-conv", 0);
        let b2 = a.bound_agent("second-conv", 0);
        assert_eq!(a.session_id_for_agent(b1).as_deref(), Some("act-child-a"), "pane 1 binding must stay on child A sid");
        eprintln!("DIAG bindings={:?} sid_idx={:?}", a.bindings, a.session_id_to_index); assert_eq!(a.session_id_for_agent(b2).as_deref(), Some("act-child-b"), "pane 2 binding must stay on child B sid");
        assert_eq!(a.sessions[b1].name, "subway-combos-2");
        assert_eq!(a.sessions[b2].name, "subway-protein-2");
    });

    // Both panes render their respective session bodies (no cross-talk after reorder).
    assert_eq!(rendered_body_texts("first-conv", 4, cx).join("\n"), CHILD_A_MARKER);
    assert_eq!(rendered_body_texts("second-conv", 4, cx).join("\n"), CHILD_B_MARKER);
}

#[gpui_kit::test]
fn sessions_list_poll_does_not_revert_user_sidebar_selection_to_root(cx: &mut TestAppContext) {
    setup(cx);
    let (app_ent, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

    app_ent.update(cx, |app, cx| {
        seed_three_agents(app);
        cx.notify();
    });
    redraw(cx);

    // User clicks child A in the sidebar (real click).
    assert!(click_selector(cx, "sidebar-agent-row-1"));
    redraw(cx);
    assert_eq!(cx.update(|_, c| app_ent.read(c).focus_agent_idx), 1);

    // Background sessions.list poll returns daemon's primary activeSessionId (root).
    app_ent.update(cx, |app, cx| {
        let payload = sessions_list_payload(&[
            ("sess-root", "act-root", "main-root", ""),
            ("sess-a", "act-child-a", "subway-combos-2", "act-root"),
            ("sess-b", "act-child-b", "subway-protein-2", "act-root"),
        ]);
        apply_sessions_list_result(app, &payload, cx);
    });
    redraw(cx);

    let (focus_after, focus_name) = cx.update(|_, c| {
        let a = app_ent.read(c);
        (a.focus_agent_idx, a.sessions[a.focus_agent_idx].name.clone())
    });
    assert_eq!(focus_after, 1, "background sessions.list must not steal focus back to root");
    assert_eq!(focus_name, "subway-combos-2");
}

#[gpui_kit::test]
fn sidebar_click_updates_active_session_id_and_clears_stale_composer_target(cx: &mut TestAppContext) {
    setup(cx);
    let (app_ent, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

    app_ent.update(cx, |app, cx| {
        seed_three_agents(app);
        cx.notify();
    });
    redraw(cx);

    // User first clicks inside child A's composer -> sets MOUSE_COMPOSER_TARGET = Some(1).
    cx.update(|w, app_cx| { app_ent.update(app_cx, |a, cx_app| a.focus_composer_agent_in_window(1, w, cx_app)); });
    // Now user clicks child B in sidebar: focus must move to child B and active_session_id to child B.
    assert!(click_selector(cx, "sidebar-agent-row-2"));
    redraw(cx);

    let (focus_idx, active_sid, target_idx) = cx.update(|_, app_cx| {
        let a = app_ent.read(app_cx);
        (a.focus_agent_idx, a.active_session_id.clone(), a.active_target_agent_idx())
    });
    assert_eq!(focus_idx, 2);
    assert_eq!(active_sid.as_deref(), Some("act-child-b"), "sidebar main-pane switch must update active_session_id");
    assert_eq!(target_idx, 2, "prompt submission target must follow newly switched session, not stale MOUSE_COMPOSER_TARGET=1");
}

// ---------------------------------------------------------------------------
// 3. Command preset multi-conversation leaves: click updates main leaf, others stay coherent
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn command_preset_open_session_in_main_pane_binds_first_conversation_leaf(cx: &mut TestAppContext) {
    setup(cx);
    let (app_ent, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

    app_ent.update(cx, |app, cx| {
        seed_three_agents(app);
        app.apply_preset(1, cx); // command preset: cmd-conv-focus and cmd-conv-child
        app.open_session_in_main_pane(1, cx);
        cx.notify();
    });
    redraw(cx);

    let (bound, name) = cx.update(|_, app_cx| {
        let a = app_ent.read(app_cx);
        let b = a.bound_agent("cmd-conv-focus", 0);
        (b, a.sessions[b].name.clone())
    });
    assert_eq!(bound, 1);
    assert_eq!(name, "subway-combos-2");
    let body = rendered_body_texts("cmd-conv-focus", 5, cx).join("\n");
    assert!(body.contains(CHILD_A_MARKER) && !body.contains(ROOT_MARKER));

    // If child B is also explicitly opened beside into cmd-conv-child, its body must match.
    app_ent.update(cx, |app, cx| {
        app.bind_leaf_agent("cmd-conv-child", 2, cx);
    });
    redraw(cx);
    assert_eq!(rendered_body_texts("cmd-conv-child", 5, cx).join("\n"), CHILD_B_MARKER);
    assert_eq!(rendered_body_texts("cmd-conv-focus", 5, cx).join("\n"), CHILD_A_MARKER);
}

// ---------------------------------------------------------------------------
// 4. open_agent_beside (Graph Beside / Ctrl+click) shows correct child content
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn open_agent_beside_creates_new_pane_with_child_content_and_preserves_focus_sanity(cx: &mut TestAppContext) {
    setup(cx);
    let (app_ent, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

    app_ent.update(cx, |app, cx| {
        seed_three_agents(app);
        cx.notify();
    });
    redraw(cx);

    // Ctrl+click on sidebar child row invokes open_agent_beside via NewPane action.
    let row_b = cx.debug_bounds("sidebar-agent-row-2").expect("child B row bounds");
    let mut ctrl = Modifiers::default();
    ctrl.control = true;
    cx.simulate_mouse_down(point(row_b.origin.x + px(10.0), row_b.origin.y + row_b.size.height / 2.0), gpui_kit::MouseButton::Left, ctrl);
    cx.simulate_mouse_up(point(row_b.origin.x + px(10.0), row_b.origin.y + row_b.size.height / 2.0), gpui_kit::MouseButton::Left, ctrl);
    // Also simulate click with ctrl modifier through click_session_optimistic_with(split=true) equivalent path:
    app_ent.update(cx, |app, cx| {
        app.open_agent_beside(1, cx);
    });
    redraw(cx);

    let (leaf_count, new_bound_child_leaves, focus_ok) = cx.update(|_, app_cx| {
        let a = app_ent.read(app_cx);
        let mut convs = Vec::new();
        fn walk(n: &TileNode, out: &mut Vec<String>) {
            match n {
                TileNode::Leaf { id, pane_type: PaneType::Conversation, .. } => out.push(id.clone()),
                TileNode::Leaf { .. } => {}
                TileNode::Split { first, second, .. } => { walk(first, out); walk(second, out); }
            }
        }
        walk(&a.bundle.trees[a.preset_idx], &mut convs);
        let child_leaves: Vec<(String, usize)> = convs
            .iter()
            .map(|l| (l.clone(), a.bound_agent(l, 0)))
            .filter(|(_, i)| *i == 1)
            .collect();
        (convs.len(), child_leaves, a.focus_agent_idx < a.sessions.len())
    });
    assert!(focus_ok, "focus_agent_idx must stay within bounds after open_agent_beside");
    assert!(leaf_count >= 2, "open_agent_beside must add a conversation leaf");
    assert!(!new_bound_child_leaves.is_empty(), "at least one pane must bind child A (idx 1)");

    for (lid, _) in &new_bound_child_leaves {
        redraw(cx);
        let txt = rendered_body_texts(lid, 5, cx).join("\n");
        assert!(txt.contains(CHILD_A_MARKER), "beside pane {} body must show child A text, got {txt:?}", lid);
        assert!(!txt.contains(ROOT_MARKER));
    }
}

// ---------------------------------------------------------------------------
// 5. Graph canvas: render, click node -> detail popover, Focus / Beside / Inspect buttons
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn graph_panel_render_select_popover_and_open_beside_inspect_actions(cx: &mut TestAppContext) {
    setup(cx);
    let (app_ent, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

    app_ent.update(cx, |app, cx| {
        seed_three_agents(app);
        // Build a layout with a Conversation pane and a dedicated Graph tool leaf.
        let conv = TileNode::Leaf { id: "g-conv".into(), pane_type: PaneType::Conversation, agent_idx: 0 };
        let graph = TileNode::Leaf { id: "g-tool".into(), pane_type: PaneType::Graph, agent_idx: 0 };
        app.bundle.trees[app.preset_idx] = TileNode::Split {
            horizontal: true,
            ratio: 0.5,
            first: Box::new(conv),
            second: Box::new(graph),
        };
        app.bindings.clear();
        app.focus_agent_idx = 0;
        cx.notify();
    });
    redraw(cx);

    assert!(cx.debug_bounds("agent-graph-node-0").is_some(), "graph root node rendered");
    assert!(cx.debug_bounds("agent-graph-node-1").is_some(), "graph child A node rendered");
    assert!(cx.debug_bounds("agent-graph-detail-popover").is_none(), "no popover before selection");

    // Single click node 1 -> opens detail popover without changing main conversation binding.
    assert!(click_selector(cx, "agent-graph-node-1"), "click child A node in graph");
    redraw(cx);
    assert!(cx.debug_bounds("agent-graph-detail-popover").is_some(), "single click opens detail popover");
    assert_eq!(
        cx.update(|_, app_cx| app_ent.read(app_cx).bound_agent("g-conv", 0)),
        0,
        "single click on graph node must NOT switch main conversation"
    );

    // Click "Focus" (labelled Focus/Open in main pane) in popover -> switches main conv to child A.
    assert!(click_selector(cx, "graph-pop-focus"), "click Focus button in graph popover");
    redraw(cx);
    assert_eq!(cx.update(|_, app_cx| app_ent.read(app_cx).bound_agent("g-conv", 0)), 1);
    assert!(rendered_body_texts("g-conv", 5, cx).join("\n").contains(CHILD_A_MARKER));

    // Re-select node 2 and click Beside -> creates an additional conversation pane bound to child B.
    assert!(click_selector(cx, "agent-graph-node-2"), "click child B node in graph");
    redraw(cx);
    assert!(click_selector(cx, "graph-pop-beside"), "click Beside button in graph popover");
    redraw(cx);
    let beside_has_b = cx.update(|_, app_cx| {
        let a = app_ent.read(app_cx);
        fn any_conv_bound(n: &TileNode, a: &PrimeAgentApp, target: usize) -> bool {
            match n {
                TileNode::Leaf { id, pane_type: PaneType::Conversation, .. } => a.bound_agent(id, 0) == target,
                TileNode::Leaf { .. } => false,
                TileNode::Split { first, second, .. } => any_conv_bound(first, a, target) || any_conv_bound(second, a, target),
            }
        }
        any_conv_bound(&a.bundle.trees[a.preset_idx], a, 2)
    });
    assert!(beside_has_b, "Graph Beside must create/bind a conversation pane to child B");

    // Re-select node 2 and click Inspect -> locks an Inspect tool pane onto child B.
    assert!(click_selector(cx, "agent-graph-node-2"));
    redraw(cx);
    assert!(click_selector(cx, "graph-pop-inspect"), "click Inspect button in graph popover");
    redraw(cx);

    let inspect_target_ok = cx.update(|_, app_cx| {
        let a = app_ent.read(app_cx);
        assert_eq!(a.inspect_state.target_agent_idx, Some(2), "Inspect target_agent_idx set to child B");
        a.locked_leaves.iter().any(|lid| {
            a.leaf_locked_agents.get(lid) == Some(&2)
                && a.bound_agent(lid, 0) == 2
                && a.leaf_tool_tabs.get(lid).copied() == Some(0)
        })
    });
    assert!(inspect_target_ok, "Inspect slot must be locked to child B (idx 2) with Inspect tab active and aligned binding");

    // Focus changes elsewhere must NOT change locked Inspect pane's effective target.
    app_ent.update(cx, |app, cx| app.focus_agent(0, cx));
    redraw(cx);
    let locked_target = cx.update(|_, app_cx| {
        let a = app_ent.read(app_cx);
        let (lid, _) = a.locked_leaves.iter().next().map(|l| (l, ())).unwrap();
        let base = a.bound_agent(lid, 0);
        let base_idx = if !a.locked_leaves.contains(lid) { a.focus_agent_idx } else { base };
        crate::components::tool_link_badge::resolve_tool_agent(a, lid, base_idx)
    });
    assert_eq!(locked_target, 2, "locked Inspect pane target must stay on child B when focus moves back to root");
}

// ---------------------------------------------------------------------------
// 6. Sidebar click modes: inactive session loading state, saved session path, sibling focus
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn sidebar_click_inactive_session_enters_loading_then_populates_history(cx: &mut TestAppContext) {
    setup(cx);
    let (app_ent, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

    app_ent.update(cx, |app, cx| {
        seed_three_agents(app);
        app.sessions[2].status = AgentStatus::Inactive;
        app.sessions[2].blocks.clear();
        cx.notify();
    });
    redraw(cx);

    assert!(click_selector(cx, "sidebar-agent-row-2"), "click inactive child B row");
    let (bound_idx, has_loading, loading_label) = cx.update(|_, app_cx| {
        let a = app_ent.read(app_cx);
        let (_, bi) = main_conv_bound_idx(a);
        (bi, a.session_loading.is_some(), a.session_loading.as_ref().map(|l| l.target_label.clone()))
    });
    assert_eq!(bound_idx, 2, "inactive session immediately binds main pane");
    assert!(has_loading, "inactive session enters optimistic session_loading state");
    assert_eq!(loading_label.as_deref(), Some("subway-protein-2"));

    // History arrives for child B (simulate stream / history fill into slot 2).
    app_ent.update(cx, |app, cx| {
        app.sessions[2].status = AgentStatus::Idle;
        app.sessions[2].blocks = vec![Block::AssistantText { text: CHILD_B_MARKER.into() }];
        app.session_loading = None;
        cx.notify();
    });
    redraw(cx);
    assert_eq!(rendered_body_texts("focus-conv", 5, cx).join("\n"), CHILD_B_MARKER);
}

#[gpui_kit::test]
fn sidebar_click_saved_session_binds_if_present_or_sets_optimistic_notice(cx: &mut TestAppContext) {
    setup(cx);
    let (app_ent, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

    let saved_path = "C:\\work\\saved\\archived-session-xyz.jsonl";
    crate::components::sidebar::test_seed_saved_session_for_test(saved_path, "archived-saved-alpha");
    app_ent.update(cx, |app, cx| {
        seed_three_agents(app);
        app.sidebar_open = true;
        cx.notify();
    });
    redraw(cx);

    fn fnv1a(s: &str) -> u64 {
        let mut h: u64 = 0xcbf29ce484222325;
        for b in s.as_bytes() {
            h ^= *b as u64;
            h = h.wrapping_mul(0x100000001b3);
        }
        h
    }
    let sel = format!("sb-saved-row-{:016x}", fnv1a(saved_path));
    let found = cx.debug_bounds(static_selector(sel.clone())).is_some();
    if found {
        assert!(click_selector(cx, &sel), "click saved session row");
        let notice = crate::components::sidebar::optimistic_saved_open_notice();
        assert!(notice.is_some(), "saved session not yet in sessions list must set optimistic loading notice");
        assert_eq!(notice.unwrap().name, "archived-saved-alpha");
    } else {
        // Saved section collapsed/not rendered for this project grouping -> call public helper entry directly
        // to verify saved open handler does not panic or corrupt sessions.
        app_ent.update(cx, |app, cx| {
            crate::components::sidebar::open_saved_session_path_for_test(app, saved_path, cx);
        });
        let notice = crate::components::sidebar::optimistic_saved_open_notice();
        assert!(notice.is_some(), "open_saved_session_path must publish loading notice when session not attached");
    }
    assert_eq!(cx.update(|_, c| app_ent.read(c).sessions.len()), 3, "saved open must not fabricate extra slots in app.sessions");
}

// ---------------------------------------------------------------------------
// 7. gui.list_agents / gui.focus_agent command routing
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn agent_gui_list_agents_and_focus_agent_route_to_correct_session(cx: &mut TestAppContext) {
    setup(cx);
    let (app_ent, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

    app_ent.update(cx, |app, cx| {
        seed_three_agents(app);
        app.settings.allow_agent_gui_commands = true;
        cx.notify();
    });

    app_ent.update(cx, |app, cx| {
        let listed = crate::agent_gui::execute_gui_command(app, "list_agents", &json!({}), "human", cx);
        assert_eq!(listed.get("ok").and_then(Value::as_bool), Some(true));
        let arr = listed.get("agents").and_then(Value::as_array).unwrap();
        assert_eq!(arr.len(), 3);
        assert_eq!(arr[0].get("name").and_then(Value::as_str), Some("main-root"));
        assert_eq!(arr[1].get("name").and_then(Value::as_str), Some("subway-combos-2"));
        assert_eq!(arr[2].get("name").and_then(Value::as_str), Some("subway-protein-2"));

        // focus_agent by exact name
        let r = crate::agent_gui::execute_gui_command(app, "focus_agent", &json!({ "target": "subway-protein-2" }), "human", cx);
        assert_eq!(r.get("ok").and_then(Value::as_bool), Some(true), "gui.focus_agent result: {r}");
        assert_eq!(app.focus_agent_idx, 2);
        let (leaf, bidx) = main_conv_bound_idx(app);
        assert_eq!(bidx, 2, "focus_agent must bind main conversation leaf to resolved agent");
        assert_eq!(app.sessions[app.bound_agent(&leaf, 0)].name, "subway-protein-2");

        // focus_agent by sessionId (index into session_id_to_index map)
        let r2 = crate::agent_gui::execute_gui_command(app, "focus_agent", &json!({ "target": "act-child-a" }), "human", cx);
        assert_eq!(r2.get("ok").and_then(Value::as_bool), Some(true), "focus by session id result: {r2}");
        assert_eq!(app.focus_agent_idx, 1);

        // focus_agent with explicit pane_id
        let split_result = crate::agent_gui::execute_gui_command(app, "split_pane", &json!({ "direction": "right", "agent": "act-child-b", "agent_id": "act-child-b" }), "human", cx);
        assert_eq!(split_result.get("ok").and_then(Value::as_bool), Some(true));
        app.focus_agent(0, cx);
        let r3 = crate::agent_gui::execute_gui_command(app, "focus_agent", &json!({ "target": "act-child-a" }), "human", cx);
        assert_eq!(r3.get("ok").and_then(Value::as_bool), Some(true));
        assert_eq!(app.sessions[app.focus_agent_idx].name, "subway-combos-2");
    });

    redraw(cx);
}

// ---------------------------------------------------------------------------
// 8. Fake named-pipe bridge E2E: stream events and history responses never cross slots
// ---------------------------------------------------------------------------

struct FakeBridgeServer {
    ctrl: std::sync::Arc<BridgeController>,
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    #[allow(dead_code)]
    reqs_rx: std::sync::mpsc::Receiver<Value>,
}

impl Drop for FakeBridgeServer {
    fn drop(&mut self) {
        use std::io::Write;
        let _ = writeln!(self.stdin, "QUIT");
        let _ = self.stdin.flush();
        if let Ok(mut c) = self.ctrl.client.lock() {
            *c = None;
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl FakeBridgeServer {
    fn start(sessions: Value, histories: Value) -> Self {
        use std::io::{BufRead, BufReader};
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let pipe_name = format!(r"\\.\pipe\pa_qa_ss_{}_{}", std::process::id(), SEQ.fetch_add(1, Ordering::Relaxed));

        let py_script = r#"
import ctypes, json, sys, threading, time
pipe_name = sys.argv[1]
sessions_state = json.loads(sys.argv[2])
histories = json.loads(sys.argv[3])
k32 = ctypes.windll.kernel32
k32.CreateNamedPipeW.argtypes = [ctypes.c_wchar_p, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_ulong, ctypes.c_void_p]
k32.CreateNamedPipeW.restype = ctypes.c_void_p
h = k32.CreateNamedPipeW(pipe_name, 3, 0, 1, 65536, 65536, 0, None)
sys.stdout.write("READY\n"); sys.stdout.flush()
k32.ConnectNamedPipe(ctypes.c_void_p(h), None)
wlock = threading.Lock()

def write_obj(obj):
    data = (json.dumps(obj) + "\n").encode("utf-8")
    with wlock:
        written = ctypes.c_ulong(0)
        k32.WriteFile(ctypes.c_void_p(h), data, len(data), ctypes.byref(written), None)

stop = False
def stdin_loop():
    global sessions_state, histories, stop
    for line in sys.stdin:
        line = line.strip()
        if not line: continue
        if line == "QUIT":
            stop = True
            break
        if line.startswith("SESSIONS "):
            sessions_state = json.loads(line[len("SESSIONS "):])
        elif line.startswith("HISTORY "):
            pair = json.loads(line[len("HISTORY "):])
            histories[pair[0]] = pair[1]
        elif line.startswith("PUSH "):
            write_obj(json.loads(line[len("PUSH "):]))

t = threading.Thread(target=stdin_loop, daemon=True)
t.start()

buf = ctypes.create_string_buffer(65536)
line_buf = b""
while not stop:
    avail = ctypes.c_ulong(0)
    ok = k32.PeekNamedPipe(ctypes.c_void_p(h), None, 0, None, ctypes.byref(avail), None)
    if not ok:
        break
    if avail.value > 0:
        read = ctypes.c_ulong(0)
        ok = k32.ReadFile(ctypes.c_void_p(h), buf, 65536, ctypes.byref(read), None)
        if not ok or read.value == 0:
            break
        line_buf += buf.raw[:read.value]
        while b"\n" in line_buf:
            raw, line_buf = line_buf.split(b"\n", 1)
            raw = raw.strip()
            if not raw: continue
            try:
                req = json.loads(raw.decode("utf-8"))
            except Exception:
                continue
            rid = req.get("id")
            method = req.get("method")
            params = req.get("params") or {}
            sys.stdout.write("REQ " + json.dumps({"id": rid, "method": method, "params": params}) + "\n")
            sys.stdout.flush()
            if method == "sessions.list":
                write_obj({"id": rid, "ok": True, "result": dict(sessions_state)})
            elif method == "session.history":
                sid = params.get("sessionId", "")
                res = histories.get(sid, {"messages": [], "activeSessionId": sid})
                write_obj({"id": rid, "ok": True, "result": res})
            else:
                write_obj({"id": rid, "ok": True, "result": {"ok": True}})
    else:
        time.sleep(0.003)
try:
    k32.DisconnectNamedPipe(ctypes.c_void_p(h))
    k32.CloseHandle(ctypes.c_void_p(h))
except Exception:
    pass
"#;
        let mut child = std::process::Command::new("python")
            .args([
                "-u", "-c", py_script, &pipe_name,
                &serde_json::to_string(&sessions).unwrap(),
                &serde_json::to_string(&histories).unwrap(),
            ])
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn python pipe server");
        let stdout = child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);
        let mut first = String::new();
        reader.read_line(&mut first).expect("read READY from python pipe server");
        assert_eq!(first.trim(), "READY");
        let stdin = child.stdin.take().unwrap();

        let (tx, reqs_rx) = std::sync::mpsc::channel::<Value>();
        std::thread::spawn(move || {
            let mut l = String::new();
            while reader.read_line(&mut l).unwrap_or(0) > 0 {
                let s = l.trim();
                if let Some(rest) = s.strip_prefix("REQ ") {
                    if let Ok(v) = serde_json::from_str::<Value>(rest) {
                        if tx.send(v).is_err() { break; }
                    }
                }
                l.clear();
            }
        });

        let client = crate::bridge_client::BridgeClient::connect(&pipe_name).expect("connect BridgeClient to fake pipe");
        let ctrl = std::sync::Arc::new(BridgeController::new());
        *ctrl.client.lock().unwrap() = Some(client);
        ctrl.set_state(BridgeConnectionState::Connected);

        Self { ctrl, child, stdin, reqs_rx }
    }

    fn push_notification(&mut self, event: &str, session_id: Option<&str>, data: &Value) {
        use std::io::Write;
        let msg = json!({ "event": event, "sessionId": session_id, "data": data });
        let s = format!("PUSH {}\n", serde_json::to_string(&msg).unwrap());
        let _ = self.stdin.write_all(s.as_bytes());
        let _ = self.stdin.flush();
    }

    fn pump(&self, app_ent: &gpui_kit::Entity<PrimeAgentApp>, cx: &mut gpui_kit::VisualTestContext, dur: Duration) {
        let deadline = Instant::now() + dur;
        while Instant::now() < deadline {
            cx.update(|w, app_cx| {
                app_ent.update(app_cx, |app, app_cx| {
                    crate::bridge_state::pump_bridge_events(app, app_cx);
                });
                crate::test_redraw(w, app_cx);
            });
            cx.run_until_parked();
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

#[gpui_kit::test]
fn bridge_stream_and_history_for_child_and_root_stay_isolated_and_render_per_session(cx: &mut TestAppContext) {
    setup(cx);
    let (app_ent, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

    let sessions_payload = json!({
        "activeSessionId": "act-root",
        "sessions": [
            { "id": "sess-root", "sessionId": "sess-root", "activeSessionId": "act-root", "sessionName": "main-root", "cwd": "C:\\work\\repo", "isStreaming": false, "messageCount": 1 },
            { "id": "sess-child-a", "sessionId": "sess-child-a", "activeSessionId": "act-child-a", "sessionName": "subway-combos-2", "parentSessionId": "sess-root", "parentActiveSessionId": "act-root", "cwd": "C:\\work\\repo", "isStreaming": false, "messageCount": 1 }
        ]
    });
    let mut server = FakeBridgeServer::start(sessions_payload.clone(), json!({}));

    app_ent.update(cx, |app, cx| {
        app.bridge = Some(server.ctrl.clone());
        app.bridge_connected = true;
        app.bridge_state_label = "connected".into();
        apply_sessions_list_result(app, &sessions_payload, cx);
        cx.notify();
    });
    server.pump(&app_ent, cx, Duration::from_millis(250));

    // Send interleaved stream deltas from root and child A with persistent sessionIds (alias mapped).
    app_ent.update(cx, |app, _| {
        crate::bridge_state::register_session_alias(app, "sess-root", "act-root");
        crate::bridge_state::register_session_alias(app, "sess-child-a", "act-child-a");
    });
    server.push_notification("session.event", Some("sess-root"), &json!({
        "type": "message_update",
        "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": ROOT_MARKER }
    }));
    server.push_notification("session.event", Some("sess-child-a"), &json!({
        "type": "message_update",
        "assistantMessageEvent": { "type": "text_delta", "contentIndex": 0, "delta": CHILD_A_MARKER }
    }));
    server.pump(&app_ent, cx, Duration::from_millis(300));

    let (t0, t1) = app_ent.update(cx, |a, _| (block_texts(&a.sessions[0].blocks).join(" "), block_texts(&a.sessions[1].blocks).join(" ")));
    assert!(t0.contains(ROOT_MARKER) && !t0.contains(CHILD_A_MARKER), "root slot only has root text: {t0:?}");
    assert!(t1.contains(CHILD_A_MARKER) && !t1.contains(ROOT_MARKER), "child slot only has child text: {t1:?}");

    // Switch main pane to child A via sidebar -> body shows child text, not root.
    assert!(click_selector(cx, "sidebar-agent-row-1"));
    redraw(cx);
    let body = rendered_body_texts("focus-conv", 8, cx).join("\n");
    assert!(body.contains(CHILD_A_MARKER) && !body.contains(ROOT_MARKER), "rendered child body clean: {body:?}");
}

#[gpui_kit::test]
fn trace_and_waterfall_actions_route_to_the_right_session_slot(cx: &mut TestAppContext) {
    setup(cx);
    let (app_ent, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

    app_ent.update(cx, |app, cx| {
        seed_three_agents(app);
        // Focus action from waterfall/trace for agent 2 must switch main pane to agent 2.
        crate::split_interaction::PENDING_FOCUS_AGENT.with(|m| m.borrow_mut().push(2));
        crate::ui_orchestrator::tick_ui_orchestrator(app, cx);
    });
    let (focus_idx, bidx) = cx.update(|_, app_cx| {
        let a = app_ent.read(app_cx);
        (a.focus_agent_idx, main_conv_bound_idx(a).1)
    });
    assert_eq!(focus_idx, 2);
    assert_eq!(bidx, 2);
    redraw(cx);
    assert_eq!(rendered_body_texts("focus-conv", 5, cx).join("\n"), CHILD_B_MARKER);
}


#[gpui_kit::test]
fn pane_binding_survives_child_sid_to_active_sid_transition_after_sidebar_click(cx: &mut TestAppContext) {
    setup(cx);
    let (app_ent, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

    // Child initially appears in sessions.list without activeSessionId (passive/unattached): slot sid is sessionId.
    app_ent.update(cx, |app, cx| {
        seed_three_agents(app);
        app.sessions[1].status = AgentStatus::Inactive;
        app.session_id_to_index.clear();
        app.session_id_to_index.insert("act-root".into(), 0);
        app.session_id_to_index.insert("sess-child-a".into(), 1);
        app.active_session_id = Some("act-root".into());
        cx.notify();
    });
    redraw(cx);

    assert!(click_selector(cx, "sidebar-agent-row-1"), "click child A row");
    redraw(cx);
    let (leaf, pre_bound) = cx.update(|_, app_cx| main_conv_bound_idx(app_ent.read(app_cx)));
    assert_eq!(pre_bound, 1, "0ms optimistic bind to child A");
    assert_eq!(rendered_body_texts(&leaf, 4, cx).join("\n"), CHILD_A_MARKER);

    // Now child wakes up and gets activeSessionId="act-child-new"; next sessions.list poll arrives.
    app_ent.update(cx, |app, cx| {
        let payload = json!({
            "activeSessionId": "act-root",
            "sessions": [
                { "id": "sess-root", "sessionId": "sess-root", "activeSessionId": "act-root", "sessionName": "main-root", "cwd": "C:\\work\\repo", "isStreaming": false, "messageCount": 1 },
                { "id": "sess-child-a", "sessionId": "sess-child-a", "activeSessionId": "act-child-new", "sessionName": "subway-combos-2", "parentSessionId": "sess-root", "parentActiveSessionId": "act-root", "cwd": "C:\\work\\repo", "isStreaming": false, "messageCount": 1 }
            ]
        });
        apply_sessions_list_result(app, &payload, cx);
        cx.notify();
    });
    redraw(cx);

    let (leaf_after, bound_after, bound_name, focus_name, body_after) = cx.update(|_, app_cx| {
        let a = app_ent.read(app_cx);
        let leaf = a.primary_conversation_leaf_id().unwrap_or_default();
        let bi = a.bound_agent(&leaf, 0);
        (leaf, bi, a.sessions[bi].name.clone(), a.sessions[a.focus_agent_idx].name.clone(), block_texts(&a.sessions[bi].blocks).join("\n"))
    });
    eprintln!("[sid transition] leaf={leaf_after} bound_after={bound_after} bound_name={bound_name} focus_name={focus_name} body={body_after:?}");
    assert_eq!(bound_name, "subway-combos-2", "main conversation leaf must still bind to child A after its sessionId->activeSessionId transition (not silently drop back to root)");
    assert_eq!(focus_name, "subway-combos-2", "focus must remain on child A, not revert to root");
}


#[gpui_kit::test]
fn command_preset_second_conversation_leaf_resolves_child_of_focus_not_root(cx: &mut TestAppContext) {
    setup(cx);
    let (app_ent, cx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
    crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(app_ent.downgrade()));

    app_ent.update(cx, |app, cx| {
        seed_three_agents(app);
        app.apply_preset(1, cx); // command preset with cmd-conv-focus and cmd-conv-child
        app.focus_agent(0, cx);
        cx.notify();
    });
    let default_child_idx = cx.update(|_, app_cx| {
        let a = app_ent.read(app_cx);
        a.bound_agent("cmd-conv-child", 0)
    });
    assert_eq!(
        default_child_idx, 1,
        "In command preset, `cmd-conv-child` (declared agent_role='child_of_focus' in presets.json) must show a child of focus (slot 1), not root slot 0; got slot {default_child_idx}"
    );
}