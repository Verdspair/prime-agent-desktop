#[test]
#[ignore]
fn live_bridge_connect_test() {
    let endpoint = crate::platform::default_bridge_endpoint();
    let cwd = crate::platform::initial_workspace_cwd();
    let c = crate::bridge_client::BridgeClient::connect(&endpoint).unwrap();
    let r = c.call_blocking("daemon.connect", serde_json::json!({"cwd": cwd}), std::time::Duration::from_secs(30));
    eprintln!("RESULT: {:?}", r.map(|v| v.get("state").and_then(|s| s.get("activeSessionId")).cloned()));
    assert!(r.is_ok());
}
