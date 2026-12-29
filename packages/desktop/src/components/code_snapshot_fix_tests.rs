//! Regression tests for Python CodeCell placeholder `Executed Python cell (code not in snapshot)`.
//!
//! Covers live streaming sequences where Python code arrives after start, on later
//! tool_execution_update / assistant message_end / history refresh, and must never
//! leave or regress the card's header summary to the placeholder when code is known.

#![cfg(all(test, feature = "test-support"))]

use serde_json::{json, Value};
use gpui_kit::TestAppContext;

use crate::bridge_state::{apply_history_payload_to_slot, apply_session_stream_event, convert_history_blocks, register_session_alias};
use crate::components::cards::code_cell_code_summary;
use crate::mock::{AgentRole, AgentSessionData, AgentStatus, Block};
use crate::state::PrimeAgentApp;

fn setup_gpui(cx: &mut TestAppContext) {
    cx.update(|cx: &mut gpui_kit::App| {
        crate::load_fonts_for_test(cx);
        crate::register_test_assets(cx);
        gpui_kit::init(cx);
        crate::bind_global_keys(cx);
    });
}

fn make_app(cx: &mut TestAppContext, sid: &str) -> gpui_kit::Entity<PrimeAgentApp> {
    setup_gpui(cx);
    let sid_s = sid.to_string();
    let (entity, _vcx) = cx.add_window_view(move |window, cx| {
        let mut app = PrimeAgentApp::new(window, cx);
        let mut s = AgentSessionData::new_pending(&sid_s, "C:/tmp");
        s.role = AgentRole::Root;
        s.status = AgentStatus::Idle;
        app.sessions = vec![s];
        app.session_id_to_index.insert(sid_s.clone(), 0);
        app.active_session_id = Some(sid_s);
        app
    });
    entity
}

fn cell_summaries(app: &PrimeAgentApp) -> Vec<(String, String, String, String)> {
    app.sessions[0].blocks.iter().filter_map(|b| match b {
        Block::CodeCell { code, status, stdout, result, .. } => {
            let has_out = !stdout.trim().is_empty() || !result.trim().is_empty();
            Some((code.clone(), status.clone(), stdout.clone(), code_cell_code_summary(code, has_out, status)))
        }
        _ => None,
    }).collect()
}

fn history_for(tc_id: &str, py_code: &str, out_text: &str) -> Value {
    json!({
        "messages": [
            {
                "role": "assistant",
                "content": [
                    { "type": "text", "text": "先查看 svg() 的实现。" },
                    { "type": "toolCall", "id": tc_id, "name": "ipython", "arguments": { "code": py_code } }
                ]
            },
            {
                "role": "toolResult",
                "toolCallId": tc_id,
                "toolName": "ipython",
                "isError": false,
                "content": [{ "type": "text", "text": out_text }],
                "details": { "status": "ok", "stdout": out_text, "durationMs": 15 }
            }
        ]
    })
}

#[gpui_kit::test]
fn start_without_code_then_update_and_end_backfill_code(cx: &mut TestAppContext) {
    let sid = "act-snap-1";
    let tc_id = "tc-snap-update-1";
    let py_code = "for f in src.rglob('*.rs'):\n    t = f.read_text()\n    print('pub fn svg')";
    let ent = make_app(cx, sid);

    ent.update(cx, |app, _| {
        app.sessions[0].status = AgentStatus::Running;
        // 1) tool_execution_start arrives with empty args (or no code yet).
        let start = json!({
            "activeSessionId": sid, "type": "tool_execution_start",
            "toolCallId": tc_id, "toolName": "ipython", "args": {}
        });
        apply_session_stream_event(app, &start, Some(sid));

        // 2) tool_execution_update carries the code in args AND stdout chunk -> early-return path must still backfill code.
        let upd = json!({
            "activeSessionId": sid, "type": "tool_execution_update",
            "toolCallId": tc_id, "toolName": "ipython",
            "args": { "code": py_code },
            "partialResult": { "content": [{ "type": "text", "text": "pub fn svg() -> Svg" }], "details": { "status": "ok" } }
        });
        apply_session_stream_event(app, &upd, Some(sid));

        let summaries = cell_summaries(app);
        assert!(!summaries.is_empty(), "expected CodeCell after start+update");
        for (_, _, _, summary) in &summaries {
            assert!(!summary.contains("code not in snapshot"), "placeholder must not show once code arrived: {summaries:?}");
        }
        assert!(summaries.iter().any(|(c, _, _, _)| c == py_code), "cell must contain exact Python code, got {summaries:?}");

        // 3) tool_execution_end without args completes and must preserve code.
        let end = json!({
            "activeSessionId": sid, "type": "tool_execution_end",
            "toolCallId": tc_id, "toolName": "ipython", "isError": false,
            "result": { "content": [{ "type": "text", "text": "pub fn svg() -> Svg" }], "details": { "stdout": "pub fn svg() -> Svg", "status": "ok", "durationMs": 10 } }
        });
        apply_session_stream_event(app, &end, Some(sid));
        let after_end = cell_summaries(app);
        assert_eq!(after_end.len(), 1, "expected single merged CodeCell after end: {after_end:?}");
        assert_eq!(after_end[0].0, py_code);
        assert_ne!(after_end[0].1, "running");
        assert!(!after_end[0].3.contains("code not in snapshot"));

        // 4) A late/replayed update with empty code must NOT regress code back to empty placeholder.
        let late_upd = json!({
            "activeSessionId": sid, "type": "tool_execution_update",
            "toolCallId": tc_id, "toolName": "ipython", "args": {},
            "partialResult": { "content": [{ "type": "text", "text": "pub fn svg() -> Svg" }] }
        });
        apply_session_stream_event(app, &late_upd, Some(sid));
        let after_late = cell_summaries(app);
        assert!(after_late.iter().all(|(c, _, _, s)| c == py_code && !s.contains("code not in snapshot")), "late empty update must not wipe code: {after_late:?}");
    });
}

#[gpui_kit::test]
fn missed_start_assistant_message_end_supplies_code_before_tool_result(cx: &mut TestAppContext) {
    let sid = "act-snap-2";
    let tc_id = "tc-snap-assistant-end";
    let py_code = "print('pub fn svg() -> Svg {\\n    Svg {\\n}')";
    let ent = make_app(cx, sid);

    ent.update(cx, |app, _| {
        app.sessions[0].status = AgentStatus::Running;
        // Assistant message_end always precedes tool_execution_start in agent-loop, and carries full toolCall arguments.
        let msg_end = json!({
            "activeSessionId": sid, "type": "message_end",
            "message": {
                "role": "assistant",
                "content": [
                    { "type": "text", "text": "先读一下 svg 定义。" },
                    { "type": "toolCall", "id": tc_id, "name": "ipython", "arguments": { "code": py_code } }
                ]
            }
        });
        apply_session_stream_event(app, &msg_end, Some(sid));

        // Even if tool_execution_start is missed (watching mid-turn), toolResult message_end must render code, not placeholder.
        let tr_end = json!({
            "activeSessionId": sid, "type": "message_end",
            "message": {
                "role": "toolResult", "toolCallId": tc_id, "toolName": "ipython", "isError": false,
                "content": [{ "type": "text", "text": "pub fn svg() -> Svg {" }],
                "details": { "status": "ok", "stdout": "pub fn svg() -> Svg {", "durationMs": 12 }
            }
        });
        apply_session_stream_event(app, &tr_end, Some(sid));

        let summaries = cell_summaries(app);
        assert!(!summaries.is_empty(), "expected CodeCell from toolResult supplement, got {summaries:?}");
        assert!(summaries.iter().all(|(c, _, _, s)| c == py_code && !s.contains("code not in snapshot")),
            "expected backfilled code from assistant message_end, got {summaries:?}");
    });
}

#[gpui_kit::test]
fn mid_stream_and_final_history_refresh_backfill_empty_live_cells(cx: &mut TestAppContext) {
    let sid = "act-snap-3";
    let tc_id = "tc-snap-hist-merge";
    let py_code = "from pathlib import Path\nprint(Path('src/svg.rs').read_text()[:200])";
    let out_text = "pub fn svg() -> Svg {\n    Svg {\n        interactivity: Interactivity::new(),\n    }\n}";
    let ent = make_app(cx, sid);

    ent.update(cx, |app, _| {
        app.sessions[0].status = AgentStatus::Running;
        let start = json!({
            "activeSessionId": sid, "type": "tool_execution_start",
            "toolCallId": tc_id, "toolName": "ipython", "args": {}
        });
        apply_session_stream_event(app, &start, Some(sid));
        let upd = json!({
            "activeSessionId": sid, "type": "tool_execution_update",
            "toolCallId": tc_id, "toolName": "ipython",
            "partialResult": { "content": [{ "type": "text", "text": out_text }], "details": { "stdout": out_text, "status": "ok" } }
        });
        apply_session_stream_event(app, &upd, Some(sid));

        let before = cell_summaries(app);
        assert!(before.iter().any(|(c, _, _, _)| c.trim().is_empty()), "precondition: live card code is empty before history: {before:?}");
        assert_eq!(code_cell_code_summary(&before[0].0, true, "ok"), "Executed Python cell (code not in snapshot)");

        // Mid-stream history arrives (slot is Running) -> merge must fill code without clobbering stdout/status.
        let hist = history_for(tc_id, py_code, out_text);
        apply_history_payload_to_slot(app, 0, &hist);
        let mid = cell_summaries(app);
        assert_eq!(mid.len(), 1, "expected single cell after mid-stream history merge: {mid:?}");
        assert_eq!(mid[0].0, py_code, "history merge must backfill code");
        assert!(mid[0].2.contains("pub fn svg()"), "history merge must preserve live stdout: {mid:?}");
        assert!(!mid[0].3.contains("code not in snapshot"), "summary must be code summary: {mid:?}");

        // Pure history conversion also produces non-empty code.
        let hb = convert_history_blocks(&hist);
        assert!(hb.iter().any(|b| matches!(b, Block::CodeCell { code, .. } if code == py_code)), "history conversion must contain code");

        // After going Idle, full history replacement keeps non-empty code and no placeholder.
        app.sessions[0].status = AgentStatus::Idle;
        apply_history_payload_to_slot(app, 0, &hist);
        let done = cell_summaries(app);
        assert_eq!(done.len(), 1, "expected one paired history CodeCell: {done:?}");
        assert_eq!(done[0].0, py_code);
        assert!(!done[0].3.contains("code not in snapshot"));
    });
}

#[gpui_kit::test]
fn json_string_args_and_session_key_alias_do_not_lose_code(cx: &mut TestAppContext) {
    let sid = "act-snap-4";
    let tc_id = "tc-snap-string-args";
    let py_code = "print('ok-from-json-string')";
    let args_str = json!({ "code": py_code }).to_string();
    let ent = make_app(cx, sid);
    // Alias persistent session id to active session id so conv_key canonicalization resolves.
    ent.update(cx, |app, _| {
        app.sessions[0].status = AgentStatus::Running;
        register_session_alias(app, "persist-snap-4", sid);
        let start = json!({
            "activeSessionId": sid, "type": "tool_execution_start",
            "toolCallId": tc_id, "toolName": "ipython", "args": args_str
        });
        apply_session_stream_event(app, &start, Some(sid));
        // Close via end event arriving under persistent session id routing envelope.
        let end = json!({
            "sessionId": "persist-snap-4",
            "type": "session_event",
            "event": {
                "type": "tool_execution_end", "toolCallId": tc_id, "toolName": "ipython", "isError": false,
                "result": { "content": [{ "type": "text", "text": "ok-from-json-string\n" }], "details": { "stdout": "ok-from-json-string\n", "status": "ok" } }
            }
        });
        apply_session_stream_event(app, &end, Some("persist-snap-4"));
        let summaries = cell_summaries(app);
        assert!(summaries.iter().any(|(c, st, _, s)| c == py_code && st == "ok" && !s.contains("code not in snapshot")),
            "expected code preserved across JSON-string args and session id alias, got {summaries:?}");
    });
}


#[gpui_kit::test]
fn closed_placeholder_card_gets_code_from_history_while_still_streaming(cx: &mut TestAppContext) {
    let sid = "act-snap-5";
    let tc_id = "tc-snap-closed-empty";
    let py_code = "t = Path('gpui/src/elements/svg.rs').read_text()\nprint(t[t.find('pub fn svg'):][:600])";
    let out_text = "pub fn svg() -> Svg {\n    Svg {\n        interactivity: Interactivity::new(),\n    }\n}";
    let ent = make_app(cx, sid);

    ent.update(cx, |app, _| {
        app.sessions[0].status = AgentStatus::Running;
        // Start + end BOTH without args.code (e.g. live events missed args) -> cell closes with empty code and placeholder summary.
        let start = json!({
            "activeSessionId": sid, "type": "tool_execution_start",
            "toolCallId": tc_id, "toolName": "ipython", "args": {}
        });
        apply_session_stream_event(app, &start, Some(sid));
        let end = json!({
            "activeSessionId": sid, "type": "tool_execution_end",
            "toolCallId": tc_id, "toolName": "ipython", "isError": false,
            "result": { "content": [{ "type": "text", "text": out_text }], "details": { "stdout": out_text, "status": "ok", "durationMs": 15 } }
        });
        apply_session_stream_event(app, &end, Some(sid));

        let before = cell_summaries(app);
        assert_eq!(before.len(), 1, "expected one CodeCell: {before:?}");
        assert!(before[0].0.is_empty(), "precondition: code empty, got {before:?}");
        assert_eq!(before[0].3, "Executed Python cell (code not in snapshot)", "exact placeholder visible");

        // Turn still running (slot status Running), so history payload normally gets dropped wholesale; our merge fills code.
        app.sessions[0].status = AgentStatus::Running;
        let hist = history_for(tc_id, py_code, out_text);
        apply_history_payload_to_slot(app, 0, &hist);
        let after = cell_summaries(app);
        assert_eq!(after.len(), 1, "no duplicate card created: {after:?}");
        assert_eq!(after[0].0, py_code, "code filled from history: {after:?}");
        assert!(after[0].2.contains("pub fn svg() -> Svg"), "stdout preserved");
        assert!(!after[0].3.contains("code not in snapshot"), "placeholder gone, summary now: {}", after[0].3);
    });
}
