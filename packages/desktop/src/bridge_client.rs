//! Windows Named Pipe NDJSON JSON-RPC client for connecting to Prime Agent's TS `gui-host`.
//!
//! Uses a single-threaded owner loop with PeekNamedPipe + channel-based write queue so that
//! blocking ReadFile and WriteFile never contend on the Windows synchronous file-object lock.

use std::collections::HashMap;
use std::io::{Read, Write};
use std::os::windows::io::AsRawHandle;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};

use serde_json::{json, Value};

pub const DEFAULT_PIPE_NAME: &str = r"\\.\pipe\prime-agent-gui";

#[derive(Debug, Clone)]
pub enum BridgeEvent {
    Response { id: String, ok: bool, result: Value, error: Option<String> },
    Notification { event: String, session_id: Option<String>, data: Value },
    Connected,
    Disconnected(String),
}

pub struct BridgeClient {
    write_tx: mpsc::Sender<Vec<u8>>,
    rx: Mutex<mpsc::Receiver<BridgeEvent>>,
    pending: Arc<Mutex<HashMap<String, mpsc::Sender<(bool, Value, Option<String>)>>>>,
    seq: AtomicU64,
}


impl BridgeClient {
    pub fn connect(pipe_name: &str) -> Result<Arc<Self>, String> {
        use std::os::windows::io::{FromRawHandle, RawHandle};
        use std::ptr;
        use windows_sys::Win32::Storage::FileSystem::{CreateFileW, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL};
        use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::System::Pipes::{WaitNamedPipeW, PeekNamedPipe};

        let mut wide: Vec<u16> = pipe_name.encode_utf16().collect();
        wide.push(0);
        unsafe { let _ = WaitNamedPipeW(wide.as_ptr(), 2000); }

        let handle = unsafe {
            CreateFileW(wide.as_ptr(), 0xC0000000, 0, ptr::null(), OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, 0)
        };
        if handle == INVALID_HANDLE_VALUE {
            let err = std::io::Error::last_os_error();
            return Err(format!("Failed to open named pipe {}: {}", pipe_name, err));
        }

        let raw: RawHandle = handle as *mut std::ffi::c_void;
        let pipe_file = unsafe { std::fs::File::from_raw_handle(raw) };

        let (evt_tx, evt_rx) = mpsc::channel::<BridgeEvent>();
        let (write_tx, write_rx) = mpsc::channel::<Vec<u8>>();
        let pending: Arc<Mutex<HashMap<String, mpsc::Sender<(bool, Value, Option<String>)>>>> = Arc::new(Mutex::new(HashMap::new()));
        let pending_reader = pending.clone();

        std::thread::Builder::new()
            .name("pa-bridge-io".into())
            .spawn(move || {
                // Single-owner IO loop: no cross-thread blocking ReadFile vs WriteFile lock contention
                let mut read_f = pipe_file;
                let mut pending_write: Vec<u8> = Vec::new();
                let mut line_buf: Vec<u8> = Vec::new();
                loop {
                    // 1. Drain queued outbound messages and write them while we're NOT inside ReadFile
                    loop {
                        if pending_write.is_empty() {
                            match write_rx.try_recv() {
                                Ok(buf) if !buf.is_empty() => pending_write = buf,
                                Ok(_) => continue,
                                Err(mpsc::TryRecvError::Empty) => break,
                                Err(mpsc::TryRecvError::Disconnected) => return,
                            }
                        }
                        if !pending_write.is_empty() {
                            match write_all_nonblocking(&mut read_f, &pending_write) {
                                Ok(n) if n > 0 => { pending_write.drain(..n); }
                                Ok(_) => { std::thread::sleep(std::time::Duration::from_millis(3)); break; }
                                Err(e) => {
                                    let _ = evt_tx.send(BridgeEvent::Disconnected(format!("write error: {}", e)));
                                    return;
                                }
                            }
                        }
                    }

                    // 2. Peek how many bytes are available without blocking
                    let mut avail: u32 = 0;
                    let ok = unsafe {
                        PeekNamedPipe(
                            read_f.as_raw_handle() as *mut std::ffi::c_void as isize as windows_sys::Win32::Foundation::HANDLE,
                            std::ptr::null_mut(), 0, std::ptr::null_mut(), &mut avail, std::ptr::null_mut(),
                        )
                    };
                    if ok == 0 {
                        let _ = evt_tx.send(BridgeEvent::Disconnected("named pipe closed or broken".into()));
                        return;
                    }
                    // Use AsRawHandle properly below via wrapper:
                    if avail > 0 {
                        let mut tmp = vec![0u8; (avail as usize).min(65536)];
                        match std::io::Read::read(&mut read_f, &mut tmp) {
                            Ok(0) => { let _ = evt_tx.send(BridgeEvent::Disconnected("pipe eof".into())); return; }
                            Ok(n) => {
                                line_buf.extend_from_slice(&tmp[..n]);
                                while let Some(pos) = line_buf.iter().position(|b| *b == b'\n') {
                                    let raw_line: Vec<u8> = line_buf.drain(..=pos).collect();
                                    let trimmed = match std::str::from_utf8(&raw_line) { Ok(s) => s.trim(), Err(_) => continue };
                                    if trimmed.is_empty() { continue; }
                                    let Ok(v) = serde_json::from_str::<Value>(trimmed) else { continue; };
                                    if v.get("id").is_some() && (v.get("ok").is_some() || v.get("result").is_some()) {
                                        let id = v.get("id").and_then(|x| x.as_str()).unwrap_or("").to_string();
                                        let ok_flag = v.get("ok").and_then(|x| x.as_bool()).unwrap_or(false);
                                        let result = v.get("result").cloned().unwrap_or(Value::Null);
                                        let error = v.get("error").map(|e| {
                                            if let Some(m) = e.get("message").and_then(|m| m.as_str()) { m.to_string() } else { e.to_string() }
                                        });
                                        let mut handled = false;
                                        if let Ok(mut map) = pending_reader.lock() {
                                            if let Some(sender) = map.remove(&id) {
                                                let _ = sender.send((ok_flag, result.clone(), error.clone()));
                                                handled = true;
                                            }
                                        }
                                        if !handled {
                                            let _ = evt_tx.send(BridgeEvent::Response { id, ok: ok_flag, result, error });
                                        }
                                    } else if let Some(ev_name) = v.get("event").and_then(|x| x.as_str()) {
                                        let session_id = v.get("sessionId").and_then(|x| x.as_str()).map(|s| s.to_string());
                                        let data = v.get("data").cloned().unwrap_or(Value::Null);
                                        let _ = evt_tx.send(BridgeEvent::Notification { event: ev_name.to_string(), session_id, data });
                                    }
                                }
                            }
                            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {}
                            Err(e) => { let _ = evt_tx.send(BridgeEvent::Disconnected(e.to_string())); return; }
                        }
                    } else {
                        // Nothing to read right now: check if we have pending writes to flush immediately
                        if pending_write.is_empty() {
                            match write_rx.recv_timeout(std::time::Duration::from_millis(5)) {
                                Ok(buf) if !buf.is_empty() => pending_write = buf,
                                Ok(_) => continue,
                                Err(mpsc::RecvTimeoutError::Timeout) => {}
                                Err(mpsc::RecvTimeoutError::Disconnected) => return,
                            }
                        }
                    }
                }
            })
            .map_err(|e| format!("spawn io thread: {}", e))?;

        Ok(Arc::new(Self {
            write_tx,
            rx: Mutex::new(evt_rx),
            pending,
            seq: AtomicU64::new(1),
        }))
    }

    pub fn send_request(&self, method: &str, params: Value) -> Result<String, String> {
        let id = format!("req-{}", self.seq.fetch_add(1, Ordering::Relaxed));
        self.send_with_id(method, params, &id)?;
        Ok(id)
    }

    /// Send a JSON-RPC request whose response is delivered directly to the returned receiver channel.
    /// Responses matched by `pending` are removed from the map and never forwarded to `poll_events()`.
    pub fn send_request_with_channel(
        &self,
        method: &str,
        params: Value,
    ) -> Result<(String, mpsc::Receiver<(bool, Value, Option<String>)>), String> {
        let id = format!("req-{}", self.seq.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = mpsc::channel();
        if let Ok(mut map) = self.pending.lock() {
            map.insert(id.clone(), tx);
        } else {
            return Err("pending request map poisoned".into());
        }
        if let Err(e) = self.send_with_id(method, params, &id) {
            if let Ok(mut map) = self.pending.lock() { map.remove(&id); }
            return Err(e);
        }
        Ok((id, rx))
    }

    fn send_with_id(&self, method: &str, params: Value, id: &str) -> Result<(), String> {
        let msg = json!({ "id": id, "method": method, "params": params });
        let mut line = serde_json::to_vec(&msg).map_err(|e| e.to_string())?;
        line.push(b'\n');
        self.write_tx.send(line).map_err(|e| format!("pipe write channel closed: {}", e))
    }

    pub fn call_blocking(&self, method: &str, params: Value, timeout: std::time::Duration) -> Result<Value, String> {
        let id = format!("blk-{}", self.seq.fetch_add(1, Ordering::Relaxed));
        let (tx, rx) = mpsc::channel();
        if let Ok(mut map) = self.pending.lock() { map.insert(id.clone(), tx); }
        if let Err(e) = self.send_with_id(method, params, &id) {
            if let Ok(mut map) = self.pending.lock() { map.remove(&id); }
            return Err(e);
        }
        match rx.recv_timeout(timeout) {
            Ok((true, val, _)) => Ok(val),
            Ok((false, _, err)) => Err(err.unwrap_or_else(|| "RPC returned ok=false".into())),
            Err(e) => {
                if let Ok(mut map) = self.pending.lock() { map.remove(&id); }
                Err(format!("RPC timeout for {}: {}", method, e))
            }
        }
    }

    pub fn poll_events(&self) -> Vec<BridgeEvent> {
        let mut out = Vec::new();
        if let Ok(rx) = self.rx.lock() { while let Ok(ev) = rx.try_recv() { out.push(ev); } }
        out
    }

    pub fn is_connected(&self) -> bool { self.write_tx.send(Vec::new()).is_ok() }
}


fn write_all_nonblocking(file: &mut std::fs::File, buf: &[u8]) -> std::io::Result<usize> {
    file.write(buf)
}

/// Decode a base64 image attachment into a cached temporary PNG/JPG file and return its path.
pub fn materialize_base64_image(mime_type: &str, data_base64: &str) -> Option<std::path::PathBuf> {
    let bytes = decode_base64(data_base64)?;
    let ext = match mime_type {
        "image/png" => "png",
        "image/jpeg" | "image/jpg" => "jpg",
        "image/gif" => "gif",
        "image/webp" => "webp",
        _ => "png",
    };
    let dir = std::env::temp_dir().join("prime-agent-gui-images");
    let _ = std::fs::create_dir_all(&dir);
    let mut hash: u64 = 0xcbf29ce484222325;
    for b in &bytes { hash ^= *b as u64; hash = hash.wrapping_mul(0x100000001b3); }
    let path = dir.join(format!("img-{:016x}.{}", hash, ext));
    if !path.exists() { std::fs::write(&path, &bytes).ok()?; }
    Some(path)
}

fn decode_base64(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut buf: u32 = 0;
    let mut bits: u32 = 0;
    for &c in s.as_bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' => 62, b'/' => 63, b'=' => break,
            b' ' | b'\r' | b'\n' | b'\t' => continue,
            _ => return None,
        } as u32;
        buf = (buf << 6) | v;
        bits += 6;
        if bits >= 8 { bits -= 8; out.push(((buf >> bits) & 0xFF) as u8); }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn test_base64_decode_known_png() {
        let b64 = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";
        let bytes = decode_base64(b64).expect("valid base64");
        assert_eq!(&bytes[0..4], &[0x89, b'P', b'N', b'G']);
    }
}
