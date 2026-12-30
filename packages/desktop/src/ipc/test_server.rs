//! Cross-platform loopback IPC server for unit & QA E2E tests.
//!
//! - Windows: Named Pipe (`\\.\pipe\pa-test-<tag>-<pid>-<seq>`)
//! - Unix (macOS & Linux): Unix Domain Socket (`UnixListener`, short path, auto-unlinked on drop)

use std::io::{Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::bridge_client::BridgeClient;

static TEST_IPC_SEQ: AtomicU64 = AtomicU64::new(1);

#[cfg(windows)]
mod win_ffi {
    #[link(name = "kernel32")]
    extern "system" {
        pub fn CreateNamedPipeW(
            lp_name: *const u16,
            dw_open_mode: u32,
            dw_pipe_mode: u32,
            n_max_instances: u32,
            n_out_buffer_size: u32,
            n_in_buffer_size: u32,
            n_default_time_out: u32,
            lp_security_attributes: *const core::ffi::c_void,
        ) -> isize;
        pub fn ConnectNamedPipe(h_named_pipe: isize, lp_overlapped: *const core::ffi::c_void) -> i32;
        pub fn DisconnectNamedPipe(h_named_pipe: isize) -> i32;
        pub fn PeekNamedPipe(
            h_named_pipe: isize,
            lp_buffer: *mut u8,
            n_buffer_size: u32,
            lp_bytes_read: *mut u32,
            lp_total_bytes_avail: *mut u32,
            lp_bytes_left_this_message: *mut u32,
        ) -> i32;
        pub fn SetNamedPipeHandleState(
            h_named_pipe: isize,
            lp_mode: *const u32,
            lp_max_collection_count: *const u32,
            lp_collect_data_timeout: *const u32,
        ) -> i32;
        pub fn CloseHandle(h_object: isize) -> i32;
    }

    pub const INVALID_HANDLE: isize = -1;
    pub const PIPE_ACCESS_DUPLEX: u32 = 0x0000_0003;
    pub const PIPE_WAIT: u32 = 0x0000_0000;
    pub const PIPE_NOWAIT: u32 = 0x0000_0001;
    pub const ERROR_PIPE_CONNECTED: i32 = 535;
    pub const ERROR_PIPE_LISTENING: i32 = 536;
}

pub struct TestIpcServer {
    endpoint: String,
    #[cfg(windows)]
    raw: isize,
    #[cfg(unix)]
    listener: Option<std::os::unix::net::UnixListener>,
    #[cfg(unix)]
    sock_path: Option<std::path::PathBuf>,
}

pub struct TestIpcConn {
    #[cfg(windows)]
    raw: isize,
    #[cfg(windows)]
    file: Option<std::fs::File>,
    #[cfg(unix)]
    stream: Option<std::os::unix::net::UnixStream>,
    #[cfg(unix)]
    sock_path: Option<std::path::PathBuf>,
    read_buf: Vec<u8>,
}

fn sanitize_tag(tag: &str) -> String {
    let mut out = String::with_capacity(tag.len().min(16));
    for ch in tag.chars() {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
            out.push(ch);
            if out.len() >= 16 {
                break;
            }
        }
    }
    if out.is_empty() {
        "ipc".to_string()
    } else {
        out
    }
}

impl TestIpcServer {
    pub fn bind(tag: &str) -> Self {
        Self::bind_inner(tag, 65_536, false)
    }

    pub fn bind_with_buf_size(tag: &str, buf_size: usize) -> Self {
        Self::bind_inner(tag, buf_size, false)
    }

    pub fn bind_nonblocking(tag: &str) -> Self {
        Self::bind_inner(tag, 65_536, true)
    }

    #[cfg(windows)]
    fn bind_inner(tag: &str, buf_size: usize, nonblocking: bool) -> Self {
        let clean = sanitize_tag(tag);
        let pipe_mode = if nonblocking {
            win_ffi::PIPE_NOWAIT
        } else {
            win_ffi::PIPE_WAIT
        };
        let buf_u32 = buf_size.min(u32::MAX as usize) as u32;
        for _ in 0..20u32 {
            let seq = TEST_IPC_SEQ.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.subsec_nanos())
                .unwrap_or(0);
            let endpoint = format!(
                r"\\.\pipe\pa-test-{}-{}-{}-{}",
                clean,
                std::process::id(),
                seq,
                nanos
            );
            let wide: Vec<u16> = endpoint.encode_utf16().chain(std::iter::once(0)).collect();
            let raw = unsafe {
                win_ffi::CreateNamedPipeW(
                    wide.as_ptr(),
                    win_ffi::PIPE_ACCESS_DUPLEX,
                    pipe_mode,
                    1,
                    buf_u32,
                    buf_u32,
                    0,
                    std::ptr::null(),
                )
            };
            if raw != 0 && raw != win_ffi::INVALID_HANDLE {
                return Self { endpoint, raw };
            }
        }
        panic!(
            "TestIpcServer::bind({}) failed to create named pipe: {:?}",
            tag,
            std::io::Error::last_os_error()
        );
    }

    #[cfg(unix)]
    fn bind_inner(tag: &str, _buf_size: usize, nonblocking: bool) -> Self {
        use std::os::unix::net::UnixListener;

        let clean = sanitize_tag(tag);
        for _ in 0..20u32 {
            let seq = TEST_IPC_SEQ.fetch_add(1, Ordering::Relaxed);
            let fname = format!("pa-t-{}-{}-{}.sock", clean, std::process::id(), seq);
            let mut candidate = std::env::temp_dir().join(&fname);
            // Keep strictly under macOS 103-byte sun_path limit.
            if candidate.to_string_lossy().len() > 92 {
                candidate = std::path::PathBuf::from("/tmp").join(&fname);
            }
            let _ = std::fs::remove_file(&candidate);
            if let Ok(listener) = UnixListener::bind(&candidate) {
                if nonblocking {
                    let _ = listener.set_nonblocking(true);
                }
                let endpoint = candidate.to_string_lossy().to_string();
                return Self {
                    endpoint,
                    listener: Some(listener),
                    sock_path: Some(candidate),
                };
            }
        }
        panic!("TestIpcServer::bind({}) failed to bind UnixListener", tag);
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    /// Block until a client connects and return the server-side connection.
    #[cfg(windows)]
    pub fn accept(mut self) -> std::io::Result<TestIpcConn> {
        use std::os::windows::io::FromRawHandle;
        let raw = self.raw;
        let ok = unsafe { win_ffi::ConnectNamedPipe(raw, std::ptr::null()) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(win_ffi::ERROR_PIPE_CONNECTED) {
                return Err(err);
            }
        }
        let blocking_mode = win_ffi::PIPE_WAIT;
        unsafe {
            let _ = win_ffi::SetNamedPipeHandleState(
                raw,
                &blocking_mode,
                std::ptr::null(),
                std::ptr::null(),
            );
        }
        self.raw = 0;
        let file = unsafe { std::fs::File::from_raw_handle(raw as *mut core::ffi::c_void) };
        Ok(TestIpcConn {
            raw,
            file: Some(file),
            read_buf: Vec::new(),
        })
    }

    #[cfg(unix)]
    pub fn accept(mut self) -> std::io::Result<TestIpcConn> {
        let listener = self
            .listener
            .take()
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::Other, "listener already consumed"))?;
        let _ = listener.set_nonblocking(false);
        let (stream, _) = listener.accept()?;
        let _ = stream.set_nonblocking(false);
        let sock_path = self.sock_path.take();
        Ok(TestIpcConn {
            stream: Some(stream),
            sock_path,
            read_buf: Vec::new(),
        })
    }

    /// Non-blocking accept poll (for servers bound with `bind_nonblocking`).
    #[cfg(windows)]
    pub fn try_accept(&mut self) -> std::io::Result<Option<TestIpcConn>> {
        use std::os::windows::io::FromRawHandle;
        if self.raw == 0 {
            return Ok(None);
        }
        let raw = self.raw;
        let ok = unsafe { win_ffi::ConnectNamedPipe(raw, std::ptr::null()) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            match err.raw_os_error() {
                Some(win_ffi::ERROR_PIPE_CONNECTED) => {}
                Some(win_ffi::ERROR_PIPE_LISTENING) => return Ok(None),
                _ => return Err(err),
            }
        }
        let blocking_mode = win_ffi::PIPE_WAIT;
        unsafe {
            let _ = win_ffi::SetNamedPipeHandleState(
                raw,
                &blocking_mode,
                std::ptr::null(),
                std::ptr::null(),
            );
        }
        self.raw = 0;
        let file = unsafe { std::fs::File::from_raw_handle(raw as *mut core::ffi::c_void) };
        Ok(Some(TestIpcConn {
            raw,
            file: Some(file),
            read_buf: Vec::new(),
        }))
    }

    #[cfg(unix)]
    pub fn try_accept(&mut self) -> std::io::Result<Option<TestIpcConn>> {
        let accept_res = match self.listener.as_ref() {
            Some(listener) => listener.accept(),
            None => return Ok(None),
        };
        match accept_res {
            Ok((stream, _)) => {
                let _ = stream.set_nonblocking(false);
                self.listener = None;
                let sock_path = self.sock_path.take();
                Ok(Some(TestIpcConn {
                    stream: Some(stream),
                    sock_path,
                    read_buf: Vec::new(),
                }))
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Convenience helper: bind a fresh server, connect a real `BridgeClient`, and return both ends.
    pub fn connect_pair(tag: &str) -> (Arc<BridgeClient>, TestIpcConn) {
        Self::connect_pair_with_buf_size(tag, 65_536)
    }

    pub fn connect_pair_with_buf_size(tag: &str, buf_size: usize) -> (Arc<BridgeClient>, TestIpcConn) {
        let server = Self::bind_with_buf_size(tag, buf_size);
        let endpoint = server.endpoint().to_string();
        let client_thread = std::thread::spawn(move || BridgeClient::connect(&endpoint));
        let conn = server.accept().expect("TestIpcServer::accept failed");
        let client = client_thread
            .join()
            .expect("client connect thread panicked")
            .expect("BridgeClient::connect failed");
        (client, conn)
    }
}

impl Drop for TestIpcServer {
    fn drop(&mut self) {
        #[cfg(windows)]
        if self.raw != 0 {
            unsafe {
                let _ = win_ffi::CloseHandle(self.raw);
            }
            self.raw = 0;
        }
        #[cfg(unix)]
        {
            self.listener = None;
            if let Some(p) = self.sock_path.take() {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}

impl TestIpcConn {
    pub fn write_all(&mut self, bytes: &[u8]) -> std::io::Result<()> {
        #[cfg(windows)]
        {
            let f = self
                .file
                .as_mut()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "disconnected"))?;
            f.write_all(bytes)
        }
        #[cfg(unix)]
        {
            let s = self
                .stream
                .as_mut()
                .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::BrokenPipe, "disconnected"))?;
            s.write_all(bytes)
        }
    }

    pub fn send_json(&mut self, v: &Value) -> std::io::Result<()> {
        let mut bytes = serde_json::to_vec(v)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
        bytes.push(b'\n');
        self.write_all(&bytes)
    }

    pub fn send_notification(
        &mut self,
        event: &str,
        session_id: Option<&str>,
        data: &Value,
    ) -> std::io::Result<()> {
        let mut v = json!({ "event": event, "data": data });
        if let Some(sid) = session_id {
            v["sessionId"] = json!(sid);
        }
        self.send_json(&v)
    }

    pub fn send_response(
        &mut self,
        id: &str,
        ok: bool,
        result: Value,
        error: Option<&str>,
    ) -> std::io::Result<()> {
        let msg = if let Some(err) = error {
            json!({ "id": id, "ok": ok, "result": result, "error": { "message": err } })
        } else {
            json!({ "id": id, "ok": ok, "result": result })
        };
        self.send_json(&msg)
    }

    /// Non-blocking drain of all complete NDJSON messages currently buffered from the client.
    pub fn try_read_json_lines(&mut self) -> Vec<Value> {
        #[cfg(windows)]
        {
            if let Some(ref mut file) = self.file {
                loop {
                    let mut avail: u32 = 0;
                    let ok = unsafe {
                        win_ffi::PeekNamedPipe(
                            self.raw,
                            std::ptr::null_mut(),
                            0,
                            std::ptr::null_mut(),
                            &mut avail,
                            std::ptr::null_mut(),
                        )
                    };
                    if ok == 0 || avail == 0 {
                        break;
                    }
                    let mut tmp = vec![0u8; (avail as usize).min(65_536)];
                    match file.read(&mut tmp) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => self.read_buf.extend_from_slice(&tmp[..n]),
                    }
                }
            }
        }
        #[cfg(unix)]
        {
            if let Some(ref mut stream) = self.stream {
                let _ = stream.set_nonblocking(true);
                let mut tmp = [0u8; 65_536];
                loop {
                    match stream.read(&mut tmp) {
                        Ok(0) => break,
                        Ok(n) => self.read_buf.extend_from_slice(&tmp[..n]),
                        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                        Err(_) => break,
                    }
                }
                let _ = stream.set_nonblocking(false);
            }
        }

        let mut out = Vec::new();
        while let Some(pos) = self.read_buf.iter().position(|&b| b == b'\n') {
            let line: Vec<u8> = self.read_buf.drain(..=pos).collect();
            if line.iter().all(|b| b.is_ascii_whitespace()) {
                continue;
            }
            if let Ok(v) = serde_json::from_slice::<Value>(&line) {
                out.push(v);
            }
        }
        out
    }

    /// Force-close the server side so the connected `BridgeClient` receives immediate disconnect/EOF.
    pub fn disconnect(&mut self) {
        #[cfg(windows)]
        {
            if self.raw != 0 {
                unsafe {
                    let _ = win_ffi::DisconnectNamedPipe(self.raw);
                }
                self.raw = 0;
            }
            self.file = None;
        }
        #[cfg(unix)]
        {
            if let Some(stream) = self.stream.take() {
                let _ = stream.shutdown(std::net::Shutdown::Both);
            }
        }
    }
}

impl Drop for TestIpcConn {
    fn drop(&mut self) {
        // Close handle gracefully (do NOT call DisconnectNamedPipe on drop, which discards
        // unread kernel-buffered writes before the client finishes draining them).
        #[cfg(windows)]
        {
            self.file = None;
            self.raw = 0;
        }
        #[cfg(unix)]
        {
            self.stream = None;
            if let Some(p) = self.sock_path.take() {
                let _ = std::fs::remove_file(p);
            }
        }
    }
}
