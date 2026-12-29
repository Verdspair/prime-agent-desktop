//! Benchmarks and cache-hit regression tests for long chat history rendering.

use std::sync::Arc;
use std::time::Instant;

use gpui_kit::{div, prelude::*, px, AnyElement, Context, TestAppContext};

use super::chat_history_cache::{
    self, ContentKeyedCache, StringKeyedCache,
};
use crate::components::cards;
use crate::components::markdown;
use crate::components::types::CodeCellProps;
use crate::components::verbosity::Verbosity;
use crate::mock::{AgentSessionData, Block};
use crate::state::PrimeAgentApp;
use crate::theme::ThemePalette;

fn fixture_markdown(i: usize) -> String {
    format!(
        concat!(
            "### Result summary {}\n\n",
            "The pipeline processed **{}** records with `batch_size = 256` and finished cleanly. ",
            "See [docs](https://example.com/docs/{}) for details, plus inline `Config {{ retries: 3 }}` values.\n\n",
            "- First item with **bold** text and `code`\n",
            "- Second item with `path/to/file_{}.rs` reference\n",
            "- Third item\n\n",
            "| Metric | Value |\n| --- | ---: |\n| total | {} |\n| ok | {} |\n\n",
            "> Note: keep **immutable** snapshots for block {}\n\n",
            "```rust\n",
            "pub fn process_batch_{}(items: &[u64]) -> Vec<u64> {{\n",
            "    // Compute checksums in a single pass over the input slice\n",
            "    let mut acc = Vec::with_capacity(items.len());\n",
            "    for (idx, &v) in items.iter().enumerate() {{\n",
            "        let hashed = v.wrapping_mul(0x9e3779b97f4a7c15).rotate_left(13);\n",
            "        if hashed % 3 == 0 {{ acc.push(idx as u64); }}\n",
            "    }}\n",
            "    acc\n",
            "}}\n",
            "```\n\n",
            "```python\n",
            "def summarize_rows_{}(rows):\n",
            "    # Aggregate counts by category label\n",
            "    buckets = {{}}\n",
            "    for label, value in rows:\n",
            "        buckets[label] = buckets.get(label, 0) + value\n",
            "    return {{k: v for k, v in sorted(buckets.items(), key=lambda kv: -kv[1])}}\n",
            "```\n\n",
            "Formula $x^2 + \\alpha$ and currency $5 stays plain.\n"
        ),
        i, i * 13, i, i, i * 97, i * 61, i, i, i
    )
}

fn fixture_blocks(n: usize) -> Vec<Block> {
    let mut blocks = Vec::with_capacity(n);
    for i in 0..n {
        match i % 10 {
            0 | 3 => {
                let stdout: String = (0..250)
                    .map(|r| format!("row {:04}: {{\"id\": {}, \"tag\": \"item-{}\", \"score\": {:.3}, \"ok\": true}}\n", r, i * 1000 + r, r % 7, r as f64 * 0.125))
                    .collect();
                let result = format!(
                    "{{\"summary\": {{\"batch\": {}, \"count\": 250, \"status\": \"complete\"}}, \"samples\": [{}]}}",
                    i,
                    (0..120).map(|k| format!("{{\"k\": {}, \"v\": \"value-{}\", \"flag\": false}}", k, k)).collect::<Vec<_>>().join(", ")
                );
                let code = format!(
                    "import json\nfrom collections import defaultdict\n\ndef run_batch_{}(records):\n    out = defaultdict(list)\n    for rec in records:\n        # bucket by tag\n        tag = rec.get('tag', 'none')\n        out[tag].append(rec['score'])\n    return dict(out)\n\nresult = run_batch_{}(load())\nprint(result)\n",
                    i, i
                );
                blocks.push(Block::CodeCell {
                    code,
                    status: "ok".into(),
                    duration: format!("{} ms", 12 + i),
                    stdout,
                    result,
                    stderr: String::new(),
                    internal_tools: Vec::new(),
                    persistent_vars: vec!["result".into(), "out".into()],
                });
            }
            4 => blocks.push(Block::Thinking { text: fixture_markdown(i) }),
            6 => blocks.push(Block::UserText { text: format!("Please process batch {} and summarize the results", i), time: "12:00".into() }),
            _ => blocks.push(Block::AssistantText { text: fixture_markdown(i) }),
        }
    }
    blocks
}

fn clear_all_perf_caches() {
    markdown::clear_md_caches_for_test();
    chat_history_cache::clear_rich_caches_for_test();
}

fn median(mut v: Vec<f64>) -> f64 {
    v.sort_by(|a, b| a.partial_cmp(b).unwrap());
    v[v.len() / 2]
}

#[test]
fn string_keyed_cache_respects_capacity_and_reports_hits() {
    let mut c: StringKeyedCache<Vec<u8>> = StringKeyedCache::new(4, 10_000);
    for i in 0..4 {
        let s: Arc<str> = Arc::from(format!("k{}", i));
        c.insert(s.clone(), Arc::new(vec![i as u8]), 10);
    }
    assert_eq!(c.get("k0").unwrap()[0], 0);
    for i in 4..10 {
        let s: Arc<str> = Arc::from(format!("k{}", i));
        c.insert(s, Arc::new(vec![i as u8]), 10);
        assert!(c.stats().entries <= 4);
    }
    assert!(c.stats().hit_rate() > 0.0);
}

#[test]
fn content_keyed_cache_evicts_by_total_weight_budget() {
    let mut c: ContentKeyedCache<String> = ContentKeyedCache::new(100, 300);
    for i in 0..20 {
        let key = ContentKeyedCache::<String>::key_for(&format!("payload-{}", i));
        c.insert(key, Arc::new(format!("v{}", i)), 50);
        assert_eq!(c.get(key).unwrap().as_str(), format!("v{}", i));
    }
    assert!(c.stats().entries <= 6);
}

#[test]
fn markdown_ast_full_cache_hits_for_500_distinct_messages() {
    clear_all_perf_caches();
    let texts: Vec<String> = (0..500).map(fixture_markdown).collect();
    for t in &texts {
        let (_p, body) = markdown::parse_markdown_for_render_for_test(t);
        assert!(body.len() > 5, "expected rich AST nodes");
    }
    let before = markdown::md_full_cache_stats_for_test();
    for _frame in 0..10 {
        for t in &texts {
            markdown::render_ast_for_test(t);
        }
    }
    let after = markdown::md_full_cache_stats_for_test();
    let dh = after.hits - before.hits;
    let dm = after.misses - before.misses;
    let rate = dh as f64 / (dh + dm).max(1) as f64;
    eprintln!("[history-cache] 500 markdown blocks x 10 warm frames: hits={}, misses={}, hit_rate={:.4}", dh, dm, rate);
    assert!(rate > 0.99, "expected >99% markdown AST cache hit rate, got {:.4}", rate);
}

#[test]
fn rich_stdout_and_result_caches_match_uncached_and_hit() {
    chat_history_cache::clear_rich_caches_for_test();
    let sample = "prefix log line\n{'alpha': [1, 2, 3], 'beta': {'nested': True, 'text': 'hello'}}, more log\n";
    let direct = crate::components::rich_value::analyze_stdout(sample);
    let cached1 = chat_history_cache::analyze_stdout_cached(sample);
    assert_eq!(format!("{:?}", direct.segments), format!("{:?}", cached1.segments));

    let res = r#"{"items": [1, 2, 3, {"a": true}], "count": 4}"#;
    let direct_rv = crate::components::rich_value::RichValue::from_text_repr(res);
    let cached_rv1 = chat_history_cache::rich_result_cached(res);
    assert_eq!(direct_rv.is_structured(), cached_rv1.is_structured());
    assert_eq!(format!("{:?}", direct_rv), format!("{:?}", cached_rv1));

    let s0 = chat_history_cache::stdout_cache_stats();
    let r0 = chat_history_cache::rich_result_cache_stats();
    for _ in 0..100 {
        std::hint::black_box(chat_history_cache::analyze_stdout_cached(sample));
        std::hint::black_box(chat_history_cache::rich_result_cached(res));
    }
    let s1 = chat_history_cache::stdout_cache_stats();
    let r1 = chat_history_cache::rich_result_cache_stats();
    assert_eq!(s1.hits - s0.hits, 100, "expected 100 stdout cache hits");
    assert_eq!(r1.hits - r0.hits, 100, "expected 100 rich result cache hits");
}

#[gpui_kit::test]
fn bench_markdown_and_code_highlight_30_frames(cx: &mut TestAppContext) {
    cx.update(|app_cx: &mut gpui_kit::App| {
        crate::load_fonts_for_test(app_cx);
        crate::register_test_assets(app_cx);
        gpui_kit::init(app_cx);
    });
    let (app_ent, _) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));
    let texts: Vec<String> = (0..300).map(fixture_markdown).collect();

    let mut uncached = Vec::new();
    for _ in 0..8 {
        app_ent.update(cx, |app, acx| {
            clear_all_perf_caches();
            let p = app.theme().clone();
            let t0 = Instant::now();
            for (i, t) in texts.iter().enumerate() {
                std::hint::black_box(markdown::render_markdown_with_id(&format!("msg-mdperf:{}", i), t, None, &p, acx));
            }
            uncached.push(t0.elapsed().as_secs_f64() * 1000.0);
        });
    }
    let mut warm = Vec::new();
    for r in 0..32 {
        app_ent.update(cx, |app, acx| {
            let p = app.theme().clone();
            let t0 = Instant::now();
            for (i, t) in texts.iter().enumerate() {
                std::hint::black_box(markdown::render_markdown_with_id(&format!("msg-mdperf:{}", i), t, None, &p, acx));
            }
            if r >= 2 { warm.push(t0.elapsed().as_secs_f64() * 1000.0); }
        });
    }
    let u_med = median(uncached);
    let w_med = median(warm);
    eprintln!("[md-hl-perf] 300 markdown msgs (code + lists + tables) x 30 frames: uncached median={:.2} ms, warm median={:.2} ms, speedup={:.2}x", u_med, w_med, u_med / w_med.max(0.01));
    assert!(u_med > w_med * 1.4, "expected >1.4x warm markdown speedup ({:.2} ms vs {:.2} ms)", u_med, w_med);
}

#[gpui_kit::test]
fn bench_conversation_blocks_500_30_frames(cx: &mut TestAppContext) {
    cx.update(|app_cx: &mut gpui_kit::App| {
        crate::load_fonts_for_test(app_cx);
        crate::register_test_assets(app_cx);
        gpui_kit::init(app_cx);
    });
    let (app_ent, _) = cx.add_window_view(|w, cx| PrimeAgentApp::new(w, cx));

    // Production default code display pref is false (collapsed compact receipts); test both production default
    // and code-expanded preview window over 500 realistic blocks via the real `layout::render_conversation_blocks`.
    for code_default in [false, true] {
        crate::components::code_display_prefs::set_test_code_expanded_default(Some(code_default));
        let mut s = AgentSessionData::new_pending("history-perf-session", "C:/tmp/history-perf");
        s.blocks = fixture_blocks(500);
        s.status = crate::mock::AgentStatus::Idle;

        let mut uncached = Vec::new();
        for _ in 0..6 {
            app_ent.update(cx, |app, acx| {
                clear_all_perf_caches();
                app.sessions = vec![s.clone()];
                let t0 = Instant::now();
                let el = crate::layout::render_conversation_blocks(app, "bench-leaf", 0, acx);
                uncached.push(t0.elapsed().as_secs_f64() * 1000.0);
                std::hint::black_box(el);
            });
        }
        let mut warm = Vec::new();
        for r in 0..32 {
            app_ent.update(cx, |app, acx| {
                let t0 = Instant::now();
                let el = crate::layout::render_conversation_blocks(app, "bench-leaf", 0, acx);
                let ms = t0.elapsed().as_secs_f64() * 1000.0;
                std::hint::black_box(el);
                if r >= 2 { warm.push(ms); }
            });
        }
        crate::components::code_display_prefs::set_test_code_expanded_default(None);
        let u_med = median(uncached);
        let w_med = median(warm);
        eprintln!(
            "[conversation-500-perf] code_expanded_default={}: legacy-uncached median={:.2} ms, warm cached median={:.2} ms, speedup={:.2}x",
            code_default, u_med, w_med, u_med / w_med.max(0.01)
        );
        assert!(u_med > w_med * 1.3, "expected >1.3x speedup on 500-block conversation render (uncached {:.2} ms, warm {:.2} ms)", u_med, w_med);
    }
}

#[test]
fn string_keyed_cache_disambiguates_same_prefix_and_suffix() {
    let mut c: StringKeyedCache<usize> = StringKeyedCache::new(16, 100_000);
    let s1 = format!("{}MIDDLE-ONE{}", "x".repeat(300), "y".repeat(300));
    let s2 = format!("{}MIDDLE-TWO{}", "x".repeat(300), "y".repeat(300));
    assert_eq!(s1.len(), s2.len());
    c.insert(Arc::from(s1.as_str()), Arc::new(1), s1.len());
    c.insert(Arc::from(s2.as_str()), Arc::new(2), s2.len());
    assert_eq!(*c.get(&s1).unwrap(), 1, "must not return wrong value on bucket collision");
    assert_eq!(*c.get(&s2).unwrap(), 2, "must return exact match");
}
