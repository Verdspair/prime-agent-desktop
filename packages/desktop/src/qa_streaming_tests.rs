//! Full E2E tests for streaming replies, real-time activity status, multi-agent stream isolation,
//! history reload safety, session routing, and bridge disconnect handling.
//!
//! Tests drive the REAL `bridge_state::pump_bridge_events` and `PrimeAgentApp` composer handlers
//! through a loopback Windows Named Pipe connected by a real `BridgeClient`.

#![cfg(feature = "test-support")]

use std::io::{Read, Write};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};

use crate::bridge_client::BridgeClient;
use crate::bridge_state::{pump_bridge_events, BridgeConnectionState, BridgeController};
use crate::components::activity_status::{self, activity_for_agent, ActivityPhase};
use crate::mock::{AgentRole, AgentSessionData, AgentStatus, Block};
use crate::state::PrimeAgentApp;
use gpui_kit::{prelude::*, App, AppContext, Focusable, TestAppContext, VisualTestContext};

#[link(name = "kernel32")]
extern "system" {
    fn CreateNamedPipeW(
        lpName: *const u16,
        dwOpenMode: u32,
        dwPipeMode: u32,
        nMaxInstances: u32,
        nOutBufferSize: u32,
        nInBufferSize: u32,
        nDefaultTimeOut: u32,
        lpSecurityAttributes: *mut core::ffi::c_void,
    ) -> isize;
    fn ConnectNamedPipe(hNamedPipe: isize, lpOverlapped: *mut core::ffi::c_void) -> i32;
    fn DisconnectNamedPipe(hNamedPipe: isize) -> i32;
    fn PeekNamedPipe(
        hNamedPipe: isize,
        lpBuffer: *mut core::ffi::c_void,
        nBufferSize: u32,
        lpBytesRead: *mut u32,
        lpTotalBytesAvail: *mut u32,
        lpBytesLeftThisMessage: *mut u32,
    ) -> i32;
}

const PIPE_ACCESS_DUPLEX_QA: u32 = 0x0003;

/// A minimal in-process NDJSON pipe server speaking the gui-host wire protocol to a real `BridgeClient`.
struct FakePipeServer {
    raw_handle: isize,
    file: std::fs::File,
    read_buf: Vec<u8>,
    pub requests: Vec<Value>,
}

impl FakePipeServer {
    fn connect_pair(pipe_name: &str) -> (Arc<BridgeClient>, Self) {
        let wide: Vec<u16> = pipe_name.encode_utf16().chain(std::iter::once(0)).collect();
        let handle = unsafe {
            CreateNamedPipeW(
                wide.as_ptr(),
                PIPE_ACCESS_DUPLEX_QA,
                0, // byte-stream, blocking pipe
                1,
                65536,
                65536,
                0,
                std::ptr::null_mut(),
            )
        };
        assert!(handle != -1 && handle != 0, "CreateNamedPipeW failed: {:?}", std::io::Error::last_os_error());

        let pipe_name_owned = pipe_name.to_string();
        let client_thread = std::thread::spawn(move || BridgeClient::connect(&pipe_name_owned));

        let ok = unsafe { ConnectNamedPipe(handle, std::ptr::null_mut()) };
        assert!(ok != 0 || std::io::Error::last_os_error().raw_os_error() == Some(535), "ConnectNamedPipe failed: {:?}", std::io::Error::last_os_error());

        let client = client_thread.join().expect("client thread panicked").expect("BridgeClient connect failed");
        let file = unsafe {
            use std::os::windows::io::FromRawHandle;
            std::fs::File::from_raw_handle(handle as *mut std::ffi::c_void)
        };
        (client, Self { raw_handle: handle, file, read_buf: Vec::new(), requests: Vec::new() })
    }

    /// Send a JSON-RPC notification (server -> client).
    fn notify(&mut self, event: &str, session_id: Option<&str>, data: Value) {
        let mut v = json!({ "event": event, "data": data });
        if let Some(sid) = session_id {
            v["sessionId"] = json!(sid);
        }
        self.send_json(&v);
    }

    /// Send a JSON-RPC response (server -> client).
    fn respond(&mut self, id: &str, result: Value) {
        self.send_json(&json!({ "id": id, "ok": true, "result": result }));
    }

    fn send_json(&mut self, v: &Value) {
        let mut bytes = serde_json::to_vec(v).expect("serialize json");
        bytes.push(b'\n');
        self.file.write_all(&bytes).expect("write to pipe server");
        self.file.flush().expect("flush pipe server");
    }

    /// Non-blocking drain of NDJSON requests sent by the client; records them in `self.requests`.
    fn drain_client_requests(&mut self) -> Vec<Value> {
        loop {
            let mut avail: u32 = 0;
            let ok = unsafe {
                PeekNamedPipe(self.raw_handle, std::ptr::null_mut(), 0, std::ptr::null_mut(), &mut avail, std::ptr::null_mut())
            };
            if ok == 0 || avail == 0 { break; }
            let mut tmp = vec![0u8; avail as usize];
            let n = self.file.read(&mut tmp).unwrap_or(0);
            if n == 0 { break; }
            self.read_buf.extend_from_slice(&tmp[..n]);
            while let Some(pos) = self.read_buf.iter().position(|b| *b == b'\n') {
                let line: Vec<u8> = self.read_buf.drain(..=pos).collect();
                if let Ok(v) = serde_json::from_slice::<Value>(&line) {
                    self.requests.push(v);
                }
            }
        }
        self.requests.clone()
    }

    /// Find the RPC id of a request matching method and params predicate, then respond.
    fn respond_to_matching<F: Fn(&Value) -> bool>(&mut self, pred: F, result: Value) -> Option<String> {
        let reqs = self.drain_client_requests();
        for r in reqs.iter().rev() {
            if pred(r) {
                if let Some(id) = r.get("id").and_then(Value::as_str) {
                    self.respond(id, result);
                    return Some(id.to_string());
                }
            }
        }
        None
    }

    fn disconnect_pipe(&mut self) {
        if self.raw_handle != 0 {
            unsafe { DisconnectNamedPipe(self.raw_handle); }
        }
    }
}

static PIPE_COUNTER: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

struct LiveHarness {
    window: gpui_kit::AnyWindowHandle,
    server: FakePipeServer,
    ctrl: Arc<BridgeController>,
}

impl LiveHarness {
    /// Create a `PrimeAgentApp` window wired to a real `BridgeClient` over a fresh loopback pipe.
    fn new<'a>(cx: &'a mut TestAppContext, session_defs: &[(&str, &str, AgentRole)]) -> (gpui_kit::Entity<PrimeAgentApp>, &'a mut VisualTestContext, Self) {
        Self::new_inner(cx, session_defs, true)
    }

    fn new_inner<'a>(cx: &'a mut TestAppContext, session_defs: &[(&str, &str, AgentRole)], run_sync: bool) -> (gpui_kit::Entity<PrimeAgentApp>, &'a mut VisualTestContext, Self) {
        cx.update(|cx: &mut App| {
            crate::load_fonts_for_test(cx);
            crate::register_test_assets(cx);
            gpui_kit::init(cx);
            crate::bind_global_keys(cx);
        });

        let pipe_name = format!(
            r"\\.\pipe\pa-gui-qa-stream-{}-{}",
            std::process::id(),
            PIPE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        );
        let (client, server) = FakePipeServer::connect_pair(&pipe_name);

        let ctrl = Arc::new(BridgeController::new());
        if let Ok(mut slot) = ctrl.client.lock() { *slot = Some(client); }
        ctrl.set_state(BridgeConnectionState::Connected);

        let (entity, vcx) = cx.add_window_view(|window, cx| PrimeAgentApp::new(window, cx));
        crate::MAIN_APP.with(|m| *m.borrow_mut() = Some(entity.downgrade()));

        entity.update(&mut *vcx, |app, _| {
            let mut sessions = Vec::new();
            app.session_id_to_index.clear();
            for (idx, (sid, name, role)) in session_defs.iter().enumerate() {
                let mut s = AgentSessionData::new_pending(name, "C:/qa-work");
                s.role = role.clone();
                s.status = AgentStatus::Idle;
                s.model = "test/model".into();
                if *role == AgentRole::Child { s.parent_idx = Some(0); }
                sessions.push(s);
                app.session_id_to_index.insert(sid.to_string(), idx);
                ctrl.register_session_index(idx, sid);
            }
            app.sessions = sessions;
            app.focus_agent_idx = 0;
            app.active_session_id = session_defs.first().map(|s| s.0.to_string());
            app.bridge = Some(ctrl.clone());
            app.bridge_connected = true;
            app.bridge_state_label = BridgeConnectionState::Connected.label();
            app.bridge_real_sessions_seeded = true;
        });

        let window = vcx.update(|_w, app| app.windows()).last().copied().expect("window handle");
        let mut h = Self { window, server, ctrl };
        if run_sync {
            h.redraw_and_pump(&mut *vcx, &entity);
        }
        (entity, vcx, h)
    }

    fn redraw_and_pump(&mut self, cx: &mut TestAppContext, entity: &gpui_kit::Entity<PrimeAgentApp>) {
        self.server.drain_client_requests();
        let w = self.window;
        let _ = cx.update_window(w, |_, window, cx| {
            entity.update(cx, |app, cx| pump_bridge_events(app, cx));
            crate::test_redraw(window, cx);
        });
        cx.run_until_parked();
        self.server.drain_client_requests();
        let _ = cx.update_window(w, |_, window, cx| {
            entity.update(cx, |app, cx| pump_bridge_events(app, cx));
            crate::test_redraw(window, cx);
        });
        cx.run_until_parked();
    }

    fn pump_only(&mut self, cx: &mut TestAppContext, entity: &gpui_kit::Entity<PrimeAgentApp>) {
        self.server.drain_client_requests();
        entity.update(cx, |app, cx| {
            pump_bridge_events(app, cx);
        });
        cx.run_until_parked();
    }

    /// Send a raw `session.event` notification and pump through real bridge_state::pump_bridge_events.
        /// Robustly deliver a list of server notifications and pump until all of them have been consumed by BridgeClient.
    fn deliver_all(&mut self, cx: &mut TestAppContext, entity: &gpui_kit::Entity<PrimeAgentApp>, items: Vec<(&str, Option<String>, Value)>) {
        for (ev, sid, data) in items {
            self.server.notify(ev, sid.as_deref(), data);
        }
        // Poll until client's internal event channel is empty (poll_events inside pump drains all).
        // We loop with small sleeps so client IO thread can read the pipe into mpsc channel.
        for _ in 0..100 {
            self.pump_only(cx, entity);
            std::thread::sleep(Duration::from_millis(3));
        }
        for _ in 0..5 {
            self.pump_only(cx, entity);
        }
        self.server.drain_client_requests();
    }

    fn deliver_session_events(&mut self, cx: &mut TestAppContext, entity: &gpui_kit::Entity<PrimeAgentApp>, events: Vec<Value>) {
        let items: Vec<(&str, Option<String>, Value)> = events.into_iter().map(|inner| {
            let sid = inner.get("activeSessionId").or_else(|| inner.get("sessionId")).and_then(Value::as_str).map(|s| s.to_string());
            ("session.event", sid, inner)
        }).collect();
        self.deliver_all(cx, entity, items);
    }

    fn respond_tracked(&mut self, cx: &mut TestAppContext, entity: &gpui_kit::Entity<PrimeAgentApp>, tag: &str, result: Value) {
        // Find request id in pending_ops matching tag, or send a synthetic response with tag via pending_ops insertion.
        let req_id = self.ctrl.pending_ops.lock().ok()
            .and_then(|map| map.iter().find(|(_, v)| v.as_str() == tag).map(|(k, _)| k.clone()));
        let id = match req_id {
            Some(id) => id,
            None => {
                // Insert a tracked op tag ourselves to exercise pump's exact tag-routing logic.
                let id = format!("qa-resp-{}", PIPE_COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
                self.ctrl.pending_ops.lock().unwrap().insert(id.clone(), tag.to_string());
                id
            }
        };
        self.server.respond(&id, result);
        for _ in 0..100 {
            self.pump_only(cx, entity);
            std::thread::sleep(Duration::from_millis(3));
        }
    }
}

fn text_blocks(blocks: &[Block]) -> Vec<String> {
    blocks.iter().filter_map(|b| match b { Block::AssistantText { text } => Some(text.clone()), _ => None }).collect()
}

fn thinking_blocks(blocks: &[Block]) -> Vec<String> {
    blocks.iter().filter_map(|b| match b { Block::Thinking { text } => Some(text.clone()), _ => None }).collect()
}

fn joined_text(blocks: &[Block]) -> String {
    blocks.iter().filter_map(|b| match b { Block::AssistantText { text } => Some(text.as_str()), _ => None }).collect::<Vec<_>>().join("|")
}

fn msg_start(sid: &str) -> Value {
    json!({ "activeSessionId": sid, "type": "message_start", "message": { "role": "assistant", "content": [] } })
}

fn delta_ev(sid: &str, kind: &str, ci: usize, text: &str) -> Value {
    json!({
        "activeSessionId": sid,
        "type": "message_update",
        "message": { "role": "assistant", "content": [] },
        "assistantMessageEvent": { "type": kind, "contentIndex": ci, "delta": text }
    })
}

fn msg_end(sid: &str, full_text: &str) -> Value {
    json!({
        "activeSessionId": sid,
        "type": "message_end",
        "message": { "role": "assistant", "content": [{ "type": "text", "text": full_text }] }
    })
}

fn activity_label_texts_on_screen(vcx: &mut VisualTestContext) -> Vec<String> {
    vcx.update(|w, cx| {
        crate::test_redraw(w, cx);
    });
    vcx.run_until_parked();
    vcx.update(|w, _cx| {
        gpui_kit::base::test_support::texts(w)
            .into_iter()
            .map(|t| t.text().to_string())
            .collect()
    })
}

fn activity_strip_rendered(vcx: &mut VisualTestContext) -> bool {
    vcx.update(|w, cx| {
        crate::test_redraw(w, cx);
    });
    vcx.run_until_parked();
    vcx.debug_bounds("activity-strip-0").is_some()
}

fn code_cells(blocks: &[Block]) -> Vec<(String, String, String, String)> {
    blocks.iter().filter_map(|b| match b {
        Block::CodeCell { code, status, stdout, result, .. } => Some((code.clone(), status.clone(), stdout.clone(), result.clone())),
        _ => None,
    }).collect()
}

fn history_user_msg(text: &str) -> Value {
    json!({ "role": "user", "content": text, "timestamp": 1735000000000u64 })
}

// ---------------------------------------------------------------------------
// 1. Full prompt -> reply -> tool -> turn_end -> agent_end status chain
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn qa_send_to_reply_full_status_chain_and_ui_refresh(cx: &mut TestAppContext) {
    activity_status::clear_all_activities();
    let (entity, vcx, mut h) = LiveHarness::new(cx, &[("act-root", "root", AgentRole::Root)]);
    let sid = "act-root";

    // Seed a stale draft in the composer and focus it via real window focus handle.
    vcx.update(|w, cx| {
        let input = entity.read(cx).composer.input.clone();
        input.update(cx, |s, cx| s.set_value("Summarize the codebase", w, cx));
        w.focus(&input.focus_handle(cx), cx);
        crate::test_redraw(w, cx);
    });
    vcx.run_until_parked();
    assert!(!activity_strip_rendered(vcx), "idle session must not show activity strip before send");

    // Send via real production composer submission entry point -> submit_composer_text -> prompt.send.
    vcx.update(|w, cx| {
        entity.update(cx, |app, cx| app.submit_composer_text_for("Summarize the codebase", 0, w, cx));
    });
    vcx.run_until_parked();
    h.pump_only(vcx, &entity);
    h.server.drain_client_requests();

    let sent_prompt = h.server.requests.iter().find(|r| r.get("method").and_then(Value::as_str) == Some("prompt.send"));
    let sent_prompt = sent_prompt.expect("composer Enter must send prompt.send RPC to daemon");
    assert_eq!(sent_prompt["params"]["text"], "Summarize the codebase");
    assert_eq!(sent_prompt["params"]["sessionId"], sid);

    entity.read_with(vcx, |app, _| {
        assert_eq!(app.sessions[0].status, AgentStatus::Running, "status must become Running immediately on send");
        assert_eq!(activity_for_agent(0).map(|a| a.phase), Some(ActivityPhase::Waking), "activity_status must be Waking immediately on send");
    });
    let input_ent = entity.read_with(vcx, |app, _| app.composer.input.clone());
    let draft = input_ent.read_with(vcx, |s, _| s.value().to_string());
    assert_eq!(draft, "", "composer input must not retain the submitted draft after send");
    // Stop button replaces send button when session Running: layout derives `is_running = status == Running`.
    assert!(activity_strip_rendered(vcx), "activity strip must appear in the rendered UI on send");
    assert!(activity_label_texts_on_screen(vcx).iter().any(|t| t.contains("Waking")), "activity strip label should show Waking on screen");

    // agent_start / turn_start -> Thinking phase, still Running.
    h.deliver_session_events(vcx, &entity, vec![
        json!({ "activeSessionId": sid, "type": "agent_start" }),
        json!({ "activeSessionId": sid, "type": "turn_start" }),
    ]);
    entity.read_with(vcx, |app, _| {
        assert_eq!(app.sessions[0].status, AgentStatus::Running);
        assert_eq!(activity_for_agent(0).map(|a| a.phase), Some(ActivityPhase::Thinking));
    });

    // thinking_delta -> Thinking block grows in real time, phase stays Thinking, status stays Running.
    h.deliver_session_events(vcx, &entity, vec![
        msg_start(sid),
        delta_ev(sid, "thinking_delta", 0, "Let me"),
        delta_ev(sid, "thinking_delta", 0, " think..."),
    ]);
    entity.read_with(vcx, |app, _| {
        assert_eq!(app.sessions[0].status, AgentStatus::Running, "thinking_delta must not flip session to Idle");
        assert_eq!(thinking_blocks(&app.sessions[0].blocks), vec!["Let me think...".to_string()]);
        assert_eq!(activity_for_agent(0).map(|a| a.phase), Some(ActivityPhase::Thinking));
    });

    // text_delta -> Writing response phase and live assistant text.
    h.deliver_session_events(vcx, &entity, vec![
        delta_ev(sid, "text_delta", 1, "First part"),
        delta_ev(sid, "text_delta", 1, " of answer"),
    ]);
    entity.read_with(vcx, |app, _| {
        assert_eq!(app.sessions[0].status, AgentStatus::Running);
        assert_eq!(text_blocks(&app.sessions[0].blocks), vec!["First part of answer".to_string()]);
        assert_eq!(activity_for_agent(0).map(|a| a.phase), Some(ActivityPhase::Writing));
    });
    assert!(activity_label_texts_on_screen(vcx).iter().any(|t| t.contains("Writing response")), "UI strip must show Writing response...");

    // turn_end between tool calls: status MUST NOT become Idle.
    h.deliver_session_events(vcx, &entity, vec![
        json!({ "activeSessionId": sid, "type": "turn_end", "message": { "role": "assistant", "usage": { "input": 10, "output": 5 } } }),
    ]);
    entity.read_with(vcx, |app, _| {
        assert_eq!(app.sessions[0].status, AgentStatus::Running, "turn_end between tool calls must never set Idle");
        assert!(activity_for_agent(0).is_some(), "activity strip must survive turn_end before tool execution");
    });

    // tool_execution_start -> Running <tool>... and running CodeCell.
    h.deliver_session_events(vcx, &entity, vec![
        json!({ "activeSessionId": sid, "type": "tool_execution_start", "toolCallId": "tc-1", "toolName": "python", "args": { "code": "print(42)" } }),
    ]);
    entity.read_with(vcx, |app, _| {
        assert_eq!(app.sessions[0].status, AgentStatus::Running);
        match &activity_for_agent(0).expect("activity active during tool").phase {
            ActivityPhase::ExecutingTool { name, .. } => {
                assert_eq!(name, "python");
                assert!(activity_for_agent(0).unwrap().phase.label().contains("Running python..."), "phase label must show Running python..., got {}", activity_for_agent(0).unwrap().phase.label());
            }
            other => panic!("expected ExecutingTool phase during tool execution, got {:?}", other),
        }
        let cells = code_cells(&app.sessions[0].blocks);
        assert_eq!(cells.len(), 1, "expected exactly one CodeCell after tool_execution_start");
        assert_eq!(cells[0].0, "print(42)");
        assert_eq!(cells[0].1, "running");
    });
    assert!(activity_label_texts_on_screen(vcx).iter().any(|t| t.contains("Running python...")), "UI strip must show Running python... on screen");

    // Stale session.stats response (`isStreaming: false`) while streaming must NOT flip Running to Idle.
    h.respond_tracked(vcx, &entity, "stats:act-root", json!({ "activeSessionId": sid, "isStreaming": false, "contextPercent": 5.0 }));
    entity.read_with(vcx, |app, _| {
        assert_eq!(app.sessions[0].status, AgentStatus::Running, "lagged session.stats isStreaming:false must not clear active streaming status");
        assert!(activity_for_agent(0).is_some(), "activity must survive stale isStreaming:false stats");
    });

    // tool_execution_end -> paired with same CodeCell (no duplicate CodeCell).
    h.deliver_session_events(vcx, &entity, vec![
        json!({
            "activeSessionId": sid,
            "type": "tool_execution_end",
            "toolCallId": "tc-1",
            "toolName": "python",
            "isError": false,
            "result": { "content": [{ "type": "text", "text": "42" }], "details": { "status": "ok", "stdout": "42\n", "result": "42", "durationMs": 15 } }
        }),
    ]);
    entity.read_with(vcx, |app, _| {
        assert_eq!(app.sessions[0].status, AgentStatus::Running, "tool_execution_end is still inside the agent run");
        let cells = code_cells(&app.sessions[0].blocks);
        assert_eq!(cells.len(), 1, "tool end must pair with the running cell, not create a duplicate: {:?}", cells);
        assert_eq!(cells[0].1, "ok");
        assert!(cells[0].2.contains("42") || cells[0].3.contains("42"));
    });

    // Next turn_start / thinking_delta -> new Thinking block, must NOT append to closed earlier block.
    h.deliver_session_events(vcx, &entity, vec![
        json!({ "activeSessionId": sid, "type": "turn_start" }),
        delta_ev(sid, "thinking_delta", 0, "Second round"),
        delta_ev(sid, "thinking_delta", 0, " thought"),
    ]);
    entity.read_with(vcx, |app, _| {
        assert_eq!(app.sessions[0].status, AgentStatus::Running);
        assert_eq!(thinking_blocks(&app.sessions[0].blocks), vec!["Let me think...".to_string(), "Second round thought".to_string()],
            "second turn thinking must form its own block, never glue onto the first turn's closed block");
    });

    // agent_end -> Idle and activity status strip disappears.
    h.deliver_session_events(vcx, &entity, vec![
        json!({ "activeSessionId": sid, "type": "agent_end" }),
    ]);
    entity.read_with(vcx, |app, _| {
        assert_eq!(app.sessions[0].status, AgentStatus::Idle, "agent_end must set status Idle");
        assert!(activity_for_agent(0).is_none(), "agent_end must clear activity_status");
    });
    assert!(!activity_strip_rendered(vcx), "activity strip must disappear from the UI after agent_end");
}

// ---------------------------------------------------------------------------
// 2. History reload while streaming + late/replayed delta safety
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn qa_stale_history_response_does_not_overwrite_live_stream_blocks(cx: &mut TestAppContext) {
    activity_status::clear_all_activities();
    let (entity, vcx, mut h) = LiveHarness::new(cx, &[("act-root", "root", AgentRole::Root)]);
    let sid = "act-root";

    h.deliver_session_events(vcx, &entity, vec![
        json!({ "activeSessionId": sid, "type": "agent_start" }),
        msg_start(sid),
        delta_ev(sid, "text_delta", 0, "The quick brown fox"),
    ]);
    let before_len = entity.read_with(vcx, |app, _| app.sessions[0].blocks.iter().map(|b| match b { Block::AssistantText { text } | Block::Thinking { text } => text.len(), _ => 0 }).sum::<usize>());
    assert!(before_len >= "The quick brown fox".len());

    // An older session.history request (issued before streaming) returns a half-baked snapshot.
    h.respond_tracked(vcx, &entity, "history:act-root", json!({
        "activeSessionId": sid,
        "messages": [
            history_user_msg("earlier question"),
            { "role": "assistant", "content": [{ "type": "text", "text": "The" }], "timestamp": 1735000000100u64 }
        ]
    }));

    entity.read_with(vcx, |app, _| {
        let all_text = joined_text(&app.sessions[0].blocks);
        assert!(all_text.contains("The quick brown fox"), "stale session.history must not roll back streamed blocks! blocks = {:?}", all_text);
        assert!(!all_text.contains("earlier question") || app.sessions[0].status == AgentStatus::Running);
        assert_eq!(app.sessions[0].status, AgentStatus::Running);
    });
    assert!(activity_for_agent(0).is_some(), "stale history response must not clear active streaming activity");

    // Stream continues after late history arrival; text must never be lost or rolled back.
    h.deliver_session_events(vcx, &entity, vec![delta_ev(sid, "text_delta", 0, " jumps over"), delta_ev(sid, "text_delta", 0, " the dog")]);
    entity.read_with(vcx, |app, _| {
        let joined = text_blocks(&app.sessions[0].blocks).join("");
        assert!(joined.contains("The quick brown fox"), "prefix must survive: {:?}", joined);
        assert!(joined.ends_with("jumps over the dog") || joined.contains("The quick brown fox jumps over the dog"), "continuation must not be dropped: {:?}", joined);
        assert_eq!(app.sessions[0].status, AgentStatus::Running);
    });
}

#[gpui_kit::test]
fn qa_replayed_delta_with_same_sequence_is_not_appended_twice(cx: &mut TestAppContext) {
    activity_status::clear_all_activities();
    let (entity, vcx, mut h) = LiveHarness::new(cx, &[("act-root", "root", AgentRole::Root)]);
    let sid = "act-root";

    let mut d1 = delta_ev(sid, "text_delta", 0, "The");
    d1["sequence"] = json!(1001);
    let mut d2 = delta_ev(sid, "text_delta", 0, " user");
    d2["sequence"] = json!(1002);

    h.deliver_session_events(vcx, &entity, vec![msg_start(sid), d1.clone(), d1.clone()]);
    h.deliver_session_events(vcx, &entity, vec![d2.clone()]);
    // Late duplicate arrives again after other deltas.
    h.deliver_session_events(vcx, &entity, vec![d1.clone()]);

    entity.read_with(vcx, |app, _| {
        let joined = text_blocks(&app.sessions[0].blocks).join("");
        assert_eq!(joined, "The user", "duplicate/replayed delta with same sequence must not duplicate text");
    });
}

#[gpui_kit::test]
fn qa_duplicate_tool_execution_start_does_not_duplicate_code_cell(cx: &mut TestAppContext) {
    activity_status::clear_all_activities();
    let (entity, vcx, mut h) = LiveHarness::new(cx, &[("act-root", "root", AgentRole::Root)]);
    let sid = "act-root";
    let start_tool = json!({ "activeSessionId": sid, "type": "tool_execution_start", "toolCallId": "tc-dup", "toolName": "ipython", "args": { "code": "x = 1" } });
    h.deliver_session_events(vcx, &entity, vec![
        json!({ "activeSessionId": sid, "type": "agent_start" }),
        start_tool.clone(),
        start_tool.clone(),
    ]);
    entity.read_with(vcx, |app, _| {
        assert_eq!(code_cells(&app.sessions[0].blocks).len(), 1, "duplicate session.event tool_execution_start must be idempotent");
    });
}

// ---------------------------------------------------------------------------
// 3. Multi-session concurrent streaming isolation + per-session ASSISTANT_DELTA_SEEN
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn qa_multi_session_concurrent_deltas_and_fallback_message_end_isolation(cx: &mut TestAppContext) {
    activity_status::clear_all_activities();
    let (entity, vcx, mut h) = LiveHarness::new(cx, &[
        ("act-A", "agent-A", AgentRole::Root),
        ("act-B", "agent-B", AgentRole::Root),
    ]);

    // A streams text_delta; B does NOT stream deltas and will rely on message_end fallback text.
    h.deliver_session_events(vcx, &entity, vec![
        json!({ "activeSessionId": "act-A", "type": "agent_start" }),
        msg_start("act-A"),
        delta_ev("act-A", "text_delta", 0, "Alpha-"),
    ]);
    h.deliver_session_events(vcx, &entity, vec![
        delta_ev("act-A", "text_delta", 0, "part2"),
        msg_start("act-B"),
    ]);
    h.deliver_session_events(vcx, &entity, vec![
        delta_ev("act-A", "text_delta", 0, "-end"),
        // B's non-delta assistant message ends: its fallback text MUST appear even though A saw deltas.
        msg_end("act-B", "Bravo fallback reply"),
        // A's message_end must NOT append its fallback text a second time because A already streamed deltas.
        msg_end("act-A", "Alpha-part2-end"),
    ]);
    // Also ensure B's activity/status is independent.
    entity.read_with(vcx, |app, _| {
        let a_txt = text_blocks(&app.sessions[0].blocks).join("");
        let b_txt = text_blocks(&app.sessions[1].blocks).join("");
        assert_eq!(a_txt, "Alpha-part2-end", "A blocks must contain only A deltas without duplicated message_end fallback: {:?}", a_txt);
        assert_eq!(b_txt, "Bravo fallback reply", "B message_end fallback must not be suppressed by A's ASSISTANT_DELTA_SEEN flag: {:?}", b_txt);
        assert!(!app.sessions[0].blocks.iter().any(|b| matches!(b, Block::AssistantText { text } if text.contains("Bravo"))));
        assert!(!app.sessions[1].blocks.iter().any(|b| matches!(b, Block::AssistantText { text } if text.contains("Alpha"))));
    });
}

// ---------------------------------------------------------------------------
// 4. Session routing correctness (child vs root history slots)
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn qa_normal_child_history_writes_child_slot_and_never_root_slot(cx: &mut TestAppContext) {
    activity_status::clear_all_activities();
    let (entity, vcx, mut h) = LiveHarness::new(cx, &[
        ("act-root", "root", AgentRole::Root),
        ("act-child", "child", AgentRole::Child),
    ]);
    entity.update(vcx, |app, _| {
        app.sessions[0].blocks = vec![Block::UserText { text: "ROOT_ONLY_TEXT".into(), time: "10:00".into() }];
    });

    // Child slot receives its own history response: tag is `history:act-child`.
    h.respond_tracked(vcx, &entity, "history:act-child", json!({
        "activeSessionId": "act-child",
        "messages": [history_user_msg("CHILD_HISTORY_TEXT")]
    }));

    entity.read_with(vcx, |app, _| {
        let root_all = app.sessions[0].blocks.iter().map(|b| match b { Block::UserText { text, .. } | Block::AssistantText { text } => text.as_str(), _ => "" }).collect::<Vec<_>>().join("|");
        let child_all = app.sessions[1].blocks.iter().map(|b| match b { Block::UserText { text, .. } | Block::AssistantText { text } => text.as_str(), _ => "" }).collect::<Vec<_>>().join("|");
        assert!(child_all.contains("CHILD_HISTORY_TEXT"), "child history must be written to child slot 1, got {:?}", child_all);
        assert!(root_all.contains("ROOT_ONLY_TEXT") && !root_all.contains("CHILD_HISTORY_TEXT"), "child history must never overwrite root slot 0: {:?}", root_all);
    });

    // Also test child live stream delta goes to child slot 1, not root slot 0.
    h.deliver_session_events(vcx, &entity, vec![
        msg_start("act-child"),
        delta_ev("act-child", "text_delta", 0, "CHILD_LIVE_DELTA"),
    ]);
    entity.read_with(vcx, |app, _| {
        assert!(joined_text(&app.sessions[1].blocks).contains("CHILD_LIVE_DELTA"));
        assert!(!joined_text(&app.sessions[0].blocks).contains("CHILD_LIVE_DELTA"));
    });
}

#[gpui_kit::test]
fn qa_child_history_tagged_by_persistent_id_uses_result_active_session_id_slot(cx: &mut TestAppContext) {
    activity_status::clear_all_activities();
    let (entity, vcx, mut h) = LiveHarness::new(cx, &[
        ("act-root", "root", AgentRole::Root),
        ("act-child", "child", AgentRole::Child),
    ]);
    entity.update(vcx, |app, _| {
        app.sessions[0].blocks = vec![Block::UserText { text: "ROOT_ONLY_TEXT".into(), time: "10:00".into() }];
        // Child history requested by persistent sessionId before alias map knows it.
        app.active_session_id = Some("act-root".into());
    });

    // Tag `history:pers-child`, response echoes resolved `activeSessionId: "act-child"`.
    h.respond_tracked(vcx, &entity, "history:pers-child", json!({
        "activeSessionId": "act-child",
        "messages": [history_user_msg("CHILD_BY_PERS_ID")]
    }));

    entity.read_with(vcx, |app, _| {
        let root_all = app.sessions[0].blocks.iter().map(|b| match b { Block::UserText { text, .. } | Block::AssistantText { text } => text.as_str(), _ => "" }).collect::<Vec<_>>().join("|");
        let child_all = app.sessions[1].blocks.iter().map(|b| match b { Block::UserText { text, .. } | Block::AssistantText { text } => text.as_str(), _ => "" }).collect::<Vec<_>>().join("|");
        assert!(child_all.contains("CHILD_BY_PERS_ID"), "child history tagged by persistent id must be routed to child slot via result.activeSessionId; child blocks = {:?}", child_all);
        assert!(root_all.contains("ROOT_ONLY_TEXT") && !root_all.contains("CHILD_BY_PERS_ID"), "child history must not leak into root slot");
    });
}

#[gpui_kit::test]
fn qa_root_fallback_history_response_never_lands_in_child_slot(cx: &mut TestAppContext) {
    activity_status::clear_all_activities();
    let (entity, vcx, mut h) = LiveHarness::new(cx, &[
        ("act-root", "root", AgentRole::Root),
        ("act-child", "child", AgentRole::Child),
    ]);

    // Requested child history (`history:act-child`), but daemon's `resolveTargetActiveSessionId` fell back
    // to primary root and returned `activeSessionId: "act-root"` with ROOT's messages.
    // Exact repro of user symptom: clicking subagent shows subagent title + root body.
    h.respond_tracked(vcx, &entity, "history:act-child", json!({
        "activeSessionId": "act-root",
        "messages": [history_user_msg("ROOT_TRANSCRIPT_LEAKED")]
    }));

    entity.read_with(vcx, |app, _| {
        let child_all = app.sessions[1].blocks.iter().map(|b| match b { Block::UserText { text, .. } | Block::AssistantText { text } => text.as_str(), _ => "" }).collect::<Vec<_>>().join("|");
        assert!(!child_all.contains("ROOT_TRANSCRIPT_LEAKED"), "ROOT transcript leaked into child slot (subagent title shows root body)! child = {:?}", child_all);
        let root_all = app.sessions[0].blocks.iter().map(|b| match b { Block::UserText { text, .. } | Block::AssistantText { text } => text.as_str(), _ => "" }).collect::<Vec<_>>().join("|");
        assert!(root_all.contains("ROOT_TRANSCRIPT_LEAKED"), "if result belongs to root activeSessionId, it belongs in root slot, got root = {:?}", root_all);
    });
}

// ---------------------------------------------------------------------------
// 5. Disconnect handling: no stuck Running / fake streaming activity state
// ---------------------------------------------------------------------------

#[gpui_kit::test]
fn qa_daemon_disconnected_notification_resets_running_and_activity(cx: &mut TestAppContext) {
    activity_status::clear_all_activities();
    let (entity, vcx, mut h) = LiveHarness::new(cx, &[("act-root", "root", AgentRole::Root)]);

    h.deliver_session_events(vcx, &entity, vec![
        json!({ "activeSessionId": "act-root", "type": "agent_start" }),
        msg_start("act-root"),
        delta_ev("act-root", "text_delta", 0, "partial answer"),
        json!({ "activeSessionId": "act-root", "type": "tool_execution_start", "toolCallId": "tc-x", "toolName": "python", "args": { "code": "while True: pass" } }),
    ]);
    entity.read_with(vcx, |app, _| {
        assert_eq!(app.sessions[0].status, AgentStatus::Running);
        assert!(activity_for_agent(0).is_some());
    });
    assert!(activity_strip_rendered(vcx));

    // Real `daemon.disconnected` notification from bridge.
    h.server.notify("daemon.disconnected", None, json!({ "reason": "daemon socket closed" }));
    for _ in 0..20 {
        h.pump_only(vcx, &entity);
        std::thread::sleep(Duration::from_millis(4));
    }
    entity.read_with(vcx, |app, _| {
        assert!(!app.bridge_connected, "bridge_connected must become false on daemon.disconnected");
        assert!(!app.is_bridge_connected(), "controller state must be disconnected (not connected)");
        assert_eq!(app.sessions[0].status, AgentStatus::Idle, "Running session must become Idle on daemon.disconnected");
        assert!(activity_for_agent(0).is_none(), "activity_status must be cleared on daemon.disconnected so no fake streaming strip remains");
    });
    assert!(!activity_strip_rendered(vcx), "activity strip must disappear from UI on disconnect");
}

#[gpui_kit::test]
fn qa_real_pipe_disconnect_bridge_event_resets_running_session(cx: &mut TestAppContext) {
    activity_status::clear_all_activities();
    let (entity, vcx, mut h) = LiveHarness::new(cx, &[("act-root", "root", AgentRole::Root)]);

    h.deliver_session_events(vcx, &entity, vec![
        json!({ "activeSessionId": "act-root", "type": "agent_start" }),
        msg_start("act-root"),
        delta_ev("act-root", "text_delta", 0, "streaming..."),
    ]);
    assert_eq!(entity.read_with(vcx, |app, _| app.sessions[0].status.clone()), AgentStatus::Running);

    // Break the underlying pipe from the server side -> client IO thread emits BridgeEvent::Disconnected.
    h.server.disconnect_pipe();
    for _ in 0..40 {
        h.pump_only(vcx, &entity);
        std::thread::sleep(Duration::from_millis(5));
    }
    // Run sync_app_connection too, as production timer does.
    entity.update(vcx, |app, cx| crate::bridge_state::sync_app_connection(app, cx));

    entity.read_with(vcx, |app, _| {
        assert!(!app.bridge_connected, "bridge_connected must be false after real pipe EOF/disconnect");
        assert_eq!(app.sessions[0].status, AgentStatus::Idle, "Running session must not stay Running after pipe disconnect");
        assert!(activity_for_agent(0).is_none(), "stale streaming activity must be cleared on pipe disconnect");
    });
}
