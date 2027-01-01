//! Scoped scroll-container helpers.
//!
//! `gpui-component`'s `ScrollableElement::overflow_*scrollbar()` defaults the scroll
//! container's `ElementId` to `ElementId::CodeLocation(*Location::caller())` and
//! overwrites any `.id(...)` placed BEFORE `.overflow_*scrollbar()`. When multiple
//! sibling blocks (e.g. consecutive Python tool-call output panels) share the same call
//! site and ancestor `ElementId` stack, GPUI shares a single `Entity<ScrollHandle>` and
//! scrolls them in lockstep.
//!
//! Always call the `ScopedScrollableElement::overflow_*_scrollbar_id(...)` extension
//! methods below so every `Scrollable` carries an explicit, scoped `ElementId` AFTER
//! construction.

use gpui_kit::component::scroll::{Scrollable, ScrollableElement};
use gpui_kit::{Element, ElementId, InteractiveElement, ParentElement, SharedString, Styled};

/// Build a single-scope scroll container identifier (`"{kind}-{scope}"`).
pub fn scroll_id(kind: &str, scope: impl std::fmt::Display) -> SharedString {
    SharedString::from(format!("{}-{}", kind, scope))
}

/// Build a dual-scope scroll container identifier (`"{kind}-{scope_a}-{scope_b}"`).
pub fn scroll_id_2(
    kind: &str,
    scope_a: impl std::fmt::Display,
    scope_b: impl std::fmt::Display,
) -> SharedString {
    SharedString::from(format!("{}-{}-{}", kind, scope_a, scope_b))
}

/// Extension trait requiring an explicit scoped `ElementId` for every `Scrollable`
/// container so `Scrollable::id(...)` is always applied AFTER `.overflow_*scrollbar()`.
pub trait ScopedScrollableElement:
    ScrollableElement + InteractiveElement + Styled + ParentElement + Element + Sized
{
    fn overflow_y_scrollbar_id(self, id: impl Into<ElementId>) -> Scrollable<Self> {
        self.overflow_y_scrollbar().id(id)
    }

    #[allow(dead_code)]
    fn overflow_x_scrollbar_id(self, id: impl Into<ElementId>) -> Scrollable<Self> {
        self.overflow_x_scrollbar().id(id)
    }

    fn overflow_scrollbar_id(self, id: impl Into<ElementId>) -> Scrollable<Self> {
        self.overflow_scrollbar().id(id)
    }
}

impl<E> ScopedScrollableElement for E where
    E: ScrollableElement + InteractiveElement + Styled + ParentElement + Element + Sized
{
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::path::Path;

    #[test]
    fn scoped_ids_are_distinct_across_cards_sessions_and_panes() {
        let ids = [
            scroll_id_2("code-stdout-scroll", 0, "leaf-a:0"),
            scroll_id_2("code-stdout-scroll", 0, "leaf-a:1"),
            scroll_id_2("code-stdout-scroll", 0, "leaf-b:0"),
            scroll_id_2("code-stdout-scroll", 1, "leaf-a:0"),
            scroll_id("settings-tab-scroll", 0),
            scroll_id("settings-tab-scroll", 1),
        ];
        let unique: HashSet<&str> = ids.iter().map(|s| s.as_ref()).collect();
        assert_eq!(unique.len(), ids.len());
    }

    fn collect_rs_files(dir: &Path, out: &mut Vec<std::path::PathBuf>) {
        if let Ok(entries) = std::fs::read_dir(dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.is_dir() {
                    collect_rs_files(&path, out);
                } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
                    out.push(path);
                }
            }
        }
    }

    #[test]
    fn no_raw_overflow_scrollbar_calls_outside_scroll_scope() {
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut files = Vec::new();
        collect_rs_files(&src_dir, &mut files);
        files.sort();

        let forbidden = [
            ".overflow_y_scrollbar(",
            ".overflow_x_scrollbar(",
            ".overflow_scrollbar(",
        ];
        let mut violations = Vec::new();
        for file in files {
            if file.file_name().and_then(|n| n.to_str()) == Some("scroll_scope.rs") {
                continue;
            }
            let content = std::fs::read_to_string(&file).expect("read desktop rs file");
            // Only scan non-test production code above `#[cfg(test)]`.
            let prod = content.split("#[cfg(test)]").next().unwrap_or(&content);
            for (idx, line) in prod.lines().enumerate() {
                let trimmed = line.trim_start();
                if trimmed.starts_with("//") {
                    continue;
                }
                for pat in &forbidden {
                    if line.contains(pat) {
                        violations.push(format!("{}:{}: {}", file.display(), idx + 1, trimmed));
                    }
                }
            }
        }
        assert!(
            violations.is_empty(),
            "Raw `.overflow_*scrollbar()` calls found outside `scroll_scope.rs`; use `ScopedScrollableElement::overflow_*_scrollbar_id(...)` instead:\n{}",
            violations.join("\n")
        );
    }
}

#[cfg(all(test, feature = "test-support"))]
mod gpui_tests {
    use crate::components::cards;
    use crate::components::types::CodeCellProps;
    use crate::mock::{AgentRole, AgentSessionData, AgentStatus, Block};
    use crate::state::{PaneType, PrimeAgentApp, TileNode};
    use gpui_kit::{
        div, point, px, size, App, AppContext, Context, Entity, IntoElement,
        ParentElement, Pixels, Point, Render, ScrollDelta, ScrollEvent, Styled,
        TestAppContext, VisualTestContext, Window,
    };

    fn setup(cx: &mut TestAppContext) {
        cx.update(|cx: &mut App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
        });
    }

    fn redraw(cx: &mut VisualTestContext) {
        for _ in 0..4 {
            cx.update(|w, cx| crate::test_redraw(w, cx));
            cx.run_until_parked();
        }
    }

    fn long_stdout(tag: &str, lines: usize) -> String {
        (0..lines)
            .map(|i| format!("{}-line-{:03}: payload-data-for-scroll-isolation-check", tag, i))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn make_code_cell_block(code: &str, stdout: String) -> Block {
        Block::CodeCell {
            code: code.to_string(),
            status: "ok".to_string(),
            duration: "0.05s".to_string(),
            result: String::new(),
            stdout,
            stderr: String::new(),
            persistent_vars: Vec::new(),
            internal_tools: Vec::new(),
        }
    }

    fn send_scroll_at(cx: &mut VisualTestContext, center: Point<Pixels>, dx: f32, dy: f32) {
        cx.update(|w, cx| w.simulate_mouse_move(center, cx));
        let ev = ScrollEvent {
            position: center,
            delta: ScrollDelta::Pixels(point(px(dx), px(dy))),
            ..Default::default()
        };
        cx.simulate_event(ev);
        cx.run_until_parked();
        cx.update(|w, cx| {
            let _ = w.draw(cx);
        });
    }

    fn mount_app_with_blocks<'a>(
        cx: &'a mut TestAppContext,
        blocks: Vec<Block>,
        tree: TileNode,
        expanded_keys: &[&str],
    ) -> (Entity<PrimeAgentApp>, &'a mut VisualTestContext) {
        setup(cx);
        let (app_ent, wcx) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
        wcx.simulate_resize(size(px(1280.), px(960.)));
        app_ent.update(wcx, |a, cx| {
            a.sidebar_open = false;
            a.settings_open = false;
            let mut s = AgentSessionData::new_pending("scroll-test", "/tmp");
            s.role = AgentRole::Root;
            s.status = AgentStatus::Idle;
            s.model = "test-model".into();
            s.blocks = blocks;
            a.sessions = vec![s];
            a.focus_agent_idx = 0;
            a.composer_target_agent = Some(0);
            a.preset_idx = 0;
            if a.bundle.trees.is_empty() {
                a.bundle.trees.push(tree);
            } else {
                a.bundle.trees[0] = tree;
            }
            a.expanded_blocks.clear();
            for k in expanded_keys {
                a.expanded_blocks.insert((*k).to_string());
            }
            cx.notify();
        });
        redraw(wcx);
        (app_ent, wcx)
    }

    #[gpui_kit::test]
    async fn consecutive_code_cell_outputs_scroll_independently_in_conversation(
        cx: &mut TestAppContext,
    ) {
        let blocks = vec![
            make_code_cell_block("print('a')", long_stdout("cellA", 60)),
            make_code_cell_block(
                "for i in range(10):\n    print('b', i)\n",
                long_stdout("cellB", 60),
            ),
        ];
        let tree = TileNode::Leaf {
            id: "conv-single".into(),
            pane_type: PaneType::Conversation,
            agent_idx: 0,
        };
        let (_app, wcx) = mount_app_with_blocks(
            cx,
            blocks,
            tree,
            &["conv-single:0", "conv-single:1"],
        );

        let scroll_a = wcx
            .debug_bounds("code-stdout-scroll-0-conv-single:0")
            .expect("cell A stdout viewport bounds");
        let scroll_b = wcx
            .debug_bounds("code-stdout-scroll-0-conv-single:1")
            .expect("cell B stdout viewport bounds");
        let a0 = wcx
            .debug_bounds("code-stdout-content-conv-single:0")
            .expect("cell A content bounds");
        let b0 = wcx
            .debug_bounds("code-stdout-content-conv-single:1")
            .expect("cell B content bounds");

        // Scroll cell A output down; cell B output must NOT move.
        send_scroll_at(wcx, scroll_a.center(), 0., -120.);

        let a1 = wcx
            .debug_bounds("code-stdout-content-conv-single:0")
            .expect("cell A content bounds after scroll A");
        let b1 = wcx
            .debug_bounds("code-stdout-content-conv-single:1")
            .expect("cell B content bounds after scroll A");

        assert!(
            a1.top() < a0.top() - px(40.),
            "Cell A output should scroll upward when scrolled: before={:?}, after={:?}",
            a0.top(),
            a1.top()
        );
        assert!(
            (b1.top() - b0.top()).abs() < px(0.5),
            "Cell B output must NOT scroll in lockstep with Cell A: before={:?}, after={:?}",
            b0.top(),
            b1.top()
        );

        // Now scroll cell B output independently; cell A must stay where it was.
        send_scroll_at(wcx, scroll_b.center(), 0., -80.);

        let a2 = wcx
            .debug_bounds("code-stdout-content-conv-single:0")
            .expect("cell A content bounds after scroll B");
        let b2 = wcx
            .debug_bounds("code-stdout-content-conv-single:1")
            .expect("cell B content bounds after scroll B");

        assert!(
            b2.top() < b1.top() - px(30.),
            "Cell B output should scroll independently: before={:?}, after={:?}",
            b1.top(),
            b2.top()
        );
        assert!(
            (a2.top() - a1.top()).abs() < px(0.5),
            "Cell A output must remain at its scroll offset when Cell B scrolls: before={:?}, after={:?}",
            a1.top(),
            a2.top()
        );
    }

    #[gpui_kit::test]
    async fn same_session_split_panes_keep_independent_code_cell_stdout_scroll(
        cx: &mut TestAppContext,
    ) {
        let blocks = vec![make_code_cell_block(
            "print('split')",
            long_stdout("split", 60),
        )];
        let tree = TileNode::Split {
            horizontal: true,
            ratio: 0.5,
            first: Box::new(TileNode::Leaf {
                id: "leaf-left".into(),
                pane_type: PaneType::Conversation,
                agent_idx: 0,
            }),
            second: Box::new(TileNode::Leaf {
                id: "leaf-right".into(),
                pane_type: PaneType::Conversation,
                agent_idx: 0,
            }),
        };
        let (_app, wcx) = mount_app_with_blocks(
            cx,
            blocks,
            tree,
            &["leaf-left:0", "leaf-right:0"],
        );

        let left_vp = wcx
            .debug_bounds("code-stdout-scroll-0-leaf-left:0")
            .expect("left pane stdout viewport");
        let l0 = wcx
            .debug_bounds("code-stdout-content-leaf-left:0")
            .expect("left content");
        let r0 = wcx
            .debug_bounds("code-stdout-content-leaf-right:0")
            .expect("right content");

        send_scroll_at(wcx, left_vp.center(), 0., -120.);

        let l1 = wcx
            .debug_bounds("code-stdout-content-leaf-left:0")
            .expect("left content after scroll");
        let r1 = wcx
            .debug_bounds("code-stdout-content-leaf-right:0")
            .expect("right content after scroll");

        assert!(l1.top() < l0.top() - px(40.));
        assert!(
            (r1.top() - r0.top()).abs() < px(0.5),
            "Right split pane must not scroll in lockstep with left split pane"
        );
    }

    #[gpui_kit::test]
    async fn same_file_same_line_count_diff_cards_scroll_independently(cx: &mut TestAppContext) {
        let long_line = "x".repeat(500);
        let blocks = vec![
            Block::DiffCard {
                file: "src/main.rs".into(),
                adds: 1,
                dels: 1,
                lines: vec![
                    ('-', format!("old-a {}", long_line)),
                    ('+', format!("new-a {}", long_line)),
                ],
            },
            Block::DiffCard {
                file: "src/main.rs".into(),
                adds: 1,
                dels: 1,
                lines: vec![
                    ('-', format!("old-b {}", long_line)),
                    ('+', format!("new-b {}", long_line)),
                ],
            },
        ];
        let tree = TileNode::Leaf {
            id: "diff-leaf".into(),
            pane_type: PaneType::Conversation,
            agent_idx: 0,
        };
        let (_app, wcx) = mount_app_with_blocks(cx, blocks, tree, &[]);

        let vp0 = wcx
            .debug_bounds("diff-scroll-vp-diff-leaf:0")
            .expect("diff 0 viewport");
        let c0_before = wcx
            .debug_bounds("diff-scroll-content-diff-leaf:0")
            .expect("diff 0 content");
        let c1_before = wcx
            .debug_bounds("diff-scroll-content-diff-leaf:1")
            .expect("diff 1 content");

        send_scroll_at(wcx, vp0.center(), -100., 0.);

        let c0_after = wcx
            .debug_bounds("diff-scroll-content-diff-leaf:0")
            .expect("diff 0 content after");
        let c1_after = wcx
            .debug_bounds("diff-scroll-content-diff-leaf:1")
            .expect("diff 1 content after");

        assert!(
            c0_after.left() < c0_before.left() - px(30.),
            "First diff card should scroll horizontally: before={:?}, after={:?}",
            c0_before.left(),
            c0_after.left()
        );
        assert!(
            (c1_after.left() - c1_before.left()).abs() < px(0.5),
            "Second diff card on same file must not scroll horizontally in lockstep: before={:?}, after={:?}",
            c1_before.left(),
            c1_after.left()
        );
    }

    #[gpui_kit::test]
    async fn standalone_sibling_code_cell_cards_do_not_share_scroll_state(
        cx: &mut TestAppContext,
    ) {
        setup(cx);
        struct TwoCardsView {
            app: Entity<PrimeAgentApp>,
        }
        impl Render for TwoCardsView {
            fn render(&mut self, _w: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
                let app = self.app.read(cx);
                let p = app.themes[app.theme_idx].clone();
                let c1 = CodeCellProps {
                    card_key: "standalone:0".into(),
                    session_idx: 0,
                    code: "print('a')".into(),
                    status: "ok".into(),
                    duration: "0.01s".into(),
                    result: String::new(),
                    stdout: long_stdout("sa", 60),
                    stderr: String::new(),
                    expanded: true,
                    persistent_vars: Vec::new(),
                };
                let c2 = CodeCellProps {
                    card_key: "standalone:1".into(),
                    session_idx: 0,
                    code: "print('b')".into(),
                    status: "ok".into(),
                    duration: "0.01s".into(),
                    result: String::new(),
                    stdout: long_stdout("sb", 60),
                    stderr: String::new(),
                    expanded: true,
                    persistent_vars: Vec::new(),
                };
                let (e1, e2) = self.app.update(cx, |_app, app_cx| {
                    (
                        cards::code_cell_card(&p, &c1, app_cx).into_any_element(),
                        cards::code_cell_card(&p, &c2, app_cx).into_any_element(),
                    )
                });
                div()
                    .w_full()
                    .h_full()
                    .flex()
                    .flex_col()
                    .gap(px(8.))
                    .child(e1)
                    .child(e2)
            }
        }

        let (_, wcx) = cx.add_window_view(|w, cx| {
            let app = cx.new(|cx| PrimeAgentApp::new(w, cx));
            TwoCardsView { app }
        });
        wcx.simulate_resize(size(px(900.), px(900.)));
        redraw(wcx);

        let vp_a = wcx
            .debug_bounds("code-stdout-scroll-0-standalone:0")
            .expect("standalone A viewport");
        let a0 = wcx
            .debug_bounds("code-stdout-content-standalone:0")
            .expect("standalone A content");
        let b0 = wcx
            .debug_bounds("code-stdout-content-standalone:1")
            .expect("standalone B content");

        send_scroll_at(wcx, vp_a.center(), 0., -120.);

        let a1 = wcx
            .debug_bounds("code-stdout-content-standalone:0")
            .expect("standalone A content after");
        let b1 = wcx
            .debug_bounds("code-stdout-content-standalone:1")
            .expect("standalone B content after");

        assert!(a1.top() < a0.top() - px(40.));
        assert!((b1.top() - b0.top()).abs() < px(0.5));
    }
}
