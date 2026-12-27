//! Regression tests for Spawn card dedup/task preview, UTF-8-safe RichValue literal scanning,
//! and Python cell collapsed-receipt cleanup.
//! Executed via equivalent #[cfg(test)] modules inside `rich_value/mod.rs` and `components/cards.rs`
//! (parent agent may also mount this file in `lib.rs` when running full QA suites).
#![cfg(test)]

use crate::components::cards::{code_cell_receipt_preview, dedup_spawn_identities, spawn_task_preview};
use crate::components::rich_value::{analyze_stdout, find_literal_spans, truncate_preview};

#[test]
fn utf8_find_literal_spans_handles_cjk_and_emoji() {
    for s in [
        "保{'a': 1}",
        "保护 result = {'键': '值🚀', 'ok': True} 尾部",
        "标签: {'嵌套': {'中文': [1, 2, '三']}}",
    ] {
        for (a, b) in find_literal_spans(s, 16) {
            assert!(s.is_char_boundary(a) && s.is_char_boundary(b));
            let _ = &s[a..b];
        }
        let _ = analyze_stdout(s);
    }
}

#[test]
fn spawn_preview_and_dedup_behave() {
    let p = spawn_task_preview("中文任务\n第二行🛡️".repeat(20).as_str(), 30);
    assert!(p.chars().count() <= 30 && !p.contains('\n'));
    let items = vec![("a".into(), 1usize), ("a".into(), 1usize), ("b".into(), 2usize)];
    assert_eq!(dedup_spawn_identities(&items), vec![0, 2]);
}

#[test]
fn code_cell_receipt_drops_stale_kernel_banner() {
    assert_eq!(code_cell_receipt_preview("Running... Starting Python kernel...", "", "", "running"), "");
    let _ = truncate_preview("保护🛡️测试文本", 5);
}
