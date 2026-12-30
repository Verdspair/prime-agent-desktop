//! Tests for `link_pills` pure URL classification, AST repair, background-open
//! planning and GPUI rendering of interactive link capsules.

use super::*;
use crate::components::markdown as md;
use gpui_kit::{px, size, Modifiers, MouseButton, TestAppContext};
use markdown::mdast::Node;
use std::cell::RefCell;
use std::path::PathBuf;
use std::time::{Duration, Instant};
use crate::state::PrimeAgentApp;

#[test]
fn url_cleaning_strips_emphasis_and_cjk_punctuation() {
    assert_eq!(
        clean_bare_url("https://github.com/a/b"),
        "https://github.com/a/b"
    );
    assert_eq!(
        clean_bare_url("https://github.com/a/b"),
        "https://github.com/a/b"
    );
    // Fullwidth CJK trailing text and punctuation must not be swallowed.
    let (clean, tail) = split_clean_url_and_tail("https://github.com/a/b**（私有）");
    assert_eq!(clean, "https://github.com/a/b");
    assert!(tail.starts_with("**"));
    assert_eq!(
        clean_bare_url("https://github.com/a/b（私有）"),
        "https://github.com/a/b"
    );
    assert_eq!(
        clean_bare_url("https://example.com/path."),
        "https://example.com/path"
    );
    assert_eq!(
        clean_bare_url("https://example.com/path),"),
        "https://example.com/path"
    );
    assert_eq!(
        clean_bare_url("https://example.com/foo(bar)"),
        "https://example.com/foo(bar)"
    );
    assert_eq!(
        clean_bare_url("https://example.com/a，下一句"),
        "https://example.com/a"
    );
}

#[test]
fn link_kind_classification_repo_pr_issue_local_other() {
    let repo = parse_link("https://github.com/nkanf-dev/wallhaven-daily", None).unwrap();
    assert!(matches!(repo.kind, LinkKind::Repo { .. }));
    assert_eq!(repo.label, "github.com/nkanf-dev/wallhaven-daily");

    let pr = parse_link("https://github.com/rust-lang/rust/pull/12345", None).unwrap();
    match pr.kind {
        LinkKind::RepoItem { ref owner, ref repo, number, is_pr } => {
            assert_eq!(owner, "rust-lang");
            assert_eq!(repo, "rust");
            assert_eq!(number, 12345);
            assert!(is_pr);
        }
        _ => panic!("expected RepoItem PR, got {:?}", pr),
    }

    let issue = parse_link("https://github.com/nkanf-dev/wallhaven-daily/issues/42", None).unwrap();
    assert_eq!(issue.kind.item_number(), Some(42));
    assert_eq!(issue.kind.owner_repo(), Some(("nkanf-dev", "wallhaven-daily")));
    assert_eq!(issue.label, "nkanf-dev/wallhaven-daily #42");

    let gl_mr = parse_link("https://gitlab.com/group/sub/repo/-/merge_requests/7", None).unwrap();
    assert!(matches!(gl_mr.kind, LinkKind::RepoItem { number: 7, is_pr: true, .. }));

    let local = parse_link("file:///C:/Users/a.txt", None).unwrap();
    assert!(matches!(local.kind, LinkKind::LocalFile { .. }));
    assert_eq!(file_url_to_local_path("file:///C:/Users/a%20b.txt"), "C:\\Users\\a b.txt");

    let mail = parse_link("mailto:dev@example.com", None).unwrap();
    assert_eq!(mail.kind, LinkKind::Other);
    assert_eq!(mail.label, "dev@example.com");

    // Explicit label is preserved for capsules when meaningful.
    let labeled = parse_link("https://github.com/a/b/issues/9", Some("Issue 9 in wallhaven")).unwrap();
    assert_eq!(labeled.label, "Issue 9 in wallhaven");

    // Unsafe schemes never produce interactive pills.
    assert!(parse_link("javascript:alert(1)", None).is_none());
}

#[test]
fn file_url_to_local_path_supports_windows_unc_and_posix() {
    // Windows drive forms (existing compatibility).
    assert_eq!(
        file_url_to_local_path("file:///C:/Users/a%20b.txt"),
        r"C:\Users\a b.txt"
    );
    assert_eq!(
        file_url_to_local_path("file://localhost/C:/Users/a%20b.txt"),
        r"C:\Users\a b.txt"
    );
    assert_eq!(
        file_url_to_local_path("file://C:/Users/a%20b.txt"),
        r"C:\Users\a b.txt"
    );
    assert_eq!(
        file_url_to_local_path("file:///C:/tmp/dir/"),
        r"C:\tmp\dir\"
    );

    // Windows UNC host form.
    assert_eq!(
        file_url_to_local_path("file://server/share/docs/my%20file.txt"),
        r"\\server\share\docs\my file.txt"
    );

    // POSIX absolute paths keep leading '/' and '/' separators.
    assert_eq!(
        file_url_to_local_path("file:///Users/a%20b.txt"),
        "/Users/a b.txt"
    );
    assert_eq!(
        file_url_to_local_path("file://localhost/home/dev/my%20doc.md"),
        "/home/dev/my doc.md"
    );
    assert_eq!(file_url_to_local_path("file:///tmp/dir/"), "/tmp/dir/");
    assert_eq!(
        file_url_to_local_path("file:///home/user/%E4%B8%AD%E6%96%87.md"),
        "/home/user/中文.md"
    );

    // Link classification and open planning for POSIX paths.
    let posix_dir = parse_link("file:///tmp/dir/", None).unwrap();
    assert_eq!(posix_dir.kind, LinkKind::LocalFile { is_dir_hint: true });
    assert_eq!(posix_dir.label, "dir");
    assert_eq!(
        plan_link_open(&posix_dir, true),
        LinkOpenAction::RevealLocalPath(PathBuf::from("/tmp/dir/"))
    );

    let posix_file = parse_link("file://localhost/home/dev/my%20doc.md", None).unwrap();
    assert_eq!(posix_file.kind, LinkKind::LocalFile { is_dir_hint: false });
    assert_eq!(posix_file.label, "dev/my doc.md");
    assert_eq!(
        plan_link_open(&posix_file, false),
        LinkOpenAction::OpenLocalPath(PathBuf::from("/home/dev/my doc.md"))
    );
}

#[test]
fn ast_repair_bold_bare_url_removes_literal_stars_and_keeps_prose() {
    let src = "仓库已推送到 **https://github.com/nkanf-dev/wallhaven-daily**（目前是私有仓库，想公开的话一句话我就能改）。";
    let mut ast = md::parse_markdown_ast(src);
    self::repair_link_nodes(&mut ast);

    // Gather all link URLs and plain text recursively via full walker.
    fn walk(n: &Node, links: &mut Vec<String>, text: &mut String, has_strong: &mut bool) {
        match n {
            Node::Link(l) => {
                links.push(l.url.clone());
                for c in &l.children { walk(c, links, text, has_strong); }
            }
            Node::Text(t) => text.push_str(&t.value),
            Node::Strong(s) => { *has_strong = true; for c in &s.children { walk(c, links, text, has_strong); } }
            _ => {
                if let Node::Paragraph(p) = n {
                    for c in &p.children { walk(c, links, text, has_strong); }
                }
            }
        }
    }
    let mut links = Vec::new();
    let mut text = String::new();
    let mut has_strong = false;
    for n in &ast { walk(n, &mut links, &mut text, &mut has_strong); }

    assert_eq!(links, vec!["https://github.com/nkanf-dev/wallhaven-daily".to_string()]);
    assert!(has_strong, "bold wrapper preserved around repaired link");
    assert!(!text.contains("**"), "no literal ** left in text nodes: {:?}", text);
    assert!(text.contains("（目前是私有仓库"), "Chinese parenthetical prose kept: {:?}", text);
    assert!(text.contains("想公开的话一句话我就能改"), "full trailing sentence kept");
}

#[test]
fn code_blocks_and_inline_code_are_never_linkified() {
    let src = "```\nhttps://github.com/a/b\n```\n\n`https://github.com/a/b` 和 `file:///C:/a.txt`";
    let ast = md::parse_markdown_ast(src);
    // AST must keep code URL as Code / InlineCode, with zero Link nodes outside code.
    fn count_links(n: &Node) -> usize {
        match n {
            Node::Link(_) => 1,
            Node::Paragraph(p) => p.children.iter().map(count_links).sum(),
            _ => 0,
        }
    }
    assert_eq!(ast.iter().map(count_links).sum::<usize>(), 0);

    // `split_bare_urls_in_text` is only called on non-code Text nodes. Verify
    // inline code's InlineBuffer span has `code == true` and produces no pill.
    let p = local_test_palette();
    let ctx = md::RenderCtx {
        id_prefix: "code-test".into(),
        p: &p,
        base_color: p.c(&p.text_primary),
        body_size: 14.0,
        line_height: 21.0,
        code_font_size: 12.0,
        quiet: false,
        definitions: Default::default(),
        element_seq: std::cell::Cell::new(0),
    };
    if let Some(Node::Paragraph(para)) = ast.get(1) {
        let buf = md::build_inline(&para.children, &md::InlineStyle::default(), &ctx);
        assert!(buf.spans.iter().any(|(r, st)| st.code && buf.text.get(r.clone()).unwrap_or("").contains("https://github.com/a/b")));
        assert!(buf.link_ranges.is_empty());
    } else {
        panic!("expected inline code paragraph");
    }
}

#[test]
fn bare_url_segment_splitter_handles_mixed_prose() {
    let segs = self::split_bare_urls_in_text("看 https://github.com/a/b 和 file:///C:/tmp/a.log（完）。");
    let urls: Vec<String> = segs
        .iter()
        .filter_map(|s| match s {
            self::BareUrlSegment::Url(u) => Some(u.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(urls, vec!["https://github.com/a/b", "file:///C:/tmp/a.log"]);
}

#[test]
fn link_open_planning_throttle_and_cache() {
    let repo = parse_link("https://github.com/a/b", None).unwrap();
    assert_eq!(plan_link_open(&repo, false), LinkOpenAction::OpenUrl("https://github.com/a/b".into()));

    let local = parse_link("file:///C:/Users/a.txt", None).unwrap();
    assert_eq!(
        plan_link_open(&local, true),
        LinkOpenAction::RevealLocalPath(PathBuf::from("C:\\Users\\a.txt"))
    );

    // Throttle logic: 1.2s dedupe window per URL.
    let mut map = HashMap::new();
    let t0 = Instant::now();
    assert!(record_open_throttle_at(&mut map, "u1", t0));
    assert!(!record_open_throttle_at(&mut map, "u1", t0 + Duration::from_millis(1199)));
    assert!(record_open_throttle_at(&mut map, "u1", t0 + Duration::from_millis(1201)));
    assert!(record_open_throttle_at(&mut map, "u2", t0));

    // Dry-run open never launches external browser.
    let mut captured = Vec::new();
    assert!(self::dry_run_open_action(&plan_link_open(&repo, false), &mut captured));
    assert_eq!(captured.len(), 1);

    // Cache bounded at 512.
    for i in 0..600 {
        let _ = parsed_link_cached(&format!("https://example.com/path/{}", i), None);
    }
    assert!(parsed_link_cache_len_for_test() <= 512);
}

#[test]
fn strip_prefix_ci_and_host_without_www_handle_multibyte_utf8_safely() {
    assert_eq!(strip_prefix_ci("中文测试文档", "www."), None);
    assert_eq!(strip_prefix_ci("🚀🎉🔥✨", "https://"), None);
    assert_eq!(strip_prefix_ci("HTTPS://example.com/中文", "https://"), Some("example.com/中文"));
    let (host, segs, _) = host_without_www("中文链接地址");
    assert_eq!(host, "中文链接地址");
    assert!(segs.is_empty());
}

#[test]
fn repair_bare_links_strips_emphasis_with_trailing_space_before_link() {
    let mut nodes = vec![
        Node::Text(markdown::mdast::Text { value: "See ** ".to_string(), position: None }),
        Node::Link(markdown::mdast::Link {
            url: "https://example.com/doc**".to_string(),
            title: None,
            children: vec![Node::Text(markdown::mdast::Text {
                value: "https://example.com/doc**".to_string(),
                position: None,
            })],
            position: None,
        }),
    ];
    repair_link_nodes(&mut nodes);
    match &nodes[0] {
        Node::Text(t) => assert_eq!(t.value, "See ", "must strip `** ` cleanly without leaving stray `*`"),
        other => panic!("expected Text node, got {:?}", other),
    }
    assert!(matches!(&nodes[1], Node::Strong(_)));
}

// ---------------------------------------------------------------------------
// GPUI rendering + interaction tests
// ---------------------------------------------------------------------------

thread_local! {
    static CAPTURED_OPENS: RefCell<Vec<LinkOpenAction>> = const { RefCell::new(Vec::new()) };
}

fn capture_open_hook(action: &LinkOpenAction) {
    CAPTURED_OPENS.with(|c| c.borrow_mut().push(action.clone()));
}

struct LinkPillProbe {
    app_ent: gpui_kit::Entity<PrimeAgentApp>,
    markdown_src: String,
}

impl Render for LinkPillProbe {
    fn render(&mut self, _: &mut gpui_kit::Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.app_ent.update(cx, |app, acx| {
            let p = app.theme().clone();
            div()
                .w(px(900.))
                .p(px(16.))
                .child(md::render_markdown_with_id("lp-test", &self.markdown_src, None, &p, acx))
                .into_any_element()
        })
    }
}

#[gpui_kit::test]
fn bold_repo_url_renders_pill_without_literal_stars_and_handles_clicks(cx: &mut TestAppContext) {
    cx.update(|cx: &mut gpui_kit::App| {
        crate::load_fonts_for_test(cx);
        crate::register_test_assets(cx);
        gpui_kit::init(cx);
    });
    let (app_ent, _) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
    let src = "仓库已推送到 **https://github.com/nkanf-dev/wallhaven-daily**（目前是私有仓库，想公开的话一句话我就能改）。";

    let (_pre, nodes) = md::parse_markdown_for_render_for_test(src);
    let mut text_buf = String::new();
    if let Some(Node::Paragraph(para)) = nodes.first() {
        let pal = local_test_palette();
        let ctx = md::RenderCtx {
            id_prefix: "lp-inline-check".into(),
            p: &pal,
            base_color: pal.c(&pal.text_primary),
            body_size: 14.0,
            line_height: 21.0,
            code_font_size: 12.0,
            quiet: false,
            definitions: Default::default(),
            element_seq: std::cell::Cell::new(0),
        };
        let buf = md::build_inline(&para.children, &md::InlineStyle::default(), &ctx);
        assert!(!buf.text.contains("**"), "inline text has no literal **: {}", buf.text);
        text_buf = buf.text.clone();
        assert_eq!(buf.link_ranges.len(), 1);
    }
    assert!(text_buf.contains("目前是私有仓库"));

    let h = cx.add_window(|_w, _cx| LinkPillProbe {
        app_ent: app_ent.clone(),
        markdown_src: src.to_string(),
    });
    let mut wcx = gpui_kit::VisualTestContext::from_window(h.into(), cx);
    wcx.simulate_resize(size(px(1000.), px(600.)));
    wcx.run_until_parked();
    for _ in 0..3 {
        wcx.update(|w, cx| crate::test_redraw(w, cx));
        wcx.run_until_parked();
    }

    // Link capsule `debug_selector("link-pill-...")` must be painted into bounds map.
    let sel_bound = wcx.debug_bounds("link-pill-lp-test-pill-0")
        .or_else(|| wcx.debug_bounds("link-pill-lp-test-pill-1"))
        .or_else(|| wcx.debug_bounds("link-pill-lp-test-pill-2"));
    let sel_bound = sel_bound.expect("link pill debug_selector bounds recorded (link-pill-...)");

    // Install test open hook so left-click is captured without launching a browser.
    CAPTURED_OPENS.with(|c| c.borrow_mut().clear());
    set_test_open_hook(Some(capture_open_hook));

    let click_pos = sel_bound.center();
    wcx.simulate_click(click_pos, Modifiers::default());
    wcx.run_until_parked();
    let opens = CAPTURED_OPENS.with(|c| c.borrow().clone());
    assert_eq!(opens.len(), 1, "left click dispatched open via hook: {:?}", opens);
    assert_eq!(opens[0], LinkOpenAction::OpenUrl("https://github.com/nkanf-dev/wallhaven-daily".into()));

    // Right-click opens link context menu with Open in Browser / Copy URL / Copy Link Text.
    wcx.simulate_event(gpui_kit::MouseDownEvent {
        position: click_pos,
        modifiers: Modifiers::default(),
        button: MouseButton::Right,
        click_count: 1,
        first_mouse: false,
    });
    wcx.run_until_parked();
    for _ in 0..2 {
        wcx.update(|w, cx| crate::test_redraw(w, cx));
        wcx.run_until_parked();
    }
    assert!(self::link_pill_context_menu_is_open(), "right click opens link menu");

    // Find the link menu item bounds by known pill_id selectors (`{pill_id}-open`).
    let pill_base = wcx.debug_bounds("lp-test-pill-1-open")
        .map(|_| "lp-test-pill-1")
        .or_else(|| {
            if wcx.debug_bounds("lp-test-pill-0-open").is_some() {
                Some("lp-test-pill-0")
            } else if wcx.debug_bounds("lp-test-pill-2-open").is_some() {
                Some("lp-test-pill-2")
            } else {
                None
            }
        })
        .expect("link menu Open item debug_selector bounds exist");
    assert!(wcx.debug_bounds(Box::leak(format!("{}-copy-url", pill_base).into_boxed_str())).is_some());
    assert!(wcx.debug_bounds(Box::leak(format!("{}-copy-text", pill_base).into_boxed_str())).is_some());

    wcx.update(|_w, app| self::close_link_pill_context_menu(app));
    set_test_open_hook(None);
}

#[gpui_kit::test]
fn inline_code_urls_stay_code_not_link_pills(cx: &mut TestAppContext) {
    cx.update(|cx: &mut gpui_kit::App| {
        crate::load_fonts_for_test(cx);
        crate::register_test_assets(cx);
        gpui_kit::init(cx);
    });
    let (app_ent, _) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
    let src = "行内代码 `https://github.com/a/b` 不应变胶囊\n\n```\nhttps://github.com/c/d\n```";
    let h = cx.add_window(|_w, _cx| LinkPillProbe {
        app_ent: app_ent.clone(),
        markdown_src: src.to_string(),
    });
    let mut wcx = gpui_kit::VisualTestContext::from_window(h.into(), cx);
    wcx.simulate_resize(size(px(900.), px(600.)));
    wcx.run_until_parked();
    wcx.update(|w, cx| crate::test_redraw(w, cx));

    // None of the link pills should be rendered for code URLs.
    assert!(wcx.debug_bounds("link-pill-lp-test-pill-0").is_none());
    assert!(wcx.debug_bounds("link-pill-lp-test-pill-1").is_none());
    // Code block text is painted by SelectableText (code card) rather than link pill.
}

    fn local_test_palette() -> ThemePalette {
        serde_json::from_value(serde_json::json!({
            "name": "test",
            "bg_window": "#14171e", "bg_sidebar": "#1f2022", "bg_base": "#14171e",
            "bg_card": "#1c1f27", "bg_elevated": "#232732", "bg_input": "#1c1f27",
            "bg_hover": "#2a2c30", "bg_active": "#2e333d", "bg_selected": "#2e333d",
            "border_subtle": "#282b33", "border_strong": "#404040", "border_focus": "#78a0e8",
            "text_primary": "#e6e8ec", "text_secondary": "#bfc3cc", "text_muted": "#8d939d",
            "text_faint": "#5f6570", "accent": "#78a0e8", "accent_soft": "#1d2a3d",
            "agent_msg": "#6eb5ae", "agent_msg_bg": "#182825", "sibling": "#b39ddb",
            "sibling_bg": "#251f33", "success": "#6ab04c", "warning": "#d4a353",
            "error": "#d46a6a", "running": "#78a0e8", "idle": "#8d939d",
            "diff_add_bg": "#1b2e22", "diff_add_text": "#9be39b",
            "diff_del_bg": "#331d20", "diff_del_text": "#f0a0a0",
            "code_bg": "#101218", "code_kw": "#c792ea", "code_str": "#a5d6ff",
            "code_fn": "#82aaff", "code_num": "#f78c6c", "code_comment": "#676e95"
        })).expect("valid palette")
    }