
#[test]
#[ignore]
fn live_bridge_connect_test() {
    let c = crate::bridge_client::BridgeClient::connect(r"\\.\pipe\prime-agent-gui-desktop").unwrap();
    let r = c.call_blocking("daemon.connect", serde_json::json!({"cwd": "C:\\Users\\nkanf"}), std::time::Duration::from_secs(30));
    eprintln!("RESULT: {:?}", r.map(|v| v.get("state").and_then(|s| s.get("activeSessionId")).cloned()));
    assert!(r.is_ok());
}
